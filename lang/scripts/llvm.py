"""LLVM and its linker as one library for iiic, `libiiillvm.a`: llvm.py <linux-x64|linux-arm64|macos-arm64|macos-x64> <out folder>
The parts come from conda-forge, by name and hash. `III_ZIG` is a zig, which compiles `shim.cc` for any of them."""
import atexit, glob, hashlib, io, os, re, shutil, subprocess, sys, tarfile, tempfile, zipfile
import zstandard

PARTS = {  # channel folder, file, sha256
    "linux-x64": [
        ("linux-64", "llvmdev-23.1.7-hff5219a_0.conda", "9d73f772f48111764a667ece6473a037d832ca8fb1725cd3894354a974c1966b"),
        ("linux-64", "lld-23.1.7-h196c081_0.conda", "840a7e61c44fab96f2ee93a1b9229738b1813acda0db1af232abf899293194da"),
        ("linux-64", "zstd-static-1.6.0-hed384d6_0.conda", "63ff8a3395fe6838a5251a56f5360f6a5696530312dc4197351e6277b0b1862d"),
        ("noarch", "libstdcxx-devel_linux-64-15.3.0-h7bb4068_10.conda", "63df902c730723e6bc2e8ac9ee04a53fb770fa654a5f93dc2eb04fb47c507b74"),
    ],
    "linux-arm64": [
        ("linux-aarch64", "llvmdev-23.1.7-h4911939_0.conda", "ad7498ceee9d9c84b1d2463e01ce00c3233c06436bd8dd60fc6e63ba3f7dd407"),
        ("linux-aarch64", "lld-23.1.7-hd2f86d1_0.conda", "5e3826614f3bd6f4a44be0cd0dc8f903a26ee96a361b27873369283cac2478d8"),
        ("linux-aarch64", "zstd-static-1.6.0-h17946f0_0.conda", "05c037b986cbd487e85ef7c2900290ceefc4d6dd8e95c739399c02724b15979c"),
        ("noarch", "libstdcxx-devel_linux-aarch64-15.3.0-h9a69876_10.conda", "b30b3b19d7494f50997caf5857101b400f493a6abc6c580c2ea6c6ae51d62574"),
    ],
    "macos-arm64": [
        ("osx-arm64", "llvmdev-23.1.7-hdfa3884_0.conda", "c1f3ec53b112053cee77500fea39b4db09495cdcdebe0ed3f5a415f8f4429c16"),
        ("osx-arm64", "lld-23.1.7-hbf1f625_0.conda", "e1aac58ddd7a78ed0a9871fdcb87791e7156fe4a63c80028fe4425986431d305"),
        ("osx-arm64", "zstd-static-1.6.0-h157a9e7_0.conda", "74f4c1d583fdb5070fcf0d6160742e0bbbddd20906b0270aa53ef5b2255be657"),
    ],
    "macos-x64": [
        ("osx-64", "llvmdev-23.1.7-h58952bc_0.conda", "67f5cdded6cf5704bcfd1ced27f6a0bc6eece78fc16d070b3c00faed70ddbf6e"),
        ("osx-64", "lld-23.1.7-hbb7b7b4_0.conda", "27bfea655adf8bcab2a3d6a616ffd5092021908894163b98197f7a359ebe9776"),
        ("osx-64", "zstd-static-1.6.0-hbb7e24b_0.conda", "076ae65a64738c75d950e7c44f6e515e710918db1c489432aa4e8b1fde2fce54"),
    ],
}
target, out = sys.argv[1], os.path.abspath(sys.argv[2])
os.makedirs(out, exist_ok=True)
here, work = os.path.dirname(os.path.abspath(__file__)), tempfile.mkdtemp(dir=os.path.dirname(out))
atexit.register(shutil.rmtree, work, True)
for channel, name, want in PARTS[target]:
    b = subprocess.run(["curl", "-sfL", f"https://conda.anaconda.org/conda-forge/{channel}/{name}"], stdout=subprocess.PIPE, check=True).stdout
    if hashlib.sha256(b).hexdigest() != want: sys.exit(f"{name} is not what it was")
    z = zipfile.ZipFile(io.BytesIO(b))
    pkg = next(n for n in z.namelist() if n.startswith("pkg-"))
    with tarfile.open(fileobj=zstandard.ZstdDecompressor().stream_reader(io.BytesIO(z.read(pkg))), mode="r|") as t:
        for m in t:
            if m.isfile() and m.name.endswith(".a"): to = os.path.join(work, "lib", os.path.basename(m.name))
            elif m.isfile() and m.name.startswith(("include/llvm", "include/lld")): to = os.path.join(work, m.name)
            elif m.isfile() and (h := re.search(r"/include/c\+\+/(.*)", m.name)): to = os.path.join(work, "c++", h[1])
            else: continue
            os.makedirs(os.path.dirname(to), exist_ok=True)
            with open(to, "wb") as f: shutil.copyfileobj(t.extractfile(m), f)

