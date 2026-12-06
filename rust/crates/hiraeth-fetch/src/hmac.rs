//! Timestamped HMAC-SHA256 verification for the fetch service.
//!
//! The wire contract matches the Python sidecar and the Elixir
//! `Hiraeth.Ingestion.SidecarClient`:
//!
//! ```text
//! x-hiraeth-timestamp: <unix seconds, ASCII decimal>
//! x-hiraeth-signature: <lowercase hex HMAC-SHA256>
//! message            = <timestamp> "." <raw request body>
//! ```
//!
//! Verification is constant time: the expected tag is compared through
//! `Mac::verify_slice`, which uses the underlying digest crate's constant-time
//! equality. The timestamp is checked before the MAC so replayed requests are
//! rejected even when an attacker guesses the body.

use std::fmt;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Header carrying the signing timestamp.
pub const TIMESTAMP_HEADER: &str = "x-hiraeth-timestamp";
/// Header carrying the hexadecimal signature.
pub const SIGNATURE_HEADER: &str = "x-hiraeth-signature";
/// Default accepted clock skew, matching the sidecar's 300-second window.
pub const DEFAULT_MAX_SKEW_SECONDS: u64 = 300;
/// Hex length of an HMAC-SHA256 tag.
const SIGNATURE_HEX_LEN: usize = 64;

/// Why a request signature was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HmacError {
    /// No secret is configured, so no request can be authenticated.
    MissingSecret,
    /// The timestamp header is absent or empty.
    MissingTimestamp,
    /// The signature header is absent or empty.
    MissingSignature,
    /// The timestamp is not an unsigned decimal integer.
    MalformedTimestamp,
    /// The signature is not a 64-character hexadecimal SHA-256 tag.
    MalformedSignature,
    /// The timestamp is outside the accepted skew window.
    StaleTimestamp,
    /// The MAC did not match the raw body.
    InvalidSignature,
}

impl HmacError {
    /// Stable machine code for logs. Never includes the signature or secret.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingSecret => "missing_secret",
            Self::MissingTimestamp => "missing_timestamp",
            Self::MissingSignature => "missing_signature",
            Self::MalformedTimestamp => "malformed_timestamp",
            Self::MalformedSignature => "malformed_signature",
            Self::StaleTimestamp => "stale_timestamp",
            Self::InvalidSignature => "invalid_signature",
        }
    }
}

impl fmt::Display for HmacError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MissingSecret => "no request-signing secret is configured",
            Self::MissingTimestamp => "timestamp header is missing",
            Self::MissingSignature => "signature header is missing",
            Self::MalformedTimestamp => "timestamp header is malformed",
            Self::MalformedSignature => "signature header is malformed",
            Self::StaleTimestamp => "timestamp header is outside the allowed skew window",
            Self::InvalidSignature => "request signature is invalid",
        })
    }
}

impl std::error::Error for HmacError {}

/// Current Unix time in whole seconds.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Sign a timestamp and raw body, returning lowercase hex.
///
/// This is the inverse of [`verify`] and exists for tests and operators; the
/// service itself only verifies.
pub fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts keys of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    hex_lower(&mac.finalize().into_bytes())
}

/// Verify a timestamped HMAC against `now_unix` and `max_skew_seconds`.
///
/// The timestamp is parsed strictly (ASCII digits only), checked for skew, and
/// only then compared with the signature. `signature` may use uppercase or
/// lowercase hex, matching the sidecar's `.lower()` comparison.
pub fn verify(
    secret: &str,
    timestamp: &str,
    signature: &str,
    body: &[u8],
    now_unix: u64,
    max_skew_seconds: u64,
) -> Result<(), HmacError> {
    if secret.is_empty() {
        return Err(HmacError::MissingSecret);
    }
    if timestamp.is_empty() {
        return Err(HmacError::MissingTimestamp);
    }
    if signature.is_empty() {
        return Err(HmacError::MissingSignature);
    }

    let signed_at = parse_timestamp(timestamp)?;
    if now_unix.abs_diff(signed_at) > max_skew_seconds {
        return Err(HmacError::StaleTimestamp);
    }

    let provided = decode_hex_signature(signature)?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts keys of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&provided)
        .map_err(|_| HmacError::InvalidSignature)
}

/// Configured verifier used by the server middleware.
#[derive(Debug, Clone)]
pub struct HmacAuthenticator {
    secret: String,
    max_skew_seconds: u64,
}

impl HmacAuthenticator {
    /// Build a verifier. The caller decides whether an empty secret means the
    /// endpoint is disabled or misconfigured; verification always rejects it.
    pub fn new(secret: impl Into<String>, max_skew_seconds: u64) -> Self {
        Self {
            secret: secret.into(),
            max_skew_seconds,
        }
    }

    /// Verify a request at `now_unix`.
    pub fn verify(
        &self,
        timestamp: &str,
        signature: &str,
        body: &[u8],
        now_unix: u64,
    ) -> Result<(), HmacError> {
        verify(
            &self.secret,
            timestamp,
            signature,
            body,
            now_unix,
            self.max_skew_seconds,
        )
    }

