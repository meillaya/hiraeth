# Hiraeth Re-architecture Plan

Status: active. Owner: Full-Stack Engineer. Started 2026-12-07.
Scope: delivery, publishing, runtime roles, build, security, observability.
Out of scope: the domain model, the renderer, the SQLite schema, the public
URL contract (`/api/v1`), and the governance rules in `AGENTS.md`.

This is a durable plan, not a wish list: every stage has an exit criterion, a
measurement that proves it, and a rollback. Decisions are recorded as ADRs;
superseded decisions stay in the file.

---

## 1. Executive summary

The domain implementation is good: pure Rust, server-rendered HTML, a strict
SQLite schema, provenance-aware ingestion, a tested API contract, and a strong
measurement culture. The delivery topology is the problem: one Railway service
(`hiraeth all`) owns the database volume, exports the static site, runs the
worker, and serves the public origin. That forced the static export into the
same container whose memory Railway meters, made publishing a boot-time,
non-atomic, 7,652-object upload, and left the origin publicly reachable.

The target is a static edge (Cloudflare Worker + R2) serving immutable,
content-addressed releases through an atomic pointer; the origin serves only
dynamic pages, the API, admin/ops and covers; publishing is a diff, not a
full upload; and the origin is reachable only through the edge. The database
remains SQLite. Role separation beyond that (writer vs read-only API) is a
later stage gated on a measured decision, not assumed.

Current measured state (2026-12-07, production):

| Fact | Value | Evidence |
|---|---|---|
| Web memory (cgroup) | 77 MB steady; was 345 MB avg / 538 MB peak | `railway metrics`, `/ops/memory.json` |
| Process PSS | 16.6 MB (7 MB binary/libs, 9 MB heap) | `/ops/memory.json` |
| SQLite page cache | 61 MB (database is 61 MB) | cgroup `memory.stat file` |
| Static tree in origin | 0 MB (edge serves it) | `site_bytes` |
| Edge objects | 7,652 uploaded, 0 failed, 64 s | `startup.publish` logs |
| Boot to ready | ~71 s (export 5.9 s + publish 64 s) | logs |
| Database | 61 MB, WAL; biggest tables `source_records` 21.6 MB, `cover_assets` 10.8 MB, `texts` 3.8 MB | local `prod-migrated.db` (52 MB snapshot) |
| Build | one image, no cargo cache, Obscura 64 MB in the web image | `Dockerfile` |
| Worker | reads `site/<path>` directly, no manifest/pointer, 60 s cache for everything, hardcoded origin, no tests | `cloudflare/worker.mjs` |

Failure modes that motivated this plan:

1. **Publishing is not atomic.** `publish_r2_parallel` overwrites `site/<path>`
   in place; a failed publish leaves a mixture of old and new pages, and the
   Worker has no release notion.
2. **Every publish uploads everything.** The boot path reads
   `site-manifest.json` and PUTs all 7,652 objects; unchanged pages are
   re-uploaded. `publish-plan` exists but is unused in production.
3. **The export writes a ~126 MB tree in the metered container.** Deleting it
   does not release the page cache on this runtime (`fadvise` is a no-op,
   `memory.reclaim` is read-only), so a publish spikes to ~190 MB until the
   next restart.
4. **The origin is public.** `https://hiraeth.up.railway.app` serves dynamic
   pages and the API directly; admin/ops are guarded only by BasicAuth.
5. **Observability is ad hoc.** `/ops/memory.json` was added during an
   incident; there is no metrics pipeline, no container-level budget in CI,
   and no Worker tests.
6. **The single image bundles the fetch/scrape dependency (Obscura, 64 MB)**
   with the web image and rebuilds all Rust dependencies on every deploy.

What is good and stays: the domain and schema, the renderer, the
`/api/v1` contract and harnesses, the provenance/governance model, the
static-first instinct, the evidence/budget culture, and the Rust-only runtime.

---

## 2. Principles and constraints

