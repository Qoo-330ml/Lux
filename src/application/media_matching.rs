use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaKind {
    Movie,
    Series,
    Episode,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedMediaName {
    pub title: String,
    pub sort_title: String,
    pub production_year: Option<i32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub absolute_number: Option<u32>,
    pub edition_name: Option<String>,
    pub quality_label: Option<String>,
    pub provider_ids: BTreeMap<String, String>,
}

pub fn parse_media_name(input: &str, kind: MediaKind) -> Option<ParsedMediaName> {
    parse_media_name_with_variant_suffix(input, kind, None)
}

pub(crate) fn parse_media_name_with_variant_suffix(
    input: &str,
    kind: MediaKind,
    inferred_suffix: Option<&str>,
) -> Option<ParsedMediaName> {
    let stem = Path::new(input).file_stem()?.to_str()?.trim();
    if stem.is_empty() {
        return None;
    }
    let (stem_without_provider_ids, provider_ids) = strip_provider_id_tags(stem);
    let (stem_without_source_variant, source_variant) = if let Some(suffix) = inferred_suffix {
        let marker = format!("-{suffix}");
        let stem_without_provider_ids = stem_without_provider_ids.trim_end();
        let stem_without_source_variant = stem_without_provider_ids.strip_suffix(&marker)?;
        (
            stem_without_source_variant.to_owned(),
            Some(suffix.to_owned()),
        )
    } else {
        strip_source_variant_suffix(&stem_without_provider_ids)
    };
    let normalized = normalize_separators(&stem_without_source_variant);
    let tokens = tokenize_media_words(&normalized);
    if tokens.is_empty() {
        return None;
    }
    let production_year = if is_hyphenated_catalog_code(&stem_without_source_variant) {
        None
    } else {
        tokens.iter().find_map(|word| parse_year(word))
    };
    let (season, episode) = extract_sequence_from_tokens(&tokens);
    let has_source_variant = source_variant.is_some();
    let edition_name = source_variant.or_else(|| parse_edition_name(&tokens));
    let quality_label = parse_quality_label(&tokens);
    let title_tokens = if matches!(kind, MediaKind::Movie) {
        production_year
            .and_then(|year| {
                tokens
                    .iter()
                    .position(|word| parse_year(word) == Some(year))
                    .filter(|index| *index > 0)
                    .map(|index| &tokens[..index])
            })
            .unwrap_or(&tokens)
    } else {
        &tokens
    };
    let mut title = clean_title_from_tokens(title_tokens, production_year, season, episode);
    if title.is_empty() {
        return None;
    }
    if matches!(kind, MediaKind::Movie) && !has_source_variant {
        if let Some(edition) = edition_name.as_deref() {
            title = format!("{title} ({edition})");
        }
    }
    Some(ParsedMediaName {
        sort_title: title.to_lowercase(),
        title,
        production_year,
        season,
        episode,
        absolute_number: None,
        edition_name,
        quality_label,
        provider_ids,
    })
}

fn strip_provider_id_tags(value: &str) -> (String, BTreeMap<String, String>) {
    let characters = value.chars().collect::<Vec<_>>();
    let mut cleaned = String::with_capacity(value.len());
    let mut provider_ids = BTreeMap::new();
    let mut index = 0;
    while index < characters.len() {
        let Some(close) = (characters[index] == '[' || characters[index] == '{')
            .then(|| {
                let expected = if characters[index] == '[' { ']' } else { '}' };
                (index + 1..characters.len()).find(|position| characters[*position] == expected)
            })
            .flatten()
        else {
            cleaned.push(characters[index]);
            index += 1;
            continue;
        };
        let tag = characters[index + 1..close].iter().collect::<String>();
        if let Some((provider, provider_id)) = parse_provider_id_tag(&tag) {
            provider_ids.insert(provider, provider_id);
            cleaned.push(' ');
            index = close + 1;
        } else {
            cleaned.push(characters[index]);
            index += 1;
        }
    }
    (cleaned, provider_ids)
}

fn parse_provider_id_tag(value: &str) -> Option<(String, String)> {
    let (raw_provider, raw_id) = value.split_once('=').or_else(|| value.split_once('-'))?;
    let provider = match raw_provider.trim().to_ascii_lowercase().as_str() {
        "tmdb" | "tmdbid" => "tmdb",
        "tvdb" | "tvdbid" => "tvdb",
        "imdb" | "imdbid" => "imdb",
        _ => return None,
    };
    let provider_id = raw_id.trim();
    if provider_id.is_empty()
        || provider_id.len() > 128
        || !provider_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return None;
    }
    Some((canonical_provider_name(provider), provider_id.to_owned()))
}

fn canonical_provider_name(provider: &str) -> String {
    let mut characters = provider.chars();
    characters
        .next()
        .map(|first| first.to_ascii_uppercase().to_string() + characters.as_str())
        .unwrap_or_default()
}

pub fn has_multi_part_marker(input: &str) -> bool {
    let Some(stem) = Path::new(input)
        .file_stem()
        .and_then(|value| value.to_str())
    else {
        return false;
    };
    normalize_separators(stem)
        .split_whitespace()
        .any(is_multi_part_marker)
}

