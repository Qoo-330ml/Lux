use std::collections::HashSet;

use super::*;

#[derive(Clone)]
pub struct LocalNfoMetadataStore {
    pub(super) database: Database,
    pub(super) decoded: Arc<StdMutex<LocalNfoDecodeCache>>,
    envelopes: Arc<StdMutex<LocalNfoEnvelopeDecodeCache>>,
}

struct NfoEnvelopeValidity {
    source_fingerprint: Vec<u8>,
    bytes: i64,
    cache_stamp: Option<(Option<Vec<u8>>, i64)>,
}

impl NfoEnvelopeValidity {
    fn matches_db(
        &self,
        db_source_fingerprint: Option<&[u8]>,
        db_cache_fingerprint: Option<&[u8]>,
        db_bytes: i64,
        db_updated_at: i64,
    ) -> bool {
        if db_source_fingerprint != Some(self.source_fingerprint.as_slice())
            || db_bytes != self.bytes
        {
            return false;
        }
        match self.cache_stamp.as_ref() {
            Some((expected_cache_fp, expected_updated_at)) => {
                db_cache_fingerprint == expected_cache_fp.as_deref()
                    && db_updated_at == *expected_updated_at
            }
            None => db_cache_fingerprint == Some(self.source_fingerprint.as_slice()),
        }
    }
}

#[derive(Default)]
struct LocalNfoEnvelopeDecodeCache {
    entries: HashMap<String, CachedNfoEnvelope>,
    order: VecDeque<(String, u64)>,
    next_generation: u64,
}

struct CachedNfoEnvelope {
    validity: NfoEnvelopeValidity,
    details: Arc<LocalNfoDetails>,
    semantic_fingerprint: Option<Vec<u8>>,
    relation_fingerprint: Option<Vec<u8>>,
    generation: u64,
}

impl LocalNfoEnvelopeDecodeCache {
    fn contains(&self, item_id: &str) -> bool {
        self.entries.contains_key(item_id)
    }

    #[allow(clippy::type_complexity)]
    fn get_arc_if_matching(
        &mut self,
        item_id: &str,
        db_source_fingerprint: Option<&[u8]>,
        db_cache_fingerprint: Option<&[u8]>,
        db_bytes: i64,
        db_updated_at: i64,
    ) -> Option<(
        Arc<LocalNfoDetails>,
        Vec<u8>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
    )> {
        let (result, generation) = {
            let entry = self.entries.get_mut(item_id)?;
            if !entry.validity.matches_db(
                db_source_fingerprint,
                db_cache_fingerprint,
                db_bytes,
                db_updated_at,
            ) {
                return None;
            }
            if entry.validity.cache_stamp.is_none() {
                entry.validity.cache_stamp =
                    Some((db_cache_fingerprint.map(<[u8]>::to_vec), db_updated_at));
            }
            self.next_generation = self.next_generation.wrapping_add(1);
            entry.generation = self.next_generation;
            (
                (
                    Arc::clone(&entry.details),
                    entry.validity.source_fingerprint.clone(),
                    entry.semantic_fingerprint.clone(),
                    entry.relation_fingerprint.clone(),
                ),
                entry.generation,
            )
        };
        self.order.push_back((item_id.to_owned(), generation));
        self.compact_order_if_bloated();
        Some(result)
    }

    #[allow(clippy::type_complexity)]
    fn get_if_matching(
        &mut self,
        item_id: &str,
        db_source_fingerprint: Option<&[u8]>,
        db_cache_fingerprint: Option<&[u8]>,
        db_bytes: i64,
        db_updated_at: i64,
    ) -> Option<(LocalNfoDetails, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)> {
        self.get_arc_if_matching(
            item_id,
            db_source_fingerprint,
            db_cache_fingerprint,
            db_bytes,
            db_updated_at,
        )
        .map(|(details, source_fp, semantic_fp, relation_fp)| {
            ((*details).clone(), source_fp, semantic_fp, relation_fp)
        })
    }

    fn insert(
        &mut self,
        item_id: &str,
        validity: NfoEnvelopeValidity,
        decoded: &DecodedLocalNfoCache,
    ) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.entries.insert(
            item_id.to_owned(),
            CachedNfoEnvelope {
                validity,
                details: Arc::new(decoded.details.clone()),
                semantic_fingerprint: decoded.semantic_fingerprint.clone(),
                relation_fingerprint: decoded.relation_fingerprint.clone(),
                generation,
            },
        );
        self.order.push_back((item_id.to_owned(), generation));
        while self.entries.len() > NFO_DECODE_CACHE_CAPACITY {
            let Some((oldest_key, oldest_gen)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest_key)
                .is_some_and(|entry| entry.generation == oldest_gen)
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.compact_order_if_bloated();
    }

    fn forget(&mut self, item_id: &str) {
        self.entries.remove(item_id);
    }

    fn compact_order_if_bloated(&mut self) {
        if self.order.len() <= NFO_DECODE_CACHE_CAPACITY * 4 {
            return;
        }
        let entries = &self.entries;
        self.order.retain(|(key, generation)| {
            entries
                .get(key)
                .is_some_and(|entry| entry.generation == *generation)
        });
    }
}

mod compact_fingerprint_serde {
    use serde::{Deserializer, Serializer, de};

    pub(super) fn serialize<S>(value: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(bytes) => {
                let mut hex = String::with_capacity(bytes.len() * 2);
                for byte in bytes {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{byte:02x}");
                }
                serializer.serialize_str(&hex)
            }
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FingerprintVisitor;

        impl<'de> de::Visitor<'de> for FingerprintVisitor {
            type Value = Option<Vec<u8>>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a hex string, a byte array, or null")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(None)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(None)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if value.len() % 2 != 0 {
                    return Err(E::custom("fingerprint hex string has odd length"));
                }
                let mut bytes = Vec::with_capacity(value.len() / 2);
                for pair in value.as_bytes().as_chunks::<2>().0 {
                    let pair_str = std::str::from_utf8(pair)
                        .map_err(|_| E::custom("fingerprint hex contains invalid utf-8"))?;
                    let byte = u8::from_str_radix(pair_str, 16)
                        .map_err(|_| E::custom("fingerprint hex contains non-hex characters"))?;
                    bytes.push(byte);
                }
                Ok(Some(bytes))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(32).min(128));
                while let Some(byte) = seq.next_element::<u8>()? {
                    bytes.push(byte);
                }
                Ok(Some(bytes))
            }
        }

        deserializer.deserialize_any(FingerprintVisitor)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LocalNfoCacheEnvelope {
    pub(super) schema_version: u8,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "compact_fingerprint_serde::serialize"
    )]
    pub(super) semantic_fingerprint: Option<Vec<u8>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "compact_fingerprint_serde::serialize"
    )]
    pub(super) relation_fingerprint: Option<Vec<u8>>,
    pub(super) details: LocalNfoDetails,
}

struct CompactFingerprintField(Option<Vec<u8>>);

impl<'de> serde::Deserialize<'de> for CompactFingerprintField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        compact_fingerprint_serde::deserialize(deserializer).map(Self)
    }
}

enum EnvelopeField {
    SchemaVersion,
    SemanticFingerprint,
    RelationFingerprint,
    Details,
    Other,
}

impl<'de> serde::Deserialize<'de> for EnvelopeField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FieldVisitor;

        impl serde::de::Visitor<'_> for FieldVisitor {
            type Value = EnvelopeField;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a local NFO cache field name")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(match value {
                    "schemaVersion" => EnvelopeField::SchemaVersion,
                    "semanticFingerprint" => EnvelopeField::SemanticFingerprint,
                    "relationFingerprint" => EnvelopeField::RelationFingerprint,
                    "details" => EnvelopeField::Details,
                    _ => EnvelopeField::Other,
                })
            }
        }

        deserializer.deserialize_identifier(FieldVisitor)
    }
}

enum SinglePassLocalNfoCache {
    Envelope(Box<DecodedLocalNfoCache>),
    UnsupportedSchemaVersion,
    LegacyFlat,
}

impl<'de> serde::Deserialize<'de> for SinglePassLocalNfoCache {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct CacheVisitor;

        impl<'de> serde::de::Visitor<'de> for CacheVisitor {
            type Value = SinglePassLocalNfoCache;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a local NFO cache JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut schema_version: Option<u8> = None;
                let mut semantic_fingerprint: Option<Option<Vec<u8>>> = None;
                let mut relation_fingerprint: Option<Option<Vec<u8>>> = None;
                let mut details: Option<LocalNfoDetails> = None;
                let mut saw_other = false;

                while let Some(key) = map.next_key::<EnvelopeField>()? {
                    match key {
                        EnvelopeField::SchemaVersion => {
                            if schema_version.is_some() {
                                return Err(serde::de::Error::duplicate_field("schemaVersion"));
                            }
                            schema_version = Some(map.next_value::<u8>()?);
                        }
                        EnvelopeField::SemanticFingerprint => {
                            if semantic_fingerprint.is_some() {
                                return Err(serde::de::Error::duplicate_field(
                                    "semanticFingerprint",
                                ));
                            }
                            semantic_fingerprint =
                                Some(map.next_value::<CompactFingerprintField>()?.0);
                        }
                        EnvelopeField::RelationFingerprint => {
                            if relation_fingerprint.is_some() {
                                return Err(serde::de::Error::duplicate_field(
                                    "relationFingerprint",
                                ));
                            }
                            relation_fingerprint =
                                Some(map.next_value::<CompactFingerprintField>()?.0);
                        }
                        EnvelopeField::Details => {
                            if details.is_some() {
                                return Err(serde::de::Error::duplicate_field("details"));
                            }
                            if schema_version
                                .is_some_and(|version| version != LOCAL_NFO_CACHE_SCHEMA_VERSION)
                            {
                                let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            } else {
                                details = Some(map.next_value::<LocalNfoDetails>()?);
                            }
                        }
                        EnvelopeField::Other => {
                            saw_other = true;
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }

                match schema_version {
                    Some(version) if version != LOCAL_NFO_CACHE_SCHEMA_VERSION => {
                        Ok(SinglePassLocalNfoCache::UnsupportedSchemaVersion)
                    }
                    Some(_) => {
                        let details =
                            details.ok_or_else(|| serde::de::Error::missing_field("details"))?;
                        let semantic_fingerprint = semantic_fingerprint
                            .flatten()
                            .filter(|fingerprint| valid_nfo_content_fingerprint(fingerprint));
                        let relation_fingerprint = relation_fingerprint
                            .flatten()
                            .filter(|fingerprint| valid_nfo_content_fingerprint(fingerprint));
                        Ok(SinglePassLocalNfoCache::Envelope(Box::new(
                            DecodedLocalNfoCache {
                                details,
                                semantic_fingerprint,
                                relation_fingerprint,
                            },
                        )))
                    }
                    None if !saw_other
                        && semantic_fingerprint.is_none()
                        && relation_fingerprint.is_none()
                        && details.is_none() =>
                    {
                        Ok(SinglePassLocalNfoCache::Envelope(Box::new(
                            DecodedLocalNfoCache {
                                details: LocalNfoDetails::default(),
                                semantic_fingerprint: None,
                                relation_fingerprint: None,
                            },
                        )))
                    }
                    None => Ok(SinglePassLocalNfoCache::LegacyFlat),
                }
            }
        }

