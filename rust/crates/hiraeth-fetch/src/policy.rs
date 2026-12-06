//! Outbound URL policy and DNS pinning for provider fetches.
//!
//! Provider manifests decide which hosts a fetch may reach. On top of that
//! allowlist this module enforces:
//!
//! - HTTPS only (the loopback-only plain-HTTP mode exists solely for the
//!   fixture-driven server tests and is not reachable from environment config);
//! - no userinfo, no non-443 port, no fragment tricks;
//! - no loopback, private, link-local, multicast, documentation, or
//!   unspecified address, whether written literally or returned by DNS;
//! - redirects are re-validated hop by hop by [`crate::http::FetchClient`];
//! - DNS resolution is pinned: [`PolicyResolver`] is installed on the ureq
//!   agent, so the address that was validated is the address that is dialed.
//!   This closes the check-then-connect DNS-rebinding window.
//!
//! The IP classification primitive is shared with `hiraeth-ingest`; this
//! module adds the fetch-specific scheme, port, and resolver policy.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use hiraeth_ingest::is_private_host;
use hiraeth_ingest::url::normalize_host;
use url::{Host, Url};

use ureq::unversioned::resolver::DefaultResolver;

/// HTTPS port allowed for provider traffic.
pub const HTTPS_PORT: u16 = 443;

/// A rejected outbound target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    /// The URL could not be parsed.
    InvalidUrl(String),
    /// Non-HTTPS URL outside the test loopback mode.
    NotHttps,
    /// URL contains `user:password@` or a bare username.
    UserInfo,
    /// URL has no host.
    MissingHost,
    /// Host is not a bare normalized hostname.
    InvalidHost(String),
    /// Host is not listed in the manifest's `source_hosts`.
    HostNotAllowed(String),
    /// Host names a private, loopback, link-local, multicast, or reserved
    /// target, or is a forbidden internal name.
    PrivateTarget(String),
    /// Port is not the HTTPS port.
    PortNotAllowed(u16),
    /// Plain HTTP was requested outside the loopback test mode.
    InsecureScheme,
    /// DNS returned no usable address.
    NoAddresses(String),
    /// DNS returned an address that the policy rejects.
    ResolvedPrivateTarget { host: String, address: IpAddr },
    /// DNS resolution failed.
    DnsLookup { host: String, message: String },
}

impl PolicyError {
    /// Stable machine code for logs and typed server errors.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) => "invalid_url",
            Self::NotHttps => "not_https",
            Self::UserInfo => "userinfo",
            Self::MissingHost => "missing_host",
            Self::InvalidHost(_) => "invalid_host",
            Self::HostNotAllowed(_) => "host_not_allowed",
            Self::PrivateTarget(_) => "private_target",
            Self::PortNotAllowed(_) => "port_not_allowed",
            Self::InsecureScheme => "insecure_scheme",
            Self::NoAddresses(_) => "no_addresses",
            Self::ResolvedPrivateTarget { .. } => "resolved_private_target",
            Self::DnsLookup { .. } => "dns_lookup_failed",
        }
    }
}

impl fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(message) => write!(formatter, "invalid URL: {message}"),
            Self::NotHttps => formatter.write_str("target must use HTTPS"),
            Self::UserInfo => formatter.write_str("target must not include userinfo"),
            Self::MissingHost => formatter.write_str("target must include a host"),
            Self::InvalidHost(host) => write!(formatter, "target host is invalid: {host}"),
            Self::HostNotAllowed(host) => {
                write!(
                    formatter,
                    "target host is not in the manifest allowlist: {host}"
                )
            }
            Self::PrivateTarget(host) => {
                write!(
                    formatter,
                    "target host is private, loopback, or reserved: {host}"
                )
            }
            Self::PortNotAllowed(port) => {
                write!(formatter, "target port is not allowed: {port}")
            }
            Self::InsecureScheme => formatter.write_str("plain HTTP is not allowed"),
            Self::NoAddresses(host) => {
                write!(formatter, "target host resolved to no address: {host}")
            }
            Self::ResolvedPrivateTarget { host, address } => {
                write!(
                    formatter,
                    "target host {host} resolved to a blocked address {address}"
                )
            }
            Self::DnsLookup { host, message } => {
                write!(
                    formatter,
                    "target host {host} could not be resolved: {message}"
                )
            }
        }
    }
}

impl std::error::Error for PolicyError {}

/// Per-manifest outbound URL policy.
#[derive(Debug, Clone)]
pub struct UrlPolicy {
    allowed_hosts: BTreeSet<String>,
    allow_insecure_loopback: bool,
}

impl UrlPolicy {
    /// Build a policy from normalized allowlist hosts.
    pub fn new(hosts: impl IntoIterator<Item = String>) -> Self {
        let allowed_hosts = hosts
            .into_iter()
            .filter_map(|host| normalize_host(&host))
            .collect();
        Self {
            allowed_hosts,
            allow_insecure_loopback: false,
        }
    }

