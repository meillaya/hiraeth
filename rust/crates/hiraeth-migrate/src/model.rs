//! In-memory canonical snapshot used by verification.
//!
//! Both Postgres and SQLite are loaded into these structs. The projections in
//! `projection.rs` then serialize the same fields in the same order from either
//! origin, which is what makes their SHA-256 hashes comparable.

use crate::convert::Id;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct PublisherRow {
    pub id: Id,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImprintRow {
    pub id: Id,
    pub publisher_id: Id,
    pub slug: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkRow {
    pub id: Id,
    pub slug: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub original_title: Option<String>,
    pub original_language_code: Option<String>,
    pub publication_state: String,
    pub description: Option<String>,
    pub storefront_url: Option<String>,
    pub subjects: Value,
    pub praise: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditionRow {
    pub id: Id,
    pub work_id: Id,
    pub publisher_id: Id,
    pub imprint_id: Option<Id>,
    pub slug: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub format: Option<String>,
    pub language_code: Option<String>,
    pub published_on: Option<i64>,
    pub page_count: Option<i64>,
    pub height_mm: Option<i64>,
    pub width_mm: Option<i64>,
    pub depth_mm: Option<i64>,
    pub review_links: Value,
    pub missing_fields: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContributorRow {
    pub id: Id,
    pub slug: String,
    pub display_name: String,
    pub sort_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContributionRow {
    pub work_id: Id,
    pub edition_id: Id,
    pub contributor_id: Id,
    pub role: String,
    pub position: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeriesRow {
    pub id: Id,
    pub slug: String,
    pub title: String,
    pub publisher_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeriesMembershipRow {
    pub series_id: Id,
    pub work_id: Id,
    pub position: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentifierRow {
    pub edition_id: Id,
    pub identifier_type: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceRecordRow {
    pub id: Id,
    pub provider: String,
    pub source_type: String,
    pub source_uri: Option<String>,
    pub source_identity: Option<String>,
    pub license_note: Option<String>,
    pub imported_at: i64,
    pub edition_id: Option<Id>,
    /// SHA-256 of the canonical JSON for the raw provenance payload.
    pub raw_hash: String,
    pub raw_bytes: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CoverAssetRow {
    pub id: Id,
    pub edition_id: Id,
    pub source_url: Option<String>,
    pub public_url: Option<String>,
    pub thumbnail_url: Option<String>,
    pub rights_basis: Option<String>,
    pub cache_policy: Option<String>,
    pub takedown_state: String,
    pub cached_path: Option<String>,
    pub variants: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverAssignmentRow {
    pub edition_id: Id,
    pub cover_asset_id: Id,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicWorkRow {
    pub work_id: Id,
    pub slug: String,
    pub is_book: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextRow {
    pub hash_hex: String,
    pub body: String,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub label: String,
    pub publishers: Vec<PublisherRow>,
    pub imprints: Vec<ImprintRow>,
    pub works: Vec<WorkRow>,
    pub editions: Vec<EditionRow>,
    pub contributors: Vec<ContributorRow>,
    pub contributions: Vec<ContributionRow>,
    pub series: Vec<SeriesRow>,
    pub series_memberships: Vec<SeriesMembershipRow>,
    pub identifiers: Vec<IdentifierRow>,
    pub source_records: Vec<SourceRecordRow>,
    pub cover_assets: Vec<CoverAssetRow>,
    pub cover_assignments: Vec<CoverAssignmentRow>,
    pub public_works: Vec<PublicWorkRow>,
    pub texts: Vec<TextRow>,
}

impl Snapshot {
    pub fn text_map(&self) -> HashMap<String, &str> {
        self.texts
            .iter()
            .map(|text| (text.hash_hex.clone(), text.body.as_str()))
            .collect()
    }

    pub fn index(&self) -> Index<'_> {
        Index::new(self)
    }
}

pub struct Index<'a> {
    pub editions_by_work: HashMap<Id, Vec<&'a EditionRow>>,
    pub contributions_by_edition: HashMap<Id, Vec<&'a ContributionRow>>,
    pub contributors_by_id: HashMap<Id, &'a ContributorRow>,
    pub publishers_by_id: HashMap<Id, &'a PublisherRow>,
    pub imprint_names: HashMap<Id, &'a str>,
    pub identifiers_by_edition: HashMap<Id, Vec<&'a IdentifierRow>>,
    pub source_by_edition: HashMap<Id, &'a SourceRecordRow>,
    pub covers_by_edition: HashMap<Id, Vec<&'a CoverAssetRow>>,
    pub series_by_id: HashMap<Id, &'a SeriesRow>,
    pub memberships_by_work: HashMap<Id, Vec<&'a SeriesMembershipRow>>,
    pub public_by_work: HashMap<Id, &'a PublicWorkRow>,
}

impl<'a> Index<'a> {
    fn new(snapshot: &'a Snapshot) -> Self {
        let mut editions_by_work: HashMap<Id, Vec<&EditionRow>> = HashMap::new();
        for edition in &snapshot.editions {
            editions_by_work
                .entry(edition.work_id)
                .or_default()
                .push(edition);
        }
        let mut contributions_by_edition: HashMap<Id, Vec<&ContributionRow>> = HashMap::new();
        for contribution in &snapshot.contributions {
            contributions_by_edition
                .entry(contribution.edition_id)
                .or_default()
                .push(contribution);
        }
        let contributors_by_id = snapshot
            .contributors
            .iter()
            .map(|contributor| (contributor.id, contributor))
            .collect();
        let publishers_by_id = snapshot
            .publishers
            .iter()
            .map(|publisher| (publisher.id, publisher))
            .collect();
        let imprint_names = snapshot
            .imprints
            .iter()
            .map(|imprint| (imprint.id, imprint.name.as_str()))
            .collect();
        let mut identifiers_by_edition: HashMap<Id, Vec<&IdentifierRow>> = HashMap::new();
        for identifier in &snapshot.identifiers {
            identifiers_by_edition
                .entry(identifier.edition_id)
                .or_default()
                .push(identifier);
        }
        let mut source_by_edition: HashMap<Id, &'a SourceRecordRow> = HashMap::new();
        for source in &snapshot.source_records {
            let Some(edition_id) = source.edition_id else {
                continue;
            };
            if let Some(existing) = source_by_edition.get(&edition_id)
                && (existing.imported_at, existing.id) <= (source.imported_at, source.id)
            {
                continue;
            }
            source_by_edition.insert(edition_id, source);
        }
        let mut covers_by_edition: HashMap<Id, Vec<&CoverAssetRow>> = HashMap::new();
        for cover in &snapshot.cover_assets {
            covers_by_edition
                .entry(cover.edition_id)
                .or_default()
                .push(cover);
        }
        for covers in covers_by_edition.values_mut() {
            covers.sort_by_key(|cover| cover.id);
        }
        let series_by_id = snapshot
            .series
            .iter()
            .map(|series| (series.id, series))
            .collect();
        let mut memberships_by_work: HashMap<Id, Vec<&SeriesMembershipRow>> = HashMap::new();
        for membership in &snapshot.series_memberships {
            memberships_by_work
                .entry(membership.work_id)
                .or_default()
                .push(membership);
        }
        let public_by_work = snapshot
            .public_works
            .iter()
            .map(|work| (work.work_id, work))
            .collect();
        Self {
            editions_by_work,
            contributions_by_edition,
            contributors_by_id,
            publishers_by_id,
            imprint_names,
            identifiers_by_edition,
            source_by_edition,
            covers_by_edition,
            series_by_id,
            memberships_by_work,
            public_by_work,
        }
    }

    /// Editions in the exact order `hiraeth-server` uses for book payloads.
    pub fn sorted_editions(&self, work_id: &Id) -> Vec<&'a EditionRow> {
        let mut editions = self
            .editions_by_work
            .get(work_id)
            .cloned()
            .unwrap_or_default();
        editions.sort_by(|left, right| {
            (
                crate::convert::format_rank(left.format.as_deref()),
                crate::convert::date_order(left.published_on),
                left.slug.clone(),
            )
                .cmp(&(
                    crate::convert::format_rank(right.format.as_deref()),
                    crate::convert::date_order(right.published_on),
                    right.slug.clone(),
                ))
        });
        editions
    }

    /// Contributors in `ORDER BY ct.position, c.sort_name` order with a stable
    /// UUID tiebreak (the production query has no observed ties).
    pub fn sorted_contributions(&self, edition_id: &Id) -> Vec<&'a ContributionRow> {
        let mut contributions = self
            .contributions_by_edition
            .get(edition_id)
            .cloned()
            .unwrap_or_default();
        contributions.sort_by(|left, right| {
            (
                left.position,
                self.contributors_by_id
                    .get(&left.contributor_id)
                    .map(|contributor| contributor.sort_name.as_str())
                    .unwrap_or(""),
                left.contributor_id,
            )
                .cmp(&(
                    right.position,
                    self.contributors_by_id
                        .get(&right.contributor_id)
                        .map(|contributor| contributor.sort_name.as_str())
                        .unwrap_or(""),
                    right.contributor_id,
                ))
        });
        contributions
    }

    pub fn sorted_identifiers(&self, edition_id: &Id) -> Vec<&'a IdentifierRow> {
        let mut identifiers = self
            .identifiers_by_edition
            .get(edition_id)
            .cloned()
            .unwrap_or_default();
        identifiers.sort_by(|left, right| left.value.cmp(&right.value));
        identifiers
    }

    pub fn sorted_series(&self, work_id: &Id) -> Vec<&'a SeriesRow> {
        let mut series: Vec<&SeriesRow> = self
            .memberships_by_work
            .get(work_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|membership| self.series_by_id.get(&membership.series_id).copied())
            .collect();
        series.sort_by(|left, right| {
            (left.title.to_lowercase(), left.slug.clone())
                .cmp(&(right.title.to_lowercase(), right.slug.clone()))
        });
        series
    }
}
