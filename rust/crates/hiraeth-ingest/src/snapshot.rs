//! Content-addressed zstd snapshot files plus canonical metadata rows.
//!
//! Snapshot payloads live under a configurable root and are addressed by the
//! SHA-256 of the raw bytes. The database row stores the checksum, raw byte
//! size, content type, and the relative storage path. Replay always verifies
//! both size and checksum, so a corrupted or swapped artifact is rejected.

use crate::ids::{provider_source_id, uuid_bytes, uuid5_string};
use crate::sha256_hex;
use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const SNAPSHOT_COLUMNS: &str = "id, provider_source_id, provider_run_id, provider, source_uri,
     checksum, byte_size, content_type, fetched_at, storage_path, source_mode,
     http_status, adapter_version, http_metadata_json";

/// A stored snapshot artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotArtifact {
    pub checksum: String,
    pub byte_size: u64,
    pub content_type: String,
    pub storage_path: String,
}

/// Metadata for one stored snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub id: String,
    pub provider: String,
    pub source_uri: String,
    pub checksum: String,
    pub byte_size: u64,
    pub content_type: String,
    pub fetched_at: i64,
    pub storage_path: String,
    pub source_mode: Option<String>,
    pub http_status: Option<i64>,
    pub adapter_version: Option<String>,
    pub provider_run_id: Option<String>,
}

/// Input metadata for storing one snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotInput {
    pub provider: String,
    pub source_uri: String,
    pub content_type: String,
    pub fetched_at: i64,
    pub provider_run_id: Option<String>,
    pub source_mode: Option<String>,
    pub http_status: Option<u16>,
    pub adapter_version: Option<String>,
    pub http_metadata: Value,
}

/// Content-addressed file store rooted at a configurable directory.
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    root: PathBuf,
}

impl SnapshotStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Relative path for a checksum: `<aa>/<bb>/<checksum>.zst`.
    pub fn path_for(&self, checksum: &str) -> Result<PathBuf> {
        validate_checksum(checksum)?;
        Ok(self
            .root
            .join(&checksum[..2])
            .join(&checksum[2..4])
            .join(format!("{checksum}.zst")))
    }

    pub fn relative_path(checksum: &str) -> Result<String> {
        validate_checksum(checksum)?;
        Ok(format!(
            "{}/{}/{}.zst",
            &checksum[..2],
            &checksum[2..4],
            checksum
        ))
    }

    /// Store raw bytes and return the artifact. Existing identical artifacts
    /// are reused; a corrupt existing file is replaced atomically.
    pub fn store(&self, bytes: &[u8], content_type: &str) -> Result<SnapshotArtifact> {
        if content_type.trim().is_empty() {
            bail!("snapshot content type is required");
        }
        let checksum = sha256_hex(bytes);
        let storage_path = Self::relative_path(&checksum)?;
        let path = self.root.join(&storage_path);
        if path.exists() && self.read(&checksum, bytes.len() as u64).is_ok() {
            return Ok(SnapshotArtifact {
                checksum,
                byte_size: bytes.len() as u64,
                content_type: content_type.to_string(),
                storage_path,
            });
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create snapshot directory {}", parent.display()))?;
        }
        let compressed = zstd::encode_all(bytes, 10).context("compress snapshot payload")?;
        let temp = path.with_file_name(format!(".{}.{}.tmp", checksum, Uuid::new_v4().simple()));
        std::fs::write(&temp, &compressed)
            .with_context(|| format!("write snapshot temp {}", temp.display()))?;
        if let Err(error) = std::fs::rename(&temp, &path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error).with_context(|| format!("install snapshot {}", path.display()));
        }

        Ok(SnapshotArtifact {
            checksum,
            byte_size: bytes.len() as u64,
            content_type: content_type.to_string(),
            storage_path,
        })
    }

    /// Read and verify a snapshot by checksum and raw byte size.
    pub fn read(&self, checksum: &str, expected_size: u64) -> Result<Vec<u8>> {
        let path = self.path_for(checksum)?;
        let compressed =
            std::fs::read(&path).with_context(|| format!("read snapshot {}", path.display()))?;
        let bytes = zstd::decode_all(compressed.as_slice())
            .with_context(|| format!("decompress snapshot {checksum}"))?;
        if bytes.len() as u64 != expected_size {
            bail!(
                "snapshot {checksum} size mismatch: expected {expected_size}, got {}",
                bytes.len()
            );
        }
        let actual = sha256_hex(&bytes);
        if actual != checksum {
            bail!("snapshot {checksum} checksum mismatch: got {actual}");
        }
        Ok(bytes)
    }
}

