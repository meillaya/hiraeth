# syntax=docker/dockerfile:1
#
# One Hiraeth image for the app (web + worker + export) and the private fetch
# service. Railway does not expose Docker build targets, so the role is
# selected at runtime with HIRAETH_ROLE=all|fetchd|soak (default all).

ARG RUST_VERSION=1.100
ARG OBSCURA_VERSION=v0.2.8
ARG OBSCURA_ARCH=x86_64-linux-no-render-stealth

FROM rust:${RUST_VERSION}-bookworm AS builder

WORKDIR /app
COPY rust ./rust
COPY assets ./assets
RUN cd rust \
    && cargo build --release --locked \
       -p hiraeth-cli -p hiraeth-fetchd -p hiraeth-migrate

FROM debian:bookworm-slim AS obscura

ARG OBSCURA_VERSION
ARG OBSCURA_ARCH

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl tar \
    && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL \
      "https://github.com/h4ckf0r0day/obscura/releases/download/${OBSCURA_VERSION}/obscura-${OBSCURA_ARCH}.tar.gz" \
      -o /tmp/obscura.tar.gz \
    && mkdir -p /out \
    && tar -xzf /tmp/obscura.tar.gz -C /out obscura \
    && chmod +x /out/obscura \
    && rm /tmp/obscura.tar.gz

FROM gcr.io/distroless/cc-debian12 AS runtime

WORKDIR /app
COPY --from=builder /app/rust/target/release/hiraeth /usr/local/bin/hiraeth
COPY --from=builder /app/rust/target/release/hiraeth-fetchd /usr/local/bin/hiraeth-fetchd
COPY --from=builder /app/rust/target/release/hiraeth-migrate /usr/local/bin/hiraeth-migrate
COPY --from=obscura /out/obscura /usr/local/bin/obscura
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
    HIRAETH_PAGE_CACHE_SWEEP_SECONDS=60 \
    FETCHD_MANIFESTS_DIR=/app/priv/catalog_sources/provider_manifests \
    OBSCURA_BIN=/usr/local/bin/obscura

EXPOSE 4000 8000
CMD ["hiraeth", "entrypoint"]

# Default (and only) build target; Railway builds the final stage.
FROM runtime AS app
