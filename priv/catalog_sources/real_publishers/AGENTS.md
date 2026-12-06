# REAL PUBLISHER CORPUS

The governed corpus: one dataset per publisher plus `schema.json`, the source
authority manifest, the generated artifact ledger, and the coverage report.

Runtime consumers:
- `hiraeth import --dir priv/catalog_sources/real_publishers` for the
  deterministic corpus import.
- `hiraeth ingest --dir ...` for validated staging/apply.
- `hiraeth-fetch`/`hiraeth-ingest` tests for fixture and policy parity.

Rules:
- Never fabricate missing metadata, purchase links, covers, or contributor
  names. Missing data stays explicit in `missing_fields`/curation.
- `source_authority_manifest.json` is the registry; keep it in lockstep with the
  sibling provider manifest for any gated provider.
- `source_artifacts_manifest.json` and `source_coverage_report.json` are
  generated evidence; regenerate, never hand-edit.
- Publisher removal requires explicit authorization and a provenance audit.
