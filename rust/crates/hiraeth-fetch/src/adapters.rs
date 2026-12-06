//! Provider adapters: typed normalized records from manifest-declared APIs.
//!
//! The adapter table is keyed by `api.type` from the manifest; provider-specific
//! settings (collection paths, allowed vendors, post types, detail prefixes)
//! stay in the manifest. The record shape mirrors the Python sidecar's
//! `BookRecord` so the existing Elixir normalizer keeps working during the
//! strangler migration.
//!
//! Supported today: Shopify `products.json`, WooCommerce Store API, WordPress
//! REST, and manifest-selector HTML scrape/listing plus detail extraction.
//! Squarespace manifests are parsed and validated but intentionally return
//! [`AdapterError::Unsupported`] until that adapter is ported.

pub mod html;
pub mod shopify;
pub mod squarespace;
pub mod text;
pub mod woocommerce;
pub mod wordpress;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::http::{ExpectedContent, FetchError, FetchResponse, HttpFetcher};
use crate::manifest::{ApiKind, ManifestExt, ProviderManifest};

/// Safety bound on pagination, independent of provider page sizes.
pub const MAX_PAGES: u32 = 100;

/// Sleep between sequential provider requests.
///
/// Production uses [`SystemPacer`]; tests inject [`RecordingPacer`] to assert
/// the manifest's `min_delay_ms` without waiting in real time.
pub trait Pacer: Send + Sync {
    /// Block for `duration`, or record it in test doubles.
    fn wait(&self, duration: Duration);
}

/// Production pacer backed by `std::thread::sleep`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPacer;

impl Pacer for SystemPacer {
    fn wait(&self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

/// Test pacer that records requested delays instead of sleeping.
#[derive(Debug, Default)]
pub struct RecordingPacer {
    sleeps: Mutex<Vec<Duration>>,
}

impl RecordingPacer {
    /// New empty recorder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Delays recorded so far.
    pub fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().expect("pacer lock").clone()
    }

    /// Total recorded delay.
    pub fn total(&self) -> Duration {
        self.sleeps
            .lock()
            .expect("pacer lock")
            .iter()
            .copied()
            .sum()
    }
}

impl Pacer for RecordingPacer {
    fn wait(&self, duration: Duration) {
        self.sleeps.lock().expect("pacer lock").push(duration);
    }
}

/// Per-request resources shared by adapters.
pub struct AdapterRuntime<'a> {
    /// Bounded HTTP client.
    pub http: &'a dyn HttpFetcher,
    /// Manifest-delay pacer.
    pub pacer: &'a dyn Pacer,
    /// Safety cap on pages fetched for one provider.
    pub max_pages: u32,
    /// Maximum optional detail pages enriched per provider.
    pub detail_limit: usize,
}

impl<'a> AdapterRuntime<'a> {
    /// Runtime with the default pagination safety cap.
    pub fn new(http: &'a dyn HttpFetcher, pacer: &'a dyn Pacer) -> Self {
        Self {
            http,
            pacer,
            max_pages: MAX_PAGES,
            detail_limit: 120,
        }
    }

    /// Override the optional detail-enrichment limit.
    pub fn with_detail_limit(mut self, detail_limit: usize) -> Self {
        self.detail_limit = detail_limit;
        self
    }

    /// Override the pagination safety cap (tests and operator tuning).
    pub fn with_max_pages(mut self, max_pages: u32) -> Self {
        self.max_pages = max_pages.max(1);
        self
    }
}

/// Wait the manifest's `min_delay_ms` between sequential requests.
///
/// Adapters call this before every request after the first. A zero delay does
/// not reach the pacer, so test recorders only see configured waits.
pub(crate) fn pace(manifest: &ProviderManifest, pacer: &dyn Pacer) {
    let delay = manifest.min_delay();
    if !delay.is_zero() {
        pacer.wait(delay);
    }
}

/// One contributor name and role.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Contributor {
    pub name: String,
    pub role: String,
}

/// Work-level metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkData {
    pub title: String,
    pub subtitle: Option<String>,
    pub original_title: Option<String>,
    pub publication_state: String,
    #[serde(default)]
    pub subjects: Vec<String>,
}

/// Edition-level metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EditionData {
    pub title: String,
    pub subtitle: Option<String>,
    pub format: Option<String>,
    pub published_on: Option<String>,
    pub isbn_13: Option<String>,
    pub page_count: Option<u32>,
}

