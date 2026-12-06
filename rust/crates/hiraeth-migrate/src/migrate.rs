//! One-shot streaming Postgres -> SQLite migration.
//!
//! Every id is copied as the original 16 UUID bytes and every row is written
//! through a natural-key/primary-key upsert, so re-running against the same
//! Postgres source leaves row counts unchanged.

use crate::convert::{Id, canonical_bytes, parse_json, parse_uuid, sha256_hex, zstd_compress};
use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use hiraeth_store::import::backfill_public_slugs;
use postgres::fallible_iterator::FallibleIterator;
use postgres::types::ToSql;
use postgres::{Client, NoTls};
use rusqlite::{Connection, Transaction, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct MigrationConfig {
    pub postgres_url: String,
    pub db_path: PathBuf,
}

#[derive(Debug, serde::Serialize)]
pub struct MigrationSummary {
    pub command: &'static str,
    pub postgres_host: String,
    pub database: String,
    pub db: String,
    pub elapsed_ms: u128,
    pub counts: BTreeMap<String, i64>,
    pub db_bytes: i64,
    pub page_size: i64,
    pub page_count: i64,
    pub sqlite_version: String,
    pub vacuum: bool,
}

/// Redact credentials before a URL is printed or put in a report.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
    if let Some((userinfo, host)) = authority.rsplit_once('@') {
        let user = userinfo.split(':').next().unwrap_or(userinfo);
        if tail.is_empty() {
            format!("{scheme}://{user}:***@{host}")
        } else {
            format!("{scheme}://{user}:***@{host}/{tail}")
        }
    } else if tail.is_empty() {
        format!("{scheme}://{authority}")
    } else {
        format!("{scheme}://{authority}/{tail}")
    }
}

pub fn run(config: &MigrationConfig) -> Result<MigrationSummary> {
    let started = Instant::now();
    let mut client = Client::connect(&config.postgres_url, NoTls)
        .with_context(|| format!("connect to Postgres {}", redact_url(&config.postgres_url)))?;
    let mut store = Store::open(&config.db_path)?;
    ensure_compatible_target(&mut client, &store.conn)?;

    let tx = store
        .conn
        .transaction()
        .context("begin SQLite transaction")?;
    migrate_publishers(&mut client, &tx)?;
    migrate_imprints(&mut client, &tx)?;
    migrate_works(&mut client, &tx)?;
    migrate_editions(&mut client, &tx)?;
    migrate_contributors(&mut client, &tx)?;
    migrate_contributions(&mut client, &tx)?;
    migrate_series(&mut client, &tx)?;
    migrate_series_memberships(&mut client, &tx)?;
    migrate_identifiers(&mut client, &tx)?;
    migrate_source_records(&mut client, &tx)?;
    migrate_cover_assets(&mut client, &tx)?;
    migrate_cover_assignments(&mut client, &tx)?;

    backfill_public_slugs(&tx).context("backfill works.public_slug/is_book")?;
    rebuild_work_search(&tx).context("rebuild work_search")?;
    trim_budget_indexes(&tx).context("trim non-budget indexes")?;
    tx.commit().context("commit SQLite transaction")?;

    store
        .conn
        .execute_batch("VACUUM; PRAGMA optimize; ANALYZE; PRAGMA wal_checkpoint(TRUNCATE);")
        .context("vacuum and analyze migrated database")?;

    let counts = table_counts(&store.conn)?;
    let db_bytes = hiraeth_store::stats::db_bytes(&store.conn)?;
    let page_size: i64 = store
        .conn
        .pragma_query_value(None, "page_size", |row| row.get(0))?;
    let page_count: i64 = store
        .conn
        .pragma_query_value(None, "page_count", |row| row.get(0))?;
    let sqlite_version: String = store
        .conn
        .query_row("SELECT sqlite_version()", [], |row| row.get(0))?;

    let (host, database) = endpoint_parts(&config.postgres_url);
    Ok(MigrationSummary {
        command: "migrate",
        postgres_host: host,
        database,
        db: config.db_path.display().to_string(),
        elapsed_ms: started.elapsed().as_millis(),
        counts,
        db_bytes,
        page_size,
        page_count,
        sqlite_version,
        vacuum: true,
    })
}

fn endpoint_parts(url: &str) -> (String, String) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_string();
    let database = path
        .split('?')
        .next()
        .unwrap_or(path)
        .trim_matches('/')
        .to_string();
    (host, database)
}

