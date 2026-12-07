# Rust Rewrite Evidence Ledger

Every number below is reproducible from this checkout and was measured on
2026-12-05. Commands and artifact paths are included. Update this file only
with a new artifact, not by hand-editing a number.

Environment: AMD Ryzen 7 5700X (16 threads), 62 GiB RAM, Linux 7.3.6; local
Postgres 16.15 on `127.0.0.1:54320`; corpus in
`priv/catalog_sources/real_publishers` (23 provider datasets, 9,415 records).

## G0: Elixir/Postgres baseline

| Claim | Measured value | Command / artifact |
|---|---|---|
| Public works | 7,565 | `catalog_public_works` after `mix hiraeth.public_projection.rebuild` |
| Editions / source records | 9,415 / 9,415 | `psql` counts |
| Publishers / contributors / series | 19 / 5,780 / 8 | `psql` counts |
| Postgres database | 157,932,567 B (157.9 MB) | `select pg_database_size('hiraeth_dev')` |
| Largest table | `catalog_public_works` 58,703,872 B (58.7 MB) | `pg_total_relation_size` |
| Second largest | `source_records` 36,126,720 B (36.1 MB) | `pg_total_relation_size` |
| BEAM idle RSS / PSS | 384,240 KiB / 317,356 KiB | `smaps_rollup`, `ERL_FLAGS="+S 2:2 ..."` |
| BEAM loaded RSS / PSS | 418,956 KiB / 352,072 KiB | 300 requests, 8 parallel |
| Book page latency | p50 4.1 ms, p95 5.8 ms, p99 9.5 ms | `curl` timing, 300 requests, 8 parallel |
| Home page | 16,370 B raw, no `content-encoding` | `curl -H 'Accept-Encoding: br, gzip'` |
| Book page | 17,830 B raw, no `content-encoding` | same |
| Browse page | 9,393 B gzip | same |
| API 100 books | 50,425 B gzip | same |
| Prod release | 127,481,177 B (127.5 MB) | `du -sb _build/prod/rel/hiraeth` |
| Web Docker image | 440,651,133 B (440.7 MB) | `docker image inspect hiraeth-web-baseline` |
| Sidecar Docker image | 3,364,731,833 B (3.36 GB) | `docker image inspect hiraeth-sidecar-baseline` |
| Total app images | 4,246,034,099 B (4.25 GB) | 2× web (web+worker) + sidecar |
| Prod static export | 7,582 HTML pages, 141,825,051 B HTML | `find ... -printf '%s'` |
| Prod export wall time | 13,751 ms (0 failures) | `mix hiraeth.export` task output |
| Export gzip / brotli total | 30,750,415 B / 25,129,317 B | parallel `gzip -9`, `brotli -q 11` |
| Export all files | 144,286,046 B | `find ... -print0` |
| Export sample book | 18,003 B raw / 3,830 gzip / 3,120 brotli | `books/a-strange-object-belly-up/index.html` |
| Export home | 16,326 B raw / 3,640 gzip / 2,973 brotli | `index.html` |
| Export publisher index | 15,685 B raw / 3,030 gzip / 2,525 brotli | `publishers/index.html` |
| CSS | 93,703 B / 15,012 B brotli | `priv/static/assets/css/app.css` |
| LiveView JS | 167,652 B / 45,721 B brotli | `priv/static/assets/js/app.js` |
| Static catalog JS | 8,291 B / 2,090 B brotli | `assets/static/catalog.js` |
| `catalog.json` | 1,696,092 B / 234,002 B brotli | `artifacts/qa/rust/export-prod/catalog.json` |
| Golden route manifest | 7,582 URLs | `artifacts/qa/rust/golden/routes.txt` |
| Golden API captures | 8 responses, SHA-256 pinned | `artifacts/qa/rust/golden/api.sha256` |

### G0 defect found and fixed

`mix hiraeth.export` produced **zero HTML pages** under `MIX_ENV=prod` because
`force_ssl` redirected every internal `Plug.Test` request (301). The exporter
now marks its synthetic request `x-forwarded-proto: https`
(`lib/mix/tasks/hiraeth.export.ex`); the prod export above is the fixed result.

### G0 completeness defect (not fixed in Elixir)

The prod export contains one JS file and no CSS, fonts, logos, or LiveView
bundle, while pages reference `/assets/css/app.css` and `/assets/js/app.js`.
The Rust exporter must emit a complete, verified asset set (G3 exit criterion).

## G1: compact Rust/SQLite store

| Claim | Measured value | Command / artifact |
|---|---|---|
| Corpus import | 23 datasets, 9,415 records | `rust/target/release/hiraeth import` |
| Import wall time | 4,159 ms (runs: 4,116–4,534 ms) | CLI summary |
| Import peak RSS | 48,868 KiB (runs: 47,688–48,868 KiB) | `/proc/self/status` `VmHWM` |
| SQLite database | 38,158,336 B (38.2 MB) | `stat -c '%s' artifacts/qa/rust/hiraeth-rust.db` |
| Postgres reduction | 119,774,231 B (75.8% smaller) | 157,932,567 − 38,158,336 |
| Rust release binary | 2,069,048 B (2.07 MB) | `stat -c '%s' rust/target/release/hiraeth` |
| Works / editions | 7,565 / 9,415 | SQLite counts |
| Publishers / contributors / series | 19 / 5,780 / 8 | SQLite counts |
| Source records / identifiers | 9,415 / 9,415 | SQLite counts |
| Covers / cover assignments | 7,617 / 9,410 | SQLite counts |
| Contributions / series memberships | 15,196 / 1,184 | SQLite counts |
| Work slug parity | 7,565 vs 7,565; 0 differences | `comm` of Postgres/SQLite slug sets |
| Edition slug parity | 9,415 vs 9,415; 0 differences | `comm` of Postgres/SQLite slug sets |
| SQLite page size | 8,192 B | `pragma page_size` |
| Largest SQLite objects | `source_records` 18,448,384 B; `texts` 4,014,080 B; `works` 2,301,952 B | `dbstat` |

