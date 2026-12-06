//! Tolerant types for the governed real-publisher dataset and provider fetches.
//!
//! The pre-seed gate must be able to *report* a missing or malformed field, so
//! required values are parsed as empty defaults and checked by `validate`.
//! Unknown keys are preserved in `extra` instead of being silently dropped.

use crate::ExtraFields;
use crate::manifest::PolicyStatement;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const NON_DATASET_FILES: [&str; 4] = [
    "schema.json",
    "source_artifacts_manifest.json",
    "source_authority_manifest.json",
    "source_coverage_report.json",
];

/// One checked-in provider dataset.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Dataset {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub retrieved_at: Option<String>,
    #[serde(default)]
    pub license_note: Option<String>,
    #[serde(default)]
    pub provider_permissions: Option<ProviderPermissions>,
    #[serde(default)]
    pub records: Vec<Record>,
    #[serde(default)]
    pub prose_curation: Option<Value>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub file_checksum: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl Dataset {
    /// Parse a dataset body without recording its file provenance.
    pub fn from_json_str(body: &str) -> Result<Self> {
        serde_json::from_str(body).context("parse provider dataset JSON")
    }
}

/// A parsed dataset together with the governed file provenance computed at load.
#[derive(Debug, Clone)]
pub struct LoadedDataset {
    pub path: PathBuf,
    pub file: String,
    pub checksum: String,
    pub dataset: Dataset,
}

/// Parse every dataset JSON file in a directory, sorted by filename.
///
/// The authority/artifact/coverage manifests and `schema.json` are not
/// datasets and are skipped, mirroring the Elixir loader.
pub fn load_dir(dir: impl AsRef<Path>) -> Result<Vec<LoadedDataset>> {
    let dir = dir.as_ref();
    let mut paths = std::fs::read_dir(dir)
        .with_context(|| format!("read dataset directory {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            !NON_DATASET_FILES.contains(&name)
        })
        .collect::<Vec<_>>();
    paths.sort();

    paths.into_iter().map(load_file).collect()
}

/// Parse one dataset file and record its computed SHA-256 checksum.
///
/// The JSON may carry a stale `file_checksum`/`file_path` from the generator;
/// those fields are overwritten with the values of the file being read, which
/// is the provenance contract the Elixir loader uses for import runs.
pub fn load_file(path: impl AsRef<Path>) -> Result<LoadedDataset> {
    let path = path.as_ref();
    let bytes =
        std::fs::read(path).with_context(|| format!("read provider dataset {}", path.display()))?;
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("dataset.json")
        .to_string();
    let checksum = crate::sha256_hex(&bytes);
    let mut dataset: Dataset = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse provider dataset {}", path.display()))?;
    dataset.file = Some(file.clone());
    dataset.file_checksum = Some(checksum.clone());
    dataset.file_path = Some(path.to_string_lossy().to_string());

    Ok(LoadedDataset {
        path: path.to_path_buf(),
        file,
        checksum,
        dataset,
    })
}