**Constraints (verified, not assumed).**
- Railway volumes attach to one service; the SQLite writer must own the
  volume. Multi-role separation needs database replication or a network DB
  (Stage 5 decision).
- Railway meters the container cgroup, including page cache. The runtime does
  not honour `fadvise(DONTNEED)` on the volume and `/sys/fs/cgroup` is
  read-only (`EROFS` for `memory.reclaim`). Treat container memory as the
  budget, never process RSS.
- Cloudflare: Worker `hiraeth-site` on `hiraeth.meillaya.com`, R2 bucket
  `hiraeth-covers`, token in the team secret. Access API is reachable but no
  Access applications exist yet.
- The public origin is `hiraeth.up.railway.app`; the canonical site is
  `hiraeth.meillaya.com`.

**Principles.**
1. The origin never renders or stores static releases for delivery.
2. A release is immutable, content-addressed, and activated by one pointer
   write. Rollback is a pointer write.
3. Only changed content is transferred. The manifest is the source of truth.
4. Every request path has one owner; the Worker owns static, the origin owns
   dynamic, admin, covers and the API.
5. The origin is not publicly routable; health/readiness are the only
   unauthenticated direct routes.
6. Every stage ships with tests and a measured exit criterion; if a criterion
   fails, roll back and record it.

---

## 3. Target architecture

```
                       hiraeth.meillaya.com
                                |
                     Cloudflare Worker (edge)
             /                       |                      \
   static release lookup      origin proxy (§3.3)      cache (HTML/API)
             |                       |
   R2 bucket hiraeth-covers          |  https://hiraeth.up.railway.app
   site/current.json  ---------------+  (reachable only with x-hiraeth-edge)
   site/manifests/<release>.json
   site/blobs/<sha256>                Railway origin (single volume)
                                      hiraeth all: SQLite writer, worker,
                                      dynamic pages, /api/v1, admin/ops,
                                      cover proxy. No static tree.
```

### 3.1 R2 layout (content-addressed releases)

```
site/current.json                  {"release","manifest","created"}   (mutable)
site/manifests/<release>.json      {"release","created","files":[{path,sha256,bytes,content_type}]}
site/blobs/<sha256>                immutable bytes, shared across releases
```

- `release` = SHA-256 over the sorted `path\0sha256\n` list; deterministic.
- A publish uploads missing blobs, then the manifest, then the pointer. The
  pointer is the only mutable object; `current.json` is written last.
- Rollback: write the previous release's pointer; keep at least the previous
  two manifests.
- A blob is unchanged across releases → no transfer on the next publish.

### 3.2 Worker resolution

1. Read `site/current.json` (module cache, re-checked at most every 30 s).
2. Read the manifest for that release (cache per release; manifests are
   immutable).
3. Map the request path to a logical file with the same rules the exporter
   uses (`/` → `index.html`; no extension → `<path>/index.html`; retained
   `.html` files; `/contributors?role=` special case).
4. Parse `_redirects` from the release (cached per release) and return 301/302.
5. `GET site/blobs/<sha256>` and serve with the manifest's content type,
   `etag="sha256"`, security headers, and cache policy:
   - HTML/JSON/XML/TXT: `public, max-age=60, stale-while-revalidate=300`
   - assets (`/assets/`, `/images/`, `/fonts/`, favicon): same until asset
     hashing lands (Stage 3), then immutable.
6. Miss → proxy to the origin (dynamic contributor pages, a page newer than
   the last publish, a real 404).

### 3.3 Origin proxy and lockdown

- Worker proxies `/api/`, `/admin`, `/ops`, `/covers/`, `/health`, `/ready`.
- Worker adds `x-hiraeth-edge: <secret>`; the origin rejects every other
  direct request with 403, except `/health` and `/ready` (Railway health
  check). Secret is a Worker secret binding and `HIRAETH_EDGE_SECRET` on the
  origin; no secret in the repo.
