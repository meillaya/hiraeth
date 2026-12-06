//! Candidate staging, diff baselines, and transactional apply.
//!
//! Staging writes normalized candidates and diff classifications. Apply reads
//! only approved, non-quarantined `new`/`changed` candidates, upserts the
//! canonical catalogue through [`hiraeth_store::import::apply_record`], writes
//! field provenance and ledger entries in the same transaction, and marks
//! `applied_at` only after that transaction commits.

use crate::diff::{self, DiffKind};
use crate::ids::{uuid_bytes, uuid_string, uuid5_string};
use crate::normalize::{NormalizedRecord, clean_text, normalize_record};
use crate::provenance::{self, NewAuditEvent, NewLedgerEntry};
use crate::record::Record;
use crate::run::ProviderRun;
use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use hiraeth_store::import;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// One staged candidate summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageSummary {
    pub provider: String,
    pub provider_run_id: String,
    pub staged: usize,
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub approved: usize,
    pub pending_review: usize,
    pub quarantined: usize,
}

/// Staging options.
#[derive(Debug, Clone)]
pub struct StageOptions<'a> {
    pub provider_run_id: &'a str,
    pub source_snapshot_id: Option<&'a str>,
    pub provider: &'a str,
    /// Staged fetched records stay pending until an operator approves them.
    pub force_pending_review: bool,
    pub now: i64,
}

/// Apply result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplySummary {
    pub provider: String,
    pub provider_run_id: String,
    pub applied: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub provenance_rows: usize,
    pub ledger_entries: usize,
    pub audit_events: usize,
}

/// Read-only diff counts against applied candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSummary {
    pub records: usize,
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub approved: usize,
    pub pending_review: usize,
}

/// Apply options.
#[derive(Debug, Clone)]
pub struct ApplyOptions<'a> {
    pub license_note: Option<&'a str>,
    pub source_checksum: Option<&'a str>,
    pub source_mode: Option<&'a str>,
    pub now: i64,
}

/// A staged candidate row for admin/ops read paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateRow {
    pub id: String,
    pub candidate_identity: String,
    pub source_uri: String,
    pub diff_classification: String,
    pub review_status: String,
    pub review_decision: String,
    pub quarantine_status: String,
    pub fingerprint: String,
    pub previous_fingerprint: Option<String>,
    pub applied_at: Option<i64>,
}

struct PreviousCandidate {
    source_uri: String,
    fingerprint: String,
    normalized_zstd: Vec<u8>,
    raw_zstd: Vec<u8>,
}