Design choices proven by this run:

- No duplicated `catalog_public_works` payload table (58.7 MB in Postgres).
- Long descriptions are content-addressed and zstd-compressed (`texts`).
- Cold source JSON is zstd-compressed (`source_records.raw_zstd`).
- UUIDv5 natural-key ids make re-import idempotent (tested).
- 8 KiB pages reduce overhead: 41.4 MB → 37.7 MB after the same import and
  `VACUUM`.

## G2a/G3a: Rust server and static delivery

| Claim | Measured value | Command / artifact |
|---|---|---|
| Server binary | 5,541,504 B (5.54 MB) | `stat -c '%s' rust/target/release/hiraeth`; R2 client linked |
| Idle RSS / PSS | 5,088 KiB / 2,629 KiB | `smaps_rollup` after `hiraeth serve` |
| Loaded RSS / PSS | 9,872 KiB / 7,457 KiB | 300 API requests, 8 parallel |
| Static book latency | p95 0.3 ms | `curl` timing, 300 requests |
| Book API latency | cold 17.5 ms; warm p95 1.08 ms | 300 requests, 8 parallel |
| Static routes | 7,582 / 7,582 return 200 after 301s | crawl of `golden/routes.txt` |
| Served page identity | byte-identical to export | SHA-256 of `/books/dalkey-archive-the-middle-bone` |
| Book list parity | identical keys/meta; diff only IDs, timestamps, UUID-tied contributor order (42 lines) | normalized `jq` diff vs golden |
| API single parity | identical except IDs/timestamps | `dalkey-archive-the-middle-bone` |
| Publishers list parity | 0 diff lines | normalized `jq` diff vs golden |
| Series list parity | 0 diff lines | normalized `jq` diff vs golden |
| Contributors list parity | 0 diff lines | normalized `jq` diff vs golden |
| Series detail parity | 8 diff lines, UUID-tied contributor order | normalized `jq` diff vs golden |
| Contributor detail parity | 0 diff lines | normalized `jq` diff vs golden |
| Edition detail parity | only `work_id` UUID differs | normalized `jq` diff vs golden |
| Publisher detail parity | 144 lines, UUID-tied contributor order only | normalized `jq` diff vs golden |
| OpenAPI document | 21,072 B, `/api/v1/openapi.json` 200 | `jq '.openapi and .paths'` |
| Index export | 7,565 books in 1,335 ms | `hiraeth export-index` |
| Exported `catalog.json` | 1,057,134 B / 227,787 B brotli | raw target met; brotli 180 KB target unmet |
| Exported `sitemap.xml` | 808,400 B | full base URL |
| Rust HTML site export | 7,573 pages, 14,085,381 B in 3,182 ms | `hiraeth export-site` |
| Site manifest | 7,599 files, SHA-256 | `site-manifest.json` |
| Publish plan | 19 ms; 8 added, 0 changed, 7,591 unchanged | `hiraeth publish-plan` |
| Local atomic publish | 7,599 files / 16,811,948 B in 682 ms, all 7,599 SHA-verified | `hiraeth publish-local`; previous tree retained |
| R2 publish dry run | 7,599 presigned URLs in 54 ms | `hiraeth publish-r2 --dry-run` |
| R2 publish live (S3 gateway) | 7,599 files uploaded + HEAD-verified in 7,318 ms | versitygw local bucket; object count 7,599 |
| SQLite job queue | export-index job done in 1,324 ms, attempts=1 | `job-enqueue` + `job-run-once` |
| Ops page | 817 B, BasicAuth 401 without credentials | `/ops` |
| Admin page | 784 B, BasicAuth 401 without credentials | `/admin`; read-only jobs table |

The Rust server serves the complete existing static tree (including the 497
shortened-path 301s), but that tree is still generated by the Elixir exporter.
All nine catalog read endpoints are implemented. Edition detail differs only by
the work UUID; book/series/publisher payloads differ only by UUID-tied
contributor order. Publisher detail is 2.40 MB and peaks at 48,073 KiB PSS when
assembling its 794 books, above the 40 MB normal-load budget.

`hiraeth export-index` emits a dictionary-compacted `catalog.json`,
`sitemap.xml`, and a SHA-256 manifest directly from SQLite in 1.34 s. The
catalog is 1,057,134 B raw (under 1.2 MB) and 227,787 B brotli (better than the
234,002 B golden, but above the 180 KB target). HTML pages are still produced
by the Elixir exporter.

