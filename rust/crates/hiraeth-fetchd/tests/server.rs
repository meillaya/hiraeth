//! Handler tests for the fetch service: authentication, typed errors, the
//! signed happy path against a local mock origin, and Obscura-backed endpoints
//! using a fake executable. No external network.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use hiraeth_fetch::hmac::{SIGNATURE_HEADER, TIMESTAMP_HEADER, sign, unix_now};
use hiraeth_fetch::manifest::{
    ApiConfig, ManifestRegistry, ProviderManifest, RateLimit, SpiderConfig,
};
use hiraeth_fetch::obscura::ObscuraClient;
use hiraeth_fetchd::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const SECRET: &str = "server-test-secret";

fn fetch_fixture(name: &str) -> String {
    fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../hiraeth-fetch/tests/fixtures")
            .join(name),
    )
    .expect("fixture")
}

fn base_manifest(provider: &str, host: &str) -> ProviderManifest {
    ProviderManifest {
        provider: provider.to_string(),
        name: Some("Fixture Press".to_string()),
        source_mode: Some("api".to_string()),
        source_urls: vec![format!("https://{host}/")],
        source_hosts: vec![host.to_string()],
        cover_hosts: vec![host.to_string()],
        permission_basis: Some("Fixture permission basis.".to_string()),
        takedown_contact: Some(format!("https://{host}/contact")),
        excluded_content: vec!["cart_checkout_account".to_string()],
        cover_cache_policy: Some("cache_allowed".to_string()),
        rate_limit: Some(RateLimit {
            max_bytes: Some(10 * 1024 * 1024),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn shopify_manifest(endpoint: &str) -> ProviderManifest {
    let mut manifest = base_manifest("fixture_shopify", "127.0.0.1");
    manifest.source_urls = vec![endpoint.to_string()];
    manifest.api = Some(ApiConfig {
        api_type: Some("shopify".to_string()),
        endpoint: Some(endpoint.to_string()),
        ..Default::default()
    });
    manifest
}

fn scrape_manifest() -> ProviderManifest {
    let mut manifest = base_manifest("fixture_scrape", "fixture.example");
    manifest.source_mode = Some("scrape".to_string());
    manifest.api = None;
    let mut selectors = BTreeMap::new();
    selectors.insert("item".to_string(), json!(".row"));
    selectors.insert("title".to_string(), json!(".title::text"));
    selectors.insert("publisher".to_string(), json!(".vendor::text"));
    selectors.insert("cover".to_string(), json!(".cover::attr(src)"));
    manifest.spider = Some(SpiderConfig {
        module: Some("fixture".to_string()),
        start_urls: vec!["https://fixture.example/books".to_string()],
        use_stealthy_fetcher: Some(true),
        selectors,
        ..Default::default()
    });
    manifest
}

fn detail_manifest() -> ProviderManifest {
    base_manifest("fixture_press", "fixture.example")
}

struct MockUpstream {
    endpoint: String,
    request: Arc<Mutex<String>>,
}

impl MockUpstream {
    fn shopify() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock origin");
        let addr: SocketAddr = listener.local_addr().expect("mock address");
        let request = Arc::new(Mutex::new(String::new()));
        let captured = Arc::clone(&request);
        let body = fetch_fixture("shopify_products.json");

        thread::spawn(move || {
            let Ok((mut stream, _peer)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 16 * 1024];
            let read = stream.read(&mut buffer).unwrap_or(0);
            *captured.lock().expect("capture lock") =
                String::from_utf8_lossy(&buffer[..read]).into_owned();

            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        Self {
            endpoint: format!("http://{addr}"),
            request,
        }
    }
}

static SCRIPT_COUNTER: AtomicU64 = AtomicU64::new(0);
static OBSCURA_TEST_LOCK: Mutex<()> = Mutex::new(());

struct FakeObscura {
    dir: PathBuf,
    path: PathBuf,
}

impl FakeObscura {
    fn with_html(html: &str) -> Self {
        let sequence = SCRIPT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hiraeth-fetchd-obscura-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fake obscura dir");
        let output = dir.join("output.html");
        fs::write(&output, html).expect("fake obscura output");
        let path = dir.join("obscura");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\ncat '{}'\n",
            output.display()
        );
        fs::write(&path, script).expect("fake obscura script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod");
        Self { dir, path }
    }

    fn routing(listing: &str, early: &str, ackermann: &str) -> Self {
        let sequence = SCRIPT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hiraeth-fetchd-obscura-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fake obscura dir");
        for (name, body) in [
            ("listing.html", listing),
            ("early.html", early),
            ("ackermann.html", ackermann),
        ] {
            fs::write(dir.join(name), body).expect("fake obscura output");
        }
        let path = dir.join("obscura");
        let script = format!(
            "#!/bin/sh\ncase \"$2\" in\n  *ackermann*) cat '{}' ;;\n  *product/*) cat '{}' ;;\n  *) cat '{}' ;;\nesac\n",
            dir.join("ackermann.html").display(),
            dir.join("early.html").display(),
            dir.join("listing.html").display()
        );
        fs::write(&path, script).expect("fake obscura script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod");
        Self { dir, path }
    }

    fn client(&self) -> ObscuraClient {
        ObscuraClient::new(self.path.clone())
    }
}

impl Drop for FakeObscura {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn state(manifests: Vec<ProviderManifest>, token: Option<&str>) -> AppState {
    AppState::for_tests(
        ManifestRegistry::for_tests(manifests),
        token.map(str::to_string),
        true,
    )
}

fn signed_request(uri: &str, body: &str) -> Request<Body> {
    let timestamp = unix_now().to_string();
    let signature = sign(SECRET, &timestamp, body.as_bytes());
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header(TIMESTAMP_HEADER, timestamp)
        .header(SIGNATURE_HEADER, signature)
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn unsigned_request(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request")
}

async fn call(app: axum::Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn error_code(body: &Value) -> &str {
    body.get("detail")
        .and_then(|detail| detail.get("code"))
        .and_then(Value::as_str)
        .expect("typed error code")
}

#[tokio::test]
async fn health_and_ready_are_unsigned_and_report_state() {
    let app = router(state(
        vec![shopify_manifest("http://127.0.0.1:9")],
        Some(SECRET),
    ));

    let (status, _, body) = call(
        app.clone(),
        Request::builder()
            .uri("/health")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["manifests"], 1);

    let (status, _, body) = call(
        app,
        Request::builder()
            .uri("/ready")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ready");
    assert_eq!(body["checks"]["auth"], "ok");
}

#[tokio::test]
async fn ready_is_unavailable_without_a_token() {
    let app = router(state(vec![shopify_manifest("http://127.0.0.1:9")], None));
    let (status, _, body) = call(
        app,
        Request::builder()
            .uri("/ready")
            .body(Body::empty())
            .expect("request"),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "unready");
    assert_eq!(body["checks"]["auth"], "missing_token");
}

#[tokio::test]
async fn missing_signature_is_401() {
    let app = router(state(
        vec![shopify_manifest("http://127.0.0.1:9")],
        Some(SECRET),
    ));
    let (status, _, body) = call(
        app,
        unsigned_request("/fetch", r#"{"provider":"fixture_shopify"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&body), "unauthorized");
}

#[tokio::test]
async fn invalid_signature_and_stale_timestamp_are_401() {
    let app = router(state(
        vec![shopify_manifest("http://127.0.0.1:9")],
        Some(SECRET),
    ));

    let mut bad = signed_request("/fetch", r#"{"provider":"fixture_shopify"}"#);
    bad.headers_mut()
        .insert(SIGNATURE_HEADER, "00".repeat(32).parse().expect("header"));
    let (status, _, body) = call(app.clone(), bad).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&body), "unauthorized");

    let stale_timestamp = (unix_now() - 301).to_string();
    let stale_signature = sign(
        SECRET,
        &stale_timestamp,
        br#"{"provider":"fixture_shopify"}"#,
    );
    let stale = Request::builder()
        .method("POST")
        .uri("/fetch")
        .header("content-type", "application/json")
        .header(TIMESTAMP_HEADER, stale_timestamp)
        .header(SIGNATURE_HEADER, stale_signature)
        .body(Body::from(r#"{"provider":"fixture_shopify"}"#))
        .expect("request");
    let (status, _, body) = call(app, stale).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&body), "unauthorized");
}

#[tokio::test]
async fn unconfigured_token_rejects_every_data_request() {
    let app = router(state(vec![shopify_manifest("http://127.0.0.1:9")], None));
    let (status, _, body) = call(
        app,
        signed_request("/fetch", r#"{"provider":"fixture_shopify"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&body), "unauthorized");
}

#[tokio::test]
async fn malformed_json_and_unknown_provider_are_400() {
    let app = router(state(
        vec![shopify_manifest("http://127.0.0.1:9")],
        Some(SECRET),
    ));

    let (status, _, body) = call(app.clone(), signed_request("/fetch", "{")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "invalid_request");

    let (status, _, body) = call(
        app.clone(),
        signed_request("/fetch", r#"{"provider":"no_such_provider"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "invalid_request");

    let (status, _, _body) = call(
        app,
        signed_request("/fetch", r#"{"provider":"../etc/passwd"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn unknown_route_is_404() {
    let app = router(state(
        vec![shopify_manifest("http://127.0.0.1:9")],
        Some(SECRET),
    ));
    let (status, _, body) = call(
        app,
        Request::builder()
            .uri("/nope")
            .body(Body::empty())
            .expect("request"),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_code(&body), "invalid_request");
}

#[tokio::test]
async fn signed_fetch_succeeds_against_a_local_mock_origin() {
    let upstream = MockUpstream::shopify();
    let app = router(state(
        vec![shopify_manifest(&upstream.endpoint)],
        Some(SECRET),
    ));
    let (status, headers, body) = call(
        app,
        signed_request("/fetch", r#"{"provider":"fixture_shopify"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"], "success");
    assert_eq!(body["provider"], "fixture_shopify");
    let record = &body["records"][0];
    assert_eq!(record["work"]["title"], "The Fixture Book");
    assert_eq!(
        record["source_uri"],
        format!("{}/products/the-fixture-book", upstream.endpoint)
    );
    assert_eq!(record["edition"]["isbn_13"], "9781593767358");
    assert_eq!(record["contributors"][0]["name"], "Jane Doe");
    assert!(headers.get("x-request-id").is_some());
    assert!(!body.to_string().contains(SECRET));

    let request = upstream.request.lock().expect("capture lock").clone();
    assert!(request.starts_with("GET /products.json?limit=250&page=1 "));
}

#[tokio::test]
async fn trailing_slash_fetch_alias_is_registered() {
    let upstream = MockUpstream::shopify();
    let app = router(state(
        vec![shopify_manifest(&upstream.endpoint)],
        Some(SECRET),
    ));
    let (status, _, _) = call(
        app,
        signed_request("/fetch/", r#"{"provider":"fixture_shopify"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn scrape_uses_the_fake_obscura_and_manifest_selectors() {
    let _guard = OBSCURA_TEST_LOCK.lock().expect("serialize fake obscura");
    let obscura = FakeObscura::with_html(
        r#"<div class="row"><h2 class="title">Scraped Fixture</h2>
           <span class="vendor">Fixture Press</span>
           <img class="cover" src="https://cdn.example/cover.jpg"></div>"#,
    );
    let state = state(vec![scrape_manifest()], Some(SECRET)).with_obscura(obscura.client());
    let app = router(state);

    let (status, _, body) = call(
        app,
        signed_request("/scrape", r#"{"provider":"fixture_scrape"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["records"][0]["work"]["title"], "Scraped Fixture");
    assert_eq!(body["records"][0]["publisher"], "Fixture Press");
    assert_eq!(
        body["records"][0]["cover"]["source_url"],
        "https://cdn.example/cover.jpg"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn detail_uses_the_fake_obscura_and_returns_the_sidecar_shape() {
    let _guard = OBSCURA_TEST_LOCK.lock().expect("serialize fake obscura");
    let obscura = FakeObscura::with_html(&fetch_fixture("detail.html"));
    let state = state(vec![detail_manifest()], Some(SECRET)).with_obscura(obscura.client());
    let app = router(state);

    let (status, _, body) = call(
        app,
        signed_request(
            "/detail",
            r#"{"url":"https://fixture.example/book/the-detail-fixture","vendor":"fixture_press"}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["vendor"], "fixture_press");
    assert_eq!(body["isbn_13"], "9781593767358");
    assert_eq!(body["published_on"], "2024-03-12");
    assert_eq!(body["cover"]["rights_basis"], "local_cache_permitted");
    assert_eq!(body["contributors"][0]["name"], "Jane Doe");
    assert_eq!(body["contributors"][1]["role"], "translator");
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn detail_rejects_a_private_target() {
    let _guard = OBSCURA_TEST_LOCK.lock().expect("serialize fake obscura");
    let obscura = FakeObscura::with_html(&fetch_fixture("detail.html"));
    let state = state(vec![detail_manifest()], Some(SECRET)).with_obscura(obscura.client());
    let app = router(state);

    let (status, _, body) = call(
        app,
        signed_request(
            "/detail",
            r#"{"url":"https://127.0.0.1/book/x","vendor":"fixture_press"}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "blocked_target");
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn astra_house_scrape_returns_typed_records() {
    let _guard = OBSCURA_TEST_LOCK.lock().expect("serialize fake obscura");
    let obscura = FakeObscura::routing(
        &fetch_fixture("astra_house_imprint.html"),
        &fetch_fixture("astra_house_detail.html"),
        &fetch_fixture("astra_house_detail_ackermann.html"),
    );
    let mut manifest = base_manifest("astra_house_official_store", "astrapublishinghouse.com");
    manifest.source_mode = Some("scrape".to_string());
    manifest.api = None;
    manifest.spider = Some(SpiderConfig {
        module: Some("astra_house".to_string()),
        start_urls: vec!["https://astrapublishinghouse.com/imprints/astra-house/".to_string()],
        use_stealthy_fetcher: Some(true),
        selectors: BTreeMap::new(),
        ..Default::default()
    });
    let state = state(vec![manifest], Some(SECRET)).with_obscura(obscura.client());
    let app = router(state);

    let (status, _, body) = call(
        app,
        signed_request("/scrape", r#"{"provider":"astra_house_official_store"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["records"].as_array().expect("records").len(), 2);
    let titles = body["records"]
        .as_array()
        .expect("records")
        .iter()
        .filter_map(|record| record["work"]["title"].as_str())
        .collect::<Vec<_>>();
    assert!(titles.contains(&"Early Sobrieties"));
    assert!(titles.contains(&"Ackermann"));
    let early = body["records"]
        .as_array()
        .expect("records")
        .iter()
        .find(|record| record["work"]["title"] == "Early Sobrieties")
        .expect("early record");
    assert_eq!(early["edition"]["isbn_13"], "9781662602245");
    assert_eq!(early["contributors"][0]["name"], "Michael Deagler");
}

#[tokio::test]
async fn scrape_without_obscura_is_a_typed_failure() {
    let app = router(state(vec![scrape_manifest()], Some(SECRET)));
    let (status, _, body) = call(
        app,
        signed_request("/scrape", r#"{"provider":"fixture_scrape"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(error_code(&body), "fetch_failed");
}