/// Stage normalized records for one provider run.
pub fn stage_records(
    store: &mut Store,
    options: &StageOptions<'_>,
    records: &[Record],
) -> Result<StageSummary> {
    let provider = options.provider.trim();
    if provider.is_empty() {
        bail!("stage provider is required");
    }
    let run_id = uuid_bytes(options.provider_run_id)?;
    let run_provider: Option<String> = store
        .conn
        .query_row(
            "SELECT provider FROM provider_runs WHERE id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .context("read staging run")?;
    match run_provider {
        Some(run_provider) if run_provider == provider => {}
        Some(run_provider) => bail!(
            "run {} belongs to provider {run_provider}, not {provider}",
            options.provider_run_id
        ),
        None => bail!("run {} does not exist", options.provider_run_id),
    }
    let snapshot_id = options.source_snapshot_id.map(uuid_bytes).transpose()?;

    let tx = store
        .conn
        .transaction()
        .context("begin candidate staging transaction")?;
    let previous = previous_applied(&tx, provider)?;
    let mut current_identities = BTreeSet::new();
    let mut summary = StageSummary {
        provider: provider.to_string(),
        provider_run_id: options.provider_run_id.to_string(),
        staged: 0,
        new: 0,
        changed: 0,
        unchanged: 0,
        removed: 0,
        approved: 0,
        pending_review: 0,
        quarantined: 0,
    };

    for record in records {
        let normalized = normalize_record(provider, record);
        let identity = normalized.identity.key.clone();
        if !current_identities.insert(identity.clone()) {
            bail!("duplicate candidate identity {identity}");
        }
        let projection = normalized.projection();
        let fingerprint = diff::fingerprint(&projection);
        let previous = previous.get(&identity);
        let kind = match previous {
            None => DiffKind::New,
            Some(previous) if previous.fingerprint == fingerprint => DiffKind::Unchanged,
            Some(_) => DiffKind::Changed,
        };
        let approved = !options.force_pending_review
            && record
                .curation
                .as_ref()
                .is_some_and(|curation| clean_text(&curation.status) == "approved");
        let raw = serde_json::to_vec(record).context("encode candidate raw record")?;
        let normalized_json =
            serde_json::to_vec(&normalized).context("encode normalized candidate")?;
        let (review_status, review_decision) = if approved {
            ("accepted", "approved")
        } else {
            ("needs_review", "pending_review")
        };
        insert_candidate(
            &tx,
            options.provider_run_id,
            &snapshot_id,
            provider,
            &identity,
            &normalized.source_uri,
            &fingerprint,
            previous.map(|previous| previous.fingerprint.as_str()),
            kind,
            review_status,
            review_decision,
            "clear",
            &normalized_json,
            &raw,
            false,
            options.now,
        )?;
        summary.staged += 1;
        match kind {
            DiffKind::New => summary.new += 1,
            DiffKind::Changed => summary.changed += 1,
            DiffKind::Unchanged => summary.unchanged += 1,
            DiffKind::Removed => summary.removed += 1,
        }
        if review_decision == "approved" {
            summary.approved += 1;
        } else {
            summary.pending_review += 1;
        }
    }

    for (identity, previous) in previous {
        if current_identities.contains(&identity) {
            continue;
        }
        insert_candidate(
            &tx,
            options.provider_run_id,
            &snapshot_id,
            provider,
            &identity,
            &previous.source_uri,
            &previous.fingerprint,
            Some(&previous.fingerprint),
            DiffKind::Removed,
            "quarantined",
            "pending_review",
            "quarantined",
            &previous.normalized_zstd,
            &previous.raw_zstd,
            true,
            options.now,
        )?;
        summary.staged += 1;
        summary.removed += 1;
        summary.quarantined += 1;
    }

    tx.commit().context("commit candidate staging")?;
    Ok(summary)
}

/// Classify records against the applied candidate baseline without writing.
pub fn classify_records(store: &Store, provider: &str, records: &[Record]) -> Result<DiffSummary> {
    let previous = previous_applied(&store.conn, provider)?;
    let mut current_identities = BTreeSet::new();
    let mut summary = DiffSummary {
        records: records.len(),
        ..DiffSummary::default()
    };
    for record in records {
        let normalized = normalize_record(provider, record);
        let identity = normalized.identity.key.clone();
        if !current_identities.insert(identity.clone()) {
            bail!("duplicate candidate identity {identity}");
        }
        let fingerprint = diff::fingerprint(&normalized.projection());
        match previous.get(&identity) {
            None => summary.new += 1,
            Some(previous) if previous.fingerprint == fingerprint => summary.unchanged += 1,
            Some(_) => summary.changed += 1,
        }
        if record
            .curation
            .as_ref()
            .is_some_and(|curation| clean_text(&curation.status) == "approved")
        {
            summary.approved += 1;
        } else {
            summary.pending_review += 1;
        }
    }
    for identity in previous.keys() {
        if !current_identities.contains(identity) {
            summary.removed += 1;
            summary.pending_review += 1;
        }
    }
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn insert_candidate(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
    snapshot_id: &Option<Vec<u8>>,
    provider: &str,
    identity: &str,
    source_uri: &str,
    fingerprint: &str,
    previous_fingerprint: Option<&str>,
    kind: DiffKind,
    review_status: &str,
    review_decision: &str,
    quarantine_status: &str,
    normalized: &[u8],
    raw: &[u8],
    already_compressed: bool,
    now: i64,
) -> Result<()> {
    let id = uuid5_string(&format!("candidate:{run_id}:{identity}"));
    let normalized_zstd = if already_compressed {
        normalized.to_vec()
    } else {
        zstd::encode_all(normalized, 10).context("compress normalized candidate")?
    };
    let raw_zstd = if already_compressed {
        raw.to_vec()
    } else {
        zstd::encode_all(raw, 10).context("compress raw candidate")?
    };
    let normalized_bytes = zstd::decode_all(normalized_zstd.as_slice())
        .context("decode normalized candidate")?
        .len();
    let raw_bytes = zstd::decode_all(raw_zstd.as_slice())
        .context("decode raw candidate")?
        .len();
    tx.execute(
        "INSERT INTO record_candidates(
             id, provider_run_id, source_snapshot_id, provider, candidate_identity,
             record_type, source_uri, fingerprint, previous_fingerprint, diff_classification,
             review_status, review_decision, quarantine_status, normalized_zstd, normalized_bytes,
             raw_zstd, raw_bytes, validation_errors_json, validation_findings_json, created_at,
             updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'edition', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                   ?15, ?16, '[]', '[]', ?17, ?17)
         ON CONFLICT(provider_run_id, candidate_identity) DO UPDATE SET
             source_snapshot_id = excluded.source_snapshot_id,
             source_uri = excluded.source_uri,
             fingerprint = excluded.fingerprint,
             previous_fingerprint = excluded.previous_fingerprint,
             diff_classification = excluded.diff_classification,
             review_status = excluded.review_status,
             review_decision = excluded.review_decision,
             quarantine_status = excluded.quarantine_status,
             normalized_zstd = excluded.normalized_zstd,
             normalized_bytes = excluded.normalized_bytes,
             raw_zstd = excluded.raw_zstd,
             raw_bytes = excluded.raw_bytes,
             updated_at = excluded.updated_at",
        params![
            uuid_bytes(&id)?,
            uuid_bytes(run_id)?,
            snapshot_id,
            provider,
            identity,
            source_uri,
            fingerprint,
            previous_fingerprint,
            kind.as_str(),
            review_status,
            review_decision,
            quarantine_status,
            normalized_zstd,
            normalized_bytes as i64,
            raw_zstd,
            raw_bytes as i64,
            now,
        ],
    )
    .context("insert record candidate")?;
    Ok(())
}

fn previous_applied(
    conn: &rusqlite::Connection,
    provider: &str,
) -> Result<std::collections::BTreeMap<String, PreviousCandidate>> {
    let mut statement = conn
        .prepare(
            "SELECT candidate_identity, source_uri, fingerprint, normalized_zstd, raw_zstd
             FROM record_candidates
             WHERE provider = ?1 AND applied_at IS NOT NULL
             ORDER BY applied_at DESC, created_at DESC, id DESC",
        )
        .context("prepare previous candidates")?;
    let rows = statement
        .query_map(params![provider], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })
        .context("query previous candidates")?;
    let mut previous = std::collections::BTreeMap::new();
    for row in rows {
        let (identity, source_uri, fingerprint, normalized_zstd, raw_zstd) =
            row.context("read previous candidate")?;
        previous
            .entry(identity.clone())
            .or_insert(PreviousCandidate {
                source_uri,
                fingerprint,
                normalized_zstd,
                raw_zstd,
            });
    }
    Ok(previous)
}

