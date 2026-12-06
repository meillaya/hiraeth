//! Provenance, ledger, audit, and ingestion-event read/write APIs.
//!
//! Ledger and audit rows are append-only at the database level: v4 adds
//! triggers that reject `UPDATE`/`DELETE`, and callers only ever insert with a
//! deterministic UUID.

use crate::ids::{uuid_bytes, uuid_string};
use anyhow::{Context, Result};
use hiraeth_store::Store;
use rusqlite::Connection;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One field-level provenance row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldProvenance {
    pub work_id: String,
    pub edition_id: String,
    pub field: String,
    pub source: String,
    pub source_uri: String,
    pub observed_at: i64,
}

/// One append-only source ledger entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub seq: i64,
    pub id: String,
    pub provider_run_id: Option<String>,
    pub provider: String,
    pub source_identity: String,
    pub source_uri: String,
    pub action: String,
    pub work_id: Option<String>,
    pub edition_id: Option<String>,
    pub checksum: Option<String>,
    pub source_mode: Option<String>,
    pub license_note: Option<String>,
    pub payload: Value,
    pub occurred_at: i64,
}

/// One append-only audit event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub seq: i64,
    pub id: String,
    pub actor: String,
    pub action: String,
    pub subject_type: String,
    pub subject_id: Option<String>,
    pub provider: Option<String>,
    pub provider_run_id: Option<String>,
    pub payload: Value,
    pub occurred_at: i64,
}

/// One ingestion phase event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestionEvent {
    pub seq: i64,
    pub provider_run_id: String,
    pub provider: String,
    pub event_kind: String,
    pub status: String,
    pub message: Option<String>,
    pub payload: Value,
    pub occurred_at: i64,
}

/// New append-only ledger row.
#[derive(Debug, Clone)]
pub struct NewLedgerEntry {
    pub id: String,
    pub provider_run_id: Option<String>,
    pub provider: String,
    pub source_identity: String,
    pub source_uri: String,
    pub action: String,
    pub work_id: Option<Vec<u8>>,
    pub edition_id: Option<Vec<u8>>,
    pub checksum: Option<String>,
    pub source_mode: Option<String>,
    pub license_note: Option<String>,
    pub payload: Value,
    pub occurred_at: i64,
}

/// New append-only audit row.
#[derive(Debug, Clone)]
pub struct NewAuditEvent {
    pub id: String,
    pub actor: String,
    pub action: String,
    pub subject_type: String,
    pub subject_id: Option<String>,
    pub provider: Option<String>,
    pub provider_run_id: Option<String>,
    pub payload: Value,
    pub occurred_at: i64,
}

/// Upsert one field provenance row for an applied edition.
#[allow(clippy::too_many_arguments)]
pub fn upsert_field_provenance(
    conn: &Connection,
    work_id: &[u8],
    edition_id: &[u8],
    field: &str,
    source: &str,
    source_uri: &str,
    observed_at: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO field_provenance(work_id, edition_id, field, source, source_uri, observed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(work_id, edition_id, field, source, source_uri)
         DO UPDATE SET observed_at = excluded.observed_at",
        params![work_id, edition_id, field, source, source_uri, observed_at],
    )
    .context("upsert field provenance")?;
    Ok(())
}

/// Insert one append-only ledger row. Repeated ids are idempotent.
pub fn insert_ledger_entry(conn: &Connection, entry: &NewLedgerEntry) -> Result<()> {
    let payload = serde_json::to_string(&entry.payload).context("encode ledger payload")?;
    let run_id = entry
        .provider_run_id
        .as_deref()
        .map(uuid_bytes)
        .transpose()?;
    conn.execute(
        "INSERT INTO source_ledger_entries(
             id, provider_run_id, provider, source_identity, source_uri, action, work_id,
             edition_id, checksum, source_mode, license_note, payload_json, occurred_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(id) DO NOTHING",
        params![
            uuid_bytes(&entry.id)?,
            run_id,
            entry.provider,
            entry.source_identity,
            entry.source_uri,
            entry.action,
            entry.work_id,
            entry.edition_id,
            entry.checksum,
            entry.source_mode,
            entry.license_note,
            payload,
            entry.occurred_at,
        ],
    )
    .context("insert source ledger entry")?;
    Ok(())
}

