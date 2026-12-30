//! Plan Task 22: SSRF rules (decisions §18/§6.3, spec T25).
//!
//! Connection URLs: http/https, credentials in the URL rejected,
//! cloud-metadata endpoints blocked, everything else (public, LAN,
//! loopback) allowed. JEV URLs: same metadata blocks, and non-LAN
//! hosts are blocked unless `allowRemoteJev` is set. IP-literal hosts
//! are checked directly; hostnames are not resolved here (the connect
//! path pins validated IPs, spec §6.3).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Split `scheme://authority/path` into `(scheme, host, has_userinfo)`.
fn parse_url(url: &str) -> Result<(String, String), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "url has no scheme".to_string())?;
    let scheme = scheme.trim().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported url scheme `{scheme}`"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("url has no host".to_string());
    }
    if authority.contains('@') {
        return Err("url must not contain credentials".to_string());
    }
    let host = if let Some(after) = authority.strip_prefix('[') {
        // IPv6 literal: [addr]:port
        let end = after.find(']').ok_or("unterminated ipv6 host")?;
        after[..end].to_string()
    } else {
        match authority.rfind(':') {
            Some(i) if authority[..i].matches(':').count() == 0 => authority[..i].to_string(),
            _ => authority.to_string(),
        }
    };
    if host.is_empty() {
        return Err("url has no host".to_string());
    }
    Ok((scheme, host.to_ascii_lowercase()))
}

/// Cloud metadata / link-local block set (spec §6.3 + T25).
pub fn is_metadata_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h == "metadata.google.internal" || h == "metadata" || h == "instance-data" {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            v4 == std::net::Ipv4Addr::new(169, 254, 169, 254)
                || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
                || v4.octets()[0] == 169 && v4.octets()[1] == 254 // link-local incl. metadata
        }
        Ok(IpAddr::V6(v6)) => {
            v6 == std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
        Err(_) => false,
    }
}

/// Loopback, RFC1918, or unique-local (minus metadata) — the LAN set a
/// JEV judge may live on without `allowRemoteJev`.
pub fn is_private_or_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".local") || h.ends_with(".lan") || h.ends_with(".internal") {
        // `metadata.google.internal` is caught by is_metadata_host first.
        return h != "metadata.google.internal";
    }
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let o = v4.octets();
            v4.is_loopback()
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
        }
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
        }
        Err(_) => false,
    }
}

fn validate_common(url: &str) -> Result<String, String> {
    let (_scheme, host) = parse_url(url)?;
    if is_metadata_host(&host) {
        return Err(format!("url host `{host}` is a blocked metadata endpoint"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_unspecified() {
            return Err("url host must not be unspecified".to_string());
        }
    }
    Ok(host)
}

/// Validate a provider connection base URL (spec §6.3).
pub fn validate_connection_url(url: &str) -> Result<(), String> {
    validate_common(url).map(|_| ())
}

// ------------------------------------------------------------------ resolve-and-pin
//
// FIX-D1: literal checks miss DNS rebinding (a hostname can resolve to
// 169.254.169.254). The fetch path therefore resolves the host itself,
// rejects any address in the blocked set, and pins to the vetted
// addresses at connect time via reqwest `resolve_to_addrs` (original
// hostname URL kept, so TLS SNI/cert validation uses the hostname).

/// Split a URL into (scheme, host, port-option, rest-after-authority).
fn split_url(url: &str) -> Result<(String, String, Option<u16>, String), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "url has no scheme".to_string())?;
    let scheme = scheme.trim().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported url scheme `{scheme}`"));
    }
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let tail = &rest[auth_end..];
    if authority.is_empty() {
        return Err("url has no host".to_string());
    }
    if authority.contains('@') {
        return Err("url must not contain credentials".to_string());
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']').ok_or("unterminated ipv6 host")?;
        let h = &after[..end];
        let rest_port = &after[end + 1..];
        let p = if let Some(ps) = rest_port.strip_prefix(':') {
            Some(
                ps.parse::<u16>()
                    .map_err(|_| "url port invalid".to_string())?,
            )
        } else if rest_port.is_empty() {
            None
        } else {
            return Err("url port invalid".to_string());
        };
        (h.to_string(), p)
    } else {
        match authority.rfind(':') {
            Some(i) if authority[..i].matches(':').count() == 0 => (
                authority[..i].to_string(),
                Some(
                    authority[i + 1..]
                        .parse::<u16>()
                        .map_err(|_| "url port invalid".to_string())?,
                ),
            ),
            _ => (authority.to_string(), None),
        }
    };
    if host.is_empty() {
        return Err("url has no host".to_string());
    }
    Ok((scheme, host.to_ascii_lowercase(), port, tail.to_string()))
}