- Admin/ops remain BasicAuth in the origin; Cloudflare Access in front of them
  is Stage 3 (requires a Zero Trust org and an IdP decision).

### 3.4 Data and roles

- Stage 1–4 keep the single `hiraeth all` writer, because the volume is
  single-attach. The export is removed from the serving path by Stage 2
  (streaming sink), so the single process no longer pays a 126 MB page cache.
- Stage 5 decides the DB split with evidence: Litestream 0.5 + read restores,
  LiteFS, libSQL/Turso embedded replicas, or Postgres. The decision criteria
  are replica freshness, failure semantics, cost and the effort to port
  `rusqlite`. No split is attempted before that decision.

---

## 4. Decisions (ADRs)

**D1 — Keep SQLite as the canonical store.** It is fast, simple, portable and
fits the single-node catalogue; the old Postgres/Elixir stack is gone for good
reasons. Reopen only if Stage 5 proves SQLite cannot decouple roles at an
acceptable cost.

**D2 — Static delivery belongs to the edge.** Cloudflare Worker + R2; the
origin never serves the release. Rationale: measured page-cache accounting,
latency, and availability. Alternative (serve from the origin) rejected.

**D3 — Content-addressed, versioned releases with one atomic pointer.**
Rationale: atomicity, rollback, dedupe, no mixed versions. Alternatives
(in-place overwrite; per-release directories with server-side copies)
rejected for correctness/cost. Consequence: the Worker reads one small
manifest per release (≈1 MB) on cold start; acceptable, cacheable.

**D4 — Streaming export; no static tree on the metered volume.** The exporter
writes into an `ExportSink`; the R2 sink uploads blobs as pages are rendered.
The disk sink remains for local QA and the existing CI corpus gate. This
removes the 126 MB write and its page cache.

**D5 — Origin is private.** `x-hiraeth-edge` header plus no direct routes;
health/ready exempt. Consequence: the old Railway URL stops serving public
pages; canonical links and redirects point to `hiraeth.meillaya.com`.

**D6 — Public GETs may be cached at the edge.** Only `/api/v1/` GETs with 200
and no `Set-Cookie`; metadata endpoints not cached. This cuts origin DB reads
and CPU after the cache warms.

**D10 — Content-versioned assets, immutable at the edge.** CSS and JS are
emitted under `/assets/v/<content version>/`, where the version is the SHA-256
of the compiled asset sources, so any deploy that changes an asset changes
every URL. Pages therefore reference assets that cannot be stale, and both the
origin and the edge serve them `immutable, max-age=31536000`. Fonts and images
keep stable paths with short TTLs; the unversioned CSS/JS routes remain for
HTML cached before a deploy.

**D7 — Build per role, with caching.** `cargo-chef`/sccache, a separate fetchd
image (Obscura), pinned and checksummed downloads, distroless runtime. The
single-image compromise was a Railway limitation, not a design goal.

**D8 — Measure the container.** Add OTel/metrics and a CI budget that checks
the container cgroup (page cache included), not just process RSS.

**D9 — Worker is source code.** `wrangler.toml`, Node tests, CI job, staged
deploy. No more ad-hoc script deployments as the only record.

---

## 5. Staged execution

Each stage is a vertical slice: code, tests, staging verification, production
deploy, measurement, rollback note. A stage is complete only when its
acceptance commands pass in production.

### Stage 0 — Baseline and guardrails (partial: done)
- Record baseline metrics, budgets, current topology in this file.
- Add a `container-memory` note to `bench/budgets.toml` and a CI check later.
- Exit: this audit is reproducible (commands below).

### Stage 1 — Versioned, content-addressed releases (this change)
Deliverables:
- `hiraeth-server::edge`: release manifest model, deterministic release id,
  disk-tree publisher with parallel blob upload, retry, dedupe against the
  current manifest, manifest upload, atomic pointer write; rollback command.
