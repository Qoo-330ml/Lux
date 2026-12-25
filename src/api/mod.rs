//! Shared HTTP layer state, handler helpers, and the router entry points.

/// Unwraps a feature-optional service from `ReadyAppState`, otherwise answers bare `503`.
///
/// Required services on `ReadyAppState` return `&Service` directly and do not use this macro;
/// only the feature-optional slots (`image_writes`, `downloads`, `strm_playback`, etc.) return
/// `Option<&Service>` so their degraded-capability `503` responses stay intact.
///
/// The expansion is an early-return `let`-`else`, keeping the original status code, empty body,
/// and control flow:
///
/// ```ignore
/// let Some(service) = state.downloads() else {
///     return StatusCode::SERVICE_UNAVAILABLE.into_response();
/// };
/// service
/// ```
///
/// This must be defined before the child module declarations below, because `macro_rules!`
/// macros are visible by textual scope only.
macro_rules! require_service {
    ($state:ident.$field:ident) => {{
        let Some(service) = $state.$field() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        service
    }};
}

pub mod lux;

mod legacy;
mod websocket;

/// The protocol-neutral resource limits of one realtime endpoint. Public so an endpoint (and its
/// tests) can inject its own values; the Emby endpoint also re-exports it as
/// `EmbyWebsocketLimits`.
pub use websocket::WebsocketLimits;

pub use legacy::{
    AppState, CoreState, EmbyWebsocketLimits, LuxWebsocketLimits, ReadyServices, app,
    app_with_state, setup_app_with_state,
};

/// Maximum per-chunk read buffer for direct media streams and HLS segments (256 KiB).
pub(crate) const MEDIA_STREAM_BUFFER_BYTES: usize = 256 * 1024;
/// Maximum per-chunk read buffer for images, covers, danmaku XML, and external subtitles (64 KiB).
pub(crate) const ASSET_STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Computes the `ReaderStream` chunk buffer size for a known response length.
///
/// Caps large transfers at `max_capacity` while sizing small payloads to `content_length + 1` so
/// the entire payload and the trailing EOF check fit without over-allocating or re-reserving.
pub(crate) fn stream_buffer_capacity(content_length: u64, max_capacity: usize) -> usize {
    let max_capacity = max_capacity.max(1);
    let desired = content_length.saturating_add(1);
    usize::try_from(desired)
        .map_or(max_capacity, |len| len.min(max_capacity))
        .max(1)
}

pub(crate) fn buffered_reader_body<R>(
    reader: R,
    content_length: u64,
    max_capacity: usize,
) -> axum::body::Body
where
    R: tokio::io::AsyncRead + Send + 'static,
{
    let capacity = stream_buffer_capacity(content_length, max_capacity);
    axum::body::Body::from_stream(tokio_util::io::ReaderStream::with_capacity(
        reader, capacity,
    ))
}

#[cfg(test)]
mod stream_buffer_tests {
    use super::{
        ASSET_STREAM_BUFFER_BYTES, MEDIA_STREAM_BUFFER_BYTES, buffered_reader_body,
        stream_buffer_capacity,
    };

    #[test]
    fn stream_buffer_capacity_clamps_small_empty_and_large_payloads() {
        assert_eq!(stream_buffer_capacity(0, ASSET_STREAM_BUFFER_BYTES), 1);
        assert_eq!(
            stream_buffer_capacity(12_345, ASSET_STREAM_BUFFER_BYTES),
            12_346
        );
        assert_eq!(
            stream_buffer_capacity(ASSET_STREAM_BUFFER_BYTES as u64, ASSET_STREAM_BUFFER_BYTES),
            ASSET_STREAM_BUFFER_BYTES
        );
        assert_eq!(
            stream_buffer_capacity(10 * 1024 * 1024, MEDIA_STREAM_BUFFER_BYTES),
            MEDIA_STREAM_BUFFER_BYTES
        );
        assert_eq!(
            stream_buffer_capacity(u64::MAX, MEDIA_STREAM_BUFFER_BYTES),
            MEDIA_STREAM_BUFFER_BYTES
        );
    }

    #[tokio::test]
    async fn buffered_reader_body_streams_empty_small_and_multi_chunk_payloads() {
        let empty = buffered_reader_body(std::io::Cursor::new(Vec::<u8>::new()), 0, 64);
        let empty_bytes = axum::body::to_bytes(empty, usize::MAX)
            .await
            .expect("collect empty body");
        assert!(empty_bytes.is_empty());

        let small_data = b"hello buffered stream".to_vec();
        let small = buffered_reader_body(
            std::io::Cursor::new(small_data.clone()),
            small_data.len() as u64,
            ASSET_STREAM_BUFFER_BYTES,
        );
        let collected_small = axum::body::to_bytes(small, usize::MAX)
            .await
            .expect("collect small body");
        assert_eq!(collected_small.as_ref(), small_data.as_slice());

        let multi_data = vec![0x5A_u8; 4096];
        let multi = buffered_reader_body(
            std::io::Cursor::new(multi_data.clone()),
            multi_data.len() as u64,
            512,
        );
        let collected_multi = axum::body::to_bytes(multi, usize::MAX)
            .await
            .expect("collect multi body");
        assert_eq!(collected_multi.as_ref(), multi_data.as_slice());
    }
}
