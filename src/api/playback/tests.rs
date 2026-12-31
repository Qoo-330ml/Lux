use super::*;

#[cfg(test)]
mod emby_playback_tests {
    use super::{
        EmbyPlaybackInfoRequest, emby_force_transcode_from_raw, emby_hls_asset_kind,
        emby_start_time_hint, is_emby_generation_init_asset, local_item_path,
        parse_emby_playback_info_request, playback_media_source_json, playback_resumed,
    };
    use crate::application::catalog::{CatalogSource, CatalogStream};
    use crate::application::playback::decision::{
        PlaybackDecisionInput, PlaybackPlan, PlaybackSourceKind, ServerTier, choose_plan,
    };
    use crate::application::playback::hls::HlsSegmentContainer;
    use axum::{body::Bytes, extract::RawQuery};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn signed_playback_resources_follow_the_current_administrator_role()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = crate::storage::Database::connect(&config).await?;
        let users = crate::auth::users::UserStore::new(database.clone())?;
        let user = users
            .create_user(
                "signed-resource",
                "Signed Resource",
                "password-for-tests",
                true,
            )
            .await?;
        let user_id = user.id.to_string();
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Signed playback", crate::library::LibraryKind::Movie, false)
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('signed-resource-item', ?, 'MOVIE', 'Signed', 'signed', 'LOCAL_CONFIRMED')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        database
            .insert_web_playback_session(crate::storage::NewWebPlaybackSession {
                id: "signed-resource-session",
                user_id: &user_id,
                item_id: "signed-resource-item",
                media_source_id: None,
                play_session_id: "lux-web:signed-resource-session",
                tier: i64::from(ServerTier::Remux.number()),
                plan: "DIRECT",
                temp_dir: None,
                is_admin: true,
                expires_at: now + 900,
                now,
            })
            .await?;
        let session = database
            .find_web_playback_session("signed-resource-session")
            .await?
            .ok_or("playback session")?;
        assert!(session.is_admin);

