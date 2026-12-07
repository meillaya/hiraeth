mod fetch_ingest;
mod fetchd;

use anyhow::{Context, Result, bail};
use hiraeth_ingest as ingest;
use hiraeth_store::import::import_dir;
use hiraeth_store::{Store, stats};
use serde_json::json;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_DATASET_DIR: &str = "priv/catalog_sources/real_publishers";
const DEFAULT_MANIFEST_DIR: &str = "priv/catalog_sources/provider_manifests";
const DEFAULT_DB: &str = "tmp/hiraeth-rust.db";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("import") => import(&args[1..]),
        Some("stats") => stats_command(&args[1..]),
        Some("serve") => serve_command(&args[1..]),
        Some("all") => all_command(&args[1..]),
        Some("soak") => soak_command(&args[1..]),
        Some("entrypoint") => entrypoint_command(),
        Some("export-index") => export_index_command(&args[1..]),
        Some("export-site") => export_site_command(&args[1..]),
        Some("edge-publish") => edge_publish_command(&args[1..]),
        Some("edge-rollback") => edge_rollback_command(&args[1..]),
        Some("edge-gc") => edge_gc_command(&args[1..]),
        Some("publish-plan") => publish_plan_command(&args[1..]),
        Some("publish-local") => publish_local_command(&args[1..]),
        Some("publish-r2") => publish_r2_command(&args[1..]),
        Some("r2-create-bucket") => create_bucket_command(),
        Some("job-enqueue") => job_enqueue_command(&args[1..]),
        Some("job-run-once") => job_run_once_command(&args[1..]),
        Some("ingest") => ingest_command(&args[1..]),
        Some("jobs") => jobs_command(&args[1..]),
        Some("snapshot") => snapshot_command(&args[1..]),
        Some("audit") => audit_command(&args[1..]),
        Some("worker") => worker_command(&args[1..]),
        Some("providers") => providers_command(&args[1..]),
        Some("covers") => covers_command(&args[1..]),
        Some("help") | Some("--help") | Some("-h") | None => {
            usage();
            Ok(())
        }
        Some(other) => bail!("unknown command {other:?}; try `hiraeth help`"),
    }
}

fn covers_command(args: &[String]) -> Result<()> {
    use hiraeth_server::covers as cover_ops;
    match args.first().map(String::as_str) {
        Some("sync") => {
            let db = option(args, "--db")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
            let kind = if flag(args, "--variants") {
                "covers.variants"
            } else if flag(args, "--refresh") {
                "covers.refresh"
            } else {
                "covers.backfill"
            };
            let limit = option(args, "--limit")
                .map(|value| value.parse::<usize>())
                .transpose()
                .context("parse --limit")?
                .unwrap_or(50)
                .clamp(1, 500);
            let max_batches = option(args, "--max-batches")
                .map(|value| value.parse::<usize>())
                .transpose()
                .context("parse --max-batches")?
                .unwrap_or(10)
                .max(1);
            let result = cover_ops::sync(&db, kind, limit, max_batches)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "command": "covers sync",
                    "db": db.display().to_string(),
                    "result": result,
                }))?
            );
            Ok(())
        }
        Some("audit") => {
            let db = option(args, "--db")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
            let result = cover_ops::audit(&db)?;
            if flag(args, "--json") {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            Ok(())
        }
        Some("upload") => {
            let result = cover_ops::upload(std::path::Path::new(DEFAULT_DB))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "command": "covers upload",
                    "result": result,
                }))?
            );
            Ok(())
        }
        Some("purge") => {
            let db = option(args, "--db")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
            let request = cover_ops::PurgeRequest {
                asset_id: option(args, "--asset-id"),
                edition_id: option(args, "--edition-id"),
                source_url: option(args, "--source-url"),
            };
            if request.asset_id.is_none()
                && request.edition_id.is_none()
                && request.source_url.is_none()
            {
                bail!("covers purge requires --asset-id, --edition-id, or --source-url");
            }
            let cache_root = option(args, "--cache-root")
                .map(PathBuf::from)
                .unwrap_or_else(cover_ops::cache_root);
            let store = cover_ops::configured_store()?;
            let result = cover_ops::purge_asset(&db, &cache_root, store.as_deref(), &request)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "command": "covers purge",
                    "result": result,
                }))?
            );
            Ok(())
        }
        Some(other) => {
            bail!("unknown covers command {other:?}; try `hiraeth covers sync|audit|upload|purge`")
        }
        None => bail!(
            "usage: hiraeth covers sync --missing|--variants [--db <file>] | audit --json | upload | purge --asset-id <uuid>"
        ),
    }
}

fn import(args: &[String]) -> Result<()> {
    let dir = option(args, "--dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATASET_DIR));
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let reset = flag(args, "--reset");

    if !dir.is_dir() {
        bail!("dataset directory not found: {}", dir.display());
    }
    if reset {
        remove_if_exists(&db)?;
        remove_if_exists(&sqlite_sidecar(&db, "-wal"))?;
        remove_if_exists(&sqlite_sidecar(&db, "-shm"))?;
    }

    let mut store = Store::open(&db)?;
    let summary = import_dir(&mut store, &dir)?;
    let table_bytes = stats::table_bytes(&store.conn)?;
    let payload = json!({
        "command": "import",
        "dir": dir.display().to_string(),
        "db": db.display().to_string(),
        "summary": summary,
        "peak_rss_kib": peak_rss_kib(),
        "table_bytes": table_bytes,
    });
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

fn stats_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let store = Store::open(&db)?;
    let counts = stats::counts(&store.conn)?;
    let payload = json!({
        "command": "stats",
        "db": db.display().to_string(),
        "counts": counts,
        "db_bytes": stats::db_bytes(&store.conn)?,
        "table_bytes": stats::table_bytes(&store.conn)?,
    });
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

fn serve_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let site = option(args, "--site")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("artifacts/qa/rust/export-prod"));
    let port = option(args, "--port")
        .map(|value| value.parse::<u16>())
        .transpose()
        .context("parse --port")?
        .unwrap_or(4000);
    hiraeth_server::serve_blocking(db, site, port)
}

fn export_index_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let out = option(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("artifacts/qa/rust/export-index"));
    let base_url =
        option(args, "--base-url").unwrap_or_else(|| "https://hiraeth.example.com".to_string());
    let summary = hiraeth_server::export_index(&db, &out, &base_url)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn export_site_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let out = option(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("artifacts/qa/rust/export-site"));
    let base_url =
        option(args, "--base-url").unwrap_or_else(|| "https://hiraeth.example.com".to_string());
    let summary = hiraeth_server::export_site(&db, &out, &base_url)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn publish_plan_command(args: &[String]) -> Result<()> {
    let previous = option(args, "--previous").context("missing --previous manifest")?;
    let current = option(args, "--current").context("missing --current manifest")?;
    let plan = hiraeth_server::publish_plan(
        std::path::Path::new(&previous),
        std::path::Path::new(&current),
    )?;
    println!("{}", serde_json::to_string_pretty(&plan)?);
    Ok(())
}

