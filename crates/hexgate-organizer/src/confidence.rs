//! Match confidence scoring and sanity evaluation (aligned with Go `confidence.go`).

use serde::{Deserialize, Serialize};

use crate::parser::ParsedMedia;
use crate::tmdb::{normalized_tmdb_title, TmdbMatch};

pub const CONFIDENCE_LOCKED: &str = "locked";
pub const CONFIDENCE_HISTORY: &str = "history";
pub const CONFIDENCE_CORRECTION: &str = "correction";
pub const CONFIDENCE_TMDB_EXACT: &str = "tmdb_exact";
pub const CONFIDENCE_TITLE_YEAR: &str = "title_year";
pub const CONFIDENCE_DOUBAN_FALLBACK: &str = "douban_fallback";
pub const CONFIDENCE_LOW: &str = "low";

/// Feature films >= 90 minutes should not normally be smaller than 250 MiB.
pub const MIN_FEATURE_FILM_SIZE_BYTES: i64 = 250 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatchReviewAssessment {
    pub confidence: String,
    pub needs_review: bool,
    pub review_reason: String,
    pub ambiguous_count: i64,
}

/// Evaluate whether a TMDB match has obvious contradictions (Go `EvaluateMatchSanity`):
/// 1. Feature film runtime >= 90 min while file size < 250 MiB (likely sample / short / wrong film).
/// 2. Multiple same-title + same-year candidates matched only by `title_year`.
pub fn evaluate_match_sanity(
    tmdb: Option<&TmdbMatch>,
    media_type: &str,
    file_size: i64,
) -> Option<String> {
    let m = tmdb?;
    if media_type.eq_ignore_ascii_case("movie")
        && m.runtime >= 90
        && file_size > 0
        && file_size < MIN_FEATURE_FILM_SIZE_BYTES
    {
        let mb = (file_size as f64) / (1024.0 * 1024.0);
        return Some(format!(
            "电影片长 {} 分钟但文件仅 {:.1} MB，怀疑错配请核实",
            m.runtime, mb
        ));
    }
    if m.confidence == CONFIDENCE_TITLE_YEAR && m.ambiguous_count > 1 {
        return Some(format!(
            "命中 {} 个同名同年份候选，请复核是否匹配正确",
            m.ambiguous_count
        ));
    }
    None
}

/// Infer match confidence level when not already explicitly assigned (Go `inferMatchConfidence`).
pub fn infer_match_confidence(
    tmdb: Option<&TmdbMatch>,
    query: &str,
    year: Option<i32>,
) -> String {
    let Some(m) = tmdb else {
        return String::new();
    };
    if !m.confidence.trim().is_empty() {
        return m.confidence.clone();
    }
    let norm_q = normalized_tmdb_title(query);
    let norm_t = normalized_tmdb_title(&m.title);
    let norm_orig = normalized_tmdb_title(&m.original_title);
    let title_exact = !norm_q.is_empty() && (norm_t == norm_q || norm_orig == norm_q);
    if title_exact && year.is_some_and(|y| y > 0 && m.year == Some(y)) {
        return CONFIDENCE_TITLE_YEAR.to_owned();
    }
    if title_exact {
        return CONFIDENCE_TMDB_EXACT.to_owned();
    }
    if !norm_q.is_empty()
        && ((norm_t.contains(&norm_q) || norm_q.contains(&norm_t)) && !norm_t.is_empty()
            || (!norm_orig.is_empty() && (norm_orig.contains(&norm_q) || norm_q.contains(&norm_orig))))
    {
        return CONFIDENCE_TMDB_EXACT.to_owned();
    }
    CONFIDENCE_LOW.to_owned()
}

/// Comprehensive confidence & review gate assessment for persisting into `organizer_record_metas`.
pub fn assess_match_confidence(
    tmdb: Option<&TmdbMatch>,
    parsed: &ParsedMedia,
    media_type: &str,
    file_size: i64,
) -> MatchReviewAssessment {
    assess_match_confidence_with_tmdb_configured(tmdb, parsed, media_type, file_size, false)
}

