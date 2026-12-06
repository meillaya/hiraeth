//! Manifest-driven scrape and detail extraction on top of the Obscura CLI.
//!
//! `spider.selectors` is provider data: `item` identifies a listing row and
//! every other key names an extraction target. The generic HTML reader in
//! [`crate::adapters::html`] handles the selector subset. Astra House's
//! checked-in manifest has no selectors, so [`crate::spiders`] supplies a
//! compatibility shim for that module.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::adapters::html::{self, DetailRecord};
use crate::adapters::{
    AdapterRuntime, Contributor, FetchOutcome, RawSnapshot, RecordDraft, dedupe_records, pace,
    sha256_hex, text,
};
use crate::manifest::{ManifestError, ManifestExt, ProviderManifest, SourceMode};
use crate::obscura::{ObscuraClient, ObscuraError};
use crate::policy::{PolicyError, UrlPolicy};

/// Failure while scraping or parsing a provider page.
#[derive(Debug)]
pub enum ScrapeError {
    /// Manifest is missing the scrape config.
    Manifest(String),
    /// Provider is not declared as scrape-mode.
    NotScrape(String),
    /// Obscura process failed.
    Obscura(ObscuraError),
    /// The page could not be interpreted.
    Html(String),
    /// The target URL failed outbound policy.
    Policy(PolicyError),
    /// Unknown provider lookup failed.
    Registry(ManifestError),
}

impl fmt::Display for ScrapeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(message) => {
                write!(formatter, "scrape manifest is incomplete: {message}")
            }
            Self::NotScrape(provider) => {
                write!(formatter, "provider is not scrape-mode: {provider}")
            }
            Self::Obscura(error) => write!(formatter, "obscura scrape failed: {error}"),
            Self::Html(message) => {
                write!(formatter, "scrape HTML could not be interpreted: {message}")
            }
            Self::Policy(error) => write!(formatter, "scrape target rejected: {error}"),
            Self::Registry(error) => write!(formatter, "provider lookup failed: {error}"),
        }
    }
}

impl std::error::Error for ScrapeError {}

impl From<ObscuraError> for ScrapeError {
    fn from(error: ObscuraError) -> Self {
        Self::Obscura(error)
    }
}

impl From<ManifestError> for ScrapeError {
    fn from(error: ManifestError) -> Self {
        Self::Registry(error)
    }
}

/// Detail result plus its raw snapshot.
#[derive(Debug, Clone)]
pub struct DetailOutcome {
    pub detail: DetailRecord,
    pub snapshot: RawSnapshot,
}

/// Scrape every manifest start URL and normalize listing rows.
pub fn scrape_manifest(
    manifest: &ProviderManifest,
    obscura: &ObscuraClient,
    timeout: Duration,
    runtime: &AdapterRuntime<'_>,
) -> Result<FetchOutcome, ScrapeError> {
    if manifest.fetch_mode() != Some(SourceMode::Scrape) {
        return Err(ScrapeError::NotScrape(manifest.provider.clone()));
    }
    let spider = manifest
        .spider
        .as_ref()
        .ok_or_else(|| ScrapeError::Manifest("spider block is missing".into()))?;
    if spider.start_urls.is_empty() {
        return Err(ScrapeError::Manifest("spider.start_urls is empty".into()));
    }

    if let Some(outcome) = crate::spiders::scrape_builtin(manifest, obscura, timeout, runtime)? {
        return Ok(outcome);
    }
    if !spider.selectors.contains_key("item") {
        return Err(ScrapeError::Manifest(
            "spider.selectors.item is required by the generic scrape adapter".into(),
        ));
    }

    let policy = UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts());
    let max_bytes = manifest.effective_max_bytes();
    let mut outcome = FetchOutcome::default();

    for (index, start_url) in spider.start_urls.iter().enumerate() {
        if index > 0 {
            pace(manifest, runtime.pacer);
        }
        let html_body = obscura.fetch_html(&policy, start_url, timeout, max_bytes)?;
        outcome.snapshots.push(RawSnapshot {
            provider: manifest.provider.clone(),
            source_uri: start_url.clone(),
            fetched_at_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
            content_type: Some("text/html".to_string()),
            sha256: sha256_hex(html_body.as_bytes()),
            body: html_body.clone(),
        });

        let rows =
            html::scrape_listing(&manifest.provider, start_url, &html_body, &spider.selectors);
        for row in rows {
            if let Some(record) = listing_to_record(manifest, &row.fields, &row.source_uri) {
                outcome.records.push(record);
            }
        }
    }

    outcome.records = dedupe_records(outcome.records);
    Ok(outcome)
}

