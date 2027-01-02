use std::{
    borrow::Cow,
    collections::VecDeque,
    env, fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

use reqwest::{Client, ClientBuilder, Proxy, Url};

pub const PROXY_URL_ENV: &str = "LUX_PROXY_URL";
const MAX_IP_CIDR_TEXT_BYTES: usize = 256;

/// Bounded LRU cache of DNS-pinned `reqwest::Client` instances keyed by checked connection target.
///
/// Reuses TLS/TCP pools for repeated requests to the same validated address set while bounding
/// memory and preventing stale clients from matching a rebound DNS answer.
pub(crate) struct PinnedClientCache<K> {
    capacity: usize,
    entries: VecDeque<(K, Client)>,
}

impl<K: Eq> PinnedClientCache<K> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::new(),
        }
    }

    pub(crate) fn get(&mut self, key: &K) -> Option<Client> {
        let index = self.entries.iter().position(|(cached, _)| cached == key)?;
        let entry = self.entries.remove(index)?;
        let client = entry.1.clone();
        self.entries.push_front(entry);
        Some(client)
    }

    pub(crate) fn insert(&mut self, key: K, client: Client) {
        if let Some(index) = self.entries.iter().position(|(cached, _)| *cached == key) {
            self.entries.remove(index);
        }
        while self.entries.len() >= self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front((key, client));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IpCidrParseError {
    Empty,
    TooLong,
    ControlCharacter,
    InvalidIpAddress,
    InvalidPrefix,
    PrefixOutOfRange,
}

impl_display_error! {
    IpCidrParseError {
        Self::Empty => "IP/CIDR value must not be empty";
        Self::TooLong => "IP/CIDR value exceeds 256 bytes";
        Self::ControlCharacter => "IP/CIDR value contains a control character";
        Self::InvalidIpAddress => "value must be an IPv4 or IPv6 address";
        Self::InvalidPrefix => "value contains an invalid network prefix";
        Self::PrefixOutOfRange => "network prefix is outside the address family range";
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IpCidr {
    network: IpAddr,
    prefix: u8,
}

impl IpCidr {
    pub(crate) fn parse(value: &str) -> Result<Self, IpCidrParseError> {
        if value.len() > MAX_IP_CIDR_TEXT_BYTES {
            return Err(IpCidrParseError::TooLong);
        }
        if value.chars().any(char::is_control) {
            return Err(IpCidrParseError::ControlCharacter);
        }
        let value = value.trim();
        if value.is_empty() {
            return Err(IpCidrParseError::Empty);
        }
        let (address_text, prefix_text) = match value.split_once('/') {
            Some((address_text, prefix_text)) if !prefix_text.contains('/') => {
                (address_text, Some(prefix_text))
            }
            Some(_) => return Err(IpCidrParseError::InvalidPrefix),
            None => (value, None),
        };
        let address =
            IpAddr::from_str(address_text).map_err(|_| IpCidrParseError::InvalidIpAddress)?;
        let max_prefix = match address {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix_text {
            Some(prefix_text)
                if !prefix_text.is_empty()
                    && prefix_text.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                prefix_text
                    .parse::<u8>()
                    .map_err(|_| IpCidrParseError::PrefixOutOfRange)?
            }
            Some(_) => return Err(IpCidrParseError::InvalidPrefix),
            None => max_prefix,
        };
        if prefix > max_prefix {
            return Err(IpCidrParseError::PrefixOutOfRange);
        }

        let (address, prefix) = match address {
            IpAddr::V6(v6) if prefix >= 96 => match v6.to_ipv4_mapped() {
                Some(v4) => (IpAddr::V4(v4), prefix - 96),
                None => (IpAddr::V6(v6), prefix),
            },
            other => (other, prefix),
        };

        Ok(Self {
            network: network_address(address, prefix),
            prefix,
        })
    }

    pub(crate) fn contains(self, address: IpAddr) -> bool {
        let address = normalize_mapped_ipv4(address);
        matches!(
            (self.network, address),
            (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_))
        ) && network_address(address, self.prefix) == self.network
    }
}

impl fmt::Display for IpCidr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.network, self.prefix)
    }
}

/// Loopback or private-LAN address, used to keep pre-setup management endpoints local
/// and to classify local vs remote requests.
pub(crate) fn is_private_or_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            address.is_private() || address.is_loopback() || address.is_link_local()
        }
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_private_or_loopback(IpAddr::V4(mapped));
            }
            address.is_loopback() || address.is_unique_local() || address.is_unicast_link_local()
        }
    }
}

