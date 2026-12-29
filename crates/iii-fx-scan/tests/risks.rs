// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a line can do that a fault can hide: `Scan::risks`.

use std::collections::BTreeSet;

use iii_fx_scan::{Risk, calls, own_names, scan};

/// The risks on the lines of `body`, which stands for `BODY` in `source`.
fn risks_in(file: &str, source: &str, body: &str) -> Vec<Risk> {
    risks_with(file, source, body, &[])
}

/// With these other files of the worker, and with each call where its count is.
fn risks_with(file: &str, source: &str, body: &str, others: &[(&str, &str)]) -> Vec<Risk> {
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join(file);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    for (name, text) in others {
        std::fs::write(folder.path().join(name), text).expect("write");
    }
    let first = source.lines().position(|line| line.trim() == "BODY");
    let first = first.expect("BODY") as u32 + 1;
    let lines = first..first + body.lines().count() as u32;
    let text = source.replace("BODY", body);
    std::fs::write(&path, &text).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    assert_eq!(scan.functions.len(), 1, "{body}: {:?}", scan.functions);
    let risks = scan.risks.get(file).expect("the file").iter();
    let own = own_names([(&*path, text.as_bytes())]).expect("the names");
    let calls = calls(&path, text.as_bytes(), &own)
        .expect("the calls")
        .calls;
    let counted: Vec<(u32, u32)> = calls.iter().map(|call| call.at).collect();
    if file.ends_with(".rs") || file.ends_with(".ts") {
        // The end of a value has no count.
        let is_end = |risk: &Risk| risk.is_operation && risk.what.starts_with(['`', 't']);
        for risk in risks.clone().filter(|risk| risk.is_call && !is_end(risk)) {
            assert!(
                counted.contains(&(risk.line, risk.column)),
                "{body}: {risk:?} {calls:?}"
            );
        }
    }
    risks
        .filter(|risk| lines.contains(&risk.line) && !risk.is_operation)
        .cloned()
        .collect()
}

fn check(file: &str, source: &str, bodies: &[(&str, &[&str])]) {
    for (body, expected) in bodies {
        let found = risks_in(file, source, body);
        let of_no_function = found.iter().filter(|risk| risk.own.is_empty());
        let found: Vec<&str> = of_no_function.map(|risk| risk.what.as_str()).collect();
        assert_eq!(&found, expected, "{body}");
    }
}

const RUST: &str = r#"
use std::time::Duration;
use anyhow::{Context, anyhow, bail};
use iii_sdk::{CallRequest, RegisterFunction, register_worker};
use tracing::warn;
use tokio::fs::remove_file;
use std::fs;

struct Store { client: Client }
impl Store {
    fn discard(&self, path: &str) { self.client.del(path); }
    async fn undo(&self, path: &str) { self.client.del(path).await; }
    fn job(&self) -> Job { self.client.job() }
    async fn save(&self, bad: bool, job: Job, rows: Rows, e: Error, path: &str) -> Result<(), Error> {
        let own = Notes::new();
BODY
        Ok(())
    }
}
fn clean_up(path: &str) { fs::remove_file(path); }
struct Notes;
impl sql::Discard for Notes {}
async fn run(store: Store) { store.save(true, job(), rows(), error(), "x1").await }
fn main() {
    let iii = register_worker("ws://x", Default::default());
    iii.register_function("w::f", RegisterFunction::new_async(run));
}
"#;

#[test]
fn a_rust_line_that_only_makes_a_value_is_known() {
    let bodies = [
        "return Err(StoreError::Read(format!(\"{path}: {e}\")));",
        "return Err(anyhow!(\"no note\").context(\"save\").into_error);",
        "bail!(\"no note\");",
        "let e = open.map_err(|e| StoreError::Io { path: path.to_string(), e })?;",
        "let text = read.with_context(|| format!(\"read {path}\"))?;",
        "let e = open.map_err(StoreError::from)?;",
        "if e.kind() == ErrorKind::NotFound { return Ok(()); }",
        "warn!(%path, error = %e, \"no note\");",
        "tracing::error!(code = e.kind().to_string(), \"no note\");",
        "match e { Error::Gone => None, _ if bad => Some(1), _ => return Err(e) };",
        "tokio::time::sleep(Duration::from_millis(50)).await;",
        "std::thread::sleep(std::time::Duration::from_secs(1));",
        "return Err(std::io::Error::other(e));",
        "for n in 0..3 { count += n; }",
        "let request = CallRequest::new(\"feed::last\", json!({ \"path\": path }));",
        "let request = iii_sdk::TriggerRequest::new(ID, Value::Null).timeout(WAIT).metadata(Value::Null);",
        // One operation, with its type.
        "remove_file(path).await.fx::<Delete<Notes>>();",
        "let _ = (fs::rename(path, to)).fx::<Write<Notes>>();",
        "tokio::fs::write(path, text).fx::<Write<Notes>>().await?;",
    ];
    check("src/main.rs", RUST, &bodies.map(|body| (body, &[][..])));
}

#[test]
fn a_rust_line_that_a_fault_can_hide() {
    let bodies: &[(&str, &[&str])] = &[
        ("self.client.del(path);", &[".del"]),
        ("redis::del(path);", &["redis::del"]),
        ("let e = open.map_err(|e| self.client.del(e))?;", &[".del"]),
        ("let e = open.map_err(discard)?;", &["discard"]),
        ("let e = open.map_err(self.on_error)?;", &["self.on_error"]),
        (
            "tracing::warn!(x = self.client.del(path), \"no\");",
            &[".del"],
        ),
        ("tracing::warn!(x = job.await, \"no\");", &["`await`"]),
        ("logs::warn!(path);", &["logs::warn!"]),
        // Of another crate, or with a call in it.
        (
            "let request = store::CallRequest::new(path);",
            &["store::CallRequest::new"],
        ),
        (
            "let request = CallRequest::new(ID, self.client.get(path)).metadata(row.metadata());",
            &[".get", ".metadata"],
        ),
        ("(on_error)(path);", &["a function"]),
        // A file with no type, two operations, or another `remove_file`.
        ("fs::remove_file(path);", &["fs::remove_file"]),
        ("fs::copy(path, to).fx::<Write<Notes>>();", &["fs::copy"]),
        (
            "store::remove_file(path).fx::<Delete<Notes>>();",
            &["store::remove_file"],
        ),
        (
            "fs::write(path, self.client.get(path)).fx::<Write<Notes>>();",
            &[".get"],
        ),
        // It starts what an earlier line made.
        ("job.await;", &["`job.await`"]),
        ("self.job.await?;", &["`self.job.await`"]),
        ("job.clone().await;", &["`job.clone().await`"]),
        (
            "fs::write(path, text).await.await;",
            &["fs::write", "`fs::write(path, text).await.await`"],
        ),
        (
            "self.job.fx::<Write<Notes>>().await;",
            &["`self.job.fx::<Write<Notes>>().await`"],
        ),
        ("tokio::select! { x = job => x }", &["tokio::select!"]),
        ("tokio::join!(job, other);", &["tokio::join!"]),
        (
            "for row in rows { count += 1; }",
            &["`for row in rows { count += 1; }`"],
        ),
        ("sender.send(path);", &[".send"]),
        ("drop(store);", &["drop"]),
        (
            "for row in &mut rows { count += 1; }",
            &["`for row in &mut rows { count += 1; }`"],
        ),
        ("let undo = async { 1 };", &["`async { 1 }`"]),
        // A name that can be of another function.
        ("HOOK(path);", &["HOOK"]),
        (
            "let remove_file = self.on_error; remove_file(path).fx::<Delete<Notes>>();",
            &["remove_file"],
        ),
        ("write!(stream, \"{path}\");", &["write!"]),
        (
            "tracing::warn!(x = open.map_err(discard), \"no\");",
            &[".map_err"],
        ),
        (
            "tracing::warn!(x = (self.on_error)(path), \"no\");",
            &["a function"],
        ),
    ];
    check("src/main.rs", RUST, bodies);
}

#[test]
fn a_call_of_the_worker_has_the_lines_of_its_function() {
    let line = |text: &str| {
        let at = RUST.lines().position(|line| line.contains(text));
        at.expect("the function") + 1
    };
    for (body, what, function) in [
        ("self.discard(path);", ".discard", "fn discard"),
        ("Self::discard(self, path);", "Self::discard", "fn discard"),
        ("self.undo(path).await;", ".undo", "async fn undo"),
        ("clean_up(path);", "clean_up", "fn clean_up"),
        ("crate::clean_up(path);", "crate::clean_up", "fn clean_up"),
    ] {
        let found = risks_in("src/main.rs", RUST, body);
        let [risk] = &found[..] else {
            panic!("{body}: {found:?}");
        };
        assert_eq!(risk.what, what);
        let [(_, first, last)] = risk.own[..] else {
            panic!("{body}: {risk:?}");
        };
        // A body with more than one line moves nothing before it.
        let expected = line(function);
        assert_eq!((first, last), (expected, expected), "{body}");
    }
    // The function gives a job that it does not start.
    let found = risks_in("src/main.rs", RUST, "self.job().await;");
    let found: Vec<(&str, usize)> = found
        .iter()
        .map(|risk| (risk.what.as_str(), risk.own.len()))
        .collect();
    assert_eq!(found, [(".job", 1), ("`self.job().await`", 0)]);
    // A variable, a method of a type that the scan does not know, and one that a trait of a library
    // gives to the type: `discard` is only of `Store`.
    for (body, what) in [
        ("Notes::discard(own, path);", "Notes::discard"),
        ("let clean_up = store.del; clean_up(path);", "clean_up"),
        ("job.discard(path);", ".discard"),
    ] {
        let found = risks_in("src/main.rs", RUST, body);
        let risk = found.iter().find(|risk| risk.what == what);
        assert!(risk.is_some_and(|risk| risk.own.is_empty()), "{found:?}");
    }
}

const TYPESCRIPT: &str = "
import { CallAction as Action, registerWorker, TriggerAction } from 'iii-sdk'
import * as sdk from 'iii-sdk'
import type { Delete, Fx, Write } from 'iii-sdk/fx'
import { rename, unlink, copyFile, writeFile } from 'node:fs/promises'
import { setTimeout as sleep } from 'node:timers/promises'
import * as fs from 'node:fs'
import { discard } from './store.js'
import { query } from 'sql'

const names = ['a', 'b']
const iii = registerWorker()
async function undo(path) { await client.del(path) }
function job(path) { return client.job(path) }
iii.registerFunction('w::f', async (input) => {
  const later = client.del('x')
BODY
  return { ok: true }
})
";