        let principal = super::playback_resource_principal(&users, &session, false)
            .await
            .expect("active administrator keeps the resource");
        assert!(principal.is_admin);
        let remote_principal = super::playback_resource_principal(&users, &session, true)
            .await
            .expect("newly created administrator defaults to remote access");
        assert!(remote_principal.is_admin);
        users
            .update_user(
                &user_id,
                crate::auth::users::UserUpdate {
                    can_remote_access: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            super::playback_resource_principal(&users, &session, true)
                .await
                .is_err(),
            "a remote request needs the user's can_remote_access grant"
        );

        users
            .create_user("other-admin", "Other Admin", "password-for-tests", true)
            .await?;
        users
            .update_user(
                &user_id,
                crate::auth::users::UserUpdate {
                    is_admin: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        let principal = super::playback_resource_principal(&users, &session, false)
            .await
            .expect("demoted administrator keeps playback access");
        assert!(
            !principal.is_admin,
            "the stored administrator snapshot must not outlive a demotion"
        );

        users
            .update_user(
                &user_id,
                crate::auth::users::UserUpdate {
                    is_disabled: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            super::playback_resource_principal(&users, &session, false)
                .await
                .is_err(),
            "a disabled user loses signed playback resources"
        );
        Ok(())
    }

    #[test]
    fn local_item_path_joins_root_and_nested_relative_path() {
        assert_eq!(
            local_item_path("/media/movies", "剧场版/示例电影.mkv"),
            (
                Some("/media/movies/剧场版/示例电影.mkv".to_owned()),
                Some("示例电影.mkv".to_owned()),
            )
        );
        assert_eq!(
            local_item_path("/media/strm", "show/S01E01.strm"),
            (
                Some("/media/strm/show/S01E01.strm".to_owned()),
                Some("S01E01.strm".to_owned()),
            )
        );
    }

    #[test]
    fn playback_media_source_json_carries_streams_and_never_external_urls() {
        let mut source = profile_source("mkv", "hevc", "aac");
        source.size = Some(1_234);
        source.bitrate = Some(8_000_000);
        source.duration_ticks = Some(72_000_000_000);
        let value = playback_media_source_json("item-1", &source);
        assert_eq!(value["Container"], "mkv");
        assert_eq!(value["Size"], 1_234);
        assert_eq!(value["Bitrate"], 8_000_000);
        assert_eq!(value["RunTimeTicks"], 72_000_000_000_i64);
        assert_eq!(value["Protocol"], "File");
        assert_eq!(value["Type"], "Default");
        assert_eq!(value["MediaStreams"][0]["Type"], "Video");
        assert_eq!(value["MediaStreams"][0]["Codec"], "hevc");
        assert_eq!(value["MediaStreams"][1]["Type"], "Audio");

        let mut strm = profile_source("mkv", "hevc", "aac");
        strm.source_kind = "STRM_URL".to_owned();
        strm.external_url = Some("https://example.invalid/a.mkv?token=secret".to_owned());
        let rendered = playback_media_source_json("item-1", &strm).to_string();
        assert!(!rendered.contains("example.invalid"));
        assert!(!rendered.contains("token=secret"));
    }

    fn profile_source(container: &str, video_codec: &str, audio_codec: &str) -> CatalogSource {
        CatalogSource {
            id: "source-1".to_owned(),
            source_kind: "LOCAL_FILE".to_owned(),
            container: Some(container.to_owned()),
            size: None,
            external_url: None,
            edition_name: None,
            quality_label: None,
            bitrate: None,
            duration_ticks: None,
            is_default: true,
            file_name: None,
            probe_status: "READY".to_owned(),
            streams: vec![
                CatalogStream {
                    index: 0,
                    stream_type: "VIDEO".to_owned(),
                    codec: Some(video_codec.to_owned()),
                    language: None,
                    title: None,
                    is_external: false,
                    is_default: true,
                    is_forced: false,
                    details: BTreeMap::new(),
                },
                CatalogStream {
                    index: 1,
                    stream_type: "AUDIO".to_owned(),
                    codec: Some(audio_codec.to_owned()),
                    language: None,
                    title: None,
                    is_external: false,
                    is_default: true,
                    is_forced: false,
                    details: BTreeMap::new(),
                },
            ],
            chapters: Vec::new(),
        }
    }

    #[test]
    fn emby_hls_asset_kind_uses_bounded_categories() {
        assert_eq!(emby_hls_asset_kind("index.m3u8"), "manifest");
        assert_eq!(emby_hls_asset_kind("init.mp4"), "initialization");
        assert_eq!(emby_hls_asset_kind("init_000001.mp4"), "initialization");
        assert_eq!(
            emby_hls_asset_kind("generation_000001_init.mp4"),
            "initialization"
        );
        assert_eq!(emby_hls_asset_kind("segment_000001.m4s"), "segment");
        assert_eq!(emby_hls_asset_kind("segment_000001.ts"), "segment");
        assert_eq!(
            emby_hls_asset_kind("generation_000001_segment_000001.m4s"),
            "segment"
        );
        assert_eq!(
            emby_hls_asset_kind("generation_000001_segment_000001.ts"),
            "segment"
        );
        assert_eq!(emby_hls_asset_kind("unexpected.bin"), "other");
    }

    #[test]
    fn playback_info_request_selects_copy_and_transcode_tiers() {
        let remux = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "EnableDirectPlay": false,
                "EnableDirectStream": true,
                "EnableTranscoding": true,
                "AllowVideoStreamCopy": true,
                "AllowAudioStreamCopy": true
            }"#,
        ))
        .expect("valid PlaybackInfo request");
        assert_eq!(
            choose_plan(PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: remux.playback_capabilities_for_source(None),
            }),
            PlaybackPlan::ServerHls {
                tier: ServerTier::Remux,
            }
        );

