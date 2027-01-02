use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use sha1::{Digest, Sha1};

use crate::error::{HexError, Result};

/// Conservative filename byte cap matching Hexgate's `strmpath.MaxOutputNameBytes`.
pub const MAX_OUTPUT_NAME_BYTES: usize = 240;

pub fn normalize_cloud_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub fn join_cloud_path(base: &str, name: &str) -> String {
    let base = normalize_cloud_path(base);
    let name = name.trim().trim_matches('/');
    if name.is_empty() {
        return base;
    }
    if base == "/" {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

pub fn strip_path_prefix(cloud_path: &str, strip_levels: usize) -> String {
    let normalized = normalize_cloud_path(cloud_path);
    let segments: Vec<&str> = normalized
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if strip_levels >= segments.len() {
        segments.last().copied().unwrap_or_default().to_owned()
    } else {
        segments[strip_levels..].join("/")
    }
}

/// Compute the relative STRM output path matching Go's `pkg/strmpath.RelativeOutputPath`:
/// 1. Strip the normalized `task_root` prefix first (handling optional leading/trailing slashes).
/// 2. Strip leading `/` and then strip `strip_prefix` leading path levels (if enough segments exist).
pub fn relative_strm_path(file_path: &str, task_root: &str, strip_prefix: usize) -> String {
    let norm_file = normalize_cloud_path(file_path);
    let rel_file = norm_file.trim_start_matches('/');

    let norm_root = normalize_cloud_path(task_root);
    let clean_root = norm_root.trim_matches('/');

    let mut rel: &str = rel_file;
    if !clean_root.is_empty() {
        if rel == clean_root {
            rel = "";
        } else if let Some(rest) = rel.strip_prefix(clean_root)
            && let Some(after_slash) = rest.strip_prefix('/')
        {
            rel = after_slash;
        }
    }
    rel = rel.trim_start_matches('/');

    if strip_prefix > 0 && !rel.is_empty() {
        let parts: Vec<&str> = rel.splitn(strip_prefix + 1, '/').collect();
        if parts.len() > strip_prefix {
            rel = parts[strip_prefix];
        }
    }

    rel.to_owned()
}

/// Shorten a single filename or directory segment to at most `max_bytes` UTF-8 bytes,
/// appending `~<10-char lowercase SHA-1 hex>` and preserving the file extension when `preserve_ext`
/// is true — matching Go's `pkg/strmpath.shortenOutputName`.
pub fn shorten_output_name(name: &str, max_bytes: usize, preserve_ext: bool) -> String {
    if max_bytes == 0 || name.len() <= max_bytes {
        return name.to_owned();
    }

    let digest = Sha1::digest(name.as_bytes());
    let suffix = format!("~{}", hex::encode(&digest[..5]));

    let (stem, ext) = if preserve_ext {
        match split_file_ext(name) {
            Some((s, e)) if !e.is_empty() && e.len() + suffix.len() < max_bytes => (s, e),
            _ => (name, ""),
        }
    } else {
        (name, "")
    };

    let mut budget = max_bytes.saturating_sub(suffix.len() + ext.len());
    let final_ext = if budget < 1 {
        budget = max_bytes.saturating_sub(suffix.len());
        ""
    } else {
        ext
    };
    if budget < 1 {
        return truncate_utf8_bytes(&suffix, max_bytes);
    }

    format!(
        "{}{}{}",
        truncate_utf8_bytes(stem, budget),
        suffix,
        final_ext
    )
}

/// Shorten every segment of a slash-separated relative output path to [`MAX_OUTPUT_NAME_BYTES`],
/// preserving the extension on the final segment (matching Go's `pkg/strmpath.ShortenOutputRelPath`).
pub fn shorten_output_rel_path(rel_path: &str) -> String {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let slash_path = trimmed.replace('\\', "/");
    let parts: Vec<&str> = slash_path.split('/').collect();
    let last_idx = parts.len().saturating_sub(1);
    let shortened: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            if part.is_empty() {
                String::new()
            } else {
                shorten_output_name(part, MAX_OUTPUT_NAME_BYTES, i == last_idx)
            }
        })
        .collect();
    shortened.join("/")
}

/// Compute the expected relative `.strm` path for a cloud file (matching Go's
/// `pkg/strmpath.ExpectedStrmRelPath`).
pub fn expected_strm_rel_path(
    file_path: &str,
    task_root: &str,
    strip_prefix: usize,
) -> Result<String> {
    let rel_path = relative_strm_path(file_path, task_root, strip_prefix);
    if rel_path.is_empty() {
        return Ok(String::new());
    }
    let Some((stem_path, ext)) = split_path_ext(&rel_path) else {
        return Ok(String::new());
    };
    if ext.is_empty() {
        return Ok(String::new());
    }
    let raw_strm = format!("{stem_path}.strm");
    let shortened = shorten_output_rel_path(&raw_strm);
    let cleaned = clean_relative_slash_path(&shortened)?;
    Ok(cleaned)
}

fn split_file_ext(name: &str) -> Option<(&str, &str)> {
    let dot = name.rfind('.')?;
    // Match Go's filepath.Ext semantics (except bare trailing dot)
    if dot + 1 >= name.len() {
        return None;
    }
    Some((&name[..dot], &name[dot..]))
}

