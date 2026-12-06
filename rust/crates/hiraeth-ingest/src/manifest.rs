//! Typed provider manifest parsing and validation.
//!
//! Manifests under `priv/catalog_sources/provider_manifests/` are the checked-in
//! policy source of truth for provider ingestion. The JSON contract grows over
//! time, so the types here accept and preserve unknown fields while validating
//! the fields the gate depends on.

use crate::ExtraFields;
use crate::url::{UrlError, host_is_allowed, is_private_host, normalize_host, parse_https};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Default minimum interval between scheduled runs for one provider.
pub const DEFAULT_CADENCE_HOURS: u32 = 24;

/// The two supported provider acquisition modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceMode {
    Api,
    Scrape,
}

impl SourceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Scrape => "scrape",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "api" => Some(Self::Api),
            "scrape" => Some(Self::Scrape),
            _ => None,
        }
    }
}

/// A policy statement that may be written as a boolean or a sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PolicyStatement {
    Bool(bool),
    Text(String),
}

impl PolicyStatement {
    pub fn is_affirmed(&self) -> bool {
        match self {
            Self::Bool(value) => *value,
            Self::Text(value) => !value.trim().is_empty(),
        }
    }
}

/// One provider manifest.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProviderManifest {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub source_mode: Option<String>,
    #[serde(default)]
    pub source_urls: Vec<String>,
    #[serde(default)]
    pub source_hosts: Vec<String>,
    #[serde(default)]
    pub cover_hosts: Vec<String>,
    #[serde(default)]
    pub cover_cache_policy: Option<String>,
    #[serde(default)]
    pub permission_basis: Option<String>,
    #[serde(default)]
    pub takedown_contact: Option<String>,
    #[serde(default)]
    pub excluded_content: Vec<String>,
    #[serde(default)]
    pub not_legal_advice: Option<PolicyStatement>,
    #[serde(default)]
    pub cadence_hours: Option<u32>,
    #[serde(default)]
    pub expected_record_count: Option<u64>,
    #[serde(default)]
    pub cover_source: Option<CoverSource>,
    #[serde(default)]
    pub api: Option<ApiConfig>,
    #[serde(default)]
    pub spider: Option<SpiderConfig>,
    #[serde(default)]
    pub rate_limit: Option<RateLimit>,
    #[serde(default)]
    pub detail_enrichment: Option<bool>,
    #[serde(skip)]
    pub manifest_path: Option<PathBuf>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Optional print-cover listing for providers that publish one product per
