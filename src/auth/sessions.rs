use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    application::user_access_rules::MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST,
    auth::{
        password::PasswordError,
        users::{UserRecord, UserStore, UserStoreError},
    },
    domain::ids::UserId,
    storage::{AuthCacheEpochSnapshot, Database, StorageError, UserAccessBlacklistIpRuleQuery},
};

use super::cache::{
    AccessRuleSnapshotCache, ExpiringCache, ParsedIpCidrCache, ip_cidrs_match_address,
};

const SESSION_LIFETIME_SECONDS: i64 = 30 * 24 * 60 * 60;

/// Device inventory timestamps (`user_devices.last_seen_at`) do not need second-level precision.
/// Upserting `user_devices` on every authenticated Web request (API calls plus every image load)
/// turns a single page load into dozens of concurrent SQLite write transactions, so keep an
/// in-process throttle aligned with [`crate::auth::emby`]'s 5-minute refresh window while still
/// writing immediately on login, on a new device, or when the client IP changes.
const WEB_DEVICE_OBSERVATION_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
const DEVICE_ACTIVITY_CACHE_MAX_ENTRIES: usize = 4_096;
const DEVICE_ACTIVITY_CACHE_RETENTION: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ObservedWebDevice {
    observed_at: Instant,
    remote_ip: Option<IpAddr>,
}

pub(crate) struct WebDeviceObservationClaim {
    user_id: String,
    device_id: String,
    claimed: ObservedWebDevice,
    previous: Option<ObservedWebDevice>,
}

#[derive(Debug, Default)]
struct WebDeviceActivityCache {
    by_user: HashMap<String, HashMap<String, ObservedWebDevice>>,
    total_entries: usize,
}

impl WebDeviceActivityCache {
    /// Atomically claims the right to persist a Web device observation when the device is new,
    /// its remote IP changed, or [`WEB_DEVICE_OBSERVATION_REFRESH_INTERVAL`] has elapsed.
    ///
    /// Returns `Some(previous)` when this caller won the claim (where `previous` is restored if
    /// the database write fails), or `None` when another caller already observed or claimed this
    /// `(user_id, device_id, remote_ip)` within the window.
    fn try_claim_observation(
        &mut self,
        user_id: &str,
        device_id: &str,
        remote_ip: Option<IpAddr>,
        now: Instant,
    ) -> Option<Option<ObservedWebDevice>> {
        let entry = ObservedWebDevice {
            observed_at: now,
            remote_ip,
        };
        if let Some(devices) = self.by_user.get_mut(user_id) {
            if let Some(existing) = devices.get_mut(device_id) {
                let due = existing.remote_ip != remote_ip
                    || now.saturating_duration_since(existing.observed_at)
                        >= WEB_DEVICE_OBSERVATION_REFRESH_INTERVAL;
                if !due {
                    return None;
                }
                let previous = std::mem::replace(existing, entry);
                return Some(Some(previous));
            }
            devices.insert(device_id.to_owned(), entry);
            self.total_entries = self.total_entries.saturating_add(1);
            self.prune(now);
            return Some(None);
        }
        let mut devices = HashMap::new();
        devices.insert(device_id.to_owned(), entry);
        self.by_user.insert(user_id.to_owned(), devices);
        self.total_entries = self.total_entries.saturating_add(1);
        self.prune(now);
        Some(None)
    }

    fn restore_observation(
        &mut self,
        user_id: &str,
        device_id: &str,
        claimed: ObservedWebDevice,
        previous: Option<ObservedWebDevice>,
    ) {
        let Some(devices) = self.by_user.get_mut(user_id) else {
            return;
        };
        if devices.get(device_id) != Some(&claimed) {
            return;
        }
        match previous {
            Some(prev) => {
                devices.insert(device_id.to_owned(), prev);
            }
            None => {
                if devices.remove(device_id).is_some() {
                    self.total_entries = self.total_entries.saturating_sub(1);
                }
                if devices.is_empty() {
                    self.by_user.remove(user_id);
                }
            }
        }
    }

    fn mark_observed(
        &mut self,
        user_id: &str,
        device_id: &str,
        remote_ip: Option<IpAddr>,
        now: Instant,
    ) {
        let entry = ObservedWebDevice {
            observed_at: now,
            remote_ip,
        };
        let inserted = if let Some(devices) = self.by_user.get_mut(user_id) {
            if let Some(existing) = devices.get_mut(device_id) {
                *existing = entry;
                false
            } else {
                devices.insert(device_id.to_owned(), entry);
                true
            }
        } else {
            let mut devices = HashMap::new();
            devices.insert(device_id.to_owned(), entry);
            self.by_user.insert(user_id.to_owned(), devices);
            true
        };
        if inserted {
            self.total_entries = self.total_entries.saturating_add(1);
            self.prune(now);
        }
    }

