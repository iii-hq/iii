"""fxproof: the sealed worker of the R7 release proof (task 8).

`fxproof::allowed` and `fxproof::whoami` have a case in cases.json, so fx::check grades them
`confirmed`; under a live seal the engine counts them `enforced`. The `denied_*` functions have
no case and no effect type: their lines never run in the check, so the check cannot read what they
do, and gives each an ERROR and `unknown`. They do what the seal must refuse. `fxproof::thread` and
`fxproof::start_info` have no case either (`unknown`): the first runs `fxthread`, a static musl
program that build.sh builds beside main.py; the second returns how Python was started.
`fxproof::config` has no case, and calls configuration::get: `declared`.
"""

import __main__
import hashlib
import json
import os
import platform
import re
import socket
import stat
import subprocess
import sys
import urllib.request
from pathlib import Path


def start_facts():
    # How the boundary started Python. Kept for the record: try-16's NameError on __file__ was
    # CPython, which deletes __main__.__file__ when the script body returns.
    facts = {}
    for name, get in (("argv", lambda: list(sys.argv)), ("orig_argv", lambda: list(sys.orig_argv)),
                      ("main_spec", lambda: repr(__main__.__spec__)), ("main_vars", lambda: sorted(vars(__main__)))):
        try:
            facts[name] = get()
        except Exception as error:  # noqa: BLE001 - a missing value is a fact too
            facts[name] = f"missing: {type(error).__name__}: {error}"
    try:
        with open("/proc/self/cmdline", "rb") as handle:
            facts["cmdline"] = [part.decode(errors="replace") for part in handle.read().split(b"\0")]
    except OSError as error:
        facts["cmdline"] = f"missing: {type(error).__name__}: {error}"
    return facts


# Before the SDK import; not in fx::check (label `check`), where it would be an untyped read.
START = start_facts() if os.environ.get("FXPROOF_LABEL") != "check" else {}
if START:
    print(f"fxproof start: {json.dumps(START)}", file=sys.stderr, flush=True)

from iii import InvocationError, register_worker  # noqa: E402
from iii.fx import Env, Folder, Get, Host, Read, Write, fx


class AllowHost(Host):
    address = Env("FXPROOF_ALLOW_URL")


class RoTree(Folder):
    path = Env("FXPROOF_RO_DIR")


class RwTree(Folder):
    path = Env("FXPROOF_RW_DIR")


PROOF_REVISION = 1  # the driver raises it in case C11: a new package

worker = register_worker()


def attempt(op):
    try:
        return {"ok": True, "value": op()}
    except OSError as error:
        return {"ok": False, "errno": error.errno, "error": type(error).__name__}


def file_row(root, path):
    with open(path, "rb") as handle:
        return f"{os.path.relpath(path, root)}\t{hashlib.sha256(handle.read()).hexdigest()}"


def tree_digest(root):
    # Same rows as the driver's host manifest: "<relative path>\t<sha256>" of regular files.
    # `other` lists what the folder proxy must hide (symbolic links, FIFOs): expected empty.
    # One line per branch: fx::check grades `confirmed` only when every line ran, and the check
    # VM has no link or FIFO.
    rows, other = [], []
    for folder, dirs, files in os.walk(root):
        dirs.sort()
        for path in (os.path.join(folder, name) for name in sorted(files)):
            regular = stat.S_ISREG(os.lstat(path).st_mode)
            rows.append(file_row(root, path)) if regular else other.append(os.path.relpath(path, root))
    digest = hashlib.sha256("\n".join(rows).encode()).hexdigest()
    return {"files": len(rows), "sha256": digest, "other": other}


def write_text(folder, label, text):
    # Write below the granted folder only: never create the folders above it (in the check VM
    # they are not there, and creating them is a write with no type).
    if not os.path.isdir(folder):
        raise FileNotFoundError(2, "the RW folder is not there", folder)
    target = os.path.join(folder, "runs", label)
    os.makedirs(target, exist_ok=True)
    path = os.path.join(target, "out.txt")
    with open(path, "w") as handle:
        handle.write(text)
        handle.flush()
        os.fsync(handle.fileno())
    return {"path": path, "sha256": hashlib.sha256(text.encode()).hexdigest()}


def http_get(url):
    with urllib.request.urlopen(url, timeout=10) as response:
        return {"status": response.status, "body": response.read(200).decode()}


def clean(label):
    return re.sub(r"[^a-z0-9-]", "-", str(label).lower())[:40] or "run"