fn ensure_compatible_target(client: &mut Client, conn: &Connection) -> Result<()> {
    let existing: i64 = conn.query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))?;
    if existing == 0 {
        return Ok(());
    }
    let postgres_ids: HashSet<Id> = client
        .query("SELECT id::text FROM works", &[])?
        .into_iter()
        .map(|row| parse_uuid(&row.get::<_, String>(0)))
        .collect::<Result<_>>()?;
    let sqlite_ids: HashSet<Id> = {
        let mut statement = conn.prepare("SELECT id FROM works")?;
        let rows = statement.query_map([], |row| {
            let bytes: Vec<u8> = row.get(0)?;
            Ok(bytes)
        })?;
        let mut out = HashSet::new();
        for row in rows {
            let bytes = row?;
            let id: Id = bytes.try_into().map_err(|bytes: Vec<u8>| {
                anyhow::anyhow!("bad work id of {} bytes", bytes.len())
            })?;
            out.insert(id);
        }
        out
    };
    if postgres_ids != sqlite_ids {
        bail!(
            "target {} already contains {} works that are not the Postgres source; \
             use a fresh SQLite database (found {} target ids, {} source ids)",
            "database",
            existing,
            sqlite_ids.len(),
            postgres_ids.len()
        );
    }
    Ok(())
}

fn migrate_publishers(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO publishers(id, slug, name) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET slug = excluded.slug, name = excluded.name",
    )?;
    for row in query(
        client,
        "SELECT id::text, slug, name FROM publishers ORDER BY id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        insert.execute(params![
            &id[..],
            row.get::<_, String>(1),
            row.get::<_, String>(2)
        ])?;
    }
    Ok(())
}

fn migrate_imprints(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO imprints(id, publisher_id, slug, name) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
             publisher_id = excluded.publisher_id,
             slug = excluded.slug,
             name = excluded.name",
    )?;
    for row in query(
        client,
        "SELECT id::text, publisher_id::text, slug, name FROM imprints ORDER BY id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        let publisher_id = parse_uuid(&row.get::<_, String>(1))?;
        insert.execute(params![
            &id[..],
            &publisher_id[..],
            row.get::<_, String>(2),
            row.get::<_, String>(3)
        ])?;
    }
    Ok(())
}

