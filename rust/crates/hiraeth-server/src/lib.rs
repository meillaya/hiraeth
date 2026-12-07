//! Small read-only HTTP server for the Rust catalogue.
//!
//! G2a serves `/health`, `/ready`, a first `/api/v1/books` slice, and the
//! pre-rendered static tree. It is deliberately small: one SQLite connection
//! behind a mutex, no session layer, no JSON payload table.

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Form, Path, Query, State},
    http::{HeaderMap, HeaderValue, Request, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use hiraeth_covers::store::CoverStore;
use hiraeth_ingest as ingest;
use hiraeth_render::layout;
use hiraeth_render::model::{
    Book as RenderBook, ContributorSummary, PageLinks, PublisherSummary, SeriesSummary,
};
use hiraeth_render::pages::{self as views, BrowseFilters, PublisherPage};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    os::fd::AsRawFd,
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

use hiraeth_store::date::parse_days;

const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;

pub mod covers;

#[derive(Clone)]
struct AppState {
    db: Arc<ReadPool>,
    db_path: PathBuf,
    site: PathBuf,
    assets: PathBuf,
    priv_static: PathBuf,
    cover_cache: PathBuf,
    cover_store: Option<Arc<dyn CoverStore>>,
    redirects: Arc<HashMap<String, String>>,
    cache: Arc<Mutex<ResponseCache>>,
    static_first: bool,
    static_cache: Arc<Mutex<StaticResponseCache>>,
    edge_secrets: Vec<String>,
    base_url: String,
}

/// A bounded pool of read-only SQLite connections.
///
/// The public read path used to share one `Mutex<Connection>`, so a single
/// expensive request blocked every other DB-backed request. WAL permits
/// concurrent readers; four connections keep a slow detail query from stalling
/// the rest of the process while staying far below the memory budget.
struct ReadPool {
    connections: Vec<Mutex<Connection>>,
    next: AtomicUsize,
}

impl ReadPool {
    fn open(path: &FsPath, size: usize) -> Result<Self> {
        let size = size.clamp(1, 8);
        let mut connections = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open(path)
                .with_context(|| format!("open SQLite database {}", path.display()))?;
            // A small per-connection page cache keeps the read pool from
            // holding tens of MiB of database pages for a catalogue this size.
            conn.execute_batch(
                "PRAGMA query_only = ON; PRAGMA busy_timeout = 5000; PRAGMA cache_size = -512;",
            )
            .context("configure read-only connection")?;
            connections.push(Mutex::new(conn));
        }
        Ok(Self {
            connections,
            next: AtomicUsize::new(0),
        })
    }

    fn acquire(&self) -> Result<MutexGuard<'_, Connection>> {
        if self.connections.is_empty() {
            anyhow::bail!("read pool has no connections");
        }
        let start = self.next.fetch_add(1, Ordering::Relaxed) % self.connections.len();
        for offset in 0..self.connections.len() {
            let index = (start + offset) % self.connections.len();
            if let Ok(guard) = self.connections[index].try_lock() {
                return Ok(guard);
            }
        }
        self.connections[start]
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))
    }

    #[cfg(test)]
    fn from_connection(conn: Connection) -> Self {
        Self {
            connections: vec![Mutex::new(conn)],
            next: AtomicUsize::new(0),
        }
    }
}

const RESPONSE_CACHE_TTL: Duration = Duration::from_secs(30);
const RESPONSE_CACHE_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
#[cfg(test)]
const RESPONSE_CACHE_MAX_TOTAL_BYTES: usize = 33_554_432;

#[derive(Clone)]
struct CachedResponse {
    bytes: bytes::Bytes,
    etag: String,
    created: Instant,
}

struct ResponseCache {
    entries: HashMap<String, CachedResponse>,
    max_entries: usize,
    max_total_bytes: usize,
    total_bytes: usize,
}

impl ResponseCache {
    #[cfg(test)]
    fn new(max_entries: usize) -> Self {
        Self::with_budget(max_entries, RESPONSE_CACHE_MAX_TOTAL_BYTES)
    }

    fn with_budget(max_entries: usize, max_total_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            max_total_bytes,
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<CachedResponse> {
        let entry = self.entries.get(key)?;
        if entry.created.elapsed() > RESPONSE_CACHE_TTL {
            self.remove(key);
            return None;
        }
        Some(entry.clone())
    }

    fn put(&mut self, key: String, bytes: bytes::Bytes) {
        self.remove(&key);
        if bytes.len() > RESPONSE_CACHE_MAX_ENTRY_BYTES || self.max_total_bytes == 0 {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.entries.insert(
            key,
            CachedResponse {
                etag: format!("\"{}\"", sha256_hex(&bytes)),
                bytes,
                created: Instant::now(),
            },
        );
        self.evict();
    }

    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes.len());
        }
    }

    fn evict(&mut self) {
        let now = Instant::now();
        let expired = self
            .entries
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.created) > RESPONSE_CACHE_TTL)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in expired {
            self.remove(&key);
        }
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_total_bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.created)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }
}

const STATIC_CACHE_TTL: Duration = Duration::from_secs(60);
const STATIC_CACHE_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
#[cfg(test)]
const STATIC_CACHE_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// A byte budget from the environment (`0` disables the cache).
fn env_bytes(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

struct StaticEntry {
    raw: bytes::Bytes,
    gzip: Option<bytes::Bytes>,
    etag: String,
    content_type: &'static str,
    created: Instant,
}

struct StaticResponseCache {
    entries: HashMap<String, StaticEntry>,
    max_total_bytes: usize,
    total_bytes: usize,
}

impl StaticResponseCache {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_budget(STATIC_CACHE_MAX_TOTAL_BYTES)
    }

    fn with_budget(max_total_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_total_bytes,
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &str, gzip: bool) -> Option<(bytes::Bytes, String, &'static str, bool)> {
        let entry = self.entries.get(key)?;
        if entry.created.elapsed() > STATIC_CACHE_TTL {
            self.remove(key);
            return None;
        }
        if gzip && let Some(compressed) = &entry.gzip {
            return Some((
                compressed.clone(),
                entry.etag.clone(),
                entry.content_type,
                true,
            ));
        }
        Some((
            entry.raw.clone(),
            entry.etag.clone(),
            entry.content_type,
            false,
        ))
    }

    fn put(&mut self, key: String, raw: bytes::Bytes, content_type: &'static str) {
        self.remove(&key);
        if raw.len() > STATIC_CACHE_MAX_ENTRY_BYTES || self.max_total_bytes == 0 {
            return;
        }
        let gzip = if raw.len() > 1024 {
            let compressed = compress_gzip(&raw);
            (!compressed.is_empty()).then_some(compressed)
        } else {
            None
        };
        let entry = StaticEntry {
            etag: format!("\"{}\"", sha256_hex(&raw)),
            raw,
            gzip,
            content_type,
            created: Instant::now(),
        };
        self.total_bytes = self
            .total_bytes
            .saturating_add(entry.raw.len())
            .saturating_add(entry.gzip.as_ref().map_or(0, bytes::Bytes::len));
        self.entries.insert(key, entry);
        self.evict();
    }

    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(entry.raw.len())
                .saturating_sub(entry.gzip.as_ref().map_or(0, bytes::Bytes::len));
        }
    }

    fn evict(&mut self) {
        let now = Instant::now();
        let expired = self
            .entries
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.created) > STATIC_CACHE_TTL)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in expired {
            self.remove(&key);
        }
        while self.total_bytes > self.max_total_bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.created)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }
}

fn compress_gzip(bytes: &[u8]) -> bytes::Bytes {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    if encoder.write_all(bytes).is_ok()
        && let Ok(compressed) = encoder.finish()
    {
        return bytes::Bytes::from(compressed);
    }
    bytes::Bytes::new()
}

#[derive(Debug, Deserialize)]
struct BookQuery {
    page: Option<u32>,
    page_size: Option<u32>,
    q: Option<String>,
    sort: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PageQuery {
    page: Option<u32>,
    page_size: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
struct PageFilters {
    page: Option<u32>,
    q: Option<String>,
    publisher: Option<String>,
    role: Option<String>,
    contributor: Option<String>,
    format: Option<String>,
    language: Option<String>,
    subject: Option<String>,
    series: Option<String>,
    year: Option<String>,
    sort: Option<String>,
    view: Option<String>,
}

pub fn serve_blocking(db: PathBuf, site: PathBuf, port: u16) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    runtime.block_on(serve(db, site, port))
}

pub async fn serve(db: PathBuf, site: PathBuf, port: u16) -> Result<()> {
    let read_connections = std::env::var("HIRAETH_READ_CONNECTIONS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4);
    let read_pool = ReadPool::open(&db, read_connections)?;
    let base_url = std::env::var("HIRAETH_BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://hiraeth.up.railway.app".to_string());
    let redirects = load_redirects(&site);
    let cover_cache = std::env::var("HIRAETH_COVER_CACHE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("priv/static/covers/cache"));
    let cover_store = covers::configured_store()?;
    covers::boot_backfill(&db);
    // Static delivery is the production shape. An explicit false/0/no/off
    // keeps the old dynamic behaviour for debugging.
    // Opt-in: serving files from the origin is a development convenience, not
    // the production delivery path (the edge serves the release).
    let static_first_enabled = std::env::var("HIRAETH_STATIC_FIRST")
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            )
        })
        .unwrap_or(false);
    // Container meters count the whole cgroup, so both caches are small by
    // default and tunable; 0 disables a cache entirely.
    let response_cache_bytes = env_bytes("HIRAETH_RESPONSE_CACHE_BYTES", 4 * 1024 * 1024);
    let static_cache_bytes = env_bytes("HIRAETH_STATIC_CACHE_BYTES", 8 * 1024 * 1024);
    // Railway counts the cgroup's page cache in the service's memory. The
    // export and static reads release their pages as they go; this sweeper
    // catches pages that were still in writeback and the database's cache.
    let sweep_seconds = env_bytes("HIRAETH_PAGE_CACHE_SWEEP_SECONDS", 0);
    if sweep_seconds > 0 {
        let sweep_db = db.clone();
        let sweep_site = site.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(sweep_seconds.max(10) as u64));
                release_tree_cache(&sweep_site);
                if let Ok(file) = std::fs::File::open(&sweep_db) {
                    release_file_cache(file.as_raw_fd());
                }
            }
        });
    }
    let state = AppState {
        db: Arc::new(read_pool),
        db_path: db.clone(),
        site,
        assets: PathBuf::from("priv/static/assets"),
        priv_static: PathBuf::from("priv/static"),
        cover_cache,
        cover_store,
        redirects: Arc::new(redirects),
        cache: Arc::new(Mutex::new(ResponseCache::with_budget(
            512,
            response_cache_bytes,
        ))),
        static_first: static_first_enabled,
        static_cache: Arc::new(Mutex::new(StaticResponseCache::with_budget(
            static_cache_bytes,
        ))),
        edge_secrets: {
            let mut secrets = Vec::new();
            for name in ["HIRAETH_EDGE_SECRET", "HIRAETH_EDGE_SECRET_PREVIOUS"] {
                if let Ok(value) = std::env::var(name) {
                    let value = value.trim();
                    if !value.is_empty() {
                        secrets.push(value.to_string());
                    }
                }
            }
            secrets
        },
        base_url,
    };

    let app = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/ops", get(ops))
        .route("/ops/memory.json", get(ops_memory))
        .route("/ops/audit.json", get(ops_audit))
        .route("/admin", get(admin))
        .route("/admin/candidates", get(admin_candidates))
        .route("/admin/candidates/{id}", get(admin_candidate))
        .route(
            "/admin/candidates/{id}/approve",
            post(admin_candidate_approve),
        )
        .route(
            "/admin/candidates/{id}/reject",
            post(admin_candidate_reject),
        )
        .route(
            "/admin/candidates/{id}/ignore",
            post(admin_candidate_ignore),
        )
        .route(
            "/admin/candidates/{id}/override",
            post(admin_candidate_override),
        )
        .route(
            "/admin/candidates/{id}/remove",
            post(admin_candidate_remove),
        )
        .route("/api/v1/books", get(books))
        .route("/api/v1/books/{slug}", get(book))
        .route("/api/v1/publishers", get(publishers))
        .route("/api/v1/publishers/{slug}", get(publisher_show))
        .route("/api/v1/series", get(series_list))
        .route("/api/v1/series/{slug}", get(series_show))
        .route("/api/v1/contributors", get(contributors))
        .route("/api/v1/contributors/{slug}", get(contributor_show))
        .route("/api/v1/editions/{slug}", get(edition_show))
        .route("/api/v1/openapi.json", get(openapi))
        .route("/", get(page_home))
        .route("/browse", get(page_browse))
        .route("/search", get(page_search))
        .route("/shelf", get(page_shelf))
        .route("/publishers", get(page_publishers))
        .route("/publishers/{slug}", get(page_publisher))
        .route("/series", get(page_series))
        .route("/series/{slug}", get(page_series_show))
        .route("/contributors", get(page_contributors))
        .route("/contributors/{slug}", get(page_contributor))
        .route("/books/{slug}", get(page_book))
        .route("/editions/{slug}", get(page_edition))
        .route("/sitemap.xml", get(page_sitemap))
        .route("/robots.txt", get(page_robots))
        .route("/covers/cache/{*path}", get(covers::cover_file))
        .route("/admin/covers/purge", post(covers::purge_cover))
        .fallback(get(static_file))
        .layer(middleware::from_fn_with_state(state.clone(), static_first))
        .layer(middleware::from_fn(compress_and_etag))
        .layer(middleware::from_fn_with_state(state.clone(), edge_gate))
        .with_state(state);

    let host = std::env::var("HIRAETH_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("parse bind address {host}:{port}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    axum::serve(listener, app).await.context("serve HTTP")?;
    Ok(())
}

/// Optional static-first origin: serve the pre-rendered export for public page
/// paths while `/api`, `/admin`, `/ops`, health, and covers stay dynamic.
async fn static_first(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !state.static_first
        || !matches!(
            *request.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        )
    {
        return next.run(request).await;
    }
    let is_head = request.method() == axum::http::Method::HEAD;
    let wants_gzip = request
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("gzip"));
    let path = request.uri().path();
    let dynamic_prefix = [
        "/api/", "/admin", "/ops", "/health", "/ready", "/covers/", "/assets/",
    ];
    if dynamic_prefix.iter().any(|prefix| path.starts_with(prefix)) {
        return next.run(request).await;
    }
    // Contributor detail pages remain dynamic; only the directory is static.
    if path.starts_with("/contributors/") {
        return next.run(request).await;
    }
    let decoded = percent_decode(path.trim_start_matches('/'));
    if decoded.starts_with('/')
        || decoded.contains('\\')
        || decoded
            .split('/')
            .any(|segment| segment == ".." || segment.contains('\0'))
    {
        return next.run(request).await;
    }
    let mut file = state.site.join(&decoded);
    if decoded.is_empty() {
        file = state.site.join("index.html");
    } else if file.is_dir() || file.extension().is_none() {
        file.push("index.html");
    }
    // Resolve symlinks and refuse anything outside the rendered tree, so an
    // encoded absolute path or a hostile symlink cannot read the host.
    let (Ok(root), Ok(canonical)) = (
        tokio::fs::canonicalize(&state.site).await,
        tokio::fs::canonicalize(&file).await,
    ) else {
        return next.run(request).await;
    };
    if !canonical.starts_with(&root) {
        return next.run(request).await;
    }
    let file = canonical;
    let cache_key = file.to_string_lossy().to_string();
    if let Some((body, etag, content_type, gzipped)) = state
        .static_cache
        .lock()
        .ok()
        .and_then(|mut cache| cache.get(&cache_key, wants_gzip))
    {
        return static_response(body, &etag, content_type, gzipped, is_head);
    }
    let Ok(body) = read_static_file(&file).await else {
        return next.run(request).await;
    };
    let bytes = bytes::Bytes::from(body);
    let content_type = content_type(&file);
    if let Ok(mut cache) = state.static_cache.lock() {
        cache.put(cache_key.clone(), bytes.clone(), content_type);
    }
    let cached = state
        .static_cache
        .lock()
        .ok()
        .and_then(|mut cache| cache.get(&cache_key, wants_gzip))
        .map(|(body, etag, _, gzipped)| (body, etag, gzipped));
    let (body, etag, gzipped) = match cached {
        Some(value) => value,
        None => (bytes.clone(), format!("\"{}\"", sha256_hex(&bytes)), false),
    };
    static_response(body, &etag, content_type, gzipped, is_head)
}

/// Read a static file, then hand its page cache back to the kernel.
///
/// Railway's memory metric is the container's cgroup usage, and file cache
/// counts against it. A catalogue page is cheap to fault back in from the
/// volume, so the served page does not need to stay resident.
pub(crate) async fn read_static_file(path: &FsPath) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await?;
    let mut body = Vec::new();
    file.read_to_end(&mut body).await?;
    release_file_cache(file.as_raw_fd());
    Ok(body)
}

fn release_file_cache(fd: std::os::fd::RawFd) {
    // DONTNEED only drops clean pages; static files are written and synced by
    // the export, so there is nothing dirty to lose.
    unsafe {
        libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

/// Only the Cloudflare edge may reach the origin (health checks excepted).
/// Disabled when `HIRAETH_EDGE_SECRET` is unset, so local dev and staging work
/// without a secret.
async fn edge_gate(State(state): State<AppState>, request: Request<Body>, next: Next) -> Response {
    let path = request.uri().path();
    if path == "/health" || path == "/ready" {
        return next.run(request).await;
    }
    if state.edge_secrets.is_empty() {
        // Edge delivery without a secret is a misconfiguration. Fail closed in
        // that mode rather than exposing the origin; local development keeps
        // working because it does not use `static_mode=r2`.
        let production = std::env::var("HIRAETH_STATIC_MODE")
            .map(|value| value.trim().eq_ignore_ascii_case("r2"))
            .unwrap_or(false);
        if production {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "edge secret is not configured"})),
            )
                .into_response();
        }
        return next.run(request).await;
    }
    let allowed = request
        .headers()
        .get("x-hiraeth-edge")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            state
                .edge_secrets
                .iter()
                .any(|secret| constant_time_eq(value.as_bytes(), secret.as_bytes()))
        });
    if allowed {
        return next.run(request).await;
    }
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": "this origin is only reachable through the edge"})),
    )
        .into_response()
}

fn static_response(
    body: bytes::Bytes,
    etag: &str,
    content_type: &'static str,
    gzipped: bool,
    is_head: bool,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=60, stale-while-revalidate=300"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if gzipped {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    add_security_headers(&mut headers);
    let body = if is_head {
        Body::empty()
    } else {
        Body::from(body)
    };
    (StatusCode::OK, headers, body).into_response()
}

async fn compress_and_etag(request: Request<Body>, next: Next) -> Response {
    let accept_encoding = request
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let if_none_match = request
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let response = next.run(request).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    // The static cache may already be gzip-encoded; serve it as-is.
    if response.headers().contains_key(header::CONTENT_ENCODING) {
        let (mut parts, body) = response.into_parts();
        add_security_headers(&mut parts.headers);
        if let Some(etag) = parts
            .headers
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            && if_none_match.as_deref() == Some(etag.as_str())
        {
            parts.status = StatusCode::NOT_MODIFIED;
            return Response::from_parts(parts, Body::empty());
        }
        return Response::from_parts(parts, body);
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let compressible = content_type.starts_with("text/")
        || content_type.starts_with("application/json")
        || content_type.starts_with("application/xml")
        || content_type.starts_with("image/svg+xml")
        || content_type.starts_with("text/javascript");
    if !compressible {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    add_security_headers(&mut parts.headers);
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let etag = if let Some(existing) = parts
        .headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
    {
        existing
    } else {
        let computed = format!("\"{}\"", sha256_hex(&bytes));
        parts.headers.insert(
            header::ETAG,
            HeaderValue::from_str(&computed).unwrap_or_else(|_| HeaderValue::from_static("\"\"")),
        );
        computed
    };
    if if_none_match.as_deref() == Some(etag.as_str()) {
        parts.status = StatusCode::NOT_MODIFIED;
        return Response::from_parts(parts, Body::empty());
    }
    if bytes.len() > 1024 && accept_encoding.contains("gzip") {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        if encoder.write_all(&bytes).is_ok()
            && let Ok(compressed) = encoder.finish()
        {
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            parts
                .headers
                .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
            parts.headers.remove(header::CONTENT_LENGTH);
            return Response::from_parts(parts, Body::from(compressed));
        }
    }
    Response::from_parts(parts, Body::from(bytes))
}

async fn static_file(State(state): State<AppState>, uri: Uri) -> impl IntoResponse {
    let relative = uri.path().trim_start_matches('/');
    if relative.split('/').any(|segment| segment == "..") {
        return not_found();
    }
    let decoded = percent_decode(relative);
    if decoded.starts_with('/')
        || decoded
            .split('/')
            .any(|segment| segment == ".." || segment.contains('\0'))
    {
        return not_found();
    }
    let lookup = format!("/{decoded}");
    if let Some(target) = state.redirects.get(&lookup) {
        let mut headers = HeaderMap::new();
        if let Ok(value) = HeaderValue::from_str(target) {
            headers.insert(header::LOCATION, value);
            return (StatusCode::MOVED_PERMANENTLY, headers, Vec::new());
        }
    }

    // `/assets/v/<version>/...` is content addressed: immutable for a year.
    if let Some(rest) = decoded.strip_prefix("assets/v/") {
        let Some((version, rest)) = rest.split_once('/') else {
            return not_found();
        };
        if version != layout::asset_version() {
            return not_found();
        }
        let Some((body, content_type)) = embedded_asset(&format!("assets/{rest}")) else {
            return not_found();
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        return (StatusCode::OK, headers, body.as_bytes().to_vec());
    }

    if let Some((body, content_type)) = embedded_asset(&decoded) {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        );
        return (StatusCode::OK, headers, body.as_bytes().to_vec());
    }

    let (root, relative) = if let Some(rest) = decoded.strip_prefix("assets/") {
        (&state.assets, rest)
    } else {
        (&state.site, decoded.as_str())
    };
    let mut path = root.join(relative);
    if relative.is_empty() || path.is_dir() || (!path.exists() && path.extension().is_none()) {
        path.push("index.html");
    }

    let body = match tokio::fs::read(&path).await {
        Ok(body) => body,
        Err(_) => {
            let fallback = state.priv_static.join(&decoded);
            match tokio::fs::read(&fallback).await {
                Ok(body) => body,
                Err(_) => return not_found(),
            }
        }
    };
    let content_type = content_type(&path);
    let cache = if path.extension().and_then(|value| value.to_str()) == Some("html") {
        "public, max-age=60, stale-while-revalidate=300"
    } else {
        "public, max-age=300"
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    (StatusCode::OK, headers, body)
}

fn embedded_asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "assets/css/app.css" => Some((minified_css(), "text/css; charset=utf-8")),
        "assets/js/hiraeth.js" => Some((
            include_str!("../../../../assets/js/hiraeth.js"),
            "text/javascript; charset=utf-8",
        )),
        "assets/js/chrome.js" => Some((
            include_str!("../../../../assets/js/chrome.js"),
            "text/javascript; charset=utf-8",
        )),
        "assets/js/search.js" => Some((
            include_str!("../../../../assets/js/search.js"),
            "text/javascript; charset=utf-8",
        )),
        "assets/js/shelf.js" => Some((
            include_str!("../../../../assets/js/shelf.js"),
            "text/javascript; charset=utf-8",
        )),
        "assets/js/related.js" => Some((
            include_str!("../../../../assets/js/related.js"),
            "text/javascript; charset=utf-8",
        )),
        "assets/static/catalog.js" => Some((
            include_str!("../../../../assets/static/catalog.js"),
            "text/javascript; charset=utf-8",
        )),
        "assets/js/catalog-static.js" => Some((
            include_str!("../../../../assets/static/catalog.js"),
            "text/javascript; charset=utf-8",
        )),
        _ => None,
    }
}

fn minified_css() -> &'static str {
    static CSS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CSS.get_or_init(|| {
        let combined = concat!(
            include_str!("../../../../assets/css/tokens.css"),
            "\n",
            include_str!("../../../../assets/css/hiraeth.css")
        );
        minify_css(combined)
    })
}

