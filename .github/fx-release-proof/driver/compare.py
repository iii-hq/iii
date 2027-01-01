#!/usr/bin/env python3
"""Compare the lane reports: the identical sealed request must give the same decisions.

usage: compare.py <report.json>... --out compare.json [--summary summary.md]

Exit 1 when a claimed lane is missing, failed a case, left a planned case with no result, did not
finish, did not run the sealed cases, saw another boundary than its own, or when the claimed lanes
disagree on the request or a decision. A lane
that is not a claim (aarch64-jail) is compared too, but its problems are notes only.
"""

import argparse
import importlib.util
import json
import re
import sys
from pathlib import Path

SCHEMA = "fxproof-report/1"
CLAIMED = ("x86_64-vm", "x86_64-jail")
SAME = [
    # Not the seal digest: it covers the engine's sealed listener, whose port is new per engine start.
    ("request_fingerprint", "the sealed request: compose block, interface.json, main.py, env"),
    ("interface", "interface.json bytes of fxproof and fxmixed"),
    ("decisions", "grades and effect set decisions at C5, C7, C10"),
    ("breach_shape", "the keys of an engine::fx::breaches entry"),
    ("event_shape", "the keys of an engine::on-fx-breach event"),
]


def required(lane):
    """The cases the driver plans on `lane` (its CASES table, loaded by path: `python3 -I` puts no
    script folder on sys.path)."""
    spec = importlib.util.spec_from_file_location("fxproof", Path(__file__).with_name("fxproof.py"))
    driver = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(driver)
    return [cid for cid, _, _, lanes, _ in driver.CASES if not lanes or lane in lanes]


def load(paths):
    """The reports by lane, and the files that are no report: an unreadable file of a lane that is
    not a claim must not hide the claimed lanes."""
    lanes, unreadable = {}, {}
    for path in paths:
        match = re.search(r"report-([a-z0-9_-]+)\.json$", str(path))
        try:
            with open(path) as handle:
                report = json.load(handle)
            if report.get("schema") != SCHEMA:
                raise ValueError("not an fxproof report")
            lanes[report["lane"]] = report
        except (OSError, ValueError) as error:
            unreadable[match.group(1) if match else str(path)] = f"{type(error).__name__}: {error}"[:300]
    return lanes, unreadable


def compare(lanes, unreadable=None):
    out = {"claimed": list(CLAIMED), "lanes": {}, "same": {}, "problems": [], "notes": []}

    def flag(lane, text):
        (out["problems"] if lane in CLAIMED else out["notes"]).append(f"{lane}: {text}")

    for lane, error in sorted((unreadable or {}).items()):
        flag(lane, f"unreadable report: {error}")
    for lane in CLAIMED:
        if lane not in lanes and lane not in (unreadable or {}):
            out["problems"].append(f"{lane}: no report")
    sealed = {}
    for name, report in sorted(lanes.items()):
        cases = {c["id"]: c["status"] for c in report.get("cases", [])}
        platform = report.get("platform") or {}
        out["lanes"][name] = {
            "claim": name in CLAIMED,
            "machine": platform.get("machine"),
            "kernel": platform.get("kernel"),
            "image": (platform.get("image") or {}).get("ImageVersion"),
            "expected_boundary": report.get("expected_boundary"),
            "observed_boundary": report.get("observed_boundary"),
            "summary": report.get("summary"),
            "cases": cases,
        }
        failed = sorted(cid for cid, status in cases.items() if status == "fail")
        if failed:
            flag(name, f"failed {failed}")
        # A lane stopped by the job timeout still uploads its report: each planned case must be
        # there with a result, and the run must have finished. A gate by lane is not planned, so a
        # planned case that is gated lacks an input (C15 with no state_version): not a proof.
        planned = report.get("planned") or []
        if not planned:
            flag(name, "the report has no planned case list")
        want = required(name)
        if planned and planned != want:
            flag(name, f"planned cases {planned}, the driver plans {want}")
        planned = want
        missing = [cid for cid in planned if cid not in cases]
        if missing:
            flag(name, f"cases missing from the report {missing}")
        unsettled = [cid for cid in planned if cases.get(cid) in ("skip", "known-gap")]
        if unsettled:
            flag(name, f"cases with no result {unsettled}")
        gated = [cid for cid in planned if cases.get(cid) == "gated"]
        if gated:
            flag(name, f"planned cases gated by a missing input {gated}")
        other = {cid: cases[cid] for cid in planned
                 if cases.get(cid) not in (None, "pass", "fail", "skip", "known-gap", "gated")}
        if other:
            flag(name, f"cases with no pass {other}")
        if not report.get("finished_at"):
            flag(name, "the run did not finish")
        for line in (report.get("adapter_log") or {}).get("failures") or []:
            flag(name, f"adapter log: {line}")
        if cases.get("C4") != "pass":
            flag(name, f"did not run the sealed start (C4 {cases.get('C4', 'absent')})")
            continue
        if report.get("observed_boundary") != report.get("expected_boundary"):
            flag(name, f"boundary {report.get('observed_boundary')}, expected {report.get('expected_boundary')}")
        sealed[name] = report

    for key, meaning in SAME:
        values = {n: r.get(key) for n, r in sealed.items()}
        claimed = {n: v for n, v in values.items() if n in CLAIMED}
        distinct_claimed = {json.dumps(v, sort_keys=True) for v in claimed.values()}
        distinct_all = {json.dumps(v, sort_keys=True) for v in values.values()}
        row = {"meaning": meaning, "lanes": sorted(values), "equal": len(distinct_all) <= 1}
        if len(distinct_all) > 1:
            row["values"] = values
        out["same"][key] = row
        if len(distinct_claimed) > 1:
            out["problems"].append(f"{key} differs between the claimed lanes {sorted(claimed)}")
        elif len(distinct_all) > 1:
            out["notes"].append(f"{key} differs on a lane that is not a claim: {sorted(values)}")
        if any(v is None for v in claimed.values()):
            out["problems"].append(f"{key} is missing on a claimed lane")
    if not all(lane in sealed for lane in CLAIMED):
        out["problems"].append(f"the claimed lanes did not all run the sealed cases: {sorted(sealed)}")
    out["verdict"] = "fail" if out["problems"] else "pass"
    return out


