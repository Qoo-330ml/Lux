use super::*;

impl WebPlaybackSessionService {
    pub(crate) async fn create_and_start_emby_hls(
        &self,
        input: CreateWebPlaybackSession<'_>,
        media_path: &std::path::Path,
        video_bitrate: Option<i64>,
        options: HlsStartOptions,
    ) -> Result<CreatedWebPlaybackSession, WebPlaybackSessionError> {
        let _start_guard = self
            .start_locks
            .lock(&emby_hls_start_key(
                input.user_id,
                input.item_id,
                input.media_source_id,
            ))
            .await;
        let user_id = input.user_id.to_owned();
        let settings = self.transcoding_settings().await;
        let created = self.create_with_settings(input, &settings).await?;
        let WebPlaybackPlan::ServerHls { tier } = created.plan else {
            return Ok(created);
        };
        if let Err(error) = self
            .start_emby_hls_with_settings(
                &settings,
                &created.id,
                tier,
                media_path,
                video_bitrate,
                options,
            )
            .await
        {
            let _ = self.fail(&created.id, &user_id, "HLS_START_FAILED").await;
            return Err(error);
        }
        Ok(created)
    }

    #[cfg(test)]
    pub(crate) async fn start_hls(
        &self,
        session_id: &str,
        tier: ServerTier,
        input: &std::path::Path,
        video_bitrate: Option<i64>,
        start_time_ticks: Option<i64>,
    ) -> Result<(), WebPlaybackSessionError> {
        let settings = self.transcoding_settings().await;
        self.start_hls_with_settings(
            &settings,
            session_id,
            tier,
            input,
            HlsWebStartOptions {
                video_bitrate,
                video_height: None,
                start_time_ticks,
                runtime_ticks: None,
                audio_stream_index: None,
            },
        )
        .await
    }

    /// Starts the Web HLS pipeline with a transcoding policy the caller already read.
    ///
    /// Every start re-applies the policy so a saved setting applies to the next session without a
    /// restart, while running sessions keep their captured parameters.
    pub(crate) async fn start_hls_with_settings(
        &self,
        settings: &TranscodingSettings,
        session_id: &str,
        tier: ServerTier,
        input: &std::path::Path,
        options: HlsWebStartOptions,
    ) -> Result<(), WebPlaybackSessionError> {
        self.hls.apply_settings(settings);
        self.hls
            .start_with_audio(session_id, tier, input, options)
            .await?;
        let directory = self.hls.session_directory(session_id).await?;
        let now = unix_timestamp();
        if !self
            .database
            .set_web_playback_temp_dir(session_id, &directory.to_string_lossy(), now)
            .await?
        {
            let _ = self.hls.stop(session_id).await;
            return Err(WebPlaybackSessionError::NotFound);
        }
        Ok(())
    }

    /// Current administrator transcoding policy; cached for [`CACHE_TTL`] and updated immediately
    /// by [`Self::apply_transcoding_settings`]. Unreadable rows fall back to defaults.
    pub(crate) async fn transcoding_settings(
        &self,
    ) -> crate::application::transcoding::TranscodingSettings {
        let now = Instant::now();
        {
            let guard = self
                .caches
                .transcoding_settings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((settings, stored_at)) = guard.as_ref()
                && now.saturating_duration_since(*stored_at) < CACHE_TTL
            {
                return settings.clone();
            }
        }
        let settings =
            crate::application::transcoding::read_transcoding_settings(&self.database).await;
        let mut guard = self
            .caches
            .transcoding_settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((settings.clone(), Instant::now()));
        settings
    }

    /// Applies a policy change immediately so capability reporting and the next session agree.
    pub(crate) fn apply_transcoding_settings(
        &self,
        settings: &crate::application::transcoding::TranscodingSettings,
    ) {
        {
            let mut guard = self
                .caches
                .transcoding_settings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some((settings.clone(), Instant::now()));
        }
        self.hls.apply_settings(settings);
    }

    /// Re-applies the stored policy and runs the hardware encoder self-test.
    pub(crate) async fn refresh_hardware_status(
        &self,
    ) -> crate::application::playback::hls::HardwareEncoderStatus {
        let settings =
            crate::application::transcoding::read_transcoding_settings(&self.database).await;
        self.apply_transcoding_settings(&settings);
        self.hls.probe_hardware_encoder().await
    }

