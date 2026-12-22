// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::generate` with no daemon: a project made of the six fixture
//! interfaces (`tests/fx/<worker>/interface.json`), the library that it
//! writes, and the golden files of that library (`tests/fx/generate/javascript/`).
//!
//! `FX_GENERATE_BLESS=1` writes the golden files again. The test that runs
//! `tsc` and `node` on the library is ignored: it needs the node tooling of
//! the repository (`pnpm install`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use iii_compose::fx::Place;
use iii_compose::fx::error::FxError;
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

const LIBRARY: &str = "worker-clients/javascript";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fx")
}

fn golden() -> PathBuf {
    fixtures().join("generate/javascript")
}

/// The compose file of the project, with these containers.
fn compose_text(workers: &[&str]) -> String {
    let mut text = String::from("containers:\n");
    for (name, language) in WORKERS {
        if !workers.contains(&name) {
            continue;
        }
        match language {
            Some(_) => text.push_str(&format!("  {name}:\n    worker: path://workers/{name}\n")),
            None => text.push_str(&format!(
                "  {name}:\n    worker: package://{name}\n    version: 0.23.6\n"
            )),
        }
    }
    text
}

/// A project: the compose file, a folder with `iii.worker.yaml` and
/// `interface.json` for each path worker, and the package folder of `http`.
fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a temp folder");
    let names: Vec<&str> = WORKERS.iter().map(|(name, _)| *name).collect();
    fs::write(
        root.path().join("worker-compose.yaml"),
        compose_text(&names),
    )
    .expect("compose");
    for (name, language) in WORKERS {
        let folder = match language {
            Some(language) => {
                let folder = root.path().join("workers").join(name);
                fs::create_dir_all(&folder).expect("folder");
                fs::write(
                    folder.join("iii.worker.yaml"),
                    format!("name: {name}\nlanguage: {language}\n"),
                )
                .expect("manifest");
                folder
            }
            None => {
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
    root
}

fn place(root: &Path) -> Place {
    Place {
        compose: Some(root.join("worker-compose.yaml")),
        working: root.to_path_buf(),
    }
}

fn request(workers: &[&str]) -> GenerateRequest {
    GenerateRequest {
        file: None,
        target: "javascript".into(),
        workers: workers.iter().map(|w| w.to_string()).collect(),
        ..GenerateRequest::default()
    }
}

fn verify(root: &Path, workers: &[&str]) -> Result<GenerateResult, FxError> {
    let request = GenerateRequest {
        verify: true,
        ..request(workers)
    };
    generate(&request, &place(root))
}

fn run(root: &Path, workers: &[&str]) -> GenerateResult {
    generate(&request(workers), &place(root)).expect("generated")
}

fn run_err(root: &Path, workers: &[&str]) -> FxError {
    generate(&request(workers), &place(root)).expect_err("an error")
}

/// The files of a folder, by name, with their text.
fn files(folder: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = fs::read_dir(folder)
        .expect("read the folder")
        .map(|entry| {
            let entry = entry.expect("entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, fs::read_to_string(entry.path()).expect("read"))
        })
        .collect();
    out.sort();
    out
}

fn names(folder: &Path) -> Vec<String> {
    files(folder).into_iter().map(|(name, _)| name).collect()
}

fn text(root: &Path, file: &str) -> String {
    fs::read_to_string(root.join(LIBRARY).join(file)).expect("read")
}

fn all() -> Vec<&'static str> {
    WORKERS.iter().map(|(name, _)| *name).collect()
}

#[test]
fn the_library_of_the_six_fixtures_is_the_golden_library() {
    let root = project();
    let result = run(root.path(), &all());
    let library = root.path().join(LIBRARY);
    if std::env::var_os("FX_GENERATE_BLESS").is_some() {
        let _ = fs::remove_dir_all(golden());
        fs::create_dir_all(golden()).expect("golden folder");
        for (name, text) in files(&library) {
            fs::write(golden().join(name), text).expect("bless");
        }
    }
    let made = files(&library);
    let expected = files(&golden());
    assert_eq!(
        made.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        expected.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    for ((name, made), (_, expected)) in made.iter().zip(&expected) {
        assert_eq!(made, expected, "{name} is not the golden file");
    }

    assert_eq!(result.target, "javascript");
    assert_eq!(
        result.library,
        fs::canonicalize(&library).expect("the library")
    );
    assert_eq!(result.workers, all());
    let mut written: Vec<String> = made
        .iter()
        .map(|(name, _)| format!("{LIBRARY}/{name}"))
        .collect();
    written.sort();
    let mut said = result.written.clone();
    said.sort();
    assert_eq!(said, written);
    assert!(result.removed.is_empty());
    // The folders have no source: each interface with a `source` is older than it.
    let stale: Vec<&String> = result
        .warnings
        .iter()
        .filter(|w| w.contains("is older than the source"))
        .collect();
    assert_eq!(stale.len(), 5, "{:?}", result.warnings);
    assert!(
        result.warnings.contains(&"workers/state/interface.json is older than the source of `state`. `iii call fx::check path=workers/state` writes it again.".to_string()),
        "{:?}",
        result.warnings
    );
    assert_eq!(result.warnings.len(), 5, "{:?}", result.warnings);
    assert_eq!(
        result.installs,
        [Install {
            worker: "orders".into(),
            folder: "workers/orders".into(),
            command: "npm install ../../worker-clients/javascript".into(),
        }]
    );
    // The header names the file of each interface and the hash of its bytes.
    let http = fs::read(root.path().join(".iii/workers/http/interface.json")).expect("read");
    let hash = {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(&http))
    };
    assert!(text(root.path(), "http.js").starts_with(&format!(
        "// iii:generated by fx::generate. Do not edit.\n// from .iii/workers/http/interface.json sha256:{hash}\n"
    )));
}

#[test]
fn a_second_call_gives_the_same_bytes() {
    let root = project();
    run(root.path(), &all());
    let first = files(&root.path().join(LIBRARY));
    let again = run(root.path(), &all());
    assert!(again.written.is_empty(), "{:?}", again.written);
    assert_eq!(files(&root.path().join(LIBRARY)), first);
    let again = run(root.path(), &[]);
    assert!(again.written.is_empty(), "{:?}", again.written);
    assert_eq!(again.workers, all());
    assert_eq!(files(&root.path().join(LIBRARY)), first);
}

#[test]
fn verify_passes_when_each_header_hash_is_the_interface_now() {
    let root = project();
    run(root.path(), &all());
    let library = root.path().join(LIBRARY);
    let before = files(&library);
    for workers in [all(), vec![], vec!["state"]] {
        let result = verify(root.path(), &workers).expect("the library is up to date");
        assert!(result.written.is_empty() && result.removed.is_empty());
        assert_eq!(result.workers, all(), "{workers:?}");
    }
    assert_eq!(files(&library), before);
}

#[test]
fn verify_is_fx_stale_when_a_header_hash_differs_and_writes_nothing() {
    let root = project();
    run(root.path(), &all());
    let library = root.path().join(LIBRARY);
    let before = files(&library);
    // One byte of the interface of `state` changes.
    let file = root.path().join("workers/state/interface.json");
    let text = fs::read_to_string(&file).expect("state");
    fs::write(&file, text.replacen("\"declared\"", "\"Declared\"", 1)).expect("edit");
    let now = {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(fs::read(&file).expect("read")))
    };

    let error = verify(root.path(), &[]).expect_err("stale");
    assert_eq!(error.code(), "FX_STALE");
    let message = error.to_string();
    assert!(
        message.starts_with(
            "the library is older than the interfaces. `iii call fx::generate target=javascript` makes it again.\n"
        ),
        "{message}"
    );
    for name in ["state.js", "state.d.ts"] {
        assert!(
            message.contains(&format!(
                "{LIBRARY}/{name}: from workers/state/interface.json sha256:"
            )) && message.contains(&format!("and the file has sha256:{now} now.")),
            "{name}: {message}"
        );
    }
    assert!(!message.contains("orders.js"), "{message}");
    // A named worker that did not change passes; the one that changed does not.
    verify(root.path(), &["orders"]).expect("orders is up to date");
    let error = verify(root.path(), &["state"]).expect_err("stale");
    assert!(
        error
            .to_string()
            .contains("`iii call fx::generate target=javascript worker=state`"),
        "{error}"
    );
    assert_eq!(files(&library), before, "verify writes nothing");
}

#[test]
fn verify_is_fx_stale_for_a_worker_that_left_or_is_not_in_the_library() {
    let root = project();
    run(root.path(), &["orders", "state"]);
    let error = verify(root.path(), &["notes"]).expect_err("notes has no file");
    assert_eq!(error.code(), "FX_STALE");
    for name in ["notes.js", "notes.d.ts"] {
        assert!(
            error.to_string().contains(&format!(
                "{LIBRARY}/{name}: the file of `notes` is not there."
            )),
            "{error}"
        );
    }
    fs::write(
        root.path().join("worker-compose.yaml"),
        compose_text(&["orders"]),
    )
    .expect("compose");
    let error = verify(root.path(), &[]).expect_err("state left");
    assert_eq!(error.code(), "FX_STALE");
    assert!(
        error.to_string().contains(&format!(
            "{LIBRARY}/state.js: `state` left the compose file."
        )),
        "{error}"
    );
    assert!(root.path().join(LIBRARY).join("state.js").is_file());
}

/// The index imports both files of a worker: one gone is a library that
/// does not load, and the call would write it.
#[test]
fn verify_is_fx_stale_when_one_file_of_a_worker_is_gone() {
    let root = project();
    run(root.path(), &all());
    let library = root.path().join(LIBRARY);
    fs::remove_file(library.join("state.js")).expect("remove");
    let before = files(&library);
    for workers in [vec![], vec!["state"]] {
        let error = verify(root.path(), &workers).expect_err("state.js is gone");
        assert_eq!(error.code(), "FX_STALE", "{workers:?}");
        let message = error.to_string();
        assert!(
            message.contains(&format!(
                "{LIBRARY}/state.js: the file of `state` is not there."
            )),
            "{message}"
        );
        assert!(!message.contains("state.d.ts"), "{message}");
    }
    assert_eq!(files(&library), before, "verify writes nothing");
}

#[test]
fn verify_is_fx_stale_for_a_file_that_the_worker_does_not_give_now() {
    let root = project();
    let (target, workers) = ("rust", ["state"]);
    let request = GenerateRequest {
        target: target.into(),
        ..request(&workers)
    };
    generate(&request, &place(root.path())).expect("generated");
    let old = root.path().join("worker-clients/rust/src/old_state.rs");
    fs::write(
        &old,
        "// iii:generated by fx::generate. Do not edit.\n// worker: state\n",
    )
    .expect("an old file");
    let error = generate(
        &GenerateRequest {
            verify: true,
            ..request
        },
        &place(root.path()),
    )
    .expect_err("an old file of state");
    assert_eq!(error.code(), "FX_STALE");
    assert!(
        error
            .to_string()
            .contains("worker-clients/rust/src/old_state.rs: `state` does not give this file now."),
        "{error}"
    );
    assert!(old.is_file(), "verify removes nothing");
}

#[test]
fn a_named_call_adds_its_worker_and_keeps_the_others() {
    let root = project();
    let first = run(root.path(), &["state"]);
    assert_eq!(first.workers, ["state"]);
    assert_eq!(
        names(&root.path().join(LIBRARY)),
        [
            "client.js",
            "index.d.ts",
            "index.js",
            "package.json",
            "state.d.ts",
            "state.js"
        ]
    );
    let state = text(root.path(), "state.js");

    // A new description of `state`: a call that names `notes` keeps the file of `state`.
    let file = root.path().join("workers/state/interface.json");
    let changed = fs::read_to_string(&file)
        .expect("read")
        .replace("Read the value stored at a key", "Read one value at a key");
    fs::write(&file, changed).expect("write");
    let second = run(root.path(), &["notes"]);
    assert_eq!(second.workers, ["notes", "state"]);
    assert_eq!(text(root.path(), "state.js"), state);
    assert_eq!(
        second.written,
        [
            "worker-clients/javascript/notes.js",
            "worker-clients/javascript/notes.d.ts",
            "worker-clients/javascript/index.js",
            "worker-clients/javascript/index.d.ts",
        ]
    );
    let index = text(root.path(), "index.js");
    assert!(
        index.contains("export * from './notes.js'\nexport * from './state.js'\n"),
        "{index}"
    );
    // Each name once: a name twice is the same as once.
    let twice = run(root.path(), &["notes", "notes"]);
    assert!(twice.written.is_empty(), "{:?}", twice.written);
}

#[test]
fn a_call_with_no_names_makes_each_file_again() {
    let root = project();
    run(root.path(), &["state", "notes"]);
    let notes = text(root.path(), "notes.js");
    let file = root.path().join("workers/state/interface.json");
    let changed = fs::read_to_string(&file)
        .expect("read")
        .replace("Read the value stored at a key", "Read one value at a key");
    fs::write(&file, changed).expect("write");
    let result = run(root.path(), &[]);
    assert_eq!(result.workers, ["notes", "state"], "no worker is added");
    assert_eq!(
        result.written,
        [
            "worker-clients/javascript/state.js",
            "worker-clients/javascript/state.d.ts"
        ]
    );
    assert!(text(root.path(), "state.js").contains("Read one value at a key"));
    assert_eq!(text(root.path(), "notes.js"), notes);

    // A worker whose interface is gone keeps its files, with a warning.
    fs::remove_file(root.path().join("workers/notes/interface.json")).expect("remove");
    let result = run(root.path(), &[]);
    assert_eq!(result.workers, ["notes", "state"]);
    assert_eq!(text(root.path(), "notes.js"), notes);
    assert!(
        result.warnings.contains(
            &"`notes` has no interface.json now, in workers/notes: its files stay as they were."
                .to_string()
        ),
        "{:?}",
        result.warnings
    );
}

#[test]
fn a_call_with_no_names_on_no_library_writes_nothing() {
    let root = project();
    let result = run(root.path(), &[]);
    assert!(result.workers.is_empty() && result.written.is_empty());
    assert!(result.installs.is_empty());
    assert_eq!(
        result.warnings,
        [
            "worker-clients/javascript has no worker file. Name the workers: `iii call fx::generate target=javascript worker=<name>`."
        ]
    );
    assert!(!root.path().join("worker-clients").exists());
}

#[test]
fn a_container_that_left_the_compose_file_leaves_the_library() {
    for named in [&[][..], &["state"][..]] {
        let root = project();
        run(root.path(), &["state", "notes"]);
        let compose = root.path().join("worker-compose.yaml");
        let without: Vec<&str> = all().into_iter().filter(|w| *w != "notes").collect();
        fs::write(&compose, compose_text(&without)).expect("compose");
        let result = run(root.path(), named);
        assert_eq!(result.workers, ["state"], "{named:?}");
        assert_eq!(
            result.removed,
            [
                "worker-clients/javascript/notes.js",
                "worker-clients/javascript/notes.d.ts"
            ]
        );
        assert!(
            result.warnings.contains(
                &"`notes` left the compose file: its files leave the library.".to_string()
            ),
            "{:?}",
            result.warnings
        );
        assert!(!root.path().join(LIBRARY).join("notes.js").exists());
        assert!(!text(root.path(), "index.js").contains("notes"));
        assert!(!text(root.path(), "index.d.ts").contains("notes"));
    }
}

#[test]
fn a_package_with_no_folder_asks_for_a_build() {
    let root = project();
    run(root.path(), &["http", "state"]);
    let before = files(&root.path().join(LIBRARY));
    fs::remove_dir_all(root.path().join(".iii/workers/http")).expect("remove");
    for named in [&["http"][..], &[][..]] {
        let error = run_err(root.path(), named);
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert_eq!(
            error.to_string(),
            "`http` is a package, and its folder .iii/workers/http is not there. Run `iii compose build` first."
        );
        assert_eq!(files(&root.path().join(LIBRARY)), before, "nothing changes");
    }
}

#[test]
fn a_named_worker_with_no_interface_or_no_container_is_an_error() {
    let root = project();
    fs::remove_file(root.path().join("workers/orders/interface.json")).expect("remove");
    let error = run_err(root.path(), &["state", "orders"]);
    assert_eq!(error.code(), "FX_BAD_REQUEST");
    assert_eq!(
        error.to_string(),
        "`orders` has no interface.json in workers/orders. `iii call fx::check path=workers/orders` writes it."
    );
    let error = run_err(root.path(), &["billing"]);
    assert_eq!(
        error.to_string(),
        "the compose file has no container `billing`. It has: audit, http, notes, orders, state, stock."
    );
    assert!(
        !root.path().join("worker-clients").exists(),
        "nothing is written"
    );
}

#[test]
fn a_target_that_is_not_there_is_an_error() {
    let root = project();
    let cases = [
        (
            "",
            "`target` is empty. It names the language of the library: javascript, rust, python, go.",
        ),
        (
            "typescript",
            "TypeScript is `javascript`: the library has `.d.ts` types. The targets: javascript, rust, python, go.",
        ),
        (
            "cobol",
            "`cobol` is not a target. The targets: javascript, rust, python, go.",
        ),
    ];
    for (target, message) in cases {
        let mut request = request(&["state"]);
        request.target = target.into();
        let error = generate(&request, &place(root.path())).expect_err(target);
        assert_eq!(
            (error.code(), error.to_string().as_str()),
            ("FX_BAD_REQUEST", message)
        );
    }
    let mut request = request(&["state"]);
    request.file = Some("other.yaml".into());
    let error = generate(&request, &place(root.path())).expect_err("no file");
    assert!(
        error.to_string().contains("other.yaml is not there"),
        "{error}"
    );
}

#[test]
fn a_file_of_a_person_in_the_library_stays() {
    let root = project();
    run(root.path(), &["state"]);
    let mine = root.path().join(LIBRARY).join("helpers.js");
    fs::write(&mine, "export const mine = 1\n").expect("write");
    let result = run(root.path(), &[]);
    assert_eq!(result.workers, ["state"]);
    assert_eq!(
        result.warnings.first().map(String::as_str),
        Some(
            "worker-clients/javascript/helpers.js has no iii:generated header: fx::generate leaves it as it is, and the index does not export it."
        )
    );
    assert_eq!(
        fs::read_to_string(&mine).expect("read"),
        "export const mine = 1\n"
    );
    // A file of a person with the name of a worker file is not written over.
    let theirs = root.path().join(LIBRARY).join("notes.d.ts");
    fs::write(&theirs, "export type Mine = 1\n").expect("write");
    let error = run_err(root.path(), &["notes"]);
    assert_eq!(
        error.to_string(),
        "worker-clients/javascript/notes.d.ts is not a file of fx::generate: it has no iii:generated header. Move it, then call again."
    );
    assert!(!root.path().join(LIBRARY).join("notes.js").exists());
}

/// A project of `path://` TypeScript workers in `root/<base>`: each worker
/// with an interface of these function ids.
fn small_project(root: &Path, base: &str, workers: &[(&str, &[&str])]) -> PathBuf {
    let project = root.join(base);
    let mut compose = String::from("containers:\n");
    for (name, ids) in workers {
        compose.push_str(&format!("  {name}:\n    worker: path://workers/{name}\n"));
        let folder = project.join("workers").join(name);
        fs::create_dir_all(&folder).expect("folder");
        fs::write(
            folder.join("iii.worker.yaml"),
            format!("name: {name}\nlanguage: typescript\n"),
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
    fs::write(project.join("worker-compose.yaml"), compose).expect("compose");
    project
}

#[test]
fn a_kept_worker_file_counts_in_the_check_of_the_export_names() {
    // One call of both; a call of one that is a group of the other.
    for (ids, name) in [
        (["orders::save", "orders::save"], "orders.save"),
        (["orders::item::save", "orders::item"], "orders.item"),
        (["orders::item", "orders::item::save"], "orders.item"),
    ] {
        let root = tempfile::tempdir().expect("a temp folder");
        let project = small_project(root.path(), ".", &[("a", &ids[..1]), ("b", &ids[1..])]);
        run(&project, &["a"]);
        let before = files(&project.join(LIBRARY));
        let expected = format!("`a` and `b` both give `{name}`: the index exports one name once.");
        // `b` alone: the index keeps `a`.
        let error = run_err(&project, &["b"]);
        assert_eq!(
            (error.code(), error.to_string()),
            ("FX_BAD_REQUEST", expected.clone())
        );
        assert_eq!(files(&project.join(LIBRARY)), before, "nothing changes");
        // The names are the ones on the disk: `a` with no interface now keeps its file.
        fs::remove_file(project.join("workers/a/interface.json")).expect("remove");
        assert_eq!(run_err(&project, &["b"]).to_string(), expected);
    }
}

#[test]
fn two_workers_with_calls_below_one_name_give_one_object() {
    let root = tempfile::tempdir().expect("a temp folder");
    let ids: [(&str, &[&str]); 3] = [
        ("cron", &["cron::runs::list", "cron::state::size"]),
        ("state", &["state::get", "cron::state::get"]),
        ("web", &["web::fetch"]),
    ];
    let project = small_project(root.path(), ".", &ids);
    // Each worker keeps its files as they are alone; the index joins the name.
    run(&project, &["state", "web"]);
    let alone = text(&project, "state.js");
    assert!(!text(&project, "index.js").contains("__iii_merged"));
    run(&project, &["cron"]);
    assert_eq!(text(&project, "state.js"), alone);
    let index = text(&project, "index.js");
    assert!(
        index.contains(
            "const __iii_shared0 = __iii_merged(calls0(__iii_currentClient), calls1(__iii_currentClient)).cron\n\
             export { __iii_shared0 as cron }\n"
        ),
        "{index}"
    );
    let types = text(&project, "index.d.ts");
    assert!(
        types.contains(
            "declare const __iii_shared0: ReturnType<typeof calls0>['cron'] & ReturnType<typeof calls1>['cron']\n\
             export { __iii_shared0 as cron }\n"
        ),
        "{types}"
    );
}

#[test]
fn a_kept_type_name_out_of_ascii_counts_as_in_one_call() {
    let workers: [(&str, &[&str]); 2] = [("a", &["Shop::café"]), ("b", &["shop::café"])];
    let expected = "`a` and `b` both give `ShopCaféInput`: the index exports one name once.";
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), ".", &workers);
    assert_eq!(run_err(&project, &["a", "b"]).to_string(), expected);
    // `a` first, then `b` alone: the type names of `a` come from its file.
    run(&project, &["a"]);
    let error = run_err(&project, &["b"]);
    assert_eq!(
        (error.code(), error.to_string().as_str()),
        ("FX_BAD_REQUEST", expected)
    );
}

#[test]
fn an_empty_library_gives_the_same_installs_again() {
    let root = project();
    run(root.path(), &["state"]);
    let without: Vec<&str> = all().into_iter().filter(|w| *w != "state").collect();
    fs::write(
        root.path().join("worker-compose.yaml"),
        compose_text(&without),
    )
    .expect("compose");
    // The last worker leaves: the index has no worker, and `orders` can install it.
    let first = run(root.path(), &[]);
    assert!(first.workers.is_empty());
    assert_eq!(first.installs.len(), 1, "{:?}", first.installs);
    assert_eq!(first.installs[0].worker, "orders");
    let again = run(root.path(), &[]);
    assert!(again.written.is_empty());
    assert_eq!(again.installs, first.installs);
    assert_eq!(again.library, first.library);
}

#[test]
fn a_kept_worker_needs_both_of_its_files() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), ".", &[("a", &["a::get"]), ("b", &["b::get"])]);
    let library = project.join(LIBRARY);
    let message = |file: &str, problem: &str| {
        format!(
            "`a` stays in the library, and worker-clients/javascript/{file} {problem}: the index \
             imports both files of a worker. Name `a` to make its files again, or remove its other file."
        )
    };
    run(&project, &["a"]);
    let a_js = text(&project, "a.js");
    let cases = [
        ("a.js", None, "is not there"),
        (
            "a.js",
            Some("export const a = 1\n"),
            "has no iii:generated header",
        ),
        ("a.d.ts", None, "is not there"),
    ];
    for (file, mine, problem) in cases {
        run(&project, &["a"]);
        match mine {
            Some(text) => fs::write(library.join(file), text).expect("write"),
            None => fs::remove_file(library.join(file)).expect("remove"),
        }
        let before = files(&library);
        let error = run_err(&project, &["b"]);
        assert_eq!(
            (error.code(), error.to_string()),
            ("FX_BAD_REQUEST", message(file, problem))
        );
        assert_eq!(files(&library), before, "nothing changes");
        if mine.is_some() {
            fs::remove_file(library.join(file)).expect("remove");
        }
    }
    // Named, `a` gets both files again.
    run(&project, &["a", "b"]);
    assert_eq!(text(&project, "a.js"), a_js);
    assert!(library.join("a.d.ts").is_file());
}

