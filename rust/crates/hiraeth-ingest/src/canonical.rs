//! Canonical provider-source and provider-run persistence.

use crate::ids::{provider_source_id, uuid_bytes, uuid_string};
use crate::manifest::ProviderManifest;
use crate::record::Dataset;
use crate::run::{ProviderRun, RunError, RunStage, RunState};
use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Row projection for one provider source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSource {
    pub id: String,
    pub provider: String,
    pub name: Option<String>,
    pub source_mode: String,
    pub cadence_hours: u32,
    pub enabled: bool,
    pub manifest_checksum: Option<String>,
    pub permission_basis: Option<String>,
}

/// Upsert input for one provider source.
#[derive(Debug, Clone)]
pub struct ProviderSourceInput {
    pub provider: String,
    pub name: Option<String>,
    pub source_mode: String,
    pub manifest_path: Option<String>,
    pub manifest_checksum: Option<String>,
    pub base_uri: Option<String>,
    pub source_hosts: Vec<String>,
    pub cover_hosts: Vec<String>,
    pub permission_basis: Option<String>,
    pub cover_cache_policy: Option<String>,
    pub cadence_hours: u32,
    pub enabled: bool,
    pub rate_limit: Value,
}

impl ProviderSourceInput {
    pub fn from_manifest(manifest: &ProviderManifest, checksum: Option<&str>) -> Self {
        Self {
            provider: manifest.provider.clone(),
            name: manifest.name.clone(),
            source_mode: manifest
                .effective_source_mode()
                .map(|mode| mode.as_str().to_string())
                .unwrap_or_else(|| "manual".to_string()),
            manifest_path: manifest
                .manifest_path
                .as_ref()
                .map(|path| path.to_string_lossy().to_string()),
            manifest_checksum: checksum.map(str::to_string),
            base_uri: manifest.source_urls.first().cloned(),
            source_hosts: manifest.source_hosts.clone(),
            cover_hosts: manifest.cover_hosts.clone(),
            permission_basis: manifest.permission_basis.clone(),
            cover_cache_policy: manifest.cover_cache_policy.clone(),
            cadence_hours: manifest.cadence_hours(),
            enabled: manifest.is_enabled(),
            rate_limit: manifest
                .rate_limit
                .as_ref()
                .map(|rate_limit| {
                    json!({
                        "max_concurrency": rate_limit.max_concurrency,
                        "min_delay_ms": rate_limit.min_delay_ms,
                        "max_bytes": rate_limit.max_bytes,
                    })
                })
                .unwrap_or_else(|| json!({})),
        }
    }

    pub fn from_dataset(dataset: &Dataset) -> Self {
        let permissions = dataset.provider_permissions.as_ref();
        Self {
            provider: dataset.provider.trim().to_string(),
            name: Some(dataset.provider.trim().to_string()),
            source_mode: "dataset".to_string(),
            manifest_path: None,
            manifest_checksum: dataset.file_checksum.clone(),
            base_uri: permissions.and_then(|permissions| permissions.source_urls.first().cloned()),
            source_hosts: permissions
                .map(|permissions| permissions.source_hosts.clone())
                .unwrap_or_default(),
            cover_hosts: permissions
                .map(|permissions| permissions.cover_hosts.clone())
                .unwrap_or_default(),
            permission_basis: permissions
                .and_then(|permissions| permissions.permission_basis.clone()),
            cover_cache_policy: permissions
                .and_then(|permissions| permissions.cover_cache_policy.clone()),
            cadence_hours: crate::manifest::DEFAULT_CADENCE_HOURS,
            enabled: true,
            rate_limit: json!({}),
        }
    }
}

