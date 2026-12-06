//! Content-addressed local cover cache.
//!
//! Cache names are derived from the canonical source URL, never from request
//! input. Every write is atomic (same-directory temporary file plus rename) and
//! idempotent: writing bytes that already exist is a zero-write success. The
//! cache is deliberately flat so the public URL builder and object-store key
//! stay one-to-one with the file name.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use sha2::{Digest, Sha256};
use url::Url;

/// Same-origin prefix the browser uses for cached covers.
pub const CACHE_URL_PREFIX: &str = "/covers/cache/";
/// Durable-store key prefix; matches the public URL path without the leading `/`.
pub const CACHE_OBJECT_PREFIX: &str = "covers/cache/";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors raised by cache layout, validation, and pruning operations.
#[derive(Debug)]
pub enum CacheError {
    InvalidSourceUrl { source_url: String, reason: String },
    UnsafeName(String),
    UnsafePath(PathBuf),
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSourceUrl { source_url, reason } => {
                write!(f, "invalid cover source URL {source_url:?}: {reason}")
            }
            Self::UnsafeName(name) => write!(f, "unsafe cover cache name {name:?}"),
            Self::UnsafePath(path) => {
                write!(f, "unsafe cover cache path {}", path.display())
            }
            Self::Io { path, source } => {
                write!(f, "cover cache I/O at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidSourceUrl { .. } | Self::UnsafeName(_) | Self::UnsafePath(_) => None,
        }
    }
}

fn io_error(path: impl Into<PathBuf>, source: io::Error) -> CacheError {
    CacheError::Io {
        path: path.into(),
        source,
    }
}

/// Lowercase hexadecimal SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

/// Returns the canonical source URL used for content addressing.
///
/// The URL crate lowercases the scheme and host, removes default ports, and
/// resolves the path; the fragment is dropped because it never selects bytes.
/// The query survives because CDN URLs can use it to address a different image.
/// Only credential-free HTTPS URLs are cacheable.
pub fn canonical_source_url(source_url: &str) -> Result<String, CacheError> {
    let trimmed = source_url.trim();
    if trimmed.is_empty() {
        return Err(CacheError::InvalidSourceUrl {
            source_url: source_url.to_owned(),
            reason: "URL is empty".to_owned(),
        });
    }

    let mut url = Url::parse(trimmed).map_err(|error| CacheError::InvalidSourceUrl {
        source_url: source_url.to_owned(),
        reason: error.to_string(),
    })?;

    if url.scheme() != "https" {
        return Err(CacheError::InvalidSourceUrl {
            source_url: source_url.to_owned(),
            reason: "source URL must use HTTPS".to_owned(),
        });
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(CacheError::InvalidSourceUrl {
            source_url: source_url.to_owned(),
            reason: "source URL has no host".to_owned(),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CacheError::InvalidSourceUrl {
            source_url: source_url.to_owned(),
            reason: "source URL must not contain credentials".to_owned(),
        });
    }

    url.set_fragment(None);
    Ok(url.to_string())
}

/// Cache name for the original image addressed by `source_url`.
///
/// Example: `covers/cache/<sha256>.jpg` -> name `<sha256>.jpg`.
pub fn original_name(source_url: &str) -> Result<String, CacheError> {
    let canonical = canonical_source_url(source_url)?;
    let key = sha256_hex(canonical.as_bytes());
    Ok(format!("{key}.{}", extension_from_source_url(&canonical)))
}

/// Returns the SHA-256 content key for a source URL.
pub fn content_key(source_url: &str) -> Result<String, CacheError> {
    Ok(sha256_hex(canonical_source_url(source_url)?.as_bytes()))
}

/// Validates a single cache file name.
///
/// Names are one path component, ASCII-only, and limited to the characters the
/// cache itself generates. This rejects `..`, slashes, backslashes, percent
/// escapes, NUL/control bytes, and any other traversal or URL ambiguity.
pub fn validate_name(name: &str) -> Result<(), CacheError> {
    let valid = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));

    if valid {
        Ok(())
    } else {
        Err(CacheError::UnsafeName(name.to_owned()))
    }
}

/// Returns a validated path under `root` for `name`.
pub fn checked_path(root: &Path, name: &str) -> Result<PathBuf, CacheError> {
    validate_name(name)?;
    let path = root.join(name);
    if path.file_name().and_then(|value| value.to_str()) != Some(name) {
        return Err(CacheError::UnsafePath(path));
    }
    Ok(path)
}

