//! Content-addressed, versioned static releases for the Cloudflare edge.
//!
//! The disk exporter (`hiraeth_server::export_site`) renders a tree; this crate
//! turns that tree into an immutable release and publishes it to R2:
//!
//!   site/current.json                 the only mutable object (atomic pointer)
//!   site/manifests/<release>.json     path -> sha256/bytes/content-type
//!   site/blobs/<sha256>               immutable bytes, shared across releases
//!
//! A publish uploads only blobs the current release does not already have,
//! writes the manifest, and finally swaps `current.json`. A failure before the
//! pointer write leaves the previous release serving. Rollback is one pointer
//! write to an older manifest.

use anyhow::{Context, Result, bail};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_PREFIX: &str = "site";
const MANIFEST_FILE: &str = "site-manifest.json";
const UPLOAD_WORKERS: usize = 16;
const UPLOAD_QUEUE: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFile {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub content_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Release {
    pub release: String,
    pub created: u64,
    pub files: Vec<ReleaseFile>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub endpoint: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
    pub prefix: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let value = |name: &str| {
            std::env::var(name).with_context(|| format!("{name} is required to publish the site"))
        };
        Ok(Self {
            endpoint: value("R2_ENDPOINT")?,
            bucket: value("R2_BUCKET")?,
            access_key: value("R2_ACCESS_KEY_ID")?,
            secret_key: value("R2_SECRET_ACCESS_KEY")?,
            region: std::env::var("R2_REGION").unwrap_or_else(|_| "auto".to_string()),
            prefix: std::env::var("HIRAETH_EDGE_PREFIX")
                .unwrap_or_else(|_| DEFAULT_PREFIX.to_string()),
        })
    }

    fn s3(&self) -> Result<(Bucket, Credentials)> {
        let endpoint = self.endpoint.parse()?;
        let bucket = Bucket::new(
            endpoint,
            UrlStyle::Path,
            self.bucket.clone(),
            self.region.clone(),
        )?;
        Ok((bucket, Credentials::new(&self.access_key, &self.secret_key)))
    }

    fn key(&self, rest: &str) -> String {
        format!("{}/{}", self.prefix.trim_matches('/'), rest)
    }
}

pub fn content_type(path: &str) -> &'static str {
    let extension = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "txt" | "md" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The release id over the sorted `path\0sha256\n` list. Deterministic, so a
/// publish of unchanged content is a no-op regardless of file order.
pub fn release_id(files: &[ReleaseFile]) -> String {
    let mut sorted = files.to_vec();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    let mut hasher = Sha256::new();
    for file in sorted {
        hasher.update(file.path.as_bytes());
        hasher.update([0]);
        hasher.update(file.sha256.as_bytes());
        hasher.update([0]);
        hasher.update(file.content_type.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// Build a release from a rendered tree (the output of `export_site`).
pub fn release_from_dir(dir: &Path) -> Result<Release> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files)?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let release = release_id(&files);
    Ok(Release {
        release,
        created: now_seconds(),
        files,
    })
}

fn collect(root: &Path, directory: &Path, files: &mut Vec<ReleaseFile>) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect(root, &path, files)?;
            continue;
        }
        if path.file_name().and_then(|name| name.to_str()) == Some(MANIFEST_FILE) {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        files.push(ReleaseFile {
            content_type: content_type(&relative).to_string(),
            sha256: sha256_hex(&bytes),
            bytes: bytes.len() as u64,
            path: relative,
        });
    }
    Ok(())
}

/// The manifest a streaming publish assembles as pages are rendered.
///
/// Blobs are content addressed, so a hash the current release already has is
/// skipped, and two pages that render to the same bytes upload one blob. A
/// repeated path replaces its earlier entry, which keeps the manifest one entry
/// per URL even if the renderer emits a page twice.
pub struct BlobPlan {
    existing: HashSet<String>,
    seen: HashSet<String>,
    files: Vec<ReleaseFile>,
    positions: HashMap<String, usize>,
}

impl BlobPlan {
    pub fn with_existing(existing: HashSet<String>) -> Self {
        Self {
            existing,
            seen: HashSet::new(),
            files: Vec::new(),
            positions: HashMap::new(),
        }
    }

