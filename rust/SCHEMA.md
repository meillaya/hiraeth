# Rust store schema

SQLite is the canonical store. There is no Postgres runtime and no duplicated
`catalog_public_works` payload table; the public read layer joins normalized
rows and a compact `work_search` string.

## Conventions

- UUIDs: 16-byte `BLOB`; UUIDv5 from natural keys for new rows; the Postgres
  migration preserves original UUID bytes.
- Dates: `INTEGER` epoch days; timestamps: `INTEGER` Unix seconds.
- All tables `STRICT`; junction tables `WITHOUT ROWID`.
- 8 KiB pages, WAL, `synchronous=NORMAL`, `foreign_keys=ON`, incremental vacuum.
- Cold JSON and descriptions zstd-compressed (level 10 for cold source rows).
- Schema version 4; idempotent migrations in `schema.rs`.

## Tables

| Table | Purpose |
|---|---|
| `publishers`, `imprints` | canonical press/imprint identities |
| `works` | abstract work, `public_slug`, `is_book`, description hash, subjects/praise |
| `editions` | concrete edition, publisher/imprint, date/format/dimensions |
| `contributors`, `contributions` | names/slugs and per-edition role/position |
| `series`, `series_memberships` | publisher-owned collections |
| `identifiers` | ISBN-13 / source identity |
| `source_records` | provider/source identity, zstd raw payload |
| `cover_assets`, `cover_assignments` | rights/cache/takedown/variants; one selected cover per edition |
| `texts` | content-addressed zstd descriptions |
| `work_search` | one folded search string per work |
| `import_runs` | corpus import evidence |
| `jobs` | canonical queue: state, run_at, attempts, lease_owner/lease_until, idempotency |
| `provider_sources` | manifest checksum, mode, hosts, cadence, enabled, rate limits |
| `provider_runs` | state machine, attempts, counts, failures/quarantine |
| `source_snapshots` | content-addressed snapshot metadata and storage path |
| `record_candidates` | staged candidates, fingerprints, diff/review state, `applied_at` |
| `ingestion_events` | append-only phase events |
| `curation_overrides` | admin override storage |
| `source_ledger_entries` | append-only source ledger (triggers reject UPDATE/DELETE) |
| `audit_events` | append-only audit trail |
| `field_provenance` | work/edition/field/source/source_uri/observed_at |

## Index policy

Only indexes used by a measured query exist. Removed because no read path used
them: `contributions_work_id_idx` (covered by the composite PK),
`source_records_provider_idx`, and `cover_assignments_cover_asset_id_idx`.
The jobs queue has a unique partial idempotency index and a claim index on
`(state, run_at, lease_until)`.

## Measured size

| Object | Bytes |
|---|---:|
| Migrated Postgres catalogue | 39,976,960 |
| `source_records` | 13,673,920 |
| texts / works / editions | 3.98 MB / 2.7 MB / 1.84 MB |
| Governed corpus import | ~38.9 MB |

The migrated DB meets the 40,000,000 B budget; see `bench/EVIDENCE.md`.
