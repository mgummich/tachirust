use std::error::Error as StdError;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

use tachirust_domain::{DomainError, DomainResult};

#[derive(Debug)]
struct SsrfDnsError(String);

impl fmt::Display for SsrfDnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SSRF policy blocked: {}", self.0)
    }
}

impl StdError for SsrfDnsError {}

/// Validates URL scheme (`http`/`https`) and immediately rejects literal private/loopback hosts.
pub(crate) fn validate_url_target(url: &Url, allow_private_ips: bool) -> DomainResult<()> {
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(DomainError::SsrfBlocked(format!(
                "unsupported URL scheme '{other}' (only http and https allowed)"
            )));
        }
    }

    let Some(host) = url.host() else {
        return Err(DomainError::Validation("URL is missing a host".to_owned()));
    };

    if allow_private_ips {
        return Ok(());
    }

    match host {
        Host::Ipv4(v4) => {
            if is_blocked_ip(IpAddr::V4(v4)) {
                return Err(DomainError::SsrfBlocked(format!(
                    "non-public IPv4 target '{v4}'"
                )));
            }
        }
        Host::Ipv6(v6) => {
            if is_blocked_ip(IpAddr::V6(v6)) {
                return Err(DomainError::SsrfBlocked(format!(
                    "non-public IPv6 target '{v6}'"
                )));
            }
        }
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".internal")
            {
                return Err(DomainError::SsrfBlocked(format!(
                    "local hostname '{domain}' is not allowed"
                )));
            }
        }
    }

    Ok(())
}

/// Returns `true` if `ip` belongs to loopback, private, link-local, CGNAT, multicast, or unspecified space.
#[must_use]
pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped_v4);
            }
            is_blocked_ipv6(v6)
        }
    }
}

const fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_zero_net = octets[0] == 0;
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_reserved = octets[0] >= 240;

    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_zero_net
        || is_cgnat
        || is_benchmark
        || is_reserved
}

const fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let is_doc = seg0 == 0x2001 && ip.segments()[1] == 0x0db8;

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_doc
}

/// Custom `reqwest` DNS resolver that checks every resolved `SocketAddr` to defeat DNS-rebinding SSRF.
pub(crate) struct HardenedDnsResolver {
    allow_private_ips: bool,
}

impl HardenedDnsResolver {
    #[must_use]
    pub(crate) const fn new(allow_private_ips: bool) -> Self {
        Self { allow_private_ips }
    }
}

impl Resolve for HardenedDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let allow_private = self.allow_private_ips;

        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if resolved.is_empty() {
                return Err(
                    Box::new(SsrfDnsError(format!("no DNS records for '{host}'")))
                        as Box<dyn StdError + Send + Sync>,
                );
            }
            if !allow_private {
                for addr in &resolved {
                    if is_blocked_ip(addr.ip()) {
                        return Err(Box::new(SsrfDnsError(format!(
                            "host '{host}' resolved to non-public address {}",
                            addr.ip()
                        )))
                            as Box<dyn StdError + Send + Sync>);
                    }
                }
            }
            let iter: Addrs = Box::new(resolved.into_iter());
            Ok(iter)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_loopback_private_imds_and_mapped_ipv6() {
        let blocked = [
            "127.0.0.1",
            "0.0.0.0",
            "10.0.0.5",
            "172.16.4.1",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.1.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ];
        for raw in blocked {
            let parsed: Result<IpAddr, _> = raw.parse();
            assert!(parsed.is_ok(), "failed to parse {raw}");
            if let Ok(ip) = parsed {
                assert!(is_blocked_ip(ip), "{raw} should be blocked");
            }
        }
    }

    #[test]
    fn permits_public_ipv4_and_ipv6() {
        let public = ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"];
        for raw in public {
            let parsed: Result<IpAddr, _> = raw.parse();
            assert!(parsed.is_ok());
            if let Ok(ip) = parsed {
                assert!(!is_blocked_ip(ip), "{raw} should be permitted");
            }
        }
    }

    #[test]
    fn url_validator_blocks_bad_schemes_and_localhost() {
        let bad_urls = [
            "file:///etc/passwd",
            "ftp://example.com/a.cbz",
            "http://localhost:4567/api/v1/health",
            "http://sub.localhost/secret",
            "http://169.254.169.254/latest/meta-data/",
        ];
        for u in bad_urls {
            if let Ok(parsed) = Url::parse(u) {
                assert!(
                    validate_url_target(&parsed, false).is_err(),
                    "URL '{u}' must be rejected"
                );
            }
        }
    }
}
