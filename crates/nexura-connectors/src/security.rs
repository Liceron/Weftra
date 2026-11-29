//! Outbound network policy: https only, private/loopback/link-local/metadata destinations
//! blocked, operator allow-list, DNS resolution with IP pinning, no redirects.
//!
//! Policy (ported from the Python `_core.py`):
//! * always blocked (never allow-listable): `0.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 224.0.0.0/4,
//!   240.0.0.0/4, fe80::/10, fec0::/10, ff00::/8, fd00:ec2::/64, 64:ff9b:1::/48`, the cloud
//!   metadata addresses and every other non-global range;
//! * "internal" (`10/8, 172.16/12, 192.168/16, 127/8, ::1, fc00::/7`) blocked unless the host
//!   *name* is on the operator allow-list (`NEXURA_CONNECTOR_ALLOWED_HOSTS`, constructor or
//!   execution context; never flow config; IP literals in the list are ignored);
//! * wrapped IPv6 forms (IPv4-mapped, NAT64, 6to4, Teredo, v4-compatible) are unwrapped to the
//!   embedded IPv4 address and classified.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::error::{NexuraError, Result as CoreResult};
use nexura_core::http::{HttpRequest, HttpResponse, HttpTransport, ReqwestTransport};
use url::{Host, Url};

use crate::error::{ConnectorError, Result};

/// Environment variable with the operator host allow-list (comma separated).
pub const ALLOWED_HOSTS_ENV: &str = "NEXURA_CONNECTOR_ALLOWED_HOSTS";
/// Prefix [`PinnedTransport`] puts on transport errors that are SSRF refusals.
pub const SSRF_PREFIX: &str = "nexura-ssrf-blocked: ";

/// How a destination address is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Public address.
    Ok,
    /// RFC1918 / loopback style: only allowed for allow-listed host names.
    Internal,
    /// Link-local, metadata, CGNAT, multicast, reserved: never allowed.
    Never,
}

fn v4_in(ip: Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

fn v6_in(ip: Ipv6Addr, net: &str, prefix: u32) -> bool {
    let n: Ipv6Addr = net.parse().expect("static v6 net");
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    (u128::from(ip) & mask) == (u128::from(n) & mask)
}

const V4_ALWAYS: &[([u8; 4], u32)] = &[([0, 0, 0, 0], 8), ([100, 64, 0, 0], 10), ([169, 254, 0, 0], 16), ([224, 0, 0, 0], 4), ([240, 0, 0, 0], 4)];
const V4_INTERNAL: &[([u8; 4], u32)] = &[([10, 0, 0, 0], 8), ([172, 16, 0, 0], 12), ([192, 168, 0, 0], 16), ([127, 0, 0, 0], 8)];
const V4_NON_GLOBAL: &[([u8; 4], u32)] = &[
    ([192, 0, 0, 0], 24),
    ([192, 0, 2, 0], 24),
    ([192, 88, 99, 0], 24),
    ([198, 18, 0, 0], 15),
    ([198, 51, 100, 0], 24),
    ([203, 0, 113, 0], 24),
    ([255, 255, 255, 255], 32),
];
const V6_ALWAYS: &[(&str, u32)] = &[("fe80::", 10), ("fec0::", 10), ("ff00::", 8), ("fd00:ec2::", 64), ("64:ff9b:1::", 48)];
const V6_NON_GLOBAL: &[(&str, u32)] = &[("100::", 64), ("2001:db8::", 32), ("2001::", 23), ("3fff::", 20)];

fn is_metadata(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4 == Ipv4Addr::new(169, 254, 169, 254) || v4 == Ipv4Addr::new(100, 100, 100, 200),
        IpAddr::V6(v6) => v6 == "fd00:ec2::254".parse::<Ipv6Addr>().expect("static"),
    }
}

/// IPv4 addresses embedded in a wrapped IPv6 form, or the address itself.
fn embedded(ip: IpAddr) -> Vec<IpAddr> {
    let IpAddr::V6(v6) = ip else { return vec![ip] };
    let o = v6.octets();
    let mut found: Vec<IpAddr> = Vec::new();
    if let Some(m) = v6.to_ipv4_mapped() {
        found.push(m.into());
    }
    if o[0] == 0x20 && o[1] == 0x02 {
        found.push(Ipv4Addr::new(o[2], o[3], o[4], o[5]).into()); // 6to4
    }
    if o[0..4] == [0x20, 0x01, 0, 0] {
        found.push(Ipv4Addr::new(o[4], o[5], o[6], o[7]).into()); // Teredo server
        found.push(Ipv4Addr::new(!o[12], !o[13], !o[14], !o[15]).into()); // Teredo client
    }
    let nat64 = v6_in(v6, "64:ff9b::", 96);
    let compat = v6_in(v6, "::", 96) && !v6.is_loopback() && !v6.is_unspecified();
    if nat64 || compat {
        found.push(Ipv4Addr::new(o[12], o[13], o[14], o[15]).into());
    }
    if found.is_empty() {
        vec![ip]
    } else {
        found
    }
}

