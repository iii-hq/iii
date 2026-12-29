#!/usr/bin/env python3
"""Benchmark a release against the previous stable one, on the same machine.

Used by .github/workflows/bench-release.yml. The published history
(gh-pages dev/bench) compares runs made on different machines, and the machine
alone moves the timings by up to 60%, so it cannot tell a regression from a
slower runner. This script measures both versions in the same job:

1. each bench binary runs for the baseline and then for the release, so the two
   numbers of a benchmark are taken minutes apart;
2. a benchmark that got slower than the threshold runs again, CONFIRM_ROUNDS
   times with the order of the versions swapped. It is a regression only when
   it is slower than the threshold every time.

What could not be measured (a bench that crashed, a baseline that does not
build) is a problem: the results are still written, and the workflow publishes
them, says the run is incomplete and fails.

Subcommands:
  baseline   print the tag of the stable release to compare with
  run        run the benchmarks and write the results
"""
from __future__ import annotations

import argparse
import json
import os
import re
import statistics
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Iterable

PACKAGE = "iii"
THRESHOLD = 1.20
CONFIRM_ROUNDS = 2
# The release profile links each bench with full LTO: 2.4 GiB per rustc, 3.4 for the iii binary (0.28.2).
# Cargo starts one per core, which ran a runner with 16 cores and 9 GiB out of memory.
GIB_PER_BUILD_JOB = 3

STABLE_TAG_RE = re.compile(r"^iii/v(\d+)\.(\d+)\.(\d+)$")
RELEASE_TAG_RE = re.compile(r"^iii/v(\d+)\.(\d+)\.(\d+)(?:-.+)?$")
TEST_RE = re.compile(r"^test (?P<name>.+?) \.\.\.(?: (?P<rest>.*))?$")
RESULT_RE = re.compile(r"bench:\s+(?P<value>[\d,]+) ns/iter \(\+/- (?P<spread>[\d,]+)\)")


@dataclass(frozen=True)
class Timing:
    value: int
    spread: int


@dataclass
class Comparison:
    """One benchmark: a (baseline, current) pair in ns/iter for each time both versions ran."""

    name: str
    pairs: list[tuple[int, int]] = field(default_factory=list)

    @property
    def baseline(self) -> float:
        return statistics.median(b for b, _ in self.pairs)

    @property
    def current(self) -> float:
        return statistics.median(c for _, c in self.pairs)

    def is_regression(self, threshold: float = THRESHOLD, rounds: int = CONFIRM_ROUNDS) -> bool:
        return len(self.pairs) == rounds + 1 and all(is_slower(b, c, threshold) for b, c in self.pairs)


def is_slower(baseline: int, current: int, threshold: float = THRESHOLD) -> bool:
    return baseline > 0 and current / baseline > threshold


def previous_stable(ref_name: str, tags: Iterable[str]) -> str | None:
    """The newest stable tag below the release `ref_name`, or the newest one of all for any other ref.

    A prerelease compares with the stable release before it: 0.28.2-rc.1 and 0.28.2 both with 0.28.1.
    """
    release = RELEASE_TAG_RE.match(ref_name)
    limit = tuple(map(int, release.groups())) if release else None
    stable = {}
    for tag in tags:
        m = STABLE_TAG_RE.match(tag.strip())
        if m:
            version = tuple(map(int, m.groups()))
            if limit is None or version < limit:
                stable[version] = tag.strip()
    return stable[max(stable)] if stable else None


def parse_timings(output: str) -> dict[str, Timing]:
    """The timings criterion printed with `--output-format bencher`.

    Criterion prints `test <name> ... ` before measuring and `bench: ...` after. What the engine logs to
    stdout in between lands on the same line, so the result can come lines later (startup_bench).
    """
    timings: dict[str, Timing] = {}
    pending: str | None = None
    for line in output.splitlines():
        started = TEST_RE.match(line)
        if started:
            pending = started["name"]
        result = RESULT_RE.search(line)
        if result and pending is not None:
            timings[pending] = Timing(int(result["value"].replace(",", "")), int(result["spread"].replace(",", "")))
            pending = None
    return timings


def bencher_line(name: str, timing: Timing) -> str:
    return f"test {name} ... bench: {timing.value:>11} ns/iter (+/- {timing.spread})"


def exact_filter(names: Iterable[str]) -> str:
    """The criterion filter (a regex) that selects exactly `names`."""
    return "^(" + "|".join(re.escape(n) for n in sorted(names)) + ")$"