    pub(crate) fn hardware_status(
        &self,
    ) -> crate::application::playback::hls::HardwareEncoderStatus {
        self.hls.hardware_status()
    }

    async fn mark_session_tier(
        &self,
        session_id: &str,
        tier: ServerTier,
    ) -> Result<(), WebPlaybackSessionError> {
        let Some(session) = self.database.find_web_playback_session(session_id).await? else {
            return Err(WebPlaybackSessionError::NotFound);
        };
        self.mark_known_session_tier(&session, tier).await
    }

    /// Records the tier for a session row the caller already read, avoiding a second read of the
    /// row just to learn its owner and plan.
    async fn mark_known_session_tier(
        &self,
        session: &StoredWebPlaybackSession,
        tier: ServerTier,
    ) -> Result<(), WebPlaybackSessionError> {
        if self
            .database
            .update_web_playback_session_tier(
                &session.id,
                &session.user_id,
                i64::from(tier.number()),
                &session.plan,
                unix_timestamp(),
            )
            .await?
        {
            self.caches.resource_contexts.remove(session.id.as_bytes());
            Ok(())
        } else {
            Err(WebPlaybackSessionError::NotFound)
        }
    }

    /// Event-driven startup health wait bounded by `max_wait`, waking immediately on early exit
    /// or initial manifest/frame readiness instead of sleeping a fixed duration.
    pub(crate) async fn wait_for_hls_start_health(
        &self,
        session_id: &str,
        max_wait: std::time::Duration,
    ) -> bool {
        self.hls.wait_for_startup_health(session_id, max_wait).await
    }

    /// Restarts a failed Web HLS start as software transcoding, when the policy allows it.
    pub(crate) async fn restart_with_software(
        &self,
        session_id: &str,
        input: &std::path::Path,
        video_bitrate: Option<i64>,
        video_height: Option<u32>,
        start_time_ticks: Option<i64>,
        audio_stream_index: Option<i64>,
    ) -> Result<ServerTier, WebPlaybackSessionError> {
        let settings = self.transcoding_settings().await;
        if settings.software_sessions <= 0 {
            return Err(WebPlaybackSessionError::Hls(HlsError::Limit));
        }
        let _ = self.hls.stop(session_id).await;
        self.start_hls_with_settings(
            &settings,
            session_id,
            ServerTier::SoftwareTranscode,
            input,
            HlsWebStartOptions {
                video_bitrate,
                video_height,
                start_time_ticks,
                runtime_ticks: None,
                audio_stream_index,
            },
        )
        .await?;
        self.mark_session_tier(session_id, ServerTier::SoftwareTranscode)
            .await?;
        Ok(ServerTier::SoftwareTranscode)
    }

    async fn start_emby_hls_with_settings(
        &self,
        settings: &TranscodingSettings,
        session_id: &str,
        tier: ServerTier,
        input: &std::path::Path,
        video_bitrate: Option<i64>,
        options: HlsStartOptions,
    ) -> Result<(), WebPlaybackSessionError> {
        self.hls.apply_settings(settings);
        self.hls
            .start_emby_vod(session_id, tier, input, video_bitrate, options)
            .await?;
        let directory = self.hls.session_directory(session_id).await?;
        let now = unix_timestamp();
        if !self
            .database
            .set_web_playback_temp_dir(session_id, &directory.to_string_lossy(), now)
            .await?
        {
            let _ = self.hls.stop(session_id).await;
            return Err(WebPlaybackSessionError::NotFound);
        }
        Ok(())
    }

