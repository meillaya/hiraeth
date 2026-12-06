//! HTTPS-only provider HTTP client with SSRF enforcement and bounded bodies.
//!
//! One logical fetch may follow redirects, but every hop is re-parsed and
//! re-validated against the manifest allowlist. The ureq agent is built with
//! [`crate::policy::PolicyResolver`], so DNS answers are filtered before the
//! socket connects and a rebinding answer cannot be swapped in later.
//!
//! Limits are deliberately enforced below the provider's own `max_bytes`:
//! [`crate::manifest::DEFAULT_MAX_BODY_BYTES`] is a hard service ceiling.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;

use crate::manifest::{DEFAULT_MAX_BODY_BYTES, ManifestExt, ProviderManifest};
use crate::policy::{PolicyError, PolicyResolver, UrlPolicy};

/// Content families an adapter or detail parser will accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedContent {
    /// `application/json` or a `+json` media type.
    Json,
    /// `text/html` or `application/xhtml+xml`.
    Html,
}

impl ExpectedContent {
    fn accepts(self, mime: &str) -> bool {
        match self {
            Self::Json => {
                mime == "application/json" || mime == "text/json" || mime.ends_with("+json")
            }
            Self::Html => mime == "text/html" || mime == "application/xhtml+xml",
        }
    }
}

/// Why an outbound fetch failed.
#[derive(Debug)]
pub enum FetchError {
    /// The URL or resolved address failed policy.
    Policy(PolicyError),
    /// Transport, TLS, DNS, or timeout failure.
    Network(String),
    /// The origin answered with a non-success status.
    HttpStatus(u16),
    /// The response body exceeded the effective cap.
    TooLarge { limit: u64 },
    /// The origin did not send a content type.
    MissingContentType,
    /// The origin sent a content type the caller cannot parse.
    ContentTypeNotAllowed(String),
    /// The redirect chain exceeded the configured maximum.
    RedirectLimit,
    /// A redirect response lacked a usable `Location` header.
    MissingRedirectLocation,
    /// A redirect `Location` could not be joined to the current URL.
    InvalidRedirect(String),
    /// Reading the bounded body failed.
    BodyRead(String),
}

impl FetchError {
    /// True when the failure is a URL/address policy rejection.
    pub fn is_blocked_target(&self) -> bool {
        matches!(self, Self::Policy(_))
    }

    /// True when the response was larger than the effective cap.
    pub fn is_too_large(&self) -> bool {
        matches!(self, Self::TooLarge { .. })
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy(error) => write!(formatter, "outbound target rejected: {error}"),
            Self::Network(message) => write!(formatter, "network failure: {message}"),
            Self::HttpStatus(status) => write!(formatter, "origin returned HTTP {status}"),
            Self::TooLarge { limit } => {
                write!(formatter, "response body exceeds the {limit}-byte cap")
            }
            Self::MissingContentType => formatter.write_str("origin did not send a content type"),
            Self::ContentTypeNotAllowed(mime) => {
                write!(formatter, "origin content type is not accepted: {mime}")
            }
            Self::RedirectLimit => formatter.write_str("redirect limit exceeded"),
            Self::MissingRedirectLocation => {
                formatter.write_str("redirect response did not include a Location header")
            }
            Self::InvalidRedirect(message) => {
                write!(formatter, "redirect location is invalid: {message}")
            }
            Self::BodyRead(message) => write!(formatter, "response body read failed: {message}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<PolicyError> for FetchError {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error)
    }
}

/// Timeout, redirect, and size budget for one fetch.
#[derive(Debug, Clone)]
pub struct FetchLimits {
    /// Per-request body cap. Clamped to [`DEFAULT_MAX_BODY_BYTES`].
    pub max_body_bytes: u64,
    /// Whole-operation timeout, including redirects and body read.
    pub timeout: Duration,
    /// Maximum redirect hops.
    pub max_redirects: u32,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            timeout: Duration::from_secs(30),
            max_redirects: 5,
        }
    }
}

impl FetchLimits {
    /// Effective body cap, never above the service ceiling.
    pub fn effective_max_body_bytes(&self) -> u64 {
        self.max_body_bytes.clamp(1, DEFAULT_MAX_BODY_BYTES)
    }
}

/// A bounded, validated HTTP response.
#[derive(Debug, Clone)]
pub struct FetchResponse {
    /// Correlation id also sent to the origin as `x-request-id`.
    pub request_id: String,
    /// HTTP status (always 2xx for a returned response).
    pub status: u16,
    /// Final URL after redirects.
    pub final_url: Url,
    /// Raw `Content-Type` header.
    pub content_type: Option<String>,
    /// Response bytes, capped at the effective body limit.
    pub body: Vec<u8>,
    /// Number of redirect hops followed.
    pub redirects: u32,
}

impl FetchResponse {
    /// Body as UTF-8, replacing invalid sequences.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Parse the body as JSON.
    pub fn json(&self) -> Result<serde_json::Value, FetchError> {
        serde_json::from_slice(&self.body).map_err(|error| FetchError::BodyRead(error.to_string()))
    }
}

/// The outbound HTTP surface adapters depend on.
///
/// Adapters take `&dyn HttpFetcher` so fixture tests can exercise parsing
/// without a socket while server tests exercise the real client.
pub trait HttpFetcher: Send + Sync {
    /// Fetch one URL, enforcing the policy bound to this fetcher.
    fn get(&self, url: &str, expected: ExpectedContent) -> Result<FetchResponse, FetchError>;
}

/// HTTPS-only provider client.
#[derive(Debug, Clone)]
pub struct FetchClient {
    agent: ureq::Agent,
    policy: UrlPolicy,
    limits: FetchLimits,
}

