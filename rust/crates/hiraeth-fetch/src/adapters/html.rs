//! A tiny, dependency-free HTML reader for provider detail/listing pages.
//!
//! This is not a browser parser. It supports the subset the manifest-driven
//! scrape path needs: tag/class descendant selectors, `::text`,
//! `::attr(name)`, meta tags, headings, paragraphs, and attribute reads. It
//! never executes scripts and never resolves subresources.
//!
//! The parser is deliberately forgiving: mismatched closing tags pop to the
//! nearest matching ancestor, void elements do not nest, and script/style
//! bodies are skipped. That is enough for the two stealth providers' static
//! listing HTML and keeps the fetch binary free of a browser-grade parser.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use url::Url;

use super::Contributor;
use super::text::{
    collapse_whitespace, contributors_from_text, date_from_text, decode_entities,
    dedupe_contributors, isbn13_from_text, optional_format_from_text,
};

/// One node in the parsed tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HtmlNode {
    Element(Element),
    Text(String),
}

/// One element with lowercased tag/attribute names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub tag: String,
    pub attrs: BTreeMap<String, String>,
    pub children: Vec<HtmlNode>,
}

impl Element {
    /// Attribute lookup (case-insensitive names are normalized at parse time).
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Whether the element carries `class`.
    pub fn has_class(&self, class: &str) -> bool {
        self.attr("class")
            .is_some_and(|classes| classes.split_whitespace().any(|item| item == class))
    }

    /// Collapsed descendant text.
    pub fn text(&self) -> String {
        let mut output = String::new();
        self.collect_text(&mut output);
        collapse_whitespace(&output)
    }

    fn collect_text(&self, output: &mut String) {
        for child in &self.children {
            match child {
                HtmlNode::Text(text) => {
                    output.push_str(text);
                    output.push(' ');
                }
                HtmlNode::Element(element) => {
                    if is_hidden_tag(&element.tag) {
                        continue;
                    }
                    element.collect_text(output);
                    output.push(' ');
                }
            }
        }
    }

    /// Walk this element and its descendants.
    pub fn walk(&self, visit: &mut impl FnMut(&Element)) {
        visit(self);
        for child in &self.children {
            if let HtmlNode::Element(element) = child {
                element.walk(visit);
            }
        }
    }

    /// Select descendant elements matching a small CSS subset.
    pub fn select(&self, selector: &str) -> Vec<&Element> {
        let parsed = match ParsedSelector::parse(selector) {
            Ok(parsed) => parsed,
            Err(()) => return Vec::new(),
        };
        let mut matches = Vec::new();
        for child in &self.children {
            if let HtmlNode::Element(element) = child {
                parsed.collect(element, &mut matches);
            }
        }
        matches
    }

    /// First descendant matching `selector`.
    pub fn select_first(&self, selector: &str) -> Option<&Element> {
        self.select(selector).into_iter().next()
    }

    /// Extract the value selected by `selector`.
    ///
    /// A `::text` suffix returns the element's text; `::attr(name)` returns an
    /// attribute; a bare selector returns text.
    pub fn select_value(&self, selector: &str) -> Option<String> {
        let parsed = ParsedSelector::parse(selector).ok()?;
        let mut matches = Vec::new();
        for child in &self.children {
            if let HtmlNode::Element(element) = child {
                parsed.collect(element, &mut matches);
            }
        }
        let element = matches.first()?;
        match &parsed.extraction {
            Extraction::Text => non_empty(element.text()),
            Extraction::Attr(name) => element
                .attr(name)
                .and_then(|value| non_empty(value.to_string())),
        }
    }
}

fn non_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value.trim().to_string())
    }
}

fn is_hidden_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template")
}

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// A parsed HTML document rooted at a synthetic `document` element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlDocument {
    pub root: Element,
}

