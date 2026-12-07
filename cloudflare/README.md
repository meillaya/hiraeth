# Hiraeth edge (Cloudflare Worker + R2)

The public site is a set of immutable, content-addressed releases served by a
Worker from R2. The Railway service is the dynamic origin (database,
`/api/v1`, admin/ops, covers, contributor pages); it is reachable only through
the Worker.

```
hiraeth.meillaya.com  -> Worker (this directory)
                         |-- static:  R2 bucket hiraeth-covers
                         |            site/current.json          (pointer)
                         |            site/manifests/<id>.json   (path -> sha)
                         |            site/blobs/<sha256>         (immutable)
                         `-- dynamic: https://hiraeth.up.railway.app
                                       (requires x-hiraeth-edge)
```

## Release layout and publish flow

| Object | Meaning |
|---|---|
| `site/current.json` | `{release, manifest, created}` — the only mutable object |
| `site/manifests/<release>.json` | `{release, created, files:[{path,sha256,bytes,content_type}]}` |
| `site/blobs/<sha256>` | immutable bytes, shared by every release |

`hiraeth edge-publish` renders the catalogue, builds the release, uploads only
blobs the current release does not have, writes the manifest, and finally
swaps `current.json`. A failure before the pointer leaves the previous release
serving; a release is never half-live. `hiraeth edge-rollback --release <id>`
points the site at an older manifest.

The Worker re-reads the pointer at most every 30 s per isolate, caches
manifests and `_redirects` by release id, serves `304` for a matching
`If-None-Match`, and proxies `/api/`, `/admin`, `/ops`, `/covers/`, `/health`
and `/ready` to the origin. Any static miss goes to the origin's dynamic
renderer, which is why contributor detail pages and pages newer than the last
publish still work.

## Required origin configuration

| Variable | Value |
|---|---|
| `HIRAETH_STATIC_MODE` | `r2` — publish releases; no local static tree |
| `HIRAETH_STATIC_FIRST` | `false` — the origin never serves static |
| `HIRAETH_BASE_URL` | `https://hiraeth.meillaya.com` |
| `HIRAETH_EDGE_SECRET` | the shared secret (same value as the Worker's `EDGE_SECRET`) |
| `R2_ENDPOINT` / `R2_BUCKET` / `R2_ACCESS_KEY_ID` / `R2_SECRET_ACCESS_KEY` | bucket credentials |

Every origin request except `/health` and `/ready` must carry
`x-hiraeth-edge: <secret>`; direct traffic gets 403.

## Deploy the Worker

`wrangler.toml` carries the R2 binding and vars. The secret is a Worker
secret, not a var:

```sh
cd cloudflare
wrangler secret put EDGE_SECRET        # once; kept across `wrangler deploy`
wrangler deploy
```

The API deployment path used during the migration must include the secret in
the script metadata as a `secret_text` binding on every upload. Deploying
`metadata.json` alone removes the binding; the Worker then stops sending
`x-hiraeth-edge` and the origin returns 403 for every request. Treat the
secret as part of the deployment manifest.

```sh
# metadata with the secret (value from the secret store, never the repo)
{"main_module":"worker.mjs","compatibility_date":"2026-12-01",
 "bindings":[{"type":"r2_bucket","name":"BUCKET","bucket_name":"hiraeth-covers"},
             {"type":"secret_text","name":"EDGE_SECRET","text":"..."}]}
```

The custom domain (`hiraeth.meillaya.com`, zone `meillaya.com`) is attached
with the Workers domains API; `wrangler deploy` + the custom domain in the
dashboard is equivalent.

## Assets

CSS and JS are published under `/assets/v/<content version>/`, where the version
is the SHA-256 of the compiled asset sources (`hiraeth_render::layout::asset_version`).
Pages reference those URLs, the Worker serves them `public, max-age=31536000,
immutable`, and the origin's own route for them (used by the dynamic pages and by
an old HTML miss) returns the same headers. Fonts and images keep stable paths
with the short TTL. A wrong version segment is a 404, so a stale page can never
receive a mismatched bundle.

## API edge cache

Anonymous `GET /api/v1/...` responses are cached in the Worker's cache for
30 s. The cache key is the URL only; a request carrying `Authorization` or
`Cookie` is never cached, and a response is stored only when it is a `200`
without `set-cookie`, `content-encoding`, or `no-store`/`private`. The Worker
drops `accept-encoding` on proxied requests so the origin returns identity
bytes and the cached body is encoding independent; Cloudflare compresses to the
client. Hits are served with `cache-control: no-store` — the zone's browser TTL
(4 h) would otherwise let clients keep catalogue JSON — and both hits and
misses carry `x-hiraeth-cache: hit|miss` for verification.

Proxied responses also drop upstream infrastructure headers: `server`,
`x-powered-by`, `via`, `x-railway-edge`, `x-railway-request-id`, and
`x-hikari-trace`.

## Rate limiting

Each Worker isolate keeps a one-minute fixed window per client
(`cf-connecting-ip`): 120 requests on `/api/*` and 30 on `/admin*` and `/ops*`;
over budget returns `429` with `Retry-After` and `cache-control: no-store`.
Static pages are not counted. This is a per-isolate stopgap: the durable control
is a Cloudflare WAF rate-limiting rule, which needs an API token with zone
firewall permissions (the current token cannot manage rulesets).

## Tests

```sh
node --test cloudflare/worker.test.mjs
```

Covers the release lookup, directory/index resolution, `_redirects`, role
pages, 304s, HEAD, the origin fallback, edge-secret forwarding, and path
traversal rejection.