/// format.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CoverSource {
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default, rename = "match")]
    pub match_on: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Provider API adapter configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ApiConfig {
    #[serde(default, rename = "type")]
    pub api_type: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub auth: Option<Value>,
    #[serde(default)]
    pub allowed_vendors: Vec<String>,
    #[serde(default)]
    pub collection_path: Option<String>,
    #[serde(default)]
    pub collection_paths: Vec<String>,
    #[serde(default)]
    pub vendor_as_author: Option<bool>,
    #[serde(default)]
    pub post_type: Option<String>,
    #[serde(default)]
    pub taxonomy: Option<String>,
    #[serde(default)]
    pub include_imprints: Vec<String>,
    #[serde(default)]
    pub exclude_imprints: Vec<String>,
    #[serde(default)]
    pub fetch_detail_pages: Option<bool>,
    #[serde(default)]
    pub detail_path_prefixes: Vec<String>,
    #[serde(default)]
    pub source_handle_patterns: Vec<SourceHandlePattern>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl ApiConfig {
    fn is_configured(&self) -> bool {
        self.api_type.is_some()
            || self.endpoint.is_some()
            || !self.source_handle_patterns.is_empty()
            || !self.collection_paths.is_empty()
            || self.collection_path.is_some()
            || !self.allowed_vendors.is_empty()
    }
}

/// One allowlisted product-handle pattern from a provider manifest.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SourceHandlePattern {
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub handle_pattern: Option<String>,
    #[serde(default)]
    pub allowed_vendors: Vec<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Scraper adapter configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpiderConfig {
    #[serde(default)]
    pub module: Option<String>,
    #[serde(default)]
    pub start_urls: Vec<String>,
    #[serde(default)]
    pub use_stealthy_fetcher: Option<bool>,
    #[serde(default)]
    pub selectors: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl SpiderConfig {
    fn is_configured(&self) -> bool {
        self.module.is_some() || !self.start_urls.is_empty() || !self.selectors.is_empty()
    }
}

/// Fetch concurrency and byte caps.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RateLimit {
    #[serde(default)]
    pub max_concurrency: Option<u64>,
    #[serde(default)]
    pub min_delay_ms: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl ProviderManifest {
    /// Parse one manifest body (without recording a path).
    pub fn from_json_str(body: &str) -> Result<Self> {
        serde_json::from_str(body).context("parse provider manifest JSON")
    }

    /// Declared source mode, or the config-implied mode when omitted.
    pub fn effective_source_mode(&self) -> Option<SourceMode> {
        if let Some(declared) = self.source_mode.as_deref()
            && !declared.trim().is_empty()
        {
            return SourceMode::parse(declared);
        }
        self.implied_source_mode()
    }

    /// Declared source mode when it is present and valid.
    pub fn declared_source_mode(&self) -> Option<SourceMode> {
        self.source_mode.as_deref().and_then(SourceMode::parse)
    }

    /// Manifests are enabled unless they explicitly say otherwise.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Effective scheduling cadence, defaulting to 24 hours.
    pub fn cadence_hours(&self) -> u32 {
        self.cadence_hours.unwrap_or(DEFAULT_CADENCE_HOURS)
    }

    /// Mode used while validating config blocks.
    ///
    /// An invalid explicit mode still lets the gate inspect the configured
    /// adapter so one manifest can report every problem at once. Runtime
    /// dispatch must use [`Self::effective_source_mode`], which refuses to
    /// infer a mode from an invalid declaration.
    fn validation_source_mode(&self) -> Option<SourceMode> {
        let declared = self
            .source_mode
            .as_deref()
            .filter(|mode| !mode.trim().is_empty());
        match declared {
            Some(mode) => SourceMode::parse(mode).or_else(|| self.implied_source_mode()),
            None => self.implied_source_mode(),
        }
    }

    fn implied_source_mode(&self) -> Option<SourceMode> {
        if self
            .spider
            .as_ref()
            .is_some_and(SpiderConfig::is_configured)
        {
            return Some(SourceMode::Scrape);
        }
        if self.api.as_ref().is_some_and(ApiConfig::is_configured) {
            return Some(SourceMode::Api);
        }
        None
    }

    /// Cover cache policy string, when declared.
    pub fn cover_cache_policy(&self) -> Option<&str> {
        self.cover_cache_policy.as_deref()
    }

    fn manifest_name(&self) -> Option<String> {
        self.manifest_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_string)
    }
}

/// A parsed manifest together with the file it came from.
#[derive(Debug, Clone)]
pub struct LoadedManifest {
    pub path: PathBuf,
    pub manifest: ProviderManifest,
}

/// Parse every `*.json` manifest in a directory, sorted by filename.
pub fn load_dir(dir: impl AsRef<Path>) -> Result<Vec<LoadedManifest>> {
    let dir = dir.as_ref();
    let mut paths = std::fs::read_dir(dir)
        .with_context(|| format!("read provider manifest directory {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    paths.sort();

    paths
        .into_iter()
        .map(load_file)
        .collect::<Result<Vec<LoadedManifest>>>()
}

/// Parse one manifest file and record its path for provenance.
pub fn load_file(path: impl AsRef<Path>) -> Result<LoadedManifest> {
    let path = path.as_ref();
    let body = std::fs::read_to_string(path)
        .with_context(|| format!("read provider manifest {}", path.display()))?;
    let mut manifest = ProviderManifest::from_json_str(&body)
        .with_context(|| format!("parse provider manifest {}", path.display()))?;
    manifest.manifest_path = Some(path.to_path_buf());
    Ok(LoadedManifest {
        path: path.to_path_buf(),
        manifest,
    })
}

/// Stable finding codes emitted by manifest validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestCode {
    ProviderRequired,
    ProviderInvalid,
    ProviderDisabled,
    NameRequired,
    SourceUrlsRequired,
    SourceHostsRequired,
    CoverHostsRequired,
    CoverHostsWithNoCovers,
    CoverCachePolicyRequired,
    CoverCachePolicyUnsupported,
    PermissionBasisRequired,
    TakedownContactRequired,
    ExcludedContentRequired,
    NotLegalAdviceRequired,
    NotLegalAdviceInvalid,
    SourceModeRequired,
    SourceModeInvalid,
    SourceHostInvalid,
    SourceHostPrivate,
    CoverHostInvalid,
    CoverHostPrivate,
    SourceUrlNotHttps,
    SourceUrlUserInfo,
    SourceUrlMissingHost,
    SourceUrlInvalidHost,
    SourceUrlUnsafePath,
    SourceUrlHostNotAllowed,
    SourceUrlPrivateHost,
    ApiTypeRequired,
    ApiTypeUnsupported,
    ApiEndpointRequired,
    ApiEndpointNotHttps,
    ApiEndpointUserInfo,
    ApiEndpointMissingHost,
    ApiEndpointInvalidHost,
    ApiEndpointUnsafePath,
    ApiEndpointHostNotAllowed,
    ApiEndpointPrivateHost,
    ApiHandlePatternInvalid,
    ApiHandlePatternHostNotAllowed,
    SpiderModuleRequired,
    SpiderStartUrlsRequired,
    SpiderStartUrlNotHttps,
    SpiderStartUrlUserInfo,
    SpiderStartUrlMissingHost,
    SpiderStartUrlInvalidHost,
    SpiderStartUrlUnsafePath,
    SpiderStartUrlHostNotAllowed,
    SpiderStartUrlPrivateHost,
    CoverSourceEndpointRequired,
    CoverSourceMatchInvalid,
    CoverSourceEndpointNotHttps,
    CoverSourceEndpointUserInfo,
    CoverSourceEndpointMissingHost,
    CoverSourceEndpointInvalidHost,
    CoverSourceEndpointUnsafePath,
    CoverSourceEndpointHostNotAllowed,
    CoverSourceEndpointPrivateHost,
    CadenceHoursInvalid,
    ExpectedRecordCountInvalid,
    RateLimitInvalid,
    DuplicateProvider,
}

impl ManifestCode {
    /// Stable machine code. Never rename an existing value; add a new one.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderRequired => "provider_required",
            Self::ProviderInvalid => "provider_invalid",
            Self::ProviderDisabled => "provider_disabled",
            Self::NameRequired => "name_required",
            Self::SourceUrlsRequired => "source_urls_required",
            Self::SourceHostsRequired => "source_hosts_required",
            Self::CoverHostsRequired => "cover_hosts_required",
            Self::CoverHostsWithNoCovers => "cover_hosts_with_no_covers",
            Self::CoverCachePolicyRequired => "cover_cache_policy_required",
            Self::CoverCachePolicyUnsupported => "cover_cache_policy_unsupported",
            Self::PermissionBasisRequired => "permission_basis_required",
            Self::TakedownContactRequired => "takedown_contact_required",
            Self::ExcludedContentRequired => "excluded_content_required",
            Self::NotLegalAdviceRequired => "not_legal_advice_required",
            Self::NotLegalAdviceInvalid => "not_legal_advice_invalid",
            Self::SourceModeRequired => "source_mode_required",
            Self::SourceModeInvalid => "source_mode_invalid",
            Self::SourceHostInvalid => "source_host_invalid",
            Self::SourceHostPrivate => "source_host_private",
            Self::CoverHostInvalid => "cover_host_invalid",
            Self::CoverHostPrivate => "cover_host_private",
            Self::SourceUrlNotHttps => "source_url_not_https",
            Self::SourceUrlUserInfo => "source_url_userinfo",
            Self::SourceUrlMissingHost => "source_url_missing_host",
            Self::SourceUrlInvalidHost => "source_url_invalid_host",
            Self::SourceUrlUnsafePath => "source_url_unsafe_path",
            Self::SourceUrlHostNotAllowed => "source_url_host_not_allowed",
            Self::SourceUrlPrivateHost => "source_url_private_host",
            Self::ApiTypeRequired => "api_type_required",
            Self::ApiTypeUnsupported => "api_type_unsupported",
            Self::ApiEndpointRequired => "api_endpoint_required",
            Self::ApiEndpointNotHttps => "api_endpoint_not_https",
            Self::ApiEndpointUserInfo => "api_endpoint_userinfo",
            Self::ApiEndpointMissingHost => "api_endpoint_missing_host",
            Self::ApiEndpointInvalidHost => "api_endpoint_invalid_host",
            Self::ApiEndpointUnsafePath => "api_endpoint_unsafe_path",
            Self::ApiEndpointHostNotAllowed => "api_endpoint_host_not_allowed",
            Self::ApiEndpointPrivateHost => "api_endpoint_private_host",
            Self::ApiHandlePatternInvalid => "api_handle_pattern_invalid",
            Self::ApiHandlePatternHostNotAllowed => "api_handle_pattern_host_not_allowed",
            Self::SpiderModuleRequired => "spider_module_required",
            Self::SpiderStartUrlsRequired => "spider_start_urls_required",
            Self::SpiderStartUrlNotHttps => "spider_start_url_not_https",
            Self::SpiderStartUrlUserInfo => "spider_start_url_userinfo",
            Self::SpiderStartUrlMissingHost => "spider_start_url_missing_host",
            Self::SpiderStartUrlInvalidHost => "spider_start_url_invalid_host",
            Self::SpiderStartUrlUnsafePath => "spider_start_url_unsafe_path",
            Self::SpiderStartUrlHostNotAllowed => "spider_start_url_host_not_allowed",
            Self::SpiderStartUrlPrivateHost => "spider_start_url_private_host",
            Self::CoverSourceEndpointRequired => "cover_source_endpoint_required",
            Self::CoverSourceMatchInvalid => "cover_source_match_invalid",
            Self::CoverSourceEndpointNotHttps => "cover_source_endpoint_not_https",
            Self::CoverSourceEndpointUserInfo => "cover_source_endpoint_userinfo",
            Self::CoverSourceEndpointMissingHost => "cover_source_endpoint_missing_host",
            Self::CoverSourceEndpointInvalidHost => "cover_source_endpoint_invalid_host",
            Self::CoverSourceEndpointUnsafePath => "cover_source_endpoint_unsafe_path",
            Self::CoverSourceEndpointHostNotAllowed => "cover_source_endpoint_host_not_allowed",
            Self::CoverSourceEndpointPrivateHost => "cover_source_endpoint_private_host",
            Self::CadenceHoursInvalid => "cadence_hours_invalid",
            Self::ExpectedRecordCountInvalid => "expected_record_count_invalid",
            Self::RateLimitInvalid => "rate_limit_invalid",
            Self::DuplicateProvider => "duplicate_provider",
        }
    }
}

