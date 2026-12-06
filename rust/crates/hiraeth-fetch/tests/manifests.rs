//! Manifest coverage: the checked-in policy corpus must pass the shared gate
//! and expose the adapter coverage the fetch service claims.

use std::path::PathBuf;
use std::time::Duration;

use hiraeth_fetch::manifest::{ApiKind, DEFAULT_MAX_BODY_BYTES, ManifestExt, ManifestRegistry};

fn manifests_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../priv/catalog_sources/provider_manifests")
}

#[test]
fn all_checked_in_manifests_load_and_validate() {
    let registry = ManifestRegistry::load_dir(manifests_dir())
        .expect("all checked-in provider manifests must pass the shared gate");

    assert_eq!(registry.len(), 16);
    assert_eq!(registry.source_mode_counts().get("api").copied(), Some(14));
    assert_eq!(
        registry.source_mode_counts().get("scrape").copied(),
        Some(2)
    );

    let api_counts = registry.api_kind_counts();
    assert_eq!(api_counts.get("shopify").copied(), Some(6));
    assert_eq!(api_counts.get("woocommerce").copied(), Some(2));
    assert_eq!(api_counts.get("wordpress").copied(), Some(3));
    assert_eq!(api_counts.get("squarespace").copied(), Some(4));
}

#[test]
fn registry_resolves_provider_policy_from_the_manifest() {
    let registry = ManifestRegistry::load_dir(manifests_dir()).expect("manifests load");
    let manifest = registry
        .require("deep_vellum_official_store")
        .expect("deep vellum manifest");

    assert_eq!(manifest.provider_name(), "Deep Vellum");
    assert_eq!(manifest.publisher_name(), "Deep Vellum");
    assert_eq!(
        manifest.fetch_mode().map(|mode| mode.as_str()),
        Some("scrape")
    );
    assert_eq!(manifest.api_kind(), Some(ApiKind::Shopify));
    assert_eq!(
        manifest.allowed_source_hosts(),
        vec!["store.deepvellum.org".to_string()]
    );
    assert_eq!(manifest.effective_max_bytes(), 10 * 1024 * 1024);
    assert_eq!(manifest.min_delay(), Duration::from_millis(250));
    assert_eq!(manifest.max_concurrency(), 2);
}

#[test]
fn body_caps_above_the_service_ceiling_are_reported_not_hidden() {
    let registry = ManifestRegistry::load_dir(manifests_dir()).expect("manifests load");
    let clamped = registry.clamped_body_caps();

    assert_eq!(clamped.len(), 12);
    let nyrb = clamped
        .iter()
        .find(|(provider, _)| *provider == "nyrb_official_store")
        .expect("nyrb cap");
    assert_eq!(nyrb.1.declared, 50 * 1024 * 1024);
    assert_eq!(nyrb.1.effective, DEFAULT_MAX_BODY_BYTES);
    assert!(nyrb.1.clamped());

    let pushkin = registry
        .require("pushkin_press_official_site")
        .expect("pushkin manifest");
    assert_eq!(pushkin.effective_max_bytes(), 8_000_000);
    assert!(!pushkin.body_cap().clamped());
}

#[test]
fn unknown_provider_is_a_typed_error() {
    let registry = ManifestRegistry::load_dir(manifests_dir()).expect("manifests load");
    let error = registry.require("not_a_provider").expect_err("unknown");

    assert!(matches!(
        error,
        hiraeth_fetch::manifest::ManifestError::UnknownProvider(provider)
            if provider == "not_a_provider"
    ));
}
