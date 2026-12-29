use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;
use tokio::sync::Semaphore;

use super::cn_hotlists::{clean_title, normalize_title};
use super::types::{DiscoverChartKind, RawChartItem, RawChartList};

const TMDB_BASE_URL: &str = "https://api.tmdb.org/3";
const TRAKT_BASE_URL: &str = "https://api.trakt.tv";
const GLOBAL_LIST_LIMIT: usize = 20;
const GLOBAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const CN_ENRICH_TOP_N: usize = 20;
const CN_ENRICH_CONCURRENCY: usize = 4;

fn is_english_lang(lang: &str) -> bool {
    lang.to_ascii_lowercase().starts_with("en")
}

fn tmdb_genre_name(id: i64, english: bool) -> Option<&'static str> {
    let pair = match id {
        28 => ("动作", "Action"),
        12 => ("冒险", "Adventure"),
        16 => ("动画", "Animation"),
        35 => ("喜剧", "Comedy"),
        80 => ("犯罪", "Crime"),
        99 => ("纪录", "Documentary"),
        18 => ("剧情", "Drama"),
        10751 => ("家庭", "Family"),
        14 => ("奇幻", "Fantasy"),
        36 => ("历史", "History"),
        27 => ("恐怖", "Horror"),
        10402 => ("音乐", "Music"),
        9648 => ("悬疑", "Mystery"),
        10749 => ("爱情", "Romance"),
        878 => ("科幻", "Sci-Fi"),
        10770 => ("电视电影", "TV Movie"),
        53 => ("惊悚", "Thriller"),
        10752 => ("战争", "War"),
        37 => ("西部", "Western"),
        10759 => ("动作冒险", "Action & Adventure"),
        10762 => ("儿童", "Kids"),
        10763 => ("新闻", "News"),
        10764 => ("真人秀", "Reality"),
        10765 => ("科幻奇幻", "Sci-Fi & Fantasy"),
        10766 => ("肥皂剧", "Soap"),
        10767 => ("脱口秀", "Talk"),
        10768 => ("战争政治", "War & Politics"),
        _ => return None,
    };
    Some(if english { pair.1 } else { pair.0 })
}

fn trakt_genre_name(slug: &str, english: bool) -> Option<&'static str> {
    let pair = match slug.to_ascii_lowercase().as_str() {
        "action" => ("动作", "Action"),
        "adventure" => ("冒险", "Adventure"),
        "animation" | "anime" => ("动画", "Animation"),
        "comedy" => ("喜剧", "Comedy"),
        "crime" => ("犯罪", "Crime"),
        "documentary" => ("纪录", "Documentary"),
        "drama" => ("剧情", "Drama"),
        "family" => ("家庭", "Family"),
        "fantasy" => ("奇幻", "Fantasy"),
        "history" => ("历史", "History"),
        "horror" => ("恐怖", "Horror"),
        "music" | "musical" => ("音乐", "Music"),
        "mystery" => ("悬疑", "Mystery"),
        "romance" => ("爱情", "Romance"),
        "science-fiction" => ("科幻", "Sci-Fi"),
        "thriller" => ("惊悚", "Thriller"),
        "war" => ("战争", "War"),
        "western" => ("西部", "Western"),
        _ => return None,
    };
    Some(if english { pair.1 } else { pair.0 })
}

fn non_empty_str(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn round_one_decimal(v: f64) -> Option<f64> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some((v * 10.0).round() / 10.0)
}

fn parse_year_from_date(date: &str) -> Option<i32> {
    date.get(..4)?
        .parse::<i32>()
        .ok()
        .filter(|&y| (1900..=2100).contains(&y))
}

fn format_tmdb_note(
    kind_note: &str,
    votes: Option<i64>,
    release_date: Option<&str>,
) -> Option<String> {
    match kind_note {
        "released" => release_date.map(|d| format!("上映 {d}")),
        _ => votes.filter(|&v| v > 0).map(|v| format!("{v} 票")),
    }
}