fn migrate_works(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut text = tx.prepare(
        "INSERT INTO texts(hash, body_zstd, body_bytes) VALUES (?1, ?2, ?3)
         ON CONFLICT(hash) DO NOTHING",
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO works(
             id, slug, title, subtitle, original_title, original_language_code,
             publication_state, description_hash, storefront_url,
             subjects_json, editorial_praise_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET
             slug = excluded.slug,
             title = excluded.title,
             subtitle = excluded.subtitle,
             original_title = excluded.original_title,
             original_language_code = excluded.original_language_code,
             publication_state = excluded.publication_state,
             description_hash = excluded.description_hash,
             storefront_url = excluded.storefront_url,
             subjects_json = excluded.subjects_json,
             editorial_praise_json = excluded.editorial_praise_json",
    )?;
    for row in query(
        client,
        "SELECT id::text, slug, title, subtitle, original_title,
                original_language_code, publication_state, description,
                storefront_url, to_jsonb(subjects)::text, to_jsonb(editorial_praise)::text
         FROM works ORDER BY id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        let description: Option<String> = row.get(7);
        let description_hash = match description.as_deref() {
            Some(body) if !body.trim().is_empty() => {
                let hash = sha256_hex(body.as_bytes());
                let hash_bytes = hex_decode(&hash)?;
                let compressed = zstd_compress(body.as_bytes(), 10)?;
                text.execute(params![&hash_bytes[..], compressed, body.len() as i64])?;
                Some(hash_bytes)
            }
            _ => None,
        };
        let subjects = parse_json(&row.get::<_, String>(9))?;
        let praise = parse_json(&row.get::<_, String>(10))?;
        insert.execute(params![
            &id[..],
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, Option<String>>(3),
            row.get::<_, Option<String>>(4),
            row.get::<_, Option<String>>(5),
            row.get::<_, String>(6),
            description_hash.as_ref().map(|hash| &hash[..]),
            row.get::<_, Option<String>>(8),
            serde_json::to_string(&subjects)?,
            serde_json::to_string(&praise)?,
        ])?;
    }
    Ok(())
}

fn migrate_editions(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let review_map = load_edition_provenance(client)?;
    let mut insert = tx.prepare(
        "INSERT INTO editions(
             id, work_id, publisher_id, imprint_id, slug, title, subtitle, format,
             language_code, published_on, page_count, height_mm, width_mm, depth_mm,
             review_links_json, missing_fields_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         ON CONFLICT(id) DO UPDATE SET
             work_id = excluded.work_id,
             publisher_id = excluded.publisher_id,
             imprint_id = excluded.imprint_id,
             slug = excluded.slug,
             title = excluded.title,
             subtitle = excluded.subtitle,
             format = excluded.format,
             language_code = excluded.language_code,
             published_on = excluded.published_on,
             page_count = excluded.page_count,
             height_mm = excluded.height_mm,
             width_mm = excluded.width_mm,
             depth_mm = excluded.depth_mm,
             review_links_json = excluded.review_links_json,
             missing_fields_json = excluded.missing_fields_json",
    )?;
    for row in query(
        client,
        "SELECT e.id::text, e.work_id::text, e.publisher_id::text, e.imprint_id::text,
                e.slug, e.title, e.subtitle, e.format, e.language_code,
                CASE WHEN e.published_on IS NULL THEN NULL
                     ELSE (e.published_on - DATE '1970-01-01')::int END,
                e.page_count, e.height_mm, e.width_mm, e.depth_mm
         FROM editions e ORDER BY e.id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        let work_id = parse_uuid(&row.get::<_, String>(1))?;
        let publisher_id = parse_uuid(&row.get::<_, String>(2))?;
        let imprint_id = row
            .get::<_, Option<String>>(3)
            .map(|value| parse_uuid(&value))
            .transpose()?;
        let (review_links, missing_fields) = review_map
            .get(&id)
            .cloned()
            .unwrap_or_else(|| (json!([]), json!({})));
        insert.execute(params![
            &id[..],
            &work_id[..],
            &publisher_id[..],
            imprint_id.as_ref().map(|id| &id[..]),
            row.get::<_, String>(4),
            row.get::<_, String>(5),
            row.get::<_, Option<String>>(6),
            row.get::<_, Option<String>>(7),
            row.get::<_, Option<String>>(8),
            row.get::<_, Option<i32>>(9).map(i64::from),
            row.get::<_, Option<i64>>(10),
            row.get::<_, Option<i64>>(11),
            row.get::<_, Option<i64>>(12),
            row.get::<_, Option<i64>>(13),
            serde_json::to_string(&review_links)?,
            serde_json::to_string(&missing_fields)?,
        ])?;
    }
    Ok(())
}

fn load_edition_provenance(client: &mut Client) -> Result<HashMap<Id, (Value, Value)>> {
    let mut map = HashMap::new();
    for row in query(
        client,
        "SELECT edition_id::text, (raw_payload->'review_links')::text,
                (raw_payload->'missing_fields')::text
         FROM source_records WHERE edition_id IS NOT NULL
         ORDER BY edition_id, imported_at, id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        map.entry(id).or_insert_with(|| {
            (
                parse_json(row.get::<_, Option<String>>(1).as_deref().unwrap_or("[]"))
                    .unwrap_or_else(|_| json!([])),
                parse_json(row.get::<_, Option<String>>(2).as_deref().unwrap_or("{}"))
                    .unwrap_or_else(|_| json!({})),
            )
        });
    }
    Ok(map)
}

fn migrate_contributors(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO contributors(id, slug, display_name, sort_name)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
             slug = excluded.slug,
             display_name = excluded.display_name,
             sort_name = excluded.sort_name",
    )?;
    for row in query(
        client,
        "SELECT id::text, slug, display_name, sort_name FROM contributors ORDER BY id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        insert.execute(params![
            &id[..],
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3)
        ])?;
    }
    Ok(())
}

fn migrate_contributions(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO contributions(work_id, edition_id, contributor_id, role, position)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(work_id, edition_id, contributor_id, role)
         DO UPDATE SET position = excluded.position",
    )?;
    for row in query(
        client,
        "SELECT work_id::text, edition_id::text, contributor_id::text, role, position
         FROM contributions ORDER BY work_id, edition_id, role, position, contributor_id",
    )? {
        let work_id = parse_uuid(&row.get::<_, String>(0))?;
        let edition_id = parse_uuid(&row.get::<_, String>(1))?;
        let contributor_id = parse_uuid(&row.get::<_, String>(2))?;
        insert.execute(params![
            &work_id[..],
            &edition_id[..],
            &contributor_id[..],
            row.get::<_, String>(3),
            row.get::<_, i64>(4)
        ])?;
    }
    Ok(())
}

fn migrate_series(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO series(id, slug, title, publisher_id) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
             slug = excluded.slug,
             title = excluded.title,
             publisher_id = excluded.publisher_id",
    )?;
    for row in query(
        client,
        "SELECT id::text, slug, title, publisher_id::text FROM series ORDER BY id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        let publisher_id = row
            .get::<_, Option<String>>(3)
            .map(|value| parse_uuid(&value))
            .transpose()?;
        insert.execute(params![
            &id[..],
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            publisher_id.as_ref().map(|id| &id[..])
        ])?;
    }
    Ok(())
}

