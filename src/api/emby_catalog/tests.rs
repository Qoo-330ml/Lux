use super::*;

#[cfg(test)]
mod page_params_tests {
    use super::{
        EMBY_MAX_PAGE_LIMIT, EmbyItemsQuery, EmbyPersonsQuery, emby_catalog_items_page_params,
        emby_page_params, emby_person_page_params, emby_show_episode_page_params,
    };
    use axum::http::StatusCode;

    #[test]
    fn episode_pages_default_to_the_global_cap() {
        let query = EmbyItemsQuery::default();
        assert_eq!(
            emby_show_episode_page_params(&query),
            Ok((0, EMBY_MAX_PAGE_LIMIT))
        );
        let too_large = EmbyItemsQuery {
            limit: Some(EMBY_MAX_PAGE_LIMIT + 1),
            ..EmbyItemsQuery::default()
        };
        assert_eq!(
            emby_show_episode_page_params(&too_large),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    #[test]
    fn zero_limit_is_count_only_or_the_endpoint_default_everywhere() {
        let count_only = EmbyItemsQuery {
            limit: Some(0),
            enable_total_record_count: Some(true),
            ..EmbyItemsQuery::default()
        };
        assert_eq!(emby_page_params(&count_only), Ok((0, 0)));
        assert_eq!(emby_catalog_items_page_params(&count_only), Ok((0, 0)));

        let zero = EmbyItemsQuery {
            limit: Some(0),
            ..EmbyItemsQuery::default()
        };
        assert_eq!(emby_page_params(&zero), Ok((0, 50)));
        assert_eq!(
            emby_catalog_items_page_params(&zero),
            Ok((0, 50)),
            "catalog items must agree with the shared page contract"
        );
        assert_eq!(
            emby_show_episode_page_params(&zero),
            Ok((0, EMBY_MAX_PAGE_LIMIT))
        );
    }

    #[test]
    fn person_pages_are_capped_like_every_other_list() {
        let query = EmbyPersonsQuery {
            limit: Some(EMBY_MAX_PAGE_LIMIT + 1),
            ..EmbyPersonsQuery::default()
        };
        assert_eq!(
            emby_person_page_params(&query),
            Err(StatusCode::BAD_REQUEST)
        );
        let zero = EmbyPersonsQuery {
            limit: Some(0),
            ..EmbyPersonsQuery::default()
        };
        assert_eq!(emby_person_page_params(&zero), Ok((0, 50)));
        let allowed = EmbyPersonsQuery {
            limit: Some(EMBY_MAX_PAGE_LIMIT),
            ..EmbyPersonsQuery::default()
        };
        assert_eq!(
            emby_person_page_params(&allowed),
            Ok((0, EMBY_MAX_PAGE_LIMIT))
        );
    }
}

#[cfg(test)]
mod dto_tests {
    use std::collections::BTreeMap;

    use axum::http::StatusCode;
    use serde_json::json;

    use super::{
        EmbyItemsQuery, catalog_filter_from_emby, catalog_filter_from_values,
        emby_media_source_json_with_resolver, emby_media_stream_json, emby_media_type,
        emby_page_params, emby_playback_container_name, emby_safe_media_source_path,
    };

    use crate::application::catalog::{CatalogItem, CatalogSort, CatalogSource, CatalogStream};

    /// Yamby's home screen asks for a library's newest items as
    /// `Items/Latest?EnableImageTypes=…&Fields=…&GroupItems=true&MediaTypes=Video&Limit=16&ParentId=…`
    /// (Reqable capture, Yamby 2.0.5.5). `emby_user_latest` fills in `Movie,Series` for a library
    /// scope and forces the `DateCreated` descending order, so this mapping is the whole request as
    /// far as the catalog query is concerned.
    #[test]
    fn latest_request_maps_to_movies_and_series_sorted_by_date_created() {
        let filter = catalog_filter_from_values(
            Some("Movie,Series"),
            None,
            None,
            None,
            Some("DateCreated"),
            Some("Descending"),
            false,
        );

        assert_eq!(filter.item_types, ["MOVIE", "SERIES"]);
        assert_eq!(filter.sort_by, CatalogSort::DateCreated);
        assert!(filter.descending);
        assert!(
            filter.excluded_item_types.is_empty()
                && filter.item_ids.is_none()
                && filter.years.is_empty()
                && filter.genre_keys.is_empty()
                && filter.studio_keys.is_empty()
                && filter.is_played.is_none()
                && filter.is_favorite.is_none(),
            "the Latest request carries no further restriction the read-model sort has to reject"
        );
    }

    fn catalog_source(quality_label: Option<&str>, streams: Vec<CatalogStream>) -> CatalogSource {
        CatalogSource {
            id: "source-1".to_owned(),
            source_kind: "LOCAL_FILE".to_owned(),
            file_name: Some("Show.S01E02.mkv".to_owned()),
            container: Some("mkv".to_owned()),
            size: Some(1),
            external_url: None,
            edition_name: None,
            quality_label: quality_label.map(str::to_owned),
            bitrate: Some(1),
            duration_ticks: Some(1),
            is_default: true,
            probe_status: "READY".to_owned(),
            streams,
            chapters: Vec::new(),
        }
    }

    fn stream(
        stream_type: &str,
        codec: Option<&str>,
        language: Option<&str>,
        title: Option<&str>,
        details: BTreeMap<String, serde_json::Value>,
    ) -> CatalogStream {
        CatalogStream {
            index: 0,
            stream_type: stream_type.to_owned(),
            codec: codec.map(str::to_owned),
            language: language.map(str::to_owned),
            title: title.map(str::to_owned),
            is_external: false,
            is_default: true,
            is_forced: false,
            details,
        }
    }

    fn source_stream_json(source: &CatalogSource) -> serde_json::Value {
        let json = emby_media_source_json_with_resolver("item-1", source, true, false);
        json["MediaStreams"][0].clone()
    }

    #[test]
    fn languages_are_reported_with_iso639_2_codes() {
        assert_eq!(super::emby_language_code(Some("en")), "eng");
        assert_eq!(super::emby_language_code(Some("ENG")), "eng");
        assert_eq!(super::emby_language_code(Some("zho")), "chi");
        assert_eq!(super::emby_language_code(Some("de")), "deu");
        assert_eq!(super::emby_language_code(Some("und")), "und");
        assert_eq!(super::emby_language_code(None), "und");
        assert_eq!(super::emby_language_code(Some("  ")), "und");
        assert_eq!(super::emby_language_code(Some("tlh")), "tlh");
    }

    #[test]
    fn chinese_variant_languages_share_the_chi_code_with_distinct_display_names() {
        for alias in [
            "chi", "zh", "zho", "chs", "cht", "zh-CN", "zh-TW", "zh-HK", "zh-Hans", "zh-Hant",
            "cmn", "yue",
        ] {
            assert_eq!(
                super::emby_language_code(Some(alias)),
                "chi",
                "language code for {alias}"
            );
        }
        assert_eq!(
            super::emby_language_display(Some("zh-CN")),
            Some("中文（简体）".to_owned())
        );
        assert_eq!(
            super::emby_language_display(Some("chs")),
            Some("中文（简体）".to_owned())
        );
        assert_eq!(
            super::emby_language_display(Some("zh-Hant")),
            Some("中文（繁体）".to_owned())
        );
        assert_eq!(
            super::emby_language_display(Some("yue")),
            Some("粤语".to_owned())
        );
        assert_eq!(
            super::emby_language_display(Some("chi")),
            Some("Chinese".to_owned())
        );
    }

    #[test]
    fn additional_european_language_codes_are_normalized() {
        for (alias, code, name) in [
            ("fi", "fin", "Finnish"),
            ("swe", "swe", "Swedish"),
            ("dan", "dan", "Danish"),
            ("ell", "ell", "Greek"),
            ("gre", "ell", "Greek"),
            ("heb", "heb", "Hebrew"),
            ("hu", "hun", "Hungarian"),
            ("cze", "ces", "Czech"),
            ("rum", "ron", "Romanian"),
            ("ukr", "ukr", "Ukrainian"),
            ("nob", "nor", "Norwegian"),
            ("hrv", "hrv", "Croatian"),
            ("may", "msa", "Malay"),
            ("fil", "fil", "Filipino"),
            ("slo", "slk", "Slovak"),
        ] {
            assert_eq!(
                super::emby_language_code(Some(alias)),
                code,
                "language code for {alias}"
            );
            assert_eq!(
                super::emby_language_display(Some(alias)),
                Some(name.to_owned()),
                "display name for {alias}"
            );
        }
    }

    #[test]
    fn media_streams_report_a_display_language() {
        let stream = CatalogStream {
            index: 1,
            stream_type: "AUDIO".to_owned(),
            codec: Some("aac".to_owned()),
            language: Some("zh-cn".to_owned()),
            title: None,
            is_external: false,
            is_default: true,
            is_forced: false,
            details: BTreeMap::new(),
        };
        assert_eq!(
            emby_media_stream_json(&stream)["DisplayLanguage"],
            "中文（简体）"
        );

        let probed = CatalogStream {
            details: BTreeMap::from([("DisplayLanguage".to_owned(), json!("Chinese Simplified"))]),
            ..stream.clone()
        };
        assert_eq!(
            emby_media_stream_json(&probed)["DisplayLanguage"],
            "Chinese Simplified"
        );

        let undetermined = CatalogStream {
            language: Some("und".to_owned()),
            details: BTreeMap::new(),
            ..stream.clone()
        };
        assert!(
            emby_media_stream_json(&undetermined)
                .get("DisplayLanguage")
                .is_none()
        );
    }

    #[test]
    fn video_range_values_are_normalized_to_the_emby_vocabulary() {
        assert_eq!(super::emby_video_range("HDR 10"), "HDR10");
        assert_eq!(super::emby_video_range("hdr10"), "HDR10");
        assert_eq!(super::emby_video_range("HDR10+"), "HDR10+");
        assert_eq!(super::emby_video_range("HDR 10+"), "HDR10+");
        assert_eq!(super::emby_video_range("Dolby Vision"), "Dolby Vision");
        assert_eq!(super::emby_video_range("dolbyvision"), "Dolby Vision");
        assert_eq!(super::emby_video_range("hlg"), "HLG");
        assert_eq!(super::emby_video_range("SDR"), "SDR");
        // Unrecognised values stay verbatim instead of being guessed.
        assert_eq!(super::emby_video_range("HDR"), "HDR");
        assert_eq!(super::emby_video_range("HDR12"), "HDR12");
    }

    #[test]
    fn media_streams_report_the_normalized_video_range() {
        let stream = CatalogStream {
            index: 0,
            stream_type: "VIDEO".to_owned(),
            codec: Some("hevc".to_owned()),
            language: None,
            title: None,
            is_external: false,
            is_default: true,
            is_forced: false,
            details: BTreeMap::from([("VideoRange".to_owned(), json!("HDR 10"))]),
        };

        assert_eq!(emby_media_stream_json(&stream)["VideoRange"], "HDR10");
    }

    #[test]
    fn video_display_title_describes_quality_codec_range_and_bit_depth() {
        let source = catalog_source(
            Some("2160p"),
            vec![stream(
                "VIDEO",
                Some("hevc"),
                None,
                None,
                BTreeMap::from([
                    ("VideoRange".to_owned(), json!("HDR 10")),
                    ("BitDepth".to_owned(), json!(10)),
                ]),
            )],
        );

        let json = source_stream_json(&source);

        assert_eq!(json["DisplayTitle"], "2160p HEVC HDR10 10bit");
        assert_eq!(json["Title"], "HEVC HDR10 10bit");
        assert_eq!(json["VideoRange"], "HDR10");
    }

    #[test]
    fn video_display_title_omits_missing_parts_without_extra_spaces() {
        let source = catalog_source(
            Some("1080p"),
            vec![stream("VIDEO", Some("h264"), None, None, BTreeMap::new())],
        );

        assert_eq!(source_stream_json(&source)["DisplayTitle"], "1080p H264");
    }

    #[test]
    fn video_display_title_falls_back_to_the_probed_title_for_old_rows() {
        let json = emby_media_stream_json(&stream(
            "VIDEO",
            None,
            None,
            Some("4K HDR 10 HEVC"),
            BTreeMap::new(),
        ));

        assert_eq!(json["DisplayTitle"], "4K HDR 10 HEVC");
        assert_eq!(json["Title"], "4K HDR 10 HEVC");
    }

    #[test]
    fn video_display_title_does_not_repeat_the_quality_label() {
        let source = catalog_source(
            Some("1080p"),
            vec![stream(
                "VIDEO",
                None,
                None,
                Some("1080p H264"),
                BTreeMap::new(),
            )],
        );

        assert_eq!(source_stream_json(&source)["DisplayTitle"], "1080p H264");
    }

    fn subtitle_stream(index: i64, codec: Option<&str>, is_external: bool) -> CatalogStream {
        CatalogStream {
            index,
            stream_type: "SUBTITLE".to_owned(),
            codec: codec.map(str::to_owned),
            language: Some("chi".to_owned()),
            title: None,
            is_external,
            is_default: false,
            is_forced: false,
            details: BTreeMap::new(),
        }
    }

    fn subtitle_json(stream: CatalogStream) -> serde_json::Value {
        let source = catalog_source(None, vec![stream]);
        emby_media_source_json_with_resolver("item-1", &source, true, false)["MediaStreams"][0]
            .clone()
    }

    #[test]
    fn external_subtitles_advertise_an_external_delivery_url() {
        for (codec, extension) in [
            ("srt", "srt"),
            ("subrip", "srt"),
            ("ass", "ass"),
            ("ssa", "ass"),
            ("webvtt", "vtt"),
            ("vtt", "vtt"),
        ] {
            let json = subtitle_json(subtitle_stream(3, Some(codec), true));
            assert_eq!(json["DeliveryMethod"], "External", "{codec}");
            assert_eq!(json["SubtitleLocationType"], "ExternalFile", "{codec}");
            assert_eq!(json["IsExternalUrl"], false, "{codec}");
            assert_eq!(
                json["DeliveryUrl"],
                format!("/Videos/item-1/source-1/Subtitles/3/Stream.{extension}"),
                "{codec}"
            );
        }
    }

    #[test]
    fn external_subtitle_with_an_unknown_codec_uses_the_extensionless_route() {
        let json = subtitle_json(subtitle_stream(2, Some("weird/codec"), true));
        assert_eq!(
            json["DeliveryUrl"],
            "/Videos/item-1/source-1/Subtitles/2/Stream"
        );
        let json = subtitle_json(subtitle_stream(2, None, true));
        assert_eq!(
            json["DeliveryUrl"],
            "/Videos/item-1/source-1/Subtitles/2/Stream"
        );
    }

    #[test]
    fn embedded_subtitles_stay_inside_the_container_without_a_delivery_url() {
        let json = subtitle_json(subtitle_stream(4, Some("subrip"), false));
        assert_eq!(json["DeliveryMethod"], "Embed");
        assert_eq!(json["SubtitleLocationType"], "InternalStream");
        assert_eq!(json["IsExternalUrl"], false);
        assert!(json.get("DeliveryUrl").is_none());
    }

    #[test]
    fn non_subtitle_streams_carry_no_delivery_fields() {
        let source = catalog_source(
            Some("1080p"),
            vec![
                stream("VIDEO", Some("h264"), None, None, BTreeMap::new()),
                stream("AUDIO", Some("aac"), Some("eng"), None, BTreeMap::new()),
            ],
        );
        let json = emby_media_source_json_with_resolver("item-1", &source, true, false);
        for index in 0..2 {
            let stream = &json["MediaStreams"][index];
            for key in [
                "DeliveryMethod",
                "DeliveryUrl",
                "IsExternalUrl",
                "SubtitleLocationType",
            ] {
                assert!(stream.get(key).is_none(), "{index} {key}");
            }
        }
    }

    #[test]
    fn strm_media_source_ids_are_32_hex_so_external_proxies_can_parse_them() {
        let mut source = catalog_source(None, Vec::new());
        source.id = "0195f0a2-7c3b-7d21-9e44-0a1b2c3d4e5f".to_owned();
        source.source_kind = "STRM_URL".to_owned();
        source.external_url = Some("http://example.invalid/115/url/movie.mkv".to_owned());
        let json = emby_media_source_json_with_resolver("item-1", &source, false, false);
        let public_id = json["Id"].as_str().unwrap_or("");
        assert_eq!(public_id.len(), 32, "{public_id}");
        assert!(
            public_id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{public_id}"
        );
        assert_eq!(super::emby_internal_source_id(public_id), source.id);
    }

    #[test]
    fn local_media_source_ids_stay_internal_uuids() {
        let mut source = catalog_source(None, Vec::new());
        source.id = "0195f0a2-7c3b-7d21-9e44-0a1b2c3d4e5f".to_owned();
        let json = emby_media_source_json_with_resolver("item-1", &source, false, false);
        assert_eq!(json["Id"], source.id);
    }

    #[test]
    fn local_media_source_emits_non_null_synthetic_path_and_preserves_strm_target() {
        let local = catalog_source(None, Vec::new());
        let local_json = emby_media_source_json_with_resolver("item-1", &local, false, false);
        assert_eq!(local_json["Path"], "/media/item-1/Show.S01E02.mkv");

        let mut nested_name = catalog_source(None, Vec::new());
        nested_name.file_name = Some("/secret/host/dir/Episode 01.mp4".to_owned());
        let nested_json =
            emby_media_source_json_with_resolver("item-1", &nested_name, false, false);
        assert_eq!(nested_json["Path"], "/media/item-1/Episode 01.mp4");

        let mut without_file_name = catalog_source(Some("1080p"), Vec::new());
        without_file_name.file_name = None;
        without_file_name.container = Some("matroska".to_owned());
        let fallback_json =
            emby_media_source_json_with_resolver("item-1", &without_file_name, false, false);
        assert_eq!(fallback_json["Path"], "/media/item-1/1080p.mkv");

        let mut strm = catalog_source(None, Vec::new());
        strm.source_kind = "STRM_URL".to_owned();
        strm.external_url = Some("https://cdn.example.invalid/video.mkv".to_owned());
        let strm_json = emby_media_source_json_with_resolver("item-1", &strm, false, false);
        assert_eq!(strm_json["Path"], "https://cdn.example.invalid/video.mkv");

        let mut empty_strm = catalog_source(None, Vec::new());
        empty_strm.source_kind = "STRM_URL".to_owned();
        empty_strm.external_url = None;
        let empty_strm_json =
            emby_media_source_json_with_resolver("item-1", &empty_strm, false, false);
        assert!(empty_strm_json["Path"].is_null());
    }

    fn catalog_item(title: &str, media_sources: Vec<CatalogSource>) -> CatalogItem {
        CatalogItem {
            id: "item-1".to_owned(),
            library_id: "lib-1".to_owned(),
            item_type: "EPISODE".to_owned(),
            parent_id: None,
            series_id: None,
            series_name: None,
            season_number: Some(1),
            episode_number: Some(1),
            title: title.to_owned(),
            sort_title: title.to_owned(),
            original_title: None,
            overview: None,
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            provider_ids: BTreeMap::new(),
            season_count: None,
            episode_count: None,
            production_year: None,
            rating: None,
            rating_source: None,
            runtime_ticks: None,
            added_at: 0,
            updated_at: 0,
            poster_image_tag: None,
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: None,
            fanart_image_tags: Vec::new(),
            thumb_image_tag: None,
            logo_image_tag: None,
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources,
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    #[test]
    fn safe_media_source_path_normalizes_fallback_containers_and_avoids_strm_extension() {
        let item = catalog_item("Pilot", Vec::new());

        let local = catalog_source(None, Vec::new());
        assert_eq!(
            emby_safe_media_source_path(&item, &local).as_deref(),
            Some("/media/lib-1/Show.S01E02.mkv")
        );

        let mut windows_host = catalog_source(None, Vec::new());
        windows_host.file_name = Some(r"C:\secret\host\Episode 02.mkv".to_owned());
        assert_eq!(
            emby_safe_media_source_path(&item, &windows_host).as_deref(),
            Some("/media/lib-1/Episode 02.mkv")
        );

        let mut unprobed = catalog_source(None, Vec::new());
        unprobed.file_name = None;
        unprobed.container = None;
        assert_eq!(
            emby_safe_media_source_path(&item, &unprobed).as_deref(),
            Some("/media/lib-1/Pilot")
        );

        let mut composite_container = catalog_source(None, Vec::new());
        composite_container.file_name = Some("..".to_owned());
        composite_container.container = Some("matroska,webm".to_owned());
        assert_eq!(
            emby_safe_media_source_path(&item, &composite_container).as_deref(),
            Some("/media/lib-1/Pilot.mkv")
        );

        let mut matroska_container = catalog_source(None, Vec::new());
        matroska_container.file_name = None;
        matroska_container.container = Some("matroska".to_owned());
        assert_eq!(
            emby_safe_media_source_path(&item, &matroska_container).as_deref(),
            Some("/media/lib-1/Pilot.mkv")
        );

        let traversal_title = catalog_item("..", Vec::new());
        let mut with_edition = catalog_source(None, Vec::new());
        with_edition.file_name = None;
        with_edition.edition_name = Some("Director Cut".to_owned());
        assert_eq!(
            emby_safe_media_source_path(&traversal_title, &with_edition).as_deref(),
            Some("/media/lib-1/Director Cut.mkv")
        );

        let mut strm = catalog_source(None, Vec::new());
        strm.source_kind = "STRM_URL".to_owned();
        strm.external_url = Some("https://cdn.example.invalid/video.mkv".to_owned());
        assert_eq!(
            emby_safe_media_source_path(&item, &strm).as_deref(),
            Some("https://cdn.example.invalid/video.mkv")
        );
    }

    #[test]
    fn internal_source_id_accepts_public_hex_uuid_and_foreign_identifiers() {
        let uuid = "0195f0a2-7c3b-7d21-9e44-0a1b2c3d4e5f";
        let public = super::emby_public_source_id(uuid, "STRM_URL");
        assert_eq!(public.len(), 32);
        assert_eq!(super::emby_internal_source_id(&public), uuid);
        // Historical UUID ids and synthetic test ids must keep resolving unchanged.
        assert_eq!(super::emby_internal_source_id(uuid), uuid);
        assert_eq!(super::emby_internal_source_id("source-1"), "source-1");
        assert_eq!(
            super::emby_internal_source_id("src id/with?odd"),
            "src id/with?odd"
        );
        // A decimal item id is not a media source id and must survive untouched.
        assert_eq!(
            super::emby_internal_source_id("123456789012345678901234567890123456"),
            "123456789012345678901234567890123456"
        );
    }

    #[test]
    fn strm_direct_stream_and_subtitle_urls_use_the_32_hex_source_id() {
        let mut source = catalog_source(None, vec![subtitle_stream(1, Some("srt"), true)]);
        source.id = "0195f0a2-7c3b-7d21-9e44-0a1b2c3d4e5f".to_owned();
        source.source_kind = "STRM_URL".to_owned();
        source.external_url = Some("http://example.invalid/movie.mkv".to_owned());
        let json = emby_media_source_json_with_resolver("item-1", &source, true, false);
        let direct_url = json["DirectStreamUrl"].as_str().unwrap_or("");
        let public_id = json["Id"].as_str().unwrap_or("");
        assert!(
            direct_url.contains(&format!("MediaSourceId={public_id}")),
            "{direct_url}"
        );
        assert!(!direct_url.contains("0195f0a2-7c3b"), "{direct_url}");
        let delivery_url = json["MediaStreams"][0]["DeliveryUrl"]
            .as_str()
            .unwrap_or("");
        assert!(delivery_url.contains(public_id), "{delivery_url}");
        assert!(!delivery_url.contains("0195f0a2-7c3b"), "{delivery_url}");
    }

    #[test]
    fn delivery_urls_use_the_public_ids_and_carry_no_credentials() {
        let mut source = catalog_source(None, vec![subtitle_stream(1, Some("srt"), true)]);
        source.id = "src id/with?odd".to_owned();
        let json = emby_media_source_json_with_resolver("item-1", &source, true, false);
        let url = json["MediaStreams"][0]["DeliveryUrl"]
            .as_str()
            .unwrap_or("");
        assert!(url.starts_with("/Videos/"), "{url}");
        assert!(
            !url.contains('?') && !url.contains("api_key") && !url.contains(' '),
            "{url}"
        );
    }

    #[test]
    fn video_resolution_label_follows_the_larger_of_width_and_height_buckets() {
        for (width, height, label) in [
            (7680, 4320, Some("4320p")),
            (3840, 1636, Some("2160p")),
            (3840, 2160, Some("2160p")),
            (2560, 1440, Some("1440p")),
            (1920, 800, Some("1080p")),
            (1920, 1080, Some("1080p")),
            (1440, 1080, Some("1080p")),
            (1280, 544, Some("720p")),
            (720, 576, Some("576p")),
            (720, 480, Some("480p")),
            (640, 360, Some("360p")),
            (1920, 0, Some("1080p")),
            (0, 1080, Some("1080p")),
            (0, 0, None),
        ] {
            assert_eq!(
                super::emby_video_resolution_label(width, height).as_deref(),
                label,
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn video_display_title_includes_the_probed_resolution_without_a_quality_label() {
        let json = emby_media_stream_json(&stream(
            "VIDEO",
            Some("hevc"),
            None,
            None,
            BTreeMap::from([
                ("Width".to_owned(), json!(1920)),
                ("Height".to_owned(), json!(800)),
            ]),
        ));
        assert_eq!(json["DisplayTitle"], "1080p HEVC");
        assert_eq!(json["Title"], "1080p HEVC");

        let hdr = emby_media_stream_json(&stream(
            "VIDEO",
            Some("hevc"),
            None,
            None,
            BTreeMap::from([
                ("Width".to_owned(), json!("3840")),
                ("Height".to_owned(), json!(1636)),
                ("VideoRange".to_owned(), json!("HDR 10")),
                ("BitDepth".to_owned(), json!(10)),
            ]),
        ));
        assert_eq!(hdr["DisplayTitle"], "2160p HEVC HDR10 10bit");
    }

    #[test]
    fn video_display_title_uses_only_the_dimensions_when_nothing_else_is_known() {
        let json = emby_media_stream_json(&stream(
            "VIDEO",
            None,
            None,
            None,
            BTreeMap::from([("Height".to_owned(), json!(720))]),
        ));
        assert_eq!(json["DisplayTitle"], "720p");
    }

    #[test]
    fn probed_resolution_wins_over_a_filename_quality_label() {
        let dims = BTreeMap::from([
            ("Width".to_owned(), json!(3840)),
            ("Height".to_owned(), json!(1636)),
        ]);
        // The filename claims 1080p but the file is really 2160p: show the probed value once.
        let source = catalog_source(
            Some("1080p"),
            vec![stream("VIDEO", Some("hevc"), None, None, dims.clone())],
        );
        assert_eq!(source_stream_json(&source)["DisplayTitle"], "2160p HEVC");

        let matching = catalog_source(
            Some("2160p"),
            vec![stream("VIDEO", Some("hevc"), None, None, dims)],
        );
        assert_eq!(source_stream_json(&matching)["DisplayTitle"], "2160p HEVC");
    }

    #[test]
    fn stream_title_prefers_the_probed_track_name_and_is_omitted_when_unknown() {
        let probed = emby_media_stream_json(&stream(
            "VIDEO",
            Some("hevc"),
            None,
            Some("HEVC"),
            BTreeMap::from([("Title".to_owned(), json!("Main feature"))]),
        ));
        assert_eq!(probed["DisplayTitle"], "HEVC");
        assert_eq!(probed["Title"], "Main feature");

        let empty = emby_media_stream_json(&stream("VIDEO", None, None, None, BTreeMap::new()));
        assert_eq!(empty["DisplayTitle"], "Video");
        assert!(empty.get("Title").is_none());
    }

    #[test]
    fn audio_display_title_keeps_the_default_marker_without_restacking_the_track_name() {
        let json = emby_media_stream_json(&stream(
            "AUDIO",
            Some("flac"),
            Some("chi"),
            Some("FLAC stereo (默认)"),
            BTreeMap::from([
                ("ChannelLayout".to_owned(), json!("stereo")),
                ("Channels".to_owned(), json!(2)),
            ]),
        ));

        assert_eq!(json["DisplayTitle"], "Chinese FLAC stereo (默认)");
        assert_eq!(json["Title"], "Chinese FLAC stereo (默认)");
    }

    #[test]
    fn audio_display_title_prefers_a_legacy_title_that_already_names_every_detail() {
        let json = emby_media_stream_json(&stream(
            "AUDIO",
            Some("dts"),
            Some("chi"),
            Some("Chinese Simplified DTS-HD MA 7.1 (默认)"),
            BTreeMap::from([
                ("DisplayLanguage".to_owned(), json!("Chinese Simplified")),
                ("ChannelLayout".to_owned(), json!("7.1")),
                ("Channels".to_owned(), json!(8)),
            ]),
        ));

        assert_eq!(
            json["DisplayTitle"],
            "Chinese Simplified DTS-HD MA 7.1 (默认)"
        );
    }

    #[test]
    fn audio_display_title_uses_channels_when_the_layout_is_missing() {
        let json = emby_media_stream_json(&stream(
            "AUDIO",
            Some("aac"),
            None,
            Some("10 ch"),
            BTreeMap::from([("Channels".to_owned(), json!(10))]),
        ));

        assert_eq!(json["DisplayTitle"], "AAC 10 channels");
    }

    #[test]
    fn audio_display_title_keeps_a_legacy_layout_that_matches_the_channel_count() {
        let json = emby_media_stream_json(&stream(
            "AUDIO",
            Some("aac"),
            None,
            Some("AAC 5.1"),
            BTreeMap::from([("Channels".to_owned(), json!(6))]),
        ));

        assert_eq!(json["DisplayTitle"], "AAC 5.1");
    }

    #[test]
    fn audio_display_title_adds_missing_parts_once() {
        let json = emby_media_stream_json(&stream(
            "AUDIO",
            Some("aac"),
            Some("eng"),
            Some("AAC stereo (默认)"),
            BTreeMap::from([
                ("ChannelLayout".to_owned(), json!("stereo")),
                ("Channels".to_owned(), json!(2)),
            ]),
        ));

        assert_eq!(json["DisplayTitle"], "English AAC stereo (默认)");
    }

    #[test]
    fn subtitle_display_title_marks_forced_and_sdh_tracks() {
        let sdh = emby_media_stream_json(&stream(
            "SUBTITLE",
            Some("subrip"),
            Some("eng"),
            None,
            BTreeMap::from([("IsHearingImpaired".to_owned(), json!(true))]),
        ));
        assert_eq!(sdh["DisplayTitle"], "English (SUBRIP) SDH");

        let forced = CatalogStream {
            is_forced: true,
            ..stream("SUBTITLE", Some("ass"), Some("eng"), None, BTreeMap::new())
        };
        assert_eq!(
            emby_media_stream_json(&forced)["DisplayTitle"],
            "English (ASS) Forced"
        );
    }

    #[test]
    fn subtitle_display_title_does_not_degrade_to_und() {
        let json = emby_media_stream_json(&stream(
            "SUBTITLE",
            Some("ass"),
            Some("und"),
            None,
            BTreeMap::new(),
        ));

        assert_eq!(json["Language"], "und");
        assert_eq!(json["DisplayTitle"], "Unknown (ASS)");
        assert_eq!(json["Title"], "Unknown (ASS)");
    }

    #[test]
    fn subtitle_display_title_keeps_a_single_forced_marker() {
        let json = emby_media_stream_json(&CatalogStream {
            is_forced: true,
            ..stream(
                "SUBTITLE",
                Some("ass"),
                Some("eng"),
                Some("English (ASS) Forced"),
                BTreeMap::new(),
            )
        });

        assert_eq!(json["DisplayTitle"], "English (ASS) Forced");
    }

    #[test]
    fn subtitle_display_title_keeps_a_legacy_label_as_the_language_hint() {
        let named = emby_media_stream_json(&stream(
            "SUBTITLE",
            Some("subrip"),
            Some("und"),
            Some("Chinese (SRT)"),
            BTreeMap::new(),
        ));
        assert_eq!(named["DisplayTitle"], "Chinese (SRT)");

        let sdh = emby_media_stream_json(&stream(
            "SUBTITLE",
            Some("subrip"),
            Some("und"),
            Some("SDH"),
            BTreeMap::from([("IsHearingImpaired".to_owned(), json!(true))]),
        ));
        assert_eq!(sdh["DisplayTitle"], "SDH (SUBRIP)");
    }

    #[test]
    fn legacy_rows_without_details_still_render_useful_titles() {
        for (stream_type, legacy) in [("VIDEO", "4K HDR 10 HEVC"), ("AUDIO", "FLAC stereo (默认)")]
        {
            let json = emby_media_stream_json(&stream(
                stream_type,
                None,
                Some("und"),
                Some(legacy),
                BTreeMap::new(),
            ));

            assert_eq!(json["DisplayTitle"], legacy, "{stream_type}");
            assert_eq!(json["Title"], legacy, "{stream_type}");
            assert_eq!(json["Language"], "und", "{stream_type}");
        }
    }

    #[test]
    fn blank_detail_strings_are_omitted_from_stream_json() {
        let json = emby_media_stream_json(&stream(
            "AUDIO",
            Some("aac"),
            Some("eng"),
            None,
            BTreeMap::from([
                ("Title".to_owned(), json!("   ")),
                ("AspectRatio".to_owned(), json!("")),
            ]),
        ));

        assert_eq!(json["DisplayTitle"], "English AAC");
        assert_eq!(json["Title"], "English AAC");
        assert!(json.get("AspectRatio").is_none());
    }

    #[test]
    fn only_playable_items_report_a_media_type() {
        assert_eq!(emby_media_type("MOVIE"), Some("Video"));
        assert_eq!(emby_media_type("EPISODE"), Some("Video"));
        assert_eq!(emby_media_type("VIDEO"), Some("Video"));
        assert_eq!(emby_media_type("SERIES"), None);
        assert_eq!(emby_media_type("SEASON"), None);
        assert_eq!(emby_media_type("BOX_SET"), None);
        assert_eq!(emby_media_type("FOLDER"), None);
    }

    #[test]
    fn emby_media_source_uses_filename_and_reports_quality_on_video_stream() {
        let source = CatalogSource {
            id: "source-1".to_owned(),
            source_kind: "LOCAL_FILE".to_owned(),
            file_name: Some("Show.S01E02.2160p.WEB-DL.mkv".to_owned()),
            container: Some("matroska,webm".to_owned()),
            size: Some(10_100_000_000),
            external_url: None,
            edition_name: None,
            quality_label: Some("2160p".to_owned()),
            bitrate: Some(25_300_000),
            duration_ticks: Some(3_200_000_000),
            is_default: true,
            probe_status: "READY".to_owned(),
            streams: vec![CatalogStream {
                index: 0,
                stream_type: "VIDEO".to_owned(),
                codec: Some("hevc".to_owned()),
                language: None,
                title: None,
                is_external: false,
                is_default: true,
                is_forced: false,
                details: BTreeMap::new(),
            }],
            chapters: Vec::new(),
        };

        let json = emby_media_source_json_with_resolver("item-1", &source, true, false);

        assert_eq!(json["Name"], "Show.S01E02.2160p.WEB-DL.mkv");
        assert_eq!(json["VideoType"], "2160p");
        // LUX-878: Emby display titles describe the stream, not just the quality label; Hills
        // renders this string verbatim in its version row.
        assert_eq!(json["MediaStreams"][0]["DisplayTitle"], "2160p HEVC");
    }

    #[test]
    fn emby_media_stream_title_includes_available_audio_and_subtitle_details() {
        let audio = CatalogStream {
            index: 1,
            stream_type: "AUDIO".to_owned(),
            codec: Some("eac3".to_owned()),
            language: Some("eng".to_owned()),
            title: None,
            is_external: false,
            is_default: true,
            is_forced: false,
            details: BTreeMap::from([
                ("BitRate".to_owned(), json!(768_000)),
                ("ChannelLayout".to_owned(), json!("5.1(side)")),
                ("Channels".to_owned(), json!(6)),
                (
                    "Profile".to_owned(),
                    json!("Dolby Digital Plus + Dolby Atmos"),
                ),
                ("SampleRate".to_owned(), json!(48_000)),
            ]),
        };

        let audio = emby_media_stream_json(&audio);
        assert_eq!(audio["DisplayTitle"], "English EAC3 5.1");
        assert_eq!(audio["Language"], "eng");
        assert_eq!(audio["BitRate"], 768_000);
        assert_eq!(audio["ChannelLayout"], "5.1(side)");
        assert_eq!(audio["Channels"], 6);
        assert_eq!(audio["Profile"], "Dolby Digital Plus + Dolby Atmos");
        assert_eq!(audio["SampleRate"], 48_000);

        let subtitle = CatalogStream {
            index: 2,
            stream_type: "SUBTITLE".to_owned(),
            codec: Some("subrip".to_owned()),
            language: Some("eng".to_owned()),
            title: Some("SDH".to_owned()),
            is_external: false,
            is_default: false,
            is_forced: false,
            details: BTreeMap::from([("IsHearingImpaired".to_owned(), json!(true))]),
        };

        let subtitle = emby_media_stream_json(&subtitle);
        assert_eq!(subtitle["DisplayTitle"], "English (SUBRIP) SDH");
        assert_eq!(subtitle["Language"], "eng");
        assert_eq!(subtitle["IsHearingImpaired"], true);
        assert_eq!(subtitle["IsDefault"], false);
        assert_eq!(subtitle["IsForced"], false);
    }

    #[test]
    fn playback_media_source_uses_emby_mkv_wire_name() {
        assert_eq!(emby_playback_container_name("mkv"), "mkv");
        assert_eq!(emby_playback_container_name("matroska"), "mkv");
        assert_eq!(emby_playback_container_name("matroska,webm"), "mkv");
        assert_eq!(emby_playback_container_name("mp4"), "mp4");
    }

    #[test]
    fn qmby_page_limits_are_accepted_but_hard_capped() {
        let mut query = EmbyItemsQuery {
            limit: Some(500),
            ..EmbyItemsQuery::default()
        };
        assert_eq!(emby_page_params(&query), Ok((0, 500)));

        query.limit = Some(1_000);
        assert_eq!(emby_page_params(&query), Ok((0, 1_000)));

        query.limit = Some(1_001);
        assert_eq!(emby_page_params(&query), Err(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn qmby_unplayed_filter_maps_to_user_playback_state() {
        let query = EmbyItemsQuery {
            filters: Some("IsUnplayed".to_owned()),
            min_date_last_saved: Some(1_700_000_000),
            ..EmbyItemsQuery::default()
        };
        let filter = catalog_filter_from_emby(&query);
        assert_eq!(filter.is_played, Some(false));
        assert_eq!(filter.min_date_last_saved, Some(1_700_000_000));
    }

    /// Emby clients read `MinWidth` from the image options. Lux no longer has a minimum
    /// download width, so the key stays for wire compatibility with the fixed value 0.
    #[test]
    fn image_options_keep_min_width_at_zero_for_emby_clients() {
        let mut strategy = crate::application::settings::MediaStrategySettings::default();
        strategy.images.artwork = true;
        strategy.images.banner = true;
        strategy.images.disc = true;
        strategy.images.max_backdrop_count = 4;

        let options = super::emby_library_type_options_json("Movie", &strategy);
        let image_options = options["ImageOptions"]
            .as_array()
            .expect("ImageOptions is an array");
        let types = image_options
            .iter()
            .map(|option| option["Type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            [
                "Primary", "Art", "Banner", "Logo", "Thumb", "Disc", "Backdrop"
            ]
        );
        for option in image_options {
            assert_eq!(
                option["MinWidth"],
                json!(0),
                "every image option keeps the compatibility key: {option}"
            );
        }
        assert_eq!(image_options[6]["Limit"], json!(4));
    }

    #[test]
    fn emby_field_set_parses_case_insensitively_and_distinguishes_absent_from_explicit() {
        use super::{EmbyField, EmbyFieldSet, emby_nfo_fields_requested};

        let all = EmbyFieldSet::parse(None);
        assert!(all.is_all());
        assert!(all.includes(EmbyField::PremiereDate));
        assert!(!all.explicitly_includes(EmbyField::MediaStreams));
        assert!(all.nfo_fields_requested());

        let subset =
            EmbyFieldSet::parse(Some(" overview , mediaStreams , primaryImageAspectRatio "));
        assert!(!subset.is_all());
        assert!(subset.includes(EmbyField::Overview));
        assert!(subset.explicitly_includes(EmbyField::MediaStreams));
        assert!(subset.includes(EmbyField::PrimaryImageAspectRatio));
        assert!(!subset.includes(EmbyField::PremiereDate));
        assert!(!subset.nfo_fields_requested());

        assert!(emby_nfo_fields_requested(Some("Path,HomePageUrl")));
        assert!(!emby_nfo_fields_requested(Some("Path,CanDownload")));
    }
}

/// Media folder root lookups, checked with the test-only statement counter.
#[cfg(test)]
mod media_folder_root_tests {
    use std::collections::HashMap;

    use super::emby_library_root_paths;
    use crate::storage::{Database, NewLibraryRoot, test_database};

    async fn insert_library(database: &Database, id: &str) {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(id)
            .bind(id)
            .execute(database.pool())
            .await
            .expect("library row");
    }

    async fn insert_root(
        database: &Database,
        root_id: &str,
        library_id: &str,
        canonical_path: &str,
        display_path: &str,
    ) {
        database
            .insert_library_root(NewLibraryRoot {
                id: root_id,
                library_id,
                canonical_path,
                display_path,
                is_available: true,
                is_writable: true,
            })
            .await
            .expect("library root row");
    }

    #[tokio::test]
    async fn media_folder_roots_keep_per_library_results_in_one_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        for library_id in ["library-a", "library-b", "library-c"] {
            insert_library(&database, library_id).await;
        }
        insert_root(&database, "root-a1", "library-a", "/mnt/a1", "/srv/a1").await;
        insert_root(&database, "root-a2", "library-a", "/mnt/a2", "/srv/a2").await;
        insert_root(&database, "root-b1", "library-b", "/mnt/b1", "/srv/b1").await;
        let library_ids = [
            "library-a",
            "library-b",
            "library-c",
            "library-missing-from-the-table",
        ]
        .map(str::to_owned)
        .to_vec();

        // What the request path used to do: one query per library, merged into one map.
        database.reset_query_count();
        let mut per_library = HashMap::new();
        for library_id in &library_ids {
            for root in database.list_library_roots(library_id).await? {
                per_library.insert(root.id, root.display_path);
            }
        }
        assert_eq!(database.query_count(), library_ids.len());

        database.reset_query_count();
        let batched = emby_library_root_paths(&database, &library_ids).await?;
        // Three libraries fit in one chunk of the batched storage call (500 library ids per statement).
        assert_eq!(database.query_count(), 1);

        assert_eq!(per_library.len(), 3);
        assert_eq!(batched, per_library);
        assert_eq!(batched.get("root-a1").map(String::as_str), Some("/srv/a1"));
        assert_eq!(batched.get("root-a2").map(String::as_str), Some("/srv/a2"));
        assert_eq!(batched.get("root-b1").map(String::as_str), Some("/srv/b1"));
        Ok(())
    }

    #[tokio::test]
    async fn media_folder_roots_skip_the_query_when_no_library_is_in_scope()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;

        database.reset_query_count();
        let batched = emby_library_root_paths(&database, &[]).await?;

        assert!(batched.is_empty());
        assert_eq!(database.query_count(), 0);
        Ok(())
    }
}

#[cfg(test)]
mod concurrent_enrichment_tests {
    use std::collections::BTreeMap;

    use axum::http::StatusCode;
    use serde_json::Value;

    use super::{
        EmbyFieldSet, EmbyItemJsonOptions, emby_catalog_item_json_with_state_and_aspect_ratio,
        emby_catalog_items_for_user,
    };
    use crate::{
        api::AppState,
        application::{
            access::AccessPrincipal,
            catalog::{CatalogItem, CatalogPage, CatalogSource},
            libraries::LibraryService,
            setup::SetupService,
        },
        auth::{emby::EmbyAuthService, sessions::WebAuthService},
        config::Config,
        library::LibraryKind,
        storage::{Database, NewLibraryRoot},
    };

    async fn test_ready_state() -> Result<
        (
            tempfile::TempDir,
            AppState,
            super::ReadyAppState,
            Database,
            crate::auth::users::UserRecord,
        ),
        Box<dyn std::error::Error>,
    > {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let user = setup.complete("Admin", "Admin", "correct password").await?;
        let app_state = AppState::ready(
            config,
            database.clone(),
            setup,
            WebAuthService::new(database.clone())?,
            EmbyAuthService::new(database.clone())?,
        );
        let ready = app_state.as_ready().ok_or("test state is not ready")?;
        Ok((temp_dir, app_state, ready, database, user))
    }

    fn base_catalog_item(
        id: &str,
        library_id: &str,
        item_type: &str,
        parent_id: Option<&str>,
        series_id: Option<&str>,
        title: &str,
        media_sources: Vec<CatalogSource>,
    ) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            library_id: library_id.to_owned(),
            item_type: item_type.to_owned(),
            parent_id: parent_id.map(str::to_owned),
            series_id: series_id.map(str::to_owned),
            series_name: None,
            season_number: (item_type == "SEASON" || item_type == "EPISODE").then_some(1),
            episode_number: (item_type == "EPISODE").then_some(1),
            title: title.to_owned(),
            sort_title: title.to_owned(),
            original_title: None,
            overview: Some("Overview text".to_owned()),
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            provider_ids: BTreeMap::new(),
            season_count: (item_type == "SERIES").then_some(1),
            episode_count: matches!(item_type, "SERIES" | "SEASON").then_some(1),
            production_year: Some(2025),
            rating: Some(8.4),
            rating_source: None,
            runtime_ticks: Some(36_000_000_000),
            added_at: 1_700_000_000,
            updated_at: 1_700_000_100,
            poster_image_tag: Some("fallback-poster-tag".to_owned()),
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: Some("fallback-fanart-tag".to_owned()),
            fanart_image_tags: vec!["fallback-fanart-tag".to_owned()],
            thumb_image_tag: None,
            logo_image_tag: None,
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources,
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    #[tokio::test]
    async fn empty_catalog_page_skips_all_enrichment_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, app_state, state, database, user) = test_ready_state().await?;
        let empty_page = CatalogPage::new(Vec::new(), 0, 0, 50);

        database.reset_query_count();
        let items = emby_catalog_items_for_user(
            &state,
            &user.id.to_string(),
            &empty_page,
            None,
            true,
            true,
        )
        .await
        .expect("empty page succeeds");

        assert!(items.is_empty());
        assert_eq!(
            database.query_count(),
            0,
            "empty Emby catalog pages must execute zero enrichment queries"
        );

        app_state.shutdown_background_workers().await;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_enrichment_matches_mutating_population_without_mutating_page()
    -> Result<(), Box<dyn std::error::Error>> {
        let (temp_dir, app_state, state, database, user) = test_ready_state().await?;
        let user_id = user.id.to_string();
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        let library_id = library.id.to_string();
        let root_path = temp_dir.path().join("shows-root");
        std::fs::create_dir_all(&root_path)?;
        let root_str = root_path.to_string_lossy().to_string();
        database
            .insert_library_root(NewLibraryRoot {
                id: "root-shows",
                library_id: &library_id,
                canonical_path: &root_str,
                display_path: &root_str,
                is_available: true,
                is_writable: true,
            })
            .await?;
        sqlx::query("UPDATE libraries SET chapter_source_id = 'test-provider' WHERE id = ?")
            .bind(&library_id)
            .execute(database.pool())
            .await?;

        let series_id = uuid::Uuid::now_v7().to_string();
        let season_id = uuid::Uuid::now_v7().to_string();
        let episode_id = uuid::Uuid::now_v7().to_string();
        let fallback_boxset_id = uuid::Uuid::now_v7().to_string();
        let entry_id = uuid::Uuid::now_v7().to_string();
        let source_id = uuid::Uuid::now_v7().to_string();

        for (id, item_type, parent_id, series_col, title, season_no, ep_no) in [
            (
                series_id.as_str(),
                "SERIES",
                None,
                None,
                "Test Series",
                None,
                None,
            ),
            (
                season_id.as_str(),
                "SEASON",
                Some(series_id.as_str()),
                Some(series_id.as_str()),
                "Season 1",
                Some(1_i64),
                None,
            ),
            (
                episode_id.as_str(),
                "EPISODE",
                Some(season_id.as_str()),
                Some(series_id.as_str()),
                "Pilot",
                Some(1_i64),
                Some(1_i64),
            ),
            (
                fallback_boxset_id.as_str(),
                "BOX_SET",
                None,
                None,
                "Fallback Collection",
                None,
                None,
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number, episode_number,
                     title, sort_title, identification_status
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(id)
            .bind(&library_id)
            .bind(item_type)
            .bind(parent_id)
            .bind(series_col)
            .bind(season_no)
            .bind(ep_no)
            .bind(title)
            .bind(title)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES (?, 'root-shows', 'Show/Season 01/S01E01.strm', 'FILE', 128, 1700000000, 'gen-1', 0)",
        )
        .bind(&entry_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, filesystem_entry_id, source_kind, external_url, container,
                 is_default, probe_status
             ) VALUES (?, ?, ?, 'STRM_URL', 'https://cdn.example.invalid/s01e01.mkv', 'mkv', 1, 'READY')",
        )
        .bind(&source_id)
        .bind(&episode_id)
        .bind(&entry_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_chapters (
                 id, media_source_id, provider_id, start_position_ticks, name, marker_type,
                 chapter_index, confidence
             ) VALUES ('chap-1', ?, 'test-provider', 100000000, 'Opening', 'INTRO_START', 0, 1.0)",
        )
        .bind(&source_id)
        .execute(database.pool())
        .await?;

        for (img_id, item_id, image_type, image_index) in [
            ("img-series-poster", series_id.as_str(), "POSTER", 0_i64),
            ("img-series-fanart-0", series_id.as_str(), "FANART", 0),
            ("img-series-fanart-1", series_id.as_str(), "FANART", 1),
            ("img-series-logo", series_id.as_str(), "LOGO", 0),
            ("img-series-thumb", series_id.as_str(), "THUMB", 0),
            ("img-ep-thumb", episode_id.as_str(), "THUMB", 0),
        ] {
            sqlx::query(
                "INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, source
                 ) VALUES (?, ?, ?, ?, ?, 'LOCAL')",
            )
            .bind(img_id)
            .bind(item_id)
            .bind(image_type)
            .bind(image_index)
            .bind(format!("/images/{img_id}.jpg"))
            .execute(database.pool())
            .await?;
        }
        database
            .set_user_item_favorite(&user_id, &episode_id, true)
            .await?;

        let ep_source = CatalogSource {
            id: source_id.clone(),
            source_kind: "STRM_URL".to_owned(),
            file_name: Some("S01E01.strm".to_owned()),
            container: Some("mkv".to_owned()),
            size: Some(128),
            external_url: Some("https://cdn.example.invalid/s01e01.mkv".to_owned()),
            edition_name: None,
            quality_label: None,
            bitrate: None,
            duration_ticks: Some(36_000_000_000),
            is_default: true,
            probe_status: "READY".to_owned(),
            streams: Vec::new(),
            chapters: Vec::new(),
        };
        let mut episode_item = base_catalog_item(
            &episode_id,
            &library_id,
            "EPISODE",
            Some(&season_id),
            Some(&series_id),
            "Pilot",
            vec![ep_source],
        );
        episode_item.poster_image_tag = None;
        let page = CatalogPage::new(
            vec![
                base_catalog_item(
                    &series_id,
                    &library_id,
                    "SERIES",
                    None,
                    None,
                    "Test Series",
                    Vec::new(),
                ),
                base_catalog_item(
                    &season_id,
                    &library_id,
                    "SEASON",
                    Some(&series_id),
                    Some(&series_id),
                    "Season 1",
                    Vec::new(),
                ),
                episode_item,
                base_catalog_item(
                    &fallback_boxset_id,
                    &library_id,
                    "BOX_SET",
                    None,
                    None,
                    "Fallback Collection",
                    Vec::new(),
                ),
            ],
            4,
            0,
            50,
        );

        // Build reference DTOs using the original mutating CatalogService methods.
        let catalog = state.catalog();
        let mut expected_items = page.items.clone();
        catalog.populate_image_tags(&mut expected_items).await?;
        catalog.populate_chapters(&mut expected_items).await?;
        let item_ids = expected_items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        let user_states = database.list_user_item_states(&user_id, &item_ids).await?;
        let unplayed = catalog
            .list_unplayed_episode_counts(&user_id, &[series_id.clone(), season_id.clone()])
            .await?;
        let strm_paths = catalog.strm_item_filesystem_paths(&expected_items).await?;
        let mut expected_values = Vec::with_capacity(expected_items.len());
        for item in &expected_items {
            let mut value = emby_catalog_item_json_with_state_and_aspect_ratio(
                item,
                &state.server_id,
                user_states.get(&item.id),
                EmbyItemJsonOptions {
                    nfo: None,
                    can_download: true,
                    can_delete: true,
                    field_set: EmbyFieldSet::parse(None),
                    primary_image_aspect_ratio: None,
                    include_top_level_media_streams: false,
                    unplayed_item_count: unplayed.get(&item.id).copied(),
                    image_tags: None,
                    chapters_by_source: None,
                },
            );
            if let Some(path) = strm_paths.get(&item.id)
                && let Value::Object(object) = &mut value
            {
                object.insert("Path".to_owned(), serde_json::json!(path));
            }
            expected_values.push(value);
        }

        let actual_values = emby_catalog_items_for_user(&state, &user_id, &page, None, true, true)
            .await
            .expect("concurrent enrichment succeeds");

        assert_eq!(actual_values, expected_values);
        // Verify specific enriched details: series fanart, episode thumb->Primary, chapters,
        // STRM filesystem path, unplayed count, and preserved fallback tags when item_images is empty.
        assert_eq!(actual_values[0]["UserData"]["UnplayedItemCount"], 1);
        assert_eq!(
            actual_values[0]["BackdropImageTags"],
            serde_json::json!(["img-series-fanart-0", "img-series-fanart-1"])
        );
        assert_eq!(actual_values[2]["ImageTags"]["Primary"], "img-ep-thumb");
        assert_eq!(
            actual_values[2]["SeriesPrimaryImageTag"],
            "img-series-poster"
        );
        assert_eq!(actual_values[2]["ParentLogoImageTag"], "img-series-logo");
        assert_eq!(actual_values[2]["Chapters"][0]["Name"], "Opening");
        assert_eq!(actual_values[2]["UserData"]["IsFavorite"], true);
        assert_eq!(
            actual_values[2]["Path"],
            format!("{root_str}/Show/Season 01/S01E01.strm")
        );
        assert_eq!(
            actual_values[3]["ImageTags"]["Primary"],
            "fallback-poster-tag"
        );
        assert_eq!(
            actual_values[3]["BackdropImageTags"],
            serde_json::json!(["fallback-fanart-tag"])
        );

        // Verify narrow Fields without Path or Chapters skips those fields cleanly.
        let narrow =
            emby_catalog_items_for_user(&state, &user_id, &page, Some("Overview"), true, true)
                .await
                .expect("narrow field projection succeeds");
        assert!(narrow[2].get("Path").is_none());
        assert!(narrow[2].get("Chapters").is_none());

        // Verify item detail route works identically under concurrent enrichment too.
        let detail_response = super::emby_item_response(
            &state,
            AccessPrincipal::new(user.id, user.is_admin),
            &episode_id,
            true,
            true,
            None,
        )
        .await;
        assert_eq!(detail_response.status(), StatusCode::OK);

        app_state.shutdown_background_workers().await;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_enrichment_propagates_storage_failure_as_service_unavailable()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, app_state, state, database, user) = test_ready_state().await?;
        let page = CatalogPage::new(
            vec![base_catalog_item(
                "item-err",
                "lib-err",
                "MOVIE",
                None,
                None,
                "Broken DB",
                Vec::new(),
            )],
            1,
            0,
            50,
        );
        database.pool().close().await;

        let result =
            emby_catalog_items_for_user(&state, &user.id.to_string(), &page, None, true, true)
                .await;
        assert_eq!(result, Err(StatusCode::SERVICE_UNAVAILABLE));

        app_state.shutdown_background_workers().await;
        Ok(())
    }
}
