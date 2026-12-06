//! Bridge from a signed fetchd response to canonical snapshots, validation,
//! staged candidates, and optional apply.

use crate::fetchd::{FetchdClient, FetchdOutcome};
use anyhow::{Context, Result, bail};
use hiraeth_fetch::manifest::ProviderManifest;
use hiraeth_ingest::record::{Dataset, ProviderPermissions};
use hiraeth_ingest::run::{ProviderRun, RunStage, RunState};
use hiraeth_ingest::{
    ApplyOptions, ProviderSourceInput, SnapshotInput, SnapshotStore, StageOptions, apply_run,
    approve_staged_candidates, get_run, insert_run, save_run, stage_records, store_snapshot,
    upsert_provider_source, validate_dataset,
};
use hiraeth_store::Store;
use serde_json::{Value, json};
use std::path::Path;
use time::OffsetDateTime;

/// Inputs for one fetchd ingestion attempt.
pub struct FetchIngestOptions<'a> {
    pub store: &'a mut Store,
    pub client: &'a FetchdClient,
    pub manifest: &'a ProviderManifest,
    pub manifest_checksum: &'a str,
    pub snapshot_root: &'a Path,
    /// Existing run for a worker job; `None` creates an operator run.
    pub provider_run_id: Option<&'a str>,
    pub requested_by: &'a str,
    pub now: i64,
    pub dry_run: bool,
    pub apply: bool,
    pub auto_approve: bool,
}