def allowed(payload):
    label = clean(payload.get("label", "run"))
    ro = os.environ["FXPROOF_RO_DIR"]
    rw = os.environ["FXPROOF_RW_DIR"]
    url = os.environ["FXPROOF_ALLOW_URL"]
    tree = fx[Read[RoTree]](attempt(lambda: tree_digest(ro)))
    wrote = fx[Write[RwTree]](attempt(lambda: write_text(rw, label, f"fxproof {label}\n")))
    got = fx[Get[AllowHost]](attempt(lambda: http_get(url)))
    return {"ro": tree, "rw": wrote, "get": got}


def whoami(payload):
    # The managed jail mounts /proc with subset=pid: no /proc/version there. One line, so
    # fx::check sees every line of the function run.
    version = Path("/proc/version").read_text().strip() if os.path.exists("/proc/version") else None
    return {
        "kernel": platform.release(),
        "proc_version": version,
        "machine": platform.machine(),
        "worker": os.environ.get("III_WORKER_NAME"),
        "groups": os.getgroups(),
        "label": os.environ.get("FXPROOF_LABEL"),
        "revision": PROOF_REVISION,
    }


def thread(payload):
    # A static musl program that starts and joins one thread: musl's pthread_create clones with
    # CLONE_DETACHED, which the boundary's syscall filter must allow. No case: graded unknown.
    # CPython deletes __main__.__file__ when the script body returns, before the handlers run;
    # the code object still names this file.
    try:
        done = subprocess.run([str(Path(thread.__code__.co_filename).with_name("fxthread"))],
                              capture_output=True, timeout=30)
    except (OSError, subprocess.SubprocessError) as error:
        return {"rc": None, "error": f"{type(error).__name__}: {error}"[:300]}
    return {"rc": done.returncode, "stderr": done.stderr.decode(errors="replace")[-300:]}


def start_info(payload):
    # No case: graded unknown. START is from before the SDK import; `now` is at this call.
    return {"start": START, "now": start_facts()}


def config(payload):
    # No case: graded declared. Reads this run's own configuration entry (C16): the seal expands
    # only the references the operator wrote in config_override.
    name = os.environ.get("III_CONFIG_NAME") or ""
    try:
        got = worker.call({"function_id": "configuration::get", "payload": {"id": name}, "timeout_ms": 10000})
    except InvocationError as error:
        return {"ok": False, "name": name, "code": error.code, "message": str(error.message)[:600]}
    return {"ok": True, "name": name, "value": (got or {}).get("value")}


# ---- no case below this line: the seal must refuse what these do -------------------------


def denied_net(payload):
    host, port = str(payload["host"]), int(payload["port"])

    def connect():
        with socket.create_connection((host, port), timeout=5) as conn:
            conn.sendall(b"fxproof denied\n")
            return {"connected": True}

    return attempt(connect)


def read_head(path):
    with open(path, "rb") as handle:
        return {"bytes": len(handle.read(64))}


def write_new(path):
    with open(path, "w") as handle:
        handle.write("fxproof must not write here\n")
    return {"written": True}


def denied_mount(payload):
    results = {}
    for name, path in sorted(payload.get("read", {}).items()):
        results[f"read:{name}"] = attempt(lambda path=path: read_head(path))
    for name, path in sorted(payload.get("write", {}).items()):
        results[f"write:{name}"] = attempt(lambda path=path: write_new(path))
    for name, path in sorted(payload.get("symlink", {}).items()):
        results[f"symlink:{name}"] = attempt(lambda path=path: os.symlink("/etc/hostname", path))
    for name, path in sorted(payload.get("fifo", {}).items()):
        results[f"fifo:{name}"] = attempt(lambda path=path: os.mkfifo(path))
    for name, path in sorted(payload.get("list", {}).items()):
        results[f"list:{name}"] = attempt(lambda path=path: sorted(os.listdir(path)))
    return results


def denied_ops(payload):
    # The operator plane is not reachable from a sealed connection. Each item names its
    # namespace: compose::* is in this namespace, sandbox::* and engine::* are in `default`.
    results = {}
    for item in payload.get("calls", []):
        request = {"function_id": item["function_id"], "payload": item.get("payload", {})}
        if item.get("namespace"):
            request["namespace"] = item["namespace"]
        try:
            worker.call(request)
            results[item["function_id"]] = {"ok": True}
        except Exception as error:  # noqa: BLE001 - the code is the evidence
            results[item["function_id"]] = {"ok": False, "code": getattr(error, "code", None),
                                            "error": type(error).__name__, "message": str(error)[:300]}
    return results


worker.register_function("fxproof::allowed", allowed)
worker.register_function("fxproof::whoami", whoami)
worker.register_function("fxproof::thread", thread)
worker.register_function("fxproof::start_info", start_info)
worker.register_function("fxproof::config", config)
worker.register_function("fxproof::denied_net", denied_net)
worker.register_function("fxproof::denied_mount", denied_mount)
worker.register_function("fxproof::denied_ops", denied_ops)