    fn prune(&mut self, now: Instant) {
        if self.total_entries <= DEVICE_ACTIVITY_CACHE_MAX_ENTRIES {
            return;
        }
        let mut remaining = 0usize;
        self.by_user.retain(|_, devices| {
            devices.retain(|_, entry| {
                now.saturating_duration_since(entry.observed_at) < DEVICE_ACTIVITY_CACHE_RETENTION
            });
            remaining = remaining.saturating_add(devices.len());
            !devices.is_empty()
        });
        if remaining > DEVICE_ACTIVITY_CACHE_MAX_ENTRIES {
            self.by_user.clear();
            self.total_entries = 0;
        } else {
            self.total_entries = remaining;
        }
    }
}

fn authenticated_session_from_stored(
    stored: crate::storage::StoredWebSession,
) -> Result<AuthenticatedSession, WebAuthError> {
    let id = stored
        .user_id
        .parse()
        .map_err(|error: uuid::Error| WebAuthError::InvalidUserId(error.to_string()))?;
    Ok(AuthenticatedSession {
        user: UserRecord {
            id,
            username_normalized: stored.username_normalized,
            display_name: stored.display_name,
            has_password: stored.has_password,
            is_disabled: stored.is_disabled,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin: stored.is_admin,
            can_manage_server: stored.can_manage_server,
            can_remote_access: stored.can_remote_access,
            can_download: stored.can_download,
            last_login_at: stored.last_login_at,
            last_activity_at: stored.last_activity_at,
        },
        csrf_token_hash: stored.csrf_token_hash,
        device_id: stored.device_id,
    })
}

/// Outcome of resolving a web request principal.
pub(crate) enum PrincipalResolution {
    Unauthenticated,
    /// A device or client rule blocks this session.
    AccessDenied,
    Session(Box<AuthenticatedSession>),
}

/// A resolved web session, cached so a page load does not re-read the credential per connection.
///
/// The access rules are deliberately *not* part of this value: they are re-read on every request
/// (one query) and evaluated against the address the access-IP resolver produced. The rule tables
/// are the only ACL input that can change without any product code path, so keeping them out of
/// the cache means no rule change can ever be served stale.
struct CachedWebPrincipal {
    session: AuthenticatedSession,
    user_id: String,
    /// Captured before the session row was read; a hit is only served while it is still current.
    snapshot: AuthCacheEpochSnapshot,
}

#[derive(Clone)]
pub struct WebAuthService {
    database: Database,
    users: UserStore,
    principal_cache: Arc<ExpiringCache<CachedWebPrincipal>>,
    ip_cidr_cache: Arc<ParsedIpCidrCache>,
    rule_snapshot_cache: Arc<AccessRuleSnapshotCache>,
    device_activity_cache: Arc<Mutex<WebDeviceActivityCache>>,
}

impl WebAuthService {
    pub fn new(database: Database) -> Result<Self, PasswordError> {
        let ip_cidr_cache = Arc::new(ParsedIpCidrCache::default());
        Ok(Self {
            users: UserStore::new(database.clone())?,
            principal_cache: Arc::new(ExpiringCache::default()),
            rule_snapshot_cache: Arc::new(AccessRuleSnapshotCache::with_parsed_cidrs(Arc::clone(
                &ip_cidr_cache,
            ))),
            ip_cidr_cache,
            device_activity_cache: Arc::new(Mutex::new(WebDeviceActivityCache::default())),
            database,
        })
    }