        let audio_transcode = EmbyPlaybackInfoRequest {
            enable_direct_play: Some(false),
            enable_direct_stream: Some(true),
            enable_transcoding: Some(true),
            allow_video_stream_copy: Some(true),
            allow_audio_stream_copy: Some(false),
            ..EmbyPlaybackInfoRequest::default()
        };
        assert_eq!(
            choose_plan(PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: audio_transcode.playback_capabilities_for_source(None),
            }),
            PlaybackPlan::ServerHls {
                tier: ServerTier::AudioTranscode,
            }
        );
    }

    #[test]
    fn empty_playback_info_body_keeps_direct_play_compatibility() {
        let request = parse_emby_playback_info_request(&Bytes::new())
            .expect("empty PlaybackInfo body is valid");
        assert!(!request.requests_server_transcoding(false));
    }

    #[test]
    fn playing_after_pause_is_reported_as_resume() {
        let previous = crate::storage::StoredPlaybackSession {
            id: "session".to_owned(),
            user_id: "user".to_owned(),
            item_id: "item".to_owned(),
            media_source_id: None,
            play_session_id: "play".to_owned(),
            device_id: "device".to_owned(),
            client: None,
            device_name: None,
            client_version: None,
            device_type: None,
            remote_ip: None,
            state: "PAUSED".to_owned(),
            position_ticks: 100,
            duration_ticks: Some(1_000),
            is_paused: true,
            started_at: 1,
            last_event_at: 1,
        };

        assert!(playback_resumed(Some(&previous), "PLAYING"));
        assert!(!playback_resumed(Some(&previous), "PAUSED"));
        assert!(!playback_resumed(None, "PLAYING"));
    }

    #[test]
    fn transcode_flag_without_direct_play_flag_requests_server_transcoding() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "EnableTranscoding": true,
                "EnableDirectStream": false,
                "AllowVideoStreamCopy": false,
                "AllowAudioStreamCopy": false
            }"#,
        ))
        .expect("valid PlaybackInfo request");
        assert!(request.requests_server_transcoding(false));
    }

    #[test]
    fn device_profile_uses_hls_when_direct_play_profile_does_not_match() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "MediaSourceId": "source-1",
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        let source = profile_source("mkv", "hevc", "aac");
        assert!(request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn url_strm_does_not_request_server_transcoding_for_filebar_profile() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid FileBar-shaped DeviceProfile request");
        let mut source = profile_source("strm", "h264", "eac3");
        source.source_kind = "STRM_URL".to_owned();

        assert!(!request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn direct_play_profile_matches_matroska_container_aliases() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        let source = profile_source("matroska,webm", "h264", "aac");

        assert!(!request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn device_profile_accepts_string_max_audio_channels() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "TranscodingProfiles": [{
                        "MaxAudioChannels": "6"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");

        assert_eq!(
            request
                .device_profile
                .expect("DeviceProfile")
                .transcoding_profiles[0]
                .max_audio_channels,
            Some(6)
        );
    }

    #[test]
    fn device_profile_can_override_direct_play_flag_when_transcoding_is_enabled() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "EnableDirectPlay": true,
                "EnableDirectStream": true,
                "EnableTranscoding": true,
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Protocol": "hls",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid PlaybackInfo request");
        let source = profile_source("mkv", "hevc", "aac");
        assert!(request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn unknown_source_codecs_do_not_count_as_a_direct_play_mismatch() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Protocol": "hls",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid PlaybackInfo request");
        let mut source = profile_source("mkv", "h264", "aac");
        source.probe_status = "PENDING".to_owned();
        source.streams.clear();

        assert!(!request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn device_profile_disables_video_copy_for_an_incompatible_transcoding_codec() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "EnableDirectPlay": true,
                "EnableDirectStream": true,
                "EnableTranscoding": true,
                "AllowVideoStreamCopy": true,
                "AllowAudioStreamCopy": true,
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Protocol": "hls",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid PlaybackInfo request");
        let source = profile_source("mkv", "hevc", "aac");
        assert_eq!(
            choose_plan(PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: request.playback_capabilities_for_source(Some(&source)),
            }),
            PlaybackPlan::ServerHls {
                tier: ServerTier::HardwareTranscode,
            }
        );
    }

    #[test]
    fn device_profile_keeps_direct_play_when_profile_matches() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv,mp4",
                        "VideoCodec": "h264,hevc",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        let source = profile_source("mkv", "hevc", "aac");
        assert!(!request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn device_profile_only_request_transcodes_unsupported_audio_with_default_flags() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        let source = profile_source("mkv", "h264", "dts");

        assert!(request.requests_server_transcoding_for_source(false, &source));
        assert_eq!(
            choose_plan(PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: request.playback_capabilities_for_source(Some(&source)),
            }),
            PlaybackPlan::ServerHls {
                tier: ServerTier::AudioTranscode,
            }
        );
    }

    #[test]
    fn device_profile_only_request_respects_streaming_bitrate_limit() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "MaxStreamingBitrate": 8000000,
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        let mut source = profile_source("mkv", "h264", "aac");
        source.bitrate = Some(13_912_978);

        assert!(request.requests_server_transcoding_for_source(false, &source));
        assert_eq!(
            choose_plan(PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: request.playback_capabilities_for_source(Some(&source)),
            }),
            PlaybackPlan::ServerHls {
                tier: ServerTier::HardwareTranscode,
            }
        );
    }

    #[test]
    fn unqualified_hls_profile_defaults_to_mpeg_ts() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "TranscodingProfiles": [{
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");

        assert_eq!(
            request.selected_hls_container(&profile_source("mkv", "hevc", "aac")),
            Ok(HlsSegmentContainer::MpegTs)
        );
    }

    #[test]
    fn explicit_hls_profile_container_selects_fragmented_mp4() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");

        assert_eq!(
            request.selected_hls_container(&profile_source("mkv", "hevc", "aac")),
            Ok(HlsSegmentContainer::FragmentedMp4)
        );
    }

    #[test]
    fn conflicting_segment_container_hints_are_rejected() {
        let mut request = EmbyPlaybackInfoRequest::default();
        request.apply_query_parameters(&RawQuery(Some(
            "SegmentContainer=ts&TranscodingContainer=mp4".to_owned(),
        )));

        assert!(
            request
                .selected_hls_container(&profile_source("mkv", "hevc", "aac"))
                .is_err()
        );
    }

    #[test]
    fn device_profile_streaming_bitrate_limit_is_used_as_fallback() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "MaxStreamingBitrate": 8000000,
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        let mut source = profile_source("mkv", "h264", "aac");
        source.bitrate = Some(13_912_978);

        assert!(request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn max_streaming_bitrate_query_parameter_is_read() {
        let mut request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mkv",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        request.apply_query_parameters(&RawQuery(Some("MaxStreamingBitrate=8000000".to_owned())));
        let mut source = profile_source("mkv", "h264", "aac");
        source.bitrate = Some(13_912_978);

        assert!(request.requests_server_transcoding_for_source(false, &source));
    }

    #[test]
    fn start_time_ticks_query_parameter_is_read() {
        let mut request = EmbyPlaybackInfoRequest::default();
        request.apply_query_parameters(&RawQuery(Some("StartTimeTicks=12345678".to_owned())));

        assert_eq!(request.start_time_ticks, Some(12_345_678));
    }

    #[test]
    fn start_time_hint_rejects_non_positive_and_out_of_range_positions() {
        assert_eq!(emby_start_time_hint(0, Some(100)), None);
        assert_eq!(emby_start_time_hint(-1, Some(100)), None);
        assert_eq!(emby_start_time_hint(100, Some(100)), None);
        assert_eq!(emby_start_time_hint(101, Some(100)), None);
        assert_eq!(emby_start_time_hint(i64::MAX, Some(100)), None);
        assert_eq!(emby_start_time_hint(99, Some(100)), Some(99));
        assert_eq!(emby_start_time_hint(101, None), Some(101));
    }

    #[test]
    fn recognizes_only_valid_internal_emby_generation_init_names() {
        assert!(is_emby_generation_init_asset("generation_000123_init.mp4"));
        assert!(!is_emby_generation_init_asset("generation_123_init.mp4"));
        assert!(!is_emby_generation_init_asset(
            "../generation_000123_init.mp4"
        ));
        assert!(!is_emby_generation_init_asset("init.mp4"));
    }

    #[test]
    fn force_transcode_query_overrides_direct_play_request() {
        let request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "EnableDirectPlay": true,
                "EnableDirectStream": true
            }"#,
        ))
        .expect("valid PlaybackInfo request");
        assert!(request.requests_server_transcoding(true));
    }

    #[test]
    fn force_transcode_query_only_accepts_true_values() {
        assert!(emby_force_transcode_from_raw(&RawQuery(Some(
            "forceTranscode=true".to_owned(),
        ))));
        assert!(emby_force_transcode_from_raw(&RawQuery(Some(
            "ForceTranscode=1".to_owned(),
        ))));
        assert!(!emby_force_transcode_from_raw(&RawQuery(Some(
            "forceTranscode=false".to_owned(),
        ))));
    }

    #[test]
    fn playback_flags_are_read_from_standard_query_parameters() {
        let mut request = parse_emby_playback_info_request(&Bytes::from_static(
            br#"{
                "DeviceProfile": {
                    "DirectPlayProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Type": "Video"
                    }],
                    "TranscodingProfiles": [{
                        "Container": "mp4",
                        "VideoCodec": "h264",
                        "AudioCodec": "aac",
                        "Protocol": "hls",
                        "Type": "Video"
                    }]
                }
            }"#,
        ))
        .expect("valid DeviceProfile request");
        request.apply_query_parameters(&RawQuery(Some(
            "EnableDirectPlay=false&EnableDirectStream=false&EnableTranscoding=true&AllowVideoStreamCopy=false&AllowAudioStreamCopy=false"
                .to_owned(),
        )));

        let source = profile_source("mkv", "hevc", "aac");
        assert!(request.requests_server_transcoding(false));
        assert_eq!(
            choose_plan(PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: request.playback_capabilities_for_source(Some(&source)),
            }),
            PlaybackPlan::ServerHls {
                tier: ServerTier::HardwareTranscode,
            }
        );
    }

    #[test]
    fn signed_asset_urls_outlive_one_heartbeat_window() {
        use super::web_playback_resource_expiry;
        use crate::application::playback::session::{
            ResourceSigner, WEB_PLAYBACK_SESSION_TTL_SECONDS,
        };

        let signer = ResourceSigner::random();
        let expires_at = web_playback_resource_expiry();
        let signature = signer
            .sign("session-1", "hls:segment_000000.m4s", expires_at)
            .expect("resource signature");
        // A playlist fetched at playback start is still usable after the first session window.
        assert!(signer.verify(
            "session-1",
            "hls:segment_000000.m4s",
            expires_at,
            &signature,
            crate::application::playback::session::unix_timestamp()
                + WEB_PLAYBACK_SESSION_TTL_SECONDS
                + 60,
        ));
    }
}

