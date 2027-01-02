use super::*;

#[cfg(test)]
mod served_image_tests {
    use super::response_carries_image;
    use axum::http::StatusCode;

    #[test]
    fn only_responses_that_carry_an_image_report_a_served_original() {
        for status in [200, 201, 206, 304] {
            assert!(
                response_carries_image(StatusCode::from_u16(status).expect("status")),
                "{status} carries an image"
            );
        }
        for status in [301, 400, 401, 403, 404, 416, 500, 503] {
            assert!(
                !response_carries_image(StatusCode::from_u16(status).expect("status")),
                "{status} resolved no image"
            );
        }
    }
}

#[cfg(test)]
mod direct_ticket_tests {
    use super::*;
    use crate::{
        api::AppState,
        application::setup::SetupService,
        auth::{emby::EmbyAuthService, sessions::WebAuthService},
        config::Config,
        storage::Database,
    };

    #[tokio::test]
    async fn legacy_direct_ticket_initializes_empty_context_then_fails_closed_on_client_rule()
    -> Result<(), Box<dyn std::error::Error>> {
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
        let state = app_state.as_ready().ok_or("test state is not ready")?;
        let service = state.web_playback();
        let user_id = user.id.to_string();
        let item_id = uuid::Uuid::now_v7().to_string();
        let source_id = uuid::Uuid::now_v7().to_string();
        let play_session_id = "legacy-direct-ticket-session";
        let expires_at = crate::application::playback::session::unix_timestamp() + 60;
        let signature = service
            .sign_emby_direct_stream_legacy(
                &user_id,
                user.is_admin,
                &item_id,
                &source_id,
                play_session_id,
                expires_at,
            )
            .ok_or("could not sign legacy direct ticket")?;
        let query = emby_stream_query_from_raw(RawQuery(Some(format!(
            "luxPlaybackUserId={user_id}&luxPlaybackAdmin=1&PlaySessionId={play_session_id}&luxPlaybackExpires={expires_at}&luxPlaybackSignature={signature}"
        ))));

        assert!(query.playback_ticket_version.is_none());
        assert!(
            emby_stream_principal(
                &HeaderMap::new(),
                &state,
                &query,
                &item_id,
                Some(&source_id),
            )
            .await
            .is_ok()
        );
        let stored_ticket = database
            .find_emby_direct_playback_ticket(&user_id, play_session_id)
            .await?
            .ok_or("legacy direct ticket context was not initialized")?;
        assert_eq!(stored_ticket.authorization_device_id, None);
        assert_eq!(stored_ticket.authorization_client_name, None);

        sqlx::query(
            "INSERT INTO user_access_blacklist_rules (
                 id, user_id, rule_type, match_value, is_enabled, created_by
             ) VALUES ('legacy-direct-ticket-client-rule', NULL, 'CLIENT', 'playbacktest', 1, ?)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await?;
        database.auth_cache().invalidate_rules();
        let blocked = emby_stream_principal(
            &HeaderMap::new(),
            &state,
            &query,
            &item_id,
            Some(&source_id),
        )
        .await;
        assert!(matches!(blocked, Err(StatusCode::GONE)));
        let stored_ticket = database
            .find_emby_direct_playback_ticket(&user_id, play_session_id)
            .await?
            .ok_or("legacy direct ticket row disappeared")?;
        assert!(stored_ticket.revoked_at.is_some());

        app_state.shutdown_background_workers().await;
        Ok(())
    }

