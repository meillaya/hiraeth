//! Squarespace collection JSON adapter.
//!
//! Four checked-in providers use Squarespace's `?format=json` collection shape.
//! The adapter fetches the collection JSON, the corresponding HTML listing (for
//! `data-item-id` cover URLs), and — when the manifest declares a `cover_source`
//! print listing — a second collection used as the canonical print title/cover
//! authority. Provider choices stay in the manifest.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::manifest::{ApiKind, ManifestExt, ProviderManifest};

use super::html::HtmlDocument;
use super::{
    AdapterError, AdapterRuntime, Contributor, FetchOutcome, ProviderAdapter, RawSnapshot,
    RecordDraft, fetch_html, fetch_json, pace, string_list, text, value_to_string,
};

/// Stateless Squarespace adapter.
#[derive(Debug, Clone, Copy, Default)]
pub struct SquarespaceAdapter;

/// Shared instance used by the adapter registry.
pub static ADAPTER: SquarespaceAdapter = SquarespaceAdapter;

const EXCLUDED_CATEGORIES: [&str; 5] = ["bundles", "gift cards", "gift card", "merch", "sideline"];
const EXCLUDED_KEYWORDS: [&str; 4] = ["bundle", "subscription", "subscriber", "gift card"];
const EDITION_KEYWORDS: [&str; 10] = [
    "paperback",
    "hardcover",
    "print",
    "ebook",
    "e-book",
    "epub",
    "pdf",
    "chapbook",
    "digital",
    "out of print",
];
const AUTHOR_REJECT_KEYWORDS: [&str; 7] = [
    "translated",
    "edited",
    "introduction",
    "foreword",
    "afterword",
    "chapbook",
    "anthology",
];

#[derive(Debug, Clone)]
struct PrintEntry {
    title: String,
    cover_url: String,
    source_uri: String,
}

impl ProviderAdapter for SquarespaceAdapter {
    fn kind(&self) -> ApiKind {
        ApiKind::Squarespace
    }

    fn fetch(
        &self,
        manifest: &ProviderManifest,
        runtime: &AdapterRuntime<'_>,
    ) -> Result<FetchOutcome, AdapterError> {
        let api = manifest
            .api
            .as_ref()
            .ok_or_else(|| AdapterError::Manifest("api block is missing".into()))?;
        let endpoint = api
            .endpoint
            .as_deref()
            .ok_or_else(|| AdapterError::Manifest("api.endpoint is missing".into()))?
            .trim_end_matches('/');
        let publisher = manifest.publisher_name().to_string();
        let mut outcome = FetchOutcome::default();

        let json_url = with_json_format(endpoint)?;
        let (data, snapshot) = fetch_json(runtime.http, &manifest.provider, &json_url)?;
        outcome.snapshots.push(snapshot);

        // A "Squarespace" manifest may front a Shopify store whose collection
        // endpoint redirects to Shopify's `products` payload (observed for
        // Charco Press). Parse that shape instead of returning zero records.
        if collection_items(&data).is_empty()
            && let Some(products) = data.get("products").and_then(Value::as_array)
        {
            let origin = Url::parse(endpoint)
                .map(|url| url.origin().ascii_serialization())
                .unwrap_or_default();
            outcome.records = super::shopify::products_to_records(manifest, &origin, products);
            return Ok(outcome);
        }

        pace(manifest, runtime.pacer);
        let (listing_html, snapshot) = fetch_html(runtime.http, &manifest.provider, endpoint)?;
        outcome.snapshots.push(snapshot);
        let listing_covers = listing_cover_urls(&listing_html, endpoint);

        let print_index = if let Some(cover_source) = manifest.cover_source.as_ref() {
            match cover_source.endpoint.as_deref() {
                Some(cover_endpoint) if !cover_endpoint.trim().is_empty() => fetch_print_index(
                    manifest,
                    runtime,
                    cover_endpoint.trim(),
                    &mut outcome.snapshots,
                ),
                _ => BTreeMap::new(),
            }
        } else {
            BTreeMap::new()
        };

        let items = collection_items(&data);
        let mut records = Vec::new();
        for item in items {
            if !is_book_item(item) {
                continue;
            }
            let mut record = item_to_record(item, manifest, endpoint, &publisher, &listing_covers);
            if !print_index.is_empty() {
                align_print_metadata(&mut record, &print_index);
            }
            if !record.contributors.is_empty() {
                records.push(record);
            }
        }
        outcome.records = records;
        Ok(outcome)
    }
}

fn collection_items(data: &Value) -> Vec<&Value> {
    if let Some(collection) = data.get("collection")
        && let Some(items) = collection.get("items").and_then(Value::as_array)
        && !items.is_empty()
    {
        return items.iter().collect();
    }
    data.get("items")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default()
}

