use super::*;

pub(in crate::application::scanner) type EpisodeQuickResult =
    Option<(String, ScanReport, Option<(String, String)>)>;

pub(in crate::application::scanner) struct ReconciliationScanWork {
    pub(in crate::application::scanner) entry: StoredReconciliationScanEntry,
    pub(in crate::application::scanner) path: PathBuf,
    pub(in crate::application::scanner) classification: MixedClassification,
}

#[derive(Clone)]
pub(in crate::application::scanner) struct ReconciliationRegularWork {
    pub(in crate::application::scanner) index: usize,
    pub(in crate::application::scanner) entry: StoredReconciliationScanEntry,
    pub(in crate::application::scanner) root: StoredLibraryRoot,
    pub(in crate::application::scanner) path: PathBuf,
    pub(in crate::application::scanner) classification: MixedClassification,
}

pub(in crate::application::scanner) enum MovieQuickScanResult {
    Unchanged {
        entry_id: String,
        report: ScanReport,
    },
    Rescan,
    RescanWithVariantSuffix(String),
}

pub(in crate::application::scanner) fn reconciliation_regular_group_key(
    root_id: &str,
    path: &Path,
    classification: MixedClassification,
    inferred_suffix: Option<&str>,
    fallback_index: usize,
) -> String {
    let parsed_key = match classification {
        MixedClassification::Movie => path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| {
                inferred_suffix
                    .and_then(|suffix| parse_movie_filename_with_variant_suffix(name, suffix))
                    .or_else(|| parse_movie_filename(name))
            })
            .map(|parsed| {
                format!(
                    "movie:{}:{:?}:{:?}",
                    parsed.sort_title, parsed.production_year, parsed.provider_ids
                )
            }),
        MixedClassification::Episode => path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(parse_episode_filename)
            .map(|parsed| {
                format!(
                    "episode:{}:{:?}:{:?}:{:?}",
                    parsed.sort_title, parsed.production_year, parsed.season, parsed.episode
                )
            }),
        MixedClassification::Unresolved => None,
    };
    parsed_key.map_or_else(
        || format!("path:{root_id}:{fallback_index}"),
        |key| format!("{root_id}:{key}"),
    )
}

pub(in crate::application::scanner) fn unwrap_scanner_task<T>(
    outcome: Result<Result<T, ScannerError>, tokio::task::JoinError>,
    task_label: &str,
) -> Result<T, ScannerError> {
    match outcome {
        Ok(result) => result,
        Err(error) => Err(ScannerError::Io {
            path: PathBuf::from(task_label),
            source: std::io::Error::other(error.to_string()),
        }),
    }
}