#[cfg(test)]
mod playback_duration_tests {
    use super::{emby_playback_event_duration_ticks, is_plain_progress_tick};
    use crate::storage::{Database, StoredPlaybackSession, test_database};

    /// Seeds one catalog-visible movie plus its media sources.
    ///
    /// `sources` is `(source id, is_default, duration_ticks)`; every source gets a present
    /// filesystem entry because the item detail projection only exposes those.
    async fn seed_movie(
        database: &Database,
        runtime_ticks: Option<i64>,
        sources: &[(&str, bool, Option<i64>)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('duration-lib', 'Duration', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('duration-root', 'duration-lib', '/media/duration', '/media/duration', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES ('duration-movie', 'duration-lib', 'MOVIE', 'Duration', 'duration', ?,
                       'LOCAL_CONFIRMED', 1)",
        )
        .bind(runtime_ticks)
        .execute(database.pool())
        .await?;
        for (source_id, is_default, duration_ticks) in sources {
            let entry_id = format!("{source_id}-entry");
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES (?, 'duration-root', ?, 'FILE', 1, 1, 'generation', 0)",
            )
            .bind(&entry_id)
            .bind(format!("{source_id}.mkv"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default, duration_ticks
                 ) VALUES (?, 'duration-movie', 'LOCAL_FILE', ?, ?, ?)",
            )
            .bind(source_id)
            .bind(&entry_id)
            .bind(i64::from(*is_default))
            .bind(duration_ticks)
            .execute(database.pool())
            .await?;
        }
        Ok(())
    }

    fn stored_session(
        item_id: &str,
        media_source_id: Option<&str>,
        state: &str,
        duration_ticks: Option<i64>,
    ) -> StoredPlaybackSession {
        StoredPlaybackSession {
            id: "duration-session".to_owned(),
            user_id: "duration-user".to_owned(),
            item_id: item_id.to_owned(),
            media_source_id: media_source_id.map(str::to_owned),
            play_session_id: "duration-play-session".to_owned(),
            device_id: "duration-device".to_owned(),
            client: None,
            device_name: None,
            client_version: None,
            device_type: None,
            remote_ip: None,
            state: state.to_owned(),
            position_ticks: 100,
            duration_ticks,
            is_paused: false,
            started_at: 1,
            last_event_at: 2,
        }
    }

    /// Resolves one callback that has no stored play session yet.
    async fn resolve_cold(
        database: &Database,
        media_source_id: Option<&str>,
        client_ticks: Option<i64>,
    ) -> Option<i64> {
        emby_playback_event_duration_ticks(
            database,
            "duration-movie",
            media_source_id,
            None,
            true,
            client_ticks,
        )
        .await
    }

    /// Resolves one callback against an existing session.
    async fn resolve_with_session(
        database: &Database,
        media_source_id: Option<&str>,
        previous: &StoredPlaybackSession,
        plain_progress_tick: bool,
        client_ticks: Option<i64>,
    ) -> Option<i64> {
        emby_playback_event_duration_ticks(
            database,
            "duration-movie",
            media_source_id,
            Some(previous),
            plain_progress_tick,
            client_ticks,
        )
        .await
    }

    #[tokio::test]
    async fn a_plain_progress_tick_reuses_the_stored_duration_without_reading_the_catalog()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        seed_movie(
            &database,
            Some(5_000),
            &[("duration-source", true, Some(5_000))],
        )
        .await?;
        let previous = stored_session(
            "duration-movie",
            Some("duration-source"),
            "PLAYING",
            Some(5_000),
        );

        database.reset_query_count();
        let ticks = resolve_with_session(
            &database,
            Some("duration-source"),
            &previous,
            true,
            Some(800),
        )
        .await;
        assert_eq!(ticks, Some(5_000));
        assert_eq!(
            database.query_count(),
            0,
            "a plain progress tick must not query for the duration its play session already stored"
        );

        // A session for another item must not lend its duration to this callback.
        let foreign = stored_session(
            "other-movie",
            Some("duration-source"),
            "PLAYING",
            Some(1_000),
        );
        database.reset_query_count();
        let ticks =
            resolve_with_session(&database, Some("duration-source"), &foreign, true, None).await;
        assert_eq!(ticks, Some(5_000));
        assert_eq!(
            database.query_count(),
            1,
            "a foreign session falls back to the single narrow catalog read"
        );
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_different_media_source_falls_back_to_the_catalog()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        seed_movie(
            &database,
            None,
            &[
                ("duration-source", true, Some(5_000)),
                ("duration-alt-source", false, Some(6_000)),
            ],
        )
        .await?;
        let previous = stored_session(
            "duration-movie",
            Some("duration-source"),
            "PLAYING",
            Some(5_000),
        );

        database.reset_query_count();
        let ticks = resolve_with_session(
            &database,
            Some("duration-alt-source"),
            &previous,
            true,
            None,
        )
        .await;
        assert_eq!(
            ticks,
            Some(6_000),
            "the stored duration belongs to the source the earlier tick reported"
        );
        assert_eq!(
            database.query_count(),
            1,
            "a source switch has to read the catalog duration of the new source"
        );
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_state_change_reads_the_catalog_even_with_a_stored_duration()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        seed_movie(
            &database,
            Some(5_000),
            &[("duration-source", true, Some(5_000))],
        )
        .await?;
        // The catalog runtime arrived only after this "client" duration was stored.
        let stored_client_duration = stored_session(
            "duration-movie",
            Some("duration-source"),
            "PLAYING",
            Some(800),
        );

        database.reset_query_count();
        let ticks = resolve_with_session(
            &database,
            Some("duration-source"),
            &stored_client_duration,
            false,
            Some(800),
        )
        .await;
        assert_eq!(
            ticks,
            Some(5_000),
            "a start, pause, resume or stop must correct a stored value from the catalog"
        );
        assert_eq!(
            database.query_count(),
            1,
            "a state change reads the catalog with one narrow statement"
        );
        database.close().await;
        Ok(())
    }

