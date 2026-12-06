//! Environment-driven configuration for `hiraeth-fetchd`.
//!
//! Secrets are read once and never logged. The token is optional at startup so
//! an operator can see `/ready` report `missing_token` instead of a crash, but
//! every data endpoint rejects requests while it is unset.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use hiraeth_fetch::http::FetchLimits;
use hiraeth_fetch::manifest::{DEFAULT_MAX_BODY_BYTES, ManifestRegistry};
use hiraeth_fetch::obscura::ObscuraClient;

/// Default loopback bind.
pub const DEFAULT_BIND: &str = "127.0.0.1:8000";
/// Default request-body cap for the JSON endpoints.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Default accepted clock skew.
pub const DEFAULT_HMAC_SKEW_SECONDS: u64 = 300;
/// Default provider fetch timeout.
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
/// Default per-provider pagination safety cap.
pub const DEFAULT_MAX_PAGES: u32 = 100;
/// Default optional detail-enrichment cap per provider.
pub const DEFAULT_DETAIL_LIMIT: usize = 120;

/// Fully resolved server configuration.
#[derive(Clone)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub token: Option<String>,
    pub manifests: ManifestRegistry,
    pub fetch_limits: FetchLimits,
    pub obscura: Option<ObscuraClient>,
    pub max_request_bytes: usize,
    pub hmac_skew_seconds: u64,
    pub max_pages: u32,
    pub detail_limit: usize,
}

impl ServerConfig {
    /// Resolve configuration from the process environment.
    pub fn from_env() -> Result<Self> {
        let bind = std::env::var("FETCHD_BIND")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BIND.to_string())
            .parse::<SocketAddr>()
            .context("FETCHD_BIND must be a socket address, for example 127.0.0.1:8000")?;

        let token = read_token();
        let manifests_dir = resolve_manifests_dir()?;
        let manifests = ManifestRegistry::load_dir(&manifests_dir)
            .with_context(|| format!("load provider manifests from {}", manifests_dir.display()))?;

        let timeout_seconds =
            read_u64("FETCHD_TIMEOUT_SECONDS", DEFAULT_TIMEOUT_SECONDS).clamp(1, 300);
        let max_body_bytes = read_u64("FETCHD_MAX_BODY_BYTES", DEFAULT_MAX_BODY_BYTES)
            .clamp(1024, DEFAULT_MAX_BODY_BYTES);
        let max_request_bytes =
            read_u64("FETCHD_MAX_REQUEST_BYTES", DEFAULT_MAX_REQUEST_BYTES as u64)
                .clamp(1024, 16 * 1024 * 1024) as usize;
        let hmac_skew_seconds =
            read_u64("FETCHD_HMAC_SKEW_SECONDS", DEFAULT_HMAC_SKEW_SECONDS).clamp(1, 3600);
        let max_pages =
            read_u64("FETCHD_MAX_PAGES", DEFAULT_MAX_PAGES as u64).clamp(1, 1000) as u32;
        let detail_limit =
            read_u64("FETCHD_DETAIL_LIMIT", DEFAULT_DETAIL_LIMIT as u64).clamp(0, 10_000) as usize;

        let fetch_limits = FetchLimits {
            max_body_bytes,
            timeout: Duration::from_secs(timeout_seconds),
            max_redirects: 5,
        };

        let obscura = ObscuraClient::from_env().context("read OBSCURA_BIN")?;

        Ok(Self {
            bind,
            token,
            manifests,
            fetch_limits,
            obscura,
            max_request_bytes,
            hmac_skew_seconds,
            max_pages,
            detail_limit,
        })
    }
}

/// `FETCHD_TOKEN` is canonical; the old sidecar variable is accepted during
/// the strangler migration. An empty value is treated as unset.
fn read_token() -> Option<String> {
    for key in ["FETCHD_TOKEN", "HIRAETH_SIDECAR_TOKEN"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn read_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn resolve_manifests_dir() -> Result<PathBuf> {
    for key in ["FETCHD_MANIFESTS_DIR", "HIRAETH_PROVIDER_MANIFESTS_DIR"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value);
            if path.is_dir() {
                return Ok(path);
            }
            anyhow::bail!(
                "{key} points at {} which is not a directory",
                path.display()
            );
        }
    }

    let mut candidates = Vec::new();
    if let Ok(current) = std::env::current_dir() {
        candidates.push(current.join("priv/catalog_sources/provider_manifests"));
        candidates.push(current.join("../priv/catalog_sources/provider_manifests"));
        candidates.push(current.join("../../priv/catalog_sources/provider_manifests"));
    }
    candidates.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../priv/catalog_sources/provider_manifests"),
    );

    for candidate in candidates {
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }

    anyhow::bail!(
        "no provider manifests found; set FETCHD_MANIFESTS_DIR or HIRAETH_PROVIDER_MANIFESTS_DIR"
    )
}
