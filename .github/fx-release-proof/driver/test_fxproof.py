"""Offline tests of the pure parts of fxproof.py (run by selftest.sh)."""

import contextlib
import io
import json
import os
import tempfile
import unittest
from pathlib import Path

import fxproof


class RenderTest(unittest.TestCase):
    def test_each_phase_keeps_only_its_containers(self):
        all_names = {name for names in fxproof.PHASES.values() for name in names}
        for phase, names in fxproof.PHASES.items():
            if phase == "state":
                continue
            text = fxproof.render(phase)
            for name in all_names:
                present = f"\n  {name}:\n" in text
                self.assertEqual(present, name in names, f"{phase}: {name}")
            self.assertIn("namespace: fxproof", text)
            self.assertIn(fxproof.ENGINE, text)

    def test_state_phase_needs_a_version(self):
        with self.assertRaises(ValueError):
            fxproof.render("state")
        self.assertIn('version: "1.2.3-fx.2"', fxproof.render("state", state_version="1.2.3-fx.2"))

    def test_override_replaces_one_env_line(self):
        text = fxproof.render("seal", fxproof.C9_ENV)
        env = fxproof.env_of(text, "fxproof")
        self.assertEqual(env["FXPROOF_ALLOW_URL"], "http://localhost:18081/allow")
        self.assertEqual(env["FXPROOF_LABEL"], "v2")
        self.assertEqual(env["FXPROOF_RO_DIR"], str(fxproof.RO))

    def test_unknown_override_is_refused(self):
        with self.assertRaises(ValueError):
            fxproof.render("base", {"FXPROOF_LABEL": "v2"})

    def test_the_request_is_the_same_on_every_lane(self):
        # Nothing in the rendered fxproof block depends on the lane or the host.
        self.assertEqual(fxproof.block_of(fxproof.render("seal"), "fxproof"),
                         fxproof.block_of(fxproof.render("seal"), "fxproof"))
        block = fxproof.block_of(fxproof.render("seal"), "fxproof")
        self.assertIn("sealed: true", block)
        self.assertIn("run: iii call sandbox::start worker=fxproof", block)

    def test_listener_address_is_outside_the_alias_pool(self):
        a, b, c, _ = (int(x) for x in fxproof.LISTEN_IP.split("."))
        self.assertFalse((a, b) == (198, 18) and c <= 16, "198.18.0.1-198.18.16.0 is the guest alias pool")
        self.assertIn(fxproof.LISTEN_IP, fxproof.render("seal"))

    def test_owner_ports_never_render(self):
        for phase in ("base", "seal", "plain", "mixed", "slow"):
            text = fxproof.render(phase)
            for port in fxproof.OWNER_PORTS:
                self.assertNotIn(f":{port}", text)

    def test_c11_marker_is_in_main(self):
        self.assertIn("PROOF_REVISION = 1 ", (fxproof.PROJECT_SRC / "fxproof" / "main.py").read_text())


class ParseTest(unittest.TestCase):
    def test_error_line_of_iii_call(self):
        stderr = 'warn: x\nError: {"code":"FX_DENIED","message":"worker fxcaller refuses fxproof::allowed"}\n'
        self.assertEqual(fxproof.error_of(stderr)["code"], "FX_DENIED")
        self.assertIsNone(fxproof.error_of("nothing"))
        self.assertEqual(fxproof.error_of("Error: engine unreachable")["message"], "engine unreachable")

    def test_codes_in_last_error(self):
        text = "container 'fxproof': sealed start: FX_SEAL_START_REFUSED: S501 folder is outside the host roots"
        self.assertEqual(fxproof.codes_in(text), ["FX_SEAL_START_REFUSED", "S501"])

    def test_ready_and_build_lines(self):
        line = "[compose] fxproof: sealed run ready: boundary jail, seal sha256:" + "a" * 64
        self.assertEqual(fxproof.READY_RE.findall(line), [("fxproof", "jail", "sha256:" + "a" * 64)])
        self.assertEqual(fxproof.BUILD_RE.findall("[build] iii: build jail on docker.io/iiidev/python:latest"),
                         [("jail", "docker.io/iiidev/python:latest")])
        self.assertEqual(fxproof.BUILD_RE.findall("iii: build VM on python")[0][0], "VM")

    def test_parse_json_with_a_prefix(self):
        self.assertEqual(fxproof.parse_json('note\n{"a": 1}'), {"a": 1})
        self.assertIsNone(fxproof.parse_json(""))

    def test_tree_manifest_skips_links_and_fifos(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "a").mkdir()
            (root / "a" / "f.txt").write_text("f\n")
            (root / "top.txt").write_text("t\n")
            os.symlink("top.txt", root / "link.txt")
            os.mkfifo(root / "fifo")
            os.link(root / "top.txt", root / "hard.txt")
            manifest = fxproof.tree_manifest(root)
            self.assertEqual(manifest["files"], 3)


