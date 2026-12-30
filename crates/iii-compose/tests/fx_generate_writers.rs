// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::generate` for the Rust, Python and Go targets, with no daemon: the
//! library of the six fixture interfaces, its golden files
//! (`tests/fx/generate/<target>/`), and the rules of each language.
//!
//! `FX_GENERATE_BLESS=1` writes the golden files again, with `{SDK}` for the
//! iii-sdk of the Python library of this tree. The tests that build a consumer of a
//! library (cargo, mypy, go) are ignored: they need the tooling of each
//! language. The tests that call the SDK test engine need
//! `III_FX_ENGINE_URL` too (`ws://127.0.0.1:49199`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use iii_compose::fx::Place;
use iii_compose::fx::error::FxError;
use iii_compose::fx::generate::python::sdk_requirement;
use iii_compose::fx::generate::sdk::{Published, published, tree_version};
use iii_compose::fx::generate::{GenerateRequest, GenerateResult, Install, generate};

/// The fixture workers, and the language of each one (`None`: a package).
const WORKERS: [(&str, Option<&str>); 6] = [
    ("audit", Some("python")),
    ("http", None),
    ("notes", Some("rust")),
    ("orders", Some("typescript")),
    ("state", Some("rust")),
    ("stock", Some("go")),
];

const TARGETS: [&str; 3] = ["rust", "python", "go"];

/// The iii-sdk of the Rust workers of the project, and the Go SDK of its Go worker.
const RUST_SDK: &str = "iii-sdk = \"=0.28.0-alpha.4\"\n";
const GO_SDK: &str = "v0.28.0-alpha.4";

/// The golden files have this in place of the iii-sdk of the Python library:
/// the version of this tree, which each release changes. The Rust and Go SDKs
/// above come from the fixture workers, not from the tree.
const SDK: &str = "{SDK}";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fx")
}

fn tree() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn golden(target: &str) -> PathBuf {
    fixtures().join("generate").join(target)
}

fn library(root: &Path, target: &str) -> PathBuf {
    root.join("worker-clients").join(target)
}

fn cargo_toml(dependency: &str) -> String {
    format!(
        "[package]\nname = \"w\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependency}"
    )
}

fn go_mod(version: &str) -> String {
    format!(
        "module stock\n\ngo 1.26.0\n\nrequire github.com/iii-hq/iii/sdk/packages/go/iii {version}\n"
    )
}

/// A project of the six fixtures: the compose file, and a folder for each
/// worker with `iii.worker.yaml`, `interface.json`, and the SDK of its language.
fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a temp folder");
    let mut compose = String::from("containers:\n");
    for (name, language) in WORKERS {
        let folder = match language {
            Some(language) => {
                compose.push_str(&format!("  {name}:\n    worker: path://workers/{name}\n"));
                let folder = root.path().join("workers").join(name);
                fs::create_dir_all(&folder).expect("folder");
                fs::write(
                    folder.join("iii.worker.yaml"),
                    format!("name: {name}\nlanguage: {language}\n"),
                )
                .expect("manifest");
                match language {
                    "rust" => fs::write(folder.join("Cargo.toml"), cargo_toml(RUST_SDK)),
                    "go" => fs::write(folder.join("go.mod"), go_mod(GO_SDK)),
                    _ => Ok(()),
                }
                .expect("the SDK");
                folder
            }
            None => {
                compose.push_str(&format!(
                    "  {name}:\n    worker: package://{name}\n    version: 0.23.6\n"
                ));
                let folder = root.path().join(".iii/workers").join(name);
                fs::create_dir_all(&folder).expect("folder");
                folder
            }
        };
        fs::copy(
            fixtures().join(name).join("interface.json"),
            folder.join("interface.json"),
        )
        .expect("interface");
    }
    fs::write(root.path().join("worker-compose.yaml"), compose).expect("compose");
    root
}

/// A project in `root`: each worker, of `language`, with an interface of
/// these function ids.
fn small_project(root: &Path, language: &str, workers: &[(&str, &[&str])]) -> PathBuf {
    let mut compose = String::from("containers:\n");
    for (name, ids) in workers {
        compose.push_str(&format!("  {name}:\n    worker: path://workers/{name}\n"));
        let folder = root.join("workers").join(name);
        fs::create_dir_all(&folder).expect("folder");
        fs::write(
            folder.join("iii.worker.yaml"),
            format!("name: {name}\nlanguage: {language}\n"),
        )
        .expect("manifest");
        let functions: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect();
        fs::write(
            folder.join("interface.json"),
            serde_json::json!({ "functions": functions }).to_string(),
        )
        .expect("interface");
    }
    fs::write(root.join("worker-compose.yaml"), compose).expect("compose");
    root.to_path_buf()
}

fn place(root: &Path) -> Place {
    Place {
        compose: Some(root.join("worker-compose.yaml")),
        working: root.to_path_buf(),
    }
}

fn request(target: &str, workers: &[&str]) -> GenerateRequest {
    GenerateRequest {
        file: None,
        target: target.into(),
        workers: workers.iter().map(|w| w.to_string()).collect(),
        ..GenerateRequest::default()
    }
}

fn run(root: &Path, target: &str, workers: &[&str]) -> GenerateResult {
    generate(&request(target, workers), &place(root)).expect("generated")
}

fn run_err(root: &Path, target: &str, workers: &[&str]) -> FxError {
    generate(&request(target, workers), &place(root)).expect_err("an error")
}

/// The files under a folder, by path with `/`, with their text.
fn files(folder: &Path) -> Vec<(String, String)> {
    fn walk(folder: &Path, prefix: &str, out: &mut Vec<(String, String)>) {
        for entry in fs::read_dir(folder).expect("read the folder") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), &format!("{name}/"), out);
            } else {
                out.push((name, fs::read_to_string(entry.path()).expect("read")));
            }
        }
    }
    let mut out = Vec::new();
    walk(folder, "", &mut out);
    out.sort();
    out
}

/// The files of a library, with the iii-sdk of the Python library of this
/// tree, or none, as [`SDK`].
fn versionless(folder: &Path) -> Vec<(String, String)> {
    let sdk = sdk_requirement(&tree_version(), published(&tree_version()))
        .map_or_else(String::new, |sdk| format!("\"{sdk}\", "));
    let from = format!("\ndependencies = [{sdk}\"typing");
    let to = format!("\ndependencies = [\"{SDK}\", \"typing");
    files(folder)
        .into_iter()
        .map(|(name, text)| (name, text.replace(&from, &to)))
        .collect()
}

fn names(folder: &Path) -> Vec<String> {
    files(folder).into_iter().map(|(name, _)| name).collect()
}

fn all() -> Vec<&'static str> {
    WORKERS.iter().map(|(name, _)| *name).collect()
}