/// Upsert one provider source, preserving `created_at` for existing rows.
pub fn upsert_provider_source(
    store: &mut Store,
    input: &ProviderSourceInput,
    now: i64,
) -> Result<ProviderSource> {
    let provider = input.provider.trim();
    if provider.is_empty() {
        bail!("provider source provider is required");
    }
    let id = provider_source_id(provider);
    let hosts = serde_json::to_string(&input.source_hosts).context("encode source hosts")?;
    let cover_hosts = serde_json::to_string(&input.cover_hosts).context("encode cover hosts")?;
    let rate_limit = serde_json::to_string(&input.rate_limit).context("encode rate limits")?;
    store
        .conn
        .execute(
            "INSERT INTO provider_sources(
                 id, provider, name, source_mode, manifest_path, manifest_checksum, base_uri,
                 allowed_hosts_json, cover_hosts_json, permission_basis, cover_cache_policy,
                 cadence_hours, enabled, rate_limit_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)
             ON CONFLICT(provider) DO UPDATE SET
                 name = excluded.name,
                 source_mode = excluded.source_mode,
                 manifest_path = excluded.manifest_path,
                 manifest_checksum = excluded.manifest_checksum,
                 base_uri = excluded.base_uri,
                 allowed_hosts_json = excluded.allowed_hosts_json,
                 cover_hosts_json = excluded.cover_hosts_json,
                 permission_basis = excluded.permission_basis,
                 cover_cache_policy = excluded.cover_cache_policy,
                 cadence_hours = excluded.cadence_hours,
                 enabled = excluded.enabled,
                 rate_limit_json = excluded.rate_limit_json,
                 updated_at = excluded.updated_at",
            params![
                &id[..],
                provider,
                input.name,
                input.source_mode,
                input.manifest_path,
                input.manifest_checksum,
                input.base_uri,
                hosts,
                cover_hosts,
                input.permission_basis,
                input.cover_cache_policy,
                i64::from(input.cadence_hours),
                if input.enabled { 1 } else { 0 },
                rate_limit,
                now,
            ],
        )
        .context("upsert provider source")?;

    get_provider_source(store, provider)?.context("provider source disappeared after upsert")
}

/// Load a provider source by provider slug.
pub fn get_provider_source(store: &Store, provider: &str) -> Result<Option<ProviderSource>> {
    store
        .conn
        .query_row(
            "SELECT id, provider, name, source_mode, cadence_hours, enabled, manifest_checksum,
                    permission_basis
             FROM provider_sources WHERE provider = ?1",
            params![provider],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()
        .context("read provider source")?
        .map(
            |(id, provider, name, source_mode, cadence, enabled, checksum, permission_basis)| {
                Ok::<_, anyhow::Error>(ProviderSource {
                    id: uuid_string(&id)?,
                    provider,
                    name,
                    source_mode,
                    cadence_hours: u32::try_from(cadence).context("source cadence out of range")?,
                    enabled: enabled != 0,
                    manifest_checksum: checksum,
                    permission_basis,
                })
            },
        )
        .transpose()
}

/// Ensure a minimal source row exists for a provider run.
pub fn ensure_provider_source(store: &Store, provider: &str, now: i64) -> Result<Vec<u8>> {
    let id = provider_source_id(provider);
    store
        .conn
        .execute(
            "INSERT INTO provider_sources(id, provider, source_mode, created_at, updated_at)
             VALUES (?1, ?2, 'manual', ?3, ?3)
             ON CONFLICT(provider) DO NOTHING",
            params![&id[..], provider, now],
        )
        .context("ensure provider source")?;
    Ok(id.to_vec())
}

/// Insert a provider run, returning the existing row for a repeated id/key.
pub fn insert_run(
    store: &mut Store,
    run: &ProviderRun,
    requested_by: Option<&str>,
    provenance: &Value,
    now: i64,
) -> Result<ProviderRun> {
    ensure_provider_source(store, &run.provider, now)?;
    let source_id = provider_source_id(&run.provider);
    let id = uuid_bytes(&run.id)?;
    let provenance = serde_json::to_string(provenance).context("encode run provenance")?;
    store
        .conn
        .execute(
            "INSERT INTO provider_runs(
                 id, provider_source_id, provider, idempotency_key, requested_by, status,
                 attempts, max_attempts, started_at, finished_at, source_count, candidate_count,
                 finding_count, error_count, failure_stage, error_message, quarantine_reason,
                 provenance_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?19)
             ON CONFLICT(id) DO NOTHING",
            params![
                id,
                &source_id[..],
                run.provider,
                run.idempotency_key,
                requested_by,
                run.state.as_str(),
                i64::from(run.attempts),
                i64::from(run.max_attempts),
                run.started_at,
                run.finished_at,
                run.source_count as i64,
                run.candidate_count as i64,
                run.finding_count as i64,
                if run.error.is_some() { 1 } else { 0 },
                run.error.as_ref().map(|error| error.stage.as_str()),
                run.error.as_ref().map(|error| error.message.as_str()),
                run.quarantine_reason,
                provenance,
                run.created_at,
            ],
        )
        .context("insert provider run")?;
    get_run(store, &run.id)?.context("provider run disappeared after insert")
}