pub fn has_source_variant_marker(input: &str) -> bool {
    let Some(stem) = Path::new(input)
        .file_stem()
        .and_then(|value| value.to_str())
    else {
        return false;
    };
    let (stem_without_provider_ids, _) = strip_provider_id_tags(stem);
    strip_source_variant_suffix(&stem_without_provider_ids)
        .1
        .is_some()
}

pub fn clean_title(value: &str) -> String {
    let (value_without_source_variant, _) = strip_source_variant_suffix(value);
    let normalized = normalize_separators(&value_without_source_variant);
    let tokens = tokenize_media_words(&normalized);
    let production_year = tokens.iter().find_map(|word| parse_year(word));
    let (season, episode) = extract_sequence_from_tokens(&tokens);
    clean_title_from_tokens(&tokens, production_year, season, episode)
}

pub fn title_candidates(title: &str) -> Vec<String> {
    let title = clean_title(title);
    if title.is_empty() {
        return Vec::new();
    }
    let mut candidates = vec![title.clone()];
    if let Some(stripped) = strip_trailing_season_number(&title) {
        candidates.push(stripped);
    }
    let cjk = title
        .chars()
        .filter(|character| is_cjk(*character) || character.is_ascii_digit())
        .collect::<String>();
    if !cjk.is_empty() && cjk != title {
        candidates.push(cjk);
    }
    let latin = title
        .split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .collect::<String>()
        })
        .filter(|word| {
            word.chars()
                .any(|character| character.is_ascii_alphabetic())
        })
        .collect::<Vec<_>>()
        .join(" ");
    if !latin.is_empty() && latin != title {
        candidates.push(latin);
    }
    dedup_preserving_order(candidates)
}

fn dedup_preserving_order(values: Vec<String>) -> Vec<String> {
    let mut unique = Vec::with_capacity(values.len());
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

#[cfg(test)]
pub(crate) fn levenshtein(left: &[char], right: &[char]) -> usize {
    levenshtein_bounded(left, right, usize::MAX).unwrap_or_else(|| left.len().max(right.len()))
}

pub(crate) fn levenshtein_bounded<'a>(
    mut left: &'a [char],
    mut right: &'a [char],
    max_distance: usize,
) -> Option<usize> {
    if left.len().abs_diff(right.len()) > max_distance {
        return None;
    }

    let common_prefix = left
        .iter()
        .zip(right.iter())
        .take_while(|(a, b)| a == b)
        .count();
    left = &left[common_prefix..];
    right = &right[common_prefix..];

    let common_suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    left = &left[..left.len() - common_suffix];
    right = &right[..right.len() - common_suffix];

    if left.is_empty() {
        return (right.len() <= max_distance).then_some(right.len());
    }
    if right.is_empty() {
        return (left.len() <= max_distance).then_some(left.len());
    }
    if left.len() < right.len() {
        std::mem::swap(&mut left, &mut right);
    }
    if left.len() - right.len() > max_distance {
        return None;
    }

    let mut row = (0..=right.len()).collect::<Vec<_>>();
    for (left_index, left_character) in left.iter().enumerate() {
        let mut prev_diag = row[0];
        row[0] = left_index + 1;
        let mut row_min = row[0];
        for (right_index, right_character) in right.iter().enumerate() {
            let upper = row[right_index + 1];
            let cost = if left_character == right_character {
                prev_diag
            } else {
                1 + prev_diag.min(upper).min(row[right_index])
            };
            prev_diag = upper;
            row[right_index + 1] = cost;
            if cost < row_min {
                row_min = cost;
            }
        }
        if row_min > max_distance {
            return None;
        }
    }
    let distance = row[right.len()];
    (distance <= max_distance).then_some(distance)
}

#[cfg(test)]
pub(crate) fn similarity_percent(left: &str, right: &str) -> u8 {
    similarity_percent_at_least(left, right, 0)
}

pub(crate) fn similarity_percent_at_least(left: &str, right: &str, min_percent: u8) -> u8 {
    if left == right {
        return 100;
    }
    let left_len = left.chars().count();
    let right_len = right.chars().count();
    let max_length = left_len.max(right_len);
    if max_length == 0 {
        return 100;
    }
    let max_distance = if min_percent == 0 {
        max_length
    } else {
        let max_drop = usize::from(100_u8.saturating_sub(min_percent));
        max_length
            .saturating_mul(max_drop.saturating_add(1))
            .saturating_sub(1)
            / 100
    };
    if left_len.abs_diff(right_len) > max_distance {
        return 0;
    }
    let left_chars = left.chars().collect::<Vec<_>>();
    let right_chars = right.chars().collect::<Vec<_>>();
    let Some(distance) = levenshtein_bounded(&left_chars, &right_chars, max_distance) else {
        return 0;
    };
    let similarity = 100_usize.saturating_sub(distance.saturating_mul(100) / max_length);
    u8::try_from(similarity).unwrap_or(0)
}

