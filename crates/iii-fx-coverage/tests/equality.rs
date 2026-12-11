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
//! - `s<n>.out`: what the summary of V8 or coverage.py printed in the snapshot
//!   (the bytes of its archive, in the flow of the crate);
//! - `s<n>.profile.txt`: the `go tool covdata textfmt` text of a Go snapshot;
//! - `s<n>.last.json`, `s<n>.total.json`: the `llvm-cov export` of the raw data of
//!   the snapshot, and of all the raw data since the start, with only the files
//!   of the worker, its folder renamed `/worker`;
//! - `s<n>.raw.json`: the snapshot of `HostCoverage` (Go, LLVM);
//! - `s<n>.json`: the snapshot with no fx files, as `Vm.coverage()` gives it;
//! - `vm-side.json`: the files, commands and env of validate.py's `Vm`, per tool,
//!   and the sha256 of its shim strings.
//!
//! The JSON is compact, with the files sorted, as the crate writes it.

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_coverage::{
    Archive, GoTotals, HostCoverage, Lines, Snapshot, Tool, go_lines, install_command, llvm_lines,
    prepare_command, result, shims, snapshot_command, source_lines, start_env, vm_files,
    without_fx,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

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

/// Each summary output is the archive of its snapshot, read by `HostCoverage`.
fn vm_snapshots(tool: Tool, name: &str) {
    let work = tempfile::tempdir().unwrap();
    let mut host =
        HostCoverage::new(tool, &fixture(name), None, &work.path().join("host"), None).unwrap();
    for n in 1..=SNAPSHOTS {
        let bytes = read(&format!("{name}/s{n}.out")).into_bytes();
        let archive = Archive {
            seq: n as u64,
            path: format!("/run/.iii-fx/coverage-out/{n}.json"),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        };
        let snapshot = host.add(&[(archive, bytes)]);
        assert!(snapshot.is_some(), "{:?}", host.note());
        assert_same(&without_fx(snapshot), &format!("{name}/s{n}.json"));
    }
}

#[test]
fn v8_snapshots_are_the_ones_of_validate_py() {
    vm_snapshots(Tool::V8, "v8");
}

#[test]
fn coverage_py_snapshots_are_the_ones_of_validate_py() {
    vm_snapshots(Tool::CoveragePy, "coverage-py");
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
            .unwrap()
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

/// The parts of the VM side that the fixes of the crate did not change are the
/// ones of validate.py: the files, the folders, the env, the `.pth` step of
/// the install, the 5 s wait for each process, and the summary commands of V8
/// and coverage.py. What changed: the install fails when pip fails; the
/// snapshot fails on `<pid>.fail`, on no answer, or on a pending signal; the
/// output goes into an archive that stays in the VM until a confirm, with a
/// manifest on stdout; and the raw files go into the archive by a move.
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
        // The same folders and env; each path of the command in single
        // quotes, and the path of NODE_OPTIONS in double quotes.
        let theirs = expected["prepare"].as_str().unwrap();
        let folders: Vec<String> = theirs
            .strip_prefix("mkdir -p ")
            .unwrap()
            .split(' ')
            .map(|folder| format!("'{folder}'"))
            .collect();
        assert_eq!(
            prepare_command(state),
            format!("mkdir -p {}", folders.join(" ")),
            "{tool}"
        );
        let mut theirs = expected["env"].clone();
        for pair in theirs.as_array_mut().unwrap() {
            if pair[0] == "NODE_OPTIONS" {
                let value = pair[1].as_str().unwrap();
                let path = value.strip_prefix("--require ").unwrap();
                pair[1] = format!("--require \"{path}\"").into();
            }
        }
        assert_eq!(serde_json::to_value(env).unwrap(), theirs, "{tool}");
        match (install_command(tool), expected["install"].as_str()) {
            (None, None) => {}
            (Some(mine), Some(theirs)) => {
                // validate.py: `pip ... | tail -2 && site=... && printf ... > .pth`.
                let (pip, pth) = theirs.split_once(" && ").unwrap();
                assert!(pip.starts_with("pip install -q coverage "), "{theirs}");
                assert!(mine.contains("pip install -q coverage "), "{mine}");
                assert!(
                    mine.ends_with(&format!("[ $status -eq 0 ] && {pth}")),
                    "{mine}"
                );
            }
            other => panic!("{tool}: {other:?}"),
        }
        let mine = snapshot_command(tool, state, root);
        let theirs = expected["snapshot"].as_str().unwrap();
        for part in [
            "kill -0 $p 2>/dev/null || continue",
            "kill -USR2 $p",
            "[ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done",
        ] {
            assert!(
                theirs.contains(part) && mine.contains(part),
                "{tool}: {part}"
            );
        }
        let their_last = theirs.lines().last().unwrap();
        if tool.on_host() {
            assert!(
                their_last.ends_with(" && rm -f covcounters.* *.profraw"),
                "{their_last}"
            );
            // The same raw files, moved into the archive.
            assert!(
                mine.contains(r#"for f in "$1"/covcounters.* "$1"/*.profraw; do"#),
                "{mine}"
            );
        } else {
            // The summary command, each path in single quotes, with the
            // path of its archive.
            let mut words = their_last.split(' ');
            let program = words.next().unwrap();
            let quoted: Vec<String> = words.map(|w| format!("'{w}'")).collect();
            assert!(
                mine.contains(&format!(
                    "{program} {} \"$out/$seq.json\"",
                    quoted.join(" ")
                )),
                "{tool}: the summary command"
            );
        }
    }
}

/// The shims that the crate did not change are byte for byte the strings of
/// validate.py. The two summaries, the Go file and the C file differ on
/// purpose: a failed write keeps the counters and writes `<pid>.fail`, the C
/// thread reads again after EINTR, the V8 summary commits its state before it
/// removes a report, and the coverage.py summary prints each context that no
/// summary printed yet. The V8 summary also has the comment rule of
/// snapshot.rs: stars start a comment line only before white space, `/` or the end.
#[test]
fn the_shims_that_did_not_change_are_the_ones_of_validate_py() {
    let side: Value = serde_json::from_str(&read("vm-side.json")).unwrap();
    let hash = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
    let same = [
        ("coverage-preload.cjs", shims::COVERAGE_PRELOAD),
        ("coverage_preload.py", shims::PY_COVERAGE_PRELOAD),
        ("iii_fx_coverage.pth", shims::PY_COVERAGE_PTH),
        ("rustc-coverage.sh", shims::RUSTC_COVERAGE_WRAPPER),
    ];
    let changed = [
        ("coverage-summary.cjs", shims::COVERAGE_SUMMARY),
        ("coverage_summary.py", shims::PY_COVERAGE_SUMMARY),
        ("zz_iii_fx_coverage.go", shims::GO_COVERAGE_FILE),
        ("coverage.c", shims::RUST_COVERAGE_C),
    ];
    assert_eq!(
        side["shims"].as_object().unwrap().len(),
        same.len() + changed.len()
    );
    for (name, text) in same {
        assert_eq!(hash(text), side["shims"][name], "{name}");
    }
    for (name, text) in changed {
        assert_ne!(
            hash(text),
            side["shims"][name],
            "{name} is again the one of validate.py"
        );
    }
}