fn with_json_format(endpoint: &str) -> Result<String, AdapterError> {
    let mut url = Url::parse(endpoint)
        .map_err(|error| AdapterError::Manifest(format!("invalid endpoint: {error}")))?;
    let mut pairs = url
        .query_pairs()
        .filter(|(key, _)| key != "format")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    pairs.push(("format".to_string(), "json".to_string()));
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, value) in pairs {
            query.append_pair(&key, &value);
        }
    }
    Ok(url.to_string())
}

fn listing_cover_urls(html: &str, endpoint: &str) -> BTreeMap<String, String> {
    let document = HtmlDocument::parse(html);
    let mut covers = BTreeMap::new();
    document.root.walk(&mut |element| {
        let Some(item_id) = element.attr("data-item-id") else {
            return;
        };
        let image = if element.tag == "img" {
            Some(element)
        } else {
            element.select_first("img")
        };
        let Some(image) = image else {
            return;
        };
        let raw = image
            .attr("data-src")
            .or_else(|| image.attr("data-image"))
            .or_else(|| image.attr("src"))
            .unwrap_or("");
        let cover = absolute_url(endpoint, raw);
        if usable_cover_url(&cover) {
            covers.insert(item_id.to_string(), cover);
        }
    });
    covers
}

fn fetch_print_index(
    manifest: &ProviderManifest,
    runtime: &AdapterRuntime<'_>,
    cover_endpoint: &str,
    snapshots: &mut Vec<RawSnapshot>,
) -> BTreeMap<String, PrintEntry> {
    // Cover-source failure is a miss, matching the sidecar: the record keeps
    // its own cover rather than failing the whole provider fetch.
    let Ok(json_url) = with_json_format(cover_endpoint) else {
        return BTreeMap::new();
    };
    pace(manifest, runtime.pacer);
    let Ok((data, snapshot)) = fetch_json(runtime.http, &manifest.provider, &json_url) else {
        return BTreeMap::new();
    };
    snapshots.push(snapshot);

    pace(manifest, runtime.pacer);
    let Ok((html, snapshot)) = fetch_html(runtime.http, &manifest.provider, cover_endpoint) else {
        return BTreeMap::new();
    };
    snapshots.push(snapshot);
    let html_covers = listing_cover_urls(&html, cover_endpoint);

    let mut index = BTreeMap::new();
    for item in collection_items(&data) {
        if !is_book_item(item) {
            continue;
        }
        let cover_url = cover_url(item, &html_covers);
        let key = title_key(item_title(item));
        if !cover_url.is_empty() && !key.is_empty() {
            index.entry(key).or_insert(PrintEntry {
                title: work_title(item_title(item)),
                cover_url,
                source_uri: item_source_uri(item, cover_endpoint),
            });
        }
    }
    index
}

