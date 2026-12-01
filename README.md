# Hiraeth

A Phoenix LiveView and Ash catalog of independent publisher books. Imports are provenance-aware, and missing data stays visible instead of being filled in.

Live: <https://hiraeth.up.railway.app>. Staging: <https://web-staging-935d.up.railway.app>.

[![Hiraeth home page](docs/screenshots/hiraeth-home.png)](https://hiraeth.up.railway.app)

| Browse the catalog | Book detail |
| --- | --- |
| [![Browse page](docs/screenshots/hiraeth-browse.png)](https://hiraeth.up.railway.app/browse) | [![Book detail page](docs/screenshots/hiraeth-book.png)](https://hiraeth.up.railway.app/books/deep-vellum-carcasse) |

| Publishers | Press dossier |
| --- | --- |
| [![Publishers page](docs/screenshots/hiraeth-publishers.png)](https://hiraeth.up.railway.app/publishers) | [![Coffee House Press page](docs/screenshots/hiraeth-press.png)](https://hiraeth.up.railway.app/publishers/coffee-house-press) |

| Collections | Collection shelf |
| --- | --- |
| [![Collections page](docs/screenshots/hiraeth-collections.png)](https://hiraeth.up.railway.app/series) | [![Dalkey Archive Essentials collection](docs/screenshots/hiraeth-collection.png)](https://hiraeth.up.railway.app/series/dalkey-archive-essentials) |

| Contributors | Search |
| --- | --- |
| [![Contributors page](docs/screenshots/hiraeth-contributors.png)](https://hiraeth.up.railway.app/contributors) | [![Search page](docs/screenshots/hiraeth-search.png)](https://hiraeth.up.railway.app/search?q=the) |

## Catalog

Public routes are `/browse`, `/search`, `/publishers`, `/series`, `/contributors`, and `/books/:slug`, with generated `/sitemap.xml` and `/robots.txt`. Home, book, publisher, press, collection, and contributor pages are server-rendered with ETS caching and ETag/304 handling; browse and search stay LiveView for interaction.

Public pages and `/api/v1` read `catalog_public_works`, one derived row per work rebuilt by `Hiraeth.Oban.PublicProjectionWorker` after imports and cover changes. Covers are served same-origin from `/covers/cache/...` with 200/400/800px WebP and JPEG variants behind `srcset`; unsafe or missing covers fall back to a typographic cover.

## Run locally

Local dev runs the nix-profile toolchain on PATH (mix, Elixir/OTP, Node, Python/`uv`) with a standalone PostgreSQL 16 on `127.0.0.1:54320`. Add the postgres binaries once:

```sh
nix profile add nixpkgs#postgresql_16
```

Start or stop the database. The first start initializes `tmp/pgdata` and creates the `hiraeth_dev` and `hiraeth_test` databases:

```sh
bash scripts/dev/ensure_postgres.sh start
bash scripts/dev/ensure_postgres.sh status
bash scripts/dev/ensure_postgres.sh stop
```

Then run the app:

```sh
mix deps.get
mix ash.migrate
MIX_ENV=test mix ash.migrate
mix run priv/repo/seeds.exs
mix phx.server
```

It seeds 9,415 source records. Open <http://localhost:4000>. Data lives in the gitignored `tmp/pgdata` in the checkout and logs in `tmp/postgres.log`; `HIRAETH_PGDATA` and `HIRAETH_PGLOG` move them. Readiness is probed with `pg_isready -h localhost -p 54320 -U postgres`. The devenv files stay in the repo as dormant groundwork and local development does not invoke them.

`HIRAETH_SERVICE_ROLE` splits the processes: `web` (`PHX_SERVER=true`) serves HTTP only, `worker` (`PHX_SERVER=false`) owns Oban, migrations, and the boot cover backfill, and `all` is for local and test. `/ops` is a BasicAuth read-only health page when `HIRAETH_OPS_USERNAME` and `HIRAETH_OPS_PASSWORD` are set. `/admin` is a BasicAuth candidate console when `HIRAETH_ADMIN_USERNAME` and `HIRAETH_ADMIN_PASSWORD` are set; it feeds the apply phase and does not write catalog rows.

## Commands

Blocking preflight for every change, from compile with warnings-as-errors through the fast test lane:

```sh
mix gate
mix test.fast
```

Full assurance, kept out of the fast loop:

```sh
mix test.full
mix ci
HIRAETH_ALLOW_DEV_DB_RESET=1 make verify
```

`make verify` drops and reseeds the development database. It refuses to run without `HIRAETH_ALLOW_DEV_DB_RESET=1` or against a `DATABASE_URL` that is not localhost.

Ingestion, covers, and the public read model:

```sh
mix hiraeth.providers.backfill
mix hiraeth.ingest --provider deep_vellum_official_store --dry-run --json
mix hiraeth.ingest --provider deep_vellum_official_store --wait
mix hiraeth.catalog.refresh --all --dry-run --json
mix hiraeth.catalog.refresh --provider astra_house_official_store --apply --json
mix hiraeth.covers.sync --all --missing --json
mix hiraeth.covers.audit --json
mix hiraeth.cache_covers
mix hiraeth.public_projection.rebuild --json
mix hiraeth.real_catalog.sync --check
mix hiraeth.audit_provenance --seed
mix hiraeth.real_catalog.source_artifacts
mix hiraeth.real_catalog.coverage_report
```

`mix hiraeth.catalog.refresh` fetches current records from the provider script or sidecar profile, merges them additively, regenerates the authority and coverage evidence, imports, and caches covers. `mix hiraeth.covers.sync` fills missing originals and thumbnails from the recorded official cover URLs. Scheduled ingestion runs on its own per-provider cadence behind `HIRAETH_SCHEDULED_INGEST`.

Sidecar and ingestion drills:

```sh
bash scripts/catalog/sync_sidecar_manifests.sh
cd sidecar && uv run --extra dev pytest -q
bash scripts/qa/ingestion/production_ingestion_drill.sh
bash scripts/qa/ingestion/production_ingestion_adversarial.sh
```

## API

```sh
curl -s 'http://localhost:4000/api/v1/books?q=deep%20vellum&page_size=2'
curl -s 'http://localhost:4000/api/v1/publishers/deep-vellum'
curl -s 'http://localhost:4000/api/v1/openapi.json'
```

Pages and responses serialize the same `Hiraeth.Catalog.PublicProjection` structs. Reference: [docs/api/v1.md](docs/api/v1.md). Schema: `GET /api/v1/openapi.json`.

## Deploy

Railway runs four services. `web` builds from the root `Dockerfile` and serves the browser UI and `/api/v1`. `worker` builds from the same file with `HIRAETH_SERVICE_ROLE=worker` and `PHX_SERVER=false`. `sidecar` builds from `sidecar/Dockerfile` and stays on private networking. PostgreSQL is managed by Railway, and `railway.json` plus `sidecar/railway.json` pin the healthcheck and restart policy. The release image has no Mix, so migrations run through the release runner:

```sh
railway ssh --service worker --environment production -- \
  /app/bin/hiraeth eval 'Hiraeth.Release.migrate\(\)'
```

Update `PHX_HOST` on `web` before a deploy that changes the public domain: it drives the canonical URL and the LiveView origin check, and a stale value rejects the WebSocket upgrade.

Covers use Cloudflare R2 when `HIRAETH_COVER_STORE=s3`, configured with `R2_ENDPOINT`, `R2_BUCKET`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`, and optionally `R2_REGION`. The web service proxies `/covers/cache/...` misses from R2 and the worker renders and uploads the variants. Run `mix hiraeth.covers.upload` once when switching an existing disk cache to R2. Thumbnails and responsive variants need ImageMagick. Both services share `SCRAPLING_SIDECAR_TOKEN`.

Refresh the README images after a visible change:

```sh
node scripts/qa/live_screenshots.mjs https://hiraeth.up.railway.app
```

The script writes the screenshots and `docs/screenshots/routes.json`. Repository cleanup is allowlist-only and must not delete or regenerate `priv/static/covers/cache/*`; run cache-writing checks through `scripts/qa/cover_cache_sandbox.sh`. See [docs/covers.md](docs/covers.md) for the cover pipeline.
