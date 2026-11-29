//! Destination policy for server-initiated HTTP calls (MCP server probes and tool calls, A2A):
//! only `http`/`https` URLs, and no loopback, private, link-local, unspecified, CGNAT or cloud
//! metadata destinations unless `--allow-private-destinations` is set. Literal addresses and
//! well-known internal names are checked; names are not resolved here (no DNS from the policy).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Hostnames that always point inside the host or the cloud provider.
const INTERNAL_NAMES: &[&str] = &["localhost", "metadata.google.internal", "metadata", "instance-data", "host.docker.internal"];

fn private_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() || o[0] == 0 || (o[0] == 100 && (64..128).contains(&o[1])) || (o[0] == 192 && o[1] == 0 && o[2] == 0)
}

fn private_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return private_v4(v4);
    }
    let s = ip.segments();
    ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
}

/// True when `host` (a name or a literal address, IPv6 with or without brackets) is internal.
pub fn host_is_private(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || INTERNAL_NAMES.contains(&h.as_str()) || h.ends_with(".localhost") || h.ends_with(".internal") || h.ends_with(".local") {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => private_v4(v4),
        Ok(IpAddr::V6(v6)) => private_v6(v6),
        // decimal / hex encodings of IPv4 (`2130706433`, `0x7f000001`) are refused outright
        Err(_) => h.chars().all(|c| c.is_ascii_digit()) || h.starts_with("0x"),
    }
}

/// Check an outbound URL against the policy. The error text names the reason, never credentials.
pub fn check_url(raw: &str, allow_private: bool) -> Result<(), String> {
    let uri: http::Uri = raw.trim().parse().map_err(|_| "the URL is invalid".to_owned())?;
    match uri.scheme_str() {
        Some("http") | Some("https") => {}
        _ => return Err("only http and https URLs are allowed".into()),
    }
    let host = uri.host().ok_or_else(|| "the URL has no host".to_owned())?;
    if !allow_private && host_is_private(host) {
        return Err(format!("the destination '{host}' is a private or internal address (start the server with --allow-private-destinations to allow it)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_metadata_destinations_are_refused() {
        for bad in ["http://127.0.0.1:8000/mcp", "http://localhost/x", "http://[::1]/", "http://10.1.2.3/", "http://169.254.169.254/latest", "http://metadata.google.internal/", "http://100.64.0.1/", "http://[fd00::1]/", "http://2130706433/", "http://[::ffff:127.0.0.1]/", "http://0.0.0.0/"] {
            assert!(check_url(bad, false).is_err(), "{bad}");
            assert!(check_url(bad, true).is_ok(), "{bad} allowed when configured");
        }
        for good in ["https://mcp.example.com/mcp", "http://93.184.216.34/"] {
            assert!(check_url(good, false).is_ok(), "{good}");
        }
        assert!(check_url("file:///etc/passwd", true).is_err());
        assert!(check_url("not a url", true).is_err());
    }
}