/// Cover provenance carried on every normalized record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cover {
    pub source_url: String,
    pub provider: String,
    pub rights_basis: String,
    pub attribution_text: String,
    pub attribution_url: String,
    pub cache_policy: String,
}

/// Per-field provenance entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FieldSource {
    pub provider: String,
    pub source_uri: String,
    pub source_type: String,
    pub rights_basis: String,
}

/// Curation state attached to adapter output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Curation {
    pub status: String,
    pub notes: String,
}

/// A normalized provider record, shaped like the sidecar's `BookRecord`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FetchedRecord {
    pub provider: String,
    pub source_uri: String,
    pub source_product_id: String,
    pub source_sku: String,
    pub publisher: String,
    pub imprint: Option<String>,
    pub work: WorkData,
    pub edition: EditionData,
    pub contributors: Vec<Contributor>,
    pub displayed_fields: Vec<String>,
    pub curation: Curation,
    pub storefront_url: String,
    pub field_sources: BTreeMap<String, FieldSource>,
    pub cover: Cover,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_fields: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_cover_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<serde_json::Value>,
}

/// Inputs a provider adapter gathers before common provenance is attached.
#[derive(Debug, Clone)]
pub struct RecordDraft {
    pub source_uri: String,
    pub source_product_id: String,
    pub source_sku: String,
    pub publisher: String,
    pub imprint: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub subjects: Vec<String>,
    pub format: Option<String>,
    pub published_on: Option<String>,
    pub isbn_13: Option<String>,
    pub page_count: Option<u32>,
    pub contributors: Vec<Contributor>,
    pub cover_url: String,
    pub cover_attribution: Option<String>,
    pub description: Option<String>,
    pub no_cover_reason: Option<String>,
    pub raw: Option<serde_json::Value>,
}

impl RecordDraft {
    /// Build the normalized record, attaching manifest-driven provenance.
    pub fn build(self, manifest: &ProviderManifest) -> FetchedRecord {
        let provider = manifest.provider.clone();
        let rights_basis = manifest.permission_basis.clone().unwrap_or_else(|| {
            "Operator-authorized public catalog refresh from official publisher sources."
                .to_string()
        });
        let cache_policy = manifest
            .cover_cache_policy
            .clone()
            .unwrap_or_else(|| "cache_allowed".to_string());

        let mut displayed_fields = vec!["title".to_string(), "publisher".to_string()];
        if self.format.is_some() {
            displayed_fields.push("format".to_string());
        }
        displayed_fields.push("storefront_url".to_string());
        for (field, present) in [
            ("contributors", !self.contributors.is_empty()),
            ("published_on", self.published_on.is_some()),
            ("isbn_13", self.isbn_13.is_some()),
            ("cover", !self.cover_url.is_empty()),
            ("description", self.description.is_some()),
            ("subjects", !self.subjects.is_empty()),
        ] {
            if present {
                displayed_fields.push(field.to_string());
            }
        }

        let mut field_sources = BTreeMap::new();
        for field in [
            "title",
            "contributors",
            "publisher",
            "format",
            "published_on",
            "isbn_13",
            "cover",
            "description",
            "storefront_url",
            "subjects",
        ] {
            field_sources.insert(
                field.to_string(),
                FieldSource {
                    provider: provider.clone(),
                    source_uri: self.source_uri.clone(),
                    source_type: "publisher_dataset".to_string(),
                    rights_basis: rights_basis.clone(),
                },
            );
        }

        let attribution_text = self.cover_attribution.unwrap_or_else(|| {
            if self.publisher.trim().is_empty() {
                "Cover via official source".to_string()
            } else {
                format!("Cover via {} official source", self.publisher)
            }
        });

        let missing_fields = if self.isbn_13.is_none() {
            let mut missing = BTreeMap::new();
            missing.insert(
                "isbn_13".to_string(),
                "not present in source record".to_string(),
            );
            Some(missing)
        } else {
            None
        };

        FetchedRecord {
            provider: provider.clone(),
            source_uri: self.source_uri.clone(),
            source_product_id: self.source_product_id,
            source_sku: self.source_sku,
            publisher: self.publisher,
            imprint: self.imprint,
            work: WorkData {
                title: self.title.clone(),
                subtitle: self.subtitle.clone(),
                original_title: None,
                publication_state: "published".to_string(),
                subjects: self.subjects,
            },
            edition: EditionData {
                title: self.title,
                subtitle: self.subtitle,
                format: self.format,
                published_on: self.published_on,
                isbn_13: self.isbn_13,
                page_count: self.page_count,
            },
            contributors: self.contributors,
            displayed_fields,
            curation: Curation {
                status: "approved".to_string(),
                notes: "Operator-authorized full-catalog refresh from public source; generated deterministically with field provenance.".to_string(),
            },
            storefront_url: self.source_uri.clone(),
            field_sources,
            cover: Cover {
                source_url: self.cover_url,
                provider,
                rights_basis: "local_cache_permitted".to_string(),
                attribution_text,
                attribution_url: self.source_uri,
                cache_policy,
            },
            description: self.description,
            missing_fields,
            no_cover_reason: self.no_cover_reason,
            raw: self.raw,
        }
    }
}