fn minify_css(source: &str) -> String {
    let mut stripped = String::with_capacity(source.len());
    let mut in_comment = false;
    let mut in_string: Option<char> = None;
    let mut chars = source.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_comment {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_comment = false;
            }
            continue;
        }
        if let Some(quote) = in_string {
            stripped.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    stripped.push(next);
                }
            } else if ch == quote {
                in_string = None;
            }
            continue;
        }
        match ch {
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                in_comment = true;
            }
            '"' | '\'' => {
                in_string = Some(ch);
                stripped.push(ch);
            }
            c => stripped.push(c),
        }
    }

    let mut collapsed = String::with_capacity(stripped.len());
    let mut pending_space = false;
    let mut in_string: Option<char> = None;
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(quote) = in_string {
            collapsed.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    collapsed.push(next);
                }
            } else if ch == quote {
                in_string = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                if pending_space {
                    collapsed.push(' ');
                    pending_space = false;
                }
                in_string = Some(ch);
                collapsed.push(ch);
            }
            c if c.is_whitespace() => pending_space = true,
            '{' | '}' | ';' | ',' => {
                while collapsed.ends_with(' ') {
                    collapsed.pop();
                }
                pending_space = false;
                collapsed.push(ch);
            }
            _ => {
                if pending_space
                    && !matches!(collapsed.chars().last(), Some('{') | Some(';') | Some(','))
                {
                    collapsed.push(' ');
                }
                pending_space = false;
                collapsed.push(ch);
            }
        }
    }
    collapsed.replace(";}", "}")
}

fn load_redirects(site: &FsPath) -> HashMap<String, String> {
    let Ok(contents) = std::fs::read_to_string(site.join("_redirects")) else {
        return HashMap::new();
    };
    let mut redirects = HashMap::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(from), Some(to)) = (parts.next(), parts.next()) else {
            continue;
        };
        redirects.insert(from.to_string(), to.to_string());
    }
    redirects
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn not_found() -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (StatusCode::NOT_FOUND, headers, b"not found".to_vec())
}

fn content_type(path: &FsPath) -> &'static str {
    match path.extension().and_then(|value| value.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    // In `r2` static mode the rendered tree lives in the bucket behind the
    // edge Worker, not in this container; the database is the readiness gate.
    let remote_static = std::env::var("HIRAETH_STATIC_MODE")
        .map(|value| value.trim().eq_ignore_ascii_case("r2"))
        .unwrap_or(false);
    let site_ready = remote_static || state.site.join("index.html").is_file();
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db.acquire().map_err(|_| "database lock poisoned")?;
        conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
            .map_err(|_| "database query failed")?;
        Ok::<_, &'static str>(())
    })
    .await;

    let db_ready = matches!(result, Ok(Ok(())));
    let ready = db_ready && site_ready;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "status": if ready { "ready" } else { "unavailable" },
            "db": db_ready,
        })),
    )
}

async fn ops(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = require_ops(&headers) {
        return response;
    }
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || ops_body(&path)).await;
    match result {
        Ok(Ok(body)) => html_response(StatusCode::OK, body).into_response(),
        Ok(Err(error)) => {
            eprintln!("ops query failed: {error:#}");
            html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                admin_error_body("Ops query failed", &error.to_string()),
            )
            .into_response()
        }
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Ops worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

fn ops_body(path: &FsPath) -> Result<String> {
    let conn = open_write_conn(path)?;
    let now = unix_seconds();
    let (ready, running, expired): (i64, i64, i64) = conn.query_row(
        "SELECT
            (SELECT COUNT(*) FROM jobs WHERE state = 'ready'),
            (SELECT COUNT(*) FROM jobs WHERE state = 'running'),
            (SELECT COUNT(*) FROM jobs WHERE state = 'running'
                AND lease_until IS NOT NULL AND lease_until <= ?1)",
        params![now],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let snapshots: i64 = conn.query_row("SELECT COUNT(*) FROM source_snapshots", [], |row| {
        row.get(0)
    })?;
    let last_export: Option<i64> = conn.query_row(
        "SELECT MAX(updated_at) FROM jobs WHERE kind = 'export-index' AND state = 'done'",
        [],
        |row| row.get(0),
    )?;
    let last_audit: Option<i64> =
        conn.query_row("SELECT MAX(occurred_at) FROM audit_events", [], |row| {
            row.get(0)
        })?;
    let mut candidates = Vec::new();
    let mut statement = conn.prepare(
        "SELECT review_decision, COUNT(*) FROM record_candidates
         GROUP BY review_decision ORDER BY review_decision",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        candidates.push(row?);
    }
    let mut sources = Vec::new();
    let mut statement = conn.prepare(
        "SELECT provider, source_mode, cadence_hours, enabled, updated_at
         FROM provider_sources ORDER BY provider LIMIT 100",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    for row in rows {
        sources.push(row?);
    }
    let mut runs = Vec::new();
    let mut statement = conn.prepare(
        "SELECT provider, status, attempts, updated_at, failure_stage, error_message
         FROM provider_runs ORDER BY updated_at DESC LIMIT 20",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    for row in rows {
        runs.push(row?);
    }

    let mut body = String::from(
        "<h1>Ops</h1><p class=\"admin-bar__title\">Read-only canonical ingestion state</p>\
         <h2>Queues</h2><table class=\"spec-table\"><tbody>",
    );
    body.push_str(&format!(
        "<tr><th>Ready jobs</th><td>{ready}</td></tr>\
         <tr><th>Running jobs</th><td>{running}</td></tr>\
         <tr><th>Expired leases</th><td>{expired}</td></tr>\
         <tr><th>Snapshots</th><td>{snapshots}</td></tr>\
         <tr><th>Last export</th><td>{}</td></tr>\
         <tr><th>Last audit</th><td>{}</td></tr>",
        last_export
            .map(format_timestamp)
            .unwrap_or_else(|| "never".to_string()),
        last_audit
            .map(format_timestamp)
            .unwrap_or_else(|| "never".to_string()),
    ));
    body.push_str("</tbody></table><h2>Candidates</h2><table class=\"spec-table\"><thead><tr><th>Decision</th><th>Count</th></tr></thead><tbody>");
    for (decision, count) in candidates {
        body.push_str(&format!(
            "<tr><td>{}</td><td>{count}</td></tr>",
            escape_html(&decision)
        ));
    }
    body.push_str("</tbody></table><h2>Provider sources</h2><table class=\"spec-table\"><thead><tr><th>Provider</th><th>Mode</th><th>Cadence</th><th>Enabled</th><th>Updated</th></tr></thead><tbody>");
    for (provider, mode, cadence, enabled, updated) in sources {
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{cadence}h</td><td>{}</td><td>{}</td></tr>",
            escape_html(&provider),
            escape_html(&mode),
            if enabled != 0 { "yes" } else { "no" },
            format_timestamp(updated)
        ));
    }
    body.push_str("</tbody></table><h2>Latest provider runs</h2><table class=\"spec-table\"><thead><tr><th>Provider</th><th>Status</th><th>Attempts</th><th>Updated</th><th>Failure</th></tr></thead><tbody>");
    for (provider, status, attempts, updated, stage, message) in runs {
        let failure = stage
            .map(|stage| {
                format!(
                    "{}: {}",
                    escape_html(&stage),
                    escape_html(message.as_deref().unwrap_or(""))
                )
            })
            .unwrap_or_default();
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{attempts}</td><td>{}</td><td>{failure}</td></tr>",
            escape_html(&provider),
            escape_html(&status),
            format_timestamp(updated)
        ));
    }
    body.push_str("</tbody></table>");
    Ok(layout::admin_page("Ops", &body))
}

async fn ops_audit(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = require_ops(&headers) {
        return response;
    }
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value> {
        let conn = open_write_conn(&path)?;
        let store = hiraeth_store::Store { conn };
        ingest::audit_export(&store)
    })
    .await;
    match result {
        Ok(Ok(value)) => json_response(StatusCode::OK, value),
        Ok(Err(error)) => {
            eprintln!("ops audit export failed: {error:#}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "audit export failed")
        }
        Err(error) => {
            eprintln!("ops audit worker failed: {error:#}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "audit worker failed")
        }
    }
}

/// Container-level memory facts, for right-sizing the deployment: the server
/// process's own rollup plus the cgroup totals Railway meters.
async fn ops_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Some(response) = require_ops(&headers) {
        return response;
    }
    // `?sweep=1` drops the site tree's page cache synchronously, so the
    // before/after cgroup counters below show whether eviction works on the
    // deployed volume; it is also how the sweeper is verified.
    if matches!(params.get("sweep").map(String::as_str), Some("1" | "true")) {
        release_tree_cache(&state.site);
    }
    // `?reclaim=1` asks the cgroup to reclaim its inactive file pages. On the
    // Railway volume fadvise is accepted but does not evict, so this is the
    // fallback that actually frees the page cache the meter counts.
    let mut reclaim = Value::Null;
    if matches!(
        params.get("reclaim").map(String::as_str),
        Some("1" | "true")
    ) {
        let inactive = memory_stat("inactive_file");
        let target = (inactive / 4 * 3).max(1);
        reclaim = match std::fs::write("/sys/fs/cgroup/memory.reclaim", target.to_string()) {
            Ok(()) => json!({ "target_bytes": target, "inactive_file_before": inactive }),
            Err(error) => json!({ "error": error.to_string(), "inactive_file_before": inactive }),
        };
    }
    // `?probe=1` writes a scratch file on the volume and reports whether
    // fadvise actually evicts its pages here; the production volume does not
    // behave like the local filesystem.
    let mut probe = Value::Null;
    if matches!(params.get("probe").map(String::as_str), Some("1" | "true")) {
        let path = std::path::Path::new("/data/fadvise-probe.bin");
        let data = vec![7u8; 32 * 1024 * 1024];
        let written = std::fs::write(path, &data);
        let before = memory_stat("file");
        let rc = std::fs::File::open(path).map(|file| unsafe {
            libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED)
        });
        let after = memory_stat("file");
        let _ = std::fs::remove_file(path);
        probe = json!({
            "write_ok": written.is_ok(),
            "fadvise_rc": rc.ok(),
            "file_before": before,
            "file_after": after,
        });
    }
    let mut rollup = serde_json::Map::new();
    if let Ok(text) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in text.lines() {
            if let Some((key, rest)) = line.split_once(':') {
                let value = rest.trim().trim_end_matches(" kB").trim();
                if let Ok(number) = value.parse::<u64>() {
                    rollup.insert(key.to_string(), json!(number));
                }
            }
        }
    }
    let mut stat = serde_json::Map::new();
    if let Ok(text) = std::fs::read_to_string("/sys/fs/cgroup/memory.stat") {
        for line in text.lines() {
            if let Some((key, value)) = line.split_once(' ')
                && matches!(
                    key,
                    "anon"
                        | "file"
                        | "active_file"
                        | "inactive_file"
                        | "file_dirty"
                        | "file_writeback"
                        | "file_mapped"
                        | "anon_thp"
                )
                && let Ok(number) = value.trim().parse::<u64>()
            {
                stat.insert(key.to_string(), json!(number));
            }
        }
    }
    let current = std::fs::read_to_string("/sys/fs/cgroup/memory.current")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok());
    let mounts = std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(" /data "))
        .map(str::to_string)
        .collect::<Vec<_>>();
    // 0 means the kernel accepted the request; any other value is an errno.
    let fadvise = std::fs::File::open(state.site.join("index.html"))
        .ok()
        .map(|file| unsafe {
            libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED)
        });
    json_response(
        StatusCode::OK,
        json!({
            "sweep_requested": matches!(params.get("sweep").map(String::as_str), Some("1" | "true")),
            "reclaim_requested": matches!(params.get("reclaim").map(String::as_str), Some("1" | "true")),
            "reclaim": reclaim,
            "probe": probe,
            "sweep_seconds": std::env::var("HIRAETH_PAGE_CACHE_SWEEP_SECONDS").ok(),
            "site_bytes": tree_bytes(&state.site),
            "db_bytes": std::fs::metadata(&state.db_path).ok().map(|meta| meta.len()),
            "smaps_rollup_kib": rollup,
            "cgroup": { "memory_current_bytes": current, "memory_stat_bytes": stat },
            "site_mounts": mounts,
            "site_index_fadvise": fadvise,
        }),
    )
}

fn tree_bytes(dir: &FsPath) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                total += tree_bytes(&entry.path());
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

fn memory_stat(key: &str) -> u64 {
    std::fs::read_to_string("/sys/fs/cgroup/memory.stat")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let (name, value) = line.split_once(' ')?;
                if name == key {
                    value.trim().parse::<u64>().ok()
                } else {
                    None
                }
            })
        })
        .unwrap_or(0)
}

async fn admin(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = require_admin(&headers) {
        return response;
    }
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || admin_body(&path)).await;
    match result {
        Ok(Ok(body)) => html_response(StatusCode::OK, body).into_response(),
        Ok(Err(error)) => {
            eprintln!("admin query failed: {error:#}");
            html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                admin_error_body("Admin query failed", &error.to_string()),
            )
            .into_response()
        }
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Admin worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

fn admin_body(path: &FsPath) -> Result<String> {
    let conn = open_write_conn(path)?;
    let (sources, runs, pending, approved, quarantined, snapshots, ready_jobs, last_audit): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
    ) = conn.query_row(
        "SELECT
            (SELECT COUNT(*) FROM provider_sources),
            (SELECT COUNT(*) FROM provider_runs),
            (SELECT COUNT(*) FROM record_candidates WHERE review_decision = 'pending_review'),
            (SELECT COUNT(*) FROM record_candidates WHERE review_decision = 'approved'),
            (SELECT COUNT(*) FROM record_candidates WHERE quarantine_status = 'quarantined'),
            (SELECT COUNT(*) FROM source_snapshots),
            (SELECT COUNT(*) FROM jobs WHERE state = 'ready'),
            (SELECT MAX(occurred_at) FROM audit_events)",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        },
    )?;
    let mut latest = Vec::new();
    let mut statement = conn.prepare(
        "SELECT provider, status, attempts, updated_at FROM provider_runs
         ORDER BY updated_at DESC LIMIT 10",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        latest.push(row?);
    }
    let mut body = format!(
        "<h1>Admin</h1>\
         <p class=\"admin-bar__title\">Ingestion review console</p>\
         <table class=\"spec-table\"><tbody>\
         <tr><th>Provider sources</th><td>{sources}</td></tr>\
         <tr><th>Provider runs</th><td>{runs}</td></tr>\
         <tr><th>Pending candidates</th><td><a href=\"/admin/candidates?status=pending\">{pending}</a></td></tr>\
         <tr><th>Approved candidates</th><td><a href=\"/admin/candidates?status=approved\">{approved}</a></td></tr>\
         <tr><th>Quarantined candidates</th><td><a href=\"/admin/candidates?status=quarantined\">{quarantined}</a></td></tr>\
         <tr><th>Snapshots</th><td>{snapshots}</td></tr>\
         <tr><th>Ready jobs</th><td>{ready_jobs}</td></tr>\
         <tr><th>Last audit</th><td>{}</td></tr>\
         </tbody></table><h2>Latest provider runs</h2>\
         <table class=\"spec-table\"><thead><tr><th>Provider</th><th>Status</th><th>Attempts</th><th>Updated</th></tr></thead><tbody>",
        last_audit
            .map(format_timestamp)
            .unwrap_or_else(|| "never".to_string())
    );
    for (provider, status, attempts, updated) in latest {
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{attempts}</td><td>{}</td><td><a href=\"/admin/candidates?provider={}\">candidates</a></td></tr>",
            escape_html(&provider),
            escape_html(&status),
            format_timestamp(updated),
            escape_html(&provider),
        ));
    }
    body.push_str("</tbody></table>");
    Ok(layout::admin_page("Admin", &body))
}

#[derive(Debug, Deserialize, Default)]
struct CandidateListQuery {
    status: Option<String>,
    provider: Option<String>,
    limit: Option<u32>,
}

async fn admin_candidates(
    State(state): State<AppState>,
    Query(query): Query<CandidateListQuery>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = require_admin(&headers) {
        return response;
    }
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || candidates_body(&path, &query)).await;
    match result {
        Ok(Ok(body)) => html_response(StatusCode::OK, body).into_response(),
        Ok(Err(error)) => {
            eprintln!("candidate list failed: {error:#}");
            html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                admin_error_body("Candidate list failed", &error.to_string()),
            )
            .into_response()
        }
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Candidate list worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

fn candidates_body(path: &FsPath, query: &CandidateListQuery) -> Result<String> {
    let conn = open_write_conn(path)?;
    let mut sql = String::from(
        "SELECT id, provider, candidate_identity, source_uri, diff_classification,
                review_status, review_decision, quarantine_status, applied_at, created_at
         FROM record_candidates",
    );
    let mut clauses = Vec::new();
    let mut args = Vec::new();
    if let Some(provider) = query.provider.as_deref().filter(|value| !value.is_empty()) {
        clauses.push(format!("provider = ?{}", args.len() + 1));
        args.push(rusqlite::types::Value::Text(provider.to_string()));
    }
    if let Some(status) = query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        clauses.push(match status {
            "pending" => "review_decision = 'pending_review'".to_string(),
            "approved" => "review_decision = 'approved'".to_string(),
            "rejected" => "review_decision = 'rejected'".to_string(),
            "ignored" => "review_decision = 'ignored'".to_string(),
            "quarantined" => "quarantine_status = 'quarantined'".to_string(),
            "removed" => "diff_classification = 'removed'".to_string(),
            _ => {
                args.push(rusqlite::types::Value::Text(status.to_string()));
                format!("review_status = ?{}", args.len())
            }
        });
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    sql.push_str(&format!(
        " ORDER BY created_at DESC, id LIMIT ?{}",
        args.len() + 1
    ));
    args.push(rusqlite::types::Value::Integer(i64::from(limit)));

    let mut rows = Vec::new();
    let mut statement = conn.prepare(&sql)?;
    let mapped = statement.query_map(rusqlite::params_from_iter(args), |row| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, i64>(9)?,
        ))
    })?;
    for row in mapped {
        rows.push(row?);
    }

    let selected_status = query.status.as_deref().unwrap_or("");
    let selected_provider = query.provider.as_deref().unwrap_or("");
    let mut body = format!(
        "<h1>Candidates</h1>\
         <form class=\"admin-actions\" method=\"get\" action=\"/admin/candidates\">\
           <label>Status <select name=\"status\">\
             <option value=\"\">All</option>{status_options}\
           </select></label>\
           <label>Provider <input type=\"text\" name=\"provider\" value=\"{provider}\"></label>\
           <button type=\"submit\">Filter</button>\
         </form>\
         <table class=\"spec-table\"><thead><tr><th>Candidate</th><th>Provider</th><th>Diff</th><th>Decision</th><th>Quarantine</th><th>Applied</th><th>Created</th></tr></thead><tbody>",
        status_options = [
            "pending",
            "approved",
            "rejected",
            "ignored",
            "quarantined",
            "removed"
        ]
        .iter()
        .map(|status| format!(
            "<option value=\"{status}\"{}\">{status}</option>",
            if *status == selected_status {
                " selected"
            } else {
                ""
            }
        ))
        .collect::<String>(),
        provider = escape_html(selected_provider)
    );
    for (
        id,
        provider,
        identity,
        source_uri,
        diff,
        review,
        decision,
        quarantine,
        applied,
        created,
    ) in rows
    {
        let id = Uuid::from_slice(&id)
            .map(|value| value.to_string())
            .unwrap_or_default();
        body.push_str(&format!(
            "<tr><td><a href=\"/admin/candidates/{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&id),
            escape_html(&identity),
            escape_html(&provider),
            escape_html(&diff),
            admin_badge(&decision),
            escape_html(&quarantine),
            applied.map(format_timestamp).unwrap_or_else(|| "—".to_string()),
            format_timestamp(created),
        ));
        let _ = (review, source_uri);
    }
    body.push_str("</tbody></table>");
    Ok(layout::admin_page("Candidates", &body))
}

async fn admin_candidate(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = require_admin(&headers) {
        return response;
    }
    if Uuid::parse_str(&id).is_err() {
        return html_response(StatusCode::NOT_FOUND, "not found".to_string()).into_response();
    }
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || candidate_body(&path, &id)).await;
    match result {
        Ok(Ok(Some(body))) => html_response(StatusCode::OK, body).into_response(),
        Ok(Ok(None)) => {
            html_response(StatusCode::NOT_FOUND, "not found".to_string()).into_response()
        }
        Ok(Err(error)) => {
            eprintln!("candidate detail failed: {error:#}");
            html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                admin_error_body("Candidate detail failed", &error.to_string()),
            )
            .into_response()
        }
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Candidate detail worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

struct CandidateDetail {
    id: Vec<u8>,
    provider: String,
    provider_run_id: Vec<u8>,
    identity: String,
    source_uri: String,
    diff: String,
    review_status: String,
    review_decision: String,
    quarantine: String,
    fingerprint: String,
    previous_fingerprint: Option<String>,
    normalized_zstd: Vec<u8>,
    validation_findings: String,
    reviewer_note: Option<String>,
    applied_at: Option<i64>,
    created_at: i64,
    snapshot_id: Option<Vec<u8>>,
}

fn candidate_body(path: &FsPath, id: &str) -> Result<Option<String>> {
    let conn = open_write_conn(path)?;
    let candidate_id = Uuid::parse_str(id)?;
    let row = conn
        .query_row(
            "SELECT id, provider, provider_run_id, candidate_identity, source_uri,
                    diff_classification, review_status, review_decision, quarantine_status,
                    fingerprint, previous_fingerprint, normalized_zstd,
                    validation_findings_json, reviewer_note, applied_at, created_at,
                    source_snapshot_id
             FROM record_candidates WHERE id = ?1",
            params![candidate_id.as_bytes().to_vec()],
            |row| {
                Ok(CandidateDetail {
                    id: row.get(0)?,
                    provider: row.get(1)?,
                    provider_run_id: row.get(2)?,
                    identity: row.get(3)?,
                    source_uri: row.get(4)?,
                    diff: row.get(5)?,
                    review_status: row.get(6)?,
                    review_decision: row.get(7)?,
                    quarantine: row.get(8)?,
                    fingerprint: row.get(9)?,
                    previous_fingerprint: row.get(10)?,
                    normalized_zstd: row.get(11)?,
                    validation_findings: row.get(12)?,
                    reviewer_note: row.get(13)?,
                    applied_at: row.get(14)?,
                    created_at: row.get(15)?,
                    snapshot_id: row.get(16)?,
                })
            },
        )
        .optional()?;
    let Some(candidate) = row else {
        return Ok(None);
    };
    let normalized = zstd::decode_all(candidate.normalized_zstd.as_slice())
        .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let pretty = serde_json::to_string_pretty(&normalized).unwrap_or_default();
    let candidate_id = Uuid::from_slice(&candidate.id)
        .map(|value| value.to_string())
        .unwrap_or_default();
    let provider_run_id = Uuid::from_slice(&candidate.provider_run_id)
        .map(|value| value.to_string())
        .unwrap_or_default();
    let snapshot = candidate
        .snapshot_id
        .as_deref()
        .and_then(|id| Uuid::from_slice(id).ok())
        .map(|id| id.to_string())
        .unwrap_or_else(|| "—".to_string());
    let mut body = format!(
        "<p><a href=\"/admin/candidates\">← Candidates</a></p><h1>{identity}</h1>\
         <table class=\"spec-table\"><tbody>\
         <tr><th>Candidate</th><td>{candidate_id}</td></tr>\
         <tr><th>Provider</th><td>{provider}</td></tr>\
         <tr><th>Provider run</th><td>{provider_run_id}</td></tr>\
         <tr><th>Source URI</th><td>{source_uri}</td></tr>\
         <tr><th>Diff</th><td>{diff}</td></tr>\
         <tr><th>Review</th><td>{review_status} / {review_decision}</td></tr>\
         <tr><th>Quarantine</th><td>{quarantine}</td></tr>\
         <tr><th>Fingerprint</th><td>{fingerprint}</td></tr>\
         <tr><th>Previous fingerprint</th><td>{previous}</td></tr>\
         <tr><th>Snapshot</th><td>{snapshot}</td></tr>\
         <tr><th>Applied</th><td>{applied}</td></tr>\
         <tr><th>Created</th><td>{created}</td></tr>\
         <tr><th>Note</th><td>{note}</td></tr>\
         </tbody></table>\
         <h2>Canonical fields</h2><pre class=\"admin-json\">{pretty}</pre>\
         <h2>Validation findings</h2><pre class=\"admin-json\">{findings}</pre>",
        identity = escape_html(&candidate.identity),
        provider = escape_html(&candidate.provider),
        source_uri = escape_html(&candidate.source_uri),
        diff = escape_html(&candidate.diff),
        review_status = escape_html(&candidate.review_status),
        review_decision = escape_html(&candidate.review_decision),
        quarantine = escape_html(&candidate.quarantine),
        fingerprint = escape_html(&candidate.fingerprint),
        previous = escape_html(candidate.previous_fingerprint.as_deref().unwrap_or("—")),
        applied = candidate
            .applied_at
            .map(format_timestamp)
            .unwrap_or_else(|| "—".to_string()),
        created = format_timestamp(candidate.created_at),
        note = escape_html(candidate.reviewer_note.as_deref().unwrap_or("")),
        pretty = escape_html(&pretty),
        findings = escape_html(&candidate.validation_findings),
    );

    let csrf = |action: &str| csrf_field(&format!("candidate:{candidate_id}:{action}"));
    if candidate.applied_at.is_none() {
        if candidate.diff == "removed" {
            body.push_str(&format!(
                "<h2>Removal</h2><p>This candidate is a removed source identity. Removal is logical only: the canonical row and candidate snapshot are retained.</p>\
                 <form class=\"admin-actions\" method=\"post\" action=\"/admin/candidates/{candidate_id}/remove\">\
                 {csrf_remove}\
                 <label>Confirmation <input type=\"text\" name=\"confirm\" placeholder=\"REMOVE\" required></label>\
                 <label>Actor <input type=\"text\" name=\"actor\" value=\"admin\"></label>\
                 <label class=\"admin-wide\">Note <textarea name=\"note\" placeholder=\"Reason for removal\"></textarea></label>\
                 <button type=\"submit\">Tombstone candidate</button></form>",
                csrf_remove = csrf("remove"),
            ));
        } else {
            body.push_str(&format!(
                "<h2>Review</h2>\
                 <form class=\"admin-actions\" method=\"post\" action=\"/admin/candidates/{candidate_id}/approve\">{csrf_approve}\
                 <label>Actor <input type=\"text\" name=\"actor\" value=\"admin\"></label>\
                 <label class=\"admin-wide\">Note <textarea name=\"note\"></textarea></label>\
                 <button type=\"submit\">Approve and apply</button></form>\
                 <form class=\"admin-actions\" method=\"post\" action=\"/admin/candidates/{candidate_id}/reject\">{csrf_reject}\
                 <label>Actor <input type=\"text\" name=\"actor\" value=\"admin\"></label>\
                 <button type=\"submit\">Reject</button></form>\
                 <form class=\"admin-actions\" method=\"post\" action=\"/admin/candidates/{candidate_id}/ignore\">{csrf_ignore}\
                 <label>Actor <input type=\"text\" name=\"actor\" value=\"admin\"></label>\
                 <button type=\"submit\">Ignore</button></form>",
                csrf_approve = csrf("approve"),
                csrf_reject = csrf("reject"),
                csrf_ignore = csrf("ignore"),
            ));
        }
    }
    body.push_str(&format!(
        "<h2>Override</h2>\
         <form class=\"admin-actions\" method=\"post\" action=\"/admin/candidates/{candidate_id}/override\">{csrf_override}\
         <label>Field <input type=\"text\" name=\"field\" required></label>\
         <label>Value <input type=\"text\" name=\"value\" required></label>\
         <label class=\"admin-wide\">Note <textarea name=\"note\"></textarea></label>\
         <label>Actor <input type=\"text\" name=\"actor\" value=\"admin\"></label>\
         <button type=\"submit\">Record override</button></form>",
        csrf_override = csrf("override"),
    ));
    Ok(Some(layout::admin_page("Candidate", &body)))
}

