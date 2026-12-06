//! Provider-source seeding from the governed manifest directory.

use crate::canonical::{ProviderSourceInput, upsert_provider_source};
use crate::manifest;
use crate::sha256_hex;
use anyhow::{Context, Result, bail};
use hiraeth_store::Store;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One seeded provider-source row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSyncRow {
    pub provider: String,
    pub checksum: String,
    pub source_mode: String,
    pub source_hosts: Vec<String>,
    pub cover_hosts: Vec<String>,
    pub cadence_hours: u32,
    pub enabled: bool,
}

/// Provider sync result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSyncSummary {
    pub directory: String,
    pub manifests: usize,
    pub providers: Vec<ProviderSyncRow>,
}

/// Seed/update `provider_sources` from every governed manifest in `dir`.
///
/// The manifest JSON is the source of truth for mode, hosts, cadence, and
/// enabled state. Checksums are computed from the exact bytes loaded so a
/// future manifest diff is visible to ops.
pub fn sync_provider_sources(
    store: &mut Store,
    dir: impl AsRef<Path>,
    now: i64,
) -> Result<ProviderSyncSummary> {
    let dir = dir.as_ref();
    let loaded = manifest::load_dir(dir)?;
    let findings = manifest::validate_all(&loaded);
    if !findings.is_empty() {
        let summary = findings
            .iter()
            .map(|finding| format!("{} {}: {}", finding.code, finding.path, finding.message))
            .collect::<Vec<_>>()
            .join("; ");
        bail!("provider manifest validation failed: {summary}");
    }

    let mut providers = Vec::with_capacity(loaded.len());
    for loaded_manifest in &loaded {
        let bytes = std::fs::read(&loaded_manifest.path)
            .with_context(|| format!("read manifest {}", loaded_manifest.path.display()))?;
        let checksum = sha256_hex(&bytes);
        let input = ProviderSourceInput::from_manifest(&loaded_manifest.manifest, Some(&checksum));
        let source = upsert_provider_source(store, &input, now)?;
        let row = ProviderSyncRow {
            provider: source.provider,
            checksum,
            source_mode: input.source_mode,
            source_hosts: input.source_hosts,
            cover_hosts: input.cover_hosts,
            cadence_hours: input.cadence_hours,
            enabled: input.enabled,
        };
        providers.push(row);
    }
    providers.sort_by(|left, right| left.provider.cmp(&right.provider));
    Ok(ProviderSyncSummary {
        directory: dir.display().to_string(),
        manifests: loaded.len(),
        providers,
    })
}

#[cfg(test)]
mod tests {
    use super::sync_provider_sources;
    use hiraeth_store::Store;
    use std::path::PathBuf;

    const MANIFEST: &str = r#"{
      "provider": "sync_press",
      "name": "Sync Press",
      "source_mode": "api",
      "source_urls": ["https://www.sync.example/books"],
      "source_hosts": ["www.sync.example"],
      "cover_hosts": ["cdn.sync.example"],
      "cover_cache_policy": "cache_allowed",
      "permission_basis": "Operator-authorized public catalog refresh.",
      "takedown_contact": "https://www.sync.example/contact",
      "excluded_content": ["cart_checkout_account"],
      "not_legal_advice": true,
      "cadence_hours": 12,
      "expected_record_count": 1,
      "api": {"type": "shopify", "endpoint": "https://www.sync.example"}
    }"#;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "hiraeth-providers-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn sync_is_idempotent_and_stores_allowlists() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("sync_press.json"), MANIFEST).expect("manifest");
        let mut store = Store::open_in_memory().expect("store");
        let first = sync_provider_sources(&mut store, &dir, 100).expect("first sync");
        assert_eq!(first.manifests, 1);
        assert_eq!(first.providers.len(), 1);
        assert_eq!(first.providers[0].provider, "sync_press");
        assert_eq!(first.providers[0].source_mode, "api");
        assert_eq!(first.providers[0].cover_hosts, vec!["cdn.sync.example"]);
        assert_eq!(first.providers[0].checksum.len(), 64);

        let second = sync_provider_sources(&mut store, &dir, 200).expect("second sync");
        assert_eq!(second, first, "manifest checksum and rows are stable");
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM provider_sources", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 1);
        std::fs::remove_dir_all(dir).ok();
    }
}
