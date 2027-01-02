//! Emby/Kodi-compatible NFO XML generator & concurrent TMDB/Fanart.tv artwork scraper
//! (aligned with Go `metadata.go`).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use futures_util::stream::{self, StreamExt};
use hexgate_core::{HexError, LocalMetadataConfig, Result};
use serde::{Deserialize, Serialize};

use crate::parser::{ParsedMedia, contains_cjk};
use crate::tmdb::{
    FanartPayload, TmdbCastMember, TmdbClient, TmdbEpisodeMetadata, TmdbMatch, TmdbMetadataDetails,
    parse_year_str,
};

const DEFAULT_TMDB_IMAGE_BASE_URL: &str = "https://image.tmdb.org/t/p/original";
const WRITTEN_NFO_TTL: Duration = Duration::from_secs(5 * 60);

/// Default Emby/Kodi logo filename written by [`MetadataScraper`].
pub const DEFAULT_LOGO_FILENAME: &str = "clearlogo.png";
/// Go Hexgate (`internal/organizer/metadata.go`) compatible logo filename.
pub const GO_COMPAT_LOGO_FILENAME: &str = "logo.png";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataScrapeReport {
    pub nfo_files_written: Vec<PathBuf>,
    pub images_downloaded: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct NfoActor {
    pub name: String,
    pub role: String,
    pub order: i32,
    pub thumb: String,
}

#[derive(Debug, Clone)]
pub struct NfoUniqueId {
    pub kind: String,
    pub default: bool,
    pub value: String,
}

pub struct MetadataScraper {
    tmdb: Arc<TmdbClient>,
    image_base_url: String,
    logo_filename: String,
    written_nfo_cache: DashMap<PathBuf, Instant>,
}

impl MetadataScraper {
    pub fn new(tmdb: Arc<TmdbClient>) -> Self {
        Self {
            tmdb,
            image_base_url: DEFAULT_TMDB_IMAGE_BASE_URL.to_owned(),
            logo_filename: DEFAULT_LOGO_FILENAME.to_owned(),
            written_nfo_cache: DashMap::new(),
        }
    }

    pub fn with_image_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.image_base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Override the downloaded logo filename (e.g. `"logo.png"` for Go Hexgate compatibility
    /// or `"clearlogo.png"` for Emby/Kodi default).
    pub fn with_logo_filename(mut self, filename: impl Into<String>) -> Self {
        let name = filename.into();
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            self.logo_filename = trimmed.to_owned();
        }
        self
    }

    /// Use Go `internal/organizer/metadata.go`'s `logo.png` filename when downloading logos.
    pub fn with_go_compat_logo_filename(self) -> Self {
        self.with_logo_filename(GO_COMPAT_LOGO_FILENAME)
    }

    pub fn logo_filename(&self) -> &str {
        &self.logo_filename
    }

    /// Returns true if either the configured logo filename, `clearlogo.png`, or Go's `logo.png`
    /// already exists on disk in `root_dir` (preventing redundant re-downloads after migration).
    fn has_existing_logo(&self, root_dir: &Path) -> bool {
        root_dir.join(&self.logo_filename).exists()
            || root_dir.join(DEFAULT_LOGO_FILENAME).exists()
            || root_dir.join(GO_COMPAT_LOGO_FILENAME).exists()
    }

    /// Scrape NFO metadata (`movie.nfo`, `tvshow.nfo`, `season.nfo`, `<ep>.nfo`) and download
    /// TMDB + Fanart.tv artwork (`poster.jpg`, `fanart.jpg`, `clearlogo.png`, `banner.jpg`,
    /// `thumb.jpg`, `disc.png`, `seasonXX-poster.jpg`, `<ep>-thumb.jpg`) concurrently.
    pub async fn scrape_for_video(
        &self,
        cfg: &LocalMetadataConfig,
        tmdb_match: &TmdbMatch,
        video_path: &Path,
        parsed: &ParsedMedia,
    ) -> Result<MetadataScrapeReport> {
        let mut report = MetadataScrapeReport::default();
        if !cfg.enabled || tmdb_match.tmdb_id <= 0 {
            return Ok(report);
        }

        let details = self
            .tmdb
            .fetch_metadata_details(&tmdb_match.media_type, tmdb_match.tmdb_id)
            .await?;

        let is_tv = tmdb_match.media_type.eq_ignore_ascii_case("tv");
        let season_dir = video_path.parent().unwrap_or_else(|| Path::new("."));
        let root_dir = if is_tv {
            season_dir.parent().unwrap_or(season_dir)
        } else {
            season_dir
        };

        let mut episode_meta: Option<TmdbEpisodeMetadata> = None;

        if cfg.nfo {
            if is_tv {
                let show_title = first_non_empty(&[&details.title, &tmdb_match.title]);
                let show_nfo_path = root_dir.join("tvshow.nfo");
                if !self.is_nfo_recently_written(&show_nfo_path) {
                    let actors = self.localize_actors(&details.cast).await;
                    let xml = render_show_or_movie_nfo(
                        "tvshow",
                        &details,
                        &show_title,
                        tmdb_match.tmdb_id,
                        &actors,
                    );
                    write_text_atomic(&show_nfo_path, &xml)?;
                    self.mark_nfo_written(show_nfo_path.clone());
                    report.nfo_files_written.push(show_nfo_path);
                }

                let season_num = parsed.season.unwrap_or(1).max(0);
                let season_nfo_path = season_dir.join("season.nfo");
                if !self.is_nfo_recently_written(&season_nfo_path) {
                    let season_info = details
                        .seasons
                        .iter()
                        .find(|s| s.season_number == season_num);
                    let xml = render_season_nfo(season_num, season_info);
                    write_text_atomic(&season_nfo_path, &xml)?;
                    self.mark_nfo_written(season_nfo_path.clone());
                    report.nfo_files_written.push(season_nfo_path);
                }

                let ep_num = parsed.episode.unwrap_or(1).max(0);
                match self
                    .tmdb
                    .fetch_episode_metadata(tmdb_match.tmdb_id, season_num, ep_num)
                    .await
                {
                    Ok(ep_details) => {
                        let mut ep_cast = ep_details.cast.clone();
                        ep_cast.extend(ep_details.guest_stars.clone());
                        let ep_actors = self.localize_actors(&ep_cast).await;
                        let ep_nfo_path = video_path.with_extension("nfo");
                        let xml = render_episode_nfo(
                            &ep_details,
                            &show_title,
                            season_num,
                            ep_num,
                            &ep_actors,
                        );
                        write_text_atomic(&ep_nfo_path, &xml)?;
                        report.nfo_files_written.push(ep_nfo_path);
                        episode_meta = Some(ep_details);
                    }
                    Err(e) => {
                        report.warnings.push(format!(
                            "fetch episode metadata S{season_num:02}E{ep_num:02}: {e}"
                        ));
                    }
                }
            } else {
                let movie_title = first_non_empty(&[&details.title, &tmdb_match.title]);
                let actors = self.localize_actors(&details.cast).await;
                let xml = render_show_or_movie_nfo(
                    "movie",
                    &details,
                    &movie_title,
                    tmdb_match.tmdb_id,
                    &actors,
                );
                // Emby/Kodi compatible `movie.nfo` and `<video>.nfo`
                let movie_nfo = root_dir.join("movie.nfo");
                write_text_atomic(&movie_nfo, &xml)?;
                report.nfo_files_written.push(movie_nfo);
                let sidecar_nfo = video_path.with_extension("nfo");
                if sidecar_nfo != root_dir.join("movie.nfo") {
                    write_text_atomic(&sidecar_nfo, &xml)?;
                    report.nfo_files_written.push(sidecar_nfo);
                }
            }
        }

        // Collect pending artwork downloads (skip files already on disk)
        let mut downloads: Vec<(String, PathBuf)> = Vec::new();
        let mut queue_tmdb_img = |enabled: bool, rel_path: &str, target: PathBuf| {
            if enabled && !rel_path.trim().is_empty() && !target.exists() {
                downloads.push((
                    format!("{}{}", self.image_base_url, rel_path.trim()),
                    target,
                ));
            }
        };

        queue_tmdb_img(
            cfg.poster,
            &details.poster_path,
            root_dir.join("poster.jpg"),
        );
        queue_tmdb_img(
            cfg.backdrop,
            &details.backdrop_path,
            root_dir.join("fanart.jpg"),
        );
        if cfg.logo && !details.logo_path.is_empty() && !self.has_existing_logo(root_dir) {
            queue_tmdb_img(true, &details.logo_path, root_dir.join(&self.logo_filename));
        }

        if is_tv {
            let season_num = parsed.season.unwrap_or(1).max(0);
            if cfg.poster
                && let Some(s_info) = details
                    .seasons
                    .iter()
                    .find(|s| s.season_number == season_num)
                && !s_info.poster_path.is_empty()
            {
                let season_poster_name = if season_num == 0 {
                    "season-specials-poster.jpg".to_owned()
                } else {
                    format!("season{season_num:02}-poster.jpg")
                };
                queue_tmdb_img(true, &s_info.poster_path, root_dir.join(season_poster_name));
            }
            if cfg.thumb {
                let still_path = if let Some(ref em) = episode_meta {
                    em.still_path.clone()
                } else {
                    self.tmdb
                        .fetch_episode_metadata(
                            tmdb_match.tmdb_id,
                            season_num,
                            parsed.episode.unwrap_or(1).max(0),
                        )
                        .await
                        .map(|e| e.still_path)
                        .unwrap_or_default()
                };
                if !still_path.is_empty() {
                    let ep_stem = video_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("episode");
                    queue_tmdb_img(
                        true,
                        &still_path,
                        season_dir.join(format!("{ep_stem}-thumb.jpg")),
                    );
                }
            }
        }

        // Fanart.tv artwork (banner.jpg, thumb.jpg, disc.png, clearlogo fallback)
        if cfg.banner || cfg.thumb || cfg.disc || (cfg.logo && details.logo_path.is_empty()) {
            let fanart_choices: Vec<(bool, &[&str], PathBuf)> = vec![
                (
                    cfg.banner,
                    &["moviebanner", "tvbanner"],
                    root_dir.join("banner.jpg"),
                ),
                (
                    cfg.thumb,
                    &["moviethumb", "tvthumb"],
                    root_dir.join("thumb.jpg"),
                ),
                (cfg.disc, &["moviedisc"], root_dir.join("disc.png")),
                (
                    cfg.logo && details.logo_path.is_empty() && !self.has_existing_logo(root_dir),
                    &["hdmovielogo", "movielogo", "hdtvlogo", "clearlogo"],
                    root_dir.join(&self.logo_filename),
                ),
            ];
            let needed: Vec<_> = fanart_choices
                .into_iter()
                .filter(|(enabled, _, path)| *enabled && !path.exists())
                .collect();

            if !needed.is_empty() && !cfg.fanart_api_key.trim().is_empty() {
                let (kind, fanart_id) = if is_tv {
                    ("tv", details.tvdb_id)
                } else {
                    ("movies", tmdb_match.tmdb_id)
                };
                if fanart_id > 0 {
                    match self
                        .tmdb
                        .fetch_fanart_payload(kind, fanart_id, &cfg.fanart_api_key)
                        .await
                    {
                        Ok(Some(payload)) => {
                            for (_, keys, target) in needed {
                                if let Some(url) = first_fanart_url(&payload, keys) {
                                    downloads.push((url, target));
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => report.warnings.push(format!("fanart.tv fetch: {e}")),
                    }
                }
            }
        }

        // Download all queued images concurrently (bounded concurrency = 4)
        if !downloads.is_empty() {
            let http = self.tmdb.http_client().clone();
            let results: Vec<(PathBuf, Result<()>)> = stream::iter(downloads)
                .map(|(url, target)| {
                    let client = http.clone();
                    async move {
                        let res = download_image_atomic(&client, &url, &target).await;
                        (target, res)
                    }
                })
                .buffer_unordered(4)
                .collect()
                .await;

            for (path, res) in results {
                match res {
                    Ok(()) => report.images_downloaded.push(path),
                    Err(e) => report
                        .warnings
                        .push(format!("download {}: {e}", path.display())),
                }
            }
        }

        Ok(report)
    }

    fn is_nfo_recently_written(&self, path: &Path) -> bool {
        self.written_nfo_cache
            .get(path)
            .is_some_and(|exp| Instant::now() < *exp && path.exists())
    }

    fn mark_nfo_written(&self, path: PathBuf) {
        if self.written_nfo_cache.len() >= 2048 {
            let now = Instant::now();
            self.written_nfo_cache.retain(|_, exp| now < *exp);
        }
        self.written_nfo_cache
            .insert(path, Instant::now() + WRITTEN_NFO_TTL);
    }

    async fn localize_actors(&self, cast: &[TmdbCastMember]) -> Vec<NfoActor> {
        let slice = &cast[..cast.len().min(20)];
        if slice.is_empty() {
            return Vec::new();
        }
        let mut missing_ids = Vec::new();
        let mut seen = HashSet::new();
        for c in slice {
            if !contains_cjk(&c.name) && c.id > 0 && seen.insert(c.id) {
                missing_ids.push(c.id);
            }
        }
        let localized_pairs: Vec<(i64, String)> = stream::iter(missing_ids)
            .map(|pid| async move {
                let name = self.tmdb.localized_person_name(pid).await;
                (pid, name)
            })
            .buffer_unordered(6)
            .collect()
            .await;
        let loc_map: std::collections::HashMap<i64, String> = localized_pairs
            .into_iter()
            .filter(|(_, n)| !n.is_empty())
            .collect();

        slice
            .iter()
            .map(|c| {
                let name = if !contains_cjk(&c.name)
                    && let Some(loc) = loc_map.get(&c.id)
                {
                    loc.clone()
                } else {
                    c.name.clone()
                };
                let thumb = if c.profile_path.is_empty() {
                    String::new()
                } else {
                    format!("{}{}", self.image_base_url, c.profile_path)
                };
                NfoActor {
                    name,
                    role: c.character.clone(),
                    order: c.order,
                    thumb,
                }
            })
            .collect()
    }
}

// =============================================================================
// XML Renderers (Emby / Kodi Standard)
// =============================================================================

pub fn render_show_or_movie_nfo(
    root_tag: &str,
    details: &TmdbMetadataDetails,
    title: &str,
    tmdb_id: i64,
    actors: &[NfoActor],
) -> String {
    let mut xml = String::with_capacity(2048);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    xml.push_str(&format!("<{root_tag}>\n"));
    push_xml_tag(&mut xml, "title", title);
    push_xml_opt(&mut xml, "originaltitle", &details.original_title);
    push_xml_opt(&mut xml, "plot", &details.overview);
    push_xml_opt(&mut xml, "tagline", &details.tagline);
    if let Some(y) = parse_year_str(&details.release_date) {
        push_xml_tag(&mut xml, "year", &y.to_string());
    }
    push_xml_opt(&mut xml, "premiered", &details.release_date);
    if details.runtime > 0 {
        push_xml_tag(&mut xml, "runtime", &details.runtime.to_string());
    }
    if details.vote_average > 0.0 {
        push_xml_tag(&mut xml, "rating", &format!("{:.1}", details.vote_average));
    }
    for g in &details.genres {
        push_xml_opt(&mut xml, "genre", g);
    }
    for c in &details.countries {
        push_xml_opt(&mut xml, "country", c);
    }
    for crew in &details.crew {
        if crew.job == "Director" {
            push_xml_opt(&mut xml, "director", &crew.name);
        }
    }
    for actor in actors {
        push_actor_xml(&mut xml, actor);
    }
    xml.push_str(&format!(
        "  <uniqueid type=\"tmdb\" default=\"true\">{tmdb_id}</uniqueid>\n"
    ));
    if !details.imdb_id.trim().is_empty() {
        xml.push_str(&format!(
            "  <uniqueid type=\"imdb\">{}</uniqueid>\n",
            escape_xml(details.imdb_id.trim())
        ));
    }
    if details.tvdb_id > 0 {
        xml.push_str(&format!(
            "  <uniqueid type=\"tvdb\">{}</uniqueid>\n",
            details.tvdb_id
        ));
    }
    xml.push_str(&format!("</{root_tag}>\n"));
    xml
}

pub fn render_season_nfo(
    season_number: i32,
    info: Option<&crate::tmdb::TmdbSeasonArtworkInfo>,
) -> String {
    let mut xml = String::with_capacity(512);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    xml.push_str("<season>\n");
    let title = info
        .map(|s| s.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Season {season_number}"));
    push_xml_tag(&mut xml, "title", &title);
    push_xml_tag(&mut xml, "seasonnumber", &season_number.to_string());
    if let Some(s) = info {
        push_xml_opt(&mut xml, "plot", &s.overview);
        push_xml_opt(&mut xml, "premiered", &s.air_date);
        if let Some(y) = parse_year_str(&s.air_date) {
            push_xml_tag(&mut xml, "year", &y.to_string());
        }
    }
    xml.push_str("</season>\n");
    xml
}

pub fn render_episode_nfo(
    ep: &TmdbEpisodeMetadata,
    show_title: &str,
    season: i32,
    episode: i32,
    actors: &[NfoActor],
) -> String {
    let mut xml = String::with_capacity(1024);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    xml.push_str("<episodedetails>\n");
    push_xml_tag(&mut xml, "title", &ep.name);
    push_xml_tag(&mut xml, "showtitle", show_title);
    push_xml_tag(&mut xml, "season", &season.to_string());
    push_xml_tag(&mut xml, "episode", &episode.to_string());
    push_xml_opt(&mut xml, "plot", &ep.overview);
    push_xml_opt(&mut xml, "aired", &ep.air_date);
    if ep.vote_average > 0.0 {
        push_xml_tag(&mut xml, "rating", &format!("{:.1}", ep.vote_average));
    }
    for crew in &ep.crew {
        if crew.job == "Director" {
            push_xml_opt(&mut xml, "director", &crew.name);
        }
    }
    for actor in actors {
        push_actor_xml(&mut xml, actor);
    }
    if ep.id > 0 {
        xml.push_str(&format!(
            "  <uniqueid type=\"tmdb\" default=\"true\">{}</uniqueid>\n",
            ep.id
        ));
    }
    xml.push_str("</episodedetails>\n");
    xml
}

fn push_actor_xml(xml: &mut String, actor: &NfoActor) {
    if actor.name.trim().is_empty() {
        return;
    }
    xml.push_str("  <actor>\n");
    xml.push_str(&format!("    <name>{}</name>\n", escape_xml(&actor.name)));
    if !actor.role.trim().is_empty() {
        xml.push_str(&format!("    <role>{}</role>\n", escape_xml(&actor.role)));
    }
    xml.push_str(&format!("    <order>{}</order>\n", actor.order));
    if !actor.thumb.trim().is_empty() {
        xml.push_str(&format!(
            "    <thumb>{}</thumb>\n",
            escape_xml(&actor.thumb)
        ));
    }
    xml.push_str("  </actor>\n");
}

fn push_xml_tag(xml: &mut String, tag: &str, val: &str) {
    xml.push_str(&format!("  <{tag}>{}</{tag}>\n", escape_xml(val)));
}

fn push_xml_opt(xml: &mut String, tag: &str, val: &str) {
    let trimmed = val.trim();
    if !trimmed.is_empty() {
        push_xml_tag(xml, tag, trimmed);
    }
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn first_non_empty(vals: &[&str]) -> String {
    vals.iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn first_fanart_url(payload: &FanartPayload, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(arr) = payload.get(*key).and_then(|v| v.as_array()) else {
            continue;
        };
        for lang in ["zh", "00", "en", ""] {
            for item in arr {
                let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let item_lang = item.get("lang").and_then(|v| v.as_str()).unwrap_or("");
                if !url.is_empty() && item_lang == lang {
                    return Some(url.to_owned());
                }
            }
        }
    }
    None
}

fn unique_temp_path(parent: &Path, prefix: &str, target: &Path, fallback_name: &str) -> PathBuf {
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback_name);
    parent.join(format!(
        ".hexgate-{prefix}-{}-{seq}-{file_name}.tmp",
        std::process::id()
    ))
}

fn write_bytes_atomic(
    target: &Path,
    prefix: &str,
    fallback_name: &str,
    bytes: &[u8],
) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(HexError::Io)?;

    let (mut file, tmp_path) = {
        let mut attempts = 0usize;
        loop {
            let candidate = unique_temp_path(parent, prefix, target, fallback_name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => break (f, candidate),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempts < 16 => {
                    attempts += 1;
                }
                Err(e) => return Err(HexError::Io(e)),
            }
        }
    };

    if let Err(e) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(HexError::Io(e));
    }
    drop(file);

    std::fs::rename(&tmp_path, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        HexError::Io(e)
    })
}

fn write_text_atomic(target: &Path, content: &str) -> Result<()> {
    write_bytes_atomic(target, "nfo", "meta", content.as_bytes())
}

async fn download_image_atomic(client: &reqwest::Client, url: &str, target: &Path) -> Result<()> {
    if target.exists() {
        return Ok(());
    }
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| HexError::Network(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(HexError::upstream(format!(
            "download image HTTP {}: {url}",
            resp.status().as_u16()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| HexError::Network(e.to_string()))?;
    write_bytes_atomic(target, "img", "art", &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_media_filename;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn scrapes_tv_nfo_and_downloads_tmdb_and_fanart_images() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");

                    let (ctype, bytes): (&str, Vec<u8>) = if path.starts_with("/img/") {
                        ("image/jpeg", b"FAKEJPGDATA".to_vec())
                    } else if path.starts_with("/fanart/tv/") {
                        (
                            "application/json",
                            serde_json::json!({
                                "tvbanner": [{"url": format!("http://{addr}/img/banner.jpg"), "lang": "zh"}]
                            })
                            .to_string()
                            .into_bytes(),
                        )
                    } else if path.contains("/season/1/episode/2") {
                        (
                            "application/json",
                            serde_json::json!({
                                "id": 555,
                                "name": "Half Loop",
                                "overview": "Episode overview & <test>",
                                "air_date": "2022-02-18",
                                "vote_average": 8.4,
                                "still_path": "/still2.jpg",
                                "credits": {"cast": [], "guest_stars": [], "crew": []}
                            })
                            .to_string()
                            .into_bytes(),
                        )
                    } else {
                        (
                            "application/json",
                            serde_json::json!({
                                "id": 95396,
                                "name": "人生切割术",
                                "original_name": "Severance",
                                "overview": "Work & life split",
                                "first_air_date": "2022-02-18",
                                "vote_average": 8.7,
                                "poster_path": "/poster.jpg",
                                "backdrop_path": "/backdrop.jpg",
                                "images": {"logos": [{"file_path": "/logo.png"}]},
                                "external_ids": {"imdb_id": "tt11280740", "tvdb_id": 371980},
                                "genres": [{"name": "剧情"}],
                                "production_countries": [{"name": "United States"}],
                                "credits": {"cast": [{"id": 1, "name": "亚当·斯科特", "character": "Mark", "order": 0}], "crew": []},
                                "seasons": [{"season_number": 1, "name": "第 1 季", "air_date": "2022-02-18", "poster_path": "/s1.jpg"}]
                            })
                            .to_string()
                            .into_bytes(),
                        )
                    };

                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(&bytes).await;
                });
            }
        });

        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-meta-test-{}", std::process::id()));
        let season_dir = tmp_root.join("人生切割术 (2022)").join("Season 1");
        std::fs::create_dir_all(&season_dir).unwrap();
        let video_path = season_dir.join("人生切割术 - S01E02.mkv");
        std::fs::write(&video_path, b"video").unwrap();

        let tmdb = Arc::new(
            TmdbClient::new("k", "zh-CN")
                .with_base_urls(vec![format!("http://{addr}/3")])
                .with_fanart_base_url(format!("http://{addr}/fanart")),
        );
        let scraper = MetadataScraper::new(tmdb).with_image_base_url(format!("http://{addr}/img"));
        let cfg = LocalMetadataConfig {
            enabled: true,
            nfo: true,
            poster: true,
            backdrop: true,
            banner: true,
            logo: true,
            thumb: true,
            disc: false,
            fanart_api_key: "fanart-k".into(),
            ..Default::default()
        };
        let tmdb_match = TmdbMatch {
            tmdb_id: 95396,
            title: "人生切割术".into(),
            media_type: "tv".into(),
            ..Default::default()
        };
        let parsed = parse_media_filename("Severance.S01E02.mkv");

        let rep = scraper
            .scrape_for_video(&cfg, &tmdb_match, &video_path, &parsed)
            .await
            .unwrap();
        assert_eq!(rep.nfo_files_written.len(), 3);
        let show_dir = tmp_root.join("人生切割术 (2022)");
        assert!(show_dir.join("tvshow.nfo").exists());
        assert!(season_dir.join("season.nfo").exists());
        assert!(season_dir.join("人生切割术 - S01E02.nfo").exists());
        assert!(show_dir.join("poster.jpg").exists());
        assert!(show_dir.join("fanart.jpg").exists());
        assert!(show_dir.join("clearlogo.png").exists());
        assert!(show_dir.join("banner.jpg").exists());
        assert!(show_dir.join("season01-poster.jpg").exists());
        assert!(season_dir.join("人生切割术 - S01E02-thumb.jpg").exists());

        let ep_xml = std::fs::read_to_string(season_dir.join("人生切割术 - S01E02.nfo")).unwrap();
        assert!(ep_xml.contains("&amp; &lt;test&gt;"));

        let _ = std::fs::remove_dir_all(&tmp_root);
        handle.abort();
    }

    #[tokio::test]
    async fn concurrent_atomic_writes_never_collide_and_logo_png_compatibility_works() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-meta-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        // 1. Unique temp paths never collide even for the same target within the same PID
        let target_nfo = tmp_root.join("tvshow.nfo");
        let p1 = unique_temp_path(&tmp_root, "nfo", &target_nfo, "meta");
        let p2 = unique_temp_path(&tmp_root, "nfo", &target_nfo, "meta");
        assert_ne!(p1, p2);

        // 2. 16 concurrent atomic writes to the same target file succeed without collision or leftover `.tmp`
        let mut handles = Vec::new();
        for i in 0..16usize {
            let target = target_nfo.clone();
            handles.push(tokio::spawn(async move {
                write_text_atomic(
                    &target,
                    &format!("<tvshow><title>Show {i}</title></tvshow>"),
                )
            }));
        }
        for h in handles {
            h.await.unwrap().unwrap();
        }
        let content = std::fs::read_to_string(&target_nfo).unwrap();
        assert!(content.starts_with("<tvshow><title>Show "));
        let leftover_tmps: Vec<_> = std::fs::read_dir(&tmp_root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());

        // 3. Go `logo.png` filename compatibility (both opt-in writing & detecting existing Go `logo.png`)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let (ctype, bytes): (&str, Vec<u8>) = if path.starts_with("/img/") {
                        ("image/png", b"FAKEPNGDATA".to_vec())
                    } else {
                        (
                            "application/json",
                            serde_json::json!({
                                "id": 27205,
                                "title": "Inception",
                                "original_title": "Inception",
                                "release_date": "2010-07-16",
                                "images": {"logos": [{"file_path": "/logo.png"}]},
                                "credits": {"cast": [], "crew": []}
                            })
                            .to_string()
                            .into_bytes(),
                        )
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(&bytes).await;
                });
            }
        });

        let tmdb = Arc::new(
            TmdbClient::new("k", "zh-CN").with_base_urls(vec![format!("http://{addr}/3")]),
        );
        let cfg = LocalMetadataConfig {
            enabled: true,
            nfo: false,
            poster: false,
            backdrop: false,
            logo: true,
            ..Default::default()
        };
        let tmdb_match = TmdbMatch {
            tmdb_id: 27205,
            title: "Inception".into(),
            media_type: "movie".into(),
            ..Default::default()
        };
        let parsed = parse_media_filename("Inception.2010.mkv");

        // Go-compat scraper writes `logo.png`
        let go_dir = tmp_root.join("go_compat_movie");
        std::fs::create_dir_all(&go_dir).unwrap();
        let go_video = go_dir.join("Inception (2010).mkv");
        std::fs::write(&go_video, b"vid").unwrap();
        let go_scraper = MetadataScraper::new(tmdb.clone())
            .with_image_base_url(format!("http://{addr}/img"))
            .with_go_compat_logo_filename();
        assert_eq!(go_scraper.logo_filename(), GO_COMPAT_LOGO_FILENAME);
        let go_rep = go_scraper
            .scrape_for_video(&cfg, &tmdb_match, &go_video, &parsed)
            .await
            .unwrap();
        assert!(go_dir.join("logo.png").exists());
        assert_eq!(go_rep.images_downloaded, vec![go_dir.join("logo.png")]);

        // Default scraper respects pre-existing Go `logo.png` and does not re-download `clearlogo.png`
        let default_scraper =
            MetadataScraper::new(tmdb).with_image_base_url(format!("http://{addr}/img"));
        assert_eq!(default_scraper.logo_filename(), DEFAULT_LOGO_FILENAME);
        let skip_rep = default_scraper
            .scrape_for_video(&cfg, &tmdb_match, &go_video, &parsed)
            .await
            .unwrap();
        assert!(skip_rep.images_downloaded.is_empty());
        assert!(!go_dir.join("clearlogo.png").exists());

        let _ = std::fs::remove_dir_all(&tmp_root);
        srv.abort();
    }
}
