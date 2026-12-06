//! Normalization rules for the canonical ingestion record shape.
//!
//! The functions here are deliberately pure and lossless with respect to source
//! provenance: they trim and canonicalize the values that feed the SQLite
//! store, while `record::Record` keeps the raw payload for replay. Where the
//! G1 importer already defines canonical behavior (slugs, ISBN-13, dates,
//! contributor ordering, identifier selection), this module mirrors it.

use crate::ExtraFields;
use crate::record::{
    Contributor, Cover, Curation, Dimensions, EditorialPraise, FieldSource, Record, ReviewLink,
    SeriesMembership,
};
use hiraeth_store::{date, isbn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use time::macros::format_description;

/// Re-export the store's slugifier so ingestion and import share one rule.
pub use hiraeth_store::slug::slugify;

/// Supported edition formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditionFormat {
    Paperback,
    Hardcover,
    Ebook,
    Audiobook,
}

impl EditionFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Paperback => "paperback",
            Self::Hardcover => "hardcover",
            Self::Ebook => "ebook",
            Self::Audiobook => "audiobook",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match clean_text(value).to_lowercase().as_str() {
            "paperback" => Some(Self::Paperback),
            "hardcover" => Some(Self::Hardcover),
            "ebook" => Some(Self::Ebook),
            "audiobook" => Some(Self::Audiobook),
            _ => None,
        }
    }
}

/// How a record's durable source identity was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKind {
    Isbn13,
    SourceProduct,
    SourceUri,
    Unknown,
}

impl IdentityKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Isbn13 => "isbn_13",
            Self::SourceProduct => "source_product",
            Self::SourceUri => "source_uri",
            Self::Unknown => "unknown",
        }
    }
}

/// The durable identity used to key candidates and diffs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordIdentity {
    pub kind: IdentityKind,
    pub value: String,
    pub key: String,
}

/// A contributor after dedupe, slugification, and position assignment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedContributor {
    pub name: String,
    pub slug: String,
    pub role: String,
    pub position: i64,
    pub extra: ExtraFields,
}

/// A series membership after slugification and dedupe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedSeries {
    pub title: String,
    pub slug: String,
    pub position: Option<i64>,
    pub label: Option<String>,
    pub source_uri: Option<String>,
    pub extra: ExtraFields,
}

/// Normalized work metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedWork {
    pub title: String,
    pub subtitle: Option<String>,
    pub original_title: Option<String>,
    pub original_language_code: Option<String>,
    pub publication_state: String,
    pub subjects: Vec<String>,
    pub extra: ExtraFields,
}

/// Normalized edition metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedEdition {
    pub title: String,
    pub subtitle: Option<String>,
    pub format: Option<EditionFormat>,
    pub published_on: Option<String>,
    pub isbn_13: Option<String>,
    pub language_code: Option<String>,
    pub page_count: Option<i64>,
    pub dimensions: Option<Dimensions>,
    pub extra: ExtraFields,
}

/// The canonical record shape produced by normalization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedRecord {
    pub provider: String,
    pub identity: RecordIdentity,
    pub source_uri: String,
    pub source_product_id: String,
    pub source_sku: Option<String>,
    pub publisher: String,
    pub imprint: Option<String>,
    pub slug_scope: String,
    pub work: NormalizedWork,
    pub edition: NormalizedEdition,
    pub contributors: Vec<NormalizedContributor>,
    pub cover: Option<Cover>,
    pub no_cover_reason: Option<String>,
    pub cover_fallback_reason: Option<String>,
    pub description: Option<String>,
    pub synopsis: Option<String>,
    pub storefront_url: Option<String>,
    pub editorial_praise: Vec<EditorialPraise>,
    pub review_links: Vec<ReviewLink>,
    pub series: Vec<NormalizedSeries>,
    pub displayed_fields: Vec<String>,
    pub field_sources: BTreeMap<String, FieldSource>,
    pub curation: Option<Curation>,
    pub missing_fields: BTreeMap<String, String>,
    pub work_slug: String,
    pub edition_slug: String,
    pub extra: ExtraFields,
}

