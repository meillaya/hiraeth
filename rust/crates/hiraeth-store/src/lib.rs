//! Compact SQLite storage for the Hiraeth catalogue.
//!
//! The store deliberately keeps canonical rows normalized and avoids the
//! duplicated JSON payload table used by the legacy read model. Cold ingestion
//! JSON is zstd-compressed; descriptions are content-addressed.

pub mod corpus;
pub mod covers;
pub mod date;
pub mod import;
pub mod isbn;
pub mod schema;
pub mod slug;
pub mod stats;

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;

pub struct Store {
    pub conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create database directory {}", parent.display()))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("open SQLite database {}", path.display()))?;
        configure(&conn)?;
        schema::migrate(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory SQLite database")?;
        configure(&conn)?;
        schema::migrate(&conn)?;
        Ok(Self { conn })
    }
}

fn configure(conn: &Connection) -> Result<()> {
    // page_size/auto_vacuum only take effect before the first table exists.
    conn.execute_batch(
        "PRAGMA page_size = 8192;
         PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )
    .context("configure SQLite pragmas")?;
    Ok(())
}
