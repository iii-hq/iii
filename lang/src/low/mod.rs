//! From the checked program to the processor.
pub mod llvm;
pub mod quick;
#[cfg(llvm)]
pub mod place;
pub mod read;
pub mod tree;
#[cfg(llvm)]
pub mod back;

/// What a program of each target is linked with: the runtime, and the names in the C library of that system.
#[cfg(llvm)]
fn kit(name: &str) -> &'static [u8] {
    match name {
        "linux-x64" => include_bytes!(concat!(env!("OUT_DIR"), "/linux-x64.kit")),
        "linux-arm64" => include_bytes!(concat!(env!("OUT_DIR"), "/linux-arm64.kit")),
        "macos-arm64" => include_bytes!(concat!(env!("OUT_DIR"), "/macos-arm64.kit")),
        _ => include_bytes!(concat!(env!("OUT_DIR"), "/macos-x64.kit")),
    }
}
/// The folder with those, in the user's caches: the linker reads files.
#[cfg(llvm)]
fn parts(name: &str) -> Result<std::path::PathBuf, String> {
    let all = kit(name);
    // Each part is a line `<name> <length>` and its bytes. The first line names the whole.
    let line = |at: usize| -> (&str, &str, usize) { let n = all[at..].iter().position(|b| *b == b'\n').unwrap(); let (a, b) = std::str::from_utf8(&all[at..at + n]).unwrap().split_once(' ').unwrap(); (a, b, at + n + 1) };
    let (_, hash, mut at) = line(0);
    let dir = crate::tools::cache().join(format!("kit-{name}-{hash}"));
    if dir.exists() { return Ok(dir) }
    let aside = dir.with_extension(std::process::id().to_string());
    let fault = |e: std::io::Error| format!("{}: {e}", aside.display());
    std::fs::create_dir_all(&aside).map_err(fault)?;
    while at < all.len() {
        let (n, size, from) = line(at);
        at = from + size.parse::<usize>().unwrap();
        std::fs::write(aside.join(n), &all[from..at]).map_err(fault)?;
    }
    // Another build can have been first.
    if std::fs::rename(&aside, &dir).is_err() { let _ = std::fs::remove_dir_all(&aside); }
    Ok(dir)
}
/// The machine code of each part, on all processors. The parts of a large program are kept, so that after a change only the
/// ones that it reaches are made again.
#[cfg(llvm)]
fn objects(texts: &[String], triple: &str, cpu: &str) -> Result<Vec<Vec<u8>>, String> {
    use sha2::{Digest, Sha256};
    use std::sync::{atomic::{AtomicUsize, Ordering::Relaxed}, Mutex};
    if let [one] = texts { return Ok(vec![back::object(one, triple, cpu, false)?]) }
    let kept = crate::tools::cache().join("parts");
    let _ = std::fs::create_dir_all(&kept);
    // What a file has to begin with, so that one that was not written to its end is not taken.
    let sum = |b: &[u8]| Sha256::digest(b).to_vec();
    let make = |text: &str| {
        let at = kept.join(format!("{:x}", Sha256::new().chain_update(env!("III_MADE")).chain_update(triple).chain_update([0]).chain_update(cpu).chain_update([0]).chain_update(text).finalize()));
        if let Ok(all) = std::fs::read(&at) { if all.len() > 32 && sum(&all[32..]) == all[..32] {
            let _ = std::fs::File::options().append(true).open(&at).and_then(|f| f.set_modified(std::time::SystemTime::now()));
            return Ok(all[32..].to_vec());
        } }
        let code = back::object(text, triple, cpu, false)?;
        let aside = at.with_extension(std::process::id().to_string());
        let _ = std::fs::write(&aside, [sum(&code), code.clone()].concat()).and_then(|_| std::fs::rename(&aside, &at));
        Ok(code)
    };
    // The largest first: then no processor waits long for the last one.
    let mut order: Vec<usize> = (0..texts.len()).collect();
    order.sort_by_key(|i| std::cmp::Reverse(texts[*i].len()));
    let (next, made) = (AtomicUsize::new(0), Mutex::new(vec![Err(String::new()); texts.len()]));
    std::thread::scope(|s| for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()).min(texts.len()) {
        s.spawn(|| while let Some(i) = order.get(next.fetch_add(1, Relaxed)) { let r = make(&texts[*i]); made.lock().unwrap()[*i] = r; });
    });
    // The ones that were used last stay, up to 256 MB.
    let mut all: Vec<_> = std::fs::read_dir(&kept).into_iter().flatten().flatten().filter_map(|f| { let m = f.metadata().ok()?; Some((m.modified().ok()?, m.len(), f.path())) }).collect();
    all.sort();
    let mut room = 256u64 << 20;
    for (_, n, f) in all.iter().rev() { if *n <= room { room -= n } else { room = 0; let _ = std::fs::remove_file(f); } }
    made.into_inner().unwrap().into_iter().collect()
}
/// A build, all in this process: `quick` for development.
#[cfg(llvm)]
pub fn program(texts: &[&str], head: &str, target: &crate::tools::Target, cpu: &str, exe: &std::path::Path, quick: bool) -> Result<(), String> {
    let t = std::time::Instant::now();
    let clock = |what: &str| if std::env::var_os("III_TIMES").is_some() { eprintln!("{what} {:.1} ms", t.elapsed().as_secs_f64() * 1e3) };
    let (arm, mac) = (target.arm(), target.mac());
    let p = read::read(texts, head, mac);
    clock("read");
    let dir = parts(&target.name)?;
    let bug = |e: String| format!("iiic could not compile what it wrote, which is a bug of iiic:\n{e}");
    let made = if quick { Some(quick::code(&p, llvm::Cpu { arm, mac }).map_err(bug)?) } else { None };
    if let Some(code) = made.as_ref().filter(|_| !mac && std::env::var_os("III_LINK").is_none()) {
        clock("compiled");
        if let Some(all) = place::program(&p, arm, code, &dir)? {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let fault = |e: std::io::Error| format!("{}: {e}", exe.display());
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o755).open(exe).map_err(fault)?;
            std::io::Write::write_all(&mut f, &all).and_then(|_| f.set_permissions(PermissionsExt::from_mode(0o755))).map_err(fault)?;
            clock("placed");
            return Ok(());
        }
    }
    let code = if let Some(code) = &made { quick::object(&p, llvm::Cpu { arm, mac }, code).map(|o| vec![o]) } else {
        let texts = llvm::write(&p, llvm::Cpu { arm, mac }, target.triple());
        clock("written");
        if let Some(to) = std::env::var_os("III_IR") { let _ = std::fs::write(to, texts.join("\n; the next part\n")); }
        objects(&texts, target.triple(), cpu)
    }.map_err(bug)?;
    clock("compiled");
    let mut files = vec![];
    for (i, c) in code.iter().enumerate() {
        let f = exe.with_extension(format!("{i}.o"));
        std::fs::write(&f, c).map_err(|e| format!("{}: {e}", f.display()))?;
        files.push(f);
    }
    let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let list = |a: &[&str]| a.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let rt = s(&dir.join("rt.o"));
    let args = if mac {
        let mut a = list(&["ld64.lld", "-arch", if arm { "arm64" } else { "x86_64" }, "-platform_version", "macos", "12.0", "14.0", "-dead_strip", "-S", "-x", "-o"]);
        a.push(s(exe));
        a.extend(files.iter().map(|f| s(f)));
        a.extend([rt, s(&dir.join("libSystem.tbd"))]);
        a
    } else {
        let (m, ld) = if arm { ("aarch64linux", "/lib/ld-linux-aarch64.so.1") } else { ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2") };
        let mut a = list(&["ld.lld", "-pie", "--gc-sections", "--eh-frame-hdr", "--hash-style=gnu", "--build-id=none", "-z", "relro", "-z", "now", "-s", "-m", m, "--dynamic-linker", ld, "-o"]);
        a.extend([s(exe), s(&dir.join("Scrt1.o"))]);
        a.extend(files.iter().map(|f| s(f)));
        a.extend([rt, "--as-needed".into()]);
        a.extend(crate::tools::LIBS.map(|l| s(&dir.join(l))));
        a.push(s(&dir.join("libcompiler_rt.a")));
        a
    };
    let r = back::link(&args, mac).map_err(|e| format!("the linker refused what iiic wrote, which is a bug of iiic:\n{e}"));
    for f in &files { let _ = std::fs::remove_file(f); }
    clock("linked");
    r
}
#[cfg(not(llvm))]
pub fn program(_: &[&str], _: &str, _: &crate::tools::Target, _: &str, _: &std::path::Path, _: bool) -> Result<(), String> {
    Err("this iiic checks programs and makes none, because it was made without LLVM\n  fix: use the iiic of a release, or make it as `lang/README.md` says".into())
}
