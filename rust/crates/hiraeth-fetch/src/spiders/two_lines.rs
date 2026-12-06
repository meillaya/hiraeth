//! Two Lines Press detail-page parser compatibility shim.
//!
//! Ports the sidecar's bounded detail extraction for the one WooCommerce
//! provider whose detail page carries translator/page metadata that the Store
//! API omits. Used only by `/detail`; the WooCommerce listing adapter remains
//! manifest-driven.

use crate::adapters::html::{DetailRecord, HtmlDocument};
use crate::adapters::{Contributor, text};

/// Parse one Two Lines product detail page.
pub fn parse_detail(html: &str, source_uri: &str) -> DetailRecord {
    let document = HtmlDocument::parse(html);
    let body_text = document.text();
    let title = document
        .select_value(".product_title::text")
        .or_else(|| document.select_value("h1::text"));
    let contributors = contributors(&document, &body_text);
    let cover_url = document
        .select_first("img.wp-post-image")
        .and_then(|image| {
            image
                .attr("data-src")
                .or_else(|| image.attr("src"))
                .map(str::to_string)
        })
        .filter(|url| url.starts_with("https://"));
    let description = document
        .select_value(".woocommerce-product-details__short-description::text")
        .or_else(|| document.select_value(".block--core-paragraph::text"));
    let format = text::optional_format_from_text(&body_text);

    DetailRecord {
        vendor: "two_lines_press_official_store".to_string(),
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

fn contributors(document: &HtmlDocument, body_text: &str) -> Vec<Contributor> {
    let mut contributors = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for block in document.select("div.text-lg") {
        let value = block.text();
        let lowered = value.to_ascii_lowercase();
        let (role, rest) = if let Some(rest) = lowered
            .starts_with("translated by")
            .then(|| value["translated by".len()..].trim().to_string())
        {
            ("translator", rest)
        } else if let Some(rest) = lowered
            .starts_with("introduced by")
            .then(|| value["introduced by".len()..].trim().to_string())
        {
            ("editor", rest)
        } else if let Some(rest) = lowered
            .starts_with("by")
            .then(|| value["by".len()..].trim().to_string())
        {
            ("author", rest)
        } else {
            continue;
        };
        let name = clean_name(&rest);
        if !name.is_empty() && seen.insert((name.clone(), role.to_string())) {
            contributors.push(Contributor {
                name,
                role: role.to_string(),
            });
        }
    }

    if let Some(name) = name_after(
        body_text,
        "By ",
        &[" Translated by", " ISBN", " Publication Date"],
    ) {
        let name = clean_name(&name);
        if !name.is_empty() && seen.insert((name.clone(), "author".to_string())) {
            contributors.push(Contributor {
                name,
                role: "author".to_string(),
            });
        }
    }

    if let Some(name) = translator_after(body_text) {
        let name = clean_name(&name);
        if !name.is_empty() && seen.insert((name.clone(), "translator".to_string())) {
            contributors.push(Contributor {
                name,
                role: "translator".to_string(),
            });
        }
    }

    contributors
}

fn name_after(text_value: &str, marker: &str, terminators: &[&str]) -> Option<String> {
    let index = text_value.find(marker)?;
    let tail = &text_value[index + marker.len()..];
    let end = terminators
        .iter()
        .filter_map(|terminator| tail.find(terminator))
        .min()
        .unwrap_or(tail.len());
    (!tail[..end].trim().is_empty()).then(|| tail[..end].trim().to_string())
}

fn clean_name(raw: &str) -> String {
    raw.split([',', '.'])
        .next()
        .unwrap_or(raw)
        .replace("Additional Info", "")
        .trim_matches(|character: char| matches!(character, ' ' | '.' | ';' | ',' | '-'))
        .to_string()
}

fn translator_after(body_text: &str) -> Option<String> {
    let lowered = body_text.to_ascii_lowercase();
    let translated = lowered.find("translated")?;
    let after_translated = &lowered[translated..];
    let by_index = after_translated.find(" by ")?;
    let tail_start = translated + by_index + " by ".len();
    let tail_lower = &lowered[tail_start..];
    let end = [" isbn", " publication date", " format", " pages", " \""]
        .iter()
        .filter_map(|terminator| tail_lower.find(terminator))
        .min()
        .unwrap_or(tail_lower.len());
    let name = body_text[tail_start..tail_start + end].trim();
    (!name.is_empty()).then(|| name.to_string())
}