    #[test]
    fn only_a_repeated_state_counts_as_a_plain_progress_tick() {
        let playing = stored_session(
            "duration-movie",
            Some("duration-source"),
            "PLAYING",
            Some(1),
        );
        let paused = stored_session("duration-movie", Some("duration-source"), "PAUSED", Some(1));

        assert!(is_plain_progress_tick(Some(&playing), "PLAYING"));
        assert!(is_plain_progress_tick(Some(&paused), "PAUSED"));
        assert!(
            !is_plain_progress_tick(Some(&playing), "PAUSED"),
            "pausing is a state change"
        );
        assert!(
            !is_plain_progress_tick(Some(&paused), "PLAYING"),
            "resuming is a state change"
        );
        assert!(
            !is_plain_progress_tick(Some(&playing), "STOPPED"),
            "stopping is a state change"
        );
        assert!(
            !is_plain_progress_tick(None, "STOPPED"),
            "a stop without a stored session is still a state change"
        );
        assert!(
            !is_plain_progress_tick(None, "PLAYING"),
            "a start without a stored session is a state change"
        );
    }

    #[tokio::test]
    async fn the_catalog_duration_wins_over_the_client_reported_ticks()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        seed_movie(
            &database,
            Some(5_000),
            &[("duration-source", true, Some(5_000))],
        )
        .await?;