pub fn normalize_title(value: &str) -> String {
    value
        .chars()
        .filter_map(|character| {
            if character.is_alphanumeric() || is_cjk(character) {
                Some(character.to_ascii_lowercase())
            } else {
                None
            }
        })
        .collect()
}

fn normalize_separators(value: &str) -> String {
    let mut result = String::new();
    let characters = value.chars().collect::<Vec<_>>();
    let mut index = 0;
    while index < characters.len() {
        if let Some(year) = characters.get(index..index + 4).and_then(parse_year_chars)
            && (index == 0 || !characters[index - 1].is_ascii_digit())
            && (index + 4 == characters.len() || !characters[index + 4].is_ascii_digit())
        {
            if !result.ends_with(char::is_whitespace) && !result.is_empty() {
                result.push(' ');
            }
            result.push_str(&year.to_string());
            if index + 4 < characters.len() && !characters[index + 4].is_whitespace() {
                result.push(' ');
            }
            index += 4;
            continue;
        }
        if let Some(channel_len) = audio_channel_layout_len(&characters, index, &result) {
            if !result.ends_with(char::is_whitespace) && !result.is_empty() {
                result.push(' ');
            }
            for &character in &characters[index..index + channel_len] {
                result.push(character);
            }
            index += channel_len;
            continue;
        }
        let character = characters[index];
        result.push(if is_separator_char(character) {
            ' '
        } else {
            character
        });
        index += 1;
    }
    result
}

fn is_separator_char(character: char) -> bool {
    matches!(
        character,
        '.' | '_' | '-' | '(' | ')' | '[' | ']' | '{' | '}' | '（' | '）' | '【' | '】'
    )
}

fn audio_channel_layout_len(characters: &[char], index: usize, result: &str) -> Option<usize> {
    let remaining = &characters[index..];
    let len = if matches!(
        remaining.get(..5),
        Some(
            ['5', '.', '1', '.', '2']
                | ['5', '.', '1', '.', '4']
                | ['7', '.', '1', '.', '2']
                | ['7', '.', '1', '.', '4']
        )
    ) {
        5
    } else if matches!(
        remaining.get(..3),
        Some(
            ['2', '.', '0'] | ['2', '.', '1'] | ['5', '.', '1'] | ['6', '.', '1'] | ['7', '.', '1']
        )
    ) {
        3
    } else {
        return None;
    };
    let end = index + len;
    if end < characters.len() && characters[end].is_ascii_digit() {
        return None;
    }
    if index == 0
        || characters[index - 1].is_whitespace()
        || is_separator_char(characters[index - 1])
    {
        return Some(len);
    }
    // Split channel layouts glued directly onto an audio codec token (e.g. `DDP5.1`, `AAC2.0`,
    // `DD+5.1`, `EAC35.1`) while avoiding false matches like `S1E5.1`.
    let trailing_token = result
        .rsplit_once(char::is_whitespace)
        .map_or(result, |(_, tail)| tail);
    is_audio_codec_word(&trailing_token.to_ascii_lowercase()).then_some(len)
}

fn strip_source_variant_suffix(value: &str) -> (String, Option<String>) {
    let characters = value.chars().collect::<Vec<_>>();
    let boundary = (0..characters.len().saturating_sub(1)).rev().find(|index| {
        is_group_closing_delimiter(characters[*index]) && characters[*index + 1] == '-'
    });
    let Some(boundary) = boundary else {
        return (value.to_owned(), None);
    };
    let suffix = characters[boundary + 2..].iter().collect::<String>();
    let normalized_suffix = normalize_separators(&suffix);
    let suffix_words = normalized_suffix.split_whitespace().collect::<Vec<_>>();
    if suffix_words.is_empty() || all_technical_tokens(&suffix_words) {
        return (value.to_owned(), None);
    }
    let title = characters[..=boundary].iter().collect::<String>();
    (title, Some(suffix_words.join(" ")))
}

fn is_group_closing_delimiter(value: char) -> bool {
    matches!(value, ')' | ']' | '}' | '）' | '】')
}

fn parse_year(word: &str) -> Option<i32> {
    let bytes = word.as_bytes();
    if bytes.len() != 4 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year = word.parse::<i32>().ok()?;
    (1900..=2099).contains(&year).then_some(year)
}

/// Detects tightly hyphenated catalog codes whose numeric portion happens to fall in
/// `1900..=2099` (e.g. `SSIS-2024`, `HEYZO-2021-C`, `200GANA-2024`, `FC2-PPV-2023`) so
/// the scanner does not truncate the code and misclassify the sequence number as a
/// movie release year. Normal movie titles like `Dune-2021`, `Matrix (2021)`, or
/// `The.Batman.2022.1080p` are unaffected.
fn is_hyphenated_catalog_code(stem: &str) -> bool {
    let trimmed = stem.trim();
    if trimmed.is_empty() || trimmed.contains(['(', ')', '[', ']', '{', '}', ' ']) {
        return false;
    }
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() < 2 {
        return false;
    }
    // Check `FC2-PPV-YYYY` (with optional trailing release markers like `-C`, `-UC`, `-CD1`).
    if parts.len() >= 3
        && parts[0].eq_ignore_ascii_case("fc2")
        && parts[1].eq_ignore_ascii_case("ppv")
        && parse_year(parts[2]).is_some()
        && parts[3..].iter().all(|part| is_catalog_trailing_tag(part))
    {
        return true;
    }
    // Check `PREFIX-YYYY` (with optional trailing release markers).
    let prefix = parts[0];
    let number = parts[1];
    if parse_year(number).is_none() || !parts[2..].iter().all(|part| is_catalog_trailing_tag(part))
    {
        return false;
    }
    is_catalog_code_prefix(prefix)
}

