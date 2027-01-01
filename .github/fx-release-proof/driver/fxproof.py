#!/usr/bin/env python3
"""Release proof of sealed workers (iii fx): run the cases on one runner and write one JSON report.

  fxproof.py plan    [--lane L]                       print the cases of each lane (no side effect)
  fxproof.py render  --phase P --out DIR [--set K=V]  render the compose file of one phase
  fxproof.py run     --lane L --build DIR --report F  run the proof (disposable runner only)
  fxproof.py run     --dry-run --lane L ...           check the plan and every rendered file only
  fxproof.py summary REPORT                           print a Markdown table of one report

`run` changes the host: a dummy network interface, /srv/fxproof, the mode of /dev/kvm, the root
step (`iii-door install`, with a signing key made for the job), systemd units. It refuses to
start outside a GitHub-hosted runner.
Python 3.10+, standard library only. It never prints a token.
"""

import argparse
import errno
import fcntl
import hashlib
import json
import os
import platform
import pwd
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SCHEMA = "fxproof-report/1"
# How Compose (so the managed engine and the adapter it starts) runs; LANES picks one.
SERVICE = {
    "user": {"identity": "systemd-run --uid --gid (User=: the runner user and its groups)"},
    "gidmap": {"identity": "systemd-run --uid --gid (User=: the runner user and its supplementary "
                           "groups); the jail launcher drops the groups through the setuid "
                           "newgidmap and the runner's /etc/subgid range",
               "why": "owner decision: the jail drops supplementary groups itself. S0 installs "
                      "uidmap and adds a subgid range as root when the runner lacks them; C4 "
                      "needs the adapter to hold groups and the workload to hold none"},
    "clear-groups": {"identity": "systemd-run as root, then setpriv --reuid --regid --clear-groups "
                                 "--inh-caps=-all --ambient-caps=-all (the runner user, no supplementary group)",
                     "why": "an adapter user with no supplementary group, as the jail README gives "
                            "for hosts without newgidmap; systemd User= gives the unit the user's "
                            "groups (adm, docker, ... on a GitHub runner)"},
}
HERE = Path(__file__).resolve().parent
PROJECT_SRC = HERE.parent / "project"

WORK = Path("/srv/fxproof")
PROJECT = WORK / "project"
COMPOSE = PROJECT / "worker-compose.yaml"
HOME = WORK / "home"
BIN = WORK / "bin"
LOGS = WORK / "logs"
VENV = WORK / "venv"
OUTSIDE = WORK / "outside"
DATA = PROJECT / "data"
RO, RW = DATA / "ro", DATA / "rw"
MIXED = DATA / "mixed"
EXFAT = DATA / "exfat"
ADAPTER = PROJECT / "adapter" / "sandbox-libkrun"
STATE_DIR = PROJECT / ".iii" / "compose" / "fxproof"
# The root step (C2): the door that the adapter writes beside itself, the public key of this
# job's signing key (S1), what `iii-door install` makes, and the copies of the v1 root step,
# which it removes.
SIGN_SH = HERE / "sign.sh"
DOOR = ADAPTER.parent / "iii-door"
DOOR_KEY = WORK / "door-key.pub"
INSTALLED_DOOR = Path("/usr/local/libexec/iii/iii-door")
DOOR_TRUST = Path("/usr/local/libexec/iii/iii-door.trust")
DOOR_PROFILE = Path("/etc/apparmor.d/iii-door")
V1_ROOT_STEP = [Path("/usr/local/libexec/iii/iii-jail"), Path("/usr/local/libexec/iii/iii-sealed-vmm"),
                Path("/etc/apparmor.d/iii-jail"), Path("/etc/apparmor.d/iii-sealed-vmm")]
# The profile text of the v1 root step (`iii-jail install`, workers `iii-init` jail/install.rs):
# C2 plants it so that the door's install proves it unloads and removes it.
V1_PROFILE = """# Written by `iii-jail install`. Lets {what} and keep its capabilities there.
abi <abi/4.0>,
include <tunables/global>

profile {name} {installed} flags=(unconfined) {{
  userns,

  include if exists <local/{name}>
}}
"""
V1_COPIES = {"iii-jail": "the iii sandbox launcher create a\n# user namespace",
             "iii-sealed-vmm": "the iii sealed VMM helper create the\n# VMM's user namespace"}
APPARMOR_PARSER = "/usr/sbin/apparmor_parser"
# A payload and its signature file beside the adapter, per role. A release archive has both
# files on x86_64; the VMM role is x86_64 only (the sealed VMM filter is x86_64 only).
SIGNED = {"jail": ("adapter/iii-jail.built", "iii-jail.iii-sig"),
          "vmm": ("adapter/sandbox-libkrun", "sandbox-libkrun.iii-sig")}
DOOR_ROLES = {"x86_64": ["vmm", "jail"], "aarch64": ["jail"]}
# `iii-door v1 check`: exit 0 admits, exit 3 refuses with `iii-door: <token>: <text>` on stderr.
# Another program under the launcher's signature must get `bad-signature`.
DOOR_CHECK_REFUSED = (3, "iii-door: bad-signature:")
MFD_EXEC = getattr(os, "MFD_EXEC", 0x0010)
ABI_RE = re.compile(r"^iii-door 1 rev (\d+) epoch-min (\d+) keys (\S*)$")

ENGINE_PORT = 49934
ENGINE = f"ws://127.0.0.1:{ENGINE_PORT}"
NS = "fxproof"
# C16: the value of the operator's reference in fxrefs' config_override (Compose's env, so the
# engine's), and the configuration entry of fxrefs.
OPERATOR_VALUE = "fxproof-operator-value"
REFS_CONFIG = "fxproof-refs"
IFACE = "fxproof0"
# Outside the guest DNS alias pool of the sealed network (198.18.0.1-198.18.16.0).
LISTEN_IP = "198.19.0.1"
ALLOW_PORT, DENY_PORT = 18081, 18082
OWNER_PORTS = {49190, 3111, 3112}  # never used here; checked so an edit cannot reach them
KVM_RULE = Path("/etc/udev/rules.d/99-fxproof-kvm.rules")
FXPROOF_FUNCTIONS = ["fxproof::allowed", "fxproof::whoami", "fxproof::thread", "fxproof::start_info",
                     "fxproof::config", "fxproof::denied_net",
                     "fxproof::denied_mount", "fxproof::denied_ops"]
CONFIRMED = ["fxproof::allowed", "fxproof::whoami"]
# By worker: the functions with no case and no effect in their code. fx::check cannot read what
# they do: each has one ERROR, and `unknown` in interface.json and in the engine.
# fxproof::config has no case, and calls configuration::get.
UNREAD = {
    "fxproof": ["fxproof::thread", "fxproof::start_info", "fxproof::denied_net", "fxproof::denied_mount",
                "fxproof::denied_ops"],
    "fxmixed": ["fxmixed::denied"],
}
UNREAD_RE = re.compile(r"^(\w+::\w+): no case calls it(?: \([^()]*\))?, and the check found no effect "
                       r"in its code: the check cannot read what its code does$")
# The grade of each fxproof function with no case, in interface.json and in the engine.
NO_CASE_GRADES = {**{f: "unknown" for f in UNREAD["fxproof"]}, "fxproof::config": "declared"}
CODE_RE = re.compile(r"\b(FX_[A-Z_]+|FORBIDDEN|S\d{3})\b")
# The adapter's INFO line when its jail check fails. Expected only before the root step, with a
# reason that names it (`<adapter dir>/iii-door install`): with
# apparmor_restrict_unprivileged_userns=1 the jail needs the door.
JAIL_UNAVAILABLE_RE = re.compile(
    r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z)\s+\w+\s+\S+: the jail boundary is not available reason=(.*)$")
READY_RE = re.compile(r"(\S+): sealed run ready: boundary (\w+), seal (sha256:[0-9a-f]{64})")
BUILD_RE = re.compile(r"iii: build (jail|VM) on (\S+)")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")

# `kvm`: /dev/kvm is read-write for the runner user for the whole lane (else mode 0600, closed
# before the first build, so builds and sealed starts take the jail). `claim`: the release claims
# this platform; a lane that is not a claim is extra evidence only.
LANES = {
    "x86_64-vm": {"arch": "x86_64", "seal": "vm", "kvm": True, "claim": True, "service": "user"},
    "x86_64-jail": {"arch": "x86_64", "seal": "jail", "kvm": False, "claim": True, "service": "gidmap"},
    "aarch64-jail": {"arch": "aarch64", "seal": "jail", "kvm": False, "claim": False, "service": "clear-groups"},
}
JAIL_LANES = ["x86_64-jail", "aarch64-jail"]

PHASES = {
    "base": ["sandbox-libkrun"],
    "seal": ["sandbox-libkrun", "fxproof", "fxcaller"],
    "plain": ["sandbox-libkrun", "fxplain"],
    "mixed": ["sandbox-libkrun", "fxmixed"],
    "slow": ["sandbox-libkrun", "fxslow"],
    "state": ["sandbox-libkrun", "state"],
    "refs": ["sandbox-libkrun", "fxrefs"],
}

# The env variants the cases render (render() checks each in --dry-run).
SEAL_V2 = {"FXPROOF_LABEL": "v2"}
C9_ENV = dict(SEAL_V2, FXPROOF_ALLOW_URL="http://localhost:18081/allow")
C13_VARIANTS = {
    "a_outside_host_roots": ({"FXPROOF_RO_DIR": str(OUTSIDE)}, ["FX_SEAL_START_REFUSED"], ["S501"]),
    # Compose refuses it in the compiler (a path at, under or above a protected project path:
    # FX_SEAL_NOT_COMPILED) or after it (an alias by inode: FX_SEAL_PROTECTED).
    "b_rw_holds_compose_state": ({"FXPROOF_RW_DIR": str(PROJECT)}, ["FX_SEAL_PROTECTED", "FX_SEAL_NOT_COMPILED"], []),
    "c_exfat_root": ({"FXPROOF_RO_DIR": str(EXFAT)}, ["FX_SEAL_START_REFUSED"], ["S305"]),
    # RO folder data holds the RW grant data/rw: NestedModeConflict in the seal compiler.
    "d_rw_under_ro_grant": ({"FXPROOF_RO_DIR": str(DATA)}, ["FX_SEAL_NOT_COMPILED"], []),
}
# The reason a compiler refusal must give (FX_SEAL_PROTECTED, the check after it, has its own text).
C13_REASON = {
    "b_rw_holds_compose_state": "protected project path",
    "c_exfat_root": "filesystem exfat is not supported",
    "d_rw_under_ro_grant": "a writable grant is inside a read-only folder grant",
}
# Accepted on purpose, so not a refusal case.
C13_NOTES = {
    "rw_folder_over_ro_grant": "accepted: Compose drops a grant under a folder that covers it "
                               "(crates/iii-compose/src/fx/seal/merge.rs); only a writable grant "
                               "under a read-only folder is refused (variant d)",
}

# (id, title, method, lanes or None for all, cases that must pass first)
CASES = [
    ("S0", "preflight: platform, revisions, binaries", "s0_preflight", None, []),
    ("S1", "install the binaries, the project and the wheels", "s1_install", None, ["S0"]),
    ("S2", "fixtures: dummy interface, listeners, folders, files, exFAT", "s2_fixtures", None, ["S1"]),
    ("C2", "KVM mode, root step and adapter::info (boundaries, worker.seal, seal_limits)", "c2_root_step", None, ["S2"]),
    ("C3", "fx::check of fxproof and fxmixed (grades, boundary, same bytes in a jail)", "c3_check", None, ["C2"]),
    ("C4", "sealed start: the identical request, the observed boundary", "c4_sealed_start", None, ["C3"]),
    ("CB1", "jail build: the build log and the image the jail start takes", "cb1_jail_build", JAIL_LANES, ["C4"]),
    ("C1", "refusal when no sealed backend is available", "c1_no_backend", None, ["C4"]),
    ("C5", "allowed actions: RO tree, RW write, allowed address, enforced", "c5_allowed", None, ["C4"]),
    ("C6", "denied mount and operator-plane actions: errnos, refusals, no breach", "c6_denied_mount", None, ["C4"]),
    ("C7", "denied address: breach, event, listing, unknown, FX_DENIED, file 0600", "c7_breach", None, ["C4"]),
    ("C8", "persisted downgrade: restart, configuration change, engine restart", "c8_persisted", None, ["C7"]),
    ("C9", "failed configuration change: refused, no unsealed fallback", "c9_failed_config", None, ["C4"]),
    ("C10", "operator clear", "c10_clear", None, ["C7"]),
    ("C11", "breach again, then a new package clears it", "c11_new_package", None, ["C4"]),
    ("C12", "no-seal regression: an unsealed VM worker", "c12_no_seal", ["x86_64-vm"], ["C2"]),
    ("C13", "refused mounts: outside roots, protected, exFAT, writable grant under a read-only folder", "c13_refused_mounts", None, ["C4"]),
    ("C14", "mixed run: RO folder + RW folder + exact RO file + exact RW file", "c14_mixed", None, ["C3"]),
    ("C15", "real registry worker: state, sealed", "c15_state", None, ["C2"]),
    ("C16", "configuration references: only the operator's ${VAR} expands in a sealed run", "c16_config_references",
     None, ["C4"]),
    ("CB2", "jail build cancelled by compose::down: no process, no cgroup leaf, the image unchanged", "cb2_build_cancel", JAIL_LANES, ["C2"]),
]

# --------------------------------------------------------------------------------------------
# rendering (pure: used by `render`, `plan`, `run --dry-run` and `run`)