/// Apply approved candidates for one run.
///
/// Candidates are applied through the existing canonical importer. Field
/// provenance and ledger rows are written in the same transaction. Only after
/// that transaction commits are candidates marked applied, so a crash between
/// the two leaves the run safely replayable.
pub fn apply_run(
    store: &mut Store,
    run: &ProviderRun,
    options: &ApplyOptions<'_>,
) -> Result<ApplySummary> {
    let provider = run.provider.trim();
    let applied_rows = collect_applicable(store, &run.id, provider)?;
    let unchanged = count_candidates(store, &run.id, Some("unchanged"))?;
    let removed = count_candidates(store, &run.id, Some("removed"))?;
    let pending = count_pending(store, &run.id)?;
    let mut summary = ApplySummary {
        provider: provider.to_string(),
        provider_run_id: run.id.clone(),
        applied: 0,
        unchanged,
        skipped: removed + pending,
        provenance_rows: 0,
        ledger_entries: 0,
        audit_events: 0,
    };
    if applied_rows.is_empty() {
        return Ok(summary);
    }

    let tx = store
        .conn
        .transaction()
        .context("begin candidate apply transaction")?;
    for candidate in &applied_rows {
        let raw = zstd::decode_all(candidate.raw_zstd.as_slice())
            .context("decompress candidate raw record")?;
        let store_record: hiraeth_store::corpus::Record = serde_json::from_slice(&raw)
            .with_context(|| format!("parse raw candidate {}", candidate.identity))?;
        let applied = import::apply_record(
            &tx,
            provider,
            options.license_note,
            &store_record,
            options.now,
        )
        .with_context(|| format!("apply candidate {}", candidate.identity))?;

        let normalized_bytes = zstd::decode_all(candidate.normalized_zstd.as_slice())
            .context("decompress normalized candidate")?;
        let normalized: NormalizedRecord = serde_json::from_slice(&normalized_bytes)
            .with_context(|| format!("parse normalized candidate {}", candidate.identity))?;
        for (field, source) in &normalized.field_sources {
            let source_name = clean_text(&source.provider);
            let source_name = if source_name.is_empty() {
                provider
            } else {
                source_name.as_str()
            };
            let source_uri = clean_text(&source.source_uri);
            let source_uri = if source_uri.is_empty() {
                normalized.source_uri.as_str()
            } else {
                source_uri.as_str()
            };
            provenance::upsert_field_provenance(
                &tx,
                &applied.work_id,
                &applied.edition_id,
                field,
                source_name,
                source_uri,
                options.now,
            )?;
            summary.provenance_rows += 1;
        }

        let ledger = NewLedgerEntry {
            id: uuid5_string(&format!("ledger:{}:{}:upsert", run.id, candidate.identity)),
            provider_run_id: Some(run.id.clone()),
            provider: provider.to_string(),
            source_identity: candidate.identity.clone(),
            source_uri: candidate.source_uri.clone(),
            action: "upsert".to_string(),
            work_id: Some(applied.work_id.to_vec()),
            edition_id: Some(applied.edition_id.to_vec()),
            checksum: options.source_checksum.map(str::to_string),
            source_mode: options.source_mode.map(str::to_string),
            license_note: options.license_note.map(str::to_string),
            payload: json!({
                "diff_classification": candidate.diff_classification,
                "fingerprint": candidate.fingerprint,
            }),
            occurred_at: options.now,
        };
        provenance::insert_ledger_entry(&tx, &ledger)?;
        summary.ledger_entries += 1;
    }
    tx.execute(
        "INSERT INTO ingestion_events(
             provider_run_id, provider, event_kind, status, message, payload_json, occurred_at
         ) VALUES (?1, ?2, 'apply', 'succeeded', ?3, ?4, ?5)",
        params![
            uuid_bytes(&run.id)?,
            provider,
            format!("applied {} candidates", applied_rows.len()),
            serde_json::to_string(&json!({
                "applied": applied_rows.len(),
                "provenance_rows": summary.provenance_rows,
            }))?,
            options.now,
        ],
    )
    .context("append apply event")?;
    tx.commit().context("commit candidate apply")?;

    let tx = store
        .conn
        .transaction()
        .context("begin applied_at transaction")?;
    for candidate in &applied_rows {
        tx.execute(
            "UPDATE record_candidates SET applied_at = ?1, applied_run_id = ?2, updated_at = ?1
             WHERE provider_run_id = ?3 AND candidate_identity = ?4 AND applied_at IS NULL",
            params![
                options.now,
                uuid_bytes(&run.id)?,
                uuid_bytes(&run.id)?,
                candidate.identity
            ],
        )
        .context("mark candidate applied")?;
    }
    let audit = NewAuditEvent {
        id: uuid5_string(&format!("audit:{}:apply", run.id)),
        actor: "ingest.apply".to_string(),
        action: "ingest.apply".to_string(),
        subject_type: "provider_run".to_string(),
        subject_id: Some(run.id.clone()),
        provider: Some(provider.to_string()),
        provider_run_id: Some(run.id.clone()),
        payload: json!({
            "applied": applied_rows.len(),
            "unchanged": summary.unchanged,
            "skipped": summary.skipped,
            "provenance_rows": summary.provenance_rows,
            "ledger_entries": summary.ledger_entries,
        }),
        occurred_at: options.now,
    };
    provenance::insert_audit_event(&tx, &audit)?;
    tx.commit().context("commit applied_at")?;
    summary.applied = applied_rows.len();
    summary.audit_events = 1;
    Ok(summary)
}