#[derive(Debug, Deserialize)]
struct ReviewForm {
    csrf: String,
    #[serde(default)]
    actor: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Deserialize)]
struct OverrideForm {
    csrf: String,
    #[serde(default)]
    actor: String,
    #[serde(default)]
    note: String,
    field: String,
    value: String,
}

#[derive(Debug, Deserialize)]
struct RemoveForm {
    csrf: String,
    #[serde(default)]
    actor: String,
    #[serde(default)]
    note: String,
    confirm: String,
}

async fn admin_candidate_approve(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ReviewForm>,
) -> Response {
    review_action(
        &state,
        &headers,
        &id,
        ingest::CandidateAction::Approve,
        &form,
    )
    .await
}

async fn admin_candidate_reject(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ReviewForm>,
) -> Response {
    review_action(
        &state,
        &headers,
        &id,
        ingest::CandidateAction::Reject,
        &form,
    )
    .await
}

async fn admin_candidate_ignore(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ReviewForm>,
) -> Response {
    review_action(
        &state,
        &headers,
        &id,
        ingest::CandidateAction::Ignore,
        &form,
    )
    .await
}

async fn review_action(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    action: ingest::CandidateAction,
    form: &ReviewForm,
) -> Response {
    if let Some(response) = require_admin(headers) {
        return response;
    }
    let scope = format!("candidate:{id}:{}", action.as_str());
    if !csrf_valid(&form.csrf, &scope) {
        return html_response(StatusCode::FORBIDDEN, "invalid CSRF token".to_string())
            .into_response();
    }
    let path = state.db_path.clone();
    let id = id.to_string();
    let redirect_id = id.clone();
    let actor = actor_or_admin(&form.actor);
    let note = form.note.trim().to_string();
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let conn = open_write_conn(&path)?;
        let mut store = hiraeth_store::Store { conn };
        ingest::review_candidate(&mut store, &id, action, &actor, &note, unix_seconds())?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => redirect_response(&format!("/admin/candidates/{redirect_id}")),
        Ok(Err(error)) => {
            eprintln!("admin review action failed: {error:#}");
            html_response(
                StatusCode::BAD_REQUEST,
                admin_error_body("Review action failed", &error.to_string()),
            )
            .into_response()
        }
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Review worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

async fn admin_candidate_override(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<OverrideForm>,
) -> Response {
    if let Some(response) = require_admin(&headers) {
        return response;
    }
    let scope = format!("candidate:{id}:override");
    if !csrf_valid(&form.csrf, &scope) {
        return html_response(StatusCode::FORBIDDEN, "invalid CSRF token".to_string())
            .into_response();
    }
    let path = state.db_path.clone();
    let id = id.clone();
    let redirect_id = id.clone();
    let actor = actor_or_admin(&form.actor);
    let note = form.note.trim().to_string();
    let value = match serde_json::from_str(&form.value) {
        Ok(value) => value,
        Err(_) => Value::String(form.value),
    };
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let conn = open_write_conn(&path)?;
        let mut store = hiraeth_store::Store { conn };
        ingest::override_candidate(
            &mut store,
            &id,
            &form.field,
            &value,
            &actor,
            &note,
            unix_seconds(),
        )?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => redirect_response(&format!("/admin/candidates/{redirect_id}")),
        Ok(Err(error)) => html_response(
            StatusCode::BAD_REQUEST,
            admin_error_body("Override failed", &error.to_string()),
        )
        .into_response(),
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Override worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

async fn admin_candidate_remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<RemoveForm>,
) -> Response {
    if let Some(response) = require_admin(&headers) {
        return response;
    }
    let scope = format!("candidate:{id}:remove");
    if !csrf_valid(&form.csrf, &scope) {
        return html_response(StatusCode::FORBIDDEN, "invalid CSRF token".to_string())
            .into_response();
    }
    let path = state.db_path.clone();
    let id = id.clone();
    let redirect_id = id.clone();
    let actor = actor_or_admin(&form.actor);
    let note = form.note.trim().to_string();
    let confirm = form.confirm.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let conn = open_write_conn(&path)?;
        let mut store = hiraeth_store::Store { conn };
        ingest::tombstone_candidate(&mut store, &id, &confirm, &actor, &note, unix_seconds())?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => redirect_response(&format!("/admin/candidates/{redirect_id}")),
        Ok(Err(error)) => html_response(
            StatusCode::BAD_REQUEST,
            admin_error_body("Removal refused", &error.to_string()),
        )
        .into_response(),
        Err(error) => html_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            admin_error_body("Removal worker failed", &error.to_string()),
        )
        .into_response(),
    }
}

fn csrf_field(scope: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        escape_html(&csrf_token(scope))
    )
}

fn csrf_token(scope: &str) -> String {
    let secret = std::env::var("HIRAETH_ADMIN_PASSWORD").unwrap_or_default();
    csrf_token_with(&secret, scope, unix_seconds())
}

fn csrf_token_with(secret: &str, scope: &str, timestamp: i64) -> String {
    let nonce = Uuid::new_v4().simple().to_string();
    let signature = sha256_hex(format!("{nonce}:{timestamp}:{scope}:{secret}").as_bytes());
    format!("{nonce}.{timestamp}.{signature}")
}

fn csrf_valid(token: &str, scope: &str) -> bool {
    let secret = std::env::var("HIRAETH_ADMIN_PASSWORD").unwrap_or_default();
    csrf_valid_with(token, scope, &secret, unix_seconds())
}

fn csrf_valid_with(token: &str, scope: &str, secret: &str, now: i64) -> bool {
    let mut parts = token.split('.');
    let (Some(nonce), Some(timestamp), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(timestamp) = timestamp.parse::<i64>() else {
        return false;
    };
    if timestamp > now + 60 || now.saturating_sub(timestamp) > 3600 {
        return false;
    }
    let expected = sha256_hex(format!("{nonce}:{timestamp}:{scope}:{secret}").as_bytes());
    constant_time_eq(signature.as_bytes(), expected.as_bytes())
}

fn actor_or_admin(actor: &str) -> String {
    let actor = actor.trim();
    if actor.is_empty() {
        "admin".to_string()
    } else {
        actor.chars().take(120).collect()
    }
}

fn require_admin(headers: &HeaderMap) -> Option<Response> {
    let user = std::env::var("HIRAETH_ADMIN_USERNAME")
        .ok()
        .filter(|value| !value.is_empty());
    let password = std::env::var("HIRAETH_ADMIN_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty());
    basic_auth_gate(headers, user.as_deref(), password.as_deref())
}

/// Shared BasicAuth decision for write surfaces. Unconfigured credentials are
/// hidden as 404; configured credentials without a valid header are 401.
fn basic_auth_gate(
    headers: &HeaderMap,
    user: Option<&str>,
    password: Option<&str>,
) -> Option<Response> {
    let (Some(user), Some(password)) = (user, password) else {
        return Some(html_response(StatusCode::NOT_FOUND, "not found".to_string()).into_response());
    };
    if authorized_with(headers, user, password) {
        None
    } else {
        Some(unauthorized().into_response())
    }
}

fn require_ops(headers: &HeaderMap) -> Option<Response> {
    if !admin_configured("HIRAETH_OPS_USERNAME", "HIRAETH_OPS_PASSWORD") {
        return Some(html_response(StatusCode::NOT_FOUND, "not found".to_string()).into_response());
    }
    if !authorized(headers, "HIRAETH_OPS_USERNAME", "HIRAETH_OPS_PASSWORD") {
        return Some(unauthorized().into_response());
    }
    None
}

fn admin_badge(decision: &str) -> String {
    let class = match decision {
        "approved" => "admin-badge admin-badge--approved",
        "rejected" => "admin-badge admin-badge--rejected",
        "ignored" => "admin-badge admin-badge--ignored",
        _ => "admin-badge",
    };
    format!("<span class=\"{class}\">{}</span>", escape_html(decision))
}

fn admin_error_body(title: &str, message: &str) -> String {
    format!(
        "<h1>{}</h1><p>{}</p><p><a href=\"/admin\">Back to admin</a></p>",
        escape_html(title),
        escape_html(message)
    )
}

fn redirect_response(location: &str) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    add_security_headers(&mut headers);
    (StatusCode::SEE_OTHER, headers, String::new()).into_response()
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    add_security_headers(&mut headers);
    (status, headers, value.to_string()).into_response()
}

fn json_error(status: StatusCode, message: &str) -> Response {
    json_response(status, json!({"error": message}))
}

fn open_write_conn(path: &FsPath) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("open writable SQLite database {}", path.display()))?;
    hiraeth_store::schema::migrate(&conn)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
    Ok(conn)
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let max = left.len().max(right.len());
    let mut diff = (left.len() ^ right.len()) as u64;
    for index in 0..max {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= u64::from(a ^ b);
    }
    diff == 0
}

fn admin_configured(user: &str, password: &str) -> bool {
    std::env::var(user).is_ok_and(|value| !value.is_empty())
        && std::env::var(password).is_ok_and(|value| !value.is_empty())
}

fn authorized(headers: &HeaderMap, user: &str, password: &str) -> bool {
    let (Ok(expected_user), Ok(expected_password)) = (std::env::var(user), std::env::var(password))
    else {
        return false;
    };
    authorized_with(headers, &expected_user, &expected_password)
}

fn authorized_with(headers: &HeaderMap, expected_user: &str, expected_password: &str) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Basic "))
    else {
        return false;
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(value) else {
        return false;
    };
    constant_time_eq(
        decoded.as_slice(),
        format!("{expected_user}:{expected_password}").as_bytes(),
    )
}

fn html_response(status: StatusCode, body: String) -> (StatusCode, HeaderMap, String) {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (status, headers, body)
}

fn json_bytes_response(bytes: bytes::Bytes, etag: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    (StatusCode::OK, headers, Body::from(bytes)).into_response()
}

fn cache_json_response(state: &AppState, key: String, value: &Value) -> (bytes::Bytes, String) {
    let bytes = bytes::Bytes::from(serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()));
    let etag = format!("\"{}\"", sha256_hex(&bytes));
    if let Ok(mut cache) = state.cache.lock() {
        cache.put(key, bytes.clone());
    }
    (bytes, etag)
}

fn cache_bytes_response(
    state: &AppState,
    key: String,
    bytes: bytes::Bytes,
) -> (bytes::Bytes, String) {
    let etag = format!("\"{}\"", sha256_hex(&bytes));
    if let Ok(mut cache) = state.cache.lock() {
        cache.put(key, bytes.clone());
    }
    (bytes, etag)
}

fn cached_json(state: &AppState, key: &str) -> Option<Response> {
    let mut cache = state.cache.lock().ok()?;
    let cached = cache.get(key)?;
    Some(json_bytes_response(cached.bytes, &cached.etag))
}

fn unauthorized() -> (StatusCode, HeaderMap, String) {
    let (status, mut headers, body) =
        html_response(StatusCode::UNAUTHORIZED, "unauthorized".into());
    headers.insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Hiraeth\""),
    );
    (status, headers, body)
}

async fn with_db<T, F>(state: &AppState, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        work(&conn)
    })
    .await
    .context("database worker")?
}

fn public_html(
    status: StatusCode,
    body: String,
    cache_control: &'static str,
) -> (StatusCode, HeaderMap, String) {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    add_security_headers(&mut headers);
    (status, headers, body)
}

fn add_security_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; object-src 'none'; frame-ancestors 'self'; base-uri 'self'; form-action 'self'",
        ),
    );
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=63072000; includeSubDomains"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
}

