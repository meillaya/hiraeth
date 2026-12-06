//! Astra House imprint spider compatibility shim.
//!
//! The checked-in manifest declares the imprint start URL but no selectors, so
//! this module ports the publisher-specific rules from the Python spider:
//! product-link allowlisting, sibling-format de-duplication, detail metadata,
//! selected-format handling, and Penguin Random House cover URLs.

use std::collections::BTreeSet;
use std::time::Duration;

use url::Url;

use crate::adapters::html::HtmlDocument;
use crate::adapters::{
    AdapterRuntime, Contributor, FetchOutcome, RawSnapshot, RecordDraft, pace, sha256_hex, text,
};
use crate::manifest::{ManifestExt, ProviderManifest};
use crate::obscura::ObscuraClient;
use crate::policy::UrlPolicy;
use crate::scrape::ScrapeError;

const MAX_DETAIL_PAGES: usize = 250;
const FORBIDDEN_HANDLES: [&str; 3] = ["account", "cart", "checkout"];

/// One format option on a product page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatOption {
    pub source_uri: String,
    pub format: String,
}

/// Parsed Astra product detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstraDetail {
    pub title: String,
    pub author: Option<String>,
    pub isbn_13: Option<String>,
    pub published_on: Option<String>,
    pub cover_url: Option<String>,
    pub description: Option<String>,
    pub formats: Vec<FormatOption>,
    pub current_format: String,
}

impl AstraDetail {
    /// Convert to the generic `/detail` payload shape.
    pub fn to_detail_record(&self, source_uri: &str) -> crate::adapters::html::DetailRecord {
        crate::adapters::html::DetailRecord {
            vendor: "astra_house_official_store".to_string(),
            source_uri: source_uri.to_string(),
            title: Some(self.title.clone()),
            contributors: self
                .author
                .clone()
                .map(|name| {
                    vec![Contributor {
                        name,
                        role: "author".to_string(),
                    }]
                })
                .unwrap_or_default(),
            isbn_13: self.isbn_13.clone(),
            published_on: self.published_on.clone(),
            format: Some(self.current_format.clone()),
            page_count: None,
            cover_url: self.cover_url.clone(),
            description: self.description.clone(),
        }
    }
}

/// Scrape the Astra House imprint listing and its product pages.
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
    let policy = UrlPolicy::from_allowed_hosts(&manifest.allowed_source_hosts());
    let max_bytes = manifest.effective_max_bytes();
    let mut outcome = FetchOutcome::default();

    let listing = obscura.fetch_html(&policy, start_url, timeout, max_bytes)?;
    outcome
        .snapshots
        .push(snapshot(&manifest.provider, start_url, &listing));
    let product_urls = parse_product_urls(&listing, start_url, manifest);

    let mut seen = BTreeSet::new();
    for product_url in product_urls {
        if seen.contains(&product_url) {
            continue;
        }
        if outcome.records.len() >= MAX_DETAIL_PAGES {
            break;
        }
        pace(manifest, runtime.pacer);
        let html = obscura.fetch_html(&policy, &product_url, timeout, max_bytes)?;
        outcome
            .snapshots
            .push(snapshot(&manifest.provider, &product_url, &html));
        let detail = parse_detail(&html, &product_url, manifest);
        for format in &detail.formats {
            seen.insert(format.source_uri.clone());
        }
        seen.insert(product_url.clone());
        outcome
            .records
            .push(detail_to_record(manifest, &product_url, &detail));
    }

    Ok(outcome)
}

/// Parse product links from an imprint listing.
pub fn parse_product_urls(html: &str, base_url: &str, manifest: &ProviderManifest) -> Vec<String> {
    let document = HtmlDocument::parse(html);
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let allowed_hosts = manifest.allowed_source_hosts();
    let mut urls = Vec::new();
    let mut seen = BTreeSet::new();

    document.root.walk(&mut |element| {
        for attribute in ["href", "data-permalink"] {
            let Some(raw) = element.attr(attribute) else {
                continue;
            };
            let Ok(url) = base.join(raw) else {
                continue;
            };
            if !allowed_product_url(&url, &allowed_hosts) {
                continue;
            }
            let text = url.to_string();
            if seen.insert(text.clone()) {
                urls.push(text);
            }
        }
    });

    urls
}

fn allowed_product_url(url: &Url, allowed_hosts: &[String]) -> bool {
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
    if !allowed_hosts.iter().any(|allowed| allowed == host) {
        return false;
    }
    let segments = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if segments.len() != 2 || segments[0] != "product" {
        return false;
    }
    let handle = segments[1];
    !handle.is_empty()
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !FORBIDDEN_HANDLES.contains(&handle)
}

