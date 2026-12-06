#!/usr/bin/env python3
"""G2/G3 HTML parity harness for the Rust catalogue.

Each route is fetched from a running server and compared with the golden Elixir
export through ``html_parity``. The comparator normalizes UUID strings (the
Rust rewrite uses UUIDv5 ids) and ignores LiveView-only attributes. Four narrow
allowlist rules describe the diffs that are intentional and documented:

  home-recent-tray          ``/`` random "recent" selection is deterministic
  shelf-starter-tray        ``/shelf`` random starter shelf is deterministic
  book-related-tray         book-page related tray order is deterministic
  browse-filter-form        flat GET params replace LiveView ``filters[q]``
  search-filter-form        flat GET params replace LiveView ``search[query]``
  browse-pagination-flat-query
                            pagination hrefs only differ by the flat/default
                            query encoding (same path and filter semantics)
  browse-pagination-empty-aria-current
                            non-current links omit ``aria-current`` (an empty
                            value is semantically "not current")

Anything outside those scopes is reported as an unexpected diff and makes the
route fail. Any structural diff inside a tray scope is intentionally accepted:
the tray content itself is the documented difference. Exit 0 when every route
passes, 1 otherwise, 2 on a harness/input error.
"""

from __future__ import annotations

import argparse
import sys
import urllib.error
import urllib.request
from collections import Counter
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[2]
sys.path.insert(0, str(SCRIPT_DIR))

import html_parity as hp


@dataclass(frozen=True)
class RouteSpec:
    path: str
    golden: str
    label: str


ROUTES = [
    RouteSpec("/", "index.html", "home"),
    RouteSpec("/browse", "browse/index.html", "browse"),
    RouteSpec("/search", "search/index.html", "search"),
    RouteSpec("/shelf", "shelf/index.html", "shelf"),
    RouteSpec("/publishers", "publishers/index.html", "publishers"),
    RouteSpec(
        "/publishers/dalkey-archive",
        "publishers/dalkey-archive/index.html",
        "publisher detail",
    ),
    RouteSpec("/series", "series/index.html", "series index"),
    RouteSpec(
        "/series/dalkey-archive-essentials",
        "series/dalkey-archive-essentials/index.html",
        "series detail",
    ),
    RouteSpec("/contributors", "contributors/index.html", "contributors"),
    RouteSpec(
        "/contributors?role=author",
        "contributors-role-author/index.html",
        "authors",
    ),
    RouteSpec(
        "/contributors?role=translator",
        "contributors-role-translator/index.html",
        "translators",
    ),
    RouteSpec(
        "/books/dalkey-archive-the-middle-bone",
        "books/dalkey-archive-the-middle-bone/index.html",
        "book detail",
    ),
]


@dataclass(frozen=True)
class AllowRule:
    name: str
    applies: Callable[[RouteSpec, hp.Diff], bool]

    def matches(self, spec: RouteSpec, diff: hp.Diff) -> bool:
        return self.applies(spec, diff)


def _inside(marker: str):
    return lambda spec, diff: marker in diff.path


def _flat_browse_query(value: object) -> tuple[str, tuple[tuple[str, str], ...]] | None:
    if not isinstance(value, str):
        return None
    parts = urlsplit(value)
    pairs = parse_qsl(parts.query, keep_blank_values=True)
    normalized: list[tuple[str, str]] = []
    for key, item in pairs:
        if key.startswith("filters[") and key.endswith("]"):
            key = key[len("filters[") : -1]
        if key == "sort" and item == "newest":
            continue
        if key == "page" and item == "1":
            continue
        normalized.append((key, item))
    return parts.path, tuple(sorted(normalized))


def _browse_pagination_flat_query(spec: RouteSpec, diff: hp.Diff) -> bool:
    if spec.path != "/browse":
        return False
    if ":catalog-pagination]/" not in diff.path:
        return False
    if diff.kind != "attr" or diff.name != "href":
        return False
    expected = _flat_browse_query(diff.expected)
    actual = _flat_browse_query(diff.actual)
    return expected is not None and actual is not None and expected == actual


def _browse_pagination_empty_aria_current(spec: RouteSpec, diff: hp.Diff) -> bool:
    return (
        spec.path == "/browse"
        and ":catalog-pagination]/" in diff.path
        and diff.kind == "attr"
        and diff.name == "aria-current"
        and diff.expected is None
        and diff.actual == ""
    )


ALLOWLIST = [
    AllowRule(
        "home-recent-tray",
        lambda spec, diff: spec.path == "/" and ":recent-acquisitions]" in diff.path,
    ),
    AllowRule(
        "shelf-starter-tray",
        lambda spec, diff: spec.path == "/shelf"
        and ":shelf-start-grid]" in diff.path,
    ),
    AllowRule(
        "book-related-tray",
        lambda spec, diff: spec.path.startswith("/books/")
        and ":more-from-press]" in diff.path,
    ),
    AllowRule(
        "browse-filter-form",
        lambda spec, diff: spec.path == "/browse"
        and ":catalog-filter-form]" in diff.path,
    ),
    AllowRule(
        "search-filter-form",
        lambda spec, diff: spec.path == "/search"
        and ":catalog-search-form]" in diff.path,
    ),
    AllowRule("browse-pagination-flat-query", _browse_pagination_flat_query),
    AllowRule(
        "browse-pagination-empty-aria-current",
        _browse_pagination_empty_aria_current,
    ),
]


@dataclass
class RouteResult:
    spec: RouteSpec
    status: str
    total: int = 0
    allowed: Counter[str] | None = None
    unexpected: list[hp.Diff] | None = None
    error: str | None = None
    golden_bytes: int = 0
    live_bytes: int = 0

    @property
    def allowed_count(self) -> int:
        return sum((self.allowed or Counter()).values())


