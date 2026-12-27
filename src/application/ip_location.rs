use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use crate::{
    application::{
        hexgate::EmbeddedHexgateHandle, plugin_protocol::IpLocationRpcResult,
        plugins::PluginService,
    },
    network::{canonical_ip, is_public_address},
};

pub const SUCCESS_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const FAILURE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_CACHE_ENTRIES: usize = 512;
const MAX_IN_FLIGHT: usize = 8;
const CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
const CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IpLocation {
    pub ip: String,
    pub country: Option<String>,
    pub province: Option<String>,
    pub city: Option<String>,
    pub district: Option<String>,
    pub street: Option<String>,
    pub isp: Option<String>,
    pub latitude: Option<String>,
    pub longitude: Option<String>,
}

impl IpLocation {
    pub fn formatted_location(&self) -> Option<String> {
        let parts = [&self.country, &self.province, &self.city]
            .into_iter()
            .filter_map(Option::as_deref)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum IpLocationError {
    InvalidIp,
    LookupFailed,
}

impl_display_error! {
    IpLocationError {
        Self::InvalidIp => "ip location input is invalid";
        Self::LookupFailed => "ip location lookup failed";
    }
}

#[derive(Clone)]
pub struct IpLocationService {
    plugins: Option<PluginService>,
    hexgate: Arc<RwLock<Option<EmbeddedHexgateHandle>>>,
    cache: Arc<Mutex<CacheState>>,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<IpAddr, CacheEntry>,
    in_flight_ips: HashSet<IpAddr>,
    in_flight: usize,
    consecutive_failures: u32,
    circuit_open_until: Option<Instant>,
}

struct CacheEntry {
    value: Option<IpLocation>,
    inserted_at: Instant,
    expires_at: Instant,
}

struct InFlightGuard {
    cache: Arc<Mutex<CacheState>>,
    ip: IpAddr,
    armed: bool,
}

impl InFlightGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut state) = self.cache.lock()
            && state.in_flight_ips.remove(&self.ip)
        {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
    }
}

