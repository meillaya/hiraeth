//! Durable cover object stores.
//!
//! The local disk cache is disposable; [`S3Store`] is the durable origin used
//! with Cloudflare R2. Keys match public URL paths (`covers/cache/...`).
//! Requests are signed with AWS Signature Version 4 through `rusty-s3` and sent
//! with `ureq`; the request builders are unit-tested without a network.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusty_s3::actions::{ListObjectsV2, S3Action};
use rusty_s3::{Bucket, Credentials, UrlStyle};
use url::Url;

use crate::cache::sha256_hex;

/// Environment names shared with the Elixir deployment.
pub const R2_ENDPOINT_ENV: &str = "R2_ENDPOINT";
pub const R2_BUCKET_ENV: &str = "R2_BUCKET";
pub const R2_ACCESS_KEY_ID_ENV: &str = "R2_ACCESS_KEY_ID";
pub const R2_SECRET_ACCESS_KEY_ENV: &str = "R2_SECRET_ACCESS_KEY";
pub const R2_REGION_ENV: &str = "R2_REGION";

const DEFAULT_REGION: &str = "auto";
const DEFAULT_PRESIGN_SECS: u64 = 15 * 60;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors raised by durable-store operations.
#[derive(Debug)]
pub enum StoreError {
    NotConfigured,
    InvalidKey(String),
    InvalidConfig(String),
    Io { path: PathBuf, source: io::Error },
    Http(String),
    Protocol(String),
    Signature(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("cover object store is not configured"),
            Self::InvalidKey(key) => write!(f, "invalid cover object key {key:?}"),
            Self::InvalidConfig(reason) => write!(f, "invalid cover store config: {reason}"),
            Self::Io { path, source } => {
                write!(f, "cover store I/O at {}: {source}", path.display())
            }
            Self::Http(reason) => write!(f, "cover store HTTP error: {reason}"),
            Self::Protocol(reason) => write!(f, "cover store protocol error: {reason}"),
            Self::Signature(reason) => write!(f, "cover store signature error: {reason}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_error(path: impl Into<PathBuf>, source: io::Error) -> StoreError {
    StoreError::Io {
        path: path.into(),
        source,
    }
}

/// Metadata for one durable object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMetadata {
    pub key: String,
    pub size: u64,
    pub etag: Option<String>,
}

/// The durable half of the cover cache.
pub trait CoverStore: Send + Sync {
    /// True when the adapter can accept writes.
    fn configured(&self) -> bool;

    /// Returns metadata without downloading the body, or `None` when absent.
    fn head(&self, key: &str) -> Result<Option<ObjectMetadata>, StoreError>;

    /// Returns an object body, or `None` when absent.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError>;

    /// Writes an object, replacing any existing bytes.
    fn put(&self, key: &str, body: &[u8], content_type: &str) -> Result<(), StoreError>;

    /// Deletes an object. Missing objects are not an error.
    fn delete(&self, key: &str) -> Result<(), StoreError>;

    /// Lists objects under a prefix (the manifest used by backfill and audit).
    fn list_manifest(&self, prefix: &str) -> Result<Vec<ObjectMetadata>, StoreError>;
}

/// Validates one durable object key: one relative, slash-separated path.
pub fn validate_object_key(key: &str) -> Result<(), StoreError> {
    if key.is_empty()
        || key.len() > 1024
        || key.starts_with('/')
        || key.ends_with('/')
        || key.contains("//")
        || key.contains('\\')
        || key.contains("..")
        || key
            .bytes()
            .any(|byte| byte.is_ascii_control() || matches!(byte, b'?' | b'#' | b'%'))
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(StoreError::InvalidKey(key.to_owned()));
    }

    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(StoreError::InvalidKey(key.to_owned()));
        }
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> Result<(), StoreError> {
    if prefix.is_empty() {
        return Ok(());
    }
    if prefix.starts_with('/')
        || prefix.contains("//")
        || prefix.contains('\\')
        || prefix.contains("..")
        || prefix
            .bytes()
            .any(|byte| byte.is_ascii_control() || matches!(byte, b'?' | b'#' | b'%'))
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(StoreError::InvalidKey(prefix.to_owned()));
    }
    Ok(())
}