fn publish_local_command(args: &[String]) -> Result<()> {
    let dir = option(args, "--dir").context("missing --dir site")?;
    let target = option(args, "--target").context("missing --target directory")?;
    let summary =
        hiraeth_server::publish_local(std::path::Path::new(&dir), std::path::Path::new(&target))?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn publish_r2_command(_args: &[String]) -> Result<()> {
    bail!("publish-r2 is retired; use `hiraeth edge-publish` for content-addressed releases")
}

fn create_bucket_command() -> Result<()> {
    let endpoint = std::env::var("R2_ENDPOINT").context("R2_ENDPOINT is required")?;
    let bucket = std::env::var("R2_BUCKET").context("R2_BUCKET is required")?;
    let access = std::env::var("R2_ACCESS_KEY_ID").context("R2_ACCESS_KEY_ID is required")?;
    let secret =
        std::env::var("R2_SECRET_ACCESS_KEY").context("R2_SECRET_ACCESS_KEY is required")?;
    let region = std::env::var("R2_REGION").unwrap_or_else(|_| "auto".to_string());
    let summary = hiraeth_server::create_bucket(&endpoint, &bucket, &access, &secret, &region)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn job_enqueue_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let kind = option(args, "--kind").context("missing --kind")?;
    let payload = option(args, "--payload").unwrap_or_else(|| "{}".to_string());
    let summary = hiraeth_server::enqueue_job(&db, &kind, &payload)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn job_run_once_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let summary = hiraeth_server::run_one_job(&db)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn providers_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("sync") => providers_sync_command(&args[1..]),
        Some(other) => bail!("unknown providers command {other:?}"),
        None => bail!("usage: hiraeth providers sync [--dir <manifest-dir>] [--db <sqlite-file>]"),
    }
}

fn providers_sync_command(args: &[String]) -> Result<()> {
    let dir = option(args, "--dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MANIFEST_DIR));
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    if !dir.is_dir() {
        bail!("provider manifest directory not found: {}", dir.display());
    }
    let mut store = Store::open(&db)?;
    let summary = ingest::sync_provider_sources(&mut store, &dir, unix_seconds())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "command": "providers sync",
            "db": db.display().to_string(),
            "summary": summary,
        }))?
    );
    Ok(())
}

fn ingest_command(args: &[String]) -> Result<()> {
    if option(args, "--fetchd-url").is_some() || option(args, "--provider").is_some() {
        return ingest_fetch_command(args);
    }
    let started = Instant::now();
    let dir = option(args, "--dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATASET_DIR));
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let apply = flag(args, "--apply");
    let snapshot_root = option(args, "--snapshot-root")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tmp/ingest-snapshots"));
    if !dir.is_dir() {
        bail!("dataset directory not found: {}", dir.display());
    }
    let db_bytes_before = file_bytes(&db);
    let mut store = Store::open(&db)?;
    let loaded = ingest::record::load_dir(&dir)?;
    let datasets = loaded
        .iter()
        .map(|loaded| loaded.dataset.clone())
        .collect::<Vec<_>>();
    let findings = ingest::validate::validate_datasets(&datasets);

    let mut providers = Vec::new();
    let mut totals = ingest::DiffSummary::default();
    for loaded_dataset in &loaded {
        let provider_findings = ingest::validate::validate_dataset(&loaded_dataset.dataset);
        let diff = ingest::candidate::classify_records(
            &store,
            &loaded_dataset.dataset.provider,
            &loaded_dataset.dataset.records,
        )?;
        totals.records += diff.records;
        totals.new += diff.new;
        totals.changed += diff.changed;
        totals.unchanged += diff.unchanged;
        totals.removed += diff.removed;
        totals.approved += diff.approved;
        totals.pending_review += diff.pending_review;
        providers.push(json!({
            "provider": loaded_dataset.dataset.provider,
            "file": loaded_dataset.file,
            "checksum": loaded_dataset.checksum,
            "records": loaded_dataset.dataset.records.len(),
            "findings": provider_findings.len(),
            "new": diff.new,
            "changed": diff.changed,
            "unchanged": diff.unchanged,
            "removed": diff.removed,
            "approved": diff.approved,
            "pending_review": diff.pending_review,
        }));
    }

    let mut applied = Vec::new();
    if apply {
        if !findings.is_empty() {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "command": "ingest",
                    "dry_run": false,
                    "dir": dir.display().to_string(),
                    "db": db.display().to_string(),
                    "datasets": loaded.len(),
                    "records": totals.records,
                    "findings": findings,
                    "providers": providers,
                    "applied": [],
                }))?
            );
            bail!("refusing to apply: validation findings block import");
        }
        let snapshots = ingest::SnapshotStore::new(&snapshot_root);
        for loaded_dataset in &loaded {
            applied.push(apply_corpus_dataset(
                &mut store,
                loaded_dataset,
                &snapshots,
                unix_seconds(),
            )?);
        }
    }

    checkpoint(&store)?;
    let db_bytes = stats::db_bytes(&store.conn)?;
    let payload = json!({
        "command": "ingest",
        "dry_run": !apply,
        "dir": dir.display().to_string(),
        "db": db.display().to_string(),
        "snapshot_root": snapshot_root.display().to_string(),
        "datasets": loaded.len(),
        "records": totals.records,
        "findings": findings,
        "diff": totals,
        "providers": providers,
        "applied": applied,
        "db_bytes_before": db_bytes_before,
        "db_bytes": db_bytes,
        "db_bytes_delta": db_bytes.saturating_sub(i64::try_from(db_bytes_before).unwrap_or(i64::MAX)),
        "elapsed_ms": started.elapsed().as_millis(),
    });
    println!("{}", serde_json::to_string_pretty(&payload)?);
    if !findings.is_empty() {
        bail!("validation findings block import");
    }
    Ok(())
}

fn ingest_fetch_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let provider =
        option(args, "--provider").context("--provider is required with --fetchd-url")?;
    let url = option(args, "--fetchd-url")
        .or_else(|| std::env::var("FETCHD_URL").ok())
        .context("--fetchd-url or FETCHD_URL is required")?;
    let token = std::env::var("FETCHD_TOKEN")
        .ok()
        .or_else(|| std::env::var("HIRAETH_SIDECAR_TOKEN").ok())
        .filter(|value| !value.trim().is_empty())
        .context("FETCHD_TOKEN is required")?;
    let manifests_dir = option(args, "--manifests-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MANIFEST_DIR));
    let snapshot_root = option(args, "--snapshot-root")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tmp/ingest-snapshots"));
    let dry_run = flag(args, "--dry-run");
    let apply = flag(args, "--apply");
    let manifest_path = manifests_dir.join(format!("{provider}.json"));
    let manifest_bytes = std::fs::read(&manifest_path)
        .with_context(|| format!("read manifest {}", manifest_path.display()))?;
    let checksum = ingest::sha256_hex(&manifest_bytes);
    let registry = hiraeth_fetch::manifest::ManifestRegistry::load_dir(&manifests_dir)
        .context("load provider manifests")?;
    let manifest = registry
        .get(&provider)
        .with_context(|| format!("provider {provider} is not in {}", manifests_dir.display()))?;
    let client = crate::fetchd::FetchdClient::new(&url, &token).map_err(anyhow::Error::msg)?;
    let mut store = Store::open(&db)?;
    let summary = crate::fetch_ingest::ingest_fetch(crate::fetch_ingest::FetchIngestOptions {
        store: &mut store,
        client: &client,
        manifest,
        manifest_checksum: &checksum,
        snapshot_root: &snapshot_root,
        provider_run_id: None,
        requested_by: "hiraeth.ingest.fetch",
        now: unix_seconds(),
        dry_run,
        apply,
        auto_approve: false,
    })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "command": "ingest fetchd",
            "db": db.display().to_string(),
            "provider": provider,
            "manifest_checksum": checksum,
            "dry_run": dry_run,
            "apply": apply,
            "result": summary,
        }))?
    );
    Ok(())
}

