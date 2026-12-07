# Hiraeth

A catalogue of books from independent literary presses. The application is a
pure-Rust runtime: one SQLite database, one web/API process, one worker, and a
private fetch service. Imports stay provenance-aware, and missing data stays
visible instead of being filled in.

Live: <https://hiraeth.meillaya.com> (static pages from R2 through a Cloudflare
Worker; <https://hiraeth.up.railway.app> is the dynamic origin)
