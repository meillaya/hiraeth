#!/usr/bin/env python3
"""Compare the semantic DOM of two Hiraeth pages.

LiveView annotations, whitespace, attribute order, and head-only artifacts are
ignored. Tags, ids, classes, links, text, and the visible attribute surface are
compared. The script reports the first structural divergences with a path so a
port can be fixed at the source.

Optional normalization:

  --normalize-uuid      replace UUID-shaped strings with ``<uuid>`` in both
                        text and attribute values (the Rust rewrite uses
                        UUIDv5 ids, Postgres uses random UUIDs)
  --ignore-attr NAME    ignore an attribute by name (repeatable); all
                        ``phx-*``/``data-phx-*`` LiveView annotations are
                        always ignored because they are framework artifacts,
                        not page structure

The process exits 0 on parity, 1 on any difference, and 2 on an input error.
"""

from __future__ import annotations

import argparse
import re
import sys
import urllib.error
import urllib.request
from collections import Counter
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from html.parser import HTMLParser
from pathlib import Path

VOID = {
    "area",
    "base",
    "br",
    "col",
    "embed",
    "hr",
    "img",
    "input",
    "link",
    "meta",
    "param",
    "source",
    "track",
    "wbr",
}

# Framework-only annotations never carry page structure.
IGNORED_ATTRS = frozenset({"phx-r", "data-phx-link", "data-phx-link-state", "data-phx-loc"})
UUID_RE = re.compile(
    r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
)
TEXT_COLLAPSE = re.compile(r"\s+")
DEFAULT_MAX_DIFFS = 10_000


class ParityError(RuntimeError):
    """The pages could not be parsed into a comparable tree."""


@dataclass(frozen=True)
class Diff:
    """One structural or content divergence between the two DOMs."""

    path: str
    kind: str
    name: str = ""
    expected: object | None = None
    actual: object | None = None

    def render(self) -> str:
        if self.kind == "attr":
            return (
                f"{self.path}: attr {self.name}={self.expected!r} != {self.actual!r}"
            )
        if self.kind == "text":
            return f"{self.path}: text {self.expected!r} != {self.actual!r}"
        if self.kind == "children":
            return (
                f"{self.path}: child count {self.expected} != {self.actual}"
                f" (expected tags: {self.expected_tags!r} vs {self.actual_tags!r})"
            )
        return f"{self.path}: tag {self.expected!r} != {self.actual!r}"

    # Only set for "children" diffs; kept out of the constructor so the common
    # cases stay small.
    expected_tags: list[str] | None = None
    actual_tags: list[str] | None = None


class Node:
    __slots__ = ("attrs", "children", "tag", "text")

    def __init__(self, tag: str, attrs: list[tuple[str, str]]):
        self.tag = tag
        self.attrs = attrs
        self.children: list[Node] = []
        self.text = ""

    def __repr__(self) -> str:
        return f"<{self.tag} {dict(self.attrs).get('id', '')}>"


class Dom(HTMLParser):
    def __init__(
        self,
        ignored_attrs: Iterable[str] = (),
        normalize: Callable[[str], str] | None = None,
    ) -> None:
        super().__init__(convert_charrefs=True)
        self.root = Node("#document", [])
        self.stack = [self.root]
        self.ignored = frozenset(ignored_attrs)
        self.normalize = normalize or (lambda value: value)

    def _keep_attr(self, name: str) -> bool:
        if name in self.ignored:
            return False
        return not name.startswith(("data-phx-", "phx-"))

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        kept = [
            (name, self.normalize(value or ""))
            for name, value in attrs
            if self._keep_attr(name)
        ]
        node = Node(tag, kept)
        self.stack[-1].children.append(node)
        if tag not in VOID:
            self.stack.append(node)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        self.handle_starttag(tag, attrs)

    def handle_endtag(self, tag: str) -> None:
        if tag in VOID:
            return
        for index in range(len(self.stack) - 1, 0, -1):
            if self.stack[index].tag == tag:
                del self.stack[index:]
                return

    def handle_data(self, data: str) -> None:
        collapsed = TEXT_COLLAPSE.sub(" ", data).strip()
        if collapsed:
            collapsed = self.normalize(collapsed)
            self.stack[-1].text += (" " if self.stack[-1].text else "") + collapsed


def main_node(root: Node) -> Node:
    stack = list(root.children)
    while stack:
        node = stack.pop(0)
        if node.tag == "main":
            return node
        stack.extend(node.children)
    raise ParityError("no <main> element found")