/// Filesystem-backed store used by tests, local development, and single-node
/// deployments. It mirrors the S3 key layout exactly.
#[derive(Debug, Clone)]
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, key: &str) -> Result<PathBuf, StoreError> {
        validate_object_key(key)?;
        let mut path = self.root.clone();
        for segment in key.split('/') {
            path.push(segment);
        }
        Ok(path)
    }

    fn ensure_root(&self) -> Result<PathBuf, StoreError> {
        fs::create_dir_all(&self.root).map_err(|error| io_error(&self.root, error))?;
        fs::canonicalize(&self.root).map_err(|error| io_error(&self.root, error))
    }
}

impl CoverStore for LocalStore {
    fn configured(&self) -> bool {
        true
    }

    fn head(&self, key: &str) -> Result<Option<ObjectMetadata>, StoreError> {
        let path = self.path_for(key)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Err(StoreError::InvalidKey(key.to_owned()))
            }
            Ok(metadata) if metadata.is_file() => Ok(Some(ObjectMetadata {
                key: key.to_owned(),
                size: metadata.len(),
                etag: None,
            })),
            Ok(_) => Err(StoreError::InvalidKey(key.to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(path, error)),
        }
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let path = self.path_for(key)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Err(StoreError::InvalidKey(key.to_owned()))
            }
            Ok(metadata) if metadata.is_file() => fs::read(&path)
                .map(Some)
                .map_err(|error| io_error(path, error)),
            Ok(_) => Err(StoreError::InvalidKey(key.to_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(path, error)),
        }
    }

    fn put(&self, key: &str, body: &[u8], _content_type: &str) -> Result<(), StoreError> {
        let root = self.ensure_root()?;
        let path = self.path_for(key)?;
        let parent = path
            .parent()
            .ok_or_else(|| StoreError::InvalidKey(key.to_owned()))?;
        fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
        let canonical_parent = fs::canonicalize(parent).map_err(|error| io_error(parent, error))?;
        if !canonical_parent.starts_with(&root) {
            return Err(StoreError::InvalidKey(key.to_owned()));
        }

        if let Ok(metadata) = fs::symlink_metadata(&path)
            && metadata.file_type().is_symlink()
        {
            return Err(StoreError::InvalidKey(key.to_owned()));
        }

        let (temporary_path, mut temporary_file) = create_temporary(&canonical_parent, key)?;
        let result = (|| -> io::Result<()> {
            temporary_file.write_all(body)?;
            temporary_file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = result {
            drop(temporary_file);
            let _ = fs::remove_file(&temporary_path);
            return Err(io_error(&temporary_path, error));
        }
        drop(temporary_file);

        if let Err(error) = fs::rename(&temporary_path, &path) {
            let _ = fs::remove_file(&temporary_path);
            return Err(io_error(&path, error));
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        let path = self.path_for(key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(path, error)),
        }
    }

    fn list_manifest(&self, prefix: &str) -> Result<Vec<ObjectMetadata>, StoreError> {
        validate_prefix(prefix)?;
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let root = fs::canonicalize(&self.root).map_err(|error| io_error(&self.root, error))?;
        let mut objects = Vec::new();
        collect_local_objects(&root, &root, prefix, &mut objects)?;
        objects.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(objects)
    }
}

fn create_temporary(directory: &Path, key: &str) -> Result<(PathBuf, File), StoreError> {
    for _attempt in 0..8 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".upload-{}-{sequence}.tmp", std::process::id());
        let path = directory.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(path, error)),
        }
    }
    Err(StoreError::InvalidKey(key.to_owned()))
}

fn collect_local_objects(
    root: &Path,
    directory: &Path,
    prefix: &str,
    objects: &mut Vec<ObjectMetadata>,
) -> Result<(), StoreError> {
    let read_dir = fs::read_dir(directory).map_err(|error| io_error(directory, error))?;
    for entry in read_dir {
        let entry = entry.map_err(|error| io_error(directory, error))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| io_error(&path, error))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_local_objects(root, &path, prefix, objects)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|_| StoreError::InvalidKey(path.display().to_string()))?;
            let key = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if key.starts_with(prefix) {
                let metadata = entry.metadata().map_err(|error| io_error(&path, error))?;
                objects.push(ObjectMetadata {
                    key,
                    size: metadata.len(),
                    etag: None,
                });
            }
        }
    }
    Ok(())
}

