//! End-to-end CLI coverage for the G4 ingestion commands.

use hiraeth_ingest::{
    JobStore, NewJob, ProviderSourceInput, insert_run, list_runs, upsert_provider_source,
};
use hiraeth_store::Store;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("hiraeth-cli-{tag}-{}-{suffix}", std::process::id()));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(args)
        .output()
        .expect("run hiraeth")
}

fn run_json(args: &[&str]) -> Value {
    let output = run(args);
    assert!(
        output.status.success(),
        "command {:?} failed: {}\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI JSON")
}

fn dataset_fixture() -> Value {
    json!({
        "provider": "test_press",
        "retrieved_at": "2026-10-31T19:16:03Z",
        "license_note": "fixture license",
        "provider_permissions": {
            "provider": "test_press",
            "source_urls": ["https://example.test/books"],
            "source_hosts": ["example.test"],
            "cover_hosts": ["cdn.example.test"],
            "permission_basis": "Operator-authorized public catalog refresh.",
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
            "edition": {
                "title": "The Employees",
                "format": "paperback",
                "published_on": "2021-05-11",
                "isbn_13": "978-1-56689-608-5"
            },
            "contributors": [{"name": "Olga Ravn", "role": "author"}],
            "cover": {
                "source_url": "https://cdn.example.test/cover.jpg",
                "provider": "test_press",
                "rights_basis": "local_cache_permitted",
                "cache_policy": "cache_allowed"
            },
            "displayed_fields": ["title", "contributors", "publisher", "format", "published_on", "isbn_13"],
            "field_sources": {
                "title": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
                "contributors": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
                "publisher": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
                "format": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
                "published_on": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
                "isbn_13": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"}
            },
            "curation": {"status": "approved", "notes": "fixture"}
        }]
    })
}

#[test]
fn ingest_dry_run_apply_snapshot_and_audit_export() {
    let temp = TempDir::new("ingest");
    let corpus = temp.path().join("corpus");
    std::fs::create_dir_all(&corpus).expect("corpus dir");
    std::fs::write(
        corpus.join("test_press.json"),
        serde_json::to_vec_pretty(&dataset_fixture()).expect("fixture JSON"),
    )
    .expect("write fixture");
    let db = temp.path().join("catalog.db");
    let snapshots = temp.path().join("snapshots");
    let corpus_arg = corpus.to_str().expect("corpus path");
    let db_arg = db.to_str().expect("db path");
    let snapshot_arg = snapshots.to_str().expect("snapshot path");

    let dry = run_json(&["ingest", "--dir", corpus_arg, "--db", db_arg]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["datasets"], 1);
    assert_eq!(dry["records"], 1);
    assert_eq!(dry["findings"].as_array().expect("findings").len(), 0);
    assert_eq!(dry["diff"]["new"], 1);
    assert_eq!(dry["diff"]["unchanged"], 0);
    assert_eq!(dry["providers"][0]["provider"], "test_press");

    let applied = run_json(&[
        "ingest",
        "--dir",
        corpus_arg,
        "--db",
        db_arg,
        "--apply",
        "--snapshot-root",
        snapshot_arg,
    ]);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["applied"][0]["status"], "applied");
    assert_eq!(applied["applied"][0]["apply"]["applied"], 1);
    assert_eq!(applied["applied"][0]["apply"]["provenance_rows"], 6);
    assert!(snapshots.exists(), "snapshot root created");

    let second = run_json(&["ingest", "--dir", corpus_arg, "--db", db_arg]);
    assert_eq!(second["diff"]["new"], 0);
    assert_eq!(second["diff"]["unchanged"], 1);

    let snapshots_json = run_json(&["snapshot", "list", "--db", db_arg]);
    assert_eq!(
        snapshots_json["snapshots"]
            .as_array()
            .expect("snapshots")
            .len(),
        1
    );
    assert_eq!(
        snapshots_json["snapshots"][0]["content_type"],
        "application/json"
    );

    let audit_path = temp.path().join("audit.json");
    let audit = run_json(&[
        "audit",
        "export",
        "--db",
        db_arg,
        "--out",
        audit_path.to_str().expect("audit path"),
    ]);
    assert_eq!(audit["counts"]["ledger"], 1);
    assert_eq!(audit["counts"]["audit"], 1);
    let export: Value = serde_json::from_slice(&std::fs::read(&audit_path).expect("audit file"))
        .expect("audit JSON");
    assert_eq!(export["version"], 1);
    assert_eq!(export["ledger"].as_array().expect("ledger").len(), 1);
    assert_eq!(
        export["field_provenance"]
            .as_array()
            .expect("provenance")
            .len(),
        6
    );

    let stats = run_json(&["stats", "--db", db_arg]);
    assert_eq!(stats["counts"]["works"], 1);
    assert_eq!(stats["counts"]["editions"], 1);
}