/// Insert one append-only audit event. Repeated ids are idempotent.
pub fn insert_audit_event(conn: &Connection, event: &NewAuditEvent) -> Result<()> {
    let payload = serde_json::to_string(&event.payload).context("encode audit payload")?;
    let run_id = event
        .provider_run_id
        .as_deref()
        .map(uuid_bytes)
        .transpose()?;
    conn.execute(
        "INSERT INTO audit_events(
             id, actor, action, subject_type, subject_id, provider, provider_run_id,
             payload_json, occurred_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO NOTHING",
        params![
            uuid_bytes(&event.id)?,
            event.actor,
            event.action,
            event.subject_type,
            event.subject_id,
            event.provider,
            run_id,
            payload,
            event.occurred_at,
        ],
    )
    .context("insert audit event")?;
    Ok(())
}

/// Read field provenance for one edition, or for all editions.
pub fn list_field_provenance(
    conn: &Connection,
    edition_id: Option<&str>,
    limit: usize,
) -> Result<Vec<FieldProvenance>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut output = Vec::new();
    if let Some(edition_id) = edition_id {
        let mut statement = conn
            .prepare(
                "SELECT work_id, edition_id, field, source, source_uri, observed_at
                 FROM field_provenance WHERE edition_id = ?1
                 ORDER BY field, source, source_uri LIMIT ?2",
            )
            .context("prepare field provenance list")?;
        let rows = statement
            .query_map(params![uuid_bytes(edition_id)?, limit], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .context("query field provenance")?;
        for row in rows {
            let (work, edition, field, source, source_uri, observed_at) =
                row.context("read field provenance")?;
            output.push(FieldProvenance {
                work_id: uuid_string(&work)?,
                edition_id: uuid_string(&edition)?,
                field,
                source,
                source_uri,
                observed_at,
            });
        }
    } else {
        let mut statement = conn
            .prepare(
                "SELECT work_id, edition_id, field, source, source_uri, observed_at
                 FROM field_provenance ORDER BY work_id, edition_id, field, source, source_uri
                 LIMIT ?1",
            )
            .context("prepare field provenance list")?;
        let rows = statement
            .query_map(params![limit], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .context("query field provenance")?;
        for row in rows {
            let (work, edition, field, source, source_uri, observed_at) =
                row.context("read field provenance")?;
            output.push(FieldProvenance {
                work_id: uuid_string(&work)?,
                edition_id: uuid_string(&edition)?,
                field,
                source,
                source_uri,
                observed_at,
            });
        }
    }
    Ok(output)
}

/// Read source ledger entries in append order.
pub fn list_ledger_entries(
    conn: &Connection,
    provider: Option<&str>,
    limit: usize,
) -> Result<Vec<LedgerEntry>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut output = Vec::new();
    if let Some(provider) = provider {
        let mut statement = conn
            .prepare(
                "SELECT seq, id, provider_run_id, provider, source_identity, source_uri,
                        action, work_id, edition_id, checksum, source_mode, license_note,
                        payload_json, occurred_at
                 FROM source_ledger_entries WHERE provider = ?1 ORDER BY seq LIMIT ?2",
            )
            .context("prepare ledger list")?;
        let rows = statement
            .query_map(params![provider, limit], raw_ledger)
            .context("query ledger")?;
        for row in rows {
            output.push(ledger_from_raw(row.context("read ledger")?)?);
        }
    } else {
        let mut statement = conn
            .prepare(
                "SELECT seq, id, provider_run_id, provider, source_identity, source_uri,
                        action, work_id, edition_id, checksum, source_mode, license_note,
                        payload_json, occurred_at
                 FROM source_ledger_entries ORDER BY seq LIMIT ?1",
            )
            .context("prepare ledger list")?;
        let rows = statement
            .query_map(params![limit], raw_ledger)
            .context("query ledger")?;
        for row in rows {
            output.push(ledger_from_raw(row.context("read ledger")?)?);
        }
    }
    Ok(output)
}