/// Cloudflare R2 / S3-compatible configuration.
#[derive(Clone)]
pub struct R2Config {
    endpoint: String,
    bucket: String,
    access_key_id: String,
    secret_access_key: String,
    region: String,
}

impl fmt::Debug for R2Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("R2Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("access_key_id", &"[redacted]")
            .field("secret_access_key", &"[redacted]")
            .field("region", &self.region)
            .finish()
    }
}

impl R2Config {
    pub fn new(
        endpoint: impl Into<String>,
        bucket: impl Into<String>,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        region: impl Into<String>,
    ) -> Result<Self, StoreError> {
        let endpoint = endpoint.into();
        let bucket = bucket.into();
        let access_key_id = access_key_id.into();
        let secret_access_key = secret_access_key.into();
        let region = region.into();

        if endpoint.trim().is_empty()
            || bucket.trim().is_empty()
            || access_key_id.trim().is_empty()
            || secret_access_key.trim().is_empty()
            || region.trim().is_empty()
        {
            return Err(StoreError::InvalidConfig(
                "endpoint, bucket, credentials, and region must be non-empty".to_owned(),
            ));
        }

        Ok(Self {
            endpoint,
            bucket,
            access_key_id,
            secret_access_key,
            region,
        })
    }

    /// Reads the existing R2 environment names.
    ///
    /// Returns `Ok(None)` when none of the required variables is set. A partial
    /// configuration is an error rather than a silent local-only fallback.
    pub fn from_env() -> Result<Option<Self>, StoreError> {
        let endpoint = env_value(R2_ENDPOINT_ENV);
        let bucket = env_value(R2_BUCKET_ENV);
        let access_key_id = env_value(R2_ACCESS_KEY_ID_ENV);
        let secret_access_key = env_value(R2_SECRET_ACCESS_KEY_ENV);
        let region = env_value(R2_REGION_ENV);

        let required = [&endpoint, &bucket, &access_key_id, &secret_access_key];
        if required.iter().all(|value| value.is_none()) {
            return Ok(None);
        }

        let missing: Vec<&str> = [
            (R2_ENDPOINT_ENV, endpoint.is_none()),
            (R2_BUCKET_ENV, bucket.is_none()),
            (R2_ACCESS_KEY_ID_ENV, access_key_id.is_none()),
            (R2_SECRET_ACCESS_KEY_ENV, secret_access_key.is_none()),
        ]
        .into_iter()
        .filter_map(|(name, is_missing)| is_missing.then_some(name))
        .collect();

        if !missing.is_empty() {
            return Err(StoreError::InvalidConfig(format!(
                "missing {}",
                missing.join(", ")
            )));
        }

        Self::new(
            endpoint.expect("checked above"),
            bucket.expect("checked above"),
            access_key_id.expect("checked above"),
            secret_access_key.expect("checked above"),
            region.unwrap_or_else(|| DEFAULT_REGION.to_owned()),
        )
        .map(Some)
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    #[must_use]
    pub fn region(&self) -> &str {
        &self.region
    }
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// S3-compatible durable store, configured for Cloudflare R2.
pub struct S3Store {
    bucket: Bucket,
    credentials: Credentials,
    agent: ureq::Agent,
}

impl fmt::Debug for S3Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Store")
            .field("bucket", &self.bucket.name())
            .field("region", &self.bucket.region())
            .field("base_url", &self.bucket.base_url().as_str())
            .finish_non_exhaustive()
    }
}

/// Object actions that can be presigned for R2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectAction {
    Get,
    Put,
    Head,
    Delete,
}

impl S3Store {
    pub fn new(config: R2Config) -> Result<Self, StoreError> {
        let endpoint = Url::parse(config.endpoint())
            .map_err(|error| StoreError::InvalidConfig(error.to_string()))?;
        let bucket = Bucket::new(
            endpoint,
            UrlStyle::VirtualHost,
            config.bucket,
            config.region,
        )
        .map_err(|error| StoreError::InvalidConfig(error.to_string()))?;
        let credentials = Credentials::new(config.access_key_id, config.secret_access_key);

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .build()
            .into();

        Ok(Self {
            bucket,
            credentials,
            agent,
        })
    }

