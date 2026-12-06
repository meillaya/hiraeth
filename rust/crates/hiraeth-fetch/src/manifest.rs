//! Provider manifest policy for the fetch service.
//!
//! The typed model, directory loader, and validation gate already live in
//! [`hiraeth_ingest::manifest`]. Re-declaring that JSON contract here would let
//! the ingestion gate and the fetch service drift, so this module re-exports
//! the shared types and adds only the fetch-side view:
//!
//! - [`ManifestRegistry`] loads a directory, rejects validation findings, and
//!   resolves a provider slug to its manifest.
//! - [`ManifestExt`] is the small trait adapters use so provider-specific
//!   choices stay table-driven from the manifest rather than hardcoded.
//!
//! Unknown JSON fields are preserved by the shared type, as the manifest
//! contract grows over time.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use hiraeth_ingest::manifest::{
    ApiConfig, CoverSource, LoadedManifest, ManifestCode, ManifestFinding, ProviderManifest,
    RateLimit, SourceHandlePattern, SourceMode, SpiderConfig, load_dir as load_manifest_dir,
    load_file as load_manifest_file, validate as validate_manifest,
    validate_all as validate_manifests,
};
pub use hiraeth_ingest::url::{host_is_allowed, is_private_host, normalize_host};

/// Hard response-body ceiling for the fetch service.
///
/// Individual manifests may declare a smaller cap; they can never raise the
/// service above this ceiling. Several checked-in manifests declare larger
/// provider-side caps (15-100 MB); those are clamped here until an explicit
/// budget decision raises the service ceiling.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 10 * 1024 * 1024;

/// Declared versus effective response cap for one manifest.
///
/// The service deliberately caps every provider at the 10 MiB ceiling. Expose
/// the clamp instead of silently lowering a manifest's declared number so the
/// startup log and `/health` can report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyCap {
    pub declared: u64,
    pub effective: u64,
}

impl BodyCap {
    /// True when the service ceiling lowered the declared provider cap.
    pub const fn clamped(self) -> bool {
        self.effective < self.declared
    }
}

/// The API adapter families understood by the fetch service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApiKind {
    Shopify,
    Woocommerce,
    Wordpress,
    Squarespace,
}

impl ApiKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shopify => "shopify",
            Self::Woocommerce => "woocommerce",
            Self::Wordpress => "wordpress",
            Self::Squarespace => "squarespace",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "shopify" => Some(Self::Shopify),
            "woocommerce" => Some(Self::Woocommerce),
            "wordpress" => Some(Self::Wordpress),
            "squarespace" => Some(Self::Squarespace),
            _ => None,
        }
    }
}

/// Fetch-side convenience accessors over the shared manifest type.
///
/// Keeping these in a trait means adapters depend on a narrow view instead of
/// copying manifest fields into another struct.
pub trait ManifestExt {
    /// Human-readable provider name, falling back to the provider slug.
    fn provider_name(&self) -> &str;

    /// Publisher label used on normalized records.
    ///
    /// The sidecar's secure mode derived this from `name`; do the same so
    /// records never land under the provider slug.
    fn publisher_name(&self) -> &str;

    /// Declared source mode when it is valid.
    fn fetch_mode(&self) -> Option<SourceMode>;

    /// Declared API adapter family.
    fn api_kind(&self) -> Option<ApiKind>;

    /// Effective response cap: the manifest cap clamped to the service ceiling.
    fn effective_max_bytes(&self) -> u64;

    /// Declared and effective body cap, including whether it was clamped.
    fn body_cap(&self) -> BodyCap;

    /// Minimum delay between paginated/detail requests.
    fn min_delay(&self) -> Duration;

    /// Declared provider concurrency ceiling. Adapters fetch sequentially, so
    /// the effective concurrency is always 1 and never exceeds this value.
    fn max_concurrency(&self) -> u32;

    /// Normalized, deduplicated and sorted source hosts.
    fn allowed_source_hosts(&self) -> Vec<String>;
}

impl ManifestExt for ProviderManifest {
    fn provider_name(&self) -> &str {
        self.name.as_deref().unwrap_or(self.provider.as_str())
    }

    fn publisher_name(&self) -> &str {
        self.provider_name()
    }

    fn fetch_mode(&self) -> Option<SourceMode> {
        self.effective_source_mode()
    }

    fn api_kind(&self) -> Option<ApiKind> {
        self.api
            .as_ref()
            .and_then(|api| api.api_type.as_deref())
            .and_then(ApiKind::parse)
    }

    fn effective_max_bytes(&self) -> u64 {
        self.body_cap().effective
    }

    fn body_cap(&self) -> BodyCap {
        let declared = self
            .rate_limit
            .as_ref()
            .and_then(|limit| limit.max_bytes)
            .unwrap_or(DEFAULT_MAX_BODY_BYTES)
            .max(1);
        BodyCap {
            declared,
            effective: declared.min(DEFAULT_MAX_BODY_BYTES),
        }
    }

    fn min_delay(&self) -> Duration {
        let millis = self
            .rate_limit
            .as_ref()
            .and_then(|limit| limit.min_delay_ms)
            .unwrap_or(0);
        Duration::from_millis(millis)
    }

    fn max_concurrency(&self) -> u32 {
        self.rate_limit
            .as_ref()
            .and_then(|limit| limit.max_concurrency)
            .unwrap_or(1)
            .clamp(1, u32::MAX as u64) as u32
    }

