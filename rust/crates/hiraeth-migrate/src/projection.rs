//! Canonical JSON projections for verification.
//!
//! The book projection intentionally mirrors `hiraeth-server`'s `load_book`
//! wire shape, including its legacy edition/date ordering. That lets the
//! verifier compare the API-visible payload for every work without starting a
//! server: the same canonical inputs must produce the same hash on both sides.

use crate::convert::{
    self, Id, format_epoch_days, format_label, format_rank, format_timestamp,
    work_slug_from_edition,
};
use crate::model::{EditionRow, Index, WorkRow};
use serde_json::{Map, Value, json};

pub fn work_projection(work: &WorkRow) -> Value {
    json!({
        "id": convert::id_text(&work.id),
        "slug": work.slug,
        "title": work.title,
        "subtitle": work.subtitle,
        "original_title": work.original_title,
        "original_language_code": work.original_language_code,
        "publication_state": work.publication_state,
        "description": work.description,
        "storefront_url": work.storefront_url,
        "subjects": work.subjects,
        "praise": work.praise,
    })
}

pub fn edition_projection(edition: &EditionRow) -> Value {
    json!({
        "id": convert::id_text(&edition.id),
        "work_id": convert::id_text(&edition.work_id),
        "publisher_id": convert::id_text(&edition.publisher_id),
        "imprint_id": edition.imprint_id.as_ref().map(convert::id_text),
        "slug": edition.slug,
        "title": edition.title,
        "subtitle": edition.subtitle,
        "format": edition.format,
        "language_code": edition.language_code,
        "published_on": edition.published_on.and_then(format_epoch_days),
        "page_count": edition.page_count,
        "height_mm": edition.height_mm,
        "width_mm": edition.width_mm,
        "depth_mm": edition.depth_mm,
        "review_links": edition.review_links,
        "missing_fields": edition.missing_fields,
    })
}

