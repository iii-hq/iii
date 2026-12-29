// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The reach of a function: a member call (`x.f()`) finds a method, or a
//! free function that something can hold, and not each free function named `f`.
//!
//! ```text
//! Path(p).read_text()      no local `def read_text`: it is a method of Path
//! helpers.flush(x)         `flush` of helpers.py: a module that the worker imports
//! holder.save(x)           `save`, which the code puts in `holder` (a value)
//! events.register("a", f)  not a call of the local registration helper `register`
//! ```
//!
//! Each case has a call to the engine in the helper: the functions of that call
//! are the functions that reach the helper.

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::scan;
use serde_json::{Value, json};

/// A new worker folder with these files, under the temp folder of the tests.
fn worker(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-reach")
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

/// The functions of the engine call to `target`.
fn callers(scan: &Value, target: &str) -> Value {
    scan["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .find(|call| call["target"] == target)
        .unwrap_or_else(|| panic!("no call to {target} in {scan:#}"))["functions"]
        .clone()
}

/// The functions of the effect type on `line`.
fn type_functions(scan: &Value, line: u64) -> Value {
    scan["types"]
        .as_array()
        .expect("the types")
        .iter()
        .find(|found| found["line"] == line)
        .unwrap_or_else(|| panic!("no type on line {line} in {scan:#}"))["functions"]
        .clone()
}

/// The shape of the smoke worker `fxprobe`: `whoami` calls the method
/// `Path.read_text`, and a local helper has the same name. The lines of the
/// helper are not lines of `whoami`: they do not run in its case, and the
/// check then cannot grade it `confirmed`. Its type is not one of `whoami`.
#[test]
fn python_method_call_does_not_reach_a_free_function_of_its_name() {
    let folder = worker(
        "python-method-name",
        &[(
            "main.py",
            r#"from pathlib import Path

from iii import register_worker
from iii.fx import Env, Folder, Read, fx


class Data(Folder):
    path = Env("DATA_DIR")


iii = register_worker()


def read_text(path):
    return fx[Read[Data]](open(path)).read()


def whoami(payload):
    return {"version": Path("/proc/version").read_text()}


def load(payload):
    return {"text": read_text(payload["path"])}


iii.register_function("probe::whoami", whoami)
iii.register_function("probe::load", load)
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        found["functions"],
        json!({
            "probe::load": [["main.py", 14, 15], ["main.py", 22, 23], ["main.py", 27, 27]],
            "probe::whoami": [["main.py", 18, 19], ["main.py", 26, 26]]
        })
    );
    assert_eq!(type_functions(&found, 15), json!(["probe::load"]));
}

/// A member call with the name of a local registration helper is not a
/// registration. Else `events.register("probe::hook", ...)` makes a function
/// `probe::hook` there, and the reach of `probe::subscribe` stops at it: the
/// write of `write_out`, which a hook of `probe::subscribe` runs, is no
/// effect of `probe::subscribe`, and nothing runs it in its case.
#[test]
fn python_member_call_is_not_a_call_of_the_registration_helper() {
    let folder = worker(
        "python-phantom-registration",
        &[(
            "main.py",
            r#"import events

from iii import register_worker
from iii.fx import Env, Folder, Write, fx


class Out(Folder):
    path = Env("OUT_DIR")


iii = register_worker()


def register(function_id, handler):
    iii.register_function(function_id, handler)


def write_out(event):
    fx[Write[Out]](open("/out/events.log", "a")).write(str(event))


def subscribe(payload):
    events.register("probe::hook", lambda event: write_out(event))
    return {}


register("probe::subscribe", subscribe)
"#,
        )],
    );
    let found = scan_json(&folder);
    let ids: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(ids, ["probe::subscribe"]);
    assert_eq!(type_functions(&found, 19), json!(["probe::subscribe"]));
}

/// The member calls that do reach a free function or a method stay: a
/// method, a function of an imported module of the worker, and a function
/// that the code holds in an object.
#[test]
fn python_member_calls_that_reach_a_function() {
    let folder = worker(
        "python-member-reach",
        &[
            (
                "main.py",
                r#"from types import SimpleNamespace

import helpers
from iii import register_worker

iii = register_worker()


def save(data):
    iii.call({"function_id": "out::holder", "payload": data})


class Store:
    def put(self, data):
        iii.call({"function_id": "out::method", "payload": data})


holder = SimpleNamespace(save=save)


def by_method(payload):
    Store().put(payload)


def by_module(payload):
    helpers.flush(payload)


def by_holder(payload):
    holder.save(payload)


iii.register_function("w::by-method", by_method)
iii.register_function("w::by-module", by_module)
iii.register_function("w::by-holder", by_holder)
"#,
            ),
            (
                "helpers.py",
                r#"from iii import register_worker

iii = register_worker()


def flush(data):
    iii.call({"function_id": "out::module", "payload": data})
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(callers(&found, "out::method"), json!(["w::by-method"]));
    assert_eq!(callers(&found, "out::module"), json!(["w::by-module"]));
    assert_eq!(
        callers(&found, "out::holder"),
        json!(["start", "w::by-holder"])
    );
}

/// A module that the code imports by a computed name can be any module of the
/// worker: a member call reaches each free function of its name.
#[test]
fn python_dynamic_import_keeps_each_free_function() {
    let folder = worker(
        "python-dynamic-import",
        &[
            (
                "main.py",
                r#"import importlib

from iii import register_worker

iii = register_worker()


def by_plugin(payload):
    importlib.import_module(payload["plugin"]).run(payload)


iii.register_function("w::by-plugin", by_plugin)
"#,
            ),
            (
                "plugins.py",
                r#"from iii import register_worker

iii = register_worker()


def run(data):
    iii.call({"function_id": "out::plugin", "payload": data})
"#,
            ),
        ],
    );
    assert_eq!(
        callers(&scan_json(&folder), "out::plugin"),
        json!(["w::by-plugin"])
    );
}

/// Python: a name in a class body can be a function of that class body.
#[test]
fn python_class_body_name_reaches_its_method() {
    let folder = worker(
        "python-class-body",
        &[(
            "main.py",
            r#"from iii import register_worker

iii = register_worker()


class Hooks:
    def log(self, data):
        iii.call({"function_id": "out::class-body", "payload": data})

    on_save = log
"#,
        )],
    );
    assert_eq!(
        callers(&scan_json(&folder), "out::class-body"),
        json!(["start"])
    );
}

/// Go: `os.ReadFile` is not the local `ReadFile` of package main, which no
/// other package can import. `store.Save` is the function of the package
/// `store` of the worker, and `s.put` a method.
#[test]
fn go_selector_reaches_a_method_or_a_package_function() {
    let folder = worker(
        "go-selector",
        &[
            (
                "main.go",
                r#"package main

import (
	"context"
	"os"

	"example.com/w/store"
	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

type box struct{}

func (b box) put(ctx context.Context) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::method"})
}

func ReadFile(ctx context.Context, path string) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::local"})
}

func whoami(ctx context.Context, data json.RawMessage) (any, error) {
	text, _ := os.ReadFile("/proc/version")
	return string(text), nil
}

func save(ctx context.Context, data json.RawMessage) (any, error) {
	store.Save(ctx)
	box{}.put(ctx)
	return nil, nil
}

func main() {
	client.RegisterFunction("w::whoami", whoami)
	client.RegisterFunction("w::save", save)
	ReadFile(context.Background(), "x")
}
"#,
            ),
            (
                "store/store.go",
                r#"package store

import (
	"context"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

func Save(ctx context.Context) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::package"})
}
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(callers(&found, "out::local"), json!(["start"]));
    assert_eq!(callers(&found, "out::package"), json!(["w::save"]));
    assert_eq!(callers(&found, "out::method"), json!(["w::save"]));
}

/// JavaScript: `fs.readFileSync` is not the local `readFileSync`, which the
/// module neither exports nor holds. An exported function, a function that
/// an object holds, and a method stay, also when a destructuring makes a
/// method a bare name.
#[test]
fn javascript_member_call_reaches_a_method_or_a_held_function() {
    let folder = worker(
        "javascript-member",
        &[
            (
                "worker.js",
                r#"import fs from 'node:fs'
import * as helpers from './helpers.js'
import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

function readFileSync(path) {
  return iii.call({ function_id: 'out::local', payload: path })
}

function save(data) {
  return iii.call({ function_id: 'out::held', payload: data })
}

const holder = { save }

const store = {
  put(data) {
    return iii.call({ function_id: 'out::method', payload: data })
  },
}

iii.registerFunction('w::whoami', async () => fs.readFileSync('/proc/version'))
iii.registerFunction('w::by-module', async (data) => helpers.flush(data))
iii.registerFunction('w::by-holder', async (data) => holder.save(data))
iii.registerFunction('w::by-method', async (data) => {
  const { put } = store
  return put(data)
})
readFileSync('x')
"#,
            ),
            (
                "helpers.js",
                r#"import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

export function flush(data) {
  return iii.call({ function_id: 'out::module', payload: data })
}
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(callers(&found, "out::local"), json!(["start"]));
    assert_eq!(
        callers(&found, "out::module"),
        json!(["start", "w::by-module"])
    );
    assert_eq!(callers(&found, "out::held"), json!(["w::by-holder"]));
    assert_eq!(
        callers(&found, "out::method"),
        json!(["start", "w::by-method"])
    );
}

/// A generator is a function: a declaration, a value, a method, and one of another file.
#[test]
fn javascript_generator_is_a_function() {
    let worker_ts = r#"import { registerWorker } from 'iii-sdk'
import { unlink } from 'node:fs/promises'
import type { Delete, File, Fx } from 'iii-sdk/fx'
import { pages } from './pages'

const iii = registerWorker(process.env.III_URL!)

async function* rows(all: boolean) {
  yield 1
  if (all) await unlink('/work/data/a') satisfies Fx<Delete<File<'/work/data/a'>>>
}

const lines = async function* () {
  yield await iii.trigger({ function_id: 'out::lines', payload: {} })
}

const store = {
  async *keys() {
    yield await iii.trigger({ function_id: 'out::keys', payload: {} })
  },
}

function* names() {
  yield iii.trigger({ function_id: 'out::names', payload: {} })
}

iii.registerFunction('w::rows', async (input) => {
  for await (const row of rows(input.all)) console.log(row)
})
iii.registerFunction('w::lines', async () => {
  for await (const line of lines()) console.log(line)
})
iii.registerFunction('w::keys', async () => {
  for await (const key of store.keys()) console.log(key)
})
iii.registerFunction('w::names', async () => [...names()])
iii.registerFunction('w::pages', async () => {
  for await (const page of pages()) console.log(page)
})
"#;
    let pages_ts = r#"import { client } from './client'

export async function* pages() {
  yield await client.trigger({ function_id: 'out::pages', payload: {} })
}
"#;
    let client_ts = r#"import { registerWorker } from 'iii-sdk'

export const client = registerWorker(process.env.III_URL!)
"#;
    let files = [
        ("worker.ts", worker_ts),
        ("pages.ts", pages_ts),
        ("client.ts", client_ts),
    ];
    let found = scan_json(&worker("javascript-generator", &files));
    // As for each function: the start has the ones that are not at the top level of the file.
    for (name, at_start) in [
        ("lines", true),
        ("keys", true),
        ("names", false),
        ("pages", true),
    ] {
        let mut expected = vec![format!("w::{name}")];
        if at_start {
            expected.insert(0, "start".to_string());
        }
        assert_eq!(
            callers(&found, &format!("out::{name}")),
            json!(expected),
            "{name}"
        );
    }
    assert_eq!(type_functions(&found, 10), json!(["w::rows"]));
    let lines = |id: &str| found["functions"][id].clone();
    let has = |id: &str, of: Value| lines(id).as_array().expect("lines").contains(&of);
    assert!(
        has("w::rows", json!(["worker.ts", 8, 11])),
        "{}",
        lines("w::rows")
    );
    assert!(
        has("w::lines", json!(["worker.ts", 13, 15])),
        "{}",
        lines("w::lines")
    );
    assert!(
        has("w::pages", json!(["pages.ts", 3, 5])),
        "{}",
        lines("w::pages")
    );
}

/// Rust: a method call, or a call of a function of another crate, with the
/// name of a local registration helper is not a registration.
#[test]
fn rust_method_call_is_not_a_call_of_the_registration_helper() {
    let folder = worker(
        "rust-phantom-registration",
        &[(
            "src/main.rs",
            r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

fn register(id: &str) {
    iii().register_function(id, RegisterFunction::new_async(subscribe));
}

async fn subscribe(input: Value) -> Value {
    events.register("probe::hook", |event| write_out(event));
    hooks::register("probe::other", |event| write_out(event));
    json!({})
}

fn write_out(event: Value) {
    iii.call(CallRequest::new("out::hook", event));
}

fn main() {
    register("probe::subscribe");
}
"#,
        )],
    );
    let found = scan_json(&folder);
    let ids: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(ids, ["probe::subscribe"]);
    assert_eq!(callers(&found, "out::hook"), json!(["probe::subscribe"]));
}

/// JavaScript: a `#private` method is a registration helper as the old scan
/// read it: `this.#register(...)` calls it. A call on `this` is a call of the
/// method of the object: it is not weak.
#[test]
fn javascript_private_method_registration_helper() {
    let folder = worker(
        "javascript-private-helper",
        &[(
            "worker.js",
            r#"import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

class Worker {
  #register(id, handler) {
    iii.registerFunction(id, handler)
  }

  start() {
    this.#register('w::x', async (data) => iii.call({ function_id: 'out::x', payload: data }))
  }
}

new Worker().start()
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(callers(&found, "out::x"), json!(["w::x"]));
}

/// JavaScript: a CommonJS module holds its functions in `module.exports`.
#[test]
fn javascript_commonjs_exports_reach() {
    let folder = worker(
        "javascript-commonjs",
        &[
            (
                "worker.js",
                r#"const { registerWorker } = require('iii-sdk')
const store = require('./store')

const iii = registerWorker(process.env.III_URL)

iii.registerFunction('w::save', async (data) => store.save(data))
"#,
            ),
            (
                "store.js",
                r#"const { registerWorker } = require('iii-sdk')

const iii = registerWorker(process.env.III_URL)

function save(data) {
  return iii.call({ function_id: 'out::store', payload: data })
}

module.exports = { save }
"#,
            ),
        ],
    );
    assert_eq!(
        callers(&scan_json(&folder), "out::store"),
        json!(["w::save"])
    );
}

/// Python: a module of a package that a relative import names, and a
/// function that a decorator puts in an object, are reached by a member call.
/// A default value of a method runs in the class body: it names the function
/// of the class.
#[test]
fn python_package_decorator_and_default_value() {
    let folder = worker(
        "python-package-decorator",
        &[
            (
                "app/__init__.py",
                r#"from iii import register_worker

from . import tools
from .registry import ops
from .store import Store

iii = register_worker()


def by_package(payload):
    tools.flush(payload)


def by_decorator(payload):
    ops.publish(payload)


def by_default(payload):
    Store().save(payload)


iii.register_function("w::by-package", by_package)
iii.register_function("w::by-decorator", by_decorator)
iii.register_function("w::by-default", by_default)
"#,
            ),
            (
                "app/tools.py",
                r#"from iii import register_worker

iii = register_worker()


def flush(data):
    iii.call({"function_id": "out::package", "payload": data})
"#,
            ),
            (
                "app/registry.py",
                r#"from types import SimpleNamespace

from iii import register_worker

iii = register_worker()
ops = SimpleNamespace()


def op(fn):
    setattr(ops, fn.__name__, fn)
    return fn


@op
def publish(data):
    iii.call({"function_id": "out::decorator", "payload": data})
"#,
            ),
            (
                "app/store.py",
                r#"from iii import register_worker

iii = register_worker()


class Store:
    def sink(data):
        iii.call({"function_id": "out::default", "payload": data})

    def save(self, data, sink=sink):
        sink(data)
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    assert_eq!(callers(&found, "out::package"), json!(["w::by-package"]));
    assert_eq!(
        callers(&found, "out::decorator"),
        json!(["start", "w::by-decorator"])
    );
    assert_eq!(
        callers(&found, "out::default"),
        json!(["start", "w::by-default"])
    );
}

/// Go: a function in a field of a struct is called through the field.
#[test]
fn go_function_in_a_struct_field() {
    let folder = worker(
        "go-struct-field",
        &[(
            "main.go",
            r#"package main

import (
	"context"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

type hooks struct {
	notify func(ctx context.Context)
}

func notify(ctx context.Context) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::field"})
}

var h = hooks{notify: notify}

func run(ctx context.Context, data json.RawMessage) (any, error) {
	h.notify(ctx)
	return nil, nil
}

func main() {
	client.RegisterFunction("w::run", run)
}
"#,
        )],
    );
    assert_eq!(
        callers(&scan_json(&folder), "out::field"),
        json!(["w::run"])
    );
}

/// Rust: a registration helper in a crate of a workspace in the folder is
/// called by its path: that call registers `w::a`, and its reach goes into
/// the helper and its handler.
#[test]
fn rust_helper_in_a_workspace_crate() {
    let folder = worker(
        "rust-workspace-helper",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"core\", \"app\"]\n"),
            ("core/Cargo.toml", "[package]\nname = \"worker-core\"\n"),
            (
                "core/src/lib.rs",
                r#"pub mod reg {
    pub fn register(id: &str) {
        iii().register_function(id, RegisterFunction::new_async(handle));
    }

    async fn handle(input: Value) -> Value {
        iii().call(CallRequest::new("out::workspace", input)).await
    }
}
"#,
            ),
            ("app/Cargo.toml", "[package]\nname = \"app\"\n"),
            (
                "app/src/main.rs",
                r#"fn main() {
    worker_core::reg::register("w::a");
}
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    let ids: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(ids, ["w::a"]);
    assert_eq!(callers(&found, "out::workspace"), json!(["w::a"]));
}

/// A call that only a member key finds is a weak caller of a helper: it can
/// be a call of another object. It gives its function, but it does not stop
/// the reach of the function around it. Python: a helper with a decorator,
/// which an object can hold.
#[test]
fn python_weak_caller_does_not_stop_the_reach() {
    let folder = worker(
        "python-weak-caller",
        &[(
            "main.py",
            r#"import functools

import events
from iii import register_worker

iii = register_worker()


@functools.lru_cache
def register(function_id, handler):
    iii.register_function(function_id, handler)


def write_out(event):
    iii.call({"function_id": "out::hook", "payload": event})


def subscribe(payload):
    events.register("probe::hook", lambda event: write_out(event))
    return {}


register("probe::subscribe", subscribe)
"#,
        )],
    );
    let found = scan_json(&folder);
    let owners = callers(&found, "out::hook");
    assert!(
        owners
            .as_array()
            .expect("owners")
            .contains(&json!("probe::subscribe")),
        "{owners}"
    );
}

/// JavaScript: a method helper, and a call of a method of the same name of
/// another object in the handler of its function.
#[test]
fn javascript_weak_caller_does_not_stop_the_reach() {
    let folder = worker(
        "javascript-weak-caller",
        &[(
            "worker.js",
            r#"import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

class Registry {
  register(id, handler) {
    iii.registerFunction(id, handler)
  }
}

const reg = new Registry()
reg.register('w::main', async (data) => {
  bus.register('topic', async () => iii.call({ function_id: 'out::z', payload: data }))
})
"#,
        )],
    );
    let found = scan_json(&folder);
    let owners = callers(&found, "out::z");
    assert!(
        owners
            .as_array()
            .expect("owners")
            .contains(&json!("w::main")),
        "{owners}"
    );
}

/// Rust: a method call of another object with the name of a method helper is
/// weak too: it does not stop the reach of the function around it.
#[test]
fn rust_weak_caller_does_not_stop_the_reach() {
    let folder = worker(
        "rust-weak-caller",
        &[(
            "src/main.rs",
            r#"struct Registry;

impl Registry {
    fn register(&self, id: &str, handler: Handler) {
        iii().register_function(id, RegisterFunction::new_async(handler));
    }
}

async fn subscribe(input: Value) -> Value {
    events.register("probe::hook", |event| write_out(event));
    json!({})
}

fn write_out(event: Value) {
    iii().call(CallRequest::new("out::hook", event));
}

fn main() {
    Registry.register("probe::subscribe", subscribe);
}
"#,
        )],
    );
    let found = scan_json(&folder);
    let owners = callers(&found, "out::hook");
    assert!(
        owners
            .as_array()
            .expect("owners")
            .contains(&json!("probe::subscribe")),
        "{owners}"
    );
}

/// A registered handler is not a function that an object holds: the SDK gets
/// it, and no object of the worker has it by its name. So `os.environ` is not
/// the handler `environ`. The smoke worker `fxnames`: `whoami` does not reach
/// `environ` or `read_text`.
#[test]
fn python_registered_handler_is_not_a_member() {
    let folder = worker(
        "python-outside-module",
        &[(
            "main.py",
            r#"import os
import platform
from pathlib import Path

from iii import register_worker

worker = register_worker()


def read_text(path):
    with open(path) as handle:
        return handle.read(10)


def environ(payload):
    return {"names": sorted(os.environ)}


def whoami(payload):
    return {
        "kernel": platform.release(),
        "proc_version": Path("/proc/version").read_text().strip() if os.path.exists("/proc/version") else None,
        "worker": os.environ.get("III_WORKER_NAME"),
    }


def proc(payload):
    base = "/proc"
    return {"exists": os.path.exists(os.path.join(base, "version"))}


worker.register_function("fxnames::whoami", whoami)
worker.register_function("fxnames::environ", environ)
worker.register_function("fxnames::proc", proc)
"#,
        )],
    );
    let found = scan_json(&folder);
    assert_eq!(
        found["functions"]["fxnames::whoami"],
        json!([["main.py", 19, 24], ["main.py", 32, 32]])
    );
}

/// What a member of a module still reaches: a local function that the worker
/// puts in that module (in another file, through another name, a name that
/// two imports bind, or a subscript), passes to a call of it, or that a
/// decorator of it gets; a member of a member, or of what a call returns; and
/// a module of the worker that has the name of an outside one.
#[test]
fn python_member_that_holds_a_local_function() {
    let folder = worker(
        "python-outside-module-held",
        &[
            (
                "main.py",
                r#"import json as js
import json
import requests
import simplejson
import threading
import registry_lib
import plugin_lib
import urllib3
import lib_ns

import helpers
from iii import register_worker

iii = register_worker()


def post(data):
    iii.call({"function_id": "out::other-file", "payload": data})


def dumps(data):
    iii.call({"function_id": "out::alias", "payload": data})


def loads(data):
    iii.call({"function_id": "out::two-imports", "payload": data})


def request(data):
    iii.call({"function_id": "out::subscript", "payload": data})


def save(data):
    iii.call({"function_id": "out::passed", "payload": data})


@plugin_lib.register
def flush(data):
    iii.call({"function_id": "out::decorator", "payload": data})


def deep(data):
    iii.call({"function_id": "out::deep", "payload": data})


class Job(threading.Thread):
    def report(self, data):
        iii.call({"function_id": "out::returned", "payload": data})


js.dumps = dumps
urllib3.__dict__["request"] = request
registry_lib.register(save)
ns = lib_ns.registry
ns.deep = deep


def handler(payload):
    requests.post(payload)
    json.dumps(payload)
    simplejson.loads(payload)
    urllib3.request(payload)
    registry_lib.save(payload)
    plugin_lib.flush(payload)
    lib_ns.registry.deep(payload)
    threading.current_thread().report(payload)
    helpers.environ(payload)


iii.register_function("w::handler", handler)
"#,
            ),
            (
                "patch.py",
                r#"import requests

from main import loads, post

try:
    import ujson as fastjson
except ImportError:
    import simplejson as fastjson

requests.post = post
fastjson.loads = loads
"#,
            ),
            (
                "helpers.py",
                r#"from iii import register_worker

iii = register_worker()


def environ(data):
    iii.call({"function_id": "out::own", "payload": data})
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    for target in [
        "out::other-file",
        "out::alias",
        "out::two-imports",
        "out::subscript",
        "out::passed",
        "out::decorator",
        "out::deep",
        "out::returned",
        "out::own",
    ] {
        let owners = callers(&found, target);
        assert!(
            owners
                .as_array()
                .expect("owners")
                .contains(&json!("w::handler")),
            "{target}: {owners}"
        );
    }
}

/// Python: a module that the code imports by a computed name can be any module
/// of the worker: a member call reaches each free function of its name.
#[test]
fn python_dynamic_import_reaches_each_free_function() {
    let folder = worker(
        "python-outside-dynamic",
        &[
            (
                "main.py",
                r#"import importlib
import os

from iii import register_worker

iii = register_worker()


def handler(payload):
    importlib.import_module("plugins").plug(payload)
    os.plug(payload)


iii.register_function("w::handler", handler)
"#,
            ),
            (
                "plugins.py",
                r#"from iii import register_worker

iii = register_worker()


def plug(data):
    iii.call({"function_id": "out::dynamic", "payload": data})
"#,
            ),
        ],
    );
    let owners = callers(&scan_json(&folder), "out::dynamic");
    assert!(
        owners
            .as_array()
            .expect("owners")
            .contains(&json!("w::handler")),
        "{owners}"
    );
}

/// JavaScript: `os.platform()` of `import * as os from 'os'` is not the
/// registered handler `platform`; the same for `path.join` of `node:path` and
/// `fs.readFileSync` of `require('fs')`.
#[test]
fn javascript_registered_handler_is_not_a_member() {
    let folder = worker(
        "javascript-outside-module",
        &[(
            "worker.js",
            r#"import * as os from 'os'
import * as path from 'node:path'
const fs = require('fs')
import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

function platform() {
  return iii.call({ function_id: 'out::platform', payload: {} })
}

function join() {
  return iii.call({ function_id: 'out::join', payload: {} })
}

function readFileSync() {
  return iii.call({ function_id: 'out::read', payload: {} })
}

iii.registerFunction('w::whoami', async () => [os.platform(), path.join('/a', 'b'), fs.readFileSync('/proc/version')])
iii.registerFunction('w::platform', platform)
iii.registerFunction('w::join', join)
iii.registerFunction('w::read', readFileSync)
"#,
        )],
    );
    let found = scan_json(&folder);
    for target in ["out::platform", "out::join", "out::read"] {
        let owners = callers(&found, target);
        assert!(
            !owners
                .as_array()
                .expect("owners")
                .contains(&json!("w::whoami")),
            "{target}: {owners}"
        );
    }
}

/// Go: `os.Getenv` is not the registered handler `Getenv` of package main.
#[test]
fn go_registered_handler_is_not_a_member() {
    let folder = worker(
        "go-outside-package",
        &[
            ("go.mod", "module example.com/w\n\ngo 1.22\n"),
            (
                "main.go",
                r#"package main

import (
	"context"
	"encoding/json"
	"os"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

func Getenv(ctx context.Context, data json.RawMessage) (any, error) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::getenv"})
	return nil, nil
}

func whoami(ctx context.Context, data json.RawMessage) (any, error) {
	return os.Getenv("III_WORKER_NAME"), nil
}

func main() {
	client.RegisterFunction("w::whoami", whoami)
	client.RegisterFunction("w::getenv", Getenv)
}
"#,
            ),
        ],
    );
    let owners = callers(&scan_json(&folder), "out::getenv");
    assert!(
        !owners
            .as_array()
            .expect("owners")
            .contains(&json!("w::whoami")),
        "{owners}"
    );
}

/// JavaScript: what a member of a module still reaches: a function that
/// another file puts in it (also through a `require` with no name or a
/// subscript), a module that a path alias names, a global of Node, and a name
/// that a parameter takes again.
#[test]
fn javascript_member_that_holds_a_local_function() {
    let folder = worker(
        "javascript-outside-module-held",
        &[
            (
                "package.json",
                r#"{"name": "w", "dependencies": {"axios": "^1", "some-store": "^1"}}"#,
            ),
            (
                "worker.js",
                r#"import axios from 'axios'
import * as store from 'some-store'
import * as lib from '@lib/store'
import * as zlib from 'zlib'
import * as dns from 'dns'
import process from 'node:process'
import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

export function post(data) {
  return iii.call({ function_id: 'out::other-file', payload: data })
}

export function gzip(data) {
  return iii.call({ function_id: 'out::loose-require', payload: data })
}

export function lookup(data) {
  return iii.call({ function_id: 'out::subscript', payload: data })
}

export function hook(data) {
  return iii.call({ function_id: 'out::global', payload: data })
}

class Store {
  save(data) {
    return iii.call({ function_id: 'out::shadow', payload: data })
  }
}

function handler({ store }, data) {
  axios.post(data)
  lib.keep(data)
  zlib.gzip(data)
  dns.lookup(data)
  process.hook(data)
  return store.save(data)
}

iii.registerFunction('w::handler', async (data) => handler({ store: new Store() }, data))
"#,
            ),
            (
                "patch.js",
                "import axios from 'axios'
import * as dns from 'dns'
import { post, gzip, lookup, hook } from './worker.js'

axios.post = post
require('zlib').gzip = gzip
dns['lookup'] = lookup
process.hook = hook
",
            ),
            (
                "src/lib/store.js",
                r#"import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL)

export function keep(data) {
  return iii.call({ function_id: 'out::alias', payload: data })
}
"#,
            ),
        ],
    );
    let found = scan_json(&folder);
    for target in [
        "out::other-file",
        "out::shadow",
        "out::alias",
        "out::loose-require",
        "out::subscript",
        "out::global",
    ] {
        let owners = callers(&found, target);
        assert!(
            owners
                .as_array()
                .expect("owners")
                .contains(&json!("w::handler")),
            "{target}: {owners}"
        );
    }
}

/// Go: what a member of a package still reaches: an object that a call
/// returns, and a package of the worker whose `go.mod` is above the folder.
#[test]
fn go_member_that_holds_a_local_object() {
    let root = worker(
        "go-outside-package-held",
        &[
            ("go.mod", "module myworker\n\ngo 1.22\n"),
            (
                "svc/main.go",
                r#"package main

import (
	"context"
	"encoding/json"

	"github.com/samber/lo"
	"myworker/svc/helpers"
	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

type store struct{}

func (s store) Save(ctx context.Context) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::returned"})
}

func newStore() (store, error) { return store{}, nil }

func run(ctx context.Context, data json.RawMessage) (any, error) {
	lo.Must(newStore()).Save(ctx)
	helpers.Flush(ctx)
	return nil, nil
}

func main() {
	client.RegisterFunction("w::run", run)
}
"#,
            ),
            (
                "svc/helpers/helpers.go",
                r#"package helpers

import (
	"context"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

var client = iii.RegisterWorker("ws://localhost:49134")

func Flush(ctx context.Context) {
	client.Call(ctx, iii.CallRequest{FunctionID: "out::own"})
}
"#,
            ),
        ],
    );
    let found = scan_json(&root.join("svc"));
    for target in ["out::returned", "out::own"] {
        let owners = callers(&found, target);
        assert!(
            owners
                .as_array()
                .expect("owners")
                .contains(&json!("w::run")),
            "{target}: {owners}"
        );
    }
}

/// Python: a handler of the `fn` decorator of the SDK is not held either; a
/// handler that the worker also puts in an object is.
#[test]
fn python_fn_handler_is_not_a_member() {
    let folder = worker(
        "python-fn-handler",
        &[(
            "main.py",
            r#"import os
import types

from iii import fn, register_worker

iii = register_worker()


@fn
def environ(payload):
    iii.call({"function_id": "out::environ", "payload": payload})


def getcwd(payload):
    iii.call({"function_id": "out::getcwd", "payload": payload})


holder = types.SimpleNamespace(getcwd=getcwd)


def whoami(payload):
    return [os.environ.get("HOME"), holder.getcwd(payload)]


iii.register_function("w::whoami", whoami)
iii.register_function("w::getcwd", getcwd)
"#,
        )],
    );
    let found = scan_json(&folder);
    let environ = callers(&found, "out::environ");
    assert!(
        !environ
            .as_array()
            .expect("owners")
            .contains(&json!("w::whoami")),
        "{environ}"
    );
    let getcwd = callers(&found, "out::getcwd");
    assert!(
        getcwd
            .as_array()
            .expect("owners")
            .contains(&json!("w::whoami")),
        "{getcwd}"
    );
}

/// A `register_function` that is not the SDK's can keep its handler by its
/// name: a registration on an import of another module
/// (`functions.register_function` of SQLAlchemy), and a worker that defines
/// its own `register_function` (a wrapper). The handler stays held.
#[test]
fn python_registration_that_is_not_the_sdk_holds_its_handler() {
    let other_module = worker(
        "python-registration-other-module",
        &[(
            "main.py",
            r#"from sqlalchemy.sql import func, functions

from iii import register_worker

iii = register_worker()


def environ(payload):
    iii.call({"function_id": "out::sql", "payload": payload})


functions.register_function("environ", environ)


def whoami(payload):
    return func.environ(payload)


iii.register_function("w::whoami", whoami)
"#,
        )],
    );
    let owners = callers(&scan_json(&other_module), "out::sql");
    assert!(
        owners
            .as_array()
            .expect("owners")
            .contains(&json!("w::whoami")),
        "{owners}"
    );
    let wrapper = worker(
        "python-registration-wrapper",
        &[(
            "main.py",
            r#"from iii import register_worker


class App:
    def __init__(self):
        self.client = register_worker()

    def register_function(self, function_id, handler):
        setattr(self, handler.__name__, handler)
        self.client.register_function(function_id, handler)


app = App()


def environ(payload):
    app.client.call({"function_id": "out::wrapper", "payload": payload})


def whoami(payload):
    return app.environ(payload)


app.register_function("w::environ", environ)
app.register_function("w::whoami", whoami)
"#,
        )],
    );
    let owners = callers(&scan_json(&wrapper), "out::wrapper");
    assert!(
        owners
            .as_array()
            .expect("owners")
            .contains(&json!("w::whoami")),
        "{owners}"
    );
}
