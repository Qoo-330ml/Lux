use super::*;

#[cfg(test)]
mod tests {
    #[test]
    fn probe_error_prefers_the_cause_over_ffmpeg_closing_lines() {
        let stderr = "Failed to open VAAPI device /dev/dri/renderD128: Permission denied\n\
                      [out#0/null @ 0x1] Nothing was written into output file, because at least one of its streams received no packets.\n";
        let message = sanitize_probe_error(stderr);
        assert!(message.contains("Permission denied"), "{message}");
        assert!(!message.contains("Nothing was written"), "{message}");
        assert_eq!(
            sanitize_probe_error("Conversion failed!\n"),
            "Conversion failed!"
        );
        assert_eq!(sanitize_probe_error(""), "FFmpeg 未给出错误信息");
    }

    use std::{
        path::{Path, PathBuf},
        sync::Arc,
        time::{Duration, Instant},
    };

    use tokio::sync::Mutex;

    use super::{
        HLS_SEGMENT_DURATION_TICKS, HlsError, HlsSegmentContainer, HlsStartOptions,
        SESSION_QUOTA_CACHE_TTL, ServerTier, SessionQuotaCache, asset_segment_number,
        emby_init_segment_number, ffmpeg_args, ffmpeg_args_for_output, ffmpeg_args_with_audio,
        ffmpeg_args_with_timeline, hls_segment_path, hls_start_number, is_valid_asset,
        sanitize_probe_error, vod_manifest,
    };

    fn fake_process(directory: PathBuf, total_bytes: Option<u64>) -> super::HlsProcess {
        super::HlsProcess {
            directory: directory.clone(),
            initial_manifest: directory.join("index.m3u8"),
            runtime_ticks: None,
            specification: super::HlsProcessSpecification {
                input: PathBuf::from("/media/movie.mkv"),
                tier: ServerTier::Remux,
                video_bitrate: None,
                audio_stream_index: None,
                emby_vod: false,
                segment_container: HlsSegmentContainer::MpegTs,
                encoding: super::FfmpegEncodingOptions::default(),
            },
            state: Mutex::new(super::HlsProcessState {
                child: None,
                generation: 0,
                emby_segment_generations: std::collections::HashMap::new(),
                init: directory.join("init.mp4"),
                manifest: directory.join("index.m3u8"),
                permit: None,
                segment_start_number: 0,
                started: false,
                stopping: false,
                stopped: false,
            }),
            restart: Mutex::new(()),
            quota: Mutex::new(super::SessionQuotaCache {
                checked_at: total_bytes.map(|_| Instant::now()),
                total_bytes: total_bytes.unwrap_or_default(),
            }),
            progress: Arc::new(Mutex::new(super::HlsProgressSnapshot::default())),
            state_notify: Arc::new(tokio::sync::Notify::new()),
            restarting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[tokio::test]
    async fn global_session_budget_accounts_for_every_session_directory() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config_dir = temp_dir.path().join("config");
        let manager =
            super::HlsManager::new_for_tests(config_dir.clone(), "/usr/bin/false".to_owned())
                .with_global_session_budget(1_000);
        assert!(
            manager
                .session_bytes_within_global_budget(manager.runtime_snapshot().global_budget_bytes)
                .await
                .expect("empty budget check"),
            "no session directory means no usage"
        );

        let session_directory = config_dir.join("web-playback/session-a");
        std::fs::create_dir_all(&session_directory).expect("session directory");
        std::fs::write(session_directory.join("segment_000000.ts"), vec![0_u8; 600])
            .expect("segment");
        manager.processes.write().await.insert(
            "session-a".to_owned(),
            Arc::new(fake_process(session_directory.clone(), None)),
        );
        assert!(
            manager
                .session_bytes_within_global_budget(manager.runtime_snapshot().global_budget_bytes)
                .await
                .expect("stale budget check"),
            "the stale cache must fall back to measuring the directory"
        );
        let measured = {
            let processes = manager.processes.read().await;
            let process = processes.get("session-a").expect("process").clone();
            drop(processes);
            let quota = process.quota.lock().await;
            assert!(quota.is_fresh(Instant::now()));
            quota.total_bytes
        };
        assert_eq!(measured, 600);

        let second_directory = config_dir.join("web-playback/session-b");
        std::fs::create_dir_all(&second_directory).expect("session directory");
        std::fs::write(second_directory.join("segment_000000.ts"), vec![0_u8; 600])
            .expect("segment");
        manager.processes.write().await.insert(
            "session-b".to_owned(),
            Arc::new(fake_process(second_directory, Some(600))),
        );
        assert!(
            !manager
                .session_bytes_within_global_budget(manager.runtime_snapshot().global_budget_bytes)
                .await
                .expect("over-budget check"),
            "two sessions above the shared budget must refuse another start"
        );

        manager.processes.write().await.clear();
        manager.processes.write().await.insert(
            "gone".to_owned(),
            Arc::new(fake_process(config_dir.join("web-playback/gone"), None)),
        );
        assert!(
            manager
                .session_bytes_within_global_budget(manager.runtime_snapshot().global_budget_bytes)
                .await
                .expect("missing directory check"),
            "a registered session whose directory vanished must not block new starts"
        );
    }

    #[tokio::test]
    async fn exhausted_global_budget_refuses_to_start_a_session() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config_dir = temp_dir.path().join("config");
        let manager =
            super::HlsManager::new_for_tests(config_dir.clone(), "/usr/bin/false".to_owned())
                .with_global_session_budget(100);
        let session_directory = config_dir.join("web-playback/existing");
        std::fs::create_dir_all(&session_directory).expect("session directory");
        std::fs::write(session_directory.join("segment_000000.ts"), vec![0_u8; 200])
            .expect("segment");
        manager.processes.write().await.insert(
            "existing".to_owned(),
            Arc::new(fake_process(session_directory, Some(200))),
        );

        let error = manager
            .start_emby_vod(
                "new-session",
                ServerTier::Remux,
                Path::new("/media/movie.mkv"),
                None,
                super::HlsStartOptions {
                    segment_container: HlsSegmentContainer::MpegTs,
                    start_time_ticks: None,
                    runtime_ticks: None,
                },
            )
            .await
            .expect_err("the global budget must refuse a new session");
        assert!(matches!(error, HlsError::Limit));
        assert!(
            !manager.processes.read().await.contains_key("new-session"),
            "a refused session must not be registered"
        );
    }

    /// The admin panel polls every two seconds; its session size must come from the quota cache
    /// shared with admission, not from a directory walk on every tick.
    #[tokio::test]
    async fn cached_session_bytes_reuses_the_five_second_quota_cache() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config_dir = temp_dir.path().join("config");
        let manager =
            super::HlsManager::new_for_tests(config_dir.clone(), "/usr/bin/false".to_owned());
        let session_directory = config_dir.join("web-playback/polled");
        std::fs::create_dir_all(&session_directory).expect("session directory");
        std::fs::write(session_directory.join("segment_000000.ts"), vec![0_u8; 100])
            .expect("segment");
        manager.processes.write().await.insert(
            "polled".to_owned(),
            Arc::new(fake_process(session_directory.clone(), None)),
        );

        let first = manager
            .session_bytes_cached("polled")
            .await
            .expect("first poll measures the directory");
        assert_eq!(first, 100);
        assert!(
            manager.session_bytes_cached("absent").await.is_none(),
            "a session without a running process reports no size"
        );

        // A second poll inside the TTL reuses the cached total, so the panel may show a value up
        // to five seconds old instead of walking the session directory again.
        std::fs::write(session_directory.join("segment_000001.ts"), vec![0_u8; 50])
            .expect("segment");
        let second = manager
            .session_bytes_cached("polled")
            .await
            .expect("second poll reuses the cache");
        assert_eq!(
            second, first,
            "the cached total is reused until the five second TTL expires"
        );