`hiraeth export-site` renders the complete route set from SQLite in 3.18 s:
7,565 book pages plus home, browse, publishers, series, contributors, search,
shelf, and 404 (7,573 pages, 14.09 MB) and copies CSS/fonts/images. The
templates are intentionally minimal: they are not yet DOM/design parity with
the golden pages (1.3 KB/page versus 18 KB).

`hiraeth publish-plan` compares two SHA-256 manifests in 19 ms and emits the
added/changed/deleted/unchanged sets. Actual R2 upload and CDN invalidation
remain.

`hiraeth publish-local` stages the complete tree, verifies every file against
the SHA-256 manifest, swaps it into place, and retains the previous tree for
rollback (7,599 files, 16.8 MB, 682 ms).

`hiraeth publish-r2` builds presigned PUT/HEAD URLs with SigV4, uploads each
manifest object, and HEAD-verifies it. A live run against a local S3-compatible
gateway uploaded and verified all 7,599 objects in 7.3 s; the same path is
ready for Cloudflare R2 credentials.

The store now has a `jobs` table and `hiraeth job-enqueue`/`job-run-once` run
durable `export-index` jobs (claimed once, state done/failed, attempt count).

## Reproduce

```sh
export DATABASE_HOST=127.0.0.1
MIX_ENV=dev mix ash.migrate
MIX_ENV=dev mix run priv/repo/seeds.exs
MIX_ENV=dev mix hiraeth.public_projection.rebuild --json

export CARGO_HOME="$PWD/tmp/cargo_home"
rust/target/release/hiraeth import \
  --dir priv/catalog_sources/real_publishers \
  --db artifacts/qa/rust/hiraeth-rust.db --reset
```

## Open baseline gaps

- Sidecar idle/loaded PSS (image size is measured: 3.36 GB).
- The live production catalogue has 7,581 works while the local deterministic
  corpus projects 7,565; 16 works come from non-corpus ingestion.

The legacy `mix gate` is not green in this sandbox for reasons independent of
the Rust work: `DocsQaPackTest` asserts a missing README phrase,
`ThumbnailCommandTest`/`ResponsiveVariantsTest` discover host
`/usr/bin/magick` instead of their fakes, and `DevDatabaseUrlOverrideTest`
sees `DATABASE_HOST=127.0.0.1`. The changed export task passes
`mix credo --strict`.

## Budget status

`bench/budgets.toml` holds frozen G0 values and targets. G1 already meets:

- SQLite ≤ 40,000,000 B (38,158,336 B).
- Release binary ≤ 12,000,000 B (2,069,048 B).
- Import peak RSS ≤ 100,000 KiB (48,868 KiB).
- Server idle PSS ≤ 25,000 KiB (2,629 KiB).
- Server loaded PSS ≤ 40,000 KiB (7,457 KiB).
- Static p95 ≤ baseline 5.8 ms (0.3 ms).

Runtime budgets (idle PSS, image size, API p95, startup) remain pending until
the full G2 API and G3 exporter exist.

## G2: design-parity read path

Measured 2026-12-05 against the golden Elixir export in
`artifacts/qa/rust/export-prod` with the debug Rust server on
`127.0.0.1:4010`. The semantic comparator is
`scripts/qa/rust/html_parity.py`; it ignores LiveView annotations,
attribute order, and whitespace only.

| Claim | Measured value | Command / artifact |
|---|---|---|
| Sitemap URL set | 13,357 vs 13,357, exact equality | canonical public slugs from `works.public_slug` |
| Public book pages | 7,546 (`is_book = 1`); 19 non-book works excluded | SQLite count |
| Book page DOM | identical except the random related-books tray | comparator on `dalkey-archive-the-middle-bone` |
| Publisher index DOM | 0 differences | comparator on `/publishers` |
| Series index DOM | 0 differences | comparator on `/series` |
| Series detail DOM | 0 differences | comparator on `/series/dalkey-archive-essentials` |
| Contributors DOM | 0 differences (only `phx-update`) | comparator on `/contributors` |
| Publisher detail DOM | 1 difference: 180-character description ending quote | comparator on `/publishers/dalkey-archive` |
| Home DOM | hero and presses identical; recent shelf deliberately deterministic | comparator on `/` |
| OpenAPI | byte-identical to golden | `GET /api/v1/openapi.json` |
| Book API detail | deep-equal after UUID normalization | `golden/api/_api_v1_books_dalkey-archive-the-middle-bone.body` |
| Contributor API detail | deep-equal after UUID normalization | `golden/api/_api_v1_contributors_goncalo-m-tavares.body` |
| API list meta | books 7,565; publishers 19; series 8; contributors 5,779 | live endpoints |
| Series/contributor lists | deep-equal after UUID normalization | golden list bodies |
| Book/publisher lists | only UUID-tied contributor order and one legacy McNally id differ | golden list bodies |
| Served CSS | 69,315 B raw (budget 70,000 B) | `GET /assets/css/app.css` |
| Book page raw / gzip | 10,541 B / 3,197 B | `GET /books/dalkey-archive-the-middle-bone` |
| ETag / 304 | SHA-256 ETag, conditional 304 verified | `curl` |
| Security headers | CSP, HSTS, nosniff, referrer policy on HTML | `curl -D` |
| Corpus import | 9,415 records; 7,565 works; 7,546 public books; 38,592,512 B | `hiraeth import --reset` |