#[test]
fn a_typescript_line_that_only_makes_a_value_is_known() {
    let bodies = [
        "return { ok: false, error: String(e) }",
        "throw new Error(`no note: ${e}`, { cause: e })",
        "if (e instanceof TypeError && e.code !== 'ENOENT') throw e",
        "console.error('no note', e.toString())",
        "const text = (e as Error).message.trim()",
        "await new Promise((done) => setTimeout(done, 50))",
        "await new Promise<void>((done) => { setTimeout(done, 50) })",
        "await sleep(50)",
        "for (const name of names) count += 1",
        "for (const key in e) count += 1",
        "const all = [...names, 'c']",
        "const all = { ...e, ok: false }",
        // The input, and a value that the code makes.
        "return input.id",
        "const text = `no ${e}`; return text",
        "const all = { ok: false, id: input.id }; return all",
        // The actions of the SDK.
        "const action = TriggerAction.Enqueue({ queue: 'jobs' }); return { action }",
        "return { action: Action.Void() }",
        "return { iii }",
        "const action = sdk.CallAction.Enqueue({ queue: 'jobs' }); return { action }",
        // One operation, with its type.
        "await unlink(path) satisfies Fx<Delete<Notes>>",
        ";(await rename(path, to)) satisfies Fx<Write<Notes>>",
        "fs.unlinkSync(path) satisfies Fx<Delete<Notes>>",
        "await fs.promises.unlink(path) satisfies Fx<Delete<Notes>>",
    ];
    check("worker.ts", TYPESCRIPT, &bodies.map(|body| (body, &[][..])));
}

/// `Error` and `String` are the ones of the language only when the file gives the name to nothing.
#[test]
fn a_name_of_the_language_that_a_parameter_has_is_not_known() {
    let body = "throw new Error(String(e))";
    check("worker.ts", TYPESCRIPT, &[(body, &[])]);
    for (name, code, expected) in [
        (
            "Error",
            "const fail = Error => { throw Error('x') }",
            "Error",
        ),
        (
            "Error",
            "const fail = async Error => { await Error('x') }",
            "Error",
        ),
        ("String", "const text = String => String(1)", "String"),
        ("String", "for (const String of names) String(1)", "String"),
        ("String", "const text = ([String]) => String(1)", "String"),
        (
            "TriggerAction.Void",
            "const undo = (TriggerAction) => TriggerAction.Void()",
            ".Void",
        ),
        (
            "TriggerAction.Void",
            "TriggerAction.Void = () => client.del('x1')",
            ".Void",
        ),
    ] {
        let source = format!("{code}\n{TYPESCRIPT}");
        let found = risks_in("worker.ts", &source, &format!("{name}('y')"));
        let found: Vec<&str> = found.iter().map(|risk| risk.what.as_str()).collect();
        assert_eq!(found, [expected], "{code}");
    }
}

#[test]
fn a_typescript_line_that_a_fault_can_hide() {
    let bodies: &[(&str, &[&str])] = &[
        (
            "await client.del('x1').catch(() => null)",
            &[".del", ".catch"],
        ),
        ("console.log(await client.del('x1'))", &[".del"]),
        // With types, the grammar puts the `await` in the call.
        (
            "const one = await client\n  .del<{ id: string }>(path)\n  .catch(() => null)\nreturn { one }",
            &[".del", ".catch"],
        ),
        (
            "const all = names.each(async (id) => await open<string>(id)).rows; return { all }",
            &[
                "`names.each(async (id) => await open<stri..`",
                ".each",
                "open",
                "`all`",
            ],
        ),
        (
            "const all = (await open<string>(path)).pipe(to); return { all }",
            &["open", ".pipe", "`all`"],
        ),
        // Not of the SDK, or with another call in it.
        (
            "return { action: client.TriggerAction.Enqueue({}) }",
            &[".Enqueue"],
        ),
        (
            "return { action: TriggerAction.Enqueue({ queue: client.next() }) }",
            &[".next"],
        ),
        ("throw new Error(client.del('x1'))", &[".del"]),
        (
            "setTimeout(() => client.del('x1'), 50)",
            &["setTimeout", ".del"],
        ),
        (
            "await new Promise((done) => client.del('x1', done))",
            &["Promise", ".del"],
        ),
        // A file with no type, two operations, or a function with a callback.
        ("await unlink(path)", &["unlink"]),
        (
            "await copyFile(path, to) satisfies Fx<Write<Notes>>",
            &["copyFile"],
        ),
        (
            "fs.unlink(path, done) satisfies Fx<Delete<Notes>>",
            &[".unlink"],
        ),
        // It starts what an earlier line made.
        ("await later", &["`await later`", "`later`"]),
        ("return later", &["`return later`", "`later`"]),
        (
            "return e ? null : later",
            &["`return e ? null : later`", "`later`"],
        ),
        ("return { rows: later }", &["`later`"]),
        ("count = later", &["`later`"]),
        ("await sleep(50, later)", &["`later`"]),
        (
            "await writeFile(path, later) satisfies Fx<Write<Notes>>",
            &["`later`"],
        ),
        ("const one = job(path); return { one }", &["`one`"]),
        ("using file = later", &["`using file = later`", "`later`"]),
        (
            "using file = open(path); if (e) return null",
            &["`using file = open(path);`", "open", "`return null`"],
        ),
        (
            "for await (const row of input.rows) count += 1",
            &["`for await (const row of input.rows) coun..`"],
        ),
        (
            "for (const row of input.rows) count += 1",
            &["`for (const row of input.rows) count += 1`"],
        ),
        ("const all = [...input.rows]", &["`...input.rows`"]),
        ("const [first] = input.rows", &["`[first]`"]),
        (";[first] = input.rows", &["`[first]`"]),
        ("const undo = async () => later", &["`later`", "`later`"]),
        // Each line has a count of its own.
        (
            "const rows = await sleep(1); return e\n  ? rows\n  : null",
            &["`return e`", "`rows`"],
        ),
        (
            "const undo = async (rows) => { await (e\n  ? rows\n  : null) }",
            &["`await (e ? rows : null)`", "`rows`"],
        ),
        (
            "for (const row of e\n  ? path\n  : to) count += 1",
            &["`for (const row of e`", "`path`", "`to`"],
        ),
        ("yield* input.rows", &["`yield* input.rows`"]),
        ("await query`delete from notes`", &["query"]),
        ("await import('./later.js')", &["import"]),
    ];
    check("worker.ts", TYPESCRIPT, bodies);
    let found = risks_in("worker.ts", TYPESCRIPT, "await undo(path); await job(path)");
    let found: Vec<(&str, usize)> = found
        .iter()
        .map(|risk| (risk.what.as_str(), risk.own.len()))
        .collect();
    assert_eq!(found, [("undo", 1), ("`await job(path)`", 0), ("job", 1)]);
    let typed = "await undo<string>(path); await job<string>(path)";
    let typed = risks_in("worker.ts", TYPESCRIPT, typed);
    let typed: Vec<usize> = typed.iter().map(|risk| risk.own.len()).collect();
    assert_eq!(typed, [1, 0, 1]);
}

/// A value of a library that starts with its first use, made on the first line. Each use of it is a risk
/// on its own line.
#[test]
fn a_use_of_a_value_that_starts_later_is_a_risk_on_its_line() {
    let source = "
import { registerWorker } from 'iii-sdk'
import type { Fx, Write } from 'iii-sdk/fx'
import { writeFile } from 'node:fs/promises'
import { randomUUID } from 'node:crypto'
import { setTimeout as sleep } from 'node:timers/promises'
import * as store from 'keystore'
import { NAMES, load, makeId } from './own.js'

const iii = registerWorker()
function same(value) { return value }
function pick(input) { return { id: input.id } }
function select(id) { const rows = store.select(id); return rows }
const pull = (id) => store.select(id)
const short = (id) => id.slice(0, 8)
function* each(id) { yield store.select(id) }
class Page { constructor(rows) { this.rows = rows } }
class Rows { rows = store.select('x'); size() { return 1 } }
class Box { constructor() { this.rows = store.select('x') } }
class Late extends Box {}
export function b() { const out = { rows: [] }; return out.rows }
export function a(input) {
BODY
}
iii.registerFunction('w::f', a)
";
    let has: &[(&str, &[(u32, &str)])] = &[
        ("const q = store.del('x')\nreturn q", &[(1, "q")]),
        ("const q = store.del('x')\nreturn { rows: q }", &[(1, "q")]),
        ("const q = store.del('x')\nreturn { q }", &[(1, "q")]),
        ("const q = store.del('x')\nreturn [1, q]", &[(1, "q")]),
        ("const q = store.del('x')\nreturn same(q)", &[(1, "q")]),
        (
            "const q = store.del('x')\nreturn bad\n  ? q\n  : other",
            &[(2, "q")],
        ),
        ("const q = store.del('x')\nreturn bad ||\n  q", &[(2, "q")]),
        ("const q = store.del('x')\nreturn sleep(5, q)", &[(1, "q")]),
        (
            "const q = store.del('x')\nlet undo = null\nundo = q",
            &[(2, "q")],
        ),
        (
            "const q = store.del('x')\nwriteFile(path, q) satisfies Fx<Write<Notes>>",
            &[(1, "q")],
        ),
        ("const q = new store.Query('x')\nreturn q", &[(1, "q")]),
        (
            "const q = store.sql`delete from notes`\nreturn q",
            &[(1, "q")],
        ),
        // Through another name, a branch, an object, a function or a file of the worker.
        (
            "const q = store.del('x'); const p = q\nreturn p",
            &[(0, "q"), (1, "p")],
        ),
        (
            "const q = bad ? null : store.del('x')\nreturn q",
            &[(1, "q")],
        ),
        ("let q\nq = store.del('x')\nreturn q", &[(2, "q")]),
        (
            "let q\nconst set = () => { q = store.del('x') }\nreturn q",
            &[(2, "q")],
        ),
        (
            "const box = { q: store.del('x') }\nreturn box",
            &[(1, "box")],
        ),
        (
            "const box = { q: store.del('x') }\nreturn box.q",
            &[(1, "box.q")],
        ),
        (
            "const box = {}\nbox.q = store.del('x')\nreturn box.q",
            &[(2, "box.q")],
        ),
        (
            "const all = [store.del('x')]\nreturn all[0]",
            &[(1, "all[0]")],
        ),
        (
            "const all = []; all.push(store.del('x'))\nreturn all",
            &[(1, "all")],
        ),
        // The object has what each of its fields has, and an object of a class too.
        (
            "const out = { ok: true }; out.rows = store.del('x')\nreturn out",
            &[(1, "out")],
        ),
        (
            "const out = {}; out['rows'] = store.del('x')\nreturn out",
            &[(1, "out")],
        ),
        (
            "const out = {}; Object.assign(out, { rows: store.del('x') })\nreturn out",
            &[(0, "out"), (1, "out")],
        ),
        (
            "const out = { jobs: [] }; out.jobs.push(store.del('x'))\nreturn out",
            &[(1, "out")],
        ),
        (
            "const out = { box: {} }; out.box.rows = store.del('x')\nreturn out.box",
            &[(1, "out.box")],
        ),
        ("const page = new Rows()\nreturn page", &[(1, "page")]),
        (
            "const page = new Box()\nreturn page.rows",
            &[(1, "page.rows")],
        ),
        ("const page = new Late()\nreturn { page }", &[(1, "page")]),
        // Another function has an `out.rows` of its own.
        (
            "const out = store.open('x')\nreturn out.rows",
            &[(1, "out.rows")],
        ),
        // A library can have the name of a method of a text.
        ("const rows = store.split('x')\nreturn rows", &[(1, "rows")]),
        (
            "const client = store.open('x'); const rows = client.split('x')\nreturn rows",
            &[(1, "rows")],
        ),
        (
            "const { rows: q } = store.open('x')\nreturn { q }",
            &[(1, "q")],
        ),
        (
            "const { rows } = store.open('x')\nreturn { rows }",
            &[(1, "rows")],
        ),
        ("const q = select('x')\nreturn q", &[(1, "q")]),
        ("const q = same(store.del('x'))\nreturn q", &[(1, "q")]),
        ("const q = new Page(store.del('x'))\nreturn q", &[(1, "q")]),
        ("const q = load('x')\nreturn q", &[(1, "q")]),
        ("const q = pull('x')\nreturn q", &[(1, "q")]),
        ("const q = each('x')\nreturn q", &[(1, "q")]),
        (
            "const q = store.del('x'); let undo\nundo ??= q",
            &[(1, "q")],
        ),
        (
            "const q = Object.values(store.del('x'))\nreturn q",
            &[(1, "q")],
        ),
    ];
    let has_none = [
        "return { ok: false, error: message }",
        "return input.id",
        "const id = randomUUID()\nreturn { id }",
        "const now = Date.now(); const at = new Date(now).toISOString()\nreturn { now, at }",
        "const body = JSON.parse(input.text)\nreturn { body }",
        "const name = input.name.trim().toLowerCase()\nreturn { name }",
        "const ids = input.rows.map((row) => row.id)\nreturn { ids }",
        "const page = pick(input)\nreturn page",
        "const id = short(input.id)\nreturn { id }",
        "const page = new Page([])\nreturn page",
        "const id = makeId('x')\nreturn { id }",
        "const parsed = store.parse('x'); const id = String(parsed.id)\nreturn { id }",
        "const out = { ok: true }; out.id = input.id\nreturn out",
        "const out = { q: store.del('x'), id: input.id }\nreturn out.id",
        "const names = NAMES.split(',')\nreturn names",
        "const row = same(input)\nreturn { row }",
        "let message = 'no'\nif (bad) message = String(bad)\nreturn { message }",
        "const same = input.id === bad\nreturn same",
        // It does not give the value on.
        "const q = store.del('x')\nif (q === null) return null",
        "const q = store.del('x')\nif (q && !q.id) return `no ${q}`",
        "const q = store.del('x')\nconst twice = (q) => q",
        // The call is the risk.
        "const q = store.del('x')\nq.run()",
    ];
    let own = "import { select } from 'sql'
export function load(id) { return select(id) }
export const makeId = (name) => `${name}_${Date.now()}`
export const NAMES = 'a,b'
";
    let check = |code: &str, expected: &[(u32, &str)]| {
        let found = risks_with("worker.ts", source, code, &[("own.ts", own)]);
        let first = source.lines().position(|line| line == "BODY");
        let first = first.expect("BODY") as u32 + 1;
        let is_name = |what: &str| what.starts_with('`') && !what.contains([' ', '(']);
        let found = found.iter().filter(|risk| is_name(&risk.what));
        let found: Vec<(u32, &str)> = found
            .map(|risk| (risk.line - first, risk.what.trim_matches('`')))
            .collect();
        assert_eq!(found, expected, "{code}");
    };
    has.iter()
        .for_each(|(code, expected)| check(code, expected));
    has_none.iter().for_each(|code| check(code, &[]));
}