        // The fresh measurement used when a session ends is unchanged.
        assert_eq!(
            manager.session_bytes("polled").await.expect("fresh probe"),
            Some(150),
            "the shutdown snapshot still measures the directory"
        );
    }

    #[test]
    fn pgrep_patterns_escape_regex_metacharacters() {
        assert_eq!(
            super::escape_pgrep_pattern("/tmp/lux+config/ffmpeg.bin"),
            "/tmp/lux\\+config/ffmpeg\\.bin"
        );
        assert_eq!(super::escape_pgrep_pattern("ffmpeg"), "ffmpeg");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_orphans_terminates_stale_ffmpeg_processes() {
        use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};

        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config_dir = temp_dir.path().join("config");
        let base_directory = config_dir.join("web-playback");
        let stale_session = base_directory.join("stale-session");
        std::fs::create_dir_all(&stale_session).expect("stale session directory");
        let script = base_directory.join("ffmpeg");
        std::fs::write(&script, "#!/bin/sh\nsleep 60\n").expect("write fake ffmpeg");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("make fake ffmpeg executable");
        let manager = super::HlsManager::new_for_tests(
            config_dir.clone(),
            script.to_string_lossy().into_owned(),
        );
        let mut child = super::Command::new(&script)
            .spawn()
            .expect("spawn stale fake ffmpeg");
        let child_pid = child.id().expect("child pid");
        let pattern = super::escape_pgrep_pattern(&script.to_string_lossy());
        let mut visible = false;
        for _ in 0..100 {
            if super::process_ids_matching(&pattern)
                .await
                .is_some_and(|pids| pids.contains(&child_pid))
            {
                visible = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(visible, "the stale process must be visible to pgrep");

        manager.cleanup_orphans().await.expect("cleanup orphans");

        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .expect("the orphaned ffmpeg process must be terminated")
            .expect("wait for the orphaned process");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(
            !stale_session.exists(),
            "stale session directories are removed"
        );
    }

    #[test]
    fn tracked_segment_generations_stay_within_their_budget() {
        let mut state = super::HlsProcessState {
            child: None,
            generation: 3,
            emby_segment_generations: std::collections::HashMap::new(),
            init: std::path::PathBuf::new(),
            manifest: std::path::PathBuf::new(),
            permit: None,
            segment_start_number: 0,
            started: false,
            stopping: false,
            stopped: false,
        };
        for segment in 0..super::HLS_MAX_TRACKED_SEGMENTS as i64 {
            super::remember_segment_generation(&mut state, segment, 1);
        }
        assert_eq!(
            state.emby_segment_generations.len(),
            super::HLS_MAX_TRACKED_SEGMENTS
        );
        // One more entry resets the map instead of growing past the bound.
        super::remember_segment_generation(&mut state, 9_999, 2);
        assert_eq!(state.emby_segment_generations.len(), 1);
        assert_eq!(state.emby_segment_generations.get(&9_999), Some(&2));
    }

    #[test]
    fn hls_assets_are_single_file_names() {
        let container = HlsSegmentContainer::FragmentedMp4;
        assert!(is_valid_asset("index.m3u8", container));
        assert!(is_valid_asset("init_000001.mp4", container));
        assert!(is_valid_asset("segment_000001.m4s", container));
        for rejected in [
            "nested/segment_000001.m4s",
            "../segment_000001.m4s",
            "./segment_000001.m4s",
            "/tmp/segment_000001.m4s",
            "..",
            "",
        ] {
            assert!(
                !is_valid_asset(rejected, container),
                "{rejected} must be rejected"
            );
        }
    }

    #[test]
    fn vod_manifest_declares_the_complete_runtime() {
        let manifest = vod_manifest(
            9 * 10_000_000 + 5_000_000,
            HlsSegmentContainer::FragmentedMp4,
        )
        .expect("positive runtime");

        assert!(manifest.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(manifest.contains("#EXT-X-ENDLIST\n"));
        assert_eq!(manifest.matches("#EXTINF:").count(), 3);
        assert_eq!(manifest.matches("segment_").count(), 3);
        assert!(manifest.contains("#EXTINF:4.000000,"));
        assert!(manifest.contains("#EXTINF:1.500000,"));
        assert!(manifest.contains("#EXT-X-TARGETDURATION:4\n"));
        assert_eq!(HLS_SEGMENT_DURATION_TICKS, 4 * 10_000_000);
    }

    #[test]
    fn vod_manifest_binds_each_segment_to_its_initialization_segment() {
        let manifest = vod_manifest(
            9 * 10_000_000 + 5_000_000,
            HlsSegmentContainer::FragmentedMp4,
        )
        .expect("positive runtime");

        assert_eq!(manifest.matches("#EXT-X-MAP:").count(), 3);
        assert!(manifest.contains("#EXT-X-MAP:URI=\"init_000000.mp4\"\n"));
        assert!(manifest.contains("#EXT-X-MAP:URI=\"init_000001.mp4\"\n"));
        assert!(manifest.contains("#EXT-X-MAP:URI=\"init_000002.mp4\"\n"));
        assert!(manifest.contains(
            "#EXT-X-MAP:URI=\"init_000001.mp4\"\n#EXTINF:4.000000,\nsegment_000001.m4s\n"
        ));
    }

    #[test]
    fn ts_vod_manifest_has_independent_ts_segments_without_an_init_map() {
        let manifest = vod_manifest(9 * 10_000_000 + 5_000_000, HlsSegmentContainer::MpegTs)
            .expect("positive runtime");

        assert!(!manifest.contains("#EXT-X-MAP"));
        assert!(manifest.contains("segment_000000.ts\n"));
        assert!(manifest.contains("segment_000002.ts\n"));
        assert!(manifest.contains("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn hls_container_contract_exposes_matching_extensions_and_mime_types() {
        assert_eq!(HlsSegmentContainer::MpegTs.segment_extension(), "ts");
        assert_eq!(HlsSegmentContainer::MpegTs.mime_type(), "video/mp2t");
        assert_eq!(
            HlsSegmentContainer::FragmentedMp4.segment_extension(),
            "m4s"
        );
        assert_eq!(HlsSegmentContainer::FragmentedMp4.mime_type(), "video/mp4");
    }

    #[test]
    fn emby_ts_ffmpeg_arguments_do_not_request_fmp4_or_an_init_file() {
        let args = ffmpeg_args_for_output(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            None,
            super::HlsOutput {
                init_file_name: "init.mp4",
                manifest: Path::new("session/index.m3u8"),
                segment_file_name: "session/segment_%06d.ts".to_owned(),
                segment_container: HlsSegmentContainer::MpegTs,
                preserve_input_timestamps: true,
                normalize_aac_channel_layout: false,
            },
        )
        .unwrap();

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-hls_segment_type", "mpegts"])
        );
        assert!(!args.iter().any(|value| value == "-hls_fmp4_init_filename"));
        assert!(args.iter().any(|value| value.ends_with("segment_%06d.ts")));
    }

    #[test]
    fn remux_arguments_copy_video_and_audio_into_cmaf_hls() {
        let args = ffmpeg_args(
            Path::new("/media/movie.mkv"),
            Path::new("/config/web-playback/session"),
            ServerTier::Remux,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-progress", "pipe:1"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-hls_segment_type", "fmp4"])
        );
        assert!(
            !args
                .windows(2)
                .any(|pair| pair == ["-hls_playlist_type", "vod"])
        );
        assert!(
            args.iter()
                .any(|value| value == "segment_%06d.m4s" || value.ends_with("segment_%06d.m4s"))
        );
    }

    #[test]
    fn selected_audio_stream_maps_the_source_stream_index() {
        let args = ffmpeg_args_with_audio(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::Remux,
            None,
            None,
            None,
            Some(3),
        )
        .unwrap();

        assert!(args.windows(2).any(|pair| pair == ["-map", "0:3?"]));
    }

    #[test]
    fn software_arguments_encode_with_aac_and_x264() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx264"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "aac"]));
    }

    /// Audio the Web pipeline re-encodes must reach AAC through a layout the standard
    /// `channelConfiguration` table can describe.
    ///
    /// AC-3, E-AC-3, DTS and TrueHD 5.1 tracks decode to the `5.1(side)` channel mask, and FFmpeg
    /// answers that mask (as well as `6.1`, `7.1(wide)` or `7.1.4`) with a 25-byte
    /// `channelConfig=0` Program Config Element instead of the five-byte table entry. Chromium's
    /// MSE append rejects the PCE form (`CHUNK_DEMUXER_ERROR_APPEND_FAILED`), so every Web
    /// transcoding tier has to fold the decoded layout into the standard table first.
    #[test]
    fn web_audio_transcoding_normalises_the_aac_channel_layout() {
        for (tier, hardware_encoder) in [
            (ServerTier::AudioTranscode, None),
            (ServerTier::HardwareTranscode, Some("h264_videotoolbox")),
            (ServerTier::SoftwareTranscode, None),
        ] {
            let args = ffmpeg_args(
                Path::new("movie.mkv"),
                Path::new("session"),
                tier,
                hardware_encoder,
                None,
                None,
            )
            .unwrap();
            let filter = args
                .windows(2)
                .find(|pair| pair[0] == "-af")
                .map(|pair| pair[1].clone())
                .unwrap_or_else(|| panic!("{tier:?} must normalise the AAC channel layout"));
            assert!(
                filter.starts_with("aformat=channel_layouts="),
                "unexpected audio filter for {tier:?}: {filter}"
            );
            let layouts: Vec<&str> = filter
                .rsplit_once('=')
                .map(|(_, list)| list.split('|').collect())
                .unwrap_or_default();
            for layout in ["mono", "stereo", "3.0", "4.0", "5.0", "5.1"] {
                assert!(
                    layouts.contains(&layout),
                    "{tier:?} must accept the AAC layout {layout}: {filter}"
                );
            }
            for rejected in ["quad", "5.1(side)", "6.1", "7.1"] {
                assert!(
                    !layouts.contains(&rejected),
                    "{tier:?} encoding {rejected} would emit a Program Config Element: {filter}"
                );
            }
        }
    }

    /// Emby keeps its current FFmpeg arguments: its clients accept the PCE form, and the Web fix
    /// must not change a protocol this task does not own.
    #[test]
    fn emby_audio_transcoding_keeps_the_ffmpeg_default_audio_layout() {
        for (tier, hardware_encoder) in [
            (ServerTier::AudioTranscode, None),
            (ServerTier::HardwareTranscode, Some("h264_videotoolbox")),
            (ServerTier::SoftwareTranscode, None),
        ] {
            let args = ffmpeg_args_with_timeline(
                Path::new("movie.mkv"),
                Path::new("session"),
                tier,
                hardware_encoder,
                None,
                None,
            )
            .unwrap();
            assert!(
                !args.iter().any(|value| value == "-af"),
                "Emby {tier:?} arguments must stay unchanged: {args:?}"
            );
        }
    }

    /// A copied audio track cannot be filtered; the remux tier must keep `-c:a copy` alone.
    #[test]
    fn a_copied_audio_track_is_never_filtered() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::Remux,
            None,
            None,
            None,
        )
        .unwrap();

        assert!(args.windows(2).any(|pair| pair == ["-c:a", "copy"]));
        assert!(!args.iter().any(|value| value == "-af"));
    }

    /// End-to-end proof with a real FFmpeg: a `5.1(side)` source must reach the playlist through
    /// the five-byte `AudioSpecificConfig` with `channelConfiguration=6`, not the PCE form.
    ///
    /// Ignored by default because it needs an FFmpeg binary with the `aac` and `ac3` encoders;
    /// run it with `cargo test --locked --lib playback::hls -- --ignored`.
    #[test]
    #[ignore = "requires a local FFmpeg binary; run with `cargo test --locked --lib playback::hls -- --ignored`"]
    fn five_point_one_side_audio_encodes_a_standard_aac_channel_configuration() {
        let ffmpeg = std::env::var("LUX_FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_owned());
        if !ffmpeg_is_installed(&ffmpeg) {
            eprintln!("skipping: no usable FFmpeg at {ffmpeg}");
            return;
        }
        let temp = tempfile::tempdir().expect("temporary directory");
        // AC-3, E-AC-3, DTS and TrueHD 5.1 all decode to this mask; the bitstream itself does not
        // carry the back/side distinction.
        let side_source = temp.path().join("side51.ac3");
        write_audio_fixture(
            &ffmpeg,
            "ac3",
            "pan=5.1(side)|FL=c0|FR=c0|FC=c0|LFE=c0|SL=c0|SR=c0",
            &side_source,
        );
        // E-AC-3 can carry 8 channels, which exercises the wider-than-5.1 decision.
        let wide_source = temp.path().join("wide71.eac3");
        write_audio_fixture(
            &ffmpeg,
            "eac3",
            "pan=7.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0|SL=c0|SR=c0",
            &wide_source,
        );
        let stereo_source = temp.path().join("stereo.ac3");
        write_audio_fixture(&ffmpeg, "ac3", "pan=stereo|FL=c0|FR=c0", &stereo_source);
        let mono_source = temp.path().join("mono.ac3");
        write_audio_fixture(&ffmpeg, "ac3", "pan=mono|FC=c0", &mono_source);

        for tier in [ServerTier::AudioTranscode, ServerTier::SoftwareTranscode] {
            let web = temp.path().join(format!("web-{tier:?}"));
            run_hls_fixture(&ffmpeg, &side_source, tier, &web, true);
            let asc = aac_audio_specific_config(&web.join("init.mp4"));
            assert_eq!(
                asc.len(),
                5,
                "{tier:?} must not carry a Program Config Element: {asc:02x?}"
            );
            assert_eq!(
                aac_channel_configuration(&asc),
                6,
                "{tier:?} must describe the downmixed 5.1 layout: {asc:02x?}"
            );

            // Negative control: the Emby-shaped arguments keep FFmpeg's own layout, which is the
            // 25-byte `channelConfig=0` form that made Chromium refuse the init segment. If a
            // future FFmpeg encodes `5.1(side)` compactly, this assertion (not the Web one)
            // should be dropped.
            let emby = temp.path().join(format!("emby-{tier:?}"));
            run_hls_fixture(&ffmpeg, &side_source, tier, &emby, false);
            let asc = aac_audio_specific_config(&emby.join("init.mp4"));
            assert_eq!(
                aac_channel_configuration(&asc),
                0,
                "{tier:?} must keep the previous Emby output: {asc:02x?}"
            );
        }

        // Wider than 5.1 is folded into 5.1: FFmpeg signals 7.1 with the extended
        // `channelConfiguration` 12, which no Chromium build is known to accept.
        let web = temp.path().join("web-wide");
        run_hls_fixture(
            &ffmpeg,
            &wide_source,
            ServerTier::AudioTranscode,
            &web,
            true,
        );
        let asc = aac_audio_specific_config(&web.join("init.mp4"));
        assert_eq!(
            asc.len(),
            5,
            "7.1 must fold into the 5.1 table entry: {asc:02x?}"
        );
        assert_eq!(
            aac_channel_configuration(&asc),
            6,
            "7.1 must be downmixed into 5.1: {asc:02x?}"
        );

        // The filter must not touch a layout it already supports.
        for (source, layout) in [(&stereo_source, 2), (&mono_source, 1)] {
            let web = temp.path().join(format!("web-{layout}"));
            run_hls_fixture(&ffmpeg, source, ServerTier::SoftwareTranscode, &web, true);
            let asc = aac_audio_specific_config(&web.join("init.mp4"));
            assert_eq!(
                asc.len(),
                5,
                "{layout} channels must stay compact: {asc:02x?}"
            );
            assert_eq!(
                aac_channel_configuration(&asc),
                layout,
                "{layout} channels must keep its layout: {asc:02x?}"
            );
        }
    }

    fn ffmpeg_is_installed(ffmpeg: &str) -> bool {
        std::process::Command::new(ffmpeg)
            .arg("-version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn write_audio_fixture(ffmpeg: &str, codec: &str, pan: &str, destination: &Path) {
        let result = std::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-filter_complex",
                pan,
                "-c:a",
                codec,
            ])
            .arg(destination)
            .output()
            .expect("run FFmpeg");
        assert!(
            result.status.success(),
            "fixture generation failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    /// Runs the exact arguments the pipeline builds for `tier` and checks FFmpeg accepted them.
    fn run_hls_fixture(
        ffmpeg: &str,
        source: &Path,
        tier: ServerTier,
        directory: &Path,
        normalize_aac_channel_layout: bool,
    ) {
        std::fs::create_dir_all(directory).expect("output directory");
        let shape = if normalize_aac_channel_layout {
            super::PipelineShape::Web
        } else {
            super::PipelineShape::Emby
        };
        let args = super::ffmpeg_args_in_shape(
            source,
            directory,
            tier,
            None,
            None,
            super::FfmpegTimelineOptions {
                start_time_ticks: None,
                audio_stream_index: None,
            },
            shape,
        )
        .expect("HLS arguments");
        let result = std::process::Command::new(ffmpeg)
            .args(&args)
            .output()
            .expect("run FFmpeg");
        assert!(
            result.status.success(),
            "FFmpeg failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    /// Reads every box of `parent` so callers can pick by type without knowing the order.
    fn iso_boxes(data: &[u8], parent: (usize, usize)) -> Vec<([u8; 4], (usize, usize))> {
        let mut boxes = Vec::new();
        let mut position = parent.0;
        while position + 8 <= parent.1 {
            let size = u32::from_be_bytes(
                data[position..position + 4]
                    .try_into()
                    .expect("box size is four bytes"),
            ) as usize;
            let (header, size) = match size {
                1 if position + 16 <= parent.1 => {
                    let large = u64::from_be_bytes(
                        data[position + 8..position + 16]
                            .try_into()
                            .expect("large box size is eight bytes"),
                    );
                    (16, usize::try_from(large).expect("large box size in range"))
                }
                0 => (8, parent.1 - position),
                size => (8, size),
            };
            if size < header || position + size > parent.1 {
                break;
            }
            let kind: [u8; 4] = data[position + 4..position + 8]
                .try_into()
                .expect("box type is four bytes");
            boxes.push((kind, (position + header, position + size)));
            position += size;
        }
        boxes
    }

    /// AudioSpecificConfig bytes of the first AAC track of an init segment.
    fn aac_audio_specific_config(init: &Path) -> Vec<u8> {
        let data = std::fs::read(init).expect("read the initialization segment");
        let moov = iso_boxes(&data, (0, data.len()))
            .into_iter()
            .find(|(kind, _)| kind == b"moov")
            .expect("moov box")
            .1;
        for (kind, trak) in iso_boxes(&data, moov) {
            if kind != *b"trak" {
                continue;
            }
            let Some(stsd) =
                [b"mdia", b"minf", b"stbl", b"stsd"]
                    .iter()
                    .try_fold(trak, |range, kind| {
                        iso_boxes(&data, range)
                            .into_iter()
                            .find(|(child, _)| child == *kind)
                            .map(|(_, range)| range)
                    })
            else {
                continue;
            };
            // `stsd` holds a version/flags word and an entry count before the sample entry.
            let Some((entry_kind, entry)) = iso_boxes(&data, (stsd.0 + 8, stsd.1)).first().copied()
            else {
                continue;
            };
            if entry_kind != *b"mp4a" {
                continue;
            }
            // An AudioSampleEntry spends 28 bytes on its fixed fields before the child boxes.
            let Some(esds) = iso_boxes(&data, (entry.0 + 28, entry.1))
                .into_iter()
                .find(|(kind, _)| kind == b"esds")
                .map(|(_, range)| range)
            else {
                continue;
            };
            return esds_decoder_specific_info(&data, esds)
                .expect("esds DecoderSpecificInfo descriptor");
        }
        panic!("no AAC track in {}", init.display());
    }

    /// Walks the MPEG-4 descriptors inside `esds` until the DecoderSpecificInfo (tag `0x05`).
    fn esds_decoder_specific_info(data: &[u8], esds: (usize, usize)) -> Option<Vec<u8>> {
        let mut position = esds.0 + 4; // version and flags
        while position < esds.1 {
            let tag = *data.get(position)?;
            position += 1;
            let mut length = 0usize;
            for _ in 0..4 {
                let byte = *data.get(position)?;
                position += 1;
                length = (length << 7) | usize::from(byte & 0x7F);
                if byte & 0x80 == 0 {
                    break;
                }
            }
            match tag {
                0x05 => {
                    return data
                        .get(position..position.checked_add(length)?)
                        .map(<[u8]>::to_vec);
                }
                0x03 => {
                    position += 2; // ES_ID
                    let flags = *data.get(position)?;
                    position += 1;
                    if flags & 0x80 != 0 {
                        position += 2; // dependsOn_ES_ID
                    }
                    if flags & 0x40 != 0 {
                        let url_length = usize::from(*data.get(position)?);
                        position += 1 + url_length;
                    }
                    if flags & 0x20 != 0 {
                        position += 2; // OCR_ES_ID
                    }
                }
                0x04 => position += 13, // object type, stream type, buffer, two bitrates
                _ => position += length,
            }
        }
        None
    }

    fn aac_channel_configuration(asc: &[u8]) -> u8 {
        assert!(asc.len() >= 2, "AudioSpecificConfig too short: {asc:02x?}");
        (asc[1] >> 3) & 0x0F
    }

    #[test]
    fn video_transcoding_arguments_apply_requested_video_bitrate() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            Some(1_000_000),
            None,
        )
        .unwrap();

        assert!(args.windows(2).any(|pair| pair == ["-b:v", "1000000"]));
    }

    #[test]
    fn emby_video_transcoding_arguments_align_with_the_four_second_vod_timeline() {
        let args = ffmpeg_args_with_timeline(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            None,
        )
        .unwrap();

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-force_key_frames", "expr:gte(t,n_forced*4)"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-sc_threshold", "0"]));
    }

    #[test]
    fn web_video_transcoding_does_not_force_emby_vod_keyframes() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            None,
        )
        .unwrap();

        assert!(!args.iter().any(|value| value == "-force_key_frames"));
        assert!(!args.iter().any(|value| value == "-sc_threshold"));
    }

    #[test]
    fn resume_arguments_seek_before_input_and_offset_output_to_original_timeline() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            Some(12_345_678),
        )
        .unwrap();

        let seek = args
            .windows(2)
            .position(|pair| pair == ["-ss", "1.2345678"])
            .expect("resume seek arguments");
        let input = args
            .iter()
            .position(|value| value == "-i")
            .expect("input argument");
        let output_offset = args
            .windows(2)
            .position(|pair| pair == ["-output_ts_offset", "1.2345678"])
            .expect("output timestamp offset arguments");
        assert!(seek < input);
        assert!(input < output_offset);
    }

    #[test]
    fn playback_from_start_does_not_offset_output_timestamps() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            None,
        )
        .unwrap();

        assert!(!args.iter().any(|value| value == "-output_ts_offset"));
    }

    #[test]
    fn resumed_output_uses_the_virtual_segment_number_for_the_start_time() {
        let args = ffmpeg_args(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            Some(8 * 10_000_000),
        )
        .unwrap();

        assert!(args.windows(2).any(|pair| pair == ["-start_number", "2"]));
    }

    #[test]
    fn hls_start_number_uses_the_four_second_timeline() {
        assert_eq!(hls_start_number(None), 0);
        assert_eq!(hls_start_number(Some(4 * 10_000_000)), 1);
        assert_eq!(hls_start_number(Some(9 * 10_000_000)), 2);
    }

    #[test]
    fn segment_assets_keep_their_logical_number() {
        assert_eq!(asset_segment_number("segment_000000.m4s").unwrap(), Some(0));
        assert_eq!(
            asset_segment_number("segment_000969.m4s").unwrap(),
            Some(969)
        );
        assert_eq!(
            asset_segment_number("generation_000001_segment_000969.m4s").unwrap(),
            Some(969)
        );
        assert_eq!(asset_segment_number("init.mp4").unwrap(), None);
        assert!(asset_segment_number("segment_invalid.m4s").is_err());
    }

    #[test]
    fn initialization_assets_keep_their_logical_number() {
        assert_eq!(emby_init_segment_number("init_000000.mp4"), Some(0));
        assert_eq!(emby_init_segment_number("init_000969.mp4"), Some(969));
        assert_eq!(emby_init_segment_number("init.mp4"), None);
        assert_eq!(emby_init_segment_number("generation_000001_init.mp4"), None);
    }

    #[test]
    fn emby_restart_preserves_input_timestamps_on_the_vod_timeline() {
        let args = ffmpeg_args_with_timeline(
            Path::new("movie.mkv"),
            Path::new("session"),
            ServerTier::SoftwareTranscode,
            None,
            None,
            Some(8 * 10_000_000),
        )
        .unwrap();

        assert!(args.windows(2).any(|pair| pair == ["-ss", "8"]));
        assert!(args.iter().any(|value| value == "-copyts"));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-avoid_negative_ts", "disabled"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-start_number", "2"]));
        assert!(!args.iter().any(|value| value == "-output_ts_offset"));
    }

    #[test]
    fn asset_validation_rejects_path_traversal_and_unknown_files() {
        let fmp4 = HlsSegmentContainer::FragmentedMp4;
        assert!(is_valid_asset("index.m3u8", fmp4));
        assert!(is_valid_asset("init_000001.mp4", fmp4));
        assert!(is_valid_asset("segment_000001.m4s", fmp4));
        assert!(is_valid_asset("generation_000001_init.mp4", fmp4));
        assert!(is_valid_asset("generation_000001_segment_000001.m4s", fmp4));
        assert!(!is_valid_asset("generation_000001_segment_bad.m4s", fmp4));
        assert!(!is_valid_asset("../index.m3u8", fmp4));
        assert!(!is_valid_asset("other.txt", fmp4));
        assert!(is_valid_asset(
            "segment_000001.ts",
            HlsSegmentContainer::MpegTs
        ));
        assert!(is_valid_asset(
            "generation_000001_segment_000001.ts",
            HlsSegmentContainer::MpegTs
        ));
        assert!(!is_valid_asset(
            "generation_000001_init.mp4",
            HlsSegmentContainer::MpegTs
        ));
        assert!(!is_valid_asset(
            "init_000001.mp4",
            HlsSegmentContainer::MpegTs
        ));
        assert!(!is_valid_asset(
            "segment_000001.m4s",
            HlsSegmentContainer::MpegTs
        ));
    }

    #[test]
    fn emby_generation_segment_paths_are_unique() {
        assert_eq!(
            hls_segment_path(
                Path::new("/config/session"),
                true,
                1,
                969,
                HlsSegmentContainer::FragmentedMp4,
            ),
            Path::new("/config/session/generation_000001_segment_000969.m4s")
        );
    }

    #[test]
    fn session_quota_cache_expires_quickly() {
        let checked_at = Instant::now();
        let cache = SessionQuotaCache {
            checked_at: Some(checked_at),
            total_bytes: 1,
        };

        assert!(cache.is_fresh(checked_at + Duration::from_millis(100)));
        assert!(!cache.is_fresh(checked_at + SESSION_QUOTA_CACHE_TTL));
    }

    #[tokio::test]
    async fn manager_refuses_session_ids_that_escape_the_session_root() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_dir = temp_dir.path().join("config");
        let base_directory = config_dir.join("web-playback");
        tokio::fs::create_dir_all(&base_directory).await.unwrap();
        let sentinel = config_dir.join("lux.db");
        tokio::fs::write(&sentinel, b"database").await.unwrap();
        let manager = super::HlsManager::new_for_tests(config_dir.clone(), "ffmpeg".to_owned());

        for session_id in ["", ".", "..", "../..", "a/b", "a\\b", "../outside"] {
            let result = manager.stop(session_id).await;
            assert!(
                matches!(result, Err(super::HlsError::NotFound)),
                "session id {session_id:?} must be rejected"
            );
            assert!(
                sentinel.exists(),
                "session id {session_id:?} must not delete files outside the session root"
            );
        }
        assert!(base_directory.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manager_drains_a_process_and_cleans_its_session_directory() {
        use std::{os::unix::fs::PermissionsExt, path::PathBuf};

        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("fake-ffmpeg");
        let script_body = "#!/bin/sh\nset -eu\nmanifest=\"\"\nsegment=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -hls_segment_filename) segment=\"$2\"; shift 2 ;;\n    *.m3u8) manifest=\"$1\"; shift ;;\n    *) shift ;;\n  esac\ndone\ndirectory=$(dirname \"$manifest\")\nmkdir -p \"$directory\"\nprintf '#EXTM3U\\n#EXT-X-MAP:URI=\\\"init.mp4\\\"\\n#EXTINF:1,\\nsegment_000000.m4s\\n' > \"$manifest\"\nprintf init > \"$directory/init.mp4\"\nprintf segment > \"$(printf '%s' \"$segment\" | sed 's/%06d/000000/')\"\n";
        tokio::fs::write(&script, script_body).await.unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();
        let manager = super::HlsManager::new_with_executable(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start(
                "session-1",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let manifest = manager.wait_for_manifest("session-1").await.unwrap();
        assert!(
            tokio::fs::read_to_string(manifest)
                .await
                .unwrap()
                .contains("segment_000000.m4s")
        );
        let init = manager.asset_path("session-1", "init.mp4").await.unwrap();
        assert_eq!(tokio::fs::read(init).await.unwrap(), b"init");
        manager.stop("session-1").await.unwrap();
        assert!(
            !PathBuf::from(temp_dir.path())
                .join("config/web-playback/session-1")
                .exists()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn emby_first_segment_starts_initial_generation_and_backward_seek_restarts() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("fake-ffmpeg-generations");
        let script_body = r##"#!/bin/sh
set -eu
manifest=""
segment=""
init="init.mp4"
start_number=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -hls_segment_filename) segment="$2"; shift 2 ;;
    -hls_fmp4_init_filename) init="$2"; shift 2 ;;
    -start_number) start_number="$2"; shift 2 ;;
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '%s\n' "$start_number" >> "$directory/starts.log"
printf '#EXTM3U\n#EXT-X-MAP:URI="%s"\n#EXTINF:4,\nsegment_%06d.m4s\n' "$init" "$start_number" > "$manifest"
printf init > "$directory/$init"
segment_path=$(printf '%s' "$segment" | sed "s/%06d/$(printf '%06d' "$start_number")/")
printf 'segment-%s' "$start_number" > "$segment_path"
while :; do sleep 1; done
"##;
        tokio::fs::write(&script, script_body).await.unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );

        manager
            .start_emby_vod(
                "emby-generations",
                ServerTier::SoftwareTranscode,
                Path::new("input.mkv"),
                Some(1_000_000),
                HlsStartOptions {
                    segment_container: HlsSegmentContainer::FragmentedMp4,
                    start_time_ticks: Some(100 * HLS_SEGMENT_DURATION_TICKS),
                    runtime_ticks: Some(600 * 10_000_000),
                },
            )
            .await
            .unwrap();
        let session_directory = manager.session_directory("emby-generations").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !session_directory.join("starts.log").exists(),
            "Emby VOD must not start FFmpeg before the first asset request"
        );

        let forward = manager
            .wait_for_asset("emby-generations", "segment_000100.m4s")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(forward).await.unwrap(), b"segment-100");
        let initial = manager
            .wait_for_asset("emby-generations", "init_000100.mp4")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(initial).await.unwrap(), b"init");
        let initial_manifest = session_directory.join("generation_000000.m3u8");
        assert_eq!(
            initial_manifest.file_name().and_then(|name| name.to_str()),
            Some("generation_000000.m3u8")
        );
        assert!(initial_manifest.exists());

        let backward = manager
            .wait_for_asset("emby-generations", "segment_000050.m4s")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(backward).await.unwrap(), b"segment-50");
        let original_init = manager
            .wait_for_asset("emby-generations", "init_000100.mp4")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(original_init).await.unwrap(), b"init");
        let original_segment = manager
            .wait_for_asset("emby-generations", "segment_000100.m4s")
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read(original_segment).await.unwrap(),
            b"segment-100"
        );
        assert!(initial_manifest.exists());

        assert!(session_directory.join("generation_000001.m3u8").exists());
        assert!(!session_directory.join("generation_000002.m3u8").exists());
        assert_eq!(
            tokio::fs::read_to_string(session_directory.join("starts.log"))
                .await
                .unwrap(),
            "100\n50\n"
        );

        manager.stop("emby-generations").await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn emby_init_and_segment_share_the_requested_generation() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("fake-ffmpeg-init-race");
        let script_body = r##"#!/bin/sh