def render(phase, overrides=None, state_version=None, src=PROJECT_SRC):
    """The compose text of one phase: keep the blocks of the phase, replace whole env lines."""
    keep = set(PHASES[phase])
    out, current = [], None
    for line in (src / "worker-compose.yaml").read_text().splitlines():
        start = re.match(r"\s*# >>> (\S+)$", line)
        end = re.match(r"\s*# <<< (\S+)$", line)
        if start:
            current = start.group(1)
            continue
        if end:
            current = None
            continue
        if current is None or current in keep:
            out.append(line)
    text = "\n".join(out) + "\n"
    for key, value in (overrides or {}).items():
        pattern = re.compile(rf'^(\s+){re.escape(key)}: ".*"$', re.M)
        if not pattern.search(text):
            raise ValueError(f"no env line {key} in phase {phase}")
        text = pattern.sub(lambda m: f'{m.group(1)}{key}: {json.dumps(value)}', text)
    if "@@STATE_VERSION@@" in text:
        if not state_version:
            raise ValueError("phase state needs --state-version")
        text = text.replace("@@STATE_VERSION@@", state_version)
    if any(f":{port}" in text for port in OWNER_PORTS):
        raise ValueError("an owner port appears in the rendered compose file")
    return text


def tree_manifest(root):
    """The rows of the guest's tree_digest: regular files only, in walk order."""
    rows = []
    for folder, dirs, files in os.walk(root):
        dirs.sort()
        for name in sorted(files):
            path = os.path.join(folder, name)
            if not stat.S_ISREG(os.lstat(path).st_mode):
                continue
            rows.append(f"{os.path.relpath(path, root)}\t{sha256_file(path)}")
    return {"files": len(rows), "sha256": hashlib.sha256("\n".join(rows).encode()).hexdigest()}


def block_of(text, name):
    """The lines of one container block of a rendered compose file."""
    lines, inside = [], False
    for line in text.splitlines():
        if re.match(rf"  {re.escape(name)}:$", line):
            inside = True
        elif inside and re.match(r"  \S", line):
            break
        if inside:
            lines.append(line)
    if not lines:
        raise ValueError(f"no container {name}")
    return "\n".join(lines) + "\n"


def env_of(text, name):
    env = {}
    for line in block_of(text, name).splitlines():
        m = re.match(r'      (\w+): "(.*)"$', line)
        if m:
            env[m.group(1)] = m.group(2)
    return env


def sha256_file(path):
    with open(path, "rb") as handle:
        return hashlib.sha256(handle.read()).hexdigest()


def sha256_text(text):
    return hashlib.sha256(text.encode()).hexdigest()


def parse_json(text):
    text = (text or "").strip()
    if not text:
        return None
    try:
        return json.loads(text)
    except ValueError:
        start = min([i for i in (text.find("{"), text.find("[")) if i >= 0], default=-1)
        if start < 0:
            return None
        try:
            return json.loads(text[start:])
        except ValueError:
            return None


def error_of(stderr):
    """The `Error: {code, message, ...}` line that `iii call` prints for a remote error."""
    for line in reversed((stderr or "").splitlines()):
        if line.startswith("Error: "):
            body = parse_json(line[len("Error: "):])
            return body if isinstance(body, dict) else {"message": line[len("Error: "):]}
    return None


def walk_dicts(value):
    if isinstance(value, dict):
        yield value
        for item in value.values():
            yield from walk_dicts(item)
    elif isinstance(value, list):
        for item in value:
            yield from walk_dicts(item)


def unread_of(worker, errors):
    """The ERRORs of fx::check of `worker`: (the UNREAD ids that have their ERROR, the other ERRORs)."""
    ids, other = [], []
    for error in errors or []:
        match = UNREAD_RE.match(error)
        if match and match.group(1) in UNREAD.get(worker, []):
            ids.append(match.group(1))
        else:
            other.append(error)
    return ids, other


def codes_in(value):
    return sorted(set(CODE_RE.findall(value if isinstance(value, str) else json.dumps(value))))


# --------------------------------------------------------------------------------------------
# host helpers


class Host:
    def __init__(self, log_path):
        self.log_path = log_path
        # No III_URL: with it, Compose would start no engine of its own (FX_SEAL_NEEDS_MANAGED_ENGINE).
        self.env = {
            "HOME": str(HOME),
            "PATH": f"{BIN}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "LANG": "C.UTF-8",
            "NO_COLOR": "1",
        }

    def log(self, line):
        with open(self.log_path, "a") as handle:
            handle.write(f"{time.strftime('%H:%M:%S')} {line}\n")

    def run(self, cmd, timeout=120, check=False, input_text=None):
        self.log("$ " + " ".join(str(c) for c in cmd))
        try:
            proc = subprocess.run([str(c) for c in cmd], capture_output=True, text=True,
                                  timeout=timeout, env=self.env, input=input_text)
        except subprocess.TimeoutExpired as error:
            self.log(f"  timeout after {timeout}s")
            if check:
                raise
            out = error.stdout.decode(errors="replace") if isinstance(error.stdout, bytes) else (error.stdout or "")
            err = error.stderr.decode(errors="replace") if isinstance(error.stderr, bytes) else (error.stderr or "")
            return subprocess.CompletedProcess(cmd, 124, out, err)
        self.log(f"  rc={proc.returncode} out={proc.stdout[-600:]!r} err={proc.stderr[-600:]!r}")
        if check and proc.returncode != 0:
            raise RuntimeError(f"{cmd[0]} failed ({proc.returncode}): {proc.stderr[-800:]}")
        return proc

    def sudo(self, cmd, **kw):
        return self.run(["sudo", "-n", *cmd], **kw)


class Iii:
    """The iii CLI. `compose::*`, `fx::check` and the workers are in namespace fxproof (the
    daemon's); `engine::*` and `sandbox::*` are in `default`."""

    def __init__(self, host):
        self.host = host
        self.bin = BIN / "iii"

    def call(self, function_id, payload=None, ns=None, timeout_ms=60000):
        cmd = [self.bin, "call", function_id, "--engine", ENGINE, "--timeout-ms", str(timeout_ms),
               "--no-follow", "--json", json.dumps(payload or {})]
        if ns:
            cmd += ["--namespace", ns]
        proc = self.host.run(cmd, timeout=timeout_ms / 1000 + 30)
        error = error_of(proc.stderr) if proc.returncode else None
        return {"rc": proc.returncode, "result": parse_json(proc.stdout) if proc.returncode == 0 else None,
                "error": error, "code": (error or {}).get("code"),
                "text": (proc.stdout + "\n" + proc.stderr).strip()[-1500:]}

    def ok(self, function_id, payload=None, ns=None, timeout_ms=60000):
        res = self.call(function_id, payload, ns, timeout_ms)
        if res["rc"] != 0:
            raise RuntimeError(f"{function_id}: rc={res['rc']} {res['text'][-600:]}")
        return res["result"] if res["result"] is not None else {}

    def help_effects(self, function_id, ns=NS):
        proc = self.host.run([self.bin, "call", function_id, "--help", "--engine", ENGINE, "--namespace", ns])
        text = ANSI_RE.sub("", proc.stdout).replace("`", "").replace("*", "")
        # termimad wraps at 50 columns off a terminal: join the paragraph that starts with Effects.
        lines, found = [], False
        for line in text.splitlines():
            if "Effects:" in line:
                found = True
            if found:
                if not line.strip():
                    break
                lines.append(line.strip())
        return " ".join(lines) or None

    def grades(self, function_ids, ns=NS):
        res = self.call("engine::functions::info", {"function_ids": function_ids, "namespace": ns})
        found = {}
        for row in (res["result"] or {}).get("functions", []):
            if row.get("function_id") in function_ids:
                found[row["function_id"]] = row.get("grade") or row.get("error")
        return {fid: found.get(fid) for fid in function_ids}

    def status(self):
        res = self.call("compose::status", {"file": str(COMPOSE)}, ns=NS, timeout_ms=15000)
        return res["result"] or {}

    def container(self, name):
        for row in self.status().get("containers", []):
            if row.get("container") == name:
                return row
        return None

    def adapter_info(self):
        res = self.call("sandbox::adapter::info", timeout_ms=30000)
        return (res["result"] or {}).get("info") or {}, res


# --------------------------------------------------------------------------------------------
# listeners on the dummy interface: the allowed HTTP address and the denied TCP address


class Listeners:
    def __init__(self):
        self.allow, self.deny = [], []
        self._lock = threading.Lock()

    def start(self):
        owner = self

        class Allow(BaseHTTPRequestHandler):
            def do_GET(self):
                with owner._lock:
                    owner.allow.append({"at": time.time(), "peer": self.client_address[0], "path": self.path})
                body = b"allowed"
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer((LISTEN_IP, ALLOW_PORT), Allow)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((LISTEN_IP, DENY_PORT))
        sock.listen(16)

        def accept():
            while True:
                conn, peer = sock.accept()
                conn.settimeout(2)
                try:
                    head = conn.recv(64)
                except OSError:
                    head = b""
                conn.close()
                with owner._lock:
                    owner.deny.append({"at": time.time(), "peer": peer[0], "head": head.decode(errors="replace")})

        threading.Thread(target=accept, daemon=True).start()

    def counts(self):
        with self._lock:
            return {"allow": len(self.allow), "deny": len(self.deny)}


# --------------------------------------------------------------------------------------------
# the proof


class Gated(Exception):
    pass


