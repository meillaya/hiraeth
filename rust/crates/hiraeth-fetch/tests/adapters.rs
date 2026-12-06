//! Fixture-driven adapter tests. No external network and no live provider.

use std::path::PathBuf;

use hiraeth_fetch::adapters::html::parse_detail;
use hiraeth_fetch::adapters::{
    AdapterError, AdapterRuntime, FetchOutcome, FetchedRecord, ProviderAdapter, SystemPacer,
    fetch_provider, shopify, woocommerce, wordpress,
};
use hiraeth_fetch::http::{ExpectedContent, FetchError, FetchResponse, HttpFetcher};
use hiraeth_fetch::manifest::{ApiConfig, ProviderManifest, RateLimit};
use url::Url;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .expect("fixture")
}

struct FixtureFetcher {
    shopify: String,
    woocommerce: String,
    wordpress: String,
}

impl HttpFetcher for FixtureFetcher {
    fn get(&self, url: &str, expected: ExpectedContent) -> Result<FetchResponse, FetchError> {
        let (body, content_type) = if url.contains("/wp-json/wc/store/products") {
            (self.woocommerce.clone(), "application/json")
        } else if url.contains("/wp-json/wp/v2/") {
            (self.wordpress.clone(), "application/json")
        } else if url.contains("products.json") {
            (self.shopify.clone(), "application/json")
        } else {
            return Err(FetchError::HttpStatus(404));
        };
        assert_eq!(expected, ExpectedContent::Json);
        Ok(FetchResponse {
            request_id: "fixture-request".to_string(),
            status: 200,
            final_url: Url::parse(url).expect("url"),
            content_type: Some(content_type.to_string()),
            body: body.into_bytes(),
            redirects: 0,
        })
    }
}

fn fetcher() -> FixtureFetcher {
    FixtureFetcher {
        shopify: fixture("shopify_products.json"),
        woocommerce: fixture("woocommerce_products.json"),
        wordpress: fixture("wordpress_posts.json"),
    }
}

fn run(
    adapter: &dyn ProviderAdapter,
    manifest: &ProviderManifest,
    fetcher: &FixtureFetcher,
) -> Result<FetchOutcome, AdapterError> {
    let pacer = SystemPacer;
    let runtime = AdapterRuntime::new(fetcher, &pacer);
    adapter.fetch(manifest, &runtime)
}

