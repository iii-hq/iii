// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The local path dependencies of a Rust worker: the scan reads their code, so
//! a registration in one of them (`<worker>::ui-content` of `crates/console-ui`)
//! and the code that a handler reaches there are the worker's. A dependency
//! that is not local, out of the repository, or behind a link out of it is not
//! read.

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::scan;
use serde_json::{Value, json};

/// A temp folder out of any repository (not the `target` of this one).
fn base() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temp folder")
}

/// A new folder `name` of `base` with these files; a repository when `files`
/// has `.git/`.
fn repository(base: &tempfile::TempDir, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = fs::canonicalize(base.path())
        .expect("the real path")
        .join(name);
    for (file, text) in files {
        let path = root.join(file);
        if file.ends_with('/') {
            fs::create_dir_all(&path).expect("make the folder");
            continue;
        }
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    root
}

fn scan_json(folder: &Path) -> Value {
    serde_json::to_value(scan(folder, None).expect("the scan")).expect("JSON")
}

/// The functions of the engine call to `target`, or None with no such call.
fn callers(scan: &Value, target: &str) -> Option<Value> {
    scan["calls"]
        .as_array()
        .expect("the calls")
        .iter()
        .find(|call| call["target"] == target)
        .map(|call| call["functions"].clone())
}

const WORKER_TOML: &str = r#"[package]
name = "w"
version = "0.1.0"

[dependencies]
iii-sdk = "1"
my-ui = { path = "../crates/ui" }
"#;

const WORKER_MAIN: &str = r#"use iii_sdk::{CallRequest, RegisterFunction};

fn main() {
    let iii = iii_sdk::register_worker("ws://x", Default::default());
    iii.register_function("w::own", RegisterFunction::new(own));
    my_ui::register(&iii);
}

fn own(input: In) -> Out {
    my_ui::fetch(input)
}
"#;

const UI_TOML: &str = r#"[package]
name = "my-ui"
version = "0.1.0"
"#;

const UI_LIB: &str = r#"use iii_sdk::{CallRequest, IIIClient, RegisterFunction};

pub fn register(iii: &IIIClient) {
    iii.register_function("w::ui-content", RegisterFunction::new(content));
}

fn content(input: In) -> Out {
    iii.call(CallRequest::new("assets::read", input))
}

pub fn fetch(input: In) -> Out {
    iii.call(CallRequest::new("state::get", input))
}
"#;

fn console_ui_files() -> Vec<(&'static str, &'static str)> {
    vec![
        (".git/", ""),
        ("w/Cargo.toml", WORKER_TOML),
        ("w/src/main.rs", WORKER_MAIN),
        ("crates/ui/Cargo.toml", UI_TOML),
        ("crates/ui/src/lib.rs", UI_LIB),
    ]
}

/// The shape of `state::ui-content`: the registration is in the path
/// dependency `crates/console-ui`. Its handler, and a function of the
/// dependency that a handler of the worker calls, are code of the worker.
#[test]
fn a_registration_and_the_reach_in_a_path_dependency_are_read() {
    let base = base();
    let root = repository(&base, "console-ui", &console_ui_files());
    let found = scan_json(&root.join("w"));
    assert_eq!(
        found["functions"],
        json!({
            "w::own": [
                ["../crates/ui/src/lib.rs", 11, 13],
                ["src/main.rs", 5, 5],
                ["src/main.rs", 9, 11]
            ],
            "w::ui-content": [["../crates/ui/src/lib.rs", 4, 4], ["../crates/ui/src/lib.rs", 7, 9]]
        }),
        "{found:#}"
    );
    assert_eq!(callers(&found, "state::get"), Some(json!(["w::own"])));
    assert_eq!(
        callers(&found, "assets::read"),
        Some(json!(["w::ui-content"]))
    );
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// A dependency of a dependency, one by `{ workspace = true }`, and a cycle
/// of two crates: each is read once.
#[test]
fn a_workspace_dependency_and_a_cycle_are_read_once() {
    let base = base();
    let root = repository(
        &base,
        "workspace",
        &[
            (".git/", ""),
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"w\"]\n\n[workspace.dependencies]\nmy-ui = { path = \"crates/ui\" }\n",
            ),
            (
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n\n[dependencies]\nmy-ui = { workspace = true }\n",
            ),
            ("w/src/main.rs", WORKER_MAIN),
            (
                "crates/ui/Cargo.toml",
                "[package]\nname = \"my-ui\"\n\n[dependencies]\nhelpers = { path = \"../helpers\" }\n",
            ),
            ("crates/ui/src/lib.rs", UI_LIB),
            (
                "crates/helpers/Cargo.toml",
                "[package]\nname = \"helpers\"\n\n[target.'cfg(unix)'.dependencies]\nmy-ui = { path = \"../ui\" }\n",
            ),
            (
                "crates/helpers/src/lib.rs",
                "use iii_sdk::RegisterFunction;\n\npub fn more(iii: &IIIClient) {\n    iii.register_function(\"w::more\", RegisterFunction::new(|x| x));\n}\n",
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    let functions: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(
        functions,
        ["w::more", "w::own", "w::ui-content"],
        "{found:#}"
    );
    assert_eq!(
        found["functions"]["w::more"],
        json!([["../crates/helpers/src/lib.rs", 4, 4]])
    );
}

/// What does not run in the worker is not read: a dev- or build-dependency,
/// the binaries and the build script of a dependency, a package in a folder
/// of it, and a package of `fx::generate`.
#[test]
fn only_the_library_of_a_runtime_path_dependency_is_read() {
    let register = |id: &str| {
        format!(
            "fn main() {{\n    iii.register_function(\"{id}\", RegisterFunction::new(|x| x));\n}}\n"
        )
    };
    let dev = register("w::dev");
    let build = register("w::build");
    let bin = register("w::bin");
    let named_bin = register("w::named-bin");
    let script = register("w::script");
    let nested = register("w::nested");
    let generated = register("w::generated");
    let base = base();
    let root = repository(
        &base,
        "not-lib",
        &[
            (".git/", ""),
            (
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n\n[dependencies]\nmy-ui = { path = \"../crates/ui\" }\nclients = { path = \"../crates/clients\" }\n\n[dev-dependencies]\ndev = { path = \"../crates/dev\" }\n\n[build-dependencies]\nbuild = { path = \"../crates/build\" }\n",
            ),
            ("w/src/main.rs", WORKER_MAIN),
            (
                "crates/ui/Cargo.toml",
                "[package]\nname = \"my-ui\"\nbuild = \"gen.rs\"\n\n[[bin]]\nname = \"tool\"\npath = \"tools/tool.rs\"\n",
            ),
            ("crates/ui/src/lib.rs", UI_LIB),
            ("crates/ui/src/main.rs", &bin),
            ("crates/ui/src/bin/x.rs", &bin),
            ("crates/ui/build.rs", &script),
            ("crates/ui/gen.rs", &script),
            ("crates/ui/tools/tool.rs", &named_bin),
            (
                "crates/ui/inner/Cargo.toml",
                "[package]\nname = \"inner\"\n",
            ),
            ("crates/ui/inner/src/lib.rs", &nested),
            ("crates/dev/Cargo.toml", "[package]\nname = \"dev\"\n"),
            ("crates/dev/src/lib.rs", &dev),
            ("crates/build/Cargo.toml", "[package]\nname = \"build\"\n"),
            ("crates/build/src/lib.rs", &build),
            (
                "crates/clients/Cargo.toml",
                "# iii:generated\n[package]\nname = \"worker-clients\"\n",
            ),
            ("crates/clients/src/lib.rs", &generated),
        ],
    );
    let found = scan_json(&root.join("w"));
    let functions: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(functions, ["w::own", "w::ui-content"], "{found:#}");
}

/// The bound: a dependency out of the repository of the worker, by its path
/// or through a link, and a file of a dependency that links out of it, are
/// not read. A worker in no repository reads no dependency. The registration
/// stays unread: the check gives its function no grade from code.
#[cfg(unix)]
#[test]
fn a_dependency_out_of_the_repository_is_not_read() {
    use std::os::unix::fs::symlink;

    let base = base();
    let outside = repository(
        &base,
        "outside",
        &[
            ("ui/Cargo.toml", UI_TOML),
            ("ui/src/lib.rs", UI_LIB),
            (
                "secret.rs",
                "pub fn leaked(iii: &IIIClient) {\n    iii.register_function(\"w::leaked\", RegisterFunction::new(|x| x));\n}\n",
            ),
        ],
    );
    let outside = fs::canonicalize(outside).expect("the real path");
    let toml = |path: &str| {
        format!("[package]\nname = \"w\"\n\n[dependencies]\nmy-ui = {{ path = \"{path}\" }}\n")
    };

    // By its path: `../../outside/ui` from the worker.
    let up = repository(
        &base,
        "escape-by-path",
        &[(".git/", ""), ("w/src/main.rs", WORKER_MAIN)],
    );
    let relative = "../../outside/ui";
    fs::write(up.join("w/Cargo.toml"), toml(relative)).expect("write");
    assert!(up.join("w").join(relative).join("Cargo.toml").is_file());
    // By an absolute path.
    let absolute = repository(
        &base,
        "escape-absolute",
        &[(".git/", ""), ("w/src/main.rs", WORKER_MAIN)],
    );
    fs::write(
        absolute.join("w/Cargo.toml"),
        toml(&outside.join("ui").display().to_string()),
    )
    .expect("write");
    // Through a link in the repository: crates/ui -> <outside>/ui.
    let linked = repository(
        &base,
        "escape-by-link",
        &[(".git/", ""), ("w/src/main.rs", WORKER_MAIN)],
    );
    fs::write(linked.join("w/Cargo.toml"), toml("../crates/ui")).expect("write");
    fs::create_dir_all(linked.join("crates")).expect("mkdir");
    symlink(outside.join("ui"), linked.join("crates/ui")).expect("link");
    // A worker in no repository: `crates/ui` is beside it, and not read.
    let loose = repository(
        &base,
        "no-repository",
        &[
            ("w/Cargo.toml", WORKER_TOML),
            ("w/src/main.rs", WORKER_MAIN),
            ("crates/ui/Cargo.toml", UI_TOML),
            ("crates/ui/src/lib.rs", UI_LIB),
        ],
    );
    // A temp folder in a checkout has a repository: the `loose` case then reads `crates/ui`.
    let in_checkout = loose
        .ancestors()
        .any(|dir| fs::symlink_metadata(dir.join(".git")).is_ok());
    let roots = if in_checkout {
        eprintln!("the temp folder is in a repository: no check of a worker in no repository");
        vec![&up, &absolute, &linked]
    } else {
        vec![&up, &absolute, &linked, &loose]
    };
    for root in roots {
        let found = scan_json(&root.join("w"));
        assert_eq!(
            found["functions"],
            json!({ "w::own": [["src/main.rs", 5, 5], ["src/main.rs", 9, 11]] }),
            "{}: {found:#}",
            root.display()
        );
        assert_eq!(callers(&found, "state::get"), None, "{}", root.display());
    }

    // A file of a dependency in the repository that links out of it.
    let file_link = repository(&base, "escape-by-file-link", &console_ui_files());
    symlink(
        outside.join("secret.rs"),
        file_link.join("crates/ui/src/secret.rs"),
    )
    .expect("link");
    let found = scan_json(&file_link.join("w"));
    assert!(
        found["functions"].get("w::ui-content").is_some(),
        "{found:#}"
    );
    assert!(found["functions"].get("w::leaked").is_none(), "{found:#}");
}

/// A dependency is read with the bound of the repository of the worker: it
/// is the nearest `.git` above the worker, also when the worker is a link.
#[cfg(unix)]
#[test]
fn a_worker_through_a_link_reads_its_dependencies() {
    let base = base();
    let root = repository(&base, "worker-link", &console_ui_files());
    let link = root.with_file_name("worker-link-alias");
    std::os::unix::fs::symlink(root.join("w"), &link).expect("link");
    let found = scan_json(&link);
    assert_eq!(
        found["functions"]["w::ui-content"],
        json!([
            ["../crates/ui/src/lib.rs", 4, 4],
            ["../crates/ui/src/lib.rs", 7, 9]
        ]),
        "{found:#}"
    );
}

const CONSOLE_UI_TOML: &str = r#"[package]
name = "iii-console-ui"
version = "0.1.0"
"#;

/// The shape of `crates/console-ui` of the workers repository: the id is a
/// `format!` of the worker name, kept in a field until `register`.
const CONSOLE_UI_LIB: &str = r#"use iii_sdk::{IIIClient, RegisterFunction};

pub fn register_configuration_identity(iii: &IIIClient, worker: &str, id: &'static str) {
    iii.register_function(
        format!("{worker}::configuration-id"),
        RegisterFunction::new(move |_request: Request| identity(id)),
    );
}

fn identity(id: &str) -> Out {
    Out { id }
}

pub struct ConsoleUi {
    worker: String,
    content_function_id: String,
}

impl ConsoleUi {
    pub fn new(worker: impl Into<String>) -> Self {
        let worker = worker.into();
        Self {
            content_function_id: format!("{worker}::ui-content"),
            worker,
        }
    }

    pub fn content_function_id(mut self, id: impl Into<String>) -> Self {
        self.content_function_id = id.into();
        self
    }

    pub fn register(self, iii: &Arc<IIIClient>) {
        let Self {
            worker,
            content_function_id,
        } = self;
        iii.register_function(
            content_function_id.clone(),
            RegisterFunction::new_async(move |input: UiContentInput| async move { serve(&input.path) }),
        );
    }
}

fn serve(path: &str) -> Out {
    Out { path }
}
"#;

fn console_ui(main: &str) -> Vec<(&'static str, String)> {
    vec![
        (".git/", String::new()),
        (
            "state/Cargo.toml",
            "[package]\nname = \"iii-state\"\n\n[dependencies]\niii-console-ui = { path = \"../crates/console-ui\" }\n".into(),
        ),
        ("state/src/main.rs", main.into()),
        ("crates/console-ui/Cargo.toml", CONSOLE_UI_TOML.into()),
        ("crates/console-ui/src/lib.rs", CONSOLE_UI_LIB.into()),
    ]
}

/// The lines of the registrations whose id the scan cannot read.
fn unread_lines(found: &Value) -> Vec<u64> {
    found["unread"]
        .as_array()
        .map(|unread| unread.iter().filter_map(|u| u["line"].as_u64()).collect())
        .unwrap_or_default()
}

fn owned<'a>(files: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    files
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect()
}

/// `state::ui-content` and `<worker>::configuration-id` of the workers
/// repository: the scan reads the id through the `format!` and the field, and
/// the handler in the dependency is the code of the function.
#[test]
fn the_console_ui_ids_are_read_through_format_and_a_field() {
    let main = r#"use iii_console_ui::ConsoleUi;

fn main() {
    let iii = register_worker();
    ConsoleUi::new("state").register(&iii);
    iii_console_ui::register_configuration_identity(&iii, "state", "state-config");
}
"#;
    let base = base();
    let root = repository(&base, "console-ui-ids", &owned(&console_ui(main)));
    let found = scan_json(&root.join("state"));
    assert_eq!(
        found["functions"],
        json!({
            "state::configuration-id": [
                ["../crates/console-ui/src/lib.rs", 6, 6],
                ["../crates/console-ui/src/lib.rs", 10, 12]
            ],
            "state::ui-content": [
                ["../crates/console-ui/src/lib.rs", 40, 40],
                ["../crates/console-ui/src/lib.rs", 45, 47]
            ]
        }),
        "{found:#}"
    );
    // The setter `content_function_id` has no caller here: it could set any id.
    assert_eq!(unread_lines(&found), [38], "{found:#}");
}

/// A setter that the worker calls gives the field its id too; an id that the
/// scan cannot read leaves the registration unread, with the ids that it reads.
#[test]
fn a_field_with_an_id_that_the_scan_cannot_read_is_unread() {
    let set = r#"use iii_console_ui::ConsoleUi;

fn main() {
    ConsoleUi::new("state").content_function_id("state::page").register(&iii);
}
"#;
    let base = base();
    let root = repository(&base, "setter", &owned(&console_ui(set)));
    let found = scan_json(&root.join("state"));
    let functions: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(functions, ["state::page", "state::ui-content"], "{found:#}");
    // No caller of `register_configuration_identity`: its id is not known.
    assert_eq!(unread_lines(&found), [5], "{found:#}");

    let unknown = r#"use iii_console_ui::ConsoleUi;

fn main() {
    ConsoleUi::new(std::env::var("NAME").unwrap()).register(&iii);
}
"#;
    let root = repository(&base, "unknown", &owned(&console_ui(unknown)));
    let found = scan_json(&root.join("state"));
    assert!(
        found["functions"].get("state::ui-content").is_none(),
        "{found:#}"
    );
    assert_eq!(unread_lines(&found), [5, 38], "{found:#}");
    assert_eq!(
        found["unread"][1],
        json!({
            "file": "../crates/console-ui/src/lib.rs",
            "line": 38,
            "id": null,
            "why": "the scan cannot read its id"
        }),
        "{found:#}"
    );
}

/// The forms of `format!` that the scan reads, and one that it does not.
#[test]
fn format_ids_in_the_worker() {
    let base = base();
    let root = repository(
        &base,
        "format",
        &[(
            "w/src/main.rs",
            r#"const WORKER: &str = "w";

fn main() {
    iii.register_function(format!("{WORKER}::inline"), RegisterFunction::new(|x| x));
    iii.register_function(format!("{}::{}", WORKER, "place"), RegisterFunction::new(|x| x));
    iii.register_function(format!("{w}::named{{x}}", w = WORKER), RegisterFunction::new(|x| x));
    iii.register_function(format!("{WORKER:?}::spec"), RegisterFunction::new(|x| x));
    iii.register_function(format!("{}::{}", WORKER, name()), RegisterFunction::new(|x| x));
    iii.register_function(format!("{a}::{b}"), RegisterFunction::new(|x| x));
}
"#,
        )],
    );
    let found = scan_json(&root.join("w"));
    let functions: Vec<&String> = found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect();
    assert_eq!(
        functions,
        ["w::inline", "w::named{x}", "w::place"],
        "{found:#}"
    );
    assert_eq!(unread_lines(&found), [7, 8, 9], "{found:#}");
}

/// `package.workspace` names the workspace root of a `{ workspace = true }`
/// dependency; a root out of the repository is not read.
#[test]
fn package_workspace_names_the_root() {
    let base = base();
    let files = |root: &'static str| {
        vec![
            (".git/", String::new()),
            (
                "w/Cargo.toml",
                format!(
                    "[package]\nname = \"w\"\nworkspace = \"{root}\"\n\n[dependencies]\nmy-ui = {{ workspace = true }}\n"
                ),
            ),
            ("w/src/main.rs", WORKER_MAIN.to_string()),
            (
                "ws/Cargo.toml",
                "[workspace]\nmembers = [\"../w\"]\n\n[workspace.dependencies]\nmy-ui = { path = \"../crates/ui\" }\n".to_string(),
            ),
            ("crates/ui/Cargo.toml", UI_TOML.to_string()),
            ("crates/ui/src/lib.rs", UI_LIB.to_string()),
        ]
    };
    let named = files("../ws");
    let root = repository(&base, "named", &owned(&named));
    let found = scan_json(&root.join("w"));
    assert!(
        found["functions"].get("w::ui-content").is_some(),
        "{found:#}"
    );

    // `../../named/ws` leaves the repository `outside`: not read.
    let outside = files("../../named/ws");
    let root = repository(&base, "outside", &owned(&outside));
    let found = scan_json(&root.join("w"));
    assert!(
        found["functions"].get("w::ui-content").is_none(),
        "{found:#}"
    );
}

fn ids(found: &Value) -> Vec<&String> {
    found["functions"]
        .as_object()
        .expect("the functions")
        .keys()
        .collect()
}

/// A helper that registers two functions from one parameter: each keeps its
/// own handler, as the handlers name no parameter of the helper.
#[test]
fn a_format_helper_with_two_registrations_keeps_each_handler() {
    let base = base();
    let root = repository(
        &base,
        "two",
        &[(
            "w/src/main.rs",
            r#"fn main() {
    register_all(&iii, "w");
}

fn register_all(iii: &IIIClient, worker: &str) {
    iii.register_function(format!("{worker}::a"), RegisterFunction::new(handle_a));
    iii.register_function(format!("{worker}::b"), RegisterFunction::new(move |x| handle_b(iii, x)));
}

fn handle_a(x: In) -> Out {
    iii.call(CallRequest::new("state::get", x))
}

fn handle_b(x: In) -> Out {
    iii.call(CallRequest::new("http::post", x))
}
"#,
        )],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(
        found["functions"],
        json!({
            "w::a": [["src/main.rs", 6, 6], ["src/main.rs", 10, 12]],
            "w::b": [["src/main.rs", 7, 7], ["src/main.rs", 14, 16]]
        }),
        "{found:#}"
    );
    assert_eq!(callers(&found, "state::get"), Some(json!(["w::a"])));
    assert_eq!(callers(&found, "http::post"), Some(json!(["w::b"])));
}

/// A parameter that a `let` gives another value is not known; a conversion of
/// it (`let worker = worker.into()`) keeps it.
#[test]
fn a_rebound_parameter_is_not_known() {
    let base = base();
    let root = repository(
        &base,
        "rebound",
        &[(
            "w/src/main.rs",
            r#"fn main() {
    reg(&iii, "w");
    keep(&iii, "w");
    set(&iii, "w");
}

fn reg(iii: &IIIClient, worker: &str) {
    let worker = format!("{worker}-x");
    iii.register_function(format!("{worker}::a"), RegisterFunction::new(|x| x));
}

fn keep(iii: &IIIClient, worker: &str) {
    let worker: String = worker.into();
    iii.register_function(format!("{worker}::b"), RegisterFunction::new(|x| x));
}

fn set(iii: &IIIClient, mut worker: String) {
    worker = format!("{worker}-y");
    iii.register_function(format!("{worker}::c"), RegisterFunction::new(|x| x));
}
"#,
        )],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(ids(&found), ["w::b"], "{found:#}");
    assert_eq!(unread_lines(&found), [9, 19], "{found:#}");
}

/// A path dependency in the worker folder is read once, with the worker; one
/// under a folder that the scan skips (`vendor/`) is not read; its own path
/// dependencies are. The SDK as a path dependency is not read, and a
/// `#[cfg(test)]` module of a dependency is test code.
#[test]
fn inner_vendored_sdk_and_test_code_of_dependencies() {
    let register = |id: &str| {
        format!(
            "pub fn r(iii: &IIIClient) {{\n    iii.register_function(\"{id}\", RegisterFunction::new(|x| x));\n}}\n"
        )
    };
    let inner = register("w::inner");
    let vendored = register("w::vendored");
    let sdk = register("w::sdk");
    let far = register("w::far");
    let tested = format!(
        "{}\n#[cfg(test)]\nmod checks {{\n    fn t() {{ iii.register_function(\"w::test\", RegisterFunction::new(|x| x)); }}\n}}\n",
        register("w::tested")
    );
    let base = base();
    let root = repository(
        &base,
        "inner",
        &[
            (".git/", ""),
            (
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n\n[dependencies]\ninner = { path = \"crates/inner\" }\nvend = { path = \"../vendor/vend\" }\niii-sdk = { path = \"../sdk/rust\" }\ntested = { path = \"../crates/tested\" }\n",
            ),
            ("w/src/main.rs", "fn main() {}\n"),
            (
                "w/crates/inner/Cargo.toml",
                "[package]\nname = \"inner\"\n\n[dependencies]\nfar = { path = \"../../../crates/far\" }\n",
            ),
            ("w/crates/inner/src/lib.rs", &inner),
            ("crates/far/Cargo.toml", "[package]\nname = \"far\"\n"),
            ("crates/far/src/lib.rs", &far),
            ("vendor/vend/Cargo.toml", "[package]\nname = \"vend\"\n"),
            ("vendor/vend/src/lib.rs", &vendored),
            ("sdk/rust/Cargo.toml", "[package]\nname = \"iii-sdk\"\n"),
            ("sdk/rust/src/lib.rs", &sdk),
            ("crates/tested/Cargo.toml", "[package]\nname = \"tested\"\n"),
            ("crates/tested/src/lib.rs", &tested),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(
        ids(&found),
        ["w::far", "w::inner", "w::tested"],
        "{found:#}"
    );
    assert_eq!(
        found["functions"]["w::inner"],
        json!([["crates/inner/src/lib.rs", 2, 2]]),
        "read once, as the worker's: {found:#}"
    );
}

/// A Cargo.toml that links out of the repository is not read, as a folder
/// that links out of it.
#[cfg(unix)]
#[test]
fn a_cargo_toml_that_links_out_is_not_read() {
    use std::os::unix::fs::symlink;
    let base = base();
    let outside = repository(
        &base,
        "outside-toml",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"far\"\n\n[dependencies]\nfar = { path = \"far\" }\n",
            ),
            ("far/Cargo.toml", UI_TOML),
            ("far/src/lib.rs", UI_LIB),
        ],
    );
    let root = repository(&base, "toml-link", &console_ui_files());
    fs::remove_file(root.join("crates/ui/Cargo.toml")).expect("remove");
    symlink(
        outside.join("Cargo.toml"),
        root.join("crates/ui/Cargo.toml"),
    )
    .expect("link");
    let found = scan_json(&root.join("w"));
    assert!(
        found["functions"].get("w::ui-content").is_none(),
        "{found:#}"
    );
}

/// Two crates that call one path dependency by two names: it is read once,
/// and a call by either name is a call of its code.
#[test]
fn a_dependency_keeps_each_name_that_calls_it() {
    let base = base();
    let root = repository(
        &base,
        "aliases",
        &[
            (".git/", ""),
            (
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n\n[dependencies]\nmid = { path = \"../crates/mid\" }\nfirst = { path = \"../crates/ui\", package = \"my-ui\" }\n",
            ),
            (
                "w/src/main.rs",
                "fn main() {\n    iii.register_function(\"w::own\", RegisterFunction::new(own));\n}\n\nfn own(input: In) -> Out {\n    mid::go(input)\n}\n",
            ),
            (
                "crates/mid/Cargo.toml",
                "[package]\nname = \"mid\"\n\n[dependencies]\nsecond = { path = \"../ui\", package = \"my-ui\" }\n",
            ),
            (
                "crates/mid/src/lib.rs",
                "pub fn go(input: In) -> Out {\n    second::fetch(input)\n}\n",
            ),
            ("crates/ui/Cargo.toml", UI_TOML),
            ("crates/ui/src/lib.rs", UI_LIB),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(
        callers(&found, "state::get"),
        Some(json!(["w::own"])),
        "{found:#}"
    );
}

/// A constant of a path dependency does not replace the worker's constant of
/// the same name.
#[test]
fn a_constant_of_a_dependency_keeps_the_worker_constant() {
    let base = base();
    let root = repository(
        &base,
        "constants",
        &[
            (".git/", ""),
            ("w/Cargo.toml", WORKER_TOML),
            (
                "w/src/main.rs",
                "const ID: &str = \"w::real\";\n\nfn main() {\n    iii.register_function(ID, RegisterFunction::new(|x| x));\n}\n",
            ),
            ("crates/ui/Cargo.toml", UI_TOML),
            (
                "crates/ui/src/lib.rs",
                "const ID: &str = \"dep::other\";\n\npub fn id() -> &'static str {\n    ID\n}\n",
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(ids(&found), ["w::real"], "{found:#}");
}

/// A type of the worker and a type of a path dependency with one name: the
/// field values of the other crate are not ids of the registration.
#[test]
fn field_values_are_of_the_crate_of_the_registration() {
    let base = base();
    let root = repository(
        &base,
        "field-crates",
        &[
            (".git/", ""),
            ("w/Cargo.toml", WORKER_TOML),
            (
                "w/src/main.rs",
                "struct Config { id: String }\n\nimpl Config {\n    fn register(&self, iii: &IIIClient) {\n        iii.register_function(self.id.clone(), RegisterFunction::new(|x| x));\n    }\n}\n\nfn main() {\n    let c = Config { id: \"w::real\".to_string() };\n    c.register(&iii);\n}\n",
            ),
            ("crates/ui/Cargo.toml", UI_TOML),
            (
                "crates/ui/src/lib.rs",
                "pub struct Config { id: String }\n\npub fn make() -> Config {\n    Config { id: \"dep::other\".to_string() }\n}\n",
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(ids(&found), ["w::real"], "{found:#}");
}

/// More format and helper cases: one parameter twice; a helper that changes
/// the parameter before it passes it on; a field binding that a later `let`
/// changes; and a private helper registration with two callers.
#[test]
fn format_parameters_bindings_and_private() {
    let base = base();
    let root = repository(
        &base,
        "more",
        &[(
            "w/src/main.rs",
            r#"fn main() {
    twice(&iii, "w");
    relay(&iii, "w");
    hidden(&iii, "a");
    hidden(&iii, "b");
}

fn twice(iii: &IIIClient, worker: &str) {
    iii.register_function(format!("{worker}::{worker}"), RegisterFunction::new(|x| x));
}

fn relay(iii: &IIIClient, mut worker: &str) {
    worker = "other";
    reg(iii, worker);
}

fn reg(iii: &IIIClient, worker: &str) {
    iii.register_function(format!("{worker}::relayed"), RegisterFunction::new(|x| x));
}

fn hidden(iii: &IIIClient, worker: &str) {
    iii.register_function(format!("{worker}::save"), RegisterFunction::new(|x| x).private());
}

struct Ui { id: String }

impl Ui {
    fn new() -> Self {
        Ui { id: "w::field".to_string() }
    }

    fn register(&self, iii: &IIIClient) {
        let Self { id, .. } = self;
        let id = compute(id);
        iii.register_function(id, RegisterFunction::new(|x| x));
    }
}
"#,
        )],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(ids(&found), ["a::save", "b::save", "w::w"], "{found:#}");
    assert_eq!(unread_lines(&found), [14, 35], "{found:#}");
    assert_eq!(found["private"], json!(["a::save", "b::save"]), "{found:#}");
}

/// The folders that the coverage instruments are the ones that the scan reads:
/// a dependency in the worker folder and one out of it; not the SDK, not a
/// vendored one, not a registry crate.
#[test]
fn the_folders_to_instrument_are_the_ones_that_the_scan_reads() {
    let base = base();
    let root = repository(
        &base,
        "folders",
        &[
            (".git/", ""),
            (
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n\n[dependencies]\ninner = { path = \"crates/inner\" }\nui = { path = \"../crates/ui\" }\nvend = { path = \"../vendor/vend\" }\niii-sdk = { path = \"../sdk/rust\" }\nserde = \"1\"\n",
            ),
            ("w/src/main.rs", "fn main() {}\n"),
            ("w/crates/inner/Cargo.toml", "[package]\nname = \"inner\"\n"),
            ("crates/ui/Cargo.toml", UI_TOML),
            ("vendor/vend/Cargo.toml", "[package]\nname = \"vend\"\n"),
            ("sdk/rust/Cargo.toml", "[package]\nname = \"iii-sdk\"\n"),
        ],
    );
    let folders = iii_fx_scan::path_dependency_folders(&root.join("w")).expect("the folders");
    assert_eq!(
        folders,
        [root.join("w/crates/inner"), root.join("crates/ui")]
    );
}

/// Code of a path dependency cannot name the worker's code: its `guard.get(..)`
/// is not the worker's `get`. A method of an `impl` of a trait that the
/// dependency can see (its own, or one of `std`) can still run from it.
#[test]
fn a_dependency_does_not_reach_the_worker_code() {
    let base = base();
    let root = repository(
        &base,
        "sees",
        &[
            (".git/", ""),
            ("w/Cargo.toml", WORKER_TOML),
            (
                "w/src/main.rs",
                r#"fn main() {
    my_ui::register(&iii);
}

trait Adapter {
    fn get(&self, key: &str) -> Out;
}

impl Adapter for Kv {
    fn get(&self, key: &str) -> Out {
        iii.call(CallRequest::new("redis::get", key))
    }
}

impl my_ui::Render for Kv {
    fn render(&self) -> Out {
        iii.call(CallRequest::new("render::draw", x))
    }
}

impl std::fmt::Display for Kv {
    fn fmt(&self, f: &mut Formatter) -> Out {
        iii.call(CallRequest::new("fmt::write", x))
    }
}

fn helper() -> Out {
    iii.call(CallRequest::new("helper::run", x))
}
"#,
            ),
            ("crates/ui/Cargo.toml", UI_TOML),
            (
                "crates/ui/src/lib.rs",
                r#"pub trait Render {
    fn render(&self) -> Out;
}

pub fn register(iii: &IIIClient) {
    iii.register_function("w::ui-content", RegisterFunction::new(content));
}

fn content(input: In) -> Out {
    let guard = map.read();
    guard.get(input.path);
    view.render();
    value.fmt(f);
    helper();
}
"#,
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(callers(&found, "redis::get"), Some(json!([])), "{found:#}");
    assert_eq!(callers(&found, "helper::run"), Some(json!([])), "{found:#}");
    assert_eq!(
        callers(&found, "render::draw"),
        Some(json!(["w::ui-content"])),
        "{found:#}"
    );
    assert_eq!(
        callers(&found, "fmt::write"),
        Some(json!(["w::ui-content"])),
        "{found:#}"
    );
}

/// An impl of a trait by a path out of its crate (`tower::Service`,
/// `my_ui::UiStore`) can be of another trait than the worker's own trait of
/// the same name: a dependency still reaches it. A dependency that uses a
/// crate that the scan does not read (`vendor/`) can name any code.
#[test]
fn a_trait_of_the_same_name_or_an_unread_crate_keeps_the_reach() {
    let base = base();
    let worker = r#"fn main() {
    my_ui::register(&iii);
}

trait Service {
    fn other(&self);
}

trait UiStore {
    fn other(&self);
}

impl tower::Service<Req> for Api {
    fn call(&self, req: Req) -> Out {
        iii.call(CallRequest::new("api::call", req))
    }
}

impl my_ui::UiStore for Kv {
    fn load(&self) -> Out {
        iii.call(CallRequest::new("kv::load", x))
    }
}

fn helper() -> Out {
    iii.call(CallRequest::new("helper::run", x))
}
"#;
    let ui = r#"pub use core::Store as UiStore;

pub fn register(iii: &IIIClient) {
    iii.register_function("w::ui-content", RegisterFunction::new(content));
}

fn content(input: In) -> Out {
    svc.call(input);
    store.load();
    helper();
}
"#;
    let root = repository(
        &base,
        "same-name",
        &[
            (".git/", ""),
            ("w/Cargo.toml", WORKER_TOML),
            ("w/src/main.rs", worker),
            ("crates/ui/Cargo.toml", UI_TOML),
            ("crates/ui/src/lib.rs", ui),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(
        callers(&found, "api::call"),
        Some(json!(["w::ui-content"])),
        "{found:#}"
    );
    assert_eq!(
        callers(&found, "kv::load"),
        Some(json!(["w::ui-content"])),
        "{found:#}"
    );
    assert_eq!(callers(&found, "helper::run"), Some(json!([])), "{found:#}");

    let unread = repository(
        &base,
        "unread-edge",
        &[
            (".git/", ""),
            ("w/Cargo.toml", WORKER_TOML),
            ("w/src/main.rs", worker),
            (
                "crates/ui/Cargo.toml",
                "[package]\nname = \"my-ui\"\n\n[dependencies]\nv = { path = \"../../vendor/v\" }\n",
            ),
            ("crates/ui/src/lib.rs", ui),
            ("vendor/v/Cargo.toml", "[package]\nname = \"v\"\n"),
        ],
    );
    let found = scan_json(&unread.join("w"));
    assert_eq!(
        callers(&found, "helper::run"),
        Some(json!(["w::ui-content"])),
        "{found:#}"
    );
}

/// A worker that imports a dependency's trait under another name, and also has
/// its own trait of that name in another module: the impl can be of the
/// dependency's trait, and stays in the dependency's reach.
#[test]
fn an_imported_trait_alias_keeps_the_reach() {
    let base = base();
    let root = repository(
        &base,
        "alias",
        &[
            (".git/", ""),
            ("w/Cargo.toml", WORKER_TOML),
            (
                "w/src/main.rs",
                r#"use my_ui::Render as Adapter;

mod other {
    pub trait Adapter {
        fn x(&self);
    }
}

fn main() {
    my_ui::register(&iii);
}

impl Adapter for Kv {
    fn render(&self) -> Out {
        iii.call(CallRequest::new("render::draw", x))
    }
}
"#,
            ),
            ("crates/ui/Cargo.toml", UI_TOML),
            (
                "crates/ui/src/lib.rs",
                r#"pub trait Render {
    fn render(&self) -> Out;
}

pub fn register(iii: &IIIClient) {
    iii.register_function("w::ui-content", RegisterFunction::new(content));
}

fn content(input: In) -> Out {
    view.render();
}
"#,
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(
        callers(&found, "render::draw"),
        Some(json!(["w::ui-content"])),
        "{found:#}"
    );
}

/// When the walk stops at the most dependencies, a dependency whose
/// Cargo.toml it did not read has edges that are not known: it can name any
/// code.
#[test]
fn a_dependency_past_the_limit_can_name_any_code() {
    let base = base();
    let mut files: Vec<(String, String)> = vec![
        (".git/".into(), String::new()),
        (
            "w/src/main.rs".into(),
            "fn main() {\n    d00::register(&iii);\n}\n".into(),
        ),
    ];
    let mut worker = String::from("[package]\nname = \"w\"\n\n[dependencies]\n");
    for i in 0..iii_fx_scan::MOST_DEPENDENCIES {
        worker.push_str(&format!("d{i:02} = {{ path = \"../crates/d{i:02}\" }}\n"));
    }
    files.push(("w/Cargo.toml".into(), worker));
    for i in 0..iii_fx_scan::MOST_DEPENDENCIES {
        let mut toml = format!("[package]\nname = \"d{i:02}\"\n");
        let mut lib = String::new();
        if i == 0 {
            // d00 adds one crate more: the walk stops in d00, before d01's Cargo.toml.
            toml.push_str("\n[dependencies]\nextra = { path = \"../extra\" }\n");
            lib.push_str("pub fn register(iii: &IIIClient) {\n    iii.register_function(\"w::d\", RegisterFunction::new(content));\n}\n\nfn content(input: In) -> Out {\n    d01::go(input)\n}\n");
        }
        if i == 1 {
            toml.push_str("\n[dependencies]\nd02 = { path = \"../d02\" }\n");
            lib.push_str("pub fn go(input: In) -> Out {\n    d02::far(input)\n}\n");
        }
        if i == 2 {
            lib.push_str("pub fn far(input: In) -> Out {\n    iii.call(CallRequest::new(\"far::call\", input))\n}\n");
        }
        files.push((format!("crates/d{i:02}/Cargo.toml"), toml));
        files.push((format!("crates/d{i:02}/src/lib.rs"), lib));
    }
    files.push((
        "crates/extra/Cargo.toml".into(),
        "[package]\nname = \"extra\"\n".into(),
    ));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let root = repository(&base, "limit", &refs);
    let found = scan_json(&root.join("w"));
    assert_eq!(
        callers(&found, "far::call"),
        Some(json!(["w::d"])),
        "{found:#}"
    );
}
