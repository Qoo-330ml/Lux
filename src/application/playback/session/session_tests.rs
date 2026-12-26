use std::{os::unix::fs::PermissionsExt, path::Path, sync::Arc};

use super::{
    EMBY_DIRECT_STREAM_TTL_SECONDS, PlaybackAssetAdmission, PlaybackResourceUserState,
    ResourceSigner, SessionStartLocks, apply_server_capabilities, emby_hls_start_key,
    unix_timestamp,
};
use crate::{
    application::{
        libraries::LibraryService,
        playback::{
            decision::{
                PlaybackBitrateLimit, PlaybackCapabilities, PlaybackDecisionInput, PlaybackPlan,
                PlaybackResolutionLimit, PlaybackSourceKind, ServerTier, UnsupportedReason,
            },
            hls::{HlsManager, HlsSegmentContainer, HlsStartOptions},
            session::{
                CreateWebPlaybackSession, WebPlaybackEvent, WebPlaybackPlan,
                WebPlaybackSessionService,
            },
        },
        setup::SetupService,
    },
    config::Config,
    library::LibraryKind,
    storage::{
        NewWebPlaybackSession, PlaybackAdmissionDecision, PlaybackAdmissionDenialReason,
        UserPlaybackPolicy, WebPlaybackEventClaim,
    },
};
use uuid::Uuid;

/// The policy decision with no resolution ceiling.
///
/// The call sites below predate `maxHeight` and keep their three-argument shape; the
/// resolution-aware cases call [`super::choose_plan_for_policy`] directly.
fn choose_plan_for_policy(
    input: PlaybackDecisionInput,
    bitrate: PlaybackBitrateLimit,
    policy: UserPlaybackPolicy,
) -> Result<PlaybackPlan, super::WebPlaybackSessionError> {
    super::choose_plan_for_policy(input, bitrate, PlaybackResolutionLimit::NONE, policy)
}

#[tokio::test]
async fn session_start_locks_serialize_one_source_without_blocking_others() {
    let locks = SessionStartLocks::default();
    let first = locks
        .lock(&emby_hls_start_key("user", "item", "source-a"))
        .await;
    let other = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        locks.lock(&emby_hls_start_key("user", "item", "source-b")),
    )
    .await
    .expect("an unrelated source must not wait for another start");
    drop(other);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            locks.lock(&emby_hls_start_key("user", "item", "source-a")),
        )
        .await
        .is_err(),
        "the same source must serialize its starts"
    );
    drop(first);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        locks.lock(&emby_hls_start_key("user", "item", "source-a")),
    )
    .await
    .expect("a released source start lock is available again");
}

#[test]
fn session_start_keys_keep_their_fields_separate() {
    assert_ne!(
        emby_hls_start_key("user", "item", "source"),
        emby_hls_start_key("user", "item-s", "ource")
    );
    assert_ne!(
        emby_hls_start_key("user", "item", "source"),
        emby_hls_start_key("user-item", "", "source")
    );
}

#[test]
fn legacy_signatures_still_verify_until_the_format_is_retired() {
    let signer = ResourceSigner::random();
    let expires_at = unix_timestamp() + 60;
    let legacy = signer
        .sign_legacy("session-1", "direct", expires_at)
        .expect("sign");
    assert!(signer.verify("session-1", "direct", expires_at, &legacy, unix_timestamp()));
    assert!(!signer.verify("session-2", "direct", expires_at, &legacy, unix_timestamp()));
}

#[test]
fn signature_fields_cannot_be_shifted_by_embedded_newlines() {
    let signer = ResourceSigner::random();
    let expires_at = unix_timestamp() + 60;
    let signature = signer
        .sign("session-1", "direct\n1:x", expires_at)
        .expect("sign");
    assert!(!signer.verify(
        "session-1",
        "direct",
        expires_at,
        &signature,
        unix_timestamp()
    ));
    assert!(signer.verify(
        "session-1",
        "direct\n1:x",
        expires_at,
        &signature,
        unix_timestamp()
    ));
}

#[test]
fn signatures_are_bound_to_the_session_resource_and_expiry() {
    let signer = ResourceSigner::random();
    let expires_at = unix_timestamp() + 60;
    let signature = signer.sign("session-1", "direct", expires_at).unwrap();

    assert!(signer.verify(
        "session-1",
        "direct",
        expires_at,
        &signature,
        unix_timestamp()
    ));
    assert!(!signer.verify(
        "session-2",
        "direct",
        expires_at,
        &signature,
        unix_timestamp()
    ));
    assert!(!signer.verify("session-1", "hls", expires_at, &signature, unix_timestamp()));
    assert!(!signer.verify(
        "session-1",
        "direct",
        expires_at - 1,
        &signature,
        unix_timestamp()
    ));
}

#[test]
fn expired_signatures_are_rejected_before_comparison() {
    let signer = ResourceSigner::random();
    let expires_at = unix_timestamp() - 1;
    let signature = signer.sign("session-1", "direct", expires_at).unwrap();

    assert!(!signer.verify(
        "session-1",
        "direct",
        expires_at,
        &signature,
        unix_timestamp()
    ));
}

#[test]
fn emby_direct_stream_tickets_last_twelve_hours() {
    assert_eq!(EMBY_DIRECT_STREAM_TTL_SECONDS, 12 * 60 * 60);
}

#[test]
fn emby_direct_stream_v2_signature_is_separate_from_legacy_domain() {
    let signer = ResourceSigner::random();
    let expires_at = unix_timestamp() + 60;
    let legacy_resource =
        super::emby_direct_stream_resource("user-1", false, "item-1", "source-1", "session-1");
    let v2_resource =
        super::emby_direct_stream_resource_v2("user-1", false, "item-1", "source-1", "session-1");
    let legacy_signature = signer
        .sign("emby-direct-stream", &legacy_resource, expires_at)
        .unwrap();
    let v2_signature = signer
        .sign("emby-direct-stream", &v2_resource, expires_at)
        .unwrap();

    assert!(signer.verify(
        "emby-direct-stream",
        &legacy_resource,
        expires_at,
        &legacy_signature,
        unix_timestamp()
    ));
    assert!(!signer.verify(
        "emby-direct-stream",
        &v2_resource,
        expires_at,
        &legacy_signature,
        unix_timestamp()
    ));
    assert!(!signer.verify(
        "emby-direct-stream",
        &legacy_resource,
        expires_at,
        &v2_signature,
        unix_timestamp()
    ));
    assert!(v2_resource.starts_with("emby-direct-stream-v2\n2\n"));
}

#[test]
fn server_hardware_capability_does_not_depend_on_the_browser_hint() {
    let normalized = apply_server_capabilities(
        PlaybackCapabilities {
            direct_play: false,
            hls: true,
            video_copy_to_fmp4: false,
            audio_copy_to_fmp4: false,
            hardware_transcode: false,
            software_transcode: true,
        },
        true,
    );

    assert!(normalized.hardware_transcode);
}

#[test]
fn user_policy_skips_remux_and_selects_an_allowed_audio_transcode_tier() {
    let plan = choose_plan_for_policy(
        PlaybackDecisionInput {
            source_kind: PlaybackSourceKind::LocalFile,
            capabilities: PlaybackCapabilities {
                direct_play: false,
                hls: true,
                video_copy_to_fmp4: true,
                audio_copy_to_fmp4: true,
                hardware_transcode: true,
                software_transcode: true,
            },
        },
        PlaybackBitrateLimit::NONE,
        UserPlaybackPolicy {
            can_play: true,
            max_simultaneous_playbacks: 2,
            allow_remux: false,
            allow_audio_transcode: true,
            allow_video_transcode: false,
        },
    );

    assert!(matches!(
        plan,
        Ok(PlaybackPlan::ServerHls {
            tier: ServerTier::AudioTranscode
        })
    ));
}