#[test]
fn jobs_run_once_claims_noop_job() {
    let temp = TempDir::new("jobs");
    let db = temp.path().join("catalog.db");
    {
        let mut store = Store::open(&db).expect("store");
        let (job, created) = store
            .enqueue(
                &NewJob::new("noop", json!({"fixture": true})),
                1_700_000_000,
            )
            .expect("enqueue");
        assert!(created);
        assert_eq!(job.kind, "noop");
    }

    let db_arg = db.to_str().expect("db path");
    let result = run_json(&["jobs", "run-once", "--db", db_arg]);
    assert_eq!(result["status"], "done");
    assert_eq!(result["result"]["status"], "done");
    assert_eq!(result["job"]["kind"], "noop");

    let list = run_json(&["jobs", "list", "--db", db_arg, "--state", "done"]);
    assert_eq!(list["jobs"].as_array().expect("jobs").len(), 1);
    assert_eq!(list["jobs"][0]["attempts"], 1);

    let empty = run_json(&["jobs", "run-once", "--db", db_arg]);
    assert_eq!(empty["job"], Value::Null);
}

#[test]
fn worker_runs_export_index_job() {
    let temp = TempDir::new("worker-export");
    let corpus = temp.path().join("corpus");
    std::fs::create_dir_all(&corpus).expect("corpus");
    std::fs::write(
        corpus.join("test_press.json"),
        serde_json::to_vec_pretty(&dataset_fixture()).expect("fixture"),
    )
    .expect("write fixture");
    let db = temp.path().join("catalog.db");
    let db_arg = db.to_str().expect("db");
    run_json(&[
        "ingest",
        "--dir",
        corpus.to_str().expect("corpus"),
        "--db",
        db_arg,
        "--apply",
        "--snapshot-root",
        temp.path().join("snapshots").to_str().expect("snapshots"),
    ]);
    let export_dir = temp.path().join("export");
    {
        let mut store = Store::open(&db).expect("store");
        store
            .enqueue(
                &NewJob::new(
                    "export-index",
                    json!({
                        "out": export_dir.to_str().expect("export"),
                        "base_url": "https://hiraeth.example.com",
                    }),
                ),
                1_700_000_000,
            )
            .expect("enqueue");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(["worker", "--once", "--db", db_arg])
        .output()
        .expect("worker");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"event\":\"job.done\""), "{stdout}");
    let summary: Value = serde_json::from_str(stdout.trim().lines().last().expect("summary"))
        .expect("worker summary");
    assert_eq!(summary["processed"], 1);
    assert!(export_dir.join("catalog.json").is_file());
}

