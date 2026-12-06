//! Typed cover rows and the single public-cover decision.
//!
//! The database stores one or more assets per edition. The read path and the
//! backfill worker both go through [`hiraeth_covers::policy`]: newest print
//! cover first, newest non-print fallback, with takedown/hidden/uncached/
//! hotlinked assets rejected before a work can expose them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hiraeth_covers::cache::validate_name;
use hiraeth_covers::policy::{CoverCandidate, CoverFormat, TakedownState, select_cover};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::Date;
use uuid::Uuid;

const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;
const VARIANT_WIDTHS: [u32; 3] = [200, 400, 800];
const VARIANT_FORMATS: [&str; 2] = ["webp", "jpg"];

/// One responsive variant as persisted in `cover_assets.variants_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverVariantRow {
    pub url: String,
    pub format: String,
    pub width: u32,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub bytes: Option<u64>,
}

impl CoverVariantRow {
    fn is_local(&self) -> bool {
        local_cover_name(&self.url).is_some()
    }

    fn normalized_format(&self) -> Option<&'static str> {
        match self.format.to_ascii_lowercase().as_str() {
            "webp" => Some("webp"),
            "jpg" | "jpeg" => Some("jpg"),
            _ => None,
        }
    }
}

/// A cover asset row. `variants` is the decoded `variants_json` column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverAssetRow {
    pub id: Vec<u8>,
    pub edition_id: Vec<u8>,
    pub source_url: Option<String>,
    pub public_url: Option<String>,
    pub thumbnail_url: Option<String>,
    pub rights_basis: Option<String>,
    pub cache_policy: Option<String>,
    pub takedown_state: String,
    pub cached_path: Option<String>,
    pub variants: Vec<CoverVariantRow>,
}

impl CoverAssetRow {
    /// Same-origin URL derived from the stored public URL or cached file name.
    #[must_use]
    pub fn display_public_url(&self) -> Option<String> {
        local_public_url(self)
    }

    /// Same-origin thumbnail URL, or `None` when it is not local.
    #[must_use]
    pub fn display_thumbnail_url(&self) -> Option<String> {
        self.thumbnail_url.as_deref().and_then(localize_cover_url)
    }

    /// Local variants, sorted by width then format.
    #[must_use]
    pub fn responsive_variants(&self) -> Vec<CoverVariantRow> {
        let mut variants: Vec<CoverVariantRow> = self
            .variants
            .iter()
            .filter(|variant| variant.is_local() && VARIANT_WIDTHS.contains(&variant.width))
            .cloned()
            .collect();
        variants.sort_by(|left, right| {
            (left.width, left.normalized_format()).cmp(&(right.width, right.normalized_format()))
        });
        variants.dedup_by(|left, right| left.width == right.width && left.format == right.format);
        variants
    }

    /// True when the complete 200/400/800 WebP + JPEG set is present.
    #[must_use]
    pub fn variants_complete(&self) -> bool {
        let present: HashSet<(u32, &'static str)> = self
            .responsive_variants()
            .iter()
            .filter_map(|variant| {
                variant
                    .normalized_format()
                    .map(|format| (variant.width, format))
            })
            .collect();

        VARIANT_WIDTHS.iter().all(|width| {
            VARIANT_FORMATS
                .iter()
                .all(|format| present.contains(&(*width, *format)))
        })
    }

    #[must_use]
    pub fn has_cached_original(&self) -> bool {
        self.cached_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
    }

    #[must_use]
    pub fn variants_json(&self) -> String {
        serde_json::to_string(&self.variants).unwrap_or_else(|_| "[]".to_string())
    }
}

/// The policy-selected cover for one work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedCoverRow {
    pub work_id: Vec<u8>,
    pub edition_id: Vec<u8>,
    pub edition_slug: String,
    pub format: Option<String>,
    pub published_on: Option<i64>,
    pub cover: CoverAssetRow,
}

impl SelectedCoverRow {
    #[must_use]
    pub fn public_url(&self) -> Option<String> {
        self.cover.display_public_url()
    }

    #[must_use]
    pub fn thumbnail_url(&self) -> Option<String> {
        self.cover.display_thumbnail_url()
    }

    #[must_use]
    pub fn responsive_variants(&self) -> Vec<CoverVariantRow> {
        self.cover.responsive_variants()
    }
}

/// One work/edition asset selected by the backfill or refresh scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillCover {
    pub work_id: Vec<u8>,
    pub edition_id: Vec<u8>,
    pub edition_slug: String,
    pub format: Option<String>,
    pub published_on: Option<i64>,
    pub asset: CoverAssetRow,
    pub missing_original: bool,
    pub missing_variants: bool,
}