#[test]
fn the_library_of_the_six_fixtures_is_the_golden_library_in_each_target() {
    let root = project();
    for target in TARGETS {
        let result = run(root.path(), target, &all());
        let library = library(root.path(), target);
        let made = versionless(&library);
        if std::env::var_os("FX_GENERATE_BLESS").is_some() {
            let _ = fs::remove_dir_all(golden(target));
            for (name, text) in &made {
                let path = golden(target).join(name);
                fs::create_dir_all(path.parent().expect("a parent")).expect("golden folder");
                fs::write(path, text).expect("bless");
            }
        }
        let expected = versionless(&golden(target));
        assert_eq!(
            made.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            expected.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            "{target}"
        );
        for ((name, made), (_, expected)) in made.iter().zip(&expected) {
            assert_eq!(made, expected, "{target}: {name} is not the golden file");
        }
        assert_eq!(result.target, target);
        assert_eq!(result.workers, all());
        assert_eq!(result.written.len(), made.len(), "{target}");
        assert!(result.removed.is_empty(), "{target}");
        let stale = result
            .warnings
            .iter()
            .filter(|w| w.contains("is older than the source"))
            .count();
        // The Python library names no iii-sdk for an iii built from source.
        let source = target == "python" && published(&tree_version()) == Published::Nowhere;
        assert_eq!(
            (stale, result.warnings.len()),
            (5, 5 + usize::from(source)),
            "{:?}",
            result.warnings
        );
    }
}

#[test]
fn each_target_names_the_install_of_its_workers() {
    let root = project();
    let install = |worker: &str, command: &str| Install {
        worker: worker.into(),
        folder: format!("workers/{worker}"),
        command: command.into(),
    };
    assert_eq!(
        run(root.path(), "rust", &all()).installs,
        [
            install("notes", "cargo add --path ../../worker-clients/rust"),
            install("state", "cargo add --path ../../worker-clients/rust"),
        ]
    );
    assert_eq!(
        run(root.path(), "python", &all()).installs,
        [install(
            "audit",
            "pip install -e ../../worker-clients/python"
        )]
    );
    assert_eq!(
        run(root.path(), "go", &all()).installs,
        [install(
            "stock",
            "go mod edit -require=worker-clients@v0.0.0 -replace=worker-clients=../../worker-clients/go"
        )]
    );
}

/// `worker-clients` links to `shared/clients`, with a worker in the compose
/// folder and one in `workers/other`. The library is written in the target of
/// the link, and each install goes through the link: the VM of `fx::check`
/// has the library there.
#[cfg(unix)]
#[test]
fn a_linked_library_installs_through_its_link_in_each_target() {
    use iii_compose::config::ComposeFile;
    use iii_compose::fx::clients::{guest_path_in, guest_place, library_of};
    use iii_compose::fx::vm::WORK;
    let targets = [
        ("javascript", "typescript", "npm install "),
        ("rust", "rust", "cargo add --path "),
        ("python", "python", "pip install -e "),
        (
            "go",
            "go",
            "go mod edit -require=worker-clients@v0.0.0 -replace=worker-clients=",
        ),
    ];
    for (target, language, command) in targets {
        let dir = tempfile::tempdir().expect("a temp folder");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        fs::write(
            root.join("worker-compose.yaml"),
            "containers:\n  web:\n    worker: path://.\n  other:\n    worker: path://workers/other\n",
        )
        .expect("compose");
        let workers = [(root.clone(), "web"), (root.join("workers/other"), "other")];
        for (folder, name) in &workers {
            fs::create_dir_all(folder).expect("folder");
            fs::write(
                folder.join("iii.worker.yaml"),
                format!("name: {name}\nlanguage: {language}\n"),
            )
            .expect("manifest");
            let id = format!("{name}::get");
            fs::write(
                folder.join("interface.json"),
                serde_json::json!({ "functions": [{ "id": id }] }).to_string(),
            )
            .expect("interface");
            match language {
                "rust" => fs::write(folder.join("Cargo.toml"), cargo_toml(RUST_SDK)),
                "go" => fs::write(folder.join("go.mod"), go_mod(GO_SDK)),
                _ => Ok(()),
            }
            .expect("the SDK");
        }
        fs::create_dir_all(root.join("shared/clients")).expect("folder");
        std::os::unix::fs::symlink("shared/clients", root.join("worker-clients")).expect("a link");

        let result = run(&root, target, &["web", "other"]);
        assert_eq!(result.library, root.join("shared/clients").join(target));
        assert!(
            fs::read_dir(&result.library).expect("written").count() > 0,
            "{target}"
        );
        let mut installs = result.installs;
        installs.sort_by(|a, b| a.worker.cmp(&b.worker));
        let install = |worker: &str, folder: &str, path: &str| Install {
            worker: worker.into(),
            folder: folder.into(),
            command: format!("{command}{path}"),
        };
        assert_eq!(
            installs,
            [
                install(
                    "other",
                    "workers/other",
                    &format!("../../worker-clients/{target}")
                ),
                install("web", ".", &format!("./worker-clients/{target}")),
            ]
        );

        // From `/work`, each path is the place of the library in the VM.
        let compose = ComposeFile::load(root.join("worker-compose.yaml")).expect("compose");
        let library = library_of(&compose).expect("a library");
        for (folder, name) in &workers {
            let line = installs.iter().find(|install| install.worker == *name);
            let path = line.expect("an install").command.rsplit(['=', ' ']).next();
            let place = format!("{}/{target}", guest_place(&library, folder));
            assert_eq!(
                guest_path_in(WORK, path.expect("a path")),
                Some(place),
                "{target} {name}"
            );
        }
    }
}

#[test]
fn a_second_call_gives_the_same_bytes_in_each_target() {
    let root = project();
    for target in TARGETS {
        run(root.path(), target, &all());
        let first = files(&library(root.path(), target));
        let again = run(root.path(), target, &all());
        assert!(again.written.is_empty(), "{target}: {:?}", again.written);
        let again = run(root.path(), target, &[]);
        assert!(again.written.is_empty(), "{target}: {:?}", again.written);
        assert_eq!(again.workers, all());
        assert_eq!(files(&library(root.path(), target)), first, "{target}");
    }
}

#[test]
fn a_named_call_keeps_the_other_workers_and_a_worker_that_left_goes() {
    let root = project();
    for target in TARGETS {
        run(root.path(), target, &["state"]);
        let result = run(root.path(), target, &["stock"]);
        assert_eq!(result.workers, ["state", "stock"], "{target}");
        let made = names(&library(root.path(), target));
        let (state, stock) = match target {
            "rust" => ("src/state.rs", "src/stock.rs"),
            "python" => ("worker_clients/state.py", "worker_clients/stock.py"),
            _ => ("state/state.go", "stock/stock.go"),
        };
        assert!(made.contains(&state.to_string()), "{target}: {made:?}");
        assert!(made.contains(&stock.to_string()), "{target}: {made:?}");
    }
    // `stock` leaves the compose file: its files leave the library, its Go folder too.
    let compose = root.path().join("worker-compose.yaml");
    let text = fs::read_to_string(&compose).expect("read");
    let without = text.replace("  stock:\n    worker: path://workers/stock\n", "");
    fs::write(&compose, without).expect("write");
    for target in TARGETS {
        let result = run(root.path(), target, &[]);
        assert_eq!(result.workers, ["state"], "{target}");
        assert_eq!(result.removed.len(), 1, "{target}: {:?}", result.removed);
    }
    assert!(!library(root.path(), "go").join("stock").exists());
    assert!(
        !fs::read_to_string(library(root.path(), "rust").join("src/lib.rs"))
            .expect("read")
            .contains("stock")
    );
}

