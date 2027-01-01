//! `iiic test`: each `test` of a worker runs in a process of its own, all at the same time, with folders of its own.
//! One that calls other workers runs with them (`sim.rs`): in every order of their messages when that is a small
//! number, and otherwise in many of them by chance.
use crate::sim::{self, End, Every, How, Pick, Run, Worker};
use crate::{front, native::Mode, Tests};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

struct Told { ok: bool, note: String, text: String }

pub fn all(args: &[&str]) -> Result<(), String> {
    let from = Instant::now();
    let (mut plain, mut orders, mut given) = (vec![], 200usize, None);
    let (mut cases, mut draws) = (100usize, None);
    for a in args {
        if let Some(n) = a.strip_prefix("--orders=") { orders = n.parse().map_err(|_| "--orders=1000: how many orders of the messages to try")? }
        else if let Some(o) = a.strip_prefix("--order=") { given = Some(read(o)?) }
        else if let Some(g) = a.strip_prefix("--given=") { draws = Some(g.to_string()) }
        else if let Some(n) = a.strip_prefix("--cases=") { cases = n.parse().map_err(|_| "--cases=1000: how many values to try")? }
        else if a.starts_with("--") { return Err(format!("there is no `{a}`: `iiic test` has `--orders=<how many>`, `--order=<one of them>`, `--cases=<how many>` and `--given=<one of them>`")) }
        else { plain.push(*a) }
    }
    let [folder, name @ ..] = &plain[..] else { return Err("iiic test <folder> [part of the name of a test]".into()) };
    let dir = Path::new(folder);
    let (mut own, mut tests) = front(dir, Mode::Test)?;
    if tests.names.is_empty() {
        return Err(format!("{own} has no test yet: `test \"what it shows\" {{ expect double(2) == 4 }}`"));
    }
    let part = name.join(" ");
    let chosen: Vec<usize> = (0..tests.names.len()).filter(|i| tests.names[*i].replace('`', "").contains(&part.replace('`', ""))).collect();
    if chosen.is_empty() {
        return Err(format!("no test of {own} has \"{part}\" in its name: {}", tests.names.iter().map(|n| format!("\"{n}\"")).collect::<Vec<_>>().join(", ")));
    }
    let exe = |d: &Path, n: &str| d.join("build/test").join(n).canonicalize().map_err(|e| format!("{}: {e}", d.display()));
    let mut mesh = vec![];
    if chosen.iter().any(|i| tests.waits[*i]) {
        let was = interfaces(dir);
        mesh = others(dir, &own, &tests)?;
        // To build the others says anew what they do. The worker was checked against what they said before.
        if interfaces(dir) != was { (own, tests) = front(dir, Mode::Test)? }
        mesh.insert(0, Worker { name: own.clone(), how: How::Exact { exe: exe(dir, &own)?, folders: tests.folders } });
    }
    let base = std::env::temp_dir().join(format!("iii-test-{}", std::process::id()));
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let alone = |i: usize, env: &[(&str, String)], n: usize| -> Result<Option<(String, String)>, String> {
        let at = base.join(format!("{i}-{n}"));
        std::fs::create_dir_all(&at).map_err(|e| e.to_string())?;
        let mut c = Command::new(exe(dir, &own)?);
        c.env("III_TEST", i.to_string()).env("III_TEST_SEED", "1").envs(env.iter().map(|e| (e.0, &e.1))).current_dir(&at);
        for f in 0..tests.folders { c.env(format!("III_TEST_FOLDER_{f}"), at.join(f.to_string())); }
        let out = c.output().map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(&at);
        if out.status.success() { return Ok(None) }
        let mut err = String::from_utf8_lossy(&out.stderr).into_owned();
        if err.trim().is_empty() { err = format!("it stopped: {}", out.status) }
        Ok(Some((String::from_utf8_lossy(&out.stdout).into_owned(), err)))
    };
    let one = |i: usize| -> Result<Told, String> {
        let at = base.join(i.to_string());
        if tests.given[i] {
            return any(&tests, i, folder, cases, draws.clone(), &|env, n| {
                if !tests.waits[i] { return alone(i, env, n).map(|o| o.map(|(out, err)| (why(&tests, &out, &err), err))) }
                // Its messages come in another order in each case. The first one, and a failure that gets smaller, have the usual one.
                let pick = match env[0].0 { "III_TEST_CASE" if n > 0 => Pick::Chance((n as u64).wrapping_mul(0x9e3779b97f4a7c15)), _ => Pick::Given(given.as_deref().unwrap_or(&[])) };
                let r = sim::run(&mesh, i, &at.join(n.to_string()), pick, env)?;
                Ok(match &r.end {
                    End::Passed | End::Again => None,
                    End::Failed { out, err } => Some((format!("{}\nwhat happened, in this order:{}", why(&tests, out, err), r.steps.iter().enumerate().map(|(k, s)| format!("\n  {:>2}. {s}", k + 1)).collect::<String>()), err.clone())),
                    End::Stuck(w) => Some((w.clone(), w.clone())),
                })
            });
        }
        if tests.waits[i] { return in_mesh(&mesh, &tests, i, &at, orders, given.as_deref(), folder) }
        Ok(match alone(i, &[], 0)? {
            None => Told { ok: true, note: String::new(), text: String::new() },
            Some((out, err)) => Told { ok: false, note: String::new(), text: why(&tests, &out, &err) },
        })
    };
    let next = AtomicUsize::new(0);
    let mut done: Vec<(usize, Result<Told, String>)> = std::thread::scope(|s| {
        let work = || {
            let mut v = vec![];
            while let Some(i) = chosen.get(next.fetch_add(1, Relaxed)) { v.push((*i, one(*i))) }
            v
        };
        let all: Vec<_> = (0..cores.min(chosen.len())).map(|_| s.spawn(work)).collect();
        all.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    let _ = std::fs::remove_dir_all(&base);
    done.sort_by_key(|d| d.0);
    let mut failed = 0;
    for (i, t) in done {
        let t = t?;
        failed += !t.ok as usize;
        println!("{}  {}{}", if t.ok { "ok  " } else { "FAIL" }, tests.names[i], t.note);
        if !t.text.is_empty() { println!("      {}", t.text.trim_end().replace('\n', "\n      ")) }
    }
    for n in &tests.notes { println!("note  {n}") }
    println!("{} of {} passed in {:.0} ms", chosen.len() - failed, chosen.len(), from.elapsed().as_secs_f64() * 1e3);
    if failed > 0 { std::process::exit(1) }
    Ok(())
}

type Case<'a> = dyn Fn(&[(&str, String)], usize) -> Result<Option<(String, String)>, String> + Sync + 'a;
/// A test that takes values runs with many. When one fails, each choice behind it goes toward the plainest, as long as
/// it still fails: what is left is a small value that shows it.
fn any(tests: &Tests, i: usize, folder: &str, cases: usize, draws: Option<String>, run: &Case) -> Result<Told, String> {
    let draw = |d: &[i64], n: usize| run(&[("III_TEST_DRAWS", d.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","))], n);
    let of = |err: &str| -> Vec<i64> { err.rsplit_once("\u{1}\u{1}").map_or(vec![], |e| e.1.trim().split(',').filter_map(|x| x.parse().ok()).collect()) };
    // The promise of a function is about what it keeps. A call that ends in a failure of its own keeps it.
    let law = tests.names[i].starts_with('`');
    let counts = |e: &str| !law || e.starts_with("expect: ");
    let mut n = 0;
    let bad = match &draws {
        Some(d) => run(&[("III_TEST_DRAWS", d.clone())], 0)?,
        None => {
            let from = Instant::now();
            loop {
                if n >= cases || from.elapsed() > Duration::from_secs(20) { break None }
                let r = run(&[("III_TEST_CASE", n.to_string())], n)?;
                n += 1;
                if r.as_ref().is_some_and(|r| counts(&r.1)) { break r }
            }
        }
    };
    let Some((mut text, err)) = bad else { return Ok(Told { ok: true, note: if draws.is_some() { " (with the values that were given)".into() } else { format!(" (with {n} different values)") }, text: String::new() }) };
    let mut best = of(&err);
    let first = |e: &str| e.lines().next().unwrap_or("").to_string();
    let same = first(&err);
    let (stop, mut k) = (Instant::now() + Duration::from_secs(3), 0);
    if draws.is_none() {
        let mut better = true;
        while better && Instant::now() < stop {
            better = false;
            let mut at = 0;
            while at < best.len() && Instant::now() < stop {
                let mut tries: Vec<Vec<i64>> = [8, 4, 2, 1].iter().filter(|w| at + **w <= best.len()).map(|w| [&best[..at], &best[at + w..]].concat()).collect();
                for v in [0, best[at] / 2, best[at] - 1] { if v >= 0 && v < best[at] { let mut t = best.clone(); t[at] = v; tries.push(t); } }
                let mut found = false;
                for t in tries {
                    k += 1;
                    if let Some((what, err)) = draw(&t, n + k)? {
                        let now = of(&err);
                        if first(&err) == same && (now.len(), &now) < (best.len(), &best) { (best, text, found, better) = (now, what, true, true); break }
                    }
                }
                if !found { at += 1 }
            }
        }
    }
    text += &format!("\nthe same run again: iiic test {folder} \"{}\" --given={}", tests.names[i].replace('`', ""), best.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","));
    Ok(Told { ok: false, note: if draws.is_some() { String::new() } else { format!(" (with value {n} of those that were tried, made as small as it gets)") }, text })
}

