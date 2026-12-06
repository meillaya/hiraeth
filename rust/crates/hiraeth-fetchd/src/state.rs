//! Shared axum application state.

use std::sync::Arc;

use hiraeth_fetch::adapters::{MAX_PAGES, Pacer, SystemPacer};
use hiraeth_fetch::hmac::HmacAuthenticator;
use hiraeth_fetch::http::{FetchClient, FetchLimits};
use hiraeth_fetch::manifest::{ManifestExt, ManifestRegistry, ProviderManifest};
use hiraeth_fetch::obscura::ObscuraClient;
use hiraeth_fetch::policy::UrlPolicy;

use crate::config::ServerConfig;

/// Immutable state cloned into each request.
#[derive(Clone)]
pub struct AppState {
    pub manifests: Arc<ManifestRegistry>,
    pub fetch_limits: FetchLimits,
    pub obscura: Option<Arc<ObscuraClient>>,
    pub max_request_bytes: usize,
    pub pacer: Arc<dyn Pacer>,
    pub max_pages: u32,
    pub detail_limit: usize,
    auth: Option<HmacAuthenticator>,
    test_loopback: bool,
}

impl AppState {
    /// Build state from resolved configuration.
    pub fn new(config: ServerConfig) -> Self {
        let auth = config
            .token
            .map(|token| HmacAuthenticator::new(token, config.hmac_skew_seconds));
        Self {
            manifests: Arc::new(config.manifests),
            fetch_limits: config.fetch_limits,
            obscura: config.obscura.map(Arc::new),
            max_request_bytes: config.max_request_bytes,
            pacer: Arc::new(SystemPacer),
            max_pages: config.max_pages,
            detail_limit: config.detail_limit,
            auth,
            test_loopback: false,
        }
    }

    /// Fixture-test constructor: no environment, explicit token/manifests.
    ///
    /// `test_loopback` is only used by tests; production always builds through
    /// [`Self::new`] from a [`ServerConfig`].
    #[doc(hidden)]
    pub fn for_tests(
        manifests: ManifestRegistry,
        token: Option<String>,
        test_loopback: bool,
    ) -> Self {
        let auth = token.map(|token| HmacAuthenticator::new(token, 300));
        Self {
            manifests: Arc::new(manifests),
            fetch_limits: FetchLimits::default(),
            obscura: None,
            max_request_bytes: 1024 * 1024,
            pacer: Arc::new(SystemPacer),
            max_pages: MAX_PAGES,
            detail_limit: 120,
            auth,
            test_loopback,
        }
    }

    /// Attach a fake/real Obscura client in tests.
    #[doc(hidden)]
    pub fn with_obscura(mut self, obscura: ObscuraClient) -> Self {
        self.obscura = Some(Arc::new(obscura));
        self
    }

    /// Verifier when a token is configured.
    pub fn authenticator(&self) -> Option<&HmacAuthenticator> {
        self.auth.as_ref()
    }

    /// True when request signing is configured.
    pub fn auth_configured(&self) -> bool {
        self.auth.is_some()
    }

    /// Build a fetch client scoped to one manifest's allowlist.
    ///
    /// In production this is always the HTTPS-only client. The loopback mode
    /// is reachable only via the hidden test constructor above.
    pub fn fetch_client(&self, manifest: &ProviderManifest) -> FetchClient {
        let policy = UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts());
        if self.test_loopback {
            FetchClient::test_loopback(policy, self.fetch_limits.clone())
        } else {
            FetchClient::new(policy, self.fetch_limits.clone())
        }
    }
}
