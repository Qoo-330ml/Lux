use super::*;

impl WebPlaybackSessionService {
    pub(crate) async fn check_playback_admission(
        &self,
        user_id: &str,
    ) -> Result<Option<PlaybackAdmissionResult>, WebPlaybackSessionError> {
        Ok(self
            .database
            .check_playback_admission(user_id, unix_timestamp())
            .await?)
    }

    /// Reserves one admission slot for the request that is about to read a playback resource.
    ///
    /// `known_policy` is the policy an earlier step of the same request already read; passing it
    /// keeps the admission from reading the same `users` row twice (see
    /// [`Database::reserve_playback_admission`]).
    #[cfg(test)]
    pub(crate) async fn admit_playback_session(
        &self,
        user_id: &str,
        play_session_id: &str,
        known_policy: Option<&UserPlaybackPolicy>,
    ) -> Result<Option<PlaybackAdmissionResult>, WebPlaybackSessionError> {
        Ok(self
            .database
            .reserve_playback_admission(user_id, play_session_id, unix_timestamp(), known_policy)
            .await?)
    }

    pub(crate) async fn renew_playback_session_admission(
        &self,
        user_id: &str,
        play_session_id: &str,
    ) -> Result<bool, WebPlaybackSessionError> {
        Ok(self
            .database
            .renew_existing_playback_admission(user_id, play_session_id, unix_timestamp())
            .await?)
    }

    /// Admits one HLS segment or manifest request by checking the slot the stream already holds.
    ///
    /// A stream requests an asset every few seconds. Re-running the full admission (stale reclaim,
    /// active count, upsert inside a write transaction) for each of them is what this path avoids,
    /// but skipping it *entirely* would freeze the concurrent limit and `can_play` for the whole
    /// playback: nothing else would ever re-evaluate them. So the request only verifies — with one
    /// read and no write — that the slot is active and was admitted less than
    /// [`Database::PLAYBACK_ADMISSION_RECHECK_INTERVAL_SECONDS`] ago; the first request after that
    /// interval runs the full admission, which re-opens the interval. See
    /// [`Database::has_fresh_playback_admission`].
    ///
    /// `known_policy` is the policy the same request already read. A revoked `can_play` skips the
    /// cheap path immediately instead of waiting for the interval to expire, so the denial comes
    /// from the same full admission as before.
    pub(crate) async fn admit_playback_asset_request(
        &self,
        user_id: &str,
        play_session_id: &str,
        known_policy: Option<&UserPlaybackPolicy>,
    ) -> Result<PlaybackAssetAdmission, WebPlaybackSessionError> {
        self.admit_playback_asset_request_at(
            user_id,
            play_session_id,
            unix_timestamp(),
            known_policy,
        )
        .await
    }

    /// [`Self::admit_playback_asset_request`] with an explicit clock.
    ///
    /// The storage functions already take the timestamp, so passing it here keeps a streaming
    /// session's periodic full admission deterministic in tests instead of tying it to wall time.
    pub(crate) async fn admit_playback_asset_request_at(
        &self,
        user_id: &str,
        play_session_id: &str,
        now: i64,
        known_policy: Option<&UserPlaybackPolicy>,
    ) -> Result<PlaybackAssetAdmission, WebPlaybackSessionError> {
        let play_allowed = known_policy.is_none_or(|policy| policy.can_play);
        if play_allowed
            && self
                .database
                .has_fresh_playback_admission(user_id, play_session_id, now)
                .await?
        {
            return Ok(PlaybackAssetAdmission::Fresh);
        }
        Ok(
            match self
                .database
                .reserve_playback_admission(user_id, play_session_id, now, known_policy)
                .await?
            {
                Some(result) => PlaybackAssetAdmission::Evaluated(result),
                None => PlaybackAssetAdmission::NotFound,
            },
        )
    }

    pub(crate) async fn release_playback_session_admission(
        &self,
        user_id: &str,
        play_session_id: &str,
    ) -> Result<bool, WebPlaybackSessionError> {
        Ok(self
            .database
            .release_playback_admission(user_id, play_session_id, unix_timestamp())
            .await?)
    }

