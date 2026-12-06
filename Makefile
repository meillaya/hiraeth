SHELL := /usr/bin/env bash
.SHELLFLAGS := -euo pipefail -c

CARGO_HOME ?= $(CURDIR)/tmp/cargo_home
export CARGO_HOME
CARGO := cargo
DB ?= tmp/hiraeth.db
SITE ?= artifacts/qa/rust/export-g6
BASE_URL ?= https://hiraeth.up.railway.app
RELEASE := rust/target/release

.PHONY: help build release fmt clippy test gate import providers export serve worker covers migrate clean perf qa browser-qa

help:
	@printf '%s\n' \
	  'make build      # debug workspace build' \
	  'make release    # release binaries (hiraeth, hiraeth-fetchd, hiraeth-migrate)' \
	  'make gate       # fmt + clippy + workspace tests' \
	  'make import     # import the governed corpus into $(DB)' \
	  'make providers  # seed provider_sources from the 16 manifests' \
	  'make export     # render the static site into $(SITE)' \
	  'make all        # export + worker + serve from one process (production shape)' \
	  'make serve      # serve $(SITE) on 127.0.0.1:4000' \
	  'make worker     # run the canonical worker loop' \
	  'make covers     # backfill missing cover cache entries' \
	  'make migrate    # Postgres -> SQLite cutover (requires DATABASE_URL)' \
	  'make perf       # run the HTTP benchmark/check against $(DB)' \
	  'make qa         # API/HTML parity and cover-policy checks' \
	  'make browser-qa # search/publisher/related browser checks (Chromium)' \
	  'make clean      # remove generated local artifacts'

build:
	cd rust && $(CARGO) build --workspace --locked

release:
	cd rust && $(CARGO) build --release --locked

fmt:
	cd rust && $(CARGO) fmt --check

clippy:
	cd rust && $(CARGO) clippy --workspace --all-targets -- -D warnings

test:
	cd rust && $(CARGO) test --workspace --locked

gate: fmt clippy test

import:
	$(RELEASE)/hiraeth import --dir priv/catalog_sources/real_publishers --db $(DB) --reset

providers:
	$(RELEASE)/hiraeth providers sync --dir priv/catalog_sources/provider_manifests --db $(DB)

export:
	$(RELEASE)/hiraeth export-site --db $(DB) --out $(SITE) --base-url $(BASE_URL)

serve:
	$(RELEASE)/hiraeth serve --db $(DB) --site $(SITE) --port 4000

all:
	$(RELEASE)/hiraeth all --db $(DB) --site $(SITE) --port 4000 --base-url $(BASE_URL)

worker:
	$(RELEASE)/hiraeth worker --db $(DB) --manifests-dir priv/catalog_sources/provider_manifests

covers:
	$(RELEASE)/hiraeth covers sync --missing --db $(DB)

migrate:
	$(RELEASE)/hiraeth-migrate --postgres-url "$${DATABASE_URL:?set DATABASE_URL}" --db $(DB)

perf:
	python3 scripts/qa/rust/bench_http.py --db $(DB) --site $(SITE) --mode static --output artifacts/perf/after-static.json
	python3 scripts/qa/rust/bench_http.py --db $(DB) --site $(SITE) --mode dynamic --requests 10 --output artifacts/perf/after-dynamic.json
	python3 scripts/qa/rust/check_perf.py --static artifacts/perf/after-static.json --dynamic artifacts/perf/after-dynamic.json

qa:
	python3 scripts/qa/rust/check_parity.py
	python3 scripts/qa/rust/check_api.py --allow-contributor-order
	python3 scripts/qa/rust/check_covers.py --db $(DB)

browser-qa:
	node scripts/qa/rust/browser_qa.js --base-url http://127.0.0.1:4000

clean:
	rm -rf tmp/*.db tmp/*.db-wal tmp/*.db-shm