fn is_catalog_code_prefix(prefix: &str) -> bool {
    let len = prefix.len();
    if !(2..=8).contains(&len) || !prefix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return false;
    }
    let letter_count = prefix.bytes().filter(u8::is_ascii_alphabetic).count();
    if letter_count < 2 {
        return false;
    }
    let has_digit = prefix.bytes().any(|byte| byte.is_ascii_digit());
    let all_upper = prefix
        .bytes()
        .filter(u8::is_ascii_alphabetic)
        .all(|byte| byte.is_ascii_uppercase());
    let all_lower = prefix
        .bytes()
        .filter(u8::is_ascii_alphabetic)
        .all(|byte| byte.is_ascii_lowercase());
    has_digit || all_upper || all_lower
}

fn is_catalog_trailing_tag(token: &str) -> bool {
    let upper = token.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "C" | "UC"
            | "U"
            | "CH"
            | "CHS"
            | "SUB"
            | "4K"
            | "2160P"
            | "1080P"
            | "720P"
            | "FHD"
            | "HD"
            | "HEVC"
            | "H265"
            | "H264"
            | "UNCENSORED"
            | "LEAKED"
            | "A"
            | "B"
    ) || is_multi_part_marker(&upper.to_ascii_lowercase())
}

fn parse_year_chars(characters: &[char]) -> Option<i32> {
    if characters.len() != 4 || !characters.iter().all(char::is_ascii_digit) {
        return None;
    }
    let mut year = 0_i32;
    for character in characters {
        year = year * 10 + i32::from((*character as u8) - b'0');
    }
    (1900..=2099).contains(&year).then_some(year)
}

fn is_cjk_sequence_marker(character: char) -> bool {
    matches!(character, '第' | '季' | '集' | '话' | '話')
}

fn tokenize_media_words(value: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut token_start: Option<usize> = None;
    for (byte_index, character) in value.char_indices() {
        if character.is_whitespace() {
            if let Some(start) = token_start.take() {
                tokens.push(&value[start..byte_index]);
            }
        } else if is_cjk_sequence_marker(character) {
            if let Some(start) = token_start.take() {
                tokens.push(&value[start..byte_index]);
            }
            tokens.push(&value[byte_index..byte_index + character.len_utf8()]);
        } else if token_start.is_none() {
            token_start = Some(byte_index);
        }
    }
    if let Some(start) = token_start {
        tokens.push(&value[start..]);
    }
    tokens
}

fn extract_sequence_from_tokens(words: &[&str]) -> (Option<u32>, Option<u32>) {
    for (index, &word) in words.iter().enumerate() {
        if let Some((season, episode)) = parse_compact_sequence(word) {
            return (Some(season), Some(episode));
        }
        if word == "第" {
            let number = words.get(index + 1).and_then(|value| value.parse().ok());
            match words.get(index + 2).copied() {
                Some("季") => {
                    let episode = (index + 3..words.len()).find_map(|position| {
                        (words.get(position).copied() == Some("第"))
                            .then(|| words.get(position + 1).and_then(|value| value.parse().ok()))
                            .flatten()
                    });
                    return (number, episode);
                }
                Some("集" | "话" | "話") => return (Some(1), number),
                _ => {}
            }
        }
    }
    (None, None)
}

fn parse_compact_sequence(value: &str) -> Option<(u32, u32)> {
    let lowered = value.to_ascii_lowercase();
    let (season_start, separator) = if lowered.starts_with('s') {
        (1, 'e')
    } else {
        (0, 'x')
    };
    let separator_index = lowered[season_start..].find(separator)? + season_start;
    let season = lowered[season_start..separator_index].parse().ok()?;
    let episode = lowered[separator_index + 1..].parse().ok()?;
    Some((season, episode))
}