class AdapterLogTest(unittest.TestCase):
    def test_jail_unavailable_lines(self):
        sibling = f"{fxproof.ADAPTER.parent / 'iii-jail'} probe failed (exit status: 111): iii-jail: write /proc/self/setgroups"
        line = "stderr\t{at}  INFO sandbox_libkrun::sandbox_daemon::jail: the jail boundary is not available reason={r}\n"
        with tempfile.TemporaryDirectory() as tmp:
            logs, project = Path(tmp) / "logs", Path(tmp) / "project"
            (logs / "u-1-logs").mkdir(parents=True)
            (project / ".iii").mkdir(parents=True)
            text = (line.format(at="2026-12-17T11:30:10.072810Z", r=sibling)
                    + line.format(at="2026-12-17T11:31:00.5Z", r=sibling)
                    + line.format(at="2026-12-17T11:29:00Z", r="/usr/local/libexec/iii/iii-jail probe failed"))
            (logs / "u-1-logs" / "compose_fxproof_logs_sandbox-libkrun.log").write_text(text)
            (project / ".iii" / "sandbox-libkrun.log").write_text(text)  # a copy: counted once
            proof = fxproof.Proof.__new__(fxproof.Proof)
            proof.root_step_at = fxproof.datetime(2026, 12, 17, 11, 30, 20, tzinfo=fxproof.timezone.utc)
            old = fxproof.LOGS, fxproof.PROJECT
            fxproof.LOGS, fxproof.PROJECT = logs, project
            try:
                out = proof.jail_unavailable_lines()
            finally:
                fxproof.LOGS, fxproof.PROJECT = old
        self.assertEqual([r["expected"] for r in out["jail_unavailable"]], [False, True, False])
        self.assertEqual(len(out["failures"]), 2)
        proof.root_step_at = None
        with tempfile.TemporaryDirectory() as tmp:
            old = fxproof.LOGS, fxproof.PROJECT
            fxproof.LOGS = fxproof.PROJECT = Path(tmp)
            try:
                self.assertEqual(proof.jail_unavailable_lines()["failures"], [])
            finally:
                fxproof.LOGS, fxproof.PROJECT = old


class CliTest(unittest.TestCase):
    def run_main(self, *argv):
        out = io.StringIO()
        old = os.sys.argv
        os.sys.argv = ["fxproof.py", *argv]
        try:
            with contextlib.redirect_stdout(out):
                rc = fxproof.main()
        finally:
            os.sys.argv = old
        return rc, out.getvalue()

    def test_plan_lists_every_case(self):
        rc, out = self.run_main("plan", "--lane", "x86_64-vm")
        self.assertEqual(rc, 0)
        for cid, *_ in fxproof.CASES:
            self.assertIn(f"  {cid}", out)

    def test_dry_run_gates_by_lane(self):
        rc, out = self.run_main("run", "--dry-run", "--lane", "x86_64-vm", "--build", ".", "--report", "/dev/null")
        plan = json.loads(out)["cases"]
        self.assertEqual(rc, 0)
        self.assertEqual(plan["C12"], "runs")
        self.assertEqual(plan["CB1"], "gated")
        self.assertEqual(plan["CB2"], "gated")
        rc, out = self.run_main("run", "--dry-run", "--lane", "aarch64-jail", "--build", ".", "--report", "/dev/null")
        plan = json.loads(out)["cases"]
        self.assertEqual((plan["C12"], plan["CB1"], plan["C4"]), ("gated", "runs", "runs"))

    def test_run_refuses_outside_a_hosted_runner(self):
        env = {k: os.environ.pop(k) for k in ("GITHUB_ACTIONS", "RUNNER_ENVIRONMENT") if k in os.environ}
        try:
            with self.assertRaises(SystemExit):
                self.run_main("run", "--lane", "x86_64-vm", "--build", ".", "--report", "/dev/null")
        finally:
            os.environ.update(env)

    def test_summary_of_a_report(self):
        report = {"lane": "x86_64-jail", "claim": True, "expected_boundary": "jail", "observed_boundary": "jail",
                  "platform": {"kernel": "6.8", "image": {"ImageVersion": "1"}},
                  "cases": [{"id": "C4", "title": "sealed start", "status": "pass", "seconds": 1.0},
                            {"id": "C7", "title": "breach", "status": "fail", "seconds": 2.0, "failures": ["a | b"]}]}
        with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as handle:
            json.dump(report, handle)
        try:
            rc, out = self.run_main("summary", handle.name)
        finally:
            os.unlink(handle.name)
        self.assertEqual(rc, 0)
        self.assertIn("| C7 breach | fail | 2.0 | a / b |", out)


if __name__ == "__main__":
    unittest.main()