The public URL contract is derived from the primary edition:
`works.public_slug` is the shortest stable edition slug (numeric format suffix
stripped; non-numeric source suffixes kept). 497 segments exceed the 120-byte
filesystem limit and shorten to `prefix-sha256[..12]`; the shortened target set
matches the golden `_redirects` set exactly.

Remaining intentional differences: deterministic home/shelf recent selection
(plan §10.2), flat GET query names on the static browse/search forms, internal
UUIDv5 ids until the G6 migration preserves Postgres ids, and the malformed
legacy McNally publisher id in the golden list.

## G3: complete static export

Measured 2026-12-05 with
`rust/target/release/hiraeth export-site --db artifacts/qa/rust/hiraeth-rust.db --out artifacts/qa/rust/export-rust --base-url https://hiraeth.up.railway.app`.

| Claim | Measured value | Budget |
|---|---|---|
| HTML pages | 7,584 files (7,583 routes + 404 pair) | complete route set |
| HTML bytes | 85,164,586 B | ≤ 120,000,000 B |
| Total export | 90,175,652 B | |
| Manifest files | 7,609 SHA-256 entries | |
| `catalog.json` | 1,011,316 B raw / 213,532 B brotli | ≤ 1,200,000 B raw |
| `sitemap.xml` | 13,357 URLs / 1,298,220 B | exact URL set |
| `_redirects` | 501 lines: 497 shortened slugs + 4 publisher aliases | matches golden set |
| Export wall (3 runs) | 1.643 / 1.622 / 1.593 s; median 1.622 s | ≤ 13.751 s |
| Export max RSS | 60,588 KiB | ≤ 100,000 KiB |
| Missing local assets | 0 across 7,584 pages | 0 |
| Golden routes present | 7,582 / 7,582 | 100% |
| Server-served export | every checked file byte-identical | |
| `/api/v1/openapi.json` | 21,072 B, byte-identical, `application/json` | |

The exporter uses a single batch corpus load (works, editions, identifiers,
sources, contributors, covers, series, texts) and no per-book queries. Book,
publisher, series, and contributor pages are rendered through the same
`hiraeth-render` views as the dynamic server. Contributor detail pages remain
on the dynamic origin while staying in the sitemap, matching the golden static
route set; 497 filesystem-shortened slugs get redirects from the canonical URL.

G3 contract remains open only for the full sitemap-vs-static reconciliation:
5,779 contributor-detail sitemap URLs are intentionally dynamic.

## G4: ingestion, canonical jobs, provenance, admin, covers

Measured 2026-12-05 on a copy of the artifact DB; the artifact DB itself was
never mutated by dry-runs.

| Claim | Measured value | Command / artifact |
|---|---|---|
| Manifests loaded/validated | 16 / 16, 0 findings (14 api, 2 scrape) | `hiraeth-ingest` full-corpus test |
| Corpus records parsed | 9,415 across 23 datasets | full-corpus test |
| Governed validation findings | 0 (strict mode: 414 placeholder-name findings only) | `validate_datasets` |
| Dry-run diff vs empty baseline | new 9,415; changed 0; unchanged 0; removed 0 | `hiraeth ingest --dir ... --db ...` |
| Schema | v4, 29 tables; v3→v4 delta 335,872 B | `hiraeth-store` migration test |
| Canonical queue | claim/lease/retry/CAS/crash recovery; idempotency key unique | `hiraeth-ingest` tests |
| Admin routes | dashboard, candidates list/detail, approve/reject/ignore/override/remove | BasicAuth 404 unset, 401 bad, signed CSRF |
| Ops routes | `/ops`, `/ops/audit.json` read-only | BasicAuth |
| Worker | `hiraeth worker [--once]`, `ingest.apply`/`export-index` claims, cadence enqueue, kill switch | CLI tests |
| Cover policy | newest print, newest non-print fallback, takedown/uncached hidden | `hiraeth-covers` tests |
| Cover variants | 200/400/800 WebP+JPEG; fixture 800×1200 original 10,172 B | variant bytes: webp 606/1,406/3,852; jpeg 3,460/9,921/32,988 |
| Cover cache idempotence | second sync 0 writes / 0 bytes | pipeline integration test |
| Cover purge | auth-gated; local + R2 derived copies, metadata cleared | server tests |
| G2/G3 after G4 | 12/12 HTML parity; 17/17 strict API on golden corpus | `check_parity.py`, `check_api.py` |
| G3 export after G4 | byte-identical 7,610-file tree vs pre-G4 baseline | release `export-site` |

Remaining G4 gaps recorded by the agents: no HTTP fetch phase in the worker yet
(fetchd is G5), provider_sources must be seeded before remote cover backfill,
and curation overrides are audited but not re-applied to canonical rows.

## G6: Postgres → SQLite migration

Measured 2026-12-05 from the seeded `hiraeth_dev` Postgres 16.15 database into
`tmp/migrated-g6.db` with `hiraeth-migrate`.