fn manifest(provider: &str, name: &str, api_type: &str) -> ProviderManifest {
    let endpoint = "https://fixture.example";
    ProviderManifest {
        provider: provider.to_string(),
        name: Some(name.to_string()),
        source_mode: Some("api".to_string()),
        source_urls: vec![format!("{endpoint}/")],
        source_hosts: vec!["fixture.example".to_string()],
        cover_hosts: vec!["fixture.example".to_string()],
        permission_basis: Some("Fixture permission basis for adapter tests.".to_string()),
        takedown_contact: Some("https://fixture.example/contact".to_string()),
        excluded_content: vec!["cart_checkout_account".to_string()],
        cover_cache_policy: Some("cache_allowed".to_string()),
        api: Some(ApiConfig {
            api_type: Some(api_type.to_string()),
            endpoint: Some(endpoint.to_string()),
            ..Default::default()
        }),
        rate_limit: Some(RateLimit {
            max_bytes: Some(10 * 1024 * 1024),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn titles(outcome: &FetchOutcome) -> Vec<&str> {
    outcome
        .records
        .iter()
        .map(|record: &FetchedRecord| record.work.title.as_str())
        .collect()
}

#[test]
fn shopify_products_are_normalized_and_filtered() {
    let manifest = manifest("fixture_shopify", "Fixture Press", "shopify");
    let fetcher = fetcher();
    let outcome = run(&shopify::ADAPTER, &manifest, &fetcher).expect("shopify fixture");

    assert_eq!(
        titles(&outcome),
        vec!["The Fixture Book", "The Fixture Book", "Another Fixture"]
    );
    assert_eq!(outcome.snapshots.len(), 1);

    let paperback = &outcome.records[0];
    assert_eq!(paperback.provider, "fixture_shopify");
    assert_eq!(paperback.publisher, "Fixture Press");
    assert_eq!(
        paperback.source_uri,
        "https://fixture.example/products/the-fixture-book"
    );
    assert_eq!(paperback.edition.isbn_13.as_deref(), Some("9781593767358"));
    assert_eq!(paperback.edition.format.as_deref(), Some("paperback"));
    assert_eq!(
        paperback.work.subjects,
        vec!["author-jane-doe", "translator-ana-silva"]
    );
    assert_eq!(paperback.contributors.len(), 2);
    assert_eq!(paperback.contributors[0].name, "Jane Doe");
    assert_eq!(paperback.contributors[0].role, "author");
    assert_eq!(paperback.contributors[1].name, "Ana Silva");
    assert_eq!(paperback.contributors[1].role, "translator");
    assert_eq!(
        paperback.cover.source_url,
        "https://cdn.shopify.com/fixture-book.jpg"
    );
    assert_eq!(
        paperback
            .field_sources
            .get("title")
            .expect("title provenance")
            .rights_basis,
        "Fixture permission basis for adapter tests."
    );

    let ebook = &outcome.records[1];
    assert_eq!(ebook.edition.format.as_deref(), Some("ebook"));
    assert!(ebook.edition.isbn_13.is_none());
    assert!(ebook.missing_fields.is_some());

    let vendor_author = &outcome.records[2];
    assert_eq!(vendor_author.contributors.len(), 1);
    assert_eq!(vendor_author.contributors[0].name, "John Smith");
    assert_eq!(vendor_author.edition.format.as_deref(), Some("hardcover"));
    assert!(vendor_author.cover.source_url.is_empty());
}

#[test]
fn woocommerce_products_are_normalized_and_contributors_typed() {
    let manifest = manifest("fixture_woo", "Fixture Press", "woocommerce");
    let fetcher = fetcher();
    let outcome = run(&woocommerce::ADAPTER, &manifest, &fetcher).expect("woo fixture");

    assert_eq!(titles(&outcome), vec!["The Woo Fixture"]);
    let record = &outcome.records[0];
    assert_eq!(
        record.source_uri,
        "https://fixture.example/product/the-woo-fixture"
    );
    assert_eq!(record.edition.isbn_13.as_deref(), Some("9780306406157"));
    assert_eq!(record.edition.published_on.as_deref(), Some("2024-02-29"));
    assert_eq!(record.edition.format.as_deref(), Some("paperback"));
    assert_eq!(record.description.as_deref(), Some("Poems for fixtures."));
    assert_eq!(record.contributors.len(), 2);
    assert_eq!(record.contributors[0].name, "Jane Doe");
    assert_eq!(record.contributors[0].role, "author");
    assert_eq!(record.contributors[1].name, "Ana Silva");
    assert_eq!(record.contributors[1].role, "translator");
    assert_eq!(
        record.cover.source_url,
        "https://fixture.example/covers/woo.jpg"
    );
}

#[test]
fn wordpress_posts_are_normalized_and_offsite_links_fall_back() {
    let manifest = manifest("fixture_wordpress", "Fixture Press", "wordpress");
    let fetcher = fetcher();
    let outcome = run(&wordpress::ADAPTER, &manifest, &fetcher).expect("wordpress fixture");

    assert_eq!(
        titles(&outcome),
        vec!["The Fixture Book", "Offsite Fixture"]
    );

    let book = &outcome.records[0];
    assert_eq!(
        book.source_uri,
        "https://fixture.example/book/the-fixture-book"
    );
    assert_eq!(book.edition.isbn_13.as_deref(), Some("9781593767358"));
    assert_eq!(book.edition.format.as_deref(), Some("paperback"));
    assert_eq!(book.description.as_deref(), Some("A deterministic novel."));
    assert_eq!(
        book.cover.source_url,
        "https://fixture.example/media/cover-large.jpg"
    );
    assert_eq!(book.work.subjects, vec!["Paperback", "Fiction"]);
    assert!(book.contributors.is_empty());

    let offsite = &outcome.records[1];
    assert_eq!(offsite.source_uri, "https://fixture.example/?p=43");
    assert!(offsite.cover.source_url.is_empty());
    assert!(offsite.edition.isbn_13.is_none());
}

#[test]
fn detail_fixture_is_parsed() {
    let detail = parse_detail(
        "fixture_press",
        "https://fixture.example/book/the-detail-fixture",
        &fixture("detail.html"),
    );

    assert_eq!(detail.title.as_deref(), Some("The Detail Fixture"));
    assert_eq!(
        detail.description.as_deref(),
        Some("A fixture detail page for adapter tests.")
    );
    assert_eq!(
        detail.cover_url.as_deref(),
        Some("https://fixture.example/covers/detail-fixture.jpg")
    );
    assert_eq!(detail.isbn_13.as_deref(), Some("9781593767358"));
    assert_eq!(detail.published_on.as_deref(), Some("2024-03-12"));
    assert_eq!(detail.format.as_deref(), Some("paperback"));
    assert_eq!(detail.page_count, Some(320));
    assert_eq!(detail.contributors.len(), 2);
    assert_eq!(detail.contributors[0].name, "Jane Doe");
    assert_eq!(detail.contributors[0].role, "author");
    assert_eq!(detail.contributors[1].name, "Ana Silva");
    assert_eq!(detail.contributors[1].role, "translator");
}

#[test]
fn manifest_without_a_supported_adapter_is_typed() {
    let mut manifest = manifest("fixture_unknown", "Fixture Press", "squarespace");
    if let Some(api) = manifest.api.as_mut() {
        api.api_type = Some("unknown_api".to_string());
    }
    let fetcher = fetcher();
    let pacer = SystemPacer;
    let runtime = AdapterRuntime::new(&fetcher, &pacer);
    let error = fetch_provider(&manifest, &runtime).expect_err("unknown adapter");

    assert!(matches!(error, AdapterError::Manifest(_)));
}

#[test]
fn fetch_outcome_extends_pages() {
    let mut outcome = FetchOutcome::default();
    let manifest = manifest("fixture_shopify", "Fixture Press", "shopify");
    let fetcher = fetcher();
    let pacer = SystemPacer;
    let runtime = AdapterRuntime::new(&fetcher, &pacer);
    outcome.extend(
        shopify::ADAPTER
            .fetch(&manifest, &runtime)
            .expect("shopify fixture"),
    );
    assert!(!outcome.records.is_empty());
    assert_eq!(outcome.snapshots.len(), 1);
}
