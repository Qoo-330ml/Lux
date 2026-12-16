//! Structural validation and entry-level inspection of Bilibili/Dandanplay
//! danmaku XML sidecars.
//!
//! Implementation lives in `lux_plugin_protocol::danmaku_xml` so both the host server and plugin
//! SDK/CLI share one single source of truth; the shared Web/Rust test vectors remain pinned here.

pub use lux_plugin_protocol::danmaku_xml::{
    DanmakuXmlError, DanmakuXmlStats, MAX_DANMAKU_COLOR, MAX_DANMAKU_FONT_SIZE, MAX_DANMAKU_MODE,
    MAX_DANMAKU_TEXT_CHARS, MAX_DANMAKU_TIME_SECONDS, MAX_DANMAKU_XML_BYTES, MIN_DANMAKU_FONT_SIZE,
    MIN_DANMAKU_MODE, ParsedDanmakuDocument, inspect_danmaku_xml, parse_danmaku_document,
    validate_danmaku_xml, validate_danmaku_xml_file,
};

#[cfg(test)]
use lux_plugin_protocol::danmaku_xml::inspect_danmaku_xml_reader;

#[cfg(test)]
mod tests {
    use super::{
        DanmakuXmlError, MAX_DANMAKU_XML_BYTES, inspect_danmaku_xml, validate_danmaku_xml,
    };

    const SHARED_VECTORS: &str =
        include_str!("../../../tests/fixtures/danmaku/validity-vectors.json");

    #[test]
    fn shared_validity_vectors_match_the_web_parser() {
        let vectors: serde_json::Value =
            serde_json::from_str(SHARED_VECTORS).expect("validity vectors are valid JSON");
        let vectors = vectors["vectors"]
            .as_array()
            .expect("validity vectors expose a vectors array");
        assert!(!vectors.is_empty());
        for vector in vectors {
            let name = vector["name"].as_str().expect("vector name");
            let xml = vector["xml"].as_str().expect("vector xml");
            let expected_valid = vector["valid"].as_u64().expect("vector valid") as usize;
            let expected_dropped = vector["dropped"].as_u64().expect("vector dropped") as usize;
            assert_eq!(
                inspect_danmaku_xml(xml.as_bytes()),
                Ok(super::DanmakuXmlStats {
                    valid_entries: expected_valid,
                    dropped_entries: expected_dropped,
                }),
                "vector {name}"
            );
            assert_eq!(
                validate_danmaku_xml(xml.as_bytes()).is_ok(),
                expected_valid > 0,
                "vector {name}"
            );
        }
    }

    #[test]
    fn counts_valid_and_dropped_entries_instead_of_failing_the_file() {
        let xml = br#"<i>
            <d p="1,1,25,16777215,0,0,0,0">ok</d>
            <d p="1,7,25,16777215,0,0,0,0">advanced</d>
            <d p="1,1,25,16777215,0,0,0,0">ok too</d>
        </i>"#;
        assert_eq!(
            inspect_danmaku_xml(xml),
            Ok(super::DanmakuXmlStats {
                valid_entries: 2,
                dropped_entries: 1,
            })
        );
        assert!(validate_danmaku_xml(xml).is_ok());
    }

    #[test]
    fn rejects_structurally_invalid_documents() {
        assert_eq!(inspect_danmaku_xml(b""), Err(DanmakuXmlError::Empty));
        assert_eq!(
            inspect_danmaku_xml(&vec![b'x'; MAX_DANMAKU_XML_BYTES + 1]),
            Err(DanmakuXmlError::TooLarge)
        );
        assert_eq!(
            inspect_danmaku_xml(b"<html>not danmaku</html>"),
            Err(DanmakuXmlError::InvalidRoot)
        );
        assert!(matches!(
            inspect_danmaku_xml(b"<i><d p=\"1,1,25,0\">x"),
            Err(DanmakuXmlError::InvalidXml(_))
        ));
        assert!(matches!(
            inspect_danmaku_xml(
                b"<?xml version=\"1.0\"?><!DOCTYPE i [<!ENTITY x \"y\">]><i><d p=\"1,1,25,0\">x</d></i>"
            ),
            Err(DanmakuXmlError::InvalidXml(_))
        ));
    }

