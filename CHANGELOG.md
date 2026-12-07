# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **Content-versioned assets and R2 retention (2026-12-07).** CSS/JS are emitted under `/assets/v/<content version>/` (SHA-256 of the compiled sources) and served `immutable, max-age=31536000` by the origin and the edge, so a deploy cannot pair new HTML with stale assets; fonts/images keep stable paths. `hiraeth edge-gc [--keep n] [--grace-hours n] [--apply]` deletes blobs no retained release references (dry-run by default, 24 h grace so an in-flight publish cannot lose blobs) and manifests past retention.
- **Edge caching and header hygiene (2026-12-07).** Anonymous `GET /api/v1/...` responses are cached for 30 s at the edge (`caches.default`); cached responses are served `no-store` so the zone's 4 h browser TTL never reaches clients, and authenticated requests are never cached. Proxied responses drop upstream infrastructure headers (`server`, `x-railway-*`, `x-hikari-trace`, `via`, `x-powered-by`), and proxied requests ask the origin for identity bytes so the cached body is encoding independent.
- **Edge delivery streams the export (2026-12-07).** Static pages are published as content-addressed releases (blobs + immutable manifest + one atomic `current.json` pointer) served by a Cloudflare Worker from R2 on `hiraeth.meillaya.com`; `hiraeth edge-publish` renders straight into the release (`SiteSink` + `ReleaseSink`), so the ~126 MB staging tree and its container page cache no longer exist. The origin is locked to edge-only requests with a rotated shared-secret header, rejects protocol-relative proxy paths, and keeps `/health`/`/ready` open for platform checks. A boot publish of unchanged content now takes ~3.5 s with zero blob uploads.
- **Publisher, cover, search, and performance remediation (2026-12-06).** Publisher pages now load only the 24 books they render and the publisher index restores cached cover thumbnails. The cover policy compares publication dates across paperback, hardcover, and ebook so a newer reissue replaces older print artwork; legacy `variants_json` `path` rows and filesystem thumbnail paths are read correctly. Search-dialog rows use real 200 w cover variants, and book pages embed an 8-book pool that is shuffled per visit. Static delivery defaults on with a bounded ETag/gzip cache, DB reads use a four-connection pool and bulk book loading, the publisher API streams its edition array instead of building the whole JSON tree, and the response cache is byte-bounded.
- **The runtime is pure Rust.** `hiraeth` (axum + SQLite) owns the public pages, `/api/v1`, admin/ops, covers, export, and publish; `hiraeth worker` owns canonical jobs and provider scheduling; `hiraeth-fetchd` replaces the Python sidecar with manifest-driven adapters, HMAC-authenticated HTTP, SSRF policy, and Obscura for the two stealth providers. There is no Elixir, Phoenix, Ash, Python, Postgres, Oban, LiveView, Node, or ImageMagick runtime.
- Public delivery is static-first: `hiraeth export-site` renders 7,583 pages in 1.7 s with a SHA-256 manifest and dictionary-compacted `catalog.json`; `publish-r2` uploads only changed objects. Contributor detail pages stay on the dynamic origin while remaining in the sitemap.
- SQLite is the canonical store: 8 KiB pages, `STRICT` tables, UUIDv5 ids, zstd-compressed cold data, and no duplicated public payload table. The Postgres→SQLite migration preserves PostgreSQL UUIDs, contributor order, and all 7,565 public payloads exactly; the migrated file is 39,976,960 B.
- Covers use a Rust pipeline: newest-print policy, content-addressed cache, 200/400/800 WebP+JPEG variants, local/R2 stores, bounded work queues, and an auth-gated purge route.
- Ingestion is manifest-driven and review-first: provider sync, HMAC fetchd calls, snapshots, validation findings, staged candidates, explicit approve/reject/ignore/override/tombstone actions, append-only ledger/audit/provenance, and a lease-based worker.
- Governance is unchanged: official-source allowlists, publisher provenance, cover policy, takedown handling, missing-field visibility, and no fabricated metadata.

### Removed