fn apply_corpus_dataset(
    store: &mut Store,
    loaded: &ingest::record::LoadedDataset,
    snapshots: &ingest::SnapshotStore,
    now: i64,
) -> Result<serde_json::Value> {
    let provider = loaded.dataset.provider.trim().to_string();
    let source_input = ingest::ProviderSourceInput::from_dataset(&loaded.dataset);
    let source = ingest::upsert_provider_source(store, &source_input, now)?;
    let key = ingest::idempotency_key(&provider, &loaded.checksum);
    let run = ingest::ProviderRun::new(&provider, &key, now)?;
    let mut run = ingest::insert_run(
        store,
        &run,
        Some("hiraeth.ingest"),
        &json!({
            "file": loaded.file,
            "checksum": loaded.checksum,
            "manifest_source": "real_publishers",
        }),
        now,
    )?;
    if run.state == ingest::RunState::Applied {
        return Ok(json!({
            "provider": provider,
            "provider_source": source.provider,
            "provider_run_id": run.id,
            "status": "already_applied",
            "records": loaded.dataset.records.len(),
        }));
    }
    if !matches!(
        run.state,
        ingest::RunState::Planned | ingest::RunState::Failed
    ) {
        bail!(
            "run {} is in state {} and is not resumable by this command",
            run.id,
            run.state.as_str()
        );
    }

    let outcome = drive_corpus_dataset(store, &mut run, loaded, snapshots, now);
    match outcome {
        Ok(value) => Ok(value),
        Err(error) => {
            let _ = run.fail(ingest::RunStage::Applying, error.to_string(), now);
            let _ = ingest::save_run(store, &run);
            let _ = ingest::append_ingestion_event(
                store,
                &run.id,
                &provider,
                "apply",
                "failed",
                Some(&error.to_string()),
                &json!({"file": loaded.file}),
                now,
            );
            Err(error)
        }
    }
}

fn drive_corpus_dataset(
    store: &mut Store,
    run: &mut ingest::ProviderRun,
    loaded: &ingest::record::LoadedDataset,
    snapshots: &ingest::SnapshotStore,
    now: i64,
) -> Result<serde_json::Value> {
    let provider = loaded.dataset.provider.as_str();
    run.begin(now)?;
    let bytes = std::fs::read(&loaded.path)
        .with_context(|| format!("read dataset {}", loaded.path.display()))?;
    let snapshot = ingest::store_snapshot(
        store,
        snapshots,
        &ingest::SnapshotInput {
            provider: provider.to_string(),
            source_uri: format!("corpus:{}", loaded.file),
            content_type: "application/json".to_string(),
            fetched_at: now,
            provider_run_id: Some(run.id.clone()),
            source_mode: Some("dataset".to_string()),
            http_status: None,
            adapter_version: Some("hiraeth-ingest-v1".to_string()),
            http_metadata: json!({
                "file": loaded.file,
                "checksum": loaded.checksum,
            }),
        },
        &bytes,
    )?;
    run.advance(now)?; // normalized
    let stage = ingest::stage_records(
        store,
        &ingest::StageOptions {
            provider_run_id: &run.id,
            source_snapshot_id: Some(&snapshot.id),
            provider,
            force_pending_review: false,
            now,
        },
        &loaded.dataset.records,
    )?;
    run.record_counts(
        loaded.dataset.records.len() as u64,
        stage.staged as u64,
        0,
        now,
    );
    run.advance(now)?; // validated
    run.advance(now)?; // staged
    run.advance(now)?; // applying
    let apply = ingest::apply_run(
        store,
        run,
        &ingest::ApplyOptions {
            license_note: loaded.dataset.license_note.as_deref(),
            source_checksum: Some(&loaded.checksum),
            source_mode: Some("dataset"),
            now,
        },
    )?;
    run.advance(now)?; // applied
    ingest::save_run(store, run)?;
    ingest::append_ingestion_event(
        store,
        &run.id,
        provider,
        "apply",
        "succeeded",
        Some("candidate apply committed"),
        &json!({
            "provider": provider,
            "applied": apply.applied,
            "unchanged": apply.unchanged,
            "skipped": apply.skipped,
            "snapshot_id": snapshot.id,
        }),
        now,
    )?;
    Ok(json!({
        "provider": provider,
        "provider_run_id": run.id,
        "snapshot_id": snapshot.id,
        "status": "applied",
        "stage": stage,
        "apply": apply,
    }))
}

fn jobs_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("run-once") => jobs_run_once_command(&args[1..]),
        Some("list") => jobs_list_command(&args[1..]),
        Some(other) => bail!("unknown jobs command {other:?}"),
        None => bail!("usage: hiraeth jobs run-once|list [--db <sqlite-file>]"),
    }
}

fn jobs_run_once_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let mut store = Store::open(&db)?;
    let now = unix_seconds();
    let Some(job) = ingest::JobStore::claim_kinds(
        &mut store,
        now,
        60,
        &[
            "noop",
            "ingest.apply",
            "covers.backfill",
            "covers.variants",
            "covers.refresh",
        ],
    )?
    else {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"command": "jobs run-once", "job": null}))?
        );
        return Ok(());
    };
    let owner = job
        .lease_owner
        .clone()
        .context("claimed job has no owner")?;
    let result: Result<serde_json::Value> = (|| match job.kind.as_str() {
        "noop" => Ok(json!({"status": "done"})),
        "ingest.apply" => {
            let run_id = job
                .payload
                .get("provider_run_id")
                .and_then(serde_json::Value::as_str)
                .context("ingest.apply payload requires provider_run_id")?;
            let run = ingest::get_run(&store, run_id)?.context("provider run does not exist")?;
            let summary = ingest::apply_run(
                &mut store,
                &run,
                &ingest::ApplyOptions {
                    license_note: job
                        .payload
                        .get("license_note")
                        .and_then(serde_json::Value::as_str),
                    source_checksum: job
                        .payload
                        .get("checksum")
                        .and_then(serde_json::Value::as_str),
                    source_mode: job
                        .payload
                        .get("source_mode")
                        .and_then(serde_json::Value::as_str),
                    now,
                },
            )?;
            Ok(serde_json::to_value(summary)?)
        }
        kind if kind.starts_with("covers.") => {
            hiraeth_server::covers::run_job(&db, kind, &job.payload)
        }
        other => bail!("unsupported job kind {other:?}"),
    })();
    match result {
        Ok(value) => {
            ingest::JobStore::complete(&mut store, &job.id, &owner, unix_seconds())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "command": "jobs run-once",
                    "job": job,
                    "result": value,
                    "status": "done",
                }))?
            );
            Ok(())
        }
        Err(error) => {
            let state = ingest::JobStore::fail(
                &mut store,
                &job.id,
                &owner,
                &error.to_string(),
                unix_seconds(),
                30,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "command": "jobs run-once",
                    "job": job,
                    "error": error.to_string(),
                    "state": state,
                }))?
            );
            bail!("job failed: {error}")
        }
    }
}

