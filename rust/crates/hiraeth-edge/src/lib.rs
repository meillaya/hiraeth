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
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_PREFIX: &str = "site";
const MANIFEST_FILE: &str = "site-manifest.json";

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
    let agent = agent();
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
}