#[test]
fn a_worker_in_the_compose_folder_installs_a_local_folder() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = root.path();
    fs::write(
        project.join("worker-compose.yaml"),
        "containers:\n  web:\n    worker: path://.\n",
    )
    .expect("compose");
    fs::write(
        project.join("iii.worker.yaml"),
        "name: web\nlanguage: typescript\n",
    )
    .expect("manifest");
    fs::write(
        project.join("interface.json"),
        serde_json::json!({ "functions": [{ "id": "web::get" }] }).to_string(),
    )
    .expect("interface");
    let result = run(project, &["web"]);
    // `worker-clients/javascript` alone is a GitHub repository to npm.
    assert_eq!(
        result.installs,
        [Install {
            worker: "web".into(),
            folder: ".".into(),
            command: "npm install ./worker-clients/javascript".into(),
        }]
    );
}

#[test]
fn a_worker_with_only_runtime_kind_installs_like_its_language() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = root.path();
    fs::write(
        project.join("worker-compose.yaml"),
        "containers:\n  web:\n    worker: path://.\n",
    )
    .expect("compose");
    fs::write(
        project.join("iii.worker.yaml"),
        "name: web\nruntime:\n  kind: typescript\n",
    )
    .expect("manifest");
    fs::write(
        project.join("interface.json"),
        serde_json::json!({ "functions": [{ "id": "web::get" }] }).to_string(),
    )
    .expect("interface");
    let result = run(project, &["web"]);
    // `worker-clients/javascript` alone is a GitHub repository to npm.
    assert_eq!(
        result.installs,
        [Install {
            worker: "web".into(),
            folder: ".".into(),
            command: "npm install ./worker-clients/javascript".into(),
        }]
    );
}