- The Elixir/Phoenix/Ash application (`lib/`, `test/`, `config/`, Mix tooling), the Python/FastAPI/Scrapling sidecar, Postgres migrations, Oban jobs, LiveView, the LiveView client bundle, ImageMagick, devenv/flake tooling, and `docs/`.

### Added

- `hiraeth-migrate`, `hiraeth-fetchd`, `hiraeth-covers`, `hiraeth-ingest`, and `hiraeth-render` crates; `bench/EVIDENCE.md` records the migration, export, API/DOM parity, fetchd canary, and byte/memory measurements.

### Added

- Responsive public covers: cache writes generate 200/400/800px WebP and JPEG variants with content-hashed filenames, public reads carry them through the typed `Cover` projection, and cards/shelves/heroes render `<picture>` + `srcset`. Variants are served `immutable`, uploaded/downloaded through R2, and backfilled by `CoverVariantBackfillWorker` or `mix hiraeth.covers.sync --variants`.
- Static publisher directory and press dossiers through `HiraethWeb.CatalogPageController`, plus generated `/sitemap.xml` and `/robots.txt` from the public read model.
- Authenticated candidate-review console at `/admin` (approve, reject, ignore, and normalized-metadata overrides with operator/timestamp/note audit) behind `HIRAETH_ADMIN_USERNAME` / `HIRAETH_ADMIN_PASSWORD`; `/ops` remains read-only.
- Hosted CI (`.github/workflows/ci.yml`) with Elixir gate, sidecar pytest/ruff/pyright/audit, and Playwright responsive + axe-core accessibility lanes; `scripts/qa/accessibility_screenshots.mjs` fails on serious or critical WCAG A/AA violations.
- A Railway staging environment and a separate production `worker` service running `HIRAETH_SERVICE_ROLE=worker` with `PHX_SERVER=false` and no public domain.
- Hiraeth design system: canonical tokens in `assets/css/tokens.css`, the component layer in `assets/css/hiraeth.css`, the self-hosted Archivo variable font, and a formal responsive specification in `design/index.html` (tokens, type scale, breakpoint matrix, component contracts, and acceptance checklist).
- Browser-local shelf: `/shelf`, the header Shelf dialog, per-record Save to shelf toggle, same-origin cover snapshots in `hiraeth-shelf-v1`, cross-tab sync, and plain-text export. The shelf is documented as a formal component contract in `design/index.html` and implemented in `assets/js/shelf.js`.
- Book-page "more from" tray: a bounded four-record, same-press suggestion read (`Hiraeth.Catalog.PublicWorks.more_from_publisher/3`) that excludes the current record and links to the press dossier.
- Header/footer and legibility polish: the Menu disclosure is anchored to the header with 44px rows and Escape/link-click close, the footer navigation stays visible below 900px, the hero caption wraps without clipping, functional micro-type is floored at 10–11px, and duplicate footer counts are gone.
- `scripts/qa/design_screenshots.mjs` captures every public surface (including `/shelf`) at ten acceptance widths (320–1440px) and fails on horizontal overflow, sheet inset drift, or header-mode drift.
- A materialized public read model (`catalog_public_works`, one encoded book payload plus indexed filter/sort/search columns) built by `Hiraeth.Catalog.PublicWorkProjection` and `Hiraeth.Oban.PublicProjectionWorker`. `Hiraeth.Catalog.PublicWorks` reads it; `HiraethWeb.PublicCatalog` keeps its existing API and switches with `HIRAETH_PUBLIC_READ_MODEL`.
- Static delivery for the home, book, collection, and contributor surfaces through `HiraethWeb.CatalogPageController`, with an ETS page cache, ETags, conditional 304s, and a projection watcher for invalidation. Browse and search remain LiveView.
- `HIRAETH_SERVICE_ROLE` (`all`/`web`/`worker`) splits supervision: web serves HTTP and the watcher, worker runs Oban and projection/cover jobs, and `all` remains the local/test topology.
- `/ops`, a BasicAuth-protected read-only projection/ingestion/cover health page, and `Hiraeth.Release.migrate/0` for release-time migrations.
- Native `<details>` mobile menu and static shell links so controller-rendered pages work without a LiveView socket.
- `HiraethWeb.CatalogText` is the single web-boundary text cleaner: it strips publisher WordPress/Shopify markup, shortcodes, and HTML entities, collapses whitespace, and provides the placeholder-name guard used to suppress names such as `Unknown contributor`. Book cards, records, and home copy render through it.
- `scripts/qa/live_screenshots.mjs` regenerates the README gallery from the deployed site. It captures home, browse, book, publishers, press, collections, collection, contributors, and search, writes `docs/screenshots/routes.json`, and uses versioned `hiraeth-*.png` filenames so GitHub cannot keep serving a legacy image from an unchanged URL.
- R2-backed public cover storage. `Hiraeth.Covers.Store` has local and S3 implementations, cache writes upload originals and thumbnails, purge deletes both copies, and `mix hiraeth.covers.upload` backfills a bucket from the local cache.
- `/covers/cache/*path` proxy for local misses. It validates the path, checks the cover is still public in the database, fetches from R2, writes the local cache atomically, and serves the bytes with the same same-origin URL.
- `Hiraeth.Covers.CachePruner` and `HIRAETH_COVER_CACHE_MAX_BYTES` (default 1 GiB) bound the local working set.
- `Hiraeth.Oban.CoverBackfillWorker` fills cover assets that a seed or import created without a cached original. Production enqueues it once at boot behind `HIRAETH_COVER_BACKFILL_ON_BOOT` (default true, independent of the ingestion kill switch because it never ingests catalog data), and it is scoped to missing assets, so it is a no-op when coverage is complete.
- Secure sidecar mode: the production image requires `HIRAETH_SIDECAR_TOKEN`, loads provider manifests from `/app/manifests`, ignores caller-supplied host policy, and rejects unsigned or stale data requests with a typed `unauthorized` error. Phoenix signs fetch, scrape, and detail bodies with an HMAC-SHA256 over the timestamp and raw body.
- `RecordCandidate.applied_at` and the `mark_applied` action, migration `20261031170000_add_record_candidate_applied_at.exs`. `ApplyCandidates` sets the marker after the importer commits.
- `sidecar/manifests/` build copies and `scripts/catalog/sync_sidecar_manifests.sh`; `tests/test_manifest_sync.py` fails when the copy and the governed source differ.
- Typed public boundary: every public catalog read shape is a `Hiraeth.Catalog.PublicProjection` struct with a `t/0` type, built through strict, idempotent builders that reject unknown keys. `HiraethWeb.PublicCatalog` and `Hiraeth.Ingestion.SidecarClient` now carry `@spec` for every exported arity. `test/hiraeth/public_api_contract_test.exs` fails the fast lane when a public function or projection loses its type.
- Versioned read-only JSON API at `/api/v1` for books, editions, publishers, series, contributors, and the served OpenAPI document. The contract is OpenAPI 3.0 generated from controller operations and schema modules, every endpoint response is validated against it in tests, and the route contract test pins the exact path list. Reference: `docs/api/v1.md`.
- Working `title`, `author`, and `recently_added` orderings for book pages and catalogue URLs.
- `docs/` tree with the API reference, the typed boundary design note, the scalability and operations research, and this audit's findings.
- `mix hiraeth.real_catalog.seed_provider --provider <slug>` as the per-provider recovery path. Loads `priv/catalog_sources/real_publishers/<slug>.json`, validates against the provider manifest when one is checked in, creates an `ImportRun`, and delegates to `Hiraeth.RealCatalog.Importer.seed_provider!/3`. Each provider runs in its own `Ash.transact`, so a single failure does not poison the rest of the corpus. Use this when the whole-corpus `priv/repo/seeds.exs` aborts midway through one provider.
- `config/dev.exs` now honors `DATABASE_URL` when set, so `railway run -- mix ...` from a developer machine reaches the Railway Postgres without needing to override `DATABASE_HOST`/`DATABASE_PORT`/`DATABASE_USER`/`DATABASE_PASSWORD` individually. Standalone localhost defaults are preserved when `DATABASE_URL` is unset.
- `priv/test_lanes.exs` is the single source of truth for the slow/full_catalog/integration/performance/browser/public_catalog_full cost-tag list. `mix test.fast`, `mix test.full`, and `mix ci` all derive their `--exclude` / `--include` flags from this file. Contract test: `test/hiraeth/mix_alias_contract_test.exs`.
- `test/hiraeth/dev_database_url_override_test.exs` now uses `Config.Reader.read!/2` to evaluate `config/dev.exs` for the `:dev` env, so the three config-eval assertions run in ~30 ms instead of spawning a `mix run` subprocess per case.
- Self-hosted OFL fonts (Newsreader, Archivo, Space Grotesk, Space Mono) with `@font-face` rules and license/provenance documentation under `priv/static/fonts/`.
- Static Hiraeth page prototypes under `design/` (home, browse, book, press, publishers, series, shelf) as reference compositions; the production implementation is the Phoenix LiveView app.
- Per-provider `cadence_hours` on provider manifests and `ProviderSource` (default 24h) with manifest validation and backfill.
- Weekly scheduled cover cache refresh and provenance audit workers on the idle `:covers` and `:audit` Oban queues.
- README pointer to the "Autonomous catalog updates" ops runbook section for what runs when, the kill-switch, and rollout order.
- Hiraeth identity assets: the outlined wordmark replaces the text brand in the public header, footer, and admin shell; SVG and ICO favicons, an Apple touch icon, and a web app manifest are linked from every page head.