pub(crate) fn normalize_mapped_ipv4(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(address) => address
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(address)),
        address => address,
    }
}

fn network_address(address: IpAddr, prefix: u8) -> IpAddr {
    match address {
        IpAddr::V4(address) => {
            let address = u32::from(address);
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            IpAddr::V4((address & mask).into())
        }
        IpAddr::V6(address) => {
            let address = u128::from(address);
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix))
            };
            IpAddr::V6((address & mask).into())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkProxyError {
    InvalidUrl,
}

impl_display_error! {
    NetworkProxyError {
        Self::InvalidUrl => "network proxy URL must use http, https, socks4, socks4a, socks5, or socks5h";
    }
}

pub fn proxy_url_from_env() -> Result<Option<String>, NetworkProxyError> {
    match env::var(PROXY_URL_ENV) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => normalize_proxy_url(&value).map(Some),
        Err(_) => Ok(None),
    }
}

pub fn client_builder_from_env() -> Result<ClientBuilder, NetworkProxyError> {
    apply_proxy(Client::builder(), proxy_url_from_env()?.as_deref())
}

pub fn client_builder_from_env_or(
    proxy_url: Option<&str>,
) -> Result<ClientBuilder, NetworkProxyError> {
    match proxy_url {
        Some(proxy_url) => apply_proxy(Client::builder(), Some(proxy_url)),
        None => client_builder_from_env(),
    }
}

pub fn normalize_proxy_url(value: &str) -> Result<String, NetworkProxyError> {
    let value = value.trim();
    let url = Url::parse(value).map_err(|_| NetworkProxyError::InvalidUrl)?;
    if value.len() > 4096
        || !matches!(
            url.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        )
        || url.host_str().is_none()
    {
        return Err(NetworkProxyError::InvalidUrl);
    }
    Ok(value.to_owned())
}

pub fn redact_proxy_url(value: &str) -> Result<String, NetworkProxyError> {
    let value = normalize_proxy_url(value)?;
    let mut url = Url::parse(&value).map_err(|_| NetworkProxyError::InvalidUrl)?;
    url.set_username("")
        .map_err(|_| NetworkProxyError::InvalidUrl)?;
    url.set_password(None)
        .map_err(|_| NetworkProxyError::InvalidUrl)?;
    Ok(url.to_string())
}

pub fn proxy_url_has_credentials(value: &str) -> Result<bool, NetworkProxyError> {
    let value = normalize_proxy_url(value)?;
    let url = Url::parse(&value).map_err(|_| NetworkProxyError::InvalidUrl)?;
    Ok(!url.username().is_empty() || url.password().is_some())
}

pub fn apply_proxy(
    builder: ClientBuilder,
    proxy_url: Option<&str>,
) -> Result<ClientBuilder, NetworkProxyError> {
    let Some(proxy_url) = proxy_url.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(builder);
    };
    let proxy_url = normalize_proxy_url(proxy_url)?;
    let proxy = Proxy::all(proxy_url)
        .map_err(|_| NetworkProxyError::InvalidUrl)?
        .no_proxy(reqwest::NoProxy::from_env());
    Ok(builder.proxy(proxy))
}

#[derive(Clone, Debug, Default)]
pub struct RemoteAccessPolicy;

impl RemoteAccessPolicy {
    /// Whether a request is a remote request, given the address the trusted access-IP resolver
    /// produced for it.
    ///
    /// `client_ip` must already be the resolver's answer: the connection peer from the server
    /// middleware, with the forwarded chain applied only when that peer is an explicitly trusted
    /// proxy. Raw `X-Forwarded-For` values never reach this decision, so callers must not parse a
    /// forwarded header themselves and pass the result here.
    ///
    /// `None` means the process served the request without a network peer (in-process handler
    /// tests); the TCP server always attaches `x-lux-peer-ip`, so an absent address is local.
    pub fn is_remote_address(&self, client_ip: Option<IpAddr>) -> bool {
        client_ip.is_some_and(|address| self.is_remote_ip(address))
    }