    pub fn user_store(&self) -> &UserStore {
        &self.users
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<LoginSession>, WebAuthError> {
        self.login_with_device(username, password, None).await
    }

    pub async fn login_with_device(
        &self,
        username: &str,
        password: &str,
        device_id: Option<&str>,
    ) -> Result<Option<LoginSession>, WebAuthError> {
        self.login_with_device_and_ip(username, password, device_id, None)
            .await
    }

    pub async fn login_with_device_and_ip(
        &self,
        username: &str,
        password: &str,
        device_id: Option<&str>,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<LoginSession>, WebAuthError> {
        let Some(user) = self.users.authenticate(username, password).await? else {
            return Ok(None);
        };
        if self
            .is_user_access_blacklisted(&user.id.to_string(), device_id)
            .await?
        {
            return Err(WebAuthError::AccessDenied);
        }
        if self
            .is_user_ip_blacklisted(&user.id.to_string(), client_ip)
            .await?
        {
            return Err(WebAuthError::AccessDenied);
        }
        let session_token = generate_token()?;
        let csrf_token = generate_token()?;
        let session_id = UserId::new();
        let session_id = session_id.to_string();
        let user_id = user.id.to_string();
        let session_token_hash = hash_token(&session_token);
        let csrf_token_hash = hash_token(&csrf_token);
        match device_id {
            Some(device_id) => {
                self.database
                    .create_web_session_with_device(
                        &session_id,
                        &user_id,
                        &session_token_hash,
                        &csrf_token_hash,
                        Some(device_id),
                        SESSION_LIFETIME_SECONDS,
                    )
                    .await?;
            }
            None => {
                self.database
                    .create_web_session(
                        &session_id,
                        &user_id,
                        &session_token_hash,
                        &csrf_token_hash,
                        SESSION_LIFETIME_SECONDS,
                    )
                    .await?;
            }
        }

        Ok(Some(LoginSession {
            session_token,
            csrf_token,
            user,
        }))
    }

    pub async fn is_user_access_blacklisted(
        &self,
        user_id: &str,
        device_id: Option<&str>,
    ) -> Result<bool, WebAuthError> {
        Ok(self
            .database
            .user_access_blacklist_matches(crate::storage::UserAccessBlacklistRuleMatchQuery {
                user_id,
                device_id,
                client_name: Some("lux web"),
            })
            .await?)
    }

    pub(crate) async fn find_user_id_by_username(
        &self,
        username: &str,
    ) -> Result<Option<String>, WebAuthError> {
        Ok(self
            .users
            .find_by_username(username)
            .await?
            .map(|user| user.id.to_string()))
    }

    pub async fn change_password(
        &self,
        user_id: &UserId,
        current_password: &str,
        new_password: &str,
        keep_session_token_hash: Option<&[u8]>,
        keep_access_token_hash: Option<&[u8]>,
    ) -> Result<bool, WebAuthError> {
        Ok(self
            .users
            .change_password(
                user_id,
                current_password,
                new_password,
                keep_session_token_hash,
                keep_access_token_hash,
            )
            .await?)
    }

    /// Hash of a raw web session token, used to keep the caller's session on password change.
    pub(crate) fn session_token_hash(token: &str) -> Vec<u8> {
        hash_token(token)
    }

    pub async fn resolve(
        &self,
        session_token: &str,
    ) -> Result<Option<AuthenticatedSession>, WebAuthError> {
        self.resolve_internal(session_token, None, false).await
    }

    pub async fn resolve_with_ip(
        &self,
        session_token: &str,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<AuthenticatedSession>, WebAuthError> {
        self.resolve_internal(session_token, client_ip, true).await
    }

    async fn resolve_internal(
        &self,
        session_token: &str,
        client_ip: Option<IpAddr>,
        enforce_ip_rules: bool,
    ) -> Result<Option<AuthenticatedSession>, WebAuthError> {
        let token_hash = hash_token(session_token);
        let Some(principal) = self.web_principal(&token_hash).await? else {
            return Ok(None);
        };
        if enforce_ip_rules
            && self
                .is_user_ip_blacklisted(&principal.user_id, client_ip)
                .await?
        {
            self.logout(session_token).await?;
            return Ok(None);
        }
        Ok(Some(principal.session.clone()))
    }

    /// Resolves a request principal and evaluates every access rule in a single rules query.
    ///
    /// IP rules log the session out (as before); device and client rules deny the request but
    /// keep the session, which is what the admin UI shows as a blocked client. The session row and
    /// the rule snapshot are cached for a few seconds; the rules are re-evaluated on every call
    /// against this request's address.
    pub(crate) async fn resolve_principal(
        &self,
        session_token: &str,
        client_ip: Option<IpAddr>,
    ) -> Result<PrincipalResolution, WebAuthError> {
        let token_hash = hash_token(session_token);
        let Some(principal) = self.web_principal(&token_hash).await? else {
            return Ok(PrincipalResolution::Unauthenticated);
        };
        let epochs = self.database.auth_cache();
        let rules_epoch = epochs.principal_snapshot().rules;
        let rule_snapshot = if let Some(cached) = self.rule_snapshot_cache.lookup(
            &principal.user_id,
            principal.session.device_id.as_deref(),
            Some("lux web"),
            rules_epoch,
        ) {
            cached
        } else {
            let (ip_rules, device_or_client_matched) = self
                .database
                .evaluate_user_access_blacklist_snapshot(
                    &principal.user_id,
                    principal.session.device_id.as_deref(),
                    Some("lux web"),
                    MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST as i64 + 1,
                )
                .await?;
            self.rule_snapshot_cache.store_raw(
                &principal.user_id,
                principal.session.device_id.as_deref(),
                Some("lux web"),
                rules_epoch,
                epochs.principal_snapshot().rules,
                &ip_rules,
                device_or_client_matched,
            )
        };
        let cidrs = rule_snapshot
            .ip_rules()
            .map_err(|_| WebAuthError::AccessRulesUnavailable)?;
        if !cidrs.is_empty() {
            let blocked = match client_ip {
                Some(client_ip) => ip_cidrs_match_address(cidrs, client_ip),
                // Without a resolvable client address the rule cannot be proven satisfied.
                None => true,
            };
            if blocked {
                self.logout(session_token).await?;
                return Ok(PrincipalResolution::Unauthenticated);
            }
        }
        if rule_snapshot.device_or_client_matched {
            return Ok(PrincipalResolution::AccessDenied);
        }
        Ok(PrincipalResolution::Session(Box::new(
            principal.session.clone(),
        )))
    }

    /// Reads and caches the session row; the rules are read separately on every request.
    async fn web_principal(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<Arc<CachedWebPrincipal>>, WebAuthError> {
        let epochs = self.database.auth_cache();
        if let Some(entry) = self.principal_cache.lookup(token_hash, Instant::now()) {
            let principal = entry.value();
            if epochs.principal_is_current(principal.snapshot) {
                return Ok(Some(principal));
            }
        }
        // Capture the epochs before reading: if anything invalidates them while the queries below
        // run, the snapshot is stale and the value is not cached.
        let snapshot = epochs.principal_snapshot();
        let Some(stored) = self.database.find_web_session(token_hash).await? else {
            return Ok(None);
        };
        if stored.is_disabled {
            return Ok(None);
        }
        let session = authenticated_session_from_stored(stored)?;
        let user_id = session.user.id.to_string();
        if epochs.principal_is_current(snapshot) {
            self.principal_cache.store(
                token_hash.to_vec(),
                CachedWebPrincipal {
                    session: session.clone(),
                    user_id: user_id.clone(),
                    snapshot,
                },
                Instant::now(),
            );
        }
        Ok(Some(Arc::new(CachedWebPrincipal {
            session,
            user_id,
            snapshot,
        })))
    }

    async fn is_user_ip_blacklisted(
        &self,
        user_id: &str,
        client_ip: Option<IpAddr>,
    ) -> Result<bool, WebAuthError> {
        let rules = self
            .database
            .list_user_access_ip_blacklist_rule_values(UserAccessBlacklistIpRuleQuery {
                user_id,
                limit: 201,
            })
            .await?;
        if rules.len() > MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST {
            return Err(WebAuthError::AccessRulesUnavailable);
        }
        if rules.is_empty() {
            return Ok(false);
        }
        let Some(client_ip) = client_ip else {
            return Ok(true);
        };
        self.ip_cidr_cache
            .matches_address(client_ip, rules.iter().map(String::as_str))
            .map_err(|_| WebAuthError::AccessRulesUnavailable)
    }

    pub(crate) fn try_claim_device_observation(
        &self,
        user_id: &str,
        device_id: &str,
        remote_ip: Option<IpAddr>,
    ) -> Option<WebDeviceObservationClaim> {
        let now = Instant::now();
        self.with_device_activity_cache(|cache| {
            cache
                .try_claim_observation(user_id, device_id, remote_ip, now)
                .map(|previous| WebDeviceObservationClaim {
                    user_id: user_id.to_owned(),
                    device_id: device_id.to_owned(),
                    claimed: ObservedWebDevice {
                        observed_at: now,
                        remote_ip,
                    },
                    previous,
                })
        })
    }

    pub(crate) fn restore_device_observation(&self, claim: WebDeviceObservationClaim) {
        self.with_device_activity_cache(|cache| {
            cache.restore_observation(
                &claim.user_id,
                &claim.device_id,
                claim.claimed,
                claim.previous,
            )
        });
    }

    pub(crate) fn mark_device_observed(
        &self,
        user_id: &str,
        device_id: &str,
        remote_ip: Option<IpAddr>,
    ) {
        let now = Instant::now();
        self.with_device_activity_cache(|cache| {
            cache.mark_observed(user_id, device_id, remote_ip, now)
        });
    }

    fn with_device_activity_cache<T>(
        &self,
        action: impl FnOnce(&mut WebDeviceActivityCache) -> T,
    ) -> T {
        let mut cache = self
            .device_activity_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        action(&mut cache)
    }

    pub async fn logout(&self, session_token: &str) -> Result<(), WebAuthError> {
        self.database
            .revoke_web_session(&hash_token(session_token))
            .await?;
        Ok(())
    }

    pub async fn list_sessions(
        &self,
        user_id: &UserId,
        current_session_token: &str,
    ) -> Result<Vec<WebSessionSummary>, WebAuthError> {
        Ok(self
            .database
            .list_web_session_summaries(&user_id.to_string(), &hash_token(current_session_token))
            .await?
            .into_iter()
            .map(|session| WebSessionSummary {
                id: session.id,
                created_at: session.created_at,
                updated_at: session.updated_at,
                expires_at: session.expires_at,
                last_seen_at: session.last_seen_at,
                is_current: session.is_current,
            })
            .collect())
    }

    pub async fn list_user_sessions_for_admin(
        &self,
        user_id: &str,
        current_session_token: Option<&str>,
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<WebSessionSummary>, i64), WebAuthError> {
        let current_token_hash = current_session_token.map(hash_token).unwrap_or_default();
        let (sessions, total_count) = self
            .database
            .list_web_session_summaries_page(user_id, &current_token_hash, page_size, offset)
            .await?;
        Ok((
            sessions
                .into_iter()
                .map(|session| WebSessionSummary {
                    id: session.id,
                    created_at: session.created_at,
                    updated_at: session.updated_at,
                    expires_at: session.expires_at,
                    last_seen_at: session.last_seen_at,
                    is_current: session.is_current,
                })
                .collect(),
            total_count,
        ))
    }

    pub async fn is_current_session_for_admin(
        &self,
        user_id: &str,
        session_id: &str,
        current_session_token: &str,
    ) -> Result<bool, WebAuthError> {
        Ok(self
            .database
            .is_active_web_session_token(user_id, session_id, &hash_token(current_session_token))
            .await?)
    }

    pub async fn revoke_session(
        &self,
        user_id: &UserId,
        session_id: &str,
    ) -> Result<bool, WebAuthError> {
        Ok(self
            .database
            .revoke_web_session_by_id(&user_id.to_string(), session_id)
            .await?)
    }

    pub fn verify_csrf(&self, session: &AuthenticatedSession, csrf_token: &str) -> bool {
        hash_token(csrf_token)
            .as_slice()
            .ct_eq(&session.csrf_token_hash)
            .into()
    }
}

#[derive(Clone, Debug)]
pub struct LoginSession {
    pub session_token: String,
    pub csrf_token: String,
    pub user: UserRecord,
}

#[derive(Clone, Debug)]
pub struct WebSessionSummary {
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
    pub last_seen_at: Option<i64>,
    pub is_current: bool,
}

#[derive(Clone, Debug)]
pub struct AuthenticatedSession {
    pub user: UserRecord,
    csrf_token_hash: Vec<u8>,
    pub(crate) device_id: Option<String>,
}

fn generate_token() -> Result<String, WebAuthError> {
    let mut bytes = [0_u8; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| WebAuthError::TokenGeneration(error.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

#[derive(Debug)]
pub enum WebAuthError {
    AccessDenied,
    AccessRulesUnavailable,
    InvalidUserId(String),
    Password(PasswordError),
    Storage(StorageError),
    TokenGeneration(String),
    UserStore(UserStoreError),
}

impl From<PasswordError> for WebAuthError {
    fn from(error: PasswordError) -> Self {
        Self::Password(error)
    }
}

impl From<StorageError> for WebAuthError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<UserStoreError> for WebAuthError {
    fn from(error: UserStoreError) -> Self {
        Self::UserStore(error)
    }
}

impl std::fmt::Display for WebAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccessDenied => formatter.write_str("access denied by account policy"),
            Self::AccessRulesUnavailable => formatter.write_str("access rules are unavailable"),
            Self::InvalidUserId(error) => write!(formatter, "stored user ID is invalid: {error}"),
            Self::Password(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
            Self::TokenGeneration(error) => write!(formatter, "token generation failed: {error}"),
            Self::UserStore(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for WebAuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Password(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::UserStore(error) => Some(error),
            Self::AccessDenied
            | Self::AccessRulesUnavailable
            | Self::InvalidUserId(_)
            | Self::TokenGeneration(_) => None,
        }
    }
}

#[cfg(test)]
mod principal_tests {
    use super::{PrincipalResolution, WebAuthService};
    use crate::{
        application::setup::SetupService,
        config::Config,
        storage::{Database, NewUserAccessBlacklistRule},
    };

    async fn fixture()
    -> Result<(Database, WebAuthService, String, String), Box<dyn std::error::Error>> {
        let temp = Box::leak(Box::new(tempfile::tempdir()?));
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        })
        .await?;
        let admin = SetupService::new(database.clone())?
            .complete("Admin", "Admin", "admin password")
            .await?;
        let service = WebAuthService::new(database.clone())?;
        let session = service
            .login_with_device("admin", "admin password", Some("device-1"))
            .await?
            .ok_or("login failed")?;
        Ok((
            database,
            service,
            session.session_token,
            admin.id.to_string(),
        ))
    }

    async fn fixture_regular_user()
    -> Result<(Database, WebAuthService, String, String), Box<dyn std::error::Error>> {
        let (database, service, _admin_token, _admin_id) = fixture().await?;
        let user = crate::auth::users::UserStore::new(database.clone())?
            .create_user("cache-member", "Cache Member", "member password", false)
            .await?;
        let session = service
            .login_with_device("cache-member", "member password", Some("device-2"))
            .await?
            .ok_or("member login failed")?;
        Ok((
            database,
            service,
            session.session_token,
            user.id.to_string(),
        ))
    }

    async fn add_rule(database: &Database, user_id: &str, rule_type: &str, value: &str) {
        add_rule_for(database, Some(user_id), rule_type, value).await;
    }

    async fn add_global_rule(database: &Database, rule_type: &str, value: &str) {
        add_rule_for(database, None, rule_type, value).await;
    }

    async fn add_rule_for(
        database: &Database,
        user_id: Option<&str>,
        rule_type: &str,
        value: &str,
    ) {
        let id = match user_id {
            Some(_) => format!("rule-{rule_type}-{value}"),
            None => format!("global-rule-{rule_type}-{value}"),
        };
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id: Box::leak(id.into_boxed_str()),
                user_id,
                rule_type,
                match_value: value,
                is_enabled: true,
                created_by: user_id,
                created_at: 1,
            })
            .await
            .expect("rule insert");
    }

    #[tokio::test]
    async fn principal_resolution_evaluates_device_and_client_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        let ip = Some("127.0.0.1".parse().expect("loopback"));

        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));

        add_rule(&database, &user_id, "CLIENT", "lux web").await;
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::AccessDenied
        ));

        database
            .set_user_access_blacklist_rule_enabled(
                crate::storage::UserAccessBlacklistRuleScope::User(&user_id),
                "rule-CLIENT-lux web",
                false,
            )
            .await?;
        add_rule(&database, &user_id, "DEVICE", "device-1").await;
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::AccessDenied
        ));
        Ok(())
    }

    #[tokio::test]
    async fn principal_cache_serves_repeat_requests_and_logout_wins()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, _user_id) = fixture().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));

        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(
            database.query_count(),
            0,
            "the session and rule snapshot are both cached under the current epochs"
        );

        service.logout(&token).await?;
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Unauthenticated
        ));
        assert_eq!(
            database.query_count(),
            1,
            "a revoked session must be re-read instead of being answered from the cache"
        );
        Ok(())
    }

    #[tokio::test]
    async fn device_and_global_rule_changes_apply_to_the_very_next_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        add_rule(&database, &user_id, "DEVICE", "device-1").await;
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::AccessDenied
        ));
        assert!(
            database.query_count() > 0,
            "a device rule must apply to the very next request"
        );
        Ok(())
    }

    #[tokio::test]
    async fn global_rule_changes_apply_to_the_very_next_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, _user_id) = fixture().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        add_global_rule(&database, "CLIENT", "lux web").await;
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::AccessDenied
        ));
        assert!(
            database.query_count() > 0,
            "a global rule applies to every principal on the very next request"
        );

        database
            .set_user_access_blacklist_rule_enabled(
                crate::storage::UserAccessBlacklistRuleScope::Global,
                "global-rule-CLIENT-lux web",
                false,
            )
            .await?;
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert!(database.query_count() > 0);
        Ok(())
    }

    #[tokio::test]
    async fn ip_rule_changes_apply_to_the_very_next_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        add_rule(&database, &user_id, "IP_CIDR", "127.0.0.0/8").await;
        assert!(
            matches!(
                service.resolve_principal(&token, ip).await?,
                PrincipalResolution::Unauthenticated
            ),
            "a new IP rule must block (and log out) the very next request"
        );
        Ok(())
    }

    #[tokio::test]
    async fn principal_cache_is_invalidated_by_account_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::UpdateUser;

        let (database, service, token, user_id) = fixture_regular_user().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        database
            .update_user(
                &user_id,
                UpdateUser {
                    display_name: None,
                    password_hash: None,
                    has_password: None,
                    is_disabled: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Unauthenticated
        ));
        assert!(
            database.query_count() > 0,
            "disabling a user must apply to the very next request"
        );
        Ok(())
    }

    #[tokio::test]
    async fn principal_cache_is_invalidated_by_password_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture_regular_user().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        assert!(
            service
                .change_password(
                    &user_id.parse::<crate::domain::ids::UserId>()?,
                    "member password",
                    "changed password",
                    None,
                    None,
                )
                .await?
        );
        database.reset_query_count();
        assert!(
            matches!(
                service.resolve_principal(&token, ip).await?,
                PrincipalResolution::Unauthenticated
            ),
            "a password change revokes the sessions on the very next request"
        );
        assert!(database.query_count() > 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn principal_cache_is_invalidated_by_user_deletion()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture_regular_user().await?;
        let ip = Some("127.0.0.1".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        assert!(database.delete_user(&user_id).await?);
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, ip).await?,
            PrincipalResolution::Unauthenticated
        ));
        assert!(database.query_count() > 0);
        Ok(())
    }

    #[tokio::test]
    async fn cached_rules_still_evaluate_each_request_address()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        add_rule(&database, &user_id, "IP_CIDR", "10.0.0.1/32").await;
        let allowed = Some("10.0.0.2".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, allowed).await?,
            PrincipalResolution::Session(_)
        ));
        database.reset_query_count();
        assert!(matches!(
            service.resolve_principal(&token, allowed).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(database.query_count(), 0);

        assert!(
            matches!(
                service
                    .resolve_principal(&token, Some("10.0.0.1".parse()?))
                    .await?,
                PrincipalResolution::Unauthenticated
            ),
            "the cached rule list must be evaluated against this request's address"
        );
        Ok(())
    }

    #[tokio::test]
    async fn resolve_principal_reuses_parsed_cidrs_and_reflects_rule_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        add_rule(&database, &user_id, "IP_CIDR", "198.51.100.0/24").await;
        let allowed = Some("192.0.2.10".parse()?);

        assert!(matches!(
            service.resolve_principal(&token, allowed).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(service.ip_cidr_cache.len(), 1);

        assert!(matches!(
            service.resolve_principal(&token, allowed).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(service.ip_cidr_cache.len(), 1);

        // Adding a new IP rule via Database takes effect on the very next request.
        add_rule(&database, &user_id, "IP_CIDR", "192.0.2.0/24").await;
        assert!(matches!(
            service.resolve_principal(&token, allowed).await?,
            PrincipalResolution::Unauthenticated
        ));
        assert_eq!(service.ip_cidr_cache.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn principal_resolution_logs_out_on_a_matching_ip_rule()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        add_rule(&database, &user_id, "IP_CIDR", "127.0.0.1/32").await;
        assert!(matches!(
            service
                .resolve_principal(&token, Some("127.0.0.1".parse()?))
                .await?,
            PrincipalResolution::Unauthenticated
        ));
        assert!(
            service
                .resolve_principal(&token, Some("127.0.0.1".parse()?))
                .await
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn web_device_observation_claims_atomically_and_restores_on_failure() {
        use super::{
            ObservedWebDevice, WEB_DEVICE_OBSERVATION_REFRESH_INTERVAL, WebDeviceActivityCache,
        };
        use std::net::IpAddr;
        use std::time::{Duration, Instant};

        let mut cache = WebDeviceActivityCache::default();
        let start = Instant::now();
        let loopback: IpAddr = "127.0.0.1".parse().expect("loopback ip");
        let lan: IpAddr = "10.0.0.2".parse().expect("lan ip");

        // First request claims atomically; a concurrent request for the same tuple is suppressed.
        assert_eq!(
            cache.try_claim_observation("user-1", "device-1", Some(loopback), start),
            Some(None)
        );
        assert_eq!(
            cache.try_claim_observation(
                "user-1",
                "device-1",
                Some(loopback),
                start + Duration::from_secs(60),
            ),
            None
        );

        // Rolling back a failed first claim removes the entry and decrements the count.
        let initial_claim = ObservedWebDevice {
            observed_at: start,
            remote_ip: Some(loopback),
        };
        cache.restore_observation("user-1", "device-1", initial_claim, None);
        assert_eq!(cache.total_entries, 0);
        assert_eq!(
            cache.try_claim_observation("user-1", "device-1", Some(loopback), start),
            Some(None)
        );

        // A changed remote IP or different device claims immediately.
        let ip_change_at = start + Duration::from_secs(1);
        assert_eq!(
            cache.try_claim_observation("user-1", "device-1", Some(lan), ip_change_at),
            Some(Some(initial_claim))
        );
        // Rolling back restores the prior IP/timestamp so the IP change retries.
        cache.restore_observation(
            "user-1",
            "device-1",
            ObservedWebDevice {
                observed_at: ip_change_at,
                remote_ip: Some(lan),
            },
            Some(initial_claim),
        );
        assert_eq!(
            cache.try_claim_observation("user-1", "device-1", Some(lan), ip_change_at),
            Some(Some(initial_claim))
        );
        // A stale rollback from an older claim never overwrites the newer entry.
        cache.restore_observation("user-1", "device-1", initial_claim, None);
        assert_eq!(
            cache.try_claim_observation("user-1", "device-1", Some(lan), ip_change_at),
            None
        );

        assert_eq!(
            cache.try_claim_observation("user-1", "device-2", Some(loopback), ip_change_at),
            Some(None)
        );
        // Once the refresh window elapses, the same (user, device, IP) becomes claimable again.
        let after_window = ip_change_at + WEB_DEVICE_OBSERVATION_REFRESH_INTERVAL;
        assert!(
            cache
                .try_claim_observation("user-1", "device-1", Some(lan), after_window)
                .is_some()
        );
    }

    #[test]
    fn web_device_activity_cache_stays_bounded() {
        use super::{DEVICE_ACTIVITY_CACHE_MAX_ENTRIES, WebDeviceActivityCache};
        use std::time::Instant;

        let mut cache = WebDeviceActivityCache::default();
        let now = Instant::now();
        for index in 0..=DEVICE_ACTIVITY_CACHE_MAX_ENTRIES {
            cache.mark_observed("user-1", &format!("device-{index}"), None, now);
        }
        assert!(cache.total_entries <= DEVICE_ACTIVITY_CACHE_MAX_ENTRIES);
    }

    #[tokio::test]
    async fn resolve_and_resolve_with_ip_reuse_principal_and_cidr_caches()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        let allowed_ip = Some("192.0.2.10".parse()?);
        add_rule(&database, &user_id, "IP_CIDR", "198.51.100.0/24").await;

        // Populate principal_cache and ip_cidr_cache through resolve_principal.
        assert!(matches!(
            service.resolve_principal(&token, allowed_ip).await?,
            PrincipalResolution::Session(_)
        ));
        assert_eq!(service.ip_cidr_cache.len(), 1);

        // `resolve` hits principal_cache without hitting the database.
        database.reset_query_count();
        assert!(service.resolve(&token).await?.is_some());
        assert_eq!(database.query_count(), 0);

        // `resolve_with_ip` hits principal_cache and ip_cidr_cache while still running the
        // live IP blacklist rule query.
        database.reset_query_count();
        assert!(service.resolve_with_ip(&token, allowed_ip).await?.is_some());
        assert_eq!(database.query_count(), 1);
        assert_eq!(service.ip_cidr_cache.len(), 1);

        // Logout invalidates the cached credential immediately.
        service.logout(&token).await?;
        assert!(service.resolve(&token).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn resolve_principal_enforces_ip_rules_past_400_device_or_client_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, service, token, user_id) = fixture().await?;
        for index in 0..405 {
            add_rule(&database, &user_id, "CLIENT", &format!("client-{index:03}")).await;
        }
        add_rule(&database, &user_id, "IP_CIDR", "198.51.100.0/24").await;

        let allowed_ip = Some("192.0.2.10".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, allowed_ip).await?,
            PrincipalResolution::Session(_)
        ));

        let blocked_ip = Some("198.51.100.42".parse()?);
        assert!(matches!(
            service.resolve_principal(&token, blocked_ip).await?,
            PrincipalResolution::Unauthenticated
        ));
        Ok(())
    }
}