    /// Record a rendered file. Returns the blob hash to upload, or `None` when
    /// the current release or an earlier file in this release already has it.
    pub fn record(&mut self, path: &str, bytes: &[u8]) -> Option<String> {
        let sha256 = sha256_hex(bytes);
        let file = ReleaseFile {
            path: path.to_string(),
            sha256: sha256.clone(),
            bytes: bytes.len() as u64,
            content_type: content_type(path).to_string(),
        };
        match self.positions.get(path) {
            Some(&position) => self.files[position] = file,
            None => {
                self.positions.insert(path.to_string(), self.files.len());
                self.files.push(file);
            }
        }
        if self.existing.contains(&sha256) || !self.seen.insert(sha256.clone()) {
            return None;
        }
        Some(sha256)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The manifest entries, sorted so the release id is order independent.
    pub fn into_files(mut self) -> Vec<ReleaseFile> {
        self.files.sort_by(|left, right| left.path.cmp(&right.path));
        self.files
    }
}

struct UploadJob {
    key: String,
    content_type: String,
    bytes: Vec<u8>,
}

/// Streams a rendered site straight into a content-addressed release.
///
/// The disk exporter writes a ~126 MB tree to the container volume before the
/// release is built, and those pages stay in the cgroup's file cache, which
/// Railway meters. A sink hashes each file as the renderer produces it, queues
/// the blob for upload, and keeps only its manifest entry: the tree never
/// exists, and the pointer is written after every queued blob has landed.
pub struct ReleaseSink {
    config: Config,
    plan: BlobPlan,
    sender: Option<SyncSender<UploadJob>>,
    workers: Vec<std::thread::JoinHandle<()>>,
    failures: Arc<Mutex<Vec<String>>>,
    uploaded: usize,
    uploaded_bytes: u64,
    started: Instant,
}

impl ReleaseSink {
    pub fn open(config: &Config) -> Result<Self> {
        let existing: HashSet<String> = current_release(config)?
            .map(|release| release.files.into_iter().map(|file| file.sha256).collect())
            .unwrap_or_default();
        let plan = BlobPlan::with_existing(existing);
        let (bucket, credentials) = config.s3()?;
        let (sender, receiver) = sync_channel::<UploadJob>(UPLOAD_QUEUE);
        let receiver = Arc::new(Mutex::new(receiver));
        let failures = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut workers = Vec::with_capacity(UPLOAD_WORKERS);
        for _ in 0..UPLOAD_WORKERS {
            let bucket = bucket.clone();
            let credentials = credentials.clone();
            let receiver = Arc::clone(&receiver);
            let failures = Arc::clone(&failures);
            workers.push(std::thread::spawn(move || {
                let agent = agent();
                loop {
                    let job = {
                        let guard = match receiver.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        match guard.recv() {
                            Ok(job) => job,
                            Err(_) => return,
                        }
                    };
                    let mut last = String::new();
                    let mut done = false;
                    for attempt in 1..=3u64 {
                        match put_bytes(
                            &bucket,
                            &credentials,
                            &agent,
                            &job.key,
                            &job.bytes,
                            &job.content_type,
                        ) {
                            Ok(()) => {
                                done = true;
                                break;
                            }
                            Err(error) => {
                                last = error.to_string();
                                std::thread::sleep(Duration::from_millis(250 * attempt));
                            }
                        }
                    }
                    if !done && let Ok(mut failures) = failures.lock() {
                        failures.push(format!("{}: {last}", job.key));
                    }
                }
            }));
        }
        Ok(Self {
            config: config.clone(),
            plan,
            sender: Some(sender),
            workers,
            failures,
            uploaded: 0,
            uploaded_bytes: 0,
            started: Instant::now(),
        })
    }

    /// Queue one rendered file. Blocks while the upload queue is full, which
    /// bounds memory to the queue plus the workers' in-flight blobs.
    pub fn add(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        let Some(sha256) = self.plan.record(path, bytes) else {
            return Ok(());
        };
        let job = UploadJob {
            key: self.config.key(&format!("blobs/{sha256}")),
            content_type: content_type(path).to_string(),
            bytes: bytes.to_vec(),
        };
        self.sender
            .as_ref()
            .context("release sink has already been finished")?
            .send(job)
            .context("queue a blob upload")?;
        self.uploaded += 1;
        self.uploaded_bytes += bytes.len() as u64;
        Ok(())
    }