fn jobs_list_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let state = option(args, "--state")
        .map(|value| {
            ingest::JobState::parse(&value).with_context(|| format!("unknown job state {value:?}"))
        })
        .transpose()?;
    let store = Store::open(&db)?;
    let jobs = ingest::JobStore::list(&store, state)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "command": "jobs list",
            "jobs": jobs,
        }))?
    );
    Ok(())
}

fn snapshot_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("list") => snapshot_list_command(&args[1..]),
        Some(other) => bail!("unknown snapshot command {other:?}"),
        None => bail!("usage: hiraeth snapshot list [--db <sqlite-file>] [--provider <slug>]"),
    }
}

fn snapshot_list_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let provider = option(args, "--provider");
    let limit = option(args, "--limit")
        .map(|value| value.parse::<usize>())
        .transpose()
        .context("parse --limit")?
        .unwrap_or(100);
    let store = Store::open(&db)?;
    let snapshots = ingest::list_snapshots(&store, provider.as_deref(), limit)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "command": "snapshot list",
            "db": db.display().to_string(),
            "snapshots": snapshots,
        }))?
    );
    Ok(())
}

fn audit_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("export") => audit_export_command(&args[1..]),
        Some(other) => bail!("unknown audit command {other:?}"),
        None => bail!("usage: hiraeth audit export --out <file> [--db <sqlite-file>]"),
    }
}

fn audit_export_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let out = option(args, "--out").context("missing --out <file>")?;
    let store = Store::open(&db)?;
    let export = ingest::audit_export(&store)?;
    let out = PathBuf::from(out);
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create audit output directory {}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(&export)?;
    std::fs::write(&out, &body).with_context(|| format!("write audit export {}", out.display()))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "command": "audit export",
            "db": db.display().to_string(),
            "out": out.display().to_string(),
            "bytes": body.len(),
            "counts": export["counts"],
        }))?
    );
    Ok(())
}

fn checkpoint(store: &Store) -> Result<()> {
    store
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;")
        .context("checkpoint database")?;
    Ok(())
}

fn file_bytes(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn run_worker(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let once = flag(args, "--once");
    let interval_seconds = option(args, "--interval-seconds")
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("parse --interval-seconds")?
        .unwrap_or(5);
    let lease_seconds = option(args, "--lease-seconds")
        .map(|value| value.parse::<i64>())
        .transpose()
        .context("parse --lease-seconds")?
        .unwrap_or(60);
    let snapshot_root = option(args, "--snapshot-root")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tmp/ingest-snapshots"));
    let manifests_dir = option(args, "--manifests-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MANIFEST_DIR));
    let auto_approve = flag(args, "--auto-approve")
        || std::env::var("HIRAETH_AUTO_APPROVE")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes"
                )
            })
            .unwrap_or(false);
    let fetchd = worker_fetchd_client(args)?;
    let registry = if fetchd.is_some() {
        Some(hiraeth_fetch::manifest::ManifestRegistry::load_dir(
            &manifests_dir,
        )?)
    } else {
        None
    };
    let manifest_providers = registry.as_ref().map(|registry| {
        registry
            .providers()
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
    });
    let mut store = Store::open(&db)?;
    let mut processed = 0usize;
    let mut scheduled_total = 0usize;
    loop {
        let now = unix_seconds();
        let kill_switch = std::env::var("HIRAETH_SCHEDULED_INGEST")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "false" | "0" | "no"
                )
            })
            .unwrap_or(false);
        let schedule = ingest::schedule_due_providers_filtered(
            &mut store,
            now,
            kill_switch,
            "hiraeth.worker",
            manifest_providers.as_ref(),
        )?;
        scheduled_total += schedule.scheduled;
        let mut kinds = vec![
            "ingest.apply",
            "export-index",
            "covers.backfill",
            "covers.variants",
            "covers.refresh",
        ];
        if fetchd.is_some() && !kill_switch {
            kinds.push("ingest.fetch");
        }
        let claimed = ingest::JobStore::claim_kinds(&mut store, now, lease_seconds, &kinds)?;
        let Some(job) = claimed else {
            if once {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(interval_seconds.max(1)));
            continue;
        };
        let owner = job
            .lease_owner
            .clone()
            .context("claimed job has no owner")?;
        let result: Result<serde_json::Value> = (|| match job.kind.as_str() {
            "ingest.apply" => {
                let run_id = job
                    .payload
                    .get("provider_run_id")
                    .and_then(serde_json::Value::as_str)
                    .context("ingest.apply payload requires provider_run_id")?;
                let mut run =
                    ingest::get_run(&store, run_id)?.context("provider run does not exist")?;
                let summary = ingest::apply_run(
                    &mut store,
                    &run,
                    &ingest::ApplyOptions {
                        license_note: job
                            .payload
                            .get("license_note")
                            .and_then(serde_json::Value::as_str),
                        source_checksum: job
                            .payload
                            .get("checksum")
                            .and_then(serde_json::Value::as_str),
                        source_mode: job
                            .payload
                            .get("source_mode")
                            .and_then(serde_json::Value::as_str),
                        now,
                    },
                )?;
                while run.state != ingest::RunState::Applied {
                    if run.advance(now).is_err() {
                        break;
                    }
                }
                ingest::save_run(&mut store, &run)?;
                Ok(serde_json::to_value(summary)?)
            }
            "ingest.fetch" => {
                let run_id = job
                    .payload
                    .get("provider_run_id")
                    .and_then(serde_json::Value::as_str)
                    .context("ingest.fetch payload requires provider_run_id")?;
                let client = fetchd.as_ref().context("fetchd client is not configured")?;
                let registry = registry.as_ref().context("manifests are not loaded")?;
                let run =
                    ingest::get_run(&store, run_id)?.context("provider run does not exist")?;
                let manifest = registry
                    .get(&run.provider)
                    .with_context(|| format!("manifest for {} is missing", run.provider))?;
                let checksum = manifest_checksum(&manifests_dir, &run.provider)?;
                Ok(crate::fetch_ingest::ingest_fetch(
                    crate::fetch_ingest::FetchIngestOptions {
                        store: &mut store,
                        client,
                        manifest,
                        manifest_checksum: &checksum,
                        snapshot_root: &snapshot_root,
                        provider_run_id: Some(&run.id),
                        requested_by: "hiraeth.worker",
                        now,
                        dry_run: false,
                        apply: false,
                        auto_approve,
                    },
                )?)
            }
            "export-index" => {
                let out = job
                    .payload
                    .get("out")
                    .and_then(serde_json::Value::as_str)
                    .context("export-index payload.out is required")?;
                let base_url = job
                    .payload
                    .get("base_url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("https://hiraeth.example.com");
                hiraeth_server::export_index(&db, std::path::Path::new(out), base_url)
            }
            kind if kind.starts_with("covers.") => {
                hiraeth_server::covers::run_job(&db, kind, &job.payload)
            }
            other => bail!("unsupported job kind {other:?}"),
        })();
        match result {
            Ok(value) => {
                ingest::JobStore::complete(&mut store, &job.id, &owner, unix_seconds())?;
                processed += 1;
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "event": "job.done",
                        "id": job.id,
                        "kind": job.kind,
                        "result": value,
                    }))?
                );
            }
            Err(error) => {
                let state = ingest::JobStore::fail(
                    &mut store,
                    &job.id,
                    &owner,
                    &error.to_string(),
                    unix_seconds(),
                    30,
                )?;
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "event": "job.failed",
                        "id": job.id,
                        "kind": job.kind,
                        "state": state,
                        "error": error.to_string(),
                    }))?
                );
            }
        }
        if once {
            break;
        }
    }
    println!(
        "{}",
        serde_json::to_string(&json!({
            "command": "worker",
            "db": db.display().to_string(),
            "once": once,
            "processed": processed,
            "scheduled_runs": scheduled_total,
            "auto_approve": auto_approve,
            "fetchd_configured": fetchd.is_some(),
        }))?
    );
    Ok(())
}

