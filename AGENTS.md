# PROJECT KNOWLEDGE BASE — Hiraeth (Rust)

## OVERVIEW

Hiraeth is a pure-Rust catalogue of independent publisher books. A single
SQLite database holds the canonical work/edition graph; `hiraeth serve` owns the
public pages, `/api/v1`, admin/ops, and the cover proxy; `hiraeth worker` owns
canonical jobs, provider scheduling, covers, and export; `hiraeth-fetchd` is the
private, HMAC-authenticated fetch/scrape boundary. Public delivery is
static-first: `hiraeth export-site` renders the catalogue and `edge-publish`
builds a content-addressed release, uploading only changed blobs.

There is no Elixir/Phoenix/Ash, Python/FastAPI/Scrapling, Postgres, Oban,
LiveView, Node runtime, or ImageMagick runtime. Browser CSS/JS, governed
publisher data, the `design/` specification, and measurement evidence are the
intentional non-Rust paths.

## STRUCTURE

```
rust/crates/hiraeth-store      # SQLite schema, importer, cover rows, stats
rust/crates/hiraeth-ingest     # manifests, validation, diffs, snapshots, jobs, admin/provenance
rust/crates/hiraeth-render     # server-side HTML (public + admin), escaping, text cleaner
rust/crates/hiraeth-server     # axum pages, API, admin/ops, export/publish, cover proxy
rust/crates/hiraeth-cli        # hiraeth binary (import/ingest/worker/serve/export/covers/audit)
rust/crates/hiraeth-fetch      # manifests, HTTP/URL policy, HMAC, adapters, spiders, Obscura
rust/crates/hiraeth-fetchd     # private fetch service
rust/crates/hiraeth-covers     # cover policy, cache, variants, local/S3 stores
rust/crates/hiraeth-migrate    # Postgres→SQLite cutover with verification
assets/css                     # tokens.css + hiraeth.css (served/minified by the Rust app)
assets/js                      # hiraeth.js + chrome/search/shelf modules
assets/static                  # static catalog decoder
bench/                         # budgets + measured evidence
design/                        # formal design specification and prototypes (reference only)
priv/catalog_sources           # governed provider manifests + real-publisher corpus
priv/resource_snapshots        # governed snapshot/replay evidence
priv/static                    # fonts, images, cached covers
scripts/qa/rust                # parity/API harnesses and corpus import helper
```

## COMMANDS

```sh
cd rust
export CARGO_HOME="$PWD/../tmp/cargo_home"
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --release

cd ..
rust/target/release/hiraeth import --dir priv/catalog_sources/real_publishers --db tmp/hiraeth.db --reset
rust/target/release/hiraeth providers sync --dir priv/catalog_sources/provider_manifests --db tmp/hiraeth.db
rust/target/release/hiraeth ingest --dir priv/catalog_sources/real_publishers --db tmp/hiraeth.db
rust/target/release/hiraeth ingest --fetchd-url http://127.0.0.1:8000 --provider <slug> --db tmp/hiraeth.db
rust/target/release/hiraeth worker --db tmp/hiraeth.db
rust/target/release/hiraeth serve --db tmp/hiraeth.db --site artifacts/qa/rust/export-g6 --port 4000
rust/target/release/hiraeth export-site --db tmp/hiraeth.db --out artifacts/qa/rust/export-g6 --base-url https://hiraeth.up.railway.app
rust/target/release/hiraeth covers sync --missing --db tmp/hiraeth.db
rust/target/release/hiraeth audit export --out tmp/audit.json --db tmp/hiraeth.db

python3 scripts/qa/rust/check_parity.py
python3 scripts/qa/rust/check_api.py
python3 scripts/qa/rust/check_covers.py --db tmp/prod-migrated.db
python3 scripts/qa/rust/bench_http.py --db tmp/prod-migrated.db --site artifacts/qa/rust/export-prod-live --mode static --output artifacts/perf/after-static.json
python3 scripts/qa/rust/check_perf.py --static artifacts/perf/after-static.json --dynamic artifacts/perf/after-dynamic.json
node scripts/qa/rust/browser_qa.js --base-url http://127.0.0.1:4000
```

## CONVENTIONS

- Ash-era business rules live in Rust domain code; controllers/handlers never
  own ingestion, cover selection, or publishing policy.
