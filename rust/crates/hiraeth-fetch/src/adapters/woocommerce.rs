//! WooCommerce Store API adapter (`/wp-json/wc/store/products`).
//!
//! Provider settings come from the manifest endpoint; item filtering and
//! contributor inference are payload-driven, not provider-slug-driven.

use serde_json::Value;

use crate::manifest::{ApiKind, ManifestExt, ProviderManifest};

use super::{
    AdapterError, AdapterRuntime, Contributor, FetchOutcome, ProviderAdapter, RecordDraft,
    dedupe_contributors, endpoint_url, fetch_json, pace, string_list, text,
};

/// Stateless WooCommerce adapter.
#[derive(Debug, Clone, Copy, Default)]
pub struct WooCommerceAdapter;

/// Shared instance used by the adapter registry.
pub static ADAPTER: WooCommerceAdapter = WooCommerceAdapter;

const PAGE_SIZE: usize = 100;
const EXCLUDED_KEYWORDS: [&str; 4] = ["membership", "subscription", "bundle", "gift card"];
const GENRE_OR_REGION_TAGS: [&str; 20] = [
    "africa",
    "argentina",
    "belgium",
    "croatia",
    "digital",
    "ebook",
    "e-book",
    "european union prize for literature",
    "fiction",
    "france",
    "hardcover",
    "iraq",
    "montenegro",
    "nonfiction",
    "paperback",
    "poetry",
    "trade",
    "translation",
    "women",
    "world literature",
];

impl ProviderAdapter for WooCommerceAdapter {
    fn kind(&self) -> ApiKind {
        ApiKind::Woocommerce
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
        let mut records = Vec::new();
        let mut page = 1u32;

        loop {
            if page > runtime.max_pages {
                return Err(AdapterError::Schema(
                    "woocommerce pagination exceeded the safety limit".into(),
                ));
            }
            if page > 1 {
                pace(manifest, runtime.pacer);
            }
            let url = endpoint_url(
                endpoint,
                "/wp-json/wc/store/products",
                &format!("per_page={PAGE_SIZE}&page={page}"),
            )?;
            let (value, snapshot) = fetch_json(runtime.http, &manifest.provider, &url)?;
            outcome.snapshots.push(snapshot);

            let products = match value {
                Value::Array(products) => products,
                _ => {
                    return Err(AdapterError::Schema(
                        "woocommerce response is not a JSON array".into(),
                    ));
                }
            };
            if products.is_empty() {
                break;
            }

            for product in &products {
                if is_book_product(product) {
                    records.push(product_to_record(product, manifest, endpoint, &publisher));
                }
            }
            if products.len() < PAGE_SIZE {
                break;
            }
            page += 1;
        }

        outcome.records = records;
        Ok(outcome)
    }
}