fn worker_command(args: &[String]) -> Result<()> {
    run_worker(args)
}

/// Run the static export in a child process.
///
/// Rendering the catalogue needs ~90 MB of scratch heap. Keeping that work in
/// the long-lived server process leaves the allocator holding the arenas after
/// every refresh, so the container's memory ratchets up by roughly the size of
/// an export per cycle. The child exits as soon as the tree is written; the
/// parent only swaps the finished directory into place.
fn export_site_in_child(
    db: &std::path::Path,
    out: &std::path::Path,
    base_url: &str,
) -> Result<serde_json::Value> {
    let exe = std::env::current_exe().context("find the hiraeth binary")?;
    let output = std::process::Command::new(&exe)
        .arg("export-site")
        .arg("--db")
        .arg(db)
        .arg("--out")
        .arg(out)
        .arg("--base-url")
        .arg(base_url)
        .output()
        .with_context(|| format!("run {} export-site", exe.display()))?;
    if !output.status.success() {
        bail!(
            "export-site failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(serde_json::from_str(stdout.trim()).unwrap_or(serde_json::Value::Null))
}

/// Export and publish an edge release in a child process, so the render heap
/// dies with it. The child prints a JSON summary; the parent only stamps the
/// result and keeps serving.
fn edge_publish_in_child(db: &std::path::Path, base_url: &str) -> Result<serde_json::Value> {
    let exe = std::env::current_exe().context("find the hiraeth binary")?;
    let output = std::process::Command::new(&exe)
        .arg("edge-publish")
        .arg("--db")
        .arg(db)
        .arg("--base-url")
        .arg(base_url)
        .output()
        .with_context(|| format!("run {} edge-publish", exe.display()))?;
    if !output.status.success() {
        bail!(
            "edge-publish failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(serde_json::from_str(stdout.trim()).unwrap_or(serde_json::Value::Null))
}

/// Bridges the renderer's sink to the edge release builder.
struct EdgeSink(hiraeth_edge::ReleaseSink);

impl hiraeth_server::SiteSink for EdgeSink {
    fn put(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.0.add(path, bytes)
    }
}

/// `--dry-run` renders into this instead of the bucket, so the streaming export
/// can be checked (and timed) without touching the live release. It builds the
/// manifest too, which prints the release id the publish would create.
struct CountingSink {
    plan: hiraeth_edge::BlobPlan,
    bytes: u64,
}

impl CountingSink {
    fn new() -> Self {
        Self {
            plan: hiraeth_edge::BlobPlan::with_existing(std::collections::HashSet::new()),
            bytes: 0,
        }
    }
}

impl hiraeth_server::SiteSink for CountingSink {
    fn put(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.plan.record(path, bytes);
        self.bytes += bytes.len() as u64;
        Ok(())
    }
}

/// Render the catalogue straight into an immutable release: every page is
/// hashed and uploaded as it is produced, so no staging tree is ever written to
/// the container volume. Called by the `all` process as a child (the render
/// heap dies with it) and available by hand.
fn edge_publish_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let base_url = option(args, "--base-url")
        .or_else(|| std::env::var("HIRAETH_BASE_URL").ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://hiraeth.meillaya.com".to_string());
    let started = Instant::now();
    if flag(args, "--dry-run") {
        let mut sink = CountingSink::new();
        let exported = hiraeth_server::export_site_into(&db, &base_url, &mut sink)
            .context("render the static site")?;
        let files = sink.plan.into_files();
        println!(
            "{}",
            serde_json::to_string(&json!({
                "export": exported,
                "dry_run": true,
                "release": hiraeth_edge::release_id(&files),
                "files": files.len(),
                "bytes": sink.bytes,
                "elapsed_ms": started.elapsed().as_millis(),
            }))?
        );
        return Ok(());
    }
    let config = hiraeth_edge::Config::from_env()?;
    let mut sink = EdgeSink(hiraeth_edge::ReleaseSink::open(&config).context("open the release")?);
    let exported = hiraeth_server::export_site_into(&db, &base_url, &mut sink)
        .context("export the static site")?;
    let published = sink.0.finish().context("publish the edge release")?;
    println!(
        "{}",
        serde_json::to_string(&json!({
            "export": exported,
            "release": published.release,
            "files": published.files,
            "published": published,
            "elapsed_ms": started.elapsed().as_millis(),
        }))?
    );
    Ok(())
}

/// Delete blobs no retained release references and manifests past retention.
/// Dry-run unless `--apply` is given.
fn edge_gc_command(args: &[String]) -> Result<()> {
    let keep = option(args, "--keep")
        .map(|value| value.parse::<usize>())
        .transpose()
        .context("parse --keep")?
        .unwrap_or(5);
    let grace_hours = option(args, "--grace-hours")
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("parse --grace-hours")?
        .unwrap_or(24);
    let config = hiraeth_edge::Config::from_env()?;
    let options = hiraeth_edge::GcOptions {
        keep,
        grace: std::time::Duration::from_secs(grace_hours.saturating_mul(3600)),
        dry_run: !flag(args, "--apply"),
    };
    let summary = hiraeth_edge::gc(&config, &options)?;
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

fn edge_rollback_command(args: &[String]) -> Result<()> {
    let release =
        option(args, "--release").context("edge-rollback needs the release id: --release <id>")?;
    let config = hiraeth_edge::Config::from_env()?;
    let summary = hiraeth_edge::rollback(&config, &release)?;
    println!(
        "{}",
        serde_json::to_string(&json!({"rolled_back": release, "summary": summary}))?
    );
    Ok(())
}

/// Single-process production mode: export the static tree, run the canonical
/// worker loop in a background thread, and serve the read paths. This is the
/// deployment shape for a SQLite volume that can only be mounted by one
/// service.
fn all_command(args: &[String]) -> Result<()> {
    let db = option(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB));
    let site = option(args, "--site")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("artifacts/qa/rust/export-site"));
    let port = option(args, "--port")
        .map(|value| value.parse::<u16>())
        .transpose()
        .context("parse --port")?
        .unwrap_or(4000);
    let base_url = option(args, "--base-url")
        .or_else(|| std::env::var("HIRAETH_BASE_URL").ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://hiraeth.up.railway.app".to_string());
    // `r2` means the edge Worker serves the export from the bucket; the origin
    // renders only the dynamic pages and never keeps a static tree in memory.
    let publish_site = std::env::var("HIRAETH_STATIC_MODE")
        .map(|value| value.trim().eq_ignore_ascii_case("r2"))
        .unwrap_or(false);

    if !flag(args, "--skip-export") {
        let started = std::time::Instant::now();
        if publish_site {
            let stamp_path = PathBuf::from(format!("{}.publish.stamp", site.display()));
            let stamp = site_publish_stamp(&db, &base_url);
            let unchanged =
                std::fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str());
            if unchanged {
                // A restart with the same binary, base URL, and database: the
                // edge already serves this content, so skip the whole publish.
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "event": "startup.publish.skip",
                        "site": site.display().to_string(),
                    }))?
                );
            } else {
                // Render + publish in a child. The release is content
                // addressed and the pointer flips only after every blob and
                // the manifest are in R2, so a failure keeps the previous
                // release serving (the Worker falls back to this origin only
                // for a miss).
                let published = edge_publish_in_child(&db, &base_url);
                match published {
                    Ok(summary) => {
                        let _ = std::fs::write(&stamp_path, &stamp);
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "event": "startup.publish",
                                "site": site.display().to_string(),
                                "elapsed_ms": started.elapsed().as_millis(),
                                "summary": summary,
                            }))?
                        );
                    }
                    Err(error) => eprintln!(
                        "{}",
                        serde_json::to_string(&json!({
                            "event": "startup.publish.error",
                            "error": error.to_string(),
                        }))?
                    ),
                }
            }
        } else {
            let staging = PathBuf::from(format!("{}.boot", site.display()));
            let previous = PathBuf::from(format!("{}.previous", site.display()));
            let summary = export_site_in_child(&db, &staging, &base_url)
                .context("export the static site before serving")?;
            if previous.exists() {
                let _ = std::fs::remove_dir_all(&previous);
            }
            if site.exists() {
                std::fs::rename(&site, &previous).context("stage the previous site")?;
            }
            std::fs::rename(&staging, &site).context("swap in the boot site")?;
            let _ = std::fs::remove_dir_all(&previous);
            // The export child released its pages before exiting; a second pass
            // catches files that were still in writeback and are now clean.
            hiraeth_server::release_export_cache(&site);
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "event": "startup.export",
                    "site": site.display().to_string(),
                    "elapsed_ms": started.elapsed().as_millis(),
                    "summary": summary,
                }))?
            );
        }
    }

    let mut worker_args = vec!["--db".to_string(), db.display().to_string()];
    for name in [
        "--fetchd-url",
        "--manifests-dir",
        "--snapshot-root",
        "--interval-seconds",
        "--lease-seconds",
    ] {
        if let Some(value) = option(args, name) {
            worker_args.push(name.to_string());
            worker_args.push(value);
        }
    }
    if flag(args, "--auto-approve") {
        worker_args.push("--auto-approve".to_string());
    }
    std::thread::spawn(move || {
        if let Err(error) = run_worker(&worker_args) {
            eprintln!(
                "{}",
                serde_json::to_string(&json!({
                    "event": "worker.error",
                    "error": error.to_string(),
                }))
                .unwrap_or_else(|_| "{\"event\":\"worker.error\"}".to_string())
            );
        }
    });

    println!(
        "{}",
        serde_json::to_string(&json!({
            "event": "startup.all",
            "db": db.display().to_string(),
            "site": site.display().to_string(),
            "port": port,
        }))?
    );
    let refresh_seconds = std::env::var("HIRAETH_EXPORT_REFRESH_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(900);
    if refresh_seconds > 0 {
        spawn_export_refresh(
            db.clone(),
            site.clone(),
            base_url.clone(),
            refresh_seconds,
            publish_site,
        );
    }
    hiraeth_server::serve_blocking(db, site, port)
}

