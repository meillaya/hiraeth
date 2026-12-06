//! Deep Vellum stealth-catalog compatibility shim.
//!
//! The manifest carries the Sparq card selectors and the vendor allowlist. The
//! listing cards do not contain ISBN/date/description data, so this module
//! follows each product detail page (as the Python spider did) and parses its
//! metadata. URLs still go through the manifest URL policy and Obscura.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::adapters::html::{DetailRecord, Element, HtmlDocument};
use crate::adapters::{
    AdapterRuntime, Contributor, FetchOutcome, RawSnapshot, RecordDraft, fetch_json, pace,
    sha256_hex, string_list, text,
};
use crate::manifest::{ManifestExt, ProviderManifest};
use crate::obscura::ObscuraClient;
use crate::policy::UrlPolicy;
use crate::scrape::ScrapeError;

const MAX_DETAIL_PAGES: usize = 250;
const SHOPIFY_FILES_PREFIX: &str = "/s/files/1/0433/1651/0883/";

#[derive(Debug, Clone)]
struct CatalogCard {
    title: String,
    vendor: String,
    handle: String,
    cover_url: Option<String>,
}

/// Scrape the Deep Vellum collection listing and product details.
pub fn scrape(
    manifest: &ProviderManifest,
    obscura: &ObscuraClient,
    timeout: Duration,
    runtime: &AdapterRuntime<'_>,
) -> Result<FetchOutcome, ScrapeError> {
    let spider = manifest
        .spider
        .as_ref()
        .ok_or_else(|| ScrapeError::Manifest("spider block is missing".into()))?;
    let start_url = spider
        .start_urls
        .first()
        .ok_or_else(|| ScrapeError::Manifest("spider.start_urls is empty".into()))?;
    let endpoint = manifest
        .api
        .as_ref()
        .and_then(|api| api.endpoint.as_deref())
        .unwrap_or("https://store.deepvellum.org")
        .trim_end_matches('/');
    if let Some(outcome) = scrape_products_json(manifest, runtime, endpoint, start_url)? {
        return Ok(outcome);
    }

    let policy = UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts());
    let max_bytes = manifest.effective_max_bytes();
    let mut outcome = FetchOutcome::default();

    let listing = obscura.fetch_html(&policy, start_url, timeout, max_bytes)?;
    outcome
        .snapshots
        .push(snapshot(&manifest.provider, start_url, &listing));
    let allowed_vendors = manifest
        .api
        .as_ref()
        .map(|api| api.allowed_vendors.as_slice())
        .unwrap_or(&[]);
    let mut cards = parse_shopify_events(&listing, endpoint, allowed_vendors);
    if cards.is_empty() {
        cards = parse_catalog(&listing, endpoint, &spider.selectors, allowed_vendors);
    }

    let mut seen = BTreeSet::new();
    for card in cards {
        if !seen.insert(card.handle.clone()) {
            continue;
        }
        if outcome.records.len() >= MAX_DETAIL_PAGES {
            break;
        }
        let detail_url = format!("{endpoint}/products/{}", card.handle);
        pace(manifest, runtime.pacer);
        let html = obscura.fetch_html(&policy, &detail_url, timeout, max_bytes)?;
        outcome
            .snapshots
            .push(snapshot(&manifest.provider, &detail_url, &html));
        let detail = parse_detail(&html, &detail_url);
        outcome
            .records
            .push(card_to_record(manifest, &detail_url, &card, &detail));
    }

    Ok(outcome)
}