/// Dataset-level provider permissions block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct ProviderPermissions {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub source_urls: Vec<String>,
    #[serde(default)]
    pub source_hosts: Vec<String>,
    #[serde(default)]
    pub cover_hosts: Vec<String>,
    #[serde(default)]
    pub permission_basis: Option<String>,
    #[serde(default)]
    pub cover_cache_policy: Option<String>,
    #[serde(default)]
    pub excluded_content: Vec<String>,
    #[serde(default)]
    pub takedown_contact: Option<String>,
    #[serde(default)]
    pub not_legal_advice: Option<PolicyStatement>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One canonical source record.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Record {
    #[serde(default)]
    pub source_uri: String,
    #[serde(default)]
    pub source_product_id: String,
    #[serde(default)]
    pub source_sku: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub publisher: String,
    #[serde(default)]
    pub imprint: Option<String>,
    #[serde(default)]
    pub slug_scope: Option<String>,
    #[serde(default)]
    pub work: Option<Work>,
    #[serde(default)]
    pub edition: Option<Edition>,
    #[serde(default)]
    pub contributors: Vec<Contributor>,
    #[serde(default)]
    pub cover: Option<Cover>,
    #[serde(default)]
    pub no_cover_reason: Option<String>,
    #[serde(default)]
    pub cover_fallback_reason: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub synopsis: Option<String>,
    #[serde(default)]
    pub storefront_url: Option<String>,
    #[serde(default)]
    pub editorial_praise: Vec<EditorialPraise>,
    #[serde(default)]
    pub review_links: Vec<ReviewLink>,
    #[serde(default)]
    pub series: Vec<SeriesMembership>,
    #[serde(default)]
    pub displayed_fields: Vec<String>,
    #[serde(default)]
    pub field_sources: BTreeMap<String, FieldSource>,
    #[serde(default)]
    pub curation: Option<Curation>,
    #[serde(default)]
    pub missing_fields: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl Record {
    pub fn work_title(&self) -> &str {
        self.work
            .as_ref()
            .map(|work| work.title.as_str())
            .unwrap_or("")
    }

    pub fn edition_title(&self) -> &str {
        self.edition
            .as_ref()
            .map(|edition| edition.title.as_str())
            .unwrap_or("")
    }

    pub fn edition_isbn(&self) -> Option<&str> {
        self.edition
            .as_ref()
            .and_then(|edition| edition.isbn_13.as_deref())
    }

    pub fn edition_format(&self) -> Option<&str> {
        self.edition
            .as_ref()
            .and_then(|edition| edition.format.as_deref())
    }

    pub fn edition_published_on(&self) -> Option<&str> {
        self.edition
            .as_ref()
            .and_then(|edition| edition.published_on.as_deref())
    }
}

/// Abstract work metadata.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Work {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub original_language_code: Option<String>,
    #[serde(default)]
    pub publication_state: Option<String>,
    #[serde(default)]
    pub subjects: Vec<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Concrete edition metadata.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Edition {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub published_on: Option<String>,
    #[serde(default)]
    pub isbn_13: Option<String>,
    #[serde(default)]
    pub language_code: Option<String>,
    #[serde(default)]
    pub page_count: Option<i64>,
    #[serde(default)]
    pub dimensions: Option<Dimensions>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Physical book dimensions.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Dimensions {
    #[serde(default)]
    pub height_mm: Option<i64>,
    #[serde(default)]
    pub width_mm: Option<i64>,
    #[serde(default)]
    pub depth_mm: Option<i64>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One credited contributor.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Contributor {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub position: Option<i64>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Cover provenance for one record.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Cover {
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub rights_basis: Option<String>,
    #[serde(default)]
    pub attribution_text: Option<String>,
    #[serde(default)]
    pub attribution_url: Option<String>,
    #[serde(default)]
    pub cache_policy: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One sourced editorial quote.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct EditorialPraise {
    #[serde(default)]
    pub quote: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub source_uri: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One link-first review reference.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct ReviewLink {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub source_uri: Option<String>,
    #[serde(default)]
    pub rights_basis: Option<String>,
    #[serde(default)]
    pub excerpt: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Source-backed series or collection membership.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct SeriesMembership {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub position: Option<i64>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub source_uri: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Field-level provenance for one displayed field.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct FieldSource {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub source_uri: String,
    #[serde(default)]
    pub source_type: String,
    #[serde(default)]
    pub rights_basis: String,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Curator review state for one record.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Curation {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[cfg(test)]
mod tests {
    use super::{Dataset, load_dir};

    const FIXTURE: &str = r#"{
      "provider": "test_press",
      "retrieved_at": "2026-10-31T19:16:03Z",
      "license_note": "fixture",
      "provider_permissions": {
        "provider": "test_press",
        "source_urls": ["https://example.test/books"],
        "source_hosts": ["example.test"],
        "cover_hosts": ["cdn.example.test"],
        "permission_basis": "fixture permission",
        "cover_cache_policy": "cache_allowed",
        "excluded_content": ["raw_html"],
        "takedown_contact": "https://example.test/contact",
        "not_legal_advice": "Not legal advice."
      },
      "records": [{
        "source_uri": "https://example.test/book/one",
        "source_product_id": "one",
        "publisher": "Test Press",
        "work": {"title": "The Employees", "publication_state": "published"},
        "edition": {"title": "The Employees", "format": "paperback"},
        "contributors": [{"name": "Olga Ravn", "role": "author"}],
        "displayed_fields": ["title"],
        "curation": {"status": "approved", "notes": "ok"},
        "field_sources": {"title": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"}},
        "future_record_field": {"kept": true}
      }],
      "future_dataset_field": 42
    }"#;

    #[test]
    fn parses_dataset_and_preserves_unknown_fields() {
        let dataset = Dataset::from_json_str(FIXTURE).expect("fixture parses");
        assert_eq!(dataset.provider, "test_press");
        assert_eq!(dataset.records.len(), 1);
        assert!(dataset.extra.contains_key("future_dataset_field"));
        assert!(dataset.records[0].extra.contains_key("future_record_field"));
        assert_eq!(dataset.records[0].work_title(), "The Employees");
        assert_eq!(dataset.records[0].edition_format(), Some("paperback"));
    }

    #[test]
    fn loads_datasets_and_skips_manifests() {
        let dir = std::env::temp_dir().join(format!("hiraeth-datasets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("dataset.json"), FIXTURE).expect("write dataset");
        std::fs::write(dir.join("schema.json"), "{}").expect("write schema");
        std::fs::write(
            dir.join("source_authority_manifest.json"),
            r#"{"providers":[]}"#,
        )
        .expect("write authority");
        std::fs::write(dir.join("notes.txt"), "ignored").expect("write notes");

        let loaded = load_dir(&dir).expect("load datasets");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].file, "dataset.json");
        assert_eq!(loaded[0].checksum.len(), 64);
        assert_eq!(
            loaded[0].dataset.file_checksum.as_deref(),
            Some(loaded[0].checksum.as_str())
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