    #[tokio::test]
    async fn direct_ticket_with_ip_rule_fails_closed_without_peer_address()
    -> Result<(), Box<dyn std::error::Error>> {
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
        let state = app_state.as_ready().ok_or("test state is not ready")?;
        let service = state.web_playback();
        let user_id = user.id.to_string();
        let item_id = uuid::Uuid::now_v7().to_string();
        let source_id = uuid::Uuid::now_v7().to_string();
        let play_session_id = "direct-ticket-missing-peer-session";
        let expires_at = crate::application::playback::session::unix_timestamp() + 60;
        let signature = service
            .sign_emby_direct_stream_v2(
                &user_id,
                user.is_admin,
                &item_id,
                &source_id,
                play_session_id,
                expires_at,
            )
            .ok_or("could not sign v2 direct ticket")?;
        service
            .register_emby_direct_playback_ticket(
                &user_id,
                play_session_id,
                Some("device-id"),
                Some("PlaybackTest"),
                expires_at,
                crate::application::playback::session::unix_timestamp(),
            )
            .await?;
        sqlx::query(
            "INSERT INTO user_access_blacklist_rules (
                 id, user_id, rule_type, match_value, is_enabled, created_by
             ) VALUES ('direct-ticket-missing-peer-rule', NULL, 'IP_CIDR', '192.0.2.0/24', 1, ?)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await?;
        database.auth_cache().invalidate_rules();
        let query = emby_stream_query_from_raw(RawQuery(Some(format!(
            "luxPlaybackUserId={user_id}&luxPlaybackAdmin=1&PlaySessionId={play_session_id}&luxPlaybackTicketVersion=2&luxPlaybackExpires={expires_at}&luxPlaybackSignature={signature}"
        ))));

        let denied = emby_stream_principal(
            &HeaderMap::new(),
            &state,
            &query,
            &item_id,
            Some(&source_id),
        )
        .await;
        assert!(matches!(denied, Err(StatusCode::SERVICE_UNAVAILABLE)));
        let stored_ticket = database
            .find_emby_direct_playback_ticket(&user_id, play_session_id)
            .await?
            .ok_or("direct ticket context was not persisted")?;
        assert!(stored_ticket.revoked_at.is_some());
        sqlx::query("DELETE FROM user_access_blacklist_rules WHERE id = ?")
            .bind("direct-ticket-missing-peer-rule")
            .execute(database.pool())
            .await?;
        database.auth_cache().invalidate_rules();

        let invalid_rule_session_id = "direct-ticket-invalid-ip-rule-session";
        let invalid_rule_expires_at = crate::application::playback::session::unix_timestamp() + 60;
        service
            .register_emby_direct_playback_ticket(
                &user_id,
                invalid_rule_session_id,
                Some("device-id"),
                Some("PlaybackTest"),
                invalid_rule_expires_at,
                crate::application::playback::session::unix_timestamp(),
            )
            .await?;
        sqlx::query(
            "INSERT INTO user_access_blacklist_rules (
                 id, user_id, rule_type, match_value, is_enabled, created_by
             ) VALUES ('direct-ticket-invalid-ip-rule', NULL, 'IP_CIDR', 'not-a-cidr', 1, ?)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await?;
        database.auth_cache().invalidate_rules();
        let invalid_rule_result = service
            .authorize_emby_direct_playback_ticket_with_ip(
                &user_id,
                invalid_rule_session_id,
                invalid_rule_expires_at,
                false,
                Some("192.0.2.1".parse()?),
            )
            .await;
        assert!(matches!(
            invalid_rule_result,
            Err(crate::application::playback::session::WebPlaybackSessionError::AccessRulesUnavailable)
        ));
        let invalid_rule_ticket = database
            .find_emby_direct_playback_ticket(&user_id, invalid_rule_session_id)
            .await?
            .ok_or("invalid-rule ticket context was not persisted")?;
        assert!(invalid_rule_ticket.revoked_at.is_some());

        app_state.shutdown_background_workers().await;
        Ok(())
    }
}

