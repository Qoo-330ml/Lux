use super::*;

#[cfg(test)]
mod tests {
    use super::{
        IMAGE_GLOBAL_CONCURRENCY, IMAGE_RESOLUTION_CACHE_CAPACITY, IMAGE_RETRY_BASE_DELAY,
        IMAGE_RETRY_MAX_DELAY, ImageDownloadConfig, ImageEnvironmentProxy, ImageError,
        ImageExplicitProxy, ImageFormat, ImageHttpClient, ImagePermitPool, ImageProxyDns,
        ImageProxyExclusions, ImageProxyRoute, ImageProxyRouting, ImageResolutionCache,
        ImageResolutionKey, ImageSchemeProxy, ImageService, ImageTargetRequest, ImageWriteError,
        ImageWriteService, PINNED_CLIENT_CACHE_LIMIT, PinnedClientCache, PinnedImageHost,
        background_image_content_tag_and_dimensions_from_bytes, canonical_image_stems,
        check_proxied_image_host, explicit_proxy_url, global_image_download_permits,
        global_image_write_permits, image_attempt_failure,
        image_content_tag_and_dimensions_from_bytes, image_download_retry_delay,
        image_language_matches, image_lookup_stems, image_row_write_error, image_target,
        is_allowed_scraper_image_url, pick_scraper_index, resolve_and_pin_image_host,
        retryable_image_status, should_suppress_internal_image_write, write_image_atomically,
    };
    use crate::application::remote_url_policy::{
        HostLookupFuture, HostResolver, SystemHostResolver,
    };
    use crate::{
        application::access::MediaAccessService,
        config::Config,
        storage::{Database, StoredItemImageCandidate},
    };
    use reqwest::Url;
    use std::path::PathBuf;

    #[test]
    fn image_retries_only_transient_upstream_statuses() {
        assert!(retryable_image_status(429));
        assert!(retryable_image_status(500));
        assert!(retryable_image_status(503));
        assert!(!retryable_image_status(200));
        assert!(!retryable_image_status(404));
    }

    #[test]
    fn image_retries_use_bounded_exponential_backoff() {
        assert_eq!(image_download_retry_delay(1), IMAGE_RETRY_BASE_DELAY);
        assert_eq!(image_download_retry_delay(2), IMAGE_RETRY_BASE_DELAY * 2);
        assert_eq!(image_download_retry_delay(99), IMAGE_RETRY_MAX_DELAY);
    }

    #[test]
    fn permanent_upstream_status_does_not_schedule_image_retry() {
        let (status, next_retry_at, error_code) =
            image_attempt_failure(&ImageWriteError::UpstreamStatus { status: 403 }, 100, 1);

        assert_eq!(status, "UNAVAILABLE");
        assert_eq!(next_retry_at, None);
        assert_eq!(error_code, "UPSTREAM_PERMANENT");
    }

    #[test]
    fn image_download_and_write_quotas_are_independent() {
        let first = global_image_download_permits();
        let second = global_image_download_permits();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(first.maximum, IMAGE_GLOBAL_CONCURRENCY);

        let write = global_image_write_permits();
        assert!(!std::sync::Arc::ptr_eq(&first, &write));
        assert_eq!(write.maximum, IMAGE_GLOBAL_CONCURRENCY);
    }

    #[test]
    fn image_permit_pool_obeys_a_lowered_limit_and_its_hard_cap() {
        let permits = ImagePermitPool::new(4);
        let first = permits.try_acquire(2).expect("first image permit");
        let second = permits.try_acquire(2).expect("second image permit");
        assert!(permits.try_acquire(2).is_none());
        assert!(permits.try_acquire(1).is_none());

        drop(second);
        assert!(permits.try_acquire(1).is_none());
        drop(first);
        let permit = permits
            .try_acquire(usize::MAX)
            .expect("permit within hard cap");
        let second = permits.try_acquire(4).expect("second permit");
        let third = permits.try_acquire(4).expect("third permit");
        let fourth = permits.try_acquire(4).expect("fourth permit");
        assert!(permits.try_acquire(4).is_none());
        drop(permit);
        drop(second);
        drop(third);
        drop(fourth);
    }

