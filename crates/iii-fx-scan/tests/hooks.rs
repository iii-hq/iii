// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The code of a hook of the SDK is in the function that the hook is for, and not in the
//! functions that set it. What runs when an observer comes or goes is of the start too.
//!
//! In each program, the code of the hook calls `store::log`. `w::on-x` and `w::on-y` are event
//! functions, `w::f` calls `w::on-x`, and `w::g` calls nothing.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Scan, scan};

static SCANS: AtomicUsize = AtomicUsize::new(0);

fn scan_of(files: &[(&str, &str)]) -> Scan {
    scan_in("", files)
}

/// The scan of a worker in the folder `inside`. The part before the first `/` is a repository.
fn scan_in(inside: &str, files: &[(&str, &str)]) -> Scan {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-hooks")
        .join(SCANS.fetch_add(1, Relaxed).to_string());
    if root.exists() {
        fs::remove_dir_all(&root).expect("remove the old folder");
    }
    let folder = root.join(inside);
    if let Some((repository, _)) = inside.split_once('/') {
        fs::create_dir_all(root.join(repository).join(".git")).expect("make the repository");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(&folder, None).expect("the scan")
}

/// The functions with the call of `store::log`, `?` for one that the scan cannot read, and `!`
/// for a line in the report.
fn has_log(found: &Scan) -> Vec<String> {
    let of = |id: &str| {
        let calls = found.calls.iter();
        let logs = calls.filter(|call| call.target.as_deref() == Some("store::log"));
        logs.flat_map(|call| &call.functions).any(|f| f == id)
    };
    let mut out = Vec::new();
    for id in ["start", "w::f", "w::g", "w::on-x", "w::on-y"] {
        out.extend(of(id).then(|| id.to_string()));
        let unread = |one: &iii_fx_scan::Unread| one.id.as_deref() == Some(id);
        out.extend(found.unread.iter().any(unread).then(|| format!("{id}?")));
    }
    out.extend((!found.doubts.is_empty()).then(|| "!".to_string()));
    out
}

const X: &[&str] = &["w::on-x"];
/// What an observer runs. Also the hook of a constant: the start has the value of each constant.
const START_X: &[&str] = &["start", "w::on-x"];
/// Also the function with `iii.call(..)`: the key `call` of a match can be the method.
const START_F_X: &[&str] = &["start", "w::f", "w::on-x"];
const BOTH: &[&str] = &["w::on-x", "w::on-y"];
const EACH: &[&str] = &["w::f", "w::g", "w::on-x", "w::on-y", "!"];
const START_EACH: &[&str] = &["start", "w::f", "w::g", "w::on-x", "w::on-y", "!"];
/// The scan does not find the code: no function has the call, and `w::on-x` is unread.
const NOT_READ: &[&str] = &["w::on-x?"];
const EACH_NOT_READ: &[&str] = &["w::f?", "w::g?", "w::on-x?", "w::on-y?"];
/// And the start has the code, which it gives to an unknown function.
const START_EACH_NOT_READ: &[&str] = &["start", "w::f?", "w::g?", "w::on-x?", "w::on-y?"];

/// A name, the code, the other files, and what [`has_log`] gives.
type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);