def confirm(
    comparisons: dict[str, Comparison],
    measure: Callable[[str, list[str]], dict[str, Timing]],
    rounds: int = CONFIRM_ROUNDS,
) -> list[str]:
    """Measure again what looks slower, swapping the order of the versions, until it stops looking slower.

    `measure(version, names)` runs `names` for "baseline" or "current". Returns the benchmarks that gave no
    result when run again: whether they are regressions is not known.
    """
    unknown: list[str] = []
    suspects = [c for c in comparisons.values() if c.pairs and is_slower(*c.pairs[0])]
    for i in range(rounds):
        if not suspects:
            break
        names = [c.name for c in suspects]
        print(f"\nConfirming {len(names)} benchmark(s), round {i + 1} of {rounds}: {', '.join(names)}", flush=True)
        order = ("current", "baseline") if i % 2 == 0 else ("baseline", "current")
        results = {version: measure(version, names) for version in order}
        still = []
        for c in suspects:
            b, n = results["baseline"].get(c.name), results["current"].get(c.name)
            if b is None or n is None:
                unknown.append(c.name)
                continue
            c.pairs.append((b.value, n.value))
            if is_slower(b.value, n.value):
                still.append(c)
        suspects = still
    return unknown


def format_ns(ns: float) -> str:
    for unit, size in (("s", 1e9), ("ms", 1e6), ("µs", 1e3)):
        if ns >= size:
            return f"{ns / size:.2f} {unit}"
    return f"{ns:.0f} ns"


def regression_comment(regressions: list[Comparison], version: str, baseline: str, run_url: str) -> str:
    rows = "\n".join(
        f"| `{c.name}` | {format_ns(c.baseline)} | {format_ns(c.current)} | {(c.current / c.baseline - 1) * 100:+.0f}% |"
        for c in sorted(regressions, key=lambda c: c.baseline / c.current)
    )
    return (
        f"## Performance regression in {version}\n\n"
        f"Slower than {baseline} by more than {(THRESHOLD - 1) * 100:.0f}% in each of {CONFIRM_ROUNDS + 1} runs, "
        f"both versions on the same machine ([workflow run]({run_url})). The table has the medians.\n\n"
        f"| Benchmark | {baseline} | {version} | Change |\n|---|---|---|---|\n{rows}\n\n"
        "CC: @iii-hq/engine\n"
    )


def summary(
    comparisons: dict[str, Comparison],
    regressions: list[Comparison],
    problems: list[str],
    version: str,
    baseline: str | None,
) -> str:
    incomplete = "".join(["\n**Incomplete run**\n\n", *(f"- {p}\n" for p in problems)]) if problems else ""
    if baseline is None:
        return "No earlier stable release to compare with.\n" + incomplete
    if not comparisons:
        return f"{version} was not compared with {baseline}.\n" + incomplete
    first = sum(1 for c in comparisons.values() if is_slower(*c.pairs[0]))
    names = "".join(f"\n- `{c.name}`" for c in regressions)
    return (
        f"{version} against {baseline}, on the same machine: {len(comparisons)} benchmarks compared, "
        f"{first} looked slower at first, **{len(regressions)}** confirmed.\n{names}\n"
        + incomplete
    )


def bench_targets(repo: Path) -> list[str]:
    out = subprocess.run(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=repo, check=True, stdout=subprocess.PIPE, text=True,
    ).stdout
    package = next(p for p in json.loads(out)["packages"] if p["name"] == PACKAGE)
    return [t["name"] for t in package["targets"] if "bench" in t["kind"]]