/// Comprehensive confidence & review gate assessment with explicit awareness of whether a TMDB
/// client is configured. When `tmdb_configured` is `true` and `tmdb` is `None`, fail closed by
/// marking `needs_review: true` so unmatched files are quarantined instead of moved into the
/// production library.
pub fn assess_match_confidence_with_tmdb_configured(
    tmdb: Option<&TmdbMatch>,
    parsed: &ParsedMedia,
    media_type: &str,
    file_size: i64,
    tmdb_configured: bool,
) -> MatchReviewAssessment {
    let Some(m) = tmdb else {
        if tmdb_configured {
            return MatchReviewAssessment {
                confidence: CONFIDENCE_LOW.to_owned(),
                needs_review: true,
                review_reason: format!(
                    "TMDB 未能匹配「{}」，已暂挂待人工复核以防误归档",
                    parsed.title
                ),
                ambiguous_count: 0,
            };
        }
        return MatchReviewAssessment::default();
    };

    let confidence = infer_match_confidence(Some(m), &parsed.title, parsed.year);
    let ambiguous_count = m.ambiguous_count as i64;

    // Locked or manual-correction matches are authoritative and never blocked for review.
    if matches!(
        confidence.as_str(),
        CONFIDENCE_LOCKED | CONFIDENCE_CORRECTION | CONFIDENCE_HISTORY
    ) {
        return MatchReviewAssessment {
            confidence,
            needs_review: false,
            review_reason: String::new(),
            ambiguous_count,
        };
    }

    let mut match_with_conf = m.clone();
    match_with_conf.confidence = confidence.clone();

    if let Some(reason) = evaluate_match_sanity(Some(&match_with_conf), media_type, file_size) {
        return MatchReviewAssessment {
            confidence,
            needs_review: true,
            review_reason: reason,
            ambiguous_count,
        };
    }

    // Severe year drift (>= 3 years) when filename explicitly had a year
    if let (Some(py), Some(my)) = (parsed.year.filter(|&y| y > 0), m.year.filter(|&y| y > 0))
        && (py - my).abs() >= 3
        && confidence != CONFIDENCE_DOUBAN_FALLBACK
    {
        return MatchReviewAssessment {
            confidence: CONFIDENCE_LOW.to_owned(),
            needs_review: true,
            review_reason: format!(
                "解析年份 {py} 与 TMDB 年份 {my} 偏差过大，请人工复核"
            ),
            ambiguous_count,
        };
    }

    if confidence == CONFIDENCE_LOW {
        return MatchReviewAssessment {
            confidence,
            needs_review: true,
            review_reason: format!(
                "片名「{}」与匹配结果《{}》相似度较低，请复核",
                parsed.title, m.title
            ),
            ambiguous_count,
        };
    }

    MatchReviewAssessment {
        confidence,
        needs_review: false,
        review_reason: String::new(),
        ambiguous_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_media_filename;

    #[test]
    fn detects_short_feature_film_and_high_ambiguity_for_review() {
        let small_movie = TmdbMatch {
            tmdb_id: 100,
            title: "沙丘".into(),
            year: Some(2021),
            media_type: "movie".into(),
            runtime: 155,
            confidence: CONFIDENCE_TITLE_YEAR.into(),
            ..Default::default()
        };
        let parsed = parse_media_filename("沙丘.2021.1080p.mkv");
        let assess = assess_match_confidence(Some(&small_movie), &parsed, "movie", 80 * 1024 * 1024);
        assert!(assess.needs_review);
        assert!(assess.review_reason.contains("155"));

        let ambiguous = TmdbMatch {
            tmdb_id: 200,
            title: "The Gift".into(),
            year: Some(2015),
            media_type: "movie".into(),
            runtime: 108,
            confidence: CONFIDENCE_TITLE_YEAR.into(),
            ambiguous_count: 3,
            ..Default::default()
        };
        let p2 = parse_media_filename("The.Gift.2015.1080p.mkv");
        let assess2 = assess_match_confidence(Some(&ambiguous), &p2, "movie", 4_000_000_000);
        assert!(assess2.needs_review);
        assert_eq!(assess2.ambiguous_count, 3);
        assert!(assess2.review_reason.contains("3 个同名同年份候选"));

        // Locked match never flagged for review
        let mut locked = ambiguous.clone();
        locked.confidence = CONFIDENCE_LOCKED.into();
        let assess3 = assess_match_confidence(Some(&locked), &p2, "movie", 4_000_000_000);
        assert!(!assess3.needs_review);
    }

    #[test]
    fn unmatched_quarantines_only_when_tmdb_configured() {
        let parsed = parse_media_filename("Unknown.Mystery.2025.1080p.mkv");
        let offline = assess_match_confidence_with_tmdb_configured(
            None,
            &parsed,
            "movie",
            2_000_000_000,
            false,
        );
        assert!(!offline.needs_review);
        assert!(offline.confidence.is_empty());

        let online = assess_match_confidence_with_tmdb_configured(
            None,
            &parsed,
            "movie",
            2_000_000_000,
            true,
        );
        assert!(online.needs_review);
        assert_eq!(online.confidence, CONFIDENCE_LOW);
        assert!(online.review_reason.contains("TMDB 未能匹配"));
    }
}