/// In Python, the code of an `async` function or of a generator starts only when somebody waits for it.
#[test]
fn a_use_of_a_python_value_that_starts_later_is_a_risk() {
    let source = "
import json
import os
import iii_sdk
import keystore
from datetime import datetime
from uuid import uuid4
from .own import NAMES, load, make_id
iii = iii_sdk.register_worker()
async def undo(path):
    await store.delete(path)
def rows(path):
    yield store.read(path)
def pick(input):
    return {'id': input['id']}
def select(path):
    return store.select(path)
def name_of(data: dict[str, str] | None):
    name = data.get('name')
    return name
def ids_of(rows: list[str]):
    ids = list(rows)
    return ids
def read(redis):
    name = redis.get('name')
    return name
class Page:
    def __init__(self, id):
        self.id = id
        self.rows = store.select('x1')
class Note:
    def __init__(self, id):
        self.id = id
def save(input):
BODY
    return None
iii.register_function('w::f', save)
";
    let has = [
        (
            "job = {'ok': True}; job['rows'] = store.delete('x1')",
            "return job",
            "job",
        ),
        (
            "job = {}; job.rows = store.delete('x1')",
            "return job",
            "job",
        ),
        (
            "job = {}; job.update(rows=store.delete('x1'))",
            "return job",
            "job",
        ),
        (
            "job = {}; job.update({'rows': store.delete('x1')})",
            "return job",
            "job",
        ),
        (
            "job = {}; job.setdefault('rows', store.delete('x1'))",
            "return job",
            "job",
        ),
        ("job = dict(rows=store.delete('x1'))", "return job", "job"),
        ("job = list([store.delete('x1')])", "return job", "job"),
        ("job = Page('x1')", "return {'rows': job.rows}", "job.rows"),
        ("job = keystore.split('x1')", "return job", "job"),
        (
            "late = keystore.open('x1'); job = late.split('x1')",
            "return job",
            "job",
        ),
        ("job = store.delete('x1')", "return job", "job"),
        ("job = undo('x1')", "return job", "job"),
        ("job = rows('x1')", "return job", "job"),
        ("job = select('x1')", "return job", "job"),
        ("job = load('x1')", "return job", "job"),
        ("job = read(redis)", "return job", "job"),
        (
            "job = (store.read(one) for one in input)",
            "return job",
            "job",
        ),
        ("job = store.delete('x1')", "return {'rows': job}", "job"),
        (
            "job = store.delete('x1')",
            "return None if input else job",
            "job",
        ),
        ("job = store.delete('x1')", "return input or job", "job"),
        ("job = store.delete('x1')", "late = job", "job"),
        ("job = store.delete('x1')", "late = [job]", "job"),
        ("job = store.open('x1')", "return job.rows", "job.rows"),
        ("job = [store.delete('x1')]", "return job[0]", "job[0]"),
        ("late = store.delete('x1'); job = late", "return job", "job"),
        (
            "job = None\n    def start():\n        nonlocal job\n        job = store.delete('x1')\n    start()",
            "return job",
            "job",
        ),
    ];
    let has_none = [
        ("job = input['id']", "return job"),
        ("job = input.get('id')", "return {'id': job}"),
        ("job = input.get('name', '').strip().lower()", "return job"),
        ("job = str(uuid4())", "return job"),
        ("job = json.loads(input['text'])", "return job"),
        ("job = datetime.now().isoformat()", "return job"),
        ("job = pick(input)", "return job"),
        ("job = name_of(input)", "return job"),
        ("job = make_id('x')", "return job"),
        (
            "job = {'id': input['id']}; job['n'] = len(input)",
            "return job",
        ),
        // It reads the rows to the end.
        ("job = list(store.read('x1'))", "return job"),
        ("job = ids_of(input['ids'])", "return job"),
        ("job = Note(input['id'])", "return {'id': job.id}"),
        ("job = NAMES.split(',')", "return job"),
        ("job = os.environ['NAMES'].split(',')", "return job"),
        ("job = ', '.join(input['ids'])", "return job"),
        (
            "job = store.delete('x1')",
            "return None if job is None else 1",
        ),
        ("job = 'x1'", "return {'why': f'{job}', 'job': job}"),
        (
            "job = None\n    def start():\n        nonlocal job\n        job = 'x1'\n    start()",
            "return job",
        ),
        // Another name with the same text.
        (
            "job = None\n    def start():\n        job = store.delete('x1')\n    start()",
            "return job",
        ),
    ];
    let own =
        "def load(id):\n    return store.select(id)\ndef make_id(name):\n    return f'{name}_1'\n";
    let of_second = |before: &str, line: &str| {
        let body = format!("    {before}\n    {line}");
        let found = risks_with("worker.py", source, &body, &[("own.py", own)]);
        let first = source.lines().position(|line| line == "BODY");
        let second = first.expect("BODY") + before.lines().count() + 1;
        let found = found.into_iter();
        let found = found.filter(|risk| risk.line == second as u32 && !risk.is_operation);
        found.map(|risk| risk.what).collect::<Vec<_>>()
    };
    for (before, line, name) in has {
        let expected = format!("`{name}`");
        let found = of_second(before, line);
        assert!(found.contains(&expected), "{before}; {line}: {found:?}");
    }
    for (before, line) in has_none {
        assert_eq!(of_second(before, line), [""; 0], "{before}; {line}");
    }
}

#[test]
fn a_function_of_another_file_is_known_when_no_library_has_its_name() {
    let of_worker = |file: &str, source: &str, body: &str, others: &[(&str, &str)]| {
        let found = risks_with(file, source, body, others);
        let [risk] = &found[..] else {
            panic!("{found:?}");
        };
        !risk.own.is_empty()
    };
    let import =
        |others: &[(&str, &str)]| of_worker("worker.ts", TYPESCRIPT, "discard(path)", others);
    assert!(import(&[(
        "store.ts",
        "export function discard(path) { return path }"
    )]));
    for (name, text) in [
        ("store.ts", "export { discard } from 'sql'"),
        (
            "store.ts",
            "function discard(path) {}\nexport { drop as discard }",
        ),
        ("other.ts", "export function discard(path) {}"),
    ] {
        assert!(!import(&[(name, text)]), "{text}");
    }
    let source = RUST.replace(
        "use std::fs;",
        "use std::fs;\nuse crate::store::discard;\nmod store;",
    );
    let source = source.replace("fn main() {", "fn main() {\n");
    let path = |others: &[(&str, &str)]| of_worker("main.rs", &source, "discard(path);", others);
    assert!(path(&[("store.rs", "pub fn discard(path: &str) {}")]));
    for text in [
        "pub use sql::discard;\npub mod old { pub fn discard(path: &str) {} }",
        "pub use sql::*;\npub mod old { pub fn discard(path: &str) {} }",
    ] {
        assert!(!path(&[("store.rs", text)]), "{text}");
    }
    // `use sql::*` can have it too.
    let source = RUST.replace(
        "use std::fs;",
        "use std::fs;\nuse sql::*;\nmod old { pub fn discard(p: &str) {} }",
    );
    assert!(!of_worker("main.rs", &source, "discard(path);", &[]));
}