impl NormalizedRecord {
    /// Stable JSON projection used for candidate equality and fingerprints.
    pub fn projection(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("normalized record serializes to JSON")
    }
}

/// Collapse all whitespace and control characters, then trim.
pub fn clean_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut pending_space = false;
    for character in value.chars() {
        if character.is_whitespace() || character.is_control() {
            pending_space = !output.is_empty();
        } else {
            if pending_space {
                output.push(' ');
                pending_space = false;
            }
            output.push(character);
        }
    }
    output.trim().to_string()
}

/// Clean an optional text field, returning `None` for blank values.
pub fn clean_optional(value: Option<&str>) -> Option<String> {
    value.map(clean_text).filter(|value| !value.is_empty())
}

/// Normalize an ISBN-13 with the shared store checksum rule.
pub fn normalize_isbn13(value: Option<&str>) -> Option<String> {
    value.and_then(isbn::normalize)
}

/// Normalize an ISO date (`YYYY-MM-DD`, optionally a longer timestamp whose
/// first ten characters are the date) to a canonical date string.
pub fn normalize_iso_date(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    let date_part = value.get(..10)?;
    let parsed = time::Date::parse(date_part, format_description!("[year]-[month]-[day]")).ok()?;
    // The store helper is the authoritative boundary check; keep both in sync.
    date::parse_days(date_part)?;
    Some(parsed.to_string())
}

/// Select the durable source identity, mirroring `SourceIdentity.for_record/2`.
pub fn select_identity(provider: &str, record: &Record) -> RecordIdentity {
    let provider = clean_text(provider);
    if let Some(isbn) = normalize_isbn13(record.edition_isbn()) {
        return RecordIdentity {
            kind: IdentityKind::Isbn13,
            value: isbn.clone(),
            key: isbn,
        };
    }
    if let Some(product) = clean_optional(Some(&record.source_product_id)) {
        return RecordIdentity {
            kind: IdentityKind::SourceProduct,
            value: product.clone(),
            key: format!("source:{provider}:{product}"),
        };
    }
    if let Some(uri) = clean_optional(Some(&record.source_uri)) {
        return RecordIdentity {
            kind: IdentityKind::SourceUri,
            value: uri.clone(),
            key: format!("source:{provider}:{uri}"),
        };
    }
    RecordIdentity {
        kind: IdentityKind::Unknown,
        value: String::new(),
        key: format!("source:{provider}:unknown"),
    }
}

/// Resolve the slug scope used by work and edition slug derivation.
pub fn resolve_scope(record: &Record) -> String {
    let declared = record
        .slug_scope
        .as_deref()
        .map(clean_text)
        .map(|value| slugify(&value))
        .filter(|value| !value.is_empty());
    if let Some(scope) = declared {
        return scope;
    }
    let publisher = slugify(&clean_text(&record.publisher));
    if publisher.is_empty() {
        "unknown".to_string()
    } else {
        publisher
    }
}

/// Derive the canonical work slug, mirroring the G1 importer.
pub fn work_slug(record: &Record) -> String {
    let scope = resolve_scope(record);
    let title = clean_text(&display_title(record, false));
    let title = if title.is_empty() {
        "Untitled".to_string()
    } else {
        title
    };
    let candidate = format!("{scope}-{}", slugify(&title));
    if candidate.trim_matches('-').is_empty() {
        format!("{scope}-untitled")
    } else {
        candidate
    }
}