#[test]
fn a_file_of_a_person_in_the_library_stays_and_is_not_written_over() {
    let root = project();
    let cases = [
        ("rust", "src/helpers.rs", "src/notes.rs"),
        (
            "python",
            "worker_clients/helpers.py",
            "worker_clients/notes.py",
        ),
        ("go", "helpers/helpers.go", "notes/notes.go"),
    ];
    for (target, helpers, notes) in cases {
        run(root.path(), target, &["state"]);
        let library = library(root.path(), target);
        let mine = library.join(helpers);
        fs::create_dir_all(mine.parent().expect("a parent")).expect("folder");
        fs::write(&mine, "mine\n").expect("write");
        let result = run(root.path(), target, &[]);
        assert_eq!(result.workers, ["state"], "{target}");
        assert_eq!(
            result.warnings.first().map(String::as_str),
            Some(
                format!(
                    "worker-clients/{target}/{helpers} has no iii:generated header: fx::generate leaves it as it is, and the library does not use it."
                )
                .as_str()
            )
        );
        assert_eq!(fs::read_to_string(&mine).expect("read"), "mine\n");
        let theirs = library.join(notes);
        fs::create_dir_all(theirs.parent().expect("a parent")).expect("folder");
        fs::write(&theirs, "theirs\n").expect("write");
        let error = run_err(root.path(), target, &["notes"]);
        assert_eq!(
            error.to_string(),
            format!(
                "worker-clients/{target}/{notes} is not a file of fx::generate: it has no iii:generated header. Move it, then call again."
            )
        );
        assert_eq!(fs::read_to_string(&theirs).expect("read"), "theirs\n");
    }
}

/// The file of a module in a library.
fn module(target: &str, name: &str) -> String {
    match target {
        "rust" => format!("src/{name}.rs"),
        _ => format!("worker_clients/{name}.py"),
    }
}

#[test]
fn two_workers_with_calls_in_one_module_share_its_file() {
    let ids: [(&str, &[&str]); 2] = [
        ("cron", &["cron::runs::list", "cron::state::size"]),
        ("state", &["state::get", "cron::state::get"]),
    ];
    for target in ["rust", "python"] {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), target, &ids);
        let made = || files(&library(&project, target));
        let of = |files: &[(String, String)], name: &str| -> String {
            let name = module(target, name);
            let file = files.iter().find(|(file, _)| *file == name);
            file.map(|(_, text)| text.clone()).unwrap_or_default()
        };
        run(&project, target, &["cron"]);
        let cron = made();
        fs::remove_dir_all(library(&project, target)).expect("remove");
        run(&project, target, &["state"]);
        let state = made();
        assert!(of(&state, "cron").contains("cron::state::get"), "{target}");
        // `cron` alone: the module `cron` has the calls of the kept `state` too.
        let result = run(&project, target, &["cron"]);
        assert_eq!(result.workers, ["cron", "state"], "{target}");
        assert!(result.removed.is_empty(), "{target}");
        let both = made();
        let shared = of(&both, "cron");
        for id in ["cron::runs::list", "cron::state::size", "cron::state::get"] {
            assert!(
                shared.contains(&format!("\"{id}\"")),
                "{target}: {id}\n{shared}"
            );
        }
        for worker in ["cron", "state"] {
            assert!(shared.contains(&format!(" worker: {worker}\n")), "{shared}");
            let from = format!(" from workers/{worker}/interface.json sha256:");
            assert!(shared.contains(&from), "{shared}");
        }
        assert_eq!(of(&both, "state"), of(&state, "state"), "{target}");
        // Each order of the calls gives the same bytes.
        assert!(run(&project, target, &[]).written.is_empty(), "{target}");
        fs::remove_dir_all(library(&project, target)).expect("remove");
        run(&project, target, &["state", "cron"]);
        assert_eq!(made(), both, "{target}");

        // `verify` reads the hash of each worker of the module.
        let verify = |workers: &[&str]| {
            let request = GenerateRequest {
                verify: true,
                ..request(target, workers)
            };
            generate(&request, &place(&project))
        };
        verify(&[]).expect("no file is stale");
        let interface = project.join("workers/state/interface.json");
        let old = fs::read_to_string(&interface).expect("read");
        fs::write(&interface, format!("{old}\n")).expect("write");
        let error = verify(&["state"]).expect_err("stale");
        assert_eq!(error.code(), "FX_STALE");
        assert!(
            error.to_string().contains(&module(target, "cron")),
            "{error}"
        );
        verify(&["cron"]).expect("the interface of `cron` is the same");
        // A kept worker of the module with a new interface is a warning: its
        // other files are the old ones, and a call can leave the module.
        let warned = |workers: &[&str]| {
            let mut out = run(&project, target, workers).warnings;
            out.retain(|warning| warning.contains("is made again with the new"));
            out
        };
        let new = serde_json::json!({ "functions": [{ "id": "state::get" }] }).to_string();
        fs::write(&interface, new).expect("write");
        assert_eq!(
            warned(&["cron"]),
            [format!(
                "worker-clients/{target}/{} is made again with the new workers/state/interface.json \
                 of `state`: a call of `state` there can change or leave. Name `state` in the call \
                 too, to make its other files again.",
                module(target, "cron")
            )]
        );
        assert_eq!(of(&made(), "cron"), of(&cron, "cron"), "{target}");
        assert_eq!(
            warned(&["cron"]),
            [""; 0],
            "{target}: `state` left the module"
        );
        fs::write(&interface, &old).expect("write");
        // The module is there, with no calls of `state`.
        let error = verify(&["state"]).expect_err("stale").to_string();
        let line = format!(
            "{}: its header does not name `state`: it has no calls of it.",
            module(target, "cron")
        );
        assert!(error.contains(&line), "{error}");
        run(&project, target, &["state"]);
        assert_eq!(warned(&["cron"]), [""; 0], "{target}: the same interface");
        assert_eq!(made(), both, "{target}");

        // The call needs the interface of the kept worker of the module.
        fs::remove_file(&interface).expect("remove");
        assert_eq!(
            run_err(&project, target, &["cron"]).to_string(),
            format!(
                "worker-clients/{target}/{} has calls of `state` too, and the call makes it again: \
                 `state` has no interface.json in workers/state. \
                 `iii call fx::check path=workers/state` writes it.",
                module(target, "cron")
            )
        );
        assert_eq!(made(), both, "{target}: nothing changes");

        // `state` leaves: the module is the one of `cron` alone.
        let compose = project.join("worker-compose.yaml");
        fs::write(
            &compose,
            "containers:\n  cron:\n    worker: path://workers/cron\n",
        )
        .expect("write");
        let result = run(&project, target, &[]);
        let state = format!("worker-clients/{target}/{}", module(target, "state"));
        assert_eq!(result.removed, [state], "{target}");
        assert_eq!(made(), cron, "{target}");
    }
}

