use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::Instant,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{fs, sync::Mutex};
use uuid::Uuid;

use crate::{
    auth::{cache::CACHE_TTL, users::AuthenticationPrincipal},
    storage::{AuthCacheEpochs, Database},
};

pub const ADMIN_API_KEY_FILE: &str = "lux_admin_api_key";
pub const API_TOKENS_FILE: &str = "lux_api_tokens.json";
pub const MAX_API_TOKENS: usize = 64;
pub const MAX_API_TOKEN_NAME_LEN: usize = 64;

const LEGACY_ROLE_ADMIN: &str = "admin";
const LEGACY_ADMIN_TOKEN_NAME: &str = "默认管理员令牌";
const LEGACY_WEBHOOK_TOKEN_NAME: &str = "原有外部回调 / 分享转存密钥";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiTokenScope {
    Admin,
    ShareTransfer,
    Webhook,
}

impl ApiTokenScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::ShareTransfer => "share_transfer",
            Self::Webhook => "webhook",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Admin => 1 << 0,
            Self::ShareTransfer => 1 << 1,
            Self::Webhook => 1 << 2,
        }
    }
}

fn scope_bitmask(scopes: &[ApiTokenScope]) -> u8 {
    scopes.iter().fold(0_u8, |mask, scope| mask | scope.bit())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeVerification {
    Authorized,
    Unauthorized,
    NotConfigured,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiTokenRecord {
    pub id: String,
    pub name: String,
    pub token: String,
    pub scopes: Vec<ApiTokenScope>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredApiToken {
    id: String,
    name: String,
    token: String,
    scopes: Vec<ApiTokenScope>,
    created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_role: Option<String>,
}

impl From<&StoredApiToken> for ApiTokenRecord {
    fn from(value: &StoredApiToken) -> Self {
        Self {
            id: value.id.clone(),
            name: value.name.clone(),
            token: value.token.clone(),
            scopes: value.scopes.clone(),
            created_at: value.created_at.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredApiTokenFile {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default)]
    tokens: Vec<StoredApiToken>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    imported_legacy_webhook_hashes: Vec<String>,
}

const fn default_store_version() -> u32 {
    1
}

#[derive(Clone, Copy)]
struct CachedTokenEntry {
    key_hash: [u8; 32],
    scope_mask: u8,
}

#[derive(Clone)]
struct CachedApiTokens {
    epoch: u64,
    stored_at: Instant,
    present_scopes: u8,
    entries: Arc<[CachedTokenEntry]>,
}

#[derive(Default)]
struct AdminApiKeyCacheState {
    cached: Option<CachedApiTokens>,
    #[cfg(test)]
    disk_reads: usize,
}

#[derive(Clone)]
pub struct AdminApiKeyService {
    config_dir: PathBuf,
    write_lock: Arc<Mutex<()>>,
    refresh_lock: Arc<Mutex<()>>,
    auth_cache: Arc<AuthCacheEpochs>,
    cache: Arc<StdMutex<AdminApiKeyCacheState>>,
}

impl AdminApiKeyService {
    pub fn new(config_dir: PathBuf, database: Database) -> Self {
        Self {
            config_dir,
            write_lock: Arc::new(Mutex::new(())),
            refresh_lock: Arc::new(Mutex::new(())),
            auth_cache: database.auth_cache_epochs(),
            cache: Arc::new(StdMutex::new(AdminApiKeyCacheState::default())),
        }
    }

    /// Imports existing legacy `lux_admin_api_key` and optional Hexgate `system.webhook_api_key`
    /// into the unified scoped token store. Idempotent: a legacy webhook key whose digest was
    /// already imported once will not be re-created if the administrator later deletes it.
    pub async fn import_legacy_keys(
        &self,
        legacy_webhook_key: Option<&str>,
    ) -> Result<(), AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let mut changed = store.changed;

        if let Some(raw_webhook) = legacy_webhook_key.map(str::trim).filter(|s| !s.is_empty()) {
            let digest = key_digest(raw_webhook);
            let digest_hex = encode_hex(&digest);
            let already_imported = store
                .file
                .imported_legacy_webhook_hashes
                .iter()
                .any(|existing| existing == &digest_hex);
            let already_present = store
                .file
                .tokens
                .iter()
                .any(|entry| hash_matches(raw_webhook, &key_digest(&entry.token)));
            if !already_imported && !already_present && store.file.tokens.len() < MAX_API_TOKENS {
                store.file.tokens.push(StoredApiToken {
                    id: generate_token_id(),
                    name: LEGACY_WEBHOOK_TOKEN_NAME.to_owned(),
                    token: raw_webhook.to_owned(),
                    scopes: vec![ApiTokenScope::ShareTransfer, ApiTokenScope::Webhook],
                    created_at: now_rfc3339(),
                    legacy_role: None,
                });
                store.file.imported_legacy_webhook_hashes.push(digest_hex);
                changed = true;
            } else if !already_imported && already_present {
                store.file.imported_legacy_webhook_hashes.push(digest_hex);
                changed = true;
            }
        }

        if changed {
            write_token_store(&self.tokens_path(), &store.file).await?;
            self.invalidate_cache();
        }
        Ok(())
    }

    pub async fn list_tokens(&self) -> Result<Vec<ApiTokenRecord>, AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let store = self.load_store_with_legacy_admin().await?;
        if store.changed {
            write_token_store(&self.tokens_path(), &store.file).await?;
            self.invalidate_cache();
        }
        Ok(store.file.tokens.iter().map(ApiTokenRecord::from).collect())
    }

    pub async fn create_token(
        &self,
        name: &str,
        scopes: Vec<ApiTokenScope>,
    ) -> Result<ApiTokenRecord, AdminApiKeyError> {
        let normalized_name = validate_token_name(name)?;
        let normalized_scopes = normalize_scopes(scopes)?;

        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        if store.file.tokens.len() >= MAX_API_TOKENS {
            return Err(AdminApiKeyError::InvalidInput(format!(
                "最多只能创建 {MAX_API_TOKENS} 个 API 令牌"
            )));
        }

        let token = generate_key()?;
        let entry = StoredApiToken {
            id: generate_token_id(),
            name: normalized_name,
            token,
            scopes: normalized_scopes,
            created_at: now_rfc3339(),
            legacy_role: None,
        };
        let record = ApiTokenRecord::from(&entry);
        store.file.tokens.push(entry);
        write_token_store(&self.tokens_path(), &store.file).await?;
        self.invalidate_cache();
        Ok(record)
    }

    pub async fn update_token(
        &self,
        id: &str,
        name: Option<&str>,
        scopes: Option<Vec<ApiTokenScope>>,
    ) -> Result<Option<ApiTokenRecord>, AdminApiKeyError> {
        let next_name = match name {
            Some(value) => Some(validate_token_name(value)?),
            None => None,
        };
        let next_scopes = match scopes {
            Some(value) => Some(normalize_scopes(value)?),
            None => None,
        };
        if next_name.is_none() && next_scopes.is_none() {
            return Err(AdminApiKeyError::InvalidInput(
                "至少需要提供新的名称或权限范围".to_owned(),
            ));
        }

        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let Some(entry) = store.file.tokens.iter_mut().find(|item| item.id == id) else {
            return Ok(None);
        };

        if let Some(updated_name) = next_name {
            entry.name = updated_name;
        }
        let mut clear_legacy_file = false;
        if let Some(updated_scopes) = next_scopes {
            let had_legacy_admin = entry.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN);
            entry.scopes = updated_scopes;
            if had_legacy_admin && !entry.scopes.contains(&ApiTokenScope::Admin) {
                entry.legacy_role = None;
                clear_legacy_file = true;
            }
        }

        let record = ApiTokenRecord::from(&*entry);
        write_token_store(&self.tokens_path(), &store.file).await?;
        if clear_legacy_file {
            write_key(&self.key_path(), None).await?;
        }
        self.invalidate_cache();
        Ok(Some(record))
    }

    pub async fn rotate_token(&self, id: &str) -> Result<Option<ApiTokenRecord>, AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let Some(entry) = store.file.tokens.iter_mut().find(|item| item.id == id) else {
            return Ok(None);
        };

        let new_key = generate_key()?;
        let is_legacy_admin = entry.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN);
        entry.token = new_key.clone();
        let record = ApiTokenRecord::from(&*entry);

        write_token_store(&self.tokens_path(), &store.file).await?;
        if is_legacy_admin {
            write_key(&self.key_path(), Some(&new_key)).await?;
        }
        self.invalidate_cache();
        Ok(Some(record))
    }

    pub async fn delete_token(&self, id: &str) -> Result<bool, AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let Some(index) = store.file.tokens.iter().position(|item| item.id == id) else {
            return Ok(false);
        };
        let removed = store.file.tokens.remove(index);
        let legacy_file_key = read_key(&self.key_path()).await?;
        let should_remove_legacy_file = removed.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN)
            || legacy_file_key
                .as_deref()
                .is_some_and(|existing| hash_matches(existing, &key_digest(&removed.token)));

        write_token_store(&self.tokens_path(), &store.file).await?;
        if should_remove_legacy_file {
            write_key(&self.key_path(), None).await?;
        }
        self.invalidate_cache();
        Ok(true)
    }

    /// Deletes an `Admin`-scoped API token matched either by constant-time secret comparison or by
    /// its token ID, returning the deleted token's ID if found.
    pub async fn delete_admin_token_by_secret_or_id(
        &self,
        key_or_id: &str,
    ) -> Result<Option<String>, AdminApiKeyError> {
        let candidate = key_or_id.trim();
        if candidate.is_empty() {
            return Ok(None);
        }
        let candidate_digest = key_digest(candidate);
        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let Some(index) = store.file.tokens.iter().position(|item| {
            item.scopes.contains(&ApiTokenScope::Admin)
                && (hash_matches(&item.token, &candidate_digest) || item.id == candidate)
        }) else {
            return Ok(None);
        };
        let removed = store.file.tokens.remove(index);
        let legacy_file_key = read_key(&self.key_path()).await?;
        let should_remove_legacy_file = removed.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN)
            || legacy_file_key
                .as_deref()
                .is_some_and(|existing| hash_matches(existing, &key_digest(&removed.token)));

        write_token_store(&self.tokens_path(), &store.file).await?;
        if should_remove_legacy_file {
            write_key(&self.key_path(), None).await?;
        }
        self.invalidate_cache();
        Ok(Some(removed.id))
    }

    /// Returns the first token plaintext granting `scope`, used by embedded Hexgate UIs
    /// (WeCom callback / share-transfer drawer) to build copyable URLs.
    pub async fn first_token_for_scope(
        &self,
        scope: ApiTokenScope,
    ) -> Result<Option<String>, AdminApiKeyError> {
        let tokens = self.list_tokens().await?;
        Ok(tokens
            .into_iter()
            .find(|item| item.scopes.contains(&scope))
            .map(|item| item.token))
    }

    /// Legacy single-key compatibility: returns the primary `admin`-scoped API key if configured.
    pub async fn current(&self) -> Result<Option<String>, AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let store = self.load_store_with_legacy_admin().await?;
        let primary = store
            .file
            .tokens
            .iter()
            .find(|item| {
                item.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN)
                    && item.scopes.contains(&ApiTokenScope::Admin)
            })
            .or_else(|| {
                store
                    .file
                    .tokens
                    .iter()
                    .find(|item| item.scopes.contains(&ApiTokenScope::Admin))
            });
        Ok(primary.map(|item| item.token.clone()))
    }

    /// Legacy single-key compatibility: rotates (or creates) the primary admin API key and keeps
    /// `/config/lux_admin_api_key` synchronized.
    pub async fn rotate(&self) -> Result<String, AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let key = generate_key()?;

        if let Some(entry) = store
            .file
            .tokens
            .iter_mut()
            .find(|item| item.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN))
        {
            entry.token = key.clone();
            if !entry.scopes.contains(&ApiTokenScope::Admin) {
                entry.scopes.insert(0, ApiTokenScope::Admin);
            }
        } else {
            store.file.tokens.insert(
                0,
                StoredApiToken {
                    id: generate_token_id(),
                    name: LEGACY_ADMIN_TOKEN_NAME.to_owned(),
                    token: key.clone(),
                    scopes: vec![ApiTokenScope::Admin],
                    created_at: now_rfc3339(),
                    legacy_role: Some(LEGACY_ROLE_ADMIN.to_owned()),
                },
            );
        }

        write_token_store(&self.tokens_path(), &store.file).await?;
        write_key(&self.key_path(), Some(&key)).await?;
        self.invalidate_cache();
        Ok(key)
    }

    /// Legacy single-key compatibility: revokes the primary admin API key and removes
    /// `/config/lux_admin_api_key`.
    pub async fn revoke(&self) -> Result<(), AdminApiKeyError> {
        let _guard = self.write_lock.lock().await;
        let mut store = self.load_store_with_legacy_admin().await?;
        let had_tagged = store
            .file
            .tokens
            .iter()
            .any(|item| item.legacy_role.as_deref() == Some(LEGACY_ROLE_ADMIN));
        if had_tagged {
            store
                .file
                .tokens
                .retain(|item| item.legacy_role.as_deref() != Some(LEGACY_ROLE_ADMIN));
        } else if let Some(index) = store
            .file
            .tokens
            .iter()
            .position(|item| item.scopes.contains(&ApiTokenScope::Admin))
        {
            store.file.tokens.remove(index);
        }

        write_token_store(&self.tokens_path(), &store.file).await?;
        write_key(&self.key_path(), None).await?;
        self.invalidate_cache();
        Ok(())
    }

    /// Resolves a Lux/Emby admin API key principal. Only tokens with `ApiTokenScope::Admin`
    /// satisfy this check — low-privilege `share_transfer` / `webhook` tokens are rejected.
    pub async fn resolve_principal(
        &self,
        candidate: &str,
    ) -> Result<Option<AuthenticationPrincipal>, AdminApiKeyError> {
        match self
            .verify_scope(Some(candidate), ApiTokenScope::Admin)
            .await?
        {
            ScopeVerification::Authorized => Ok(Some(AuthenticationPrincipal::SharedAdminApiKey)),
            ScopeVerification::Unauthorized | ScopeVerification::NotConfigured => Ok(None),
        }
    }

    /// Verifies `candidate` in constant time against all cached tokens that include `required`.
    /// Returns `NotConfigured` when no token grants `required`, `Authorized` on exact match, or
    /// `Unauthorized` otherwise.
    pub async fn verify_scope(
        &self,
        candidate: Option<&str>,
        required: ApiTokenScope,
    ) -> Result<ScopeVerification, AdminApiKeyError> {
        let required_bit = required.bit();
        let (entries, present_scopes) = self.cached_entries_at(Instant::now()).await?;
        // Fast-path: when no configured token carries `required`, skip hashing `candidate`.
        if (present_scopes & required_bit) == 0 {
            return Ok(ScopeVerification::NotConfigured);
        }
        let Some(candidate_hash) = candidate
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(key_digest)
        else {
            return Ok(ScopeVerification::Unauthorized);
        };
        let mut matched = false;
        for entry in entries.iter() {
            if (entry.scope_mask & required_bit) == 0 {
                continue;
            }
            let eq: bool = candidate_hash.ct_eq(&entry.key_hash).into();
            if eq {
                matched = true;
            }
        }

        if matched {
            Ok(ScopeVerification::Authorized)
        } else {
            Ok(ScopeVerification::Unauthorized)
        }
    }

    async fn load_store_with_legacy_admin(&self) -> Result<LoadedStore, AdminApiKeyError> {
        let mut file = read_token_store(&self.tokens_path()).await?;
        let mut changed = false;

        if let Some(legacy_key) = read_key(&self.key_path()).await? {
            let legacy_digest = key_digest(&legacy_key);
            let already_present = file.tokens.iter().any(|entry| {
                let entry_digest = key_digest(&entry.token);
                bool::from(entry_digest.ct_eq(&legacy_digest))
            });
            if !already_present {
                file.tokens.insert(
                    0,
                    StoredApiToken {
                        id: generate_token_id(),
                        name: LEGACY_ADMIN_TOKEN_NAME.to_owned(),
                        token: legacy_key,
                        scopes: vec![ApiTokenScope::Admin],
                        created_at: now_rfc3339(),
                        legacy_role: Some(LEGACY_ROLE_ADMIN.to_owned()),
                    },
                );
                changed = true;
            }
        }

        Ok(LoadedStore { file, changed })
    }

    fn lookup_cached_entries(&self, now: Instant) -> Option<(Arc<[CachedTokenEntry]>, u8)> {
        let current_epoch = self.auth_cache.admin_api_key_epoch();
        let state = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = state.cached.as_ref()?;
        if cached.epoch == current_epoch
            && now.saturating_duration_since(cached.stored_at) < CACHE_TTL
        {
            Some((Arc::clone(&cached.entries), cached.present_scopes))
        } else {
            None
        }
    }

    async fn cached_entries_at(
        &self,
        now: Instant,
    ) -> Result<(Arc<[CachedTokenEntry]>, u8), AdminApiKeyError> {
        if let Some(hit) = self.lookup_cached_entries(now) {
            return Ok(hit);
        }
        // Coalesce concurrent cache-miss reloads behind a single refresh lock and double-check
        // once acquired so a 5s TTL expiry never causes a disk-read stampede.
        let _refresh_guard = self.refresh_lock.lock().await;
        if let Some(hit) = self.lookup_cached_entries(now) {
            return Ok(hit);
        }
        // Snapshot the epoch before reading disk so a concurrent create/rotate/revoke cannot be
        // overwritten by a stale read.
        let snapshot_epoch = self.auth_cache.admin_api_key_epoch();
        #[cfg(test)]
        {
            let mut state = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.disk_reads = state.disk_reads.saturating_add(1);
        }

        let loaded = self.load_store_with_legacy_admin().await?;
        let mut present_scopes = 0_u8;
        let entries: Arc<[CachedTokenEntry]> = loaded
            .file
            .tokens
            .into_iter()
            .filter_map(|item| {
                let token = item.token.trim();
                let mask = scope_bitmask(&item.scopes);
                if token.is_empty() || mask == 0 {
                    return None;
                }
                present_scopes |= mask;
                Some(CachedTokenEntry {
                    key_hash: key_digest(token),
                    scope_mask: mask,
                })
            })
            .collect::<Vec<_>>()
            .into();

        if self.auth_cache.admin_api_key_epoch() == snapshot_epoch {
            let mut state = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.cached = Some(CachedApiTokens {
                epoch: snapshot_epoch,
                stored_at: now,
                present_scopes,
                entries: Arc::clone(&entries),
            });
        }
        Ok((entries, present_scopes))
    }

    fn invalidate_cache(&self) {
        self.auth_cache.invalidate_admin_api_key();
        let mut state = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.cached = None;
    }

    #[cfg(test)]
    async fn cached_key_hash_at(&self, now: Instant) -> Result<Option<[u8; 32]>, AdminApiKeyError> {
        let (entries, _) = self.cached_entries_at(now).await?;
        Ok(entries
            .iter()
            .find(|entry| (entry.scope_mask & ApiTokenScope::Admin.bit()) != 0)
            .map(|entry| entry.key_hash))
    }

    #[cfg(test)]
    fn disk_read_count(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .disk_reads
    }

    fn key_path(&self) -> PathBuf {
        self.config_dir.join(ADMIN_API_KEY_FILE)
    }

    fn tokens_path(&self) -> PathBuf {
        self.config_dir.join(API_TOKENS_FILE)
    }
}

