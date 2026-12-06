# LEGACY RESOURCE SNAPSHOTS

Historical Ash/AshPostgres generator snapshots retained as read-only evidence of
the pre-rewrite schema shape. They are not runtime data and are not consumed by
the Rust application. The Rust schema is `rust/SCHEMA.md` and the canonical
SQLite migrations are in `rust/crates/hiraeth-store/src/schema.rs`.

Do not regenerate or edit these files. Provider fetch/snapshot evidence now
lives in `source_snapshots` rows and the configured snapshot root.