fn clean_title_from_tokens(
    words: &[&str],
    production_year: Option<i32>,
    season: Option<u32>,
    episode: Option<u32>,
) -> String {
    let episode_marker = match (season, episode) {
        (Some(season), Some(episode)) => Some(format!("S{season:02}E{episode:02}")),
        _ => None,
    };
    let mut before_sequence = Vec::with_capacity(words.len());
    let mut after_sequence = Vec::new();
    let mut seen_sequence = false;
    let mut skip_chinese_number = false;
    for (index, &word) in words.iter().enumerate() {
        if parse_compact_sequence(word).is_some() {
            seen_sequence = true;
            skip_chinese_number = false;
            continue;
        }
        if word == "第" || matches!(word, "季" | "集" | "话" | "話") {
            seen_sequence = true;
            skip_chinese_number = word == "第";
            continue;
        }
        if skip_chinese_number && word.chars().all(|character| character.is_ascii_digit()) {
            skip_chinese_number = false;
            continue;
        }
        skip_chinese_number = false;
        let has_title_word = !before_sequence.is_empty() || !after_sequence.is_empty();
        if has_title_word && is_technical_truncation_trigger(words, index) {
            break;
        }
        if (production_year.is_some() && parse_year(word) == production_year)
            || is_technical_word_at(words, index)
            || episode_marker
                .as_deref()
                .is_some_and(|marker| word == marker)
        {
            continue;
        }
        if seen_sequence {
            after_sequence.push(word);
        } else {
            before_sequence.push(word);
        }
    }
    if !before_sequence.is_empty()
        && before_sequence.len() == after_sequence.len()
        && before_sequence
            .iter()
            .zip(after_sequence.iter())
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    {
        after_sequence.clear();
    }
    before_sequence.extend(after_sequence);
    before_sequence.join(" ")
}

fn normalize_technical_token(value: &str) -> String {
    value.to_ascii_lowercase().replace(' ', "")
}

fn is_audio_codec_word(normalized: &str) -> bool {
    matches!(
        normalized,
        "aac"
            | "ac3"
            | "eac3"
            | "ec3"
            | "dd"
            | "dd+"
            | "ddp"
            | "ddp+"
            | "ddpa"
            | "dts"
            | "dtshd"
            | "dts-hd"
            | "dtsx"
            | "dts-x"
            | "dtshdma"
            | "dtsma"
            | "truehd"
            | "atmos"
            | "flac"
            | "lpcm"
            | "pcm"
            | "opus"
            | "heaac"
            | "he-aac"
            | "alac"
            | "mp3"
            | "mp2"
            | "vorbis"
    )
}

fn is_surround_channel_layout(normalized: &str) -> bool {
    matches!(
        normalized,
        "5.1" | "6.1" | "7.1" | "5.1.2" | "5.1.4" | "7.1.2" | "7.1.4"
    )
}

fn is_stereo_channel_layout(normalized: &str) -> bool {
    matches!(normalized, "2.0" | "2.1")
}

fn is_channel_suffix_token(normalized: &str) -> bool {
    matches!(
        normalized,
        "2ch"
            | "6ch"
            | "8ch"
            | "2.0ch"
            | "2.1ch"
            | "5.1ch"
            | "6.1ch"
            | "7.1ch"
            | "5.1.2ch"
            | "5.1.4ch"
            | "7.1.2ch"
            | "7.1.4ch"
    )
}

fn all_technical_tokens(words: &[&str]) -> bool {
    (0..words.len()).all(|index| is_technical_word_at(words, index))
}

fn is_space_separated_audio_channel_pair(first: &str, second: &str) -> bool {
    matches!(
        (first, second),
        ("2", "0") | ("2", "1") | ("5", "1") | ("6", "1") | ("7", "1")
    )
}

fn is_technical_word_at(words: &[&str], index: usize) -> bool {
    let normalized = normalize_technical_token(words[index]);
    if is_technical_word(&normalized) {
        return true;
    }
    let prev = index
        .checked_sub(1)
        .map(|position| normalize_technical_token(words[position]));
    let prev2 = index
        .checked_sub(2)
        .map(|position| normalize_technical_token(words[position]));
    let next = words
        .get(index + 1)
        .map(|word| normalize_technical_token(word));

    if is_stereo_channel_layout(&normalized)
        && prev
            .as_deref()
            .is_some_and(|word| is_audio_codec_word(word) || matches!(word, "ma" | "hd" | "plus"))
    {
        return true;
    }
    if normalized == "dolby" && matches!(next.as_deref(), Some("vision" | "atmos" | "digital")) {
        return true;
    }
    if matches!(normalized.as_str(), "vision" | "digital") && prev.as_deref() == Some("dolby") {
        return true;
    }
    if normalized == "blu" && next.as_deref() == Some("ray") {
        return true;
    }
    if normalized == "ray" && prev.as_deref() == Some("blu") {
        return true;
    }
    if matches!(normalized.as_str(), "hd" | "x" | "es" | "ma")
        && matches!(prev.as_deref(), Some("dts" | "dtshd" | "hd"))
    {
        return true;
    }
    if normalized == "e" && next.as_deref() == Some("ac3") {
        return true;
    }
    if normalized == "ac" && next.as_deref() == Some("3") {
        return true;
    }
    if normalized == "3" && prev.as_deref() == Some("ac") {
        return true;
    }
    if normalized == "vc" && next.as_deref() == Some("1") {
        return true;
    }
    if normalized == "1" && prev.as_deref() == Some("vc") {
        return true;
    }
    // Space-separated channel pairs right after an audio codec (e.g. `DDP 5 1`, `AAC 2 0`).
    if let (Some(prev), Some(next)) = (prev.as_deref(), next.as_deref())
        && is_audio_codec_word(prev)
        && is_space_separated_audio_channel_pair(&normalized, next)
    {
        return true;
    }
    if let (Some(prev2), Some(prev)) = (prev2.as_deref(), prev.as_deref())
        && is_audio_codec_word(prev2)
        && is_space_separated_audio_channel_pair(prev, &normalized)
    {
        return true;
    }
    false
}

