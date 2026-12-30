// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the tests of `fx::check` on the stack of this build share.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use iii_compose::fx::error::FxError;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::report::Progress;
use iii_compose::fx::stack::{ADAPTER_ENV, Sandbox};
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use serde_json::Value;

/// Moves the HOME of this process to `<test>-home` of the target folder, so the `iii ps` markers of
/// the engine and of the clients stay out of the user's `~/.iii`. Gives the HOME of the user. Only
/// one test of a binary runs at a time, and the first call is before any thread of its own.
pub fn private_home(test: &str) -> Option<PathBuf> {
    static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    USER_HOME
        .get_or_init(|| {
            let user = std::env::var_os("HOME").map(PathBuf::from);
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{test}-home"));
            std::fs::create_dir_all(&home).expect("a private HOME");
            // SAFETY: no thread of this binary runs a test now (see above).
            unsafe { std::env::set_var("HOME", &home) };
            user
        })
        .clone()
}

/// The HOME of the adapter, with its images: `III_FX_E2E_HOME`, or the one of the `user`.
pub fn adapter_home(user: Option<PathBuf>) -> Option<PathBuf> {
    let own = std::env::var_os("III_FX_E2E_HOME").map(PathBuf::from);
    own.or(user)
}

/// The adapter that `III_FX_SANDBOX_ADAPTER` names.
pub fn adapter(user: Option<PathBuf>) -> Sandbox {
    let binary = std::env::var_os(ADAPTER_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {ADAPTER_ENV} to a sandbox-libkrun with network.policy"));
    let mut sandbox = Sandbox::new(binary);
    sandbox.home = adapter_home(user);
    sandbox
}

/// `fx::check` of the worker in `folder`, with no Compose file.
pub fn check(
    folder: PathBuf,
    request: CheckRequest,
    user: Option<PathBuf>,
) -> Result<Value, FxError> {
    let request = CheckRequest {
        path: ".".into(),
        ..request
    };
    let place = Place {
        compose: None,
        working: folder,
    };
    check_in(&place, &request, user)
}

/// `fx::check` of `request` in `place`.
pub fn check_in(
    place: &Place,
    request: &CheckRequest,
    user: Option<PathBuf>,
) -> Result<Value, FxError> {
    if let Some(home) = adapter_home(user) {
        // SAFETY: no thread of this binary runs a test now (one test at a time).
        unsafe { std::env::set_var(SANDBOX_HOME_ENV, home) };
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let began = Instant::now();
    let progress = Progress::default();
    let checked = runtime.block_on(check_request(request, place, &bench, &progress));
    eprintln!("the check took {} ms", began.elapsed().as_millis());
    checked.map(|checked| serde_json::to_value(&checked).expect("JSON"))
}

/// Copies the folder of a worker: the check writes `interface.json` in it.
pub fn copy(from: &Path, to: &Path) {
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