def build_jobs(cores: int, memory_bytes: int) -> int:
    """How many rustc processes fit the machine, at most one per core."""
    return max(1, min(cores, memory_bytes // (GIB_PER_BUILD_JOB * 1024**3)))


def build(repo: Path) -> bool:
    memory = os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")
    jobs = build_jobs(os.cpu_count() or 1, memory)
    print(f"::group::Build the benchmarks of {repo} ({jobs} jobs, {memory / 1024**3:.1f} GiB of memory)", flush=True)
    cmd = ["cargo", "bench", "--locked", "-p", PACKAGE, "--bench", "*", "--no-run", "--jobs", str(jobs)]
    code = subprocess.run(cmd, cwd=repo).returncode
    print("::endgroup::", flush=True)
    return code == 0


def run_bench(repo: Path, target: str, names: list[str] | None = None, env: dict[str, str] | None = None) -> tuple[str, int]:
    """Run one bench binary (only `names` of it, when given), echo its output and return it with the exit code."""
    cmd = ["cargo", "bench", "--locked", "-p", PACKAGE, "--bench", target, "--", "--output-format", "bencher"]
    if names is not None:
        cmd.append(exact_filter(names))
    lines = []
    with subprocess.Popen(
        cmd, cwd=repo, stdout=subprocess.PIPE, text=True, errors="replace", env={**os.environ, **(env or {})}
    ) as proc:
        assert proc.stdout is not None
        for line in proc.stdout:
            print(line, end="", flush=True)
            lines.append(line)
    return "".join(lines), proc.returncode


def cpu_model() -> str:
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return "unknown"


def command_run(args: argparse.Namespace) -> int:
    machine = {"cpu": cpu_model(), "cores": os.cpu_count()}
    print(f"Machine: {machine['cpu']}, {machine['cores']} cores", flush=True)
    current_dir = Path.cwd()
    baseline_dir = args.baseline_dir.resolve() if args.baseline_dir else None
    baseline_label = args.baseline.removeprefix("iii/") if baseline_dir else None

    if not build(current_dir):
        print("::error::the benchmarks do not build")
        return 1
    problems: list[str] = []

    def bench(repo: Path, label: str, target: str, names: list[str] | None = None, env: dict[str, str] | None = None) -> str:
        print(f"\n== {target}: {label}", flush=True)
        output, code = run_bench(repo, target, names, env)
        if code != 0:
            problems.append(f"{target} of {label} failed (exit code {code})")
        return output

    baseline_targets: set[str] = set()
    if baseline_dir:
        if build(baseline_dir):
            baseline_targets = set(bench_targets(baseline_dir))
        else:
            problems.append(f"the benchmarks of {baseline_label} do not build")

    current: dict[str, Timing] = {}
    baseline: dict[str, Timing] = {}
    target_of: dict[str, str] = {}
    resources: list[str] = []
    for target in bench_targets(current_dir):
        if baseline_dir and target in baseline_targets:
            baseline |= parse_timings(bench(baseline_dir, baseline_label, target))
        output = bench(current_dir, args.version, target)
        timings = parse_timings(output)
        current |= timings
        target_of |= dict.fromkeys(timings, target)
        # Printed by the runner bench-release.yml installs: CPU and memory of the binary.
        resources += [line for line in output.splitlines() if line.startswith("resource ")]

    if not current:
        problems.append(f"no benchmark of {args.version} gave a result")
    args.output.write_text("\n".join([bencher_line(n, t) for n, t in current.items()] + resources) + "\n")

    comparisons = {n: Comparison(n, [(baseline[n].value, t.value)]) for n, t in current.items() if n in baseline}

    def measure(version: str, names: list[str]) -> dict[str, Timing]:
        repo = current_dir if version == "current" else baseline_dir
        assert repo is not None
        by_target: dict[str, list[str]] = {}
        for name in names:
            by_target.setdefault(target_of[name], []).append(name)
        results: dict[str, Timing] = {}
        for target, selected in by_target.items():
            # Kept out of target/criterion, which is uploaded as the raw data of the full run.
            env = {"CRITERION_HOME": str(args.scratch.resolve() / version)}
            label = args.version if version == "current" else baseline_label
            results |= parse_timings(bench(repo, label, target, selected, env))
        return results

    problems += [f"{name} looked slower and gave no result when run again" for name in confirm(comparisons, measure)]
    regressions = [c for c in comparisons.values() if c.is_regression()]

    args.report.write_text(json.dumps({
        "schema": 1,
        "version": args.version,
        "baseline": baseline_label,
        "machine": machine,
        "threshold": THRESHOLD,
        "problems": problems,
        "benches": [
            {"name": c.name, "runs": c.pairs, "regression": c.is_regression()} for c in comparisons.values()
        ],
    }, indent=1) + "\n")
    text = summary(comparisons, regressions, problems, args.version, baseline_label)
    print("\n" + text)
    for problem in problems:
        print(f"::error::{problem}")
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a") as f:
            f.write(text)
    if path := os.environ.get("GITHUB_OUTPUT"):
        with open(path, "a") as f:
            f.write(f"regressions={len(regressions)}\ncompared={len(comparisons)}\nproblems={len(problems)}\n")
    if regressions:
        assert baseline_label is not None
        args.comment.write_text(regression_comment(regressions, args.version, baseline_label, args.run_url))
    # Without a timing there is nothing to add to the history.
    return 0 if current else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    base = commands.add_parser("baseline")
    base.add_argument("ref_name", help="the tag being released, or any other ref")
    run = commands.add_parser("run")
    run.add_argument("--version", required=True, help="label of the version under test (the working directory)")
    run.add_argument("--baseline", default="", help="tag of the baseline")
    run.add_argument("--baseline-dir", type=Path, help="checkout of the baseline; without it nothing is compared")
    run.add_argument("--scratch", type=Path, required=True, help="folder for the criterion data of the repeated runs")
    run.add_argument("--run-url", default="")
    run.add_argument("--output", type=Path, default=Path("bench-output.txt"))
    run.add_argument("--report", type=Path, default=Path("bench-compare.json"))
    run.add_argument("--comment", type=Path, default=Path("bench-comment.md"))
    args = parser.parse_args(argv)

    if args.command == "baseline":
        tags = subprocess.run(["git", "tag", "-l", "iii/v*"], check=True, stdout=subprocess.PIPE, text=True).stdout
        print(previous_stable(args.ref_name, tags.splitlines()) or "")
        return 0
    return command_run(args)


if __name__ == "__main__":
    sys.exit(main())