    pub(crate) async fn direct_ticket_missing_context_blocked(
        &self,
        user_id: &str,
        authorization_device_id: Option<&str>,
        authorization_client_name: Option<&str>,
    ) -> Result<bool, StorageError> {
        if authorization_device_id.is_some() && authorization_client_name.is_some() {
            return Ok(false);
        }
        let (device_rules_active, client_rules_active) = self
            .database
            .active_user_access_device_client_blacklist_rules(user_id)
            .await?;
        Ok((authorization_device_id.is_none() && device_rules_active)
            || (authorization_client_name.is_none() && client_rules_active))
    }

    pub(crate) async fn register_emby_direct_playback_ticket(
        &self,
        user_id: &str,
        play_session_id: &str,
        authorization_device_id: Option<&str>,
        authorization_client_name: Option<&str>,
        expires_at: i64,
        created_at: i64,
    ) -> Result<(), StorageError> {
        self.database
            .insert_emby_direct_playback_ticket(NewEmbyDirectPlaybackTicket {
                user_id,
                play_session_id,
                authorization_device_id,
                authorization_client_name,
                expires_at,
                created_at,
            })
            .await
    }

    pub(crate) async fn authorize_emby_direct_playback_ticket_with_ip(
        &self,
        user_id: &str,
        play_session_id: &str,
        expires_at: i64,
        legacy_ticket: bool,
        client_ip: Option<IpAddr>,
    ) -> Result<PlaybackResourceUserState, WebPlaybackSessionError> {
        let now = unix_timestamp();
        let epochs = self.database.auth_cache();
        let cache_key = direct_ticket_cache_key(user_id, play_session_id);
        if let Some(entry) = self
            .caches
            .direct_tickets
            .lookup(&cache_key, Instant::now())
        {
            let cached = entry.value();
            if epochs.principal_is_current(cached.snapshot) {
                if cached.ticket.user_id != user_id || cached.ticket.expires_at != expires_at {
                    return Err(WebPlaybackSessionError::NotFound);
                }
                if cached.ticket.revoked_at.is_some() {
                    return Err(WebPlaybackSessionError::NotActive);
                }
                if cached.ticket.expires_at < now {
                    self.caches.direct_tickets.remove(&cache_key);
                    return Err(WebPlaybackSessionError::Expired);
                }
                if cached.ticket.created_at > now {
                    return Err(WebPlaybackSessionError::NotFound);
                }
                if cached.user.is_disabled || cached.user.deleted_at.is_some() {
                    return Err(WebPlaybackSessionError::NotFound);
                }
                // Always evaluate live `client_ip` against cached parsed CIDRs and remote policy.
                if !cached.ip_rules.is_empty() {
                    let Some(client_ip) = client_ip else {
                        self.revoke_emby_direct_ticket_after_rule_hit(
                            &cached.ticket,
                            "IP_CONTEXT_MISSING",
                        )
                        .await?;
                        return Err(WebPlaybackSessionError::AccessRulesUnavailable);
                    };
                    if ip_cidrs_match_address(&cached.ip_rules, client_ip) {
                        self.revoke_emby_direct_ticket_after_rule_hit(&cached.ticket, "IP")
                            .await?;
                        return Err(WebPlaybackSessionError::NotActive);
                    }
                }
                let is_remote = crate::network::RemoteAccessPolicy.is_remote_address(client_ip);
                if is_remote && !cached.user.can_remote_access {
                    return Err(WebPlaybackSessionError::PlaybackPolicyDenied);
                }
                return Ok(PlaybackResourceUserState {
                    is_disabled: cached.user.is_disabled,
                    is_admin: cached.user.is_admin,
                    can_remote_access: cached.user.can_remote_access,
                });
            }
        }

        // Capture epoch snapshot before reading DB so concurrent revocations/rule updates cannot
        // be overwritten by a stale cache fill.
        let snapshot = epochs.principal_snapshot();
        if legacy_ticket {
            self.database
                .ensure_legacy_emby_direct_playback_ticket(
                    user_id,
                    play_session_id,
                    expires_at,
                    now,
                )
                .await?;
        }
        let Some(StoredEmbyDirectPlaybackTicketWithUser { ticket, user }) = self
            .database
            .find_emby_direct_playback_ticket_with_user(user_id, play_session_id)
            .await?
        else {
            return Err(WebPlaybackSessionError::NotFound);
        };
        if ticket.user_id != user_id || ticket.expires_at != expires_at {
            return Err(WebPlaybackSessionError::NotFound);
        }
        if ticket.revoked_at.is_some() {
            return Err(WebPlaybackSessionError::NotActive);
        }
        if ticket.expires_at < now {
            return Err(WebPlaybackSessionError::Expired);
        }
        if ticket.created_at > now {
            return Err(WebPlaybackSessionError::NotFound);
        }
        let Some(user) = user else {
            return Err(WebPlaybackSessionError::NotFound);
        };
        if user.is_disabled || user.deleted_at.is_some() {
            return Err(WebPlaybackSessionError::NotFound);
        }
        let user_state = PlaybackResourceUserState {
            is_disabled: user.is_disabled,
            is_admin: user.is_admin,
            can_remote_access: user.can_remote_access,
        };
        let ip_rules = self
            .enforce_emby_direct_ticket_access_rules(&ticket, client_ip)
            .await?;
        if epochs.principal_is_current(snapshot) {
            self.caches.direct_tickets.store(
                cache_key,
                CachedDirectPlaybackTicketContext {
                    snapshot,
                    ticket,
                    user,
                    ip_rules,
                },
                Instant::now(),
            );
        }
        let is_remote = crate::network::RemoteAccessPolicy.is_remote_address(client_ip);
        if is_remote && !user_state.can_remote_access {
            return Err(WebPlaybackSessionError::PlaybackPolicyDenied);
        }
        Ok(user_state)
    }

