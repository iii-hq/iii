// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Small workers for the parts of the scan that break first. Up to
//! `effect_regex_and_languages`, each expected value is the output of the
//! reference scanner (scan.py) for the same files. The tests after it are the
//! places where the port is not the same as scan.py, because scan.py is wrong
//! there: one test for each fix.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::{
    Bindings, EFFECT, LANGUAGES, START, language_of, scan, source_files, syntax_error,
};
use serde_json::{Value, json};

/// A new worker folder with these files, under the temp folder of the tests.
fn worker(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan")
        .join(name);
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    folder
}

/// `tests/bodies.rs` has the tests of `bodies`, and `tests/entries.rs` the ones of `called`.
fn scan_json(folder: &Path) -> Value {
    let mut found = scan(folder, None).expect("the scan");
    found.bodies.clear();
    found.called.clear();
    found.risks.clear();
    found.parts.clear();
    found.hooks.clear();
    found.values.clear();
    found.flows.clear();
    found.implicit.clear();
    found.outside.clear();
    serde_json::to_value(found).expect("JSON")
}

const TYPESCRIPT: &str = r#"import { registerWorker } from 'iii-sdk'
const iii = registerWorker(process.env.III_URL!)
const SAVE = 'notes::save'

async function callIt(id: string, payload: unknown) {
  return iii.call({ function_id: id, payload })
}

await iii.call({ function_id: 'state::get', payload: {} })

iii.registerFunction('orders::save', async (input) => {
  await iii.call({ function_id: SAVE, payload: input })
  return callIt('audit::log', input)
}) satisfies Fx<Idempotent>

iii.registerFunction('orders::price', async ({ qty }) => {
  return { total: qty } satisfies Fx<Deterministic>
})
"#;

/// A fixed text, a constant, a parameter of a helper (one step), the start,
/// a law on a registration, and a law inside a handler.
#[test]
fn typescript_constant_helper_start_and_laws() {
    let folder = worker("typescript", &[("worker.ts", TYPESCRIPT)]);
    assert_eq!(
        scan_json(&folder),
        json!({
            "calls": [
                {"file": "worker.ts", "line": 9, "target": "state::get", "how": "fixed text", "text": "'state::get'", "functions": ["start"]},
                {"file": "worker.ts", "line": 12, "target": "notes::save", "how": "constant", "text": "SAVE", "functions": ["orders::save"]},
                {"file": "worker.ts", "line": 13, "target": "audit::log", "how": "helper", "text": "'audit::log'", "functions": ["orders::save"]}
            ],
            "types": [
                {"file": "worker.ts", "line": 17, "lines": [17, 17], "text": "Deterministic", "effect": null,
                 "why": "a law goes on the statement that registers one function", "functions": ["orders::price"]}
            ],
            "functions": {
                "orders::price": [["worker.ts", 16, 18]],
                "orders::save": [["worker.ts", 5, 7], ["worker.ts", 11, 14]]
            },
            "entries": {
                "orders::price": [["worker.ts", 16, 18]],
                "orders::save": [["worker.ts", 11, 14]]
            },
            "observers": [],
            "private": [],
            "laws": {"orders::save": ["idempotent"]}
        })
    );
}

/// Each type here is in a statement of one line, or of the lines that the test says.
const STATEMENTS: &str = r#"fn main() {
    iii.register_function("w::run", RegisterFunction::new_async(run));
}

static STORE: LazyLock<Db> = LazyLock::new(|| open().fx::<Read<InStatic>>());

async fn run(request: In) -> Out {
    if request.a {
        one(request).fx::<Read<InArm>>().await
    } else {
        tokio::spawn(async move {
            two(request)
                .fx::<Read<InTask>>()
                .await
        });
        let out = {
            log();
            three(request).fx::<Read<InLet>>().await
        };
        let more = four(
            request.b,
        ).fx::<Read<WholeLet>>().await;
        list.map(|x| {
            log();
            save(x).fx::<Write<InClosure>>()
        })
    }
}

#[async_trait]
impl Remote for Client {
    async fn call(&self, request: In) -> Out {
        Client::call(self, request).fx::<Connect<InMethod>>().await
    }
}
"#;

const TYPESCRIPT_FIELD: &str = r#"import { registerWorker } from 'iii-sdk'
const iii = registerWorker()
class Db {
  open = 1
  save = (row: Row) =>
    this.db.run(row) satisfies Fx<Write<InField>>
}
iii.registerFunction('w::run', async (row) => db.save(row))
"#;

/// The lines of a type are the ones of its statement. An expression at the end of a block is one,
/// and so is an item: the rest of the file runs without them.
#[test]
fn a_type_has_the_lines_of_its_own_statement() {
    let folder = worker(
        "statements",
        &[("src/main.rs", STATEMENTS), ("web/db.ts", TYPESCRIPT_FIELD)],
    );
    let found = scan(&folder, None).expect("the scan");
    // The lines before the one of the type, and after it.
    for (name, before, after) in [
        ("InStatic", 0, 0),
        ("InArm", 0, 0),
        ("InTask", 1, 1),
        ("InLet", 0, 0),
        ("WholeLet", 2, 0),
        ("InClosure", 0, 0),
        ("InMethod", 0, 0),
        ("InField", 1, 0),
    ] {
        let of = found.types.iter().find(|t| t.text.contains(name));
        let of = of.unwrap_or_else(|| panic!("no {name}"));
        assert_eq!(of.lines, (of.line - before, of.line + after), "{name}");
    }
}

const PYTHON: &str = r#"from iii import register_worker

iii = register_worker("ws://localhost:49134")
AUDIT = "audit::log"


def review(payload):
    iii.call({"function_id": AUDIT, "payload": payload})
    return payload


iii.register_function("audit::review", review, private=True)
iii.observe({"function_id": "http::on-request", "args": {"method": "POST", "path": "/review"}}, "audit::review")
"#;

/// A constant, a handler by its name, a private function, and an observer.
#[test]
fn python_constant_private_and_observer() {
    let folder = worker("python", &[("worker.py", PYTHON)]);
    assert_eq!(
        scan_json(&folder),
        json!({
            "calls": [
                {"file": "worker.py", "line": 8, "target": "audit::log", "how": "constant", "text": "AUDIT", "functions": ["audit::review"]}
            ],
            "types": [],
            "functions": {"audit::review": [["worker.py", 7, 9], ["worker.py", 12, 12]]},
            "observers": [
                {"file": "worker.py", "line": 13, "source": "http::on-request", "target": "audit::review",
                 "args": "{\"method\": \"POST\", \"path\": \"/review\"}", "functions": ["start"]}
            ],
            "private": ["audit::review"],
            "laws": {}
        })
    );
}

const RUST: &str = r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

const GET: &str = "state::get";

async fn fetch(iii: &III, id: &str) -> Value {
    iii.call(CallRequest::new(id, json!({}))).await
}

#[tokio::main]
async fn main() {
    let iii = register_worker("ws://localhost:49134");
    iii.call(CallRequest::new(GET, json!({}))).await;
    iii.register_function("notes::get", RegisterFunction::new_async(get).fx::<Idempotent>());
}

