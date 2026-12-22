// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A value that holds code: a field, a part of an enum, a `static`, a name that
//! a handler takes from the code around it. The function that reaches it has the
//! effects of that code, or it is unread. It is never clean.
//!
//! In each case `save` calls `state::set`, and `w::run` calls `save` through a
//! held value.

use std::fs;
use std::path::Path;

use iii_fx_scan::{Scan, scan};

const COMMON: &str = "type Held = Arc<dyn Fn(In) -> Out + Send + Sync>;\n\
     fn save(x: In) -> Out { iii.call(CallRequest::new(\"state::set\", x)) }\n\
     fn nothing(x: In) -> Out { x }\n";

#[derive(Debug, PartialEq, Eq)]
enum Says {
    /// `w::run` has the call.
    Found,
    Unread,
    /// The scan loses the effect, and does not say so.
    Lost,
}
use Says::{Found, Unread};

fn scan_of(name: &str, main: &str, more: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-held-calls")
        .join(name);
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    let main = format!("{COMMON}{main}");
    for (file, text) in [("src/main.rs", main.as_str())].iter().chain(more) {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(&folder, None).expect("the scan")
}

fn calls(found: &Scan, target: &str, id: &str) -> bool {
    let mut calls = found.calls.iter();
    calls.any(|c| c.target.as_deref() == Some(target) && c.functions.iter().any(|f| f == id))
}

fn unread(found: &Scan, id: &str) -> bool {
    let mut unread = found.unread.iter();
    unread.any(|u| u.id.as_deref() == Some(id))
}

fn says(found: &Scan) -> Says {
    let id = "w::run";
    if unread(found, id) || !found.functions.contains_key(id) {
        Unread
    } else if calls(found, "state::set", id) {
        Found
    } else {
        Says::Lost
    }
}

fn check(cases: &[(&str, Says, &str)]) {
    let mut wrong = Vec::new();
    for (name, want, main) in cases {
        let found = says(&scan_of(&name.replace(' ', "-"), main, &[]));
        if found != *want {
            wrong.push(format!("{name}: {found:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `(self.f)(x)` and each other way to take the function out of the field.
#[test]
fn a_function_that_code_takes_out_of_a_field() {
    let body = |body: &str| {
        format!(
            "struct R {{ f: Held }}\n\
             impl R {{ fn run(&self, x: In) -> Out {{ {body} }} }}\n\
             fn retry(f: &Held, x: In) -> Out {{ f(x) }}\n\
             fn main() {{\n\
             \x20   let r = R {{ f: Arc::new(save) }};\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x)));\n\
             }}\n"
        )
    };
    let cases = [
        ("a clone", "let f = self.f.clone(); f(x)"),
        ("a reference", "let f = &self.f; f(x)"),
        ("a clone that is called", "(self.f.clone())(x)"),
        ("as_ref", "self.f.as_ref()(x)"),
        ("an argument", "retry(&self.f, x)"),
        ("a tuple", "let (f, n) = (self.f.clone(), 1); f(x)"),
        (
            "a closure",
            "std::iter::once(x).map(|x| { let f = &self.f; f(x) }).next()",
        ),
        ("a block", "let f = { let me = self; me.f.clone() }; f(x)"),
    ];
    let cases = cases.map(|(name, text)| (name, body(text)));
    let cases = cases
        .each_ref()
        .map(|(name, text)| (*name, Found, text.as_str()));
    check(&cases);
    check(&[
        ("a pattern", Unread, &body("let R { f, .. } = self; f(x)")),
        ("a macro", Unread, &body("join!(retry(&self.f, x))")),
    ]);
}

/// The shape of `SecretCache` in `llm-router`: the function goes in the field
/// with a method, in an `Option`.
#[test]
fn a_listener_that_can_be_missing() {
    let main = |listener: &str| {
        format!(
            "struct Cache {{ fetch: Held, listener: Option<Held> }}\n\
             impl Cache {{\n\
             \x20   fn new(fetch: Held) -> Self {{ Cache {{ fetch, listener: None }} }}\n\
             \x20   fn with_listener(mut self, listener: Held) -> Self {{ self.listener = Some(listener); self }}\n\
             \x20   fn ensure(&self, x: In) -> Out {{\n\
             \x20       let r = (self.fetch)(x);\n\
             \x20       if let Some(listener) = &self.listener {{ listener(x); }}\n\
             \x20       r\n\
             \x20   }}\n\
             }}\n\
             struct Pipe {{ cache: Arc<Cache> }}\n\
             impl Pipe {{ fn run(&self, x: In) -> Out {{ self.cache.ensure(x) }} }}\n\
             fn main() {{\n\
             \x20   let cache = Arc::new(Cache::new(Arc::new(nothing)){listener});\n\
             \x20   let pipe = Arc::new(Pipe {{ cache }});\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| pipe.run(x)));\n\
             }}\n"
        )
    };
    let with = main(".with_listener(Arc::new(save))");
    check(&[("a listener", Found, &with)]);
    // With `None` as its one value, the field holds no function.
    let without = main("").replace("self.listener = Some(listener); self", "self");
    let found = scan_of("no-listener", &without, &[]);
    assert!(!unread(&found, "w::run"), "{:?}", found.unread);
}

/// The id comes from a struct, and the handler uses another field of it.
#[test]
fn a_handler_that_takes_a_field_of_a_struct() {
    let handler = |handler: &str| {
        format!(
            "struct Spec {{ id: String, handler: Held }}\n\
             fn run(h: &Held, x: In) -> Out {{ h(x) }}\n\
             fn register(iii: &IIIClient, spec: Arc<Spec>) {{\n\
             \x20   iii.register_function(spec.id.clone(), RegisterFunction::new({handler}));\n\
             }}\n\
             fn main() {{ register(&iii, Arc::new(Spec {{ id: \"w::run\".into(), handler: Arc::new(save) }})); }}\n"
        )
    };
    let cases = [
        (
            "a field that is called",
            "move |x: In| (spec.handler.clone())(x)",
        ),
        (
            "a field in a variable",
            "move |x: In| { let h = &spec.handler; h(x) }",
        ),
        (
            "a field as an argument",
            "move |x: In| run(&spec.handler, x)",
        ),
    ];
    let cases = cases.map(|(name, text)| (name, handler(text)));
    let cases = cases
        .each_ref()
        .map(|(name, text)| (*name, Found, text.as_str()));
    check(&cases);
}

/// `h.call(x)`, with `h` of a type of another crate.
#[test]
fn a_type_of_another_crate_that_holds_a_function() {
    let main = |written: &str, value: &str| {
        format!(
            "struct Spec {{ id: String }}\n\
             fn register(iii: &IIIClient, spec: &Spec, h: {written}) {{\n\
             \x20   iii.register_function(spec.id.clone(), RegisterFunction::new(move |x: In| h.call(x)));\n\
             }}\n\
             fn main() {{ register(&iii, &Spec {{ id: \"w::run\".into() }}, {value}); }}\n"
        )
    };
    let cases = [
        (
            "a type",
            main("other_crate::Callback", "other_crate::Callback::new(save)"),
        ),
        (
            "a trait",
            main("Arc<dyn other_crate::Handler>", "Arc::new(save)"),
        ),
        (
            "a type in an Arc",
            main(
                "Arc<other_crate::Callback>",
                "Arc::new(other_crate::Callback::new(|x| save(x)))",
            ),
        ),
    ];
    let cases = cases
        .each_ref()
        .map(|(name, text)| (*name, Found, text.as_str()));
    check(&cases);
}

/// The other places of a function, and the values that the scan cannot follow.
#[test]
fn each_other_place_of_a_function() {
    let register = "iii.register_function(\"w::run\", RegisterFunction::new(run));";
    let start = format!("fn main() {{ {register} }}\n");
    let of_enum = "enum Cmd { Run { f: Held }, One(Held) }\n\
         fn main() { let cmd = Cmd::Run { f: Arc::new(save) };\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| match &cmd { Cmd::Run { f } => f(x), Cmd::One(f) => f(x) })); }\n";
    let of_static = format!(
        "static HOOK: fn(In) -> Out = save;\nfn run(x: In) -> Out {{ let hook = HOOK; hook(x) }}\n{start}"
    );
    let of_table = format!(
        "static HOOKS: [fn(In) -> Out; 1] = [save];\nfn run(x: In) -> Out {{ for hook in HOOKS {{ hook(x); }} }}\n{start}"
    );
    let that_changes = format!(
        "static HOOK: Mutex<Option<Held>> = Mutex::new(None);\nfn run(x: In) -> Out {{ let hook = HOOK.lock().unwrap().clone().unwrap(); hook(x) }}\nfn fill() {{ *HOOK.lock().unwrap() = Some(Arc::new(save)); }}\n{start}"
    );
    check(&[
        ("a part of an enum", Unread, of_enum),
        ("a static", Found, &of_static),
        ("a static table", Found, &of_table),
        ("a static that changes", Unread, &that_changes),
        (
            "a field that changes",
            Unread,
            "struct R { f: Mutex<Option<Held>> }\n\
             impl R { fn run(&self, x: In) { if let Some(f) = self.f.lock().unwrap().clone() { f(x) } } }\n\
             fn main() { let r = R { f: Mutex::new(Some(Arc::new(save))) };\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x))); }\n",
        ),
        (
            "a trait of functions",
            Unread,
            "trait Job { fn go(&self, x: In) -> Out; }\n\
             impl<F: Fn(In) -> Out> Job for F { fn go(&self, x: In) -> Out { self(x) } }\n\
             struct R { job: Box<dyn Job> }\n\
             fn main() { let r = R { job: Box::new(save) };\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.job.go(x))); }\n",
        ),
        (
            "a vector that a function fills",
            Unread,
            "fn fill(hs: &mut Vec<Held>) { hs.push(Arc::new(save)); }\n\
             fn each(hs: &[Held], x: In) { for h in hs { h(x); } }\n\
             fn main() { let mut hs = Vec::new(); fill(&mut hs);\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| each(&hs, x))); }\n",
        ),
        (
            "a handler that a macro changes",
            Unread,
            "macro_rules! pick { ($v:ident) => { $v = save; } }\n\
             fn main() { let mut h: fn(In) -> Out = nothing; pick!(h);\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| h(x))); }\n",
        ),
        (
            "a field of a type that the scan does not know",
            Unread,
            "fn main() { let spec = other_crate::load();\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| { let f = &spec.handler; f(x) })); }\n",
        ),
    ]);
}

/// With a glob of another crate and one of the worker, a name can be of the one
/// or of the other.
#[test]
fn a_name_that_two_globs_can_give() {
    let wrap = "pub fn wrapped(h: fn(In) -> Out) -> impl Fn(In) -> Out {\n\
         \x20   move |x| { iii.call(CallRequest::new(\"state::set\", 1)); h(x) }\n\
         }\n";
    let main = "use other_crate::*;\nuse crate::wrap::*;\nmod wrap;\n\
         fn main() { let w = wrapped(nothing);\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(w)); }\n";
    let found = scan_of("two-globs", main, &[("src/wrap.rs", wrap)]);
    assert_ne!(says(&found), Says::Lost, "{:?}", found.unread);
}

/// A `mod` in the tokens of a macro is code of the worker.
#[test]
fn a_module_in_a_macro_builds_the_value() {
    let main = "cfg_if! { if #[cfg(unix)] { mod load_test; } }\n\
         struct R { f: Held }\n\
         impl R { fn run(&self, x: In) -> Out { (self.f)(x) } }\n\
         fn main() { let other = R { f: Arc::new(nothing) }; let r = load_test::build();\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x))); }\n";
    let build = "pub fn build() -> crate::R { crate::R { f: Arc::new(crate::save) } }\n";
    let found = scan_of("macro-mod", main, &[("src/load_test.rs", build)]);
    assert_eq!(says(&found), Found, "{:?}", found.unread);
}

/// The code outside the macro names that module.
#[test]
fn a_module_in_a_macro_is_a_module_of_the_worker() {
    let main = "cfg_if! { if #[cfg(unix)] { mod unix; } }\n\
         fn run(x: In) -> Out { unix::go(x) }\n\
         fn main() { iii.register_function(\"w::run\", RegisterFunction::new(run)); }\n";
    let unix = "pub fn go(x: In) -> Out { crate::save(x) }\n";
    let found = scan_of("macro-mod-call", main, &[("src/unix.rs", unix)]);
    assert_eq!(says(&found), Found, "{:?}", found.unread);
}

/// A handler that takes a struct of the worker has only the functions of the
/// fields that its code reads: `storage::getObject` does not read a secret.
#[test]
fn a_struct_that_a_handler_takes_gives_only_what_the_handler_reads() {
    let main = "struct Secrets { fetch: Held, known: u8 }\n\
         impl Secrets {\n\
         \x20   fn new(fetch: Held) -> Self { Secrets { fetch, known: 1 } }\n\
         \x20   fn known(&self) -> u8 { self.known }\n\
         \x20   fn read(&self, x: In) -> Out { (self.fetch)(x) }\n\
         }\n\
         fn installed() -> Arc<Secrets> { Arc::new(Secrets::new(Arc::new(save))) }\n\
         fn main() {\n\
         \x20   let secrets = Arc::new(Secrets::new(Arc::new(save)));\n\
         \x20   let (a, b, c) = (secrets.clone(), secrets.clone(), installed());\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| a.read(x)));\n\
         \x20   let secrets = b;\n\
         \x20   iii.register_function(\"w::known\", RegisterFunction::new(move |x: In| secrets.known()));\n\
         \x20   let other = installed();\n\
         \x20   iii.register_function(\"w::other\", RegisterFunction::new(move |x: In| other.known()));\n\
         }\n";
    let found = scan_of("a-struct", main, &[]);
    assert_eq!(says(&found), Found, "{:?}", found.unread);
    for id in ["w::known", "w::other"] {
        assert!(!unread(&found, id), "{id}: {:?}", found.unread);
        assert!(!calls(&found, "state::set", id), "{id}");
    }
}
