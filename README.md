# Hiraeth

A catalogue of books from independent literary presses. The application is a
pure-Rust runtime: one SQLite database, one web/API process, one worker, and a
private fetch service. Imports stay provenance-aware, and missing data stays
visible instead of being filled in.

Live: <https://hiraeth.meillaya.com> (static pages from R2 through a Cloudflare
Worker; <https://hiraeth.up.railway.app> is the dynamic origin)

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

Public pages are static-first by default (`HIRAETH_STATIC_FIRST=true`). The
pre-rendered tree is served through a bounded ETag/gzip response cache; the
dynamic renderer remains a bounded fallback if a page is missing. SQLite reads
use a small read-only pool (`HIRAETH_READ_CONNECTIONS`, default 4) and bulk book
loading so list and publisher pages never issue per-book queries.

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

rust/target/release/hiraeth edge-publish --site artifacts/qa/rust/export-g6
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
python3 scripts/qa/rust/check_covers.py --db tmp/prod-migrated.db
python3 scripts/qa/rust/bench_http.py --db tmp/prod-migrated.db \
  --site artifacts/qa/rust/export-prod-live --mode static \
  --output artifacts/perf/after-static.json
python3 scripts/qa/rust/check_perf.py --static artifacts/perf/after-static.json \
  --dynamic artifacts/perf/after-dynamic.json
node scripts/qa/rust/browser_qa.js --base-url http://127.0.0.1:4000
```

Measured evidence, methods, and budgets are in `bench/EVIDENCE.md`,
`bench/budgets.toml`, and `rust/SCHEMA.md`. Current gates: 12/12 HTML parity
routes, 17/17 API contract checks, 7,565/7,565 migrated book payloads exact,
309 Rust tests, 0.2–0.4 ms static p95, 27 reissue covers moved to the newest
trade artwork, and a publish-stable 7,624-page export.

## Deployment

`Dockerfile` builds the web image (`hiraeth all`: SQLite volume, web + worker +
export). `Dockerfile.fetchd` builds the private fetch service (`hiraeth-fetchd`
plus Obscura); the fetchd service selects it with
`RAILWAY_DOCKERFILE_PATH=Dockerfile.fetchd`, so the public image has no browser
binary. Both use `cargo-chef`, so dependency layers are cached and a code-only
change rebuilds just the workspace crates. A 7-day soak probe uses the web image
with `HIRAETH_ROLE=soak`. The previous Phoenix worker, Python sidecar, and Postgres
service are decommissioned; a logical Postgres backup is retained outside the
runtime. Required environment:

- `HIRAETH_DB_PATH` — SQLite file on the persistent volume.
- `HIRAETH_BASE_URL` — canonical origin for sitemap/robots.
- `HIRAETH_SITE` — staging path for the export (`/data/site` in the image).
- `HIRAETH_STATIC_MODE` — `local` (serve the export from the volume) or `r2`
  (publish it to the edge bucket and delete it; production).
- `HIRAETH_STATIC_FIRST` — opt-in local export serving (default false; the
  edge serves the release, the origin renders dynamic pages only).
- `HIRAETH_READ_CONNECTIONS` — read-only SQLite pool size (default 4).
- `HIRAETH_ADMIN_USERNAME` / `HIRAETH_ADMIN_PASSWORD` — admin console.
- `HIRAETH_OPS_USERNAME` / `HIRAETH_OPS_PASSWORD` — ops/audit.
- `FETCHD_URL` / `FETCHD_TOKEN` — worker → fetchd HMAC.
- `FETCHD_MANIFESTS_DIR`, `OBSCURA_BIN` — fetchd.
- `R2_ENDPOINT`, `R2_BUCKET`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`,
  `R2_REGION` — the bucket `edge-publish` writes (covers and the content-addressed site releases)
  prefix in `r2` mode).

Static delivery is the edge's job: the Cloudflare Worker in `cloudflare/`
serves content-addressed releases under `site/` from R2 on
`hiraeth.meillaya.com`, proxies `/api/*`, `/admin/*`,
`/ops`, `/covers/*`, `/health` and `/ready` to the Rust origin, and falls back
to the origin's dynamic renderer for pages the export does not contain. See
`cloudflare/README.md` for the binding and domain setup.

### Deploy checklist

1. `cd rust && cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace --locked`
2. `node --test cloudflare/worker.test.mjs`
3. Push `main`; Railway builds the image and the boot publish streams the new
   release to R2 (unchanged content: ~4 s, zero uploads; changed content: the
   full diff, pointer written last).
4. Worker changes deploy through the Workers script API **with the
   `EDGE_SECRET` binding in the upload metadata** (`cloudflare/README.md`);
   re-read the bindings afterwards.
5. Check: `https://hiraeth.meillaya.com/` 200, `/api/v1/books` 200 (second call
   `x-hiraeth-cache: hit`), `/admin` 401, direct origin 403, `/ready` 200.
6. Railway memory should be ~60 MB warm, ~8–11 MB when the DB pages are
   reclaimed while idle; a publish peak stays under ~100 MB. Above that, check
   `railway logs -s web -e production -d` for `startup.publish` and
   `export.publish` timings.
7. Roll back a release with `hiraeth edge-rollback --release <id>` (one pointer
   write, no uploads); roll back code by redeploying the previous image.
8. Reclaim R2 with `hiraeth edge-gc --keep 5` (dry run; add `--apply` once the
   plan looks right).

Budgets: export HTML ≤ 110 MB and 7,624 pages, `catalog.json` ≤ 1.2 MB, public
JS ≤ 40,000 B raw, binary ≤ 12 MB (CI asserts the first four; `bench/budgets.toml`
records the rest). Alerts are not wired to a provider yet: the ops page
(`/ops`) and Railway metrics are the current signals.

No Elixir, Python, Node, Postgres, Oban, LiveView, or ImageMagick runtime
remains in the production path.