### Changed

- Cover uploads reconcile with the durable store first. A HEAD compares size and ETag, so repeat cache passes and the weekly sweep skip byte-identical originals, thumbnails, and variants instead of re-uploading them.

- The public read model is the only public read path. The legacy canonical-query fallback and the `HIRAETH_PUBLIC_READ_MODEL` switch are gone; imports, seeds, and cover changes refresh `catalog_public_works` through the projection worker, and tests rebuild it explicitly after direct Ash fixtures.
- Publisher/directory and series queries are set-based on the read model (one cover-sample and one series-books query) instead of a per-row query, and the projection rebuild runs `ANALYZE` so search plans stay current.
- Public search rejects punctuation-only queries and uses full-text only for one- and two-character terms, avoiding a full-table ILIKE scan on every keystroke.
- The public browser UI is rebuilt: a single paper sheet on a sage ground, Newsreader display type with Archivo interface text, a featured-forthcoming homepage hero, a four-title recent/forthcoming shelf, filter-tray browse, book records, press dossiers, collection shelves, contributor directory, and search. The dark theme toggle and its palette are retired; Hiraeth is light-only. Tokens live only in `assets/css/tokens.css`; the component layer is `assets/css/hiraeth.css`, and the formal spec is `design/index.html`.
- The contributor directory suppresses placeholder contributor rows (`Unknown contributor`, `Unknown author`), and public bylines omit those placeholder names. The underlying provenance rows are retained for audit.
- README screenshots are versioned (`docs/screenshots/hiraeth-*.png`) and the capture set now covers all nine public surfaces. The rename is deliberate: GitHub's raw image cache can serve an old image from a reused path even after the file changes.
- Public catalogue pages now read the derived read model by default once `HIRAETH_PUBLIC_READ_MODEL=on`; legacy canonical queries remain available as the rollout fallback.
- The frontend drops the retired dark-theme JS and Space Grotesk/Space Mono fonts; Newsreader and Archivo are the only shipped families.
- The public UI and repository now use Hiraeth naming only: `assets/css/hiraeth.css` is the component layer, the reference prototypes live at `design/home.html`, `browse.html`, `book.html`, `press.html`, `publishers.html`, `series.html`, and `shelf.html`, README captures are `docs/screenshots/hiraeth-*.png`, and the footer reads "Hiraeth, YYYY". The former edition name is gone from code, copy, and docs.
- The homepage hero is now the nearest forthcoming book with a displayable cover, and the four cards beneath it are sampled per visit from recent or forthcoming books. Subscriptions, bundles, gift cards, and merchandise are excluded from both the hero and the cards by a single candidate rule in `HiraethWeb.PublicCatalog`.
- Public cover selection is centralized in `Hiraeth.Covers.Policy` for every read path. A work shows exactly one cover, owned by one edition: the newest displayable print cover wins (so a reissue replaces the retired cover, including a publisher "cover coming soon" image), with a newest non-print cover as the fallback for ebook-only works. The rule is evaluated at read time, so changing it never refetches cached covers.
- Provider manifests can declare a canonical print cover listing with `cover_source` (`{"endpoint": "...", "match": "title"}`). The Squarespace adapter sources print products' covers from that listing and keeps a non-print cover only as a digital-only fallback; the read policy still renders the print cover whenever the work has one. Tilted Axis Press now sources print covers from `/shop?category=print`; the rule is generic, so another split-format provider only needs a manifest declaration.
- The cover cache no longer depends on a Railway volume. The Docker image keeps a bounded ephemeral directory, and the durable copy lives in R2 when `HIRAETH_COVER_STORE=s3`. The bucket is private, so images stay proxied through Phoenix and the `img-src 'self'` CSP is unchanged.
- `DiffCandidates` only treats applied candidates as the baseline, so a run that fails before apply cannot make the next run classify its records `unchanged`. Scheduled auto-approval drops `unchanged` because those rows are never applied.
- Sidecar data requests are signed and the production image refuses to start without a token and manifests. Both Phoenix and the sidecar must set `SCRAPLING_SIDECAR_TOKEN`; `.env.example` marks it required.
- Dependencies updated to the latest stable releases within their major versions: Ash 3.37, AshPostgres 2.15, Bandit 1.14, Mint 1.11, LiveView 1.2.13, PlugCrypto 2.2.1, Decimal 3.2. `mix hex.audit` reports no advisories. Ash 3.37 requires an explicit `default_string_length_count`, set to `:codepoints` so Elixir and Postgres count the same way.
- Provider source identity is now the bare provider slug everywhere, matching the registry backfill. The lazy registration paths in `RunState` and `CoverCandidateRun` store the checked-in manifest path instead of a source URL, and the scheduler skips a source whose manifest is not a readable local file before it can consume a dispatch slot.
- The ingestion worker declares a 45-minute timeout and Oban runs `Oban.Lifeline` with a one-hour rescue window, so a deploy cannot leave a job executing forever behind the provider's unique key.
- The post-ingestion audit phase no longer fails an already-applied run. Audit findings and write errors are recorded on the run, and the catalog work stands.
- The local standalone Postgres cluster, log, and socket live under the gitignored `tmp/` tree, so a checkout on an external volume keeps database writes off the system disk. `HIRAETH_PGDATA` still overrides the path.
- The sidecar maps transport failures by exception type, returns a typed `internal_error` for unexpected failures instead of a bare 500, and regenerates its reviewed OpenAPI snapshot.
- The real-corpus importer (`Hiraeth.RealCatalog.Importer`) was rewritten from per-record `Ash.create!` round-trips to a two-phase bulk pipeline: per-dataset row precompute keyed by natural identity (first-wins dedupe, no precomputed ids), then per-table `Ash.bulk_create` upserts (per-resource `upsert_identity` + minimal `upsert_fields {:replace, identity_keys}`, never `:replace_all`) inside one transaction per dataset, with per-row `Ash.update!`/`destroy!` only for actual sync/prune diffs. Measured post-bulk: per-seed full-corpus seed ~50-160s locally (102.7s + 50.2s per dataset pass, down from multi-minute per-record seeds), 162.3s end-to-end, well under a 300s envelope.
- Mix aliases collapsed to `gate` (single fast blocking gate), `ci` (full lane), `test.fast`, and `test.full`; the Makefile `verify` chain slimmed to `audit-provenance verify-summary qa-pack`.
- Frontend correctness is verified by the LiveView and route logic test suites under `test/hiraeth_web/`. The Playwright capture scripts in `scripts/qa/` are on-demand design/README tooling, not a `mix gate` browser lane.
- Local development runs the nix-profile toolchain directly with the standalone Postgres helper in `scripts/dev/ensure_postgres.sh`; the devenv files remain dormant groundwork. The root and `sidecar/Dockerfile` remain the production runtime boundary.
- Sidecar `base_url` config de-duplicated: the default lives in `config/config.exs`, dev/test inherit it, and `config/runtime.exs` reads `SCRAPLING_SIDECAR_URL`.
- `.gitattributes` language classification refreshed: the language bar now reflects app code; governed corpora, resource snapshots, fixture data, lockfiles, vendored JS, and the `design/` spec/prototypes are excluded via linguist attributes. `design/**` is marked `linguist-documentation`, not application source.