async fn page_home(State(state): State<AppState>) -> impl IntoResponse {
    match with_db(&state, home_payload).await {
        Ok((book, upcoming, recent, presses, counts)) => {
            let html = layout::page(layout::Doc::new(
                "Independent literary presses",
                "A catalogue of books from independent literary presses.",
                views::home(book.as_ref(), upcoming, &recent, &presses, counts),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Err(error) => {
            eprintln!("home page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_browse(
    State(state): State<AppState>,
    Query(query): Query<PageFilters>,
) -> impl IntoResponse {
    let filters = browse_filters(&query);
    let page = query.page.unwrap_or(1);
    match with_db(&state, move |conn| browse_payload(conn, &filters, page)).await {
        Ok((books, links, filters, publishers, series)) => {
            let html = layout::page(layout::Doc::new(
                "Books",
                "Browse books from independent literary presses.",
                views::browse(&books, links, &filters, &publishers, &series),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Err(error) => {
            eprintln!("browse page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_search(
    State(state): State<AppState>,
    Query(query): Query<PageFilters>,
) -> impl IntoResponse {
    let q = query.q.unwrap_or_default().trim().to_string();
    let filters = BrowseFilters {
        q: q.clone(),
        ..BrowseFilters::default()
    };
    let page = query.page.unwrap_or(1);
    match with_db(&state, move |conn| {
        let (books, links) = query_books(conn, &filters, page)?;
        Ok((books, links))
    })
    .await
    {
        Ok((books, links)) => {
            let html = layout::page(layout::Doc::new(
                if q.is_empty() {
                    "Search".to_string()
                } else {
                    format!("Search: {q}")
                },
                "Search the Hiraeth catalogue by title, author, press, or ISBN.",
                views::search(&q, &books, links),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Err(error) => {
            eprintln!("search page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_shelf(State(state): State<AppState>) -> impl IntoResponse {
    match with_db(&state, |conn| {
        let (book, _, recent, _, counts) = home_payload(conn)?;
        let mut starters = Vec::new();
        if let Some(book) = book {
            starters.push(book);
        }
        starters.extend(recent);
        starters.truncate(3);
        Ok((starters, counts.books))
    })
    .await
    {
        Ok((starters, catalog_count)) => public_html(
            StatusCode::OK,
            layout::page(layout::Doc::new(
                "Shelf",
                "A browser-local reading list of catalogue books.",
                views::shelf(&starters, catalog_count),
            )),
            "public, max-age=60, stale-while-revalidate=300",
        ),
        Err(error) => {
            eprintln!("shelf page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_publishers(State(state): State<AppState>) -> impl IntoResponse {
    match with_db(&state, publisher_index).await {
        Ok(publishers) => {
            let html = layout::page(layout::Doc::new(
                "Publishers",
                "The independent literary presses in the Hiraeth catalogue.",
                views::publishers(&publishers),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Err(error) => {
            eprintln!("publishers page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_publisher(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    if matches!(
        slug.as_str(),
        "a-strange-object" | "fum-destampa" | "la-reunion" | "phoneme-media"
    ) {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::LOCATION,
            HeaderValue::from_static("/publishers/deep-vellum"),
        );
        return (StatusCode::MOVED_PERMANENTLY, headers, String::new());
    }
    let detail_slug = slug.clone();
    match with_db(&state, move |conn| publisher_payload(conn, &detail_slug)).await {
        Ok(Some((publisher, books, series, formats, publishers, index))) => {
            let html = layout::page(layout::Doc::new(
                &publisher.name,
                "Books published by the press.",
                views::publisher(&PublisherPage {
                    publisher: &publisher,
                    books: &books,
                    series: &series,
                    formats,
                    publishers: &publishers,
                    index,
                }),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=300, stale-while-revalidate=600",
            )
        }
        Ok(None) => public_html(
            StatusCode::NOT_FOUND,
            layout::page(layout::Doc::new(
                "Publisher not found",
                "No publisher matches that slug.",
                layout::not_found_body("Publisher not found", "No publisher matches that slug."),
            )),
            "no-store",
        ),
        Err(error) => {
            eprintln!("publisher page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_series(State(state): State<AppState>) -> impl IntoResponse {
    match with_db(&state, series_summaries).await {
        Ok(series) => {
            let html = layout::page(layout::Doc::new(
                "Collections",
                "Series and collections from independent literary presses.",
                views::series_index(&series),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Err(error) => {
            eprintln!("series page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_series_show(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    match with_db(&state, move |conn| {
        let Some(value) = load_series_detail(conn, &slug)? else {
            return Ok(None);
        };
        let series = SeriesSummary::from_value(&value);
        let books: Vec<RenderBook> = value
            .get("editions")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(RenderBook::from_value).collect())
            .unwrap_or_default();
        Ok(Some((series, books)))
    })
    .await
    {
        Ok(Some((series, books))) => public_html(
            StatusCode::OK,
            layout::page(layout::Doc::new(
                &series.title,
                "A collection from the Hiraeth catalogue.",
                views::series_show(Some(&series), &books),
            )),
            "public, max-age=300, stale-while-revalidate=600",
        ),
        Ok(None) => public_html(
            StatusCode::NOT_FOUND,
            layout::page(layout::Doc::new(
                "Collection not found",
                "No collection matches that slug.",
                layout::not_found_body("Collection not found", "No collection matches that slug."),
            )),
            "no-store",
        ),
        Err(error) => {
            eprintln!("series page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_contributors(
    State(state): State<AppState>,
    Query(query): Query<PageFilters>,
) -> impl IntoResponse {
    let role = query
        .role
        .filter(|role| role == "author" || role == "translator");
    let role_key = role.clone();
    match with_db(&state, move |conn| {
        contributor_summaries(conn, role_key.as_deref())
    })
    .await
    {
        Ok(contributors) => {
            let title = match role.as_deref() {
                Some("author") => "Authors",
                Some("translator") => "Translators",
                _ => "Contributors",
            };
            let html = layout::page(layout::Doc::new(
                title,
                "The authors and translators in the Hiraeth catalogue.",
                views::contributors(&contributors, role.as_deref()),
            ));
            public_html(
                StatusCode::OK,
                html,
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Err(error) => {
            eprintln!("contributors page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_contributor(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    match with_db(&state, move |conn| {
        Ok(load_contributor_detail(conn, &slug)?
            .map(|value| ContributorSummary::from_value(&value)))
    })
    .await
    {
        Ok(Some(contributor)) => public_html(
            StatusCode::OK,
            layout::page(layout::Doc::new(
                &contributor.name,
                "A contributor in the Hiraeth catalogue.",
                views::contributor(Some(&contributor)),
            )),
            "public, max-age=300, stale-while-revalidate=600",
        ),
        Ok(None) => public_html(
            StatusCode::NOT_FOUND,
            layout::page(layout::Doc::new(
                "Contributor not found",
                "No contributor matches that slug.",
                layout::not_found_body(
                    "Contributor not found",
                    "No contributor matches that slug.",
                ),
            )),
            "no-store",
        ),
        Err(error) => {
            eprintln!("contributor page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_book(State(state): State<AppState>, Path(slug): Path<String>) -> impl IntoResponse {
    match with_db(&state, move |conn| {
        let Some(value) = load_book(conn, &slug)? else {
            return Ok(None);
        };
        let book = RenderBook::from_value(&value);
        let related = related_books(conn, &book)?;
        Ok(Some((book, related)))
    })
    .await
    {
        Ok(Some((book, related))) => {
            let description = book
                .description_excerpt(160)
                .unwrap_or_else(|| "A book record from the Hiraeth catalogue.".to_string());
            public_html(
                StatusCode::OK,
                layout::page(layout::Doc::new(
                    &book.title,
                    description,
                    views::book(Some(&book), &related),
                )),
                "public, max-age=60, stale-while-revalidate=300",
            )
        }
        Ok(None) => public_html(
            StatusCode::NOT_FOUND,
            layout::page(layout::Doc::new(
                "Book not found",
                "No book matches that slug.",
                layout::not_found_body("Book not found", "No book matches that slug."),
            )),
            "no-store",
        ),
        Err(error) => {
            eprintln!("book page error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_edition(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let lookup = slug.clone();
    match with_db(&state, move |conn| load_book(conn, &lookup)).await {
        Ok(Some(value)) => {
            let target = format!(
                "/books/{}",
                value.get("slug").and_then(Value::as_str).unwrap_or(&slug)
            );
            let mut headers = HeaderMap::new();
            if let Ok(location) = HeaderValue::from_str(&target) {
                headers.insert(header::LOCATION, location);
            }
            (StatusCode::MOVED_PERMANENTLY, headers, String::new())
        }
        Ok(None) => public_html(
            StatusCode::NOT_FOUND,
            layout::page(layout::Doc::new(
                "Book not found",
                "No book matches that slug.",
                layout::not_found_body("Book not found", "No book matches that slug."),
            )),
            "no-store",
        ),
        Err(error) => {
            eprintln!("edition redirect error: {error:#}");
            public_html(
                StatusCode::INTERNAL_SERVER_ERROR,
                layout::page(layout::Doc::new(
                    "Unavailable",
                    "The catalogue is temporarily unavailable.",
                    layout::not_found_body(
                        "Temporarily unavailable",
                        "The catalogue could not be read.",
                    ),
                )),
                "no-store",
            )
        }
    }
}

async fn page_sitemap(State(state): State<AppState>) -> impl IntoResponse {
    let base_url = state.base_url.clone();
    match with_db(&state, move |conn| sitemap_body(conn, &base_url)).await {
        Ok(body) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/xml; charset=utf-8"),
            );
            (StatusCode::OK, headers, body.into_bytes())
        }
        Err(error) => {
            eprintln!("sitemap error: {error:#}");
            not_found()
        }
    }
}

async fn page_robots(State(state): State<AppState>) -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    (
        StatusCode::OK,
        headers,
        format!(
            "User-agent: *\nAllow: /\nDisallow: /admin\nDisallow: /ops\nSitemap: {}/sitemap.xml\n",
            state.base_url.trim_end_matches('/')
        ),
    )
}

async fn books(State(state): State<AppState>, Query(query): Query<BookQuery>) -> impl IntoResponse {
    let page = query.page.unwrap_or(1).clamp(1, 10_000);
    let page_size = query.page_size.unwrap_or(24).clamp(1, 100);
    let search = query.q.unwrap_or_default().trim().to_string();
    let sort = query.sort.unwrap_or_else(|| "newest".to_string());
    let cache_key = format!("books:{page}:{page_size}:{search}:{sort}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();

    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        list_books(&conn, page, page_size, &search, &sort)
    })
    .await;

    match result {
        Ok(Ok(payload)) => {
            let (bytes, etag) = cache_json_response(&state, cache_key, &payload);
            json_bytes_response(bytes, &etag)
        }
        Ok(Err(error)) => {
            eprintln!("api books error: {error:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(error_payload("internal_error", "book query failed")),
            )
                .into_response()
        }
        Err(error) => {
            eprintln!("api books join error: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(error_payload("internal_error", "book query failed")),
            )
                .into_response()
        }
    }
}

async fn book(State(state): State<AppState>, Path(slug): Path<String>) -> impl IntoResponse {
    let db = state.db.clone();
    let cache_key = format!("book:{slug}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        one_book(&conn, &slug)
    })
    .await;

    match result {
        Ok(Ok(Some(payload))) => {
            let value = json!({"data": payload});
            let (bytes, etag) = cache_json_response(&state, cache_key, &value);
            json_bytes_response(bytes, &etag)
        }
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(error_payload("not_found", "book not found")),
        )
            .into_response(),
        Ok(Err(error)) => {
            eprintln!("api book error: {error:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(error_payload("internal_error", "book query failed")),
            )
                .into_response()
        }
        Err(error) => {
            eprintln!("api book join error: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(error_payload("internal_error", "book query failed")),
            )
                .into_response()
        }
    }
}

async fn publishers(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> impl IntoResponse {
    let page = query.page.unwrap_or(1).clamp(1, 10_000);
    let page_size = query.page_size.unwrap_or(24).clamp(1, 100);
    let cache_key = format!("publishers:{page}:{page_size}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        list_publishers(&conn, page, page_size)
    })
    .await;
    match result {
        Ok(Ok(payload)) => {
            let (bytes, etag) = cache_json_response(&state, cache_key, &payload);
            json_bytes_response(bytes, &etag)
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "publisher query failed")),
        )
            .into_response(),
    }
}

async fn publisher_show(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let cache_key = format!("publisher-show:{slug}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        load_publisher_detail(&conn, &slug)
    })
    .await;
    match result {
        Ok(Ok(Some(payload))) => {
            let (bytes, etag) = cache_bytes_response(&state, cache_key, payload);
            json_bytes_response(bytes, &etag)
        }
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(error_payload("not_found", "publisher not found")),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "publisher query failed")),
        )
            .into_response(),
    }
}

async fn series_list(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> impl IntoResponse {
    let page = query.page.unwrap_or(1).clamp(1, 10_000);
    let page_size = query.page_size.unwrap_or(24).clamp(1, 100);
    let cache_key = format!("series:{page}:{page_size}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        list_series(&conn, page, page_size)
    })
    .await;
    match result {
        Ok(Ok(payload)) => {
            let (bytes, etag) = cache_json_response(&state, cache_key, &payload);
            json_bytes_response(bytes, &etag)
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "series query failed")),
        )
            .into_response(),
    }
}

async fn contributors(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> impl IntoResponse {
    let page = query.page.unwrap_or(1).clamp(1, 10_000);
    let page_size = query.page_size.unwrap_or(24).clamp(1, 100);
    let cache_key = format!("contributors:{page}:{page_size}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        list_contributors(&conn, page, page_size)
    })
    .await;
    match result {
        Ok(Ok(payload)) => {
            let (bytes, etag) = cache_json_response(&state, cache_key, &payload);
            json_bytes_response(bytes, &etag)
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "contributor query failed")),
        )
            .into_response(),
    }
}

async fn series_show(State(state): State<AppState>, Path(slug): Path<String>) -> impl IntoResponse {
    let cache_key = format!("series-show:{slug}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        load_series_detail(&conn, &slug)
    })
    .await;
    match result {
        Ok(Ok(Some(payload))) => {
            let value = json!({"data": payload});
            let (bytes, etag) = cache_json_response(&state, cache_key, &value);
            json_bytes_response(bytes, &etag)
        }
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(error_payload("not_found", "series not found")),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "series query failed")),
        )
            .into_response(),
    }
}

async fn contributor_show(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let cache_key = format!("contributor-show:{slug}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        load_contributor_detail(&conn, &slug)
    })
    .await;
    match result {
        Ok(Ok(Some(payload))) => {
            let value = json!({"data": payload});
            let (bytes, etag) = cache_json_response(&state, cache_key, &value);
            json_bytes_response(bytes, &etag)
        }
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(error_payload("not_found", "contributor not found")),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "contributor query failed")),
        )
            .into_response(),
    }
}

async fn edition_show(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let cache_key = format!("edition-show:{slug}");
    if let Some(response) = cached_json(&state, &cache_key) {
        return response;
    }
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = db
            .acquire()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        load_edition(&conn, &slug)
    })
    .await;
    match result {
        Ok(Ok(Some(payload))) => {
            let value = json!({"data": payload});
            let (bytes, etag) = cache_json_response(&state, cache_key, &value);
            json_bytes_response(bytes, &etag)
        }
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(error_payload("not_found", "edition not found")),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error_payload("internal_error", "edition query failed")),
        )
            .into_response(),
    }
}

const OPENAPI_DOCUMENT: &str = include_str!("../openapi.json");

async fn openapi() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    (headers, OPENAPI_DOCUMENT)
}

fn browse_filters(query: &PageFilters) -> BrowseFilters {
    BrowseFilters {
        q: query.q.clone().unwrap_or_default().trim().to_string(),
        publisher: query
            .publisher
            .clone()
            .unwrap_or_default()
            .trim()
            .to_string(),
        role: query.role.clone().unwrap_or_default().trim().to_string(),
        contributor: query
            .contributor
            .clone()
            .unwrap_or_default()
            .trim()
            .to_string(),
        format: query.format.clone().unwrap_or_default().trim().to_string(),
        language: query
            .language
            .clone()
            .unwrap_or_default()
            .trim()
            .to_string(),
        subject: query.subject.clone().unwrap_or_default().trim().to_string(),
        series: query.series.clone().unwrap_or_default().trim().to_string(),
        year: query.year.clone().unwrap_or_default().trim().to_string(),
        sort: query.sort.clone().unwrap_or_else(|| "newest".to_string()),
        view: query.view.clone().unwrap_or_else(|| "covers".to_string()),
    }
}

type HomePayload = (
    Option<RenderBook>,
    bool,
    Vec<RenderBook>,
    Vec<PublisherSummary>,
    layout::SiteCounts,
);

type BrowsePayload = (
    Vec<RenderBook>,
    PageLinks,
    BrowseFilters,
    Vec<PublisherSummary>,
    Vec<SeriesSummary>,
);

type PublisherPayload = (
    PublisherSummary,
    Vec<RenderBook>,
    Vec<SeriesSummary>,
    usize,
    Vec<PublisherSummary>,
    Option<usize>,
);

fn home_payload(conn: &Connection) -> Result<HomePayload> {
    let books: i64 = conn.query_row(
        "SELECT COUNT(*) FROM works w
           WHERE EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id)",
        [],
        |row| row.get(0),
    )?;
    let presses: i64 = conn.query_row(
        "SELECT COUNT(*) FROM publishers p WHERE EXISTS (SELECT 1 FROM editions e WHERE e.publisher_id = p.id)",
        [],
        |row| row.get(0),
    )?;
    let collections: i64 = conn.query_row(
        "SELECT COUNT(*) FROM series s WHERE EXISTS (SELECT 1 FROM series_memberships sm WHERE sm.series_id = s.id)",
        [],
        |row| row.get(0),
    )?;
    let counts = layout::SiteCounts {
        books,
        presses,
        collections,
    };

    let today = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64 / 86_400)
        .unwrap_or(0);
    let mut upcoming_statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM works w
         WHERE w.is_book = 1
           AND EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id AND e.published_on > ?1)
           AND lower(w.title) NOT LIKE '%subscription%'
           AND lower(w.title) NOT LIKE '%bundle%'
           AND lower(w.title) NOT LIKE '%gift card%'
           AND lower(w.title) NOT LIKE '%gift_card%'
           AND lower(w.title) NOT LIKE '%merch%'
           AND lower(w.title) NOT LIKE '%box set%'
           AND lower(w.title) NOT LIKE '%boxed set%'
           AND EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id
                       AND coalesce(e.format, '') NOT IN
                           ('bundle', 'subscription', 'gift_card', 'merch', 'supporter_only'))
         ORDER BY (SELECT MIN(e.published_on) FROM editions e
                   WHERE e.work_id = w.id AND e.published_on > ?1) ASC,
                  lower(w.title)
         LIMIT 20",
    )?;
    let upcoming_slugs = upcoming_statement
        .query_map(params![today], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let upcoming = load_books(conn, &upcoming_slugs)?;
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM works w
         WHERE w.is_book = 1
           AND EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id
                       AND (e.published_on > ?1 OR e.published_on >= ?2))
           AND lower(w.title) NOT LIKE '%subscription%'
           AND lower(w.title) NOT LIKE '%bundle%'
           AND lower(w.title) NOT LIKE '%gift card%'
           AND lower(w.title) NOT LIKE '%gift_card%'
           AND lower(w.title) NOT LIKE '%merch%'
           AND lower(w.title) NOT LIKE '%box set%'
           AND lower(w.title) NOT LIKE '%boxed set%'
           AND EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id
                       AND coalesce(e.format, '') NOT IN
                           ('bundle', 'subscription', 'gift_card', 'merch', 'supporter_only'))
         ORDER BY (SELECT MAX(e.published_on) FROM editions e WHERE e.work_id = w.id) DESC,
                  lower(w.title)
         LIMIT 80",
    )?;
    let slugs = statement
        .query_map(params![today, today - 548], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut candidates = load_books(conn, &slugs)?;
    candidates.retain(|book| !book.title.is_empty());
    let spotlight = upcoming
        .iter()
        .find(|book| book.cover.is_some())
        .or_else(|| upcoming.first())
        .or_else(|| candidates.first())
        .cloned();
    let spotlight_index = spotlight
        .as_ref()
        .and_then(|spotlight| {
            candidates
                .iter()
                .position(|book| book.slug == spotlight.slug)
        })
        .unwrap_or(usize::MAX);
    let upcoming = spotlight
        .as_ref()
        .and_then(|book| book.published_on.as_deref())
        .and_then(parse_days)
        .is_some_and(|days| days > today);
    let recent = candidates
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != spotlight_index)
        .map(|(_, book)| book.clone())
        .take(4)
        .collect();

    let mut presses_statement = conn.prepare_cached(
        "SELECT p.name, p.slug, COUNT(DISTINCT e.work_id) AS books
         FROM publishers p
         JOIN editions e ON e.publisher_id = p.id
         GROUP BY p.id, p.name, p.slug
         ORDER BY books DESC, lower(p.name)
         LIMIT 6",
    )?;
    let presses_rows = presses_statement
        .query_map([], |row| {
            Ok(PublisherSummary {
                name: row.get(0)?,
                slug: row.get(1)?,
                editions_count: row.get(2)?,
                ..PublisherSummary::default()
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok((spotlight, upcoming, recent, presses_rows, counts))
}

fn browse_payload(conn: &Connection, filters: &BrowseFilters, page: u32) -> Result<BrowsePayload> {
    let (books, links) = query_books(conn, filters, page)?;
    let publishers = publisher_summaries(conn)?;
    let series = series_summaries(conn)?;
    Ok((books, links, filters.clone(), publishers, series))
}

fn query_books(
    conn: &Connection,
    filters: &BrowseFilters,
    page: u32,
) -> Result<(Vec<RenderBook>, PageLinks)> {
    const PAGE_SIZE: u32 = 24;
    let (clauses, mut values) = filter_clauses(filters);
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let count_sql = format!("SELECT COUNT(*) FROM works w{where_sql}");
    let total: i64 = conn.query_row(
        &count_sql,
        rusqlite::params_from_iter(values.iter()),
        |row| row.get(0),
    )?;
    let total_pages = ((total as u64).div_ceil(u64::from(PAGE_SIZE))).max(1) as u32;
    let page = page.clamp(1, total_pages);
    let offset = i64::from((page - 1) * PAGE_SIZE);
    let order = order_clause(filters.normalized_sort());
    let slug_sql = format!(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug FROM works w{where_sql} ORDER BY {order} LIMIT ? OFFSET ?"
    );
    values.push(rusqlite::types::Value::Integer(i64::from(PAGE_SIZE)));
    values.push(rusqlite::types::Value::Integer(offset));
    let mut statement = conn.prepare(&slug_sql)?;
    let slugs = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let books = load_books(conn, &slugs)?;
    Ok((
        books,
        PageLinks {
            page,
            total_pages,
            total_count: total,
            page_size: PAGE_SIZE,
        },
    ))
}

fn filter_clauses(filters: &BrowseFilters) -> (Vec<String>, Vec<rusqlite::types::Value>) {
    let mut clauses = vec!["EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id)".to_string()];
    let mut values = Vec::new();
    let text = |value: &str| value.trim().to_string();

    if let Some(q) = search_term(&filters.q) {
        clauses.push(
            "w.id IN (SELECT work_id FROM work_search WHERE lower(search_text) LIKE ? ESCAPE '\\')"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Text(q));
    }
    if !text(&filters.publisher).is_empty() {
        let needle = like_contains(&filters.publisher);
        clauses.push(
            "EXISTS (SELECT 1 FROM editions e JOIN publishers p ON p.id = e.publisher_id
                     WHERE e.work_id = w.id AND (p.slug = ? OR lower(p.name) LIKE ? ESCAPE '\\'))"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Text(filters.publisher.clone()));
        values.push(rusqlite::types::Value::Text(needle));
    }
    if !text(&filters.role).is_empty() {
        clauses.push(
            "EXISTS (SELECT 1 FROM contributions c WHERE c.work_id = w.id AND c.role = ?)"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Text(filters.role.to_lowercase()));
    }
    if !text(&filters.contributor).is_empty() {
        let needle = like_contains(&filters.contributor);
        clauses.push(
            "EXISTS (SELECT 1 FROM contributions c JOIN contributors ct ON ct.id = c.contributor_id
                     WHERE c.work_id = w.id AND (ct.slug = ? OR lower(ct.display_name) LIKE ? ESCAPE '\\'))"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Text(filters.contributor.clone()));
        values.push(rusqlite::types::Value::Text(needle));
    }
    if !text(&filters.format).is_empty() {
        clauses.push(
            "EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id AND e.format = ?)".to_string(),
        );
        values.push(rusqlite::types::Value::Text(filters.format.to_lowercase()));
    }
    if !text(&filters.language).is_empty() {
        clauses.push(
            "EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id AND e.language_code = ?)"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Text(
            filters.language.to_lowercase(),
        ));
    }
    if !text(&filters.subject).is_empty() {
        clauses.push("lower(w.subjects_json) LIKE ? ESCAPE '\\'".to_string());
        values.push(rusqlite::types::Value::Text(like_contains(
            &filters.subject,
        )));
    }
    if !text(&filters.series).is_empty() {
        let needle = like_contains(&filters.series);
        clauses.push(
            "EXISTS (SELECT 1 FROM series_memberships sm JOIN series s ON s.id = sm.series_id
                     WHERE sm.work_id = w.id AND (s.slug = ? OR lower(s.title) LIKE ? ESCAPE '\\'))"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Text(filters.series.clone()));
        values.push(rusqlite::types::Value::Text(needle));
    }
    if let Ok(year) = filters.year.parse::<i32>()
        && let (Some(start), Some(end)) = (
            parse_days(&format!("{year:04}-01-01")),
            parse_days(&format!("{:04}-01-01", year + 1)),
        )
    {
        clauses.push(
            "EXISTS (SELECT 1 FROM editions e WHERE e.work_id = w.id
                         AND e.published_on >= ? AND e.published_on < ?)"
                .to_string(),
        );
        values.push(rusqlite::types::Value::Integer(start));
        values.push(rusqlite::types::Value::Integer(end));
    }
    (clauses, values)
}

fn search_term(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(like_contains(trimmed))
}

fn like_contains(value: &str) -> String {
    let escaped = value
        .trim()
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{}%", escaped.to_lowercase())
}

fn order_clause(sort: &str) -> &'static str {
    match sort {
        "title" => "w.title COLLATE NOCASE ASC, CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END ASC",
        "author" => {
            "(SELECT MIN(c.sort_name) FROM contributions ct JOIN contributors c ON c.id = ct.contributor_id
              WHERE ct.work_id = w.id) ASC NULLS LAST, w.title COLLATE NOCASE ASC, CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END ASC"
        }
        "recently_added" => {
            "(SELECT MAX(sr.imported_at) FROM source_records sr JOIN editions e ON e.id = sr.edition_id
              WHERE e.work_id = w.id) DESC NULLS LAST, w.title COLLATE NOCASE ASC, CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END ASC"
        }
        "random" => "RANDOM()",
        _ => {
            "(SELECT MAX(e.published_on) FROM editions e WHERE e.work_id = w.id) DESC NULLS LAST,
              w.title COLLATE NOCASE ASC, CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END ASC"
        }
    }
}

fn load_books(conn: &Connection, slugs: &[String]) -> Result<Vec<RenderBook>> {
    Ok(load_books_bulk(conn, slugs)?
        .iter()
        .map(RenderBook::from_value)
        .collect())
}

fn related_books(conn: &Connection, book: &RenderBook) -> Result<Vec<RenderBook>> {
    let Some(publisher_slug) = book.publisher_slug.as_deref() else {
        return Ok(Vec::new());
    };
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM works w
         JOIN editions e ON e.work_id = w.id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1 AND w.is_book = 1
           AND (CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END) <> ?2
         GROUP BY w.id, w.slug
         ORDER BY random()
         LIMIT 8",
    )?;
    let slugs = statement
        .query_map(params![publisher_slug, book.slug], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    load_books(conn, &slugs)
}

fn publisher_summaries(conn: &Connection) -> Result<Vec<PublisherSummary>> {
    let mut statement = conn.prepare_cached(
        "SELECT p.name, p.slug, COUNT(DISTINCT e.work_id)
         FROM publishers p
         JOIN editions e ON e.publisher_id = p.id
         GROUP BY p.id, p.name, p.slug
         ORDER BY lower(p.name), p.slug",
    )?;
    let summaries = statement
        .query_map([], |row| {
            Ok(PublisherSummary {
                name: row.get(0)?,
                slug: row.get(1)?,
                editions_count: row.get(2)?,
                ..PublisherSummary::default()
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(summaries)
}

/// Publisher index summaries with one cached cover sample per press.
///
/// `publisher_summaries` stays cheap for navigation and API payloads; this
/// function is the HTML/export view that fills the press card artwork.
fn publisher_index(conn: &Connection) -> Result<Vec<PublisherSummary>> {
    let mut publishers = publisher_summaries(conn)?;
    let samples = publisher_samples(conn)?;
    for publisher in &mut publishers {
        publisher.sample = samples.get(&publisher.slug).cloned();
    }
    Ok(publishers)
}

fn publisher_samples(conn: &Connection) -> Result<HashMap<String, RenderBook>> {
    let mut statement = conn.prepare(
        "SELECT p.slug AS publisher_slug, w.id AS work_id, w.title AS title,
                CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS work_slug,
                MAX(e.published_on) AS latest
         FROM publishers p
         JOIN editions e ON e.publisher_id = p.id
         JOIN works w ON w.id = e.work_id
         WHERE w.is_book = 1
         GROUP BY p.id, w.id
         ORDER BY p.slug, latest DESC, w.title COLLATE NOCASE",
    )?;
    let mut candidates: HashMap<String, Vec<(Vec<u8>, String, String)>> = HashMap::new();
    let mapped = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    for row in mapped {
        let (publisher_slug, work_id, work_slug, title) = row?;
        let entry = candidates.entry(publisher_slug).or_default();
        if entry.len() < 5 {
            entry.push((work_id, work_slug, title));
        }
    }

    let candidate_ids = candidates
        .values()
        .flatten()
        .map(|(work_id, _, _)| work_id.clone())
        .collect::<Vec<_>>();
    let covers = hiraeth_store::covers::selected_covers_for_works(conn, &candidate_ids)?;
    let mut samples = HashMap::new();
    for (publisher_slug, works) in candidates {
        for (work_id, work_slug, title) in works {
            let Some(cover) = covers.get(&work_id) else {
                continue;
            };
            let value = json!({
                "slug": work_slug,
                "title": title,
                "cover": selected_cover_json(cover.clone()),
            });
            samples.insert(publisher_slug, RenderBook::from_value(&value));
            break;
        }
    }
    Ok(samples)
}

fn publisher_header(conn: &Connection, slug: &str) -> Result<Option<(String, i64)>> {
    conn.query_row(
        "SELECT p.name, COUNT(DISTINCT e.work_id)
         FROM publishers p
         JOIN editions e ON e.publisher_id = p.id
         WHERE p.slug = ?1
         GROUP BY p.id, p.name",
        params![slug],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn publisher_series(conn: &Connection, slug: &str) -> Result<Vec<SeriesSummary>> {
    let mut statement = conn.prepare_cached(
        "SELECT s.title, s.slug, COUNT(DISTINCT sm.work_id)
         FROM series s
         JOIN series_memberships sm ON sm.series_id = s.id
         JOIN works w ON w.id = sm.work_id
         JOIN editions e ON e.work_id = w.id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1
         GROUP BY s.id, s.title, s.slug
         ORDER BY COUNT(DISTINCT sm.work_id) DESC, s.title",
    )?;
    let mapped = statement.query_map(params![slug], |row| {
        Ok(SeriesSummary {
            title: row.get(0)?,
            slug: row.get(1)?,
            editions_count: row.get(2)?,
            ..SeriesSummary::default()
        })
    })?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn publisher_formats(conn: &Connection, slug: &str) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT e.format)
         FROM editions e
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1",
        params![slug],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn publisher_payload(conn: &Connection, slug: &str) -> Result<Option<PublisherPayload>> {
    let Some((name, editions_count)) = publisher_header(conn, slug)? else {
        return Ok(None);
    };
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM works w
         JOIN editions e ON e.work_id = w.id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1
         GROUP BY w.id, w.slug
         ORDER BY MAX(e.published_on) DESC, w.title COLLATE NOCASE
         LIMIT 24",
    )?;
    let mapped = statement.query_map(params![slug], |row| row.get::<_, String>(0))?;
    let slugs = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    let books = load_books(conn, &slugs)?;
    let sample = books.iter().find(|book| book.cover.is_some()).cloned();
    let publisher = PublisherSummary {
        name,
        slug: slug.to_string(),
        editions_count,
        sample,
        ..PublisherSummary::default()
    };
    let series = publisher_series(conn, slug)?;
    let formats = publisher_formats(conn, slug)?;
    let publishers = publisher_summaries(conn)?;
    let index = publishers.iter().position(|item| item.slug == slug);
    Ok(Some((publisher, books, series, formats, publishers, index)))
}

fn series_summaries(conn: &Connection) -> Result<Vec<SeriesSummary>> {
    let mut statement = conn.prepare_cached(
        "SELECT s.title, s.slug, p.name, p.slug,
                (SELECT COUNT(DISTINCT sm.work_id) FROM series_memberships sm
                  WHERE sm.series_id = s.id) AS editions_count
         FROM series s
         LEFT JOIN publishers p ON p.id = s.publisher_id
         WHERE EXISTS (SELECT 1 FROM series_memberships sm WHERE sm.series_id = s.id)
         ORDER BY lower(s.title), s.slug
         LIMIT 500",
    )?;
    let mapped = statement.query_map([], |row| {
        Ok(SeriesSummary {
            title: row.get(0)?,
            slug: row.get(1)?,
            publisher: row.get(2)?,
            publisher_slug: row.get(3)?,
            editions_count: row.get(4)?,
            ..SeriesSummary::default()
        })
    })?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn contributor_summaries(conn: &Connection, role: Option<&str>) -> Result<Vec<ContributorSummary>> {
    let role_filter = role.map_or(String::new(), |_| " AND ct.role = ?1".to_string());
    let sql = format!(
        "SELECT c.slug, c.display_name, COUNT(DISTINCT ct.work_id), group_concat(DISTINCT ct.role)
         FROM contributors c
         JOIN contributions ct ON ct.contributor_id = c.id
         WHERE c.display_name NOT IN ('Unknown contributor', 'Unknown author'){role_filter}
         GROUP BY c.id, c.display_name, c.slug
         ORDER BY lower(c.display_name), c.slug
         LIMIT 300"
    );
    let mut statement = conn.prepare(&sql)?;
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ContributorSummary> {
        let roles: Option<String> = row.get(3)?;
        let mut roles = roles
            .unwrap_or_default()
            .split(',')
            .filter(|role| !role.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        roles.sort();
        roles.dedup();
        Ok(ContributorSummary {
            slug: row.get(0)?,
            name: row.get(1)?,
            books_count: row.get(2)?,
            roles,
            books: Vec::new(),
        })
    };
    let summaries = match role {
        Some(role) => statement
            .query_map(params![role], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => statement
            .query_map([], map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(summaries)
}

fn sitemap_body(conn: &Connection, base_url: &str) -> Result<String> {
    let mut urls = vec![
        "/".to_string(),
        "/browse".to_string(),
        "/publishers".to_string(),
        "/series".to_string(),
        "/contributors".to_string(),
    ];
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN public_slug = '' THEN slug ELSE public_slug END AS slug
         FROM works WHERE is_book = 1 ORDER BY 1",
    )?;
    for slug in statement.query_map([], |row| row.get::<_, String>(0))? {
        urls.push(format!("/books/{}", slug?));
    }
    let mut statement = conn.prepare_cached("SELECT slug FROM publishers ORDER BY slug")?;
    for slug in statement.query_map([], |row| row.get::<_, String>(0))? {
        urls.push(format!("/publishers/{}", slug?));
    }
    let mut statement = conn.prepare_cached("SELECT slug FROM series ORDER BY slug")?;
    for slug in statement.query_map([], |row| row.get::<_, String>(0))? {
        urls.push(format!("/series/{}", slug?));
    }
    let mut statement = conn.prepare_cached(
        "SELECT slug FROM contributors
         WHERE display_name NOT IN ('Unknown contributor', 'Unknown author')
         ORDER BY slug",
    )?;
    for slug in statement.query_map([], |row| row.get::<_, String>(0))? {
        urls.push(format!("/contributors/{}", slug?));
    }
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for url in urls {
        body.push_str(&format!(
            "<url><loc>{}{}</loc></url>\n",
            base_url.trim_end_matches('/'),
            escape_html(&url)
        ));
    }
    body.push_str("</urlset>\n");
    Ok(body)
}

fn list_books(
    conn: &Connection,
    page: u32,
    page_size: u32,
    search: &str,
    sort: &str,
) -> Result<Value> {
    let offset = i64::from((page - 1) * page_size);
    let limit = i64::from(page_size);
    let pattern = like_contains(search);

    let (total, slugs) = if search.is_empty() {
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM works", [], |row| row.get(0))?;
        let mut statement = conn.prepare_cached(&format!(
            "SELECT CASE WHEN public_slug = '' THEN slug ELSE public_slug END AS slug
             FROM works ORDER BY {} LIMIT ?1 OFFSET ?2",
            order_by(sort)
        ))?;
        let mapped = statement.query_map(params![limit, offset], |row| row.get::<_, String>(0))?;
        (total, mapped.collect::<rusqlite::Result<Vec<_>>>()?)
    } else {
        let filter = "WHERE lower(title) LIKE ?1 ESCAPE '\\' OR lower(slug) LIKE ?1 ESCAPE '\\'";
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM works {filter}"),
            params![pattern],
            |row| row.get(0),
        )?;
        let mut statement = conn.prepare_cached(&format!(
            "SELECT CASE WHEN public_slug = '' THEN slug ELSE public_slug END AS slug FROM works {filter} ORDER BY {} LIMIT ?2 OFFSET ?3",
            order_by(sort)
        ))?;
        let mapped = statement.query_map(params![pattern, limit, offset], |row| {
            row.get::<_, String>(0)
        })?;
        (total, mapped.collect::<rusqlite::Result<Vec<_>>>()?)
    };

    let rows = load_books_bulk(conn, &slugs)?;
    let total_pages = ((total as u64).div_ceil(u64::from(page_size))).max(1);
    Ok(json!({
        "data": rows,
        "meta": {
            "page": page,
            "page_size": page_size,
            "total_count": total,
            "total_pages": total_pages,
        }
    }))
}

fn one_book(conn: &Connection, slug: &str) -> Result<Option<Value>> {
    load_book(conn, slug)
}

fn list_publishers(conn: &Connection, page: u32, page_size: u32) -> Result<Value> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT p.id)
         FROM publishers p
         JOIN editions e ON e.publisher_id = p.id",
        [],
        |row| row.get(0),
    )?;
    let offset = i64::from((page - 1) * page_size);
    let mut statement = conn.prepare_cached(
        "SELECT p.name, p.slug, COUNT(DISTINCT w.id)
         FROM publishers p
         JOIN editions e ON e.publisher_id = p.id
         JOIN works w ON w.id = e.work_id
         GROUP BY p.id, p.name, p.slug
         ORDER BY lower(p.name), p.slug
         LIMIT ?1 OFFSET ?2",
    )?;
    let mapped = statement.query_map(params![i64::from(page_size), offset], |row| {
        let name: String = row.get(0)?;
        let slug: String = row.get(1)?;
        let editions_count: i64 = row.get(2)?;
        Ok(json!({
            "id": slug,
            "name": name,
            "slug": slug,
            "description": Value::Null,
            "editions_count": editions_count,
            "cover_sample": Value::Null,
            "groupings": empty_groupings(),
            "editions": [],
        }))
    })?;
    let data = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "data": data,
        "meta": page_meta(page, page_size, total),
    }))
}

fn load_publisher_detail(conn: &Connection, slug: &str) -> Result<Option<bytes::Bytes>> {
    let Some((publisher_id, name, slug)) = conn
        .query_row(
            "SELECT id, name, slug FROM publishers WHERE slug = ?1",
            params![slug],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let editions_count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT w.id)
         FROM works w
         JOIN editions e ON e.work_id = w.id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1",
        params![&slug],
        |row| row.get(0),
    )?;
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM works w
         JOIN editions e ON e.work_id = w.id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1
         GROUP BY w.id, w.slug
         ORDER BY MAX(e.published_on) DESC, w.title COLLATE NOCASE",
    )?;
    let mapped = statement.query_map(params![&slug], |row| row.get::<_, String>(0))?;
    let slugs = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut formats_statement = conn.prepare_cached(
        "SELECT e.format, COUNT(*)
         FROM editions e
         JOIN publishers p ON p.id = e.publisher_id
         JOIN works w ON w.id = e.work_id
         WHERE p.slug = ?1
         GROUP BY e.format
         ORDER BY COUNT(*) DESC, e.format",
    )?;
    let formats = formats_statement
        .query_map(params![&slug], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?
        .map(|row| {
            let (format, count) = row?;
            Ok(json!({
                "label": format_label(format.as_deref()),
                "count": count,
                "slug": Value::Null,
            }))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut roles_statement = conn.prepare_cached(
        "SELECT ct.role, COUNT(DISTINCT ct.contributor_id)
         FROM contributions ct
         JOIN editions e ON e.id = ct.edition_id
         JOIN publishers p ON p.id = e.publisher_id
         JOIN works w ON w.id = e.work_id
         WHERE p.slug = ?1
         GROUP BY ct.role
         ORDER BY COUNT(DISTINCT ct.work_id) DESC, ct.role",
    )?;
    let roles = roles_statement
        .query_map(params![&slug], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .map(|row| {
            let (role, count) = row?;
            Ok(json!({"label": role, "count": count, "slug": Value::Null}))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let translation_count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT ct.work_id)
         FROM contributions ct
         JOIN editions e ON e.id = ct.edition_id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1 AND ct.role = 'translator'",
        params![&slug],
        |row| row.get(0),
    )?;

    let mut series_statement = conn.prepare_cached(
        "SELECT s.title, s.slug, COUNT(DISTINCT sm.work_id)
         FROM series s
         JOIN series_memberships sm ON sm.series_id = s.id
         JOIN works w ON w.id = sm.work_id
         JOIN editions e ON e.work_id = w.id
         JOIN publishers p ON p.id = e.publisher_id
         WHERE p.slug = ?1
         GROUP BY s.id, s.title, s.slug
         ORDER BY COUNT(DISTINCT sm.work_id) DESC, s.title",
    )?;
    let series = series_statement
        .query_map(params![&slug], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .map(|row| {
            let (title, series_slug, count) = row?;
            Ok(json!({"label": title, "count": count, "slug": series_slug}))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let header = json!({
        "id": uuid_text(&publisher_id),
        "name": name,
        "slug": slug,
        "description": Value::Null,
        "editions_count": editions_count,
        "cover_sample": Value::Null,
        "groupings": {
            "formats": formats,
            "languages": [],
            "original_languages": [],
            "series": series,
            "translations": [{"label": "translated works", "count": translation_count, "slug": Value::Null}],
            "contributor_roles": roles,
        },
    });
    let estimated = usize::try_from(editions_count)
        .unwrap_or(0)
        .saturating_mul(1024);
    let mut out = Vec::with_capacity(estimated);
    out.extend_from_slice(b"{\"data\":");
    out.extend_from_slice(&serde_json::to_vec(&header)?);
    out.pop();
    out.extend_from_slice(b",\"editions\":[");
    let mut first = true;
    for_each_book(conn, &slugs, |value| {
        if !first {
            out.push(b',');
        }
        first = false;
        serde_json::to_writer(&mut out, &value)?;
        Ok(())
    })?;
    out.extend_from_slice(b"]}}");
    Ok(Some(bytes::Bytes::from(out)))
}

fn list_series(conn: &Connection, page: u32, page_size: u32) -> Result<Value> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM series s
         WHERE EXISTS (SELECT 1 FROM series_memberships sm
                       WHERE sm.series_id = s.id)",
        [],
        |row| row.get(0),
    )?;
    let offset = i64::from((page - 1) * page_size);
    let mut statement = conn.prepare_cached(
        "SELECT s.id, s.title, s.slug, p.name, p.slug,
                (SELECT COUNT(DISTINCT sm.work_id) FROM series_memberships sm
                  WHERE sm.series_id = s.id) AS editions_count,
                (SELECT EXISTS(SELECT 1 FROM series_memberships sm
                  WHERE sm.series_id = s.id AND sm.position IS NULL)) AS unknown_order
         FROM series s
         LEFT JOIN publishers p ON p.id = s.publisher_id
         WHERE EXISTS (SELECT 1 FROM series_memberships sm
                       WHERE sm.series_id = s.id)
         ORDER BY lower(s.title), s.slug
         LIMIT ?1 OFFSET ?2",
    )?;
    let mapped = statement.query_map(params![i64::from(page_size), offset], |row| {
        let id: Vec<u8> = row.get(0)?;
        let title: String = row.get(1)?;
        let slug: String = row.get(2)?;
        let publisher: Option<String> = row.get(3)?;
        let publisher_slug: Option<String> = row.get(4)?;
        let editions_count: i64 = row.get(5)?;
        let unknown_order: i64 = row.get(6)?;
        Ok((
            json!({
                "id": uuid_text(&id),
                "title": title,
                "name": title.clone(),
                "slug": slug,
                "publisher": publisher,
                "publisher_slug": publisher_slug,
                "editions_count": editions_count,
                "unknown_order": unknown_order != 0,
                "editions": [],
                "memberships": [],
            }),
            id,
        ))
    })?;
    let rows = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut data = Vec::with_capacity(rows.len());
    for (mut value, id) in rows {
        let mut previews = Vec::new();
        for slug in preview_slugs(conn, &id, 4)? {
            if let Some(book) = load_book(conn, &slug)? {
                previews.push(book);
            }
        }
        value["preview_editions"] = Value::Array(previews);
        data.push(value);
    }
    Ok(json!({
        "data": data,
        "meta": page_meta(page, page_size, total),
    }))
}

fn preview_slugs(conn: &Connection, series_id: &[u8], limit: i64) -> Result<Vec<String>> {
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM series_memberships sm
         JOIN works w ON w.id = sm.work_id
         JOIN editions e ON e.work_id = w.id
         WHERE sm.series_id = ?1
         GROUP BY w.id, w.slug
         ORDER BY MAX(e.published_on) DESC, w.title COLLATE NOCASE
         LIMIT ?2",
    )?;
    let mapped = statement.query_map(params![series_id, limit], |row| row.get::<_, String>(0))?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn list_contributors(conn: &Connection, page: u32, page_size: u32) -> Result<Value> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (
             SELECT c.id FROM contributors c
             JOIN contributions ct ON ct.contributor_id = c.id
             WHERE c.display_name NOT IN ('Unknown contributor', 'Unknown author')
             GROUP BY c.id
         )",
        [],
        |row| row.get(0),
    )?;
    let offset = i64::from((page - 1) * page_size);
    let mut statement = conn.prepare_cached(
        "SELECT c.id, c.display_name, c.slug,
                group_concat(DISTINCT ct.role),
                COUNT(DISTINCT ct.work_id)
         FROM contributors c
         JOIN contributions ct ON ct.contributor_id = c.id
         WHERE c.display_name NOT IN ('Unknown contributor', 'Unknown author')
         GROUP BY c.id, c.display_name, c.slug
         ORDER BY lower(c.display_name), c.slug
         LIMIT ?1 OFFSET ?2",
    )?;
    let mapped = statement.query_map(params![i64::from(page_size), offset], |row| {
        let id: Vec<u8> = row.get(0)?;
        let display_name: String = row.get(1)?;
        let slug: String = row.get(2)?;
        let roles: Option<String> = row.get(3)?;
        let mut roles = roles
            .unwrap_or_default()
            .split(',')
            .map(str::to_string)
            .collect::<Vec<_>>();
        roles.sort();
        roles.dedup();
        let books_count: i64 = row.get(4)?;
        Ok(json!({
            "id": uuid_text(&id),
            "name": display_name,
            "display_name": display_name,
            "slug": slug,
            "roles": roles,
            "books_count": books_count,
            "books": [],
        }))
    })?;
    let data = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "data": data,
        "meta": page_meta(page, page_size, total),
    }))
}

fn load_series_detail(conn: &Connection, slug: &str) -> Result<Option<Value>> {
    let Some((id, title, series_slug, publisher, publisher_slug, editions_count, unknown_order)) =
        conn.query_row(
            "SELECT s.id, s.title, s.slug, p.name, p.slug,
                    (SELECT COUNT(DISTINCT sm.work_id) FROM series_memberships sm
                      WHERE sm.series_id = s.id),
                    (SELECT EXISTS(SELECT 1 FROM series_memberships sm
                      WHERE sm.series_id = s.id AND sm.position IS NULL))
             FROM series s
             LEFT JOIN publishers p ON p.id = s.publisher_id
             WHERE s.slug = ?1",
            params![slug],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM series_memberships sm
         JOIN works w ON w.id = sm.work_id
         JOIN editions e ON e.work_id = w.id
         WHERE sm.series_id = ?1
         GROUP BY w.id, w.slug
         ORDER BY MAX(e.published_on) DESC, w.title COLLATE NOCASE",
    )?;
    let mapped = statement.query_map(params![&id], |row| row.get::<_, String>(0))?;
    let slugs = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    let editions = load_books_bulk(conn, &slugs)?;
    Ok(Some(json!({
        "id": uuid_text(&id),
        "title": title,
        "name": title.clone(),
        "slug": series_slug,
        "publisher": publisher,
        "publisher_slug": publisher_slug,
        "editions_count": editions_count,
        "unknown_order": unknown_order != 0,
        "editions": editions,
        "memberships": [],
        "preview_editions": [],
    })))
}

fn load_contributor_detail(conn: &Connection, slug: &str) -> Result<Option<Value>> {
    let Some((id, display_name, contributor_slug)) = conn
        .query_row(
            "SELECT id, display_name, slug FROM contributors WHERE slug = ?1",
            params![slug],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut roles_statement = conn.prepare_cached(
        "SELECT DISTINCT ct.role FROM contributions ct
         WHERE ct.contributor_id = ?1",
    )?;
    let roles = roles_statement
        .query_map(params![&id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut roles = roles;
    roles.sort();
    let mut books_statement = conn.prepare_cached(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM contributions ct
         JOIN works w ON w.id = ct.work_id
         JOIN editions e ON e.work_id = w.id
         WHERE ct.contributor_id = ?1
         GROUP BY w.id, w.slug
         ORDER BY MAX(e.published_on) DESC, w.title COLLATE NOCASE",
    )?;
    let mapped = books_statement.query_map(params![&id], |row| row.get::<_, String>(0))?;
    let slugs = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    let books = load_books_bulk(conn, &slugs)?;
    let books_count = books.len();
    Ok(Some(json!({
        "id": uuid_text(&id),
        "name": display_name.clone(),
        "display_name": display_name,
        "slug": contributor_slug,
        "roles": roles,
        "books_count": books_count,
        "books": books,
    })))
}

fn load_edition(conn: &Connection, slug: &str) -> Result<Option<Value>> {
    let Some((
        edition_id,
        work_id,
        edition_slug,
        edition_title,
        edition_subtitle,
        format,
        language_code,
        published_on,
        page_count,
        height_mm,
        width_mm,
        depth_mm,
        review_links_json,
        missing_fields_json,
        publisher,
        publisher_slug,
    )) = conn
        .query_row(
            "SELECT e.id, e.work_id, e.slug, e.title, e.subtitle, e.format,
                    e.language_code, e.published_on,
                    e.page_count, e.height_mm, e.width_mm, e.depth_mm,
                    e.review_links_json, e.missing_fields_json, p.name, p.slug
             FROM editions e
             JOIN publishers p ON p.id = e.publisher_id
             WHERE e.slug = ?1",
            params![slug],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, String>(14)?,
                    row.get::<_, String>(15)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };

    let Some(work) = conn
        .query_row(
            "SELECT id, slug, public_slug, title, subtitle, original_title, original_language_code,
                    description_hash, storefront_url, subjects_json, editorial_praise_json, is_book
             FROM works WHERE id = ?1",
            params![&work_id],
            |row| {
                Ok(WorkRow {
                    id: row.get(0)?,
                    slug: row.get(1)?,
                    public_slug: row.get(2)?,
                    is_book: row.get::<_, i64>(11)? != 0,
                    title: row.get(3)?,
                    subtitle: row.get(4)?,
                    original_title: row.get(5)?,
                    original_language_code: row.get(6)?,
                    description_hash: row.get(7)?,
                    storefront_url: row.get(8)?,
                    subjects_json: row.get(9)?,
                    praise_json: row.get(10)?,
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };

    let identifiers = load_identifiers(conn, &edition_id)?;
    let source = load_source(conn, &edition_id)?;
    let work_contributors = load_work_contributors(conn, &work.id)?;
    let (series_slug, series_titles) = load_series(conn, &work.id)?;
    let description = load_description(conn, work.description_hash.as_deref())?;
    let subjects = parse_array(&work.subjects_json);
    let praise = parse_array(&work.praise_json);
    let review_links: Value =
        serde_json::from_str(&review_links_json).unwrap_or_else(|_| json!([]));
    let missing_fields: Value =
        serde_json::from_str(&missing_fields_json).unwrap_or_else(|_| json!({}));

    let mut names = Vec::new();
    for contributor in &work_contributors {
        if !names.contains(&contributor.name) {
            names.push(contributor.name.clone());
        }
    }
    let author = if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    };
    let authors = work_contributors
        .iter()
        .filter(|c| c.role == "author")
        .map(contributor_json)
        .collect::<Vec<_>>();
    let translators = work_contributors
        .iter()
        .filter(|c| c.role == "translator")
        .map(contributor_json)
        .collect::<Vec<_>>();
    let mut by_role = serde_json::Map::new();
    for contributor in &work_contributors {
        by_role
            .entry(contributor.role.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("array")
            .push(contributor_json(contributor));
    }
    let dimensions = if height_mm.is_none() && width_mm.is_none() && depth_mm.is_none() {
        Value::Null
    } else {
        json!({
            "height_mm": height_mm,
            "width_mm": width_mm,
            "depth_mm": depth_mm,
        })
    };
    let isbn = identifiers.first().cloned();
    let published_on = published_on.and_then(format_epoch_days);
    let year = published_on
        .as_deref()
        .and_then(|value| value.get(..4))
        .and_then(|value| value.parse::<i64>().ok());
    let source_uri = source.as_ref().map(|source| source.source_uri.clone());

    Ok(Some(json!({
        "id": uuid_text(&edition_id),
        "work_id": uuid_text(&work_id),
        "slug": edition_slug,
        "title": edition_title,
        "subtitle": edition_subtitle,
        "format": format,
        "published_on": published_on,
        "year": year,
        "publisher": publisher,
        "publisher_slug": publisher_slug,
        "author": author,
        "isbn": isbn,
        "series_slug": series_slug,
        "cover": Value::Null,
        "description": description,
        "storefront_url": work.storefront_url,
        "original_title": work.original_title,
        "original_language_code": work.original_language_code,
        "language_code": language_code,
        "page_count": page_count,
        "dimensions": dimensions,
        "source": source.as_ref().map(source_json),
        "source_uri": source_uri,
        "authors": authors,
        "translators": translators,
        "contributors_by_role": Value::Object(by_role),
        "contributor_names": names,
        "identifiers": identifiers,
        "series_titles": series_titles,
        "subjects": subjects,
        "praise": praise,
        "review_links": review_links,
        "missing_fields": missing_fields,
    })))
}

pub fn export_index(db_path: &FsPath, out: &FsPath, base_url: &str) -> Result<Value> {
    let started = Instant::now();
    let conn = Connection::open(db_path)
        .with_context(|| format!("open SQLite database {}", db_path.display()))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    let mut statement = conn.prepare("SELECT CASE WHEN public_slug = '' THEN slug ELSE public_slug END AS slug FROM works WHERE is_book = 1 ORDER BY 1")?;
    let slugs = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut books = Vec::with_capacity(slugs.len());
    let mut authors = Vec::new();
    let mut publishers = Vec::new();
    let mut series_values = Vec::new();
    let mut format_values = Vec::new();
    let mut author_index = HashMap::new();
    let mut publisher_index = HashMap::new();
    let mut series_index = HashMap::new();
    let mut format_index = HashMap::new();
    for slug in &slugs {
        let Some(book) = load_book(&conn, slug)? else {
            continue;
        };
        let author = intern(
            &mut authors,
            &mut author_index,
            book["author"].as_str().unwrap_or(""),
        );
        let publisher = intern(
            &mut publishers,
            &mut publisher_index,
            book["publisher"].as_str().unwrap_or(""),
        );
        let series = book["series_titles"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str())
                    .map(|value| intern(&mut series_values, &mut series_index, value))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let formats = book["formats"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|format| format["format_label"].as_str())
                    .map(|value| intern(&mut format_values, &mut format_index, value))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        books.push(json!([
            book["slug"],
            book["title"],
            author,
            publisher,
            book["year"],
            book["isbn"],
            series,
            formats,
            book["cover"]["public_url"],
        ]));
    }

    std::fs::create_dir_all(out)?;
    let catalog = serde_json::to_vec(&json!({
        "authors": authors,
        "publishers": publishers,
        "series": series_values,
        "formats": format_values,
        "books": books,
    }))?;
    std::fs::write(out.join("catalog.json"), &catalog)?;

    let base = base_url.trim_end_matches('/');
    let mut sitemap = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for path in [
        "/",
        "/browse",
        "/publishers",
        "/series",
        "/contributors",
        "/shelf",
        "/search",
    ] {
        sitemap.push_str(&format!("<url><loc>{base}{path}</loc></url>\n"));
    }
    for book in &books {
        if let Some(slug) = book[0].as_str() {
            sitemap.push_str(&format!("<url><loc>{base}/books/{slug}</loc></url>\n"));
        }
    }
    sitemap.push_str("</urlset>\n");
    std::fs::write(out.join("sitemap.xml"), sitemap.as_bytes())?;

    let manifest = json!({
        "files": [
            manifest_entry("catalog.json", &catalog)?,
            manifest_entry("sitemap.xml", sitemap.as_bytes())?,
        ]
    });
    std::fs::write(
        out.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;

    Ok(json!({
        "books": books.len(),
        "catalog_bytes": catalog.len(),
        "sitemap_bytes": sitemap.len(),
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

/// Destination for rendered site files.
///
/// The edge publisher streams pages straight into a release, so an export no
/// longer has to exist on disk: a disk tree puts the whole export (~126 MB) in
/// the container's page cache, which is memory Railway charges to the service.
pub trait SiteSink {
    fn put(&mut self, path: &str, bytes: &[u8]) -> Result<()>;
}

/// Writes a rendered tree to disk: QA exports and the dynamic static-first mode.
pub struct DiskSink<'a> {
    root: &'a FsPath,
}

impl<'a> DiskSink<'a> {
    pub fn new(root: &'a FsPath) -> Self {
        Self { root }
    }
}

impl SiteSink for DiskSink<'_> {
    fn put(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        let target = self.root.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, bytes)?;
        Ok(())
    }
}

pub fn export_site(db_path: &FsPath, out: &FsPath, base_url: &str) -> Result<Value> {
    if out.exists() {
        std::fs::remove_dir_all(out)
            .with_context(|| format!("clear previous export {}", out.display()))?;
    }
    std::fs::create_dir_all(out)?;
    let mut sink = DiskSink::new(out);
    let mut summary = export_site_into(db_path, base_url, &mut sink)?;
    let mut files = Vec::new();
    collect_files(out, out, &mut files)?;
    let manifest_files = files.len();
    std::fs::write(
        out.join("site-manifest.json"),
        serde_json::to_vec_pretty(&json!({ "files": files }))?,
    )?;
    // The tree is complete and clean now; drop its pages from the file cache.
    release_export_cache(out);
    if let Some(summary) = summary.as_object_mut() {
        summary.insert("manifest_files".to_string(), json!(manifest_files));
    }
    Ok(summary)
}

/// Render the whole catalogue into `sink`, without a staging tree.
pub fn export_site_into(db_path: &FsPath, base_url: &str, out: &mut dyn SiteSink) -> Result<Value> {
    let started = Instant::now();
    let conn = Connection::open(db_path)
        .with_context(|| format!("open SQLite database {}", db_path.display()))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;

    write_asset(
        out,
        &layout::asset_path("/assets/css/app.css"),
        minified_css().as_bytes(),
    )?;
    for (path, source) in [
        (
            "assets/js/hiraeth.js",
            include_str!("../../../../assets/js/hiraeth.js"),
        ),
        (
            "assets/js/chrome.js",
            include_str!("../../../../assets/js/chrome.js"),
        ),
        (
            "assets/js/search.js",
            include_str!("../../../../assets/js/search.js"),
        ),
        (
            "assets/js/shelf.js",
            include_str!("../../../../assets/js/shelf.js"),
        ),
        (
            "assets/js/related.js",
            include_str!("../../../../assets/js/related.js"),
        ),
        (
            "assets/js/catalog-static.js",
            include_str!("../../../../assets/static/catalog.js"),
        ),
    ] {
        write_asset(
            out,
            &layout::asset_path(&format!("/{path}")),
            source.as_bytes(),
        )?;
    }
    for asset in ["fonts", "images"] {
        emit_tree(out, asset, &PathBuf::from("priv/static").join(asset))?;
    }
    let favicon = PathBuf::from("priv/static/favicon.ico");
    if favicon.is_file() {
        out.put("favicon.ico", &std::fs::read(&favicon)?)?;
    }

    let corpus = load_export_corpus(&conn)?;
    let contributor_slugs = named_contributor_slugs(&conn)?;
    let mut pages = 0usize;
    let mut html_bytes = 0usize;

    let (spotlight, upcoming, recent, presses, counts) = home_payload(&conn)?;
    html_bytes += write_export_page(
        out,
        "/",
        layout::Doc::new(
            "Independent literary presses",
            "A catalogue of books from independent literary presses.",
            views::home(spotlight.as_ref(), upcoming, &recent, &presses, counts),
        ),
    )?;
    pages += 1;

    let filters = BrowseFilters::default();
    let (browse_books, browse_links) = query_books(&conn, &filters, 1)?;
    let publishers = publisher_index(&conn)?;
    let series = series_summaries(&conn)?;
    html_bytes += write_export_page(
        out,
        "/browse",
        layout::Doc::new(
            "Books",
            "Browse books from independent literary presses.",
            format!(
                "{}<script defer src=\"{}\"></script>",
                views::browse(&browse_books, browse_links, &filters, &publishers, &series),
                layout::asset_url("/assets/js/catalog-static.js")
            ),
        ),
    )?;
    pages += 1;

    let (search_books, search_links) = query_books(&conn, &filters, 1)?;
    html_bytes += write_export_page(
        out,
        "/search",
        layout::Doc::new(
            "Search",
            "Search the Hiraeth catalogue by title, author, press, or ISBN.",
            format!(
                "{}<script defer src=\"{}\"></script>",
                views::search("", &search_books, search_links),
                layout::asset_url("/assets/js/catalog-static.js")
            ),
        ),
    )?;
    pages += 1;

    let mut starters = spotlight.into_iter().collect::<Vec<_>>();
    starters.extend(recent);
    starters.truncate(3);
    html_bytes += write_export_page(
        out,
        "/shelf",
        layout::Doc::new(
            "Shelf",
            "A browser-local reading list of catalogue books.",
            views::shelf(&starters, counts.books),
        ),
    )?;
    pages += 1;

    html_bytes += write_export_page(
        out,
        "/publishers",
        layout::Doc::new(
            "Publishers",
            "The independent literary presses in the Hiraeth catalogue.",
            views::publishers(&publishers),
        ),
    )?;
    pages += 1;
    for publisher in &publishers {
        let book_indices = corpus
            .publisher_books
            .get(&publisher.slug)
            .cloned()
            .unwrap_or_default();
        let books: Vec<RenderBook> = book_indices
            .iter()
            .map(|&index| corpus.books[index].clone())
            .collect();
        let mut detail = publisher.clone();
        detail.sample = books.first().and_then(|book| {
            book.cover.as_ref().map(|cover| RenderBook {
                slug: format!("press-sample-{}", publisher.slug),
                title: book.title.clone(),
                cover: Some(cover.clone()),
                ..RenderBook::default()
            })
        });
        let publisher_series = corpus
            .publisher_series
            .get(&publisher.slug)
            .cloned()
            .unwrap_or_default();
        let formats = corpus
            .publisher_formats
            .get(&publisher.slug)
            .copied()
            .unwrap_or(0);
        let index = publishers
            .iter()
            .position(|item| item.slug == publisher.slug);
        html_bytes += write_export_page(
            out,
            &format!("/publishers/{}", publisher.slug),
            layout::Doc::new(
                &detail.name,
                "Books published by the press.",
                views::publisher(&PublisherPage {
                    publisher: &detail,
                    books: &books,
                    series: &publisher_series,
                    formats,
                    publishers: &publishers,
                    index,
                }),
            ),
        )?;
        pages += 1;
    }

    html_bytes += write_export_page(
        out,
        "/series",
        layout::Doc::new(
            "Collections",
            "Series and collections from independent literary presses.",
            views::series_index(&series),
        ),
    )?;
    pages += 1;
    for collection in &series {
        let books: Vec<RenderBook> = corpus
            .series_books
            .get(&collection.slug)
            .map(|indices| {
                indices
                    .iter()
                    .map(|&index| corpus.books[index].clone())
                    .collect()
            })
            .unwrap_or_default();
        html_bytes += write_export_page(
            out,
            &format!("/series/{}", collection.slug),
            layout::Doc::new(
                &collection.title,
                "A collection from the Hiraeth catalogue.",
                views::series_show(Some(collection), &books),
            ),
        )?;
        pages += 1;
    }

    let contributors = contributor_summaries(&conn, None)?;
    html_bytes += write_export_page(
        out,
        "/contributors",
        layout::Doc::new(
            "Contributors",
            "The authors and translators in the Hiraeth catalogue.",
            views::contributors(&contributors, None),
        ),
    )?;
    pages += 1;
    for (role, title, description) in [
        ("author", "Authors", "The authors in the Hiraeth catalogue."),
        (
            "translator",
            "Translators",
            "The translators in the Hiraeth catalogue.",
        ),
    ] {
        let scoped = contributor_summaries(&conn, Some(role))?;
        html_bytes += write_export_page(
            out,
            &format!("/contributors?role={role}"),
            layout::Doc::new(title, description, views::contributors(&scoped, Some(role))),
        )?;
        pages += 1;
    }
    // Contributor detail pages stay on the dynamic origin; the sitemap still
    // lists them through `contributor_slugs`.

    for &index in &corpus.book_order {
        let book_model = &corpus.books[index];
        let related: Vec<RenderBook> = corpus.related[index]
            .iter()
            .map(|&related_index| corpus.books[related_index].clone())
            .collect();
        let description = book_model
            .description_excerpt(160)
            .unwrap_or_else(|| "A book record from the Hiraeth catalogue.".to_string());
        html_bytes += write_export_page(
            out,
            &format!("/books/{}", book_model.slug),
            layout::Doc::new(
                &book_model.title,
                description,
                views::book(Some(book_model), &related),
            ),
        )?;
        pages += 1;
    }

    let not_found = layout::page(
        layout::Doc::new(
            "Not found",
            "No page matches that address.",
            layout::not_found_body("Not found", "No page matches that address."),
        )
        .noindex(),
    );
    out.put("404/index.html", not_found.as_bytes())?;
    out.put("404.html", not_found.as_bytes())?;
    html_bytes += not_found.len();
    pages += 1;

    write_export_index(out, &corpus)?;
    write_export_sitemap(
        out,
        base_url,
        &corpus.book_slugs,
        &publishers,
        &series,
        &contributor_slugs,
    )?;
    out.put(
        "robots.txt",
        format!(
            "User-agent: *\nAllow: /\nDisallow: /ops\nDisallow: /admin\n\nSitemap: {}/sitemap.xml\n",
            base_url.trim_end_matches('/')
        )
        .as_bytes(),
    )?;
    write_redirects(out, &corpus.book_slugs)?;

    Ok(json!({
        "pages": pages,
        "html_bytes": html_bytes,
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

/// Drop the page cache of a freshly written export.
///
/// Railway's memory metric is the container's cgroup usage, so the ~100 MB a
/// static export writes to the volume would otherwise stay charged to the
/// service until the kernel reclaims it. `syncfs` flushes the files (DONTNEED
/// only drops clean pages), then `POSIX_FADV_DONTNEED` releases them; later
/// static reads fault pages back in on demand.
pub fn release_export_cache(root: &FsPath) {
    let Ok(dir) = std::fs::File::open(root) else {
        return;
    };
    #[cfg(target_os = "linux")]
    unsafe {
        libc::syncfs(dir.as_raw_fd());
    }
    release_dir_cache(root);
}

/// Drop the page cache of the whole tree (the periodic sweeper's pass).
pub fn release_tree_cache(root: &FsPath) {
    release_dir_cache(root);
}

fn release_dir_cache(dir: &FsPath) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            release_dir_cache(&entry.path());
        } else if kind.is_file()
            && let Ok(file) = std::fs::File::open(entry.path())
        {
            release_file_cache(file.as_raw_fd());
        }
    }
}

struct ExportCorpus {
    books: Vec<RenderBook>,
    book_slugs: Vec<String>,
    book_order: Vec<usize>,
    related: Vec<Vec<usize>>,
    publisher_books: HashMap<String, Vec<usize>>,
    publisher_series: HashMap<String, Vec<SeriesSummary>>,
    publisher_formats: HashMap<String, usize>,
    series_books: HashMap<String, Vec<usize>>,
}

fn load_export_corpus(conn: &Connection) -> Result<ExportCorpus> {
    let mut works: Vec<WorkRow> = Vec::new();
    let mut work_index: HashMap<Vec<u8>, usize> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT id, slug, public_slug, is_book, title, subtitle, original_title,
                    original_language_code, description_hash, storefront_url,
                    subjects_json, editorial_praise_json
             FROM works
             ORDER BY CASE WHEN public_slug = '' THEN slug ELSE public_slug END",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok(WorkRow {
                id: row.get(0)?,
                slug: row.get(1)?,
                public_slug: row.get(2)?,
                is_book: row.get::<_, i64>(3)? != 0,
                title: row.get(4)?,
                subtitle: row.get(5)?,
                original_title: row.get(6)?,
                original_language_code: row.get(7)?,
                description_hash: row.get(8)?,
                storefront_url: row.get(9)?,
                subjects_json: row.get(10)?,
                praise_json: row.get(11)?,
            })
        })?;
        for row in mapped {
            let work = row?;
            work_index.insert(work.id.clone(), works.len());
            works.push(work);
        }
    }

    let mut editions_by_work: HashMap<Vec<u8>, Vec<EditionRow>> = HashMap::new();
    let mut publisher_latest: HashMap<String, HashMap<usize, Option<i64>>> = HashMap::new();
    let mut publisher_formats: HashMap<String, HashSet<Option<String>>> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT e.work_id, e.id, e.slug, e.title, e.subtitle, e.format,
                    e.language_code, e.published_on,
                    e.page_count, e.height_mm, e.width_mm, e.depth_mm,
                    p.name, p.slug, e.review_links_json, e.missing_fields_json
             FROM editions e
             JOIN publishers p ON p.id = e.publisher_id",
        )?;
        let mapped = statement.query_map([], |row| {
            let work_id: Vec<u8> = row.get(0)?;
            let edition = EditionRow {
                id: row.get(1)?,
                slug: row.get(2)?,
                title: row.get(3)?,
                subtitle: row.get(4)?,
                format: row.get(5)?,
                language_code: row.get(6)?,
                published_on: row.get(7)?,
                page_count: row.get(8)?,
                height_mm: row.get(9)?,
                width_mm: row.get(10)?,
                depth_mm: row.get(11)?,
                publisher: row.get(12)?,
                publisher_slug: row.get(13)?,
                identifiers: Vec::new(),
                source: None,
                review_links: serde_json::from_str(&row.get::<_, String>(14)?)
                    .unwrap_or_else(|_| json!([])),
                missing_fields: serde_json::from_str(&row.get::<_, String>(15)?)
                    .unwrap_or_else(|_| json!({})),
            };
            Ok((work_id, edition))
        })?;
        for row in mapped {
            let (work_id, edition) = row?;
            let Some(&index) = work_index.get(&work_id) else {
                continue;
            };
            let publisher_slug = edition.publisher_slug.clone();
            let latest = publisher_latest
                .entry(publisher_slug.clone())
                .or_default()
                .entry(index)
                .or_insert(None);
            *latest = (*latest).max(edition.published_on);
            publisher_formats
                .entry(publisher_slug)
                .or_default()
                .insert(edition.format.clone());
            editions_by_work.entry(work_id).or_default().push(edition);
        }
    }

    let mut identifiers_by_edition: HashMap<Vec<u8>, Vec<String>> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT edition_id, value FROM identifiers
             WHERE identifier_type = 'isbn_13'
             ORDER BY edition_id, value",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in mapped {
            let (edition_id, value) = row?;
            identifiers_by_edition
                .entry(edition_id)
                .or_default()
                .push(value);
        }
    }

    let mut sources_by_edition: HashMap<Vec<u8>, SourceRow> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT edition_id, provider, source_type, source_uri, source_identity,
                    license_note, imported_at
             FROM source_records
             WHERE edition_id IS NOT NULL
             ORDER BY edition_id, imported_at",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                SourceRow {
                    provider: row.get(1)?,
                    source_type: row.get(2)?,
                    source_uri: row.get(3)?,
                    source_identity: row.get(4)?,
                    license_note: row.get(5)?,
                    imported_at: row.get(6)?,
                },
            ))
        })?;
        for row in mapped {
            let (edition_id, source) = row?;
            sources_by_edition.entry(edition_id).or_insert(source);
        }
    }

    let mut contributions_by_work: HashMap<Vec<u8>, Vec<ContributorRow>> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT ct.work_id, c.id, c.display_name, c.slug, ct.role, ct.position
             FROM contributions ct
             JOIN contributors c ON c.id = ct.contributor_id
             ORDER BY ct.work_id, ct.position, ct.role, c.id",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                ContributorRow {
                    id: row.get(1)?,
                    name: row.get(2)?,
                    slug: row.get(3)?,
                    role: row.get(4)?,
                    position: row.get(5)?,
                },
            ))
        })?;
        for row in mapped {
            let (work_id, contributor) = row?;
            contributions_by_work
                .entry(work_id)
                .or_default()
                .push(contributor);
        }
    }

    let mut covers_by_work = hiraeth_store::covers::selected_covers_for_all_works(conn)?;

    let mut work_series: Vec<Vec<(String, String)>> = vec![Vec::new(); works.len()];
    let mut series_members: HashMap<String, Vec<usize>> = HashMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT sm.work_id, s.slug, s.title
             FROM series_memberships sm
             JOIN series s ON s.id = sm.series_id
             ORDER BY sm.work_id, lower(s.title), s.slug",
        )?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in mapped {
            let (work_id, series_slug, series_title) = row?;
            let Some(&index) = work_index.get(&work_id) else {
                continue;
            };
            work_series[index].push((series_slug.clone(), series_title));
            series_members.entry(series_slug).or_default().push(index);
        }
    }
    drop(work_index);

    let mut texts: HashMap<Vec<u8>, String> = HashMap::new();
    {
        let mut statement = conn.prepare("SELECT hash, body_zstd FROM texts")?;
        let mapped = statement.query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in mapped {
            let (hash, compressed) = row?;
            let bytes = zstd::decode_all(compressed.as_slice())?;
            texts.insert(hash, String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    let mut books: Vec<RenderBook> = Vec::with_capacity(works.len());
    let mut work_to_book: Vec<Option<usize>> = vec![None; works.len()];
    let mut book_is_book: Vec<bool> = Vec::with_capacity(works.len());
    let mut book_latest: Vec<Option<i64>> = Vec::with_capacity(works.len());
    let mut by_slug: HashMap<String, usize> = HashMap::new();
    for (index, work) in works.iter().enumerate() {
        let Some(mut editions) = editions_by_work.remove(&work.id) else {
            continue;
        };
        if editions.is_empty() {
            continue;
        }
        editions.sort_by(|a, b| {
            (
                format_rank(a.format.as_deref()),
                date_order(a.published_on),
                a.slug.clone(),
            )
                .cmp(&(
                    format_rank(b.format.as_deref()),
                    date_order(b.published_on),
                    b.slug.clone(),
                ))
        });
        for edition in &mut editions {
            if let Some(identifiers) = identifiers_by_edition.remove(&edition.id) {
                edition.identifiers = identifiers;
            }
            if let Some(source) = sources_by_edition.remove(&edition.id) {
                edition.source = Some(source);
            }
        }
        let contributors = contributions_by_work
            .remove(&work.id)
            .map(dedupe_work_contributors)
            .unwrap_or_default();
        let cover = covers_by_work.remove(&work.id).map(selected_cover_json);
        let latest = editions
            .iter()
            .filter_map(|edition| edition.published_on)
            .max();
        let (series_slug, series_titles) = match work_series[index].first() {
            Some((slug, title)) => (
                Some(slug.clone()),
                std::iter::once(title.clone())
                    .chain(
                        work_series[index]
                            .iter()
                            .skip(1)
                            .map(|(_, title)| title.clone()),
                    )
                    .collect(),
            ),
            None => (None, Vec::new()),
        };
        let description = work
            .description_hash
            .as_ref()
            .and_then(|hash| texts.get(hash))
            .cloned();
        let value = build_book_value(
            work,
            &editions,
            &contributors,
            series_slug,
            series_titles,
            description,
            cover,
        );
        let book = RenderBook::from_value(&value);
        work_to_book[index] = Some(books.len());
        by_slug.insert(book.slug.clone(), books.len());
        books.push(book);
        book_is_book.push(work.is_book);
        book_latest.push(latest);
    }
    drop(texts);

    let book_slugs = public_book_slugs(conn)?;
    let mut book_order = Vec::with_capacity(book_slugs.len());
    for slug in &book_slugs {
        if let Some(&index) = by_slug.get(slug) {
            book_order.push(index);
        }
    }
    drop(by_slug);

    let title_keys: Vec<String> = books.iter().map(|book| ascii_lower(&book.title)).collect();
    let mut publisher_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, book) in books.iter().enumerate() {
        if !book_is_book[index] {
            continue;
        }
        if let Some(slug) = book.publisher_slug.as_ref() {
            publisher_groups
                .entry(slug.clone())
                .or_default()
                .push(index);
        }
    }
    let mut related: Vec<Vec<usize>> = vec![Vec::new(); books.len()];
    for mut group in publisher_groups.into_values() {
        group.sort_by(|&a, &b| {
            book_latest[b]
                .cmp(&book_latest[a])
                .then_with(|| title_keys[a].cmp(&title_keys[b]))
                .then_with(|| books[a].slug.cmp(&books[b].slug))
        });
        for &index in &group {
            related[index] = stable_related_pool(&group, index, &books);
        }
    }

    // `publisher_latest` is keyed by work index; `books` skips works without
    // editions, so remap before indexing.
    let mut publisher_books: HashMap<String, Vec<usize>> = HashMap::new();
    for (slug, members) in publisher_latest {
        let mut members_by_book: HashMap<usize, Option<i64>> = HashMap::new();
        for (work_index, latest) in members {
            if let Some(Some(book_index)) = work_to_book.get(work_index) {
                members_by_book.insert(*book_index, latest);
            }
        }
        let members = members_by_book;
        let mut indices: Vec<usize> = members.keys().copied().collect();
        indices.sort_by(|&a, &b| {
            members[&b]
                .cmp(&members[&a])
                .then_with(|| title_keys[a].cmp(&title_keys[b]))
                .then_with(|| books[a].slug.cmp(&books[b].slug))
        });
        publisher_books.insert(slug, indices);
    }
    let publisher_formats: HashMap<String, usize> = publisher_formats
        .into_iter()
        .map(|(slug, formats)| (slug, formats.len()))
        .collect();

    let mut publisher_series: HashMap<String, Vec<SeriesSummary>> = HashMap::new();
    for (slug, indices) in &publisher_books {
        let mut counts: HashMap<String, (String, i64)> = HashMap::new();
        for &index in indices {
            for (series_slug, series_title) in &work_series[index] {
                let entry = counts
                    .entry(series_slug.clone())
                    .or_insert_with(|| (series_title.clone(), 0));
                entry.1 += 1;
            }
        }
        let mut list: Vec<SeriesSummary> = counts
            .into_iter()
            .map(|(slug, (title, editions_count))| SeriesSummary {
                slug,
                title,
                editions_count,
                ..SeriesSummary::default()
            })
            .collect();
        list.sort_by(|a, b| {
            b.editions_count
                .cmp(&a.editions_count)
                .then_with(|| a.title.cmp(&b.title))
        });
        publisher_series.insert(slug.clone(), list);
    }

    let mut series_books: HashMap<String, Vec<usize>> = HashMap::new();
    for (slug, mut indices) in series_members {
        indices.sort_by(|&a, &b| {
            book_latest[b]
                .cmp(&book_latest[a])
                .then_with(|| title_keys[a].cmp(&title_keys[b]))
                .then_with(|| books[a].slug.cmp(&books[b].slug))
        });
        series_books.insert(slug, indices);
    }

    Ok(ExportCorpus {
        books,
        book_slugs,
        book_order,
        related,
        publisher_books,
        publisher_series,
        publisher_formats,
        series_books,
    })
}

/// Deterministic 12-book pool for a work's "More from this press" tray.
///
/// A stable pool keeps consecutive exports byte-identical so `publish-r2` only
/// uploads changed pages; `assets/js/related.js` shuffles the pool per visit.
fn stable_related_pool(group: &[usize], index: usize, books: &[RenderBook]) -> Vec<usize> {
    let mut pool = Vec::with_capacity(8);
    if group.len() <= 1 {
        return pool;
    }
    let mut seen = HashSet::new();
    let mut seed = stable_hash(books[index].slug.as_bytes());
    let attempts = group.len().saturating_mul(4).max(64);
    for _ in 0..attempts {
        seed = splitmix64(seed);
        let candidate = group[(seed % group.len() as u64) as usize];
        if candidate == index || !seen.insert(candidate) {
            continue;
        }
        pool.push(candidate);
        if pool.len() >= 8 {
            break;
        }
    }
    for &candidate in group {
        if pool.len() >= 8 {
            break;
        }
        if candidate != index && seen.insert(candidate) {
            pool.push(candidate);
        }
    }
    pool
}

fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn ascii_lower(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_uppercase() {
                ch.to_ascii_lowercase()
            } else {
                ch
            }
        })
        .collect()
}