impl IpLocationService {
    pub fn new(plugins: PluginService) -> Self {
        Self {
            plugins: Some(plugins),
            hexgate: Arc::new(RwLock::new(None)),
            cache: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    pub(crate) fn set_hexgate(&self, hexgate: Option<EmbeddedHexgateHandle>) {
        if let Ok(mut guard) = self.hexgate.write() {
            *guard = hexgate;
        }
    }

    pub fn cached_or_schedule(&self, raw_ip: &str) -> Option<IpLocation> {
        let ip = canonical_ip(raw_ip.trim().parse::<IpAddr>().ok()?);
        if !is_public_address(ip) {
            return None;
        }

        let should_schedule = {
            let mut state = self.cache.lock().ok()?;
            let now = Instant::now();
            if let Some(entry) = state.entries.get(&ip) {
                if entry.expires_at > now {
                    return entry.value.clone();
                }
            }
            state.entries.remove(&ip);
            if state.circuit_open_until.is_some_and(|until| until > now) {
                return None;
            }
            if state.in_flight_ips.contains(&ip) || state.in_flight >= MAX_IN_FLIGHT {
                false
            } else {
                state.in_flight_ips.insert(ip);
                state.in_flight += 1;
                true
            }
        };

        if should_schedule {
            let worker = self.clone();
            tokio::spawn(async move {
                let mut guard = InFlightGuard {
                    cache: Arc::clone(&worker.cache),
                    ip,
                    armed: true,
                };
                let result = worker.lookup(ip).await;
                worker.store_result(ip, result);
                guard.disarm();
            });
        }
        None
    }

    async fn lookup(&self, ip: IpAddr) -> Result<IpLocation, IpLocationError> {
        // Phase 5 (ADR-056): Prefer Hexgate's in-process offline IP location service when
        // embedded, falling back to Lux's external IP location plugin if unavailable or empty.
        let hexgate = self.hexgate.read().ok().and_then(|guard| guard.clone());
        if let Some(handle) = hexgate {
            let ip_str = ip.to_string();
            if let Ok(info) = handle
                .state()
                .services
                .iplocation
                .lookup_info(&ip_str)
                .await
                && let Some(location) = ip_location_from_hexgate(&ip_str, info)
            {
                return Ok(location);
            }
        }
        let plugins = self.plugins.as_ref().ok_or(IpLocationError::LookupFailed)?;
        let result = plugins
            .lookup_ip_location(ip)
            .await
            .map_err(|_| IpLocationError::LookupFailed)?;
        Ok(ip_location_from_rpc(result))
    }

    fn store_result(&self, ip: IpAddr, result: Result<IpLocation, IpLocationError>) {
        let now = Instant::now();
        let value = result.ok();
        let expires_at = now
            + if value.is_some() {
                SUCCESS_CACHE_TTL
            } else {
                FAILURE_CACHE_TTL
            };
        let Ok(mut state) = self.cache.lock() else {
            return;
        };
        if state.in_flight_ips.remove(&ip) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        if value.is_some() {
            state.consecutive_failures = 0;
            state.circuit_open_until = None;
        } else {
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            if state.consecutive_failures >= CIRCUIT_BREAKER_THRESHOLD {
                state.circuit_open_until = Some(now + CIRCUIT_BREAKER_COOLDOWN);
                state.consecutive_failures = 0;
            }
        }
        if state.entries.len() >= MAX_CACHE_ENTRIES && !state.entries.contains_key(&ip) {
            state.entries.retain(|_, entry| entry.expires_at > now);
            if state.entries.len() >= MAX_CACHE_ENTRIES
                && let Some(oldest) = state
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.inserted_at)
                    .map(|(oldest_ip, _)| *oldest_ip)
            {
                state.entries.remove(&oldest);
            }
        }
        state.entries.insert(
            ip,
            CacheEntry {
                value,
                inserted_at: now,
                expires_at,
            },
        );
    }

    #[cfg(test)]
    fn new_for_test() -> Self {
        Self {
            plugins: None,
            hexgate: Arc::new(RwLock::new(None)),
            cache: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    #[cfg(test)]
    fn store_result_for_test(&self, raw_ip: &str, result: Result<IpLocation, IpLocationError>) {
        if let Ok(ip) = raw_ip.parse::<IpAddr>() {
            self.store_result(ip, result);
        }
    }
}

fn ip_location_from_rpc(result: IpLocationRpcResult) -> IpLocation {
    IpLocation {
        ip: result.ip,
        country: result.country,
        province: result.province,
        city: result.city,
        district: result.district,
        street: result.street,
        isp: result.isp,
        latitude: result.latitude,
        longitude: result.longitude,
    }
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "未知位置" || trimmed == "0" {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn ip_location_from_hexgate(
    ip: &str,
    info: hexgate_server::hexgate_services::IpLocationInfo,
) -> Option<IpLocation> {
    let parsed = info.to_ip_location();
    let country = non_empty_trimmed(&parsed.country);
    let province = non_empty_trimmed(&parsed.region);
    let city = non_empty_trimmed(&parsed.city);
    let district = non_empty_trimmed(&info.district);
    let street = non_empty_trimmed(&info.street);
    let isp = non_empty_trimmed(&info.isp);
    if country.is_none()
        && province.is_none()
        && city.is_none()
        && district.is_none()
        && isp.is_none()
    {
        return None;
    }
    Some(IpLocation {
        ip: ip.to_owned(),
        country,
        province,
        city,
        district,
        street,
        isp,
        latitude: info.latitude.map(|v| v.to_string()),
        longitude: info.longitude.map(|v| v.to_string()),
    })
}

pub fn is_public_lookup_address(raw_ip: &str) -> bool {
    raw_ip.trim().parse::<IpAddr>().is_ok_and(is_public_address)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{IpLocationService, SUCCESS_CACHE_TTL, is_public_lookup_address};

    #[test]
    fn only_public_addresses_are_eligible_for_lookup() {
        assert!(is_public_lookup_address("8.8.8.8"));
        assert!(is_public_lookup_address("2001:4860:4860::8888"));
        assert!(!is_public_lookup_address("127.0.0.1"));
        assert!(!is_public_lookup_address("192.168.1.20"));
        assert!(!is_public_lookup_address("fc00::1"));
        assert!(!is_public_lookup_address("not-an-ip"));
    }

    #[test]
    fn cached_success_is_returned_without_a_second_lookup_for_24_hours() {
        let service = IpLocationService::new_for_test();
        let result = super::IpLocation {
            ip: "8.8.8.8".to_owned(),
            country: Some("美国".to_owned()),
            province: Some("加利福尼亚州".to_owned()),
            city: Some("山景城".to_owned()),
            district: None,
            street: None,
            isp: Some("Google".to_owned()),
            latitude: None,
            longitude: None,
        };

        service.store_result_for_test("8.8.8.8", Ok(result.clone()));

        assert_eq!(service.cached_or_schedule("8.8.8.8"), Some(result));
        assert_eq!(SUCCESS_CACHE_TTL, Duration::from_secs(24 * 60 * 60));
    }

    #[test]
    fn does_not_schedule_the_same_ip_twice_while_the_first_lookup_is_running() {
        let service = IpLocationService::new_for_test();
        let ip = "8.8.8.8".parse().expect("valid IP");
        {
            let mut state = service.cache.lock().expect("cache should not be poisoned");
            state.in_flight = 1;
            state.in_flight_ips.insert(ip);
        }

        assert_eq!(service.cached_or_schedule("8.8.8.8"), None);
        assert_eq!(
            service
                .cache
                .lock()
                .expect("cache should not be poisoned")
                .in_flight,
            1
        );
    }
}