libs = sorted(glob.glob(work + "/lib/*.a"))
names = [os.path.basename(l)[3:-2] for l in libs]
others = [m[1] for n in names if (m := re.fullmatch(r"LLVM(.+)CodeGen", n)) and m[1] not in ("X86", "AArch64")]
# Of the other processors, and the tools, nothing is needed.
skip = re.compile(r"LLVM(%s)(CodeGen|Desc|Info|Utils|AsmParser|AsmPrinter|Disassembler|TargetMCA)|LLVM(Exegesis|TableGen|MCA).*|LLVM(X86|AArch64)Disassembler|.*MCA|lld(COFF|MinGW|Wasm)|stdc\+\+(exp|fs|_libbacktrace)|supc\+\+|LTO|Remarks.*Dynamic" % "|".join(others))
keep = [l for l, n in zip(libs, names) if not skip.fullmatch(n)]
zig = os.environ.get("III_ZIG", "zig")
triple = {"linux-x64": "x86_64-linux-gnu.2.28", "linux-arm64": "aarch64-linux-gnu.2.28", "macos-arm64": "aarch64-macos.12.0", "macos-x64": "x86_64-macos.12.0"}[target]
if target.startswith("linux"):
    # LLVM for Linux was made with the C++ library of gcc, whose headers came with it.
    cpu, lib = triple.split("-")[0], os.path.dirname(os.path.realpath(zig)) + "/lib/"
    c = [f"{lib}libc/include/{d}" for d in (f"{cpu.replace('_64', '')}-linux-gnu", "generic-glibc", f"{cpu.replace('_64', '')}-linux-any", "any-linux-any")]
    how = ["clang", "--no-default-config", "-x", "c++", f"--target={cpu}-unknown-linux-gnu", "-nostdinc", "-D__GLIBC_MINOR__=32"]
    how += [f"-isystem{d}" for d in [work + "/c++", *(os.path.dirname(os.path.dirname(f)) for f in glob.glob(work + "/c++/*/bits/c++config.h")), lib + "include", *c]]
else: how = ["c++", "-target", triple, "-fno-sanitize=all"]
subprocess.run([zig, *how, "-std=c++17", "-O2", "-fPIC", "-fno-rtti", "-fno-exceptions", "-DIII_OTHERS=" + " ".join(f"NO({o})" for o in others), "-I" + work + "/include", "-c", here + "/shim.cc", "-o", work + "/shim.o"], check=True)
os.makedirs(out, exist_ok=True)
to = out + "/libiiillvm.a"
if os.path.exists(to): os.remove(to)
script = f"CREATE {to}\nADDMOD {work}/shim.o\n" + "".join(f"ADDLIB {l}\n" for l in keep) + "SAVE\nEND\n"
subprocess.run([zig, "ar", "-M"], input=script.encode(), check=True)
print(f"{to}: {os.path.getsize(to) >> 20} MB")
