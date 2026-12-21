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

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::scan;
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
    ];
    fs::create_dir_all(root.join(".git")).expect("make the folder");
    for (file, text) in toml.iter().chain(files) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    root.join("w")
}

fn scan_json(folder: &Path) -> Value {
    serde_json::to_value(scan(folder, None).expect("the scan")).expect("JSON")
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