impl std::fmt::Display for ManifestCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One typed manifest validation finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFinding {
    pub code: ManifestCode,
    pub provider: Option<String>,
    pub manifest: Option<String>,
    pub path: String,
    pub message: String,
}

impl ManifestFinding {
    pub fn code(&self) -> &'static str {
        self.code.as_str()
    }
}

/// Validate one manifest and return deterministic, sorted findings.
pub fn validate(manifest: &ProviderManifest) -> Vec<ManifestFinding> {
    let mut findings = Vec::new();
    validate_identity(manifest, &mut findings);
    validate_hosts(manifest, &mut findings);
    validate_mode(manifest, &mut findings);
    validate_source_urls(manifest, &mut findings);
    validate_api(manifest, &mut findings);
    validate_spider(manifest, &mut findings);
    validate_cover_source(manifest, &mut findings);
    validate_limits(manifest, &mut findings);
    sort_findings(&mut findings);
    findings
}

/// Validate a directory's manifests, including duplicate provider detection.
pub fn validate_all(manifests: &[LoadedManifest]) -> Vec<ManifestFinding> {
    let mut findings = manifests
        .iter()
        .flat_map(|loaded| validate(&loaded.manifest))
        .collect::<Vec<_>>();

    let mut by_provider: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for loaded in manifests {
        let provider = loaded.manifest.provider.trim();
        if provider.is_empty() {
            continue;
        }
        let name = loaded
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        by_provider
            .entry(provider.to_string())
            .or_default()
            .push(name);
    }
    for (provider, mut files) in by_provider {
        if files.len() <= 1 {
            continue;
        }
        files.sort_unstable();
        let joined = files.join(", ");
        for file in files {
            findings.push(ManifestFinding {
                code: ManifestCode::DuplicateProvider,
                provider: Some(provider.clone()),
                manifest: Some(file.to_string()),
                path: "provider".to_string(),
                message: format!(
                    "provider {provider} is declared by more than one manifest: {joined}"
                ),
            });
        }
    }

    sort_findings(&mut findings);
    findings
}