    /// Policy for a provider manifest's `source_hosts`.
    pub fn from_allowed_hosts(hosts: &[String]) -> Self {
        Self::new(hosts.iter().cloned())
    }

    /// Allow plain HTTP for loopback hosts. Fixture-test plumbing only; this
    /// is reachable through `#[doc(hidden)]` constructors and is never wired
    /// to an environment variable.
    #[doc(hidden)]
    pub fn allow_loopback_for_tests(mut self) -> Self {
        self.allow_insecure_loopback = true;
        self
    }

    /// Loopback-only test policy. This is reachable only through
    /// `#[doc(hidden)]` constructors used by fixture tests; no environment
    /// variable can enable it.
    #[doc(hidden)]
    pub fn test_loopback() -> Self {
        let mut allowed_hosts = BTreeSet::new();
        allowed_hosts.insert(Ipv4Addr::LOCALHOST.to_string());
        Self {
            allowed_hosts,
            allow_insecure_loopback: true,
        }
    }

    /// Whether `host` is in the normalized allowlist.
    pub fn allows_host(&self, host: &str) -> bool {
        normalize_host(host).is_some_and(|normalized| self.allowed_hosts.contains(&normalized))
    }

    /// Validate one outbound URL before any connection is attempted.
    ///
    /// This performs the syntactic, scheme, allowlist, and literal-address
    /// checks. DNS results are checked by [`UrlPolicy::validate_resolved`] in
    /// the pinned resolver.
    pub fn validate(&self, raw: &str) -> Result<Url, PolicyError> {
        let raw = raw.trim();
        let url = Url::parse(raw).map_err(|error| PolicyError::InvalidUrl(error.to_string()))?;

        let loopback_test =
            self.allow_insecure_loopback && url.scheme() == "http" && host_is_loopback(&url);
        match url.scheme() {
            "https" => {}
            "http" if loopback_test => {}
            _ => return Err(PolicyError::NotHttps),
        }

        if !url.username().is_empty() || url.password().is_some() {
            return Err(PolicyError::UserInfo);
        }

        let host = match url.host() {
            Some(Host::Domain(domain)) => {
                let normalized = normalize_host(domain)
                    .ok_or_else(|| PolicyError::InvalidHost(domain.to_string()))?;
                if is_forbidden_hostname(&normalized) {
                    return Err(PolicyError::PrivateTarget(normalized));
                }
                normalized
            }
            Some(Host::Ipv4(address)) => {
                if !(loopback_test && address.is_loopback()) {
                    return Err(PolicyError::PrivateTarget(address.to_string()));
                }
                address.to_string()
            }
            Some(Host::Ipv6(address)) => {
                if !(loopback_test && address.is_loopback()) {
                    return Err(PolicyError::PrivateTarget(address.to_string()));
                }
                address.to_string()
            }
            None => return Err(PolicyError::MissingHost),
        };

        if !self.allowed_hosts.contains(&host) {
            return Err(PolicyError::HostNotAllowed(host));
        }

        if let Some(port) = url.port()
            && !(loopback_test || port == HTTPS_PORT)
        {
            return Err(PolicyError::PortNotAllowed(port));
        }

        Ok(url)
    }

    /// Validate the addresses DNS returned for `host`.
    pub fn validate_resolved(&self, host: &str, addresses: &[IpAddr]) -> Result<(), PolicyError> {
        if addresses.is_empty() {
            return Err(PolicyError::NoAddresses(host.to_string()));
        }

        let allow_loopback = self.allow_insecure_loopback && is_loopback_name(host);
        for address in addresses {
            let public = ip_is_public(*address);
            if !public && !(allow_loopback && address.is_loopback()) {
                return Err(PolicyError::ResolvedPrivateTarget {
                    host: host.to_string(),
                    address: *address,
                });
            }
        }
        Ok(())
    }
}

/// True for a public (globally routable) address.
///
/// `hiraeth_ingest::is_private_host` already rejects loopback, RFC1918,
/// link-local, CGNAT, multicast, unspecified, IPv4-mapped private space, and
/// the common documentation ranges. Add the IPv6 special-use blocks ureq could
/// otherwise reach.
pub fn ip_is_public(ip: IpAddr) -> bool {
    if is_private_host(&ip.to_string()) {
        return false;
    }

    match ip {
        IpAddr::V6(address) => {
            let segments = address.segments();
            let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
            let discard =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
            let benchmarking = segments[0] == 0x2001 && segments[1] == 0x0002;
            !(documentation || discard || benchmarking)
        }
        IpAddr::V4(_) => true,
    }
}

fn is_forbidden_hostname(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
}

