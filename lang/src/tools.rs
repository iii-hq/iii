//! The C compiler and the linker. What comes with iiic, in the folder `toolchain` beside it, needs nothing of the
//! machine and makes programs for the others too. Without it, or when `CC` names one, it is the clang of the machine.
use std::path::{Path, PathBuf};
use std::process::Command;

/// `linux-x64`, `linux-arm64`, `macos-arm64` or `macos-x64`: this machine, or what `--target` or `III_TARGET` says.
pub struct Target { pub name: String, pub cross: bool }
impl Target {
    pub fn now() -> Result<Target, String> {
        let here = format!("{}-{}", std::env::consts::OS, if std::env::consts::ARCH == "aarch64" { "arm64" } else { "x64" });
        let name = match (std::env::var("III_TARGET"), std::env::var("III_BUILD_TARGET")) {
            (Ok(t), _) => t,
            // A triple, from `iii build`.
            (_, Ok(t)) => match (t.contains("-linux-"), t.contains("-darwin"), t.split('-').next()) {
                (true, _, Some("x86_64")) => "linux-x64".into(),
                (true, _, Some("aarch64")) => "linux-arm64".into(),
                (_, true, Some("aarch64")) => "macos-arm64".into(),
                (_, true, Some("x86_64")) => "macos-x64".into(),
                _ => return Err(format!("iii makes no program for {t}\n  fix: use Linux or macOS on x86_64 or aarch64")),
            },
            _ => here.clone(),
        };
        if !["linux-x64", "linux-arm64", "macos-arm64", "macos-x64"].contains(&&*name) { return Err(format!("there is no target `{name}`\n  fix: use linux-x64, linux-arm64, macos-arm64 or macos-x64")) }
        Ok(Target { cross: name != here, name })
    }
    pub fn mac(&self) -> bool { self.name.starts_with("macos") }
    fn arm(&self) -> bool { self.name.ends_with("arm64") }
    pub fn cpu(&self) -> String {
        std::env::var("III_CPU").unwrap_or(match &*self.name { "macos-arm64" => "apple-m1", _ if self.arm() => "armv8-a", _ => "x86-64-v2" }.into())
    }
}