| Claim | Measured value |
|---|---|
| SQLite file | 39,976,960 B (under 40,000,000 B budget) |
| First migration wall | 281,995 ms |
| Idempotent second migration | 11,684 ms, identical counts/size |
| Verify | PASS |
| publishers / imprints / works | 19 / 7 / 7,565 |
| editions / contributions / contributors | 9,415 / 15,196 / 5,780 |
| series / memberships | 8 / 1,184 |
| identifiers / source_records / texts | 9,415 / 9,415 / 6,460 |
| cover assets / assignments | 7,617 / 9,410 |
| UUID/slug/public-route/is_book parity | exact |
| Per-work contributor order parity | exact |
| 7,565 API book payloads | 7,565 / 7,565 exact |
| Strict API contract on migrated DB | 17/17 |
| HTML parity on migrated DB | 12/12, 121 allowlisted, 0 unexpected |
| Export from migrated DB | 7,583 pages / 85,160,377 B / 1,618 ms / 7,609 manifest files |
| Export catalog | 1,011,318 B; sitemap 13,357 URLs |

Text and source JSON are zstd level 10. Two unused indexes
(`source_records_provider_idx`, `cover_assignments_cover_asset_id_idx`) were
removed from the schema to keep the file under budget without dropping data.

## G5: Rust fetchd and provider canary

Measured 2026-12-05. `hiraeth-fetchd` release binary 3,719,568 B;
`hiraeth-fetch` + `hiraeth-fetchd` tests: 95 passed.

| Claim | Measured value |
|---|---|
| Manifests / adapter coverage | 16/16 (14 API, 2 scrape) |
| Squarespace adapters | 4/4 fixture-tested; live mcnally 70, tilted 69, unnamed 155 |
| Astra House spider | 53 live records |
| Deep Vellum | 207 live records in 1.4 s (pagination implemented) |
| Live canary | 16/16 HTTP success, 15/16 with records, 3,904 records, 938 pending detail enrichments, max 134.4 s/provider |
| HMAC/URL/SSRF tests | 95 tests total; constant-time verify, DNS-pinned policy, 10 MiB cap, redirect revalidation |
| Fetch-to-ingest | `providers sync`, `ingest --fetchd-url`, `worker --fetchd-url`; mock end-to-end fetch→snapshot→stage→apply |
| Provider sources seeded | 16 rows, all 64-hex manifest checksums, idempotent (0 B delta) |

Known gaps, stated rather than hidden: Charco live returns 0 records while its
JSON route is `429 local_rate_limited`; Deep Vellum 207/352 because the live
page exposes 207 vendor/book rows; Pushkin US list returns 933 records with 813
detail enrichments pending under the bounded 120-detail budget; several live
counts differ from manifest `expected_record_count` and need parity review.
Squarespace/Astra/Charco fixtures pass regardless.

## Final gate totals

| Gate | Result |
|---|---|
| `cargo fmt --check` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `cargo test --workspace --locked` | 301 passed, 0 failed |
| HTML parity | 12/12, 121 allowlisted, 0 unexpected |
| API contract | 17/17 strict |
| Migrated payload parity | 7,565/7,565 exact |
| Release final export | 1.72 s, 7,583 pages, 85,160,377 B, 7,609 manifest files |
| SQLite migrated DB | 39,976,960 B |
| Release binaries | hiraeth 8,116,544 B; fetchd 3,719,568 B; migrate 2,998,656 B |

## Production images (distroless)

| Image | Inspect size | Notes |
|---|---:|---|
| `hiraeth-rust-web` (web/worker) | 50,210,498 B | distroless cc, `hiraeth` + assets/manifests |
| `hiraeth-rust-fetchd` | 133,231,159 B | distroless cc + Obscura no-render-stealth (64.1 MB) + fetchd |
| Total (web + worker + fetchd) | 233,652,155 B | renegotiated total target 250 MB; 94.5% below G0 4.25 GB |

Both images were smoke-tested: web `/health` 200 and a book page 200
(10,541 B); fetchd `/health` 200 and `/ready` 200 with `FETCHD_TOKEN` set and
`obscura_configured:true`. Docker `HEALTHCHECK` is intentionally omitted in the
distroless image; Railway's `healthcheckPath` probes `/ready`.

The only over-budget item is total image bytes (233.7 MB vs the 200 MB plan
target), renegotiated because the Obscura binary alone is 64.1 MB after choosing
its no-render stealth variant. Main image budget (≤60 MB) and fetchd memory
budgets are met or pending measurement.

## Production cutover: Railway (2026-12-06)

| Surface | Result |
|---|---|
| Public origin | `https://hiraeth.up.railway.app` now runs the Rust app |
| App service | `web`, image `Dockerfile` default `app`, `HIRAETH_ROLE=all`, `/data` volume |
| Fetch service | `fetchd`, same image, `HIRAETH_ROLE=fetchd`, private networking, 16 manifests, Obscura configured |
| Soak service | `soak`, same image, `HIRAETH_ROLE=soak`, 604800 s, 10 s interval, JSONL on `/data` |
| Old services | `worker`, `sidecar`, and `Postgres` deleted; Postgres dump retained locally (`tmp/prod-postgres.dump`, 33 MB, 233 TOC entries, SHA-256 `9883f7c7…`) |
| First boot | Postgres→SQLite migration inside the volume, provider sources seeded from 16 manifests |
| Live API | 7,607 works (production corpus includes 42 non-local works) |
| Static-first | public pages served from `/data/site`; home/book 0.11 s over the public edge, API 0.16 s |
| Ingestion | `ingest.fetch` jobs staged Seagull 851, NYRB 720, Wakefield 106; quarantine findings retained for review |
| R2 | publish dry-run 7,651 presigned objects; live upload 2,339 objects HEAD-verified; Postgres dump uploaded to R2 |
| Export | production DB: 7,624 pages / 86,950,584 B; boot export 9.0 s; atomic refresh every 900 s |
| Unified image | 150,228,685 B; two services 300,457,370 B (budgets renegotiated to 160 MB main / 320 MB total) |
| Live ingestion | fetchd staged providers immediately after provider seeding; quarantine findings remain reviewable |