fn is_loopback_name(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn host_is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Resolver lookup injected into [`PolicyResolver`] for tests.
#[doc(hidden)]
pub type StaticDns = Arc<BTreeMap<String, Vec<IpAddr>>>;

/// A ureq resolver that validates every address before the connection is made.
///
/// The address list returned here is the list ureq dials, so a DNS answer that
/// changes between policy validation and connection setup cannot redirect the
/// request into a private network.
#[derive(Debug, Clone)]
pub struct PolicyResolver {
    policy: UrlPolicy,
    static_dns: Option<StaticDns>,
}

impl PolicyResolver {
    /// Production resolver using the system DNS resolver.
    pub fn new(policy: UrlPolicy) -> Self {
        Self {
            policy,
            static_dns: None,
        }
    }

    /// Fixture resolver used by tests to model DNS rebinding deterministically.
    #[doc(hidden)]
    pub fn with_static_dns(policy: UrlPolicy, answers: BTreeMap<String, Vec<IpAddr>>) -> Self {
        Self {
            policy,
            static_dns: Some(Arc::new(answers)),
        }
    }

    /// Resolve and filter a host. Public so tests can assert the policy
    /// without constructing a live socket.
    pub fn resolve_host(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, PolicyError> {
        let normalized =
            normalize_host(host).ok_or_else(|| PolicyError::InvalidHost(host.to_string()))?;

        let addresses: Vec<IpAddr> = match &self.static_dns {
            Some(answers) => answers
                .get(&normalized)
                .cloned()
                .ok_or_else(|| PolicyError::NoAddresses(normalized.clone()))?,
            None => (normalized.as_str(), port)
                .to_socket_addrs()
                .map_err(|error| PolicyError::DnsLookup {
                    host: normalized.clone(),
                    message: error.to_string(),
                })?
                .map(|address| address.ip())
                .collect(),
        };

        self.policy.validate_resolved(&normalized, &addresses)?;

        Ok(addresses
            .into_iter()
            .map(|address| SocketAddr::new(address, port))
            .collect())
    }
}

impl ureq::unversioned::resolver::Resolver for PolicyResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        // Re-validate the URI at the last possible moment. This also covers a
        // redirect that somehow bypassed the manual redirect loop.
        self.policy
            .validate(&uri.to_string())
            .map_err(|_| ureq::Error::HostNotFound)?;

        let host = uri.host().ok_or(ureq::Error::HostNotFound)?;
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("https") {
                HTTPS_PORT
            } else {
                80
            });

        let sockets = if self.static_dns.is_some() {
            self.resolve_host(host, port)
                .map_err(|_| ureq::Error::HostNotFound)?
        } else {
            // Use ureq's timeout-aware resolver for production DNS, then apply
            // the same address policy before returning anything dialable.
            let normalized = normalize_host(host).ok_or(ureq::Error::HostNotFound)?;
            let resolved = DefaultResolver::default()
                .resolve(uri, config, timeout)
                .map_err(|_| ureq::Error::HostNotFound)?;
            let sockets = resolved.iter().copied().collect::<Vec<SocketAddr>>();
            let addresses = sockets.iter().map(|socket| socket.ip()).collect::<Vec<_>>();
            self.policy
                .validate_resolved(&normalized, &addresses)
                .map_err(|_| ureq::Error::HostNotFound)?;
            sockets
        };

        let mut resolved = self.empty();
        for address in sockets {
            resolved.push(address);
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::{PolicyError, UrlPolicy, ip_is_public};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn classifies_public_and_blocked_addresses() {
        for public in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(
                ip_is_public(public.parse::<IpAddr>().expect("ip")),
                "{public} must be public"
            );
        }
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "224.0.0.1",
            "0.0.0.0",
            "198.51.100.10",
            "203.0.113.10",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
        ] {
            assert!(
                !ip_is_public(blocked.parse::<IpAddr>().expect("ip")),
                "{blocked} must be blocked"
            );
        }
    }

    #[test]
    fn test_loopback_policy_allows_only_loopback() {
        let policy = UrlPolicy::test_loopback();
        assert!(
            policy
                .validate("http://127.0.0.1:8080/products.json")
                .is_ok()
        );
        assert!(matches!(
            policy.validate("http://10.0.0.1:8080/products.json"),
            Err(PolicyError::NotHttps)
        ));
        assert!(matches!(
            policy.validate("https://10.0.0.1/products.json"),
            Err(PolicyError::PrivateTarget(_))
        ));
    }

    #[test]
    fn loopback_address_is_still_blocked_by_production_policy() {
        let policy = UrlPolicy::new(["127.0.0.1".to_string()]);
        assert!(matches!(
            policy.validate("https://127.0.0.1/books"),
            Err(PolicyError::PrivateTarget(_))
        ));
        assert!(!ip_is_public(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!ip_is_public(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }
}