/// Returns `true` when `words[index..]` begins an unambiguous technical specification block
/// (resolution, source/rip, video/HDR/audio codec, or surround channel layout).
///
/// Edition and generic words (`final`, `special`, `extended`, `cut`, `director`) and ambiguous
/// single tokens (`web`, `h`, `dd`, `2.0`) are intentionally excluded unless paired with their
/// technical companion so normal titles stay intact.
fn is_technical_truncation_trigger(words: &[&str], index: usize) -> bool {
    let normalized = normalize_technical_token(words[index]);
    let next = words
        .get(index + 1)
        .map(|word| normalize_technical_token(word));
    if is_surround_channel_layout(&normalized) || is_channel_suffix_token(&normalized) {
        return true;
    }
    if is_audio_codec_word(&normalized) && normalized != "dd" {
        return true;
    }
    if normalized == "dd"
        && matches!(
            next.as_deref(),
            Some("plus" | "2.0" | "2.1" | "5.1" | "6.1" | "7.1" | "2" | "5" | "6" | "7")
        )
    {
        return true;
    }
    if normalized == "h" && matches!(next.as_deref(), Some("264" | "265" | "266")) {
        return true;
    }
    if normalized == "web" && matches!(next.as_deref(), Some("dl" | "rip")) {
        return true;
    }
    if normalized == "blu" && next.as_deref() == Some("ray") {
        return true;
    }
    if normalized == "dolby" && matches!(next.as_deref(), Some("vision" | "atmos" | "digital")) {
        return true;
    }
    if normalized == "e" && next.as_deref() == Some("ac3") {
        return true;
    }
    if normalized == "ac" && next.as_deref() == Some("3") {
        return true;
    }
    if normalized == "vc" && next.as_deref() == Some("1") {
        return true;
    }
    matches!(
        normalized.as_str(),
        "4k" | "8k"
            | "uhd"
            | "2160p"
            | "1440p"
            | "1080p"
            | "1080i"
            | "720p"
            | "720i"
            | "576p"
            | "576i"
            | "480p"
            | "480i"
            | "360p"
            | "hdr"
            | "hdr10"
            | "hdr10+"
            | "hdr10plus"
            | "dv"
            | "dovi"
            | "dolbyvision"
            | "hlg"
            | "sdr"
            | "webdl"
            | "web-dl"
            | "webrip"
            | "web-rip"
            | "bluray"
            | "blu-ray"
            | "bdrip"
            | "bdremux"
            | "uhdbluray"
            | "hdtv"
            | "dvdrip"
            | "hdrip"
            | "brrip"
            | "remux"
            | "proper"
            | "repack"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "h266"
            | "hevc"
            | "avc"
            | "av1"
            | "xvid"
            | "divx"
            | "vp9"
            | "mpeg2"
            | "mpeg4"
            | "vc1"
            | "8bit"
            | "10bit"
            | "12bit"
            | "hi10p"
            | "24fps"
            | "25fps"
            | "30fps"
            | "50fps"
            | "60fps"
            | "120fps"
    )
}

fn is_technical_word(value: &str) -> bool {
    let mut stack = [0_u8; 32];
    let mut owned = None;
    let normalized: &str = if value.len() <= stack.len() && !value.as_bytes().contains(&b' ') {
        let bytes = value.as_bytes();
        for (slot, &byte) in stack[..bytes.len()].iter_mut().zip(bytes) {
            *slot = byte.to_ascii_lowercase();
        }
        std::str::from_utf8(&stack[..bytes.len()]).unwrap_or(value)
    } else {
        owned
            .insert(value.to_ascii_lowercase().replace(' ', ""))
            .as_str()
    };
    if is_multi_part_marker(normalized)
        || is_audio_codec_word(normalized)
        || is_surround_channel_layout(normalized)
        || is_channel_suffix_token(normalized)
    {
        return true;
    }
    if normalized == "h"
        || normalized
            .chars()
            .all(|character| character.is_ascii_digit())
    {
        return normalized == "h"
            || normalized == "264"
            || normalized == "265"
            || normalized == "266";
    }
    matches!(
        normalized,
        "4k" | "8k"
            | "uhd"
            | "2160p"
            | "1440p"
            | "1080p"
            | "1080i"
            | "720p"
            | "720i"
            | "576p"
            | "576i"
            | "480p"
            | "480i"
            | "360p"
            | "hdr"
            | "hdr10"
            | "hdr10+"
            | "hdr10plus"
            | "dv"
            | "dovi"
            | "dolbyvision"
            | "hlg"
            | "sdr"
            | "web"
            | "dl"
            | "webdl"
            | "web-dl"
            | "webrip"
            | "web-rip"
            | "bluray"
            | "blu-ray"
            | "bdrip"
            | "bdremux"
            | "uhdbluray"
            | "hdtv"
            | "dvdrip"
            | "hdrip"
            | "brrip"
            | "remux"
            | "proper"
            | "repack"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "h266"
            | "hevc"
            | "avc"
            | "av1"
            | "xvid"
            | "divx"
            | "vp9"
            | "mpeg2"
            | "mpeg4"
            | "vc1"
            | "8bit"
            | "10bit"
            | "12bit"
            | "hi10p"
            | "24fps"
            | "25fps"
            | "30fps"
            | "50fps"
            | "60fps"
            | "120fps"
            | "chdweb"
            | "chd"
            | "chs"
            | "cht"
            | "eng"
            | "sub"
            | "subs"
            | "中字"
            | "简繁"
            | "国语"
            | "粤语"
            | "director"
            | "directors"
            | "director's"
            | "extended"
            | "cut"
            | "unrated"
            | "theatrical"
            | "ultimate"
            | "final"
            | "special"
            | "remastered"
    )
}

