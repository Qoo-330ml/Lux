use std::path::Path;

/// Canonical image formats accepted by Lux upload, scraper download, and cover pipelines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SupportedImageFormat {
    Jpeg,
    Png,
    Webp,
}

impl SupportedImageFormat {
    /// Parses an HTTP `Content-Type` header value (ignoring optional parameters like `; charset=...`).
    pub fn from_content_type(value: &str) -> Option<Self> {
        match value
            .split(';')
            .next()?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "image/jpeg" | "image/jpg" => Some(Self::Jpeg),
            "image/png" => Some(Self::Png),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }

    /// Sniffs the image format from leading magic bytes.
    pub fn sniff_magic(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Self::Jpeg)
        } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
            Some(Self::Webp)
        } else {
            None
        }
    }

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    pub fn matches_path(self, path: &Path) -> bool {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| match self {
                Self::Jpeg => matches!(extension.to_ascii_lowercase().as_str(), "jpg" | "jpeg"),
                Self::Png => extension.eq_ignore_ascii_case("png"),
                Self::Webp => extension.eq_ignore_ascii_case("webp"),
            })
    }

    /// Validates that `bytes` match this format's container framing markers.
    pub fn is_valid_payload(self, bytes: &[u8]) -> bool {
        match self {
            Self::Jpeg => {
                bytes.len() >= 4
                    && bytes.starts_with(&[0xff, 0xd8, 0xff])
                    && bytes.ends_with(&[0xff, 0xd9])
            }
            Self::Png => {
                bytes.len() >= 24
                    && bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
                    && bytes.windows(4).any(|chunk| chunk == b"IEND")
            }
            Self::Webp => {
                bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::SupportedImageFormat;

    #[test]
    fn parses_content_type_and_sniffs_magic_bytes() {
        assert_eq!(
            SupportedImageFormat::from_content_type("image/jpeg; charset=binary"),
            Some(SupportedImageFormat::Jpeg)
        );
        assert_eq!(
            SupportedImageFormat::from_content_type("IMAGE/JPG"),
            Some(SupportedImageFormat::Jpeg)
        );
        assert_eq!(
            SupportedImageFormat::from_content_type("image/png"),
            Some(SupportedImageFormat::Png)
        );
        assert_eq!(
            SupportedImageFormat::from_content_type("image/webp"),
            Some(SupportedImageFormat::Webp)
        );
        assert_eq!(SupportedImageFormat::from_content_type("image/gif"), None);

        assert_eq!(
            SupportedImageFormat::sniff_magic(&[0xff, 0xd8, 0xff, 0xe0]),
            Some(SupportedImageFormat::Jpeg)
        );
        assert_eq!(
            SupportedImageFormat::sniff_magic(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
            Some(SupportedImageFormat::Png)
        );
        assert_eq!(
            SupportedImageFormat::sniff_magic(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(SupportedImageFormat::Webp)
        );
        assert_eq!(SupportedImageFormat::sniff_magic(b"not-an-image"), None);
    }

    #[test]
    fn validates_payload_framing_and_extensions() {
        assert!(SupportedImageFormat::Jpeg.is_valid_payload(&[0xff, 0xd8, 0xff, 0xd9]));
        assert!(!SupportedImageFormat::Jpeg.is_valid_payload(&[0xff, 0xd8, 0xff, 0x00]));
        assert!(SupportedImageFormat::Webp.is_valid_payload(b"RIFF1234WEBP"));
        assert!(!SupportedImageFormat::Webp.is_valid_payload(b"RIFF1234AVI "));
        assert!(SupportedImageFormat::Jpeg.matches_path(Path::new("poster.JPEG")));
        assert!(!SupportedImageFormat::Png.matches_path(Path::new("poster.jpg")));
    }
}