        deserializer.deserialize_map(CacheVisitor)
    }
}

pub(super) struct DecodedLocalNfoCache {
    pub(super) details: LocalNfoDetails,
    pub(super) semantic_fingerprint: Option<Vec<u8>>,
    pub(super) relation_fingerprint: Option<Vec<u8>>,
}

#[derive(Debug)]
pub(super) enum DecodeLocalNfoCacheError {
    UnsupportedSchemaVersion,
    Malformed(String),
}

pub(super) fn decode_local_nfo_cache(
    json: &str,
) -> Result<DecodedLocalNfoCache, DecodeLocalNfoCacheError> {
    match serde_json::from_str::<SinglePassLocalNfoCache>(json)
        .map_err(|error| DecodeLocalNfoCacheError::Malformed(error.to_string()))?
    {
        SinglePassLocalNfoCache::Envelope(decoded) => Ok(*decoded),
        SinglePassLocalNfoCache::UnsupportedSchemaVersion => {
            Err(DecodeLocalNfoCacheError::UnsupportedSchemaVersion)
        }
        SinglePassLocalNfoCache::LegacyFlat => serde_json::from_str::<LocalNfoDetails>(json)
            .map(|details| DecodedLocalNfoCache {
                details,
                semantic_fingerprint: None,
                relation_fingerprint: None,
            })
            .map_err(|error| DecodeLocalNfoCacheError::Malformed(error.to_string())),
    }
}

pub(crate) fn local_nfo_details_from_cache_json(json: &str) -> Option<LocalNfoDetails> {
    decode_local_nfo_cache(json)
        .ok()
        .map(|decoded| decoded.details)
}

pub(crate) fn encode_local_nfo_cache(
    details: &LocalNfoDetails,
    semantic_fingerprint: Option<&[u8]>,
    relation_fingerprint: Option<&[u8]>,
) -> Result<String, LocalNfoMetadataStoreError> {
    serde_json::to_string(&LocalNfoCacheEnvelope {
        schema_version: LOCAL_NFO_CACHE_SCHEMA_VERSION,
        semantic_fingerprint: semantic_fingerprint.map(<[u8]>::to_vec),
        relation_fingerprint: relation_fingerprint.map(<[u8]>::to_vec),
        details: details.clone(),
    })
    .map_err(|error| LocalNfoMetadataStoreError::Serialization(error.to_string()))
}

#[cfg(test)]
pub(crate) use crate::storage::payload_compaction::compact_local_nfo_cache_json;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalNfoMetadataState {
    pub has_snapshot: bool,
    pub source_fingerprint: Option<Vec<u8>>,
}

impl LocalNfoMetadataStore {
    pub fn new(database: Database) -> Self {
        Self {
            database,
            decoded: Arc::new(StdMutex::new(LocalNfoDecodeCache::default())),
            envelopes: Arc::new(StdMutex::new(LocalNfoEnvelopeDecodeCache::default())),
        }
    }

    pub(super) fn lock_decoded(&self) -> std::sync::MutexGuard<'_, LocalNfoDecodeCache> {
        self.decoded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_envelopes(&self) -> std::sync::MutexGuard<'_, LocalNfoEnvelopeDecodeCache> {
        self.envelopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn cached_validity(&self, item_id: &str) -> Option<NfoValidity> {
        self.lock_decoded().validity(item_id)
    }

    pub(super) fn cached_details(
        &self,
        item_id: &str,
        validity: &NfoValidity,
    ) -> Option<LocalNfoDetails> {
        self.lock_decoded().get(item_id, validity)
    }

    pub(super) fn remember_details(
        &self,
        item_id: &str,
        validity: NfoValidity,
        details: &LocalNfoDetails,
    ) {
        if valid_nfo_content_fingerprint(&validity.0) {
            self.lock_decoded()
                .insert(item_id, validity, details.clone());
        }
    }

    fn has_cached_envelope(&self, item_id: &str) -> bool {
        self.lock_envelopes().contains(item_id)
    }

    #[allow(clippy::type_complexity)]
    fn cached_envelope_if_matching(
        &self,
        item_id: &str,
        db_source_fingerprint: Option<&[u8]>,
        db_cache_fingerprint: Option<&[u8]>,
        db_bytes: i64,
        db_updated_at: i64,
    ) -> Option<(LocalNfoDetails, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)> {
        self.lock_envelopes().get_if_matching(
            item_id,
            db_source_fingerprint,
            db_cache_fingerprint,
            db_bytes,
            db_updated_at,
        )
    }

    fn remember_envelope(
        &self,
        item_id: &str,
        validity: NfoEnvelopeValidity,
        decoded: &DecodedLocalNfoCache,
    ) {
        if valid_nfo_content_fingerprint(&validity.source_fingerprint) {
            self.lock_envelopes().insert(item_id, validity, decoded);
        }
    }

    pub(super) fn forget_details(&self, item_id: &str) {
        self.lock_decoded().forget(item_id);
        self.lock_envelopes().forget(item_id);
    }

    pub(crate) fn forget_item(&self, item_id: &str) {
        self.forget_details(item_id);
    }

    pub async fn write_item(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
        details: &LocalNfoDetails,
    ) -> Result<(), LocalNfoMetadataStoreError> {
        let json = serde_json::to_string(details)
            .map_err(|error| LocalNfoMetadataStoreError::Serialization(error.to_string()))?;
        if json.len() > MAX_LOCAL_NFO_BYTES {
            return Err(LocalNfoMetadataStoreError::TooLarge);
        }
        self.database
            .update_media_item_nfo_metadata(item_id, Some(&json), Some(source_fingerprint))
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?;
        self.forget_details(item_id);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn write_item_with_semantic_fingerprint(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
        semantic_fingerprint: Option<&[u8]>,
        relation_fingerprint: Option<&[u8]>,
        details: &LocalNfoDetails,
    ) -> Result<(), LocalNfoMetadataStoreError> {
        let json = encode_local_nfo_cache(details, semantic_fingerprint, relation_fingerprint)?;
        if json.len() > MAX_LOCAL_NFO_BYTES {
            return Err(LocalNfoMetadataStoreError::TooLarge);
        }
        self.database
            .update_media_item_nfo_metadata(item_id, Some(&json), Some(source_fingerprint))
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?;
        self.forget_details(item_id);
        Ok(())
    }

    pub async fn read_item(
        &self,
        item_id: &str,
    ) -> Result<Option<LocalNfoDetails>, LocalNfoMetadataStoreError> {
        if let Some(cached_validity) = self.cached_validity(item_id) {
            let current = self
                .database
                .media_item_nfo_validity(item_id)
                .await
                .map_err(LocalNfoMetadataStoreError::Storage)?;
            if current.as_ref() == Some(&cached_validity)
                && let Some(details) = self.cached_details(item_id, &cached_validity)
            {
                return Ok(Some(details));
            }
            self.forget_details(item_id);
        }
        let Some((json, fingerprint, bytes, updated_at)) = self
            .database
            .media_item_nfo_snapshot(item_id)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?
        else {
            self.forget_details(item_id);
            return Ok(None);
        };
        let details = self.decode_cached_nfo(item_id, &json).await?;
        if let Some(details) = details.as_ref()
            && let Some(fingerprint) = fingerprint
        {
            self.remember_details(item_id, (fingerprint, bytes, updated_at), details);
        }
        Ok(details)
    }

    /// Batch variant of [`Self::read_item`] for list endpoints.
    pub(crate) async fn read_items(
        &self,
        item_ids: &[String],
    ) -> Result<std::collections::HashMap<String, LocalNfoDetails>, LocalNfoMetadataStoreError>
    {
        if item_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let mut details = HashMap::with_capacity(item_ids.len());
        let cached = {
            let cache = self.lock_decoded();
            item_ids
                .iter()
                .filter_map(|item_id| {
                    cache
                        .validity(item_id)
                        .map(|validity| (item_id.clone(), validity))
                })
                .collect::<Vec<_>>()
        };
        if !cached.is_empty() {
            // One cheap column query tells us which decoded entries are still current.
            let cached_ids = cached
                .iter()
                .map(|(item_id, _)| item_id.clone())
                .collect::<Vec<_>>();
            let current = self
                .database
                .media_item_nfo_validities_batch(&cached_ids)
                .await
                .map_err(LocalNfoMetadataStoreError::Storage)?;
            let mut stale_ids = Vec::new();
            {
                let mut decoded_cache = self.lock_decoded();
                for (item_id, validity) in cached {
                    if current.get(&item_id) == Some(&validity)
                        && let Some(decoded) = decoded_cache.get(&item_id, &validity)
                    {
                        details.insert(item_id, decoded);
                    } else {
                        decoded_cache.forget(&item_id);
                        stale_ids.push(item_id);
                    }
                }
            }
            if !stale_ids.is_empty() {
                let mut envelope_cache = self.lock_envelopes();
                for item_id in &stale_ids {
                    envelope_cache.forget(item_id);
                }
            }
        }
        let pending = item_ids
            .iter()
            .filter(|item_id| !details.contains_key(*item_id))
            .cloned()
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(details);
        }
        let snapshots = self
            .database
            .media_item_nfo_snapshot_batch(&pending)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?;
        let mut to_remember = Vec::with_capacity(snapshots.len());
        for (item_id, (json, fingerprint, bytes, updated_at)) in snapshots {
            if let Some(decoded) = self.decode_cached_nfo(&item_id, &json).await? {
                if let Some(fingerprint) = fingerprint {
                    to_remember.push((
                        item_id.clone(),
                        (fingerprint, bytes, updated_at),
                        decoded.clone(),
                    ));
                }
                details.insert(item_id, decoded);
            }
        }
        if !to_remember.is_empty() {
            let mut decoded_cache = self.lock_decoded();
            for (item_id, validity, decoded) in to_remember {
                decoded_cache.insert(&item_id, validity, decoded);
            }
        }
        Ok(details)
    }