#[test]
fn user_policy_selects_video_transcode_when_lower_tiers_are_forbidden() {
    let plan = choose_plan_for_policy(
        PlaybackDecisionInput {
            source_kind: PlaybackSourceKind::LocalFile,
            capabilities: PlaybackCapabilities {
                direct_play: false,
                hls: true,
                video_copy_to_fmp4: false,
                audio_copy_to_fmp4: true,
                hardware_transcode: true,
                software_transcode: true,
            },
        },
        PlaybackBitrateLimit::NONE,
        UserPlaybackPolicy {
            can_play: true,
            max_simultaneous_playbacks: 2,
            allow_remux: false,
            allow_audio_transcode: true,
            allow_video_transcode: true,
        },
    );

    assert!(matches!(
        plan,
        Ok(PlaybackPlan::ServerHls {
            tier: ServerTier::HardwareTranscode
        })
    ));
}

#[test]
fn a_ceiling_the_source_exceeds_skips_copy_tiers_even_when_they_are_allowed() {
    let input = PlaybackDecisionInput {
        source_kind: PlaybackSourceKind::LocalFile,
        capabilities: PlaybackCapabilities {
            direct_play: true,
            hls: true,
            video_copy_to_fmp4: true,
            audio_copy_to_fmp4: true,
            hardware_transcode: true,
            software_transcode: true,
        },
    };
    let ceiling = PlaybackBitrateLimit {
        source_bitrate_bps: Some(20_000_000),
        max_bitrate_bps: Some(4_000_000),
    };

    assert!(matches!(
        choose_plan_for_policy(
            input,
            ceiling,
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 2,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        ),
        Ok(PlaybackPlan::ServerHls {
            tier: ServerTier::HardwareTranscode
        })
    ));
    assert!(
        matches!(
            choose_plan_for_policy(
                input,
                ceiling,
                UserPlaybackPolicy {
                    can_play: true,
                    max_simultaneous_playbacks: 2,
                    allow_remux: true,
                    allow_audio_transcode: true,
                    allow_video_transcode: false,
                },
            ),
            Err(super::WebPlaybackSessionError::PlaybackPolicyDenied)
        ),
        "a remux cannot honour the ceiling, so the policy is asked for a re-encode"
    );
    assert!(
        matches!(
            choose_plan_for_policy(
                input,
                PlaybackBitrateLimit {
                    source_bitrate_bps: Some(2_000_000),
                    max_bitrate_bps: Some(4_000_000),
                },
                UserPlaybackPolicy {
                    can_play: true,
                    max_simultaneous_playbacks: 2,
                    allow_remux: true,
                    allow_audio_transcode: true,
                    allow_video_transcode: false,
                },
            ),
            Ok(PlaybackPlan::Direct)
        ),
        "a source already inside the ceiling keeps Direct Play"
    );
}

#[test]
fn a_ceiling_outside_the_accepted_range_is_invalid() {
    let accepted = PlaybackBitrateLimit {
        source_bitrate_bps: None,
        max_bitrate_bps: Some(4_000_000),
    };
    assert!(super::validate_bitrate_limit(accepted).is_ok());
    assert!(super::validate_bitrate_limit(PlaybackBitrateLimit::NONE).is_ok());
    for rejected in [99_999, 200_000_001, 0, -4_000_000] {
        assert!(
            matches!(
                super::validate_bitrate_limit(PlaybackBitrateLimit {
                    source_bitrate_bps: None,
                    max_bitrate_bps: Some(rejected),
                }),
                Err(super::WebPlaybackSessionError::Invalid(_))
            ),
            "{rejected} bps must be rejected at the service boundary"
        );
    }
}

#[test]
fn a_resolution_ceiling_outside_the_accepted_range_is_invalid() {
    let accepted = PlaybackResolutionLimit {
        source_height: Some(2_160),
        max_height: Some(1_080),
    };
    assert!(super::validate_resolution_limit(accepted).is_ok());
    assert!(super::validate_resolution_limit(PlaybackResolutionLimit::NONE).is_ok());
    for rejected in [143, 4_321, 0, -1] {
        assert!(
            matches!(
                super::validate_resolution_limit(PlaybackResolutionLimit {
                    source_height: Some(2_160),
                    max_height: Some(rejected),
                }),
                Err(super::WebPlaybackSessionError::Invalid(_))
            ),
            "{rejected}p must be rejected at the service boundary"
        );
    }
}

#[test]
fn a_resolution_ceiling_the_source_exceeds_skips_copy_tiers() {
    let input = PlaybackDecisionInput {
        source_kind: PlaybackSourceKind::LocalFile,
        capabilities: PlaybackCapabilities {
            direct_play: true,
            hls: true,
            video_copy_to_fmp4: true,
            audio_copy_to_fmp4: true,
            hardware_transcode: true,
            software_transcode: true,
        },
    };
    let resolution = PlaybackResolutionLimit {
        source_height: Some(2_160),
        max_height: Some(1_080),
    };

    assert!(matches!(
        super::choose_plan_for_policy(
            input,
            PlaybackBitrateLimit::NONE,
            resolution,
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 2,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        ),
        Ok(PlaybackPlan::ServerHls {
            tier: ServerTier::HardwareTranscode
        })
    ));
    assert!(
        matches!(
            super::choose_plan_for_policy(
                input,
                PlaybackBitrateLimit::NONE,
                resolution,
                UserPlaybackPolicy {
                    can_play: true,
                    max_simultaneous_playbacks: 2,
                    allow_remux: true,
                    allow_audio_transcode: true,
                    allow_video_transcode: false,
                },
            ),
            Err(super::WebPlaybackSessionError::PlaybackPolicyDenied)
        ),
        "a copy cannot shrink the picture, so the policy is asked for a re-encode"
    );
    assert!(
        matches!(
            super::choose_plan_for_policy(
                input,
                PlaybackBitrateLimit::NONE,
                PlaybackResolutionLimit {
                    source_height: Some(720),
                    max_height: Some(1_080),
                },
                UserPlaybackPolicy {
                    can_play: true,
                    max_simultaneous_playbacks: 2,
                    allow_remux: true,
                    allow_audio_transcode: true,
                    allow_video_transcode: false,
                },
            ),
            Ok(PlaybackPlan::Direct)
        ),
        "a source inside its ceiling keeps the plain decision"
    );
}

#[test]
fn the_statistics_width_follows_the_proportional_scale_rule() {
    assert_eq!(super::scaled_output_width(3_840, 2_160, 1_080), Some(1_920));
    assert_eq!(super::scaled_output_width(1_920, 1_080, 720), Some(1_280));
    assert_eq!(
        super::scaled_output_width(1_920, 1_080, 721),
        Some(1_280),
        "the derived width is rounded down to an even number"
    );
    assert_eq!(super::scaled_output_width(0, 1_080, 720), None);
    assert_eq!(super::scaled_output_width(1_920, 0, 720), None);
    assert_eq!(super::scaled_output_width(1_920, 1_080, 0), None);
}