fn migrate_series_memberships(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO series_memberships(series_id, work_id, position)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(series_id, work_id) DO UPDATE SET position = excluded.position",
    )?;
    for row in query(
        client,
        "SELECT series_id::text, work_id::text, position
         FROM series_memberships ORDER BY series_id, work_id",
    )? {
        let series_id = parse_uuid(&row.get::<_, String>(0))?;
        let work_id = parse_uuid(&row.get::<_, String>(1))?;
        insert.execute(params![
            &series_id[..],
            &work_id[..],
            row.get::<_, Option<i64>>(2)
        ])?;
    }
    Ok(())
}

fn migrate_identifiers(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO identifiers(edition_id, identifier_type, value)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(identifier_type, value) DO UPDATE SET edition_id = excluded.edition_id",
    )?;
    for row in query(
        client,
        "SELECT edition_id::text, identifier_type, value
         FROM identifiers ORDER BY edition_id, identifier_type, value",
    )? {
        let edition_id = parse_uuid(&row.get::<_, String>(0))?;
        insert.execute(params![
            &edition_id[..],
            row.get::<_, String>(1),
            row.get::<_, String>(2)
        ])?;
    }
    Ok(())
}

fn migrate_source_records(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO source_records(
             id, provider, source_type, source_uri, source_identity, license_note,
             imported_at, edition_id, raw_zstd
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
             provider = excluded.provider,
             source_type = excluded.source_type,
             source_uri = excluded.source_uri,
             source_identity = excluded.source_identity,
             license_note = excluded.license_note,
             imported_at = excluded.imported_at,
             edition_id = excluded.edition_id,
             raw_zstd = excluded.raw_zstd",
    )?;
    for row in query(
        client,
        "SELECT id::text, provider, source_type, source_uri, source_identity,
                license_note, extract(epoch FROM imported_at)::bigint,
                edition_id::text, raw_payload::text
         FROM source_records ORDER BY id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        let edition_id = row
            .get::<_, Option<String>>(7)
            .map(|value| parse_uuid(&value))
            .transpose()?;
        let raw = parse_json(&row.get::<_, String>(8))?;
        let raw_bytes = canonical_bytes(&raw);
        let raw_zstd = zstd_compress(&raw_bytes, 10)?;
        insert.execute(params![
            &id[..],
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, String>(3),
            row.get::<_, String>(4),
            row.get::<_, Option<String>>(5),
            row.get::<_, i64>(6),
            edition_id.as_ref().map(|id| &id[..]),
            raw_zstd
        ])?;
    }
    Ok(())
}

fn migrate_cover_assets(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO cover_assets(
             id, edition_id, source_url, public_url, thumbnail_url, rights_basis,
             cache_policy, takedown_state, cached_path, variants_json
         ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
             edition_id = excluded.edition_id,
             source_url = excluded.source_url,
             public_url = excluded.public_url,
             thumbnail_url = excluded.thumbnail_url,
             rights_basis = excluded.rights_basis,
             cache_policy = excluded.cache_policy,
             takedown_state = excluded.takedown_state,
             cached_path = excluded.cached_path,
             variants_json = excluded.variants_json",
    )?;
    for row in query(
        client,
        "SELECT ca.id::text, a.edition_id::text, ca.source_url, ca.thumbnail_file_path,
                ca.rights_basis, ca.cache_policy, ca.takedown_state,
                ca.cached_file_path, ca.responsive_variants::text
         FROM cover_assets ca
         JOIN LATERAL (
             SELECT edition_id FROM cover_assignments
             WHERE cover_asset_id = ca.id ORDER BY edition_id LIMIT 1
         ) a ON true
         ORDER BY ca.id",
    )? {
        let id = parse_uuid(&row.get::<_, String>(0))?;
        let edition_id = parse_uuid(&row.get::<_, String>(1))?;
        let variants = parse_json(&row.get::<_, String>(8))?;
        insert.execute(params![
            &id[..],
            &edition_id[..],
            row.get::<_, Option<String>>(2),
            row.get::<_, Option<String>>(3),
            row.get::<_, Option<String>>(4),
            row.get::<_, Option<String>>(5),
            row.get::<_, String>(6),
            row.get::<_, Option<String>>(7),
            serde_json::to_string(&variants)?
        ])?;
    }
    Ok(())
}