    pub(super) async fn decode_cached_nfo(
        &self,
        item_id: &str,
        json: &str,
    ) -> Result<Option<LocalNfoDetails>, LocalNfoMetadataStoreError> {
        if json.len() > MAX_LOCAL_NFO_BYTES {
            tracing::warn!(
                item_id,
                "derived local NFO cache is too large; clearing it for rebuild"
            );
            self.forget_details(item_id);
            self.database
                .clear_media_item_nfo_metadata_if_json(item_id, json)
                .await
                .map_err(LocalNfoMetadataStoreError::Storage)?;
            return Ok(None);
        }
        match decode_local_nfo_cache(json) {
            Ok(decoded) => Ok(Some(decoded.details)),
            Err(error) => {
                self.forget_details(item_id);
                self.clear_stale_or_malformed_cache(item_id, json, error)
                    .await?;
                Ok(None)
            }
        }
    }

    pub(super) async fn clear_stale_or_malformed_cache(
        &self,
        item_id: &str,
        json: &str,
        error: DecodeLocalNfoCacheError,
    ) -> Result<(), LocalNfoMetadataStoreError> {
        match error {
            DecodeLocalNfoCacheError::UnsupportedSchemaVersion => {
                tracing::debug!(
                    item_id,
                    "clearing outdated local NFO cache entry for schema rebuild"
                );
            }
            DecodeLocalNfoCacheError::Malformed(error) => {
                tracing::warn!(
                    item_id,
                    error = %error,
                    "derived local NFO cache is malformed; clearing it for rebuild"
                );
            }
        }
        self.database
            .clear_media_item_nfo_metadata_if_json(item_id, json)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)
    }

    pub async fn state(
        &self,
        item_id: &str,
    ) -> Result<LocalNfoMetadataState, LocalNfoMetadataStoreError> {
        let (has_snapshot, source_fingerprint) = self
            .database
            .media_item_nfo_metadata_state(item_id)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?;
        Ok(LocalNfoMetadataState {
            has_snapshot,
            source_fingerprint,
        })
    }

    pub async fn is_current(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
    ) -> Result<bool, LocalNfoMetadataStoreError> {
        let state = self.state(item_id).await?;
        if !state.has_snapshot || state.source_fingerprint.as_deref() != Some(source_fingerprint) {
            return Ok(false);
        }
        Ok(self.read_item(item_id).await?.is_some())
    }

    pub async fn is_usable(&self, item_id: &str) -> Result<bool, LocalNfoMetadataStoreError> {
        Ok(self.read_item_if_usable(item_id).await?.is_some())
    }

    pub async fn read_item_if_usable(
        &self,
        item_id: &str,
    ) -> Result<Option<LocalNfoDetails>, LocalNfoMetadataStoreError> {
        let state = self.state(item_id).await?;
        if !state.has_snapshot
            || !state
                .source_fingerprint
                .as_deref()
                .is_some_and(valid_nfo_content_fingerprint)
        {
            return Ok(None);
        }
        self.read_item(item_id).await
    }

    #[allow(clippy::type_complexity)]
    pub(crate) async fn read_item_if_usable_with_fingerprint(
        &self,
        item_id: &str,
    ) -> Result<
        Option<(LocalNfoDetails, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)>,
        LocalNfoMetadataStoreError,
    > {
        if self.has_cached_envelope(item_id) {
            let current = self
                .database
                .media_item_nfo_metadata_validity(item_id)
                .await
                .map_err(LocalNfoMetadataStoreError::Storage)?;
            let Some((db_source_fingerprint, db_cache_fingerprint, db_bytes, db_updated_at)) =
                current
            else {
                self.forget_details(item_id);
                return Ok(None);
            };
            if let Some(cached) = self.cached_envelope_if_matching(
                item_id,
                db_source_fingerprint.as_deref(),
                db_cache_fingerprint.as_deref(),
                db_bytes,
                db_updated_at,
            ) {
                if let Some(cache_fp) = db_cache_fingerprint {
                    self.remember_details(item_id, (cache_fp, db_bytes, db_updated_at), &cached.0);
                }
                return Ok(Some(cached));
            }
            self.forget_details(item_id);
        }
        let Some((json, source_fingerprint)) = self
            .database
            .media_item_nfo_metadata_snapshot(item_id)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?
        else {
            self.forget_details(item_id);
            return Ok(None);
        };
        let bytes = i64::try_from(json.len()).unwrap_or(i64::MAX);
        self.decode_and_cache_usable_snapshot(item_id, &json, source_fingerprint, bytes, None)
            .await
    }

    /// Batch variant of [`Self::read_item_if_usable_with_fingerprint`] for NFO scan pages.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn read_items_if_usable_with_fingerprint(
        &self,
        item_ids: &[String],
    ) -> Result<
        HashMap<String, (LocalNfoDetails, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)>,
        LocalNfoMetadataStoreError,
    > {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut results = HashMap::with_capacity(item_ids.len());
        let cached_ids = {
            let envelopes = self.lock_envelopes();
            item_ids
                .iter()
                .filter(|item_id| envelopes.contains(item_id))
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut missing_in_db = HashSet::new();
        if !cached_ids.is_empty() {
            let current = self
                .database
                .media_item_nfo_metadata_validities_by_ids(&cached_ids)
                .await
                .map_err(LocalNfoMetadataStoreError::Storage)?;
            let mut to_remember_decoded = Vec::new();
            let mut to_forget_decoded = Vec::new();
            {
                let mut envelopes = self.lock_envelopes();
                for item_id in cached_ids {
                    let Some((
                        db_source_fingerprint,
                        db_cache_fingerprint,
                        db_bytes,
                        db_updated_at,
                    )) = current.get(&item_id)
                    else {
                        envelopes.forget(&item_id);
                        to_forget_decoded.push(item_id.clone());
                        missing_in_db.insert(item_id);
                        continue;
                    };
                    if let Some((details_arc, source_fp, semantic_fp, relation_fp)) = envelopes
                        .get_arc_if_matching(
                            &item_id,
                            db_source_fingerprint.as_deref(),
                            db_cache_fingerprint.as_deref(),
                            *db_bytes,
                            *db_updated_at,
                        )
                    {
                        if let Some(cache_fp) = db_cache_fingerprint {
                            to_remember_decoded.push((
                                item_id.clone(),
                                (cache_fp.clone(), *db_bytes, *db_updated_at),
                                Arc::clone(&details_arc),
                            ));
                        }
                        results.insert(
                            item_id,
                            ((*details_arc).clone(), source_fp, semantic_fp, relation_fp),
                        );
                    } else {
                        envelopes.forget(&item_id);
                        to_forget_decoded.push(item_id);
                    }
                }
            }
            if !to_remember_decoded.is_empty() || !to_forget_decoded.is_empty() {
                let mut decoded_cache = self.lock_decoded();
                for item_id in &to_forget_decoded {
                    decoded_cache.forget(item_id);
                }
                for (item_id, validity, details_arc) in to_remember_decoded {
                    decoded_cache.insert_arc(&item_id, validity, details_arc);
                }
            }
        }
        let pending = item_ids
            .iter()
            .filter(|item_id| !results.contains_key(*item_id) && !missing_in_db.contains(*item_id))
            .cloned()
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(results);
        }
        let snapshots = self
            .database
            .media_item_nfo_metadata_snapshots_by_ids(&pending)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?;
        for (item_id, (json, source_fingerprint, cache_fingerprint, bytes, updated_at)) in snapshots
        {
            if let Some(decoded) = self
                .decode_and_cache_usable_snapshot(
                    &item_id,
                    &json,
                    source_fingerprint,
                    bytes,
                    Some((cache_fingerprint, updated_at)),
                )
                .await?
            {
                results.insert(item_id, decoded);
            }
        }
        Ok(results)
    }

    #[allow(clippy::type_complexity)]
    async fn decode_and_cache_usable_snapshot(
        &self,
        item_id: &str,
        json: &str,
        source_fingerprint: Option<Vec<u8>>,
        bytes: i64,
        cache_stamp: Option<(Option<Vec<u8>>, i64)>,
    ) -> Result<
        Option<(LocalNfoDetails, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)>,
        LocalNfoMetadataStoreError,
    > {
        if json.len() > MAX_LOCAL_NFO_BYTES {
            tracing::warn!(
                item_id,
                "derived local NFO cache is too large; clearing it for rebuild"
            );
            self.forget_details(item_id);
            self.database
                .clear_media_item_nfo_metadata_if_json(item_id, json)
                .await
                .map_err(LocalNfoMetadataStoreError::Storage)?;
            return Ok(None);
        }
        let Some(source_fingerprint) =
            source_fingerprint.filter(|value| valid_nfo_content_fingerprint(value))
        else {
            self.forget_details(item_id);
            return Ok(None);
        };
        match decode_local_nfo_cache(json) {
            Ok(decoded) => {
                if let Some((Some(cache_fp), updated_at)) = cache_stamp.as_ref() {
                    self.remember_details(
                        item_id,
                        (cache_fp.clone(), bytes, *updated_at),
                        &decoded.details,
                    );
                }
                self.remember_envelope(
                    item_id,
                    NfoEnvelopeValidity {
                        source_fingerprint: source_fingerprint.clone(),
                        bytes,
                        cache_stamp,
                    },
                    &decoded,
                );
                Ok(Some((
                    decoded.details,
                    source_fingerprint,
                    decoded.semantic_fingerprint,
                    decoded.relation_fingerprint,
                )))
            }
            Err(error) => {
                self.forget_details(item_id);
                self.clear_stale_or_malformed_cache(item_id, json, error)
                    .await?;
                Ok(None)
            }
        }
    }

    pub async fn exists(&self, item_id: &str) -> Result<bool, LocalNfoMetadataStoreError> {
        self.database
            .media_item_nfo_metadata_state(item_id)
            .await
            .map(|(has_snapshot, _)| has_snapshot)
            .map_err(LocalNfoMetadataStoreError::Storage)
    }

    pub async fn clear_item(&self, item_id: &str) -> Result<(), LocalNfoMetadataStoreError> {
        self.database
            .update_media_item_nfo_metadata(item_id, None, None)
            .await
            .map_err(LocalNfoMetadataStoreError::Storage)?;
        self.forget_details(item_id);
        Ok(())
    }
}

pub(crate) fn nfo_content_fingerprint(bytes: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(b"LUX-NFO-CONTENT-1\0");
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

pub(super) fn valid_nfo_content_fingerprint(value: &[u8]) -> bool {
    value.len() == 32
}

#[derive(Debug)]
pub enum LocalNfoMetadataStoreError {
    Serialization(String),
    TooLarge,
    Storage(StorageError),
}

impl fmt::Display for LocalNfoMetadataStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serialization(message) => formatter.write_str(message),
            Self::TooLarge => formatter.write_str("local NFO cache is too large"),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for LocalNfoMetadataStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Serialization(_) | Self::TooLarge => None,
        }
    }
}

