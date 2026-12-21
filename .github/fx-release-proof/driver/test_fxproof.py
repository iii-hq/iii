"""Offline tests of the pure parts of fxproof.py (run by selftest.sh)."""

import base64
import contextlib
import hashlib
import io
import json
import os
import re
import shutil
import stat
import subprocess
import tempfile
import types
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

    def test_each_function_with_no_case_has_a_grade(self):
        self.assertEqual(set(fxproof.NO_CASE_GRADES), set(fxproof.FXPROOF_FUNCTIONS) - set(fxproof.CONFIRMED))


class CheckErrorsTest(unittest.TestCase):
    TAIL = ", and the check found no effect in its code: the check cannot read what its code does"

    def test_the_errors_of_the_functions_with_no_case(self):
        errors = [f"fxproof::thread: no case calls it (main.py:152 did not run){self.TAIL}",
                  f"fxproof::start_info: no case calls it{self.TAIL}"]
        self.assertEqual(fxproof.unread_of("fxproof", errors), (["fxproof::thread", "fxproof::start_info"], []))

    def test_the_error_of_fxmixed_denied(self):
        errors = [f"fxmixed::denied: no case calls it (main.py:108 did not run){self.TAIL}"]
        self.assertEqual(fxproof.unread_of("fxmixed", errors), (["fxmixed::denied"], []))
        self.assertEqual(fxproof.unread_of("fxproof", errors), ([], errors))

    def test_other_errors_stay(self):
        errors = [f"fxproof::allowed: no case calls it{self.TAIL}",
                  "fxproof::thread: write of the file /x: seen, no type on a line that ran",
                  f"fxmixed::run: no case calls it{self.TAIL}"]
        self.assertEqual(fxproof.unread_of("fxproof", errors[:2]), ([], errors[:2]))
        self.assertEqual(fxproof.unread_of("fxmixed", errors[2:]), ([], errors[2:]))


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


class EngineAnswersTest(unittest.TestCase):
    def test_a_busy_project_is_an_answer(self):
        """compose::status fails with PROJECT_BUSY after 2 s while a change holds the project:
        the engine answered."""
        busy = 'Error: {"code":"PROJECT_BUSY","message":"the project is busy: compose::up holds it"}\n'
        cases = [(0, "", True), (1, busy, True),
                 (1, 'Error: {"code":"TIMEOUT","message":"no answer"}\n', False),
                 (1, "Error: engine unreachable\n", False)]
        for rc, stderr, want in cases:
            host = types.SimpleNamespace(run=lambda cmd, timeout=None, rc=rc, stderr=stderr:
                                         subprocess.CompletedProcess(cmd, rc, "{}" if rc == 0 else "", stderr))
            proof = fxproof.Proof.__new__(fxproof.Proof)
            proof.iii = fxproof.Iii.__new__(fxproof.Iii)
            proof.iii.host, proof.iii.bin = host, "iii"
            proof.port_open = lambda port: True
            self.assertEqual(proof.engine_answers(), want, stderr)
        proof.port_open = lambda port: False
        self.assertFalse(proof.engine_answers())


class V1RootStepTest(unittest.TestCase):
    def test_the_planted_profile_is_the_v1_text(self):
        """The text of workers iii-init jail/install.rs (v1), byte for byte."""
        jail = fxproof.V1_PROFILE.format(what=fxproof.V1_COPIES["iii-jail"], name="iii-jail",
                                         installed="/usr/local/libexec/iii/iii-jail")
        self.assertEqual(jail, "# Written by `iii-jail install`. Lets the iii sandbox launcher create a\n"
                               "# user namespace and keep its capabilities there.\n"
                               "abi <abi/4.0>,\ninclude <tunables/global>\n\n"
                               "profile iii-jail /usr/local/libexec/iii/iii-jail flags=(unconfined) {\n"
                               "  userns,\n\n  include if exists <local/iii-jail>\n}\n")

    def test_loaded_v1_profiles(self):
        listing = "iii-door (unconfined)\niii-sealed-vmm (unconfined)\nfirefox (unconfined)\niii-jail (unconfined)\n"
        proof = fxproof.Proof.__new__(fxproof.Proof)
        proof.host = types.SimpleNamespace(sudo=lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, listing, ""))
        self.assertEqual(proof.v1_profiles_loaded(), ["iii-jail", "iii-sealed-vmm"])
        proof.host = types.SimpleNamespace(sudo=lambda cmd, **kw: subprocess.CompletedProcess(cmd, 1, "", "denied"))
        self.assertIsNone(proof.v1_profiles_loaded())  # unknown, not "none loaded"


