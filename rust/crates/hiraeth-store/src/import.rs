use crate::corpus::{Dataset, Record};
use crate::{Store, date, isbn, slug};
use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct ImportSummary {
    pub datasets: usize,
    pub records: usize,
    pub works: i64,
    pub editions: i64,
    pub publishers: i64,
    pub contributors: i64,
    pub series: i64,
    pub source_records: i64,
    pub covers: i64,
    pub identifiers: i64,
    pub contributions: i64,
    pub db_bytes: i64,
    pub elapsed_ms: u128,
}

/// Canonical ids returned by one record upsert.
///
/// G4 ingestion uses these ids to attach field provenance and ledger entries
/// without reimplementing the importer's normalization rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRecord {
    pub work_id: [u8; 16],
    pub edition_id: [u8; 16],
    pub source_record_id: [u8; 16],
    pub source_identity: String,
    pub normalized_isbn: Option<String>,
}

/// Import every `*.json` provider dataset in `dir`, skipping `schema.json`.
///
/// The import is idempotent: deterministic UUIDv5 ids and natural-key upserts
/// mean a second pass leaves row counts unchanged.
pub fn import_dir(store: &mut Store, dir: &Path) -> Result<ImportSummary> {
    let started = Instant::now();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("read dataset directory {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                return false;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            !matches!(
                name,
                "schema.json"
                    | "source_artifacts_manifest.json"
                    | "source_authority_manifest.json"
                    | "source_coverage_report.json"
            )
        })
        .collect();
    files.sort();

    let mut records = 0usize;
    for file in &files {
        records += import_file(&mut store.conn, file)?;
    }
    backfill_public_slugs(&store.conn)?;

    // Rewrite the file once after bulk inserts so page fragmentation and
    // duplicate-key insert attempts do not become permanent storage.
    store
        .conn
        .execute_batch("VACUUM; PRAGMA optimize; ANALYZE; PRAGMA wal_checkpoint(TRUNCATE);")
        .context("compact and analyze imported database")?;

    let counts = stats::counts(&store.conn)?;
    Ok(ImportSummary {
        datasets: files.len(),
        records,
        works: counts.works,
        editions: counts.editions,
        publishers: counts.publishers,
        contributors: counts.contributors,
        series: counts.series,
        source_records: counts.source_records,
        covers: counts.covers,
        identifiers: counts.identifiers,
        contributions: counts.contributions,
        db_bytes: stats::db_bytes(&store.conn)?,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// Derive the public route slug for every work from its primary edition.
///
/// Books are represented by their oldest paperback/hardcover, then the oldest
/// remaining edition. The public slug strips a numeric format suffix; when the
/// edition slug carries a non-numeric source suffix it is kept verbatim, which
/// is the established URL contract.
pub fn backfill_public_slugs(conn: &Connection) -> Result<()> {
    let mut works = conn
        .prepare("SELECT id, slug, title FROM works")?
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut editions =
        conn.prepare("SELECT slug, format, published_on FROM editions WHERE work_id = ?1")?;
    let mut update =
        conn.prepare("UPDATE works SET public_slug = ?1, is_book = ?2 WHERE id = ?3")?;
    for (work_id, work_slug, title) in works.drain(..) {
        let mut rows = editions
            .query_map(params![&work_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.sort_by(|left, right| {
            (
                format_rank(left.1.as_deref()),
                left.2.unwrap_or(i64::MAX),
                left.0.clone(),
            )
                .cmp(&(
                    format_rank(right.1.as_deref()),
                    right.2.unwrap_or(i64::MAX),
                    right.0.clone(),
                ))
        });
        let public_slug = rows
            .first()
            .map(|(slug, _, _)| work_slug_from_edition(slug))
            .filter(|slug| !slug.is_empty())
            .unwrap_or(work_slug);
        let eligible_format = rows.iter().any(|(_, format, _)| {
            !matches!(
                format.as_deref(),
                Some("bundle")
                    | Some("subscription")
                    | Some("gift_card")
                    | Some("merch")
                    | Some("supporter_only")
            )
        });
        let excluded_title = {
            let title = title.to_lowercase();
            [
                "subscription",
                "bundle",
                "gift card",
                "gift_card",
                "merch",
                "box set",
                "boxed set",
            ]
            .iter()
            .any(|needle| title.contains(needle))
        };
        let is_book = eligible_format && !excluded_title;
        update.execute(params![public_slug, is_book, &work_id])?;
    }
    Ok(())
}

fn format_rank(format: Option<&str>) -> i32 {
    match format {
        Some("paperback") => 0,
        Some("hardcover") => 1,
        Some("ebook") => 2,
        Some("audiobook") => 3,
        _ => 9,
    }
}

fn work_slug_from_edition(edition_slug: &str) -> String {
    for format in ["paperback", "hardcover", "ebook", "audiobook"] {
        let marker = format!("-{format}-");
        if let Some(position) = edition_slug.rfind(&marker) {
            let identity = &edition_slug[position + marker.len()..];
            if !identity.is_empty()
                && identity
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ch == 'x' || ch == 'X' || ch == '-')
            {
                return edition_slug[..position].to_string();
            }
        }
    }
    edition_slug.to_string()
}

fn import_file(conn: &mut Connection, path: &Path) -> Result<usize> {
    let file = File::open(path).with_context(|| format!("open dataset {}", path.display()))?;
    let dataset: Dataset = serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("parse dataset {}", path.display()))?;
    let provider = dataset.provider.clone();
    let record_count = dataset.records.len();
    let now = unix_seconds();
    let checksum = dataset.file_checksum.clone().unwrap_or_default();
    let run_id = uuid5(&format!("import:{provider}:{checksum}"));
    let license_note = dataset.license_note.clone();

    let tx = conn.transaction().context("begin dataset transaction")?;
    tx.execute(
        "INSERT INTO import_runs(id, provider, file_checksum, started_at, records, status)
         VALUES (?1, ?2, ?3, ?4, 0, 'running')
         ON CONFLICT(id) DO UPDATE SET
             provider = excluded.provider,
             file_checksum = excluded.file_checksum,
             started_at = excluded.started_at,
             records = 0,
             status = 'running'",
        params![&run_id[..], provider, checksum, now],
    )
    .context("record import run")?;

    for record in &dataset.records {
        apply_record(&tx, &provider, license_note.as_deref(), record, now)?;
    }

    tx.execute(
        "UPDATE import_runs SET finished_at = ?1, records = ?2, status = 'applied' WHERE id = ?3",
        params![unix_seconds(), record_count as i64, &run_id[..]],
    )
    .context("finish import run")?;
    tx.commit().context("commit dataset transaction")?;
    Ok(record_count)
}

/// Upsert one source record into the canonical catalogue tables.
///
/// This is the single write path shared by the bulk corpus import and G4
/// candidate apply. It upserts works, editions, publishers, contributors,
/// series, covers, identifiers, source records, and search text.
pub fn apply_record(
    tx: &Transaction<'_>,
    provider: &str,
    license_note: Option<&str>,
    record: &Record,
    imported_at: i64,
) -> Result<AppliedRecord> {
    let publisher_slug_raw = slug::slugify(&record.publisher);
    let publisher_slug = nonempty(Some(&publisher_slug_raw)).unwrap_or("unknown");
    let publisher_id = uuid5(&format!("publisher:{publisher_slug}"));
    tx.execute(
        "INSERT INTO publishers(id, slug, name) VALUES (?1, ?2, ?3)
         ON CONFLICT(slug) DO NOTHING",
        params![&publisher_id[..], publisher_slug, record.publisher.trim()],
    )
    .context("insert publisher")?;

    let imprint_id = if let Some(imprint) = nonempty(record.imprint.as_deref()) {
        let imprint_slug = slug::slugify(imprint);
        if imprint_slug.is_empty() {
            None
        } else {
            let id = uuid5(&format!("imprint:{publisher_slug}:{imprint_slug}"));
            tx.execute(
                "INSERT INTO imprints(id, publisher_id, slug, name) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(publisher_id, slug) DO NOTHING",
                params![&id[..], &publisher_id[..], imprint_slug, imprint.trim()],
            )
            .context("insert imprint")?;
            Some(id)
        }
    } else {
        None
    };

    let scope = nonempty(record.slug_scope.as_deref())
        .map(slug::slugify)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| publisher_slug.to_string());

    let work_title_raw = display_title(record, false);
    let work_title = nonempty(Some(&work_title_raw))
        .unwrap_or("Untitled")
        .to_string();
    let work_slug_candidate = format!("{scope}-{}", slug::slugify(&work_title));
    let work_slug = if work_slug_candidate.trim_matches('-').is_empty() {
        format!("{scope}-untitled")
    } else {
        work_slug_candidate
    };
    let work_id = uuid5(&format!("work:{work_slug}"));

    let description =
        nonempty(record.description.as_deref()).or_else(|| nonempty(record.synopsis.as_deref()));
    let description_hash = description.map(|body| {
        let hash = sha256(body.as_bytes());
        (hash, body.to_string())
    });

    if let Some((hash, body)) = &description_hash {
        let body_zstd =
            zstd::encode_all(body.as_bytes(), 3).context("compress description text")?;
        tx.execute(
            "INSERT INTO texts(hash, body_zstd, body_bytes) VALUES (?1, ?2, ?3)
             ON CONFLICT(hash) DO NOTHING",
            params![&hash[..], body_zstd, body.len() as i64],
        )
        .context("insert description text")?;
    }

    let publication_state = nonempty(record.work.publication_state.as_deref())
        .unwrap_or("published")
        .to_string();
    let subjects_json = serde_json::to_string(&record.work.subjects).context("encode subjects")?;
    let praise_json =
        serde_json::to_string(&record.editorial_praise).context("encode editorial praise")?;

    tx.execute(
        "INSERT INTO works(
             id, slug, title, subtitle, original_title, original_language_code,
             publication_state, description_hash, storefront_url,
             subjects_json, editorial_praise_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(slug) DO UPDATE SET
             subtitle = COALESCE(works.subtitle, excluded.subtitle),
             original_title = COALESCE(works.original_title, excluded.original_title),
             original_language_code = COALESCE(works.original_language_code, excluded.original_language_code),
             description_hash = COALESCE(works.description_hash, excluded.description_hash),
             storefront_url = COALESCE(works.storefront_url, excluded.storefront_url),
             subjects_json = CASE
                 WHEN excluded.subjects_json = '[]' THEN works.subjects_json
                 ELSE excluded.subjects_json
             END,
             editorial_praise_json = CASE
                 WHEN works.editorial_praise_json = '[]' THEN excluded.editorial_praise_json
                 ELSE works.editorial_praise_json
             END",
        params![
            &work_id[..],
            work_slug,
            work_title,
            nonempty(record.work.subtitle.as_deref()),
            nonempty(record.work.original_title.as_deref()),
            nonempty(record.work.original_language_code.as_deref()),
            publication_state,
            description_hash.as_ref().map(|(hash, _)| &hash[..]),
            nonempty(record.storefront_url.as_deref()),
            subjects_json,
            praise_json,
        ],
    )
    .context("insert work")?;

    let normalized_isbn = record.edition.isbn_13.as_deref().and_then(isbn::normalize);
    let edition_title_raw = display_title(record, true);
    let edition_title = nonempty(Some(&edition_title_raw))
        .unwrap_or(&work_title)
        .to_string();
    let format = record.edition.format.as_deref().unwrap_or("");
    let identity = normalized_isbn
        .clone()
        .unwrap_or_else(|| format!("source-{}", slug::slugify(&record.source_product_id)));
    let edition_slug = format!(
        "{scope}-{}-{format}-{identity}",
        slug::slugify(&edition_title)
    );
    let edition_id = uuid5(&format!("edition:{edition_slug}"));
    let published_on = record
        .edition
        .published_on
        .as_deref()
        .and_then(date::parse_days);
    let dimensions = record.edition.dimensions.as_ref();
    let language_code = nonempty(record.edition.language_code.as_deref());
    let review_links_json =
        serde_json::to_string(&record.review_links).context("encode review links")?;
    let missing_fields_json = serde_json::to_string(
        record
            .missing_fields
            .as_ref()
            .unwrap_or(&serde_json::json!({})),
    )
    .context("encode missing fields")?;

    tx.execute(
        "INSERT INTO editions(
             id, work_id, publisher_id, imprint_id, slug, title, subtitle, format,
             language_code, published_on, page_count, height_mm, width_mm, depth_mm,
             review_links_json, missing_fields_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         ON CONFLICT(slug) DO UPDATE SET
             subtitle = COALESCE(editions.subtitle, excluded.subtitle),
             language_code = COALESCE(editions.language_code, excluded.language_code),
             published_on = COALESCE(editions.published_on, excluded.published_on),
             page_count = COALESCE(editions.page_count, excluded.page_count),
             height_mm = COALESCE(editions.height_mm, excluded.height_mm),
             width_mm = COALESCE(editions.width_mm, excluded.width_mm),
             depth_mm = COALESCE(editions.depth_mm, excluded.depth_mm),
             review_links_json = CASE WHEN editions.review_links_json = '[]'
                 THEN excluded.review_links_json ELSE editions.review_links_json END,
             missing_fields_json = CASE WHEN editions.missing_fields_json = '{}'
                 THEN excluded.missing_fields_json ELSE editions.missing_fields_json END",
        params![
            &edition_id[..],
            &work_id[..],
            &publisher_id[..],
            imprint_id.as_ref().map(|id| &id[..]),
            edition_slug,
            edition_title,
            nonempty(record.edition.subtitle.as_deref()),
            nonempty(Some(format)),
            language_code,
            published_on,
            record.edition.page_count,
            dimensions.and_then(|d| d.height_mm),
            dimensions.and_then(|d| d.width_mm),
            dimensions.and_then(|d| d.depth_mm),
            review_links_json,
            missing_fields_json,
        ],
    )
    .context("insert edition")?;

    // Contributors are unique by (slug, role) inside one record; position is
    // the first-seen order, mirroring the importer's `Enum.with_index(1)`.
    let mut seen = std::collections::HashSet::new();
    let mut position = 0i64;
    let mut contributor_names = Vec::new();
    for contributor in &record.contributors {
        let name = contributor.name.trim();
        if name.is_empty() {
            continue;
        }
        let contributor_slug = slug::slugify(name);
        if contributor_slug.is_empty() {
            continue;
        }
        if !seen.insert((contributor_slug.clone(), contributor.role.clone())) {
            continue;
        }
        position += 1;
        let contributor_id = uuid5(&format!("contributor:{contributor_slug}"));
        tx.execute(
            "INSERT INTO contributors(id, slug, display_name, sort_name)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(slug) DO NOTHING",
            params![&contributor_id[..], contributor_slug, name],
        )
        .context("insert contributor")?;
        tx.execute(
            "INSERT INTO contributions(work_id, edition_id, contributor_id, role, position)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(work_id, edition_id, contributor_id, role) DO NOTHING",
            params![
                &work_id[..],
                &edition_id[..],
                &contributor_id[..],
                contributor.role,
                position
            ],
        )
        .context("insert contribution")?;
        contributor_names.push(name.to_string());
    }

    let identifier_value = normalized_isbn
        .clone()
        .unwrap_or_else(|| source_identity(provider, record));
    let identifier_type = if normalized_isbn.is_some() {
        "isbn_13"
    } else {
        "source_record"
    };
    tx.execute(
        "INSERT INTO identifiers(edition_id, identifier_type, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(identifier_type, value) DO NOTHING",
        params![&edition_id[..], identifier_type, identifier_value],
    )
    .context("insert identifier")?;

    let mut series_titles = Vec::new();
    for membership in &record.series {
        let title = membership.title.trim();
        let series_slug = membership
            .slug
            .as_deref()
            .map(slug::slugify)
            .filter(|value| !value.is_empty());
        let (Some(title), Some(series_slug)) = (nonempty(Some(title)), series_slug) else {
            continue;
        };
        let series_id = uuid5(&format!("series:{series_slug}"));
        tx.execute(
            "INSERT INTO series(id, slug, title, publisher_id) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(slug) DO NOTHING",
            params![&series_id[..], series_slug, title, &publisher_id[..]],
        )
        .context("insert series")?;
        tx.execute(
            "INSERT INTO series_memberships(series_id, work_id, position)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(series_id, work_id) DO UPDATE SET
                 position = COALESCE(series_memberships.position, excluded.position)",
            params![&series_id[..], &work_id[..], membership.position],
        )
        .context("insert series membership")?;
        series_titles.push(title.to_string());
    }

    if let Some(cover) = &record.cover
        && let Some(source_url) = nonempty(cover.source_url.as_deref())
    {
        let cover_id = uuid5(&format!("cover:{source_url}"));
        tx.execute(
            "INSERT INTO cover_assets(
                 id, edition_id, source_url, rights_basis, cache_policy,
                 takedown_state, variants_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'visible', '[]')
             ON CONFLICT(id) DO NOTHING",
            params![
                &cover_id[..],
                &edition_id[..],
                source_url,
                cover.rights_basis.as_deref(),
                cover.cache_policy.as_deref(),
            ],
        )
        .context("insert cover asset")?;
        tx.execute(
            "INSERT INTO cover_assignments(edition_id, cover_asset_id)
             VALUES (?1, ?2)
             ON CONFLICT(edition_id) DO UPDATE SET cover_asset_id = excluded.cover_asset_id",
            params![&edition_id[..], &cover_id[..]],
        )
        .context("assign cover")?;
    }

    let source_identity = source_identity(provider, record);
    let source_record_id = uuid5(&format!("source:{provider}:{source_identity}"));
    let raw = serde_json::to_vec(record).context("encode raw source record")?;
    let raw_zstd = zstd::encode_all(raw.as_slice(), 10).context("compress raw source record")?;
    let source_uri = edition_source_uri(record, normalized_isbn.as_deref());
    tx.execute(
        "INSERT INTO source_records(
             id, provider, source_type, source_uri, source_identity, license_note,
             imported_at, edition_id, raw_zstd
         ) VALUES (?1, ?2, 'publisher_dataset', ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO NOTHING",
        params![
            &source_record_id[..],
            provider,
            source_uri,
            source_identity,
            license_note,
            imported_at,
            &edition_id[..],
            raw_zstd,
        ],
    )
    .context("insert source record")?;

    let mut search_parts = vec![work_title, edition_title];
    if let Some(subtitle) = nonempty(record.work.subtitle.as_deref()) {
        search_parts.push(subtitle.to_string());
    }
    search_parts.push(record.publisher.trim().to_string());
    search_parts.extend(contributor_names);
    search_parts.extend(series_titles);
    if let Some(isbn) = &normalized_isbn {
        search_parts.push(isbn.clone());
    }
    let search_text = search_parts.join(" ").to_lowercase();
    tx.execute(
        "INSERT INTO work_search(work_id, search_text) VALUES (?1, ?2)
         ON CONFLICT(work_id) DO UPDATE SET search_text = excluded.search_text",
        params![&work_id[..], search_text],
    )
    .context("index work search text")?;

    Ok(AppliedRecord {
        work_id,
        edition_id,
        source_record_id,
        source_identity,
        normalized_isbn,
    })
}

