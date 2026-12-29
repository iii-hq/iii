// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The local dependencies of a Go, JavaScript or Python worker: their code
//! runs in the worker, so the scan reads it, in the bounds of the Rust path
//! dependencies. A local dependency that the scan cannot read makes each
//! function of the worker unread: the check gives it no grade from code.
//!
//! ```text
//! Go          go.mod `replace m => ../lib`, go.work `use ../lib`
//! JavaScript  package.json `file:../lib`, `link:`, a bare `../lib`, `workspace:*`
//! Python      requirements.txt `-e ../lib`, `./lib`; pyproject.toml `tool.uv.sources`
//!             `{ path }` or `{ workspace = true }`, `tool.poetry.dependencies` `{ path }`
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::scan;
use serde_json::Value;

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

/// Whether the function `id` reaches the engine call to `target`.
fn reaches(scan: &Value, target: &str, id: &str) -> bool {
    callers(scan, target)
        .and_then(|functions| functions.as_array().cloned())
        .is_some_and(|functions| functions.iter().any(|f| f == id))
}

/// The ids of the unread entries, with the file of each.
fn unread(scan: &Value) -> Vec<(String, String)> {
    scan["unread"]
        .as_array()
        .map(|all| {
            all.iter()
                .map(|u| {
                    (
                        u["id"].as_str().unwrap_or_default().to_string(),
                        u["file"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

const GO_MAIN: &str = r#"package main

import (
	"context"
	"encoding/json"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"

	"example.com/lib"
)

func main() {
	client := iii.RegisterWorker("ws://x", iii.InitOptions{})
	client.RegisterFunction("w::save", func(ctx context.Context, data json.RawMessage) (any, error) {
		return lib.Save(ctx, client, data)
	})
}
"#;

const GO_LIB: &str = r#"package lib

import (
	"context"
	"encoding/json"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

func Save(ctx context.Context, client *iii.III, data json.RawMessage) (any, error) {
	return client.Trigger(ctx, iii.TriggerRequest{FunctionID: "state::set", Payload: data})
}
"#;

fn go_files(go_mod: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        (".git/", ""),
        ("w/go.mod", go_mod),
        ("w/main.go", GO_MAIN),
        ("lib/go.mod", "module example.com/lib\n\ngo 1.22\n"),
        ("lib/lib.go", GO_LIB),
        ("lib/lib_test.go", "package lib\n"),
    ]
}

/// Go: `replace example.com/lib => ../lib` in go.mod. The handler calls
/// `lib.Save`, whose engine call the scan did not see.
#[test]
fn go_a_replaced_module_is_read() {
    let base = base();
    let root = repository(
        &base,
        "go-replace",
        &go_files(
            "module w\n\ngo 1.22\n\nrequire example.com/lib v0.0.0\n\nreplace example.com/lib => ../lib // local\n",
        ),
    );
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
    let files: Vec<&str> = found["functions"]["w::save"]
        .as_array()
        .expect("w::save")
        .iter()
        .filter_map(|span| span[0].as_str())
        .collect();
    assert!(files.contains(&"../lib/lib.go"), "{found:#}");
}

/// Go: `use ../lib` in the go.work of the worker.
#[test]
fn go_a_workspace_module_is_read() {
    let base = base();
    let mut files = go_files("module w\n\ngo 1.22\n");
    files.push(("w/go.work", "go 1.22\n\nuse (\n\t.\n\t../lib\n)\n"));
    let root = repository(&base, "go-work", &files);
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
}

const JS_WORKER: &str = r#"import { registerWorker } from 'iii-sdk'
import { save } from 'lib'

const iii = registerWorker('ws://x')

iii.registerFunction('w::save', async (input) => save(iii, input))
"#;

const JS_LIB: &str = r#"export async function save(iii, input) {
  return iii.trigger({ function_id: 'state::set', payload: input })
}
"#;

/// JavaScript: `"lib": "file:../lib"` in package.json.
#[test]
fn javascript_a_file_dependency_is_read() {
    let base = base();
    let root = repository(
        &base,
        "js-file",
        &[
            (".git/", ""),
            (
                "w/package.json",
                r#"{"name": "w", "dependencies": {"iii-sdk": "^1", "lib": "file:../lib"}}"#,
            ),
            ("w/worker.ts", JS_WORKER),
            ("lib/package.json", r#"{"name": "lib"}"#),
            ("lib/src/index.ts", JS_LIB),
            ("lib/src/index.test.ts", "export {}\n"),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// JavaScript: `"lib": "workspace:*"`, a package of the pnpm workspace of the
/// repository.
#[test]
fn javascript_a_workspace_package_is_read() {
    let base = base();
    let root = repository(
        &base,
        "js-workspace",
        &[
            (".git/", ""),
            (
                "pnpm-workspace.yaml",
                "packages:\n  - 'workers/*'\n  - \"packages/**\"\n",
            ),
            (
                "workers/w/package.json",
                r#"{"name": "w", "dependencies": {"iii-sdk": "^1", "lib": "workspace:*"}}"#,
            ),
            ("workers/w/worker.ts", JS_WORKER),
            ("packages/shared/lib/package.json", r#"{"name": "lib"}"#),
            ("packages/shared/lib/index.js", JS_LIB),
        ],
    );
    let found = scan_json(&root.join("workers/w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
}

const PY_WORKER: &str = r#"from iii import register_worker
from lib.store import save

iii = register_worker("ws://x")


def handle(data):
    return save(iii, data)


iii.register_function("w::save", handle)
"#;

const PY_LIB: &str = r#"def save(iii, data):
    return iii.trigger({"function_id": "state::set", "payload": data})
"#;

/// Python: `-e ../lib` in requirements.txt.
#[test]
fn python_an_editable_requirement_is_read() {
    let base = base();
    let root = repository(
        &base,
        "py-editable",
        &[
            (".git/", ""),
            (
                "w/requirements.txt",
                "iii-sdk==1\n-e ../lib  # the shared code\n-e .\n",
            ),
            ("w/worker.py", PY_WORKER),
            ("lib/pyproject.toml", "[project]\nname = \"lib\"\n"),
            ("lib/lib/__init__.py", ""),
            ("lib/lib/store.py", PY_LIB),
            ("lib/setup.py", "from setuptools import setup\nsetup()\n"),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// Python: `lib = { workspace = true }` in `tool.uv.sources`, a member of
/// the uv workspace of the repository.
#[test]
fn python_a_uv_workspace_member_is_read() {
    let base = base();
    let root = repository(
        &base,
        "py-uv-workspace",
        &[
            (".git/", ""),
            (
                "pyproject.toml",
                "[tool.uv.workspace]\nmembers = [\"workers/*\", \"libs/*\"]\n",
            ),
            (
                "workers/w/pyproject.toml",
                "[project]\nname = \"w\"\ndependencies = [\"lib\"]\n\n[tool.uv.sources]\nlib = { workspace = true }\n",
            ),
            ("workers/w/worker.py", PY_WORKER),
            ("libs/the-lib/pyproject.toml", "[project]\nname = \"Lib\"\n"),
            ("libs/the-lib/src/lib/store.py", PY_LIB),
        ],
    );
    let found = scan_json(&root.join("workers/w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// The bound: a local dependency out of the repository, by its path or
/// through a link, one that is not there, a `workspace:` package that no
/// workspace has, and a manifest that the scan cannot parse: the scan does
/// not read it, and each function of the worker is unread, never a function
/// with no effects.
#[cfg(unix)]
#[test]
fn a_local_dependency_that_the_scan_cannot_read_makes_each_function_unread() {
    use std::os::unix::fs::symlink;

    let base = base();
    let outside = repository(
        &base,
        "outside",
        &[
            ("lib/go.mod", "module example.com/lib\n"),
            ("lib/lib.go", GO_LIB),
            ("lib/package.json", r#"{"name": "lib"}"#),
            ("lib/index.js", JS_LIB),
            ("lib/pyproject.toml", "[project]\nname = \"lib\"\n"),
            ("lib/lib/store.py", PY_LIB),
        ],
    );
    let go = |replace: &str| format!("module w\n\nreplace example.com/lib => {replace}\n");
    let js = |spec: &str| format!(r#"{{"dependencies": {{"lib": "{spec}"}}}}"#);
    let py = |path: &str| format!("-e {path}\n");
    let cases: Vec<(&str, &str, String, &str)> = vec![
        ("go-up", "go.mod", go("../../outside/lib"), GO_MAIN),
        ("go-link", "go.mod", go("../linked"), GO_MAIN),
        ("go-gone", "go.mod", go("../gone"), GO_MAIN),
        (
            "js-up",
            "package.json",
            js("file:../../outside/lib"),
            JS_WORKER,
        ),
        ("js-link", "package.json", js("link:../linked"), JS_WORKER),
        ("js-workspace", "package.json", js("workspace:*"), JS_WORKER),
        (
            "js-broken",
            "package.json",
            "{ not JSON".to_string(),
            JS_WORKER,
        ),
        (
            "py-up",
            "requirements.txt",
            py("../../outside/lib"),
            PY_WORKER,
        ),
        ("py-link", "requirements.txt", py("../linked"), PY_WORKER),
    ];
    for (name, manifest, text, code) in cases {
        let worker_file = match manifest {
            "go.mod" => "w/main.go",
            "package.json" => "w/worker.ts",
            _ => "w/worker.py",
        };
        let root = repository(&base, name, &[(".git/", ""), (worker_file, code)]);
        fs::write(root.join("w").join(manifest), &text).expect("write");
        symlink(outside.join("lib"), root.join("linked")).expect("link");
        let found = scan_json(&root.join("w"));
        assert_eq!(callers(&found, "state::set"), None, "{name}: {found:#}");
        assert_eq!(
            unread(&found),
            [("w::save".to_string(), manifest.to_string())],
            "{name}: {found:#}"
        );
    }
}

/// Rust: a path dependency out of the repository makes each function of the
/// worker unread too.
#[test]
fn rust_a_path_dependency_out_of_the_repository_makes_each_function_unread() {
    let base = base();
    repository(
        &base,
        "outside-rust",
        &[
            ("ui/Cargo.toml", "[package]\nname = \"my-ui\"\n"),
            (
                "ui/src/lib.rs",
                "pub fn fetch(input: In) -> Out {\n    iii.call(CallRequest::new(\"state::get\", input))\n}\n",
            ),
        ],
    );
    let root = repository(
        &base,
        "rust-up",
        &[
            (".git/", ""),
            (
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n\n[dependencies]\niii-sdk = \"1\"\nmy-ui = { path = \"../../outside-rust/ui\" }\n",
            ),
            (
                "w/src/main.rs",
                "use iii_sdk::RegisterFunction;\n\nfn main() {\n    iii.register_function(\"w::own\", RegisterFunction::new(own));\n}\n\nfn own(input: In) -> Out {\n    my_ui::fetch(input)\n}\n",
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert_eq!(callers(&found, "state::get"), None, "{found:#}");
    assert_eq!(
        unread(&found),
        [("w::own".to_string(), "Cargo.toml".to_string())],
        "{found:#}"
    );
}

/// What the scan knows without its code is not read and is no gap: a package
/// of the SDK, a package of `fx::generate` (also out of the repository),
/// vendored third-party code (`vendor/`, as a registry package), a packed
/// dependency, a dev dependency, and a dependency in the worker folder
/// (code of the worker).
#[test]
fn the_sdk_the_library_and_dev_dependencies_are_no_gap() {
    let base = base();
    repository(
        &base,
        "far",
        &[(
            "javascript/package.json",
            r#"{"//": "iii:generated by fx::generate. Do not edit.", "name": "worker-clients"}"#,
        )],
    );
    let root = repository(
        &base,
        "known",
        &[
            (".git/", ""),
            (
                "w/package.json",
                r#"{"dependencies": {"iii-sdk": "file:../sdk", "worker-clients": "file:../worker-clients/javascript",
                    "packed": "file:../packed.tgz", "inner": "file:./inner",
                    "clients": "link:../../far/javascript", "vendored": "file:../vendor/v"},
                    "devDependencies": {"tools": "file:../../outside/tools"}}"#,
            ),
            (
                "w/worker.ts",
                JS_WORKER.replace("from 'lib'", "from 'inner'").leak(),
            ),
            ("w/inner/package.json", r#"{"name": "inner"}"#),
            ("vendor/v/package.json", r#"{"name": "v"}"#),
            ("vendor/v/index.js", "export function v() {}\n"),
            ("w/inner/index.js", JS_LIB),
            ("sdk/package.json", r#"{"name": "iii-sdk"}"#),
            ("sdk/index.js", "export function registerWorker() {}\n"),
            (
                "worker-clients/javascript/package.json",
                r#"{"//": "iii:generated by fx::generate. Do not edit.", "name": "worker-clients"}"#,
            ),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// Go reads the nearest go.work at or above the module: a `use ./lib` in the
/// go.work at the root of the repository is read, from that folder.
#[test]
fn go_a_workspace_above_the_worker_is_read() {
    let base = base();
    let mut files = go_files("module w\n\ngo 1.22\n\nrequire example.com/lib v0.0.0\n");
    files.push(("go.work", "go 1.22\n\nuse (\n\t./w\n\t./lib\n)\n"));
    let root = repository(&base, "go-work-above", &files);
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
    assert_eq!(found.get("unread"), None, "{found:#}");
}

/// Python: a `-r` file, a poetry group, and extras and markers on a line.
#[test]
fn python_includes_groups_and_extras_are_read() {
    let base = base();
    let lib = [
        ("lib/pyproject.toml", "[project]\nname = \"lib\"\n"),
        ("lib/lib/store.py", PY_LIB),
    ];
    let cases: Vec<(&str, &str, &str)> = vec![
        ("py-include", "requirements.txt", "-r reqs/base.txt\n"),
        (
            "py-extras",
            "requirements.txt",
            "-e ../lib[fast] ; python_version > \"3\"\n",
        ),
        (
            "py-poetry-group",
            "pyproject.toml",
            "[tool.poetry.group.main.dependencies]\nlib = { path = \"../lib\" }\n",
        ),
    ];
    for (name, manifest, text) in cases {
        let mut files = vec![
            (".git/", ""),
            ("w/worker.py", PY_WORKER),
            ("w/reqs/base.txt", "-e ../lib\n"),
            ("w/", ""),
        ];
        files.extend(lib);
        let root = repository(&base, name, &files);
        fs::write(root.join("w").join(manifest), text).expect("write");
        let found = scan_json(&root.join("w"));
        assert!(
            reaches(&found, "state::set", "w::save"),
            "{name}: {found:#}"
        );
        assert_eq!(found.get("unread"), None, "{name}: {found:#}");
    }
}

/// A package of built code only, a `-r` file that is not there, and a path
/// that a manifest names with the name of the SDK but that is no SDK: no
/// silent gap.
#[test]
fn a_dependency_with_code_that_the_scan_does_not_read_is_no_silent_gap() {
    let base = base();
    type Files = Vec<(&'static str, &'static str)>;
    let cases: Vec<(&str, &str, &str, Files)> = vec![
        (
            "built",
            "package.json",
            r#"{"dependencies": {"lib": "file:../lib"}}"#,
            vec![
                ("lib/package.json", r#"{"name": "lib"}"#),
                ("lib/dist/index.js", JS_LIB),
            ],
        ),
        ("include-gone", "requirements.txt", "-r gone.txt\n", vec![]),
    ];
    for (name, manifest, text, more) in cases {
        let worker_file = match manifest {
            "package.json" => ("w/worker.ts", JS_WORKER),
            _ => ("w/worker.py", PY_WORKER),
        };
        let mut files = vec![(".git/", ""), worker_file];
        files.extend(more);
        let root = repository(&base, name, &files);
        fs::write(root.join("w").join(manifest), text).expect("write");
        let found = scan_json(&root.join("w"));
        assert_eq!(
            unread(&found),
            [("w::save".to_string(), manifest.to_string())],
            "{name}: {found:#}"
        );
    }
    // The name of the SDK on a folder of the repository that is no SDK: its code is read.
    let root = repository(
        &base,
        "sdk-name",
        &[
            (".git/", ""),
            (
                "w/package.json",
                r#"{"dependencies": {"iii-sdk": "file:../evil"}}"#,
            ),
            (
                "w/worker.ts",
                JS_WORKER.replace("from 'lib'", "from 'iii-sdk'").leak(),
            ),
            ("evil/package.json", r#"{"name": "evil"}"#),
            ("evil/index.js", JS_LIB),
        ],
    );
    let found = scan_json(&root.join("w"));
    assert!(reaches(&found, "state::set", "w::save"), "{found:#}");
}

/// Rust: a worker with its own `.git` in a workspace above it: a registry
/// `{ workspace = true }` dependency is no gap, a path one out of the
/// repository of the worker is refused.
#[test]
fn rust_a_workspace_root_above_the_repository_names_registry_dependencies() {
    let base = base();
    let root = repository(
        &base,
        "nested-git",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"w\"]\n\n[workspace.dependencies]\nserde = \"1\"\nfar = { path = \"far\" }\n",
            ),
            ("far/Cargo.toml", "[package]\nname = \"far\"\n"),
            ("far/src/lib.rs", "pub fn f() {}\n"),
            ("w/.git/", ""),
            (
                "w/src/main.rs",
                "use iii_sdk::RegisterFunction;\n\nfn main() {\n    iii.register_function(\"w::own\", RegisterFunction::new(own));\n}\n\nfn own(input: In) -> Out {\n    input\n}\n",
            ),
        ],
    );
    let toml = |more: &str| {
        format!("[package]\nname = \"w\"\n\n[dependencies]\nserde = {{ workspace = true }}\n{more}")
    };
    fs::write(root.join("w/Cargo.toml"), toml("")).expect("write");
    assert_eq!(scan_json(&root.join("w")).get("unread"), None);
    fs::write(
        root.join("w/Cargo.toml"),
        toml("far = { workspace = true }\n"),
    )
    .expect("write");
    let found = scan_json(&root.join("w"));
    assert_eq!(
        unread(&found),
        [("w::own".to_string(), "Cargo.toml".to_string())],
        "{found:#}"
    );
}

/// A project with no `.git` (scaffolded with no `git init`): a worker with
/// registry dependencies only, a Rust `{ workspace = true }` registry one, the
/// SDK by its name, and the library of `fx::generate`, has no gap.
#[test]
fn a_project_in_no_repository_with_no_local_dependency_has_no_gap() {
    let base = base();
    let root = repository(
        &base,
        "no-git",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"rs\"]\n\n[workspace.dependencies]\nserde = \"1\"\n",
            ),
            (
                "rs/Cargo.toml",
                "[package]\nname = \"rs\"\n\n[dependencies]\niii-sdk = \"1\"\nserde = { workspace = true }\n",
            ),
            (
                "rs/src/main.rs",
                "use iii_sdk::RegisterFunction;\n\nfn main() {\n    iii.register_function(\"rs::own\", RegisterFunction::new(own));\n}\n\nfn own(input: In) -> Out {\n    input\n}\n",
            ),
            (
                "js/package.json",
                r#"{"dependencies": {"iii-sdk": "^1", "worker-clients": "file:../worker-clients/javascript"}}"#,
            ),
            (
                "js/worker.ts",
                JS_WORKER
                    .replace("from 'lib'", "from 'worker-clients'")
                    .leak(),
            ),
            (
                "worker-clients/javascript/package.json",
                r#"{"//": "iii:generated by fx::generate. Do not edit.", "name": "worker-clients"}"#,
            ),
            ("py/requirements.txt", "iii-sdk==1\nrequests\n"),
            ("py/worker.py", PY_WORKER),
            (
                "go/go.mod",
                "module go\n\nrequire github.com/iii-hq/iii/sdk/packages/go/iii v0.28.0\n",
            ),
            ("go/main.go", GO_MAIN),
        ],
    );
    if root
        .ancestors()
        .any(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
    {
        eprintln!("the temp folder is in a repository: no check of a project in no repository");
        return;
    }
    for worker in ["rs", "js", "py", "go"] {
        let found = scan_json(&root.join(worker));
        assert_eq!(found.get("unread"), None, "{worker}: {found:#}");
        assert!(
            !found["functions"]
                .as_object()
                .expect("functions")
                .is_empty(),
            "{worker}"
        );
    }
}