struct ApplicableCandidate {
    identity: String,
    source_uri: String,
    fingerprint: String,
    diff_classification: String,
    normalized_zstd: Vec<u8>,
    raw_zstd: Vec<u8>,
}

fn collect_applicable(
    store: &Store,
    run_id: &str,
    _provider: &str,
) -> Result<Vec<ApplicableCandidate>> {
    let mut statement = store
        .conn
        .prepare(
            "SELECT candidate_identity, source_uri, fingerprint, diff_classification,
                    normalized_zstd, raw_zstd
             FROM record_candidates
             WHERE provider_run_id = ?1
               AND review_decision = 'approved'
               AND quarantine_status = 'clear'
               AND diff_classification IN ('new', 'changed')
               AND applied_at IS NULL
             ORDER BY candidate_identity",
        )
        .context("prepare applicable candidates")?;
    let rows = statement
        .query_map(params![uuid_bytes(run_id)?], |row| {
            Ok(ApplicableCandidate {
                identity: row.get(0)?,
                source_uri: row.get(1)?,
                fingerprint: row.get(2)?,
                diff_classification: row.get(3)?,
                normalized_zstd: row.get(4)?,
                raw_zstd: row.get(5)?,
            })
        })
        .context("query applicable candidates")?;
    let mut candidates = Vec::new();
    for row in rows {
        candidates.push(row.context("read applicable candidate")?);
    }
    Ok(candidates)
}