#[test]
fn a_python_line_is_known_with_no_call_and_no_code_of_a_library() {
    let source = "
import iii_sdk
iii = iii_sdk.register_worker()
async def save(input):
    job = delete('x1')
    try:
        first(input)
    except OSError as e:
BODY
    return None
iii.register_function('w::f', save)
";
    let bodies: &[(&str, &[&str])] = &[
        (
            "        return {'ok': False, 'error': f'no note: {e}'}",
            &[],
        ),
        ("        raise ValueError(f'no note: {e.code}') from e", &[]),
        ("        raise", &[]),
        (
            "        code = e.code if e.code and not input else None",
            &[],
        ),
        ("        raise StoreError(e)", &["`StoreError(e)`"]),
        (
            "        raise ValueError(store.delete('x1'))",
            &["`store.delete('x1')`"],
        ),
        ("        store.delete('x1')", &["`store.delete('x1')`"]),
        ("        await job", &["`await job`"]),
        ("        return f'{job}'", &["`job`"]),
        ("        with lock: pass", &["`with lock: pass`"]),
        (
            "        with lock:\n            return None",
            &["`with lock:`"],
        ),
        (
            "        for row in rows: pass",
            &["`for row in rows: pass`"],
        ),
        ("        yield from rows", &["`yield from rows`"]),
        (
            "        rows = [row for row in rows]",
            &["`[row for row in rows]`"],
        ),
        ("        tasks >> rows", &["`tasks >> rows`"]),
        ("        del rows['x1']", &["`del rows['x1']`"]),
        ("        e.rows = 1", &["`e.rows = 1`"]),
        ("        code = e in rows", &["`e in rows`"]),
        ("        code = e.code in (1, 2)", &[]),
    ];
    for (body, expected) in bodies {
        let found = risks_in("worker.py", source, body);
        let first = found.first().map(|risk| risk.what.as_str());
        assert_eq!(first, expected.first().copied(), "{body}: {found:?}");
    }
    let body = "        with lock:\n            return None";
    let found = risks_in("worker.py", source, body);
    assert!(
        found.iter().any(|risk| risk.what == "`return None`"),
        "{found:?}"
    );
    // coverage.py counts a statement by its first line.
    let body = "        return {\n            'ok': store.delete('x1'),\n        }";
    let found = risks_in("worker.py", source, body);
    let found: Vec<(u32, &str)> = (found.iter())
        .map(|risk| (risk.line, risk.what.as_str()))
        .collect();
    let call = "`store.delete('x1')`";
    assert_eq!(found, [(9, call), (10, call)]);
    // Code of a library runs on the line: `__bool__`, `__str__`.
    for (body, expected) in [
        ("        code = 1 if job else 2", Some("`job`")),
        ("        if not job: raise", Some("`job`")),
        ("        code = f'{job}'", Some("`job`")),
        ("        code = job == input", Some("`job`")),
        ("        raise ValueError(job)", Some("`job`")),
        ("        code = job is None", None),
        ("        code = 1 if input else 2", None),
    ] {
        let found = risks_in("worker.py", source, body);
        let first = found.first().map(|risk| risk.what.as_str());
        assert_eq!(first, expected, "{body}: {found:?}");
    }
    // Each line of a statement has its lines in the data of coverage.py.
    for (body, name) in [
        (
            "        return (\n            job\n            if e else None)",
            "`job`",
        ),
        (
            "        await (\n            job\n            if e else None)",
            "`job`",
        ),
        (
            "        for row in (\n            job\n            if e else []): pass",
            "`job`",
        ),
        (
            "        rows = await e.all()\n        await (e or\n            rows)",
            "`rows`",
        ),
    ] {
        let found = risks_in("worker.py", source, body);
        let place = body
            .lines()
            .position(|line| line.trim() == name.trim_matches('`'));
        let place = place
            .or(body.lines().count().checked_sub(1))
            .expect("a line") as u32;
        let first = source
            .lines()
            .position(|line| line.trim() == "BODY")
            .expect("BODY") as u32;
        let is_it = |risk: &Risk| risk.line == first + 1 + place && risk.what == name;
        assert!(found.iter().any(is_it), "{body}: {found:?}");
    }
    // Another thing has the name of the exception.
    let own = source.replace(
        "import iii_sdk",
        "import iii_sdk\nfrom store import ValueError",
    );
    let found = risks_in("worker.py", &own, "        raise ValueError(e)");
    assert_eq!(found[0].what, "`ValueError(e)`");
}

