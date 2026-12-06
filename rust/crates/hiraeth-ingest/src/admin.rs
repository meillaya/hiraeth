//! Admin review operations shared by the HTTP console and CLI/tests.

use crate::candidate::{self, ApplyOptions};
use crate::canonical::{get_provider_source, get_run, save_run};
use crate::ids::{uuid_bytes, uuid5_string};
use crate::provenance::{self, NewAuditEvent};
use crate::run::ProviderRun;
use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// A review action applied to one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateAction {
    Approve,
    Reject,
    Ignore,
}

impl CandidateAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Ignore => "ignore",
        }
    }
}

/// Result of a review action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub candidate_id: String,
    pub provider: String,
    pub provider_run_id: String,
    pub decision: String,
    pub applied: usize,
    pub provenance_rows: usize,
    pub ledger_entries: usize,
}

/// Result of an override action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideOutcome {
    pub candidate_id: String,
    pub provider: String,
    pub field: String,
    pub override_id: String,
}

/// Result of an approved tombstone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TombstoneOutcome {
    pub candidate_id: String,
    pub provider: String,
    pub provider_run_id: String,
    pub ledger_id: String,
    pub audit_id: String,
    pub snapshot_id: Option<String>,
}

struct CandidateRecord {
    provider: String,
    provider_run_id: String,
    identity: String,
    source_uri: String,
    diff: String,
    review_decision: String,
    applied_at: Option<i64>,
    snapshot_id: Option<Vec<u8>>,
}

fn load_candidate(store: &Store, candidate_id: &str) -> Result<CandidateRecord> {
    let id = uuid_bytes(candidate_id)?;
    let row = store
        .conn
        .query_row(
            "SELECT provider, provider_run_id, candidate_identity, source_uri,
                    diff_classification, review_decision, applied_at, source_snapshot_id
             FROM record_candidates WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                ))
            },
        )
        .optional()
        .context("read candidate for admin action")?
        .with_context(|| format!("candidate {candidate_id} does not exist"))?;
    Ok(CandidateRecord {
        provider: row.0,
        provider_run_id: crate::ids::uuid_string(&row.1)?,
        identity: row.2,
        source_uri: row.3,
        diff: row.4,
        review_decision: row.5,
        applied_at: row.6,
        snapshot_id: row.7,
    })
}

fn candidate_provider_run(store: &Store, candidate: &CandidateRecord) -> Result<ProviderRun> {
    get_run(store, &candidate.provider_run_id)?
        .with_context(|| format!("provider run {} does not exist", candidate.provider_run_id))
}