- CLI: `hiraeth edge-publish --db <db> --base-url <url>` (export to a staging
  tree, publish, delete; superseded by the Stage 2 streaming sink) and `all`
  uses it in `HIRAETH_STATIC_MODE=r2`.
- Worker: pointer/manifest/blob resolution, `_redirects`, 304s, security
  headers; origin fallback preserved; `EDGE_SECRET` support (Stage 3 use).
- Tests: Rust unit tests for release id/diff/manifest; `node --test`
  `cloudflare/worker.test.mjs` with a fake bucket; CI job.
- Acceptance:
  - A publish with no content change uploads 0 blobs and writes 0 objects
    (or only the no-op pointer check); time < 5 s.
  - A publish with changes uploads only changed blobs; site is byte-identical
    to the export for 20 sampled pages.
  - Killing the publisher mid-run leaves the previous release serving.
  - Re-pointing `current.json` to the previous release restores it in <60 s.
  - `node --test cloudflare/worker.test.mjs` and `cargo test` pass.
- Rollback: point `current.json` at the previous manifest; keep the old
  `site/<path>` objects until the Worker has served the new layout for 24 h.

### Stage 2 — Streaming export (D4)
Deliverables:
- `ExportSink` trait: `DiskSink` (current behaviour), `R2Sink` (streams
  blobs), `MemorySink` (tests); `export_site_with` refactor; byte-identical
  output to the disk export (same manifest minus internal fields).
- The `r2` boot/refresh path uses `R2Sink`; no `/data/site` at all.
- Acceptance: after a publish, the container has no `/data/site*` tree; the
  cgroup file cache does not grow by more than 8 MB from the export; publish
  time ≤ 90 s cold / ≤ 5 s unchanged; sampled pages byte-identical; full test
  suite and CI corpus gate unchanged.

Delivered in `04cad50` (2026-12-07):

- `hiraeth_server::SiteSink` with `DiskSink` (QA, static-first mode) and
  `export_site_into`; `export_site` is now a thin disk wrapper that adds
  `site-manifest.json` and releases the tree's page cache.
- `hiraeth_edge::ReleaseSink`: hashes each file as it is rendered, dedupes the
  blob against the current release, uploads through a bounded 16-worker pool
  (queue 64), and writes the manifest and pointer only after every queued blob
  has landed. `BlobPlan` keeps one manifest entry per path and is unit tested.
- `hiraeth edge-publish` streams (no `--site`); `--dry-run` renders and prints
  the release id/bytes without touching the bucket. The boot stamp now includes
  the database/WAL state.
- Acceptance met: streaming and disk exports of the same database produced the
  identical release id (`eadc4d0d…`, 7,652 files, 112,680,700 bytes); the
  production boot publish took **3,472 ms** (render 2,880 ms), uploaded **0
  blobs** because the pointer already served that release, and wrote no tree;
  a live refresh publish took **3,917 ms** with memory flat at 59 MB across the
  event; a cold publish to a test prefix uploaded 7,650 blobs / 112.7 MB in
  148 s and the release id matched the disk export; workspace tests/clippy/fmt
  pass.
- Rollback: redeploy the previous image (`72968dc`), which stages the tree.

### Stage 3 — Edge caching, hashed assets, origin lockdown
- Asset hashing in the renderer (CSS/JS names carry a content hash), immutable
  cache for hashed assets, 60 s revalidation for HTML/document JSON.
- Worker cache for public `/api/v1/` GETs (30 s; 200 only; no auth paths).
- `x-hiraeth-edge` on every origin proxy request; the origin 403s direct
  non-health traffic. Cloudflare Access in front of `/admin` and `/ops` if the
  Zero Trust org exists; otherwise BasicAuth + origin lockdown.
- Acceptance: direct origin 403 except `/health`/`/ready`; static `Cf-Cache-
  Status: HIT` on repeat; API p95 unchanged or better; admin 401 via edge;
  no cache of authenticated responses; tests for each.