#[cfg(test)]
mod etag_tests {
    use super::if_none_match_matches;
    use axum::http::{HeaderMap, HeaderValue};

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("if-none-match", HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn weak_and_strong_validators_compare_equal() {
        assert!(if_none_match_matches(&headers(r#"W/"abc""#), r#""abc""#));
        assert!(if_none_match_matches(&headers(r#""abc""#), r#"W/"abc""#));
        assert!(if_none_match_matches(
            &headers(r#""other", W/"abc""#),
            r#""abc""#
        ));
        assert!(if_none_match_matches(&headers("*"), r#""abc""#));
        assert!(!if_none_match_matches(&headers(r#""other""#), r#""abc""#));
        assert!(!if_none_match_matches(&HeaderMap::new(), r#""abc""#));
    }
}

/// Wire-format pins for the Lux DTOs that are being moved out of `json!` macros.
///
/// Each test serializes the response body and compares it with the exact bytes the
/// hand-built `serde_json::Value` used to produce, so replacing a `json!` body with a
/// named `Serialize` struct cannot silently reorder keys, drop a `null`, or turn an
/// integer into a float.
#[cfg(test)]
mod lux_dto_tests {
    use super::*;

    fn item_image() -> (String, crate::storage::StoredItemImage) {
        (
            "item-1".to_owned(),
            crate::storage::StoredItemImage {
                id: "img-1".to_owned(),
                item_id: "item-1".to_owned(),
                image_type: "POSTER".to_owned(),
                image_index: 0,
                local_path: "/tmp/poster.jpg".to_owned(),
                file_size: Some(1234),
                content_tag: Some("tag-1".to_owned()),
                source: "TMDB".to_owned(),
                root_path: None,
            },
        )
    }

    #[test]
    fn item_image_response_bytes_are_pinned() {
        let (item_id, image) = item_image();
        assert_eq!(
            serde_json::to_string(&item_image_json(&item_id, &image)).unwrap(),
            r#"{"contentTag":"tag-1","fileSize":1234,"id":"img-1","imageIndex":0,"imageType":"POSTER","itemId":"item-1","language":null,"source":"TMDB","url":"/api/v1/items/item-1/images/poster"}"#
        );
    }

    #[test]
    fn item_image_response_keeps_null_and_index_suffix() {
        let mut image = item_image().1;
        image.image_index = 2;
        image.file_size = None;
        image.content_tag = None;
        assert_eq!(
            serde_json::to_string(&item_image_json("item-1", &image)).unwrap(),
            r#"{"contentTag":null,"fileSize":null,"id":"img-1","imageIndex":2,"imageType":"POSTER","itemId":"item-1","language":null,"source":"TMDB","url":"/api/v1/items/item-1/images/poster/2"}"#
        );
    }

    #[test]
    fn item_metadata_response_bytes_are_pinned() {
        assert_eq!(
            serde_json::to_string(&metadata_json(
                "标题",
                Some("Original Title"),
                None,
                Some(2020),
                Some(r#"["title","overview"]"#),
            ))
            .unwrap(),
            r#"{"lockedFields":["title","overview"],"originalTitle":"Original Title","overview":null,"productionYear":2020,"title":"标题"}"#
        );
    }

    #[test]
    fn item_metadata_response_treats_missing_locked_fields_as_empty() {
        assert_eq!(
            serde_json::to_string(&metadata_json("标题", None, None, None, None)).unwrap(),
            r#"{"lockedFields":[],"originalTitle":null,"overview":null,"productionYear":null,"title":"标题"}"#
        );
    }

    #[test]
    fn danmaku_info_response_bytes_are_pinned() {
        assert_eq!(
            serde_json::to_string(&danmaku_info_json(
                Some("src-1"),
                "/api/v1/items/item-1/danmaku/raw?sourceId=src-1",
            ))
            .unwrap(),
            r#"{"available":true,"format":"BILIBILI_XML","rawUrl":"/api/v1/items/item-1/danmaku/raw?sourceId=src-1","sourceId":"src-1"}"#
        );
        assert_eq!(
            serde_json::to_string(&danmaku_info_json(None, "/api/v1/items/item-1/danmaku/raw"))
                .unwrap(),
            r#"{"available":true,"format":"BILIBILI_XML","rawUrl":"/api/v1/items/item-1/danmaku/raw","sourceId":null}"#
        );
    }

    #[test]
    fn item_image_envelopes_are_pinned() {
        let (item_id, image) = item_image();
        let image = item_image_json(&item_id, &image);
        assert_eq!(
            serde_json::to_string(&ItemImagesResponse {
                images: vec![image],
            })
            .unwrap(),
            r#"{"images":[{"contentTag":"tag-1","fileSize":1234,"id":"img-1","imageIndex":0,"imageType":"POSTER","itemId":"item-1","language":null,"source":"TMDB","url":"/api/v1/items/item-1/images/poster"}]}"#
        );
        let (item_id, image) = item_image();
        assert_eq!(
            serde_json::to_string(&ItemImageSelectResponse {
                image: item_image_json(&item_id, &image),
            })
            .unwrap(),
            r#"{"image":{"contentTag":"tag-1","fileSize":1234,"id":"img-1","imageIndex":0,"imageType":"POSTER","itemId":"item-1","language":null,"source":"TMDB","url":"/api/v1/items/item-1/images/poster"}}"#
        );
    }
}

#[cfg(test)]
mod similar_limit_tests {
    use super::*;

    #[test]
    fn lux_similar_limit_and_page_validation() {
        assert_eq!(lux_similar_limit(None, None), Ok(LUX_SIMILAR_DEFAULT_LIMIT));
        assert_eq!(
            lux_similar_limit(Some("1000"), None),
            Ok(LUX_SIMILAR_MAX_LIMIT)
        );
        assert_eq!(
            lux_similar_limit(Some("1001"), None),
            Err("相似条目分页参数无效")
        );
        assert_eq!(lux_similar_limit(None, Some("20")), Ok(20));
        assert_eq!(lux_similar_limit(Some("20"), Some("20")), Ok(20));
        assert_eq!(
            lux_similar_limit(Some("20"), Some("10")),
            Err("相似条目分页参数无效")
        );
        assert_eq!(lux_similar_page(None), Ok(1));
        assert_eq!(lux_similar_page(Some("2")), Ok(2));
        assert_eq!(lux_similar_page(Some("0")), Err("相似条目分页参数无效"));
    }
}