### Fixed

- Nested query parameter shapes such as `?q[a]=b` no longer raise inside the catalog LiveViews; only scalar filter values are accepted.
- A page number beyond the database integer range no longer raises `DBConnection.EncodeError`; the page is capped before the SQL offset is built.
- The publisher and contributor cache no longer stores negative lookups, so arbitrary slugs cannot grow `:persistent_term` without bound.
- `/ready` bounds its connect timeout as well as its receive timeout.
- `Plug.Parsers` no longer accepts multipart bodies and caps request bodies at 100 KB.
- `SourceLedgerEntry` is append-only again: the `:update` and `:destroy` actions are gone.
- `SidecarClient` returns a typed error for a non-object success body and raises a named error when the sidecar base URL is missing.
- The CSP is no longer exempted from Sobelow, and `test/hiraeth_web/security_headers_test.exs` asserts the header.

### Removed

- `HIRAETH_PUBLIC_READ_MODEL`, the legacy `PublicCatalog` canonical-query branches, `PublishersLive`, and the static `priv/static/robots.txt` file (the route is now generated).
- Unrouted page scaffold, Swoosh/Mailer, and the dev-only mailbox route.
- `Hiraeth.Search` domain, the Imports CSV workflow (including its tables via a drop migration), and the never-enqueued `SourceSnapshotReplayWorker`.
- `compose.yaml` and every Compose reference; devenv owns local, Dockerfiles own production.
- The dead `scripts-tests` CI lane (`deep.yml`) and the root `pyproject.toml` that drove it; the catalog-generator pytest suite under `tests/scripts` is retired.
- The original `docs/` directory and every dangling `docs/*.md` reference (tests, Makefile, README, AGENTS.md, CI comments, covers guide). A new `docs/` tree now holds the API reference, architecture notes, and audit; the dev/qa/ops scripts are recreated from scratch as part of the devenv-end-to-end restore.
- GitHub Actions: deleted `.github/workflows/ci.yml` and `.github/workflows/deep.yml` and disabled Actions on the repository; verification is local-only (`mix gate`, `mix ci`, `make verify`) until a replacement is designed.
- ExCoveralls and the 86.1 coverage floor: `coveralls.json`, the `excoveralls` dependency, the `test_coverage` project config, the Makefile `coverage` target, and the coveralls gate in `scripts/qa/perf/measure_gates.sh`.
- The opt-in `:nightly` test lane: `nightly_tags` in `priv/test_lanes.exs`, the `test_helper.exs` default exclusion, the nightly contract assertions in `mix_alias_contract_test.exs`, and the three full-corpus `@tag :nightly` tests.

