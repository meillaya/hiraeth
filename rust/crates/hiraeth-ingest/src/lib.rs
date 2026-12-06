//! Hiraeth G4 ingestion foundation.
//!
//! This crate is intentionally isolated from the HTTP/browser stack. It owns
//! the typed provider-manifest gate, canonical record normalization, the
//! pre-seed dataset validator, candidate diffing, and the provider-run state
//! machine. G4 integration can wire these types into the canonical SQLite
//! schema without changing the crate's contracts.
//!
//! Module map:
//! - [`manifest`]: typed provider manifests, directory loading, validation.
//! - [`record`]: tolerant governed-dataset and provider-fetch record types.
//! - [`normalize`]: canonical record shape, slugs, ISBN/date/format rules.
//! - [`validate`]: deterministic blocking findings plus coverage reporting.
//! - [`diff`]: `new`/`changed`/`unchanged`/`removed` candidate semantics.
//! - [`run`]: run states, attempts, idempotency keys, and [`run::JobStore`].

pub mod admin;
pub mod candidate;
pub mod canonical;
pub mod diff;
pub mod ids;
pub mod manifest;
pub mod normalize;
pub mod provenance;
pub mod providers;
pub mod record;
pub mod run;
pub mod scheduler;
pub mod snapshot;
pub mod url;
pub mod validate;

/// Unknown provider-manifest and record fields preserved for replay and diff.
pub type ExtraFields = serde_json::Map<String, serde_json::Value>;

/// Lower-case hex SHA-256 used by import provenance and candidate fingerprints.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}

pub use admin::{
    CandidateAction, OverrideOutcome, ReviewOutcome, TombstoneOutcome, approve_staged_candidates,
    override_candidate, review_candidate, tombstone_candidate,
};
pub use candidate::{
    ApplyOptions, ApplySummary, CandidateRow, DiffSummary, StageOptions, StageSummary, apply_run,
    candidate_normalized_json, classify_records, list_candidates, stage_records,
};
pub use canonical::{
    ProviderSource, ProviderSourceInput, append_ingestion_event, ensure_provider_source,
    get_provider_source, get_run, insert_run, list_runs, save_run, upsert_provider_source,
};
pub use diff::{
    Candidate, DiffEntry, DiffKind, candidates_from_records, canonical_json, canonicalize,
    diff_candidates, diff_records, fingerprint,
};
pub use manifest::{
    ManifestCode, ManifestFinding, ProviderManifest, SourceMode, load_dir as load_manifests,
    load_file as load_manifest, validate as validate_manifest, validate_all as validate_manifests,
};
pub use normalize::{
    EditionFormat, IdentityKind, NormalizedContributor, NormalizedEdition, NormalizedRecord,
    NormalizedSeries, NormalizedWork, RecordIdentity, normalize_record,
};
pub use provenance::{
    AuditEvent, FieldProvenance, IngestionEvent, LedgerEntry, NewAuditEvent, NewLedgerEntry,
    audit_export, insert_audit_event, insert_ledger_entry, list_audit_events,
    list_field_provenance, list_ingestion_events, list_ledger_entries, upsert_field_provenance,
};
pub use providers::{ProviderSyncRow, ProviderSyncSummary, sync_provider_sources};
pub use record::{
    Contributor, Cover, Dataset, Edition, FieldSource, LoadedDataset, ProviderPermissions, Record,
    load_dir as load_datasets, load_file as load_dataset,
};
pub use run::{
    Job, JobState, JobStore, MemoryRunStore, NewJob, ProviderRun, RunError, RunStage, RunState,
    RunStore, enqueue, idempotency_key, run_id,
};
pub use scheduler::{
    DueProvider, ScheduleSummary, due_providers, schedule_due_providers,
    schedule_due_providers_filtered,
};
pub use snapshot::{
    SnapshotArtifact, SnapshotInput, SnapshotRecord, SnapshotStore, get_snapshot, list_snapshots,
    replay_snapshot, store_snapshot,
};
pub use url::{HttpsUrl, UrlError, host_is_allowed, is_private_host, parse_https};
pub use validate::{
    CoverageReport, Finding, FindingCode, ValidationOptions, coverage_report,
    is_placeholder_contributor, is_unknown_contributor_sentinel, validate_dataset,
    validate_dataset_with, validate_datasets, validate_datasets_with, validate_dir,
    validate_dir_with,
};

#[cfg(test)]
mod tests {
    use super::sha256_hex;

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
