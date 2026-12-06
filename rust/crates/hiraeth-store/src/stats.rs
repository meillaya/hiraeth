use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Counts {
    pub works: i64,
    pub editions: i64,
    pub publishers: i64,
    pub contributors: i64,
    pub series: i64,
    pub source_records: i64,
    pub covers: i64,
    pub identifiers: i64,
    pub contributions: i64,
}

pub fn counts(conn: &Connection) -> Result<Counts> {
    Ok(Counts {
        works: count(conn, "works")?,
        editions: count(conn, "editions")?,
        publishers: count(conn, "publishers")?,
        contributors: count(conn, "contributors")?,
        series: count(conn, "series")?,
        source_records: count(conn, "source_records")?,
        covers: count(conn, "cover_assets")?,
        identifiers: count(conn, "identifiers")?,
        contributions: count(conn, "contributions")?,
    })
}

pub fn db_bytes(conn: &Connection) -> Result<i64> {
    let page_count: i64 = conn
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .context("read page_count")?;
    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .context("read page_size")?;
    Ok(page_count * page_size)
}

/// Per-table and per-index byte breakdown when SQLite's `dbstat` is available.
pub fn table_bytes(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let mut statement =
        match conn.prepare("SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY 2 DESC") {
            Ok(statement) => statement,
            Err(_) => return Ok(Vec::new()),
        };
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .context("query dbstat")?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.context("read dbstat row")?);
    }
    Ok(out)
}

fn count(conn: &Connection, table: &str) -> Result<i64> {
    // Table names are internal constants, never request input.
    let sql = format!("SELECT COUNT(*) FROM {table}");
    conn.query_row(&sql, [], |row| row.get(0))
        .with_context(|| format!("count {table}"))
}
