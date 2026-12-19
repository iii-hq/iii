// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Code of real workers that the scan did not read, and the registrations
//! whose code it cannot read (`unread`).
//!
//! ```text
//! storage  a `// comment` between the id and the handler: the handler was the comment
//! kanban   register(ctx, "a::b", f) -> register_with(ctx, id, None, f) -> register_function(id, ..)
//! unread   a handler of another crate, an id that the scan cannot read, a call
//!          through a field that holds a function
//! review   a comment between the parameters of a helper; a Rust call of another
//!          function of the same name; Python `call_async` and `CallRequest`
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::scan;
use serde_json::{Value, json};

/// A new worker folder with these files, under the temp folder of the tests.
fn worker(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-missed")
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

fn scan_json(folder: &Path) -> Value {
    serde_json::to_value(scan(folder, None).expect("the scan")).expect("JSON")
}

/// The call to `target`.
fn call(scan: &Value, target: &str) -> Value {
    scan["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .find(|call| call["target"] == target)
        .unwrap_or_else(|| panic!("no call to {target} in {scan:#}"))
        .clone()
}

fn ids(scan: &Value) -> Vec<String> {
    scan["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .cloned()
        .collect()
}

/// The files of the lines of a function.
fn files_of(scan: &Value, id: &str) -> Vec<String> {
    let mut files: Vec<String> = scan["functions"][id]
        .as_array()
        .unwrap_or_else(|| panic!("no function {id} in {scan:#}"))
        .iter()
        .map(|lines| lines[0].as_str().expect("a file").to_string())
        .collect();
    files.dedup();
    files
}

const CONFIGURATION: &str = r#"use iii_sdk::CallRequest;

#[async_trait]
pub trait ConfigStore: Send + Sync {
    async fn set(&self, value: Value) -> Result<Value, String>;
}

pub struct EngineStore {
    iii: III,
}

#[async_trait]
impl ConfigStore for EngineStore {
    async fn set(&self, value: Value) -> Result<Value, String> {
        self.iii
            .call(
                CallRequest {
                    function_id: "configuration::set".to_string(),
                    payload: json!({ "value": value }),
                    action: None,
                    timeout_ms: None,
                }
                .namespace("default"),
            )
            .await
            .map_err(|e| e.to_string())
    }
}
"#;

const BUCKETS: &str = r#"use crate::configuration::ConfigStore;

pub async fn save(store: &dyn ConfigStore, req: Value) -> Result<Value, String> {
    write_with_retry(store, req).await
}

pub async fn delete(store: &dyn ConfigStore, req: Value) -> Result<Value, String> {
    write_with_retry(store, req).await
}

pub(crate) async fn write_with_retry(store: &dyn ConfigStore, value: Value) -> Result<Value, String> {
    store.set(value).await
}
"#;

/// storage: a comment between the id and the handler of a Rust registration is
/// not its handler. The handler is the closure: its reach goes to `set` of the
/// trait object, and to the call of `configuration::set`, which the start alone
/// owned before.
#[test]
fn rust_a_comment_between_the_arguments_is_not_the_handler() {
    let folder = worker(
        "rust-comment-argument",
        &[
            (
                "src/main.rs",
                r#"mod buckets;
mod configuration;

use iii_sdk::{RegisterFunction, register_worker};

#[tokio::main]
async fn main() {
    let iii = register_worker("ws://localhost:49134");
    let store: Arc<dyn configuration::ConfigStore> = Arc::new(configuration::EngineStore { iii: iii.clone() });
    {
        let rt = store.clone();
        iii.register_function(
            "storage::saveBucket",
            // Unknown keys and wrong-typed fields are CONFIG_ERROR.
            RegisterFunction::new_async(move |req: serde_json::Value| {
                let rt = rt.clone();
                async move { buckets::save(rt.as_ref(), req).await }
            })
            .description("Save a bucket."),
        );
    }
    {
        let rt = store.clone();
        iii.register_function(
            "storage::deleteBucket",
            /* a block comment */ RegisterFunction::new_async(move |req: serde_json::Value| {
                let rt = rt.clone();
                async move { buckets::delete(rt.as_ref(), req).await }
            }),
        );
    }
}
"#,
            ),
            ("src/buckets.rs", BUCKETS),
            ("src/configuration.rs", CONFIGURATION),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(
        call(&found, "configuration::set")["functions"],
        json!(["storage::deleteBucket", "storage::saveBucket"])
    );
    for id in ["storage::deleteBucket", "storage::saveBucket"] {
        assert_eq!(
            files_of(&found, id),
            ["src/buckets.rs", "src/configuration.rs", "src/main.rs"],
            "{id}"
        );
    }
    assert!(found.get("unread").is_none(), "{found:#}");
}

const KANBAN_STORE: &str = r#"pub struct BoardStore {}

impl BoardStore {
    pub async fn update<T>(&self, mutate: impl FnOnce(&mut Board) -> Result<T, String>) -> Result<T, String> {
        let mut board = Board::default();
        let out = mutate(&mut board)?;
        write_board(&board).await?;
        Ok(out)
    }
}

pub async fn write_board(board: &Board) -> Result<(), String> {
    tokio::fs::write("board.json", board.text()).await.fx::<Write<BoardFile>>()
}
"#;

/// kanban: a registration through two helpers. `register` passes its id to
/// `register_with`, which registers it. Each caller of `register` with a fixed
/// id registers a function, whose handler is the function it passes.
#[test]
fn rust_a_registration_through_two_helpers() {
    let folder = worker(
        "rust-two-helpers",
        &[
            (
                "src/main.rs",
                r#"mod functions;
mod store;

fn main() {
    let ctx = Arc::new(Ctx::default());
    functions::register_functions(&ctx);
}
"#,
            ),
            (
                "src/functions.rs",
                r#"use iii_sdk::{CallRequest, RegisterFunction};

async fn ticket_update(ctx: Arc<Ctx>, input: Value) -> Result<Value, Error> {
    ctx.store.update(|board| board.touch(&input)).await?;
    ctx.iii.call(CallRequest::new("kanban::on-change", json!({}))).await
}

async fn config_info(_ctx: Arc<Ctx>, _input: Value) -> Result<Value, Error> {
    Ok(json!({}))
}

fn register<I, O, F, Fut>(ctx: &Arc<Ctx>, id: &'static str, description: &'static str, handler: F)
where
    F: Fn(Arc<Ctx>, I) -> Fut + Send + Sync + 'static,
{
    register_with(ctx, id, description, None, handler);
}

fn register_with<I, O, F, Fut>(
    ctx: &Arc<Ctx>,
    id: &'static str,
    description: &'static str,
    metadata: Option<Value>,
    handler: F,
) where
    F: Fn(Arc<Ctx>, I) -> Fut + Send + Sync + 'static,
{
    let captured = ctx.clone();
    let function =
        RegisterFunction::new_async(move |input: I| handler(captured.clone(), input)).description(description);
    ctx.iii.register_function(id, function);
}

pub fn register_functions(ctx: &Arc<Ctx>) {
    register(ctx, "kanban::config::info", "Settings.", config_info);
    register(ctx, "kanban::ticket::update", "Update a ticket.", ticket_update);
    register_with(ctx, "kanban::mention::get", "Mentions.", None, config_info);
}
"#,
            ),
            ("src/store.rs", KANBAN_STORE),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(
        ids(&found),
        [
            "kanban::config::info",
            "kanban::mention::get",
            "kanban::ticket::update"
        ]
    );
    assert_eq!(
        call(&found, "kanban::on-change")["functions"],
        json!(["kanban::ticket::update"])
    );
    let write = found["types"]
        .as_array()
        .expect("the types")
        .iter()
        .find(|t| t["file"] == "src/store.rs")
        .unwrap_or_else(|| panic!("no type in src/store.rs: {found:#}"));
    assert_eq!(write["functions"], json!(["kanban::ticket::update"]));
    assert!(found.get("unread").is_none(), "{found:#}");
}

/// Python: the id of an engine call through two helpers: `send` calls with its
/// parameter, `notify` passes its own parameter to `send`, and the handler
/// passes a fixed text to `notify`.
#[test]
fn python_an_engine_call_through_two_helpers() {
    let folder = worker(
        "python-two-helpers",
        &[(
            "worker.py",
            r#"from iii import register_worker

iii = register_worker("ws://localhost:49134")


def send(function_id, payload):
    return iii.call({"function_id": function_id, "payload": payload})


def notify(function_id):
    return send(function_id, {})


def review(payload):
    notify("audit::log")
    return payload


iii.register_function("audit::review", review)
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        call(&found, "audit::log"),
        json!({"file": "worker.py", "line": 15, "target": "audit::log", "how": "helper",
               "text": "\"audit::log\"", "functions": ["audit::review"]})
    );
}

/// A helper that passes its parameter to itself: the scan ends, and the fixed
/// text of the first caller is the id.
#[test]
fn rust_a_helper_that_calls_itself() {
    let folder = worker(
        "rust-recursive-helper",
        &[(
            "src/main.rs",
            r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

fn relay(id: &str, n: u32) {
    if n > 0 {
        relay(id, n - 1)
    } else {
        iii().call(CallRequest::new(id, json!({})));
    }
}

async fn handle(input: Value) -> Value {
    relay("out::deep", 3);
    input
}

fn main() {
    let iii = register_worker("ws://localhost:49134");
    iii.register_function("w::deep", RegisterFunction::new_async(handle));
}
"#,
        )],
    );
    let found = scan_json(&folder);
    // One call: the recursive caller `relay(id, n - 1)` passes the parameter on, and
    // is no call with an id that the scan cannot read.
    assert_eq!(
        found["calls"],
        json!([{"file": "src/main.rs", "line": 12, "target": "out::deep", "how": "helper",
                "text": "\"out::deep\"", "functions": ["w::deep"]}]),
        "{found:#}"
    );
    assert_eq!(found["unread"], Value::Null, "{found:#}");
}

/// Two parameters of one helper reach one caller: each argument is a call.
/// `relay` sends `a` or `b`, and `outer` passes both on: the scan keeps
/// `state::set` and `state::get` of the one call of `outer`.
#[test]
fn rust_two_parameters_reach_one_caller() {
    let folder = worker(
        "rust-two-parameters",
        &[(
            "src/main.rs",
            r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

fn send(id: &str) {
    iii().call(CallRequest::new(id, json!({})));
}

fn relay(a: &str, b: &str, write: bool) {
    if write { send(a) } else { send(b) }
}

fn outer(x: &str, y: &str, write: bool) {
    relay(x, y, write)
}

async fn handle(input: Value) -> Value {
    outer("state::set", "state::get", input["write"] == true);
    input
}

fn main() {
    let iii = register_worker("ws://localhost:49134");
    iii.register_function("w::h", RegisterFunction::new_async(handle));
}
"#,
        )],
    );
    let found = scan_json(&folder);
    let at = |call: Value| {
        (
            call["line"].clone(),
            call["how"].clone(),
            call["functions"].clone(),
        )
    };
    let want = (json!(16), json!("helper"), json!(["w::h"]));
    assert_eq!(at(call(&found, "state::set")), want, "{found:#}");
    assert_eq!(at(call(&found, "state::get")), want, "{found:#}");
    assert_eq!(
        found["calls"].as_array().map(Vec::len),
        Some(2),
        "{found:#}"
    );
}

/// A comment in the type arguments of a marker is not its type: TypeScript
/// `satisfies Fx</* .. */ Idempotent>`, Go `fx.Do[/* .. */ fx.Call[Log]]`.
#[test]
fn a_comment_in_a_marker_is_not_its_type() {
    let ts = worker(
        "ts-marker-comment",
        &[(
            "worker.ts",
            r#"import { registerWorker } from 'iii-sdk'
const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('w::save', async (input) => {
  return input
}) satisfies Fx</* a law */ Idempotent>
"#,
        )],
    );
    let found = scan_json(&ts);
    assert_eq!(
        found["laws"],
        json!({"w::save": ["idempotent"]}),
        "{found:#}"
    );

    let go = worker(
        "go-marker-comment",
        &[(
            "main.go",
            r#"package main

import "stock/fx"

type Log struct{}

func (Log) ID() string { return "audit::log" }

func main() {
	fx.Do[/* the log */ fx.Call[Log]](log())
}
"#,
        )],
    );
    let found = scan_json(&go);
    let effects: Vec<Value> = found["types"]
        .as_array()
        .expect("the types")
        .iter()
        .map(|t| t["effect"].clone())
        .collect();
    assert_eq!(
        effects,
        [json!({"kind": "call", "function": "audit::log"})],
        "{found:#}"
    );
}

/// The registrations whose code the scan cannot read: a handler that is no
/// function of the worker, and an id that it cannot read. A handler that the
/// worker defines, and a closure, are read.
#[test]
fn rust_registrations_whose_code_the_scan_cannot_read() {
    let folder = worker(
        "rust-unread",
        &[(
            "src/main.rs",
            r#"use iii_sdk::{RegisterFunction, register_worker};

async fn local(input: Value) -> Value {
    input
}

fn main() {
    let iii = register_worker("ws://localhost:49134");
    let name = worker_name();
    iii.register_function("x::foreign", RegisterFunction::new_async(other_crate::handle));
    iii.register_function(&format!("{name}::ui"), RegisterFunction::new_async(local));
    iii.register_function("x::local", RegisterFunction::new_async(local));
    iii.register_function("x::closure", RegisterFunction::new(|event: Value| Ok::<_, Error>(event)));
}
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        ids(&found),
        ["x::closure", "x::foreign", "x::local"],
        "{found:#}"
    );
    assert_eq!(
        found["unread"],
        json!([
            {"file": "src/main.rs", "line": 10, "id": "x::foreign",
             "why": "its handler `RegisterFunction::new_async(other_crate::handle)` is no function that the scan finds in the worker"},
            {"file": "src/main.rs", "line": 11, "id": null, "why": "the scan cannot read its id"}
        ])
    );
}

/// JavaScript, as Rust: a handler imported from a package is no function of
/// the worker, and an id with a substitution is not read.
#[test]
fn javascript_registrations_whose_code_the_scan_cannot_read() {
    let folder = worker(
        "javascript-unread",
        &[(
            "worker.js",
            r#"import { registerWorker } from 'iii-sdk'
import { handle } from 'other-package'

const iii = registerWorker(process.env.III_URL)

async function local(data) { return data }

iii.registerFunction('x::foreign', handle)
iii.registerFunction('x::local', local)
iii.registerFunction(`${process.env.NAME}::ui`, local)
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(ids(&found), ["x::foreign", "x::local"], "{found:#}");
    assert_eq!(
        found["unread"],
        json!([
            {"file": "worker.js", "line": 8, "id": "x::foreign",
             "why": "its handler `handle` is no function that the scan finds in the worker"},
            {"file": "worker.js", "line": 10, "id": null, "why": "the scan cannot read its id"}
        ])
    );
}

/// A comment between the parameters of a helper is no parameter (Rust, JavaScript).
#[test]
fn a_comment_between_the_parameters_of_a_helper_is_not_a_parameter() {
    let folder = worker(
        "comment-between-parameters",
        &[
            (
                "src/main.rs",
                r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

fn register(
    iii: &III,
    // the id
    id: &'static str,
    handler: Handler,
) {
    iii.register_function(id, RegisterFunction::new_async(handler));
}

fn send(/* the target */ id: &str, ns: &str) {
    iii().call(CallRequest::new(id, json!({})).namespace(ns));
}

async fn handle_a(input: Value) -> Value {
    send("audit::log", "default");
    input
}

fn main() {
    let iii = register_worker("ws://localhost:49134");
    register(&iii, "w::a", handle_a);
}
"#,
            ),
            (
                "worker.js",
                r#"import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

async function handleJ(data) { return data }

function register(/* the id */ id, handler) {
  iii.registerFunction(id, handler)
}

register('w::j', handleJ)
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(ids(&found), ["w::a", "w::j"], "{found:#}");
    assert_eq!(call(&found, "audit::log")["functions"], json!(["w::a"]));
    assert_eq!(found["unread"], Value::Null, "{found:#}");
}

/// Rust has no default parameter: `configuration::register(&iii, seed)` is no
/// call of the helper `register(ctx, id, description, handler)` (kanban).
#[test]
fn rust_a_call_with_another_number_of_arguments_is_another_function() {
    let folder = worker(
        "rust-arity",
        &[
            (
                "src/main.rs",
                r#"mod configuration;
use iii_sdk::{RegisterFunction, register_worker};

fn register(ctx: &Ctx, id: &'static str, description: &'static str, handler: Handler) {
    ctx.iii.register_function(id, RegisterFunction::new_async(handler));
}

async fn get(input: Value) -> Value {
    input
}

fn main() {
    let ctx = make_ctx();
    register(&ctx, "w::get", "gets", get);
    configuration::register(&ctx.iii, seed());
}
"#,
            ),
            (
                "src/configuration.rs",
                r#"pub async fn register(iii: &III, seed: Option<Value>) -> Result<(), String> {
    Ok(())
}
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(ids(&found), ["w::get"], "{found:#}");
    assert_eq!(found["unread"], Value::Null, "{found:#}");
}

/// A Rust call through a field that holds a function: the scan does not follow
/// it. The function that the field holds is code of the start.
#[test]
fn rust_a_call_through_a_field_that_holds_a_function() {
    let folder = worker(
        "rust-field-function",
        &[(
            "src/main.rs",
            r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

struct Ctx { save: fn(&str) -> std::io::Result<()> }

fn save_file(x: &str) -> std::io::Result<()> {
    if x == "rare" {
        std::fs::write("/work/rare", x)?;
        iii().call(CallRequest::new("x::saved", json!({})));
    }
    Ok(())
}

async fn handle(ctx: Arc<Ctx>, input: Value) -> Value {
    (ctx.save)("x").ok();
    input
}

fn main() {
    let ctx = Arc::new(Ctx { save: save_file });
    let iii = register_worker("ws://localhost:49134");
    let c = ctx.clone();
    iii.register_function("w::h", RegisterFunction::new_async(move |i| handle(c.clone(), i)));
}
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        found["unread"],
        json!([{"file": "src/main.rs", "line": 14, "id": "w::h",
                "why": "it calls the function that `ctx.save` holds, which the scan does not follow"}]),
        "{found:#}"
    );
    assert_eq!(call(&found, "x::saved")["functions"], json!(["start"]));
}

/// Python: `call_async`, `trigger_async`, and a `CallRequest` with `function_id`;
/// a `CallRequest` with `observer` is no call with an id.
#[test]
fn python_async_calls_and_a_call_request() {
    let folder = worker(
        "python-async-calls",
        &[(
            "worker.py",
            r#"from iii import register_worker, CallRequest

iii = register_worker("ws://localhost:49134")


async def review(data):
    await iii.call_async({"function_id": "audit::log", "payload": data})
    await iii.trigger_async({"function_id": "audit::note", "payload": data})
    return data


def audit(data):
    iii.call(request=CallRequest(function_id="audit::keyed", payload=data))
    iii.call(CallRequest(observer=OBSERVER, payload=data))
    iii.call(CallRequest(observer=OBSERVER, function_id=None, payload=data))
    return iii.call(CallRequest(function_id="audit::write", payload=data))


iii.register_function("w::review", review)
iii.register_function("w::audit", audit)
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        call(&found, "audit::log")["functions"],
        json!(["w::review"])
    );
    assert_eq!(
        call(&found, "audit::note")["functions"],
        json!(["w::review"])
    );
    assert_eq!(
        call(&found, "audit::write")["functions"],
        json!(["w::audit"])
    );
    assert_eq!(
        call(&found, "audit::keyed")["functions"],
        json!(["w::audit"])
    );
    // A call through an observer names no function: the observer's target runs.
    assert_eq!(
        found["calls"].as_array().map(Vec::len),
        Some(4),
        "{found:#}"
    );
}

/// The field check reads only a field in parentheses: a closure called at once
/// and a name in parentheses are code that the scan reads. A Rust method called
/// by its path has its `self` first, and a typed `self` is no parameter.
#[test]
fn rust_parentheses_and_self() {
    let folder = worker(
        "rust-parentheses-self",
        &[(
            "src/main.rs",
            r#"use iii_sdk::{RegisterFunction, register_worker};

struct Reg { iii: III }

impl Reg {
    fn register_ref(&self, id: &'static str, handler: Handler) {
        self.iii.register_function(id, RegisterFunction::new_async(handler));
    }
    fn register_arc(self: &Arc<Self>, id: &'static str, handler: Handler) {
        self.iii.register_function(id, RegisterFunction::new_async(handler));
    }
}

async fn iife(input: Value) -> Value {
    let ok = (|| -> std::io::Result<bool> { Ok(true) })();
    input
}

async fn named(input: Value) -> Value {
    let h = save;
    (h)(input)
}

fn save(input: Value) -> Value {
    input
}

fn reg2(reg: &Reg, id: &'static str, handler: Handler) {
    reg.iii.register_function(id, RegisterFunction::new_async(handler));
}

fn main() {
    let reg = Arc::new(Reg { iii: register_worker("ws://localhost:49134") });
    reg2(&reg, "w::free", save);
    Reg::register_ref(&reg, "w::path", iife);
    reg.register_arc("w::arc", named);
    other::reg2(&reg, "x::not-a-registration", 5, 6);
}
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(ids(&found), ["w::arc", "w::free", "w::path"], "{found:#}");
    assert_eq!(found["unread"], Value::Null, "{found:#}");
}