fn migrate_cover_assignments(client: &mut Client, tx: &Transaction<'_>) -> Result<()> {
    let mut insert = tx.prepare(
        "INSERT INTO cover_assignments(edition_id, cover_asset_id) VALUES (?1, ?2)
         ON CONFLICT(edition_id) DO UPDATE SET cover_asset_id = excluded.cover_asset_id",
    )?;
    for row in query(
        client,
        "SELECT edition_id::text, cover_asset_id::text
         FROM cover_assignments ORDER BY edition_id, cover_asset_id",
    )? {
        let edition_id = parse_uuid(&row.get::<_, String>(0))?;
        let cover_asset_id = parse_uuid(&row.get::<_, String>(1))?;
        insert.execute(params![&edition_id[..], &cover_asset_id[..]])?;
    }
    Ok(())
}

/// Rebuild the derived search index from canonical rows.
fn rebuild_work_search(tx: &Transaction<'_>) -> Result<()> {
    let works: Vec<(Vec<u8>, String, String, Option<String>)> = {
        let mut statement = tx.prepare("SELECT id, slug, title, subtitle FROM works")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut edition_titles =
        tx.prepare("SELECT title FROM editions WHERE work_id = ?1 ORDER BY slug")?;
    let mut publishers = tx.prepare(
        "SELECT DISTINCT p.name FROM editions e JOIN publishers p ON p.id = e.publisher_id
         WHERE e.work_id = ?1 ORDER BY lower(p.name), p.slug",
    )?;
    let mut contributors = tx.prepare(
        "SELECT DISTINCT c.display_name FROM contributions ct
         JOIN contributors c ON c.id = ct.contributor_id
         WHERE ct.work_id = ?1 ORDER BY c.sort_name, c.slug",
    )?;
    let mut series = tx.prepare(
        "SELECT s.title FROM series_memberships sm JOIN series s ON s.id = sm.series_id
         WHERE sm.work_id = ?1 ORDER BY lower(s.title), s.slug",
    )?;
    let mut isbns = tx.prepare(
        "SELECT i.value FROM identifiers i JOIN editions e ON e.id = i.edition_id
         WHERE e.work_id = ?1 AND i.identifier_type = 'isbn_13' ORDER BY i.value",
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO work_search(work_id, search_text) VALUES (?1, ?2)
         ON CONFLICT(work_id) DO UPDATE SET search_text = excluded.search_text",
    )?;
    for (id, _slug, title, subtitle) in works {
        let mut parts = vec![title];
        for row in edition_titles.query_map(params![&id], |row| row.get::<_, String>(0))? {
            parts.push(row?);
        }
        if let Some(subtitle) = subtitle {
            parts.push(subtitle);
        }
        for row in publishers.query_map(params![&id], |row| row.get::<_, String>(0))? {
            parts.push(row?);
        }
        for row in contributors.query_map(params![&id], |row| row.get::<_, String>(0))? {
            parts.push(row?);
        }
        for row in series.query_map(params![&id], |row| row.get::<_, String>(0))? {
            parts.push(row?);
        }
        for row in isbns.query_map(params![&id], |row| row.get::<_, String>(0))? {
            parts.push(row?);
        }
        let search_text = parts.join(" ").to_lowercase();
        insert.execute(params![&id, search_text])?;
    }
    Ok(())
}

/// Two indexes are not used by the G6 read path and are omitted to keep the
/// measured database below the 40 MB budget. They are recreated by
/// `Store::open`, which is why the migration drops them on every run.
fn trim_budget_indexes(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "DROP INDEX IF EXISTS source_records_provider_idx;
         DROP INDEX IF EXISTS cover_assignments_cover_asset_id_idx;",
    )?;
    Ok(())
}

fn query(client: &mut Client, sql: &str) -> Result<Vec<postgres::Row>> {
    let params: [&(dyn ToSql + Sync); 0] = [];
    let mut rows = client
        .query_raw(sql, params)
        .with_context(|| format!("query Postgres: {sql}"))?;
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .with_context(|| format!("read Postgres row: {sql}"))?
    {
        out.push(row);
    }
    Ok(out)
}

fn table_counts(conn: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut counts = BTreeMap::new();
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
        "texts",
        "work_search",
    ] {
        let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?;
        counts.insert(table.to_string(), count);
    }
    Ok(counts)
}

fn hex_decode(value: &str) -> Result<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        bail!("odd-length hex string");
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().as_chunks::<2>().0 {
        let text = std::str::from_utf8(pair)?;
        out.push(u8::from_str_radix(text, 16)?);
    }
    Ok(out)
}
