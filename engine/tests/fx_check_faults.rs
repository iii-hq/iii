// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fails` and `before` of `cases.json` on the stack of this build, with the worker of
//! `crates/iii-compose/tests/fx/faults-e2e`: a file and a thread. A check in a VM and one in a jail
//! write the same `interface.json`, on each architecture. Ignored: they start sandboxes and pull
//! images.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`; for a jail, with `iii-jail`
//!   and `iii-door`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//! - `FX_FAULTS_BLESS=1` writes each `interface.json` again.
//!
//! `cargo test -p iii --test fx_check_faults -- --ignored --nocapture --test-threads 1 in_a_jail`
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use iii_compose::fx::boundary::SandboxChoice;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::report::Progress;
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use serde_json::{Value, json};

/// The HOME of the adapter. The one of this process moves: a test writes nothing in the user's.
fn home() -> Option<PathBuf> {
    static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    let user = USER_HOME.get_or_init(|| {
        let user = std::env::var_os("HOME").map(PathBuf::from);
        let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-faults-home");
        std::fs::create_dir_all(&home).expect("a private HOME");
        // SAFETY: no thread of this binary runs a test now (one test at a time).
        unsafe { std::env::set_var("HOME", &home) };
        user
    });
    let own = std::env::var_os("III_FX_E2E_HOME").map(PathBuf::from);
    own.or_else(|| user.clone())
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("a folder") {
        let from = entry.expect("an entry").path();
        let to = to.join(from.file_name().expect("a name"));
        match from.is_dir() {
            true => copy(&from, &to),
            false => drop(std::fs::copy(&from, &to).expect("a copy")),
        }
    }
}

/// The check of a copy of the worker. Its `interface.json` is the one in the tree.
fn check_worker(name: &str, sandbox: SandboxChoice) -> Value {
    if let Some(home) = home() {
        // SAFETY: no thread of this binary runs a test now (one test at a time).
        unsafe { std::env::set_var(SANDBOX_HOME_ENV, home) };
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/iii-compose/tests/fx/faults-e2e")
        .join(name);
    let root = tempfile::tempdir().expect("a temp root");
    let folder = root.path().join(name);
    copy(&source, &folder);
    let request = CheckRequest {
        path: ".".into(),
        sandbox,
        full: true,
        ..CheckRequest::default()
    };
    let place = Place {
        compose: None,
        working: folder.clone(),
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let progress = Progress::default();
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let checked = runtime.block_on(check_request(&request, &place, &bench, &progress));
    let checked = serde_json::to_value(checked.expect("a check")).expect("JSON");
    let read = |folder: &Path| std::fs::read_to_string(folder.join("interface.json"));
    let written = read(&folder).expect("the interface.json of the check");
    if std::env::var_os("FX_FAULTS_BLESS").is_some() {
        std::fs::write(source.join("interface.json"), &written).expect("bless");
    }
    assert_eq!(
        read(&source).unwrap_or_default(),
        written,
        "{name}: {checked:#}"
    );
    checked
}

/// Each function: its id, its grade, and the cases with a fault that alone ran some of its lines.
fn functions(checked: &Value) -> Vec<Value> {
    let functions = checked["functions"].as_array().expect("functions");
    let of = |function: &Value| {
        let with = function.get("with_faults").and_then(Value::as_array);
        let cases = with.into_iter().flatten().map(|one| one["case"].clone());
        json!([function["id"], function["grade"], cases.collect::<Vec<_>>()])
    };
    let mut out: Vec<Value> = functions.iter().map(of).collect();
    out.sort_by_key(|function| function[0].to_string());
    out
}

fn check_faults(sandbox: SandboxChoice) {
    // An entry that did not happen gives a warning.
    let notes = check_worker("notes-py", sandbox);
    assert_eq!(notes["warnings"], json!([]), "{notes:#}");
    assert_eq!(notes["errors"], json!([]), "{notes:#}");
    let expected = [
        json!(["notes-py::get", "confirmed", ["`the disk is broken`"]]),
        json!(["notes-py::put", "confirmed", ["`the disk is full`"]]),
        // No type is of a thread.
        json!(["notes-py::size", "declared", []]),
    ];
    assert_eq!(functions(&notes), expected, "{notes:#}");
}

#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_operations_fail_in_a_vm() {
    check_faults(SandboxChoice::Vm);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts jails: needs the network, and III_FX_SANDBOX_ADAPTER with iii-jail and iii-door"]
fn the_operations_fail_in_a_jail() {
    check_faults(SandboxChoice::Jail);
}
