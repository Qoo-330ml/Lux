//! Bounded, in-process request metrics grouped by route template.
//!
//! The administrator performance endpoint reads this snapshot to answer "which route is slow"
//! without storing request paths, query strings, identifiers, or user details. Samples and route
//! keys are both capped so a hostile or misconfigured client cannot grow the process memory.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

/// Number of duration samples kept per route for percentile estimates.
const SAMPLE_CAPACITY: usize = 512;
/// Number of distinct route templates tracked before folding into the overflow bucket.
const MAX_ROUTES: usize = 256;
/// Longest route template kept verbatim; longer values are folded into the overflow bucket.
const MAX_ROUTE_LENGTH: usize = 200;
const OVERFLOW_METHOD: &str = "OTHER";
const OVERFLOW_ROUTE: &str = "other";

#[derive(Clone, Default)]
pub(crate) struct RequestMetrics {
    inner: Arc<Mutex<MetricsState>>,
}

#[derive(Default)]
struct MetricsState {
    started_at: Option<u64>,
    total_requests: u64,
    tracked_routes: usize,
    routes: HashMap<String, HashMap<String, RouteMetrics>>,
}

#[derive(Default)]
struct RouteMetrics {
    requests: u64,
    errors: u64,
    max_us: u64,
    last_seen_at: Option<u64>,
    // Timestamps let the background scheduler ask "is the foreground slow *now*" without changing
    // the administrator snapshot, which keeps its own, time-agnostic view of the same samples.
    samples: VecDeque<RouteSample>,
}

