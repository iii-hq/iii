"""Unit tests for publish_bench_page.py.

Run with: python -m pytest .github/scripts/test_publish_bench_page.py -v
"""
from __future__ import annotations

import json
from pathlib import Path

from publish_bench_page import KEEP, PAGE, add_comparison, main


def test_a_new_run_of_a_commit_replaces_the_earlier_one():
    first = add_comparison([], {"version": "v1"}, "a")
    second = add_comparison(first, {"version": "v2"}, "b")
    assert add_comparison(second, {"version": "v1 again"}, "a") == [
        {"commit": "b", "version": "v2"},
        {"commit": "a", "version": "v1 again"},
    ]


def test_the_oldest_comparisons_are_dropped():
    stored = [{"commit": str(i)} for i in range(KEEP)]
    kept = add_comparison(stored, {}, "new")
    assert len(kept) == KEEP
    assert kept[0]["commit"] == "1"
    assert kept[-1]["commit"] == "new"


def test_main_writes_the_page_and_the_comparison(tmp_path: Path):
    report = tmp_path / "bench-compare.json"
    report.write_text('{"version": "v1"}')
    main(["--report", str(report), "--commit", "a", "--site", str(tmp_path)])
    assert json.loads((tmp_path / "comparisons.json").read_text()) == [{"commit": "a", "version": "v1"}]
    assert (tmp_path / "index.html").read_text() == PAGE.read_text()