/// Persist the current state of a provider run.
pub fn save_run(store: &mut Store, run: &ProviderRun) -> Result<()> {
    let id = uuid_bytes(&run.id)?;
    let changed = store
        .conn
        .execute(
            "UPDATE provider_runs SET
                 status = ?1, attempts = ?2, max_attempts = ?3, started_at = ?4,
                 finished_at = ?5, source_count = ?6, candidate_count = ?7,
                 finding_count = ?8, error_count = ?9, failure_stage = ?10,
                 error_message = ?11, quarantine_reason = ?12, updated_at = ?13
             WHERE id = ?14",
            params![
                run.state.as_str(),
                i64::from(run.attempts),
                i64::from(run.max_attempts),
                run.started_at,
                run.finished_at,
                run.source_count as i64,
                run.candidate_count as i64,
                run.finding_count as i64,
                if run.error.is_some() { 1 } else { 0 },
                run.error.as_ref().map(|error| error.stage.as_str()),
                run.error.as_ref().map(|error| error.message.as_str()),
                run.quarantine_reason,
                run.updated_at,
                id,
            ],
        )
        .context("save provider run")?;
    if changed != 1 {
        bail!("provider run {} does not exist", run.id);
    }
    Ok(())
}

/// Load one provider run.
pub fn get_run(store: &Store, id: &str) -> Result<Option<ProviderRun>> {
    let id = uuid_bytes(id)?;
    store
        .conn
        .query_row(
            "SELECT provider, idempotency_key, status, attempts, max_attempts,
                    started_at, finished_at, source_count, candidate_count, finding_count,
                    failure_stage, error_message, quarantine_reason, created_at, updated_at
             FROM provider_runs WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                    row.get::<_, i64>(13)?,
                    row.get::<_, i64>(14)?,
                ))
            },
        )
        .optional()
        .context("read provider run")?
        .map(
            |(
                provider,
                idempotency_key,
                status,
                attempts,
                max_attempts,
                started_at,
                finished_at,
                source_count,
                candidate_count,
                finding_count,
                failure_stage,
                error_message,
                quarantine_reason,
                created_at,
                updated_at,
            )| {
                let error = match (failure_stage, error_message) {
                    (Some(stage), Some(message)) => Some(RunError {
                        stage: RunStage::parse(&stage)
                            .with_context(|| format!("unknown failure stage {stage}"))?,
                        message,
                        occurred_at: updated_at,
                    }),
                    _ => None,
                };
                Ok::<_, anyhow::Error>(ProviderRun {
                    id: uuid_string(&id)?,
                    provider,
                    idempotency_key,
                    state: RunState::parse(&status)
                        .with_context(|| format!("unknown run status {status}"))?,
                    attempts: u32::try_from(attempts).context("run attempts out of range")?,
                    max_attempts: u32::try_from(max_attempts)
                        .context("run max_attempts out of range")?,
                    created_at,
                    updated_at,
                    started_at,
                    finished_at,
                    source_count: u64::try_from(source_count)
                        .context("run source_count out of range")?,
                    candidate_count: u64::try_from(candidate_count)
                        .context("run candidate_count out of range")?,
                    finding_count: u64::try_from(finding_count)
                        .context("run finding_count out of range")?,
                    error,
                    quarantine_reason,
                })
            },
        )
        .transpose()
}

/// List provider runs newest-first.
pub fn list_runs(store: &Store, provider: Option<&str>, limit: usize) -> Result<Vec<ProviderRun>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut ids = Vec::new();
    if let Some(provider) = provider {
        let mut statement = store
            .conn
            .prepare(
                "SELECT id FROM provider_runs WHERE provider = ?1
                 ORDER BY created_at DESC, id DESC LIMIT ?2",
            )
            .context("prepare run list")?;
        let rows = statement
            .query_map(params![provider, limit], |row| row.get::<_, Vec<u8>>(0))
            .context("query run list")?;
        for row in rows {
            ids.push(uuid_string(&row.context("read run id")?)?);
        }
    } else {
        let mut statement = store
            .conn
            .prepare("SELECT id FROM provider_runs ORDER BY created_at DESC, id DESC LIMIT ?1")
            .context("prepare run list")?;
        let rows = statement
            .query_map(params![limit], |row| row.get::<_, Vec<u8>>(0))
            .context("query run list")?;
        for row in rows {
            ids.push(uuid_string(&row.context("read run id")?)?);
        }
    }
    let mut runs = Vec::new();
    for id in ids {
        if let Some(run) = get_run(store, &id)? {
            runs.push(run);
        }
    }
    Ok(runs)
}