fn count_candidates(store: &Store, run_id: &str, diff: Option<&str>) -> Result<usize> {
    let count: i64 = match diff {
        Some(diff) => store.conn.query_row(
            "SELECT COUNT(*) FROM record_candidates
             WHERE provider_run_id = ?1 AND diff_classification = ?2",
            params![uuid_bytes(run_id)?, diff],
            |row| row.get(0),
        ),
        None => store.conn.query_row(
            "SELECT COUNT(*) FROM record_candidates WHERE provider_run_id = ?1",
            params![uuid_bytes(run_id)?],
            |row| row.get(0),
        ),
    }
    .context("count candidates")?;
    usize::try_from(count).context("candidate count out of range")
}

fn count_pending(store: &Store, run_id: &str) -> Result<usize> {
    let count: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM record_candidates
             WHERE provider_run_id = ?1
               AND (review_decision != 'approved' OR quarantine_status != 'clear')
               AND diff_classification IN ('new', 'changed')",
            params![uuid_bytes(run_id)?],
            |row| row.get(0),
        )
        .context("count pending candidates")?;
    usize::try_from(count).context("pending candidate count out of range")
}

/// List candidates for a run, newest identity order.
pub fn list_candidates(store: &Store, run_id: &str, limit: usize) -> Result<Vec<CandidateRow>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut statement = store
        .conn
        .prepare(
            "SELECT id, candidate_identity, source_uri, diff_classification, review_status,
                    review_decision, quarantine_status, fingerprint, previous_fingerprint, applied_at
             FROM record_candidates WHERE provider_run_id = ?1
             ORDER BY candidate_identity LIMIT ?2",
        )
        .context("prepare candidate list")?;
    let rows = statement
        .query_map(params![uuid_bytes(run_id)?, limit], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<i64>>(9)?,
            ))
        })
        .context("query candidates")?;
    let mut output = Vec::new();
    for row in rows {
        let (
            id,
            candidate_identity,
            source_uri,
            diff_classification,
            review_status,
            review_decision,
            quarantine_status,
            fingerprint,
            previous_fingerprint,
            applied_at,
        ) = row.context("read candidate")?;
        output.push(CandidateRow {
            id: uuid_string(&id)?,
            candidate_identity,
            source_uri,
            diff_classification,
            review_status,
            review_decision,
            quarantine_status,
            fingerprint,
            previous_fingerprint,
            applied_at,
        });
    }
    Ok(output)
}