/// Ensure a minimal provider source row exists for a snapshot FK.
fn ensure_provider_source(store: &Store, provider: &str, mode: &str, now: i64) -> Result<Vec<u8>> {
    let id = provider_source_id(provider);
    store
        .conn
        .execute(
            "INSERT INTO provider_sources(id, provider, source_mode, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(provider) DO NOTHING",
            params![&id[..], provider, mode, now],
        )
        .context("ensure snapshot provider source")?;
    Ok(id.to_vec())
}

/// Store a snapshot file and insert its canonical metadata row.
pub fn store_snapshot(
    store: &mut Store,
    snapshots: &SnapshotStore,
    input: &SnapshotInput,
    payload: &[u8],
) -> Result<SnapshotRecord> {
    let provider = input.provider.trim();
    let source_uri = input.source_uri.trim();
    if provider.is_empty() {
        bail!("snapshot provider is required");
    }
    if source_uri.is_empty() {
        bail!("snapshot source_uri is required");
    }
    let mode = input.source_mode.as_deref().unwrap_or("manual");
    let source_id = ensure_provider_source(store, provider, mode, input.fetched_at)?;
    let run_id = match input.provider_run_id.as_deref() {
        Some(id) => Some(uuid_bytes(id)?),
        None => None,
    };

    let artifact = snapshots.store(payload, &input.content_type)?;
    let snapshot_id = uuid5_string(&format!(
        "snapshot:{provider}:{source_uri}:{}",
        artifact.checksum
    ));
    let id_bytes = uuid_bytes(&snapshot_id)?;
    let metadata_json =
        serde_json::to_string(&input.http_metadata).context("serialize snapshot HTTP metadata")?;
    store
        .conn
        .execute(
            "INSERT INTO source_snapshots(
                 id, provider_source_id, provider_run_id, provider, source_uri, checksum,
                 byte_size, content_type, fetched_at, storage_path, source_mode, http_status,
                 adapter_version, http_metadata_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT DO NOTHING",
            params![
                id_bytes,
                source_id,
                run_id,
                provider,
                source_uri,
                artifact.checksum,
                artifact.byte_size as i64,
                artifact.content_type,
                input.fetched_at,
                artifact.storage_path,
                mode,
                input.http_status.map(i64::from),
                input.adapter_version,
                metadata_json,
            ],
        )
        .context("insert snapshot metadata")?;

    get_snapshot(store, &snapshot_id)?.context("snapshot metadata disappeared after insert")
}

/// Load one snapshot metadata row.
pub fn get_snapshot(store: &Store, id: &str) -> Result<Option<SnapshotRecord>> {
    let sql = format!("SELECT {SNAPSHOT_COLUMNS} FROM source_snapshots WHERE id = ?1");
    let id = uuid_bytes(id)?;
    let raw = store
        .conn
        .query_row(&sql, params![id], raw_snapshot)
        .optional()
        .context("read snapshot metadata")?;
    raw.map(SnapshotRecord::try_from).transpose()
}

/// List snapshot metadata rows in deterministic fetched-at order.
pub fn list_snapshots(
    store: &Store,
    provider: Option<&str>,
    limit: usize,
) -> Result<Vec<SnapshotRecord>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut records = Vec::new();
    if let Some(provider) = provider {
        let sql = format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM source_snapshots WHERE provider = ?1
             ORDER BY fetched_at, id LIMIT ?2"
        );
        let mut statement = store.conn.prepare(&sql).context("prepare snapshot list")?;
        let mut rows = statement
            .query(params![provider, limit])
            .context("query snapshot list")?;
        while let Some(row) = rows.next().context("read snapshot list")? {
            records.push(SnapshotRecord::try_from(raw_snapshot(row)?)?);
        }
    } else {
        let sql = format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM source_snapshots ORDER BY fetched_at, id LIMIT ?1"
        );
        let mut statement = store.conn.prepare(&sql).context("prepare snapshot list")?;
        let mut rows = statement
            .query(params![limit])
            .context("query snapshot list")?;
        while let Some(row) = rows.next().context("read snapshot list")? {
            records.push(SnapshotRecord::try_from(raw_snapshot(row)?)?);
        }
    }
    Ok(records)
}

/// Read the payload for a stored snapshot, verifying size and checksum.
pub fn replay_snapshot(
    store: &Store,
    snapshots: &SnapshotStore,
    snapshot_id: &str,
) -> Result<(SnapshotRecord, Vec<u8>)> {
    let record = get_snapshot(store, snapshot_id)?
        .with_context(|| format!("snapshot {snapshot_id} does not exist"))?;
    let payload = snapshots.read(&record.checksum, record.byte_size)?;
    Ok((record, payload))
}

struct RawSnapshot {
    id: Vec<u8>,
    provider_run_id: Option<Vec<u8>>,
    provider: String,
    source_uri: String,
    checksum: String,
    byte_size: i64,
    content_type: String,
    fetched_at: i64,
    storage_path: String,
    source_mode: Option<String>,
    http_status: Option<i64>,
    adapter_version: Option<String>,
}

