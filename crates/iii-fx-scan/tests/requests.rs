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
        // The scan does not know the value.
        "run.ts | import { SAVE } from './ids' | ids.ts | export const SAVE = make('a') | z.ts | ?",
        "run.ts | import { SAVE } from './ids' | ids.ts | export let SAVE = 'db::a'; SAVE = make('a') | z.ts | ?",
        "run.ts | import SAVE from './ids' | ids.ts | export default 'db::a' | z.ts | ?",
        "run.ts | import { SAVE } from './all' | all.ts | export * from './z' | z.ts | ?",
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

/// The scan reads each file a fixed number of times. One time for each call takes minutes here.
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
    for (file, text) in files {
        let start = Instant::now();
        assert_eq!(called(&[(file, &text)]), "db::a");
        let time = start.elapsed();
        assert!(time < Duration::from_secs(30), "{file}: {time:?}");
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
