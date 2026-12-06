//! Full-corpus gates against the governed checked-in datasets.
//!
//! These tests read the real 23-dataset/9,415-record corpus and the 16 provider
//! manifests. They are the only tests that assert the production counts, so a
//! corpus change fails here instead of silently changing the gate.

use hiraeth_ingest::manifest;
use hiraeth_ingest::normalize;
use hiraeth_ingest::record;
use hiraeth_ingest::validate;
use std::collections::BTreeSet;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn manifest_dir() -> PathBuf {
    repo_root().join("priv/catalog_sources/provider_manifests")
}

fn dataset_dir() -> PathBuf {
    repo_root().join("priv/catalog_sources/real_publishers")
}

fn loaded_datasets() -> Vec<record::LoadedDataset> {
    let dir = dataset_dir();
    assert!(
        dir.is_dir(),
        "dataset directory is missing: {}",
        dir.display()
    );
    record::load_dir(&dir).expect("load governed datasets")
}

#[test]
fn full_manifest_corpus_validates_clean() {
    let dir = manifest_dir();
    assert!(
        dir.is_dir(),
        "manifest directory is missing: {}",
        dir.display()
    );
    let loaded = manifest::load_dir(&dir).expect("load provider manifests");
    assert_eq!(loaded.len(), 16, "16 checked-in provider manifests");

    let findings = manifest::validate_all(&loaded);
    assert!(findings.is_empty(), "manifest findings: {findings:#?}");

    let mut api = 0;
    let mut scrape = 0;
    let mut providers = BTreeSet::new();
    for loaded in &loaded {
        let manifest = &loaded.manifest;
        assert!(manifest.is_enabled(), "{} disabled", manifest.provider);
        assert_eq!(manifest.cadence_hours(), 24);
        assert!(
            manifest.expected_record_count.unwrap_or(0) > 0,
            "{} missing expected_record_count",
            manifest.provider
        );
        assert!(
            providers.insert(manifest.provider.clone()),
            "duplicate provider {}",
            manifest.provider
        );
        match manifest.effective_source_mode() {
            Some(manifest::SourceMode::Api) => api += 1,
            Some(manifest::SourceMode::Scrape) => scrape += 1,
            None => panic!("{} has no effective source mode", manifest.provider),
        }
    }
    assert_eq!((api, scrape), (14, 2));
    assert_eq!(providers.len(), 16);

    let deep_vellum = loaded
        .iter()
        .find(|loaded| loaded.manifest.provider == "deep_vellum_official_store")
        .expect("deep vellum manifest");
    assert_eq!(
        deep_vellum
            .manifest
            .spider
            .as_ref()
            .and_then(|spider| spider.module.as_deref()),
        Some("deep_vellum")
    );
    let tilted_axis = loaded
        .iter()
        .find(|loaded| loaded.manifest.provider == "tilted_axis_press_official_site")
        .expect("tilted axis manifest");
    assert_eq!(
        tilted_axis
            .manifest
            .cover_source
            .as_ref()
            .and_then(|source| source.endpoint.as_deref()),
        Some("https://www.tiltedaxispress.com/shop?category=print")
    );
}