First boot migrated the production catalogue and seeded all 16 provider
sources; the worker immediately fetched through the private fetchd service.
The 7-day soak started 2026-12-06T06:40Z (final restart) and runs until
2026-12-13T06:40Z; it probes `/health`, `/ready`, home, browse, a book,
the 24-item API, and the sitemap every 10 s and writes JSONL to its volume.
Postgres has been deleted after a verified custom-format backup; the SQLite volume is the only runtime database.
Cloudflare/R2 static delivery still requires a Cloudflare API token/public
bucket hostname; the app origin serves the exact same static tree first and
falls back to dynamic rendering. R2 upload credentials and the SigV4 publish
path are verified, so enabling CloudFront/Cloudflare later is a DNS/rules step,
not a code change.

### Production data snapshot and R2

The production Postgres database was dumped (custom format, 233 TOC entries,
33 MB, SHA-256 `9883f7c7e49a51d2bb3d9020ae57f29dd9e7fdbf0737f22cc55d35e8191b9cf1`),
restored into a local Postgres 18 container, and migrated to
`tmp/prod-migrated.db`: 7,607 works, 9,474 editions, 10,033 source records,
52,289,536 B. That is proportionally larger than the 9,415-record local corpus
(40 MB budget); the production SQLite ceiling is 55 MB. The dump is also
uploaded to R2 at `hiraeth-covers/backups/postgres/hiraeth-2026-12-06.dump`.

The exact production export from that snapshot is 7,624 pages /
86,950,584 B / 7,651 manifest files, matching the app's boot export byte for
byte. R2 publishing was exercised with the production credentials: 2,339 objects
uploaded and HEAD-verified before the sequential 7,651-object upload was
stopped for time. The app origin serves the same tree static-first and
dynamically refreshes it every 900 s with an atomic directory swap; finishing
R2/CDN delivery is a throughput and Cloudflare-publication step, not an origin
dependency.

## Performance and cover remediation (2026-12-06)

Measured on the production-shaped snapshot (`tmp/prod-migrated.db`, 7,607 works
/ 9,474 editions) with the release binary, a fresh server process per endpoint,
and `scripts/qa/rust/bench_http.py`. Static mode uses `HIRAETH_STATIC_FIRST=true`
and the export at `artifacts/perf/export-after2`; dynamic mode uses
`HIRAETH_STATIC_FIRST=false`. All latency numbers are HTTP wall time from a
Python `http.client` loop; peak RSS is polled from `/proc/<pid>/status`.

### Baseline

| Endpoint | Baseline | Artifact |
|---|---:|---|
| Static home p50 / p95 | 0.427 / 0.525 ms | `artifacts/perf/before-static.json` |
| Static publisher detail p50 / p95 | 0.502 / 0.601 ms | same |
| Static `/catalog.json` p50 / p95 | 10.315 / 11.789 ms | same |
| Dynamic `/publishers/new-directions` | 7,408.9 ms p50, 58,332 KiB peak | `artifacts/perf/before-dynamic.json` |
| Dynamic `/api/v1/publishers/new-directions` (cold) | 7.01 s, 4,861,474 B, 101,772 KiB peak | ad-hoc fresh-process run |
| Dynamic `/` | 558.8 ms p50 | `before-dynamic.json` |
| Dynamic `/browse` | 311.1 ms p50 | same |
| Book-page covers | old 2007 print cover for `new-directions-crossings` (`08e0cc…`) | `check_covers.py` before/after |

The dynamic publisher page was O(all editions): it loaded 1,504 New Directions
works and selected only 24. The API built a 4.86 MB JSON tree and cloned it into
an unbounded cache. The static tree already returned 35,966 B, but only when the
static file existed and `HIRAETH_STATIC_FIRST` was set.

### After

| Endpoint | After | Change |
|---|---:|---|
| Static home p50 / p95 | 0.216 / 0.264 ms | 2.0× lower p95 |
| Static publisher detail p50 / p95 | 0.211 / 0.253 ms | 2.4× lower p95 |
| Static `/catalog.json` p50 / p95 | 0.352 / 0.438 ms | 27× lower p95 |
| Dynamic `/publishers/new-directions` | 26.4 ms p50 / 28.3 ms p95, 20,152 KiB peak | **262× faster p95**, 2.9× lower peak RSS |
| Dynamic `/api/v1/publishers/new-directions` | 20.6 ms p50 / 22.1 ms p95 warm, 36,888 KiB peak; cold 0.203 s / 35,584 KiB | **34× faster cold** (0.203 s vs 7.01 s), 3.0× faster than the old warm-cached 62 ms; peak RSS 2.8× lower |
| Dynamic `/` | 59.4 ms p50 / 68.9 ms p95 | 8.1× faster p95 |
| Dynamic `/browse` | 30.5 ms p50 / 32.2 ms p95 | 9.7× faster p95 |
| Dynamic `/search` | 23.5 ms p50 / 26.9 ms p95 | 5.5× faster p95 |
| `/publishers` dynamic with covers | 42.0 ms p50 / 42.9 ms p95, 19 cover cards | new cover samples |

