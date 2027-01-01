//! What is in iiic beside its own code: LLVM and its linker, as the one library that `scripts/llvm.py` makes, and for
//! each machine what every program is put together with: the runtime, and the names in the C library. That takes
//! `III_LLVM` and `III_TOOLCHAIN` (`scripts/toolchain.sh`); without them this iiic checks programs and makes none.
#[path = "src/tools.rs"]
#[allow(dead_code)]
mod tools;
use std::hash::{Hash, Hasher};
use std::{env, path::Path};
use tools::Target;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(llvm)");
    for e in ["III_LLVM", "III_TOOLCHAIN"] { println!("cargo:rerun-if-env-changed={e}") }
    for f in ["rt", "src/tools.rs", "src/low"] { println!("cargo:rerun-if-changed={f}") }
    // Another iiic can make another program of the same text.
    let mut made = std::hash::DefaultHasher::new();
    let mut low: Vec<_> = std::fs::read_dir("src/low").unwrap().map(|f| f.unwrap().path()).collect();
    low.sort();
    for f in low.iter().map(|f| f.as_path()).chain(["rt/rt.h", "rt/rt.c", "rt/zones.h", "rt/hold.h", "rt/flags"].map(Path::new)) { std::fs::read(f).unwrap().hash(&mut made) }
    println!("cargo:rustc-env=III_MADE={:016x}", made.finish());
    let (Ok(llvm), Ok(own)) = (env::var("III_LLVM"), env::var("III_TOOLCHAIN")) else { return };
    let linux = env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux";
    println!("cargo:rerun-if-changed={llvm}/libiiillvm.a");
    println!("cargo:rustc-cfg=llvm");
    println!("cargo:rustc-link-search=native={llvm}");
    println!("cargo:rustc-link-lib=static:-bundle=iiillvm");
    println!("cargo:rustc-link-lib={}", if linux { "m" } else { "c++" });
    // At an address that is known, it starts twice as fast: LLVM has 84,000 pointers that would be set each time.
    if linux { println!("cargo:rustc-link-arg-bins=-no-pie") }
    let out = env::var("OUT_DIR").unwrap();
    std::thread::scope(|s| for name in ["linux-x64", "linux-arm64", "macos-arm64", "macos-x64"] { let (own, out) = (Path::new(&own), &out); s.spawn(move || kit(name, own, out)); });
}
/// One file with all of it: `src/low/mod.rs` writes the parts out again.
fn kit(name: &str, own: &Path, out: &str) {
    let t = Target { name: name.into(), cross: false };
    let to = format!("{out}/rt-{name}.o");
    let mut c = compiler(own, &t);
    c.args(include_str!("rt/flags").split_whitespace()).args(["-ffp-contract=on", "-c", "-o", &to, "rt/rt.c"]);
    assert!(c.status().is_ok_and(|s| s.success()), "{c:?}");
    let read = |p: &Path| std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let mut all = vec![("rt.o", read(Path::new(&to)))];
    if t.mac() { all.push(("libSystem.tbd", read(&own.join("zig/lib/libc/darwin/libSystem.tbd")))) }
    else { for l in tools::LIBS.iter().chain(&["Scrt1.o", "libcompiler_rt.a"]) { all.push((l, read(&own.join(name).join(l)))) } }
    let mut b = vec![];
    for (n, t) in &all { b.extend(format!("{n} {}\n", t.len()).bytes()); b.extend(t); }
    let mut h = std::hash::DefaultHasher::new();
    (&b, env!("CARGO_PKG_VERSION")).hash(&mut h);
    b.splice(0..0, format!("kit {:016x}\n", h.finish()).into_bytes());
    std::fs::write(format!("{out}/{name}.kit"), b).unwrap();
}
/// To compile C for the target, with what `scripts/toolchain.sh` makes: only for the runtime.
fn compiler(d: &Path, t: &Target) -> std::process::Command {
    let mut c = std::process::Command::new(d.join("zig/zig"));
    let (cpu, all) = (t.cpu(), d.join("zig/lib/libc/include"));
    c.env("ZIG_GLOBAL_CACHE_DIR", tools::cache().join("link")).env("ZIG_LOCAL_CACHE_DIR", tools::cache().join("link"));
    c.args(["clang", "--no-default-config", "-nostdinc", "-fPIE"]).arg(format!("--target={}", t.triple())).arg("-isystem").arg(d.join("zig/lib/include"));
    let headers: &[&str] = if t.mac() { &["any-darwin-any"] } else if t.arm() { &["aarch64-linux-gnu", "generic-glibc", "aarch64-linux-any", "any-linux-any"] } else { &["x86-linux-gnu", "generic-glibc", "x86-linux-any", "any-linux-any"] };
    for i in headers { c.arg("-isystem").arg(all.join(i)); }
    if !t.mac() { c.arg("-D__GLIBC_MINOR__=28"); }
    c.arg(format!("{}={cpu}", if t.mac() && t.arm() { "-mcpu" } else { "-march" }));
    c
}