#[test]
fn worker_respects_the_scheduled_ingest_kill_switch() {
    let temp = TempDir::new("worker-kill");
    let db = temp.path().join("catalog.db");
    {
        let mut store = Store::open(&db).expect("store");
        upsert_provider_source(
            &mut store,
            &ProviderSourceInput {
                provider: "due_press".to_string(),
                name: Some("Due Press".to_string()),
                source_mode: "dataset".to_string(),
                manifest_path: None,
                manifest_checksum: None,
                base_uri: None,
                source_hosts: vec!["example.test".to_string()],
                cover_hosts: vec![],
                permission_basis: Some("fixture".to_string()),
                cover_cache_policy: Some("cache_allowed".to_string()),
                cadence_hours: 1,
                enabled: true,
                rate_limit: json!({}),
            },
            1_700_000_000,
        )
        .expect("source");
    }
    let db_arg = db.to_str().expect("db");
    let killed = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(["worker", "--once", "--db", db_arg])
        .env("HIRAETH_SCHEDULED_INGEST", "false")
        .output()
        .expect("worker");
    assert!(
        killed.status.success(),
        "{}",
        String::from_utf8_lossy(&killed.stderr)
    );
    let killed_summary: Value = serde_json::from_str(
        String::from_utf8_lossy(&killed.stdout)
            .trim()
            .lines()
            .last()
            .expect("summary"),
    )
    .expect("summary");
    assert_eq!(killed_summary["scheduled_runs"], 0);
    let store = Store::open(&db).expect("store");
    assert!(
        list_runs(&store, Some("due_press"), 10)
            .expect("runs")
            .is_empty()
    );
    drop(store);

    let enabled = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(["worker", "--once", "--db", db_arg])
        .output()
        .expect("worker");
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    let enabled_summary: Value = serde_json::from_str(
        String::from_utf8_lossy(&enabled.stdout)
            .trim()
            .lines()
            .last()
            .expect("summary"),
    )
    .expect("summary");
    assert_eq!(enabled_summary["scheduled_runs"], 1);
    let store = Store::open(&db).expect("store");
    assert_eq!(
        list_runs(&store, Some("due_press"), 10)
            .expect("runs")
            .len(),
        1
    );
}

#[test]
fn worker_schedules_due_provider_run() {
    let temp = TempDir::new("worker-schedule");
    let db = temp.path().join("catalog.db");
    let mut store = Store::open(&db).expect("store");
    upsert_provider_source(
        &mut store,
        &ProviderSourceInput {
            provider: "scheduled_press".to_string(),
            name: Some("Scheduled Press".to_string()),
            source_mode: "dataset".to_string(),
            manifest_path: None,
            manifest_checksum: None,
            base_uri: None,
            source_hosts: vec!["example.test".to_string()],
            cover_hosts: vec![],
            permission_basis: Some("fixture".to_string()),
            cover_cache_policy: Some("cache_allowed".to_string()),
            cadence_hours: 24,
            enabled: true,
            rate_limit: json!({}),
        },
        200,
    )
    .expect("source");
    let run = insert_run(
        &mut store,
        &hiraeth_ingest::ProviderRun::new("scheduled_press", "existing", 200).expect("run"),
        Some("test"),
        &json!({}),
        200,
    )
    .expect("run");
    assert_eq!(run.state, hiraeth_ingest::RunState::Planned);
    drop(store);
    let db_arg = db.to_str().expect("db");
    let output = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(["worker", "--once", "--db", db_arg])
        .env("HIRAETH_SCHEDULED_INGEST", "false")
        .output()
        .expect("worker");
    assert!(output.status.success());
    let summary: Value = serde_json::from_str(
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .lines()
            .last()
            .expect("summary"),
    )
    .expect("summary");
    assert_eq!(summary["scheduled_runs"], 0);
}

fn mock_manifest() -> Value {
    json!({
        "provider": "mock_press",
        "name": "Mock Press",
        "source_mode": "api",
        "source_urls": ["https://mock.example/books"],
        "source_hosts": ["mock.example"],
        "cover_hosts": ["cdn.mock.example"],
        "cover_cache_policy": "cache_allowed",
        "permission_basis": "Operator-authorized mock refresh.",
        "takedown_contact": "https://mock.example/contact",
        "excluded_content": ["raw_html"],
        "not_legal_advice": true,
        "cadence_hours": 1,
        "expected_record_count": 1,
        "api": {"type": "shopify", "endpoint": "https://mock.example"}
    })
}

