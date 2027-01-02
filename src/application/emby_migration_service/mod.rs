use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{fs, io::AsyncWriteExt, sync::Mutex};
use uuid::Uuid;

use crate::{
    application::emby_migration::{
        EmbyMigrationPluginClient, EmbyMigrationSource, HistoryCapability, MAX_LOOKUP_ITEM_IDS,
        MigrationConnectionInfo, MigrationInputError, MigrationItem, MigrationItemPage,
        MigrationLibraryFolder, MigrationMergePolicy, MigrationScope, MigrationSourceFilter,
        MigrationUser, MigrationUserData, MigrationUserPage, MigrationUserStateFilter,
        StoredItemState, requested_fields_for_state_filters,
    },
    application::job_runner::{CancelRegistry, run_supervised_job},
    application::plugin_runtime::PluginRuntimeError,
    application::plugins::PluginServiceError,
    auth::users::{UserRecord, UserStore, UserStoreError, UserUpdate},
    storage::{
        Database, EmbyMigrationHandledItemBatch, EmbyMigrationImportRecordBatch,
        EmbyMigrationItemMatchBatch, EmbyMigrationItemPageBatch, EmbyMigrationJobProgress,
        EmbyMigrationPersonFavoriteBatch, EmbyMigrationPersonFavoriteStateBatch,
        EmbyMigrationUserItemStateBatch, EmbyMigrationUserItemStateFields,
        MigrationMediaIdentityLookup, MigrationPersonIdentityLookup, NewEmbyMigrationJob,
        StorageError, StoredEmbyMigrationImportRecord, StoredEmbyMigrationItemMatch,
        StoredEmbyMigrationJob, StoredEmbyMigrationPersonFavorite, StoredEmbyMigrationSource,
        StoredEmbyMigrationUserBinding, StoredEmbyMigrationUserLink, StoredMigrationMediaIdentity,
        StoredMigrationPersonIdentity, StoredPlaybackHistoryEvent,
    },
};

const SECRET_DIRECTORY: &str = "plugin-secrets/emby-migration";
const MAX_LABEL_LENGTH: usize = 128;
const MAX_JOB_PAGE_SIZE: i64 = 100;
const MAX_SELECTED_USER_COUNT: usize = 1_000;
const MAX_SELECTED_LIBRARY_COUNT: usize = 1_000;
const MAX_MIGRATION_PAGE_RECOVERY_RPCS: u64 = 32;
const MAX_SOURCE_RATE_LIMIT_RETRIES: u32 = 3;
const SOURCE_RATE_LIMIT_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const SOURCE_RATE_LIMIT_RETRY_MAX_DELAY: Duration = Duration::from_secs(4);
const MAX_MEDIA_IDENTITY_CACHE_ENTRIES: usize = 4_096;
const MAX_MEDIA_IDENTITY_CACHE_IDENTITIES: usize = 8_192;
const MAX_PERSON_IDENTITY_CACHE_ENTRIES: usize = 64;
const MAX_PERSON_IDENTITY_CACHE_IDENTITIES: usize = 8_192;
const MAX_MIGRATION_USER_BINDING_BATCH_SIZE: usize = 100;

struct PreparedMigrationUser {
    link: StoredEmbyMigrationUserLink,
    binding: Option<StoredEmbyMigrationUserBinding>,
}

#[derive(Default)]
struct MigrationExecutionGate {
    creation: Mutex<()>,
    queued_jobs: Mutex<HashSet<String>>,
    runner: Mutex<()>,
}

impl MigrationExecutionGate {
    async fn claim(&self, job_id: &str) -> bool {
        self.queued_jobs.lock().await.insert(job_id.to_owned())
    }

    async fn release(&self, job_id: &str) {
        self.queued_jobs.lock().await.remove(job_id);
    }
}

#[derive(Clone)]
pub struct EmbyMigrationService {
    database: Database,
    user_store: Arc<OnceLock<UserStore>>,
    plugin: EmbyMigrationPluginClient,
    config_dir: PathBuf,
    execution: Arc<MigrationExecutionGate>,
    cancellations: CancelRegistry,
}

#[derive(Debug)]
struct RetriedSourceCall<T> {
    value: T,
    attempts: u64,
    rate_limited_responses: u64,
}

#[derive(Debug)]
struct RetriedSourceCallError {
    error: PluginServiceError,
    attempts: u64,
    rate_limited_responses: u64,
}

/// Retry only source responses explicitly classified as transient rate limits
/// or upstream 5xx failures. The retry budget is deliberately small and the
/// delay is capped so a degraded source cannot stall a migration indefinitely.
async fn retry_rate_limited_source_call<T, F, Fut>(
    mut operation: F,
) -> Result<RetriedSourceCall<T>, RetriedSourceCallError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, PluginServiceError>>,
{
    retry_rate_limited_source_call_with_limit(&mut operation, MAX_SOURCE_RATE_LIMIT_RETRIES).await
}

async fn retry_rate_limited_source_call_with_limit<T, F, Fut>(
    operation: &mut F,
    max_retries: u32,
) -> Result<RetriedSourceCall<T>, RetriedSourceCallError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, PluginServiceError>>,
{
    let mut attempts = 0_u64;
    let mut rate_limited_responses = 0_u64;
    loop {
        attempts += 1;
        match operation().await {
            Ok(value) => {
                return Ok(RetriedSourceCall {
                    value,
                    attempts,
                    rate_limited_responses,
                });
            }
            Err(error) if is_rate_limited_migration_response(&error) => {
                rate_limited_responses += 1;
                if rate_limited_responses > u64::from(max_retries) {
                    return Err(RetriedSourceCallError {
                        error,
                        attempts,
                        rate_limited_responses,
                    });
                }
                tokio::time::sleep(source_rate_limit_retry_delay(rate_limited_responses)).await;
            }
            Err(error) => {
                return Err(RetriedSourceCallError {
                    error,
                    attempts,
                    rate_limited_responses,
                });
            }
        }
    }
}

fn source_rate_limit_retry_delay(retry_number: u64) -> Duration {
    let exponent = retry_number.saturating_sub(1).min(31) as u32;
    let factor = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let delay_millis = 250_u64
        .saturating_mul(factor)
        .min(SOURCE_RATE_LIMIT_RETRY_MAX_DELAY.as_millis() as u64);
    SOURCE_RATE_LIMIT_RETRY_BASE_DELAY.max(Duration::from_millis(delay_millis))
}

mod matching;
mod runner;
mod views;
#[allow(unused_imports)]
use matching::*;
#[allow(unused_imports)]
use runner::*;
pub use views::*;
#[cfg(test)]
mod emby_migration_tests;
