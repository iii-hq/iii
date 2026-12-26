// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A closure that makes the error of a `?` is in no value: `f` of
//! `open(url).map_err(f)?`. The code that reads the value does not run it.
//!
//! In each case the function `w::run` reads a value that `Store::new`, or `main`,
//! makes. The line with `LATE` is the code that the value can hold, or not.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Scan, scan};

/// The tests run at the same time: each scan has its own folder.
static SCANS: AtomicUsize = AtomicUsize::new(0);

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-held-errors")
        .join(SCANS.fetch_add(1, Relaxed).to_string());
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(&folder, None).expect("the scan")
}

/// `w::run` reaches the line of `src/main.rs` with `LATE`, or is unread.
fn has_late(files: &[(&str, &str)]) -> bool {
    let found = scan_of(files);
    let main = files[0].1;
    let late = 1 + main
        .lines()
        .position(|line| line.contains("LATE"))
        .expect("a line with LATE");
    found
        .unread
        .iter()
        .any(|u| u.id.as_deref() == Some("w::run"))
        || (found.functions["w::run"].iter())
            .any(|(file, first, last)| file == "src/main.rs" && (*first..=*last).contains(&late))
}

/// A worker whose `w::run` reads the field `client`, which `Store::new` sets to `made`.
fn store(made: &str, more: &str) -> String {
    format!(
        "use other_crate::{{Client, Hooks}};\n\
         struct Store {{ client: Client, save: Box<dyn Fn(In) + Send + Sync> }}\n\
         impl Store {{\n\
         \x20   fn new(url: String, hooks: Hooks) -> anyhow::Result<Self> {{\n\
         \x20       let client = {made};\n\
         \x20       Ok(Self {{ client, save: Box::new(|x| nothing(x)) }})\n\
         \x20   }}\n\
         \x20   fn run(&self, x: In) -> Out {{ self.client.get(x) }}\n\
         }}\n\
         fn nothing(x: In) {{}}\n\
         fn save(x: In) {{ iii.call(CallRequest::new(\"state::set\", x)) }}\n\
         {more}\n\
         fn main() {{\n\
         \x20   let store = Store::new(url(), Hooks::new())?;\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| store.run(x)));\n\
         }}\n"
    )
}

fn check(want: bool, cases: &[(&str, &str, &str)]) {
    let mut wrong = Vec::new();
    for (name, made, more) in cases {
        if has_late(&[("src/main.rs", &store(made, more))]) != want {
            wrong.push(*name);
        }
    }
    assert!(wrong.is_empty(), "not {want}: {}", wrong.join(", "));
}

#[test]
fn the_closure_of_an_error_is_in_no_value() {
    check(
        false,
        &[
            (
                "map_err",
                "Client::open(&url).map_err(|e| anyhow::anyhow!(\"LATE {url}: {e}\"))?",
                "",
            ),
            (
                "two of them",
                "timeout(SECONDS, Client::open(&url)).await.fx::<Connect<Redis>>()\n\
                 .map_err(|_| anyhow::anyhow!(\"no answer\"))?\n\
                 .map_err(|e| anyhow::anyhow!(\"LATE {}: {}\", url, e))?",
                "const SECONDS: Duration = Duration::from_secs(1);",
            ),
            (
                "a function of the worker with the name, which is no method",
                "Client::open(&url).map_err(|e| Failed::Open(e, \"LATE\"))?",
                "fn map_err(e: Raw) -> Failed { Failed::Raw(e) }\n\
                 fn read(x: In) -> Result<Out, Failed> { x.read().map_err(map_err) }",
            ),
            (
                "ok_or_else",
                "clients.get(&url).ok_or_else(|| Failed::NotFound(format!(\"LATE {url}\")))?",
                "",
            ),
            (
                "in the value of a call",
                "Arc::new(Client::open(&url).map_err(|e| Failed::Open { why: e.to_string() /* LATE */ })?)",
                "",
            ),
            (
                "through a local name",
                "{ let raw = open(&url).map_err(|e| Failed::Open(e, \"LATE\"))?; Client::from(raw) }",
                "",
            ),
        ],
    );
}