fn mock_record(isbn: &str) -> Value {
    let source_uri = "https://mock.example/book/one";
    let source = json!({
        "provider": "mock_press",
        "source_uri": source_uri,
        "source_type": "publisher_dataset",
        "rights_basis": "mock"
    });
    json!({
        "provider": "mock_press",
        "source_uri": source_uri,
        "source_product_id": "one",
        "source_sku": "sku-one",
        "publisher": "Mock Press",
        "imprint": null,
        "work": {"title": "Mock Book", "subtitle": null, "original_title": null, "publication_state": "published", "subjects": []},
        "edition": {"title": "Mock Book", "subtitle": null, "format": "paperback", "published_on": "2021-05-11", "isbn_13": isbn, "page_count": 128},
        "contributors": [{"name": "Mock Author", "role": "author"}],
        "displayed_fields": ["title", "contributors", "publisher", "format", "published_on", "isbn_13"],
        "curation": {"status": "approved", "notes": "mock"},
        "storefront_url": source_uri,
        "field_sources": {
            "title": source,
            "contributors": source,
            "publisher": source,
            "format": source,
            "published_on": source,
            "isbn_13": source
        },
        "cover": {
            "source_url": "https://cdn.mock.example/cover.jpg",
            "provider": "mock_press",
            "rights_basis": "local_cache_permitted",
            "attribution_text": "Mock",
            "attribution_url": source_uri,
            "cache_policy": "cache_allowed"
        },
        "description": "A mock novel",
        "missing_fields": null,
        "no_cover_reason": null,
        "raw": {"mock": true}
    })
}

struct MockFetchd {
    url: String,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockFetchd {
    fn join(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().expect("mock fetchd thread");
        }
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> (String, Vec<u8>) {
    use std::io::Read;
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = stream.read(&mut buffer).expect("read request");
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = end + 4;
            let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
            let length = headers
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                let read = stream.read(&mut buffer).expect("read body");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            return (headers, request[header_end..].to_vec());
        }
    }
    (String::new(), Vec::new())
}

fn mock_fetchd(requests: usize, status: u16, records: Vec<Value>, token: &str) -> MockFetchd {
    use std::io::Write;
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock fetchd");
    let address = listener.local_addr().expect("addr");
    let token = token.to_string();
    let handle = std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().expect("accept");
            let (headers, body) = read_request(&mut stream);
            let lower = headers.to_ascii_lowercase();
            let get = |name: &str| {
                lower
                    .lines()
                    .find_map(|line| line.strip_prefix(&format!("{name}:")))
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string()
            };
            let timestamp = get("x-hiraeth-timestamp");
            let signature = get("x-hiraeth-signature");
            let signed = hiraeth_fetch::hmac::verify(
                &token,
                &timestamp,
                &signature,
                &body,
                hiraeth_fetch::hmac::unix_now(),
                300,
            )
            .is_ok();
            let (status, response) = if !signed {
                (401, json!({"error": "unauthorized"}))
            } else if status != 200 {
                (status, json!({"error": "mock failure"}))
            } else {
                (
                    200,
                    json!({
                        "provider": "mock_press",
                        "status": "success",
                        "records": records,
                        "pending_details": 0
                    }),
                )
            };
            let body = serde_json::to_vec(&response).expect("response JSON");
            let reason = if status == 200 { "OK" } else { "Error" };
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .expect("write response headers");
            stream.write_all(&body).expect("write response body");
        }
    });
    MockFetchd {
        url: format!("http://{address}"),
        handle: Some(handle),
    }
}

fn run_json_env(args: &[&str], envs: &[(&str, &str)]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .expect("run hiraeth");
    assert!(
        output.status.success(),
        "command {:?} failed: {}\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI JSON")
}

#[test]
fn providers_sync_is_idempotent_and_seeds_cover_hosts() {
    let temp = TempDir::new("providers-sync");
    let db = temp.path().join("catalog.db");
    let manifests = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../priv/catalog_sources/provider_manifests");
    let first = run_json(&[
        "providers",
        "sync",
        "--dir",
        manifests.to_str().expect("manifests"),
        "--db",
        db.to_str().expect("db"),
    ]);
    assert_eq!(first["summary"]["manifests"], 16);
    assert_eq!(
        first["summary"]["providers"]
            .as_array()
            .expect("providers")
            .len(),
        16
    );
    let second = run_json(&[
        "providers",
        "sync",
        "--dir",
        manifests.to_str().expect("manifests"),
        "--db",
        db.to_str().expect("db"),
    ]);
    assert_eq!(first["summary"], second["summary"]);
    let store = Store::open(&db).expect("store");
    let count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM provider_sources", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(count, 16);
    let cover_hosts: String = store
        .conn
        .query_row(
            "SELECT cover_hosts_json FROM provider_sources WHERE provider = 'deep_vellum_official_store'",
            [],
            |row| row.get(0),
        )
        .expect("cover hosts");
    assert!(cover_hosts.contains("cdn.shopify.com"));
}