## [1.0.0] - 2026-08-05

### Added

- Tiered verification gates: fast local blocking gate (`mix gate`), parallel CI static + fast-test jobs, and a deep verification lane (dialyzer, coverage, full suite, LiveView/route logic tests, ingestion drills, sidecar pytest, release image builds).
- Static analysis and coverage tooling: Credo strict, Dialyzer (with persisted PLT), Sobelow, ExCoveralls with a coverage floor, and `mix quality` / `mix ci` aliases.
- Dependency security gates: `hex.audit` in CI and `uv audit` for the sidecar; patched vulnerable Elixir dependencies.
- Python quality gates for the sidecar: ruff (lint + format), pyright basic check, and wiring of the orphaned `tests/scripts` suite into CI.
- Root `.editorconfig` covering Elixir, Python, shell, JS, YAML, and JSON.
- Production runtime hardening: `config/runtime.exs` requires `PHX_HOST`, `SCRAPLING_SIDECAR_URL`, and `LIVE_VIEW_SIGNING_SALT` in prod, with JSON logging via `logger_json` and a validated `LOG_LEVEL`.
- Secure session cookies (`secure` flag + `encryption_salt`) and a compile-time gate that drops the RequestLogger plug in prod.
- `/health` excluded from `force_ssl` and a prod `require_sidecar` readiness flag so Railway healthchecks pass while `/ready` stays the operator probe.
- Content-Security-Policy on the `:browser` pipeline (self-contained page contract, no remote resources).
- Release artifacts: explicit `releases` config in `mix.exs`, a root multi-stage Dockerfile, a hardened sidecar Dockerfile (pinned base, non-root user, healthcheck, no dev extras), and a CI `release-build` gate.
- Ops tooling: `scripts/ops/db_backup.sh` and `scripts/ops/db_restore_drill.sh` with Makefile targets and live-DB/prod-URL guards.
- `.env.example` completed with required/optional markers and a parity contract test that derives the required set from `config/runtime.exs`.