set -eu
manifest=""
segment=""
init="init.mp4"
start_number=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -hls_segment_filename) segment="$2"; shift 2 ;;
    -hls_fmp4_init_filename) init="$2"; shift 2 ;;
    -start_number) start_number="$2"; shift 2 ;;
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '%s\n' "$start_number" >> "$directory/starts.log"
if [ "$start_number" -eq 100 ]; then
  sleep 1
fi
printf '#EXTM3U\n#EXT-X-MAP:URI="%s"\n#EXTINF:4,\nsegment_%06d.m4s\n' "$init" "$start_number" > "$manifest"
printf 'init-%s' "$start_number" > "$directory/$init"
segment_path=$(printf '%s' "$segment" | sed "s/%06d/$(printf '%06d' "$start_number")/")
printf 'segment-%s' "$start_number" > "$segment_path"
while :; do sleep 1; done
"##;
        tokio::fs::write(&script, script_body).await.unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start_emby_vod(
                "emby-init-race",
                ServerTier::SoftwareTranscode,
                Path::new("input.mkv"),
                Some(1_000_000),
                HlsStartOptions {
                    segment_container: HlsSegmentContainer::FragmentedMp4,
                    start_time_ticks: Some(100 * HLS_SEGMENT_DURATION_TICKS),
                    runtime_ticks: Some(600 * 10_000_000),
                },
            )
            .await
            .unwrap();

        let init_manager = manager.clone();
        let init_request = tokio::spawn(async move {
            init_manager
                .wait_for_asset("emby-init-race", "init_000100.mp4")
                .await
        });
        let session_directory = manager.session_directory("emby-init-race").await.unwrap();
        for _ in 0..250 {
            if tokio::fs::read_to_string(session_directory.join("starts.log"))
                .await
                .is_ok_and(|starts| starts == "100\n")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            tokio::fs::read_to_string(session_directory.join("starts.log"))
                .await
                .unwrap(),
            "100\n"
        );

        let segment_manager = manager.clone();
        let segment_request = tokio::spawn(async move {
            segment_manager
                .wait_for_asset("emby-init-race", "segment_000050.m4s")
                .await
        });
        let init = init_request.await.unwrap().unwrap();
        assert_eq!(tokio::fs::read(init).await.unwrap(), b"init-100");
        let segment = segment_request.await.unwrap().unwrap();
        assert_eq!(tokio::fs::read(segment).await.unwrap(), b"segment-50");
        assert_eq!(
            tokio::fs::read_to_string(session_directory.join("starts.log"))
                .await
                .unwrap(),
            "100\n50\n"
        );

        manager.stop("emby-init-race").await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn newer_emby_seek_supersedes_an_old_waiter_without_restarting_back() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("fake-ffmpeg-concurrent-seeks");
        let script_body = r##"#!/bin/sh