/// Splits a trailing part marker (`cd1`, `disc2`, `part3` ...) out of a version label
/// or file stem. Returns the label without the marker and the part number.
pub(crate) fn split_part_marker(value: &str) -> (String, Option<u32>) {
    let normalized = normalize_separators(value);
    let mut part = None;
    let mut rest = Vec::new();
    for word in normalized.split_whitespace() {
        let lowered = word.to_lowercase();
        let number = ["cd", "disc", "disk", "part"].iter().find_map(|prefix| {
            lowered
                .strip_prefix(prefix)
                .filter(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()))
                .and_then(|suffix| suffix.parse::<u32>().ok())
        });
        match number {
            Some(number) if part.is_none() => part = Some(number),
            _ => rest.push(word),
        }
    }
    (rest.join(" "), part)
}

fn is_multi_part_marker(value: &str) -> bool {
    ["cd", "disc", "disk", "part"].iter().any(|prefix| {
        value
            .strip_prefix(prefix)
            .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()))
    })
}

fn parse_edition_name(words: &[&str]) -> Option<String> {
    let lowered = words
        .iter()
        .map(|word| word.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if lowered
        .windows(2)
        .any(|window| matches!(window, [first, second] if (first == "director" || first == "directors" || first == "director's") && *second == "cut"))
    {
        return Some("Director's Cut".to_owned());
    }
    if lowered
        .windows(2)
        .any(|window| matches!(window, [first, second] if *first == "extended" && *second == "cut"))
    {
        return Some("Extended Cut".to_owned());
    }
    [
        ("unrated", "Unrated"),
        ("theatrical", "Theatrical"),
        ("ultimate", "Ultimate"),
        ("final", "Final"),
        ("special", "Special"),
        ("remastered", "Remastered"),
    ]
    .iter()
    .find_map(|(token, label)| {
        lowered
            .iter()
            .any(|word| word == token)
            .then_some((*label).to_owned())
    })
}

fn parse_quality_label(words: &[&str]) -> Option<String> {
    let resolution = words
        .iter()
        .find_map(|word| match word.to_ascii_lowercase().as_str() {
            "4k" | "uhd" => Some("4K".to_owned()),
            "2160p" | "1080p" | "720p" | "576p" | "480p" => Some(word.to_ascii_lowercase()),
            _ => None,
        });
    let dynamic_range = words
        .iter()
        .find_map(|word| match word.to_ascii_lowercase().as_str() {
            "hdr" | "hdr10" | "hdr10+" => Some("HDR"),
            "sdr" => Some("SDR"),
            _ => None,
        });
    match (resolution, dynamic_range) {
        (Some(resolution), Some(dynamic_range)) => Some(format!("{resolution} {dynamic_range}")),
        (Some(resolution), None) => Some(resolution),
        (None, Some(dynamic_range)) => Some(dynamic_range.to_owned()),
        (None, None) => None,
    }
}

fn strip_trailing_season_number(value: &str) -> Option<String> {
    let mut words = value.split_whitespace().collect::<Vec<_>>();
    let last = words.last().copied()?;
    if last.chars().all(|character| character.is_ascii_digit())
        && words.len() > 1
        && words[..words.len() - 1]
            .iter()
            .any(|word| word.chars().any(is_cjk))
    {
        words.pop();
        return Some(words.join(" "));
    }
    None
}

fn is_cjk(character: char) -> bool {
    matches!(
        character as u32,
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff
    )
}

#[cfg(test)]
mod tests {
    use super::{
        MediaKind, dedup_preserving_order, levenshtein, levenshtein_bounded, parse_media_name,
        parse_media_name_with_variant_suffix, similarity_percent, similarity_percent_at_least,
        split_part_marker, tokenize_media_words,
    };

    #[test]
    fn part_markers_are_split_out_of_version_labels() {
        assert_eq!(
            split_part_marker("有码 4K cd2"),
            ("有码 4K".to_owned(), Some(2))
        );
        assert_eq!(split_part_marker("Disc1"), (String::new(), Some(1)));
        assert_eq!(
            split_part_marker("Part 3 Cut"),
            ("Part 3 Cut".to_owned(), None)
        );
        assert_eq!(split_part_marker("cd"), ("cd".to_owned(), None));
        assert_eq!(split_part_marker("Extended"), ("Extended".to_owned(), None));
    }

    #[test]
    fn inferred_variant_suffixes_are_generic_and_only_applied_when_supplied() {
        for (filename, suffix, expected_title) in [
            ("ADN-610-C.mp4", "C", "ADN 610"),
            ("ADN-723-Alternate.mp4", "Alternate", "ADN 723"),
        ] {
            let parsed =
                parse_media_name_with_variant_suffix(filename, MediaKind::Movie, Some(suffix))
                    .expect("paired movie variant parses");

            assert_eq!(parsed.title, expected_title);
            assert_eq!(parsed.edition_name.as_deref(), Some(suffix));
        }

        let unpaired = parse_media_name("ADN-610-C.mp4", MediaKind::Movie)
            .expect("unpaired filename stays a movie");
        assert_eq!(unpaired.title, "ADN 610 C");
        assert_eq!(unpaired.edition_name, None);
    }

    #[test]
    fn shared_levenshtein_trims_prefix_suffix_and_prunes_by_bound() {
        let chars = |value: &str| value.chars().collect::<Vec<_>>();
        assert_eq!(levenshtein(&chars(""), &chars("")), 0);
        assert_eq!(levenshtein(&chars("matrix"), &chars("matrix")), 0);
        assert_eq!(levenshtein(&chars("kitten"), &chars("sitting")), 3);
        assert_eq!(
            levenshtein(&chars("prefix-abc-suffix"), &chars("prefix-axc-suffix")),
            1
        );
        assert_eq!(levenshtein(&chars("流浪地球"), &chars("流浪地球2")), 1);

        assert_eq!(
            levenshtein_bounded(&chars("kitten"), &chars("sitting"), 3),
            Some(3)
        );
        assert_eq!(
            levenshtein_bounded(&chars("kitten"), &chars("sitting"), 2),
            None
        );
        // O(1) length-difference pruning rejects distant lengths immediately.
        assert_eq!(
            levenshtein_bounded(&chars("short"), &chars("muchlongerstring"), 3),
            None
        );

        assert_eq!(similarity_percent("thematrix", "thematrix"), 100);
        assert_eq!(similarity_percent("thematrix", "thematrxx"), 89);
        assert_eq!(
            similarity_percent_at_least("thematrix", "thematrxx", 80),
            89
        );
        assert_eq!(similarity_percent_at_least("thematrix", "thematrxx", 90), 0);
        assert_eq!(similarity_percent_at_least("a", "abcdefghij", 70), 0);
    }

    #[test]
    fn single_pass_tokenizer_handles_chinese_markers_and_order_preserving_dedup() {
        assert_eq!(
            tokenize_media_words("剧名第3季第12集 1080p"),
            vec!["剧名", "第", "3", "季", "第", "12", "集", "1080p"]
        );
        let parsed = parse_media_name("三体第1季第02集.2023.1080p.WEB-DL.mkv", MediaKind::Episode)
            .expect("single-pass chinese episode parses");
        assert_eq!(parsed.title, "三体");
        assert_eq!(parsed.production_year, Some(2023));
        assert_eq!(parsed.season, Some(1));
        assert_eq!(parsed.episode, Some(2));
        assert_eq!(parsed.quality_label.as_deref(), Some("1080p"));

        assert_eq!(
            dedup_preserving_order(vec![
                "alpha".to_owned(),
                "beta".to_owned(),
                "alpha".to_owned(),
                "gamma".to_owned(),
                "beta".to_owned(),
            ]),
            vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()]
        );
    }

    #[test]
    fn hyphenated_catalog_codes_preserve_year_like_sequence_numbers() {
        for (filename, expected_title) in [
            ("SSIS-2024.mp4", "SSIS 2024"),
            ("ssis-2024.mp4", "ssis 2024"),
            ("HEYZO-2021-C.mkv", "HEYZO 2021 C"),
            ("200GANA-2024.mp4", "200GANA 2024"),
            ("FC2-PPV-2023.strm", "FC2 PPV 2023"),
        ] {
            let parsed = parse_media_name(filename, MediaKind::Movie)
                .expect("catalog code movie filename parses");
            assert_eq!(parsed.title, expected_title, "filename={filename}");
            assert_eq!(parsed.production_year, None, "filename={filename}");
        }

        // Regular movies with years keep their normal year extraction unchanged.
        for (filename, expected_title, expected_year) in [
            ("Dune-2021.mp4", "Dune", Some(2021)),
            ("Matrix (2021).mkv", "Matrix", Some(2021)),
            ("The.Batman.2022.1080p.mkv", "The Batman", Some(2022)),
            ("Blade-Runner-2049.mkv", "Blade Runner", Some(2049)),
        ] {
            let parsed =
                parse_media_name(filename, MediaKind::Movie).expect("normal movie filename parses");
            assert_eq!(parsed.title, expected_title, "filename={filename}");
            assert_eq!(parsed.production_year, expected_year, "filename={filename}");
        }
    }
}