fn build_book_value(
    work: &WorkRow,
    editions: &[EditionRow],
    work_contributors: &[ContributorRow],
    series_slug: Option<String>,
    series_titles: Vec<String>,
    description: Option<String>,
    cover: Option<Value>,
) -> Value {
    let primary = &editions[0];
    let latest = editions
        .iter()
        .filter_map(|edition| edition.published_on)
        .max();
    let mut identifiers: Vec<String> = editions
        .iter()
        .flat_map(|edition| edition.identifiers.iter().cloned())
        .collect();
    identifiers.sort();
    identifiers.dedup();
    let isbn = editions
        .iter()
        .flat_map(|edition| edition.identifiers.iter().cloned())
        .next();
    let derived_slug = work_slug_from_edition(&primary.slug);
    let book_slug = if !work.public_slug.trim().is_empty() {
        work.public_slug.clone()
    } else if derived_slug.is_empty() {
        work.slug.clone()
    } else {
        derived_slug
    };
    let subjects = parse_array(&work.subjects_json);
    let praise = parse_array(&work.praise_json);

    let mut sources = Vec::new();
    for edition in editions {
        if let Some(source) = &edition.source {
            sources.push(source_json(source));
        }
    }
    let author = if work_contributors.is_empty() {
        None
    } else {
        let mut names = Vec::new();
        for contributor in work_contributors {
            if !names.contains(&contributor.name) {
                names.push(contributor.name.clone());
            }
        }
        Some(names.join(", "))
    };
    let authors = work_contributors
        .iter()
        .filter(|contributor| contributor.role == "author")
        .map(contributor_json)
        .collect::<Vec<_>>();
    let translators = work_contributors
        .iter()
        .filter(|contributor| contributor.role == "translator")
        .map(contributor_json)
        .collect::<Vec<_>>();
    let mut by_role = serde_json::Map::new();
    for contributor in work_contributors {
        by_role
            .entry(contributor.role.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("array")
            .push(contributor_json(contributor));
    }
    let contributor_names = {
        let mut names = Vec::new();
        for contributor in work_contributors {
            if !names.contains(&contributor.name) {
                names.push(contributor.name.clone());
            }
        }
        names
    };

    let mut formats = Vec::with_capacity(editions.len());
    for edition in editions {
        formats.push(format_json(edition));
    }
    let primary_source = primary.source.as_ref().map(source_json);
    let review_links = editions
        .iter()
        .map(|edition| edition.review_links.clone())
        .find(|value| value.as_array().is_some_and(|items| !items.is_empty()))
        .unwrap_or_else(|| json!([]));
    let mut missing = serde_json::Map::new();
    for edition in editions {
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
    let id = Uuid::from_slice(&work.id)
        .map(|value| value.to_string())
        .unwrap_or_default();
    let book_title = if primary.title.trim().is_empty() {
        work.title.clone()
    } else {
        primary.title.clone()
    };
    let book_subtitle = primary.subtitle.clone().or_else(|| work.subtitle.clone());

    json!({
        "id": id,
        "slug": book_slug,
        "title": book_title,
        "subtitle": book_subtitle,
        "publisher": primary.publisher,
        "publisher_slug": primary.publisher_slug,
        "author": author,
        "description": description,
        "original_title": work.original_title,
        "original_language_code": work.original_language_code,
        "published_on": published_on,
        "year": year,
        "isbn": isbn,
        "storefront_url": work.storefront_url,
        "subjects": subjects,
        "praise": praise,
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
        "cover": cover.unwrap_or(Value::Null),
        "source": primary_source,
        "sources": sources,
    })
}

fn public_book_slugs(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT CASE WHEN w.public_slug = '' THEN w.slug ELSE w.public_slug END AS slug
         FROM works w
         WHERE w.is_book = 1
         ORDER BY 1",
    )?;
    let slugs = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(slugs)
}

fn named_contributor_slugs(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT slug FROM contributors
         WHERE display_name NOT IN ('Unknown contributor', 'Unknown author')
         ORDER BY slug",
    )?;
    let slugs = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(slugs)
}

