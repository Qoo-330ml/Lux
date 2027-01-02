use std::sync::{LazyLock, Mutex as StdMutex, Weak, atomic::AtomicI64};

use super::*;

const MAX_TRACKED_HLS_PROCESS_CACHE: usize = 1_024;

#[derive(Clone, Debug)]
struct SessionDirectoryStats {
    checked_at: Instant,
    total_bytes: u64,
    latest_segment_bytes: Option<u64>,
}

struct ProcessTrackingState {
    generation: u64,
    latest_produced_segment: Arc<AtomicI64>,
    directory_stats: Option<SessionDirectoryStats>,
    start_time_ticks: Option<i64>,
}

static HLS_PROCESS_TRACKING: LazyLock<StdMutex<HashMap<PathBuf, ProcessTrackingState>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

static HLS_SESSION_LIFECYCLE_LOCKS: LazyLock<StdMutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn session_lifecycle_lock(directory: &Path) -> Arc<Mutex<()>> {
    let mut locks = HLS_SESSION_LIFECYCLE_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = locks.get(directory).and_then(Weak::upgrade) {
        return existing;
    }
    if locks.len() >= MAX_TRACKED_HLS_PROCESS_CACHE {
        locks.retain(|_, weak| weak.strong_count() > 0);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(directory.to_path_buf(), Arc::downgrade(&lock));
    lock
}

fn reset_process_tracking(
    directory: &Path,
    generation: u64,
    segment_start_number: i64,
    preserve_directory_stats: bool,
) {
    let mut map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (preserved_stats, preserved_start_time_ticks) = if preserve_directory_stats {
        map.get(directory)
            .map(|entry| (entry.directory_stats.clone(), entry.start_time_ticks))
            .unwrap_or((None, None))
    } else {
        (None, None)
    };
    if !map.contains_key(directory) && map.len() >= MAX_TRACKED_HLS_PROCESS_CACHE {
        map.clear();
    }
    map.insert(
        directory.to_path_buf(),
        ProcessTrackingState {
            generation,
            latest_produced_segment: Arc::new(AtomicI64::new(
                segment_start_number.saturating_sub(1),
            )),
            directory_stats: preserved_stats,
            start_time_ticks: preserved_start_time_ticks,
        },
    );
}

fn record_process_start_time_ticks(directory: &Path, start_time_ticks: Option<i64>) {
    let mut map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = map.get_mut(directory) {
        entry.start_time_ticks = start_time_ticks;
    }
}

fn tracked_start_time_ticks(directory: &Path) -> Option<i64> {
    HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(directory)
        .and_then(|entry| entry.start_time_ticks)
}

fn remove_process_tracking(directory: &Path) {
    HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(directory);
}

fn tracked_latest_segment(directory: &Path, generation: u64, segment_start_number: i64) -> i64 {
    let floor = segment_start_number.saturating_sub(1);
    let map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.get(directory)
        .filter(|entry| entry.generation == generation)
        .map(|entry| entry.latest_produced_segment.load(Ordering::Acquire))
        .unwrap_or(floor)
        .max(floor)
}

fn record_produced_segment(directory: &Path, generation: u64, segment_number: i64) {
    let mut map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = map.get_mut(directory) {
        if entry.generation == generation {
            entry
                .latest_produced_segment
                .fetch_max(segment_number, Ordering::AcqRel);
        } else {
            entry.generation = generation;
            entry
                .latest_produced_segment
                .store(segment_number, Ordering::Release);
        }
        return;
    }
    if map.len() >= MAX_TRACKED_HLS_PROCESS_CACHE {
        map.clear();
    }
    map.insert(
        directory.to_path_buf(),
        ProcessTrackingState {
            generation,
            latest_produced_segment: Arc::new(AtomicI64::new(segment_number)),
            directory_stats: None,
            start_time_ticks: None,
        },
    );
}

fn cached_directory_stats(directory: &Path, now: Instant) -> Option<SessionDirectoryStats> {
    let map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.get(directory).and_then(|entry| {
        entry
            .directory_stats
            .as_ref()
            .filter(|stats| {
                now.saturating_duration_since(stats.checked_at) < SESSION_QUOTA_CACHE_TTL
            })
            .cloned()
    })
}

fn store_directory_stats(
    directory: &Path,
    generation: u64,
    segment_start_number: i64,
    stats: SessionDirectoryStats,
) {
    let mut map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = map.get_mut(directory) {
        entry.directory_stats = Some(stats);
        return;
    }
    if map.len() >= MAX_TRACKED_HLS_PROCESS_CACHE {
        map.clear();
    }
    map.insert(
        directory.to_path_buf(),
        ProcessTrackingState {
            generation,
            latest_produced_segment: Arc::new(AtomicI64::new(
                segment_start_number.saturating_sub(1),
            )),
            directory_stats: Some(stats),
            start_time_ticks: None,
        },
    );
}

fn clear_directory_stats(directory: &Path) {
    let mut map = HLS_PROCESS_TRACKING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = map.get_mut(directory) {
        entry.directory_stats = None;
    }
}

impl HlsManager {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self::new_with_executable(config_dir, ffmpeg_executable())
    }

    pub(super) fn new_with_executable(config_dir: PathBuf, ffmpeg_executable: String) -> Self {
        Self::new_with_limits(config_dir, ffmpeg_executable, DEFAULT_MIN_FREE_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests(config_dir: PathBuf, ffmpeg_executable: String) -> Self {
        Self::new_with_limits(config_dir, ffmpeg_executable, 0)
    }

    #[cfg(test)]
    pub(super) fn with_global_session_budget(self, bytes: u64) -> Self {
        self.runtime_write().global_budget_bytes = bytes;
        self
    }

    #[cfg(test)]
    pub(super) fn with_min_free_bytes(self, bytes: u64) -> Self {
        self.runtime_write().min_free_bytes = bytes;
        self
    }

    pub(super) fn new_with_limits(
        config_dir: PathBuf,
        ffmpeg_executable: String,
        min_free_bytes: u64,
    ) -> Self {
        let runtime = RuntimeTranscodeConfig {
            min_free_bytes,
            ..RuntimeTranscodeConfig::default()
        };
        Self {
            base_directory: config_dir.join("web-playback"),
            processes: Arc::new(RwLock::new(HashMap::new())),
            slots: Arc::new(std::sync::RwLock::new(TierSlots::new((
                MAX_REMUX_SESSIONS,
                MAX_HARDWARE_SESSIONS,
                MAX_SOFTWARE_SESSIONS,
            )))),
            runtime: Arc::new(std::sync::RwLock::new(runtime)),
            hardware_status: Arc::new(std::sync::RwLock::new(HardwareEncoderStatus::default())),
            ffmpeg_executable,
        }
    }

    fn runtime_read(&self) -> std::sync::RwLockReadGuard<'_, RuntimeTranscodeConfig> {
        self.runtime
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn runtime_write(&self) -> std::sync::RwLockWriteGuard<'_, RuntimeTranscodeConfig> {
        self.runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn runtime_snapshot(&self) -> RuntimeTranscodeConfig {
        self.runtime_read().clone()
    }

    /// Applies an administrator policy to sessions started from now on.
    ///
    /// Concurrency limits only rebuild the semaphores when they actually change: running sessions
    /// keep the permits they already hold, so nothing is interrupted mid-playback.
    pub(crate) fn apply_settings(
        &self,
        settings: &crate::application::transcoding::TranscodingSettings,
    ) {
        let previous_encoder = self.runtime_read().hardware_encoder.clone();
        let limits = (
            usize::try_from(settings.remux_sessions).unwrap_or(0),
            usize::try_from(settings.hardware_sessions).unwrap_or(0),
            usize::try_from(settings.software_sessions).unwrap_or(0),
        );
        {
            let mut slots = self
                .slots
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slots.limits != limits {
                *slots = TierSlots::new(limits);
            }
        }
        let runtime = RuntimeTranscodeConfig::from_settings(settings);
        let encoder_changed = previous_encoder != runtime.hardware_encoder;
        let next_encoder = runtime.hardware_encoder.clone();
        *self.runtime_write() = runtime;
        if encoder_changed {
            let mut status = self
                .hardware_status
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *status = HardwareEncoderStatus {
                encoder: next_encoder,
                available: false,
                checked_at_ms: 0,
                error: None,
            };
        }
    }

    pub(crate) fn hardware_status(&self) -> HardwareEncoderStatus {
        self.hardware_status
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn record_hardware_status(&self, status: HardwareEncoderStatus) {
        *self
            .hardware_status
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = status;
    }

    /// A configured encoder only counts as available once the self-test has passed.
    pub(crate) fn hardware_transcode_available(&self) -> bool {
        let has_encoder = self.runtime_read().hardware_encoder.is_some();
        has_encoder && self.hardware_status().available
    }

    /// Runs a one-frame encode with the configured hardware encoder and records the result.
    pub(crate) async fn probe_hardware_encoder(&self) -> HardwareEncoderStatus {
        let runtime = self.runtime_snapshot();
        let Some(encoder) = runtime.hardware_encoder.clone() else {
            let status = HardwareEncoderStatus {
                encoder: None,
                available: false,
                checked_at_ms: unix_millis(),
                error: None,
            };
            self.record_hardware_status(status.clone());
            return status;
        };
        let encoding = FfmpegEncodingOptions {
            // The probe source is generated by lavfi, so decode acceleration must stay off.
            hardware_decode: false,
            ..FfmpegEncodingOptions::from_runtime(&runtime)
        };
        let args = hardware_probe_args(&encoding);
        let result = tokio::time::timeout(
            HARDWARE_PROBE_TIMEOUT,
            Command::new(&self.ffmpeg_executable)
                .args(&args)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let (available, error) = match result {
            Ok(Ok(output)) if output.status.success() => (true, None),
            Ok(Ok(output)) => (
                false,
                Some(sanitize_probe_error(&String::from_utf8_lossy(
                    &output.stderr,
                ))),
            ),
            Ok(Err(error)) => (false, Some(format!("无法启动 FFmpeg：{error}"))),
            Err(_) => (false, Some("编码器自检超时".to_owned())),
        };
        let status = HardwareEncoderStatus {
            encoder: Some(encoder),
            available,
            checked_at_ms: unix_millis(),
            error,
        };
        self.record_hardware_status(status.clone());
        status
    }

    /// Current transcode tier of a registered HLS session, if one exists.
    pub(crate) async fn session_tier(&self, session_id: &str) -> Option<ServerTier> {
        self.processes
            .read()
            .await
            .get(session_id)
            .map(|process| process.specification.tier)
    }

    /// Restarts a hardware session as software transcoding after a failed start.
    /// Returns the new tier when a hardware session was actually restarted as software.
    pub(crate) async fn downgrade_to_software(
        &self,
        session_id: &str,
    ) -> Result<Option<ServerTier>, HlsError> {
        let directory = self.validated_session_directory(session_id)?;
        let lifecycle_lock = session_lifecycle_lock(&directory);
        let _lifecycle = lifecycle_lock.lock().await;
        let (specification, runtime_ticks, segment_start_number) = {
            let processes = self.processes.read().await;
            let process = processes.get(session_id).ok_or(HlsError::NotFound)?;
            let segment_start_number = process.state.lock().await.segment_start_number;
            (
                process.specification.clone(),
                process.runtime_ticks,
                segment_start_number,
            )
        };
        if specification.tier != ServerTier::HardwareTranscode {
            return Ok(None);
        }
        let start_time_ticks = tracked_start_time_ticks(&directory).or_else(|| {
            (segment_start_number > 0)
                .then(|| segment_start_number.saturating_mul(HLS_SEGMENT_DURATION_TICKS))
        });
        self.stop_locked(session_id, &directory).await?;
        let mut specification = specification;
        specification.tier = ServerTier::SoftwareTranscode;
        specification.encoding.hardware_encoder = None;
        let spawn_immediately = !specification.emby_vod;
        self.start_process_locked(
            session_id,
            &directory,
            specification,
            start_time_ticks,
            runtime_ticks,
            spawn_immediately,
        )
        .await?;
        Ok(Some(ServerTier::SoftwareTranscode))
    }

    pub(crate) fn with_executable(mut self, executable: String) -> Self {
        self.ffmpeg_executable = executable;
        self
    }

    #[cfg(test)]
    pub(crate) async fn start(
        &self,
        session_id: &str,
        tier: ServerTier,
        input: &Path,
        video_bitrate: Option<i64>,
        start_time_ticks: Option<i64>,
        runtime_ticks: Option<i64>,
    ) -> Result<(), HlsError> {
        self.start_with_audio(
            session_id,
            tier,
            input,
            HlsWebStartOptions {
                video_bitrate,
                video_height: None,
                start_time_ticks,
                runtime_ticks,
                audio_stream_index: None,
            },
        )
        .await
    }

    pub(crate) async fn start_with_audio(
        &self,
        session_id: &str,
        tier: ServerTier,
        input: &Path,
        options: HlsWebStartOptions,
    ) -> Result<(), HlsError> {
        let runtime = self.runtime_snapshot();
        let mut encoding = FfmpegEncodingOptions::from_runtime(&runtime);
        encoding.max_output_height =
            effective_max_output_height(runtime.max_output_height, options.video_height);
        self.start_process(
            session_id,
            HlsProcessSpecification {
                input: input.to_path_buf(),
                tier,
                video_bitrate: options.video_bitrate,
                audio_stream_index: options.audio_stream_index,
                emby_vod: false,
                segment_container: HlsSegmentContainer::FragmentedMp4,
                encoding,
            },
            options.start_time_ticks,
            options.runtime_ticks,
            true,
        )
        .await
    }

    pub(crate) async fn start_emby_vod(
        &self,
        session_id: &str,
        tier: ServerTier,
        input: &Path,
        video_bitrate: Option<i64>,
        options: HlsStartOptions,
    ) -> Result<(), HlsError> {
        self.start_process(
            session_id,
            HlsProcessSpecification {
                input: input.to_path_buf(),
                tier,
                video_bitrate,
                audio_stream_index: None,
                emby_vod: true,
                segment_container: options.segment_container,
                encoding: FfmpegEncodingOptions::from_runtime(&self.runtime_snapshot()),
            },
            options.start_time_ticks,
            options.runtime_ticks,
            false,
        )
        .await
    }

    async fn start_process(
        &self,
        session_id: &str,
        specification: HlsProcessSpecification,
        start_time_ticks: Option<i64>,
        runtime_ticks: Option<i64>,
        spawn_immediately: bool,
    ) -> Result<(), HlsError> {
        let directory = self.validated_session_directory(session_id)?;
        let lifecycle_lock = session_lifecycle_lock(&directory);
        let _lifecycle = lifecycle_lock.lock().await;
        self.start_process_locked(
            session_id,
            &directory,
            specification,
            start_time_ticks,
            runtime_ticks,
            spawn_immediately,
        )
        .await
    }

    async fn start_process_locked(
        &self,
        session_id: &str,
        directory: &Path,
        specification: HlsProcessSpecification,
        start_time_ticks: Option<i64>,
        runtime_ticks: Option<i64>,
        spawn_immediately: bool,
    ) -> Result<(), HlsError> {
        let runtime = self.runtime_snapshot();
        if !runtime.enabled {
            return Err(HlsError::Limit);
        }
        fs::create_dir_all(&self.base_directory)
            .await
            .map_err(HlsError::Io)?;
        if !has_sufficient_free_space(&self.base_directory, runtime.min_free_bytes).await {
            return Err(HlsError::Limit);
        }
        if !self
            .session_bytes_within_global_budget(runtime.global_budget_bytes)
            .await?
        {
            tracing::warn!(
                budget_bytes = runtime.global_budget_bytes,
                session_id = %session_id,
                "refusing to start Web HLS: the global disk budget is exhausted"
            );
            return Err(HlsError::Limit);
        }
        // Stop and clean up any previous process for this session BEFORE creating the fresh
        // directory and spawning the new child so the old cleanup can never delete live output.
        let previous = self.processes.write().await.remove(session_id);
        if let Some(previous) = previous {
            stop_hls_process(previous).await;
        }
        let permit = if spawn_immediately {
            Some(self.acquire_permit(specification.tier)?)
        } else {
            None
        };
        fs::create_dir_all(directory).await.map_err(HlsError::Io)?;
        let segment_start_number = hls_start_number(start_time_ticks);
        let generation = 0;
        let progress = Arc::new(Mutex::new(HlsProgressSnapshot {
            generation,
            ..HlsProgressSnapshot::default()
        }));
        let state_notify = Arc::new(Notify::new());
        let init = hls_init_path(
            directory,
            specification.emby_vod,
            generation,
            specification.segment_container,
        );
        let manifest = hls_manifest_path(directory, specification.emby_vod, generation);
        let child = if spawn_immediately {
            match self.spawn_child(
                &specification,
                HlsChildRequest {
                    directory,
                    init: &init,
                    manifest: &manifest,
                    generation,
                    start_time_ticks,
                },
                Arc::clone(&progress),
                Arc::clone(&state_notify),
            ) {
                Ok(child) => Some(child),
                Err(error) => {
                    let _ = fs::remove_dir_all(directory).await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let process = Arc::new(HlsProcess {
            directory: directory.to_path_buf(),
            initial_manifest: manifest.clone(),
            runtime_ticks: runtime_ticks.filter(|ticks| *ticks > 0),
            specification,
            state: Mutex::new(HlsProcessState {
                child,
                generation,
                emby_segment_generations: HashMap::new(),
                init,
                manifest,
                permit,
                segment_start_number,
                started: spawn_immediately,
                stopping: false,
                stopped: false,
            }),
            restart: Mutex::new(()),
            quota: Mutex::new(SessionQuotaCache::default()),
            progress,
            state_notify,
            restarting: Arc::new(AtomicBool::new(false)),
        });
        self.processes
            .write()
            .await
            .insert(session_id.to_owned(), process);
        reset_process_tracking(directory, generation, segment_start_number, false);
        record_process_start_time_ticks(directory, start_time_ticks);
        Ok(())
    }

    fn spawn_child(
        &self,
        specification: &HlsProcessSpecification,
        request: HlsChildRequest<'_>,
        progress: Arc<Mutex<HlsProgressSnapshot>>,
        state_notify: Arc<Notify>,
    ) -> Result<Child, HlsError> {
        let HlsChildRequest {
            directory,
            init,
            manifest,
            generation,
            start_time_ticks,
        } = request;
        let init_file_name = init.file_name().and_then(|name| name.to_str());
        let args = if specification.emby_vod {
            ffmpeg_args_for_output_with_audio(
                &specification.input,
                specification.tier,
                &specification.encoding,
                specification.video_bitrate,
                FfmpegTimelineOptions {
                    start_time_ticks,
                    audio_stream_index: specification.audio_stream_index,
                },
                HlsOutput {
                    init_file_name: init_file_name.unwrap_or("init.mp4"),
                    manifest,
                    segment_file_name: hls_segment_pattern(
                        directory,
                        true,
                        generation,
                        specification.segment_container,
                    )
                    .to_string_lossy()
                    .into_owned(),
                    segment_container: specification.segment_container,
                    preserve_input_timestamps: true,
                    normalize_aac_channel_layout: false,
                },
            )?
        } else {
            let manifest = directory.join("index.m3u8");
            ffmpeg_args_for_output_with_audio(
                &specification.input,
                specification.tier,
                &specification.encoding,
                specification.video_bitrate,
                FfmpegTimelineOptions {
                    start_time_ticks,
                    audio_stream_index: specification.audio_stream_index,
                },
                HlsOutput {
                    init_file_name: init_file_name.unwrap_or("init.mp4"),
                    manifest: &manifest,
                    segment_file_name: directory
                        .join("segment_%06d.m4s")
                        .to_string_lossy()
                        .into_owned(),
                    segment_container: specification.segment_container,
                    preserve_input_timestamps: false,
                    normalize_aac_channel_layout: true,
                },
            )?
        };
        let mut command = Command::new(&self.ffmpeg_executable);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            command.process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|error| HlsError::Spawn(format!("failed to start HLS process: {error}")))?;
        if let Some(mut stderr) = child.stderr.take() {
            let notify = Arc::clone(&state_notify);
            tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                notify.notify_waiters();
            });
        }
        if let Some(stdout) = child.stdout.take() {
            let notify = Arc::clone(&state_notify);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    // Bound each read so a malformed producer cannot grow this buffer without
                    // limit; `read_until` stops at the newline or at `MAX_PROGRESS_LINE_BYTES`.
                    let read = match (&mut reader)
                        .take(MAX_PROGRESS_LINE_BYTES as u64)
                        .read_until(b'\n', &mut line)
                        .await
                    {
                        Ok(read) => read,
                        Err(_) => break,
                    };
                    if read == 0 {
                        break;
                    }
                    let Ok(text) = std::str::from_utf8(&line) else {
                        continue;
                    };
                    let now_ms = unix_millis();
                    let is_block_end = text.trim_start().starts_with("progress=");
                    let should_notify = {
                        let mut snapshot = progress.lock().await;
                        if snapshot.generation != generation {
                            *snapshot = HlsProgressSnapshot {
                                generation,
                                ..HlsProgressSnapshot::default()
                            };
                        }
                        let had_progress = snapshot.updated_at_ms > 0;
                        let had_frame = snapshot.frame.is_some_and(|frames| frames > 0);
                        let changed = snapshot.apply_line(text, now_ms);
                        let gained_frame =
                            !had_frame && snapshot.frame.is_some_and(|frames| frames > 0);
                        changed && (!had_progress || gained_frame || is_block_end)
                    };
                    if should_notify {
                        notify.notify_waiters();
                    }
                }
                notify.notify_waiters();
            });
        }
        Ok(child)
    }

    /// Whether the session's FFmpeg child is still running.
    #[cfg(test)]
    pub(crate) async fn process_alive(&self, session_id: &str) -> Result<bool, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        let mut state = process.state.lock().await;
        if state.stopping || state.stopped {
            return Ok(false);
        }
        if process.restarting.load(Ordering::Acquire) {
            return Ok(true);
        }
        match state.child.as_mut() {
            Some(child) => Ok(child.try_wait().map_err(HlsError::Io)?.is_none()),
            None => Ok(false),
        }
    }

    /// Waits up to `max_wait` for an HLS startup to prove healthy or fail early.
    ///
    /// Returns `true` immediately as soon as the initial manifest appears on disk or FFmpeg
    /// reports encoded frames while still running, `false` immediately if the child exits before
    /// producing a manifest or the session stops, and `true` if the child is still running when
    /// `max_wait` elapses.
    pub(crate) async fn wait_for_startup_health(
        &self,
        session_id: &str,
        max_wait: Duration,
    ) -> bool {
        let Some(process) = self.processes.read().await.get(session_id).cloned() else {
            return false;
        };
        let manifest = process.initial_manifest.clone();
        let deadline = Instant::now() + max_wait;
        let mut poll_interval = HLS_INITIAL_POLL_INTERVAL;
        loop {
            let notified = process.state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if fs::metadata(&manifest)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                return true;
            }
            let is_current = self
                .processes
                .read()
                .await
                .get(session_id)
                .is_some_and(|current| Arc::ptr_eq(current, &process));
            if !is_current {
                return false;
            }
            let alive = {
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    false
                } else if process.restarting.load(Ordering::Acquire) {
                    true
                } else {
                    match state.child.as_mut() {
                        Some(child) => child.try_wait().ok().flatten().is_none(),
                        None => false,
                    }
                }
            };
            if !alive {
                return fs::metadata(&manifest)
                    .await
                    .is_ok_and(|metadata| metadata.is_file());
            }
            let has_encoded_frame = {
                let snapshot = process.progress.lock().await;
                snapshot.frame.is_some_and(|frames| frames > 0) && !snapshot.finished
            };
            if has_encoded_frame {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            if remaining.is_zero() {
                return true;
            }
            let wait_for = poll_interval.min(remaining);
            tokio::select! {
                biased;
                _ = &mut notified => {
                    poll_interval = HLS_NOTIFY_RECHECK_INTERVAL;
                }
                _ = sleep(wait_for) => {
                    poll_interval = next_poll_interval(poll_interval);
                }
            }
        }
    }

    /// Latest FFmpeg progress for one HLS session, or `None` before FFmpeg reported anything.
    pub(crate) async fn progress(&self, session_id: &str) -> Option<HlsProgressSnapshot> {
        let process = self.processes.read().await.get(session_id).cloned()?;
        let snapshot = process.progress.lock().await.clone();
        (snapshot.updated_at_ms > 0).then_some(snapshot)
    }

    pub(crate) async fn start_for_initial_asset(
        &self,
        session_id: &str,
        asset: Option<&str>,
    ) -> Result<(), HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        if let Some(asset) = asset
            && !is_valid_asset(asset, process.specification.segment_container)
        {
            return Err(HlsError::InvalidAsset);
        }
        {
            let state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
            if state.started || state.child.is_some() || process.restarting.load(Ordering::Acquire)
            {
                return Ok(());
            }
        }
        let requested_segment = match asset {
            Some(asset) if asset_segment_number(asset)?.is_some() => {
                asset_segment_number(asset)?.unwrap_or(0)
            }
            Some(asset) if emby_init_segment_number(asset).is_some() => {
                emby_init_segment_number(asset).unwrap_or(0)
            }
            _ => process.state.lock().await.segment_start_number,
        };
        let requested_path = match asset {
            Some(asset)
                if is_emby_generation_asset(asset, process.specification.segment_container) =>
            {
                process.directory.join(asset)
            }
            Some("init.mp4") => emby_asset_path(&process, "init.mp4").await,
            Some(asset)
                if asset_segment_number(asset)?.is_some()
                    || emby_init_segment_number(asset).is_some() =>
            {
                emby_asset_path(&process, asset).await
            }
            _ => process.directory.join(format!(
                "segment_{requested_segment:06}.{}",
                process.specification.segment_container.segment_extension()
            )),
        };
        self.restart_for_segment(session_id, &process, requested_segment, &requested_path)
            .await?;
        Ok(())
    }

    pub(crate) async fn wait_for_manifest(&self, session_id: &str) -> Result<PathBuf, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        let manifest = process.initial_manifest.clone();
        if process.specification.emby_vod && fs::metadata(&manifest).await.is_err() {
            let initial_segment = process.state.lock().await.segment_start_number;
            let initial_segment_path = process.directory.join(format!(
                "segment_{initial_segment:06}.{}",
                process.specification.segment_container.segment_extension()
            ));
            self.restart_for_segment(session_id, &process, initial_segment, &initial_segment_path)
                .await?;
        }
        let deadline = Instant::now() + MANIFEST_WAIT_TIMEOUT;
        let mut poll_interval = HLS_INITIAL_POLL_INTERVAL;
        loop {
            let notified = process.state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if fs::metadata(&manifest)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                return Ok(manifest);
            }
            let (stopping, finished) = {
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    (true, true)
                } else if process.restarting.load(Ordering::Acquire) {
                    (false, false)
                } else {
                    let finished = match state.child.as_mut() {
                        Some(child) => child.try_wait().map_err(HlsError::Io)?.is_some(),
                        None => true,
                    };
                    (false, finished)
                }
            };
            if stopping {
                return Err(HlsError::Failed);
            }
            if finished {
                if fs::metadata(&manifest)
                    .await
                    .is_ok_and(|metadata| metadata.is_file())
                {
                    return Ok(manifest);
                }
                return Err(HlsError::Failed);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(HlsError::Failed);
            };
            if remaining.is_zero() {
                return Err(HlsError::Failed);
            }
            let wait_for = poll_interval.min(remaining);
            tokio::select! {
                biased;
                _ = &mut notified => {
                    poll_interval = HLS_NOTIFY_RECHECK_INTERVAL;
                }
                _ = sleep(wait_for) => {
                    poll_interval = next_poll_interval(poll_interval);
                }
            }
        }
    }

    pub(crate) async fn asset_path(
        &self,
        session_id: &str,
        asset: &str,
    ) -> Result<PathBuf, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        if !is_valid_asset(asset, process.specification.segment_container) {
            return Err(HlsError::InvalidAsset);
        }
        asset_segment_number(asset)?;
        let path = process.directory.join(asset);
        if !path.starts_with(&process.directory) {
            return Err(HlsError::InvalidAsset);
        }
        Ok(path)
    }

    pub(crate) async fn wait_for_asset(
        &self,
        session_id: &str,
        asset: &str,
    ) -> Result<PathBuf, HlsError> {
        let segment_number = asset_segment_number(asset)?;
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        if !is_valid_asset(asset, process.specification.segment_container) {
            return Err(HlsError::InvalidAsset);
        }
        let is_emby_init = process.specification.emby_vod
            && process
                .specification
                .segment_container
                .uses_initialization_segment()
            && (asset == "init.mp4" || emby_init_segment_number(asset).is_some());
        let public_path = process.directory.join(asset);
        if !public_path.starts_with(&process.directory) {
            return Err(HlsError::InvalidAsset);
        }
        let generation_segment = if process.specification.emby_vod
            && !is_emby_generation_asset(asset, process.specification.segment_container)
        {
            match (segment_number, emby_init_segment_number(asset)) {
                (Some(segment_number), _) | (None, Some(segment_number)) => Some(segment_number),
                (None, None) if is_emby_init => {
                    Some(process.state.lock().await.segment_start_number)
                }
                (None, None) => None,
            }
        } else {
            None
        };
        let initial_path = emby_asset_path(&process, asset).await;
        let mut schedule = if let Some(segment_number) = generation_segment {
            Some(
                self.restart_for_segment(session_id, &process, segment_number, &initial_path)
                    .await?,
            )
        } else {
            None
        };
        let deadline = Instant::now() + HLS_ASSET_WAIT_TIMEOUT;
        let mut poll_interval = HLS_INITIAL_POLL_INTERVAL;
        loop {
            let notified = process.state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let path = if let Some(schedule) = schedule.as_ref() {
                emby_asset_path_for_generation(&process, asset, schedule.generation)
            } else {
                emby_asset_path(&process, asset).await
            };
            if fs::metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                if let Some(segment_number) = segment_number
                    && let Some(schedule) = schedule.as_ref()
                {
                    record_produced_segment(
                        &process.directory,
                        schedule.generation,
                        segment_number,
                    );
                }
                return Ok(path);
            }
            let current_process = self
                .processes
                .read()
                .await
                .get(session_id)
                .cloned()
                .ok_or(HlsError::NotFound)?;
            if !Arc::ptr_eq(&current_process, &process) {
                return Err(HlsError::NotFound);
            }
            let (generation, stopping, finished) = {
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    (state.generation, true, true)
                } else if process.restarting.load(Ordering::Acquire) {
                    (state.generation, false, false)
                } else {
                    let finished = match state.child.as_mut() {
                        Some(child) => child.try_wait().map_err(HlsError::Io)?.is_some(),
                        None => true,
                    };
                    (state.generation, false, finished)
                }
            };
            if stopping {
                return Err(HlsError::NotFound);
            }
            if generation_segment.is_some()
                && schedule
                    .as_ref()
                    .is_some_and(|scheduled| scheduled.generation != generation)
            {
                return Err(HlsError::Superseded);
            }
            if finished {
                if fs::metadata(&path)
                    .await
                    .is_ok_and(|metadata| metadata.is_file())
                {
                    if let Some(segment_number) = segment_number
                        && let Some(schedule) = schedule.as_ref()
                    {
                        record_produced_segment(
                            &process.directory,
                            schedule.generation,
                            segment_number,
                        );
                    }
                    return Ok(path);
                }
                if let Some(segment_number) = generation_segment
                    && schedule
                        .as_ref()
                        .is_some_and(|scheduled| !scheduled.restarted)
                {
                    let current_generation = process.state.lock().await.generation;
                    let path = emby_asset_path_for_generation(&process, asset, current_generation);
                    schedule = Some(
                        self.restart_for_segment(session_id, &process, segment_number, &path)
                            .await?,
                    );
                    poll_interval = HLS_INITIAL_POLL_INTERVAL;
                    continue;
                }
                return Err(HlsError::Failed);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(HlsError::Failed);
            };
            if remaining.is_zero() {
                return Err(HlsError::Failed);
            }
            let wait_for = poll_interval.min(remaining);
            tokio::select! {
                biased;
                _ = &mut notified => {
                    poll_interval = HLS_NOTIFY_RECHECK_INTERVAL;
                }
                _ = sleep(wait_for) => {
                    poll_interval = next_poll_interval(poll_interval);
                }
            }
        }
    }

    async fn try_fast_segment_schedule(
        &self,
        session_id: &str,
        process: &Arc<HlsProcess>,
        requested_segment: i64,
        requested_path: &Path,
        is_init_asset: bool,
    ) -> Result<Option<SegmentSchedule>, HlsError> {
        let is_current_process = self
            .processes
            .read()
            .await
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, process));
        if !is_current_process {
            return Err(HlsError::NotFound);
        }
        let (generation, segment_start_number, bound_generation) = {
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
            if !state.started || process.restarting.load(Ordering::Acquire) {
                return Ok(None);
            }
            let finished = match state.child.as_mut() {
                Some(child) => child.try_wait().map_err(HlsError::Io)?.is_some(),
                None => true,
            };
            let bound_generation = if process.specification.emby_vod {
                state
                    .emby_segment_generations
                    .get(&requested_segment)
                    .copied()
            } else {
                None
            };
            if let Some(bound_gen) = bound_generation
                && bound_gen == state.generation
                && !finished
            {
                return Ok(Some(SegmentSchedule {
                    generation: bound_gen,
                    restarted: false,
                }));
            }
            let watermark = tracked_latest_segment(
                &process.directory,
                state.generation,
                state.segment_start_number,
            );
            if !finished
                && requested_segment >= state.segment_start_number
                && requested_segment.saturating_sub(watermark) <= HLS_SEGMENT_RESTART_GAP
            {
                let generation = state.generation;
                if process.specification.emby_vod {
                    remember_segment_generation(&mut state, requested_segment, generation);
                }
                return Ok(Some(SegmentSchedule {
                    generation,
                    restarted: false,
                }));
            }
            (
                state.generation,
                state.segment_start_number,
                bound_generation,
            )
        };
        if let Some(bound_gen) = bound_generation
            && bound_gen != generation
        {
            let bound_segment_path =
                emby_generation_asset_path(process, bound_gen, requested_segment, false);
            let bound_path =
                emby_generation_asset_path(process, bound_gen, requested_segment, is_init_asset);
            let bound_materialized = fs::metadata(&bound_segment_path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
                && (!is_init_asset
                    || fs::metadata(&bound_path)
                        .await
                        .is_ok_and(|metadata| metadata.is_file()));
            if bound_materialized {
                return Ok(Some(SegmentSchedule {
                    generation: bound_gen,
                    restarted: false,
                }));
            }
            // The older generation was superseded before materializing this segment; prune
            // the stale binding so a later seek back to this segment can reschedule cleanly.
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
            if state.emby_segment_generations.get(&requested_segment) == Some(&bound_gen) {
                state.emby_segment_generations.remove(&requested_segment);
            }
        }
        if requested_segment >= segment_start_number {
            let segment_path = if process.specification.emby_vod {
                emby_generation_asset_path(process, generation, requested_segment, false)
            } else {
                requested_path.to_path_buf()
            };
            let materialized = fs::metadata(&segment_path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
                && (!is_init_asset
                    || fs::metadata(requested_path)
                        .await
                        .is_ok_and(|metadata| metadata.is_file()));
            if materialized {
                record_produced_segment(&process.directory, generation, requested_segment);
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    return Err(HlsError::NotFound);
                }
                if state.generation == generation && !process.restarting.load(Ordering::Acquire) {
                    if process.specification.emby_vod {
                        remember_segment_generation(&mut state, requested_segment, generation);
                    }
                    return Ok(Some(SegmentSchedule {
                        generation,
                        restarted: false,
                    }));
                }
            }
        }
        Ok(None)
    }

    async fn restart_for_segment(
        &self,
        session_id: &str,
        process: &Arc<HlsProcess>,
        requested_segment: i64,
        requested_path: &Path,
    ) -> Result<SegmentSchedule, HlsError> {
        let is_init_asset = process.specification.emby_vod
            && process
                .specification
                .segment_container
                .uses_initialization_segment()
            && requested_path
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.ends_with("_init.mp4") || value == "init.mp4");
        if !process.restarting.load(Ordering::Acquire)
            && let Some(schedule) = self
                .try_fast_segment_schedule(
                    session_id,
                    process,
                    requested_segment,
                    requested_path,
                    is_init_asset,
                )
                .await?
        {
            return Ok(schedule);
        }
        let _restart = process.restart.lock().await;
        let is_current_process = self
            .processes
            .read()
            .await
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, process));
        if !is_current_process {
            return Err(HlsError::NotFound);
        }
        let snapshot = {
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
            let initial_start = !state.started && state.child.is_none();
            let needs_permit = state.permit.is_none();
            let finished = match state.child.as_mut() {
                Some(child) => child.try_wait().map_err(HlsError::Io)?.is_some(),
                None => true,
            };
            let bound_generation = if process.specification.emby_vod {
                state
                    .emby_segment_generations
                    .get(&requested_segment)
                    .copied()
            } else {
                None
            };
            RestartStateSnapshot {
                initial_start,
                needs_permit,
                finished,
                generation: state.generation,
                manifest: state.manifest.clone(),
                init: state.init.clone(),
                segment_start_number: state.segment_start_number,
                bound_generation,
            }
        };

        if process.specification.emby_vod
            && let Some(bound_generation) = snapshot.bound_generation
        {
            if bound_generation == snapshot.generation && !snapshot.finished {
                return Ok(SegmentSchedule {
                    generation: bound_generation,
                    restarted: false,
                });
            }
            if bound_generation != snapshot.generation {
                let bound_segment_path =
                    emby_generation_asset_path(process, bound_generation, requested_segment, false);
                let bound_path = emby_generation_asset_path(
                    process,
                    bound_generation,
                    requested_segment,
                    is_init_asset,
                );
                let bound_materialized = fs::metadata(&bound_segment_path)
                    .await
                    .is_ok_and(|metadata| metadata.is_file())
                    && (!is_init_asset
                        || fs::metadata(&bound_path)
                            .await
                            .is_ok_and(|metadata| metadata.is_file()));
                if bound_materialized {
                    return Ok(SegmentSchedule {
                        generation: bound_generation,
                        restarted: false,
                    });
                }
            }
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
            if state.emby_segment_generations.get(&requested_segment) == Some(&bound_generation) {
                state.emby_segment_generations.remove(&requested_segment);
            }
        }

        // Check whether the requested media segment is already materialized on disk before
        // reading & parsing the growing `.m3u8` file.
        if !snapshot.initial_start && requested_segment >= snapshot.segment_start_number {
            let segment_path = if process.specification.emby_vod {
                emby_generation_asset_path(process, snapshot.generation, requested_segment, false)
            } else {
                requested_path.to_path_buf()
            };
            let materialized = fs::metadata(&segment_path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
                && (!is_init_asset
                    || fs::metadata(requested_path)
                        .await
                        .is_ok_and(|metadata| metadata.is_file()));
            if materialized {
                record_produced_segment(&process.directory, snapshot.generation, requested_segment);
                if process.specification.emby_vod {
                    let mut state = process.state.lock().await;
                    if state.stopping || state.stopped {
                        return Err(HlsError::NotFound);
                    }
                    remember_segment_generation(&mut state, requested_segment, snapshot.generation);
                }
                return Ok(SegmentSchedule {
                    generation: snapshot.generation,
                    restarted: false,
                });
            }
        }

        let watermark = tracked_latest_segment(
            &process.directory,
            snapshot.generation,
            snapshot.segment_start_number,
        );
        // Only parse the growing `.m3u8` manifest on true forward-seek / cache-miss candidates
        // (or finished init probes) where the atomic watermark does not already cover the request.
        let needs_manifest_parse = !snapshot.initial_start
            && requested_segment >= snapshot.segment_start_number
            && ((!snapshot.finished
                && requested_segment.saturating_sub(watermark) > HLS_SEGMENT_RESTART_GAP)
                || (snapshot.finished && is_init_asset));
        let current_segment = if needs_manifest_parse {
            match latest_manifest_segment_number(&snapshot.manifest).await? {
                Some(latest) => {
                    record_produced_segment(&process.directory, snapshot.generation, latest);
                    latest.max(watermark)
                }
                None => watermark,
            }
        } else {
            watermark
        };
        let request_is_near_current_generation = requested_segment >= snapshot.segment_start_number
            && requested_segment.saturating_sub(current_segment) <= HLS_SEGMENT_RESTART_GAP;
        if request_is_near_current_generation
            && fs::metadata(requested_path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
        {
            if process.specification.emby_vod {
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    return Err(HlsError::NotFound);
                }
                remember_segment_generation(&mut state, requested_segment, snapshot.generation);
            }
            return Ok(SegmentSchedule {
                generation: snapshot.generation,
                restarted: false,
            });
        }
        let restart_reason = if snapshot.initial_start {
            Some("initial_request")
        } else if snapshot.finished {
            Some("process_finished")
        } else if requested_segment < snapshot.segment_start_number {
            Some("backward_seek")
        } else if requested_segment.saturating_sub(current_segment) > HLS_SEGMENT_RESTART_GAP {
            Some("forward_seek")
        } else {
            None
        };
        let Some(restart_reason) = restart_reason else {
            if process.specification.emby_vod {
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    return Err(HlsError::NotFound);
                }
                remember_segment_generation(&mut state, requested_segment, snapshot.generation);
            }
            return Ok(SegmentSchedule {
                generation: snapshot.generation,
                restarted: false,
            });
        };

        let wait_for_previous_init =
            process.specification.emby_vod && !snapshot.initial_start && !snapshot.finished;
        if wait_for_previous_init {
            let _ =
                wait_for_previous_init_file(&snapshot.init, process, PREVIOUS_INIT_WAIT_TIMEOUT)
                    .await;
        }
        {
            let state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
        }

        self.check_restart_resources(process).await?;
        let start_time_ticks = requested_segment
            .checked_mul(HLS_SEGMENT_DURATION_TICKS)
            .ok_or(HlsError::InvalidAsset)?;
        let permit = if snapshot.needs_permit {
            Some(self.acquire_permit(process.specification.tier)?)
        } else {
            None
        };
        let is_current_process = self
            .processes
            .read()
            .await
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, process));
        if !is_current_process {
            return Err(HlsError::NotFound);
        }

        let (restarting_guard, mut previous_child, generation, manifest, init) = {
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
            let generation = if snapshot.initial_start {
                state.generation
            } else {
                state.generation.saturating_add(1)
            };
            let manifest = if snapshot.initial_start {
                state.manifest.clone()
            } else {
                hls_manifest_path(&process.directory, true, generation)
            };
            let init = hls_init_path(
                &process.directory,
                true,
                generation,
                process.specification.segment_container,
            );
            let guard = RestartingGuard::acquire(process);
            let previous_child = state.child.take();
            if !snapshot.initial_start {
                // Publish the new generation before dropping the lock so superseded waiters wake
                // up and report `Superseded` instead of racing with the old child disappearing.
                state.generation = generation;
                state.init = init.clone();
                state.manifest = manifest.clone();
                state.segment_start_number = requested_segment;
            }
            (guard, previous_child, generation, manifest, init)
        };
        if previous_child.is_some() {
            process.state_notify.notify_waiters();
            stop_child(&mut previous_child).await;
        }
        {
            let state = process.state.lock().await;
            if state.stopping || state.stopped {
                return Err(HlsError::NotFound);
            }
        }
        let mut child = Some(self.spawn_child(
            &process.specification,
            HlsChildRequest {
                directory: &process.directory,
                init: &init,
                manifest: &manifest,
                generation,
                start_time_ticks: Some(start_time_ticks),
            },
            Arc::clone(&process.progress),
            Arc::clone(&process.state_notify),
        )?);
        tracing::info!(
            event = "emby_hls_segment_restart",
            session_id_prefix = %session_id.chars().take(8).collect::<String>(),
            segment_number = requested_segment,
            current_segment_number = current_segment,
            reason = restart_reason,
            "started Emby HLS transcoding at requested segment"
        );
        let aborted_by_stop = {
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                process.restarting.store(false, Ordering::Release);
                true
            } else {
                state.child = child.take();
                state.generation = generation;
                state.init = init;
                state.manifest = manifest;
                if let Some(permit) = permit {
                    state.permit = Some(permit);
                }
                state.segment_start_number = requested_segment;
                state.started = true;
                if process.specification.emby_vod {
                    remember_segment_generation(&mut state, requested_segment, generation);
                }
                reset_process_tracking(&process.directory, generation, requested_segment, true);
                process.restarting.store(false, Ordering::Release);
                false
            }
        };
        drop(restarting_guard);
        if aborted_by_stop {
            stop_child(&mut child).await;
            return Err(HlsError::NotFound);
        }
        Ok(SegmentSchedule {
            generation,
            restarted: true,
        })
    }

    async fn check_restart_resources(&self, process: &HlsProcess) -> Result<(), HlsError> {
        let runtime = self.runtime_snapshot();
        if !has_sufficient_free_space(&self.base_directory, runtime.min_free_bytes).await {
            return Err(HlsError::Limit);
        }
        let limit = runtime.session_quota_bytes;
        let stats = self
            .measure_and_cache_directory_stats(process, Some(limit))
            .await?;
        if stats.total_bytes > limit {
            return Err(HlsError::Limit);
        }
        Ok(())
    }

    pub(crate) async fn vod_manifest(&self, session_id: &str) -> Result<Option<String>, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        let Some(runtime_ticks) = process.runtime_ticks else {
            return Ok(None);
        };
        Ok(vod_manifest(
            runtime_ticks,
            process.specification.segment_container,
        ))
    }

    pub(crate) async fn session_directory(&self, session_id: &str) -> Result<PathBuf, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        Ok(process.directory.clone())
    }

    pub(crate) async fn has_started(&self, session_id: &str) -> Result<bool, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        let state = process.state.lock().await;
        let started =
            state.started || state.child.is_some() || process.restarting.load(Ordering::Acquire);
        Ok(started)
    }

    pub(crate) async fn segment_container(
        &self,
        session_id: &str,
    ) -> Result<HlsSegmentContainer, HlsError> {
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        Ok(process.specification.segment_container)
    }

    pub(crate) async fn within_quota(&self, session_id: &str) -> Result<bool, HlsError> {
        let limit = self.runtime_snapshot().session_quota_bytes;
        if limit == u64::MAX {
            return Ok(true);
        }
        let process = self
            .processes
            .read()
            .await
            .get(session_id)
            .cloned()
            .ok_or(HlsError::NotFound)?;
        Ok(self.cached_session_bytes(&process).await? <= limit)
    }

    /// Total bytes written by one session, measured fresh for the statistics response.
    ///
    /// Admission reuses the quota cache, but a one-second panel poll must not report the zero
    /// bytes that were measured before FFmpeg wrote its first segment. The single-pass scan also
    /// refreshes the cached latest-segment stats so status polls do not walk the directory twice.
    pub(crate) async fn session_bytes(&self, session_id: &str) -> Result<Option<u64>, HlsError> {
        let Some(process) = self.processes.read().await.get(session_id).cloned() else {
            return Ok(None);
        };
        let limit = self.runtime_snapshot().session_quota_bytes;
        let stats = self
            .measure_and_cache_directory_stats(&process, Some(limit))
            .await?;
        Ok(Some(stats.total_bytes))
    }

    /// Fresh single-pass snapshot of `(directory_bytes, latest_segment_bitrate_kbps)` for one
    /// session.
    ///
    /// Both values come from the exact same directory walk so status polls never scan the HLS
    /// temp directory twice and never mix a fresh byte count with a stale pre-segment bitrate.
    pub(crate) async fn session_directory_stats(
        &self,
        session_id: &str,
    ) -> Result<Option<(u64, Option<f64>)>, HlsError> {
        let Some(process) = self.processes.read().await.get(session_id).cloned() else {
            return Ok(None);
        };
        let stats = self
            .measure_and_cache_directory_stats(&process, None)
            .await?;
        Ok(Some((
            stats.total_bytes,
            segment_bitrate_kbps(stats.latest_segment_bytes),
        )))
    }

    /// Cached single-pass snapshot of `(directory_bytes, latest_segment_bitrate_kbps)` shared
    /// with quota admission.
    ///
    /// Reuses the [`SESSION_QUOTA_CACHE_TTL`] entry once at least one segment has been observed;
    /// while the session is still waiting for its first segment, refreshes so a pre-segment poll
    /// never creates a 5-second blind spot for `latestSegmentBitrateKbps`.
    pub(crate) async fn session_directory_stats_cached(
        &self,
        session_id: &str,
    ) -> Option<(u64, Option<f64>)> {
        let process = self.processes.read().await.get(session_id).cloned()?;
        if let Some(stats) = cached_directory_stats(&process.directory, Instant::now())
            && stats.latest_segment_bytes.is_some()
        {
            return Some((
                stats.total_bytes,
                segment_bitrate_kbps(stats.latest_segment_bytes),
            ));
        }
        let stats = self
            .measure_and_cache_directory_stats(&process, None)
            .await
            .ok()?;
        Some((
            stats.total_bytes,
            segment_bitrate_kbps(stats.latest_segment_bytes),
        ))
    }

    /// Total bytes written by one session, from the quota cache shared with admission.
    ///
    /// The cache is refreshed at most every [`SESSION_QUOTA_CACHE_TTL`], so the admin panel's two
    /// second poll does not walk the session directory on every tick; its `directoryBytes` may lag
    /// by up to that interval.
    #[cfg(test)]
    pub(crate) async fn session_bytes_cached(&self, session_id: &str) -> Option<u64> {
        let process = self.processes.read().await.get(session_id).cloned()?;
        self.cached_session_bytes(&process).await.ok()
    }

    async fn cached_session_bytes(&self, process: &HlsProcess) -> Result<u64, HlsError> {
        let limit = self.runtime_snapshot().session_quota_bytes;
        {
            let quota = process.quota.lock().await;
            if quota.is_fresh(Instant::now()) {
                return Ok(quota.total_bytes);
            }
        }
        match self
            .measure_and_cache_directory_stats(process, Some(limit))
            .await
        {
            Ok(stats) => Ok(stats.total_bytes),
            Err(error) => {
                let mut quota = process.quota.lock().await;
                quota.checked_at = None;
                clear_directory_stats(&process.directory);
                Err(error)
            }
        }
    }

    async fn measure_and_cache_directory_stats(
        &self,
        process: &HlsProcess,
        stop_above_limit: Option<u64>,
    ) -> Result<SessionDirectoryStats, HlsError> {
        let extension = process.specification.segment_container.segment_extension();
        let stats = scan_session_directory(&process.directory, extension, stop_above_limit).await?;
        {
            let mut quota = process.quota.lock().await;
            quota.total_bytes = stats.total_bytes;
            quota.checked_at = Some(stats.checked_at);
        }
        // Only cache the latest-segment bitrate when the walk scanned every file instead of
        // stopping early after exceeding the byte limit.
        let truncated = stop_above_limit.is_some_and(|limit| stats.total_bytes > limit);
        if !truncated {
            let (generation, start_number) = {
                let state = process.state.lock().await;
                (state.generation, state.segment_start_number)
            };
            store_directory_stats(&process.directory, generation, start_number, stats.clone());
        }
        Ok(stats)
    }

    /// The output height cap the running session was started with; `0` means no scaling.
    ///
    /// Captured with the session so a later policy change never rewrites what the running FFmpeg
    /// produces. `None` when no process holds the session (Direct Play, or already stopped).
    pub(crate) async fn output_height_cap(&self, session_id: &str) -> Option<u32> {
        let processes = self.processes.read().await;
        let process = processes.get(session_id)?;
        Some(process.specification.encoding.max_output_height)
    }

    /// Bitrate of the newest media segment, measured from the file FFmpeg just closed.
    ///
    /// The HLS muxer reports `bitrate=N/A` through `-progress`, so the encoded bitrate has to be
    /// derived from the segment itself: every segment covers [`HLS_SEGMENT_DURATION_TICKS`].
    /// Reuses the single-pass directory stats shared with the quota tracker so status polls do
    /// not walk and `stat` the HLS temp directory twice.
    #[cfg(test)]
    pub(crate) async fn latest_segment_bitrate_kbps(&self, session_id: &str) -> Option<f64> {
        self.session_directory_stats_cached(session_id)
            .await
            .and_then(|(_, bitrate)| bitrate)
    }

    /// Resolves the per-session directory without ever escaping the HLS root.
    ///
    /// Session identifiers arrive from HTTP paths and Emby playback callbacks, so they are
    /// validated before they are joined into a path that later gets recursively deleted.
    fn validated_session_directory(&self, session_id: &str) -> Result<PathBuf, HlsError> {
        if !is_safe_session_id(session_id) {
            return Err(HlsError::NotFound);
        }
        let directory = self.base_directory.join(session_id);
        if directory.parent() != Some(self.base_directory.as_path()) {
            return Err(HlsError::NotFound);
        }
        Ok(directory)
    }

    pub(crate) async fn stop(&self, session_id: &str) -> Result<(), HlsError> {
        let directory = self.validated_session_directory(session_id)?;
        let lifecycle_lock = session_lifecycle_lock(&directory);
        let _lifecycle = lifecycle_lock.lock().await;
        self.stop_locked(session_id, &directory).await
    }

    async fn stop_locked(&self, session_id: &str, directory: &Path) -> Result<(), HlsError> {
        let process = self.processes.write().await.remove(session_id);
        if let Some(process) = process {
            stop_hls_process(process).await;
        } else if fs::metadata(directory).await.is_ok() {
            fs::remove_dir_all(directory).await.map_err(HlsError::Io)?;
        }
        Ok(())
    }

    pub(crate) async fn cleanup_orphans(&self) -> Result<(), HlsError> {
        self.terminate_orphan_processes().await;
        fs::create_dir_all(&self.base_directory)
            .await
            .map_err(HlsError::Io)?;
        let mut entries = fs::read_dir(&self.base_directory)
            .await
            .map_err(HlsError::Io)?;
        while let Some(entry) = entries.next_entry().await.map_err(HlsError::Io)? {
            if entry.file_type().await.map_err(HlsError::Io)?.is_dir() {
                fs::remove_dir_all(entry.path())
                    .await
                    .map_err(HlsError::Io)?;
            }
        }
        Ok(())
    }

    /// Kills the ffmpeg children a crashed process left behind.
    ///
    /// Startup drops every session directory, but an ffmpeg process started by a previous
    /// incarnation keeps encoding into its deleted output paths, burning CPU until the host is
    /// rebooted. Session ids are regenerated per process, so any process whose command line
    /// mentions both our ffmpeg executable and the session directory base at startup is stale.
    async fn terminate_orphan_processes(&self) {
        let executable = escape_pgrep_pattern(&self.ffmpeg_executable);
        let base_directory = escape_pgrep_pattern(&self.base_directory.to_string_lossy());
        let (Some(by_executable), Some(by_directory)) = (
            process_ids_matching(&executable).await,
            process_ids_matching(&base_directory).await,
        ) else {
            tracing::warn!(
                "could not inspect the process table for orphaned Web HLS ffmpeg processes"
            );
            return;
        };
        let own_pid = std::process::id();
        let orphans = by_executable
            .intersection(&by_directory)
            .copied()
            .filter(|pid| *pid != own_pid)
            .collect::<Vec<_>>();
        for pid in &orphans {
            #[cfg(unix)]
            if let Ok(pid) = libc::pid_t::try_from(*pid) {
                // The process is unrelated to this incarnation, so it cannot be reaped normally.
                let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        if !orphans.is_empty() {
            tracing::warn!(
                processes = orphans.len(),
                "terminated orphaned Web HLS ffmpeg processes"
            );
        }
    }

    /// Checks that the existing session directories still fit the global disk budget.
    ///
    /// Uses the cached per-session quota totals when they are fresh and walks the session
    /// directory otherwise, so admitting a playback start never walks every segment on the hot
    /// path. Existing sessions are never evicted: a new start is refused instead.
    pub(super) async fn session_bytes_within_global_budget(
        &self,
        limit: u64,
    ) -> Result<bool, HlsError> {
        let processes = self
            .processes
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let now = Instant::now();
        let mut total_bytes = 0_u64;
        for process in processes {
            let cached = {
                let quota = process.quota.lock().await;
                quota.is_fresh(now).then_some(quota.total_bytes)
            };
            let bytes = match cached {
                Some(bytes) => bytes,
                None => match self
                    .measure_and_cache_directory_stats(&process, Some(limit))
                    .await
                {
                    Ok(stats) => stats.total_bytes,
                    // A registered process whose directory is already gone holds no space.
                    Err(HlsError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                        let mut quota = process.quota.lock().await;
                        quota.total_bytes = 0;
                        quota.checked_at = Some(Instant::now());
                        0
                    }
                    Err(error) => return Err(error),
                },
            };
            total_bytes = total_bytes.saturating_add(bytes);
            if total_bytes >= limit {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn acquire_permit(
        &self,
        tier: ServerTier,
    ) -> Result<OwnedSemaphorePermit, HlsError> {
        if tier == ServerTier::HardwareTranscode && self.runtime_read().hardware_encoder.is_none() {
            return Err(HlsError::Limit);
        }
        let semaphore = {
            let slots = self
                .slots
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match tier {
                ServerTier::Remux | ServerTier::AudioTranscode => Arc::clone(&slots.remux),
                ServerTier::HardwareTranscode => Arc::clone(&slots.hardware),
                ServerTier::SoftwareTranscode => Arc::clone(&slots.software),
                ServerTier::Direct => return Err(HlsError::InvalidAsset),
            }
        };
        semaphore.try_acquire_owned().map_err(|_| HlsError::Limit)
    }
}

struct RestartStateSnapshot {
    initial_start: bool,
    needs_permit: bool,
    finished: bool,
    generation: u64,
    manifest: PathBuf,
    init: PathBuf,
    segment_start_number: i64,
    bound_generation: Option<u64>,
}

struct RestartingGuard {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl RestartingGuard {
    fn acquire(process: &HlsProcess) -> Self {
        process.restarting.store(true, Ordering::Release);
        Self {
            flag: Arc::clone(&process.restarting),
            notify: Arc::clone(&process.state_notify),
        }
    }
}

impl Drop for RestartingGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        self.notify.notify_waiters();
    }
}

fn next_poll_interval(current: Duration) -> Duration {
    current.saturating_mul(2).min(HLS_MAX_POLL_INTERVAL)
}

pub(super) async fn stop_hls_process(process: Arc<HlsProcess>) {
    {
        let mut state = process.state.lock().await;
        state.stopping = true;
    }
    // Wake startup/manifest/asset waiters and any in-flight restart before taking `_restart`.
    process.state_notify.notify_waiters();

    let (mut child, permit) = {
        let _restart = process.restart.lock().await;
        let mut state = process.state.lock().await;
        state.stopping = true;
        state.stopped = true;
        (state.child.take(), state.permit.take())
    };
    process.state_notify.notify_waiters();

    stop_child(&mut child).await;
    // Release the concurrency slot only once the FFmpeg child has actually terminated.
    drop(permit);
    remove_process_tracking(&process.directory);
    let _ = fs::remove_dir_all(&process.directory).await;
}

fn segment_bitrate_kbps(bytes: Option<u64>) -> Option<f64> {
    let bytes = bytes?;
    let seconds = HLS_SEGMENT_DURATION_TICKS as f64 / 10_000_000.0;
    (bytes > 0).then(|| bytes as f64 * 8.0 / seconds / 1_000.0)
}

/// Walks a session directory in a single blocking pass, collecting total bytes and the newest
/// non-empty segment size together so quota admission and status polls never walk the directory
/// twice.
async fn scan_session_directory(
    directory: &Path,
    extension: &'static str,
    stop_above_limit: Option<u64>,
) -> Result<SessionDirectoryStats, HlsError> {
    let directory = directory.to_owned();
    let suffix = format!(".{extension}");
    let (total_bytes, latest_segment_bytes) =
        tokio::task::spawn_blocking(move || -> std::io::Result<(u64, Option<u64>)> {
            let mut total = 0_u64;
            let mut newest: Option<(i64, u64)> = None;
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let len = entry.metadata()?.len();
                total = total.saturating_add(len);
                if len > 0
                    && let Some(name) = entry.file_name().to_str()
                    && name.ends_with(&suffix)
                    && let Ok(Some(number)) = asset_segment_number(name)
                    && newest.is_none_or(|(newest_number, _)| number >= newest_number)
                {
                    newest = Some((number, len));
                }
                if stop_above_limit.is_some_and(|limit| total > limit) {
                    break;
                }
            }
            Ok((total, newest.map(|(_, bytes)| bytes)))
        })
        .await
        .map_err(|error| HlsError::Io(std::io::Error::other(error)))?
        .map_err(HlsError::Io)?;
    Ok(SessionDirectoryStats {
        checked_at: Instant::now(),
        total_bytes,
        latest_segment_bytes,
    })
}

pub(super) async fn wait_for_previous_init_file(
    path: &Path,
    process: &HlsProcess,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut poll_interval = HLS_INITIAL_POLL_INTERVAL;
    loop {
        let notified = process.state_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            return true;
        }
        let stop_waiting = {
            let mut state = process.state.lock().await;
            if state.stopping || state.stopped {
                true
            } else {
                match state.child.as_mut() {
                    Some(child) => child.try_wait().ok().flatten().is_some(),
                    None => true,
                }
            }
        };
        if stop_waiting {
            return fs::metadata(path)
                .await
                .is_ok_and(|metadata| metadata.is_file());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let wait_for = poll_interval.min(remaining);
        tokio::select! {
            biased;
            _ = &mut notified => {
                poll_interval = HLS_NOTIFY_RECHECK_INTERVAL;
            }
            _ = sleep(wait_for) => {
                poll_interval = next_poll_interval(poll_interval);
            }
        }
    }
}

pub(super) async fn latest_manifest_segment_number(
    manifest_path: &Path,
) -> Result<Option<i64>, HlsError> {
    let manifest = match fs::read_to_string(manifest_path).await {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(HlsError::Io(error)),
    };
    Ok(manifest
        .lines()
        .filter_map(|line| asset_segment_number(line.trim()).ok().flatten())
        .max())
}

pub(super) async fn emby_asset_path(process: &HlsProcess, asset: &str) -> PathBuf {
    if !process.specification.emby_vod {
        return process.directory.join(asset);
    }
    if is_emby_generation_asset(asset, process.specification.segment_container) {
        return process.directory.join(asset);
    }
    let state = process.state.lock().await;
    emby_asset_path_for_generation(process, asset, state.generation)
}

#[cfg(test)]
mod manager_optimization_tests {
    use super::*;

    fn test_emby_process(directory: PathBuf) -> Arc<HlsProcess> {
        Arc::new(HlsProcess {
            directory: directory.clone(),
            initial_manifest: directory.join("generation_000000.m3u8"),
            runtime_ticks: Some(600 * 10_000_000),
            specification: HlsProcessSpecification {
                input: PathBuf::from("/media/movie.mkv"),
                tier: ServerTier::Remux,
                video_bitrate: None,
                audio_stream_index: None,
                emby_vod: true,
                segment_container: HlsSegmentContainer::FragmentedMp4,
                encoding: FfmpegEncodingOptions::default(),
            },
            state: Mutex::new(HlsProcessState {
                child: None,
                generation: 0,
                emby_segment_generations: HashMap::new(),
                init: directory.join("generation_000000_init.mp4"),
                manifest: directory.join("generation_000000.m3u8"),
                permit: None,
                segment_start_number: 0,
                started: true,
                stopping: false,
                stopped: false,
            }),
            restart: Mutex::new(()),
            quota: Mutex::new(SessionQuotaCache::default()),
            progress: Arc::new(Mutex::new(HlsProgressSnapshot::default())),
            state_notify: Arc::new(Notify::new()),
            restarting: Arc::new(AtomicBool::new(false)),
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_for_segment_fast_path_skips_manifest_parse_using_watermark_and_materialized_file()
     {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config_dir = temp_dir.path().join("config");
        let manager = HlsManager::new_for_tests(config_dir.clone(), "/usr/bin/false".to_owned());
        let session_dir = config_dir.join("web-playback/watermark-fast-path");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        // Make the `.m3u8` path a directory so any attempt to read/parse it would fail with Io.
        std::fs::create_dir_all(session_dir.join("generation_000000.m3u8"))
            .expect("manifest directory sentinel");
        let child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleeper");
        let process = test_emby_process(session_dir.clone());
        process.state.lock().await.child = Some(child);
        reset_process_tracking(&session_dir, 0, 0, false);
        manager
            .processes
            .write()
            .await
            .insert("watermark-fast-path".to_owned(), Arc::clone(&process));

        // Within HLS_SEGMENT_RESTART_GAP of initial watermark (-1) -> fast path skips `.m3u8`.
        let seg_3_path = session_dir.join("generation_000000_segment_000003.m4s");
        let schedule = manager
            .restart_for_segment("watermark-fast-path", &process, 3, &seg_3_path)
            .await
            .expect("within watermark gap must not read manifest");
        assert_eq!(schedule.generation, 0);
        assert!(!schedule.restarted);

        // Materialized segment beyond the watermark advances the watermark without reading `.m3u8`.
        let seg_20_path = session_dir.join("generation_000000_segment_000020.m4s");
        std::fs::write(&seg_20_path, b"segment-20").expect("write segment 20");
        let schedule = manager
            .restart_for_segment("watermark-fast-path", &process, 20, &seg_20_path)
            .await
            .expect("materialized segment must bypass manifest parse");
        assert_eq!(schedule.generation, 0);
        assert!(!schedule.restarted);
        assert_eq!(tracked_latest_segment(&session_dir, 0, 0), 20);

        // Subsequent segment 25 is now within gap of the advanced watermark (20) -> zero disk I/O.
        let seg_25_path = session_dir.join("generation_000000_segment_000025.m4s");
        let schedule = manager
            .restart_for_segment("watermark-fast-path", &process, 25, &seg_25_path)
            .await
            .expect("advanced watermark must cover nearby segment without manifest parse");
        assert_eq!(schedule.generation, 0);
        assert!(!schedule.restarted);

        // True forward seek beyond watermark (segment 100, not on disk) MUST fall back to `.m3u8`
        // (hitting our directory sentinel and returning Io error rather than silently succeeding).
        let init_path = session_dir.join("generation_000000_init.mp4");
        std::fs::write(&init_path, b"init-0").expect("write init");
        let seek_result = manager
            .restart_for_segment("watermark-fast-path", &process, 100, &init_path)
            .await;
        assert!(
            matches!(seek_result, Err(HlsError::Io(_))),
            "init_000100.mp4 beyond watermark must not mistake generation_000000_init.mp4 for segment 100"
        );

        manager.stop("watermark-fast-path").await.expect("stop");
        assert!(cached_directory_stats(&session_dir, Instant::now()).is_none());
    }

    #[tokio::test]
    async fn single_pass_directory_stats_shares_quota_and_bitrate_cache() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config_dir = temp_dir.path().join("config");
        let manager = HlsManager::new_for_tests(config_dir.clone(), "/usr/bin/false".to_owned());
        let session_dir = config_dir.join("web-playback/shared-stats");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        std::fs::write(
            session_dir.join("generation_000000_segment_000000.m4s"),
            vec![1_u8; 2_000],
        )
        .expect("segment 0");
        std::fs::write(
            session_dir.join("generation_000000_segment_000001.m4s"),
            vec![2_u8; 4_000],
        )
        .expect("segment 1");
        let process = test_emby_process(session_dir.clone());
        manager
            .processes
            .write()
            .await
            .insert("shared-stats".to_owned(), Arc::clone(&process));

        // Measuring latest_segment_bitrate_kbps populates BOTH directory stats and process.quota.
        let bitrate = manager
            .latest_segment_bitrate_kbps("shared-stats")
            .await
            .expect("bitrate");
        assert!((bitrate - 8.0).abs() < 1e-6, "4000 bytes / 4s = 8 kbps");

        // Writing a new file inside the 5s TTL must NOT be seen by session_bytes_cached because
        // process.quota was already populated by the single pass above.
        std::fs::write(
            session_dir.join("generation_000000_segment_000002.m4s"),
            vec![3_u8; 8_000],
        )
        .expect("segment 2");
        assert_eq!(
            manager.session_bytes_cached("shared-stats").await,
            Some(6_000)
        );

        // Fresh session_bytes() measures all 14_000 bytes AND updates latest_segment_bitrate_kbps
        // in the same single pass so the next bitrate read sees 16 kbps without a second walk.
        assert_eq!(
            manager
                .session_bytes("shared-stats")
                .await
                .expect("fresh bytes"),
            Some(14_000)
        );
        let refreshed_bitrate = manager
            .latest_segment_bitrate_kbps("shared-stats")
            .await
            .expect("refreshed bitrate");
        assert!(
            (refreshed_bitrate - 16.0).abs() < 1e-6,
            "8000 bytes / 4s = 16 kbps"
        );

        manager.stop("shared-stats").await.expect("stop");
    }

    #[tokio::test]
    async fn single_pass_directory_stats_does_not_cache_missing_first_segment_blind_spot() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config_dir = temp_dir.path().join("config");
        let manager = HlsManager::new_for_tests(config_dir.clone(), "/usr/bin/false".to_owned());
        let session_dir = config_dir.join("web-playback/pre-first-segment");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        let process = test_emby_process(session_dir.clone());
        manager
            .processes
            .write()
            .await
            .insert("pre-first-segment".to_owned(), Arc::clone(&process));

        // Polling before FFmpeg writes its first segment sees 0 bytes and no bitrate.
        let initial = manager
            .session_directory_stats("pre-first-segment")
            .await
            .expect("initial scan")
            .expect("active session");
        assert_eq!(initial, (0, None));

        // As soon as the first segment lands inside the 5s TTL, both cached and fresh single-pass
        // readers must observe it immediately rather than returning a cached `None`.
        std::fs::write(session_dir.join("segment_000000.m4s"), vec![7_u8; 2_000])
            .expect("first segment");
        let (cached_bytes, cached_bitrate) = manager
            .session_directory_stats_cached("pre-first-segment")
            .await
            .expect("cached stats");
        assert_eq!(cached_bytes, 2_000);
        assert!((cached_bitrate.expect("first segment bitrate") - 4.0).abs() < 1e-6);

        let (fresh_bytes, fresh_bitrate) = manager
            .session_directory_stats("pre-first-segment")
            .await
            .expect("fresh scan")
            .expect("active session");
        assert_eq!(fresh_bytes, 2_000);
        assert!((fresh_bitrate.expect("fresh segment bitrate") - 4.0).abs() < 1e-6);

        manager.stop("pre-first-segment").await.expect("stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn emby_seek_back_to_previously_interrupted_unmaterialized_segment_is_not_poisoned() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let script = temp_dir.path().join("fake-ffmpeg-seek-back");
        let marker = temp_dir.path().join("seen-100");
        let script_body = format!(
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
printf '#EXTM3U\n#EXT-X-MAP:URI="%s"\n#EXTINF:4,\nsegment_%06d.m4s\n' "$init" "$start_number" > "$manifest"
printf init > "$directory/$init"
if [ "$start_number" -eq 100 ] && [ ! -f "{marker}" ]; then
  touch "{marker}"
  sleep 10
fi
segment_path=$(printf '%s' "$segment" | sed "s/%06d/$(printf '%06d' "$start_number")/")
printf 'segment-%s' "$start_number" > "$segment_path"
while :; do sleep 1; done
"##,
            marker = marker.display(),
        );
        tokio::fs::write(&script, script_body)
            .await
            .expect("write script");
        let mut permissions = tokio::fs::metadata(&script)
            .await
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .expect("chmod script");

        let manager = HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager
            .start_emby_vod(
                "seek-back-unmaterialized",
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
            .expect("start emby vod");
        manager
            .wait_for_manifest("seek-back-unmaterialized")
            .await
            .expect("initial manifest");

        // Start a seek to segment 100 that stalls before materializing segment 100.
        let stalled_manager = manager.clone();
        let stalled = tokio::spawn(async move {
            stalled_manager
                .wait_for_asset("seek-back-unmaterialized", "segment_000100.m4s")
                .await
        });
        let session_dir = manager
            .session_directory("seek-back-unmaterialized")
            .await
            .expect("session dir");
        for _ in 0..100 {
            if session_dir.join("generation_000001.m3u8").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(session_dir.join("generation_000001.m3u8").exists());

        // Seek away to segment 200: interrupts generation 1 before segment 100 is written.
        let seg_200 = manager
            .wait_for_asset("seek-back-unmaterialized", "segment_000200.m4s")
            .await
            .expect("seek to segment 200");
        assert_eq!(
            tokio::fs::read(seg_200).await.expect("read seg 200"),
            b"segment-200"
        );
        assert!(
            matches!(stalled.await.expect("join"), Err(HlsError::Superseded)),
            "in-flight waiter on the superseded generation must still see Superseded"
        );

        // Seeking BACK to segment 100 must clear the stale generation binding and succeed.
        let seg_100 = manager
            .wait_for_asset("seek-back-unmaterialized", "segment_000100.m4s")
            .await
            .expect("seek back to previously interrupted unmaterialized segment must succeed");
        assert_eq!(
            tokio::fs::read(seg_100).await.expect("read seg 100"),
            b"segment-100"
        );

        manager
            .stop("seek-back-unmaterialized")
            .await
            .expect("stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_downgrade_to_software_is_idempotent_keeps_live_dir_and_preserves_start_time()
     {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let args_log = temp_dir.path().join("args.log");
        let script = temp_dir.path().join("fake-ffmpeg-downgrade");
        let script_body = format!(
            r##"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "{args_log}"
manifest=""
is_hw=0
for arg in "$@"; do
  case "$arg" in
    *vaapi*|*videotoolbox*) is_hw=1 ;;
    *.m3u8) manifest="$arg" ;;
  esac
done
if [ "$is_hw" -eq 1 ]; then
  exit 1
fi
directory=$(dirname "$manifest")
mkdir -p "$directory"
printf '#EXTM3U\n#EXTINF:4,\nsegment_000003.m4s\n' > "$manifest"
while :; do sleep 1; done
"##,
            args_log = args_log.display(),
        );
        tokio::fs::write(&script, script_body)
            .await
            .expect("write script");
        let mut permissions = tokio::fs::metadata(&script)
            .await
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .expect("chmod script");

        let manager = HlsManager::new_for_tests(
            temp_dir.path().join("config"),
            script.to_string_lossy().into_owned(),
        );
        manager.runtime_write().hardware_encoder = Some("h264_videotoolbox".to_owned());
        let start_ticks = 12 * 10_000_000 + 5_000_000; // 12.5s -> segment 3
        manager
            .start(
                "concurrent-downgrade",
                ServerTier::HardwareTranscode,
                Path::new("input.mkv"),
                Some(2_000_000),
                Some(start_ticks),
                Some(600 * 10_000_000),
            )
            .await
            .expect("start hardware session");

        let (first, second) = tokio::join!(
            manager.downgrade_to_software("concurrent-downgrade"),
            manager.downgrade_to_software("concurrent-downgrade"),
        );
        let results = [
            first.expect("first downgrade"),
            second.expect("second downgrade"),
        ];
        assert_eq!(
            results
                .iter()
                .filter(|tier| **tier == Some(ServerTier::SoftwareTranscode))
                .count(),
            1,
            "exactly one concurrent caller must perform the hardware-to-software downgrade"
        );
        assert_eq!(
            results.iter().filter(|tier| tier.is_none()).count(),
            1,
            "the second concurrent caller must observe the session already downgraded"
        );

        let manifest = manager
            .wait_for_manifest("concurrent-downgrade")
            .await
            .expect("live software session directory and manifest must survive");
        assert!(manifest.is_file());

        let logged_args = tokio::fs::read_to_string(&args_log)
            .await
            .expect("read logged args");
        let software_line = logged_args
            .lines()
            .last()
            .expect("software ffmpeg invocation");
        assert!(
            software_line.contains("-ss 12.5"),
            "downgrade must preserve start_time_ticks (-ss 12.5): {software_line}"
        );
        assert!(
            software_line.contains("-start_number 3"),
            "downgrade must preserve segment_start_number (-start_number 3): {software_line}"
        );

        manager.stop("concurrent-downgrade").await.expect("stop");
    }
}