#[test]
fn user_policy_rejects_all_transcoding_without_affecting_direct_or_strm_rules() {
    let policy = UserPlaybackPolicy {
        can_play: true,
        max_simultaneous_playbacks: 2,
        allow_remux: false,
        allow_audio_transcode: false,
        allow_video_transcode: false,
    };
    let capabilities = PlaybackCapabilities {
        direct_play: false,
        hls: true,
        video_copy_to_fmp4: true,
        audio_copy_to_fmp4: true,
        hardware_transcode: true,
        software_transcode: true,
    };

    assert!(matches!(
        choose_plan_for_policy(
            PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities,
            },
            PlaybackBitrateLimit::NONE,
            policy,
        ),
        Err(super::WebPlaybackSessionError::PlaybackPolicyDenied)
    ));
    assert!(matches!(
        choose_plan_for_policy(
            PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: PlaybackCapabilities {
                    direct_play: true,
                    ..capabilities
                },
            },
            PlaybackBitrateLimit::NONE,
            policy,
        ),
        Ok(PlaybackPlan::Direct)
    ));
    assert!(matches!(
        choose_plan_for_policy(
            PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::Strm,
                capabilities,
            },
            PlaybackBitrateLimit::NONE,
            policy,
        ),
        Ok(PlaybackPlan::Unsupported {
            reason: UnsupportedReason::StrmRequiresDirectPlay,
        })
    ));
    assert!(matches!(
        choose_plan_for_policy(
            PlaybackDecisionInput {
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: PlaybackCapabilities {
                    video_copy_to_fmp4: false,
                    audio_copy_to_fmp4: false,
                    ..capabilities
                },
            },
            PlaybackBitrateLimit::NONE,
            UserPlaybackPolicy {
                allow_remux: false,
                allow_audio_transcode: false,
                allow_video_transcode: true,
                ..policy
            },
        ),
        Err(super::WebPlaybackSessionError::PlaybackPolicyDenied)
    ));
    assert!(
        matches!(
            choose_plan_for_policy(
                PlaybackDecisionInput {
                    source_kind: PlaybackSourceKind::LocalFile,
                    capabilities,
                },
                PlaybackBitrateLimit::NONE,
                UserPlaybackPolicy {
                    allow_remux: false,
                    allow_audio_transcode: false,
                    allow_video_transcode: true,
                    ..policy
                },
            ),
            Err(super::WebPlaybackSessionError::PlaybackPolicyDenied)
        ),
        "video transcoding cannot be allowed when the current HLS output also transcodes audio"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_a_session_revokes_its_playback_tokens() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let owner = setup.complete("Owner", "Owner", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let owner_id = owner.id.to_string();
    let auth = crate::auth::emby::EmbyAuthService::new(database.clone())?;
    for session_id in ["session-a", "session-b"] {
        database
            .insert_web_playback_session(NewWebPlaybackSession {
                id: session_id,
                user_id: &owner_id,
                item_id: &item_id,
                media_source_id: None,
                play_session_id: &format!("lux-web:{session_id}"),
                tier: i64::from(ServerTier::Remux.number()),
                plan: "SERVER_HLS",
                temp_dir: None,
                is_admin: false,
                expires_at: unix_timestamp() + 900,
                now: unix_timestamp(),
            })
            .await?;
    }
    let device = crate::auth::emby::EmbyDeviceInfo {
        client: "Lux Web".to_owned(),
        device: "Browser".to_owned(),
        device_id: Uuid::now_v7().to_string(),
        version: "1".to_owned(),
        user_id: None,
    };
    let mut tokens = Vec::new();
    for session_id in ["session-a", "session-b"] {
        tokens.push(
            auth.issue_playback_token(
                &owner,
                "100",
                session_id,
                &device,
                unix_timestamp() + 900,
                None,
            )
            .await?
            .ok_or("token was not issued")?,
        );
    }
    for token in &tokens {
        assert!(
            auth.resolve_emby_route_token_with_ip(token, None)
                .await?
                .is_some(),
            "a fresh playback token must resolve"
        );
    }

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    service.stop("session-a", &owner_id).await?;

    assert!(
        auth.resolve_emby_route_token_with_ip(&tokens[0], None)
            .await?
            .is_none(),
        "a stopped session must not keep its playback token alive"
    );
    assert!(
        auth.resolve_emby_route_token_with_ip(&tokens[1], None)
            .await?
            .is_some(),
        "stopping one session must leave another session's token alone"
    );
    Ok(())
}

/// An HLS asset request authorizes one stored session row. The access-rule check needs the
/// session's authorization device and client, which are columns of that same row, so the
/// request must not read the row a second time for them.
#[tokio::test]
async fn hls_resource_authorization_reads_the_session_row_once()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let owner = setup.complete("Owner", "Owner", "correct password").await?;
    let owner_id = owner.id.to_string();
    database
        .update_user_playback_policy(
            &owner_id,
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 2,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    let now = unix_timestamp();
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "resource-session",
            user_id: &owner_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:resource-session",
            tier: i64::from(ServerTier::SoftwareTranscode.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: false,
            expires_at: now + 900,
            now,
        })
        .await?;
    assert!(
        database
            .set_web_playback_access_context(
                "resource-session",
                &owner_id,
                Some("browser-device-id"),
                Some("Lux Web"),
                now,
            )
            .await?
    );
    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };

    let resource = "hls:index.m3u8";
    let expires_at = now + 60;
    let signature = service
        .signer
        .sign("resource-session", resource, expires_at)
        .ok_or("the resource signature was not produced")?;
    database.reset_query_count();
    let authorized = service
        .authorize_resource_with_ip("resource-session", resource, expires_at, &signature, None)
        .await?;
    assert_eq!(authorized.session.user_id, owner_id);
    assert_eq!(
        authorized.user,
        Some(PlaybackResourceUserState {
            is_disabled: false,
            is_admin: true,
            can_remote_access: false,
        })
    );
    assert_eq!(
        database.query_count(),
        2,
        "the session+user+policy join and the combined blacklist snapshot"
    );

    // Admission reuses the policy this request already read instead of reading `users` again.
    let session = authorized.session;
    let policy = authorized.policy;
    assert!(
        policy.is_some(),
        "a server-side HLS request authorizes with a playback policy"
    );
    database.reset_query_count();
    let admitted = service
        .admit_playback_session(&session.user_id, &session.play_session_id, policy.as_ref())
        .await?
        .ok_or("the admission must be recorded")?;
    assert_eq!(admitted.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(admitted.active_playback_count, 1);
    assert_eq!(
        database.query_count(),
        3,
        "the stale reclaim, the active count and the upsert"
    );
    Ok(())
}

/// One user, one service and the concurrent playback limit the test picks.
async fn asset_admission_fixture(
    max_simultaneous_playbacks: i64,
) -> Result<
    (
        tempfile::TempDir,
        crate::storage::Database,
        WebPlaybackSessionService,
        String,
    ),
    Box<dyn std::error::Error>,
> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Owner", "Owner", "correct password").await?;
    let user_id = user.id.to_string();
    database
        .update_user_playback_policy(
            &user_id,
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    Ok((temp_dir, database, service, user_id))
}

/// A streaming session requests an asset every few seconds. Inside the re-check interval the
/// admission must only *look*: one read, no write, and the stamp stays where the last full
/// admission put it — otherwise the interval would never expire.
#[tokio::test]
async fn hls_asset_requests_check_the_slot_without_writing_inside_the_interval()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, service, user_id) = asset_admission_fixture(2).await?;
    let play_session_id = "asset-check-play-session";
    let policy = database
        .get_user_playback_policy(&user_id)
        .await?
        .expect("the fixture user exists");
    let started = 1_000_000_i64;

    database.reset_query_count();
    let first = service
        .admit_playback_asset_request_at(&user_id, play_session_id, started, Some(&policy))
        .await?;
    let PlaybackAssetAdmission::Evaluated(result) = first else {
        return Err("the first asset request must run the full admission".into());
    };
    assert_eq!(result.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(result.active_playback_count, 1);
    assert_eq!(
        database.query_count(),
        4,
        "the first request checks the slot, then runs the full admission"
    );
    assert_eq!(
        asset_admission_row(&database, &user_id, play_session_id).await?,
        (started, started),
        "the full admission writes (admitted_at, last_seen_at) at the request time"
    );

    // Seven more segments, four seconds apart: all inside the interval, all write-free.
    for segment in 1..=7 {
        let now = started + segment * 4;
        database.reset_query_count();
        let outcome = service
            .admit_playback_asset_request_at(&user_id, play_session_id, now, Some(&policy))
            .await?;
        assert!(
            matches!(outcome, PlaybackAssetAdmission::Fresh),
            "the segment at {now} is inside the interval"
        );
        assert_eq!(
            database.query_count(),
            1,
            "the segment at {now} must be one read"
        );
        assert_eq!(
            asset_admission_row(&database, &user_id, play_session_id).await?,
            (started, started),
            "the segment at {now} must not write the admission"
        );
    }

    // The segment that crosses the thirty-second interval runs one full admission, which
    // re-opens it.
    database.reset_query_count();
    let crossing = service
        .admit_playback_asset_request_at(&user_id, play_session_id, started + 32, Some(&policy))
        .await?;
    assert!(
        matches!(
            crossing,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision == PlaybackAdmissionDecision::Admitted
        ),
        "the segment crossing the interval re-evaluates the limits"
    );
    assert_eq!(
        database.query_count(),
        4,
        "the crossing request checks the slot, then runs the full admission"
    );
    assert_eq!(
        asset_admission_row(&database, &user_id, play_session_id).await?,
        (started, started + 32),
        "the full admission re-opens the interval at its own request time; admitted_at stays \
         because the slot was never reclaimed"
    );

    // The re-opened interval is exactly thirty seconds long: 29 s later the request is still
    // write-free, 30 s later it re-evaluates again.
    database.reset_query_count();
    assert!(
        matches!(
            service
                .admit_playback_asset_request_at(
                    &user_id,
                    play_session_id,
                    started + 61,
                    Some(&policy)
                )
                .await?,
            PlaybackAssetAdmission::Fresh
        ),
        "one second inside the re-opened interval is fresh"
    );
    assert_eq!(database.query_count(), 1);
    database.reset_query_count();
    assert!(
        matches!(
            service
                .admit_playback_asset_request_at(
                    &user_id,
                    play_session_id,
                    started + 62,
                    Some(&policy)
                )
                .await?,
            PlaybackAssetAdmission::Evaluated(_)
        ),
        "the interval expires exactly thirty seconds after the full admission"
    );
    assert_eq!(database.query_count(), 4);
    Ok(())
}