/// Fetch and parse one allowlisted detail page.
pub fn fetch_detail(
    manifest: &ProviderManifest,
    obscura: &ObscuraClient,
    url: &str,
    timeout: Duration,
    requested_max_bytes: Option<u64>,
) -> Result<DetailOutcome, ScrapeError> {
    validate_detail_url(manifest, url)?;
    let policy = UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts());
    let max_bytes = requested_max_bytes
        .unwrap_or_else(|| manifest.effective_max_bytes())
        .clamp(1, manifest.effective_max_bytes());
    let html_body = obscura.fetch_html(&policy, url, timeout, max_bytes)?;
    let detail = crate::spiders::parse_detail_for_manifest(manifest, url, &html_body);

    let snapshot = RawSnapshot {
        provider: manifest.provider.clone(),
        source_uri: url.to_string(),
        fetched_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        content_type: Some("text/html".to_string()),
        sha256: sha256_hex(html_body.as_bytes()),
        body: html_body.clone(),
    };
    Ok(DetailOutcome { detail, snapshot })
}

/// Detail URLs must be allowlisted, non-query, non-account pages.
pub fn validate_detail_url(manifest: &ProviderManifest, raw: &str) -> Result<(), ScrapeError> {
    if raw.contains('?') || raw.contains('#') {
        return Err(ScrapeError::Manifest(
            "detail URL must not include a query or fragment".into(),
        ));
    }
    let path = url::Url::parse(raw)
        .map_err(|error| ScrapeError::Manifest(format!("detail URL is invalid: {error}")))?
        .path()
        .to_ascii_lowercase();
    if ["/account", "/cart", "/checkout", "/my-account"]
        .iter()
        .any(|segment| path.starts_with(segment))
    {
        return Err(ScrapeError::Manifest(
            "detail URL must not target an account, cart, or checkout page".into(),
        ));
    }

    let policy = UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts());
    policy.validate(raw).map_err(ScrapeError::Policy)?;
    Ok(())
}

fn listing_to_record(
    manifest: &ProviderManifest,
    fields: &BTreeMap<String, String>,
    source_uri: &str,
) -> Option<crate::adapters::FetchedRecord> {
    let title = fields
        .get("title")
        .map(|title| text::collapse_whitespace(title))?;
    if title.trim().is_empty() {
        return None;
    }

    let description = fields
        .get("description")
        .map(|description| text::collapse_whitespace(&text::decode_entities(description)));
    let isbn = fields
        .get("isbn")
        .and_then(|value| text::isbn13_from_text(value))
        .or_else(|| {
            fields
                .get("isbn_13")
                .and_then(|value| text::isbn13_from_text(value))
        })
        .or_else(|| description.as_deref().and_then(text::isbn13_from_text));
    let published_on = fields
        .get("publication_date")
        .and_then(|value| text::date_from_text(value))
        .or_else(|| description.as_deref().and_then(text::date_from_text));
    let format = fields
        .get("format")
        .and_then(|value| text::optional_format_from_text(value))
        .or_else(|| {
            description
                .as_deref()
                .and_then(text::optional_format_from_text)
        });
    let cover_url = fields.get("cover").cloned().unwrap_or_default();
    let publisher = fields
        .get("publisher")
        .cloned()
        .unwrap_or_else(|| manifest.publisher_name().to_string());
    let contributors = fields
        .get("author")
        .or_else(|| fields.get("contributor"))
        .map(|author| {
            vec![Contributor {
                name: text::collapse_whitespace(author),
                role: "author".to_string(),
            }]
        })
        .unwrap_or_default();
    let source_product_id = fields
        .get("source_product_id")
        .or_else(|| fields.get("product_id"))
        .cloned()
        .unwrap_or_default();
    let source_sku = fields.get("sku").cloned().unwrap_or_default();
    let subjects = fields
        .get("subjects")
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(
        RecordDraft {
            source_uri: source_uri.to_string(),
            source_product_id,
            source_sku: isbn.clone().unwrap_or(source_sku),
            publisher,
            imprint: None,
            title,
            subtitle: None,
            subjects,
            format,
            published_on,
            isbn_13: isbn,
            page_count: None,
            contributors,
            cover_url,
            cover_attribution: None,
            description,
            no_cover_reason: None,
            raw: Some(Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                    .collect(),
            )),
        }
        .build(manifest),
    )
}
