use super::*;

#[cfg(test)]
mod setup_peer_tests {
    use super::setup_endpoint_allows_peer;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn setup_endpoints_only_accept_loopback_or_private_peers() {
        let mut headers = HeaderMap::new();
        assert!(
            !setup_endpoint_allows_peer(&headers),
            "a missing peer must fail closed"
        );
        for peer in ["127.0.0.1", "10.1.2.3", "192.168.1.20", "::1", "fd00::1"] {
            headers.insert("x-lux-peer-ip", HeaderValue::from_str(peer).unwrap());
            assert!(setup_endpoint_allows_peer(&headers), "{peer}");
        }
        for peer in ["203.0.113.5", "2001:db8::1"] {
            headers.insert("x-lux-peer-ip", HeaderValue::from_str(peer).unwrap());
            assert!(!setup_endpoint_allows_peer(&headers), "{peer}");
        }
    }
}