pub enum Tools { Own(PathBuf), Clang(String) }
impl Tools {
    pub fn find() -> Tools {
        if let Ok(cc) = std::env::var("CC") { return Tools::Clang(cc) }
        let beside = || {
            let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
            let dir = exe.parent()?;
            [dir.join("toolchain"), dir.parent()?.join("toolchain")].into_iter().find(|d| d.join("zig/zig").exists())
        };
        match std::env::var_os("III_TOOLCHAIN").map(PathBuf::from).or_else(beside) {
            Some(d) => Tools::Own(d),
            None => Tools::Clang("clang".into()),
        }
    }
    /// What tells one from another, in the key of what it makes.
    pub fn name(&self) -> String {
        match self { Tools::Own(_) => "own 1".into(), Tools::Clang(c) => c.clone() }
    }
    fn zig(d: &Path) -> Command {
        let mut c = Command::new(d.join("zig/zig"));
        let cache = cache();
        c.env("ZIG_GLOBAL_CACHE_DIR", cache.join("link")).env("ZIG_LOCAL_CACHE_DIR", cache.join("link"));
        c
    }
    /// To compile C for the target.
    pub fn compiler(&self, t: &Target) -> Command {
        let cpu = t.cpu();
        match self {
            Tools::Own(d) => {
                let mut c = Self::zig(d);
                let all = d.join("zig/lib/libc/include");
                c.args(["clang", "--no-default-config", "-nostdinc", "-fPIE"]).arg(format!("--target={}", match &*t.name { "macos-arm64" => "arm64-apple-macos12", "macos-x64" => "x86_64-apple-macos12", "linux-arm64" => "aarch64-unknown-linux-gnu", _ => "x86_64-unknown-linux-gnu" }));
                c.arg("-isystem").arg(d.join("zig/lib/include"));
                for i in t.headers() { c.arg("-isystem").arg(all.join(i)); }
                if !t.mac() { c.arg("-D__GLIBC_MINOR__=28"); }
                c.arg(format!("{}={cpu}", if t.mac() && t.arm() { "-mcpu" } else { "-march" }));
                c
            }
            Tools::Clang(cc) => {
                let mut c = words(cc);
                let cpu = if cc.contains("zig") { cpu.replace('-', "_") } else { cpu };
                c.arg(format!("{}={cpu}", if t.mac() && t.arm() { "-mcpu" } else { "-march" }));
                if t.cross && !cc.contains("-target") {
                    c.arg(format!("--target={}", match &*t.name { "macos-arm64" => "arm64-apple-macos12", "macos-x64" => "x86_64-apple-macos12", "linux-arm64" => "aarch64-linux-gnu", _ => "x86_64-linux-gnu" }));
                }
                c
            }
        }
    }
    /// To link objects into `exe`, for what comes with iiic.
    pub fn linker(&self, t: &Target, exe: &Path, objects: &[PathBuf], dev: bool) -> Option<Command> {
        let Tools::Own(d) = self else { return None };
        let mut c = Self::zig(d);
        if t.mac() {
            c.arg("build-exe").args(objects).args(["-target", if t.arm() { "aarch64-macos.12.0" } else { "x86_64-macos.12.0" }]);
            c.args(["-lSystem", "-fno-compiler-rt", "-fno-ubsan-rt", "-fstrip", "--gc-sections", "-dead_strip"]).arg(format!("-femit-bin={}", exe.display()));
            return Some(c);
        }
        let lib = d.join(&t.name);
        c.args(["ld.lld", "-pie", "--gc-sections", "--eh-frame-hdr", "--hash-style=gnu", "--build-id=none", "-z", "relro", "-z", "now"]);
        if !dev { c.arg("-s"); }
        let (m, ld) = if t.arm() { ("aarch64linux", "/lib/ld-linux-aarch64.so.1") } else { ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2") };
        c.args(["-m", m, "--dynamic-linker", ld, "-o"]).arg(exe).arg(lib.join("Scrt1.o")).args(objects).arg("--as-needed");
        c.args(LIBS.map(|l| lib.join(l))).arg(lib.join("libcompiler_rt.a"));
        Some(c)
    }
    /// The one without an optimizer, which compiles and links in a few milliseconds, with what it takes before the
    /// sources and after them.
    pub fn quick(&self, t: &Target) -> Option<(Command, Vec<PathBuf>)> {
        if t.cross || t.mac() { return None }
        if let (Tools::Own(d), Err(_)) = (self, std::env::var("III_TCC")) {
            let (at, lib) = (d.join("tcc"), d.join(&t.name));
            let mut c = Command::new(at.join("tcc"));
            let mut b = std::ffi::OsString::from("-B"); b.push(&at);
            c.arg(b).args(["-nostdinc", "-nostdlib", "-D__GLIBC_MINOR__=28", "-I"]).arg(at.join("include"));
            for i in t.headers() { c.arg("-I").arg(d.join("zig/lib/libc/include").join(i)); }
            let mut after = vec![lib.join("Scrt1.o")];
            after.extend(LIBS.map(|l| lib.join(l)));
            after.push(at.join("libtcc1.a"));
            return at.join("tcc").exists().then_some((c, after));
        }
        let tcc = std::env::var("III_TCC").unwrap_or("tcc".into());
        let there = tcc.contains('/') || std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&tcc).exists()));
        there.then(|| (Command::new(tcc), vec!["-lm".into()]))
    }
}
/// The names in the C library of Linux, as of 2018: what is not used is not in the program.
const LIBS: [&str; 6] = ["libm.so.6", "libc.so.6", "libld.so.2", "libdl.so.2", "libpthread.so.0", "libc_nonshared.a"];
impl Target {
    fn headers(&self) -> &'static [&'static str] {
        if self.mac() { &["any-darwin-any"] } else if self.arm() { &["aarch64-linux-gnu", "generic-glibc", "aarch64-linux-any", "any-linux-any"] } else { &["x86-linux-gnu", "generic-glibc", "x86-linux-any", "any-linux-any"] }
    }
}
/// `CC` can hold arguments too: `zig cc -target aarch64-macos`.
pub fn words(cc: &str) -> Command {
    let mut w = cc.split_whitespace();
    let mut c = Command::new(w.next().unwrap_or("clang"));
    c.args(w);
    c
}
pub fn cache() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or(std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache"))).unwrap_or(std::env::temp_dir()).join("iii")
}