fn write_asset(out: &mut dyn SiteSink, relative: &str, bytes: &[u8]) -> Result<()> {
    out.put(relative, bytes)
}

fn write_export_page(out: &mut dyn SiteSink, url_path: &str, doc: layout::Doc) -> Result<usize> {
    let html = layout::page(doc);
    out.put(&export_path(url_path).to_string_lossy(), html.as_bytes())?;
    Ok(html.len())
}

fn export_path(url_path: &str) -> PathBuf {
    match url_path {
        "/" => return PathBuf::from("index.html"),
        "/404" => return PathBuf::from("404/index.html"),
        "/contributors?role=author" => return PathBuf::from("contributors-role-author/index.html"),
        "/contributors?role=translator" => {
            return PathBuf::from("contributors-role-translator/index.html");
        }
        _ => {}
    }
    let trimmed = url_path.trim_matches('/');
    let mut parts = PathBuf::new();
    for segment in trimmed.split('/').filter(|segment| !segment.is_empty()) {
        parts.push(shorten_segment(segment));
    }
    parts.push("index.html");
    parts
}

fn shorten_segment(segment: &str) -> String {
    const MAX: usize = 120;
    if segment.len() <= MAX {
        return segment.to_string();
    }
    let hash = sha256_hex(segment.as_bytes());
    let mut prefix = String::new();
    for ch in segment.chars() {
        if prefix.len() + ch.len_utf8() > 107 {
            break;
        }
        prefix.push(ch);
    }
    format!("{prefix}-{}", &hash[..12])
}