/// Derive the canonical edition slug, mirroring the G1 importer.
pub fn edition_slug(record: &Record) -> String {
    let scope = resolve_scope(record);
    let work_title = {
        let title = clean_text(&display_title(record, false));
        if title.is_empty() {
            "Untitled".to_string()
        } else {
            title
        }
    };
    let edition_title = {
        let title = clean_text(&display_title(record, true));
        if title.is_empty() {
            work_title.clone()
        } else {
            title
        }
    };
    let format = record.edition_format().map(clean_text).unwrap_or_default();
    let identity = normalize_isbn13(record.edition_isbn())
        .unwrap_or_else(|| format!("source-{}", slugify(&clean_text(&record.source_product_id))));
    format!("{scope}-{}-{format}-{identity}", slugify(&edition_title))
}

/// Normalize, dedupe, and position contributors by first-seen `(slug, role)`.
pub fn normalize_contributors(contributors: &[Contributor]) -> Vec<NormalizedContributor> {
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    for contributor in contributors {
        let name = clean_text(&contributor.name);
        let contributor_slug = slugify(&name);
        if contributor_slug.is_empty() {
            continue;
        }
        let role = clean_text(&contributor.role);
        if !seen.insert((contributor_slug.clone(), role.clone())) {
            continue;
        }
        output.push(NormalizedContributor {
            name,
            slug: contributor_slug,
            role,
            position: output.len() as i64 + 1,
            extra: contributor.extra.clone(),
        });
    }
    output
}

/// Normalize series memberships, dedupe by slug, and sort by slug.
pub fn normalize_series(series: &[SeriesMembership]) -> Vec<NormalizedSeries> {
    let mut by_slug: BTreeMap<String, NormalizedSeries> = BTreeMap::new();
    for membership in series {
        let title = clean_text(&membership.title);
        let series_slug = membership
            .slug
            .as_deref()
            .map(clean_text)
            .map(|value| slugify(&value))
            .filter(|value| !value.is_empty());
        let (false, Some(series_slug)) = (title.is_empty(), series_slug) else {
            continue;
        };
        by_slug
            .entry(series_slug.clone())
            .or_insert(NormalizedSeries {
                title,
                slug: series_slug,
                position: membership.position,
                label: clean_optional(membership.label.as_deref()),
                source_uri: clean_optional(membership.source_uri.as_deref()),
                extra: membership.extra.clone(),
            });
    }
    by_slug.into_values().collect()
}