/// Aggregate cover-cache coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverAudit {
    pub assets: usize,
    pub eligible: usize,
    pub visible: usize,
    pub hidden: usize,
    pub cached: usize,
    pub variants_complete: usize,
    pub missing_cache: usize,
    pub missing_variants: usize,
}

#[derive(Debug, Clone)]
struct CoverRow {
    work_id: Vec<u8>,
    edition_id: Vec<u8>,
    edition_slug: String,
    format: Option<String>,
    published_on: Option<i64>,
    asset: CoverAssetRow,
}

impl CoverRow {
    fn into_selected(self) -> SelectedCoverRow {
        SelectedCoverRow {
            work_id: self.work_id,
            edition_id: self.edition_id,
            edition_slug: self.edition_slug,
            format: self.format,
            published_on: self.published_on,
            cover: self.asset,
        }
    }

    fn into_backfill(self) -> BackfillCover {
        let missing_original = !self.asset.has_cached_original();
        let missing_variants = !self.asset.variants_complete();
        BackfillCover {
            work_id: self.work_id,
            edition_id: self.edition_id,
            edition_slug: self.edition_slug,
            format: self.format,
            published_on: self.published_on,
            asset: self.asset,
            missing_original,
            missing_variants,
        }
    }
}

type CoverSqlRow = (Vec<u8>, String, Option<String>, Option<i64>, CoverAssetRow);

fn row_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<CoverSqlRow> {
    let variants_json: String = row.get(9)?;
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        CoverAssetRow {
            id: row.get(4)?,
            edition_id: row.get(5)?,
            source_url: row.get(6)?,
            public_url: row.get(7)?,
            thumbnail_url: row.get(8)?,
            rights_basis: row.get(10)?,
            cache_policy: row.get(11)?,
            takedown_state: row.get(12)?,
            cached_path: row.get(13)?,
            variants: parse_variants(&variants_json),
        },
    ))
}

const COVER_SELECT: &str = "SELECT e.work_id, e.slug, e.format, e.published_on,
        a.id, a.edition_id, a.source_url, a.public_url, a.thumbnail_url,
        a.variants_json, a.rights_basis, a.cache_policy, a.takedown_state,
        a.cached_path
     FROM cover_assets a
     JOIN editions e ON e.id = a.edition_id";

fn load_rows_for_work(conn: &Connection, work_id: &[u8]) -> Result<Vec<CoverRow>> {
    let sql = format!("{COVER_SELECT} WHERE e.work_id = ?1 ORDER BY e.id, a.id");
    let mut statement = conn.prepare(&sql).context("prepare work cover rows")?;
    let mapped = statement.query_map(params![work_id], |row| {
        let (work_id, edition_slug, format, published_on, asset) = row_from_sql(row)?;
        Ok(CoverRow {
            work_id,
            edition_id: asset.edition_id.clone(),
            edition_slug,
            format,
            published_on,
            asset,
        })
    })?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_all_rows(conn: &Connection) -> Result<Vec<CoverRow>> {
    let sql = format!("{COVER_SELECT} ORDER BY e.work_id, e.id, a.id");
    let mut statement = conn.prepare(&sql).context("prepare all cover rows")?;
    let mapped = statement.query_map([], |row| {
        let (work_id, edition_slug, format, published_on, asset) = row_from_sql(row)?;
        Ok(CoverRow {
            work_id,
            edition_id: asset.edition_id.clone(),
            edition_slug,
            format,
            published_on,
            asset,
        })
    })?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Returns the policy-selected cover for `work_id`, or `None` when no asset is
/// displayable. Hidden, takedown, uncached, and hotlinked assets are rejected
/// by the shared policy.
pub fn selected_cover_for_work(
    conn: &Connection,
    work_id: &[u8],
) -> Result<Option<SelectedCoverRow>> {
    let mut rows = load_rows_for_work(conn, work_id)?;
    let Some(index) = select_row(work_id, &rows) else {
        return Ok(None);
    };
    Ok(Some(rows.remove(index).into_selected()))
}

/// Bulk variant of [`selected_cover_for_work`], used by list and export paths.
pub fn selected_covers_for_all_works(
    conn: &Connection,
) -> Result<HashMap<Vec<u8>, SelectedCoverRow>> {
    let rows = load_all_rows(conn)?;
    let mut grouped: HashMap<Vec<u8>, Vec<CoverRow>> = HashMap::new();
    for row in rows {
        grouped.entry(row.work_id.clone()).or_default().push(row);
    }

    let mut selected = HashMap::with_capacity(grouped.len());
    for (work_id, mut rows) in grouped {
        if let Some(index) = select_row(&work_id, &rows) {
            selected.insert(work_id, rows.remove(index).into_selected());
        }
    }
    Ok(selected)
}

/// Policy-selected covers for a bounded set of works.
///
/// List and detail pages only need covers for the works they render. Querying
/// the whole `cover_assets` table for every page (as
/// [`selected_covers_for_all_works`] does for export) wastes I/O and memory.
pub fn selected_covers_for_works(
    conn: &Connection,
    work_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, SelectedCoverRow>> {
    let mut selected = HashMap::with_capacity(work_ids.len());
    if work_ids.is_empty() {
        return Ok(selected);
    }
    for chunk in work_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "{COVER_SELECT} WHERE e.work_id IN ({placeholders}) ORDER BY e.work_id, e.id, a.id"
        );
        let mut statement = conn.prepare(&sql).context("prepare work cover subset")?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            let (work_id, edition_slug, format, published_on, asset) = row_from_sql(row)?;
            Ok(CoverRow {
                work_id,
                edition_id: asset.edition_id.clone(),
                edition_slug,
                format,
                published_on,
                asset,
            })
        })?;
        let mut grouped: HashMap<Vec<u8>, Vec<CoverRow>> = HashMap::new();
        for row in mapped {
            let row = row?;
            grouped.entry(row.work_id.clone()).or_default().push(row);
        }
        for (work_id, mut rows) in grouped {
            if let Some(index) = select_row(&work_id, &rows) {
                selected.insert(work_id, rows.remove(index).into_selected());
            }
        }
    }
    Ok(selected)
}

