// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The same snapshots as validate.py, from the same raw data, with no tool.
//!
//! The fixtures come from a run of the four workers of `tests/fixtures/<tool>/worker`
//! (see `tests/live.rs`): three snapshots each, at the start and after the calls
//! `a` and `b`. validate.py's own code made the expected snapshots from the raw
//! data of that run:
//!
//! - `s<n>.out`: what the summary of V8 or coverage.py printed in the snapshot;
//! - `s<n>.profile.txt`: the `go tool covdata textfmt` text of a Go snapshot;
//! - `s<n>.last.json`, `s<n>.total.json`: the `llvm-cov export` of the raw data of
//!   the snapshot, and of all the raw data since the start, with only the files
//!   of the worker, its folder renamed `/worker`;
//! - `s<n>.raw.json`: the snapshot of `HostCoverage` (Go, LLVM);
//! - `s<n>.json`: the snapshot with no fx files, as `Vm.coverage()` gives it;
//! - `vm-side.json`: the files, commands and env of validate.py's `Vm`, per tool.
//!
//! The JSON is compact, with the files sorted, as the crate writes it.

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_coverage::{
    GoTotals, Lines, Snapshot, Tool, go_lines, install_command, llvm_lines, prepare_command,
    read_vm_snapshot, result, snapshot_command, source_lines, start_env, vm_files, without_fx,
};
use serde_json::Value;

const SNAPSHOTS: usize = 3;

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

fn read(path: &str) -> String {
    let file = fixture(path);
    fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
}

/// The lines of a file of a fixture worker, as `HostCoverage.source` reads them.
fn source_of(worker: &str) -> impl Fn(&str) -> Vec<String> {
    let folder = fixture(worker);
    move |file| {
        fs::read_to_string(folder.join(file))
            .map(|text| source_lines(&text))
            .unwrap_or_default()
    }
}

/// The snapshot equals the expected one, as a value and as text.
fn assert_same(snapshot: &Option<Snapshot>, expected_file: &str) {
    let expected = read(expected_file);
    let expected = expected.trim_end();
    assert_eq!(
        snapshot,
        &serde_json::from_str::<Option<Snapshot>>(expected).unwrap(),
        "{expected_file}: value"
    );
    assert_eq!(
        serde_json::to_string(snapshot).unwrap(),
        expected,
        "{expected_file}: text"
    );
}

fn vm_snapshots(tool: &str) {
    for n in 1..=SNAPSHOTS {
        let output = read(&format!("{tool}/s{n}.out"));
        assert_same(
            &without_fx(read_vm_snapshot(&output)),
            &format!("{tool}/s{n}.json"),
        );
    }
}

#[test]
fn v8_snapshots_are_the_ones_of_validate_py() {
    vm_snapshots("v8");
}

#[test]
fn coverage_py_snapshots_are_the_ones_of_validate_py() {
    vm_snapshots("coverage-py");
}

#[test]
fn go_snapshots_are_the_ones_of_validate_py() {
    let go_mod = read("go/worker/go.mod");
    assert!(go_mod.starts_with("module example.com/fxgo\n"));
    let mut totals = GoTotals::new();
    for n in 1..=SNAPSHOTS {
        let profile = read(&format!("go/s{n}.profile.txt"));
        let (last, total) = go_lines(&profile, "example.com/fxgo", &mut totals);
        let snapshot = Some(result(&last, &total, source_of("go/worker")));
        assert_same(&snapshot, &format!("go/s{n}.raw.json"));
        assert_same(&without_fx(snapshot), &format!("go/s{n}.json"));
    }
}

#[test]
fn llvm_snapshots_are_the_ones_of_validate_py() {
    for n in 1..=SNAPSHOTS {
        let lines = |part: &str| -> Lines {
            llvm_lines(
                &read(&format!("llvm/s{n}.{part}.json")),
                Path::new("/worker"),
            )
        };
        let snapshot = Some(result(
            &lines("last"),
            &lines("total"),
            source_of("llvm/worker"),
        ));
        assert_same(&snapshot, &format!("llvm/s{n}.raw.json"));
        assert_same(&without_fx(snapshot), &format!("llvm/s{n}.json"));
    }
}

#[test]
fn the_vm_side_is_the_one_of_validate_py() {
    let side: Value = serde_json::from_str(&read("vm-side.json")).unwrap();
    let (state, root) = ("/run/.iii-fx", "/work");
    for tool in [Tool::V8, Tool::CoveragePy, Tool::GoCover, Tool::Llvm] {
        let expected = &side[tool.as_str()];
        let files: Vec<&str> = vm_files(tool).iter().map(|(name, _)| *name).collect();
        let env: Vec<[String; 2]> = start_env(tool, state, root)
            .into_iter()
            .map(|(key, value)| [key, value])
            .collect();
        assert_eq!(
            serde_json::to_value(files).unwrap(),
            expected["files"],
            "{tool}"
        );
        assert_eq!(prepare_command(state), expected["prepare"], "{tool}");
        assert_eq!(
            serde_json::to_value(install_command(tool)).unwrap(),
            expected["install"],
            "{tool}"
        );
        assert_eq!(
            serde_json::to_value(env).unwrap(),
            expected["env"],
            "{tool}"
        );
        assert_eq!(
            snapshot_command(tool, state, root),
            expected["snapshot"],
            "{tool}"
        );
    }
}
