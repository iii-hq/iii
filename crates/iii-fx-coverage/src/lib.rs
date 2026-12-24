// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Coverage of a worker per call: which lines of the worker's own source ran
//! in each call.
//!
//! The check of a worker runs it in a microVM, calls its functions one by one,
//! and after each call takes a snapshot of the coverage. The coverage tool is
//! the one of the worker's language:
//!
//! ```text
//!  language     tool           in the VM                      on the host
//!  ----------   ------------   ----------------------------   --------------------------
//!  JS / TS      V8             preload + summary (node)       read the JSON
//!  Python       coverage.py    .pth + preload + summary       read the JSON
//!  Go           go cover       extra file in the build        go tool covdata textfmt
//!  Rust         LLVM           C object linked in the build;  read the JSON
//!                              llvm-tools (install): merge
//!                              and export
//! ```
//!
//! The flow of one snapshot:
//!
//! ```text
//!  snapshot_command ──SIGUSR2──▶ each pid in <state>/coverage-pids
//!        │                         │  write the counters since the last snapshot
//!        │◀── <pid>.ack ───────────┤  (reset them only when they are on disk)
//!        │◀── <pid>.fail, or no answer in 5 s: exit 3, "iii-fx-coverage: snapshot failed: ..."
//!        ├─ V8, coverage.py: the summary JSON ──▶ <state>/coverage-out/<seq>.json
//!        │     (<seq>.json.tmp, rename, then the summary commits its state)
//!        ├─ Go, LLVM: raw files ─mv─▶ <state>/coverage-stage/<seq>
//!        │     Go: tar.gz of it ─────▶ <state>/coverage-out/<seq>.tar.gz
//!        │     LLVM: llvm-profdata merge, llvm-cov export ─▶ tar.gz of
//!        │       last.json, total.json, notes ─▶ <state>/coverage-out/<seq>.tar.gz
//!        │     (then the stage folder is marked; on a failure it waits for the next)
//!        └─ stdout: Manifest {archives: [{seq, path, size, sha256}]}, each archive there
//!
//!  host: read_manifest ─▶ read each archive with seq > taken()
//!                          (sandbox fs::read of its path, or read_commands in parts)
//!        HostCoverage::add([(archive, bytes)]) ─▶ checks size + sha256, then
//!                          V8, coverage.py, LLVM: the JSON; Go: go tool covdata
//!        confirm_command(state, taken()) ─▶ removes the archives that the host took
//! ```
//!
//! A [`Snapshot`] has the lines that ran since the last good snapshot
//! (`last`), and the total since the start, line by line (`total`).
//!
//! A [`mark_command`] between two snapshots cuts the time between them in two:
//! `last` stays whole, and [`HostCoverage::after`] has its lines that ran after
//! the mark.
//!
//! A failed snapshot loses no data: the next good one covers it. The data stays
//! in the VM when a worker cannot write it or does not answer, and an archive
//! stays there until a confirm. Each manifest lists every archive in the VM,
//! so one that the host could not read, or read cut, is in the next manifest
//! again: the host reads it then, and its next snapshot covers both calls. On
//! the host, data that the tool accepts stays pending until a good snapshot.
//! Only data that the tool rejects is left out, with a note (LLVM rejects a
//! raw profile in the VM, and its archive has the note). When the host
//! cannot read an archive (a write fails, a tool does not start or a signal
//! stops it), [`HostCoverage::taken`] stays before it: it is read again.
//!
//! In the VM, each step can stop at any point:
//!
//! - A summary of V8 or coverage.py writes its archive and its next state to
//!   temp files, renames the state to `<state file>.next`, puts the archive
//!   out (a rename), and commits the state (a rename). The next summary starts
//!   with a `.next` file that is left: when the temp file of its archive is
//!   there, the archive is not out, and both go (the same data is read
//!   again); else the archive is out, and the commit ends (the data is not
//!   given twice). A summary that cannot put out its archive fails, and
//!   removes the two. In a rollback, the temp file of the archive goes last:
//!   while the `.next` file stays, it stays too. (On success, it is renamed
//!   to the archive before the `.next` file is committed.) A lookup error
//!   other than "no such file" stops the summary and keeps the `.next` file.
//! - A Go or LLVM snapshot moves the raw files into a stage folder, then
//!   archives that folder (LLVM: the exports of its raw profiles): a file
//!   that a worker writes after the move (Go and
//!   LLVM write at exit too) stays for the next snapshot. A stage folder whose
//!   archive is out is marked, and never read again: the manifest lists the
//!   archive only when the folder is marked. The files of a stage folder
//!   without an archive (a failure, or a snapshot that stopped) go into the
//!   stage folder of the next snapshot, never back to the data folder, where
//!   they could replace a file of the worker. LLVM keeps the total of its
//!   raw profiles since the start in the state folder: a snapshot keeps its
//!   total when its archive is out, and the next one keeps the total of a
//!   snapshot that stopped between the two, before it marks its folder.
//!
//! The transfer is the caller's. The sandbox contract has two ways to read a
//! file of the VM: `sandbox::fs::read`, whose `content` channel streams the
//! whole file (its inline `body` is only for UTF-8 text under 1 MiB), and
//! `sandbox::exec`, whose stdout is cut at 1 MiB (`stdout_truncated`). With
//! exec, read an archive in parts of [`READ_CHUNK`] bytes ([`read_commands`],
//! [`decode_read`]). The summary JSON of V8 or coverage.py can pass 1 MiB too
//! (each line that did not run has its text), so it is an archive as well.
//!
//! The paths: `state` and `root` can hold spaces, quotes and `$`. The
//! commands put them in single quotes, and `NODE_OPTIONS` in double quotes
//! with escapes. They hold no newline. The `root` of a JS worker holds no
//! `\`: node puts a `/` for it in the URL of a script. The `state` of a Rust
//! worker holds no `%`: `LLVM_PROFILE_FILE` reads `%p`, `%h` and the like as
//! patterns.
//!
//! Known limits:
//!
//! - A source file that changes on disk after the worker loaded it is mapped
//!   on its text on disk, not on the text that ran: the V8 and coverage.py
//!   summaries read the file when they run.
//! - A tool that exits with an error because it cannot write its output (a
//!   full disk) is taken as a rejection where it admits data: `go tool
//!   covdata` on the host, and `llvm-profdata` on each raw profile alone in
//!   the VM. That data is left out with a note, not read again. A failure of
//!   the LLVM merge of the good raw profiles of a snapshot, of their merge
//!   with the total, or of an export fails that snapshot only: its raw
//!   profiles stay in its stage folder, and the next snapshot takes them
//!   again.
//! - The host decodes at most [`ARCHIVE_BUDGET`] bytes of an LLVM or Go
//!   archive, and reads it to its end: the gzip CRC and size must match, and
//!   no byte may follow its one gzip member (a second member too). Zeros
//!   after the end of the tar are its padding. The host unpacks only the
//!   regular files and the folders of a Go archive, each named in its
//!   folder. Another archive is left out with a note, and nothing of it
//!   stays on the host.
//! - The host keeps at most [`LINES_BUDGET`] lines of each LLVM export (a
//!   snapshot can join more exports), and of the `last` and of the total of
//!   a Go snapshot, each: it counts the lines of each span before it adds
//!   them. The lines of a file stop at its end on the host. More lines leave
//!   the data out with a note.
//! - The coverage may name a file of the worker folder (a link of the
//!   developer is followed) or of its build
//!   ([`HostCoverage::with_build_files`]). A name with a `..` part resolves
//!   on the host, links too: the real file must be in the real folder, or a
//!   file of the build. The exact absolute name of a Rust file of the build
//!   (cargo names a path dependency so) is its real path from the real
//!   folder: `../crates/x/src/lib.rs`; another absolute name is left out. Another name (also one with an empty or `.` part or
//!   a NUL) leaves the data out with a note: the LLVM archive, or the Go
//!   folders of the snapshot. The promise is per name: the host checks each
//!   name before it opens that file. Go checks each name of a snapshot
//!   first; in an LLVM export, a bad name can reject the archive after the
//!   host read the files of the names before it (to count their lines). At
//!   each snapshot, Go checks again the names of its totals that the
//!   snapshot does not name: one that fails now (a link changed) leaves the
//!   totals, with a note.
//! - The host opens only a regular file of the worker (after its links), to
//!   count or show its lines, and an LLVM file only when a segment gives it
//!   a count. Another file (a FIFO, a device), or one that the host cannot
//!   read, has no lines, and a note. A file that is not there has no lines.
//!
//! The worker's code does not change: the preloads and the build additions are
//! files of this crate (`shims/`). They started as the strings of the Python
//! prototype (`validate.py`); the summaries and the Go and C additions now
//! differ from it where it lost data or said a failed snapshot was good.

