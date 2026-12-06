# Hiraeth

A catalogue of books from independent literary presses. The application is a
pure-Rust runtime: one SQLite database, one web/API process, one worker, and a
private fetch service. Imports stay provenance-aware, and missing data stays
visible instead of being filled in.

Live: <https://hiraeth.up.railway.app>

## Architecture

| Piece | Crate / path | Role |
|---|---|---|
| Store | `rust/crates/hiraeth-store` | normalized SQLite schema, corpus importer, covers, jobs |
| Domain/ingest | `rust/crates/hiraeth-ingest` | manifests, validation, diffs, snapshots, provider runs, admin/review, provenance |
| Renderer | `rust/crates/hiraeth-render` | server-side HTML for the public catalogue and admin |
| Server | `rust/crates/hiraeth-server` | axum: pages, `/api/v1`, `/admin`, `/ops`, `/covers/cache`, export/publish |
| CLI | `rust/crates/hiraeth-cli` | `hiraeth`: import, ingest, worker, serve, export, covers, audit |
| Fetch | `rust/crates/hiraeth-fetch`, `hiraeth-fetchd` | private HMAC fetch/scrape service; Obscura for stealth providers |
| Covers | `rust/crates/hiraeth-covers` | cover policy, cache, 200/400/800 WebP+JPEG variants, R2 |
| Migration | `rust/crates/hiraeth-migrate` | one-shot Postgres→SQLite cutover with verification |

Non-Rust paths are deliberate: governed publisher data (`priv/catalog_sources`),
cached static assets/fonts (`priv/static`), browser CSS/JS (`assets/`), the
design specification (`design/`), and measurement evidence (`bench/`).

## Build

```sh
cd rust
export CARGO_HOME="$PWD/../tmp/cargo_home"   # if the default Cargo home is read-only
cargo build --release
```

Binaries: `rust/target/release/hiraeth`, `hiraeth-fetchd`,
`hiraeth-migrate`.

## Data

```sh
# Deterministic governed corpus
rust/target/release/hiraeth import \
  --dir priv/catalog_sources/real_publishers \
  --db tmp/hiraeth.db --reset

# Or migrate the legacy Postgres catalogue, preserving UUIDs and order
rust/target/release/hiraeth-migrate \
  --postgres-url postgres://postgres:postgres@127.0.0.1:54320/hiraeth_dev \
  --db tmp/hiraeth.db --report tmp/migrate-report.json

rust/target/release/hiraeth stats --db tmp/hiraeth.db
```

## Run

```sh
rust/target/release/hiraeth serve \
  --db tmp/hiraeth.db --site artifacts/qa/rust/export-g6 --port 4000

rust/target/release/hiraeth worker --db tmp/hiraeth.db
```

`hiraeth all` is the production shape: it exports the static tree, starts the
canonical worker loop in-process, and serves the public pages, `/api/v1`,
BasicAuth `/admin`/`/ops`, and the cover proxy from one process so the SQLite
volume has exactly one writer. `hiraeth serve`/`worker` remain available for
split development topologies.

The private fetch service:

```sh
FETCHD_TOKEN=... \
FETCHD_MANIFESTS_DIR=priv/catalog_sources/provider_manifests \
OBSCURA_BIN=/usr/local/bin/obscura \
rust/target/release/hiraeth-fetchd
```

## Export and publish

```sh
rust/target/release/hiraeth export-site \
  --db tmp/hiraeth.db --out artifacts/qa/rust/export-g6 \
  --base-url https://hiraeth.up.railway.app

rust/target/release/hiraeth publish-plan \
  --previous site-manifest.json --current export-g6/site-manifest.json

rust/target/release/hiraeth publish-r2 --dir artifacts/qa/rust/export-g6 --prefix site
```

The export is complete for the public route set (7,583 pages), carries hashed
assets and a SHA-256 manifest, and shortens over-long filesystem segments with
matching `_redirects` entries. Contributor detail pages stay on the dynamic
origin while remaining in the sitemap.

## Verification

```sh
cd rust
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

QA parity harness (Python tooling; not a runtime dependency):

```sh
python3 scripts/qa/rust/check_parity.py
python3 scripts/qa/rust/check_api.py
```

Measured evidence, methods, and budgets are in `bench/EVIDENCE.md`,
`bench/budgets.toml`, and `rust/SCHEMA.md`. Current gates: 12/12 HTML parity
routes, 17/17 API contract checks, 7,565/7,565 migrated book payloads exact,
1.62 s export, 39,976,960 B SQLite, 12/12 safe cover/read tests.

## Deployment

`Dockerfile` builds one image used by both services: `HIRAETH_ROLE=all` for the
app (SQLite volume, web + worker + export) and `HIRAETH_ROLE=fetchd` for the
private fetch service. A 7-day soak probe uses the same image with
`HIRAETH_ROLE=soak`. The previous Phoenix worker, Python sidecar, and Postgres
service are decommissioned; a logical Postgres backup is retained outside the
runtime. Required environment:

- `HIRAETH_DB_PATH` — SQLite file on the persistent volume.
- `HIRAETH_BASE_URL` — canonical origin for sitemap/robots.
- `HIRAETH_ADMIN_USERNAME` / `HIRAETH_ADMIN_PASSWORD` — admin console.
- `HIRAETH_OPS_USERNAME` / `HIRAETH_OPS_PASSWORD` — ops/audit.
- `FETCHD_URL` / `FETCHD_TOKEN` — worker → fetchd HMAC.
- `FETCHD_MANIFESTS_DIR`, `OBSCURA_BIN` — fetchd.
- `R2_ENDPOINT`, `R2_BUCKET`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`,
  `R2_REGION` — optional durable cover/static publish store.

No Elixir, Python, Node, Postgres, Oban, LiveView, or ImageMagick runtime
remains in the production path.