/// Atomically refresh the static export on a fixed interval. The live tree is
/// only swapped after the next tree is complete; a failed refresh leaves the
/// previous export serving.
fn spawn_export_refresh(
    db: PathBuf,
    site: PathBuf,
    base_url: String,
    interval_seconds: u64,
    publish: bool,
) {
    std::thread::spawn(move || {
        // The database file and its WAL change whenever a write commits, so an
        // idle worker does not need a re-export (and its transient memory) at
        // every interval.
        let mut last_stamp = database_stamp(&db);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(interval_seconds.max(60)));
            let stamp = database_stamp(&db);
            if stamp == last_stamp {
                continue;
            }
            if publish {
                let stamp_path = PathBuf::from(format!("{}.publish.stamp", site.display()));
                let stamp_value = site_publish_stamp(&db, &base_url);
                let started = std::time::Instant::now();
                match edge_publish_in_child(&db, &base_url) {
                    Ok(summary) => {
                        let _ = std::fs::write(&stamp_path, &stamp_value);
                        last_stamp = stamp;
                        println!(
                            "{}",
                            serde_json::to_string(&json!({
                                "event": "export.publish",
                                "elapsed_ms": started.elapsed().as_millis(),
                                "summary": summary,
                            }))
                            .unwrap_or_default()
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "{}",
                            serde_json::to_string(&json!({
                                "event": "export.publish.error",
                                "error": error.to_string(),
                            }))
                            .unwrap_or_default()
                        );
                    }
                }
                continue;
            }
            let next = PathBuf::from(format!("{}.next", site.display()));
            let previous = PathBuf::from(format!("{}.previous", site.display()));
            let started = std::time::Instant::now();
            let result = export_site_in_child(&db, &next, &base_url);
            match result {
                Ok(summary) => {
                    if previous.exists() {
                        let _ = std::fs::remove_dir_all(&previous);
                    }
                    if site.exists() {
                        let _ = std::fs::rename(&site, &previous);
                    }
                    let swapped = std::fs::rename(&next, &site);
                    if let Err(error) = swapped {
                        // Restore the old tree if the swap failed.
                        let _ = std::fs::rename(&previous, &site);
                        eprintln!(
                            "{}",
                            serde_json::to_string(&json!({
                                "event": "export.refresh.error",
                                "error": error.to_string(),
                            }))
                            .unwrap_or_default()
                        );
                        continue;
                    }
                    let _ = std::fs::remove_dir_all(&previous);
                    hiraeth_server::release_export_cache(&site);
                    last_stamp = stamp;
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "event": "export.refresh",
                            "site": site.display().to_string(),
                            "elapsed_ms": started.elapsed().as_millis(),
                            "summary": summary,
                        }))
                        .unwrap_or_default()
                    );
                }
                Err(error) => {
                    eprintln!(
                        "{}",
                        serde_json::to_string(&json!({
                            "event": "export.refresh.error",
                            "error": error.to_string(),
                        }))
                        .unwrap_or_default()
                    );
                }
            }
        }
    });
}