/// Normalize one record into the canonical shape.
pub fn normalize_record(provider: &str, record: &Record) -> NormalizedRecord {
    let provider = clean_text(provider);
    let identity = select_identity(&provider, record);
    let work = record.work.clone().unwrap_or_default();
    let edition = record.edition.clone().unwrap_or_default();
    let normalized_work_title = clean_text(&display_title(record, false));
    let normalized_edition_title = clean_text(&display_title(record, true));

    let mut subjects = Vec::new();
    let mut seen_subjects = HashSet::new();
    for subject in &work.subjects {
        let subject = clean_text(subject);
        if !subject.is_empty() && seen_subjects.insert(subject.clone()) {
            subjects.push(subject);
        }
    }

    let mut displayed_fields = Vec::new();
    for field in &record.displayed_fields {
        let field = clean_text(field).to_lowercase();
        if !field.is_empty() && !displayed_fields.contains(&field) {
            displayed_fields.push(field);
        }
    }
    displayed_fields.sort();

    let field_sources = record
        .field_sources
        .iter()
        .map(|(field, source)| {
            (
                clean_text(field),
                FieldSource {
                    provider: clean_text(&source.provider),
                    source_uri: clean_text(&source.source_uri),
                    source_type: clean_text(&source.source_type),
                    rights_basis: clean_text(&source.rights_basis),
                    extra: source.extra.clone(),
                },
            )
        })
        .collect();

    let missing_fields = record
        .missing_fields
        .iter()
        .map(|(field, reason)| (clean_text(field), clean_text(reason)))
        .collect();

    let work_slug = work_slug(record);
    let edition_slug = edition_slug(record);

    NormalizedRecord {
        provider,
        identity,
        source_uri: clean_text(&record.source_uri),
        source_product_id: clean_text(&record.source_product_id),
        source_sku: clean_optional(record.source_sku.as_deref()),
        publisher: clean_text(&record.publisher),
        imprint: clean_optional(record.imprint.as_deref()),
        slug_scope: resolve_scope(record),
        work: NormalizedWork {
            title: normalized_work_title,
            subtitle: clean_optional(work.subtitle.as_deref()),
            original_title: clean_optional(work.original_title.as_deref()),
            original_language_code: clean_optional(work.original_language_code.as_deref())
                .map(|value| value.to_lowercase()),
            publication_state: clean_optional(work.publication_state.as_deref())
                .unwrap_or_else(|| "published".to_string()),
            subjects,
            extra: work.extra.clone(),
        },
        edition: NormalizedEdition {
            title: normalized_edition_title,
            subtitle: clean_optional(edition.subtitle.as_deref()),
            format: edition.format.as_deref().and_then(EditionFormat::parse),
            published_on: normalize_iso_date(edition.published_on.as_deref()),
            isbn_13: normalize_isbn13(edition.isbn_13.as_deref()),
            language_code: clean_optional(edition.language_code.as_deref())
                .map(|value| value.to_lowercase()),
            page_count: edition.page_count,
            dimensions: edition.dimensions.clone(),
            extra: edition.extra.clone(),
        },
        contributors: normalize_contributors(&record.contributors),
        cover: record.cover.as_ref().map(clean_cover),
        no_cover_reason: clean_optional(record.no_cover_reason.as_deref()),
        cover_fallback_reason: clean_optional(record.cover_fallback_reason.as_deref()),
        description: clean_optional(record.description.as_deref()),
        synopsis: clean_optional(record.synopsis.as_deref()),
        storefront_url: clean_optional(record.storefront_url.as_deref()),
        editorial_praise: record.editorial_praise.iter().map(clean_praise).collect(),
        review_links: record.review_links.iter().map(clean_review).collect(),
        series: normalize_series(&record.series),
        displayed_fields,
        field_sources,
        curation: record.curation.as_ref().map(clean_curation),
        missing_fields,
        work_slug,
        edition_slug,
        extra: record.extra.clone(),
    }
}

fn clean_cover(cover: &Cover) -> Cover {
    Cover {
        source_url: clean_optional(cover.source_url.as_deref()),
        provider: clean_optional(cover.provider.as_deref()),
        rights_basis: clean_optional(cover.rights_basis.as_deref()),
        attribution_text: clean_optional(cover.attribution_text.as_deref()),
        attribution_url: clean_optional(cover.attribution_url.as_deref()),
        cache_policy: clean_optional(cover.cache_policy.as_deref()),
        extra: cover.extra.clone(),
    }
}

fn clean_praise(praise: &EditorialPraise) -> EditorialPraise {
    EditorialPraise {
        quote: clean_text(&praise.quote),
        source: clean_text(&praise.source),
        source_uri: clean_optional(praise.source_uri.as_deref()),
        extra: praise.extra.clone(),
    }
}

fn clean_review(review: &ReviewLink) -> ReviewLink {
    ReviewLink {
        source: clean_text(&review.source),
        source_uri: clean_optional(review.source_uri.as_deref()),
        rights_basis: clean_optional(review.rights_basis.as_deref()),
        excerpt: clean_optional(review.excerpt.as_deref()),
        extra: review.extra.clone(),
    }
}

fn clean_curation(curation: &Curation) -> Curation {
    Curation {
        status: clean_text(&curation.status),
        notes: clean_optional(curation.notes.as_deref()),
        extra: curation.extra.clone(),
    }
}

// --- Title cleanup, ported from the G1 importer -------------------------