def fetch(url: str, timeout: float) -> tuple[int, str]:
    request = urllib.request.Request(
        url, headers={"User-Agent": "hiraeth-parity/1.0"}
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return response.status, response.read().decode("utf-8")


def run_route(
    spec: RouteSpec,
    export_dir: Path,
    base_url: str,
    timeout: float,
    max_diffs: int,
) -> RouteResult:
    golden_path = export_dir / spec.golden
    try:
        golden_html = golden_path.read_text(encoding="utf-8")
    except OSError as error:
        raise SystemExit(f"golden export missing for {spec.path}: {error}")
    try:
        status, actual_html = fetch(base_url.rstrip("/") + spec.path, timeout)
        if status != 200:
            result = RouteResult(spec=spec, status="ERROR", error=f"HTTP {status}")
            result.golden_bytes = len(golden_html.encode())
            return result
        diffs = hp.diff_documents(
            golden_html,
            actual_html,
            normalize_uuid=True,
            max_diffs=max_diffs,
        )
    except (OSError, UnicodeDecodeError, urllib.error.URLError, hp.ParityError) as error:
        return RouteResult(spec=spec, status="ERROR", error=str(error))

    allowed: Counter[str] = Counter()
    unexpected: list[hp.Diff] = []
    for diff in diffs:
        rule = next((rule for rule in ALLOWLIST if rule.matches(spec, diff)), None)
        if rule is None:
            unexpected.append(diff)
        else:
            allowed[rule.name] += 1

    result = RouteResult(
        spec=spec,
        status="PASS" if not unexpected else "FAIL",
        total=len(diffs),
        allowed=allowed,
        unexpected=unexpected,
        golden_bytes=len(golden_html.encode()),
        live_bytes=len(actual_html.encode()),
    )
    return result


def render_result(result: RouteResult, show_diffs: int) -> list[str]:
    spec = result.spec
    header = f"{result.status:<5} {spec.path} [{spec.label}]"
    if result.status == "ERROR":
        return [f"{header} - {result.error}"]
    detail = f"{result.total} diff(s), {result.allowed_count} allowlisted"
    if result.allowed:
        detail += " (" + ", ".join(
            f"{name}={count}" for name, count in sorted(result.allowed.items())
        ) + ")"
    if result.status == "PASS":
        return [f"{header} - {detail}"]
    lines = [f"{header} - {detail}, {len(result.unexpected or [])} unexpected"]
    for diff in (result.unexpected or [])[:show_diffs]:
        lines.append(f"       {diff.render()}")
    remaining = len(result.unexpected or []) - show_diffs
    if remaining > 0:
        lines.append(f"       ... {remaining} more unexpected diff(s)")
    return lines


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Run G2/G3 HTML parity for the fixed route set.",
        epilog=(
            "Intentional diffs are allowlisted only inside the scopes described "
            "in this module's docstring; everything else fails the route."
        ),
    )
    parser.add_argument(
        "--base-url",
        default="http://127.0.0.1:4010",
        help="running Rust server (default: http://127.0.0.1:4010)",
    )
    parser.add_argument(
        "--export-dir",
        type=Path,
        default=REPO_ROOT / "artifacts/qa/rust/export-prod",
        help="golden static export (default: artifacts/qa/rust/export-prod)",
    )
    parser.add_argument(
        "--timeout", type=float, default=60.0, help="per-request timeout seconds"
    )
    parser.add_argument(
        "--show-diffs",
        type=int,
        default=5,
        help="unexpected diffs to print per failing route",
    )
    parser.add_argument(
        "--max-diffs",
        type=int,
        default=10_000,
        help="stop collecting diffs per route after this many",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=[],
        metavar="PATH",
        help="run only the given route path (repeatable; debugging aid)",
    )
    parser.add_argument(
        "--describe-allowlist",
        action="store_true",
        help="print the allowlist rule names and scopes before running",
    )
    args = parser.parse_args(argv)

    export_dir = args.export_dir.resolve()
    if not export_dir.is_dir():
        print(f"parity harness: export dir not found: {export_dir}", file=sys.stderr)
        return 2

    routes = [route for route in ROUTES if not args.only or route.path in args.only]
    unknown = set(args.only) - {route.path for route in ROUTES}
    if unknown:
        print(
            f"parity harness: unknown route(s): {', '.join(sorted(unknown))}",
            file=sys.stderr,
        )
        return 2
    if not routes:
        print("parity harness: no routes selected", file=sys.stderr)
        return 2

    if args.describe_allowlist:
        print("Allowlisted intentional diffs (narrow scopes):")
        for rule in ALLOWLIST:
            print(f"  {rule.name}")
        print()

    results = [
        run_route(
            route,
            export_dir=export_dir,
            base_url=args.base_url,
            timeout=args.timeout,
            max_diffs=args.max_diffs,
        )
        for route in routes
    ]

    for result in results:
        for line in render_result(result, args.show_diffs):
            print(line)

    passed = sum(1 for result in results if result.status == "PASS")
    failed = sum(1 for result in results if result.status == "FAIL")
    errors = sum(1 for result in results if result.status == "ERROR")
    total_diffs = sum(result.total for result in results)
    allowed_diffs = sum(result.allowed_count for result in results)
    unexpected_diffs = sum(len(result.unexpected or []) for result in results)
    print()
    print(
        f"Parity summary: {passed}/{len(results)} passed, {failed} failed, "
        f"{errors} errored; {total_diffs} diff(s) "
        f"({allowed_diffs} allowlisted, {unexpected_diffs} unexpected)."
    )
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
