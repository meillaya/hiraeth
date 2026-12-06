//! Live Postgres integration checks.
//!
//! Run manually with a seeded Postgres:
//! `HIRAETH_POSTGRES_URL=postgres://... cargo test -p hiraeth-migrate -- --ignored`

use hiraeth_migrate::{MigrationConfig, VerifyConfig};
use std::path::PathBuf;

fn postgres_url() -> Option<String> {
    std::env::var("HIRAETH_POSTGRES_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn temp_db(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "hiraeth-migrate-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ))
}

fn remove_db(path: &PathBuf) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
#[ignore = "requires HIRAETH_POSTGRES_URL pointing at the seeded catalogue"]
fn migration_is_idempotent_and_verifies() {
    let Some(url) = postgres_url() else {
        eprintln!("HIRAETH_POSTGRES_URL is not set; skipping live migration test");
        return;
    };
    let db = temp_db("idempotent");
    remove_db(&db);

    let config = MigrationConfig {
        postgres_url: url.clone(),
        db_path: db.clone(),
    };
    let first = hiraeth_migrate::run_migration(&config).expect("first migration");
    let second = hiraeth_migrate::run_migration(&config).expect("second migration");
    assert_eq!(
        first.counts, second.counts,
        "second migration must not duplicate rows"
    );
    assert!(
        first.counts.get("works").copied().unwrap_or(0) > 0,
        "source catalogue is empty"
    );

    let report = hiraeth_migrate::run_verification(&VerifyConfig {
        postgres_url: url,
        db_path: db.clone(),
    })
    .expect("verify migrated database");
    remove_db(&db);
    assert!(report.ok, "verification failed: {report:#?}");
    assert_eq!(
        report.api_books.postgres, report.api_books.sqlite,
        "book payload counts must match"
    );
}