/// Append an ingestion phase event.
#[allow(clippy::too_many_arguments)]
pub fn append_ingestion_event(
    store: &Store,
    provider_run_id: &str,
    provider: &str,
    event_kind: &str,
    status: &str,
    message: Option<&str>,
    payload: &Value,
    occurred_at: i64,
) -> Result<()> {
    store
        .conn
        .execute(
            "INSERT INTO ingestion_events(
                 provider_run_id, provider, event_kind, status, message, payload_json, occurred_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                uuid_bytes(provider_run_id)?,
                provider,
                event_kind,
                status,
                message,
                serde_json::to_string(payload).context("encode event payload")?,
                occurred_at,
            ],
        )
        .context("append ingestion event")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ProviderSourceInput, append_ingestion_event, get_provider_source, get_run, insert_run,
        list_runs, save_run, upsert_provider_source,
    };
    use crate::provenance::list_ingestion_events;
    use crate::run::{ProviderRun, RunStage, RunState};
    use hiraeth_store::Store;
    use serde_json::{Value, json};

    fn source_input() -> ProviderSourceInput {
        ProviderSourceInput {
            provider: "test_press".to_string(),
            name: Some("Test Press".to_string()),
            source_mode: "api".to_string(),
            manifest_path: Some("priv/catalog_sources/provider_manifests/test.json".to_string()),
            manifest_checksum: Some("checksum".to_string()),
            base_uri: Some("https://example.test/books".to_string()),
            source_hosts: vec!["example.test".to_string()],
            cover_hosts: vec!["cdn.example.test".to_string()],
            permission_basis: Some("fixture".to_string()),
            cover_cache_policy: Some("cache_allowed".to_string()),
            cadence_hours: 24,
            enabled: true,
            rate_limit: json!({"max_bytes": 1000}),
        }
    }

    #[test]
    fn provider_source_upsert_and_run_round_trip() {
        let mut store = Store::open_in_memory().expect("store");
        let source = upsert_provider_source(&mut store, &source_input(), 100).expect("source");
        assert_eq!(source.provider, "test_press");
        assert_eq!(source.cadence_hours, 24);
        assert!(source.enabled);
        assert_eq!(
            get_provider_source(&store, "test_press")
                .expect("get")
                .expect("source"),
            source
        );

        let mut updated = source_input();
        updated.cadence_hours = 12;
        updated.enabled = false;
        let source = upsert_provider_source(&mut store, &updated, 200).expect("update source");
        assert_eq!(source.cadence_hours, 12);
        assert!(!source.enabled);

        let mut run = ProviderRun::new("test_press", "checksum-a", 300).expect("run");
        insert_run(
            &mut store,
            &run,
            Some("fixture"),
            &json!({"manifest": "test"}),
            300,
        )
        .expect("insert run");
        let loaded = get_run(&store, &run.id).expect("get run").expect("run");
        assert_eq!(loaded.state, RunState::Planned);
        assert_eq!(loaded.provider, "test_press");

        run.begin(301).expect("begin");
        run.advance(302).expect("normalize");
        run.record_counts(3, 2, 0, 302);
        save_run(&mut store, &run).expect("save run");
        let loaded = get_run(&store, &run.id).expect("get run").expect("run");
        assert_eq!(loaded.state, RunState::Normalized);
        assert_eq!(loaded.attempts, 1);
        assert_eq!(loaded.source_count, 3);

        append_ingestion_event(
            &store,
            &run.id,
            "test_press",
            "normalize",
            "succeeded",
            Some("fixture"),
            &json!({"records": 3}),
            303,
        )
        .expect("event");
        let events = list_ingestion_events(&store.conn, Some(&run.id), 10).expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "normalize");
        assert_eq!(events[0].payload, json!({"records": 3}));

        run.fail(RunStage::Validating, "fixture failure", 304)
            .expect("fail");
        save_run(&mut store, &run).expect("save failure");
        let loaded = get_run(&store, &run.id).expect("get run").expect("run");
        assert_eq!(loaded.state, RunState::Failed);
        assert_eq!(
            loaded.error.as_ref().map(|error| error.stage),
            Some(RunStage::Validating)
        );

        let runs = list_runs(&store, Some("test_press"), 10).expect("list runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run.id);
    }

    #[test]
    fn insert_run_is_idempotent_and_returns_existing_row() {
        let mut store = Store::open_in_memory().expect("store");
        let run = ProviderRun::new("test_press", "same-key", 100).expect("run");
        let first = insert_run(&mut store, &run, None, &Value::Null, 100).expect("first");
        let second = insert_run(&mut store, &run, None, &Value::Null, 200).expect("second");
        assert_eq!(first, second);
        assert_eq!(list_runs(&store, None, 10).expect("runs").len(), 1);
    }
}