/// A content-addressed raw provider response kept alongside normalized rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawSnapshot {
    pub provider: String,
    pub source_uri: String,
    pub fetched_at_unix: u64,
    pub content_type: Option<String>,
    pub sha256: String,
    pub body: String,
}

impl RawSnapshot {
    /// Capture a bounded response body and its SHA-256.
    pub fn capture(provider: &str, response: &FetchResponse) -> Self {
        let body = response.text();
        Self {
            provider: provider.to_string(),
            source_uri: response.final_url.to_string(),
            fetched_at_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
            content_type: response.content_type.clone(),
            sha256: sha256_hex(body.as_bytes()),
            body,
        }
    }
}

/// Records plus their raw snapshots.
#[derive(Debug, Clone, Default)]
pub struct FetchOutcome {
    pub records: Vec<FetchedRecord>,
    pub snapshots: Vec<RawSnapshot>,
    /// Records whose optional detail enrichment was skipped by the bounded
    /// sample limit. Always reported to the caller, never silently dropped.
    pub pending_details: usize,
}

impl FetchOutcome {
    /// Append another page/listing outcome.
    pub fn extend(&mut self, other: Self) {
        self.records.extend(other.records);
        self.snapshots.extend(other.snapshots);
        self.pending_details += other.pending_details;
    }
}

/// Adapter failure surfaced as a typed server error.
#[derive(Debug)]
pub enum AdapterError {
    /// The manifest declares an adapter family this build does not implement.
    Unsupported(ApiKind),
    /// The manifest is missing a field the adapter needs.
    Manifest(String),
    /// Outbound fetch failed.
    Fetch(FetchError),
    /// The provider answered with a document that changed shape.
    Schema(String),
    /// A document was present but could not be parsed.
    Parse(String),
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(kind) => {
                write!(
                    formatter,
                    "provider adapter is not implemented: {}",
                    kind.as_str()
                )
            }
            Self::Manifest(message) => {
                write!(formatter, "provider manifest is incomplete: {message}")
            }
            Self::Fetch(error) => write!(formatter, "provider fetch failed: {error}"),
            Self::Schema(message) => {
                write!(formatter, "provider response schema changed: {message}")
            }
            Self::Parse(message) => write!(
                formatter,
                "provider response could not be parsed: {message}"
            ),
        }
    }
}

impl std::error::Error for AdapterError {}

impl From<FetchError> for AdapterError {
    fn from(error: FetchError) -> Self {
        Self::Fetch(error)
    }
}

/// A provider API adapter.
pub trait ProviderAdapter: Send + Sync {
    /// Adapter family implemented by this value.
    fn kind(&self) -> ApiKind;

    /// Fetch every page for `manifest`.
    fn fetch(
        &self,
        manifest: &ProviderManifest,
        runtime: &AdapterRuntime<'_>,
    ) -> Result<FetchOutcome, AdapterError>;
}

/// Adapter implementation for `kind`, when one exists.
pub fn adapter_for(kind: ApiKind) -> Option<&'static dyn ProviderAdapter> {
    match kind {
        ApiKind::Shopify => Some(&shopify::ADAPTER),
        ApiKind::Woocommerce => Some(&woocommerce::ADAPTER),
        ApiKind::Wordpress => Some(&wordpress::ADAPTER),
        ApiKind::Squarespace => Some(&squarespace::ADAPTER),
    }
}

