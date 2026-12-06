#!/usr/bin/env bash
# Reproduce the G1 corpus import and assert the measured storage envelope.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "${ROOT}"

DB="${HIRAETH_RUST_DB:-artifacts/qa/rust/hiraeth-rust.db}"
OUT="${HIRAETH_RUST_IMPORT_OUT:-artifacts/qa/rust/rust-import.json}"

mkdir -p "$(dirname "${DB}")"
cargo build --manifest-path rust/Cargo.toml --release --locked

rust/target/release/hiraeth import \
  --dir priv/catalog_sources/real_publishers \
  --db "${DB}" \
  --reset >"${OUT}"

jq -e '
  .summary.datasets == 23 and
  .summary.records == 9415 and
  .summary.works == 7565 and
  .summary.editions == 9415 and
  .summary.publishers == 19 and
  .summary.contributors == 5780 and
  .summary.series == 8 and
  .summary.source_records == 9415 and
  .summary.covers == 7617 and
  .summary.identifiers == 9415 and
  .summary.contributions == 15196
' "${OUT}"

bytes="$(stat -c%s "${DB}")"
if (( bytes > 40000000 )); then
  echo "SQLite byte budget exceeded: ${bytes} > 40000000" >&2
  exit 1
fi

echo "G1 import OK: ${bytes} bytes, $(jq -r '.peak_rss_kib' "${OUT}") KiB peak RSS"
