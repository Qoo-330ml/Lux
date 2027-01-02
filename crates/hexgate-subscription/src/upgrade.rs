use hexgate_core::{Result, normalize_cloud_path};
use hexgate_db::{OrganizerRecordQuery, Store};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

use crate::ruleset::QualitySnapshot;
use crate::scorer::{CandidateInput, QualityPreference, score_candidate};

/// Resolved target metadata for upgrading/washing an already-fulfilled cloud file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WashTargetInfo {
    pub old_storage_id: String,
    pub old_remote_path: String,
    /// Real cloud `remote_file_id` resolved via Stage 2A `Store::resolve_remote_file_id_by_path`
    /// (with fallback to `organizer_records`).
    pub old_remote_file_id: Option<String>,
    pub old_quality: Option<QualitySnapshot>,
    pub target_quality: QualitySnapshot,
    pub reason: String,
}

/// Resolve the cloud `remote_file_id` for an existing file slated for subscription wash deletion.
///
/// Lookup order:
/// 1. `Store::resolve_remote_file_id_by_path(storage_id, remote_path)` (`remote_file_cache` -> `files`)
/// 2. Driver-agnostic `Store::resolve_remote_file_id_by_path("", remote_path)` if `storage_id` was non-empty
/// 3. Succeeded `organizer_records` matching normalized `current_path` or `target_path`.
pub async fn resolve_wash_target_remote_file_id(
    store: &Store,
    storage_id: &str,
    remote_path: &str,
) -> Result<Option<String>> {
    let norm = normalize_cloud_path(remote_path);
    if norm == "/" {
        return Ok(None);
    }
    if let Some(fid) = store
        .resolve_remote_file_id_by_path(storage_id, &norm)
        .await?
        && !fid.trim().is_empty()
    {
        return Ok(Some(fid));
    }
    if !storage_id.trim().is_empty()
        && let Some(fid) = store.resolve_remote_file_id_by_path("", &norm).await?
        && !fid.trim().is_empty()
    {
        return Ok(Some(fid));
    }
    // Fallback to organizer_records when the file was organized before cache population
    if let Ok((rows, _)) = store
        .query_organizer_records_with_meta(&OrganizerRecordQuery {
            status: Some("success".into()),
            limit: Some(200),
            ..Default::default()
        })
        .await
    {
        for r in rows {
            let cur = normalize_cloud_path(&r.record.current_path);
            let tgt = normalize_cloud_path(&r.record.target_path);
            if (cur == norm || tgt == norm) && !r.record.remote_file_id.trim().is_empty() {
                return Ok(Some(r.record.remote_file_id));
            }
        }
    }
    Ok(None)
}

/// Construct a [`WashTargetInfo`] with `old_remote_file_id` automatically resolved from `Store`.
pub async fn build_wash_target_info(
    store: &Store,
    storage_id: &str,
    old_remote_path: &str,
    old_quality: Option<QualitySnapshot>,
    target_quality: QualitySnapshot,
    reason: impl Into<String>,
) -> Result<WashTargetInfo> {
    let old_remote_file_id =
        resolve_wash_target_remote_file_id(store, storage_id, old_remote_path).await?;
    Ok(WashTargetInfo {
        old_storage_id: storage_id.trim().to_owned(),
        old_remote_path: old_remote_path.trim().to_owned(),
        old_remote_file_id,
        old_quality,
        target_quality,
        reason: reason.into(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeDecision {
    pub should_upgrade: bool,
    pub current_score: i32,
    pub candidate_score: i32,
    pub delta: i32,
    pub reason: String,
}

/// Evaluate whether a newly discovered candidate justifies upgrading an already-downloaded file,
/// honoring both minimum score improvement (`min_delta`) and optional quality cutoff (`cutoff_score`).
///
/// Pure media quality comparison: strips channel/delivery bonuses (`instant_cloud`, `FREE`,
/// `seeders`, `H&R`) from both sides so cloud candidates cannot self-wash identical releases
/// or downgrade higher-resolution local files.
pub fn evaluate_upgrade(
    current_title: &str,
    candidate: &CandidateInput,
    pref: &QualityPreference,
    min_delta: i32,
    cutoff_score: Option<i32>,
) -> UpgradeDecision {
    let cur_input = CandidateInput {
        fingerprint: "current".into(),
        source_kind: "local".into(),
        title: current_title.to_owned(),
        download_url: String::new(),
        receive_code: String::new(),
        size_bytes: 0,
        seeders: None,
        hit_and_run: None,
        download_factor: None,
        ..Default::default()
    };
    let cand_quality_input = CandidateInput {
        fingerprint: candidate.fingerprint.clone(),
        source_kind: "local".into(),
        title: candidate.title.clone(),
        subtitle: candidate.subtitle.clone(),
        download_url: String::new(),
        receive_code: String::new(),
        size_bytes: 0,
        seeders: None,
        hit_and_run: None,
        download_factor: None,
        ..Default::default()
    };
    let cur = score_candidate(&cur_input, pref);
    let cand = score_candidate(&cand_quality_input, pref);
    let delta = cand.score - cur.score;

    // Forbid downgrading resolution when current resolution is known and strictly higher.
    let cur_res_rank = crate::ruleset::resolution_rank(&cur.resolution);
    let cand_res_rank = crate::ruleset::resolution_rank(&cand.resolution);
    if cur_res_rank > 0 && cand_res_rank > 0 && cand_res_rank < cur_res_rank {
        return UpgradeDecision {
            should_upgrade: false,
            current_score: cur.score,
            candidate_score: cand.score,
            delta,
            reason: format!(
                "refused resolution downgrade ({} -> {})",
                cur.resolution, cand.resolution
            ),
        };
    }

    if let Some(cutoff) = cutoff_score
        && cur.score >= cutoff
    {
        return UpgradeDecision {
            should_upgrade: false,
            current_score: cur.score,
            candidate_score: cand.score,
            delta,
            reason: format!(
                "current file already reached cutoff ({} >= {cutoff})",
                cur.score
            ),
        };
    }

    if delta >= min_delta.max(1) {
        UpgradeDecision {
            should_upgrade: true,
            current_score: cur.score,
            candidate_score: cand.score,
            delta,
            reason: format!(
                "quality improved by +{delta} ({} -> {})",
                cur.score, cand.score
            ),
        }
    } else {
        UpgradeDecision {
            should_upgrade: false,
            current_score: cur.score,
            candidate_score: cand.score,
            delta,
            reason: format!("delta {delta} below upgrade threshold {min_delta}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectedLink {
    pub kind: String,
    pub url: String,
    pub share_code: String,
    pub receive_code: String,
    pub info_hash: String,
}

static RE_115_SHARE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)https?://(?:115\.com|115cdn\.com|anxia\.com)/s/([a-z0-9_-]+)(?:\?[^\s]*password=([a-z0-9]{4}))?").unwrap()
});
static RE_PASSCODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:访问码|提取码|密码|password)[：:\s=]*([a-z0-9]{4})").unwrap()
});
static RE_MAGNET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)magnet:\?xt=urn:btih:([a-f0-9]{40}|[a-z2-7]{32})[^\s]*").unwrap()
});
static RE_ED2K: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)ed2k://\|file\|[^|\r\n]+\|\d+\|[a-f0-9]{32}\|(?:[^\s|]+\|)*\/").unwrap()
});