fn extension_from_source_url(source_url: &str) -> &'static str {
    let extension = Url::parse(source_url)
        .ok()
        .and_then(|url| {
            Path::new(url.path())
                .extension()
                .and_then(|value| value.to_str())
                .map(str::to_ascii_lowercase)
        })
        .unwrap_or_default();

    match extension.as_str() {
        "jpg" | "jpeg" => "jpg",
        "png" => "png",
        "webp" => "webp",
        "gif" => "gif",
        _ => "img",
    }
}

/// MIME type for a cache file name.
#[must_use]
pub fn content_type_for_name(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    }
}

/// A file after an atomic, idempotent write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenFile {
    pub name: String,
    pub path: PathBuf,
    pub public_url: String,
    pub object_key: String,
    pub sha256: String,
    pub bytes: u64,
    /// False when identical bytes were already present (a zero-write success).
    pub written: bool,
}

/// Result of storing an original image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredOriginal {
    pub source_url: String,
    pub source_key: String,
    pub file: WrittenFile,
}

/// One file discovered while auditing or pruning the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Result of pruning the cache to a byte budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub deleted_files: usize,
    pub deleted_bytes: u64,
    pub failed_deletes: usize,
    pub target_bytes: u64,
}

/// A flat, content-addressed local cache rooted at a directory.
#[derive(Debug, Clone)]
pub struct CoverCache {
    root: PathBuf,
}

impl CoverCache {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Canonical source URL used for the cache key.
    pub fn canonical_source_url(&self, source_url: &str) -> Result<String, CacheError> {
        canonical_source_url(source_url)
    }

    /// Content key for `source_url`.
    pub fn content_key(&self, source_url: &str) -> Result<String, CacheError> {
        content_key(source_url)
    }

    /// Cache name for the original image addressed by `source_url`.
    pub fn original_name(&self, source_url: &str) -> Result<String, CacheError> {
        original_name(source_url)
    }

    /// Cache path for the original image addressed by `source_url`.
    pub fn original_path(&self, source_url: &str) -> Result<PathBuf, CacheError> {
        checked_path(&self.root, &self.original_name(source_url)?)
    }

    /// Same-origin public URL for `name`.
    pub fn public_url(&self, name: &str) -> Result<String, CacheError> {
        validate_name(name)?;
        Ok(format!("{CACHE_URL_PREFIX}{name}"))
    }

    /// Durable-store key for `name`.
    pub fn object_key(&self, name: &str) -> Result<String, CacheError> {
        validate_name(name)?;
        Ok(format!("{CACHE_OBJECT_PREFIX}{name}"))
    }

    /// Cache path for `name` without creating anything.
    pub fn path_for_name(&self, name: &str) -> Result<PathBuf, CacheError> {
        checked_path(&self.root, name)
    }

    /// Writes an original image atomically and idempotently.
    pub fn store_original(
        &self,
        source_url: &str,
        bytes: &[u8],
    ) -> Result<StoredOriginal, CacheError> {
        let canonical = canonical_source_url(source_url)?;
        let source_key = sha256_hex(canonical.as_bytes());
        let name = self.original_name(&canonical)?;
        let file = self.write_named(&name, bytes)?;
        Ok(StoredOriginal {
            source_url: source_url.to_owned(),
            source_key,
            file,
        })
    }

    /// Reads a cached original image, if it exists.
    pub fn read_original(&self, source_url: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let name = self.original_name(source_url)?;
        self.read_named(&name)
    }

    /// Writes `bytes` under a validated cache `name`.
    ///
    /// The temporary file lives in the same directory so `rename` is atomic on
    /// the same filesystem. A pre-existing identical file is left untouched.
    pub fn write_named(&self, name: &str, bytes: &[u8]) -> Result<WrittenFile, CacheError> {
        validate_name(name)?;
        let root = self.ensure_root()?;
        let path = checked_path(&root, name)?;
        let content_hash = sha256_hex(bytes);

        if let Some(existing) = existing_file_hash(&path)?
            && existing.0 == content_hash
            && existing.1 == bytes.len() as u64
        {
            return Ok(self.written_file(name, &path, content_hash, bytes.len() as u64, false));
        }

        let (temporary_path, mut temporary_file) = self.create_temporary(&root, name)?;
        let write_result = (|| -> io::Result<()> {
            temporary_file.write_all(bytes)?;
            temporary_file.sync_all()?;
            Ok(())
        })();

        if let Err(error) = write_result {
            drop(temporary_file);
            let _ = fs::remove_file(&temporary_path);
            return Err(io_error(&temporary_path, error));
        }
        drop(temporary_file);

        if let Err(error) = fs::rename(&temporary_path, &path) {
            let _ = fs::remove_file(&temporary_path);
            return Err(io_error(&path, error));
        }

        // Persist the directory entry where the platform supports it. Failure
        // here is not a cache correctness failure, so it is best-effort.
        if let Ok(directory) = File::open(&root) {
            let _ = directory.sync_all();
        }

        Ok(self.written_file(name, &path, content_hash, bytes.len() as u64, true))
    }