async fn get(input: Value) -> Value {
    fetch(&iii, "state::list").await
}

#[cfg(test)]
mod tests {
    fn helper() {
        iii.call(CallRequest::new("tests::only", json!({})));
    }
}
"#;

/// `main` is the start, a helper with the id as a parameter, a law on the
/// handler of a registration, and a call in `mod tests` that is not the worker's.
#[test]
fn rust_start_helper_law_and_test_module() {
    let folder = worker("rust", &[("src/main.rs", RUST)]);
    assert_eq!(
        scan_json(&folder),
        json!({
            "calls": [
                {"file": "src/main.rs", "line": 12, "target": "state::get", "how": "constant", "text": "GET", "functions": ["start"]},
                {"file": "src/main.rs", "line": 17, "target": "state::list", "how": "helper", "text": "\"state::list\"", "functions": ["notes::get"]}
            ],
            "types": [],
            "functions": {"notes::get": [["src/main.rs", 5, 7], ["src/main.rs", 13, 13], ["src/main.rs", 16, 18]]},
            "entries": {"notes::get": [["src/main.rs", 16, 18]]},
            "observers": [],
            "private": [],
            "laws": {"notes::get": ["idempotent"]}
        })
    );
    assert_eq!(START, "start");
}

/// Hidden files and folders, tests, dependencies, build output, probes and
/// generated bindings are not the worker's source. Rust code is a test only when
/// the code says so: the name `foo_test.rs` says nothing.
#[test]
fn skipped_files() {
    let call = "iii.call({ function_id: \"x::y\" })\n";
    let mut files = vec![
        ("main.ts", "export const a = 1\n"),
        ("sub/lib.py", "x = 1\n"),
        ("foo_test.rs", "x = 1\n"),
    ];
    for skipped in [
        ".hidden/x.ts",
        ".editor.ts",
        "foo.test.ts",
        "foo_test.go",
        "test_foo.py",
        "tests/x.py",
        "tests/x.rs",
        "node_modules/m/index.js",
        "dist/x.js",
        "zz_iii_fx_probe.ts",
        "notes.md",
    ] {
        files.push((skipped, call));
    }
    files.push((
        "gen.ts",
        "\n \t// iii:generated by test\niii.call({ function_id: \"x::y\" })\n",
    ));
    files.push(("gen.py", "# iii:generated\n"));
    let folder = worker("skipped", &files);

    let read = source_files(&folder).expect("the source files");
    let read: Vec<(&str, &str)> = read.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        read,
        [
            (
                "foo_test.rs",
                "sha256:9e26bf369911c45c243c684147b23fc9e1dcfcf257d299a1c632016a6fcd33f4"
            ),
            (
                "main.ts",
                "sha256:a3b135bcfeaabda5d6780642cf256059889ad4649c9ba4f7a4d5d6e83a68b402"
            ),
            (
                "sub/lib.py",
                "sha256:9e26bf369911c45c243c684147b23fc9e1dcfcf257d299a1c632016a6fcd33f4"
            ),
        ]
    );
    assert_eq!(
        scan_json(&folder),
        json!({"calls": [], "types": [], "functions": {}, "observers": [], "private": [], "laws": {}})
    );
    assert_eq!(scan_json(&folder.join("not-there")), scan_json(&folder));
}

/// Python's int() stops the reference scan on `0x10`: the port stops too.
#[test]
fn a_number_that_is_not_decimal_stops_the_scan() {
    let folder = worker(
        "hex",
        &[(
            "worker.ts",
            "type Pg = Host<'pg.internal', 0x10>\nawait pg() satisfies Fx<Connect<Pg>>\n",
        )],
    );
    let error = scan(&folder, None).expect_err("0x10 is not a decimal integer");
    assert!(error.to_string().contains("0x10"), "{error}");
}

#[test]
fn effect_regex_and_languages() {
    let found = EFFECT.captures("fx.Write[Stock]").expect("an effect type");
    assert_eq!((&found[1], &found[2]), ("Write", "Stock"));
    assert!(EFFECT.captures("Idempotent").is_none());
    assert_eq!(LANGUAGES.len(), 11);
    for (suffix, name) in LANGUAGES {
        assert_eq!(language_of(suffix).map(|(name, _)| name), Some(name));
    }
    assert!(language_of(".md").is_none());
}

// ------------------------------------------------- where the port is not scan.py

/// The calls of a scan, as (target, how, functions).
fn calls(scan: &Value) -> Vec<(Value, String, Value)> {
    scan["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .map(|call| {
            (
                call["target"].clone(),
                call["how"].as_str().expect("how").to_string(),
                call["functions"].clone(),
            )
        })
        .collect()
}

