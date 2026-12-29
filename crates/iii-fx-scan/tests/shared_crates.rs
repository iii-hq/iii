// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The shapes of the shared crates of the iii workers (`config-client`,
//! `native-ui`, `console-ui`): a crate alias, an id through a struct, a field
//! that holds a closure, and names that another crate or module cannot call.
//! Each shape has its twin where the scan must keep the call, or must say that
//! it cannot read the code.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::{path_modules, scan_with_modules};
use serde_json::Value;

/// The worker `w` with the shared crate `crates/ui` (`my-ui`, `my_ui`), in a
/// repository. Each file is named from the root of the repository.
fn worker(base: &tempfile::TempDir, files: &[(&str, &str)]) -> PathBuf {
    let root = fs::canonicalize(base.path()).expect("the real path");
    let toml = [
        (
            "w/Cargo.toml",
            "[package]\nname = \"w\"\n\n[dependencies]\nmy-ui = { path = \"../crates/ui\" }\n",
        ),
        ("crates/ui/Cargo.toml", "[package]\nname = \"my-ui\"\n"),
        ("crates/ui/src/lib.rs", ""),
    ];
    fs::create_dir_all(root.join(".git")).expect("make the folder");
    for (file, text) in toml.iter().chain(files) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    root.join("w")
}

/// The scan with the files of a `#[path]` of the worker, but not one in `secret/`.
fn scan_json(folder: &Path) -> Value {
    let mut modules: BTreeSet<PathBuf> = path_modules(folder, &[])
        .expect("the modules")
        .into_iter()
        .collect();
    modules.retain(|file| !file.iter().any(|part| part == "secret"));
    let found = scan_with_modules(folder, None, None, &modules).expect("the scan");
    serde_json::to_value(found).expect("JSON")
}

fn scan_of(files: &[(&str, &str)]) -> Value {
    let base = tempfile::tempdir().expect("a temp folder");
    scan_json(&worker(&base, files))
}

/// The functions of the engine calls to `target`, sorted, each one once.
fn callers(scan: &Value, target: &str) -> Vec<String> {
    let mut out: Vec<String> = scan["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .filter(|call| call["target"] == target)
        .flat_map(|call| call["functions"].as_array().expect("the functions"))
        .map(|id| id.as_str().expect("an id").to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn ids(scan: &Value) -> Vec<&String> {
    scan["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect()
}

/// Why the scan cannot read the code of `id`, or None.
fn unread(scan: &Value, id: &str) -> Option<String> {
    scan["unread"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|unread| unread["id"] == id)
        .map(|unread| unread["why"].as_str().expect("a text").to_string())
}

const NOTHING: [&str; 0] = [];

// ---------------------------------------------------------------- 1. aliases

/// `on_change` of `crates/config-client`: the id is a parameter.
const REGISTERS_ID: &str = r#"
pub fn on_change(iii: &IIIClient, fn_id: &'static str, reload: fn()) {
    iii.register_function(fn_id, RegisterFunction::new(changed));
}

fn changed(event: Event) -> Out {
    iii.call(CallRequest::new("configuration::get", event))
}
"#;

/// Each form of a crate alias finds the caller that gives the id.
#[test]
fn an_alias_of_a_crate_finds_the_caller_of_its_helper() {
    let main = |uses: &str| {
        format!(
            "{uses}\nfn main() {{\n    config_client::on_change(&iii, \"w::on-config-change\", again);\n}}\n"
        )
    };
    for uses in [
        "use my_ui as config_client;",
        "use my_ui::{self as config_client, Reload};",
        "use ::my_ui as config_client;",
        "extern crate my_ui as config_client;",
        "use my_ui as ui; use ui as config_client;",
    ] {
        let found = scan_of(&[
            ("w/src/main.rs", &main(uses)),
            ("crates/ui/src/lib.rs", REGISTERS_ID),
        ]);
        assert_eq!(ids(&found), ["w::on-config-change"], "{uses}: {found:#}");
        assert_eq!(
            callers(&found, "configuration::get"),
            ["w::on-config-change"],
            "{uses}: {found:#}"
        );
        assert_eq!(found.get("unread"), None, "{uses}: {found:#}");
    }
}

/// The alias of another file, by `use crate::..` and by a glob.
#[test]
fn an_alias_of_another_module_is_followed() {
    for uses in [
        "use crate::config_client;",
        "use super::*;",
        "use crate::*;",
    ] {
        let boot = format!(
            "{uses}\npub fn start() {{\n    config_client::on_change(&iii, \"w::on-config-change\", again);\n}}\n"
        );
        let found = scan_of(&[
            (
                "w/src/main.rs",
                "use my_ui as config_client;\nmod boot;\nfn main() { boot::start(); }\n",
            ),
            ("w/src/boot.rs", &boot),
            ("crates/ui/src/lib.rs", REGISTERS_ID),
        ]);
        assert_eq!(ids(&found), ["w::on-config-change"], "{uses}: {found:#}");
    }
}

/// `use .. as ..` of a module, a type and a function of the worker: the calls
/// through the new name are calls of the old one. The alias of a crate that is
/// not the worker's is not.
#[test]
fn a_renamed_module_type_or_function_is_reached() {
    let found = scan_of(&[
        (
            "w/src/main.rs",
            r#"mod notes;
use crate::notes as notebook;
use crate::notes::{Store as Kept, remove as forget};
use reqwest as net;

fn main() {
    iii.register_function("w::module", RegisterFunction::new(|x| notebook::list(x)));
    iii.register_function("w::type", RegisterFunction::new(|x| Kept::open(x)));
    iii.register_function("w::call", RegisterFunction::new(|x| forget(x)));
    iii.register_function("w::value", RegisterFunction::new(|x| x.map(forget)));
    iii.register_function("w::foreign", RegisterFunction::new(|x| net::list(x)));
}
"#,
        ),
        (
            "w/src/notes.rs",
            r#"pub fn list(x: In) -> Out { iii.call(CallRequest::new("state::list", x)) }
pub fn remove(x: In) -> Out { iii.call(CallRequest::new("state::delete", x)) }
pub struct Store;
impl Store {
    pub fn open(x: In) -> Out { iii.call(CallRequest::new("state::get", x)) }
}
"#,
        ),
        ("crates/ui/src/lib.rs", ""),
    ]);
    assert_eq!(callers(&found, "state::list"), ["w::module"], "{found:#}");
    assert_eq!(callers(&found, "state::get"), ["w::type"], "{found:#}");
    assert_eq!(
        callers(&found, "state::delete"),
        ["w::call", "w::value"],
        "{found:#}"
    );
}

// ------------------------------------------- 4. joins that rustc cannot make

/// `AssetKind::as_str` of `crates/console-ui` is private: `String::as_str` in
/// the worker is not a call of it. The crate itself still reaches it.
#[test]
fn a_private_method_of_a_crate_is_not_called_from_the_worker() {
    let kind = |visibility: &str| {
        format!(
            r#"pub fn register(iii: &IIIClient) {{
    iii.register_function("w::ui-content", RegisterFunction::new(content));
}}

fn content(input: In) -> Out {{ kind.as_str() }}

pub struct AssetKind;
impl AssetKind {{
    {visibility} fn as_str(&self) -> Out {{ iii.call(CallRequest::new("ui::kind", x)) }}
}}
"#
        )
    };
    let main = r#"fn main() {
    iii.register_function("w::guide", RegisterFunction::new(guide));
}
fn guide(input: In) -> Out { input.name.as_str() }
"#;
    for visibility in ["", "pub(crate)", "pub(super)", "pub(self)", "pub(in crate)"] {
        let found = scan_of(&[
            ("w/src/main.rs", main),
            ("crates/ui/src/lib.rs", &kind(visibility)),
        ]);
        assert_eq!(
            callers(&found, "ui::kind"),
            ["w::ui-content"],
            "{visibility}: {found:#}"
        );
    }
    // A public method, or one whose attribute macro can make it public, stays.
    for visibility in ["pub", "#[visibility::make(pub)]"] {
        let found = scan_of(&[
            ("w/src/main.rs", main),
            ("crates/ui/src/lib.rs", &kind(visibility)),
        ]);
        assert_eq!(
            callers(&found, "ui::kind"),
            ["w::guide", "w::ui-content"],
            "{visibility}: {found:#}"
        );
    }
}

/// `FileStamp::read(path)` of session-manager has no `self`: a lock's
/// `.read()` is not a call of it. A path still is.
#[test]
fn a_function_without_self_is_not_a_method() {
    let found = scan_of(&[
        (
            "w/src/main.rs",
            r#"fn main() {
    iii.register_function("w::lock", RegisterFunction::new(|x| state.read()));
    iii.register_function("w::stamp", RegisterFunction::new(|x| FileStamp::read(x)));
    iii.register_function("w::value", RegisterFunction::new(|x| x.map(FileStamp::read)));
}
impl FileStamp {
    pub fn read(path: &Path) -> Out { iii.call(CallRequest::new("fs::stat", path)) }
}
"#,
        ),
        ("crates/ui/src/lib.rs", ""),
    ]);
    assert_eq!(
        callers(&found, "fs::stat"),
        ["w::stamp", "w::value"],
        "{found:#}"
    );
}

