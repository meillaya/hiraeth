# syntax=docker/dockerfile:1
#
# Hiraeth production images. The builder compiles the Rust workspace; the
# runtime image contains only the release binaries, static fonts/images, and
# the governed provider manifests. The `fetchd` target adds the Obscura binary
# used by the two stealth providers.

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
    HIRAETH_BIND=0.0.0.0

VOLUME ["/data"]
EXPOSE 4000


CMD ["hiraeth", "entrypoint"]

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

FROM runtime AS migrate

COPY --from=builder /app/rust/target/release/hiraeth-migrate /usr/local/bin/hiraeth-migrate

CMD ["hiraeth-migrate"]

FROM gcr.io/distroless/cc-debian12 AS fetchd

COPY --from=obscura /out/obscura /usr/local/bin/obscura
COPY --from=builder /app/rust/target/release/hiraeth-fetchd /usr/local/bin/hiraeth-fetchd
COPY priv/catalog_sources/provider_manifests /app/priv/catalog_sources/provider_manifests

ENV FETCHD_BIND=0.0.0.0:8000 \
    FETCHD_MANIFESTS_DIR=/app/priv/catalog_sources/provider_manifests \
    OBSCURA_BIN=/usr/local/bin/obscura

EXPOSE 8000

CMD ["hiraeth-fetchd"]

# Default build target for Railway/Railway-like builders that do not select a
# stage: the app image (web + worker + export in one process).
FROM runtime AS app
