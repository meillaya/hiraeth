# syntax=docker/dockerfile:1
#
# The public web image: `hiraeth all` (export + worker + serve, one SQLite
# writer). The private fetch boundary is a separate image built from
# `Dockerfile.fetchd`, so this image carries neither `hiraeth-fetchd` nor the
# Obscura browser binary.
#
# Layout is a `cargo-chef` planner/cook pair: dependency layers are cached
# across builds and a code-only change recompiles just the workspace crates.

ARG RUST_VERSION=1.100

FROM rust:${RUST_VERSION}-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY rust ./rust
COPY assets ./assets
RUN cd rust && cargo chef prepare --recipe-path /app/recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json /app/recipe.json
# Compile the dependency graph once; `assets/` is part of the recipe because the
# renderer embeds it with `include_str!`.
COPY assets ./assets
RUN mkdir -p /app/rust && cd /app/rust && cargo chef cook --release --recipe-path /app/recipe.json
COPY rust ./rust
RUN cd rust && cargo build --release --locked -p hiraeth-cli -p hiraeth-migrate

FROM gcr.io/distroless/cc-debian12 AS runtime

WORKDIR /app
COPY --from=builder /app/rust/target/release/hiraeth /usr/local/bin/hiraeth
COPY --from=builder /app/rust/target/release/hiraeth-migrate /usr/local/bin/hiraeth-migrate
COPY priv/catalog_sources/provider_manifests /app/priv/catalog_sources/provider_manifests
COPY priv/static/fonts /app/priv/static/fonts
COPY priv/static/images /app/priv/static/images
COPY priv/static/favicon.ico /app/priv/static/favicon.ico

ENV HIRAETH_DB_PATH=/data/hiraeth.db \
    HIRAETH_SITE=/data/site \
    HIRAETH_PROVIDER_MANIFESTS_DIR=/app/priv/catalog_sources/provider_manifests \
    HIRAETH_BIND=0.0.0.0 \
    HIRAETH_STATIC_FIRST=true \
    HIRAETH_READ_CONNECTIONS=1 \
    HIRAETH_STATIC_CACHE_BYTES=0 \
    HIRAETH_RESPONSE_CACHE_BYTES=0 \
    HIRAETH_PAGE_CACHE_SWEEP_SECONDS=60

EXPOSE 4000
CMD ["hiraeth", "entrypoint"]
