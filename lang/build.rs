//! The runtime is compiled once, with the compiler: a program then costs only its own code. With `III_TOOLCHAIN`, by
//! what comes with iiic (`scripts/toolchain.sh`) and for both processors; else by the clang of this machine.
#[path = "src/tools.rs"]
#[allow(dead_code)]
mod tools;
use std::{env, path::Path};
use tools::{Target, Tools};

fn main() {
    let x64 = env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "x86_64" && env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux";
    println!("cargo:rerun-if-changed=rt");
    println!("cargo:rerun-if-changed=src/tools.rs");
    println!("cargo:rerun-if-env-changed=III_TOOLCHAIN");
    let out = env::var("OUT_DIR").unwrap();
    let own = env::var_os("III_TOOLCHAIN");
    println!("cargo:rustc-env=III_RT_BY={}", if own.is_some() { "own" } else { "clang" });
    let tools = match &own { Some(d) => Tools::Own(d.into()), None => Tools::Clang(env::var("CC").unwrap_or("clang".into())) };
    for (cpu, name) in [("x86-64", "linux-x64"), ("x86-64-v2", "linux-x64"), ("armv8-a", "linux-arm64")] {
        let to = format!("{out}/rt-{cpu}.o");
        // Where there is none, the runtime is compiled by the first build, and kept.
        if own.is_none() && !(x64 && name == "linux-x64") { std::fs::write(to, "").unwrap(); continue }
        unsafe { env::set_var("III_CPU", cpu) }
        let mut c = tools.compiler(&Target { name: name.into(), cross: false });
        c.args(include_str!("rt/flags").split_whitespace()).args(["-ffp-contract=on", "-c", "-o", &to, "rt/rt.c"]);
        assert!(c.status().is_ok_and(|s| s.success()) && Path::new(&to).exists(), "{c:?}");
    }
}
