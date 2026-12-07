//! Cover cache serving/refill, purge, fetch adapter, and worker job execution.

use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use hiraeth_covers::cache::{CoverCache, original_name, sha256_hex, validate_name};
use hiraeth_covers::pipeline::{
    BackfillInput, CoverAsset, CoverPipeline, PersistenceError, RefreshInput, SourceFetcher,
    VariantInput,
};
use hiraeth_covers::policy::{CoverFormat, TakedownState};
use hiraeth_covers::store::{CoverStore, S3Store};
use hiraeth_fetch::policy::{PolicyResolver, UrlPolicy};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use time::Date;
use uuid::Uuid;

use super::{AppState, content_type, not_found, open_write_conn, require_admin};

const DEFAULT_CACHE_ROOT: &str = "priv/static/covers/cache";
const DEFAULT_CACHE_MAX_BYTES: u64 = 1_073_741_824;
const DEFAULT_FETCH_MAX_BYTES: u64 = 40 * 1024 * 1024;
const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;

/// A validated public cache path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverPath {
    pub name: String,
    pub kind: CoverPathKind,
    /// Expected SHA-256 for immutable variants.
    pub content_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverPathKind {
    Original,
    Variant,
    Thumbnail,
}

impl CoverPathKind {
    fn cache_control(self) -> &'static str {
        match self {
            Self::Variant => "public, max-age=31536000, immutable",
            Self::Original | Self::Thumbnail => "public, max-age=86400",
        }
    }
}

/// Validates the public `/covers/cache/<name>` surface.
///
/// Only a single flat, content-addressed name is accepted. Originals are
/// `<source-sha256>.<image-ext>`, variants are
/// `<source-sha256>-<200|400|800>w-<content-sha256>.<webp|jpg>`, and thumbnails
/// are `<source-sha256>-thumb.jpg`.
#[must_use]
pub fn validate_cover_path(raw: &str) -> Option<CoverPath> {
    let name = raw.trim_start_matches('/');
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        return None;
    }
    validate_name(name).ok()?;
    let (stem, extension) = name.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif") {
        return None;
    }

    if is_lower_sha256(stem) {
        return Some(CoverPath {
            name: name.to_string(),
            kind: CoverPathKind::Original,
            content_sha256: None,
        });
    }
    if let Some(source_hash) = stem.strip_suffix("-thumb")
        && is_lower_sha256(source_hash)
        && extension == "jpg"
    {
        return Some(CoverPath {
            name: name.to_string(),
            kind: CoverPathKind::Thumbnail,
            content_sha256: None,
        });
    }

    let parts = stem.split('-').collect::<Vec<_>>();
    if parts.len() == 3
        && parts[1] == "thumb"
        && is_lower_sha256(parts[0])
        && is_lower_sha256(parts[2])
        && extension == "jpg"
    {
        return Some(CoverPath {
            name: name.to_string(),
            kind: CoverPathKind::Thumbnail,
            content_sha256: Some(parts[2].to_string()),
        });
    }
    if parts.len() == 3 && is_lower_sha256(parts[0]) && is_lower_sha256(parts[2]) {
        let width = parts[1].strip_suffix('w')?.parse::<u32>().ok()?;
        if matches!(width, 200 | 400 | 800) && matches!(extension.as_str(), "webp" | "jpg") {
            return Some(CoverPath {
                name: name.to_string(),
                kind: CoverPathKind::Variant,
                content_sha256: Some(parts[2].to_string()),
            });
        }
    }
    None
}

fn is_lower_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Serves a local cache file, refilling it from R2 on a miss for a validated
/// content-addressed name.
pub(crate) async fn cover_file(State(state): State<AppState>, Path(raw): Path<String>) -> Response {
    let Some(cover) = validate_cover_path(&raw) else {
        return not_found().into_response();
    };

    let cache_root = state.cover_cache.clone();
    let cache = CoverCache::new(&cache_root);
    let local_path = cache_root.join(&cover.name);

    let mut body = crate::read_static_file(&local_path).await.ok();

    if body.is_none()
        && let Some(store) = state.cover_store.clone()
    {
        let key = format!("covers/cache/{}", cover.name);
        let key_for_log = key.clone();
        let fetched = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || store.get(&key)),
        )
        .await;
        match fetched {
            Ok(Ok(Ok(Some(bytes)))) => {
                body = Some(bytes);
            }
            Ok(Ok(Ok(None))) => {}
            Ok(Ok(Err(error))) => eprintln!("cover refill {key_for_log} failed: {error}"),
            Ok(Err(error)) => eprintln!("cover refill worker failed: {error}"),
            Err(_) => eprintln!("cover refill {key_for_log} timed out"),
        }
    }

    let Some(body) = body else {
        return not_found().into_response();
    };
    if let Some(expected) = cover.content_sha256.as_deref()
        && sha256_hex(&body) != expected
    {
        eprintln!("cover cache hash mismatch for {}", cover.name);
        return not_found().into_response();
    }

    // A cold local cache can serve from the durable copy immediately; the
    // write is best-effort because serving the bytes is the primary contract.
    if !local_path.is_file()
        && let Err(error) = cache.write_named(&cover.name, &body)
    {
        eprintln!("cover cache write {} failed: {error}", cover.name);
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(FsPath::new(&cover.name))),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cover.kind.cache_control()),
    );
    (StatusCode::OK, headers, body).into_response()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PurgeRequest {
    pub asset_id: Option<String>,
    pub edition_id: Option<String>,
    pub source_url: Option<String>,
}