    pub(crate) async fn wait_for_hls_manifest(
        &self,
        session_id: &str,
    ) -> Result<std::path::PathBuf, WebPlaybackSessionError> {
        if let Err(error) = self.activate_emby_hls_session(session_id, None).await {
            if matches!(&error, WebPlaybackSessionError::Hls(error) if error.is_terminal_process_failure())
            {
                self.stop_failed_hls_session(session_id).await;
            }
            return Err(error);
        }
        let initial_tier = self.hls.session_tier(session_id).await;
        match self.hls.wait_for_manifest(session_id).await {
            Ok(path) => Ok(path),
            Err(error) => {
                // A broken hardware encoder must not take playback down: restart the same
                // session on the software tier and only then report the failure.
                if error.is_terminal_process_failure() {
                    let downgraded = match self.hls.downgrade_to_software(session_id).await {
                        Ok(Some(tier)) => {
                            let _ = self.mark_session_tier(session_id, tier).await;
                            true
                        }
                        Ok(None) => {
                            initial_tier == Some(ServerTier::HardwareTranscode)
                                && self.hls.session_tier(session_id).await
                                    == Some(ServerTier::SoftwareTranscode)
                        }
                        Err(_) => false,
                    };
                    if downgraded {
                        match self.hls.wait_for_manifest(session_id).await {
                            Ok(path) => return Ok(path),
                            Err(retry) => {
                                if retry.is_terminal_process_failure() {
                                    self.stop_failed_hls_session(session_id).await;
                                }
                                return Err(retry.into());
                            }
                        }
                    }
                }
                self.stop_failed_hls_session(session_id).await;
                Err(error.into())
            }
        }
    }