fn item_to_record(
    item: &Value,
    manifest: &ProviderManifest,
    endpoint: &str,
    publisher: &str,
    listing_covers: &BTreeMap<String, String>,
) -> super::FetchedRecord {
    let item_id = item.get("id").map(value_to_string).unwrap_or_default();
    let source_uri = item_source_uri(item, endpoint);
    let raw_title = item_title(item);
    let title = work_title(raw_title);
    let body = item
        .get("body")
        .and_then(Value::as_str)
        .filter(|body| !body.is_empty())
        .or_else(|| item.get("excerpt").and_then(Value::as_str))
        .unwrap_or("");
    let description = text::strip_html(body);
    let custom = item.get("customContent");
    let custom_isbn = custom
        .and_then(|custom| custom.get("isbn"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let custom_digits = custom_isbn
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>();
    let isbn = (custom_digits.len() == 13)
        .then_some(custom_digits)
        .or_else(|| first_variant_sku(item))
        .or_else(|| text::isbn13_from_text(&text::strip_html(body).unwrap_or_default()));
    let author = custom
        .and_then(|custom| custom.get("author"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|author| !author.trim().is_empty())
        .or_else(|| author_from_excerpt(body));
    let author = author.and_then(|author| clean_author(&author));
    let custom_format = custom
        .and_then(|custom| custom.get("format"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let format = format_from_item(item, custom_format);
    let published_on = custom
        .and_then(|custom| custom.get("publishedOn"))
        .and_then(Value::as_str)
        .and_then(|value| value.get(..10))
        .map(str::to_string);
    let cover_url = cover_url(item, listing_covers);
    let variant_id = primary_variant_id(item);
    let contributors = author
        .map(|name| {
            vec![Contributor {
                name,
                role: "author".to_string(),
            }]
        })
        .unwrap_or_default();
    let tags = string_list(item.get("tags"));
    let source_sku = isbn.clone().unwrap_or_default();
    let edition_isbn = isbn.filter(|isbn| isbn.chars().count() == 13);

    RecordDraft {
        source_uri: source_uri.clone(),
        source_product_id: format!("{item_id}-{}", variant_id.as_deref().unwrap_or("default")),
        source_sku,
        publisher: publisher.to_string(),
        imprint: None,
        title,
        subtitle: None,
        subjects: tags,
        format: Some(format),
        published_on,
        isbn_13: edition_isbn,
        page_count: None,
        contributors,
        cover_url: cover_url.clone(),
        cover_attribution: Some("Cover via official source".to_string()),
        description,
        no_cover_reason: if cover_url.is_empty() {
            Some("no usable cover image URL present in source record".to_string())
        } else {
            None
        },
        raw: None,
    }
    .build(manifest)
}

fn item_title(item: &Value) -> &str {
    item.get("title").and_then(Value::as_str).unwrap_or("")
}

fn item_source_uri(item: &Value, endpoint: &str) -> String {
    let full_url = item.get("fullUrl").and_then(Value::as_str).unwrap_or("");
    if full_url.is_empty() {
        format!(
            "{endpoint}/{}",
            item.get("id").map(value_to_string).unwrap_or_default()
        )
    } else {
        absolute_url(endpoint, full_url)
    }
}

fn absolute_url(endpoint: &str, raw: &str) -> String {
    let raw = raw.trim();
    if raw.starts_with("https://") || raw.starts_with("http://") {
        return raw.to_string();
    }
    if raw.is_empty() {
        return String::new();
    }
    Url::parse(endpoint)
        .ok()
        .and_then(|base| base.join(raw).ok())
        .map(|url| url.to_string())
        .unwrap_or_default()
}

fn usable_cover_url(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let lowered = raw.to_ascii_lowercase();
    if lowered.contains("no-image") || lowered.contains("/static/book-cover/") {
        return false;
    }
    if let Ok(url) = Url::parse(raw)
        && url.host_str() == Some("static1.squarespace.com")
        && url.path().ends_with('/')
    {
        return false;
    }
    true
}

fn cover_url(item: &Value, listing_covers: &BTreeMap<String, String>) -> String {
    let item_id = item.get("id").map(value_to_string).unwrap_or_default();
    if let Some(cover) = listing_covers.get(&item_id) {
        return cover.clone();
    }

    if let Some(assets) = item.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let media_type = asset.get("mediaType").and_then(Value::as_str).unwrap_or("");
            if !media_type.starts_with("image") {
                continue;
            }
            let cover = asset
                .get("absoluteUrl")
                .and_then(Value::as_str)
                .or_else(|| asset.get("assetUrl").and_then(Value::as_str))
                .unwrap_or("");
            if usable_cover_url(cover) {
                return cover.to_string();
            }
        }
    }

    if let Some(asset_url) = item.get("assetUrl").and_then(Value::as_str)
        && usable_cover_url(asset_url)
    {
        return asset_url.to_string();
    }

    if let Some(main_image) = item
        .get("structuredContent")
        .and_then(|content| content.get("mainImage"))
    {
        let cover = main_image
            .get("absoluteUrl")
            .and_then(Value::as_str)
            .or_else(|| main_image.get("assetUrl").and_then(Value::as_str))
            .unwrap_or("");
        if usable_cover_url(cover) {
            return cover.to_string();
        }
    }

    String::new()
}

fn primary_variant_id(item: &Value) -> Option<String> {
    item.get("structuredContent")
        .and_then(|content| content.get("variants"))
        .and_then(Value::as_array)
        .and_then(|variants| variants.first())
        .and_then(|variant| variant.get("id"))
        .map(value_to_string)
        .filter(|id| !id.is_empty())
}

fn first_variant_sku(item: &Value) -> Option<String> {
    let variants = item
        .get("structuredContent")
        .and_then(|content| content.get("variants"))
        .and_then(Value::as_array)?;
    for variant in variants {
        let sku = variant
            .get("sku")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('-', "");
        if sku.len() == 13 && sku.chars().all(|character| character.is_ascii_digit()) {
            return Some(sku);
        }
    }
    None
}

fn author_from_excerpt(excerpt: &str) -> Option<String> {
    let document = HtmlDocument::parse(excerpt);
    for tag in ["h1", "h2", "h3", "h4", "h5", "h6"] {
        if let Some(heading) = document.select_first(tag) {
            let value = heading.text();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }

    for paragraph in document.select("p") {
        let value = paragraph.text();
        let lowered = value.to_ascii_lowercase();
        for prefix in ["by ", "edited by ", "translated by "] {
            if lowered.starts_with(prefix) {
                let name = value[prefix.len()..]
                    .split([',', ';'])
                    .next()
                    .unwrap_or("")
                    .trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }

    let text = text::strip_html(excerpt).unwrap_or_default();
    text::contributors_from_text(&text)
        .into_iter()
        .find(|contributor| contributor.role == "author")
        .map(|contributor| contributor.name)
}

fn clean_author(raw: &str) -> Option<String> {
    let value = text::collapse_whitespace(raw);
    if value.is_empty() || value.len() > 120 {
        return None;
    }
    let lowered = value.to_ascii_lowercase();
    if AUTHOR_REJECT_KEYWORDS
        .iter()
        .any(|keyword| lowered.contains(keyword))
    {
        return None;
    }
    Some(value)
}

fn format_from_item(item: &Value, custom_format: &str) -> String {
    if !custom_format.trim().is_empty() {
        return custom_format.trim().to_ascii_lowercase();
    }
    let categories = string_list(item.get("categories"))
        .into_iter()
        .map(|category| category.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    if categories.contains("digital") {
        return "ebook".to_string();
    }
    if categories.contains("print") {
        return "paperback".to_string();
    }
    if item
        .get("structuredContent")
        .and_then(|content| content.get("productType"))
        .and_then(Value::as_u64)
        == Some(2)
    {
        return "ebook".to_string();
    }
    "paperback".to_string()
}

fn is_book_item(item: &Value) -> bool {
    let categories = string_list(item.get("categories"))
        .into_iter()
        .map(|category| category.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if categories
        .iter()
        .any(|category| EXCLUDED_CATEGORIES.contains(&category.as_str()))
    {
        return false;
    }
    let haystack = format!(
        "{} {} {}",
        item_title(item).to_ascii_lowercase(),
        item.get("urlId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase(),
        categories.join(" ")
    );
    !EXCLUDED_KEYWORDS
        .iter()
        .any(|keyword| haystack.contains(keyword))
}

fn strip_edition_suffixes(raw: &str) -> String {
    let mut value = text::collapse_whitespace(raw);
    loop {
        let trimmed = value.trim().trim_end_matches([',', ';', ':']).to_string();
        let mut changed = false;

        if (trimmed.ends_with(')') || trimmed.ends_with(']'))
            && let Some(open) = trimmed.rfind(['(', '['])
        {
            let group = &trimmed[open + 1..trimmed.len() - 1];
            if contains_edition_keyword(group) {
                value = trimmed[..open].trim().to_string();
                changed = true;
            }
        }

        if !changed
            && let Some(index) = trimmed.rfind(['-', '–', '—'])
            && let Some(separator) = trimmed[index..].chars().next()
        {
            let tail = &trimmed[index + separator.len_utf8()..];
            if contains_edition_keyword(tail) {
                value = trimmed[..index].trim().to_string();
                changed = true;
            }
        }

        if !changed {
            break;
        }
    }
    value
}

fn contains_edition_keyword(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    EDITION_KEYWORDS
        .iter()
        .any(|keyword| lowered.contains(keyword))
}

fn work_title(raw: &str) -> String {
    let stripped = strip_edition_suffixes(raw);
    let collapsed = text::collapse_whitespace(&stripped)
        .trim_matches(|character: char| matches!(character, ' ' | ',' | ';' | ':' | '-'))
        .to_string();
    collapsed.replace(" : ", ": ")
}

fn title_key(raw: &str) -> String {
    let normalized = work_title(raw)
        .nfkc()
        .collect::<String>()
        .replace(['\u{2019}', '\u{2018}'], "'");
    let before_colon = normalized.split(':').next().unwrap_or("").to_string();
    before_colon
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn match_print_entry<'a>(
    index: &'a BTreeMap<String, PrintEntry>,
    title: &str,
) -> Option<&'a PrintEntry> {
    let key = title_key(title);
    if key.is_empty() {
        return None;
    }
    if let Some(entry) = index.get(&key) {
        return Some(entry);
    }
    let candidates = index
        .keys()
        .filter(|candidate| {
            candidate.starts_with(&format!("{key} ")) || key.starts_with(&format!("{candidate} "))
        })
        .collect::<Vec<_>>();
    (candidates.len() == 1).then(|| index.get(candidates[0]).expect("candidate exists"))
}

fn align_print_metadata(record: &mut super::FetchedRecord, index: &BTreeMap<String, PrintEntry>) {
    let Some(entry) = match_print_entry(index, &record.work.title) else {
        return;
    };
    record.work.title = entry.title.clone();

    if !matches!(
        record.edition.format.as_deref(),
        Some("paperback" | "hardcover")
    ) {
        return;
    }

    record.cover.source_url = entry.cover_url.clone();
    record.cover.attribution_url = entry.source_uri.clone();
    if let Some(field_source) = record.field_sources.get_mut("cover") {
        field_source.source_uri = entry.source_uri.clone();
    }
    record.no_cover_reason = None;
    if !record.displayed_fields.iter().any(|field| field == "cover") {
        record.displayed_fields.push("cover".to_string());
    }
}