#[test]
fn full_record_corpus_parses_and_validates_clean() {
    let loaded = loaded_datasets();
    assert_eq!(loaded.len(), 23, "23 governed publisher datasets");
    let total = loaded
        .iter()
        .map(|loaded| loaded.dataset.records.len())
        .sum::<usize>();
    assert_eq!(total, 9_415, "governed corpus record count");
    assert_eq!(
        loaded
            .iter()
            .map(|loaded| loaded.dataset.provider.as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        23,
        "each dataset declares a unique provider"
    );
    assert!(
        loaded.iter().all(|loaded| loaded.checksum.len() == 64),
        "every dataset has a computed SHA-256"
    );

    let datasets = loaded
        .iter()
        .map(|loaded| loaded.dataset.clone())
        .collect::<Vec<_>>();
    let findings = validate::validate_datasets(&datasets);
    assert!(findings.is_empty(), "corpus findings: {findings:#?}");

    // Strict mode surfaces the governed corpus's explicit unknown-contributor
    // sentinel. Those are the only strict findings and are reported as coverage
    // gaps by the governed policy rather than silently dropped.
    let strict =
        validate::validate_datasets_with(&datasets, &validate::ValidationOptions::strict());
    assert_eq!(strict.len(), 414, "strict placeholder findings");
    assert!(
        strict
            .iter()
            .all(|finding| finding.code == validate::FindingCode::RecordContributorPlaceholder),
        "unexpected strict findings: {strict:#?}"
    );
}

#[test]
fn full_corpus_coverage_and_slug_parity_are_pinned() {
    let loaded = loaded_datasets();
    let datasets = loaded
        .iter()
        .map(|loaded| loaded.dataset.clone())
        .collect::<Vec<_>>();

    let mut totals = validate::CoverageReport::default();
    for dataset in &datasets {
        let report = validate::coverage_report(dataset);
        totals.records += report.records;
        totals.missing_isbn_with_reason += report.missing_isbn_with_reason;
        totals.missing_isbn_without_reason += report.missing_isbn_without_reason;
        totals.missing_published_on += report.missing_published_on;
        totals.missing_cover_with_reason += report.missing_cover_with_reason;
        totals.missing_cover_without_reason += report.missing_cover_without_reason;
        totals.missing_storefront_url += report.missing_storefront_url;
        totals.missing_review_links += report.missing_review_links;
        totals.structured_missing_fields += report.structured_missing_fields;
        totals.unknown_contributor += report.unknown_contributor;
        totals.duplicate_source_identities += report.duplicate_source_identities;
    }
    assert_eq!(totals.records, 9_415);
    assert_eq!(totals.missing_isbn_with_reason, 1_669);
    assert_eq!(totals.missing_isbn_without_reason, 0);
    assert_eq!(totals.missing_published_on, 1_074);
    assert_eq!(totals.missing_cover_with_reason, 5);
    assert_eq!(totals.missing_cover_without_reason, 0);
    assert_eq!(totals.missing_storefront_url, 0);
    assert_eq!(totals.missing_review_links, 9_364);
    assert_eq!(totals.structured_missing_fields, 2_093);
    assert_eq!(totals.unknown_contributor, 414);
    assert_eq!(totals.duplicate_source_identities, 0);

    let normalized = datasets
        .iter()
        .flat_map(|dataset| {
            dataset
                .records
                .iter()
                .map(|record| normalize::normalize_record(&dataset.provider, record))
        })
        .collect::<Vec<_>>();
    assert_eq!(normalized.len(), 9_415);
    let edition_slugs = normalized
        .iter()
        .map(|record| record.edition_slug.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(edition_slugs.len(), 9_415, "edition slugs are unique");
    let work_slugs = normalized
        .iter()
        .map(|record| record.work_slug.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(work_slugs.len(), 7_565, "work slugs match the G1 store");
    assert!(
        normalized.iter().all(|record| record
            .contributors
            .iter()
            .all(|contributor| !contributor.slug.is_empty())),
        "every contributor has a slug"
    );

    // A dry-run against an empty canonical store classifies the whole corpus as
    // new; this is the read-only path used by `hiraeth ingest`.
    let store = hiraeth_store::Store::open_in_memory().expect("in-memory store");
    let mut diff = hiraeth_ingest::candidate::DiffSummary::default();
    for dataset in &datasets {
        let summary = hiraeth_ingest::candidate::classify_records(
            &store,
            &dataset.provider,
            &dataset.records,
        )
        .expect("classify corpus");
        diff.records += summary.records;
        diff.new += summary.new;
        diff.changed += summary.changed;
        diff.unchanged += summary.unchanged;
        diff.removed += summary.removed;
        diff.approved += summary.approved;
        diff.pending_review += summary.pending_review;
    }
    assert_eq!(diff.records, 9_415);
    assert_eq!(diff.new, 9_415);
    assert_eq!(diff.changed, 0);
    assert_eq!(diff.unchanged, 0);
    assert_eq!(diff.removed, 0);
    assert_eq!(diff.approved, 9_415);
}

#[test]
fn validation_is_deterministic_sorted_and_repeatable() {
    let loaded = loaded_datasets();
    let datasets = loaded
        .iter()
        .map(|loaded| loaded.dataset.clone())
        .collect::<Vec<_>>();
    let first = validate::validate_datasets_with(&datasets, &validate::ValidationOptions::strict());
    let second =
        validate::validate_datasets_with(&datasets, &validate::ValidationOptions::strict());
    assert_eq!(first, second);
    assert!(
        first
            .windows(2)
            .all(|pair| (pair[0].path.as_str(), pair[0].code.as_str())
                <= (pair[1].path.as_str(), pair[1].code.as_str())),
        "findings must be sorted by path then code"
    );
}