def markdown(out):
    lines = [f"### fx release proof: {out['verdict']}", "",
             "| lane | claim | machine | kernel | image | boundary (expected / seen) | pass | fail | gated | known-gap | skip |",
             "|---|---|---|---|---|---|---|---|---|---|---|"]
    for name, row in out["lanes"].items():
        s = row["summary"] or {}
        lines.append(f"| {name} | {'yes' if row['claim'] else 'no (evidence)'} | {row['machine'] or '-'} | "
                     f"{row['kernel'] or '-'} | {row['image'] or '-'} | "
                     f"{row['expected_boundary']} / {row['observed_boundary']} | {s.get('pass', 0)} | "
                     f"{s.get('fail', 0)} | {s.get('gated', 0)} | {s.get('known-gap', 0)} | {s.get('skip', 0)} |")
    ids = sorted({cid for row in out["lanes"].values() for cid in row["cases"]}, key=case_order)
    if ids:
        lines += ["", "| case | " + " | ".join(out["lanes"]) + " |", "|---|" + "---|" * len(out["lanes"])]
        for cid in ids:
            lines.append(f"| {cid} | " + " | ".join(row["cases"].get(cid, "-") for row in out["lanes"].values()) + " |")
    lines += ["", "| same on every sealed lane | equal |", "|---|---|"]
    for key, row in out["same"].items():
        lines.append(f"| {key}: {row['meaning']} | {'yes' if row['equal'] else 'NO'} |")
    for title, items in (("Problems (claimed lanes)", out["problems"]), ("Notes (not a claim)", out["notes"])):
        if items:
            lines += ["", f"**{title}**", ""] + [f"- {item}" for item in items]
    return "\n".join(lines) + "\n"


def case_order(cid):
    prefix = {"S": 0, "C": 1}.get(cid[:1], 2)
    digits = "".join(ch for ch in cid if ch.isdigit())
    return (prefix, cid[:2] == "CB", int(digits or 0), cid)


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("reports", nargs="*")
    parser.add_argument("--out", required=True)
    parser.add_argument("--summary")
    args = parser.parse_args(argv)
    out = compare(*load(args.reports))
    with open(args.out, "w") as handle:
        json.dump(out, handle, indent=2, sort_keys=True)
    text = markdown(out)
    if args.summary:
        with open(args.summary, "w") as handle:
            handle.write(text)
    print(text, end="")
    return 1 if out["problems"] else 0


if __name__ == "__main__":
    sys.exit(main())