/// Parse the escaped `"events":"..."` Shopify collection payload.
///
/// The rendered Squarespace/Shopify page embeds events as a JSON-encoded string
/// inside the HTML; this path is the live source of product handles when the
/// Sparq cards have no anchors. It mirrors the Python spider's parser.
fn parse_shopify_events(
    html: &str,
    endpoint: &str,
    allowed_vendors: &[String],
) -> Vec<CatalogCard> {
    let allowed = allowed_vendors
        .iter()
        .map(|vendor| vendor.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let mut cards = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cursor = 0;

    while let Some(offset) = html[cursor..].find("\"events\":\"") {
        let start = cursor + offset + "\"events\":\"".len();
        let Some(end) = escaped_string_end(html, start) else {
            break;
        };
        let escaped = &html[start..end];
        cursor = end + 1;
        let Ok(decoded) = serde_json::from_str::<String>(&format!("\"{escaped}\"")) else {
            continue;
        };
        let Ok(events) = serde_json::from_str::<Value>(&decoded) else {
            continue;
        };
        let Some(events) = events.as_array() else {
            continue;
        };
        for event in events {
            let Some(parts) = event.as_array() else {
                continue;
            };
            if parts.len() != 2 || parts[0].as_str() != Some("collection_viewed") {
                continue;
            }
            let Some(variants) = parts[1]
                .get("collection")
                .and_then(|collection| collection.get("productVariants"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for variant in variants {
                let Some(product) = variant.get("product") else {
                    continue;
                };
                let product_type = product
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if !product_type.is_empty() && product_type != "books" {
                    continue;
                }
                let title = product
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let vendor = product
                    .get("vendor")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let url = product.get("url").and_then(Value::as_str).unwrap_or("");
                let Some(handle) = handle_from_path(url) else {
                    continue;
                };
                if title.is_empty() || vendor.is_empty() || !seen.insert(handle.clone()) {
                    continue;
                }
                if !allowed.is_empty() && !allowed.contains(&vendor.to_ascii_lowercase()) {
                    continue;
                }
                let cover_url = variant
                    .get("image")
                    .and_then(|image| image.get("src"))
                    .and_then(Value::as_str)
                    .and_then(|raw| absolute_cover(endpoint, raw));
                cards.push(CatalogCard {
                    title: title.to_string(),
                    vendor: vendor.to_string(),
                    handle,
                    cover_url,
                });
            }
        }
    }

    cards
}

fn escaped_string_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

fn parse_catalog(
    html: &str,
    endpoint: &str,
    selectors: &std::collections::BTreeMap<String, Value>,
    allowed_vendors: &[String],
) -> Vec<CatalogCard> {
    let Some(item_selector) = selectors.get("item").and_then(Value::as_str) else {
        return Vec::new();
    };
    let document = HtmlDocument::parse(html);
    let allowed = allowed_vendors
        .iter()
        .map(|vendor| vendor.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let mut cards = Vec::new();
    let mut seen = BTreeSet::new();

    for item in document.select(item_selector) {
        let title = selector_text(item, selectors.get("title")).unwrap_or_default();
        let vendor = selector_text(item, selectors.get("publisher")).unwrap_or_default();
        if !allowed.is_empty() && !allowed.contains(&vendor.to_ascii_lowercase()) {
            continue;
        }
        let Some(handle) = card_handle(item) else {
            continue;
        };
        if !seen.insert(handle.clone()) {
            continue;
        }
        let cover_url = selectors
            .get("cover")
            .and_then(Value::as_str)
            .and_then(|selector| item.select_value(selector))
            .and_then(|raw| absolute_cover(endpoint, &raw));
        cards.push(CatalogCard {
            title,
            vendor,
            handle,
            cover_url,
        });
    }
    cards
}

fn selector_text(item: &Element, selector: Option<&Value>) -> Option<String> {
    selector
        .and_then(Value::as_str)
        .and_then(|selector| item.select_value(selector))
        .filter(|value| !value.is_empty())
}

fn card_handle(item: &Element) -> Option<String> {
    let mut handle = None;
    item.walk(&mut |element| {
        if handle.is_some() {
            return;
        }
        if let Some(value) = element.attr("data-handle")
            && is_handle(value)
        {
            handle = Some(value.to_string());
        }
        if handle.is_none()
            && let Some(href) = element.attr("href")
            && let Ok(url) = Url::parse(href)
                .or_else(|_| Url::parse(&format!("https://store.deepvellum.org{href}")))
            && let Some(found) = handle_from_path(url.path())
        {
            handle = Some(found);
        }
    });
    handle
}

fn handle_from_path(path: &str) -> Option<String> {
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() >= 2 && segments[segments.len() - 2] == "products" {
        let handle = segments[segments.len() - 1];
        if is_handle(handle) {
            return Some(handle.to_string());
        }
    }
    None
}

fn is_handle(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn absolute_cover(endpoint: &str, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let joined = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        Url::parse(endpoint).ok()?.join(raw).ok()?.to_string()
    };
    Some(normalize_cover(&joined))
}

fn normalize_cover(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return raw.to_string();
    };
    if url.host_str() == Some("store.deepvellum.org") && url.path().starts_with("/cdn/shop/") {
        let rest = url.path().trim_start_matches("/cdn/shop/").to_string();
        return format!("https://cdn.shopify.com{SHOPIFY_FILES_PREFIX}{rest}");
    }
    if url.scheme() == "http" {
        let _ = url.set_scheme("https");
    }
    url.to_string()
}

fn card_to_record(
    manifest: &ProviderManifest,
    detail_url: &str,
    card: &CatalogCard,
    detail: &DetailRecord,
) -> crate::adapters::FetchedRecord {
    let title = detail.title.clone().unwrap_or_else(|| card.title.clone());
    let publisher = if card.vendor.is_empty() {
        manifest.publisher_name().to_string()
    } else {
        card.vendor.clone()
    };
    let cover_url = card.cover_url.clone().or_else(|| detail.cover_url.clone());
    let format = detail
        .format
        .clone()
        .unwrap_or_else(|| "paperback".to_string());

    RecordDraft {
        source_uri: detail_url.to_string(),
        source_product_id: card.handle.clone(),
        source_sku: detail.isbn_13.clone().unwrap_or_default(),
        publisher,
        imprint: None,
        title,
        subtitle: None,
        subjects: Vec::new(),
        format: Some(format),
        published_on: detail.published_on.clone(),
        isbn_13: detail.isbn_13.clone(),
        page_count: detail.page_count,
        contributors: detail.contributors.clone(),
        cover_url: cover_url.clone().unwrap_or_default(),
        cover_attribution: Some("Cover via Deep Vellum official source".to_string()),
        description: detail.description.clone(),
        no_cover_reason: if cover_url.is_none() {
            Some("detail_page_missing_cover".to_string())
        } else {
            None
        },
        raw: None,
    }
    .build(manifest)
}

/// Fetch the Shopify `products.json` collection pages.
///
/// Deep Vellum's rendered listing only exposes the first event page (50
/// handles). The public Shopify collection endpoint paginates the full catalog
/// and includes descriptions/ISBN metadata, so try it before the stealth
/// listing path and fall back silently when it is unavailable.
fn scrape_products_json(
    manifest: &ProviderManifest,
    runtime: &AdapterRuntime<'_>,
    endpoint: &str,
    start_url: &str,
) -> Result<Option<FetchOutcome>, ScrapeError> {
    let Ok(mut url) = Url::parse(start_url) else {
        return Ok(None);
    };
    url.set_path(&format!(
        "{}/products.json",
        url.path().trim_end_matches('/')
    ));
    let mut outcome = FetchOutcome::default();
    let mut page = 1u32;

    loop {
        if page > runtime.max_pages {
            return Err(ScrapeError::Manifest(
                "deep vellum products.json pagination exceeded the page cap".into(),
            ));
        }
        if page > 1 {
            pace(manifest, runtime.pacer);
        }
        url.set_query(Some(&format!("limit=250&page={page}")));
        let Ok((value, snapshot)) = fetch_json(runtime.http, &manifest.provider, url.as_str())
        else {
            return Ok(None);
        };
        outcome.snapshots.push(snapshot);
        let products = match value.get("products") {
            Some(serde_json::Value::Array(products)) => products,
            _ => return Ok(None),
        };
        if products.is_empty() {
            break;
        }
        for product in products {
            if let Some(record) = product_to_record(manifest, endpoint, product) {
                outcome.records.push(record);
            }
        }
        if products.len() < 250 {
            break;
        }
        page += 1;
    }

    if outcome.records.is_empty() {
        return Ok(None);
    }
    Ok(Some(outcome))
}

fn product_to_record(
    manifest: &ProviderManifest,
    endpoint: &str,
    product: &serde_json::Value,
) -> Option<crate::adapters::FetchedRecord> {
    let product_type = product
        .get("product_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !product_type.is_empty() && product_type != "books" {
        return None;
    }
    let title = product
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let handle = product
        .get("handle")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let vendor = product
        .get("vendor")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() || handle.is_empty() || vendor.is_empty() {
        return None;
    }
    let allowed = manifest
        .api
        .as_ref()
        .map(|api| api.allowed_vendors.as_slice())
        .unwrap_or(&[]);
    if !allowed.is_empty()
        && !allowed
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&vendor))
    {
        return None;
    }

    let description = product
        .get("body_html")
        .and_then(serde_json::Value::as_str)
        .and_then(text::strip_html);
    let subjects = string_list(product.get("tags"));
    let mut contributors = contributors_from_description(description.as_deref());
    if contributors.is_empty() {
        contributors = description
            .as_deref()
            .map(text::contributors_from_text)
            .unwrap_or_default();
    }
    if contributors.is_empty() {
        contributors = text::contributors_from_tags(&subjects);
    }
    let variants = product
        .get("variants")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let sku = variants
        .first()
        .and_then(|variant| variant.get("sku"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .replace('-', "");
    let isbn = description
        .as_deref()
        .and_then(text::isbn13_from_text)
        .or_else(|| {
            (sku.len() == 13 && sku.chars().all(|character| character.is_ascii_digit()))
                .then_some(sku.clone())
        });
    let published_on = description
        .as_deref()
        .and_then(text::date_from_text)
        .or_else(|| {
            product
                .get("published_at")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| value.get(..10))
                .map(str::to_string)
        });
    let format = variants
        .first()
        .and_then(|variant| variant.get("title"))
        .and_then(serde_json::Value::as_str)
        .and_then(text::optional_format_from_text)
        .unwrap_or_else(|| "paperback".to_string());
    let cover_url = product
        .get("images")
        .and_then(serde_json::Value::as_array)
        .and_then(|images| images.first())
        .and_then(|image| image.get("src"))
        .and_then(serde_json::Value::as_str)
        .map(normalize_cover);
    Some(
        RecordDraft {
            source_uri: format!("{endpoint}/products/{handle}"),
            source_product_id: handle,
            source_sku: isbn.clone().unwrap_or_else(|| sku.clone()),
            publisher: vendor,
            imprint: None,
            title,
            subtitle: None,
            subjects,
            format: Some(format),
            published_on,
            isbn_13: isbn,
            page_count: None,
            contributors,
            cover_url: cover_url.clone().unwrap_or_default(),
            cover_attribution: Some("Cover via Deep Vellum official source".to_string()),
            description,
            no_cover_reason: if cover_url.is_none() {
                Some("source_page_missing_cover".to_string())
            } else {
                None
            },
            raw: None,
        }
        .build(manifest),
    )
}

/// Parse one Deep Vellum product detail page.
pub fn parse_detail(html: &str, source_uri: &str) -> DetailRecord {
    let document = HtmlDocument::parse(html);
    let description = document
        .select_value(".product-single__description.rte::text")
        .or_else(|| document.select_value(".product-single__description::text"));
    let title = document
        .select_value(".product-single__title::text")
        .or_else(|| document.select_value("h1::text"));
    let body_text = document.text();
    let mut contributors = contributors_from_description(description.as_deref());
    if contributors.is_empty() {
        contributors = description
            .as_deref()
            .map(text::contributors_from_text)
            .unwrap_or_default();
    }
    let cover_url = first_image_url(&document);
    let format = text::optional_format_from_text(description.as_deref().unwrap_or(&body_text));

    DetailRecord {
        vendor: "deep_vellum_official_store".to_string(),
        source_uri: source_uri.to_string(),
        title,
        contributors,
        isbn_13: text::isbn13_from_text(&body_text),
        published_on: text::date_from_text(&body_text),
        format,
        page_count: None,
        cover_url,
        description,
    }
}

fn contributors_from_description(description: Option<&str>) -> Vec<Contributor> {
    let Some(description) = description else {
        return Vec::new();
    };
    let text = text::collapse_whitespace(description);
    let mut contributors = Vec::new();

    if let Some(author) = name_after(
        &text,
        "By ",
        &[
            " Translated by ",
            " ISBN:",
            " ISBN ",
            " Publication Date:",
            " Paperback:",
            " Hardcover:",
            " |",
        ],
    ) {
        contributors.push(Contributor {
            name: author,
            role: "author".to_string(),
        });
    }
    if let Some(translator) = name_after(
        &text,
        "Translated by ",
        &[
            " ISBN:",
            " ISBN ",
            " Publication Date:",
            " Paperback:",
            " Hardcover:",
            " |",
        ],
    ) {
        contributors.push(Contributor {
            name: translator,
            role: "translator".to_string(),
        });
    }
    contributors
}

fn name_after(text: &str, marker: &str, terminators: &[&str]) -> Option<String> {
    let index = text.find(marker)?;
    let tail = &text[index + marker.len()..];
    let end = terminators
        .iter()
        .filter_map(|terminator| tail.find(terminator))
        .min()
        .unwrap_or(tail.len());
    let name = tail[..end]
        .trim()
        .trim_matches(|character: char| matches!(character, ',' | ';' | '.' | '-' | ':'))
        .to_string();
    (!name.is_empty()).then_some(name)
}

fn first_image_url(document: &HtmlDocument) -> Option<String> {
    let mut found = None;
    document.root.walk(&mut |element| {
        if found.is_some() || element.tag != "img" {
            return;
        }
        let raw = element
            .attr("data-src")
            .or_else(|| element.attr("src"))
            .unwrap_or("");
        if !raw.trim().is_empty() {
            found = Some(normalize_cover(raw));
        }
    });
    found
}

fn snapshot(provider: &str, source_uri: &str, body: &str) -> RawSnapshot {
    RawSnapshot {
        provider: provider.to_string(),
        source_uri: source_uri.to_string(),
        fetched_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        content_type: Some("text/html".to_string()),
        sha256: sha256_hex(body.as_bytes()),
        body: body.to_string(),
    }
}
