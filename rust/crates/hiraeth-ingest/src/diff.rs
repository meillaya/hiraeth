//! Candidate diff semantics keyed by provider/source identity.
//!
//! Equality is defined by a stable canonical JSON projection of the normalized
//! record. Object keys are sorted recursively and normalization already fixes
//! contributor order, series order, and displayed-field order, so a source that
//! reorders JSON keys or repeated memberships does not produce a spurious
//! `changed` candidate.

use crate::normalize::{NormalizedRecord, normalize_record};
use crate::record::Record;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Diff classification for one source identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    New,
    Changed,
    Unchanged,
    Removed,
}

impl DiffKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Removed => "removed",
        }
    }

    pub const fn is_destructive(self) -> bool {
        matches!(self, Self::Removed)
    }
}

/// A normalized candidate ready to stage or compare.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub provider: String,
    pub identity: String,
    pub source_uri: String,
    pub projection: Value,
}

impl Candidate {
    pub fn from_record(provider: &str, record: &Record) -> Self {
        Self::from_normalized(&normalize_record(provider, record))
    }

    pub fn from_normalized(record: &NormalizedRecord) -> Self {
        Self {
            provider: record.provider.clone(),
            identity: record.identity.key.clone(),
            source_uri: record.source_uri.clone(),
            projection: record.projection(),
        }
    }

    pub fn new(
        provider: impl Into<String>,
        identity: impl Into<String>,
        source_uri: impl Into<String>,
        projection: Value,
    ) -> Self {
        Self {
            provider: provider.into(),
            identity: identity.into(),
            source_uri: source_uri.into(),
            projection,
        }
    }

    /// SHA-256 fingerprint of the canonical projection.
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.projection)
    }
}

/// One diff result. Removed entries have no current candidate; new entries have
/// no previous candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffEntry {
    pub identity: String,
    pub kind: DiffKind,
    pub current: Option<Candidate>,
    pub previous: Option<Candidate>,
    pub current_fingerprint: Option<String>,
    pub previous_fingerprint: Option<String>,
}