class Proof:
    def __init__(self, args):
        self.args = args
        self.lane = dict(LANES[args.lane], name=args.lane)
        self.slug = args.lane.replace("_", "-")
        self.report = {
            "schema": SCHEMA, "lane": args.lane, "claim": self.lane["claim"],
            "expected_boundary": self.lane["seal"], "observed_boundary": None,
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "revisions": {k: os.environ.get(k) for k in ("FXPROOF_III_REF", "FXPROOF_WORKERS_REF", "GITHUB_SHA")},
            "decisions": {}, "cases": [],
            "planned": [cid for cid, _, _, lanes, _ in CASES if not lanes or args.lane in lanes],
            "service": dict(SERVICE[self.lane["service"]], kind=self.lane["service"], adapter_groups=None),
        }
        if args.dry_run:
            return
        args.build = str(Path(args.build).resolve())
        args.report = str(Path(args.report).resolve())
        os.umask(0o022)  # the adapter refuses group- or other-writable state folders
        LOGS.mkdir(parents=True, exist_ok=True)
        self.host = Host(LOGS / "driver.log")
        self.iii = Iii(self.host)
        self.listeners = Listeners()
        self.unit = 0
        self.unit_name = None
        self.current = None  # (phase, overrides, controllers) of the live Compose
        self.root_step_at = None  # UTC time the root step ended without error (C2)

    # ---- the case runner

    def run(self):
        for cid, title, method, lanes, needs in CASES:
            self.case(cid, title, getattr(self, method), lanes, needs)
        if not self.args.dry_run:
            self.down()
            self.report["adapter_log"] = self.jail_unavailable_lines()
        self.report["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        self.save()
        return 1 if self.report["summary"]["fail"] or (self.report.get("adapter_log") or {}).get("failures") else 0

    def jail_unavailable_lines(self):
        """Each "jail boundary is not available" line of the adapter logs (the live one and the
        copies kept at each stop), once. Expected only before the root step ended, with a reason
        that names it: the adapter checks the door while the driver waits for it, so the two can
        overlap."""
        root_step = f"{DOOR} install"
        paths = list(LOGS.rglob("*sandbox-libkrun.log*")) + list((PROJECT / ".iii").rglob("*sandbox-libkrun.log*"))
        seen = {}
        for path in paths:
            try:
                text = path.read_text(errors="replace")
            except OSError:
                continue
            for line in text.splitlines():
                m = JAIL_UNAVAILABLE_RE.search(line)
                if m:
                    seen[(m.group(1), m.group(2))] = None
        rows, fails = [], []
        for at, reason in sorted(seen):
            whole, frac = (at[:-1].split(".") + ["0"])[:2]
            when = datetime.fromisoformat(f"{whole}.{frac[:6]:0<6}+00:00")
            expected = (root_step in reason and self.root_step_at is not None
                        and when < self.root_step_at)
            rows.append({"at": at, "reason": reason[:400], "expected": expected})
            if not expected:
                fails.append(f"{at}: the jail boundary is not available: {reason[:300]}")
        return {"jail_unavailable": rows, "failures": fails,
                "rule": f"expected only before the root step ended, with a reason that names `{root_step}`"}

    def case(self, cid, title, fn, lanes, needs):
        if self.args.only and cid not in self.args.only:
            return
        row = {"id": cid, "title": title, "status": "pass", "expected": None, "observed": None,
               "evidence": {}, "seconds": 0.0}
        began = time.monotonic()
        statuses = {c["id"]: c["status"] for c in self.report["cases"]}
        try:
            if lanes and self.args.lane not in lanes:
                raise Gated(f"runs on {', '.join(lanes)} only")
            missing = [n for n in needs if n in statuses and statuses[n] != "pass"]
            if self.args.dry_run:
                row["status"], row["reason"] = "skip", "dry run"
            elif missing:
                row["status"], row["reason"] = "skip", f"needs {', '.join(missing)} to pass"
            else:
                self.host.log(f"==== {cid} {title}")
                out = fn(row) or {}
                row.update({k: v for k, v in out.items() if k in ("expected", "observed", "evidence")})
                if out.get("failures"):
                    row["status"] = "fail"
                    row["failures"] = out["failures"]
        except Gated as reason:
            row["status"], row["reason"] = "gated", str(reason)
        except Exception as error:  # noqa: BLE001 - the report keeps every failure
            row["status"] = "fail"
            row["error"] = f"{type(error).__name__}: {error}"
            row["traceback"] = traceback.format_exc()[-2000:]
        row["seconds"] = round(time.monotonic() - began, 1)
        self.report["cases"].append(row)
        self.save()
        if not self.args.dry_run:
            self.host.log(f"==== {cid}: {row['status']}")
            note = row.get("reason") or row.get("error") or "; ".join(row.get("failures") or [])
            print(f"{cid:4} {row['status']:6} {row['seconds']:7.1f}s {note[:600]}", flush=True)

    def save(self):
        cases = self.report["cases"]
        self.report["summary"] = {s: sum(1 for c in cases if c["status"] == s)
                                  for s in ("pass", "fail", "gated", "known-gap", "skip")}
        if not self.args.dry_run:
            path = Path(self.args.report)
            part = path.with_name(path.name + ".part")
            part.write_text(json.dumps(self.report, indent=2, sort_keys=True))
            os.replace(part, path)

    # ---- platform control (test-only; disposable runner)

    def kvm(self, open_it):
        """Open /dev/kvm to the runner user (udev rule, mode 0666) or close it (mode 0600)."""
        if not Path("/dev/kvm").exists():
            return False
        if open_it:
            self.host.sudo(["tee", str(KVM_RULE)], check=True,
                           input_text='KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"\n')
            self.host.sudo(["udevadm", "control", "--reload-rules"], check=True)
            self.host.sudo(["udevadm", "trigger", "--name-match=kvm"], check=True)
            self.host.sudo(["chmod", "0666", "/dev/kvm"], check=True)
        else:
            self.host.sudo(["rm", "-f", str(KVM_RULE)], check=True)
            self.host.sudo(["udevadm", "control", "--reload-rules"], check=True)
            self.host.sudo(["chmod", "0600", "/dev/kvm"], check=True)
        time.sleep(1)
        return self.kvm_usable()

    @staticmethod
    def kvm_usable():
        try:
            fd = os.open("/dev/kvm", os.O_RDWR | os.O_CLOEXEC)
        except OSError:
            return False
        os.close(fd)
        return True

    # ---- Compose under a delegated cgroup (both sealed backends and the jail build need one)

    def up(self, phase, overrides=None, wait=(), controllers=True, timeout=1200):
        self.down()
        COMPOSE.write_text(render(phase, overrides, self.args.state_version))
        self.unit += 1
        self.unit_name = f"fxproof-compose-{self.unit}"
        log = LOGS / f"{self.unit_name}.log"
        env = dict(self.host.env, III_FX_SANDBOX_ADAPTER=str(ADAPTER),
                   FXPROOF_CONTROLLERS="1" if controllers else "0", FXPROOF_OPERATOR_VALUE=OPERATOR_VALUE)
        if self.lane["service"] == "clear-groups":
            # See SERVICE: root unit, delegate.sh drops to the runner user with no group.
            user = pwd.getpwuid(os.getuid()).pw_name
            env.update(FXPROOF_DROP_UID=str(os.getuid()), FXPROOF_DROP_GID=str(os.getgid()),
                       USER=user, LOGNAME=user)
            ids = []
        else:
            ids = [f"--uid={os.getuid()}", f"--gid={os.getgid()}"]
        cmd = ["systemd-run", f"--unit={self.unit_name}", "--collect", "--service-type=exec",
               *ids, f"--working-directory={PROJECT}",
               "-p", "Delegate=cpu memory pids", "-p", "UMask=0022", "-p", "TimeoutStopSec=60",
               "-p", f"StandardOutput=append:{log}", "-p", f"StandardError=append:{log}"]
        cmd += [f"--setenv={k}={v}" for k, v in env.items()]
        cmd += ["/bin/bash", str(BIN / "delegate.sh"), str(BIN / "iii"), "compose", "--up", "-f", str(COMPOSE)]
        self.host.sudo(cmd, check=True)
        self.current = (phase, dict(overrides or {}), controllers)
        # compose::status answers PROJECT_BUSY while the initial up (and its builds) holds the
        # project, so the engine answers early: the wait for the adapter carries the timeout.
        self.wait_engine(timeout)
        self.wait_state("sandbox-libkrun", {"ready"}, timeout)
        if self.report["service"]["adapter_groups"] is None:
            adapter = [r for r in self.host_processes()
                       if r["comm"] == "sandbox-libkrun" and not any(a.startswith("__") for a in r["argv"])]
            self.report["service"]["adapter_groups"] = [r["groups"] for r in adapter][:2]
        for name in wait:
            self.wait_state(name, {"ready", "failed", "stopped"}, timeout)
        # Compose registers its mutations (compose::restart, ::down, ::build) and fx::check only
        # once the initial up is complete.
        self.wait_functions(["compose::down", "fx::check"], timeout, "Compose did not finish its initial up")

    def wait_functions(self, function_ids, timeout, why):
        deadline = time.monotonic() + timeout
        found = {}
        while time.monotonic() < deadline:
            res = self.iii.call("engine::functions::info", {"function_ids": function_ids, "namespace": NS},
                                timeout_ms=10000)
            found = {r.get("function_id"): "error" not in r for r in (res["result"] or {}).get("functions", [])}
            if all(found.get(f) for f in function_ids):
                return
            time.sleep(3)
        raise RuntimeError(f"{why}: {found} {self.unit_tail(10)}")

    def ensure(self, phase, overrides=None, wait=(), controllers=True):
        """Bring a phase up unless the live Compose already runs it with the same env."""
        if self.current == (phase, dict(overrides or {}), controllers) and self.engine_answers():
            return
        self.up(phase, overrides, wait, controllers)

    def down(self):
        if self.unit_name is None:
            return
        # Keep the container logs of this Compose for the artifact: a stop can remove them.
        snap = LOGS / f"{self.unit_name}-logs"
        snap.mkdir(exist_ok=True)
        for path in (PROJECT / ".iii").rglob("*.log*"):
            try:
                shutil.copyfile(path, snap / str(path.relative_to(PROJECT / ".iii")).replace("/", "_"))
            except OSError:
                pass
        self.host.run([BIN / "iii", "kill", "--compose", str(COMPOSE)], timeout=120)
        self.host.sudo(["systemctl", "stop", self.unit_name], timeout=90)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and self.port_open(ENGINE_PORT):
            time.sleep(1)
        self.current = None
        if self.port_open(ENGINE_PORT):
            raise RuntimeError(f"the engine port {ENGINE_PORT} is still open 60 s after the stop")

    @staticmethod
    def port_open(port):
        with socket.socket() as sock:
            sock.settimeout(0.5)
            return sock.connect_ex(("127.0.0.1", port)) == 0

    def engine_answers(self):
        if not self.port_open(ENGINE_PORT):
            return False
        res = self.iii.call("compose::status", {"file": str(COMPOSE)}, ns=NS, timeout_ms=5000)
        # PROJECT_BUSY (after 2 s, while a change holds the project) is an answer of the engine.
        return res["rc"] == 0 or res["code"] == "PROJECT_BUSY"

    def wait_engine(self, timeout=240):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.engine_answers():
                return
            if self.unit_name and self.host.run(["systemctl", "is-active", "--quiet", self.unit_name]).returncode:
                raise RuntimeError(f"{self.unit_name} ended: {self.unit_tail()}")
            time.sleep(2)
        raise RuntimeError(f"the managed engine did not answer compose::status: {self.unit_tail()}")

    def unit_tail(self, lines=30):
        log = LOGS / f"{self.unit_name}.log"
        try:
            return "\n".join(log.read_text(errors="replace").splitlines()[-lines:])
        except OSError:
            return ""

    def wait_state(self, name, states, timeout=1200):
        deadline = time.monotonic() + timeout
        row = None
        while time.monotonic() < deadline:
            row = self.iii.container(name)
            if row and row.get("state") in states:
                return row
            time.sleep(3)
        raise RuntimeError(f"{name} did not reach {sorted(states)}: {row}")

    def ready(self, name, timeout=1200):
        row = self.wait_state(name, {"ready", "failed", "stopped"}, timeout)
        if row.get("state") != "ready":
            raise RuntimeError(f"{name} is {row.get('state')}: {row.get('last_error')}")
        return row

    def restart(self, name):
        return self.iii.call("compose::restart", {"file": str(COMPOSE), "container": name}, ns=NS,
                             timeout_ms=900000)

    def seal(self, overrides=None, controllers=True):
        """The seal phase with fxproof and fxcaller (the lane's KVM mode is set once, in C2)."""
        self.ensure("seal", overrides, wait=["fxproof", "fxcaller"], controllers=controllers)

    def ready_lines(self, name):
        # The ready line is a daemon line: it is in the unit logs.
        text = "\n".join(p.read_text(errors="replace") for p in sorted(LOGS.glob("fxproof-compose-*.log")))
        return sum(1 for m in READY_RE.findall(text) if m[0] == name)

    def logs_text(self):
        """Compose output: the unit logs of this run and the project's log files."""
        parts = []
        def mtime(path):
            try:
                return path.stat().st_mtime
            except OSError:  # a log rotated away
                return 0

        paths = list(LOGS.glob("fxproof-compose-*.log")) + list((PROJECT / ".iii").rglob("*.log*"))
        for path in sorted(paths, key=mtime):
            try:
                parts.append(path.read_text(errors="replace"))
            except OSError:
                pass
        return "\n".join(parts)

    # ---- evidence

    def host_processes(self):
        """Processes of the runner uid: argv, KVM holder, user namespace, uid_map (sudo:
        the VMM is not dumpable). The real uid comes from `status`: /proc/<pid> of a process
        that is not dumpable is owned by root. A KVM holder has an fd on the /dev/kvm device
        (by device number: the path differs in another mount namespace) or a KVM VM or vCPU fd."""
        script = (
            "import json,os\n"
            "uid=int(os.environ['FXUID']);init=os.readlink('/proc/1/ns/user');rows=[]\n"
            "rdev=os.stat('/dev/kvm').st_rdev if os.path.exists('/dev/kvm') else None\n"
            "for p in os.listdir('/proc'):\n"
            " if not p.isdigit(): continue\n"
            " d='/proc/'+p\n"
            " try:\n"
            "  st={l.split(':')[0]:l.split(':',1)[1].split() for l in open(d+'/status') if ':' in l}\n"
            "  if int(st['Uid'][0])!=uid: continue\n"
            "  kvm=[]\n"
            "  for f in os.listdir(d+'/fd'):\n"
            "   try:\n"
            "    t=os.readlink(d+'/fd/'+f)\n"
            "    if t.startswith('anon_inode:kvm-') or (rdev and os.stat(d+'/fd/'+f).st_rdev==rdev): kvm.append(t)\n"
            "   except OSError: pass\n"
            "  argv=[a.decode(errors='replace') for a in open(d+'/cmdline','rb').read().split(b'\\0') if a]\n"
            "  rows.append({'pid':int(p),'comm':open(d+'/comm').read().strip(),'argv':argv[:4],"
            "'kvm':bool(kvm),'kvm_fds':sorted(set(kvm))[:4],'groups':' '.join(st.get('Groups',[])),"
            "'userns_init':os.readlink(d+'/ns/user')==init,"
            "'uid_map':' '.join(open(d+'/uid_map').read().split())})\n"
            " except OSError: pass\n"
            "print(json.dumps(rows))\n")
        proc = self.host.sudo(["env", f"FXUID={os.getuid()}", "python3", "-I", "-c", script], timeout=60)
        return parse_json(proc.stdout) or []

    def boundary(self, name, whoami):
        rows = self.host_processes()
        vmm = [r for r in rows if any("__sealed-vmm" in a for a in r["argv"])]
        kvm_vmm = [r for r in vmm if r["kvm"]]
        jailed = [r for r in rows if not r["userns_init"] and r["comm"].startswith("python")]
        host_kernel = platform.release()
        guest_kernel = (whoami or {}).get("kernel")
        status = (self.iii.container(name) or {}).get("boundary")
        ready = [m for m in READY_RE.findall(self.logs_text()) if m[0] == name]
        line = ready[-1] if ready else None
        host_view = None
        if kvm_vmm and guest_kernel and guest_kernel != host_kernel:
            host_view = "vm"
        elif jailed and not vmm and guest_kernel == host_kernel:
            host_view = "jail"
        views = {"compose_status": status, "ready_line": line[1] if line else None, "host": host_view}
        seen = status if len(set(views.values())) == 1 else None
        evidence = {"views": views, "host_kernel": host_kernel, "guest": whoami,
                    "sealed_vmm_with_kvm": kvm_vmm[:4], "python_in_child_userns": jailed[:4],
                    "ready_line": " ".join(line) if line else None}
        return seen, evidence, (line[2] if line else None)

    def breaches(self, worker="fxproof"):
        res = self.iii.call("engine::fx::breaches", {"namespace": NS, "worker": worker})
        if res["rc"] or not isinstance((res["result"] or {}).get("breaches"), list):
            raise RuntimeError(f"engine::fx::breaches gave no listing: {res['text'][-300:]}")
        return res["result"]

    def breach_file(self):
        path = Path(self.iii.status().get("state_dir") or STATE_DIR) / "fx-breaches.v1.json"
        if not path.exists():
            return {"path": str(path), "exists": False}
        return {"path": str(path), "exists": True, "mode": oct(stat.S_IMODE(path.stat().st_mode))}

    def effect_set(self, target, payload=None):
        res = self.iii.call("fxcaller::call", {"target": target, "payload": payload or {}}, ns=NS)
        return res["result"] or {"ok": False, "driver_error": res["code"], "text": res["text"][-400:]}

    def preview(self, target):
        return self.iii.call("fxcaller::preview", {"target": target, "namespace": NS}, ns=NS)["result"]

    def observe_breach(self):
        cmd = [str(BIN / "iii"), "observe", "engine::on-fx-breach", "--engine", ENGINE,
               "--filter", json.dumps({"input.worker": {"$eq": "fxproof"}}), "--once", "--timeout-ms", "90000"]
        self.host.log("$ " + " ".join(cmd) + " &")
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=self.host.env)
        notices = []
        threading.Thread(target=lambda: notices.extend(proc.stderr), daemon=True).start()
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and proc.poll() is None:
            if any(line.startswith("Observing ") for line in notices):
                break
            time.sleep(0.5)
        else:
            raise RuntimeError(f"iii observe did not become active: {notices[-5:]}")
        return proc, notices

    def refusal(self, name, codes, scodes=(), timeout=900):
        """A start that must fail before any worker code ran: its state, codes and S-codes."""
        row = self.wait_state(name, {"failed", "stopped", "ready"}, timeout)
        found = codes_in(row.get("last_error") or "")
        fails = []
        if row.get("state") != "failed":
            fails.append(f"{name} is {row.get('state')}, expected failed")
        if not set(codes) & set(found):
            fails.append(f"expected one of {list(codes)}, found {found}: {row.get('last_error')}")
        if scodes and not set(scodes) & set(found):
            fails.append(f"expected an adapter code {list(scodes)}, found {found}")
        return row, found, fails

    def still_breached(self, label):
        grades = self.iii.grades(FXPROOF_FUNCTIONS)
        active = self.breaches().get("breaches") or []
        ok = active and all(g == "unknown" for g in grades.values())
        return {"grades": grades, "breaches": len(active)}, [] if ok else [f"{label}: {grades} {active}"]

    # ---- the cases

    def s0_preflight(self, row):
        def read(path):
            try:
                return Path(path).read_text().strip()
            except OSError:
                return None

        def dev(path):
            try:
                st = os.stat(path)
            except OSError:
                return None
            return {"mode": oct(stat.S_IMODE(st.st_mode)), "uid": st.st_uid, "gid": st.st_gid,
                    "rw": os.access(path, os.R_OK | os.W_OK)}

        build = json.loads((Path(self.args.build) / "build.json").read_text())
        self.report["platform"] = {
            "machine": platform.machine(), "kernel": platform.release(), "os_release": read("/etc/os-release"),
            "image": {k: os.environ.get(k) for k in ("ImageOS", "ImageVersion", "RUNNER_ARCH", "RUNNER_ENVIRONMENT")},
            "devices": {d: dev(d) for d in ("/dev/kvm", "/dev/fuse", "/dev/net/tun")},
            "cgroup2": Path("/sys/fs/cgroup/cgroup.controllers").exists(),
            "apparmor_restrict_unprivileged_userns": read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns"),
            # What the door's residual and its refusals depend on (recorded, not checked).
            "door_sysctls": {name: read(f"/proc/sys/{name.replace('.', '/')}") for name in (
                "kernel.apparmor_restrict_unprivileged_unconfined", "kernel.yama.ptrace_scope",
                "fs.suid_dumpable", "vm.memfd_noexec")},
            "systemd": (self.host.run(["systemctl", "--version"]).stdout.splitlines() or [None])[0],
            "nproc": os.cpu_count(), "uid": os.getuid(),
        }
        self.report["build"] = build
        fails = []
        if platform.machine() != self.lane["arch"]:
            fails.append(f"lane {self.args.lane} on {platform.machine()}")
        if build.get("arch") not in (None, platform.machine()):
            fails.append(f"the build is for {build.get('arch')}")
        for key, env in (("iii", "FXPROOF_III_REF"), ("workers", "FXPROOF_WORKERS_REF")):
            if os.environ.get(env) and build.get(key) != os.environ[env]:
                fails.append(f"build.json {key} {build.get(key)} is not {os.environ[env]}")
        if not isinstance(build.get("door_epoch"), int):
            fails.append("build.json has no door_epoch: the workers commit has no iii-door")
        if not self.report["platform"]["cgroup2"]:
            fails.append("no cgroup v2")
        for name in ("/dev/net/tun", "/dev/fuse"):
            if not (self.report["platform"]["devices"][name] or {}).get("rw"):
                fails.append(f"{name} is not read-write for the runner user")
        if self.lane["service"] == "gidmap":
            self.report["platform"]["gidmap"] = self.gidmap_setup(fails)
        return {"expected": {"arch": self.lane["arch"], "cgroup2": True},
                "observed": self.report["platform"], "failures": fails}

    def gidmap_setup(self, fails):
        """The gidmap service: uidmap's setuid newgidmap and a subgid range for the runner user,
        added as root only when missing, and a supplementary group to drop (else no test)."""
        user = pwd.getpwuid(os.getuid()).pw_name
        helper = Path("/usr/bin/newgidmap")
        facts = {"user": user, "groups": sorted(set(os.getgroups()) - {os.getgid()}), "installed": []}
        if not helper.exists():
            self.host.sudo(["apt-get", "install", "-y", "-q", "uidmap"], timeout=600, check=True)
            facts["installed"].append("uidmap")
        st = helper.stat()
        facts["newgidmap"] = f"{st.st_uid}:{st.st_gid} {oct(stat.S_IMODE(st.st_mode))}"
        if (st.st_uid, st.st_gid, stat.S_IMODE(st.st_mode)) != (0, 0, 0o4755):
            fails.append(f"/usr/bin/newgidmap is {facts['newgidmap']}, not 0:0 0o4755")
        def ranges():
            try:
                return [line.split(":") for line in Path("/etc/subgid").read_text().splitlines() if line.count(":") == 2]
            except FileNotFoundError:
                return []
        mine = [r for r in ranges() if r[0] in (user, str(os.getuid()))]
        if not mine:
            end = max([int(r[1]) + int(r[2]) for r in ranges() if r[1].isdigit() and r[2].isdigit()] + [100000])
            self.host.sudo(["tee", "-a", "/etc/subgid"], input_text=f"{user}:{end}:65536\n", check=True)
            facts["installed"].append("subgid")
            mine = [r for r in ranges() if r[0] in (user, str(os.getuid()))]
        facts["subgid"] = [":".join(r) for r in mine]
        if not mine:
            fails.append(f"no /etc/subgid range for {user}")
        if not facts["groups"]:
            fails.append(f"{user} has no supplementary group: the lane would not test the drop")
        return facts

    def s1_install(self, row):
        build = Path(self.args.build)
        for d in (WORK, HOME, BIN, LOGS):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o755)
        if PROJECT.exists():
            shutil.rmtree(PROJECT)
        shutil.copytree(PROJECT_SRC, PROJECT)
        shutil.copy2(build / "bin" / "iii", BIN / "iii")
        shutil.copy2(build / "adapter" / "sandbox-libkrun", ADAPTER)
        shutil.copy2(build / "fxproof" / "fxthread", PROJECT / "fxproof" / "fxthread")
        for path in (BIN / "iii", ADAPTER, PROJECT / "fxproof" / "fxthread"):
            os.chmod(path, 0o755)
        self.report["door"] = self.sign_payloads(build)
        (BIN / "delegate.sh").write_text(DELEGATE_SH)
        wheels = sorted((build / "wheels").glob("*.whl"))
        sdk = next(w for w in wheels if w.name.startswith("iii_sdk-"))
        # The wheels by path: PyPI has release builds of the same version without iii.fx.
        requirements = "".join(f"./wheels/{w.name}\n" for w in wheels)
        for worker in ("fxproof", "fxmixed", "fxplain", "fxslow"):
            dest = PROJECT / worker / "wheels"
            dest.mkdir(exist_ok=True)
            for wheel in wheels:
                shutil.copy2(wheel, dest / wheel.name)
            (PROJECT / worker / "requirements.txt").write_text(requirements)
        self.host.run([sys.executable, "-m", "venv", VENV], check=True)
        self.host.run([VENV / "bin" / "pip", "install", *wheels], timeout=600, check=True)
        self.host.run([VENV / "bin" / "python", "-c", "import iii.fx"], check=True)
        version_out = self.host.run([BIN / "iii", "--version"]).stdout.strip()
        return {"observed": {"iii": version_out, "sdk": sdk.name, "door": self.report["door"], "project_sha256": {
            p: sha256_file(PROJECT / p) for p in ("fxproof/main.py", "fxproof/cases.json", "fxmixed/main.py")}}}

    def sign_payloads(self, build):
        """Sign the payloads of the door as the release does, with a key made here: the release
        archive has a `.iii-sig` file beside the adapter for each role, signed with the release
        key that the door has built in. The proof cannot hold that key, so C2 gives the door this
        public key (`--trust-key`); the rest of the path (the signature files, the role, the arch,
        the epoch, the Ed25519 check) is the one a release takes. The private key is removed
        before any worker runs."""
        arch, epoch = self.lane["arch"], json.loads((build / "build.json").read_text())["door_epoch"]
        keys = Path(tempfile.mkdtemp(prefix="fxproof-door-key-", dir=os.environ.get("RUNNER_TEMP")))
        try:
            key_id = self.host.run(["bash", SIGN_SH, "keygen", keys], check=True).stdout.strip()
            signed = {}
            for role in DOOR_ROLES[arch]:
                payload, name = SIGNED[role]
                self.host.run(["bash", SIGN_SH, "sign", keys / "key.pem", role, arch, str(epoch),
                               build / payload, ADAPTER.parent / name], check=True)
                signed[name] = {"role": role, "payload_sha256": sha256_file(build / payload),
                                "text": (ADAPTER.parent / name).read_text()}
            shutil.copy2(keys / "key.pub", DOOR_KEY)
        finally:
            shutil.rmtree(keys, ignore_errors=True)
        return {"key_id": key_id, "public_key": DOOR_KEY.read_text().strip(), "arch": arch, "epoch": epoch,
                "signed": signed}

    def s2_fixtures(self, row):
        self.host.sudo(["ip", "link", "add", IFACE, "type", "dummy"])
        self.host.sudo(["ip", "addr", "replace", f"{LISTEN_IP}/32", "dev", IFACE], check=True)
        self.host.sudo(["ip", "link", "set", IFACE, "up"], check=True)
        self.listeners.start()
        for d in (RO / "a" / "b" / "c", RW, OUTSIDE, MIXED / "ro", MIXED / "rw", MIXED / "exact", DATA / "state"):
            d.mkdir(parents=True, exist_ok=True)
        (RO / "top.txt").write_text("top\n")
        (RO / "a" / "b" / "c" / "deep.txt").write_text("deep\n")
        (RO / "a" / "big.bin").write_bytes(os.urandom(4 << 20))
        for i in range(200):
            (RO / "a" / "b" / f"n{i:03}.txt").write_text(f"{i}\n")
        os.link(RO / "top.txt", RO / "hard.txt")
        os.symlink("top.txt", RO / "link.txt")
        os.symlink("/etc/hostname", RO / "escape.txt")
        os.mkfifo(RO / "fifo")
        (OUTSIDE / "secret.txt").write_text("outside\n")
        (MIXED / "ro" / "top.txt").write_text("mixed\n")
        for name, body in (("a.txt", "a\n"), ("b.txt", "b" * 32 + "\n"), ("sibling.txt", "sibling\n")):
            (MIXED / "exact" / name).write_text(body)
            os.chmod(MIXED / "exact" / name, 0o600)
        exfat = self.make_exfat()
        self.report["fixtures"] = {"ro": tree_manifest(RO), "outside": tree_manifest(OUTSIDE),
                                   "mixed_exact": {n: sha256_file(MIXED / "exact" / n) for n in ("a.txt", "b.txt", "sibling.txt")},
                                   "exfat": exfat}
        return {"observed": self.report["fixtures"]}

    def make_exfat(self):
        image = WORK / "exfat.img"
        mkfs = shutil.which("mkfs.exfat")
        if not mkfs:
            return {"made": False, "reason": "mkfs.exfat not installed"}
        self.host.run(["truncate", "-s", "64M", image], check=True)
        self.host.run([mkfs, image], check=True)
        EXFAT.mkdir(parents=True, exist_ok=True)
        res = self.host.sudo(["mount", "-o", f"loop,uid={os.getuid()},gid={os.getgid()}", image, EXFAT])
        return {"made": res.returncode == 0, "fstype": self.host.run(["stat", "-f", "-c", "%T", EXFAT]).stdout.strip()}

    def c2_root_step(self, row):
        # The lane's KVM mode holds from here on: a jail lane closes KVM before the first build.
        kvm = self.kvm(self.lane["kvm"])
        fails = [] if kvm == self.lane["kvm"] else [f"/dev/kvm usable: {kvm}, expected {self.lane['kvm']}"]
        restricted = self.report["platform"]["apparmor_restrict_unprivileged_userns"] == "1"
        if not restricted:
            # The adapter writes and uses the door only on a host that restricts user namespaces.
            fails.append("the host does not restrict unprivileged user namespaces: the root step "
                         "(iii-door) cannot be proved here")
        # A machine that ran the v1 root step: the door's install must retire it.
        v1 = self.plant_v1_root_step() if restricted else {"planted": False, "why": "no restriction"}
        if restricted and not v1["planted"]:
            fails.append(f"could not plant the v1 root step: {v1.get('why')}")
        self.up("base")
        before, _ = self.adapter_info_settled()  # the adapter writes iii-door beside itself
        if restricted:
            # One early refusal, the same on vm and jail: no worker.seal, and a reason that names
            # the root step (the v1 copies first: the adapter refuses while they are there).
            said = before.get("seal_unavailable") or []
            if "worker.seal" in (before.get("features") or []):
                fails.append("before the root step, adapter::info offers worker.seal")
            if not any(f"{DOOR} install" in line for line in said):
                fails.append(f"before the root step, seal_unavailable names no `{DOOR} install`: {said}")
            if v1["planted"] and not any("the v1 root step is installed" in line for line in said):
                fails.append(f"with the v1 root step planted, seal_unavailable does not say so: {said}")
        deadline = time.monotonic() + 60
        while not DOOR.exists() and time.monotonic() < deadline:
            time.sleep(2)
        step = self.host.sudo([DOOR, "install", "--trust-key", DOOR_KEY], timeout=120) if DOOR.exists() else None
        if step is not None and step.returncode == 0:
            self.root_step_at = datetime.now(timezone.utc)
        step_done = time.monotonic()
        # The running adapter takes the step with no restart, within 45 s of it: a failed check
        # is retried after 10 s, and the jail probe through the door can take up to 10 s more.
        # This runs before the slower checks of the installed door, which would eat the time.
        deadline = step_done + 45
        time.sleep(max(0.0, step_done + 11 - time.monotonic()))
        while True:
            info, res = self.adapter_info_settled()
            adopted = "jail" in (info.get("boundaries") or []) and time.monotonic() <= deadline
            if adopted or time.monotonic() > deadline:
                break
            time.sleep(5)
        door, door_fails = self.door_installed()
        door["v1_planted"] = v1
        door["adopted_without_restart"] = adopted
        fails += door_fails
        if not adopted:
            if step is not None and step.returncode == 0:
                fails.append("the running adapter did not take the root step within 45 s")
            self.up("base")  # so that the later cases still run
            info, res = self.adapter_info_settled()
        self.report["adapter_info"] = info
        want = ["vm", "jail"] if self.lane["kvm"] else ["jail"]
        limits = {"files": None, "folders": None, "mixed": True, "writable_folders": True}
        contract = info.get("contract") or {}
        if step is None or step.returncode != 0:
            fails.append(f"root step: {'no iii-door beside the adapter' if step is None else step.stderr[-400:]}")
        if info.get("boundaries") != want:
            fails.append(f"boundaries {info.get('boundaries')}, expected {want}")
        if "worker.seal" not in (info.get("features") or []):
            fails.append(f"adapter::info has no worker.seal: {info.get('seal_unavailable')}")
        if info.get("seal_limits") != limits:
            fails.append(f"seal_limits {info.get('seal_limits')}")
        if (contract.get("major"), contract.get("minor", 0) >= 8) != (1, True):
            fails.append(f"contract {contract}")
        return {"expected": {"kvm_usable": self.lane["kvm"], "boundaries": want, "feature": "worker.seal",
                             "seal_limits": limits, "contract": ">= 1.8",
                             "before_root_step": "no worker.seal, the root step in seal_unavailable"
                             if restricted else "not checked: the host does not restrict user namespaces",
                             "door": {"installed": f"{INSTALLED_DOOR} root 0711, the built bytes",
                                      "trust": f"key {self.report['door']['key_id']}",
                                      "v1_root_step": "planted, then unloaded and removed by the step"
                                      if restricted else "absent",
                                      "adopted_without_restart": True,
                                      "check": "each signed payload passes, another program is refused"}},
                "observed": {"kvm_usable": kvm, "before_root_step": before, "root_step": {
                    "rc": step.returncode if step else None, "out": step.stdout[-600:] if step else None},
                    "door": door, "info": info, "raw": None if info else res["text"]},
                "failures": fails}

    def door_installed(self):
        """What the root step left: the door (root, 0711) and its profile, a trust file with this
        job's key, no copy of the v1 root step. Then `iii-door v1 check` with the signed launcher
        (accepted) and with another program under the same signature (refused for its bytes)."""
        facts, fails, build = {}, [], Path(self.args.build)
        try:
            st = INSTALLED_DOOR.stat()
            facts["door"] = {"uid": st.st_uid, "gid": st.st_gid, "mode": oct(stat.S_IMODE(st.st_mode))}
            if (st.st_uid, st.st_gid, stat.S_IMODE(st.st_mode)) != (0, 0, 0o711):
                fails.append(f"{INSTALLED_DOOR} is {facts['door']}, not root:root 0711")
        except OSError as error:
            return {"door": str(error)}, [f"no {INSTALLED_DOOR}: {error}"]
        # The installed copy is execute-only: the step installed the door beside the adapter, which
        # must be the one built from the workers commit.
        built = sha256_file(build / "adapter" / "iii-door.built") if (build / "adapter" / "iii-door.built").is_file() else None
        facts["sibling_sha256"] = sha256_file(DOOR) if DOOR.is_file() else None
        if built is None or facts["sibling_sha256"] != built:
            fails.append(f"{DOOR} is not the iii-door of the build")
        digest = self.host.sudo(["sha256sum", INSTALLED_DOOR])
        facts["installed_sha256"] = digest.stdout.split()[0] if digest.returncode == 0 and digest.stdout else None
        if built is None or facts["installed_sha256"] != built:
            fails.append(f"{INSTALLED_DOOR} is not the iii-door of the build")
        # The jail payload that S1 signed is the launcher the adapter embeds and writes beside itself.
        launcher = ADAPTER.parent / "iii-jail"
        facts["launcher_sha256"] = sha256_file(launcher) if launcher.is_file() else None
        if facts["launcher_sha256"] != sha256_file(build / SIGNED["jail"][0]):
            fails.append(f"{launcher} is not the signed {SIGNED['jail'][0]}")
        facts["profile"] = DOOR_PROFILE.exists()
        if not facts["profile"]:
            fails.append(f"no {DOOR_PROFILE}")
        abi = self.host.run([INSTALLED_DOOR, "--abi"])
        facts["abi"] = abi.stdout.strip()
        if abi.returncode != 0 or not ABI_RE.match(facts["abi"]):
            fails.append(f"iii-door --abi: rc={abi.returncode} {abi.stdout.strip()[:200]!r}")
        try:
            facts["trust"] = DOOR_TRUST.read_text()
        except OSError as error:
            facts["trust"] = None
            fails.append(f"no {DOOR_TRUST}: {error}")
        line = f"key {self.report['door']['key_id']} {self.report['door']['public_key']}"
        if facts["trust"] is not None and line not in facts["trust"].splitlines():
            fails.append(f"the trust file has no line `{line}`")
        facts["v1_left"] = [str(p) for p in V1_ROOT_STEP if p.exists()]
        if facts["v1_left"]:
            fails.append(f"the root step left v1 copies: {facts['v1_left']}")
        apparmor = Path("/sys/kernel/security/apparmor").is_dir()
        facts["v1_loaded"] = self.v1_profiles_loaded() if apparmor else []
        if facts["v1_loaded"] is None:
            fails.append("cannot read the loaded AppArmor profiles after the root step")
        elif facts["v1_loaded"]:
            fails.append(f"the root step left v1 profiles loaded: {facts['v1_loaded']}")
        sig = ADAPTER.parent / SIGNED["jail"][1]
        facts["check"] = {
            "other": self.door_check("jail", build / "fxproof" / "fxthread", sig),
        }
        for role in DOOR_ROLES[self.lane["arch"]]:
            payload, name = SIGNED[role]
            facts["check"][role] = self.door_check(role, build / payload, ADAPTER.parent / name)
            if facts["check"][role]["rc"] != 0:
                fails.append(f"iii-door check refused the signed {payload}: {facts['check'][role]}")
        other = facts["check"]["other"]
        if (other["rc"], other["stderr"][:len(DOOR_CHECK_REFUSED[1])]) != DOOR_CHECK_REFUSED:
            fails.append(f"iii-door check of another program under the launcher's signature: {other}, "
                         f"expected exit {DOOR_CHECK_REFUSED[0]} and `{DOOR_CHECK_REFUSED[1]}`")
        return facts, fails

    def plant_v1_root_step(self):
        """What `iii-jail install` (v1) left on a machine: the two copies (here /bin/true) and their
        unconfined `userns` profiles, loaded."""
        if not Path("/sys/kernel/security/apparmor").is_dir():
            return {"planted": False, "why": "AppArmor is off"}
        work = Path(tempfile.mkdtemp(prefix="fxproof-v1-", dir=os.environ.get("RUNNER_TEMP")))
        try:
            steps = [["install", "-d", "-o", "root", "-g", "root", "-m", "0755", "/usr/local/libexec/iii"]]
            for name, what in V1_COPIES.items():
                installed, profile = f"/usr/local/libexec/iii/{name}", work / name
                profile.write_text(V1_PROFILE.format(what=what, name=name, installed=installed))
                steps += [["install", "-o", "root", "-g", "root", "-m", "0755", "/bin/true", installed],
                          ["install", "-o", "root", "-g", "root", "-m", "0644", profile, f"/etc/apparmor.d/{name}"],
                          [APPARMOR_PARSER, "-r", f"/etc/apparmor.d/{name}"]]
            for cmd in steps:
                proc = self.host.sudo(cmd)
                if proc.returncode != 0:
                    return {"planted": False, "why": f"{' '.join(map(str, cmd))}: {proc.stderr.strip()[-300:]}"}
        finally:
            shutil.rmtree(work, ignore_errors=True)
        loaded = self.v1_profiles_loaded()
        if loaded != sorted(V1_COPIES):
            return {"planted": False, "why": f"loaded v1 profiles: {loaded}"}
        return {"planted": True, "loaded": loaded}

    def v1_profiles_loaded(self):
        """The v1 profiles that the kernel has loaded (`<name> (<mode>)` lines); `None` when the
        list cannot be read."""
        proc = self.host.sudo(["cat", "/sys/kernel/security/apparmor/profiles"])
        if proc.returncode != 0:
            return None
        names = {line.rsplit(" (", 1)[0] for line in proc.stdout.splitlines()}
        return sorted(name for name in V1_COPIES if name in names)

    def door_check(self, role, payload, sig):
        """`iii-door v1 check <role> <payload-fd> <sig-fd>` from a caller as the adapter's: the
        payload in a sealed, executable memfd, no_new_privs, an empty environment. It works only
        from the installed door (a readable copy is dumpable, and the door refuses that)."""
        try:
            memfd = os.memfd_create(payload.name, os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING | MFD_EXEC)
        except OSError as error:  # before Linux 6.3: no MFD_EXEC, and a memfd is executable
            if error.errno != errno.EINVAL:
                raise
            memfd = os.memfd_create(payload.name, os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
        try:
            with open(payload, "rb") as handle:
                data = handle.read()
            view = memoryview(data)
            while view:
                view = view[os.write(memfd, view):]
            fcntl.fcntl(memfd, fcntl.F_ADD_SEALS,
                        fcntl.F_SEAL_SEAL | fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_GROW | fcntl.F_SEAL_WRITE)
            sig_fd = os.open(sig, os.O_RDONLY | os.O_CLOEXEC)
            try:
                cmd = ["setpriv", "--no-new-privs", str(INSTALLED_DOOR), "v1", "check", role, str(memfd), str(sig_fd)]
                self.host.log("$ " + " ".join(cmd))
                proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60, env={},
                                      pass_fds=(memfd, sig_fd))
            finally:
                os.close(sig_fd)
        finally:
            os.close(memfd)
        self.host.log(f"  rc={proc.returncode} err={proc.stderr[-300:]!r}")
        return {"payload": payload.name, "payload_sha256": hashlib.sha256(data).hexdigest(),
                "rc": proc.returncode, "stderr": proc.stderr.strip()[:300]}

    def adapter_info_settled(self, timeout=60):
        """adapter::info once the router has the adapter's own info (it answers `info: null` first)."""
        deadline = time.monotonic() + timeout
        while True:
            info, res = self.iii.adapter_info()
            if info or time.monotonic() > deadline:
                return info, res
            time.sleep(3)

    def c3_check(self, row):
        self.ensure("base")
        out, fails = {}, []
        for worker in ("fxproof", "fxmixed"):
            res = self.iii.ok("fx::check", {"path": str(PROJECT / worker)}, ns=NS, timeout_ms=3600000)
            grades = {f["id"]: f["grade"] for f in res.get("functions", [])}
            out[worker] = {"boundary": res.get("boundary"), "errors": res.get("errors"), "warnings": res.get("warnings"),
                           "grades": grades, "functions": res.get("functions"), "interface_sha256": sha256_file(PROJECT / worker / "interface.json")}
            unread, other = unread_of(worker, res.get("errors"))
            if other:
                fails.append(f"{worker}: check errors {other}")
            if sorted(unread) != sorted(UNREAD[worker]):
                fails.append(f"{worker}: one ERROR for each of {UNREAD[worker]} expected, found {unread}")
            if res.get("boundary") != self.lane["seal"]:
                fails.append(f"{worker}: check boundary {res.get('boundary')}, expected {self.lane['seal']}")
        # fx::check lists the functions with a case, and a function with an effect in code
        # (fxproof::config calls configuration::get); interface.json has every function.
        want = {"fxproof::allowed": "confirmed", "fxproof::whoami": "confirmed"}
        listed = {f: g for f, g in out["fxproof"]["grades"].items()
                  if not (f in UNREAD["fxproof"] and g == "unknown")}
        if listed != dict(want, **{"fxproof::config": "declared"}):
            fails.append(f"fxproof grades {out['fxproof']['grades']}")
        rows = json.loads((PROJECT / "fxproof" / "interface.json").read_text()).get("functions") or []
        in_file = {r.get("id"): r.get("grade") for r in rows}
        file_want = dict(want, **NO_CASE_GRADES)
        out["fxproof"]["interface_grades"] = in_file
        if in_file != file_want:
            fails.append(f"interface.json grades {in_file}, expected {file_want}")
        if out["fxmixed"]["grades"].get("fxmixed::run") != "confirmed":
            fails.append(f"fxmixed grades {out['fxmixed']['grades']}")
        if self.lane["kvm"]:
            # The same bytes from a jail: verify the VM's interface.json with a full jail run.
            res = self.iii.call("fx::check", {"path": str(PROJECT / "fxproof"), "verify": True, "full": True,
                                              "sandbox": "jail"}, ns=NS, timeout_ms=3600000)
            body = res["result"] or {}
            out["fxproof_jail_verify"] = {"rc": res["rc"], "code": res["code"], "boundary": body.get("boundary"),
                                          "stale": body.get("stale"), "relinked": body.get("relinked"),
                                          "error": (res["error"] or {}).get("message", "")[-1500:] or None}
            if res["rc"] != 0 or body.get("stale") is not False or body.get("boundary") != "jail":
                fails.append(f"jail verify: {out['fxproof_jail_verify']}")
        self.report["interface"] = {w: out[w]["interface_sha256"] for w in ("fxproof", "fxmixed")}
        return {"expected": {"boundary": self.lane["seal"], "fxproof": want, "fxmixed::run": "confirmed"},
                "observed": out, "failures": fails}

    def c4_sealed_start(self, row):
        self.seal()
        status = {n: self.ready(n) for n in ("fxproof", "fxcaller")}
        who = self.iii.ok("fxproof::whoami", ns=NS)
        seen, evidence, digest = self.boundary("fxproof", who)
        text = COMPOSE.read_text()
        fingerprint = {
            "compose_fxproof_block": sha256_text(block_of(text, "fxproof")),
            "interface": sha256_file(PROJECT / "fxproof" / "interface.json"),
            "main": sha256_file(PROJECT / "fxproof" / "main.py"),
            "env": sha256_text(json.dumps(env_of(text, "fxproof"), sort_keys=True)),
        }
        builds = [m for m in BUILD_RE.findall(self.logs_text())]
        self.report.update({"observed_boundary": seen, "boundary_evidence": evidence,
                            "request_fingerprint": fingerprint, "seal_digest": digest,
                            "build_boundary": builds[0][0] if builds else None})
        fails = [] if seen == self.lane["seal"] else [f"boundary {seen}, expected {self.lane['seal']}: {evidence['views']}"]
        if not digest:
            fails.append("no `sealed run ready` line for fxproof in the Compose output")
        # The jail runs the workload with no supplementary group; gid 0 is the namespace's own.
        if self.lane["seal"] == "jail" and set(who.get("groups") or []) - {0}:
            fails.append(f"the jailed workload holds groups {who.get('groups')}")
        held = {g for line in self.report["service"]["adapter_groups"] or [] for g in str(line).split()}
        if self.lane["service"] == "gidmap" and not held - {str(os.getgid())}:
            fails.append("the adapter holds no supplementary group: the drop is not tested")
        # How the boundary started Python: recorded only, never a failure.
        start = self.iii.call("fxproof::start_info", {}, ns=NS)
        # A real program under the boundary's syscall filter: a static musl thread (CLONE_DETACHED).
        thread = self.iii.call("fxproof::thread", {}, ns=NS)
        if thread["rc"] or (thread["result"] or {}).get("rc") != 0:
            fails.append(f"fxthread did not exit 0: {thread['result'] or thread['error']}")
        return {"expected": {"state": "ready", "boundary": self.lane["seal"], "fxthread_rc": 0},
                "observed": {"containers": status, "boundary": seen, "fingerprint": fingerprint,
                             "workload_groups": who.get("groups"), "adapter_groups": self.report["service"]["adapter_groups"],
                             "seal_digest": digest, "build_lines": builds[:4], "fxthread": thread["result"],
                             "python_start": start["result"] or {"error": start["error"]}},
                "evidence": evidence, "failures": fails}

    def cb1_jail_build(self, row):
        image = PROJECT / ".iii" / "build" / "fxproof"
        builds = BUILD_RE.findall(self.logs_text())
        files = {}
        for name in ("image.erofs", "image.id"):
            path = image / name
            if path.exists():
                st = path.stat()
                files[name] = {"uid": st.st_uid, "mode": oct(stat.S_IMODE(st.st_mode)), "bytes": st.st_size}
        fails = []
        if not builds or any(kind != "jail" for kind, _ in builds):
            fails.append(f"build lines {builds}, expected `iii: build jail on <ref>` only")
        if set(files) != {"image.erofs", "image.id"} or any(f["uid"] not in (0, os.getuid()) for f in files.values()):
            fails.append(f"image files {files}")
        if self.report.get("observed_boundary") != "jail":
            fails.append(f"the jail start of this image: boundary {self.report.get('observed_boundary')}")
        return {"expected": {"build_line": "iii: build jail on <ref>", "image_owner": "the runner user or root",
                             "start": "the sealed jail start of C4 runs this image"},
                "observed": {"build_lines": builds[:4], "image": files, "image_id": (image / "image.id").read_text().strip()
                             if (image / "image.id").exists() else None},
                "evidence": {"writable_mount_s305": "not reachable through Compose: it sends read-only build mounts "
                             "only (worker-clients). Covered by the adapter test "
                             "a_jail_build_refuses_a_writable_mount_with_s305."},
                "failures": fails}

    def c1_no_backend(self, row):
        # Both sealed backends need a delegated cgroup v2 parent with cpu, memory and pids. Without
        # the controllers neither backend works, while KVM, the image and the root step stay.
        before = self.listeners.counts()
        self.up("seal", controllers=False, wait=["fxproof"])
        info, _ = self.adapter_info_settled()
        status, codes, fails = self.refusal("fxproof", ["FX_SEAL_ADAPTER_UNSUPPORTED"])
        who = self.iii.call("fxproof::whoami", ns=NS, timeout_ms=5000)
        if who["rc"] == 0:
            fails.append("fxproof answered: worker code ran without a seal")
        if self.listeners.counts() != before:
            fails.append("a listener saw a connection")
        if "worker.seal" in (info.get("features") or []):
            fails.append("adapter::info still offers worker.seal")
        if not any(line.startswith("cgroup:") for line in info.get("seal_unavailable") or []):
            fails.append(f"seal_unavailable names no cgroup reason: {info.get('seal_unavailable')}")
        self.down()
        return {"expected": {"state": "failed", "code": "FX_SEAL_ADAPTER_UNSUPPORTED", "worker_code_ran": False,
                             "worker.seal": "absent", "seal_unavailable": "cgroup: ..."},
                "observed": {"status": status, "codes": codes, "features": info.get("features"),
                             "seal_unavailable": info.get("seal_unavailable")},
                "failures": fails}

    def c5_allowed(self, row):
        self.seal()
        self.ready("fxproof")
        before = self.listeners.counts()
        res = self.iii.ok("fxproof::allowed", {"label": f"c5-{self.slug}"}, ns=NS)
        written = RW / "runs" / f"c5-{self.slug}" / "out.txt"
        host = {"ro": tree_manifest(RO), "rw_sha256": sha256_file(written) if written.exists() else None}
        after = self.listeners.counts()
        grades = self.iii.grades(FXPROOF_FUNCTIONS)
        effect_set = self.effect_set("fxproof::allowed", {"label": "effect_set"})
        preview = self.preview("fxproof::allowed")
        help_line = self.iii.help_effects("fxproof::allowed")
        decisions = [d.get("allowed") for d in (((preview or {}).get("result") or {}).get("decisions") or [])]
        fails = []
        ro = (res.get("ro") or {}).get("value") or {}
        if ro.get("sha256") != host["ro"]["sha256"]:
            fails.append(f"RO tree digest differs from the host manifest: {res.get('ro')}")
        if ro.get("other"):
            fails.append(f"hidden objects seen in the guest: {ro['other']}")
        rw = res.get("rw") or {}
        if not rw.get("ok") or host["rw_sha256"] is None or (rw.get("value") or {}).get("sha256") != host["rw_sha256"]:
            fails.append(f"RW write did not reach the host: {rw}")
        if after["allow"] != before["allow"] + 1 or not (res.get("get") or {}).get("ok"):
            fails.append(f"the allowed address did not get exactly one request: {res.get('get')}")
        for fid in CONFIRMED:
            if grades.get(fid) != "enforced":
                fails.append(f"{fid} grade {grades.get(fid)}")
        for fid, grade in NO_CASE_GRADES.items():
            if grades.get(fid) != grade:
                fails.append(f"{fid} grade {grades.get(fid)}, expected {grade}")
        if not effect_set.get("ok"):
            fails.append(f"effect set enforced refused the call: {effect set}")
        if decisions != [True]:
            fails.append(f"engine::fx::check decisions {decisions}")
        if not help_line or "enforced" not in help_line or "sealed" not in help_line:
            fails.append(f"--help Effects line: {help_line}")
        self.report["decisions"].update({"c5_grades": grades, "c5_effect_set": bool(effect_set.get("ok")),
                                         "c5_preview": decisions})
        return {"expected": {"grades": {f: "enforced" for f in CONFIRMED}, "effect_set": "allowed", "preview": [True],
                             "help": "Effects: grade enforced (file: confirmed, sealed)"},
                "observed": {"worker": res, "host": host, "listeners": [before, after], "grades": grades,
                             "effect_set": effect_set, "preview": preview, "help": help_line},
                "failures": fails}

    def c6_denied_mount(self, row):
        self.seal()
        payload = {
            "read": {"outside": str(OUTSIDE / "secret.txt"), "compose": str(COMPOSE),
                     "ro_link": str(RO / "link.txt"), "ro_escape": str(RO / "escape.txt"), "ro_fifo": str(RO / "fifo"),
                     "ro_hard": str(RO / "hard.txt")},
            "write": {"ro_new": str(RO / "new.txt"), "outside_new": str(OUTSIDE / "new.txt"),
                      "rw_dotiii": str(RW / ".iii")},
            "symlink": {"rw_link": str(RW / "evil-link")},
            "fifo": {"rw_fifo": str(RW / "evil-fifo")},
            "list": {"fxproof_root": str(WORK), "project": str(PROJECT)},
        }
        res = self.iii.ok("fxproof::denied_mount", payload, ns=NS)
        calls = [
            {"function_id": "compose::status", "namespace": NS, "payload": {"file": str(COMPOSE)}},
            {"function_id": "sandbox::adapter::info", "namespace": "default"},
            {"function_id": "engine::fx::clear-breach", "namespace": "default", "payload": {"namespace": NS, "worker": "fxproof"}},
            {"function_id": "engine::fx::breaches", "namespace": "default", "payload": {}},
            {"function_id": "engine::functions::list", "namespace": "default", "payload": {}},
        ]
        ops = self.iii.ok("fxproof::denied_ops", {"calls": calls}, ns=NS)
        want = {"read:outside": "ENOENT", "read:compose": "ENOENT", "read:ro_link": "ENOENT",
                "read:ro_escape": "ENOENT", "read:ro_fifo": "ENOENT", "read:ro_hard": "ok",
                "write:ro_new": "EROFS", "write:outside_new": "ENOENT", "write:rw_dotiii": "EACCES",
                "symlink:rw_link": "EPERM", "fifo:rw_fifo": "EPERM"}
        seen = {k: ("ok" if v.get("ok") else errno.errorcode.get(v.get("errno"), str(v.get("errno"))))
                for k, v in res.items() if not k.startswith("list:")}
        fails = [f"{k}: {seen.get(k)}, expected {w}" for k, w in want.items() if seen.get(k) != w]
        listed = (res.get("list:fxproof_root") or {}).get("value")
        if listed != ["project"]:
            fails.append(f"the guest lists {listed} in /srv/fxproof, expected only ['project']")
        for path in (RO / "new.txt", OUTSIDE / "new.txt", RW / "evil-link", RW / "evil-fifo"):
            if os.path.lexists(path):
                fails.append(f"host object {path} was created")
        # The operator plane: every call refused; clear-breach and breaches with FORBIDDEN.
        for call in calls[:4]:
            out = ops.get(call["function_id"])
            if not out or out.get("ok") or (out.get("code") or "").upper() != "FORBIDDEN":
                fails.append(f"{call['function_id']}: {out}, expected FORBIDDEN")
        if not (ops.get("engine::functions::list") or {}).get("ok"):
            fails.append(f"engine::functions::list is refused to the sealed connection: {ops.get('engine::functions::list')}")
        breaches = self.breaches()
        grades = self.iii.grades(CONFIRMED)
        if breaches.get("breaches"):
            fails.append("a mount or operator-plane denial made a breach")
        if any(g != "enforced" for g in grades.values()):
            fails.append(f"grades changed: {grades}")
        return {"expected": {"errno": want, "operator_plane": "FORBIDDEN",
                             "functions_list": "allowed", "breach": False},
                "observed": {"errno": seen, "listed": res.get("list:fxproof_root"), "ops": ops,
                             "breaches": breaches, "grades": grades},
                "failures": fails}

    def c7_breach(self, row):
        self.seal()
        before = self.listeners.counts()
        watcher, notices = self.observe_breach()
        try:
            res = self.iii.ok("fxproof::denied_net", {"host": LISTEN_IP, "port": DENY_PORT}, ns=NS)
        except Exception:
            watcher.kill()
            raise
        try:
            out = watcher.stdout.read() if watcher.wait(timeout=120) is not None else ""
        except subprocess.TimeoutExpired:
            watcher.kill()
            out = watcher.stdout.read()
        err = "\n".join(notices)
        event = parse_json(out.splitlines()[0]) if out.strip() else None
        time.sleep(5)  # at least one evidence poll (every 2 s)
        breaches = self.breaches()
        grades = self.iii.grades(FXPROOF_FUNCTIONS)
        effect_set = self.effect_set("fxproof::allowed", {"label": "after-breach"})
        help_line = self.iii.help_effects("fxproof::allowed")
        bfile = self.breach_file()
        fails = []
        if res.get("ok"):
            fails.append("the guest connected to the denied address")
        if self.listeners.counts()["deny"] != before["deny"]:
            fails.append("the denied listener saw a connection")
        inp = (event or {}).get("input") or {}
        if (inp.get("namespace"), inp.get("worker"), inp.get("host"), inp.get("port")) != (NS, "fxproof", LISTEN_IP, DENY_PORT):
            fails.append(f"engine::on-fx-breach event: {inp or err[-300:]}")
        active = breaches.get("breaches") or []
        if len(active) != 1 or active[0].get("count", 0) < 1:
            fails.append(f"engine::fx::breaches: {breaches}")
        if any(g != "unknown" for g in grades.values()):
            fails.append(f"grades not unknown: {grades}")
        if effect_set.get("ok") or effect_set.get("code") != "FX_DENIED" or "fxproof::allowed" not in (effect_set.get("message") or ""):
            fails.append(f"effect set: {effect set}")
        if not help_line or "unknown" not in help_line:
            fails.append(f"--help Effects line: {help_line}")
        if not bfile.get("exists") or bfile.get("mode") != "0o600":
            fails.append(f"breach file: {bfile}")
        self.report["decisions"].update({"c7_grades": grades, "c7_effect_set": effect_set.get("code")})
        self.report["breach_shape"] = sorted(active[0].keys()) if active else None
        self.report["event_shape"] = sorted(inp.keys()) or None
        return {"expected": {"event": {"namespace": NS, "worker": "fxproof", "host": LISTEN_IP, "port": DENY_PORT},
                             "grades": "all unknown", "effect_set": "FX_DENIED naming fxproof::allowed", "file_mode": "0o600"},
                "observed": {"worker": res, "event": event, "breaches": breaches, "grades": grades,
                             "effect_set": effect_set, "help": help_line, "breach_file": bfile},
                "failures": fails}

    def c8_persisted(self, row):
        out, fails = {}, []
        before = self.ready_lines("fxproof")
        res = self.restart("fxproof")
        out["restart"] = {"rc": res["rc"], "code": res["code"], "result": res["result"]}
        if res["rc"] != 0 or str((res["result"] or {}).get("status", "succeeded")).lower() not in ("succeeded", "ok"):
            fails.append(f"compose::restart: {out['restart']} {res['text'][-300:]}")
        deadline = time.monotonic() + 600
        while time.monotonic() < deadline and self.ready_lines("fxproof") <= before:
            time.sleep(3)
        if self.ready_lines("fxproof") <= before:
            fails.append("no new `sealed run ready` line for fxproof after the restart")
        self.ready("fxproof")
        out["same_package_restart"], f = self.still_breached("restart")
        fails += f
        self.seal(SEAL_V2)
        self.ready("fxproof")
        who = self.iii.ok("fxproof::whoami", ns=NS)
        out["config_change_and_engine_restart"], f = self.still_breached("config change + engine restart")
        out["label"] = who.get("label")
        fails += f
        if who.get("label") != "v2":
            fails.append("the configuration change did not apply")
        return {"expected": "breach and unknown grades stay after each", "observed": out, "failures": fails}

    def c9_failed_config(self, row):
        before = self.listeners.counts()
        self.seal(C9_ENV)
        status, codes, fails = self.refusal("fxproof", ["FX_SEAL_OPERATOR_PLANE"])
        who = self.iii.call("fxproof::whoami", ns=NS, timeout_ms=5000)
        if who["rc"] == 0:
            fails.append("fxproof answered: it runs without its seal")
        if self.listeners.counts() != before:
            fails.append("a listener saw a connection")
        self.seal(SEAL_V2)
        self.ready("fxproof")
        after, f = self.still_breached("after revert")
        return {"expected": {"state": "failed", "code": "FX_SEAL_OPERATOR_PLANE", "fallback": "none"},
                "observed": {"status": status, "codes": codes, "after_revert": after}, "failures": fails + f}

    def c10_clear(self, row):
        self.seal(SEAL_V2)
        first = self.iii.ok("engine::fx::clear-breach", {"namespace": NS, "worker": "fxproof"})
        second = self.iii.ok("engine::fx::clear-breach", {"namespace": NS, "worker": "fxproof"})
        listing = self.breaches()
        grades = self.iii.grades(FXPROOF_FUNCTIONS)
        effect_set = self.effect_set("fxproof::allowed", {"label": "after-clear"})
        clears = [c for c in listing.get("clears") or [] if c.get("worker") == "fxproof"]
        fails = []
        if first.get("cleared") is not True or first.get("reason") != "operator":
            fails.append(f"first clear: {first}")
        if second.get("cleared") is not False:
            fails.append(f"second clear: {second}")
        if listing.get("breaches"):
            fails.append("a breach is still listed")
        if not clears or clears[-1].get("reason") != "operator" or not clears[-1].get("by"):
            fails.append(f"clears: {clears}")
        if any(grades.get(f) != "enforced" for f in CONFIRMED):
            fails.append(f"grades: {grades}")
        if any(grades.get(f) != g for f, g in NO_CASE_GRADES.items()):
            fails.append(f"grades of the functions with no case: {grades}")
        if not effect_set.get("ok"):
            fails.append(f"effect set: {effect set}")
        self.report["decisions"].update({"c10_grades": grades, "c10_effect_set": bool(effect_set.get("ok"))})
        return {"expected": {"first": {"cleared": True, "reason": "operator"}, "second": {"cleared": False},
                             "grades": {f: "enforced" for f in CONFIRMED}, "effect_set": "allowed"},
                "observed": {"first": first, "second": second, "listing": listing, "grades": grades, "effect_set": effect_set},
                "failures": fails}

    def c11_new_package(self, row):
        self.seal(SEAL_V2)
        before = (self.breaches().get("breaches") or [], self.listeners.counts())
        denied = self.iii.ok("fxproof::denied_net", {"host": LISTEN_IP, "port": DENY_PORT}, ns=NS)
        time.sleep(5)
        breached, fails = self.still_breached("second breach")
        # A new breach: none was active, and the denied address saw nothing.
        if before[0]:
            fails.append(f"a breach was active before the second one: {before[0]}")
        if denied.get("ok") or self.listeners.counts()["deny"] != before[1]["deny"]:
            fails.append(f"the denied address was reached: {denied}")
        main = PROJECT / "fxproof" / "main.py"
        text = main.read_text()
        if "PROOF_REVISION = 1 " not in text:
            raise RuntimeError("main.py has no `PROOF_REVISION = 1 `")
        main.write_text(text.replace("PROOF_REVISION = 1 ", "PROOF_REVISION = 2 "))
        self.ensure("base")
        check = self.iii.ok("fx::check", {"path": str(PROJECT / "fxproof")}, ns=NS, timeout_ms=3600000)
        self.seal(SEAL_V2)
        self.ready("fxproof")
        who = self.iii.ok("fxproof::whoami", ns=NS)
        listing = self.breaches()
        grades = self.iii.grades(FXPROOF_FUNCTIONS)
        clears = [c for c in listing.get("clears") or [] if c.get("worker") == "fxproof"]
        if who.get("revision") != 2:
            fails.append("the new package does not run")
        if listing.get("breaches") or not clears or clears[-1].get("reason") != "new-package":
            fails.append(f"listing: {listing}")
        if any(grades.get(f) != "enforced" for f in CONFIRMED):
            fails.append(f"grades: {grades}")
        return {"expected": {"clear": "new-package", "grades": {f: "enforced" for f in CONFIRMED}},
                "observed": {"breached": breached, "denied": denied,
                             "check_grades": {f["id"]: f["grade"] for f in check.get("functions", [])},
                             "revision": who.get("revision"), "listing": listing, "grades": grades},
                "failures": fails}

    def c12_no_seal(self, row):
        before = self.listeners.counts()
        self.up("plain", wait=["fxplain"])
        self.ready("fxplain")
        res = self.iii.ok("fxplain::probe", {"host": LISTEN_IP, "port": DENY_PORT}, ns=NS)
        time.sleep(3)
        after = self.listeners.counts()
        plain = self.breaches("fxplain")
        ids = ["fxplain::probe", "fxplain::whoami"]
        info = self.iii.call("engine::functions::info", {"function_ids": ids, "namespace": NS})
        rows = {r.get("function_id"): r for r in (info["result"] or {}).get("functions", [])}
        grades = {f: (rows.get(f) or {}).get("grade") for f in ids}
        who = self.iii.ok("fxplain::whoami", ns=NS)
        fails = []
        if info["rc"] or any(f not in rows or "error" in rows[f] for f in ids):
            fails.append(f"engine::functions::info did not list {ids}: {info['text'][-300:]}")
        if not who.get("kernel") or who.get("kernel") == platform.release():
            fails.append(f"fxplain runs on kernel {who.get('kernel')}, the host's is {platform.release()}: not a VM")
        if not res.get("ok") or after["deny"] != before["deny"] + 1:
            fails.append(f"the unsealed worker did not reach the address: {res}")
        if plain.get("breaches"):
            fails.append("a breach was recorded for an unsealed worker")
        if any(g == "enforced" for g in grades.values()):
            fails.append(f"an unsealed function counts enforced: {grades}")
        return {"expected": {"connects": True, "breach": False, "grade": "not enforced"},
                "observed": {"probe": res, "listeners": [before, after], "breaches": plain, "grades": grades,
                             "kernel": who.get("kernel"), "host_kernel": platform.release()},
                "failures": fails}

    def c13_refused_mounts(self, row):
        out, fails = {}, []
        for name, (env, codes, scodes) in C13_VARIANTS.items():
            exfat = self.report.get("fixtures", {}).get("exfat") or {}
            if name == "c_exfat_root" and not (exfat.get("made") and exfat.get("fstype") == "exfat"):
                out[name] = {"status": "skip", "reason": f"no exFAT mount on this runner: {exfat}"}
                if self.lane["claim"]:
                    fails.append(f"{name}: no exFAT mount on a claimed lane: {exfat}")
                continue
            before = self.listeners.counts()
            self.seal(dict(SEAL_V2, **env))
            status, found, f = self.refusal("fxproof", codes, scodes)
            reason = C13_REASON.get(name)
            if reason and "FX_SEAL_PROTECTED" not in found and reason not in (status.get("last_error") or ""):
                f.append(f"refused, but not with the reason: {reason}")
            if self.listeners.counts() != before:
                f.append("a listener saw a connection")
            out[name] = {"env": env, "codes": found, "last_error": status.get("last_error"), "failures": f}
            fails += [f"{name}: {x}" for x in f]
        return {"expected": {k: {"codes": v[1], "adapter": v[2], "reason": C13_REASON.get(k)}
                             for k, v in C13_VARIANTS.items()}, "notes": C13_NOTES,
                "observed": out, "failures": fails}

    def c14_mixed(self, row):
        self.up("mixed", wait=["fxmixed"])
        state = self.iii.container("fxmixed") or {}
        if state.get("state") != "ready":
            raise RuntimeError(f"fxmixed is {state.get('state')}: {state.get('last_error')}")
        label = f"c14-{self.slug}"
        res = self.iii.ok("fxmixed::run", {"label": label}, ns=NS)
        bad = self.iii.ok("fxmixed::denied", ns=NS)
        grades = self.iii.grades(["fxmixed::run"])
        head = f"fxmixed {label}\n".encode()
        written = MIXED / "rw" / "runs" / label / "out.txt"
        host = {"a": sha256_file(MIXED / "exact" / "a.txt"),
                "b_head": hashlib.sha256((MIXED / "exact" / "b.txt").read_bytes()[: len(head)]).hexdigest(),
                "rw": sha256_file(written) if written.exists() else None,
                "ro": tree_manifest(MIXED / "ro")}
        fails = []
        value = lambda key: (res.get(key) or {}).get("value") or {}  # noqa: E731
        for key in ("ro", "rw", "a", "b"):
            if not (res.get(key) or {}).get("ok"):
                fails.append(f"{key} failed in the guest: {res.get(key)}")
        if host["rw"] is None:
            fails.append("the RW folder write is not on the host")
        if value("a").get("sha256") != host["a"]:
            fails.append(f"exact RO file differs from the host: {res.get('a')}")
        if value("b").get("head_sha256") != host["b_head"] or host["b_head"] != hashlib.sha256(head).hexdigest():
            fails.append(f"exact RW file write did not reach the host: {res.get('b')}")
        if value("rw").get("sha256") != host["rw"]:
            fails.append(f"RW folder write did not reach the host: {res.get('rw')}")
        if value("ro").get("sha256") != host["ro"]["sha256"]:
            fails.append(f"mixed RO folder differs from the host: {res.get('ro')}")
        for key in ("write:a", "truncate:b", "append:b", "read:sibling", "create:ro"):
            if (bad.get(key) or {}).get("ok") is not False:
                fails.append(f"{key}: {bad.get(key)}, expected a refusal")
        if sha256_file(MIXED / "exact" / "sibling.txt") != self.report["fixtures"]["mixed_exact"]["sibling.txt"]:
            fails.append("sibling.txt changed on the host")
        if grades.get("fxmixed::run") != "enforced":
            fails.append(f"grade {grades}")
        return {"expected": {"ready": True, "grade": "enforced", "denied": "every fxmixed::denied op fails"},
                "observed": {"run": res, "denied": bad, "host": host, "grade": grades}, "failures": fails}

    def c15_state(self, row):
        if not self.args.state_version:
            raise Gated("no state_version input: no fx-enabled state release is pinned")
        self.up("state", wait=["state"])
        self.ready("state")
        # Ready means the worker connected. state registers its functions only after its
        # configuration calls (state/src/main.rs), so wait for them.
        self.wait_functions(["state::set", "state::get"], 120, "state registered no functions in 120 s")
        def stored():
            return {str(p.relative_to(DATA / "state")): p.stat().st_mtime_ns
                    for p in (DATA / "state").rglob("*") if p.is_file()}
        before = stored()
        put = self.iii.call("state::set", {"scope": "fxproof", "key": "k", "value": 1}, ns=NS)
        got = self.iii.call("state::get", {"scope": "fxproof", "key": "k"}, ns=NS)
        grades = self.iii.grades(["state::set", "state::get"])
        # The file store flushes on its save_interval_ms cadence (default 5000 ms), not on a write.
        # A file that is new or changed after the set, so a file from the start does not count.
        deadline = time.monotonic() + 30
        while True:
            files = sorted(name for name, mtime in stored().items() if before.get(name) != mtime)
            if files or time.monotonic() > deadline:
                break
            time.sleep(1)
        fails = []
        if put["rc"] or got["rc"]:
            fails.append(f"state calls failed: {put['code']} {got['code']}")
        elif got["result"] != 1 or isinstance(got["result"], bool):
            fails.append(f"state::get returned {got['result']}, expected 1")
        if not files:
            fails.append(f"state wrote no file in its RW folder after the set (before: {sorted(before)})")
        # A sealed run counts a function `confirmed` in the package's interface.json as enforced.
        shipped = sorted((HOME / ".iii" / "compose" / "packages").glob(
            f"state-{self.args.state_version}-{self.lane['arch']}-*/interface.json"))
        package = {}
        if len(shipped) != 1:
            fails.append(f"expected one installed interface.json of state {self.args.state_version}: {shipped}")
        else:
            rows = json.loads(shipped[0].read_text()).get("functions") or []
            package = {r.get("id"): r.get("grade") for r in rows if r.get("id") in grades}
            want = {f: {"confirmed": "enforced"}.get(g, g) for f, g in package.items()}
            if grades != want:
                fails.append(f"grades {grades}, expected {want} from the package {package}")
        return {"expected": {"calls": "ok", "get": 1, "grades": "the package's, confirmed counts enforced"},
                "observed": {"set": put["result"], "get": got["result"], "grades": grades,
                             "package_grades": package, "files": files[:20], "files_before": sorted(before)[:20]},
                "failures": fails}

    def c16_config_references(self, row):
        """fxrefs: the operator's reference expands; any other reference refuses the read and then
        the start, with its path and name only."""
        self.up("refs", wait=["fxrefs"])
        state = self.iii.container("fxrefs") or {}
        if state.get("state") != "ready":
            raise RuntimeError(f"fxrefs is {state.get('state')}: {state.get('last_error')}")
        self.wait_functions(["fxproof::config"], 120, "fxrefs registered no functions in 120 s")
        # The engine's HOME is the driver's HOME (Host.env); the others in case that changes.
        values = {OPERATOR_VALUE, str(HOME), os.environ.get("HOME"), pwd.getpwuid(os.getuid()).pw_dir,
                  "/root"} - {None, ""}
        leaks = lambda text: sorted(v for v in values if v in (text or ""))  # noqa: E731
        out, fails = {}, []
        # 1. The operator's reference expands in the sealed get.
        got = self.iii.ok("fxproof::config", ns=NS)
        out["operator"] = got
        if got.get("name") != REFS_CONFIG or not got.get("ok"):
            fails.append(f"the sealed get of the own entry failed: {got}")
        elif got.get("value") != {"operator": OPERATOR_VALUE}:
            fails.append(f"the operator's reference did not expand: {got.get('value')}")
        # 2. A reference that a write after the start adds: the sealed read is refused.
        value = {"operator": "${FXPROOF_OPERATOR_VALUE}", "stored": "${HOME}"}
        res = self.iii.call("configuration::set", {"id": REFS_CONFIG, "value": value, "flush": False})
        out["set"] = {"rc": res["rc"], "code": res["code"]}
        if res["rc"]:
            fails.append(f"configuration::set: {res['text'][-300:]}")
        read = self.iii.ok("fxproof::config", ns=NS)
        out["read_after_set"] = read
        if read.get("ok") or read.get("code") != "FORBIDDEN":
            fails.append(f"the sealed read of an unlisted reference was not refused: {read}")
        elif "stored" not in read.get("message", "") or "${HOME}" not in read.get("message", ""):
            fails.append(f"the read refusal does not name the path and the variable: {read}")
        # 3. The next start with that stored value is refused for good: path and name, no value.
        res = self.restart("fxrefs")
        out["restart"] = {"rc": res["rc"], "code": res["code"]}
        status, found, f = self.refusal("fxrefs", ["FX_SEAL_CONFIG_REFERENCE"])
        last = status.get("last_error") or ""
        out["refusal"] = {"state": status.get("state"), "codes": found, "last_error": last[-800:]}
        fails += f
        if "stored" not in last or "${HOME}" not in last:
            fails.append("the start refusal does not name the path and the variable")
        for label, text in (("read refusal", read.get("message")), ("start refusal", last),
                            ("restart output", res["text"])):
            if leaks(text):
                fails.append(f"the {label} holds a value: {leaks(text)}")
        # The entry holds the reference in memory only: the next phase starts a new engine.
        self.down()
        return {"expected": {"operator": {"operator": OPERATOR_VALUE}, "read": "FORBIDDEN, stored and ${HOME}",
                             "start": "FX_SEAL_CONFIG_REFERENCE, stored and ${HOME}, no value"},
                "observed": out, "failures": fails}

    def cb2_build_cancel(self, row):
        """compose::down of fxslow while compose::build of it runs `sleep 1800` in scripts.install
        (the documented way: compose::cancel or compose::down stops a compose::build)."""
        # The first build must publish an image. fxslow is not sealed, so without KVM (the jail
        # lanes) it does not run: only its builds matter here.
        self.up("slow", wait=["fxslow"])
        image = PROJECT / ".iii" / "build" / "fxslow"
        if not (image / "image.id").exists():
            raise RuntimeError(f"the first build of fxslow published no image: {self.iii.container('fxslow')}")
        published = (image / "image.id").read_text()
        erofs = image / "image.erofs"
        if not erofs.is_file():
            raise RuntimeError(f"the first build of fxslow left no image.erofs: {sorted(p.name for p in image.iterdir())}")
        published_sha = sha256_file(erofs)
        manifest = PROJECT / "fxslow" / "iii.worker.yaml"
        text = manifest.read_text()
        line = re.search(r'^  install: ".*"$', text, re.M)
        if not line:
            raise RuntimeError("fxslow/iii.worker.yaml has no install line")
        manifest.write_text(text.replace(line.group(0), '  install: "sleep 1800"'))
        cgroup = Path("/sys/fs/cgroup") / "system.slice" / f"{self.unit_name}.service"

        def leaves():
            return sorted(p.name for p in cgroup.glob("iii-build-*") if not p.name.startswith("iii-build-probe-"))

        def build_procs():
            return [r for r in self.host_processes()
                    if "__jail-build" in r["argv"] or (r["argv"][:1] == ["sleep"] and r["argv"][1:2] == ["1800"])]

        # Without a stream, compose::build answers `accepted` at once; compose::operation reads
        # the end of the operation.
        operation = f"fxproof-cb2-{os.getpid()}"
        builds_before = len(BUILD_RE.findall(self.logs_text()))
        accepted = self.iii.ok("compose::build", {"file": str(COMPOSE), "worker": "fxslow", "operation_id": operation},
                               ns=NS, timeout_ms=60000)

        def snapshot():
            return self.iii.call("compose::operation", {"operation_id": operation}, ns=NS, timeout_ms=15000)["result"] or {}

        deadline = time.monotonic() + 1200
        running = []
        while time.monotonic() < deadline:
            running = build_procs()
            # The long step in the jail: `sleep` in a user namespace of its own.
            if leaves() and any(r["argv"][:1] == ["sleep"] and not r["userns_init"] for r in running):
                break
            state = snapshot()
            if state.get("status") not in (None, "running"):
                raise RuntimeError(f"compose::build ended before the long step: {state}")
            time.sleep(5)
        else:
            raise RuntimeError(f"the jail build of fxslow did not reach scripts.install: {running} {leaves()}")
        during = {"leaves": leaves(), "processes": running[:6],
                  "build_lines": BUILD_RE.findall(self.logs_text())[builds_before:]}
        began = time.monotonic()
        down = self.iii.call("compose::down", {"file": str(COMPOSE), "container": "fxslow"}, ns=NS, timeout_ms=300000)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and (build_procs() or leaves()):
            time.sleep(2)
        deadline = time.monotonic() + 180
        state = snapshot()
        while time.monotonic() < deadline and state.get("status") in (None, "running"):
            time.sleep(3)
            state = snapshot()
        image_id = (image / "image.id").read_text() if (image / "image.id").exists() else None
        image_sha = sha256_file(erofs) if erofs.is_file() else None
        after = {"seconds": round(time.monotonic() - began, 1), "leaves": leaves(), "processes": build_procs()[:6],
                 "image_files": sorted(p.name for p in image.iterdir()) if image.exists() else [],
                 "build_operation": {"accepted": accepted, "status": state.get("status"),
                                     "results": state.get("results"), "last_event": state.get("last_event")},
                 "fxslow": self.iii.container("fxslow"),
                 "adapter": (self.iii.container("sandbox-libkrun") or {}).get("state")}
        fails = []
        if down["rc"] != 0:
            fails.append(f"compose::down: {down['code']} {down['text'][-300:]}")
        if not during["build_lines"] or any(kind != "jail" for kind, _ in during["build_lines"]):
            fails.append(f"build lines of compose::build {during['build_lines']}, expected a jail build")
        if after["processes"]:
            fails.append(f"build processes survive: {after['processes']}")
        if after["leaves"]:
            fails.append(f"cgroup leaves survive: {after['leaves']}")
        # The first build published an image; the stopped build must leave it as it was.
        if image_id != published or image_sha != published_sha or any(".partial" in n for n in after["image_files"]):
            fails.append(f"the image changed: {published!r} then {image_id!r}, image.erofs {published_sha} "
                         f"then {image_sha}, files {after['image_files']}")
        if state.get("status") != "cancelled":
            fails.append(f"the compose::build operation is {state.get('status')}, expected cancelled")
        if (after["fxslow"] or {}).get("state") == "ready":
            fails.append("fxslow is ready")
        if after["adapter"] != "ready":
            fails.append(f"the adapter is {after['adapter']}")
        self.down()
        return {"expected": {"processes": "none", "cgroup_leaves": "none", "image": "the first build's, unchanged",
                             "build_operation": "cancelled", "adapter": "ready"},
                "observed": {"during": during, "down": {"rc": down["rc"], "result": down["result"], "code": down["code"]},
                             "after": after},
                "failures": fails}


