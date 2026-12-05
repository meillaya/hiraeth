# Find eligible builder and runner images on Docker Hub. We use Debian
# instead of Alpine to avoid DNS resolution issues in production.
#
# https://hub.docker.com/r/hexpm/elixir/tags?page=1&name=debian
# https://hub.docker.com/_/debian?tab=tags
#
# This file is based on these images:
#
#   - https://hub.docker.com/r/hexpm/elixir/tags - for the build image
#   - https://hub.docker.com/_/debian?tab=tags&page=1&name=bookworm-slim - for the release image
#   - https://pkgs.org/ - resource for finding needed packages
#   - Ex: hexpm/elixir:1.18.4-erlang-27.3.4.16-debian-bookworm-20260713-slim
#
# Elixir 1.18 / OTP 27 matches the devenv toolchain (devenv.nix pins
# pkgs.beam.packages.erlang_27.elixir_1_18). esbuild and tailwind are
# standalone binaries, so the builder does NOT need Node.js.
ARG ELIXIR_VERSION=1.18.4
ARG OTP_VERSION=27.3.4.16
ARG DEBIAN_VERSION=bookworm-20260713-slim

ARG BUILDER_IMAGE="hexpm/elixir:${ELIXIR_VERSION}-erlang-${OTP_VERSION}-debian-${DEBIAN_VERSION}"
ARG RUNNER_IMAGE="debian:${DEBIAN_VERSION}"

FROM ${BUILDER_IMAGE} AS builder

# install build dependencies
RUN apt-get update \
  && apt-get install -y --no-install-recommends build-essential git \
  && rm -rf /var/lib/apt/lists/*

# prepare build dir
WORKDIR /app

# install hex + rebar
RUN mix local.hex --force \
  && mix local.rebar --force

# set build ENV
ENV MIX_ENV="prod"

# install mix dependencies
# mix.exs aliases read priv/test_lanes.exs at project-config load (via
# Code.eval_file, resolved relative to /app), so that single compile-time file
# must be present at /app/priv/test_lanes.exs before mix deps.get. A multi-
# source COPY (mix.exs mix.lock priv/test_lanes.exs ./) would drop the file's
# basename into /app, losing the priv/ path component; copy it explicitly into
# priv/ instead. Only the one file is copied here (not the whole 62MB priv/
# corpus, which lands later via `COPY priv priv`).
COPY mix.exs mix.lock ./
COPY priv/test_lanes.exs priv/
RUN mix deps.get --only $MIX_ENV
RUN mkdir config

# copy compile-time config files before we compile dependencies
# to ensure any relevant config change will trigger the dependencies
# to be re-compiled.
COPY config/config.exs config/${MIX_ENV}.exs config/
RUN mix deps.compile

RUN mix assets.setup

COPY priv priv

COPY lib lib

# Compile the release
RUN mix compile

COPY assets assets

# compile assets
RUN mix assets.deploy

# Changes to config/runtime.exs don't require recompiling the code
COPY config/runtime.exs config/

RUN mix release

# start a new build stage so that the final image will only contain
# the compiled release and other runtime necessities
FROM ${RUNNER_IMAGE} AS final

RUN apt-get update \
  && apt-get install -y --no-install-recommends libstdc++6 openssl libncurses6 locales ca-certificates curl imagemagick \
  && rm -rf /var/lib/apt/lists/*
# ImageMagick is a runtime dependency for cover thumbnails. Debian's IM6
# package installs `convert`; the app also accepts ImageMagick 7's `magick`.

# Set the locale
RUN sed -i '/en_US.UTF-8/s/^# //g' /etc/locale.gen \
  && locale-gen

ENV LANG=en_US.UTF-8
ENV LANGUAGE=en_US:en
ENV LC_ALL=en_US.UTF-8

WORKDIR "/app"
RUN chown nobody /app

# set runner ENV
ENV MIX_ENV="prod"
ENV PHX_SERVER="true"

# Railway exposes the host's 48 cores to the container, so an unpinned BEAM
# builds 48 schedulers, dirty-CPU schedulers and async thread pools per service
# and pays for them in memory. Two schedulers already exceed this catalogue's
# concurrency, and the busy-wait settings stop idle schedulers spinning.
ENV ERL_FLAGS="+S 2:2 +SDcpu 1:1 +SDio 1 +sbwt none +sbwtdcpu none +sbwtdio none"

# Only copy the final release from the build stage
COPY --from=builder --chown=nobody:root /app/_build/${MIX_ENV}/rel/hiraeth ./

# The cover cache is a bounded runtime directory on the container disk. The
# durable copy lives in object storage when HIRAETH_COVER_STORE=s3. Create the
# directory so the app can write covers at runtime; nothing is baked into the
# image. In a release the app's priv/static lives under lib/hiraeth-<vsn>/,
# so symlink that covers/cache to this writable directory.
RUN mkdir -p /app/priv/static/covers/cache \
  && touch /app/priv/static/covers/cache/.gitkeep \
  && chown -R nobody:nogroup /app/priv/static/covers/cache \
  && for d in /app/lib/hiraeth-*/priv/static/covers; do \
       rm -rf "$d/cache" && ln -s /app/priv/static/covers/cache "$d/cache"; \
     done

# Ingestion keeps a retained snapshot per provider on the container disk. The
# app resolves that root at compile time to /app/priv/source_snapshots, which
# the release does not ship, so create it writable before dropping privileges.
RUN mkdir -p /app/priv/source_snapshots \
  && chown -R nobody:nogroup /app/priv/source_snapshots

USER nobody

CMD ["/app/bin/hiraeth", "start"]