/// Apply an admin decision to one candidate.
///
/// Approve updates the decision, appends an audit event, and applies every
/// currently approved candidate in the run through the canonical importer.
/// Reject/ignore only update review state.
pub fn review_candidate(
    store: &mut Store,
    candidate_id: &str,
    action: CandidateAction,
    actor: &str,
    note: &str,
    now: i64,
) -> Result<ReviewOutcome> {
    let candidate = load_candidate(store, candidate_id)?;
    if action == CandidateAction::Approve && candidate.diff == "removed" {
        bail!("removed candidates must use the explicit tombstone action");
    }

    let (review_status, review_decision, quarantine) = match action {
        CandidateAction::Approve => ("accepted", "approved", "clear"),
        CandidateAction::Reject => ("rejected", "rejected", "quarantined"),
        CandidateAction::Ignore => ("rejected", "ignored", "quarantined"),
    };
    let changed = store
        .conn
        .execute(
            "UPDATE record_candidates
             SET review_status = ?1, review_decision = ?2, quarantine_status = ?3,
                 reviewer_note = ?4, reviewed_at = ?5, updated_at = ?5
             WHERE id = ?6",
            params![
                review_status,
                review_decision,
                quarantine,
                note,
                now,
                uuid_bytes(candidate_id)?
            ],
        )
        .context("update candidate review state")?;
    if changed != 1 {
        bail!("candidate {candidate_id} disappeared");
    }

    let mut outcome = ReviewOutcome {
        candidate_id: candidate_id.to_string(),
        provider: candidate.provider.clone(),
        provider_run_id: candidate.provider_run_id.clone(),
        decision: review_decision.to_string(),
        applied: 0,
        provenance_rows: 0,
        ledger_entries: 0,
    };

    if action == CandidateAction::Approve {
        let source = get_provider_source(store, &candidate.provider)?;
        let snapshot_checksum = match candidate.snapshot_id.as_deref() {
            Some(id) => store
                .conn
                .query_row(
                    "SELECT checksum FROM source_snapshots WHERE id = ?1",
                    params![id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .context("read candidate snapshot checksum")?,
            None => None,
        };
        let mut run = candidate_provider_run(store, &candidate)?;
        let apply = candidate::apply_run(
            store,
            &run,
            &ApplyOptions {
                license_note: source
                    .as_ref()
                    .and_then(|source| source.permission_basis.as_deref()),
                source_checksum: snapshot_checksum.as_deref(),
                source_mode: source.as_ref().map(|source| source.source_mode.as_str()),
                now,
            },
        )?;
        outcome.applied = apply.applied;
        outcome.provenance_rows = apply.provenance_rows;
        outcome.ledger_entries = apply.ledger_entries;
        // Advance a run that was already staged but not yet marked applied.
        while run.state != crate::run::RunState::Applied {
            if run.advance(now).is_err() {
                break;
            }
        }
        save_run(store, &run)?;
    }

    let audit = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        actor: actor.to_string(),
        action: format!("admin.candidate.{}", action.as_str()),
        subject_type: "record_candidate".to_string(),
        subject_id: Some(candidate_id.to_string()),
        provider: Some(candidate.provider.clone()),
        provider_run_id: Some(candidate.provider_run_id.clone()),
        payload: json!({
            "note": note,
            "diff_classification": candidate.diff,
            "previous_decision": candidate.review_decision,
            "decision": review_decision,
            "applied": outcome.applied,
            "identity": candidate.identity,
        }),
        occurred_at: now,
    };
    provenance::insert_audit_event(&store.conn, &audit)?;
    Ok(outcome)
}

/// Insert or replace a field override and append an audit event.
pub fn override_candidate(
    store: &mut Store,
    candidate_id: &str,
    field: &str,
    value: &Value,
    actor: &str,
    note: &str,
    now: i64,
) -> Result<OverrideOutcome> {
    let field = field.trim();
    if field.is_empty() {
        bail!("override field is required");
    }
    let candidate = load_candidate(store, candidate_id)?;
    let override_id = uuid5_string(&format!(
        "override:{}:{}:{}",
        candidate.provider, candidate.identity, field
    ));
    let tx = store
        .conn
        .transaction()
        .context("begin override transaction")?;
    tx.execute(
        "INSERT INTO curation_overrides(
             id, provider, candidate_identity, field, value_json, note, actor, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(provider, candidate_identity, field) DO UPDATE SET
             value_json = excluded.value_json,
             note = excluded.note,
             actor = excluded.actor,
             created_at = excluded.created_at",
        params![
            uuid_bytes(&override_id)?,
            candidate.provider,
            candidate.identity,
            field,
            serde_json::to_string(value).context("encode override value")?,
            note,
            actor,
            now,
        ],
    )
    .context("write curation override")?;
    let audit = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        actor: actor.to_string(),
        action: "admin.candidate.override".to_string(),
        subject_type: "record_candidate".to_string(),
        subject_id: Some(candidate_id.to_string()),
        provider: Some(candidate.provider.clone()),
        provider_run_id: Some(candidate.provider_run_id.clone()),
        payload: json!({
            "field": field,
            "value": value,
            "note": note,
            "override_id": override_id,
        }),
        occurred_at: now,
    };
    provenance::insert_audit_event(&tx, &audit)?;
    tx.commit().context("commit override")?;
    Ok(OverrideOutcome {
        candidate_id: candidate_id.to_string(),
        provider: candidate.provider,
        field: field.to_string(),
        override_id,
    })
}