/// Decode a candidate's normalized payload for admin/ops display.
pub fn candidate_normalized_json(store: &Store, candidate_id: &str) -> Result<Value> {
    let zstd: Vec<u8> = store
        .conn
        .query_row(
            "SELECT normalized_zstd FROM record_candidates WHERE id = ?1",
            params![uuid_bytes(candidate_id)?],
            |row| row.get(0),
        )
        .optional()
        .context("read candidate normalized payload")?
        .context("candidate does not exist")?;
    let bytes = zstd::decode_all(zstd.as_slice()).context("decompress normalized candidate")?;
    serde_json::from_slice(&bytes).context("parse normalized candidate")
}

#[cfg(test)]
mod tests {
    use super::{ApplyOptions, StageOptions, apply_run, list_candidates, stage_records};
    use crate::canonical::{get_run, insert_run};
    use crate::provenance::{list_audit_events, list_field_provenance, list_ledger_entries};
    use crate::record::Record;
    use crate::run::ProviderRun;
    use hiraeth_store::Store;
    use serde_json::{Value, json};

    fn record(provider: &str, isbn: &str, title: &str) -> Record {
        serde_json::from_value(json!({
            "source_uri": format!("https://example.test/book/{isbn}"),
            "source_product_id": isbn,
            "publisher": "Test Press",
            "work": {"title": title, "publication_state": "published"},
            "edition": {"title": title, "format": "paperback", "isbn_13": isbn, "published_on": "2021-05-11"},
            "contributors": [{"name": "Olga Ravn", "role": "author"}],
            "displayed_fields": ["title"],
            "curation": {"status": "approved", "notes": "fixture"},
            "field_sources": {
                "title": {"provider": provider, "source_uri": format!("https://example.test/book/{isbn}"), "source_type": "publisher_dataset", "rights_basis": "fixture"},
                "contributors": {"provider": provider, "source_uri": format!("https://example.test/book/{isbn}"), "source_type": "publisher_dataset", "rights_basis": "fixture"}
            }
        }))
        .expect("record fixture")
    }

    fn run(store: &mut Store, key: &str, now: i64) -> ProviderRun {
        let run = ProviderRun::new("test_press", key, now).expect("run");
        insert_run(store, &run, Some("test"), &json!({"test": true}), now).expect("insert run")
    }