fn validate_identity(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    let provider = manifest.provider.trim();
    if provider.is_empty() {
        push(
            findings,
            manifest,
            ManifestCode::ProviderRequired,
            "provider",
            "provider is required",
        );
    } else if !valid_provider_slug(provider) {
        push(
            findings,
            manifest,
            ManifestCode::ProviderInvalid,
            "provider",
            "provider must be a lowercase slug using letters, digits, '-' or '_'",
        );
    }

    if blank(manifest.name.as_deref()) {
        push(
            findings,
            manifest,
            ManifestCode::NameRequired,
            "name",
            "name is required",
        );
    }
    if !manifest.is_enabled() {
        push(
            findings,
            manifest,
            ManifestCode::ProviderDisabled,
            "enabled",
            "manifest is disabled and cannot be scheduled",
        );
    }
    if manifest.source_urls.is_empty() {
        push(
            findings,
            manifest,
            ManifestCode::SourceUrlsRequired,
            "source_urls",
            "at least one source URL is required",
        );
    }
    if manifest.source_hosts.is_empty() {
        push(
            findings,
            manifest,
            ManifestCode::SourceHostsRequired,
            "source_hosts",
            "at least one source host is required",
        );
    }
    if blank(manifest.permission_basis.as_deref()) {
        push(
            findings,
            manifest,
            ManifestCode::PermissionBasisRequired,
            "permission_basis",
            "permission_basis is required",
        );
    }
    if blank(manifest.takedown_contact.as_deref()) {
        push(
            findings,
            manifest,
            ManifestCode::TakedownContactRequired,
            "takedown_contact",
            "takedown_contact is required",
        );
    }
    if manifest.excluded_content.is_empty() {
        push(
            findings,
            manifest,
            ManifestCode::ExcludedContentRequired,
            "excluded_content",
            "excluded_content must name at least one excluded content class",
        );
    }
    if manifest.not_legal_advice.is_none() {
        push(
            findings,
            manifest,
            ManifestCode::NotLegalAdviceRequired,
            "not_legal_advice",
            "not_legal_advice is required",
        );
    } else if !manifest
        .not_legal_advice
        .as_ref()
        .is_some_and(PolicyStatement::is_affirmed)
    {
        push(
            findings,
            manifest,
            ManifestCode::NotLegalAdviceInvalid,
            "not_legal_advice",
            "not_legal_advice must affirm the policy statement",
        );
    }

    match manifest.cover_cache_policy.as_deref() {
        None => push(
            findings,
            manifest,
            ManifestCode::CoverCachePolicyRequired,
            "cover_cache_policy",
            "cover_cache_policy is required",
        ),
        Some(policy) if !valid_cover_policy(policy) => push(
            findings,
            manifest,
            ManifestCode::CoverCachePolicyUnsupported,
            "cover_cache_policy",
            "cover_cache_policy must be cache_allowed, no_covers_sourced, or link_only",
        ),
        Some("no_covers_sourced") if !manifest.cover_hosts.is_empty() => push(
            findings,
            manifest,
            ManifestCode::CoverHostsWithNoCovers,
            "cover_hosts",
            "cover_hosts must be empty when cover_cache_policy is no_covers_sourced",
        ),
        _ => {}
    }
    if manifest.cover_cache_policy.as_deref() != Some("no_covers_sourced")
        && manifest.cover_hosts.is_empty()
    {
        push(
            findings,
            manifest,
            ManifestCode::CoverHostsRequired,
            "cover_hosts",
            "cover_hosts is required when covers are cached",
        );
    }
}