/// Read audit events in append order.
pub fn list_audit_events(conn: &Connection, limit: usize) -> Result<Vec<AuditEvent>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut statement = conn
        .prepare(
            "SELECT seq, id, actor, action, subject_type, subject_id, provider,
                    provider_run_id, payload_json, occurred_at
             FROM audit_events ORDER BY seq LIMIT ?1",
        )
        .context("prepare audit list")?;
    let rows = statement
        .query_map(params![limit], raw_audit)
        .context("query audit events")?;
    let mut output = Vec::new();
    for row in rows {
        output.push(audit_from_raw(row.context("read audit event")?)?);
    }
    Ok(output)
}

/// Read ingestion events in append order.
pub fn list_ingestion_events(
    conn: &Connection,
    provider_run_id: Option<&str>,
    limit: usize,
) -> Result<Vec<IngestionEvent>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut output = Vec::new();
    if let Some(provider_run_id) = provider_run_id {
        let mut statement = conn
            .prepare(
                "SELECT seq, provider_run_id, provider, event_kind, status, message,
                        payload_json, occurred_at
                 FROM ingestion_events WHERE provider_run_id = ?1 ORDER BY seq LIMIT ?2",
            )
            .context("prepare ingestion event list")?;
        let rows = statement
            .query_map(params![uuid_bytes(provider_run_id)?, limit], raw_ingestion)
            .context("query ingestion events")?;
        for row in rows {
            output.push(ingestion_from_raw(row.context("read ingestion event")?)?);
        }
    } else {
        let mut statement = conn
            .prepare(
                "SELECT seq, provider_run_id, provider, event_kind, status, message,
                        payload_json, occurred_at
                 FROM ingestion_events ORDER BY seq LIMIT ?1",
            )
            .context("prepare ingestion event list")?;
        let rows = statement
            .query_map(params![limit], raw_ingestion)
            .context("query ingestion events")?;
        for row in rows {
            output.push(ingestion_from_raw(row.context("read ingestion event")?)?);
        }
    }
    Ok(output)
}

/// Build the JSON payload written by `hiraeth audit export`.
pub fn audit_export(store: &Store) -> Result<Value> {
    let ledger = list_ledger_entries(&store.conn, None, usize::MAX)?;
    let audit = list_audit_events(&store.conn, usize::MAX)?;
    let provenance = list_field_provenance(&store.conn, None, usize::MAX)?;
    let events = list_ingestion_events(&store.conn, None, usize::MAX)?;
    let ledger_count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM source_ledger_entries", [], |row| {
            row.get(0)
        })
        .context("count ledger")?;
    let audit_count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM audit_events", [], |row| row.get(0))
        .context("count audit")?;
    let provenance_count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM field_provenance", [], |row| {
            row.get(0)
        })
        .context("count provenance")?;
    Ok(json!({
        "version": 1,
        "schema_version": hiraeth_store::schema::SCHEMA_VERSION,
        "counts": {
            "ledger": ledger_count,
            "audit": audit_count,
            "field_provenance": provenance_count,
            "ingestion_events": events.len(),
        },
        "ledger": ledger,
        "audit": audit,
        "field_provenance": provenance,
        "ingestion_events": events,
    }))
}

#[derive(Debug)]
struct RawLedger {
    seq: i64,
    id: Vec<u8>,
    provider_run_id: Option<Vec<u8>>,
    provider: String,
    source_identity: String,
    source_uri: String,
    action: String,
    work_id: Option<Vec<u8>>,
    edition_id: Option<Vec<u8>>,
    checksum: Option<String>,
    source_mode: Option<String>,
    license_note: Option<String>,
    payload_json: String,
    occurred_at: i64,
}

