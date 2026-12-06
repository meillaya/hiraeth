# REAL PUBLISHER CORPUS

The governed production corpus for 23 independent publishers: one
`<slug>.json` dataset per publisher, `schema.json`, the source authority
manifest, and generated artifact/coverage evidence. Fum d'Estampa, Phoneme
Media, La Reunion, and A Strange Object are catalogued as Deep Vellum imprints
while retaining their original provider/source provenance.

Consumers:
- `hiraeth import --dir priv/catalog_sources/real_publishers --db <sqlite>`
  for the deterministic corpus import.
- `hiraeth ingest --dir priv/catalog_sources/real_publishers --db <sqlite>`
  for validated staging/apply.
- `hiraeth-fetch`/`hiraeth-ingest` fixture and policy tests.

Runtime rules:
- `source_authority_manifest.json` is the provider registry and must stay in
  lockstep with the sibling `provider_manifests/` policy files.
- `source_artifacts_manifest.json` and `source_coverage_report.json` are
  generated evidence; regenerate with the Rust audit/coverage tooling, never
  hand-edit.
- Missing fields, purchase links, covers, and contributor names are explicit
  gaps; never fabricate them.
- Publisher removal requires explicit authorization and a ledger/audit trail.
