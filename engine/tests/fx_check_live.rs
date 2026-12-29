// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! One live `fx::check` of a worker of the demo project, each worker of its
//! run in a VM, on an engine of this build. Ignored: it needs KVM (or HVF),
//! a `sandbox-libkrun` with `network.policy` (`III_FX_SANDBOX_ADAPTER`), the
//! network, and `go`. The Rust workers build in the builder VM; a Rust worker
//! under test reads its coverage in its own VM.
//!
//! - `III_FX_LIVE_PROJECT`: a copy of the demo project. The check writes in it.
//!   The builds are locked: give `notes` a `Cargo.lock`
//!   (`cargo generate-lockfile`); `stock` needs Go 1.26 or `GOTOOLCHAIN=auto`.
//!   `orders` needs `vendor/iii-sdk.tgz`, which is not in git: `pnpm pack` in
//!   `sdk/packages/node/iii`, after the build of the SDK, makes it.
//!   A `package://` worker needs an iii SDK of 0.24.6 or later, which sends the
//!   token: `state` 0.22.20.
//! - `III_FX_LIVE_WORKER`: the worker, default `audit`.
//! - `III_FX_LIVE_INTERFACE`: the `interface.json` it must write.
//! - `III_FX_SANDBOX_HOME`: the HOME of the adapter, with its images.
//!
//! Run it with HOME set to a scratch folder: the packages of the project
//! go to its `.iii`.
//! `cargo test -p iii --test fx_check_live -- --ignored --nocapture`
#![cfg(unix)]

use std::path::PathBuf;
use std::time::Instant;

use iii_compose::fx::live::Settings;
use iii_compose::fx::report::Progress;
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs KVM or HVF, a sandbox adapter, the network and the build tools"]
async fn a_live_check_writes_the_interface_of_the_demo() {
    // As `iii` does at its start: the registry resolves packages for it.
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let project = PathBuf::from(var("III_FX_LIVE_PROJECT"));
    let worker = std::env::var("III_FX_LIVE_WORKER").unwrap_or_else(|_| "audit".into());
    let wanted = std::fs::read_to_string(var("III_FX_LIVE_INTERFACE")).expect("the interface");
    let place = Place {
        compose: Some(project.join("worker-compose.yaml")),
        working: project.clone(),
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let request = CheckRequest {
        path: format!("./{worker}"),
        ..CheckRequest::default()
    };

    let began = Instant::now();
    let result = check_request(&request, &place, &bench, &Progress::default()).await;
    eprintln!(
        "the check of `{worker}` took {} s",
        began.elapsed().as_secs()
    );
    let result = result.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "changed": result.changed,
            "functions": result.functions,
            "coverage": result.coverage,
            "warnings": result.warnings,
        }))
        .unwrap_or_default()
    );
    let written =
        std::fs::read_to_string(project.join(&worker).join("interface.json")).expect("written");
    assert_eq!(written, wanted, "the interface.json of `{worker}`");
}