    pub(crate) async fn hls_vod_manifest(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, WebPlaybackSessionError> {
        Ok(self.hls.vod_manifest(session_id).await?)
    }

    pub(crate) async fn wait_for_hls_asset(
        &self,
        session_id: &str,
        asset: &str,
    ) -> Result<std::path::PathBuf, WebPlaybackSessionError> {
        if let Err(error) = self
            .activate_emby_hls_session(session_id, Some(asset))
            .await
        {
            if matches!(&error, WebPlaybackSessionError::Hls(error) if error.is_terminal_process_failure())
            {
                self.stop_failed_hls_session(session_id).await;
            }
            return Err(error);
        }
        match self.hls.wait_for_asset(session_id, asset).await {
            Ok(path) => Ok(path),
            Err(error) => {
                if error.is_terminal_process_failure() {
                    self.stop_failed_hls_session(session_id).await;
                }
                Err(error.into())
            }
        }
    }

    async fn activate_emby_hls_session(
        &self,
        session_id: &str,
        asset: Option<&str>,
    ) -> Result<(), WebPlaybackSessionError> {
        if self.hls.has_started(session_id).await? {
            return Ok(());
        }
        let session = self
            .database
            .find_web_playback_session(session_id)
            .await?
            .ok_or(WebPlaybackSessionError::NotFound)?;
        let source_id = session
            .media_source_id
            .clone()
            .ok_or(WebPlaybackSessionError::NotFound)?;
        let _start_guard = self
            .start_locks
            .lock(&emby_hls_start_key(
                &session.user_id,
                &session.item_id,
                &source_id,
            ))
            .await;
        if self.hls.has_started(session_id).await? {
            return Ok(());
        }
        let active_sessions = self
            .database
            .find_active_web_playback_sessions_for_source(
                &session.user_id,
                &session.item_id,
                &source_id,
                "lux-emby",
            )
            .await?;
        for active_session in active_sessions {
            if active_session.id != session.id {
                self.stop(&active_session.id, &session.user_id).await?;
            }
        }
        let initial_tier = self.hls.session_tier(session_id).await;
        if let Err(error) = self.hls.start_for_initial_asset(session_id, asset).await {
            if error.is_terminal_process_failure() {
                match self.hls.downgrade_to_software(session_id).await {
                    Ok(Some(tier)) => {
                        self.mark_known_session_tier(&session, tier).await?;
                        self.hls.start_for_initial_asset(session_id, asset).await?;
                        return Ok(());
                    }
                    Ok(None)
                        if initial_tier == Some(ServerTier::HardwareTranscode)
                            && self.hls.session_tier(session_id).await
                                == Some(ServerTier::SoftwareTranscode) =>
                    {
                        self.hls.start_for_initial_asset(session_id, asset).await?;
                        return Ok(());
                    }
                    _ => {}
                }
            }
            return Err(error.into());
        }
        Ok(())
    }

    pub(crate) async fn hls_asset_path(
        &self,
        session_id: &str,
        asset: &str,
    ) -> Result<std::path::PathBuf, WebPlaybackSessionError> {
        Ok(self.hls.asset_path(session_id, asset).await?)
    }

    pub(crate) async fn hls_segment_container(
        &self,
        session_id: &str,
    ) -> Result<HlsSegmentContainer, WebPlaybackSessionError> {
        Ok(self.hls.segment_container(session_id).await?)
    }

    pub(crate) async fn hls_within_quota(
        &self,
        session_id: &str,
    ) -> Result<bool, WebPlaybackSessionError> {
        Ok(self.hls.within_quota(session_id).await?)
    }

    /// Read-only statistics for one live Web playback session.
    ///
    /// Only the owning user may read them; expired, stopped and unknown sessions are reported as
    /// missing so the endpoint cannot be used to probe another account's session identifiers.
    pub(crate) async fn stats(
        &self,
        session_id: &str,
        user_id: &str,
    ) -> Result<WebPlaybackStats, WebPlaybackSessionError> {
        let now = unix_timestamp();
        let session = self
            .database
            .find_web_playback_session(session_id)
            .await?
            .filter(|session| {
                session.user_id == user_id && session.state == "ACTIVE" && session.expires_at > now
            })
            .ok_or(WebPlaybackSessionError::NotFound)?;
        let (progress, latest_segment_bitrate_kbps, directory_bytes) =
            if session.plan == "SERVER_HLS" {
                let progress = self.hls.progress(session_id).await;
                let (directory_bytes, latest_segment_bitrate_kbps) = match self
                    .hls
                    .session_directory_stats(session_id)
                    .await
                    .ok()
                    .flatten()
                {
                    Some((bytes, bitrate)) => (Some(bytes), bitrate),
                    None => (None, None),
                };
                (progress, latest_segment_bitrate_kbps, directory_bytes)
            } else {
                (None, None, None)
            };
        let (video_width, video_height) = self.output_picture(&session).await;
        Ok(WebPlaybackStats {
            session,
            progress,
            latest_segment_bitrate_kbps,
            directory_bytes,
            video_width,
            video_height,
        })
    }

    /// The picture one session hands the browser, from the source probe and the encoder's cap.
    ///
    /// Nothing is probed here: the dimensions come from the stored stream details, and the cap
    /// from the parameters the running FFmpeg was started with. A session that copies the video
    /// track keeps the source picture, so only tiers 3 and 4 can be scaled down.
    async fn output_picture(
        &self,
        session: &StoredWebPlaybackSession,
    ) -> (Option<i64>, Option<i64>) {
        let Some(source_id) = session.media_source_id.as_deref() else {
            return (None, None);
        };
        let dimensions = self
            .database
            .find_media_source_video_dimensions(source_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let scales_video = session.plan == "SERVER_HLS" && session.tier >= 3;
        let cap = if scales_video {
            self.hls.output_height_cap(&session.id).await
        } else {
            None
        };
        match (dimensions.height, cap.map(i64::from).filter(|cap| *cap > 0)) {
            (Some(source_height), Some(cap)) if cap < source_height => (
                dimensions
                    .width
                    .and_then(|width| scaled_output_width(width, source_height, cap)),
                Some(cap),
            ),
            _ => (dimensions.width, dimensions.height),
        }
    }

    /// Active server-side transcodes with their live FFmpeg snapshot, for the admin page.
    ///
    /// The panel polls every two seconds, so the answer is built from the single listing query
    /// plus in-memory state: no per-session read of the row the listing already returned.
    pub(crate) async fn live_transcoding_sessions(
        &self,
        limit: i64,
    ) -> Result<Vec<LiveTranscodingSession>, WebPlaybackSessionError> {
        let rows = self
            .database
            .active_server_transcoding_sessions(limit)
            .await?;
        let now = unix_timestamp();
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let live = row.expires_at > now;
            let (progress, latest_segment_bitrate_kbps, directory_bytes) = if live {
                let progress = self.hls.progress(&row.session_id).await;
                let (directory_bytes, latest_segment_bitrate_kbps) = match self
                    .hls
                    .session_directory_stats_cached(&row.session_id)
                    .await
                {
                    Some((bytes, bitrate)) => (Some(bytes), bitrate),
                    None => (None, None),
                };
                (progress, latest_segment_bitrate_kbps, directory_bytes)
            } else {
                (None, None, None)
            };
            sessions.push(LiveTranscodingSession {
                row,
                live,
                progress,
                latest_segment_bitrate_kbps,
                directory_bytes,
            });
        }
        Ok(sessions)
    }

    pub(crate) async fn heartbeat(
        &self,
        session_id: &str,
        user_id: &str,
    ) -> Result<i64, WebPlaybackSessionError> {
        let now = unix_timestamp();
        let expires_at = now.saturating_add(WEB_PLAYBACK_SESSION_TTL_SECONDS);
        let Some(play_session_id) = self
            .database
            .touch_web_playback_session_with_play_session_id(session_id, user_id, expires_at, now)
            .await?
        else {
            return Err(WebPlaybackSessionError::NotFound);
        };
        let _ = self
            .database
            .renew_existing_playback_admission(user_id, &play_session_id, now)
            .await?;
        Ok(expires_at)
    }

    pub(crate) async fn stop_server_hls_sessions(&self, session_ids: &[String]) {
        for session_id in session_ids {
            if let Err(error) = self.hls.stop(session_id).await {
                tracing::warn!(
                    session_id = %session_id,
                    %error,
                    "failed to stop server HLS session after user access was revoked"
                );
            }
        }
    }

    pub(crate) async fn stop(
        &self,
        session_id: &str,
        user_id: &str,
    ) -> Result<(), WebPlaybackSessionError> {
        self.stop_with_outcome(session_id, user_id, TranscodingOutcome::Completed, None)
            .await
    }

    /// Stops an Emby-initiated transcoding session by id on behalf of either its owner or a
    /// server manager (used by `DELETE /Videos/ActiveEncodings`). Missing or already-stopped
    /// sessions are treated as an idempotent no-op.
    pub(crate) async fn stop_emby_active_encoding(
        &self,
        session_id: &str,
        caller_user_id: Option<&str>,
        can_manage_server: bool,
    ) -> Result<(), WebPlaybackSessionError> {
        let Some(session) = self.database.find_web_playback_session(session_id).await? else {
            return Ok(());
        };
        if !can_manage_server && caller_user_id != Some(session.user_id.as_str()) {
            return Ok(());
        }
        self.stop(&session.id, &session.user_id).await
    }

    /// Stops a session that failed to play, recording the reason for the admin history.
    pub(crate) async fn fail(
        &self,
        session_id: &str,
        user_id: &str,
        reason: &str,
    ) -> Result<(), WebPlaybackSessionError> {
        self.stop_with_outcome(
            session_id,
            user_id,
            TranscodingOutcome::Failed,
            Some(reason),
        )
        .await
    }

    async fn stop_with_outcome(
        &self,
        session_id: &str,
        user_id: &str,
        outcome: TranscodingOutcome,
        failure_reason: Option<&str>,
    ) -> Result<(), WebPlaybackSessionError> {
        self.caches.resource_contexts.remove(session_id.as_bytes());
        let session = self.database.find_web_playback_session(session_id).await?;
        // Stopping also removes the HLS working directory, so the session identifier must be
        // resolved to a stored session owned by the caller before it is used.
        let Some(session) = session else {
            return Ok(());
        };
        if session.user_id != user_id {
            return Err(WebPlaybackSessionError::NotFound);
        }
        // Capture the live snapshot before the process (and its progress) disappears.
        record_transcoding_snapshot(&self.database, &self.hls, &session, outcome, failure_reason)
            .await;
        let _ = self.hls.stop(session_id).await;
        let now = unix_timestamp();
        self.database
            .stop_web_playback_session(session_id, user_id, "STOPPED", now)
            .await?;
        if let Some(playback) = self
            .database
            .find_playback_session(user_id, &session.play_session_id)
            .await?
        {
            self.database
                .stop_playback_session(&playback.id, now)
                .await?;
        }
        self.database
            .release_playback_admission(user_id, &session.play_session_id, now)
            .await?;
        // The playback-only Emby token and its direct stream ticket exist solely to carry this
        // session's media URLs, so neither may outlive it, even if the caller forgets to drop the
        // URL.
        self.database
            .revoke_playback_access_tokens(session_id)
            .await?;
        self.database
            .revoke_emby_direct_playback_ticket(user_id, &session.play_session_id, now)
            .await?;
        Ok(())
    }

    pub(crate) async fn claim_event(
        &self,
        event: WebPlaybackEvent<'_>,
    ) -> Result<(WebPlaybackEventClaim, Option<StoredWebPlaybackSession>), WebPlaybackSessionError>
    {
        if event.event_id.is_empty()
            || event.sequence < 0
            || event.position_ticks < 0
            || event.duration_ticks.is_some_and(|value| value < 0)
        {
            return Err(WebPlaybackSessionError::Invalid(
                "invalid web playback event".to_owned(),
            ));
        }
        if !matches!(event.state, "PLAYING" | "PAUSED" | "STOPPED") {
            return Err(WebPlaybackSessionError::Invalid(
                "invalid web playback state".to_owned(),
            ));
        }
        let claim = self
            .database
            .accept_web_playback_event(NewWebPlaybackEvent {
                session_id: event.session_id,
                user_id: event.user_id,
                event_id: event.event_id,
                sequence: event.sequence,
                state: event.state,
                position_ticks: event.position_ticks,
                duration_ticks: event.duration_ticks,
                now: unix_timestamp(),
            })
            .await?;
        let session = if event.state != "STOPPED"
            && let Some(entry) = self
                .caches
                .resource_contexts
                .lookup(event.session_id.as_bytes(), Instant::now())
            && self
                .database
                .auth_cache()
                .principal_is_current(entry.value().snapshot)
            && entry.value().session.user_id == event.user_id
        {
            Some(entry.value().session.clone())
        } else {
            self.database
                .find_web_playback_session(event.session_id)
                .await?
        };
        if matches!(
            claim,
            WebPlaybackEventClaim::Accepted | WebPlaybackEventClaim::Duplicate
        ) && event.state == "STOPPED"
        {
            self.caches
                .resource_contexts
                .remove(event.session_id.as_bytes());
            if let Err(error) = self.hls.stop(event.session_id).await {
                tracing::warn!(
                    session_id = %event.session_id,
                    %error,
                    "failed to release stopped Web HLS session"
                );
            }
        }
        Ok((claim, session))
    }

    async fn stop_failed_hls_session(&self, session_id: &str) {
        self.caches.resource_contexts.remove(session_id.as_bytes());
        if let Ok(Some(session)) = self.database.find_web_playback_session(session_id).await {
            record_transcoding_snapshot(
                &self.database,
                &self.hls,
                &session,
                TranscodingOutcome::Failed,
                Some("HLS_PROCESS_FAILED"),
            )
            .await;
        }
        if let Err(error) = self.hls.stop(session_id).await {
            tracing::warn!(
                event = "web_hls_failed_session_cleanup",
                session_id = %session_id,
                %error,
                "failed to stop failed HLS process"
            );
        }
        let session = match self.database.find_web_playback_session(session_id).await {
            Ok(session) => session,
            Err(error) => {
                tracing::warn!(
                    event = "web_hls_failed_session_cleanup",
                    session_id = %session_id,
                    %error,
                    "failed to load failed HLS session"
                );
                return;
            }
        };
        let Some(session) = session else {
            return;
        };
        let now = unix_timestamp();
        if let Err(error) = self
            .database
            .stop_web_playback_session(session_id, &session.user_id, "FAILED", now)
            .await
        {
            tracing::warn!(
                event = "web_hls_failed_session_cleanup",
                session_id = %session_id,
                %error,
                "failed to mark HLS session"
            );
            return;
        }
        if let Some(playback) = match self
            .database
            .find_playback_session(&session.user_id, &session.play_session_id)
            .await
        {
            Ok(playback) => playback,
            Err(error) => {
                tracing::warn!(
                    event = "web_hls_failed_session_cleanup",
                    session_id = %session_id,
                    %error,
                    "failed to load failed HLS playback record"
                );
                return;
            }
        } {
            if let Err(error) = self.database.stop_playback_session(&playback.id, now).await {
                tracing::warn!(
                    event = "web_hls_failed_session_cleanup",
                    session_id = %session_id,
                    %error,
                    "failed to stop failed HLS playback record"
                );
                return;
            }
        }
        if let Err(error) = self
            .database
            .release_playback_admission(&session.user_id, &session.play_session_id, now)
            .await
        {
            tracing::warn!(
                event = "web_hls_failed_session_cleanup",
                session_id = %session_id,
                %error,
                "failed to release failed HLS playback admission"
            );
        }
    }
}