    /// Reads a cache file by validated name.
    pub fn read_named(&self, name: &str) -> Result<Option<Vec<u8>>, CacheError> {
        validate_name(name)?;
        let path = self.path_for_name(name)?;
        let Some(metadata) = symlink_metadata(&path)? else {
            return Ok(None);
        };
        if metadata.file_type().is_symlink() {
            return Err(CacheError::UnsafePath(path));
        }
        if !metadata.is_file() {
            return Err(CacheError::UnsafePath(path));
        }

        fs::read(&path)
            .map(Some)
            .map_err(|error| io_error(path, error))
    }

    /// Lists every regular file below the cache root.
    pub fn list_files(&self) -> Result<Vec<CacheEntry>, CacheError> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let root = fs::canonicalize(&self.root).map_err(|error| io_error(&self.root, error))?;
        let mut entries = Vec::new();
        collect_files(&root, &mut entries)?;
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    /// Total bytes currently stored in the cache.
    pub fn total_bytes(&self) -> Result<u64, CacheError> {
        Ok(self.list_files()?.iter().map(|entry| entry.size).sum())
    }

    /// Deletes oldest files until the cache fits `max_bytes`.
    ///
    /// Deletion stops at 80% of the cap, matching the runtime pruner's headroom,
    /// so a busy cache does not prune on every write. Files with identical
    /// mtimes are ordered by path for a deterministic result.
    pub fn prune_to_bytes(&self, max_bytes: u64) -> Result<PruneReport, CacheError> {
        let mut entries = self.list_files()?;
        let before_bytes: u64 = entries.iter().map(|entry| entry.size).sum();
        let target_bytes = max_bytes.saturating_mul(8) / 10;

        if before_bytes <= max_bytes {
            return Ok(PruneReport {
                before_bytes,
                after_bytes: before_bytes,
                deleted_files: 0,
                deleted_bytes: 0,
                failed_deletes: 0,
                target_bytes,
            });
        }

        entries.sort_by(|left, right| {
            left.modified
                .cmp(&right.modified)
                .then_with(|| left.path.cmp(&right.path))
        });

        let mut remaining = before_bytes;
        let mut deleted_files = 0;
        let mut deleted_bytes = 0;
        let mut failed_deletes = 0;

        for entry in entries {
            if remaining <= target_bytes {
                break;
            }
            match fs::remove_file(&entry.path) {
                Ok(()) => {
                    remaining = remaining.saturating_sub(entry.size);
                    deleted_files += 1;
                    deleted_bytes += entry.size;
                }
                Err(_) => failed_deletes += 1,
            }
        }

        Ok(PruneReport {
            before_bytes,
            after_bytes: remaining,
            deleted_files,
            deleted_bytes,
            failed_deletes,
            target_bytes,
        })
    }

    fn ensure_root(&self) -> Result<PathBuf, CacheError> {
        fs::create_dir_all(&self.root).map_err(|error| io_error(&self.root, error))?;
        fs::canonicalize(&self.root).map_err(|error| io_error(&self.root, error))
    }

    fn written_file(
        &self,
        name: &str,
        path: &Path,
        sha256: String,
        bytes: u64,
        written: bool,
    ) -> WrittenFile {
        WrittenFile {
            name: name.to_owned(),
            path: path.to_path_buf(),
            public_url: format!("{CACHE_URL_PREFIX}{name}"),
            object_key: format!("{CACHE_OBJECT_PREFIX}{name}"),
            sha256,
            bytes,
            written,
        }
    }

    fn create_temporary(&self, root: &Path, name: &str) -> Result<(PathBuf, File), CacheError> {
        for _attempt in 0..8 {
            let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temporary_name = format!(".{name}.tmp-{}-{sequence}", std::process::id());
            let path = root.join(temporary_name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io_error(path, error)),
            }
        }

        Err(CacheError::UnsafePath(root.join(name)))
    }

    /// Name for a responsive variant: `<source-key>-<width>w-<content-hash>.<ext>`.
    pub fn variant_name(
        source_key: &str,
        width: u32,
        content_hash: &str,
        extension: &str,
    ) -> Result<String, CacheError> {
        if !is_sha256_hex(source_key) || !is_sha256_hex(content_hash) {
            return Err(CacheError::UnsafeName(format!(
                "{source_key}-{width}w-{content_hash}.{extension}"
            )));
        }
        if width == 0 || width > 10_000 || !matches!(extension, "webp" | "jpg") {
            return Err(CacheError::UnsafeName(format!(
                "{source_key}-{width}w-{content_hash}.{extension}"
            )));
        }
        Ok(format!("{source_key}-{width}w-{content_hash}.{extension}"))
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn symlink_metadata(path: &Path) -> Result<Option<fs::Metadata>, CacheError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, error)),
    }
}