/// Parse one Astra product page.
pub fn parse_detail(html: &str, source_uri: &str, manifest: &ProviderManifest) -> AstraDetail {
    let document = HtmlDocument::parse(html);
    let body_text = document.text();
    let title = document
        .select_value("h1.product_title::text")
        .or_else(|| document.select_value("h2 a::text"))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| title_from_url(source_uri));
    let author = author(&document);
    let isbn_13 = text::isbn13_from_text(&body_text);
    let published_on = publication_date(&body_text);
    let cover_url = cover_url(&document, html, isbn_13.as_deref());
    let description = description(&document);
    let (formats, current_format) = formats(&document, source_uri, &manifest.source_hosts);

    AstraDetail {
        title,
        author,
        isbn_13,
        published_on,
        cover_url,
        description,
        formats,
        current_format,
    }
}

fn detail_to_record(
    manifest: &ProviderManifest,
    source_uri: &str,
    detail: &AstraDetail,
) -> crate::adapters::FetchedRecord {
    let isbn = detail.isbn_13.clone();
    let contributors = detail
        .author
        .clone()
        .map(|name| {
            vec![Contributor {
                name,
                role: "author".to_string(),
            }]
        })
        .unwrap_or_default();
    let publisher = manifest.publisher_name().to_string();
    let handle = Url::parse(source_uri)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.rfind(|s| !s.is_empty()).map(str::to_string))
        })
        .unwrap_or_default();

    RecordDraft {
        source_uri: source_uri.to_string(),
        source_product_id: isbn.clone().unwrap_or(handle),
        source_sku: isbn.clone().unwrap_or_default(),
        publisher: publisher.clone(),
        imprint: Some(publisher),
        title: detail.title.clone(),
        subtitle: None,
        subjects: Vec::new(),
        format: Some(detail.current_format.clone()),
        published_on: detail.published_on.clone(),
        isbn_13: isbn,
        page_count: None,
        contributors,
        cover_url: detail.cover_url.clone().unwrap_or_default(),
        cover_attribution: Some("Cover via Astra House official source".to_string()),
        description: detail.description.clone(),
        no_cover_reason: if detail.cover_url.is_none() {
            Some("source_page_missing_cover".to_string())
        } else {
            None
        },
        raw: None,
    }
    .build(manifest)
}

fn title_from_url(source_uri: &str) -> String {
    let slug = Url::parse(source_uri)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.rfind(|s| !s.is_empty()).map(str::to_string))
        })
        .unwrap_or_default();
    let slug = strip_trailing_isbn(&slug);
    slug.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut characters = part.chars();
            characters
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + characters.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn author(document: &HtmlDocument) -> Option<String> {
    let mut found = None;
    document.root.walk(&mut |element| {
        if found.is_some() {
            return;
        }
        let value = element.text();
        if let Some(name) = value.strip_prefix("Author:") {
            let name = clean_name(name);
            if !name.is_empty() {
                found = Some(name);
            }
        }
    });
    if found.is_some() {
        return found;
    }
    document
        .select_value(".author::text")
        .or_else(|| document.select_value("p.author::text"))
        .map(|value| clean_name(value.strip_prefix("by ").unwrap_or(&value)))
        .filter(|name| !name.is_empty())
}

fn clean_name(raw: &str) -> String {
    text::collapse_whitespace(raw)
        .trim_matches(|character: char| matches!(character, ',' | ';' | '.' | '-' | ':'))
        .to_string()
}

fn publication_date(body_text: &str) -> Option<String> {
    if let Some(index) = body_text.find("Publication Date:") {
        let tail = &body_text[index + "Publication Date:".len()..];
        if let Some(date) = text::date_from_text(tail.get(..40).unwrap_or(tail)) {
            return Some(date);
        }
    }
    if let Some(index) = body_text.find("Published:") {
        let tail = &body_text[index + "Published:".len()..];
        let token = tail.split_whitespace().next().unwrap_or("");
        if let Some(date) = parse_slash_date(token) {
            return Some(date);
        }
    }
    None
}

