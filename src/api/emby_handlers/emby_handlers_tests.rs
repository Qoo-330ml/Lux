use super::*;

#[cfg(test)]
mod user_configuration_tests {
    use super::emby_user_configuration_from_stored;
    use crate::auth::users::UserRecord;
    use crate::domain::ids::UserId;
    use serde_json::json;

    fn user(is_admin: bool) -> UserRecord {
        UserRecord {
            id: UserId::new(),
            username_normalized: "watcher".to_owned(),
            display_name: "Watcher".to_owned(),
            has_password: true,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin,
            can_manage_server: is_admin,
            can_remote_access: true,
            can_download: true,
            last_login_at: None,
            last_activity_at: None,
        }
    }

    #[test]
    fn stored_configuration_is_merged_and_the_forced_order_replaces_views() {
        let views = vec!["view-a".to_owned(), "view-b".to_owned()];
        let stored = r#"{"DisplayMissingEpisodes":true,"OrderedViews":["stored-view"]}"#;

        let configuration =
            emby_user_configuration_from_stored(Some(stored), &user(false), &views, true);
        assert_eq!(configuration["DisplayMissingEpisodes"], json!(true));
        assert_eq!(configuration["OrderedViews"], json!(views));

        let configuration =
            emby_user_configuration_from_stored(Some(stored), &user(false), &views, false);
        assert_eq!(
            configuration["OrderedViews"],
            json!(["stored-view"]),
            "the stored order survives unless the server forces the administrator order"
        );

        let configuration =
            emby_user_configuration_from_stored(Some(stored), &user(true), &views, true);
        assert_eq!(
            configuration["OrderedViews"],
            json!(["stored-view"]),
            "administrators always keep their own stored order"
        );

        let configuration = emby_user_configuration_from_stored(None, &user(false), &views, false);
        assert_eq!(configuration["OrderedViews"], json!(views));
        let configuration =
            emby_user_configuration_from_stored(Some("not-json"), &user(false), &views, false);
        assert_eq!(configuration["OrderedViews"], json!(views));
    }
}

#[cfg(test)]
mod parental_rating_tests {
    use super::emby_parental_rating;

    #[test]
    fn known_rating_labels_map_to_the_emby_scale() {
        assert_eq!(emby_parental_rating(Some("G")), Some(1));
        assert_eq!(emby_parental_rating(Some("pg")), Some(2));
        assert_eq!(emby_parental_rating(Some("PG-13")), Some(3));
        assert_eq!(emby_parental_rating(Some("TV-MA")), Some(5));
        assert_eq!(emby_parental_rating(Some("unrated")), None);
        assert_eq!(emby_parental_rating(None), None);
    }
}

#[cfg(test)]
mod emby_image_display_query_tests {
    use super::EmbyImageDisplayQuery;
    use crate::application::image_variants::{
        ImageVariantRequest, ImageVariantSelection, OriginalImageReason,
    };

    #[test]
    fn size_hints_are_matched_case_insensitively() {
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("maxWidth=300&maxHeight=400")).variant_request(),
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: Some(400)
            }
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("MaxWidth=300&MAXHEIGHT=400")).variant_request(),
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: Some(400)
            }
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("width=300&Height=450")).variant_request(),
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: Some(450)
            }
        );
        // `maxWidth` / `maxHeight` win over the plain pair when a client sends both.
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("width=100&maxWidth=300")).variant_request(),
            ImageVariantRequest::DisplaySize {
                width: Some(300),
                height: None
            }
        );
    }

    #[test]
    fn missing_or_unusable_size_hints_keep_the_original() {
        assert_eq!(
            EmbyImageDisplayQuery::parse(None).variant_request(),
            ImageVariantRequest::Original
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("api_key=secret&tag=abc")).variant_request(),
            ImageVariantRequest::Original
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("maxWidth=abc&maxHeight=-1")).variant_request(),
            ImageVariantRequest::Original
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("maxWidth=0")).variant_request(),
            ImageVariantRequest::Original
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("maxHeight=4294967296")).variant_request(),
            ImageVariantRequest::Original
        );
    }

    #[test]
    fn non_jpeg_formats_keep_the_original() {
        for format in ["png", "webp", "gif", "bmp"] {
            assert_eq!(
                EmbyImageDisplayQuery::parse(Some(
                    format!("format={format}&maxWidth=300").as_str()
                ))
                .variant_request(),
                ImageVariantRequest::Original,
                "format {format} must keep the original"
            );
        }
        for format in ["jpg", "jpeg", "JPG", "Jpeg"] {
            assert_eq!(
                EmbyImageDisplayQuery::parse(Some(
                    format!("format={format}&maxWidth=300").as_str()
                ))
                .variant_request(),
                ImageVariantRequest::DisplaySize {
                    width: Some(300),
                    height: None
                },
                "format {format} is satisfied by the JPEG cache"
            );
        }
    }

    #[test]
    fn quality_is_parsed_but_never_changes_the_tier() {
        let query = EmbyImageDisplayQuery::parse(Some("quality=90&maxWidth=300"));
        assert_eq!(query.quality(), Some(90));
        assert_eq!(
            query.variant_intent().selection(Some((1600, 2400))),
            ImageVariantSelection::Variant(720)
        );
        // A non-numeric or empty quality is ignored, not an error.
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("quality=high")).quality(),
            None
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("Quality=")).quality(),
            None
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("quality=-5")).quality(),
            None
        );
        // Case-insensitive like the size hints.
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("QUALITY=70")).quality(),
            Some(70)
        );
    }

    #[test]
    fn variant_intent_carries_the_format_and_overlay_objections() {
        let original = |reason| ImageVariantSelection::Original(reason);
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("format=png&maxWidth=300"))
                .variant_intent()
                .selection(Some((1600, 2400))),
            original(OriginalImageReason::NonJpegFormat)
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(Some("blur=true&maxWidth=300"))
                .variant_intent()
                .selection(Some((1600, 2400))),
            original(OriginalImageReason::Overlay)
        );
        assert_eq!(
            EmbyImageDisplayQuery::parse(None)
                .variant_intent()
                .selection(Some((1600, 2400))),
            original(OriginalImageReason::NoSizeHint)
        );
        // The parsed hints reach the intent unchanged.
        let query = EmbyImageDisplayQuery::parse(Some("maxWidth=300&maxHeight=400"));
        assert_eq!(query.max_width(), Some(300));
        assert_eq!(query.max_height(), Some(400));
        assert_eq!(query.width(), None);
        assert_eq!(query.height(), None);
    }

    #[test]
    fn overlay_parameters_keep_the_original() {
        for overlay in [
            "blur=true",
            "BLUR=1",
            "percentPlayed=40",
            "PercentPlayed=40",
            "unplayedCount=3",
            "addPlayedIndicator=true",
        ] {
            assert_eq!(
                EmbyImageDisplayQuery::parse(Some(format!("{overlay}&maxWidth=300").as_str()))
                    .variant_request(),
                ImageVariantRequest::Original,
                "overlay {overlay} must keep the original"
            );
        }
    }
}
