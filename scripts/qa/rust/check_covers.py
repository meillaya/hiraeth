#!/usr/bin/env python3
"""Verify the cover-policy and thumbnail fixes against a SQLite snapshot.

The Rust policy is tested in ``hiraeth-covers``; this script independently
checks the production-shaped data for the reported reissue case and counts how
many works the new "newest trade cover" rule changes relative to the old
"print always wins" rule.
"""

from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from pathlib import Path

CANDIDATES = """
WITH candidates AS (
  SELECT e.work_id, e.id AS edition_id, e.slug AS edition_slug, e.published_on,
         lower(coalesce(e.format, '')) AS fmt,
         CASE WHEN lower(coalesce(e.format, '')) IN ('paperback', 'hardcover') THEN 1 ELSE 0 END AS is_print,
         CASE WHEN lower(coalesce(e.format, '')) IN ('paperback', 'hardcover', 'ebook') THEN 1 ELSE 0 END AS is_trade,
         a.cached_path
  FROM cover_assets a
  JOIN editions e ON e.id = a.edition_id
  WHERE a.takedown_state = 'visible'
    AND a.source_url LIKE 'https://%'
    AND a.cache_policy = 'cache_allowed'
    AND a.rights_basis = 'local_cache_permitted'
    AND coalesce(a.cached_path, '') <> ''
), ranked AS (
  SELECT *,
         ROW_NUMBER() OVER (
           PARTITION BY work_id
           ORDER BY published_on DESC NULLS LAST, is_print DESC, fmt, edition_id
         ) AS newest_rank,
         ROW_NUMBER() OVER (
           PARTITION BY work_id
           ORDER BY is_print DESC, published_on DESC NULLS LAST, fmt, edition_id
         ) AS print_rank
  FROM candidates
  WHERE is_trade = 1
)
SELECT w.public_slug,
       n.edition_slug AS newest_slug,
       n.cached_path AS newest_cache,
       p.edition_slug AS print_slug,
       p.cached_path AS print_cache,
       (n.edition_id = p.edition_id) AS same
FROM ranked n
JOIN ranked p ON p.work_id = n.work_id AND p.print_rank = 1
JOIN works w ON w.id = n.work_id
WHERE n.newest_rank = 1
ORDER BY w.public_slug
"""


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", type=Path, required=True)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--work", default="new-directions-crossings")
    parser.add_argument("--expected-suffix", default="-ebook-9780811241502")
    args = parser.parse_args(argv)
    if not args.db.is_file():
        parser.error(f"database not found: {args.db}")

    connection = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    connection.row_factory = sqlite3.Row
    rows = connection.execute(CANDIDATES).fetchall()
    connection.close()

    changed = [dict(row) for row in rows if not row["same"]]
    target = next((dict(row) for row in rows if row["public_slug"] == args.work), None)
    result = {
        "db": str(args.db),
        "works_with_trade_covers": len(rows),
        "works_changed_from_old_print_rule": len(changed),
        "changed_sample": changed[:30],
        "target": target,
    }
    output = json.dumps(result, indent=2, sort_keys=True)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(output + "\n", encoding="utf-8")
    print(output)

    failures = []
    if target is None:
        failures.append(f"target work not found: {args.work}")
    else:
        if not str(target["newest_slug"]).endswith(args.expected_suffix):
            failures.append(
                f"{args.work} newest cover is {target['newest_slug']}, "
                f"expected suffix {args.expected_suffix}"
            )
        if target["newest_cache"] == target["print_cache"]:
            failures.append(f"{args.work} did not move off the old print cover")
    if not changed:
        failures.append("new policy changed no works; expected at least one reissue")
    if failures:
        print("\nFAILURES")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print(
        f"\nCover policy OK: {len(changed)} work(s) move to a newer trade cover; "
        f"{args.work} -> {target['newest_slug']}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
