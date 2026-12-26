use super::*;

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

    /// Restarts a hardware session as software transcoding after a failed start.
    /// Returns the new tier when a hardware session was actually restarted as software.
    pub(crate) async fn downgrade_to_software(
        &self,
        session_id: &str,
    ) -> Result<Option<ServerTier>, HlsError> {
        let (specification, runtime_ticks) = {
            let processes = self.processes.read().await;
            let process = processes.get(session_id).ok_or(HlsError::NotFound)?;
            (process.specification.clone(), process.runtime_ticks)
        };
        if specification.tier != ServerTier::HardwareTranscode {
            return Ok(None);
        }
        self.stop(session_id).await?;
        let mut specification = specification;
        specification.tier = ServerTier::SoftwareTranscode;
        specification.encoding.hardware_encoder = None;
        let spawn_immediately = !specification.emby_vod;
        self.start_process(
            session_id,
            specification,
            None,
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
        let runtime = self.runtime_snapshot();
        if !runtime.enabled {
            return Err(HlsError::Limit);
        }
        let permit = if spawn_immediately {
            Some(self.acquire_permit(specification.tier)?)
        } else {
            None
        };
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
        let directory = self.validated_session_directory(session_id)?;
        fs::create_dir_all(&directory).await.map_err(HlsError::Io)?;
        let segment_start_number = hls_start_number(start_time_ticks);
        let generation = 0;
        let progress = Arc::new(Mutex::new(HlsProgressSnapshot {
            generation,
            ..HlsProgressSnapshot::default()
        }));
        let state_notify = Arc::new(Notify::new());
        let init = hls_init_path(
            &directory,
            specification.emby_vod,
            generation,
            specification.segment_container,
        );
        let manifest = hls_manifest_path(&directory, specification.emby_vod, generation);
        let child = if spawn_immediately {
            match self.spawn_child(
                &specification,
                HlsChildRequest {
                    directory: &directory,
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
                    let _ = fs::remove_dir_all(&directory).await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let process = Arc::new(HlsProcess {
            directory,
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
        let previous = self
            .processes
            .write()
            .await
            .insert(session_id.to_owned(), process);
        if let Some(previous) = previous {
            stop_hls_process(previous).await;
        }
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

    async fn restart_for_segment(
        &self,
        session_id: &str,
        process: &Arc<HlsProcess>,
        requested_segment: i64,
        requested_path: &Path,
    ) -> Result<SegmentSchedule, HlsError> {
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

        let latest_segment = latest_manifest_segment_number(&snapshot.manifest).await?;
        let current_segment =
            latest_segment.unwrap_or_else(|| snapshot.segment_start_number.saturating_sub(1));
        if process.specification.emby_vod {
            let is_init_asset = process
                .specification
                .segment_container
                .uses_initialization_segment()
                && requested_path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.ends_with("_init.mp4") || value == "init.mp4");
            if let Some(bound_generation) = snapshot.bound_generation {
                if bound_generation == snapshot.generation && !snapshot.finished {
                    return Ok(SegmentSchedule {
                        generation: bound_generation,
                        restarted: false,
                    });
                }
                if bound_generation != snapshot.generation {
                    let bound_path = emby_generation_asset_path(
                        process,
                        bound_generation,
                        requested_segment,
                        is_init_asset,
                    );
                    if fs::metadata(bound_path)
                        .await
                        .is_ok_and(|metadata| metadata.is_file())
                    {
                        return Ok(SegmentSchedule {
                            generation: bound_generation,
                            restarted: false,
                        });
                    }
                    return Err(HlsError::Superseded);
                }
                let mut state = process.state.lock().await;
                if state.stopping || state.stopped {
                    return Err(HlsError::NotFound);
                }
                state.emby_segment_generations.remove(&requested_segment);
            }
        }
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
        let total_bytes = session_directory_bytes(&process.directory, limit).await?;
        let mut quota = process.quota.lock().await;
        quota.total_bytes = total_bytes;
        quota.checked_at = Some(Instant::now());
        if total_bytes > limit {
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
    /// bytes that were measured before FFmpeg wrote its first segment.
    pub(crate) async fn session_bytes(&self, session_id: &str) -> Result<Option<u64>, HlsError> {
        let Some(process) = self.processes.read().await.get(session_id).cloned() else {
            return Ok(None);
        };
        let limit = self.runtime_snapshot().session_quota_bytes;
        session_directory_bytes(&process.directory, limit)
            .await
            .map(Some)
    }

    /// Total bytes written by one session, from the quota cache shared with admission.
    ///
    /// The cache is refreshed at most every [`SESSION_QUOTA_CACHE_TTL`], so the admin panel's two
    /// second poll does not walk the session directory on every tick; its `directoryBytes` may lag
    /// by up to that interval.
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
        match session_directory_bytes(&process.directory, limit).await {
            Ok(total) => {
                let mut quota = process.quota.lock().await;
                quota.total_bytes = total;
                quota.checked_at = Some(Instant::now());
                Ok(total)
            }
            Err(error) => {
                let mut quota = process.quota.lock().await;
                quota.checked_at = None;
                Err(error)
            }
        }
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
    pub(crate) async fn latest_segment_bitrate_kbps(&self, session_id: &str) -> Option<f64> {
        let (directory, extension) = {
            let processes = self.processes.read().await;
            let process = processes.get(session_id)?;
            (
                process.directory.clone(),
                process.specification.segment_container.segment_extension(),
            )
        };
        let suffix = format!(".{extension}");
        let bytes = tokio::task::spawn_blocking(move || -> Option<u64> {
            let mut newest: Option<(i64, u64)> = None;
            let entries = std::fs::read_dir(&directory).ok()?;
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !name.ends_with(&suffix) {
                    continue;
                }
                let Ok(Some(number)) = asset_segment_number(name) else {
                    continue;
                };
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() || metadata.len() == 0 {
                    continue;
                }
                if newest.is_none_or(|(newest_number, _)| number >= newest_number) {
                    newest = Some((number, metadata.len()));
                }
            }
            newest.map(|(_, bytes)| bytes)
        })
        .await
        .ok()??;
        let seconds = HLS_SEGMENT_DURATION_TICKS as f64 / 10_000_000.0;
        (bytes > 0).then(|| bytes as f64 * 8.0 / seconds / 1_000.0)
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
        let process = self.processes.write().await.remove(session_id);
        if let Some(process) = process {
            stop_hls_process(process).await;
        } else if fs::metadata(&directory).await.is_ok() {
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
                None => {
                    let bytes = match session_directory_bytes(&process.directory, limit).await {
                        Ok(bytes) => bytes,
                        // A registered process whose directory is already gone holds no space.
                        Err(HlsError::Io(error))
                            if error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            0
                        }
                        Err(error) => return Err(error),
                    };
                    let mut quota = process.quota.lock().await;
                    quota.total_bytes = bytes;
                    quota.checked_at = Some(Instant::now());
                    bytes
                }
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
    let _ = fs::remove_dir_all(&process.directory).await;
}

pub(super) async fn session_directory_bytes(directory: &Path, limit: u64) -> Result<u64, HlsError> {
    let directory = directory.to_owned();
    // One blocking hop for the whole walk: per-entry `tokio::fs` calls would schedule a
    // separate blocking task for every segment file on every quota check.
    let total = tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
        let mut total = 0_u64;
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                total = total.saturating_add(entry.metadata()?.len());
                if total > limit {
                    break;
                }
            }
        }
        Ok(total)
    })
    .await
    .map_err(|error| HlsError::Io(std::io::Error::other(error)))?
    .map_err(HlsError::Io)?;
    Ok(total)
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