fn display_title(record: &Record, edition: bool) -> String {
    let raw = if edition {
        record.edition_title().trim()
    } else {
        record.work_title().trim()
    };
    let mut title = raw.to_string();
    let mut authors = record
        .contributors
        .iter()
        .filter(|contributor| contributor.role == "author")
        .map(|contributor| contributor.name.trim())
        .filter(|name| !name.is_empty() && !name.to_lowercase().starts_with("unknown"))
        .collect::<Vec<_>>();
    authors.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));
    for author in authors {
        for prefix in author_prefixes(author) {
            title = strip_title_prefix(&title, &prefix);
            title = strip_title_suffix(&title, &prefix);
        }
    }
    let trimmed = title.trim();
    if trimmed.is_empty() {
        raw.to_string()
    } else {
        trimmed.to_string()
    }
}

fn author_prefixes(name: &str) -> Vec<String> {
    let parts = name.split_whitespace().collect::<Vec<_>>();
    let mut prefixes = vec![name.to_string()];
    if parts.len() > 1 {
        prefixes.push(format!(
            "{}, {}",
            parts.last().expect("non-empty"),
            parts[..parts.len() - 1].join(" ")
        ));
    }
    prefixes
}

fn strip_title_prefix(title: &str, prefix: &str) -> String {
    let trimmed = title.trim_start();
    let lower = trimmed.to_lowercase();
    let prefix_lower = prefix.to_lowercase();
    if !lower.starts_with(&prefix_lower) {
        return title.to_string();
    }
    let rest = trimmed
        .chars()
        .skip(prefix.chars().count())
        .collect::<String>();
    let rest = rest.trim_start();
    if let Some(after_colon) = rest.strip_prefix(':') {
        after_colon.trim_start().to_string()
    } else {
        title.to_string()
    }
}