/// Inspect user-submitted text or URL and extract 115 share links (with receive code),
/// magnet URIs (with info_hash), or ed2k links — powers `/api/link/inspect` & `/api/link/submit`.
pub fn inspect_resource_links(raw: &str) -> Vec<InspectedLink> {
    let mut out = Vec::new();
    let global_pass = RE_PASSCODE
        .captures(raw)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();

    for cap in RE_115_SHARE.captures_iter(raw) {
        let url = cap
            .get(0)
            .map(|m| m.as_str())
            .unwrap_or_default()
            .to_owned();
        let share_code = cap
            .get(1)
            .map(|m| m.as_str())
            .unwrap_or_default()
            .to_owned();
        let recv = cap
            .get(2)
            .map(|m| m.as_str().to_owned())
            .unwrap_or_else(|| global_pass.clone());
        out.push(InspectedLink {
            kind: "115_share".into(),
            url,
            share_code,
            receive_code: recv,
            info_hash: String::new(),
        });
    }

    for cap in RE_MAGNET.captures_iter(raw) {
        let url = cap
            .get(0)
            .map(|m| m.as_str())
            .unwrap_or_default()
            .to_owned();
        let hash = cap
            .get(1)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        out.push(InspectedLink {
            kind: "magnet".into(),
            url,
            share_code: String::new(),
            receive_code: String::new(),
            info_hash: hash,
        });
    }

    for m in RE_ED2K.find_iter(raw) {
        let link_url = m.as_str().to_owned();
        let info_hash = crate::offline::extract_ed2k_info_hash(&link_url).unwrap_or_default();
        out.push(InspectedLink {
            kind: "ed2k".into(),
            url: link_url,
            share_code: String::new(),
            receive_code: String::new(),
            info_hash,
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_quality_upgrade_and_respects_cutoff() {
        let pref = QualityPreference::default();
        let cand_4k = CandidateInput {
            fingerprint: "c1".into(),
            source_kind: "tg".into(),
            title: "Dune.2024.2160p.REMUX.DV.HEVC.中字.mkv".into(),
            download_url: "https://115cdn.com/s/abc".into(),
            receive_code: "1234".into(),
            size_bytes: 50_000_000_000,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        };

        let d1 = evaluate_upgrade("Dune.2024.720p.WEB-DL.x264.mkv", &cand_4k, &pref, 20, None);
        assert!(d1.should_upgrade);
        assert!(d1.delta >= 20);

        // If already at cutoff, skip upgrade.
        let d2 = evaluate_upgrade(
            "Dune.2024.2160p.WEB-DL.HEVC.中字.mkv",
            &cand_4k,
            &pref,
            10,
            Some(50),
        );
        assert!(!d2.should_upgrade);
    }

    #[test]
    fn inspects_115_share_magnet_and_ed2k_links() {
        let text = "分享链接 https://115cdn.com/s/sw3abc12345 访问码：9x8y\n\
                    备用磁力 magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=test\n\
                    ed2k://|file|紫色大丽花 (2026).-.S01E06.-.4K.WEB-DL.mkv|345890564|37A4D75B13F5C700682153E133742381|/";
        let links = inspect_resource_links(text);
        assert_eq!(links.len(), 3);
        assert_eq!(links[0].kind, "115_share");
        assert_eq!(links[0].share_code, "sw3abc12345");
        assert_eq!(links[0].receive_code, "9x8y");
        assert_eq!(links[1].kind, "magnet");
        assert_eq!(
            links[1].info_hash,
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(links[2].kind, "ed2k");
        assert!(links[2].url.contains("紫色大丽花 (2026).-.S01E06"));
        assert_eq!(links[2].info_hash, "37a4d75b13f5c700682153e133742381");
    }
}
