//! Multi-line cloud offline URL splitting, entry parsing, line-level fingerprinting,
//! and wanted-unit batch matching (aligned with Go `buildCloudOfflineBatches`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hexgate_db::SubscriptionWantedItemRow;
use hexgate_organizer::is_video_file;
use sha2::{Digest, Sha256};
use url::Url;

use crate::identity::{CandidateIdentityInput, parse_candidate};

/// One concrete offline submission unit produced by splitting a single-line or multi-line
/// cloud offline candidate payload and matching lines against pending wanted episodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineSubmissionBatch {
    pub url: String,
    pub file_name: String,
    pub wanted_ids: Vec<i64>,
    pub units: Vec<(i64, i64)>,
    pub fingerprint: String,
}

/// Split a raw offline URL blob (potentially containing `\r\n`, `\r`, or `\n`-separated links)
/// into trimmed, deduplicated, non-empty URLs while preserving original order.
pub fn split_offline_urls(raw: &str) -> Vec<String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Compute the deterministic 16-hex short hash matching Go `hashShort` (`sha256(trimmed)[:16]`).
fn hash_short(raw: &str) -> String {
    let digest = Sha256::digest(raw.trim().as_bytes());
    let full = hex::encode(digest);
    full[..16].to_owned()
}

/// Build the per-line attempt/blacklist fingerprint matching Go `offlineLineFingerprint`:
/// `<base_fp>#line:<sha256(trimmed_url)[:16]>`.
pub fn offline_line_fingerprint(base_fp: &str, raw_url: &str) -> String {
    format!("{}#line:{}", base_fp, hash_short(raw_url))
}

/// Extract the lowercase 32-hex ED2K file hash from a **single-line** `ed2k://|file|...` link.
///
/// Multi-line payloads are intentionally rejected (`None`) so callers can never mistake a
/// multi-line bundle for the first line's hash.
pub fn extract_ed2k_info_hash(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    if !trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"ed2k://"))
    {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('|').collect();
    if parts.len() >= 5 && parts[1].trim().eq_ignore_ascii_case("file") {
        let hash = parts[4].trim();
        if hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Parse a single offline URL entry into `(file_name, file_size_bytes, is_ed2k)`.
pub fn parse_offline_url_entry(raw_url: &str) -> (String, i64, bool) {
    let trimmed = raw_url.trim();
    let lower = trimmed.to_ascii_lowercase();

    if lower.starts_with("ed2k://") {
        let parts: Vec<&str> = trimmed.split('|').collect();
        if parts.len() >= 5 && parts[1].trim().eq_ignore_ascii_case("file") {
            let decoded_name = urlencoding::decode(parts[2])
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| parts[2].to_owned());
            let size = parts[3].trim().parse::<i64>().unwrap_or(0);
            return (decoded_name.trim().to_owned(), size, true);
        }
        return (String::new(), 0, true);
    }

    if lower.starts_with("magnet:?") {
        if let Ok(parsed) = Url::parse(trimmed) {
            for (k, v) in parsed.query_pairs() {
                if k == "dn" {
                    return (v.trim().to_owned(), 0, false);
                }
            }
        }
        return (String::new(), 0, false);
    }

    if (lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://"))
        && let Ok(parsed) = Url::parse(trimmed)
        && let Some(base) = parsed
            .path_segments()
            .and_then(|mut segs| segs.next_back())
            .filter(|s| !s.is_empty() && *s != ".")
    {
        let decoded = urlencoding::decode(base)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| base.to_owned());
        let clean = decoded.trim();
        if !clean.is_empty() && clean != "." && clean != "/" {
            return (clean.to_owned(), 0, false);
        }
    }

    (String::new(), 0, false)
}

fn has_non_empty_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| !e.trim().is_empty())
}

fn sort_wanted_rows(rows: &mut [SubscriptionWantedItemRow]) {
    rows.sort_by_key(|w| (w.season_number, w.episode_number, w.id));
}

fn batch_from_rows(
    url: String,
    file_name: String,
    fingerprint: String,
    mut matched: Vec<SubscriptionWantedItemRow>,
) -> OfflineSubmissionBatch {
    sort_wanted_rows(&mut matched);
    let wanted_ids = matched.iter().filter(|w| w.id > 0).map(|w| w.id).collect();
    let units = matched
        .iter()
        .map(|w| (w.season_number, w.episode_number))
        .collect();
    OfflineSubmissionBatch {
        url,
        file_name,
        wanted_ids,
        units,
        fingerprint,
    }
}