    #[test]
    fn a_file_without_any_valid_entry_is_invalid() {
        let all_dirty = br#"<i><d p="1,7,25,0">advanced</d><d p="1,1,25,0"></d></i>"#;
        assert_eq!(
            inspect_danmaku_xml(all_dirty),
            Err(DanmakuXmlError::MissingDanmaku)
        );
        assert_eq!(
            inspect_danmaku_xml(b"<i><chatserver>chat.bilibili.com</chatserver></i>"),
            Err(DanmakuXmlError::MissingDanmaku)
        );
        assert_eq!(
            inspect_danmaku_xml(b"<i></i>"),
            Err(DanmakuXmlError::MissingDanmaku)
        );
    }

    #[test]
    fn entry_rules_are_applied_field_by_field() {
        let cases: &[(&str, usize)] = &[
            (r#"<d p="1,1,25,16777215,0,0,0,0">ok</d>"#, 1),
            (r#"<d p="1,1,25,16777215">ok</d>"#, 1),
            (r#"<d p="1,1,25">ok</d>"#, 0),
            (r#"<d p="1,7,25,16777215">adv</d>"#, 0),
            (r#"<d p="1,8,25,16777215">code</d>"#, 0),
            (r#"<d p="1,0,25,16777215">none</d>"#, 0),
            (r#"<d p="1,1,1,16777215">small</d>"#, 1),
            (r#"<d p="1,1,999,16777215">large</d>"#, 1),
            (r#"<d p="1,1,NaN,16777215">nan</d>"#, 0),
            (r#"<d p="-1,1,25,16777215">negative</d>"#, 0),
            (r#"<d p="86400,1,25,16777215">max</d>"#, 1),
            (r#"<d p="86401,1,25,16777215">too late</d>"#, 0),
            (r#"<d p="1,1,25,16777216">color</d>"#, 0),
            (r#"<d p="1,1,25,-1">color</d>"#, 0),
            (r#"<d p="1,1,25,12.5">color</d>"#, 0),
            (r#"<d p="1,1,25,16777215"> </d>"#, 0),
            (r#"<d p="1,1,25,16777215">&#1;</d>"#, 0),
            (r#"<d p="1,1,25,16777215">&amp;ok</d>"#, 1),
        ];
        for (entry, expected) in cases {
            let xml = format!("<i>{entry}</i>");
            let stats = inspect_danmaku_xml(xml.as_bytes()).unwrap_or(super::DanmakuXmlStats {
                valid_entries: 0,
                dropped_entries: 1,
            });
            assert_eq!(stats.valid_entries, *expected, "entry {entry}");
        }
    }

    #[test]
    fn text_longer_than_two_hundred_code_points_is_dropped() {
        let ok = "弹".repeat(200);
        let too_long = "弹".repeat(201);
        let xml = format!(
            "<i><d p=\"1,1,25,16777215\">{ok}</d><d p=\"1,1,25,16777215\">{too_long}</d></i>"
        );
        assert_eq!(
            inspect_danmaku_xml(xml.as_bytes()),
            Ok(super::DanmakuXmlStats {
                valid_entries: 1,
                dropped_entries: 1,
            })
        );
    }

    #[test]
    fn streaming_reader_validation_matches_slice_across_small_chunks() {
        let vectors: serde_json::Value =
            serde_json::from_str(SHARED_VECTORS).expect("validity vectors are valid JSON");
        for vector in vectors["vectors"].as_array().expect("vectors array") {
            let xml = vector["xml"].as_str().expect("vector xml");
            let expected = inspect_danmaku_xml(xml.as_bytes());
            let chunked = super::inspect_danmaku_xml_reader(std::io::BufReader::with_capacity(
                7,
                std::io::Cursor::new(xml.as_bytes()),
            ));
            assert_eq!(chunked, expected);
        }
        assert_eq!(
            super::inspect_danmaku_xml_reader(std::io::Cursor::new(b"".as_slice())),
            Err(DanmakuXmlError::Empty)
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let file_path = dir.path().join("sample.xml");
        std::fs::write(&file_path, br#"<i><d p="1,1,25,16777215">ok</d></i>"#).expect("write");
        assert!(super::validate_danmaku_xml_file(&file_path).is_ok());
    }
}