fn check(main: &str, base: &str, cases: &[Case]) {
    let mut wrong = Vec::new();
    for (name, code, more, want) in cases {
        let text = match base.contains("CODE") {
            true => base.replace("CODE", code),
            false => format!("{base}{code}\n"),
        };
        let mut files = vec![(main, text.as_str())];
        files.extend(more.iter().copied());
        let found = has_log(&scan_of(&files));
        if found != *want {
            wrong.push(format!("{name}: {found:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const TS: &str = "import { fn, registerWorker } from 'iii-sdk'\n\
    const iii = registerWorker('ws://x')\n\
    async function log() { return iii.call({ function_id: 'store::log', payload: {} }) }\n\
    iii.registerFunction('w::on-x', async (event) => event)\n\
    iii.registerFunction('w::on-y', async (event) => event)\n\
    iii.registerFunction('w::f', async (x) => iii.call({ function_id: 'w::on-x', payload: x }))\n\
    iii.registerFunction('w::g', async () => ({}))\n";

#[test]
fn typescript() {
    check(
        "w.ts",
        TS,
        &[
            (
                "a function in the call",
                "iii.onObservationDeliver('w::on-x', async (call, observers) => { await log() })",
                &[],
                X,
            ),
            (
                "the call in the hook itself",
                "iii.onObservationDeliver('w::on-x', async () => {\n\
                 \x20 await iii.call({ function_id: 'store::log', payload: {} })\n})",
                &[],
                X,
            ),
            (
                "the name of a function",
                "async function deliver() { await log() }\niii.onObservationDeliver('w::on-x', deliver)",
                &[],
                X,
            ),
            (
                "a constant with a function, and an id of a constant",
                "const ON_X = 'w::on-x'\nconst deliver = async () => { await log() }\n\
                 iii.onObservationDeliver(ON_X, deliver)",
                &[],
                START_X,
            ),
            (
                "a function of another file",
                "import { deliver } from './deliver'\niii.onObservationDeliver('w::on-x', deliver)",
                &[(
                    "deliver.ts",
                    "export const deliver = async () => { await log() }\n",
                )],
                START_X,
            ),
            (
                "an observer that is added",
                "iii.onObserverAdded('w::on-x', async (observer) => { await log() })",
                &[],
                START_X,
            ),
            (
                "an observer that is removed",
                "iii.onObserverRemoved('w::on-x', async (observer) => { await log() })",
                &[],
                START_X,
            ),
            (
                "a match by a function",
                "iii.onObservationMatch('w::on-x', (observer, call) => { log(); return true })",
                &[],
                START_X,
            ),
            (
                "a match by keys",
                "iii.onObservationMatch('w::on-x', { observer: (o) => o.id, call: (c) => { log(); return c.id } })",
                &[],
                START_F_X,
            ),
            (
                "a match by keys of a constant",
                "const keys = { observer: (o) => o.id, call(c) { log(); return c.id } }\n\
                 iii.onObservationMatch('w::on-x', keys)",
                &[],
                START_F_X,
            ),
            (
                "the ref of a registration",
                "const ref = iii.registerFunction('w::on-x', async (event) => event)\n\
                 ref.onObservationDeliver(async () => { await log() })",
                &[],
                X,
            ),
            (
                "the ref of `fn`",
                "const ref = fn(async (event) => event, { function_id: 'w::on-x' })\n\
                 ref.onObservationDeliver(async () => { await log() })",
                &[],
                X,
            ),
            (
                "a chain on a registration",
                "iii.registerFunction('w::on-x', async (event) => event)\n\
                 \x20 .onObserverAdded(async () => {})\n\
                 \x20 .onObservationDeliver(async () => { await log() })",
                &[],
                X,
            ),
            (
                "a chain on the client",
                "iii.onObserverAdded('w::on-y', async () => {}).onObservationDeliver('w::on-x', async () => { await log() })",
                &[],
                X,
            ),
            (
                "a hook for each function",
                "iii.onObserverAdded(async () => { await log() })",
                &[],
                START_EACH,
            ),
            (
                "a ref that the scan does not know",
                "refs().onObservationDeliver(async () => { await log() })",
                &[],
                EACH,
            ),
            (
                "an id that the scan cannot read",
                "iii.onObservationDeliver(process.env.ID, async () => { await log() })",
                &[],
                EACH,
            ),
            (
                "an id of no function that the scan finds",
                "iii.onObservationDeliver('w::other', async () => { await log() })",
                &[],
                EACH,
            ),
            (
                "a helper with the id and the hook",
                "function on(id, hook) { iii.onObservationDeliver(id, hook) }\n\
                 on('w::on-x', async () => { await log() })\non('w::on-y', async () => {})",
                &[],
                &["w::on-x", "w::on-y"],
            ),
            (
                "a helper with the hook",
                "function on(hook) { iii.onObservationDeliver('w::on-x', hook) }\n\
                 on(async () => { await log() })",
                &[],
                X,
            ),
            (
                "a function that a call makes",
                "const deliver = (to) => async () => { await log() }\n\
                 iii.onObservationDeliver('w::on-x', deliver(iii))",
                &[],
                START_X,
            ),
            (
                "a hook that another function changes",
                "iii.onObservationDeliver('w::on-x', timed(async () => { await log() }))",
                &[],
                X,
            ),
            (
                "types around it",
                ";(iii as Client).onObservationDeliver<In, Out>('w::on-x', (async () => { await log() }) as Deliver)",
                &[],
                X,
            ),
            (
                "a hook that is set in the code of a function",
                "iii.registerFunction('w::g', async () => {\n\
                 \x20 iii.onObservationDeliver('w::on-x', async () => { await log() })\n})",
                &[],
                X,
            ),
            (
                "a function that a hook registers",
                "iii.onObserverAdded('w::on-x', async () => {\n\
                 \x20 iii.registerFunction('w::g', async () => { await iii.call({ function_id: 'store::log', payload: {} }) })\n})",
                &[],
                &["w::g"],
            ),
            (
                "a function that a hook registers and calls",
                "iii.onObserverAdded('w::on-x', async () => {\n  const save = async () => { await iii.call({ function_id: 'store::log', payload: {} }) }\n\
                 \x20 iii.registerFunction('w::g', save)\n  await save()\n})",
                &[],
                &["start", "w::g", "w::on-x"],
            ),
            (
                "a function that a hook registers, and runs later",
                "iii.onObserverAdded('w::on-x', async () => {\n  const save = async () => { await iii.call({ function_id: 'store::log', payload: {} }) }\n\
                 \x20 iii.registerFunction('w::g', save)\n  setTimeout(save, 0)\n})",
                &[],
                &["start", "w::g", "w::on-x"],
            ),
            (
                "a hook that a function runs too",
                "const deliver = async () => { await log() }\niii.onObservationDeliver('w::on-x', deliver)\n\
                 iii.registerFunction('w::g', async () => { await deliver() })",
                &[],
                &["start", "w::g", "w::on-x"],
            ),
            (
                "a method of an object",
                "const hooks = { async deliver() { await log() } }\niii.onObservationDeliver('w::on-x', hooks.deliver)",
                &[],
                START_X,
            ),
            (
                "a method of a class",
                "class Hooks {\n  constructor() { iii.onObservationDeliver('w::on-x', this.deliver.bind(this)) }\n  async deliver() { await log() }\n}\nnew Hooks()",
                &[],
                START_X,
            ),
            (
                "keys of a class",
                "class Keys {\n  constructor() { this.n = 1 }\n  observer(o) { return o.id }\n  key(c) { return '' }\n  call(c) { log(); return c.id }\n}\niii.onObservationMatch('w::on-x', new Keys())",
                &[],
                &["start", "w::f", "w::on-x?"],
            ),
            (
                "an optional call",
                "iii?.onObservationDeliver?.('w::on-x', async () => { await log() })",
                &[],
                X,
            ),
            (
                "a loop over ids",
                "for (const id of ['w::on-x', 'w::on-y']) {\n  iii.onObservationDeliver(id, async () => { await log() })\n}",
                &[],
                EACH,
            ),
            (
                "a loop over ids by a function",
                "['w::on-x', 'w::on-y'].forEach((id) => iii.onObservationDeliver(id, async () => { await log() }))",
                &[],
                EACH,
            ),
            (
                "a second name of a function that a function calls",
                "async function save() { await log() }\nconst deliver = save\niii.onObservationDeliver('w::on-x', deliver)\niii.registerFunction('w::g', async () => { await deliver() })",
                &[],
                &["w::g", "w::on-x"],
            ),
            (
                "a hook in a function that calls it",
                "iii.registerFunction('w::g', async () => {\n  const deliver = async () => { await log() }\n  iii.onObservationDeliver('w::on-x', deliver)\n  await deliver()\n})",
                &[],
                &["w::g", "w::on-x"],
            ),
            (
                "a hook that is the handler of a function",
                "const deliver = async () => { await log() }\niii.onObservationDeliver('w::on-x', deliver)\niii.registerFunction('w::g', deliver)",
                &[],
                &["start", "w::g", "w::on-x"],
            ),
            (
                "`null` takes the hook away",
                "iii.onObservationDeliver('w::on-x', null)",
                &[],
                &[],
            ),
            (
                "code of another module",
                "import { deliver } from 'other'\niii.onObservationDeliver('w::on-x', deliver)",
                &[],
                NOT_READ,
            ),
            (
                "the method in a variable",
                "const { onObservationDeliver } = iii\nonObservationDeliver('w::on-x', async () => { await log() })",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "the method by its text",
                "iii['onObservationDeliver']('w::on-x', async () => { await log() })",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "the method as a value",
                "const on = iii.onObservationDeliver.bind(iii)\non('w::on-x', async () => { await log() })",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "the method in a variable of before",
                "let on\non = iii.onObservationDeliver\non('w::on-x', async () => { await log() })",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "the method or another function",
                "const on = iii.onObservationDeliver ?? other\non('w::on-x', async () => { await log() })",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "a helper with an id that the scan cannot read",
                "function on(id, hook) { iii.onObservationDeliver(id, hook) }\n\
                 on('w::on-x', async () => { await log() })\non(process.env.ID, async () => {})",
                &[],
                EACH,
            ),
            (
                "a helper that calls itself",
                "function on(hook) { iii.onObservationDeliver('w::on-x', hook); if (more()) on(hook) }\n\
                 on(async () => { await log() })",
                &[],
                X,
            ),
            (
                "arguments in a list",
                "const all = ['w::on-x', async () => { await log() }]\niii.onObservationDeliver(...all)",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "a client of the worker with the method",
                "const fake = { onObservationDeliver: (id, hook) => {} }\nfake.onObserverAdded = () => {}",
                &[],
                &[],
            ),
        ],
    );
}

const PY: &str = "from iii import fn, register_worker\n\
    iii = register_worker('ws://x')\n\
    def log():\n    iii.call({'function_id': 'store::log', 'payload': {}})\n\
    def on_x(event): return event\n\
    ref = iii.register_function('w::on-x', on_x)\n\
    iii.register_function('w::on-y', lambda event: event)\n\
    iii.register_function('w::f', lambda x: iii.call({'function_id': 'w::on-x', 'payload': x}))\n\
    iii.register_function('w::g', lambda x: x)\n";

#[test]
fn python() {
    check(
        "w.py",
        PY,
        &[
            (
                "a decorator with the id",
                "@iii.on_observation_deliver('w::on-x')\nasync def deliver(call, observers):\n    log()",
                &[],
                X,
            ),
            (
                "a decorator of a ref",
                "@ref.on_observation_deliver\nasync def deliver(call, observers):\n    log()",
                &[],
                X,
            ),
            (
                "a decorator of a function of `fn`",
                "@fn(function_id='w::on-x')\ndef other(event): return event\n\
                 @other.on_observer_added\nasync def added(obs):\n    log()",
                &[],
                START_X,
            ),
            (
                "a decorator for each function",
                "@iii.on_observer_added\ndef added(obs):\n    log()",
                &[],
                START_EACH,
            ),
            (
                "a decorator of a function, and a second value of its name",
                "@fn(function_id='w::on-x')\ndef other(event): return event\n\
                 other = refs()\n@other.on_observation_deliver\nasync def deliver(call, observers):\n    log()",
                &[],
                EACH,
            ),
            (
                "a decorator of a function in a function, and one of the file with its name",
                "@fn(function_id='w::on-x')\ndef other(event): return event\n\
                 def setup():\n    @refs.of(1)\n    def other(event): return event\n\
                 \x20   @other.on_observation_deliver\n    async def deliver(call, observers):\n        log()",
                &[],
                EACH,
            ),
            (
                "a decorator of a function that `fn` does not make",
                "@refs.of(1)\ndef other(event): return event\n\
                 @other.on_observation_deliver\nasync def deliver(call, observers):\n    log()",
                &[],
                EACH,
            ),
            (
                "a decorator of a function, and one of another file with its name",
                "@refs.of(1)\ndef other(event): return event\n\
                 @other.on_observation_deliver\nasync def deliver(call, observers):\n    log()",
                &[(
                    "more.py",
                    "from iii import fn\n@fn(function_id='w::more')\ndef other(event): return event\n",
                )],
                EACH,
            ),
            (
                "the id and the hook",
                "def deliver(call, observers):\n    log()\niii.on_observation_deliver('w::on-x', deliver)",
                &[],
                X,
            ),
            (
                "the hook by its name",
                "def deliver(call, observers):\n    log()\niii.on_observation_deliver('w::on-x', hook=deliver)",
                &[],
                X,
            ),
            (
                "the id by its name",
                "def deliver(call, observers):\n    log()\niii.on_observation_deliver(function_id='w::on-x', hook=deliver)",
                &[],
                X,
            ),
            (
                "a hook for each function by its name",
                "def added(obs):\n    log()\niii.on_observer_added(function_id_or_hook=added)",
                &[],
                START_EACH,
            ),
            (
                "a hook for each function by its name, when an observer goes",
                "def removed(obs):\n    log()\niii.on_observer_removed(function_id_or_hook=removed)",
                &[],
                START_EACH,
            ),
            (
                "the id and the hook by their names",
                "def added(obs):\n    log()\niii.on_observer_added(hook=added, function_id_or_hook='w::on-x')",
                &[],
                START_X,
            ),
            (
                "a decorator with the id by its name",
                "@iii.on_observer_added(function_id_or_hook='w::on-x')\ndef added(obs):\n    log()",
                &[],
                START_X,
            ),
            (
                "`None` by its name takes the hook away",
                "iii.on_observer_added(function_id_or_hook=None)",
                &[],
                &[],
            ),
            (
                "the decorator as a call",
                "def deliver(call, observers):\n    log()\niii.on_observation_deliver('w::on-x')(deliver)",
                &[],
                X,
            ),
            (
                "a match by keys",
                "def key(call):\n    log()\n    return ''\n\
                 iii.on_observation_match('w::on-x', observer=lambda o: o.id, call=key)",
                &[],
                START_F_X,
            ),
            (
                "a match by keys of a ref",
                "def key(call):\n    log()\n    return ''\n\
                 ref.on_observation_match(observer=lambda o: o.id, call=key)",
                &[],
                START_F_X,
            ),
            (
                "a match by keys, in an object",
                "def key(call):\n    log()\n    return ''\nkeys = MatchKeys(observer=lambda o: o.id, call=key)\n\
                 iii.on_observation_match('w::on-x', keys)",
                &[],
                START_F_X,
            ),
            (
                "a decorator in a variable",
                "on_x_deliver = iii.on_observation_deliver('w::on-x')\n\
                 @on_x_deliver\ndef deliver(call, observers):\n    log()",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "the method by its text",
                "def deliver(call, observers):\n    log()\n\
                 getattr(iii, 'on_observation_deliver')('w::on-x', deliver)",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "an object that is a function",
                "class Deliver:\n    def __init__(self, to): self.to = to\n    async def __call__(self, call, observers): log()\niii.on_observation_deliver('w::on-x', Deliver(1))",
                &[],
                START_X,
            ),
            (
                "an object of a variable that is a function",
                "class Deliver:\n    def __init__(self, to): self.to = to\n    async def __call__(self, call, observers): log()\ndeliver = Deliver(1)\niii.on_observation_deliver('w::on-x', deliver)",
                &[],
                START_X,
            ),
            (
                "a method of a class",
                "class Hooks:\n    def __init__(self): iii.on_observation_deliver('w::on-x', self.deliver)\n    async def deliver(self, call, observers): log()\nHooks()",
                &[],
                START_X,
            ),
            (
                "an object that a function makes",
                "class Deliver:\n    async def __call__(self, call, observers): log()\ndef make(to):\n    return Deliver()\niii.on_observation_deliver('w::on-x', make(1))",
                &[],
                START_X,
            ),
            (
                "a function that a function makes",
                "def make(to):\n    async def deliver(call, observers): log()\n    return deliver\niii.on_observation_deliver('w::on-x', make(1))",
                &[],
                START_X,
            ),
            (
                "a `partial`",
                "from functools import partial\nasync def deliver(to, call, observers): log()\niii.on_observation_deliver('w::on-x', partial(deliver, 1))",
                &[],
                START_X,
            ),
            (
                "a loop over ids",
                "for id in ['w::on-x', 'w::on-y']:\n    iii.on_observation_deliver(id, lambda call, observers: log())",
                &[],
                EACH,
            ),
            (
                "`None` takes the hook away",
                "iii.on_observation_deliver('w::on-x', None)",
                &[],
                &[],
            ),
        ],
    );
}

const GO: &str = "package main\nimport iii \"github.com/iii-hq/iii/sdk/packages/go/iii\"\n\
    func log() { client.Call(ctx, iii.CallRequest{FunctionID: \"store::log\"}) }\n\
    func main() {\n\
    \tc, _ := iii.New(\"ws://x\")\n\
    \tref, _ := c.RegisterFunction(\"w::on-x\", func(ctx context.Context, x any) (any, error) { return x, nil })\n\
    \tc.RegisterFunction(\"w::on-y\", func(ctx context.Context, x any) (any, error) { return x, nil })\n\
    \tc.RegisterFunction(\"w::f\", func(ctx context.Context, x any) (any, error) { return c.Call(ctx, iii.CallRequest{FunctionID: \"w::on-x\"}) })\n\
    \tc.RegisterFunction(\"w::g\", func(ctx context.Context, x any) (any, error) { return x, nil })\n\
    \t_ = ref\nCODE\n}\n\
    func deliver(ctx context.Context, call *iii.Call, o []*iii.Observer) (any, error) { log(); return nil, nil }\n\
    func (h hooks) deliver(ctx context.Context, call *iii.Call, o []*iii.Observer) (any, error) { log(); return nil, nil }\n";

#[test]
fn go() {
    check(
        "main.go",
        GO,
        &[
            (
                "a function in the call",
                "c.OnObservationDeliverFor(\"w::on-x\", func(ctx context.Context, call *iii.Call, o []*iii.Observer) (any, error) { log(); return nil, nil })",
                &[],
                X,
            ),
            (
                "the name of a function",
                "c.OnObservationDeliverFor(\"w::on-x\", deliver)",
                &[],
                X,
            ),
            (
                "a variable with a function",
                "hook := func(ctx context.Context, call *iii.Call, o []*iii.Observer) (any, error) { log(); return nil, nil }\n\
                 c.OnObservationDeliverFor(\"w::on-x\", hook)",
                &[],
                START_X,
            ),
            (
                "an observer that is added",
                "c.OnObserverAddedFor(\"w::on-x\", func(ctx context.Context, o *iii.Observer) error { log(); return nil })",
                &[],
                START_X,
            ),
            (
                "a method",
                "type hooks struct{}\nvar h hooks\nc.OnObservationDeliverFor(\"w::on-x\", h.deliver)",
                &[],
                X,
            ),
            (
                "a loop over ids",
                "for _, id := range []string{\"w::on-x\", \"w::on-y\"} {\n	c.OnObservationDeliverFor(id, deliver)\n}",
                &[],
                EACH,
            ),
            (
                "a match by a function",
                "c.OnObservationMatchFor(\"w::on-x\", iii.MatchFunc(func(o *iii.Observer, c *iii.Call) bool { log(); return true }))",
                &[],
                START_X,
            ),
            (
                "a match by keys",
                "c.OnObservationMatchFor(\"w::on-x\", iii.MatchKeys(ids, func(c *iii.Call) []string { log(); return nil }))",
                &[],
                START_X,
            ),
            (
                "a ref that another line changes",
                "other, _ := c.RegisterFunction(\"w::on-y\", ok)\nother = refs()\nother.OnObservationDeliver(deliver)",
                &[],
                EACH,
            ),
            (
                "a ref of two blocks",
                "other := refs()\nif more {\n	other, _ := c.RegisterFunction(\"w::on-y\", ok)\n	_ = other\n}\nother.OnObservationDeliver(deliver)",
                &[],
                EACH,
            ),
            (
                "a ref of the second value",
                "one, other := c.RegisterFunction(\"w::on-y\", ok), refs()\n_ = one\nother.OnObservationDeliver(deliver)",
                &[],
                EACH,
            ),
            (
                "a ref of the package that a function changes",
                "}\nvar other = refs()\nfunc later() {\n	other, _ = c.RegisterFunction(\"w::on-y\", ok)\n	other.OnObservationDeliver(deliver)",
                &[],
                EACH,
            ),
            (
                "a ref of the package, and one of another function",
                "}\nvar other = refs()\nfunc later() { other.OnObservationDeliver(deliver) }\nfunc more() {\n	other, _ := c.RegisterFunction(\"w::on-y\", ok)\n	_ = other",
                &[],
                EACH,
            ),
            ("a ref", "ref.OnObservationDeliver(deliver)", &[], X),
            (
                "a chain on the client",
                "c.OnObserverAddedFor(\"w::on-y\", ok).OnObservationDeliverFor(\"w::on-x\", deliver)",
                &[],
                &["w::on-x", "w::on-y?"],
            ),
            (
                "a hook for each function",
                "c.OnObserverRemoved(func(ctx context.Context, o *iii.Observer) error { log(); return nil })",
                &[],
                START_EACH,
            ),
            (
                "the method as a value",
                "on := c.OnObservationDeliverFor\non(\"w::on-x\", deliver)",
                &[],
                START_EACH_NOT_READ,
            ),
            (
                "`nil` takes the hook away",
                "c.OnObservationDeliverFor(\"w::on-x\", nil)",
                &[],
                &[],
            ),
        ],
    );
}

const RUST: &str = "use iii_sdk::*;\nconst ON_X: &str = \"w::on-x\";\nconst ON_Y: &str = \"w::on-y\";\n\
    fn main() { let iii = client(); register(&iii); }\n\
    async fn log(iii: &IIIClient) { let _ = iii.call(CallRequest::new(\"store::log\", 1)).await; }\n\
    fn functions(iii: &IIIClient) {\n\
    \x20   iii.register_function(ON_X, RegisterFunction::new(|e: Value| Ok::<_, Error>(e)));\n\
    \x20   iii.register_function(ON_Y, RegisterFunction::new(|e: Value| Ok::<_, Error>(e)));\n\
    \x20   iii.register_function(\"w::f\", RegisterFunction::new_async(|e: Value| async move { iii.call(CallRequest::new(ON_X, e)).await }));\n\
    \x20   iii.register_function(\"w::g\", RegisterFunction::new(|e: Value| Ok::<_, Error>(e)));\n}\n";

/// The code of a hook of a struct.
const HOOKS: &str = "#[derive(Clone)]\nstruct Hooks { iii: IIIClient }\n\
    impl DeliverHook for Hooks {\n\
    \x20   async fn on_deliver(&self, call: Call, all: Vec<Observer>) -> Result<Value, Error> { log(&self.iii).await; Ok(call.input) }\n}\n";
/// Another struct with the same hook, which calls nothing.
const OTHER: &str = "struct Other;\nimpl DeliverHook for Other {\n\
    \x20   async fn on_deliver(&self, call: Call, all: Vec<Observer>) -> Result<Value, Error> { Ok(call.input) }\n}\n";

#[test]
fn rust() {
    let of_struct = |code: &str| format!("{HOOKS}{OTHER}{code}");
    let value = of_struct(
        "fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, Hooks { iii: iii.clone() }); functions(iii) }",
    );
    let two = of_struct(
        "fn register(iii: &IIIClient) {\n    let hooks = Hooks { iii: iii.clone() };\n\
         \x20   iii.on_observation_deliver_for(ON_Y, Other);\n\
         \x20   iii.on_observation_deliver_for(ON_X, hooks.clone());\n    functions(iii)\n}",
    );
    let unknown = of_struct(
        "fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, kit::make(iii)); functions(iii) }",
    );
    let of_helper = of_struct(
        "fn register(iii: &IIIClient) { on(iii, Hooks { iii: iii.clone() }); functions(iii) }\n\
         fn on(iii: &IIIClient, hook: impl DeliverHook) { iii.on_observation_deliver_for(ON_X, hook) }",
    );
    let by_macro = "struct Hooks { iii: IIIClient }\nimpl Hooks { fn new(iii: IIIClient) -> Self { Hooks { iii } } }\n\
        kit::deliver! { Hooks, |hooks, call| log(&hooks.iii).await }\n\
        fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, Hooks::new(iii.clone())); functions(iii) }";
    let of_macro = "kit::deliver! { struct Hooks; |hooks, call| log(&hooks.iii).await }\n\
        fn make(iii: &IIIClient) -> Box<dyn DeliverHook> { Box::new(Hooks::new(iii)) }\n\
        fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, make(iii)); functions(iii) }";
    let of_closure = "fn make(iii: &IIIClient) -> impl DeliverHook + use<> { let iii = iii.clone(); move |call, all| log(&iii) }\n\
        fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, make(iii)); functions(iii) }";
    let made = of_struct(
        "fn make(iii: &IIIClient) -> impl DeliverHook + use<> { let run = |x: u8| x; run(1); Hooks { iii: iii.clone() } }\n\
         fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, make(iii)); functions(iii) }",
    );
    let each_type = "trait Send { async fn send(&self, call: Call) -> Result<Value, Error>; }\nstruct Hooks { iii: IIIClient }\n\
        impl Send for Hooks { async fn send(&self, call: Call) -> Result<Value, Error> { log(&self.iii).await; Ok(call.input) } }\n\
        impl<T: Send> DeliverHook for T { async fn on_deliver(&self, call: Call, all: Vec<Observer>) -> Result<Value, Error> { self.send(call).await } }\n\
        fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, Hooks { iii: iii.clone() }); functions(iii) }";
    let by_macro_and_other = format!("{OTHER}{by_macro}");
    let typed = |value: &str| {
        format!(
            "fn register(iii: &IIIClient) {{ let hooks: Hooks = {value}; iii.on_observation_deliver_for(ON_X, hooks); functions(iii) }}"
        )
    };
    let of_let = of_struct(&typed("make(iii)"));
    let of_each_type = each_type.replace(
        "iii.on_observation_deliver_for(ON_X, Hooks { iii: iii.clone() })",
        "let hooks: Hooks = make(iii); iii.on_observation_deliver_for(ON_X, hooks)",
    );
    let of_other_crate = format!(
        "{OTHER}struct Hooks {{ iii: IIIClient }}\n\
         impl kit::Send for Hooks {{ async fn send(&self, call: Call) -> Result<Value, Error> {{ log(&self.iii).await; Ok(call.input) }} }}\n{}",
        typed("make(iii, |x: u8| x)")
    );
    let unit = format!(
        "{OTHER}struct Unit;\nimpl DeliverHook for Unit {{\n\
         \x20   async fn on_deliver(&self, call: Call, all: Vec<Observer>) -> Result<Value, Error> {{ log(iii).await; Ok(call.input) }}\n}}\n\
         fn register(iii: &IIIClient) {{ iii.on_observation_deliver_for(ON_X, Unit); functions(iii) }}"
    );
    let same_name = of_struct(
        "fn hooks() {}\nfn register(iii: &IIIClient) { let hooks = Hooks { iii: iii.clone() }; iii.on_observation_deliver_for(ON_X, hooks); functions(iii) }",
    );
    let added = "struct Hooks { iii: IIIClient }\nimpl AddedHook for Hooks {\n\
        \x20   async fn on_added(&self, obs: Observer) -> Result<(), ObserveRejection> { admit(&self.iii).await; Ok(()) }\n}\n\
        impl RemovedHook for Hooks { async fn on_removed(&self, obs: Observer) {} }\n\
        async fn admit(iii: &IIIClient) { log(iii).await }\n\
        fn register(iii: &IIIClient) { iii.on_observer_added_for(ON_X, Hooks { iii: iii.clone() }).on_observer_removed_for(ON_Y, Hooks { iii: iii.clone() }); functions(iii) }";
    let deliver = "async fn deliver(iii: &IIIClient, call: Call) -> Result<Value, Error> { log(iii).await; Ok(call.input) }\n";
    let in_loop = |ids: &str| {
        format!(
            "{deliver}const HOOKED: [&str; 2] = [ON_X, ON_Y];\nfn register(iii: &IIIClient) {{\n    for id in {ids} {{\n        let engine = iii.clone();\n\
             \x20       iii.on_observation_deliver_for(id, move |call: Call, all: Vec<Observer>| {{\n\
             \x20           let engine = engine.clone();\n            async move {{ deliver(&engine, call).await }}\n        }});\n    }}\n    functions(iii)\n}}"
        )
    };
    let (list, iter, constant) = (
        in_loop("[ON_X, ON_Y]"),
        in_loop("[ON_X].iter()"),
        in_loop("HOOKED"),
    );
    let (not_known, a_part) = (in_loop("ids()"), in_loop("[ON_X, other()]"));
    let (of_map, of_method, with_argument, empty) = (
        in_loop("[ON_X].map(|_| other())"),
        in_loop("[ON_X].others()"),
        in_loop("[ON_X].iter(other())"),
        in_loop("[]"),
    );
    let of_attribute = constant.replace("const HOOKED", "#[kit::more]\nconst HOOKED");
    let from = |code: &str| {
        format!("{deliver}fn register(iii: &IIIClient) {{\n    {code}\n    functions(iii)\n}}")
    };
    let closure = "|call: Call, all: Vec<Observer>| async move { deliver(iii, call).await }";
    let by_let = from(&format!(
        "let id = ON_X;\n    iii.on_observation_deliver_for(id, {closure});"
    ));
    let mut_let = from(&format!(
        "let mut id = ON_X;\n    id = other();\n    iii.on_observation_deliver_for(id, {closure});"
    ));
    let two_builds = from(&format!(
        "#[cfg(unix)]\n    let id = ON_X;\n    #[cfg(windows)]\n    let id = ON_Y;\n    iii.on_observation_deliver_for(id, {closure});"
    ));
    let by_path = from(&format!(
        "IIIClient::on_observation_deliver_for(&iii, ON_X, {closure});"
    ));
    let boxed = from(&format!(
        "iii.on_observation_deliver_for(ON_X, Box::new({closure}));"
    ));
    let a_ref = from(&format!(
        "let on_x = iii.register_function(ON_X, RegisterFunction::new(|e: Value| Ok::<_, Error>(e)));\n    on_x.on_observation_deliver({closure});"
    ));
    let chain = from(&format!(
        "iii.register_function(ON_X, RegisterFunction::new(|e: Value| Ok::<_, Error>(e))).on_observation_deliver({closure});"
    ));
    let each = from("iii.on_observer_removed(|obs: Observer| async move { log(iii).await });");
    let keys = from(
        "iii.on_observation_match_for(ON_X, Match::keys(|obs| obs.id().into(), |call| key(call)));",
    ) + "\nfn key(call: &Call) -> Keys { let _ = iii.call(CallRequest::new(\"store::log\", 1)); Keys::none() }";
    let rule = from(
        "let rule = Match::predicate(|obs, call| wants(call));\n    iii.on_observation_match_for(ON_X, rule);",
    ) + "\nfn wants(call: &Call) -> bool { let _ = iii.call(CallRequest::new(\"store::log\", 1)); true }";
    let name = "async fn deliver(call: Call, all: Vec<Observer>) -> Result<Value, Error> { log(iii).await; Ok(call.input) }\n\
        fn register(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, deliver); functions(iii) }";
    let format = "fn register(iii: &IIIClient) { on(iii, \"w\"); functions(iii) }\n\
        fn on(iii: &IIIClient, worker: &str) { iii.on_observation_deliver_for(&format!(\"{worker}::on-x\"), |call: Call, all: Vec<Observer>| async move { log(iii).await; Ok(call.input) }); }";
    let helper = "fn register(iii: &IIIClient) { on(iii, ON_X, |call: Call, all: Vec<Observer>| async move { log(iii).await; Ok(call.input) }); functions(iii) }\n\
        fn on(iii: &IIIClient, id: &str, hook: impl DeliverHook) { iii.on_observation_deliver_for(id, hook); }";
    let again = "fn register(iii: &IIIClient) { hooks(iii); functions(iii);\n    iii.register_function(\"w::g\", RegisterFunction::new_async(|e: Value| async move { hooks(iii); Ok(e) }));\n}\n\
        fn hooks(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, |call: Call, all: Vec<Observer>| async move { log(iii).await; Ok(call.input) }); }";
    let own = "fn register(iii: &IIIClient) { hooks(iii); functions(iii);\n    iii.register_function(\"w::g\", RegisterFunction::new_async(|e: Value| async move { hooks(iii); Ok(e) }));\n}\n\
        fn hooks(iii: &IIIClient) { iii.on_observation_deliver_for(ON_X, |call: Call| async move { log(iii).await }); }\n\
        trait Run { fn on_observation_deliver_for(&self, id: &str, run: impl Fn(Call)); }\n\
        impl Run for IIIClient { fn on_observation_deliver_for(&self, id: &str, run: impl Fn(Call)) { run(Call::new()) } }";
    let in_macro = from(
        "tokio::select! { _ = done() => { iii.on_observation_deliver_for(ON_X, kit::hook()); } }",
    );
    let no_argument = from("IIIClient::on_observation_deliver_for();");
    let test = "fn register(iii: &IIIClient) { functions(iii) }\n#[cfg(test)]\nmod tests {\n    fn t(iii: &IIIClient) { iii.on_observer_added(|obs: Observer| async move { super::log(iii).await }); }\n}";
    check(
        "src/main.rs",
        RUST,
        &[
            ("a struct", &value, &[], X),
            ("a copy of a struct, and another struct", &two, &[], X),
            ("a value of another crate", &unknown, &[], X),
            ("a closure in a `Box`", &boxed, &[], X),
            ("a struct through a helper", &of_helper, &[], X),
            (
                "a struct for an observer that is added",
                added,
                &[],
                START_X,
            ),
            ("a struct with the hook of a macro", by_macro, &[], NOT_READ),
            (
                "a struct with the hook of a macro, and another struct",
                &by_macro_and_other,
                &[],
                NOT_READ,
            ),
            ("a struct of a `let` with a type", &of_let, &[], X),
            (
                "a hook of each type, for a `let` with a type",
                &of_each_type,
                &[],
                X,
            ),
            (
                "a hook of each type of another crate",
                &of_other_crate,
                &[],
                NOT_READ,
            ),
            ("a struct with no fields", &unit, &[], X),
            ("a variable with the name of a function", &same_name, &[], X),
            ("a struct of a macro", of_macro, &[], NOT_READ),
            ("a closure of a function", of_closure, &[], START_X),
            ("a struct that a function makes", &made, &[], X),
            ("a hook of each type", each_type, &[], X),
            ("a loop over a list", &list, &[], BOTH),
            ("a loop over a list by `iter`", &iter, &[], X),
            ("a loop over a constant", &constant, &[], BOTH),
            (
                "a loop over a list that is not known",
                &not_known,
                &[],
                EACH,
            ),
            (
                "a loop over a list with a part that is not known",
                &a_part,
                &[],
                EACH,
            ),
            ("a loop over other values of a list", &of_map, &[], EACH),
            ("a loop over what a method gives", &of_method, &[], EACH),
            (
                "a loop over a list with an argument",
                &with_argument,
                &[],
                EACH,
            ),
            ("a loop over an empty list", &empty, &[], EACH),
            (
                "a loop over a constant that an attribute can change",
                &of_attribute,
                &[],
                EACH,
            ),
            ("an id by a `let`", &by_let, &[], X),
            ("an id by a `let mut`", &mut_let, &[], EACH),
            ("an id of two builds", &two_builds, &[], EACH),
            ("the path of the method", &by_path, &[], X),
            ("a ref", &a_ref, &[], X),
            ("a chain on a registration", &chain, &[], X),
            ("a hook for each function", &each, &[], START_EACH),
            ("a match by keys", &keys, &[], START_X),
            ("a match in a variable", &rule, &[], START_X),
            ("the name of a function", name, &[], X),
            ("an id by a `format!`", format, &[], X),
            ("a helper with the id and the hook", helper, &[], X),
            ("a function that sets the hook again", again, &[], X),
            (
                "a method of the worker with the name",
                own,
                &[],
                &["start", "w::g", "w::on-x"],
            ),
            ("in a macro", &in_macro, &[], EACH_NOT_READ),
            ("a call with no argument", &no_argument, &[], EACH_NOT_READ),
            ("in a test", test, &[], &[]),
        ],
    );
}

/// The hook of `http::on-request` has code, and its handler is no code of the worker: the
/// function stays unread.
#[test]
fn a_hook_does_not_make_the_handler_read() {
    let found = scan_of(&[(
        "w.ts",
        "import { save } from 'other'\niii.registerFunction('w::on-x', save)\n\
         iii.onObservationDeliver('w::on-x', async () => { await log() })\n",
    )]);
    assert_eq!(found.unread.len(), 1, "{:?}", found.unread);
}

/// The lines of the hook are lines of its function, and not of the one that calls it.
#[test]
fn the_lines_of_a_hook() {
    let code = "iii.onObservationDeliver('w::on-x', async (call) => {\n  if (call.input.big) {\n    big()\n  }\n})\n\
                function big() {\n  return 1\n}\n";
    let found = scan_of(&[("w.ts", &format!("{TS}{code}"))]);
    let has = |id: &str, line: usize| {
        let mut all = found.functions[id].iter();
        all.any(|(_, first, last)| (*first..=*last).contains(&line))
    };
    let first = TS.lines().count() + 1;
    for line in [first + 2, first + 6] {
        assert!(has("w::on-x", line), "line {line}");
        assert!(!has("w::f", line), "line {line}");
    }
}

/// A function that the handler runs too is no code of the hook alone.
#[test]
fn the_lines_that_only_a_hook_runs() {
    let code = "iii.registerFunction('w::z', async (event) => {\n  return both(event)\n})\n\
                iii.onObservationDeliver('w::z', async (call) => {\n  one(both(call))\n})\n\
                function both(x) {\n  return x\n}\n\
                function one(x) {\n  return x\n}\n\
                iii.onObserverAdded('w::z', async (observer) => {\n  one(both(two(observer)))\n})\n\
                function two(x) {\n  return x\n}\n";
    let found = scan_of(&[("w.ts", &format!("{TS}{code}"))]);
    let first = TS.lines().count() + 1;
    let span = |from: usize| ("w.ts".to_string(), first + from, first + from + 2);
    let hooks = &found.hooks["w::z"];
    assert_eq!(hooks.of_calls, [span(3), span(9)]);
    assert_eq!(hooks.of_observers, [span(12), span(15)]);
    assert_eq!(found.functions["w::z"], [0, 3, 6, 9, 12, 15].map(span));
    assert_eq!(found.hooks.len(), 1);
}

/// The clone of a repository can have any name, also the one of the SDK.
#[test]
fn the_names_of_the_folders_above_a_worker_are_no_code_of_the_sdk() {
    const DELIVER: &str = "class Deliver:\n    async def __call__(self, call, observers): log()\n\
        iii.on_observation_deliver('w::on-x', Deliver())\n";
    const HELPED: &str = "from iii_helpers import get as call\n\
        def get(id): log()\n\
        async def ask(): return await call('a')\n\
        iii.register_function('w::h', ask)\n";
    let python = format!("{PY}{HELPED}{DELIVER}");
    let typescript = format!(
        "{TS}import {{ get as call }} from '@iii-dev/helpers'\n\
         import {{ createChannel as open }} from 'iii-sdk'\n\
         export function get() {{ return log() }}\n\
         export function createChannel() {{ return log() }}\n\
         iii.registerFunction('w::h', async () => call('a'))\n\
         iii.registerFunction('w::i', async () => open())\n"
    );
    let go = GO.replace("CODE", "c.OnObservationDeliverFor(\"w::on-x\", deliver)");
    let rust = format!("{RUST}fn register(iii: &IIIClient) {{ functions(iii) }}\n");
    let package = r#"{ "dependencies": { "iii-sdk": "1", "@iii-dev/helpers": "1" } }"#;
    let workers: [&[(&str, &str)]; 4] = [
        &[("w.py", &python)],
        &[("w.ts", &typescript), ("package.json", package)],
        &[("main.go", &go)],
        &[("src/main.rs", &rust)],
    ];
    for files in workers {
        let other = scan_in("some/deep/worker", files);
        assert!(other.functions.contains_key("w::f"), "{files:?}");
        for inside in [
            "iii/deep/worker",
            "iii.next/helpers/iii_helpers",
            "some/iii/iii-sdk",
        ] {
            assert_eq!(scan_in(inside, files), other, "{inside}: {files:?}");
        }
    }
    let of = |files: &[(&str, &str)]| has_log(&scan_in("some/worker", files));
    assert_eq!(of(&[("w.py", &python)]), START_X);
    // A module of the worker with this name is its code, also when it is the folder of the worker.
    let own = "def register_worker(url): ...\n";
    assert_eq!(
        of(&[("w.py", &python), ("iii/__init__.py", own)]),
        START_F_X
    );
    let inside = [("w.py", &*python), ("__init__.py", own)];
    assert_eq!(has_log(&scan_in("some/iii", &inside)), START_F_X);
}