#[test]
fn workers_one_by_one_give_the_library_of_all_at_once() {
    // As the workers of iii: calls below the first name of another worker.
    let ids: [(&str, &[&str]); 10] = [
        ("cron", &["cron::runs::list", "cron::state::size"]),
        ("database", &["database::query"]),
        ("http", &["http::fetch"]),
        ("iii-directory", &["directory::list", "provider::show"]),
        ("kanban", &["kanban::list"]),
        (
            "queue",
            &["queue::list", "engine::queue::a", "iii::queue::b"],
        ),
        ("session-manager", &["session::list"]),
        ("state", &["state::get", "cron::state::get"]),
        ("storage", &["storage::get", "iii::storage::c", "cron::d"]),
        ("web", &["web::fetch"]),
    ];
    let names = ids.map(|(name, _)| name);
    for target in ["javascript", "rust", "python", "go"] {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), target, &ids);
        run(&project, target, &names);
        let all = files(&library(&project, target));
        for (step, start) in [(1, 0), (1, 7), (3, 0), (3, 8), (7, 2), (9, 9), (9, 1)] {
            fs::remove_dir_all(library(&project, target)).expect("remove");
            for at in 0..names.len() {
                run(
                    &project,
                    target,
                    &[names[(start + at * step) % names.len()]],
                );
            }
            let made = files(&library(&project, target));
            assert_eq!(made, all, "{target}, step {step} from {start}");
        }
        // Each worker again, with the nine others kept, writes nothing.
        for name in names {
            let result = run(&project, target, &[name]);
            assert!(result.written.is_empty(), "{target} {name}: {result:?}");
            assert_eq!(result.workers, names, "{target} {name}");
        }
    }
}

#[test]
fn the_last_calls_of_a_kept_worker_leave_with_its_module() {
    for (target, manifest) in [("rust", "Cargo.toml"), ("python", "pyproject.toml")] {
        let root = tempfile::tempdir().expect("a temp folder");
        let state = |ids: &[&str]| {
            small_project(
                root.path(),
                target,
                &[("cron", &["cron::list"]), ("state", ids)],
            )
        };
        let project = state(&["cron::state::get"]);
        let shared = || {
            state(&["cron::state::get"]);
            assert_eq!(
                run(&project, target, &["cron", "state"]).workers,
                ["cron", "state"],
                "{target}"
            );
            // The one call of `state` goes to a module that is not there.
            state(&["state::get"]);
        };
        let warning = format!(
            "{} is made again with the new workers/state/interface.json of `state`",
            module(target, "cron")
        );
        shared();
        let result = run(&project, target, &["cron"]);
        let given = result.warnings.iter().any(|w| w.contains(&warning));
        assert!(given, "{target}: {result:?}");
        assert_eq!(result.workers, ["cron"], "{target}: `state` has no file");
        // A written worker with no function has no file too.
        state(&[]);
        let result = run(&project, target, &["state"]);
        assert_eq!(result.workers, ["cron"], "{target}");

        // A write after the one of the module fails: the error has the
        // warning, which the next call does not give.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            shared();
            let folder = library(&project, target);
            let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode));
            fs::remove_file(folder.join(manifest)).expect("remove");
            mode(0o555).expect("chmod");
            // Root writes anyway.
            let error = fs::write(folder.join("probe"), "")
                .is_err()
                .then(|| run_err(&project, target, &["cron"]).to_string());
            mode(0o755).expect("chmod");
            if let Some(error) = error {
                assert!(error.starts_with("cannot write "), "{error}");
                assert!(error.contains(&warning), "{error}");
                let result = run(&project, target, &["cron"]);
                assert!(!result.warnings.iter().any(|w| w.contains(&warning)));
            }
        }
        // An error before the first write changes nothing, and has no warning.
        shared();
        let mine = library(&project, target).join(manifest);
        fs::write(&mine, "mine").expect("write");
        let error = run_err(&project, target, &["cron"]).to_string();
        assert!(error.contains("is not a file of fx::generate"), "{error}");
        assert!(!error.contains(&warning), "{error}");
    }
}

#[test]
fn a_library_with_the_line_ends_of_windows_is_the_same_library() {
    let ids: [(&str, &[&str]); 3] = [
        ("cron", &["cron::runs::list"]),
        ("state", &["state::get", "cron::state::get"]),
        ("web", &["web::fetch"]),
    ];
    for target in ["javascript", "rust", "python", "go"] {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), target, &ids);
        let folder = library(&project, target);
        run(&project, target, &["cron", "state", "web"]);
        let all = files(&folder);
        fs::remove_dir_all(&folder).expect("remove");
        run(&project, target, &["cron", "state"]);
        for (name, text) in files(&folder) {
            fs::write(folder.join(name), text.replace('\n', "\r\n")).expect("write");
        }
        let result = run(&project, target, &["web"]);
        assert_eq!(result.workers, ["cron", "state", "web"], "{target}");
        let made: Vec<_> = files(&folder)
            .into_iter()
            .map(|(name, text)| (name, text.replace("\r\n", "\n")))
            .collect();
        assert_eq!(made, all, "{target}");
        let verify = GenerateRequest {
            verify: true,
            ..request(target, &[])
        };
        generate(&verify, &place(&project)).expect("no file is stale");
    }
}

#[test]
fn two_workers_with_one_call_are_an_error_with_a_kept_file_too() {
    for (target, join, end) in [
        ("rust", "::", "the crate has one call of a name."),
        ("python", ".", "the package has one call of a name."),
    ] {
        for (first, second, names) in [
            ("orders::save", "Orders::save", ["orders", "save"]),
            ("orders::item::save", "orders::item", ["orders", "item"]),
        ] {
            let root = tempfile::tempdir().expect("a temp folder");
            let project = small_project(root.path(), target, &[("a", &[first]), ("b", &[second])]);
            let expected = format!("`a` and `b` both give `{}`: {end}", names.join(join));
            assert_eq!(run_err(&project, target, &["a", "b"]).to_string(), expected);
            run(&project, target, &["a"]);
            let before = files(&library(&project, target));
            let error = run_err(&project, target, &["b"]);
            assert_eq!(
                (error.code(), error.to_string()),
                ("FX_BAD_REQUEST", expected)
            );
            assert_eq!(files(&library(&project, target)), before, "nothing changes");
        }
    }
    // Two names that are one name in NFC are one module of Rust, with two files.
    // Python names the module in NFKC (composed): one file.
    let nfc: [(&str, &[&str]); 2] = [("a", &["caf\u{e9}::x"]), ("b", &["cafe\u{301}::y"])];
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "rust", &nfc);
    run(&project, "rust", &["a"]);
    assert_eq!(
        run_err(&project, "rust", &["b"]).to_string(),
        "`a` and `b` both give the module `cafe\u{301}` (as Rust or the file system reads it): the crate has one module of a name."
    );
    let project = small_project(&root.path().join("python"), "python", &nfc);
    run(&project, "python", &["a"]);
    run(&project, "python", &["b"]);
    let text = fs::read_to_string(library(&project, "python").join(module("python", "caf\u{e9}")));
    let text = text.expect("read");
    assert!(text.contains("\"caf\u{e9}::x\"") && text.contains("\"cafe\u{301}::y\""));
}

#[test]
fn two_go_containers_with_one_package_are_an_error_with_a_kept_file_too() {
    let workers: [(&str, &[&str]); 2] = [("a", &["orders::save"]), ("b", &["Orders::list"])];
    // Go: a package per container, so two containers with one first name are two packages.
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "go", &workers);
    run(&project, "go", &["a", "b"]);
    assert_eq!(
        names(&library(&project, "go")),
        ["a/a.go", "b/b.go", "client/client.go", "go.mod"]
    );
    // Two containers with one package name are an error, a kept package too.
    let expected = "`foo-bar` and `foobar` both give the Go package `foobar`: the library has one package of a name. Give one of the containers another key.";
    let root = tempfile::tempdir().expect("a temp folder");
    let one: [(&str, &[&str]); 2] = [("foo-bar", &["shop::get"]), ("foobar", &["shop::list"])];
    let project = small_project(root.path(), "go", &one);
    assert_eq!(
        run_err(&project, "go", &["foo-bar", "foobar"]).to_string(),
        expected
    );
    run(&project, "go", &["foo-bar"]);
    let before = files(&library(&project, "go"));
    let error = run_err(&project, "go", &["foobar"]);
    assert_eq!(
        (error.code(), error.to_string().as_str()),
        ("FX_BAD_REQUEST", expected)
    );
    assert_eq!(files(&library(&project, "go")), before, "nothing changes");
}