    /// Whether one resolved client address lies outside the local network.
    ///
    /// The local set matches [`is_private_or_loopback`]:
    /// loopback, RFC 1918, IPv4 link-local, IPv6 unique-local and link-local, and the IPv4-mapped
    /// forms of those. Everything else - including public addresses and the Tailscale/CGNAT
    /// `100.64.0.0/10` range - is remote.
    pub fn is_remote_ip(&self, client_ip: IpAddr) -> bool {
        !is_private_or_loopback(client_ip)
    }

    pub fn reported_client_ip(
        &self,
        peer: Option<&str>,
        forwarded_for: Option<&str>,
        real_ip: Option<&str>,
        forwarded: Option<&str>,
    ) -> Option<IpAddr> {
        peer.and_then(|value| value.parse::<IpAddr>().ok())?;
        forwarded_for
            .and_then(first_forwarded_ip)
            .or_else(|| real_ip.and_then(|value| value.trim().parse().ok()))
            .or_else(|| forwarded.and_then(first_standard_forwarded_ip))
    }

    pub fn is_secure_request(&self, _peer: Option<&str>, forwarded_proto: Option<&str>) -> bool {
        forwarded_proto
            .and_then(first_forwarded_proto)
            .is_some_and(|value| value.eq_ignore_ascii_case("https"))
    }
}

fn first_forwarded_ip(value: &str) -> Option<IpAddr> {
    value
        .split(',')
        .next()
        .map(str::trim)
        .and_then(|value| value.parse::<IpAddr>().ok())
}

fn first_standard_forwarded_ip(value: &str) -> Option<IpAddr> {
    // RFC 7239: later elements identify proxies, not the original client.
    let (element, _) = split_forwarded_component(value, b',')?;
    let mut remaining = Some(element);
    let mut address = None;
    while let Some(value) = remaining {
        let (pair, rest) = split_forwarded_component(value, b';')?;
        remaining = rest;
        if pair.trim().is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=')?;
        if name.trim().eq_ignore_ascii_case("for") {
            if address.is_some() {
                return None;
            }
            address = Some(forwarded_node_ip(value.trim())?);
        }
    }
    address
}

fn split_forwarded_component(value: &str, separator: u8) -> Option<(&str, Option<&str>)> {
    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in value.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && byte == separator {
            return Some((&value[..index], Some(&value[index + 1..])));
        }
    }
    (!quoted && !escaped).then_some((value, None))
}

fn forwarded_node_ip(value: &str) -> Option<IpAddr> {
    let Some(quoted) = value.strip_prefix('"') else {
        return value.parse::<Ipv4Addr>().ok().map(IpAddr::V4);
    };
    let quoted = quoted.strip_suffix('"')?;
    let value = if quoted.contains('\\') {
        let mut decoded = String::with_capacity(quoted.len());
        let mut chars = quoted.chars();
        while let Some(character) = chars.next() {
            decoded.push(if character == '\\' {
                chars.next()?
            } else {
                character
            });
        }
        Cow::Owned(decoded)
    } else {
        Cow::Borrowed(quoted)
    };
    let (address, port) = if let Some(node) = value.strip_prefix('[') {
        let (address, suffix) = node.split_once(']')?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':')?)
        };
        (IpAddr::V6(address.parse::<Ipv6Addr>().ok()?), port)
    } else {
        let (address, port) = value
            .split_once(':')
            .map_or((value.as_ref(), None), |(address, port)| {
                (address, Some(port))
            });
        (IpAddr::V4(address.parse::<Ipv4Addr>().ok()?), port)
    };
    if let Some(port) = port {
        let valid = if let Some(obfuscated) = port.strip_prefix('_') {
            !obfuscated.is_empty()
                && obfuscated
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        } else {
            !port.is_empty()
                && port.len() <= 5
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && port.parse::<u16>().is_ok()
        };
        if !valid {
            return None;
        }
    }
    Some(address)
}

fn first_forwarded_proto(value: &str) -> Option<&str> {
    value
        .split(',')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn ipv4_compatible_target(address: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    if address.is_unspecified() || address.is_loopback() {
        return None;
    }
    let segments = address.segments();
    if segments[0..6].iter().any(|segment| *segment != 0) {
        return None;
    }
    let [high, low] = [segments[6], segments[7]];
    Some(std::net::Ipv4Addr::new(
        (high >> 8) as u8,
        (high & 0xff) as u8,
        (low >> 8) as u8,
        (low & 0xff) as u8,
    ))
}

pub fn canonical_ip(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .or_else(|| ipv4_compatible_target(v6))
            .map_or(address, IpAddr::V4),
    }
}