#[test]
fn a_worker_with_only_its_types_file_is_in_the_library() {
    let root = project();
    run(root.path(), &["state", "notes"]);
    let library = root.path().join(LIBRARY);
    let state = text(root.path(), "state.js");
    // No names: the `.js` of a worker in the compose file is made again.
    fs::remove_file(library.join("state.js")).expect("remove");
    let result = run(root.path(), &[]);
    assert_eq!(result.workers, ["notes", "state"]);
    assert_eq!(result.written, ["worker-clients/javascript/state.js"]);
    assert_eq!(text(root.path(), "state.js"), state);
    // A container that left the compose file: its `.d.ts` leaves too.
    fs::remove_file(library.join("notes.js")).expect("remove");
    let without: Vec<&str> = all().into_iter().filter(|w| *w != "notes").collect();
    fs::write(
        root.path().join("worker-compose.yaml"),
        compose_text(&without),
    )
    .expect("compose");
    let result = run(root.path(), &[]);
    assert_eq!(result.workers, ["state"]);
    assert_eq!(result.removed, ["worker-clients/javascript/notes.d.ts"]);
    assert!(!library.join("notes.d.ts").exists());
    assert!(!text(root.path(), "index.d.ts").contains("notes"));
}

#[test]
fn an_install_path_with_a_space_is_one_word() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), "my project", &[("web", &["web::get"])]);
    // The worker is out of the project folder: the path to the library has the space.
    fs::rename(project.join("workers/web"), root.path().join("web")).expect("move");
    fs::write(
        project.join("worker-compose.yaml"),
        "containers:\n  web:\n    worker: path://../web\n",
    )
    .expect("compose");
    let result = run(&project, &["web"]);
    let path = "../my project/worker-clients/javascript";
    let word = if cfg!(windows) {
        format!("\"{path}\"")
    } else {
        format!("'{path}'")
    };
    assert_eq!(
        result.installs,
        [Install {
            worker: "web".into(),
            folder: "../web".into(),
            command: format!("npm install {word}"),
        }]
    );
}