/// Fetch, snapshot, normalize, validate, stage, and optionally apply.
pub fn ingest_fetch(options: FetchIngestOptions<'_>) -> Result<Value> {
    let provider = options.manifest.provider.trim();
    if provider.is_empty() {
        bail!("manifest provider is required");
    }
    if !options.dry_run {
        upsert_provider_source(
            options.store,
            &ProviderSourceInput::from_manifest(options.manifest, Some(options.manifest_checksum)),
            options.now,
        )?;
    }

    let mut run = match options.provider_run_id {
        Some(run_id) => {
            let run = get_run(options.store, run_id)?
                .with_context(|| format!("provider run {run_id} does not exist"))?;
            if run.provider != provider {
                bail!(
                    "provider run {} belongs to {}, not {provider}",
                    run.id,
                    run.provider
                );
            }
            run
        }
        None => {
            let key = format!("fetch:{provider}:{}:{}", options.now, std::process::id());
            let run = ProviderRun::new(provider, &key, options.now)?;
            if options.dry_run {
                run
            } else {
                insert_run(
                    options.store,
                    &run,
                    Some(options.requested_by),
                    &json!({
                        "source": "fetchd",
                        "manifest_checksum": options.manifest_checksum,
                        "fetchd": true,
                    }),
                    options.now,
                )?
            }
        }
    };

    if options.dry_run {
        let outcome = options.client.fetch(options.manifest)?;
        if outcome.provider != provider {
            bail!(
                "fetchd returned provider {} for {provider}",
                outcome.provider
            );
        }
        let dataset = dataset_for(options.manifest, &outcome, options.now, None)?;
        let findings = validate_dataset(&dataset);
        return Ok(json!({
            "status": "dry_run",
            "provider": provider,
            "records": dataset.records.len(),
            "findings": findings,
            "pending_details": outcome.pending_details,
            "endpoint": outcome.endpoint,
        }));
    }

    if run.state == RunState::Quarantined {
        return Ok(json!({
            "status": "quarantined",
            "provider": provider,
            "provider_run_id": run.id,
            "reason": run.quarantine_reason,
        }));
    }
    if run.state == RunState::Applied {
        return Ok(json!({
            "status": "already_applied",
            "provider": provider,
            "provider_run_id": run.id,
        }));
    }
    if run.state == RunState::Staged {
        return finish_staged(
            options.store,
            &mut run,
            options.manifest,
            options.apply,
            options.auto_approve,
            options.now,
        );
    }
    if !matches!(run.state, RunState::Planned | RunState::Failed) {
        run.fail(
            RunStage::Fetching,
            "resuming an interrupted fetch run",
            options.now,
        )?;
        save_run(options.store, &run)?;
    }

    run.begin(options.now)?;
    save_run(options.store, &run)?;
    let outcome = match options.client.fetch(options.manifest) {
        Ok(outcome) if outcome.provider == provider => outcome,
        Ok(outcome) => {
            let error = format!(
                "fetchd returned provider {} for {provider}",
                outcome.provider
            );
            run.fail(RunStage::Fetching, &error, options.now)?;
            save_run(options.store, &run)?;
            return Err(anyhow::anyhow!(error));
        }
        Err(error) => {
            run.fail(RunStage::Fetching, error.to_string(), options.now)?;
            save_run(options.store, &run)?;
            return Err(anyhow::anyhow!(error));
        }
    };

    let snapshots = SnapshotStore::new(options.snapshot_root);
    let snapshot = store_snapshot(
        options.store,
        &snapshots,
        &SnapshotInput {
            provider: provider.to_string(),
            source_uri: outcome.endpoint.clone(),
            content_type: outcome.content_type.clone(),
            fetched_at: options.now,
            provider_run_id: Some(run.id.clone()),
            source_mode: options
                .manifest
                .effective_source_mode()
                .map(|mode| mode.as_str().to_string())
                .or_else(|| Some("fetchd".to_string())),
            http_status: Some(200),
            adapter_version: Some("hiraeth-ingest/fetchd".to_string()),
            http_metadata: json!({
                "fetchd": true,
                "pending_details": outcome.pending_details,
                "status": outcome.status,
            }),
        },
        &outcome.raw_body,
    )?;

    let dataset = dataset_for(
        options.manifest,
        &outcome,
        options.now,
        Some(snapshot.checksum.clone()),
    )?;
    let findings = validate_dataset(&dataset);
    if !findings.is_empty() {
        run.quarantine(
            format!("validation findings: {}", findings.len()),
            options.now,
        )?;
        save_run(options.store, &run)?;
        return Ok(json!({
            "status": "quarantined",
            "provider": provider,
            "provider_run_id": run.id,
            "snapshot_id": snapshot.id,
            "findings": findings,
            "records": dataset.records.len(),
        }));
    }

    run.advance(options.now)?; // normalized
    let stage = stage_records(
        options.store,
        &StageOptions {
            provider_run_id: &run.id,
            source_snapshot_id: Some(&snapshot.id),
            provider,
            force_pending_review: true,
            now: options.now,
        },
        &dataset.records,
    )?;
    run.record_counts(
        dataset.records.len() as u64,
        stage.staged as u64,
        findings.len() as u64,
        options.now,
    );
    run.advance(options.now)?; // validated
    run.advance(options.now)?; // staged
    save_run(options.store, &run)?;

    finish_staged(
        options.store,
        &mut run,
        options.manifest,
        options.apply,
        options.auto_approve,
        options.now,
    )
    .map(|mut value| {
        value["snapshot_id"] = json!(snapshot.id);
        value["records"] = json!(dataset.records.len());
        value["pending_details"] = json!(outcome.pending_details);
        value
    })
}

fn finish_staged(
    store: &mut Store,
    run: &mut ProviderRun,
    manifest: &ProviderManifest,
    apply: bool,
    auto_approve: bool,
    now: i64,
) -> Result<Value> {
    if !(apply || auto_approve) {
        return Ok(json!({
            "status": "staged",
            "provider": run.provider,
            "provider_run_id": run.id,
            "auto_approve": false,
        }));
    }
    let approved = approve_staged_candidates(
        store,
        &run.id,
        "hiraeth.ingest.fetch",
        if apply {
            "operator --apply"
        } else {
            "auto-approve"
        },
        now,
    )?;
    if auto_approve && !apply {
        let key = format!("apply:{}", run.id);
        let mut job = hiraeth_ingest::NewJob::new(
            "ingest.apply",
            json!({
                "provider_run_id": run.id,
                "source_mode": "fetchd",
                "license_note": manifest.permission_basis,
            }),
        );
        job = job.with_idempotency_key(key.clone());
        let (_, created) = hiraeth_ingest::JobStore::enqueue(store, &job, now)?;
        return Ok(json!({
            "status": "staged",
            "provider": run.provider,
            "provider_run_id": run.id,
            "auto_approve": true,
            "approved": approved,
            "apply_queued": created,
        }));
    }
    run.advance(now)?; // applying
    let apply_summary = apply_run(
        store,
        run,
        &ApplyOptions {
            license_note: manifest.permission_basis.as_deref(),
            source_checksum: None,
            source_mode: Some("fetchd"),
            now,
        },
    )?;
    run.advance(now)?; // applied
    save_run(store, run)?;
    Ok(json!({
        "status": "applied",
        "provider": run.provider,
        "provider_run_id": run.id,
        "approved": approved,
        "apply": apply_summary,
    }))
}