pub(crate) fn parse_tmdb_items(
    body: &Value,
    kind: DiscoverChartKind,
    lang: &str,
    note_mode: &str,
) -> Vec<RawChartItem> {
    let Some(results) = body.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let english = is_english_lang(lang);
    let mut out = Vec::new();

    for entry in results {
        let Some(tmdb_id) = entry.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let (title_key, orig_key, date_key) = match kind {
            DiscoverChartKind::Movie => ("title", "original_title", "release_date"),
            DiscoverChartKind::Series => ("name", "original_name", "first_air_date"),
        };
        let Some(title) = entry
            .get(title_key)
            .and_then(non_empty_str)
            .or_else(|| entry.get(orig_key).and_then(non_empty_str))
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let original_title = entry
            .get(orig_key)
            .and_then(non_empty_str)
            .filter(|orig| *orig != title)
            .map(ToOwned::to_owned);
        let release_date = entry
            .get(date_key)
            .and_then(non_empty_str)
            .map(ToOwned::to_owned);
        let year = release_date.as_deref().and_then(parse_year_from_date);
        let rating = entry
            .get("vote_average")
            .and_then(Value::as_f64)
            .and_then(round_one_decimal);
        let votes = entry.get("vote_count").and_then(Value::as_i64);
        let overview = entry
            .get("overview")
            .and_then(non_empty_str)
            .map(ToOwned::to_owned);
        let tmdb_poster_path = entry
            .get("poster_path")
            .and_then(non_empty_str)
            .map(ToOwned::to_owned);
        let tmdb_backdrop_path = entry
            .get("backdrop_path")
            .and_then(non_empty_str)
            .map(ToOwned::to_owned);
        let mut genres = Vec::new();
        if let Some(ids) = entry.get("genre_ids").and_then(Value::as_array) {
            for id in ids.iter().filter_map(Value::as_i64) {
                if let Some(name) = tmdb_genre_name(id, english)
                    && !genres.iter().any(|g| g == name)
                {
                    genres.push(name.to_owned());
                    if genres.len() >= 3 {
                        break;
                    }
                }
            }
        }
        let heat_score = entry.get("popularity").and_then(Value::as_f64);
        let heat_label = format_tmdb_note(note_mode, votes, release_date.as_deref());

        out.push(RawChartItem {
            id: format!("tmdb:{}:{tmdb_id}", kind.as_str()),
            tmdb_id: Some(tmdb_id),
            kind,
            title,
            original_title,
            year,
            rating,
            votes,
            overview,
            genres,
            release_date,
            tmdb_poster_path,
            tmdb_backdrop_path,
            remote_poster_url: None,
            remote_referer: None,
            rank: (out.len() + 1) as u32,
            heat_score,
            heat_label,
            platforms: Vec::new(),
        });
    }
    out
}

pub(crate) fn parse_trakt_items(
    body: &Value,
    kind: DiscoverChartKind,
    lang: &str,
) -> Vec<RawChartItem> {
    let Some(entries) = body.as_array() else {
        return Vec::new();
    };
    let english = is_english_lang(lang);
    let inner_key = match kind {
        DiscoverChartKind::Movie => "movie",
        DiscoverChartKind::Series => "show",
    };

    let mut out = Vec::new();
    for wrapper in entries {
        let obj = wrapper.get(inner_key).unwrap_or(wrapper);
        let Some(title) = obj
            .get("title")
            .and_then(non_empty_str)
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let tmdb_id = obj
            .get("ids")
            .and_then(|ids| ids.get("tmdb"))
            .and_then(Value::as_i64);
        let year = obj
            .get("year")
            .and_then(Value::as_i64)
            .and_then(|y| i32::try_from(y).ok());
        let rating = obj
            .get("rating")
            .and_then(Value::as_f64)
            .and_then(round_one_decimal);
        let votes = obj.get("votes").and_then(Value::as_i64);
        let overview = obj
            .get("overview")
            .and_then(non_empty_str)
            .map(ToOwned::to_owned);
        let release_date = obj
            .get("released")
            .or_else(|| obj.get("first_aired"))
            .and_then(non_empty_str)
            .map(|s| s.chars().take(10).collect::<String>());

        let mut genres = Vec::new();
        if let Some(arr) = obj.get("genres").and_then(Value::as_array) {
            for slug in arr.iter().filter_map(Value::as_str) {
                if let Some(name) = trakt_genre_name(slug, english)
                    && !genres.iter().any(|g| g == name)
                {
                    genres.push(name.to_owned());
                    if genres.len() >= 3 {
                        break;
                    }
                }
            }
        }

        let watchers = wrapper.get("watchers").and_then(Value::as_i64);
        let heat_label = watchers
            .filter(|&w| w > 0)
            .map(|w| format!("{w} 人在看"))
            .or_else(|| votes.filter(|&v| v > 0).map(|v| format!("{v} 票")));

        let id = match tmdb_id {
            Some(tid) => format!("tmdb:{}:{tid}", kind.as_str()),
            None => format!("trakt:{}:{}", kind.as_str(), normalize_title(&title)),
        };

        out.push(RawChartItem {
            id,
            tmdb_id,
            kind,
            title,
            original_title: None,
            year,
            rating,
            votes,
            overview,
            genres,
            release_date,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            remote_poster_url: None,
            remote_referer: None,
            rank: (out.len() + 1) as u32,
            heat_score: watchers.map(|w| w as f64),
            heat_label,
            platforms: Vec::new(),
        });
    }
    out
}