struct RouteSample {
    recorded_at: Instant,
    micros: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestMetricsSnapshot {
    pub started_at: Option<u64>,
    pub generated_at: u64,
    pub total_requests: u64,
    pub tracked_routes: usize,
    pub routes: Vec<RouteSnapshot>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteSnapshot {
    pub method: String,
    pub route: String,
    pub requests: u64,
    pub errors: u64,
    pub p50_ms: f64,
    pub p90_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub avg_ms: f64,
    pub max_ms: f64,
    pub last_seen_seconds_ago: u64,
}

impl RequestMetrics {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records one completed request. `status >= 500` counts as an error; 4xx is expected traffic.
    pub(crate) fn record(&self, method: &str, route: &str, status: u16, duration: Duration) {
        let now = unix_now();
        let recorded_at = Instant::now();
        let mut method_buf = [0_u8; 16];
        let method_str = normalize_method_str(method, &mut method_buf);
        let route_str = normalize_route_str(route);
        let duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);

        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.started_at.get_or_insert(now);
        state.total_requests = state.total_requests.saturating_add(1);

        if let Some(metrics) = state
            .routes
            .get_mut(method_str)
            .and_then(|by_route| by_route.get_mut(route_str))
        {
            record_sample(metrics, status, duration_us, now, recorded_at);
            return;
        }

        let (target_method, target_route) = if state.tracked_routes >= MAX_ROUTES {
            (OVERFLOW_METHOD, OVERFLOW_ROUTE)
        } else {
            (method_str, route_str)
        };

        if let Some(metrics) = state
            .routes
            .get_mut(target_method)
            .and_then(|by_route| by_route.get_mut(target_route))
        {
            record_sample(metrics, status, duration_us, now, recorded_at);
            return;
        }

        state.tracked_routes = state.tracked_routes.saturating_add(1);
        if let Some(by_route) = state.routes.get_mut(target_method) {
            let metrics = by_route.entry(target_route.to_owned()).or_default();
            record_sample(metrics, status, duration_us, now, recorded_at);
            return;
        }
        let metrics = state
            .routes
            .entry(target_method.to_owned())
            .or_default()
            .entry(target_route.to_owned())
            .or_default();
        record_sample(metrics, status, duration_us, now, recorded_at);
    }

    /// p95 latency (microseconds) across every retained sample of the matching routes.
    ///
    /// This is the time-agnostic view: it keeps answering with the burst long after recovery, which
    /// is why the background scheduler uses `route_p95_recent_us` instead. Tests use it
    /// as the reference view of the per-route buffer.
    #[cfg(test)]
    pub(crate) fn route_p95_us(&self, route_needle: &str) -> Option<u64> {
        let mut samples = {
            let state = self.inner.lock().ok()?;
            let mut samples: Vec<u64> = Vec::new();
            for by_route in state.routes.values() {
                for (route, metrics) in by_route {
                    if !route.contains(route_needle) {
                        continue;
                    }
                    samples.extend(metrics.samples.iter().map(|sample| sample.micros));
                }
            }
            samples
        };
        nearest_rank_p95(&mut samples)
    }

    /// p95 latency (microseconds) over the samples recorded within the last `window`.
    ///
    /// The retained window is counted in samples, not seconds, so a burst of slow requests would
    /// otherwise keep the signal high for minutes on a quiet server. Background feedback uses this
    /// form: it answers "is the foreground slow now" and stops applying pressure once the window
    /// has moved past the burst.
    pub(crate) fn route_p95_recent_us(&self, route_needle: &str, window: Duration) -> Option<u64> {
        let now = Instant::now();
        let mut samples = {
            let state = self.inner.lock().ok()?;
            let mut samples: Vec<u64> = Vec::new();
            for by_route in state.routes.values() {
                for (route, metrics) in by_route {
                    if !route.contains(route_needle) {
                        continue;
                    }
                    samples.extend(
                        metrics
                            .samples
                            .iter()
                            .filter(|sample| {
                                now.saturating_duration_since(sample.recorded_at) < window
                            })
                            .map(|sample| sample.micros),
                    );
                }
            }
            samples
        };
        nearest_rank_p95(&mut samples)
    }

    pub(crate) fn snapshot(&self) -> RequestMetricsSnapshot {
        let now = unix_now();
        let (started_at, total_requests, raw_routes) = {
            let Ok(state) = self.inner.lock() else {
                return RequestMetricsSnapshot {
                    started_at: None,
                    generated_at: now,
                    total_requests: 0,
                    tracked_routes: 0,
                    routes: Vec::new(),
                };
            };
            let mut raw_routes = Vec::with_capacity(state.tracked_routes);
            for (method, by_route) in &state.routes {
                for (route, metrics) in by_route {
                    raw_routes.push(RawRouteSnapshot {
                        method: method.clone(),
                        route: route.clone(),
                        requests: metrics.requests,
                        errors: metrics.errors,
                        max_us: metrics.max_us,
                        last_seen_at: metrics.last_seen_at,
                        samples: metrics.samples.iter().map(|sample| sample.micros).collect(),
                    });
                }
            }
            (state.started_at, state.total_requests, raw_routes)
        };
        let mut routes = raw_routes
            .into_iter()
            .map(|raw| route_snapshot(raw, now))
            .collect::<Vec<_>>();
        routes.sort_by(|left, right| {
            right
                .requests
                .cmp(&left.requests)
                .then_with(|| left.route.cmp(&right.route))
                .then_with(|| left.method.cmp(&right.method))
        });
        RequestMetricsSnapshot {
            started_at,
            generated_at: now,
            total_requests,
            tracked_routes: routes.len(),
            routes,
        }
    }
}

struct RawRouteSnapshot {
    method: String,
    route: String,
    requests: u64,
    errors: u64,
    max_us: u64,
    last_seen_at: Option<u64>,
    samples: Vec<u64>,
}

fn record_sample(
    metrics: &mut RouteMetrics,
    status: u16,
    duration_us: u64,
    now: u64,
    recorded_at: Instant,
) {
    metrics.requests = metrics.requests.saturating_add(1);
    if status >= 500 {
        metrics.errors = metrics.errors.saturating_add(1);
    }
    metrics.max_us = metrics.max_us.max(duration_us);
    metrics.last_seen_at = Some(now);
    if metrics.samples.len() == SAMPLE_CAPACITY {
        metrics.samples.pop_front();
    }
    metrics.samples.push_back(RouteSample {
        recorded_at,
        micros: duration_us,
    });
}

fn route_snapshot(mut raw: RawRouteSnapshot, now: u64) -> RouteSnapshot {
    raw.samples.sort_unstable();
    let avg_ms = if raw.samples.is_empty() {
        0.0
    } else {
        let total = raw
            .samples
            .iter()
            .fold(0_u128, |total, value| total + u128::from(*value));
        total as f64 / raw.samples.len() as f64 / 1000.0
    };
    RouteSnapshot {
        method: raw.method,
        route: raw.route,
        requests: raw.requests,
        errors: raw.errors,
        p50_ms: percentile_ms(&raw.samples, 50),
        p90_ms: percentile_ms(&raw.samples, 90),
        p95_ms: percentile_ms(&raw.samples, 95),
        p99_ms: percentile_ms(&raw.samples, 99),
        avg_ms,
        max_ms: raw.max_us as f64 / 1000.0,
        last_seen_seconds_ago: raw
            .last_seen_at
            .map_or(0, |last_seen| now.saturating_sub(last_seen)),
    }
}

/// Nearest-rank p95 over an unordered sample list, or `None` when it is empty.
fn nearest_rank_p95(samples: &mut [u64]) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let index = samples
        .len()
        .saturating_mul(95)
        .div_ceil(100)
        .saturating_sub(1)
        .min(samples.len() - 1);
    Some(samples[index])
}

