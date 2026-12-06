# hiraeth (Rust workspace)

The runtime for Hiraeth: SQLite store, ingestion, renderer, server, CLI, fetch
service, covers, and migration. No Elixir/Python/Node/Postgres runtime.

## Crates

| Crate | Role |
|---|---|
| `hiraeth-store` | schema, corpus importer, cover rows, stats |
| `hiraeth-ingest` | manifests, validation, diffs, snapshots, jobs, provider runs, admin/provenance |
| `hiraeth-render` | server-side HTML, escaping, publisher-prose cleaning |
| `hiraeth-server` | axum pages, `/api/v1`, admin/ops, export/publish, cover proxy |
| `hiraeth-cli` | `hiraeth` binary |
| `hiraeth-fetch` | manifests, URL/SSRF policy, HMAC, adapters, spiders, Obscura client |
| `hiraeth-fetchd` | private fetch service |
| `hiraeth-covers` | cover policy, cache, variants, local/S3 stores |
| `hiraeth-migrate` | Postgres→SQLite cutover with verification |

## Build and gate

```sh
export CARGO_HOME="$PWD/../tmp/cargo_home"   # if the default Cargo home is read-only
cargo build --release --locked
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

Binaries: `target/release/hiraeth`, `hiraeth-fetchd`, `hiraeth-migrate`.

## Quick start

```sh
./target/release/hiraeth import \
  --dir ../priv/catalog_sources/real_publishers \
  --db ../tmp/hiraeth.db --reset
./target/release/hiraeth providers sync \
  --dir ../priv/catalog_sources/provider_manifests \
  --db ../tmp/hiraeth.db
./target/release/hiraeth export-site \
  --db ../tmp/hiraeth.db --out ../artifacts/qa/rust/export-g6 \
  --base-url https://hiraeth.up.railway.app
./target/release/hiraeth serve \
  --db ../tmp/hiraeth.db --site ../artifacts/qa/rust/export-g6 --port 4000
```

## Store layout

Canonical tables only; no duplicated public payload. UUIDv5 ids from natural
keys; dates as epoch days; timestamps as Unix seconds; descriptions
content-addressed and zstd-compressed; cold source JSON zstd-compressed;
8 KiB pages, WAL, `STRICT`, `VACUUM` after bulk import. See `SCHEMA.md`.

## Measured result

- 23 datasets / 9,415 records; 7,565 works, 7,546 public book routes.
- Migrated Postgres DB 39,976,960 B; 7,565/7,565 API payloads exact.
- Production-shaped export: 7,624 pages / 108,182,464 B in ~1.5 s; two
  consecutive exports publish 0 changed files.
- Static pages p95 0.24–0.29 ms; `/catalog.json` p95 0.44 ms. Dynamic New
  Directions publisher page 28.3 ms p95 / 20 MB peak (was 7.4 s / 58 MB); the
  publisher API streams its 1,504-edition body in 0.20 s cold / 22 ms warm (gzip).
- HTML parity 12/12; API contract 17/17; 309 Rust tests pass, 1 ignored.
- Release binaries: `hiraeth` 8.3 MB, `hiraeth-fetchd` 3.7 MB,
  `hiraeth-migrate` 3.0 MB.

Full evidence and methods: `../bench/EVIDENCE.md` and `../bench/budgets.toml`.
