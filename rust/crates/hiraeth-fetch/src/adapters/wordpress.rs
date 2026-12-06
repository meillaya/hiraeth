//! WordPress REST adapter (`/wp-json/wp/v2/<post_type>`).
//!
//! The manifest supplies the post type, taxonomy, imprint filters, and detail
//! path prefixes. When `api.fetch_detail_pages` is true, each allowed detail
//! page is fetched eagerly and its contributor, ISBN, date, format, and page
//! count metadata is merged into the post payload. Detail failures are
//! non-fatal, matching the sidecar.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use url::Url;

use crate::manifest::{ApiKind, ManifestExt, ProviderManifest};

use super::html::{self, DetailMetadata, HtmlDocument};
use super::{
    AdapterError, AdapterRuntime, FetchOutcome, ProviderAdapter, RecordDraft, bounded_map,
    endpoint_url, fetch_html, fetch_json, pace, string_list, text, value_to_string,
};

/// Stateless WordPress adapter.
#[derive(Debug, Clone, Copy, Default)]
pub struct WordPressAdapter;

/// Shared instance used by the adapter registry.
pub static ADAPTER: WordPressAdapter = WordPressAdapter;

const PAGE_SIZE: usize = 100;
const FORBIDDEN_DETAIL_SEGMENTS: [&str; 4] = ["/cart", "/account", "/checkout", "/my-account"];
const DEFAULT_DETAIL_PREFIXES: [&str; 1] = ["/book/"];

#[derive(Debug, Clone)]
struct ImprintTerm {
    slug: String,
    name: String,
}

#[derive(Debug, Clone)]
struct PostWork {
    post: Value,
    imprints: Vec<ImprintTerm>,
    source_uri: String,
    title: String,
    eligible_for_detail: bool,
}

impl ProviderAdapter for WordPressAdapter {
    fn kind(&self) -> ApiKind {
        ApiKind::Wordpress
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
        let post_type = api.post_type.as_deref().unwrap_or("posts").trim();
        if post_type.is_empty() || !is_simple_slug(post_type) {
            return Err(AdapterError::Manifest(
                "api.post_type must be a simple post-type slug".into(),
            ));
        }
        let taxonomy = api.taxonomy.as_deref().unwrap_or("").trim();
        if !taxonomy.is_empty() && !is_simple_slug(taxonomy) {
            return Err(AdapterError::Manifest(
                "api.taxonomy must be a simple taxonomy slug".into(),
            ));
        }
        let include = api
            .include_imprints
            .iter()
            .map(|slug| slug.to_ascii_lowercase())
            .collect::<BTreeSet<_>>();
        let exclude = api
            .exclude_imprints
            .iter()
            .map(|slug| slug.to_ascii_lowercase())
            .collect::<BTreeSet<_>>();
        let fetch_detail_pages = api.fetch_detail_pages == Some(true);
        let detail_prefixes = if api.detail_path_prefixes.is_empty() {
            DEFAULT_DETAIL_PREFIXES
                .iter()
                .map(|prefix| prefix.to_string())
                .collect::<Vec<_>>()
        } else {
            api.detail_path_prefixes.clone()
        };
        let publisher = manifest.publisher_name().to_string();

        let mut outcome = FetchOutcome::default();
        let mut records = Vec::new();
        let mut taxonomy_terms = BTreeMap::new();

        if !taxonomy.is_empty() {
            let url = endpoint_url(
                endpoint,
                &format!("/wp-json/wp/v2/{taxonomy}"),
                "per_page=100",
            )?;
            let (value, snapshot) = fetch_json(runtime.http, &manifest.provider, &url)?;
            outcome.snapshots.push(snapshot);
            taxonomy_terms = parse_terms(value);
        }

        let mut works = Vec::new();
        let mut page = 1u32;
        loop {
            if page > runtime.max_pages {
                return Err(AdapterError::Schema(
                    "wordpress pagination exceeded the safety limit".into(),
                ));
            }
            if page > 1 {
                pace(manifest, runtime.pacer);
            }
            let url = endpoint_url(
                endpoint,
                &format!("/wp-json/wp/v2/{post_type}"),
                &format!("per_page={PAGE_SIZE}&page={page}&_embed=1"),
            )?;
            let (value, snapshot) = fetch_json(runtime.http, &manifest.provider, &url)?;
            outcome.snapshots.push(snapshot);

            let posts = match value {
                Value::Array(posts) => posts,
                _ => {
                    return Err(AdapterError::Schema(
                        "wordpress route answered with a non-array body (likely a challenge page)"
                            .into(),
                    ));
                }
            };
            if posts.is_empty() {
                break;
            }

            for post in &posts {
                let imprints = if taxonomy.is_empty() {
                    Vec::new()
                } else {
                    post_imprints(post, taxonomy, &taxonomy_terms)
                };
                let slugs = imprints
                    .iter()
                    .map(|term| term.slug.to_ascii_lowercase())
                    .collect::<BTreeSet<_>>();
                if !exclude.is_empty() && slugs.intersection(&exclude).next().is_some() {
                    continue;
                }
                if !include.is_empty() && slugs.intersection(&include).next().is_none() {
                    continue;
                }

                let post_id = post.get("id").map(value_to_string).unwrap_or_default();
                let source_uri =
                    safe_source_uri(post, manifest, endpoint, &detail_prefixes, &post_id);
                let title = post_title(post);
                let eligible_for_detail = fetch_detail_pages
                    && is_allowed_detail_url(&source_uri, manifest, &detail_prefixes);
                works.push(PostWork {
                    post: post.clone(),
                    imprints,
                    source_uri,
                    title,
                    eligible_for_detail,
                });
            }

            if posts.len() < PAGE_SIZE {
                break;
            }
            page += 1;
        }

        let eligible_total = works.iter().filter(|work| work.eligible_for_detail).count();
        let enrich_indices = works
            .iter()
            .enumerate()
            .filter(|(_, work)| work.eligible_for_detail)
            .map(|(index, _)| index)
            .take(runtime.detail_limit)
            .collect::<Vec<_>>();
        let mut details: Vec<Option<DetailMetadata>> = (0..works.len()).map(|_| None).collect();
        if !enrich_indices.is_empty() {
            let jobs = enrich_indices
                .iter()
                .map(|index| (*index, &works[*index]))
                .collect::<Vec<_>>();
            let concurrency = manifest.max_concurrency().clamp(1, 8) as usize;
            let enriched = bounded_map(&jobs, concurrency, |(index, work)| {
                pace(manifest, runtime.pacer);
                match fetch_html(runtime.http, &manifest.provider, &work.source_uri) {
                    Ok((html_body, snapshot)) => (
                        *index,
                        Some(html::parse_detail_metadata(&html_body, Some(&work.title))),
                        Some(snapshot),
                    ),
                    Err(_) => (*index, None, None),
                }
            });
            for (index, detail, snapshot) in enriched {
                if let Some(snapshot) = snapshot {
                    outcome.snapshots.push(snapshot);
                }
                details[index] = detail;
            }
        }
        outcome.pending_details = eligible_total.saturating_sub(enrich_indices.len());

        for (work, detail) in works.iter().zip(details.iter()) {
            records.push(post_to_record(
                &work.post,
                manifest,
                endpoint,
                &publisher,
                &detail_prefixes,
                &work.imprints,
                detail.as_ref(),
            ));
        }
        outcome.records = records;
        Ok(outcome)
    }
}