fn write_export_index(out: &mut dyn SiteSink, corpus: &ExportCorpus) -> Result<()> {
    let mut authors: Vec<String> = Vec::new();
    let mut author_index: HashMap<String, usize> = HashMap::new();
    let mut publishers: Vec<(String, String)> = Vec::new();
    let mut publisher_index: HashMap<(String, String), usize> = HashMap::new();
    let mut series_values: Vec<String> = Vec::new();
    let mut series_index: HashMap<String, usize> = HashMap::new();
    let mut format_values: Vec<String> = Vec::new();
    let mut format_index: HashMap<String, usize> = HashMap::new();
    let mut items = Vec::with_capacity(corpus.book_order.len());
    for &index in &corpus.book_order {
        let book = &corpus.books[index];
        let author = book.author_line.as_ref().map(|author| {
            if let Some(position) = author_index.get(author) {
                return *position;
            }
            let position = authors.len();
            authors.push(author.clone());
            author_index.insert(author.clone(), position);
            position
        });
        let publisher = match (&book.publisher, &book.publisher_slug) {
            (Some(name), Some(slug)) => {
                let key = (name.clone(), slug.clone());
                let position = if let Some(position) = publisher_index.get(&key) {
                    *position
                } else {
                    let position = publishers.len();
                    publishers.push(key.clone());
                    publisher_index.insert(key, position);
                    position
                };
                Some(position)
            }
            _ => None,
        };
        let series = book
            .series_titles
            .iter()
            .map(|title| {
                if let Some(position) = series_index.get(title) {
                    return *position;
                }
                let position = series_values.len();
                series_values.push(title.clone());
                series_index.insert(title.clone(), position);
                position
            })
            .collect::<Vec<_>>();
        let formats = book
            .formats
            .iter()
            .filter_map(|format| format.format_label.as_ref())
            .map(|label| {
                if let Some(position) = format_index.get(label) {
                    return *position;
                }
                let position = format_values.len();
                format_values.push(label.clone());
                format_index.insert(label.clone(), position);
                position
            })
            .collect::<Vec<_>>();
        let cover = book.cover.as_ref().map(|cover| cover.src.clone());
        items.push(json!([
            book.slug, book.title, author, publisher, book.year, book.isbn, series, formats, cover,
        ]));
    }
    let publisher_rows: Vec<Value> = publishers
        .iter()
        .map(|(name, slug)| json!([name, slug]))
        .collect();
    let payload = serde_json::to_vec(&json!({
        "authors": authors,
        "publishers": publisher_rows,
        "series": series_values,
        "formats": format_values,
        "books": items,
    }))?;
    out.put("catalog.json", &payload)
}

fn write_export_sitemap(
    out: &mut dyn SiteSink,
    base_url: &str,
    books: &[String],
    publishers: &[PublisherSummary],
    series: &[SeriesSummary],
    contributors: &[String],
) -> Result<()> {
    let base = base_url.trim_end_matches('/');
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for path in ["/", "/browse", "/publishers", "/series", "/contributors"] {
        body.push_str(&format!("<url><loc>{base}{path}</loc></url>\n"));
    }
    for slug in books {
        body.push_str(&format!(
            "<url><loc>{base}/books/{}</loc></url>\n",
            escape_html(slug)
        ));
    }
    for publisher in publishers {
        body.push_str(&format!(
            "<url><loc>{base}/publishers/{}</loc></url>\n",
            escape_html(&publisher.slug)
        ));
    }
    for collection in series {
        body.push_str(&format!(
            "<url><loc>{base}/series/{}</loc></url>\n",
            escape_html(&collection.slug)
        ));
    }
    for slug in contributors {
        body.push_str(&format!(
            "<url><loc>{base}/contributors/{}</loc></url>\n",
            escape_html(slug)
        ));
    }
    body.push_str("</urlset>\n");
    out.put("sitemap.xml", body.as_bytes())
}

fn write_redirects(out: &mut dyn SiteSink, books: &[String]) -> Result<()> {
    let mut lines = vec![
        "/publishers/a-strange-object /publishers/deep-vellum 301".to_string(),
        "/publishers/fum-destampa /publishers/deep-vellum 301".to_string(),
        "/publishers/la-reunion /publishers/deep-vellum 301".to_string(),
        "/publishers/phoneme-media /publishers/deep-vellum 301".to_string(),
    ];
    for slug in books {
        let shortened = shorten_segment(slug);
        if shortened.as_str() != slug.as_str() {
            lines.push(format!("/books/{slug} /books/{shortened}/ 301"));
        }
    }
    out.put("_redirects", (lines.join("\n") + "\n").as_bytes())
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn copy_tree(source: &FsPath, destination: &FsPath) -> Result<()> {
    if !source.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Emit a `priv/static` subtree into a sink under `prefix`, without copying it
/// to a staging directory first.
fn emit_tree(out: &mut dyn SiteSink, prefix: &str, source: &FsPath) -> Result<()> {
    if !source.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            emit_tree(out, &path, &entry.path())?;
        } else {
            out.put(&path, &std::fs::read(entry.path())?)?;
        }
    }
    Ok(())
}

fn collect_files(root: &FsPath, directory: &FsPath, files: &mut Vec<Value>) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(root, &path, files)?;
        } else if path.file_name().and_then(|name| name.to_str()) != Some("site-manifest.json") {
            let bytes = std::fs::read(&path)?;
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            files.push(json!({
                "path": relative,
                "bytes": bytes.len(),
                "sha256": sha256_hex(&bytes),
            }));
        }
    }
    Ok(())
}

fn intern(values: &mut Vec<String>, index: &mut HashMap<String, usize>, value: &str) -> usize {
    if let Some(position) = index.get(value) {
        return *position;
    }
    let position = values.len();
    values.push(value.to_string());
    index.insert(value.to_string(), position);
    position
}

fn manifest_entry(relative: &str, bytes: &[u8]) -> Result<Value> {
    Ok(json!({
        "path": relative,
        "bytes": bytes.len(),
        "sha256": sha256_hex(bytes),
    }))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn enqueue_job(db_path: &FsPath, kind: &str, payload: &str) -> Result<Value> {
    let conn = Connection::open(db_path)?;
    hiraeth_store::schema::migrate(&conn)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0);
    let key = format!("job:{kind}:{now}:{payload}");
    let id = *Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).as_bytes();
    conn.execute(
        "INSERT INTO jobs(id, kind, payload_json, state, run_at, attempts, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'ready', ?4, 0, ?4, ?4)",
        params![&id[..], kind, payload, now],
    )?;
    Ok(json!({"id": uuid_text(&id), "kind": kind, "state": "ready"}))
}

pub fn run_one_job(db_path: &FsPath) -> Result<Value> {
    let conn = Connection::open(db_path)?;
    hiraeth_store::schema::migrate(&conn)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0);
    let job = conn
        .query_row(
            "SELECT id, kind, payload_json FROM jobs
             WHERE state = 'ready' AND run_at <= ?1
             ORDER BY run_at LIMIT 1",
            params![now],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((id, kind, payload_json)) = job else {
        return Ok(json!({"status": "idle"}));
    };
    conn.execute(
        "UPDATE jobs SET state = 'running', attempts = attempts + 1, updated_at = ?1 WHERE id = ?2",
        params![now, &id[..]],
    )?;
    let payload: Value = serde_json::from_str(&payload_json)?;
    let result = match kind.as_str() {
        "export-index" => {
            let out = payload["out"]
                .as_str()
                .context("job payload.out is required")?;
            let base = payload["base_url"]
                .as_str()
                .unwrap_or("https://hiraeth.example.com");
            export_index(db_path, FsPath::new(out), base)
        }
        kind if kind.starts_with("covers.") => covers::run_job(db_path, kind, &payload),
        other => anyhow::bail!("unsupported job kind {other}"),
    };
    match result {
        Ok(summary) => {
            conn.execute(
                "UPDATE jobs SET state = 'done', updated_at = ?1 WHERE id = ?2",
                params![now, &id[..]],
            )?;
            Ok(json!({"status": "done", "id": uuid_text(&id), "kind": kind, "summary": summary}))
        }
        Err(error) => {
            conn.execute(
                "UPDATE jobs SET state = 'failed', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                params![error.to_string(), now, &id[..]],
            )?;
            Err(error)
        }
    }
}

pub fn publish_plan(previous: &FsPath, current: &FsPath) -> Result<Value> {
    let previous = load_manifest(previous)?;
    let current = load_manifest(current)?;
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut unchanged = 0usize;
    for (path, sha) in &current {
        match previous.get(path) {
            Some(previous_sha) if previous_sha == sha => unchanged += 1,
            Some(_) => changed.push(path.clone()),
            None => added.push(path.clone()),
        }
    }
    let mut deleted = previous
        .keys()
        .filter(|path| !current.contains_key(*path))
        .cloned()
        .collect::<Vec<_>>();
    added.sort();
    changed.sort();
    deleted.sort();
    Ok(json!({
        "added": added.len(),
        "changed": changed.len(),
        "deleted": deleted.len(),
        "unchanged": unchanged,
        "added_paths": added,
        "changed_paths": changed,
        "deleted_paths": deleted,
    }))
}

fn load_manifest(path: &FsPath) -> Result<HashMap<String, String>> {
    let document: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut files = HashMap::new();
    if let Some(entries) = document["files"].as_array() {
        for entry in entries {
            let (Some(path), Some(sha)) = (entry["path"].as_str(), entry["sha256"].as_str()) else {
                continue;
            };
            files.insert(path.to_string(), sha.to_string());
        }
    }
    Ok(files)
}

pub fn publish_local(site: &FsPath, target: &FsPath) -> Result<Value> {
    let started = Instant::now();
    let parent = target.parent().unwrap_or_else(|| FsPath::new("."));
    std::fs::create_dir_all(parent)?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("site");
    let staging = parent.join(format!(".{name}-staging-{}", std::process::id()));
    let previous = parent.join(format!("{name}.previous"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    if previous.exists() {
        std::fs::remove_dir_all(&previous)?;
    }
    std::fs::create_dir_all(&staging)?;
    copy_tree(site, &staging)?;
    let verified = verify_manifest(&staging)?;

    if target.exists() {
        std::fs::rename(target, &previous)?;
    }
    std::fs::rename(&staging, target)?;

    let mut files = Vec::new();
    collect_files(target, target, &mut files)?;
    let bytes = files
        .iter()
        .filter_map(|file| file["bytes"].as_u64())
        .sum::<u64>();
    Ok(json!({
        "files": files.len(),
        "verified": verified,
        "bytes": bytes,
        "target": target.display().to_string(),
        "previous": previous.display().to_string(),
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

fn verify_manifest(root: &FsPath) -> Result<usize> {
    let manifest: Value = serde_json::from_slice(&std::fs::read(root.join("site-manifest.json"))?)?;
    let mut verified = 0usize;
    if let Some(files) = manifest["files"].as_array() {
        for file in files {
            let (Some(path), Some(expected)) = (file["path"].as_str(), file["sha256"].as_str())
            else {
                continue;
            };
            let bytes = std::fs::read(root.join(path))?;
            if sha256_hex(&bytes) != expected {
                anyhow::bail!("manifest hash mismatch for {path}");
            }
            verified += 1;
        }
    }
    Ok(verified)
}

#[allow(clippy::too_many_arguments)]
pub fn publish_r2(
    site: &FsPath,
    endpoint: &str,
    bucket_name: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    prefix: &str,
    dry_run: bool,
) -> Result<Value> {
    let started = Instant::now();
    let manifest: Value = serde_json::from_slice(&std::fs::read(site.join("site-manifest.json"))?)?;
    let endpoint: url::Url = endpoint.parse()?;
    let bucket_name: &'static str = Box::leak(bucket_name.to_string().into_boxed_str());
    let region: &'static str = Box::leak(region.to_string().into_boxed_str());
    let bucket = Bucket::new(endpoint, UrlStyle::Path, bucket_name, region)?;
    let credentials = Credentials::new(access_key, secret_key);
    let files = manifest["files"].as_array().cloned().unwrap_or_default();
    let mut signed = 0usize;
    let mut uploaded = 0usize;
    for file in &files {
        let Some(path) = file["path"].as_str() else {
            continue;
        };
        let key = format!("{}/{}", prefix.trim_matches('/'), path);
        let put = bucket.put_object(Some(&credentials), &key);
        let url = put.sign(Duration::from_secs(3600));
        signed += 1;
        if dry_run {
            continue;
        }
        let bytes = std::fs::read(site.join(path))?;
        let content_type = content_type(&site.join(path));
        ureq::put(url.as_str())
            .header("Content-Type", content_type)
            .send(&bytes[..])?;
        let head = bucket.head_object(Some(&credentials), &key);
        let head_url = head.sign(Duration::from_secs(3600));
        let response = ureq::head(head_url.as_str()).call()?;
        if response.status().as_u16() != 200 {
            anyhow::bail!("HEAD failed for {key}: {}", response.status());
        }
        uploaded += 1;
    }
    Ok(json!({
        "files": files.len(),
        "signed_urls": signed,
        "uploaded": uploaded,
        "dry_run": dry_run,
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

/// Upload the export in parallel, without the per-object HEAD verification.
///
/// This is the boot/refresh path: the whole tree has to be in R2 before the
/// local copy is deleted, and waiting on 7,600 sequential round trips would
/// push the service past its health-check window.
#[allow(clippy::too_many_arguments)]
pub fn publish_r2_parallel(
    site: &FsPath,
    endpoint: &str,
    bucket_name: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    prefix: &str,
    workers: usize,
) -> Result<Value> {
    let started = Instant::now();
    let manifest: Value = serde_json::from_slice(&std::fs::read(site.join("site-manifest.json"))?)?;
    let files: Vec<String> = manifest["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file["path"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let total = files.len();
    let endpoint: url::Url = endpoint.parse()?;
    let bucket_name: &'static str = Box::leak(bucket_name.to_string().into_boxed_str());
    let region: &'static str = Box::leak(region.to_string().into_boxed_str());
    let prefix = prefix.trim_matches('/').to_string();
    let index = AtomicUsize::new(0);
    let uploaded = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::<String>::new());
    let workers = workers.clamp(1, 32).min(total.max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                // One pooled agent per worker keeps 7,600 uploads from opening
                // 7,600 connections (and tripping the host's port guard).
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(120)))
                    .build()
                    .into();
                let Ok(bucket) = Bucket::new(endpoint.clone(), UrlStyle::Path, bucket_name, region)
                else {
                    failures
                        .lock()
                        .unwrap()
                        .push("cannot build the R2 bucket".to_string());
                    return;
                };
                let credentials = Credentials::new(access_key, secret_key);
                loop {
                    let at = index.fetch_add(1, Ordering::Relaxed);
                    if at >= total {
                        break;
                    }
                    let path = &files[at];
                    let Ok(bytes) = std::fs::read(site.join(path)) else {
                        failures
                            .lock()
                            .unwrap()
                            .push(format!("{path}: cannot read"));
                        continue;
                    };
                    let mime = content_type(&site.join(path));
                    let key = format!("{prefix}/{path}");
                    let mut error = String::new();
                    let mut done = false;
                    for attempt in 1..=3u64 {
                        let put = bucket.put_object(Some(&credentials), &key);
                        let url = put.sign(Duration::from_secs(3600));
                        match agent
                            .put(url.as_str())
                            .header("Content-Type", mime)
                            .send(&bytes[..])
                        {
                            Ok(_) => {
                                done = true;
                                break;
                            }
                            Err(failure) => {
                                error = failure.to_string();
                                std::thread::sleep(Duration::from_millis(200 * attempt));
                            }
                        }
                    }
                    if done {
                        uploaded.fetch_add(1, Ordering::Relaxed);
                    } else {
                        failures.lock().unwrap().push(format!("{path}: {error}"));
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap_or_default();
    Ok(json!({
        "files": total,
        "uploaded": uploaded.load(Ordering::Relaxed),
        "failed": failures.len(),
        "first_error": failures.first().cloned(),
        "workers": workers,
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

pub fn create_bucket(
    endpoint: &str,
    bucket_name: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
) -> Result<Value> {
    let bucket_name: &'static str = Box::leak(bucket_name.to_string().into_boxed_str());
    let region: &'static str = Box::leak(region.to_string().into_boxed_str());
    let endpoint = endpoint.parse()?;
    let bucket = Bucket::new(endpoint, UrlStyle::Path, bucket_name, region)?;
    let credentials = Credentials::new(access_key, secret_key);
    let url = bucket
        .create_bucket(&credentials)
        .sign(Duration::from_secs(3600));
    let response = ureq::put(url.as_str()).send_empty()?;
    Ok(json!({"status": response.status().as_u16()}))
}

fn page_meta(page: u32, page_size: u32, total: i64) -> Value {
    let total_pages = ((total as u64).div_ceil(u64::from(page_size))).max(1);
    json!({
        "page": page,
        "page_size": page_size,
        "total_count": total,
        "total_pages": total_pages,
    })
}

fn empty_groupings() -> Value {
    json!({
        "formats": [],
        "languages": [],
        "original_languages": [],
        "series": [],
        "translations": [],
        "contributor_roles": [],
    })
}

fn uuid_text(value: &[u8]) -> String {
    Uuid::from_slice(value)
        .map(|uuid| uuid.to_string())
        .unwrap_or_default()
}

fn order_by(sort: &str) -> &'static str {
    match sort {
        "title" => "title COLLATE NOCASE, slug",
        "author" => {
            "(SELECT c.display_name FROM contributions ct
                JOIN contributors c ON c.id = ct.contributor_id
               WHERE ct.work_id = works.id ORDER BY ct.position LIMIT 1)
             COLLATE NOCASE, title COLLATE NOCASE, slug"
        }
        "recently_added" => {
            "(SELECT MAX(sr.imported_at) FROM source_records sr
                JOIN editions e ON e.id = sr.edition_id
               WHERE e.work_id = works.id) DESC,
             title COLLATE NOCASE, slug"
        }
        "random" => "random()",
        _ => {
            "(SELECT MAX(e.published_on) FROM editions e WHERE e.work_id = works.id)
             DESC, title COLLATE NOCASE, slug"
        }
    }
}

#[derive(Clone, Default)]
struct WorkRow {
    id: Vec<u8>,
    slug: String,
    public_slug: String,
    is_book: bool,
    title: String,
    subtitle: Option<String>,
    original_title: Option<String>,
    original_language_code: Option<String>,
    description_hash: Option<Vec<u8>>,
    storefront_url: Option<String>,
    subjects_json: String,
    praise_json: String,
}

#[derive(Clone)]
struct EditionRow {
    id: Vec<u8>,
    slug: String,
    title: String,
    subtitle: Option<String>,
    format: Option<String>,
    language_code: Option<String>,
    published_on: Option<i64>,
    page_count: Option<i64>,
    height_mm: Option<i64>,
    width_mm: Option<i64>,
    depth_mm: Option<i64>,
    publisher: String,
    publisher_slug: String,
    identifiers: Vec<String>,
    source: Option<SourceRow>,
    review_links: Value,
    missing_fields: Value,
}

#[derive(Clone)]
struct ContributorRow {
    id: Vec<u8>,
    name: String,
    slug: String,
    role: String,
    position: i64,
}

#[derive(Clone)]
struct SourceRow {
    provider: String,
    source_type: String,
    source_uri: String,
    source_identity: String,
    license_note: Option<String>,
    imported_at: i64,
}

struct BookInputs {
    work: WorkRow,
    editions: Vec<EditionRow>,
    description: Option<String>,
    series_slug: Option<String>,
    series_titles: Vec<String>,
    contributors: Vec<ContributorRow>,
    cover: Option<hiraeth_store::covers::SelectedCoverRow>,
}

fn load_book(conn: &Connection, slug: &str) -> Result<Option<Value>> {
    let slugs = [slug.to_string()];
    Ok(load_books_bulk(conn, &slugs)?.pop())
}

fn build_inputs_value(inputs: BookInputs) -> Option<Value> {
    let BookInputs {
        work,
        mut editions,
        description,
        series_slug,
        series_titles,
        contributors,
        cover,
    } = inputs;
    if editions.is_empty() {
        return None;
    }
    editions.sort_by(|a, b| {
        (
            format_rank(a.format.as_deref()),
            date_order(a.published_on),
            a.slug.clone(),
        )
            .cmp(&(
                format_rank(b.format.as_deref()),
                date_order(b.published_on),
                b.slug.clone(),
            ))
    });
    Some(build_book_value(
        &work,
        &editions,
        &contributors,
        series_slug,
        series_titles,
        description,
        cover.map(selected_cover_json),
    ))
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_work_ids(conn: &Connection, slugs: &[String]) -> Result<HashMap<String, Vec<u8>>> {
    let mut by_public = HashMap::new();
    let mut by_slug = HashMap::new();
    let mut by_edition = HashMap::new();
    for chunk in slugs.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT public_slug, id FROM works WHERE public_slug IN ({marks})"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in mapped {
            let (slug, id) = row?;
            by_public.insert(slug, id);
        }

        let mut statement = conn.prepare(&format!(
            "SELECT slug, id FROM works WHERE slug IN ({marks})"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in mapped {
            let (slug, id) = row?;
            by_slug.insert(slug, id);
        }

        let mut statement = conn.prepare(&format!(
            "SELECT slug, work_id FROM editions WHERE slug IN ({marks})"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in mapped {
            let (slug, id) = row?;
            by_edition.insert(slug, id);
        }
    }

    let mut resolved = HashMap::with_capacity(slugs.len());
    for slug in slugs {
        if let Some(id) = by_public.get(slug) {
            resolved.insert(slug.clone(), id.clone());
        } else if let Some(id) = by_slug.get(slug) {
            resolved.insert(slug.clone(), id.clone());
        } else if let Some(id) = by_edition.get(slug) {
            resolved.insert(slug.clone(), id.clone());
        }
    }
    Ok(resolved)
}

fn load_works_bulk(conn: &Connection, ids: &[Vec<u8>]) -> Result<HashMap<Vec<u8>, WorkRow>> {
    let mut works = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT id, slug, public_slug, title, subtitle, original_title, original_language_code,
                    description_hash, storefront_url, subjects_json, editorial_praise_json, is_book
             FROM works WHERE id IN ({marks})"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok(WorkRow {
                id: row.get(0)?,
                slug: row.get(1)?,
                public_slug: row.get(2)?,
                is_book: row.get::<_, i64>(11)? != 0,
                title: row.get(3)?,
                subtitle: row.get(4)?,
                original_title: row.get(5)?,
                original_language_code: row.get(6)?,
                description_hash: row.get(7)?,
                storefront_url: row.get(8)?,
                subjects_json: row.get(9)?,
                praise_json: row.get(10)?,
            })
        })?;
        for row in mapped {
            let work = row?;
            works.insert(work.id.clone(), work);
        }
    }
    Ok(works)
}

fn load_editions_bulk(
    conn: &Connection,
    work_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, Vec<EditionRow>>> {
    let mut editions: HashMap<Vec<u8>, Vec<EditionRow>> = HashMap::new();
    for chunk in work_ids.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT e.work_id, e.id, e.slug, e.title, e.subtitle, e.format,
                    e.language_code, e.published_on,
                    e.page_count, e.height_mm, e.width_mm, e.depth_mm,
                    p.name, p.slug, e.review_links_json, e.missing_fields_json
             FROM editions e
             JOIN publishers p ON p.id = e.publisher_id
             WHERE e.work_id IN ({marks})"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            let work_id: Vec<u8> = row.get(0)?;
            let edition = EditionRow {
                id: row.get(1)?,
                slug: row.get(2)?,
                title: row.get(3)?,
                subtitle: row.get(4)?,
                format: row.get(5)?,
                language_code: row.get(6)?,
                published_on: row.get(7)?,
                page_count: row.get(8)?,
                height_mm: row.get(9)?,
                width_mm: row.get(10)?,
                depth_mm: row.get(11)?,
                publisher: row.get(12)?,
                publisher_slug: row.get(13)?,
                identifiers: Vec::new(),
                source: None,
                review_links: serde_json::from_str(&row.get::<_, String>(14)?)
                    .unwrap_or_else(|_| json!([])),
                missing_fields: serde_json::from_str(&row.get::<_, String>(15)?)
                    .unwrap_or_else(|_| json!({})),
            };
            Ok((work_id, edition))
        })?;
        for row in mapped {
            let (work_id, edition) = row?;
            editions.entry(work_id).or_default().push(edition);
        }
    }

    let edition_ids = editions
        .values()
        .flatten()
        .map(|edition| edition.id.clone())
        .collect::<Vec<_>>();
    let mut identifiers = load_identifiers_bulk(conn, &edition_ids)?;
    let mut sources = load_sources_bulk(conn, &edition_ids)?;
    for edition in editions.values_mut().flatten() {
        edition.identifiers = identifiers.remove(&edition.id).unwrap_or_default();
        edition.source = sources.remove(&edition.id);
    }
    Ok(editions)
}

fn load_identifiers_bulk(
    conn: &Connection,
    edition_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, Vec<String>>> {
    let mut identifiers: HashMap<Vec<u8>, Vec<String>> = HashMap::new();
    for chunk in edition_ids.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT edition_id, value FROM identifiers
             WHERE identifier_type = 'isbn_13' AND edition_id IN ({marks})
             ORDER BY edition_id, value"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in mapped {
            let (edition_id, value) = row?;
            identifiers.entry(edition_id).or_default().push(value);
        }
    }
    Ok(identifiers)
}

fn load_sources_bulk(
    conn: &Connection,
    edition_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, SourceRow>> {
    let mut sources = HashMap::new();
    for chunk in edition_ids.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT edition_id, provider, source_type, source_uri, source_identity,
                    license_note, imported_at
             FROM source_records
             WHERE edition_id IN ({marks})
             ORDER BY edition_id, imported_at"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                SourceRow {
                    provider: row.get(1)?,
                    source_type: row.get(2)?,
                    source_uri: row.get(3)?,
                    source_identity: row.get(4)?,
                    license_note: row.get(5)?,
                    imported_at: row.get(6)?,
                },
            ))
        })?;
        for row in mapped {
            let (edition_id, source) = row?;
            sources.entry(edition_id).or_insert(source);
        }
    }
    Ok(sources)
}

type SeriesEntry = (Option<String>, Vec<String>);

fn load_series_bulk(
    conn: &Connection,
    work_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, SeriesEntry>> {
    let mut series: HashMap<Vec<u8>, SeriesEntry> = HashMap::new();
    for chunk in work_ids.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT sm.work_id, s.slug, s.title
             FROM series_memberships sm
             JOIN series s ON s.id = sm.series_id
             WHERE sm.work_id IN ({marks})
             ORDER BY sm.work_id, lower(s.title), s.slug"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in mapped {
            let (work_id, slug, title) = row?;
            let entry = series.entry(work_id).or_insert((None, Vec::new()));
            if entry.0.is_none() {
                entry.0 = Some(slug);
            }
            entry.1.push(title);
        }
    }
    Ok(series)
}

fn load_contributors_bulk(
    conn: &Connection,
    work_ids: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, Vec<ContributorRow>>> {
    let mut grouped: HashMap<Vec<u8>, Vec<ContributorRow>> = HashMap::new();
    for chunk in work_ids.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT ct.work_id, c.id, c.display_name, c.slug, ct.role, ct.position
             FROM contributions ct
             JOIN contributors c ON c.id = ct.contributor_id
             WHERE ct.work_id IN ({marks})
             ORDER BY ct.work_id, ct.position, ct.role, c.id"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                ContributorRow {
                    id: row.get(1)?,
                    name: row.get(2)?,
                    slug: row.get(3)?,
                    role: row.get(4)?,
                    position: row.get(5)?,
                },
            ))
        })?;
        for row in mapped {
            let (work_id, contributor) = row?;
            grouped.entry(work_id).or_default().push(contributor);
        }
    }
    Ok(grouped
        .into_iter()
        .map(|(work_id, contributors)| (work_id, dedupe_work_contributors(contributors)))
        .collect())
}