fn validate_hosts(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    for (index, host) in manifest.source_hosts.iter().enumerate() {
        match normalize_host(host) {
            Some(normalized) if is_private_host(&normalized) => push(
                findings,
                manifest,
                ManifestCode::SourceHostPrivate,
                &format!("source_hosts[{index}]"),
                "source host must not be private, loopback, or link-local",
            ),
            Some(_) => {}
            None => push(
                findings,
                manifest,
                ManifestCode::SourceHostInvalid,
                &format!("source_hosts[{index}]"),
                "source host must be a bare lowercase hostname",
            ),
        }
    }
    for (index, host) in manifest.cover_hosts.iter().enumerate() {
        match normalize_host(host) {
            Some(normalized) if is_private_host(&normalized) => push(
                findings,
                manifest,
                ManifestCode::CoverHostPrivate,
                &format!("cover_hosts[{index}]"),
                "cover host must not be private, loopback, or link-local",
            ),
            Some(_) => {}
            None => push(
                findings,
                manifest,
                ManifestCode::CoverHostInvalid,
                &format!("cover_hosts[{index}]"),
                "cover host must be a bare lowercase hostname",
            ),
        }
    }
}

fn validate_mode(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    let declared = manifest
        .source_mode
        .as_deref()
        .filter(|mode| !mode.trim().is_empty());
    if declared.is_some_and(|mode| SourceMode::parse(mode).is_none()) {
        push(
            findings,
            manifest,
            ManifestCode::SourceModeInvalid,
            "source_mode",
            "source_mode must be \"api\" or \"scrape\"",
        );
    }
    if declared.is_none() && manifest.effective_source_mode().is_none() {
        push(
            findings,
            manifest,
            ManifestCode::SourceModeRequired,
            "source_mode",
            "source_mode is required when neither api nor spider config is present",
        );
    }
}

fn validate_source_urls(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    let codes = UrlCodes::source();
    for (index, url) in manifest.source_urls.iter().enumerate() {
        validate_url(
            manifest,
            findings,
            &format!("source_urls[{index}]"),
            url,
            &manifest.source_hosts,
            &codes,
        );
    }
}

fn validate_api(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    if manifest.validation_source_mode() == Some(SourceMode::Api) {
        let api = manifest.api.as_ref();
        let api_type = api.and_then(|api| api.api_type.as_deref());
        if blank(api_type) {
            push(
                findings,
                manifest,
                ManifestCode::ApiTypeRequired,
                "api.type",
                "api.type is required when source_mode is \"api\"",
            );
        } else if !matches!(
            api_type,
            Some("shopify" | "woocommerce" | "squarespace" | "wordpress")
        ) {
            push(
                findings,
                manifest,
                ManifestCode::ApiTypeUnsupported,
                "api.type",
                "api.type must be shopify, woocommerce, squarespace, or wordpress",
            );
        }

        let endpoint = api.and_then(|api| api.endpoint.as_deref());
        if blank(endpoint) {
            push(
                findings,
                manifest,
                ManifestCode::ApiEndpointRequired,
                "api.endpoint",
                "api.endpoint is required when source_mode is \"api\"",
            );
        } else if let Some(endpoint) = endpoint {
            let codes = UrlCodes::api_endpoint();
            validate_url(
                manifest,
                findings,
                "api.endpoint",
                endpoint,
                &manifest.source_hosts,
                &codes,
            );
        }
    }

    if let Some(api) = manifest.api.as_ref() {
        for (index, pattern) in api.source_handle_patterns.iter().enumerate() {
            validate_handle_pattern(manifest, findings, index, pattern);
        }
    }
}

fn validate_handle_pattern(
    manifest: &ProviderManifest,
    findings: &mut Vec<ManifestFinding>,
    index: usize,
    pattern: &SourceHandlePattern,
) {
    let path = format!("api.source_handle_patterns[{index}]");
    let host = pattern.host.as_deref().unwrap_or("").trim();
    let prefix = pattern.path_prefix.as_deref().unwrap_or("").trim();
    let handle = pattern.handle_pattern.as_deref().unwrap_or("").trim();
    let valid = !host.is_empty()
        && normalize_host(host).is_some()
        && prefix.starts_with('/')
        && prefix.ends_with('/')
        && !prefix.contains(['%', '\\'])
        && handle == "[a-z0-9][a-z0-9-]*";
    if !valid {
        push(
            findings,
            manifest,
            ManifestCode::ApiHandlePatternInvalid,
            &path,
            "source handle patterns require a host, a '/'-delimited prefix, and the canonical handle pattern",
        );
    }
    if !host.is_empty() && !host_is_allowed(host, &manifest.source_hosts) {
        push(
            findings,
            manifest,
            ManifestCode::ApiHandlePatternHostNotAllowed,
            &path,
            "source handle pattern host must be listed in source_hosts",
        );
    }
}