/// A cheap change fingerprint for the refresh loop: length and mtime of the
/// database file and its write-ahead log (both change on commit).
fn database_stamp(db: &std::path::Path) -> (u64, u128, u64, u128) {
    let stamp = |path: &std::path::Path| match std::fs::metadata(path) {
        Ok(meta) => {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|since| since.as_nanos())
                .unwrap_or(0);
            (meta.len(), modified)
        }
        Err(_) => (0, 0),
    };
    let (db_len, db_modified) = stamp(db);
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let (wal_len, wal_modified) = stamp(&wal);
    (db_len, db_modified, wal_len, wal_modified)
}

fn binary_stamp() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| format!("{}:{:?}", meta.len(), meta.modified().ok()))
        .unwrap_or_default()
}

/// What the edge copy corresponds to: the binary (the renderer) and the
/// canonical URL. A restart with the same values skips the export; content
/// changes are still published by the refresh loop's database stamp.
/// What the published release must reflect: the binary, the public base URL,
/// and the database state. Including the database matters: a data change that
/// lands before a restart used to leave the boot publish skipped and the edge
/// serving the previous release until the next refresh.
fn site_publish_stamp(db: &std::path::Path, base_url: &str) -> String {
    let (db_len, db_modified, wal_len, wal_modified) = database_stamp(db);
    format!(
        "{}\n{base_url}\n{db_len}\n{db_modified}\n{wal_len}\n{wal_modified}\n",
        binary_stamp()
    )
}

fn soak_command(args: &[String]) -> Result<()> {
    let base_url = option(args, "--base-url")
        .or_else(|| std::env::var("HIRAETH_BASE_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:4000".to_string());
    let base_url = base_url.trim_end_matches('/').to_string();
    let duration_seconds = option(args, "--duration-seconds")
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("parse --duration-seconds")?
        .or_else(|| {
            std::env::var("HIRAETH_SOAK_DURATION_SECONDS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(604_800);
    let interval_seconds = option(args, "--interval-seconds")
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("parse --interval-seconds")?
        .unwrap_or(10)
        .max(1);
    let out = option(args, "--out")
        .or_else(|| std::env::var("HIRAETH_SOAK_OUT").ok())
        .map(PathBuf::from);
    if let Some(path) = &out
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)?;
    }
    let paths = [
        "/health",
        "/ready",
        "/",
        "/browse",
        "/books/dalkey-archive-the-middle-bone",
        "/api/v1/books?page_size=24",
        "/sitemap.xml",
    ];
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(duration_seconds);
    let mut cycle = 0u64;
    let mut requests = 0u64;
    let mut failures = 0u64;
    let mut latencies = Vec::new();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .http_status_as_error(false)
        .user_agent("HiraethSoak/0.1")
        .build()
        .into();
    let mut out_file = match &out {
        Some(path) => Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?,
        ),
        None => None,
    };
    use std::io::Write;
    while std::time::Instant::now() < deadline {
        cycle += 1;
        for path in paths {
            let url = format!("{base_url}{path}");
            let started_request = std::time::Instant::now();
            let result = agent.get(&url).call();
            let elapsed_ms = started_request.elapsed().as_millis() as u64;
            requests += 1;
            latencies.push(elapsed_ms);
            let (status, bytes, error) = match result {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    let bytes = response
                        .body_mut()
                        .with_config()
                        .limit(16 * 1024 * 1024)
                        .read_to_vec()
                        .map(|body| body.len() as u64)
                        .unwrap_or(0);
                    (status, bytes, None)
                }
                Err(error) => (0u16, 0u64, Some(error.to_string())),
            };
            let ok = status == 200;
            if !ok {
                failures += 1;
            }
            let record = json!({
                "ts": unix_seconds(),
                "cycle": cycle,
                "path": path,
                "status": status,
                "bytes": bytes,
                "ms": elapsed_ms,
                "ok": ok,
                "error": error,
            });
            let line = serde_json::to_string(&record)?;
            println!("{line}");
            if let Some(file) = out_file.as_mut() {
                writeln!(file, "{line}")?;
                file.flush()?;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        std::thread::sleep(std::time::Duration::from_secs(interval_seconds));
    }
    latencies.sort_unstable();
    let p95 = latencies
        .get(((latencies.len() as f64 * 0.95) as usize).saturating_sub(1))
        .copied()
        .unwrap_or(0);
    let summary = json!({
        "event": "soak.summary",
        "base_url": base_url,
        "duration_seconds": started.elapsed().as_secs(),
        "cycles": cycle,
        "requests": requests,
        "failures": failures,
        "error_rate": if requests == 0 { 0.0 } else { failures as f64 / requests as f64 },
        "p95_ms": p95,
        "max_ms": latencies.last().copied().unwrap_or(0),
    });
    println!("{}", serde_json::to_string(&summary)?);
    if let Some(file) = out_file.as_mut() {
        writeln!(file, "{}", serde_json::to_string(&summary)?)?;
    }
    Ok(())
}

fn entrypoint_command() -> Result<()> {
    let role = std::env::var("HIRAETH_ROLE")
        .unwrap_or_else(|_| "all".to_string())
        .trim()
        .to_ascii_lowercase();
    let db = std::env::var("HIRAETH_DB_PATH").unwrap_or_else(|_| DEFAULT_DB.to_string());
    let site =
        std::env::var("HIRAETH_SITE").unwrap_or_else(|_| "artifacts/qa/rust/export-g6".to_string());
    let port = std::env::var("HIRAETH_PORT").unwrap_or_else(|_| "4000".to_string());
    if matches!(role.as_str(), "" | "all" | "app" | "worker") {
        bootstrap_database(std::path::Path::new(&db))?;
        ensure_provider_sources(std::path::Path::new(&db))?;
    }
    let mut args = vec![
        "--db".to_string(),
        db,
        "--site".to_string(),
        site,
        "--port".to_string(),
        port,
    ];
    if let Ok(url) = std::env::var("FETCHD_URL")
        && !url.trim().is_empty()
    {
        args.push("--fetchd-url".to_string());
        args.push(url);
    }
    if let Ok(dir) = std::env::var("HIRAETH_PROVIDER_MANIFESTS_DIR") {
        args.push("--manifests-dir".to_string());
        args.push(dir);
    }
    if std::env::var("HIRAETH_AUTO_APPROVE")
        .map(|value| matches!(value.trim(), "true" | "1" | "yes"))
        .unwrap_or(false)
    {
        args.push("--auto-approve".to_string());
    }
    match role.as_str() {
        "" | "all" | "app" => all_command(&args),
        "serve" | "web" => serve_command(&args),
        "worker" => worker_command(&args),
        "soak" => soak_command(&args),
        "fetchd" | "fetch" => {
            let binary = std::env::var("HIRAETH_FETCHD_BIN")
                .unwrap_or_else(|_| "/usr/local/bin/hiraeth-fetchd".to_string());
            let status = std::process::Command::new(&binary)
                .status()
                .with_context(|| format!("run {binary}"))?;
            if !status.success() {
                bail!("hiraeth-fetchd exited with {status}");
            }
            Ok(())
        }
        other => bail!("unknown HIRAETH_ROLE {other:?}; use all|serve|worker|fetchd|soak"),
    }
}

/// Seed `provider_sources` from the governed manifests on first boot. Cheap,
/// idempotent, and skipped when a migrated database already has sources.
fn ensure_provider_sources(db: &std::path::Path) -> Result<()> {
    let dir = std::env::var("HIRAETH_PROVIDER_MANIFESTS_DIR")
        .unwrap_or_else(|_| DEFAULT_MANIFEST_DIR.to_string());
    let dir = PathBuf::from(dir);
    if !dir.is_dir() {
        return Ok(());
    }
    let mut store = hiraeth_store::Store::open(db)?;
    let count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM provider_sources", [], |row| {
            row.get(0)
        })?;
    if count > 0 {
        return Ok(());
    }
    let summary = hiraeth_ingest::sync_provider_sources(&mut store, &dir, unix_seconds())?;
    println!(
        "{}",
        serde_json::to_string(&json!({
            "event": "startup.providers",
            "directory": dir.display().to_string(),
            "summary": summary,
        }))?
    );
    Ok(())
}