fn existing_file_hash(path: &Path) -> Result<Option<(String, u64)>, CacheError> {
    let Some(metadata) = symlink_metadata(path)? else {
        return Ok(None);
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(CacheError::UnsafePath(path.to_path_buf()));
    }

    let mut file = File::open(path).map_err(|error| io_error(path, error))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| io_error(path, error))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        total += read as u64;
    }
    Ok(Some((hex(&digest.finalize()), total)))
}

fn collect_files(directory: &Path, entries: &mut Vec<CacheEntry>) -> Result<(), CacheError> {
    let read_dir = fs::read_dir(directory).map_err(|error| io_error(directory, error))?;
    for entry in read_dir {
        let entry = entry.map_err(|error| io_error(directory, error))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| io_error(&path, error))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_files(&path, entries)?;
        } else if file_type.is_file() {
            let metadata = entry.metadata().map_err(|error| io_error(&path, error))?;
            entries.push(CacheEntry {
                path,
                size: metadata.len(),
                modified: metadata.modified().ok(),
            });
        }
    }
    Ok(())
}

/// Bounded memory of durable-store misses.
///
/// This is the boundary the proxy uses so a cold replica does not pay for the
/// same absent object on every page view. A successful write or delete calls
/// [`MissCache::forget`], making the next lookup fresh.
#[derive(Debug, Clone)]
pub struct MissCache {
    ttl: Duration,
    max_entries: usize,
    entries: HashMap<String, Instant>,
}

impl Default for MissCache {
    fn default() -> Self {
        Self::new(Duration::from_secs(60), 5_000)
    }
}