fn strip_title_suffix(title: &str, prefix: &str) -> String {
    let trimmed = title.trim_end();
    let lower = trimmed.to_lowercase();
    let needle = format!(" by {}", prefix.to_lowercase());
    if !lower.ends_with(&needle) {
        return title.to_string();
    }
    let keep = trimmed
        .chars()
        .count()
        .saturating_sub(needle.chars().count());
    trimmed
        .chars()
        .take(keep)
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        EditionFormat, IdentityKind, clean_text, edition_slug, normalize_contributors,
        normalize_isbn13, normalize_iso_date, normalize_record, normalize_series, select_identity,
        work_slug,
    };
    use crate::record::{Contributor, Edition, Record, SeriesMembership, Work};

    fn record() -> Record {
        Record {
            source_uri: "https://example.test/book/one".to_string(),
            source_product_id: "prod-one".to_string(),
            publisher: "Test Press".to_string(),
            work: Some(Work {
                title: "The Employees".to_string(),
                publication_state: Some("published".to_string()),
                ..Work::default()
            }),
            edition: Some(Edition {
                title: "The Employees".to_string(),
                format: Some("paperback".to_string()),
                published_on: Some("2021-05-11".to_string()),
                isbn_13: Some("978-1-56689-608-5".to_string()),
                ..Edition::default()
            }),
            contributors: vec![Contributor {
                name: "Olga Ravn".to_string(),
                role: "author".to_string(),
                ..Contributor::default()
            }],
            ..Record::default()
        }
    }

    #[test]
    fn cleans_whitespace_and_blank_values() {
        assert_eq!(
            clean_text("  A \n\t complex   sentence "),
            "A complex sentence"
        );
        assert_eq!(clean_text("\u{a0}"), "");
        assert_eq!(super::clean_optional(Some("   ")), None);
        assert_eq!(
            super::clean_optional(Some("  kept  ")).as_deref(),
            Some("kept")
        );
    }

    #[test]
    fn normalizes_isbn_and_iso_dates() {
        assert_eq!(
            normalize_isbn13(Some("978-1-56689-608-5")).as_deref(),
            Some("9781566896085")
        );
        assert_eq!(normalize_isbn13(Some("978-1-56689-608-4")), None);
        assert_eq!(
            normalize_iso_date(Some("2021-05-11T00:00:00Z")).as_deref(),
            Some("2021-05-11")
        );
        assert_eq!(normalize_iso_date(Some("2021-02-30")), None);
        assert_eq!(
            EditionFormat::parse(" Hardcover ").map(EditionFormat::as_str),
            Some("hardcover")
        );
        assert_eq!(EditionFormat::parse("bundle"), None);
    }

    #[test]
    fn dedupes_contributors_by_slug_and_role() {
        let contributors = vec![
            Contributor {
                name: "Olga  Ravn".to_string(),
                role: "author".to_string(),
                ..Contributor::default()
            },
            Contributor {
                name: "olga ravn".to_string(),
                role: "author".to_string(),
                ..Contributor::default()
            },
            Contributor {
                name: "Martin Aitken".to_string(),
                role: "translator".to_string(),
                ..Contributor::default()
            },
        ];
        let normalized = normalize_contributors(&contributors);
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].name, "Olga Ravn");
        assert_eq!(normalized[0].position, 1);
        assert_eq!(normalized[1].role, "translator");
        assert_eq!(normalized[1].position, 2);
    }

    #[test]
    fn dedupes_series_by_slug_and_keeps_first_position() {
        let series = vec![
            SeriesMembership {
                title: "Test Series".to_string(),
                slug: Some("test-series".to_string()),
                position: Some(1),
                ..SeriesMembership::default()
            },
            SeriesMembership {
                title: "Test Series".to_string(),
                slug: Some("test-series".to_string()),
                position: Some(9),
                ..SeriesMembership::default()
            },
            SeriesMembership {
                title: "Bad".to_string(),
                slug: None,
                ..SeriesMembership::default()
            },
        ];
        let normalized = normalize_series(&series);
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0].position, Some(1));
    }

    #[test]
    fn selects_isbn_then_product_then_uri() {
        let mut record = record();
        let identity = select_identity("test_press", &record);
        assert_eq!(identity.kind, IdentityKind::Isbn13);
        assert_eq!(identity.key, "9781566896085");

        record.edition.as_mut().expect("edition").isbn_13 = None;
        let identity = select_identity("test_press", &record);
        assert_eq!(identity.kind, IdentityKind::SourceProduct);
        assert_eq!(identity.key, "source:test_press:prod-one");

        record.source_product_id.clear();
        let identity = select_identity("test_press", &record);
        assert_eq!(identity.kind, IdentityKind::SourceUri);
        assert_eq!(
            identity.key,
            "source:test_press:https://example.test/book/one"
        );
    }

    #[test]
    fn derives_importer_compatible_slugs() {
        let record = record();
        assert_eq!(work_slug(&record), "test-press-the-employees");
        assert_eq!(
            edition_slug(&record),
            "test-press-the-employees-paperback-9781566896085"
        );

        let mut prefixed = record;
        prefixed.work = Some(Work {
            title: "Olga Ravn: The Employees".to_string(),
            publication_state: Some("published".to_string()),
            ..Work::default()
        });
        prefixed.edition = Some(Edition {
            title: "The Employees by Olga Ravn".to_string(),
            format: Some("ebook".to_string()),
            isbn_13: None,
            ..Edition::default()
        });
        assert_eq!(work_slug(&prefixed), "test-press-the-employees");
        assert_eq!(
            edition_slug(&prefixed),
            "test-press-the-employees-ebook-source-prod-one"
        );
    }

    #[test]
    fn normalizes_a_record_into_projection() {
        let normalized = normalize_record("test_press", &record());
        assert_eq!(normalized.edition.isbn_13.as_deref(), Some("9781566896085"));
        assert_eq!(
            normalized.edition.published_on.as_deref(),
            Some("2021-05-11")
        );
        assert_eq!(normalized.contributors.len(), 1);
        let projection = normalized.projection();
        assert!(projection.get("identity").is_some());
        assert_eq!(
            projection["identity"]["key"],
            serde_json::json!("9781566896085")
        );
    }
}
