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
    }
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
            "`target` is empty. It names the language of the library: javascript.",
        ),
        (
            "typescript",
            "TypeScript is `javascript`: the library has `.d.ts` types. The targets: javascript.",
        ),
        (
            "rust",
            "`rust` comes in a later version. The targets: javascript.",
        ),
        ("cobol", "`cobol` is not a target. The targets: javascript."),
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

// ---------------------------------------------------------------------------
// The library in tsc and in node
// ---------------------------------------------------------------------------

/// `tsc` of the repository's node tooling, or `III_FX_TSC`.
fn tsc() -> PathBuf {
    std::env::var_os("III_FX_TSC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../sdk/packages/node/iii/node_modules/.bin/tsc")
        })
}

/// A consumer of the library: the files of `tests/fx/generate/consumer`, the
/// library as its package `worker-clients`, and `each.ts`, which calls each
/// public function of the six interfaces with its own types.
fn consumer(root: &Path) -> PathBuf {
    let folder = root.join("consumer");
    fs::create_dir_all(folder.join("node_modules")).expect("folder");
    for (name, text) in files(&fixtures().join("generate/consumer")) {
        fs::write(folder.join(name), text).expect("copy");
    }
    // As `npm install <folder>` does: a link to the folder.
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        root.join(LIBRARY),
        folder.join("node_modules/worker-clients"),
    )
    .expect("link");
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

    // The library finds the client of the SDK through globalThis.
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
    let seen: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    assert_eq!(
        seen,
        serde_json::json!({
            "before": "worker-clients: no iii SDK of this process gives its client. Call registerWorker of iii-sdk first, or use withClient(client).",
            "sdk": [
                ["sdk", { "function_id": "state::set", "payload": { "scope": "orders", "key": "o-1", "value": 1 } }],
                ["sdk", { "function_id": "http::webhook-listener::status", "payload": {} }],
                ["sdk", { "function_id": "state::list_keys", "payload": { "scope": "orders" } }]
            ],
            "given": [
                ["other", { "function_id": "notes::get", "payload": { "id": "n-1", "tenant": "t" } }]
            ],
            "result": { "new_value": 1 }
        })
    );
}