fn split_path_ext(rel_path: &str) -> Option<(&str, &str)> {
    let last_slash = rel_path.rfind('/').map(|i| i + 1).unwrap_or(0);
    let file_part = &rel_path[last_slash..];
    let dot_in_file = file_part.rfind('.')?;
    if dot_in_file + 1 >= file_part.len() {
        return None;
    }
    let dot = last_slash + dot_in_file;
    Some((&rel_path[..dot], &rel_path[dot..]))
}

fn clean_relative_slash_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HexError::InvalidInput("empty output path".into()));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(HexError::InvalidInput(format!(
            "refusing unsafe absolute output path: {raw}"
        )));
    }
    let normalized = trimmed.replace('\\', "/");
    let mut segs = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(HexError::InvalidInput(format!(
                "refusing unsafe parent traversal output path: {raw}"
            )));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Err(HexError::InvalidInput("empty output path".into()));
    }
    Ok(segs.join("/"))
}

pub fn extension_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default()
}

pub fn build_ext_set(exts: &[String]) -> HashSet<String> {
    exts.iter()
        .map(|e| {
            let trimmed = e.trim().to_ascii_lowercase();
            if trimmed.starts_with('.') {
                trimmed
            } else {
                format!(".{trimmed}")
            }
        })
        .filter(|e| e.len() > 1)
        .collect()
}

/// Safely join a relative cloud path onto an output root directory, preventing path traversal
/// and shortening overly long segments with a deterministic `~<sha1_10>` suffix while preserving
/// the `.strm` or metadata extension.
pub fn safe_output_path(
    root: &Path,
    relative_cloud_path: &str,
    replace_ext: Option<&str>,
) -> PathBuf {
    let mut out = root.to_path_buf();
    let rel = Path::new(relative_cloud_path);
    let components: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    if components.is_empty() {
        return out;
    }

    for seg in &components[..components.len() - 1] {
        out.push(shorten_output_name(seg, MAX_OUTPUT_NAME_BYTES, false));
    }

    let last = &components[components.len() - 1];
    let final_name = if let Some(new_ext) = replace_ext {
        let stem = Path::new(last)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(last);
        let suffix = if new_ext.starts_with('.') {
            new_ext.to_owned()
        } else {
            format!(".{new_ext}")
        };
        let combined = format!("{stem}{suffix}");
        shorten_output_name(&combined, MAX_OUTPUT_NAME_BYTES, true)
    } else {
        shorten_output_name(last, MAX_OUTPUT_NAME_BYTES, true)
    };

    out.push(final_name);
    out
}

pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_strips_paths() {
        assert_eq!(
            normalize_cloud_path("/Movies//2025/../Demo.mkv"),
            "/Movies/Demo.mkv"
        );
        assert_eq!(
            strip_path_prefix("/媒体库/电影/Demo.mkv", 1),
            "电影/Demo.mkv"
        );
        assert_eq!(strip_path_prefix("/媒体库/电影/Demo.mkv", 2), "Demo.mkv");
    }

    #[test]
    fn builds_safe_strm_output_path() {
        let out = safe_output_path(
            Path::new("/strm"),
            "../Movies/Inception (2010).mkv",
            Some(".strm"),
        );
        assert_eq!(out, PathBuf::from("/strm/Movies/Inception (2010).strm"));
    }

    #[test]
    fn relative_strm_path_strips_task_root_before_strip_prefix() {
        assert_eq!(
            relative_strm_path("Media/Shows/Season 1/Episode 01.mkv", "Media/Shows", 0),
            "Season 1/Episode 01.mkv"
        );
        assert_eq!(
            relative_strm_path(
                "/Media/Shows/Show/Season 1/Episode 01.mkv",
                "/Media/Shows/",
                1
            ),
            "Season 1/Episode 01.mkv"
        );
        assert_eq!(
            relative_strm_path("/Media/Shows/Episode 01.mkv", "/Media/Shows", 2),
            "Episode 01.mkv"
        );
        assert_eq!(
            expected_strm_rel_path("Media/Shows/Show/Season 1/Episode 01.mkv", "Media/Shows", 1)
                .unwrap(),
            "Season 1/Episode 01.strm"
        );
    }

    #[test]
    fn shortens_overlong_filenames_with_sha1_suffix_and_avoids_collisions() {
        let base_a = format!("{}A.mkv", "剧".repeat(200));
        let base_b = format!("{}B.mkv", "剧".repeat(200));

        let out_a = expected_strm_rel_path(&format!("root/{base_a}"), "root", 0).unwrap();
        let out_b = expected_strm_rel_path(&format!("root/{base_b}"), "root", 0).unwrap();

        assert!(out_a.len() <= MAX_OUTPUT_NAME_BYTES);
        assert!(out_b.len() <= MAX_OUTPUT_NAME_BYTES);
        assert!(out_a.ends_with(".strm"));
        assert!(out_b.ends_with(".strm"));
        assert_ne!(out_a, out_b, "SHA-1 suffix must prevent filename collision");

        // Verify exact ~<10 hex> suffix format right before .strm
        let before_ext = out_a.strip_suffix(".strm").unwrap();
        let tilde_pos = before_ext.rfind('~').expect("missing ~sha1 suffix");
        let hash_part = &before_ext[tilde_pos + 1..];
        assert_eq!(hash_part.len(), 10);
        assert!(hash_part.bytes().all(|b| b.is_ascii_hexdigit()));

        // safe_output_path must produce identical shortened leaf
        let safe_a = safe_output_path(Path::new("/strm"), &base_a, Some(".strm"));
        assert_eq!(safe_a, PathBuf::from(format!("/strm/{out_a}")));
    }
}