#[test]
fn a_schema_that_expands_too_far_writes_nothing() {
    // 17 definitions, each with 4 fields of the next: 4^16 strings.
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
    let schema = serde_json::json!({ "$ref": "#/definitions/D0", "definitions": definitions });
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(root.path(), ".", &[("big", &["big::get"])]);
    let interface = serde_json::json!({ "functions": [{ "id": "big::get", "request": schema }] });
    fs::write(
        project.join("workers/big/interface.json"),
        interface.to_string(),
    )
    .expect("interface");
    let error = run_err(&project, &["big"]);
    assert_eq!(error.code(), "FX_BAD_REQUEST");
    assert!(
        error
            .to_string()
            .starts_with("`big`: the schemas of its functions expand to more than 100000 types"),
        "{error}"
    );
    assert!(
        !project.join("worker-clients").exists(),
        "nothing is written"
    );
}

// ---------------------------------------------------------------------------
// The library in tsc and in node
// ---------------------------------------------------------------------------

/// `tsc` of the repository's node tooling, or `III_FX_TSC`. On Windows,
/// pnpm puts `tsc.cmd` beside the shell script `tsc`.
fn tsc() -> PathBuf {
    let name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
    std::env::var_os("III_FX_TSC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../sdk/packages/node/iii/node_modules/.bin")
                .join(name)
        })
}

