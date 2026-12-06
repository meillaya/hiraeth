//! Snapshot loaders for the two canonical stores.

use crate::convert::{
    self, Id, canonical_bytes, canonical_hash, hex_bytes, parse_json, parse_uuid, read_id,
    zstd_decompress,
};
use crate::model::{
    ContributionRow, ContributorRow, CoverAssetRow, CoverAssignmentRow, EditionRow, IdentifierRow,
    ImprintRow, PublicWorkRow, PublisherRow, SeriesMembershipRow, SeriesRow, Snapshot,
    SourceRecordRow, TextRow, WorkRow,
};
use anyhow::{Context, Result, bail};
use postgres::Client;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeMap;

pub fn load_postgres(client: &mut Client) -> Result<Snapshot> {
    let publishers = client
        .query(
            "SELECT id::text, slug, name, description FROM publishers ORDER BY id",
            &[],
        )
        .context("load publishers")?
        .into_iter()
        .map(|row| {
            Ok(PublisherRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                slug: row.get(1),
                name: row.get(2),
                description: row.get(3),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let imprints = client
        .query(
            "SELECT id::text, publisher_id::text, slug, name FROM imprints ORDER BY id",
            &[],
        )
        .context("load imprints")?
        .into_iter()
        .map(|row| {
            Ok(ImprintRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                publisher_id: parse_uuid(&row.get::<_, String>(1))?,
                slug: row.get(2),
                name: row.get(3),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let works = client
        .query(
            "SELECT id::text, slug, title, subtitle, original_title, original_language_code,
                    publication_state, description, storefront_url,
                    to_jsonb(subjects)::text, to_jsonb(editorial_praise)::text
             FROM works ORDER BY id",
            &[],
        )
        .context("load works")?
        .into_iter()
        .map(|row| {
            Ok(WorkRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                slug: row.get(1),
                title: row.get(2),
                subtitle: row.get(3),
                original_title: row.get(4),
                original_language_code: row.get(5),
                publication_state: row.get(6),
                description: row
                    .get::<_, Option<String>>(7)
                    .filter(|body| !body.trim().is_empty()),
                storefront_url: row.get(8),
                subjects: parse_json(&row.get::<_, String>(9))?,
                praise: parse_json(&row.get::<_, String>(10))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let editions = client
        .query(
            "SELECT e.id::text, e.work_id::text, e.publisher_id::text, e.imprint_id::text,
                    e.slug, e.title, e.subtitle, e.format, e.language_code,
                    CASE WHEN e.published_on IS NULL THEN NULL
                         ELSE (e.published_on - DATE '1970-01-01')::int END,
                    e.page_count, e.height_mm, e.width_mm, e.depth_mm,
                    COALESCE((
                        SELECT sr.raw_payload->'review_links'
                        FROM source_records sr WHERE sr.edition_id = e.id
                        ORDER BY sr.imported_at, sr.id LIMIT 1
                    ), '[]'::jsonb)::text,
                    COALESCE((
                        SELECT sr.raw_payload->'missing_fields'
                        FROM source_records sr WHERE sr.edition_id = e.id
                        ORDER BY sr.imported_at, sr.id LIMIT 1
                    ), '{}'::jsonb)::text
             FROM editions e ORDER BY e.id",
            &[],
        )
        .context("load editions")?
        .into_iter()
        .map(|row| {
            Ok(EditionRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                work_id: parse_uuid(&row.get::<_, String>(1))?,
                publisher_id: parse_uuid(&row.get::<_, String>(2))?,
                imprint_id: row
                    .get::<_, Option<String>>(3)
                    .map(|value| parse_uuid(&value))
                    .transpose()?,
                slug: row.get(4),
                title: row.get(5),
                subtitle: row.get(6),
                format: row.get(7),
                language_code: row.get(8),
                published_on: row.get::<_, Option<i32>>(9).map(i64::from),
                page_count: row.get(10),
                height_mm: row.get(11),
                width_mm: row.get(12),
                depth_mm: row.get(13),
                review_links: parse_json(&row.get::<_, String>(14))?,
                missing_fields: parse_json(&row.get::<_, String>(15))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let contributors = client
        .query(
            "SELECT id::text, slug, display_name, sort_name FROM contributors ORDER BY id",
            &[],
        )
        .context("load contributors")?
        .into_iter()
        .map(|row| {
            Ok(ContributorRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                slug: row.get(1),
                display_name: row.get(2),
                sort_name: row.get(3),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let contributions = client
        .query(
            "SELECT work_id::text, edition_id::text, contributor_id::text, role, position
             FROM contributions ORDER BY work_id, edition_id, role, position, contributor_id",
            &[],
        )
        .context("load contributions")?
        .into_iter()
        .map(|row| {
            Ok(ContributionRow {
                work_id: parse_uuid(&row.get::<_, String>(0))?,
                edition_id: parse_uuid(&row.get::<_, String>(1))?,
                contributor_id: parse_uuid(&row.get::<_, String>(2))?,
                role: row.get(3),
                position: row.get(4),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let series = client
        .query(
            "SELECT id::text, slug, title, publisher_id::text FROM series ORDER BY id",
            &[],
        )
        .context("load series")?
        .into_iter()
        .map(|row| {
            Ok(SeriesRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                slug: row.get(1),
                title: row.get(2),
                publisher_id: row
                    .get::<_, Option<String>>(3)
                    .map(|value| parse_uuid(&value))
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let series_memberships = client
        .query(
            "SELECT series_id::text, work_id::text, position
             FROM series_memberships ORDER BY series_id, work_id",
            &[],
        )
        .context("load series memberships")?
        .into_iter()
        .map(|row| {
            Ok(SeriesMembershipRow {
                series_id: parse_uuid(&row.get::<_, String>(0))?,
                work_id: parse_uuid(&row.get::<_, String>(1))?,
                position: row.get(2),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let identifiers = client
        .query(
            "SELECT edition_id::text, identifier_type, value
             FROM identifiers ORDER BY edition_id, identifier_type, value",
            &[],
        )
        .context("load identifiers")?
        .into_iter()
        .map(|row| {
            Ok(IdentifierRow {
                edition_id: parse_uuid(&row.get::<_, String>(0))?,
                identifier_type: row.get(1),
                value: row.get(2),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let source_records = client
        .query(
            "SELECT id::text, provider, source_type, source_uri, source_identity,
                    license_note, extract(epoch FROM imported_at)::bigint,
                    edition_id::text, raw_payload::text
             FROM source_records ORDER BY id",
            &[],
        )
        .context("load source records")?
        .into_iter()
        .map(|row| {
            let raw_text: String = row.get(8);
            let raw = parse_json(&raw_text)?;
            Ok(SourceRecordRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                provider: row.get(1),
                source_type: row.get(2),
                source_uri: row.get(3),
                source_identity: row.get(4),
                license_note: row.get(5),
                imported_at: row.get(6),
                edition_id: row
                    .get::<_, Option<String>>(7)
                    .map(|value| parse_uuid(&value))
                    .transpose()?,
                raw_hash: canonical_hash(&raw),
                raw_bytes: canonical_bytes(&raw).len() as i64,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let cover_assets = client
        .query(
            "SELECT ca.id::text,
                    (SELECT a.edition_id::text FROM cover_assignments a
                     WHERE a.cover_asset_id = ca.id ORDER BY a.edition_id LIMIT 1),
                    ca.source_url, ca.thumbnail_file_path, ca.rights_basis,
                    ca.cache_policy, ca.takedown_state, ca.cached_file_path,
                    ca.responsive_variants::text
             FROM cover_assets ca ORDER BY ca.id",
            &[],
        )
        .context("load cover assets")?
        .into_iter()
        .map(|row| {
            let edition_text: Option<String> = row.get(1);
            let Some(edition_text) = edition_text else {
                bail!("cover asset has no cover assignment");
            };
            Ok(CoverAssetRow {
                id: parse_uuid(&row.get::<_, String>(0))?,
                edition_id: parse_uuid(&edition_text)?,
                source_url: row.get(2),
                public_url: None,
                thumbnail_url: row.get(3),
                rights_basis: row.get(4),
                cache_policy: row.get(5),
                takedown_state: row.get(6),
                cached_path: row.get(7),
                variants: parse_json(&row.get::<_, String>(8))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let cover_assignments = client
        .query(
            "SELECT edition_id::text, cover_asset_id::text
             FROM cover_assignments ORDER BY edition_id, cover_asset_id",
            &[],
        )
        .context("load cover assignments")?
        .into_iter()
        .map(|row| {
            Ok(CoverAssignmentRow {
                edition_id: parse_uuid(&row.get::<_, String>(0))?,
                cover_asset_id: parse_uuid(&row.get::<_, String>(1))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let public_works = client
        .query(
            "SELECT work_id::text, slug, is_book FROM catalog_public_works ORDER BY work_id",
            &[],
        )
        .context("load public work route slugs")?
        .into_iter()
        .map(|row| {
            Ok(PublicWorkRow {
                work_id: parse_uuid(&row.get::<_, String>(0))?,
                slug: row.get(1),
                is_book: row.get(2),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let mut texts = BTreeMap::new();
    for work in &works {
        let Some(description) = work.description.as_deref() else {
            continue;
        };
        if description.trim().is_empty() {
            continue;
        }
        let hash = convert::sha256_hex(description.as_bytes());
        texts.entry(hash).or_insert_with(|| description.to_string());
    }
    let texts = texts
        .into_iter()
        .map(|(hash_hex, body)| TextRow { hash_hex, body })
        .collect();

    Ok(Snapshot {
        label: "postgres".to_string(),
        publishers,
        imprints,
        works,
        editions,
        contributors,
        contributions,
        series,
        series_memberships,
        identifiers,
        source_records,
        cover_assets,
        cover_assignments,
        public_works,
        texts,
    })
}

pub fn load_sqlite(conn: &Connection) -> Result<Snapshot> {
    let publishers = query_rows(
        conn,
        "SELECT id, slug, name FROM publishers ORDER BY id",
        |row| {
            Ok(PublisherRow {
                id: read_id(row, 0)?,
                slug: row.get(1)?,
                name: row.get(2)?,
                description: None,
            })
        },
    )?;

    let imprints = query_rows(
        conn,
        "SELECT id, publisher_id, slug, name FROM imprints ORDER BY id",
        |row| {
            Ok(ImprintRow {
                id: read_id(row, 0)?,
                publisher_id: read_id(row, 1)?,
                slug: row.get(2)?,
                name: row.get(3)?,
            })
        },
    )?;

    let works = query_rows(
        conn,
        "SELECT w.id, w.slug, w.title, w.subtitle, w.original_title,
                w.original_language_code, w.publication_state, t.body_zstd,
                w.storefront_url, w.subjects_json, w.editorial_praise_json
         FROM works w
         LEFT JOIN texts t ON t.hash = w.description_hash
         ORDER BY w.id",
        |row| {
            let compressed: Option<Vec<u8>> = row.get(7)?;
            let description = compressed
                .map(|bytes| {
                    let body = zstd_decompress(&bytes)?;
                    String::from_utf8(body).context("description is not UTF-8")
                })
                .transpose()?;
            Ok(WorkRow {
                id: read_id(row, 0)?,
                slug: row.get(1)?,
                title: row.get(2)?,
                subtitle: row.get(3)?,
                original_title: row.get(4)?,
                original_language_code: row.get(5)?,
                publication_state: row.get(6)?,
                description,
                storefront_url: row.get(8)?,
                subjects: parse_json(&row.get::<_, String>(9)?)?,
                praise: parse_json(&row.get::<_, String>(10)?)?,
            })
        },
    )?;

    let editions = query_rows(
        conn,
        "SELECT id, work_id, publisher_id, imprint_id, slug, title, subtitle, format,
                language_code, published_on, page_count, height_mm, width_mm, depth_mm,
                review_links_json, missing_fields_json
         FROM editions ORDER BY id",
        |row| {
            Ok(EditionRow {
                id: read_id(row, 0)?,
                work_id: read_id(row, 1)?,
                publisher_id: read_id(row, 2)?,
                imprint_id: read_id_opt(row, 3)?,
                slug: row.get(4)?,
                title: row.get(5)?,
                subtitle: row.get(6)?,
                format: row.get(7)?,
                language_code: row.get(8)?,
                published_on: row.get(9)?,
                page_count: row.get(10)?,
                height_mm: row.get(11)?,
                width_mm: row.get(12)?,
                depth_mm: row.get(13)?,
                review_links: parse_json(&row.get::<_, String>(14)?)?,
                missing_fields: parse_json(&row.get::<_, String>(15)?)?,
            })
        },
    )?;

    let contributors = query_rows(
        conn,
        "SELECT id, slug, display_name, sort_name FROM contributors ORDER BY id",
        |row| {
            Ok(ContributorRow {
                id: read_id(row, 0)?,
                slug: row.get(1)?,
                display_name: row.get(2)?,
                sort_name: row.get(3)?,
            })
        },
    )?;

    let contributions = query_rows(
        conn,
        "SELECT work_id, edition_id, contributor_id, role, position
         FROM contributions ORDER BY work_id, edition_id, role, position, contributor_id",
        |row| {
            Ok(ContributionRow {
                work_id: read_id(row, 0)?,
                edition_id: read_id(row, 1)?,
                contributor_id: read_id(row, 2)?,
                role: row.get(3)?,
                position: row.get(4)?,
            })
        },
    )?;

    let series = query_rows(
        conn,
        "SELECT id, slug, title, publisher_id FROM series ORDER BY id",
        |row| {
            Ok(SeriesRow {
                id: read_id(row, 0)?,
                slug: row.get(1)?,
                title: row.get(2)?,
                publisher_id: read_id_opt(row, 3)?,
            })
        },
    )?;

    let series_memberships = query_rows(
        conn,
        "SELECT series_id, work_id, position
         FROM series_memberships ORDER BY series_id, work_id",
        |row| {
            Ok(SeriesMembershipRow {
                series_id: read_id(row, 0)?,
                work_id: read_id(row, 1)?,
                position: row.get(2)?,
            })
        },
    )?;

    let identifiers = query_rows(
        conn,
        "SELECT edition_id, identifier_type, value
         FROM identifiers ORDER BY edition_id, identifier_type, value",
        |row| {
            Ok(IdentifierRow {
                edition_id: read_id(row, 0)?,
                identifier_type: row.get(1)?,
                value: row.get(2)?,
            })
        },
    )?;

    let source_records = query_rows(
        conn,
        "SELECT id, provider, source_type, source_uri, source_identity,
                license_note, imported_at, edition_id, raw_zstd
         FROM source_records ORDER BY id",
        |row| {
            let compressed: Vec<u8> = row.get(8)?;
            let raw_bytes = zstd_decompress(&compressed)?;
            let raw = serde_json::from_slice::<Value>(&raw_bytes)
                .context("parse decompressed source record")?;
            Ok(SourceRecordRow {
                id: read_id(row, 0)?,
                provider: row.get(1)?,
                source_type: row.get(2)?,
                source_uri: row.get(3)?,
                source_identity: row.get(4)?,
                license_note: row.get(5)?,
                imported_at: row.get(6)?,
                edition_id: read_id_opt(row, 7)?,
                raw_hash: canonical_hash(&raw),
                raw_bytes: canonical_bytes(&raw).len() as i64,
            })
        },
    )?;

    let cover_assets = query_rows(
        conn,
        "SELECT id, edition_id, source_url, public_url, thumbnail_url, rights_basis,
                cache_policy, takedown_state, cached_path, variants_json
         FROM cover_assets ORDER BY id",
        |row| {
            Ok(CoverAssetRow {
                id: read_id(row, 0)?,
                edition_id: read_id(row, 1)?,
                source_url: row.get(2)?,
                public_url: row.get(3)?,
                thumbnail_url: row.get(4)?,
                rights_basis: row.get(5)?,
                cache_policy: row.get(6)?,
                takedown_state: row.get(7)?,
                cached_path: row.get(8)?,
                variants: parse_json(&row.get::<_, String>(9)?)?,
            })
        },
    )?;

    let cover_assignments = query_rows(
        conn,
        "SELECT edition_id, cover_asset_id
         FROM cover_assignments ORDER BY edition_id, cover_asset_id",
        |row| {
            Ok(CoverAssignmentRow {
                edition_id: read_id(row, 0)?,
                cover_asset_id: read_id(row, 1)?,
            })
        },
    )?;

    let public_works = query_rows(
        conn,
        "SELECT id, public_slug, is_book FROM works ORDER BY id",
        |row| {
            Ok(PublicWorkRow {
                work_id: read_id(row, 0)?,
                slug: row.get(1)?,
                is_book: row.get::<_, i64>(2)? != 0,
            })
        },
    )?;

    let texts = query_rows(
        conn,
        "SELECT hash, body_zstd FROM texts ORDER BY hash",
        |row| {
            let hash: Vec<u8> = row.get(0)?;
            let body = zstd_decompress(&row.get::<_, Vec<u8>>(1)?)?;
            Ok(TextRow {
                hash_hex: hex_bytes(&hash),
                body: String::from_utf8(body).context("text body is not UTF-8")?,
            })
        },
    )?;

    Ok(Snapshot {
        label: "sqlite".to_string(),
        publishers,
        imprints,
        works,
        editions,
        contributors,
        contributions,
        series,
        series_memberships,
        identifiers,
        source_records,
        cover_assets,
        cover_assignments,
        public_works,
        texts,
    })
}

fn query_rows<T, F>(conn: &Connection, sql: &str, mut map: F) -> Result<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> Result<T>,
{
    let mut statement = conn
        .prepare(sql)
        .with_context(|| format!("prepare {sql}"))?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(map(row)?);
    }
    Ok(out)
}

fn read_id_opt(row: &rusqlite::Row<'_>, index: usize) -> Result<Option<Id>> {
    let bytes: Option<Vec<u8>> = row.get(index)?;
    bytes
        .map(|value| {
            value.try_into().map_err(|bytes: Vec<u8>| {
                anyhow::anyhow!("expected 16-byte UUID, got {}", bytes.len())
            })
        })
        .transpose()
}