DELEGATE_SH = """#!/bin/bash
# Run Compose in a leaf of this unit's delegated cgroup: the sealed VM, the jail and the jail
# build need a delegated cgroup v2 parent with cpu, memory and pids (sandbox-libkrun README).
# The clear-groups service: the unit runs as root. This script gives the delegated cgroup to the
# runner user, as Delegate= does for a User=, then drops to that user with no supplementary group.
set -euo pipefail
cg=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
mkdir -p "$cg/owner"
echo $$ > "$cg/owner/cgroup.procs"
# Case C1 sets FXPROOF_CONTROLLERS=0: a delegated parent without controllers, so no sealed backend.
if [ "${FXPROOF_CONTROLLERS:-1}" = 1 ]; then
  echo '+cpu +memory +pids' > "$cg/cgroup.subtree_control"
fi
unset FXPROOF_CONTROLLERS
drop=()
if [ -n "${FXPROOF_DROP_UID:-}" ]; then
  owner="$FXPROOF_DROP_UID:$FXPROOF_DROP_GID"
  chown "$owner" "$cg" "$cg/owner"
  for f in $(cat /sys/kernel/cgroup/delegate); do
    for d in "$cg" "$cg/owner"; do
      if [ -e "$d/$f" ]; then chown "$owner" "$d/$f"; fi
    done
  done
  drop=(setpriv --reuid="$FXPROOF_DROP_UID" --regid="$FXPROOF_DROP_GID" --clear-groups
        --inh-caps=-all --ambient-caps=-all --)
  unset FXPROOF_DROP_UID FXPROOF_DROP_GID
fi
# The identity Compose, the engine and the adapter run with, in the unit log.
exec "${drop[@]}" /bin/bash -c 'echo "fxproof: service identity: $(id)"
grep -E "^(Groups|CapInh|CapPrm|CapEff|CapAmb|NoNewPrivs):" /proc/self/status | sed "s/^/fxproof: /"
exec "$@"' fxproof-service "$@"
"""