fn validate_spider(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    if manifest.validation_source_mode() != Some(SourceMode::Scrape) {
        return;
    }
    let spider = manifest.spider.as_ref();
    if blank(spider.and_then(|spider| spider.module.as_deref())) {
        push(
            findings,
            manifest,
            ManifestCode::SpiderModuleRequired,
            "spider.module",
            "spider.module is required when source_mode is \"scrape\"",
        );
    }
    let start_urls = spider
        .map(|spider| spider.start_urls.as_slice())
        .unwrap_or(&[]);
    if start_urls.is_empty() {
        push(
            findings,
            manifest,
            ManifestCode::SpiderStartUrlsRequired,
            "spider.start_urls",
            "spider.start_urls must contain at least one URL",
        );
    }
    let codes = UrlCodes::spider();
    for (index, url) in start_urls.iter().enumerate() {
        validate_url(
            manifest,
            findings,
            &format!("spider.start_urls[{index}]"),
            url,
            &manifest.source_hosts,
            &codes,
        );
    }
}

fn validate_cover_source(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    let Some(cover_source) = manifest.cover_source.as_ref() else {
        return;
    };
    let endpoint = cover_source.endpoint.as_deref();
    if blank(endpoint) {
        push(
            findings,
            manifest,
            ManifestCode::CoverSourceEndpointRequired,
            "cover_source.endpoint",
            "cover_source.endpoint is required when cover_source is declared",
        );
    } else if let Some(endpoint) = endpoint {
        let codes = UrlCodes::cover_source();
        validate_url(
            manifest,
            findings,
            "cover_source.endpoint",
            endpoint,
            &manifest.source_hosts,
            &codes,
        );
    }
    if let Some(match_on) = cover_source.match_on.as_deref()
        && match_on.trim() != "title"
    {
        push(
            findings,
            manifest,
            ManifestCode::CoverSourceMatchInvalid,
            "cover_source.match",
            "cover_source.match must be \"title\"",
        );
    }
}

fn validate_limits(manifest: &ProviderManifest, findings: &mut Vec<ManifestFinding>) {
    if manifest.cadence_hours == Some(0) {
        push(
            findings,
            manifest,
            ManifestCode::CadenceHoursInvalid,
            "cadence_hours",
            "cadence_hours must be a positive integer",
        );
    }
    if manifest.expected_record_count == Some(0) {
        push(
            findings,
            manifest,
            ManifestCode::ExpectedRecordCountInvalid,
            "expected_record_count",
            "expected_record_count must be a positive integer",
        );
    }
    if let Some(rate_limit) = manifest.rate_limit.as_ref() {
        let invalid_concurrency = rate_limit.max_concurrency == Some(0);
        let invalid_bytes = rate_limit.max_bytes == Some(0);
        if invalid_concurrency || invalid_bytes {
            push(
                findings,
                manifest,
                ManifestCode::RateLimitInvalid,
                "rate_limit",
                "rate_limit.max_concurrency and rate_limit.max_bytes must be positive",
            );
        }
    }
}

struct UrlCodes {
    not_https: ManifestCode,
    userinfo: ManifestCode,
    missing_host: ManifestCode,
    invalid_host: ManifestCode,
    unsafe_path: ManifestCode,
    host_not_allowed: ManifestCode,
    private_host: ManifestCode,
}

impl UrlCodes {
    const fn source() -> Self {
        Self {
            not_https: ManifestCode::SourceUrlNotHttps,
            userinfo: ManifestCode::SourceUrlUserInfo,
            missing_host: ManifestCode::SourceUrlMissingHost,
            invalid_host: ManifestCode::SourceUrlInvalidHost,
            unsafe_path: ManifestCode::SourceUrlUnsafePath,
            host_not_allowed: ManifestCode::SourceUrlHostNotAllowed,
            private_host: ManifestCode::SourceUrlPrivateHost,
        }
    }

    const fn api_endpoint() -> Self {
        Self {
            not_https: ManifestCode::ApiEndpointNotHttps,
            userinfo: ManifestCode::ApiEndpointUserInfo,
            missing_host: ManifestCode::ApiEndpointMissingHost,
            invalid_host: ManifestCode::ApiEndpointInvalidHost,
            unsafe_path: ManifestCode::ApiEndpointUnsafePath,
            host_not_allowed: ManifestCode::ApiEndpointHostNotAllowed,
            private_host: ManifestCode::ApiEndpointPrivateHost,
        }
    }

    const fn spider() -> Self {
        Self {
            not_https: ManifestCode::SpiderStartUrlNotHttps,
            userinfo: ManifestCode::SpiderStartUrlUserInfo,
            missing_host: ManifestCode::SpiderStartUrlMissingHost,
            invalid_host: ManifestCode::SpiderStartUrlInvalidHost,
            unsafe_path: ManifestCode::SpiderStartUrlUnsafePath,
            host_not_allowed: ManifestCode::SpiderStartUrlHostNotAllowed,
            private_host: ManifestCode::SpiderStartUrlPrivateHost,
        }
    }

    const fn cover_source() -> Self {
        Self {
            not_https: ManifestCode::CoverSourceEndpointNotHttps,
            userinfo: ManifestCode::CoverSourceEndpointUserInfo,
            missing_host: ManifestCode::CoverSourceEndpointMissingHost,
            invalid_host: ManifestCode::CoverSourceEndpointInvalidHost,
            unsafe_path: ManifestCode::CoverSourceEndpointUnsafePath,
            host_not_allowed: ManifestCode::CoverSourceEndpointHostNotAllowed,
            private_host: ManifestCode::CoverSourceEndpointPrivateHost,
        }
    }