fn product_to_record(
    product: &Value,
    manifest: &ProviderManifest,
    endpoint: &str,
    publisher: &str,
) -> super::FetchedRecord {
    let permalink = product
        .get("permalink")
        .and_then(Value::as_str)
        .unwrap_or("");
    let product_id = product
        .get("id")
        .map(super::value_to_string)
        .unwrap_or_default();
    let source_uri = if is_allowed_https(permalink, manifest) {
        permalink.to_string()
    } else {
        format!("{endpoint}/product/{product_id}")
    };
    let sku = product
        .get("sku")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tags = string_list(product.get("tags"));
    let isbn = text::valid_isbn13(&sku)
        .then(|| sku.clone())
        .or_else(|| tags.iter().find_map(|tag| text::isbn13_from_text(tag)));
    let source_sku = isbn.clone().unwrap_or_else(|| sku.clone());
    let title = product
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let published_on = published_on(product);
    let cover_url = product
        .get("images")
        .and_then(Value::as_array)
        .and_then(|images| images.first())
        .and_then(|image| image.get("src"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description = product
        .get("short_description")
        .and_then(Value::as_str)
        .and_then(text::strip_html)
        .or_else(|| {
            product
                .get("description")
                .and_then(Value::as_str)
                .and_then(text::strip_html)
        });
    let full_description = product
        .get("description")
        .and_then(Value::as_str)
        .and_then(text::strip_html);
    let contributor_text = format!(
        "{} {}",
        description.as_deref().unwrap_or(""),
        full_description.as_deref().unwrap_or("")
    );
    let format = format_from_product(product);
    let contributors = contributors_from_tags(&tags, &contributor_text);
    let vendor = product
        .get("vendor")
        .and_then(Value::as_str)
        .or_else(|| product.get("store").and_then(Value::as_str))
        .unwrap_or("");
    let publisher = if publisher.trim().is_empty() {
        if vendor.is_empty() {
            manifest.provider.as_str()
        } else {
            vendor
        }
    } else {
        publisher
    };

    let mut draft = RecordDraft {
        source_uri: source_uri.clone(),
        source_product_id: if source_sku.is_empty() {
            product_id
        } else {
            format!("{product_id}-{source_sku}")
        },
        source_sku,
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
        cover_attribution: None,
        description,
        no_cover_reason: None,
        raw: None,
    };

    if draft.subjects.is_empty() {
        draft.subjects = tags;
    }
    draft.build(manifest)
}

fn is_allowed_https(raw: &str, manifest: &ProviderManifest) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            manifest
                .allowed_source_hosts()
                .iter()
                .any(|allowed| allowed == host)
        })
}

fn published_on(product: &Value) -> Option<String> {
    if let Some(metadata) = product.get("meta_data").and_then(Value::as_array) {
        for item in metadata {
            let key = item
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "publication_date" | "published_on" | "pub_date"
            ) && let Some(value) = item.get("value").and_then(Value::as_str)
            {
                return text::date_from_text(value).or_else(|| {
                    value
                        .get(..10)
                        .filter(|date| date.len() == 10)
                        .map(str::to_string)
                });
            }
        }
    }
    product
        .get("date_created")
        .and_then(Value::as_str)
        .and_then(|value| value.get(..10))
        .map(str::to_string)
}

fn format_from_product(product: &Value) -> String {
    let mut labels = string_list(product.get("categories"));
    labels.extend(string_list(product.get("tags")));
    for label in labels {
        if let Some(format) = text::optional_format_from_text(&label) {
            return format;
        }
    }
    "paperback".to_string()
}

fn contributors_from_tags(tags: &[String], description: &str) -> Vec<Contributor> {
    let mut contributors = Vec::new();
    for tag in tags {
        let name = text::collapse_whitespace(tag);
        if !is_person_tag(&name) {
            continue;
        }
        let role = if mentions_translation_by(description, &name) {
            "translator"
        } else {
            "author"
        };
        contributors.push(Contributor {
            name,
            role: role.to_string(),
        });
    }
    if !contributors.is_empty() {
        return dedupe_contributors(contributors);
    }

    let lowered = description.to_ascii_lowercase();
    if let Some(index) = lowered.find("'s ") {
        let prefix = &description[..index];
        let name = prefix
            .split_whitespace()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" ");
        let name = text::collapse_whitespace(&name);
        if !name.is_empty() {
            return vec![Contributor {
                name,
                role: "author".to_string(),
            }];
        }
    }

    Vec::new()
}

fn is_person_tag(name: &str) -> bool {
    if name.is_empty() || text::isbn13_from_text(name).is_some() {
        return false;
    }
    let lowered = name.to_ascii_lowercase();
    if GENRE_OR_REGION_TAGS.contains(&lowered.as_str()) || lowered.contains(" prize ") {
        return false;
    }
    let words = name.split_whitespace().count();
    (2..=4).contains(&words)
}

fn mentions_translation_by(description: &str, name: &str) -> bool {
    let lowered = description.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    lowered
        .split('.')
        .any(|sentence| sentence.contains("translated") && sentence.contains(&name))
}

fn is_book_product(product: &Value) -> bool {
    let title = product
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let permalink = product
        .get("permalink")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let haystack = format!("{title} {permalink}");
    !EXCLUDED_KEYWORDS
        .iter()
        .any(|keyword| haystack.contains(keyword))
}