#[test]
fn a_python_module_has_the_name_that_python_reads() {
    // `ｓｔａｔｅ` is `state` in Python (NFKC); the call keeps the function id.
    // `a_b` and `a.b` both give the class `ABCalls`: the second is `ABCalls2`.
    // `clients` is no name of the package (its class is `Clients`).
    let ids: &[&str] = &[
        "\u{ff53}\u{ff54}\u{ff41}\u{ff54}\u{ff45}::get",
        "clients::get",
        "clients::calls::get",
        "self::get",
        "shop::a-b::x",
        "shop::a::b::y",
    ];
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "python", &[("w", ids)]);
    run(&project, "python", &["w"]);
    let library = library(&project, "python");
    assert_eq!(
        names(&library),
        [
            "pyproject.toml",
            "worker_clients/__init__.py",
            "worker_clients/client.py",
            "worker_clients/clients.py",
            "worker_clients/py.typed",
            "worker_clients/self.py",
            "worker_clients/shop.py",
            "worker_clients/state.py",
        ]
    );
    let text = |name: &str| fs::read_to_string(library.join(name)).expect("read");
    assert!(
        text("worker_clients/__init__.py").contains("from . import clients, self, shop, state\n")
    );
    assert!(text("worker_clients/__init__.py").contains("\"state\""));
    assert!(
        text("worker_clients/__init__.py").contains("        _self.self = self.Calls(_given)\n")
    );
    assert!(
        text("worker_clients/state.py")
            .contains("\"\u{ff53}\u{ff54}\u{ff41}\u{ff54}\u{ff45}::get\"")
    );
    let shop = text("worker_clients/shop.py");
    for line in [
        "class ABCalls:",
        "class ABCalls2:",
        "        self.a_b = ABCalls(client)",
        "        self.b = ABCalls2(client)",
        "    \"\"\"The calls of `shop.a_b` with one client. See `worker_clients.with_client`.\"\"\"",
        "    \"\"\"The calls of `shop.a.b` with one client. See `worker_clients.with_client`.\"\"\"",
    ] {
        assert!(shop.contains(line), "{line}\n{shop}");
    }
    let cases: [(&[&str], &str); 6] = [
        (
            &["\u{ff43}lient::get"],
            "`w`: `\u{ff43}lient::get` gives the module `client`, a name that the package cannot give a module.",
        ),
        (
            // `ℂlients` is `Clients`, the class of `with_client`.
            &["\u{2102}lients::get"],
            "`w`: `\u{2102}lients::get` gives the Python name `\u{2102}lients`, which Python reads as `Clients`: a name with an upper-case letter can be a name of the package.",
        ),
        (
            // `ℂalls` is `Calls`, the class of the calls of the module.
            &["state::\u{2102}alls::get"],
            "`w`: `state::\u{2102}alls::get` gives the Python name `\u{2102}alls`, which Python reads as `Calls`: a name with an upper-case letter can be a name of the package.",
        ),
        (
            // `ｃｌａｓｓ` is the keyword `class`: `from . import class` is no Python.
            &["\u{ff43}\u{ff4c}\u{ff41}\u{ff53}\u{ff53}::get"],
            "`w`: `\u{ff43}\u{ff4c}\u{ff41}\u{ff53}\u{ff53}::get` gives the Python name `\u{ff43}\u{ff4c}\u{ff41}\u{ff53}\u{ff53}`, which Python reads as the keyword `class`.",
        ),
        (
            &["with_client::get"],
            "`w`: `with_client::get` gives the module `with_client`, a name that the package cannot give a module.",
        ),
        (
            &["state::a", "\u{ff53}tate::b"],
            "`w`: `\u{ff53}tate::b` gives the module `state` (as Python or the file system reads it), the module of another function of the worker.",
        ),
    ];
    for (ids, expected) in cases {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), "python", &[("w", ids)]);
        let error = run_err(&project, "python", &["w"]);
        assert_eq!(
            (error.code(), error.to_string().as_str()),
            ("FX_BAD_REQUEST", expected)
        );
    }
}

#[test]
fn two_names_that_the_language_reads_as_one_are_an_error() {
    let cases: [(&str, &[&str], &str); 6] = [
        (
            "rust",
            &["shop::caf\u{e9}", "shop::cafe\u{301}"],
            "`a`: `shop::cafe\u{301}` gives the Rust name `shop::cafe\u{301}`, the name of another call of the module (as Rust reads it).",
        ),
        (
            "python",
            &["shop::file", "shop::\u{fb01}le"],
            "`a`: `shop::\u{fb01}le` gives the Python name `shop.\u{fb01}le`, the name of another call of the module.",
        ),
        (
            "python",
            &["shop::x-foo", "shop::\u{ff46}\u{ff4f}\u{ff4f}"],
            "`a`: `shop::\u{ff46}\u{ff4f}\u{ff4f}` gives the Python type `X\u{ff26}\u{ff4f}\u{ff4f}Input`, the name of another type of the module `shop`.",
        ),
        (
            "python",
            &["shop::set", "shop::set-async"],
            "`a`: `shop::set-async` gives the Python name `shop.set_async`, the name of another call of the module.",
        ),
        (
            "go",
            &["shop::b-c::d", "shop::b::c-d"],
            "`a`: `shop::b::c-d` gives the Go name `BCD`, the name of another call or type of the package `a`.",
        ),
        (
            "go",
            &["shop::set", "shop::set-input"],
            "`a`: `shop::set-input` gives the Go name `SetInput`, the name of another call or type of the package `a`.",
        ),
    ];
    for (target, ids, expected) in cases {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), target, &[("a", ids)]);
        let error = run_err(&project, target, &["a"]);
        assert_eq!(
            (error.code(), error.to_string().as_str()),
            ("FX_BAD_REQUEST", expected)
        );
        assert!(
            !project.join("worker-clients").exists(),
            "nothing is written"
        );
    }
}

#[test]
fn a_name_that_the_language_does_not_take_is_an_error() {
    let cases: [(&str, &str, &str); 5] = [
        (
            "rust",
            "shop::gen",
            "`a`: `shop::gen` gives the Rust name `gen`, a word that Rust reserves.",
        ),
        (
            "rust",
            "client::get",
            "`a`: `client::get` gives the module `client`, a name that the crate cannot give a module.",
        ),
        (
            "python",
            "with-client::get",
            "`a`: `with-client::get` gives the module `with_client`, a name that the package cannot give a module.",
        ),
        (
            "go",
            "shop::名前",
            "`a`: `shop::名前` gives the Go name `名前`, which Go does not export: the name of a call starts with an upper case letter.",
        ),
        (
            "rust",
            "get",
            "`a`: the function id `get` has one part: a Rust call is `worker_clients::<module>::<call>`.",
        ),
    ];
    for (target, id, expected) in cases {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), target, &[("a", &[id])]);
        let error = run_err(&project, target, &["a"]);
        assert_eq!(
            (error.code(), error.to_string().as_str()),
            ("FX_BAD_REQUEST", expected)
        );
    }
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "go", &[("type", &["a::b"])]);
    assert_eq!(
        run_err(&project, "go", &["type"]).to_string(),
        "the container `type` cannot have a Go package: its package name `type` is a keyword of Go. Give it another key."
    );
}

