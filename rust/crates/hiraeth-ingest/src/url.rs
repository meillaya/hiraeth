//! HTTPS URL and host policy helpers shared by manifest and dataset gates.
//!
//! The ingestion boundary only accepts `https` URLs without userinfo, with a
//! public host, and with a path that is safe to compare against an allowlist
//! prefix. This module deliberately implements the small subset of URL parsing
//! the policy layer needs instead of pulling an HTTP stack into the crate.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// A parsed HTTPS URL reduced to the parts the policy layer compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsUrl {
    pub raw: String,
    pub host: String,
    pub path: String,
}

/// Why a URL is not acceptable to the ingestion boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    Empty,
    NotHttps,
    UserInfo,
    MissingHost,
    InvalidHost,
    UnsafePath,
}

impl UrlError {
    /// Stable code fragment used by typed findings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::NotHttps => "not_https",
            Self::UserInfo => "userinfo",
            Self::MissingHost => "missing_host",
            Self::InvalidHost => "invalid_host",
            Self::UnsafePath => "unsafe_path",
        }
    }
}

/// Parse an HTTPS URL for allowlist validation.
pub fn parse_https(raw: &str) -> Result<HttpsUrl, UrlError> {
    parse_https_inner(raw, true)
}

/// Parse an HTTPS URL for host-only policy checks.
///
/// Cover URLs are commonly percent-encoded by the publisher CDN and are only
/// subject to host allowlisting, so this variant skips the source-path safety
/// rules while still enforcing scheme, userinfo, and host constraints.
pub fn parse_https_host(raw: &str) -> Result<HttpsUrl, UrlError> {
    parse_https_inner(raw, false)
}

fn parse_https_inner(raw: &str, strict_path: bool) -> Result<HttpsUrl, UrlError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(UrlError::Empty);
    }
    let remainder = raw.strip_prefix("https://").ok_or(UrlError::NotHttps)?;
    if remainder.is_empty() {
        return Err(UrlError::MissingHost);
    }

    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    if authority.contains('@') {
        return Err(UrlError::UserInfo);
    }
    if authority.is_empty() {
        return Err(UrlError::MissingHost);
    }

    let host = authority_host(authority).ok_or(UrlError::InvalidHost)?;
    if host.is_empty() {
        return Err(UrlError::MissingHost);
    }
    let path = if strict_path {
        url_path(&remainder[authority_end..])?
    } else {
        relaxed_path(&remainder[authority_end..])
    };

    Ok(HttpsUrl {
        raw: raw.to_string(),
        host,
        path,
    })
}

fn relaxed_path(remainder: &str) -> String {
    if remainder.is_empty() || remainder.starts_with('?') || remainder.starts_with('#') {
        return "/".to_string();
    }
    remainder
        .split(['?', '#'])
        .next()
        .unwrap_or(remainder)
        .to_string()
}

fn authority_host(authority: &str) -> Option<String> {
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, rest) = stripped.split_once(']')?;
        if !rest.is_empty() {
            let port = rest.strip_prefix(':')?;
            validate_port(port)?;
        }
        host
    } else {
        match authority.split_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return None;
                }
                validate_port(port)?;
                host
            }
            None => authority,
        }
    };

    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if !valid_hostname(&normalized) {
        return None;
    }
    Some(normalized)
}

fn validate_port(port: &str) -> Option<()> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse::<u16>().ok().map(|_| ())
}

fn url_path(remainder: &str) -> Result<String, UrlError> {
    if remainder.is_empty() || remainder.starts_with('?') || remainder.starts_with('#') {
        return Ok("/".to_string());
    }
    if !remainder.starts_with('/') {
        return Err(UrlError::UnsafePath);
    }
    let path = remainder
        .split(['?', '#'])
        .next()
        .unwrap_or(remainder)
        .to_string();
    if !safe_path(&path) {
        return Err(UrlError::UnsafePath);
    }
    Ok(path)
}

fn safe_path(path: &str) -> bool {
    if path.contains('\\') || path.contains('%') {
        return false;
    }
    !path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
}

/// Normalize an allowlist host string.
///
/// Returns `None` for values that are not a bare lowercase hostname: schemes,
/// paths, ports, userinfo, whitespace, and bracketed IPv6 literals are all
/// rejected. A single trailing dot is ignored.
pub fn normalize_host(raw: &str) -> Option<String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if !valid_hostname(&host) {
        return None;
    }
    Some(host)
}