/// The library as the package `worker-clients` of a consumer, as `npm install
/// <folder>` puts it: a link on Unix, a copy of its files on Windows (a link
/// there needs a privilege).
fn install_library(library: &Path, consumer: &Path) {
    let to = consumer.join("node_modules/worker-clients");
    #[cfg(unix)]
    std::os::unix::fs::symlink(library, &to).expect("link");
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&to).expect("folder");
        for (name, text) in files(library) {
            fs::write(to.join(name), text).expect("copy");
        }
    }
}

/// The Node SDK of this tree as the package `iii-sdk` of a consumer: built
/// once with its workspace packages (`pnpm --filter iii-sdk... run build`),
/// then a link on Unix, a junction on Windows.
fn install_sdk(consumer: &Path) {
    static BUILT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the repository");
    let sdk = repository
        .join("sdk")
        .join("packages")
        .join("node")
        .join("iii");
    BUILT.get_or_init(|| {
        let mut pnpm = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "pnpm"]);
            command
        } else {
            Command::new("pnpm")
        };
        let built = pnpm
            .args(["--filter", "iii-sdk...", "run", "build"])
            .current_dir(repository)
            .output()
            .expect("pnpm runs");
        assert!(
            built.status.success(),
            "the build of the Node SDK:\n{}{}",
            String::from_utf8_lossy(&built.stdout),
            String::from_utf8_lossy(&built.stderr)
        );
    });
    let to = consumer.join("node_modules").join("iii-sdk");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&sdk, &to).expect("link");
    #[cfg(not(unix))]
    {
        let junction = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&to)
            .arg(&sdk)
            .output()
            .expect("mklink runs");
        assert!(junction.status.success(), "mklink /J {}", to.display());
    }
}

