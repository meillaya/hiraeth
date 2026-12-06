//! Verify a migrated SQLite database against the live Postgres catalogue.

use crate::convert::{canonical_bytes, canonical_hash, id_text, sha256_hex};
use crate::model::Snapshot;
use crate::projection;
use crate::source;
use anyhow::{Context, Result};
use postgres::{Client, NoTls};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct VerifyConfig {
    pub postgres_url: String,
    pub db_path: PathBuf,
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub command: &'static str,
    pub ok: bool,
    pub postgres_host: String,
    pub db: String,
    pub elapsed_ms: u128,
    pub tables: Vec<TableCheck>,
    pub uuid_sets: Vec<SetCheck>,
    pub slug_sets: Vec<SetCheck>,
    pub projections: Vec<ProjectionCheck>,
    pub api_books: ProjectionCheck,
    pub contributor_order: ProjectionCheck,
    pub cover_assignments: SetCheck,
    pub source_records: ProjectionCheck,
    pub texts: ProjectionCheck,
    pub notes: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct TableCheck {
    pub table: &'static str,
    pub postgres: i64,
    pub sqlite: i64,
    pub ok: bool,
}

#[derive(Debug, Serialize)]
pub struct SetCheck {
    pub name: &'static str,
    pub postgres: usize,
    pub sqlite: usize,
    pub ok: bool,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ProjectionCheck {
    pub name: &'static str,
    pub postgres: usize,
    pub sqlite: usize,
    pub postgres_sha256: String,
    pub sqlite_sha256: String,
    pub ok: bool,
    pub mismatches: Vec<String>,
}

pub fn run(config: &VerifyConfig) -> Result<VerifyReport> {
    let started = Instant::now();
    let mut client = Client::connect(&config.postgres_url, NoTls).with_context(|| {
        format!(
            "connect to Postgres {}",
            crate::migrate::redact_url(&config.postgres_url)
        )
    })?;
    let connection = Connection::open_with_flags(
        &config.db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("open SQLite database {}", config.db_path.display()))?;

    let postgres = source::load_postgres(&mut client)?;
    let sqlite = source::load_sqlite(&connection)?;
    compare_snapshots(
        postgres,
        sqlite,
        crate::migrate::redact_url(&config.postgres_url),
        config.db_path.display().to_string(),
        started.elapsed().as_millis(),
    )
}

pub(crate) fn compare_snapshots(
    postgres: Snapshot,
    sqlite: Snapshot,
    postgres_host: String,
    db: String,
    elapsed_ms: u128,
) -> Result<VerifyReport> {
    let postgres_index = postgres.index();
    let sqlite_index = sqlite.index();

    let mut tables = Vec::new();
    for table in [
        "publishers",
        "imprints",
        "works",
        "editions",
        "contributors",
        "contributions",
        "series",
        "series_memberships",
        "identifiers",
        "source_records",
        "cover_assets",
        "cover_assignments",
    ] {
        let pg_count = snapshot_count(&postgres, table);
        let sq_count = snapshot_count(&sqlite, table);
        tables.push(TableCheck {
            table,
            postgres: pg_count,
            sqlite: sq_count,
            ok: pg_count == sq_count,
        });
    }
    tables.push(TableCheck {
        table: "texts",
        postgres: postgres.texts.len() as i64,
        sqlite: sqlite.texts.len() as i64,
        ok: postgres.texts.len() == sqlite.texts.len(),
    });
    tables.push(TableCheck {
        table: "public_works",
        postgres: postgres.public_works.len() as i64,
        sqlite: sqlite.public_works.len() as i64,
        ok: postgres.public_works.len() == sqlite.public_works.len(),
    });

    let uuid_sets = vec![
        compare_uuid_set("publishers", &postgres, &sqlite, |snapshot| {
            &snapshot.publishers
        })?,
        compare_uuid_set("imprints", &postgres, &sqlite, |snapshot| {
            &snapshot.imprints
        })?,
        compare_uuid_set("works", &postgres, &sqlite, |snapshot| &snapshot.works)?,
        compare_uuid_set("editions", &postgres, &sqlite, |snapshot| {
            &snapshot.editions
        })?,
        compare_uuid_set("contributors", &postgres, &sqlite, |snapshot| {
            &snapshot.contributors
        })?,
        compare_uuid_set("series", &postgres, &sqlite, |snapshot| &snapshot.series)?,
        compare_uuid_set("source_records", &postgres, &sqlite, |snapshot| {
            &snapshot.source_records
        })?,
        compare_uuid_set("cover_assets", &postgres, &sqlite, |snapshot| {
            &snapshot.cover_assets
        })?,
    ];

    let slug_sets = vec![
        compare_slug_set("publisher slugs", &postgres, &sqlite, |snapshot| {
            snapshot
                .publishers
                .iter()
                .map(|row| row.slug.clone())
                .collect()
        }),
        compare_slug_set("imprint slugs", &postgres, &sqlite, |snapshot| {
            snapshot
                .imprints
                .iter()
                .map(|row| format!("{}/{}", id_text(&row.publisher_id), row.slug))
                .collect()
        }),
        compare_slug_set("work slugs", &postgres, &sqlite, |snapshot| {
            snapshot.works.iter().map(|row| row.slug.clone()).collect()
        }),
        compare_slug_set("edition slugs", &postgres, &sqlite, |snapshot| {
            snapshot
                .editions
                .iter()
                .map(|row| row.slug.clone())
                .collect()
        }),
        compare_slug_set("contributor slugs", &postgres, &sqlite, |snapshot| {
            snapshot
                .contributors
                .iter()
                .map(|row| row.slug.clone())
                .collect()
        }),
        compare_slug_set("series slugs", &postgres, &sqlite, |snapshot| {
            snapshot.series.iter().map(|row| row.slug.clone()).collect()
        }),
        compare_slug_set("public route slugs", &postgres, &sqlite, |snapshot| {
            snapshot
                .public_works
                .iter()
                .map(|row| row.slug.clone())
                .collect()
        }),
        compare_slug_set(
            "public route is_book flags",
            &postgres,
            &sqlite,
            |snapshot| {
                snapshot
                    .public_works
                    .iter()
                    .map(|row| format!("{}:{}", id_text(&row.work_id), row.is_book))
                    .collect()
            },
        ),
    ];

    let projections = vec![
        compare_projection(
            "publishers",
            postgres
                .publishers
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "slug": row.slug,
                            "name": row.name,
                        }),
                    )
                })
                .collect(),
            sqlite
                .publishers
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "slug": row.slug,
                            "name": row.name,
                        }),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "imprints",
            postgres
                .imprints
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "publisher_id": id_text(&row.publisher_id),
                            "slug": row.slug,
                            "name": row.name,
                        }),
                    )
                })
                .collect(),
            sqlite
                .imprints
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "publisher_id": id_text(&row.publisher_id),
                            "slug": row.slug,
                            "name": row.name,
                        }),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "contributors",
            postgres
                .contributors
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "slug": row.slug,
                            "display_name": row.display_name,
                            "sort_name": row.sort_name,
                        }),
                    )
                })
                .collect(),
            sqlite
                .contributors
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "slug": row.slug,
                            "display_name": row.display_name,
                            "sort_name": row.sort_name,
                        }),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "contributions",
            postgres
                .contributions
                .iter()
                .map(|row| {
                    (
                        format!(
                            "{}:{}:{}:{}",
                            id_text(&row.work_id),
                            id_text(&row.edition_id),
                            id_text(&row.contributor_id),
                            row.role
                        ),
                        json!({ "position": row.position }),
                    )
                })
                .collect(),
            sqlite
                .contributions
                .iter()
                .map(|row| {
                    (
                        format!(
                            "{}:{}:{}:{}",
                            id_text(&row.work_id),
                            id_text(&row.edition_id),
                            id_text(&row.contributor_id),
                            row.role
                        ),
                        json!({ "position": row.position }),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "series",
            postgres
                .series
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "slug": row.slug,
                            "title": row.title,
                            "publisher_id": row.publisher_id.as_ref().map(id_text),
                        }),
                    )
                })
                .collect(),
            sqlite
                .series
                .iter()
                .map(|row| {
                    (
                        id_text(&row.id),
                        json!({
                            "slug": row.slug,
                            "title": row.title,
                            "publisher_id": row.publisher_id.as_ref().map(id_text),
                        }),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "series_memberships",
            postgres
                .series_memberships
                .iter()
                .map(|row| {
                    (
                        format!("{}:{}", id_text(&row.series_id), id_text(&row.work_id)),
                        json!({ "position": row.position }),
                    )
                })
                .collect(),
            sqlite
                .series_memberships
                .iter()
                .map(|row| {
                    (
                        format!("{}:{}", id_text(&row.series_id), id_text(&row.work_id)),
                        json!({ "position": row.position }),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "identifiers",
            postgres
                .identifiers
                .iter()
                .map(|row| {
                    (
                        format!(
                            "{}:{}:{}",
                            id_text(&row.edition_id),
                            row.identifier_type,
                            row.value
                        ),
                        Value::Bool(true),
                    )
                })
                .collect(),
            sqlite
                .identifiers
                .iter()
                .map(|row| {
                    (
                        format!(
                            "{}:{}:{}",
                            id_text(&row.edition_id),
                            row.identifier_type,
                            row.value
                        ),
                        Value::Bool(true),
                    )
                })
                .collect(),
        ),
        compare_projection(
            "cover_assets",
            postgres
                .cover_assets
                .iter()
                .map(|row| (id_text(&row.id), cover_asset_projection(row)))
                .collect(),
            sqlite
                .cover_assets
                .iter()
                .map(|row| (id_text(&row.id), cover_asset_projection(row)))
                .collect(),
        ),
        compare_projection(
            "works",
            postgres
                .works
                .iter()
                .map(|row| (id_text(&row.id), projection::work_projection(row)))
                .collect(),
            sqlite
                .works
                .iter()
                .map(|row| (id_text(&row.id), projection::work_projection(row)))
                .collect(),
        ),
        compare_projection(
            "editions",
            postgres
                .editions
                .iter()
                .map(|row| (id_text(&row.id), projection::edition_projection(row)))
                .collect(),
            sqlite
                .editions
                .iter()
                .map(|row| (id_text(&row.id), projection::edition_projection(row)))
                .collect(),
        ),
    ];

    let api_books = compare_projection(
        "api_book_payloads",
        postgres
            .works
            .iter()
            .map(|row| {
                (
                    id_text(&row.id),
                    projection::book_projection(row, &postgres_index),
                )
            })
            .collect(),
        sqlite
            .works
            .iter()
            .map(|row| {
                (
                    id_text(&row.id),
                    projection::book_projection(row, &sqlite_index),
                )
            })
            .collect(),
    );

    let contributor_order = compare_projection(
        "contributor_order_per_work",
        postgres
            .works
            .iter()
            .map(|row| {
                (
                    id_text(&row.id),
                    Value::Array(projection::contributor_order(row, &postgres_index)),
                )
            })
            .collect(),
        sqlite
            .works
            .iter()
            .map(|row| {
                (
                    id_text(&row.id),
                    Value::Array(projection::contributor_order(row, &sqlite_index)),
                )
            })
            .collect(),
    );

    let cover_assignments = compare_string_set(
        "cover_assignments",
        postgres
            .cover_assignments
            .iter()
            .map(|row| {
                format!(
                    "{}:{}",
                    id_text(&row.edition_id),
                    id_text(&row.cover_asset_id)
                )
            })
            .collect(),
        sqlite
            .cover_assignments
            .iter()
            .map(|row| {
                format!(
                    "{}:{}",
                    id_text(&row.edition_id),
                    id_text(&row.cover_asset_id)
                )
            })
            .collect(),
    );

    let source_records = compare_projection(
        "source_record_provenance",
        postgres
            .source_records
            .iter()
            .map(|row| {
                (
                    id_text(&row.id),
                    json!({
                        "provider": row.provider,
                        "source_type": row.source_type,
                        "source_uri": row.source_uri,
                        "source_identity": row.source_identity,
                        "license_note": row.license_note,
                        "imported_at": row.imported_at,
                        "edition_id": row.edition_id.as_ref().map(id_text),
                        "raw_sha256": row.raw_hash,
                        "raw_bytes": row.raw_bytes,
                    }),
                )
            })
            .collect(),
        sqlite
            .source_records
            .iter()
            .map(|row| {
                (
                    id_text(&row.id),
                    json!({
                        "provider": row.provider,
                        "source_type": row.source_type,
                        "source_uri": row.source_uri,
                        "source_identity": row.source_identity,
                        "license_note": row.license_note,
                        "imported_at": row.imported_at,
                        "edition_id": row.edition_id.as_ref().map(id_text),
                        "raw_sha256": row.raw_hash,
                        "raw_bytes": row.raw_bytes,
                    }),
                )
            })
            .collect(),
    );

    let texts = compare_projection(
        "description_texts",
        postgres
            .texts
            .iter()
            .map(|row| (row.hash_hex.clone(), Value::String(row.body.clone())))
            .collect(),
        sqlite
            .texts
            .iter()
            .map(|row| (row.hash_hex.clone(), Value::String(row.body.clone())))
            .collect(),
    );

    let all_values = tables.iter().all(|check| check.ok)
        && uuid_sets.iter().all(|check| check.ok)
        && slug_sets.iter().all(|check| check.ok)
        && projections.iter().all(|check| check.ok)
        && api_books.ok
        && contributor_order.ok
        && cover_assignments.ok
        && source_records.ok
        && texts.ok;

    Ok(VerifyReport {
        command: "verify",
        ok: all_values,
        postgres_host,
        db,
        elapsed_ms,
        tables,
        uuid_sets,
        slug_sets,
        projections,
        api_books,
        contributor_order,
        cover_assignments,
        source_records,
        texts,
        notes: vec![
            "catalog_public_works is not migrated (derived read model); its slug/is_book values are only used as the expected public route contract.",
            "identifiers.id and contributions.id are Postgres UUIDs that the v4 store schema does not carry (INTEGER/composite keys); edition/value and contributor order are preserved exactly.",
            "series_memberships.label, publishers.description, cover_assets.provider/attribution_*/cached_at, and source_records.file_checksum/import_run_id have no v4 store column and are intentionally dropped.",
            "review_links and missing_fields are reconstructed from source_records.raw_payload because the canonical Postgres editions table has no such columns.",
            "cover_assets carries one edition_id in the v4 store schema; the full asset->edition relation is preserved in cover_assignments (there is no cached cover path in the current catalogue, so every API cover payload is null).",
            "work_search is rebuilt from canonical rows and is not compared with Postgres.",
            "import_runs, Oban, audit, and public projection state tables are not migrated.",
        ],
    })
}

fn cover_asset_projection(row: &crate::model::CoverAssetRow) -> Value {
    json!({
        "edition_id": id_text(&row.edition_id),
        "source_url": row.source_url,
        "public_url": row.public_url,
        "thumbnail_url": row.thumbnail_url,
        "rights_basis": row.rights_basis,
        "cache_policy": row.cache_policy,
        "takedown_state": row.takedown_state,
        "cached_path": row.cached_path,
        "variants": row.variants,
    })
}

fn snapshot_count(snapshot: &Snapshot, table: &str) -> i64 {
    let len = match table {
        "publishers" => snapshot.publishers.len(),
        "imprints" => snapshot.imprints.len(),
        "works" => snapshot.works.len(),
        "editions" => snapshot.editions.len(),
        "contributors" => snapshot.contributors.len(),
        "contributions" => snapshot.contributions.len(),
        "series" => snapshot.series.len(),
        "series_memberships" => snapshot.series_memberships.len(),
        "identifiers" => snapshot.identifiers.len(),
        "source_records" => snapshot.source_records.len(),
        "cover_assets" => snapshot.cover_assets.len(),
        "cover_assignments" => snapshot.cover_assignments.len(),
        other => unreachable!("unknown table {other}"),
    };
    len as i64
}

fn compare_uuid_set<T>(
    name: &'static str,
    postgres: &Snapshot,
    sqlite: &Snapshot,
    select: impl Fn(&Snapshot) -> &Vec<T>,
) -> Result<SetCheck>
where
    T: HasId,
{
    let pg: BTreeSet<String> = select(postgres)
        .iter()
        .map(|row| id_text(row.id()))
        .collect();
    let sq: BTreeSet<String> = select(sqlite).iter().map(|row| id_text(row.id())).collect();
    Ok(compare_string_set(name, pg, sq))
}

trait HasId {
    fn id(&self) -> &crate::convert::Id;
}

macro_rules! impl_has_id {
    ($($type:ty),* $(,)?) => {
        $(
            impl HasId for $type {
                fn id(&self) -> &crate::convert::Id {
                    &self.id
                }
            }
        )*
    };
}

impl_has_id!(
    crate::model::PublisherRow,
    crate::model::ImprintRow,
    crate::model::WorkRow,
    crate::model::EditionRow,
    crate::model::ContributorRow,
    crate::model::SeriesRow,
    crate::model::SourceRecordRow,
    crate::model::CoverAssetRow,
);

fn compare_slug_set(
    name: &'static str,
    postgres: &Snapshot,
    sqlite: &Snapshot,
    select: impl Fn(&Snapshot) -> BTreeSet<String>,
) -> SetCheck {
    compare_string_set(name, select(postgres), select(sqlite))
}

fn compare_string_set(
    name: &'static str,
    postgres: BTreeSet<String>,
    sqlite: BTreeSet<String>,
) -> SetCheck {
    let missing: Vec<String> = postgres.difference(&sqlite).take(10).cloned().collect();
    let extra: Vec<String> = sqlite.difference(&postgres).take(10).cloned().collect();
    SetCheck {
        name,
        postgres: postgres.len(),
        sqlite: sqlite.len(),
        ok: postgres == sqlite,
        missing,
        extra,
    }
}

fn compare_projection(
    name: &'static str,
    postgres: Vec<(String, Value)>,
    sqlite: Vec<(String, Value)>,
) -> ProjectionCheck {
    let pg_map: BTreeMap<String, Value> = postgres.into_iter().collect();
    let sq_map: BTreeMap<String, Value> = sqlite.into_iter().collect();
    let pg_hash = projection_hash(&pg_map);
    let sq_hash = projection_hash(&sq_map);
    let mut mismatches = Vec::new();
    for (key, pg_value) in &pg_map {
        match sq_map.get(key) {
            None => mismatches.push(format!("{key}: missing from sqlite")),
            Some(sq_value) if canonical_bytes(pg_value) != canonical_bytes(sq_value) => {
                mismatches.push(format!(
                    "{key}: postgres={} sqlite={}",
                    truncate_value(pg_value),
                    truncate_value(sq_value)
                ));
            }
            _ => {}
        }
        if mismatches.len() >= 10 {
            break;
        }
    }
    if mismatches.len() < 10 {
        for key in sq_map.keys() {
            if !pg_map.contains_key(key) {
                mismatches.push(format!("{key}: extra in sqlite"));
                if mismatches.len() >= 10 {
                    break;
                }
            }
        }
    }
    ProjectionCheck {
        name,
        postgres: pg_map.len(),
        sqlite: sq_map.len(),
        postgres_sha256: pg_hash,
        sqlite_sha256: sq_hash,
        ok: pg_map == sq_map,
        mismatches,
    }
}

fn projection_hash(rows: &BTreeMap<String, Value>) -> String {
    let mut hasher = Sha256::new();
    for (key, value) in rows {
        hasher.update(key.as_bytes());
        hasher.update([0]);
        let bytes = canonical_bytes(value);
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    sha256_hex(&hasher.finalize())
}

fn truncate_value(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    crate::convert::truncate(&text, 160)
}

/// A compact one-line digest for CLI output when a full JSON report is too
/// noisy; the caller still receives the complete structured report.
pub fn summary_line(report: &VerifyReport) -> String {
    if report.ok {
        return format!(
            "PASS postgres={} sqlite={} works={} editions={} api_books={} ({:.2}s)",
            report.postgres_host,
            report.db,
            report
                .tables
                .iter()
                .find(|table| table.table == "works")
                .map(|table| table.sqlite)
                .unwrap_or_default(),
            report
                .tables
                .iter()
                .find(|table| table.table == "editions")
                .map(|table| table.sqlite)
                .unwrap_or_default(),
            report.api_books.sqlite,
            report.elapsed_ms as f64 / 1000.0
        );
    }
    let failed: Vec<&str> = report
        .tables
        .iter()
        .filter(|check| !check.ok)
        .map(|check| check.table)
        .chain(report.uuid_sets.iter().filter(|c| !c.ok).map(|c| c.name))
        .chain(report.slug_sets.iter().filter(|c| !c.ok).map(|c| c.name))
        .chain(report.projections.iter().filter(|c| !c.ok).map(|c| c.name))
        .chain((!report.api_books.ok).then_some("api_book_payloads"))
        .chain((!report.contributor_order.ok).then_some("contributor_order"))
        .chain((!report.cover_assignments.ok).then_some("cover_assignments"))
        .chain((!report.source_records.ok).then_some("source_records"))
        .chain((!report.texts.ok).then_some("texts"))
        .collect();
    format!("FAIL checks={}", failed.join(","))
}

/// Compute the same canonical hash for a single book payload. Exposed for
/// tests and ad-hoc comparisons.
pub fn book_payload_hash(work_id: &str, snapshot: &Snapshot) -> Option<String> {
    let id = crate::convert::parse_uuid(work_id).ok()?;
    let work = snapshot.works.iter().find(|work| work.id == id)?;
    let index = snapshot.index();
    Some(canonical_hash(&projection::book_projection(work, &index)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use serde_json::json;

    fn fixture() -> Snapshot {
        let publisher_id = [1u8; 16];
        let work_id = [2u8; 16];
        let edition_id = [3u8; 16];
        let contributor_id = [4u8; 16];
        let series_id = [5u8; 16];
        let source_id = [6u8; 16];
        let cover_id = [7u8; 16];
        let description = "A fixture description.";
        Snapshot {
            label: "fixture".to_string(),
            publishers: vec![PublisherRow {
                id: publisher_id,
                slug: "test-press".to_string(),
                name: "Test Press".to_string(),
                description: None,
            }],
            imprints: Vec::new(),
            works: vec![WorkRow {
                id: work_id,
                slug: "test-press-the-book".to_string(),
                title: "The Book".to_string(),
                subtitle: None,
                original_title: None,
                original_language_code: None,
                publication_state: "published".to_string(),
                description: Some(description.to_string()),
                storefront_url: None,
                subjects: json!(["Fiction"]),
                praise: json!([]),
            }],
            editions: vec![EditionRow {
                id: edition_id,
                work_id,
                publisher_id,
                imprint_id: None,
                slug: "test-press-the-book-paperback-9780000000001".to_string(),
                title: "The Book".to_string(),
                subtitle: None,
                format: Some("paperback".to_string()),
                language_code: None,
                published_on: Some(19_000),
                page_count: Some(100),
                height_mm: None,
                width_mm: None,
                depth_mm: None,
                review_links: json!([]),
                missing_fields: json!({}),
            }],
            contributors: vec![ContributorRow {
                id: contributor_id,
                slug: "a-writer".to_string(),
                display_name: "A Writer".to_string(),
                sort_name: "Writer, A".to_string(),
            }],
            contributions: vec![ContributionRow {
                work_id,
                edition_id,
                contributor_id,
                role: "author".to_string(),
                position: 1,
            }],
            series: vec![SeriesRow {
                id: series_id,
                slug: "test-series".to_string(),
                title: "Test Series".to_string(),
                publisher_id: Some(publisher_id),
            }],
            series_memberships: vec![SeriesMembershipRow {
                series_id,
                work_id,
                position: Some(1),
            }],
            identifiers: vec![IdentifierRow {
                edition_id,
                identifier_type: "isbn_13".to_string(),
                value: "9780000000001".to_string(),
            }],
            source_records: vec![SourceRecordRow {
                id: source_id,
                provider: "test_press".to_string(),
                source_type: "publisher_dataset".to_string(),
                source_uri: Some("https://example.test/book#isbn-9780000000001".to_string()),
                source_identity: Some("9780000000001".to_string()),
                license_note: Some("fixture".to_string()),
                imported_at: 1_796_517_484,
                edition_id: Some(edition_id),
                raw_hash: "raw".to_string(),
                raw_bytes: 2,
            }],
            cover_assets: vec![CoverAssetRow {
                id: cover_id,
                edition_id,
                source_url: Some("https://example.test/cover.jpg".to_string()),
                public_url: None,
                thumbnail_url: None,
                rights_basis: Some("local_cache_permitted".to_string()),
                cache_policy: Some("cache_allowed".to_string()),
                takedown_state: "visible".to_string(),
                cached_path: None,
                variants: json!([]),
            }],
            cover_assignments: vec![CoverAssignmentRow {
                edition_id,
                cover_asset_id: cover_id,
            }],
            public_works: vec![PublicWorkRow {
                work_id,
                slug: "test-press-the-book-route".to_string(),
                is_book: true,
            }],
            texts: vec![TextRow {
                hash_hex: crate::convert::sha256_hex(description.as_bytes()),
                body: description.to_string(),
            }],
        }
    }

    fn report(sqlite: Snapshot) -> VerifyReport {
        compare_snapshots(
            fixture(),
            sqlite,
            "postgres://fixture".to_string(),
            "fixture.db".to_string(),
            1,
        )
        .expect("compare snapshots")
    }

    #[test]
    fn identical_snapshots_verify_cleanly() {
        let report = report(fixture());
        assert!(report.ok, "unexpected mismatches: {report:#?}");
        assert_eq!(report.api_books.postgres, 1);
        assert_eq!(report.api_books.sqlite, 1);
        assert_eq!(
            report.api_books.postgres_sha256,
            report.api_books.sqlite_sha256
        );
    }

    #[test]
    fn failure_injection_detects_changed_book_field() {
        let mut sqlite = fixture();
        sqlite.works[0].title = "A Different Book".to_string();
        let report = report(sqlite);
        assert!(!report.ok);
        assert!(!report.api_books.ok);
        assert!(report.api_books.mismatches[0].contains("postgres="));
    }

    #[test]
    fn failure_injection_detects_missing_row() {
        let mut sqlite = fixture();
        sqlite.public_works.clear();
        let report = report(sqlite);
        assert!(!report.ok);
        assert!(
            report
                .tables
                .iter()
                .any(|table| table.table == "public_works" && !table.ok)
        );
        assert!(!report.api_books.ok);
    }

    #[test]
    fn failure_injection_detects_contributor_reorder() {
        let mut sqlite = fixture();
        sqlite.contributions[0].position = 2;
        let report = report(sqlite);
        assert!(!report.ok);
        assert!(!report.contributor_order.ok);
    }
}
