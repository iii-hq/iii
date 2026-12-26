// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files that this crate adds to a worker's run or build. Biome does not
//! format them. The preloads, the `.pth` file and the Rust wrapper are byte for
//! byte the strings of validate.py; the two summaries, the Go file and the C
//! file differ (see `tests/equality.rs`).

/// Node loads it before the worker (`NODE_OPTIONS=--require`). On SIGUSR2 it
/// writes the V8 coverage since the last SIGUSR2, and an ack.
pub const COVERAGE_PRELOAD: &str = include_str!("../shims/coverage-preload.cjs");

/// Turns the V8 coverage files into lines of the worker's own source (not
/// `node_modules`), and prints a [`crate::Snapshot`] as JSON. It commits its
/// state before it removes the files, and a file read twice changes nothing.
pub const COVERAGE_SUMMARY: &str = include_str!("../shims/coverage-summary.cjs");

/// A `.pth` file runs it before the worker. It starts coverage.py, and on
/// SIGUSR2 it saves the data and switches to the next context.
pub const PY_COVERAGE_PRELOAD: &str = include_str!("../shims/coverage_preload.py");

/// The `.pth` file: it runs the preload when `III_FX_COVERAGE` names it.
pub const PY_COVERAGE_PTH: &str = include_str!("../shims/iii_fx_coverage.pth");

/// Turns the data of coverage.py into the same JSON as [`COVERAGE_SUMMARY`].
/// `last` has each context that no summary printed yet.
pub const PY_COVERAGE_SUMMARY: &str = include_str!("../shims/coverage_summary.py");

/// Added to the package main of a Go build with `-cover -covermode=atomic`. On
/// SIGUSR2 it writes the counters since the last SIGUSR2 to `GOCOVERDIR`, then
/// clears them and writes the ack; when the write fails, it keeps them and
/// writes `<pid>.fail`.
pub const GO_COVERAGE_FILE: &str = include_str!("../shims/zz_iii_fx_coverage.go");

/// Linked into a Rust build with `-C instrument-coverage`. On SIGUSR2 it writes
/// the LLVM counters since the last SIGUSR2 to `LLVM_PROFILE_FILE`, then resets
/// them and writes the ack; when the write fails, it keeps them and writes
/// `<pid>.fail`.
pub const RUST_COVERAGE_C: &str = include_str!("../shims/coverage.c");

/// The `RUSTC_WORKSPACE_WRAPPER` of a Rust build: it adds
/// `-C instrument-coverage` to the crates of the worker's workspace only.
pub const RUSTC_COVERAGE_WRAPPER: &str = include_str!("../shims/rustc-coverage.sh");

/// The `RUSTC_WRAPPER` of a Rust build: it adds `-C instrument-coverage` to a
/// crate whose real manifest folder is a line of `III_FX_COVERAGE_CRATES` (a path
/// dependency out of the workspace), and to no other. It builds async-trait 0.1.89 to
/// 0.1.92 from a copy with one other span; for another source with the same fault it
/// prints [`NO_COUNTS`].
pub const RUSTC_COVERAGE_PATHS_WRAPPER: &str = include_str!("../shims/rustc-coverage-paths.sh");

/// The line of a build with an async-trait that it does not know, before the version: rustc
/// counts no line of the methods of `#[async_trait]`.
pub const NO_COUNTS: &str = "rustc-coverage-paths: no counts from async-trait ";