/// A call has as many arguments as the function has parameters, `self`
/// counted. A `#[cfg]` argument, a macro and a function as a value have no
/// known number: the join stays.
#[test]
fn a_call_with_another_number_of_arguments_is_no_call() {
    let found = scan_of(&[
        (
            "w/src/main.rs",
            r#"fn main() {
    iii.register_function("w::one", RegisterFunction::new(|x| remote.call(x)));
    iii.register_function("w::two", RegisterFunction::new(|x| store.call("id", x)));
    iii.register_function("w::path", RegisterFunction::new(|x| Store::call(&store, "id", x)));
    iii.register_function("w::macro", RegisterFunction::new(|x| run!(store.call(x))));
    iii.register_function("w::cfg", RegisterFunction::new(|x| store.call(#[cfg(a)] x)));
    iii.register_function("w::type", RegisterFunction::new(|x| store.call::<Out>("id", x)));
}
impl Store {
    pub fn call(&self, id: &str, /* the input */ x: In) -> Out {
        iii.call(CallRequest::new("store::call", x))
    }
}
"#,
        ),
        ("crates/ui/src/lib.rs", ""),
    ]);
    assert_eq!(
        callers(&found, "store::call"),
        ["w::cfg", "w::macro", "w::path", "w::two", "w::type"],
        "{found:#}"
    );
}

/// `call` of session-manager: a private method of `store::bridge` is called
/// only in that module and the modules in it.
#[test]
fn a_private_method_is_called_from_its_module_only() {
    let bridge = r#"mod inner;
pub struct Bridge;
impl Bridge {
    fn call(&self, id: &str) -> Out { iii.call(CallRequest::new("bridge::call", id)) }
}
pub fn own(x: In) -> Out { bridge.call("a") }
"#;
    let files = |events: &'static str| {
        vec![
            (
                "w/src/main.rs",
                r#"mod store;
mod events;
fn main() {
    iii.register_function("w::own", RegisterFunction::new(store::bridge::own));
    iii.register_function("w::inner", RegisterFunction::new(store::bridge::inner::nested));
    iii.register_function("w::events", RegisterFunction::new(events::deliver));
}
"#,
            ),
            ("w/src/store/mod.rs", "pub mod bridge;\n"),
            ("w/src/store/bridge.rs", bridge),
            (
                "w/src/store/bridge/inner.rs",
                "pub fn nested(x: In) -> Out { bridge.call(\"b\") }\n",
            ),
            ("w/src/events.rs", events),
            ("crates/ui/src/lib.rs", ""),
        ]
    };
    let deliver = "pub fn deliver(x: In) -> Out { self.deliverer.call(\"c\") }\n";
    let found = scan_of(&files(deliver));
    assert_eq!(
        callers(&found, "bridge::call"),
        ["w::inner", "w::own"],
        "{found:#}"
    );
}

/// Where the module of a file is not sure, a private function keeps each
/// join: a file that `include!` or `#[path]` puts in the module, a file that no
/// `mod` names (a macro can), and a `mod` in a macro.
#[test]
fn a_private_method_stays_where_the_module_of_a_file_is_not_sure() {
    let own = r#"
pub struct Bridge;
impl Bridge {
    fn call(&self, id: &str) -> Out { iii.call(CallRequest::new("bridge::call", id)) }
}
"#;
    let events = "pub fn deliver(x: In) -> Out { deliverer.call(\"c\") }\n";
    let main = |mods: &str| {
        format!(
            "{mods}\nfn main() {{ iii.register_function(\"w::events\", RegisterFunction::new(deliver)); }}\n"
        )
    };
    for (mods, before) in [
        ("mod bridge;", "include!(\"events.rs\");"),
        (
            "mod bridge;",
            "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/events.rs\"));",
        ),
        ("mod bridge;", "#[path = \"events.rs\"]\nmod other;"),
        (
            "mod bridge;",
            "#[cfg_attr(unix, path = \"events.rs\")]\nmod other;",
        ),
        ("mod bridge;", "automod::dir!(\"src\");"),
        (
            "mod bridge;",
            "cfg_if! { if #[cfg(unix)] { #[path = \"events.rs\"] mod other; } }",
        ),
        ("mod bridge;\nmod events;", "include!(\"events.rs\");"),
        (
            "mod bridge;\nmod events;",
            "#[path = \"events.rs\"]\nmod other;",
        ),
    ] {
        let found = scan_of(&[
            ("w/src/main.rs", &main(mods)),
            ("w/src/bridge.rs", &format!("{before}{own}")),
            ("w/src/events.rs", events),
            ("crates/ui/src/lib.rs", ""),
        ]);
        assert_eq!(
            callers(&found, "bridge::call"),
            ["w::events"],
            "{before}: {found:#}"
        );
    }
    // The twin: `events` is a module of its own.
    let found = scan_of(&[
        ("w/src/main.rs", &main("mod bridge;\nmod events;")),
        ("w/src/bridge.rs", own),
        ("w/src/events.rs", events),
        ("crates/ui/src/lib.rs", ""),
    ]);
    assert_eq!(callers(&found, "bridge::call"), NOTHING, "{found:#}");
}

/// A method of a trait has no visibility of its own: a trait object calls it
/// from any module, and from a crate that has the trait.
#[test]
fn a_trait_method_has_no_visibility() {
    let found = scan_of(&[
        (
            "w/src/main.rs",
            r#"mod kv;
fn main() {
    iii.register_function("w::ui-content", RegisterFunction::new(|x| my_ui::draw(view)));
    iii.register_function("w::own", RegisterFunction::new(|x| view.render()));
    iii.register_function("w::default", RegisterFunction::new(|x| view.blank()));
}
"#,
        ),
        (
            "w/src/kv.rs",
            r#"struct Kv;
impl my_ui::Render for Kv {
    fn render(&self) -> Out { iii.call(CallRequest::new("render::draw", x)) }
}
"#,
        ),
        (
            "crates/ui/src/lib.rs",
            r#"pub trait Render {
    fn render(&self) -> Out;
    fn blank(&self) -> Out { iii.call(CallRequest::new("render::blank", x)) }
}
pub fn draw(view: &dyn Render) -> Out { view.render() }
"#,
        ),
    ]);
    assert_eq!(
        callers(&found, "render::draw"),
        ["w::own", "w::ui-content"],
        "{found:#}"
    );
    assert_eq!(
        callers(&found, "render::blank"),
        ["w::default"],
        "{found:#}"
    );
}