/// BasicAuth-protected purge endpoint. 404 when the admin credentials are not
/// configured; 401 without valid credentials.
pub(crate) async fn purge_cover(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<PurgeRequest>,
) -> Response {
    if let Some(response) = require_admin(&headers) {
        return response;
    }
    if request.asset_id.is_none() && request.edition_id.is_none() && request.source_url.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            "asset_id, edition_id, or source_url is required",
        )
            .into_response();
    }

    let db = state.db_path.clone();
    let cache_root = state.cover_cache.clone();
    let store = state.cover_store.clone();
    let result = tokio::task::spawn_blocking(move || {
        purge_asset(&db, &cache_root, store.as_deref(), &request)
    })
    .await;
    match result {
        Ok(Ok(Some(summary))) => (StatusCode::OK, Json(summary)).into_response(),
        Ok(Ok(None)) => not_found().into_response(),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error.to_string()})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error.to_string()})),
        )
            .into_response(),
    }
}

/// Deletes every local and durable copy named by one asset row, then clears
/// the cache metadata. Returns `None` when no asset matches.
pub fn purge_asset(
    db_path: &FsPath,
    cache_root: &FsPath,
    store: Option<&dyn CoverStore>,
    request: &PurgeRequest,
) -> Result<Option<Value>> {
    let conn = open_write_conn(db_path)?;
    let Some(asset) = hiraeth_store::covers::find_cover_asset(
        &conn,
        request.asset_id.as_deref(),
        request.edition_id.as_deref(),
        request.source_url.as_deref(),
    )?
    else {
        return Ok(None);
    };

    let mut names = HashSet::new();
    for url in std::iter::once(asset.public_url.as_deref())
        .chain(std::iter::once(asset.thumbnail_url.as_deref()))
        .chain(
            asset
                .variants
                .iter()
                .map(|variant| Some(variant.url.as_str())),
        )
        .flatten()
    {
        if let Some(name) = cover_name_from_url(url) {
            names.insert(name.to_string());
        }
    }
    if let Some(path) = asset.cached_path.as_deref()
        && let Some(name) = FsPath::new(path)
            .file_name()
            .and_then(|value| value.to_str())
        && validate_name(name).is_ok()
    {
        names.insert(name.to_string());
    }
    if let Some(source_url) = asset.source_url.as_deref()
        && let Ok(name) = original_name(source_url)
    {
        names.insert(name);
    }

    let mut deleted_local = 0usize;
    for name in &names {
        let path = cache_root.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => deleted_local += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("purge local {} failed: {error}", path.display()),
        }
    }

    let mut deleted_remote = 0usize;
    let mut remote_errors = Vec::new();
    if let Some(store) = store {
        for name in &names {
            let key = format!("covers/cache/{name}");
            match store.delete(&key) {
                Ok(()) => deleted_remote += 1,
                Err(error) => remote_errors.push(format!("{key}: {error}")),
            }
        }
    }
    hiraeth_store::covers::clear_cover_cache(&conn, &asset.id)?;

    Ok(Some(json!({
        "asset_id": uuid_text(&asset.id),
        "edition_id": uuid_text(&asset.edition_id),
        "names": names.into_iter().collect::<Vec<_>>(),
        "deleted_local": deleted_local,
        "deleted_remote": deleted_remote,
        "remote_errors": remote_errors,
    })))
}

fn cover_name_from_url(url: &str) -> Option<&str> {
    let name = url.strip_prefix("/covers/cache/")?;
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    validate_name(name).ok()?;
    Some(name)
}

/// R2/S3 configuration is opt-in via `HIRAETH_COVER_STORE=s3`.
pub fn configured_store() -> Result<Option<Arc<dyn CoverStore>>> {
    match std::env::var("HIRAETH_COVER_STORE")
        .unwrap_or_else(|_| "local".to_string())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "local" | "" => Ok(None),
        "s3" => {
            let store = S3Store::from_env()?.context(
                "HIRAETH_COVER_STORE=s3 requires R2_ENDPOINT, R2_BUCKET, \
                 R2_ACCESS_KEY_ID, and R2_SECRET_ACCESS_KEY",
            )?;
            Ok(Some(Arc::new(store)))
        }
        other => bail!("unsupported HIRAETH_COVER_STORE {other:?}"),
    }
}

