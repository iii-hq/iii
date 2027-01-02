//! iiic: the compiler of the iii language. `iiic build <worker folder>` gives a native worker.
pub mod ast;
mod check;
mod fx;
mod gen;
mod lex;
pub mod low;
pub mod ide;
pub mod live;
pub mod mesh;
pub mod native;
mod proof;
mod own;
mod re;
mod parse;
mod release;
mod run;
mod sim;
#[path = "std.rs"]
pub mod prelude;
mod test;
mod tools;

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use native::{native, Mode};
use std::process::exit;

#[derive(Debug)]
pub struct Fault {
    pub line: u32,
    pub message: String,
}
impl Fault {
    pub fn at(line: u32, message: impl Into<String>) -> Self {
        Fault { line, message: message.into() }
    }
}

pub fn cli() {
    // `iiic learn | head` ends quietly, as other commands do.
    unsafe extern "C" { fn signal(n: i32, to: usize) -> usize; }
    unsafe { signal(13, 0); }
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let r = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["check", d] => build(Path::new(d), Mode::Check).map(drop),
        ["build", "--fuse", ref all @ ..] if all.len() > 1 => fuse(all),
        ["build", t, ref rest @ ..] if t.starts_with("--target=") && !rest.is_empty() => {
            // Before there is another thread.
            unsafe { std::env::set_var("III_TARGET", &t[9..]) }
            if rest[0] == "--fuse" { fuse(&rest[1..]) } else { build(Path::new(rest[0]), Mode::Release).map(drop) }
        }
        ["build", d] => build(Path::new(d), Mode::Release).map(drop),
        ["build", "--dev", d] => build(Path::new(d), Mode::Dev).map(drop),
        ["release", d] => release::release(Path::new(d), false),
        ["release", "--breaking", d] => release::release(Path::new(d), true),
        ["test", ref rest @ ..] if !rest.is_empty() => test::all(rest),
        ["add", "--check", d, ref names @ ..] => live::add(Path::new(d), names, true),
        ["add", d, ref names @ ..] => live::add(Path::new(d), names, false),
        ["fmt", ref rest @ ..] if !rest.is_empty() => ide::fmt(&rest.iter().filter(|a| **a != "--check").map(Path::new).collect::<Vec<_>>(), rest.contains(&"--check")),
        ["new", d] => ide::new(Path::new(d), None).map(|f| for f in f { println!("{d}/{f}") }).map_err(|m| m.replace("\nfix:", "\n  fix:")),
        ["learn", ref t @ ..] if t.len() < 2 => ide::learn(t.first().copied()).map(|t| println!("{t}")),
        ["licenses"] => Ok(print!("{}", include_str!("notices.txt"))),
        ["run", d] => run::once(Path::new(d)),
        ["dev", d] => run::watch(Path::new(d)),
        _ => Err("\
iiic new <folder>           a new worker, ready to run
iiic learn [topic]          how iii is written
iiic check <folder>         types and effects only
iiic build <folder>         a native worker for production: <folder>/build/<worker>
iiic build --dev <folder>   the same worker, built in milliseconds, with the same checks
iiic build --fuse <folder> <folder> ..   one program with several workers, whose calls to each other stay in it
iiic build --target=linux-arm64 <folder>   for another machine; also linux-x64, macos-arm64 and macos-x64
iiic test <folder> [name]   runs each `test` of its files. One that calls other workers runs with those workers, in many
                            orders of their messages. --orders=1000 tries more; --order=.. runs one of them again
iiic release <folder>       builds it, and refuses what breaks a caller of the last release, with the callers and their lines.
                            released.json keeps what was released. --breaking releases it anyway
iiic add <folder> <worker>..  keeps what workers of the running mesh say of their types, errors and effects, in mesh/,
                            for calls to them. Without a worker: again, for all that are there. --check: only says if they differ
iiic licenses               whose code is in iiic and in the programs that it makes, with the licenses
iiic fmt <folder or file>   writes its files in the one way that iii is written. --check: only says which are not
iiic run <folder>           builds it so and runs it
iiic dev <folder>           runs it, and again after each change of its files".into()),
    };
    if let Err(e) = r {
        eprintln!("{e}");
        exit(1)
    }
}

