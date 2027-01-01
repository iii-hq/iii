"""Offline tests of compare.py on synthetic lane reports (run by selftest.sh)."""

import copy
import json
import os
import tempfile
import unittest

import compare

FINGERPRINT = {"compose_fxproof_block": "a" * 64, "interface": "b" * 64, "main": "c" * 64,
               "env": "d" * 64}


def report(lane, boundary, **over):
    ids = compare.required(lane)
    cases = [{"id": cid, "status": "pass"} for cid in ids]
    base = {
        "schema": "fxproof-report/1", "lane": lane, "expected_boundary": boundary,
        "observed_boundary": boundary, "platform": {"machine": lane.split("-")[0], "kernel": "6.8",
                                                    "image": {"ImageVersion": "20261214.1"}},
        "cases": cases, "summary": {"pass": len(cases), "fail": 0, "gated": 0, "known-gap": 0, "skip": 0},
        "request_fingerprint": dict(FINGERPRINT), "interface": {"fxproof": "1" * 64, "fxmixed": "2" * 64},
        "decisions": {"c5_grades": {"fxproof::allowed": "enforced"}, "c7_effect_set": "FX_DENIED"},
        "breach_shape": ["count", "first", "last", "namespace", "packages", "worker"],
        "event_shape": ["host", "namespace", "port", "worker"],
        "planned": list(ids), "finished_at": "2026-12-17T00:00:00Z",
    }
    base.update(over)
    return base


def set_case(rep, cid, status):
    rep = copy.deepcopy(rep)
    for case in rep["cases"]:
        if case["id"] == cid:
            case["status"] = status
    return rep