pub fn cache_root() -> PathBuf {
    std::env::var("HIRAETH_COVER_CACHE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_CACHE_ROOT))
}

pub fn cache_max_bytes() -> u64 {
    std::env::var("HIRAETH_COVER_CACHE_MAX_BYTES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CACHE_MAX_BYTES)
}

/// True when the boot backfill switch is enabled.
///
/// `HIRAETH_COVER_BACKFILL_ON_BOOT` wins when set. Otherwise the default is
/// off in dev and on in production-like runtimes (`HIRAETH_ENV=production` or
/// a Railway environment).
#[must_use]
pub fn backfill_on_boot_from(value: Option<&str>, prod_like: bool) -> bool {
    match value.map(str::trim).map(str::to_ascii_lowercase) {
        Some(value) if matches!(value.as_str(), "true" | "1" | "yes" | "on") => true,
        Some(value) if matches!(value.as_str(), "false" | "0" | "no" | "off") => false,
        _ => prod_like,
    }
}

fn prod_like() -> bool {
    matches!(
        std::env::var("HIRAETH_ENV")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "production" | "prod"
    ) || std::env::var("RAILWAY_ENVIRONMENT").is_ok()
}

/// Enqueues the boot backfill once per boot when enabled. Enqueue failures are
/// logged, never fatal to the web server.
pub fn boot_backfill(db_path: &FsPath) {
    let enabled = backfill_on_boot_from(
        std::env::var("HIRAETH_COVER_BACKFILL_ON_BOOT")
            .ok()
            .as_deref(),
        prod_like(),
    );
    if !enabled {
        return;
    }
    match enqueue_boot_backfill(db_path) {
        Ok(value) => eprintln!("cover boot backfill enqueued: {value}"),
        Err(error) => eprintln!("cover boot backfill enqueue failed: {error:#}"),
    }
}

/// Enqueues the canonical boot job without consulting the environment switch.
/// Exposed for the boot-trigger test and operator tooling.
pub fn enqueue_boot_backfill(db_path: &FsPath) -> Result<Value> {
    super::enqueue_job(
        db_path,
        "covers.backfill",
        r#"{"limit":50,"reason":"boot"}"#,
    )
}

/// Policy-aware image fetch adapter.
///
/// `hiraeth-fetch`'s `FetchClient` cannot accept `image/*` content types, so
/// this adapter uses its stable `UrlPolicy` and DNS-pinning `PolicyResolver`
/// with a small image-only `ureq` request. It never follows redirects, rejects
/// non-image content, caps the body, and never accepts a URL outside the
/// provider cover-host allowlist.
pub struct HiraethCoverFetcher {
    agent: ureq::Agent,
    policy: UrlPolicy,
    max_bytes: u64,
}

impl HiraethCoverFetcher {
    #[must_use]
    pub fn new(hosts: impl IntoIterator<Item = String>) -> Self {
        let policy = UrlPolicy::new(hosts);
        let max_bytes = std::env::var("HIRAETH_COVER_MAX_BYTES")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_FETCH_MAX_BYTES);
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent("HiraethCoverFetch/0.1")
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            PolicyResolver::new(policy.clone()),
        );
        Self {
            agent,
            policy,
            max_bytes,
        }
    }
}

impl SourceFetcher for HiraethCoverFetcher {
    fn fetch(&self, source_url: &str) -> std::result::Result<Vec<u8>, String> {
        let url = self
            .policy
            .validate(source_url)
            .map_err(|error| error.to_string())?;
        let response = self
            .agent
            .get(url.as_str())
            .call()
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(format!("cover origin returned HTTP {status}"));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .ok_or_else(|| "cover origin did not send a content type".to_string())?;
        if !content_type.starts_with("image/") {
            return Err(format!(
                "cover origin content type is not an image: {content_type}"
            ));
        }
        if let Some(length) = response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            && length > self.max_bytes
        {
            return Err(format!("cover exceeds {} bytes", self.max_bytes));
        }
        response
            .into_body()
            .with_config()
            .limit(self.max_bytes)
            .read_to_vec()
            .map_err(|error| error.to_string())
    }
}

fn cover_hosts(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT cover_hosts_json FROM provider_sources
         WHERE enabled = 1 AND cover_cache_policy = 'cache_allowed'",
    )?;
    let values = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut hosts = Vec::new();
    for value in values {
        if let Ok(items) = serde_json::from_str::<Vec<String>>(&value) {
            for host in items {
                if !host.trim().is_empty() && !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
        }
    }
    Ok(hosts)
}

/// Runs `covers.backfill`, `covers.variants`, or `covers.refresh` for a bounded
/// batch and persists cache metadata through `hiraeth-store`.
pub fn run_job(db_path: &FsPath, kind: &str, payload: &Value) -> Result<Value> {
    run_job_with_root(db_path, kind, payload, &cache_root())
}