/// Blocked-address predicate for RESOLVED IPs (any family):
/// link-local / cloud-metadata (169.254.0.0/16, fe80::/10,
/// 100.100.100.200, fd00:ec2::254, unspecified) always blocked. Loopback and RFC1918
/// are blocked unless `allow_private` — connection URLs allow LAN
/// (LAN endpoints on 192.168.x) and loopback by default.
pub fn is_blocked_ip(ip: IpAddr, allow_private: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            // Always blocked: link-local incl. metadata, Alibaba metadata.
            if (o[0] == 169 && o[1] == 254) || v4 == Ipv4Addr::new(100, 100, 100, 200) {
                return true;
            }
            if v4.is_unspecified() {
                return true;
            }
            if allow_private {
                return false;
            }
            v4.is_loopback()
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
        }
        IpAddr::V6(v6) => {
            if v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
            {
                return true;
            }
            // IPv4-mapped: judge by the embedded v4.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4), allow_private);
            }
            if allow_private {
                return false;
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Resolve `url`'s host, reject if ANY resolved address is blocked,
/// and return `(host, addrs)` for connect-time pinning: the caller
/// keeps the original hostname URL (so TLS SNI/cert validation uses
/// the hostname) and hands `addrs` to reqwest's `resolve_to_addrs`.
/// IP-literal hosts are checked directly (no DNS).
pub async fn resolve_and_pin(
    url: &str,
    allow_private: bool,
) -> Result<(String, Vec<SocketAddr>), String> {
    let (scheme, host, port, tail) = split_url(url)?;
    let default_port: u16 = if scheme == "https" { 443 } else { 80 };
    let port = port.unwrap_or(default_port);
    let addrs: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_unspecified() {
            return Err("url host must not be unspecified".to_string());
        }
        vec![ip]
    } else {
        // `host:port` accepts both `host` and `localhost`.
        let mut it = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| format!("dns resolution failed for `{host}`: {e}"))?;
        let v: Vec<IpAddr> = it.by_ref().map(|sa: SocketAddr| sa.ip()).collect();
        if v.is_empty() {
            return Err(format!("dns resolution returned no addresses for `{host}`"));
        }
        v
    };
    for ip in &addrs {
        if is_blocked_ip(*ip, allow_private) {
            return Err(format!(
                "url host `{host}` resolves to blocked address {ip}"
            ));
        }
    }
    let _ = (scheme, tail);
    Ok((
        host,
        addrs
            .iter()
            .map(|ip| SocketAddr::new(*ip, port))
            .collect::<Vec<_>>(),
    ))
}

/// Original URL unchanged (hostname kept for TLS SNI/cert checks);
/// pinning happens at connect time via the validated addresses.
pub async fn resolve_and_pin_url(url: &str, allow_private: bool) -> Result<String, String> {
    resolve_and_pin(url, allow_private).await?;
    Ok(url.to_string())
}

