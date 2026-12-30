#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StrmTargetKind {
    Empty,
    Url,
    Path,
    Smb,
    Ftp,
    Plugin,
    Unsupported,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StrmTarget {
    pub kind: StrmTargetKind,
    pub value: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StrmLocalPathError {
    Missing,
    Forbidden,
}

impl_display_error! {
    StrmLocalPathError {
        Self::Missing => "STRM local target is missing";
        Self::Forbidden => "STRM source file is outside the library root";
    }
}

pub async fn canonical_local_strm_target(
    root_path: &str,
    strm_relative_path: &str,
    target: &str,
) -> Result<std::path::PathBuf, StrmLocalPathError> {
    let root = tokio::fs::canonicalize(root_path)
        .await
        .map_err(|_| StrmLocalPathError::Missing)?;
    let strm_path = tokio::fs::canonicalize(root.join(strm_relative_path))
        .await
        .map_err(|_| StrmLocalPathError::Missing)?;
    if !strm_path.starts_with(&root) || strm_path == root {
        return Err(StrmLocalPathError::Forbidden);
    }
    let target_path = std::path::Path::new(target);
    let requested = if target_path.is_absolute() {
        target_path.to_owned()
    } else {
        strm_path
            .parent()
            .unwrap_or(root.as_path())
            .join(target_path)
    };
    let path = tokio::fs::canonicalize(requested)
        .await
        .map_err(|_| StrmLocalPathError::Missing)?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|_| StrmLocalPathError::Missing)?;
    if !metadata.is_file() {
        return Err(StrmLocalPathError::Missing);
    }
    Ok(path)
}

pub fn classify_strm_target(contents: &str) -> StrmTarget {
    let value = contents.lines().find_map(normalize_target_line);
    let Some(value) = value else {
        return StrmTarget {
            kind: StrmTargetKind::Empty,
            value: None,
        };
    };

    if is_http_url(&value) || has_scheme(&value, "lux") || has_scheme(&value, "hexgate") {
        return StrmTarget {
            kind: StrmTargetKind::Url,
            value: Some(encode_http_url_spaces(&value)),
        };
    }
    if has_scheme(&value, "smb") {
        return StrmTarget {
            kind: StrmTargetKind::Smb,
            value: Some(value),
        };
    }
    if has_scheme(&value, "ftp") {
        return StrmTarget {
            kind: StrmTargetKind::Ftp,
            value: Some(value),
        };
    }
    if has_scheme(&value, "lux-plugin") {
        let kind =
            if crate::application::plugin_protocol::parse_plugin_strm_target(&value).is_some() {
                StrmTargetKind::Plugin
            } else {
                StrmTargetKind::Unsupported
            };
        return StrmTarget {
            kind,
            value: Some(value),
        };
    }
    if let Some(local_path) = strip_file_uri(&value) {
        return StrmTarget {
            kind: StrmTargetKind::Path,
            value: Some(local_path),
        };
    }
    let kind = if is_path_target(&value) {
        StrmTargetKind::Path
    } else {
        StrmTargetKind::Unsupported
    };
    StrmTarget {
        kind,
        value: Some(value),
    }
}

fn normalize_target_line(line: &str) -> Option<String> {
    let line = line.trim().trim_start_matches('\u{feff}').trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    Some(line.to_owned())
}

fn encode_http_url_spaces(url: &str) -> String {
    if !url.contains(' ') {
        return url.to_owned();
    }
    url.replace(' ', "%20")
}

fn strip_file_uri(value: &str) -> Option<String> {
    if !has_scheme(value, "file") {
        return None;
    }
    let rest = &value["file://".len()..];
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    (!path.is_empty()).then(|| path.to_owned())
}

