#!/usr/bin/env python3
"""Update dev/bench in a gh-pages checkout: the page, and the comparison of this release.

Usage: publish_bench_page.py --report bench-compare.json --commit <sha> --site <gh-pages checkout>/dev/bench

The history itself (data.js) belongs to github-action-benchmark.
"""
from __future__ import annotations

import argparse
import json
import shutil
from pathlib import Path
from typing import Any

PAGE = Path(__file__).resolve().parent.parent / "bench-page" / "index.html"
#: Comparisons kept, oldest dropped first.
KEEP = 60


def add_comparison(comparisons: list[dict[str, Any]], report: dict[str, Any], commit: str) -> list[dict[str, Any]]:
    """`comparisons` with `report` last. Another run of the same commit replaces the earlier one."""
    return [*(c for c in comparisons if c["commit"] != commit), {"commit": commit, **report}][-KEEP:]


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--site", type=Path, required=True)
    args = parser.parse_args(argv)

    stored = args.site / "comparisons.json"
    comparisons = json.loads(stored.read_text()) if stored.exists() else []
    report = json.loads(args.report.read_text())
    stored.write_text(json.dumps(add_comparison(comparisons, report, args.commit), separators=(",", ":")) + "\n")
    shutil.copyfile(PAGE, args.site / "index.html")


if __name__ == "__main__":
    main()
