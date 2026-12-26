// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check` of workers in the forms of the docs: `iii.Fn(value)` in Go, whose SDK reads the name
//! of the worker from its `iii.worker.yaml`, and a Python worker that has a venv on the host.
//! Ignored: it starts sandboxes.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`; for a jail, with `iii-jail`
//!   and `iii-door`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//! - `go` in `PATH`, and the network.
//!
//! `cargo test -p iii --test fx_check_go_python -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use iii_compose::fx::boundary::SandboxChoice;
use iii_compose::fx::error::FxError;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::report::Progress;
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use serde_json::{Value, json};

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

/// The check of `worker` in the project `root`.
fn check(root: &Path, worker: &str, sandbox: SandboxChoice) -> Result<Value, FxError> {
    // The HOME of this process moves: only the first check has the one of the user.
    static USER_HOME: OnceLock<Option<OsString>> = OnceLock::new();
    let user = USER_HOME.get_or_init(|| std::env::var_os("HOME")).clone();
    // SAFETY: no thread of this binary runs a test now (one test at a time).
    unsafe {
        let images = std::env::var_os("III_FX_E2E_HOME").or(user);
        std::env::set_var(SANDBOX_HOME_ENV, images.expect("a HOME"));
        std::env::set_var("HOME", root.join("home"));
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let place = Place {
        compose: Some(root.join("worker-compose.yaml")),
        working: root.to_path_buf(),
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let request = CheckRequest {
        path: format!("workers/{worker}"),
        sandbox,
        ..CheckRequest::default()
    };
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let progress = Progress::default();
    let checked = runtime.block_on(check_request(&request, &place, &bench, &progress))?;
    Ok(serde_json::to_value(&checked).expect("JSON"))
}

/// The Go worker `name` in `folder`, with one function, `<name>::value`. `go mod tidy` makes its
/// `go.sum`.
fn go_worker(folder: &Path, name: &str) {
    write(
        folder,
        "go.mod",
        &format!(
            "module {name}\n\ngo 1.26.0\n\n\
             require github.com/iii-hq/iii/sdk/packages/go/iii v0.28.1-alpha.4\n"
        ),
    );
    write(
        folder,
        "main.go",
        r#"package main

import (
	"context"
	"os"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

type Input struct {
	Qty float64 `json:"qty"`
}

func value(ctx context.Context, input Input) (map[string]float64, error) {
	return map[string]float64{"value": input.Qty * 2}, nil
}

var _ = iii.Fn(value)

func main() {
	client := iii.RegisterWorker(os.Getenv("III_URL"))
	defer client.Close()
	select {}
}
"#,
    );
    go(folder, &["mod", "tidy"]);
}

fn go(folder: &Path, args: &[&str]) {
    let mut go = Command::new("go");
    go.args(args).current_dir(folder);
    go.env("CGO_ENABLED", "0").env("GOOS", "linux");
    let done = go.output().expect("go in PATH");
    assert!(done.status.success(), "go {args:?}: {done:?}");
}

/// Each worker takes its name from its `iii.worker.yaml`: the Go worker under test, a Go program
/// with no source beside it, and a JavaScript worker.
fn check_names(sandbox: SandboxChoice) {
    let dir = tempfile::tempdir().expect("a temp root");
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    write(
        &root,
        "worker-compose.yaml",
        "containers:\n  stock:\n    worker: path://./workers/stock\n    start_after: [price, web]\n  \
         price:\n    worker: path://./workers/price\n  web:\n    worker: path://./workers/web\n",
    );
    for name in ["stock", "price"] {
        let manifest =
            format!("iii: v1\nname: {name}\nlanguage: go\ndeploy: binary\nbin: dist/{name}\n");
        write(
            &root,
            &format!("workers/{name}/iii.worker.yaml"),
            &manifest.replace("dist/stock", "stock"),
        );
    }
    go_worker(&root.join("workers/stock"), "stock");
    let source = root.join("source/price");
    go_worker(&source, "price");
    go(
        &source,
        &["build", "-o", "../../workers/price/dist/price", "."],
    );
    write(
        &root,
        "workers/web/iii.worker.yaml",
        "iii: v1\nname: web\nlanguage: javascript\nscripts:\n  install: npm install\n  \
         start: node src/worker.js\n",
    );
    write(
        &root,
        "workers/web/package.json",
        r#"{ "private": true, "type": "module", "dependencies": { "iii-sdk": "0.28.1-alpha.4" } }"#,
    );
    write(
        &root,
        "workers/web/src/worker.js",
        "import { fn, registerWorker } from 'iii-sdk'\n\nregisterWorker(process.env.III_URL)\n\n\
         async function label() {\n  return { label: 'an item' }\n}\n\nfn(label)\n",
    );
    write(
        &root,
        "workers/stock/cases.json",
        r#"{ "cases": [{ "function": "stock::value", "payload": { "qty": 2 } }] }"#,
    );
    let checked = check(&root, "stock", sandbox).unwrap_or_else(|e| panic!("{}: {e}", e.code()));
    assert_eq!(checked["functions"][0]["id"], "stock::value");
    assert_eq!(checked["errors"], json!([]), "{checked:#}");
}

#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, go, the network, and III_FX_SANDBOX_ADAPTER"]
fn each_worker_reads_its_name_from_its_manifest_in_a_vm() {
    check_names(SandboxChoice::Vm);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts jails: needs go, the network, and III_FX_SANDBOX_ADAPTER with iii-jail and iii-door"]
fn each_worker_reads_its_name_from_its_manifest_in_a_jail() {
    check_names(SandboxChoice::Jail);
}

/// One start for a venv on the host and the `python` of the image, which the check measures. With a
/// start from a venv there is no result, and the error has the one to write.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn a_python_worker_with_a_venv_on_the_host_runs_in_the_python_of_the_image() {
    const START: &str =
        "if [ -f .venv/bin/activate ]; then . .venv/bin/activate; fi; python main.py";
    let dir = tempfile::tempdir().expect("a temp root");
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    write(
        &root,
        "worker-compose.yaml",
        "containers:\n  mailer:\n    worker: path://./workers/mailer\n",
    );
    let mailer = root.join("workers/mailer");
    write(&mailer, "requirements.txt", "iii-sdk==0.28.1a4\n");
    write(
        &mailer,
        "main.py",
        "import signal\n\nfrom iii import fn, register_worker\n\n\n@fn\ndef subject(input: dict):\n    \
         return {\"subject\": f\"Offer: {input['name']}\"}\n\n\nworker = register_worker()\nsignal.pause()\n",
    );
    // The one of the host does not go into the VM.
    write(&mailer, ".venv/bin/activate", "exit 1\n");
    write(
        &mailer,
        "cases.json",
        r#"{ "cases": [{ "function": "mailer::subject", "payload": { "name": "a" } }] }"#,
    );
    let check = |install: &str, start: &str| {
        let manifest = format!(
            "iii: v1\nname: mailer\nlanguage: python\nmanifest: requirements.txt\n\
             scripts:\n  install: {install}\n  start: {start}\n"
        );
        write(&mailer, "iii.worker.yaml", &manifest);
        check(&root, "mailer", SandboxChoice::Vm)
    };
    let checked = check("pip install -r requirements.txt", START)
        .unwrap_or_else(|e| panic!("{}: {e}", e.code()));
    assert_eq!(checked["errors"], json!([]), "{checked:#}");
    assert_eq!(checked["functions"][0]["id"], "mailer::subject");
    assert_eq!(checked["functions"][0]["grade"], "confirmed", "{checked:#}");

    let venv = "python3 -m venv .venv && .venv/bin/pip install -q -r requirements.txt";
    let lost = check(venv, ".venv/bin/python main.py").expect_err("no coverage");
    let text = lost.to_string();
    assert_eq!(lost.code(), "FX_COVERAGE_LOST", "{text}");
    assert!(text.contains(START), "{text}");
}