/// Visible cache-eligible assets missing an original or part of the variant set.
pub fn work_covers_for_backfill(conn: &Connection, limit: usize) -> Result<Vec<BackfillCover>> {
    let mut rows = load_all_rows(conn)?
        .into_iter()
        .filter(|row| cache_eligible(&row.asset))
        .map(CoverRow::into_backfill)
        .filter(|row| row.missing_original || row.missing_variants)
        .collect::<Vec<_>>();
    if limit > 0 {
        rows.truncate(limit);
    }
    Ok(rows)
}

/// Visible cache-eligible assets for a forced refresh.
pub fn work_covers_for_refresh(conn: &Connection, limit: usize) -> Result<Vec<BackfillCover>> {
    let mut rows = load_all_rows(conn)?
        .into_iter()
        .filter(|row| cache_eligible(&row.asset))
        .map(CoverRow::into_backfill)
        .collect::<Vec<_>>();
    if limit > 0 {
        rows.truncate(limit);
    }
    Ok(rows)
}

/// Returns one asset row by id.
pub fn get_cover_asset(conn: &Connection, asset_id: &[u8]) -> Result<Option<CoverAssetRow>> {
    let sql = format!("{COVER_SELECT} WHERE a.id = ?1 LIMIT 1");
    let mut statement = conn.prepare(&sql)?;
    let row = statement
        .query_row(params![asset_id], |row| {
            let (_, _, _, _, asset) = row_from_sql(row)?;
            Ok(asset)
        })
        .optional()?;
    Ok(row)
}

/// Finds one asset by source URL or by edition id (UUID text or raw bytes).
pub fn find_cover_asset(
    conn: &Connection,
    asset_id: Option<&str>,
    edition_id: Option<&str>,
    source_url: Option<&str>,
) -> Result<Option<CoverAssetRow>> {
    if let Some(asset_id) = asset_id {
        let id = Uuid::parse_str(asset_id).context("parse asset id")?;
        return get_cover_asset(conn, id.as_bytes());
    }
    if let Some(edition_id) = edition_id {
        let uuid = Uuid::parse_str(edition_id).context("parse edition id")?;
        let mut statement = conn.prepare(
            "SELECT a.id FROM cover_assets a
             WHERE a.edition_id = ?1 ORDER BY a.id LIMIT 1",
        )?;
        let id: Option<Vec<u8>> = statement
            .query_row(params![uuid.as_bytes()], |row| row.get(0))
            .optional()?;
        return id
            .map(|id| get_cover_asset(conn, &id))
            .transpose()
            .map(Option::flatten);
    }
    if let Some(source_url) = source_url {
        let mut statement =
            conn.prepare("SELECT id FROM cover_assets WHERE source_url = ?1 ORDER BY id LIMIT 1")?;
        let id: Option<Vec<u8>> = statement
            .query_row(params![source_url], |row| row.get(0))
            .optional()?;
        return id
            .map(|id| get_cover_asset(conn, &id))
            .transpose()
            .map(Option::flatten);
    }
    Ok(None)
}