#[test]
fn a_go_line_is_known_with_no_call_and_no_channel() {
    let source = "package main

import (
\t\"errors\"
\t\"fmt\"
)

func save(ctx context.Context, in In) (any, error) {
\tif err := first(); err != nil {
BODY
\t}
\treturn nil, nil
}
func main() {
\tclient.RegisterFunction(\"w::f\", save)
}
";
    let bodies: &[(&str, &[&str])] = &[
        ("return nil, err", &[]),
        ("return nil, fmt.Errorf(\"no note: %w\", err)", &[]),
        (
            "return Out{Error: \"no note\"}, errors.New(\"no note\")",
            &[],
        ),
        (
            "if e, ok := err.(*StoreError); ok && e.Code == 4 { return nil, e }",
            &[],
        ),
        ("count = -count + 1", &[]),
        (
            "return nil, fmt.Errorf(\"%w\", store.Delete(id))",
            &["`store.Delete(id)`"],
        ),
        ("store.Delete(id)", &["`store.Delete(id)`"]),
        ("jobs <- id", &["`jobs <- id`"]),
        ("<-done", &["`<-done`"]),
        ("go undo(id)", &["`go undo(id)`"]),
        ("defer undo(id)", &["`defer undo(id)`"]),
        (
            "defer mu.Unlock(); return nil, err",
            &["`defer mu.Unlock()`"],
        ),
        (
            "for range rows { count++ }",
            &["`for range rows { count++ }`"],
        ),
        ("select { case <-done: }", &["`select { case <-done: }`"]),
        (
            "fmt := store; return nil, fmt.Errorf(\"x\")",
            &["`fmt.Errorf(\"x\")`"],
        ),
    ];
    for (body, expected) in bodies {
        let found = risks_in("main.go", source, body);
        let first = found.first().map(|risk| risk.what.as_str());
        assert_eq!(first, expected.first().copied(), "{body}: {found:?}");
    }
}

/// A `defer` runs code of a library at the `return`, which shows no line of it.
#[test]
fn a_go_return_after_a_defer_is_a_risk() {
    let source = "package main

func finish(tx Tx) { tx.Rollback() }
func save(ctx context.Context, in In) (any, error) {
BODY
}
func main() {
\tclient.RegisterFunction(\"w::f\", save)
}
";
    let has = |source: &str, body: &str| {
        let found = risks_in("main.go", source, &format!("{body}\nreturn nil, err"));
        found.iter().any(|risk| risk.what == "`return nil, err`")
    };
    for (body, is_one) in [
        ("defer undo(id)", true),
        ("defer tx.Rollback()", true),
        ("defer mu.Unlock()", false),
        // The lines of the closure count by themselves, but a rollback does nothing after a commit.
        ("defer func() { count++ }()", false),
        ("defer func() { store.Delete(id) }()", false),
        ("defer func() { _ = tx.Rollback(ctx) }()", true),
        ("defer func() { if !done { tx.Rollback() } }()", true),
        ("defer func() { finish(tx) }()", true),
        (
            "defer func(undo func() error) { undo() }(tx.Rollback)",
            true,
        ),
        (
            "undo := func() { tx.Rollback() }\ndefer func() { undo() }()",
            true,
        ),
        ("defer func() { db.ExecContext(ctx, `rollback;`) }()", true),
        // The same for the other ends of a value: the second call does nothing.
        ("defer func() { _ = w.Close() }()", true),
        (
            "defer func() { if err := w.Close(); err != nil { count++ } }()",
            true,
        ),
        ("defer func() { _ = w.Flush() }()", true),
        ("defer func() { txn.Discard() }()", true),
        ("defer func() { _ = session.AbortTransaction(ctx) }()", true),
        ("defer func() { session.EndSession(ctx) }()", true),
        ("defer func() { _ = res.Body.Close() }()", false),
        (
            "defer func() { io.Copy(io.Discard, res.Body); res.Body.Close() }()",
            false,
        ),
        (
            "defer func() { io.Copy(ioutil.Discard, res.Body); use(slog.DiscardHandler) }()",
            false,
        ),
        ("defer func() { took = span.End.Sub(span.Start) }()", false),
        ("defer func() { io.Close() }()", true),
        ("defer func() { page.End.Flush() }()", true),
        ("defer func(end func()) { end() }(txn.Discard)", true),
        ("defer func() { page.Endpoints = nil }()", false),
        ("defer func() { count += res.Closed }()", false),
        // The answer is read. Another `Close` can write.
        ("defer res.Body.Close()", false),
        ("defer res.Close()", true),
        ("defer body.Close()", true),
        ("defer res.Body.Flush()", true),
        ("defer res.Body().Close()", true),
        (
            "ctx, cancel := context.WithTimeout(ctx, 1)\ndefer cancel()",
            false,
        ),
        (
            "ctx, cancel := context.WithCancel(ctx)\ncancel = undo\ndefer cancel()",
            true,
        ),
        (
            "ctx, cancel := context.WithCancel(ctx)\nselect {\ncase cancel = <-ends:\n}\ndefer cancel()",
            true,
        ),
        (
            "defer cancel()\nfunc() { ctx, cancel := context.WithCancel(ctx); use(ctx, cancel) }()\nvar cancel = undo",
            true,
        ),
    ] {
        assert_eq!(has(source, body), is_one, "{body}");
    }
    // The body of an answer is not the `Hub` of the worker, which has a `Close` too.
    let hub = format!("{source}func (h *Hub) Close() error {{ return h.conn.Close() }}\n");
    for (body, is_one) in [
        ("defer func() { _ = res.Body.Close() }()", false),
        ("defer func() { _ = h.Close() }()", true),
        ("defer func() { res.Body.Close(); h.Close() }()", true),
    ] {
        assert_eq!(has(&hub, body), is_one, "{body}");
    }
    for (body, is_one) in [
        ("Body io.WriteCloser", true),
        ("Head, Body *gzip.Writer", true),
        ("Body", true),
        ("*Body", true),
        ("Body io.ReadCloser", false),
        ("Body string", false),
        ("Body []byte", false),
        ("Head io.WriteCloser", false),
    ] {
        let source = format!("{source}type Page struct {{\n\t{body}\n}}\n");
        for end in [
            "defer res.Body.Close()",
            "defer func() { _ = res.Body.Close() }()",
        ] {
            assert_eq!(has(&source, end), is_one, "{body}: {end}");
        }
    }
}

/// The end of a transaction, or of a temporary file, runs code that has no line there.
#[test]
fn a_line_that_leaves_a_block_with_a_guard_of_a_library_is_a_risk() {
    let begin = "let mut tx = self.client.begin();";
    for (body, expected) in [
        ("return Err(bad);", "`return Err(bad)`"),
        ("bail!(\"no\");", "`bail!(\"no\")`"),
        ("bad?;", "`bad?`"),
    ] {
        let first = risks_in("src/main.rs", RUST, body);
        assert!(!first.iter().any(|risk| risk.what == expected), "{first:?}");
        for guard in [begin, "let file = tempfile::NamedTempFile::new();"] {
            let with = format!("{guard}\n{body}");
            let found = risks_in("src/main.rs", RUST, &with);
            assert!(
                found.iter().any(|risk| risk.what == expected),
                "{with}: {found:?}"
            );
        }
        let after = format!("{{ {begin} }}\n{body}");
        let found = risks_in("src/main.rs", RUST, &after);
        assert!(!found.iter().any(|risk| risk.what == expected), "{found:?}");
        // A type of the worker, with nothing of a library in it.
        for (field, is_one) in [("u64", false), ("sql::Transaction", true)] {
            let page = format!(
                "struct Page {{ of: {field} }}\nimpl Page {{ fn begin() -> Self {{ page() }} }}\n{RUST}"
            );
            let body = format!("let page = Page::begin();\n{body}");
            let found = risks_in("src/main.rs", &page, &body);
            let has = found.iter().any(|risk| risk.what == expected);
            assert_eq!(has, is_one, "{field}: {found:?}");
        }
    }
}

/// `if let` and `while let` hold a value to the end of their block, and a `break` leaves only the
/// blocks in its loop.
#[test]
fn a_guard_of_a_library_ends_with_its_block() {
    let begin = "self.client.begin()";
    let bodies = [
        ("if let Ok(tx) = BEGIN { LEAVE }", "bad?;", true),
        ("if bad && let Ok(tx) = BEGIN { LEAVE }", "bad?;", true),
        ("while let Some(tx) = BEGIN { LEAVE }", "break;", true),
        ("if let Ok(tx) = BEGIN { undo(tx); }\nLEAVE", "bad?;", false),
        (
            "if let Ok(tx) = BEGIN { undo(tx); } else { LEAVE }",
            "bad?;",
            false,
        ),
        ("loop { let tx = BEGIN; LEAVE }", "break;", true),
        ("loop { let tx = BEGIN; LEAVE }", "continue;", true),
        ("let tx = BEGIN;\nloop { LEAVE }", "break;", false),
        ("let tx = BEGIN;\nloop { LEAVE }", "bad?;", true),
        (
            "'all: loop { let tx = BEGIN; loop { LEAVE } }",
            "break;",
            false,
        ),
        (
            "'all: loop { let tx = BEGIN; loop { LEAVE } }",
            "break 'all;",
            true,
        ),
    ];
    for (body, leave, is_one) in bodies {
        let body = body.replace("BEGIN", begin).replace("LEAVE", leave);
        let found = risks_in("src/main.rs", RUST, &body);
        let what = format!("`{}`", leave.trim_end_matches(';'));
        let has = found.iter().any(|risk| risk.what == what);
        assert_eq!(has, is_one, "{body}: {found:?}");
    }
    for begin in ["begin_transaction", "unchecked_transaction"] {
        let body = format!("let tx = self.client.{begin}();\nreturn Err(bad);");
        let found = risks_in("src/main.rs", RUST, &body);
        let has = found.iter().any(|risk| risk.what == "`return Err(bad)`");
        assert!(has, "{body}: {found:?}");
    }
}

/// The path says which one of two types with one name the line makes.
#[test]
fn a_type_of_the_worker_is_no_guard_when_a_library_has_its_name() {
    let own =
        "pub struct Page { at: u64 }\nimpl Page { pub fn begin() -> Self { Self { at: 1 } } }";
    let taken = "use sql::Page;\npub fn len(page: &Page) -> usize { 1 }";
    let given = "pub use sql::Page;";
    for (import, pages, rows, is_one) in [
        ("use crate::pages::Page;", own, taken, false),
        ("use crate::pages::{self, Page};", own, taken, false),
        ("use crate::pages::Page;", given, taken, true),
        ("use crate::rows::Page;", own, given, true),
        ("use sql::Page;", own, taken, true),
        ("use sql::*;", own, taken, true),
    ] {
        let uses = format!("use std::fs;\n{import}\nmod pages;\nmod rows;");
        let source = RUST.replacen("use std::fs;", &uses, 1);
        let body = "let page = Page::begin();\nreturn Err(bad);";
        let others = [
            (
                "Cargo.toml",
                "[package]\nname = \"notes\"\nedition = \"2024\"\n",
            ),
            ("src/pages.rs", pages),
            ("src/rows.rs", rows),
        ];
        let found = risks_with("src/main.rs", &source, body, &others);
        let has = found.iter().any(|risk| risk.what == "`return Err(bad)`");
        assert_eq!(has, is_one, "{import} {pages} {rows}: {found:?}");
    }
}

#[test]
fn a_function_of_c_is_no_value() {
    let bodies: [(&str, &[&str]); 5] = [
        ("unsafe { PQexec(path) };", &["PQexec"]),
        ("ffi::SSL_write(path);", &["ffi::SSL_write"]),
        ("let page = Page(path);", &[]),
        ("let page = Some(path);", &[]),
        ("unsafe { Some(path) };", &[]),
    ];
    check("src/main.rs", RUST, &bodies);
}

/// The places of the code that runs with no call, with the lines of each one.
fn implicit_in(file: &str, source: &str) -> Vec<(u32, String, usize)> {
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(folder.path().join(file), source).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    let places = scan.implicit.get(file).cloned().unwrap_or_default();
    let places = places.into_iter();
    places
        .map(|one| (one.line, one.what, one.own.len()))
        .collect()
}

#[test]
fn code_that_runs_with_no_call_is_known() {
    let rust = "
use std::fs::remove_file;
trait Save { fn save(&self); }
struct Undo(String);
impl Undo { fn new(path: String) -> Self { Undo(path) } }
impl Save for Undo { fn save(&self) {} }
trait Display {}
impl std::fmt::Display for Undo {
    fn fmt(&self, to: &mut Formatter) -> Result { discard(&self.0); to.write_str(&self.0) }
}
impl Drop for Undo { fn drop(&mut self) { discard(&self.0); } }
fn discard(path: &str) { remove_file(path).ok(); }
#[derive(Clone, serde::Serialize)]
struct Note(String);
#[derive(Clone, Saved)]
struct Other(String);
make_impl!(Other);
impl tracing::field::Visit for Undo { fn record(&mut self) { discard(&self.0); } }
macro_rules! shown { ($name:ident) => { impl std::fmt::Debug for $name {} } }
#[cfg(test)]
mod tests { impl Drop for Note { fn drop(&mut self) {} } }
";
    let place = |line, what: &str, bodies| (line, what.to_string(), bodies);
    assert_eq!(
        implicit_in("main.rs", rust),
        [
            place(9, "`Display` of `Undo`", 1),
            place(19, "`Debug` in `shown!`", 0),
        ]
    );
    // The code that it calls has its risks too, also when no function calls it. So has the code that
    // reads the parts of a log, at 18.
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(folder.path().join("main.rs"), rust).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    let lines: BTreeSet<u32> = scan.risks["main.rs"].iter().map(|risk| risk.line).collect();
    assert_eq!(lines, BTreeSet::from([9, 12, 18]));

    let typescript = "
class Note {
  get text() { return load(this.id) }
  toString() { return this.id }
  save() { store.set(this.id) }
}
const lazy = { then(done) { store.get(done) }, value: 1 }
const seen = new Proxy(lazy, {})
Object.defineProperty(lazy, 'x', { value: 1 })
class Box { [inspect.custom]() { return load(this.id) } }
const box = { [util.inspect.custom]: () => load(1), [key]: load }
";
    assert_eq!(
        implicit_in("main.ts", typescript),
        [
            place(3, "`text`", 1),
            place(4, "`toString`", 1),
            place(7, "`then`", 1),
            place(8, "`Proxy`", 0),
            place(9, "`defineProperty`", 0),
            place(10, "`[inspect.custom]`", 1),
            place(11, "`[util.inspect.custom]`", 1),
        ]
    );
    let python = "
class Note:
    def __init__(self): self.id = 1
    def __eq__(self, other): return load(self) == load(other)
    @property
    def text(self): return load(self)
    def save(self): store.set(self)
";
    assert_eq!(
        implicit_in("main.py", python),
        [place(4, "`__eq__`", 1), place(6, "`text`", 1)]
    );
    let go = "package main
func (n Note) String() string { return load(n) }
func (n Note) Save() { store.Set(n) }
func (n Note) Unwrap() error { return load(n) }
";
    assert_eq!(
        implicit_in("main.go", go),
        [place(2, "`String`", 1), place(4, "`Unwrap`", 1)]
    );
}

/// A fault does not hide one operation with its type. With another argument, it can do another thing.
#[test]
fn an_operation_with_its_type_is_in_the_list() {
    let source = RUST.replace("BODY", "remove_file(path).await.fx::<Delete<Data>>()?;");
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(folder.path().join("main.rs"), &source).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    let of = scan.risks["main.rs"]
        .iter()
        .filter(|risk| risk.is_operation);
    assert_eq!(
        of.map(|risk| &risk.what).collect::<Vec<_>>(),
        ["remove_file"]
    );
}

/// A task local has no first value: only the closure runs, and its lines are read where they are.
#[test]
fn a_task_local_gives_its_value_to_a_closure_of_the_worker() {
    let source = |head: &str, body: &str| {
        format!(
            "use std::cell::RefCell;
{head}
fn save(kept: &RefCell<Option<String>>) {{ store.write(kept); }}
fn main() {{
    client.register_function(\"w::f\", RegisterFunction::new(|input: In| {{
{body}
        Ok(())
    }}));
}}
"
        )
    };
    let tokio = "tokio::task_local! {
    /// The last answer.
    static LAST: RefCell<Option<String>>;
    pub static OPEN: Store;
}";
    let set = "let _ = LAST.try_with(|slot| { *slot.borrow_mut() = Some(name.to_string()); });";
    let risks = |head: &str, body: &str| {
        let source = source(head, body);
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::write(folder.path().join("main.rs"), &source).expect("write");
        let at = source.find(body).expect("the body");
        let first = source[..at].lines().count() as u32 + 1;
        let lines = first..first + body.lines().count() as u32;
        let scan = scan(folder.path(), None).expect("the scan");
        let found = scan.risks["main.rs"].iter();
        let found = found.filter(|risk| lines.contains(&risk.line) && !risk.is_operation);
        found.map(|risk| risk.what.clone()).collect::<Vec<_>>()
    };
    let none: [&str; 0] = [];
    assert_eq!(risks(tokio, set), none);
    // As a worker keeps an answer for one request: `borrow_mut` can only panic, and changes a flag.
    let kept = "tokio::task_local! {
    static KEPT: RefCell<Option<(String, Arc<Vec<Note>>)>>;
}
struct Note { text: String }";
    let keep = "    let _ = KEPT.try_with(|slot| {
        *slot.borrow_mut() = Some((input.id.to_string(), notes));
    });";
    assert_eq!(risks(kept, keep), none);
    let forget = "    let _ = KEPT.try_with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|(id, _)| id == name) {
            *slot = None;
        }
    });";
    assert_eq!(risks(kept, forget), none);
    let read = "let one = LAST.with(|slot| slot.borrow().is_some());";
    assert_eq!(risks(tokio, read), none);
    let imported = tokio.replace("tokio::task_local", "use tokio::task_local;\ntask_local");
    assert_eq!(risks(&imported, set), none);
    for (head, body, expected) in [
        // The closure acts, or it is a function, or the value is no `RefCell` of `std`.
        (tokio, "LAST.with(|slot| store.del(slot));", ".del"),
        (tokio, "LAST.with(save);", "save"),
        (
            tokio,
            "OPEN.with(|store| store.borrow_mut().del(1));",
            ".del",
        ),
        // It can run a whole request.
        (
            tokio,
            "LAST.sync_scope(RefCell::new(None), || 1);",
            ".sync_scope",
        ),
    ] {
        let found = risks(head, body);
        assert!(
            found.iter().any(|what| what.contains(expected)),
            "{body}: {found:?}"
        );
    }
    for head in [
        // The first use runs the first value.
        "thread_local! { static LAST: RefCell<Option<String>> = store.open(); }",
        "macro_rules! task_local { () => {} }\ntask_local! { static LAST: RefCell<Option<String>>; }",
        "logs::task_local! { static LAST: RefCell<Option<String>>; }",
        "mod old { tokio::task_local! { static LAST: RefCell<Option<String>>; } }\nuse kept::*;",
    ] {
        let found = risks(head, set);
        assert!(
            found.contains(&".try_with".to_string()),
            "{head}: {found:?}"
        );
    }
}