/// Classify one address (unwrapping embedded IPv4 forms).
pub fn classify(ip: IpAddr) -> Verdict {
    let mut verdict = Verdict::Ok;
    for addr in embedded(ip) {
        let never = is_metadata(addr)
            || addr.is_multicast()
            || addr.is_unspecified()
            || match addr {
                IpAddr::V4(v4) => v4.is_link_local() || V4_ALWAYS.iter().any(|(n, p)| v4_in(v4, *n, *p)),
                IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80 || V6_ALWAYS.iter().any(|(n, p)| v6_in(v6, n, *p)),
            };
        if never {
            return Verdict::Never;
        }
        let internal = match addr {
            IpAddr::V4(v4) => V4_INTERNAL.iter().any(|(n, p)| v4_in(v4, *n, *p)),
            IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        };
        if internal {
            verdict = Verdict::Internal;
            continue;
        }
        let non_global = match addr {
            IpAddr::V4(v4) => V4_NON_GLOBAL.iter().any(|(n, p)| v4_in(v4, *n, *p)),
            IpAddr::V6(v6) => (v6.segments()[0] & 0xe000) != 0x2000 || V6_NON_GLOBAL.iter().any(|(n, p)| v6_in(v6, n, *p)),
        };
        if non_global {
            return Verdict::Never;
        }
    }
    verdict
}

/// DNS resolution seam so tests never touch the network.
#[async_trait]
pub trait Resolver: Send + Sync {
    /// Resolve `host` to every address (empty when it does not resolve).
    async fn resolve(&self, host: &str, port: u16) -> Vec<IpAddr>;
}

/// Resolver backed by the OS (`tokio::net::lookup_host`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