fn raw_ledger(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawLedger> {
    Ok(RawLedger {
        seq: row.get(0)?,
        id: row.get(1)?,
        provider_run_id: row.get(2)?,
        provider: row.get(3)?,
        source_identity: row.get(4)?,
        source_uri: row.get(5)?,
        action: row.get(6)?,
        work_id: row.get(7)?,
        edition_id: row.get(8)?,
        checksum: row.get(9)?,
        source_mode: row.get(10)?,
        license_note: row.get(11)?,
        payload_json: row.get(12)?,
        occurred_at: row.get(13)?,
    })
}

fn ledger_from_raw(raw: RawLedger) -> Result<LedgerEntry> {
    Ok(LedgerEntry {
        seq: raw.seq,
        id: uuid_string(&raw.id)?,
        provider_run_id: raw
            .provider_run_id
            .as_deref()
            .map(uuid_string)
            .transpose()?,
        provider: raw.provider,
        source_identity: raw.source_identity,
        source_uri: raw.source_uri,
        action: raw.action,
        work_id: raw.work_id.as_deref().map(uuid_string).transpose()?,
        edition_id: raw.edition_id.as_deref().map(uuid_string).transpose()?,
        checksum: raw.checksum,
        source_mode: raw.source_mode,
        license_note: raw.license_note,
        payload: serde_json::from_str(&raw.payload_json).context("parse ledger payload")?,
        occurred_at: raw.occurred_at,
    })
}

struct RawAudit {
    seq: i64,
    id: Vec<u8>,
    actor: String,
    action: String,
    subject_type: String,
    subject_id: Option<String>,
    provider: Option<String>,
    provider_run_id: Option<Vec<u8>>,
    payload_json: String,
    occurred_at: i64,
}

fn raw_audit(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawAudit> {
    Ok(RawAudit {
        seq: row.get(0)?,
        id: row.get(1)?,
        actor: row.get(2)?,
        action: row.get(3)?,
        subject_type: row.get(4)?,
        subject_id: row.get(5)?,
        provider: row.get(6)?,
        provider_run_id: row.get(7)?,
        payload_json: row.get(8)?,
        occurred_at: row.get(9)?,
    })
}

fn audit_from_raw(raw: RawAudit) -> Result<AuditEvent> {
    Ok(AuditEvent {
        seq: raw.seq,
        id: uuid_string(&raw.id)?,
        actor: raw.actor,
        action: raw.action,
        subject_type: raw.subject_type,
        subject_id: raw.subject_id,
        provider: raw.provider,
        provider_run_id: raw
            .provider_run_id
            .as_deref()
            .map(uuid_string)
            .transpose()?,
        payload: serde_json::from_str(&raw.payload_json).context("parse audit payload")?,
        occurred_at: raw.occurred_at,
    })
}

struct RawIngestion {
    seq: i64,
    provider_run_id: Vec<u8>,
    provider: String,
    event_kind: String,
    status: String,
    message: Option<String>,
    payload_json: String,
    occurred_at: i64,
}

fn raw_ingestion(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawIngestion> {
    Ok(RawIngestion {
        seq: row.get(0)?,
        provider_run_id: row.get(1)?,
        provider: row.get(2)?,
        event_kind: row.get(3)?,
        status: row.get(4)?,
        message: row.get(5)?,
        payload_json: row.get(6)?,
        occurred_at: row.get(7)?,
    })
}

fn ingestion_from_raw(raw: RawIngestion) -> Result<IngestionEvent> {
    Ok(IngestionEvent {
        seq: raw.seq,
        provider_run_id: uuid_string(&raw.provider_run_id)?,
        provider: raw.provider,
        event_kind: raw.event_kind,
        status: raw.status,
        message: raw.message,
        payload: serde_json::from_str(&raw.payload_json).context("parse event payload")?,
        occurred_at: raw.occurred_at,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        NewAuditEvent, NewLedgerEntry, insert_audit_event, insert_ledger_entry, list_audit_events,
        list_ledger_entries, upsert_field_provenance,
    };
    use crate::ids::uuid5_string;
    use hiraeth_store::Store;
    use serde_json::json;

    fn ledger(id_suffix: &str, provider: &str) -> NewLedgerEntry {
        NewLedgerEntry {
            id: uuid5_string(&format!("ledger:{provider}:{id_suffix}")),
            provider_run_id: None,
            provider: provider.to_string(),
            source_identity: format!("source:{provider}:{id_suffix}"),
            source_uri: format!("https://example.test/{id_suffix}"),
            action: "upsert".to_string(),
            work_id: None,
            edition_id: None,
            checksum: None,
            source_mode: Some("dataset".to_string()),
            license_note: Some("fixture".to_string()),
            payload: json!({"n": id_suffix}),
            occurred_at: 100,
        }
    }

    fn audit(id_suffix: &str) -> NewAuditEvent {
        NewAuditEvent {
            id: uuid5_string(&format!("audit:{id_suffix}")),
            actor: "fixture".to_string(),
            action: "test".to_string(),
            subject_type: "run".to_string(),
            subject_id: Some(id_suffix.to_string()),
            provider: Some("test_press".to_string()),
            provider_run_id: None,
            payload: json!({"n": id_suffix}),
            occurred_at: 100,
        }
    }

    #[test]
    fn ledger_is_append_only_and_deterministically_ordered() {
        let store = Store::open_in_memory().expect("store");
        for suffix in ["b", "a", "c"] {
            insert_ledger_entry(&store.conn, &ledger(suffix, "test_press")).expect("insert");
        }
        let entries = list_ledger_entries(&store.conn, None, 10).expect("list");
        assert_eq!(entries.len(), 3);
        assert!(
            entries.windows(2).all(|pair| pair[0].seq < pair[1].seq),
            "append order"
        );
        assert_eq!(entries[0].source_identity, "source:test_press:b");

        let update = store.conn.execute(
            "UPDATE source_ledger_entries SET action = 'changed' WHERE seq = ?1",
            [entries[0].seq],
        );
        assert!(update.is_err(), "ledger update must be rejected");
        let delete = store.conn.execute(
            "DELETE FROM source_ledger_entries WHERE seq = ?1",
            [entries[0].seq],
        );
        assert!(delete.is_err(), "ledger delete must be rejected");
    }

    #[test]
    fn audit_is_append_only_and_idempotent_by_id() {
        let store = Store::open_in_memory().expect("store");
        let event = audit("one");
        insert_audit_event(&store.conn, &event).expect("insert");
        insert_audit_event(&store.conn, &event).expect("idempotent insert");
        let events = list_audit_events(&store.conn, 10).expect("list");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].action, "test");
        assert!(
            store
                .conn
                .execute("UPDATE audit_events SET action = 'changed'", [])
                .is_err()
        );
        assert!(store.conn.execute("DELETE FROM audit_events", []).is_err());
    }

    #[test]
    fn field_provenance_is_unique_and_updates_observation_time() {
        let store = Store::open_in_memory().expect("store");
        store
            .conn
            .execute(
                "INSERT INTO publishers(id, slug, name) VALUES (?1, 'p', 'P')",
                rusqlite::params![vec![1u8; 16]],
            )
            .expect("fixtures");
        store
            .conn
            .execute(
                "INSERT INTO works(id, slug, title) VALUES (?1, 'w', 'W')",
                rusqlite::params![vec![2u8; 16]],
            )
            .expect("work");
        store
            .conn
            .execute(
                "INSERT INTO editions(id, work_id, publisher_id, slug, title)
                 VALUES (?1, ?2, ?3, 'e', 'E')",
                rusqlite::params![vec![3u8; 16], vec![2u8; 16], vec![1u8; 16]],
            )
            .expect("edition");
        upsert_field_provenance(
            &store.conn,
            &[2u8; 16],
            &[3u8; 16],
            "title",
            "test_press",
            "https://example.test/book",
            100,
        )
        .expect("insert");
        upsert_field_provenance(
            &store.conn,
            &[2u8; 16],
            &[3u8; 16],
            "title",
            "test_press",
            "https://example.test/book",
            200,
        )
        .expect("upsert");
        let rows = super::list_field_provenance(&store.conn, None, 10).expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].observed_at, 200);
    }
}
