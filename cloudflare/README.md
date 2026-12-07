# Hiraeth edge (Cloudflare Worker + R2)

The public site is served by a Worker from R2; the Railway service is the
dynamic origin (database, `/api/v1`, admin/ops, covers, contributor pages).

```
hiraeth.meillaya.com  -> Worker (this directory)
                         |-- static:  R2 bucket hiraeth-covers, prefix site/
                         `-- dynamic: https://hiraeth.up.railway.app
```

The Worker proxies `/api/`, `/admin`, `/ops`, `/covers/`, `/health` and
`/ready` to the origin, serves redirects from `site/_redirects`, serves the
exported HTML/JSON/assets from R2, and falls back to the origin for anything
the export does not contain (contributor detail pages, a new book page, a
real 404).

## Origin configuration

The Railway service publishes the export instead of serving it:

| Variable | Value |
|---|---|
| `HIRAETH_STATIC_MODE` | `r2` — export, upload to R2, delete the local tree |
| `HIRAETH_STATIC_FIRST` | `false` — the origin renders dynamic pages only |
| `HIRAETH_BASE_URL` | `https://hiraeth.meillaya.com` |
| `R2_ENDPOINT` / `R2_BUCKET` / `R2_ACCESS_KEY_ID` / `R2_SECRET_ACCESS_KEY` | the bucket credentials |

When the database or the binary changes, the refresh loop re-exports and
re-publishes; a restart with an unchanged database and binary skips the export
(the stamp file is `<HIRAETH_SITE>.publish.stamp` on the volume), so the
container does not pay the export's page cache for nothing.

## Deploy the Worker

Bindings: `BUCKET` -> R2 bucket `hiraeth-covers`. The custom domain is attached
with the Workers domains API (`hiraeth.meillaya.com`, zone `meillaya.com`).

```sh
cd cloudflare
curl -X PUT "https://api.cloudflare.com/client/v4/accounts/$CLOUDFLARE_ACCOUNT_ID/workers/scripts/hiraeth-site" \
  -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" \
  -F "metadata=@metadata.json;type=application/json" \
  -F "worker.mjs=@worker.mjs;type=application/javascript+module"

curl -X PUT "https://api.cloudflare.com/client/v4/accounts/$CLOUDFLARE_ACCOUNT_ID/workers/domains" \
  -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" -H "Content-Type: application/json" \
  --data '{"environment":"production","hostname":"hiraeth.meillaya.com","service":"hiraeth-site","zone_id":"<meillaya.com zone id>"}'
```

The R2 publish is done by the app (`hiraeth publish-r2` remains available for a
manual publish from a local export tree).