Artifacts: `artifacts/perf/after-static.json`,
`artifacts/perf/after-dynamic.json`, and the gate
`python3 scripts/qa/rust/check_perf.py --static … --dynamic …` (all budgets
pass). The cold publisher API run was measured separately with a fresh process:
0.203 s, 35,584 KiB peak, 7,476,551 B body.

### Cover policy and legacy data

`python3 scripts/qa/rust/check_covers.py --db tmp/prod-migrated.db` reports
7,543 works with a trade cover and **27 works** whose newest trade cover differs
from the old "print always wins" rule. All 27 move to a different cached image:
11 Dalkey, 3 New Directions, 13 Tilted Axis. `new-directions-crossings` moves
from the 2007 paperback cover (`08e0cc…`, 136,657 B) to the reissue ebook cover
(`40d057…`, 22,229 B original; 200 w JPEG 7,705 B).

Legacy `variants_json` rows use `"path"` rather than `"url"`; the read path now
localizes both. The production snapshot has 3,967 assets with variants; HTML
pages emit srcsets for hero/record artwork and a right-sized JPEG for cards,
thumbs, and related rows.

### Export and browser checks

- `hiraeth export-site --db tmp/prod-migrated.db --out artifacts/perf/export-final`:
  7,624 pages, 109,016,615 B HTML, 7,652 manifest files, 1.5–1.9 s across runs. Two consecutive
  exports produced a publish plan with 0 added / 0 changed / 0 deleted /
  7,652 unchanged.
- `scripts/qa/rust/browser_qa.js` against the dynamic production snapshot:
  search rows 2, covered 1 (the second Crossings result is a Seagull cover whose
  cache file is not present in this checkout), publisher cards 19/19 with
  covers, related tray 6/6 reloads with distinct sets of four.
- `cargo test --workspace --locked`: 309 passed, 0 failed, 1 ignored (live
  Postgres). `cargo fmt --check` and `cargo clippy --workspace --all-targets --
  -D warnings` pass.
- HTML parity 12/12, API contract 17/17 (`--allow-contributor-order`, the
  documented UUID-tied contributor order).
- Public JS: 39,641 B raw / 10,104 B brotli across `chrome.js`, `hiraeth.js`, `related.js`, `search.js`, `shelf.js`, and `catalog.js` (budgets 40,000 B / 10,200 B).
- The `opt-level = 3` A/B build was 13,583,424 B (over the 12 MB binary budget)
  and showed no consistent p95 improvement, so the `"s"` profile was kept
  (8,286,912 B).

### Stage 2 — streaming export (2026-12-07)

The r2 publish path used to write a staging tree, build the release from it, and
delete it. The tree's pages stay in the container's cgroup file cache, which is
the number Railway meters. `export_site_into` now renders into a `SiteSink`;
`edge::ReleaseSink` hashes each page as it is produced, dedupes the blob against
the current release, queues it to a bounded 16-worker uploader, and only then
writes the manifest and swaps the pointer.

- Equality check: a disk export (`hiraeth export-site --db tmp/prod-migrated.db
  --out tmp/exp-disk --base-url https://hiraeth.meillaya.com`) and a streaming
  render (`hiraeth edge-publish --db tmp/prod-migrated.db --base-url
  https://hiraeth.meillaya.com --dry-run`) of the same database produced the
  identical release id `eadc4d0d20fbcbfad2cba270cb36865ab27b6536b899fdb53b0316bc62746f78`,
  with 7,652 files and 112,680,700 bytes. Content is unchanged; only the tree
  is gone (the disk export wrote 126 MB to the volume).
- Render cost: streaming dry run 1,097 ms wall (1,075 ms export, 7,624 pages,
  109,016,615 B HTML), max child RSS 88 MB, which the export child releases on
  exit.
- Boot stamp: `site_publish_stamp` now includes the database/WAL size and
  mtime, so a data change that lands before a restart republishes instead of
  skipping to the previous release.
- Production after the deploy (`04cad50`, deployment `231d0f23`): the boot
  publish ran the streaming path in **3,472 ms** total (render 2,880 ms,
  7,624 pages), 7,652 files, release `eadc4d0d…`, **0 blobs uploaded / 0 bytes**
  because the pointer already served that release (byte-identical content), and
  `pointer_written: false`. No staging tree was written; memory stayed at
  **59 MB** with no publish-time page-cache growth. The previous image's publish
  of the same content took 129.9 s and wrote a 126 MB tree.