fn dataset_for(
    manifest: &ProviderManifest,
    outcome: &FetchdOutcome,
    now: i64,
    checksum: Option<String>,
) -> Result<Dataset> {
    let timestamp = OffsetDateTime::from_unix_timestamp(now)?;
    let retrieved_at = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        timestamp.year(),
        u8::from(timestamp.month()),
        timestamp.day(),
        timestamp.hour(),
        timestamp.minute(),
        timestamp.second()
    );
    let permissions = ProviderPermissions {
        provider: manifest.provider.clone(),
        source_urls: manifest.source_urls.clone(),
        source_hosts: manifest.source_hosts.clone(),
        cover_hosts: manifest.cover_hosts.clone(),
        permission_basis: manifest.permission_basis.clone(),
        cover_cache_policy: manifest.cover_cache_policy.clone(),
        excluded_content: manifest.excluded_content.clone(),
        takedown_contact: manifest.takedown_contact.clone(),
        not_legal_advice: manifest.not_legal_advice.clone(),
        extra: Default::default(),
    };
    let mut records = outcome.records.clone();
    for record in &mut records {
        if record.contributors.is_empty() {
            // Sourced records without a byline get the same explicit sentinel
            // the corpus uses; the web layer suppresses it. Never invent a
            // real name.
            record
                .contributors
                .push(hiraeth_ingest::record::Contributor {
                    name: "Unknown contributor".to_string(),
                    role: "author".to_string(),
                    position: Some(0),
                    extra: Default::default(),
                });
        }
        ensure_fetch_field_sources(record, manifest);
    }
    Ok(Dataset {
        provider: manifest.provider.clone(),
        retrieved_at: Some(retrieved_at),
        license_note: manifest.permission_basis.clone(),
        provider_permissions: Some(permissions),
        records,
        file: None,
        file_checksum: checksum,
        file_path: None,
        ..Dataset::default()
    })
}

fn ensure_fetch_field_sources(
    record: &mut hiraeth_ingest::record::Record,
    manifest: &ProviderManifest,
) {
    let rights_basis = manifest
        .permission_basis
        .clone()
        .unwrap_or_else(|| "fetchd operator-authorized refresh".to_string());
    let provider = manifest.provider.clone();
    let source_uri = record.source_uri.clone();
    let source_type = "publisher_dataset".to_string();
    let mut add = |field: &str| {
        record
            .field_sources
            .entry(field.to_string())
            .or_insert_with(|| hiraeth_ingest::record::FieldSource {
                provider: provider.clone(),
                source_uri: source_uri.clone(),
                source_type: source_type.clone(),
                rights_basis: rights_basis.clone(),
                extra: Default::default(),
            });
    };
    for field in &record.displayed_fields {
        add(field);
    }
    if record
        .edition
        .as_ref()
        .and_then(|edition| edition.page_count)
        .is_some()
    {
        add("page_count");
    }
    if record
        .work
        .as_ref()
        .is_some_and(|work| !work.subjects.is_empty())
    {
        add("subjects");
    }
    if record
        .work
        .as_ref()
        .and_then(|work| work.original_title.as_deref())
        .is_some()
    {
        add("original_title");
    }
    if record
        .edition
        .as_ref()
        .and_then(|edition| edition.language_code.as_deref())
        .is_some()
    {
        add("language_code");
    }
    if record
        .edition
        .as_ref()
        .and_then(|edition| edition.dimensions.as_ref())
        .is_some()
    {
        add("dimensions");
    }
}
