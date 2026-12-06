//! Shopify `products.json` adapter.
//!
//! Provider settings come from the manifest: `api.endpoint`,
//! `api.collection_path(s)`, `api.allowed_vendors`, and
//! `api.vendor_as_author`. No provider slug is referenced in this file.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::manifest::{ApiKind, ManifestExt, ProviderManifest};

use super::{
    AdapterError, AdapterRuntime, Contributor, FetchOutcome, FetchedRecord, ProviderAdapter,
    RecordDraft, dedupe_contributors, dedupe_records, endpoint_url, fetch_json, pace, string_list,
    text, value_to_string,
};

/// Stateless Shopify adapter.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShopifyAdapter;

/// Shared instance used by the adapter registry.
pub static ADAPTER: ShopifyAdapter = ShopifyAdapter;

const PAGE_SIZE: usize = 250;
const GENERIC_VENDORS: [&str; 3] = ["chpbeta", "open letter", "various"];
const EXCLUDED_PRODUCT_TYPES: [&str; 6] = [
    "bundles",
    "gift card",
    "gift cards",
    "sideline",
    "merch",
    "merchandise",
];
const EXCLUDED_KEYWORDS: [&str; 5] = [
    "bundle",
    "subscriber",
    "subscription",
    "care package",
    "package",
];

impl ProviderAdapter for ShopifyAdapter {
    fn kind(&self) -> ApiKind {
        ApiKind::Shopify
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
        let paths = products_paths(api);

        let mut outcome = FetchOutcome::default();
        let mut records = Vec::new();

        for path in paths {
            let mut page = 1u32;
            loop {
                if page > runtime.max_pages {
                    return Err(AdapterError::Schema(
                        "shopify pagination exceeded the safety limit".into(),
                    ));
                }
                if page > 1 {
                    pace(manifest, runtime.pacer);
                }
                let url = endpoint_url(endpoint, &path, &format!("limit={PAGE_SIZE}&page={page}"))?;
                let (value, snapshot) = fetch_json(runtime.http, &manifest.provider, &url)?;
                outcome.snapshots.push(snapshot);

                let products = match value.get("products") {
                    Some(Value::Array(products)) => products.clone(),
                    Some(_) => {
                        return Err(AdapterError::Schema(
                            "shopify products field is not an array".into(),
                        ));
                    }
                    None => break,
                };
                if products.is_empty() {
                    break;
                }

                records.extend(products_to_records(manifest, endpoint, &products));

                if products.len() < PAGE_SIZE {
                    break;
                }
                page += 1;
            }
        }

        outcome.records = dedupe_records(records)
            .into_iter()
            .filter(|record| !record.contributors.is_empty())
            .collect();
        Ok(outcome)
    }
}

/// Convert one Shopify products array into normalized records.
///
/// Used by the Shopify adapter and by the Squarespace redirect fallback when a
/// "Squarespace" manifest actually fronts a Shopify store.
pub(crate) fn products_to_records(
    manifest: &ProviderManifest,
    endpoint: &str,
    products: &[Value],
) -> Vec<FetchedRecord> {
    let Some(api) = manifest.api.as_ref() else {
        return Vec::new();
    };
    let publisher = manifest.publisher_name().to_string();
    let allowed_vendors = api
        .allowed_vendors
        .iter()
        .map(|vendor| vendor.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let vendor_as_author = api.vendor_as_author.unwrap_or(true);
    let mut records = Vec::new();

    for product in products {
        let vendor = product
            .get("vendor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !allowed_vendors.is_empty() && !allowed_vendors.contains(&vendor.to_ascii_lowercase()) {
            continue;
        }
        if !is_book_product(product) {
            continue;
        }
        let variants = product
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if variants.is_empty() {
            let dummy = serde_json::json!({
                "id": product.get("id").cloned().unwrap_or(Value::Null),
                "sku": "",
                "title": ""
            });
            records.push(product_to_record(
                product,
                &dummy,
                manifest,
                endpoint,
                &publisher,
                vendor_as_author,
            ));
        } else {
            for variant in &variants {
                records.push(product_to_record(
                    product,
                    variant,
                    manifest,
                    endpoint,
                    &publisher,
                    vendor_as_author,
                ));
            }
        }
    }

    dedupe_records(records)
}

fn products_paths(api: &crate::manifest::ApiConfig) -> Vec<String> {
    if !api.collection_paths.is_empty() {
        let paths = api
            .collection_paths
            .iter()
            .filter_map(|path| {
                let trimmed = path.trim().trim_matches('/');
                (!trimmed.is_empty()).then(|| format!("/{trimmed}/products.json"))
            })
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            return paths;
        }
    }

    match api
        .collection_path
        .as_deref()
        .map(str::trim)
        .map(|path| path.trim_matches('/'))
    {
        Some(path) if !path.is_empty() => vec![format!("/{path}/products.json")],
        _ => vec!["/products.json".to_string()],
    }
}