impl MissCache {
    #[must_use]
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries,
            entries: HashMap::new(),
        }
    }

    #[must_use]
    pub fn known_missing(&self, key: &str) -> bool {
        self.entries
            .get(key)
            .is_some_and(|expires_at| *expires_at > Instant::now())
    }

    pub fn remember_missing(&mut self, key: impl Into<String>) {
        if self.max_entries == 0 {
            return;
        }
        let now = Instant::now();
        self.entries.retain(|_, expires_at| *expires_at > now);
        if self.entries.len() >= self.max_entries {
            self.entries.clear();
        }
        self.entries.insert(key.into(), now + self.ttl);
    }

    pub fn forget(&mut self, key: &str) {
        self.entries.remove(key);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{FileTimes, OpenOptions};
    use std::thread;
    use tempfile::tempdir;

    const SOURCE: &str = "https://Covers.Example.test:443/a/book.jpg?size=large#fragment";

    #[test]
    fn canonical_url_and_content_key_are_stable() {
        let canonical = canonical_source_url(SOURCE).expect("valid HTTPS URL");
        assert_eq!(
            canonical,
            "https://covers.example.test/a/book.jpg?size=large"
        );

        let variant = "https://covers.example.test/a/book.jpg?size=large";
        assert_eq!(content_key(SOURCE).unwrap(), content_key(variant).unwrap());
        assert_eq!(content_key(SOURCE).unwrap().len(), 64);
        assert_ne!(
            content_key(SOURCE).unwrap(),
            content_key("https://covers.example.test/a/book.jpg?size=small").unwrap()
        );
    }

    #[test]
    fn rejects_non_https_and_credentialed_source_urls() {
        assert!(canonical_source_url("http://covers.example.test/a.jpg").is_err());
        assert!(canonical_source_url("https://user:pass@covers.example.test/a.jpg").is_err());
        assert!(canonical_source_url("not a url").is_err());
        assert!(canonical_source_url("").is_err());
    }

    #[test]
    fn original_layout_and_public_url_are_content_addressed() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let name = cache.original_name(SOURCE).unwrap();
        assert!(name.ends_with(".jpg"));
        assert_eq!(name.len(), 64 + 4);
        assert_eq!(
            cache.public_url(&name).unwrap(),
            format!("/covers/cache/{name}")
        );
        assert_eq!(
            cache.object_key(&name).unwrap(),
            format!("covers/cache/{name}")
        );
        assert_eq!(cache.path_for_name(&name).unwrap(), root.path().join(&name));
    }

    #[test]
    fn writes_are_atomic_and_idempotent() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());

        let first = cache.store_original(SOURCE, b"first image").unwrap();
        assert!(first.file.written);
        assert_eq!(first.file.bytes, 11);
        assert_eq!(fs::read(&first.file.path).unwrap(), b"first image");

        let second = cache.store_original(SOURCE, b"first image").unwrap();
        assert!(!second.file.written);
        assert_eq!(second.file.sha256, first.file.sha256);

        let replaced = cache.store_original(SOURCE, b"second image").unwrap();
        assert!(replaced.file.written);
        assert_eq!(fs::read(&replaced.file.path).unwrap(), b"second image");

        let names: Vec<String> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "temporary files must be cleaned up");
        assert!(!names[0].contains(".tmp-"));
    }

    #[test]
    fn rejects_path_traversal_and_ambiguous_names() {
        for name in [
            "../escape.jpg",
            "a/b.jpg",
            "a\\b.jpg",
            "..",
            ".",
            ".hidden.jpg",
            "name%2fescape.jpg",
            "name with space.jpg",
            "",
        ] {
            assert!(validate_name(name).is_err(), "accepted {name:?}");
        }
        assert!(validate_name("0123456789abcdef.jpg").is_ok());
        assert!(CoverCache::new("/tmp").public_url("../x").is_err());
    }

    #[test]
    fn variant_names_are_validated_and_deterministic() {
        let source_key = "a".repeat(64);
        let content_hash = "b".repeat(64);
        let name = CoverCache::variant_name(&source_key, 400, &content_hash, "webp").unwrap();
        assert_eq!(name, format!("{source_key}-400w-{content_hash}.webp"));
        assert!(CoverCache::variant_name("short", 400, &content_hash, "webp").is_err());
        assert!(CoverCache::variant_name(&source_key, 0, &content_hash, "webp").is_err());
        assert!(CoverCache::variant_name(&source_key, 400, &content_hash, "gif").is_err());
    }

    #[test]
    fn reads_and_rejects_symlinks() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let name = cache.original_name(SOURCE).unwrap();
        let path = cache.path_for_name(&name).unwrap();
        assert!(cache.read_named(&name).unwrap().is_none());

        fs::write(&path, b"cached").unwrap();
        assert_eq!(cache.read_named(&name).unwrap().unwrap(), b"cached");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_name = format!("{}.link", "c".repeat(64));
            let link_path = cache.path_for_name(&link_name).unwrap();
            symlink(&path, &link_path).unwrap();
            assert!(matches!(
                cache.read_named(&link_name),
                Err(CacheError::UnsafePath(_))
            ));
        }
    }

    #[test]
    fn prunes_to_the_byte_budget_in_mtime_order() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        for index in 0..10_u64 {
            let name = format!("{index:02}.bin");
            let path = root.path().join(&name);
            fs::write(&path, vec![index as u8; 100]).unwrap();
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_times(
                FileTimes::new().set_modified(
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index),
                ),
            )
            .unwrap();
        }

        let report = cache.prune_to_bytes(500).unwrap();
        assert_eq!(report.before_bytes, 1_000);
        assert_eq!(report.target_bytes, 400);
        assert_eq!(report.after_bytes, 400);
        assert_eq!(report.deleted_files, 6);
        assert_eq!(report.deleted_bytes, 600);
        assert_eq!(cache.total_bytes().unwrap(), 400);

        for index in 0..6 {
            assert!(!root.path().join(format!("{index:02}.bin")).exists());
        }
        for index in 6..10 {
            assert!(root.path().join(format!("{index:02}.bin")).exists());
        }
    }

    #[test]
    fn pruning_below_the_budget_is_a_noop() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        fs::write(root.path().join("one.bin"), b"12345").unwrap();
        let report = cache.prune_to_bytes(10).unwrap();
        assert_eq!(report.deleted_files, 0);
        assert_eq!(report.after_bytes, 5);
        assert!(root.path().join("one.bin").exists());
    }

    #[test]
    fn miss_cache_expires_and_is_forgotten_on_writes() {
        let mut misses = MissCache::new(Duration::from_millis(20), 2);
        misses.remember_missing("covers/cache/a.jpg");
        assert!(misses.known_missing("covers/cache/a.jpg"));
        thread::sleep(Duration::from_millis(30));
        assert!(!misses.known_missing("covers/cache/a.jpg"));

        misses.remember_missing("a");
        misses.remember_missing("b");
        misses.remember_missing("c");
        assert_eq!(misses.len(), 1, "cache clears instead of growing unbounded");
        misses.forget("c");
        assert!(!misses.known_missing("c"));
    }
}