/// Tombstone a removed candidate after explicit confirmation.
///
/// This never deletes canonical rows or the candidate snapshot. It writes an
/// append-only ledger entry and audit event, then marks the candidate applied
/// so it leaves the live diff baseline. `confirm` must be the literal `REMOVE`.
pub fn tombstone_candidate(
    store: &mut Store,
    candidate_id: &str,
    confirm: &str,
    actor: &str,
    note: &str,
    now: i64,
) -> Result<TombstoneOutcome> {
    if confirm.trim() != "REMOVE" {
        bail!("tombstone requires explicit confirmation: REMOVE");
    }
    let candidate = load_candidate(store, candidate_id)?;
    if candidate.diff != "removed" {
        bail!("only a removed candidate can be tombstoned");
    }
    if candidate.applied_at.is_some() {
        bail!("candidate {candidate_id} is already applied or tombstoned");
    }

    let ledger_id = uuid5_string(&format!(
        "tombstone:{}:{}",
        candidate.provider, candidate.identity
    ));
    let audit_id = Uuid::new_v4().to_string();
    let snapshot_id = candidate
        .snapshot_id
        .as_deref()
        .map(crate::ids::uuid_string)
        .transpose()?;
    let tx = store
        .conn
        .transaction()
        .context("begin tombstone transaction")?;
    provenance::insert_ledger_entry(
        &tx,
        &crate::provenance::NewLedgerEntry {
            id: ledger_id.clone(),
            provider_run_id: Some(candidate.provider_run_id.clone()),
            provider: candidate.provider.clone(),
            source_identity: candidate.identity.clone(),
            source_uri: candidate.source_uri.clone(),
            action: "tombstone".to_string(),
            work_id: None,
            edition_id: None,
            checksum: None,
            source_mode: None,
            license_note: None,
            payload: json!({
                "actor": actor,
                "note": note,
                "snapshot_id": snapshot_id,
                "recoverable": true,
                "normalized_payload_retained": true,
                "raw_payload_retained": true,
            }),
            occurred_at: now,
        },
    )?;
    provenance::insert_audit_event(
        &tx,
        &NewAuditEvent {
            id: audit_id.clone(),
            actor: actor.to_string(),
            action: "admin.candidate.remove".to_string(),
            subject_type: "record_candidate".to_string(),
            subject_id: Some(candidate_id.to_string()),
            provider: Some(candidate.provider.clone()),
            provider_run_id: Some(candidate.provider_run_id.clone()),
            payload: json!({
                "note": note,
                "snapshot_id": snapshot_id,
                "ledger_id": ledger_id,
                "recoverable": true,
            }),
            occurred_at: now,
        },
    )?;
    let changed = tx
        .execute(
            "UPDATE record_candidates
             SET review_status = 'accepted', review_decision = 'approved',
                 quarantine_status = 'clear', reviewer_note = ?1, reviewed_at = ?2,
                 applied_at = ?2, applied_run_id = ?3, updated_at = ?2
             WHERE id = ?4 AND applied_at IS NULL",
            params![
                note,
                now,
                uuid_bytes(&candidate.provider_run_id)?,
                uuid_bytes(candidate_id)?
            ],
        )
        .context("mark candidate tombstoned")?;
    if changed != 1 {
        bail!("candidate {candidate_id} was already applied");
    }
    tx.commit().context("commit tombstone")?;
    Ok(TombstoneOutcome {
        candidate_id: candidate_id.to_string(),
        provider: candidate.provider,
        provider_run_id: candidate.provider_run_id,
        ledger_id,
        audit_id,
        snapshot_id,
    })
}