/// A consumer of the library: the files of `tests/fx/generate/consumer`, the
/// library as its package `worker-clients`, the Node SDK of this tree as
/// `iii-sdk`, and `each.ts`, which calls each public function of the six
/// interfaces with its own types.
fn consumer(root: &Path) -> PathBuf {
    let folder = root.join("consumer");
    fs::create_dir_all(folder.join("node_modules")).expect("folder");
    for (name, text) in files(&fixtures().join("generate/consumer")) {
        fs::write(folder.join(name), text).expect("copy");
    }
    install_library(&root.join(LIBRARY), &folder);
    install_sdk(&folder);
    let mut each = vec!["import * as lib from 'worker-clients'".to_string()];
    each.push("declare const client: lib.Client".into());
    for (worker, _) in WORKERS {
        let text =
            fs::read_to_string(fixtures().join(worker).join("interface.json")).expect("read");
        let interface: serde_json::Value = serde_json::from_str(&text).expect("json");
        for entry in interface["functions"].as_array().expect("functions") {
            if entry.get("private").is_some() {
                continue;
            }
            let id = entry["id"].as_str().expect("id");
            let path = iii_compose::fx::target::binding_names(id, "typescript").join(".");
            let base: String = iii_compose::fx::target::binding_names(id, "typescript")
                .iter()
                .map(|name| {
                    name.split(|c: char| !c.is_alphanumeric())
                        .filter(|part| !part.is_empty())
                        .map(|part| {
                            let mut chars = part.chars();
                            chars
                                .next()
                                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                                .unwrap_or_default()
                        })
                        .collect::<String>()
                })
                .collect();
            each.push(format!(
                "export async function {base}(input: lib.{base}Input): Promise<[lib.{base}Output, lib.{base}Output]> {{\n  return [await lib.{path}(input), await lib.withClient(client).{path}(input)]\n}}"
            ));
        }
    }
    fs::write(folder.join("each.ts"), each.join("\n") + "\n").expect("each.ts");
    folder
}