/// Regression test for the defect the first version had: with a renewal that advances the
/// stamp, no interval ever expires and the limits are never re-evaluated again. Sustained
/// asset requests must produce a periodic full admission.
#[tokio::test]
async fn sustained_asset_requests_re_run_the_full_admission_every_interval()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, service, user_id) = asset_admission_fixture(2).await?;
    let play_session_id = "asset-periodic-play-session";
    let policy = database
        .get_user_playback_policy(&user_id)
        .await?
        .expect("the fixture user exists");
    let started = 1_000_000_i64;

    let mut full_admissions = Vec::new();
    let mut write_free_requests = 0;
    for step in 0..=30 {
        let now = started + step * 4;
        database.reset_query_count();
        match service
            .admit_playback_asset_request_at(&user_id, play_session_id, now, Some(&policy))
            .await?
        {
            PlaybackAssetAdmission::Fresh => {
                write_free_requests += 1;
                assert_eq!(
                    database.query_count(),
                    1,
                    "the write-free request at {now} is one read"
                );
            }
            PlaybackAssetAdmission::Evaluated(result) => {
                assert_eq!(result.decision, PlaybackAdmissionDecision::Admitted);
                full_admissions.push(now);
            }
            PlaybackAssetAdmission::NotFound => {
                return Err("the fixture user must exist".into());
            }
        }
    }
    assert_eq!(
        full_admissions,
        vec![started, started + 32, started + 64, started + 96],
        "a two-minutes stream re-evaluates the limits every interval, not once"
    );
    assert_eq!(write_free_requests, 27);
    for gap in full_admissions.windows(2).map(|pair| pair[1] - pair[0]) {
        assert!(
            (30..=34).contains(&gap),
            "each interval is thirty seconds plus at most one segment ({gap} s)"
        );
    }
    Ok(())
}

/// A revoked `can_play` is refused on the next asset request, not up to an interval later.
#[tokio::test]
async fn a_revoked_can_play_refuses_the_next_asset_request()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, service, user_id) = asset_admission_fixture(2).await?;
    let play_session_id = "asset-revoked-play-session";
    let started = 1_000_000_i64;
    let policy = database
        .get_user_playback_policy(&user_id)
        .await?
        .expect("the fixture user exists");
    let admitted = service
        .admit_playback_asset_request_at(&user_id, play_session_id, started, Some(&policy))
        .await?;
    assert!(
        matches!(
            admitted,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision == PlaybackAdmissionDecision::Admitted
        ),
        "the stream starts admitted"
    );

    // The administrator revokes playback one second into the stream.
    database
        .update_user_playback_policy(
            &user_id,
            UserPlaybackPolicy {
                can_play: false,
                ..policy
            },
        )
        .await?;
    let revoked_policy = database
        .get_user_playback_policy(&user_id)
        .await?
        .expect("the fixture user exists");
    assert!(!revoked_policy.can_play);
    database.reset_query_count();
    let refused = service
        .admit_playback_asset_request_at(
            &user_id,
            play_session_id,
            started + 1,
            Some(&revoked_policy),
        )
        .await?;
    assert!(
        matches!(
            refused,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision
                    == PlaybackAdmissionDecision::Denied(
                        PlaybackAdmissionDenialReason::PlaybackDisabled
                    )
        ),
        "the revoked policy is refused on the next segment, one second after the admission"
    );
    assert_eq!(
        database.query_count(),
        2,
        "the revocation is decided by the full admission (stale reclaim and active count)"
    );
    assert_eq!(
        asset_admission_row(&database, &user_id, play_session_id).await?,
        (started, started),
        "a refusal writes nothing"
    );
    Ok(())
}

/// A user at the limit is refused when the second playback session is created and again at
/// that session's first asset request; a reclaimed slot is refused at its very next request.
#[tokio::test]
async fn a_second_playback_is_refused_and_a_reclaimed_slot_falls_back()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, service, user_id) = asset_admission_fixture(1).await?;
    // `check_playback_admission` (the creation path) reads the wall clock, so this timeline
    // has to be the wall clock too.
    let started = unix_timestamp();
    let policy = database
        .get_user_playback_policy(&user_id)
        .await?
        .expect("the fixture user exists");
    let admitted = service
        .admit_playback_asset_request_at(&user_id, "first-play-session", started, Some(&policy))
        .await?;
    assert!(
        matches!(
            admitted,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision == PlaybackAdmissionDecision::Admitted
        ),
        "the first playback takes the only slot"
    );

    // Session creation calls this before it writes the session row.
    let creation_check = service
        .check_playback_admission(&user_id)
        .await?
        .expect("the fixture user exists");
    assert_eq!(
        creation_check.decision,
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit),
        "the second playback is refused when its session is created"
    );

    // The refused playback never admitted, so its first asset request re-evaluates at once.
    database.reset_query_count();
    let refused = service
        .admit_playback_asset_request_at(&user_id, "second-play-session", started, Some(&policy))
        .await?;
    assert!(
        matches!(
            refused,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision
                    == PlaybackAdmissionDecision::Denied(
                        PlaybackAdmissionDenialReason::ConcurrentLimit
                    )
        ),
        "the second playback's first asset request is refused, not waved through"
    );
    assert_eq!(
        database.query_count(),
        3,
        "there is no fresh slot, so the refusal costs the check plus the full admission"
    );

    // A slot that keeps streaming is refreshed by the full admission, so it stays inside the
    // active set; once it is reclaimed, the next asset request falls back and is refused.
    let re_admitted = service
        .admit_playback_asset_request_at(
            &user_id,
            "first-play-session",
            started + 32,
            Some(&policy),
        )
        .await?;
    assert!(
        matches!(
            re_admitted,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision == PlaybackAdmissionDecision::Admitted
        ),
        "the admitted stream re-evaluates its own slot and keeps it"
    );
    assert!(
        database
            .release_playback_admission(&user_id, "first-play-session", started + 33)
            .await?
    );
    database.reset_query_count();
    let reclaimed = service
        .admit_playback_asset_request_at(
            &user_id,
            "first-play-session",
            started + 34,
            Some(&policy),
        )
        .await?;
    assert!(
        matches!(
            reclaimed,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision == PlaybackAdmissionDecision::Admitted
        ),
        "a reclaimed slot falls back to the full admission, which re-admits below the limit"
    );
    assert_eq!(
        database.query_count(),
        4,
        "the fallback is the slot check plus the full admission"
    );

    // With another playback holding the slot, the same reclaim now refuses the request.
    let second = service
        .admit_playback_asset_request_at(
            &user_id,
            "third-play-session",
            started + 35,
            Some(&policy),
        )
        .await?;
    assert!(
        matches!(
            second,
            PlaybackAssetAdmission::Evaluated(ref result)
                if result.decision
                    == PlaybackAdmissionDecision::Denied(
                        PlaybackAdmissionDenialReason::ConcurrentLimit
                    )
        ),
        "the limit is enforced again after the re-admission"
    );
    Ok(())
}