#[test]
fn a_function_id_of_too_many_parts_and_a_schema_too_big_write_nothing() {
    let long = vec!["a"; 33].join("::");
    let mut definitions = serde_json::Map::new();
    for level in 0..16 {
        let next = serde_json::json!({ "$ref": format!("#/definitions/D{}", level + 1) });
        definitions.insert(
            format!("D{level}"),
            serde_json::json!({ "type": "object", "properties": {
                "a": next, "b": next, "c": next, "d": next
            } }),
        );
    }
    definitions.insert("D16".into(), serde_json::json!({ "type": "string" }));
    let big = serde_json::json!({ "$ref": "#/definitions/D0", "definitions": definitions });
    for target in TARGETS {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), target, &[("big", &[long.as_str()])]);
        let error = run_err(&project, target, &["big"]);
        assert!(
            error
                .to_string()
                .starts_with("`big`: the function id `a::a::a"),
            "{target}: {error}"
        );
        assert!(
            error
                .to_string()
                .ends_with("has 33 parts; a function id has at most 32.")
        );
        let interface = serde_json::json!({ "functions": [{ "id": "big::get", "request": big }] });
        fs::write(
            project.join("workers/big/interface.json"),
            interface.to_string(),
        )
        .expect("interface");
        let error = run_err(&project, target, &["big"]);
        assert!(
            error.to_string().starts_with(
                "`big`: the schemas of its functions expand to more than 100000 types"
            ),
            "{target}: {error}"
        );
        assert!(
            !project.join("worker-clients").exists(),
            "nothing is written"
        );
    }
}

#[test]
fn the_rust_and_go_library_take_the_sdk_of_their_workers() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(
        root.path(),
        "rust",
        &[("a", &["a::get"]), ("b", &["b::get"])],
    );
    let manifest = |worker: &str| project.join("workers").join(worker).join("Cargo.toml");
    let sdk = || {
        let text = fs::read_to_string(library(&project, "rust").join("Cargo.toml")).expect("read");
        text.lines()
            .find(|line| line.starts_with("iii-sdk = "))
            .map(str::to_string)
            .expect("an iii-sdk line")
    };
    // No Rust worker takes iii-sdk: the version of this iii.
    run(&project, "rust", &["a", "b"]);
    let version = fs::read_to_string(tree().join("sdk/packages/rust/iii/Cargo.toml"))
        .expect("read")
        .parse::<toml::Table>()
        .expect("toml")["package"]["version"]
        .as_str()
        .expect("a version")
        .to_string();
    // Only a release has the SDK of a higher version too.
    let equal = match published(&version) {
        Published::From => "",
        _ => "=",
    };
    assert_eq!(sdk(), format!("iii-sdk = \"{equal}{version}\""));
    // One requirement: the library takes it, a path from its folder.
    fs::create_dir_all(project.join("sdk")).expect("folder");
    let path = "iii = { package = \"iii-sdk\", path = \"../../sdk\", features = [\"x\"] }\n";
    fs::write(manifest("a"), cargo_toml(path)).expect("write");
    fs::write(manifest("b"), cargo_toml(path)).expect("write");
    run(&project, "rust", &[]);
    assert_eq!(sdk(), "iii-sdk = { path = \"../../sdk\" }");
    // Two: an error, and nothing changes.
    fs::write(manifest("b"), cargo_toml("iii-sdk = \"=0.27.1-alpha.1\"\n")).expect("write");
    let error = run_err(&project, "rust", &[]);
    // The path as TOML writes it: a literal string when it has a `\`.
    let canonical = fs::canonicalize(project.join("sdk")).expect("canonical");
    let quoted = toml::Value::String(canonical.to_string_lossy().into_owned()).to_string();
    assert_eq!(
        error.to_string(),
        format!(
            "`a` takes iii-sdk {{ path = {quoted} }} and `b` takes {{ version = \"=0.27.1-alpha.1\" }}: the Rust library takes the SDK of the Rust workers, and they must take one. Give them the same requirement."
        )
    );
    assert_eq!(sdk(), "iii-sdk = { path = \"../../sdk\" }");
    // A requirement that names an alpha is that alpha only: Cargo reads it as
    // 0.28.1 too. So two forms of it are one requirement.
    for (worker, alpha) in [("a", ">=0.28.0-alpha.4"), ("b", "=0.28.0-alpha.4")] {
        let sdk = format!("iii-sdk = \"{alpha}\"\n");
        fs::write(manifest(worker), cargo_toml(&sdk)).expect("write");
    }
    let warnings = |target: &str| -> Vec<String> {
        let mut out = run(&project, target, &[]).warnings;
        out.retain(|warning| warning.contains("no current client"));
        out
    };
    assert!(warnings("rust").is_empty());
    assert_eq!(sdk(), "iii-sdk = \"=0.28.0-alpha.4\"");
    // An SDK with no current client is a warning.
    for worker in ["a", "b"] {
        fs::write(manifest(worker), cargo_toml("iii-sdk = \"0.28\"\n")).expect("write");
    }
    let warned = warnings("rust");
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].starts_with("`a` takes iii-sdk `0.28`, which can be a version with no current client: the Rust library does not work with one. "),
        "{warned:?}"
    );
    assert_eq!(sdk(), "iii-sdk = \"0.28\"");

    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "go", &[("a", &["a::get"]), ("b", &["b::get"])]);
    let go = |worker: &str, version: &str| {
        fs::write(
            project.join("workers").join(worker).join("go.mod"),
            go_mod(version),
        )
        .expect("write")
    };
    let required = || {
        let text = fs::read_to_string(library(&project, "go").join("go.mod")).expect("read");
        text.lines()
            .find_map(|line| line.strip_prefix("require "))
            .map(str::to_string)
            .expect("a require line")
    };
    run(&project, "go", &["a", "b"]);
    assert_eq!(
        required(),
        format!("github.com/iii-hq/iii/sdk/packages/go/iii v{version}")
    );
    go("a", "v0.28.0-alpha.4");
    run(&project, "go", &[]);
    assert_eq!(
        required(),
        "github.com/iii-hq/iii/sdk/packages/go/iii v0.28.0-alpha.4"
    );
    go("b", "v0.28.0-alpha.3");
    assert_eq!(
        run_err(&project, "go", &[]).to_string(),
        "`a` takes github.com/iii-hq/iii/sdk/packages/go/iii v0.28.0-alpha.4 and `b` takes v0.28.0-alpha.3: the Go library takes the SDK of the Go workers, and they must take one. Give them the same requirement."
    );
    let warned = || -> Vec<String> {
        let mut out = run(&project, "go", &[]).warnings;
        out.retain(|warning| warning.contains("no current client"));
        out
    };
    go("b", "v0.28.0-alpha.4");
    assert!(warned().is_empty());
    go("a", "v0.28.1");
    go("b", "v0.28.1");
    let warnings = warned();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("`a` takes github.com/iii-hq/iii/sdk/packages/go/iii `v0.28.1`, which can be a version with no current client: "),
        "{warnings:?}"
    );
    // The SDK of a `replace` is not the one of the version, for the worker
    // that has the `replace`.
    let replace = |worker: &str| {
        let replaced = format!(
            "{}\nreplace github.com/iii-hq/iii/sdk/packages/go/iii => ../../sdk\n",
            go_mod("v0.28.1")
        );
        fs::write(project.join(format!("workers/{worker}/go.mod")), replaced).expect("write");
    };
    replace("a");
    let warnings = warned();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("`b` takes "), "{warnings:?}");
    replace("b");
    assert!(warned().is_empty());
}