    async fn enforce_emby_direct_ticket_access_rules(
        &self,
        ticket: &StoredEmbyDirectPlaybackTicket,
        client_ip: Option<IpAddr>,
    ) -> Result<Arc<[IpCidr]>, WebPlaybackSessionError> {
        let device_id = ticket
            .authorization_device_id
            .as_deref()
            .map(|value| {
                normalize_user_access_blacklist_value(UserAccessBlacklistRuleType::Device, value)
                    .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)
            })
            .transpose()?;
        let client_name = ticket
            .authorization_client_name
            .as_deref()
            .map(|value| {
                normalize_user_access_blacklist_value(UserAccessBlacklistRuleType::Client, value)
                    .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)
            })
            .transpose()?;

        if device_id.is_none() || client_name.is_none() {
            let (device_rules_active, client_rules_active) = self
                .database
                .active_user_access_device_client_blacklist_rules(&ticket.user_id)
                .await?;
            if device_id.is_none() && device_rules_active {
                self.revoke_emby_direct_ticket_after_rule_hit(ticket, "DEVICE_CONTEXT_MISSING")
                    .await?;
                return Err(WebPlaybackSessionError::NotActive);
            }
            if client_name.is_none() && client_rules_active {
                self.revoke_emby_direct_ticket_after_rule_hit(ticket, "CLIENT_CONTEXT_MISSING")
                    .await?;
                return Err(WebPlaybackSessionError::NotActive);
            }
        }

        let epochs = self.database.auth_cache();
        let rules_epoch = epochs.principal_snapshot().rules;
        let rule_snapshot = if let Some(cached) = self.caches.rule_snapshots.lookup(
            &ticket.user_id,
            device_id.as_deref(),
            client_name.as_deref(),
            rules_epoch,
        ) {
            cached
        } else {
            let (ip_rules, device_or_client_matched) = self
                .database
                .evaluate_user_access_blacklist_snapshot(
                    &ticket.user_id,
                    device_id.as_deref(),
                    client_name.as_deref(),
                    MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST as i64 + 1,
                )
                .await?;
            self.caches.rule_snapshots.store_raw(
                &ticket.user_id,
                device_id.as_deref(),
                client_name.as_deref(),
                rules_epoch,
                epochs.principal_snapshot().rules,
                &ip_rules,
                device_or_client_matched,
            )
        };
        if rule_snapshot.device_or_client_matched {
            let reason = match (device_id.as_deref(), client_name.as_deref()) {
                (Some(_), None) => "DEVICE",
                (None, Some(_)) => "CLIENT",
                (Some(device_id), Some(_)) => {
                    if self
                        .database
                        .user_access_blacklist_matches(UserAccessBlacklistRuleMatchQuery {
                            user_id: &ticket.user_id,
                            device_id: Some(device_id),
                            client_name: None,
                        })
                        .await?
                    {
                        "DEVICE"
                    } else {
                        "CLIENT"
                    }
                }
                (None, None) => "DEVICE",
            };
            self.revoke_emby_direct_ticket_after_rule_hit(ticket, reason)
                .await?;
            return Err(WebPlaybackSessionError::NotActive);
        }

        let cidrs = match rule_snapshot.ip_rules() {
            Ok(cidrs) => Arc::clone(cidrs),
            Err(IpBlacklistEvaluationError::InvalidStoredRule) => {
                self.revoke_emby_direct_ticket_after_rule_hit(ticket, "IP_RULE_INVALID")
                    .await?;
                return Err(WebPlaybackSessionError::AccessRulesUnavailable);
            }
            Err(IpBlacklistEvaluationError::TooManyRules) => {
                self.revoke_emby_direct_ticket_after_rule_hit(ticket, "IP_RULE_LIMIT")
                    .await?;
                return Err(WebPlaybackSessionError::AccessRulesUnavailable);
            }
        };
        if cidrs.is_empty() {
            return Ok(cidrs);
        }
        let Some(client_ip) = client_ip else {
            self.revoke_emby_direct_ticket_after_rule_hit(ticket, "IP_CONTEXT_MISSING")
                .await?;
            return Err(WebPlaybackSessionError::AccessRulesUnavailable);
        };
        if ip_cidrs_match_address(&cidrs, client_ip) {
            self.revoke_emby_direct_ticket_after_rule_hit(ticket, "IP")
                .await?;
            return Err(WebPlaybackSessionError::NotActive);
        }
        Ok(cidrs)
    }

    async fn revoke_emby_direct_ticket_after_rule_hit(
        &self,
        ticket: &StoredEmbyDirectPlaybackTicket,
        reason: &str,
    ) -> Result<(), WebPlaybackSessionError> {
        self.caches.direct_tickets.remove(&direct_ticket_cache_key(
            &ticket.user_id,
            &ticket.play_session_id,
        ));
        let now = unix_timestamp();
        let revoked = self
            .database
            .revoke_emby_direct_playback_ticket(&ticket.user_id, &ticket.play_session_id, now)
            .await?;
        self.stop_emby_playback_session(&ticket.user_id, &ticket.play_session_id, now)
            .await;
        if revoked {
            self.record_emby_direct_ticket_rule_hit(ticket, reason, now)
                .await;
        }
        if let Some(web_session_id) = ticket.play_session_id.strip_prefix("lux-web:")
            && let Err(error) = self.stop(web_session_id, &ticket.user_id).await
        {
            tracing::warn!(
                session_id = %web_session_id,
                %error,
                "failed to stop web playback session after direct ticket rule hit"
            );
        }
        Ok(())
    }

    async fn stop_emby_playback_session(&self, user_id: &str, play_session_id: &str, now: i64) {
        match self
            .database
            .find_playback_session(user_id, play_session_id)
            .await
        {
            Ok(Some(session)) if session.state != "STOPPED" => {
                if let Err(error) = self.database.stop_playback_session(&session.id, now).await {
                    tracing::warn!(%error, "failed to stop playback after direct ticket rejection");
                }
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "failed to find playback after direct ticket rejection");
            }
        }
        if let Err(error) = self
            .database
            .release_playback_admission(user_id, play_session_id, now)
            .await
        {
            tracing::warn!(%error, "failed to release admission after direct ticket rejection");
        }
    }

    async fn record_emby_direct_ticket_rule_hit(
        &self,
        ticket: &StoredEmbyDirectPlaybackTicket,
        reason: &str,
        occurred_at: i64,
    ) {
        let event_type = if matches!(reason, "DEVICE" | "CLIENT" | "IP") {
            "USER_ACCESS_BLACKLIST_HIT"
        } else {
            "USER_ACCESS_RULES_DENIED"
        };
        let metadata_json = serde_json::json!({
            "reason": reason,
            "source": "EMBY_DIRECT_TICKET",
        })
        .to_string();
        if let Err(error) = self
            .database
            .insert_user_activity_event(NewUserActivityEvent {
                user_id: &ticket.user_id,
                actor_user_id: None,
                event_type,
                target_type: Some("playback_session"),
                target_id: Some(&ticket.play_session_id),
                metadata_json: &metadata_json,
            })
            .await
        {
            tracing::warn!(event_type, %error, "failed to record playback blacklist activity");
        }
        if let Err(error) = self
            .database
            .insert_audit_event(NewAuditEvent {
                actor_user_id: None,
                event_type,
                target_type: Some("playback_session"),
                target_id: Some(&ticket.play_session_id),
                metadata_json: &metadata_json,
            })
            .await
        {
            tracing::warn!(event_type, %error, "failed to record playback blacklist audit");
        }
        tracing::warn!(
            event = event_type,
            reason,
            occurred_at,
            "Emby direct playback ticket revoked by access blacklist"
        );
    }

    #[cfg(test)]
    pub(crate) async fn authorize_resource_with_ip(
        &self,
        session_id: &str,
        resource: &str,
        expires_at: i64,
        signature: &str,
        client_ip: Option<IpAddr>,
    ) -> Result<AuthorizedWebPlaybackResource, WebPlaybackSessionError> {
        let verified =
            self.verify_resource_signature(session_id, resource, expires_at, signature)?;
        self.authorize_verified_resource_with_ip(verified, client_ip)
            .await
    }

    pub(crate) async fn authorize_verified_resource_with_ip(
        &self,
        verified: VerifiedPlaybackResource<'_>,
        client_ip: Option<IpAddr>,
    ) -> Result<AuthorizedWebPlaybackResource, WebPlaybackSessionError> {
        let session_id = verified.session_id;
        let now = unix_timestamp();
        let epochs = self.database.auth_cache();
        if let Some(entry) = self
            .caches
            .resource_contexts
            .lookup(session_id.as_bytes(), Instant::now())
        {
            let cached = entry.value();
            if epochs.principal_is_current(cached.snapshot) {
                if cached.session.expires_at < now {
                    self.caches.resource_contexts.remove(session_id.as_bytes());
                    let _ = self.hls.stop(session_id).await;
                    return Err(WebPlaybackSessionError::Expired);
                }
                // Always evaluate live `client_ip` against cached parsed CIDRs per request.
                if !cached.ip_rules.is_empty() {
                    let Some(client_ip) = client_ip else {
                        self.stop_after_access_rule_rejection(&cached.session).await;
                        return Err(WebPlaybackSessionError::AccessRulesUnavailable);
                    };
                    if ip_cidrs_match_address(&cached.ip_rules, client_ip) {
                        self.stop_after_access_rule_rejection(&cached.session).await;
                        return Err(WebPlaybackSessionError::NotActive);
                    }
                }
                return Ok(AuthorizedWebPlaybackResource {
                    session: cached.session.clone(),
                    policy: cached.policy,
                    user: cached.user,
                });
            }
        }

        let snapshot = epochs.principal_snapshot();
        let Some((session, access, live_user)) = self
            .database
            .find_web_playback_session_with_access_context(session_id)
            .await?
        else {
            return Err(WebPlaybackSessionError::NotFound);
        };
        if session.state != "ACTIVE" {
            return Err(WebPlaybackSessionError::NotActive);
        }
        if session.expires_at < now {
            let _ = self.hls.stop(session_id).await;
            return Err(WebPlaybackSessionError::Expired);
        }
        let ip_rules: Arc<[IpCidr]> = if session.play_session_id.starts_with("lux-web:")
            || session.play_session_id.starts_with("lux-emby:")
        {
            self.enforce_playback_access_rules(&session, &access, client_ip)
                .await?
        } else {
            Arc::from([])
        };
        let (user, policy) = match live_user {
            Some((is_disabled, is_admin, can_remote_access, stored_policy)) => (
                Some(PlaybackResourceUserState {
                    is_disabled,
                    is_admin,
                    can_remote_access,
                }),
                Some(stored_policy),
            ),
            None => (None, None),
        };
        if session.plan == "SERVER_HLS" {
            let stored = policy.ok_or(WebPlaybackSessionError::NotFound)?;
            if !playback_policy_allows_hls_tier(stored, session.tier) {
                if let Err(error) = self.stop(session_id, &session.user_id).await {
                    tracing::warn!(
                        session_id = %session.id,
                        %error,
                        "failed to stop HLS session after playback policy was revoked"
                    );
                }
                return Err(WebPlaybackSessionError::PlaybackPolicyDenied);
            }
        }
        if user.is_none_or(|state| !state.is_disabled) && epochs.principal_is_current(snapshot) {
            self.caches.resource_contexts.store(
                session_id.as_bytes().to_vec(),
                CachedWebPlaybackResourceContext {
                    snapshot,
                    session: session.clone(),
                    policy,
                    user,
                    ip_rules,
                },
                Instant::now(),
            );
        }
        Ok(AuthorizedWebPlaybackResource {
            session,
            policy,
            user,
        })
    }

    async fn enforce_playback_access_rules(
        &self,
        session: &StoredWebPlaybackSession,
        access: &StoredWebPlaybackAccessContext,
        client_ip: Option<IpAddr>,
    ) -> Result<Arc<[IpCidr]>, WebPlaybackSessionError> {
        let device_id = access.device_id.as_deref().map(|value| {
            normalize_user_access_blacklist_value(UserAccessBlacklistRuleType::Device, value)
                .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)
        });
        let device_id = device_id.transpose()?;
        let client_name = access.client_name.as_deref().map(|value| {
            normalize_user_access_blacklist_value(UserAccessBlacklistRuleType::Client, value)
                .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)
        });
        let client_name = client_name.transpose()?;

        if device_id.is_none() || client_name.is_none() {
            let (device_rules_active, client_rules_active) = self
                .database
                .active_user_access_device_client_blacklist_rules(&session.user_id)
                .await?;
            if (device_id.is_none() && device_rules_active)
                || (client_name.is_none() && client_rules_active)
            {
                self.stop_after_access_rule_rejection(session).await;
                return Err(WebPlaybackSessionError::NotActive);
            }
        }

        let device_id = device_id.as_deref();
        let client_name = client_name.as_deref();
        let epochs = self.database.auth_cache();
        let rules_epoch = epochs.principal_snapshot().rules;
        let rule_snapshot = if let Some(cached) =
            self.caches
                .rule_snapshots
                .lookup(&session.user_id, device_id, client_name, rules_epoch)
        {
            cached
        } else {
            let (ip_rules, device_or_client_matched) = self
                .database
                .evaluate_user_access_blacklist_snapshot(
                    &session.user_id,
                    device_id,
                    client_name,
                    MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST as i64 + 1,
                )
                .await
                .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)?;
            self.caches.rule_snapshots.store_raw(
                &session.user_id,
                device_id,
                client_name,
                rules_epoch,
                epochs.principal_snapshot().rules,
                &ip_rules,
                device_or_client_matched,
            )
        };
        if rule_snapshot.device_or_client_matched {
            self.stop_after_access_rule_rejection(session).await;
            return Err(WebPlaybackSessionError::NotActive);
        }
        let cidrs = match rule_snapshot.ip_rules() {
            Ok(cidrs) => Arc::clone(cidrs),
            Err(
                IpBlacklistEvaluationError::InvalidStoredRule
                | IpBlacklistEvaluationError::TooManyRules,
            ) => {
                self.stop_after_access_rule_rejection(session).await;
                return Err(WebPlaybackSessionError::AccessRulesUnavailable);
            }
        };
        if cidrs.is_empty() {
            return Ok(cidrs);
        }
        let Some(client_ip) = client_ip else {
            self.stop_after_access_rule_rejection(session).await;
            return Err(WebPlaybackSessionError::AccessRulesUnavailable);
        };
        if ip_cidrs_match_address(&cidrs, client_ip) {
            self.stop_after_access_rule_rejection(session).await;
            return Err(WebPlaybackSessionError::NotActive);
        }
        Ok(cidrs)
    }

    async fn stop_after_access_rule_rejection(&self, session: &StoredWebPlaybackSession) {
        self.caches.resource_contexts.remove(session.id.as_bytes());
        if let Err(error) = self.stop(&session.id, &session.user_id).await {
            tracing::warn!(
                session_id = %session.id,
                %error,
                "failed to stop playback session after access rule rejection"
            );
        }
    }
}

fn direct_ticket_cache_key(user_id: &str, play_session_id: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(4 + user_id.len() + play_session_id.len());
    key.extend_from_slice(&(user_id.len() as u32).to_le_bytes());
    key.extend_from_slice(user_id.as_bytes());
    key.extend_from_slice(play_session_id.as_bytes());
    key
}