- Rollback: unset `HIRAETH_EDGE_SECRET` (origin public again) and remove the
  Worker cache rule.

### Stage 4 — Repo and build hygiene
- Worker `wrangler.toml` + CI deploy (secrets in GitHub, not repo) + tests.
- Split images: `Dockerfile.web` (hiraeth), `Dockerfile.fetchd` (hiraeth-fetchd
  + Obscura, checksum-verified); cargo-chef caching; build-time measurement.
- Split `hiraeth-server` (7,270 lines) into modules: `state`, `static`,
  `admin`, `api`, `pages`, `export`, `publish`, `covers`; feature-gate the
  exporter/admin out of the API binary where practical.
- Acceptance: CI builds both images in <15 min cold / <5 min warm; web image
  contains no Obscura; `cargo test`/clippy clean; binary size budget recorded.

### Stage 5 — Data role split (research complete; implementation gated)

Research (Staff Engineer, 2026-12-07) tested Litestream 0.5.19 against a
production-shaped 50 MB copy. Decision: **Litestream → R2**. LiteFS is rejected
(Cloud retired, FUSE/privileged); libSQL/Turso is a 2–4 week port with remote
writes; Postgres reverses the cutover.

- Writer stays the existing `web` service with the `/data` volume:
  `litestream replicate -restore-if-db-not-exists -exec "hiraeth entrypoint"
  /data/hiraeth.db s3://<bucket>/db?endpoint=$R2_ENDPOINT`.
- New `web-read` service, no volume: at boot
  `litestream restore -f -follow-interval 5s -o /tmp/hiraeth.db <replica>`,
  wait for the file, then `PRAGMA journal_mode = DELETE` **once before any
  reader opens the replica**, then `hiraeth serve` with a read-only pool.
- This conversion is the phase-1 go/no-go gate: in WAL mode, follow mode
  applied no updates while any reader connection was open; with DELETE mode,
  four pooled readers saw five consecutive writes in 0.75–1.00 s, and follow
  resumed from its `-txid` sidecar after restart.
- Route `/api/*`, `/covers/*`, `/health`, `/ready` and the static fallback to
  `web-read`; keep `/admin/*` and `/ops` on the writer; move the export to the
  reader (it is read-only) in phase 2.
- Freshness 1–5 s. R2 cost is dominated by follow polling (~free at 5 s). An R2
  outage leaves both sides on the last snapshot; volume loss restores from R2.
  There is no fencing and only one replica destination: never clone the
  writer; enable bucket versioning for a second copy.
- Alternative if the only goal is separating export/worker from serving: a
  process split inside the existing service (about a day, no replication).
- Acceptance: the DELETE-mode gate holds for 24 h on staging; reader freshness
  ≤5 s under load; writer restart loses no acknowledged data; volume-loss
  restore drill passes; export runs with no volume; rollback to the
  single-service shape exists.
- Do not start until the phase-1 gate passes; no half-split.

### Stage 6 — Observability and operations
- OTel traces/metrics, `/metrics`, JSON logs, container memory/CPU budgets in
  CI and alerts; deploy checklist; on-call runbook; backup/restore drills;
  image SBOM and `cargo-deny`.

---

## 6. Verification matrix

| Check | Command |
|---|---|
| Rust gate | `cd rust && cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace --locked` |
| Export parity | CI corpus job (`corpus` in `.github/workflows/rust.yml`) |
| Worker logic | `node --test cloudflare/worker.test.mjs` |
| Release id determinism | `cargo test -p hiraeth-server edge::tests` |
| Publish no-op | `hiraeth edge-publish ...` twice; second: `uploaded=0`, `elapsed_ms < 5000` |
| Atomic switch | kill -9 during publish; GET `/` still returns the previous release |
| Rollback | `hiraeth edge-rollback --release <old>`; GET `/` matches the old manifest |
| Origin lockdown | `curl -i https://hiraeth.up.railway.app/` → 403; `/health` → 200; via edge → 200 |
| Memory | `railway metrics --memory`; `/ops/memory.json` cgroup/file/anon |