    fn allowed_source_hosts(&self) -> Vec<String> {
        let mut hosts = BTreeSet::new();
        for host in &self.source_hosts {
            if let Some(normalized) = normalize_host(host) {
                hosts.insert(normalized);
            }
        }
        hosts.into_iter().collect()
    }
}

/// One manifest could not be loaded or failed the shared validation gate.
#[derive(Debug)]
pub enum ManifestError {
    /// The directory or a manifest file could not be read.
    Load(String),
    /// The shared manifest gate reported blocking findings.
    Validation(Vec<ManifestFinding>),
    /// The directory did not contain any manifests.
    Empty(PathBuf),
    /// A manifest filename did not match its provider slug.
    FileNameMismatch { provider: String, path: PathBuf },
    /// The request named a provider that is not in the registry.
    UnknownProvider(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(message) => write!(formatter, "load provider manifests: {message}"),
            Self::Validation(findings) => {
                let messages = findings
                    .iter()
                    .map(|finding| {
                        format!(
                            "{}:{}: {} ({})",
                            finding.manifest.as_deref().unwrap_or("<unknown>"),
                            finding.path,
                            finding.message,
                            finding.code
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                write!(formatter, "provider manifest validation failed: {messages}")
            }
            Self::Empty(path) => {
                write!(
                    formatter,
                    "no provider manifests found in {}",
                    path.display()
                )
            }
            Self::FileNameMismatch { provider, path } => write!(
                formatter,
                "manifest {} declares provider {provider}; the filename must be {provider}.json",
                path.display()
            ),
            Self::UnknownProvider(provider) => {
                write!(formatter, "unknown provider: {provider}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// Loaded, validated provider manifests keyed by provider slug.
#[derive(Debug, Clone)]
pub struct ManifestRegistry {
    by_provider: BTreeMap<String, LoadedManifest>,
    source_dir: Option<PathBuf>,
}

impl ManifestRegistry {
    /// Load every `*.json` manifest in `dir` and enforce the shared gate.
    ///
    /// Validation findings are blocking: the fetch service refuses to start
    /// with a manifest that the ingestion gate would also reject.
    pub fn load_dir(dir: impl AsRef<Path>) -> Result<Self, ManifestError> {
        let dir = dir.as_ref();
        let loaded =
            load_manifest_dir(dir).map_err(|error| ManifestError::Load(format!("{error:#}")))?;
        if loaded.is_empty() {
            return Err(ManifestError::Empty(dir.to_path_buf()));
        }

        let findings = validate_manifests(&loaded);
        if !findings.is_empty() {
            return Err(ManifestError::Validation(findings));
        }

        let mut by_provider = BTreeMap::new();
        for entry in loaded {
            let provider = entry.manifest.provider.trim().to_string();
            let stem_matches = entry
                .path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem == provider);
            if !stem_matches {
                return Err(ManifestError::FileNameMismatch {
                    provider,
                    path: entry.path.clone(),
                });
            }
            by_provider.insert(provider, entry);
        }

        Ok(Self {
            by_provider,
            source_dir: Some(dir.to_path_buf()),
        })
    }

    /// Build a registry from already-parsed manifests without validating them.
    ///
    /// This exists for fixture-driven server tests and for a future in-memory
    /// caller that has already validated the policy. Production must use
    /// [`Self::load_dir`].
    #[doc(hidden)]
    pub fn for_tests(manifests: impl IntoIterator<Item = ProviderManifest>) -> Self {
        let by_provider = manifests
            .into_iter()
            .map(|manifest| {
                let provider = manifest.provider.clone();
                let path = PathBuf::from(format!("{provider}.json"));
                (provider, LoadedManifest { path, manifest })
            })
            .collect();
        Self {
            by_provider,
            source_dir: None,
        }
    }

    /// Manifest for `provider`, if loaded.
    pub fn get(&self, provider: &str) -> Option<&ProviderManifest> {
        self.by_provider
            .get(provider)
            .map(|loaded| &loaded.manifest)
    }

    /// Manifest for `provider`, or a typed unknown-provider error.
    pub fn require(&self, provider: &str) -> Result<&ProviderManifest, ManifestError> {
        self.get(provider)
            .ok_or_else(|| ManifestError::UnknownProvider(provider.to_string()))
    }

    /// Number of loaded manifests.
    pub fn len(&self) -> usize {
        self.by_provider.len()
    }

    /// True when no manifest is loaded.
    pub fn is_empty(&self) -> bool {
        self.by_provider.is_empty()
    }

    /// Directory the manifests were loaded from, when known.
    pub fn source_dir(&self) -> Option<&Path> {
        self.source_dir.as_deref()
    }

    /// Provider slugs in deterministic order.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.by_provider.keys().map(String::as_str)
    }

    /// Counts by declared source mode.
    pub fn source_mode_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for loaded in self.by_provider.values() {
            if let Some(mode) = loaded.manifest.effective_source_mode() {
                *counts.entry(mode.as_str()).or_insert(0) += 1;
            }
        }
        counts
    }

    /// Counts by declared API adapter family.
    pub fn api_kind_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for loaded in self.by_provider.values() {
            if let Some(kind) = loaded.manifest.api_kind() {
                *counts.entry(kind.as_str()).or_insert(0) += 1;
            }
        }
        counts
    }

    /// Providers whose declared body cap is above the service ceiling.
    pub fn clamped_body_caps(&self) -> Vec<(&str, BodyCap)> {
        self.by_provider
            .iter()
            .filter_map(|(provider, loaded)| {
                let cap = loaded.manifest.body_cap();
                cap.clamped().then_some((provider.as_str(), cap))
            })
            .collect()
    }
}
