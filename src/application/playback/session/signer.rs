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

    pub(crate) fn prepare_resource_signer(
        &self,
        session_id: &str,
        expires_at: i64,
    ) -> Option<PreparedSessionSigner> {
        self.signer.prepare_session(session_id, expires_at)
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

#[derive(Clone)]
pub(crate) struct PreparedSessionSigner {
    base_mac: HmacSha256,
    expires_str: String,
}

impl PreparedSessionSigner {
    fn new(key: &[u8; 32], session_id: &str, expires_at: i64) -> Option<Self> {
        let mut base_mac = HmacSha256::new_from_slice(key).ok()?;
        let mut session_len_buf = [0_u8; 20];
        let session_len = format_usize_ascii(session_id.len(), &mut session_len_buf);
        base_mac.update(b"lux-web-playback\n");
        base_mac.update(session_len);
        base_mac.update(b":");
        base_mac.update(session_id.as_bytes());
        base_mac.update(b"\n");
        Some(Self {
            base_mac,
            expires_str: expires_at.to_string(),
        })
    }

    pub(crate) fn sign_into(&self, resource: &str, out: &mut String) {
        let mut mac = self.base_mac.clone();
        let mut resource_len_buf = [0_u8; 20];
        let resource_len = format_usize_ascii(resource.len(), &mut resource_len_buf);
        mac.update(resource_len);
        mac.update(b":");
        mac.update(resource.as_bytes());
        mac.update(b"\n");
        mac.update(self.expires_str.as_bytes());
        URL_SAFE_NO_PAD.encode_string(mac.finalize().into_bytes(), out);
    }
}

impl ResourceSigner {
    pub fn random() -> Self {
        let mut key = [0_u8; 32];
        OsRng.fill_bytes(&mut key);
        Self { key }
    }

    pub(crate) fn prepare_session(
        &self,
        session_id: &str,
        expires_at: i64,
    ) -> Option<PreparedSessionSigner> {
        PreparedSessionSigner::new(&self.key, session_id, expires_at)
    }

    pub fn sign(&self, session_id: &str, resource: &str, expires_at: i64) -> Option<String> {
        let prepared = self.prepare_session(session_id, expires_at)?;
        let mut signature = String::with_capacity(43);
        prepared.sign_into(resource, &mut signature);
        Some(signature)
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

/// Formats a `usize` in decimal ASCII directly into a fixed 20-byte stack buffer.
fn format_usize_ascii(mut value: usize, buf: &mut [u8; 20]) -> &[u8] {
    let mut index = buf.len();
    loop {
        index = index.saturating_sub(1);
        buf[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    &buf[index..]
}

/// Length-prefixes every field so a resource name containing a newline cannot shift the
/// boundaries between the signed components.
#[cfg(test)]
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

#[cfg(test)]
mod prepared_signer_tests {
    use super::*;

    #[test]
    fn prepared_session_signer_matches_signed_message_hmac_and_verifies() {
        let signer = ResourceSigner::random();
        let session_id = "sess-42-hls";
        let expires_at = 1_900_000_000;
        let prepared = signer
            .prepare_session(session_id, expires_at)
            .expect("prepare session signer");

        for resource in [
            "hls:segment_000001.m4s",
            "hls:mp4:init_000000.mp4",
            "hls:line\nwith-newline.ts",
            "",
        ] {
            let mut expected_mac = HmacSha256::new_from_slice(&signer.key).expect("hmac key");
            expected_mac.update(signed_message(session_id, resource, expires_at).as_bytes());
            let expected = URL_SAFE_NO_PAD.encode(expected_mac.finalize().into_bytes());

            let mut actual = String::new();
            prepared.sign_into(resource, &mut actual);

            assert_eq!(actual, expected);
            assert_eq!(
                signer.sign(session_id, resource, expires_at),
                Some(expected)
            );
            assert!(signer.verify(session_id, resource, expires_at, &actual, expires_at - 10));
        }
    }
}