class AdoptionTest(unittest.TestCase):
    """C2 grades the running adapter's adoption of the root step from the moment the step
    returns, and slow checks of the installed door do not eat that time."""

    def c2(self, jail_at, door_checks_take):
        clock = {"now": 1000.0}
        step_at = {}
        proof = fxproof.Proof.__new__(fxproof.Proof)
        proof.lane = {"kvm": False}
        proof.report = {"platform": {"apparmor_restrict_unprivileged_userns": "1"},
                        "door": {"key_id": "k"}}
        proof.root_step_at = None
        proof.kvm = lambda want: want
        proof.plant_v1_root_step = lambda: {"planted": True}
        proof.up = lambda *a, **k: None
        seal = "jail: root step needed again: the v1 root step is installed: sudo x/iii-door install"
        ready = {"boundaries": ["jail"], "features": ["worker.seal"], "contract": {"major": 1, "minor": 8},
                 "seal_limits": {"files": None, "folders": None, "mixed": True, "writable_folders": True}}

        def info():
            if not step_at:
                return {"features": [], "seal_unavailable": [seal.replace("x/", f"{fxproof.DOOR.parent}/")]}, {}
            return (ready if clock["now"] >= step_at["t"] + jail_at else {"boundaries": []}), {}
        proof.adapter_info_settled = info

        def sudo(cmd, **kw):
            step_at["t"] = clock["now"]
            return subprocess.CompletedProcess(cmd, 0, "installed", "")
        proof.host = types.SimpleNamespace(sudo=sudo)

        def door_installed():
            clock["now"] += door_checks_take
            return {}, []
        proof.door_installed = door_installed
        fake_time = types.SimpleNamespace(monotonic=lambda: clock["now"],
                                          sleep=lambda s: clock.__setitem__("now", clock["now"] + s))
        with tempfile.TemporaryDirectory() as tmp:
            old = fxproof.DOOR, fxproof.time
            fxproof.DOOR, fxproof.time = Path(tmp) / "iii-door", fake_time
            fxproof.DOOR.write_text("")
            try:
                return proof.c2_root_step(None)
            finally:
                fxproof.DOOR, fxproof.time = old

    def test_slow_door_checks_do_not_fail_adoption(self):
        out = self.c2(jail_at=12, door_checks_take=100)
        self.assertTrue(out["observed"]["door"]["adopted_without_restart"])
        self.assertEqual(out["failures"], [])

    def test_a_jail_after_45_s_is_not_adoption(self):
        out = self.c2(jail_at=60, door_checks_take=0)
        self.assertFalse(out["observed"]["door"]["adopted_without_restart"])
        self.assertIn("the running adapter did not take the root step within 45 s", out["failures"])


class AdapterLogTest(unittest.TestCase):
    def test_jail_unavailable_lines(self):
        door = f"root step needed: sudo {fxproof.DOOR} install"
        line = "stderr\t{at}  INFO sandbox_libkrun::sandbox_daemon::jail: the jail boundary is not available reason={r}\n"
        with tempfile.TemporaryDirectory() as tmp:
            logs, project = Path(tmp) / "logs", Path(tmp) / "project"
            (logs / "u-1-logs").mkdir(parents=True)
            (project / ".iii").mkdir(parents=True)
            text = (line.format(at="2026-12-17T11:30:10.072810Z", r=door)
                    + line.format(at="2026-12-17T11:31:00.5Z", r=door)
                    + line.format(at="2026-12-17T11:29:00Z", r="jail probe failed: write /proc/self/setgroups"))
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