/// The ids of the functions of a scan.
fn function_ids(scan: &Value) -> Vec<String> {
    scan["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .cloned()
        .collect()
}

/// The effect of each type of a scan.
fn effects(scan: &Value) -> Vec<Value> {
    scan["types"]
        .as_array()
        .expect("the types")
        .iter()
        .map(|t| t["effect"].clone())
        .collect()
}

/// Go: only `ID() string` is the id of a function. Another `ID()` of a host does
/// not make it a function.
#[test]
fn go_id_with_another_signature_is_not_a_function() {
    let folder = worker(
        "go-id-signature",
        &[(
            "main.go",
            r#"package main

import "stock/fx"

type Supplier struct{}

func (Supplier) Address() fx.Address { return fx.Config{Key: "supplier.url"} }
func (Supplier) ID() uint64          { return 1 << 40 }

type Log struct{}

func (Log) ID() string { return "audit::log" }

func main() {
	fx.Do[fx.Get[Supplier]](get())
	fx.Do[fx.Call[Log]](log())
}
"#,
        )],
    );
    assert_eq!(
        effects(&scan_json(&folder)),
        [
            json!({"kind": "get", "config": "supplier.url"}),
            json!({"kind": "call", "function": "audit::log"}),
        ]
    );
}

/// Go: the result of an effect method can be in parentheses, and have a name.
/// A comment is not a parameter.
#[test]
fn go_effect_method_result_forms() {
    let folder = worker(
        "go-result-forms",
        &[(
            "main.go",
            r#"package main

import "stock/fx"

type Log struct{}

func (Log) ID() (string) { return "audit::log" }

type Named struct{}

func (Named) ID() (id string) { return "audit::named" }

type Zero struct{}

func (Zero) ID(/* none */) string { return "audit::zero" }

type Pg struct{}

func (Pg) Address() (fx.Address) { return fx.Fixed{Host: "pg.internal", Port: 5432} }

type Stock struct{}

func (Stock) Place() (place fx.Place) { return fx.Memory{Name: "stock"} }

func main() {
	fx.Do[fx.Call[Log]](a())
	fx.Do[fx.Call[Named]](b())
	fx.Do[fx.Call[Zero]](c())
	fx.Do[fx.Connect[Pg]](d())
	fx.Do[fx.Read[Stock]](e())
}
"#,
        )],
    );
    assert_eq!(
        effects(&scan_json(&folder)),
        [
            json!({"kind": "call", "function": "audit::log"}),
            json!({"kind": "call", "function": "audit::named"}),
            json!({"kind": "call", "function": "audit::zero"}),
            json!({"kind": "connect", "host": "pg.internal", "port": 5432}),
            json!({"kind": "read", "memory": "stock"}),
        ]
    );
}

/// TypeScript: the values of a generic alias that is not an effect definition
/// are not read. A value that an effect definition cannot have still stops the scan.
#[test]
fn typescript_generic_alias_that_is_not_an_effect() {
    let folder = worker(
        "ts-other-alias",
        &[(
            "worker.ts",
            "type Ratio = Promise<1.5>\nawait iii.call({ function_id: 'state::get' })\n",
        )],
    );
    assert_eq!(
        calls(&scan_json(&folder)),
        [(
            json!("state::get"),
            "fixed text".to_string(),
            json!(["start"])
        )]
    );
}

/// TypeScript: a comment between the type arguments is not a value.
#[test]
fn typescript_comment_in_type_arguments() {
    let folder = worker(
        "ts-comment-argument",
        &[(
            "worker.ts",
            "type Pg = Host</* address */ 'pg.internal', 5432>\nawait pg() satisfies Fx<Connect<Pg>>\n",
        )],
    );
    assert_eq!(
        effects(&scan_json(&folder)),
        [json!({"kind": "connect", "host": "pg.internal", "port": 5432})]
    );
}

/// Go: `iii.RegisterFunctionTyped(client, id, handler)` registers a function, as
/// `client.RegisterFunction(id, handler)` does.
#[test]
fn go_register_function_typed() {
    let folder = worker(
        "go-typed",
        &[(
            "main.go",
            r#"package main

import (
	"context"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

func greet(ctx context.Context, req greetReq) (greetResp, error) {
	client.Call(ctx, iii.CallRequest{FunctionID: "state::get"})
	return greetResp{}, nil
}

func plain(ctx context.Context, data json.RawMessage) (any, error) {
	client.Call(ctx, iii.CallRequest{FunctionID: "state::set"})
	return nil, nil
}

func main() {
	iii.RegisterFunctionTyped(client, "hello::greet", greet)
	iii.RegisterFunctionTyped[greetReq](client, "hello::one", greet)
	iii.RegisterFunctionTyped[greetReq, greetResp](client, "hello::two", greet)
	client.RegisterFunction("hello::plain", plain)
}
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        function_ids(&found),
        ["hello::greet", "hello::one", "hello::plain", "hello::two"]
    );
    assert_eq!(
        calls(&found),
        [
            (
                json!("state::get"),
                "fixed text".to_string(),
                json!(["hello::greet", "hello::one", "hello::two"])
            ),
            (
                json!("state::set"),
                "fixed text".to_string(),
                json!(["hello::plain"])
            ),
        ]
    );
}

/// Python: `register_function` takes its id and its handler by name too.
#[test]
fn python_register_function_by_keyword() {
    let folder = worker(
        "py-keyword",
        &[(
            "worker.py",
            r#"def run(payload):
    iii.call({"function_id": "state::get"})


def run_all(payload):
    iii.call({"function_id": "state::list"})


iii.register_function("audit::run", handler_or_invocation=run)
iii.register_function(function_id="audit::all", handler_or_invocation=run_all, private=True)
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(function_ids(&found), ["audit::all", "audit::run"]);
    assert_eq!(found["private"], json!(["audit::all"]));
    assert_eq!(
        calls(&found),
        [
            (
                json!("state::get"),
                "fixed text".to_string(),
                json!(["audit::run"])
            ),
            (
                json!("state::list"),
                "fixed text".to_string(),
                json!(["audit::all"])
            ),
        ]
    );
}

/// Python: `from .workers import notes` imports the bindings beside the file.
#[test]
fn python_relative_import_of_bindings() {
    let folder = worker(
        "py-relative-bindings",
        &[(
            "app/worker.py",
            "from .workers import notes\nfrom .other import audit\n\nnotes.get(item)\naudit.get(item)\n",
        )],
    );
    let bindings = Bindings::from([
        (
            vec!["notes".to_string(), "get".to_string()],
            "notes::get".to_string(),
        ),
        (
            vec!["audit".to_string(), "get".to_string()],
            "audit::get".to_string(),
        ),
    ]);
    let found =
        serde_json::to_value(scan(&folder, Some(&bindings)).expect("the scan")).expect("JSON");
    assert_eq!(
        calls(&found),
        [(json!("notes::get"), "binding".to_string(), json!(["start"]))]
    );
}

/// Rust: `iii_sdk::CallRequest::new(..)` is the same call as `CallRequest::new(..)`.
#[test]
fn rust_call_request_with_a_path() {
    let folder = worker(
        "rust-sdk-path",
        &[(
            "src/main.rs",
            r#"#[tokio::main]
async fn main() {
    iii.call(iii_sdk::CallRequest::new("state::get", json!({}))).await;
    iii.call(::iii_sdk::TriggerRequest::new("state::set", json!({}))).await;
}
"#,
        )],
    );
    assert_eq!(
        calls(&scan_json(&folder)),
        [
            (
                json!("state::get"),
                "fixed text".to_string(),
                json!(["start"])
            ),
            (
                json!("state::set"),
                "fixed text".to_string(),
                json!(["start"])
            ),
        ]
    );
}

/// Rust: `fetch::<Value>(..)` calls `fetch`, and the handler reaches it.
#[test]
fn rust_call_with_type_arguments_reaches_the_function() {
    let folder = worker(
        "rust-turbofish",
        &[(
            "src/main.rs",
            r#"async fn fetch<T>(iii: &III) -> T {
    iii.call(CallRequest::new("state::get", json!({}))).await
}

async fn get(input: Value) -> Value {
    fetch::<Value>(&iii).await
}

fn main() {
    iii.register_function("notes::get", RegisterFunction::new_async(get));
}
"#,
        )],
    );
    assert_eq!(
        calls(&scan_json(&folder)),
        [(
            json!("state::get"),
            "fixed text".to_string(),
            json!(["notes::get"])
        )]
    );
}

/// Rust: `fetch::<Value>(&iii, "state::get")` is a caller of the helper `fetch`.
#[test]
fn rust_helper_called_with_type_arguments() {
    let folder = worker(
        "rust-turbofish-helper",
        &[(
            "src/main.rs",
            r#"async fn fetch<T>(iii: &III, id: &str) -> T {
    iii.call(CallRequest::new(id, json!({}))).await
}

fn main() {
    fetch::<Value>(&iii, "state::get");
    fetch(&iii, "state::list");
}
"#,
        )],
    );
    assert_eq!(
        calls(&scan_json(&folder)),
        [
            (json!("state::get"), "helper".to_string(), json!(["start"])),
            (json!("state::list"), "helper".to_string(), json!(["start"])),
        ]
    );
}

/// A caller of an engine-call helper that does not give the id: a row at the
/// caller with an id that is not known, and the other callers keep their rows.
#[test]
fn engine_call_helper_with_a_caller_without_the_id() {
    let folder = worker(
        "ts-send-default-id",
        &[(
            "worker.ts",
            r#"function send(id = 'billing::run') {
  return iii.call({ function_id: id })
}

iii.registerFunction('orders::run', async () => {
  await send('state::get')
  await send()
})
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        calls(&found),
        [
            (
                json!("state::get"),
                "helper".to_string(),
                json!(["orders::run"])
            ),
            (Value::Null, "not known".to_string(), json!(["orders::run"])),
        ]
    );
    assert_eq!(found["calls"][1]["line"], json!(7));
    assert_eq!(found["calls"][1]["text"], json!(""));
}

/// Only a parameter with a default value can be left out. A shorter call of a
/// helper whose id is a required parameter is a call of another function with
/// the same name. Python can give the id by its name.
#[test]
fn engine_call_helper_callers_by_default_and_by_name() {
    let folder = worker(
        "helper-short-callers",
        &[
            (
                "worker.py",
                r#"def send(id="billing::run"):
    iii.call({"function_id": id})


send("state::get")
send(id="state::set")
send()
"#,
            ),
            (
                "worker.ts",
                r#"function post(payload: unknown, id: string) {
  return iii.call({ function_id: id })
}

deps.post('x')
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    let rows: Vec<(&str, u64, Value, &str, &str)> = found["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .map(|c| {
            (
                c["file"].as_str().unwrap(),
                c["line"].as_u64().unwrap(),
                c["target"].clone(),
                c["how"].as_str().unwrap(),
                c["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                "worker.py",
                5,
                json!("state::get"),
                "helper",
                "\"state::get\""
            ),
            (
                "worker.py",
                6,
                json!("state::set"),
                "helper",
                "\"state::set\""
            ),
            ("worker.py", 7, Value::Null, "not known", ""),
            ("worker.ts", 2, Value::Null, "not known", "id"),
        ]
    );
}

/// The rows of a scan, as (line, target, how, text).
fn rows(scan: &Value) -> Vec<(u64, Value, String, String)> {
    scan["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .map(|c| {
            (
                c["line"].as_u64().expect("line"),
                c["target"].clone(),
                c["how"].as_str().expect("how").to_string(),
                c["text"].as_str().expect("text").to_string(),
            )
        })
        .collect()
}

/// Python: a parameter after `*args` or a bare `*` takes only its name. `/` and
/// `**kwargs` do not move the place of the other parameters.
#[test]
fn python_keyword_only_parameter_by_name() {
    let folder = worker(
        "py-keyword-only",
        &[(
            "worker.py",
            r#"def send(*args, id="billing::run", **kwargs):
    iii.call({"function_id": id})


def post(payload, /, id, *, mode="x"):
    iii.call({"function_id": id})


send("payload", "wrong::target", id="state::get")
post("payload", "state::set", mode="y")
"#,
        )],
    );
    assert_eq!(
        rows(&scan_json(&folder)),
        [
            (
                9,
                json!("state::get"),
                "helper".to_string(),
                "\"state::get\"".to_string()
            ),
            (
                10,
                json!("state::set"),
                "helper".to_string(),
                "\"state::set\"".to_string()
            ),
        ]
    );
}

/// Python: a keyword-only parameter that a caller leaves out has its default
/// value, and not the value of an extra positional argument.
#[test]
fn python_keyword_only_default_with_a_positional_extra() {
    let folder = worker(
        "py-keyword-only-default",
        &[(
            "worker.py",
            r#"def send(*args, id="billing::run"):
    iii.call({"function_id": id})


send("payload", "wrong::target")
"#,
        )],
    );
    assert_eq!(
        rows(&scan_json(&folder)),
        [(5, Value::Null, "not known".to_string(), String::new())]
    );
}

/// Rust: a caller in `mod tests` is not a caller of a helper. A helper with
/// only test callers keeps an id that is not known.
#[test]
fn rust_test_callers_are_not_helper_callers() {
    let folder = worker(
        "rust-test-callers",
        &[(
            "src/main.rs",
            r#"async fn fetch(iii: &III, id: &str) -> Value {
    iii.call(CallRequest::new(id, json!({}))).await
}

async fn only_tests(iii: &III, id: &str) -> Value {
    iii.call(CallRequest::new(id, json!({}))).await
}

fn main() {
    fetch(&iii, "state::get");
}

#[cfg(test)]
mod tests {
    #[test]
    fn it() {
        super::fetch(&iii, "tests::fetch");
        super::only_tests(&iii, "tests::only");
    }
}
"#,
        )],
    );
    assert_eq!(
        calls(&scan_json(&folder)),
        [
            (Value::Null, "not known".to_string(), json!([])),
            (json!("state::get"), "helper".to_string(), json!(["start"])),
        ]
    );
}

/// Rust: a call through a binding and a registration in `mod tests` are not the worker's.
#[test]
fn rust_bindings_and_registrations_in_tests_are_not_the_workers() {
    let folder = worker(
        "rust-test-bindings",
        &[(
            "src/main.rs",
            r#"mod workers;

fn main() {
    workers::state::get(input);
}

#[cfg(test)]
mod tests {
    #[test]
    fn it() {
        workers::state::get(input);
        iii.register_function("tests::fn", RegisterFunction::new(handler));
    }
}
"#,
        )],
    );
    let bindings = Bindings::from([(
        vec!["state".to_string(), "get".to_string()],
        "state::get".to_string(),
    )]);
    let found =
        serde_json::to_value(scan(&folder, Some(&bindings)).expect("the scan")).expect("JSON");
    assert_eq!(
        calls(&found),
        [(json!("state::get"), "binding".to_string(), json!(["start"]))]
    );
    assert_eq!(function_ids(&found), Vec::<String>::new());
}

/// A registration in a helper, with one id from its callers: the id is private,
/// and the law on the registration is the law of that id.
#[test]
fn helper_registration_with_one_id_is_private_and_has_the_law() {
    let folder = worker(
        "ts-helper-registration",
        &[(
            "worker.ts",
            r#"function install(id: string, handler: Handler) {
  iii.registerFunction(id, handler, { private: true }) satisfies Fx<Idempotent>
}

install('orders::run', async () => {})
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(found["private"], json!(["orders::run"]));
    assert_eq!(found["laws"], json!({"orders::run": ["idempotent"]}));
    assert_eq!(found["types"], json!([]));
}

/// A caller of a registration helper that does not give the id makes the id
/// not known: the id of the other caller is not the one id of the registration.
#[test]
fn helper_registration_with_a_caller_without_the_id() {
    let folder = worker(
        "ts-helper-default-id",
        &[(
            "worker.ts",
            r#"function install(id = 'billing::run') {
  iii.registerFunction(id, handler, { private: true }) satisfies Fx<Idempotent>
}

install('orders::run')
install()
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(found["private"], json!([]));
    assert_eq!(found["laws"], json!({}));
    assert_eq!(
        found["types"][0]["why"],
        json!("a law goes on the statement that registers one function")
    );
}

/// The target of an observer can be an object with the id: `{"function_id": ..}`.
#[test]
fn observer_target_object() {
    let folder = worker(
        "observer-target",
        &[
            (
                "worker.py",
                "iii.observe(\"orders::created\", {\"function_id\": \"audit::run\"})\n",
            ),
            (
                "worker.ts",
                "iii.observe('orders::paid', { function_id: 'audit::paid', namespace: 'x' })\n",
            ),
        ],
    );
    let found = scan_json(&folder);
    let pairs: Vec<(&str, &str)> = found["observers"]
        .as_array()
        .expect("the observers")
        .iter()
        .map(|o| (o["source"].as_str().unwrap(), o["target"].as_str().unwrap()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("orders::created", "audit::run"),
            ("orders::paid", "audit::paid")
        ]
    );
}

/// `iii.observe(changes(), 'w::b')`: the scan does not know which function `w::b` observes.
#[test]
fn the_target_of_an_observer_with_no_known_source() {
    let folder = worker(
        "observer-no-source",
        &[(
            "worker.ts",
            "iii.observe(changes(), 'audit::run')\n\
             iii.observe({ filters: {} }, { function_id: 'audit::paid' })\n\
             iii.observe('orders::paid', 'audit::all')\n\
             iii.observe(changes(), target())\n",
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        found["unread_sources"],
        json!(["audit::paid", "audit::run"])
    );
    assert_eq!(found["observers"].as_array().map(Vec::len), Some(1));
}

/// The source of an observer is the own `function_id` of the object, and not
/// the `function_id` of a value in it.
#[test]
fn observer_keys_are_the_own_fields() {
    let folder = worker(
        "observer-own-keys",
        &[(
            "worker.ts",
            "iii.observe({ args: { function_id: 'payload::id' }, function_id: 'http::on-request' }, 'orders::create')\n",
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(found["observers"][0]["source"], json!("http::on-request"));
    assert_eq!(
        found["observers"][0]["args"],
        json!("{ function_id: 'payload::id' }")
    );
}

/// TypeScript: `<any>{ .. }` is the object after its type.
#[test]
fn observer_source_with_a_type_assertion() {
    let folder = worker(
        "observer-type-assertion",
        &[(
            "worker.ts",
            "iii.observe(<any>{ function_id: 'http::on-request' }, 'orders::create')\n",
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(found["observers"][0]["source"], json!("http::on-request"));
    assert_eq!(found["observers"][0]["target"], json!("orders::create"));
}

/// Rust: the SDK gives `Source::function(id)`, with more calls after it. The observer can be in a closure
/// that a function of the worker gives to a helper.
#[test]
fn observers_of_a_rust_worker() {
    let main = r#"
mod hook;
use iii_sdk::{self as sdk, Capture, RegisterFunction, Source, Source as From, Target};
const UPDATED: &str = "configuration::on-updated";
fn apply(iii: &IIIClient, slot: &Slot, on: bool) {
    slot.reconcile(on, || {
        iii.observe(
            Source::function(hook::PRE_GENERATE).args(hook::args()),
            hook::GUIDANCE,
        )
    });
}
async fn reload(state: State) { apply(&state.iii, &state.slot, true); }
fn main() {
    iii.register_function("w::on-change", RegisterFunction::new_async(reload));
    iii.observe(
        iii_sdk::Source::function(UPDATED.to_string()).filters(json!({})).capture([Capture::Output]),
        Target::function("w::on-change").namespace("x"),
    );
    iii.observe("orders::paid", "w::paid");
    iii.observe(UPDATED, String::from("w::updated"));
    iii.observe(source_of(UPDATED), "w::no-source");
    iii.observe(Source::other("a::b"), "w::no-function");
    iii.observe(sdk::Source::function("a::as"), "w::as");
    iii.observe(From::function("a::from"), "w::from");
    iii.observe("paid", "w::no-colons");
    iii.observe(own::Source::function("a::own"), "w::own");
    metrics.observe("requests", "POST");
}
mod own {
    pub struct Source;
    impl Source { pub fn function(id: &str) -> String { format!("other::{id}") } }
    fn start(iii: &IIIClient) { iii.observe(Source::function("a::in-own"), "w::own"); }
}
"#;
    let hook = r#"
pub const PRE_GENERATE: &str = "harness::on-pre-generate";
pub const GUIDANCE: &str = "w::guidance";
pub fn args() -> Value { json!({}) }
"#;
    let folder = worker("observer-rust", &[("main.rs", main), ("hook.rs", hook)]);
    let found = scan_json(&folder);
    assert_eq!(
        found["unread_sources"],
        json!([
            "POST",
            "w::no-colons",
            "w::no-function",
            "w::no-source",
            "w::own"
        ])
    );
    let found = found["observers"].as_array().expect("the observers");
    let found = found.iter().map(|o| {
        let functions = o["functions"].as_array().expect("the functions");
        let functions = functions
            .iter()
            .map(|id| id.as_str().unwrap())
            .collect::<Vec<_>>();
        let text = |key: &str| o[key].as_str().unwrap();
        format!(
            "{} -> {} {} {}",
            text("source"),
            text("target"),
            text("args"),
            functions.join(",")
        )
    });
    assert_eq!(
        found.collect::<Vec<_>>(),
        [
            "harness::on-pre-generate -> w::guidance hook::args() w::on-change",
            "configuration::on-updated -> w::on-change  start",
            "orders::paid -> w::paid  start",
            "configuration::on-updated -> w::updated  start",
            "a::as -> w::as  start",
            "a::from -> w::from  start",
        ]
    );
}

/// An id needs no `::`. In Rust, where another type can have the method, the client of the SDK takes it, and
/// what the scan does not know is in `unread_sources`.
#[test]
fn observers_of_ids_with_no_colons() {
    let main = r#"
use std::sync::Arc;
use iii_sdk::{IIIClient, InitOptions, Source, Target, register_worker};
type Client = Arc<IIIClient>;
struct App { iii: Client, metrics: Metrics }
struct Metrics;
impl Metrics { fn observe(&self, name: &str, label: &str) {} }
impl App {
    fn client(&self) -> &IIIClient { &self.iii }
    fn start(&self) {
        self.iii.observe("field", "to-field");
        self.client().observe("method", "to-method");
        self.metrics.observe("requests", "to-metrics");
    }
}
fn parameter(iii: &IIIClient, other: &Metrics) {
    iii.observe("parameter", "to-parameter");
    let again = move || iii.observe("closure", "to-closure");
    other.observe("requests", "to-other");
}
fn main() {
    let iii = register_worker("ws://localhost:1", InitOptions::default());
    iii.observe("paid", "received");
    let copy = Arc::new(iii.clone());
    copy.observe("copy", "to-copy");
    iii.observe(source(), "to-no-source");
    gone::client().observe("gone", "to-gone");
    gone::client().observe(Source::function("sdk"), "to-sdk");
    gone::client().observe("sdk", Target::function("to-target"));
}
"#;
    let folder = worker(
        "observer-no-colons",
        &[
            ("main.rs", main),
            ("a.py", "iii.observe(\"python\", \"to-python\")\n"),
            ("a.ts", "iii.observe('script', 'to-script')\n"),
            (
                "a.go",
                "package a\nfunc start() { iii.Observe(\"go\", \"to-go\") }\n",
            ),
        ],
    );
    let found = scan_json(&folder);
    let all = found["observers"].as_array().expect("the observers");
    let of = |o: &Value, key: &str| o[key].as_str().expect("an id").to_string();
    let pairs: BTreeSet<String> = (all.iter())
        .map(|o| format!("{} -> {}", of(o, "source"), of(o, "target")))
        .collect();
    let expected = [
        "closure -> to-closure",
        "copy -> to-copy",
        "field -> to-field",
        "go -> to-go",
        "method -> to-method",
        "paid -> received",
        "parameter -> to-parameter",
        "python -> to-python",
        "script -> to-script",
        "sdk -> to-sdk",
        "sdk -> to-target",
    ];
    assert_eq!(pairs, expected.map(str::to_string).into());
    assert_eq!(
        found["unread_sources"],
        json!(["to-gone", "to-metrics", "to-no-source", "to-other"])
    );
}

/// A folder under the worker that the scan cannot read is an error, as a file is.
#[cfg(unix)]
#[test]
fn an_unreadable_folder_stops_the_scan() {
    use std::os::unix::fs::PermissionsExt;

    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let locked = Path::new(env!("CARGO_TARGET_TMPDIR")).join("iii-fx-scan/unreadable/sub");
    if locked.exists() {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("unlock");
    }
    let folder = worker(
        "unreadable",
        &[
            ("main.ts", "export const a = 1\n"),
            ("sub/lib.ts", "export const b = 2\n"),
        ],
    );
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock");
    let _restore = Restore(locked.clone());
    if fs::read_dir(&locked).is_ok() {
        return; // root reads every folder
    }
    let error = scan(&folder, None).expect_err("an unreadable folder");
    assert!(format!("{error:#}").contains("sub"), "{error:#}");
    assert!(source_files(&folder).is_err());
}

/// The source files come in the order of Python's `Path` sort: by path parts.
#[test]
fn source_files_sort_by_path_parts() {
    let folder = worker(
        "order",
        &[
            ("src/fx-x.rs", "fn a() {}\n"),
            ("src/fx/mod.rs", "fn b() {}\n"),
        ],
    );
    let names: Vec<String> = source_files(&folder)
        .expect("the source files")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["src/fx/mod.rs", "src/fx-x.rs"]);
}

/// `${x}` in a quoted string is text: only a template string has interpolation.
#[test]
fn dollar_brace_in_a_quoted_string_is_text() {
    let folder = worker(
        "ts-dollar-brace",
        &[(
            "worker.ts",
            "type Log = File<'/work/${archive}/data.log'>\nawait write() satisfies Fx<Write<Log>>\n",
        )],
    );
    assert_eq!(
        effects(&scan_json(&folder)),
        [json!({"kind": "write", "file": "/work/${archive}/data.log"})]
    );
}

/// Python: a big integer in a class that is not an effect definition does not
/// stop the scan, and an effect definition takes the range of u64.
#[test]
fn big_integers_do_not_stop_the_scan() {
    let folder = worker(
        "py-big-int",
        &[(
            "worker.py",
            r#"class Limits:
    MAX = 18446744073709551615
    HEX = 0x10


class Sizes(Enum):
    BIG = 18446744073709551616


class Pg(Host):
    address = Fixed("pg.internal", 18446744073709551615)


fx[Connect[Pg]](connect())
"#,
        )],
    );
    assert_eq!(
        effects(&scan_json(&folder)),
        [json!({"kind": "connect", "host": "pg.internal", "port": 18446744073709551615u64})]
    );
}

/// Python: a field that the effect does not read is not decoded, as
/// `MAX = 18446744073709551616` in a host. A value that the effect reads, as a
/// port out of the range of u64, still stops the scan.
#[test]
fn unused_field_of_an_effect_class_is_not_read() {
    let folder = worker(
        "py-unused-field",
        &[(
            "worker.py",
            r#"class Pg(Host):
    MAX = 18446744073709551616
    address = Fixed("pg.internal", 5432)


fx[Connect[Pg]](connect())
"#,
        )],
    );
    assert_eq!(
        effects(&scan_json(&folder)),
        [json!({"kind": "connect", "host": "pg.internal", "port": 5432})]
    );
    let folder = worker(
        "py-used-field-out-of-range",
        &[(
            "worker.py",
            "class Pg(Host):\n    address = Fixed(\"pg.internal\", 18446744073709551616)\n",
        )],
    );
    let error = scan(&folder, None).expect_err("a port out of the range of u64");
    assert!(
        error.to_string().contains("18446744073709551616"),
        "{error}"
    );
}

#[test]
fn a_syntax_error_is_found_at_its_line() {
    let good = "export const { state } = calls(currentClient)\n";
    assert_eq!(syntax_error(".js", good.as_bytes()).expect("parsed"), None);
    let types = "interface Client {\n  call(r: { id: string }): Promise<unknown>\n}\nexport default function calls(c: () => Client): { a: { b(i: string): Promise<number> } }\nexport {}\n";
    assert_eq!(syntax_error(".ts", types.as_bytes()).expect("parsed"), None);
    // A comment that ends early leaves the rest of the line as code.
    let bad = "/**\n * a */ b */\nexport const x = 1\n";
    assert_eq!(
        syntax_error(".js", bad.as_bytes()).expect("parsed"),
        Some((2, 12))
    );
    let missing = "export type A = {\n  a: string\n";
    assert!(
        syntax_error(".ts", missing.as_bytes())
            .expect("parsed")
            .is_some()
    );
    assert!(syntax_error(".json", b"{}").is_err());
}

/// A `#[path]` module is where rustc reads it: from the folder of the file of
/// the `mod` item, or from the folder of its inline block. The modules are the
/// files that `source_files` does not list: in a skipped folder or out of the
/// worker folder, and the modules of those files in turn. A `mod tests` with no
/// `#[cfg(test)]` is code of the worker.
#[test]
fn rust_path_modules() {
    let root = worker(
        "path-modules",
        &[
            ("w/Cargo.toml", "[package]\nname = \"w\"\n"),
            (
                "w/src/main.rs",
                "#[path = \"vendor/impl/real.rs\"]\nmod x;\n\
                 mod a;\n\
                 mod vendor {\n    #[path = \"other.rs\"]\n    mod inner;\n}\n\
                 /// As `config-client` in the workers of iii-hq/workers.\n\
                 #[path = \"../../shared/src/config.rs\"]\npub(crate) mod config;\n\
                 #[path = \"gone.rs\"]\nmod gone;\n\
                 #[path = \"vendor/gen.rs\"]\nmod generated;\n\
                 #[cfg(test)]\n#[path = \"vendor/check.rs\"]\nmod check;\n\
                 #[path = \"vendor/tests.rs\"]\nmod tests;\n\
                 fn main() {}\n",
            ),
            (
                "w/src/a.rs",
                "mod vendor {\n    #[path = \"b.rs\"]\n    mod b;\n}\n",
            ),
            ("w/src/vendor/impl/real.rs", "pub fn real() {}\n"),
            ("w/src/vendor/other.rs", "pub fn other() {}\n"),
            ("w/src/a/vendor/b.rs", "pub fn b() {}\n"),
            ("w/src/vendor/gen.rs", "// iii:generated\n"),
            ("w/src/vendor/check.rs", "fn t() {}\n"),
            ("w/src/vendor/tests.rs", "fn t() {}\n"),
            (
                "shared/src/config.rs",
                "#[path = \"impl/real.rs\"]\nmod x;\nmod helpers;\n",
            ),
            ("shared/src/impl/real.rs", "pub fn real() {}\n"),
            ("shared/src/helpers.rs", "pub fn h() {}\n"),
        ],
    );
    let root = fs::canonicalize(&root).expect("canonical");
    let found = iii_fx_scan::path_modules(&root.join("w"), &[]).expect("the path modules");
    let found: Vec<String> = found
        .iter()
        .map(|file| {
            let file = file.strip_prefix(&root).expect("under the root");
            file.to_string_lossy().replace('\\', "/")
        })
        .collect();
    assert_eq!(
        found,
        [
            "shared/src/config.rs",
            "shared/src/helpers.rs",
            "shared/src/impl/real.rs",
            "w/src/a/vendor/b.rs",
            "w/src/vendor/impl/real.rs",
            "w/src/vendor/other.rs",
            "w/src/vendor/tests.rs",
        ]
    );
    // A folder with no Rust code has no path modules.
    assert!(
        iii_fx_scan::path_modules(&root.join("none"), &[])
            .expect("none")
            .is_empty()
    );
}

/// For a build: each module with the path that rustc opens, through the links
/// of the host, and the crate root behind a link to a folder. The interface
/// keeps the canonical list.
#[cfg(unix)]
#[test]
fn rust_path_modules_for_a_build_keep_the_declared_paths() {
    let root = worker(
        "path-modules-declared",
        &[
            ("w/Cargo.toml", "[package]\nname = \"w\"\n"),
            (
                "shared-src/main.rs",
                "mod util;\n#[path = \"../alias/x.rs\"]\nmod x;\nfn main() {}\n",
            ),
            ("shared-src/util.rs", ""),
            ("real/x.rs", ""),
        ],
    );
    let root = fs::canonicalize(&root).expect("canonical");
    std::os::unix::fs::symlink("../shared-src", root.join("w/src")).expect("a link");
    std::os::unix::fs::symlink("real", root.join("alias")).expect("a link");
    let found = iii_fx_scan::path_modules_declared(&root.join("w"), &[]).expect("the modules");
    let src = root.join("w/src");
    assert_eq!(
        found,
        [
            (src.join("../alias/x.rs"), root.join("real/x.rs")),
            (src.join("main.rs"), root.join("shared-src/main.rs")),
            (src.join("util.rs"), root.join("shared-src/util.rs")),
        ]
    );
    // The interface does not follow the link to the folder.
    assert!(
        iii_fx_scan::path_modules(&root.join("w"), &[])
            .expect("the path modules")
            .is_empty()
    );
}

/// For a build, a `mod x;` whose folder is a link (`src/util -> ../ext-util`)
/// is read through it; a link that no `mod` names is not. The interface keeps
/// its list.
#[cfg(unix)]
#[test]
fn rust_mod_files_for_a_build_go_through_a_link_to_a_folder() {
    let root = worker(
        "path-modules-mod-link",
        &[
            ("w/Cargo.toml", "[package]\nname = \"w\"\n"),
            ("w/src/main.rs", "mod util;\nfn main() {}\n"),
            ("ext-util/mod.rs", "mod helper;\n"),
            ("ext-util/helper.rs", ""),
            ("junk/x.rs", ""),
        ],
    );
    let root = fs::canonicalize(&root).expect("canonical");
    std::os::unix::fs::symlink("../../ext-util", root.join("w/src/util")).expect("a link");
    std::os::unix::fs::symlink("../../junk", root.join("w/src/junk")).expect("a link");
    let found = iii_fx_scan::path_modules_declared(&root.join("w"), &[]).expect("the modules");
    let util = root.join("w/src/util");
    assert_eq!(
        found,
        [
            (util.join("helper.rs"), root.join("ext-util/helper.rs")),
            (util.join("mod.rs"), root.join("ext-util/mod.rs")),
        ]
    );
    assert!(
        iii_fx_scan::path_modules(&root.join("w"), &[])
            .expect("the path modules")
            .is_empty()
    );
}

/// The paths that rustc reads (its dep-info gives the same files): a
/// `main.rs` that is a module and not a crate root keeps its inline modules in
/// `main/`; a raw or escaped string; a `mod` in a function body, from the
/// folder of the module of the body. A test function is not read.
#[test]
fn rust_path_modules_as_rustc_reads_them() {
    let folder = worker(
        "path-modules-rustc",
        &[
            (
                "src/main.rs",
                "mod cli;\nmod a;\n\
                 #[path = r#\"vendor/raw.rs\"#]\nmod raw;\n\
                 #[path = \"vendor/esc\\x61pe.rs\"]\nmod escape;\n\
                 fn main() {\n    #[path = \"vendor/body.rs\"]\n    mod body;\n}\n\
                 #[test]\nfn t() {\n    #[path = \"vendor/t.rs\"]\n    mod t;\n}\n",
            ),
            ("src/cli/mod.rs", "mod main;\n"),
            (
                "src/cli/main.rs",
                "mod inner {\n    #[path = \"vendor/leaf.rs\"]\n    mod leaf;\n}\n",
            ),
            (
                "src/a.rs",
                "fn f() {\n    #[path = \"vendor/fa.rs\"]\n    mod fa;\n    \
                 mod m {\n        #[path = \"vendor/y.rs\"]\n        mod y;\n    }\n}\n",
            ),
            (
                "src/bin/tool/main.rs",
                "mod inline {\n    #[path = \"vendor/tool.rs\"]\n    mod tool;\n}\nfn main() {}\n",
            ),
            ("src/cli/main/inner/vendor/leaf.rs", "pub fn f() {}\n"),
            ("src/cli/inner/vendor/leaf.rs", "pub fn not_read() {}\n"),
            ("src/vendor/raw.rs", "pub fn f() {}\n"),
            ("src/vendor/escape.rs", "pub fn f() {}\n"),
            ("src/vendor/body.rs", "pub fn f() {}\n"),
            ("src/vendor/fa.rs", "pub fn f() {}\n"),
            ("src/vendor/t.rs", "pub fn f() {}\n"),
            ("src/m/vendor/y.rs", "pub fn f() {}\n"),
            ("src/bin/tool/inline/vendor/tool.rs", "pub fn f() {}\n"),
        ],
    );
    let folder = fs::canonicalize(&folder).expect("canonical");
    let found: Vec<String> = iii_fx_scan::path_modules(&folder, &[])
        .expect("the path modules")
        .iter()
        .map(|file| {
            let file = file.strip_prefix(&folder).expect("in the folder");
            file.to_string_lossy().replace('\\', "/")
        })
        .collect();
    assert_eq!(
        found,
        [
            "src/bin/tool/inline/vendor/tool.rs",
            "src/cli/main/inner/vendor/leaf.rs",
            "src/m/vendor/y.rs",
            "src/vendor/body.rs",
            "src/vendor/escape.rs",
            "src/vendor/fa.rs",
            "src/vendor/raw.rs",
        ]
    );
}

/// The errors of a function in each language, and the ways that the scan cannot read them.
#[test]
fn the_errors_of_a_function_are_on_its_registration() {
    let read = |file: &str, text: &str| {
        let folder = worker("throws", &[(file, text)]);
        let json = scan_json(&folder);
        let why = json["types"].as_array().expect("types").iter();
        let why: Vec<String> = why.map(|t| t["why"].as_str().unwrap().into()).collect();
        (json["throws"].clone(), json["laws"].clone(), why)
    };
    let both = json!({"w::a": ["NOT_FOUND", "SOLD_OUT"]});
    let typescript = |stated: &str| {
        let text = format!(
            "import {{ registerWorker }} from 'iii-sdk'\nconst iii = registerWorker('x')\n\
             iii.registerFunction('w::a', async (p) => {{\n  return p\n}}) satisfies Fx<{stated}>\n"
        );
        read("worker.ts", &text)
    };
    assert_eq!(
        typescript("Throws<'SOLD_OUT' | 'NOT_FOUND'>"),
        (both.clone(), json!({}), vec![])
    );
    assert_eq!(
        typescript("Idempotent & fx.Throws<'SOLD_OUT' | \"NOT_FOUND\">"),
        (both.clone(), json!({"w::a": ["idempotent"]}), vec![])
    );
    assert_eq!(typescript("Throws<'A&B'>").0, json!({"w::a": ["A&B"]}));
    let (throws, _, why) = typescript("Throws<Codes>");
    assert_eq!(throws, json!(null));
    assert!(
        why[0].starts_with("no definition of the error `Codes`"),
        "{why:?}"
    );
    let python = "from iii import register_worker\nfrom iii.fx import Throws, fx\n\
                  iii = register_worker('x')\n\ndef a(p):\n    return p\n\n\
                  fx[Throws[Literal['SOLD_OUT', \"NOT_FOUND\"]]](iii.register_function('w::a', a))\n";
    assert_eq!(read("worker.py", python), (both.clone(), json!({}), vec![]));
    let rust = |stated: &str| {
        let text = format!(
            "struct SoldOut;\nimpl ErrorCode for SoldOut {{ const CODE: &'static str = \"SOLD_OUT\"; }}\n\
             struct NotFound;\nimpl fx::ErrorCode for NotFound {{ const CODE: &str = \"NOT_FOUND\"; }}\n\
             struct Made;\nimpl ErrorCode for Made {{ const CODE: &str = concat!(\"A\", \"B\"); }}\n\
             fn main() {{\n    iii.register_function(\"w::a\", RegisterFunction::new_async(a){stated});\n}}\n\
             async fn a(p: In) -> Out {{\n    p\n}}\n"
        );
        read("src/main.rs", &text)
    };
    assert_eq!(
        rust(".fx::<Throws<(SoldOut, NotFound)>>()"),
        (both.clone(), json!({}), vec![])
    );
    assert_eq!(
        rust(".fx::<Throws<SoldOut>>().fx::<Idempotent>().fx::<Throws<NotFound>>()"),
        (both.clone(), json!({"w::a": ["idempotent"]}), vec![])
    );
    assert_eq!(
        rust(".fx::<Throws<Made>>()").2,
        ["the code of `Made` is not a fixed text"]
    );
    let go = "package main\n\ntype SoldOut struct{}\n\nfunc (SoldOut) Code() string { return \"SOLD_OUT\" }\n\n\
              type NotFound struct{}\n\nfunc (NotFound) Code() string { return \"NOT_FOUND\" }\n\n\
              func a(ctx context.Context, p In) (Out, error) {\n\treturn p, nil\n}\n\n\
              func main() {\n\tfx.Do[fx.Throws[SoldOut]](fx.Do[fx.Throws[NotFound]](client.RegisterFunction(\"w::a\", a)))\n}\n";
    assert_eq!(read("main.go", go), (both, json!({}), vec![]));
}

/// The calls of other code in Go and Python: not the ones that only make a value, and the ones that a
/// condition on their line can skip.
#[test]
fn the_calls_of_other_code_and_the_ones_that_a_line_can_skip() {
    let read = |file: &str, text: &str| {
        let folder = worker("outside", &[(file, text)]);
        let scan = scan(&folder, None).expect("the scan");
        let calls = scan.outside[file].iter();
        calls
            .map(|call| {
                let skip = if call.can_skip { " ?" } else { "" };
                let typed = if call.typed { " typed" } else { "" };
                format!("{} {}{skip}{typed}", call.line, call.what)
            })
            .collect::<Vec<_>>()
    };
    let python = r#"import json, stripe
from datetime import datetime
from iii.fx import fx, Write

client = make()

def own(x):
    return x

def a(p):
    name = p.get("name") or str(len(p))
    at = datetime.now().isoformat()
    ok = p["new"] and stripe.charge(json.dumps(p))
    fx[Write[Store]](client.get("/x")) if ok else own(p)
    rows = [client.put(x) for x in client.all()]
    if ok: client.close()
    if ok:
        client.close()
    return (
        name or
        client.find(at)
    )
"#;
    assert_eq!(
        read("worker.py", python),
        [
            "5 make",
            "13 stripe.charge ?",
            "14 client.get ? typed",
            "15 client.put ?",
            "15 client.all",
            "16 client.close ?",
            "18 client.close",
            "19 client.find ?",
        ]
    );
    let go = r#"package main

import (
	"context"
	"encoding/base64"
	"fmt"
	"net/http"
	"strings"
)

type Out struct{ N int64 }

func own(x string) bool { return x == "" }

func a(ctx context.Context, p In, db *sql.DB) (Out, error) {
	ctx, cancel := context.WithTimeout(ctx, 5)
	defer cancel()
	trim := func(x string) string { return strings.TrimSpace(x) }
	if p.Name != "" && own(trim(p.Name)) || db.PingContext(ctx) == nil {
		fmt.Println(base64.StdEncoding.EncodeToString([]byte(p.Name)), p.GetName())
	}
	res, err := fx.Do2[fx.Get[Feed]](http.Get(p.Url))
	return Out{N: int64(len(p.Name))}, err
}
"#;
    assert_eq!(
        read("main.go", go),
        ["19 db.PingContext ?", "22 http.Get typed"]
    );
}
