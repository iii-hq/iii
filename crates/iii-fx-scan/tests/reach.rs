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