## 7. Risks and mitigations

| Risk | Mitigation |
|---|---|
| Worker manifest fetch adds cold latency | module cache + 30 s pointer TTL; manifest ~1 MB; measure p50/p95 at the edge |
| R2 consistency during pointer flip | upload blobs+manifest first, pointer last; R2 is strongly consistent for new objects |
| Partial publish | pointer never moves unless every blob+manifest succeeds; retries; keep old release |
| Worker bug serves wrong page | manifest-only mapping (no filesystem), path normalization tests, canary hostname before cutover |
| Origin lockdown breaks health checks | `/health`/`/ready` exempt; staging verification; env flag to disable |
| DB role split too expensive | Stage 5 is gated; keep single writer if no option passes |
| Asset cache staleness | no immutable caching until hashed names exist; 60 s HTML TTL meanwhile |

## 8. Rollback and cutover

- Stage 1/2: pointer rollback; `HIRAETH_STATIC_MODE=local` restores the old
  in-origin static path for one deploy (the disk exporter remains).
- Stage 3: unset the edge secret / remove the cache rule; the Worker can be
  reverted by uploading the previous `worker.mjs` (keep the previous script
  version in the repo history).
- Stage 5: keep the volume and the single-writer image until read replicas
  have served production traffic for a week; the old service config is the
  rollback.

## 9. Open decisions

1. **DB replication** (Stage 5): pending the research note. No code changes
   until decided.
2. **Custom domain**: the canonical site is `hiraeth.meillaya.com`; confirm
   that the old Railway hostname should 403/redirect for public pages.
3. **Cloudflare Access** for admin/ops: requires a Zero Trust org/IdP; if not
   available, BasicAuth + origin lockdown is the interim.
4. **Hashed asset names**: changes renderer output and cache headers; Stage 3
   decision after measuring cache hit/latency.

## 10. Appendix

- Measurements and evidence: `bench/EVIDENCE.md`, `bench/budgets.toml`,
  `/ops/memory.json`, Railway metrics, Cloudflare Worker dashboards.
- Key files: `rust/crates/hiraeth-server/src/lib.rs` (`export_site` 4699,
  `publish_r2_parallel` 6205, `publish_plan` 6039, `static_first` 529),
  `rust/crates/hiraeth-cli/src/main.rs` (`all_command`, refresh/stamp),
  `cloudflare/worker.mjs`, `Dockerfile`, `.github/workflows/rust.yml`.
- Research inputs: Staff Engineer DB-replication note, Kernel Engineer edge
  audit (tracked separately).

## Execution status (2026-12-07)

| Stage | State | Evidence |
|---|---|---|
| 0 — baseline | done | §1 audit (measured memory, publish, DB, build, topology) |
| 1 — versioned releases | **done** | release `0ae4f98c…`: 7,652 files, 7,650 blobs uploaded, 2 blobs deduplicated, manifest + pointer written; first publish 129.9 s (export 7.0 s, upload 115.6 s); `edge-rollback` re-pointed with 0 uploads; 3 Rust tests + 14 Worker tests; Worker CI job |
| 2 — streaming export | **done** | `export_site_into` + `edge::ReleaseSink`: the render streams into the release, no staging tree. Streaming and disk exports of the same DB produce the identical release id (`eadc4d0d…`, 7,652 files, 112,680,700 bytes); render 1.0–1.1 s locally; blobs upload while pages render |
| 3 — edge cache/lockdown | **done** | origin 403 direct, `/ready` 200, edge 200; open-proxy/secret rotation, fail-closed gate, static-path guard, redirect/404/405 hardening; anonymous `GET /api/v1/*` cached 30 s at the edge (`x-hiraeth-cache: miss` → `hit`, `no-store` on hits), authenticated requests bypass, upstream infra headers stripped; CSS/JS served under `/assets/v/<content-version>/` with `immutable` caching; rate limiting/WAF and Cloudflare Access remain (token scope / Zero Trust) |
| 4 — repo/build | **done (images + chef)** | `Dockerfile` is the web image (55.4 MB, no `hiraeth-fetchd`, no Obscura) and `Dockerfile.fetchd` is the private image (133 MB, fetchd + Obscura); both use a cargo-chef planner/cook pair and CI builds both with buildx layer cache. `railway.json` no longer pins the Dockerfile path; fetchd selects its image with `RAILWAY_DOCKERFILE_PATH` (verified live: `fetchd.startup`, `obscura_configured=true`). The Worker deploy stays a documented scripted step (no Cloudflare token in the repo) and the `hiraeth-server` module split remains |
| 5 — DB roles | research complete, implementation gated | Litestream 0.5.19 → R2; phase-1 gate is `journal_mode=DELETE` before serving a follow replica (needs a staging service and 24 h of evidence before the cutover) |
| 6 — observability | **partial** | deploy checklist, budgets, and the ops page/JSON (`/ops`, `/ops/memory.json`) are documented in `README.md`; OTel and provider alerts remain (they need a collector/provider choice) |