set -eu
manifest=""
segment=""
init="init.mp4"
start_number=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -hls_segment_filename) segment="$2"; shift 2 ;;
    -hls_fmp4_init_filename) init="$2"; shift 2 ;;
    -start_number) start_number="$2"; shift 2 ;;
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '#EXTM3U\n#EXT-X-MAP:URI="%s"\n#EXTINF:4,\nsegment_%06d.m4s\n' "$init" "$start_number" > "$manifest"
printf init > "$directory/$init"
if [ "$start_number" -eq 100 ]; then
  sleep 2
fi
segment_path=$(printf '%s' "$segment" | sed "s/%06d/$(printf '%06d' "$start_number")/")
printf 'segment-%s' "$start_number" > "$segment_path"
while :; do sleep 1; done
"##;
        tokio::fs::write(&script, script_body).await.unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start_emby_vod(
                "emby-concurrent-seeks",
                ServerTier::SoftwareTranscode,
                Path::new("input.mkv"),
                Some(1_000_000),
                HlsStartOptions {
                    segment_container: HlsSegmentContainer::FragmentedMp4,
                    start_time_ticks: None,
                    runtime_ticks: Some(1_000 * 10_000_000),
                },
            )
            .await
            .unwrap();
        manager
            .wait_for_manifest("emby-concurrent-seeks")
            .await
            .unwrap();

        let old_manager = manager.clone();
        let old_request = tokio::spawn(async move {
            old_manager
                .wait_for_asset("emby-concurrent-seeks", "segment_000100.m4s")
                .await
        });
        let session_directory = manager
            .session_directory("emby-concurrent-seeks")
            .await
            .unwrap();
        for _ in 0..50 {
            if session_directory.join("generation_000001.m3u8").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(session_directory.join("generation_000001.m3u8").exists());

        let newest = manager
            .wait_for_asset("emby-concurrent-seeks", "segment_000200.m4s")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(newest).await.unwrap(), b"segment-200");
        assert!(matches!(
            old_request.await.unwrap(),
            Err(super::HlsError::Superseded)
        ));
        assert!(!session_directory.join("generation_000003.m3u8").exists());

        manager.stop("emby-concurrent-seeks").await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn emby_seek_checks_resource_limits_before_stopping_the_active_generation() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("fake-ffmpeg-restart-quota");
        let script_body = r##"#!/bin/sh