/// What a failed run printed, in words, with the line of the test.
fn why(tests: &Tests, out: &str, err: &str) -> String {
    let (err, given) = err.split_once("\n\u{1}").unwrap_or((err, ""));
    let mut told = match err.trim_end().strip_prefix("expect: ").and_then(|e| e.split_once('\n')) {
        Some((line, rest)) => {
            let why = match rest.splitn(3, '\n').collect::<Vec<_>>()[..] {
                [left, op @ ("==" | "!=" | "<" | "<=" | ">" | ">="), right] => format!("left {op} right is false\n  left:  {left}\n  right: {right}"),
                _ => rest.to_string(),
            };
            let (first, more) = why.split_once('\n').map_or((why.as_str(), ""), |w| w);
            format!("{}\n{more}", tests.place(line.parse().unwrap_or(1), first)).trim_end().to_string()
        }
        None => err.trim_end().to_string(),
    };
    let given: Vec<&str> = given.split("\n\u{1}").filter(|g| !g.starts_with('\u{1}') && !g.is_empty()).map(str::trim_end).collect();
    if !given.is_empty() { told += &format!("\nwith {}", given.join("\n     ")) }
    if !out.is_empty() { told += &format!("\nit printed:\n{}", out.trim_end()) }
    told
}

fn in_mesh(mesh: &[Worker], tests: &Tests, i: usize, at: &Path, orders: usize, given: Option<&[usize]>, folder: &str) -> Result<Told, String> {
    let from = Instant::now();
    let exact = mesh.iter().all(|w| matches!(w.how, How::Exact { .. }));
    let tell = |r: &Run, note: String, found: bool| {
        let mut text = match &r.end {
            End::Failed { out, err } => why(tests, out, err),
            End::Stuck(w) => w.clone(),
            _ => String::new(),
        };
        text += "\nwhat happened, in this order:";
        let skip = r.steps.len().saturating_sub(40);
        if skip > 0 { text += &format!("\n  ({skip} messages before these)") }
        for (k, s) in r.steps.iter().enumerate().skip(skip) { text += &format!("\n  {:>2}. {s}", k + 1) }
        if found { text += &format!("\nthe same run again: iiic test {folder} \"{}\" --order={}", tests.names[i], write(&r.order)) }
        Told { ok: false, note, text }
    };
    if let Some(o) = given {
        let r = sim::run(mesh, i, at, Pick::Given(o), &[])?;
        if r.end == End::Passed { return Ok(Told { ok: true, note: " (in the order that was given)".into(), text: String::new() }) }
        return Ok(tell(&r, " (in the order that was given)".into(), false));
    }
    let (mut every, mut tried) = (Every::default(), 0);
    let mut bad = None;
    let limit = Duration::from_secs(if exact { 20 } else { 10 });
    // Each order once, as long as there are few. A worker of another language can not say when it is done, so its runs
    // are not the same each time, and there is nothing to go through.
    let (some, mut runs) = (if exact { orders.div_ceil(2) } else { 0 }, 0);
    let mut whole = false;
    while runs < some && from.elapsed() < limit {
        if !every.next() { whole = true; break }
        let r = sim::run(mesh, i, at, Pick::Every(&mut every), &[])?;
        runs += 1;
        if std::env::var_os("DBG").is_some() { eprintln!("{:?} {:?}\n{}", r.end, r.order, r.steps.join("\n")) }
        if r.outside { return Ok(if r.end == End::Passed { Told { ok: true, note: " (once: it used a connection to outside the mesh)".into(), text: String::new() } } else { tell(&r, String::new(), false) }) }
        if r.end == End::Again { continue }
        tried += 1;
        if r.end != End::Passed { bad = Some(r); break }
    }
    if whole {
        return Ok(Told { ok: true, note: if tried == 1 { " (there is one order of its messages)".into() } else { format!(" (in every order of its messages: {tried})") }, text: String::new() });
    }
    let rest = if exact { orders - some } else { orders.min(20) };
    if bad.is_none() {
        for k in 0..rest as u64 {
            if from.elapsed() > limit { break }
            let r = sim::run(mesh, i, at, Pick::Chance((k + 1).wrapping_mul(0x9e3779b97f4a7c15)), &[])?;
            tried += 1;
            if r.end != End::Passed { bad = Some(r); break }
        }
    }
    let Some(mut bad) = bad else { return Ok(Told { ok: true, note: format!(" (in {tried} orders of its messages, of more)"), text: String::new() }) };
    // The simplest order that still fails: each choice that can be the usual one, is.
    let short = |o: &[usize]| { let n = o.iter().rposition(|x| *x > 0).map_or(0, |k| k + 1); o[..n].to_vec() };
    let mut order = short(&bad.order);
    let stop = Instant::now() + Duration::from_secs(5);
    if exact {
        let mut k = order.len();
        while k > 0 && Instant::now() < stop {
            k -= 1;
            if order.get(k).is_none_or(|x| *x == 0) { continue }
            let mut less = order.clone();
            less[k] = 0;
            let r = sim::run(mesh, i, at, Pick::Given(&less), &[])?;
            if r.end != End::Passed { order = short(&r.order); k = k.min(order.len()); bad = r }
        }
        let again = sim::run(mesh, i, at, Pick::Given(&order), &[])?;
        if again.end != bad.end || again.steps != bad.steps { return Err(format!("\"{}\" failed, and the same order did not fail in the same way: this is a bug of iiic", tests.names[i])) }
    }
    bad.order = order;
    Ok(tell(&bad, format!(" (order {tried} of those that were tried)"), true))
}

