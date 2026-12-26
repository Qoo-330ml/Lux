use super::*;

impl WebPlaybackSessionService {
    #[cfg(test)]
    pub(crate) fn sign_emby_direct_stream_legacy(
        &self,
        user_id: &str,
        is_admin: bool,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        expires_at: i64,
    ) -> Option<String> {
        self.signer.sign(
            EMBY_DIRECT_STREAM_SESSION_ID,
            &emby_direct_stream_resource(
                user_id,
                is_admin,
                item_id,
                media_source_id,
                play_session_id,
            ),
            expires_at,
        )
    }

    pub(crate) fn sign_resource(
        &self,
        session_id: &str,
        resource: &str,
        expires_at: i64,
    ) -> Option<SignedResource> {
        Some(SignedResource {
            expires_at,
            signature: self.signer.sign(session_id, resource, expires_at)?,
        })
    }

    pub(crate) fn verify_resource_signature<'a>(
        &self,
        session_id: &'a str,
        resource: &str,
        expires_at: i64,
        signature: &str,
    ) -> Result<VerifiedPlaybackResource<'a>, WebPlaybackSessionError> {
        if self.signer.verify(
            session_id,
            resource,
            expires_at,
            signature,
            unix_timestamp(),
        ) {
            Ok(VerifiedPlaybackResource { session_id })
        } else {
            Err(WebPlaybackSessionError::NotFound)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_emby_direct_stream(
        &self,
        user_id: &str,
        is_admin: bool,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        expires_at: i64,
        signature: &str,
    ) -> bool {
        self.signer.verify(
            EMBY_DIRECT_STREAM_SESSION_ID,
            &emby_direct_stream_resource(
                user_id,
                is_admin,
                item_id,
                media_source_id,
                play_session_id,
            ),
            expires_at,
            signature,
            unix_timestamp(),
        )
    }

    pub(crate) fn sign_emby_direct_stream_v2(
        &self,
        user_id: &str,
        is_admin: bool,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        expires_at: i64,
    ) -> Option<String> {
        self.signer.sign(
            EMBY_DIRECT_STREAM_SESSION_ID,
            &emby_direct_stream_resource_v2(
                user_id,
                is_admin,
                item_id,
                media_source_id,
                play_session_id,
            ),
            expires_at,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_emby_direct_stream_v2(
        &self,
        user_id: &str,
        is_admin: bool,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        expires_at: i64,
        signature: &str,
    ) -> bool {
        self.signer.verify(
            EMBY_DIRECT_STREAM_SESSION_ID,
            &emby_direct_stream_resource_v2(
                user_id,
                is_admin,
                item_id,
                media_source_id,
                play_session_id,
            ),
            expires_at,
            signature,
            unix_timestamp(),
        )
    }
}

#[derive(Clone)]
pub struct ResourceSigner {
    key: [u8; 32],
}

impl ResourceSigner {
    pub fn random() -> Self {
        let mut key = [0_u8; 32];
        OsRng.fill_bytes(&mut key);
        Self { key }
    }

    pub fn sign(&self, session_id: &str, resource: &str, expires_at: i64) -> Option<String> {
        let mut mac = HmacSha256::new_from_slice(&self.key).ok()?;
        mac.update(signed_message(session_id, resource, expires_at).as_bytes());
        Some(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
    }

    pub fn verify(
        &self,
        session_id: &str,
        resource: &str,
        expires_at: i64,
        signature: &str,
        now: i64,
    ) -> bool {
        if expires_at < now {
            return false;
        }
        let Some(expected) = self.sign(session_id, resource, expires_at) else {
            return false;
        };
        if bool::from(expected.as_bytes().ct_eq(signature.as_bytes())) {
            return true;
        }
        // URLs signed before the length-prefixed format still work until they expire.
        let Some(legacy) = self.sign_legacy(session_id, resource, expires_at) else {
            return false;
        };
        legacy.as_bytes().ct_eq(signature.as_bytes()).into()
    }

    /// Legacy (unprefixed) format, kept only to let in-flight URLs finish.
    pub(super) fn sign_legacy(
        &self,
        session_id: &str,
        resource: &str,
        expires_at: i64,
    ) -> Option<String> {
        let mut mac = HmacSha256::new_from_slice(&self.key).ok()?;
        mac.update(format!("lux-web-playback\n{session_id}\n{resource}\n{expires_at}").as_bytes());
        Some(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
    }
}

pub fn unix_timestamp() -> i64 {
    crate::clock::unix_timestamp()
}

/// Length-prefixes every field so a resource name containing a newline cannot shift the
/// boundaries between the signed components.
pub(super) fn signed_message(session_id: &str, resource: &str, expires_at: i64) -> String {
    let mut message = String::with_capacity(session_id.len() + resource.len() + 64);
    message.push_str("lux-web-playback\n");
    for field in [session_id, resource] {
        message.push_str(&field.len().to_string());
        message.push(':');
        message.push_str(field);
        message.push('\n');
    }
    message.push_str(&expires_at.to_string());
    message
}

pub(super) fn emby_direct_stream_resource(
    user_id: &str,
    is_admin: bool,
    item_id: &str,
    media_source_id: &str,
    play_session_id: &str,
) -> String {
    format!(
        "emby-direct-stream\n{user_id}\n{is_admin}\n{item_id}\n{media_source_id}\n{play_session_id}"
    )
}

pub(super) fn emby_direct_stream_resource_v2(
    user_id: &str,
    is_admin: bool,
    item_id: &str,
    media_source_id: &str,
    play_session_id: &str,
) -> String {
    format!(
        "emby-direct-stream-v2\n{}\n{user_id}\n{is_admin}\n{item_id}\n{media_source_id}\n{play_session_id}",
        EMBY_DIRECT_STREAM_TICKET_VERSION
    )
}
