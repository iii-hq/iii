"""Unit tests for bench_release.py.

Run with: python -m pytest .github/scripts/test_bench_release.py -v
"""
from __future__ import annotations

import json
import re
from pathlib import Path

import pytest

import bench_release
from bench_release import (
    Comparison,
    Timing,
    bencher_line,
    build_jobs,
    confirm,
    exact_filter,
    parse_timings,
    previous_stable,
    regression_comment,
)

TAGS = ["iii/v0.27.1", "iii/v0.28.0-rc.5", "iii/v0.28.0", "iii/v0.28.1", "iii/v0.28.2-rc.1", "iii/v0.28.2", "iii/v0.9.0"]


@pytest.mark.parametrize(
    ("ref", "expected"),
    [
        ("iii/v0.28.2", "iii/v0.28.1"),
        ("iii/v0.28.2-rc.1", "iii/v0.28.1"),
        ("iii/v0.27.2-dry-run.1", "iii/v0.27.1"),
        ("iii/v0.28.0-rc.1", "iii/v0.27.1"),
        ("main", "iii/v0.28.2"),
        ("iii/v0.9.0", None),
    ],
)
def test_previous_stable(ref: str, expected: str | None):
    assert previous_stable(ref, TAGS) == expected


def test_parse_timings_reads_a_result_split_by_engine_logs():
    output = (
        "test kv_store/get ... bench:       1,234 ns/iter (+/- 56)\n"
        "test startup/build ... [Metrics] OpenTelemetry metrics initialized: exporter=memory\n"
        "[Metrics] OpenTelemetry metrics initialized: exporter=memory\n"
        "bench:   503761654 ns/iter (+/- 481664)\n"
        "resource startup_bench wall_s=55.04 user_s=4.06 sys_s=0.12 maxrss_kb=122620\n"
    )
    assert parse_timings(output) == {
        "kv_store/get": Timing(1234, 56),
        "startup/build": Timing(503761654, 481664),
    }


def test_bencher_line_reads_back():
    timing = Timing(503761654, 481664)
    assert parse_timings(bencher_line("startup/build", timing)) == {"startup/build": timing}


@pytest.mark.parametrize(
    ("cores", "gib", "expected"),
    [
        (4, 15.6, 4),  # ubuntu-latest
        (16, 8.7, 2),  # vultr-16cpu-release
        (16, 2, 1),
        (16, 64, 16),
    ],
)
def test_build_jobs_fit_the_memory(cores: int, gib: float, expected: int):
    assert build_jobs(cores, int(gib * 1024**3)) == expected


def test_exact_filter_does_not_match_a_longer_name():
    pattern = re.compile(exact_filter(["pubsub_fanout/1", "kv_store/get"]))
    assert pattern.search("pubsub_fanout/1")
    assert not pattern.search("pubsub_fanout/128")


def test_a_failed_bench_is_a_problem_and_the_rest_is_kept(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    def run_bench(repo: Path, target: str, names=None, env=None) -> tuple[str, int]:
        if target == "crashes" and repo != tmp_path / "baseline":
            return "", 101
        return bencher_line(f"{target}/a", Timing(100, 1)) + "\n", 0

    monkeypatch.setattr(bench_release, "run_bench", run_bench)
    monkeypatch.setattr(bench_release, "build", lambda repo: True)
    monkeypatch.setattr(bench_release, "bench_targets", lambda repo: ["works", "crashes"])
    monkeypatch.setenv("GITHUB_OUTPUT", str(tmp_path / "outputs"))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(tmp_path / "summary"))
    monkeypatch.chdir(tmp_path)

    code = bench_release.main([
        "run", "--version", "v2", "--baseline", "iii/v1", "--baseline-dir", "baseline", "--scratch", "scratch",
    ])

    assert code == 0
    assert (tmp_path / "outputs").read_text() == "regressions=0\ncompared=1\nproblems=1\n"
    assert json.loads((tmp_path / "bench-compare.json").read_text())["problems"] == ["crashes of v2 failed (exit code 101)"]
    assert "Incomplete run" in (tmp_path / "summary").read_text()
    assert "works/a" in (tmp_path / "bench-output.txt").read_text()


def test_a_release_without_any_result_fails_and_still_reports(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setattr(bench_release, "run_bench", lambda *_: ("resource crashes wall_s=1 user_s=1 sys_s=0 maxrss_kb=1\n", 101))
    monkeypatch.setattr(bench_release, "build", lambda repo: True)
    monkeypatch.setattr(bench_release, "bench_targets", lambda repo: ["crashes"])
    monkeypatch.setenv("GITHUB_OUTPUT", str(tmp_path / "outputs"))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(tmp_path / "summary"))
    monkeypatch.chdir(tmp_path)

    assert bench_release.main(["run", "--version", "v2", "--scratch", "scratch"]) == 1
    assert (tmp_path / "outputs").read_text() == "regressions=0\ncompared=0\nproblems=2\n"
    assert json.loads((tmp_path / "bench-compare.json").read_text())["problems"] == [
        "crashes of v2 failed (exit code 101)",
        "no benchmark of v2 gave a result",
    ]
    assert "Incomplete run" in (tmp_path / "summary").read_text()
    assert "resource crashes" in (tmp_path / "bench-output.txt").read_text()


def confirm_with(first: tuple[int, int], rounds: list[tuple[int, int] | None]):
    comparisons = {"b": Comparison("b", [first])}
    order: list[str] = []

    def measure(version: str, names: list[str]) -> dict[str, Timing]:
        pair = rounds[len(order) // 2]
        order.append(version)
        return {} if pair is None else {n: Timing(pair[version == "current"], 0) for n in names}

    unknown = confirm(comparisons, measure)
    assert unknown == (["b"] if None in rounds else [])
    return comparisons["b"], order


def test_a_benchmark_slower_every_time_is_a_regression():
    comparison, order = confirm_with((100, 130), [(100, 125), (100, 140)])
    assert comparison.is_regression()
    assert order == ["current", "baseline", "baseline", "current"]


@pytest.mark.parametrize("rounds", [[(100, 105)], [(100, 130), (100, 119)], [None]])
def test_a_benchmark_that_recovers_is_not_a_regression(rounds: list[tuple[int, int] | None]):
    comparison, order = confirm_with((100, 130), rounds)
    assert not comparison.is_regression()
    assert len(order) == 2 * len(rounds)


def test_a_benchmark_within_the_threshold_does_not_run_again():
    comparison, order = confirm_with((100, 120), [])
    assert not comparison.is_regression()
    assert order == []


def test_regression_comment_lists_the_largest_change_first():
    small = Comparison("small", [(100, 130)] * 3)
    large = Comparison("large", [(1000, 2000)] * 3)
    text = regression_comment([small, large], "v0.28.2", "v0.28.1", "https://example.com/run")
    assert "| `large` | 1.00 µs | 2.00 µs | +100% |\n| `small` | 100 ns | 130 ns | +30% |" in text
    assert "@iii-hq/engine" in text
