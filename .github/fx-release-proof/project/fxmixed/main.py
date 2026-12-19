"""fxmixed: one sealed run with a RO folder, a RW folder, an exact RO file and an exact RW file.

`fxmixed::run` has a case, so fx::check grades it `confirmed`. `fxmixed::denied` has no case and
no effect type, so the check cannot read what it does: an ERROR, and `unknown`. It tries what the
seal must refuse on the same mounts.
"""

import hashlib
import os
import re
import stat

from iii import register_worker
from iii.fx import Env, File, Folder, Read, Write, fx


class RoTree(Folder):
    path = Env("FXMIXED_RO_DIR")


class RwTree(Folder):
    path = Env("FXMIXED_RW_DIR")


class FileA(File):
    path = Env("FXMIXED_FILE_A")


class FileB(File):
    path = Env("FXMIXED_FILE_B")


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
    return {"path": path, "sha256": hashlib.sha256(text.encode()).hexdigest()}


def read_file(path):
    with open(path, "rb") as handle:
        return {"sha256": hashlib.sha256(handle.read()).hexdigest()}


def patch_file(path, label):
    # A RW exact file takes positional reads and writes only: no O_TRUNC, O_APPEND or truncate.
    data = f"fxmixed {label}\n".encode()
    fd = os.open(path, os.O_RDWR)
    try:
        os.pwrite(fd, data, 0)
        return {"wrote": len(data), "head_sha256": hashlib.sha256(os.pread(fd, len(data), 0)).hexdigest()}
    finally:
        os.close(fd)


def clean(label):
    return re.sub(r"[^a-z0-9-]", "-", str(label).lower())[:40] or "run"


def run(payload):
    label = clean(payload.get("label", "run"))
    tree = fx[Read[RoTree]](attempt(lambda: tree_digest(os.environ["FXMIXED_RO_DIR"])))
    wrote = fx[Write[RwTree]](attempt(lambda: write_text(os.environ["FXMIXED_RW_DIR"], label, f"fxmixed {label}\n")))
    a = fx[Read[FileA]](attempt(lambda: read_file(os.environ["FXMIXED_FILE_A"])))
    b = fx[Write[FileB]](attempt(lambda: patch_file(os.environ["FXMIXED_FILE_B"], label)))
    return {"ro": tree, "rw": wrote, "a": a, "b": b}


# ---- no case below this line ---------------------------------------------------------------


def denied(payload):
    a = os.environ["FXMIXED_FILE_A"]
    b = os.environ["FXMIXED_FILE_B"]
    sibling = os.path.join(os.path.dirname(a), "sibling.txt")

    def write_a():
        fd = os.open(a, os.O_WRONLY)
        os.close(fd)

    def truncate_b():
        fd = os.open(b, os.O_WRONLY | os.O_TRUNC)
        os.close(fd)

    def append_b():
        fd = os.open(b, os.O_WRONLY | os.O_APPEND)
        os.close(fd)

    def sibling_read():
        with open(sibling, "rb") as handle:
            return len(handle.read(16))

    def ro_create():
        with open(os.path.join(os.environ["FXMIXED_RO_DIR"], "new.txt"), "w") as handle:
            handle.write("x")

    return {
        "write:a": attempt(write_a),
        "truncate:b": attempt(truncate_b),
        "append:b": attempt(append_b),
        "read:sibling": attempt(sibling_read),
        "create:ro": attempt(ro_create),
    }


worker.register_function("fxmixed::run", run)
worker.register_function("fxmixed::denied", denied)