/// Reads `(admitted_at, last_seen_at)` so a test can prove a request wrote nothing.
async fn asset_admission_row(
    database: &crate::storage::Database,
    user_id: &str,
    play_session_id: &str,
) -> Result<(i64, i64), Box<dyn std::error::Error>> {
    Ok(sqlx::query_as(
        "SELECT admitted_at, last_seen_at FROM playback_admissions
         WHERE user_id = ? AND play_session_id = ?",
    )
    .bind(user_id)
    .bind(play_session_id)
    .fetch_one(database.pool())
    .await?)
}

#[cfg(unix)]
#[tokio::test]
async fn stop_refuses_sessions_owned_by_another_user() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let owner = setup.complete("Owner", "Owner", "correct password").await?;
    let other = crate::auth::users::UserStore::new(database.clone())?
        .create_user("other", "Other", "correct password", false)
        .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let owner_id = owner.id.to_string();
    service
        .database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "owned-session",
            user_id: &owner_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:owned-session",
            tier: i64::from(ServerTier::Remux.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: false,
            expires_at: unix_timestamp() + 900,
            now: unix_timestamp(),
        })
        .await?;

    let error = service
        .stop("owned-session", &other.id.to_string())
        .await
        .expect_err("another user must not stop the session");
    assert!(matches!(error, super::WebPlaybackSessionError::NotFound));
    let stored = service
        .database
        .find_web_playback_session("owned-session")
        .await?
        .expect("session is still stored");
    assert_eq!(stored.state, "ACTIVE");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn stats_are_scoped_to_the_owning_user_and_live_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let owner = setup.complete("Owner", "Owner", "correct password").await?;
    let other = crate::auth::users::UserStore::new(database.clone())?
        .create_user("other", "Other", "correct password", false)
        .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let owner_id = owner.id.to_string();
    let now = unix_timestamp();
    service
        .database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "stats-session",
            user_id: &owner_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:stats-session",
            tier: i64::from(ServerTier::Remux.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: false,
            expires_at: now + 900,
            now,
        })
        .await?;
    service
        .database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "expired-session",
            user_id: &owner_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:expired-session",
            tier: i64::from(ServerTier::Remux.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: false,
            expires_at: now - 1,
            now: now - 900,
        })
        .await?;

    let stats = service.stats("stats-session", &owner_id).await?;
    assert_eq!(stats.session.plan, "SERVER_HLS");
    assert!(
        stats.progress.is_none(),
        "a session without a running FFmpeg has no live progress"
    );

    for (session_id, user_id) in [
        ("stats-session", other.id.to_string()),
        ("expired-session", owner_id.clone()),
        ("unknown-session", owner_id.clone()),
    ] {
        let error = service
            .stats(session_id, &user_id)
            .await
            .expect_err("only the owner's live session exposes statistics");
        assert!(matches!(error, super::WebPlaybackSessionError::NotFound));
    }
    Ok(())
}

/// The admin panel polls this listing every two seconds, so its statement count must not grow
/// with the session count: the rows already carry every stored column the panel renders and
/// the rest of the answer is the in-memory FFmpeg snapshot.
#[cfg(unix)]
#[tokio::test]
async fn admin_transcoding_listing_costs_one_statement_regardless_of_session_count()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let owner = setup.complete("Owner", "Owner", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let owner_id = owner.id.to_string();
    let now = unix_timestamp();
    for (session_id, expires_at) in [
        ("admin-live-a", now + 900),
        ("admin-live-b", now + 900),
        // The reaper may not have collected this one yet; the panel still lists the row but
        // must not report live progress for it.
        ("admin-expired", now - 1),
    ] {
        let play_session_id = format!("lux-web:{session_id}");
        service
            .database
            .insert_web_playback_session(NewWebPlaybackSession {
                id: session_id,
                user_id: &owner_id,
                item_id: &item_id,
                media_source_id: None,
                play_session_id: &play_session_id,
                tier: i64::from(ServerTier::Remux.number()),
                plan: "SERVER_HLS",
                temp_dir: None,
                is_admin: false,
                expires_at,
                now,
            })
            .await?;
    }

    database.reset_query_count();
    let listing = service.live_transcoding_sessions(24).await?;
    assert_eq!(
        database.query_count(),
        1,
        "one poll is one statement: the listing rows carry the session columns the panel \
         shows and the FFmpeg snapshot lives in memory"
    );
    assert_eq!(listing.len(), 3, "all three active rows are listed");
    assert_eq!(
        listing.iter().filter(|session| session.live).count(),
        2,
        "only the rows inside their deadline have a live snapshot"
    );
    for session in &listing {
        assert_eq!(
            session.row.play_session_id,
            format!("lux-web:{}", session.row.session_id),
            "the stored play session id comes from the listing row"
        );
        assert!(session.progress.is_none(), "no FFmpeg was started here");
        assert!(
            session.directory_bytes.is_none(),
            "no session directory exists"
        );
        assert_eq!(session.row.item_title.as_deref(), Some("Playback"));
        assert_eq!(session.row.user_name.as_deref(), Some("Owner"));
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn disabling_server_transcoding_degrades_plans_to_unsupported()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Admin", "Admin", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    let source_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, container, is_default)
         VALUES (?, ?, 'LOCAL_FILE', 'mkv', 1)",
    )
    .bind(&source_id)
    .bind(&item_id)
    .execute(database.pool())
    .await?;
    let service = WebPlaybackSessionService::new(database.clone(), config.config_dir.clone());
    crate::application::transcoding::write_transcoding_settings(
        &database,
        &crate::application::transcoding::TranscodingSettings {
            enabled: false,
            ..crate::application::transcoding::TranscodingSettings::default()
        },
    )
    .await?;
    let user_id = user.id.to_string();
    let transcode_capabilities = PlaybackCapabilities {
        direct_play: false,
        hls: true,
        video_copy_to_fmp4: true,
        audio_copy_to_fmp4: true,
        hardware_transcode: false,
        software_transcode: true,
    };
    let settings = service.transcoding_settings().await;
    let created = service
        .create_with_settings(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-web",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: transcode_capabilities,
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            &settings,
        )
        .await?;
    assert_eq!(
        created.plan,
        WebPlaybackPlan::Unsupported {
            reason: UnsupportedReason::ServerTranscodingDisabled
        }
    );
    assert!(created.id.is_empty(), "no session row is created");
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_playback_sessions")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(stored, 0);

    let direct = service
        .create_with_settings(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-web",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: PlaybackCapabilities {
                    direct_play: true,
                    ..transcode_capabilities
                },
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            &settings,
        )
        .await?;
    assert_eq!(direct.plan, WebPlaybackPlan::Direct);
    Ok(())
}

