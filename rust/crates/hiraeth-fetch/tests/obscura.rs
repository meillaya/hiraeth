//! Obscura CLI client tests using a local fake executable. No browser and no
//! external network are required.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hiraeth_fetch::obscura::{ObscuraClient, ObscuraError};
use hiraeth_fetch::policy::UrlPolicy;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct FakeScript {
    dir: PathBuf,
    path: PathBuf,
}

impl FakeScript {
    fn new(body: &str) -> Self {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hiraeth-fetch-obscura-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fake script dir");
        let path = dir.join("obscura");
        fs::write(&path, body).expect("write fake script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod fake script");
        Self { dir, path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn args(&self) -> String {
        fs::read_to_string(format!("{}.args", self.path.display())).unwrap_or_default()
    }
}

impl Drop for FakeScript {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn policy() -> UrlPolicy {
    UrlPolicy::new(["fixture.example".to_string()])
}

#[test]
fn missing_binary_is_a_typed_error_before_spawn() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let client = ObscuraClient::new("/nonexistent/hiraeth-obscura-test");
    let error = client
        .fetch_html(
            &policy(),
            "https://fixture.example/book",
            Duration::from_secs(2),
            1024,
        )
        .expect_err("missing binary");

    assert!(matches!(error, ObscuraError::BinaryMissing(_)));
}

#[test]
fn policy_is_checked_before_spawning() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let script = FakeScript::new("#!/bin/sh\necho '<html></html>'\n");
    let client = ObscuraClient::new(script.path());
    let error = client
        .fetch_html(
            &policy(),
            "https://127.0.0.1/book",
            Duration::from_secs(2),
            1024,
        )
        .expect_err("private target");

    assert!(matches!(error, ObscuraError::Policy(_)));
    assert!(script.args().is_empty());
}

#[test]
fn invokes_the_cli_contract_and_returns_html() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let script = FakeScript::new(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nprintf '<html><body>fixture</body></html>'\n",
    );
    let client = ObscuraClient::new(script.path());
    let html = client
        .fetch_html(
            &policy(),
            "https://fixture.example/book",
            Duration::from_secs(5),
            4096,
        )
        .expect("fake fetch");

    assert_eq!(html, "<html><body>fixture</body></html>");
    let args = script.args();
    let lines = args.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], "fetch");
    assert_eq!(lines[1], "https://fixture.example/book");
    assert!(lines.contains(&"--dump"));
    assert!(lines.contains(&"html"));
    assert!(lines.contains(&"--stealth"));
    assert!(lines.contains(&"--timeout"));
}

#[test]
fn output_over_the_cap_is_too_large() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let script = FakeScript::new("#!/bin/sh\nprintf 'AAAAAAAAAAAAAAAAAAAA'\n");
    let client = ObscuraClient::new(script.path());
    let error = client
        .fetch_html(
            &policy(),
            "https://fixture.example/book",
            Duration::from_secs(5),
            10,
        )
        .expect_err("oversize");

    assert!(
        matches!(error, ObscuraError::TooLarge { limit: 10 }),
        "got {error:?}"
    );
}

#[test]
fn empty_output_is_typed() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let script = FakeScript::new("#!/bin/sh\nexit 0\n");
    let client = ObscuraClient::new(script.path());
    let error = client
        .fetch_html(
            &policy(),
            "https://fixture.example/book",
            Duration::from_secs(5),
            1024,
        )
        .expect_err("empty");

    assert!(matches!(error, ObscuraError::Empty));
}

#[test]
fn non_zero_exit_is_typed() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let script = FakeScript::new("#!/bin/sh\necho 'navigation blocked' >&2\nexit 3\n");
    let client = ObscuraClient::new(script.path());
    let error = client
        .fetch_html(
            &policy(),
            "https://fixture.example/book",
            Duration::from_secs(5),
            1024,
        )
        .expect_err("non-zero");

    match error {
        ObscuraError::Failed { status, stderr } => {
            assert_eq!(status, Some(3));
            assert!(stderr.contains("navigation blocked"));
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn hanging_process_hits_the_timeout_and_is_killed() {
    let _guard = TEST_LOCK.lock().expect("serialize obscura tests");
    let script = FakeScript::new("#!/bin/sh\nexec sleep 5\n");
    let client = ObscuraClient::new(script.path());
    let started = std::time::Instant::now();
    let error = client
        .fetch_html(
            &policy(),
            "https://fixture.example/book",
            Duration::from_millis(150),
            1024,
        )
        .expect_err("timeout");

    assert!(matches!(error, ObscuraError::Timeout { .. }));
    assert!(started.elapsed() < Duration::from_secs(2));
}
