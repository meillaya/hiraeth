#!/usr/bin/env python3
"""Assert measured HTTP performance against the remediation budgets.

Reads the JSON emitted by ``bench_http.py`` for static and dynamic modes and
prints a pass/fail table. This is the mechanical gate behind the numbers in
``bench/EVIDENCE.md``.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

# (path, p95 ceiling in ms, peak RSS ceiling in KiB or None)
STATIC_BUDGETS = {
    "/": (0.5, 16_000),
    "/browse": (0.5, 16_000),
    "/search": (0.6, 16_000),
    "/publishers": (0.5, 16_000),
    "/publishers/new-directions": (0.6, 16_000),
    "/books/new-directions-crossings": (0.6, 16_000),
    "/catalog.json": (1.0, 16_000),
}

DYNAMIC_BUDGETS = {
    "/": (100.0, 32_000),
    "/browse": (60.0, 32_000),
    "/search": (60.0, 32_000),
    "/publishers": (70.0, 32_000),
    "/publishers/new-directions": (50.0, 32_000),
    "/books/new-directions-crossings": (50.0, 32_000),
    "/api/v1/books?page_size=100": (60.0, 32_000),
    "/api/v1/publishers/new-directions": (300.0, 40_000),
    "/api/v1/series?page_size=24": (60.0, 32_000),
}


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def check(name: str, payload: dict, budgets: dict[str, tuple[float, int]]) -> list[str]:
    failures = []
    rows = {row["path"]: row for row in payload.get("paths", [])}
    print(f"\n{name} ({payload.get('mode', '?')}, n={payload.get('requests_per_path', '?')})")
    print(f"{'path':50s} {'p50 ms':>8s} {'p95 ms':>8s} {'peak KiB':>9s}  result")
    for path, (p95_limit, rss_limit) in budgets.items():
        row = rows.get(path)
        if row is None:
            failures.append(f"{name}: missing measurement for {path}")
            print(f"{path:50s} {'-':>8s} {'-':>8s} {'-':>9s}  MISSING")
            continue
        p95 = float(row["p95_ms"])
        peak = int(row["peak_rss_kib"])
        ok = p95 <= p95_limit and peak <= rss_limit and int(row["errors"]) == 0
        if not ok:
            failures.append(
                f"{name}: {path} p95 {p95:.3f} ms / peak {peak} KiB "
                f"(limits {p95_limit:.3f} ms / {rss_limit} KiB, errors {row['errors']})"
            )
        print(
            f"{path:50s} {row['p50_ms']:8.3f} {p95:8.3f} {peak:9d}  "
            f"{'PASS' if ok else 'FAIL'}"
        )
    return failures


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--static", type=Path, required=True)
    parser.add_argument("--dynamic", type=Path, required=True)
    args = parser.parse_args(argv)

    failures = []
    failures += check("static", load(args.static), STATIC_BUDGETS)
    failures += check("dynamic", load(args.dynamic), DYNAMIC_BUDGETS)

    if failures:
        print("\nFAILURES")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print("\nAll performance budgets passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