#[tokio::test]
async fn stopped_events_release_server_hls_resources() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Admin", "Admin", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let script = temp_dir.path().join("fake-ffmpeg");
    tokio::fs::write(
        &script,
        "#!/bin/sh\nset -eu\nmanifest=\"\"\nsegment=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -hls_segment_filename) segment=\"$2\"; shift 2 ;;\n    *.m3u8) manifest=\"$1\"; shift ;;\n    *) shift ;;\n  esac\ndone\ndirectory=$(dirname \"$manifest\")\nmkdir -p \"$directory\"\nprintf '#EXTM3U\\n#EXT-X-MAP:URI=\\\"init.mp4\\\"\\n#EXTINF:1,\\nsegment_000000.m4s\\n' > \"$manifest\"\nprintf init > \"$directory/init.mp4\"\nprintf segment > \"$(printf '%s' \"$segment\" | sed 's/%06d/000000/')\"\n",
    )
    .await?;
    let mut permissions = tokio::fs::metadata(&script).await?.permissions();
    permissions.set_mode(0o700);
    tokio::fs::set_permissions(&script, permissions).await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(
            config.config_dir.clone(),
            script.to_string_lossy().into_owned(),
        ),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let user_id = user.id.to_string();
    service
        .database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "session-1",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:session-1",
            tier: i64::from(ServerTier::Remux.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: true,
            expires_at: unix_timestamp() + 900,
            now: unix_timestamp(),
        })
        .await?;
    service
        .start_hls(
            "session-1",
            ServerTier::Remux,
            Path::new("input.mkv"),
            None,
            None,
        )
        .await?;
    service.wait_for_hls_manifest("session-1").await?;

    let (claim, _) = service
        .claim_event(WebPlaybackEvent {
            session_id: "session-1",
            user_id: &user_id,
            event_id: "stop-1",
            sequence: 1,
            state: "STOPPED",
            position_ticks: 100,
            duration_ticks: Some(1_000),
        })
        .await?;

    assert_eq!(claim, WebPlaybackEventClaim::Accepted);
    assert!(!config.config_dir.join("web-playback/session-1").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn failed_hls_manifest_stops_session_and_removes_resources()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Admin", "Admin", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let user_id = user.id.to_string();
    let now = unix_timestamp();
    service
        .database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "failed-manifest",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-emby:failed-manifest",
            tier: i64::from(ServerTier::Remux.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: true,
            expires_at: now + 900,
            now,
        })
        .await?;
    service
        .start_hls(
            "failed-manifest",
            ServerTier::Remux,
            Path::new("input.mkv"),
            None,
            None,
        )
        .await?;

    assert!(
        service
            .wait_for_hls_manifest("failed-manifest")
            .await
            .is_err()
    );
    let stored = database
        .find_web_playback_session("failed-manifest")
        .await?
        .ok_or("missing failed manifest session")?;
    assert_eq!(stored.state, "FAILED");
    assert!(
        !config
            .config_dir
            .join("web-playback/failed-manifest")
            .exists()
    );
    Ok(())
}

/// A server-side HLS start reads the transcoding policy once: `create` needs it to decide the
/// plan and the start step needs it to configure FFmpeg, and both run for one request.
#[cfg(unix)]
#[tokio::test]
async fn emby_hls_start_reads_the_transcoding_policy_once() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8099".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Admin", "Admin", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    let source_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind)
         VALUES (?, ?, 'LOCAL_FILE')",
    )
    .bind(&source_id)
    .bind(&item_id)
    .execute(database.pool())
    .await?;
    let script = temp_dir.path().join("fake-ffmpeg-hls-start");
    tokio::fs::write(
        &script,
        r##"#!/bin/sh
set -eu
manifest=""
segment=""
while [ "$#" -gt 0 ]; do
  case "$1" in
-hls_segment_filename) segment="$2"; shift 2 ;;
*.m3u8) manifest="$1"; shift ;;
*) shift ;;
  esac
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '#EXTM3U\n#EXT-X-MAP:URI="init.mp4"\n#EXTINF:4,\nsegment_000000.m4s\n' > "$manifest"
printf init > "$directory/init.mp4"
printf segment > "$(printf '%s' "$segment" | sed 's/%06d/000000/')"
while :; do sleep 1; done
"##,
    )
    .await?;
    let mut permissions = tokio::fs::metadata(&script).await?.permissions();
    permissions.set_mode(0o700);
    tokio::fs::set_permissions(&script, permissions).await?;
    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(
            config.config_dir.clone(),
            script.to_string_lossy().into_owned(),
        ),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let user_id = user.id.to_string();

    database.reset_query_count();
    let created = service
        .create_and_start_emby_hls(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-emby",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: PlaybackCapabilities {
                    direct_play: false,
                    hls: true,
                    video_copy_to_fmp4: false,
                    audio_copy_to_fmp4: false,
                    hardware_transcode: false,
                    software_transcode: true,
                },
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            Path::new("input.mkv"),
            Some(1_000_000),
            HlsStartOptions {
                segment_container: HlsSegmentContainer::FragmentedMp4,
                start_time_ticks: None,
                runtime_ticks: Some(600 * 10_000_000),
            },
        )
        .await?;
    assert_eq!(
        database.query_count(),
        4,
        "the user policy, one transcoding policy read, the session insert and the temp dir"
    );
    service.stop(&created.id, &user_id).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn failed_emby_segment_restart_stops_session_and_removes_resources()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Admin", "Admin", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    let source_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind)
         VALUES (?, ?, 'LOCAL_FILE')",
    )
    .bind(&source_id)
    .bind(&item_id)
    .execute(database.pool())
    .await?;

    let script = temp_dir.path().join("fake-ffmpeg-failed-restart");
    tokio::fs::write(
        &script,
        r##"#!/bin/sh
set -eu
manifest=""
segment=""
start_number=0
while [ "$#" -gt 0 ]; do
  case "$1" in
-hls_segment_filename) segment="$2"; shift 2 ;;
-start_number) start_number="$2"; shift 2 ;;
*.m3u8) manifest="$1"; shift ;;
*) shift ;;
  esac
done
if [ "$start_number" -ne 0 ]; then
  exit 1