struct LoadedStore {
    file: StoredApiTokenFile,
    changed: bool,
}

fn validate_token_name(name: &str) -> Result<String, AdminApiKeyError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AdminApiKeyError::InvalidInput(
            "令牌名称不能为空".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_API_TOKEN_NAME_LEN {
        return Err(AdminApiKeyError::InvalidInput(format!(
            "令牌名称不能超过 {MAX_API_TOKEN_NAME_LEN} 个字符"
        )));
    }
    Ok(trimmed.to_owned())
}

fn normalize_scopes(scopes: Vec<ApiTokenScope>) -> Result<Vec<ApiTokenScope>, AdminApiKeyError> {
    let unique: BTreeSet<ApiTokenScope> = scopes.into_iter().collect();
    if unique.is_empty() {
        return Err(AdminApiKeyError::InvalidInput(
            "请至少勾选一个权限范围".to_owned(),
        ));
    }
    Ok(unique.into_iter().collect())
}

fn generate_token_id() -> String {
    Uuid::now_v7().to_string()
}

fn now_rfc3339() -> String {
    let now = OffsetDateTime::now_utc();
    let truncated = now.replace_nanosecond(0).unwrap_or(now);
    truncated.format(&Rfc3339).unwrap_or_default()
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn generate_key() -> Result<String, AdminApiKeyError> {
    let mut bytes = [0_u8; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| AdminApiKeyError::TokenGeneration(error.to_string()))?;
    Ok(format!("lux_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn key_digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn hash_matches(candidate: &str, stored_hash: &[u8; 32]) -> bool {
    let candidate_hash = key_digest(candidate);
    candidate_hash.ct_eq(stored_hash).into()
}

async fn read_key(path: &Path) -> Result<Option<String>, AdminApiKeyError> {
    match fs::read_to_string(path).await {
        Ok(value) => Ok((!value.trim().is_empty()).then(|| value.trim().to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AdminApiKeyError::Io(error)),
    }
}

async fn read_token_store(path: &Path) -> Result<StoredApiTokenFile, AdminApiKeyError> {
    match fs::read_to_string(path).await {
        Ok(raw) if raw.trim().is_empty() => Ok(StoredApiTokenFile::default()),
        Ok(raw) => serde_json::from_str::<StoredApiTokenFile>(&raw).map_err(|error| {
            AdminApiKeyError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to parse api token store: {error}"),
            ))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(StoredApiTokenFile::default())
        }
        Err(error) => Err(AdminApiKeyError::Io(error)),
    }
}

async fn write_token_store(
    path: &Path,
    store: &StoredApiTokenFile,
) -> Result<(), AdminApiKeyError> {
    let contents = serde_json::to_string_pretty(store).map_err(|error| {
        AdminApiKeyError::Io(std::io::Error::other(format!(
            "failed to serialize api token store: {error}"
        )))
    })?;
    write_restricted_file(
        path,
        &format!(".{API_TOKENS_FILE}.tmp"),
        &format!("{contents}\n"),
    )
    .await
}

async fn write_key(path: &Path, value: Option<&str>) -> Result<(), AdminApiKeyError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        match fs::remove_file(path).await {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(AdminApiKeyError::Io(error)),
        }
    };

    write_restricted_file(
        path,
        &format!(".{ADMIN_API_KEY_FILE}.tmp"),
        &format!("{value}\n"),
    )
    .await
}

async fn write_restricted_file(
    path: &Path,
    tmp_file_name: &str,
    contents: &str,
) -> Result<(), AdminApiKeyError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }

    let path = path.to_owned();
    let temporary_path = path.with_file_name(tmp_file_name);
    let contents = contents.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::{fs::OpenOptions, io::Write};

        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary_path)?;
        #[cfg(unix)]
        std::fs::set_permissions(
            &temporary_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(temporary_path, path)
    })
    .await
    .map_err(|error| AdminApiKeyError::Io(std::io::Error::other(error.to_string())))??;
    Ok(())
}