def compare(
    expected: Node,
    actual: Node,
    path: str,
    diffs: list[Diff],
    max_diffs: int = DEFAULT_MAX_DIFFS,
) -> None:
    if len(diffs) >= max_diffs:
        return
    if expected.tag != actual.tag:
        diffs.append(Diff(path, "tag", expected=expected.tag, actual=actual.tag))
        return
    expected_attrs = dict(expected.attrs)
    actual_attrs = dict(actual.attrs)
    for name in sorted(set(expected_attrs) | set(actual_attrs)):
        left = expected_attrs.get(name)
        right = actual_attrs.get(name)
        if left != right:
            diffs.append(Diff(path, "attr", name=name, expected=left, actual=right))
            if len(diffs) >= max_diffs:
                return
    if expected.text != actual.text:
        diffs.append(Diff(path, "text", expected=expected.text, actual=actual.text))
        if len(diffs) >= max_diffs:
            return
    if len(expected.children) != len(actual.children):
        diffs.append(
            Diff(
                path,
                "children",
                expected=len(expected.children),
                actual=len(actual.children),
                expected_tags=[child.tag for child in expected.children][:12],
                actual_tags=[child.tag for child in actual.children][:12],
            )
        )
        if len(diffs) >= max_diffs:
            return
    for index, (left, right) in enumerate(zip(expected.children, actual.children)):
        ident = dict(left.attrs).get("id") or dict(left.attrs).get("class") or left.tag
        child_path = f"{path}/{left.tag}[{index}:{ident}]"
        compare(left, right, child_path, diffs, max_diffs)
        if len(diffs) >= max_diffs:
            return


def build_dom(
    html: str,
    *,
    normalize_uuid: bool = False,
    ignore_attrs: Iterable[str] = (),
) -> Dom:
    normalize = (lambda value: UUID_RE.sub("<uuid>", value)) if normalize_uuid else None
    dom = Dom(ignored_attrs=ignore_attrs, normalize=normalize)
    dom.feed(html)
    return dom


def diff_documents(
    expected_html: str,
    actual_html: str,
    *,
    normalize_uuid: bool = False,
    ignore_attrs: Iterable[str] = (),
    max_diffs: int = DEFAULT_MAX_DIFFS,
) -> list[Diff]:
    """Return the divergences between the ``<main>`` trees of two documents."""
    expected = build_dom(
        expected_html, normalize_uuid=normalize_uuid, ignore_attrs=ignore_attrs
    )
    actual = build_dom(
        actual_html, normalize_uuid=normalize_uuid, ignore_attrs=ignore_attrs
    )
    diffs: list[Diff] = []
    compare(
        main_node(expected.root),
        main_node(actual.root),
        "",
        diffs,
        max_diffs=max_diffs,
    )
    return diffs


def load_html(location: str) -> str:
    if location.startswith(("http://", "https://")):
        with urllib.request.urlopen(location, timeout=30) as response:
            return response.read().decode("utf-8")
    return Path(location).read_text(encoding="utf-8")


def summarize(diffs: Iterable[Diff]) -> str:
    counts = Counter(diff.kind for diff in diffs)
    order = ("attr", "text", "children", "tag")
    parts = [f"{kind}={counts[kind]}" for kind in order if counts.get(kind)]
    return ", ".join(parts) if parts else "none"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Compare the semantic DOM of two Hiraeth pages."
    )
    parser.add_argument("expected", help="golden file or URL")
    parser.add_argument("actual", help="candidate file or URL")
    parser.add_argument(
        "--normalize-uuid",
        action="store_true",
        help="replace UUID-shaped strings with <uuid> before comparing",
    )
    parser.add_argument(
        "--ignore-attr",
        action="append",
        default=[],
        metavar="NAME",
        help="ignore an attribute by name (repeatable)",
    )
    parser.add_argument(
        "--limit", type=int, default=40, help="maximum differences to print"
    )
    parser.add_argument(
        "--max-diffs",
        type=int,
        default=DEFAULT_MAX_DIFFS,
        help="stop collecting differences after this many",
    )
    args = parser.parse_args(argv)

    try:
        expected_html = load_html(args.expected)
        actual_html = load_html(args.actual)
        diffs = diff_documents(
            expected_html,
            actual_html,
            normalize_uuid=args.normalize_uuid,
            ignore_attrs=args.ignore_attr,
            max_diffs=args.max_diffs,
        )
    except (OSError, UnicodeDecodeError, ParityError) as error:
        print(f"DOM parity: ERROR - {error}", file=sys.stderr)
        return 2

    if not diffs:
        print("DOM parity: PASS - 0 differences")
        return 0

    print(f"DOM parity: FAIL - {len(diffs)} difference(s) ({summarize(diffs)})")
    for diff in diffs[: args.limit]:
        print(f"  {diff.render()}")
    if len(diffs) > args.limit:
        print(f"  ... {len(diffs) - args.limit} more not shown (--limit)")
    return 1


if __name__ == "__main__":
    sys.exit(main())