class CompareTest(unittest.TestCase):
    def lanes(self, *reports):
        return {r["lane"]: r for r in reports}

    def test_two_claimed_lanes_agree(self):
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), report("x86_64-jail", "jail")))
        self.assertEqual(out["problems"], [])
        self.assertEqual(out["verdict"], "pass")
        self.assertTrue(all(row["equal"] for row in out["same"].values()))

    def test_missing_claimed_lane_fails(self):
        out = compare.compare(self.lanes(report("x86_64-vm", "vm")))
        self.assertIn("x86_64-jail: no report", out["problems"])
        self.assertEqual(out["verdict"], "fail")

    def test_failed_case_on_a_claimed_lane_fails(self):
        jail = set_case(report("x86_64-jail", "jail"), "C7", "fail")
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("failed ['C7']" in p for p in out["problems"]))

    def test_known_gap_on_a_claimed_lane_fails(self):
        vm = set_case(report("x86_64-vm", "vm"), "C5", "known-gap")
        out = compare.compare(self.lanes(vm, report("x86_64-jail", "jail")))
        self.assertTrue(any("cases with no result ['C5']" in p for p in out["problems"]))

    def test_gated_planned_case_on_a_claimed_lane_fails(self):
        # Only a missing input gates a planned case (C15 with no state_version).
        vm = set_case(report("x86_64-vm", "vm"), "C10", "gated")
        out = compare.compare(self.lanes(vm, report("x86_64-jail", "jail")))
        self.assertTrue(any("gated by a missing input ['C10']" in p for p in out["problems"]))

    def test_a_case_with_another_status_fails(self):
        jail = set_case(report("x86_64-jail", "jail"), "C15", "running")
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("cases with no pass {'C15': 'running'}" in p for p in out["problems"]))

    def test_a_plan_without_a_driver_case_fails(self):
        jail = report("x86_64-jail", "jail")
        jail["planned"] = [c for c in jail["planned"] if c != "C15"]
        jail["cases"] = [c for c in jail["cases"] if c["id"] != "C15"]
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("the driver plans" in p for p in out["problems"]))
        self.assertTrue(any("cases missing from the report ['C15']" in p for p in out["problems"]))

    def test_unreadable_reports(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for rep in (report("x86_64-vm", "vm"), report("x86_64-jail", "jail")):
                path = os.path.join(tmp, f"report-{rep['lane']}.json")
                with open(path, "w") as handle:
                    json.dump(rep, handle)
                paths.append(path)
            cut = os.path.join(tmp, "report-aarch64-jail.json")
            with open(cut, "w") as handle:
                handle.write('{"schema": "fxproof-rep')
            lanes, unreadable = compare.load(paths + [cut])
            out = compare.compare(lanes, unreadable)
            self.assertEqual(out["problems"], [])
            self.assertTrue(any(n.startswith("aarch64-jail: unreadable report") for n in out["notes"]))
            with open(paths[1], "w") as handle:
                handle.write("")
            out = compare.compare(*compare.load(paths + [cut]))
            self.assertTrue(any(p.startswith("x86_64-jail: unreadable report") for p in out["problems"]))
            self.assertNotIn("x86_64-jail: no report", out["problems"])

    def test_truncated_report_fails(self):
        jail = report("x86_64-jail", "jail")
        jail["cases"] = [c for c in jail["cases"] if c["id"] not in ("C7", "C10")]
        del jail["finished_at"]
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("cases missing from the report ['C7', 'C10']" in p for p in out["problems"]))
        self.assertTrue(any("did not finish" in p for p in out["problems"]))

    def test_adapter_log_failure_on_a_claimed_lane_fails(self):
        jail = report("x86_64-jail", "jail", adapter_log={"failures": ["11:31: the jail boundary is not available"]})
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("adapter log:" in p for p in out["problems"]))

    def test_wrong_boundary_fails(self):
        jail = report("x86_64-jail", "jail", observed_boundary="vm")
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("boundary vm, expected jail" in p for p in out["problems"]))

    def test_different_request_fails(self):
        jail = report("x86_64-jail", "jail")
        jail["request_fingerprint"]["main"] = "f" * 64
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertFalse(out["same"]["request_fingerprint"]["equal"])
        self.assertTrue(any(p.startswith("request_fingerprint differs") for p in out["problems"]))

    def test_seal_digest_may_differ(self):
        vm, jail = report("x86_64-vm", "vm"), report("x86_64-jail", "jail")
        vm["seal_digest"], jail["seal_digest"] = "sha256:" + "e" * 64, "sha256:" + "f" * 64
        self.assertEqual(compare.compare(self.lanes(vm, jail))["problems"], [])

    def test_no_sealed_start_fails(self):
        jail = set_case(report("x86_64-jail", "jail"), "C4", "fail")
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), jail))
        self.assertTrue(any("did not run the sealed start" in p for p in out["problems"]))
        self.assertTrue(any("did not all run the sealed cases" in p for p in out["problems"]))

    def test_evidence_lane_problems_are_notes(self):
        arm = set_case(report("aarch64-jail", "jail"), "C7", "fail")
        arm["decisions"] = {"c5_grades": {"fxproof::allowed": "confirmed"}}
        out = compare.compare(self.lanes(report("x86_64-vm", "vm"), report("x86_64-jail", "jail"), arm))
        self.assertEqual(out["problems"], [])
        self.assertTrue(any(n.startswith("aarch64-jail: failed") for n in out["notes"]))
        self.assertTrue(any(n.startswith("decisions differs on a lane") for n in out["notes"]))

    def test_cli_writes_json_and_markdown(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for rep in (report("x86_64-vm", "vm"), report("x86_64-jail", "jail")):
                path = os.path.join(tmp, f"report-{rep['lane']}.json")
                with open(path, "w") as handle:
                    json.dump(rep, handle)
                paths.append(path)
            out, md = os.path.join(tmp, "compare.json"), os.path.join(tmp, "summary.md")
            with open(os.devnull, "w") as sink, contextlib_redirect(sink):
                rc = compare.main(paths + ["--out", out, "--summary", md])
            self.assertEqual(rc, 0)
            with open(out) as handle:
                self.assertEqual(json.load(handle)["verdict"], "pass")
            with open(md) as handle:
                self.assertIn("| x86_64-jail | yes |", handle.read())

    def test_case_order(self):
        ids = ["C10", "CB1", "S2", "C2", "C1", "S0", "CB2", "C15"]
        self.assertEqual(sorted(ids, key=compare.case_order), ["S0", "S2", "C1", "C2", "C10", "C15", "CB1", "CB2"])


def contextlib_redirect(target):
    import contextlib
    return contextlib.redirect_stdout(target)


if __name__ == "__main__":
    unittest.main()
