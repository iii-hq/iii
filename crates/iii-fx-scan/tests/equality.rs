// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The scan of each demo worker equals the scan of the reference scanner
//! (scan.py of the effects study). `tests/fixtures/expected/<name>.json` is
//! its output for `tests/fixtures/workers/<name>`, with one change: in
//! `orders.json` and `orders-bindings.json`, `orders::cache-health` does not
//! reach the local `connect` (lines 29 to 37) through `net.connect(...)`, a
//! member call (see `tests/reach.rs`).

use std::path::{Path, PathBuf};

use iii_fx_scan::{Bindings, Scan, scan};
use serde_json::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The bindings of a JSON file `[[["notes", "save"], "notes::save"], ...]`.
fn read_bindings(file: &Path) -> Bindings {
    let pairs: Vec<(Vec<String>, String)> =
        serde_json::from_str(&std::fs::read_to_string(file).expect("the bindings file"))
            .expect("the bindings");
    pairs.into_iter().collect()
}

/// The scan of `folder` as JSON equals the JSON of `expected`, value for value and byte for byte. The
/// reference scanner has only the fields that are not cleared here.
fn assert_equal(folder: &Path, bindings: Option<&Bindings>, expected: &Path) {
    let mut found = scan(folder, bindings).expect("the scan");
    found.entries.clear();
    found.called.clear();
    found.echoes.clear();
    found.bodies.clear();
    found.risks.clear();
    found.parts.clear();
    found.hooks.clear();
    found.values.clear();
    found.flows.clear();
    found.implicit.clear();
    found.outside.clear();
    found.unread_sources.clear();
    let wanted_text = std::fs::read_to_string(expected).expect("the expected file");
    let wanted: Value = serde_json::from_str(&wanted_text).expect("the expected JSON");
    let value = serde_json::to_value(&found).expect("the scan as JSON");
    assert_eq!(
        value,
        wanted,
        "{} differs from {}",
        folder.display(),
        expected.display()
    );
    let text = serde_json::to_string_pretty(&found).expect("the scan as JSON") + "\n";
    assert_eq!(
        text,
        wanted_text,
        "the JSON text of {} differs",
        folder.display()
    );
    let read: Scan = serde_json::from_str(&wanted_text).expect("the expected JSON as a scan");
    assert_eq!(
        read,
        found,
        "{} does not read back as the scan",
        expected.display()
    );
}

fn assert_worker(name: &str) {
    let root = fixtures();
    assert_equal(
        &root.join("workers").join(name),
        None,
        &root.join("expected").join(format!("{name}.json")),
    );
}

#[test]
fn audit_python() {
    assert_worker("audit");
}

#[test]
fn notes_rust() {
    assert_worker("notes");
}

#[test]
fn orders_typescript() {
    assert_worker("orders");
}

#[test]
fn stock_go() {
    assert_worker("stock");
}

#[test]
fn orders_with_bindings() {
    let root = fixtures();
    let bindings = read_bindings(&root.join("orders-bindings.json"));
    assert_equal(
        &root.join("workers/orders"),
        Some(&bindings),
        &root.join("expected/orders-bindings.json"),
    );
}

/// A folder outside the repository, against the output of the reference scanner:
///
/// ```text
/// FX_SCAN_FOLDER=../workers/state FX_SCAN_EXPECTED=state.json \
///   cargo test -p iii-fx-scan --test equality -- --ignored
/// ```
///
/// `FX_SCAN_BINDINGS` is an optional bindings file, in the form of
/// `tests/fixtures/orders-bindings.json`.
#[test]
#[ignore = "needs FX_SCAN_FOLDER and FX_SCAN_EXPECTED"]
fn folder_from_env() {
    let folder = PathBuf::from(std::env::var("FX_SCAN_FOLDER").expect("FX_SCAN_FOLDER"));
    let expected = PathBuf::from(std::env::var("FX_SCAN_EXPECTED").expect("FX_SCAN_EXPECTED"));
    let bindings = std::env::var("FX_SCAN_BINDINGS")
        .ok()
        .map(|file| read_bindings(Path::new(&file)));
    assert_equal(&folder, bindings.as_ref(), &expected);
}
