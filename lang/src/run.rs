//! `iiic run` and `iiic dev`: the worker runs from its files. A change builds it again, and only a build without a
//! fault takes the place of the one that runs, so an error in the text never stops a worker.
use crate::{build, native::Mode};
use std::path::{Path, PathBuf};
use std::process::{exit, Child, Command};
use std::time::{Duration, SystemTime};

pub fn once(dir: &Path) -> Result<(), String> {
    let name = build(dir, Mode::Dev)?;
    let s = start(dir, &name, "build")?.wait().map_err(|e| e.to_string())?;
    exit(s.code().unwrap_or(1))
}
fn start(dir: &Path, name: &str, at: &str) -> Result<Child, String> {
    let exe = dir.join(at).join(name).canonicalize().map_err(|e| e.to_string())?;
    // What comes after `--` is for the worker.
    Command::new(&exe).args(std::env::args_os().skip_while(|a| a != "--").skip(1)).current_dir(dir).spawn().map_err(|e| format!("{}: {e}", exe.display()))
}
/// What the text of the worker is made of: its files and what the other workers say they do.
fn seen(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let mut v = vec![];
    let mut add = |p: PathBuf| if let Ok(t) = std::fs::metadata(&p).and_then(|m| m.modified()) { v.push((p, t)) };
    add(dir.join("iii.worker.yaml"));
    for f in std::fs::read_dir(dir.join("src")).into_iter().flatten().flatten() { add(f.path()) }
    for f in std::fs::read_dir(dir.join("mesh")).into_iter().flatten().flatten() { add(f.path()) }
    let interface: serde_json::Value = std::fs::read_to_string(dir.join("interface.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    for f in interface["source"].as_object().into_iter().flat_map(|o| o.keys()).filter(|f| !f.starts_with("src/") && *f != "iii.worker.yaml") { add(dir.join(f)) }
    let own = dir.canonicalize().unwrap_or_default();
    for d in own.parent().and_then(|p| std::fs::read_dir(p).ok()).into_iter().flatten().flatten().filter(|d| d.path() != own) { add(d.path().join("interface.json")) }
    v.sort();
    v
}
pub fn watch(dir: &Path) -> Result<(), String> {
    let (mut was, mut child): (_, Option<(Child, Vec<u8>)>) = (vec![], None);
    let (tell, told) = std::sync::mpsc::channel::<(u64, Result<String, String>)>();
    let mut turn = 0;
    loop {
        let now = seen(dir);
        if now != was {
            was = now;
            match build(dir, Mode::Dev) {
                Err(e) => eprintln!("{e}"),
                Ok(name) => {
                    let key = std::fs::read(dir.join("build/.key")).unwrap_or_default();
                    if child.as_ref().is_none_or(|c| c.1 != key) {
                        end(&mut child);
                        child = Some((start(dir, &name, "build")?, key));
                        // The fast program is made while this one already runs, and takes its place when it is there.
                        turn += 1;
                        let (tell, dir, turn) = (tell.clone(), dir.to_path_buf(), turn);
                        std::thread::spawn(move || { let _ = tell.send((turn, build(&dir, Mode::Behind))); });
                    }
                }
            }
        }
        if let Ok((t, made)) = told.try_recv() {
            match made {
                Ok(name) if t == turn => {
                    let key = child.as_ref().map(|c| c.1.clone()).unwrap_or_default();
                    end(&mut child);
                    child = Some((start(dir, &name, "build/behind")?, key));
                    println!("{name}: the optimized build runs now");
                }
                Err(e) if t == turn => eprintln!("the optimized build: {e}"),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn end(child: &mut Option<(Child, Vec<u8>)>) {
    if let Some((mut c, _)) = child.take() { let _ = c.kill(); let _ = c.wait(); }
}