        database.reset_query_count();
        let ticks = resolve_cold(&database, None, Some(800)).await;
        assert_eq!(
            ticks,
            Some(5_000),
            "a growing playlist length must not replace the catalog runtime"
        );
        assert_eq!(
            database.query_count(),
            1,
            "the catalog duration is one narrow statement, not a full item detail load"
        );
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn the_source_duration_fallbacks_match_the_item_detail_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        seed_movie(
            &database,
            None,
            &[
                ("duration-zero-source", false, Some(0)),
                ("duration-default-source", true, Some(3_000)),
                ("duration-extra-source", false, Some(4_000)),
            ],
        )
        .await?;

        assert_eq!(
            resolve_cold(&database, Some("duration-extra-source"), None).await,
            Some(4_000),
            "the requested media source wins while it has a usable duration"
        );
        assert_eq!(
            resolve_cold(&database, Some("duration-zero-source"), Some(800)).await,
            Some(3_000),
            "a zero reported duration falls back to the default source, not the client"
        );
        assert_eq!(
            resolve_cold(&database, None, None).await,
            Some(3_000),
            "without a requested source the default source wins"
        );
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn the_client_duration_is_the_last_resort() -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        seed_movie(&database, None, &[]).await?;

        assert_eq!(
            resolve_cold(&database, None, Some(800)).await,
            Some(800),
            "the client duration is used only when the catalog knows none"
        );
        assert_eq!(resolve_cold(&database, None, Some(0)).await, None);
        assert_eq!(resolve_cold(&database, None, None).await, None);
        database.close().await;
        Ok(())
    }
}