impl From<StorageError> for LocalNfoMetadataStoreError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

/// Compatibility alias for the original movie-only store name.
pub type MovieNfoMetadataStore = LocalNfoMetadataStore;
/// Compatibility alias for the original movie-only store error name.
pub type MovieNfoMetadataStoreError = LocalNfoMetadataStoreError;

pub fn rewrite_nfo(original: &[u8], patch: &NfoMetadata) -> Result<Vec<u8>, NfoWriteError> {
    rewrite_nfo_with_root(original, patch, "movie", false)
}

pub(super) fn rewrite_nfo_with_root(
    original: &[u8],
    patch: &NfoMetadata,
    root_tag: &str,
    normalize_existing_root: bool,
) -> Result<Vec<u8>, NfoWriteError> {
    if original.is_empty() {
        return new_nfo(patch, root_tag);
    }
    parse_nfo(original).map_err(NfoWriteError::Nfo)?;

    let mut reader = Reader::from_reader(original);
    reader.config_mut().trim_text(false);
    let mut writer = Writer::new(Vec::new());
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut saw_root = false;
    let mut active = None;
    let mut updated = BTreeSet::new();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => {
                if depth != 0 || !saw_root {
                    return Err(NfoWriteError::InvalidXml(
                        "NFO document does not contain a complete root element".to_owned(),
                    ));
                }
                break;
            }
            Ok(Event::Start(event)) => {
                if depth == 0 {
                    saw_root = true;
                }
                let mut event = event.to_owned();
                if normalize_existing_root && depth == 0 {
                    event.set_name(root_tag.as_bytes());
                }
                let field = (depth == 1)
                    .then(|| field_for_tag(event.name().as_ref()))
                    .flatten();
                writer
                    .write_event(Event::Start(event))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth += 1;
                if let Some(field) = field {
                    if patch_value(patch, field).is_some() && !updated.contains(&field) {
                        active = Some(ActiveField {
                            field,
                            depth,
                            wrote_value: false,
                        });
                    }
                }
            }
            Ok(Event::Empty(event)) => {
                if depth == 0 {
                    saw_root = true;
                    let mut start_event = event.to_owned();
                    if normalize_existing_root {
                        start_event.set_name(root_tag.as_bytes());
                    }
                    let end_tag = if normalize_existing_root {
                        BytesEnd::new(root_tag)
                    } else {
                        BytesEnd::new(String::from_utf8_lossy(event.name().as_ref()).into_owned())
                    };
                    writer
                        .write_event(Event::Start(start_event))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    append_missing_fields(&mut writer, patch, &mut updated)?;
                    writer
                        .write_event(Event::End(end_tag))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                } else if depth == 1 {
                    let field = field_for_tag(event.name().as_ref());
                    if let Some(field) = field.filter(|field| patch_value(patch, *field).is_some())
                    {
                        if let Some(value) = patch_value(patch, field) {
                            write_field(&mut writer, field, &value)?;
                        }
                        updated.insert(field);
                    } else {
                        writer
                            .write_event(Event::Empty(event.to_owned()))
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    }
                } else {
                    writer
                        .write_event(Event::Empty(event.to_owned()))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                }
            }
            Ok(Event::Text(event)) => {
                if let Some(active_field) = active.as_mut() {
                    if active_field.depth == depth {
                        if !active_field.wrote_value {
                            if let Some(value) = patch_value(patch, active_field.field) {
                                write_text(&mut writer, &value)?;
                                active_field.wrote_value = true;
                            }
                        }
                        buffer.clear();
                        continue;
                    }
                }
                writer
                    .write_event(Event::Text(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Ok(Event::CData(event)) => {
                if let Some(active_field) = active.as_mut() {
                    if active_field.depth == depth {
                        if !active_field.wrote_value {
                            if let Some(value) = patch_value(patch, active_field.field) {
                                write_text(&mut writer, &value)?;
                                active_field.wrote_value = true;
                            }
                        }
                        buffer.clear();
                        continue;
                    }
                }
                writer
                    .write_event(Event::CData(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Ok(Event::GeneralRef(event)) => {
                if let Some(active_field) = active.as_mut()
                    && active_field.depth == depth
                {
                    if !active_field.wrote_value
                        && let Some(value) = patch_value(patch, active_field.field)
                    {
                        write_text(&mut writer, &value)?;
                        active_field.wrote_value = true;
                    }
                    buffer.clear();
                    continue;
                }
                writer
                    .write_event(Event::GeneralRef(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Ok(Event::End(event)) => {
                if active
                    .as_ref()
                    .is_some_and(|active_field| active_field.depth == depth)
                {
                    if let Some(active_field) = active.take() {
                        if !active_field.wrote_value {
                            if let Some(value) = patch_value(patch, active_field.field) {
                                write_text(&mut writer, &value)?;
                            }
                        }
                        updated.insert(active_field.field);
                    }
                }
                if depth == 1 {
                    append_missing_fields(&mut writer, patch, &mut updated)?;
                }
                let event = if normalize_existing_root && depth == 1 {
                    BytesEnd::new(root_tag)
                } else {
                    event.to_owned()
                };
                writer
                    .write_event(Event::End(event))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth = depth.saturating_sub(1);
            }
            Ok(event) => {
                writer
                    .write_event(event.to_owned())
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }
    Ok(writer.into_inner())
}

pub fn rewrite_movie_nfo(
    original: &[u8],
    patch: &MovieNfoMetadata,
) -> Result<Vec<u8>, NfoWriteError> {
    validate_movie_nfo_actors(patch)?;
    rewrite_rich_nfo(original, patch, "movie", false)
}

pub fn rewrite_nfo_probe_details(
    original: &[u8],
    probe: &MediaProbeResult,
) -> Result<Vec<u8>, NfoWriteError> {
    let movie = rewrite_movie_nfo(original, &MovieNfoMetadata::default())?;
    let streamdetails = serialize_probe_streamdetails(probe)?;
    rewrite_nfo_fileinfo(&movie, streamdetails.as_deref())
}

pub(super) fn rewrite_movie_nfo_auxiliary_fields(
    original: &[u8],
    sort_title: Option<&str>,
    date_added: Option<&str>,
) -> Result<Vec<u8>, NfoWriteError> {
    parse_nfo(original).map_err(NfoWriteError::Nfo)?;
    let sort_title = sort_title
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= MAX_MOVIE_NFO_DETAILS_TEXT_BYTES)
        .filter(|value| value.chars().all(is_valid_xml_character));
    let date_added = date_added
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= MAX_MOVIE_NFO_DETAILS_TEXT_BYTES)
        .filter(|value| value.chars().all(is_valid_xml_character));
    let add_sort_title = sort_title.is_some() && !nfo_root_field_has_value(original, b"sorttitle")?;
    let add_date_added = date_added.is_some() && !nfo_root_field_has_value(original, b"dateadded")?;
    if !add_sort_title && !add_date_added {
        return Ok(original.to_vec());
    }

    let mut reader = Reader::from_reader(original);
    reader.config_mut().trim_text(false);
    let mut writer = Writer::new(Vec::new());
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut saw_root = false;
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => {
                if depth != 0 || !saw_root {
                    return Err(NfoWriteError::InvalidXml(
                        "NFO document does not contain a complete root element".to_owned(),
                    ));
                }
                break;
            }
            Ok(Event::Start(event)) => {
                if depth == 0 {
                    saw_root = true;
                }
                writer
                    .write_event(Event::Start(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth = depth.saturating_add(1);
            }
            Ok(Event::End(event)) => {
                if depth == 1 {
                    if add_sort_title && let Some(sort_title) = sort_title {
                        write_simple_element(&mut writer, "sorttitle", sort_title)?;
                    }
                    if add_date_added && let Some(date_added) = date_added {
                        write_simple_element(&mut writer, "dateadded", date_added)?;
                    }
                }
                writer
                    .write_event(Event::End(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Empty(event)) => {
                if depth == 0 {
                    saw_root = true;
                }
                writer
                    .write_event(Event::Empty(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Ok(event) => {
                writer
                    .write_event(event.to_owned())
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }
    let rewritten = writer.into_inner();
    if rewritten.len() > MAX_LOCAL_NFO_BYTES {
        return Err(NfoWriteError::InvalidMetadata(
            "NFO exceeds the output size limit".to_owned(),
        ));
    }
    parse_nfo(&rewritten).map_err(NfoWriteError::Nfo)?;
    Ok(rewritten)
}

pub(super) fn nfo_root_field_has_value(
    original: &[u8],
    field: &[u8],
) -> Result<bool, NfoWriteError> {
    let mut reader = Reader::from_reader(original);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut field_depth = None;
    let mut has_value = false;
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => return Ok(false),
            Ok(Event::Start(event)) => {
                if depth == 1 && event.name().as_ref().eq_ignore_ascii_case(field) {
                    field_depth = Some(depth.saturating_add(1));
                }
                depth = depth.saturating_add(1);
            }
            Ok(Event::Empty(event)) => {
                if depth == 1 && event.name().as_ref().eq_ignore_ascii_case(field) {
                    has_value = false;
                }
            }
            Ok(Event::Text(event)) if field_depth == Some(depth) => {
                let decoded = event
                    .decode()
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                let value = unescape(decoded.as_ref())
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                has_value |= !value.trim().is_empty();
            }
            Ok(Event::CData(event)) if field_depth == Some(depth) => {
                let value = event
                    .decode()
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                has_value |= !value.trim().is_empty();
            }
            Ok(Event::End(_)) => {
                if field_depth == Some(depth) {
                    if has_value {
                        return Ok(true);
                    }
                    field_depth = None;
                }
                depth = depth.saturating_sub(1);
            }
            Ok(_) => {}
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }
}

pub(super) fn nfo_date_added(unix_seconds: i64) -> Option<String> {
    let date = OffsetDateTime::from_unix_timestamp(unix_seconds).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    ))
}

pub fn rewrite_series_nfo(
    original: &[u8],
    patch: &MovieNfoMetadata,
) -> Result<Vec<u8>, NfoWriteError> {
    validate_movie_nfo_actors(patch)?;
    rewrite_rich_nfo(original, patch, "tvshow", true)
}

pub(super) fn rewrite_rich_nfo(
    original: &[u8],
    patch: &MovieNfoMetadata,
    root_tag: &str,
    normalize_existing_root: bool,
) -> Result<Vec<u8>, NfoWriteError> {
    let base = rewrite_nfo_with_root(original, &patch.base, root_tag, normalize_existing_root)?;
    let mut reader = Reader::from_reader(base.as_slice());
    reader.config_mut().trim_text(false);
    let mut writer = Writer::new(Vec::new());
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut saw_root = false;
    let mut skip_depth = None;
    let mut appended = false;

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => {
                if depth != 0 || !saw_root {
                    return Err(NfoWriteError::InvalidXml(
                        "NFO document does not contain a complete root element".to_owned(),
                    ));
                }
                break;
            }
            Ok(Event::Start(event)) => {
                if skip_depth.is_some() {
                    depth += 1;
                    buffer.clear();
                    continue;
                }
                if depth == 0 {
                    saw_root = true;
                }
                depth += 1;
                if depth == 2 && replace_rich_root_tag(&event, patch) {
                    skip_depth = Some(depth);
                    buffer.clear();
                    continue;
                }
                writer
                    .write_event(Event::Start(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
            }
            Ok(Event::Empty(event)) => {
                if skip_depth.is_some() {
                    buffer.clear();
                    continue;
                }
                if depth == 0 {
                    saw_root = true;
                    let mut event = event.to_owned();
                    if normalize_existing_root {
                        event.set_name(root_tag.as_bytes());
                    }
                    writer
                        .write_event(Event::Start(event))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    append_movie_nfo_fields(&mut writer, patch)?;
                    appended = true;
                    writer
                        .write_event(Event::End(BytesEnd::new(root_tag)))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                } else if depth == 1 && replace_rich_root_tag(&event, patch) {
                    buffer.clear();
                    continue;
                } else {
                    writer
                        .write_event(Event::Empty(event.to_owned()))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                }
            }
            Ok(Event::End(event)) => {
                if skip_depth.is_some() {
                    if skip_depth == Some(depth) {
                        skip_depth = None;
                    }
                    depth = depth.saturating_sub(1);
                    buffer.clear();
                    continue;
                }
                if depth == 1 && !appended {
                    append_movie_nfo_fields(&mut writer, patch)?;
                    appended = true;
                }
                writer
                    .write_event(Event::End(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth = depth.saturating_sub(1);
            }
            Ok(event) => {
                if skip_depth.is_none() {
                    writer
                        .write_event(event.to_owned())
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                }
            }
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }
    let rewritten = writer.into_inner();
    if !original.is_empty()
        && nfo_writeback_projection_fingerprint(original)?
            == nfo_writeback_projection_fingerprint(&rewritten)?
    {
        return Ok(original.to_vec());
    }
    Ok(rewritten)
}

pub(super) fn nfo_writeback_projection_fingerprint(bytes: &[u8]) -> Result<Vec<u8>, NfoWriteError> {
    let projection = parse_local_nfo_projection(bytes)
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    let root = nfo_root_tag(bytes)?;
    let images = nfo_image_projection(bytes)?;
    let mut hasher = Sha256::new();
    hasher.update(b"LUX-NFO-SEMANTIC-1\0");
    hasher.update(format!("{root:?}|{projection:?}|{images:?}").as_bytes());
    Ok(hasher.finalize().to_vec())
}

pub(super) fn nfo_root_tag(bytes: &[u8]) -> Result<String, NfoWriteError> {
    let mut reader = Reader::from_reader(bytes);
    let mut buffer = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => {
                return String::from_utf8(event.name().as_ref().to_vec())
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()));
            }
            Ok(Event::Eof) => {
                return Err(NfoWriteError::InvalidXml(
                    "NFO document does not contain a root element".to_owned(),
                ));
            }
            Ok(_) => {}
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }
}

pub(super) fn nfo_image_projection(
    bytes: &[u8],
) -> Result<Vec<(String, String, String)>, NfoWriteError> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut active: Option<(usize, String, String, String)> = None;
    let mut images = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => {
                depth = depth.saturating_add(1);
                let tag = event.name();
                let tag = tag.as_ref();
                if (depth == 2 && tag == b"thumb") || (depth == 3 && tag == b"thumb") {
                    let kind = if depth == 3 { "fanart" } else { "thumb" };
                    let aspect = attribute_value_bytes(&event, b"aspect")?.unwrap_or_default();
                    active = Some((depth, kind.to_owned(), aspect, String::new()));
                }
            }
            Ok(Event::Text(event)) if active.as_ref().is_some_and(|item| item.0 == depth) => {
                if let Some(item) = active.as_mut() {
                    let decoded = event
                        .decode()
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    item.3.push_str(
                        &unescape(decoded.as_ref())
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?,
                    );
                }
            }
            Ok(Event::End(_event)) => {
                if active.as_ref().is_some_and(|item| item.0 == depth) {
                    if let Some((_, kind, aspect, value)) = active.take() {
                        if !value.trim().is_empty() {
                            images.push((kind, aspect, value.trim().to_owned()));
                        }
                    }
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }
    images.sort();
    Ok(images)
}

pub(super) fn attribute_value_bytes(
    event: &BytesStart<'_>,
    name: &[u8],
) -> Result<Option<String>, NfoWriteError> {
    for attribute in event.attributes().with_checks(false) {
        let attribute = attribute.map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
        if attribute.key.as_ref() == name {
            return attribute
                .unescape_value()
                .map(|value| Some(value.into_owned()))
                .map_err(|error| NfoWriteError::InvalidXml(error.to_string()));
        }
    }
    Ok(None)
}

pub(super) fn rich_root_tag(tag: &[u8]) -> bool {
    matches!(
        tag,
        b"actor"
            | b"country"
            | b"genre"
            | b"studio"
            | b"director"
            | b"writer"
            | b"credits"
            | b"trailer"
            | b"rating"
            | b"votes"
            | b"tagline"
            | b"mpaa"
            | b"premiered"
            | b"releasedate"
            | b"lastaired"
            | b"lastairdate"
            | b"enddate"
            | b"ended"
            | b"runtime"
            | b"status"
            | b"language"
            | b"website"
            | b"set"
            | b"setid"
            | b"id"
            | b"thumb"
            | b"fanart"
            | b"uniqueid"
            | b"tmdbid"
            | b"imdbid"
            | b"tvdbid"
            | b"wikidataid"
    )
}

pub(super) fn replace_rich_root_tag(event: &BytesStart<'_>, patch: &MovieNfoMetadata) -> bool {
    let tag = event.name();
    if tag.as_ref() == b"uniqueid" {
        let identity_type = event
            .attributes()
            .flatten()
            .find(|attribute| attribute.key.as_ref() == b"type")
            .and_then(|attribute| attribute.unescape_value().ok())
            .map(|value| value.trim().to_ascii_lowercase());
        return match identity_type.as_deref() {
            Some("official website") => patch
                .website
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty()),
            Some("tmdb") => provider_id_is_present(b"tmdbid", patch),
            Some("imdb") => provider_id_is_present(b"imdbid", patch),
            Some("tvdb") => provider_id_is_present(b"tvdbid", patch),
            Some("wikidata") => provider_id_is_present(b"wikidataid", patch),
            _ => false,
        };
    }
    let tag = tag.as_ref();
    if !rich_root_tag(tag) {
        return false;
    }
    match tag {
        b"actor" => !patch.actors.is_empty(),
        b"country" => !patch.countries.is_empty(),
        b"genre" => !patch.genres.is_empty(),
        b"studio" => !patch.studios.is_empty(),
        b"director" => !patch.directors.is_empty(),
        b"writer" | b"credits" => !patch.writers.is_empty(),
        b"trailer" => !patch.trailers.is_empty(),
        b"rating" => patch.rating.is_some(),
        b"votes" => patch.votes.is_some(),
        b"tagline" => patch
            .tagline
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"mpaa" => patch
            .certification
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"premiered" => patch
            .premiered
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"releasedate" => patch
            .releasedate
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"lastaired" | b"lastairdate" | b"enddate" | b"ended" => patch
            .last_air_date
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"runtime" => patch.runtime.is_some(),
        b"status" => patch
            .status
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"language" => patch
            .original_language
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"website" => patch
            .website
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"id" => provider_id_is_present(b"imdbid", patch),
        b"set" => patch
            .set_name
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"setid" => patch
            .set_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"thumb" => patch
            .poster_url
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"fanart" => patch
            .fanart_url
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        b"tmdbid" | b"imdbid" | b"tvdbid" | b"wikidataid" => provider_id_is_present(tag, patch),
        _ => false,
    }
}

pub(super) fn provider_id_is_present(tag: &[u8], patch: &MovieNfoMetadata) -> bool {
    let provider = match tag {
        b"tmdbid" => "tmdb",
        b"imdbid" => "imdb",
        b"tvdbid" => "tvdb",
        b"wikidataid" => "wikidata",
        _ => return false,
    };
    patch
        .provider_ids
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case(provider) && !value.trim().is_empty())
}

pub(super) fn append_movie_nfo_fields(
    writer: &mut Writer<Vec<u8>>,
    patch: &MovieNfoMetadata,
) -> Result<(), NfoWriteError> {
    const FRAGMENT_ROOT: &str = "lux-nfo-fragment";
    const FRAGMENT_PREFIX: &[u8] = b"<lux-nfo-fragment>";
    const FRAGMENT_SUFFIX: &[u8] = b"</lux-nfo-fragment>";

    let mut fragment_writer = Writer::new_with_indent(Vec::new(), b' ', 2);
    start_element(&mut fragment_writer, FRAGMENT_ROOT, None)?;
    write_movie_nfo_fields(&mut fragment_writer, patch)?;
    end_element(&mut fragment_writer, FRAGMENT_ROOT)?;

    let fragment = fragment_writer.into_inner();
    let Some(inner) = fragment
        .strip_prefix(FRAGMENT_PREFIX)
        .and_then(|fragment| fragment.strip_suffix(FRAGMENT_SUFFIX))
    else {
        return Err(NfoWriteError::InvalidXml(
            "failed to format generated movie NFO fields".to_owned(),
        ));
    };
    if !inner.iter().all(u8::is_ascii_whitespace) {
        writer.get_mut().extend_from_slice(inner);
    }
    Ok(())
}

pub(super) fn write_movie_nfo_fields(
    writer: &mut Writer<Vec<u8>>,
    patch: &MovieNfoMetadata,
) -> Result<(), NfoWriteError> {
    for actor in patch.actors.iter().take(MAX_MOVIE_NFO_ACTORS) {
        start_element(writer, "actor", None)?;
        write_simple_element(writer, "name", actor.name.trim())?;
        if let Some(character) = non_empty(actor.character.as_deref()) {
            write_simple_element(writer, "role", character)?;
        }
        write_simple_element(writer, "type", "Actor")?;
        let mut written_identities: Vec<(String, String)> = Vec::new();
        if !actor.id.trim().is_empty() {
            let provider = actor
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("tmdb")
                .to_ascii_lowercase();
            let id = actor.id.trim();
            written_identities.push((provider, id.to_owned()));
        }
        for identity in &actor.identities {
            let provider = identity.provider.trim().to_ascii_lowercase();
            let id = identity.id.trim();
            if !matches!(provider.as_str(), "tmdb" | "imdb" | "douban") || id.is_empty() {
                continue;
            }
            if !written_identities
                .iter()
                .any(|(existing_provider, existing_id)| {
                    existing_provider == &provider && existing_id == id
                })
            {
                written_identities.push((provider, id.to_owned()));
            }
        }
        for (provider, id) in written_identities {
            let tag = match provider.as_str() {
                "imdb" => "imdbid",
                "douban" => "doubanid",
                _ => "tmdbid",
            };
            write_simple_element(writer, tag, &id)?;
        }
        if let Some(order) = actor.order {
            write_simple_element(writer, "order", &order.to_string())?;
        }
        end_element(writer, "actor")?;
    }
    for director in &patch.directors {
        write_credit_element(writer, "director", director)?;
    }
    for writer_credit in &patch.writers {
        write_credit_element(writer, "writer", writer_credit)?;
    }
    for writer_credit in &patch.writers {
        write_credit_element(writer, "credits", writer_credit)?;
    }
    for trailer in patch
        .trailers
        .iter()
        .filter_map(|value| non_empty(Some(value.as_str())))
    {
        write_simple_element(writer, "trailer", trailer)?;
    }
    if let Some(rating) = patch.rating {
        write_simple_element(writer, "rating", &rating.to_string())?;
    }
    if let Some(votes) = patch.votes {
        write_simple_element(writer, "votes", &votes.to_string())?;
    }
    if let Some(tagline) = non_empty(patch.tagline.as_deref()) {
        write_simple_element(writer, "tagline", tagline)?;
    }
    if let Some(certification) = non_empty(patch.certification.as_deref()) {
        write_simple_element(writer, "mpaa", certification)?;
    }
    if let Some(premiered) = non_empty(patch.premiered.as_deref()) {
        write_simple_element(writer, "premiered", premiered)?;
    }
    if let Some(releasedate) = non_empty(patch.releasedate.as_deref()) {
        write_simple_element(writer, "releasedate", releasedate)?;
    }
    if let Some(last_air_date) = non_empty(patch.last_air_date.as_deref()) {
        write_simple_element(writer, "lastaired", last_air_date)?;
    }
    if let Some(runtime) = patch.runtime {
        write_simple_element(writer, "runtime", &runtime.to_string())?;
    }
    if let Some(status) = non_empty(patch.status.as_deref()) {
        write_simple_element(writer, "status", status)?;
    }
    if let Some(language) = non_empty(patch.original_language.as_deref()) {
        write_simple_element(writer, "language", language)?;
    }
    if let Some(website) = non_empty(patch.website.as_deref()) {
        write_simple_element(writer, "website", website)?;
        write_uniqueid(writer, "official website", website, false)?;
    }
    if let Some(set_name) = non_empty(patch.set_name.as_deref()) {
        write_simple_element(writer, "set", set_name)?;
    }
    if let Some(set_id) = non_empty(patch.set_id.as_deref()) {
        write_simple_element(writer, "setid", set_id)?;
    }
    if let Some(poster_url) = non_empty(patch.poster_url.as_deref()) {
        let mut thumb = BytesStart::new("thumb");
        thumb.push_attribute(("aspect", "poster"));
        writer
            .write_event(Event::Start(thumb))
            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
        write_text(writer, poster_url)?;
        end_element(writer, "thumb")?;
    }
    if let Some(fanart_url) = non_empty(patch.fanart_url.as_deref()) {
        start_element(writer, "fanart", None)?;
        write_simple_element(writer, "thumb", fanart_url)?;
        end_element(writer, "fanart")?;
    }
    for country in patch
        .countries
        .iter()
        .filter_map(|value| non_empty(Some(value.as_str())))
    {
        write_simple_element(writer, "country", country)?;
    }
    for genre in patch
        .genres
        .iter()
        .filter_map(|value| non_empty(Some(value.as_str())))
    {
        write_simple_element(writer, "genre", genre)?;
    }
    for studio in patch
        .studios
        .iter()
        .filter_map(|value| non_empty(Some(value.as_str())))
    {
        write_simple_element(writer, "studio", studio)?;
    }
    append_provider_ids(writer, &patch.provider_ids)?;
    Ok(())
}

pub(super) fn probe_has_serializable_streams(probe: &MediaProbeResult) -> bool {
    probe
        .streams
        .iter()
        .take(MAX_MOVIE_NFO_STREAMS)
        .next()
        .is_some()
}

pub(super) fn serialize_probe_streamdetails(
    probe: &MediaProbeResult,
) -> Result<Option<Vec<u8>>, NfoWriteError> {
    if !probe_has_serializable_streams(probe) {
        return Ok(None);
    }
    let mut writer = Writer::new(Vec::new());
    start_element(&mut writer, "streamdetails", None)?;
    let duration_seconds = probe
        .duration_ticks
        .filter(|ticks| *ticks > 0)
        .map(|ticks| ticks as f64 / 10_000_000.0)
        .filter(|seconds| *seconds <= 315_576_000.0);
    for stream in probe.streams.iter().take(MAX_MOVIE_NFO_STREAMS) {
        match stream.stream_type {
            StreamType::Video => write_video_stream(&mut writer, stream, probe, duration_seconds)?,
            StreamType::Audio => write_audio_stream(&mut writer, stream)?,
            StreamType::Subtitle => write_subtitle_stream(&mut writer, stream)?,
        }
    }
    end_element(&mut writer, "streamdetails")?;
    Ok(Some(writer.into_inner()))
}

pub(super) fn rewrite_nfo_fileinfo(
    original: &[u8],
    streamdetails: Option<&[u8]>,
) -> Result<Vec<u8>, NfoWriteError> {
    parse_nfo(original).map_err(NfoWriteError::Nfo)?;
    let mut reader = Reader::from_reader(original);
    reader.config_mut().trim_text(false);
    let mut writer = Writer::new(Vec::new());
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut saw_root = false;
    let mut fileinfo_depth = None;
    let mut skipped_streamdetails_depth = None;
    let mut saw_fileinfo = false;
    let mut wrote_streamdetails = false;

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => {
                if depth != 0 || !saw_root {
                    return Err(NfoWriteError::InvalidXml(
                        "NFO document does not contain a complete root element".to_owned(),
                    ));
                }
                break;
            }
            Ok(Event::Start(event)) => {
                if skipped_streamdetails_depth.is_some() {
                    depth = depth.saturating_add(1);
                    buffer.clear();
                    continue;
                }
                if depth == 0 {
                    saw_root = true;
                }
                if fileinfo_depth == Some(depth)
                    && event.name().as_ref().eq_ignore_ascii_case(b"streamdetails")
                {
                    depth = depth.saturating_add(1);
                    skipped_streamdetails_depth = Some(depth);
                    buffer.clear();
                    continue;
                }
                let starts_fileinfo =
                    depth == 1 && event.name().as_ref().eq_ignore_ascii_case(b"fileinfo");
                writer
                    .write_event(Event::Start(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth = depth.saturating_add(1);
                if starts_fileinfo {
                    fileinfo_depth = Some(depth);
                    saw_fileinfo = true;
                }
            }
            Ok(Event::Empty(event)) => {
                if skipped_streamdetails_depth.is_some() {
                    buffer.clear();
                    continue;
                }
                if fileinfo_depth == Some(depth)
                    && event.name().as_ref().eq_ignore_ascii_case(b"streamdetails")
                {
                    write_optional_xml_fragment(
                        &mut writer,
                        streamdetails,
                        &mut wrote_streamdetails,
                    );
                    buffer.clear();
                    continue;
                }
                if depth == 1 && event.name().as_ref().eq_ignore_ascii_case(b"fileinfo") {
                    saw_fileinfo = true;
                    if !wrote_streamdetails && let Some(streamdetails) = streamdetails {
                        let fileinfo_name = std::str::from_utf8(event.name().as_ref())
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?
                            .to_owned();
                        writer
                            .write_event(Event::Start(event.to_owned()))
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                        writer.get_mut().extend_from_slice(streamdetails);
                        writer
                            .write_event(Event::End(BytesEnd::new(fileinfo_name)))
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                        wrote_streamdetails = true;
                    } else {
                        writer
                            .write_event(Event::Empty(event.to_owned()))
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    }
                    buffer.clear();
                    continue;
                }
                if depth == 0 {
                    saw_root = true;
                    let name = std::str::from_utf8(event.name().as_ref())
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?
                        .to_owned();
                    writer
                        .write_event(Event::Start(event.to_owned()))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    if !saw_fileinfo && let Some(streamdetails) = streamdetails {
                        writer
                            .write_event(Event::Start(BytesStart::new("fileinfo")))
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                        writer.get_mut().extend_from_slice(streamdetails);
                        writer
                            .write_event(Event::End(BytesEnd::new("fileinfo")))
                            .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                        saw_fileinfo = true;
                        wrote_streamdetails = true;
                    }
                    writer
                        .write_event(Event::End(BytesEnd::new(name)))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                } else {
                    writer
                        .write_event(Event::Empty(event.to_owned()))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                }
            }
            Ok(Event::End(event)) => {
                if skipped_streamdetails_depth == Some(depth) {
                    skipped_streamdetails_depth = None;
                    write_optional_xml_fragment(
                        &mut writer,
                        streamdetails,
                        &mut wrote_streamdetails,
                    );
                    depth = depth.saturating_sub(1);
                    buffer.clear();
                    continue;
                }
                if skipped_streamdetails_depth.is_some() {
                    depth = depth.saturating_sub(1);
                    buffer.clear();
                    continue;
                }
                if fileinfo_depth == Some(depth)
                    && event.name().as_ref().eq_ignore_ascii_case(b"fileinfo")
                {
                    write_optional_xml_fragment(
                        &mut writer,
                        streamdetails,
                        &mut wrote_streamdetails,
                    );
                    fileinfo_depth = None;
                } else if depth == 1
                    && !saw_fileinfo
                    && let Some(streamdetails) = streamdetails
                {
                    writer
                        .write_event(Event::Start(BytesStart::new("fileinfo")))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    writer.get_mut().extend_from_slice(streamdetails);
                    writer
                        .write_event(Event::End(BytesEnd::new("fileinfo")))
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                    saw_fileinfo = true;
                    wrote_streamdetails = true;
                }
                writer
                    .write_event(Event::End(event.to_owned()))
                    .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                depth = depth.saturating_sub(1);
            }
            Ok(event) => {
                if skipped_streamdetails_depth.is_none() {
                    writer
                        .write_event(event.to_owned())
                        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
                }
            }
            Err(error) => return Err(NfoWriteError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }

    let result = writer.into_inner();
    if result.len() > MAX_LOCAL_NFO_BYTES {
        return Err(NfoWriteError::InvalidMetadata(
            "NFO exceeds the output size limit".to_owned(),
        ));
    }
    parse_nfo(&result).map_err(NfoWriteError::Nfo)?;
    Ok(result)
}

pub(super) fn write_optional_xml_fragment(
    writer: &mut Writer<Vec<u8>>,
    fragment: Option<&[u8]>,
    already_written: &mut bool,
) {
    if *already_written {
        return;
    }
    if let Some(fragment) = fragment {
        writer.get_mut().extend_from_slice(fragment);
    }
    *already_written = true;
}

pub(super) fn write_video_stream(
    writer: &mut Writer<Vec<u8>>,
    stream: &MediaStreamResult,
    probe: &MediaProbeResult,
    duration_seconds: Option<f64>,
) -> Result<(), NfoWriteError> {
    start_element(writer, "video", None)?;
    if let Some(codec) = normalized_probe_codec(stream.codec.as_deref()) {
        write_simple_element(writer, "codec", codec)?;
        write_simple_element(writer, "micodec", codec)?;
    }
    let has_single_video = probe
        .streams
        .iter()
        .filter(|stream| stream.stream_type == StreamType::Video)
        .take(2)
        .count()
        == 1;
    if let Some(value) = probe_detail_integer(stream, "BitRate").or_else(|| {
        has_single_video
            .then_some(probe.bitrate)
            .flatten()
            .filter(|bitrate| *bitrate > 0 && *bitrate <= 100_000_000_000)
    }) {
        write_simple_element(writer, "bitrate", &value.to_string())?;
    }
    for (detail, tag) in [("Width", "width"), ("Height", "height")] {
        if let Some(value) =
            probe_detail_integer(stream, detail).filter(|value| (1..=100_000).contains(value))
        {
            write_simple_element(writer, tag, &value.to_string())?;
        }
    }
    if let Some(aspect) =
        probe_detail_text(stream, "AspectRatio").filter(|value| valid_aspect_ratio(value))
    {
        write_simple_element(writer, "aspect", aspect)?;
        write_simple_element(writer, "aspectratio", aspect)?;
    }
    if let Some(frame_rate) = probe_detail_frame_rate(stream, "RealFrameRate") {
        write_simple_element(writer, "framerate", &frame_rate)?;
    }
    write_optional_stream_text(writer, "language", stream.language.as_deref())?;
    if let Some(scan_type) = probe_detail_text(stream, "ScanType").and_then(normalize_scan_type) {
        write_simple_element(writer, "scantype", scan_type)?;
    }
    write_bool_element(writer, "default", stream.is_default)?;
    write_bool_element(writer, "forced", stream.is_forced)?;
    if let Some(seconds) = duration_seconds {
        let rounded_minutes = (seconds / 60.0).round();
        if rounded_minutes.is_finite() && rounded_minutes <= i64::MAX as f64 {
            write_simple_element(writer, "duration", &(rounded_minutes as i64).to_string())?;
        }
        write_simple_element(writer, "durationinseconds", &format_probe_seconds(seconds))?;
    }
    end_element(writer, "video")
}

pub(super) fn write_audio_stream(
    writer: &mut Writer<Vec<u8>>,
    stream: &MediaStreamResult,
) -> Result<(), NfoWriteError> {
    start_element(writer, "audio", None)?;
    if let Some(codec) = normalized_probe_codec(stream.codec.as_deref()) {
        write_simple_element(writer, "codec", codec)?;
        write_simple_element(writer, "micodec", codec)?;
    }
    write_optional_stream_text(writer, "language", stream.language.as_deref())?;
    if let Some(channels) =
        probe_detail_integer(stream, "Channels").filter(|value| (1..=64).contains(value))
    {
        write_simple_element(writer, "channels", &channels.to_string())?;
    }
    if let Some(sample_rate) =
        probe_detail_integer(stream, "SampleRate").filter(|value| (1..=768_000).contains(value))
    {
        write_simple_element(writer, "samplingrate", &sample_rate.to_string())?;
    }
    write_bool_element(writer, "default", stream.is_default)?;
    write_bool_element(writer, "forced", stream.is_forced)?;
    end_element(writer, "audio")
}

pub(super) fn write_subtitle_stream(
    writer: &mut Writer<Vec<u8>>,
    stream: &MediaStreamResult,
) -> Result<(), NfoWriteError> {
    start_element(writer, "subtitle", None)?;
    if let Some(codec) = normalized_probe_codec(stream.codec.as_deref()) {
        write_simple_element(writer, "codec", codec)?;
        write_simple_element(writer, "micodec", codec)?;
    }
    write_optional_stream_text(writer, "language", stream.language.as_deref())?;
    write_bool_element(writer, "default", stream.is_default)?;
    write_bool_element(writer, "forced", stream.is_forced)?;
    end_element(writer, "subtitle")
}

pub(super) fn normalized_probe_codec(value: Option<&str>) -> Option<&str> {
    let value = value?.trim();
    if value.is_empty()
        || value.len() > 64
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        return None;
    }
    Some(match value {
        "hdmv_pgs_subtitle" => "PGSSUB",
        "dvd_subtitle" => "VOBSUB",
        _ => value,
    })
}

pub(super) fn probe_detail_text<'a>(stream: &'a MediaStreamResult, key: &str) -> Option<&'a str> {
    stream
        .details
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| {
            !value.is_empty() && value.len() <= 256 && value.chars().all(is_valid_xml_character)
        })
}

pub(super) fn probe_detail_integer(stream: &MediaStreamResult, key: &str) -> Option<i64> {
    let value = stream.details.get(key)?;
    let value = value.as_i64().or_else(|| {
        let value = value.as_str()?;
        if value.len() > 20 {
            return None;
        }
        value.parse::<i64>().ok()
    })?;
    (value > 0).then_some(value)
}

pub(super) fn probe_detail_frame_rate(stream: &MediaStreamResult, key: &str) -> Option<String> {
    let raw = probe_detail_text(stream, key)?;
    if raw.len() > 64 {
        return None;
    }
    let rate = if let Some((numerator, denominator)) = raw.split_once('/') {
        let denominator = denominator.parse::<f64>().ok()?;
        if denominator <= 0.0 {
            return None;
        }
        numerator.parse::<f64>().ok()? / denominator
    } else {
        raw.parse::<f64>().ok()?
    };
    if rate.is_finite() && (0.0..=1000.0).contains(&rate) && rate > 0.0 {
        Some(
            format!("{rate:.6}")
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned(),
        )
    } else {
        None
    }
}

pub(super) fn format_probe_seconds(seconds: f64) -> String {
    if seconds.fract().abs() < f64::EPSILON {
        return format!("{seconds:.0}");
    }
    format!("{seconds:.3}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

pub(super) fn valid_aspect_ratio(value: &str) -> bool {
    let Some((width, height)) = value.split_once(':') else {
        return false;
    };
    width
        .parse::<u32>()
        .ok()
        .is_some_and(|width| (1..=100_000).contains(&width))
        && height
            .parse::<u32>()
            .ok()
            .is_some_and(|height| (1..=100_000).contains(&height))
}

pub(super) fn normalize_scan_type(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "progressive" => Some("progressive"),
        "interlaced" | "tt" | "bb" | "tb" | "bt" => Some("interlaced"),
        _ => None,
    }
}

pub(super) fn is_valid_xml_character(character: char) -> bool {
    matches!(
        character,
        '\u{9}'..='\u{D}'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

pub(super) fn write_optional_stream_text(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    value: Option<&str>,
) -> Result<(), NfoWriteError> {
    if let Some(value) = non_empty(value)
        .filter(|value| value.len() <= 64 && value.chars().all(is_valid_xml_character))
    {
        write_simple_element(writer, tag, value)?;
    }
    Ok(())
}

pub(super) fn write_bool_element(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    value: bool,
) -> Result<(), NfoWriteError> {
    write_simple_element(writer, tag, if value { "True" } else { "False" })
}

pub(super) fn validate_movie_nfo_actors(patch: &MovieNfoMetadata) -> Result<(), NfoWriteError> {
    for actor in patch.actors.iter().take(MAX_MOVIE_NFO_ACTORS) {
        if actor.name.trim().is_empty() {
            return Err(NfoWriteError::InvalidMetadata(
                "movie actor requires a name".to_owned(),
            ));
        }
    }
    Ok(())
}

pub(super) fn write_credit_element(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    credit: &MovieNfoCredit,
) -> Result<(), NfoWriteError> {
    if credit.provider_id.trim().is_empty() || credit.name.trim().is_empty() {
        return Ok(());
    }
    let mut start = BytesStart::new(tag);
    start.push_attribute(("tmdbid", credit.provider_id.as_str()));
    writer
        .write_event(Event::Start(start))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    write_text(writer, &credit.name)?;
    end_element(writer, tag)
}

pub(super) fn append_provider_ids(
    writer: &mut Writer<Vec<u8>>,
    provider_ids: &BTreeMap<String, String>,
) -> Result<(), NfoWriteError> {
    let normalized = crate::application::metadata::normalize_provider_ids(provider_ids);
    for (provider, id) in &normalized {
        let Some(tag) = (match provider.as_str() {
            "tmdb" => Some("tmdbid"),
            "imdb" => Some("imdbid"),
            "tvdb" => Some("tvdbid"),
            "wikidata" => Some("wikidataid"),
            _ => None,
        }) else {
            continue;
        };
        write_uniqueid(writer, provider, id, provider == "tmdb")?;
        write_simple_element(writer, tag, id)?;
        if provider == "imdb" {
            write_simple_element(writer, "id", id)?;
        }
    }
    Ok(())
}

pub(super) fn write_uniqueid(
    writer: &mut Writer<Vec<u8>>,
    provider: &str,
    id: &str,
    default: bool,
) -> Result<(), NfoWriteError> {
    let mut uniqueid = BytesStart::new("uniqueid");
    uniqueid.push_attribute(("type", provider));
    if default {
        uniqueid.push_attribute(("default", "true"));
    }
    writer
        .write_event(Event::Start(uniqueid))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    write_text(writer, id)?;
    end_element(writer, "uniqueid")
}

pub(super) fn start_element(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    attribute: Option<(&str, &str)>,
) -> Result<(), NfoWriteError> {
    let mut start = BytesStart::new(tag);
    if let Some((name, value)) = attribute {
        start.push_attribute((name, value));
    }
    writer
        .write_event(Event::Start(start))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))
}

pub(super) fn end_element(writer: &mut Writer<Vec<u8>>, tag: &str) -> Result<(), NfoWriteError> {
    writer
        .write_event(Event::End(BytesEnd::new(tag)))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))
}

pub(super) fn write_simple_element(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    value: &str,
) -> Result<(), NfoWriteError> {
    if value.trim().is_empty() {
        return Ok(());
    }
    start_element(writer, tag, None)?;
    write_text(writer, value)?;
    end_element(writer, tag)
}

pub(super) fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub async fn write_nfo_atomically(target: &Path, patch: &NfoMetadata) -> Result<(), NfoWriteError> {
    write_nfo_atomically_with_hook(target, patch, None)
        .await
        .map(|_| ())
}

pub async fn write_movie_nfo_atomically(
    target: &Path,
    patch: &MovieNfoMetadata,
) -> Result<(), NfoWriteError> {
    write_nfo_atomically_with_rewriter(target, |original| rewrite_movie_nfo(original, patch), None)
        .await
        .map(|_| ())
}

pub async fn write_series_nfo_atomically(
    target: &Path,
    patch: &MovieNfoMetadata,
) -> Result<(), NfoWriteError> {
    write_nfo_atomically_with_rewriter(target, |original| rewrite_series_nfo(original, patch), None)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn single_pass_decode_handles_v2_reordered_legacy_and_error_cases() {
        let semantic_fp = [0x11_u8; 32];
        let relation_fp = [0x22_u8; 32];
        let details = LocalNfoDetails {
            rating: Some(7.8),
            tagline: Some("Single pass".to_owned()),
            genres: vec!["Sci-Fi".to_owned(), "Drama".to_owned()],
            provider_ids: BTreeMap::from([("tmdb".to_owned(), "603".to_owned())]),
            ..LocalNfoDetails::default()
        };

        // Standard compact v2 envelope.
        let encoded = encode_local_nfo_cache(&details, Some(&semantic_fp), Some(&relation_fp))
            .expect("encode v2 envelope");
        let decoded = decode_local_nfo_cache(&encoded).expect("decode v2 envelope");
        assert_eq!(decoded.details, details);
        assert_eq!(
            decoded.semantic_fingerprint.as_deref(),
            Some(semantic_fp.as_slice())
        );
        assert_eq!(
            decoded.relation_fingerprint.as_deref(),
            Some(relation_fp.as_slice())
        );

        // Reordered keys (details before schemaVersion) and byte-array fingerprint.
        let reordered = serde_json::json!({
            "details": {
                "rating": 7.8,
                "tagline": "Single pass",
                "genres": ["Sci-Fi", "Drama"],
                "providerIds": { "tmdb": "603" }
            },
            "relationFingerprint": relation_fp.to_vec(),
            "schemaVersion": 2,
            "semanticFingerprint": "11".repeat(32),
        })
        .to_string();
        let decoded_reordered =
            decode_local_nfo_cache(&reordered).expect("decode reordered envelope");
        assert_eq!(decoded_reordered.details, details);
        assert_eq!(
            decoded_reordered.semantic_fingerprint.as_deref(),
            Some(semantic_fp.as_slice())
        );
        assert_eq!(
            decoded_reordered.relation_fingerprint.as_deref(),
            Some(relation_fp.as_slice())
        );

        // Legacy unwrapped flat details object.
        let legacy_flat = serde_json::to_string(&details).expect("encode legacy flat");
        let decoded_flat = decode_local_nfo_cache(&legacy_flat).expect("decode legacy flat");
        assert_eq!(decoded_flat.details, details);
        assert_eq!(decoded_flat.semantic_fingerprint, None);
        assert_eq!(decoded_flat.relation_fingerprint, None);

        // Empty JSON object.
        let decoded_empty = decode_local_nfo_cache("{}").expect("decode empty object");
        assert_eq!(decoded_empty.details, LocalNfoDetails::default());

        // Unsupported schema version returns UnsupportedSchemaVersion even with incompatible details.
        let unsupported = r#"{"schemaVersion":99,"details":{"unknownFutureShape":123}}"#;
        assert!(matches!(
            decode_local_nfo_cache(unsupported),
            Err(DecodeLocalNfoCacheError::UnsupportedSchemaVersion)
        ));

        // Missing details in v2 envelope returns Malformed.
        assert!(matches!(
            decode_local_nfo_cache(r#"{"schemaVersion":2}"#),
            Err(DecodeLocalNfoCacheError::Malformed(_))
        ));

        // Non-object root or null schemaVersion returns Malformed.
        assert!(matches!(
            decode_local_nfo_cache("[]"),
            Err(DecodeLocalNfoCacheError::Malformed(_))
        ));
        assert!(matches!(
            decode_local_nfo_cache(r#"{"schemaVersion":null,"details":{}}"#),
            Err(DecodeLocalNfoCacheError::Malformed(_))
        ));
    }

    #[tokio::test]
    async fn usable_with_fingerprint_hits_decode_cache_for_single_and_batch_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-1', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        for item_id in ["item-a", "item-b"] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, 'lib-1', 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }

        let store = LocalNfoMetadataStore::new(database.clone());
        let source_a = [0xaa_u8; 32];
        let semantic_a = [0xbb_u8; 32];
        let source_b = [0xcc_u8; 32];
        let details_a = LocalNfoDetails {
            rating: Some(8.4),
            ..LocalNfoDetails::default()
        };
        let details_b = LocalNfoDetails {
            rating: Some(9.1),
            ..LocalNfoDetails::default()
        };
        store
            .write_item_with_semantic_fingerprint(
                "item-a",
                &source_a,
                Some(&semantic_a),
                Some(&source_a),
                &details_a,
            )
            .await?;
        store
            .write_item_with_semantic_fingerprint(
                "item-b",
                &source_b,
                Some(&source_b),
                Some(&source_b),
                &details_b,
            )
            .await?;

        // First single-item read populates the envelope decode cache.
        let first = store
            .read_item_if_usable_with_fingerprint("item-a")
            .await?
            .expect("item-a cached");
        assert_eq!(first.0.rating, Some(8.4));
        assert_eq!(first.1, source_a);
        assert_eq!(first.2.as_deref(), Some(semantic_a.as_slice()));

        // Corrupt JSON in place without altering fingerprint/bytes/updated_at: a cache hit
        // returns the in-memory decoded envelope without touching the JSON column.
        sqlx::query("UPDATE media_item_nfo_cache SET json = 'not json' WHERE item_id = 'item-a'")
            .execute(database.pool())
            .await?;
        let cached = store
            .read_item_if_usable_with_fingerprint("item-a")
            .await?
            .expect("item-a should serve from decode cache");
        assert_eq!(cached.0.rating, Some(8.4));
        assert_eq!(cached.2.as_deref(), Some(semantic_a.as_slice()));

        // Batch read serves item-a from decode cache and fetches item-b from DB.
        let ids = vec!["item-a".to_owned(), "item-b".to_owned()];
        let batch = store.read_items_if_usable_with_fingerprint(&ids).await?;
        assert_eq!(batch.get("item-a").and_then(|v| v.0.rating), Some(8.4));
        assert_eq!(batch.get("item-b").and_then(|v| v.0.rating), Some(9.1));

        // Corrupt item-b JSON as well; second batch read serves both purely from memory.
        sqlx::query("UPDATE media_item_nfo_cache SET json = 'not json' WHERE item_id = 'item-b'")
            .execute(database.pool())
            .await?;
        database.reset_query_count();
        let batch_cached = store.read_items_if_usable_with_fingerprint(&ids).await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(
            batch_cached.get("item-a").and_then(|v| v.0.rating),
            Some(8.4)
        );
        assert_eq!(
            batch_cached.get("item-b").and_then(|v| v.0.rating),
            Some(9.1)
        );

        // Changing media_items.nfo_metadata_fingerprint invalidates the cache.
        sqlx::query("UPDATE media_items SET nfo_metadata_fingerprint = ? WHERE id = 'item-a'")
            .bind(vec![0xdd_u8; 32])
            .execute(database.pool())
            .await?;
        assert!(
            store
                .read_item_if_usable_with_fingerprint("item-a")
                .await?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn rewrite_nfo_with_root_suppresses_old_general_ref_in_replaced_fields() {
        let original =
            b"<movie><title>Tom &amp; Jerry</title><plot>Keep &amp; untouched</plot></movie>";
        let patch = NfoMetadata {
            title: Some("New Title".to_owned()),
            ..NfoMetadata::default()
        };
        let rewritten = rewrite_nfo_with_root(original, &patch, "movie", false)
            .expect("rewrite NFO with entity reference");
        let output = String::from_utf8(rewritten).expect("valid UTF-8");
        assert_eq!(
            output,
            "<movie><title>New Title</title><plot>Keep &amp; untouched</plot></movie>"
        );

        let entity_only = b"<movie><title>&amp;</title></movie>";
        let rewritten_entity_only = rewrite_nfo_with_root(entity_only, &patch, "movie", false)
            .expect("rewrite entity-only field");
        assert_eq!(
            String::from_utf8(rewritten_entity_only).expect("valid UTF-8"),
            "<movie><title>New Title</title></movie>"
        );
    }

    #[test]
    fn rewrite_nfo_fileinfo_strips_old_streamdetails_text_and_handles_self_closing_root() {
        let new_streamdetails =
            b"<streamdetails><video><codec>hevc</codec></video></streamdetails>";

        let with_existing = b"<movie><title>Film</title><fileinfo><streamdetails><video><codec>h264</codec><language>eng &amp; zho</language></video></streamdetails></fileinfo></movie>";
        let rewritten = rewrite_nfo_fileinfo(with_existing, Some(new_streamdetails))
            .expect("rewrite existing fileinfo");
        let rewritten_str = String::from_utf8(rewritten).expect("valid UTF-8");
        assert_eq!(
            rewritten_str,
            "<movie><title>Film</title><fileinfo><streamdetails><video><codec>hevc</codec></video></streamdetails></fileinfo></movie>"
        );

        let self_closing_root = b"<movie/>";
        let rewritten_root = rewrite_nfo_fileinfo(self_closing_root, Some(new_streamdetails))
            .expect("rewrite self-closing root");
        let rewritten_root_str = String::from_utf8(rewritten_root).expect("valid UTF-8");
        assert_eq!(
            rewritten_root_str,
            "<movie><fileinfo><streamdetails><video><codec>hevc</codec></video></streamdetails></fileinfo></movie>"
        );
    }
}