fn source_identity(provider: &str, record: &Record) -> String {
    if let Some(isbn) = record.edition.isbn_13.as_deref().and_then(isbn::normalize) {
        return isbn;
    }
    let product = record.source_product_id.trim();
    if !product.is_empty() {
        return format!("source:{provider}:{product}");
    }
    format!("source:{provider}:{}", record.source_uri.trim())
}

fn edition_source_uri(record: &Record, normalized_isbn: Option<&str>) -> String {
    match normalized_isbn {
        Some(isbn) => format!("{}#isbn-{}", record.source_uri, isbn),
        None => format!("{}#source-{}", record.source_uri, record.source_product_id),
    }
}

fn display_title(record: &Record, edition: bool) -> String {
    let raw = if edition {
        record.edition.title.trim()
    } else {
        record.work.title.trim()
    };
    let mut title = raw.to_string();
    let mut authors: Vec<&str> = record
        .contributors
        .iter()
        .filter(|contributor| contributor.role == "author")
        .map(|contributor| contributor.name.trim())
        .filter(|name| !name.is_empty() && !name.to_lowercase().starts_with("unknown"))
        .collect();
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
    let parts: Vec<&str> = name.split_whitespace().collect();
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
    let rest: String = trimmed.chars().skip(prefix.chars().count()).collect();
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

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn uuid5(key: &str) -> [u8; 16] {
    *Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).as_bytes()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

// Local alias keeps the call sites readable.
use crate::stats;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use std::io::Write;

    fn fixture() -> String {
        r#"{
          "provider": "test_press",
          "file_checksum": "abc123",
          "license_note": "fixture",
          "records": [
            {
              "source_uri": "https://example.test/book/one",
              "source_product_id": "one",
              "publisher": "Test Press",
              "imprint": null,
              "work": {"title": "The Employees", "subtitle": null, "original_title": null, "original_language_code": null, "publication_state": "published", "subjects": ["fiction"]},
              "edition": {"title": "The Employees", "subtitle": null, "format": "paperback", "published_on": "2021-05-11", "isbn_13": "978-1-56689-608-5", "language_code": "eng", "page_count": 128, "dimensions": null},
              "contributors": [{"name": "Olga Ravn", "role": "author"}, {"name": "Martin Aitken", "role": "translator"}],
              "cover": {"source_url": "https://example.test/cover.jpg", "rights_basis": "local_cache_permitted", "cache_policy": "cache_allowed"},
              "description": "A novel.",
              "storefront_url": "https://example.test/book/one",
              "series": [{"title": "Test Series", "slug": "test-series"}]
            },
            {
              "source_uri": "https://example.test/book/two",
              "source_product_id": "two",
              "publisher": "Test Press",
              "imprint": null,
              "work": {"title": "Second Book", "subtitle": null, "original_title": null, "original_language_code": null, "publication_state": "published", "subjects": []},
              "edition": {"title": "Second Book", "subtitle": null, "format": "hardcover", "published_on": "2022-01-01", "isbn_13": null, "language_code": null, "page_count": null, "dimensions": null},
              "contributors": [{"name": "Olga Ravn", "role": "author"}],
              "cover": null,
              "description": "A novel.",
              "storefront_url": null,
              "series": []
            }
          ]
        }"#
        .to_string()
    }

    #[test]
    fn imports_fixture_idempotently() {
        let dir = std::env::temp_dir().join(format!("hiraeth-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test_press.json");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(fixture().as_bytes()).unwrap();
        drop(file);

        let mut store = Store::open_in_memory().unwrap();
        let first = import_dir(&mut store, &dir).unwrap();
        assert_eq!(first.datasets, 1);
        assert_eq!(first.records, 2);
        assert_eq!(first.works, 2);
        assert_eq!(first.editions, 2);
        assert_eq!(first.publishers, 1);
        assert_eq!(first.contributors, 2);
        assert_eq!(first.series, 1);
        assert_eq!(first.source_records, 2);
        assert_eq!(first.covers, 1);

        let second = import_dir(&mut store, &dir).unwrap();
        assert_eq!(second.works, first.works);
        assert_eq!(second.editions, first.editions);
        assert_eq!(second.source_records, first.source_records);
        assert_eq!(second.contributors, first.contributors);

        std::fs::remove_dir_all(&dir).ok();
    }
}