#[test]
fn a_javascript_worker_that_can_take_an_sdk_with_no_current_client_is_a_warning() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "javascript", &[("a", &["a::x"])]);
    let warned = |range: &str| -> Vec<String> {
        let package = serde_json::json!({ "dependencies": { "iii-sdk": range } }).to_string();
        fs::write(project.join("workers/a/package.json"), package).expect("write");
        run(&project, "javascript", &["a"]).warnings
    };
    // npm saves `^`, and installs 0.28.1 for it.
    let warnings = warned("^0.28.0-alpha.4");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("`a` takes iii-sdk `^0.28.0-alpha.4`, which can be a version with no current client: the JavaScript library does not work with one. "),
        "{warnings:?}"
    );
    assert!(warned("0.28.0-alpha.4").is_empty());
}

#[test]
fn a_workspace_alias_and_a_target_table_give_the_sdk_too() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(
        root.path(),
        "rust",
        &[("a", &["a::get"]), ("b", &["b::get"])],
    );
    let manifest = |worker: &str| project.join("workers").join(worker).join("Cargo.toml");
    fs::create_dir_all(project.join("sdk")).expect("folder");
    fs::write(
        project.join("workers/Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\n\n[workspace.dependencies]\n\
         iii = { package = \"iii-sdk\", path = \"../sdk\" }\n",
    )
    .expect("write");
    fs::write(manifest("a"), cargo_toml("iii = { workspace = true }\n")).expect("write");
    run(&project, "rust", &["a", "b"]);
    let text = fs::read_to_string(library(&project, "rust").join("Cargo.toml")).expect("read");
    assert!(
        text.contains("\niii-sdk = { path = \"../../sdk\" }\n"),
        "{text}"
    );
    let target = "[package]\nname = \"b\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
                  [target.'cfg(unix)'.dependencies]\niii-sdk = \"=0.27.1-alpha.1\"\n";
    fs::write(manifest("b"), target).expect("write");
    let canonical = fs::canonicalize(project.join("sdk")).expect("canonical");
    let quoted = toml::Value::String(canonical.to_string_lossy().into_owned()).to_string();
    assert_eq!(
        run_err(&project, "rust", &[]).to_string(),
        format!(
            "`a` takes iii-sdk {{ path = {quoted} }} and `b` (in `[target.'cfg(unix)'.dependencies]`) takes {{ version = \"=0.27.1-alpha.1\" }}: the Rust library takes the SDK of the Rust workers, and they must take one. Give them the same requirement."
        )
    );
}

#[test]
fn the_text_of_a_worker_stays_a_comment_or_a_string() {
    let root = tempfile::tempdir().expect("a temp folder");
    let id = "shop::get";
    let text = "line\r\nnext \u{202e}rtl\u{2028}sep \u{feff}bom \"\"\" */ \\";
    for target in TARGETS {
        let project = small_project(root.path(), target, &[("a", &[id])]);
        let interface = serde_json::json!({ "functions": [{
            "id": id,
            "description": text,
            "request": { "type": "object", "description": text,
                "properties": { "k\"ey": { "type": "string", "description": text, "enum": [text] } } }
        }] });
        fs::write(
            project.join("workers/a/interface.json"),
            interface.to_string(),
        )
        .expect("write");
        // The parse check of each file passes: the text cannot end a comment or a string.
        run(&project, target, &["a"]);
        for (name, text) in files(&library(&project, target)) {
            assert!(!text.contains('\r'), "{target}: {name}");
            assert!(!text.contains('\u{202e}'), "{target}: {name}");
            assert!(!text.contains('\u{feff}'), "{target}: {name}");
            assert!(!text.contains('\u{2028}'), "{target}: {name}");
        }
    }
}

// ---------------------------------------------------------------------------
// The library in its language: a consumer that builds, and a call on the engine
// ---------------------------------------------------------------------------

/// A scratch folder for the tools of a test: kept between the runs, for the
/// caches of cargo and go.
fn scratch(name: &str) -> PathBuf {
    let folder = std::env::var_os("III_FX_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("iii-fx-generate"))
        .join(name);
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).expect("scratch folder");
    folder
}

fn ok(command: &mut Command) -> String {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{command:?}:\n{text}");
    text
}

/// The URL of the SDK test engine, for a test that calls it.
fn engine() -> Option<String> {
    std::env::var("III_FX_ENGINE_URL").ok()
}

/// The library of the six fixtures for `target`, with the SDK of this tree:
/// a project whose Rust workers take it by path and whose Go worker replaces it.
fn library_of_the_tree(target: &str) -> (tempfile::TempDir, PathBuf) {
    let root = project();
    let sdk = fs::canonicalize(tree().join("sdk/packages/rust/iii")).expect("the Rust SDK");
    for worker in ["notes", "state"] {
        fs::write(
            root.path().join("workers").join(worker).join("Cargo.toml"),
            cargo_toml(&format!(
                "iii-sdk = {{ path = {:?} }}\n",
                sdk.to_string_lossy()
            )),
        )
        .expect("write");
    }
    let go = fs::read_to_string(tree().join("sdk/packages/go/iii/go.mod")).expect("go.mod");
    assert!(go.contains("module github.com/iii-hq/iii/sdk/packages/go/iii"));
    run(root.path(), target, &all());
    let library = library(root.path(), target);
    (root, library)
}

const RUST_CONSUMER: &str = r#"use worker_clients::state::{GetInput, SetInput};

#[tokio::main]
async fn main() {
    let url = std::env::var("III_URL").unwrap_or_default();
    if url.is_empty() {
        return;
    }
    let client = iii_sdk::register_worker(&url, iii_sdk::InitOptions::default());
    let scope = "fx-generate-rust".to_string();
    // The client of the process: the only one.
    let set = worker_clients::state::set(SetInput {
        key: "k".into(),
        scope: scope.clone(),
        value: serde_json::json!({ "n": 1 }),
    })
    .await
    .expect("state::set");
    println!("set {}", serde_json::to_string(&set).unwrap());
    let got = worker_clients::with_client(&client)
        .state()
        .get(GetInput {
            key: "k".into(),
            scope,
        })
        .await
        .expect("state::get");
    println!("get {}", serde_json::to_string(&got).unwrap());
    // The calls of a nested name have a path of modules and of methods.
    let _ = worker_clients::with_client(&client).http().webhook_listener();
    client.shutdown_async().await;
}
"#;

