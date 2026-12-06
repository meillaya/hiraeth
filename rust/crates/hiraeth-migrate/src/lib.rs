//! Postgres -> SQLite canonical migration for the Hiraeth G6 cutover.

pub mod convert;
pub mod migrate;
pub mod model;
pub mod projection;
pub mod source;
pub mod verify;

pub use migrate::{MigrationConfig, MigrationSummary, run as run_migration};
pub use verify::{VerifyConfig, VerifyReport, run as run_verification};

use anyhow::{Result, bail};
use std::env;

/// Resolve the Postgres URL from the explicit flag first, then `DATABASE_URL`.
pub fn postgres_url(explicit: Option<String>) -> Result<String> {
    if let Some(url) = explicit {
        if url.trim().is_empty() {
            bail!("--postgres-url is empty");
        }
        return Ok(url);
    }
    match env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Ok(url),
        _ => bail!("missing --postgres-url (or DATABASE_URL)"),
    }
}