#[async_trait]
impl Resolver for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> Vec<IpAddr> {
        match tokio::net::lookup_host((host, port)).await {
            Ok(it) => it.map(|s| s.ip()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Fixed-table resolver for tests.
#[derive(Debug, Clone, Default)]
pub struct StaticResolver {
    table: BTreeMap<String, Vec<IpAddr>>,
}

impl StaticResolver {
    /// Empty table (every name fails to resolve).
    pub fn new() -> Self {
        Self::default()
    }
    /// Add a host mapping (`ips` are parsed; panics on a malformed literal).
    pub fn with(mut self, host: &str, ips: &[&str]) -> Self {
        self.table.insert(host.to_ascii_lowercase(), ips.iter().map(|i| i.parse().expect("ip literal")).collect());
        self
    }
}

#[async_trait]
impl Resolver for StaticResolver {
    async fn resolve(&self, host: &str, _port: u16) -> Vec<IpAddr> {
        self.table.get(&host.to_ascii_lowercase()).cloned().unwrap_or_default()
    }
}

/// Parse a comma separated host list (lower-cased, blanks dropped).
pub fn parse_hosts(raw: &str) -> Vec<String> {
    raw.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect()
}

/// The operator allow-list from the environment.
pub fn allowed_hosts_from_env() -> Vec<String> {
    std::env::var(ALLOWED_HOSTS_ENV).map(|v| parse_hosts(&v)).unwrap_or_default()
}

fn is_ip_literal(host: &str) -> bool {
    host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>().is_ok()
}

/// Fail unless every address is permitted for `host`.
pub fn validate_addresses(host: &str, addrs: &[IpAddr], allowed_hosts: &[String]) -> Result<()> {
    if addrs.is_empty() {
        return Err(ConnectorError::ssrf(format!("destination host did not resolve: {host}")));
    }
    let allowed = !is_ip_literal(host) && allowed_hosts.iter().any(|h| !is_ip_literal(h) && h.eq_ignore_ascii_case(host));
    for ip in addrs {
        match classify(*ip) {
            Verdict::Never => return Err(ConnectorError::ssrf("destination is a link-local, metadata or non-public address")),
            Verdict::Internal if !allowed => return Err(ConnectorError::ssrf("destination is a private or loopback address")),
            _ => {}
        }
    }
    Ok(())
}

fn host_addr(host: &Host<&str>) -> Option<IpAddr> {
    match host {
        Host::Ipv4(a) => Some((*a).into()),
        Host::Ipv6(a) => Some((*a).into()),
        Host::Domain(_) => None,
    }
}

/// Validate a URL against the policy. IP literals are always classified; named hosts are
/// resolved (and every address checked) only when `resolver` is given.
pub async fn check_destination(url: &str, allowed_hosts: &[String], resolver: Option<&dyn Resolver>) -> Result<()> {
    let parsed = Url::parse(url).map_err(|_| ConnectorError::ssrf("destination URL is malformed"))?;
    if parsed.scheme() != "https" {
        return Err(ConnectorError::ssrf("destination blocked by outbound policy: https is required"));
    }
    let host = parsed.host().ok_or_else(|| ConnectorError::ssrf("destination URL is malformed"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConnectorError::ssrf("destination URL must not contain credentials"));
    }
    if let Some(ip) = host_addr(&host) {
        return validate_addresses(&ip.to_string(), &[ip], allowed_hosts);
    }
    if let (Some(r), Host::Domain(name)) = (resolver, &host) {
        let addrs = r.resolve(name, parsed.port_or_known_default().unwrap_or(443)).await;
        validate_addresses(name, &addrs, allowed_hosts)?;
    }
    Ok(())
}

/// Resolve `host` once, validate every address, return all validated addresses (callers must
/// connect to these, never to the name again).
pub async fn resolve_validated(host: &str, port: u16, allowed_hosts: &[String], resolver: &dyn Resolver) -> Result<Vec<IpAddr>> {
    if host.is_empty() {
        return Err(ConnectorError::ssrf("destination host is missing"));
    }
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    let addrs = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => resolver.resolve(host, port).await,
    };
    validate_addresses(host, &addrs, allowed_hosts)?;
    Ok(addrs)
}

/// Production transport: for every request the host is resolved once, every address validated,
/// and the TCP connection is pinned to the validated addresses (`reqwest` `resolve_to_addrs`),
/// while TLS still verifies the certificate against the original host name. Redirects and
/// proxies are disabled.
#[derive(Clone)]
pub struct PinnedTransport {
    resolver: Arc<dyn Resolver>,
    allowed_hosts: Arc<Vec<String>>,
    timeout: Duration,
}

impl PinnedTransport {
    /// Build with a resolver and the operator allow-list.
    pub fn new(resolver: Arc<dyn Resolver>, allowed_hosts: Vec<String>) -> Self {
        Self { resolver, allowed_hosts: Arc::new(allowed_hosts), timeout: Duration::from_secs(120) }
    }
}

fn ssrf_err(e: ConnectorError) -> NexuraError {
    NexuraError::Http(format!("{SSRF_PREFIX}{}", e.message))
}

#[async_trait]
impl HttpTransport for PinnedTransport {
    async fn send(&self, req: HttpRequest) -> CoreResult<HttpResponse> {
        let url = Url::parse(&req.url).map_err(|_| ssrf_err(ConnectorError::ssrf("destination URL is malformed")))?;
        if url.scheme() != "https" {
            return Err(ssrf_err(ConnectorError::ssrf("destination blocked by outbound policy: https is required")));
        }
        let host = url.host().ok_or_else(|| ssrf_err(ConnectorError::ssrf("destination URL is malformed")))?;
        let port = url.port_or_known_default().unwrap_or(443);
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().timeout(self.timeout);
        match &host {
            Host::Domain(name) => {
                let addrs = resolve_validated(name, port, &self.allowed_hosts, self.resolver.as_ref()).await.map_err(ssrf_err)?;
                let socks: Vec<SocketAddr> = addrs.into_iter().map(|ip| SocketAddr::new(ip, port)).collect();
                builder = builder.resolve_to_addrs(name, &socks);
            }
            other => {
                let ip = host_addr(other).expect("ip host");
                validate_addresses(&ip.to_string(), &[ip], &self.allowed_hosts).map_err(ssrf_err)?;
            }
        }
        let client = builder.build().map_err(|e| NexuraError::Http(e.to_string()))?;
        ReqwestTransport::from_client(client).send(req).await
    }
}

/// Merge several host sources into one sorted, de-duplicated list.
pub fn merge_hosts(parts: &[&[String]]) -> Vec<String> {
    let set: BTreeSet<String> = parts.iter().flat_map(|p| p.iter().cloned()).collect();
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn blocked(url: &str) {
        let e = check_destination(url, &[], None).await.unwrap_err();
        assert_eq!(e.code, crate::ErrorCode::SsrfBlocked, "{url}");
    }

    #[tokio::test]
    async fn non_global_literals_blocked() {
        for u in [
            "https://100.100.100.200/",
            "https://100.64.0.1/",
            "https://0.0.0.0/",
            "https://0.1.2.3/",
            "https://224.0.0.1/",
            "https://240.0.0.1/",
            "https://192.0.2.1/",
            "https://169.254.169.254/",
            "https://[64:ff9b::a9fe:a9fe]/",
            "https://[64:ff9b::7f00:1]/",
            "https://[2002:a9fe:a9fe::1]/",
            "https://[::ffff:169.254.169.254]/",
            "https://[::ffff:100.64.0.1]/",
            "https://[::a9fe:a9fe]/",
            "https://[fd00:ec2::254]/",
            "https://[ff02::1]/",
            "https://[fe80::1]/",
            "https://[::1]/",
            "https://10.0.0.1/",
            "https://127.0.0.1/",
            "https://172.16.5.5/",
            "https://192.168.1.1/",
            "https://[2001:0:a9fe:a9fe::1]/",
            "https://[fc00::1]/",
            "https://2130706433/",
        ] {
            blocked(u).await;
        }
    }

    #[tokio::test]
    async fn public_and_scheme_rules() {
        check_destination("https://93.184.216.34/", &[], None).await.unwrap();
        check_destination("https://[::ffff:8.8.8.8]/", &[], None).await.unwrap();
        check_destination("https://example.com/x", &[], None).await.unwrap(); // no resolver: names not resolved
        blocked("http://93.184.216.34/").await;
        blocked("ftp://example.com/").await;
        blocked("https://user:pw@example.com/").await;
        blocked("not a url").await;
    }

    fn table() -> StaticResolver {
        StaticResolver::new()
            .with("ok.example", &["93.184.216.34"])
            .with("meta.example", &["169.254.169.254"])
            .with("lan.example", &["10.1.2.3"])
            .with("mixed.example", &["93.184.216.34", "10.0.0.5"])
            .with("nat64.example", &["64:ff9b::a9fe:a9fe"])
    }

    #[tokio::test]
    async fn dns_names_are_validated_when_a_resolver_is_given() {
        let r = table();
        check_destination("https://ok.example/", &[], Some(&r)).await.unwrap();
        for h in ["meta.example", "lan.example", "mixed.example", "nat64.example", "missing.example"] {
            let e = check_destination(&format!("https://{h}/"), &[], Some(&r)).await.unwrap_err();
            assert_eq!(e.code, crate::ErrorCode::SsrfBlocked, "{h}");
        }
    }

    #[tokio::test]
    async fn allow_list_opens_internal_but_never_metadata() {
        let r = table();
        let allow = vec!["lan.example".to_string(), "mixed.example".to_string(), "meta.example".to_string(), "nat64.example".to_string()];
        check_destination("https://lan.example/", &allow, Some(&r)).await.unwrap();
        check_destination("https://mixed.example/", &allow, Some(&r)).await.unwrap();
        for h in ["meta.example", "nat64.example"] {
            assert!(check_destination(&format!("https://{h}/"), &allow, Some(&r)).await.is_err());
        }
        // IP literals in the allow-list are ignored.
        let ip_allow = vec!["10.0.0.1".to_string()];
        assert!(check_destination("https://10.0.0.1/", &ip_allow, None).await.is_err());
    }

    #[tokio::test]
    async fn resolve_validated_returns_pinned_addresses() {
        let r = table();
        let ips = resolve_validated("ok.example", 443, &[], &r).await.unwrap();
        assert_eq!(ips, vec!["93.184.216.34".parse::<IpAddr>().unwrap()]);
        assert!(resolve_validated("lan.example", 443, &[], &r).await.is_err());
        assert!(resolve_validated("", 443, &[], &r).await.is_err());
    }

    #[tokio::test]
    async fn pinned_transport_refuses_private_destinations_before_connecting() {
        let t = PinnedTransport::new(Arc::new(table()), vec![]);
        for u in ["https://lan.example/", "https://meta.example/", "https://127.0.0.1/", "http://ok.example/"] {
            let e = t.send(HttpRequest::get(u)).await.unwrap_err();
            assert!(e.to_string().contains(SSRF_PREFIX), "{u}: {e}");
        }
    }

    #[test]
    fn host_list_parsing() {
        assert_eq!(parse_hosts(" A.example, ,b.example "), vec!["a.example", "b.example"]);
        assert_eq!(merge_hosts(&[&["b".to_string()], &["a".to_string(), "b".to_string()]]), vec!["a", "b"]);
    }
}