#[test]
fn fetchd_ingest_dry_run_stage_apply_and_snapshot() {
    let temp = TempDir::new("fetchd-e2e");
    let manifests = temp.path().join("manifests");
    std::fs::create_dir_all(&manifests).expect("manifests");
    std::fs::write(
        manifests.join("mock_press.json"),
        serde_json::to_vec_pretty(&mock_manifest()).expect("manifest JSON"),
    )
    .expect("manifest");
    let db = temp.path().join("catalog.db");
    let snapshots = temp.path().join("snapshots");
    let db_arg = db.to_str().expect("db");
    let manifests_arg = manifests.to_str().expect("manifests");
    let snapshot_arg = snapshots.to_str().expect("snapshots");
    let token = "fixture-token";
    let mock = mock_fetchd(3, 200, vec![mock_record("9781566896085")], token);
    let env = [("FETCHD_TOKEN", token)];
    let args = |extra: &[&'static str]| {
        let mut values = vec![
            "ingest",
            "--fetchd-url",
            mock.url.as_str(),
            "--provider",
            "mock_press",
            "--db",
            db_arg,
            "--manifests-dir",
            manifests_arg,
            "--snapshot-root",
            snapshot_arg,
        ];
        values.extend_from_slice(extra);
        values
    };

    let dry = run_json_env(&args(&["--dry-run"]), &env);
    assert_eq!(dry["result"]["status"], "dry_run");
    assert_eq!(dry["result"]["records"], 1);
    assert_eq!(
        dry["result"]["findings"]
            .as_array()
            .expect("findings")
            .len(),
        0
    );
    let store = Store::open(&db).expect("store");
    for table in [
        "provider_runs",
        "record_candidates",
        "source_snapshots",
        "works",
    ] {
        let count: i64 = store
            .conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 0, "{table} must be untouched by dry-run");
    }
    drop(store);

    let staged = run_json_env(&args(&[]), &env);
    assert_eq!(staged["result"]["status"], "staged");
    let store = Store::open(&db).expect("store");
    let run_state: String = store
        .conn
        .query_row("SELECT status FROM provider_runs LIMIT 1", [], |row| {
            row.get(0)
        })
        .expect("run state");
    assert_eq!(run_state, "staged");
    let decision: String = store
        .conn
        .query_row(
            "SELECT review_decision FROM record_candidates LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("candidate");
    assert_eq!(decision, "pending_review");
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM source_snapshots", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("snapshots"),
        1
    );
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
            .expect("works"),
        0
    );
    drop(store);

    let applied = run_json_env(&args(&["--apply"]), &env);
    assert_eq!(applied["result"]["status"], "applied");
    assert_eq!(applied["result"]["apply"]["applied"], 1);
    let store = Store::open(&db).expect("store");
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
            .expect("works"),
        1
    );
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM record_candidates WHERE applied_at IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0)
            )
            .expect("applied candidates"),
        1
    );
    drop(store);
    mock.join();
}

#[test]
fn fetchd_failure_marks_run_failed() {
    let temp = TempDir::new("fetchd-failure");
    let manifests = temp.path().join("manifests");
    std::fs::create_dir_all(&manifests).expect("manifests");
    std::fs::write(
        manifests.join("mock_press.json"),
        serde_json::to_vec_pretty(&mock_manifest()).expect("manifest"),
    )
    .expect("manifest");
    let db = temp.path().join("catalog.db");
    let token = "fixture-token";
    let mock = mock_fetchd(1, 500, vec![], token);
    let output = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args([
            "ingest",
            "--fetchd-url",
            mock.url.as_str(),
            "--provider",
            "mock_press",
            "--db",
            db.to_str().expect("db"),
            "--manifests-dir",
            manifests.to_str().expect("manifests"),
            "--snapshot-root",
            temp.path().join("snapshots").to_str().expect("snapshots"),
        ])
        .env("FETCHD_TOKEN", token)
        .output()
        .expect("run ingest");
    assert!(!output.status.success(), "HTTP 500 must fail the command");
    let store = Store::open(&db).expect("store");
    let (state, stage): (String, Option<String>) = store
        .conn
        .query_row(
            "SELECT status, failure_stage FROM provider_runs LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("run");
    assert_eq!(state, "failed");
    assert_eq!(stage.as_deref(), Some("fetching"));
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM record_candidates", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("candidates"),
        0
    );
    mock.join();
}