#[test]
#[ignore = "needs cargo and rustfmt; III_FX_ENGINE_URL for the call"]
fn the_rust_library_builds_in_a_consumer_and_calls_the_engine() {
    let (_root, library) = library_of_the_tree("rust");
    let rust_files: Vec<PathBuf> = files(&library)
        .into_iter()
        .filter(|(name, _)| name.ends_with(".rs"))
        .map(|(name, _)| library.join(name))
        .collect();
    ok(Command::new("rustfmt")
        .args(["--check", "--edition", "2021"])
        .args(&rust_files));
    let consumer = scratch("rust-consumer");
    let sdk = fs::canonicalize(tree().join("sdk/packages/rust/iii")).expect("the Rust SDK");
    fs::create_dir_all(consumer.join("src")).expect("folder");
    fs::write(
        consumer.join("Cargo.toml"),
        format!(
            "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [dependencies]\niii-sdk = {{ path = {:?} }}\nworker-clients = {{ path = {:?} }}\n\
             serde_json = \"1\"\ntokio = {{ version = \"1\", features = [\"macros\", \"rt-multi-thread\"] }}\n\n\
             [workspace]\n",
            sdk.to_string_lossy(),
            library.to_string_lossy()
        ),
    )
    .expect("write");
    fs::write(consumer.join("src/main.rs"), RUST_CONSUMER).expect("write");
    let target = std::env::var_os("III_FX_CARGO_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| consumer.join("target"));
    ok(Command::new("cargo")
        .args(["build", "--quiet"])
        .env("CARGO_TARGET_DIR", &target)
        .current_dir(&consumer));
    ok(Command::new("cargo")
        .args(["clippy", "--quiet", "--", "-D", "warnings"])
        .env("CARGO_TARGET_DIR", &target)
        .current_dir(&library));
    if let Some(url) = engine() {
        let out = ok(Command::new(target.join("debug/consumer")).env("III_URL", url));
        println!("{out}");
        assert!(out.contains("set {\"new_value\":{\"n\":1}"), "{out}");
        assert!(out.contains("get {\"n\":1}"), "{out}");
    }
}

const PYTHON_CONSUMER: &str = r#"import asyncio
import os

from iii import register_worker

from worker_clients import state, with_client
from worker_clients.state import GetInput, SetInput


async def main() -> None:
    url = os.environ.get("III_URL", "")
    if not url:
        return
    client = register_worker(url)
    scope = "fx-generate-python"
    given: SetInput = {"key": "k", "scope": scope, "value": {"n": 1}}
    print("set", state.set(given))
    asked: GetInput = {"key": "k", "scope": scope}
    print("get", await with_client(client).state.get_async(asked))
    print("get", await state.get_async(asked))
    with_client(client).http.webhook_listener
    client.shutdown()


asyncio.run(main())
"#;

#[test]
#[ignore = "needs uv; III_FX_ENGINE_URL for the call"]
fn the_python_library_type_checks_in_a_consumer_and_calls_the_engine() {
    let (_root, library) = library_of_the_tree("python");
    let consumer = scratch("python-consumer");
    let venv = consumer.join("venv");
    ok(Command::new("uv")
        .args(["venv", "--quiet", "--python", "3.10"])
        .arg(&venv));
    let python = venv.join("bin/python");
    let sdk = fs::canonicalize(tree().join("sdk/packages/python/iii")).expect("the Python SDK");
    ok(Command::new("uv")
        .args(["pip", "install", "--quiet", "--python"])
        .arg(&python)
        .arg("-e")
        .arg(&sdk)
        .arg("-e")
        .arg(&library)
        .arg("mypy"));
    fs::write(consumer.join("main.py"), PYTHON_CONSUMER).expect("write");
    ok(Command::new(&python)
        .args(["-m", "mypy", "--strict", "main.py"])
        .current_dir(&consumer));
    ok(Command::new(&python)
        .args(["-m", "mypy", "--strict", "-p", "worker_clients"])
        .current_dir(&consumer));
    if let Some(url) = engine() {
        let out = ok(Command::new(&python)
            .args(["-I", "main.py"])
            .env("III_URL", url)
            .current_dir(&consumer));
        println!("{out}");
        assert!(out.contains("set {'new_value': {'n': 1}"), "{out}");
        assert!(out.contains("get {'n': 1}"), "{out}");
    }
}

const GO_CONSUMER: &str = r#"package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"

	"github.com/iii-hq/iii/sdk/packages/go/iii"

	h "worker-clients/http"
	"worker-clients/state"
)

func main() {
	url := os.Getenv("III_URL")
	if url == "" {
		return
	}
	ctx := context.Background()
	client := iii.RegisterWorker(url)
	defer client.Shutdown(ctx)
	scope := "fx-generate-go"
	var value any = map[string]any{"n": 1}
	set, err := state.Set(ctx, state.SetInput{Key: "k", Scope: scope, Value: value})
	if err != nil {
		panic(err)
	}
	text, _ := json.Marshal(set)
	fmt.Println("set", string(text))
	got, err := state.With(client).Get(ctx, state.GetInput{Key: "k", Scope: scope})
	if err != nil {
		panic(err)
	}
	text, _ = json.Marshal(got)
	fmt.Println("get", string(text))
	_ = h.With(client).WebhookListenerStatus
}
"#;

#[test]
#[ignore = "needs go; III_FX_ENGINE_URL for the call"]
fn the_go_library_builds_in_a_consumer_and_calls_the_engine() {
    let (_root, library) = library_of_the_tree("go");
    let go_files: Vec<PathBuf> = files(&library)
        .into_iter()
        .filter(|(name, _)| name.ends_with(".go"))
        .map(|(name, _)| library.join(name))
        .collect();
    let unformatted = ok(Command::new("gofmt").arg("-l").args(&go_files));
    assert_eq!(unformatted, "", "gofmt -l");
    let consumer = scratch("go-consumer");
    let sdk = fs::canonicalize(tree().join("sdk/packages/go/iii")).expect("the Go SDK");
    let version = fs::read_to_string(library.join("go.mod"))
        .expect("read")
        .lines()
        .find_map(|line| line.strip_prefix("require github.com/iii-hq/iii/sdk/packages/go/iii "))
        .expect("a require line")
        .to_string();
    fs::write(
        consumer.join("go.mod"),
        format!(
            "module consumer\n\ngo 1.26.0\n\nrequire github.com/iii-hq/iii/sdk/packages/go/iii {version}\n\n\
             replace github.com/iii-hq/iii/sdk/packages/go/iii => {}\n",
            sdk.to_string_lossy()
        ),
    )
    .expect("write");
    fs::write(consumer.join("main.go"), GO_CONSUMER).expect("write");
    // The install line of the library, then the sums of the SDK.
    let path = library.to_string_lossy().into_owned();
    ok(Command::new("go")
        .args(["mod", "edit", "-require=worker-clients@v0.0.0"])
        .arg(format!("-replace=worker-clients={path}"))
        .current_dir(&consumer));
    ok(Command::new("go")
        .args(["mod", "tidy"])
        .current_dir(&consumer));
    ok(Command::new("go")
        .args(["vet", "./...", "worker-clients/..."])
        .current_dir(&consumer));
    ok(Command::new("go")
        .args(["build", "-o", "consumer", "."])
        .current_dir(&consumer));
    if let Some(url) = engine() {
        let out = ok(Command::new(consumer.join("consumer")).env("III_URL", url));
        println!("{out}");
        assert!(out.contains("set {\"new_value\":{\"n\":1}"), "{out}");
        assert!(out.contains("get {\"n\":1}"), "{out}");
    }
}