pub fn build(dir: &Path, mode: Mode) -> Result<String, String> {
    front(dir, mode).map(|(name, _)| name)
}
/// The tests of the worker, and what tells where one is in its files.
pub struct Tests {
    pub names: Vec<String>,
    pub folders: usize,
    /// The tests that take any value of a type.
    pub given: Vec<bool>,
    pub notes: Vec<String>,
    /// The tests that call another worker.
    pub waits: Vec<bool>,
    /// The workers that this one calls.
    pub calls: std::collections::BTreeSet<String>,
    starts: Vec<(u32, PathBuf)>,
}
impl Tests {
    pub fn place(&self, line: u32, message: &str) -> String {
        place(&self.starts, &Fault::at(line, message))
    }
}
fn place(starts: &[(u32, PathBuf)], f: &Fault) -> String {
    let (b, p) = starts.iter().rev().find(|s| s.0 < f.line).unwrap_or(&starts[0]);
    let text = std::fs::read_to_string(p).unwrap_or_default();
    let line = text.lines().nth((f.line.max(b + 1) - b) as usize - 1).unwrap_or("").to_string();
    let (what, fix) = f.message.split_once("\nfix: ").map_or((f.message.as_str(), String::new()), |(w, x)| (w, format!("\n  fix: {x}")));
    format!("{}:{}: {what}\n  | {}{fix}", p.display(), f.line.max(*b) - b, line.trim())
}
/// Several workers as one program. Each keeps its name and its connection, so the engine sees them as before.
fn fuse(all: &[&str]) -> Result<(), String> {
    let mut made = vec![];
    for d in all { made.push(text(Path::new(d), Mode::Release)?) }
    let names: Vec<&str> = made.iter().map(|m| m.0.as_str()).collect();
    let mut texts: Vec<String> = made.iter().map(|m| m.2.clone()).collect();
    texts[0] += &gen::ending(&names);
    native(Path::new(all[0]), &names.join("+"), &texts, Mode::Release).map(drop)
}
/// What is wrong with a worker next to this one, if there is something. Nothing is written.
fn peek(dir: &Path) -> Result<(), String> { text(dir, Mode::Peek).map(drop) }
fn front(dir: &Path, mode: Mode) -> Result<(String, Tests), String> {
    let (name, tests, text) = text(dir, mode)?;
    if matches!(mode, Mode::Check | Mode::Release) { release::note(dir) }
    if mode == Mode::Check { return Ok((name, tests)) }
    let text = text + &gen::ending(&[&name]);
    native(dir, &name, &[text], mode).map(|n| (n, tests))
}
/// The name of a worker, its tests, and its program in C.
/// The editions of the language that this compiler knows. What is written for one means the same in every later compiler:
/// see `EDITIONS.md`. A worker that names none has the first.
pub const EDITION: u32 = 1;
pub fn edition(manifest: &str) -> Result<u32, String> {
    let Some(e) = manifest.lines().find_map(|l| l.strip_prefix("edition:")) else { return Ok(1) };
    let e = e.split(" #").next().unwrap().trim().trim_matches('"');
    match e.parse::<u32>() {
        Ok(n) if n >= 1 && n <= EDITION => Ok(n),
        Ok(n) if n > EDITION => Err(format!("this worker is written for edition {n} of iii, and this iiic knows the editions up to {EDITION}\n  fix: take a newer iiic")),
        _ => Err(format!("`{e}` in iii.worker.yaml is not an edition of iii\n  fix: write `edition: {EDITION}`")),
    }
}

