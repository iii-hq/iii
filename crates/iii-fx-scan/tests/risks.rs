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
use iii_sdk::{RegisterFunction, register_worker};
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
import { registerWorker } from 'iii-sdk'
import type { Delete, Fx, Write } from 'iii-sdk/fx'
import { rename, unlink, copyFile } from 'node:fs/promises'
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
        ("await later", &["`await later`"]),
        ("return later", &["`return later`"]),
        ("return e ? null : later", &["`return e ? null : later`"]),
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
        ("const undo = async () => later", &["`later`"]),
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
        ("        with lock: pass", &["`with lock: pass`"]),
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
    // coverage.py counts a statement by its first line.
    let body = "        return {\n            'ok': store.delete('x1'),\n        }";
    let found = risks_in("worker.py", source, body);
    let found: Vec<(u32, &str)> = (found.iter())
        .map(|risk| (risk.line, risk.what.as_str()))
        .collect();
    let call = "`store.delete('x1')`";
    assert_eq!(found, [(9, call), (10, call)]);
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
    // The code that it calls has its risks too, also when no function calls it.
    let folder = tempfile::tempdir().expect("a folder");
    std::fs::write(folder.path().join("main.rs"), rust).expect("write");
    let scan = scan(folder.path(), None).expect("the scan");
    let lines: BTreeSet<u32> = scan.risks["main.rs"].iter().map(|risk| risk.line).collect();
    assert_eq!(lines, BTreeSet::from([9, 12]));

    let typescript = "
class Note {
  get text() { return load(this.id) }
  toString() { return this.id }
  save() { store.set(this.id) }
}
const lazy = { then(done) { store.get(done) }, value: 1 }
const seen = new Proxy(lazy, {})
Object.defineProperty(lazy, 'x', { value: 1 })
";
    assert_eq!(
        implicit_in("main.ts", typescript),
        [
            place(3, "`text`", 1),
            place(4, "`toString`", 1),
            place(7, "`then`", 1),
            place(8, "`Proxy`", 0),
            place(9, "`defineProperty`", 0),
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