pub fn is_public_address(address: IpAddr) -> bool {
    match canonical_ip(address) {
        IpAddr::V4(address) => {
            let octets = address.octets();
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_multicast()
                || octets[0] == 0
                || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000)
                || matches!(
                    (octets[0], octets[1], octets[2]),
                    (192, 0, 0)
                        | (192, 0, 2)
                        | (192, 88, 99)
                        | (198, 18 | 19, _)
                        | (198, 51, 100)
                        | (203, 0, 113)
                )
                || octets[0] >= 240)
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            let is_tunnel = segments[0] == 0x2002
                || (segments[0] == 0x2001 && segments[1] == 0)
                || (segments[0] == 0x0064 && segments[1] == 0xff9b);
            let is_documentation = (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] & 0xfff0) == 0x3ff0;
            let is_discard =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
            let is_benchmarking =
                segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0;
            let is_deprecated_site_local = (segments[0] & 0xffc0) == 0xfec0;
            let is_ipv4_translated =
                segments[0..4] == [0, 0, 0, 0] && segments[4] == 0xffff && segments[5] == 0;
            !(address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                || address.is_unique_local()
                || address.is_unicast_link_local()
                || is_tunnel
                || is_documentation
                || is_discard
                || is_benchmarking
                || is_deprecated_site_local
                || is_ipv4_translated)
        }
    }
}

#[cfg(test)]
mod tests {
    use reqwest::Client;

    use super::{NetworkProxyError, apply_proxy, redact_proxy_url};

    #[test]
    fn proxy_status_redacts_credentials() {
        let redacted = redact_proxy_url("http://proxy-user@127.0.0.1:7890")
            .expect("proxy URL should be valid");

        assert_eq!(redacted, "http://127.0.0.1:7890/");
        assert!(!redacted.contains("proxy-user"));
    }

    #[test]
    fn proxy_configuration_accepts_supported_schemes_and_proxy_credentials() {
        for proxy_url in [
            "http://192.168.1.2:7890",
            "https://192.168.1.2:8443",
            "socks4://127.0.0.1:1080",
            "socks4a://127.0.0.1:1080",
            "socks5://127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
        ] {
            let result = apply_proxy(Client::builder(), Some(proxy_url)).and_then(|builder| {
                builder
                    .build()
                    .map(|_| ())
                    .map_err(|_| NetworkProxyError::InvalidUrl)
            });
            assert!(result.is_ok(), "proxy URL should be supported: {proxy_url}");
        }

        assert!(apply_proxy(Client::builder(), Some("http://proxy-user:@127.0.0.1:8080")).is_ok());
        assert!(matches!(
            apply_proxy(Client::builder(), Some("ftp://proxy.invalid:7890")),
            Err(NetworkProxyError::InvalidUrl)
        ));
    }

    #[test]
    fn empty_proxy_configuration_is_disabled() {
        assert!(apply_proxy(Client::builder(), Some("  ")).is_ok());
        assert!(apply_proxy(Client::builder(), None).is_ok());
    }

    #[test]
    fn public_address_filter_rejects_multicast_and_reserved_ipv4() {
        assert!(!super::is_public_address(
            "224.0.0.1".parse().expect("multicast IP")
        ));
        assert!(!super::is_public_address(
            "240.0.0.1".parse().expect("reserved IP")
        ));
        assert!(!super::is_public_address(
            "255.255.255.255".parse().expect("broadcast IP")
        ));
    }