/// Split a single-line or multi-line offline URL payload and match individual lines against the
/// pending wanted units, skipping non-video files, unrelated episodes, and blacklisted `#line:`
/// fingerprints.
///
/// Returns `(batches, is_multi_line, skipped_lines)`.
pub fn build_cloud_offline_batches(
    media_kind: &str,
    base_fp: &str,
    raw_url: &str,
    units: &[SubscriptionWantedItemRow],
    blacklisted_fps: &HashSet<String>,
) -> (Vec<OfflineSubmissionBatch>, bool, usize) {
    let lines = split_offline_urls(raw_url);
    if lines.is_empty() || units.is_empty() {
        return (Vec::new(), false, 0);
    }

    let is_movie = media_kind.trim().eq_ignore_ascii_case("movie");

    if lines.len() == 1 {
        let line = lines[0].clone();
        let (name, _, is_ed2k) = parse_offline_url_entry(&line);
        let mut effective_units = units.to_vec();
        if is_ed2k && !is_movie && !name.is_empty() {
            if !is_video_file(&name) {
                return (Vec::new(), false, 1);
            }
            let parsed = parse_candidate(&CandidateIdentityInput {
                title: name.clone(),
                ..Default::default()
            });
            if parsed.season_explicit && !parsed.episodes.is_empty() {
                let matched: Vec<SubscriptionWantedItemRow> = units
                    .iter()
                    .filter(|u| {
                        u.season_number == i64::from(parsed.season)
                            && i32::try_from(u.episode_number)
                                .is_ok_and(|ep| parsed.episodes.contains(&ep))
                    })
                    .cloned()
                    .collect();
                if matched.is_empty() {
                    return (Vec::new(), false, 1);
                }
                effective_units = matched;
            }
        }
        return (
            vec![batch_from_rows(
                line,
                name,
                base_fp.to_owned(),
                effective_units,
            )],
            false,
            0,
        );
    }

    if is_movie {
        let mut best_idx: Option<usize> = None;
        let mut best_size: i64 = -1;
        let mut best_name = String::new();
        for (i, line) in lines.iter().enumerate() {
            let line_fp = offline_line_fingerprint(base_fp, line);
            if blacklisted_fps.contains(&line_fp) {
                continue;
            }
            let (name, size, is_ed2k) = parse_offline_url_entry(line);
            if is_ed2k && (name.is_empty() || !is_video_file(&name)) {
                continue;
            }
            if !is_ed2k
                && !name.is_empty()
                && has_non_empty_extension(&name)
                && !is_video_file(&name)
            {
                continue;
            }
            if best_idx.is_none() || size > best_size {
                best_idx = Some(i);
                best_size = size;
                best_name = name;
            }
        }
        let Some(idx) = best_idx else {
            return (Vec::new(), true, lines.len());
        };
        let best_line = lines[idx].clone();
        let best_fp = offline_line_fingerprint(base_fp, &best_line);
        return (
            vec![batch_from_rows(
                best_line,
                best_name,
                best_fp,
                units.to_vec(),
            )],
            true,
            lines.len().saturating_sub(1),
        );
    }

    let mut pending_map: HashMap<(i64, i64), SubscriptionWantedItemRow> =
        HashMap::with_capacity(units.len());
    let mut seasons_seen: HashSet<i64> = HashSet::new();
    let mut single_season: i64 = 0;
    for w in units {
        pending_map.insert((w.season_number, w.episode_number), w.clone());
        seasons_seen.insert(w.season_number);
        single_season = w.season_number;
    }
    if seasons_seen.len() != 1 {
        single_season = 0;
    }

    let mut assigned_coords: HashSet<(i64, i64)> = HashSet::with_capacity(units.len());
    let mut batches: Vec<OfflineSubmissionBatch> = Vec::new();
    let mut skipped: usize = 0;

    for line in &lines {
        let line_fp = offline_line_fingerprint(base_fp, line);
        if blacklisted_fps.contains(&line_fp) {
            skipped += 1;
            continue;
        }
        let (name, _, is_ed2k) = parse_offline_url_entry(line);
        if name.is_empty() {
            skipped += 1;
            continue;
        }
        if is_ed2k {
            if !is_video_file(&name) {
                skipped += 1;
                continue;
            }
        } else if has_non_empty_extension(&name) && !is_video_file(&name) {
            skipped += 1;
            continue;
        }

        let parsed = parse_candidate(&CandidateIdentityInput {
            title: name.clone(),
            ..Default::default()
        });
        let sn = if !parsed.season_explicit && parsed.season <= 0 {
            if single_season > 0 { single_season } else { 1 }
        } else {
            i64::from(parsed.season)
        };

        let mut matched: Vec<SubscriptionWantedItemRow> = Vec::new();
        for &ep in &parsed.episodes {
            let coord = (sn, i64::from(ep));
            if assigned_coords.contains(&coord) {
                continue;
            }
            if let Some(w) = pending_map.get(&coord) {
                assigned_coords.insert(coord);
                matched.push(w.clone());
            }
        }
        if matched.is_empty() {
            skipped += 1;
            continue;
        }

        batches.push(batch_from_rows(line.clone(), name, line_fp, matched));
    }

    batches.sort_by_key(|b| b.units.first().copied().unwrap_or((i64::MAX, i64::MAX)));
    (batches, true, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tv_unit(id: i64, season: i64, episode: i64) -> SubscriptionWantedItemRow {
        SubscriptionWantedItemRow {
            id,
            subscription_id: 47,
            media_item_id: 43,
            kind: "tv".into(),
            season_number: season,
            episode_number: episode,
            in_scope: true,
            air_date: String::new(),
            status: "wanted".into(),
            search_attempts: 0,
            current_file_path: String::new(),
            current_storage_id: String::new(),
            active_info_hash: String::new(),
            emby_synced: false,
            grabbed_at: None,
            fulfilled_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn movie_unit(id: i64) -> SubscriptionWantedItemRow {
        SubscriptionWantedItemRow {
            id,
            subscription_id: 1,
            media_item_id: 1,
            kind: "movie".into(),
            season_number: 0,
            episode_number: 0,
            in_scope: true,
            air_date: String::new(),
            status: "wanted".into(),
            search_attempts: 0,
            current_file_path: String::new(),
            current_storage_id: String::new(),
            active_info_hash: String::new(),
            emby_synced: false,
            grabbed_at: None,
            fulfilled_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    const ZISE_SIX_EPISODES_ED2K: &str = "\
ed2k://|file|紫色大丽花 (2026).-.S01E01.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|3636488996|3A4E95597EBC2ACE5DB50638E9C916B0|/
ed2k://|file|紫色大丽花 (2026).-.S01E02.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|313662277|56F925B2407B8FA9702C2E4BF50D81BC|/
ed2k://|file|紫色大丽花 (2026).-.S01E03.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|300878102|BBD181794015A28CD6026EC4890F7A3A|/
ed2k://|file|紫色大丽花 (2026).-.S01E04.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|4035912449|BE6BAEC0A4854012B7B83FA02C79CB72|/
ed2k://|file|紫色大丽花 (2026).-.S01E05.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|321968086|90D3AC6D56F1288C14BD6C81C1D5267C|/
ed2k://|file|紫色大丽花 (2026).-.S01E06.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|345890564|37A4D75B13F5C700682153E133742381|/";

    #[test]
    fn split_and_extract_rejects_multiline_ed2k_hash() {
        let lines = split_offline_urls(ZISE_SIX_EPISODES_ED2K);
        assert_eq!(lines.len(), 6);
        assert_eq!(extract_ed2k_info_hash(ZISE_SIX_EPISODES_ED2K), None);
        assert_eq!(
            extract_ed2k_info_hash(&lines[5]).as_deref(),
            Some("37a4d75b13f5c700682153e133742381")
        );
    }

    #[test]
    fn line_fingerprint_matches_go_sha256_prefix() {
        // Real record from fnos Go attempt #526:
        // candidate_fingerprint = "5c5db260e1708311aed9c9cb52d2ee4c#line:3497cd0683512902"
        let e05 = "ed2k://|file|紫色大丽花 (2026).-.S01E05.-.4K.WEB-DL.HEVC.AAC2.0.HDR10.10BIT.24FPS.NO-SUB.mkv|321968086|90D3AC6D56F1288C14BD6C81C1D5267C|/";
        assert_eq!(
            offline_line_fingerprint("5c5db260e1708311aed9c9cb52d2ee4c", e05),
            "5c5db260e1708311aed9c9cb52d2ee4c#line:3497cd0683512902"
        );
    }

    #[test]
    fn multiline_tv_ed2k_selects_only_missing_e06() {
        let units = vec![tv_unit(2563, 1, 6)];
        let (batches, is_multi, skipped) = build_cloud_offline_batches(
            "tv",
            "7be144757df8981dc3df85ca4c7f6f9f",
            ZISE_SIX_EPISODES_ED2K,
            &units,
            &HashSet::new(),
        );
        assert!(is_multi);
        assert_eq!(skipped, 5);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].wanted_ids, vec![2563]);
        assert_eq!(batches[0].units, vec![(1, 6)]);
        assert!(batches[0].url.contains("S01E06"));
        assert_eq!(
            extract_ed2k_info_hash(&batches[0].url).as_deref(),
            Some("37a4d75b13f5c700682153e133742381")
        );
        assert!(
            batches[0]
                .fingerprint
                .starts_with("7be144757df8981dc3df85ca4c7f6f9f#line:")
        );
    }

    #[test]
    fn multiline_tv_ed2k_respects_line_blacklist_and_skips_non_video() {
        let lines = split_offline_urls(ZISE_SIX_EPISODES_ED2K);
        let e06_fp = offline_line_fingerprint("basefp", &lines[5]);
        let mut bl = HashSet::new();
        bl.insert(e06_fp);

        let with_sub = format!(
            "{}\ned2k://|file|紫色大丽花 (2026).-.S01E06.-.chs.srt|12345|0123456789ABCDEF0123456789ABCDEF|/",
            ZISE_SIX_EPISODES_ED2K
        );
        let units = vec![tv_unit(2562, 1, 5), tv_unit(2563, 1, 6)];
        let (batches, is_multi, skipped) =
            build_cloud_offline_batches("tv", "basefp", &with_sub, &units, &bl);
        assert!(is_multi);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].units, vec![(1, 5)]);
        assert_eq!(skipped, 6);
    }

    #[test]
    fn single_line_tv_ed2k_rejects_mismatched_episode_and_non_video() {
        let e01 = "ed2k://|file|紫色大丽花 (2026).-.S01E01.-.4K.WEB-DL.mkv|3636488996|3A4E95597EBC2ACE5DB50638E9C916B0|/";
        let units = vec![tv_unit(2563, 1, 6)];
        let (batches, is_multi, skipped) =
            build_cloud_offline_batches("tv", "fp1", e01, &units, &HashSet::new());
        assert!(!is_multi);
        assert!(batches.is_empty());
        assert_eq!(skipped, 1);

        let sub_only =
            "ed2k://|file|紫色大丽花.S01E06.chs.srt|12345|37A4D75B13F5C700682153E133742381|/";
        let (batches2, _, skipped2) =
            build_cloud_offline_batches("tv", "fp2", sub_only, &units, &HashSet::new());
        assert!(batches2.is_empty());
        assert_eq!(skipped2, 1);
    }

    #[test]
    fn multiline_movie_ed2k_picks_largest_non_blacklisted_video() {
        let blob = "\
ed2k://|file|Dune.2021.sample.mkv|50000000|11111111111111111111111111111111|/
ed2k://|file|Dune.2021.2160p.WEB-DL.mkv|18000000000|22222222222222222222222222222222|/
ed2k://|file|Dune.2021.chs.srt|90000|33333333333333333333333333333333|/";
        let units = vec![movie_unit(10)];
        let (batches, is_multi, skipped) =
            build_cloud_offline_batches("movie", "mfp", blob, &units, &HashSet::new());
        assert!(is_multi);
        assert_eq!(skipped, 2);
        assert_eq!(batches.len(), 1);
        assert!(batches[0].url.contains("2160p"));
        assert!(batches[0].fingerprint.starts_with("mfp#line:"));
    }

    #[test]
    fn m25_extract_ed2k_info_hash_is_utf8_safe_on_non_ascii() {
        assert_eq!(extract_ed2k_info_hash("中文离线链接测试"), None);
        assert_eq!(
            extract_ed2k_info_hash(
                "e中文://|file|movie.mkv|100|0123456789abcdef0123456789abcdef|/"
            ),
            None
        );
        assert_eq!(
            extract_ed2k_info_hash("ED2K://|file|电影.mkv|100|0123456789ABCDEF0123456789ABCDEF|/"),
            Some("0123456789abcdef0123456789abcdef".into())
        );
    }
}