/// Nearest-rank percentile over an ascending sample list.
fn percentile_ms(sorted_us: &[u64], percentile: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let numerator = percentile.clamp(1, 100) * sorted_us.len();
    let rank = numerator.div_ceil(100).max(1).min(sorted_us.len());
    sorted_us[rank - 1] as f64 / 1000.0
}

fn normalize_method_str<'a>(method: &str, buf: &'a mut [u8; 16]) -> &'a str {
    if method.is_empty() || method.len() > 16 {
        return OVERFLOW_METHOD;
    }
    let bytes = method.as_bytes();
    for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
        *dst = src.to_ascii_uppercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).unwrap_or(OVERFLOW_METHOD)
}

fn normalize_route_str(route: &str) -> &str {
    if route.is_empty() || route.len() > MAX_ROUTE_LENGTH {
        OVERFLOW_ROUTE
    } else {
        route
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_ms(metrics: &RequestMetrics, route: &str, ms: u64) {
        metrics.record("GET", route, 200, Duration::from_millis(ms));
    }

    #[test]
    fn route_p95_us_reports_only_matching_routes() {
        let metrics = RequestMetrics::new();
        assert_eq!(metrics.route_p95_us("/api/v1/home"), None);
        for value in 1..=100 {
            record_ms(&metrics, "/api/v1/home", value);
        }
        record_ms(&metrics, "/api/v1/libraries/:id/items", 900);
        let p95 = metrics
            .route_p95_us("/api/v1/home")
            .expect("home samples are recorded");
        assert_eq!(p95, 95_000, "p95 over the home samples only");
        assert_eq!(metrics.route_p95_us("/api/v1/unknown"), None);
    }

    #[test]
    fn recent_p95_forgets_samples_outside_the_window() {
        let metrics = RequestMetrics::new();
        for _ in 0..20 {
            record_ms(&metrics, "/api/v1/home", 400);
        }
        std::thread::sleep(Duration::from_millis(250));
        for _ in 0..100 {
            record_ms(&metrics, "/api/v1/home", 5);
        }
        // The retained-sample view still sees the burst; the time window does not.
        assert_eq!(metrics.route_p95_us("/api/v1/home"), Some(400_000));
        assert_eq!(
            metrics.route_p95_recent_us("/api/v1/home", Duration::from_millis(200)),
            Some(5_000)
        );
        assert_eq!(
            metrics.route_p95_recent_us("/api/v1/home", Duration::from_secs(30)),
            Some(400_000)
        );
        assert_eq!(
            metrics.route_p95_recent_us("/api/v1/unknown", Duration::from_secs(30)),
            None
        );
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let metrics = RequestMetrics::new();
        for value in 1..=100 {
            record_ms(&metrics, "/api/v1/home", value);
        }
        let snapshot = metrics.snapshot();
        let route = &snapshot.routes[0];
        assert_eq!(route.requests, 100);
        assert!((route.p50_ms - 50.0).abs() < f64::EPSILON);
        assert!((route.p90_ms - 90.0).abs() < f64::EPSILON);
        assert!((route.p95_ms - 95.0).abs() < f64::EPSILON);
        assert!((route.p99_ms - 99.0).abs() < f64::EPSILON);
        assert!((route.max_ms - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn sampled_average_covers_only_the_retained_window() {
        let metrics = RequestMetrics::new();
        for value in 1..=600 {
            record_ms(&metrics, "/api/v1/home", value);
        }
        let snapshot = metrics.snapshot();
        let route = &snapshot.routes[0];
        assert_eq!(route.requests, 600);
        // Retained window is the last 512 samples: 89..=600, average 344.5.
        assert!((route.avg_ms - 344.5).abs() < 0.001);
    }

    #[test]
    fn route_capacity_folds_into_overflow_bucket() {
        let metrics = RequestMetrics::new();
        for index in 0..(MAX_ROUTES + 20) {
            record_ms(&metrics, &format!("/api/v1/test/{index}"), 1);
        }
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.total_requests, (MAX_ROUTES + 20) as u64);
        assert!(snapshot.tracked_routes <= MAX_ROUTES + 1);
        let overflow = snapshot
            .routes
            .iter()
            .find(|route| route.route == OVERFLOW_ROUTE)
            .expect("overflow bucket");
        assert!(overflow.requests > 0);
    }

    #[test]
    fn only_server_errors_count_as_errors() {
        let metrics = RequestMetrics::new();
        metrics.record(
            "GET",
            "/api/v1/items/{item_id}",
            404,
            Duration::from_millis(2),
        );
        metrics.record(
            "GET",
            "/api/v1/items/{item_id}",
            500,
            Duration::from_millis(3),
        );
        let snapshot = metrics.snapshot();
        let route = &snapshot.routes[0];
        assert_eq!(route.requests, 2);
        assert_eq!(route.errors, 1);
    }

    #[test]
    fn oversized_route_templates_are_folded() {
        let metrics = RequestMetrics::new();
        let oversized = "x".repeat(MAX_ROUTE_LENGTH + 1);
        metrics.record("GET", &oversized, 200, Duration::from_millis(1));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.routes[0].route, OVERFLOW_ROUTE);
    }

    #[test]
    fn snapshot_serializes_with_camel_case_fields() {
        let metrics = RequestMetrics::new();
        record_ms(&metrics, "/api/v1/home", 4);
        let value = serde_json::to_value(metrics.snapshot()).expect("snapshot JSON");
        assert!(value.get("totalRequests").is_some());
        assert!(value["routes"].is_array());
        assert!(value["routes"][0].get("p95Ms").is_some());
    }

    #[test]
    fn method_normalization_folds_case_without_creating_duplicate_routes() {
        let metrics = RequestMetrics::new();
        metrics.record("get", "/api/v1/home", 200, Duration::from_millis(2));
        metrics.record("GET", "/api/v1/home", 200, Duration::from_millis(4));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.tracked_routes, 1);
        assert_eq!(snapshot.routes[0].method, "GET");
        assert_eq!(snapshot.routes[0].requests, 2);
    }
}