impl HtmlDocument {
    /// Parse an HTML string. Never fails; malformed markup degrades to text.
    pub fn parse(html: &str) -> Self {
        let mut stack = vec![Element {
            tag: "document".to_string(),
            attrs: BTreeMap::new(),
            children: Vec::new(),
        }];
        let bytes = html.as_bytes();
        let mut cursor = 0;

        while cursor < bytes.len() {
            if bytes[cursor] != b'<' {
                let next = html[cursor..]
                    .find('<')
                    .map(|offset| cursor + offset)
                    .unwrap_or(bytes.len());
                let text = decode_entities(&html[cursor..next]);
                if !text.is_empty()
                    && let Some(parent) = stack.last_mut()
                {
                    parent.children.push(HtmlNode::Text(text));
                }
                cursor = next;
                continue;
            }

            let rest = &html[cursor..];

            if rest.starts_with("<!--") {
                cursor = rest.find("-->").map_or(bytes.len(), |end| cursor + end + 3);
                continue;
            }
            if rest.starts_with("<!") || rest.starts_with("<?") {
                cursor = rest.find('>').map_or(bytes.len(), |end| cursor + end + 1);
                continue;
            }

            if let Some(closing) = rest.strip_prefix("</") {
                let end = closing.find('>').unwrap_or(closing.len());
                let name = closing[..end]
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !name.is_empty() {
                    close_element(&mut stack, &name);
                }
                cursor += 2 + end + usize::from(closing.as_bytes().get(end) == Some(&b'>'));
                continue;
            }

            let Some(tag_end) = find_tag_end(rest) else {
                // A stray '<' is text.
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(HtmlNode::Text("<".to_string()));
                }
                cursor += 1;
                continue;
            };

            let tag_body = &rest[1..tag_end];
            let self_closing = tag_body.trim_end().ends_with('/');
            let (tag, attrs) = parse_open_tag(tag_body);
            cursor += tag_end + 1;

            if tag.is_empty() {
                continue;
            }

            if is_void_tag(&tag) || self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(HtmlNode::Element(Element {
                        tag,
                        attrs,
                        children: Vec::new(),
                    }));
                }
                continue;
            }

            // Script/style bodies are not markup; skip to the matching close.
            if tag == "script" || tag == "style" {
                let lower = html[cursor..].to_ascii_lowercase();
                let needle = format!("</{tag}");
                if let Some(offset) = lower.find(&needle) {
                    let after = html[cursor + offset..]
                        .find('>')
                        .map_or(html.len(), |end| cursor + offset + end + 1);
                    cursor = after;
                } else {
                    cursor = bytes.len();
                }
                continue;
            }

            stack.push(Element {
                tag,
                attrs,
                children: Vec::new(),
            });
        }

        // Unwind any unclosed elements into their parents.
        while stack.len() > 1 {
            let element = stack.pop().expect("stack has a root");
            if let Some(parent) = stack.last_mut() {
                parent.children.push(HtmlNode::Element(element));
            }
        }

        Self {
            root: stack.pop().expect("root element"),
        }
    }

    /// Body-like text of the document.
    pub fn text(&self) -> String {
        self.root.text()
    }

    /// Select descendants of the document root.
    pub fn select(&self, selector: &str) -> Vec<&Element> {
        self.root.select(selector)
    }

    /// First descendant matching `selector`.
    pub fn select_first(&self, selector: &str) -> Option<&Element> {
        self.root.select_first(selector)
    }

    /// Extract a selector value (text or attribute).
    pub fn select_value(&self, selector: &str) -> Option<String> {
        self.root.select_value(selector)
    }
}

fn close_element(stack: &mut Vec<Element>, name: &str) {
    let Some(index) = stack.iter().rposition(|element| element.tag == name) else {
        return;
    };
    while stack.len() > index + 1 {
        let element = stack.pop().expect("stack non-empty");
        if let Some(parent) = stack.last_mut() {
            parent.children.push(HtmlNode::Element(element));
        }
    }
    if stack.len() > 1 {
        let element = stack.pop().expect("matched element");
        if let Some(parent) = stack.last_mut() {
            parent.children.push(HtmlNode::Element(element));
        }
    }
}

