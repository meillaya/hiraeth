//! Owned view models decoded from the catalogue projection.
//!
//! The renderer never touches SQL or raw source payloads. It receives these
//! shapes from the read layer, which keeps escaping, URL policy, and layout in
//! one place.

use serde_json::Value;

use crate::text;

#[derive(Debug, Clone, Default)]
pub struct Book {
    pub work_id: String,
    pub slug: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub publisher: Option<String>,
    pub publisher_slug: Option<String>,
    pub author_line: Option<String>,
    pub description: Option<String>,
    pub original_title: Option<String>,
    pub original_language_code: Option<String>,
    pub published_on: Option<String>,
    pub year: Option<String>,
    pub isbn: Option<String>,
    pub storefront_url: Option<String>,
    pub subjects: Vec<String>,
    pub praise: Vec<Praise>,
    pub review_links: Vec<ReviewLink>,
    pub series_titles: Vec<String>,
    pub series_slug: Option<String>,
    pub identifiers: Vec<String>,
    pub formats: Vec<Format>,
    pub authors: Vec<String>,
    pub translators: Vec<String>,
    pub cover: Option<Cover>,
}

#[derive(Debug, Clone, Default)]
pub struct Format {
    pub edition_slug: String,
    pub format: Option<String>,
    pub format_label: Option<String>,
    pub published_on: Option<String>,
    pub language_code: Option<String>,
    pub page_count: Option<i64>,
    pub height_mm: Option<i64>,
    pub width_mm: Option<i64>,
    pub depth_mm: Option<i64>,
    pub identifiers: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Cover {
    pub src: String,
    pub jpg_srcset: Option<String>,
    pub webp_srcset: Option<String>,
    pub sizes: String,
    /// JPEG candidates by width, used to choose a right-sized `src` per slot.
    pub jpg_candidates: Vec<(u32, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Praise {
    pub quote: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ReviewLink {
    pub source: Option<String>,
    pub source_uri: Option<String>,
    pub excerpt: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PublisherSummary {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub editions_count: i64,
    pub sample: Option<Book>,
}

#[derive(Debug, Clone, Default)]
pub struct SeriesSummary {
    pub slug: String,
    pub title: String,
    pub publisher: Option<String>,
    pub publisher_slug: Option<String>,
    pub editions_count: i64,
    pub editions: Vec<Book>,
}

#[derive(Debug, Clone, Default)]
pub struct ContributorSummary {
    pub slug: String,
    pub name: String,
    pub books_count: i64,
    pub roles: Vec<String>,
    pub books: Vec<Book>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PageLinks {
    pub page: u32,
    pub total_pages: u32,
    pub total_count: i64,
    pub page_size: u32,
}

impl Book {
    pub fn from_value(value: &Value) -> Self {
        let authors = names(value.get("authors"));
        let translators = names(value.get("translators"));
        Self {
            work_id: string(value, "id"),
            slug: string(value, "slug"),
            title: string(value, "title"),
            subtitle: optional(value, "subtitle"),
            publisher: optional(value, "publisher"),
            publisher_slug: optional(value, "publisher_slug"),
            author_line: text::role_names(authors.clone()),
            description: text::plain(value.get("description").and_then(Value::as_str)),
            original_title: optional(value, "original_title"),
            original_language_code: optional(value, "original_language_code"),
            published_on: optional(value, "published_on"),
            year: value
                .get("year")
                .and_then(Value::as_i64)
                .map(|year| year.to_string()),
            isbn: optional(value, "isbn"),
            storefront_url: optional(value, "storefront_url"),
            subjects: strings(value.get("subjects")),
            praise: value
                .get("praise")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(Praise::from_value).collect())
                .unwrap_or_default(),
            review_links: value
                .get("review_links")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(ReviewLink::from_value).collect())
                .unwrap_or_default(),
            series_titles: strings(value.get("series_titles")),
            series_slug: optional(value, "series_slug"),
            identifiers: strings(value.get("identifiers")),
            formats: value
                .get("formats")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(Format::from_value).collect())
                .unwrap_or_default(),
            authors,
            translators,
            cover: value
                .get("cover")
                .filter(|cover| !cover.is_null())
                .and_then(|cover| Cover::from_value(cover, "card")),
        }
    }

    pub fn author_or_empty(&self) -> &str {
        self.author_line.as_deref().unwrap_or("")
    }

    pub fn year_or_dash(&self) -> &str {
        self.year.as_deref().unwrap_or("—")
    }

    pub fn format_summary(&self) -> Option<String> {
        let labels = self
            .formats
            .iter()
            .filter_map(|format| {
                format
                    .format_label
                    .clone()
                    .or_else(|| format.format.clone())
            })
            .collect::<Vec<_>>();
        dedupe_join(labels)
    }

    pub fn series_line(&self) -> Option<String> {
        dedupe_join(self.series_titles.clone())
    }

    pub fn subject_line(&self) -> Option<String> {
        dedupe_join(self.subjects.clone())
    }

    pub fn identifier_line(&self) -> Option<String> {
        dedupe_join(self.identifiers.clone())
    }

    pub fn description_excerpt(&self, limit: usize) -> Option<String> {
        text::plain_with_limit(self.description.as_deref(), Some(limit))
    }

    pub fn cover_for(&self, variant: CoverVariant) -> Option<Cover> {
        self.cover.as_ref().map(|cover| cover.for_variant(variant))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverVariant {
    Hero,
    Card,
    Record,
    Thumb,
    Result,
}

impl Cover {
    fn from_value(value: &Value, variant: &str) -> Option<Self> {
        let public_url = value.get("public_url").and_then(Value::as_str);
        let thumbnail_url = value.get("thumbnail_url").and_then(Value::as_str);
        let fallback = match variant {
            "hero" => public_url.or(thumbnail_url),
            _ => thumbnail_url.or(public_url),
        };
        let src = local_cover(fallback)?;

        let variants = value
            .get("responsive_variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let jpg_srcset = srcset(&variants, "jpg");
        let webp_srcset = srcset(&variants, "webp");
        let jpg_candidates = candidates(&variants, "jpg");
        let src = preferred_variant(&variants, 400, "jpg")
            .or_else(|| preferred_variant(&variants, 800, "jpg"))
            .unwrap_or(src);

        Some(Self {
            src,
            jpg_srcset,
            webp_srcset,
            sizes: sizes_for(variant).to_string(),
            jpg_candidates,
        })
    }

    fn for_variant(&self, variant: CoverVariant) -> Self {
        let mut cover = self.clone();
        let (sizes, target_width) = match variant {
            CoverVariant::Hero => ("(max-width: 760px) 92vw, 560px", 800),
            CoverVariant::Record => ("(max-width: 760px) 90vw, 420px", 800),
            CoverVariant::Thumb | CoverVariant::Result => ("(max-width: 760px) 45vw, 160px", 200),
            CoverVariant::Card => ("(max-width: 760px) 45vw, 320px", 400),
        };
        cover.sizes = sizes.to_string();
        if let Some(url) = closest_candidate(&cover.jpg_candidates, target_width) {
            cover.src = url;
        }
        cover
    }
}

impl Format {
    fn from_value(value: &Value) -> Self {
        let dimensions = value.get("dimensions");
        Self {
            edition_slug: string(value, "edition_slug"),
            format: optional(value, "format"),
            format_label: optional(value, "format_label"),
            published_on: optional(value, "published_on"),
            language_code: optional(value, "language_code"),
            page_count: value.get("page_count").and_then(Value::as_i64),
            height_mm: dimensions
                .and_then(|value| value.get("height_mm"))
                .and_then(Value::as_i64),
            width_mm: dimensions
                .and_then(|value| value.get("width_mm"))
                .and_then(Value::as_i64),
            depth_mm: dimensions
                .and_then(|value| value.get("depth_mm"))
                .and_then(Value::as_i64),
            identifiers: strings(value.get("identifiers")),
        }
    }

    pub fn detail_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(language) = self
            .language_code
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            parts.push(language.to_string());
        }
        if let Some(page_count) = self.page_count {
            parts.push(format!("{page_count} pages"));
        }
        let dimensions = [self.height_mm, self.width_mm, self.depth_mm]
            .into_iter()
            .flatten()
            .map(|value| value.to_string())
            .collect::<Vec<_>>();
        if !dimensions.is_empty() {
            parts.push(format!("{} mm", dimensions.join(" × ")));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }

    pub fn label(&self) -> String {
        self.format_label
            .clone()
            .or_else(|| self.format.clone())
            .unwrap_or_else(|| "Edition".to_string())
    }
}

impl Praise {
    fn from_value(value: &Value) -> Self {
        let quote = optional(value, "quote")
            .or_else(|| optional(value, "excerpt"))
            .and_then(|value| text::plain(Some(&value)));
        Self {
            quote,
            source: optional(value, "source"),
        }
    }
}

impl ReviewLink {
    fn from_value(value: &Value) -> Self {
        Self {
            source: optional(value, "source"),
            source_uri: optional(value, "source_uri"),
            excerpt: optional(value, "excerpt").and_then(|value| text::plain(Some(&value))),
        }
    }
}

impl PublisherSummary {
    pub fn from_value(value: &Value) -> Self {
        let sample = value
            .get("cover_sample")
            .filter(|sample| !sample.is_null())
            .map(|sample| {
                let cover = sample.get("cover").cloned().unwrap_or(Value::Null);
                Book {
                    slug: format!("press-sample-{}", string(value, "slug")),
                    title: string(sample, "title"),
                    cover: Cover::from_value(&cover, "thumb"),
                    ..Book::default()
                }
            });
        Self {
            slug: string(value, "slug"),
            name: string(value, "name"),
            description: optional(value, "description").and_then(|value| text::plain(Some(&value))),
            editions_count: value
                .get("editions_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            sample,
        }
    }
}

impl SeriesSummary {
    pub fn from_value(value: &Value) -> Self {
        Self {
            slug: string(value, "slug"),
            title: string(value, "title"),
            publisher: optional(value, "publisher"),
            publisher_slug: optional(value, "publisher_slug"),
            editions_count: value
                .get("editions_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            editions: value
                .get("editions")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(Book::from_value).collect())
                .unwrap_or_default(),
        }
    }
}

impl ContributorSummary {
    pub fn from_value(value: &Value) -> Self {
        Self {
            slug: string(value, "slug"),
            name: string(value, "name"),
            books_count: value
                .get("books_count")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            roles: strings(value.get("roles")),
            books: value
                .get("books")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(Book::from_value).collect())
                .unwrap_or_default(),
        }
    }

    pub fn role_line(&self) -> String {
        if self.roles.is_empty() {
            "Contributor".to_string()
        } else {
            self.roles.join(", ")
        }
    }
}

pub fn local_cover(url: Option<&str>) -> Option<String> {
    let url = url?;
    if url.starts_with("/covers/cache/") {
        Some(url.to_string())
    } else {
        None
    }
}

fn srcset(variants: &[Value], format: &str) -> Option<String> {
    let entries = variants
        .iter()
        .filter(|variant| variant.get("format").and_then(Value::as_str) == Some(format))
        .filter_map(|variant| {
            let url = local_cover(variant.get("url").and_then(Value::as_str))?;
            let width = variant.get("width").and_then(Value::as_i64)?;
            Some(format!("{url} {width}w"))
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        None
    } else {
        Some(entries.join(", "))
    }
}

fn preferred_variant(variants: &[Value], width: i64, format: &str) -> Option<String> {
    variants.iter().find_map(|variant| {
        (variant.get("format").and_then(Value::as_str) == Some(format)
            && variant.get("width").and_then(Value::as_i64) == Some(width))
        .then(|| local_cover(variant.get("url").and_then(Value::as_str)))
        .flatten()
    })
}

fn candidates(variants: &[Value], format: &str) -> Vec<(u32, String)> {
    let mut candidates = variants
        .iter()
        .filter(|variant| variant.get("format").and_then(Value::as_str) == Some(format))
        .filter_map(|variant| {
            let url = local_cover(variant.get("url").and_then(Value::as_str))?;
            let width = u32::try_from(variant.get("width").and_then(Value::as_i64)?).ok()?;
            Some((width, url))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(width, _)| *width);
    candidates.dedup_by_key(|(width, _)| *width);
    candidates
}

fn closest_candidate(candidates: &[(u32, String)], target: u32) -> Option<String> {
    candidates
        .iter()
        .find(|(width, _)| *width == target)
        .or_else(|| candidates.iter().find(|(width, _)| *width >= target))
        .or_else(|| candidates.last())
        .map(|(_, url)| url.clone())
}

fn sizes_for(variant: &str) -> &'static str {
    match variant {
        "hero" => "(max-width: 760px) 92vw, 560px",
        "record" => "(max-width: 760px) 90vw, 420px",
        "thumb" | "result" => "(max-width: 760px) 45vw, 160px",
        _ => "(max-width: 760px) 45vw, 320px",
    }
}

fn names(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| optional(item, "name"))
                .collect()
        })
        .unwrap_or_default()
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn string(value: &Value, key: &str) -> String {
    optional(value, key).unwrap_or_default()
}

fn optional(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

fn dedupe_join(values: Vec<String>) -> Option<String> {
    let mut out = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn example() -> Value {
        json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "slug": "example-book",
            "title": "Example Book",
            "publisher": "Example Press",
            "publisher_slug": "example-press",
            "year": 2024,
            "published_on": "2024-05-01",
            "authors": [{"name": "Ada Lovelace"}, {"name": "Unknown contributor"}],
            "translators": [],
            "formats": [{"edition_slug": "example-book-paperback", "format": "paperback", "format_label": "Paperback", "identifiers": ["9780000000000"]}],
            "identifiers": ["9780000000000"],
            "subjects": ["Fiction"],
            "series_titles": ["Example Series"],
            "praise": [],
            "review_links": [],
            "cover": {"public_url": "/covers/cache/abc.jpg", "thumbnail_url": "/covers/cache/abc-thumb.jpg", "responsive_variants": [{"url": "/covers/cache/abc-400.jpg", "format": "jpg", "width": 400}]}
        })
    }

    #[test]
    fn decodes_books_and_suppresses_placeholders() {
        let book = Book::from_value(&example());
        assert_eq!(book.slug, "example-book");
        assert_eq!(book.author_line.as_deref(), Some("Ada Lovelace"));
        assert_eq!(book.format_summary().as_deref(), Some("Paperback"));
        assert_eq!(book.series_line().as_deref(), Some("Example Series"));
        assert_eq!(book.year.as_deref(), Some("2024"));
        assert_eq!(
            book.cover.as_ref().map(|cover| cover.src.as_str()),
            Some("/covers/cache/abc-400.jpg")
        );
    }

    #[test]
    fn ignores_remote_cover_urls() {
        let book = Book::from_value(&json!({
            "slug": "x",
            "title": "X",
            "cover": {"public_url": "https://example.com/x.jpg"}
        }));
        assert!(book.cover.is_none());
    }

    #[test]
    fn chooses_the_right_sized_variant_for_each_slot() {
        let book = Book::from_value(&json!({
            "slug": "x",
            "title": "X",
            "cover": {
                "public_url": "/covers/cache/x.jpg",
                "thumbnail_url": "/covers/cache/x-thumb.jpg",
                "responsive_variants": [
                    {"url": "/covers/cache/x-200w.jpg", "format": "jpg", "width": 200},
                    {"url": "/covers/cache/x-400w.jpg", "format": "jpg", "width": 400},
                    {"url": "/covers/cache/x-800w.jpg", "format": "jpg", "width": 800}
                ]
            }
        }));
        let cover = book.cover.as_ref().expect("cover");
        assert_eq!(
            cover.for_variant(CoverVariant::Thumb).src,
            "/covers/cache/x-200w.jpg"
        );
        assert_eq!(
            cover.for_variant(CoverVariant::Card).src,
            "/covers/cache/x-400w.jpg"
        );
        assert_eq!(
            book.cover_for(CoverVariant::Record).expect("record").src,
            "/covers/cache/x-800w.jpg"
        );
    }
}
