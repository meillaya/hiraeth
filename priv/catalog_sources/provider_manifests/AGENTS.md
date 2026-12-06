# PROVIDER MANIFESTS

Checked-in policy inputs for the 16 providers routed through `hiraeth-fetchd`.
Each JSON file declares the source mode (api/scrape), endpoint(s), host
allowlists, cover hosts, permission/takedown contact, cadence, and rate limits.
They are operator-authored inputs, never generator output.

The Rust consumers are `hiraeth-fetch::manifest` (typed load/validation) and
`hiraeth-ingest::providers` (seed `provider_sources`). `hiraeth providers sync`
is idempotent and records the manifest SHA-256.

Rules:
- `provider`, `source_urls`, `source_hosts`, and `cover_hosts` must agree with
  `real_publishers/source_authority_manifest.json`.
- Keep hosts lowercase and HTTPS-only; never add wildcard or private targets.
- Do not add per-provider cover exceptions in code. A split-format provider
  declares `cover_source` here.
- Manifest edits require re-syncing provider sources and re-running the relevant
  fixture/parity tests.