/// Inserts or updates one cover asset and its edition assignment.
pub fn upsert_cover_asset(conn: &Connection, asset: &CoverAssetRow) -> Result<()> {
    if asset.id.is_empty() || asset.edition_id.is_empty() {
        bail!("cover asset id and edition id must not be empty");
    }
    let variants_json = asset.variants_json();
    let tx = conn.unchecked_transaction().context("begin cover upsert")?;
    tx.execute(
        "INSERT INTO cover_assets(
             id, edition_id, source_url, public_url, thumbnail_url,
             rights_basis, cache_policy, takedown_state, cached_path, variants_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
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
        params![
            &asset.id,
            &asset.edition_id,
            asset.source_url.as_deref(),
            asset.public_url.as_deref(),
            asset.thumbnail_url.as_deref(),
            asset.rights_basis.as_deref(),
            asset.cache_policy.as_deref(),
            &asset.takedown_state,
            asset.cached_path.as_deref(),
            variants_json,
        ],
    )
    .context("upsert cover asset")?;
    assign_cover(&tx, &asset.edition_id, &asset.id)?;
    tx.commit().context("commit cover upsert")?;
    Ok(())
}

/// Assigns an asset to an edition (one public asset per edition).
pub fn assign_cover(conn: &Connection, edition_id: &[u8], asset_id: &[u8]) -> Result<()> {
    conn.execute(
        "INSERT INTO cover_assignments(edition_id, cover_asset_id)
         VALUES (?1, ?2)
         ON CONFLICT(edition_id) DO UPDATE SET cover_asset_id = excluded.cover_asset_id",
        params![edition_id, asset_id],
    )
    .context("assign cover")?;
    Ok(())
}

