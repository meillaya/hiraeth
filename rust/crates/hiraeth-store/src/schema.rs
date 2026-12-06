use anyhow::{Context, Result};
use rusqlite::Connection;

pub const SCHEMA_VERSION: i64 = 4;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS texts (
    hash       BLOB PRIMARY KEY,
    body_zstd  BLOB NOT NULL,
    body_bytes INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS publishers (
    id   BLOB PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS imprints (
    id           BLOB PRIMARY KEY,
    publisher_id BLOB NOT NULL REFERENCES publishers(id),
    slug         TEXT NOT NULL,
    name         TEXT NOT NULL,
    UNIQUE (publisher_id, slug)
) STRICT;

CREATE TABLE IF NOT EXISTS works (
    id                     BLOB PRIMARY KEY,
    slug                   TEXT NOT NULL UNIQUE,
    public_slug            TEXT NOT NULL DEFAULT '',
    is_book                INTEGER NOT NULL DEFAULT 1,
    title                  TEXT NOT NULL,
    subtitle               TEXT,
    original_title         TEXT,
    original_language_code TEXT,
    publication_state      TEXT NOT NULL DEFAULT 'published',
    description_hash       BLOB REFERENCES texts(hash),
    storefront_url         TEXT,
    subjects_json          TEXT NOT NULL DEFAULT '[]',
    editorial_praise_json  TEXT NOT NULL DEFAULT '[]'
) STRICT;

CREATE TABLE IF NOT EXISTS editions (
    id            BLOB PRIMARY KEY,
    work_id       BLOB NOT NULL REFERENCES works(id),
    publisher_id  BLOB NOT NULL REFERENCES publishers(id),
    imprint_id    BLOB REFERENCES imprints(id),
    slug          TEXT NOT NULL UNIQUE,
    title         TEXT NOT NULL,
    subtitle      TEXT,
    format        TEXT,
    language_code TEXT,
    published_on  INTEGER,
    page_count    INTEGER,
    height_mm     INTEGER,
    width_mm      INTEGER,
    depth_mm      INTEGER,
    review_links_json  TEXT NOT NULL DEFAULT '[]',
    missing_fields_json TEXT NOT NULL DEFAULT '{}'
) STRICT;

CREATE TABLE IF NOT EXISTS contributors (
    id           BLOB PRIMARY KEY,
    slug         TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    sort_name    TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS contributions (
    work_id        BLOB NOT NULL REFERENCES works(id),
    edition_id     BLOB NOT NULL REFERENCES editions(id),
    contributor_id BLOB NOT NULL REFERENCES contributors(id),
    role           TEXT NOT NULL,
    position       INTEGER NOT NULL,
    PRIMARY KEY (work_id, edition_id, contributor_id, role)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS series (
    id           BLOB PRIMARY KEY,
    slug         TEXT NOT NULL UNIQUE,
    title        TEXT NOT NULL,
    publisher_id BLOB REFERENCES publishers(id)
) STRICT;

CREATE TABLE IF NOT EXISTS series_memberships (
    series_id BLOB NOT NULL REFERENCES series(id),
    work_id   BLOB NOT NULL REFERENCES works(id),
    position  INTEGER,
    PRIMARY KEY (series_id, work_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS identifiers (
    id              INTEGER PRIMARY KEY,
    edition_id      BLOB NOT NULL REFERENCES editions(id),
    identifier_type TEXT NOT NULL,
    value           TEXT NOT NULL,
    UNIQUE (identifier_type, value)
) STRICT;

CREATE TABLE IF NOT EXISTS source_records (
    id              BLOB PRIMARY KEY,
    provider        TEXT NOT NULL,
    source_type     TEXT NOT NULL,
    source_uri      TEXT NOT NULL,
    source_identity TEXT NOT NULL,
    license_note    TEXT,
    imported_at     INTEGER NOT NULL,
    edition_id      BLOB REFERENCES editions(id),
    raw_zstd        BLOB NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS cover_assets (
    id             BLOB PRIMARY KEY,
    edition_id     BLOB NOT NULL REFERENCES editions(id),
    source_url     TEXT,
    public_url     TEXT,
    thumbnail_url  TEXT,
    rights_basis   TEXT,
    cache_policy   TEXT,
    takedown_state TEXT NOT NULL DEFAULT 'visible',
    cached_path    TEXT,
    variants_json  TEXT NOT NULL DEFAULT '[]'
) STRICT;

CREATE TABLE IF NOT EXISTS cover_assignments (
    edition_id     BLOB PRIMARY KEY REFERENCES editions(id),
    cover_asset_id BLOB NOT NULL REFERENCES cover_assets(id)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS work_search (
    work_id     BLOB PRIMARY KEY,
    search_text TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS import_runs (
    id            BLOB PRIMARY KEY,
    provider      TEXT NOT NULL,
    file_checksum TEXT,
    started_at    INTEGER NOT NULL,
    finished_at   INTEGER,
    records       INTEGER NOT NULL DEFAULT 0,
    status        TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS jobs (
    id              BLOB PRIMARY KEY,
    kind            TEXT NOT NULL,
    payload_json    TEXT NOT NULL,
    state           TEXT NOT NULL DEFAULT 'ready',
    run_at          INTEGER NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    max_attempts    INTEGER NOT NULL DEFAULT 3,
    idempotency_key TEXT,
    lease_owner     TEXT,
    lease_until     INTEGER,
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS jobs_ready_idx ON jobs(state, run_at);

-- G4 canonical ingestion tables. They are additive; existing G1/G2/G3 tables
-- are never dropped or rewritten by the v4 migration.
CREATE TABLE IF NOT EXISTS provider_sources (
    id                 BLOB PRIMARY KEY,
    provider           TEXT NOT NULL UNIQUE,
    name               TEXT,
    source_mode        TEXT NOT NULL,
    manifest_path      TEXT,
    manifest_checksum  TEXT,
    base_uri           TEXT,
    allowed_hosts_json TEXT NOT NULL DEFAULT '[]',
    cover_hosts_json   TEXT NOT NULL DEFAULT '[]',
    permission_basis   TEXT,
    cover_cache_policy TEXT,
    cadence_hours      INTEGER NOT NULL DEFAULT 24,
    enabled            INTEGER NOT NULL DEFAULT 1,
    rate_limit_json    TEXT NOT NULL DEFAULT '{}',
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS provider_runs (
    id                 BLOB PRIMARY KEY,
    provider_source_id BLOB NOT NULL REFERENCES provider_sources(id),
    provider           TEXT NOT NULL,
    idempotency_key    TEXT NOT NULL,
    requested_by       TEXT,
    status             TEXT NOT NULL DEFAULT 'planned',
    attempts           INTEGER NOT NULL DEFAULT 0,
    max_attempts       INTEGER NOT NULL DEFAULT 3,
    started_at         INTEGER,
    finished_at        INTEGER,
    source_count       INTEGER NOT NULL DEFAULT 0,
    candidate_count    INTEGER NOT NULL DEFAULT 0,
    finding_count      INTEGER NOT NULL DEFAULT 0,
    error_count        INTEGER NOT NULL DEFAULT 0,
    failure_stage      TEXT,
    error_message      TEXT,
    quarantine_reason  TEXT,
    provenance_json    TEXT NOT NULL DEFAULT '{}',
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL,
    UNIQUE (provider_source_id, idempotency_key)
) STRICT;

CREATE TABLE IF NOT EXISTS source_snapshots (
    id                 BLOB PRIMARY KEY,
    provider_source_id BLOB NOT NULL REFERENCES provider_sources(id),
    provider_run_id    BLOB REFERENCES provider_runs(id),
    provider           TEXT NOT NULL,
    source_uri         TEXT NOT NULL,
    checksum           TEXT NOT NULL,
    byte_size          INTEGER NOT NULL,
    content_type       TEXT NOT NULL,
    fetched_at         INTEGER NOT NULL,
    storage_path       TEXT NOT NULL,
    source_mode        TEXT,
    http_status        INTEGER,
    adapter_version    TEXT,
    http_metadata_json TEXT NOT NULL DEFAULT '{}',
    UNIQUE (provider_source_id, source_uri, checksum)
) STRICT;

CREATE TABLE IF NOT EXISTS record_candidates (
    id                       BLOB PRIMARY KEY,
    provider_run_id          BLOB NOT NULL REFERENCES provider_runs(id),
    source_snapshot_id       BLOB REFERENCES source_snapshots(id),
    provider                 TEXT NOT NULL,
    candidate_identity       TEXT NOT NULL,
    record_type              TEXT NOT NULL DEFAULT 'edition',
    source_uri               TEXT NOT NULL,
    fingerprint              TEXT NOT NULL,
    previous_fingerprint     TEXT,
    diff_classification      TEXT NOT NULL DEFAULT 'new',
    review_status            TEXT NOT NULL DEFAULT 'needs_review',
    review_decision          TEXT NOT NULL DEFAULT 'pending_review',
    quarantine_status        TEXT NOT NULL DEFAULT 'clear',
    normalized_zstd          BLOB NOT NULL,
    normalized_bytes         INTEGER NOT NULL,
    raw_zstd                 BLOB NOT NULL,
    raw_bytes                INTEGER NOT NULL,
    validation_errors_json   TEXT NOT NULL DEFAULT '[]',
    validation_findings_json TEXT NOT NULL DEFAULT '[]',
    reviewer_note            TEXT,
    reviewed_at              INTEGER,
    applied_at               INTEGER,
    applied_run_id           BLOB REFERENCES provider_runs(id),
    created_at               INTEGER NOT NULL,
    updated_at               INTEGER NOT NULL,
    UNIQUE (provider_run_id, candidate_identity)
) STRICT;

CREATE TABLE IF NOT EXISTS ingestion_events (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    provider_run_id BLOB NOT NULL REFERENCES provider_runs(id),
    provider        TEXT NOT NULL,
    event_kind      TEXT NOT NULL,
    status          TEXT NOT NULL,
    message         TEXT,
    payload_json    TEXT NOT NULL DEFAULT '{}',
    occurred_at     INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS curation_overrides (
    id                 BLOB PRIMARY KEY,
    provider           TEXT NOT NULL,
    candidate_identity TEXT NOT NULL,
    field              TEXT NOT NULL,
    value_json         TEXT NOT NULL,
    note               TEXT,
    actor              TEXT,
    created_at         INTEGER NOT NULL,
    UNIQUE (provider, candidate_identity, field)
) STRICT;

CREATE TABLE IF NOT EXISTS source_ledger_entries (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    id              BLOB NOT NULL UNIQUE,
    provider_run_id BLOB REFERENCES provider_runs(id),
    provider        TEXT NOT NULL,
    source_identity TEXT NOT NULL,
    source_uri      TEXT NOT NULL,
    action          TEXT NOT NULL,
    work_id         BLOB,
    edition_id      BLOB,
    checksum        TEXT,
    source_mode     TEXT,
    license_note    TEXT,
    payload_json    TEXT NOT NULL DEFAULT '{}',
    occurred_at     INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS audit_events (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    id              BLOB NOT NULL UNIQUE,
    actor           TEXT NOT NULL,
    action          TEXT NOT NULL,
    subject_type    TEXT NOT NULL,
    subject_id      TEXT,
    provider        TEXT,
    provider_run_id BLOB,
    payload_json    TEXT NOT NULL DEFAULT '{}',
    occurred_at     INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS field_provenance (
    work_id     BLOB NOT NULL REFERENCES works(id),
    edition_id  BLOB NOT NULL REFERENCES editions(id),
    field       TEXT NOT NULL,
    source      TEXT NOT NULL,
    source_uri  TEXT NOT NULL,
    observed_at INTEGER NOT NULL,
    PRIMARY KEY (work_id, edition_id, field, source, source_uri)
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS provider_runs_source_status_idx
    ON provider_runs(provider_source_id, status);
CREATE INDEX IF NOT EXISTS provider_runs_provider_status_idx
    ON provider_runs(provider, status, updated_at);
CREATE INDEX IF NOT EXISTS source_snapshots_run_idx
    ON source_snapshots(provider_run_id);
CREATE INDEX IF NOT EXISTS source_snapshots_checksum_idx
    ON source_snapshots(checksum);
CREATE INDEX IF NOT EXISTS source_snapshots_uri_idx
    ON source_snapshots(provider, source_uri);
CREATE INDEX IF NOT EXISTS record_candidates_baseline_idx
    ON record_candidates(provider, candidate_identity, applied_at);
CREATE INDEX IF NOT EXISTS record_candidates_review_idx
    ON record_candidates(provider_run_id, review_decision, quarantine_status);
CREATE INDEX IF NOT EXISTS record_candidates_diff_idx
    ON record_candidates(provider_run_id, diff_classification);
CREATE INDEX IF NOT EXISTS ingestion_events_run_idx
    ON ingestion_events(provider_run_id, seq);
CREATE INDEX IF NOT EXISTS curation_overrides_candidate_idx
    ON curation_overrides(provider, candidate_identity);
CREATE INDEX IF NOT EXISTS source_ledger_provider_idx
    ON source_ledger_entries(provider, seq);
CREATE INDEX IF NOT EXISTS source_ledger_identity_idx
    ON source_ledger_entries(source_identity);
CREATE INDEX IF NOT EXISTS audit_events_action_idx
    ON audit_events(action, seq);
CREATE INDEX IF NOT EXISTS field_provenance_edition_idx
    ON field_provenance(edition_id, field);

CREATE INDEX IF NOT EXISTS editions_work_id_idx ON editions(work_id);
CREATE INDEX IF NOT EXISTS editions_publisher_id_idx ON editions(publisher_id);
CREATE INDEX IF NOT EXISTS editions_imprint_id_idx ON editions(imprint_id);
CREATE INDEX IF NOT EXISTS contributions_edition_id_idx ON contributions(edition_id);
CREATE INDEX IF NOT EXISTS contributions_contributor_id_idx ON contributions(contributor_id);
CREATE INDEX IF NOT EXISTS series_memberships_work_id_idx ON series_memberships(work_id);
CREATE INDEX IF NOT EXISTS source_records_edition_id_idx ON source_records(edition_id);
CREATE INDEX IF NOT EXISTS identifiers_edition_id_idx ON identifiers(edition_id);

CREATE TRIGGER IF NOT EXISTS source_ledger_entries_no_update
BEFORE UPDATE ON source_ledger_entries
BEGIN
    SELECT RAISE(ABORT, 'source_ledger_entries is append-only');
END;

CREATE TRIGGER IF NOT EXISTS source_ledger_entries_no_delete
BEFORE DELETE ON source_ledger_entries
BEGIN
    SELECT RAISE(ABORT, 'source_ledger_entries is append-only');
END;

CREATE TRIGGER IF NOT EXISTS audit_events_no_update
BEFORE UPDATE ON audit_events
BEGIN
    SELECT RAISE(ABORT, 'audit_events is append-only');
END;

CREATE TRIGGER IF NOT EXISTS audit_events_no_delete
BEFORE DELETE ON audit_events
BEGIN
    SELECT RAISE(ABORT, 'audit_events is append-only');
END;
"#;

const V4_JOB_INDEX_SQL: &str = r#"
CREATE UNIQUE INDEX IF NOT EXISTS jobs_idempotency_idx
    ON jobs(kind, idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS jobs_claim_idx ON jobs(state, run_at, lease_until);
"#;

pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL)
        .context("apply SQLite schema")?;
    // Unused by every measured read path; the cover/asset join is driven from
    // editions and the provider ledger is read by provider key, not indexed.
    conn.execute_batch(
        "DROP INDEX IF EXISTS source_records_provider_idx;
         DROP INDEX IF EXISTS cover_assignments_cover_asset_id_idx;",
    )
    .context("drop unused indexes")?;
    if !has_column(conn, "works", "public_slug")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN public_slug TEXT NOT NULL DEFAULT '';")
            .context("add works.public_slug")?;
    }
    if !has_column(conn, "works", "is_book")? {
        conn.execute_batch("ALTER TABLE works ADD COLUMN is_book INTEGER NOT NULL DEFAULT 1;")
            .context("add works.is_book")?;
    }
    if !has_column(conn, "jobs", "idempotency_key")? {
        conn.execute_batch("ALTER TABLE jobs ADD COLUMN idempotency_key TEXT;")
            .context("add jobs.idempotency_key")?;
    }
    if !has_column(conn, "jobs", "max_attempts")? {
        conn.execute_batch("ALTER TABLE jobs ADD COLUMN max_attempts INTEGER NOT NULL DEFAULT 3;")
            .context("add jobs.max_attempts")?;
    }
    if !has_column(conn, "jobs", "lease_owner")? {
        conn.execute_batch("ALTER TABLE jobs ADD COLUMN lease_owner TEXT;")
            .context("add jobs.lease_owner")?;
    }
    conn.execute_batch(V4_JOB_INDEX_SQL)
        .context("apply jobs v4 indexes")?;
    conn.execute(
        "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SCHEMA_VERSION.to_string()],
    )
    .context("record schema version")?;
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names.iter().any(|name| name == column))
}

#[cfg(test)]
mod tests {
    use super::{SCHEMA_VERSION, migrate};
    use rusqlite::{Connection, params};

    /// The pre-v4 shape for the tables the migration touches or preserves.
    /// Missing v3 tables are created by the v4 `CREATE TABLE IF NOT EXISTS`
    /// pass; this fixture covers the rows and columns the migration upgrades.
    const V3_SCHEMA: &str = r#"
        CREATE TABLE meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        ) STRICT;
        CREATE TABLE publishers (
            id   BLOB PRIMARY KEY,
            slug TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL
        ) STRICT;
        CREATE TABLE works (
            id                     BLOB PRIMARY KEY,
            slug                   TEXT NOT NULL UNIQUE,
            public_slug            TEXT NOT NULL DEFAULT '',
            is_book                INTEGER NOT NULL DEFAULT 1,
            title                  TEXT NOT NULL,
            subtitle               TEXT,
            original_title         TEXT,
            original_language_code TEXT,
            publication_state      TEXT NOT NULL DEFAULT 'published',
            description_hash       BLOB,
            storefront_url         TEXT,
            subjects_json          TEXT NOT NULL DEFAULT '[]',
            editorial_praise_json  TEXT NOT NULL DEFAULT '[]'
        ) STRICT;
        CREATE TABLE editions (
            id            BLOB PRIMARY KEY,
            work_id       BLOB NOT NULL REFERENCES works(id),
            publisher_id  BLOB NOT NULL REFERENCES publishers(id),
            imprint_id    BLOB,
            slug          TEXT NOT NULL UNIQUE,
            title         TEXT NOT NULL,
            subtitle      TEXT,
            format        TEXT,
            language_code TEXT,
            published_on  INTEGER,
            page_count    INTEGER,
            height_mm     INTEGER,
            width_mm      INTEGER,
            depth_mm      INTEGER,
            review_links_json  TEXT NOT NULL DEFAULT '[]',
            missing_fields_json TEXT NOT NULL DEFAULT '{}'
        ) STRICT;
        CREATE TABLE source_records (
            id              BLOB PRIMARY KEY,
            provider        TEXT NOT NULL,
            source_type     TEXT NOT NULL,
            source_uri      TEXT NOT NULL,
            source_identity TEXT NOT NULL,
            license_note    TEXT,
            imported_at     INTEGER NOT NULL,
            edition_id      BLOB,
            raw_zstd        BLOB NOT NULL
        ) STRICT;
        CREATE TABLE jobs (
            id           BLOB PRIMARY KEY,
            kind         TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            state        TEXT NOT NULL DEFAULT 'ready',
            run_at       INTEGER NOT NULL,
            attempts     INTEGER NOT NULL DEFAULT 0,
            lease_until  INTEGER,
            last_error   TEXT,
            created_at   INTEGER NOT NULL,
            updated_at   INTEGER NOT NULL
        ) STRICT;
    "#;

    fn v3_database() -> Connection {
        let conn = Connection::open_in_memory().expect("open v3 fixture");
        conn.execute_batch(V3_SCHEMA).expect("create v3 schema");
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('schema_version', '3')",
            [],
        )
        .expect("v3 version");
        conn.execute(
            "INSERT INTO publishers(id, slug, name) VALUES (?1, 'test-press', 'Test Press')",
            params![vec![1u8; 16]],
        )
        .expect("publisher");
        conn.execute(
            "INSERT INTO works(id, slug, title) VALUES (?1, 'test-press-book', 'Book')",
            params![vec![2u8; 16]],
        )
        .expect("work");
        conn.execute(
            "INSERT INTO editions(id, work_id, publisher_id, slug, title)
             VALUES (?1, ?2, ?3, 'test-press-book-paperback-1', 'Book')",
            params![vec![3u8; 16], vec![2u8; 16], vec![1u8; 16]],
        )
        .expect("edition");
        conn.execute(
            "INSERT INTO source_records(
                 id, provider, source_type, source_uri, source_identity,
                 license_note, imported_at, edition_id, raw_zstd
             ) VALUES (?1, 'test_press', 'publisher_dataset', 'https://example.test/book',
                       'source:test_press:one', 'fixture', 100, ?2, ?3)",
            params![vec![4u8; 16], vec![3u8; 16], vec![0u8, 1, 2]],
        )
        .expect("source record");
        conn.execute(
            "INSERT INTO jobs(
                 id, kind, payload_json, state, run_at, attempts,
                 lease_until, last_error, created_at, updated_at
             ) VALUES (?1, 'export-index', '{}', 'ready', 100, 0, NULL, NULL, 90, 90)",
            params![vec![5u8; 16]],
        )
        .expect("v3 job");
        conn
    }

    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut statement = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .expect("table info");
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .expect("columns")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("column names")
    }

    #[test]
    fn upgrades_v3_database_without_rewriting_rows() {
        let conn = v3_database();
        migrate(&conn).expect("v4 migration");

        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION.to_string());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM works", [], |row| row.get::<_, i64>(0))
                .expect("works"),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM editions", [], |row| row
                .get::<_, i64>(0))
                .expect("editions"),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM source_records", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("source records"),
            1
        );

        let jobs = columns(&conn, "jobs");
        for column in [
            "idempotency_key",
            "max_attempts",
            "lease_owner",
            "lease_until",
        ] {
            assert!(jobs.iter().any(|value| value == column), "jobs.{column}");
        }
        let (state, attempts, max_attempts, idempotency, owner): (
            String,
            i64,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT state, attempts, max_attempts, idempotency_key, lease_owner
                 FROM jobs WHERE id = ?1",
                params![vec![5u8; 16]],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("v3 job preserved");
        assert_eq!(state, "ready");
        assert_eq!(attempts, 0);
        assert_eq!(max_attempts, 3);
        assert_eq!(idempotency, None);
        assert_eq!(owner, None);

        let tables = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .expect("table query")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("tables")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("table names");
        for table in [
            "provider_sources",
            "provider_runs",
            "source_snapshots",
            "record_candidates",
            "ingestion_events",
            "curation_overrides",
            "source_ledger_entries",
            "audit_events",
            "field_provenance",
        ] {
            assert!(tables.iter().any(|value| value == table), "{table}");
        }

        // Re-running the migration is idempotent and does not duplicate rows.
        migrate(&conn).expect("second migration");
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get::<_, i64>(0))
                .expect("jobs count"),
            1
        );
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .expect("schema version after second migration");
        assert_eq!(version, SCHEMA_VERSION.to_string());
    }
}
