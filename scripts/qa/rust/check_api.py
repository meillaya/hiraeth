#!/usr/bin/env python3
"""API contract checks for the Rust catalogue (G2/G3).

Compares every golden Elixir API body in ``artifacts/qa/rust/golden/api`` with
the running Rust server. JSON bodies are compared semantically (object key
order is not significant) after two narrow normalizations:

  * UUID-shaped strings -> ``<uuid>`` (Rust ids are UUIDv5, Postgres ids are
    random; the rewrite intentionally keeps the same shape but not the value)
  * RFC 3339 timestamps -> ``<timestamp>`` (``source.imported_at`` records when
    the local corpus import ran); date-only fields such as ``published_on`` are
    real data and are *not* normalized

One legacy publisher id is allowlisted exactly: the golden McNally Editions
publisher carries ``6d636e61-6c6c-792d-6564-6974696f6e73`` (the hex encoding of
``mcnally-editions``) while the rewrite stores the slug. That is the documented
"legacy malformed McNally id" difference and nothing else on the publisher list
is excused.

The OpenAPI check follows the requirement literally: the endpoint response must
be byte-identical to the golden document. The check also compares the embedded
``rust/crates/hiraeth-server/openapi.json`` asset and the canonical JSON shape
so a serialization-only mismatch is reported precisely. The sitemap check
requires exactly the same URL *path* set as the golden sitemap; the captured
golden uses ``https://localhost`` while the Rust server uses its configured
public origin, so the origin is reported but not required to match.

Exit 0 when every check passes, 1 otherwise, 2 on a harness/input error.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlsplit
from xml.etree import ElementTree

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[2]

GOLDEN_DIR = REPO_ROOT / "artifacts/qa/rust/golden/api"
EMBEDDED_OPENAPI = REPO_ROOT / "rust/crates/hiraeth-server/openapi.json"
BASE_URL = "http://127.0.0.1:4010"

UUID_RE = re.compile(
    r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
)
TIMESTAMP_RE = re.compile(
    r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})"
)
XML_LOC = "{http://www.sitemaps.org/schemas/sitemap/0.9}loc"

EXPECTED_META = {
    "/api/v1/books?page_size=24": ("books", 7565),
    "/api/v1/publishers?page_size=24": ("publishers", 19),
    "/api/v1/series?page_size=24": ("series", 8),
    "/api/v1/contributors?page_size=24": ("contributors", 5779),
}

# Arrays whose ordering the Rust port derives from UUIDv5 ids. ``author`` is the
# derived display string for the same contributor set. The comparison still
# requires identical elements (including positions); only order is excused, and
# only when --allow-contributor-order is passed.
ORDER_ARRAYS = {
    "authors",
    "translators",
    "contributor_names",
}
ORDER_PARENT = "contributors_by_role"


@dataclass(frozen=True)
class JsonDiff:
    path: str
    expected: object
    actual: object

    def render(self) -> str:
        return f"{self.path}: {self.expected!r} != {self.actual!r}"


@dataclass
class CheckResult:
    name: str
    status: str
    detail: str
    diffs: list[str] = field(default_factory=list)


class HarnessError(RuntimeError):
    pass


def fetch(path: str, timeout: float) -> tuple[int, bytes]:
    request = urllib.request.Request(
        BASE_URL.rstrip("/") + path, headers={"User-Agent": "hiraeth-api-contract/1.0"}
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return response.status, response.read()


def normalize(value):
    if isinstance(value, str):
        value = UUID_RE.sub("<uuid>", value)
        return TIMESTAMP_RE.sub("<timestamp>", value)
    if isinstance(value, list):
        return [normalize(item) for item in value]
    if isinstance(value, dict):
        return {key: normalize(item) for key, item in value.items()}
    return value


def compare_json(expected, actual, path: str = "") -> list[JsonDiff]:
    """Semantic JSON diff; object key order is irrelevant."""
    diffs: list[JsonDiff] = []
    if type(expected) is not type(actual):
        diffs.append(JsonDiff(path, expected, actual))
        return diffs
    if isinstance(expected, dict):
        for key in sorted(set(expected) | set(actual)):
            if key not in expected:
                diffs.append(JsonDiff(f"{path}/{key}", "<missing>", actual[key]))
            elif key not in actual:
                diffs.append(JsonDiff(f"{path}/{key}", expected[key], "<missing>"))
            else:
                diffs.extend(compare_json(expected[key], actual[key], f"{path}/{key}"))
    elif isinstance(expected, list):
        if len(expected) != len(actual):
            diffs.append(JsonDiff(f"{path}.length", len(expected), len(actual)))
        for index, (left, right) in enumerate(zip(expected, actual)):
            diffs.extend(compare_json(left, right, f"{path}[{index}]"))
    elif expected != actual:
        diffs.append(JsonDiff(path, expected, actual))
    return diffs


_MISSING = object()


def value_at(root, path: str):
    current = root
    for match in re.finditer(r"/([^/\[]+)|\[(\d+)\]", path):
        if match.group(1) is not None:
            key = match.group(1)
            if not isinstance(current, dict) or key not in current:
                return _MISSING
            current = current[key]
        else:
            index = int(match.group(2))
            if not isinstance(current, list) or index >= len(current):
                return _MISSING
            current = current[index]
    return current


def _ancestor_paths(path: str):
    while path:
        yield path
        if path.endswith("]"):
            path = path[: path.rfind("[")]
        else:
            index = path.rfind("/")
            path = path[:index] if index > 0 else ""


def _multiset(value: list) -> Counter:
    return Counter(json.dumps(item, sort_keys=True, ensure_ascii=False) for item in value)


def _array_identity(path: str) -> tuple[str, str] | None:
    """Return (key, parent_key) for a path that points at an array."""
    base = path[: path.rfind("[")] if path.endswith("]") else path
    if not base or not base.rsplit("/", 1)[-1]:
        return None
    key = base.rsplit("/", 1)[-1]
    parent = base[: base.rfind("/")].rsplit("/", 1)[-1] if "/" in base else ""
    return key, parent


def _contributor_arrays_equal(golden_obj, live_obj) -> bool:
    if not isinstance(golden_obj, dict) or not isinstance(live_obj, dict):
        return False
    compared = 0
    for key in ("authors", "translators", "contributor_names"):
        left = golden_obj.get(key)
        right = live_obj.get(key)
        if isinstance(left, list) or isinstance(right, list):
            if not isinstance(left, list) or not isinstance(right, list):
                return False
            if _multiset(left) != _multiset(right):
                return False
            compared += 1
    left_roles = golden_obj.get(ORDER_PARENT)
    right_roles = live_obj.get(ORDER_PARENT)
    if isinstance(left_roles, dict) or isinstance(right_roles, dict):
        if not isinstance(left_roles, dict) or not isinstance(right_roles, dict):
            return False
        for role in set(left_roles) | set(right_roles):
            left = left_roles.get(role)
            right = right_roles.get(role)
            if not isinstance(left, list) or not isinstance(right, list):
                return False
            if _multiset(left) != _multiset(right):
                return False
            compared += 1
    return compared > 0


def is_documented_order_diff(diff: JsonDiff, golden, live) -> bool:
    """True only when the two sides hold the same contributor items in another order."""
    if diff.path.endswith("/author"):
        object_path = diff.path[: -len("/author")]
        return _contributor_arrays_equal(
            value_at(golden, object_path), value_at(live, object_path)
        )
    for candidate in _ancestor_paths(diff.path):
        golden_value = value_at(golden, candidate)
        live_value = value_at(live, candidate)
        if isinstance(golden_value, list) and isinstance(live_value, list):
            identity = _array_identity(candidate)
            if identity is None:
                return False
            key, parent = identity
            if key in ORDER_ARRAYS or parent == ORDER_PARENT:
                return _multiset(golden_value) == _multiset(live_value)
            return False
    return False


def is_mcnally_id_diff(diff: JsonDiff, endpoint: str, golden) -> bool:
    if endpoint != "/api/v1/publishers?page_size=24":
        return False
    match = re.fullmatch(r"/data\[(\d+)\]/id", diff.path)
    if match is None:
        return False
    if diff.expected != "<uuid>" or diff.actual != "mcnally-editions":
        return False
    items = golden.get("data") if isinstance(golden, dict) else None
    index = int(match.group(1))
    return (
        isinstance(items, list)
        and index < len(items)
        and isinstance(items[index], dict)
        and items[index].get("slug") == "mcnally-editions"
    )


JSON_ENDPOINTS = [
    ("book detail", "_api_v1_books_dalkey-archive-the-middle-bone.body", "/api/v1/books/dalkey-archive-the-middle-bone"),
    ("book list", "_api_v1_books_page_size_24.body", "/api/v1/books?page_size=24"),
    ("contributor detail", "_api_v1_contributors_goncalo-m-tavares.body", "/api/v1/contributors/goncalo-m-tavares"),
    ("contributor list", "_api_v1_contributors_page_size_24.body", "/api/v1/contributors?page_size=24"),
    (
        "edition detail",
        "_api_v1_editions_dalkey-archive-the-middle-bone-paperback-9781628976984.body",
        "/api/v1/editions/dalkey-archive-the-middle-bone-paperback-9781628976984",
    ),
    ("publisher detail", "_api_v1_publishers_dalkey-archive.body", "/api/v1/publishers/dalkey-archive"),
    ("publisher list", "_api_v1_publishers_page_size_24.body", "/api/v1/publishers?page_size=24"),
    ("series detail", "_api_v1_series_dalkey-archive-essentials.body", "/api/v1/series/dalkey-archive-essentials"),
    ("series list", "_api_v1_series_page_size_24.body", "/api/v1/series?page_size=24"),
]


def read_golden(name: str) -> bytes:
    path = GOLDEN_DIR / name
    try:
        return path.read_bytes()
    except OSError as error:
        raise HarnessError(f"golden file missing: {path}: {error}") from error


def check_json_endpoint(
    name: str,
    golden_name: str,
    endpoint: str,
    timeout: float,
    allow_contributor_order: bool,
) -> tuple[CheckResult, dict | None, dict | None]:
    golden_bytes = read_golden(golden_name)
    try:
        status, live_bytes = fetch(endpoint, timeout)
    except (OSError, urllib.error.URLError) as error:
        return CheckResult(name, "FAIL", f"request failed: {error}"), None, None
    if status != 200:
        return CheckResult(name, "FAIL", f"HTTP {status}"), None, None
    try:
        golden_json = normalize(json.loads(golden_bytes))
        live_json = normalize(json.loads(live_bytes))
    except json.JSONDecodeError as error:
        return CheckResult(name, "FAIL", f"invalid JSON: {error}"), None, None

    diffs = compare_json(golden_json, live_json)
    mcnally = [diff for diff in diffs if is_mcnally_id_diff(diff, endpoint, golden_json)]
    order = [
        diff
        for diff in diffs
        if diff not in mcnally and is_documented_order_diff(diff, golden_json, live_json)
    ]
    allowed_order = order if allow_contributor_order else []
    unexpected = [diff for diff in diffs if diff not in mcnally and diff not in allowed_order]

    detail_parts = [f"{len(live_bytes):,} B", f"{len(diffs)} diff(s)"]
    if mcnally:
        detail_parts.append(f"{len(mcnally)} allowlisted legacy McNally id")
    if order:
        label = "documented contributor-order" if allow_contributor_order else "contributor-order (not allowed)"
        detail_parts.append(f"{len(order)} {label}")
    if unexpected:
        detail_parts.append(f"{len(unexpected)} unexpected")
    result = CheckResult(
        name=name,
        status="PASS" if not unexpected else "FAIL",
        detail="; ".join(detail_parts),
        diffs=[diff.render() for diff in unexpected],
    )
    return result, golden_json, live_json


def check_meta(golden: dict | None, live: dict | None, label: str, expected: int) -> CheckResult:
    name = f"meta {label}"
    if live is None:
        return CheckResult(name, "FAIL", "endpoint unavailable")
    total = (live.get("meta") or {}).get("total_count")
    golden_total = (golden.get("meta") or {}).get("total_count") if golden else None
    ok = total == expected and golden_total == expected
    detail = f"live total_count={total}, golden={golden_total}, expected={expected}"
    return CheckResult(name, "PASS" if ok else "FAIL", detail)


def check_openapi(timeout: float) -> list[CheckResult]:
    results: list[CheckResult] = []
    golden_bytes = read_golden("_api_v1_openapi.json.body")

    try:
        source_bytes = EMBEDDED_OPENAPI.read_bytes()
    except OSError as error:
        results.append(
            CheckResult(
                "openapi source asset",
                "FAIL",
                f"cannot read {EMBEDDED_OPENAPI}: {error}",
            )
        )
    else:
        results.append(
            CheckResult(
                "openapi source asset",
                "PASS" if source_bytes == golden_bytes else "FAIL",
                f"rust/crates/hiraeth-server/openapi.json == golden ({len(golden_bytes):,} B)"
                if source_bytes == golden_bytes
                else f"bytes differ ({len(source_bytes):,} B vs {len(golden_bytes):,} B)",
            )
        )

    try:
        status, live_bytes = fetch("/api/v1/openapi.json", timeout)
    except (OSError, urllib.error.URLError) as error:
        results.append(CheckResult("openapi endpoint", "FAIL", f"request failed: {error}"))
        return results
    if status != 200:
        results.append(CheckResult("openapi endpoint", "FAIL", f"HTTP {status}"))
        return results

    identical = live_bytes == golden_bytes
    if identical:
        detail = f"byte-identical ({len(live_bytes):,} B)"
    else:
        try:
            canonical = json.loads(live_bytes) == json.loads(golden_bytes)
        except json.JSONDecodeError:
            canonical = False
        detail = (
            f"bytes differ ({len(live_bytes):,} B vs {len(golden_bytes):,} B); "
            f"canonical JSON {'identical' if canonical else 'different'}; "
            "the endpoint parses the embedded document into serde_json::Value "
            "and re-serializes it, so object key order changes"
        )
    results.append(
        CheckResult("openapi endpoint", "PASS" if identical else "FAIL", detail)
    )
    return results


def sitemap_urls(body: bytes) -> list[str]:
    try:
        root = ElementTree.fromstring(body)
    except ElementTree.ParseError as error:
        raise HarnessError(f"invalid sitemap XML: {error}") from error
    return [element.text.strip() for element in root.iter(XML_LOC) if element.text]


def check_sitemap(timeout: float) -> CheckResult:
    golden_bytes = read_golden("_sitemap.xml.body")
    try:
        status, live_bytes = fetch("/sitemap.xml", timeout)
    except (OSError, urllib.error.URLError) as error:
        return CheckResult("sitemap URL set", "FAIL", f"request failed: {error}")
    if status != 200:
        return CheckResult("sitemap URL set", "FAIL", f"HTTP {status}")
    try:
        golden_urls = sitemap_urls(golden_bytes)
        live_urls = sitemap_urls(live_bytes)
    except HarnessError as error:
        return CheckResult("sitemap URL set", "FAIL", str(error))

    golden_paths = {urlsplit(url).path or "/" for url in golden_urls}
    live_paths = {urlsplit(url).path or "/" for url in live_urls}
    golden_origins = {f"{urlsplit(url).scheme}://{urlsplit(url).netloc}" for url in golden_urls}
    live_origins = {f"{urlsplit(url).scheme}://{urlsplit(url).netloc}" for url in live_urls}
    missing = sorted(golden_paths - live_paths)
    extra = sorted(live_paths - golden_paths)
    duplicates = len(live_urls) != len(set(live_urls))

    ok = (
        not missing
        and not extra
        and len(golden_urls) == len(live_urls)
        and len(golden_origins) == 1
        and len(live_origins) == 1
        and not duplicates
    )
    detail = (
        f"{len(live_urls):,} URLs; path sets exactly equal"
        if not missing and not extra and len(golden_urls) == len(live_urls)
        else f"{len(live_urls):,} URLs vs {len(golden_urls):,} golden; "
        f"{len(missing)} missing, {len(extra)} extra"
    )
    if golden_origins != live_origins:
        detail += (
            f"; origin golden={','.join(sorted(golden_origins)) or 'none'}"
            f" live={','.join(sorted(live_origins)) or 'none'}"
        )
    if duplicates:
        detail += "; live sitemap contains duplicate URLs"
    diffs = [f"missing: {path}" for path in missing[:5]]
    diffs += [f"extra: {path}" for path in extra[:5]]
    return CheckResult("sitemap URL set", "PASS" if ok else "FAIL", detail, diffs)


def check_robots(timeout: float) -> CheckResult:
    golden = read_golden("_robots.txt.body").decode("utf-8")
    try:
        status, live_bytes = fetch("/robots.txt", timeout)
    except (OSError, urllib.error.URLError) as error:
        return CheckResult("robots.txt", "FAIL", f"request failed: {error}")
    if status != 200:
        return CheckResult("robots.txt", "FAIL", f"HTTP {status}")
    live = live_bytes.decode("utf-8")
    origin = re.compile(r"https?://[^/\s]+")
    golden_lines = [origin.sub("<origin>", line) for line in golden.splitlines() if line.strip()]
    live_lines = [origin.sub("<origin>", line) for line in live.splitlines() if line.strip()]
    ok = set(golden_lines) == set(live_lines)
    detail = (
        f"{len(live_lines)} non-empty lines; line sets equal"
        if ok
        else "line sets differ"
    )
    if ok and golden_lines != live_lines:
        detail += " (line order differs)"
    return CheckResult("robots.txt", "PASS" if ok else "FAIL", detail)


def main(argv: list[str] | None = None) -> int:
    global BASE_URL, GOLDEN_DIR
    parser = argparse.ArgumentParser(description="Run the G2/G3 API contract checks.")
    parser.add_argument("--base-url", default=BASE_URL, help="running Rust server")
    parser.add_argument(
        "--golden-dir", type=Path, default=GOLDEN_DIR, help="golden API directory"
    )
    parser.add_argument("--timeout", type=float, default=60.0)
    parser.add_argument(
        "--allow-contributor-order",
        action="store_true",
        help=(
            "allow the documented UUID-tied contributor ordering difference "
            "(rust/README.md); default is a strict comparison"
        ),
    )
    parser.add_argument(
        "--show-diffs", type=int, default=8, help="unexpected diffs to print per check"
    )
    args = parser.parse_args(argv)
    BASE_URL = args.base_url
    GOLDEN_DIR = args.golden_dir.resolve()
    if not GOLDEN_DIR.is_dir():
        print(f"api harness: golden dir not found: {GOLDEN_DIR}", file=sys.stderr)
        return 2

    checks: list[CheckResult] = []
    meta_docs: dict[str, tuple[dict | None, dict | None]] = {}

    for name, golden_name, endpoint in JSON_ENDPOINTS:
        try:
            result, golden, live = check_json_endpoint(
                name,
                golden_name,
                endpoint,
                args.timeout,
                args.allow_contributor_order,
            )
        except HarnessError as error:
            print(f"api harness: {error}", file=sys.stderr)
            return 2
        checks.append(result)
        if endpoint in EXPECTED_META:
            meta_docs[endpoint] = (golden, live)

    for endpoint, (label, expected) in EXPECTED_META.items():
        golden, live = meta_docs.get(endpoint, (None, None))
        checks.append(check_meta(golden, live, label, expected))

    try:
        checks.extend(check_openapi(args.timeout))
        checks.append(check_sitemap(args.timeout))
        checks.append(check_robots(args.timeout))
    except HarnessError as error:
        print(f"api harness: {error}", file=sys.stderr)
        return 2

    print(f"API contract checks against {BASE_URL}")
    for result in checks:
        print(f"{result.status:<5} {result.name} - {result.detail}")
        for diff in result.diffs[: args.show_diffs]:
            print(f"       {diff}")
        if len(result.diffs) > args.show_diffs:
            print(f"       ... {len(result.diffs) - args.show_diffs} more")

    passed = sum(1 for result in checks if result.status == "PASS")
    failed = len(checks) - passed
    print()
    print(f"API contract summary: {passed}/{len(checks)} checks passed, {failed} failed.")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