/// Lists every asset attached to an edition.
pub fn list_covers_for_edition(conn: &Connection, edition_id: &[u8]) -> Result<Vec<CoverAssetRow>> {
    let sql = format!("{COVER_SELECT} WHERE a.edition_id = ?1 ORDER BY a.id");
    let mut statement = conn.prepare(&sql)?;
    let mapped = statement.query_map(params![edition_id], |row| {
        let (_, _, _, _, asset) = row_from_sql(row)?;
        Ok(asset)
    })?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Deletes every asset and assignment for an edition; returns the asset count.
pub fn delete_covers_for_edition(conn: &Connection, edition_id: &[u8]) -> Result<usize> {
    let tx = conn.unchecked_transaction().context("begin cover delete")?;
    tx.execute(
        "DELETE FROM cover_assignments WHERE edition_id = ?1",
        params![edition_id],
    )?;
    let deleted = tx.execute(
        "DELETE FROM cover_assets WHERE edition_id = ?1",
        params![edition_id],
    )?;
    tx.commit().context("commit cover delete")?;
    Ok(deleted)
}

/// Deletes one asset and any assignment referring to it.
pub fn delete_cover_asset(conn: &Connection, asset_id: &[u8]) -> Result<usize> {
    let tx = conn.unchecked_transaction().context("begin cover delete")?;
    tx.execute(
        "DELETE FROM cover_assignments WHERE cover_asset_id = ?1",
        params![asset_id],
    )?;
    let deleted = tx.execute("DELETE FROM cover_assets WHERE id = ?1", params![asset_id])?;
    tx.commit().context("commit cover delete")?;
    Ok(deleted)
}

/// Persists cache metadata after a successful pipeline pass.
pub fn update_cover_cache(
    conn: &Connection,
    asset_id: &[u8],
    public_url: Option<&str>,
    cached_path: Option<&str>,
    thumbnail_url: Option<&str>,
    variants: &[CoverVariantRow],
) -> Result<()> {
    let variants_json = serde_json::to_string(variants).context("encode cover variants")?;
    conn.execute(
        "UPDATE cover_assets
         SET public_url = ?1, cached_path = ?2, thumbnail_url = ?3, variants_json = ?4
         WHERE id = ?5",
        params![
            public_url,
            cached_path,
            thumbnail_url,
            variants_json,
            asset_id
        ],
    )
    .context("update cover cache metadata")?;
    Ok(())
}

/// Clears cache metadata for an asset after a local/R2 purge.
pub fn clear_cover_cache(conn: &Connection, asset_id: &[u8]) -> Result<()> {
    conn.execute(
        "UPDATE cover_assets
         SET public_url = NULL, cached_path = NULL, thumbnail_url = NULL,
             variants_json = '[]'
         WHERE id = ?1",
        params![asset_id],
    )
    .context("clear cover cache metadata")?;
    Ok(())
}

/// Coverage counts for `hiraeth covers audit --json`.
pub fn audit_covers(conn: &Connection) -> Result<CoverAudit> {
    let rows = load_all_rows(conn)?;
    let assets = rows.len();
    let eligible = rows.iter().filter(|row| cache_eligible(&row.asset)).count();
    let visible = rows
        .iter()
        .filter(|row| TakedownState::parse(&row.asset.takedown_state).is_visible())
        .count();
    let cached = rows
        .iter()
        .filter(|row| row.asset.has_cached_original())
        .count();
    let variants_complete = rows
        .iter()
        .filter(|row| row.asset.variants_complete())
        .count();
    let missing_cache = rows
        .iter()
        .filter(|row| cache_eligible(&row.asset) && !row.asset.has_cached_original())
        .count();
    let missing_variants = rows
        .iter()
        .filter(|row| {
            cache_eligible(&row.asset)
                && row.asset.has_cached_original()
                && !row.asset.variants_complete()
        })
        .count();
    Ok(CoverAudit {
        assets,
        eligible,
        visible,
        hidden: assets.saturating_sub(visible),
        cached,
        variants_complete,
        missing_cache,
        missing_variants,
    })
}

/// Converts a persisted row into the shared policy candidate.
fn candidate_for(row: &CoverRow) -> CoverCandidate {
    let cache_eligible = row.asset.cache_policy.as_deref() == Some("cache_allowed")
        && row.asset.rights_basis.as_deref() == Some("local_cache_permitted");
    CoverCandidate {
        edition_id: id_text(&row.edition_id),
        format: row
            .format
            .as_deref()
            .map(CoverFormat::parse)
            .unwrap_or_else(|| CoverFormat::parse("")),
        published_on: row.published_on.and_then(date_from_epoch_days),
        takedown_state: TakedownState::parse(&row.asset.takedown_state),
        cached_path: cache_eligible
            .then(|| row.asset.cached_path.as_ref().map(PathBuf::from))
            .flatten(),
        source_url: row.asset.source_url.clone(),
        public_url: cache_eligible
            .then(|| local_public_url(&row.asset))
            .flatten(),
    }
}

fn select_row(work_id: &[u8], rows: &[CoverRow]) -> Option<usize> {
    let candidates = rows.iter().map(candidate_for).collect::<Vec<_>>();
    let work_id_text = id_text(work_id);
    let selected = select_cover(&work_id_text, &candidates)?;
    candidates
        .iter()
        .position(|candidate| std::ptr::eq(candidate, selected.candidate))
}

fn cache_eligible(asset: &CoverAssetRow) -> bool {
    TakedownState::parse(&asset.takedown_state).is_visible()
        && asset
            .source_url
            .as_deref()
            .is_some_and(|url| url.trim_start().starts_with("https://"))
        && asset.cache_policy.as_deref() == Some("cache_allowed")
        && asset.rights_basis.as_deref() == Some("local_cache_permitted")
}

/// Derives a same-origin URL from the public URL or the cached file name.
pub fn local_public_url(asset: &CoverAssetRow) -> Option<String> {
    if let Some(name) = asset.public_url.as_deref().and_then(local_cover_name) {
        return Some(format!("/covers/cache/{name}"));
    }
    let name = Path::new(asset.cached_path.as_deref()?)
        .file_name()
        .and_then(|value| value.to_str())?;
    validate_name(name).ok()?;
    Some(format!("/covers/cache/{name}"))
}

fn localize_cover_url(url: &str) -> Option<String> {
    if let Some(name) = local_cover_name(url) {
        return Some(format!("/covers/cache/{name}"));
    }
    // Some imported rows store a filesystem path (`priv/static/covers/cache/…`)
    // instead of the public URL. Derive the validated public name from the
    // `covers/cache/` component; remote URLs still fail closed.
    if url.contains("://") {
        return None;
    }
    let normalized = url.replace('\\', "/");
    let marker = "covers/cache/";
    let index = normalized.find(marker)?;
    let tail = &normalized[index + marker.len()..];
    let name = tail.split('/').next()?;
    validate_name(name).ok()?;
    Some(format!("/covers/cache/{name}"))
}

fn local_cover_name(url: &str) -> Option<&str> {
    let name = url.strip_prefix("/covers/cache/")?;
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    validate_name(name).ok()?;
    Some(name)
}

fn parse_variants(json: &str) -> Vec<CoverVariantRow> {
    let Ok(values) = serde_json::from_str::<Vec<Value>>(json) else {
        return Vec::new();
    };
    values.into_iter().filter_map(normalize_variant).collect()
}

/// Accepts both the current `{"url": "/covers/cache/…"}` shape and the legacy
/// importer shape `{"path": "priv/static/covers/cache/…"}`. Legacy rows would
/// otherwise deserialize to `None` and silently remove every responsive
/// variant, forcing pages to load full-size originals.
fn normalize_variant(value: Value) -> Option<CoverVariantRow> {
    let width = value.get("width")?.as_u64()?;
    let width = u32::try_from(width).ok()?;
    let format = value.get("format")?.as_str()?.to_ascii_lowercase();
    let format = match format.as_str() {
        "webp" => "webp".to_string(),
        "jpg" | "jpeg" => "jpg".to_string(),
        _ => return None,
    };
    let raw = value
        .get("url")
        .or_else(|| value.get("path"))?
        .as_str()?
        .to_string();
    let url = localize_cover_url(&raw)?;
    Some(CoverVariantRow {
        url,
        format,
        width,
        sha256: value
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::to_string),
        bytes: value.get("bytes").and_then(Value::as_u64),
    })
}

