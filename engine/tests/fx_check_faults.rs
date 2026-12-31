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

mod common;

use std::path::Path;

use iii_compose::fx::CheckRequest;
use iii_compose::fx::boundary::SandboxChoice;
use serde_json::{Value, json};

/// The check of a copy of the worker. Its `interface.json` is the one in the tree.
fn check_worker(name: &str, sandbox: SandboxChoice) -> Value {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/iii-compose/tests/fx/faults-e2e")
        .join(name);
    let root = tempfile::tempdir().expect("a temp root");
    let folder = root.path().join(name);
    common::fx_check::copy(&source, &folder);
    let request = CheckRequest {
        sandbox,
        full: true,
        ..CheckRequest::default()
    };
    let user = common::fx_check::private_home("fx-check-faults");
    let checked = common::fx_check::check(folder.clone(), request, user).expect("a check");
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