    #[test]
    fn ip_cidr_parses_normalizes_and_matches_ipv4_and_ipv6() {
        let ipv4 = super::IpCidr::parse("192.168.1.42/24").expect("valid ipv4 cidr");
        assert_eq!(ipv4.to_string(), "192.168.1.0/24");
        assert!(ipv4.contains("192.168.1.255".parse().expect("ip")));
        assert!(!ipv4.contains("192.168.2.1".parse().expect("ip")));

        let host = super::IpCidr::parse("10.0.0.5").expect("host cidr");
        assert_eq!(host.to_string(), "10.0.0.5/32");

        let ipv6 = super::IpCidr::parse("2001:db8::abcd/64").expect("valid ipv6 cidr");
        assert_eq!(ipv6.to_string(), "2001:db8::/64");
        assert!(ipv6.contains("2001:db8::1".parse().expect("ip")));
        assert!(!ipv6.contains("2001:db9::1".parse().expect("ip")));
        // Cross-family matching must return false instead of overflowing the IPv4 shift mask.
        assert!(!ipv6.contains("203.0.113.77".parse().expect("ip")));
        assert!(!ipv4.contains("2001:db8::1".parse().expect("ip")));
        let ipv6_loopback = super::IpCidr::parse("::1/128").expect("ipv6 loopback cidr");
        assert!(!ipv6_loopback.contains("127.0.0.1".parse().expect("ip")));
        assert!(ipv6_loopback.contains("::1".parse().expect("ip")));

        assert_eq!(
            super::IpCidr::parse("10.0.0.1/33"),
            Err(super::IpCidrParseError::PrefixOutOfRange)
        );
        assert_eq!(
            super::IpCidr::parse("   "),
            Err(super::IpCidrParseError::Empty)
        );
    }

    #[test]
    fn ip_cidr_normalizes_and_matches_ipv4_mapped_ipv6_addresses() {
        let v4_cidr = super::IpCidr::parse("192.168.1.0/24").expect("valid ipv4 cidr");
        assert!(v4_cidr.contains("::ffff:192.168.1.10".parse().expect("mapped ip")));
        assert!(!v4_cidr.contains("::ffff:192.168.2.10".parse().expect("mapped ip")));

        let mapped_cidr =
            super::IpCidr::parse("::ffff:203.0.113.0/120").expect("valid mapped ipv6 cidr");
        assert_eq!(mapped_cidr.to_string(), "203.0.113.0/24");
        assert!(mapped_cidr.contains("203.0.113.5".parse().expect("ipv4")));
        assert!(mapped_cidr.contains("::ffff:203.0.113.5".parse().expect("mapped ip")));
        assert!(!mapped_cidr.contains("203.0.114.5".parse().expect("ipv4")));

        let mapped_host =
            super::IpCidr::parse("::ffff:203.0.113.5").expect("valid mapped host cidr");
        assert_eq!(mapped_host.to_string(), "203.0.113.5/32");
        assert!(mapped_host.contains("203.0.113.5".parse().expect("ipv4")));

        let mapped_all = super::IpCidr::parse("::ffff:0.0.0.0/96").expect("valid mapped /96 cidr");
        assert_eq!(mapped_all.to_string(), "0.0.0.0/0");
        assert!(mapped_all.contains("203.0.113.5".parse().expect("ipv4")));
    }

    #[test]
    fn private_or_loopback_handles_mapped_ipv4_and_cgnat() {
        assert!(super::is_private_or_loopback("127.0.0.1".parse().unwrap()));
        assert!(super::is_private_or_loopback(
            "192.168.1.10".parse().unwrap()
        ));
        assert!(super::is_private_or_loopback(
            "::ffff:10.0.0.5".parse().unwrap()
        ));
        assert!(!super::is_private_or_loopback(
            "100.64.0.1".parse().unwrap()
        ));
        assert!(!super::is_private_or_loopback("1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn pinned_client_cache_evicts_least_recently_used_entry() {
        let mut cache = super::PinnedClientCache::new(2);
        let client = Client::builder().build().expect("client");

        cache.insert("a", client.clone());
        cache.insert("b", client.clone());
        assert_eq!(cache.len(), 2);
        // Touch "a" so "b" becomes least recently used.
        assert!(cache.get(&"a").is_some());
        cache.insert("c", client);

        assert_eq!(cache.len(), 2);
        assert!(cache.get(&"a").is_some());
        assert!(cache.get(&"c").is_some());
        assert!(cache.get(&"b").is_none());
    }

    #[test]
    fn public_address_rejects_link_local_multicast_mapped_ipv4_and_reserved_ranges() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "ff02::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "::127.0.0.1",
            "2001:db8::1",
            "2002:7f00:1::",
            "64:ff9b::127.0.0.1",
            "100::1",
        ] {
            assert!(
                !super::is_public_address(blocked.parse().expect("ip")),
                "{blocked} must not be public"
            );
        }
        for allowed in [
            "1.1.1.1",
            "192.0.1.5",
            "2606:4700:4700::1111",
            "::ffff:93.184.216.34",
        ] {
            assert!(
                super::is_public_address(allowed.parse().expect("ip")),
                "{allowed} must be public"
            );
        }
    }
}
