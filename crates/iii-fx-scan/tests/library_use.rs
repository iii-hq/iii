// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `state::set(x)` is a call of the library `worker_clients` or of a module of
//! the worker: the `use` that rustc sees at the call says which one.
//!
//! The worker of each test has the function `w::run`, and a module `state`
//! whose `set` calls `db::write`.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Bindings, scan};

const START: &str = "fn main() {\n\
    \x20   iii.register_function(\"w::run\", RegisterFunction::new(run));\n\
    }\n";

const STATE: &str = "pub fn set(x: In) -> Out {\n\
    \x20   iii.call(CallRequest::new(\"db::write\", x))\n\
    }\n";

/// The library `worker_clients` of `iii compose`.
const LIBRARY: &str = "state::set";
/// The module `state` of the worker.
const OWN: &str = "db::write";

/// The mark of a function that the scan cannot read in full.
const UNREAD: &str = "unread";

/// The tests run at the same time: each scan has its own folder.
static SCANS: AtomicUsize = AtomicUsize::new(0);

/// The ids that `w::run` calls, and [`UNREAD`]. `main`: `src/main.rs`; with no
/// `fn main`, the function `run` is the handler.
fn run(name: &str, main: &str, more: &[(&str, &str)]) -> Vec<String> {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-library-use")
        .join(format!("{}-{name}", SCANS.fetch_add(1, Relaxed)));
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    let start = if main.contains("fn main()") {
        ""
    } else {
        START
    };
    let main = format!("{main}{start}");
    let files = [("src/main.rs", main.as_str()), ("src/state.rs", STATE)];
    for (file, text) in files.iter().chain(more) {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    let bindings: Bindings = [
        (vec!["state".to_string(), "set".to_string()], LIBRARY.into()),
        (
            vec!["state".to_string(), "get".to_string()],
            "state::get".into(),
        ),
        (
            vec!["queue".to_string(), "push".to_string()],
            "queue::push".into(),
        ),
    ]
    .into();
    let found = scan(&folder, Some(&bindings)).expect("the scan");
    let id = "w::run".to_string();
    assert!(found.functions.contains_key(&id), "{name}: no w::run");
    let calls = found.calls.iter().filter(|c| c.functions.contains(&id));
    let mut ids: Vec<String> = calls.filter_map(|c| c.target.clone()).collect();
    ids.sort();
    ids.dedup();
    if found.unread.iter().any(|u| u.id.as_ref() == Some(&id)) {
        ids.push(UNREAD.to_string());
    }
    ids
}

/// One file: (name, code, the ids).
fn each(cases: &[(&str, &str, &[&str])]) {
    let mut wrong = Vec::new();
    for (name, main, want) in cases {
        let ids = run(&name.replace(' ', "-"), main, &[]);
        if ids != *want {
            wrong.push(format!("{name}: {ids:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_name_that_a_use_or_an_item_gives_is_before_a_glob() {
    each(&[
        (
            "own use and library glob",
            "mod state;\n\
             mod inner { use worker_clients::*; use crate::state; pub fn go(x: In) { state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN],
        ),
        (
            "own module and library glob",
            "mod state;\n\
             use worker_clients::*;\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[OWN],
        ),
        (
            "library use and own glob",
            "mod state;\n\
             mod inner { use crate::*; use worker_clients::state; pub fn go(x: In) { state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "own function and library glob",
            "mod state;\n\
             use worker_clients::state::*;\n\
             fn set(x: In) -> Out { crate::state::set(x) }\n\
             fn run(x: In) -> Out { set(x) }\n",
            &[OWN],
        ),
        (
            "library glob alone",
            "use worker_clients::*;\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[LIBRARY],
        ),
        (
            "library glob with a glob of another crate",
            "use iii_sdk::*;\n\
             use worker_clients::*;\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[LIBRARY],
        ),
        (
            "a function and a module have two names",
            "mod state;\n\
             mod names { pub fn state() {} }\n\
             use names::state;\n\
             use worker_clients::*;\n\
             fn run(x: In) -> Out { state(); state::set(x) }\n",
            &[OWN],
        ),
    ]);
}

#[test]
fn a_child_module_has_its_own_names() {
    each(&[
        (
            "glob in the parent and a use in the child",
            "mod state;\n\
             mod outer {\n\
             \x20   use worker_clients::*;\n\
             \x20   pub mod inner { use super::*; use crate::state; pub fn go(x: In) { state::set(x) } }\n\
             }\n\
             fn run(x: In) -> Out { outer::inner::go(x) }\n",
            &[OWN],
        ),
        (
            "glob in the parent",
            "mod state;\n\
             mod outer {\n\
             \x20   use worker_clients::*;\n\
             \x20   pub mod inner { use super::*; pub fn go(x: In) { state::set(x) } }\n\
             }\n\
             fn run(x: In) -> Out { outer::inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "a use in a module is not in the file",
            "mod state;\n\
             mod other { use worker_clients::state; pub fn go(x: In) { state::get(x) } }\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[OWN],
        ),
        (
            "a use in the file is not in a module",
            "use worker_clients::state;\n\
             mod inner { mod state { pub fn set(x: In) { iii.call(CallRequest::new(\"db::write\", x)) } }\n\
             \x20   pub fn go(x: In) { state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN],
        ),
    ]);
}

#[test]
fn a_use_with_another_name() {
    each(&[
        (
            "own module as",
            "mod state;\n\
             mod inner { use worker_clients::*; use crate::state as store; pub fn go(x: In) { store::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN],
        ),
        (
            "library module as",
            "mod state;\n\
             use worker_clients::state as store;\n\
             fn run(x: In) -> Out { store::set(x) }\n",
            &[LIBRARY],
        ),
        (
            "library as, and then a module of it",
            "use worker_clients as clients;\n\
             use clients::state;\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[LIBRARY],
        ),
        (
            "extern crate as",
            "extern crate worker_clients as clients;\n\
             mod inner { pub fn go(x: In) { clients::state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "another library module with the name of the own one",
            "mod state;\n\
             mod inner { use worker_clients::queue as state; use crate::state as queue;\n\
             \x20   pub fn go(x: In) { queue::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN],
        ),
    ]);
}

#[test]
fn a_nested_use() {
    each(&[
        (
            "glob and name",
            "mod state;\n\
             mod inner { use worker_clients::{queue::*, state}; pub fn go(x: In) { push(x); state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &["queue::push", LIBRARY],
        ),
        (
            "own names in a list with a glob of the library",
            "mod state;\n\
             mod inner { use {worker_clients::*, crate::{state::{self}, other}}; pub fn go(x: In) { state::set(x) } }\n\
             mod other {}\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN],
        ),
    ]);
}

#[test]
fn a_path_from_self_super_and_crate() {
    each(&[
        (
            "self has the use of the module",
            "mod state;\n\
             mod inner { use worker_clients::state; pub fn go(x: In) { self::state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "super has the own module",
            "mod state;\n\
             mod inner { use worker_clients::*; pub fn go(x: In) { super::state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN],
        ),
        (
            "super has the library",
            "mod outer {\n\
             \x20   use worker_clients::state;\n\
             \x20   pub mod inner { pub fn go(x: In) { super::state::set(x) } }\n\
             }\n\
             fn run(x: In) -> Out { outer::inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "crate has the own module",
            "mod state;\n\
             mod inner { use worker_clients::state; pub fn go(x: In) { crate::state::set(x); state::get(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN, "state::get"],
        ),
    ]);
    // `super` of a file is the file with its `mod`.
    let inner = "use super::state;\npub fn go(x: In) { state::set(x) }\n";
    let run_inner = "fn run(x: In) -> Out { inner::go(x) }\n";
    let own = format!("mod state;\nmod inner;\n{run_inner}");
    assert_eq!(run("super-own", &own, &[("src/inner.rs", inner)]), [OWN]);
    let library = format!("use worker_clients::state;\nmod inner;\n{run_inner}");
    assert_eq!(
        run("super-library", &library, &[("src/inner.rs", inner)]),
        [LIBRARY]
    );
}

#[test]
fn a_use_in_a_function_is_in_its_body_only() {
    each(&[
        (
            "library in another function",
            "mod state;\n\
             fn other(x: In) { use worker_clients::state; state::get(x) }\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[OWN],
        ),
        (
            "library glob in another function",
            "mod state;\n\
             fn other(x: In) { use worker_clients::*; state::get(x) }\n\
             fn run(x: In) -> Out { state::set(x) }\n",
            &[OWN],
        ),
        (
            "own use in another function",
            "mod state;\n\
             mod inner {\n\
             \x20   use worker_clients::state;\n\
             \x20   fn other(x: In) { use crate::state; state::get(x) }\n\
             \x20   pub fn go(x: In) { state::set(x) }\n\
             }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "library in the function",
            "mod state;\n\
             fn run(x: In) -> Out { use worker_clients::state; state::set(x) }\n",
            &[LIBRARY],
        ),
        (
            "a glob in the function is before a use of the file",
            "mod state;\n\
             mod inner { use crate::state; pub fn go(x: In) { use worker_clients::*; state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "a use in the function is before its parameter",
            "fn run(set: In) -> Out { use worker_clients::state::set; set(1) }\n",
            &[LIBRARY],
        ),
    ]);
}

#[test]
fn a_module_of_the_worker_can_give_the_library_again() {
    let run_in = |name: &str, main: &str, clients: &str| {
        let clients = [("src/clients.rs", clients)];
        run(name, &format!("mod clients;\nmod state;\n{main}"), &clients)
    };
    let module = "pub use worker_clients::state;\n";
    for (name, main) in [
        (
            "again-use",
            "mod inner { use crate::clients::state; pub fn go(x: In) { state::set(x) } }\nfn run(x: In) -> Out { inner::go(x) }\n",
        ),
        (
            "again-glob",
            "mod inner { use crate::clients::*; pub fn go(x: In) { state::set(x) } }\nfn run(x: In) -> Out { inner::go(x) }\n",
        ),
        (
            "again-path",
            "fn run(x: In) -> Out { crate::clients::state::set(x) }\n",
        ),
        (
            "again-relative",
            "fn run(x: In) -> Out { clients::state::set(x) }\n",
        ),
    ] {
        assert_eq!(run_in(name, main, module), [LIBRARY], "{name}");
        // The same with each name of the library.
        let all = run_in(&format!("{name}-all"), main, "pub use worker_clients::*;\n");
        assert_eq!(all, [LIBRARY], "{name}, a glob");
        // The module gives its own `state`.
        let own = "use worker_clients::*;\npub use crate::state;\n";
        assert_eq!(
            run_in(&format!("{name}-own"), main, own),
            [OWN],
            "{name}, own"
        );
    }
    // With another name.
    let main = "fn run(x: In) -> Out { clients::put(x) }\n";
    let put = "pub use worker_clients::state::set as put;\n";
    assert_eq!(run_in("again-as", main, put), [LIBRARY]);
}

#[test]
fn two_ways_that_are_possible_are_both_read() {
    each(&[
        (
            "cfg",
            "mod state;\n\
             mod inner {\n\
             \x20   #[cfg(feature = \"a\")] use worker_clients::state;\n\
             \x20   #[cfg(not(feature = \"a\"))] use crate::state;\n\
             \x20   pub fn go(x: In) { state::set(x) }\n\
             }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN, LIBRARY],
        ),
        (
            "two globs",
            "mod state;\n\
             mod inner { use worker_clients::*; use crate::*; pub fn go(x: In) { state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN, LIBRARY],
        ),
        (
            "a use in a macro",
            "mod state;\n\
             mod inner {\n\
             \x20   cfg_if! { if #[cfg(unix)] { use worker_clients::state; } else { use crate::state; } }\n\
             \x20   pub fn go(x: In) { state::set(x) }\n\
             }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN, LIBRARY],
        ),
        (
            "an own use in a macro and a library glob",
            "mod state;\n\
             mod inner {\n\
             \x20   use worker_clients::*;\n\
             \x20   cfg_if! { if #[cfg(unix)] { use crate::state; } }\n\
             \x20   pub fn go(x: In) { state::set(x) }\n\
             }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN, LIBRARY],
        ),
    ]);
}

/// A name that only some builds have does not hide the library.
#[test]
fn a_name_under_a_cfg() {
    let set = "pub fn set(x: In) -> Out { iii.call(CallRequest::new(\"db::write\", x)) }";
    let go = "fn run(x: In) -> Out { state::set(x) }\n";
    let module = format!("use worker_clients::*;\n#[cfg(windows)]\nmod state {{ {set} }}\n{go}");
    let file = format!("use worker_clients::*;\n#[cfg(feature = \"own\")]\nmod state;\n{go}");
    let in_macro =
        format!("use worker_clients::*;\ncfg_if! {{ if #[cfg(unix)] {{ mod state; }} }}\n{go}");
    let body = format!(
        "use worker_clients::state::set;\nfn run(x: In) -> Out {{ #[cfg(windows)] {set} set(x) }}\n"
    );
    let of_tests = format!(
        "use worker_clients::*;\n#[cfg(test)]\nuse crate::own as state;\n#[cfg(test)]\nmod own {{ {set} }}\n{go}"
    );
    let module_of_tests =
        format!("use worker_clients::*;\n#[cfg(test)]\nmod state {{ {set} }}\n{go}");
    let library_of_tests = format!("mod state;\n#[cfg(test)]\nuse worker_clients::state;\n{go}");
    each(&[
        ("a module", &module, &[OWN, LIBRARY]),
        ("a module file", &file, &[OWN, LIBRARY]),
        ("a module in a macro", &in_macro, &[OWN, LIBRARY]),
        ("a function of a body", &body, &[OWN, LIBRARY]),
        (
            "a use",
            "mod state;\n\
             mod inner {\n\
             \x20   use worker_clients::*;\n\
             \x20   #[cfg(windows)] use crate::state;\n\
             \x20   pub fn go(x: In) { state::set(x) }\n\
             }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[OWN, LIBRARY],
        ),
        (
            "a use of the library in a body",
            "mod state;\n\
             use state::set;\n\
             fn run(x: In) -> Out { #[cfg(windows)] use worker_clients::state::set; set(x) }\n",
            &[OWN, LIBRARY],
        ),
        ("a use for the tests", &of_tests, &[LIBRARY]),
        ("a module for the tests", &module_of_tests, &[LIBRARY]),
        ("the library for the tests", &library_of_tests, &[OWN]),
    ]);
}

/// Each limit of the search leaves a mark.
#[test]
fn a_name_far_away() {
    let start = "use worker_clients::state;\nfn run(x: In) -> Out { m::go(x) }\n";
    let go = "pub fn go(x: In) { state::set(x) }".to_string();
    // `use super::*` in each of `levels` modules.
    let nested = |levels: usize| {
        let inner = (1..levels).fold(go.clone(), |inner, _| {
            format!("pub use m::go; mod m {{ use super::*; {inner} }}")
        });
        format!("{start}mod m {{ use super::*; {inner} }}\n")
    };
    // `pub use <next module>::<what>;`
    let chain = |levels: usize, what: &str| {
        let modules: String = (1..levels)
            .map(|at| format!("mod p{at} {{ pub use crate::p{}::{what}; }}\n", at + 1))
            .collect();
        format!(
            "{modules}mod p{levels} {{ pub use worker_clients::{what}; }}\n\
             mod m {{ use crate::p1::{what}; {go} }}\n\
             fn run(x: In) -> Out {{ m::go(x) }}\n"
        )
    };
    for levels in [1, 4, 5, 6, 9] {
        let found = run(&format!("nested-{levels}"), &nested(levels), &[]);
        assert_eq!(found, [LIBRARY], "{levels} nested modules");
        for what in ["*", "state"] {
            let name = format!("chain-{levels}-{}", what.replace('*', "all"));
            let found = run(&name, &chain(levels, what), &[]);
            assert_eq!(found, [LIBRARY], "{levels} times `pub use ..::{what}`");
        }
    }
    let far = run("chain-far", &chain(200, "*"), &[]);
    assert_eq!(far, [UNREAD]);
    // The mark stays when another build gives the library.
    let main = chain(200, "state").replace(
        "mod m { use crate::p1::state;",
        "mod m { #[cfg(windows)] use crate::p1::state; #[cfg(unix)] use worker_clients::state;",
    );
    assert_eq!(run("chain-far-and-near", &main, &[]), [LIBRARY, UNREAD]);
    // Globs that the scan cannot follow: it stops, and the function has the mark.
    let globs: String = (0..12).map(|at| format!("use other_{at}::*;\n")).collect();
    let main =
        format!("{globs}use worker_clients::queue;\nfn run(x: In) -> Out {{ state::set(x) }}\n");
    let many = run("many-globs", &main, &[]);
    assert!(many.is_empty() || many == [UNREAD], "{many:?}");
}

/// The tests have another `use`, also in a macro.
#[test]
fn a_macro_of_the_tests() {
    let main = "mod state;\nmod own { pub use crate::state; }\nuse own::*;\n\
         #[cfg(test)]\ncfg_if! { if #[cfg(unix)] { use worker_clients::state; } }\n\
         fn run(x: In) -> Out { state::set(x) }\n";
    assert_eq!(run("test-macro", main, &[]), [OWN]);
    let renamed = "mod state;\nmod own { pub use crate::state as store; }\nuse own::*;\n\
         #[cfg(test)]\ncfg_if! { if #[cfg(unix)] { use worker_clients::state as store; } }\n\
         fn run(x: In) -> Out { store::set(x) }\n";
    assert_eq!(run("test-macro-renamed", renamed, &[]), [OWN]);
}

/// A function of the library that the code does not call by its name.
#[test]
fn the_library_as_a_value() {
    let cases = [
        (
            "an argument",
            "xs.into_iter().map(worker_clients::state::set)",
        ),
        (
            "a name",
            "{ use worker_clients::state::set; retry(set, x) }",
        ),
        ("in parentheses", "(worker_clients::state::set)(x)"),
        ("a variable", "let f = worker_clients::state::set; f(x)"),
        (
            "a field",
            "let k = K { f: worker_clients::state::set }; (k.f)(x)",
        ),
        (
            "a client",
            "let c = worker_clients::with_client(&other); c.state().set(x)",
        ),
        (
            "a macro",
            "tokio::join!(worker_clients::state::set(x), other(x))",
        ),
        (
            "a macro with a short name",
            "{ use worker_clients::state; vec![state::set(x)] }",
        ),
    ];
    for (name, body) in cases {
        let main = format!("fn run(x: In) -> Out {{ {body} }}\n");
        let found = run(&format!("value-{}", name.replace(' ', "-")), &main, &[]);
        assert!(
            found == [LIBRARY] || found.contains(&UNREAD.to_string()),
            "{name}: {found:?}"
        );
    }
    each(&[
        (
            "type arguments",
            "fn run(x: In) -> Out { worker_clients::state::set::<Order>(x) }\n",
            &[LIBRARY],
        ),
        (
            "a name of the worker in a macro",
            "mod state;\n\
             fn other() { worker_clients::queue::push(1) }\n\
             fn run(x: In) -> Out { tokio::join!(state::set(x)) }\n",
            &[OWN],
        ),
    ]);
}

/// `main` makes a client of the library, and the handler uses it.
#[test]
fn a_client_that_the_code_keeps() {
    let handler = |code: &str, handler: &str| {
        format!(
            "use worker_clients::with_client;\n\
             fn main() {{ {code}\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new({handler})); }}\n"
        )
    };
    let svc = |field: &str, call: &str| {
        let main = handler(
            &format!("let svc = Svc {{ c: {field} }};"),
            "move |x| svc.go(x)",
        );
        format!(
            "struct Svc {{ c: C }}\nimpl Svc {{ fn go(&self, x: In) -> Out {{ {call} }} }}\n{main}"
        )
    };
    let go = |code: &str| {
        let main = handler("let c = with_client(&o);", "move |x| go(&c, x)");
        format!("fn go(c: &With, x: In) -> Out {{ {code} }}\n{main}")
    };
    let c = "let c = with_client(&o);";
    let s = "let s = with_client(&o).state();";
    let followed = [
        ("a variable", handler(c, "move |x| c.state().set(x)")),
        ("a module in a variable", handler(s, "move |x| s.set(x)")),
        (
            "a clone",
            handler(
                "let c = Arc::new(with_client(&o));",
                "move |x| { let c = c.clone(); async move { c.state().set(x).await } }",
            ),
        ),
        (
            "a clone of a module",
            handler(
                s,
                "move |x| { let s = s.clone(); async move { s.set(x).await } }",
            ),
        ),
        ("a field", svc("with_client(&o)", "self.c.state().set(x)")),
        (
            "a field, in two steps",
            svc("with_client(&o)", "let s = self.c.state(); s.set(x)"),
        ),
        ("a parameter", go("c.state().set(x)")),
        ("a macro", go("tokio::join!(c.state().set(x), other(x))")),
        (
            "a module in a macro",
            go("let s = c.state(); tokio::join!(s.set(x))"),
        ),
        (
            "a macro in a macro",
            "fn run(x: In) -> Out { join!(worker_clients::with_client(&o).state().set(x)) }\n"
                .into(),
        ),
        (
            "a function that gives it",
            "fn client() -> With { worker_clients::with_client(&o) }\n\
             fn run(x: In) -> Out { client().state().set(x) }\n"
                .into(),
        ),
        (
            "a static",
            "static C: LazyLock<With> = LazyLock::new(|| worker_clients::with_client(&o));\n\
             fn run(x: In) -> Out { C.state().set(x) }\n"
                .into(),
        ),
        (
            "a path of the type",
            handler(
                c,
                "move |x| worker_clients::state::With::set(&c.state(), x)",
            ),
        ),
        (
            "a use of the type",
            handler(
                c,
                "move |x| { use worker_clients::state::With; With::set(&c.state(), x) }",
            ),
        ),
        (
            "a variable of some builds",
            handler(&format!("#[cfg(unix)]\n{c}"), "move |x| c.state().set(x)"),
        ),
        (
            "type arguments in a macro",
            go("join!(c.state().set::<Order>(x))"),
        ),
        (
            "a file with two readings",
            "use worker_clients::*;\n#[cfg(windows)]\nfn with_client(o: O) -> With { With }\n\
             fn client() -> With { with_client(&o) }\n\
             fn run(x: In) -> Out { client().state().set(x) }\n"
                .into(),
        ),
    ];
    for (name, main) in &followed {
        assert_eq!(
            run(&name.replace([' ', ','], "-"), main, &[]),
            [LIBRARY],
            "{name}"
        );
    }
    let kept = [
        (
            "a module in a field",
            svc("with_client(&o).state()", "self.c.set(x)"),
        ),
        (
            "a module in a pair",
            handler(
                "let (s, n) = (with_client(&o).state(), 1);",
                "move |x| s.set(x)",
            ),
        ),
    ];
    for (name, main) in &kept {
        let found = run(&name.replace(' ', "-"), main, &[]);
        assert!(
            found == [LIBRARY] || found.contains(&UNREAD.to_string()),
            "{name}: {found:?}"
        );
    }
    // Code that has no client of the library.
    let none: [&str; 0] = [];
    let other = "worker_clients::queue::push(1);";
    for (name, main) in [
        (
            "an own method",
            handler(c, "move |x| { c.queue(); names.set(x) }"),
        ),
        (
            "a method with its variable",
            handler(s, "move |x| { names.get(x) }"),
        ),
        ("no client", handler(other, "move |x| other.state().set(x)")),
    ] {
        assert_eq!(run(&name.replace(' ', "-"), &main, &[]), none, "{name}");
    }
}

#[test]
fn a_name_that_comes_through_more_than_one_use() {
    each(&[
        (
            "a module of the library through a glob",
            "mod prelude { pub use worker_clients as clients; }\n\
             mod inner { use crate::prelude::*; use clients::*; pub fn go(x: In) { state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            &[LIBRARY],
        ),
        (
            "super of super",
            "mod state;\n\
             mod a { use worker_clients::state; pub mod b { pub mod c {\n\
             \x20   pub fn go(x: In) { super::super::super::state::set(x) }\n\
             \x20   pub fn get(x: In) { super::super::state::get(x) }\n\
             } } }\n\
             fn run(x: In) -> Out { a::b::c::go(x); a::b::c::get(x) }\n",
            &[OWN, "state::get"],
        ),
        (
            "two modules that import each other",
            "mod a { pub use crate::b::*; pub use worker_clients::*; }\n\
             mod b { pub use crate::a::*; }\n\
             fn run(x: In) -> Out { b::state::set(x) }\n",
            &[LIBRARY],
        ),
        (
            "a private glob is not in another module",
            "mod state;\n\
             mod a { use worker_clients::*; pub fn f(x: In) { state::get(x) } }\n\
             mod inner { use crate::state; pub fn go(x: In) { use crate::a::*; state::set(x) } }\n\
             fn run(x: In) -> Out { inner::go(x) }\n",
            // The scan is not sure who sees a private name: it takes the two.
            &[OWN, LIBRARY],
        ),
    ]);
}

/// The module `workers` of the generator, and one that the worker wrote.
#[test]
fn a_module_with_the_name_workers() {
    let main = "mod workers;\nfn run(x: In) -> Out { crate::workers::state::set(x) }\n";
    let generated = "// iii:generated\npub mod state { pub fn set(x: In) {} }\n";
    let written = "pub mod state {\n\
         \x20   pub fn set(x: In) { iii.call(CallRequest::new(\"db::write\", x)) }\n\
         }\n";
    let run = |name: &str, text: &str| run(name, main, &[("src/workers.rs", text)]);
    assert_eq!(run("workers-generated", generated), [LIBRARY]);
    assert_eq!(run("workers-written", written), [OWN]);
}

#[test]
fn the_client_of_the_library_has_the_same_rules() {
    each(&[
        (
            "own with_client and library glob",
            "use worker_clients::*;\n\
             fn with_client(c: C) -> Own { Own }\n\
             impl Own { fn state(self) -> Own { self } fn set(self, x: In) { iii.call(CallRequest::new(\"db::write\", x)) } }\n\
             fn run(x: In) -> Out { with_client(c).state().set(x) }\n",
            &[OWN],
        ),
        (
            "library with_client",
            "use worker_clients::with_client;\n\
             fn run(x: In) -> Out { with_client(&c).state().set(x) }\n",
            &[LIBRARY],
        ),
        (
            "library with_client in another function",
            "fn other() { use worker_clients::with_client; }\n\
             fn with_client(c: C) -> Own { Own }\n\
             impl Own { fn state(self) -> Own { self } fn set(self, x: In) { iii.call(CallRequest::new(\"db::write\", x)) } }\n\
             fn run(x: In) -> Out { with_client(c).state().set(x) }\n",
            &[OWN],
        ),
    ]);
}