    /// Verify a request at the current clock.
    pub fn verify_now(
        &self,
        timestamp: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<(), HmacError> {
        self.verify(timestamp, signature, body, unix_now())
    }
}

fn parse_timestamp(raw: &str) -> Result<u64, HmacError> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(HmacError::MalformedTimestamp);
    }
    raw.parse::<u64>()
        .map_err(|_| HmacError::MalformedTimestamp)
}

fn decode_hex_signature(raw: &str) -> Result<[u8; 32], HmacError> {
    if raw.len() != SIGNATURE_HEX_LEN {
        return Err(HmacError::MalformedSignature);
    }

    let bytes = raw.as_bytes();
    let mut output = [0u8; 32];
    for (index, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let high = hex_value(chunk[0]).ok_or(HmacError::MalformedSignature)?;
        let low = hex_value(chunk[1]).ok_or(HmacError::MalformedSignature)?;
        output[index] = (high << 4) | low;
    }
    Ok(output)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{HmacError, SIGNATURE_HEX_LEN, decode_hex_signature, sign, verify};

    const SECRET: &str = "fixture-secret";
    const NOW: u64 = 1_700_000_000;

    #[test]
    fn accepts_a_valid_signature() {
        let timestamp = NOW.to_string();
        let body = br#"{"provider":"deep_vellum_official_store"}"#;
        let signature = sign(SECRET, &timestamp, body);

        assert_eq!(signature.len(), SIGNATURE_HEX_LEN);
        assert_eq!(
            verify(SECRET, &timestamp, &signature, body, NOW, 300),
            Ok(())
        );
    }

    #[test]
    fn matches_the_python_sidecar_wire_vector() {
        // Cross-checked against hmac.new(secret, timestamp + b"." + body, sha256).
        assert_eq!(
            sign(
                SECRET,
                "1700000000",
                br#"{"provider":"deep_vellum_official_store"}"#
            ),
            "064d95ef9bcc292a2e9c1c86768e208f957c31f5c30fcdcf2d49cf5d9135f60b"
        );
    }

    #[test]
    fn accepts_uppercase_hex_and_the_skew_boundary() {
        let timestamp = (NOW - 300).to_string();
        let body = b"body";
        let signature = sign(SECRET, &timestamp, body).to_ascii_uppercase();

        assert_eq!(
            verify(SECRET, &timestamp, &signature, body, NOW, 300),
            Ok(())
        );
    }

    #[test]
    fn rejects_a_tampered_body() {
        let timestamp = NOW.to_string();
        let signature = sign(SECRET, &timestamp, b"original");

        assert_eq!(
            verify(SECRET, &timestamp, &signature, b"tampered", NOW, 300),
            Err(HmacError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_a_wrong_secret() {
        let timestamp = NOW.to_string();
        let signature = sign(SECRET, &timestamp, b"body");

        assert_eq!(
            verify("other-secret", &timestamp, &signature, b"body", NOW, 300),
            Err(HmacError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_stale_and_future_timestamps() {
        let body = b"body";
        for timestamp in [NOW - 301, NOW + 301] {
            let timestamp = timestamp.to_string();
            let signature = sign(SECRET, &timestamp, body);
            assert_eq!(
                verify(SECRET, &timestamp, &signature, body, NOW, 300),
                Err(HmacError::StaleTimestamp)
            );
        }
    }

    #[test]
    fn rejects_malformed_timestamp_forms() {
        let body = b"body";
        for timestamp in ["", " ", "-1", "1.0", "1700000000 ", "+1700000000", "abc"] {
            let signature = sign(SECRET, timestamp, body);
            assert!(
                matches!(
                    verify(SECRET, timestamp, &signature, body, NOW, 300),
                    Err(HmacError::MissingTimestamp | HmacError::MalformedTimestamp)
                ),
                "timestamp {timestamp:?} must be rejected"
            );
        }
    }

    #[test]
    fn rejects_malformed_signatures() {
        let timestamp = NOW.to_string();
        let body = b"body";
        let valid = sign(SECRET, &timestamp, body);

        for signature in [
            "0".repeat(63),
            "0".repeat(65),
            "z".repeat(64),
            format!("{valid}00"),
        ] {
            assert_eq!(
                verify(SECRET, &timestamp, &signature, body, NOW, 300),
                Err(HmacError::MalformedSignature),
                "signature {signature:?} must be malformed"
            );
        }
    }

    #[test]
    fn rejects_missing_headers_and_secret() {
        let timestamp = NOW.to_string();
        let signature = sign(SECRET, &timestamp, b"body");

        assert_eq!(
            verify(SECRET, "", &signature, b"body", NOW, 300),
            Err(HmacError::MissingTimestamp)
        );
        assert_eq!(
            verify(SECRET, &timestamp, "", b"body", NOW, 300),
            Err(HmacError::MissingSignature)
        );
        assert_eq!(
            verify("", &timestamp, &signature, b"body", NOW, 300),
            Err(HmacError::MissingSecret)
        );
    }

    #[test]
    fn hex_decoder_is_strict() {
        assert!(decode_hex_signature(&"a".repeat(64)).is_ok());
        assert_eq!(
            decode_hex_signature(&"a".repeat(64).to_ascii_uppercase()),
            decode_hex_signature(&"a".repeat(64))
        );
    }
}
