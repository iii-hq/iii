// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `"loopback": true` of a run of `cases.json` on the stack of this build: the worker
//! `crates/iii-compose/tests/fx/loopback-e2e/lo` in its VM. Ignored: it boots microVMs.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//!
//! `cargo test -p iii --test fx_check_loopback -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

mod common;

use std::path::Path;

use iii_compose::fx::CheckRequest;
use iii_compose::fx::boundary::SandboxChoice;
use iii_compose::fx::error::FxError;
use serde_json::Value;

/// A check of a copy of the worker: with `cases.json`, or with a file of `cases/`.
fn check(cases: &str, sandbox: SandboxChoice) -> Result<Value, FxError> {
    let root = tempfile::tempdir().expect("a temp root");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/iii-compose/tests/fx/loopback-e2e/lo");
    let folder = root.path().join("lo");
    common::fx_check::copy(&source, &folder);
    std::fs::copy(source.join(cases), folder.join("cases.json")).expect("a copy");
    let request = CheckRequest {
        sandbox,
        ..CheckRequest::default()
    };
    let user = common::fx_check::private_home("fx-check-loopback");
    common::fx_check::check(folder, request, user)
}

fn grade(checked: &Value, name: &str) -> String {
    let functions = checked["functions"].as_array().expect("functions");
    let id = format!("lo::{name}");
    let function = functions
        .iter()
        .find(|function| function["id"] == id.as_str());
    let grade = function.unwrap_or_else(|| panic!("no {id}: {checked:#}"))["grade"].as_str();
    grade.expect("a grade").to_string()
}

/// The ERRORs with `text`.
fn errors(checked: &Value, text: &str) -> usize {
    let errors = checked["errors"].as_array().expect("errors");
    let has = |error: &&Value| error.as_str().is_some_and(|error| error.contains(text));
    errors.iter().filter(has).count()
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn only_a_connection_that_nobody_takes_is_an_effect() {
    let checked = check("cases.json", SandboxChoice::Vm).expect("a check");
    for name in ["own", "own-datagram", "socket-of-the-check", "namespace"] {
        assert_eq!(grade(&checked, name), "confirmed", "{name}: {checked:#}");
    }
    // Its connection has a type, so it is no ERROR. Its only case gets no answer: not `confirmed`.
    assert_eq!(grade(&checked, "typed"), "declared", "{checked:#}");
    assert_eq!(errors(&checked, "lo::typed"), 0, "{checked:#}");
    for name in ["moment", "nobody", "namespace-before", "quick", "send-to"] {
        assert_eq!(grade(&checked, name), "unknown", "{name}: {checked:#}");
    }
    let places = [
        "127.0.0.1:7001",
        "::1:7002",
        "127.0.0.1:7003",
        "127.0.0.1:7004",
        ":7005",
        ":7006",
        "127.0.0.1:7007",
        "127.0.0.1:53",
        "::1:53",
        // Of `late`, in the case of `measure`.
        "127.0.0.1:6380",
    ];
    for place in places {
        assert!(errors(&checked, place) > 0, "{place}: {checked:#}");
    }
    assert_ne!(grade(&checked, "measure"), "confirmed", "{checked:#}");
}

/// With no key it is as before: each connection to a loopback address leaves the VM.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn with_no_key_a_connection_to_itself_is_an_effect() {
    let checked = check("cases/down.json", SandboxChoice::Vm).expect("a check");
    assert_eq!(grade(&checked, "measure"), "confirmed", "{checked:#}");
    assert_ne!(grade(&checked, "own-datagram"), "confirmed", "{checked:#}");
}

/// Before anything is built.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a Linux host with a jail, and III_FX_SANDBOX_ADAPTER"]
fn a_jail_is_an_error() {
    let error = check("cases.json", SandboxChoice::Jail).expect_err("no jail");
    assert_eq!(error.code(), "FX_NO_SANDBOX");
    let error = error.to_string();
    assert!(
        error.contains("`loopback` in cases.json needs a VM"),
        "{error}"
    );
}
