# hiraeth-fetchd

Private HMAC-authenticated fetch service. This is the Rust replacement for the
Python FastAPI sidecar, intended to sit behind the existing Elixir client during
the strangler migration.

## Run

```sh
cd rust
export CARGO_HOME="$PWD/../tmp/cargo_home"
export FETCHD_TOKEN="$(openssl rand -hex 32)"
export HIRAETH_PROVIDER_MANIFESTS_DIR="$PWD/../priv/catalog_sources/provider_manifests"
export OBSCURA_BIN="/path/to/obscura-x86_64-linux-stealth"   # optional
cargo run -p hiraeth-fetchd
```

The process binds `127.0.0.1:8000` by default.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `FETCHD_TOKEN` | unset | HMAC secret. If unset, every data request is rejected. `HIRAETH_SIDECAR_TOKEN` is accepted as a strangler alias. |
| `FETCHD_BIND` | `127.0.0.1:8000` | Listen address. Non-loopback binds log a warning. |
| `FETCHD_MANIFESTS_DIR` | repo fallback | Provider manifest directory. `HIRAETH_PROVIDER_MANIFESTS_DIR` is also accepted. |
| `FETCHD_TIMEOUT_SECONDS` | `30` | Provider fetch/Obscura navigation timeout (clamped 1-300). |
| `FETCHD_MAX_BODY_BYTES` | `10485760` | Response body cap (can only lower the 10 MiB ceiling). |
| `FETCHD_MAX_REQUEST_BYTES` | `1048576` | JSON request body cap (clamped 1 KiB-16 MiB). |
| `FETCHD_HMAC_SKEW_SECONDS` | `300` | Accepted timestamp skew. |
| `FETCHD_MAX_PAGES` | `100` | Per-provider pagination safety cap (clamped 1-1000). |
| `FETCHD_DETAIL_LIMIT` | `120` | Maximum optional detail pages enriched per provider; the rest are reported as `pending_details`. |
| `OBSCURA_BIN` | unset | External stealth browser for scrape/detail. Never vendored. |

## Endpoints

| Method + path | Auth | Request | Response |
|---|---|---|---|
| `GET /health` | none | - | `{status, service, version, manifests, obscura_configured}` |
| `GET /ready` | none | - | `{status, checks}`; 503 until a token and manifests are configured |
| `POST /fetch` | HMAC | `{provider, config?}` | `{provider, status, records}` |
| `POST /scrape` | HMAC | `{provider, config?}` | `{provider, status, records}` |
| `POST /detail` | HMAC | `{url, vendor, max_bytes?}` | `{vendor, source_uri, contributors, isbn_13, published_on, cover, description}` |

Trailing-slash aliases (`/fetch/`, `/scrape/`, `/scrape/detail`) are registered
for the existing Elixir client. The request `config` is accepted but ignored:
the checked-in manifest owns provider policy, matching the sidecar's secure
mode.

## Authentication

Headers:

```text
x-hiraeth-timestamp: <unix seconds>
x-hiraeth-signature: <hex HMAC-SHA256(secret, timestamp + "." + raw body)>
```

Unsigned, malformed, stale (>300 s), or incorrectly signed requests get a typed
`401 unauthorized` envelope. Request ids are generated per request, returned as
`x-request-id`, and logged.

## Error envelope

```json
{"detail":{"code":"invalid_request","message":"..."}}
```

Codes: `unauthorized`, `invalid_request`, `blocked_target`, `too_large`,
`fetch_failed`, `internal_error`.

## Security notes

- Loopback bind by default; no wildcard CORS, no OpenAPI/docs UI.
- Manifest validation is blocking at startup.
- Every outbound URL is allowlisted, HTTPS-only, userinfo-free, port-443, and
  DNS-resolved through a filtering resolver.
- Per-manifest `min_delay_ms` is paced between requests; page counts are capped
  by `FETCHD_MAX_PAGES`. Listing pages are sequential; optional detail
  enrichment uses a bounded worker pool sized by the manifest's
  `max_concurrency`.
- `pending_details` is returned on `/fetch` and `/scrape` responses and logged
  when the bounded detail sample leaves records unenriched.
- The 10 MiB body ceiling is a service policy: manifests declaring higher caps
  are clamped, counted, and listed in the startup log (`body_cap_clamped_*`),
  never silently ignored.
- Redirects are re-validated hop by hop.
- Request and response bodies are capped.
- Obscura is an external process and is never downloaded or vendored.
- Logs are one-line JSON on stderr and never include the token, signature, raw
  request body, or provider payload.