fn load_texts_bulk(conn: &Connection, hashes: &[Vec<u8>]) -> Result<HashMap<Vec<u8>, String>> {
    let mut texts = HashMap::with_capacity(hashes.len());
    for chunk in hashes.chunks(400) {
        let marks = placeholders(chunk.len());
        let mut statement = conn.prepare(&format!(
            "SELECT hash, body_zstd FROM texts WHERE hash IN ({marks})"
        ))?;
        let mapped = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in mapped {
            let (hash, compressed) = row?;
            let bytes = zstd::decode_all(compressed.as_slice())?;
            texts.insert(hash, String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    Ok(texts)
}

fn load_books_bulk(conn: &Connection, slugs: &[String]) -> Result<Vec<Value>> {
    let mut books = Vec::with_capacity(slugs.len());
    for_each_book(conn, slugs, |value| {
        books.push(value);
        Ok(())
    })?;
    Ok(books)
}

/// Streams one built book at a time so a 1,000+ edition publisher response
/// never holds every JSON object in memory simultaneously.
fn for_each_book<F>(conn: &Connection, slugs: &[String], mut visit: F) -> Result<()>
where
    F: FnMut(Value) -> Result<()>,
{
    if slugs.is_empty() {
        return Ok(());
    }
    let resolved = resolve_work_ids(conn, slugs)?;
    if resolved.is_empty() {
        return Ok(());
    }
    let work_ids = resolved.values().cloned().collect::<Vec<_>>();
    let mut works = load_works_bulk(conn, &work_ids)?;
    let mut editions = load_editions_bulk(conn, &work_ids)?;
    let mut series = load_series_bulk(conn, &work_ids)?;
    let mut contributors = load_contributors_bulk(conn, &work_ids)?;
    let hashes = works
        .values()
        .filter_map(|work| work.description_hash.clone())
        .collect::<Vec<_>>();
    let texts = load_texts_bulk(conn, &hashes)?;
    let mut covers = hiraeth_store::covers::selected_covers_for_works(conn, &work_ids)?;

    for slug in slugs {
        let Some(work_id) = resolved.get(slug) else {
            continue;
        };
        let Some(work) = works.remove(work_id) else {
            continue;
        };
        let Some(book_editions) = editions.remove(work_id) else {
            continue;
        };
        let (series_slug, series_titles) = series.remove(work_id).unwrap_or((None, Vec::new()));
        let work_contributors = contributors.remove(work_id).unwrap_or_default();
        let description = work
            .description_hash
            .as_ref()
            .and_then(|hash| texts.get(hash).cloned());
        let value = build_inputs_value(BookInputs {
            work,
            editions: book_editions,
            description,
            series_slug,
            series_titles,
            contributors: work_contributors,
            cover: covers.remove(work_id),
        });
        if let Some(value) = value {
            visit(value)?;
        }
    }
    Ok(())
}

fn selected_cover_json(selected: hiraeth_store::covers::SelectedCoverRow) -> Value {
    let public_url = selected.public_url();
    let variants = selected.responsive_variants();
    let thumbnail_url = selected
        .thumbnail_url()
        .or_else(|| {
            variants
                .iter()
                .find(|variant| variant.width == 200 && variant.format == "jpg")
                .map(|variant| variant.url.clone())
        })
        .or_else(|| public_url.clone());
    json!({
        "public_url": public_url,
        "thumbnail_url": thumbnail_url,
        "responsive_variants": variants,
    })
}

fn load_identifiers(conn: &Connection, edition_id: &[u8]) -> Result<Vec<String>> {
    let mut statement = conn.prepare_cached(
        "SELECT value FROM identifiers
         WHERE edition_id = ?1 AND identifier_type = 'isbn_13'
         ORDER BY value",
    )?;
    let mapped = statement.query_map(params![edition_id], |row| row.get::<_, String>(0))?;
    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_work_contributors(conn: &Connection, work_id: &[u8]) -> Result<Vec<ContributorRow>> {
    let mut statement = conn.prepare_cached(
        "SELECT c.id, c.display_name, c.slug, ct.role, ct.position
         FROM contributions ct
         JOIN contributors c ON c.id = ct.contributor_id
         WHERE ct.work_id = ?1
         ORDER BY ct.position, ct.role, c.id",
    )?;
    let mapped = statement.query_map(params![work_id], |row| {
        Ok(ContributorRow {
            id: row.get(0)?,
            name: row.get(1)?,
            slug: row.get(2)?,
            role: row.get(3)?,
            position: row.get(4)?,
        })
    })?;
    let contributors = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(dedupe_work_contributors(contributors))
}

/// Legacy public projection order: global `(position, role, contributor_id)`
/// with the first duplicate per `(name, slug, role)`.
fn dedupe_work_contributors(items: Vec<ContributorRow>) -> Vec<ContributorRow> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|contributor| {
            seen.insert((
                contributor.name.clone(),
                contributor.slug.clone(),
                contributor.role.clone(),
            ))
        })
        .collect()
}

fn load_source(conn: &Connection, edition_id: &[u8]) -> Result<Option<SourceRow>> {
    conn.query_row(
        "SELECT provider, source_type, source_uri, source_identity, license_note, imported_at
         FROM source_records WHERE edition_id = ?1 ORDER BY imported_at LIMIT 1",
        params![edition_id],
        |row| {
            Ok(SourceRow {
                provider: row.get(0)?,
                source_type: row.get(1)?,
                source_uri: row.get(2)?,
                source_identity: row.get(3)?,
                license_note: row.get(4)?,
                imported_at: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn load_series(conn: &Connection, work_id: &[u8]) -> Result<(Option<String>, Vec<String>)> {
    let mut statement = conn.prepare_cached(
        "SELECT s.slug, s.title
         FROM series_memberships sm
         JOIN series s ON s.id = sm.series_id
         WHERE sm.work_id = ?1
         ORDER BY lower(s.title), s.slug",
    )?;
    let mapped = statement.query_map(params![work_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let rows = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
    let slug = rows.first().map(|(slug, _)| slug.clone());
    let titles = rows.into_iter().map(|(_, title)| title).collect();
    Ok((slug, titles))
}

fn load_description(conn: &Connection, hash: Option<&[u8]>) -> Result<Option<String>> {
    let Some(hash) = hash else {
        return Ok(None);
    };
    let compressed: Option<Vec<u8>> = conn
        .query_row(
            "SELECT body_zstd FROM texts WHERE hash = ?1",
            params![hash],
            |row| row.get(0),
        )
        .optional()?;
    let Some(compressed) = compressed else {
        return Ok(None);
    };
    let bytes = zstd::decode_all(compressed.as_slice())?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn format_json(edition: &EditionRow) -> Value {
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
    let source_identity = if edition.identifiers.is_empty() {
        edition
            .source
            .as_ref()
            .map(|source| source.source_identity.clone())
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
        "identifiers": edition.identifiers,
    })
}

fn contributor_json(contributor: &ContributorRow) -> Value {
    json!({
        "id": Uuid::from_slice(&contributor.id).map(|value| value.to_string()).unwrap_or_default(),
        "name": contributor.name,
        "slug": contributor.slug,
        "role": contributor.role,
        "position": contributor.position,
    })
}

fn source_json(source: &SourceRow) -> Value {
    json!({
        "provider": source.provider,
        "source_type": source.source_type,
        "source_uri": source.source_uri,
        "source_identity": source.source_identity,
        "license_note": source.license_note,
        "imported_at": format_timestamp(source.imported_at),
    })
}

fn parse_array(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| json!([]))
}

fn format_label(format: Option<&str>) -> String {
    let Some(format) = format else {
        return "Unknown format".to_string();
    };
    format
        .replace('_', " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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

/// The legacy projection sorts `Date` structs with Erlang term ordering, which
/// compares the struct fields as `day`, `month`, `year` — not chronologically.
/// Reproduce that quirk so the wire order matches the existing API.
fn date_order(days: Option<i64>) -> (u8, u8, i32) {
    let Some(days) = days else {
        return (255, 255, 9999);
    };
    let Some(julian) = days
        .checked_add(UNIX_EPOCH_JULIAN_DAY)
        .and_then(|value| i32::try_from(value).ok())
    else {
        return (255, 255, 9999);
    };
    let Ok(date) = time::Date::from_julian_day(julian) else {
        return (255, 255, 9999);
    };
    (date.day(), date.month() as u8, date.year())
}

fn format_timestamp(seconds: i64) -> String {
    let Ok(value) = time::OffsetDateTime::from_unix_timestamp(seconds) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        value.year(),
        value.month() as u8,
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    )
}

fn format_epoch_days(days: i64) -> Option<String> {
    let julian = i32::try_from(days.checked_add(UNIX_EPOCH_JULIAN_DAY)?).ok()?;
    let date = time::Date::from_julian_day(julian).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    ))
}

fn error_payload(code: &str, message: &str) -> Value {
    json!({"error": {"code": code, "message": message, "details": {}}})
}

#[cfg(test)]
mod tests {
    use super::{HeaderMap, header};

    #[test]
    fn embedded_openapi_document_matches_the_source_file() {
        let on_disk = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json"))
            .expect("read openapi.json");
        assert_eq!(super::OPENAPI_DOCUMENT.as_bytes(), on_disk.as_slice());
    }

    struct MemorySink {
        files: std::collections::BTreeMap<String, Vec<u8>>,
    }

    impl super::SiteSink for MemorySink {
        fn put(&mut self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
            self.files.insert(path.to_string(), bytes.to_vec());
            Ok(())
        }
    }

    /// The edge publisher streams a release, so an export must never need a
    /// staging tree: the sink receives every page and nothing lands on disk.
    #[test]
    fn export_site_into_streams_without_a_staging_tree() {
        let dir = std::env::temp_dir().join(format!(
            "hiraeth-server-stream-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("catalog.db");
        {
            hiraeth_store::Store::open(&db).expect("store");
        }
        let mut sink = MemorySink {
            files: std::collections::BTreeMap::new(),
        };
        let summary = super::export_site_into(&db, "https://example.test", &mut sink)
            .expect("stream the export");
        assert!(summary["pages"].as_u64().unwrap_or(0) >= 6);
        for path in [
            "index.html",
            "404.html",
            "404/index.html",
            "catalog.json",
            "sitemap.xml",
            "_redirects",
            "robots.txt",
        ] {
            assert!(sink.files.contains_key(path), "missing {path}");
        }
        // CSS and JS are emitted under the content version.
        let css = hiraeth_render::layout::asset_path("/assets/css/app.css");
        assert!(sink.files.contains_key(&css), "missing {css}");
        let script = hiraeth_render::layout::asset_path("/assets/js/hiraeth.js");
        assert!(sink.files.contains_key(&script), "missing {script}");
        assert!(
            String::from_utf8_lossy(&sink.files["index.html"])
                .contains(&format!(r#"href="/{css}""#))
        );
        assert!(
            sink.files["index.html"].starts_with(b"<!doctype html>".as_slice())
                || sink.files["index.html"].starts_with(b"<!DOCTYPE html>")
        );
        assert!(
            sink.files["sitemap.xml"].starts_with(b"<?xml"),
            "sitemap is XML"
        );
        assert!(
            !dir.join("index.html").exists(),
            "the streaming export wrote a tree to disk"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn admin_pages_render_candidate_and_ops_state() {
        use hiraeth_ingest::{
            ProviderRun, StageOptions, insert_run, list_candidates, stage_records,
        };
        use hiraeth_store::Store;
        use serde_json::json;

        let dir = std::env::temp_dir().join(format!(
            "hiraeth-server-admin-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("catalog.db");
        {
            let mut store = Store::open(&path).expect("store");
            let run = ProviderRun::new("test_press", "admin-page", 100).expect("run");
            insert_run(&mut store, &run, Some("test"), &json!({}), 100).expect("run");
            let record = serde_json::from_value(json!({
                "source_uri": "https://example.test/book/one",
                "source_product_id": "one",
                "publisher": "Test Press",
                "work": {"title": "The Employees", "publication_state": "published"},
                "edition": {"title": "The Employees", "format": "paperback", "isbn_13": "978-1-56689-608-5", "published_on": "2021-05-11"},
                "contributors": [{"name": "Olga Ravn", "role": "author"}],
                "displayed_fields": ["title"],
                "curation": {"status": "approved", "notes": "fixture"},
                "field_sources": {
                    "title": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"}
                }
            }))
            .expect("record");
            stage_records(
                &mut store,
                &StageOptions {
                    provider_run_id: &run.id,
                    source_snapshot_id: None,
                    provider: "test_press",
                    force_pending_review: false,
                    now: 101,
                },
                &[record],
            )
            .expect("stage");
            let candidate = list_candidates(&store, &run.id, 10)
                .expect("candidates")
                .remove(0);
            assert!(!candidate.id.is_empty());
        }

        let dashboard = super::admin_body(&path).expect("admin body");
        assert!(dashboard.contains("Pending candidates"));
        assert!(dashboard.contains("Latest provider runs"));
        let list = super::candidates_body(
            &path,
            &super::CandidateListQuery {
                status: Some("approved".to_string()),
                provider: Some("test_press".to_string()),
                limit: None,
            },
        )
        .expect("candidate list");
        assert!(list.contains("The Employees") || list.contains("9781566896085"));
        assert!(list.contains("/admin/candidates/"));
        let ops = super::ops_body(&path).expect("ops body");
        assert!(ops.contains("Ready jobs"));
        assert!(ops.contains("Provider sources"));
        assert!(ops.contains("Candidates"));

        let store = Store::open(&path).expect("reopen");
        let runs = hiraeth_ingest::list_runs(&store, None, 10).expect("runs");
        let candidate = hiraeth_ingest::list_candidates(&store, &runs[0].id, 10)
            .expect("candidates")
            .remove(0);
        drop(store);
        let detail = super::candidate_body(&path, &candidate.id)
            .expect("candidate body")
            .expect("candidate exists");
        assert!(detail.contains("The Employees"));
        assert!(detail.contains("Approve and apply"));
        assert!(detail.contains("Record override"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn csrf_tokens_are_scoped_and_time_bounded() {
        let token = super::csrf_token_with("secret", "candidate:abc:approve", 1000);
        assert!(super::csrf_valid_with(
            &token,
            "candidate:abc:approve",
            "secret",
            1001
        ));
        assert!(!super::csrf_valid_with(
            &token,
            "candidate:abc:reject",
            "secret",
            1001
        ));
        assert!(!super::csrf_valid_with(
            &token,
            "candidate:abc:approve",
            "other",
            1001
        ));
        assert!(!super::csrf_valid_with(
            &token,
            "candidate:abc:approve",
            "secret",
            10_000
        ));
        assert!(!super::csrf_valid_with("garbage", "scope", "secret", 1001));
    }

    #[test]
    fn basic_auth_compare_is_constant_time_and_exact() {
        use axum::http::HeaderValue;
        use base64::Engine as _;
        let mut headers = HeaderMap::new();
        let encoded = base64::engine::general_purpose::STANDARD.encode("admin:s3cret");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {encoded}")).expect("header"),
        );
        assert!(super::authorized_with(&headers, "admin", "s3cret"));
        assert!(!super::authorized_with(&headers, "admin", "wrong"));
        assert!(!super::authorized_with(&headers, "other", "s3cret"));
        assert!(super::constant_time_eq(b"same", b"same"));
        assert!(!super::constant_time_eq(b"same", b"sane"));
        assert!(!super::constant_time_eq(b"short", b"longer"));
    }
}