#[test]
#[ignore = "needs node and tsc: `pnpm install` at the repository root, or III_FX_TSC=<tsc>"]
fn calls_with_the_names_of_module_bindings_type_check_and_run_in_node() {
    let root = tempfile::tempdir().expect("a temp folder");
    let project = small_project(
        root.path(),
        ".",
        &[
            ("calls", &["calls::save"]),
            ("currentClient", &["currentClient::save"]),
            // Two names of two workers; `calls0` is a binding of the index.
            (
                "cron",
                &[
                    "cron::runs::list",
                    "cron::state::size",
                    "calls0::a",
                    "cron::new",
                ],
            ),
            ("state", &["state::get", "cron::state::get", "calls0::b"]),
        ],
    );
    run(&project, &["calls", "currentClient", "cron", "state"]);
    let folder = project.join("consumer");
    fs::create_dir_all(folder.join("node_modules")).expect("folder");
    install_library(&project.join(LIBRARY), &folder);
    fs::write(folder.join("package.json"), "{ \"type\": \"module\" }\n").expect("package");
    fs::write(
        folder.join("names.ts"),
        "import { calls, calls0, cron, currentClient, state, withClient, type Client, type CronStateGetInput } from 'worker-clients'\n\
         declare const other: Client\n\
         const input: CronStateGetInput = {}\n\
         export const all: Promise<unknown>[] = [calls.save({}), currentClient.save({}), withClient(other).calls.save({}),\n\
         cron.runs.list({}), cron.state.size({}), cron.state.get(input), state.get({}), calls0.a({}), calls0.b({}), cron.new({}), withClient(other).cron.state.get(input)]\n\
         // @ts-expect-error no worker has this call\n\
         export const none = cron.state.set\n",
    )
    .expect("names.ts");
    fs::write(
        folder.join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true, "noEmit": true, "module": "nodenext",
  "moduleResolution": "nodenext", "target": "es2022", "skipLibCheck": false, "types": [] },
  "files": ["names.ts"] }"#,
    )
    .expect("tsconfig");
    let tsc_run = Command::new(tsc())
        .args(["-p", "tsconfig.json"])
        .current_dir(&folder)
        .output()
        .expect("tsc runs");
    assert!(
        tsc_run.status.success(),
        "tsc:\n{}{}",
        String::from_utf8_lossy(&tsc_run.stdout),
        String::from_utf8_lossy(&tsc_run.stderr)
    );
    fs::write(
        folder.join("names.mjs"),
        "const seen = []\n\
         const lib = await import('worker-clients')\n\
         const client = { async call(request) { seen.push(request.function_id) } }\n\
         await lib.withClient(client).calls.save({})\n\
         await lib.withClient(client).currentClient.save({})\n\
         const { cron, calls0 } = lib.withClient(client)\n\
         for (const call of [cron.runs.list, cron.state.size, cron.state.get, calls0.a, calls0.b]) await call({})\n\
         globalThis[Symbol.for('iii-sdk.current-client')] = () => client\n\
         for (const call of [lib.cron.state.size, lib.cron.state.get, lib.calls0.b]) await call({})\n\
         console.log(JSON.stringify([seen, typeof lib.calls.save, typeof lib.currentClient.save]))\n",
    )
    .expect("names.mjs");
    let node = Command::new("node")
        .arg("names.mjs")
        .current_dir(&folder)
        .output()
        .expect("node runs");
    assert!(
        node.status.success(),
        "node:\n{}{}",
        String::from_utf8_lossy(&node.stdout),
        String::from_utf8_lossy(&node.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&node.stdout).trim(),
        concat!(
            r#"[["calls::save","currentClient::save","cron::runs::list","cron::state::size","cron::state::get","#,
            r#""calls0::a","calls0::b","cron::state::size","cron::state::get","calls0::b"],"function","function"]"#
        )
    );
}