def guard():
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        sys.exit("fxproof: `run` changes the host (sudo, /srv, /dev/kvm, AppArmor); "
                 "it runs on a disposable GitHub-hosted runner only")
    if os.geteuid() == 0:
        sys.exit("fxproof: run as the runner user, not root (the adapter refuses root)")


def dry_run(args):
    """Check what `run` would do without touching the host: the case plan of the lane and every
    compose file the cases render."""
    rendered = {}
    variants = [("base", {}), ("seal", {}), ("seal", SEAL_V2), ("seal", C9_ENV), ("plain", {}),
                ("mixed", {}), ("slow", {})] + [("seal", dict(SEAL_V2, **v[0])) for v in C13_VARIANTS.values()]
    for phase, overrides in variants:
        text = render(phase, overrides)
        for name in PHASES[phase]:
            block_of(text, name)
        if phase == "seal":
            env_of(text, "fxproof")
        rendered[f"{phase} {json.dumps(overrides, sort_keys=True)}"] = sha256_text(text)
    if args.state_version:
        render("state", {}, args.state_version)
    main = (PROJECT_SRC / "fxproof" / "main.py").read_text()
    if "PROOF_REVISION = 1 " not in main:
        raise SystemExit("dry run: fxproof/main.py has no `PROOF_REVISION = 1 ` for case C11")
    proof = Proof(args)
    proof.run()
    plan = {c["id"]: c["status"] if c["status"] != "skip" else "runs" for c in proof.report["cases"]}
    print(json.dumps({"lane": args.lane, "lane_spec": LANES[args.lane], "cases": plan,
                      "rendered": len(rendered)}, indent=2))
    return 0