#[derive(Debug)]
pub enum AdminApiKeyError {
    Io(std::io::Error),
    TokenGeneration(String),
    InvalidInput(String),
}

impl From<std::io::Error> for AdminApiKeyError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Display for AdminApiKeyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "admin API key storage failed: {error}"),
            Self::TokenGeneration(error) => {
                write!(formatter, "admin API key generation failed: {error}")
            }
            Self::InvalidInput(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for AdminApiKeyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::TokenGeneration(_) | Self::InvalidInput(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::{
        auth::{
            admin_api_key::{AdminApiKeyService, ApiTokenScope, CACHE_TTL, ScopeVerification},
            users::AuthenticationPrincipal,
        },
        config::Config,
        storage::Database,
    };

    #[tokio::test]
    async fn resolve_principal_caches_absent_and_present_key_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = AdminApiKeyService::new(config.config_dir.clone(), database.clone());

        assert_eq!(service.resolve_principal("lux_missing").await?, None);
        assert_eq!(service.resolve_principal("lux_missing_2").await?, None);
        assert_eq!(
            service.disk_read_count(),
            1,
            "absent admin API key must be cached instead of reading disk on every request"
        );

        let key = service.rotate().await?;
        assert_eq!(
            service.resolve_principal(&key).await?,
            Some(AuthenticationPrincipal::SharedAdminApiKey)
        );
        assert_eq!(service.resolve_principal("lux_wrong").await?, None);
        assert_eq!(
            service.resolve_principal(&key).await?,
            Some(AuthenticationPrincipal::SharedAdminApiKey)
        );
        assert_eq!(
            service.disk_read_count(),
            2,
            "present admin API key hash must be reused across requests without re-reading disk"
        );

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn rotate_and_revoke_from_another_instance_invalidate_cache_immediately()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let primary = AdminApiKeyService::new(config.config_dir.clone(), database.clone());
        let secondary = AdminApiKeyService::new(config.config_dir.clone(), database.clone());

        // Populate negative cache on primary.
        assert_eq!(primary.resolve_principal("lux_none").await?, None);
        assert_eq!(primary.disk_read_count(), 1);

        // Rotating through another instance sharing the same Database must invalidate primary.
        let key = secondary.rotate().await?;
        assert_eq!(
            primary.resolve_principal(&key).await?,
            Some(AuthenticationPrincipal::SharedAdminApiKey)
        );
        assert_eq!(primary.disk_read_count(), 2);

        // Revoking through another instance must immediately reject the key on primary.
        secondary.revoke().await?;
        assert_eq!(primary.resolve_principal(&key).await?, None);
        assert_eq!(primary.disk_read_count(), 3);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn cached_key_reloads_after_ttl_expiry() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = AdminApiKeyService::new(config.config_dir.clone(), database.clone());

        let start = Instant::now();
        assert!(service.cached_key_hash_at(start).await?.is_none());
        assert_eq!(service.disk_read_count(), 1);

        // Simulate an out-of-band file write directly on disk.
        tokio::fs::create_dir_all(&config.config_dir).await?;
        tokio::fs::write(
            config.config_dir.join(super::ADMIN_API_KEY_FILE),
            "lux_external_key\n",
        )
        .await?;

        // Before TTL expiry, cache serves previous snapshot; at TTL boundary it reloads from disk.
        assert!(service.cached_key_hash_at(start).await?.is_none());
        assert_eq!(service.disk_read_count(), 1);
        assert!(
            service
                .cached_key_hash_at(start + CACHE_TTL)
                .await?
                .is_some()
        );
        assert_eq!(service.disk_read_count(), 2);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_tokens_enforce_least_privilege_and_support_crud()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = AdminApiKeyService::new(config.config_dir.clone(), database.clone());

        // Nothing configured -> NotConfigured.
        assert_eq!(
            service
                .verify_scope(Some("lux_any"), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::NotConfigured
        );

        let transfer_token = service
            .create_token("iOS 分享转存", vec![ApiTokenScope::ShareTransfer])
            .await?;
        let webhook_token = service
            .create_token("企业微信回调", vec![ApiTokenScope::Webhook])
            .await?;
        let admin_token = service
            .create_token("运维脚本", vec![ApiTokenScope::Admin])
            .await?;

        // Transfer token works ONLY for ShareTransfer, NEVER for Admin or Webhook.
        assert_eq!(
            service
                .verify_scope(Some(&transfer_token.token), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::Authorized
        );
        assert_eq!(
            service
                .verify_scope(Some(&transfer_token.token), ApiTokenScope::Webhook)
                .await?,
            ScopeVerification::Unauthorized
        );
        assert_eq!(
            service.resolve_principal(&transfer_token.token).await?,
            None
        );

        // Webhook token works ONLY for Webhook.
        assert_eq!(
            service
                .verify_scope(Some(&webhook_token.token), ApiTokenScope::Webhook)
                .await?,
            ScopeVerification::Authorized
        );
        assert_eq!(service.resolve_principal(&webhook_token.token).await?, None);

        // Admin token works ONLY for Admin (not ShareTransfer unless explicitly checked).
        assert_eq!(
            service.resolve_principal(&admin_token.token).await?,
            Some(AuthenticationPrincipal::SharedAdminApiKey)
        );
        assert_eq!(
            service
                .verify_scope(Some(&admin_token.token), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::Unauthorized
        );

        // Update scopes to grant ShareTransfer as well.
        let updated = service
            .update_token(
                &admin_token.id,
                Some("全能脚本"),
                Some(vec![ApiTokenScope::Admin, ApiTokenScope::ShareTransfer]),
            )
            .await?
            .expect("updated token");
        assert_eq!(updated.name, "全能脚本");
        assert_eq!(
            service
                .verify_scope(Some(&admin_token.token), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::Authorized
        );

        // Rotate invalidates the old secret immediately.
        let rotated = service
            .rotate_token(&transfer_token.id)
            .await?
            .expect("rotated token");
        assert_ne!(rotated.token, transfer_token.token);
        assert_eq!(
            service
                .verify_scope(Some(&transfer_token.token), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::Unauthorized
        );
        assert_eq!(
            service
                .verify_scope(Some(&rotated.token), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::Authorized
        );

        // Delete removes token cleanly.
        assert!(service.delete_token(&webhook_token.id).await?);
        assert_eq!(
            service
                .verify_scope(Some(&webhook_token.token), ApiTokenScope::Webhook)
                .await?,
            ScopeVerification::NotConfigured
        );

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn import_legacy_keys_is_idempotent_and_respects_deletion()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = AdminApiKeyService::new(config.config_dir.clone(), database.clone());

        tokio::fs::create_dir_all(&config.config_dir).await?;
        tokio::fs::write(
            config.config_dir.join(super::ADMIN_API_KEY_FILE),
            "lux_legacy_admin_123\n",
        )
        .await?;

        service
            .import_legacy_keys(Some("lux-legacy-webhook-456"))
            .await?;

        let tokens = service.list_tokens().await?;
        assert_eq!(tokens.len(), 2);
        assert_eq!(
            service.resolve_principal("lux_legacy_admin_123").await?,
            Some(AuthenticationPrincipal::SharedAdminApiKey)
        );
        assert_eq!(
            service
                .verify_scope(Some("lux-legacy-webhook-456"), ApiTokenScope::ShareTransfer)
                .await?,
            ScopeVerification::Authorized
        );
        assert_eq!(
            service
                .verify_scope(Some("lux-legacy-webhook-456"), ApiTokenScope::Webhook)
                .await?,
            ScopeVerification::Authorized
        );
        assert_eq!(
            service.resolve_principal("lux-legacy-webhook-456").await?,
            None
        );

        // Re-running import must not duplicate tokens.
        service
            .import_legacy_keys(Some("lux-legacy-webhook-456"))
            .await?;
        assert_eq!(service.list_tokens().await?.len(), 2);

        // Deleting the imported webhook token must not be resurrected by a subsequent restart import.
        let webhook_entry = service
            .list_tokens()
            .await?
            .into_iter()
            .find(|item| item.token == "lux-legacy-webhook-456")
            .expect("imported webhook token");
        assert!(service.delete_token(&webhook_entry.id).await?);

        service
            .import_legacy_keys(Some("lux-legacy-webhook-456"))
            .await?;
        assert_eq!(service.list_tokens().await?.len(), 1);
        assert_eq!(
            service
                .verify_scope(Some("lux-legacy-webhook-456"), ApiTokenScope::Webhook)
                .await?,
            ScopeVerification::NotConfigured
        );

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_cache_misses_coalesce_into_single_disk_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = AdminApiKeyService::new(config.config_dir.clone(), database.clone());
        let token = service
            .create_token("coalesce-test", vec![ApiTokenScope::Admin])
            .await?;

        let now = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let svc = service.clone();
            set.spawn(async move { svc.cached_entries_at(now).await });
        }
        let mut first_ptr: Option<*const super::CachedTokenEntry> = None;
        while let Some(res) = set.join_next().await {
            let (entries, present_scopes) = res??;
            assert_eq!(entries.len(), 1);
            assert_ne!(present_scopes & ApiTokenScope::Admin.bit(), 0);
            let ptr = entries.as_ptr();
            if let Some(expected) = first_ptr {
                assert_eq!(ptr, expected, "cache hits should share one Arc allocation");
            } else {
                first_ptr = Some(ptr);
            }
        }
        assert_eq!(
            service.disk_read_count(),
            1,
            "concurrent misses must coalesce behind refresh_lock"
        );
        assert_eq!(
            service.resolve_principal(&token.token).await?,
            Some(AuthenticationPrincipal::SharedAdminApiKey)
        );
        database.close().await;
        Ok(())
    }
}