// ------------------------------------------------- 3. an id through a struct

/// `register_content_function` of `crates/native-ui`: the id is a field of a
/// parameter, which another struct gave it.
fn native_ui(more: &str) -> String {
    format!(
        r#"pub struct NativeUi {{ function_id: String, ns: String }}

impl NativeUi {{
    pub fn new(ns: impl Into<String>) -> Self {{
        let ns = ns.into();
        Self {{ function_id: format!("{{ns}}::native-ui"), ns }}
    }}
    {more}
    pub fn register(self, iii: &Arc<IIIClient>) {{
        let spec = Arc::new(Spec {{ function_id: self.function_id.clone(), ns: self.ns.clone() }});
        register_content_function(iii, &spec);
    }}
}}

struct Spec {{ function_id: String, ns: String }}

fn register_content_function(iii: &IIIClient, spec: &Spec) {{
    iii.register_function(spec.function_id.clone(), RegisterFunction::new_async(content));
}}

async fn content(input: In) -> Out {{ iii.call(CallRequest::new("assets::read", input)) }}
"#
    )
}

#[test]
fn an_id_through_a_struct_and_a_parameter_is_read() {
    let found = scan_of(&[
        (
            "w/src/main.rs",
            "use my_ui::NativeUi;\nfn main() { NativeUi::new(\"w\").register(&iii); }\n",
        ),
        ("crates/ui/src/lib.rs", &native_ui("")),
    ]);
    assert_eq!(ids(&found), ["w::native-ui"], "{found:#}");
    assert_eq!(
        callers(&found, "assets::read"),
        ["w::native-ui"],
        "{found:#}"
    );
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// Each value that the code gives the field is an id, as the one of a setter,
/// and one that the scan cannot read is unread: an assignment out of the `impl`.
#[test]
fn an_id_through_a_struct_keeps_each_value() {
    let setter =
        "pub fn id(mut self, id: impl Into<String>) -> Self { self.function_id = id.into(); self }";
    let scan_with = |more: &str, main: &str| {
        scan_of(&[
            ("w/src/main.rs", main),
            ("crates/ui/src/lib.rs", &native_ui(more)),
        ])
    };
    let found = scan_with(
        setter,
        "fn main() { my_ui::NativeUi::new(\"w\").id(\"w::other\").register(&iii); }\n",
    );
    assert_eq!(ids(&found), ["w::native-ui", "w::other"], "{found:#}");
    assert_eq!(
        callers(&found, "assets::read"),
        ["w::native-ui", "w::other"],
        "{found:#}"
    );

    // Another function changes the field.
    let found = scan_with(
        "pub fn renamed(self) -> Self { rename(self) }\n}\nfn rename(mut ui: NativeUi) -> NativeUi { ui.function_id = env(\"ID\"); ui }\nimpl NativeUi {",
        "fn main() { my_ui::NativeUi::new(\"w\").renamed().register(&iii); }\n",
    );
    assert_eq!(found["unread"][0]["id"], Value::Null, "{found:#}");

    // A method changes it.
    for method in [
        "push_str(\"x\")",
        "make_ascii_uppercase()",
        "drain(..1)",
        "split_off(3)",
    ] {
        let more =
            format!("pub fn renamed(mut self) -> Self {{ self.function_id.{method}; self }}");
        let found = scan_with(
            &more,
            "fn main() { my_ui::NativeUi::new(\"w\").renamed().register(&iii); }\n",
        );
        let unread = &found["unread"][0];
        assert!(
            unread["why"].is_string() && unread["id"].is_null(),
            "{method}: {found:#}"
        );
    }
}

/// The type of the parameter is its written type: a name that the function
/// binds again, or a parameter with no type of the crate, is not known.
#[test]
fn an_id_of_a_parameter_that_is_bound_again_is_not_read() {
    for (parameter, before) in [
        ("spec: &Spec", "let spec = other(spec);"),
        ("spec: &impl HasId", ""),
        ("Wrap(spec): Wrap", ""),
    ] {
        let lib = format!(
            r#"struct Spec {{ function_id: String }}
pub fn start(iii: &IIIClient) {{ register(iii, &Spec {{ function_id: "w::a".into() }}); }}
fn register(iii: &IIIClient, {parameter}) {{
    {before}
    iii.register_function(spec.function_id.clone(), RegisterFunction::new(content));
}}
fn content(input: In) -> Out {{ input }}
"#
        );
        let found = scan_of(&[
            ("w/src/main.rs", "fn main() { my_ui::start(&iii); }\n"),
            ("crates/ui/src/lib.rs", &lib),
        ]);
        assert_eq!(
            found["functions"],
            serde_json::json!({}),
            "{lib}: {found:#}"
        );
        assert_eq!(found["unread"][0]["id"], Value::Null, "{lib}: {found:#}");
        assert_eq!(found["unread"][0]["line"], 5, "{lib}: {found:#}");
    }
}

// ------------------------------------------- 2. a field that holds a closure

/// `Reload` of `crates/config-client`, with `more` after it.
fn reload(more: &str) -> String {
    format!(
        r#"type BoxFut = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone)]
pub struct Reload {{
    f: Arc<dyn Fn() -> BoxFut + Send + Sync>,
    lock: Arc<Mutex<()>>,
}}

impl Reload {{
    pub async fn run(&self) {{
        let _serialized = self.lock.lock().await;
        (self.f)().await;
    }}
}}

pub fn on_change<F, Fut>(iii: &Arc<IIIClient>, fn_id: &'static str, reload: F) -> Reload
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{{
    let reload = Reload {{
        f: Arc::new(move || Box::pin(reload()) as BoxFut),
        lock: Arc::new(Mutex::new(())),
    }};
    let for_handler = reload.clone();
    iii.register_function(fn_id, RegisterFunction::new_async(move |_event: Event| {{
        let reload = for_handler.clone();
        async move {{ reload.run().await; }}
    }}));
    reload
}}
{more}
"#
    )
}

const HELD: &str = "it calls the function that `self.f` holds, which the scan does not follow";

/// The closure that the worker gives `on_change` runs in `Reload::run`: each
/// function that calls `run` reaches it, and its code is read.
#[test]
fn a_closure_that_a_field_holds_is_followed_to_its_callers() {
    let found = scan_of(&[
        (
            "w/src/main.rs",
            r#"use my_ui as config_client;

fn main() {
    let state = Arc::new(State::default());
    let kept = state.clone();
    let reload = config_client::on_change(&iii, "w::on-config-change", move || {
        let state = kept.clone();
        async move { apply(&state).await }
    });
    iii.register_function("w::again", RegisterFunction::new_async(move |x: In| again(reload.clone())));
    iii.register_function("w::other", RegisterFunction::new(|x: In| x));
}

async fn again(reload: Reload) { reload.run().await }

async fn apply(state: &State) { iii.call(CallRequest::new("configuration::get", x)).await; }
"#,
        ),
        ("crates/ui/src/lib.rs", &reload("")),
    ]);
    assert_eq!(found.get("unread"), None, "{found:#}");
    assert_eq!(
        callers(&found, "configuration::get"),
        ["w::again", "w::on-config-change"],
        "{found:#}"
    );
}

/// Each way in which the code gives the field a function is followed: a
/// function by its name, one that a function of the worker returns, a setter, a
/// local variable, another field, a constant.
#[test]
fn each_value_of_the_field_is_followed() {
    let make = r#"
pub fn hold(f: Arc<dyn Fn() -> BoxFut + Send + Sync>) -> Reload {
    Reload { f, lock: Arc::new(Mutex::new(())) }
}
pub fn set(mut reload: Reload, next: Held) -> Reload { reload.f = next; reload }
pub type Held = Arc<dyn Fn() -> BoxFut + Send + Sync>;
pub trait Job { fn go(&self) -> BoxFut; }
impl<F: Fn() -> BoxFut> Job for F { fn go(&self) -> BoxFut { self() } }
pub fn job(job: impl Job) -> Held { Arc::new(move || job.go()) }
pub trait Call: Fn() -> BoxFut + Send {}
pub fn call(f: Arc<dyn Call>) -> Held { Arc::new(move || one(&f)) }
fn one(f: &Arc<dyn Call>) -> BoxFut { f() }
"#;
    let kept = r#"
pub struct Kept { pub next: Held }
impl Kept { pub fn hold(&self) -> Reload { hold(self.next.clone()) } }
"#;
    let mut wrong = Vec::new();
    for value in [
        "my_ui::hold(Arc::new(save))",
        "my_ui::hold(crate::saver(1))",
        "my_ui::hold(if x { Arc::new(save) } else { Arc::new(nothing) })",
        "{ let f = Arc::new(|| save()); let g = f.clone(); my_ui::hold(g) }",
        "{ let f = Arc::new(save); my_ui::hold(f) }",
        "my_ui::set(my_ui::hold(Arc::new(nothing)), Arc::new(save))",
        "my_ui::Kept { next: Arc::new(save) }.hold()",
        "my_ui::hold(SAVE)",
        "{ for f in [nothing, save] { my_ui::hold(Arc::new(f)); } }",
        "{ if let Some(f) = Some(save) { my_ui::hold(Arc::new(f)); } }",
        "relay(Arc::new(save))",
        "my_ui::hold(Arc::new(wrap(save)))",
        "my_ui::hold(my_ui::job(save))",
        "my_ui::hold(my_ui::call(Arc::new(save)))",
    ] {
        let main = format!(
            r#"fn main() {{
    let reload = {value};
    iii.register_function("w::run", RegisterFunction::new_async(move |x: In| reload.run()));
}}
static SAVE: fn() -> Out = save;
fn relay(f: Held) -> Reload {{ my_ui::hold(f) }}
fn wrap<F: Fn() -> Out>(f: F) -> impl Fn() -> Out {{ move || f() }}
fn saver(n: u8) -> Held {{ Arc::new(move || save()) }}
fn nothing() -> Out {{ out() }}
fn save() -> Out {{ iii.call(CallRequest::new("state::set", x)) }}
"#
        );
        let kept = if value.contains("Kept") { kept } else { "" };
        let found = scan_of(&[
            ("w/src/main.rs", &main),
            ("crates/ui/src/lib.rs", &reload(&format!("{make}{kept}"))),
        ]);
        let found_by = callers(&found, "state::set");
        if unread(&found, "w::run").is_some() || !found_by.contains(&"w::run".to_string()) {
            wrong.push(value);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Where the scan is not sure that it has each value of the field, the function
/// stays unread, as before.
#[test]
fn a_field_with_a_value_that_the_scan_cannot_follow_is_unread() {
    let hold = "pub fn hold(f: Arc<dyn Fn() -> BoxFut + Send + Sync>) -> Reload {\n    Reload { f, lock: lock() }\n}\n";
    let mut wrong = Vec::new();
    for (why, more, main) in [
        ("followed", "", "my_ui::hold(Arc::new(save))"),
        ("no value", "", "reload()"),
        (
            "a mutable borrow",
            "pub fn swap(r: &mut Reload, f: Held) { std::mem::swap(&mut r.f, &mut f); }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a pattern",
            "pub fn put(r: &mut Reload, next: Held) { let Reload { f, .. } = r; *f = next; }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a macro",
            "macro_rules! make { ($f:expr) => { Reload { f: $f, lock: lock() } } }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a macro call",
            "pub fn all(f: Held) { put(vec![Reload { f, lock: lock() }]) }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a helper as a value",
            "pub fn all(v: Vec<Held>) { v.into_iter().map(hold) }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a helper in a macro",
            "",
            "one!(my_ui::hold(Arc::new(save)))",
        ),
        (
            "a closure parameter",
            "",
            "fs.into_iter().map(|f| my_ui::hold(f)).last()",
        ),
        (
            "a function of another type",
            "",
            "my_ui::hold(other_crate::make())",
        ),
        ("a tuple struct", "", "my_ui::hold(wrapped.0)"),
        (
            "a part of a tuple",
            "",
            "{ let (f, x) = pair(); my_ui::hold(f) }",
        ),
        (
            "a value among others",
            "",
            "my_ui::hold(if x { Arc::new(save) } else { other_crate::make() })",
        ),
        (
            "a closure that calls its parameter",
            "",
            "fs.for_each(|f| my_ui::hold(Arc::new(move || f())))",
        ),
        (
            "a crate by a name not known",
            "",
            "{ other::hold(Arc::new(nothing)); my_ui::hold(Arc::new(save)) }",
        ),
        (
            "a raw pointer",
            "pub fn raw(r: &mut Reload) { unsafe { *(&raw mut r.f) = other(); } }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a trait method",
            "pub trait Make { fn make(&self, f: Held) -> Reload; }\nimpl Make for Ui { fn make(&self, f: Held) -> Reload { Reload { f, lock: lock() } } }",
            "{ ui.make(Arc::new(nothing)); my_ui::hold(Arc::new(save)) }",
        ),
        (
            "a block with a label",
            "",
            "my_ui::hold('x: { if y { break 'x other_crate::make(); } Arc::new(save) })",
        ),
        (
            "an assignment in a macro",
            "",
            "{ let mut f = Arc::new(save); select! { a => { f = other_crate::make(); } } my_ui::hold(f) }",
        ),
        (
            "a return in a macro",
            "pub fn pick() -> Held { check! { return other_crate::make(); } Arc::new(|| 1) }",
            "my_ui::hold(my_ui::pick())",
        ),
        (
            "an assignment of a part",
            "pub fn put(r: &mut Reload, next: Held) { (r.f, r.lock) = (next, lock()); }",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a variable set as a part",
            "",
            "{ let mut f = Arc::new(save); (f, x) = pair(); my_ui::hold(f) }",
        ),
        (
            "a field of the type that another type derefs to",
            "pub struct Outer(Reload);\nimpl Outer { pub fn put(&mut self, next: Held) { self.f = next; } }",
            "{ outer.put(other_crate::make()); my_ui::hold(Arc::new(save)) }",
        ),
        (
            "a method of a type that the scan does not know",
            "pub struct Kept;\nimpl Kept { pub fn get(&self) -> Held { Arc::new(|| 1) } }",
            "my_ui::hold(map.get())",
        ),
        (
            "a name that a macro binds",
            "",
            "my_ui::hold(Arc::new(move || select! { cb = next() => cb() }))",
        ),
        (
            "a field in a macro",
            "pub struct Kept { pub next: Held }\nimpl Kept { pub fn hold(&self) -> Reload { hold(Arc::new(move || run!(self.next))) } }",
            "kept.hold()",
        ),
        (
            "a macro that has the type and the field",
            "make!(Reload, f, other_crate::make());",
            "my_ui::hold(Arc::new(save))",
        ),
        (
            "a handler that the field holds too",
            "",
            "fs.for_each(|g| { let h = move |x: In| g(); iii.register_function(\"w::other\", RegisterFunction::new(h)); my_ui::hold(Arc::new(h)) })",
        ),
    ] {
        let main = format!(
            r#"struct Wrapped(Held);
fn main() {{
    let reload = {main};
    iii.register_function("w::run", RegisterFunction::new_async(move |x: In| reload.run()));
}}
fn save() -> Out {{ iii.call(CallRequest::new("state::set", x)) }}
"#
        );
        let more = if why == "no value" {
            String::new()
        } else {
            format!("{hold}{more}")
        };
        let lib = reload(&more);
        // Only the constructors of `more` give the field a value.
        let lib = match why {
            "no value" => lib
                .split("pub fn on_change")
                .next()
                .unwrap_or_default()
                .to_string(),
            _ => lib
                .replace(
                    "pub fn on_change",
                    "#[cfg(test)]\nmod tests { pub fn on_change",
                )
                .replace("    reload\n}\n", "    reload\n} }\n"),
        };
        let found = scan_of(&[("w/src/main.rs", &main), ("crates/ui/src/lib.rs", &lib)]);
        let expected = (why != "followed").then_some(HELD);
        if unread(&found, "w::run").as_deref() != expected {
            wrong.push(why);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // A derive or an attribute that writes a constructor, and a type with no such field.
    for (from, to) in [
        ("#[derive(Clone)]", "#[derive(Clone, Debug)]"),
        ("#[derive(Clone)]", "#[derive(Clone, TypedBuilder)]"),
        ("#[derive(Clone)]", "#[bon::builder]"),
        ("    f: Arc", "    #[builder(into)]\n    f: Arc"),
        ("    f: Arc", "    g: Arc"),
    ] {
        let lib = reload(hold).replace(from, to);
        let main = "fn main() { let reload = my_ui::hold(Arc::new(save));\n    iii.register_function(\"w::run\", RegisterFunction::new_async(move |x: In| reload.run())); }\nfn save() {}\n";
        let found = scan_of(&[("w/src/main.rs", main), ("crates/ui/src/lib.rs", &lib)]);
        let expected = (to != "#[derive(Clone, Debug)]").then_some(HELD);
        assert_eq!(
            unread(&found, "w::run").as_deref(),
            expected,
            "{to}: {found:#}"
        );
    }
}

/// What the closure takes from the code around it is followed too, but the
/// handlers that the code gives the client are the code of their functions.
#[test]
fn a_held_closure_has_what_it_takes_and_not_the_other_handlers() {
    let main = r#"fn main() {
    let iii = Arc::new(connect());
    let (tx, rx) = tokio::sync::watch::channel(0);
    let save = Arc::new(move || iii.call(CallRequest::new("state::set", x)));
    let reload = my_ui::on_change(&iii, "w::on-config-change", move || {
        let (tx, save) = (tx.clone(), save.clone());
        async move { tx.send_replace(iii.now()); save().await }
    });
    iii.register_function("w::other", RegisterFunction::new(move |_x: In| iii.call(CallRequest::new("state::get", 1))));
}
"#;
    let found = scan_of(&[
        ("w/src/main.rs", main),
        ("crates/ui/src/lib.rs", &reload("")),
    ]);
    assert_eq!(found.get("unread"), None, "{found:#}");
    assert_eq!(
        callers(&found, "state::set"),
        ["start", "w::on-config-change"],
        "{found:#}"
    );
    assert_eq!(callers(&found, "state::get"), ["w::other"], "{found:#}");
}

// -------------------------------------------------- 5. no effect lost silently

const HANDLER: &str = "type Handler = Arc<dyn Fn(In) -> Out + Send + Sync>;\n";

const MY_SAVE: &str = "\nfn save(x: In) -> Out { iii.call(CallRequest::new(\"state::set\", x)) }\n\
     fn nothing(x: In) -> Out { x }\n";

/// What the scan says of the function `id`, whose code calls `state::set`.
#[derive(Debug, PartialEq, Eq)]
enum Says {
    /// It has the call.
    Found,
    /// It cannot read the code or the id: the check gives `unknown`.
    Unread,
    /// It knows the function, and the call is not in it.
    Lost,
}

fn says(scan: &Value, id: &str) -> Says {
    if unread(scan, id).is_some() || !ids(scan).iter().any(|known| *known == id) {
        Says::Unread
    } else if callers(scan, "state::set").iter().any(|f| f == id) {
        Says::Found
    } else {
        Says::Lost
    }
}

/// What it is, what the scan must say of `w::run`, the files.
type Case<'a> = (&'a str, Says, Vec<(&'a str, String)>);

fn check(cases: &[Case]) {
    let mut wrong = Vec::new();
    for (why, expected, files) in cases {
        let files: Vec<(&str, &str)> = files.iter().map(|(f, t)| (*f, t.as_str())).collect();
        let scan = scan_of(&files);
        let found = says(&scan, "w::run");
        if found != *expected {
            wrong.push(format!(
                "{why}: {found:?}, not {expected:?}: {}",
                scan["unread"]
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The handler comes from the caller, with the id in a struct or fixed: its
/// code is in the function.
#[test]
fn a_handler_that_a_function_gets_is_followed() {
    let one = |main: &str| vec![("w/src/main.rs", format!("{main}{MY_SAVE}"))];
    let spec = "struct Spec { function_id: String }\n";
    let held =
        "struct Spec { function_id: String, handler: Arc<dyn Fn(In) -> Out + Send + Sync> }\n";
    let wrapped = "RegisterFunction::new(move |input: In| h(input))";
    check(&[
        (
            "a parameter in a closure, the id in a struct",
            Says::Found,
            one(&format!(
                "{spec}fn reg<F: Fn(In) -> Out>(iii: &IIIClient, spec: &Spec, h: F) {{ iii.register_function(spec.function_id.clone(), {wrapped}); }}
                 fn main() {{ reg(&iii, &Spec {{ function_id: \"w::run\".into() }}, save); }}"
            )),
        ),
        (
            "a field of the struct, cloned",
            Says::Found,
            one(&format!(
                "{held}fn reg(iii: &IIIClient, spec: &Spec) {{ let h = spec.handler.clone(); iii.register_function(spec.function_id.clone(), {wrapped}); }}
                 fn main() {{ reg(&iii, &Spec {{ function_id: \"w::run\".into(), handler: Arc::new(save) }}); }}"
            )),
        ),
        (
            "a field of the struct, cloned for each call",
            Says::Found,
            one(&format!(
                "{held}fn reg(iii: &IIIClient, spec: Spec) {{ let h = spec.handler;
                 iii.register_function(spec.function_id, RegisterFunction::new_async(move |input: In| {{ let h = h.clone(); async move {{ h(input).await }} }})); }}
                 fn main() {{ reg(&iii, Spec {{ function_id: \"w::run\".into(), handler: Arc::new(save) }}); }}"
            )),
        ),
        (
            "a field of the struct as the handler",
            Says::Found,
            one(&format!(
                "{held}fn reg(iii: &IIIClient, spec: &Spec) {{ iii.register_function(spec.function_id.clone(), RegisterFunction::new(spec.handler.clone())); }}
                 fn main() {{ reg(&iii, &Spec {{ function_id: \"w::run\".into(), handler: Arc::new(save) }}); }}"
            )),
        ),
        (
            "a parameter in a closure, the id in `self`",
            Says::Found,
            one(&format!(
                "struct Ui {{ function_id: String }}
                 impl Ui {{ fn reg<F: Fn(In) -> Out>(&self, iii: &IIIClient, h: F) {{ iii.register_function(self.function_id.clone(), {wrapped}); }} }}
                 fn main() {{ Ui {{ function_id: \"w::run\".into() }}.reg(&iii, save); }}"
            )),
        ),
        (
            "a parameter in a closure, a fixed id",
            Says::Found,
            one(&format!(
                "fn reg<F: Fn(In) -> Out>(iii: &IIIClient, h: F) {{ iii.register_function(\"w::run\", {wrapped}); }}
                 fn main() {{ reg(&iii, save); }}"
            )),
        ),
        (
            "a parameter in a closure, an id with `format!`",
            Says::Found,
            one(&format!(
                "fn reg<F: Fn(In) -> Out>(iii: &IIIClient, w: &str, h: F) {{ iii.register_function(format!(\"{{w}}::run\"), {wrapped}); }}
                 fn main() {{ reg(&iii, \"w\", save); }}"
            )),
        ),
        (
            "a parameter that another function calls",
            Says::Found,
            one(&format!(
                "{HANDLER}fn run(h: &Handler, x: In) -> Out {{ h(x) }}
                 fn reg(iii: &IIIClient, h: Option<Handler>) {{ if let Some(h) = h {{ iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| run(&h, x))); }} }}
                 fn main() {{ reg(&iii, None); reg(&iii, Some(Arc::new(save))); }}"
            )),
        ),
        (
            "a handler that a function makes",
            Says::Found,
            one(&format!(
                "{HANDLER}fn make(h: Handler) -> Handler {{ Arc::new(move |x| h(x)) }}
                 fn main() {{ let h = make(Arc::new(save)); iii.register_function(\"w::run\", {wrapped}); }}"
            )),
        ),
        (
            "a method that gives the field",
            Says::Found,
            one(&format!(
                "{held}impl Spec {{ fn handler(&self) -> Arc<dyn Fn(In) -> Out + Send + Sync> {{ self.handler.clone() }} }}
                 fn reg(iii: &IIIClient, spec: &Spec) {{ iii.register_function(spec.function_id.clone(), RegisterFunction::new(spec.handler())); }}
                 fn main() {{ reg(&iii, &Spec {{ function_id: \"w::run\".into(), handler: Arc::new(save) }}); }}"
            )),
        ),
        (
            "a function that gives what the scan cannot read",
            Says::Unread,
            one(&format!(
                "{HANDLER}fn pick(all: &Table) -> Handler {{ all.get(0) }}
                 fn main() {{ let all = table(save); iii.register_function(\"w::run\", RegisterFunction::new(pick(&all))); }}"
            )),
        ),
        (
            "a registration in a variable",
            Says::Found,
            one("fn main() { let registration = RegisterFunction::new(save); iii.register_function(\"w::run\", registration.description(\"x\")); }"),
        ),
        (
            "a list that gets the function later",
            Says::Found,
            one("fn main() { let mut hooks = Vec::new(); hooks.push(save); iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| each(&hooks, x))); }"),
        ),
        (
            "a field of a pattern",
            Says::Unread,
            one(&format!(
                "{held}fn run(h: &H, x: In) -> Out {{ h(x) }}
                 fn reg(iii: &IIIClient, spec: Spec) {{ let Spec {{ handler: h, .. }} = spec; iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| run(&h, x))); }}
                 fn main() {{ reg(&iii, Spec {{ function_id: \"w::run\".into(), handler: Arc::new(save) }}); }}"
            )),
        ),
        (
            "a parameter of a closure",
            Says::Unread,
            one(&format!(
                "{HANDLER}fn run(h: &Handler, x: In) -> Out {{ h(x) }}
                 fn main() {{ table.for_each(|h: Handler| iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| run(&h, x)))); table.push(Arc::new(save)); }}"
            )),
        ),
        (
            "a variable that a function can set",
            Says::Unread,
            one("fn main() { let mut h = nothing; set(&mut h, save); iii.register_function(\"w::run\", RegisterFunction::new(h)); }"),
        ),
        (
            "a handler from code that the scan does not read",
            Says::Unread,
            one(&format!(
                "{spec}fn reg<F: Fn(In) -> Out>(iii: &IIIClient, spec: &Spec, h: F) {{ iii.register_function(spec.function_id.clone(), {wrapped}); }}
                 fn main() {{ reg(&iii, &Spec {{ function_id: \"w::run\".into() }}, table[0]); }}"
            )),
        ),
        (
            "a page of a shared crate",
            Says::Found,
            vec![
                (
                    "w/src/main.rs",
                    "fn main() { my_ui::Page::new(\"w\").register(&iii, |path: String| iii.call(CallRequest::new(\"state::set\", 1))); }".to_string(),
                ),
                (
                    "crates/ui/src/lib.rs",
                    "pub struct Page { ns: String }
                     struct Spec { function_id: String }
                     impl Page {
                       pub fn new(ns: &str) -> Self { Page { ns: ns.into() } }
                       pub fn register<F: Fn(String) -> Out + 'static>(self, iii: &IIIClient, load: F) {
                         let spec = Spec { function_id: \"w::run\".to_string() };
                         wire(iii, &spec, load);
                       }
                     }
                     fn wire<F: Fn(String) -> Out + 'static>(iii: &IIIClient, spec: &Spec, load: F) {
                       let load = Arc::new(load);
                       iii.register_function(spec.function_id.clone(), RegisterFunction::new_async(move |input: In| { let load = load.clone(); async move { load(input.path) } }));
                     }".to_string(),
                ),
            ],
        ),
    ]);
}

/// `use .. as add` is a name of its file and of its scope, and of the code
/// that imports it from there.
#[test]
fn a_rename_holds_where_it_is_written() {
    const SET: &str = "iii.call(CallRequest::new(\"state::set\", k))";
    let reg = "pub fn register(id: &str, f: fn(In) -> Out) { iii.register_function(id, RegisterFunction::new(f)); }\npub fn put(id: &str, f: fn(In) -> Out) { register(id, f) }\n";
    let main = "mod a; mod b; mod reg;\nfn main() { a::start(); iii.register_function(\"w::run\", RegisterFunction::new(b::run)); }\n";
    let case = |a: &str, b: String| {
        vec![
            ("w/src/main.rs", main.to_string()),
            ("w/src/reg.rs", reg.to_string()),
            ("w/src/a.rs", a.to_string()),
            ("w/src/b.rs", b),
        ]
    };
    let add = "use crate::reg::register as add;\npub fn start() { add(\"w::other\", other); }\nfn other(x: In) -> Out { x }\n";
    check(&[
        (
            "another file has its own function",
            Says::Found,
            case(
                add,
                format!(
                    "fn add(key: &str, f: fn(In) -> Out) -> Out {{ f(key) }}\npub fn run(x: In) -> Out {{ add(\"cache\", |k| {SET}) }}"
                ),
            ),
        ),
        (
            "another file has a crate with the name",
            Says::Found,
            case(
                "use crate::reg as cache;\npub fn start() { cache::put(\"w::other\", other); }\nfn other(x: In) -> Out { x }\n",
                format!(
                    "use moka as cache;\npub fn run(x: In) -> Out {{ cache::put(\"key\", |k| {SET}) }}"
                ),
            ),
        ),
        (
            "another file has a crate with the name, by itself",
            Says::Found,
            case(
                "use crate::reg as cache;\npub fn start() { cache::put(\"w::other\", other); }\nfn other(x: In) -> Out { x }\n",
                format!("pub fn run(x: In) -> Out {{ cache::put(\"key\", |k| {SET}) }}"),
            ),
        ),
        (
            "the rename is in another function",
            Says::Found,
            case(
                "pub fn start() {}",
                format!(
                    "pub fn start() {{ use crate::reg::register as add; add(\"w::other\", |k| k); }}\nfn add(key: &str, f: fn(In) -> Out) -> Out {{ f(key) }}\npub fn run(x: In) -> Out {{ add(\"cache\", |k| {SET}) }}"
                ),
            ),
        ),
        (
            "the rename is in another module of the file",
            Says::Found,
            case(
                "pub fn start() {}",
                format!(
                    "use crate::reg::register as add;\npub fn start() {{ add(\"w::other\", |k| k); }}\nmod c {{ fn add(key: &str, f: fn(In) -> Out) -> Out {{ f(key) }}\npub fn go(x: In) -> Out {{ add(\"cache\", |k| {SET}) }} }}\npub fn run(x: In) -> Out {{ c::go(x) }}"
                ),
            ),
        ),
    ]);
    // A `pub use` gives the name to the code that imports it.
    for (import, call) in [
        ("", "crate::a::go(x)"),
        ("use crate::a;", "a::go(x)"),
        ("use crate::a::go;", "go(x)"),
        ("use crate::a::*;", "go(x)"),
        ("use super::a::{self, go as went};", "went(x)"),
        ("mod c { pub use crate::a::go; }", "c::go(x)"),
    ] {
        let scan = scan_of(&[
            ("w/src/main.rs", &format!("mod d;\n{main}")),
            ("w/src/reg.rs", reg),
            (
                "w/src/a.rs",
                "pub use crate::d::save as go;\npub fn start() {}\n",
            ),
            (
                "w/src/d.rs",
                &format!("pub fn save(k: In) -> Out {{ {SET} }}"),
            ),
            (
                "w/src/b.rs",
                &format!("{import}\npub fn run(x: In) -> Out {{ {call} }}"),
            ),
        ]);
        assert_eq!(
            says(&scan, "w::run"),
            Says::Found,
            "{import} {call}: {scan:#}"
        );
    }
}

/// A held function that the scan does not see is never silent.
#[test]
fn a_field_with_a_value_out_of_sight_is_unread() {
    let lib = |more: &str| {
        format!(
            "pub type Held = Arc<dyn Fn(In) -> Out + Send + Sync>;
pub struct Reload {{ pub f: Held, lock: u8 }}
impl Reload {{
    pub fn new(f: Held) -> Self {{ Reload {{ f, lock: 1 }} }}
    pub fn run(&self, x: In) -> Out {{ (self.f)(x) }}
}}
{more}"
        )
    };
    let case = |pre: &str, body: &str, more: &str| {
        vec![
            (
                "w/src/main.rs",
                format!(
                    "{pre}\nfn main() {{\n{body}\niii.register_function(\"w::run\", RegisterFunction::new(move |x: In| reload.run(x)));\n}}\n{MY_SAVE}"
                ),
            ),
            ("crates/ui/src/lib.rs", lib(more)),
        ]
    };
    let first = "let mut reload = my_ui::Reload::new(Arc::new(nothing));";
    let with = |mut files: Vec<(&'static str, String)>, name: &'static str, text: &str| {
        files.push((name, text.to_string()));
        files
    };
    let build =
        "pub fn build() -> my_ui::Reload { my_ui::Reload { f: Arc::new(crate::save), lock: 2 } }";
    let pointer = |held: &str, value: &str, body: &str| {
        vec![(
            "w/src/main.rs",
            format!(
                "struct R {{ f: {held} }}\nimpl R {{ fn run(&self, x: In) -> Out {{ (self.f)(x) }} }}\nfn main() {{ let mut r = R {{ f: {value} }}; {body} iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x))); }}{MY_SAVE}"
            ),
        )]
    };
    check(&[
        ("control", Says::Found, case("", "let reload = my_ui::Reload::new(Arc::new(save));", "")),
        ("in parentheses", Says::Found, case("", &format!("{first} (reload.f) = Arc::new(save);"), "")),
        ("through `*`", Says::Found, pointer("Box<fn(In) -> Out>", "Box::new(nothing)", "*r.f = save;")),
        (
            "in a clone of `self`",
            Says::Found,
            vec![(
                "w/src/main.rs",
                format!("{HANDLER}#[derive(Clone)]\nstruct Queue {{ f: Handler }}\nimpl Queue {{ fn run(&self, x: In) {{ let queue = self.clone(); tokio::spawn(async move {{ (queue.f)(x) }}); }} }}\nfn main() {{ let queue = Queue {{ f: Arc::new(save) }}; iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| queue.run(x))); }}{MY_SAVE}"),
            )],
        ),
        (
            "in another value",
            Says::Unread,
            vec![(
                "w/src/main.rs",
                format!("{HANDLER}#[derive(Clone)]\nstruct Queue {{ f: Handler }}\nimpl Queue {{ fn run(&self, x: In) {{ let queue = self.next(); (queue.f)(x) }} }}\nfn main() {{ let queue = Queue {{ f: Arc::new(save) }}; iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| queue.run(x))); }}{MY_SAVE}"),
            )],
        ),
        ("addr_of_mut", Says::Unread, case("", &format!("{first} unsafe {{ std::ptr::addr_of_mut!(reload.f).write(Arc::new(save)); }}"), "")),
        ("&raw mut", Says::Unread, case("", &format!("{first} unsafe {{ (&raw mut reload.f).write(Arc::new(save)); }}"), "")),
        ("&mut (x.f)", Says::Unread, case("", &format!("{first} set(&mut (reload.f), save);"), "")),
        ("&mut *x.f", Says::Unread, pointer("Box<fn(In) -> Out>", "Box::new(nothing)", "set(&mut *r.f, save);")),
        ("a method that can set it", Says::Unread, case("", &format!("{first} reload.f.put(Arc::new(save));"), "")),
        ("a macro that can set it", Says::Unread, case("", &format!("{first} swap!(reload.f, Arc::new(save));"), "")),
        (
            "a `mod test` that is no test",
            Says::Found,
            case("", &format!("{first} let reload = my_ui::test::build(Arc::new(save));"), "pub mod test { use super::*; pub fn build(f: Held) -> Reload { Reload { f, lock: 2 } } }"),
        ),
        (
            "a file with the name of a test",
            Says::Found,
            with(case("mod load_test;", &format!("{first} let reload = load_test::build();"), ""), "w/src/load_test.rs", build),
        ),
        (
            "a folder with the name of the examples",
            Says::Found,
            with(case("mod examples;", &format!("{first} let reload = examples::build();"), ""), "w/src/examples/mod.rs", build),
        ),
        (
            "a file out of the worker that builds the type",
            Says::Unread,
            with(case("#[path = \"../../more/build.rs\"]\nmod more;", &format!("{first} let reload = more::build();"), ""), "more/build.rs", build),
        ),
        (
            "a file that the scan skips and that does not name the type",
            Says::Found,
            with(case("#[path = \"../vendor/build.rs\"]\nmod more;", "let reload = my_ui::Reload::new(Arc::new(save));", ""), "w/vendor/build.rs", "// Reload { f }\npub fn log() { info!(\"Reload f\"); }\n#[cfg(test)] mod tests { use super::*; fn f() -> Reload { Reload::new(x) } }\n"),
        ),
        (
            "a file out of the worker that `source` has, and that does not name the type",
            Says::Found,
            with(case("#[path = \"../../more/build.rs\"]\nmod more;", "let reload = my_ui::Reload::new(Arc::new(save));", ""), "more/build.rs", "pub fn log() {}\n"),
        ),
        (
            "a file that `source` does not have",
            Says::Unread,
            with(case("#[path = \"../../secret/build.rs\"]\nmod more;", "let reload = my_ui::Reload::new(Arc::new(save));", ""), "secret/build.rs", "pub fn log() {}\n"),
        ),
        (
            "a path with an escape",
            Says::Unread,
            with(
                with(case("#[path = \"../vendor/bu\\x69ld.rs\"]\nmod more;", &format!("{first} let reload = more::build();"), ""), "w/vendor/build.rs", build),
                "w/src/more.rs",
                "",
            ),
        ),
        (
            "tests in their own file",
            Says::Found,
            with(case("#[cfg(test)]\nmod load_test;\n#[cfg(test)] mod tests;", "let reload = my_ui::Reload::new(Arc::new(save));", ""), "w/src/load_test.rs", build),
        ),
        (
            "a function of a crate with the name of a local one",
            Says::Unread,
            with(case("use other_crate::sync;\nmod local;", "let reload = my_ui::Reload::new(Arc::new(sync));", ""), "w/src/local.rs", "pub fn sync(x: In) -> Out { x }"),
        ),
        (
            "a function of a module of a crate with the name of a local one",
            Says::Unread,
            with(case("use other_crate::local;\nmod sub;", "let reload = my_ui::Reload::new(Arc::new(local::sync));", ""), "w/src/sub/local.rs", "pub fn sync(x: In) -> Out { x }"),
        ),
        (
            "a function of a crate, renamed as a local one",
            Says::Unread,
            case("use other_crate::go as nothing;", first, ""),
        ),
        (
            "a function of a glob import, with the name of a local one",
            Says::Unread,
            with(case("use other_crate::*;\nmod local;", "let reload = my_ui::Reload::new(Arc::new(sync));", ""), "w/src/local.rs", "pub fn sync(x: In) -> Out { x }"),
        ),
        (
            "a macro with the type and the constructor",
            Says::Unread,
            case("macro_rules! make { ($t:path, $f:ident, $x:expr) => { <$t>::$f($x) } }", &format!("{first} let reload = make!(my_ui::Reload, new, Arc::new(save));"), ""),
        ),
        (
            "a macro with the type and the value",
            Says::Unread,
            case("macro_rules! make { ($t:path, $x:expr) => {{ let f = $x; $t { f, lock: 2 } }} }", &format!("{first} let reload = make!(my_ui::Reload, Arc::new(save));"), ""),
        ),
        (
            "a function that calls a static",
            Says::Unread,
            vec![
                ("w/src/main.rs", format!("static HOOK: OnceLock<my_ui::Held> = OnceLock::new();\nfn via(x: In) -> Out {{ let h = HOOK.get().unwrap(); h(x) }}\nfn main() {{ HOOK.set(Arc::new(save)); let reload = my_ui::Reload::new(Arc::new(via)); iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| reload.run(x))); }}{MY_SAVE}")),
                ("crates/ui/src/lib.rs", lib("")),
            ],
        ),
        (
            "an attribute macro on the file",
            Says::Found,
            vec![
                ("w/src/main.rs", "mod a;\nfn main() { iii.register_function(\"w::run\", RegisterFunction::new(run)); }\nfn run(x: In) -> Out { k.put(1, 2) }\n".to_string()),
                ("w/src/a.rs", "#![with_ctx]\nimpl K { pub fn put(&self, a: u8) { iii.call(CallRequest::new(\"state::set\", a)) } }\n".to_string()),
            ],
        ),
    ]);
}

/// The id of a type is of that type: not of one with the same name.
#[test]
fn an_id_is_of_the_type_that_the_function_takes() {
    let lib = "pub struct Spec { pub function_id: String }
pub fn register(iii: &IIIClient, spec: &Spec) { iii.register_function(spec.function_id.clone(), RegisterFunction::new(content)); }
pub fn own(iii: &IIIClient) { register(iii, &Spec { function_id: \"ui::b\".into() }); }
fn content(x: In) -> Out { iii.call(CallRequest::new(\"state::set\", x)) }\n";
    let hints = |scan: &Value| scan["unread"].as_array().map_or(0, Vec::len);
    // The worker builds the type of the crate.
    for (import, spec) in [
        ("", "my_ui::Spec"),
        ("use my_ui::Spec;", "Spec"),
        ("use my_ui::Spec as UiSpec;", "UiSpec"),
        ("use my_ui as ui;", "ui::Spec"),
    ] {
        let main = format!(
            "{import}\nfn main() {{ my_ui::register(&iii, &{spec} {{ function_id: \"w::a\".into() }}); my_ui::own(&iii); }}\n"
        );
        let scan = scan_of(&[("w/src/main.rs", &main), ("crates/ui/src/lib.rs", lib)]);
        assert_eq!(ids(&scan), ["ui::b", "w::a"], "{import}: {scan:#}");
        assert_eq!(callers(&scan, "state::set"), ["ui::b", "w::a"]);
        assert_eq!(hints(&scan), 0, "{scan:#}");
    }
    // A type of the worker with the same name gives nothing to the crate, and
    // an id that the scan cannot read is a hint.
    let main = "struct Spec { function_id: String }\nfn main() { let s = Spec { function_id: \"w::real\".into() }; my_ui::register(&iii, &my_ui::Spec { function_id: compute() }); }\n";
    let scan = scan_of(&[("w/src/main.rs", main), ("crates/ui/src/lib.rs", lib)]);
    assert_eq!(ids(&scan), ["ui::b"], "{scan:#}");
    assert_eq!(hints(&scan), 1, "{scan:#}");
    // The function of the worker takes the type of the crate.
    let main = "use my_ui::Spec;\nmod other;\nfn main() { register(&iii, &Spec { function_id: compute() }); }\nfn register(iii: &IIIClient, spec: &Spec) { iii.register_function(spec.function_id.clone(), RegisterFunction::new(content)); }\nfn content(x: In) -> Out { x }\n";
    let scan = scan_of(&[
        ("w/src/main.rs", main),
        (
            "w/src/other.rs",
            "pub struct Spec { function_id: String }\npub fn list() -> Spec { Spec { function_id: \"w::real\".into() } }\n",
        ),
        (
            "crates/ui/src/lib.rs",
            "pub struct Spec { pub function_id: String }\n",
        ),
    ]);
    assert_eq!(ids(&scan), NOTHING, "{scan:#}");
    assert_eq!(hints(&scan), 1, "{scan:#}");
    // Code that changes the id after.
    for change in [
        "s.function_id.push_str(\"-x\");",
        "std::mem::replace(&mut s.function_id, \"w::z\".into());",
        "(s.function_id) = compute();",
    ] {
        let main = format!(
            "struct Spec {{ function_id: String }}\nfn main() {{ let mut s = Spec {{ function_id: \"w::a\".into() }}; {change} register(&iii, &s); }}\nfn register(iii: &IIIClient, spec: &Spec) {{ iii.register_function(spec.function_id.clone(), RegisterFunction::new(content)); }}\nfn content(x: In) -> Out {{ x }}\n"
        );
        let scan = scan_of(&[("w/src/main.rs", &main)]);
        assert_eq!(hints(&scan), 1, "{change}: {scan:#}");
    }
}