    /// Reads the existing R2 environment names and returns a store when set.
    pub fn from_env() -> Result<Option<Self>, StoreError> {
        R2Config::from_env()?.map(Self::new).transpose()
    }

    /// Builds a presigned URL for one object action.
    pub fn presigned_url(
        &self,
        key: &str,
        action: ObjectAction,
        expires: Duration,
    ) -> Result<String, StoreError> {
        validate_object_key(key)?;
        let url = match action {
            ObjectAction::Get => self
                .bucket
                .get_object(Some(&self.credentials), key)
                .sign(expires),
            ObjectAction::Put => self
                .bucket
                .put_object(Some(&self.credentials), key)
                .sign(expires),
            ObjectAction::Head => self
                .bucket
                .head_object(Some(&self.credentials), key)
                .sign(expires),
            ObjectAction::Delete => self
                .bucket
                .delete_object(Some(&self.credentials), key)
                .sign(expires),
        };
        Ok(url.to_string())
    }

    /// Builds a presigned `ListObjectsV2` URL, used by manifest listing tests
    /// and operators.
    pub fn presigned_list_url(
        &self,
        prefix: &str,
        expires: Duration,
    ) -> Result<String, StoreError> {
        validate_prefix(prefix)?;
        let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
        action.with_prefix(prefix);
        Ok(action.sign(expires).to_string())
    }

    fn head_inner(&self, key: &str) -> Result<Option<ObjectMetadata>, StoreError> {
        let url = self.presigned_url(key, ObjectAction::Head, default_expiry())?;
        let response = self
            .agent
            .head(url.as_str())
            .call()
            .map_err(|error| StoreError::Http(error.to_string()))?;
        match response.status().as_u16() {
            200 => {
                let size = header_value(&response, "content-length")
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                let etag = header_value(&response, "etag");
                Ok(Some(ObjectMetadata {
                    key: key.to_owned(),
                    size,
                    etag,
                }))
            }
            404 => Ok(None),
            status => Err(StoreError::Http(format!(
                "HEAD {key} returned status {status}"
            ))),
        }
    }

    fn list_page(
        &self,
        prefix: &str,
        continuation_token: Option<&str>,
    ) -> Result<(Vec<ObjectMetadata>, Option<String>), StoreError> {
        let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
        action.with_prefix(prefix);
        action.with_max_keys(1000);
        if let Some(token) = continuation_token {
            action.with_continuation_token(token);
        }
        let url = action.sign(default_expiry());
        let response = self
            .agent
            .get(url.as_str())
            .call()
            .map_err(|error| StoreError::Http(error.to_string()))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(StoreError::Http(format!(
                "list {prefix} returned status {status}"
            )));
        }

        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| StoreError::Http(error.to_string()))?;
        let parsed = ListObjectsV2::parse_response(&body)
            .map_err(|error| StoreError::Protocol(error.to_string()))?;
        let objects = parsed
            .contents
            .into_iter()
            .map(|content| ObjectMetadata {
                key: content.key,
                size: content.size.unwrap_or(0),
                etag: content.etag,
            })
            .collect();
        Ok((objects, parsed.next_continuation_token))
    }
}

impl CoverStore for S3Store {
    fn configured(&self) -> bool {
        true
    }