set -eu
manifest=""
segment=""
init="init.mp4"
start_number=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -hls_segment_filename) segment="$2"; shift 2 ;;
    -hls_fmp4_init_filename) init="$2"; shift 2 ;;
    -start_number) start_number="$2"; shift 2 ;;
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '#EXTM3U\n#EXT-X-MAP:URI="%s"\n#EXTINF:4,\nsegment_%06d.m4s\n' "$init" "$start_number" > "$manifest"
printf init > "$directory/$init"
segment_path=$(printf '%s' "$segment" | sed "s/%06d/$(printf '%06d' "$start_number")/")
printf 'segment-%s' "$start_number" > "$segment_path"
while :; do sleep 1; done
"##;
        tokio::fs::write(&script, script_body).await.unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start_emby_vod(
                "emby-restart-quota",
                ServerTier::SoftwareTranscode,
                Path::new("input.mkv"),
                Some(1_000_000),
                HlsStartOptions {
                    segment_container: HlsSegmentContainer::FragmentedMp4,
                    start_time_ticks: None,
                    runtime_ticks: Some(600 * 10_000_000),
                },
            )
            .await
            .unwrap();
        manager
            .wait_for_manifest("emby-restart-quota")
            .await
            .unwrap();
        let session_directory = manager
            .session_directory("emby-restart-quota")
            .await
            .unwrap();
        let manager = manager.with_min_free_bytes(u64::MAX);
        assert!(matches!(
            manager
                .wait_for_asset("emby-restart-quota", "segment_000100.m4s")
                .await,
            Err(super::HlsError::Limit)
        ));
        assert!(!session_directory.join("generation_000001.m3u8").exists());
        let manager = manager.with_min_free_bytes(0);

        let oversized = tokio::fs::File::create(session_directory.join("oversized.tmp"))
            .await
            .unwrap();
        oversized
            .set_len(super::MAX_SESSION_BYTES + 1)
            .await
            .unwrap();

        assert!(matches!(
            manager
                .wait_for_asset("emby-restart-quota", "segment_000100.m4s")
                .await,
            Err(super::HlsError::Limit)
        ));
        let first = manager
            .wait_for_asset("emby-restart-quota", "segment_000000.m4s")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(first).await.unwrap(), b"segment-0");
        assert!(!session_directory.join("generation_000001.m3u8").exists());

        manager.stop("emby-restart-quota").await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manager_stops_the_entire_process_group() {
        use std::{os::unix::fs::PermissionsExt, path::PathBuf};

        let temp_dir = tempfile::tempdir().unwrap();
        let marker = temp_dir.path().join("child-marker");
        let marker_literal = marker.to_string_lossy().replace('\'', "'\\''");
        let script = temp_dir.path().join("fake-ffmpeg-process-group");
        let script_body = format!(
            "#!/bin/sh\nset -eu\nmanifest=\"\"\nsegment=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -hls_segment_filename) segment=\"$2\"; shift 2 ;;\n    *.m3u8) manifest=\"$1\"; shift ;;\n    *) shift ;;\n  esac\ndone\ndirectory=$(dirname \"$manifest\")\nmkdir -p \"$directory\"\nprintf '#EXTM3U\\n#EXT-X-MAP:URI=\\\"init.mp4\\\"\\n#EXTINF:1,\\nsegment_000000.m4s\\n' > \"$manifest\"\nprintf init > \"$directory/init.mp4\"\nprintf segment > \"$(printf '%s' \"$segment\" | sed 's/%06d/000000/')\"\n(sleep 0.5; printf child > '{marker_literal}') &\nwhile :; do sleep 1; done\n"
        );
        tokio::fs::write(&script, script_body).await.unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();
        let manager = super::HlsManager::new_with_executable(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );

        manager
            .start(
                "process-group",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        manager.wait_for_manifest("process-group").await.unwrap();
        manager.stop("process-group").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;

        assert!(!marker.exists());
        assert!(
            !PathBuf::from(temp_dir.path())
                .join("config/web-playback/process-group")
                .exists()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manager_rejects_new_sessions_below_the_free_space_watermark() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::HlsManager::new_with_limits(
            temp_dir.path().join("config"),
            "/bin/true".to_owned(),
            u64::MAX,
        );

        let error = manager
            .start(
                "low-space",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, super::HlsError::Limit));
        assert!(
            !temp_dir
                .path()
                .join("config/web-playback/low-space")
                .exists()
        );
    }

    #[test]
    fn ffmpeg_progress_lines_populate_the_snapshot() {
        let mut snapshot = super::HlsProgressSnapshot {
            generation: 3,
            ..super::HlsProgressSnapshot::default()
        };
        for line in [
            "frame=120",
            "fps=24.00",
            "bitrate=1234.5kbits/s",
            "total_size=987654",
            "out_time_us=5000000",
            "speed=1.53x",
            "dup_frames=1",
            "drop_frames=2",
            "progress=continue",
        ] {
            assert!(snapshot.apply_line(line, 42), "line must be recognized");
        }
        assert_eq!(snapshot.generation, 3);
        assert_eq!(snapshot.frame, Some(120));
        assert_eq!(snapshot.fps, Some(24.0));
        assert_eq!(snapshot.bitrate_kbps, Some(1234.5));
        assert_eq!(snapshot.total_size, Some(987_654));
        assert_eq!(snapshot.out_time_us, Some(5_000_000));
        assert_eq!(snapshot.speed, Some(1.53));
        assert_eq!(snapshot.duplicated_frames, Some(1));
        assert_eq!(snapshot.dropped_frames, Some(2));
        assert!(!snapshot.finished);
        assert_eq!(snapshot.updated_at_ms, 42);

        assert!(snapshot.apply_line("progress=end", 43));
        assert!(snapshot.finished);
        assert_eq!(snapshot.updated_at_ms, 43);
    }

    #[test]
    fn ffmpeg_progress_ignores_unusable_values() {
        let mut snapshot = super::HlsProgressSnapshot::default();
        for line in [
            "bitrate=N/A",
            "speed=N/A",
            "fps=   ",
            "drop_frames=-1",
            "out_time_ms=5000000000",
            "stream_0_0_q=-1.0",
            "no-equals-sign",
            "",
        ] {
            assert!(!snapshot.apply_line(line, 7), "line must be ignored");
        }
        assert_eq!(snapshot, super::HlsProgressSnapshot::default());
    }

    #[test]
    fn encoding_options_shape_the_ffmpeg_arguments() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: None,
            software_preset: "faster".to_owned(),
            max_output_height: 1_080,
            audio_bitrate: 256_000,
            max_video_bitrate: 4_000_000,
            ..super::FfmpegEncodingOptions::default()
        };
        let args = super::ffmpeg_args_for_output_with_audio(
            Path::new("movie.mkv"),
            ServerTier::SoftwareTranscode,
            &encoding,
            Some(8_000_000),
            super::FfmpegTimelineOptions {
                start_time_ticks: None,
                audio_stream_index: None,
            },
            super::HlsOutput {
                init_file_name: "init.mp4",
                manifest: Path::new("session/index.m3u8"),
                segment_file_name: "session/segment_%06d.m4s".to_owned(),
                segment_container: HlsSegmentContainer::FragmentedMp4,
                preserve_input_timestamps: false,
                normalize_aac_channel_layout: true,
            },
        )
        .unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-preset", "faster"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "scale=-2:min(ih\\,1080)"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-b:a", "256k"]));
        assert!(
            args.windows(2).any(|pair| pair == ["-b:v", "4000000"]),
            "the administrator cap must win over a higher client request"
        );

        let uncapped = super::FfmpegEncodingOptions {
            max_output_height: 0,
            max_video_bitrate: 0,
            ..super::FfmpegEncodingOptions::default()
        };
        let args = super::ffmpeg_args_for_output_with_audio(
            Path::new("movie.mkv"),
            ServerTier::SoftwareTranscode,
            &uncapped,
            None,
            super::FfmpegTimelineOptions {
                start_time_ticks: None,
                audio_stream_index: None,
            },
            super::HlsOutput {
                init_file_name: "init.mp4",
                manifest: Path::new("session/index.m3u8"),
                segment_file_name: "session/segment_%06d.m4s".to_owned(),
                segment_container: HlsSegmentContainer::FragmentedMp4,
                preserve_input_timestamps: false,
                normalize_aac_channel_layout: true,
            },
        )
        .unwrap();
        assert!(!args.iter().any(|value| value == "-vf"));
        assert!(!args.iter().any(|value| value == "-b:v"));
        assert!(args.windows(2).any(|pair| pair == ["-preset", "veryfast"]));
    }

    #[test]
    fn the_requested_height_is_capped_by_the_administrator_limit() {
        use super::effective_max_output_height;
        assert_eq!(effective_max_output_height(0, None), 0);
        assert_eq!(
            effective_max_output_height(0, Some(1_080)),
            1_080,
            "without an administrator cap the caller's ceiling is the only one"
        );
        assert_eq!(
            effective_max_output_height(2_160, None),
            2_160,
            "the administrator cap applies even without a caller request"
        );
        assert_eq!(
            effective_max_output_height(720, Some(1_080)),
            720,
            "a caller can ask for less than the administrator allows, never more"
        );
        assert_eq!(
            effective_max_output_height(2_160, Some(1_080)),
            1_080,
            "the narrower ceiling wins"
        );
        assert_eq!(
            effective_max_output_height(2_160, Some(0)),
            2_160,
            "a zero request means no caller ceiling"
        );
        assert_eq!(
            effective_max_output_height(0, Some(1_081)),
            1_080,
            "H.264 cannot encode an odd height, so an odd ceiling is rounded down"
        );
        assert_eq!(
            effective_max_output_height(2_160, Some(145)),
            144,
            "rounding down never leaves the accepted height band"
        );
        assert_eq!(
            effective_max_output_height(481, None),
            480,
            "an odd administrator cap is rounded for the same reason"
        );
    }

    #[test]
    fn a_resolution_limited_session_scales_down_in_the_filter_chain() {
        let runtime = super::RuntimeTranscodeConfig {
            max_output_height: 0,
            ..super::RuntimeTranscodeConfig::default()
        };
        let mut encoding = super::FfmpegEncodingOptions::from_runtime(&runtime);
        encoding.max_output_height =
            super::effective_max_output_height(runtime.max_output_height, Some(1_080));
        assert_eq!(
            super::video_filter_chain(&encoding, ServerTier::SoftwareTranscode).as_deref(),
            Some("scale=-2:min(ih\\,1080)"),
            "the caller's ceiling becomes the -2:min(ih,N) scale filter"
        );

        // The administrator's global cap narrows the caller's ceiling, and both stay in one filter.
        let capped = super::RuntimeTranscodeConfig {
            max_output_height: 720,
            ..super::RuntimeTranscodeConfig::default()
        };
        let mut encoding = super::FfmpegEncodingOptions::from_runtime(&capped);
        encoding.max_output_height =
            super::effective_max_output_height(capped.max_output_height, Some(1_080));
        assert_eq!(
            super::video_filter_chain(&encoding, ServerTier::SoftwareTranscode).as_deref(),
            Some("scale=-2:min(ih\\,720)")
        );

        // An odd ceiling becomes an even filter height instead of failing the encoder with
        // "height not divisible by 2".
        let mut encoding = super::FfmpegEncodingOptions::from_runtime(&runtime);
        encoding.max_output_height =
            super::effective_max_output_height(runtime.max_output_height, Some(1_081));
        assert_eq!(
            super::video_filter_chain(&encoding, ServerTier::SoftwareTranscode).as_deref(),
            Some("scale=-2:min(ih\\,1080)")
        );

        // A session without either ceiling keeps the original picture.
        let mut uncapped = super::FfmpegEncodingOptions::from_runtime(&runtime);
        uncapped.max_output_height =
            super::effective_max_output_height(runtime.max_output_height, None);
        assert_eq!(
            super::video_filter_chain(&uncapped, ServerTier::SoftwareTranscode),
            None
        );
    }

    #[test]
    fn the_applied_video_bitrate_is_the_administrator_cap_or_the_lower_request() {
        use super::effective_video_bitrate;
        assert_eq!(effective_video_bitrate(None, 0), None);
        assert_eq!(effective_video_bitrate(Some(4_000_000), 0), Some(4_000_000));
        assert_eq!(
            effective_video_bitrate(None, 2_000_000),
            Some(2_000_000),
            "the administrator cap applies even without a client request"
        );
        assert_eq!(
            effective_video_bitrate(Some(4_000_000), 2_000_000),
            Some(2_000_000),
            "the tighter limit wins"
        );
        assert_eq!(
            effective_video_bitrate(Some(2_000_000), 4_000_000),
            Some(2_000_000),
            "the administrator cap never raises a lower request"
        );
    }

    #[test]
    fn stored_policy_maps_to_runtime_limits() {
        let settings = crate::application::transcoding::TranscodingSettings {
            enabled: false,
            hardware_encoder: crate::application::transcoding::HARDWARE_ENCODER_NONE.to_owned(),
            software_preset: "fast".to_owned(),
            session_quota_mb: 0,
            global_budget_mb: 0,
            min_free_space_mb: 0,
            max_video_bitrate_kbps: 4_000,
            max_output_height: 720,
            audio_bitrate_kbps: 256,
            ..crate::application::transcoding::TranscodingSettings::default()
        };
        let runtime = super::RuntimeTranscodeConfig::from_settings(&settings);
        assert!(!runtime.enabled);
        assert_eq!(runtime.session_quota_bytes, u64::MAX);
        assert_eq!(runtime.min_free_bytes, 0);
        assert_eq!(runtime.software_preset, "fast");
        assert_eq!(runtime.max_video_bitrate, 4_000_000);
        assert_eq!(runtime.max_output_height, 720);
        assert_eq!(runtime.audio_bitrate, 256_000);
        // An operator environment override, when present, stays authoritative.
        assert_eq!(
            runtime.hardware_encoder,
            super::hardware_encoder_from_env(),
            "NONE in the stored policy must not invent a hardware encoder"
        );
    }

    fn hardware_output<'a>(manifest: &'a Path) -> super::HlsOutput<'a> {
        super::HlsOutput {
            init_file_name: "init.mp4",
            manifest,
            segment_file_name: "session/segment_%06d.m4s".to_owned(),
            segment_container: HlsSegmentContainer::FragmentedMp4,
            preserve_input_timestamps: false,
            normalize_aac_channel_layout: true,
        }
    }

    fn hardware_args(encoding: &super::FfmpegEncodingOptions) -> Vec<String> {
        super::ffmpeg_args_for_output_with_audio(
            Path::new("movie.mkv"),
            ServerTier::HardwareTranscode,
            encoding,
            None,
            super::FfmpegTimelineOptions {
                start_time_ticks: None,
                audio_stream_index: None,
            },
            hardware_output(Path::new("session/index.m3u8")),
        )
        .unwrap()
    }

    #[test]
    fn hardware_probe_source_uses_the_pixel_format_of_decoded_video() {
        // lavfi defaults to RGB frames; QSV rejects those on upload while real yuv420p video
        // works, so a probe on RGB reports a false negative for a usable encoder.
        for encoder in ["h264_qsv", "h264_vaapi", "h264_nvenc"] {
            let encoding = super::FfmpegEncodingOptions {
                hardware_encoder: Some(encoder.to_owned()),
                ..super::FfmpegEncodingOptions::default()
            };
            let args = super::hardware_probe_args(&encoding);
            let source = args
                .windows(2)
                .find(|pair| pair[0] == "-i")
                .map(|pair| pair[1].clone())
                .unwrap_or_default();
            assert!(
                source.contains("format=yuv420p"),
                "{encoder} probe source must be yuv420p: {source}"
            );
        }
    }

    #[test]
    fn vaapi_arguments_initialise_the_device_and_upload_frames() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: Some("h264_vaapi".to_owned()),
            hardware_device: "/dev/dri/renderD129".to_owned(),
            ..super::FfmpegEncodingOptions::default()
        };
        let args = hardware_args(&encoding);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vaapi_device", "/dev/dri/renderD129"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "format=nv12,hwupload"]),
            "VAAPI encodes hardware surfaces only: {args:?}"
        );
        let device_position = args.iter().position(|arg| arg == "-vaapi_device").unwrap();
        let input_position = args.iter().position(|arg| arg == "-i").unwrap();
        assert!(device_position < input_position);
    }

    #[test]
    fn qsv_arguments_initialise_a_named_device_and_upload_into_it() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: Some("h264_qsv".to_owned()),
            hardware_device: "/dev/dri/renderD128".to_owned(),
            ..super::FfmpegEncodingOptions::default()
        };
        let args = hardware_args(&encoding);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-init_hw_device", "qsv=hw:/dev/dri/renderD128"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-filter_hw_device", "hw"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "format=nv12,hwupload=extra_hw_frames=64,format=qsv"]),
            "QSV encodes qsv surfaces only: {args:?}"
        );
    }

    #[test]
    fn nvenc_arguments_use_a_preset_and_normalise_pixel_format() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: Some("h264_nvenc".to_owned()),
            ..super::FfmpegEncodingOptions::default()
        };
        let args = hardware_args(&encoding);
        assert!(args.windows(2).any(|pair| pair == ["-preset", "p4"]));
        assert!(args.windows(2).any(|pair| pair == ["-tune", "hq"]));
        assert!(args.windows(2).any(|pair| pair == ["-rc", "vbr"]));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));
        assert!(!args.iter().any(|arg| arg == "-vaapi_device"));
    }

    #[test]
    fn videotoolbox_arguments_normalise_pixel_format() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: Some("h264_videotoolbox".to_owned()),
            ..super::FfmpegEncodingOptions::default()
        };
        let args = hardware_args(&encoding);
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));
        assert!(!args.iter().any(|arg| arg == "-vf"));
    }

    #[test]
    fn hardware_decode_adds_acceleration_before_the_input() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: Some("h264_nvenc".to_owned()),
            hardware_decode: true,
            ..super::FfmpegEncodingOptions::default()
        };
        let args = hardware_args(&encoding);
        assert!(args.windows(2).any(|pair| pair == ["-hwaccel", "cuda"]));
        let hwaccel_position = args.iter().position(|arg| arg == "-hwaccel").unwrap();
        let input_position = args.iter().position(|arg| arg == "-i").unwrap();
        assert!(hwaccel_position < input_position);
    }

    #[test]
    fn scale_combines_with_the_hardware_upload_filter() {
        let encoding = super::FfmpegEncodingOptions {
            hardware_encoder: Some("h264_vaapi".to_owned()),
            max_output_height: 1080,
            ..super::FfmpegEncodingOptions::default()
        };
        let args = hardware_args(&encoding);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "scale=-2:min(ih\\,1080),format=nv12,hwupload"]),
            "{args:?}"
        );
    }

    #[cfg(unix)]
    fn probe_script(directory: &Path, exit_code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = directory.join(format!("probe-{exit_code}.sh"));
        std::fs::write(&script, format!("#!/bin/sh\nexit {exit_code}\n")).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    #[tokio::test]
    async fn cloned_managers_share_slots_runtime_and_probe_state() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            "/usr/bin/true".to_owned(),
        );
        let clone = manager.clone();
        clone.apply_settings(&crate::application::transcoding::TranscodingSettings {
            hardware_encoder: "h264_videotoolbox".to_owned(),
            remux_sessions: 0,
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        assert!(
            manager.acquire_permit(ServerTier::Remux).is_err(),
            "a cloned manager must share the concurrency slots"
        );
        assert_eq!(
            manager.hardware_status().encoder.as_deref(),
            Some("h264_videotoolbox"),
            "a cloned manager must share the self-test state"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hardware_probe_gates_tier_three_availability() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            probe_script(temp_dir.path(), 0)
                .to_string_lossy()
                .into_owned(),
        );
        manager.apply_settings(&crate::application::transcoding::TranscodingSettings {
            hardware_encoder: "h264_videotoolbox".to_owned(),
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        assert!(
            !manager.hardware_transcode_available(),
            "an unchecked encoder must not advertise tier 3"
        );
        let status = manager.probe_hardware_encoder().await;
        assert!(status.available);
        assert_eq!(status.encoder.as_deref(), Some("h264_videotoolbox"));
        assert!(status.checked_at_ms > 0);
        assert!(manager.hardware_transcode_available());

        let failing = super::HlsManager::new_for_tests(
            temp_dir.path().join("config-failing"),
            probe_script(temp_dir.path(), 1)
                .to_string_lossy()
                .into_owned(),
        );
        failing.apply_settings(&crate::application::transcoding::TranscodingSettings {
            hardware_encoder: "h264_vaapi".to_owned(),
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        let status = failing.probe_hardware_encoder().await;
        assert!(!status.available);
        assert!(status.error.is_some());
        assert!(!failing.hardware_transcode_available());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changing_the_encoder_invalidates_the_previous_probe() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            probe_script(temp_dir.path(), 0)
                .to_string_lossy()
                .into_owned(),
        );
        manager.apply_settings(&crate::application::transcoding::TranscodingSettings {
            hardware_encoder: "h264_videotoolbox".to_owned(),
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        assert!(manager.probe_hardware_encoder().await.available);
        assert!(manager.hardware_transcode_available());
        manager.apply_settings(&crate::application::transcoding::TranscodingSettings {
            hardware_encoder: "h264_vaapi".to_owned(),
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        assert!(
            !manager.hardware_transcode_available(),
            "a new encoder needs its own self-test"
        );
    }

    #[tokio::test]
    async fn applying_a_policy_changes_concurrency_limits_for_new_sessions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            "/usr/bin/false".to_owned(),
        );
        assert!(manager.acquire_permit(ServerTier::Remux).is_ok());

        manager.apply_settings(&crate::application::transcoding::TranscodingSettings {
            remux_sessions: 0,
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        assert!(
            manager.acquire_permit(ServerTier::Remux).is_err(),
            "a zero session limit disables the tier for new sessions"
        );

        manager.apply_settings(&crate::application::transcoding::TranscodingSettings::default());
        assert!(manager.acquire_permit(ServerTier::Remux).is_ok());
    }

    #[tokio::test]
    async fn a_disabled_policy_refuses_new_hls_processes() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            "/usr/bin/false".to_owned(),
        );
        manager.apply_settings(&crate::application::transcoding::TranscodingSettings {
            enabled: false,
            ..crate::application::transcoding::TranscodingSettings::default()
        });
        let error = manager
            .start(
                "disabled",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, super::HlsError::Limit));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_progress_reaches_the_session_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let script = temp_dir.path().join("fake-ffmpeg");
        let source = [
            "#!/bin/sh",
            "printf 'frame=240\\nfps=24.00\\nbitrate=2048.5kbits/s\\ntotal_size=1048576\\n'",
            "printf 'out_time_us=10000000\\nspeed=2.00x\\ndup_frames=0\\ndrop_frames=3\\n'",
            "printf 'progress=end\\n'",
            "sleep 0.3",
        ]
        .join("\n");
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).unwrap();
        let manager = super::HlsManager::new_with_limits(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
            0,
        );

        manager
            .start(
                "progress",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let mut snapshot = None;
        for _ in 0..200 {
            snapshot = manager.progress("progress").await;
            if snapshot.as_ref().is_some_and(|value| value.finished) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let snapshot = snapshot.expect("progress must be captured");
        assert_eq!(snapshot.fps, Some(24.0));
        assert_eq!(snapshot.bitrate_kbps, Some(2048.5));
        assert_eq!(snapshot.total_size, Some(1_048_576));
        assert_eq!(snapshot.out_time_us, Some(10_000_000));
        assert_eq!(snapshot.speed, Some(2.0));
        assert_eq!(snapshot.dropped_frames, Some(3));
        assert!(snapshot.finished);
        assert_eq!(snapshot.generation, 0);
        assert!(manager.progress("missing-session").await.is_none());
        let _ = manager.stop("progress").await;
    }

    #[cfg(unix)]
    fn write_executable_script(directory: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = directory.join(name);
        std::fs::write(&script, body).expect("write fake ffmpeg script");
        let mut permissions = std::fs::metadata(&script)
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).expect("make script executable");
        script
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_health_and_manifest_wait_wake_immediately_on_early_exit() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-early-exit",
            "#!/bin/sh\nsleep 0.02\nexit 1\n",
        );
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );

        manager
            .start(
                "early-exit-health",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start health session");
        let started = Instant::now();
        let healthy = manager
            .wait_for_startup_health("early-exit-health", Duration::from_secs(5))
            .await;
        let elapsed = started.elapsed();
        assert!(!healthy, "an early-exiting process must report unhealthy");
        assert!(
            elapsed < Duration::from_secs(2),
            "early exit must wake promptly via Notify instead of waiting out the 5s window: {elapsed:?}"
        );
        manager.stop("early-exit-health").await.expect("stop");

        manager
            .start(
                "early-exit-manifest",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start manifest session");
        let started = Instant::now();
        let result = manager.wait_for_manifest("early-exit-manifest").await;
        let elapsed = started.elapsed();
        assert!(matches!(result, Err(HlsError::Failed)));
        assert!(
            elapsed < Duration::from_secs(2),
            "wait_for_manifest must fail promptly when ffmpeg exits early: {elapsed:?}"
        );
        manager.stop("early-exit-manifest").await.expect("stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_health_wakes_promptly_on_manifest_or_progress_readiness() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");

        // 1. Manifest appears shortly after start while child keeps running.
        let manifest_script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-fast-manifest",
            r##"#!/bin/sh
set -eu
manifest=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
sleep 0.03
mkdir -p "$(dirname "$manifest")"
printf '#EXTM3U\n' > "$manifest"
while :; do sleep 1; done
"##,
        );
        let manifest_manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config-manifest"),
            manifest_script.to_string_lossy().into_owned(),
        );
        manifest_manager
            .start(
                "fast-manifest",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start fast manifest session");
        let started = Instant::now();
        assert!(
            manifest_manager
                .wait_for_startup_health("fast-manifest", Duration::from_secs(5))
                .await,
            "manifest landing on disk must prove startup healthy"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "manifest readiness must return well below the 5s window: {elapsed:?}"
        );
        manifest_manager
            .stop("fast-manifest")
            .await
            .expect("stop fast manifest");

        // 2. FFmpeg emits encoded-frame progress before the first manifest lands.
        let progress_script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-fast-progress",
            "#!/bin/sh\nsleep 0.03\nprintf 'frame=1\\nprogress=continue\\n'\nwhile :; do sleep 1; done\n",
        );
        let progress_manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config-progress"),
            progress_script.to_string_lossy().into_owned(),
        );
        progress_manager
            .start(
                "fast-progress",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start fast progress session");
        let started = Instant::now();
        assert!(
            progress_manager
                .wait_for_startup_health("fast-progress", Duration::from_secs(5))
                .await,
            "encoded frame progress must prove startup healthy"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "progress readiness must wake via Notify well below the 5s window: {elapsed:?}"
        );
        progress_manager
            .stop("fast-progress")
            .await
            .expect("stop fast progress");

        // 3. Tiny input writes manifest and exits cleanly before wait_for_manifest finishes.
        let instant_script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-instant-complete",
            r##"#!/bin/sh
set -eu
manifest=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
mkdir -p "$(dirname "$manifest")"
printf '#EXTM3U\n#EXT-X-ENDLIST\n' > "$manifest"
exit 0
"##,
        );
        let instant_manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config-instant"),
            instant_script.to_string_lossy().into_owned(),
        );
        instant_manager
            .start(
                "instant-complete",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start instant session");
        assert!(
            instant_manager
                .wait_for_manifest("instant-complete")
                .await
                .is_ok(),
            "manifest written right before clean exit must succeed"
        );
        assert!(
            instant_manager
                .wait_for_startup_health("instant-complete", Duration::from_millis(200))
                .await,
            "completed session with manifest must report healthy"
        );
        instant_manager
            .stop("instant-complete")
            .await
            .expect("stop instant");

        // 4. Slow-starting healthy child still alive when max_wait elapses reports healthy.
        let slow_script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-slow-healthy",
            "#!/bin/sh\nwhile :; do sleep 1; done\n",
        );
        let slow_manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config-slow"),
            slow_script.to_string_lossy().into_owned(),
        );
        slow_manager
            .start(
                "slow-healthy",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start slow session");
        assert!(
            slow_manager
                .wait_for_startup_health("slow-healthy", Duration::from_millis(80))
                .await,
            "a still-running child at max_wait must report healthy"
        );
        slow_manager.stop("slow-healthy").await.expect("stop slow");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_wakes_waiting_manifest_caller_immediately() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-sleep",
            "#!/bin/sh\nwhile :; do sleep 1; done\n",
        );
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start(
                "stop-wakes",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start");

        let waiter_manager = manager.clone();
        let waiter =
            tokio::spawn(async move { waiter_manager.wait_for_manifest("stop-wakes").await });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let stopped_at = Instant::now();
        manager.stop("stop-wakes").await.expect("stop");
        let result = waiter.await.expect("join waiter");
        let elapsed = stopped_at.elapsed();
        assert!(matches!(result, Err(HlsError::Failed)));
        assert!(
            elapsed < Duration::from_millis(250),
            "stop must wake wait_for_manifest immediately via Notify: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_hls_process_marks_stopping_and_releases_state_lock_before_teardown() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config_dir = temp_dir.path().join("config");
        let script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-teardown",
            "#!/bin/sh\nwhile :; do sleep 1; done\n",
        );
        let manager = super::HlsManager::new_for_tests(
            config_dir.clone(),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start(
                "teardown-lock",
                ServerTier::Remux,
                Path::new("input.mkv"),
                None,
                None,
                None,
            )
            .await
            .expect("start");
        let process = manager
            .processes
            .read()
            .await
            .get("teardown-lock")
            .cloned()
            .expect("registered process");
        // Populate the session directory so cleanup performs real disk removal.
        for index in 0..32 {
            tokio::fs::write(
                process.directory.join(format!("segment_{index:06}.m4s")),
                vec![0_u8; 4096],
            )
            .await
            .expect("write segment");
        }

        // Hold `restart` to simulate an in-flight restart while `stop_hls_process` starts.
        // `stop_hls_process` must mark `stopping`, release `state`, and notify waiters BEFORE
        // blocking on `restart`, and release both locks before killing the child / deleting files.
        let restart_guard = process.restart.lock().await;
        let notified = process.state_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let stopping_process = Arc::clone(&process);
        let stop_task = tokio::spawn(async move {
            super::stop_hls_process(stopping_process).await;
        });

        tokio::time::timeout(Duration::from_millis(250), &mut notified)
            .await
            .expect("stop_hls_process must notify waiters before waiting on restart");
        {
            let state = process
                .state
                .try_lock()
                .expect("process.state must not be held while waiting on restart");
            assert!(state.stopping);
            assert!(!state.stopped);
        }

        // Release `restart` and verify concurrent state readers can acquire `process.state`
        // promptly throughout child termination and directory removal.
        drop(restart_guard);
        let mut max_lock_wait = Duration::ZERO;
        let reader_process = Arc::clone(&process);
        let reader_task = tokio::spawn(async move {
            let mut max_wait = Duration::ZERO;
            for _ in 0..40 {
                let start = Instant::now();
                let state = reader_process.state.lock().await;
                max_wait = max_wait.max(start.elapsed());
                let done = state.stopped && state.child.is_none();
                drop(state);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            max_wait
        });
        stop_task.await.expect("stop task");
        max_lock_wait = max_lock_wait.max(reader_task.await.expect("reader task"));
        assert!(
            max_lock_wait < Duration::from_millis(50),
            "process.state lock remained responsive during teardown: {max_lock_wait:?}"
        );
        let state = process.state.lock().await;
        assert!(state.stopped);
        assert!(state.child.is_none());
        assert!(state.permit.is_none());
        drop(state);
        assert!(
            !process.directory.exists(),
            "session directory must be deleted"
        );
        // Clean map entry so the test drops cleanly.
        manager.processes.write().await.remove("teardown-lock");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_for_segment_does_not_hold_state_lock_across_disk_io_or_child_stop() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let script = write_executable_script(
            temp_dir.path(),
            "fake-ffmpeg-restart-lock",
            r##"#!/bin/sh
set -eu
manifest=""
segment=""
init="init.mp4"
start_number=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    -hls_segment_filename) segment="$2"; shift 2 ;;
    -hls_fmp4_init_filename) init="$2"; shift 2 ;;
    -start_number) start_number="$2"; shift 2 ;;
    *.m3u8) manifest="$1"; shift ;;
    *) shift ;;
  esac