fn text(dir: &Path, mode: Mode) -> Result<(String, Tests, String), String> {
    let t0 = std::time::Instant::now();
    let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
    let manifest = read(&dir.join("iii.worker.yaml"))?;
    let name = manifest.lines().find_map(|l| l.strip_prefix("name:")).map(|n| n.trim().trim_matches('"').to_string()).ok_or("iii.worker.yaml has no `name:`\n  fix: add `name: <the worker>`")?;
    edition(&manifest)?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join("src")).map_err(|e| format!("{}/src: {e}", dir.display()))?.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "iii")).collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("{}/src has no .iii file\n  fix: write one, such as src/main.iii", dir.display()));
    }
    // One file after the other; a line number then says which file it is in.
    let (mut items, mut starts, mut source, mut base) = (vec![], vec![], serde_json::Map::new(), 0u32);
    source.insert("iii.worker.yaml".into(), format!("sha256:{:x}", Sha256::digest(read(&dir.join("iii.worker.yaml"))?)).into());
    for p in &files {
        let text = read(p)?;
        starts.push((base, p.clone()));
        source.insert(p.strip_prefix(dir).unwrap().display().to_string(), format!("sha256:{:x}", Sha256::digest(&text)).into());
        let mut toks = lex::lex(&text).map_err(|mut f| { f.line += base; place(&starts, &f) })?;
        shift(&mut toks, base);
        items.extend(parse::Parser::new(toks).file().map_err(|f| place(&starts, &f))?);
        base += text.lines().count() as u32 + 1;
    }
    // A build takes no test with it. `check` looks at them, as at the rest.
    if !matches!(mode, Mode::Check | Mode::Test | Mode::Peek) {
        items.retain(|i| !matches!(i, ast::Item::Test(_)));
    }
    let up = dir.canonicalize().map_err(|e| e.to_string())?.parent().map(Path::to_path_buf).unwrap_or_default();
    let mesh = mesh::Mesh::read(&up, dir, &name)?;
    let mut c = check::Checker::new(name.clone(), &mesh);
    c.prove = mode == Mode::Test;
    if let Some(s) = manifest.lines().find_map(|l| l.strip_prefix("functions:")) { c.space = s.split(" #").next().unwrap().trim().trim_matches('"').to_string() }
    c.program(items).map_err(|f| place(&starts, &f))?;
    let fx = fx::effects(&c).map_err(|f| place(&starts, &f))?;
    // What a function does in other workers and in files is not seen here, so its promise is for a test by hand.
    let mut notes = vec![];
    for (t, f, law) in std::mem::take(&mut c.proofs) {
        let x = &c.funs[f].as_ref().unwrap().x;
        let folder = fx[f].json().as_array().is_some_and(|e| e.iter().any(|i| i["kind"] == "write" && !i["place"]["memory"].is_string()));
        let any = c.funs[t].as_ref().unwrap().params.iter().all(|p| c.anyable(&p.ty));
        if fx[f].waits || folder || !any {
            notes.push(format!("`{}` says `{law}`, and nothing here shows it: it {}", x.name, if !any { "takes a stream" } else { "works outside of this worker too" }));
            c.tests.retain(|i| *i != t);
        }
    }
    let test = |i: &usize| c.funs[*i].as_ref().unwrap();
    let mut calls = std::collections::BTreeSet::new();
    for f in c.funs.iter().flatten() {
        if f.x.name.starts_with("iii_config") { continue } // settings are what they start with in a test
        fx::walk_block(&f.body, &mut |e| match &e.k { check::K::Mesh(_, id, _) => calls.extend(id.split("::").next().map(String::from)), check::K::Op("watch" | "with", v, _) => if let check::K::Str(id) = &v[0].k { calls.extend(id.split("::").next().map(String::from)) }, _ => {} }, &mut |_| {});
    }
    calls.remove(&name);
    let tests = Tests { names: c.tests.iter().map(|i| test(i).x.description.clone().unwrap_or_default()).collect(), folders: c.resources.len(), waits: c.tests.iter().map(|i| fx[*i].waits).collect(), calls, starts: starts.clone(), given: c.tests.iter().map(|i| !test(i).params.is_empty()).collect(), notes };
    if mode == Mode::Peek { return Ok((name, tests, String::new())) }
    let (text, functions, early, many, stored, told) = gen::Gen::new(&c, &fx, mode == Mode::Test).program();
    if let Ok(p) = std::env::var("III_C") { let _ = std::fs::write(Path::new(&p).join(format!("{name}.c")), &text); } // what the worker is in C, for who works on the compiler
    for (f, h) in &c.embeds { source.insert(f.clone(), h.clone().into()); }
    let mut interface = serde_json::json!({"schema": "iii.fx/1", "worker": name, "source": source, "functions": functions});
    if !c.places.is_empty() { interface["places"] = c.places.iter().flat_map(|p| p.at.iter().map(move |at| (p, at))).map(|(p, at)| serde_json::json!({"name": format!("{name}:{}", p.name), "place": at, "access": if p.reads { "read" } else { "all" }})).collect() }
    // What runs without a call of anybody: before the first one, and after the last.
    for n in ["start", "stop"] {
        let Some(i) = c.funs.iter().position(|f| f.as_ref().is_some_and(|f| f.x.name == n && !f.x.exported && f.params.is_empty())) else { continue };
        interface["life"][n] = serde_json::json!({"effects": fx[i].json(), "grade": if fx[i].unknown || !fx[i].gaps.is_empty() { "declared" } else { "confirmed" }, "earned_by": fx::earned_by(&fx[i], &[])});
    }
    let observes = c.observed();
    if !observes.is_empty() { interface["observes"] = serde_json::json!(observes) }
    if !c.told.is_empty() { interface["types"] = told }
    if !stored.is_empty() { interface["stored"] = release::stored(&stored) }
    let front = t0.elapsed();
    // Written aside and moved, so that a build next to this one never reads half of it.
    let aside = dir.join(format!(".interface.{}", std::process::id()));
    std::fs::write(&aside, in_lines(&interface)).and_then(|_| std::fs::rename(&aside, dir.join("interface.json"))).map_err(|e| e.to_string())?;
    if !matches!(mode, Mode::Test | Mode::Behind) { println!("{name}: checked in {:.1} ms; {early} calls start early, {many} loops run at once", front.as_secs_f64() * 1e3) }
    Ok((name, tests, text))
}
fn shift(t: &mut [(lex::Tok, u32)], by: u32) {
    for (k, l) in t {
        *l += by;
        if let lex::Tok::Str(p) = k {
            for q in p {
                if let lex::Part::Code(c) = q { shift(c, by) }
            }
        }
    }
}

/// JSON with one function, file or place on a line, so that a change of one shows as one line. Files with many effects of
/// others would have a line for each word otherwise.
fn in_lines(v: &serde_json::Value) -> String {
    let all: Vec<String> = v.as_object().into_iter().flatten().map(|(k, v)| {
        let (a, rows, z) = match v {
            serde_json::Value::Array(l) => ('[', l.iter().map(|x| x.to_string()).collect::<Vec<_>>(), ']'),
            serde_json::Value::Object(o) => ('{', o.iter().map(|(k, x)| format!("{}: {x}", serde_json::json!(k))).collect(), '}'),
            _ => return format!("  \"{k}\": {v}"),
        };
        if rows.is_empty() { format!("  \"{k}\": {a}{z}") } else { format!("  \"{k}\": {a}\n    {}\n  {z}", rows.join(",\n    ")) }
    }).collect();
    format!("{{\n{}\n}}\n", all.join(",\n"))
}
