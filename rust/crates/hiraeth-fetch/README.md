# hiraeth-fetch

Library half of the Rust replacement for the Python Scrapling sidecar.

## Modules

| Module | Responsibility |
|---|---|
| `manifest` | Re-exports the shared `hiraeth-ingest` manifest model/validation and adds `ManifestRegistry` + `ManifestExt`. |
| `policy` | HTTPS allowlist, userinfo/port checks, private/loopback/link-local/multicast rejection, DNS-pinned resolver. |
| `http` | `ureq` client with manual redirect re-validation, content-type guard, 10 MB hard body cap, timeout, request ids, raw snapshots. |
| `hmac` | Timestamped HMAC-SHA256 verification with a 300 s default skew and constant-time tag comparison. |
| `adapters` | Shopify `products.json`, WooCommerce Store API, WordPress REST, Squarespace collection JSON (incl. print `cover_source` alignment), manifest-selector HTML listing, and HTML detail extraction. |
| `spiders` | Built-in compatibility shims for Astra House and Deep Vellum, plus the Two Lines detail parser. |
| `obscura` | Typed CLI client for `OBSCURA_BIN` (`fetch <url> --dump html --stealth --timeout <s>`). |
| `scrape` | Manifest-driven scrape/detail orchestration over Obscura and the built-in shims. |

## Manifest reuse

The provider-manifest JSON contract and validation gate already live in
`hiraeth-ingest`. This crate depends on that crate instead of copying the
types, so the fetch service cannot accept a manifest the ingestion gate would
reject. `ManifestRegistry::load_dir` is the only production loader and fails on
any validation finding.

## Provider coverage (checked-in manifests)

| Provider | Family / mode | Adapter | Live canary (2026-12-06) |
|---|---|---|---|
| coffee_house_press | Shopify | `shopify` | 57 records |
| nyrb | Shopify | `shopify` | 720 records |
| open_letter_books | Shopify | `shopify` | 191 records |
| seagull_books | Shopify | `shopify` | 851 records |
| wakefield_press | Shopify | `shopify` | 106 records |
| sandorf_passage | WooCommerce | `woocommerce` | 36 records |
| two_lines_press | WooCommerce | `woocommerce` | 91 records |
| and_other_stories | WordPress | `wordpress` | 197 records, 77 details pending |
| pushkin_press | WordPress | `wordpress` | 168 records, 48 details pending |
| pushkin_press_us | WordPress | `wordpress` | 933 records, 813 details pending |
| charco_press | Squarespace manifest / Shopify redirect | `squarespace` + Shopify fallback | 0 records (live JSON 429) |
| mcnally_editions | Squarespace | `squarespace` | 70 records |
| tilted_axis_press | Squarespace + cover_source | `squarespace` | 69 records |
| unnamed_press | Squarespace | `squarespace` | 155 records |
| astra_house | scrape / built-in | `spiders::astra_house` | 53 records |
| deep_vellum | scrape / built-in products pagination | `spiders::deep_vellum` | 207 records (all handles loaded; filter delta) |

## Limits

- Service body ceiling: 10 MiB (`DEFAULT_MAX_BODY_BYTES`), or a smaller
  manifest `rate_limit.max_bytes`. Twelve checked-in manifests declare higher
  caps; `ManifestExt::body_cap`/`ManifestRegistry::clamped_body_caps` expose the
  clamp, and `fetchd` logs it at startup. The ceiling is deliberate, not silent.
- `rate_limit.min_delay_ms` is applied between requests via the `Pacer` trait
  (tests inject `RecordingPacer`); pagination is bounded by
  `AdapterRuntime::max_pages`.
- Optional detail enrichment uses a bounded worker pool (`bounded_map`) sized
  by the manifest's `max_concurrency`, with at most `detail_limit` pages
  enriched. Unenriched records are returned and counted in
  `FetchOutcome::pending_details` / the server's `pending_details` field.
- Listing/page requests remain sequential per provider; only detail enrichment
  is parallel.
- HTTPS port 443 only.
- Redirects are not followed by `ureq`; the client re-parses and re-validates
  each `Location` hop itself.
- The resolver filters the exact address list ureq dials, which closes the
  DNS check-then-connect window.
- `FetchClient::test_loopback` is `#[doc(hidden)]` fixture plumbing and cannot
  be enabled from environment configuration.

## Obscura

`ObscuraClient` spawns the external binary named by `OBSCURA_BIN`; the binary is
never vendored or downloaded. Missing binaries are a typed error. The module
documents the future CDP seam (`obscura serve` + WebSocket) but deliberately
does not implement it yet.