fn is_simple_slug(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

fn parse_terms(value: Value) -> BTreeMap<u64, ImprintTerm> {
    let mut terms = BTreeMap::new();
    let Value::Array(items) = value else {
        return terms;
    };
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let slug = item
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !slug.is_empty() && !name.is_empty() {
            terms.insert(id, ImprintTerm { slug, name });
        }
    }
    terms
}

fn post_imprints(
    post: &Value,
    taxonomy: &str,
    terms: &BTreeMap<u64, ImprintTerm>,
) -> Vec<ImprintTerm> {
    post.get(taxonomy)
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_u64)
                .filter_map(|id| terms.get(&id).cloned())
                .collect()
        })
        .unwrap_or_default()
}

fn post_title(post: &Value) -> String {
    post.get("title")
        .and_then(|title| title.get("rendered"))
        .and_then(Value::as_str)
        .and_then(text::strip_html)
        .unwrap_or_default()
}

fn post_to_record(
    post: &Value,
    manifest: &ProviderManifest,
    endpoint: &str,
    publisher: &str,
    detail_prefixes: &[String],
    imprints: &[ImprintTerm],
    detail: Option<&DetailMetadata>,
) -> super::FetchedRecord {
    let post_id = post.get("id").map(value_to_string).unwrap_or_default();
    let source_uri = safe_source_uri(post, manifest, endpoint, detail_prefixes, &post_id);
    let title = post_title(post);
    let excerpt = post
        .get("excerpt")
        .and_then(|excerpt| excerpt.get("rendered"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let content = post
        .get("content")
        .and_then(|content| content.get("rendered"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let description = description_from_content(excerpt)
        .or_else(|| description_from_content(content))
        .or_else(|| text::strip_html(content));
    let isbn = detail
        .and_then(|detail| detail.isbn_13.clone())
        .or_else(|| isbn_from_meta(post.get("meta")))
        .or_else(|| text::isbn13_from_text(&format!("{excerpt} {content}")));
    let published_on = detail
        .and_then(|detail| detail.published_on.clone())
        .or_else(|| {
            post.get("date")
                .and_then(Value::as_str)
                .and_then(|date| date.get(..10))
                .map(str::to_string)
        });
    let tag_labels = tag_names(post);
    let format = detail
        .and_then(|detail| detail.format.clone())
        .or_else(|| {
            tag_labels
                .iter()
                .find_map(|tag| text::optional_format_from_text(tag))
        })
        .unwrap_or_else(|| "paperback".to_string());
    let cover_url = cover_url(post, endpoint);
    let subjects = if imprints.is_empty() {
        tag_labels
    } else {
        imprints.iter().map(|term| term.name.clone()).collect()
    };
    let imprint = imprints.first().map(|term| term.name.clone());
    let contributors = detail
        .map(|detail| detail.contributors.clone())
        .unwrap_or_default();
    let page_count = detail.and_then(|detail| detail.page_count);

    RecordDraft {
        source_uri: source_uri.clone(),
        source_product_id: post_id,
        source_sku: isbn.clone().unwrap_or_default(),
        publisher: publisher.to_string(),
        imprint,
        title,
        subtitle: None,
        subjects,
        format: Some(format),
        published_on,
        isbn_13: isbn,
        page_count,
        contributors,
        cover_url: cover_url.clone(),
        cover_attribution: None,
        description,
        no_cover_reason: if cover_url.is_empty() {
            Some("not present in source record".to_string())
        } else {
            None
        },
        raw: None,
    }
    .build(manifest)
}

fn safe_source_uri(
    post: &Value,
    manifest: &ProviderManifest,
    endpoint: &str,
    detail_prefixes: &[String],
    post_id: &str,
) -> String {
    let link = post.get("link").and_then(Value::as_str).unwrap_or("");
    if is_allowed_detail_url(link, manifest, detail_prefixes) {
        link.to_string()
    } else {
        format!("{endpoint}/?p={post_id}")
    }
}

fn is_allowed_detail_url(
    raw: &str,
    manifest: &ProviderManifest,
    detail_prefixes: &[String],
) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if !manifest
        .allowed_source_hosts()
        .iter()
        .any(|allowed| allowed == host)
    {
        return false;
    }
    let path = url.path();
    if FORBIDDEN_DETAIL_SEGMENTS
        .iter()
        .any(|segment| path.starts_with(segment))
    {
        return false;
    }
    detail_prefixes
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn description_from_content(raw_html: &str) -> Option<String> {
    if raw_html.trim().is_empty() {
        return None;
    }
    let document = HtmlDocument::parse(raw_html);
    let mut paragraphs = Vec::new();
    for paragraph in document.select("p") {
        let value = paragraph.text();
        if value.is_empty() {
            continue;
        }
        if value.starts_with('"') || value.starts_with('“') || value.starts_with('‘') {
            break;
        }
        paragraphs.push(value);
    }
    if paragraphs.is_empty() {
        text::strip_html(raw_html)
    } else {
        Some(paragraphs.join(" "))
    }
}

fn isbn_from_meta(meta: Option<&Value>) -> Option<String> {
    match meta {
        Some(Value::Object(map)) => map.iter().find_map(|(key, value)| {
            key.to_ascii_lowercase()
                .contains("isbn")
                .then(|| value.as_str())
                .flatten()
                .and_then(text::isbn13_from_text)
        }),
        Some(Value::Array(items)) => items.iter().find_map(|item| {
            let key = item
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if !key.contains("isbn") {
                return None;
            }
            item.get("value")
                .and_then(Value::as_str)
                .and_then(text::isbn13_from_text)
        }),
        _ => None,
    }
}

fn tag_names(post: &Value) -> Vec<String> {
    if let Some(terms) = post
        .get("_embedded")
        .and_then(|embedded| embedded.get("wp:term"))
        .and_then(Value::as_array)
    {
        let names = terms
            .iter()
            .filter_map(Value::as_array)
            .flatten()
            .filter(|term| {
                term.get("taxonomy")
                    .and_then(Value::as_str)
                    .is_some_and(|taxonomy| taxonomy == "post_tag")
            })
            .filter_map(|term| term.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .collect::<Vec<_>>();
        if !names.is_empty() {
            return names;
        }
    }
    string_list(post.get("tags"))
}

fn cover_url(post: &Value, endpoint: &str) -> String {
    let media = post
        .get("_embedded")
        .and_then(|embedded| embedded.get("wp:featuredmedia"))
        .and_then(Value::as_array)
        .and_then(|media| media.first());

    if let Some(media) = media {
        let mut best: Option<(u64, String)> = None;
        if let Some(sizes) = media
            .get("media_details")
            .and_then(|details| details.get("sizes"))
            .and_then(Value::as_object)
        {
            for size in sizes.values() {
                let source_url = size.get("source_url").and_then(Value::as_str).unwrap_or("");
                if !source_url.starts_with("https://") {
                    continue;
                }
                let width = size.get("width").and_then(Value::as_u64).unwrap_or(0);
                let height = size.get("height").and_then(Value::as_u64).unwrap_or(0);
                let pixels = width.saturating_mul(height);
                if best.as_ref().is_none_or(|(current, _)| pixels > *current) {
                    best = Some((pixels, source_url.to_string()));
                }
            }
        }
        if let Some((_, url)) = best {
            return url;
        }
        if let Some(source_url) = media.get("source_url").and_then(Value::as_str)
            && source_url.starts_with("https://")
        {
            return source_url.to_string();
        }
    }

    let featured_media = post
        .get("featured_media")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if featured_media == 0 {
        String::new()
    } else {
        format!("{endpoint}/wp-json/wp/v2/media/{featured_media}")
    }
}