fn product_to_record(
    product: &Value,
    variant: &Value,
    manifest: &ProviderManifest,
    endpoint: &str,
    publisher: &str,
    vendor_as_author: bool,
) -> super::FetchedRecord {
    let handle = product.get("handle").and_then(Value::as_str).unwrap_or("");
    let source_uri = format!("{endpoint}/products/{handle}");
    let product_id = product.get("id").map(value_to_string).unwrap_or_default();
    let variant_id = variant.get("id").map(value_to_string).unwrap_or_default();
    let sku = variant
        .get("sku")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let vendor = product
        .get("vendor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = product
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description = product
        .get("body_html")
        .and_then(Value::as_str)
        .and_then(text::strip_html);
    let tags = string_list(product.get("tags"));
    let isbn =
        valid_sku_isbn(&sku).or_else(|| description.as_deref().and_then(text::isbn13_from_text));
    let published_on = product
        .get("published_at")
        .and_then(Value::as_str)
        .and_then(|value| value.get(..10))
        .map(str::to_string);
    let cover_url = product
        .get("images")
        .and_then(Value::as_array)
        .and_then(|images| images.first())
        .and_then(|image| image.get("src"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let variant_title = variant.get("title").and_then(Value::as_str).unwrap_or("");
    let format =
        text::optional_format_from_text(variant_title).unwrap_or_else(|| "paperback".to_string());
    let contributors =
        contributors_from_product(product, description.as_deref(), publisher, vendor_as_author);

    RecordDraft {
        source_uri: source_uri.clone(),
        source_product_id: format!("{product_id}-{variant_id}"),
        source_sku: isbn.clone().unwrap_or_else(|| sku.clone()),
        publisher: publisher.to_string(),
        imprint: None,
        title,
        subtitle: None,
        subjects: tags.clone(),
        format: Some(format),
        published_on,
        isbn_13: isbn,
        page_count: None,
        contributors,
        cover_url,
        cover_attribution: Some(if vendor.is_empty() {
            "Cover via official source".to_string()
        } else {
            format!("Cover via {vendor} official source")
        }),
        description,
        no_cover_reason: None,
        raw: None,
    }
    .build(manifest)
}

fn valid_sku_isbn(sku: &str) -> Option<String> {
    if text::valid_isbn13(sku) {
        return Some(sku.to_string());
    }
    let compact = sku.replace('-', "");
    if text::valid_isbn13(&compact) {
        return Some(compact);
    }
    None
}

fn contributors_from_product(
    product: &Value,
    description: Option<&str>,
    publisher: &str,
    vendor_as_author: bool,
) -> Vec<Contributor> {
    let tags = string_list(product.get("tags"));
    let tagged = text::contributors_from_tags(&tags);
    if !tagged.is_empty() {
        return tagged;
    }

    let vendor = product
        .get("vendor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let generic = GENERIC_VENDORS
        .iter()
        .any(|generic| vendor.eq_ignore_ascii_case(generic));
    if vendor_as_author && !vendor.is_empty() && !vendor.eq_ignore_ascii_case(publisher) && !generic
    {
        return vec![Contributor {
            name: vendor,
            role: "author".to_string(),
        }];
    }

    description
        .map(text::contributors_from_text)
        .map(dedupe_contributors)
        .unwrap_or_default()
}

fn is_book_product(product: &Value) -> bool {
    let product_type = product
        .get("product_type")
        .or_else(|| product.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if EXCLUDED_PRODUCT_TYPES.contains(&product_type.as_str()) {
        return false;
    }

    let collections = string_list(product.get("collections"))
        .into_iter()
        .map(|collection| collection.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if !collections.is_empty() && !collections.iter().any(|collection| collection == "books") {
        return false;
    }

    let tags = string_list(product.get("tags"))
        .into_iter()
        .map(|tag| tag.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let haystack = format!(
        "{} {} {} {}",
        product.get("handle").and_then(Value::as_str).unwrap_or(""),
        product.get("title").and_then(Value::as_str).unwrap_or(""),
        product_type,
        tags.join(" ")
    )
    .to_ascii_lowercase();

    !EXCLUDED_KEYWORDS
        .iter()
        .any(|keyword| haystack.contains(keyword))
}