#[test]
#[ignore = "needs node, tsc and pnpm: `pnpm install` at the repository root"]
fn the_library_type_checks_and_runs_in_node() {
    let root = project();
    run(root.path(), &all());
    let folder = consumer(root.path());

    // Each function and the typed calls compile; a wrong field does not.
    let good = Command::new(tsc())
        .args(["-p", "tsconfig.json"])
        .current_dir(&folder)
        .output()
        .expect("tsc runs");
    assert!(
        good.status.success(),
        "tsc:\n{}{}",
        String::from_utf8_lossy(&good.stdout),
        String::from_utf8_lossy(&good.stderr)
    );
    let wrong = Command::new(tsc())
        .args(["-p", "tsconfig.wrong.json"])
        .current_dir(&folder)
        .output()
        .expect("tsc runs");
    let out = String::from_utf8_lossy(&wrong.stdout);
    assert!(!wrong.status.success(), "wrong.ts compiled:\n{out}");
    let errors: Vec<&str> = out
        .lines()
        .filter(|line| line.contains("error TS"))
        .collect();
    assert_eq!(errors.len(), 3, "{out}");
    assert!(
        errors[0].starts_with("wrong.ts(4,")
            && errors[0].contains("TS2561")
            && errors[0].contains("'valeu'"),
        "{out}"
    );
    assert!(
        errors[1].starts_with("wrong.ts(6,") && errors[1].contains("TS2322"),
        "{out}"
    );
    assert!(
        errors[2].starts_with("wrong.ts(8,")
            && errors[2].contains("TS2551")
            && errors[2].contains("'sett'"),
        "{out}"
    );

    // A real client of the SDK, on a fake engine: the library finds it with no
    // resolver of the test.
    let node = Command::new("node")
        .arg("run.mjs")
        .current_dir(&folder)
        .output()
        .expect("node runs");
    let stdout = String::from_utf8_lossy(&node.stdout);
    assert!(
        node.status.success(),
        "node:\n{stdout}{}",
        String::from_utf8_lossy(&node.stderr)
    );
    // The SDK logs on stdout too: the JSON is the last line.
    let last = stdout.lines().last().unwrap_or_default();
    let seen: serde_json::Value =
        serde_json::from_str(last).unwrap_or_else(|error| panic!("{error}:\n{stdout}"));
    assert_eq!(
        seen,
        serde_json::json!({
            "before": "worker-clients: no iii SDK of this process gives its client. Call registerWorker of iii-sdk first, or use withClient(client). An iii-sdk with no currentClient gives this error too: install the iii-sdk of your version of iii.",
            "noClient": "this process has no iii client: call registerWorker first",
            "one": [
                ["state::set", { "scope": "orders", "key": "o-1", "value": 1 }],
                ["http::webhook-listener::status", {}],
                ["state::list_keys", { "scope": "orders" }]
            ],
            "result": { "engine": "one", "function_id": "state::set" },
            "given": [
                { "function_id": "notes::get", "payload": { "id": "n-1", "tenant": "t" } }
            ],
            "twoClients": "this process has 2 iii clients and no handler runs here: pass the client to the call",
            "two": [["state::get", { "scope": "orders", "key": "o-2" }]],
            "inHandler": { "engine": "two", "function_id": "state::get" }
        })
    );
}