fn find_tag_end(input: &str) -> Option<usize> {
    let mut quote = None;
    for (index, character) in input.char_indices() {
        match character {
            '"' | '\'' if quote == Some(character) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(character),
            '>' if quote.is_none() => return Some(index),
            _ => {}
        }
    }
    None
}

fn parse_open_tag(body: &str) -> (String, BTreeMap<String, String>) {
    let body = body.trim_end_matches('/').trim();
    let mut characters = body.char_indices();
    let mut name_end = body.len();
    for (index, character) in characters.by_ref() {
        if character.is_whitespace() {
            name_end = index;
            break;
        }
    }
    let tag = body[..name_end].to_ascii_lowercase();
    let mut attrs = BTreeMap::new();
    parse_attributes(&body[name_end..], &mut attrs);
    (tag, attrs)
}

fn parse_attributes(input: &str, attrs: &mut BTreeMap<String, String>) {
    let bytes = input.as_bytes();
    let mut cursor = 0;

    while cursor < bytes.len() {
        while cursor < bytes.len() && (bytes[cursor].is_ascii_whitespace() || bytes[cursor] == b'/')
        {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            break;
        }

        let start = cursor;
        while cursor < bytes.len()
            && !bytes[cursor].is_ascii_whitespace()
            && bytes[cursor] != b'='
            && bytes[cursor] != b'>'
        {
            cursor += 1;
        }
        if start == cursor {
            cursor += 1;
            continue;
        }
        let name = input[start..cursor].to_ascii_lowercase();

        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }

        let mut value = String::new();
        if cursor < bytes.len() && bytes[cursor] == b'=' {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && (bytes[cursor] == b'"' || bytes[cursor] == b'\'') {
                let quote = bytes[cursor];
                cursor += 1;
                let value_start = cursor;
                while cursor < bytes.len() && bytes[cursor] != quote {
                    cursor += 1;
                }
                value = decode_entities(&input[value_start..cursor]);
                if cursor < bytes.len() {
                    cursor += 1;
                }
            } else {
                let value_start = cursor;
                while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                value = decode_entities(&input[value_start..cursor]);
            }
        }

        attrs.entry(name).or_insert(value);
    }
}

#[derive(Debug, Clone)]
struct Compound {
    tag: String,
    classes: Vec<String>,
    id: Option<String>,
}

impl Compound {
    fn parse(raw: &str) -> Result<Self, ()> {
        if raw.is_empty() {
            return Err(());
        }

        let mut tag = String::new();
        let mut classes = Vec::new();
        let mut id = None;
        let mut in_tag = true;
        let mut characters = raw.chars().peekable();

        while let Some(character) = characters.peek().copied() {
            match character {
                '#' => {
                    in_tag = false;
                    characters.next();
                    let mut value = String::new();
                    while let Some(next) = characters.peek().copied() {
                        if next.is_alphanumeric() || next == '-' || next == '_' || next == ':' {
                            value.push(next);
                            characters.next();
                        } else {
                            break;
                        }
                    }
                    if value.is_empty() {
                        return Err(());
                    }
                    id = Some(value);
                }
                '.' => {
                    in_tag = false;
                    characters.next();
                    let mut value = String::new();
                    while let Some(next) = characters.peek().copied() {
                        if next.is_alphanumeric() || next == '-' || next == '_' {
                            value.push(next);
                            characters.next();
                        } else {
                            break;
                        }
                    }
                    if value.is_empty() {
                        return Err(());
                    }
                    classes.push(value);
                }
                '[' => return Err(()),
                character if in_tag && (character.is_alphanumeric() || character == '-') => {
                    tag.push(character.to_ascii_lowercase());
                    characters.next();
                }
                _ => return Err(()),
            }
        }

        if tag.is_empty() && classes.is_empty() && id.is_none() {
            return Err(());
        }

        Ok(Self { tag, classes, id })
    }