impl TryFrom<RawSnapshot> for SnapshotRecord {
    type Error = anyhow::Error;

    fn try_from(raw: RawSnapshot) -> Result<Self> {
        Ok(Self {
            id: crate::ids::uuid_string(&raw.id)?,
            provider: raw.provider,
            source_uri: raw.source_uri,
            checksum: raw.checksum,
            byte_size: u64::try_from(raw.byte_size).context("snapshot byte_size is negative")?,
            content_type: raw.content_type,
            fetched_at: raw.fetched_at,
            storage_path: raw.storage_path,
            source_mode: raw.source_mode,
            http_status: raw.http_status,
            adapter_version: raw.adapter_version,
            provider_run_id: raw
                .provider_run_id
                .as_deref()
                .map(crate::ids::uuid_string)
                .transpose()?,
        })
    }
}

fn raw_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSnapshot> {
    Ok(RawSnapshot {
        id: row.get(0)?,
        provider_run_id: row.get(2)?,
        provider: row.get(3)?,
        source_uri: row.get(4)?,
        checksum: row.get(5)?,
        byte_size: row.get(6)?,
        content_type: row.get(7)?,
        fetched_at: row.get(8)?,
        storage_path: row.get(9)?,
        source_mode: row.get(10)?,
        http_status: row.get(11)?,
        adapter_version: row.get(12)?,
    })
}

fn validate_checksum(checksum: &str) -> Result<()> {
    if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("snapshot checksum must be 64 hex characters");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        SnapshotInput, SnapshotStore, get_snapshot, list_snapshots, replay_snapshot, store_snapshot,
    };
    use hiraeth_store::Store;
    use serde_json::json;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hiraeth-snap-{tag}-{}", Uuid::new_v4()))
    }

    fn input() -> SnapshotInput {
        SnapshotInput {
            provider: "test_press".to_string(),
            source_uri: "https://example.test/books.json".to_string(),
            content_type: "application/json".to_string(),
            fetched_at: 100,
            provider_run_id: None,
            source_mode: Some("api".to_string()),
            http_status: Some(200),
            adapter_version: Some("fixture-v1".to_string()),
            http_metadata: json!({"etag": "abc"}),
        }
    }

    #[test]
    fn snapshot_round_trip_and_idempotency() {
        let root = temp_root("roundtrip");
        let snapshots = SnapshotStore::new(&root);
        let mut store = Store::open_in_memory().expect("store");
        let payload = br#"{"records":[]}"#;
        let first = store_snapshot(&mut store, &snapshots, &input(), payload).expect("store");
        assert_eq!(first.byte_size, payload.len() as u64);
        assert_eq!(first.content_type, "application/json");
        assert_eq!(first.checksum, crate::sha256_hex(payload));
        assert!(root.join(&first.storage_path).exists());

        let second = store_snapshot(&mut store, &snapshots, &input(), payload).expect("re-store");
        assert_eq!(first, second);
        assert_eq!(list_snapshots(&store, None, 10).expect("list").len(), 1);
        assert_eq!(
            get_snapshot(&store, &first.id).expect("get"),
            Some(first.clone())
        );

        let (record, replayed) = replay_snapshot(&store, &snapshots, &first.id).expect("replay");
        assert_eq!(record, first);
        assert_eq!(replayed, payload);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn replay_rejects_corrupt_or_mismatched_payload() {
        let root = temp_root("corrupt");
        let snapshots = SnapshotStore::new(&root);
        let mut store = Store::open_in_memory().expect("store");
        let record = store_snapshot(&mut store, &snapshots, &input(), b"original").expect("store");
        let path = root.join(&record.storage_path);

        std::fs::write(
            &path,
            zstd::encode_all(b"tampered".as_slice(), 3).expect("encode"),
        )
        .expect("write tampered");
        let error = snapshots
            .read(&record.checksum, record.byte_size)
            .expect_err("checksum mismatch");
        assert!(error.to_string().contains("checksum mismatch"), "{error}");

        std::fs::write(&path, b"not zstd").expect("write corrupt");
        assert!(snapshots.read(&record.checksum, record.byte_size).is_err());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn snapshot_list_is_filtered_and_ordered() {
        let root = temp_root("list");
        let snapshots = SnapshotStore::new(&root);
        let mut store = Store::open_in_memory().expect("store");
        let mut second = input();
        second.provider = "other_press".to_string();
        second.source_uri = "https://example.test/other.json".to_string();
        second.fetched_at = 200;
        store_snapshot(&mut store, &snapshots, &input(), b"one").expect("one");
        store_snapshot(&mut store, &snapshots, &second, b"two").expect("two");
        assert_eq!(list_snapshots(&store, None, 10).expect("all").len(), 2);
        let filtered = list_snapshots(&store, Some("test_press"), 10).expect("filtered");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider, "test_press");
        std::fs::remove_dir_all(root).ok();
    }
}