/// Testable variant of [`run_job`] with an explicit cache root.
pub fn run_job_with_root(
    db_path: &FsPath,
    kind: &str,
    payload: &Value,
    cache_root: &FsPath,
) -> Result<Value> {
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 500) as usize;
    let store = hiraeth_store::Store::open(db_path)?;
    let rows = match kind {
        "covers.backfill" | "covers.variants" => {
            hiraeth_store::covers::work_covers_for_backfill(&store.conn, limit)?
        }
        "covers.refresh" => hiraeth_store::covers::work_covers_for_refresh(&store.conn, limit)?,
        other => bail!("unsupported cover job kind {other:?}"),
    };

    let cache = CoverCache::new(cache_root);
    let durable = configured_store()?;
    let hosts = cover_hosts(&store.conn)?;
    let force = payload
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || kind == "covers.refresh";

    let mut asset_ids = HashMap::new();
    let mut assets = Vec::with_capacity(rows.len());
    for row in &rows {
        let edition_id = uuid_text(&row.edition_id);
        let source_url = row
            .asset
            .source_url
            .clone()
            .context("cover backfill row has no source URL")?;
        asset_ids.insert(
            (edition_id.clone(), source_url.clone()),
            row.asset.id.clone(),
        );
        assets.push(
            CoverAsset::new(
                uuid_text(&row.work_id),
                edition_id,
                row.format
                    .as_deref()
                    .map(CoverFormat::parse)
                    .unwrap_or_else(|| CoverFormat::parse("")),
                source_url,
            )
            .with_optional_published_on(row.published_on.and_then(date_from_epoch_days))
            .with_takedown_state(TakedownState::parse(&row.asset.takedown_state)),
        );
    }

    let job = match kind {
        "covers.backfill" => BackfillInput::new(assets).into(),
        "covers.variants" => VariantInput::new(assets).into(),
        "covers.refresh" => RefreshInput::new(assets).with_force(force).into(),
        other => bail!("unsupported cover job kind {other:?}"),
    };

    let mut pipeline = CoverPipeline::new(&cache);
    if let Some(store) = durable.clone() {
        pipeline = pipeline.with_shared_store(store);
    }
    if !hosts.is_empty() {
        pipeline = pipeline.with_fetcher(HiraethCoverFetcher::new(hosts));
    }

    let conn = &store.conn;
    let mut persisted = 0usize;
    let summary = pipeline.run(job, |record| {
        let Some(asset_id) = asset_ids.get(&(record.edition_id.clone(), record.source_url.clone()))
        else {
            return Err(PersistenceError::new(
                "persisted cover has no matching asset row",
            ));
        };
        let variants = record
            .variants
            .iter()
            .map(|variant| hiraeth_store::covers::CoverVariantRow {
                url: variant.public_url.clone(),
                format: variant.format.extension().to_string(),
                width: variant.requested_width,
                sha256: Some(variant.sha256.clone()),
                bytes: Some(variant.bytes),
            })
            .collect::<Vec<_>>();
        hiraeth_store::covers::update_cover_cache(
            conn,
            asset_id,
            Some(&record.public_url),
            Some(&record.original.path.to_string_lossy()),
            None,
            &variants,
        )
        .map_err(|error| PersistenceError::new(error.to_string()))?;
        persisted += 1;
        Ok(())
    });
    let prune = cache.prune_to_bytes(cache_max_bytes())?;
    Ok(json!({
        "kind": kind,
        "batch_limit": limit,
        "rows": rows.len(),
        "persisted": persisted,
        "summary": summary,
        "cache_bytes": cache.total_bytes()?,
        "prune": prune,
    }))
}

/// Processes up to `max_batches` bounded batches for the CLI sync command.
pub fn sync(db_path: &FsPath, kind: &str, limit: usize, max_batches: usize) -> Result<Value> {
    let mut batches = 0usize;
    let mut rows = 0usize;
    let mut persisted = 0usize;
    let mut originals = 0usize;
    let mut variants = 0usize;
    let mut failed = 0usize;
    let mut bytes = 0u64;
    for _ in 0..max_batches.max(1) {
        let result = run_job(db_path, kind, &json!({"limit": limit}))?;
        let batch_rows = result["rows"].as_u64().unwrap_or(0) as usize;
        rows += batch_rows;
        persisted += result["persisted"].as_u64().unwrap_or(0) as usize;
        originals += result["summary"]["originals_written"].as_u64().unwrap_or(0) as usize;
        variants += result["summary"]["variants_written"].as_u64().unwrap_or(0) as usize;
        failed += result["summary"]["failed"].as_u64().unwrap_or(0) as usize;
        bytes += result["summary"]["bytes_written"].as_u64().unwrap_or(0);
        batches += 1;
        if batch_rows == 0 || result["summary"]["processed"].as_u64().unwrap_or(0) == 0 {
            break;
        }
    }
    Ok(json!({
        "kind": kind,
        "batches": batches,
        "rows": rows,
        "persisted": persisted,
        "originals_written": originals,
        "variants_written": variants,
        "failed": failed,
        "bytes_written": bytes,
    }))
}

/// Coverage audit with local cache-byte evidence.
pub fn audit(db_path: &FsPath) -> Result<Value> {
    let conn = Connection::open(db_path)
        .with_context(|| format!("open SQLite database {}", db_path.display()))?;
    let audit = hiraeth_store::covers::audit_covers(&conn)?;
    let cache = CoverCache::new(cache_root());
    Ok(json!({
        "audit": audit,
        "cache": {
            "root": cache.root().display().to_string(),
            "bytes": cache.total_bytes()?,
            "max_bytes": cache_max_bytes(),
        }
    }))
}