    #[tokio::test]
    async fn combined_local_image_metadata_reads_bytes_once() {
        let image = image::RgbImage::from_pixel(3, 2, image::Rgb([12, 34, 56]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("png encoding");
        let (content_tag, dimensions) = image_content_tag_and_dimensions_from_bytes(bytes)
            .await
            .expect("metadata worker");
        assert_eq!(content_tag.len(), 64);
        assert_eq!(dimensions, Some((3, 2)));
    }

    #[tokio::test]
    async fn background_image_metadata_matches_the_existing_cpu_path() {
        let image = image::RgbImage::from_pixel(3, 2, image::Rgb([12, 34, 56]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("png encoding");
        let expected = image_content_tag_and_dimensions_from_bytes(bytes.clone())
            .await
            .expect("existing metadata worker");
        let actual = background_image_content_tag_and_dimensions_from_bytes(bytes)
            .await
            .expect("budgeted metadata worker");
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn combined_local_image_metadata_reads_dimensions_from_header() {
        // The header describes a large image, while the deliberately invalid
        // IDAT payload prevents a full pixel decode. A metadata-only reader
        // can still read the dimensions without decoding.
        let bytes = vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x27, 0x10, 0x00, 0x00, 0x1f, 0x40, 0x08, 0x02, 0x00, 0x00,
            0x00, 0xa2, 0x2e, 0x16, 0xb2, 0x00, 0x00, 0x00, 0x03, 0x49, 0x44, 0x41, 0x54, 0x62,
            0x61, 0x64, 0x84, 0xa0, 0xae, 0x4b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
            0xae, 0x42, 0x60, 0x82,
        ];
        let (_, dimensions) = image_content_tag_and_dimensions_from_bytes(bytes)
            .await
            .expect("metadata worker");
        assert_eq!(dimensions, Some((10_000, 8_000)));
    }

    #[tokio::test]
    async fn internal_image_write_marker_is_invalidated_by_external_update() {
        let root = tempfile::tempdir().expect("temporary root");
        let target = root.path().join("poster.jpg");

        write_image_atomically(&target, b"internal image")
            .await
            .expect("internal image write");
        assert!(should_suppress_internal_image_write(&target).await);

        tokio::fs::write(&target, b"external image with a different size")
            .await
            .expect("external image update");
        assert!(!should_suppress_internal_image_write(&target).await);
    }

    #[test]
    fn scraper_image_urls_accept_any_safe_https_host() {
        assert!(is_allowed_scraper_image_url(
            "https://img.douban.example/poster.jpg",
            false
        ));
        assert!(!is_allowed_scraper_image_url(
            "http://img.douban.example/poster.jpg",
            false
        ));
        assert!(!is_allowed_scraper_image_url(
            "https://img.douban.example/poster.jpg?redirect=http://127.0.0.1",
            false
        ));
        assert!(!is_allowed_scraper_image_url(
            "https://user:pass@img.douban.example/poster.jpg",
            false
        ));
    }

    #[test]
    fn scraper_image_urls_reject_private_and_reserved_hosts() {
        for value in [
            "https://127.0.0.1/poster.jpg",
            "https://10.0.0.5/poster.jpg",
            "https://192.168.1.10/poster.jpg",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/poster.jpg",
            "https://[::ffff:127.0.0.1]/poster.jpg",
            "http://localhost/poster.jpg",
            "http://127.0.0.1:8099/poster.jpg",
        ] {
            assert!(
                !is_allowed_scraper_image_url(value, false),
                "{value} must be rejected"
            );
        }
    }

    /// A public documentation-range-free address that stands in for a scraped image CDN.
    fn public_image_address(port: u16) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([93, 184, 216, 34], port))
    }

    /// Answers the calls in order so a test can change the DNS answer between lookups.
    fn scripted_image_host_lookup(
        answers: Vec<Vec<std::net::SocketAddr>>,
    ) -> (
        std::sync::Arc<dyn HostResolver>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let answers = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            answers,
        )));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&calls);
        let lookup: std::sync::Arc<dyn HostResolver> =
            std::sync::Arc::new(move |_host: String, _port: u16| {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let addresses = answers
                    .lock()
                    .ok()
                    .and_then(|mut answers| answers.pop_front())
                    .unwrap_or_default();
                Box::pin(std::future::ready(Ok(addresses))) as HostLookupFuture<'static>
            });
        (lookup, calls)
    }

    #[tokio::test]
    async fn public_host_guard_rejects_private_targets_without_dns() {
        let loopback = Url::parse("http://127.0.0.1:8099/poster.jpg").expect("url");
        assert!(
            resolve_and_pin_image_host(&loopback, false, &SystemHostResolver)
                .await
                .is_err()
        );
        assert_eq!(
            resolve_and_pin_image_host(&loopback, true, &SystemHostResolver)
                .await
                .expect("the loopback opt-in allows the local stub"),
            PinnedImageHost::IpLiteral
        );

        let private = Url::parse("https://192.168.1.10/poster.jpg").expect("url");
        assert!(
            resolve_and_pin_image_host(&private, true, &SystemHostResolver)
                .await
                .is_err()
        );

        let public = Url::parse("https://[2606:4700:4700::1111]/poster.jpg").expect("url");
        assert_eq!(
            resolve_and_pin_image_host(&public, false, &SystemHostResolver)
                .await
                .expect("a public literal needs no DNS override"),
            PinnedImageHost::IpLiteral
        );

        // The IPv4-mapped loopback form is not the IPv6 loopback the opt-in widens to.
        let mapped = Url::parse("https://[::ffff:127.0.0.1]/poster.jpg").expect("url");
        assert!(
            resolve_and_pin_image_host(&mapped, true, &SystemHostResolver)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn image_host_guard_pins_every_checked_address() {
        let url = Url::parse("https://Images.Example./poster.jpg").expect("url");
        let addresses = vec![
            public_image_address(443),
            "[2606:4700:4700::1111]:443"
                .parse()
                .expect("public IPv6 address"),
        ];
        let (lookup, calls) = scripted_image_host_lookup(vec![addresses.clone()]);

        let pinned = resolve_and_pin_image_host(&url, false, lookup.as_ref())
            .await
            .expect("an all-public answer is fetchable");

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The trailing root dot stays in the pin key because that is the host the request carries.
        assert_eq!(
            pinned,
            PinnedImageHost::Resolved {
                host: "images.example.".to_owned(),
                addresses,
            }
        );
    }

    #[tokio::test]
    async fn image_host_guard_rejects_a_mixed_public_and_private_answer() {
        let url = Url::parse("https://images.example/poster.jpg").expect("url");
        for private in ["10.0.0.1:443", "[::ffff:127.0.0.1]:443", "[fd00::1]:443"] {
            let (lookup, _calls) = scripted_image_host_lookup(vec![vec![
                public_image_address(443),
                private.parse().expect("private address"),
            ]]);
            let error = resolve_and_pin_image_host(&url, false, lookup.as_ref())
                .await
                .expect_err("one private record must reject the whole answer");
            assert!(
                matches!(error, ImageWriteError::InvalidUrl(_)),
                "{private} must be rejected: {error:?}"
            );
        }
    }

    /// The review #4 regression: the first answer is public, the next one is loopback. A download
    /// that re-resolves before connecting must reject the second answer instead of connecting.
    #[tokio::test]
    async fn image_host_guard_rejects_a_second_resolution_that_switches_to_loopback() {
        let url = Url::parse("https://images.example/poster.jpg").expect("url");
        let (lookup, calls) = scripted_image_host_lookup(vec![
            vec![public_image_address(443)],
            vec!["127.0.0.1:443".parse().expect("loopback address")],
        ]);

        assert!(
            resolve_and_pin_image_host(&url, false, lookup.as_ref())
                .await
                .is_ok()
        );
        let error = resolve_and_pin_image_host(&url, false, lookup.as_ref())
            .await
            .expect_err("a rebinding answer must be rejected");
        assert!(matches!(error, ImageWriteError::InvalidUrl(_)));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn image_host_guard_rejects_a_host_without_an_address() {
        let url = Url::parse("https://images.example/poster.jpg").expect("url");
        let (lookup, _calls) = scripted_image_host_lookup(vec![Vec::new()]);
        let error = resolve_and_pin_image_host(&url, false, lookup.as_ref())
            .await
            .expect_err("an empty answer has no address to pin");
        assert!(
            matches!(error, ImageWriteError::Download(_)),
            "an unresolved host is a download failure: {error:?}"
        );
    }

    #[tokio::test]
    async fn image_host_guard_normalizes_reserved_names_before_the_loopback_check() {
        for value in [
            "http://localhost./poster.jpg",
            "http://LOCALHOST./poster.jpg",
            "http://img.localhost./poster.jpg",
            "http://router.local/poster.jpg",
            "http://metadata.google.internal/poster.jpg",
        ] {
            let url = Url::parse(value).expect("url");
            let (lookup, calls) =
                scripted_image_host_lookup(vec![vec!["127.0.0.1:80".parse().expect("loopback")]]);
            let error = resolve_and_pin_image_host(&url, false, lookup.as_ref())
                .await
                .expect_err("a reserved local name must be rejected");
            assert!(
                matches!(error, ImageWriteError::InvalidUrl(_)),
                "{value} must be rejected: {error:?}"
            );
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{value} must be rejected before any DNS lookup"
            );
        }

        // The loopback opt-in still resolves and pins the local test stub names.
        let url = Url::parse("http://localhost.:8099/poster.jpg").expect("url");
        let addresses = vec!["127.0.0.1:8099".parse().expect("loopback address")];
        let (lookup, _calls) = scripted_image_host_lookup(vec![addresses.clone()]);
        assert_eq!(
            resolve_and_pin_image_host(&url, true, lookup.as_ref())
                .await
                .expect("the loopback opt-in allows the local stub"),
            PinnedImageHost::Resolved {
                host: "localhost.".to_owned(),
                addresses,
            }
        );
    }

    /// With a proxy the final connection belongs to the proxy, so the host checks the parts it
    /// owns without pretending a host-side DNS answer pins the proxy's connection.
    #[tokio::test]
    async fn proxied_image_hosts_are_checked_without_resolving_them() {
        let public = Url::parse("https://images.example/poster.jpg").expect("url");
        check_proxied_image_host(&public, false).expect("a public name belongs to the proxy");

        for value in [
            "http://127.0.0.1:8099/poster.jpg",
            "https://10.0.0.5/poster.jpg",
            "http://localhost./poster.jpg",
        ] {
            let url = Url::parse(value).expect("url");
            let error = check_proxied_image_host(&url, false)
                .expect_err("a private target must never be handed to the proxy");
            assert!(
                matches!(error, ImageWriteError::InvalidUrl(_)),
                "{value} must be rejected: {error:?}"
            );
        }

        let loopback = Url::parse("http://127.0.0.1:8099/poster.jpg").expect("url");
        check_proxied_image_host(&loopback, true)
            .expect("the loopback opt-in keeps the local stub reachable behind a proxy");
    }

    /// A client whose proxy routing is fixed for the test, so no environment variable has to be
    /// touched (tests share one process).
    fn test_image_http(
        routing: ImageProxyRouting,
        direct_connection_only: bool,
    ) -> ImageHttpClient {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("test image client");
        ImageHttpClient {
            client,
            proxy_url: None,
            timeout: std::time::Duration::from_secs(5),
            direct_connection_only,
            routing,
            pinned_clients: std::sync::Arc::new(std::sync::Mutex::new(PinnedClientCache::new(
                PINNED_CLIENT_CACHE_LIMIT,
            ))),
        }
    }

    /// The same client policy with a real proxy on the shared client too, so a test can observe
    /// which side resolves the target name.
    fn test_image_http_with_proxy(routing: ImageProxyRouting, proxy_url: &str) -> ImageHttpClient {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .proxy(reqwest::Proxy::all(proxy_url).expect("test proxy URL"))
            .build()
            .expect("test proxy client");
        ImageHttpClient {
            client,
            proxy_url: Some(proxy_url.to_owned()),
            timeout: std::time::Duration::from_secs(5),
            direct_connection_only: false,
            routing,
            pinned_clients: std::sync::Arc::new(std::sync::Mutex::new(PinnedClientCache::new(
                PINNED_CLIENT_CACHE_LIMIT,
            ))),
        }
    }

    #[test]
    fn proxy_routing_mirrors_no_proxy_scheme_and_socks_rules() {
        let routing = ImageProxyRouting {
            explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Remote),
            environment: ImageEnvironmentProxy::default(),
            exclusions: ImageProxyExclusions {
                raw: Some("images.example, .internal.example, 10.0.0.0/8".to_owned()),
            },
        };
        let route = |url: &str| routing.route(&Url::parse(url).expect("url"), false);
        assert_eq!(
            route("https://other.example/poster.jpg"),
            ImageProxyRoute::RemoteDns
        );
        assert_eq!(
            route("https://images.example/poster.jpg"),
            ImageProxyRoute::DirectWithoutProxy
        );
        assert_eq!(
            route("https://cdn.images.example/poster.jpg"),
            ImageProxyRoute::DirectWithoutProxy
        );
        assert_eq!(
            route("https://host.internal.example/poster.jpg"),
            ImageProxyRoute::DirectWithoutProxy
        );
        assert_eq!(
            route("http://10.200.0.1/poster.jpg"),
            ImageProxyRoute::DirectWithoutProxy
        );
        // `direct_connection_only` disables every proxy, so the pin always takes effect.
        assert_eq!(
            routing.route(
                &Url::parse("https://other.example/poster.jpg").expect("url"),
                true
            ),
            ImageProxyRoute::Direct
        );

        // socks4/socks5 still resolve here, so they keep the pinned path with the proxy on.
        let socks = ImageProxyRouting {
            explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Local),
            environment: ImageEnvironmentProxy::default(),
            exclusions: ImageProxyExclusions::default(),
        };
        assert_eq!(
            socks.route(
                &Url::parse("https://images.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::LocalDns
        );
        // `NO_PROXY` bypasses even a local-DNS socks proxy.
        let socks_excluded = ImageProxyRouting {
            explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Local),
            environment: ImageEnvironmentProxy::default(),
            exclusions: ImageProxyExclusions {
                raw: Some("images.example".to_owned()),
            },
        };
        assert_eq!(
            socks_excluded.route(
                &Url::parse("https://images.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::DirectWithoutProxy
        );

        // An environment-only proxy is scheme specific.
        let environment = ImageProxyRouting {
            explicit: ImageExplicitProxy::None,
            environment: ImageEnvironmentProxy {
                http: ImageSchemeProxy::Proxy(ImageProxyDns::Remote),
                https: ImageSchemeProxy::None,
            },
            exclusions: ImageProxyExclusions::default(),
        };
        assert_eq!(
            environment.route(
                &Url::parse("http://other.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::RemoteDns
        );
        assert_eq!(
            environment.route(
                &Url::parse("https://other.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::Direct
        );

        // A configured proxy this process cannot interpret is treated as direct with proxies
        // disabled, so the pin is guaranteed to connect instead of trusting an unknown route.
        let unknown_explicit = ImageProxyRouting {
            explicit: ImageExplicitProxy::Unknown,
            environment: ImageEnvironmentProxy::default(),
            exclusions: ImageProxyExclusions::default(),
        };
        assert_eq!(
            unknown_explicit.route(
                &Url::parse("https://other.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::DirectWithoutProxy
        );
        let unknown = ImageProxyRouting {
            explicit: ImageExplicitProxy::None,
            environment: ImageEnvironmentProxy {
                http: ImageSchemeProxy::Unknown,
                https: ImageSchemeProxy::Unknown,
            },
            exclusions: ImageProxyExclusions::default(),
        };
        assert_eq!(
            unknown.route(
                &Url::parse("https://other.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::DirectWithoutProxy
        );

        // Without any proxy every request takes the pinned path.
        let none = ImageProxyRouting::default();
        assert_eq!(
            none.route(
                &Url::parse("https://other.example/poster.jpg").expect("url"),
                false
            ),
            ImageProxyRoute::Direct
        );

        // Every direct route disables proxies on the pinned client; a local-DNS socks proxy stays.
        assert!(ImageProxyRoute::Direct.bypass_proxy());
        assert!(ImageProxyRoute::DirectWithoutProxy.bypass_proxy());
        assert!(!ImageProxyRoute::LocalDns.bypass_proxy());
    }

    #[test]
    fn no_proxy_exclusions_match_like_curl() {
        let exclusions = ImageProxyExclusions {
            raw: Some(
                "images.example, .suffix.example, 10.0.0.0/8, 192.168.1.0/24, 2001:db8::/32, 127.0.0.1"
                    .to_owned(),
            ),
        };
        // A plain domain matches its subdomains but not a longer sibling label.
        assert!(exclusions.matches("images.example"));
        assert!(exclusions.matches("cdn.images.example"));
        assert!(exclusions.matches("IMAGES.EXAMPLE"));
        assert!(!exclusions.matches("notimages.example"));
        // A leading dot behaves like the plain domain.
        assert!(exclusions.matches("suffix.example"));
        assert!(exclusions.matches("host.suffix.example"));
        // A sibling domain is not excluded.
        assert!(!exclusions.matches("other.example"));
        // IP literals use the IP and network entries.
        assert!(exclusions.matches("10.1.2.3"));
        assert!(!exclusions.matches("11.0.0.1"));
        assert!(exclusions.matches("192.168.1.44"));
        assert!(!exclusions.matches("192.168.2.44"));
        assert!(exclusions.matches("2001:db8::5"));
        assert!(exclusions.matches("[2001:db8::5]"));
        assert!(exclusions.matches("127.0.0.1"));
        assert!(!exclusions.matches("[::1]"));

        // `*` excludes every domain, matching the curl rule reqwest documents.
        let any = ImageProxyExclusions {
            raw: Some("*".to_owned()),
        };
        assert!(any.matches("images.example"));
        assert!(!any.matches("127.0.0.1"));
    }

    #[test]
    fn proxy_environment_detection_mirrors_reqwest() {
        fn lookup_from<'a>(
            values: &'a [(&'a str, &'a str)],
        ) -> impl Fn(&str) -> Option<String> + 'a {
            move |name: &str| {
                values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        }
        let environment =
            |values: &[(&str, &str)]| ImageEnvironmentProxy::from_lookup(lookup_from(values));

        // A scheme variable is read in either spelling and keeps its scheme semantics.
        assert_eq!(
            environment(&[("http_proxy", "http://10.0.0.2:7890")]).for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        assert_eq!(
            environment(&[("HTTP_PROXY", "socks5://10.0.0.2:1080")]).for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Local),
            "socks5 still resolves in this process"
        );
        assert_eq!(
            environment(&[("HTTP_PROXY", "socks5h://10.0.0.2:1080")]).for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote),
            "socks5h resolves inside the proxy"
        );
        // A valueless scheme is an `http://` proxy, matching curl and hyper-util.
        assert_eq!(
            environment(&[("HTTP_PROXY", "proxy.internal:3128")]).for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        assert_eq!(
            environment(&[("ALL_PROXY", "10.0.0.2:1080")]).for_scheme("https"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        // reqwest parses the raw value with `http::Uri`: trailing whitespace, non-ASCII userinfo and
        // fragments make it invalid, so the route is unknown and the pin protects a direct request.
        for rejected in [
            "http://10.0.0.2:7890 ",
            "http://user:密码@proxy.example:8080",
            "http://10.0.0.2:7890#fragment",
        ] {
            let value = environment(&[("HTTP_PROXY", rejected)]);
            assert_eq!(
                value.for_scheme("http"),
                ImageSchemeProxy::Unknown,
                "{rejected} must not be trusted as a proxy"
            );
            assert_eq!(value.for_scheme("https"), ImageSchemeProxy::None);
        }
        // The first set variable wins; the lowercase spelling is not consulted after it.
        assert_eq!(
            environment(&[
                ("HTTP_PROXY", "http://10.0.0.2:7890"),
                ("http_proxy", "socks5h://10.0.0.9:1080"),
            ])
            .for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        // `ALL_PROXY` covers both schemes and is the fallback for an unusable scheme value.
        let all = environment(&[("ALL_PROXY", "socks5h://10.0.0.3:1080")]);
        assert_eq!(
            all.for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        assert_eq!(
            all.for_scheme("https"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        assert_eq!(
            environment(&[
                ("HTTP_PROXY", "not a proxy"),
                ("ALL_PROXY", "http://10.0.0.4:7890"),
            ])
            .for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        assert_eq!(
            environment(&[("HTTP_PROXY", "not a proxy")]).for_scheme("http"),
            ImageSchemeProxy::Unknown
        );
        assert_eq!(
            environment(&[("HTTPS_PROXY", "ftp://10.0.0.5:21")]).for_scheme("https"),
            ImageSchemeProxy::Unknown
        );
        // A blank scheme variable falls through to `ALL_PROXY`, like reqwest.
        assert_eq!(
            environment(&[("HTTP_PROXY", "  "), ("ALL_PROXY", "http://10.0.0.4:7890"),])
                .for_scheme("http"),
            ImageSchemeProxy::Proxy(ImageProxyDns::Remote)
        );
        // The configured proxy URL itself is trimmed by `normalize_proxy_url`, but a value only one
        // of reqwest's proxy parsers accepts becomes an unknown explicit proxy.
        assert_eq!(explicit_proxy_url(Some("  ")), None);
        assert_eq!(
            explicit_proxy_url(Some(" http://10.0.0.2:7890 ")),
            Some("http://10.0.0.2:7890".to_owned())
        );
        assert_eq!(
            ImageProxyDns::from_url("http://10.0.0.2:7890"),
            Some(ImageProxyDns::Remote)
        );
        assert_eq!(
            ImageProxyDns::from_url("socks5://10.0.0.2:1080"),
            Some(ImageProxyDns::Local)
        );
        // The configured value is trimmed before these checks, so only values reqwest cannot use
        // are rejected here.
        for rejected in [
            "http://user:密码@proxy.example:8080",
            "http://10.0.0.2:7890#fragment",
        ] {
            assert_eq!(
                ImageProxyDns::from_url(rejected),
                None,
                "{rejected} must not be trusted as an explicit proxy"
            );
            assert_eq!(
                ImageProxyRouting::from_environment(Some(rejected)).explicit,
                ImageExplicitProxy::Unknown
            );
        }
        assert_eq!(
            ImageProxyRouting::from_environment(Some(" http://10.0.0.2:7890 ")).explicit,
            ImageExplicitProxy::Proxy(ImageProxyDns::Remote),
            "the configured proxy URL is trimmed, like `normalize_proxy_url`"
        );
    }

    #[tokio::test]
    async fn pinned_image_client_connects_only_to_the_checked_address() {
        let address = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        let http = test_image_http(ImageProxyRouting::default(), true);
        let client = http
            .pinned_client(
                &PinnedImageHost::Resolved {
                    host: "images.example".to_owned(),
                    addresses: vec![address],
                },
                false,
            )
            .expect("pinned client");

        // `images.example` cannot resolve, so only the pinned address can answer this request.
        let url = Url::parse(&format!(
            "http://images.example:{}/poster.png",
            address.port()
        ))
        .expect("url");
        let response = client.get(url).send().await.expect("pinned request");

        assert_eq!(response.status().as_u16(), 200);
    }

    /// A direct route must disable even a proxy the host cannot see (for example an operating-system
    /// proxy): the pinned client would otherwise let the proxy resolve and open the connection.
    #[tokio::test]
    async fn direct_routes_disable_system_proxies_on_the_pinned_client() {
        let address = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        // A closed loopback port stands in for a proxy the routing cannot observe: reaching it would
        // fail the download, while a pinned direct client never connects to it.
        let closed_proxy = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("closed proxy listener");
            listener.local_addr().expect("closed proxy address").port()
        };
        let http = test_image_http_with_proxy(
            ImageProxyRouting::default(),
            &format!("http://127.0.0.1:{closed_proxy}"),
        );
        let url = Url::parse(&format!(
            "http://images.example:{}/poster.png",
            address.port()
        ))
        .expect("url");
        assert_eq!(http.route(&url), ImageProxyRoute::Direct);
        let (lookup, _calls) = scripted_image_host_lookup(vec![vec![address]]);

        let client = http
            .checked_request_client_with(&url, true, lookup.as_ref())
            .await
            .expect("pinned client");
        let response = client.get(url).send().await.expect("direct pinned request");

        assert_eq!(response.status().as_u16(), 200);
    }

    /// A `NO_PROXY` match connects directly from this process, so it must take the resolved and
    /// pinned path instead of being handed to the proxy.
    #[tokio::test]
    async fn no_proxy_targets_take_the_pinned_direct_path() {
        let address = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        let http = test_image_http(
            ImageProxyRouting {
                explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Remote),
                environment: ImageEnvironmentProxy::default(),
                exclusions: ImageProxyExclusions {
                    raw: Some("images.example".to_owned()),
                },
            },
            false,
        );
        let url = Url::parse(&format!(
            "http://images.example:{}/poster.png",
            address.port()
        ))
        .expect("url");
        assert_eq!(
            http.route(&url),
            ImageProxyRoute::DirectWithoutProxy,
            "an excluded host must not be handed to the proxy"
        );
        let (lookup, calls) = scripted_image_host_lookup(vec![vec![address]]);

        let client = http
            .checked_request_client_with(&url, true, lookup.as_ref())
            .await
            .expect("pinned client");
        let response = client.get(url).send().await.expect("pinned request");

        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A remote-DNS proxy still refuses a name that resolves locally into the private network,
    /// while a name only the proxy can resolve stays with the proxy.
    #[tokio::test]
    async fn remote_dns_proxy_routes_check_local_answers_best_effort() {
        let http = test_image_http(
            ImageProxyRouting {
                explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Remote),
                environment: ImageEnvironmentProxy::default(),
                exclusions: ImageProxyExclusions::default(),
            },
            false,
        );
        let url = Url::parse("https://images.example/poster.jpg").expect("url");

        let (lookup, calls) = scripted_image_host_lookup(vec![vec![
            "10.0.0.1:443".parse().expect("private address"),
        ]]);
        let error = http
            .checked_request_client_with(&url, false, lookup.as_ref())
            .await
            .expect_err("a locally private answer must not reach the proxy");
        assert!(matches!(error, ImageWriteError::InvalidUrl(_)));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Only the proxy can resolve this name, so it owns the final remote DNS boundary.
        let failing: std::sync::Arc<dyn HostResolver> =
            std::sync::Arc::new(|_host: String, _port: u16| {
                let answer: std::io::Result<Vec<std::net::SocketAddr>> =
                    Err(std::io::Error::other("no local answer"));
                Box::pin(std::future::ready(answer)) as HostLookupFuture<'static>
            });
        http.checked_request_client_with(&url, false, failing.as_ref())
            .await
            .expect("a proxy-only name is delegated to the proxy");

        // A public local answer passes the pre-check and is still fetched through the proxy.
        let (public, _calls) = scripted_image_host_lookup(vec![vec![public_image_address(443)]]);
        http.checked_request_client_with(&url, false, public.as_ref())
            .await
            .expect("a public local answer is delegated to the proxy");
        assert_eq!(
            http.cached_pinned_client_count(),
            0,
            "a remote-DNS proxy route never pins a client"
        );
    }

    /// What a socks proxy was asked to connect to.
    #[derive(Clone, Debug, Eq, PartialEq)]
    enum SocksTarget {
        Ipv4([u8; 4], u16),
        Domain(String, u16),
    }

    /// A minimal socks5 CONNECT proxy that records the target it was asked for and tunnels the
    /// connection to the image stub, so a test can tell local from remote name resolution.
    async fn spawn_socks5_proxy(
        upstream: std::net::SocketAddr,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<SocksTarget>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("socks listener");
        let address = listener.local_addr().expect("socks address");
        let targets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&targets);
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    return;
                };
                let seen = std::sync::Arc::clone(&seen);
                tokio::spawn(async move {
                    let mut greeting = [0_u8; 2];
                    if client.read_exact(&mut greeting).await.is_err() {
                        return;
                    }
                    let mut methods = vec![0_u8; usize::from(greeting[1])];
                    if client.read_exact(&mut methods).await.is_err() {
                        return;
                    }
                    if client.write_all(&[0x05, 0x00]).await.is_err() {
                        return;
                    }
                    let mut head = [0_u8; 4];
                    if client.read_exact(&mut head).await.is_err() {
                        return;
                    }
                    let target = match head[3] {
                        0x01 => {
                            let mut raw = [0_u8; 4];
                            let mut port = [0_u8; 2];
                            if client.read_exact(&mut raw).await.is_err()
                                || client.read_exact(&mut port).await.is_err()
                            {
                                return;
                            }
                            SocksTarget::Ipv4(raw, u16::from_be_bytes(port))
                        }
                        0x03 => {
                            let mut length = [0_u8; 1];
                            if client.read_exact(&mut length).await.is_err() {
                                return;
                            }
                            let mut host = vec![0_u8; usize::from(length[0])];
                            let mut port = [0_u8; 2];
                            if client.read_exact(&mut host).await.is_err()
                                || client.read_exact(&mut port).await.is_err()
                            {
                                return;
                            }
                            SocksTarget::Domain(
                                String::from_utf8_lossy(&host).into_owned(),
                                u16::from_be_bytes(port),
                            )
                        }
                        _ => return,
                    };
                    if let Ok(mut seen) = seen.lock() {
                        seen.push(target);
                    }
                    if client
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let Ok(mut server) = tokio::net::TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
            }
        });
        (address, targets)
    }

    /// `socks5://` resolves in this process, so the request must be validated and pinned while the
    /// socks proxy stays on the client. `socks5h://` leaves the name to the proxy.
    #[tokio::test]
    async fn socks5_proxies_resolve_locally_and_socks5h_proxies_resolve_remotely() {
        let image = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        let url = Url::parse(&format!(
            "http://images.example:{}/poster.png",
            image.port()
        ))
        .expect("url");

        // Local DNS: the proxy receives the checked address instead of the name.
        let (socks, targets) = spawn_socks5_proxy(image).await;
        let http = test_image_http_with_proxy(
            ImageProxyRouting {
                explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Local),
                environment: ImageEnvironmentProxy::default(),
                exclusions: ImageProxyExclusions::default(),
            },
            &format!("socks5://{socks}"),
        );
        let (lookup, calls) = scripted_image_host_lookup(vec![vec![image]]);
        let client = http
            .checked_request_client_with(&url, true, lookup.as_ref())
            .await
            .expect("pinned client");
        let response = client
            .get(url.clone())
            .send()
            .await
            .expect("socks5 request");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "socks5 must resolve through the checked lookup"
        );
        assert_eq!(http.cached_pinned_client_count(), 1);
        assert_eq!(
            targets.lock().expect("socks targets").as_slice(),
            [SocksTarget::Ipv4([127, 0, 0, 1], image.port())],
            "the socks proxy must receive the checked address"
        );

        // Remote DNS: the proxy receives the name and this process does not pin a client.
        let (socks, targets) = spawn_socks5_proxy(image).await;
        let http = test_image_http_with_proxy(
            ImageProxyRouting {
                explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Remote),
                environment: ImageEnvironmentProxy::default(),
                exclusions: ImageProxyExclusions::default(),
            },
            &format!("socks5h://{socks}"),
        );
        let (lookup, calls) = scripted_image_host_lookup(vec![vec![public_image_address(443)]]);
        let client = http
            .checked_request_client_with(&url, true, lookup.as_ref())
            .await
            .expect("proxy client");
        let response = client
            .get(url.clone())
            .send()
            .await
            .expect("socks5h request");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the best-effort local pre-check may resolve the name"
        );
        assert_eq!(
            http.cached_pinned_client_count(),
            0,
            "socks5h never pins a client"
        );
        assert_eq!(
            targets.lock().expect("socks targets").as_slice(),
            [SocksTarget::Domain(
                "images.example".to_owned(),
                image.port()
            )],
            "the socks5h proxy must receive the name"
        );
    }

    #[test]
    fn pinned_clients_are_cached_by_host_and_checked_addresses() {
        let http = test_image_http(ImageProxyRouting::default(), true);
        let first = PinnedImageHost::Resolved {
            host: "images.example".to_owned(),
            addresses: vec![
                public_image_address(443),
                "[2606:4700:4700::1111]:443"
                    .parse()
                    .expect("public IPv6 address"),
            ],
        };
        let same_set_other_order = PinnedImageHost::Resolved {
            host: "images.example".to_owned(),
            addresses: vec![
                "[2606:4700:4700::1111]:443"
                    .parse()
                    .expect("public IPv6 address"),
                public_image_address(443),
            ],
        };
        http.pinned_client(&first, false).expect("pinned client");
        http.pinned_client(&same_set_other_order, false)
            .expect("the same address set reuses the cached client");
        assert_eq!(http.cached_pinned_client_count(), 1);

        http.pinned_client(&PinnedImageHost::IpLiteral, false)
            .expect("an approved literal keeps the shared client");
        assert_eq!(
            http.cached_pinned_client_count(),
            1,
            "a literal adds nothing to the pin cache"
        );

        http.pinned_client(
            &PinnedImageHost::Resolved {
                host: "cdn.example".to_owned(),
                addresses: vec![public_image_address(443)],
            },
            false,
        )
        .expect("a new host gets its own client");
        assert_eq!(http.cached_pinned_client_count(), 2);

        for index in 0..PINNED_CLIENT_CACHE_LIMIT + 4 {
            http.pinned_client(
                &PinnedImageHost::Resolved {
                    host: format!("host{index}.example"),
                    addresses: vec![public_image_address(443)],
                },
                false,
            )
            .expect("bounded pinned client");
        }
        assert_eq!(
            http.cached_pinned_client_count(),
            PINNED_CLIENT_CACHE_LIMIT,
            "the pin cache stays bounded"
        );
    }

    #[test]
    fn loopback_http_stubs_require_an_explicit_opt_in() {
        assert!(is_allowed_scraper_image_url(
            "http://127.0.0.1:8099/poster.jpg",
            true
        ));
        assert!(is_allowed_scraper_image_url(
            "http://localhost:8099/poster.jpg",
            true
        ));
        assert!(!is_allowed_scraper_image_url(
            "http://127.0.0.1:8099/poster.jpg",
            false
        ));
        // The opt-in never widens the policy to other private ranges.
        assert!(!is_allowed_scraper_image_url(
            "http://192.168.1.10:8099/poster.jpg",
            true
        ));
        assert!(!is_allowed_scraper_image_url(
            "http://img.douban.example/poster.jpg",
            true
        ));
    }

    #[test]
    fn image_search_uses_the_scraper_that_owns_the_stored_provider_id() {
        let keys = ["douban", "tmdb"];
        assert_eq!(pick_scraper_index(&keys, Some("Tmdb")), Some(1));
        assert_eq!(pick_scraper_index(&keys, Some(" tmdb ")), Some(1));
        assert_eq!(pick_scraper_index(&keys, Some("douban")), Some(0));
        // An unknown namespace keeps the configured order instead of failing the search.
        assert_eq!(pick_scraper_index(&keys, Some("Imdb")), Some(0));
        assert_eq!(pick_scraper_index(&keys, None), Some(0));
        assert_eq!(pick_scraper_index(&[], Some("Tmdb")), None);
    }

    #[test]
    fn original_language_image_filter_keeps_original_fallbacks() {
        assert!(image_language_matches(Some("en"), Some("zh"), Some("en")));
        assert!(image_language_matches(None, Some("zh"), Some("en")));
        assert!(image_language_matches(Some("en"), Some("zh"), Some("ja")));
        assert!(!image_language_matches(Some("fr"), Some("zh"), Some("en")));
    }

    #[test]
    fn fanart_uses_emby_backdrop_numbering_and_keeps_legacy_names_readable() {
        assert_eq!(
            canonical_image_stems("FANART", None, None, 0).expect("fanart type"),
            (None, "backdrop".to_owned())
        );
        assert_eq!(
            canonical_image_stems("FANART", None, None, 1).expect("fanart type"),
            (None, "backdrop1".to_owned())
        );
        let lookup = image_lookup_stems("FANART", None, None, 1).expect("fanart type");
        assert!(lookup.iter().any(|stem| stem == "backdrop1"));
        assert!(lookup.iter().any(|stem| stem == "fanart1"));
        assert!(lookup.iter().any(|stem| stem == "fanart-1"));
        let prefixed = image_lookup_stems("FANART", Some("Movie"), None, 2).expect("fanart type");
        assert!(prefixed.iter().any(|stem| stem == "Movie-backdrop2"));
        assert!(prefixed.iter().any(|stem| stem == "Movie-fanart2"));
        assert!(prefixed.iter().any(|stem| stem == "fanart2"));
    }

    #[test]
    fn episode_fanart_writes_to_a_distinct_name_and_reads_legacy_thumb_names() {
        assert_eq!(
            canonical_image_stems("FANART", None, Some("Example.S01E01"), 0).expect("fanart type"),
            (None, "Example.S01E01-fanart".to_owned())
        );
        let lookup =
            image_lookup_stems("FANART", None, Some("Example.S01E01"), 1).expect("fanart type");
        assert!(lookup.iter().any(|stem| stem == "Example.S01E01-fanart1"));
        assert!(lookup.iter().any(|stem| stem == "Example.S01E01-thumb1"));
        assert!(lookup.iter().any(|stem| stem == "Example.S01E01-thumb-1"));
    }

    #[tokio::test]
    async fn indexed_fanart_never_reuses_a_path_registered_by_another_index() {
        let root = tempfile::tempdir().expect("temporary root");
        let directory = tokio::fs::canonicalize(root.path())
            .await
            .expect("canonical image directory");
        let shared = directory.join("Fanart.Movie.2020-backdrop1.png");
        tokio::fs::write(&shared, b"registered by fanart 4")
            .await
            .expect("shared fanart file");
        fn request<'a>(
            directory: &'a std::path::Path,
            blocked_paths: &'a [PathBuf],
        ) -> ImageTargetRequest<'a> {
            ImageTargetRequest {
                directory,
                image_type: "FANART",
                format: ImageFormat::Png,
                movie_stem: Some("Fanart.Movie.2020"),
                episode_stem: None,
                image_index: 1,
                reuse_existing_path: true,
                blocked_paths,
            }
        }

        let blocked = [shared.clone()];
        let target = image_target(request(&directory, &blocked))
            .await
            .expect("fanart target with a blocked sibling");
        assert_ne!(
            target, shared,
            "index 1 must not take the file index 4 owns"
        );
        assert_eq!(target, directory.join("Fanart.Movie.2020-fanart1.png"));
        assert_eq!(
            tokio::fs::read(&shared).await.expect("shared file"),
            b"registered by fanart 4"
        );

        // The row's own path is not blocked, so a refresh keeps reusing its file.
        let target = image_target(request(&directory, &[]))
            .await
            .expect("fanart target reusing its own path");
        assert_eq!(target, shared);
    }

    #[test]
    fn a_registration_path_owned_by_another_index_stays_retryable() {
        let target = PathBuf::from("/media/backdrop1.png");
        let conflict = image_row_write_error(
            &target,
            crate::storage::StorageError::Conflict("path already registered".to_owned()),
        );
        assert!(matches!(
            &conflict,
            ImageWriteError::ConcurrentModification(path) if path == &target
        ));
        assert!(matches!(
            image_attempt_failure(&conflict, 100, 1),
            ("FAILED", Some(_), "TRANSIENT_FAILURE")
        ));
        assert!(matches!(
            image_row_write_error(&target, crate::storage::StorageError::LastManager),
            ImageWriteError::Storage(crate::storage::StorageError::LastManager)
        ));
    }

    #[tokio::test]
    async fn movie_fanart_reuses_the_scanning_approved_index_sidecar() {
        let root = tempfile::tempdir().expect("temporary root");
        let directory = tokio::fs::canonicalize(root.path())
            .await
            .expect("canonical image directory");
        let sidecar = directory.join("fanart2.jpg");
        tokio::fs::write(&sidecar, b"local fanart 2")
            .await
            .expect("local fanart sidecar");
        fn request<'a>(
            directory: &'a std::path::Path,
            blocked_paths: &'a [PathBuf],
        ) -> ImageTargetRequest<'a> {
            ImageTargetRequest {
                directory,
                image_type: "FANART",
                format: ImageFormat::Png,
                movie_stem: Some("Movie"),
                episode_stem: None,
                image_index: 2,
                reuse_existing_path: true,
                blocked_paths,
            }
        }

        let target = image_target(request(&directory, &[]))
            .await
            .expect("fanart target reusing fanart2.jpg");
        assert_eq!(target, sidecar);

        // A different row owns fanart2.jpg: the refresh writes the canonical name instead of
        // sharing that file.
        let blocked = [sidecar.clone()];
        let target = image_target(request(&directory, &blocked))
            .await
            .expect("fanart target with an owned sidecar");
        assert_eq!(target, directory.join("backdrop2.png"));
    }

    fn stored_image_candidate(
        id: &str,
        local_path: &std::path::Path,
        root_path: &std::path::Path,
        content_tag: &str,
    ) -> StoredItemImageCandidate {
        StoredItemImageCandidate {
            id: id.to_owned(),
            image_type: "POSTER".to_owned(),
            local_path: local_path
                .to_str()
                .expect("test image path is valid UTF-8")
                .to_owned(),
            root_path: root_path
                .to_str()
                .expect("test library root is valid UTF-8")
                .to_owned(),
            content_tag: Some(content_tag.to_owned()),
            width: Some(1000),
            height: Some(1500),
        }
    }

    async fn image_service_for_tests(
        config_dir: &std::path::Path,
    ) -> Result<ImageService, Box<dyn std::error::Error>> {
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.to_owned(),
        })
        .await?;
        Ok(ImageService::new(
            database.clone(),
            MediaAccessService::new(database),
            config_dir.to_owned(),
        ))
    }

    fn resolution_key(id: &str, content_tag: &str) -> ImageResolutionKey {
        ImageResolutionKey {
            image_id: id.to_owned(),
            content_tag: Some(content_tag.to_owned()),
        }
    }

    const TEST_PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// Serves `body` with `content_type` for every request until the test drops its handle.
    async fn spawn_image_stub(
        content_type: &'static str,
        body: &'static [u8],
    ) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("image stub listener");
        let address = listener.local_addr().expect("image stub address");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut request = [0_u8; 2048];
                    let _ = stream.read(&mut request).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        address
    }

    /// Serves a transient failure first so the download has to retry, then the image.
    async fn spawn_retrying_image_stub() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("image stub listener");
        let address = listener.local_addr().expect("image stub address");
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let requests = std::sync::Arc::clone(&requests);
                tokio::spawn(async move {
                    let attempt = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut request = [0_u8; 2048];
                    let _ = stream.read(&mut request).await;
                    let head = if attempt == 0 {
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            TEST_PNG_1X1.len()
                        )
                    };
                    let _ = stream.write_all(head.as_bytes()).await;
                    if attempt != 0 {
                        let _ = stream.write_all(TEST_PNG_1X1).await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        address
    }

    /// A scanned movie library plus the database a download attempt needs.
    async fn image_download_fixture()
    -> Result<(Database, String, tempfile::TempDir), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path().join("Movies");
        let movie_dir = root.join("Image Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Image.Movie.2020.mkv"), b"movie").await?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        Ok((database, item_id, directory))
    }

    #[tokio::test]
    async fn image_row_and_attempt_finish_commit_in_one_transaction()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = image_download_fixture().await?;
        let address = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        let service = ImageWriteService::with_config(
            database.clone(),
            ImageDownloadConfig {
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
                ..ImageDownloadConfig::default()
            },
        )?;

        database.reset_metadata_write_transaction_count();
        let report = service
            .download_item_image_attempt_at_index(
                &item_id,
                "POSTER",
                &format!("http://{address}/poster.png"),
                "SCRAPER",
                0,
                true,
            )
            .await?
            .expect("claimed image download");

        assert_eq!(report.content_type, "image/png");
        // M5 方案 1: claim, then one transaction for the image row and the attempt finish.
        assert_eq!(
            database.metadata_write_transaction_count(),
            2,
            "the image row and its attempt finish must share one commit"
        );
        let attempts: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT status, claimed_until, error_code FROM metadata_image_attempts
             WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&item_id)
        .fetch_all(database.pool())
        .await?;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].0, "AVAILABLE");
        assert_eq!(
            attempts[0].1, None,
            "a finished attempt must not keep its claim"
        );
        assert_eq!(attempts[0].2, None);
        let images: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(images, 1);
        database.close().await;
        Ok(())
    }

    /// The review #4 regression at request level: retries must keep using the addresses checked
    /// for this attempt. The scripted lookup answers loopback once and a rejected private address
    /// afterwards, so a re-resolving retry would fail instead of finishing the download.
    #[tokio::test]
    async fn direct_image_download_pins_the_checked_address_across_retries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = image_download_fixture().await?;
        let address = spawn_retrying_image_stub().await;
        let port = address.port();
        let (lookup, calls) = scripted_image_host_lookup(vec![
            vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))],
            vec![std::net::SocketAddr::from(([10, 0, 0, 1], port))],
        ]);
        let service = ImageWriteService::with_config(
            database.clone(),
            ImageDownloadConfig {
                timeout: std::time::Duration::from_secs(5),
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
            },
        )?
        .with_host_lookup(lookup);

        let report = service
            .download_item_image(
                &item_id,
                "poster",
                &format!("http://images.example:{port}/poster.png"),
            )
            .await?;

        assert_eq!(report.content_type, "image/png");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a retry must reuse the checked and pinned address instead of resolving again"
        );
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn failed_image_download_releases_its_claim() -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = image_download_fixture().await?;
        let address = spawn_image_stub("text/plain", b"not an image").await;
        let service = ImageWriteService::with_config(
            database.clone(),
            ImageDownloadConfig {
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
                ..ImageDownloadConfig::default()
            },
        )?;

        database.reset_metadata_write_transaction_count();
        let error = service
            .download_item_image_attempt_at_index(
                &item_id,
                "POSTER",
                &format!("http://{address}/poster.txt"),
                "SCRAPER",
                0,
                true,
            )
            .await
            .expect_err("an unsupported content type must fail the download");
        assert!(matches!(
            error,
            ImageWriteError::UnsupportedContentType { .. }
        ));
        // The claim transaction plus the failure finish; no transaction may be left open.
        assert_eq!(database.metadata_write_transaction_count(), 2);
        let attempts: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT status, claimed_until, error_code FROM metadata_image_attempts
             WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&item_id)
        .fetch_all(database.pool())
        .await?;
        assert_eq!(attempts.len(), 1);
        assert_ne!(
            attempts[0].0, "RUNNING",
            "a failed download must not leave the attempt claimed"
        );
        assert_eq!(
            attempts[0].1, None,
            "a failed download must not leave the claim behind"
        );
        assert!(attempts[0].2.is_some());
        let images: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(images, 0);
        database.close().await;
        Ok(())
    }

    /// LUX-887: fanart indexes of one item never share a file. A sibling index's file is neither
    /// reused nor overwritten, while the row's own index keeps reusing its canonical path.
    #[tokio::test]
    async fn refreshing_one_fanart_index_leaves_a_sibling_indexes_file_alone()
    -> Result<(), Box<dyn std::error::Error>> {
        use sha2::{Digest, Sha256};

        let (database, item_id, directory) = image_download_fixture().await?;
        let movie_directory = directory.path().join("Movies").join("Image Movie (2020)");
        let address = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        let service = ImageWriteService::with_config(
            database.clone(),
            ImageDownloadConfig {
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
                ..ImageDownloadConfig::default()
            },
        )?;
        let insert_indexed_fanart =
            |image_index: i64, local_path: &std::path::Path, content_tag: &'static str| {
                let database = database.clone();
                let item_id = item_id.clone();
                let local_path = local_path.to_path_buf();
                async move {
                    sqlx::query(
                        "INSERT INTO item_images (
                            id, item_id, image_type, image_index, local_path, file_size,
                            content_tag, source
                         ) VALUES (?, ?, 'FANART', ?, ?, 12, ?, 'TMDB')",
                    )
                    .bind(uuid::Uuid::now_v7().to_string())
                    .bind(item_id)
                    .bind(image_index)
                    .bind(local_path.to_string_lossy().as_ref())
                    .bind(content_tag)
                    .execute(database.pool())
                    .await
                    .map(|_| ())
                    .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
                }
            };

        // FANART/1 owns the canonical index-1 name and a refresh overwrites it in place.
        let own_path = movie_directory.join("backdrop1.png");
        tokio::fs::write(&own_path, b"fanart one").await?;
        insert_indexed_fanart(1, &own_path, "fanart-one").await?;
        let reused = service
            .download_item_image_attempt_at_index(
                &item_id,
                "FANART",
                &format!("http://{address}/fanart-one"),
                "SCRAPER",
                1,
                true,
            )
            .await?
            .ok_or("fanart 1 refresh was skipped")?;
        assert_eq!(reused.path, own_path);
        assert_eq!(tokio::fs::read(&own_path).await?, TEST_PNG_1X1);
        let own_tag: Option<String> = sqlx::query_scalar(
            "SELECT content_tag FROM item_images
             WHERE item_id = ? AND image_type = 'FANART' AND image_index = 1",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            own_tag.as_deref(),
            Some(format!("{:x}", Sha256::digest(TEST_PNG_1X1)).as_str())
        );

        // FANART/3 already registers the canonical index-2 file: neither the write nor the
        // read-side existence check may treat that file as FANART/2's image.
        let sibling_path = movie_directory.join("backdrop2.png");
        tokio::fs::write(&sibling_path, b"fanart three").await?;
        insert_indexed_fanart(3, &sibling_path, "fanart-three").await?;
        assert!(
            !service
                .local_image_exists_at_index(&item_id, "FANART", 2)
                .await?,
            "index 2 has no image while index 3 registers the canonical index-2 file"
        );
        let written = service
            .download_item_image_attempt_at_index(
                &item_id,
                "FANART",
                &format!("http://{address}/fanart-two"),
                "SCRAPER",
                2,
                true,
            )
            .await?
            .ok_or("fanart 2 refresh was skipped")?;
        assert_ne!(written.path, sibling_path);
        assert_eq!(tokio::fs::read(&sibling_path).await?, b"fanart three");
        let sibling: (String, Option<String>) = sqlx::query_as(
            "SELECT local_path, content_tag FROM item_images
             WHERE item_id = ? AND image_type = 'FANART' AND image_index = 3",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(sibling.0, sibling_path.to_string_lossy());
        assert_eq!(sibling.1.as_deref(), Some("fanart-three"));
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn repeated_image_resolution_reuses_the_validated_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Cached Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        let first = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("first resolution")?;
        assert_eq!(service.path_validation_count(), 1);
        assert_eq!(service.cached_resolution_count(), 1);
        assert_eq!(service.cache_hit_count(), 0);

        let second = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("cached resolution")?;

        assert_eq!(second, first, "a cached resolution keeps the same etag");
        assert_eq!(
            service.path_validation_count(),
            1,
            "a cache hit must not repeat canonicalize/containment validation"
        );
        assert_eq!(service.cached_resolution_count(), 1);
        assert_eq!(service.cache_hit_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn metadata_root_is_canonicalized_once_per_service()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().join("config");
        let metadata_root = config_dir.join("metadata");
        tokio::fs::create_dir_all(&metadata_root).await?;
        let service = image_service_for_tests(&config_dir).await?;
        let root = temp.path().join("Movies");
        tokio::fs::create_dir_all(&root).await?;
        let managed_dir = metadata_root.join("library").join("item");
        tokio::fs::create_dir_all(&managed_dir).await?;
        let managed_poster = managed_dir.join("poster.jpg");
        tokio::fs::write(&managed_poster, b"managed").await?;

        for _ in 0..3 {
            let original_root = temp.path().join("missing-root");
            service
                .resolve_candidates(vec![stored_image_candidate(
                    "image-1",
                    &managed_poster,
                    &original_root,
                    "tag-1",
                )])
                .await?
                .ok_or("managed image resolution")?;
        }

        assert_eq!(
            service.metadata_root_canonicalization_count(),
            1,
            "the metadata root is canonicalized once and reused"
        );
        Ok(())
    }

    #[tokio::test]
    async fn media_root_and_cached_resolutions_skip_metadata_root_canonicalization()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().join("config");
        let metadata_root = config_dir.join("metadata");
        tokio::fs::create_dir_all(&metadata_root).await?;
        let service = image_service_for_tests(&config_dir).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Sample (2024)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        for _ in 0..2 {
            service
                .resolve_candidates(vec![stored_image_candidate(
                    "image-1", &poster, &root, "tag-1",
                )])
                .await?
                .ok_or("media-root image resolution")?;
        }

        assert_eq!(
            service.metadata_root_canonicalization_count(),
            0,
            "media-root and cached hits must not canonicalize metadata_root"
        );
        assert_eq!(service.cache_hit_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn metadata_root_is_canonicalized_again_when_the_directory_is_repointed()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().join("config");
        let configured_metadata_root = config_dir.join("metadata");
        let managed_relative = PathBuf::from("library").join("item").join("poster.jpg");
        tokio::fs::create_dir_all(configured_metadata_root.join("library").join("item")).await?;
        let configured_poster = configured_metadata_root.join(&managed_relative);
        tokio::fs::write(&configured_poster, b"managed").await?;
        let service = image_service_for_tests(&config_dir).await?;
        let missing_media_root = temp.path().join("missing-root");

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1",
                &configured_poster,
                &missing_media_root,
                "tag-1",
            )])
            .await?
            .ok_or("managed image resolution")?;

        // The metadata directory is replaced by a link to another location, exactly like moving
        // the managed images to another disk: a stale canonical root would reject the new path.
        let moved_root = temp.path().join("moved-metadata");
        tokio::fs::create_dir_all(moved_root.join("library").join("item")).await?;
        tokio::fs::write(moved_root.join(&managed_relative), b"moved-managed").await?;
        tokio::fs::remove_dir_all(&configured_metadata_root).await?;
        std::os::unix::fs::symlink(&moved_root, &configured_metadata_root)?;

        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1",
                &configured_poster,
                &missing_media_root,
                "tag-1",
            )])
            .await?
            .ok_or("repointed managed image resolution")?;

        assert_eq!(resolved.content_length, "moved-managed".len() as u64);
        assert_eq!(
            service.metadata_root_canonicalization_count(),
            2,
            "the metadata root is canonicalized again after it is repointed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_resolution_falls_back_when_the_file_is_removed()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Deleted Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;
        assert_eq!(service.cached_resolution_count(), 1);

        tokio::fs::remove_file(&poster).await?;
        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?;

        assert!(resolved.is_none(), "a deleted image no longer resolves");
        assert_eq!(
            service.cached_resolution_count(),
            0,
            "the stale cache entry is dropped after the load fails"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_resolution_rejects_a_directory_that_became_an_escaping_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Escaping Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;

        let outside = temp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await?;
        // Move the validated directory out of the library root and link it back, so the poster
        // keeps its inode and stamp: only the directory identity can expose the escape.
        tokio::fs::rename(&movie_dir, outside.join("movie")).await?;
        std::os::unix::fs::symlink(outside.join("movie"), &movie_dir)?;

        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await;

        assert!(
            matches!(resolved, Err(ImageError::Forbidden)),
            "a cached resolution must re-check containment after the path escapes the root, got {resolved:?}"
        );
        assert_eq!(
            service.cached_resolution_count(),
            0,
            "the escaping cache entry is dropped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_resolution_rejects_a_replaced_escaping_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Swapped Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;

        let outside = temp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await?;
        tokio::fs::write(outside.join("poster.jpg"), b"outside-poster-bytes").await?;
        tokio::fs::remove_dir_all(&movie_dir).await?;
        std::os::unix::fs::symlink(&outside, &movie_dir)?;

        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await;

        assert!(matches!(resolved, Err(ImageError::Forbidden)));
        Ok(())
    }

    #[tokio::test]
    async fn cached_resolution_rejects_an_intermediate_directory_that_became_an_escaping_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let studio_dir = root.join("Studio");
        let movie_dir = studio_dir.join("Nested Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;

        // Move the whole studio directory out of the library root and link it back. The poster and
        // its direct parent keep their inodes; only a directory above the parent became a link.
        let outside = temp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await?;
        tokio::fs::rename(&studio_dir, outside.join("Studio")).await?;
        std::os::unix::fs::symlink(outside.join("Studio"), &studio_dir)?;

        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await;

        assert!(
            matches!(resolved, Err(ImageError::Forbidden)),
            "an intermediate directory that escapes the root must not be served from the cache, got {resolved:?}"
        );
        assert_eq!(
            service.cached_resolution_count(),
            0,
            "the escaping cache entry is dropped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_resolution_rejects_a_poster_replaced_by_an_escaping_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Linked Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;

        let outside = temp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await?;
        let outside_poster = outside.join("poster.jpg");
        tokio::fs::write(&outside_poster, b"outside-poster-bytes").await?;
        tokio::fs::remove_file(&poster).await?;
        std::os::unix::fs::symlink(&outside_poster, &poster)?;

        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await;

        assert!(matches!(resolved, Err(ImageError::Forbidden)));
        Ok(())
    }

    #[tokio::test]
    async fn candidate_paths_outside_every_root_are_rejected()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        tokio::fs::create_dir_all(&root).await?;
        let outside = temp.path().join("outside");
        tokio::fs::create_dir_all(&outside).await?;
        let outside_poster = outside.join("poster.jpg");
        tokio::fs::write(&outside_poster, b"outside").await?;
        let traversing = root.join("..").join("outside").join("poster.jpg");

        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1",
                &traversing,
                &root,
                "tag-1",
            )])
            .await;

        assert!(matches!(resolved, Err(ImageError::Forbidden)));
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_local_path_bypasses_the_cached_resolution()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Replaced Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;
        let replacement = movie_dir.join("poster.png");
        tokio::fs::write(&replacement, b"replacement-bytes").await?;

        let first = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;
        assert_eq!(first.path, poster.canonicalize()?);

        let second = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1",
                &replacement,
                &root,
                "tag-1",
            )])
            .await?
            .ok_or("updated resolution")?;

        assert_eq!(
            second.path,
            replacement.canonicalize()?,
            "a database path change must not be served from the cache"
        );
        assert_eq!(second.content_length, "replacement-bytes".len() as u64);
        assert_eq!(service.path_validation_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_library_root_is_validated_again() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Rerooted Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;

        let other_root = temp.path().join("Other Movies");
        tokio::fs::create_dir_all(&other_root).await?;
        let resolved = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1",
                &poster,
                &other_root,
                "tag-1",
            )])
            .await;

        assert!(
            matches!(resolved, Err(ImageError::Forbidden)),
            "the image is no longer inside the library root the row points at"
        );
        assert_eq!(
            service.path_validation_count(),
            2,
            "a changed library root must not be served from the cache"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_new_content_tag_is_resolved_again() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Retagged Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;
        service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-2",
            )])
            .await?
            .ok_or("retagged resolution")?;

        assert_eq!(
            service.path_validation_count(),
            2,
            "a new content tag has no cached path"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_replaced_file_refreshes_the_etag() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let service = image_service_for_tests(&temp.path().join("config")).await?;
        let root = temp.path().join("Movies");
        let movie_dir = root.join("Rewritten Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let poster = movie_dir.join("poster.jpg");
        tokio::fs::write(&poster, b"poster-bytes").await?;

        let first = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("initial resolution")?;

        tokio::fs::write(&poster, b"poster-bytes-with-a-new-length").await?;
        let second = service
            .resolve_candidates(vec![stored_image_candidate(
                "image-1", &poster, &root, "tag-1",
            )])
            .await?
            .ok_or("rewritten resolution")?;

        assert_eq!(second.content_length, 30);
        assert_ne!(
            second.etag, first.etag,
            "the cached resolution still reports the current file stamp"
        );
        Ok(())
    }

    #[test]
    fn resolution_cache_evicts_beyond_its_capacity() {
        let mut cache = ImageResolutionCache::default();
        assert_eq!(cache.len(), 0);
        for index in 0..IMAGE_RESOLUTION_CACHE_CAPACITY + 3 {
            cache.insert(
                resolution_key(&format!("image-{index}"), "tag"),
                super::ResolvedItemImage {
                    local_path: format!("/media/poster-{index}.jpg"),
                    root_path: "/media".to_owned(),
                    canonical_path: std::path::PathBuf::from(format!("/media/poster-{index}.jpg")),
                    content_type: "image/jpeg",
                    device: 1,
                    inode: index as u64,
                    size: 8,
                    modified: Some((1, 0)),
                },
            );
        }

        assert_eq!(cache.len(), IMAGE_RESOLUTION_CACHE_CAPACITY);
        assert!(cache.get(&resolution_key("image-0", "tag")).is_none());
        assert!(
            cache
                .get(&resolution_key(
                    &format!("image-{}", IMAGE_RESOLUTION_CACHE_CAPACITY + 2),
                    "tag"
                ))
                .is_some()
        );

        // Touching the oldest remaining entry moves it to the MRU head so the next insert evicts
        // the untouched entry after it instead of the hot entry.
        let hot_key = resolution_key("image-3", "tag");
        let cold_key = resolution_key("image-4", "tag");
        assert!(cache.get_touch(&hot_key).is_some());
        cache.insert(
            resolution_key("image-extra", "tag"),
            super::ResolvedItemImage {
                local_path: "/media/poster-extra.jpg".to_owned(),
                root_path: "/media".to_owned(),
                canonical_path: std::path::PathBuf::from("/media/poster-extra.jpg"),
                content_type: "image/jpeg",
                device: 1,
                inode: 99_999,
                size: 8,
                modified: Some((1, 0)),
            },
        );
        assert!(
            cache.get(&hot_key).is_some(),
            "touched LRU entry must survive eviction"
        );
        assert!(
            cache.get(&cold_key).is_none(),
            "untouched LRU tail entry must be evicted"
        );
    }

    #[tokio::test]
    async fn series_without_season_folder_does_not_report_path_outside_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = ImageWriteService::new_with_config_dir(database, config.config_dir)?;
        let root = temp.path().join("Shows");
        let show_dir = root.join("Flat Show (2025)");
        tokio::fs::create_dir_all(&show_dir).await?;
        tokio::fs::write(
            show_dir.join("Flat.Show.S01E01.strm"),
            b"http://example.invalid\n",
        )
        .await?;
        tokio::fs::write(show_dir.join("poster.jpg"), b"poster-bytes").await?;
        tokio::fs::write(root.join("Stray.S01E01.strm"), b"http://example.invalid\n").await?;

        let flat_context = crate::storage::StoredMediaWritebackContext {
            item_type: "SERIES".to_owned(),
            source: Some(crate::storage::StoredMediaSourcePath {
                source_id: "src-flat".to_owned(),
                item_id: "ep-flat".to_owned(),
                probe_status: "DONE".to_owned(),
                root_path: root.to_string_lossy().into_owned(),
                relative_path: "Flat Show (2025)/Flat.Show.S01E01.strm".to_owned(),
            }),
        };
        let found = service
            .local_image_types_with_indexed_images_and_context(
                "series-flat",
                &["POSTER"],
                false,
                &[],
                &flat_context,
            )
            .await?;
        assert!(found.contains("POSTER"));

        let root_level_context = crate::storage::StoredMediaWritebackContext {
            item_type: "SERIES".to_owned(),
            source: Some(crate::storage::StoredMediaSourcePath {
                source_id: "src-root".to_owned(),
                item_id: "ep-root".to_owned(),
                probe_status: "DONE".to_owned(),
                root_path: root.to_string_lossy().into_owned(),
                relative_path: "Stray.S01E01.strm".to_owned(),
            }),
        };
        let root_found = service
            .local_image_types_with_indexed_images_and_context(
                "series-root",
                &["POSTER"],
                false,
                &[],
                &root_level_context,
            )
            .await?;
        assert!(root_found.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn local_image_probes_skip_missing_source_and_root_series_without_item_not_found()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{
                libraries::LibraryService, metadata_paths::library_item_directory,
                scanner::LibraryScanner,
            },
            library::LibraryKind,
        };

        let temp = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        };
        let shows_root = temp.path().join("Shows");
        let movies_root = temp.path().join("Movies");
        let movie_dir = movies_root.join("Missing Source Movie (2020)");
        tokio::fs::create_dir_all(&shows_root).await?;
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            shows_root.join("Stray.S01E01.strm"),
            b"http://example.invalid/stray\n",
        )
        .await?;
        tokio::fs::write(movie_dir.join("Missing.Source.2020.mkv"), b"movie").await?;

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let shows_lib = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(shows_lib.id, shows_root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(shows_lib.id)
            .await?;
        let series_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'SERIES' LIMIT 1",
        )
        .bind(shows_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;

        let movies_lib = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(movies_lib.id, movies_root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(movies_lib.id)
            .await?;
        let movie_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
        )
        .bind(movies_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE filesystem_entries
             SET is_missing = 1
             WHERE id IN (SELECT filesystem_entry_id FROM media_sources WHERE item_id = ?)",
        )
        .bind(&movie_id)
        .execute(database.pool())
        .await?;

        let address = spawn_image_stub("image/png", TEST_PNG_1X1).await;
        let service = ImageWriteService::with_config_and_config_dir(
            database.clone(),
            ImageDownloadConfig {
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
                ..ImageDownloadConfig::default()
            },
            config.config_dir.clone(),
        )?;

        assert!(!service.has_local_writeback_directory(&series_id).await?);
        assert!(!service.has_local_writeback_directory(&movie_id).await?);
        assert!(
            service
                .local_image_types(&series_id, &["POSTER", "FANART"])
                .await?
                .is_empty()
        );
        assert!(!service.has_local_image(&series_id, "POSTER").await?);
        assert!(
            service
                .local_image_types(&movie_id, &["POSTER", "FANART"])
                .await?
                .is_empty()
        );
        assert!(!service.has_local_image(&movie_id, "POSTER").await?);

        let managed_dir = library_item_directory(&config.config_dir, &movie_id)?;
        tokio::fs::create_dir_all(&managed_dir).await?;
        tokio::fs::write(managed_dir.join("poster.png"), TEST_PNG_1X1).await?;
        assert!(
            service
                .local_image_types(&movie_id, &["POSTER", "FANART"])
                .await?
                .contains("POSTER")
        );
        assert!(service.has_local_image(&movie_id, "POSTER").await?);

        assert!(matches!(
            service
                .download_item_image(&movie_id, "poster", &format!("http://{address}/poster"))
                .await,
            Err(ImageWriteError::ItemNotFound)
        ));
        assert!(matches!(
            service.delete_item_image(&movie_id, "missing-image").await,
            Err(ImageWriteError::ItemNotFound)
        ));
        database.close().await;
        Ok(())
    }
}