/// Recursively sort object keys so equality does not depend on JSON key order.
pub fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries = map.iter().collect::<Vec<_>>();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let mut sorted = Map::new();
            for (key, value) in entries {
                sorted.insert(key.clone(), canonicalize(value));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// Compact canonical JSON used for equality and fingerprints.
pub fn canonical_json(value: &Value) -> String {
    serde_json::to_string(&canonicalize(value)).expect("JSON value serializes")
}

/// `sha256:<hex>` fingerprint of a canonical projection.
pub fn fingerprint(value: &Value) -> String {
    format!(
        "sha256:{}",
        crate::sha256_hex(canonical_json(value).as_bytes())
    )
}

/// Build candidates for a provider's current records.
pub fn candidates_from_records(provider: &str, records: &[Record]) -> Vec<Candidate> {
    records
        .iter()
        .map(|record| Candidate::from_record(provider, record))
        .collect()
}

/// Diff current candidates against the previously applied candidates.
///
/// Duplicate identities on either side are an error instead of being silently
/// collapsed; [`crate::validate`] blocks such datasets before this point.
pub fn diff_candidates(
    provider: &str,
    current: &[Candidate],
    previous: &[Candidate],
) -> Result<Vec<DiffEntry>> {
    let current = unique_index(provider, "current", current)?;
    let previous = unique_index(provider, "previous", previous)?;

    let mut entries = Vec::new();
    for (identity, candidate) in &current {
        let previous_candidate = previous.get(identity);
        let current_fingerprint = candidate.fingerprint();
        let previous_fingerprint = previous_candidate.map(Candidate::fingerprint);
        let kind = match previous_fingerprint.as_deref() {
            None => DiffKind::New,
            Some(previous_fingerprint) if previous_fingerprint == current_fingerprint => {
                DiffKind::Unchanged
            }
            Some(_) => DiffKind::Changed,
        };
        entries.push(DiffEntry {
            identity: identity.clone(),
            kind,
            current: Some(candidate.clone()),
            previous: previous_candidate.cloned(),
            current_fingerprint: Some(current_fingerprint),
            previous_fingerprint,
        });
    }
    for (identity, candidate) in &previous {
        if current.contains_key(identity) {
            continue;
        }
        entries.push(DiffEntry {
            identity: identity.clone(),
            kind: DiffKind::Removed,
            current: None,
            previous: Some(candidate.clone()),
            current_fingerprint: None,
            previous_fingerprint: Some(candidate.fingerprint()),
        });
    }
    entries.sort_by(|left, right| left.identity.cmp(&right.identity));
    Ok(entries)
}

/// Normalize and diff current records against previous candidates.
pub fn diff_records(
    provider: &str,
    current: &[Record],
    previous: &[Candidate],
) -> Result<Vec<DiffEntry>> {
    diff_candidates(
        provider,
        &candidates_from_records(provider, current),
        previous,
    )
}

fn unique_index(
    provider: &str,
    side: &str,
    candidates: &[Candidate],
) -> Result<BTreeMap<String, Candidate>> {
    let mut index = BTreeMap::new();
    for candidate in candidates {
        if candidate.provider != provider {
            bail!(
                "{side} candidate provider {} does not match diff provider {provider}",
                candidate.provider
            );
        }
        if candidate.identity.trim().is_empty() {
            bail!("{side} candidate has an empty source identity");
        }
        if index
            .insert(candidate.identity.clone(), candidate.clone())
            .is_some()
        {
            bail!(
                "{side} candidates contain duplicate source identity {}",
                candidate.identity
            );
        }
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::{Candidate, DiffKind, canonical_json, diff_candidates, diff_records};
    use crate::record::Record;
    use serde_json::json;

    fn record_with_title(title: &str) -> Record {
        serde_json::from_value(json!({
            "source_uri": "https://example.test/book/one",
            "source_product_id": "one",
            "publisher": "Test Press",
            "work": {"title": title, "publication_state": "published"},
            "edition": {"title": title, "format": "paperback", "isbn_13": "978-1-56689-608-5"},
            "contributors": [{"name": "Olga Ravn", "role": "author"}],
            "displayed_fields": ["title"],
            "curation": {"status": "approved", "notes": "ok"},
            "field_sources": {
                "title": {
                    "provider": "test_press",
                    "source_uri": "https://example.test/book/one",
                    "source_type": "publisher_dataset",
                    "rights_basis": "fixture"
                }
            }
        }))
        .expect("record fixture")
    }

    #[test]
    fn classifies_new_changed_unchanged_removed() {
        let provider = "test_press";
        let changed_current = Candidate::from_record(provider, &record_with_title("The Employees"));
        let changed_previous = Candidate::from_record(provider, &record_with_title("Old Title"));
        let unchanged = Candidate::new(
            provider,
            "source:test_press:same",
            "https://example.test/book/same",
            json!({"title": "Same Title"}),
        );
        let previous_removed = Candidate::new(
            provider,
            "source:test_press:removed",
            "https://example.test/book/removed",
            json!({"title": "Removed"}),
        );
        let current = vec![changed_current, unchanged.clone()];
        let previous = vec![changed_previous, unchanged, previous_removed];
        let entries = diff_candidates(provider, &current, &previous).expect("diff");
        let kinds = entries
            .iter()
            .map(|entry| (entry.identity.as_str(), entry.kind))
            .collect::<Vec<_>>();
        assert!(kinds.contains(&("9781566896085", DiffKind::Changed)));
        assert_eq!(
            kinds
                .iter()
                .filter(|(_, kind)| *kind == DiffKind::Unchanged)
                .count(),
            1
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|(_, kind)| *kind == DiffKind::Removed)
                .count(),
            1
        );

        let empty_previous = diff_candidates(provider, &current, &[]).expect("diff");
        assert!(
            empty_previous
                .iter()
                .all(|entry| entry.kind == DiffKind::New),
            "first run must classify every current candidate as new"
        );
        assert!(DiffKind::Removed.is_destructive());
    }

    #[test]
    fn fingerprint_is_stable_across_json_field_order_and_whitespace() {
        let first: Record = serde_json::from_value(json!({
            "source_uri": "https://example.test/book/one",
            "source_product_id": "one",
            "publisher": "Test Press",
            "work": {"title": "The  Employees", "publication_state": "published"},
            "edition": {"title": "The Employees", "format": "paperback", "isbn_13": "978-1-56689-608-5"},
            "contributors": [{"name": "Olga Ravn", "role": "author"}],
            "displayed_fields": ["title"],
            "curation": {"status": "approved"},
            "field_sources": {}
        }))
        .expect("first record");
        let second: Record = serde_json::from_value(json!({
            "work": {"publication_state": "published", "title": "The Employees"},
            "edition": {"isbn_13": "9781566896085", "format": "paperback", "title": "The Employees"},
            "contributors": [{"role": "author", "name": "Olga Ravn"}],
            "displayed_fields": ["title"],
            "curation": {"status": "approved"},
            "field_sources": {},
            "publisher": "Test Press",
            "source_product_id": "one",
            "source_uri": "https://example.test/book/one"
        }))
        .expect("second record");
        assert_eq!(
            Candidate::from_record("test_press", &first).fingerprint(),
            Candidate::from_record("test_press", &second).fingerprint()
        );
    }

    #[test]
    fn canonical_json_sorts_nested_object_keys() {
        let value = json!({"b": 1, "a": {"d": 2, "c": 3}});
        assert_eq!(canonical_json(&value), r#"{"a":{"c":3,"d":2},"b":1}"#);
    }

    #[test]
    fn duplicate_identities_are_rejected() {
        let provider = "test_press";
        let candidate = Candidate::from_record(provider, &record_with_title("Title"));
        let error = diff_candidates(provider, &[candidate.clone(), candidate], &[]).unwrap_err();
        assert!(error.to_string().contains("duplicate source identity"));
    }

    #[test]
    fn diff_records_normalizes_current_records() {
        let entries =
            diff_records("test_press", &[record_with_title("The Employees")], &[]).expect("diff");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, DiffKind::New);
        assert_eq!(entries[0].identity, "9781566896085");
    }
}