fn date_from_epoch_days(days: i64) -> Option<Date> {
    let julian = i32::try_from(days.checked_add(UNIX_EPOCH_JULIAN_DAY)?).ok()?;
    Date::from_julian_day(julian).ok()
}

fn id_text(id: &[u8]) -> String {
    Uuid::from_slice(id)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| id.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    const WORK_A: [u8; 16] = [1; 16];
    const WORK_B: [u8; 16] = [2; 16];
    const WORK_C: [u8; 16] = [3; 16];
    const PUB: [u8; 16] = [9; 16];

    fn setup() -> Store {
        let store = Store::open_in_memory().expect("in-memory store");
        store
            .conn
            .execute(
                "INSERT INTO publishers(id, slug, name) VALUES (?1, 'test-press', 'Test Press')",
                params![&PUB[..]],
            )
            .expect("publisher");
        for (id, slug) in [(WORK_A, "work-a"), (WORK_B, "work-b"), (WORK_C, "work-c")] {
            store
                .conn
                .execute(
                    "INSERT INTO works(id, slug, title) VALUES (?1, ?2, ?2)",
                    params![&id[..], slug],
                )
                .expect("work");
        }
        store
    }

    fn edition(store: &Store, id: [u8; 16], work: [u8; 16], slug: &str, format: &str, days: i64) {
        store
            .conn
            .execute(
                "INSERT INTO editions(
                     id, work_id, publisher_id, slug, title, format, published_on
                 ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)",
                params![&id[..], &work[..], &PUB[..], slug, format, days],
            )
            .expect("edition");
    }

    fn variants() -> Vec<CoverVariantRow> {
        let mut values = Vec::new();
        for width in VARIANT_WIDTHS {
            for format in ["webp", "jpg"] {
                values.push(CoverVariantRow {
                    url: format!(
                        "/covers/cache/{}-{width}w-{}.{format}",
                        "a".repeat(64),
                        "b".repeat(64)
                    ),
                    format: format.to_string(),
                    width,
                    sha256: Some("b".repeat(64)),
                    bytes: Some(123),
                });
            }
        }
        values
    }

    fn asset(
        id: [u8; 16],
        edition: [u8; 16],
        url: &str,
        cached: Option<&str>,
        state: &str,
        variants: Vec<CoverVariantRow>,
    ) -> CoverAssetRow {
        CoverAssetRow {
            id: id.to_vec(),
            edition_id: edition.to_vec(),
            source_url: Some(url.to_string()),
            public_url: None,
            thumbnail_url: None,
            rights_basis: Some("local_cache_permitted".to_string()),
            cache_policy: Some("cache_allowed".to_string()),
            takedown_state: state.to_string(),
            cached_path: cached.map(str::to_string),
            variants,
        }
    }

    fn insert(store: &Store, value: &CoverAssetRow) {
        upsert_cover_asset(&store.conn, value).expect("upsert cover");
    }

    #[test]
    fn selects_newest_trade_cover_and_falls_back() {
        let store = setup();
        edition(
            &store,
            [11; 16],
            WORK_A,
            "work-a-paperback",
            "paperback",
            18_000,
        );
        edition(
            &store,
            [12; 16],
            WORK_A,
            "work-a-hardcover",
            "hardcover",
            19_000,
        );
        edition(&store, [13; 16], WORK_B, "work-b-ebook", "ebook", 20_000);
        edition(&store, [14; 16], WORK_A, "work-a-ebook", "ebook", 21_000);
        insert(
            &store,
            &asset(
                [21; 16],
                [11; 16],
                "https://covers.test/a-paperback.jpg",
                Some("/cache/a-paperback.jpg"),
                "visible",
                variants(),
            ),
        );
        insert(
            &store,
            &asset(
                [22; 16],
                [12; 16],
                "https://covers.test/a-hardcover.jpg",
                Some("/cache/a-hardcover.jpg"),
                "visible",
                variants(),
            ),
        );
        insert(
            &store,
            &asset(
                [23; 16],
                [13; 16],
                "https://covers.test/b-ebook.jpg",
                Some("/cache/b-ebook.jpg"),
                "visible",
                variants(),
            ),
        );
        insert(
            &store,
            &asset(
                [24; 16],
                [14; 16],
                "https://covers.test/a-ebook.jpg",
                Some("/cache/a-ebook.jpg"),
                "visible",
                variants(),
            ),
        );

        let selected = selected_cover_for_work(&store.conn, &WORK_A)
            .expect("query")
            .expect("cover");
        assert_eq!(selected.edition_id, vec![14; 16]);
        assert_eq!(selected.cover.id, vec![24; 16]);
        assert_eq!(
            selected.public_url().as_deref(),
            Some("/covers/cache/a-ebook.jpg")
        );
        assert_eq!(selected.responsive_variants().len(), 6);

        let fallback = selected_cover_for_work(&store.conn, &WORK_B)
            .expect("query")
            .expect("fallback cover");
        assert_eq!(fallback.edition_id, vec![13; 16]);
    }

    #[test]
    fn legacy_variant_paths_are_localized_and_remote_variants_are_dropped() {
        let source = "a".repeat(64);
        let content = "b".repeat(64);
        let json = format!(
            r#"[{{"path":"priv/static/covers/cache/{source}-200w-{content}.jpg","format":"jpg","width":200,"sha256":"{content}","bytes":10}},{{"url":"https://cdn.example.test/{source}-400w.jpg","format":"jpg","width":400}}]"#
        );
        let variants = parse_variants(&json);
        assert_eq!(variants.len(), 1);
        assert_eq!(
            variants[0].url,
            format!("/covers/cache/{source}-200w-{content}.jpg")
        );
        assert!(variants[0].is_local());
    }

    #[test]
    fn filesystem_thumbnail_paths_are_localized() {
        let name = format!("{}-thumb.jpg", "c".repeat(64));
        let asset = CoverAssetRow {
            id: vec![1; 16],
            edition_id: vec![2; 16],
            source_url: Some("https://covers.example.test/x.jpg".to_string()),
            public_url: None,
            thumbnail_url: Some(format!("priv/static/covers/cache/{name}")),
            rights_basis: Some("local_cache_permitted".to_string()),
            cache_policy: Some("cache_allowed".to_string()),
            takedown_state: "visible".to_string(),
            cached_path: None,
            variants: Vec::new(),
        };
        assert_eq!(
            asset.display_thumbnail_url(),
            Some(format!("/covers/cache/{name}"))
        );
    }

    #[test]
    fn hides_takedown_uncached_and_hotlinked_assets() {
        let store = setup();
        edition(&store, [31; 16], WORK_A, "a-paperback", "paperback", 18_000);
        edition(&store, [32; 16], WORK_A, "a-hardcover", "hardcover", 19_000);
        insert(
            &store,
            &asset(
                [41; 16],
                [31; 16],
                "https://covers.test/a.jpg",
                Some("/cache/a.jpg"),
                "takedown",
                variants(),
            ),
        );
        insert(
            &store,
            &asset(
                [42; 16],
                [32; 16],
                "https://covers.test/b.jpg",
                None,
                "visible",
                variants(),
            ),
        );
        assert!(
            selected_cover_for_work(&store.conn, &WORK_A)
                .expect("query")
                .is_none()
        );

        let hotlink = asset(
            [43; 16],
            [32; 16],
            "https://covers.test/c.jpg",
            None,
            "visible",
            variants(),
        );
        insert(&store, &hotlink);
        assert!(
            selected_cover_for_work(&store.conn, &WORK_A)
                .expect("query")
                .is_none()
        );

        let local = asset(
            [44; 16],
            [32; 16],
            "https://covers.test/d.jpg",
            Some("/cache/d.jpg"),
            "visible",
            variants(),
        );
        insert(&store, &local);
        let selected = selected_cover_for_work(&store.conn, &WORK_A)
            .expect("query")
            .expect("cover");
        assert_eq!(
            selected.public_url().as_deref(),
            Some("/covers/cache/d.jpg"),
            "the public URL is derived from the cached file name"
        );

        edition(&store, [33; 16], WORK_C, "c-link-only", "paperback", 18_000);
        let mut ineligible = asset(
            [45; 16],
            [33; 16],
            "https://covers.test/link-only.jpg",
            Some("/cache/link-only.jpg"),
            "visible",
            variants(),
        );
        ineligible.cache_policy = Some("link_only".to_string());
        insert(&store, &ineligible);
        assert!(
            selected_cover_for_work(&store.conn, &WORK_C)
                .expect("query")
                .is_none(),
            "link-only assets are not cache eligible"
        );
    }

    #[test]
    fn lists_upserts_and_deletes_by_edition() {
        let store = setup();
        edition(&store, [51; 16], WORK_A, "a-paperback", "paperback", 18_000);
        let value = asset(
            [61; 16],
            [51; 16],
            "https://covers.test/a.jpg",
            None,
            "visible",
            variants(),
        );
        insert(&store, &value);
        let listed = list_covers_for_edition(&store.conn, &[51; 16]).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].variants.len(), 6);

        let mut updated = listed[0].clone();
        updated.cached_path = Some("/cache/a.jpg".to_string());
        upsert_cover_asset(&store.conn, &updated).expect("update");
        assert_eq!(
            list_covers_for_edition(&store.conn, &[51; 16]).expect("list")[0]
                .cached_path
                .as_deref(),
            Some("/cache/a.jpg")
        );

        assert_eq!(
            delete_covers_for_edition(&store.conn, &[51; 16]).expect("delete"),
            1
        );
        assert!(
            list_covers_for_edition(&store.conn, &[51; 16])
                .expect("list")
                .is_empty()
        );
    }

    #[test]
    fn backfill_scope_finds_missing_original_and_variants() {
        let store = setup();
        edition(&store, [71; 16], WORK_A, "a-paperback", "paperback", 18_000);
        edition(&store, [72; 16], WORK_B, "b-paperback", "paperback", 18_000);
        edition(&store, [73; 16], WORK_C, "c-paperback", "paperback", 18_000);
        insert(
            &store,
            &asset(
                [81; 16],
                [71; 16],
                "https://covers.test/a.jpg",
                None,
                "visible",
                Vec::new(),
            ),
        );
        insert(
            &store,
            &asset(
                [82; 16],
                [72; 16],
                "https://covers.test/b.jpg",
                Some("/cache/b.jpg"),
                "visible",
                vec![variants()[0].clone()],
            ),
        );
        insert(
            &store,
            &asset(
                [83; 16],
                [73; 16],
                "https://covers.test/c.jpg",
                Some("/cache/c.jpg"),
                "takedown",
                vec![],
            ),
        );

        let rows = work_covers_for_backfill(&store.conn, 10).expect("backfill");
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.missing_original && row.work_id == WORK_A)
        );
        assert!(
            rows.iter()
                .any(|row| row.missing_variants && row.work_id == WORK_B)
        );
        assert!(!rows.iter().any(|row| row.work_id == WORK_C));
    }

    #[test]
    fn bulk_selection_matches_per_work_selection() {
        let store = setup();
        edition(&store, [91; 16], WORK_A, "a-paperback", "paperback", 18_000);
        edition(&store, [92; 16], WORK_B, "b-ebook", "ebook", 19_000);
        insert(
            &store,
            &asset(
                [101; 16],
                [91; 16],
                "https://covers.test/a.jpg",
                Some("/cache/a.jpg"),
                "visible",
                variants(),
            ),
        );
        insert(
            &store,
            &asset(
                [102; 16],
                [92; 16],
                "https://covers.test/b.jpg",
                Some("/cache/b.jpg"),
                "visible",
                variants(),
            ),
        );
        let bulk = selected_covers_for_all_works(&store.conn).expect("bulk");
        assert_eq!(bulk.len(), 2);
        for work in [WORK_A, WORK_B] {
            let one = selected_cover_for_work(&store.conn, &work)
                .expect("one")
                .expect("cover");
            assert_eq!(
                bulk.get(work.as_slice()).expect("bulk row").cover.id,
                one.cover.id
            );
        }
    }

    #[test]
    fn audit_counts_cache_coverage() {
        let store = setup();
        edition(
            &store,
            [111; 16],
            WORK_A,
            "a-paperback",
            "paperback",
            18_000,
        );
        edition(
            &store,
            [112; 16],
            WORK_B,
            "b-paperback",
            "paperback",
            18_000,
        );
        insert(
            &store,
            &asset(
                [121; 16],
                [111; 16],
                "https://covers.test/a.jpg",
                Some("/cache/a.jpg"),
                "visible",
                variants(),
            ),
        );
        insert(
            &store,
            &asset(
                [122; 16],
                [112; 16],
                "https://covers.test/b.jpg",
                None,
                "visible",
                Vec::new(),
            ),
        );
        let audit = audit_covers(&store.conn).expect("audit");
        assert_eq!(audit.assets, 2);
        assert_eq!(audit.eligible, 2);
        assert_eq!(audit.cached, 1);
        assert_eq!(audit.variants_complete, 1);
        assert_eq!(audit.missing_cache, 1);
    }
}