    fn stage(
        store: &mut Store,
        run: &ProviderRun,
        records: &[Record],
        now: i64,
    ) -> super::StageSummary {
        stage_records(
            store,
            &StageOptions {
                provider_run_id: &run.id,
                source_snapshot_id: None,
                provider: "test_press",
                force_pending_review: false,
                now,
            },
            records,
        )
        .expect("stage")
    }

    fn apply(store: &mut Store, run: &ProviderRun, now: i64) -> super::ApplySummary {
        apply_run(
            store,
            run,
            &ApplyOptions {
                license_note: Some("fixture"),
                source_checksum: Some("checksum"),
                source_mode: Some("dataset"),
                now,
            },
        )
        .expect("apply")
    }

    #[test]
    fn stages_and_applies_new_changed_unchanged_removed() {
        let mut store = Store::open_in_memory().expect("store");
        let first = run(&mut store, "run-one", 100);
        let first_summary = stage(
            &mut store,
            &first,
            &[
                record("test_press", "9781566896085", "The Employees"),
                record("test_press", "9781935744375", "Dreams and Stones"),
                record("test_press", "9781946022929", "Reminiscences"),
            ],
            101,
        );
        assert_eq!((first_summary.new, first_summary.changed), (3, 0));
        assert_eq!(first_summary.approved, 3);
        let applied = apply(&mut store, &first, 102);
        assert_eq!(applied.applied, 3);
        assert_eq!(applied.provenance_rows, 6);
        assert_eq!(applied.ledger_entries, 3);
        assert_eq!(applied.audit_events, 1);
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            3
        );
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM record_candidates WHERE applied_at IS NOT NULL",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .expect("applied candidates"),
            3
        );
        assert_eq!(
            list_ledger_entries(&store.conn, None, 10)
                .expect("ledger")
                .len(),
            3
        );
        assert_eq!(
            list_field_provenance(&store.conn, None, 10)
                .expect("provenance")
                .len(),
            6
        );
        assert_eq!(list_audit_events(&store.conn, 10).expect("audit").len(), 1);

        // Second run: one changed, one unchanged, one new, one removed.
        let second = run(&mut store, "run-two", 200);
        let second_summary = stage(
            &mut store,
            &second,
            &[
                record("test_press", "9781566896085", "The Employees Revised"),
                record("test_press", "9781935744375", "Dreams and Stones"),
                record("test_press", "9781939810120", "Flashback Hotel"),
            ],
            201,
        );
        assert_eq!(second_summary.changed, 1);
        assert_eq!(second_summary.unchanged, 1);
        assert_eq!(second_summary.new, 1);
        assert_eq!(second_summary.removed, 1);
        let second_apply = apply(&mut store, &second, 202);
        assert_eq!(second_apply.applied, 2);
        assert_eq!(second_apply.unchanged, 1);
        assert_eq!(second_apply.skipped, 1);
        let candidates = list_candidates(&store, &second.id, 10).expect("candidates");
        assert_eq!(candidates.len(), 4);
        let removed = candidates
            .iter()
            .find(|candidate| candidate.diff_classification == "removed")
            .expect("removed candidate");
        assert_eq!(removed.review_decision, "pending_review");
        assert_eq!(removed.quarantine_status, "quarantined");
        assert_eq!(removed.applied_at, None);
    }

    #[test]
    fn apply_is_idempotent_and_replayable() {
        let mut store = Store::open_in_memory().expect("store");
        let run = run(&mut store, "replay", 100);
        stage(
            &mut store,
            &run,
            &[record("test_press", "9781566896085", "The Employees")],
            101,
        );
        let first = apply(&mut store, &run, 102);
        assert_eq!(first.applied, 1);
        let second = apply(&mut store, &run, 103);
        assert_eq!(second.applied, 0);
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            1
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM editions", [], |row| row
                    .get::<_, i64>(0))
                .expect("editions"),
            1
        );
        assert_eq!(
            list_ledger_entries(&store.conn, None, 10)
                .expect("ledger")
                .len(),
            1
        );
        assert_eq!(list_audit_events(&store.conn, 10).expect("audit").len(), 1);
    }

    #[test]
    fn diff_baseline_comes_only_from_applied_candidates() {
        let mut store = Store::open_in_memory().expect("store");
        let first = run(&mut store, "unapplied", 100);
        stage(
            &mut store,
            &first,
            &[record("test_press", "9781566896085", "The Employees")],
            101,
        );
        // Not applied yet, so the next run must still classify as new.
        let second = run(&mut store, "after-unapplied", 200);
        let summary = stage(
            &mut store,
            &second,
            &[record("test_press", "9781566896085", "The Employees")],
            201,
        );
        assert_eq!(summary.new, 1);
        assert_eq!(summary.unchanged, 0);
        assert_eq!(
            list_candidates(&store, &second.id, 10).expect("candidates")[0].previous_fingerprint,
            None
        );
    }

    #[test]
    fn apply_rolls_back_on_candidate_failure() {
        let mut store = Store::open_in_memory().expect("store");
        let run = run(&mut store, "rollback", 100);
        stage(
            &mut store,
            &run,
            &[
                record("test_press", "9781566896085", "The Employees"),
                record("test_press", "9781935744375", "Dreams and Stones"),
            ],
            101,
        );
        // Corrupt the second candidate's raw payload to force a mid-transaction
        // failure after the first record has been written.
        let second_id: Vec<u8> = store
            .conn
            .query_row(
                "SELECT id FROM record_candidates
                 WHERE provider_run_id = ?1 AND candidate_identity = '9781935744375'",
                rusqlite::params![crate::ids::uuid_bytes(&run.id).expect("run id")],
                |row| row.get(0),
            )
            .expect("second candidate id");
        store
            .conn
            .execute(
                "UPDATE record_candidates SET raw_zstd = ?1 WHERE id = ?2",
                rusqlite::params![
                    zstd::encode_all(b"{not json".as_slice(), 3).expect("zstd"),
                    second_id
                ],
            )
            .expect("corrupt candidate");
        let error = apply_run(
            &mut store,
            &run,
            &ApplyOptions {
                license_note: Some("fixture"),
                source_checksum: None,
                source_mode: None,
                now: 102,
            },
        )
        .expect_err("apply must fail");
        assert!(error.to_string().contains("parse raw candidate"), "{error}");
        for table in [
            "works",
            "editions",
            "source_records",
            "source_ledger_entries",
        ] {
            let count: i64 = store
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "{table} must roll back");
        }
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM record_candidates WHERE applied_at IS NOT NULL",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .expect("applied"),
            0
        );
        assert_eq!(
            get_run(&store, &run.id)
                .expect("run")
                .expect("exists")
                .state,
            crate::run::RunState::Planned
        );
    }

    #[test]
    fn apply_only_uses_approved_candidates() {
        let mut store = Store::open_in_memory().expect("store");
        let run = run(&mut store, "unapproved", 100);
        let mut pending = record("test_press", "9781566896085", "The Employees");
        pending.curation.as_mut().expect("curation").status = "review".to_string();
        let summary = stage(&mut store, &run, &[pending], 101);
        assert_eq!(summary.approved, 0);
        assert_eq!(summary.pending_review, 1);
        let applied = apply(&mut store, &run, 102);
        assert_eq!(applied.applied, 0);
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            0
        );
    }

    #[test]
    fn candidate_normalized_payload_round_trips() {
        let mut store = Store::open_in_memory().expect("store");
        let run = run(&mut store, "payload", 100);
        stage(
            &mut store,
            &run,
            &[record("test_press", "9781566896085", "The Employees")],
            101,
        );
        let candidates = list_candidates(&store, &run.id, 10).expect("candidates");
        let payload: Value =
            super::candidate_normalized_json(&store, &candidates[0].id).expect("payload");
        assert_eq!(payload["work"]["title"], "The Employees");
    }
}