#[cfg(test)]
mod playback_probe_selection_tests {
    use super::playback_source_missing_media_info;
    use crate::application::catalog::CatalogSource;

    fn source(source_kind: &str, probe_status: &str) -> CatalogSource {
        CatalogSource {
            id: "source".to_owned(),
            source_kind: source_kind.to_owned(),
            file_name: Some("Movie.mkv".to_owned()),
            container: Some("mkv".to_owned()),
            size: Some(10),
            external_url: None,
            edition_name: None,
            quality_label: None,
            bitrate: None,
            duration_ticks: None,
            is_default: true,
            probe_status: probe_status.to_owned(),
            streams: Vec::new(),
            chapters: Vec::new(),
        }
    }

    #[test]
    fn only_pending_local_sources_are_probed_before_playback() {
        assert!(playback_source_missing_media_info(&source(
            "LOCAL_FILE",
            "PENDING"
        )));
        for status in ["READY", "FAILED", "NOT_CONFIGURED"] {
            assert!(
                !playback_source_missing_media_info(&source("LOCAL_FILE", status)),
                "{status} sources read their stored media information"
            );
        }
        assert!(
            !playback_source_missing_media_info(&source("STRM_URL", "PENDING")),
            "STRM sources keep their non-blocking plugin probe"
        );
    }
}