/// Approve every pending, clear `new`/`changed` candidate in a staged run.
///
/// Used only by the explicit `--auto-approve` worker/operator path. Records an
/// append-only audit event with the actor and note.
pub fn approve_staged_candidates(
    store: &mut Store,
    provider_run_id: &str,
    actor: &str,
    note: &str,
    now: i64,
) -> Result<usize> {
    let run_id = uuid_bytes(provider_run_id)?;
    let tx = store
        .conn
        .transaction()
        .context("begin staged-candidate approval")?;
    let changed = tx
        .execute(
            "UPDATE record_candidates
             SET review_status = 'accepted', review_decision = 'approved',
                 quarantine_status = 'clear', reviewer_note = ?1, reviewed_at = ?2,
                 updated_at = ?2
             WHERE provider_run_id = ?3 AND applied_at IS NULL
               AND review_decision = 'pending_review'
               AND quarantine_status = 'clear'
               AND diff_classification IN ('new', 'changed')",
            params![note, now, run_id],
        )
        .context("approve staged candidates")?;
    let provider: Option<String> = tx
        .query_row(
            "SELECT provider FROM provider_runs WHERE id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .context("read run provider for auto-approve")?;
    let audit = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        actor: actor.to_string(),
        action: "admin.run.auto_approve".to_string(),
        subject_type: "provider_run".to_string(),
        subject_id: Some(provider_run_id.to_string()),
        provider: provider.clone(),
        provider_run_id: Some(provider_run_id.to_string()),
        payload: json!({"approved": changed, "note": note}),
        occurred_at: now,
    };
    provenance::insert_audit_event(&tx, &audit)?;
    tx.commit().context("commit staged-candidate approval")?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::{CandidateAction, override_candidate, review_candidate, tombstone_candidate};
    use crate::candidate::{ApplyOptions, StageOptions, apply_run, list_candidates, stage_records};
    use crate::canonical::insert_run;
    use crate::provenance::{list_audit_events, list_ledger_entries};
    use crate::record::Record;
    use crate::run::ProviderRun;
    use hiraeth_store::Store;
    use serde_json::json;

    fn record(isbn: &str, title: &str) -> Record {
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
                "title": {"provider": "test_press", "source_uri": format!("https://example.test/book/{isbn}"), "source_type": "publisher_dataset", "rights_basis": "fixture"}
            }
        }))
        .expect("record fixture")
    }

    fn run(store: &mut Store, key: &str, now: i64) -> ProviderRun {
        let run = ProviderRun::new("test_press", key, now).expect("run");
        insert_run(store, &run, Some("test"), &json!({}), now).expect("run")
    }

    fn stage(store: &mut Store, run: &ProviderRun, records: &[Record], now: i64) {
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
        .expect("stage");
    }

    #[test]
    fn approve_applies_and_audits() {
        let mut store = Store::open_in_memory().expect("store");
        let run = run(&mut store, "approve", 100);
        stage(
            &mut store,
            &run,
            &[record("9781566896085", "The Employees")],
            101,
        );
        // Stage the candidate as pending, then approve through the admin API.
        store
            .conn
            .execute(
                "UPDATE record_candidates SET review_decision = 'pending_review', review_status = 'needs_review'",
                [],
            )
            .expect("pend");
        let candidate = list_candidates(&store, &run.id, 10)
            .expect("candidates")
            .remove(0);
        let outcome = review_candidate(
            &mut store,
            &candidate.id,
            CandidateAction::Approve,
            "curator",
            "looks good",
            102,
        )
        .expect("approve");
        assert_eq!(outcome.applied, 1);
        assert_eq!(outcome.ledger_entries, 1);
        assert_eq!(list_audit_events(&store.conn, 20).expect("audit").len(), 2);
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            1
        );
    }

    #[test]
    fn reject_does_not_apply_and_override_audits() {
        let mut store = Store::open_in_memory().expect("store");
        let run = run(&mut store, "reject", 100);
        stage(
            &mut store,
            &run,
            &[record("9781566896085", "The Employees")],
            101,
        );
        let candidate = list_candidates(&store, &run.id, 10)
            .expect("candidates")
            .remove(0);
        let outcome = review_candidate(
            &mut store,
            &candidate.id,
            CandidateAction::Reject,
            "curator",
            "not approved",
            102,
        )
        .expect("reject");
        assert_eq!(outcome.applied, 0);
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            0
        );
        let override_outcome = override_candidate(
            &mut store,
            &candidate.id,
            "title",
            &json!("Corrected title"),
            "curator",
            "fix",
            103,
        )
        .expect("override");
        assert_eq!(override_outcome.field, "title");
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM curation_overrides", [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("overrides"),
            1
        );
    }

    #[test]
    fn tombstone_requires_confirmation_and_keeps_snapshot() {
        let mut store = Store::open_in_memory().expect("store");
        let first = run(&mut store, "tombstone-one", 100);
        stage(
            &mut store,
            &first,
            &[record("9781566896085", "The Employees")],
            101,
        );
        apply_run(
            &mut store,
            &first,
            &ApplyOptions {
                license_note: Some("fixture"),
                source_checksum: None,
                source_mode: Some("dataset"),
                now: 102,
            },
        )
        .expect("apply");
        let second = run(&mut store, "tombstone-two", 200);
        stage(&mut store, &second, &[], 201);
        let removed = list_candidates(&store, &second.id, 10)
            .expect("candidates")
            .remove(0);
        assert_eq!(removed.diff_classification, "removed");

        let refusal = tombstone_candidate(&mut store, &removed.id, "yes", "curator", "remove", 202);
        assert!(refusal.is_err());
        assert_eq!(
            list_ledger_entries(&store.conn, None, 10)
                .expect("ledger")
                .len(),
            1
        );
        assert_eq!(list_audit_events(&store.conn, 10).expect("audit").len(), 1);

        let outcome = tombstone_candidate(
            &mut store,
            &removed.id,
            "REMOVE",
            "curator",
            "approved removal",
            203,
        )
        .expect("tombstone");
        assert!(!outcome.ledger_id.is_empty());
        assert_eq!(
            list_ledger_entries(&store.conn, None, 10)
                .expect("ledger")
                .len(),
            2
        );
        assert_eq!(list_audit_events(&store.conn, 10).expect("audit").len(), 2);
        let (applied_at, normalized): (Option<i64>, Vec<u8>) = store
            .conn
            .query_row(
                "SELECT applied_at, normalized_zstd FROM record_candidates WHERE id = ?1",
                rusqlite::params![crate::ids::uuid_bytes(&removed.id).expect("id")],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("candidate row");
        assert!(applied_at.is_some());
        assert!(
            !zstd::decode_all(normalized.as_slice())
                .expect("decode")
                .is_empty(),
            "normalized payload remains recoverable"
        );
        // Canonical work still exists; tombstone is logical, not destructive.
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            1
        );
    }
}