/// Dispatch a manifest's declared adapter.
pub fn fetch_provider(
    manifest: &ProviderManifest,
    runtime: &AdapterRuntime<'_>,
) -> Result<FetchOutcome, AdapterError> {
    let kind = manifest
        .api_kind()
        .ok_or_else(|| AdapterError::Manifest("api.type is missing or unsupported".into()))?;
    let adapter = adapter_for(kind).ok_or(AdapterError::Unsupported(kind))?;
    adapter.fetch(manifest, runtime)
}

/// Fetch and snapshot a JSON page.
pub(crate) fn fetch_json(
    http: &dyn HttpFetcher,
    provider: &str,
    url: &str,
) -> Result<(serde_json::Value, RawSnapshot), AdapterError> {
    let response = http.get(url, ExpectedContent::Json)?;
    let snapshot = RawSnapshot::capture(provider, &response);
    let value = response
        .json()
        .map_err(|error| AdapterError::Parse(error.to_string()))?;
    Ok((value, snapshot))
}

/// Fetch and snapshot an HTML page.
pub(crate) fn fetch_html(
    http: &dyn HttpFetcher,
    provider: &str,
    url: &str,
) -> Result<(String, RawSnapshot), AdapterError> {
    let response = http.get(url, ExpectedContent::Html)?;
    let snapshot = RawSnapshot::capture(provider, &response);
    Ok((response.text(), snapshot))
}

/// Build a provider endpoint URL from a fixed path and query.
pub(crate) fn endpoint_url(
    endpoint: &str,
    path: &str,
    query: &str,
) -> Result<String, AdapterError> {
    let base = Url::parse(endpoint)
        .map_err(|error| AdapterError::Manifest(format!("invalid endpoint: {error}")))?;
    let mut url = base
        .join(path)
        .map_err(|error| AdapterError::Manifest(format!("invalid endpoint path: {error}")))?;
    url.set_query(Some(query));
    Ok(url.to_string())
}

/// Convert a JSON value to a string id/sku without losing numeric ids.
pub(crate) fn value_to_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

/// Read a string array field, accepting a comma-separated string as well.
pub(crate) fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str().map(str::to_string).or_else(|| {
                    item.get("name")
                        .and_then(|name| name.as_str())
                        .map(str::to_string)
                })
            })
            .collect(),
        Some(serde_json::Value::String(raw)) => raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Deduplicate contributors by case-insensitive name+role.
pub(crate) fn dedupe_contributors(contributors: Vec<Contributor>) -> Vec<Contributor> {
    text::dedupe_contributors(contributors)
}

/// Deduplicate records by source URI plus identifier, and by ISBN.
pub(crate) fn dedupe_records(records: Vec<FetchedRecord>) -> Vec<FetchedRecord> {
    let mut seen_keys = BTreeSet::new();
    let mut seen_isbns = BTreeSet::new();
    let mut output = Vec::new();

    for record in records {
        let isbn = record.edition.isbn_13.clone();
        let key = (
            record.source_uri.clone(),
            isbn.clone().unwrap_or_else(|| record.source_sku.clone()),
        );
        if seen_keys.contains(&key) || isbn.as_ref().is_some_and(|isbn| seen_isbns.contains(isbn)) {
            continue;
        }
        seen_keys.insert(key);
        if let Some(isbn) = isbn {
            seen_isbns.insert(isbn);
        }
        output.push(record);
    }

    output
}

/// SHA-256 lowercase hex.
/// Run `work` over `items` with a bounded worker pool.
///
/// This is the true per-manifest concurrency primitive: at most `limit` worker
/// threads run, results keep input order, and no task is skipped. Adapters use
/// it for optional detail enrichment.
pub fn bounded_map<T, R, F>(items: &[T], limit: usize, work: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = limit.clamp(1, items.len());
    let next = AtomicUsize::new(0);
    let results = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= items.len() {
                        break;
                    }
                    let value = work(&items[index]);
                    results.lock().expect("bounded_map results lock")[index] = Some(value);
                }
            });
        }
    });

    results
        .into_inner()
        .expect("bounded_map results lock")
        .into_iter()
        .map(|value| value.expect("bounded_map worker filled every index"))
        .collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}
