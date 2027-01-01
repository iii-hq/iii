//! From the C of a program to its executable, in two ways: `Release` by clang -O3, `Dev` by tcc, which needs no
//! optimizer and links by itself. Both link one runtime that was compiled before, so a build costs the program only.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
/// `Behind`: a release build beside a development build that runs already.
pub enum Mode {
    /// Only whether it is right; nothing is written.
    Peek, Check, Dev, Release, Test, Behind }

use crate::tools::{cache, words, Target, Tools};

const H: &str = include_str!("../rt/rt.h");
const ZONES: &str = include_str!("../rt/zones.h");
const FLAGS: &str = include_str!("../rt/flags");

pub fn native(dir: &Path, name: &str, texts: &[String], mode: Mode) -> Result<String, String> {
    let release = matches!(mode, Mode::Release);
    let r = make(dir, name, texts, mode)?;
    // `iii build` takes the program of each target from the place that `bin:` names.
    if release && std::env::var_os("III_BUILD_TARGET").is_some() {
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
    let dev = !matches!(mode, Mode::Release | Mode::Behind);
    let target = Target::now()?;
    let out = dir.join(match mode { Mode::Test => "build/test", Mode::Behind => "build/behind", _ => "build" });
    let out = if target.cross { out.join(&target.name) } else { out };
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let tools = Tools::find();
    let cpu = target.cpu();
    let exe = out.join(name);
    // The same C with the same tools is the same program.
    let key = format!("{:x}", Sha256::new().chain_update([dev as u8]).chain_update(tools.name()).chain_update(&cpu).chain_update(&target.name).chain_update(H).chain_update(include_str!("../rt/rt.c")).chain_update(ZONES).chain_update(FLAGS).chain_update(texts.join("\0")).finalize());
    let kept = out.join(".key");
    let size = |t: &Path| std::fs::metadata(t).map(|m| m.len()).unwrap_or(0);
    let say = |how: &str| if !matches!(mode, Mode::Test | Mode::Behind) { println!("{name}: {how} in {:.0} ms, {} bytes", t.elapsed().as_secs_f64() * 1e3, size(&exe)) };
    if std::fs::read_to_string(&kept).is_ok_and(|k| k == format!("{key} {}", size(&exe))) {
        say("nothing changed, native");
        return Ok(name.into());
    }
    let file = |n: &str, t: &[u8]| write_new(&out.join(n), t);
    file("rt.h", H.as_bytes())?;
    let sources: Vec<PathBuf> = (0..texts.len()).map(|i| out.join(if i == 0 { "worker.c".into() } else { format!("worker{i}.c") })).collect();
    for (p, t) in sources.iter().zip(texts) { write_new(p, t.as_bytes())?; }
    let fp = if cpu.contains("v3") || cpu.contains("v4") || cpu == "native" { "-ffp-contract=off" } else { "-ffp-contract=on" };
    let rt = runtime(&tools, &cpu, fp, &target)?;
    // Beside the old one and moved, so that a worker that runs keeps its file.
    let aside = out.join(format!(".{name}.{}", std::process::id()));
    let run = |c: &mut Command| -> Result<(), String> {
        let o = c.output().map_err(|e| format!("{:?}: {e}", c.get_program()))?;
        if o.status.success() { return Ok(()) }
        let _ = std::fs::remove_file(&aside);
        Err(format!("the C compiler refused what iiic wrote, which is a bug of iiic:\n{}", String::from_utf8_lossy(&o.stderr)))
    };
    let quick = if dev { tools.quick(&target) } else { None };
    let how = if let Some((mut c, after)) = quick {
        run(c.args(["-Werror", "-Wimplicit-function-declaration", "-o"]).arg(&aside).args(&sources).arg(&rt).args(after))?;
        "native, for development,"
    } else if let Tools::Own(_) = tools {
        // One object for each, at once.
        let objects: Vec<PathBuf> = (0..sources.len()).map(|i| out.join(format!(".{name}.{}.{i}.o", std::process::id()))).collect();
        let made = std::thread::scope(|s| {
            let all: Vec<_> = sources.iter().zip(&objects).map(|(from, to)| {
                let mut c = tools.compiler(&target);
                c.args(FLAGS.split_whitespace()).arg(fp);
                if dev { c.arg("-O0"); }
                c.arg("-c").arg("-o").arg(to).arg(from);
                s.spawn(move || c.output())
            }).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
        });
        let refused = made.into_iter().find_map(|o| match o {
            Ok(o) if o.status.success() => None,
            Ok(o) => Some(format!("the C compiler refused what iiic wrote, which is a bug of iiic:\n{}", String::from_utf8_lossy(&o.stderr))),
            Err(e) => Some(format!("the C compiler of iiic does not start: {e}")),
        });
        let mut all = objects.clone();
        all.push(rt.clone());
        let r = refused.map_or_else(|| run(&mut tools.linker(&target, &aside, &all, dev).unwrap()), Err);
        for o in &objects { let _ = std::fs::remove_file(o); }
        r?;
        "native"
    } else {
        let mut c = tools.compiler(&target);
        c.args(FLAGS.split_whitespace()).arg(fp);
        if dev { c.arg("-O0"); }
        if !dev && !target.cross && !target.mac() && sources.len() == 1 && linked(&tools, fp, &target, &sources[0], &rt, &aside) {
            std::fs::rename(&aside, &exe).map_err(|e| e.to_string())?;
            let _ = std::fs::write(&kept, format!("{key} {}", size(&exe)));
            say("native");
            return Ok(name.into());
        }
        run(c.args(if target.mac() { ["-Wl,-dead_strip", "-o"].to_vec() } else { vec!["-Wl,--gc-sections", "-s", "-o"] }).arg(&aside).args(&sources).arg(&rt).arg("-lm"))?;
        "native"
    };
    std::fs::rename(&aside, &exe).map_err(|e| e.to_string())?;
    let _ = std::fs::write(&kept, format!("{key} {}", size(&exe)));
    say(how);
    Ok(name.into())
}

/// Compiles, and calls the linker itself, as the C compiler says that it would: to start that one a second time takes
/// as long as the link. Gives false when anything is not as it was, and then the C compiler does it all.
fn linked(tools: &Tools, fp: &str, target: &Target, source: &Path, rt: &Path, exe: &Path) -> bool {
    let o = exe.with_extension("o");
    let Tools::Clang(cc) = tools else { return false };
    let made = tools.compiler(target).args(FLAGS.split_whitespace()).arg(fp).arg("-c").arg("-o").arg(&o).arg(source).output().is_ok_and(|r| r.status.success());
    let line = rt.with_extension("link");
    let said = std::fs::read_to_string(&line).ok().or_else(|| {
        let r = words(cc).args(["-###", "-Wl,--gc-sections", "-s", "-o", "@exe@"]).arg(&o).arg(rt).arg("-lm").output().ok()?;
        let all = String::from_utf8(r.stderr).ok()?.replace(o.to_str()?, "@o@").replace(rt.to_str()?, "@rt@");
        let of: Vec<&str> = all.lines().filter(|l| l.contains("\"@rt@\"")).collect();
        let [one] = of[..] else { return None };
        let words: Vec<&str> = one.trim().trim_matches('"').split("\" \"").collect();
        if words.iter().any(|w| w.contains(['"', '\\'])) { return None }
        let text = words.join("\n");
        write_new(&line, text.as_bytes()).ok()?;
        Some(text)
    });
    let ok = made && said.is_some_and(|t| {
        let mut w = t.lines().map(|w| match w { "@exe@" => exe.as_os_str(), "@o@" => o.as_os_str(), "@rt@" => rt.as_os_str(), w => w.as_ref() });
        w.next().is_some_and(|ld| Command::new(ld).args(w).output().is_ok_and(|r| r.status.success()))
    });
    let _ = std::fs::remove_file(&o);
    if !ok { let _ = (std::fs::remove_file(&line), std::fs::remove_file(exe)); }
    ok
}

fn write_new(p: &Path, t: &[u8]) -> Result<(), String> {
    if std::fs::read(p).is_ok_and(|old| old == t) { return Ok(()) }
    let aside = p.with_extension(format!("{}.new", std::process::id()));
    std::fs::write(&aside, t).and_then(|_| std::fs::rename(&aside, p)).map_err(|e| format!("{}: {e}", p.display()))
}

/// The runtime as an object, from the folder of the user's caches. For the two common processors it comes with iiic.
fn runtime(tools: &Tools, cpu: &str, fp: &str, target: &Target) -> Result<PathBuf, String> {
    let made: Option<&[u8]> = match cpu {
        _ if (env!("III_RT_BY") == "own") != matches!(tools, Tools::Own(_)) => None,
        "armv8-a" if target.name == "linux-arm64" => Some(include_bytes!(concat!(env!("OUT_DIR"), "/rt-armv8-a.o"))),
        "x86-64" if target.name == "linux-x64" => Some(include_bytes!(concat!(env!("OUT_DIR"), "/rt-x86-64.o"))),
        "x86-64-v2" if target.name == "linux-x64" => Some(include_bytes!(concat!(env!("OUT_DIR"), "/rt-x86-64-v2.o"))),
        _ => None,
    };
    let c = include_str!("../rt/rt.c");
    let of = Sha256::new().chain_update(tools.name()).chain_update(&target.name).chain_update(fp).chain_update(FLAGS).chain_update(H).chain_update(ZONES).chain_update(c).chain_update(made.unwrap_or_default()).finalize();
    let dir = cache();
    let at = dir.join(format!("rt-{cpu}-{:.16}.o", format!("{of:x}")));
    if at.exists() { return Ok(at) }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if let Some(b) = made.filter(|b| !b.is_empty()) {
        write_new(&at, b)?;
        return Ok(at);
    }
    let src = dir.join(format!("rt-src-{}", std::process::id()));
    std::fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    write_new(&src.join("rt.h"), H.as_bytes())?;
    write_new(&src.join("zones.h"), ZONES.as_bytes())?;
    write_new(&src.join("rt.c"), c.as_bytes())?;
    let new = src.join("rt.o");
    let cc = tools.name();
    let o = tools.compiler(target).args(FLAGS.split_whitespace()).arg(fp).arg("-c").arg("-o").arg(&new).arg(src.join("rt.c")).output().map_err(|e| format!("{cc}: {e}"))?;
    let moved = o.status.success() && std::fs::rename(&new, &at).is_ok();
    let _ = std::fs::remove_dir_all(&src);
    if moved { Ok(at) } else { Err(format!("{cc} could not compile the runtime for {cpu}:\n{}", String::from_utf8_lossy(&o.stderr))) }
}
