// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check` of JavaScript workers that have a `package-lock.json` and the library
//! `worker-clients`: the npm of each VM installs from the lock that the npm of this host wrote.
//! Ignored: it boots three microVMs for each check.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//! - `npm` in `PATH`, and the network.
//!
//! `cargo test -p iii --test fx_check_npm -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use iii_compose::fx::boundary::SandboxChoice;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::report::Progress;
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use serde_json::{Value, json};

/// Each worker of the run: its name, its folder and its install.
const WORKERS: [(&str, &str, &str); 3] = [
    ("orders", "workers/orders", "npm ci"),
    ("stock", "workers/stock", "npm install"),
    ("near", "near", "npm ci"),
];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

/// A project with [`WORKERS`], where `worker-clients` is the folder `library` or a link to it.
fn project(root: &Path, library: &str, home: &OsString) {
    write(
        &root.join(library).join("javascript/package.json"),
        r#"{ "name": "worker-clients", "version": "0.0.0", "type": "module", "main": "./index.js" }"#,
    );
    write(
        &root.join(library).join("javascript/index.js"),
        "export const library = 'worker-clients'\n",
    );
    if library != "worker-clients" {
        std::os::unix::fs::symlink(library, root.join("worker-clients")).expect("a link");
    }
    let mut compose = "containers:\n".to_string();
    for (name, folder, install) in WORKERS {
        let needs = match name {
            "orders" => "    start_after: [stock, near]\n",
            _ => "",
        };
        compose.push_str(&format!(
            "  {name}:\n    worker: path://./{folder}\n{needs}"
        ));
        let at = root.join(folder);
        write(
            &at.join("iii.worker.yaml"),
            &format!(
                "iii: v1\nname: {name}\nlanguage: javascript\nmanifest: package.json\n\
                 scripts:\n  install: {install}\n  start: node worker.js\n"
            ),
        );
        write(
            &at.join("package.json"),
            r#"{ "private": true, "type": "module", "dependencies": { "iii-sdk": "0.28.0-alpha.3" } }"#,
        );
        write(
            &at.join("worker.js"),
            &format!(
                "import {{ registerWorker }} from 'iii-sdk'\nimport {{ library }} from 'worker-clients'\n\n\
                 const iii = registerWorker(process.env.III_URL)\n\
                 iii.registerFunction('{name}::library', async () => ({{ library }}))\n"
            ),
        );
        let up = "../".repeat(folder.split('/').count());
        let installed = Command::new("npm")
            .args(["install", "--no-audit", "--no-fund"])
            .arg(format!("{up}worker-clients/javascript"))
            .env("HOME", home)
            .current_dir(&at)
            .output()
            .expect("npm in PATH");
        assert!(installed.status.success(), "{installed:?}");
        let lock = std::fs::read(at.join("package-lock.json")).expect("a lock");
        let lock: Value = serde_json::from_slice(&lock).expect("JSON");
        let link = &lock["packages"]["node_modules/worker-clients"]["resolved"];
        assert_eq!(link, &json!(format!("{up}{library}/javascript")), "{name}");
    }
    write(&root.join("worker-compose.yaml"), &compose);
    write(
        &root.join("workers/orders/cases.json"),
        r#"{ "cases": [{ "function": "orders::library" }] }"#,
    );
}

/// The check of `orders`, whose run starts each worker of the project.
fn check(library: &str) {
    let dir = tempfile::tempdir().expect("a temp root");
    // A project of a repository, two folders down: a link can go out of the project.
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    std::fs::create_dir(root.join(".git")).expect("mkdir");
    let root = root.join("apps/shop");
    std::fs::create_dir_all(&root).expect("mkdir");
    // The HOME of this process moves: only the first check has the one of the user.
    static USER_HOME: OnceLock<Option<OsString>> = OnceLock::new();
    let user = USER_HOME.get_or_init(|| std::env::var_os("HOME")).clone();
    project(&root, library, user.as_ref().expect("a HOME"));
    let locks = || WORKERS.map(|(_, at, _)| std::fs::read(root.join(at).join("package-lock.json")));
    let before = locks().map(|lock| lock.expect("a lock"));
    // SAFETY: no thread of this binary runs a test now (one test at a time).
    unsafe {
        let images = std::env::var_os("III_FX_E2E_HOME").or(user);
        std::env::set_var(SANDBOX_HOME_ENV, images.expect("a HOME"));
        std::env::set_var("HOME", root.join("home"));
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let place = Place {
        compose: Some(root.join("worker-compose.yaml")),
        working: root.clone(),
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let request = CheckRequest {
        path: "workers/orders".into(),
        sandbox: SandboxChoice::Vm,
        ..CheckRequest::default()
    };
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let progress = Progress::default();
    let checked = runtime.block_on(check_request(&request, &place, &bench, &progress));
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    // A worker registers its function only when npm installed the library.
    let checked = serde_json::to_value(&checked).expect("JSON");
    assert_eq!(checked["functions"][0]["id"], "orders::library");
    assert_eq!(checked["errors"], json!([]), "{checked:#}");
    let after = locks().map(|lock| lock.expect("a lock"));
    assert!(before == after, "the check changed a lock of the project");
}

#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, npm, the network, and III_FX_SANDBOX_ADAPTER"]
fn npm_installs_the_library_from_the_lock_of_the_host() {
    check("worker-clients");
}

#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, npm, the network, and III_FX_SANDBOX_ADAPTER"]
fn npm_installs_a_linked_library_from_the_lock_of_the_host() {
    check("shared/clients");
}

/// npm saves `../../../../worker-clients`, and the VM has the library at `/worker-clients`.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, npm, the network, and III_FX_SANDBOX_ADAPTER"]
fn npm_installs_a_library_linked_out_of_the_project_from_the_lock_of_the_host() {
    check("../../worker-clients");
}
