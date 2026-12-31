// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls through the library `worker-clients` of `fx::generate`, in each
//! language and each form of import. The names are the ones of
//! `binding_names` in iii-compose: `state::set` and `http::webhook-listener::status`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::{Bindings, Scan, scan};

/// A new worker folder with these files, under the temp folder of the tests.
fn worker(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-clients")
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

/// The names of the library in a language, as iii-compose gives them.
fn names(pairs: &[(&[&str], &str)]) -> Bindings {
    pairs
        .iter()
        .map(|(path, id)| {
            (
                path.iter().map(|part| part.to_string()).collect(),
                id.to_string(),
            )
        })
        .collect()
}

/// (line, function id, the called expression) of each call through the library.
fn bound(found: &Scan) -> Vec<(usize, String, String)> {
    found
        .calls
        .iter()
        .filter(|call| call.how == "binding")
        .map(|call| {
            (
                call.line,
                call.target.clone().unwrap_or_default(),
                call.text.clone(),
            )
        })
        .collect()
}

fn row(line: usize, id: &str, text: &str) -> (usize, String, String) {
    (line, id.to_string(), text.to_string())
}

// ---------------------------------------------------------------- JavaScript

fn javascript() -> Bindings {
    names(&[
        (&["state", "set"], "state::set"),
        (&["state", "listKeys"], "state::list_keys"),
        (&["state", "1x"], "state::1x"),
        (
            &["http", "webhookListener", "status"],
            "http::webhook-listener::status",
        ),
    ])
}

#[test]
fn javascript_named_import_and_nested_ids() {
    let folder = worker(
        "js-named",
        &[(
            "worker.ts",
            "import { state, http } from 'worker-clients'\n\
             await state.set({ key: 'a' })\n\
             await state.listKeys({})\n\
             await http.webhookListener.status({})\n\
             await state['1x']({})\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(2, "state::set", "state.set"),
            row(3, "state::list_keys", "state.listKeys"),
            row(
                4,
                "http::webhook-listener::status",
                "http.webhookListener.status"
            ),
            row(5, "state::1x", "state['1x']"),
        ]
    );
}

#[test]
fn javascript_alias_namespace_and_explicit_client() {
    let folder = worker(
        "js-forms",
        &[(
            "worker.js",
            "import { state as s, withClient } from 'worker-clients'\n\
             import * as w from 'worker-clients'\n\
             await s.set({})\n\
             await w.state.set({})\n\
             await withClient(client).state.set({})\n\
             await w.withClient(client).http.webhookListener.status({})\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(3, "state::set", "s.set"),
            row(4, "state::set", "w.state.set"),
            row(5, "state::set", "withClient(client).state.set"),
            row(
                6,
                "http::webhook-listener::status",
                "w.withClient(client).http.webhookListener.status"
            ),
        ]
    );
}

#[test]
fn javascript_names_that_are_not_generated_calls_give_nothing() {
    let folder = worker(
        "js-not",
        &[(
            "worker.ts",
            "import { state } from 'worker-clients'\n\
             import { http } from 'other'\n\
             import { withClient } from 'worker-clients/index.js'\n\
             await state.get({})\n\
             await http.webhookListener.status({})\n\
             await withClient(client).state.set({})\n\
             await other.state.set({})\n\
             withClient\n\
             const set = state.set\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(bound(&found), []);
}

/// A call through the library names a function of another worker, not the
/// local function with its name: the engine call in the local `set` is the
/// start's, not the handler's.
#[test]
fn javascript_a_call_through_the_library_is_not_a_local_function() {
    let folder = worker(
        "js-local",
        &[(
            "worker.ts",
            "import { state } from 'worker-clients'\n\
             function set() {\n\
             \x20 return iii.call({ function_id: 'audit::log', payload: {} })\n\
             }\n\
             iii.registerFunction('orders::save', async (input) => {\n\
             \x20 return state.set(input)\n\
             })\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    let owners: Vec<(Option<String>, Vec<String>)> = found
        .calls
        .iter()
        .map(|call| (call.target.clone(), call.functions.clone()))
        .collect();
    assert_eq!(
        owners,
        [
            (Some("audit::log".into()), vec![]),
            (Some("state::set".into()), vec!["orders::save".into()]),
        ]
    );
}

#[test]
fn javascript_a_key_in_brackets_is_a_string_with_its_escapes() {
    let folder = worker(
        "js-escapes",
        &[(
            "worker.ts",
            "import { state, http } from 'worker-clients'\n\
             await state[\"set\"]({})\n\
             await state['s\\u0065t']({})\n\
             await state[\"\\x73et\"]({})\n\
             await http['webhook\\u{4c}istener'][\"st\\141tus\"]({})\n\
             await state['l\\\n\
             istKeys']({})\n\
             await state[key]({})\n\
             await state[`set`]({})\n\
             await state['s' + 'et']({})\n\
             await state['s\\uD800et']({})\n\
             await state['\\u{1D4B3}']({})\n\
             await state['\\uD835\\uDCB3']({})\n\
             await state['\\u{D835}\\u{DCB3}']({})\n\
             await state['\\u{D835}']({})\n",
        )],
    );
    let mut bindings = javascript();
    bindings
        .names
        .insert(vec!["state".into(), "𝒳".into()], "state::𝒳".into());
    let found = scan(&folder, Some(&bindings)).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(2, "state::set", "state[\"set\"]"),
            row(3, "state::set", "state['s\\u0065t']"),
            row(4, "state::set", "state[\"\\x73et\"]"),
            row(
                5,
                "http::webhook-listener::status",
                "http['webhook\\u{4c}istener'][\"st\\141tus\"]"
            ),
            row(6, "state::list_keys", "state['l\\\nistKeys']"),
            row(12, "state::𝒳", "state['\\u{1D4B3}']"),
            row(13, "state::𝒳", "state['\\uD835\\uDCB3']"),
            row(14, "state::𝒳", "state['\\u{D835}\\u{DCB3}']"),
        ]
    );
}

#[test]
fn javascript_a_local_name_hides_the_import_in_its_scope() {
    let folder = worker(
        "js-shadow",
        &[(
            "worker.ts",
            "import { state, withClient } from 'worker-clients'\n\
             function f(state) { return state.set({}) }\n\
             function g({ state }, [other = state]) { return state.set({}) }\n\
             const h = (state) => state.set({})\n\
             const i = state => state.set({})\n\
             function j() { try { } catch (state) { state.set({}) } }\n\
             function k() { for (const state of all) state.set({}) }\n\
             function l() { if (x) { var state = 1 } return state.set({}) }\n\
             function m(withClient) { return withClient(c).state.set({}) }\n\
             function n() { const { a: state } = x; return state.set({}) }\n\
             function o() { function state() {} return state.set({}) }\n\
             function p(...state) { return state.set({}) }\n\
             function q(input: { state: string }) { return state.set({}) }\n\
             function r() { { let state = 1 } return state.set({}) }\n\
             function s(other = state) { return state.set({}) }\n\
             function u([other = state]) { return state.set({}) }\n\
             await state.set({})\n\
             await withClient(c).state.set({})\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(13, "state::set", "state.set"),
            row(14, "state::set", "state.set"),
            row(15, "state::set", "state.set"),
            row(16, "state::set", "state.set"),
            row(17, "state::set", "state.set"),
            row(18, "state::set", "withClient(c).state.set"),
        ]
    );
}

#[test]
fn javascript_a_function_expression_name_and_parameter_defaults() {
    let folder = worker(
        "js-expressions",
        &[(
            "worker.ts",
            "import { state } from 'worker-clients'\n\
             const f = function state() { return state.set({}) }\n\
             const g = class state { m() { return state.set({}) } }\n\
             function h(x = state.set({})) { var state = 1; return state.set({}) }\n\
             const k = function other() { return state.set({}) }\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(4, "state::set", "state.set"),
            row(5, "state::set", "state.set"),
        ]
    );
}

#[test]
fn javascript_the_cases_of_a_switch_are_one_block_and_a_for_var_is_the_function_s() {
    let folder = worker(
        "js-switch-for",
        &[(
            "worker.ts",
            "import { state } from 'worker-clients'\n\
             function a(n, local) { switch (n) { case 0: let state = local; case 1: state.set({}) } }\n\
             function b(n) { switch (n) { case 0: { let state = 1 } case 1: state.set({}) } }\n\
             function c() { switch (state.set({})) { case 0: let state = 1 } }\n\
             function d(n) { switch (n) { default: state.set({}); case 1: const state = 1 } }\n\
             function e(local) { for (var state of [local]) {} return state.set({}) }\n\
             function f(local) { for (var state in local) {} return state.set({}) }\n\
             function g(local) { for (let state of [local]) {} return state.set({}) }\n\
             function h(x = state.set({})) { for (var state of []) {} }\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(3, "state::set", "state.set"),
            row(4, "state::set", "state.set"),
            row(8, "state::set", "state.set"),
            row(9, "state::set", "state.set"),
        ]
    );
}

/// A computed key of a method runs outside the scope of its parameters.
#[test]
fn javascript_a_computed_method_key_is_outside_its_parameters() {
    let folder = worker(
        "js-computed-key",
        &[(
            "worker.ts",
            "import { state } from 'worker-clients'\n\
             class C {\n\
             \x20 [state.set({})](state) {\n\
             \x20   return state.set({})\n\
             \x20 }\n\
             }\n\
             const o = { [state.set({})](state) { return state.set({}) } }\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(3, "state::set", "state.set"),
            row(7, "state::set", "state.set"),
        ]
    );
}

/// A local object with the name of an import is not the library: its
/// `set` is the local function, and the handler reaches it.
#[test]
fn javascript_a_shadowed_call_reaches_the_local_function() {
    let folder = worker(
        "js-shadow-reach",
        &[(
            "worker.ts",
            "import { state } from 'worker-clients'\n\
             function set(input) {\n\
             \x20 return iii.call({ function_id: 'audit::log', payload: input })\n\
             }\n\
             iii.registerFunction('orders::save', async (input) => {\n\
             \x20 const state = { set }\n\
             \x20 return state.set(input)\n\
             })\n",
        )],
    );
    let found = scan(&folder, Some(&javascript())).expect("the scan");
    let owners: Vec<(Option<String>, Vec<String>)> = found
        .calls
        .iter()
        .map(|call| (call.target.clone(), call.functions.clone()))
        .collect();
    assert_eq!(
        owners,
        [(Some("audit::log".into()), vec!["orders::save".into()])]
    );
}

// ---------------------------------------------------------------- Python

fn python() -> Bindings {
    names(&[
        (&["state", "set"], "state::set"),
        (&["state", "set_async"], "state::set"),
        (
            &["http", "webhook_listener", "status"],
            "http::webhook-listener::status",
        ),
        (
            &["http", "webhook_listener", "status_async"],
            "http::webhook-listener::status",
        ),
    ])
}

#[test]
fn python_from_import_alias_async_and_nested_ids() {
    let folder = worker(
        "py-from",
        &[(
            "worker.py",
            "from worker_clients import state, http\n\
             from worker_clients import state as s\n\
             state.set({})\n\
             await state.set_async({})\n\
             http.webhook_listener.status({})\n\
             s.set({})\n",
        )],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(3, "state::set", "state.set"),
            row(4, "state::set", "state.set_async"),
            row(
                5,
                "http::webhook-listener::status",
                "http.webhook_listener.status"
            ),
            row(6, "state::set", "s.set"),
        ]
    );
}

#[test]
fn python_module_imports_star_and_explicit_client() {
    let folder = worker(
        "py-module",
        &[
            (
                "worker.py",
                "import worker_clients\n\
                 import worker_clients as wc\n\
                 from worker_clients import with_client\n\
                 worker_clients.state.set({})\n\
                 wc.state.set_async({})\n\
                 with_client(client).state.set({})\n\
                 wc.with_client(client).http.webhook_listener.status({})\n",
            ),
            (
                "star.py",
                "import worker_clients.state\n\
                 from worker_clients import *\n\
                 state.set({})\n\
                 with_client(client).state.set_async({})\n\
                 worker_clients.state.set({})\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(3, "state::set", "state.set"),
            row(4, "state::set", "with_client(client).state.set_async"),
            row(5, "state::set", "worker_clients.state.set"),
            row(4, "state::set", "worker_clients.state.set"),
            row(5, "state::set", "wc.state.set_async"),
            row(6, "state::set", "with_client(client).state.set"),
            row(
                7,
                "http::webhook-listener::status",
                "wc.with_client(client).http.webhook_listener.status"
            ),
        ]
    );
}

#[test]
fn python_imports_of_a_worker_module_and_of_its_functions() {
    let folder = worker(
        "py-dotted",
        &[
            (
                "worker.py",
                "import worker_clients.state as s\n\
                 import worker_clients.http.webhook_listener as wl\n\
                 from worker_clients.state import set, set_async as later\n\
                 from worker_clients.http import webhook_listener\n\
                 from worker_clients import with_client\n\
                 s.set({})\n\
                 s.set_async({})\n\
                 wl.status({})\n\
                 set({})\n\
                 later({})\n\
                 webhook_listener.status_async({})\n\
                 with_client(client).state.set({})\n",
            ),
            (
                "alias.py",
                "from worker_clients.state import set as put\n\
                 from worker_clients.state import *\n\
                 put({})\n\
                 set_async({})\n\
                 state.set({})\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            // `from worker_clients.state import *` is not read.
            row(3, "state::set", "put"),
            row(6, "state::set", "s.set"),
            row(7, "state::set", "s.set_async"),
            row(8, "http::webhook-listener::status", "wl.status"),
            row(9, "state::set", "set"),
            row(10, "state::set", "later"),
            row(
                11,
                "http::webhook-listener::status",
                "webhook_listener.status_async"
            ),
            row(12, "state::set", "with_client(client).state.set"),
        ]
    );
}

#[test]
fn python_names_that_are_not_generated_calls_give_nothing() {
    let folder = worker(
        "py-not",
        &[(
            "worker.py",
            "from worker_clients import state\n\
             from other import http\n\
             import worker_clients.state as st\n\
             import other.state as o\n\
             import other.state\n\
             from other.state import set\n\
             from worker_clients.state import get\n\
             state.get({})\n\
             http.webhook_listener.status({})\n\
             st.get({})\n\
             st.state.set({})\n\
             o.set({})\n\
             o.state.set({})\n\
             set({})\n\
             get({})\n\
             other.with_client(client).state.set({})\n\
             with_client(client).state.set({})\n",
        )],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    assert_eq!(bound(&found), []);
}

#[test]
fn python_a_later_import_or_assignment_hides_the_star() {
    let folder = worker(
        "py-rebound",
        &[
            (
                "worker.py",
                "from worker_clients import *\n\
                 from other import state\n\
                 import other as http\n\
                 with_client = make_client\n\
                 state.set({})\n\
                 http.webhook_listener.status({})\n\
                 with_client(client).state.set({})\n",
            ),
            (
                "again.py",
                "from other import state\n\
                 import http\n\
                 from worker_clients import *\n\
                 state.set({})\n\
                 http.webhook_listener.status({})\n",
            ),
            (
                "named.py",
                "from worker_clients import state, http\n\
                 from worker_clients.state import set\n\
                 if ready:\n\
                 \x20   state = other_state\n\
                 def http(): pass\n\
                 for set in setters: pass\n\
                 state.set({})\n\
                 http.webhook_listener.status({})\n\
                 set({})\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(4, "state::set", "state.set"),
            row(
                5,
                "http::webhook-listener::status",
                "http.webhook_listener.status"
            ),
        ]
    );
}

#[test]
fn python_a_local_name_hides_the_import_in_its_function() {
    let folder = worker(
        "py-shadow",
        &[(
            "worker.py",
            "from worker_clients import state, with_client\n\
             def a(state): state.set({})\n\
             def b(x, *, state=None): state.set({})\n\
             def c(*state): state.set({})\n\
             def d(x):\n\
             \x20   state.set({})\n\
             \x20   state = make()\n\
             def e():\n\
             \x20   for state in all: pass\n\
             \x20   state.set({})\n\
             def f():\n\
             \x20   with open(p) as state: state.set({})\n\
             def g():\n\
             \x20   try: pass\n\
             \x20   except E as state: state.set({})\n\
             def h():\n\
             \x20   from other import state\n\
             \x20   state.set({})\n\
             def i(with_client): with_client(c).state.set({})\n\
             def j():\n\
             \x20   state = 1\n\
             \x20   def inner(): state.set({})\n\
             k = lambda state: state.set({})\n\
             l = [state.set(x) for state in all]\n\
             def m(x: state): state.set({})\n\
             def n():\n\
             \x20   global state\n\
             \x20   state = state\n\
             \x20   state.set({})\n\
             def o():\n\
             \x20   from worker_clients import state\n\
             \x20   state.set({})\n\
             def p(x=state): state.set({})\n\
             def q():\n\
             \x20   def inner(): state = 1\n\
             \x20   state.set({})\n\
             def r():\n\
             \x20   import other as state\n\
             \x20   state.set({})\n\
             def s():\n\
             \x20   if (state := make()): state.set({})\n\
             def t():\n\
             \x20   a, (b, state) = x\n\
             \x20   state.set({})\n\
             state.set({})\n\
             with_client(c).state.set({})\n",
        )],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(25, "state::set", "state.set"),
            row(29, "state::set", "state.set"),
            row(32, "state::set", "state.set"),
            row(33, "state::set", "state.set"),
            row(36, "state::set", "state.set"),
            row(45, "state::set", "state.set"),
            row(46, "state::set", "with_client(c).state.set"),
        ]
    );
}

/// Python reads a name in NFKC: `ｓｔａｔｅ::get` is the module `state`.
#[test]
fn python_names_compare_in_nfkc() {
    let wide = names(&[
        (&["ｓｔａｔｅ", "get"], "ｓｔａｔｅ::get"),
        (&["ｓｔａｔｅ", "get_async"], "ｓｔａｔｅ::get"),
        (&["state", "ﬁnd"], "state::ﬁnd"),
    ]);
    let folder = worker(
        "py-nfkc",
        &[(
            "worker.py",
            "from worker_clients import state\n\
             from worker_clients import ｓｔａｔｅ as wide\n\
             from worker_clients.ｓｔａｔｅ import get\n\
             state.get({})\n\
             ｓｔａｔｅ.get_async({})\n\
             wide.ｇｅｔ({})\n\
             get({})\n\
             state.find({})\n",
        )],
    );
    let found = scan(&folder, Some(&wide)).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(4, "ｓｔａｔｅ::get", "state.get"),
            row(5, "ｓｔａｔｅ::get", "ｓｔａｔｅ.get_async"),
            row(6, "ｓｔａｔｅ::get", "wide.ｇｅｔ"),
            row(7, "ｓｔａｔｅ::get", "get"),
            row(8, "state::ﬁnd", "state.find"),
        ]
    );
    // Two ids of one NFKC name: the scan cannot tell which one the call is.
    let mut both = wide.clone();
    for name in ["get", "get_async"] {
        both.names
            .insert(vec!["state".into(), name.into()], "state::get".into());
    }
    let found = scan(&folder, Some(&both)).expect("the scan");
    assert_eq!(bound(&found), [row(8, "state::ﬁnd", "state.find")]);
}

#[test]
fn python_the_top_level_runs_in_order_and_a_function_has_its_imports() {
    let folder = worker(
        "py-order",
        &[
            (
                "order.py",
                "from worker_clients import state\n\
                 state.set({})\n\
                 state = state.set({})\n\
                 state.set({})\n\
                 def f():\n\
                 \x20   state.set({})\n",
            ),
            (
                "local.py",
                "import other as s\n\
                 def setup():\n\
                 \x20   from worker_clients import state as s\n\
                 \x20   s.set({})\n\
                 \x20   def inner(): s.set({})\n\
                 def other():\n\
                 \x20   s.set({})\n\
                 s.set({})\n\
                 def mixed():\n\
                 \x20   import worker_clients.state as s\n\
                 \x20   s = wrap(s)\n\
                 \x20   s.set({})\n\
                 def outer():\n\
                 \x20   from worker_clients import state as s\n\
                 \x20   def inner():\n\
                 \x20       nonlocal s\n\
                 \x20       s = s\n\
                 \x20       s.set({})\n",
            ),
            (
                "star.py",
                "from worker_clients import http as state\n\
                 from worker_clients.state import set\n\
                 from worker_clients import http as with_client\n\
                 from worker_clients import *\n\
                 state.set({})\n\
                 set({})\n\
                 with_client(c).state.set({})\n",
            ),
            (
                "defaults.py",
                "from worker_clients import state\n\
                 def f(x=state.set({})):\n\
                 \x20   state = local\n\
                 \x20   state.set({})\n\
                 g = lambda x=state.set({}): x\n\
                 h = [state for state in state.set({})]\n\
                 def k(state):\n\
                 \x20   return [x for x in state.set({})]\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    let mut rows: Vec<(&str, usize, &str)> = found
        .calls
        .iter()
        .filter(|call| call.how == "binding")
        .map(|call| {
            assert_eq!(call.target.as_deref(), Some("state::set"));
            (call.file.as_str(), call.line, call.text.as_str())
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            // A default value and the first iterable run in the scope around.
            ("defaults.py", 2, "state.set"),
            ("defaults.py", 5, "state.set"),
            ("defaults.py", 6, "state.set"),
            // The import of `setup` is its own; `nonlocal` is the name of `outer`.
            ("local.py", 4, "s.set"),
            ("local.py", 5, "s.set"),
            ("local.py", 18, "s.set"),
            // Before the name is bound again, and in its own statement.
            ("order.py", 2, "state.set"),
            ("order.py", 3, "state.set"),
            // The `*` binds `state` and `with_client` again; it does not export `set`.
            ("star.py", 5, "state.set"),
            ("star.py", 6, "set"),
            ("star.py", 7, "with_client(c).state.set"),
        ]
    );
}

/// A `for` binds before its body, a default value runs with its `def`, the
/// code of a function or a class body runs in order, and a function or a
/// comprehension does not see the class body around it.
#[test]
fn python_a_scope_runs_in_order_and_a_class_body_is_a_scope() {
    let folder = worker(
        "py-flow",
        &[
            (
                "loop.py",
                "from worker_clients import state\n\
                 for state in [state.set({})]:\n\
                 \x20   state.set({})\n\
                 from worker_clients import state\n\
                 x = [(state := local), state.set({})]\n",
            ),
            (
                "defaults.py",
                "from worker_clients import state\n\
                 def f(x=state.set({})): pass\n\
                 state = local\n\
                 def g(x=state.set({})): pass\n\
                 def h(): state.set({})\n",
            ),
            (
                "function.py",
                "import worker_clients.state as s\n\
                 def h():\n\
                 \x20   import worker_clients.state as s\n\
                 \x20   s.set({})\n\
                 \x20   s = s.set({})\n\
                 \x20   s.set({})\n\
                 def i():\n\
                 \x20   s.set({})\n\
                 \x20   import worker_clients.state as s\n\
                 def j():\n\
                 \x20   import worker_clients.state as s\n\
                 \x20   def k(): s.set({})\n\
                 \x20   s = local\n\
                 def m():\n\
                 \x20   s = local\n\
                 \x20   import worker_clients.state as s\n\
                 \x20   def n(): s.set({})\n",
            ),
            (
                "class.py",
                "from worker_clients import state\n\
                 class A:\n\
                 \x20   import worker_clients.state as s\n\
                 \x20   s.set({})\n\
                 \x20   def o(self): s.set({})\n\
                 \x20   t = [s.set({}) for _ in r]\n\
                 \x20   u = [x for x in s.set({})]\n\
                 class B:\n\
                 \x20   state.set({})\n\
                 \x20   state = local\n\
                 \x20   state.set({})\n\
                 \x20   def p(self): state.set({})\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    let mut rows: Vec<(&str, usize)> = found
        .calls
        .iter()
        .filter(|call| call.how == "binding")
        .map(|call| {
            assert_eq!(call.target.as_deref(), Some("state::set"));
            (call.file.as_str(), call.line)
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("class.py", 4),
            ("class.py", 7),
            ("class.py", 9),
            ("class.py", 12),
            ("defaults.py", 2),
            ("function.py", 4),
            ("function.py", 5),
            ("function.py", 17),
            ("loop.py", 2),
        ]
    );
}

/// The clauses of one `import` bind in their order, and a class body in a
/// class body does not see the outer class body.
#[test]
fn python_import_clauses_in_order_and_a_class_in_a_class() {
    let folder = worker(
        "py-clauses",
        &[
            (
                "clauses.py",
                "import worker_clients.state as s, other as s\n\
                 s.set({})\n\
                 import other as s, worker_clients.state as s\n\
                 s.set({})\n\
                 def f():\n\
                 \x20   import worker_clients.state as s, other as s\n\
                 \x20   s.set({})\n\
                 def g():\n\
                 \x20   import other as s, worker_clients.state as s\n\
                 \x20   s.set({})\n",
            ),
            (
                "classes.py",
                "import other as s\n\
                 class A:\n\
                 \x20   import worker_clients.state as s\n\
                 \x20   s.set({})\n\
                 \x20   class B(s.set({})):\n\
                 \x20       s.set({})\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&python())).expect("the scan");
    let mut rows: Vec<(&str, usize)> = found
        .calls
        .iter()
        .filter(|call| call.how == "binding")
        .map(|call| {
            assert_eq!(call.target.as_deref(), Some("state::set"));
            (call.file.as_str(), call.line)
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("classes.py", 4),
            ("classes.py", 5),
            ("clauses.py", 4),
            ("clauses.py", 10),
        ]
    );
}

// ---------------------------------------------------------------- Rust

fn rust() -> Bindings {
    names(&[
        (&["state", "set"], "state::set"),
        (
            &["http", "webhook_listener", "status"],
            "http::webhook-listener::status",
        ),
    ])
}

#[test]
fn rust_use_full_path_alias_and_nested_ids() {
    let folder = worker(
        "rs-use",
        &[(
            "src/main.rs",
            "use worker_clients::state;\n\
             use worker_clients::http;\n\
             use worker_clients::state as st;\n\
             async fn main() {\n\
             \x20   state::set(input).await;\n\
             \x20   worker_clients::state::set(input).await;\n\
             \x20   ::worker_clients::state::set(input).await;\n\
             \x20   http::webhook_listener::status(input).await;\n\
             \x20   st::set(input).await;\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&rust())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(5, "state::set", "state::set"),
            row(6, "state::set", "worker_clients::state::set"),
            row(7, "state::set", "::worker_clients::state::set"),
            row(
                8,
                "http::webhook-listener::status",
                "http::webhook_listener::status"
            ),
            row(9, "state::set", "st::set"),
        ]
    );
}

#[test]
fn rust_glob_function_use_and_explicit_client() {
    let folder = worker(
        "rs-client",
        &[
            (
                "src/main.rs",
                "use worker_clients::with_client;\n\
                 use worker_clients::state::set;\n\
                 async fn main() {\n\
                 \x20   with_client(&client).state().set(input).await;\n\
                 \x20   worker_clients::with_client(&client).http().webhook_listener().status(input).await;\n\
                 \x20   set(input).await;\n\
                 }\n",
            ),
            (
                "src/glob.rs",
                "use worker_clients::*;\n\
                 async fn go() {\n\
                 \x20   state::set(input).await;\n\
                 \x20   with_client(&client).state().set(input).await;\n\
                 }\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&rust())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(3, "state::set", "state::set"),
            row(4, "state::set", "with_client(&client).state().set"),
            row(4, "state::set", "with_client(&client).state().set"),
            row(
                5,
                "http::webhook-listener::status",
                "worker_clients::with_client(&client).http().webhook_listener().status"
            ),
            row(6, "state::set", "set"),
        ]
    );
}

#[test]
fn rust_use_of_functions_lists_and_aliases() {
    let mut bindings = rust();
    bindings
        .names
        .insert(vec!["state".into(), "get".into()], "state::get".into());
    let folder = worker(
        "rs-functions",
        &[(
            "src/main.rs",
            "use worker_clients::state::{get, set};\n\
             use worker_clients::state::set as put;\n\
             use worker_clients::{http::webhook_listener, state::set as store};\n\
             async fn main() {\n\
             \x20   set(input).await;\n\
             \x20   get(input).await;\n\
             \x20   put(input).await;\n\
             \x20   store(input).await;\n\
             \x20   webhook_listener::status(input).await;\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&bindings)).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(5, "state::set", "set"),
            row(6, "state::get", "get"),
            row(7, "state::set", "put"),
            row(8, "state::set", "store"),
            row(
                9,
                "http::webhook-listener::status",
                "webhook_listener::status"
            ),
        ]
    );
}

#[test]
fn rust_names_that_are_not_generated_calls_give_nothing() {
    let folder = worker(
        "rs-not",
        &[(
            "src/main.rs",
            "use other::state;\n\
             use other::state::set as put;\n\
             use worker_clients::state::delete;\n\
             async fn main() {\n\
             \x20   state::set(input).await;\n\
             \x20   put(input).await;\n\
             \x20   delete(input).await;\n\
             \x20   http::webhook_listener::status(input).await;\n\
             \x20   worker_clients::state::get(input).await;\n\
             \x20   other::with_client(&client).state().set(input).await;\n\
             \x20   worker_clients::with_client(&client).state().get(input).await;\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&rust())).expect("the scan");
    assert_eq!(bound(&found), []);
}

#[test]
fn rust_a_local_name_hides_a_function_of_a_use() {
    let folder = worker(
        "rs-shadow",
        &[(
            "src/main.rs",
            "use worker_clients::state::set;\n\
             use worker_clients::{state, with_client};\n\
             async fn a(set: Setter) { set(input).await; }\n\
             async fn b() {\n\
             \x20   let set = |x| x;\n\
             \x20   set(input).await;\n\
             }\n\
             async fn c() {\n\
             \x20   set(input).await;\n\
             \x20   let set = 1;\n\
             }\n\
             async fn d() { let f = |set| set(input); }\n\
             async fn e() { if let Some(set) = x { set(input).await; } }\n\
             async fn f() { match x { Some(set) => set(input), _ => {} } }\n\
             async fn g() { for set in all { set(input).await; } }\n\
             async fn h() { fn set() {} set(input).await; }\n\
             async fn i() { let S { set, .. } = x; set(input).await; }\n\
             async fn j(with_client: F) { with_client(&c).state().set(input).await; }\n\
             async fn k() { let state = 1; state::set(input).await; }\n\
             async fn l() { match x { Some(a) if set => set(input).await, _ => {} } }\n\
             async fn m() { { let set = 1; } set(input).await; }\n\
             async fn n() { with_client(&c).state().set(input).await; }\n\
             async fn o() { for set in std::iter::once(set(input).await) { let _ = set; } }\n\
             async fn p() { if let Some(set) = local { f(set); } else { set(input).await; } }\n\
             async fn q() { if let Some(set) = local && set(input) { } }\n\
             async fn r() { if set(input).await && let Some(set) = local { } }\n\
             async fn s() { while let Some(set) = local { set(input).await; } }\n",
        )],
    );
    let found = scan(&folder, Some(&rust())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(9, "state::set", "set"),
            row(19, "state::set", "state::set"),
            row(20, "state::set", "set"),
            row(21, "state::set", "set"),
            row(22, "state::set", "with_client(&c).state().set"),
            row(23, "state::set", "set"),
            row(24, "state::set", "set"),
            row(26, "state::set", "set"),
        ]
    );
}

/// A function item does not see the values of the function around it, only
/// its items. A closure sees them.
#[test]
fn rust_a_nested_function_does_not_see_the_outer_values() {
    let folder = worker(
        "rs-nested",
        &[(
            "src/main.rs",
            "use worker_clients::state::set;\n\
             async fn a(set: Setter) {\n\
             \x20   async fn inner() { set(input).await; }\n\
             \x20   let f = || set(input);\n\
             }\n\
             async fn b() {\n\
             \x20   let set = 1;\n\
             \x20   fn inner() { set(input); }\n\
             }\n\
             async fn c() {\n\
             \x20   fn set() {}\n\
             \x20   fn inner() { set(input); }\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&rust())).expect("the scan");
    assert_eq!(
        bound(&found),
        [row(3, "state::set", "set"), row(8, "state::set", "set")]
    );
}

// ---------------------------------------------------------------- Go

fn go() -> Bindings {
    Bindings {
        names: BTreeMap::new(),
        packages: BTreeMap::from([
            (
                "state".to_string(),
                BTreeMap::from([("Set".to_string(), "state::set".to_string())]),
            ),
            (
                "iii-http".to_string(),
                BTreeMap::from([(
                    "WebhookListenerStatus".to_string(),
                    "http::webhook-listener::status".to_string(),
                )]),
            ),
        ]),
    }
}

#[test]
fn go_package_per_worker_alias_and_explicit_client() {
    let folder = worker(
        "go-library",
        &[
            (
                "main.go",
                "package main\n\
                 import (\n\
                 \t\"worker-clients/state\"\n\
                 \th \"worker-clients/iii-http\"\n\
                 )\n\
                 func run() {\n\
                 \tstate.Set(ctx, input)\n\
                 \th.WebhookListenerStatus(ctx, input)\n\
                 \tstate.With(client).Set(ctx, input)\n\
                 \th.With(client).WebhookListenerStatus(ctx, input)\n\
                 }\n",
            ),
            (
                "plain.go",
                "package main\n\
                 import \"worker-clients/iii-http\"\n\
                 func plain() { iiihttp.WebhookListenerStatus(ctx, input) }\n",
            ),
        ],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(7, "state::set", "state.Set"),
            row(
                8,
                "http::webhook-listener::status",
                "h.WebhookListenerStatus"
            ),
            row(9, "state::set", "state.With(client).Set"),
            row(
                10,
                "http::webhook-listener::status",
                "h.With(client).WebhookListenerStatus"
            ),
            row(
                3,
                "http::webhook-listener::status",
                "iiihttp.WebhookListenerStatus"
            ),
        ]
    );
}

#[test]
fn go_dot_import() {
    let folder = worker(
        "go-dot",
        &[(
            "main.go",
            "package main\n\
             import . \"worker-clients/state\"\n\
             func run() {\n\
             \tSet(ctx, input)\n\
             \tWith(client).Set(ctx, input)\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(4, "state::set", "Set"),
            row(5, "state::set", "With(client).Set"),
        ]
    );
}

#[test]
fn go_package_name_is_the_key_in_lower_case_with_its_letters_and_digits() {
    let mut bindings = go();
    bindings.packages.insert(
        "Audit_Log-2".to_string(),
        BTreeMap::from([("Log".to_string(), "audit::log".to_string())]),
    );
    let folder = worker(
        "go-name",
        &[(
            "main.go",
            "package main\n\
             import \"worker-clients/Audit_Log-2\"\n\
             func run() { auditlog2.Log(ctx, input) }\n",
        )],
    );
    let found = scan(&folder, Some(&bindings)).expect("the scan");
    assert_eq!(bound(&found), [row(3, "audit::log", "auditlog2.Log")]);
}

#[test]
fn go_names_that_are_not_generated_calls_give_nothing() {
    let folder = worker(
        "go-not",
        &[(
            "main.go",
            "package main\n\
             import (\n\
             \t\"worker-clients/state\"\n\
             \th \"worker-clients/iii-http\"\n\
             \t_ \"worker-clients/notes\"\n\
             \t\"example.com/worker-clients/audit\"\n\
             \t\"worker-clients/stock\"\n\
             )\n\
             func run() {\n\
             \tstate.Get(ctx, input)\n\
             \tiiihttp.WebhookListenerStatus(ctx, input)\n\
             \th.Other(ctx, input)\n\
             \taudit.Log(ctx, input)\n\
             \tstock.Reserve(ctx, input)\n\
             \tstock.Set(ctx, input)\n\
             \tstock.WebhookListenerStatus(ctx, input)\n\
             \tstate.Other(client).Set(ctx, input)\n\
             \tSet(ctx, input)\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    assert_eq!(bound(&found), []);
}

#[test]
fn go_a_local_name_hides_the_package_in_its_scope() {
    let folder = worker(
        "go-shadow",
        &[(
            "main.go",
            "package main\n\
             import \"worker-clients/state\"\n\
             func a(state *Local) { state.Set(ctx, input) }\n\
             func (state *Local) b() { state.Set(ctx, input) }\n\
             func c() (state *Local) { state.Set(ctx, input); return }\n\
             func d() {\n\
             \tstate := Local{}\n\
             \tstate.Set(ctx, input)\n\
             }\n\
             func e() {\n\
             \tvar state Local\n\
             \tstate.Set(ctx, input)\n\
             }\n\
             func f() { for _, state := range all { state.Set(ctx, input) } }\n\
             func g() { if state, ok := x(); ok { state.Set(ctx, input) } }\n\
             func h() { for state := 0; ; { state.Set(ctx, input) } }\n\
             func i() { switch state := x.(type) { default: state.Set(ctx, input) } }\n\
             func j() { f := func(state Local) { state.Set(ctx, input) }; f() }\n\
             func k() { state.With(c).Set(ctx, input); state := 1; _ = state }\n\
             func l() { if x { state := 1; _ = state }; state.Set(ctx, input) }\n\
             func m() { for _, state = range all { state.Set(ctx, input) } }\n\
             func n() { state.Set(ctx, input) }\n\
             func o(state *Local) { state.With(c).Set(ctx, input) }\n\
             func p() { type state = Local; state.Set(&l, ctx, input) }\n\
             func q() { type state Local; state.Set(&l, ctx, input) }\n\
             func r() { state.Set(ctx, input); type state = Local }\n",
        )],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(19, "state::set", "state.With(c).Set"),
            row(20, "state::set", "state.Set"),
            row(21, "state::set", "state.Set"),
            row(22, "state::set", "state.Set"),
            row(26, "state::set", "state.Set"),
        ]
    );
}

/// An import path is the value of its string: its escapes are decoded.
#[test]
fn go_an_import_path_with_escapes_is_its_value() {
    let folder = worker(
        "go-escapes",
        &[(
            "main.go",
            "package main\n\
             import (\n\
             \t\"worker-clients/\\x73tate\"\n\
             \th \"worker-clients/iii\\u002dhttp\"\n\
             \to \"worker-clients/\\163tate\"\n\
             \tr `worker-clients/state`\n\
             )\n\
             func run() {\n\
             \tstate.Set(ctx, input)\n\
             \th.WebhookListenerStatus(ctx, input)\n\
             \to.Set(ctx, input)\n\
             \tr.Set(ctx, input)\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    assert_eq!(
        bound(&found),
        [
            row(9, "state::set", "state.Set"),
            row(
                10,
                "http::webhook-listener::status",
                "h.WebhookListenerStatus"
            ),
            row(11, "state::set", "o.Set"),
            row(12, "state::set", "r.Set"),
        ]
    );
}

/// A spec of a grouped `var` binds its name for the specs after it.
#[test]
fn go_a_spec_of_a_group_binds_for_the_specs_after_it() {
    let folder = worker(
        "go-group",
        &[(
            "main.go",
            "package main\n\
             import \"worker-clients/state\"\n\
             func a() {\n\
             \tvar (\n\
             \t\tstate = Local{}\n\
             \t\tresult = state.Set(ctx, input)\n\
             \t)\n\
             }\n\
             func b() {\n\
             \tvar (\n\
             \t\tresult = state.Set(ctx, input)\n\
             \t\tstate = Local{}\n\
             \t)\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    assert_eq!(bound(&found), [row(11, "state::set", "state.Set")]);
}

/// A local value with the name of a package is not the library: its
/// method `Set` is the local one, and the handler reaches it.
#[test]
fn go_a_shadowed_call_reaches_the_local_method() {
    let folder = worker(
        "go-shadow-reach",
        &[(
            "main.go",
            "package main\n\
             import \"worker-clients/state\"\n\
             type Local struct{}\n\
             func (l *Local) Set(ctx context.Context, input any) error {\n\
             \t_, err := client.III.Call(ctx, iii.CallRequest{FunctionID: \"audit::log\", Payload: input})\n\
             \treturn err\n\
             }\n\
             func main() {\n\
             \tclient.III.RegisterFunction(\"orders::save\", func(ctx context.Context, data json.RawMessage) (any, error) {\n\
             \t\tstate := &Local{}\n\
             \t\treturn nil, state.Set(ctx, data)\n\
             \t})\n\
             \tclient.III.RegisterFunction(\"orders::keep\", func(ctx context.Context, data json.RawMessage) (any, error) {\n\
             \t\treturn nil, state.Set(ctx, data)\n\
             \t})\n\
             }\n",
        )],
    );
    let found = scan(&folder, Some(&go())).expect("the scan");
    let owners: Vec<(Option<String>, Vec<String>)> = found
        .calls
        .iter()
        .map(|call| (call.target.clone(), call.functions.clone()))
        .collect();
    assert_eq!(
        owners,
        [
            (Some("audit::log".into()), vec!["orders::save".into()]),
            (Some("state::set".into()), vec!["orders::keep".into()]),
        ]
    );
}

// ---------------------------------------------------------------- The demo module

/// The demo module `workers` has the same rule as the library.
#[test]
fn a_local_name_hides_the_demo_module_too() {
    let bindings = names(&[
        (&["notes", "save"], "notes::save"),
        (&["Audit", "Log"], "audit::log"),
    ]);
    let js = worker(
        "demo-shadow-js",
        &[(
            "worker.ts",
            "import { notes } from './workers.ts'\n\
             function f(notes) { return notes.save({}) }\n\
             await notes.save({})\n",
        )],
    );
    let found = scan(&js, Some(&bindings)).expect("the scan");
    assert_eq!(bound(&found), [row(3, "notes::save", "notes.save")]);
    let go = worker(
        "demo-shadow-go",
        &[(
            "main.go",
            "package main\n\
             import \"stock/workers\"\n\
             func f(workers *Local) { workers.Audit.Log(ctx, input) }\n\
             func g() { workers.Audit.Log(ctx, input) }\n",
        )],
    );
    let found = scan(&go, Some(&bindings)).expect("the scan");
    assert_eq!(bound(&found), [row(4, "audit::log", "workers.Audit.Log")]);
}
