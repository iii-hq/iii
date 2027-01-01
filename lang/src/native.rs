//! From the text of a program to its executable, all in this process: for release by LLVM, for development by Cranelift.
//! Both put it with the runtime, which was compiled when iiic was, so a build costs the program only.
use crate::tools::Target;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
/// `Behind`: a release build beside a development build that runs already.
pub enum Mode {
    /// Only whether it is right; nothing is written.
    Peek, Check, Dev, Release, Test, Behind }

const H: &str = include_str!("../rt/rt.h");

pub fn native(dir: &Path, name: &str, texts: &[String], mode: Mode) -> Result<String, String> {
    let r = make(dir, name, texts, mode)?;
    // `iii build` takes the program of each target from the place that `bin:` names.
    if mode == Mode::Release && std::env::var_os("III_BUILD_TARGET").is_some() {
        let (target, out) = (Target::now()?, dir.join("build"));
        if target.cross {
            let _ = std::fs::remove_file(out.join(".key"));
            let aside = out.join(format!(".{name}.{}", std::process::id()));
            std::fs::copy(out.join(&target.name).join(name), &aside).and_then(|_| std::fs::rename(&aside, out.join(name))).map_err(|e| format!("{}: {e}", out.display()))?;
        }
    }
    Ok(r)
}
fn make(dir: &Path, name: &str, texts: &[String], mode: Mode) -> Result<String, String> {
    let t = Instant::now();
    // `III_RELEASE` runs tests and `dev` on what a release would be.
    let dev = !matches!(mode, Mode::Release | Mode::Behind) && std::env::var_os("III_RELEASE").is_none();
    let target = Target::now()?;
    let out = dir.join(match mode { Mode::Test => "build/test", Mode::Behind => "build/behind", _ => "build" });
    let out = if target.cross { out.join(&target.name) } else { out };
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let cpu = target.cpu();
    let exe = out.join(name);
    // The same text with the same iiic is the same program.
    let key = format!("{:x}", Sha256::new().chain_update([dev as u8]).chain_update(env!("III_MADE")).chain_update(&cpu).chain_update(&target.name).chain_update(texts.join("\0")).finalize());
    let kept = out.join(".key");
    let size = |t: &Path| std::fs::metadata(t).map(|m| m.len()).unwrap_or(0);
    let say = |how: &str| if !matches!(mode, Mode::Test | Mode::Behind) { println!("{name}: {how} in {:.0} ms, {} bytes", t.elapsed().as_secs_f64() * 1e3, size(&exe)) };
    if std::fs::read_to_string(&kept).is_ok_and(|k| k == format!("{key} {}", size(&exe))) {
        say("nothing changed, native");
        return Ok(name.into());
    }
    if let Some(to) = std::env::var_os("III_TEXT") { let _ = std::fs::write(to, texts.join("\n")); }
    let texts: Vec<&str> = texts.iter().map(|t| t.as_str()).collect();
    // Beside the old one and moved, so that a worker that runs keeps its file.
    let aside = out.join(format!(".{name}.{}", std::process::id()));
    if let Err(e) = crate::low::program(&texts, H, &target, &cpu, &aside, dev) {
        let _ = std::fs::remove_file(&aside);
        return Err(e);
    }
    std::fs::rename(&aside, &exe).map_err(|e| e.to_string())?;
    let _ = std::fs::write(&kept, format!("{key} {}", size(&exe)));
    say(if dev { "native, for development," } else { "native" });
    Ok(name.into())
}
