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
    for uses in ["use crate::config_client;", "use super::*;", "use crate::*;"] {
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
    assert_eq!(callers(&found, "render::blank"), ["w::default"], "{found:#}");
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
    let setter = "pub fn id(mut self, id: impl Into<String>) -> Self { self.function_id = id.into(); self }";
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
        assert_eq!(found["functions"], serde_json::json!({}), "{lib}: {found:#}");
        assert_eq!(found["unread"][0]["id"], Value::Null, "{lib}: {found:#}");
        assert_eq!(found["unread"][0]["line"], 5, "{lib}: {found:#}");
    }
}