pub fn book_projection(work: &WorkRow, index: &Index<'_>) -> Value {
    let editions = index.sorted_editions(&work.id);
    let public = index.public_by_work.get(&work.id);
    let primary = editions.first().copied();
    let latest = editions
        .iter()
        .filter_map(|edition| edition.published_on)
        .max();
    let mut identifiers: Vec<String> = editions
        .iter()
        .flat_map(|edition| isbn_identifiers(index, &edition.id))
        .collect();
    identifiers.sort();
    identifiers.dedup();
    let isbn = editions
        .iter()
        .flat_map(|edition| isbn_identifiers(index, &edition.id))
        .next();
    let derived_slug = primary
        .map(|edition| work_slug_from_edition(&edition.slug))
        .unwrap_or_default();
    let public_slug = public.map(|row| row.slug.clone()).unwrap_or_default();
    let book_slug = if !public_slug.trim().is_empty() {
        public_slug
    } else if derived_slug.is_empty() {
        work.slug.clone()
    } else {
        derived_slug
    };

    let series = index.sorted_series(&work.id);
    let series_slug = series.first().map(|row| row.slug.clone());
    let series_titles: Vec<String> = series.iter().map(|row| row.title.clone()).collect();

    let mut sources = Vec::new();
    let mut primary_source = None;
    for edition in &editions {
        if let Some(source) = index.source_by_edition.get(&edition.id) {
            sources.push(source_json(source));
            if primary_source.is_none() {
                primary_source = Some(source_json(source));
            }
        }
    }
    if let Some(primary) = primary {
        primary_source = index
            .source_by_edition
            .get(&primary.id)
            .map(|source| source_json(source));
    }

    let work_contributors = book_contributors(&editions, index);
    let author = if work_contributors.is_empty() {
        None
    } else {
        let mut names: Vec<&str> = Vec::new();
        for (contributor, _) in &work_contributors {
            if !names.contains(&contributor.display_name.as_str()) {
                names.push(&contributor.display_name);
            }
        }
        Some(names.join(", "))
    };
    let authors: Vec<Value> = work_contributors
        .iter()
        .filter(|(_, contribution)| contribution.role == "author")
        .map(|(contributor, contribution)| contributor_json(contributor, contribution))
        .collect();
    let translators: Vec<Value> = work_contributors
        .iter()
        .filter(|(_, contribution)| contribution.role == "translator")
        .map(|(contributor, contribution)| contributor_json(contributor, contribution))
        .collect();
    let mut by_role = Map::new();
    for (contributor, contribution) in &work_contributors {
        by_role
            .entry(contribution.role.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("array")
            .push(contributor_json(contributor, contribution));
    }
    let contributor_names = {
        let mut names: Vec<&str> = Vec::new();
        for (contributor, _) in &work_contributors {
            if !names.contains(&contributor.display_name.as_str()) {
                names.push(&contributor.display_name);
            }
        }
        names
    };

    let formats: Vec<Value> = editions
        .iter()
        .map(|edition| format_json(edition, index))
        .collect();
    let review_links = editions
        .iter()
        .map(|edition| edition.review_links.clone())
        .find(|value| value.as_array().is_some_and(|items| !items.is_empty()))
        .unwrap_or_else(|| json!([]));
    let mut missing = Map::new();
    for edition in &editions {
        if let Some(map) = edition.missing_fields.as_object() {
            for (key, value) in map {
                missing.insert(key.clone(), value.clone());
            }
        }
    }

    let published_on = latest.and_then(format_epoch_days);
    let year = published_on
        .as_deref()
        .and_then(|value| value.get(..4))
        .and_then(|value| value.parse::<i64>().ok());
    let (publisher, publisher_slug) = primary
        .and_then(|edition| index.publishers_by_id.get(&edition.publisher_id).copied())
        .map(|publisher| (publisher.name.clone(), publisher.slug.clone()))
        .unwrap_or((String::new(), String::new()));

    json!({
        "id": convert::id_text(&work.id),
        "slug": book_slug,
        "title": work.title,
        "subtitle": work.subtitle,
        "publisher": publisher,
        "publisher_slug": publisher_slug,
        "author": author,
        "description": work.description,
        "original_title": work.original_title,
        "original_language_code": work.original_language_code,
        "published_on": published_on,
        "year": year,
        "isbn": isbn,
        "storefront_url": work.storefront_url,
        "subjects": work.subjects,
        "praise": work.praise,
        "review_links": review_links,
        "missing_fields": Value::Object(missing),
        "series_titles": series_titles,
        "series_slug": series_slug,
        "identifiers": identifiers,
        "formats": formats,
        "authors": authors,
        "translators": translators,
        "contributors_by_role": Value::Object(by_role),
        "contributor_names": contributor_names,
        "cover": cover_json(&editions, index),
        "source": primary_source,
        "sources": sources,
    })
}

/// Contributor order as consumed by the book payload: editions in server order,
/// then contributions ordered by position and sort name.
pub fn contributor_order(work: &WorkRow, index: &Index<'_>) -> Vec<Value> {
    let mut rows = Vec::new();
    for edition in index.sorted_editions(&work.id) {
        for contribution in index.sorted_contributions(&edition.id) {
            let Some(contributor) = index.contributors_by_id.get(&contribution.contributor_id)
            else {
                continue;
            };
            rows.push(json!({
                "edition_id": convert::id_text(&edition.id),
                "contributor_id": convert::id_text(&contributor.id),
                "slug": contributor.slug,
                "role": contribution.role,
                "position": contribution.position,
            }));
        }
    }
    rows
}

fn book_contributors<'a>(
    editions: &[&'a EditionRow],
    index: &'a Index<'a>,
) -> Vec<(
    &'a crate::model::ContributorRow,
    &'a crate::model::ContributionRow,
)> {
    let mut seen = std::collections::HashSet::new();
    let mut contributors = Vec::new();
    for edition in editions {
        for contribution in index.sorted_contributions(&edition.id) {
            if !seen.insert((contribution.contributor_id, contribution.role.clone())) {
                continue;
            }
            if let Some(contributor) = index.contributors_by_id.get(&contribution.contributor_id) {
                contributors.push((*contributor, contribution));
            }
        }
    }
    contributors
}

fn isbn_identifiers(index: &Index<'_>, edition_id: &Id) -> Vec<String> {
    index
        .sorted_identifiers(edition_id)
        .into_iter()
        .filter(|identifier| identifier.identifier_type == "isbn_13")
        .map(|identifier| identifier.value.clone())
        .collect()
}

fn contributor_json(
    contributor: &crate::model::ContributorRow,
    contribution: &crate::model::ContributionRow,
) -> Value {
    json!({
        "id": convert::id_text(&contributor.id),
        "name": contributor.display_name,
        "slug": contributor.slug,
        "role": contribution.role,
        "position": contribution.position,
    })
}

fn source_json(source: &crate::model::SourceRecordRow) -> Value {
    json!({
        "provider": source.provider,
        "source_type": source.source_type,
        "source_uri": source.source_uri,
        "source_identity": source.source_identity,
        "license_note": source.license_note,
        "imported_at": format_timestamp(source.imported_at),
    })
}

fn format_json(edition: &EditionRow, index: &Index<'_>) -> Value {
    let dimensions = if edition.height_mm.is_none()
        && edition.width_mm.is_none()
        && edition.depth_mm.is_none()
    {
        Value::Null
    } else {
        json!({
            "height_mm": edition.height_mm,
            "width_mm": edition.width_mm,
            "depth_mm": edition.depth_mm,
        })
    };
    let identifiers = isbn_identifiers(index, &edition.id);
    let source_identity = if identifiers.is_empty() {
        index
            .source_by_edition
            .get(&edition.id)
            .and_then(|source| source.source_identity.clone())
            .or_else(|| Some(edition.slug.clone()))
    } else {
        None
    };
    json!({
        "edition_slug": edition.slug,
        "format": edition.format,
        "format_label": format_label(edition.format.as_deref()),
        "source_identity": source_identity,
        "published_on": edition.published_on.and_then(format_epoch_days),
        "language_code": edition.language_code,
        "page_count": edition.page_count,
        "dimensions": dimensions,
        "identifiers": identifiers,
    })
}

fn cover_json(editions: &[&EditionRow], index: &Index<'_>) -> Value {
    for edition in editions {
        let Some(covers) = index.covers_by_edition.get(&edition.id) else {
            continue;
        };
        // Server: select ... WHERE edition_id = ? AND takedown_state = 'visible'
        // ORDER BY id LIMIT 1, then require a renderable URL.
        let Some(asset) = covers
            .iter()
            .find(|cover| cover.takedown_state == "visible")
        else {
            continue;
        };
        let public_url = asset
            .public_url
            .clone()
            .filter(|url| url.starts_with("/covers/cache/"))
            .or_else(|| asset.cached_path.as_deref().map(cache_url));
        let Some(public_url) = public_url else {
            continue;
        };
        return json!({
            "public_url": public_url,
            "thumbnail_url": Value::Null,
            "responsive_variants": asset.variants,
        });
    }
    Value::Null
}

fn cache_url(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/covers/cache/{path}")
    }
}

/// Used by the verify report to show which edition won the primary slot.
pub fn primary_edition_slug(work: &WorkRow, index: &Index<'_>) -> Option<String> {
    index
        .sorted_editions(&work.id)
        .first()
        .map(|edition| edition.slug.clone())
}

pub fn book_format_rank(format: Option<&str>) -> i32 {
    format_rank(format)
}