fi
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '#EXTM3U\n#EXT-X-MAP:URI="init.mp4"\n#EXTINF:4,\nsegment_000000.m4s\n' > "$manifest"
printf init > "$directory/init.mp4"
printf segment > "$(printf '%s' "$segment" | sed 's/%06d/000000/')"
while :; do sleep 1; done
"##,
    )
    .await?;
    let mut permissions = tokio::fs::metadata(&script).await?.permissions();
    permissions.set_mode(0o700);
    tokio::fs::set_permissions(&script, permissions).await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(
            config.config_dir.clone(),
            script.to_string_lossy().into_owned(),
        ),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let user_id = user.id.to_string();
    let created = service
        .create_and_start_emby_hls(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-emby",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: PlaybackCapabilities {
                    direct_play: false,
                    hls: true,
                    video_copy_to_fmp4: false,
                    audio_copy_to_fmp4: false,
                    hardware_transcode: false,
                    software_transcode: true,
                },
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            Path::new("input.mkv"),
            Some(1_000_000),
            HlsStartOptions {
                segment_container: HlsSegmentContainer::FragmentedMp4,
                start_time_ticks: None,
                runtime_ticks: Some(600 * 10_000_000),
            },
        )
        .await?;
    service.wait_for_hls_manifest(&created.id).await?;

    assert!(
        service
            .wait_for_hls_asset(&created.id, "segment_000100.m4s")
            .await
            .is_err()
    );
    let stored = database
        .find_web_playback_session(&created.id)
        .await?
        .ok_or("missing failed segment session")?;
    assert_eq!(stored.state, "FAILED");
    assert!(
        !config
            .config_dir
            .join("web-playback")
            .join(&created.id)
            .exists()
    );

    let replacement = service
        .create_and_start_emby_hls(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-emby",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities: PlaybackCapabilities {
                    direct_play: false,
                    hls: true,
                    video_copy_to_fmp4: false,
                    audio_copy_to_fmp4: false,
                    hardware_transcode: false,
                    software_transcode: true,
                },
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            Path::new("input.mkv"),
            Some(1_000_000),
            HlsStartOptions {
                segment_container: HlsSegmentContainer::FragmentedMp4,
                start_time_ticks: None,
                runtime_ticks: Some(600 * 10_000_000),
            },
        )
        .await?;
    service.wait_for_hls_manifest(&replacement.id).await?;
    service.stop(&replacement.id, &user_id).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn emby_hls_offer_replaces_an_active_session_only_when_the_new_asset_starts()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8098".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let user = setup.complete("Admin", "Admin", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    let source_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback', 'playback', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind)
         VALUES (?, ?, 'LOCAL_FILE')",
    )
    .bind(&source_id)
    .bind(&item_id)
    .execute(database.pool())
    .await?;

    let script = temp_dir.path().join("fake-ffmpeg");
    tokio::fs::write(
        &script,
        r##"#!/bin/sh
set -eu
manifest=""
while [ "$#" -gt 0 ]; do
  case "$1" in
*.m3u8) manifest="$1" ;;
  esac
  shift
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '#EXTM3U\n' > "$manifest"
while :; do sleep 1; done
"##,
    )
    .await?;
    let mut permissions = tokio::fs::metadata(&script).await?.permissions();
    permissions.set_mode(0o700);
    tokio::fs::set_permissions(&script, permissions).await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(
            config.config_dir.clone(),
            script.to_string_lossy().into_owned(),
        ),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let user_id = user.id.to_string();
    let capabilities = PlaybackCapabilities {
        direct_play: false,
        hls: true,
        video_copy_to_fmp4: false,
        audio_copy_to_fmp4: false,
        hardware_transcode: false,
        software_transcode: true,
    };
    let first = service
        .create_and_start_emby_hls(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-emby",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities,
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            Path::new("input.mkv"),
            Some(1_000_000),
            HlsStartOptions {
                segment_container: HlsSegmentContainer::FragmentedMp4,
                start_time_ticks: None,
                runtime_ticks: None,
            },
        )
        .await?;
    assert!(matches!(
        first.plan,
        WebPlaybackPlan::ServerHls {
            tier: ServerTier::SoftwareTranscode
        }
    ));
    service.wait_for_hls_manifest(&first.id).await?;

    let second = service
        .create_and_start_emby_hls(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: true,
                item_id: &item_id,
                media_source_id: &source_id,
                play_session_prefix: "lux-emby",
                source_kind: PlaybackSourceKind::LocalFile,
                capabilities,
                bitrate: PlaybackBitrateLimit::NONE,
                resolution: PlaybackResolutionLimit::NONE,
            },
            Path::new("input.mkv"),
            Some(2_000_000),
            HlsStartOptions {
                segment_container: HlsSegmentContainer::FragmentedMp4,
                start_time_ticks: None,
                runtime_ticks: None,
            },
        )
        .await?;

    let first_before_second_asset = database
        .find_web_playback_session(&first.id)
        .await?
        .expect("first session before second asset");
    assert_eq!(first_before_second_asset.state, "ACTIVE");
    assert!(
        config
            .config_dir
            .join("web-playback")
            .join(&first.id)
            .exists()
    );
    assert!(!service.hls.has_started(&second.id).await?);

    service.wait_for_hls_manifest(&second.id).await?;

    let first_stored = database
        .find_web_playback_session(&first.id)
        .await?
        .expect("first session");
    let second_stored = database
        .find_web_playback_session(&second.id)
        .await?
        .expect("second session");
    assert_eq!(first_stored.state, "STOPPED");
    assert_eq!(second_stored.state, "ACTIVE");
    assert!(
        !config
            .config_dir
            .join("web-playback")
            .join(&first.id)
            .exists()
    );

    Ok(())
}

/// Builds a database with one user, one movie and a session row the reaper must observe.
async fn cleanup_fixture() -> Result<
    (
        tempfile::TempDir,
        Config,
        crate::storage::Database,
        String,
        String,
    ),
    Box<dyn std::error::Error>,
> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = crate::storage::Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let owner = setup.complete("Owner", "Owner", "correct password").await?;
    let library = LibraryService::new(database.clone())
        .create_library("Cleanup", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Cleanup', 'cleanup', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    Ok((temp_dir, config, database, owner.id.to_string(), item_id))
}

async fn insert_cleanup_session(
    database: &crate::storage::Database,
    user_id: &str,
    item_id: &str,
    session_id: &str,
    expires_at: i64,
    last_heartbeat_at: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: session_id,
            user_id,
            item_id,
            media_source_id: None,
            play_session_id: &format!("lux-web:{session_id}"),
            tier: i64::from(ServerTier::Remux.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: false,
            expires_at,
            now: unix_timestamp(),
        })
        .await?;
    // The insert stamps the current heartbeat, so the test rewinds it to make the session
    // reapable.
    sqlx::query("UPDATE web_playback_sessions SET last_heartbeat_at = ? WHERE id = ?")
        .bind(last_heartbeat_at)
        .bind(session_id)
        .execute(database.pool())
        .await?;
    Ok(())
}

async fn session_state(
    database: &crate::storage::Database,
    session_id: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    Ok(
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = ?")
            .bind(session_id)
            .fetch_one(database.pool())
            .await?,
    )
}

/// An idle reaper must not run a reaping pass before its fallback: the old loop ran two
/// queries every five seconds with no session to look at.
#[tokio::test]
async fn an_idle_reaper_does_not_poll() -> Result<(), Box<dyn std::error::Error>> {
    assert!(
        super::WEB_PLAYBACK_IDLE_FALLBACK >= std::time::Duration::from_secs(30),
        "the idle fallback must stay far above the old 5 s poll"
    );
    let (_temp_dir, config, database, _user_id, _item_id) = cleanup_fixture().await?;
    let service = WebPlaybackSessionService::new(database.clone(), config.config_dir.clone());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    database.reset_query_count();
    // Strictly longer than the five second tick this loop used to run.
    tokio::time::sleep(std::time::Duration::from_millis(5_500)).await;
    assert_eq!(
        database.query_count(),
        0,
        "an idle reaper must not query sessions before the idle fallback"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop an idle reaper");
    Ok(())
}

/// An expired session is reaped as soon as its deadline is reached, not on a fixed tick.
#[tokio::test]
async fn a_session_is_reaped_at_its_deadline() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, user_id, item_id) = cleanup_fixture().await?;
    let service = WebPlaybackSessionService::new(database.clone(), config.config_dir.clone());
    // Let the first pass find nothing and compute an empty deadline.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let now = unix_timestamp();
    insert_cleanup_session(
        &database,
        &user_id,
        &item_id,
        "deadline-session",
        now + 1,
        now,
    )
    .await?;
    // The session was created outside the service, so the enqueue wake-up has to stand in.
    super::notify_web_playback_sessions_changed(&service);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while session_state(&database, "deadline-session").await? == "ACTIVE" {
        assert!(
            std::time::Instant::now() < deadline,
            "the session must be stopped once its deadline passed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop the reaper");
    Ok(())
}

/// A stale session found while the reaper sleeps is reaped as soon as the producer wakes it,
/// instead of waiting for the idle fallback.
#[tokio::test]
async fn a_wake_up_reaps_a_stale_session_immediately() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, user_id, item_id) = cleanup_fixture().await?;
    let service = WebPlaybackSessionService::new(database.clone(), config.config_dir.clone());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let now = unix_timestamp();
    insert_cleanup_session(
        &database,
        &user_id,
        &item_id,
        "stale-session",
        now + 900,
        now - super::WEB_PLAYBACK_STALE_AFTER_SECONDS - 10,
    )
    .await?;
    super::notify_web_playback_sessions_changed(&service);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while session_state(&database, "stale-session").await? == "ACTIVE" {
        assert!(
            std::time::Instant::now() < deadline,
            "a wake-up must reap a stale session without waiting for the fallback"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop the reaper");
    Ok(())
}

/// Shutdown must not wait for the idle fallback.
#[tokio::test]
async fn shutdown_stops_the_reaper_without_waiting_for_the_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, _user_id, _item_id) = cleanup_fixture().await?;
    let service = WebPlaybackSessionService::new(database, config.config_dir.clone());
    tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop the idle reaper");
    Ok(())
}