done
directory=$(dirname "$manifest")
mkdir -p "$directory"
if [ "$start_number" -eq 100 ]; then
  sleep 0.25
fi
printf '#EXTM3U\n#EXT-X-MAP:URI="%s"\n#EXTINF:4,\nsegment_%06d.m4s\n' "$init" "$start_number" > "$manifest"
printf 'init-%s' "$start_number" > "$directory/$init"
segment_path=$(printf '%s' "$segment" | sed "s/%06d/$(printf '%06d' "$start_number")/")
printf 'segment-%s' "$start_number" > "$segment_path"
while :; do sleep 1; done
"##,
        );
        let manager = super::HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start_emby_vod(
                "restart-lock-test",
                ServerTier::SoftwareTranscode,
                Path::new("input.mkv"),
                Some(1_000_000),
                HlsStartOptions {
                    segment_container: HlsSegmentContainer::FragmentedMp4,
                    start_time_ticks: Some(100 * HLS_SEGMENT_DURATION_TICKS),
                    runtime_ticks: Some(600 * 10_000_000),
                },
            )
            .await
            .expect("start emby vod");

        // Kick off generation 0 (takes ~250ms before writing generation_000000_init.mp4).
        manager
            .start_for_initial_asset("restart-lock-test", Some("segment_000100.m4s"))
            .await
            .expect("initial start");
        let process = manager
            .processes
            .read()
            .await
            .get("restart-lock-test")
            .cloned()
            .expect("process");

        // Trigger a seek restart while generation 0 is still running and writing init.
        let seek_manager = manager.clone();
        let seek_task = tokio::spawn(async move {
            seek_manager
                .wait_for_asset("restart-lock-test", "segment_000050.m4s")
                .await
        });

        // Probe `process.state` and `process_alive` continuously while `restart_for_segment`
        // performs manifest reads, metadata checks, `wait_for_previous_init_file`, quota walk,
        // `stop_child`, and `spawn_child`.
        let mut max_lock_wait = Duration::ZERO;
        let mut samples = 0usize;
        while !seek_task.is_finished() {
            let start = Instant::now();
            let _state = process.state.lock().await;
            max_lock_wait = max_lock_wait.max(start.elapsed());
            drop(_state);
            let alive = manager
                .process_alive("restart-lock-test")
                .await
                .expect("process_alive");
            assert!(
                alive,
                "process must remain alive/restarting across seek restart"
            );
            samples += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let segment_path = seek_task
            .await
            .expect("join seek")
            .expect("seek segment ready");
        assert_eq!(
            tokio::fs::read(segment_path).await.expect("read segment"),
            b"segment-50"
        );
        assert!(
            samples >= 5,
            "expected multiple concurrent lock probes during restart, got {samples}"
        );
        assert!(
            max_lock_wait < Duration::from_millis(50),
            "process.state lock was held too long during restart disk I/O / child stop: {max_lock_wait:?}"
        );

        manager.stop("restart-lock-test").await.expect("stop");
    }
}
