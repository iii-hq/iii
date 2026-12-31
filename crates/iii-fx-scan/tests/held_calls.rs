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
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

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

/// The tests run at the same time: each scan has its own folder.
static SCANS: AtomicUsize = AtomicUsize::new(0);

fn scan_of(name: &str, main: &str, more: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-held-calls")
        .join(format!("{}-{name}", SCANS.fetch_add(1, Relaxed)));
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

/// `struct K<F> { f: F }`: only the `impl` says that `F` is a function.
#[test]
fn a_field_with_the_type_of_a_parameter() {
    let main = |imp: &str, value: &str| {
        format!(
            "{imp}\n\
             fn call<G: Fn(In) -> Out>(g: &G, x: In) -> Out {{ g(x) }}\n\
             fn make() -> impl Fn(In) -> Out {{ move |x| save(x) }}\n\
             fn main() {{ let k = {value};\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| k.run(x))); }}\n"
        )
    };
    let of_impl = "struct K<F> { f: F }\n\
         impl<F: Fn(In) -> Out> K<F> {\n\
         \x20   fn new(f: F) -> Self { K { f } }\n\
         \x20   fn run(&self, x: In) -> Out { call(&self.f, x) }\n\
         }";
    let of_where = "struct K<F> { f: F }\n\
         impl<F> K<F> where F: Fn(In) -> Out { fn run(&self, x: In) -> Out { call(&self.f, x) } }";
    let of_method = "struct K<F> { f: F }\n\
         impl<T> K<T> { fn run(&self, x: In) -> Out where T: Fn(In) -> Out { call(&self.f, x) } }";
    let of_trait = "trait Sink { fn put(&self, x: In) -> Out; }\n\
         impl<F: Fn(In) -> Out> Sink for F { fn put(&self, x: In) -> Out { self(x) } }\n\
         struct K<S> { f: S }\n\
         impl<S: Sink> K<S> { fn run(&self, x: In) -> Out { self.f.put(x) } }";
    let cases = [
        ("a name", Found, main(of_impl, "K { f: save }")),
        (
            "a function that gives it",
            Found,
            main(of_impl, "K { f: make() }"),
        ),
        ("new", Found, main(of_impl, "K::new(make())")),
        ("where", Found, main(of_where, "K { f: make() }")),
        (
            "the where of a method",
            Found,
            main(of_method, "K { f: make() }"),
        ),
        (
            "a function of another crate",
            Unread,
            main(of_impl, "K { f: other::wrap(save) }"),
        ),
        ("a trait", Unread, main(of_trait, "K { f: other::load() }")),
    ];
    for (name, want, text) in cases {
        let name = format!("parameter: {name}");
        let found = scan_of(&name.replace([' ', ':'], "-"), &text, &[]);
        let says = says(&found);
        assert!(says == want || says == Unread, "{name}: {says:?}");
    }
    // A trait of a function in a type that is not of the worker.
    for (written, body, value) in [
        ("Option<F>", "if let Some(f) = self { f(x) }", "Some(save)"),
        ("(F, u8)", "let (f, _) = self; f(x)", "(save, 1)"),
    ] {
        let text = format!(
            "trait Job {{ fn go(&self, x: In) -> Out; }}\n\
             impl<F: Fn(In) -> Out> Job for {written} {{ fn go(&self, x: In) -> Out {{ {body} }} }}\n\
             struct R {{ job: Box<dyn Job> }}\n\
             impl R {{ fn run(&self, x: In) -> Out {{ self.job.go(x) }} }}\n\
             fn main() {{ let r = R {{ job: Box::new({value}) }};\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x))); }}\n"
        );
        let found = scan_of("parameter-of-another-type", &text, &[]);
        assert_ne!(says(&found), Says::Lost, "{written}");
    }
    // Data in the same struct is not a function.
    let data = "struct Page<T> { items: Vec<T> }\n\
         impl<T: Clone> Page<T> { fn run(&self, x: In) -> Out { first(&self.items) } }\n\
         fn main() { let k = Page { items: vec![1] };\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| k.run(x))); }\n";
    let found = scan_of("parameter-data", data, &[]);
    assert!(!unread(&found, "w::run"), "{:?}", found.unread);
    // A trait that functions have, and that a struct with a parameter has too.
    let data = "trait Job { fn go(&self); }\n\
         impl<F: Fn()> Job for F { fn go(&self) { self() } }\n\
         impl<T: Clone + Copy> Job for Page<T> { fn go(&self) {} }\n\
         struct Page<T> { items: Vec<T> }\n\
         struct List<T: Clone> { items: Vec<T> }\n\
         impl<T: Clone> List<T> { fn run(&self, x: In) -> Out { first(&self.items) } }\n\
         fn main() { let k = List { items: vec![1] };\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| k.run(x))); }\n";
    let found = scan_of("parameter-data-trait", data, &[]);
    assert!(!unread(&found, "w::run"), "{:?}", found.unread);
}

/// The name of a function as the value of an expression.
#[test]
fn a_name_that_an_expression_gives() {
    let main = |code: &str| {
        format!(
            "{code}\nfn main() {{ iii.register_function(\"w::run\", RegisterFunction::new(run)); }}\n"
        )
    };
    let cases = [
        (
            "a match",
            "fn run(x: In) -> Out { let f = match x { 1 => save, _ => nothing }; f(x) }",
        ),
        (
            "an if",
            "fn run(x: In) -> Out { let f = if x { save } else { nothing }; f(x) }",
        ),
        (
            "an array",
            "fn run(x: In) -> Out { for f in [save, nothing] { f(x); } }",
        ),
        (
            "a pair",
            "fn run(x: In) -> Out { for (n, f) in [(\"a\", save as fn(In) -> Out)] { f(x); } }",
        ),
        (
            "the end of a function",
            "fn pick(x: In) -> fn(In) -> Out { save }\nfn run(x: In) -> Out { pick(x)(x) }",
        ),
        (
            "a return",
            "fn pick(x: In) -> fn(In) -> Out { return save; }\nfn run(x: In) -> Out { pick(x)(x) }",
        ),
        (
            "a variable that has the name after it",
            "fn go(f: Held, x: In) -> Out { f(x) }\n\
             fn run(x: In) -> Out { let save = Arc::new(save); go(save, x) }",
        ),
        (
            "a variable of another block",
            "fn go(f: fn(In) -> Out, x: In) -> Out { f(x) }\n\
             fn run(x: In) -> Out { { let save = 1; } go(save, x) }",
        ),
        (
            "a function of a block",
            "fn run(x: In) -> Out { fn inner(x: In) -> Out { save(x) } let f = [inner]; f[0](x) }",
        ),
        (
            "a loop",
            "fn run(x: In) -> Out { let f = loop { break save; }; f(x) }",
        ),
        (
            "a closure",
            "fn run(x: In) -> Out { let pick = |n: u8| save; pick(1)(x) }",
        ),
    ];
    let cases = cases.map(|(name, code)| (name, main(code)));
    let cases = cases
        .each_ref()
        .map(|(name, text)| (*name, Found, text.as_str()));
    check(&cases);
    // A variable with the name of a function is not that function.
    for code in [
        "fn run(save: In) -> Out { let x = if save { 1 } else { 2 }; save }",
        "static ALL: LazyLock<Out> = LazyLock::new(|| { let mut save = 1; save });\n\
         fn run(x: In) -> Out { ALL.clone() }",
    ] {
        let found = scan_of("a-variable", &main(code), &[]);
        assert!(!calls(&found, "state::set", "w::run"), "{code}");
    }
}

/// The code that gives a `static` its value runs when a function reads it.
#[test]
fn a_static_that_code_fills_at_the_first_read() {
    let start = "fn main() { iii.register_function(\"w::run\", RegisterFunction::new(run)); }\n";
    let main = |value: &str| {
        format!(
            "static SETTINGS: LazyLock<Out> = LazyLock::new({value});\n\
             fn load() -> Out {{ save(1) }}\n\
             fn run(x: In) -> Out {{ SETTINGS.clone() }}\n{start}"
        )
    };
    check(&[
        ("a closure for a static", Found, &main("|| save(1)")),
        ("a function for a static", Found, &main("load")),
    ]);
}

/// `type S = Spec;` and `use inner::Spec as S;`
#[test]
fn a_pattern_with_another_name_of_the_struct() {
    let main = |other: &str| {
        format!(
            "mod inner {{ pub struct Spec {{ pub f: super::Held }} }}\n{other}\n\
             fn go(s: &S, x: In) -> Out {{ let S {{ f }} = s; f(x) }}\n\
             fn main() {{ let s = S {{ f: Arc::new(save) }};\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| go(&s, x))); }}\n"
        )
    };
    check(&[
        ("a type alias", Unread, &main("type S = inner::Spec;")),
        ("a use as", Unread, &main("use inner::Spec as S;")),
    ]);
}

/// `use Actual as R`, and another struct with the name `R`.
#[test]
fn a_type_with_the_name_of_another_one() {
    let main = |other: &str, handler: &str| {
        format!(
            "struct R {{ f: Held }}\nstruct Actual {{ f: Held }}\n\
             fn both() {{ R {{ f: Arc::new(nothing) }}; Actual {{ f: Arc::new(save) }}; }}\n\
             mod inner {{ {other}\n\
             \x20   fn go(r: &R, x: In) -> Out {{ (r.f)(x) }}\n\
             \x20   pub fn start(r: R) {{ iii.register_function(\"w::run\", RegisterFunction::new({handler})); }}\n\
             }}\nfn main() {{ both(); inner::start(actual()); }}\n"
        )
    };
    let read = "move |x: In| go(&r, x)";
    let called = "move |x: In| (r.f)(x)";
    check(&[
        (
            "another use as",
            Unread,
            &main("use crate::Actual as R;", read),
        ),
        (
            "another use as, called",
            Unread,
            &main("use crate::Actual as R;", called),
        ),
        (
            "another type",
            Unread,
            &main("type R = crate::Actual;", read),
        ),
    ]);
    // `R` has no effect.
    let own = main("use crate::{Actual, R};", read);
    let found = scan_of("the-same-name", &own, &[]);
    assert_eq!(says(&found), Says::Lost, "{:?}", found.unread);
}

/// A type of another crate gets its function far from the field.
#[test]
fn a_value_that_the_scan_does_not_read_to_its_end() {
    let main = "struct R { client: other::Client }\n\
         impl R { fn run(&self, x: In) -> Out { self.client.go(x) } }\n\
         fn main() {\n\
         \x20   let a = other::Hook::new(save); let b = a.on(); let c = b.on(); let d = c.on();\n\
         \x20   let e = d.on(); let f = e.on(); let g = f.on(); let h = g.on(); let i = h.on();\n\
         \x20   let r = R { client: other::Client::new(i) };\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x)));\n\
         }\n";
    let found = scan_of("a-far-value", main, &[]);
    assert_ne!(says(&found), Says::Lost);
}

/// `use` and `mod` of one name in two builds: `db` is a module of the worker too.
#[test]
fn a_module_that_only_some_builds_have() {
    let main = "#[cfg(windows)]\nuse other_crate::fake as db;\n#[cfg(unix)]\nmod db;\n\
         fn run(x: In) -> Out { db::go(x) }\n\
         fn main() { iii.register_function(\"w::run\", RegisterFunction::new(run)); }\n";
    let db = "pub fn go(x: In) -> Out { crate::save(x) }\n";
    let found = scan_of("cfg-mod", main, &[("src/db.rs", db)]);
    assert_eq!(says(&found), Found, "{:?}", found.unread);
    let tests = main
        .replace("#[cfg(windows)]", "#[cfg(test)]")
        .replace("#[cfg(unix)]\n", "");
    let found = scan_of("cfg-test-use", &tests, &[("src/db.rs", db)]);
    assert_eq!(says(&found), Found, "{:?}", found.unread);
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

/// Each build has its own `use`; the scan reads the two.
#[test]
fn a_use_in_a_macro_gives_another_name() {
    for path in ["crate::db::go as put", "crate::db::{go as put}"] {
        let main = format!(
            "mod db;\ncfg_if! {{ if #[cfg(unix)] {{ use {path}; }} }}\n\
             fn run(x: In) -> Out {{ put(x) }}\n\
             fn main() {{ iii.register_function(\"w::run\", RegisterFunction::new(run)); }}\n"
        );
        let db = "pub fn go(x: In) -> Out { crate::save(x) }\n";
        let found = scan_of("macro-use", &main, &[("src/db.rs", db)]);
        assert_eq!(says(&found), Found, "{:?}", found.unread);
    }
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
