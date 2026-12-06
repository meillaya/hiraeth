# hiraeth-migrate

One-shot, idempotent Postgres -> SQLite migration for the G6 cutover.

```bash
# migrate into a fresh v4 SQLite database
hiraeth-migrate \
  --postgres-url 'postgres://postgres:postgres@127.0.0.1:54320/hiraeth_dev' \
  --db tmp/migrated-g6.db

# compare canonical data and API-visible projections
hiraeth-migrate --verify-only \
  --postgres-url 'postgres://postgres:postgres@127.0.0.1:54320/hiraeth_dev' \
  --db tmp/migrated-g6.db

# also write the JSON report
hiraeth-migrate --verify-only ... --report tmp/verify-report.json
```

`--postgres-url` falls back to `DATABASE_URL`. The verifier prints one JSON
report on stdout and exits non-zero on any mismatch.

The target schema is created by `hiraeth_store::Store::open` (v4). Existing
UUIDv4 values from Postgres are inserted as canonical 16-byte blobs, so API
UUIDs stay stable. Postgres dates become epoch days, timestamps become Unix
seconds, JSON columns are canonicalized, and `works.public_slug`/`is_book` are
filled by `hiraeth_store::import::backfill_public_slugs` inside the migration
transaction.

All writes are primary-key/natural-key upserts. Re-running against the same
Postgres source leaves every row count unchanged. The verified report covers
row counts, slug/UUID sets, per-row SHA-256 projections for works, editions and
all 7,565 book payloads, contributor order per work, source provenance, texts,
and cover assignments.

Live integration test (skipped unless `HIRAETH_POSTGRES_URL` is set):

```bash
HIRAETH_POSTGRES_URL='postgres://postgres:postgres@127.0.0.1:54320/hiraeth_dev' \
  cargo test -p hiraeth-migrate --test live_postgres -- --ignored --nocapture
```