fn parse_slash_date(value: &str) -> Option<String> {
    let trimmed =
        value.trim_matches(|character: char| !character.is_ascii_digit() && character != '/');
    let parts = trimmed.split('/').collect::<Vec<_>>();
    if parts.len() != 3 {
        return None;
    }
    let month = parts[0].parse::<u32>().ok()?;
    let day = parts[1].parse::<u32>().ok()?;
    let year = parts[2].parse::<u32>().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(1900..=3000).contains(&year) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn description(document: &HtmlDocument) -> Option<String> {
    let mut paragraphs = document
        .select(".book-about-body p")
        .into_iter()
        .map(|paragraph| paragraph.text())
        .filter(|paragraph| !paragraph.is_empty())
        .collect::<Vec<_>>();
    if paragraphs.is_empty()
        && let Some(value) = document.select_value(".description::text")
        && !value.is_empty()
    {
        paragraphs.push(value);
    }
    (!paragraphs.is_empty()).then(|| paragraphs.join(" "))
}

fn cover_url(document: &HtmlDocument, raw_html: &str, isbn: Option<&str>) -> Option<String> {
    let mut candidate = None;
    document.root.walk(&mut |element| {
        if candidate.is_some() {
            return;
        }
        if element.tag == "img" {
            let raw = element
                .attr("data-src")
                .or_else(|| element.attr("src"))
                .unwrap_or("");
            if raw.contains("images.penguinrandomhouse.com") {
                candidate = Some(normalize_cover(raw));
            }
        }
        if element.tag == "meta"
            && element
                .attr("property")
                .or_else(|| element.attr("name"))
                .is_some_and(|key| key == "og:image" || key == "twitter:image")
        {
            let raw = element.attr("content").unwrap_or("");
            if raw.contains("images.penguinrandomhouse.com") {
                candidate = Some(normalize_cover(raw));
            }
        }
    });

    if candidate.is_none() {
        candidate = cover_from_jsonld(raw_html);
    }
    candidate.map(|cover| match isbn {
        Some(isbn) if cover.starts_with("https://images.penguinrandomhouse.com/") => {
            replace_trailing_isbn(&cover, isbn)
        }
        _ => cover,
    })
}

fn cover_from_jsonld(raw_html: &str) -> Option<String> {
    let index = raw_html.find("images.penguinrandomhouse.com")?;
    let start = raw_html[..index].rfind("http").unwrap_or(index);
    let end = raw_html[index..]
        .find(['"', '\'', '<'])
        .map(|offset| index + offset)
        .unwrap_or(raw_html.len());
    let raw = raw_html[start..end]
        .trim()
        .trim_end_matches('\\')
        .replace("\\/", "/")
        .replace("http://", "https://");
    raw.starts_with("https://").then_some(raw)
}

fn normalize_cover(raw: &str) -> String {
    raw.trim()
        .replace("\\/", "/")
        .replace("http://", "https://")
}

fn strip_trailing_isbn(value: &str) -> String {
    let bytes = value.as_bytes();
    if value.len() < 13 {
        return value.to_string();
    }
    let start = value.len() - 13;
    let suffix = &bytes[start..];
    let prefix_ok = value[..start].ends_with('-');
    if prefix_ok
        && (suffix.starts_with(b"978") || suffix.starts_with(b"979"))
        && suffix.iter().all(u8::is_ascii_digit)
    {
        value[..start - 1].to_string()
    } else {
        value.to_string()
    }
}

fn replace_trailing_isbn(cover: &str, isbn: &str) -> String {
    let Some(start) = cover.len().checked_sub(13) else {
        return cover.to_string();
    };
    let suffix = &cover[start..];
    if (suffix.starts_with("978") || suffix.starts_with("979"))
        && suffix.chars().all(|character| character.is_ascii_digit())
    {
        format!("{}{isbn}", &cover[..start])
    } else {
        cover.to_string()
    }
}

fn formats(
    document: &HtmlDocument,
    source_uri: &str,
    allowed_hosts: &[String],
) -> (Vec<FormatOption>, String) {
    let options = document.select("option");
    let mut formats = Vec::new();
    let mut selected_format = None;
    for option in &options {
        let label = option.text();
        let format = format_from_label(&label);
        if option.attr("selected").is_some() {
            selected_format = Some(format.clone());
        }
        let Some(raw_url) = option.attr("data-url") else {
            continue;
        };
        let Ok(url) = Url::parse(source_uri).and_then(|base| base.join(raw_url)) else {
            continue;
        };
        if allowed_product_url(&url, allowed_hosts) {
            formats.push(FormatOption {
                source_uri: url.to_string(),
                format,
            });
        }
    }
    if formats.is_empty() {
        formats.push(FormatOption {
            source_uri: source_uri.to_string(),
            format: "paperback".to_string(),
        });
    }
    let current = selected_format.unwrap_or_else(|| "paperback".to_string());
    (formats, current)
}

fn format_from_label(label: &str) -> String {
    let lowered = label.to_ascii_lowercase();
    if lowered.contains("ebook") || lowered.contains("e-book") || lowered.contains("digital") {
        "ebook".to_string()
    } else if lowered.contains("hardcover") || lowered.contains("hardback") {
        "hardcover".to_string()
    } else {
        "paperback".to_string()
    }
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