- SQLite is the canonical store: `STRICT` tables, 8 KiB pages, WAL,
  UUIDv5 natural-key ids, dates as epoch days, timestamps as Unix seconds,
  descriptions content-addressed and zstd-compressed.
- Public URLs come from `works.public_slug` (primary edition slug with a numeric
  format suffix stripped). `works.is_book` controls the static route set
  (7,546); the API/list contract still exposes all 7,565 works.
- Covers are read through `hiraeth-store::covers`/`hiraeth-covers::policy`:
  newest displayable trade cover (paperback, hardcover, or ebook; print wins
  only on the same date), newest audiobook/unmodelled fallback. Takedown,
  hidden, uncached, hotlinked, and rights-disallowed assets never render.
- CSS/JS are content-versioned: pages reference `/assets/v/<version>/...`
  (`hiraeth_render::layout::asset_version`, SHA-256 of the compiled sources) and
  both the origin and the edge serve those paths `immutable`, so an HTML page
  can never pair with a stale bundle after a deploy.
- Public pages are delivered by the edge release; the origin's local static
  serving is opt-in (`HIRAETH_STATIC_FIRST=true`) and off in production. The
  bounded dynamic renderer is the fallback. DB reads use a small
  read-only connection pool and bulk book loading, never per-book queries for a
  list or publisher page.
- Sourced prose goes through `hiraeth-render::text::plain`; never emit raw
  publisher HTML, shortcodes, or placeholder contributor names.
- `/api/v1` is the only public HTTP contract. Keep `openapi.json` byte-identical
  and update the JSON contract, schema tests, and harness together.
- Every performance/size claim needs a command and an artifact. Put measured
  numbers in `bench/EVIDENCE.md`, never hand-waved estimates.
- `docs/` remains absent. Documentation lives in README, this file,
  `rust/README.md`, `rust/SCHEMA.md`, `DESIGN.md`, `CHANGELOG.md`, and
  `bench/`.

## ANTI-PATTERNS

- Reintroducing Elixir, Python, Node, Postgres, Oban, LiveView, or ImageMagick
  into the runtime (test-only browser QA is the sole Node use).
- Dropping governed provider manifests, real-publisher datasets, snapshots, or
  source-authority records without explicit publisher-removal authorization.
- Fabricating missing metadata, purchase links, covers, or contributor names.
- Hotlinking remote cover images or rendering uncached/unsafe/hidden covers.
- Bypassing the cover policy or changing display by refreshing a cache.
- Unversioned/write-capable HTTP surface, wildcard CORS, or exposing fetchd.
- Adding remote fonts/scripts or a dark theme; Hiraeth is light-only and
  self-contained.
- Committing local databases, export trees, `tmp/`, `artifacts/`, or secrets.
- Treating `design/` prototypes or QA capture scripts as production surfaces.

## DEPLOYMENT

`Dockerfile` builds the web image (`hiraeth all`: export + worker + serve, one
SQLite writer). `Dockerfile.fetchd` builds the private fetch service image
(`hiraeth-fetchd` + Obscura); the fetchd Railway service selects it with
`RAILWAY_DOCKERFILE_PATH=Dockerfile.fetchd`, so the public image carries no
browser binary. Both use `cargo-chef` so dependency layers cache across builds. An optional 7-day `soak`
service uses the same image with `HIRAETH_ROLE=soak`. Static HTML/JSON is
published as content-addressed releases by `edge-publish` through Cloudflare; the Worker in `cloudflare/`
serves it from the `site/` prefix of the R2 bucket on `hiraeth.meillaya.com`,
and `/api/*`, `/admin/*`, `/ops`, `/health`, `/ready`, and `/covers/cache/*`
route to the Rust origin. With `HIRAETH_STATIC_MODE=r2` the origin streams the
render straight into the edge release (`export_site_into` into an
`edge::ReleaseSink`): each page is hashed and uploaded as it is produced, so no
~126 MB staging tree is ever written to the container volume.

Required env: `HIRAETH_DB_PATH`, `HIRAETH_BASE_URL`, admin/ops BasicAuth
credentials, `FETCHD_URL`/`FETCHD_TOKEN`, `FETCHD_MANIFESTS_DIR`, `OBSCURA_BIN`,
and `R2_*` storage credentials (the bucket is the static site). `/ready`
requires the database; in `r2` mode the static tree is remote and does not gate
readiness, and the response reports only status/db.