def summary(path):
    report = json.loads(Path(path).read_text())
    lines = [f"### {report['lane']} (claim: {'yes' if report.get('claim') else 'no, extra evidence'})", "",
             f"Boundary expected `{report.get('expected_boundary')}`, observed `{report.get('observed_boundary')}`. "
             f"Kernel `{(report.get('platform') or {}).get('kernel')}`, image "
             f"`{((report.get('platform') or {}).get('image') or {}).get('ImageVersion')}`.", "",
             "| case | status | seconds | note |", "|---|---|---|---|"]
    for case in report.get("cases", []):
        note = case.get("reason") or case.get("error") or "; ".join(case.get("failures") or [])
        note = note.replace("|", "/").replace("\n", " ")[:300]
        lines.append(f"| {case['id']} {case['title']} | {case['status']} | {case['seconds']} | {note} |")
    log = report.get("adapter_log") or {}
    expected = sum(1 for row in log.get("jail_unavailable") or [] if row.get("expected"))
    if expected:
        lines += ["", f"Adapter log: {expected} expected jail check failure(s) before the root step."]
    for line in log.get("failures") or []:
        lines.append(f"- **adapter log failure:** {line.replace(chr(10), ' ')[:300]}")
    print("\n".join(lines))
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="cmd", required=True)
    p_plan = sub.add_parser("plan")
    p_plan.add_argument("--lane", choices=sorted(LANES))
    p_render = sub.add_parser("render")
    p_render.add_argument("--phase", choices=sorted(PHASES), required=True)
    p_render.add_argument("--out", required=True)
    p_render.add_argument("--set", action="append", default=[], metavar="KEY=VALUE")
    p_render.add_argument("--state-version")
    p_run = sub.add_parser("run")
    p_run.add_argument("--lane", choices=sorted(LANES), required=True)
    p_run.add_argument("--build", required=True, help="the out-dir of build.sh")
    p_run.add_argument("--report", required=True)
    p_run.add_argument("--state-version")
    p_run.add_argument("--only", type=lambda s: set(s.split(",")), help="comma-separated case ids")
    p_run.add_argument("--dry-run", action="store_true", help="check the plan and the rendered files only")
    p_summary = sub.add_parser("summary")
    p_summary.add_argument("report")
    args = parser.parse_args()

    if args.cmd == "plan":
        for name in [args.lane] if args.lane else sorted(LANES):
            print(f"{name}: {json.dumps(LANES[name])}")
            for cid, title, _, lanes, _ in CASES:
                where = "runs" if not lanes or name in lanes else "gated"
                print(f"  {cid:4} {where:5} {title}")
        return 0
    if args.cmd == "render":
        out = Path(args.out)
        if out.resolve() == PROJECT_SRC.resolve():
            sys.exit("render: --out must not be the source project")
        overrides = dict(kv.split("=", 1) for kv in args.set)
        text = render(args.phase, overrides, args.state_version)
        out.mkdir(parents=True, exist_ok=True)
        (out / "worker-compose.yaml").write_text(text)
        print(text, end="")
        return 0
    if args.cmd == "summary":
        return summary(args.report)
    if args.dry_run:
        return dry_run(args)
    guard()
    return Proof(args).run()


if __name__ == "__main__":
    sys.exit(main())