    fn for_error(&self, error: UrlError) -> ManifestCode {
        match error {
            UrlError::Empty | UrlError::MissingHost => self.missing_host,
            UrlError::NotHttps => self.not_https,
            UrlError::UserInfo => self.userinfo,
            UrlError::InvalidHost => self.invalid_host,
            UrlError::UnsafePath => self.unsafe_path,
        }
    }
}

fn validate_url(
    manifest: &ProviderManifest,
    findings: &mut Vec<ManifestFinding>,
    path: &str,
    url: &str,
    allowed_hosts: &[String],
    codes: &UrlCodes,
) {
    match parse_https(url) {
        Err(error) => push(
            findings,
            manifest,
            codes.for_error(error),
            path,
            url_error_message(error),
        ),
        Ok(parsed) => {
            if !host_is_allowed(&parsed.host, allowed_hosts) {
                push(
                    findings,
                    manifest,
                    codes.host_not_allowed,
                    path,
                    "URL host must be listed in source_hosts",
                );
            }
            if is_private_host(&parsed.host) {
                push(
                    findings,
                    manifest,
                    codes.private_host,
                    path,
                    "URL host must not be private, loopback, or link-local",
                );
            }
        }
    }
}

fn url_error_message(error: UrlError) -> &'static str {
    match error {
        UrlError::Empty => "URL is required",
        UrlError::NotHttps => "URL must use HTTPS",
        UrlError::UserInfo => "URL must not include userinfo",
        UrlError::MissingHost => "URL must include a host",
        UrlError::InvalidHost => "URL host is invalid",
        UrlError::UnsafePath => "URL path must not contain dot segments, backslashes, or escapes",
    }
}

fn push(
    findings: &mut Vec<ManifestFinding>,
    manifest: &ProviderManifest,
    code: ManifestCode,
    path: &str,
    message: &str,
) {
    findings.push(ManifestFinding {
        code,
        provider: optional_trim(&manifest.provider),
        manifest: manifest.manifest_name(),
        path: path.to_string(),
        message: message.to_string(),
    });
}

fn sort_findings(findings: &mut [ManifestFinding]) {
    findings.sort_by(|left, right| {
        (
            left.manifest.as_deref(),
            left.provider.as_deref(),
            left.path.as_str(),
            left.code.as_str(),
            left.message.as_str(),
        )
            .cmp(&(
                right.manifest.as_deref(),
                right.provider.as_deref(),
                right.path.as_str(),
                right.code.as_str(),
                right.message.as_str(),
            ))
    });
}