Verified after cutover: the release is served from R2 (manifest ETag on
assets, static body distinct from the dynamic origin), `_redirects` returns
301, the contributor role page and `/api/v1` work through the edge,
`/admin` and `/ops` return 401 through the edge and 403 direct, and
`/health`/`/ready` stay reachable for the platform health check. Origin
memory after a stamp-skip restart: 67.7 MB (57.4 MB SQLite page cache,
9.2 MB anon, PSS 17.3 MB).

Not yet exercised: a hard kill in the middle of a publish (the pointer-last
design and the Worker's no-pointer fallback cover it, but the drill remains)
and a diff publish against a changed release (the rollback path uploaded zero
blobs; the diff set is unit-tested).

## Security hardening (audit 2026-12-07)

An independent audit (Kernel Engineer) reviewed the edge and origin. Fixed and
deployed in `3c0dfee`:

- **CRITICAL — open proxy / secret exfiltration.** The proxy built its target
  with `new URL(path, ORIGIN)`; a path starting `//` became protocol-relative
  and the request, including the `x-hiraeth-edge` secret, went to that host.
  The proxy now pins the resolved origin, rejects protocol-relative paths,
  strips inbound `x-hiraeth-edge`/`Forwarded`/`X-Forwarded-*`, and has a fetch
  timeout. The secret was rotated with a previous-secret overlap and the
  previous value was removed after the Worker update.
- **HIGH — fail-open origin gate.** With `static_mode=r2` and no secret the
  gate now fails closed (503) instead of exposing the origin; `/health` and
  `/ready` remain available for the platform. `/ready` no longer reports
  configuration booleans.
- **HIGH — latent absolute-path read in `static_first`.** It now rejects
  decoded absolute and backslash paths and canonicalizes the resolved file
  against the site root; `static_first` is opt-in (default false, image
  default false).
- **MEDIUM — response hardening.** Redirects carry security/cache headers and
  preserve 307/308; proxied 404/5xx are `no-store`; static non-GET/HEAD is 405;
  `If-None-Match` handles lists and `*`.
- **MEDIUM — release identity.** The release id includes the content type, so a
  type-only change is published.
- **MEDIUM — legacy writer retired.** `publish-r2` now errors and points at
  `edge-publish`; it wrote dead objects under the old in-place layout.

Remaining audit items, staged: rate limiting/WAF on `/admin`/`/ops`/`/api`;
purge-on-publish (or cache tags) plus content-hashed assets; make the boot
stamp reflect published content so a DB change before a restart is not
skipped; blob/manifest retention/GC; manifest compaction and a CPU budget for
the 1.5 MiB manifest; edge caching for public `/api/v1` GETs; Cloudflare
Access for admin/ops; strip the remaining response headers as defense in
depth.