/// The type says what the calls of its chain do, and not what a call in their arguments does.
#[test]
fn a_call_with_a_type_and_the_ones_before_it_are_typed() {
    let python = "
import iii_sdk
iii = iii_sdk.register_worker()
def save(input):
BODY
iii.register_function('w::f', save)
";
    let go = "package main

func save(ctx context.Context, in In) (any, error) {
BODY
\treturn nil, nil
}
func main() {
\tclient.RegisterFunction(\"w::f\", save)
}
";
    let table: [(&str, &str, &str, &[&str]); 4] = [
        (
            "src/main.rs",
            RUST,
            "let up = self.client.get(self.client.key()).send().await.fx::<Connect<Other>>()?;",
            &[".get", ".send"],
        ),
        (
            "worker.ts",
            TYPESCRIPT,
            "const up = await query.get(query.key()).send() satisfies Fx<Connect<Other>>",
            &[".get", ".send"],
        ),
        (
            "worker.py",
            python,
            "    up = fx[Connect[Other]](store.get(store.key()).send())",
            &[
                "`store.get(store.key())`",
                "`store.get(store.key()).send()`",
            ],
        ),
        (
            "main.go",
            go,
            "\tup := fx.Do[Connect[Other]](store.Get(store.Key()).Send())",
            &[
                "`store.Get(store.Key())`",
                "`store.Get(store.Key()).Send()`",
            ],
        ),
    ];
    for (file, source, body, typed) in table {
        let found = risks_in(file, source, body);
        let of = |name: &str| {
            found
                .iter()
                .filter(|risk| risk.what == name)
                .collect::<Vec<_>>()
        };
        for name in typed {
            let its = of(name);
            assert!(
                !its.is_empty() && its.iter().all(|risk| risk.typed.is_some()),
                "{found:?}"
            );
        }
        let is_key = |risk: &&Risk| {
            risk.what
                .to_lowercase()
                .trim_matches('`')
                .ends_with("key()")
        };
        let is_key = |risk: &&Risk| risk.what == ".key" || is_key(risk);
        let keys: Vec<&Risk> = found.iter().filter(is_key).collect();
        assert!(
            !keys.is_empty() && keys.iter().all(|risk| risk.typed.is_none()),
            "{file}: {found:?}"
        );
    }
}

/// The lines of an own function say what a call of it does, so its risks are in the list too.
#[test]
fn the_code_of_each_own_call_is_read() {
    let rust = RUST.replace(
        "BODY",
        "let undo = |path: &str| clean_up(path); self.discard(path).ok(); undo(path);",
    );
    let typescript = TYPESCRIPT.replace("BODY", "await undo(query)");
    for (file, source) in [("main.rs", rust), ("main.ts", typescript)] {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::write(folder.path().join(file), &source).expect("write");
        let scan = scan(folder.path(), None).expect("the scan");
        let all = scan.risks[file].iter();
        let own: Vec<_> = all.clone().flat_map(|risk| &risk.own).collect();
        assert!(!own.is_empty(), "{file}: {:?}", scan.risks);
        for (_, first, last) in own {
            let mut inside = all
                .clone()
                .filter(|risk| (*first..=*last).contains(&(risk.line as usize)));
            assert!(inside.next().is_some(), "{file}:{first}-{last}: {all:?}");
        }
    }
}

const TYPES: &str = r#"
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use iii_sdk::{RegisterFunction, register_worker};
use rows::Rows;
use serde_json::Value;

struct Note { text: String, parent: Option<String> }
struct Guard { path: String }
impl Drop for Guard { fn drop(&mut self) { std::fs::remove_file(&self.path); } }
struct Notes(Vec<Note>);
impl Notes {
    fn len(&self) -> usize { std::fs::remove_file("len"); self.0.len() }
    fn all(&self) -> &Vec<Note> { &self.0 }
}
enum Page { Rows(Vec<String>), More { rows: Vec<String> } }
struct Store {
    rows: Vec<String>,
    held: Vec<Guard>,
    by_name: HashMap<String, Note>,
    client: Client,
    notes: Notes,
    lock: std::sync::Mutex<Vec<String>>,
    later: tokio::sync::Mutex<HashMap<String, u32>>,
}
impl Store {
    async fn save(&mut self, all: Vec<Row>, value: Value, map: &mut BTreeMap<String, u32>, page: Page, path: &str) -> Result<(), Error> {
BODY
        Ok(())
    }
}
fn is_old(name: &String) -> bool { std::fs::remove_file(name).is_ok() }
async fn run(store: Store) { store.save(rows(), value(), &mut map(), page(), "x1").await }
fn main() {
    let iii = register_worker("ws://x", Default::default());
    iii.register_function("w::f", RegisterFunction::new_async(run));
}
"#;

#[test]
fn a_method_of_a_type_that_the_scan_knows_only_changes_a_value() {
    let bodies: [(&str, &[&str]); 39] = [
        ("let n = self.rows.len() + all.len();", &[]),
        ("let n = self.client.len();", &[".len"]),
        ("let n = other().len();", &["other", ".len"]),
        ("self.rows.push(path.to_string());", &[]),
        ("self.rows.clear();", &[]),
        // Each guard has a `Drop`.
        ("self.held.clear();", &[".clear"]),
        (
            "let mut held = Some(std::sync::Mutex::new(guard)); held.take();",
            &[".take"],
        ),
        ("let mut held = Some(1); held.take();", &[]),
        ("let old = self.by_name.remove(path);", &[]),
        (
            "let text = self.by_name.get(path).map(|note| note.text.len());",
            &[],
        ),
        (
            "let n = self.notes.all().iter().filter(|note| note.parent.is_some()).count();",
            &[],
        ),
        (
            "let is = value.get(\"a\").and_then(Value::as_str).is_some_and(|a| !a.is_empty());",
            &[],
        ),
        (
            "let is = value[\"a\"].as_array().map(Vec::len).unwrap_or_default();",
            &[],
        ),
        ("let n = map.values().sum::<u32>();", &[]),
        ("for (name, n) in map.iter() { count += n; }", &[]),
        ("for (name, n) in map { count += *n; }", &[]),
        (
            "for row in self.client.rows() { count += 1; }",
            &["`for row in self.client.rows() { count +=..`", ".rows"],
        ),
        (
            "let first = self.rows.iter().find(rows::is_new);",
            &["rows::is_new"],
        ),
        (
            "let first = self.rows.iter().map(|row| self.client.del(row)).next();",
            &[".del"],
        ),
        (
            "let all: Vec<_> = self.rows.iter().zip(self.client.rows()).collect();",
            &[".zip", ".rows"],
        ),
        (
            "let all: Vec<_> = self.rows.iter().zip(all.iter()).collect();",
            &[],
        ),
        (
            "match page { Page::Rows(rows) => rows.len(), Page::More { rows } => rows.len() };",
            &[],
        ),
        (
            "let Page::Rows(rows) = page else { return Ok(()) }; let n = rows.len();",
            &[],
        ),
        (
            "match &value { Value::Array(all) => all.len(), Value::Object(all) => all.len(), _ => 0 };",
            &[],
        ),
        (
            "let rows = self.lock.lock().unwrap(); let n = rows.len();",
            &[],
        ),
        ("let n = self.later.lock().await.len();", &[]),
        ("let guard = self.client.lock();", &[]),
        ("let guard = self.client.lock().await;", &[".lock"]),
        ("let lock = self.client.lock(path);", &[".lock"]),
        ("let n = std::cmp::max(self.rows.len(), 1);", &[]),
        ("tracing::info!(n = self.rows.len(), \"saved\");", &[]),
        (
            "tracing::info!(n = self.client.len(), \"saved\");",
            &[".len"],
        ),
        ("let n = self.count.fetch_add(1, Ordering::Relaxed);", &[]),
        ("self.client.store(path);", &[".store"]),
        ("self.client.swap(path, 1);", &[".swap"]),
        (
            "let mut to = url::Url::parse(path).unwrap(); let _ = to.set_password(None);",
            &[],
        ),
        (
            "let mut to = lib::Url::parse(path).unwrap(); let _ = to.set_password(None);",
            &["lib::Url::parse", ".set_password"],
        ),
        // It asks the network for the name.
        (
            "let to = url::Url::parse(path).unwrap(); let all = to.socket_addrs(|| None);",
            &[".socket_addrs"],
        ),
        ("self.client.set_username(path);", &[".set_username"]),
    ];
    check("src/main.rs", TYPES, &bodies);
}

/// The code that takes the logs runs in each log line.
#[test]
fn a_log_line_can_do_what_takes_the_logs() {
    let body = "warn!(%path, \"no note\");";
    let with = |code: &str| {
        let source = format!("{RUST}\n{code}\n");
        let found = risks_in("src/main.rs", &source, body);
        let found = found.into_iter().map(|risk| (risk.what, risk.own.len()));
        found.collect::<Vec<_>>()
    };
    for code in [
        "fn logs() { tracing_subscriber::fmt().with_env_filter(filter()).init(); }",
        "fn logs() { tracing_subscriber::registry().with(tracing_opentelemetry::layer()).init(); }",
        "#[cfg(test)]\nmod tests { fn logs() { tracing_subscriber::fmt().with_writer(file()).init(); } }",
        "#[cfg(test)]\nmod tests { impl<S> Layer<S> for Audit { fn on_event(&self) { save(); } } }",
        "struct Catalog; fn read() { Catalog::new(); }",
        "fn logs() { registry().with(layer().with_filter(filter_fn(is_ours))).init(); }",
        "impl Display for Audit { fn fmt(&self) {} }",
        "impl Accounts { fn set_default(&self) {} }\nfn read(of: Accounts) { of.set_default(); }",
        "use store::set_default;\nfn read() { set_default(); }",
    ] {
        assert_eq!(with(code), [], "{code}");
    }
    let not_known = [("warn!".to_string(), 0)];
    for code in [
        "fn logs() { tracing_subscriber::fmt().with_writer(file()).init(); }",
        "fn logs() { log::set_boxed_logger(Box::new(Audit)); }",
        "fn logs() { registry().with(layer().map_writer(move |out| out.and(file))).init(); }",
        "fn logs() { fmt().map_event_format(|format| { save(); format }).init(); }",
        "fn logs() { fmt().fmt_fields(debug_fn(|out, field, value| save())).init(); }",
        "fn logs() { let writer = tracing_appender::rolling::daily(\"x\", \"y\"); }",
        "use tracing_loki as loki;",
        "fn logs() { let _on = tracing::subscriber::set_default(Audit); }",
        "use tracing::subscriber;\nfn logs() { let _on = subscriber::set_default(Audit); }",
        "use tracing::subscriber::set_default;\nfn logs() { let _on = set_default(Audit); }",
        "use tracing::dispatcher::*;\nfn logs() { let _on = set_default(&audit()); }",
        "use tracing::subscriber::{set_default as keep};\nfn logs() { let _on = keep(Audit); }",
        "use tracing::*;\nfn logs() { let _on = subscriber::set_default(Audit); }",
        "impl<S> Layer<S> for Audit { make_methods!(); }",
    ] {
        assert_eq!(with(code), not_known, "{code}");
    }
    for code in [
        "impl<S> Layer<S> for Audit { fn on_event(&self) { std::fs::write(PATH, \"\"); } }",
        "use tracing::Subscriber as Takes; impl Takes for Audit { fn event(&self) { save(); } }",
        "impl log::Log for Audit { fn log(&self) { save(); } }",
        "impl<S> layer::Filter<S> for Audit { fn enabled(&self) -> bool { save(); true } }",
    ] {
        assert_eq!(with(code), [("warn!".to_string(), 1)], "{code}");
    }
}

/// The same for the `console` of JavaScript.
#[test]
fn a_console_that_the_worker_changes_can_do_anything() {
    let risks = |code: &str| {
        let others = [("logs.ts", code)];
        let found = risks_with("worker.ts", TYPESCRIPT, "console.log('down')", &others);
        found.into_iter().map(|risk| risk.what).collect::<Vec<_>>()
    };
    for code in [
        "console.log = (...all) => appendFileSync(file, String(all))",
        "console['log'] = keep",
        "Object.assign(console, mine)",
        "const out = console\nout.log = keep",
        "globalThis.console = mine",
        "process.stdout.write = keep",
    ] {
        assert_eq!(risks(code), [".log"], "{code}");
    }
    for code in [
        "console.log('up')",
        "state.log = keep",
        "process.stdout.write(text)",
    ] {
        assert_eq!(risks(code), [""; 0], "{code}");
    }
}

#[test]
fn a_method_of_the_worker_has_the_lines_of_its_function() {
    let bodies: [(&str, &[u32]); 6] = [
        ("let n = self.notes.len();", &[13]),
        ("warn!(n = self.notes.len());", &[13]),
        (
            "let first = self.rows.iter().find(|row| is_old(row));",
            &[32],
        ),
        ("let n = self.rows.iter().filter(is_old).count();", &[32]),
        ("let n = self.rows.len();", &[]),
        ("let n = self.notes.all().len();", &[14]),
    ];
    for (body, expected) in bodies {
        let found = risks_in("src/main.rs", TYPES, body);
        let own = found.iter().flat_map(|risk| &risk.own);
        let lines: Vec<u32> = own.map(|(_, first, _)| *first as u32).collect();
        assert_eq!(lines, expected, "{body}: {found:?}");
    }
}

/// `Vec`, `String` and `len` are not the ones of `std` when the worker has its own.
#[test]
fn a_name_of_std_that_the_worker_gives_to_another_thing_is_not_known() {
    let more = [
        ("use rows::Vec;", "let n = self.rows.len();", ".len"),
        (
            "struct String; impl String { fn new() -> Self { del() } }",
            "let n = self.rows[0].len();",
            ".len",
        ),
        (
            "trait Size { fn len(&self); } impl<T> Size for T { fn len(&self) { del(); } }",
            "let n = self.rows.len();",
            ".len",
        ),
        (
            "trait Size { fn len(&self); } impl Size for std::vec::Vec<Row> { fn len(&self) { del(); } }",
            "let n = all.len();",
            ".len",
        ),
    ];
    for (item, body, what) in more {
        let source = format!("{TYPES}\n{item}\n");
        let found = risks_in("src/main.rs", &source, body);
        assert!(
            found.iter().any(|risk| risk.what == what),
            "{item}: {found:?}"
        );
    }
}

#[test]
fn an_open_with_its_type_is_one_operation() {
    let bodies: [(&str, &[&str]); 5] = [
        (
            "let f = std::fs::File::open(path).fx::<Read<Notes>>()?;",
            &[],
        ),
        (
            "let f = OpenOptions::new().append(true).open(path).fx::<Write<Notes>>()?;",
            &[],
        ),
        (
            "let mut o = OpenOptions::new(); o.append(true); let f = o.open(path).fx::<Write<Notes>>()?;",
            &[],
        ),
        (
            "let f = OpenOptions::new().append(true).open(path)?;",
            &[".open"],
        ),
        (
            "let f = self.client.open(path).fx::<Write<Notes>>()?;",
            &[".open"],
        ),
    ];
    check("src/main.rs", TYPES, &bodies);
}

/// The operations on the lines of `body`, by their texts.
fn operations_in(source: &str, body: &str) -> Vec<String> {
    let folder = tempfile::tempdir().expect("a folder");
    let first = source.lines().position(|line| line.trim() == "BODY");
    let first = first.expect("BODY") as u32 + 1;
    std::fs::write(folder.path().join("main.rs"), source.replace("BODY", body)).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    let risks = scan.risks["main.rs"].iter();
    let risks = risks.filter(|risk| risk.is_operation && risk.line == first);
    risks.map(|risk| risk.what.clone()).collect()
}

#[test]
fn an_assignment_ends_the_life_of_the_value_before_it() {
    let bodies: [(&str, &[&str]); 15] = [
        ("self.held = Vec::new();", &["`self.held = ..`"]),
        ("self.client = other();", &["`self.client = ..`"]),
        ("self.held[0] = guard();", &["`self.held[0] = ..`"]),
        (
            "let old = &mut self.held; *old = Vec::new();",
            &["`*old = ..`"],
        ),
        // Its old value goes away at the end of the function too.
        ("let mut guard = first(); guard = second();", &[]),
        // No part of the value has a `Drop`.
        ("self.rows = Vec::new();", &[]),
        ("self.rows[0] = path.to_string();", &[]),
        ("self.count = 3;", &[]),
        ("self.path = format!(\"{path}/x\");", &[]),
        ("self.open = true;", &[]),
        ("self.count += 1;", &[]),
        ("self.by_name.clear();", &[]),
        (
            "(self.count, self.open) = (first.saturating_add(1), true);",
            &["`(self.count, self.open) = ..`"],
        ),
        ("(self.rows, self.by_name) = both;", &[]),
        ("self.count = self.count.saturating_add(1);", &[]),
    ];
    for (body, expected) in bodies {
        assert_eq!(operations_in(TYPES, body), expected, "{body}");
    }
}

#[test]
fn a_function_ends_the_life_of_what_it_gets() {
    let called = TYPES.replace("BODY", "Store::close(path);");
    let source = format!("{called}\nimpl Store {{\nBODY\n}}\n");
    let heads: [(&str, &[&str]); 9] = [
        ("fn close(self, path: &str)", &["the end of `self`"]),
        ("fn close(mut self, path: &str)", &["the end of `mut self`"]),
        (
            "fn close(path: &str, guard: Guard)",
            &["the end of `guard: Guard`"],
        ),
        (
            "fn close(path: &str, all: Option<Vec<Guard>>)",
            &["the end of `all: Option<Vec<Guard>>`"],
        ),
        ("fn close(&self, path: &str, guard: &Guard)", &[]),
        ("fn close(path: String, note: Note)", &[]),
        ("fn close(path: String, guard: Option<&Guard>)", &[]),
        ("fn close(path: String, all: Vec<Note>)", &[]),
        ("fn close(path: String, make: impl Fn(Guard) -> Guard)", &[]),
    ];
    for (head, expected) in heads {
        let body = format!("{head} {{ path.len(); }}");
        assert_eq!(operations_in(&source, &body), expected, "{head}");
    }
}

/// The caller of an `async` generator waits for what it returns, as with each `async` function.
#[test]
fn an_async_generator_waits_for_the_value_that_it_returns() {
    for (function, is_async) in [
        ("async function* rows(later) {", true),
        ("const rows = async function* (later) {", true),
        ("function* rows(later) {", false),
    ] {
        let source = format!(
            "import {{ registerWorker }} from 'iii-sdk'\n\
             const iii = registerWorker()\n\
             {function}\nBODY\n}}\n\
             iii.registerFunction('w::f', () => [...rows(1)])\n"
        );
        let found = risks_in("worker.ts", &source, "return later");
        assert_eq!(!found.is_empty(), is_async, "{function} {found:?}");
    }
}

/// A tool can write an expression with many parts, and the scan runs in a small thread.
#[test]
fn a_long_expression_does_not_end_the_scan() {
    let of = |one: &str| vec![one; 1_500].join(" + ");
    let bodies = [
        (
            "src/main.rs",
            RUST,
            format!("let n = ({}).len();", of("path")),
        ),
        ("worker.ts", TYPESCRIPT, format!("await ({})", of("1"))),
    ];
    let scans = move || {
        for (file, source, body) in &bodies {
            risks_in(file, source, body);
        }
    };
    let thread = std::thread::Builder::new().stack_size(2 << 20);
    thread.spawn(scans).unwrap().join().unwrap();
}

/// The value of a lock that a panic left: no case can make one, and the closure only gives the value.
#[test]
fn the_value_of_a_poisoned_lock_is_no_risk() {
    let source = |more: &str| {
        let store = "struct Store { client: Client }";
        let with = "use std::sync::{Mutex, PoisonError, RwLock};\n\
                    struct Store { client: Client, rows: Mutex<Vec<String>>, all: RwLock<Vec<String>> }";
        assert!(RUST.contains(store));
        format!("{more}\n{}", RUST.replace(store, with))
    };
    let known = [
        "let n = self.rows.lock().unwrap_or_else(|p| p.into_inner()).len();",
        "let n = self.rows.lock().unwrap_or_else(PoisonError::into_inner).len();",
        "let n = self.rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();",
        "let n = self.all.read().unwrap_or_else(|poisoned| poisoned.into_inner()).len();",
        "self.all.write().unwrap_or_else(PoisonError::into_inner).clear();",
    ];
    for body in known {
        let found = risks_in("src/main.rs", &source(""), body);
        assert!(found.is_empty(), "{body}: {found:?}");
    }
    let of_the_worker = "struct Kept; impl Kept { fn into_inner(self) -> String { del() } }";
    let by_path = "let n = self.rows.lock().unwrap_or_else(PoisonError::into_inner).len();";
    for (more, body) in [
        (
            "",
            "let n = self.rows.lock().unwrap_or_else(|p| self.client.into_inner()).len();",
        ),
        (
            "",
            "let n = self.rows.lock().unwrap_or_else(|p| { self.client.del(); p.into_inner() }).len();",
        ),
        (
            "",
            "let n = self.open().unwrap_or_else(|p| p.into_inner()).len();",
        ),
        (
            "",
            "let n = self.rows.lock().unwrap_or_else(Kept::into_inner).len();",
        ),
        (of_the_worker, known[0]),
    ] {
        let found = risks_in("src/main.rs", &source(more), body);
        assert!(!found.is_empty(), "{more} {body}");
    }
    // Another type with the name.
    for other in [
        "use pool::PoisonError;",
        "struct PoisonError; impl PoisonError { fn into_inner(self) -> String { del() } }",
    ] {
        let source = source(other).replace("PoisonError, RwLock", "RwLock");
        assert!(
            !risks_in("src/main.rs", &source, by_path).is_empty(),
            "{other}"
        );
    }
}

/// A function that a method gets runs too, and so does one with a name of a trait of `std`.
#[test]
fn a_function_that_a_method_gets_is_a_risk() {
    let bodies: [(&str, &[&str]); 12] = [
        (
            "let all = self.rows.iter().map(Job::from).count();",
            &["Job::from"],
        ),
        (
            "let job = found.unwrap_or_else(Job::default);",
            &["Job::default"],
        ),
        ("let all = self.rows.iter().map(Note::from).count();", &[]),
        (
            "let all = self.rows.split(rows::is_new).count();",
            &["rows::is_new"],
        ),
        (
            "let all = self.rows.splitn(2, rows::is_new).count();",
            &["rows::is_new"],
        ),
        ("let is = self.rows.contains(first);", &[]),
        (
            "let text = path.replacen(rows::is_new, \"\", 1);",
            &["rows::is_new"],
        ),
        (
            "let n = self.count.fetch_update(Ordering::Relaxed, Ordering::Relaxed, rows::next);",
            &[".fetch_update"],
        ),
        (
            "let order = 1.cmp(&2).then_with(rows::order);",
            &["rows::order"],
        ),
        ("let n = self.rows.len().pipe(rows::keep);", &[".pipe"]),
        ("let n = self.rows.len().max(1).pow(2);", &[]),
        (
            "let time = Duration::from_secs(1).tap(rows::keep);",
            &[".tap"],
        ),
    ];
    let source = TYPES.replace(
        "struct Guard",
        "struct Job; impl Job { fn from(a: &String) -> Self { del(a) } fn default() -> Self { del() } }\nuse std::time::Duration;\nstruct Guard",
    );
    for (body, expected) in bodies {
        let found = risks_in("src/main.rs", &source.replace("count: Count", ""), body);
        let found: Vec<&str> = found.iter().map(|risk| risk.what.as_str()).collect();
        assert_eq!(found, expected, "{body}");
    }
}

/// In another build, or in another place, the name is of another type.
#[test]
fn a_type_that_the_scan_is_not_sure_of_is_not_known() {
    let more = [
        (
            "struct Pair(#[cfg(windows)] Vec<u8>, Rows);",
            "let n = pair.0.len();",
            "pair: Pair",
            ".len",
        ),
        (
            "struct Pair(Vec<u8>, Rows);",
            "let n = pair.0.len();",
            "pair: Pair",
            "",
        ),
        (
            "struct Pair(Vec<u8>, Rows);",
            "let n = pair.1.len();",
            "pair: Pair",
            ".len",
        ),
        (
            "enum Many { #[cfg(windows)] Rows(Vec<u8>), #[cfg(unix)] Rows(Rows) }",
            "match many { Many::Rows(rows) => rows.len() };",
            "many: Many",
            ".len",
        ),
        (
            "enum Many { Rows(#[cfg(windows)] Vec<u8>, #[cfg(unix)] Rows) }",
            "match many { Many::Rows(rows) => rows.len() };",
            "many: Many",
            ".len",
        ),
        (
            "fn made() -> Vec<u8> { vec![] }",
            "let n = made().len();",
            "a: u8",
            "",
        ),
        (
            "fn made() -> Vec<u8> { vec![] }",
            "fn made() -> Rows { rows::all() } let n = made().len();",
            "a: u8",
            ".len",
        ),
    ];
    for (item, body, parameter, expected) in more {
        let source = TYPES.replace("page: Page,", &format!("{parameter}, page: Page,"));
        let source = source.replace("page(),", "more(), page(),");
        let found = risks_in("src/main.rs", &format!("{source}\n{item}\n"), body);
        let found = found.iter().map(|risk| risk.what.as_str());
        let found: Vec<&str> = found.filter(|what| what.starts_with('.')).collect();
        let expected: Vec<&str> = [expected]
            .into_iter()
            .filter(|one| !one.is_empty())
            .collect();
        assert_eq!(found, expected, "{item} {body}");
    }
}

/// [`TYPES`] with a trait of the worker: one type of it has a `Drop`, the other one has nothing.
fn with_steps() -> String {
    let fields = "client: Client, step: Box<dyn Step>, next: Option<Box<dyn Step>>, idle: Idle, \
                  shared: Arc<dyn Step>, any: Box<dyn Any>, label: String,";
    let source = TYPES.replace("client: Client,", fields);
    source
        + "use std::sync::Arc;\n\
           trait Step { fn run(&self); }\n\
           struct Idle { n: u32 }\n\
           impl Idle { fn all(&self) -> Vec<Idle> { vec![] } }\n\
           impl Step for Idle { fn run(&self) {} }\n\
           struct Dir(String);\n\
           impl Step for Dir { fn run(&self) { std::fs::remove_dir_all(&self.0); } }\n\
           impl Drop for Dir { fn drop(&mut self) { std::fs::remove_dir_all(&self.0); } }\n\
           fn boxed() -> Box<dyn Step> { Box::new(Dir(String::new())) }\n"
}

/// The new value says nothing about the old one, which can be of another type of the trait.
#[test]
fn a_value_behind_a_trait_ends_when_another_one_takes_its_place() {
    let bodies: [(&str, &[&str]); 11] = [
        (
            "self.step = Box::new(Idle { n: 1 });",
            &["`self.step = ..`"],
        ),
        (
            "self.next = Some(Box::new(Idle { n: 1 }));",
            &["`self.next = ..`"],
        ),
        (
            "self.shared = Arc::new(Idle { n: 1 });",
            &["`self.shared = ..`"],
        ),
        (
            "let idle = Box::new(Idle { n: 1 }); self.step = idle;",
            &["`self.step = ..`"],
        ),
        (
            "let slot = &mut self.step; *slot = Box::new(Idle { n: 1 });",
            &["`*slot = ..`"],
        ),
        (
            "self.steps[0] = Box::new(Idle { n: 1 });",
            &["`self.steps[0] = ..`"],
        ),
        ("self.any = Box::new(5);", &["`self.any = ..`"]),
        ("self.hook = Box::new(|| 5);", &["`self.hook = ..`"]),
        ("self.idle = Idle { n: 1 };", &[]),
        ("self.label = String::new();", &[]),
        ("self.count = 5;", &[]),
    ];
    let source = with_steps();
    for (body, expected) in bodies {
        assert_eq!(operations_in(&source, body), expected, "{body}");
    }
}

/// `run` of [`with_steps`] has an own line only when the scan knows the type of the whole expression.
#[test]
fn a_branch_with_another_type_makes_the_type_not_known() {
    let bodies: [(&str, &[&str]); 25] = [
        // The default of `map_or`, and the value of its function.
        (
            "let step = self.next.as_ref().map_or(Box::new(Idle { n: 1 }), |_| boxed()); step.run();",
            &["Box::new(Idle { n: 1 })", ".run"],
        ),
        (
            "let step = self.next.as_ref().map_or::<Box<dyn Step>, _>(Box::new(Idle { n: 1 }), |one| other(one)); step.run();",
            &["Box::new(Idle { n: 1 })", "other", ".run"],
        ),
        (
            "let step = self.next.as_ref().map_or_else(|| Box::new(Idle { n: 1 }), |_| boxed()); step.run();",
            &[".run"],
        ),
        (
            "let step = self.next.as_ref().map_or_else(boxed, |_| Box::new(Idle { n: 1 })); step.run();",
            &[".run"],
        ),
        (
            "let step = self.next.as_ref().map_or(Idle { n: 1 }, |_| Idle { n: 2 }); step.run();",
            &["Idle { n: 1 }"],
        ),
        (
            "let step = self.next.as_ref().map_or_else(|| Idle { n: 1 }, |_| Idle { n: 2 }); step.run();",
            &[],
        ),
        (
            "let step = self.next.as_ref().map_or(None, |_| Some(Idle { n: 2 })); step.unwrap().run();",
            &[],
        ),
        (
            "let n = self.next.as_ref().map_or(0, |one| other(one)); n.count_ones(); n.to_string();",
            &["other"],
        ),
        (
            "let step = match path { \"a\" => boxed(), _ => Box::new(Idle { n: 1 }) }; step.run();",
            &[".run"],
        ),
        (
            "let step = match path { \"a\" => Box::new(Idle { n: 1 }), _ => boxed() }; step.run();",
            &[".run"],
        ),
        (
            "let step = if path.is_empty() { boxed() } else { Box::new(Idle { n: 1 }) }; step.run();",
            &[".run"],
        ),
        (
            "let all = [Box::new(Idle { n: 1 }), boxed()]; all[0].run();",
            &[".run"],
        ),
        (
            "let step = match path { \"a\" => Some(boxed()), _ => Some(Box::new(Idle { n: 1 })) }.unwrap(); step.run();",
            &[".run"],
        ),
        (
            "let make = |on: bool| { if on { return boxed(); } Box::new(Idle { n: 1 }) }; make(true).run();",
            &[".run"],
        ),
        (
            "let make: fn() -> Box<dyn Step> = || Box::new(Idle { n: 1 }); make().run();",
            &[".run"],
        ),
        // Each branch has the type, or leaves the function.
        (
            "let step = match path { \"a\" => Idle { n: 1 }, _ => Idle { n: 1 } }; step.run();",
            &[],
        ),
        (
            "let step = match path { \"a\" => return Ok(()), \"b\" => panic!(), _ => Idle { n: 1 } }; step.run();",
            &[],
        ),
        (
            "let step = if path.is_empty() { Idle { n: 1 } } else { return Ok(()); }; step.run();",
            &[],
        ),
        (
            "let step = match path { \"a\" => None, _ => Some(Idle { n: 1 }) }.unwrap(); step.run();",
            &[],
        ),
        (
            "let step = if path.is_empty() { Idle { n: 1 } } else if path == \"a\" { Idle { n: 1 } } else { Idle { n: 1 } }; step.run();",
            &[],
        ),
        (
            "let make = |on: bool| Idle { n: 1 }; make(true).run();",
            &[],
        ),
        (
            "let (n, step) = if path.is_empty() { (1, Idle { n: 1 }) } else { (other(), Idle { n: 2 }) }; step.run();",
            &["other"],
        ),
        (
            "let (n, step) = if path.is_empty() { (1, boxed()) } else { (2, Box::new(Idle { n: 2 })) }; step.run();",
            &[".run"],
        ),
        (
            "let (all, one) = match path { \"a\" => (Vec::new(), None), _ => (self.idle.all(), Some(Idle { n: 1 })) }; all[0].run(); one.unwrap().run();",
            &[],
        ),
        (
            "let all = match path { \"a\" => self.client.all(), _ => Vec::new() }; all.len(); all[0].run();",
            &[".all", ".run"],
        ),
    ];
    check("src/main.rs", &with_steps(), &bodies);
}

/// The first value that the function of `scan` gets is the state, and no row.
#[test]
fn the_state_of_a_method_is_not_an_element() {
    let bodies: [(&str, &[&str]); 5] = [
        (
            "let n = self.rows.iter().scan(self.client.open(), |rows, one| { rows.len(); Some(1) }).count();",
            &[".scan", ".open", ".len", ".count"],
        ),
        (
            "let n = self.rows.iter().fold_while(self.client.open(), |rows, one| rows.len());",
            &[".fold_while", ".open", ".len"],
        ),
        (
            "let n = self.rows.iter().map(|one| one.len()).max_by(|a, b| a.cmp(b));",
            &[],
        ),
        (
            "let n = self.rows.iter().fold(self.client.open(), |rows, one| rows.len());",
            &["self.client.open()", ".open", ".len"],
        ),
        (
            "let n = self.rows.iter().fold(1, |n, one| n + one.len());",
            &[],
        ),
    ];
    check("src/main.rs", TYPES, &bodies);
}