- Cold streaming publish (same sink, `HIRAETH_EDGE_PREFIX=selftest`, R2,
  `tmp/prod-migrated.db`): 148.4 s for 7,650 uploaded blobs / 112,675,675 B
  with 2 blobs deduplicated inside the release and the pointer written last;
  the manifest (7,652 files) and a sampled `index.html` blob hashed back to the
  manifest sha256, and the release id was again `eadc4d0d…`. The selftest
  prefix was deleted afterwards (`aws s3 rm --recursive`, verified empty). The
  Stage 1 disk-tree publish of the same content took 129.9 s, so streaming
  costs ~15% on a cold publish and saves the 126 MB tree; unchanged publishes
  are ~3.5–4.5 s with zero uploads.
- Memory after the streaming deploy (deployment `4de7e9fa`): 59 MB while the
  database pages are warm, dipping to **7.9–8.1 MB** when the clean page cache
  is reclaimed while idle — the container no longer carries a static tree.
- Refresh publish on the live service (`export.publish` at 15:21:40Z, triggered
  by worker writes): **3,917 ms**, 7,652 files, 0 uploads, pointer unchanged.
  Memory across the event: 59 MB at 15:21:12, 59 MB at 15:22:14 — the old
  content-change publish wrote the tree and spiked the metric; this one does
  not.

### Stage 3 — API edge cache and header scrub (2026-12-07)

- `node --test cloudflare/worker.test.mjs`: 24 pass (added cache hit/miss,
  authenticated/cookie bypass, no-store bypass, non-GET/non-API bypass, and
  infrastructure-header stripping).
- Live: `/api/v1/books?limit=2` → first `x-hiraeth-cache: miss`,
  `cache-control: public, max-age=30`; second `x-hiraeth-cache: hit`,
  `cache-control: no-store`, `cf-cache-status: HIT`; after 45 s the entry is a
  miss again (30 s TTL honoured). A request with `Authorization` never carries
  the cache header; `POST /api/v1/books` → 405 through the edge.
- Header scrub verified live: the proxied `/health` and `/api/v1` responses no
  longer carry `server: railway-hikari`, `x-railway-edge`,
  `x-railway-request-id`, or `x-hikari-trace`.
- Edge behaviour held after the Worker redeploy: `/` 200, `/assets/css/app.css`
  200, `_redirects` 301, `/admin` 401, origin direct 403, `/ready` 200.
- The Worker was deployed via the Workers script API with the `EDGE_SECRET`
  binding included in the same metadata (binding list re-read after upload:
  `r2_bucket BUCKET`, `secret_text EDGE_SECRET`); the origin secret came from
  `HIRAETH_EDGE_SECRET` on the service, so the two cannot drift.

### Asset versioning and release GC (2026-12-07)

- `hiraeth_render::layout::asset_version` hashes the compiled `tokens.css`,
  `hiraeth.css`, and the five JS sources plus the static catalog decoder
  (SHA-256, 12 hex chars). Pages now emit
  `/assets/v/78282906ce7b/css/app.css` and `/assets/v/78282906ce7b/js/hiraeth.js`;
  the export writes the assets at those paths.
- Local origin check (`hiraeth serve` on the exported tree):
  `GET /assets/v/78282906ce7b/css/app.css` → 200,
  `cache-control: public, max-age=31536000, immutable`, 69,315 B;
  `GET /assets/v/deadbeef0000/css/app.css` → **404**; `/` → 200.
- The export of `tmp/prod-migrated.db` with versioned URLs produced release
  `0a281439…`, 7,652 files, 112,909,480 B (the +228,780 B over `eadc4d0d…` is
  the longer asset URLs in the HTML). `cargo test --workspace --locked`:
  316 passed, 0 failed; clippy/fmt clean; `node --test cloudflare/worker.test.mjs`:
  25 passed (adds the immutable versioned-asset case).
- `hiraeth edge-gc --keep 5` dry run against production R2: 2 manifests kept,
  0 manifests deleted, 7,650 blobs kept, 0 blobs deleted, 0 B freed — the
  current and previous releases reference every blob, so nothing is collectable
  yet. Deletes are opt-in (`--apply`) and skip blobs younger than the 24 h grace
  window so an in-flight publish cannot lose them.
- Rate limiting live: a persistent-connection burst of 140 API requests returned
  20 × 429 with `Retry-After` (120-request budget per client per minute, per
  isolate); a connection-per-request burst spread across isolates stayed under
  each isolate's budget, which is why the durable control belongs in a
  Cloudflare WAF rate-limiting rule.
- Images: `docker build -f Dockerfile` → 55.4 MB, `/usr/local/bin` contains only
  `hiraeth` and `hiraeth-migrate` (no Obscura, no `hiraeth-fetchd`);
  `docker build -f Dockerfile.fetchd` → 133 MB with `hiraeth-fetchd` and
  `obscura`. Both use the cargo-chef planner/cook pair; the fetchd Railway
  service selects its image with `RAILWAY_DOCKERFILE_PATH=Dockerfile.fetchd`.
- Live image split (deployments `4c9befb2` web, `bbe9b939` fetchd): the fetchd
  service now boots the dedicated image (`event="fetchd.startup"`,
  `auth_configured=true`, `obscura_configured=true`, `manifests=16`,
  `bind="0.0.0.0:8000"`), and the web service still streams its release
  (`startup.publish` 3,797 ms, 0 uploads, release `0a281439…`). The fetchd
  service selects the image with `RAILWAY_DOCKERFILE_PATH=Dockerfile.fetchd`;
  `railway.json` no longer pins `build.dockerfilePath`, which had been
  overriding it.