    /// Wait for every queued blob, then write the manifest and swap the
    /// pointer. A failed upload leaves the previous release serving.
    pub fn finish(mut self) -> Result<PublishSummary> {
        self.sender.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        let failures = self
            .failures
            .lock()
            .map(|failures| failures.clone())
            .unwrap_or_default();
        if !failures.is_empty() {
            bail!(
                "{} of {} blobs failed (first: {})",
                failures.len(),
                self.uploaded,
                failures[0]
            );
        }
        let files = self.plan.into_files();
        let release = Release {
            release: release_id(&files),
            created: now_seconds(),
            files,
        };
        if let Some(previous) = current_release(&self.config)?
            && previous.release == release.release
        {
            return Ok(PublishSummary {
                release: release.release.clone(),
                files: release.files.len(),
                uploaded_blobs: 0,
                skipped_blobs: release.files.len(),
                pointer_written: false,
                bytes_uploaded: 0,
                elapsed_ms: self.started.elapsed().as_millis(),
            });
        }
        write_release(&release, &self.config)?;
        Ok(PublishSummary {
            release: release.release.clone(),
            files: release.files.len(),
            uploaded_blobs: self.uploaded,
            skipped_blobs: release.files.len().saturating_sub(self.uploaded),
            pointer_written: true,
            bytes_uploaded: self.uploaded_bytes,
            elapsed_ms: self.started.elapsed().as_millis(),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PublishSummary {
    pub release: String,
    pub files: usize,
    pub uploaded_blobs: usize,
    pub skipped_blobs: usize,
    pub pointer_written: bool,
    pub bytes_uploaded: u64,
    pub elapsed_ms: u128,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn get_bytes(
    bucket: &Bucket,
    credentials: &Credentials,
    agent: &ureq::Agent,
    key: &str,
) -> Result<Option<Vec<u8>>> {
    let request = bucket.get_object(Some(credentials), key);
    let url = request.sign(Duration::from_secs(600));
    let mut response = agent
        .get(url.as_str())
        .call()
        .with_context(|| format!("GET {key}"))?;
    match response.status().as_u16() {
        200 => Ok(Some(
            response
                .body_mut()
                .with_config()
                .limit(128 * 1024 * 1024)
                .read_to_vec()
                .with_context(|| format!("read {key}"))?,
        )),
        404 => Ok(None),
        status => bail!("GET {key}: HTTP {status}"),
    }
}

fn put_bytes(
    bucket: &Bucket,
    credentials: &Credentials,
    agent: &ureq::Agent,
    key: &str,
    bytes: &[u8],
    content_type: &str,
) -> Result<()> {
    let request = bucket.put_object(Some(credentials), key);
    let url = request.sign(Duration::from_secs(600));
    let response = agent
        .put(url.as_str())
        .header("Content-Type", content_type)
        .send(bytes)
        .with_context(|| format!("PUT {key}"))?;
    if !(200..300).contains(&response.status().as_u16()) {
        bail!("PUT {key}: HTTP {}", response.status());
    }
    Ok(())
}

fn get_json(
    bucket: &Bucket,
    credentials: &Credentials,
    agent: &ureq::Agent,
    key: &str,
) -> Result<Option<serde_json::Value>> {
    let Some(bytes) = get_bytes(bucket, credentials, agent, key)? else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_slice(&bytes).with_context(|| format!("parse {key}"))?,
    ))
}

fn pointer(release: &Release) -> serde_json::Value {
    serde_json::json!({
        "release": release.release,
        "manifest": format!("manifests/{}.json", release.release),
        "created": release.created,
    })
}

/// The release the pointer currently serves, if any.
pub fn current_release(config: &Config) -> Result<Option<Release>> {
    let (bucket, credentials) = config.s3()?;
    let agent = agent();
    let Some(pointer) = get_json(&bucket, &credentials, &agent, &config.key("current.json"))?
    else {
        return Ok(None);
    };
    let Some(path) = pointer["manifest"].as_str() else {
        return Ok(None);
    };
    let key = config.key(path);
    let Some(bytes) = get_bytes(&bucket, &credentials, &agent, &key)? else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_slice(&bytes).with_context(|| format!("parse {key}"))?,
    ))
}

/// Publish a release: upload missing blobs, write the manifest, then swap the
/// pointer. The pointer is never written if an upload fails.
pub fn publish(release: &Release, dir: &Path, config: &Config) -> Result<PublishSummary> {
    let started = Instant::now();
    let previous = current_release(config)?;
    if let Some(previous) = &previous
        && previous.release == release.release
    {
        return Ok(PublishSummary {
            release: release.release.clone(),
            files: release.files.len(),
            uploaded_blobs: 0,
            skipped_blobs: release.files.len(),
            pointer_written: false,
            bytes_uploaded: 0,
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let (bucket, credentials) = config.s3()?;
    let existing: HashSet<String> = previous
        .as_ref()
        .map(|release| {
            release
                .files
                .iter()
                .map(|file| file.sha256.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let pending: Vec<&ReleaseFile> = release
        .files
        .iter()
        .filter(|file| !existing.contains(&file.sha256) && seen.insert(file.sha256.clone()))
        .collect();

    upload_blobs(&bucket, &credentials, dir, config, &pending)?;
    write_release(release, config)?;

    Ok(PublishSummary {
        release: release.release.clone(),
        files: release.files.len(),
        uploaded_blobs: pending.len(),
        skipped_blobs: release.files.len() - pending.len(),
        pointer_written: true,
        bytes_uploaded: pending.iter().map(|file| file.bytes).sum(),
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// Write the immutable manifest, then the pointer. The pointer goes last so a
/// half-published release never serves.
fn write_release(release: &Release, config: &Config) -> Result<()> {
    let (bucket, credentials) = config.s3()?;
    let agent = agent();
    let manifest_key = config.key(&format!("manifests/{}.json", release.release));
    put_bytes(
        &bucket,
        &credentials,
        &agent,
        &manifest_key,
        &serde_json::to_vec(release)?,
        "application/json; charset=utf-8",
    )?;
    put_bytes(
        &bucket,
        &credentials,
        &agent,
        &config.key("current.json"),
        &serde_json::to_vec(&pointer(release))?,
        "application/json; charset=utf-8",
    )?;
    Ok(())
}

fn upload_blobs(
    bucket: &Bucket,
    credentials: &Credentials,
    dir: &Path,
    config: &Config,
    pending: &[&ReleaseFile],
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let failures = Mutex::new(Vec::<String>::new());
    let index = AtomicUsize::new(0);
    let workers = 16usize.min(pending.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let agent = agent();
                loop {
                    let at = index.fetch_add(1, Ordering::Relaxed);
                    if at >= pending.len() {
                        break;
                    }
                    let file = pending[at];
                    let path: PathBuf = dir.join(&file.path);
                    let bytes = match std::fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            failures
                                .lock()
                                .unwrap()
                                .push(format!("{}: {error}", file.path));
                            continue;
                        }
                    };
                    let key = config.key(&format!("blobs/{}", file.sha256));
                    let mut last = String::new();
                    let mut done = false;
                    for attempt in 1..=3u64 {
                        match put_bytes(
                            bucket,
                            credentials,
                            &agent,
                            &key,
                            &bytes,
                            &file.content_type,
                        ) {
                            Ok(()) => {
                                done = true;
                                break;
                            }
                            Err(error) => {
                                last = error.to_string();
                                std::thread::sleep(Duration::from_millis(250 * attempt));
                            }
                        }
                    }
                    if !done {
                        failures
                            .lock()
                            .unwrap()
                            .push(format!("{}: {last}", file.path));
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap_or_default();
    if !failures.is_empty() {
        bail!(
            "{} of {} blobs failed (first: {})",
            failures.len(),
            pending.len(),
            failures[0]
        );
    }
    Ok(())
}

/// Point the site at an existing release manifest (rollback or promotion).
pub fn rollback(config: &Config, release_id: &str) -> Result<PublishSummary> {
    let (bucket, credentials) = config.s3()?;
    let agent = agent();
    let manifest_key = config.key(&format!("manifests/{release_id}.json"));
    let Some(bytes) = get_bytes(&bucket, &credentials, &agent, &manifest_key)? else {
        bail!("no manifest for release {release_id}");
    };
    let release: Release = serde_json::from_slice(&bytes).context("parse the release manifest")?;
    put_bytes(
        &bucket,
        &credentials,
        &agent,
        &config.key("current.json"),
        &serde_json::to_vec(&pointer(&release))?,
        "application/json; charset=utf-8",
    )?;
    Ok(PublishSummary {
        release: release.release.clone(),
        files: release.files.len(),
        uploaded_blobs: 0,
        skipped_blobs: release.files.len(),
        pointer_written: true,
        bytes_uploaded: 0,
        elapsed_ms: 0,
    })
}

// ---------------------------------------------------------------------------
// Retention
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct GcOptions {
    /// Releases to keep, including the current one. Clamped to at least one.
    pub keep: usize,
    /// A blob younger than this is never deleted, even unreferenced: an
    /// in-flight publish uploads its blobs before it writes the manifest.
    pub grace: Duration,
    pub dry_run: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            keep: 5,
            grace: Duration::from_secs(86_400),
            dry_run: true,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct GcSummary {
    pub keep: usize,
    pub kept_manifests: usize,
    pub manifests_deleted: usize,
    pub blobs_deleted: usize,
    pub blobs_kept: usize,
    pub bytes_freed: u64,
    pub dry_run: bool,
    pub elapsed_ms: u128,
}

/// The release ids a GC keeps: the current release plus the newest others.
pub fn retained_manifests(
    current: Option<&str>,
    releases: &[(String, u64)],
    keep: usize,
) -> HashSet<String> {
    let keep = keep.max(1);
    let mut ordered: Vec<&(String, u64)> = releases.iter().collect();
    ordered.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let mut retained: HashSet<String> = ordered
        .iter()
        .take(keep)
        .map(|(id, _)| id.clone())
        .collect();
    if let Some(current) = current {
        retained.insert(current.to_string());
    }
    retained
}

/// Unreferenced blobs older than the cutoff. Entries are (hash, bytes, modified).
pub fn deletable_blobs(
    referenced: &HashSet<String>,
    blobs: &[(String, u64, u64)],
    cutoff: u64,
) -> Vec<(String, u64)> {
    blobs
        .iter()
        .filter(|(hash, _, modified)| *modified < cutoff && !referenced.contains(hash))
        .map(|(hash, bytes, _)| (hash.clone(), *bytes))
        .collect()
}

struct ListedObject {
    key: String,
    size: u64,
    modified: u64,
}

fn list_prefix(
    bucket: &Bucket,
    credentials: &Credentials,
    agent: &ureq::Agent,
    prefix: &str,
) -> Result<Vec<ListedObject>> {
    let mut listed = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut action = bucket.list_objects_v2(Some(credentials));
        action.with_prefix(prefix.to_string());
        if let Some(token) = &token {
            action.with_continuation_token(token.clone());
        }
        let url = action.sign(Duration::from_secs(600));
        let body = agent
            .get(url.as_str())
            .call()
            .with_context(|| format!("list {prefix}"))?
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_to_string()
            .with_context(|| format!("read the {prefix} listing"))?;
        let parsed = rusty_s3::actions::ListObjectsV2::parse_response(&body)
            .with_context(|| format!("parse the {prefix} listing"))?;
        for content in parsed.contents {
            let modified = content
                .last_modified
                .as_deref()
                .and_then(|value| {
                    time::OffsetDateTime::parse(
                        value,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .ok()
                })
                .map(|value| value.unix_timestamp().max(0) as u64)
                .unwrap_or(0);
            listed.push(ListedObject {
                key: content.key,
                size: content.size.unwrap_or(0),
                modified,
            });
        }
        token = parsed.next_continuation_token;
        if token.is_none() {
            return Ok(listed);
        }
    }
}

fn delete_keys(bucket: &Bucket, credentials: &Credentials, keys: Vec<String>) -> Result<usize> {
    if keys.is_empty() {
        return Ok(0);
    }
    let failures = Mutex::new(Vec::<String>::new());
    let index = AtomicUsize::new(0);
    let workers = 16usize.min(keys.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let agent = agent();
                loop {
                    let at = index.fetch_add(1, Ordering::Relaxed);
                    if at >= keys.len() {
                        break;
                    }
                    let action = bucket.delete_object(Some(credentials), &keys[at]);
                    let url = action.sign(Duration::from_secs(600));
                    let result = agent.delete(url.as_str()).call();
                    match result {
                        Ok(response) if (200..300).contains(&response.status().as_u16()) => {}
                        Ok(response) => failures.lock().unwrap().push(format!(
                            "{}: HTTP {}",
                            keys[at],
                            response.status()
                        )),
                        Err(error) => failures
                            .lock()
                            .unwrap()
                            .push(format!("{}: {error}", keys[at])),
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap_or_default();
    if !failures.is_empty() {
        bail!(
            "{} of {} deletes failed (first: {})",
            failures.len(),
            keys.len(),
            failures[0]
        );
    }
    Ok(keys.len())
}

/// Delete blobs no retained release references and manifests past retention.
///
/// The current release is always kept. A blob is only deleted when it is
/// unreferenced *and* older than `options.grace`, so a publish that has
/// uploaded blobs but not yet written its manifest cannot lose them.
pub fn gc(config: &Config, options: &GcOptions) -> Result<GcSummary> {
    let started = Instant::now();
    let (bucket, credentials) = config.s3()?;
    let agent = agent();
    let manifests = list_prefix(&bucket, &credentials, &agent, &config.key("manifests/"))?;
    let mut releases: Vec<(String, u64)> = Vec::new();
    let mut files_by_release: HashMap<String, Vec<ReleaseFile>> = HashMap::new();
    for object in &manifests {
        let Some(id) = object
            .key
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        if let Some(bytes) = get_bytes(&bucket, &credentials, &agent, &object.key)? {
            let release: Release = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse manifest {}", object.key))?;
            releases.push((id.to_string(), release.created));
            files_by_release.insert(id.to_string(), release.files);
        }
    }
    let current = current_release(config)?.map(|release| release.release);
    let retained = retained_manifests(current.as_deref(), &releases, options.keep);
    let stale_manifests: Vec<String> = manifests
        .iter()
        .filter(|object| {
            object
                .key
                .rsplit('/')
                .next()
                .and_then(|name| name.strip_suffix(".json"))
                .map(|id| !retained.contains(id))
                .unwrap_or(false)
        })
        .map(|object| object.key.clone())
        .collect();
    let mut referenced: HashSet<String> = HashSet::new();
    for id in &retained {
        if let Some(files) = files_by_release.get(id) {
            for file in files {
                referenced.insert(file.sha256.clone());
            }
        }
    }
    let blobs = list_prefix(&bucket, &credentials, &agent, &config.key("blobs/"))?;
    let inventory: Vec<(String, u64, u64)> = blobs
        .iter()
        .filter_map(|object| {
            object
                .key
                .rsplit('/')
                .next()
                .map(|hash| (hash.to_string(), object.size, object.modified))
        })
        .collect();
    let cutoff = now_seconds().saturating_sub(options.grace.as_secs());
    let deletable = deletable_blobs(&referenced, &inventory, cutoff);
    let bytes_freed: u64 = deletable.iter().map(|(_, bytes)| bytes).sum();
    let blobs_kept = inventory.len().saturating_sub(deletable.len());
    let mut manifests_deleted = 0usize;
    let mut blobs_deleted = 0usize;
    if !options.dry_run {
        manifests_deleted = delete_keys(&bucket, &credentials, stale_manifests)?;
        let keys: Vec<String> = deletable
            .iter()
            .map(|(hash, _)| config.key(&format!("blobs/{hash}")))
            .collect();
        blobs_deleted = delete_keys(&bucket, &credentials, keys)?;
    }
    Ok(GcSummary {
        keep: options.keep.max(1),
        kept_manifests: retained.len(),
        manifests_deleted,
        blobs_deleted,
        blobs_kept,
        bytes_freed,
        dry_run: options.dry_run,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, sha: &str) -> ReleaseFile {
        ReleaseFile {
            path: path.to_string(),
            sha256: sha.to_string(),
            bytes: 1,
            content_type: "text/plain".to_string(),
        }
    }

    #[test]
    fn release_id_is_order_independent_and_content_addressed() {
        let left = vec![file("b.html", "2"), file("a.html", "1")];
        let right = vec![file("a.html", "1"), file("b.html", "2")];
        assert_eq!(release_id(&left), release_id(&right));
        let changed = vec![file("a.html", "1"), file("b.html", "3")];
        assert_ne!(release_id(&left), release_id(&changed));
        let mut typed = left.clone();
        typed[0].content_type = "font/woff2".to_string();
        assert_ne!(release_id(&left), release_id(&typed));
        assert_eq!(release_id(&left).len(), 64);
    }

    #[test]
    fn release_from_dir_hashes_files_and_skips_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("books/x")).unwrap();
        std::fs::write(dir.path().join("index.html"), b"<h1>hi</h1>").unwrap();
        std::fs::write(dir.path().join("books/x/index.html"), b"<h1>x</h1>").unwrap();
        std::fs::write(dir.path().join("_redirects"), b"/a /b 301\n").unwrap();
        std::fs::write(dir.path().join("site-manifest.json"), b"{}").unwrap();
        let release = release_from_dir(dir.path()).unwrap();
        assert_eq!(release.files.len(), 3);
        assert!(
            release
                .files
                .iter()
                .all(|file| file.path != "site-manifest.json")
        );
        let index = release
            .files
            .iter()
            .find(|file| file.path == "index.html")
            .unwrap();
        assert_eq!(index.content_type, "text/html; charset=utf-8");
        assert_eq!(index.sha256, sha256_hex(b"<h1>hi</h1>"));
        assert_eq!(release_id(&release.files), release.release);
    }

    #[test]
    fn content_types_cover_the_export() {
        assert_eq!(
            content_type("sitemap.xml"),
            "application/xml; charset=utf-8"
        );
        assert_eq!(
            content_type("catalog.json"),
            "application/json; charset=utf-8"
        );
        assert_eq!(content_type("_redirects"), "application/octet-stream");
        assert_eq!(content_type("fonts/x.woff2"), "font/woff2");
    }

    #[test]
    fn blob_plan_skips_known_blobs_and_keeps_one_entry_per_path() {
        let mut existing = HashSet::new();
        existing.insert(sha256_hex(b"shared"));
        let mut plan = BlobPlan::with_existing(existing);

        // A blob the current release already has is not uploaded again.
        assert_eq!(plan.record("a.html", b"shared"), None);
        // New content is uploaded once, even when a second page shares it.
        let fresh = plan.record("b.html", b"<h1>b</h1>").unwrap();
        assert_eq!(fresh, sha256_hex(b"<h1>b</h1>"));
        assert_eq!(plan.record("c.html", b"<h1>b</h1>"), None);
        // Re-emitting a path replaces its entry instead of duplicating it.
        plan.record("c.html", b"<h1>c</h1>");

        let files = plan.into_files();
        assert_eq!(files.len(), 3);
        assert_eq!(
            files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a.html", "b.html", "c.html"]
        );
        let c = files.iter().find(|file| file.path == "c.html").unwrap();
        assert_eq!(c.sha256, sha256_hex(b"<h1>c</h1>"));
        assert_eq!(c.content_type, "text/html; charset=utf-8");
        assert_eq!(files.iter().find(|f| f.path == "a.html").unwrap().bytes, 6);
    }

    #[test]
    fn retention_always_keeps_the_current_release() {
        let releases = vec![
            ("old".to_string(), 100),
            ("current".to_string(), 200),
            ("new".to_string(), 300),
        ];
        let kept = retained_manifests(Some("current"), &releases, 2);
        assert_eq!(kept.len(), 2);
        assert!(kept.contains("new") && kept.contains("current"));
        assert!(!kept.contains("old"));

        let kept = retained_manifests(Some("old"), &releases, 1);
        assert_eq!(kept.len(), 2);
        assert!(kept.contains("new") && kept.contains("old"));

        // A current release missing from the listing is still kept.
        let kept = retained_manifests(Some("unlisted"), &[], 3);
        assert_eq!(kept.len(), 1);
        assert!(kept.contains("unlisted"));
    }

    #[test]
    fn gc_deletes_only_unreferenced_blobs_past_the_grace_period() {
        let referenced: HashSet<String> = ["kept".to_string()].into_iter().collect();
        let blobs = vec![
            ("kept".to_string(), 10, 0),
            ("young".to_string(), 20, 500),
            ("old".to_string(), 30, 100),
        ];
        let deletable = deletable_blobs(&referenced, &blobs, 200);
        assert_eq!(deletable, vec![("old".to_string(), 30)]);
    }
}