    fn head(&self, key: &str) -> Result<Option<ObjectMetadata>, StoreError> {
        self.head_inner(key)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let url = self.presigned_url(key, ObjectAction::Get, default_expiry())?;
        let response = self
            .agent
            .get(url.as_str())
            .call()
            .map_err(|error| StoreError::Http(error.to_string()))?;
        match response.status().as_u16() {
            200 => response
                .into_body()
                .read_to_vec()
                .map(Some)
                .map_err(|error| StoreError::Http(error.to_string())),
            404 => Ok(None),
            status => Err(StoreError::Http(format!(
                "GET {key} returned status {status}"
            ))),
        }
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str) -> Result<(), StoreError> {
        let url = self.presigned_url(key, ObjectAction::Put, default_expiry())?;
        let response = self
            .agent
            .put(url.as_str())
            .header("content-type", content_type)
            .send(body)
            .map_err(|error| StoreError::Http(error.to_string()))?;
        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(StoreError::Http(format!(
                "PUT {key} returned status {status}"
            )))
        }
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        let url = self.presigned_url(key, ObjectAction::Delete, default_expiry())?;
        let response = self
            .agent
            .delete(url.as_str())
            .call()
            .map_err(|error| StoreError::Http(error.to_string()))?;
        match response.status().as_u16() {
            200 | 202 | 204 | 404 => Ok(()),
            status => Err(StoreError::Http(format!(
                "DELETE {key} returned status {status}"
            ))),
        }
    }

    fn list_manifest(&self, prefix: &str) -> Result<Vec<ObjectMetadata>, StoreError> {
        validate_prefix(prefix)?;
        let mut objects = Vec::new();
        let mut token = None;
        for _page in 0..1_000 {
            let (mut page, next) = self.list_page(prefix, token.as_deref())?;
            objects.append(&mut page);
            match next {
                Some(next) if !next.is_empty() => token = Some(next),
                _ => return Ok(objects),
            }
        }
        Err(StoreError::Protocol(
            "S3 manifest pagination exceeded 1000 pages".to_owned(),
        ))
    }
}

fn default_expiry() -> Duration {
    Duration::from_secs(DEFAULT_PRESIGN_SECS)
}