### Changed

- `config/runtime.exs` prod branch now raises on missing required environment variables instead of silently defaulting.
- Sidecar `httpx` moved from dev extras to runtime dependencies so the hardened image boots; `apify_fingerprint_datapoints` pinned to keep browser fingerprint data compatible with the base image's Scrapling.
- Makefile `bootstrap-check` and `qa-pack` no longer depend on `.omo` files; `test-ingest` no longer fabricates a JUnit report.
- `compose.yaml` Phoenix template references the committed root Dockerfile.
- `docs/production-operations.md` resolves the six runtime decisions for Railway (private networking, backups, memory, healthchecks, pre-deploy, rollback) while preserving the Docker-boundary language.

### Fixed

- `RealCatalogSourceManifestTest` made tolerant of environment differences (empty snapshot dir on clean checkouts no longer fails).
- Remaining Dialyzer `pattern_match` findings in the scrape Mix tasks.
- Makefile `.PHONY` colon escaping for the `gates:measure` target.

### Security

- Patched vulnerable Elixir dependencies (Phoenix, Plug, Mint, hpax, Bandit, Postgrex, Swoosh, ymlr, Ash) via a single `mix deps.update`.
- Sobelow findings satisfied; `hex.audit` and `uv audit` gates added.
- Content-Security-Policy added; secure session cookies; RequestLogger gated off in prod.