/// First-boot Postgres→SQLite migration inside the deployed volume. The
/// migration is transactional and idempotent; a marker prevents reruns after a
/// successful cutover.
fn bootstrap_database(db: &std::path::Path) -> Result<()> {
    let marker = db.with_extension("migrated");
    if marker.exists() {
        return Ok(());
    }
    let ready = db
        .metadata()
        .map(|metadata| metadata.len() > 1_000_000)
        .unwrap_or(false);
    if ready {
        let _ = std::fs::write(&marker, b"existing\n");
        return Ok(());
    }
    let Ok(url) = std::env::var("DATABASE_URL") else {
        return Ok(());
    };
    if url.trim().is_empty() {
        return Ok(());
    }
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let binary = std::env::var("HIRAETH_MIGRATE_BIN")
        .unwrap_or_else(|_| "/usr/local/bin/hiraeth-migrate".to_string());
    let report = db.with_extension("migrate-report.json");
    println!(
        "{}",
        serde_json::to_string(&json!({
            "event": "startup.migrate",
            "db": db.display().to_string(),
            "report": report.display().to_string(),
        }))?
    );
    let status = std::process::Command::new(&binary)
        .arg("--postgres-url")
        .arg(&url)
        .arg("--db")
        .arg(db)
        .arg("--report")
        .arg(&report)
        .status()
        .with_context(|| format!("run {binary}"))?;
    if !status.success() {
        bail!("Postgres to SQLite migration failed with {status}");
    }
    std::fs::write(&marker, b"migrated\n")?;
    Ok(())
}

fn worker_fetchd_client(args: &[String]) -> Result<Option<crate::fetchd::FetchdClient>> {
    let url = option(args, "--fetchd-url")
        .or_else(|| std::env::var("FETCHD_URL").ok())
        .filter(|value| !value.trim().is_empty());
    let token = std::env::var("FETCHD_TOKEN")
        .ok()
        .or_else(|| std::env::var("HIRAETH_SIDECAR_TOKEN").ok())
        .filter(|value| !value.trim().is_empty());
    match (url, token) {
        (Some(url), Some(token)) => Ok(Some(
            crate::fetchd::FetchdClient::new(&url, &token).map_err(anyhow::Error::msg)?,
        )),
        (None, None) => Ok(None),
        (Some(_), None) => bail!("FETCHD_TOKEN is required when a fetchd URL is configured"),
        (None, Some(_)) => Ok(None),
    }
}

fn manifest_checksum(dir: &std::path::Path, provider: &str) -> Result<String> {
    let path = dir.join(format!("{provider}.json"));
    let bytes =
        std::fs::read(&path).with_context(|| format!("read manifest {}", path.display()))?;
    Ok(ingest::sha256_hex(&bytes))
}

fn option(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn sqlite_sidecar(db: &std::path::Path, suffix: &str) -> PathBuf {
    let mut value = db.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn remove_if_exists(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

fn usage() {
    println!(
        "hiraeth — compact catalogue store\n\
         \n\
         Usage:\n\
           hiraeth import [--dir <dataset-dir>] [--db <sqlite-file>] [--reset]\n\
           hiraeth stats  [--db <sqlite-file>]\n\
           hiraeth serve  [--db <sqlite-file>] [--site <static-dir>] [--port <port>]\n\
           hiraeth all    [--db <sqlite-file>] [--site <static-dir>] [--port <port>] [--skip-export]\n\
           hiraeth soak   [--base-url <url>] [--duration-seconds <n>] [--interval-seconds <n>] [--out <file>]\n\
           hiraeth entrypoint   # HIRAETH_ROLE=all|serve|worker|soak\n\
           hiraeth export-index [--db <sqlite-file>] [--out <dir>] [--base-url <url>]\n\
           hiraeth export-site  [--db <sqlite-file>] [--out <dir>] [--base-url <url>]\n\
           hiraeth publish-plan --previous <manifest> --current <manifest>\n\
           hiraeth publish-local --dir <site> --target <live-dir>\n\
           hiraeth edge-publish [--db <path>] [--base-url <url>] [--dry-run]\n\
           hiraeth edge-gc [--keep <n>] [--grace-hours <n>] [--apply]\n\
           hiraeth edge-rollback --release <id>\n\
           hiraeth r2-create-bucket\n\
           hiraeth job-enqueue --kind <kind> [--payload <json>] [--db <sqlite-file>]\n\
           hiraeth job-run-once [--db <sqlite-file>]\n\
           hiraeth ingest [--dir <dataset-dir>] [--db <sqlite-file>] [--apply] [--snapshot-root <dir>]\n\
           hiraeth ingest --fetchd-url <url> --provider <slug> [--db <sqlite-file>] [--apply] [--dry-run]\n\
           hiraeth jobs run-once|list [--db <sqlite-file>] [--state <state>]\n\
           hiraeth snapshot list [--db <sqlite-file>] [--provider <slug>] [--limit <n>]\n\
           hiraeth audit export --out <file> [--db <sqlite-file>]\n\
           hiraeth covers sync --missing|--variants [--db <file>] [--limit <n>] [--max-batches <n>]\n\
           hiraeth covers audit --json [--db <file>]\n\
           hiraeth covers upload\n\
           hiraeth covers purge --asset-id <uuid>|--edition-id <uuid>|--source-url <url> [--db <file>]\n\
           hiraeth worker [--db <sqlite-file>] [--once] [--interval-seconds <n>] [--lease-seconds <n>]\n\
           hiraeth worker [--fetchd-url <url>] [--manifests-dir <dir>] [--snapshot-root <dir>] [--auto-approve]\n\
           hiraeth providers sync [--dir <manifest-dir>] [--db <sqlite-file>]\n\
           hiraeth help\n\
         \n\
         Defaults:\n\
           --dir {DEFAULT_DATASET_DIR}\n\
           --db  {DEFAULT_DB}"
    );
}

/// Linux peak resident set size from `/proc/self/status` (VmHWM), in KiB.
/// This is a measurement aid, not a portable API.
fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("VmHWM:")
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    })
}