/// Uploads every local cache file that the durable store does not already have
/// at the expected size.
pub fn upload(db_path: &FsPath) -> Result<Value> {
    let store = configured_store()?
        .context("upload requires HIRAETH_COVER_STORE=s3 and the R2_* environment")?;
    upload_with_store(db_path, store.as_ref(), &cache_root())
}

/// Testable upload implementation with an explicit store and cache root.
pub fn upload_with_store(
    _db_path: &FsPath,
    store: &dyn CoverStore,
    cache_root: &FsPath,
) -> Result<Value> {
    let cache = CoverCache::new(cache_root);
    let files = cache.list_files()?;
    let mut uploaded = 0usize;
    let mut unchanged = 0usize;
    let mut bytes = 0u64;
    for file in files {
        let Some(name) = file.path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if validate_cover_path(name).is_none() {
            continue;
        }
        let key = format!("covers/cache/{name}");
        if let Ok(Some(metadata)) = store.head(&key)
            && metadata.size == file.size
        {
            unchanged += 1;
            continue;
        }
        let body = std::fs::read(&file.path)
            .with_context(|| format!("read cache file {}", file.path.display()))?;
        store.put(&key, &body, content_type(FsPath::new(name)))?;
        uploaded += 1;
        bytes += body.len() as u64;
    }
    Ok(json!({
        "uploaded": uploaded,
        "unchanged": unchanged,
        "bytes": bytes,
    }))
}

fn date_from_epoch_days(days: i64) -> Option<Date> {
    let julian = i32::try_from(days.checked_add(UNIX_EPOCH_JULIAN_DAY)?).ok()?;
    Date::from_julian_day(julian).ok()
}