    fn matches(&self, element: &Element) -> bool {
        if !self.tag.is_empty() && self.tag != element.tag {
            return false;
        }
        if let Some(id) = &self.id
            && element.attr("id") != Some(id.as_str())
        {
            return false;
        }
        self.classes.iter().all(|class| element.has_class(class))
    }
}

#[derive(Debug, Clone)]
enum Extraction {
    Text,
    Attr(String),
}

#[derive(Debug, Clone)]
struct ParsedSelector {
    compounds: Vec<Compound>,
    extraction: Extraction,
}

impl ParsedSelector {
    fn parse(raw: &str) -> Result<Self, ()> {
        let mut selector = raw.trim();
        let mut extraction = Extraction::Text;

        if let Some(position) = selector.rfind("::attr(")
            && selector.ends_with(')')
        {
            let name = &selector[position + 7..selector.len() - 1];
            if name.is_empty() {
                return Err(());
            }
            extraction = Extraction::Attr(name.trim().to_ascii_lowercase());
            selector = selector[..position].trim();
        } else if let Some(stripped) = selector.strip_suffix("::text") {
            selector = stripped.trim();
        }

        let compounds = selector
            .split_whitespace()
            .map(Compound::parse)
            .collect::<Result<Vec<_>, _>>()?;
        if compounds.is_empty() {
            return Err(());
        }
        Ok(Self {
            compounds,
            extraction,
        })
    }

    fn collect<'a>(&self, element: &'a Element, output: &mut Vec<&'a Element>) {
        self.collect_at(element, 0, output);
    }

    fn collect_at<'a>(&self, element: &'a Element, index: usize, output: &mut Vec<&'a Element>) {
        if self.compounds[index].matches(element) {
            if index + 1 == self.compounds.len() {
                if !output
                    .iter()
                    .any(|existing| std::ptr::eq(*existing, element))
                {
                    output.push(element);
                }
            } else {
                for child in &element.children {
                    if let HtmlNode::Element(child) = child {
                        self.collect_at(child, index + 1, output);
                    }
                }
            }
        }

        for child in &element.children {
            if let HtmlNode::Element(child) = child {
                self.collect_at(child, index, output);
            }
        }
    }
}

/// Parsed detail-page enrichment, shaped like the sidecar's detail response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DetailRecord {
    pub vendor: String,
    pub source_uri: String,
    pub title: Option<String>,
    pub contributors: Vec<Contributor>,
    pub isbn_13: Option<String>,
    pub published_on: Option<String>,
    pub format: Option<String>,
    pub page_count: Option<u32>,
    pub cover_url: Option<String>,
    pub description: Option<String>,
}

/// Bibliographic enrichment parsed from a detail page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetailMetadata {
    pub contributors: Vec<Contributor>,
    pub isbn_13: Option<String>,
    pub published_on: Option<String>,
    pub format: Option<String>,
    pub page_count: Option<u32>,
}

/// Extract contributor/ISBN/date/format/page-count metadata from a detail page.
///
/// This covers the WordPress product-facts block, heading bylines, and the
/// possessive-title fallback used by the sidecar. It never invents values: each
/// field is present only when the page states it.
pub fn parse_detail_metadata(html: &str, title: Option<&str>) -> DetailMetadata {
    let document = HtmlDocument::parse(html);
    let body_text = document.text();

    let mut contributors = contributors_from_product_facts(&document);
    if contributors.is_empty() {
        contributors = contributors_from_headings(&document, title);
    }
    if contributors.is_empty() {
        contributors = contributors_from_possessive_title(&body_text, title);
    }
    if contributors.is_empty() {
        contributors = contributors_from_text(&body_text);
    }
    contributors = dedupe_contributors(contributors);

    let isbn_13 = product_fact(&document, &["ISBN", "ISBN-13"])
        .and_then(|value| isbn13_from_text(&value))
        .or_else(|| isbn13_from_text(&body_text));
    let published_on = product_fact(&document, &["Publication date", "Published", "Pub date"])
        .and_then(|value| date_from_text(&value))
        .or_else(|| date_from_text(&body_text));
    let format = product_fact(&document, &["Format"])
        .and_then(|value| optional_format_from_text(&value))
        .or_else(|| optional_format_from_text(&body_text));
    let page_count = product_fact(&document, &["Number of pages", "Pages", "Page count"])
        .and_then(|value| first_number(&value))
        .or_else(|| page_count_from_text(&body_text));

    DetailMetadata {
        contributors,
        isbn_13,
        published_on,
        format,
        page_count,
    }
}