mod build;
mod calls;
mod host;
mod snapshot;
#[cfg(all(test, unix))]
mod test_tools;
mod vm;

pub mod shims;

use serde::{Deserialize, Serialize};

pub use build::{
    BuildAdditions, BuildFile, COVERAGE_CRATES, GoBuild, RustBuild, build_additions,
    without_line_directives,
};
pub use host::{ARCHIVE_BUDGET, GoTotals, HostCoverage, LINES_BUDGET, go_lines, llvm_lines};
pub use snapshot::{
    FileTotal, Lines, NotCalled, NotRun, Ran, Snapshot, is_fx_file, no_code, result, skip_line,
    source_lines, without_fx,
};
pub use vm::{
    Archive, FAILED, Manifest, READ_CHUNK, confirm_command, decode_read, install_command,
    mark_command, prepare_command, read_command, read_commands, read_manifest, snapshot_command,
    snapshot_failure, start_env, vm_files,
};

/// The folder of the worker pids, under the state folder. Each worker process
/// writes its pid there, and an `<pid>.ack` after each snapshot.
pub const PIDS: &str = "coverage-pids";
/// The folder of the raw coverage data, under the state folder.
pub const DATA: &str = "coverage";
/// The V8 totals since the start, under the state folder.
pub const V8_STATE: &str = "coverage-state.json";
/// The folder of the archives, under the state folder: `<seq>.json` or
/// `<seq>.tar.gz`, and `seq`, the number of the last one.
pub const OUT: &str = "coverage-out";
/// The stage folders of the Go and LLVM raw data, under the state folder: a
/// snapshot moves the raw files into `<seq>`, then archives that folder.
pub const STAGE: &str = "coverage-stage";

