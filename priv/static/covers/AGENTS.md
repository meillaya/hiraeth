# PUBLIC COVER CACHE

`priv/static/covers/cache/` is the bounded local public cover cache. Only
`.gitkeep` is tracked; runtime originals/thumbnails/variants are untracked.
The durable origin is R2 when `HIRAETH_COVER_STORE=s3`.

Rust path: `hiraeth-covers` writes content-addressed files atomically
(`<sha256(source-url)>-<width>w-<sha256(content)>.<webp|jpg>`), verifies hash
names on serve/refill, and prunes to `HIRAETH_COVER_CACHE_MAX_BYTES`.
`hiraeth-server` serves `/covers/cache/*` and refills local misses from R2.
Purge is BasicAuth-gated and deletes local + derived R2 copies.

Never track cache files, hand-edit originals, hotlink remote covers, or serve a
cover that the policy marks hidden/takedown/uncached.