@unittest.skipUnless(shutil.which("openssl"), "needs openssl")
class SignTest(unittest.TestCase):
    """sign.sh against the format of the door, rebuilt here byte by byte."""

    LINE = re.compile(r"iii-sig v1\nrole (vmm|jail)\narch (x86_64|aarch64)\nepoch (0|[1-9][0-9]*)\n"
                      r"key ([0-9a-f]{16})\nsig ([A-Za-z0-9+/]{86}==)\n\Z")

    def sign(self, tmp, role="jail", arch="x86_64", epoch="7", payload=b"payload bytes\n", out="p.iii-sig"):
        (tmp / "payload").write_bytes(payload)
        return subprocess.run(["bash", str(fxproof.SIGN_SH), "sign", str(tmp / "key.pem"), role, arch, epoch,
                               str(tmp / "payload"), str(tmp / out)], capture_output=True, text=True)

    def test_keygen_and_signature_file(self):
        with tempfile.TemporaryDirectory() as name:
            tmp = Path(name)
            key_id = subprocess.run(["bash", str(fxproof.SIGN_SH), "keygen", name], capture_output=True,
                                    text=True, check=True).stdout.strip()
            self.assertEqual(stat.S_IMODE((tmp / "key.pem").stat().st_mode), 0o600)
            pub = (tmp / "key.pub").read_text()
            self.assertRegex(pub, r"\A[0-9a-f]{64}\n\Z")
            self.assertEqual(key_id, hashlib.sha256(bytes.fromhex(pub)).hexdigest()[:16])
            res = self.sign(tmp, role="vmm", epoch="4294967295")
            self.assertEqual(res.returncode, 0, res.stderr)
            text = (tmp / "p.iii-sig").read_text()
            m = self.LINE.match(text)
            self.assertIsNotNone(m, text)
            self.assertEqual(m.groups()[:4], ("vmm", "x86_64", "4294967295", key_id))
            self.assertEqual(stat.S_IMODE((tmp / "p.iii-sig").stat().st_mode), 0o644)
            # The same bytes on a rerun (Ed25519 is deterministic).
            self.assertEqual(self.sign(tmp, role="vmm", epoch="4294967295", out="q.iii-sig").returncode, 0)
            self.assertEqual((tmp / "q.iii-sig").read_text(), text)

    def test_signature_covers_the_message_of_the_door(self):
        with tempfile.TemporaryDirectory() as name:
            tmp = Path(name)
            subprocess.run(["bash", str(fxproof.SIGN_SH), "keygen", name], capture_output=True, check=True)
            payload = b"\x7fELF" + bytes(range(256))
            self.assertEqual(self.sign(tmp, role="jail", arch="aarch64", epoch="258", payload=payload).returncode, 0)
            sig = base64.b64decode(self.LINE.match((tmp / "p.iii-sig").read_text()).group(5))
            (tmp / "sig").write_bytes(sig)
            spki = bytes.fromhex("302a300506032b6570032100") + bytes.fromhex((tmp / "key.pub").read_text())
            (tmp / "pub.pem").write_text("-----BEGIN PUBLIC KEY-----\n" + base64.b64encode(spki).decode()
                                         + "\n-----END PUBLIC KEY-----\n")

            def verifies(message):
                (tmp / "message").write_bytes(message)
                return subprocess.run(["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-inkey",
                                       str(tmp / "pub.pem"), "-in", str(tmp / "message"), "-sigfile",
                                       str(tmp / "sig")], capture_output=True).returncode == 0

            digest = hashlib.sha256(payload).digest()
            self.assertTrue(verifies(b"iii-door/v1\0jail\0aarch64\0" + (258).to_bytes(4, "big") + digest))
            self.assertFalse(verifies(b"iii-door/v1\0vmm\0aarch64\0" + (258).to_bytes(4, "big") + digest))
            self.assertFalse(verifies(b"iii-door/v1\0jail\0x86_64\0" + (258).to_bytes(4, "big") + digest))
            self.assertFalse(verifies(b"iii-door/v1\0jail\0aarch64\0" + (259).to_bytes(4, "big") + digest))

    def test_the_door_test_vector(self):
        # sandbox-libkrun/crates/iii-door/tests/vectors/ of iii-hq/workers: a TEST ONLY key that no
        # door trusts. The door's own tests check that ed25519-dalek makes the same signature.
        seed = "15ef5081c1f2f2ea8d745ac03d4c48a1538f9af0097a18d30be5dc9f5392f68c"
        expected = ("iii-sig v1\nrole jail\narch x86_64\nepoch 1\nkey 30e136a4bc5601f4\nsig WZRuCv9iwwZET4K7GbaUtxh5oHqe7Y3t"
                    "KAIhewkCbJS+p12kYVW9W00m7UiQHbTKC/OTWDTqmcD3y3ik3Y6gDw==\n")
        with tempfile.TemporaryDirectory() as name:
            tmp = Path(name)
            der = bytes.fromhex("302e020100300506032b657004220420" + seed)
            (tmp / "key.pem").write_text("-----BEGIN PRIVATE KEY-----\n" + base64.b64encode(der).decode()
                                         + "\n-----END PRIVATE KEY-----\n")
            res = self.sign(tmp, role="jail", arch="x86_64", epoch="1",
                            payload=b"iii-door test vector payload: not a program\n")
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual((tmp / "p.iii-sig").read_text(), expected)

    def test_bad_arguments_are_refused(self):
        with tempfile.TemporaryDirectory() as name:
            tmp = Path(name)
            subprocess.run(["bash", str(fxproof.SIGN_SH), "keygen", name], capture_output=True, check=True)
            for kw in ({"role": "jail/x86_64"}, {"arch": "i686"}, {"epoch": "01"}, {"epoch": "4294967296"},
                       {"epoch": "-1"}, {"epoch": ""}):
                self.assertEqual(self.sign(tmp, **kw).returncode, 2, kw)
                self.assertFalse((tmp / "p.iii-sig").exists(), kw)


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