/// The orders on the command line: a figure or a letter for each step, and one above 35 in brackets.
fn write(o: &[usize]) -> String {
    if o.is_empty() { return "0".into() }
    o.iter().map(|k| std::char::from_digit(*k as u32, 36).map_or(format!("({k})"), String::from)).collect()
}
fn read(s: &str) -> Result<Vec<usize>, String> {
    let (mut v, mut c) = (vec![], s.chars());
    while let Some(k) = c.next() {
        let n = if k == '(' { c.by_ref().take_while(|k| *k != ')').collect::<String>().parse().ok() } else { k.to_digit(36).map(|d| d as usize) };
        v.push(n.ok_or("--order takes what a failed test printed, like `--order=0102`")?);
    }
    Ok(v)
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    let up = dir.canonicalize().ok().and_then(|d| d.parent().map(Path::to_path_buf)).unwrap_or_default();
    let mut v: Vec<PathBuf> = std::fs::read_dir(up).into_iter().flatten().flatten().map(|d| d.path()).filter(|p| p.join("iii.worker.yaml").exists()).collect();
    v.sort();
    v
}
fn interfaces(dir: &Path) -> Vec<Option<String>> {
    folders(dir).iter().map(|d| std::fs::read_to_string(d.join("interface.json")).ok()).collect()
}
/// Workers of the registry that a test runs with, when the project has no source of them.
const STANDS: [(&str, &str); 1] = [("state", include_str!("stand/state.iii"))];
/// The workers that a test can reach, built.
fn others(dir: &Path, own: &str, tests: &Tests) -> Result<Vec<Worker>, String> {
    let of = |text: &str, key: &str| text.lines().find_map(|l| l.trim_start().strip_prefix(key).map(|v| v.trim().trim_matches('"').to_string()));
    let all: Vec<(String, PathBuf, String)> = folders(dir).into_iter().filter_map(|d| { let t = std::fs::read_to_string(d.join("iii.worker.yaml")).ok()?; Some((of(&t, "name:")?, d, t)) }).collect();
    let (mut found, mut seen, mut next) = (vec![], vec![own.to_string()], tests.calls.iter().cloned().collect::<Vec<_>>());
    while let Some(n) = next.pop() {
        if seen.contains(&n) || n == "engine" { continue }
        seen.push(n.clone());
        let Some((_, d, text)) = all.iter().find(|a| a.0 == n) else {
            // The ones that every system has come with the compiler. The queue and the clock are a part of the mesh of a test.
            if let Some((_, source)) = STANDS.iter().find(|s| s.0 == n) {
                let d = dir.join("build/stands").join(&n);
                let put = |f: &str, t: &str| -> std::io::Result<()> { let p = d.join(f); std::fs::create_dir_all(p.parent().unwrap())?; if std::fs::read_to_string(&p).is_ok_and(|o| o == t) { Ok(()) } else { std::fs::write(p, t) } };
                put("iii.worker.yaml", &format!("name: {n}\n")).and_then(|()| put("src/main.iii", source)).map_err(|e| format!("{}: {e}", d.display()))?;
                let (_, t) = front(&d, Mode::Test)?;
                let exe = d.join("build/test").join(&n).canonicalize().map_err(|e| format!("{}: {e}", d.display()))?;
                found.push(Worker { name: n, how: How::Exact { exe, folders: t.folders } });
            }
            // Of any other one, a call that the test does not answer fails, and says so.
            continue;
        };
        let iii = std::fs::read_dir(d.join("src")).is_ok_and(|f| f.flatten().any(|f| f.path().extension().is_some_and(|e| e == "iii")));
        if iii {
            let (_, t) = front(d, Mode::Test)?;
            next.extend(t.calls);
            let exe = d.join("build/test").join(&n);
            found.push(Worker { name: n, how: How::Exact { exe, folders: t.folders } });
        } else {
            let Some(start) = of(text, "start:") else {
                return Err(format!("`{n}` is not in iii, and nothing says how it starts\n  fix: add `scripts:` with `start: <command>` to {}", d.join("iii.worker.yaml").display()));
            };
            found.push(Worker { name: n, how: How::Other { folder: d.clone(), start } });
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}