#[test]
fn worker_fetch_stages_and_auto_approve_applies() {
    let temp = TempDir::new("worker-fetch");
    let manifests = temp.path().join("manifests");
    std::fs::create_dir_all(&manifests).expect("manifests");
    std::fs::write(
        manifests.join("mock_press.json"),
        serde_json::to_vec_pretty(&mock_manifest()).expect("manifest"),
    )
    .expect("manifest");
    let db = temp.path().join("catalog.db");
    let db_arg = db.to_str().expect("db");
    let manifests_arg = manifests.to_str().expect("manifests");
    let snapshot_arg = temp.path().join("snapshots");
    run_json(&["providers", "sync", "--dir", manifests_arg, "--db", db_arg]);
    let token = "fixture-token";
    let mock = mock_fetchd(1, 200, vec![mock_record("9781566896085")], token);
    let output = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args([
            "worker",
            "--once",
            "--auto-approve",
            "--db",
            db_arg,
            "--fetchd-url",
            mock.url.as_str(),
            "--manifests-dir",
            manifests_arg,
            "--snapshot-root",
            snapshot_arg.to_str().expect("snapshots"),
        ])
        .env("FETCHD_TOKEN", token)
        .output()
        .expect("worker");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let summary: Value =
        serde_json::from_str(stdout.trim().lines().last().expect("summary")).expect("summary");
    assert_eq!(summary["processed"], 1);
    let store = Store::open(&db).expect("store");
    assert_eq!(
        store
            .conn
            .query_row("SELECT status FROM provider_runs LIMIT 1", [], |row| {
                row.get::<_, String>(0)
            })
            .expect("run"),
        "staged"
    );
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
            .expect("works"),
        0
    );
    drop(store);
    mock.join();

    // Second pass claims the queued ingest.apply job.
    let output = Command::new(env!("CARGO_BIN_EXE_hiraeth"))
        .args(["worker", "--once", "--db", db_arg])
        .output()
        .expect("worker apply");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let store = Store::open(&db).expect("store");
    assert_eq!(
        store
            .conn
            .query_row("SELECT status FROM provider_runs LIMIT 1", [], |row| {
                row.get::<_, String>(0)
            })
            .expect("run"),
        "applied"
    );
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
            .expect("works"),
        1
    );
}

#[test]
fn fetchd_validation_findings_quarantine_the_run() {
    let temp = TempDir::new("fetchd-quarantine");
    let manifests = temp.path().join("manifests");
    std::fs::create_dir_all(&manifests).expect("manifests");
    std::fs::write(
        manifests.join("mock_press.json"),
        serde_json::to_vec_pretty(&mock_manifest()).expect("manifest"),
    )
    .expect("manifest");
    let db = temp.path().join("catalog.db");
    let token = "fixture-token";
    let mock = mock_fetchd(1, 200, vec![mock_record("9781566896084")], token);
    let output = run_json_env(
        &[
            "ingest",
            "--fetchd-url",
            mock.url.as_str(),
            "--provider",
            "mock_press",
            "--db",
            db.to_str().expect("db"),
            "--manifests-dir",
            manifests.to_str().expect("manifests"),
            "--snapshot-root",
            temp.path().join("snapshots").to_str().expect("snapshots"),
        ],
        &[("FETCHD_TOKEN", token)],
    );
    assert_eq!(output["result"]["status"], "quarantined");
    assert!(
        !output["result"]["findings"]
            .as_array()
            .expect("findings")
            .is_empty()
    );
    let store = Store::open(&db).expect("store");
    assert_eq!(
        store
            .conn
            .query_row("SELECT status FROM provider_runs LIMIT 1", [], |row| {
                row.get::<_, String>(0)
            })
            .expect("run"),
        "quarantined"
    );
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM record_candidates", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("candidates"),
        0
    );
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM source_snapshots", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("snapshots"),
        1
    );
    mock.join();
}
