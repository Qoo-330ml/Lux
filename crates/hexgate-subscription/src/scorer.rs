use hexgate_db::ResourceCandidateRow;
use hexgate_organizer::parse_media_filename;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityPreference {
    pub preferred_resolutions: Vec<String>,
    pub prefer_chinese_sub: bool,
    pub prefer_hevc: bool,
    pub prefer_hdr: bool,
    pub min_size_mb: u64,
    pub max_size_mb: u64,
    pub avoid_hit_and_run: bool,
}

impl Default for QualityPreference {
    fn default() -> Self {
        Self {
            preferred_resolutions: vec!["2160p".into(), "1080p".into(), "720p".into()],
            prefer_chinese_sub: true,
            prefer_hevc: true,
            prefer_hdr: true,
            min_size_mb: 50,
            max_size_mb: 80_000,
            avoid_hit_and_run: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CandidateInput {
    pub fingerprint: String,
    #[serde(default)]
    pub source_instance_id: String,
    pub source_kind: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub external_id: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub douban_id: String,
    pub download_url: String,
    pub receive_code: String,
    #[serde(default)]
    pub ed2k: String,
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub files_hint: Vec<String>,
    #[serde(default)]
    pub published_at: String,
    pub size_bytes: i64,
    pub seeders: Option<i32>,
    pub hit_and_run: Option<bool>,
    pub download_factor: Option<f64>,
    #[serde(default)]
    pub requires_unlock: bool,
    #[serde(default)]
    pub unlock_cost: i32,
    #[serde(default)]
    pub unlocked: bool,
}

impl From<&ResourceCandidateRow> for CandidateInput {
    fn from(r: &ResourceCandidateRow) -> Self {
        Self {
            fingerprint: r.fingerprint.clone(),
            source_instance_id: r.source_instance_id.clone(),
            source_kind: r.source_kind.clone(),
            provider: r.provider.clone(),
            category: r.category.clone(),
            external_id: r.external_id.clone(),
            title: r.title.clone(),
            subtitle: r.subtitle.clone(),
            tmdb_id: r.tmdb_id,
            imdb_id: r.imdb_id.clone(),
            douban_id: r.douban_id.clone(),
            download_url: r.download_url.clone(),
            receive_code: r.receive_code.clone(),
            ed2k: r.ed2k.clone(),
            info_hash: r.info_hash.clone(),
            files_hint: Vec::new(),
            published_at: r.published_at.clone().unwrap_or_default(),
            size_bytes: r.size_bytes,
            seeders: r.seeders.map(|s| s as i32),
            hit_and_run: r.hit_and_run,
            download_factor: r.download_factor,
            requires_unlock: r.requires_unlock,
            unlock_cost: r.unlock_cost.clamp(0, i32::MAX as i64) as i32,
            unlocked: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredCandidate {
    pub input: CandidateInput,
    pub score: i32,
    pub resolution: String,
    pub video_codec: String,
    pub has_chinese_sub: bool,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub reasons: Vec<String>,
}

pub fn score_candidate(input: &CandidateInput, pref: &QualityPreference) -> ScoredCandidate {
    let parsed = parse_media_filename(&input.title);
    let mut score = 0_i32;
    let mut reasons = Vec::new();

    // Resolution ladder
    if let Some(pos) = pref
        .preferred_resolutions
        .iter()
        .position(|r| r.eq_ignore_ascii_case(&parsed.resolution))
    {
        let pts = (30 - (pos as i32 * 8)).max(5);
        score += pts;
        reasons.push(format!("res:{} (+{pts})", parsed.resolution));
    }

    // Source quality
    match parsed.source.to_ascii_uppercase().as_str() {
        "REMUX" => {
            score += 20;
            reasons.push("source:REMUX (+20)".into());
        }
        "BLURAY" | "BLU-RAY" => {
            score += 16;
            reasons.push("source:BluRay (+16)".into());
        }
        "WEB-DL" | "WEBDL" | "NF" | "ATVP" | "AMZN" | "DSNP" => {
            score += 14;
            reasons.push(format!("source:{} (+14)", parsed.source));
        }
        "HDTV" | "WEBRIP" => {
            score += 8;
        }
        _ => {}
    }

    if pref.prefer_chinese_sub && parsed.has_chinese_sub {
        score += 18;
        reasons.push("chinese_sub (+18)".into());
    }
    if pref.prefer_hevc && parsed.video_codec.eq_ignore_ascii_case("HEVC") {
        score += 6;
    }
    if pref.prefer_hdr && !parsed.hdr.is_empty() && !parsed.hdr.eq_ignore_ascii_case("SDR") {
        score += 8;
        reasons.push(format!("hdr:{} (+8)", parsed.hdr));
    }

    // Delivery preference: instant 115 share / HexPool rapid transfer gets huge latency bonus
    match input.source_kind.as_str() {
        "hexpool" | "115_share" | "pansou" | "dian115" | "tg" => {
            score += 15;
            reasons.push("instant_cloud (+15)".into());
        }
        _ => {}
    }

    // Size sanity
    let mb = (input.size_bytes.max(0) as u64) / (1024 * 1024);
    if mb > 0 && (mb < pref.min_size_mb || mb > pref.max_size_mb) {
        score -= 25;
        reasons.push(format!("size_out_of_range:{mb}MB (-25)"));
    }

    // PT seeders & H&R
    if let Some(seeders) = input.seeders {
        if seeders == 0 {
            score -= 30;
        } else if seeders >= 20 {
            score += 8;
        }
    }
    if pref.avoid_hit_and_run && input.hit_and_run == Some(true) {
        score -= 40;
        reasons.push("H&R (-40)".into());
    }
    if let Some(factor) = input.download_factor
        && factor == 0.0 {
            score += 10;
            reasons.push("FREE (+10)".into());
        }

    ScoredCandidate {
        input: input.clone(),
        score,
        resolution: parsed.resolution,
        video_codec: parsed.video_codec,
        has_chinese_sub: parsed.has_chinese_sub,
        season: parsed.season,
        episode: parsed.episode,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_4k_chinesesub_cloud_above_hr_720p() {
        let pref = QualityPreference::default();
        let a = score_candidate(
            &CandidateInput {
                fingerprint: "a".into(),
                source_kind: "tg".into(),
                title: "Dune.Part.Two.2024.2160p.WEB-DL.DV.HEVC.中字.mkv".into(),
                download_url: "https://115cdn.com/s/abc".into(),
                receive_code: "1234".into(),
                size_bytes: 12_000_000_000,
                seeders: None,
                hit_and_run: None,
                download_factor: None,
                ..Default::default()
            },
            &pref,
        );
        let b = score_candidate(
            &CandidateInput {
                fingerprint: "b".into(),
                source_kind: "pt".into(),
                title: "Dune.Part.Two.2024.720p.HDTV.x264.mkv".into(),
                download_url: "magnet:?xt=urn:btih:abc".into(),
                receive_code: String::new(),
                size_bytes: 2_000_000_000,
                seeders: Some(2),
                hit_and_run: Some(true),
                download_factor: Some(1.0),
                ..Default::default()
            },
            &pref,
        );
        assert!(a.score > b.score + 50, "a={} b={}", a.score, b.score);
    }

    #[test]
    fn candidate_input_preserves_source_instance_and_external_id_and_serde_defaults() {
        let row = ResourceCandidateRow {
            fingerprint: "pt-fp-1".into(),
            source_instance_id: "pt-mteam-1".into(),
            source_kind: "pt".into(),
            external_id: "mteam:889900".into(),
            title: "Dune.2024.2160p.WEB-DL.mkv".into(),
            download_url: "mteam-id://889900".into(),
            size_bytes: 12_000_000_000,
            seeders: Some(42),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };
        let input = CandidateInput::from(&row);
        assert_eq!(input.source_instance_id, "pt-mteam-1");
        assert_eq!(input.external_id, "mteam:889900");
        assert_eq!(input.seeders, Some(42));

        // Legacy JSON missing the two new fields deserializes cleanly via #[serde(default)]
        let legacy: CandidateInput = serde_json::from_str(
            r#"{
                "fingerprint":"fp-old",
                "source_kind":"tg",
                "title":"Test.2024.mkv",
                "download_url":"https://115cdn.com/s/xyz",
                "receive_code":"",
                "size_bytes":100,
                "seeders":null,
                "hit_and_run":null,
                "download_factor":null
            }"#,
        )
        .unwrap();
        assert!(legacy.source_instance_id.is_empty());
        assert!(legacy.external_id.is_empty());
    }

    #[test]
    fn candidate_input_preserves_rich_metadata_for_watchable_and_twin_disambiguation() {
        use crate::identity::{
            match_prepared_identity, parse_candidate, prepare_media_identity,
            CandidateIdentityInput, IdentityTwin, MediaIdentity,
        };
        use crate::smart::watchable;

        let row = ResourceCandidateRow {
            fingerprint: "pt-rich-1".into(),
            source_instance_id: "pt-chd".into(),
            source_kind: "torrent".into(),
            provider: "chdbits".into(),
            category: "movie".into(),
            external_id: "chd:555".into(),
            title: "The.Gift.2015.1080p.BluRay.x264-GROUP".into(),
            subtitle: "礼物 / 非礼勿弑 [中字]".into(),
            tmdb_id: 328425,
            imdb_id: "tt4178092".into(),
            douban_id: "26366465".into(),
            download_url: "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            receive_code: String::new(),
            ed2k: "ed2k://|file|The.Gift.2015.mkv|1024|abcdef|/".into(),
            info_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            size_bytes: 8_000_000_000,
            seeders: Some(20),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            published_at: Some("2025-02-01T12:00:00Z".into()),
            ..Default::default()
        };

        let mut cand = CandidateInput::from(&row);
        cand.files_hint = vec!["The.Gift.2015.1080p.BluRay.chs.mkv".into()];
        assert_eq!(cand.subtitle, "礼物 / 非礼勿弑 [中字]");
        assert_eq!(cand.provider, "chdbits");
        assert_eq!(cand.category, "movie");
        assert_eq!(cand.tmdb_id, 328425);
        assert_eq!(cand.imdb_id, "tt4178092");
        assert_eq!(cand.douban_id, "26366465");
        assert_eq!(cand.ed2k, row.ed2k);
        assert_eq!(cand.info_hash, row.info_hash);
        assert_eq!(cand.published_at, "2025-02-01T12:00:00Z");

        let id_in = CandidateIdentityInput::from(&cand);
        assert_eq!(id_in.subtitle, "礼物 / 非礼勿弑 [中字]");
        assert_eq!(id_in.provider, "chdbits");
        assert_eq!(id_in.category, "movie");
        assert_eq!(id_in.tmdb_id, 328425);
        assert_eq!(id_in.imdb_id, "tt4178092");
        assert_eq!(id_in.douban_id, "26366465");
        assert_eq!(id_in.ed2k, row.ed2k);
        assert_eq!(id_in.files_hint, cand.files_hint);
        assert!(id_in.published_at.is_some());

        let parsed = parse_candidate(&id_in);
        let media = MediaIdentity {
            kind: "movie".into(),
            tmdb_id: 328425,
            imdb_id: "tt4178092".into(),
            douban_id: "26366465".into(),
            title: "非礼勿弑".into(),
            original_title: "The Gift".into(),
            year: 2015,
            original_language: "en".into(),
            identity_twins: vec![IdentityTwin {
                tmdb_id: 999999,
                title: "The Gift".into(),
                original_title: "The Gift".into(),
                year: 2015,
            }],
            ..Default::default()
        };
        assert!(
            watchable(&media, &parsed, &["zh".into()]),
            "Chinese subtitle in `subtitle` must flow through CandidateInput into watchable()"
        );

        let prepared = prepare_media_identity(media);
        let match_res = match_prepared_identity(&prepared, &id_in, &parsed);
        assert!(
            match_res.matched && !match_res.id_conflict,
            "same-year twin movie must disambiguate cleanly via preserved tmdb_id/imdb_id"
        );
    }
}