fn valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host
        .bytes()
        .any(|byte| !(byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.' || byte == b'_'))
    {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-')
    })
}

/// True when a normalized host points at a private, loopback, link-local,
/// reserved, or otherwise non-public target.
pub fn is_private_host(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => private_v4(address),
        Ok(IpAddr::V6(address)) => private_v6(address),
        Err(_) => false,
    }
}

fn private_v4(address: Ipv4Addr) -> bool {
    let [first, second, third, _] = address.octets();
    matches!(first, 0 | 10 | 127)
        || (first == 100 && (64..=127).contains(&second))
        || (first == 169 && second == 254)
        || (first == 172 && (16..=31).contains(&second))
        || (first == 192 && second == 168)
        || (first == 192 && second == 0 && third == 0)
        || (first == 192 && second == 0 && third == 2)
        || (first == 198 && (second == 18 || second == 19))
        || (first == 198 && second == 51 && third == 100)
        || (first == 203 && second == 0 && third == 113)
        || first >= 224
}

fn private_v6(address: Ipv6Addr) -> bool {
    if address.is_unspecified() || address.is_loopback() {
        return true;
    }
    let first = address.segments()[0];
    if first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80 || first & 0xff00 == 0xff00 {
        return true;
    }
    address
        .to_ipv4_mapped()
        .or_else(|| address.to_ipv4())
        .is_some_and(private_v4)
}

/// True when `host` matches one of the allowlisted host strings.
pub fn host_is_allowed(host: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|candidate| {
        candidate
            .trim()
            .trim_end_matches('.')
            .eq_ignore_ascii_case(host)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        UrlError, host_is_allowed, is_private_host, normalize_host, parse_https, parse_https_host,
    };

    #[test]
    fn accepts_public_https_urls() {
        let url = parse_https("https://store.deepvellum.org/products.json?limit=250").unwrap();
        assert_eq!(url.host, "store.deepvellum.org");
        assert_eq!(url.path, "/products.json");

        let root = parse_https("https://www.example.com").unwrap();
        assert_eq!(root.path, "/");

        let port = parse_https("https://www.example.com:443/books").unwrap();
        assert_eq!(port.host, "www.example.com");
    }

    #[test]
    fn rejects_unsafe_url_shapes() {
        assert_eq!(parse_https(""), Err(UrlError::Empty));
        assert_eq!(
            parse_https("http://www.example.com"),
            Err(UrlError::NotHttps)
        );
        assert_eq!(
            parse_https("https://user@www.example.com"),
            Err(UrlError::UserInfo)
        );
        assert_eq!(parse_https("https:///books"), Err(UrlError::MissingHost));
        assert_eq!(
            parse_https("https://www.example.com/a/../b"),
            Err(UrlError::UnsafePath)
        );
        assert_eq!(
            parse_https("https://www.example.com/%2e%2e/b"),
            Err(UrlError::UnsafePath)
        );
    }

    #[test]
    fn host_only_parsing_allows_encoded_cover_paths() {
        let url = parse_https_host(
            "https://images.squarespace-cdn.com/content/Blackie+%26+Co.+-+9781961341722.jpg",
        )
        .expect("cover URL parses");
        assert_eq!(url.host, "images.squarespace-cdn.com");
        assert_eq!(
            parse_https("https://images.squarespace-cdn.com/a%20b.jpg"),
            Err(UrlError::UnsafePath)
        );
    }

    #[test]
    fn normalizes_allowlist_hosts() {
        assert_eq!(
            normalize_host("  WWW.Example.COM. ").as_deref(),
            Some("www.example.com")
        );
        assert_eq!(normalize_host("https://www.example.com"), None);
        assert_eq!(normalize_host("www.example.com:443"), None);
        assert_eq!(normalize_host("www.example.com/path"), None);
    }

    #[test]
    fn detects_private_and_reserved_hosts() {
        for host in [
            "localhost",
            "127.0.0.1",
            "10.1.2.3",
            "172.20.0.1",
            "192.168.1.2",
            "169.254.169.254",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_private_host(host), "{host} should be private");
        }
        for host in ["www.example.com", "8.8.8.8", "2606:4700::1111"] {
            assert!(!is_private_host(host), "{host} should be public");
        }
    }

    #[test]
    fn matches_allowlisted_hosts_case_insensitively() {
        let allowed = vec!["www.example.com".to_string()];
        assert!(host_is_allowed("WWW.EXAMPLE.COM", &allowed));
        assert!(!host_is_allowed("example.com", &allowed));
    }
}