/// The handler takes `client` from the code around it.
#[test]
fn a_handler_does_not_take_the_closure_of_an_error() {
    let main = |made: &str| {
        format!(
            "fn main() {{\n\
             \x20   let client = {made};\n\
             \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| client.get(x)));\n\
             }}\n"
        )
    };
    let ended = main("Client::open(&url).map_err(|e| Failed::Open(e, \"LATE\"))?");
    assert!(!has_late(&[("src/main.rs", &ended)]));
    let kept = main("Client::open(&url).map_err(|e| Failed::Open(e, \"LATE\"))");
    assert!(has_late(&[("src/main.rs", &kept)]));
}

/// With no `?` on the call itself, the value can keep the closure for later.
#[test]
fn a_value_that_can_keep_the_closure_has_it() {
    check(
        true,
        &[
            (
                // The block runs when `w::run` awaits the future.
                "in an `async` block",
                "async move {\nlet raw = open(&url).await\n\
                 .map_err(|e| { std::fs::remove_file(\"/work/LATE\").fx::<Delete<Lock>>(); e })?;\n\
                 Ok(raw) }.boxed().shared()",
                "",
            ),
            (
                "in a function in an `async` block",
                "async move { let raw = open(&url).await\n\
                 .map_err(|e| Failed::Open(e, \"LATE\"))?; Ok(raw) }.boxed().shared()",
                "",
            ),
            (
                "a stream",
                "events(&url).map_err(|e| Failed::Read(e, \"LATE\"))",
                "",
            ),
            (
                "a future",
                "open(&url).map_err(|e| Failed::Open(e, \"LATE\")).boxed()",
                "",
            ),
            (
                "a call after it",
                "events(&url).map_err(|e| Failed::Read(e, \"LATE\")).start()?",
                "",
            ),
            (
                "an await",
                "open(&url).map_err(|e| Failed::Open(e, \"LATE\")).await?",
                "",
            ),
            (
                "another method",
                "Client::builder().on_error(|e| Failed::Open(e, \"LATE\"))?",
                "",
            ),
            (
                "a function",
                "watch(|event| Seen::One(event, \"LATE\"))?",
                "",
            ),
            (
                "two arguments",
                "Client::open(&url).map_err(3, |e| Failed::Open(e, \"LATE\"))?",
                "",
            ),
            (
                "a path",
                "Client::map_err(open(&url), |e| Failed::Open(e, \"LATE\"))?",
                "",
            ),
            (
                "a closure of the value around it",
                "Client::new(move |x| { open(x).map_err(|e| Failed::Open(e, \"LATE\"))?; Ok(()) })",
                "",
            ),
        ],
    );
}

/// `fn map_err(self, f: F) -> Result<Held<F>, E>`: the value has the closure.
#[test]
fn a_method_of_the_worker_with_the_name_can_keep_the_closure() {
    let made = "Client::open(&url).map_err(|e| Failed::Open(e, \"LATE\"))?";
    check(
        true,
        &[
            (
                "a trait",
                made,
                "trait Keep: Sized { fn map_err<F>(self, f: F) -> Result<Client, Failed>; }\n\
                 impl Keep for Raw { fn map_err<F>(self, f: F) -> Result<Client, Failed> { Ok(Client::with(self, f)) } }",
            ),
            (
                "a raw name",
                made,
                "impl Raw { fn r#map_err<F>(self, f: F) -> Result<Client, Failed> { Ok(Client::with(self, f)) } }",
            ),
            (
                "the body of a macro",
                made,
                "macro_rules! keep { ($t:ty) => { impl $t { fn map_err<F>(self, f: F) -> Result<Client, Failed> { Ok(Client::with(self, f)) } } } }\n\
                 keep!(Raw);",
            ),
            (
                "an argument of a macro",
                made,
                "macro_rules! keep { ($n:ident) => { impl Raw { fn $n<F>(self, f: F) -> Result<Client, Failed> { Ok(Client::with(self, f)) } } } }\n\
                 keep!(map_err);",
            ),
            ("a file that is not read", made, "include!(\"raw.rs\");"),
            ("a module that is not there", made, "mod raw;"),
            (
                "ok_or_else",
                "Client::open(&url).ok_or_else(|| Failed::Open(\"LATE\"))?",
                "impl Raw { fn ok_or_else<F>(self, f: F) -> Result<Client, Failed> { Ok(Client::with(self, f)) } }",
            ),
        ],
    );
    let other = "pub trait Keep: Sized { fn map_err<F>(self, f: F) -> Result<Client, Failed>; }\n";
    let main = store(made, "mod raw;");
    assert!(has_late(&[("src/main.rs", &main), ("src/raw.rs", other)]));
    // A call of the method in the other file defines nothing.
    let other = "pub fn read(path: &str) -> Result<Vec<u8>, String> {\n\
                 \x20   std::fs::read(path).map_err(|e| e.to_string())\n\
                 }\n";
    assert!(!has_late(&[("src/main.rs", &main), ("src/raw.rs", other)]));
}