impl FetchClient {
    /// Build a client for one manifest allowlist.
    pub fn new(policy: UrlPolicy, limits: FetchLimits) -> Self {
        let agent = build_agent(policy.clone(), &limits);
        Self {
            agent,
            policy,
            limits,
        }
    }

    /// Build a client from a provider manifest's `source_hosts`.
    pub fn from_manifest(manifest: &ProviderManifest, limits: FetchLimits) -> Self {
        Self::new(
            UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts()),
            limits,
        )
    }

    /// Loopback-only client for fixture tests.
    ///
    /// The plain-HTTP allowance is compile-time reachable from this
    /// `#[doc(hidden)]` constructor only; environment configuration cannot
    /// turn it on.
    #[doc(hidden)]
    pub fn test_loopback(policy: UrlPolicy, limits: FetchLimits) -> Self {
        let policy = policy.allow_loopback_for_tests();
        let agent = build_agent(policy.clone(), &limits);
        Self {
            agent,
            policy,
            limits,
        }
    }

    /// Policy used by this client.
    pub fn policy(&self) -> &UrlPolicy {
        &self.policy
    }

    /// Validate a URL without fetching it.
    pub fn validate_url(&self, url: &str) -> Result<Url, FetchError> {
        self.policy.validate(url).map_err(FetchError::from)
    }
}

impl HttpFetcher for FetchClient {
    fn get(&self, url: &str, expected: ExpectedContent) -> Result<FetchResponse, FetchError> {
        let request_id = new_request_id();
        let cap = self.limits.effective_max_body_bytes();
        let mut current = self.policy.validate(url)?;
        let mut redirects = 0u32;

        loop {
            let response = self
                .agent
                .get(current.as_str())
                .header("x-request-id", &request_id)
                .call();

            let mut response = match response {
                Ok(response) => response,
                Err(error) => return Err(map_ureq_error(error)),
            };

            let status = response.status().as_u16();

            if (300..400).contains(&status) {
                if redirects >= self.limits.max_redirects {
                    return Err(FetchError::RedirectLimit);
                }
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .ok_or(FetchError::MissingRedirectLocation)?;
                let next = current
                    .join(location)
                    .map_err(|error| FetchError::InvalidRedirect(error.to_string()))?;
                current = self.policy.validate(next.as_str())?;
                redirects += 1;
                continue;
            }

            if !(200..300).contains(&status) {
                return Err(FetchError::HttpStatus(status));
            }

            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);

            let mime = content_type
                .as_deref()
                .map(|value| {
                    value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                })
                .ok_or(FetchError::MissingContentType)?;
            if !expected.accepts(&mime) {
                return Err(FetchError::ContentTypeNotAllowed(mime));
            }

            let content_length = response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            if content_length.is_some_and(|length| length > cap) {
                return Err(FetchError::TooLarge { limit: cap });
            }

            let body = response
                .body_mut()
                .with_config()
                .limit(cap)
                .read_to_vec()
                .map_err(map_ureq_body_error)?;

            return Ok(FetchResponse {
                request_id,
                status,
                final_url: current,
                content_type,
                body,
                redirects,
            });
        }
    }
}

fn build_agent(policy: UrlPolicy, limits: &FetchLimits) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(limits.timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent("HiraethFetch/0.1")
        .build();

    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        PolicyResolver::new(policy),
    )
}

fn map_ureq_error(error: ureq::Error) -> FetchError {
    match error {
        ureq::Error::BodyExceedsLimit(limit) => FetchError::TooLarge { limit },
        ureq::Error::Timeout(_) => FetchError::Network("timed out".to_string()),
        ureq::Error::HostNotFound => FetchError::Network("host not found".to_string()),
        ureq::Error::StatusCode(status) => FetchError::HttpStatus(status),
        other => FetchError::Network(other.to_string()),
    }
}

fn map_ureq_body_error(error: ureq::Error) -> FetchError {
    match error {
        ureq::Error::BodyExceedsLimit(limit) => FetchError::TooLarge { limit },
        ureq::Error::Timeout(_) => FetchError::Network("timed out while reading body".to_string()),
        other => FetchError::BodyRead(other.to_string()),
    }
}

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generate a short, unique request id for logs and upstream correlation.
pub fn new_request_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let sequence = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("req-{millis:x}-{sequence:x}")
}

#[cfg(test)]
mod tests {
    use super::{ExpectedContent, FetchError, FetchLimits, new_request_id};

    #[test]
    fn content_types_are_family_checked() {
        assert!(ExpectedContent::Json.accepts("application/json"));
        assert!(ExpectedContent::Json.accepts("application/ld+json"));
        assert!(!ExpectedContent::Json.accepts("text/html"));
        assert!(ExpectedContent::Html.accepts("text/html"));
        assert!(ExpectedContent::Html.accepts("application/xhtml+xml"));
        assert!(!ExpectedContent::Html.accepts("application/json"));
    }

    #[test]
    fn limits_never_exceed_the_service_ceiling() {
        let limits = FetchLimits {
            max_body_bytes: u64::MAX,
            ..FetchLimits::default()
        };
        assert_eq!(
            limits.effective_max_body_bytes(),
            crate::manifest::DEFAULT_MAX_BODY_BYTES
        );
    }

    #[test]
    fn request_ids_are_unique_and_prefix_stable() {
        let first = new_request_id();
        let second = new_request_id();
        assert!(first.starts_with("req-"));
        assert_ne!(first, second);
    }

    #[test]
    fn fetch_errors_expose_policy_and_size_categories() {
        let blocked = FetchError::Policy(crate::policy::PolicyError::NotHttps);
        assert!(blocked.is_blocked_target());
        assert!(!blocked.is_too_large());

        let large = FetchError::TooLarge { limit: 10 };
        assert!(large.is_too_large());
        assert!(!large.is_blocked_target());
    }
}
