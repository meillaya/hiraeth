//! Parity tests for Squarespace, Astra House, provider-specific detail parsers,
//! WordPress detail enrichment, and pacing/pagination policy.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use hiraeth_fetch::adapters::html::DetailRecord;
use hiraeth_fetch::adapters::{
    AdapterError, AdapterRuntime, FetchedRecord, ProviderAdapter, RecordingPacer, shopify,
    squarespace, wordpress,
};
use hiraeth_fetch::http::{ExpectedContent, FetchError, FetchResponse, HttpFetcher};
use hiraeth_fetch::manifest::{
    ApiConfig, CoverSource, ManifestExt, ProviderManifest, RateLimit, SpiderConfig,
};
use hiraeth_fetch::obscura::ObscuraClient;
use hiraeth_fetch::scrape::scrape_manifest;
use hiraeth_fetch::spiders;
use serde_json::json;
use url::Url;

fn fixture(name: &str) -> String {
    fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .expect("fixture")
}

struct RouteFetcher {
    routes: BTreeMap<String, (&'static str, String)>,
}

impl RouteFetcher {
    fn new(routes: impl IntoIterator<Item = (&'static str, &'static str, String)>) -> Self {
        let routes = routes
            .into_iter()
            .map(|(url, content_type, body)| (url.to_string(), (content_type, body)))
            .collect();
        Self { routes }
    }
}

impl HttpFetcher for RouteFetcher {
    fn get(&self, url: &str, _expected: ExpectedContent) -> Result<FetchResponse, FetchError> {
        let Some((content_type, body)) = self.routes.get(url) else {
            return Err(FetchError::HttpStatus(404));
        };
        Ok(FetchResponse {
            request_id: format!("fixture-{}", body.len()),
            status: 200,
            final_url: Url::parse(url).expect("url"),
            content_type: Some((*content_type).to_string()),
            body: body.as_bytes().to_vec(),
            redirects: 0,
        })
    }
}

fn base(provider: &str, name: &str, mode: &str, host: &str) -> ProviderManifest {
    ProviderManifest {
        provider: provider.to_string(),
        name: Some(name.to_string()),
        source_mode: Some(mode.to_string()),
        source_urls: vec![format!("https://{host}/")],
        source_hosts: vec![host.to_string()],
        cover_hosts: vec![host.to_string()],
        permission_basis: Some("Fixture permission basis.".to_string()),
        takedown_contact: Some(format!("https://{host}/contact")),
        excluded_content: vec!["cart_checkout_account".to_string()],
        cover_cache_policy: Some("cache_allowed".to_string()),
        rate_limit: Some(RateLimit {
            min_delay_ms: Some(0),
            max_bytes: Some(10 * 1024 * 1024),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn squarespace_manifest(
    provider: &str,
    name: &str,
    endpoint: &str,
    cover_source: Option<&str>,
) -> ProviderManifest {
    let mut manifest = base(provider, name, "api", "fixture.example");
    manifest.source_urls = vec![endpoint.to_string()];
    manifest.api = Some(ApiConfig {
        api_type: Some("squarespace".to_string()),
        endpoint: Some(endpoint.to_string()),
        ..Default::default()
    });
    manifest.cover_source = cover_source.map(|endpoint| CoverSource {
        endpoint: Some(endpoint.to_string()),
        match_on: Some("title".to_string()),
        ..Default::default()
    });
    manifest
}

fn run(
    adapter: &dyn ProviderAdapter,
    manifest: &ProviderManifest,
    fetcher: &RouteFetcher,
    pacer: &RecordingPacer,
    max_pages: u32,
) -> Result<hiraeth_fetch::adapters::FetchOutcome, AdapterError> {
    let runtime = AdapterRuntime::new(fetcher, pacer).with_max_pages(max_pages);
    adapter.fetch(manifest, &runtime)
}

fn titles(records: &[FetchedRecord]) -> Vec<&str> {
    records
        .iter()
        .map(|record| record.work.title.as_str())
        .collect()
}

#[test]
fn squarespace_charco_filters_and_uses_listing_covers() {
    let fetcher = RouteFetcher::new([
        (
            "https://fixture.example/bookstore?format=json",
            "application/json",
            fixture("squarespace_charco.json"),
        ),
        (
            "https://fixture.example/bookstore",
            "text/html",
            fixture("squarespace_charco_listing.html"),
        ),
    ]);
    let manifest = squarespace_manifest(
        "charco_press_official_store",
        "Charco Press",
        "https://fixture.example/bookstore",
        None,
    );
    let pacer = RecordingPacer::new();
    let outcome =
        run(&squarespace::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("squarespace");

    assert_eq!(
        titles(&outcome.records),
        vec!["Cathedrals", "Cathedrals", "Placeholder Cover Book"]
    );
    let print = &outcome.records[0];
    assert_eq!(print.publisher, "Charco Press");
    assert_eq!(
        print.source_uri,
        "https://fixture.example/bookstore/cathedrals"
    );
    assert_eq!(print.edition.isbn_13.as_deref(), Some("9781917260282"));
    assert_eq!(print.edition.format.as_deref(), Some("paperback"));
    assert_eq!(
        print.cover.source_url,
        "https://images.squarespace-cdn.com/content/v1/583cb891/cathedrals.jpg"
    );
    assert_eq!(
        print.description.as_deref(),
        Some("Claudia Piñeiro Translated by Frances Riddle")
    );
    assert_eq!(print.contributors[0].name, "Claudia Piñeiro");

    let ebook = &outcome.records[1];
    assert_eq!(ebook.edition.format.as_deref(), Some("ebook"));
    assert_eq!(
        ebook.cover.source_url,
        "https://images.squarespace-cdn.com/content/v1/583cb891/cathedrals-ebook.png"
    );

    let placeholder = &outcome.records[2];
    assert!(placeholder.cover.source_url.is_empty());
    assert_eq!(
        placeholder.no_cover_reason.as_deref(),
        Some("no usable cover image URL present in source record")
    );
    assert!(pacer.sleeps().is_empty());
}

#[test]
fn squarespace_mcnally_custom_content_and_assets() {
    let fetcher = RouteFetcher::new([
        (
            "https://fixture.example/books?format=json",
            "application/json",
            fixture("squarespace_mcnally.json"),
        ),
        ("https://fixture.example/books", "text/html", String::new()),
    ]);
    let manifest = squarespace_manifest(
        "mcnally_editions_official_site",
        "McNally Editions",
        "https://fixture.example/books",
        None,
    );
    let pacer = RecordingPacer::new();
    let outcome =
        run(&squarespace::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("squarespace");

    assert_eq!(outcome.records.len(), 1);
    let record = &outcome.records[0];
    assert_eq!(record.work.title, "A McNally Fixture");
    assert_eq!(record.edition.format.as_deref(), Some("hardcover"));
    assert_eq!(record.edition.isbn_13.as_deref(), Some("9781946022806"));
    assert_eq!(record.edition.published_on.as_deref(), Some("2024-05-01"));
    assert_eq!(record.contributors[0].name, "Alice Author");
    assert_eq!(record.work.subjects, vec!["Fiction"]);
    assert_eq!(
        record.cover.source_url,
        "https://images.squarespace-cdn.com/content/v1/mcnally/fixture.jpg"
    );
}

#[test]
fn squarespace_tilted_uses_print_cover_source_and_groups_work_titles() {
    let fetcher = RouteFetcher::new([
        (
            "https://fixture.example/shop?format=json",
            "application/json",
            fixture("squarespace_tilted.json"),
        ),
        (
            "https://fixture.example/shop",
            "text/html",
            fixture("squarespace_tilted_listing.html"),
        ),
        (
            "https://fixture.example/shop?category=print&format=json",
            "application/json",
            fixture("squarespace_tilted_print.json"),
        ),
        (
            "https://fixture.example/shop?category=print",
            "text/html",
            fixture("squarespace_tilted_print_listing.html"),
        ),
    ]);
    let mut manifest = squarespace_manifest(
        "tilted_axis_press_official_site",
        "Tilted Axis Press",
        "https://fixture.example/shop",
        Some("https://fixture.example/shop?category=print"),
    );
    manifest.rate_limit = Some(RateLimit {
        min_delay_ms: Some(500),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let outcome =
        run(&squarespace::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("squarespace");

    assert_eq!(titles(&outcome.records), vec!["Cathedrals", "Cathedrals"]);
    let print = &outcome.records[0];
    let ebook = &outcome.records[1];
    assert_eq!(print.edition.format.as_deref(), Some("paperback"));
    assert_eq!(ebook.edition.format.as_deref(), Some("ebook"));
    assert_eq!(
        print.cover.source_url,
        "https://images.example.com/cathedrals-print-listing.png"
    );
    assert_eq!(
        print.cover.attribution_url,
        "https://fixture.example/bookstore/cathedrals-paperback"
    );
    assert_eq!(
        print.field_sources["cover"].source_uri,
        "https://fixture.example/bookstore/cathedrals-paperback"
    );
    assert_eq!(
        ebook.cover.source_url,
        "https://images.example.com/cathedrals-ebook-listing.png"
    );
    assert_eq!(
        pacer.sleeps(),
        vec![Duration::from_millis(500); 3],
        "three sequential requests after the catalog JSON"
    );
}

#[test]
fn squarespace_strips_unicode_edition_separators_safely() {
    let fetcher = RouteFetcher::new([
        (
            "https://fixture.example/books?format=json",
            "application/json",
            r#"{"items":[{"id":"unicode","title":"Café – eBook","fullUrl":"/books/cafe","customContent":{"author":"Café Author"},"categories":["Digital"]}]}"#.to_string(),
        ),
        (
            "https://fixture.example/books",
            "text/html",
            String::new(),
        ),
    ]);
    let manifest = squarespace_manifest(
        "fixture_unicode",
        "Fixture Press",
        "https://fixture.example/books",
        None,
    );
    let pacer = RecordingPacer::new();
    let outcome =
        run(&squarespace::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("squarespace");

    assert_eq!(outcome.records.len(), 1);
    assert_eq!(outcome.records[0].work.title, "Café");
}

#[test]
fn squarespace_accepts_shopify_products_redirect_shape() {
    let fetcher = RouteFetcher::new([(
        "https://fixture.example/bookstore?format=json",
        "application/json",
        fixture("squarespace_shopify_products.json"),
    )]);
    let manifest = squarespace_manifest(
        "charco_press_official_store",
        "Charco Press",
        "https://fixture.example/bookstore",
        None,
    );
    let pacer = RecordingPacer::new();
    let outcome =
        run(&squarespace::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("squarespace");

    assert_eq!(outcome.records.len(), 1);
    let record = &outcome.records[0];
    assert_eq!(record.work.title, "Charco Shopify Fixture");
    assert_eq!(
        record.source_uri,
        "https://fixture.example/products/charco-shopify-fixture"
    );
    assert_eq!(record.edition.isbn_13.as_deref(), Some("9781917260282"));
    assert_eq!(record.contributors[0].name, "Jane Doe");
    assert_eq!(
        outcome.snapshots.len(),
        1,
        "no extra listing request for the fallback"
    );
}

#[test]
fn squarespace_unnamed_supports_flat_items() {
    let fetcher = RouteFetcher::new([
        (
            "https://fixture.example/all-books?format=json",
            "application/json",
            fixture("squarespace_unnamed.json"),
        ),
        (
            "https://fixture.example/all-books",
            "text/html",
            String::new(),
        ),
    ]);
    let manifest = squarespace_manifest(
        "unnamed_press_official_site",
        "Unnamed Press",
        "https://fixture.example/all-books",
        None,
    );
    let pacer = RecordingPacer::new();
    let outcome =
        run(&squarespace::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("squarespace");

    assert_eq!(outcome.records.len(), 1);
    let record = &outcome.records[0];
    assert_eq!(record.work.title, "Flat Unnamed");
    assert_eq!(
        record.source_uri,
        "https://fixture.example/all-books/unnamed-flat"
    );
    assert_eq!(record.contributors[0].name, "Flat Author");
    assert_eq!(record.edition.isbn_13.as_deref(), Some("9781737531616"));
    assert_eq!(
        record.cover.source_url,
        "https://images.squarespace-cdn.com/content/v1/unnamed/flat.png"
    );
}

static SCRIPT_COUNTER: AtomicU64 = AtomicU64::new(0);

struct FakeObscura {
    dir: PathBuf,
    path: PathBuf,
}

impl FakeObscura {
    fn deep_vellum(listing: &str, detail: &str) -> Self {
        let sequence = SCRIPT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hiraeth-parity-obscura-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fake obscura dir");
        fs::write(dir.join("listing.html"), listing).expect("listing");
        fs::write(dir.join("detail.html"), detail).expect("detail");
        let path = dir.join("obscura");
        let script = format!(
            "#!/bin/sh\ncase \"$2\" in\n  *products/*) cat '{}' ;;\n  *) cat '{}' ;;\nesac\n",
            dir.join("detail.html").display(),
            dir.join("listing.html").display()
        );
        fs::write(&path, script).expect("script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod");
        Self { dir, path }
    }

    fn routing(listing: &str, early: &str, ackermann: &str) -> Self {
        let sequence = SCRIPT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hiraeth-parity-obscura-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fake obscura dir");
        fs::write(dir.join("listing.html"), listing).expect("listing");
        fs::write(dir.join("early.html"), early).expect("early");
        fs::write(dir.join("ackermann.html"), ackermann).expect("ackermann");
        let path = dir.join("obscura");
        let script = format!(
            "#!/bin/sh\ncase \"$2\" in\n  *ackermann*) cat '{}' ;;\n  *product/*) cat '{}' ;;\n  *) cat '{}' ;;\nesac\n",
            dir.join("ackermann.html").display(),
            dir.join("early.html").display(),
            dir.join("listing.html").display()
        );
        fs::write(&path, script).expect("script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod");
        Self { dir, path }
    }
}

impl Drop for FakeObscura {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn astra_house_scrape_returns_typed_records() {
    let fake = FakeObscura::routing(
        &fixture("astra_house_imprint.html"),
        &fixture("astra_house_detail.html"),
        &fixture("astra_house_detail_ackermann.html"),
    );
    let mut manifest = base(
        "astra_house_official_store",
        "Astra House",
        "scrape",
        "astrapublishinghouse.com",
    );
    manifest.rate_limit = Some(RateLimit {
        min_delay_ms: Some(50),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });
    manifest.spider = Some(SpiderConfig {
        module: Some("astra_house".to_string()),
        start_urls: vec!["https://astrapublishinghouse.com/imprints/astra-house/".to_string()],
        use_stealthy_fetcher: Some(true),
        selectors: BTreeMap::new(),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let http = RouteFetcher::new([]);
    let runtime = AdapterRuntime::new(&http, &pacer);
    let outcome = scrape_manifest(
        &manifest,
        &ObscuraClient::new(fake.path.clone()),
        Duration::from_secs(5),
        &runtime,
    )
    .expect("astra scrape");

    assert_eq!(outcome.records.len(), 2);
    let early = outcome
        .records
        .iter()
        .find(|record| record.work.title == "Early Sobrieties")
        .expect("early");
    assert_eq!(early.edition.isbn_13.as_deref(), Some("9781662602245"));
    assert_eq!(early.edition.format.as_deref(), Some("paperback"));
    assert_eq!(early.contributors[0].name, "Michael Deagler");
    assert_eq!(
        early.cover.source_url,
        "https://images.penguinrandomhouse.com/cover/700jpg/9781662602245"
    );
    assert!(early.description.as_deref().is_some());

    let ackermann = outcome
        .records
        .iter()
        .find(|record| record.work.title == "Ackermann")
        .expect("ackermann");
    assert_eq!(ackermann.edition.isbn_13.as_deref(), Some("9781662603754"));
    assert_eq!(ackermann.contributors[0].name, "Dymphna Cusack");
    assert_eq!(outcome.snapshots.len(), 3);
    assert_eq!(pacer.sleeps(), vec![Duration::from_millis(50); 2]);
}

#[test]
fn deep_vellum_scrape_follows_cards_and_details() {
    let fake = FakeObscura::deep_vellum(
        &fixture("deep_vellum_catalog.html"),
        &fixture("deep_vellum_detail.html"),
    );
    let mut manifest = base(
        "deep_vellum_official_store",
        "Deep Vellum",
        "scrape",
        "store.deepvellum.org",
    );
    manifest.api = Some(ApiConfig {
        api_type: Some("shopify".to_string()),
        endpoint: Some("https://store.deepvellum.org".to_string()),
        allowed_vendors: vec!["Deep Vellum".to_string()],
        ..Default::default()
    });
    manifest.spider = Some(SpiderConfig {
        module: Some("deep_vellum".to_string()),
        start_urls: vec!["https://store.deepvellum.org/collections/all".to_string()],
        selectors: BTreeMap::from([
            ("item".to_string(), json!(".sparq-result-inner")),
            ("title".to_string(), json!(".sparq-item-title::text")),
            ("publisher".to_string(), json!(".vendor-title::text")),
            (
                "cover".to_string(),
                json!(".sq-product-image img.item-image::attr(data-src)"),
            ),
        ]),
        ..Default::default()
    });
    manifest.rate_limit = Some(RateLimit {
        min_delay_ms: Some(10),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let http = RouteFetcher::new([]);
    let runtime = AdapterRuntime::new(&http, &pacer);
    let outcome = scrape_manifest(
        &manifest,
        &ObscuraClient::new(fake.path.clone()),
        Duration::from_secs(5),
        &runtime,
    )
    .expect("deep vellum scrape");

    assert_eq!(outcome.records.len(), 1);
    let record = &outcome.records[0];
    assert_eq!(record.work.title, "Rilke Shake");
    assert_eq!(record.edition.isbn_13.as_deref(), Some("9781939419545"));
    assert_eq!(record.contributors.len(), 2);
    assert_eq!(
        record.source_uri,
        "https://store.deepvellum.org/products/rilke-shake"
    );
    assert_eq!(outcome.snapshots.len(), 2);
    assert_eq!(pacer.sleeps(), vec![Duration::from_millis(10)]);
}

#[test]
fn deep_vellum_scrape_parses_embedded_shopify_events() {
    let events = json!([[
        "collection_viewed",
        {
            "collection": {
                "productVariants": [{
                    "product": {
                        "title": "Rilke Shake",
                        "vendor": "Deep Vellum",
                        "type": "books",
                        "url": "/products/rilke-shake"
                    },
                    "image": { "src": "https://cdn.shopify.com/deep-vellum/rilke-card.jpg" }
                }]
            }
        }
    ]]);
    let escaped =
        serde_json::to_string(&serde_json::to_string(&events).expect("events")).expect("escaped");
    let listing = format!("<html><script>{{\"events\":{escaped}}}</script></html>");
    let fake = FakeObscura::deep_vellum(&listing, &fixture("deep_vellum_detail.html"));
    let mut manifest = base(
        "deep_vellum_official_store",
        "Deep Vellum",
        "scrape",
        "store.deepvellum.org",
    );
    manifest.api = Some(ApiConfig {
        api_type: Some("shopify".to_string()),
        endpoint: Some("https://store.deepvellum.org".to_string()),
        allowed_vendors: vec!["Deep Vellum".to_string()],
        ..Default::default()
    });
    manifest.spider = Some(SpiderConfig {
        module: Some("deep_vellum".to_string()),
        start_urls: vec!["https://store.deepvellum.org/collections/all".to_string()],
        selectors: BTreeMap::new(),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let http = RouteFetcher::new([]);
    let runtime = AdapterRuntime::new(&http, &pacer);
    let outcome = scrape_manifest(
        &manifest,
        &ObscuraClient::new(fake.path.clone()),
        Duration::from_secs(5),
        &runtime,
    )
    .expect("deep vellum events scrape");

    assert_eq!(outcome.records.len(), 1);
    assert_eq!(outcome.records[0].work.title, "Rilke Shake");
    assert_eq!(
        outcome.records[0].edition.isbn_13.as_deref(),
        Some("9781939419545")
    );
}

fn deep_vellum_product(index: usize, with_byline: bool) -> serde_json::Value {
    let body = if with_byline {
        "<p><strong>By Jane Doe</strong><br><strong>Translated by Ana Silva</strong></p>\
         <p>Publication Date: March 24, 2015</p><p>Paperback: 9781939419545</p>"
            .to_string()
    } else {
        "<p>A book without a byline.</p>".to_string()
    };
    json!({
        "id": index,
        "handle": format!("deep-vellum-book-{index}"),
        "title": format!("Deep Vellum Book {index}"),
        "vendor": "Deep Vellum",
        "product_type": "Books",
        "body_html": body,
        "published_at": "2015-03-24T00:00:00-05:00",
        "tags": if with_byline { json!([]) } else { json!(["author-jane-doe"]) },
        "variants": [{"id": index + 1_000_000, "title": "Paperback", "sku": ""}],
        "images": if index == 0 {
            json!([{"src": "https://cdn.shopify.com/deep-vellum/cover.jpg"}])
        } else {
            json!([])
        }
    })
}

#[test]
fn deep_vellum_products_json_paginates_and_falls_back_for_contributors() {
    let page_one = json!({
        "products": (0..250).map(|index| deep_vellum_product(index, index % 2 == 0)).collect::<Vec<_>>()
    })
    .to_string();
    let page_two = json!({
        "products": (250..352).map(|index| deep_vellum_product(index, false)).collect::<Vec<_>>()
    })
    .to_string();
    let fetcher = RouteFetcher::new([
        (
            "https://store.deepvellum.org/collections/all/products.json?limit=250&page=1",
            "application/json",
            page_one,
        ),
        (
            "https://store.deepvellum.org/collections/all/products.json?limit=250&page=2",
            "application/json",
            page_two,
        ),
    ]);
    let mut manifest = base(
        "deep_vellum_official_store",
        "Deep Vellum",
        "scrape",
        "store.deepvellum.org",
    );
    manifest.api = Some(ApiConfig {
        api_type: Some("shopify".to_string()),
        endpoint: Some("https://store.deepvellum.org".to_string()),
        allowed_vendors: vec!["Deep Vellum".to_string()],
        ..Default::default()
    });
    manifest.spider = Some(SpiderConfig {
        module: Some("deep_vellum".to_string()),
        start_urls: vec!["https://store.deepvellum.org/collections/all".to_string()],
        selectors: BTreeMap::new(),
        ..Default::default()
    });
    manifest.rate_limit = Some(RateLimit {
        min_delay_ms: Some(10),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let runtime = AdapterRuntime::new(&fetcher, &pacer);
    let outcome = scrape_manifest(
        &manifest,
        &ObscuraClient::new("/nonexistent/obscura"),
        Duration::from_secs(5),
        &runtime,
    )
    .expect("products json scrape");

    assert_eq!(outcome.records.len(), 352);
    assert_eq!(outcome.snapshots.len(), 2);
    assert_eq!(pacer.sleeps(), vec![Duration::from_millis(10)]);
    assert_eq!(
        outcome.records[0].source_uri,
        "https://store.deepvellum.org/products/deep-vellum-book-0"
    );
    assert_eq!(
        outcome.records[0].edition.isbn_13.as_deref(),
        Some("9781939419545")
    );
    assert_eq!(outcome.records[0].contributors.len(), 2);
    assert_eq!(outcome.records[1].contributors[0].name, "Jane Doe");
    assert_eq!(outcome.records[1].contributors[0].role, "author");
}

#[test]
fn deep_vellum_detail_parser_matches_sidecar_fields() {
    let mut manifest = base(
        "deep_vellum_official_store",
        "Deep Vellum",
        "scrape",
        "store.deepvellum.org",
    );
    manifest.spider = Some(SpiderConfig {
        module: Some("deep_vellum".to_string()),
        start_urls: vec!["https://store.deepvellum.org/collections/all".to_string()],
        ..Default::default()
    });
    let detail: DetailRecord = spiders::parse_detail_for_manifest(
        &manifest,
        "https://store.deepvellum.org/products/rilke-shake",
        &fixture("deep_vellum_detail.html"),
    );

    assert_eq!(detail.title.as_deref(), Some("Rilke Shake"));
    assert_eq!(detail.contributors.len(), 2);
    assert_eq!(detail.contributors[0].name, "Angélica Freitas");
    assert_eq!(detail.contributors[0].role, "author");
    assert_eq!(detail.contributors[1].name, "Hilary Kaplan");
    assert_eq!(detail.contributors[1].role, "translator");
    assert_eq!(detail.isbn_13.as_deref(), Some("9781939419545"));
    assert_eq!(detail.published_on.as_deref(), Some("2015-03-24"));
    assert_eq!(
        detail.cover_url.as_deref(),
        Some("https://cdn.shopify.com/deep-vellum/rilke-detail.jpg")
    );
    assert!(
        detail.description.as_deref().is_some_and(
            |description| description.contains("script-like text treated as inert copy")
        )
    );
}

#[test]
fn two_lines_detail_parser_matches_sidecar_fields() {
    let manifest = base(
        "two_lines_press_official_store",
        "Two Lines Press",
        "api",
        "www.twolinespress.com",
    );
    let detail = spiders::parse_detail_for_manifest(
        &manifest,
        "https://www.twolinespress.com/shop/books/lion-cross-point/",
        &fixture("two_lines_detail.html"),
    );

    assert_eq!(detail.title.as_deref(), Some("Lion Cross Point"));
    assert_eq!(detail.contributors.len(), 1);
    assert_eq!(detail.contributors[0].name, "Angus Turvill");
    assert_eq!(detail.contributors[0].role, "translator");
    assert_eq!(detail.isbn_13.as_deref(), Some("9781931883702"));
    assert_eq!(detail.published_on.as_deref(), Some("2018-03-13"));
    assert_eq!(
        detail.cover_url.as_deref(),
        Some("https://www.twolinespress.com/wp-content/uploads/2018/03/lion-cross-point.jpg")
    );
    assert!(
        detail
            .description
            .as_deref()
            .is_some_and(|description| description.contains("haunting coming-of-age"))
    );
}

#[derive(Default)]
struct SlowDetailFetcher {
    posts: String,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl HttpFetcher for SlowDetailFetcher {
    fn get(&self, url: &str, _expected: ExpectedContent) -> Result<FetchResponse, FetchError> {
        let body = if url.contains("/wp-json/wp/v2/book") {
            self.posts.clone()
        } else if url.contains("/book/") {
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(current, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            self.active.fetch_sub(1, Ordering::SeqCst);
            "<html><body><h2>Detail Author</h2><p>Pages 123</p></body></html>".to_string()
        } else {
            return Err(FetchError::HttpStatus(404));
        };
        Ok(FetchResponse {
            request_id: "concurrency".to_string(),
            status: 200,
            final_url: Url::parse(url).expect("url"),
            content_type: Some(if url.contains("/book/") {
                "text/html".to_string()
            } else {
                "application/json".to_string()
            }),
            body: body.into_bytes(),
            redirects: 0,
        })
    }
}

#[test]
fn wordpress_detail_enrichment_is_bounded_parallel_and_reports_pending() {
    let posts = json!(
        (0..4)
            .map(|index| json!({
                "id": index,
                "link": format!("https://fixture.example/book/book-{index}/"),
                "date": "2024-01-01T00:00:00",
                "title": {"rendered": format!("Book {index}")},
                "content": {"rendered": "<p>Description.</p>"},
                "featured_media": 0
            }))
            .collect::<Vec<_>>()
    )
    .to_string();
    let fetcher = SlowDetailFetcher {
        posts,
        ..Default::default()
    };
    let mut manifest = base(
        "pushkin_press_us_official_store",
        "Pushkin Press US",
        "api",
        "fixture.example",
    );
    manifest.api = Some(ApiConfig {
        api_type: Some("wordpress".to_string()),
        endpoint: Some("https://fixture.example".to_string()),
        post_type: Some("book".to_string()),
        fetch_detail_pages: Some(true),
        detail_path_prefixes: vec!["/book/".to_string()],
        ..Default::default()
    });
    manifest.rate_limit = Some(RateLimit {
        max_concurrency: Some(2),
        min_delay_ms: Some(0),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let runtime = AdapterRuntime::new(&fetcher, &pacer).with_detail_limit(2);
    let outcome = wordpress::ADAPTER
        .fetch(&manifest, &runtime)
        .expect("wordpress concurrent details");

    assert_eq!(outcome.records.len(), 4);
    assert_eq!(outcome.pending_details, 2);
    assert_eq!(fetcher.max_active.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.records[0].edition.page_count, Some(123));
    assert_eq!(outcome.records[0].contributors[0].name, "Detail Author");
    assert!(outcome.records[2].contributors.is_empty());
}

#[test]
fn wordpress_detail_enrichment_merges_contributors_and_page_count() {
    let fetcher = RouteFetcher::new([
        (
            "https://us.pushkinpress.com/wp-json/wp/v2/imprint?per_page=100",
            "application/json",
            r#"[{"id":7,"slug":"pushkin-press","name":"Pushkin Press"}]"#.to_string(),
        ),
        (
            "https://us.pushkinpress.com/wp-json/wp/v2/book?per_page=100&page=1&_embed=1",
            "application/json",
            fixture("wordpress_posts_pushkin.json"),
        ),
        (
            "https://us.pushkinpress.com/book/the-gate/",
            "text/html",
            fixture("wordpress_detail_pushkin.html"),
        ),
    ]);
    let mut manifest = base(
        "pushkin_press_us_official_store",
        "Pushkin Press US",
        "api",
        "us.pushkinpress.com",
    );
    manifest.source_urls = vec!["https://us.pushkinpress.com/".to_string()];
    manifest.api = Some(ApiConfig {
        api_type: Some("wordpress".to_string()),
        endpoint: Some("https://us.pushkinpress.com".to_string()),
        post_type: Some("book".to_string()),
        taxonomy: Some("imprint".to_string()),
        include_imprints: vec!["pushkin-press".to_string()],
        fetch_detail_pages: Some(true),
        detail_path_prefixes: vec!["/book/".to_string()],
        ..Default::default()
    });
    manifest.rate_limit = Some(RateLimit {
        min_delay_ms: Some(40),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });
    let pacer = RecordingPacer::new();
    let outcome = run(&wordpress::ADAPTER, &manifest, &fetcher, &pacer, 100).expect("wordpress");

    assert_eq!(outcome.records.len(), 1);
    let record = &outcome.records[0];
    assert_eq!(record.work.title, "The Gate");
    assert_eq!(record.publisher, "Pushkin Press US");
    assert_eq!(record.imprint.as_deref(), Some("Pushkin Press"));
    assert_eq!(record.work.subjects, vec!["Pushkin Press"]);
    assert_eq!(record.edition.isbn_13.as_deref(), Some("9781805332510"));
    assert_eq!(record.edition.published_on.as_deref(), Some("2026-10-13"));
    assert_eq!(record.edition.format.as_deref(), Some("paperback"));
    assert_eq!(record.edition.page_count, Some(224));
    assert_eq!(record.contributors.len(), 2);
    assert_eq!(record.contributors[0].name, "Natsume Soseki");
    assert_eq!(record.contributors[1].name, "Francis Mathy");
    assert_eq!(record.contributors[1].role, "translator");
    assert_eq!(
        record.description.as_deref(),
        Some("Humble clerk Sosuke lives at the bottom of a cliff.")
    );
    assert_eq!(pacer.sleeps(), vec![Duration::from_millis(40)]);
}

fn shopify_page(start: usize, count: usize) -> String {
    let products = (start..start + count)
        .map(|index| {
            json!({
                "id": index,
                "handle": format!("fixture-book-{index}"),
                "title": format!("Fixture Book {index}"),
                "vendor": "Fixture Press",
                "product_type": "Book",
                "tags": ["author-jane-doe"],
                "variants": [{"id": index + 1_000_000, "title": "Paperback", "sku": ""}],
                "images": []
            })
        })
        .collect::<Vec<_>>();
    json!({ "products": products }).to_string()
}

struct PaginatedShopify {
    page_one: String,
    page_two: String,
}

impl HttpFetcher for PaginatedShopify {
    fn get(&self, url: &str, _expected: ExpectedContent) -> Result<FetchResponse, FetchError> {
        let body = if url.contains("page=1") {
            self.page_one.clone()
        } else {
            self.page_two.clone()
        };
        Ok(FetchResponse {
            request_id: "pagination".to_string(),
            status: 200,
            final_url: Url::parse(url).expect("url"),
            content_type: Some("application/json".to_string()),
            body: body.into_bytes(),
            redirects: 0,
        })
    }
}

#[test]
fn shopify_pagination_paces_and_enforces_the_page_cap() {
    let fetcher = PaginatedShopify {
        page_one: shopify_page(0, 250),
        page_two: shopify_page(250, 1),
    };
    let mut manifest = base("fixture_shopify", "Fixture Press", "api", "fixture.example");
    manifest.api = Some(ApiConfig {
        api_type: Some("shopify".to_string()),
        endpoint: Some("https://fixture.example".to_string()),
        ..Default::default()
    });
    manifest.rate_limit = Some(RateLimit {
        min_delay_ms: Some(250),
        max_bytes: Some(10 * 1024 * 1024),
        ..Default::default()
    });

    let pacer = RecordingPacer::new();
    let runtime = AdapterRuntime::new(&fetcher, &pacer);
    let outcome = shopify::ADAPTER
        .fetch(&manifest, &runtime)
        .expect("pagination");
    assert_eq!(outcome.records.len(), 251);
    assert_eq!(pacer.sleeps(), vec![Duration::from_millis(250)]);

    let pacer = RecordingPacer::new();
    let runtime = AdapterRuntime::new(&fetcher, &pacer).with_max_pages(1);
    let error = shopify::ADAPTER
        .fetch(&manifest, &runtime)
        .expect_err("page cap");
    assert!(matches!(error, AdapterError::Schema(_)));
    assert!(pacer.sleeps().is_empty());
}

#[test]
fn effective_body_caps_report_clamping() {
    let mut manifest = base("fixture", "Fixture", "api", "fixture.example");
    manifest.rate_limit = Some(RateLimit {
        max_bytes: Some(50 * 1024 * 1024),
        ..Default::default()
    });
    let cap = manifest.body_cap();
    assert_eq!(cap.declared, 50 * 1024 * 1024);
    assert_eq!(cap.effective, 10 * 1024 * 1024);
    assert!(cap.clamped());

    manifest.rate_limit = Some(RateLimit {
        max_bytes: Some(8 * 1024 * 1024),
        ..Default::default()
    });
    let cap = manifest.body_cap();
    assert_eq!(cap.declared, 8 * 1024 * 1024);
    assert_eq!(cap.effective, 8 * 1024 * 1024);
    assert!(!cap.clamped());
}
