"""Writes src/notices.txt, which `iiic licenses` prints: whose code is in `iiic` and in the programs that it makes, and the license of each.
Needs the crates of Cargo.lock on this machine, and the network for what `llvm.py` takes from conda-forge. Run it when one of the two changes."""
import glob, io, json, os, re, subprocess, tarfile, zipfile
import zstandard

here = os.path.dirname(os.path.abspath(__file__))
run = lambda *c: subprocess.run(c, cwd=here + "/..", stdout=subprocess.PIPE, check=True).stdout.decode()
said = {}  # text of a license -> who has it
def add(text, who):
    text = "\n".join(l.rstrip() for l in text.replace("\r", "").strip("\n\f").split("\n"))
    said.setdefault(re.sub(r"\s+", " ", text), (text, []))[1].append(who)

used = {tuple(l.split()[:2]) for l in run("cargo", "tree", "-e", "normal", "--target", "all", "--prefix", "none").splitlines() if l}
apache, lost = None, []
for p in json.loads(run("cargo", "metadata", "--format-version", "1"))["packages"]:
    if (p["name"], "v" + p["version"]) not in used or p["name"] == "iiic": continue
    files = [f for f in glob.glob(os.path.dirname(p["manifest_path"]) + "/*") if re.match(r"(?i)(un)?licen[sc]e|copying|notice", os.path.basename(f)) and os.path.isfile(f)]
    # Where there is a choice, MIT: it is the shorter one.
    if (mit := [f for f in files if f.endswith("-MIT")]): files = mit + [f for f in files if re.search(r"UNICODE|NOTICE", f)]
    who = f"{p['name']} {p['version']} ({p['license']})"
    for f in files: add(open(f).read(), who)
    if p["name"] == "cranelift-codegen": apache = open(files[0]).read()
    if not files: lost.append((p["license"], who))
for license, who in lost:
    if license != "Apache-2.0 WITH LLVM-exception": raise SystemExit(f"{who} brings no license")
    add(apache, who)

parts = re.search(r'"linux-x64": \[(.*?)\],', open(here + "/llvm.py").read(), re.S)[1]
for channel, name in re.findall(r'\("([^"]+)", "([^"]+)"', parts):
    b = subprocess.run(["curl", "-sfL", f"https://conda.anaconda.org/conda-forge/{channel}/{name}"], stdout=subprocess.PIPE, check=True).stdout
    z = zipfile.ZipFile(io.BytesIO(b))
    info = next(n for n in z.namelist() if n.startswith("info-"))
    what = {"llvmdev": "LLVM", "lld": "LLD, the linker of LLVM", "zstd-static": "Zstandard", "libstdcxx-devel_linux-64": "the C++ library of GCC (GPL-3.0 with the GCC Runtime Library Exception; only in iiic for Linux)"}
    package, version, _ = name.rsplit("-", 2)
    found = 0
    if package.startswith("libstdcxx"):  # the package has none of them in it
        for f in ("COPYING.RUNTIME", "COPYING3"):
            at = f"https://raw.githubusercontent.com/gcc-mirror/gcc/releases/gcc-{version}/{f}"
            add(subprocess.run(["curl", "-sfL", at], stdout=subprocess.PIPE, check=True).stdout.decode(), f"{what[package]} {version}")
            found += 1
    with tarfile.open(fileobj=zstandard.ZstdDecompressor().stream_reader(io.BytesIO(z.read(info))), mode="r|") as t:
        for m in t:
            if m.isfile() and "/licenses/" in "/" + m.name:
                found += 1
                add(t.extractfile(m).read().decode(), f"{what[package]} {version}")
    if not found: raise SystemExit(f"{name} brings no license")

out = ["""The iii language is under the Apache License 2.0. This is the code of others in it.

In `iiic`: the Rust crates below, LLVM and its linker, Zstandard and, for Linux, the C++ library of GCC.

In each program that it makes, next to the runtime of iii: the start code and the part of glibc that is
never shared (crt1.o, libc_nonshared.a), which glibc lets anyone link into any program, and the
compiler_rt of Zig (MIT, Copyright (c) Zig contributors). The rules of the time zones are from the tz
database, which is in the public domain."""]
for text, who in sorted(said.values(), key=lambda x: sorted(x[1])[0].lower()):
    out.append("=" * 100 + "\n" + "\n".join(sorted(set(who), key=str.lower)) + "\n" + "-" * 100 + "\n" + text)
open(here + "/../src/notices.txt", "w").write("\n\n".join(out) + "\n")
print(len(said), "licenses")