/// Alternately interleaves movies and series into a single deduplicated chart of up to `limit`.
pub(crate) fn interleave(
    movies: Vec<RawChartItem>,
    series: Vec<RawChartItem>,
    limit: usize,
) -> Vec<RawChartItem> {
    let mut out = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    let max_len = movies.len().max(series.len());

    for idx in 0..max_len {
        for candidate in [movies.get(idx), series.get(idx)].into_iter().flatten() {
            let key = match candidate.tmdb_id {
                Some(tid) => format!("{}:{tid}", candidate.kind.as_str()),
                None => format!(
                    "{}:{}",
                    candidate.kind.as_str(),
                    normalize_title(&candidate.title)
                ),
            };
            if seen.insert(key) {
                let mut item = candidate.clone();
                item.rank = (out.len() + 1) as u32;
                out.push(item);
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}

async fn tmdb_get_json(client: &Client, path: &str, api_key: &str, lang: &str) -> Option<Value> {
    let Ok(mut url) = reqwest::Url::parse(&format!("{TMDB_BASE_URL}{path}")) else {
        return None;
    };
    url.query_pairs_mut()
        .append_pair("api_key", api_key)
        .append_pair("language", lang)
        .append_pair("page", "1");

    let resp = client
        .get(url)
        .timeout(GLOBAL_REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

async fn trakt_get_json(client: &Client, path: &str, api_key: &str) -> Option<Value> {
    let url = format!("{TRAKT_BASE_URL}{path}");
    let resp = client
        .get(&url)
        .timeout(GLOBAL_REQUEST_TIMEOUT)
        .header("trakt-api-version", "2")
        .header("trakt-api-key", api_key)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// Fetches the 3 global charts (`trending`, `hot`, `new`) using TMDb primary and Trakt fallback.
pub(crate) async fn fetch_global_charts(
    client: &Client,
    tmdb_api_key: Option<&str>,
    trakt_api_key: Option<&str>,
    lang: &str,
) -> Vec<RawChartList> {
    if let Some(key) = tmdb_api_key {
        let (tr_m, tr_t, hot_m, hot_t, new_m, new_t) = tokio::join!(
            tmdb_get_json(client, "/trending/movie/week", key, lang),
            tmdb_get_json(client, "/trending/tv/week", key, lang),
            tmdb_get_json(client, "/movie/popular", key, lang),
            tmdb_get_json(client, "/tv/popular", key, lang),
            tmdb_get_json(client, "/movie/now_playing", key, lang),
            tmdb_get_json(client, "/tv/on_the_air", key, lang),
        );

        let trending = interleave(
            tr_m.as_ref()
                .map(|v| parse_tmdb_items(v, DiscoverChartKind::Movie, lang, "votes"))
                .unwrap_or_default(),
            tr_t.as_ref()
                .map(|v| parse_tmdb_items(v, DiscoverChartKind::Series, lang, "votes"))
                .unwrap_or_default(),
            GLOBAL_LIST_LIMIT,
        );
        let hot = interleave(
            hot_m
                .as_ref()
                .map(|v| parse_tmdb_items(v, DiscoverChartKind::Movie, lang, "votes"))
                .unwrap_or_default(),
            hot_t
                .as_ref()
                .map(|v| parse_tmdb_items(v, DiscoverChartKind::Series, lang, "votes"))
                .unwrap_or_default(),
            GLOBAL_LIST_LIMIT,
        );
        let new_list = interleave(
            new_m
                .as_ref()
                .map(|v| parse_tmdb_items(v, DiscoverChartKind::Movie, lang, "released"))
                .unwrap_or_default(),
            new_t
                .as_ref()
                .map(|v| parse_tmdb_items(v, DiscoverChartKind::Series, lang, "released"))
                .unwrap_or_default(),
            GLOBAL_LIST_LIMIT,
        );

        if !trending.is_empty() || !hot.is_empty() || !new_list.is_empty() {
            return vec![
                RawChartList {
                    id: "trending".to_owned(),
                    title: "本周热门趋势".to_owned(),
                    category: "global".to_owned(),
                    source: "tmdb".to_owned(),
                    items: trending,
                },
                RawChartList {
                    id: "hot".to_owned(),
                    title: "全网热播".to_owned(),
                    category: "global".to_owned(),
                    source: "tmdb".to_owned(),
                    items: hot,
                },
                RawChartList {
                    id: "new".to_owned(),
                    title: "最新上线".to_owned(),
                    category: "global".to_owned(),
                    source: "tmdb".to_owned(),
                    items: new_list,
                },
            ];
        }
    }

    if let Some(key) = trakt_api_key {
        let (tr_m, tr_t, hot_m, hot_t, new_m, new_t) = tokio::join!(
            trakt_get_json(client, "/movies/trending?extended=full&limit=20", key),
            trakt_get_json(client, "/shows/trending?extended=full&limit=20", key),
            trakt_get_json(client, "/movies/watched/weekly?extended=full&limit=20", key),
            trakt_get_json(client, "/shows/watched/weekly?extended=full&limit=20", key),
            trakt_get_json(client, "/movies/anticipated?extended=full&limit=20", key),
            trakt_get_json(client, "/shows/anticipated?extended=full&limit=20", key),
        );

        let trending = interleave(
            tr_m.as_ref()
                .map(|v| parse_trakt_items(v, DiscoverChartKind::Movie, lang))
                .unwrap_or_default(),
            tr_t.as_ref()
                .map(|v| parse_trakt_items(v, DiscoverChartKind::Series, lang))
                .unwrap_or_default(),
            GLOBAL_LIST_LIMIT,
        );
        let hot = interleave(
            hot_m
                .as_ref()
                .map(|v| parse_trakt_items(v, DiscoverChartKind::Movie, lang))
                .unwrap_or_default(),
            hot_t
                .as_ref()
                .map(|v| parse_trakt_items(v, DiscoverChartKind::Series, lang))
                .unwrap_or_default(),
            GLOBAL_LIST_LIMIT,
        );
        let new_list = interleave(
            new_m
                .as_ref()
                .map(|v| parse_trakt_items(v, DiscoverChartKind::Movie, lang))
                .unwrap_or_default(),
            new_t
                .as_ref()
                .map(|v| parse_trakt_items(v, DiscoverChartKind::Series, lang))
                .unwrap_or_default(),
            GLOBAL_LIST_LIMIT,
        );

        return vec![
            RawChartList {
                id: "trending".to_owned(),
                title: "本周热门趋势".to_owned(),
                category: "global".to_owned(),
                source: "trakt".to_owned(),
                items: trending,
            },
            RawChartList {
                id: "hot".to_owned(),
                title: "全网热播".to_owned(),
                category: "global".to_owned(),
                source: "trakt".to_owned(),
                items: hot,
            },
            RawChartList {
                id: "new".to_owned(),
                title: "最新上线".to_owned(),
                category: "global".to_owned(),
                source: "trakt".to_owned(),
                items: new_list,
            },
        ];
    }

    // Empty placeholders when neither TMDb nor Trakt is configured.
    vec![
        RawChartList {
            id: "trending".to_owned(),
            title: "本周热门趋势".to_owned(),
            category: "global".to_owned(),
            source: "unconfigured".to_owned(),
            items: Vec::new(),
        },
        RawChartList {
            id: "hot".to_owned(),
            title: "全网热播".to_owned(),
            category: "global".to_owned(),
            source: "unconfigured".to_owned(),
            items: Vec::new(),
        },
        RawChartList {
            id: "new".to_owned(),
            title: "最新上线".to_owned(),
            category: "global".to_owned(),
            source: "unconfigured".to_owned(),
            items: Vec::new(),
        },
    ]
}

#[derive(Clone)]
struct TmdbEnrichmentMatch {
    tmdb_id: i64,
    original_title: Option<String>,
    year: Option<i32>,
    rating: Option<f64>,
    votes: Option<i64>,
    overview: Option<String>,
    genres: Vec<String>,
    release_date: Option<String>,
    tmdb_poster_path: Option<String>,
    tmdb_backdrop_path: Option<String>,
}

async fn search_tmdb_best_match(
    client: &Client,
    api_key: &str,
    lang: &str,
    title: &str,
    kind: DiscoverChartKind,
    hint_year: Option<i32>,
) -> Option<TmdbEnrichmentMatch> {
    let endpoint = match kind {
        DiscoverChartKind::Movie => "/search/movie",
        DiscoverChartKind::Series => "/search/tv",
    };
    let Ok(mut url) = reqwest::Url::parse(&format!("{TMDB_BASE_URL}{endpoint}")) else {
        return None;
    };
    let clean = clean_title(title);
    url.query_pairs_mut()
        .append_pair("api_key", api_key)
        .append_pair("language", lang)
        .append_pair("query", &clean)
        .append_pair("page", "1");

    let resp = client
        .get(url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.json::<Value>().await.ok()?;
    let candidates = parse_tmdb_items(&body, kind, lang, "votes");
    if candidates.is_empty() {
        return None;
    }

    let target_norm = normalize_title(&clean);
    let best = candidates.into_iter().max_by_key(|cand| {
        let mut score: i32 = 0;
        let cand_norm = normalize_title(&cand.title);
        let orig_norm = cand
            .original_title
            .as_deref()
            .map(normalize_title)
            .unwrap_or_default();
        if cand_norm == target_norm || orig_norm == target_norm {
            score += 100;
        } else if cand_norm.contains(&target_norm) || target_norm.contains(&cand_norm) {
            score += 40;
        }
        if let (Some(hy), Some(cy)) = (hint_year, cand.year) {
            let diff = (hy - cy).abs();
            if diff == 0 {
                score += 30;
            } else if diff == 1 {
                score += 15;
            } else if diff > 3 {
                score -= 20;
            }
        }
        if cand.tmdb_poster_path.is_some() {
            score += 5;
        }
        score
    })?;

    let tmdb_id = best.tmdb_id?;
    Some(TmdbEnrichmentMatch {
        tmdb_id,
        original_title: best.original_title,
        year: best.year,
        rating: best.rating,
        votes: best.votes,
        overview: best.overview,
        genres: best.genres,
        release_date: best.release_date,
        tmdb_poster_path: best.tmdb_poster_path,
        tmdb_backdrop_path: best.tmdb_backdrop_path,
    })
}

fn apply_enrichment(item: &mut RawChartItem, info: &TmdbEnrichmentMatch) {
    item.tmdb_id = Some(info.tmdb_id);
    item.id = format!("tmdb:{}:{}", item.kind.as_str(), info.tmdb_id);
    if item.original_title.is_none() {
        item.original_title = info.original_title.clone();
    }
    if item.year.is_none() {
        item.year = info.year;
    }
    if item.rating.is_none() {
        item.rating = info.rating;
    }
    if item.votes.is_none() {
        item.votes = info.votes;
    }
    if item.overview.is_none() {
        item.overview = info.overview.clone();
    }
    if item.genres.is_empty() {
        item.genres = info.genres.clone();
    }
    if item.release_date.is_none() {
        item.release_date = info.release_date.clone();
    }
    if item.tmdb_poster_path.is_none() {
        item.tmdb_poster_path = info.tmdb_poster_path.clone();
    }
    if item.tmdb_backdrop_path.is_none() {
        item.tmdb_backdrop_path = info.tmdb_backdrop_path.clone();
    }
}

/// Enriches top 20 `cn_all` entries via TMDb search (bounded concurrency) and propagates
/// matches to single-platform CN lists so every platform tab gets TMDb IDs, metadata, and
/// Lux library/subscription matching.
pub(crate) async fn enrich_cn_lists_with_tmdb(
    client: &Client,
    tmdb_api_key: &str,
    lang: &str,
    cn_lists: &mut [RawChartList],
) {
    let Some(cn_all) = cn_lists.iter().find(|list| list.id == "cn_all") else {
        return;
    };

    let targets: Vec<(String, DiscoverChartKind, String, Option<i32>)> = cn_all
        .items
        .iter()
        .take(CN_ENRICH_TOP_N)
        .filter(|item| item.tmdb_id.is_none())
        .map(|item| {
            let key = format!("{}:{}", item.kind.as_str(), normalize_title(&item.title));
            (key, item.kind, item.title.clone(), item.year)
        })
        .collect();

    if targets.is_empty() {
        return;
    }

    let semaphore = Arc::new(Semaphore::new(CN_ENRICH_CONCURRENCY));
    let mut join_set = tokio::task::JoinSet::new();
    for (key, kind, title, year) in targets {
        let client = client.clone();
        let api_key = tmdb_api_key.to_owned();
        let lang = lang.to_owned();
        let sem = Arc::clone(&semaphore);
        join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return (key, None);
            };
            let matched =
                search_tmdb_best_match(&client, &api_key, &lang, &title, kind, year).await;
            (key, matched)
        });
    }

    let mut enriched_by_key: HashMap<String, TmdbEnrichmentMatch> = HashMap::new();
    while let Some(result) = join_set.join_next().await {
        if let Ok((key, Some(info))) = result {
            enriched_by_key.insert(key, info);
        }
    }

    if enriched_by_key.is_empty() {
        return;
    }

    for list in cn_lists.iter_mut() {
        for item in &mut list.items {
            if item.tmdb_id.is_some() {
                continue;
            }
            let key = format!("{}:{}", item.kind.as_str(), normalize_title(&item.title));
            if let Some(info) = enriched_by_key.get(&key) {
                apply_enrichment(item, info);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_tmdb_items_maps_chinese_genres_and_fields() {
        let payload = json!({
            "results": [
                {
                    "id": 693134,
                    "title": "沙丘2",
                    "original_title": "Dune: Part Two",
                    "release_date": "2024-02-27",
                    "vote_average": 8.34,
                    "vote_count": 5120,
                    "overview": "保罗·厄崔迪与弗雷曼人联手。",
                    "poster_path": "/dune2.jpg",
                    "backdrop_path": "/dune2_bg.jpg",
                    "genre_ids": [878, 12],
                    "popularity": 450.2
                }
            ]
        });
        let items = parse_tmdb_items(&payload, DiscoverChartKind::Movie, "zh-CN", "votes");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tmdb_id, Some(693134));
        assert_eq!(items[0].year, Some(2024));
        assert_eq!(items[0].rating, Some(8.3));
        assert_eq!(items[0].genres, vec!["科幻", "冒险"]);
        assert_eq!(items[0].heat_label.as_deref(), Some("5120 票"));
    }

    #[test]
    fn parse_trakt_items_maps_watchers_and_genres() {
        let payload = json!([
            {
                "watchers": 420,
                "show": {
                    "title": "Severance",
                    "year": 2022,
                    "rating": 8.71,
                    "votes": 2100,
                    "genres": ["drama", "science-fiction"],
                    "ids": {"tmdb": 95396}
                }
            }
        ]);
        let items = parse_trakt_items(&payload, DiscoverChartKind::Series, "zh-CN");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tmdb_id, Some(95396));
        assert_eq!(items[0].genres, vec!["剧情", "科幻"]);
        assert_eq!(items[0].heat_label.as_deref(), Some("420 人在看"));
    }

    #[test]
    fn interleave_alternates_movies_and_series_and_dedups() {
        let m = vec![
            RawChartItem {
                id: "tmdb:movie:1".to_owned(),
                tmdb_id: Some(1),
                kind: DiscoverChartKind::Movie,
                title: "M1".to_owned(),
                original_title: None,
                year: Some(2025),
                rating: Some(8.0),
                votes: None,
                overview: None,
                genres: vec![],
                release_date: None,
                tmdb_poster_path: None,
                tmdb_backdrop_path: None,
                remote_poster_url: None,
                remote_referer: None,
                rank: 1,
                heat_score: None,
                heat_label: None,
                platforms: vec![],
            },
            RawChartItem {
                id: "tmdb:movie:2".to_owned(),
                tmdb_id: Some(2),
                kind: DiscoverChartKind::Movie,
                title: "M2".to_owned(),
                original_title: None,
                year: Some(2025),
                rating: Some(7.5),
                votes: None,
                overview: None,
                genres: vec![],
                release_date: None,
                tmdb_poster_path: None,
                tmdb_backdrop_path: None,
                remote_poster_url: None,
                remote_referer: None,
                rank: 2,
                heat_score: None,
                heat_label: None,
                platforms: vec![],
            },
        ];
        let s = vec![RawChartItem {
            id: "tmdb:series:10".to_owned(),
            tmdb_id: Some(10),
            kind: DiscoverChartKind::Series,
            title: "S1".to_owned(),
            original_title: None,
            year: Some(2025),
            rating: Some(8.8),
            votes: None,
            overview: None,
            genres: vec![],
            release_date: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            remote_poster_url: None,
            remote_referer: None,
            rank: 1,
            heat_score: None,
            heat_label: None,
            platforms: vec![],
        }];

        let out = interleave(m, s, 20);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].title, "M1");
        assert_eq!(out[0].rank, 1);
        assert_eq!(out[1].title, "S1");
        assert_eq!(out[1].rank, 2);
        assert_eq!(out[2].title, "M2");
        assert_eq!(out[2].rank, 3);
    }
}