#[tokio::test]
async fn stop_revokes_direct_playback_ticket_alongside_playback_token()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, user_id, item_id) = cleanup_fixture().await?;
    let service = WebPlaybackSessionService::new(database.clone(), config.config_dir.clone());
    let now = unix_timestamp();
    insert_cleanup_session(
        &database,
        &user_id,
        &item_id,
        "stop-ticket-session",
        now + 900,
        now,
    )
    .await?;
    service
        .register_emby_direct_playback_ticket(
            &user_id,
            "lux-web:stop-ticket-session",
            Some("device-1"),
            Some("Lux Android"),
            now + 900,
            now,
        )
        .await?;

    service.stop("stop-ticket-session", &user_id).await?;

    assert_eq!(
        session_state(&database, "stop-ticket-session").await?,
        "STOPPED"
    );
    let ticket = database
        .find_emby_direct_playback_ticket(&user_id, "lux-web:stop-ticket-session")
        .await?
        .ok_or("missing direct playback ticket")?;
    assert!(ticket.revoked_at.is_some());
    tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop the reaper");
    Ok(())
}

#[tokio::test]
async fn reaping_stale_session_revokes_direct_playback_ticket()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, user_id, item_id) = cleanup_fixture().await?;
    let service = WebPlaybackSessionService::new(database.clone(), config.config_dir.clone());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let now = unix_timestamp();
    insert_cleanup_session(
        &database,
        &user_id,
        &item_id,
        "stale-ticket-session",
        now + 900,
        now - super::WEB_PLAYBACK_STALE_AFTER_SECONDS - 10,
    )
    .await?;
    service
        .register_emby_direct_playback_ticket(
            &user_id,
            "lux-web:stale-ticket-session",
            Some("device-1"),
            Some("Lux Android"),
            now + 900,
            now - 30,
        )
        .await?;
    super::notify_web_playback_sessions_changed(&service);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let state = session_state(&database, "stale-ticket-session").await?;
        let ticket = database
            .find_emby_direct_playback_ticket(&user_id, "lux-web:stale-ticket-session")
            .await?
            .ok_or("missing direct playback ticket")?;
        if state != "ACTIVE" && ticket.revoked_at.is_some() {
            assert_eq!(state, "STOPPED");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "reaper must stop stale session and revoke its direct ticket (state={state}, revoked_at={:?})",
            ticket.revoked_at
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop the reaper");
    Ok(())
}

#[tokio::test]
async fn playback_access_rules_use_single_blacklist_query_and_cached_cidr()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, user_id, item_id) = cleanup_fixture().await?;
    let now = unix_timestamp();
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "acl-session",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:acl-session",
            tier: i64::from(ServerTier::Direct.number()),
            plan: "DIRECT",
            temp_dir: None,
            is_admin: false,
            expires_at: now + 900,
            now,
        })
        .await?;
    assert!(
        database
            .set_web_playback_access_context(
                "acl-session",
                &user_id,
                Some("device-1"),
                Some("Lux Web"),
                now,
            )
            .await?
    );
    sqlx::query(
        "INSERT INTO user_access_blacklist_rules (
             id, user_id, rule_type, match_value, is_enabled, created_by
         ) VALUES ('ip-rule-1', ?, 'IP_CIDR', '192.0.2.0/24', 1, ?)",
    )
    .bind(&user_id)
    .bind(&user_id)
    .execute(database.pool())
    .await?;

    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let expires_at = now + 60;
    let signature = service
        .signer
        .sign("acl-session", "direct", expires_at)
        .ok_or("signature")?;

    let allowed_ip: std::net::IpAddr = "198.51.100.10".parse()?;
    database.reset_query_count();
    let verified =
        service.verify_resource_signature("acl-session", "direct", expires_at, &signature)?;
    let authorized = service
        .authorize_verified_resource_with_ip(verified, Some(allowed_ip))
        .await?;
    assert_eq!(authorized.session.id, "acl-session");
    assert_eq!(
        database.query_count(),
        2,
        "1 session+user join + 1 merged blacklist snapshot query"
    );
    assert_eq!(service.ip_cidr_cache.len(), 1);

    // Repeating with another non-matching IP reuses the cached parsed CIDR.
    let verified =
        service.verify_resource_signature("acl-session", "direct", expires_at, &signature)?;
    service
        .authorize_verified_resource_with_ip(verified, Some("198.51.100.11".parse()?))
        .await?;
    assert_eq!(service.ip_cidr_cache.len(), 1);

    // A matching IP stops the session immediately and returns NotActive (410).
    let blocked_ip: std::net::IpAddr = "192.0.2.42".parse()?;
    let verified =
        service.verify_resource_signature("acl-session", "direct", expires_at, &signature)?;
    let denied = service
        .authorize_verified_resource_with_ip(verified, Some(blocked_ip))
        .await;
    assert!(matches!(
        denied,
        Err(super::WebPlaybackSessionError::NotActive)
    ));
    assert_eq!(session_state(&database, "acl-session").await?, "STOPPED");
    Ok(())
}

#[tokio::test]
async fn resource_authorization_reflects_live_demotion_disable_and_policy_revocation()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, config, database, user_id, item_id) = cleanup_fixture().await?;
    let now = unix_timestamp();
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "live-user-session",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:live-user-session",
            tier: i64::from(ServerTier::SoftwareTranscode.number()),
            plan: "SERVER_HLS",
            temp_dir: None,
            is_admin: true,
            expires_at: now + 900,
            now,
        })
        .await?;
    assert!(
        database
            .set_web_playback_access_context(
                "live-user-session",
                &user_id,
                Some("device-1"),
                Some("Lux Web"),
                now,
            )
            .await?
    );
    let service = WebPlaybackSessionService {
        database: database.clone(),
        signer: Arc::new(ResourceSigner::random()),
        hls: HlsManager::new_for_tests(config.config_dir.clone(), "/usr/bin/false".to_owned()),
        start_locks: SessionStartLocks::default(),
        cleanup: Default::default(),
        ip_cidr_cache: Arc::new(crate::auth::cache::ParsedIpCidrCache::default()),
    };
    let expires_at = now + 60;
    let signature = service
        .signer
        .sign("live-user-session", "hls:index.m3u8", expires_at)
        .ok_or("signature")?;

    // Live demotion and remote-access toggle take effect on the very next request.
    sqlx::query("UPDATE users SET is_admin = 0, can_remote_access = 1 WHERE id = ?")
        .bind(&user_id)
        .execute(database.pool())
        .await?;
    let verified = service.verify_resource_signature(
        "live-user-session",
        "hls:index.m3u8",
        expires_at,
        &signature,
    )?;
    let authorized = service
        .authorize_verified_resource_with_ip(verified, None)
        .await?;
    assert_eq!(
        authorized.user,
        Some(PlaybackResourceUserState {
            is_disabled: false,
            is_admin: false,
            can_remote_access: true,
        })
    );

    // Live account disablement is surfaced immediately.
    sqlx::query("UPDATE users SET is_disabled = 1 WHERE id = ?")
        .bind(&user_id)
        .execute(database.pool())
        .await?;
    let verified = service.verify_resource_signature(
        "live-user-session",
        "hls:index.m3u8",
        expires_at,
        &signature,
    )?;
    let authorized = service
        .authorize_verified_resource_with_ip(verified, None)
        .await?;
    assert_eq!(
        authorized.user.map(|state| state.is_disabled),
        Some(true),
        "live disablement must not be cached"
    );

    // Revoking video transcode policy stops the active HLS session immediately.
    sqlx::query("UPDATE users SET is_disabled = 0, allow_video_transcode = 0 WHERE id = ?")
        .bind(&user_id)
        .execute(database.pool())
        .await?;
    let verified = service.verify_resource_signature(
        "live-user-session",
        "hls:index.m3u8",
        expires_at,
        &signature,
    )?;
    let denied = service
        .authorize_verified_resource_with_ip(verified, None)
        .await;
    assert!(matches!(
        denied,
        Err(super::WebPlaybackSessionError::PlaybackPolicyDenied)
    ));
    assert_eq!(
        session_state(&database, "live-user-session").await?,
        "STOPPED"
    );
    Ok(())
}