fn is_http_url(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn has_scheme(value: &str, scheme: &str) -> bool {
    let expected = format!("{scheme}://");
    value
        .as_bytes()
        .get(..expected.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(expected.as_bytes()))
}

fn is_path_target(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with('\\')
        || is_windows_drive_path(value)
        || !has_uri_scheme(value)
}

fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

fn has_uri_scheme(value: &str) -> bool {
    let Some((scheme, _)) = value.split_once(':') else {
        return false;
    };
    let mut characters = scheme.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
}

#[cfg(test)]
mod tests {
    use super::{StrmTargetKind, canonical_local_strm_target, classify_strm_target};

    #[test]
    fn classifies_http_paths_and_other_schemes() {
        assert_eq!(
            classify_strm_target(" HTTPS://media.example/video?id=7 "),
            super::StrmTarget {
                kind: StrmTargetKind::Url,
                value: Some("HTTPS://media.example/video?id=7".to_owned()),
            }
        );
        assert_eq!(
            classify_strm_target("/CloudNAS/media/movie.mp4"),
            super::StrmTarget {
                kind: StrmTargetKind::Path,
                value: Some("/CloudNAS/media/movie.mp4".to_owned()),
            }
        );
        assert_eq!(
            classify_strm_target("magnet:?xt=urn:btih:example"),
            super::StrmTarget {
                kind: StrmTargetKind::Unsupported,
                value: Some("magnet:?xt=urn:btih:example".to_owned()),
            }
        );
    }

    #[test]
    fn classifies_smb_and_ftp_uris_without_parsing_or_accessing_them() {
        assert_eq!(
            classify_strm_target("SMB://nas/media/movie.mkv"),
            super::StrmTarget {
                kind: StrmTargetKind::Smb,
                value: Some("SMB://nas/media/movie.mkv".to_owned()),
            }
        );
        assert_eq!(
            classify_strm_target("ftp://example.com/movie.mkv"),
            super::StrmTarget {
                kind: StrmTargetKind::Ftp,
                value: Some("ftp://example.com/movie.mkv".to_owned()),
            }
        );
        assert_eq!(
            classify_strm_target("lux-plugin://org.example.provider/item/42"),
            super::StrmTarget {
                kind: StrmTargetKind::Plugin,
                value: Some("lux-plugin://org.example.provider/item/42".to_owned()),
            }
        );
        assert_eq!(
            classify_strm_target("lux-plugin://org.example.provider/"),
            super::StrmTarget {
                kind: StrmTargetKind::Unsupported,
                value: Some("lux-plugin://org.example.provider/".to_owned()),
            }
        );
    }

    #[test]
    fn preserves_first_non_empty_line_and_handles_empty_content() {
        assert_eq!(
            classify_strm_target("\n \n media/movie (4K).mp4\nignored"),
            super::StrmTarget {
                kind: StrmTargetKind::Path,
                value: Some("media/movie (4K).mp4".to_owned()),
            }
        );
        assert_eq!(
            classify_strm_target("\u{feff}\n \n"),
            super::StrmTarget {
                kind: StrmTargetKind::Empty,
                value: None,
            }
        );
    }

    #[tokio::test]
    async fn resolves_relative_targets_and_allows_external_absolute_targets() {
        let temp_dir = tempfile::tempdir().expect("temporary directory should be available");
        let root = temp_dir.path().join("library");
        let nested = root.join("nested");
        tokio::fs::create_dir_all(&nested)
            .await
            .expect("nested directory should be created");
        tokio::fs::write(root.join("movie.mkv"), b"movie")
            .await
            .expect("media file should be created");
        tokio::fs::write(nested.join("movie.strm"), b"../movie.mkv")
            .await
            .expect("strm file should be created");

        let resolved = canonical_local_strm_target(
            root.to_str().expect("root should be utf8"),
            "nested/movie.strm",
            "../movie.mkv",
        )
        .await;
        assert_eq!(
            resolved.expect("relative target should resolve"),
            root.join("movie.mkv")
                .canonicalize()
                .expect("path should canonicalize")
        );

        let outside = temp_dir.path().join("outside.mkv");
        tokio::fs::write(&outside, b"outside")
            .await
            .expect("outside file should be created");
        let outside_target = canonical_local_strm_target(
            root.to_str().expect("root should be utf8"),
            "nested/movie.strm",
            outside.to_str().expect("outside path should be utf8"),
        )
        .await;
        assert_eq!(
            outside_target.expect("external absolute target should resolve"),
            outside.canonicalize().expect("path should canonicalize")
        );

        tokio::fs::write(
            temp_dir.path().join("outside.strm"),
            outside.to_string_lossy().as_bytes(),
        )
        .await
        .expect("external strm file should be created");
        assert_eq!(
            canonical_local_strm_target(
                root.to_str().expect("root should be utf8"),
                "../outside.strm",
                outside.to_str().expect("outside path should be utf8"),
            )
            .await,
            Err(super::StrmLocalPathError::Forbidden)
        );
    }

    #[test]
    fn skips_m3u_and_kodi_comment_lines_and_encodes_url_spaces_and_file_uris() {
        let target = classify_strm_target(
            "\u{feff}#EXTM3U\n#KODIPROP:inputstream=inputstream.adaptive\n#EXTVLCOPT:http-user-agent=Test\nhttps://media.example/My Movie 2026.mkv\n",
        );
        assert_eq!(target.kind, StrmTargetKind::Url);
        assert_eq!(
            target.value.as_deref(),
            Some("https://media.example/My%20Movie%202026.mkv")
        );

        let file_target = classify_strm_target("file:///mnt/media/movie.mkv");
        assert_eq!(file_target.kind, StrmTargetKind::Path);
        assert_eq!(file_target.value.as_deref(), Some("/mnt/media/movie.mkv"));

        let lux_target =
            classify_strm_target("lux://strm/api/302?pickcode=pc123&path=Movies%2FDune.mkv");
        assert_eq!(lux_target.kind, StrmTargetKind::Url);
        assert_eq!(
            lux_target.value.as_deref(),
            Some("lux://strm/api/302?pickcode=pc123&path=Movies%2FDune.mkv")
        );

        let legacy_hexgate_target =
            classify_strm_target("hexgate://strm/api/302?pickcode=pc123&path=Movies%2FDune.mkv");
        assert_eq!(legacy_hexgate_target.kind, StrmTargetKind::Url);
    }
}
