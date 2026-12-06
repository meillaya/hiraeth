//! Built-in providers whose checked-in manifests cannot fully express their
//! original Scrapling spider.
//!
//! Astra House's manifest has an empty `spider.selectors` table, and Deep
//! Vellum exposes detail metadata only on product pages. These modules port the
//! corresponding Python spider behavior while keeping provider endpoints,
//! hosts, vendor filters, and delays in the manifest. They are compatibility
//! shims, not a second policy source: every URL still goes through
//! [`UrlPolicy`](crate::policy::UrlPolicy) via [`ObscuraClient`].

pub mod astra_house;
pub mod deep_vellum;
pub mod two_lines;

use std::time::Duration;

use crate::adapters::html::DetailRecord;
use crate::adapters::{AdapterRuntime, FetchOutcome};
use crate::manifest::ProviderManifest;
use crate::obscura::ObscuraClient;
use crate::scrape::ScrapeError;

/// Run a built-in spider when the manifest's module is recognized.
///
/// Returns `Ok(None)` when the module has no built-in implementation.
pub fn scrape_builtin(
    manifest: &ProviderManifest,
    obscura: &ObscuraClient,
    timeout: Duration,
    runtime: &AdapterRuntime<'_>,
) -> Result<Option<FetchOutcome>, ScrapeError> {
    let module = manifest
        .spider
        .as_ref()
        .and_then(|spider| spider.module.as_deref())
        .unwrap_or("");
    match module {
        "astra_house" => astra_house::scrape(manifest, obscura, timeout, runtime).map(Some),
        "deep_vellum" => deep_vellum::scrape(manifest, obscura, timeout, runtime).map(Some),
        _ => Ok(None),
    }
}

/// Choose the provider-specific detail parser for `/detail`.
pub fn parse_detail_for_manifest(
    manifest: &ProviderManifest,
    source_uri: &str,
    html: &str,
) -> DetailRecord {
    let module = manifest
        .spider
        .as_ref()
        .and_then(|spider| spider.module.as_deref())
        .unwrap_or("");
    if module == "astra_house" {
        astra_house::parse_detail(html, source_uri, manifest).to_detail_record(source_uri)
    } else if module == "deep_vellum" {
        deep_vellum::parse_detail(html, source_uri)
    } else if manifest.provider == "two_lines_press_official_store" {
        two_lines::parse_detail(html, source_uri)
    } else {
        crate::adapters::html::parse_detail(&manifest.provider, source_uri, html)
    }
}