/// The coverage tool of a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Tool {
    /// JavaScript and TypeScript: the V8 coverage of Node.
    #[serde(rename = "v8")]
    V8,
    /// Python: coverage.py.
    #[serde(rename = "coverage.py")]
    CoveragePy,
    /// Go: `go build -cover -covermode=atomic`.
    #[serde(rename = "go cover")]
    GoCover,
    /// Rust: `-C instrument-coverage`.
    #[serde(rename = "llvm")]
    Llvm,
}

impl Tool {
    /// The tool of a language of a worker manifest, or `None` when there is none.
    pub fn for_language(language: &str) -> Option<Tool> {
        match language {
            "javascript" | "typescript" => Some(Tool::V8),
            "python" => Some(Tool::CoveragePy),
            "go" => Some(Tool::GoCover),
            "rust" => Some(Tool::Llvm),
            _ => None,
        }
    }

    /// The name of the tool, as validate.py writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Tool::V8 => "v8",
            Tool::CoveragePy => "coverage.py",
            Tool::GoCover => "go cover",
            Tool::Llvm => "llvm",
        }
    }

    /// The tool of Go reads the raw data on the host. The others read it in
    /// the VM: the host gets JSON.
    pub fn on_host(self) -> bool {
        self == Tool::GoCover
    }
}

impl std::fmt::Display for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_language_is_the_table_of_validate_py() {
        assert_eq!(Tool::for_language("javascript"), Some(Tool::V8));
        assert_eq!(Tool::for_language("typescript"), Some(Tool::V8));
        assert_eq!(Tool::for_language("python"), Some(Tool::CoveragePy));
        assert_eq!(Tool::for_language("go"), Some(Tool::GoCover));
        assert_eq!(Tool::for_language("rust"), Some(Tool::Llvm));
        assert_eq!(Tool::for_language("ruby"), None);
        assert_eq!(Tool::for_language("Rust"), None);
        assert_eq!(Tool::for_language(""), None);
    }

    #[test]
    fn serde_names_are_the_names_of_validate_py() {
        for (tool, name) in [
            (Tool::V8, "v8"),
            (Tool::CoveragePy, "coverage.py"),
            (Tool::GoCover, "go cover"),
            (Tool::Llvm, "llvm"),
        ] {
            assert_eq!(serde_json::to_string(&tool).unwrap(), format!("\"{name}\""));
            assert_eq!(
                serde_json::from_str::<Tool>(&format!("\"{name}\"")).unwrap(),
                tool
            );
            assert_eq!(tool.to_string(), name);
        }
        assert!(Tool::GoCover.on_host());
        assert!(!Tool::V8.on_host() && !Tool::CoveragePy.on_host() && !Tool::Llvm.on_host());
    }
}