fn header_value(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Content-addressed object key for a cache file name.
pub fn object_key_for_name(name: &str) -> Result<String, StoreError> {
    crate::cache::validate_name(name).map_err(|_| StoreError::InvalidKey(name.to_owned()))?;
    Ok(format!("covers/cache/{name}"))
}

/// SHA-256 of an object body, the local store's content fingerprint.
#[must_use]
pub fn object_sha256(body: &[u8]) -> String {
    sha256_hex(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn local_store(root: &Path) -> LocalStore {
        LocalStore::new(root)
    }

    #[test]
    fn local_store_put_head_list_and_delete() {
        let root = tempdir().unwrap();
        let store = local_store(root.path());
        let key = "covers/cache/abc.webp";

        assert!(store.head(key).unwrap().is_none());
        assert!(store.get(key).unwrap().is_none());
        store.put(key, b"webp-bytes", "image/webp").unwrap();
        assert_eq!(store.get(key).unwrap().unwrap(), b"webp-bytes");

        let metadata = store.head(key).unwrap().expect("object exists");
        assert_eq!(metadata.size, 10);
        assert_eq!(metadata.key, key);

        let manifest = store.list_manifest("covers/cache/").unwrap();
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0].key, key);
        assert_eq!(manifest[0].size, 10);

        store.put(key, b"new-bytes", "image/webp").unwrap();
        assert_eq!(fs::read(root.path().join(key)).unwrap(), b"new-bytes");

        store.delete(key).unwrap();
        assert!(store.head(key).unwrap().is_none());
        store.delete(key).unwrap();
        assert!(store.list_manifest("").unwrap().is_empty());
    }

    #[test]
    fn local_store_rejects_traversal_keys() {
        let root = tempdir().unwrap();
        let store = local_store(root.path());
        for key in [
            "../escape",
            "/absolute",
            "a/../b",
            "a//b",
            "a\\b",
            "bad key",
            "trailing/",
            "",
        ] {
            assert!(store.head(key).is_err(), "accepted {key:?}");
            assert!(store.put(key, b"x", "image/jpeg").is_err());
            assert!(store.delete(key).is_err());
        }
    }

    #[test]
    fn local_store_lists_only_matching_prefix() {
        let root = tempdir().unwrap();
        let store = local_store(root.path());
        store.put("covers/cache/a.jpg", b"a", "image/jpeg").unwrap();
        store.put("covers/cache/b.jpg", b"b", "image/jpeg").unwrap();
        store.put("other/c.jpg", b"c", "image/jpeg").unwrap();

        let manifest = store.list_manifest("covers/cache/").unwrap();
        assert_eq!(
            manifest
                .iter()
                .map(|object| object.key.as_str())
                .collect::<Vec<_>>(),
            ["covers/cache/a.jpg", "covers/cache/b.jpg"]
        );
    }

    fn r2() -> S3Store {
        S3Store::new(
            R2Config::new(
                "https://account.r2.cloudflarestorage.com",
                "hiraeth-covers",
                "AKIDEXAMPLE",
                "secret-example",
                "auto",
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn query_value(url: &Url, name: &str) -> Option<String> {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    #[test]
    fn r2_virtual_host_sigv4_urls_are_well_formed() {
        let store = r2();
        let url = Url::parse(
            &store
                .presigned_url(
                    "covers/cache/abc123.webp",
                    ObjectAction::Get,
                    Duration::from_secs(900),
                )
                .unwrap(),
        )
        .unwrap();

        assert_eq!(url.scheme(), "https");
        assert_eq!(
            url.host_str(),
            Some("hiraeth-covers.account.r2.cloudflarestorage.com")
        );
        assert_eq!(url.path(), "/covers/cache/abc123.webp");
        assert_eq!(
            query_value(&url, "X-Amz-Algorithm").as_deref(),
            Some("AWS4-HMAC-SHA256")
        );
        assert_eq!(query_value(&url, "X-Amz-Expires").as_deref(), Some("900"));
        assert_eq!(
            query_value(&url, "X-Amz-SignedHeaders").as_deref(),
            Some("host")
        );
        assert!(
            query_value(&url, "X-Amz-Credential")
                .unwrap()
                .ends_with("/auto/s3/aws4_request")
        );
        let signature = query_value(&url, "X-Amz-Signature").expect("signature");
        assert_eq!(signature.len(), 64);
        assert!(signature.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn all_object_actions_generate_signed_urls() {
        let store = r2();
        for action in [
            ObjectAction::Get,
            ObjectAction::Put,
            ObjectAction::Head,
            ObjectAction::Delete,
        ] {
            let url = store
                .presigned_url("covers/cache/one.jpg", action, Duration::from_secs(60))
                .unwrap();
            assert!(url.contains("X-Amz-Signature="), "{action:?}: {url}");
            assert!(url.contains("/covers/cache/one.jpg?"), "{action:?}: {url}");
        }
    }

    #[test]
    fn list_urls_carry_the_prefix_and_list_v2_query() {
        let store = r2();
        let url = Url::parse(
            &store
                .presigned_list_url("covers/cache/", Duration::from_secs(600))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            url.host_str(),
            Some("hiraeth-covers.account.r2.cloudflarestorage.com")
        );
        assert_eq!(query_value(&url, "list-type").as_deref(), Some("2"));
        assert_eq!(
            query_value(&url, "prefix").as_deref(),
            Some("covers/cache/")
        );
        assert!(url.as_str().contains("X-Amz-Signature="));
    }

    #[test]
    fn r2_rejects_invalid_keys_before_building_a_request() {
        let store = r2();
        for key in ["../x", "/x", "covers/cache/../x", "covers/cache/a b.jpg"] {
            assert!(
                store
                    .presigned_url(key, ObjectAction::Get, Duration::from_secs(60))
                    .is_err(),
                "accepted {key:?}"
            );
        }
        assert!(
            store
                .presigned_list_url("../covers/", Duration::from_secs(60))
                .is_err()
        );
    }

    #[test]
    fn config_requires_every_field_and_redacts_secrets() {
        assert!(R2Config::new("", "bucket", "key", "secret", "auto").is_err());
        assert!(R2Config::new("https://x.test", "", "key", "secret", "auto").is_err());
        assert!(R2Config::new("https://x.test", "bucket", "", "secret", "auto").is_err());
        let debug = format!(
            "{:?}",
            R2Config::new("https://x.test", "bucket", "key", "super-secret", "auto").unwrap()
        );
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn object_keys_are_content_addressed() {
        let name = format!("{}.webp", "a".repeat(64));
        assert_eq!(
            object_key_for_name(&name).unwrap(),
            format!("covers/cache/{name}")
        );
        assert!(object_key_for_name("../cover.webp").is_err());
        assert_eq!(object_sha256(b"abc").len(), 64);
    }
}
