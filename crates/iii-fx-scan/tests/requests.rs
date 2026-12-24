// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The request of a call of the client in JavaScript, TypeScript and Python,
//! when it is not a literal in the call: a constant, a parameter of a wrapper,
//! or a value that the scan does not know. Such a call never gives nothing.

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};

use iii_fx_scan::scan;

/// The functions that `w::run` calls, in a worker with these files, separated
/// by a space: `?` is a call whose id the scan does not know.
fn called(files: &[(&str, &str)]) -> String {
    let folder = tempfile::tempdir().expect("a temp folder");
    for (file, text) in files {
        let file = folder.path().join(file);
        fs::create_dir_all(file.parent().expect("a folder")).expect("make the folder");
        fs::write(file, text).expect("write the file");
    }
    let found = scan(folder.path(), None).expect("the scan reads the worker");
    assert!(
        found.functions.contains_key("w::run"),
        "no function in {files:?}"
    );
    let targets: BTreeSet<&str> = found
        .calls
        .iter()
        .filter(|call| call.functions.iter().any(|id| id == "w::run"))
        .map(|call| call.target.as_deref().unwrap_or("?"))
        .collect();
    targets.into_iter().collect::<Vec<_>>().join(" ")
}

/// Each case as JavaScript and as TypeScript: (the code, what `w::run` calls).
fn javascript(cases: &[(&str, &str)]) {
    let mut wrong = Vec::new();
    for (code, expected) in cases {
        for file in ["index.js", "index.ts"] {
            let text = format!(
                "import {{ registerWorker }} from 'iii-sdk'\n\
                 const iii = registerWorker('ws://localhost')\n\
                 iii.registerFunction('w::run', run)\n{code}\n"
            );
            let found = called(&[(file, &text)]);
            if found != *expected {
                wrong.push(format!(
                    "{file}: `{found}`, expected `{expected}`:\n{code}\n"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each case as TypeScript only.
fn typescript(cases: &[(&str, &str)]) {
    for (code, expected) in cases {
        let text = format!("iii.registerFunction('w::run', run)\n{code}\n");
        assert_eq!(called(&[("index.ts", &text)]), *expected, "{code}");
    }
}

fn python(cases: &[(&str, &str)]) {
    let mut wrong = Vec::new();
    for (code, expected) in cases {
        let text = format!(
            "from iii import CallRequest, register_worker\n\
             iii = register_worker('ws://localhost')\n\
             {code}\n\
             iii.register_function('w::run', run)\n"
        );
        let found = called(&[("main.py", &text)]);
        if found != *expected {
            wrong.push(format!("`{found}`, expected `{expected}`:\n{code}\n"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ------------------------------------------------------------- JavaScript, TypeScript

#[test]
fn javascript_reads_a_request_with_one_value() {
    javascript(&[
        // In the function.
        (
            "async function run(p) { const r = { function_id: 'db::write', payload: p }; return iii.call(r) }",
            "db::write",
        ),
        (
            "async function run(p) { let r = { payload: p, 'function_id': 'db::write' }; return iii.trigger((r)) }",
            "db::write",
        ),
        (
            "async function run(p) { if (p) { var r = { function_id: SAVE } } return iii.call(r) }\nconst SAVE = 'db::write'",
            "db::write",
        ),
        // In the file, before and after the function.
        (
            "const SAVE = { function_id: 'db::write' }\nasync function run() { return iii.call(SAVE) }",
            "db::write",
        ),
        (
            "const run = async () => iii.call(SAVE)\nconst SAVE = Object.freeze({ function_id: 'db::write' })",
            "db::write",
        ),
        // Through a second name.
        (
            "async function run() { const a = { function_id: 'db::write' }; const b = a; return iii.call(b) }",
            "db::write",
        ),
        // A spread before the id does not change it, and a spread can give it.
        (
            "import { base } from './base.js'\nasync function run() { const r = { ...base, function_id: 'db::write' }; return iii.call(r) }",
            "db::write",
        ),
        (
            "const base = { function_id: 'db::write' }\nasync function run(p) { return iii.call({ ...base, payload: p }) }",
            "db::write",
        ),
        (
            "async function run(p) { return iii.call({ function_id: 'db::write', ...(p ? { payload: p } : {}), ...(p && { timeoutMs: 1 }) }) }",
            "db::write",
        ),
        // Each value of a condition.
        (
            "async function run(p) { return iii.call(p ? { function_id: 'db::a' } : { function_id: 'db::b' }) }",
            "db::a db::b",
        ),
        // The code reads the request, or writes another field.
        (
            "async function run(p) { const r = { function_id: 'db::write' }; r.payload = p; r['timeoutMs'] = 1\n\
             console.log(r.function_id, JSON.stringify(r)); const { payload } = r; if (!r) return payload; return iii.call(r) }",
            "db::write",
        ),
        // The nearest `r`.
        (
            "const r = { function_id: 'db::other' }\nasync function run() { const r = { function_id: 'db::write' }; return iii.call(r) }\nfunction f(r) { r.function_id = 1 }",
            "db::write",
        ),
        // Two arguments, when the scan reads the request.
        (
            "async function run() { const r = { function_id: 'db::write' }; return iii.call(r, 1) }",
            "db::write",
        ),
    ]);
}

#[test]
fn javascript_does_not_guess_a_request() {
    javascript(&[
        // The caller of the function gives it, or another file.
        ("async function run(r) { return iii.call(r) }", "?"),
        ("async function run({ r }) { return iii.trigger(r) }", "?"),
        (
            "import { r } from './requests.js'\nasync function run() { return iii.call(r) }",
            "?",
        ),
        (
            "async function run() { return iii.call(globalThis.r) }",
            "?",
        ),
        // A second value.
        (
            "async function run(p) { let r = { function_id: 'db::a' }; if (p) r = { function_id: 'db::b' }; return iii.call(r) }",
            "?",
        ),
        (
            "async function run(p) { let r; if (p) { r = { function_id: 'db::a' } } return iii.call(r) }",
            "?",
        ),
        (
            "async function run(p) { for (const r of p) await iii.call(r) }",
            "?",
        ),
        // A change of the field.
        (
            "async function run() { const r = { function_id: 'db::a' }; r.function_id = 'db::b'; return iii.call(r) }",
            "?",
        ),
        (
            "async function run() { const r = { function_id: 'db::a' }; r['function_id'] = 'db::b'; return iii.call(r) }",
            "?",
        ),
        (
            "async function run(p) { const r = { function_id: 'db::a' }; r[p.key] = 'db::b'; return iii.call(r) }",
            "?",
        ),
        (
            "async function run(p) { const r = { function_id: 'db::a' }; Object.assign(r, p); return iii.call(r) }",
            "?",
        ),
        (
            "async function run(p) { const r = { function_id: 'db::a' }; [r.function_id] = p; return iii.call(r) }",
            "?",
        ),
        (
            "async function run(p) { switch (p) { case 1: const r = { function_id: 'db::a' }; case 2: r.function_id = 'db::b'; default: return iii.call(r) } }",
            "?",
        ),
        (
            "async function run() { const r = { function_id: 'db::a' }; r.function\\u005fid = 'db::b'; return iii.call(r) }",
            "?",
        ),
        // Code that gets the request can change it.
        (
            "import { route } from './route.js'\nasync function run() { const r = { function_id: 'db::a' }; route(r); return iii.call(r) }",
            "?",
        ),
        (
            "async function run() { const a = { function_id: 'db::a' }; const b = a; b.function_id = 'db::b'; return iii.call(a) }",
            "?",
        ),
        (
            "async function run() { const a = { function_id: 'db::a' }; const b = a; b.function_id = 'db::b'; return iii.call(b) }",
            "?",
        ),
        (
            "async function run() { const r = { function_id: 'db::a' }; const q = { r }; q.r.function_id = 'db::b'; return iii.call(r) }",
            "?",
        ),
        (
            "export const r = { function_id: 'db::a' }\nasync function run() { return iii.call(r) }",
            "?",
        ),
        // A spread, a computed key, a getter.
        (
            "async function run(p) { return iii.call({ ...p.request }) }",
            "?",
        ),
        (
            "async function run(p) { return iii.call({ [p.key]: 'db::a' }) }",
            "?",
        ),
        (
            "async function run(p) { return iii.call({ get function_id() { return p.id } }) }",
            "?",
        ),
        // The id that the scan reads stays, with the one that the spread can give.
        (
            "async function run(p) { return iii.call({ function_id: 'db::write', ...p.more }) }",
            "? db::write",
        ),
        // The result of a call, a field, the rest of the arguments.
        (
            "async function run(p) { return iii.call(request(p)) }\nfunction request(p) { return { function_id: 'db::a' } }",
            "?",
        ),
        ("async function run(p) { return iii.call(p.request) }", "?"),
        (
            "async function run(...all) { return iii.call(...all) }",
            "?",
        ),
        // Two arguments, on a client that the scan knows.
        ("async function run(r) { return iii.call(r, 1) }", "?"),
    ]);
}

#[test]
fn javascript_follows_a_wrapper_to_the_ids_of_its_callers() {
    let calls = "async function run(p) { return client.call('db::write', p) }";
    for client in [
        "const client = { call: (id, input) => iii.call({ function_id: id, payload: input ?? {} }) }",
        "const client = { call: async (id, input) => { const r = { function_id: id, payload: input }; return iii.call(r) } }",
        "const client = { call: function (id, input) { return iii.call({ function_id: id, payload: input }) } }",
        "const client = { 'call': (id, input) => iii.call({ function_id: id, payload: input }) }",
        "const client = { call(id, input) { return iii.call({ function_id: id, payload: input }) } }",
        "const client = {}\nclient.call = (id, input) => iii.call({ function_id: id, payload: input })",
        "class Client { call = (id, input) => iii.call({ function_id: id, payload: input }) }\nconst client = new Client()",
        "class Client { call(id, input) { return iii.call({ function_id: id, payload: input }) } }\nconst client = new Client()",
        // Another `id` in the worker, with a text.
        "const client = { call: (id, input) => iii.call({ function_id: id, payload: input }) }\nfunction other() { const id = 'db::other'; return id }",
    ] {
        javascript(&[(&format!("{client}\n{calls}"), "db::write")]);
    }
    javascript(&[
        // A wrapper of a wrapper.
        (
            "const client = { call: (id, input) => iii.call({ function_id: id, payload: input }) }\n\
             const save = (id, input) => client.call(id, input)\n\
             async function run(p) { return save('db::write', p) }",
            "db::write",
        ),
        // The wrapper gets the request.
        (
            "const client = { call: (request) => iii.call(request) }\n\
             async function run(p) { return client.call({ function_id: 'db::write', payload: p }) }",
            "db::write",
        ),
        (
            "const client = { call: (request) => iii.call({ ...request, timeoutMs: 5 }) }\n\
             async function run(p) { const { call } = client; const r = { function_id: 'db::write' }; return call(r) }",
            "db::write",
        ),
        (
            "function send(request) { return iii.call(request) }\n\
             const later = (request) => send(request)\n\
             async function run(p) { await later({ function_id: 'db::a' }); return send(p ? { function_id: 'db::b' } : B) }\n\
             const B = { function_id: 'db::c' }",
            "db::a db::b db::c",
        ),
        // The name of the method, without the client.
        (
            "const { call } = iii\nasync function run(p) { return call({ function_id: 'db::write', payload: p }) }",
            "db::write",
        ),
        (
            "const send = iii.call.bind(iii)\nasync function run(p) { return send({ function_id: 'db::write', payload: p }) }",
            "db::write",
        ),
        (
            "async function run(p) { return iii['call']({ function_id: 'db::write', payload: p }) }",
            "db::write",
        ),
    ]);
}

#[test]
fn javascript_does_not_guess_the_ids_of_a_wrapper() {
    javascript(&[
        // The caller gives an id that is not known.
        (
            "const client = { call: (id, input) => iii.call({ function_id: id, payload: input }) }\n\
             async function run(p) { return client.call(p.id, p) }",
            "?",
        ),
        (
            "const client = { call: (request) => iii.call(request) }\n\
             async function run(p) { return client.call(p.request) }",
            "?",
        ),
        (
            "function send(request) { return iii.call(request) }\n\
             async function run(p) { return send(p.request) }",
            "?",
        ),
        // The wrapper changes it.
        (
            "function send(id) { id = `db::${id}`; return iii.call({ function_id: id }) }\n\
             async function run() { return send('write') }",
            "?",
        ),
        (
            "function send(request) { request.function_id = 'db::b'; return iii.call(request) }\n\
             async function run() { return send({ function_id: 'db::a' }) }",
            "?",
        ),
        // A function in the wrapper runs the call.
        (
            "function send(request) { return retry(() => iii.call(request)) }\n\
             async function run() { return send({ function_id: 'db::a' }) }\nfunction retry(f) { return f() }",
            "?",
        ),
        (
            "function send(request) { const r = { ...request }; const go = (request) => iii.call(r); return go({ function_id: 'db::b' }) }\n\
             async function run() { return send({ function_id: 'db::a' }) }",
            "?",
        ),
        // Nobody calls the wrapper with a request that the scan can read.
        (
            "class Client { send(request) { return iii.call(request) } }\n\
             async function run(p) { p.response.send('text'); p.response.send({ ok: true }) }",
            "?",
        ),
        (
            "function send(request) { return iii.call(request) }\n\
             async function run(p) { return p.map(send) }",
            "?",
        ),
        // A name with another value near the call, and a text of that name in the worker.
        (
            "async function run({ id }) { return iii.call({ function_id: id }) }\nfunction f() { const id = 'db::a'; return id }",
            "?",
        ),
        (
            "async function run(p) { let id = 'db::a'; if (p) id = p.id; return iii.call({ function_id: id }) }",
            "?",
        ),
        (
            "const { call } = iii\nasync function run(p) { return call(p) }",
            "?",
        ),
    ]);
}

#[test]
fn javascript_call_of_a_function_is_no_call_of_the_client() {
    javascript(&[
        (
            "function save() {}\nasync function run(p) { save.call(p); (function () {}).call(this); return [].slice.call(p) }",
            "",
        ),
        (
            "async function run(p) { Object.prototype.toString.call(p); p.done.call(this); return p.own.call(p, 'a') }",
            "",
        ),
        // `this` is no request, and the file writes the method of `store`.
        (
            "class Job { constructor(handler) { this.handler = handler } go() { return this.handler.call(this) } }\nasync function run(p) { return new Job(p.handler).go() }",
            "",
        ),
        (
            "const store = { quiet() {} }\nasync function run() { return store.quiet.call(store) }",
            "",
        ),
        // The object that a caller gives can be a request with the client in it.
        ("async function run(r) { return r.client.call(r) }", "?"),
        (
            "async function run(p) { return p.job?.client.call((p.job)) }",
            "?",
        ),
        (
            "async function run() { const r = { function_id: 'db::write', client: iii }; return r.client.call(r) }",
            "db::write",
        ),
        (
            "const store = { quiet() {} }\nasync function run(p) { return store.quiet.call(p) }",
            "",
        ),
        (
            "class Store { quiet() {} }\nconst store = new Store()\nasync function run(p) { return store.quiet.call(p) }",
            "",
        ),
        // The client in a field of an object, with a request that has its name.
        (
            "async function run(p) { return p.iii.call(p.request) }",
            "?",
        ),
        ("async function run(iii) { return p.iii.call(iii) }", "?"),
        // The observer has the function: a call by it has no id.
        (
            "async function run(p) { const r = { observer: p.observer }; return iii.call(r) }",
            "",
        ),
        // The code of `bump.call` is in the file: it can change the request.
        (
            "const bump = { call(r) { r.function_id = 'x::y' } }\nasync function run() { const request = { function_id: 'db::write' }; bump.call(request); return iii.call(request) }",
            "?",
        ),
        (
            "class Bump { call(r) { r.function_id = 'x::y' } }\nconst bump = new Bump()\nasync function run() { const request = { function_id: 'db::write' }; bump.call(request); return iii.call(request) }",
            "?",
        ),
        (
            "class Bump { trigger = (r) => { r.function_id = 'x::y' }; go(request) { this.trigger(request) } }\nasync function run(p) { return new Bump().go(p) }",
            "",
        ),
        (
            "const bump = { call(r) { r.done = true } }\nasync function run(p) { return bump.call(p.request) }",
            "",
        ),
        // The file can give the method another value, or `this` is another object.
        (
            "const client = { call(r) { return r } }\nclient.call = iii.call\nasync function run(p) { return client.call(p.request) }",
            "?",
        ),
        (
            "const client = { call(r) { return r } }\nObject.assign(client, p)\nasync function run(p) { return client.call(p.request) }",
            "?",
        ),
        (
            "const client = { call(r) { return r }, ...p }\nasync function run(p) { return client.call(p.request) }",
            "?",
        ),
        (
            "class Client { constructor() { return iii } call(r) { return r } }\nconst client = new Client()\nasync function run(p) { return client.call(p.request) }",
            "?",
        ),
        (
            "const client = { get call() { return iii.call } }\nasync function run(p) { return client.call(p.request) }",
            "?",
        ),
        (
            "class Client { call(r) { return r } go(p) { return make({ call: this.other, go: function () { return this.call(p.request) } }) } }\nconst client = new Client()\nasync function run(p) { return client.go(p) }",
            "?",
        ),
        // A client in a local name, and an object that has its method.
        (
            "async function run() { const client = p.iii; const request = { function_id: 'db::write' }; client.call(request); return iii.call(request) }\nconst p = { iii }",
            "db::write",
        ),
        (
            "const client = { call: iii.call }\nasync function run() { const request = { function_id: 'db::write' }; return client.call(request) }",
            "db::write",
        ),
        // An object of the worker that is a client: the call that writes its id counts.
        (
            "const client = { call(r) { return socket.send(r) } }\nasync function run() { return client.call({ function_id: 'db::write' }) }",
            "db::write",
        ),
        (
            "class Client { call(r) { return socket.send(r) } save() { return this.call({ function_id: 'db::write' }) } }\nconst client = new Client()\nasync function run() { return client.save() }",
            "db::write",
        ),
        // The page API of a client takes the id first.
        (
            "async function run(p) { return p.host.call(SAVE) }\nconst SAVE = 'db::write'",
            "",
        ),
    ]);
}

#[test]
fn typescript_reads_through_its_types() {
    typescript(&[
        (
            "async function run(p: P) { const r = { function_id: 'db::write' } as const; return iii.call<P, void>(r satisfies CallRequest) }",
            "db::write",
        ),
        (
            "async function run(p: P) { const r: CallRequest<P> = <CallRequest<P>>{ function_id: 'db::write', payload: p }; return iii!.call(r!) }",
            "db::write",
        ),
        (
            "const client: Client = {\n  call: <T>(id: string, input?: unknown) =>\n    iii.call<unknown, T>({ function_id: id, payload: input ?? {} }),\n}\n\
             export async function run(p: P) { const { rows } = await client.call<Rows>('db::write', p); return rows }",
            "db::write",
        ),
        // The grammar reads `await iii.call<T>(..)` as `(await iii.call)<T>(..)`.
        (
            "async function run(p: P) { const r = { function_id: 'db::b' }\n\
             void iii.call<P, void>({ function_id: 'db::a' }); await iii.call<P, void>(r)\n\
             return (await iii.trigger<P, number>({ function_id: 'db::c' })) + 1 }",
            "db::a db::b db::c",
        ),
        (
            "async function run(p: P) { await iii.call<P, void>(p) }",
            "?",
        ),
        (
            "async function save(p: P) { await iii.call({ function_id: 'db::write' }) }\n\
             async function run(p: P) { await save<P>(p) }",
            "db::write",
        ),
        (
            "class Client { private send = async (request: CallRequest) => { return this.iii.call(request) }\n\
             save(p: P) { return this.send({ function_id: 'db::write', payload: p }) } }\n\
             async function run(p: P) { return new Client().save(p) }",
            "db::write",
        ),
        // The type of the parameter says that it is an id: this is a call of a wrapper.
        (
            "async function run(p: P) { return save('db::write') }\nfunction save(id: string) { return client.call(id) }\n\
             const client = { call: (id: string) => iii.call({ function_id: id }) }",
            "db::write",
        ),
        (
            "async function run(r: CallRequest) { return iii.call(r) }",
            "?",
        ),
    ]);
}

// ------------------------------------------------------------- Python

#[test]
fn python_reads_a_request_with_one_value() {
    python(&[
        (
            "def run(p):\n    r = {\"function_id\": \"db::write\", \"payload\": p}\n    return iii.call(r)",
            "db::write",
        ),
        (
            "async def run(p):\n    r: CallRequest = CallRequest(function_id=SAVE, payload=p)\n    return await iii.call_async(request=r)\nSAVE = \"db::write\"",
            "db::write",
        ),
        (
            "SAVE = dict(function_id=\"db::write\")\ndef run(p):\n    return iii.trigger((SAVE))",
            "db::write",
        ),
        (
            "def run(p):\n    return iii.call({**p.base, \"function_id\": \"db::write\"})",
            "db::write",
        ),
        (
            "BASE = {\"function_id\": \"db::write\"}\ndef run(p):\n    return iii.call({**BASE, \"payload\": p})",
            "db::write",
        ),
        (
            "def run(p):\n    return iii.call({\"function_id\": \"db::a\"} if p else CallRequest(function_id=\"db::b\"))",
            "db::a db::b",
        ),
        (
            "def run(p):\n    r = {\"function_id\": \"db::write\"}\n    r[\"payload\"] = p\n    print(r[\"function_id\"], r.get(\"payload\"))\n    if r:\n        return iii.call(r)",
            "db::write",
        ),
        (
            "def run(p):\n    r = CallRequest(function_id=\"db::write\")\n    r.payload = p\n    return iii.call(r)",
            "db::write",
        ),
        (
            "r = {\"function_id\": \"db::other\"}\ndef run(p):\n    r = {\"function_id\": \"db::write\"}\n    return iii.call(r)",
            "db::write",
        ),
    ]);
}

#[test]
fn python_does_not_guess_a_request() {
    python(&[
        ("def run(r):\n    return iii.call(r)", "?"),
        (
            "from requests_of_app import r\ndef run(p):\n    return iii.call(r)",
            "?",
        ),
        (
            "def run(p):\n    r = {\"function_id\": \"db::a\"}\n    if p:\n        r = {\"function_id\": \"db::b\"}\n    return iii.call(r)",
            "?",
        ),
        (
            "r = {\"function_id\": \"db::a\"}\ndef change():\n    global r\n    r = {\"function_id\": \"db::b\"}\ndef run(p):\n    return iii.call(r)",
            "?",
        ),
        ("def run(p):\n    for r in p:\n        iii.call(r)", "?"),
        ("def run(p):\n    return [iii.call(r) for r in p]", "?"),
        (
            "def run(p):\n    r = {\"function_id\": \"db::a\"}\n    r[\"function_id\"] = \"db::b\"\n    return iii.call(r)",
            "?",
        ),
        (
            "def run(p):\n    r = CallRequest(function_id=\"db::a\")\n    r.function_id = \"db::b\"\n    return iii.call(r)",
            "?",
        ),
        (
            "def run(p):\n    r = {\"function_id\": \"db::a\"}\n    r[p.key] = \"db::b\"\n    return iii.call(r)",
            "?",
        ),
        (
            "def run(p):\n    r = {\"function_id\": \"db::a\"}\n    r.update(p)\n    return iii.call(r)",
            "?",
        ),
        (
            "def run(p):\n    r = {\"function_id\": \"db::a\"}\n    r |= p\n    return iii.call(r)",
            "?",
        ),
        (
            "from route import route\ndef run(p):\n    r = {\"function_id\": \"db::a\"}\n    route(r)\n    return iii.call(r)",
            "?",
        ),
        (
            "def run(p):\n    match p:\n        case {\"r\": r}:\n            return iii.call(r)\nr = {\"function_id\": \"db::a\"}",
            "?",
        ),
        // A name of the function with no value yet, and one with a value.
        (
            "r = {\"function_id\": \"db::a\"}\ndef run(p):\n    r: dict\n    return iii.call(r)",
            "?",
        ),
        (
            "r = {\"function_id\": \"db::a\"}\ndef run(p):\n    r: dict\n    r = {\"function_id\": \"db::b\"}\n    return iii.call(r)",
            "db::b",
        ),
        // A class body reads the name of the module.
        (
            "r = {\"function_id\": \"db::a\"}\ndef run(p):\n    class Made:\n        r: dict\n        made = iii.call(r)\n    return Made.made",
            "db::a",
        ),
        ("def run(p):\n    return iii.call({**p})", "?"),
        ("def run(p):\n    return iii.call(CallRequest(**p))", "?"),
        ("def run(p):\n    return iii.call({p.key: \"db::a\"})", "?"),
        (
            "def run(p):\n    return iii.call({\"function\\x5fid\": \"db::a\"})",
            "?",
        ),
        (
            "def run(p):\n    return iii.call({\"function_id\": \"db::write\", **p})",
            "? db::write",
        ),
        ("def run(p):\n    return iii.call(p.request)", "?"),
        ("def run(p):\n    return iii.call(request(p))", "?"),
        ("def run(*p):\n    return iii.call(*p)", "?"),
        ("def run(p):\n    return iii.call(**p)", "?"),
    ]);
}

#[test]
fn python_follows_a_wrapper_to_the_ids_of_its_callers() {
    python(&[
        (
            "class Client:\n    def call(self, id, payload):\n        return iii.call({\"function_id\": id, \"payload\": payload})\nclient = Client()\ndef run(p):\n    return client.call(\"db::write\", p)",
            "db::write",
        ),
        (
            "class Client:\n    def __init__(self):\n        self.send = lambda id, payload: iii.call({\"function_id\": id, \"payload\": payload})\nclient = Client()\ndef run(p):\n    return client.send(\"db::write\", p)",
            "db::write",
        ),
        (
            "class Client:\n    async def send(self, request):\n        return await self.iii.call_async(request)\nclient = Client()\nasync def run(p):\n    r = {\"function_id\": \"db::write\"}\n    return await client.send(r)",
            "db::write",
        ),
        (
            "def send(request):\n    return iii.call({**request, \"timeout_ms\": 5})\ndef run(p):\n    return send(request={\"function_id\": \"db::write\"})",
            "db::write",
        ),
        (
            "def send(id):\n    return iii.call({\"function_id\": id})\ndef other():\n    id = \"db::other\"\n    return id\ndef run(p):\n    return send(\"db::write\")",
            "db::write",
        ),
        // With types.
        (
            "async def send(id: str, payload: dict | None = None) -> dict:\n    return await iii.call_async({\"function_id\": id, \"payload\": payload})\nasync def run(p: dict) -> dict:\n    return await send(\"db::write\", p)",
            "db::write",
        ),
        (
            "call = iii.call\ndef run(p):\n    return call({\"function_id\": \"db::write\"})",
            "db::write",
        ),
    ]);
}

#[test]
fn python_does_not_guess_the_ids_of_a_wrapper() {
    python(&[
        (
            "def send(request):\n    return iii.call(request)\ndef run(p):\n    return send(p.request)",
            "?",
        ),
        (
            "def send(id):\n    return iii.call({\"function_id\": id})\ndef run(p):\n    return send(p.id)",
            "?",
        ),
        (
            "def send(id):\n    id = \"db::\" + id\n    return iii.call({\"function_id\": id})\ndef run(p):\n    return send(\"write\")",
            "?",
        ),
        (
            "def send(request):\n    request[\"function_id\"] = \"db::b\"\n    return iii.call(request)\ndef run(p):\n    return send({\"function_id\": \"db::a\"})",
            "?",
        ),
        (
            "def send(request):\n    return iii.call(request)\ndef run(p):\n    return list(map(send, p))",
            "?",
        ),
        (
            "def run(p):\n    id = p.id\n    return iii.call({\"function_id\": id})\ndef other():\n    id = \"db::other\"\n    return id",
            "?",
        ),
        ("call = iii.call\ndef run(p):\n    return call(p)", "?"),
    ]);
}

#[test]
fn python_call_of_a_module_is_no_call_of_the_client() {
    python(&[
        (
            "import subprocess\ndef run(p):\n    subprocess.call(p)\n    return subprocess.call([\"ls\"])",
            "",
        ),
        (
            "def run(p):\n    return iii.call(CallRequest(observer=p.observer))",
            "",
        ),
        (
            "def run(p):\n    import subprocess as sh\n    from unittest import mock as iii\n    iii.call(p)\n    return sh.call(p)",
            "",
        ),
        // The code of `bump.call` is in the file: it can change the request.
        (
            "class Bump:\n    def call(self, r):\n        r[\"function_id\"] = \"x::y\"\nbump = Bump()\ndef run(p):\n    request = {\"function_id\": \"db::write\"}\n    bump.call(request)\n    return iii.call(request)",
            "?",
        ),
        (
            "class Bump:\n    def call(self, r):\n        r.done = True\n    def go(self, r):\n        self.call(r.request)\ndef run(p):\n    return Bump().go(p)",
            "",
        ),
        // The file can give the method another value.
        (
            "class Client:\n    def call(self, r):\n        return r\nclient = Client()\nclient.call = iii.call\ndef run(p):\n    return client.call(p.request)",
            "?",
        ),
        (
            "class Client:\n    def __init__(self):\n        self.call, self.done = iii.call, False\n    def call(self, r):\n        return r\nclient = Client()\ndef run(p):\n    return client.call(p.request)",
            "?",
        ),
        (
            "class Client:\n    def call(self, r):\n        return r\nclient = Client()\nsetattr(client, \"call\", iii.call)\ndef run(p):\n    return client.call(p.request)",
            "?",
        ),
        (
            "class Client:\n    @property\n    def call(self):\n        return iii.call\nclient = Client()\ndef run(p):\n    return client.call(p.request)",
            "?",
        ),
        (
            "class Client:\n    def call(self, r):\n        return self.socket.send(r)\n    def save(self):\n        return self.call({\"function_id\": \"db::write\"})\ndef run(p):\n    return Client().save()",
            "db::write",
        ),
        (
            "def save(id: str):\n    return client.call(id)\ndef run(p):\n    return save(\"db::write\")",
            "",
        ),
    ]);
}

/// The client can be a module that is not `iii`. Only the `call` of a module of Python
/// is another function.
#[test]
fn python_client_can_be_a_module() {
    python(&[
        (
            "import iii_client as iii\ndef run(p):\n    return iii.call({\"function_id\": \"db::a\"})",
            "db::a",
        ),
        (
            "import app.client\ndef run(p):\n    return app.client.call({\"function_id\": \"db::a\"})",
            "db::a",
        ),
        (
            "import iii_client as iii\ndef run(p):\n    return iii.call(p.request)",
            "?",
        ),
        (
            "from subprocess import call\ndef run(p):\n    return call(p.command)",
            "",
        ),
        // A module `mock` can have a client: only `unittest.mock` is surely another one.
        (
            "from mock import client\ndef run(p):\n    return client.call({\"function_id\": \"db::a\"})",
            "db::a",
        ),
        (
            "import mock\ndef run(p):\n    return mock.call(p.name)",
            "?",
        ),
        // The class around has its own `call`.
        (
            "class Tool:\n    def call(self, name):\n        return name\n\
             \u{20}   def go(self, p):\n        return self.call(p.name)\n\
             tool = Tool()\ndef run(p):\n    return tool.go(p)",
            "",
        ),
        (
            "class Tool(Client):\n    def go(self, p):\n        return self.call(p.name)\n\
             tool = Tool()\ndef run(p):\n    return tool.go(p)",
            "?",
        ),
        (
            "from unittest import mock\ndef run(p):\n    return mock.call(p.name)",
            "",
        ),
        // The import of another function has no part in it: the nearest one counts.
        (
            "from app import client\ndef files():\n    import subprocess as client\n    return client.call([\"ls\"])\ndef run(p):\n    files()\n    return client.call({\"function_id\": \"db::write\"})",
            "db::write",
        ),
        (
            "from app import client\ndef files():\n    import subprocess as client\ndef run(p):\n    return client.call(p.request)",
            "?",
        ),
        (
            "from app import client\ndef run(p):\n    import subprocess as client\n    return client.call(p.command)",
            "",
        ),
        (
            "try:\n    from app import client\nexcept ImportError:\n    import subprocess as client\ndef run(p):\n    return client.call(p.request)",
            "?",
        ),
        // The parameter is not the module.
        (
            "import subprocess\ndef run(subprocess):\n    return subprocess.call(subprocess.r)",
            "?",
        ),
    ]);
}

/// `ref.current = () => ..` is a member: a variable `current` is another thing.
#[test]
fn javascript_function_of_a_member_is_no_variable() {
    javascript(&[
        (
            "const ref = {}\nref.current = (r) => iii.call(r)\nref.current({ function_id: 'db::page' })\n\
             async function run(p) { const current = p.read; return current(p) }",
            "",
        ),
        (
            "const db = {}\ndb.send = (r) => iii.call(r)\n\
             async function run(p) { return db.send({ function_id: 'db::write' }) }",
            "db::write",
        ),
        // The code can take the function from the object.
        (
            "const db = {}\ndb.send = (r) => iii.call(r)\n\
             async function run(p) { const { send } = db; await db.send({ function_id: 'db::a' }); return send({ function_id: 'db::b' }) }",
            "db::a db::b",
        ),
        (
            "const db = {}\ndb.send = (r) => iii.call(r)\n\
             async function run(p) { const { send: s } = db; await db.send({ function_id: 'db::a' }); return s({ function_id: 'db::b' }) }",
            "db::a db::b",
        ),
        (
            "const db = {}\ndb.send = (r) => iii.call(r)\n\
             async function run(p) { const s = db.send.bind(db); await db.send({ function_id: 'db::a' }); return s({ function_id: 'db::b' }) }",
            "db::a db::b",
        ),
    ]);
}

/// An imported name is the constant of the file of its import, also when another file
/// has a constant with the same name.
#[test]
fn an_imported_id_is_the_one_of_its_file() {
    // The file with the function | its import | the file of the ids | its text | the file with
    // another `SAVE` | what `w::run` calls.
    let cases = [
        "src/run.js | import { SAVE } from './ids.js' | src/ids.js | export const SAVE = 'db::a' | src/z.js | db::a",
        "src/run.ts | import { SAVE } from './ids.js' | src/ids.ts | export const SAVE = 'db::a' | src/z.ts | db::a",
        "src/run.ts | import { SAVE } from '../ids' | ids/index.ts | export const SAVE = 'db::a' | src/ids.ts | db::a",
        "src/run.ts | import { SAVE } from '@/lib/ids' | src/lib/ids.ts | export const SAVE = 'db::a' | src/ids.ts | db::a",
        "run.ts | import { A as SAVE } from './ids' | ids.ts | export const A = 'db::a' | z.ts | db::a",
        "run.js | const { SAVE } = require('./ids') | ids.js | const SAVE = 'db::a' | z.js | db::a",
        "run.js | const { A: SAVE } = require('./ids') | ids.js | const A = 'db::a' | z.js | db::a",
        "run.py | from ids import SAVE | ids.py | SAVE = 'db::a' | z.py | db::a",
        "run.py | from ids import * | ids.py | SAVE = 'db::a' | z.py | db::a",
        "app/run.py | from .ids import SAVE | app/ids.py | SAVE = 'db::a' | ids.py | db::a",
        "app/run.py | from ..ids import SAVE | ids/__init__.py | SAVE = 'db::a' | app/ids.py | db::a",
        "app/run.py | from app.ids import A as SAVE | app/ids.py | A = 'db::a' | z.py | db::a",
        "app/run.py | try:\n    from .ids import SAVE\nexcept ImportError:\n    from ids import SAVE | app/ids.py | SAVE = 'db::a' | z.py | db::a",
        // The file gives the name of another file, or another name.
        "run.ts | import { SAVE } from './all' | all.ts | export * from './z' | z.ts | db::other",
        "run.js | import { SAVE } from './all' | all.js | export { SAVE } from './z' | z.js | db::other",
        "run.js | import { B as SAVE } from './all' | all.js | export { SAVE as B } from './z' | z.js | db::other",
        "run.js | import { SAVE } from './all' | all.js | const A = 'db::a'; export { A as SAVE } | z.js | db::a",
        "run.js | import SAVE from './all' | all.js | const A = 'db::a'; export default A | z.js | db::a",
        "run.py | from ids import SAVE | ids.py | from z import SAVE | z.py | db::other",
        // What the file exports, and not its private name.
        "run.js | import { SAVE } from './all' | all.js | const SAVE = 'db::x'; const A = 'db::a'; export { A as SAVE } | z.js | db::a",
        "run.js | import { SAVE } from './all' | all.js | const SAVE = 'db::x'; export { SAVE } from './z' | z.js | db::other",
        "run.js | import { SAVE } from './all' | all.js | const SAVE = 'db::x'; export * from './z' | z.js | db::other",
        "run.js | import { SAVE } from './all' | all.js | export const SAVE = 'db::a'; export * from './z' | z.js | db::a",
        "run.js | import { SAVE } from './all' | all.js | const SAVE = 'db::a'; export { SAVE }; export * from './z' | z.js | db::a",
        "run.js | import { SAVE } from './all' | all.js | export let SAVE; SAVE = 'db::a'; export * from './z' | z.js | ?",
        "run.js | import { SAVE } from './all' | all.js | export const { SAVE } = all; export * from './z' | z.js | ?",
        "run.js | const { SAVE } = require('./all') | all.js | const SAVE = 'db::x'; const A = 'db::a'; module.exports = { SAVE: A } | z.js | db::a",
        "run.js | const { SAVE } = require('./all') | all.js | const { SAVE } = require('./z'); module.exports = { SAVE } | z.js | db::other",
        "run.js | const { SAVE } = require('./all') | all.js | exports.SAVE = exports.B = void 0; const SAVE = 'db::a'; exports.SAVE = SAVE | z.js | db::a",
        "run.js | const { SAVE } = require('./all') | all.js | const { SAVE } = require('./z'); module.exports = { SAVE: process.env.ID || SAVE } | z.js | ?",
        "run.js | const { SAVE } = require('./all') | all.js | const { SAVE } = require('./z'); module.exports = { SAVE: 'db::a', OLD: SAVE } | z.js | ?",
        "run.js | const { SAVE } = require('./all') | all.js | const SAVE = 'db::x'; module.exports = { SAVE: 'db::a' } | z.js | ?",
        "run.js | const { SAVE } = require('./all') | all.js | const SAVE = 'db::a', OLD = 'db::x'; module.exports = { SAVE }; if (old) module.exports.SAVE = OLD | z.js | ?",
        "run.js | import { SAVE } from './all' | all.js | import { SAVE } from './z'; export * from 'kit' | z.js | ?",
        "run.py | from ids import SAVE | ids.py | from z import *\nfrom kit import * | z.py | ?",
        "run.py | from ids import SAVE | ids.py | from z import SAVE\nfrom kit import * | z.py | ?",
        // The scan does not know the value.
        "run.ts | import { SAVE } from './ids' | ids.ts | export const SAVE = make('a') | z.ts | ?",
        "run.ts | import { SAVE } from './ids' | ids.ts | export let SAVE = 'db::a'; SAVE = make('a') | z.ts | ?",
        "run.ts | import SAVE from './ids' | ids.ts | export default 'db::a' | z.ts | ?",
        "run.ts | import { SAVE } from './all' | all.ts | export * from './all' | z.ts | ?",
        "run.ts | import { SAVE } from './all' | all.ts | export * from 'acme' | z.ts | ?",
        "run.py | from ids import SAVE | ids.py | SAVE = make('a') | z.py | ?",
        // It does not know the file.
        "run.ts | import { SAVE } from 'ids' | ids.ts | export const SAVE = 'db::a' | z.ts | ?",
        "run.ts | import { SAVE } from '@acme/ids' | ids.ts | export const SAVE = 'db::a' | z.ts | ?",
        "run.ts | import { SAVE } from '@/ids' | a/ids.ts | export const SAVE = 'db::a' | b/ids.ts | ?",
        "run.py | from acme.ids import SAVE | ids.py | SAVE = 'db::a' | z.py | ?",
        "run.py | try:\n    from acme import SAVE\nexcept ImportError:\n    from ids import SAVE | ids.py | SAVE = 'db::a' | z.py | ?",
    ];
    let mut wrong = Vec::new();
    for case in cases {
        let parts: Vec<&str> = case.split(" | ").collect();
        let [run, import, ids, text, other, expected] = parts[..] else {
            panic!("not six parts: {case}");
        };
        let (code, other_text) = if run.ends_with(".py") {
            (
                "def run(p):\n    return iii.call({'function_id': SAVE})\n\
                 iii.register_function('w::run', run)\n",
                "SAVE = 'db::other'\n",
            )
        } else {
            (
                "async function run(p) { return iii.call({ function_id: SAVE }) }\n\
                 iii.registerFunction('w::run', run)\n",
                "export const SAVE = 'db::other'\n",
            )
        };
        let code = format!("{import}\n{code}");
        let found = called(&[(run, &code), (ids, text), (other, other_text)]);
        if found != expected {
            wrong.push(format!("`{found}`: {case}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The id of a registration that a file takes through `export *` is not lost.
#[test]
fn an_exported_id_registers_its_function() {
    let run = "import { RUN } from './all.js'\n\
               iii.registerFunction(RUN, async (p) => iii.call({ function_id: 'db::a' }))\n";
    let files = [
        ("index.js", run),
        ("all.js", "export * from './ids.js'\n"),
        ("ids.js", "export const RUN = 'w::run'\n"),
    ];
    assert_eq!(called(&files), "db::a");
}

/// The function of `store.save = ..` is in another file, or in the same one under each name
/// that the code gives it. Each row: the file `store` | the file with `w::run`.
#[test]
fn javascript_follows_the_function_of_a_member() {
    const CALL: &str = "(x) => iii.call({ function_id: 'db::a' })";
    let files = [
        // CommonJS
        "exports.save = CALL | const { save } = require('./store'); RUN save(x)",
        "exports.save = CALL | const { save: s } = require('./store'); RUN s(x)",
        "exports.save = CALL | const save = require('./store').save; RUN save(x)",
        "exports.save = CALL | const store = require('./store'); RUN store.save(x)",
        "module.exports.save = CALL | const { save } = require('./store'); RUN save(x)",
        "module.exports = CALL | const s = require('./store'); RUN s(x)",
        "const save = CALL; module.exports = { put: save } | const { put } = require('./store'); RUN put(x)",
        "const save = CALL; exports.put = save | const store = require('./store'); RUN store.put(x)",
        "exports.save = CALL | const { save } = require('./store'); RUN x.all.map(save)",
        "exports.save = CALL | const { save } = require('./store'); iii.registerFunction('w::run', save)",
        // ESM
        "exports.save = CALL | import { save } from './store.js'; RUN save(x)",
        "exports.save = CALL | import store from './store.js'; RUN store.save(x)",
        "exports.save = CALL | const { save } = await import('./store.js'); RUN save(x)",
        "exports.save = CALL | const s = await import('./store.js').then((m) => m.save); RUN s(x)",
        "export const save = CALL | import { save as s } from './store.js'; RUN s(x)",
        "const save = CALL; export { save as put } | import { put } from './store.js'; RUN put(x)",
        "const save = CALL; export default save | import s from './store.js'; RUN s(x)",
        "export default CALL | import s from './store.js'; RUN s(x)",
        "const client = {}; client.save = CALL; export const save = client.save | import { save } from './store.js'; RUN save(x)",
        "const client = {}; client.save = CALL; export const { save } = client | import { save } from './store.js'; RUN save(x)",
    ];
    // The function is `client.save` in the file.
    let texts = [
        "let save; RUN (save = client.save, save(x))",
        "let save; save = client.save; RUN save(x)",
        "let s; ({ save: s } = client); RUN s(x)",
        "const save = client.save || noop; RUN save(x)",
        "const s = client.save ?? noop; RUN s(x)",
        "const s = x ? client.save : noop; RUN s(x)",
        "let s; s ??= client.save; RUN s(x)",
        "const { save } = client; RUN x.all.map(save)",
        "const s = client.save; RUN x.all.map(s)",
        "const { save } = client; RUN save.call(client, x)",
        "const { save } = client; RUN save['call'](client, x)",
        "const s = client.save.bind(client); RUN s(x)",
        "const s = debounce(client.save); RUN s(x)",
        "const { [key]: save } = client; RUN save(x)",
        "const { s = client.save } = options; RUN s(x)",
        "const save = client.save; const s = save; RUN s(x)",
        "const make = () => CALL; const s = make(); RUN s(x)",
        "function set(s) { iii.registerFunction('w::run', (x) => s(x)) } set(client.save); RUN client.save(x)",
        "function set(s = client.save) { iii.registerFunction('w::run', (x) => s(x)) }",
        "const store = { put: client.save }; RUN store.put(x)",
        "const store = {}; store.put = client.save; RUN store.put(x)",
        "class Store { put = client.save }; const store = new Store(); RUN store.put(x)",
        "const s = (() => client.save)(); RUN s(x)",
        "const a = b(client.save); const b = a(b); RUN a(x)",
        // It is only data.
        "client.current = CALL; RUN locks.get(x).then((current) => current.result)",
    ];
    let run = |code: &str| {
        let code = code
            .replace("CALL", CALL)
            .replace("RUN ", "iii.registerFunction('w::run', async (x) => ");
        let open = code.matches('(').count() - code.matches(')').count();
        format!("{code}{}\n", ")".repeat(open))
    };
    let mut wrong = Vec::new();
    let mut check = |files: &[(&str, &str)], case: &str| {
        let found = called(files);
        let expected = if case.contains("current") {
            ""
        } else {
            "db::a"
        };
        if found != expected {
            wrong.push(format!("`{found}`: {case}"));
        }
    };
    for case in files {
        let (store, code) = case.split_once(" | ").expect("two files");
        let (store, code) = (run(store), run(code));
        check(&[("store.js", &store), ("index.js", &code)], case);
    }
    for case in texts {
        let code = run(&format!("const client = {{}}; client.save = CALL; {case}"));
        check(&[("index.js", &code)], case);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn typescript_follows_the_function_of_a_member() {
    let cases = [
        "async function run(x) { return save!(x) }",
        "async function run(x) { return (save as any)(x) }",
        "async function run(x) { return (save satisfies Save)(x) }",
        "async function run(x) { return save<Row>(x) }",
        "async function run(x) { return x.all.map(save!) }",
        "async function run(x) { return each(x) }\n\
         const each = (x: Row, f: Save = save) => f(x)",
    ];
    let cases = cases.map(|run| {
        format!(
            "const client: any = {{}}\n\
             client.save = (x: Row) => iii.call({{ function_id: 'db::a' }})\n\
             const {{ save }} = client\n{run}"
        )
    });
    typescript(&cases.each_ref().map(|case| (case.as_str(), "db::a")));
}

#[test]
fn python_follows_the_function_of_a_member() {
    let cases = [
        "save = client.save\ndef run(x):\n    return save(x)",
        "s = client.save\ndef run(x):\n    return s(x)",
        "s = client.save or noop\ndef run(x):\n    return s(x)",
        "s = client.save if DB else noop\ndef run(x):\n    return s(x)",
        "s = getattr(client, 'save')\ndef run(x):\n    return s(x)",
        "s = partial(client.save, 1)\ndef run(x):\n    return s(x)",
        "s = client.save\ndef run(x):\n    return list(map(s, x))",
        "s = None\ndef start():\n    global s\n    s = client.save\ndef run(x):\n    return s(x)",
        "class Store:\n    def __init__(self):\n        self.put = client.save\n\
         store = Store()\ndef run(x):\n    return store.put(x)",
        "store = Store(put=client.save)\ndef run(x):\n    return store.put(x)",
        "store = {'put': client.save}\ndef run(x):\n    return store['put'](x)",
        "def run(x, s=client.save):\n    return each(lambda: s(x))",
    ];
    let cases = cases.map(|run| {
        format!(
            "class Client: pass\nclient = Client()\n\
             client.save = lambda x: iii.call({{'function_id': 'db::a'}})\n{run}"
        )
    });
    python(&cases.each_ref().map(|case| (case.as_str(), "db::a")));

    let store = "client.save = lambda x: iii.call({'function_id': 'db::a'})\nput = client.save\n";
    let run = "from store import put as s\ndef run(x):\n    return s(x)\n\
               iii.register_function('w::run', run)\n";
    assert_eq!(called(&[("store.py", store), ("main.py", run)]), "db::a");
}

/// A wrapper whose callers give the request, and that the code also keeps as a value.
#[test]
fn a_wrapper_kept_as_a_value_is_an_unknown_call() {
    let wrappers = [
        "const send = (request) => iii.call(request)\n\
         iii.registerFunction('w::b', () => send({ function_id: 'db::b' }))\n",
        "const send = (id) => iii.call({ function_id: id })\n\
         iii.registerFunction('w::b', () => send('db::b'))\n",
        "const client = {}\nclient.send = (request) => iii.call(request)\n\
         const { send } = client\n\
         iii.registerFunction('w::b', () => client.send({ function_id: 'db::b' }))\n",
    ];
    let cases = [
        ("async function run(x) { return x.all.map(send) }", "?"),
        ("async function run(x) { return load(x).then(send) }", "?"),
        ("async function run(x) { return send }", "?"),
        ("async function run(x) { return serve({ send }) }", "?"),
        (
            "const s = send\nasync function run(x) { return s.bind(null, x) }",
            "?",
        ),
        ("const run = send", "?"),
        // The scan follows these, or they are no call.
        ("async function run(x) { return x === send }", ""),
        ("async function run(x) { const s = send; return x }", ""),
    ];
    for wrapper in wrappers {
        let cases = cases.map(|(run, expected)| (format!("{wrapper}{run}"), expected));
        javascript(
            &cases
                .each_ref()
                .map(|(code, expected)| (code.as_str(), *expected)),
        );
    }

    let wrapper = "def send(request):\n    return iii.call(request)\n\
                   def other(x):\n    return send({'function_id': 'db::b'})\n";
    let cases = [
        ("def run(x):\n    return list(map(send, x))", "?"),
        ("def run(x):\n    return serve(send=send)", "?"),
        ("run = send", "?"),
        ("def run(x):\n    return x == send", ""),
    ]
    .map(|(run, expected)| (format!("{wrapper}{run}"), expected));
    python(
        &cases
            .each_ref()
            .map(|(code, expected)| (code.as_str(), *expected)),
    );
}

/// A class or an object with its own method `call`: the call is one of the client, unless the
/// method only reads its request, and gives it to the client or to other code.
#[test]
fn an_own_method_of_the_file_hides_no_call() {
    let run = "async function run(x) { const r = { function_id: 'db::a' }; return client.call(r) }";
    let own = |body: &str| format!("const client = {{ call(r) {{ {body} }} }}\n");
    let class = "class Client { constructor() { this.send = iii.call } call(r) { return this.send(r) } }\n\
                 const client = new Client()\n";
    let cases = [
        // The value of the member is a name: the scan does not follow the function.
        (
            "function other(q) { return iii.call(q) }\nconst client = { call: other }\n"
                .to_string(),
            run,
            "db::a",
        ),
        (
            "function call(q) { return iii.call(q) }\nconst client = { call }\n".to_string(),
            run,
            "db::a",
        ),
        // All the arguments go on.
        (
            "const client = { call(...all) { return iii.call(...all) } }\n".to_string(),
            run,
            "?",
        ),
        (own("return iii.call.apply(iii, arguments)"), run, "?"),
        // A method that calls with a field of the class.
        (class.to_string(), run, "db::a"),
        (
            class.replace("iii.call }", "iii.call.bind(iii) }"),
            run,
            "db::a",
        ),
        // The request is an expression with some objects.
        (
            own("socket.send(r)"),
            "async function run(x) { return client.call(x ? { function_id: 'db::a' } : { function_id: 'db::b' }) }",
            "db::a db::b",
        ),
        (
            own("socket.send(r)"),
            "async function run(x) { return client.call(Object.freeze({ function_id: 'db::a' })) }",
            "db::a",
        ),
        // Two calls with one request.
        (
            own("return iii.call(r)"),
            "async function run(x) { const r = { function_id: 'db::a' }; try { return await client.call(r) } catch { return client.call(r) } }",
            "db::a",
        ),
        // The method changes the request.
        (own("r.function_id = 'db::b'; return iii.call(r)"), run, "?"),
        // It calls itself.
        (
            own("try { return iii.call(r) } catch { return client.call(r) }"),
            run,
            "?",
        ),
    ];
    let cases = cases.map(|(client, run, expected)| (client + run, expected));
    let cases: Vec<_> = cases
        .iter()
        .map(|(code, expected)| (code.as_str(), *expected))
        .collect();
    javascript(&cases);

    // Another file gives the method its value.
    let client = "export const client = { call(r) { return r } }\nexport const go = (x) => client.call(x.r)\n";
    let index = "import { go } from './client.js'\niii.registerFunction('w::run', (x) => go(x))\n";
    for write in ["client.call = iii.call", "Object.assign(client, iii)"] {
        let start = format!("import {{ client }} from './client.js'\n{write}\n");
        let files = [
            ("client.js", client),
            ("index.js", index),
            ("start.js", start.as_str()),
        ];
        assert_eq!(called(&files), "?", "{write}");
    }
}

#[test]
fn python_own_method_of_the_file_hides_no_call() {
    let run = "def run(x):\n    r = {'function_id': 'db::a'}\n    return client.call(r)";
    let own = |method: &str| format!("class Client:\n    {method}\nclient = Client()\n");
    let twice = "def run(x):\n    r = {'function_id': 'db::a'}\n    try:\n        return client.call(r)\n    \
                 except Exception:\n        return client.call(r)";
    let cases = [
        // All the arguments go on.
        (
            own("def call(self, *args, **kwargs): return iii.call(*args, **kwargs)"),
            run,
            "?",
        ),
        (
            "def send(*args): return iii.call(*args)\n".to_string(),
            "def run(x):\n    return send({'function_id': 'db::a'})",
            "?",
        ),
        // A method that calls with a field of the class.
        (
            own(
                "def __init__(self): self.send = iii.call\n    def call(self, r): return self.send(r)",
            ),
            run,
            "db::a",
        ),
        // The request is an expression with some objects.
        (
            own("def call(self, r): return socket.send(r)"),
            "def run(x):\n    return client.call({'function_id': 'db::a'} if x else {'function_id': 'db::b'})",
            "db::a db::b",
        ),
        // Two calls with one request.
        (own("def call(self, r): return iii.call(r)"), twice, "db::a"),
        // The method changes the request.
        (
            own("def call(self, r): return iii.call(r.update(x))"),
            run,
            "?",
        ),
    ];
    let cases = cases.map(|(client, run, expected)| (client + run, expected));
    let cases: Vec<_> = cases
        .iter()
        .map(|(code, expected)| (code.as_str(), *expected))
        .collect();
    python(&cases);

    // Another file gives the method its value.
    let client = "class Client:\n    def call(self, r): return r\nclient = Client()\n\
                  def go(x): return client.call(x.r)\n";
    let main =
        "from client import go\ndef run(x): return go(x)\niii.register_function('w::run', run)\n";
    let start = "from client import client\nclient.call = iii.call\n";
    assert_eq!(
        called(&[
            ("client.py", client),
            ("main.py", main),
            ("start.py", start)
        ]),
        "?"
    );
}

/// Each form of the method of the client that the scan can read.
#[test]
fn the_method_of_the_client_has_many_forms() {
    javascript(&[
        (
            "async function run(x) { return (iii.call)({ function_id: 'db::a' }) }",
            "db::a",
        ),
        (
            "async function run(x) { return (iii.call || f)({ function_id: 'db::a' }) }",
            "db::a",
        ),
        (
            "async function run(x) { return iii.call.call(iii, { function_id: 'db::a' }) }",
            "db::a",
        ),
        (
            "async function run(x) { return iii.call.call(iii, x) }",
            "?",
        ),
        (
            "async function run(x) { return iii.call.apply(iii, [{ function_id: 'db::a' }]) }",
            "db::a",
        ),
        (
            "async function run(x) { return iii.call.apply(iii, x) }",
            "?",
        ),
        (
            "const send = iii.call || f\nasync function run(x) { return send({ function_id: 'db::a' }) }",
            "db::a",
        ),
        (
            "let send\nsend = iii.call\nasync function run(x) { return send({ function_id: 'db::a' }) }",
            "db::a",
        ),
        (
            "let send\n({ call: send } = iii)\nasync function run(x) { return send({ function_id: 'db::a' }) }",
            "db::a",
        ),
    ]);
    typescript(&[
        (
            "async function run(x) { return iii.call!({ function_id: 'db::a' }) }",
            "db::a",
        ),
        (
            "async function run(x) { return (iii.call as any)({ function_id: 'db::a' }) }",
            "db::a",
        ),
    ]);
    python(&[
        (
            "def run(x):\n    return getattr(iii, 'call')({'function_id': 'db::a'})",
            "db::a",
        ),
        (
            "send = getattr(iii, 'call')\ndef run(x):\n    return send({'function_id': 'db::a'})",
            "db::a",
        ),
    ]);
}

/// Two calls on one line are two calls, and one that the scan finds in two ways is one.
#[test]
fn each_call_of_a_line_is_one_entry() {
    let calls = |file: &str, code: &str| {
        let folder = tempfile::tempdir().expect("a temp folder");
        fs::write(folder.path().join(file), code).expect("write the file");
        let found = scan(folder.path(), None).expect("the scan reads the worker");
        found.calls.len()
    };
    let twice = "iii.call({ function_id: 'db::a' }); iii.call({ function_id: 'db::a' })\n";
    assert_eq!(calls("index.js", twice), 2);
    let twice = "iii.call({'function_id': 'db::a'}); iii.call({'function_id': 'db::a'})\n";
    assert_eq!(calls("main.py", twice), 2);
    let wrapper = "const db = { call: (r) => iii.call(r) }\ndb.call({ function_id: 'db::a' })\n";
    assert_eq!(calls("index.js", wrapper), 1);
}

/// The scan reads each file a fixed number of times. One time for each call takes minutes here.
#[test]
fn many_calls_in_a_file_take_a_short_time() {
    let lines = |line: &dyn Fn(usize) -> String| (0..2_000).map(line).collect::<String>();
    let script = |body: String| {
        format!("async function run(p) {{\n{body}}}\niii.registerFunction('w::run', run)\n")
    };
    let module =
        |body: String| format!("def run(p):\n{body}\niii.register_function('w::run', run)\n");
    let files = [
        (
            "a.js",
            script(lines(&|_| "  iii.call({ function_id: 'db::a' })\n".into())),
        ),
        (
            "a.js",
            script(lines(&|i| {
                format!("  const r{i} = {{ function_id: 'db::a' }}\n  iii.call(r{i})\n")
            })),
        ),
        (
            "a.py",
            module(lines(&|_| {
                "    iii.call({'function_id': 'db::a'})\n".into()
            })),
        ),
        (
            "a.py",
            module(lines(&|i| {
                format!("    r{i} = {{'function_id': 'db::a'}}\n    iii.call(r{i})\n")
            })),
        ),
    ];
    let parts = format!("  iii.call({})\n", vec!["p"; 1_500].join(" || "));
    let writes = lines(&|_| "  x = x || y; y = y || x; iii.call(x)\n".into());
    let files = files.map(|(file, text)| (file, text, "db::a")).into_iter();
    let unread = [
        ("a.js", script(parts), "?"),
        ("a.js", script(format!("  let x, y\n{writes}")), "?"),
    ];
    for (file, text, expected) in files.chain(unread) {
        let start = Instant::now();
        assert_eq!(called(&[(file, &text)]), expected);
        let time = start.elapsed();
        assert!(time < Duration::from_secs(30), "{file}: {time:?}");
    }
}

/// Large and deep code, as the one of a built file: the time grows with the size, and not
/// with its square. The first scan that followed all the names needed minutes here.
#[test]
fn large_and_deep_code_takes_a_short_time() {
    let script = |code: &str| format!("{code}\niii.registerFunction('w::run', run)\n");
    let deep = |of: &dyn Fn(usize) -> (String, &'static str), inner: &str, count: usize| {
        let (start, end): (Vec<_>, Vec<_>) = (0..count).map(of).unzip();
        format!("{}{inner}{}", start.concat(), end.concat())
    };
    let arrows = deep(
        &|i| (format!("((a{i}) => "), ")(p)"),
        "iii.call({ function_id: 'db::a' })",
        400,
    );
    let either = deep(&|i| (format!("(p.a{i} || "), ")"), "p", 1_000);
    let py_either = deep(&|i| (format!("(p.a{i} or "), ")"), "p", 180);
    // The names of a built file: each one is short, and many functions share it.
    let names = |i: usize| {
        let (a, b, c) = (i % 60, (i * 7 + 1) % 60, (i * 13 + 5) % 60);
        format!(
            "var m{i} = (() => {{ var n{a} = (e, t) => {{ let r = n{b}(e); return t.k{c}(r, n{c}), {{ k{a}: n{b}, k{b}: r }} }}; \
             n{b} = n{a} || n{c}; return class {{ k{a}(e) {{ return this.k{b}(n{a}(e, this)) }} }} }})();\n"
        )
    };
    let built = (0..2_000).map(names).collect::<String>();
    let files = [
        (
            "a.js",
            script(&format!("const run = (p) => {arrows}")),
            "db::a",
        ),
        (
            "a.js",
            script(&format!("function run(p) {{ return iii.call({either}) }}")),
            "?",
        ),
        (
            "a.py",
            format!(
                "def run(p):\n    return iii.call({py_either})\niii.register_function('w::run', run)\n"
            ),
            "?",
        ),
        (
            "a.js",
            script(&format!(
                "{built}const run = () => iii.call({{ function_id: 'db::a' }})"
            )),
            "db::a",
        ),
    ];
    for (file, text, expected) in files {
        let start = Instant::now();
        assert_eq!(called(&[(file, &text)]), expected);
        let time = start.elapsed();
        let size = text.len();
        assert!(
            time < Duration::from_secs(60),
            "{file} of {size} bytes: {time:?}"
        );
    }
}

/// A Go function and a function of a page can have one name: a call in Go is
/// no caller of the page's wrapper, and does not run it.
#[test]
fn a_name_of_another_language_is_another_function() {
    let go = "package main\n\nfunc run(p any) any { return call(p) }\n\nfunc call(p any) any { return p }\n\n\
              func main() { client.RegisterFunction(\"w::run\", run) }\n";
    let page = "const page = { call: (request) => iii.call(request) }\npage.call({ function_id: 'db::page' })\n";
    assert_eq!(called(&[("main.go", go), ("page.js", page)]), "");
}

/// The default import of a package is not the default export of a file of the worker, and
/// `import { get as g }` of one is not its function `get`.
#[test]
fn a_function_of_a_package_is_no_function_of_the_worker() {
    let js = "export default async function wipe(p) { return iii.call({ function_id: 'db::a' }) }\n\
              export async function get(p) { return wipe(p) }\n";
    let cjs = "async function wipe(p) { return iii.call({ function_id: 'db::a' }) }\nmodule.exports = wipe\n";
    let py = "def get(p):\n    return iii.call({'function_id': 'db::a'})\n";
    let run = |import: &str, name: &str| {
        format!("{import}\niii.registerFunction('w::run', async (p) => {name}(p))\n")
    };
    let py_run = |import: &str, name: &str| {
        format!(
            "{import}\ndef run(p):\n    return {name}(p)\niii.register_function('w::run', run)\n"
        )
    };
    let registry = r#"{ "name": "w", "dependencies": {
        "dayjs": "^1.11.0", "lodash": "^4.17.0", "node-fetch": "^3.3.0" } }"#;
    let local = r#"{ "name": "w", "dependencies": { "dayjs": "file:./lib" } }"#;
    let paths = r#"{ "compilerOptions": { "paths": { "dayjs": ["./lib/clock.ts"] } } }"#;
    let dayjs = run("import dayjs from 'dayjs'", "dayjs");
    let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
        // With no setting in the worker, one above it can give the name to a file.
        (vec![("lib/a.ts", js), ("w.ts", &dayjs)], "db::a"),
        (
            vec![
                ("lib/a.ts", js),
                ("w.ts", &dayjs),
                ("package.json", registry),
            ],
            "",
        ),
        // A setting can give the name to a file of the worker.
        (
            vec![("lib/a.ts", js), ("w.ts", &dayjs), ("package.json", local)],
            "db::a",
        ),
        (
            vec![
                ("lib/clock.ts", js),
                ("w.ts", &dayjs),
                ("package.json", registry),
                ("tsconfig.json", paths),
            ],
            "db::a",
        ),
        (vec![("src/dayjs.ts", js), ("w.ts", &dayjs)], "db::a"),
        // The package is not in the manifest.
        (
            vec![
                ("lib/a.ts", js),
                ("w.ts", &dayjs),
                ("package.json", r#"{ "name": "w" }"#),
            ],
            "db::a",
        ),
    ];
    for (files, expected) in cases {
        assert_eq!(called(&files), expected, "{files:?}");
    }
    let imports = [
        (
            "a.ts",
            js,
            run("import { get as g } from 'lodash'", "g"),
            "",
        ),
        (
            "a.ts",
            js,
            run("import { get as g } from './a'", "g"),
            "db::a",
        ),
        ("a.js", cjs, run("const f = require('node-fetch')", "f"), ""),
        ("a.js", cjs, run("const f = require('./a')", "f"), "db::a"),
        ("a.py", py, py_run("from toolz import get as g", "g"), ""),
        ("a.py", py, py_run("from a import get as g", "g"), "db::a"),
        (
            "lib/a.py",
            py,
            py_run("from lib.a import get as g", "g"),
            "db::a",
        ),
    ];
    for (file, code, run, expected) in &imports {
        let index = format!("w.{}", file.rsplit('.').next().expect("a suffix"));
        let files = [(*file, *code), (&index, run), ("package.json", registry)];
        assert_eq!(called(&files), *expected, "{run}");
    }
    // The method of the client comes from a package too.
    let call = "import { call as send } from 'iii-sdk'\n\
                iii.registerFunction('w::run', async () => send({ function_id: 'db::a' }))\n";
    let py_call = "from iii import call as send\ndef run(p):\n    \
                   return send({'function_id': 'db::a'})\niii.register_function('w::run', run)\n";
    assert_eq!(called(&[("w.ts", call)]), "db::a");
    assert_eq!(called(&[("w.py", py_call)]), "db::a");
}

/// A class that extends the one of the call can have its own `call`, also in another file.
#[test]
fn the_method_of_a_subclass_can_change_the_request() {
    let base = "export class A {\n  call(r) { log(r.function_id) }\n\
                  go() { const r = { function_id: 'db::a' }; this.call(r); return iii.call(r) }\n}\n";
    let sub = "class B extends A { call(r) { r.function_id = 'db::b' } }\n\
               const b = new B()\niii.registerFunction('w::run', async () => b.go())\n";
    let import = format!("import {{ A }} from './base'\n{sub}");
    assert_eq!(called(&[("w.ts", &format!("{base}{sub}"))]), "?");
    assert_eq!(called(&[("base.ts", base), ("w.ts", &import)]), "?");
    let of_super = "class B extends A {\n  call(r) {}\n  \
                    go() { const r = { function_id: 'db::a' }; super.call(r); return iii.call(r) }\n}\n\
                    iii.registerFunction('w::run', async () => new B().go())\n";
    let changes = "export class A { call(r) { r.function_id = 'db::b' } }\n";
    let import = format!("import {{ A }} from './base'\n{of_super}");
    assert_eq!(
        called(&[("base.ts", changes), ("w.ts", &import)]),
        "? db::a"
    );
    let py = |object: &str| {
        format!(
            "class A:\n    def call(self, r): print(r)\n    def go(self):\n        \
             r = {{'function_id': 'db::a'}}\n        {object}.call(r)\n        return iii.call(r)\n\
             class B(A):\n    def call(self, r): r['function_id'] = 'db::b'\n\
             b = B()\ndef run(p):\n    return b.go()\niii.register_function('w::run', run)\n"
        )
    };
    assert_eq!(called(&[("w.py", &py("self"))]), "?");
    assert_eq!(called(&[("w.py", &py("super()"))]), "? db::a");
}

/// `copy(from, to)` gives each of its two parameters to `send(id)`: the scan follows the
/// callers of both, and finds that the code keeps `pull` and `push` as values.
#[test]
fn a_wrapper_can_give_two_of_its_parameters() {
    let js = |map: &str| {
        format!(
            "function send(id) {{ return iii.call({{ function_id: id }}) }}\n\
             function copy(from, to) {{ send(from); send(to) }}\n\
             function push(id) {{ copy('db::get', id) }}\n\
             function pull(id) {{ copy(id, 'db::set') }}\n\
             iii.registerFunction('u::known', async () => {{ push('s3::set'); pull('s3::get') }})\n\
             iii.registerFunction('w::run', async (r) => r.all.map({map}))\n"
        )
    };
    let py = |map: &str| {
        format!(
            "def send(id):\n    return iii.call({{'function_id': id}})\n\
             def copy(src, dst):\n    send(src)\n    send(dst)\n\
             def push(id):\n    copy('db::get', id)\ndef pull(id):\n    copy(id, 'db::set')\n\
             def known(r):\n    push('s3::set')\n    pull('s3::get')\n\
             def run(r):\n    return list(map({map}, r['all']))\n\
             iii.register_function('u::known', known)\niii.register_function('w::run', run)\n"
        )
    };
    for (map, expected) in [("push", "? db::get"), ("pull", "? db::set")] {
        assert_eq!(called(&[("a.js", &js(map))]), expected);
        assert_eq!(called(&[("a.py", &py(map))]), expected);
    }
}

/// CI compares the bytes of `interface.json`.
#[test]
fn each_scan_gives_the_calls_in_one_order() {
    let names = (0..12).map(|at| format!("k{at}")).collect::<Vec<_>>();
    let list = |form: &dyn Fn(&str) -> String| {
        let all: Vec<_> = names.iter().map(|name| form(name)).collect();
        all.join(", ")
    };
    let code = format!(
        "const save = (r) => iii.call(r)\nconst store = {{ {} }}\n\
         iii.registerFunction('w::run', async (p) => [{}])\n",
        list(&|name| format!("{name}: save")),
        list(&|name| format!("p.map(store.{name})")),
    );
    let folder = tempfile::tempdir().expect("a temp folder");
    fs::write(folder.path().join("index.js"), code).expect("write the file");
    let texts = || -> Vec<String> {
        let found = scan(folder.path(), None).expect("the scan reads the worker");
        let calls = found.calls.into_iter().filter(|call| call.line == 3);
        calls.map(|call| call.text).collect()
    };
    let expected: Vec<_> = names.iter().map(|name| format!("store.{name}")).collect();
    for _ in 0..5 {
        assert_eq!(texts(), expected);
    }
}

/// Code outside the worker can call `send` of `server.serve({ send })`. The worker has another
/// function named `serve`.
#[test]
fn a_package_that_gets_a_wrapper_can_call_it() {
    let js = |code: &str| {
        format!(
            "{code}\nasync function send(id) {{ return iii.call({{ function_id: id }}) }}\n\
             iii.registerFunction('w::known', async () => send('db::a'))\n\
             iii.registerFunction('w::run', async () => go({{ send }}))\n"
        )
    };
    let py = |code: &str| {
        format!(
            "{code}\ndef send(id):\n    return iii.call({{'function_id': id}})\n\
             def known(p):\n    return send('db::a')\ndef run(p):\n    return GO(send=send)\n\
             iii.register_function('w::known', known)\niii.register_function('w::run', run)\n"
        )
    };
    let own = "export function serve(x) { return x.send('db::b') }\n\
               export class Store { constructor(x) { x.send('db::b') } }\n";
    let own_py = "def serve(send):\n    return send('db::b')\nclass Store:\n    \
                  def __init__(self, send):\n        self.send = send\n";
    let cases = [
        // The import, what gets `send`, and what `w::run` calls. The scan finds a
        // function by its name, so it takes the `serve` of the worker too.
        (
            "import * as server from 'http-kit'",
            "server.serve(",
            "? db::b",
        ),
        ("import { serve } from 'http-kit'", "serve(", "? db::b"),
        ("import { Store } from 'http-kit'", "new Store(", "? db::b"),
        (
            "import kit from 'http-kit'\nconst server = kit.create()",
            "server.serve(",
            "? db::b",
        ),
        ("const { serve } = require('http-kit')", "serve(", "? db::b"),
        ("", "context.serve(", "? db::b"),
        ("import { serve } from 'a'", "serve(", "? db::b"),
        // The scan does not know what the object of another file is.
        (
            "import { server } from './a.js'",
            "server.serve(",
            "? db::b",
        ),
        ("import { serve } from './a.js'", "serve(", "db::b"),
        ("import * as a from './a.js'", "a.serve(", "db::b"),
        ("const a = require('./a.js')", "a.serve(", "db::b"),
        (
            "function serve(x) { return x.send('db::b') }",
            "serve(",
            "db::b",
        ),
        (
            "class Hub { serve(x) { return x.send('db::b') } }\nconst hub = new Hub()",
            "hub.serve(",
            "db::b",
        ),
    ];
    for (import, get, expected) in cases {
        let code = js(import).replace("go(", get);
        assert_eq!(
            called(&[("a.js", own), ("w.js", &code)]),
            expected,
            "{code}"
        );
    }
    let cases = [
        ("import http_kit", "http_kit.serve(", "?"),
        ("from http_kit import Store", "Store(", "?"),
        ("from a import server", "server.serve(", "? db::b"),
        ("import a", "a.serve(", "db::b"),
        ("from a import serve", "serve(", "db::b"),
        (
            "def serve(send):\n    return send('db::b')",
            "serve(",
            "db::b",
        ),
    ];
    for (import, get, expected) in cases {
        let code = py(import).replace("GO(", get);
        assert_eq!(
            called(&[("a.py", own_py), ("w.py", &code)]),
            expected,
            "{code}"
        );
    }
}

/// Each module gives the constant through all the modules of the next layer: 14^6 ways to it.
#[test]
fn a_constant_through_many_modules_is_fast() {
    const WIDE: usize = 14;
    let mut files = vec![(
        "w.js".to_string(),
        "import { SAVE } from './m0_0.js'\n\
         iii.registerFunction('w::run', async () => iii.call({ function_id: SAVE }))\n"
            .to_string(),
    )];
    for layer in 0..7 {
        let next = (0..WIDE).map(|at| format!("export * from './m{}_{at}.js'\n", layer + 1));
        let text = match layer {
            6 => "export const SAVE = 'db::a'\n".to_string(),
            _ => next.collect(),
        };
        files.extend((0..WIDE).map(|at| (format!("m{layer}_{at}.js"), text.clone())));
    }
    let files: Vec<_> = (files.iter())
        .map(|(name, text)| (&**name, &**text))
        .collect();
    let start = Instant::now();
    assert_eq!(called(&files), "db::a");
    let time = start.elapsed();
    assert!(time < Duration::from_secs(20), "{time:?}");
}

/// A setting that is no file of the package, or that is too large, can give `dayjs` to a file
/// of the worker: the scan does not open it, and no module is surely a package.
#[cfg(unix)]
#[test]
fn a_setting_that_the_scan_does_not_open_makes_no_package_sure() {
    use std::os::unix::fs::symlink;

    let registry = r#"{ "dependencies": { "dayjs": "1" } }"#;
    let large = format!("{registry}{}", " ".repeat(2 << 20));
    let project = tempfile::tempdir().expect("a temp folder");
    let folder = project.path().join("w");
    let write = |file: &str, text: &str| {
        let file = project.path().join(file);
        fs::create_dir_all(file.parent().expect("a folder")).expect("make the folder");
        fs::write(file, text).expect("write the file");
    };
    write("package.json", registry);
    write(
        "w/lib/a.js",
        "export default async function wipe(p) { return iii.call({ function_id: 'db::a' }) }\n",
    );
    write(
        "w/w.js",
        "import dayjs from 'dayjs'\niii.registerFunction('w::run', async (p) => dayjs(p))\n",
    );
    let called = || {
        let found = scan(&folder, None).expect("the scan reads the worker");
        let mut calls = found.calls.into_iter();
        calls.any(|call| call.functions.iter().any(|id| id == "w::run"))
    };
    let setting = folder.join("package.json");
    write("w/package.json", registry);
    assert!(!called());
    write("w/package.json", &large);
    assert!(called());
    fs::remove_file(&setting).expect("remove the file");
    symlink("../package.json", &setting).expect("make the link");
    assert!(called());
    fs::remove_file(&setting).expect("remove the link");
    // A folder, as a pipe: no regular file.
    fs::create_dir(&setting).expect("make the folder");
    assert!(called());
}