fn valid_provider_slug(provider: &str) -> bool {
    let mut chars = provider.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn valid_cover_policy(policy: &str) -> bool {
    matches!(
        policy.trim(),
        "cache_allowed" | "no_covers_sourced" | "link_only"
    )
}

fn optional_trim(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn blank(value: Option<&str>) -> bool {
    value.is_none_or(|value| value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_CADENCE_HOURS, LoadedManifest, ManifestCode, ProviderManifest, SourceMode,
        load_dir, validate, validate_all,
    };
    use std::path::PathBuf;

    const VALID: &str = r#"{
      "provider": "test_press_official_store",
      "name": "Test Press",
      "source_mode": "api",
      "source_urls": ["https://www.testpress.example/books"],
      "source_hosts": ["www.testpress.example"],
      "cover_hosts": ["cdn.testpress.example"],
      "cover_cache_policy": "cache_allowed",
      "permission_basis": "Operator-authorized public catalog refresh.",
      "takedown_contact": "https://www.testpress.example/contact",
      "excluded_content": ["cart_checkout_account", "user_reviews"],
      "not_legal_advice": true,
      "cadence_hours": 12,
      "expected_record_count": 10,
      "api": {
        "type": "shopify",
        "endpoint": "https://www.testpress.example",
        "future_adapter_option": {"kept": true}
      },
      "future_top_level": [1, 2, 3]
    }"#;

    fn manifest() -> ProviderManifest {
        ProviderManifest::from_json_str(VALID).expect("fixture parses")
    }

    fn loaded(manifest: ProviderManifest, file: &str) -> LoadedManifest {
        LoadedManifest {
            path: PathBuf::from(file),
            manifest,
        }
    }

    #[test]
    fn parses_manifest_and_keeps_unknown_fields() {
        let manifest = manifest();
        assert_eq!(manifest.provider, "test_press_official_store");
        assert_eq!(manifest.effective_source_mode(), Some(SourceMode::Api));
        assert_eq!(manifest.cadence_hours(), 12);
        assert!(manifest.extra.contains_key("future_top_level"));
        let api = manifest.api.as_ref().expect("api config");
        assert!(api.extra.contains_key("future_adapter_option"));
        assert_eq!(validate(&manifest), Vec::new());
    }

    #[test]
    fn defaults_cadence_and_enabled_state() {
        let manifest =
            ProviderManifest::from_json_str(r#"{"provider":"p","source_mode":"api","spider":{}}"#)
                .expect("minimal JSON");
        assert_eq!(manifest.cadence_hours(), DEFAULT_CADENCE_HOURS);
        assert!(manifest.is_enabled());
        assert_eq!(manifest.effective_source_mode(), Some(SourceMode::Api));
    }

    #[test]
    fn reports_required_insecure_and_limit_findings() {
        let body = r#"{
          "provider": "Bad Provider",
          "source_mode": "ftp",
          "source_urls": ["http://example.com/a/../b", "https://127.0.0.1/books"],
          "source_hosts": ["https://example.com", "localhost"],
          "cover_hosts": [],
          "cover_cache_policy": "sometimes",
          "excluded_content": [],
          "not_legal_advice": false,
          "cadence_hours": 0,
          "expected_record_count": 0,
          "enabled": false,
          "api": {"type": "magento", "endpoint": "http://example.com"}
        }"#;
        let manifest = ProviderManifest::from_json_str(body).expect("fixture parses");
        let findings = validate(&manifest);
        let codes = findings
            .iter()
            .map(|finding| finding.code)
            .collect::<Vec<_>>();
        for expected in [
            ManifestCode::ProviderInvalid,
            ManifestCode::ProviderDisabled,
            ManifestCode::NameRequired,
            ManifestCode::SourceModeInvalid,
            ManifestCode::CoverHostsRequired,
            ManifestCode::CoverCachePolicyUnsupported,
            ManifestCode::PermissionBasisRequired,
            ManifestCode::TakedownContactRequired,
            ManifestCode::ExcludedContentRequired,
            ManifestCode::NotLegalAdviceInvalid,
            ManifestCode::SourceUrlNotHttps,
            ManifestCode::SourceUrlHostNotAllowed,
            ManifestCode::SourceUrlPrivateHost,
            ManifestCode::SourceHostInvalid,
            ManifestCode::SourceHostPrivate,
            ManifestCode::ApiTypeUnsupported,
            ManifestCode::ApiEndpointNotHttps,
            ManifestCode::CadenceHoursInvalid,
            ManifestCode::ExpectedRecordCountInvalid,
        ] {
            assert!(codes.contains(&expected), "missing {expected}");
        }
        assert_eq!(findings, validate(&manifest), "findings are deterministic");
        assert!(findings.windows(2).all(|pair| {
            (pair[0].path.as_str(), pair[0].code.as_str())
                <= (pair[1].path.as_str(), pair[1].code.as_str())
        }));
    }

    #[test]
    fn validates_scrape_manifests_and_cover_source() {
        let body = r#"{
          "provider": "scrape_press",
          "name": "Scrape Press",
          "source_mode": "scrape",
          "source_urls": ["https://www.scrape.example/shop"],
          "source_hosts": ["www.scrape.example"],
          "cover_hosts": ["cdn.scrape.example"],
          "cover_cache_policy": "cache_allowed",
          "permission_basis": "Operator-authorized public catalog refresh.",
          "takedown_contact": "https://www.scrape.example/contact",
          "excluded_content": ["cart_checkout_account"],
          "not_legal_advice": "Not legal advice.",
          "spider": {
            "module": "scrape_press",
            "start_urls": ["https://www.scrape.example/shop"],
            "selectors": {"item": ".product"}
          },
          "cover_source": {"endpoint": "https://www.scrape.example/shop?category=print", "match": "title"}
        }"#;
        let manifest = ProviderManifest::from_json_str(body).expect("fixture parses");
        assert_eq!(manifest.effective_source_mode(), Some(SourceMode::Scrape));
        assert_eq!(validate(&manifest), Vec::new());

        let mut broken = manifest.clone();
        broken.spider.as_mut().expect("spider").start_urls =
            vec!["https://public.example/shop".to_string()];
        broken.cover_source.as_mut().expect("cover source").match_on = Some("isbn".to_string());
        let codes = validate(&broken)
            .into_iter()
            .map(|finding| finding.code)
            .collect::<Vec<_>>();
        assert!(codes.contains(&ManifestCode::SpiderStartUrlHostNotAllowed));
        assert!(codes.contains(&ManifestCode::CoverSourceMatchInvalid));
    }

    #[test]
    fn detects_duplicate_providers() {
        let first = loaded(manifest(), "first.json");
        let second = loaded(manifest(), "second.json");
        let findings = validate_all(&[first, second]);
        assert_eq!(
            findings
                .iter()
                .filter(|finding| finding.code == ManifestCode::DuplicateProvider)
                .count(),
            2
        );
    }

    #[test]
    fn load_dir_is_sorted_and_parses_json() {
        let dir = std::env::temp_dir().join(format!("hiraeth-manifests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("b.json"),
            VALID.replace("test_press_official_store", "other_press_official_store"),
        )
        .expect("write b");
        std::fs::write(dir.join("a.json"), VALID).expect("write a");
        std::fs::write(dir.join("ignored.txt"), "not json").expect("write ignored");
        let loaded = load_dir(&dir).expect("load manifests");
        assert_eq!(loaded.len(), 2);
        assert!(loaded[0].path.ends_with("a.json"));
        assert!(loaded[1].path.ends_with("b.json"));
        assert!(validate_all(&loaded).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