fn product_fact(document: &HtmlDocument, labels: &[&str]) -> Option<String> {
    for element in document.select("div") {
        let text = element.text();
        let lowered = text.to_ascii_lowercase();
        for label in labels {
            let prefix = format!("{}:", label).to_ascii_lowercase();
            if lowered.starts_with(&prefix) {
                let value = text[prefix.len()..].trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn first_number(value: &str) -> Option<u32> {
    let digits = value
        .chars()
        .skip_while(|character| !character.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse::<u32>().ok()
}

fn contributors_from_product_facts(document: &HtmlDocument) -> Vec<Contributor> {
    let mut contributors = Vec::new();
    for (label, role) in [
        ("Author", "author"),
        ("Translator", "translator"),
        ("Translated by", "translator"),
        ("Illustrator", "illustrator"),
        ("Editor", "editor"),
    ] {
        let Some(value) = product_fact(document, &[label]) else {
            continue;
        };
        for name in value
            .split([',', '&'])
            .flat_map(|part| part.split(" and "))
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            contributors.push(Contributor {
                name: name.to_string(),
                role: role.to_string(),
            });
        }
    }
    dedupe_contributors(contributors)
        .into_iter()
        .take(4)
        .collect()
}

fn contributors_from_headings(document: &HtmlDocument, title: Option<&str>) -> Vec<Contributor> {
    let mut contributors = Vec::new();
    let title_key = title.unwrap_or("").trim().to_ascii_lowercase();
    let headings = ["h2", "h3", "h4"]
        .into_iter()
        .flat_map(|tag| document.select(tag))
        .collect::<Vec<_>>();
    for heading in headings {
        let value = heading.text();
        let lowered = value.to_ascii_lowercase();
        if value.is_empty()
            || lowered == title_key
            || lowered.starts_with("follow ")
            || matches!(lowered.as_str(), "praise" | "about")
        {
            continue;
        }
        let (role, name) = if let Some(name) = value.strip_prefix("Translated by ") {
            ("translator", name)
        } else if let Some(name) = value.strip_prefix("Illustrated by ") {
            ("illustrator", name)
        } else if let Some(name) = value.strip_prefix("Edited by ") {
            ("editor", name)
        } else if let Some(name) = value.strip_prefix("by ") {
            ("author", name)
        } else if !lowered.contains(" by ") {
            ("author", value.as_str())
        } else {
            continue;
        };
        let name = name.trim();
        if !name.is_empty() {
            contributors.push(Contributor {
                name: name.to_string(),
                role: role.to_string(),
            });
        }
    }
    dedupe_contributors(contributors)
}

fn contributors_from_possessive_title(text: &str, title: Option<&str>) -> Vec<Contributor> {
    let Some(title) = title.filter(|title| !title.trim().is_empty()) else {
        return Vec::new();
    };
    let lowered = text.to_ascii_lowercase();
    let needle = format!("'s {}", title.trim().to_ascii_lowercase());
    let Some(index) = lowered.find(&needle) else {
        return Vec::new();
    };
    let prefix = &text[..index];
    let name = prefix
        .split_whitespace()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" ");
    let name = collapse_whitespace(&name);
    if name.is_empty() {
        Vec::new()
    } else {
        vec![Contributor {
            name,
            role: "author".to_string(),
        }]
    }
}

/// Parse a publisher product detail page.
pub fn parse_detail(vendor: &str, source_uri: &str, html: &str) -> DetailRecord {
    let document = HtmlDocument::parse(html);
    let title = find_meta(&document, &["og:title", "twitter:title"])
        .or_else(|| document.select_value("h1::text"))
        .or_else(|| document.select_value("title::text"));

    let description = find_meta(&document, &["og:description", "description"])
        .or_else(|| document.select_value("p::text"));

    let cover_url = find_meta(&document, &["og:image", "twitter:image"])
        .or_else(|| {
            document
                .select_first("img")
                .and_then(|image| image.attr("data-src").or_else(|| image.attr("src")))
                .map(str::to_string)
        })
        .and_then(|raw| resolve_url(source_uri, &raw));

    let metadata = parse_detail_metadata(html, title.as_deref());

    DetailRecord {
        vendor: vendor.to_string(),
        source_uri: source_uri.to_string(),
        title,
        contributors: metadata.contributors,
        isbn_13: metadata.isbn_13,
        published_on: metadata.published_on,
        format: metadata.format,
        page_count: metadata.page_count,
        cover_url,
        description,
    }
}

fn find_meta(document: &HtmlDocument, keys: &[&str]) -> Option<String> {
    let mut found = None;
    document.root.walk(&mut |element| {
        if found.is_some() || element.tag != "meta" {
            return;
        }
        let key = element
            .attr("property")
            .or_else(|| element.attr("name"))
            .or_else(|| element.attr("itemprop"));
        if key.is_some_and(|key| {
            keys.iter()
                .any(|candidate| key.eq_ignore_ascii_case(candidate))
        }) && let Some(content) = element.attr("content")
            && !content.trim().is_empty()
        {
            found = Some(content.trim().to_string());
        }
    });
    found
}

fn resolve_url(base: &str, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let joined = Url::parse(base).ok()?.join(raw).ok()?;
    (joined.scheme() == "https" || joined.scheme() == "http").then(|| joined.to_string())
}

fn page_count_from_text(text: &str) -> Option<u32> {
    let tokens = text.split_whitespace().collect::<Vec<_>>();
    for window in tokens.windows(2) {
        let first_label = window[0]
            .trim_matches(|character: char| !character.is_ascii_alphabetic())
            .to_ascii_lowercase();
        let second_label = window[1]
            .trim_matches(|character: char| !character.is_ascii_alphabetic())
            .to_ascii_lowercase();
        let candidate = if first_label == "pages" || first_label == "page" {
            window[1]
        } else if second_label == "pages" || second_label == "page" {
            window[0]
        } else {
            continue;
        };
        if let Ok(count) = candidate
            .trim_matches(|character: char| !character.is_ascii_digit())
            .parse::<u32>()
            && count > 0
        {
            return Some(count);
        }
    }
    None
}

/// One scraped listing row before normalization into [`super::FetchedRecord`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScrapedListing {
    pub provider: String,
    pub source_uri: String,
    pub fields: BTreeMap<String, String>,
}

/// Extract listing rows using the manifest's `spider.selectors` table.
///
/// The selectors are provider data, not code: `item` identifies a row, every
/// other key is an extraction target. A `url`/`link`/`source_uri` selector, when
/// present, supplies the per-row source URL; otherwise the listing URL is used.
pub fn scrape_listing(
    provider: &str,
    listing_uri: &str,
    html: &str,
    selectors: &BTreeMap<String, serde_json::Value>,
) -> Vec<ScrapedListing> {
    let Some(item_selector) = selectors.get("item").and_then(|value| value.as_str()) else {
        return Vec::new();
    };
    let document = HtmlDocument::parse(html);
    let items = document.select(item_selector);
    let mut rows = Vec::new();

    for item in items {
        let mut fields = BTreeMap::new();
        for (key, value) in selectors {
            if key == "item" {
                continue;
            }
            let Some(selector) = value.as_str() else {
                continue;
            };
            if let Some(extracted) = item.select_value(selector) {
                fields.insert(key.clone(), extracted);
            }
        }

        if fields.is_empty() {
            continue;
        }

        let source_uri = fields
            .get("url")
            .or_else(|| fields.get("link"))
            .or_else(|| fields.get("source_uri"))
            .and_then(|raw| resolve_url(listing_uri, raw))
            .unwrap_or_else(|| listing_uri.to_string());

        rows.push(ScrapedListing {
            provider: provider.to_string(),
            source_uri,
            fields,
        });
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::{HtmlDocument, parse_detail, scrape_listing};
    use std::collections::BTreeMap;

    const DETAIL: &str = r#"
        <html><head>
          <meta property="og:title" content="The Book of Fixtures">
          <meta name="description" content="A deterministic novel.">
          <meta property="og:image" content="/covers/fixture.jpg">
        </head><body>
          <h1>The Book of Fixtures</h1>
          <h2>by Jane Doe</h2>
          <p>Published 12 March 2024. 320 pages. ISBN 978-1-59376-735-8.</p>
          <p>Paperback.</p>
        </body></html>
    "#;

    #[test]
    fn parses_detail_metadata() {
        let detail = parse_detail(
            "fixture_press",
            "https://fixture.example/books/the-book",
            DETAIL,
        );
        assert_eq!(detail.title.as_deref(), Some("The Book of Fixtures"));
        assert_eq!(
            detail.description.as_deref(),
            Some("A deterministic novel.")
        );
        assert_eq!(
            detail.cover_url.as_deref(),
            Some("https://fixture.example/covers/fixture.jpg")
        );
        assert_eq!(detail.isbn_13.as_deref(), Some("9781593767358"));
        assert_eq!(detail.published_on.as_deref(), Some("2024-03-12"));
        assert_eq!(detail.format.as_deref(), Some("paperback"));
        assert_eq!(detail.page_count, Some(320));
        assert_eq!(detail.contributors.len(), 1);
        assert_eq!(detail.contributors[0].name, "Jane Doe");
        assert_eq!(detail.contributors[0].role, "author");
    }

    #[test]
    fn selectors_support_text_and_attributes() {
        let document = HtmlDocument::parse(
            r#"<div class="card"><a class="title" href="/book">Title</a>
               <img class="cover" data-src="/cover.jpg"></div>"#,
        );
        assert_eq!(
            document.select_value(".card .title::text").as_deref(),
            Some("Title")
        );
        assert_eq!(
            document.select_value(".card .title::attr(href)").as_deref(),
            Some("/book")
        );
        assert_eq!(
            document
                .select_value(".card img.cover::attr(data-src)")
                .as_deref(),
            Some("/cover.jpg")
        );
    }

    #[test]
    fn scrapes_rows_from_manifest_selectors() {
        let html = r#"
            <div class="row"><h2 class="title">One</h2><span class="vendor">Press</span>
              <a class="link" href="/one">link</a></div>
            <div class="row"><h2 class="title">Two</h2><span class="vendor">Press</span>
              <a class="link" href="/two">link</a></div>
        "#;
        let mut selectors = BTreeMap::new();
        selectors.insert("item".to_string(), serde_json::json!(".row"));
        selectors.insert("title".to_string(), serde_json::json!(".title::text"));
        selectors.insert("publisher".to_string(), serde_json::json!(".vendor::text"));
        selectors.insert("url".to_string(), serde_json::json!(".link::attr(href)"));

        let rows = scrape_listing(
            "fixture_press",
            "https://fixture.example/books",
            html,
            &selectors,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].fields["title"], "One");
        assert_eq!(rows[0].source_uri, "https://fixture.example/one");
        assert_eq!(rows[1].fields["publisher"], "Press");
    }
}
