//! Deserialization types for the governed real-publisher dataset.
//!
//! Only fields needed by the canonical tables are typed. Provenance and
//! curation blobs stay as `serde_json::Value` and are stored compressed in
//! `source_records.raw_zstd` for replay/audit.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize, Serialize)]
pub struct Dataset {
    pub provider: String,
    #[serde(default)]
    pub records: Vec<Record>,
    #[serde(default)]
    pub file_checksum: Option<String>,
    #[serde(default)]
    pub license_note: Option<String>,
    #[serde(default)]
    pub retrieved_at: Option<String>,
    #[serde(default)]
    pub provider_permissions: Option<Value>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Record {
    pub source_uri: String,
    pub source_product_id: String,
    #[serde(default)]
    pub source_sku: Option<String>,
    pub publisher: String,
    #[serde(default)]
    pub imprint: Option<String>,
    #[serde(default)]
    pub slug_scope: Option<String>,
    pub work: Work,
    pub edition: Edition,
    #[serde(default)]
    pub contributors: Vec<Contributor>,
    #[serde(default)]
    pub cover: Option<Cover>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub synopsis: Option<String>,
    #[serde(default)]
    pub storefront_url: Option<String>,
    #[serde(default)]
    pub editorial_praise: Vec<Value>,
    #[serde(default)]
    pub review_links: Vec<Value>,
    #[serde(default)]
    pub series: Vec<SeriesMembership>,
    #[serde(default)]
    pub displayed_fields: Vec<String>,
    #[serde(default)]
    pub field_sources: Option<Value>,
    #[serde(default)]
    pub curation: Option<Value>,
    #[serde(default)]
    pub missing_fields: Option<Value>,
    #[serde(default)]
    pub no_cover_reason: Option<String>,
    #[serde(default)]
    pub cover_fallback_reason: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Work {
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
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Edition {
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
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Dimensions {
    #[serde(default)]
    pub height_mm: Option<i64>,
    #[serde(default)]
    pub width_mm: Option<i64>,
    #[serde(default)]
    pub depth_mm: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Contributor {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub position: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Cover {
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub rights_basis: Option<String>,
    #[serde(default)]
    pub cache_policy: Option<String>,
    #[serde(default)]
    pub attribution_text: Option<String>,
    #[serde(default)]
    pub attribution_url: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SeriesMembership {
    pub title: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub position: Option<i64>,
}