fn uuid_text(id: &[u8]) -> String {
    Uuid::from_slice(id)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| id.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppState, ResponseCache, basic_auth_gate};
    use axum::body::to_bytes;
    use base64::Engine as _;
    use hiraeth_covers::cache::CoverCache;
    use hiraeth_store::Store;
    use hiraeth_store::covers::{
        CoverAssetRow, CoverVariantRow, get_cover_asset, upsert_cover_asset,
    };
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb, RgbImage};
    use serde_json::json;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use uuid::Uuid;

    #[derive(Default)]
    struct FakeStore {
        objects: Mutex<HashMap<String, Vec<u8>>>,
        gets: AtomicUsize,
        deletes: AtomicUsize,
    }

    impl FakeStore {
        fn with(key: &str, body: &[u8]) -> Self {
            let store = Self::default();
            store
                .objects
                .lock()
                .unwrap()
                .insert(key.to_string(), body.to_vec());
            store
        }
    }

    impl CoverStore for FakeStore {
        fn configured(&self) -> bool {
            true
        }

        fn head(
            &self,
            key: &str,
        ) -> std::result::Result<
            Option<hiraeth_covers::store::ObjectMetadata>,
            hiraeth_covers::store::StoreError,
        > {
            Ok(self.objects.lock().unwrap().get(key).map(|body| {
                hiraeth_covers::store::ObjectMetadata {
                    key: key.to_string(),
                    size: body.len() as u64,
                    etag: None,
                }
            }))
        }

        fn get(
            &self,
            key: &str,
        ) -> std::result::Result<Option<Vec<u8>>, hiraeth_covers::store::StoreError> {
            self.gets.fetch_add(1, Ordering::Relaxed);
            Ok(self.objects.lock().unwrap().get(key).cloned())
        }

        fn put(
            &self,
            key: &str,
            body: &[u8],
            _content_type: &str,
        ) -> std::result::Result<(), hiraeth_covers::store::StoreError> {
            self.objects
                .lock()
                .unwrap()
                .insert(key.to_string(), body.to_vec());
            Ok(())
        }

        fn delete(&self, key: &str) -> std::result::Result<(), hiraeth_covers::store::StoreError> {
            self.deletes.fetch_add(1, Ordering::Relaxed);
            self.objects.lock().unwrap().remove(key);
            Ok(())
        }

        fn list_manifest(
            &self,
            prefix: &str,
        ) -> std::result::Result<
            Vec<hiraeth_covers::store::ObjectMetadata>,
            hiraeth_covers::store::StoreError,
        > {
            Ok(self
                .objects
                .lock()
                .unwrap()
                .iter()
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(key, body)| hiraeth_covers::store::ObjectMetadata {
                    key: key.clone(),
                    size: body.len() as u64,
                    etag: None,
                })
                .collect())
        }
    }

    fn state(cache_root: &FsPath, store: Option<Arc<dyn CoverStore>>) -> AppState {
        AppState {
            db: Arc::new(crate::ReadPool::from_connection(
                Connection::open_in_memory().expect("db"),
            )),
            db_path: cache_root.join("test.db"),
            site: cache_root.to_path_buf(),
            assets: cache_root.to_path_buf(),
            priv_static: cache_root.to_path_buf(),
            cover_cache: cache_root.to_path_buf(),
            cover_store: store,
            redirects: Arc::new(HashMap::new()),
            cache: Arc::new(Mutex::new(ResponseCache::new(8))),
            static_first: false,
            static_cache: Arc::new(Mutex::new(crate::StaticResponseCache::new())),
            edge_secrets: Vec::new(),
            base_url: "https://hiraeth.test".to_string(),
        }
    }

    async fn body(response: Response) -> (StatusCode, HeaderMap, Vec<u8>) {
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, headers, bytes.to_vec())
    }

    #[test]
    fn validates_only_flat_content_addressed_names() {
        let source = "a".repeat(64);
        let content = "b".repeat(64);
        assert_eq!(
            validate_cover_path(&format!("{source}.jpg")).unwrap().kind,
            CoverPathKind::Original
        );
        assert_eq!(
            validate_cover_path(&format!("/{source}-400w-{content}.webp"))
                .unwrap()
                .kind,
            CoverPathKind::Variant
        );
        assert_eq!(
            validate_cover_path(&format!("{source}-thumb.jpg"))
                .unwrap()
                .kind,
            CoverPathKind::Thumbnail
        );
        assert_eq!(
            validate_cover_path(&format!("{source}-thumb-{content}.jpg"))
                .unwrap()
                .kind,
            CoverPathKind::Thumbnail
        );
        for bad in [
            "../x.jpg",
            "a/b.jpg",
            "a\\b.jpg",
            "not-a-hash.jpg",
            &format!("{source}-300w-{content}.webp"),
            &format!("{content}-400w-{source}.gif"),
            &format!("{source}.txt"),
            "",
        ] {
            assert!(validate_cover_path(bad).is_none(), "accepted {bad:?}");
        }
    }

    #[tokio::test]
    async fn serves_local_original_and_variant_with_cache_headers() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let original_name = format!("{}.png", "a".repeat(64));
        cache.write_named(&original_name, b"png-bytes").unwrap();
        let state = state(root.path(), None);

        let (status, headers, bytes) =
            body(cover_file(State(state.clone()), Path(original_name.clone())).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"png-bytes");
        assert_eq!(headers["content-type"], "image/png");
        assert_eq!(headers["cache-control"], "public, max-age=86400");

        let body_bytes = b"webp-bytes";
        let content = sha256_hex(body_bytes);
        let variant_name = format!("{}-400w-{content}.webp", "b".repeat(64));
        cache.write_named(&variant_name, body_bytes).unwrap();
        let (status, headers, bytes) =
            body(cover_file(State(state), Path(variant_name)).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, body_bytes);
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );
    }

    #[tokio::test]
    async fn rejects_traversal_and_variant_hash_mismatch() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let state = state(root.path(), None);
        let bad_name = format!("{}-400w-{}.webp", "b".repeat(64), "c".repeat(64));
        cache.write_named(&bad_name, b"wrong-hash").unwrap();

        for name in ["../x.png", "a/b.png", "not-a-hash.png", bad_name.as_str()] {
            let (status, _, _) =
                body(cover_file(State(state.clone()), Path(name.to_string())).await).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name}");
        }
    }

    #[tokio::test]
    async fn refills_a_local_miss_from_the_durable_store() {
        let root = tempdir().unwrap();
        let name = format!("{}.jpg", "d".repeat(64));
        let key = format!("covers/cache/{name}");
        let fake = Arc::new(FakeStore::with(&key, b"jpeg-bytes"));
        let state = state(root.path(), Some(fake.clone()));

        let (status, _, bytes) =
            body(cover_file(State(state.clone()), Path(name.clone())).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"jpeg-bytes");
        assert_eq!(fake.gets.load(Ordering::Relaxed), 1);
        assert!(root.path().join(&name).is_file());

        let (status, _, _) = body(cover_file(State(state), Path(name)).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fake.gets.load(Ordering::Relaxed), 1, "second hit is local");
    }

    #[test]
    fn purge_deletes_local_remote_and_metadata() {
        let root = tempdir().unwrap();
        let db = root.path().join("catalog.db");
        let cache_root = root.path().join("cache");
        let source_url = "https://covers.example.test/purge.png";
        let cache = CoverCache::new(&cache_root);
        let stored = cache.store_original(source_url, b"png").unwrap();
        let name = stored.file.name.clone();
        let variant_url = format!("/covers/cache/{}", "e".repeat(64));
        let asset = CoverAssetRow {
            id: vec![7; 16],
            edition_id: vec![3; 16],
            source_url: Some(source_url.to_string()),
            public_url: Some(format!("/covers/cache/{name}")),
            thumbnail_url: None,
            rights_basis: Some("local_cache_permitted".to_string()),
            cache_policy: Some("cache_allowed".to_string()),
            takedown_state: "visible".to_string(),
            cached_path: Some(stored.file.path.display().to_string()),
            variants: vec![CoverVariantRow {
                url: variant_url.clone(),
                format: "webp".to_string(),
                width: 200,
                sha256: Some("f".repeat(64)),
                bytes: Some(10),
            }],
        };
        {
            let store = Store::open(&db).expect("db");
            store
                .conn
                .execute(
                    "INSERT INTO publishers(id, slug, name) VALUES (?1, 'p', 'P')",
                    rusqlite::params![&[9u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO works(id, slug, title) VALUES (?1, 'w', 'W')",
                    rusqlite::params![&[1u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO editions(id, work_id, publisher_id, slug, title)
                     VALUES (?1, ?2, ?3, 'e', 'E')",
                    rusqlite::params![&[3u8; 16][..], &[1u8; 16][..], &[9u8; 16][..]],
                )
                .unwrap();
            upsert_cover_asset(&store.conn, &asset).unwrap();
        }
        let variant_name = cover_name_from_url(&variant_url).unwrap();
        cache.write_named(variant_name, b"webp").unwrap();
        let fake = Arc::new(FakeStore::default());
        fake.objects
            .lock()
            .unwrap()
            .insert(format!("covers/cache/{name}"), b"png".to_vec());
        fake.objects
            .lock()
            .unwrap()
            .insert(format!("covers/cache/{variant_name}"), b"webp".to_vec());

        let request = PurgeRequest {
            asset_id: Some(Uuid::from_slice(&asset.id).unwrap().to_string()),
            edition_id: None,
            source_url: None,
        };
        let summary = purge_asset(&db, &cache_root, Some(fake.as_ref()), &request)
            .expect("purge")
            .expect("asset");
        assert_eq!(summary["deleted_local"], 2);
        assert_eq!(summary["deleted_remote"], 2);
        assert!(!stored.file.path.exists());
        assert!(!cache_root.join(variant_name).exists());
        assert!(fake.objects.lock().unwrap().is_empty());

        let conn = Connection::open(&db).unwrap();
        let row = get_cover_asset(&conn, &asset.id).unwrap().expect("row");
        assert!(row.cached_path.is_none());
        assert!(row.public_url.is_none());
        assert!(row.variants.is_empty());
    }

    #[test]
    fn basic_auth_gate_hides_unconfigured_and_rejects_bad_credentials() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            basic_auth_gate(&headers, None, None).unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            basic_auth_gate(&headers, Some("admin"), Some("secret"))
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode("admin:secret");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
        );
        assert!(basic_auth_gate(&headers, Some("admin"), Some("secret")).is_none());
        assert_eq!(
            basic_auth_gate(&headers, Some("admin"), Some("other"))
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn boot_switch_defaults_off_in_dev_and_on_in_prod() {
        assert!(!backfill_on_boot_from(None, false));
        assert!(backfill_on_boot_from(None, true));
        assert!(backfill_on_boot_from(Some("true"), false));
        assert!(!backfill_on_boot_from(Some("0"), true));
        assert!(backfill_on_boot_from(Some("garbage"), true));
    }

    #[test]
    fn fetch_adapter_rejects_non_allowlisted_and_non_https_urls_without_network() {
        let fetcher = HiraethCoverFetcher::new(vec!["covers.example.test".to_string()]);
        assert!(fetcher.fetch("https://other.example.test/a.jpg").is_err());
        assert!(fetcher.fetch("http://covers.example.test/a.jpg").is_err());
        assert!(fetcher.fetch("https://127.0.0.1/a.jpg").is_err());
    }

    fn fixture() -> Vec<u8> {
        let image: RgbImage = ImageBuffer::from_fn(800, 1200, |x, y| {
            Rgb([(x * 255 / 799) as u8, 80, (y * 255 / 1199) as u8])
        });
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn variants_job_persists_six_variants_from_cached_original() {
        let root = tempdir().unwrap();
        let db = root.path().join("catalog.db");
        let cache_root = root.path().join("cache");
        let source_url = "https://covers.example.test/job.png";
        let cache = CoverCache::new(&cache_root);
        let stored = cache.store_original(source_url, &fixture()).unwrap();
        let asset_id = vec![8u8; 16];
        {
            let store = Store::open(&db).unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO publishers(id, slug, name) VALUES (?1, 'p', 'P')",
                    rusqlite::params![&[9u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO works(id, slug, title) VALUES (?1, 'w', 'W')",
                    rusqlite::params![&[1u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO editions(id, work_id, publisher_id, slug, title, format, published_on)
                     VALUES (?1, ?2, ?3, 'e', 'E', 'paperback', 18000)",
                    rusqlite::params![&[3u8; 16][..], &[1u8; 16][..], &[9u8; 16][..]],
                )
                .unwrap();
            upsert_cover_asset(
                &store.conn,
                &CoverAssetRow {
                    id: asset_id.clone(),
                    edition_id: vec![3; 16],
                    source_url: Some(source_url.to_string()),
                    public_url: None,
                    thumbnail_url: None,
                    rights_basis: Some("local_cache_permitted".to_string()),
                    cache_policy: Some("cache_allowed".to_string()),
                    takedown_state: "visible".to_string(),
                    cached_path: Some(stored.file.path.display().to_string()),
                    variants: Vec::new(),
                },
            )
            .unwrap();
        }

        let result =
            run_job_with_root(&db, "covers.variants", &json!({"limit": 10}), &cache_root).unwrap();
        assert_eq!(result["rows"], 1);
        assert_eq!(result["persisted"], 1);
        assert_eq!(result["summary"]["variants_written"], 6);
        let conn = Connection::open(&db).unwrap();
        let row = get_cover_asset(&conn, &asset_id).unwrap().expect("row");
        assert_eq!(row.responsive_variants().len(), 6);
        assert!(row.display_public_url().is_some());
    }
    #[test]
    fn load_book_uses_policy_selection_and_variants() {
        let root = tempdir().unwrap();
        let db = root.path().join("read.db");
        let mut variants = Vec::new();
        for width in [200, 400, 800] {
            for format in ["webp", "jpg"] {
                variants.push(CoverVariantRow {
                    url: format!(
                        "/covers/cache/{}-{width}w-{}.{format}",
                        "a".repeat(64),
                        "b".repeat(64)
                    ),
                    format: format.to_string(),
                    width,
                    sha256: Some("b".repeat(64)),
                    bytes: Some(10),
                });
            }
        }
        {
            let store = Store::open(&db).unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO publishers(id, slug, name) VALUES (?1, 'p', 'P')",
                    rusqlite::params![&[9u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO works(id, slug, title) VALUES (?1, 'policy-book', 'Policy Book')",
                    rusqlite::params![&[1u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO editions(id, work_id, publisher_id, slug, title, format, published_on)
                     VALUES (?1, ?2, ?3, 'policy-book-paperback-1', 'Policy Book', 'paperback', 18000)",
                    rusqlite::params![&[3u8; 16][..], &[1u8; 16][..], &[9u8; 16][..]],
                )
                .unwrap();
            upsert_cover_asset(
                &store.conn,
                &CoverAssetRow {
                    id: vec![8; 16],
                    edition_id: vec![3; 16],
                    source_url: Some("https://covers.example.test/policy.jpg".to_string()),
                    public_url: None,
                    thumbnail_url: None,
                    rights_basis: Some("local_cache_permitted".to_string()),
                    cache_policy: Some("cache_allowed".to_string()),
                    takedown_state: "visible".to_string(),
                    cached_path: Some("/covers/cache/policy.jpg".to_string()),
                    variants: variants.clone(),
                },
            )
            .unwrap();
        }
        let conn = Connection::open(&db).unwrap();
        let book = crate::load_book(&conn, "policy-book")
            .unwrap()
            .expect("book");
        assert_eq!(book["cover"]["public_url"], "/covers/cache/policy.jpg");
        assert_eq!(
            book["cover"]["responsive_variants"]
                .as_array()
                .unwrap()
                .len(),
            6
        );

        {
            let store = Store::open(&db).unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO works(id, slug, title) VALUES (?1, 'hidden-book', 'Hidden Book')",
                    rusqlite::params![&[2u8; 16][..]],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO editions(id, work_id, publisher_id, slug, title, format)
                     VALUES (?1, ?2, ?3, 'hidden-book-paperback-1', 'Hidden Book', 'paperback')",
                    rusqlite::params![&[4u8; 16][..], &[2u8; 16][..], &[9u8; 16][..]],
                )
                .unwrap();
            upsert_cover_asset(
                &store.conn,
                &CoverAssetRow {
                    id: vec![9; 16],
                    edition_id: vec![4; 16],
                    source_url: Some("https://covers.example.test/hidden.jpg".to_string()),
                    public_url: Some("/covers/cache/hidden.jpg".to_string()),
                    thumbnail_url: None,
                    rights_basis: Some("local_cache_permitted".to_string()),
                    cache_policy: Some("cache_allowed".to_string()),
                    takedown_state: "takedown".to_string(),
                    cached_path: Some("/covers/cache/hidden.jpg".to_string()),
                    variants,
                },
            )
            .unwrap();
        }
        let conn = Connection::open(&db).unwrap();
        let hidden = crate::load_book(&conn, "hidden-book")
            .unwrap()
            .expect("book");
        assert!(hidden["cover"].is_null());
    }
    #[test]
    fn upload_copies_local_cache_and_skips_unchanged_objects() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let original = format!("{}.png", "f".repeat(64));
        let content = sha256_hex(b"variant");
        let variant = format!("{}-200w-{content}.webp", "e".repeat(64));
        cache.write_named(&original, b"png").unwrap();
        cache.write_named(&variant, b"variant").unwrap();
        let fake = FakeStore::default();

        let first = upload_with_store(FsPath::new("unused"), &fake, root.path()).unwrap();
        assert_eq!(first["uploaded"], 2);
        assert_eq!(first["bytes"], 10);
        assert_eq!(fake.objects.lock().unwrap().len(), 2);

        let second = upload_with_store(FsPath::new("unused"), &fake, root.path()).unwrap();
        assert_eq!(second["uploaded"], 0);
        assert_eq!(second["unchanged"], 2);
    }
    #[test]
    fn boot_enqueue_inserts_the_canonical_job() {
        let root = tempdir().unwrap();
        let db = root.path().join("boot.db");
        Store::open(&db).unwrap();
        let enqueued = enqueue_boot_backfill(&db).unwrap();
        assert_eq!(enqueued["kind"], "covers.backfill");
        let conn = Connection::open(&db).unwrap();
        let (kind, state): (String, String) = conn
            .query_row("SELECT kind, state FROM jobs LIMIT 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(kind, "covers.backfill");
        assert_eq!(state, "ready");
    }
}
