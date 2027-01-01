//! The machines that programs are made for.
use std::path::{Path, PathBuf};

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
    pub fn triple(&self) -> &'static str {
        match &*self.name { "macos-arm64" => "arm64-apple-macos12", "macos-x64" => "x86_64-apple-macos12", "linux-arm64" => "aarch64-unknown-linux-gnu", _ => "x86_64-unknown-linux-gnu" }
    }
    pub fn mac(&self) -> bool { self.name.starts_with("macos") }
    pub fn arm(&self) -> bool { self.name.ends_with("arm64") }
    pub fn cpu(&self) -> String {
        std::env::var("III_CPU").unwrap_or(match &*self.name { "macos-arm64" => "apple-m1", _ if self.arm() => "armv8-a", _ => "x86-64-v2" }.into())
    }
}

/// The names in the C library of Linux, as of 2018: what is not used is not in the program.
#[allow(dead_code)] // nothing takes it in a build without LLVM
pub const LIBS: [&str; 6] = ["libm.so.6", "libc.so.6", "libld.so.2", "libdl.so.2", "libpthread.so.0", "libc_nonshared.a"];
#[allow(dead_code)] // nothing takes it in a build without LLVM
pub fn cache() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or(std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache"))).unwrap_or(std::env::temp_dir()).join("iii")
}