### Removed

- Admin surface removed: admin routes, module layer, auth domain, migration, invite task, test suites, browser-QA/adversarial admin tags, and README/AGENTS references.
- Stale root `worklog.md` archived to `docs/history/worklog-2026-06.md`.
- Local `priv/repo/structure.sql` dump ignored (untracked artifact).

### Docs

- `docs/cleanup-policy.md` authorizes the four named cleanup exceptions.
- `docs/production-readiness.md` aligns the tiered gate docs and operator entrypoints table with the actual CI jobs and Mix tasks.
- `docs/production-operations.md` resolves runtime decisions for Railway.

## [0.1.0] - 2026-08-05

### Added

- Initial release of Hiraeth, a Phoenix LiveView + Ash discovery catalog for curated independent publisher books.
- Canonical work/edition catalog graph with Ash resources, actions, and policies (`lib/hiraeth/catalog`).
- Provenance-aware ingestion: provider runs, source snapshots, record candidates, diffs, quarantine, replay, and ingestion events (`lib/hiraeth/ingestion`).
- Deterministic real-catalog corpus: dataset, policy gates, validator, and importer (`lib/hiraeth/real_catalog`).
- Oban-backed autonomous ingestion phases: plan, fetch, normalize, validate, diff, cover-cache, apply, audit, quarantine, replay, and retention cleanup.
- Private-by-default Python sidecar (FastAPI + Scrapling) with strict CORS, typed errors, contract snapshots, and URL validation.
- Local-cache-only public cover display with typographic fallbacks for unsafe or missing covers.
- Public LiveView catalog surface: `/browse`, `/search`, `/publishers`, `/series`, `/contributors`, and book detail pages.
- Operator Mix tasks for ingestion, scraping, cover caching, and provenance audits.
- Production docs: contracts, cleanup policy, operations, readiness, and provenance/cover policy.