/// Per-address local predicate for judge targets: loopback, RFC1918,
/// unique-local IPv6, and CGNAT. IPv4-mapped IPv6 is judged by the
/// embedded v4. Link-local (169.254/16, fe80::/10) and
/// cloud-metadata addresses are never local.
pub fn is_local_judge_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 127
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let o = v4.octets();
                return o[0] == 127
                    || o[0] == 10
                    || (o[0] == 172 && (16..=31).contains(&o[1]))
                    || (o[0] == 192 && o[1] == 168)
                    || (o[0] == 100 && (64..=127).contains(&o[1]));
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Reject the pin when ANY resolved address is not a local judge IP:
/// a `*.local` / `localhost` name that rebinds to a metadata,
/// public, link-local, or unspecified address must never receive
/// capped state + key.
pub fn assert_local_addrs(addrs: &[SocketAddr]) -> Result<(), String> {
    for a in addrs {
        if crate::ssrf::is_blocked_ip(a.ip(), true) || !is_local_judge_ip(a.ip()) {
            return Err(format!(
                "jev judge host resolves to non-local address {}",
                a.ip()
            ));
        }
    }
    Ok(())
}

/// Validate the JEV judge URL: metadata always blocked; non-LAN hosts
/// require `allow_remote` (`duskrouter.allowRemoteJev`, default false).
pub fn validate_jev_url(url: &str, allow_remote: bool) -> Result<(), String> {
    let host = validate_common(url)?;
    if allow_remote || is_private_or_loopback_host(&host) {
        return Ok(());
    }
    Err(format!(
        "jev url host `{host}` is not a LAN/loopback host; set allowRemoteJev to allow remote judges"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_rules_metadata_vs_jev_only_lan_rule() {
        // Allowed connection URLs (spec T25).
        assert!(validate_connection_url("https://api.anthropic.com").is_ok());
        assert!(validate_connection_url("https://api.anthropic.com/v1").is_ok());
        assert!(validate_connection_url("http://192.168.2.11:4000/v1").is_ok());
        assert!(validate_connection_url("http://127.0.0.1:11434/v1").is_ok());
        assert!(validate_connection_url("https://opencode.ai/inference/go").is_ok());

        // Metadata endpoints blocked on connection URLs.
        for bad in [
            "http://169.254.169.254/latest/meta-data",
            "http://169.254.169.254:80/",
            "http://100.100.100.200/",
            "http://[fd00:ec2::254]/",
            "http://metadata.google.internal/computeMetadata/v1",
            "http://metadata/",
            "http://0.0.0.0:4141/",
            "http://user:pass@api.anthropic.com/",
            "ftp://api.anthropic.com/",
            "api.anthropic.com",
            "http://",
        ] {
            assert!(validate_connection_url(bad).is_err(), "should block {bad}");
        }

        // JEV: LAN/loopback allowed without the flag.
        assert!(validate_jev_url("http://192.168.2.11:8013/v1/systemone", false).is_ok());
        assert!(validate_jev_url("http://127.0.0.1:8013/v1/systemone", false).is_ok());
        assert!(validate_jev_url("http://10.0.0.5:8013/", false).is_ok());
        assert!(validate_jev_url("http://172.16.0.5:8013/", false).is_ok());
        assert!(validate_jev_url("http://localhost:8013/", false).is_ok());
        assert!(validate_jev_url("http://judge.local:8013/", false).is_ok());

        // JEV: public hosts blocked without allowRemoteJev, allowed with it.
        assert!(validate_jev_url("https://api.anthropic.com/v1", false).is_err());
        assert!(validate_jev_url("https://jev.example.com/", false).is_err());
        assert!(validate_jev_url("https://jev.example.com/", true).is_ok());
        assert!(validate_jev_url("http://8.8.8.8:8013/", false).is_err());
        assert!(validate_jev_url("http://8.8.8.8:8013/", true).is_ok());

        // Metadata blocked on JEV URLs too, flag or not.
        for bad in [
            "http://169.254.169.254/",
            "http://100.100.100.200/",
            "http://[fd00:ec2::254]/",
            "http://metadata.google.internal/",
        ] {
            assert!(validate_jev_url(bad, false).is_err(), "jev should block {bad}");
            assert!(validate_jev_url(bad, true).is_err(), "jev(flag) should block {bad}");
        }
    }

    // FIX-D1: resolve-and-pin blocks link-local/metadata resolutions,
    // allows RFC1918/loopback LAN and public hosts.
    #[test]
    fn blocked_ip_predicate_covers_metadata_and_linklocal() {
        use std::net::Ipv4Addr;
        // Always blocked, LAN flag or not.
        for bad in [
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
        ] {
            assert!(is_blocked_ip(bad, true), "metadata {bad} blocked even with LAN allowed");
            assert!(is_blocked_ip(bad, false), "metadata {bad} blocked");
        }
        // LAN/loopback: allowed for connection URLs, not for strict.
        for lan in [
            IpAddr::V4(Ipv4Addr::new(192, 168, 2, 11)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        ] {
            assert!(!is_blocked_ip(lan, true), "LAN {lan} allowed for connections");
            assert!(is_blocked_ip(lan, false), "LAN {lan} blocked in strict mode");
        }
        // Public always allowed.
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), false));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), true));
    }

    #[tokio::test]
    async fn resolve_and_pin_blocks_metadata_literal_and_allows_lan() {
        // Literal metadata host blocked at fetch (write-path bypass).
        let err = resolve_and_pin_url("http://169.254.169.254/latest/meta-data", true)
            .await
            .expect_err("metadata literal must be blocked at fetch");
        assert!(err.contains("169.254.169.254"), "err names host: {err}");
        // IPv6 metadata literal blocked.
        assert!(resolve_and_pin_url("http://[fd00:ec2::254]/", true).await.is_err());
        // LAN host allowed (192.168.2.11 shape); the
        // returned address is the literal, the URL keeps the hostname.
        let (host, addrs) = resolve_and_pin("http://192.168.2.11:4000/v1", true)
            .await
            .expect("LAN literal must pass resolve-and-pin");
        assert_eq!(host, "192.168.2.11");
        assert_eq!(addrs[0].ip().to_string(), "192.168.2.11");
        assert_eq!(addrs[0].port(), 4000);
        let unchanged = resolve_and_pin_url("http://192.168.2.11:4000/v1", true)
            .await
            .expect("LAN literal must pass resolve-and-pin");
        assert_eq!(unchanged, "http://192.168.2.11:4000/v1");
        // Loopback allowed for connections.
        assert!(resolve_and_pin_url("http://127.0.0.1:11434/v1", true).await.is_ok());
        // Unresolvable / non-existent host fails closed (DNS error).
        assert!(
            resolve_and_pin_url("http://nonexistent.invalid.example/", true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fe80_linklocal_blocked_everywhere() {
        // fe80::/10 always blocked (predicate, resolve-and-pin, URL
        // validation), like 169.254.0.0/16; fec0::/10 is outside it.
        for ip in ["fe80::1", "fe80::", "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"] {
            let addr: IpAddr = ip.parse().expect("valid ipv6");
            assert!(is_blocked_ip(addr, true), "{ip} blocked even with LAN allowed");
            assert!(is_blocked_ip(addr, false), "{ip} blocked in strict mode");
            assert!(is_metadata_host(ip), "{ip} metadata host");
        }
        let outside: IpAddr = "fec0::1".parse().expect("valid ipv6");
        assert!(!is_blocked_ip(outside, true));
        assert!(!is_blocked_ip(outside, false));
        // Literal exercises the same resolved-IP loop in resolve_and_pin
        // (lines 234-239) that a hostname resolving to fe80::1 hits.
        for allow_private in [true, false] {
            let err = resolve_and_pin_url("http://[fe80::1]/", allow_private)
                .await
                .expect_err("fe80::1 must be blocked at resolve-and-pin");
            assert!(err.contains("fe80::1"), "err names address: {err}");
        }
        assert!(validate_connection_url("http://[fe80::1]/").is_err());
    }
}