/// The closure ran in a first try, which gave an error. What it left behind can
/// run in the value of the second try: `hooks` is in the two.
#[test]
fn a_closure_that_can_leave_a_function_behind_is_kept() {
    let made = |body: &str| format!("Client::open(&hooks).map_err(|e| {{ {body}; e }})?");
    let cases = [
        (
            "a closure",
            "hooks.on_retry(|x| Seen::One(x, \"LATE\"))",
            "",
        ),
        (
            "an async block",
            "hooks.later(async { Seen::One(\"LATE\") })",
            "",
        ),
        ("a function", "hooks.on_retry(save /* LATE */)", ""),
        (
            "a function of a type",
            "hooks.on_retry(Store::run /* LATE */)",
            "",
        ),
        (
            "a call",
            "arm(&hooks) /* LATE */",
            "fn arm(hooks: &Hooks) { hooks.on_retry(|x| save(x)); }",
        ),
        (
            "a method",
            "hooks.arm() /* LATE */",
            "impl Arm for Hooks { fn arm(&self) { self.on_retry(|x| save(x)); } }",
        ),
        (
            "a static",
            "hooks.on_retry(HOOK) /* LATE */",
            "static HOOK: fn(In) = save;",
        ),
        (
            "a constant",
            "hooks.on_retry(HOOK) /* LATE */",
            "const HOOK: fn(In) = save;",
        ),
        ("a field", "hooks.on_retry(old.save.clone()) /* LATE */", ""),
        ("a macro", "arm!(hooks, |x| Seen::One(x, \"LATE\"))", ""),
        (
            "a macro with an async block",
            "arm!(hooks, async { Seen::One(\"LATE\") })",
            "",
        ),
        ("a macro with a call", "arm!(hooks, save(\"LATE\"))", ""),
        ("a macro with a function", "arm!(hooks, save, \"LATE\")", ""),
        (
            "a variable of the code around it",
            "slot = Some(Client::new(|x| Seen::One(x, \"LATE\")))",
            "",
        ),
    ];
    let cases = cases.map(|(name, body, more)| (name, made(body), more));
    let cases: Vec<_> = (cases.iter())
        .map(|(name, made, more)| (*name, made.as_str(), *more))
        .collect();
    check(true, &cases);
}

/// The code that makes the value runs the closure when there is an error.
#[test]
fn the_function_that_makes_the_value_has_the_closure() {
    let main = "struct Store { client: Client }\n\
         impl Store {\n\
         \x20   fn new(url: String) -> Result<Self, Failed> {\n\
         \x20       let client = Client::open(&url).map_err(|e| Failed::Open(e, \"LATE\"))?;\n\
         \x20       Ok(Self { client })\n\
         \x20   }\n\
         }\n\
         fn main() {\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| Store::new(x.url)?.client.get(x)));\n\
         }\n";
    assert!(has_late(&[("src/main.rs", main)]));
}
