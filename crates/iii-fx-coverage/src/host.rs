// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The host side of the coverage: it checks the archives that the snapshots
//! left in the VM, and reads them. V8 and coverage.py made their summary in
//! the VM; Rust gives the `llvm-cov export` of its VM; Go gives its raw data,
//! read on the host with `go tool covdata`.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use iii_fx_scan::{Own, Place, branching_macros, no_count, own_names};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::calls::{Asked, Off, Segment, add_part, place};
use crate::snapshot::{
    FileTotal, Lines, NotCalled, NotRun, Ran, Snapshot, add_lines, py_splitlines, py_strip, result,
    source_lines, that_ran,
};
use crate::{Archive, Tool};

/// The Go counters since the start: `(file, span)` to the sum of its counts.
pub type GoTotals = BTreeMap<(String, String), u64>;

/// The most bytes that the host decodes from one archive of the VM, LLVM or
/// Go: the VM is not trusted. An LLVM archive of the `state` worker decodes
/// to 860 KB (two exports of 424 KB); this is about 78 times that.
pub const ARCHIVE_BUDGET: u64 = 64 * 1024 * 1024;

/// The most lines that the host keeps from one LLVM export, or from the
/// `last` or the total of one Go snapshot, over its files: the count of a
/// span (or of a segment) adds to the sum before its lines are added. An LLVM
/// snapshot can join more exports, each with this budget. Each file stops at
/// its last line on the host first; this is a backstop. An export of the
/// `state` worker has 2392 lines.
pub const LINES_BUDGET: usize = 1_000_000;

/// What a summary of V8 says beside its snapshot: a file whose lines it does not know.
#[derive(serde::Deserialize)]
struct SummaryNotes {
    #[serde(default)]
    notes: Vec<String>,
    /// Of each file since the start.
    #[serde(default)]
    off: BTreeMap<String, Vec<Off>>,
    /// Of each file since the last summary.
    #[serde(default)]
    last_off: BTreeMap<String, Vec<Off>>,
}

/// The calls of a file by their place, and whether each one ran.
type RanCalls = BTreeMap<(u32, u32), (NotCalled, bool)>;

/// What an LLVM export says of each file, but for the counts of its lines.
#[derive(Debug, Default)]
struct Rest {
    /// Of a `last`: it has only the calls on the lines that ran.
    is_last: bool,
    not_called: NotRun,
    no_count: BTreeMap<String, BTreeSet<u32>>,
}

/// Takes the archives of the snapshots of one worker, in order, and gives one
/// [`Snapshot`] for each good snapshot (`HostCoverage` of validate.py, for
/// all four tools). It keeps the total since the start.
#[derive(Debug)]
pub struct HostCoverage {
    tool: Tool,
    folder: PathBuf,
    dir: PathBuf,
    /// The `go` program (Go).
    program: PathBuf,
    /// The module of the worker's go.mod (Go).
    module: String,
    /// The number of the last archive it took.
    taken: u64,
    /// Go: block to count, since the start.
    go_totals: GoTotals,
    /// Go: the numbers and folders of the archives since the last good snapshot. Each one
    /// passed `go tool covdata`; the `last` of the next good snapshot has all
    /// of them.
    pending: Vec<(u64, PathBuf)>,
    /// The number of the last archive that is from before the last mark of [`HostCoverage::mark`].
    marked: Option<u64>,
    /// The lines that ran after the mark, of the archives since the last good snapshot. LLVM: the
    /// VM says that there is a mark.
    since: Option<Ran>,
    after: Option<Ran>,
    /// LLVM: the exports since the last good snapshot, as one: the counts of
    /// each line of their `last`, with its calls that did not run, and the newest total.
    exports: Option<((Lines, NotRun), Lines, Rest)>,
    /// LLVM, Go: the decoded bytes of one archive, at most.
    budget: u64,
    /// LLVM: the lines of one export, at most.
    lines_budget: usize,
    /// LLVM: the files of the build out of the worker folder, which an export
    /// may name.
    outside: BTreeSet<PathBuf>,
    /// LLVM: the macros of the worker with a branch, after the first archive.
    macros: Option<BTreeSet<String>>,
    /// V8, coverage.py: the summaries since the last good snapshot, as one:
    /// each line of their `last`, and the newest total with what did not run of its lines.
    summaries: Option<(Snapshot, BTreeMap<String, Vec<Off>>)>,
    /// LLVM, V8: the calls of the files of the worker.
    asked: Asked,
    note: Option<String>,
    lost: Option<String>,
}

impl HostCoverage {
    /// For the worker in `worker_folder` (the folder of its source, as its
    /// build saw it). `dir` is a folder of the check for the raw data: it is
    /// removed and made again, as validate.py does. Only Go needs a tool on
    /// the host (`go`).
    pub fn new(tool: Tool, worker_folder: &Path, dir: &Path) -> Result<Self> {
        let (program, module) = match tool {
            Tool::GoCover => {
                let go_mod = worker_folder.join("go.mod");
                let text = fs::read_to_string(&go_mod)
                    .with_context(|| format!("cannot read {}", go_mod.display()))?;
                let module = go_module(&text)
                    .with_context(|| format!("{} has no module line", go_mod.display()))?;
                (PathBuf::from("go"), module)
            }
            Tool::Llvm | Tool::V8 | Tool::CoveragePy => (PathBuf::new(), String::new()),
        };
        Self::from_parts(tool, worker_folder, dir, program, module)
    }

    /// Rust: the files of the worker's build out of its folder (a `#[path]`
    /// module, a path dependency). Its export may name them with `..`: such a
    /// name resolves on the host to the real path of one of them, or into the
    /// real folder; else its archive is rejected. A file that is not there is
    /// left out.
    pub fn with_build_files(mut self, files: impl IntoIterator<Item = PathBuf>) -> Self {
        // Real paths: a name with `..` is resolved before it is looked up.
        let root = fs::canonicalize(&self.folder).ok();
        self.outside = files
            .into_iter()
            .filter_map(|file| fs::canonicalize(file).ok())
            .filter(|file| root.as_ref().is_none_or(|root| !file.starts_with(root)))
            .collect();
        self
    }

    fn from_parts(
        tool: Tool,
        folder: &Path,
        dir: &Path,
        program: PathBuf,
        module: String,
    ) -> Result<Self> {
        if dir.exists() {
            let _ = fs::remove_dir_all(dir);
        }
        fs::create_dir_all(dir).with_context(|| format!("cannot make {}", dir.display()))?;
        Ok(Self {
            tool,
            folder: folder.to_path_buf(),
            dir: dir.to_path_buf(),
            program,
            module,
            taken: 0,
            go_totals: GoTotals::new(),
            pending: Vec::new(),
            marked: None,
            since: None,
            after: None,
            exports: None,
            budget: ARCHIVE_BUDGET,
            lines_budget: LINES_BUDGET,
            outside: BTreeSet::new(),
            macros: None,
            summaries: None,
            asked: Asked::default(),
            note: None,
            lost: None,
        })
    }

    /// Takes the output of a good [`crate::mark_command`]: the next snapshot has
    /// [`HostCoverage::after`]. False: it says no archive, and there is no mark.
    pub fn mark(&mut self, output: &str) -> bool {
        if self.tool == Tool::Llvm {
            return true;
        }
        let archives = crate::read_manifest(output).map(|manifest| manifest.archives);
        self.marked = archives.and_then(|archives| archives.last().map(|archive| archive.seq));
        self.since = self.marked.map(|_| Ran::new());
        self.marked.is_some()
    }

    /// The lines of the last good snapshot that ran after the last mark; None with no mark in it.
    pub fn after(&self) -> Option<&Ran> {
        self.after.as_ref()
    }

    /// The snapshot of the archives of a [`crate::Manifest`], with their bytes,
    /// oldest first, or `None` ([`HostCoverage::note`] says why).
    ///
    /// It skips an archive that it took before. It takes the others in order
    /// while their size and sha256 are the ones of the manifest; at the first
    /// one that is not (a cut or a failed read), it stops and gives `None`:
    /// that archive and the ones after it stay in the VM, and the next
    /// manifest has them again. After `add`, a [`crate::confirm_command`] of
    /// [`HostCoverage::taken`] removes the archives that it took.
    ///
    /// Data that the tool of the language rejects (it ran, and exited with an
    /// error) is left out, with a note, and taken; a raw profile that LLVM
    /// rejected in the VM comes as a note of its archive. When the host
    /// cannot read an archive (a write fails, or a tool does not start or a
    /// signal stops it), it is not taken: `add` stops there, as at a bad read.
    /// Data that the tool accepts, and that a later step fails on, stays
    /// pending: the `last` of the next good snapshot has it.
    pub fn add(&mut self, archives: &[(Archive, Vec<u8>)]) -> Option<Snapshot> {
        // What is left out for good, and why the rest waits for the next snapshot.
        let mut notes = Vec::new();
        let mut later = None;
        for (archive, bytes) in archives {
            if archive.seq <= self.taken {
                continue;
            }
            if let Err(why) = check(archive, bytes) {
                later = Some(format!("archive {}: {why}", archive.seq));
                break;
            }
            match self.take(archive.seq, bytes, &mut notes) {
                Ok(()) => self.taken = archive.seq,
                Err(Failure::Rejected(note)) => {
                    self.taken = archive.seq;
                    notes.push(note);
                }
                Err(Failure::Host(note)) => {
                    later = Some(format!("archive {}: {note}", archive.seq));
                    break;
                }
            }
        }
        let pending =
            !self.pending.is_empty() || self.exports.is_some() || self.summaries.is_some();
        let snapshot = if let Some(why) = &mut later {
            why.push_str("; it stays in the VM for the next snapshot");
            None
        } else if !pending {
            if notes.is_empty() {
                later = Some("no new data since the last good snapshot".to_string());
            }
            None
        } else {
            let done = match self.tool {
                Tool::GoCover => self.go(&mut notes),
                Tool::Llvm => Ok(self.llvm(&mut notes)),
                Tool::V8 | Tool::CoveragePy => Ok(self.summary(&mut notes)),
            };
            done.map_err(|failure| match failure {
                Failure::Rejected(note) => notes.push(note),
                Failure::Host(note) => later = Some(note),
            })
            .ok()
        };
        self.lost = (!notes.is_empty()).then(|| notes.join("; "));
        notes.extend(later);
        self.note = (!notes.is_empty()).then(|| notes.join("; "));
        if let Some(snapshot) = &snapshot {
            self.marked = None;
            self.after = self.since.take();
            // A count of the part can be above zero, and the one of the step is not.
            for (file, lines) in self.after.iter_mut().flatten() {
                let last = snapshot.last.get(file).map_or(&[][..], Vec::as_slice);
                lines.retain(|line| last.binary_search(line).is_ok());
            }
        }
        snapshot
    }

    /// The number of the last archive that [`HostCoverage::add`] took: the
    /// VM can remove it and the ones before it.
    pub fn taken(&self) -> u64 {
        self.taken
    }

    /// Why the last [`HostCoverage::add`] gave `None`, or left an archive out.
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// The part of [`HostCoverage::note`] on data that no later snapshot has.
    pub fn lost(&self) -> Option<&str> {
        self.lost.as_deref()
    }

    /// The snapshot of `last` and `total`, with the text of each file that
    /// has a line. A file that the host does not read has no text, and a note.
    fn render(&self, last: &Lines, total: &Lines, notes: &mut Vec<String>) -> Snapshot {
        result(last, total, |file| {
            if total.get(file).is_none_or(BTreeMap::is_empty) {
                return Vec::new();
            }
            source_file(&self.folder, file).unwrap_or_else(|note| {
                if !notes.contains(&note) {
                    notes.push(note);
                }
                Vec::new()
            })
        })
    }

    /// Takes the data of one archive into `pending` (or `summaries`). A part
    /// that the tool rejects gets a note in `notes`.
    fn take(&mut self, seq: u64, bytes: &[u8], notes: &mut Vec<String>) -> Result<(), Failure> {
        if matches!(self.tool, Tool::V8 | Tool::CoveragePy) {
            let rejected =
                |error| Failure::Rejected(format!("archive {seq}: no summary JSON: {error}"));
            let mut summary: Snapshot = serde_json::from_slice(bytes).map_err(rejected)?;
            let said: SummaryNotes = serde_json::from_slice(bytes).map_err(rejected)?;
            // [`HostCoverage::js_calls`] reads these files.
            let of_total = summary.total.keys().filter(|_| self.tool == Tool::V8);
            for name in of_total.chain(said.last_off.keys()) {
                worker_file(&self.folder, name, &self.outside).map_err(|why| {
                    Failure::Rejected(format!("archive {seq}: the summary names {name:?}: {why}"))
                })?;
            }
            notes.extend(said.notes);
            for (file, off) in said.last_off {
                // An error is one of the total too, which says it.
                let calls = self.js_calls(&file, &[], &off).unwrap_or_default();
                summary.not_called.insert(file, calls);
            }
            if self.marked.is_some_and(|marked| seq > marked) {
                add_lines(self.since.get_or_insert_default(), summary.last.clone());
            }
            let all = match self.summaries.take() {
                None => summary,
                Some((mut all, _)) => {
                    let ran = |last: &BTreeMap<String, Vec<u32>>, file: &str, line| {
                        last.get(file).is_some_and(|lines| lines.contains(&line))
                    };
                    add_part(
                        &mut all.not_called,
                        |file, line| ran(&all.last, file, line),
                        summary.not_called,
                        |file, line| ran(&summary.last, file, line),
                    );
                    add_lines(&mut all.last, summary.last);
                    all.total = summary.total;
                    // No line of a file whose text is not known ran.
                    all.last
                        .retain(|file, _| !all.total.get(file).is_some_and(FileTotal::unknown));
                    all
                }
            };
            self.summaries = Some((all, said.off));
            return Ok(());
        }
        if self.tool == Tool::Llvm {
            return self.take_exports(seq, bytes, notes);
        }
        let folder = self.dir.join(format!("s{seq}"));
        let taken = self.take_raw(seq, bytes, &folder);
        if taken.is_err() {
            // Nothing of it stays on the host: the next `add` unpacks it
            // again, or it is left out.
            let _ = fs::remove_dir_all(&folder);
        }
        taken
    }

    /// Unpacks the Go raw data of an archive into `folder`, and checks it
    /// with `go tool covdata`. The counters of the archive are read alone
    /// first: a folder that covdata rejects stays out, as every later read
    /// would fail with it.
    fn take_raw(&mut self, seq: u64, bytes: &[u8], folder: &Path) -> Result<(), Failure> {
        unpack(bytes, folder, self.budget)
            .map_err(|failure| failure.map(|note| format!("archive {seq}: {note}")))?;
        self.textfmt(
            std::slice::from_ref(&folder.to_path_buf()),
            &folder.join("profile.txt"),
        )?;
        self.pending.push((seq, folder.to_path_buf()));
        Ok(())
    }

    /// Takes the LLVM exports of an archive of the VM: `last.json` (the raw
    /// profiles of its snapshot), `total.json` (each one since the start),
    /// and `notes` (a raw profile that LLVM rejected). Their `last` lines add
    /// to the ones since the last good snapshot; the total is the newest.
    fn take_exports(
        &mut self,
        seq: u64,
        bytes: &[u8],
        notes: &mut Vec<String>,
    ) -> Result<(), Failure> {
        let macros = match self.macros.take() {
            Some(macros) => macros,
            None => {
                let (macros, own) = names_of(&self.folder, &self.outside).map_err(|error| {
                    Failure::Rejected(format!(
                        "archive {seq}: the macros of the worker: {error:#}"
                    ))
                })?;
                self.asked.own = Some(own);
                macros
            }
        };
        let bounds = Bounds {
            folder: &self.folder,
            outside: &self.outside,
            macros: self.macros.insert(macros),
            lines: self.lines_budget,
        };
        let read = read_exports(bytes, self.budget, &bounds, &mut self.asked)
            .map_err(|error| Failure::Rejected(format!("archive {seq}: {error}")))?;
        let before = notes.len();
        for line in read
            .notes
            .lines()
            .map(py_strip)
            .filter(|line| !line.is_empty())
        {
            notes.push(format!("archive {seq}: {line}"));
        }
        let Some(last) = read.last else {
            if notes.len() == before {
                return Err(Failure::Rejected(format!(
                    "archive {seq} has no raw profile"
                )));
            }
            // Each raw profile of it was rejected: its notes say why.
            return Ok(());
        };
        let total = read.total.ok_or_else(|| {
            Failure::Rejected(format!("archive {seq} has a last.json and no total.json"))
        })?;
        for note in read.sources {
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        match (read.after, &mut self.since) {
            (Some(after), known) => *known = Some(that_ran(&after)),
            // The mark is from before an archive that no good snapshot had.
            (None, Some(known)) => add_lines(known, that_ran(&last)),
            (None, None) => {}
        }
        let ((pending, calls), newest, rest) = self.exports.get_or_insert_with(Default::default);
        add_part(
            calls,
            |file, line| did_run(pending, file, line),
            read.calls,
            |file, line| did_run(&last, file, line),
        );
        for (file, counts) in last {
            let known = pending.entry(file).or_default();
            for (line, mut more) in counts {
                known.entry(line).or_default().append(&mut more);
            }
        }
        *newest = total;
        *rest = read.rest;
        Ok(())
    }

    /// The Go snapshot of the pending folders: the profile of the check of
    /// the one folder, or else of all of them. After a [`Failure::Host`], they stay pending.
    fn go(&mut self, notes: &mut Vec<String>) -> Result<Snapshot, Failure> {
        let folders = |after: u64| -> Vec<PathBuf> {
            let pending = self.pending.iter().filter(|(seq, _)| *seq > after);
            pending.map(|(_, folder)| folder.clone()).collect()
        };
        let all = folders(0);
        let newest = all.last().cloned().unwrap_or_default();
        let mut profile = newest.join("profile.txt");
        if all.len() > 1 || !profile.exists() {
            profile = newest.join("pending.txt");
            let _ = fs::remove_file(&profile);
            self.textfmt(&all, &profile)
                .map_err(|failure| Failure::Host(failure.into_note()))?;
        }
        let Ok(bytes) = fs::read(&profile) else {
            return Err(Failure::Host(format!(
                "go tool covdata wrote no {}",
                profile.display()
            )));
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let bounds = Bounds {
            folder: &self.folder,
            outside: &self.outside,
            macros: &BTreeSet::new(),
            lines: self.lines_budget,
        };
        if let Some(marked) = self.marked {
            let after = folders(marked);
            let mut lines = Lines::new();
            if !after.is_empty() {
                let profile = newest.join("after.txt");
                self.textfmt(&after, &profile)
                    .map_err(|failure| Failure::Host(failure.into_note()))?;
                let text = fs::read_to_string(&profile).map_err(|error| {
                    Failure::Host(format!("cannot read {}: {error}", profile.display()))
                })?;
                let mut totals = GoTotals::new();
                let read = go_lines_in(&text, &self.module, &bounds, &mut totals, &mut Vec::new());
                // Bad data: the profile of the whole step says it below.
                lines = read.map(|(last, _)| last).unwrap_or_default();
            }
            self.since = Some(that_ran(&lines));
        }
        // The totals add the counters of the pending folders once, here. Bad
        // data is left out, with the folders: the next snapshot does not
        // read it again.
        let lines = go_lines_in(&text, &self.module, &bounds, &mut self.go_totals, notes);
        self.pending.clear();
        let (last, total) = lines.map_err(|error| {
            Failure::Rejected(format!("its Go coverage is left out: {error:#}"))
        })?;
        Ok(self.render(&last, &total, notes))
    }

    /// `go tool covdata textfmt` of the counters in `folders` (their sum) into
    /// `profile`.
    fn textfmt(&self, folders: &[PathBuf], profile: &Path) -> Result<(), Failure> {
        let folders: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
        let done = Command::new(&self.program)
            .arg("tool")
            .arg("covdata")
            .arg("textfmt")
            .arg(format!("-i={}", folders.join(",")))
            .arg(format!("-o={}", profile.display()))
            .output();
        let out = done.map_err(|error| Failure::Host(format!("cannot run go: {error}")))?;
        if out.status.success() {
            return Ok(());
        }
        if out.status.code().is_none() {
            return Err(Failure::Host(
                "a signal stopped go tool covdata".to_string(),
            ));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let short: String = py_strip(&stderr).chars().take(60).collect();
        Err(Failure::Rejected(format!(
            "go tool covdata failed: {short}"
        )))
    }

    /// The LLVM snapshot of the pending exports. A line ran in `last` when
    /// it ran in one of them: the counts only add, and the segments of each
    /// export are the ones of the binary, so this is the `last` of the merge
    /// of their raw profiles.
    fn llvm(&mut self, notes: &mut Vec<String>) -> Snapshot {
        let ((last, calls), total, mut rest) = self.exports.take().unwrap_or_default();
        let mut snapshot = self.render(&last, &total, notes);
        snapshot.not_called = calls;
        for (file, total) in &mut snapshot.total {
            total.not_called = rest.not_called.remove(file).unwrap_or_default();
            let no_count = rest.no_count.remove(file).unwrap_or_default();
            total.no_count = no_count.into_iter().collect();
        }
        snapshot
    }

    /// The V8 or coverage.py snapshot of the summaries, with the calls that did not run (V8).
    fn summary(&mut self, notes: &mut Vec<String>) -> Snapshot {
        let (mut snapshot, off) = self.summaries.take().unwrap_or_default();
        for (file, total) in &mut snapshot.total {
            total.not_called = Vec::new();
            // They come from the VM.
            total.partly.sort_by_key(|(line, _)| *line);
            total.not_run.sort_by_key(|(line, _)| *line);
            if self.tool != Tool::V8 || total.unknown() {
                continue;
            }
            let off = off.get(file).map_or(&[][..], Vec::as_slice);
            match self.js_calls(file, &total.not_run, off) {
                Ok(calls) => total.not_called = calls,
                Err(error) => notes.push(format!("the calls of {file}: {error:#}")),
            }
        }
        snapshot
    }

    /// The calls of a file of a V8 summary that did not run (see [`Asked::js`]).
    fn js_calls(
        &mut self,
        file: &str,
        not_run: &[(u32, String)],
        off: &[Off],
    ) -> Result<Vec<NotCalled>> {
        if self.asked.own.is_none() {
            self.asked.own = Some(js_names(&self.folder)?);
        }
        let code = || source_bytes(&self.folder, file).ok().flatten();
        self.asked.js(file, not_run, off, code)
    }
}

/// Whether the line ran.
fn did_run(lines: &Lines, file: &str, line: u32) -> bool {
    let counts = lines.get(file).and_then(|lines| lines.get(&line));
    counts.is_some_and(|counts| counts.iter().any(|&count| count > 0))
}

/// Why the host did not take the data of an archive.
#[derive(Debug)]
enum Failure {
    /// The tool of the language ran and rejected it: it is left out.
    Rejected(String),
    /// The host could not read it: a file it could not write, or a tool that
    /// did not start or that a signal stopped. It stays for a retry.
    Host(String),
}

impl Failure {
    fn map(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Failure::Rejected(note) => Failure::Rejected(f(note)),
            Failure::Host(note) => Failure::Host(f(note)),
        }
    }

    fn into_note(self) -> String {
        match self {
            Failure::Rejected(note) | Failure::Host(note) => note,
        }
    }
}

/// The size and the sha256 of the bytes are the ones of the manifest.
fn check(archive: &Archive, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 != archive.size {
        return Err(format!(
            "{} bytes, the manifest says {}",
            bytes.len(),
            archive.size
        ));
    }
    let sha256 = format!("{:x}", Sha256::digest(bytes));
    if sha256 != archive.sha256 {
        return Err(format!(
            "sha256 {sha256}, the manifest says {}",
            archive.sha256
        ));
    }
    Ok(())
}

/// The lines of a file of the worker, for its line count and its text: none
/// when it is not there. A file that is not a regular file after its links
/// (a FIFO, a device) is not opened, as a read of it can wait for ever. That,
/// and another error of the host, is an error with a note.
fn source_file(folder: &Path, file: &str) -> Result<Vec<String>, String> {
    let bytes = source_bytes(folder, file)?;
    Ok(bytes.map_or_else(Vec::new, |bytes| {
        source_lines(&String::from_utf8_lossy(&bytes))
    }))
}

/// The bytes of a file of the worker; none when it is not there.
fn source_bytes(folder: &Path, file: &str) -> Result<Option<Vec<u8>>, String> {
    let path = folder.join(file);
    let gone = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let cannot = |error: std::io::Error| format!("the host cannot read {file}: {error}");
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(format!(
                "{file} is not a regular file: the host does not read it"
            ));
        }
        Err(error) if gone(&error) => return Ok(None),
        Err(error) => return Err(cannot(error)),
    }
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if gone(&error) => Ok(None),
        Err(error) => Err(cannot(error)),
    }
}

/// The decoded bytes of an archive: one gzip member, or a plain tar.
enum Decoded<'a> {
    Gzip(flate2::bufread::GzDecoder<&'a [u8]>),
    Plain(&'a [u8]),
}

impl<'a> Decoded<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        if bytes.starts_with(&[0x1f, 0x8b]) {
            Decoded::Gzip(flate2::bufread::GzDecoder::new(bytes))
        } else {
            Decoded::Plain(bytes)
        }
    }

    /// The bytes after the gzip member, once it is read to its end.
    fn after(&self) -> usize {
        match self {
            Decoded::Gzip(gzip) => gzip.get_ref().len(),
            Decoded::Plain(_) => 0,
        }
    }
}

impl Read for Decoded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Decoded::Gzip(gzip) => gzip.read(buf),
            Decoded::Plain(bytes) => bytes.read(buf),
        }
    }
}

/// The tar of an archive, with at most `budget` decoded bytes, and the flag
/// that the stream went over it.
fn budget_tar(bytes: &[u8], budget: u64) -> (tar::Archive<Budget<Decoded<'_>>>, Rc<Cell<bool>>) {
    let over = Rc::new(Cell::new(false));
    let stream = Budget {
        inner: Decoded::new(bytes),
        left: budget,
        over: Rc::clone(&over),
    };
    (tar::Archive::new(stream), over)
}

fn unread(error: std::io::Error) -> String {
    format!("its tar.gz does not read: {error}")
}

/// Reads an archive after its last entry to its end, through its budget: the
/// tar padding, and the end of the gzip, whose CRC and size must match. A
/// byte after the gzip member (a second member too) is an error.
fn read_rest(tar: tar::Archive<Budget<Decoded<'_>>>) -> Result<(), String> {
    let mut stream = tar.into_inner();
    std::io::copy(&mut stream, &mut std::io::sink()).map_err(unread)?;
    match stream.inner.after() {
        0 => Ok(()),
        n => Err(format!("its tar.gz has {n} bytes after its gzip stream")),
    }
}

/// Unpacks the tar.gz of an archive into `folder`, with at most `budget`
/// decoded bytes. It reads the whole archive first, and writes nothing when
/// it is rejected: a tar.gz that does not read to its end (a bad gzip CRC,
/// bytes after the gzip member), that decodes to more than the budget, or
/// that has an entry other than a regular file or a folder, or a name with
/// `..` or from the root. Then a failure is the host's.
fn unpack(bytes: &[u8], folder: &Path, budget: u64) -> Result<(), Failure> {
    let (tar, over) = budget_tar(bytes, budget);
    let checked = check_all(tar);
    if over.get() {
        return Err(Failure::Rejected(over_archive_budget(budget)));
    }
    checked.map_err(Failure::Rejected)?;
    let (tar, over) = budget_tar(bytes, budget);
    write_all(tar, folder).map_err(|error| {
        if over.get() {
            return Failure::Rejected(over_archive_budget(budget));
        }
        Failure::Host(format!("cannot unpack it in {}: {error}", folder.display()))
    })
}

fn over_archive_budget(budget: u64) -> String {
    format!("its tar.gz decodes to more than ARCHIVE_BUDGET ({budget} bytes)")
}

/// Reads each entry of an archive to its end, then the rest of it: only
/// regular files and folders, each named in the folder of the archive.
fn check_all(mut tar: tar::Archive<Budget<Decoded<'_>>>) -> Result<(), String> {
    for entry in tar.entries().map_err(unread)? {
        let mut entry = entry.map_err(unread)?;
        let path = entry.path().map_err(unread)?.into_owned();
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(format!(
                "its tar.gz has {path:?}, which is not a regular file or a folder"
            ));
        }
        let inside = path.components().all(|part| {
            matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        });
        if !inside {
            return Err(format!("its tar.gz has {path:?}, a name out of its folder"));
        }
        std::io::copy(&mut entry, &mut std::io::sink()).map_err(unread)?;
    }
    read_rest(tar)
}

/// What the host reads of an LLVM archive.
#[derive(Debug, Default)]
struct Exports {
    notes: String,
    last: Option<Lines>,
    /// The calls on the lines of `last` that did not run.
    calls: NotRun,
    /// Of the raw profiles after the last mark.
    after: Option<Lines>,
    total: Option<Lines>,
    rest: Rest,
    /// The files of the worker that the host does not read.
    sources: Vec<String>,
}

/// Reads an LLVM archive with at most `budget` decoded bytes: its `notes`,
/// and the lines of `last.json`, `after.json` and `total.json`, each parsed as it streams.
/// The other entries are skipped and not kept. The archive must read to its
/// end, as in [`unpack`].
fn read_exports(
    bytes: &[u8],
    budget: u64,
    bounds: &Bounds,
    asked: &mut Asked,
) -> Result<Exports, String> {
    let (tar, over) = budget_tar(bytes, budget);
    let mut read = Exports::default();
    // One cache for each export of the archive: a file is read once.
    let mut ends = Ends::new(&bounds.folder.components().collect::<PathBuf>());
    let done = read_entries(tar, bounds, asked, &mut ends, &mut read);
    if over.get() {
        return Err(over_archive_budget(budget));
    }
    read.sources = ends.notes;
    done.map(|()| read)
}

fn read_entries(
    mut tar: tar::Archive<Budget<Decoded<'_>>>,
    bounds: &Bounds,
    asked: &mut Asked,
    ends: &mut Ends,
    read: &mut Exports,
) -> Result<(), String> {
    for entry in tar.entries().map_err(unread)? {
        let mut entry = entry.map_err(unread)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path().map_err(unread)?.to_string_lossy().into_owned();
        let name = name.trim_start_matches("./");
        let is_last = name == "last.json";
        let part = match name {
            "last.json" => Some(&mut read.last),
            "after.json" => Some(&mut read.after),
            "total.json" => None,
            "notes" => {
                let mut data = Vec::new();
                entry.read_to_end(&mut data).map_err(unread)?;
                read.notes = String::from_utf8(data)
                    .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
                continue;
            }
            // Not read here: the next entry skips its bytes.
            _ => continue,
        };
        let json: Value = serde_json::from_reader(BufReader::new(&mut entry))
            .map_err(|error| format!("the llvm-cov export is not JSON: {error}"))?;
        let failed = |error: anyhow::Error| format!("{error:#}");
        if let Some(part) = part {
            // A use of a macro with a branch has its count: an effect on its line can have run.
            let bounds = Bounds {
                macros: &BTreeSet::new(),
                ..*bounds
            };
            let mut rest = Rest {
                is_last: true,
                ..Rest::default()
            };
            let asks = Some((&mut *asked, &mut rest));
            *part = Some(export_lines(&json, &bounds, ends, asks).map_err(failed)?);
            if is_last {
                read.calls = rest.not_called;
            }
        } else {
            let rest = Some((&mut *asked, &mut read.rest));
            read.total = Some(export_lines(&json, bounds, ends, rest).map_err(failed)?);
        }
    }
    read_rest(tar)
}

/// A reader that fails past `left` bytes, and sets `over`.
struct Budget<R> {
    inner: R,
    left: u64,
    over: Rc<Cell<bool>>,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // One byte past the budget shows a stream that is longer.
        let most = usize::try_from(self.left.saturating_add(1)).unwrap_or(usize::MAX);
        let end = buf.len().min(most);
        let n = self.inner.read(&mut buf[..end])?;
        if n as u64 > self.left {
            self.over.set(true);
            return Err(std::io::Error::other("over the budget"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

fn write_all(mut tar: tar::Archive<impl Read>, folder: &Path) -> std::io::Result<()> {
    // What an earlier, stopped unpack left.
    if folder.exists() {
        fs::remove_dir_all(folder)?;
    }
    fs::create_dir_all(folder)?;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_file() || kind.is_dir() {
            entry.unpack_in(folder)?;
        }
    }
    Ok(())
}

/// The lines of one Go snapshot, from the text of `go tool covdata textfmt`.
///
/// Each block adds its count to `totals`. Returns the lines of this snapshot
/// (`last`) and of the total since the start, for [`result`]. The files are
/// relative to the module; a file out of the module, and the file of the
/// coverage build, are left out. The lines of a file stop at its last line
/// in `folder`; a file that the host cannot read has none. A file name with
/// an empty or `.` part or a NUL, or with a `..` that does not resolve into
/// the real `folder`, or more than [`LINES_BUDGET`] lines, is an error, and
/// then `totals` does not change. A name of `totals` that `profile` does not
/// name is checked again: one that fails now (a link changed) leaves
/// `totals`.
pub fn go_lines(
    profile: &str,
    module: &str,
    folder: &Path,
    totals: &mut GoTotals,
) -> Result<(Lines, Lines)> {
    let bounds = Bounds {
        folder,
        outside: &BTreeSet::new(),
        macros: &BTreeSet::new(),
        lines: LINES_BUDGET,
    };
    go_lines_in(profile, module, &bounds, totals, &mut Vec::new())
}

fn go_lines_in(
    profile: &str,
    module: &str,
    bounds: &Bounds,
    totals: &mut GoTotals,
    notes: &mut Vec<String>,
) -> Result<(Lines, Lines)> {
    let prefix = format!("{module}/");
    let blocks: Vec<(String, String, u64, (u32, u32))> = py_splitlines(profile)
        .into_iter()
        .skip(1)
        .filter_map(|line| {
            let (file, span, count) = go_block(line, &prefix)?;
            let lines = go_span(&span)?;
            Some((file, span, count, lines))
        })
        .collect();
    // Each name, before the host reads a file.
    let names: BTreeSet<&str> = blocks.iter().map(|block| block.0.as_str()).collect();
    for name in &names {
        worker_file(bounds.folder, name, bounds.outside)
            .map_err(|why| anyhow::anyhow!("the Go coverage names {name:?}: {why}"))?;
    }
    // Each older name of the totals again, as a link can change since: a name
    // that fails now leaves the totals, with a note.
    let mut next = totals.clone();
    let older: BTreeSet<String> = next
        .keys()
        .map(|(file, _)| file)
        .filter(|file| !names.contains(file.as_str()))
        .cloned()
        .collect();
    let mut dropped = Vec::new();
    for name in older {
        if let Err(why) = worker_file(bounds.folder, &name, bounds.outside) {
            dropped.push(format!("the Go total leaves out {name:?}: {why}"));
            next.retain(|(file, _), _| *file != name);
        }
    }
    let mut ends = Ends::new(bounds.folder);
    let mut last = Lines::new();
    let mut kept = 0usize;
    for (file, _, count, (first, end)) in &blocks {
        let lines = ends.clamp(file, *first, *end);
        kept = count_lines(kept, span_len(&lines), bounds.lines, GO)?;
        let known = last.entry(file.clone()).or_default();
        for n in lines {
            known.entry(n).or_default().push(*count);
        }
    }
    for (file, span, count, _) in blocks {
        *next.entry((file, span)).or_insert(0) += count;
    }
    let mut total = Lines::new();
    let mut kept = 0usize;
    for ((file, span), &count) in &next {
        let Some((first, end)) = go_span(span) else {
            continue;
        };
        let lines = ends.clamp(file, first, end);
        kept = count_lines(kept, span_len(&lines), bounds.lines, GO)?;
        let known = total.entry(file.clone()).or_default();
        for n in lines {
            known.entry(n).or_default().push(count);
        }
    }
    *totals = next;
    notes.extend(dropped);
    notes.extend(ends.notes);
    Ok((last, total))
}

/// The number of lines of each file of a folder on the host, read once, and
/// a note for each file that the host does not read (it has no line).
struct Ends {
    folder: PathBuf,
    lines: BTreeMap<String, u32>,
    /// Rust: the lines of each file with code that the build does not count.
    /// With `true`, also the ones with a use of a macro with a branch.
    no_count: BTreeMap<(String, bool), BTreeSet<u32>>,
    notes: Vec<String>,
}

impl Ends {
    fn new(folder: &Path) -> Self {
        Ends {
            folder: folder.to_path_buf(),
            lines: BTreeMap::new(),
            no_count: BTreeMap::new(),
            notes: Vec::new(),
        }
    }

    /// The lines of a Rust file with code that has no count in `sorted`, its segments in each
    /// export of its binary, and with a use of one of `macros`.
    fn no_count(
        &mut self,
        file: &str,
        sorted: &[Segment],
        macros: &BTreeSet<String>,
    ) -> Result<&BTreeSet<u32>> {
        let key = (file.to_string(), !macros.is_empty());
        if !self.no_count.contains_key(&key) {
            let code = source_bytes(&self.folder, file).ok().flatten();
            let lines = match code {
                Some(code) => no_count(Path::new(file), &code, &counted_parts(sorted), macros)?,
                None => BTreeSet::new(),
            };
            self.no_count.insert(key.clone(), lines);
        }
        Ok(&self.no_count[&key])
    }

    fn of(&mut self, file: &str) -> u32 {
        if let Some(&end) = self.lines.get(file) {
            return end;
        }
        let lines = source_file(&self.folder, file).map_or_else(
            |note| {
                self.notes.push(note);
                0
            },
            |lines| lines.len(),
        );
        let end = u32::try_from(lines).unwrap_or(u32::MAX);
        self.lines.insert(file.to_string(), end);
        end
    }

    /// The lines `first..=end` that are in `file`.
    fn clamp(&mut self, file: &str, first: u32, end: u32) -> std::ops::RangeInclusive<u32> {
        first.max(1)..=end.min(self.of(file))
    }
}

/// The number of lines of a span, with no walk through it.
fn span_len(lines: &std::ops::RangeInclusive<u32>) -> usize {
    if lines.is_empty() {
        return 0;
    }
    usize::try_from(lines.end() - lines.start()).map_or(usize::MAX, |n| n.saturating_add(1))
}

const GO: &str = "the Go coverage";
const LLVM: &str = "the llvm-cov export";

/// `kept` and `more` lines, before the host adds the `more`: an error when
/// they are more than `budget`.
fn count_lines(kept: usize, more: usize, budget: usize, what: &str) -> Result<usize> {
    let kept = kept.saturating_add(more);
    if kept > budget {
        bail!("{what} has more than LINES_BUDGET ({budget}) lines");
    }
    Ok(kept)
}

/// The module path of a go.mod, as Go reads it: `module <path>`, the path
/// bare or as a quoted Go string, or in a block `module (` newline `<path>`
/// newline `)`. Only a top-level directive counts: an entry `module` in the
/// block of another directive (`replace (` newline `module => ./x`) is not
/// it. `//` starts a comment. `None` when there is no module line or Go would
/// refuse it.
fn go_module(go_mod: &str) -> Option<String> {
    let mut lines = go_mod
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code).trim());
    let mut in_block = false;
    while let Some(line) = lines.next() {
        if in_block {
            in_block = line != ")";
            continue;
        }
        let Some(rest) = line.strip_prefix("module") else {
            // The block of another directive: `require (`, `replace (`, ...
            in_block = line.ends_with('(');
            continue;
        };
        let rest = match rest.chars().next() {
            None => return None,
            Some(c) if c == '(' || c.is_whitespace() => rest.trim_start(),
            // A word such as `modules`.
            Some(_) => continue,
        };
        let path = match rest.strip_prefix('(') {
            Some(after) if after.trim().is_empty() => {
                let path = lines.find(|line| !line.is_empty())?;
                if lines.find(|line| !line.is_empty()) != Some(")") {
                    return None;
                }
                path
            }
            Some(_) => return None,
            None => rest,
        };
        return go_module_path(path);
    }
    None
}

/// A bare or a quoted module path.
fn go_module_path(token: &str) -> Option<String> {
    let path = if let Some(quoted) = token.strip_prefix('"') {
        go_string(quoted.strip_suffix('"')?)?
    } else if token.contains(|c: char| c.is_whitespace() || "\"`()".contains(c)) {
        return None;
    } else {
        token.to_string()
    };
    (!path.is_empty()).then_some(path)
}

/// The text of a Go interpreted string literal, without its quotes, with
/// the escapes of the Go spec: `\a \b \f \n \r \t \v \\ \"`, `\x` and
/// octal bytes, `\u` and `\U` code points.
fn go_string(body: &str) -> Option<String> {
    let mut out = Vec::with_capacity(body.len());
    let mut chars = body.chars();
    let digits = |chars: &mut std::str::Chars, n: usize, radix: u32| -> Option<u32> {
        (0..n).try_fold(0u32, |v, _| {
            Some(v * radix + chars.next()?.to_digit(radix)?)
        })
    };
    while let Some(c) = chars.next() {
        match c {
            '"' | '\n' => return None,
            '\\' => match chars.next()? {
                'a' => out.push(7),
                'b' => out.push(8),
                'f' => out.push(12),
                'n' => out.push(b'\n'),
                'r' => out.push(b'\r'),
                't' => out.push(b'\t'),
                'v' => out.push(11),
                '\\' => out.push(b'\\'),
                '"' => out.push(b'"'),
                'x' => out.push(u8::try_from(digits(&mut chars, 2, 16)?).ok()?),
                d @ '0'..='7' => {
                    let rest = digits(&mut chars, 2, 8)?;
                    out.push(u8::try_from(d.to_digit(8)? * 64 + rest).ok()?);
                }
                u @ ('u' | 'U') => {
                    let point = digits(&mut chars, if u == 'u' { 4 } else { 8 }, 16)?;
                    let mut buf = [0; 4];
                    out.extend_from_slice(char::from_u32(point)?.encode_utf8(&mut buf).as_bytes());
                }
                _ => return None,
            },
            c => {
                let mut buf = [0; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    String::from_utf8(out).ok()
}

/// One line of a Go profile: `<module>/<file>:<span> <statements> <count>`.
fn go_block(line: &str, prefix: &str) -> Option<(String, String, u64)> {
    // As Python's rpartition: no separator gives ("", line).
    let (place, count) = line.rsplit_once(' ').unwrap_or(("", line));
    let block = place.rsplit_once(' ').map_or("", |(block, _)| block);
    let (file, span) = block.rsplit_once(':').unwrap_or(("", block));
    // Only the packages of the module are covered.
    let file = file.strip_prefix(prefix)?;
    if file.starts_with("zz_iii_fx_coverage") {
        return None;
    }
    Some((file.to_string(), span.to_string(), count.parse().ok()?))
}

/// The first and the last line of a span `<line>.<col>,<line>.<col>`.
fn go_span(span: &str) -> Option<(u32, u32)> {
    let (first, end) = span.split_once(',')?;
    if end.contains(',') {
        return None;
    }
    let line = |part: &str| part.split('.').next()?.parse::<u32>().ok();
    Some((line(first)?, line(end)?))
}

/// The lines of the files in `folder`, from the JSON of `llvm-cov export`.
///
/// A segment is `[line, column, count, has count, region entry, gap]`. A line
/// gets the count of each segment that starts on it. A line inside a region,
/// with no segment of its own, gets the count of the segment before it. The
/// lines of a file stop at its last line in `folder`; the host reads a file
/// only when a segment gives it a count, and a file that it cannot read has
/// no line. An export that is not JSON, or has no `data[0].files`, is an
/// error; one with no file is no error. So is a file name under `folder` with an empty or `.` part or a
/// NUL, or with a `..` that does not resolve into the real `folder`, and an
/// export of more than [`LINES_BUDGET`] lines.
pub fn llvm_lines(export: &str, folder: &Path) -> Result<Lines> {
    let json: Value = serde_json::from_str(export).context("the llvm-cov export is not JSON")?;
    let bounds = Bounds {
        folder,
        outside: &BTreeSet::new(),
        macros: &names_of(folder, &BTreeSet::new())?.0,
        lines: LINES_BUDGET,
    };
    export_lines(
        &json,
        &bounds,
        &mut Ends::new(&folder.components().collect::<PathBuf>()),
        None,
    )
}

/// What an LLVM export may name, and how many lines it may give.
struct Bounds<'a> {
    folder: &'a Path,
    outside: &'a BTreeSet<PathBuf>,
    /// See [`branching_macros`].
    macros: &'a BTreeSet<String>,
    lines: usize,
}

/// The [`branching_macros`] and the [`own_names`] of the worker in `folder` and of its files out of
/// it.
fn names_of(folder: &Path, outside: &BTreeSet<PathBuf>) -> Result<(BTreeSet<String>, Own)> {
    let is_rust = |path: &Path| path.extension().is_some_and(|suffix| suffix == "rs");
    let own = iii_fx_scan::sources(folder)?.into_iter();
    let own = own.filter(|file| is_rust(&file.path));
    let mut files: Vec<(PathBuf, Vec<u8>)> = own.map(|file| (file.path, file.code)).collect();
    for path in outside.iter().filter(|path| is_rust(path)) {
        let code = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        files.push((path.clone(), code));
    }
    let files = || (files.iter()).map(|(path, code)| (path.as_path(), code.as_slice()));
    Ok((branching_macros(files())?, own_names(files())?))
}

/// The [`own_names`] of a Node worker.
fn js_names(folder: &Path) -> Result<Own> {
    let own = iii_fx_scan::sources(folder)?;
    let own = own
        .iter()
        .filter(|file| ["javascript", "typescript"].contains(&file.language));
    own_names(own.map(|file| (file.path.as_path(), file.code.as_slice())))
}

/// [`llvm_lines`] of a parsed export. With `rest`, also the calls that did not run. In a total, it has
/// the lines with no count too, and the lines with only a `?` have the count of its call.
fn export_lines(
    json: &Value,
    bounds: &Bounds,
    ends: &mut Ends,
    mut rest: Option<(&mut Asked, &mut Rest)>,
) -> Result<Lines> {
    // An export can name a file two times.
    let mut ran: BTreeMap<String, RanCalls> = BTreeMap::new();
    let mut out = Lines::new();
    let files = json
        .get("data")
        .and_then(|data| data.get(0))
        .and_then(|data| data.get("files"))
        .and_then(Value::as_array)
        .context("the llvm-cov export has no data[0].files")?;
    // As Python's str(Path): no trailing slash.
    let folder: PathBuf = bounds.folder.components().collect();
    let prefix = format!("{}/", folder.display());
    let mut kept = 0usize;
    for entry in files {
        let Some(name) = entry.get("filename").and_then(Value::as_str) else {
            continue;
        };
        let file = match name.strip_prefix(&prefix) {
            Some(file) => file.to_string(),
            None => match build_file(&folder, name, bounds.outside) {
                Some(file) => file,
                None => continue,
            },
        };
        let file = file.as_str();
        worker_file(&folder, file, bounds.outside)
            .map_err(|why| anyhow::anyhow!("the export names {name:?}: {why}"))?;
        let segments: Vec<Segment> = entry
            .get("segments")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(segment).collect())
            .unwrap_or_default();
        // The host reads a file only when a segment gives it a count.
        let counted = segments.iter().any(|s| s.3 && !s.5);
        let end = if counted { ends.of(file) } else { 0 };
        let lines = out.entry(file.to_string()).or_default();
        // The lines of this entry. What a statement or a call adds to one of them is no new line.
        let mut given: BTreeSet<u32> = BTreeSet::new();
        // Each count counts toward the budget before it is added, a file
        // named again too.
        for &(line, _, count, has_count, _, gap) in &segments {
            if has_count && !gap && (1..=end).contains(&line) {
                kept = count_lines(kept, 1, bounds.lines, LLVM)?;
                lines.entry(line).or_default().push(count);
                given.insert(line);
            }
        }
        let mut sorted = segments;
        sorted.sort();
        for (i, &(line, _, count, has_count, _, gap)) in sorted.iter().enumerate() {
            let stop = sorted
                .get(i + 1)
                .map_or(line, |next| next.0)
                .min(end.saturating_add(1));
            if has_count && !gap {
                let inside = line.saturating_add(1)..stop;
                kept = count_lines(kept, inside.len(), bounds.lines, LLVM)?;
                given.extend(inside.clone());
                for n in inside {
                    lines.entry(n).or_insert_with(|| vec![count]);
                }
            }
        }
        if counted {
            if let Some((asked, rest)) = &mut rest {
                let code = || source_bytes(&folder, file).ok().flatten();
                let said = asked.rust(file, &sorted, code)?;
                let mut with = |kept, line| match given.insert(line) {
                    true => count_lines(kept, 1, bounds.lines, LLVM),
                    false => Ok(kept),
                };
                for (line, count) in said.lines {
                    kept = with(kept, line)?;
                    lines.entry(line).or_default().push(count);
                }
                if rest.is_last {
                    // A call on its own line of a chain: its count can start on a line before it.
                    let its = said.calls.iter().filter(|(_, ran)| *ran);
                    let its: BTreeSet<u32> = its.map(|(call, _)| call.line).collect();
                    for line in its {
                        kept = with(kept, line)?;
                        lines.entry(line).or_default().push(1);
                    }
                } else {
                    let no_count = ends.no_count(file, &sorted, &BTreeSet::new())?;
                    let known = rest.no_count.entry(file.to_string()).or_default();
                    known.extend(no_count);
                }
                let known = ran.entry(file.to_string()).or_default();
                for (call, ran) in said.calls {
                    let at = (call.line, call.column);
                    known.entry(at).or_insert((call, false)).1 |= ran;
                }
            }
            // The coverage does not know if this code ran: it counts as code that did not run.
            for &line in ends.no_count(file, &sorted, bounds.macros)? {
                kept = count_lines(kept, 1, bounds.lines, LLVM)?;
                lines.insert(line, vec![0]);
            }
        }
    }
    if let Some((_, rest)) = rest {
        let calls = ran.into_iter().map(|(file, calls)| {
            let is_open = |call: &NotCalled| !rest.is_last || did_run(&out, &file, call.line);
            let calls = calls.into_values().filter(|(_, ran)| !ran);
            let calls = calls.map(|(call, _)| call).filter(is_open).collect();
            (file, calls)
        });
        rest.not_called = calls.collect();
    }
    Ok(out)
}

/// A name of an LLVM export out of `folder` that is the exact real path of a
/// Rust file of the build (`outside`), as cargo names a file of a path dependency:
/// `/w/crates/x/src/lib.rs` for the worker `/w/state`. Its name is the path of
/// its real file from the real folder, `../crates/x/src/lib.rs`, as the scan
/// names it. None for another name: the export leaves it out.
fn build_file(folder: &Path, name: &str, outside: &BTreeSet<PathBuf>) -> Option<String> {
    // The exact name of a Rust file of the build: the host resolves no name of the VM here.
    let path = Path::new(name);
    if !path.is_absolute() || !name.ends_with(".rs") || !outside.contains(path) {
        return None;
    }
    let real = path.to_path_buf();
    let root = fs::canonicalize(folder).ok()?;
    let from: Vec<_> = root.components().collect();
    let to: Vec<_> = real.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let parts: Vec<String> = std::iter::repeat_n("..".to_string(), from.len() - common)
        .chain(
            to[common..]
                .iter()
                .map(|part| part.as_os_str().to_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
        )
        .collect();
    Some(parts.join("/"))
}

/// Checks `file`, the name of a file of an export after the worker folder:
/// no empty or `.` part and no NUL. A name with no `..` part is a file of
/// `folder`: a link of the developer in it is followed. A name with a `..`
/// part is resolved on the host, links too: the real file must be in the
/// real `folder`, or one of `outside` (real paths, a `#[path]` module). So a
/// `..` after a folder link goes up from the target of the link.
fn worker_file(folder: &Path, file: &str, outside: &BTreeSet<PathBuf>) -> Result<(), String> {
    let mut up = false;
    for part in file.split('/') {
        match part {
            "" | "." => return Err("an empty or `.` part".to_string()),
            _ if part.contains('\0') => return Err("a NUL".to_string()),
            ".." => up = true,
            _ => {}
        }
    }
    if !up {
        return Ok(());
    }
    let real = fs::canonicalize(folder.join(file));
    let root = fs::canonicalize(folder);
    match (real, root) {
        (Ok(real), Ok(root)) if real.starts_with(&root) || outside.contains(&real) => Ok(()),
        _ => Err("out of the worker folder and of the files of its build".to_string()),
    }
}

/// The parts of a file with a count, from its segments in their order.
fn counted_parts(sorted: &[Segment]) -> Vec<Range<Place>> {
    (sorted.windows(2))
        .filter(|two| two[0].3 && !two[0].5)
        .map(|two| place(&two[0])..place(&two[1]))
        .collect()
}

/// `llvm-cov` gives a count below zero as a number from here on. It is the difference of two counters
/// when a function waited while the check read them: no line of the part ran then.
const BELOW_ZERO: u64 = 1 << 62;

fn segment(value: &Value) -> Option<Segment> {
    let list = value.as_array()?;
    if list.len() != 6 {
        return None;
    }
    Some((
        u32::try_from(list[0].as_u64()?).ok()?,
        list[1].as_u64()?,
        Some(list[2].as_u64()?)
            .filter(|&count| count < BELOW_ZERO)
            .unwrap_or(0),
        list[3].as_bool()?,
        list[4].as_bool()?,
        list[5].as_bool()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::test_tools::{common, script_with_tools as script};

    const PROFILE_1: &str = "mode: atomic\n\
        example.com/w/main.go:3.13,5.2 1 1\n\
        example.com/w/main.go:7.20,8.10 2 0\n\
        example.com/w/fx/fx.go:4.1,4.20 1 1\n\
        example.com/w/zz_iii_fx_coverage.go:12.16,14.3 1 1\n";
    const PROFILE_2: &str = "mode: atomic\n\
        example.com/w/main.go:3.13,5.2 1 2\n\
        example.com/w/main.go:7.20,8.10 2 1\n\
        example.com/w/fx/fx.go:4.1,4.20 1 0\n";

    fn counts(lines: &Lines, file: &str) -> Vec<(u32, Vec<u64>)> {
        lines[file].iter().map(|(n, c)| (*n, c.clone())).collect()
    }

    /// A Go worker with `main.go` and `fx/fx.go` of ten lines each.
    fn go_worker() -> tempfile::TempDir {
        let work = tempfile::tempdir().unwrap();
        fs::create_dir_all(work.path().join("fx")).unwrap();
        for file in ["main.go", "fx/fx.go", "a.go"] {
            fs::write(work.path().join(file), "x\n".repeat(10)).unwrap();
        }
        work
    }

    /// The forms that `go mod edit -json` of Go 1.24 reads, and some it refuses.
    #[test]
    fn go_module_reads_each_form_that_go_accepts() {
        let w = Some("example.com/w".to_string());
        for go_mod in [
            "module example.com/w\n\ngo 1.24\n",
            "// x\n  module   example.com/w  \n",
            "module example.com/w // c\n",
            "module \"example.com/w\"\n",
            "module \"example.com/w\" // c\n",
            "module \"example.com/\\u0077\"\n",
            "module \"example.com/\\x77\"\n",
            "module \"example.com/\\167\"\n",
            "module \"example.com/\\U00000077\"\n",
            "module (\n\texample.com/w\n)\n",
            "module(\n\texample.com/w\n)\n",
            "module (\n\n\t// c\n\t\"example.com/w\" // c\n)\n",
            // An entry `module` in the block of another directive.
            "go 1.24\n\nreplace (\n\tmodule => ./other\n)\n\nmodule example.com/w\n",
            "require (\n\tmodule v1.0.0\n)\nmodule example.com/w\n",
            "tool(\n\tmodule\n)\nmodule example.com/w\n",
            "module example.com/w\nreplace (\n\tmodule v1.0.0 => ./other\n)\n",
            "replace module => ./other\nmodule example.com/w\n",
        ] {
            assert_eq!(go_module(go_mod), w, "{go_mod:?}");
        }
        for go_mod in [
            "",
            "go 1.24\n",
            "modules example.com/w\n",
            "module\nexample.com/w\n",
            "module `example.com/w`\n",
            "module (example.com/w)\n",
            "module example.com/w)\n",
            "module \"example.com/w\"x\n",
            "module \"example.com/\\q\"\n",
            "module \"example.com/\\x7\"\n",
            "module \"example.com/\\400\"\n",
            "module \"example.com/\\\"\n",
            "module (\n)\n",
            "module (\n\texample.com/w\n\texample.com/v\n)\n",
        ] {
            assert_eq!(go_module(go_mod), None, "{go_mod:?}");
        }
    }

    #[test]
    fn go_lines_reads_a_textfmt_profile() {
        let work = go_worker();
        let mut totals = GoTotals::new();
        let (last, total) = go_lines(PROFILE_1, "example.com/w", work.path(), &mut totals).unwrap();
        assert_eq!(last.keys().collect::<Vec<_>>(), ["fx/fx.go", "main.go"]);
        assert_eq!(
            counts(&last, "main.go"),
            [
                (3, vec![1]),
                (4, vec![1]),
                (5, vec![1]),
                (7, vec![0]),
                (8, vec![0])
            ]
        );
        assert_eq!(last, total);
        assert_eq!(totals.len(), 3, "the coverage file is left out");
    }

    #[test]
    fn go_totals_sum_the_counters_of_each_snapshot() {
        let work = go_worker();
        let mut totals = GoTotals::new();
        go_lines(PROFILE_1, "example.com/w", work.path(), &mut totals).unwrap();
        let (last, total) = go_lines(PROFILE_2, "example.com/w", work.path(), &mut totals).unwrap();
        assert_eq!(counts(&last, "main.go")[3], (7, vec![1]));
        assert_eq!(counts(&total, "main.go")[0], (3, vec![3]));
        assert_eq!(counts(&total, "main.go")[3], (7, vec![1]));
        assert_eq!(counts(&last, "fx/fx.go"), [(4, vec![0])]);
        assert_eq!(counts(&total, "fx/fx.go"), [(4, vec![1])]);
    }

    #[test]
    fn go_lines_has_a_count_per_block_on_a_line() {
        let profile =
            "mode: atomic\nm/a.go:2.10,2.20 1 1\nm/a.go:2.20,2.30 1 0\nbad line\nm/a.go:x,y 1 1\n";
        let work = go_worker();
        let (last, _) = go_lines(profile, "m", work.path(), &mut GoTotals::new()).unwrap();
        assert_eq!(counts(&last, "a.go"), [(2, vec![1, 0])]);
    }

    /// A block to the last line that a u32 holds stops at the end of the file;
    /// a file out of the module is left out.
    #[test]
    fn go_lines_stop_at_the_end_of_each_file() {
        let work = go_worker();
        let profile = "mode: atomic\nm/a.go:1.1,4294967295.2 1 1\nother/b.go:1.1,2.2 1 1\n";
        let start = std::time::Instant::now();
        let (last, total) = go_lines(profile, "m", work.path(), &mut GoTotals::new()).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        // Ten lines, and the empty one after the last newline.
        assert_eq!(
            counts(&last, "a.go"),
            (1..=11).map(|n| (n, vec![1])).collect::<Vec<_>>()
        );
        assert_eq!(last, total);
        assert_eq!(last.keys().collect::<Vec<_>>(), ["a.go"]);
    }

    /// A Go name out of the worker folder leaves the snapshot out, with its
    /// folders and before any read of a source; a good one is read after it.
    #[cfg(unix)]
    #[test]
    fn go_coverage_naming_a_file_out_of_the_folder_is_left_out() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("a/worker");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("main.go"), "package main\n\nfunc main() {\n}\n").unwrap();
        fs::write(work.path().join("outside.txt"), "secret\n").unwrap();
        // A go that writes the blocks of the archive as its profile.
        let go = work.path().join("go");
        script(
            &go,
            "for a; do case $a in -i=*) in=${a#-i=};; -o=*) out=${a#-o=};; esac; done\n\
             { echo 'mode: atomic'; cat \"$in/covcounters.x\"; } > \"$out\"\n",
        );
        let mut host = HostCoverage::from_parts(
            Tool::GoCover,
            &folder,
            &work.path().join("data"),
            go,
            "m".to_string(),
        )
        .unwrap();
        for (bad, why) in [
            (
                "m/../../outside.txt:1.1,1.7 1 0",
                "out of the worker folder and of the files of its build",
            ),
            ("m/./main.go:3.13,4.2 1 0", "an empty or `.` part"),
        ] {
            let blocks = format!("m/main.go:3.13,4.2 1 1\n{bad}\n");
            assert_eq!(
                host.add(&next(&host, &[("./covcounters.x", blocks.as_bytes())])),
                None
            );
            let note = host.note().unwrap();
            assert!(
                note.starts_with("its Go coverage is left out: the Go coverage names "),
                "{note}"
            );
            assert!(note.ends_with(why), "{note}");
            assert!(!note.contains("secret"), "{note}");
            assert!(host.pending.is_empty() && host.go_totals.is_empty());
        }
        let good = host
            .add(&next(
                &host,
                &[("./covcounters.x", b"m/main.go:3.13,4.2 1 0\n")],
            ))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        // A lone `}` is no code.
        assert_eq!(good.total["main.go"].not_run, [(3, "func main() {".into())]);
    }

    /// A Go host with a `go` that writes the blocks of the archive as its
    /// profile.
    #[cfg(unix)]
    fn go_host(work: &Path) -> HostCoverage {
        let folder = work.join("worker");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("main.go"), "package main\n\nfunc main() {\n}\n").unwrap();
        let go = work.join("go");
        script(
            &go,
            "for a; do case $a in -i=*) in=${a#-i=};; -o=*) out=${a#-o=};; esac; done\n\
             { echo 'mode: atomic'; cat \"$in/covcounters.x\"; } > \"$out\"\n",
        );
        HostCoverage::from_parts(Tool::GoCover, &folder, &work.join("data"), go, "m".into())
            .unwrap()
    }

    /// An entry of [`raw_targz`]: `(name, kind, link, content)`.
    type RawEntry<'a> = (&'a str, tar::EntryType, &'a str, &'a [u8]);

    /// A tar.gz of entries as given. The name goes in the header as it is,
    /// `..` and `/` too.
    fn raw_targz(entries: &[RawEntry]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (name, kind, link, content) in entries {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
            header.set_entry_type(*kind);
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append(&header, *content).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// A Go archive that decodes to more than the budget is left out with a
    /// note, and nothing of it stays on the host.
    #[cfg(unix)]
    #[test]
    fn go_archive_over_the_budget_is_left_out_and_cleaned() {
        assert_eq!(ARCHIVE_BUDGET, 64 * 1024 * 1024);
        let work = tempfile::tempdir().unwrap();
        let mut host = go_host(work.path());
        host.budget = 64 * 1024;
        let big = vec![b' '; 100 * 1024];
        assert_eq!(host.add(&next(&host, &[("./covcounters.x", &big)])), None);
        assert_eq!(
            host.note(),
            Some("archive 1: its tar.gz decodes to more than ARCHIVE_BUDGET (65536 bytes)")
        );
        assert_eq!(host.taken(), 1);
        assert!(!work.path().join("data/s1").exists());
        let good = host.add(&next(
            &host,
            &[("./covcounters.x", b"m/main.go:3.13,4.2 1 1\n")],
        ));
        assert_eq!(good.unwrap().last["main.go"], [3, 4]);
    }

    /// A gzip with a bad CRC at its end, or bytes after it, does not read;
    /// zeros after the end of the tar are its padding.
    #[cfg(unix)]
    #[test]
    fn go_archive_that_does_not_read_to_its_end_is_left_out_and_cleaned() {
        let work = tempfile::tempdir().unwrap();
        let mut host = go_host(work.path());
        let counters: &[u8] = b"m/main.go:3.13,4.2 1 1\n";
        let mut bad_crc = targz(&[("./covcounters.x", counters)]);
        let crc = bad_crc.len() - 8;
        bad_crc[crc] ^= 0xff;
        let mut two = targz(&[("./covcounters.x", counters)]);
        let second = targz(&[("./other.x", b"x")]);
        two.extend_from_slice(&second);
        for (seq, bytes, note) in [
            (
                1,
                bad_crc,
                "archive 1: its tar.gz does not read: corrupt gzip stream does not have a matching checksum".to_string(),
            ),
            (
                2,
                two,
                format!("archive 2: its tar.gz has {} bytes after its gzip stream", second.len()),
            ),
        ] {
            assert_eq!(host.add(&[archive(seq, &bytes)]), None);
            assert_eq!(host.note(), Some(note.as_str()));
            assert_eq!(host.taken(), seq);
            assert!(!work.path().join(format!("data/s{seq}")).exists());
        }
        // The tar of one file, with 8 KiB of zeros after its end.
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(counters.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "./covcounters.x", counters)
            .unwrap();
        let mut plain = tar.into_inner().unwrap();
        plain.extend_from_slice(&[0; 8192]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gzip, &plain).unwrap();
        let padded = gzip.finish().unwrap();
        let good = host.add(&[archive(3, &padded)]);
        assert_eq!(good.unwrap().last["main.go"], [3, 4]);
    }

    /// A Go archive with a link, a device, or a name out of its folder is
    /// left out with a note before the host writes any file of it.
    #[cfg(unix)]
    #[test]
    fn go_archive_with_a_link_or_a_name_out_of_its_folder_is_left_out() {
        use tar::EntryType;
        let work = tempfile::tempdir().unwrap();
        let mut host = go_host(work.path());
        let counters: &[u8] = b"m/main.go:3.13,4.2 1 1\n";
        let cases: [(&[RawEntry], &str); 5] = [
            (
                &[("./covmeta.x", EntryType::Symlink, "/etc/passwd", b"")],
                "\"./covmeta.x\", which is not a regular file or a folder",
            ),
            (
                &[("./covmeta.x", EntryType::Link, "../../outside", b"")],
                "\"./covmeta.x\", which is not a regular file or a folder",
            ),
            (
                &[("./null", EntryType::Char, "", b"")],
                "\"./null\", which is not a regular file or a folder",
            ),
            (
                &[("../covcounters.x", EntryType::Regular, "", counters)],
                "\"../covcounters.x\", a name out of its folder",
            ),
            (
                &[("/tmp/covcounters.x", EntryType::Regular, "", counters)],
                "\"/tmp/covcounters.x\", a name out of its folder",
            ),
        ];
        for (n, (entries, why)) in cases.into_iter().enumerate() {
            let seq = n as u64 + 1;
            let mut all = vec![("./covcounters.x", EntryType::Regular, "", counters)];
            all.extend_from_slice(entries);
            assert_eq!(host.add(&[archive(seq, &raw_targz(&all))]), None);
            let note = host.note().unwrap();
            assert_eq!(note, format!("archive {seq}: its tar.gz has {why}"));
            assert_eq!(host.taken(), seq);
            assert!(!work.path().join(format!("data/s{seq}")).exists());
        }
        assert!(!work.path().join("tmp").exists() && !work.path().join("outside").exists());
        // Only regular files and folders: it is read.
        let good = raw_targz(&[
            ("./", EntryType::Directory, "", b""),
            ("./covcounters.x", EntryType::Regular, "", counters),
        ]);
        let snapshot = host.add(&[archive(6, &good)]);
        assert_eq!(snapshot.unwrap().last["main.go"], [3, 4]);
    }

    /// The `last` and the total of a Go snapshot each have a budget of lines.
    #[test]
    fn go_lines_over_the_budget_are_an_error_and_keep_the_totals() {
        let work = go_worker();
        let bounds = Bounds {
            folder: work.path(),
            outside: &BTreeSet::new(),
            macros: &BTreeSet::new(),
            lines: 5,
        };
        let mut totals = GoTotals::new();
        go_lines_in(
            "mode: atomic\nm/a.go:1.1,3.2 1 1\n",
            "m",
            &bounds,
            &mut totals,
            &mut Vec::new(),
        )
        .unwrap();
        let error = go_lines_in(
            "mode: atomic\nm/a.go:4.1,6.2 1 1\n",
            "m",
            &bounds,
            &mut totals,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the Go coverage has more than LINES_BUDGET (5) lines"
        );
        assert_eq!(totals.len(), 1);
        // One span over the budget: no line of it is added.
        let error = go_lines_in(
            "mode: atomic\nm/a.go:1.1,4294967295.2 1 1\n",
            "m",
            &bounds,
            &mut GoTotals::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the Go coverage has more than LINES_BUDGET (5) lines"
        );
    }

    fn export(files: &[(&str, &str)]) -> String {
        let files: Vec<String> = files
            .iter()
            .map(|(name, segments)| {
                format!(r#"{{"filename":"{name}","segments":{segments},"summary":{{}}}}"#)
            })
            .collect();
        format!(
            r#"{{"data":[{{"files":[{}]}}],"type":"llvm.coverage.json.export"}}"#,
            files.join(",")
        )
    }

    #[test]
    fn llvm_lines_reads_the_segments_of_the_worker_files() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path().join("w");
        fs::create_dir_all(w.join("src")).unwrap();
        fs::write(w.join("src/main.rs"), "//\n".repeat(9)).unwrap();
        fs::write(w.join("src/empty.rs"), "").unwrap();
        let main = named(&w, "src/main.rs");
        let empty = named(&w, "src/empty.rs");
        let json = export(&[
            (
                &main,
                "[[1,1,1,true,true,false],[3,5,0,true,true,false],[3,9,1,true,false,false],[5,2,0,false,false,false],[7,1,4,true,true,true],[8,1,0,false,false,false]]",
            ),
            ("/elsewhere/lib.rs", "[[1,1,1,true,true,false]]"),
            (&empty, "[]"),
        ]);
        let lines = llvm_lines(&json, &w.join("")).unwrap();
        assert_eq!(
            lines.keys().collect::<Vec<_>>(),
            ["src/empty.rs", "src/main.rs"]
        );
        assert!(lines["src/empty.rs"].is_empty());
        // Line 2 is inside the region of line 1; line 4 inside the region of
        // [3,9]; line 7 is a gap; line 5 has no count.
        assert_eq!(
            counts(&lines, "src/main.rs"),
            [(1, vec![1]), (2, vec![1]), (3, vec![0, 1]), (4, vec![1])]
        );
    }

    /// The two counters of a line can be in two parts, when a function waited between them.
    #[test]
    fn llvm_lines_take_a_count_below_zero_as_no_run() {
        let work = tempfile::tempdir().unwrap();
        fs::create_dir_all(work.path().join("src")).unwrap();
        fs::write(work.path().join("src/main.rs"), "//\n".repeat(4)).unwrap();
        for below in [i64::MAX as u64, u64::MAX] {
            let segments = format!(
                "[[1,1,1,true,true,false],[2,1,{below},true,true,false],[3,1,0,false,false,false]]"
            );
            let json = export(&[(&named(work.path(), "src/main.rs"), &segments)]);
            let lines = llvm_lines(&json, work.path()).unwrap();
            assert_eq!(counts(&lines, "src/main.rs"), [(1, vec![1]), (2, vec![0])]);
        }
    }

    /// `folder/file` as a JSON string of an export, without its quotes.
    fn named(folder: &Path, file: &str) -> String {
        let name = serde_json::to_string(&format!("{}/{file}", folder.display())).unwrap();
        name[1..name.len() - 1].to_string()
    }

    /// A segment on the last line that a u32 holds: the lines stop at the end
    /// of the file on the host.
    #[test]
    fn llvm_lines_stop_at_the_end_of_each_file() {
        let work = tempfile::tempdir().unwrap();
        fs::create_dir_all(work.path().join("src")).unwrap();
        fs::write(work.path().join("src/main.rs"), "//\n".repeat(4)).unwrap();
        let json = export(&[(
            &named(work.path(), "src/main.rs"),
            "[[1,1,1,true,true,false],[4294967295,1,0,false,false,false]]",
        )]);
        let start = std::time::Instant::now();
        let lines = llvm_lines(&json, work.path()).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        // Four lines, and the empty one after the last newline.
        assert_eq!(
            counts(&lines, "src/main.rs"),
            (1..=5).map(|n| (n, vec![1])).collect::<Vec<_>>()
        );
        // A segment past the end is no line; a file not on the host has none.
        let json = export(&[
            (
                &named(work.path(), "src/main.rs"),
                "[[4294967295,1,7,true,true,false]]",
            ),
            (
                &named(work.path(), "src/gone.rs"),
                "[[1,1,1,true,true,false],[9,1,0,false,false,false]]",
            ),
        ]);
        let lines = llvm_lines(&json, work.path()).unwrap();
        assert!(lines["src/main.rs"].is_empty());
        assert!(lines["src/gone.rs"].is_empty());
    }

    /// The macros are in another file of the worker, and in a file of its build out of its folder.
    #[test]
    fn llvm_use_of_a_macro_with_a_branch_did_not_run() {
        let work = tempfile::tempdir().unwrap();
        let (host, lines) = rust_worker(work.path());
        let write = |file: &str, code: &str| {
            let path = work.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, code).unwrap();
            path
        };
        write(
            "worker/src/main.rs",
            "fn main() {\n    a!(1);\n    b!(1);\n    c!(1);\n}\n",
        );
        write(
            "worker/src/a.rs",
            "macro_rules! a { ($n:expr) => { if $n > 0 { b() } } }\n",
        );
        let out = write(
            "lib/src/lib.rs",
            "macro_rules! b { ($n:expr) => { $n > 0 && c() } }\n",
        );
        let mut host = host.with_build_files([out]);
        let ran = lines(&[(1, 1), (2, 1), (3, 1), (4, 1)]);
        let archive = exports(1, &[("./last.json", &ran), ("./total.json", &ran)]);
        let snapshot = host.add(&[archive]).unwrap();
        let total = &snapshot.total["src/main.rs"];
        let not_run: Vec<u32> = total.not_run.iter().map(|(n, _)| *n).collect();
        assert_eq!((total.ran, not_run), (2, vec![2, 3]));
        // Their count is in the last step: a type on the line can be the one of an effect that ran.
        assert_eq!(snapshot.last["src/main.rs"], [1, 2, 3, 4]);
        assert!(total.no_count.is_empty());
    }

    /// The lines of all the files of an export count toward its budget, a
    /// file named again too.
    #[test]
    fn llvm_export_over_the_lines_budget_is_left_out_with_a_note() {
        assert_eq!(LINES_BUDGET, 1_000_000);
        let work = tempfile::tempdir().unwrap();
        let (mut host, lines) = rust_worker(work.path());
        host.lines_budget = 3;
        let three = lines(&[(1, 1), (2, 1), (3, 1)]);
        let good = |seq| exports(seq, &[("./last.json", &three), ("./total.json", &three)]);
        assert!(host.add(&[good(1)]).is_some(), "{:?}", host.note());
        let file = named(&work.path().join("worker"), "src/main.rs");
        let segments = "[[1,1,1,true,true,false],[3,99,0,false,false,false]]";
        let twice = export(&[(&file, segments), (&file, segments)]);
        let archive = exports(2, &[("./last.json", &twice), ("./total.json", &three)]);
        assert_eq!(host.add(&[archive]), None);
        assert_eq!(
            host.note(),
            Some("archive 2: the llvm-cov export has more than LINES_BUDGET (3) lines")
        );
        assert_eq!(host.taken(), 2);
    }

    /// A name that goes out of the worker folder, by `..` or other forms,
    /// makes the archive rejected: the host does not read that file.
    #[test]
    fn llvm_archive_naming_a_file_out_of_the_folder_is_rejected() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("a/w");
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(work.path().join("outside.txt"), "secret\n").unwrap();
        let mut host = HostCoverage::new(Tool::Llvm, &folder, &work.path().join("data")).unwrap();
        let zero = "[[1,1,0,true,true,false],[1,9,0,false,false,false]]";
        for (seq, file, why) in [
            (
                1,
                "../../outside.txt",
                "out of the worker folder and of the files of its build",
            ),
            (
                2,
                "src/../../../outside.txt",
                "out of the worker folder and of the files of its build",
            ),
            (3, "./src/main.rs", "an empty or `.` part"),
            (4, "src//main.rs", "an empty or `.` part"),
            (5, "src/main.rs/", "an empty or `.` part"),
            (6, "src/\0main.rs", "a NUL"),
        ] {
            let json = export(&[(&named(&folder, file), zero)]);
            let archive = exports(seq, &[("./last.json", &json), ("./total.json", &json)]);
            assert_eq!(host.add(&[archive]), None, "{file}");
            let note = host.note().unwrap();
            assert!(
                note.starts_with(&format!("archive {seq}: the export names ")),
                "{note}"
            );
            assert!(note.ends_with(why), "{note}");
            assert!(!note.contains("secret"), "{note}");
            assert_eq!(host.taken(), seq);
        }
        // A `..` that stays in the folder is a file of it.
        let json = export(&[(&named(&folder, "src/../src/main.rs"), zero)]);
        let archive = exports(7, &[("./last.json", &json), ("./total.json", &json)]);
        let snapshot = host
            .add(&[archive])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(
            snapshot.total["src/../src/main.rs"].not_run,
            [(1, "fn main() {}".into())]
        );
    }

    /// cargo names a file of a path dependency by its own path, out of the
    /// worker folder: `/w/crates/x/src/lib.rs`. A Rust file of the build, by
    /// its exact path, keeps its lines, named from the real folder as the scan
    /// names it; another name out of the folder is left out, with no error.
    #[cfg(unix)]
    #[test]
    fn llvm_reads_a_path_dependency_by_its_own_path() {
        let work = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(work.path()).unwrap();
        let folder = root.join("w");
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir_all(root.join("crates/x/src")).unwrap();
        fs::write(root.join("crates/x/src/lib.rs"), "pub fn x() {}\n").unwrap();
        fs::write(root.join("secret.rs"), "pub fn s() {}\n").unwrap();
        fs::write(root.join("crates/x/Cargo.toml"), "token = 1\n").unwrap();
        let zero = "[[1,1,0,true,true,false],[1,9,0,false,false,false]]";
        let dependency = root.join("crates/x/src/lib.rs").display().to_string();
        let secret = root.join("secret.rs").display().to_string();
        let manifest = root.join("crates/x/Cargo.toml").display().to_string();
        let spelled = format!("{}/../x/src/lib.rs", root.join("crates/x").display());
        let json = export(&[
            (&named(&folder, "src/main.rs"), zero),
            (&dependency, zero),
            (&secret, zero),
            // A file of the build that is not Rust, and a name that the host would resolve.
            (&manifest, zero),
            (&spelled, zero),
        ]);
        let archive = exports(1, &[("./last.json", &json), ("./total.json", &json)]);
        let data = root.join("data");
        let mut host = HostCoverage::new(Tool::Llvm, &folder, &data)
            .unwrap()
            .with_build_files([
                root.join("crates/x/src/lib.rs"),
                root.join("crates/x/Cargo.toml"),
            ]);
        let snapshot = host
            .add(&[archive])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        let names: Vec<&String> = snapshot.total.keys().collect();
        assert_eq!(names, ["../crates/x/src/lib.rs", "src/main.rs"]);
        assert_eq!(
            snapshot.total["../crates/x/src/lib.rs"].not_run,
            [(1, "pub fn x() {}".into())]
        );
    }

    /// A file of the build out of the folder (a `#[path]` module) is read
    /// when the build gave it; a folder link of the developer is followed.
    #[cfg(unix)]
    #[test]
    fn llvm_reads_a_build_file_out_of_the_folder_and_through_a_folder_link() {
        let work = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(work.path()).unwrap();
        let folder = root.join("w");
        fs::create_dir_all(&folder).unwrap();
        // src -> ../shared/a/src, out of the folder.
        fs::create_dir_all(root.join("shared/a/src")).unwrap();
        fs::write(root.join("shared/a/src/lib.rs"), "pub fn a() {}\n").unwrap();
        std::os::unix::fs::symlink("../shared/a/src", folder.join("src")).unwrap();
        fs::write(root.join("shared/init.rs"), "pub fn init() {}\n").unwrap();
        fs::create_dir_all(root.join("crates")).unwrap();
        fs::write(root.join("crates/x.rs"), "pub fn x() {}\n").unwrap();
        let zero = "[[1,1,0,true,true,false],[1,9,0,false,false,false]]";
        let json = export(&[
            // Through the link.
            (&named(&folder, "src/lib.rs"), zero),
            // `#[path = "../crates/x.rs"]` in the folder.
            (&named(&folder, "../crates/x.rs"), zero),
            // `#[path = "../../init.rs"]` in src: rustc opens shared/init.rs.
            (&named(&folder, "src/../../init.rs"), zero),
        ]);
        let archive = |seq| exports(seq, &[("./last.json", &json), ("./total.json", &json)]);
        let data = root.join("data");
        let mut host = HostCoverage::new(Tool::Llvm, &folder, &data).unwrap();
        assert_eq!(host.add(&[archive(1)]), None);
        assert!(
            host.note().unwrap().contains("crates/x.rs"),
            "{:?}",
            host.note()
        );
        let build = [
            root.join("crates/x.rs"),
            root.join("shared/init.rs"),
            folder.join("Cargo.toml"),
        ];
        let mut host = HostCoverage::new(Tool::Llvm, &folder, &data)
            .unwrap()
            .with_build_files(build);
        let snapshot = host
            .add(&[archive(1)])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        let not_run = |file: &str| snapshot.total[file].not_run.clone();
        assert_eq!(not_run("src/lib.rs"), [(1, "pub fn a() {}".into())]);
        assert_eq!(not_run("../crates/x.rs"), [(1, "pub fn x() {}".into())]);
        assert_eq!(
            not_run("src/../../init.rs"),
            [(1, "pub fn init() {}".into())]
        );
    }

    /// A `..` after a folder link goes up from the target of the link: a
    /// name that is in the folder as text, and out of it on disk, is
    /// rejected, for LLVM and for Go.
    #[cfg(unix)]
    #[test]
    fn a_dot_dot_after_a_folder_link_is_resolved_on_the_host() {
        let work = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(work.path()).unwrap();
        let folder = root.join("w");
        fs::create_dir_all(root.join("shared/a")).unwrap();
        fs::create_dir_all(&folder).unwrap();
        std::os::unix::fs::symlink("../shared/a", folder.join("link")).unwrap();
        fs::write(root.join("shared/key.rs"), "TOKEN\n").unwrap();
        fs::write(folder.join("key.rs"), "pub fn w() {}\n").unwrap();
        let zero = "[[1,1,0,true,true,false],[1,9,0,false,false,false]]";
        let json = export(&[(&named(&folder, "link/../key.rs"), zero)]);
        let mut host = HostCoverage::new(Tool::Llvm, &folder, &root.join("data"))
            .unwrap()
            .with_build_files([folder.join("key.rs")]);
        let archive = exports(1, &[("./last.json", &json), ("./total.json", &json)]);
        assert_eq!(host.add(&[archive]), None);
        let note = host.note().unwrap();
        assert!(
            note.ends_with("out of the worker folder and of the files of its build"),
            "{note}"
        );
        assert!(!note.contains("TOKEN"), "{note}");
        let profile = "mode: atomic\nm/link/../key.rs:1.1,1.5 1 0\n";
        let error = go_lines(profile, "m", &folder, &mut GoTotals::new()).unwrap_err();
        assert!(
            error.to_string().contains("out of the worker folder"),
            "{error}"
        );
        // The same name is good when the build gave the real file.
        let mut host = HostCoverage::new(Tool::Llvm, &folder, &root.join("data2"))
            .unwrap()
            .with_build_files([root.join("w/link/../key.rs")]);
        let archive = exports(1, &[("./last.json", &json), ("./total.json", &json)]);
        let snapshot = host
            .add(&[archive])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(
            snapshot.total["link/../key.rs"].not_run,
            [(1, "TOKEN".into())]
        );
    }

    /// A FIFO in the folder is not opened (a read of it waits for a writer):
    /// it has no line, and a note; the other files are read.
    #[cfg(unix)]
    #[test]
    fn a_file_that_is_not_a_regular_file_is_not_read() {
        let work = tempfile::tempdir().unwrap();
        let (host, _) = rust_worker(work.path());
        let fifo = host.folder.join("src/pipe.rs");
        let made = Command::new(common("mkfifo")).arg(&fifo).status().unwrap();
        assert!(made.success());
        let zero = "[[1,1,0,true,true,false],[3,9,0,false,false,false]]";
        let json = export(&[
            (&named(&host.folder, "src/main.rs"), zero),
            (&named(&host.folder, "src/pipe.rs"), zero),
        ]);
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut host = host;
            let archive = exports(1, &[("./last.json", &json), ("./total.json", &json)]);
            let snapshot = host.add(&[archive]);
            let _ = done.send((snapshot, host.note().map(str::to_string)));
        });
        let (snapshot, note) = wait
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the host waits on the FIFO");
        let snapshot = snapshot.unwrap();
        assert_eq!(
            note.as_deref(),
            Some("src/pipe.rs is not a regular file: the host does not read it")
        );
        assert_eq!(snapshot.total["src/pipe.rs"].lines, 0);
        assert_eq!(
            snapshot.total["src/main.rs"].not_run,
            [(1, "fn main() {".into()), (2, "a();".into())]
        );
    }

    /// A file of the export with no segment that gives a count is not read,
    /// to count its lines or to show its text.
    #[cfg(unix)]
    #[test]
    fn llvm_reads_no_file_with_no_count() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = rust_worker(work.path());
        let fifo = host.folder.join("src/pipe.rs");
        assert!(
            Command::new(common("mkfifo"))
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let json = export(&[
            (
                &named(&host.folder, "src/main.rs"),
                "[[1,1,1,true,true,false],[1,9,0,false,false,false]]",
            ),
            (
                &named(&host.folder, "src/pipe.rs"),
                "[[1,1,0,false,false,false],[2,1,5,true,true,true]]",
            ),
        ]);
        let archive = exports(1, &[("./last.json", &json), ("./total.json", &json)]);
        let snapshot = host.add(&[archive]).unwrap();
        assert_eq!(host.note(), None);
        assert_eq!(snapshot.total["src/pipe.rs"].lines, 0);
        assert_eq!(snapshot.last["src/main.rs"], [1]);
    }

    /// A regular file that the host cannot read (no permission) has no line,
    /// and one note, in a Go and an LLVM snapshot. One archive reads a file
    /// once for all its exports.
    #[cfg(unix)]
    #[test]
    fn a_file_that_the_host_cannot_read_is_a_note() {
        use std::os::unix::fs::PermissionsExt;
        let lock = |path: &Path| {
            fs::write(path, "package main\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            // Root reads it: there is no error to test.
            fs::read(path).is_err()
        };
        let work = tempfile::tempdir().unwrap();
        let mut host = go_host(work.path());
        if !lock(&host.folder.join("locked.go")) {
            return;
        }
        let blocks = b"m/main.go:3.13,4.2 1 1\nm/locked.go:1.1,1.5 1 1\n";
        let snapshot = host
            .add(&next(&host, &[("./covcounters.x", blocks)]))
            .unwrap();
        assert_eq!(
            host.note(),
            Some("the host cannot read locked.go: Permission denied (os error 13)")
        );
        assert_eq!(snapshot.last["main.go"], [3, 4]);
        assert_eq!(snapshot.total["locked.go"].lines, 0);

        let (mut host, _) = rust_worker(&work.path().join("rust"));
        assert!(lock(&host.folder.join("src/locked.rs")));
        let json = export(&[(
            &named(&host.folder, "src/locked.rs"),
            "[[1,1,1,true,true,false],[1,9,0,false,false,false]]",
        )]);
        let files: &[(&str, &[u8])] = &[
            ("./last.json", json.as_bytes()),
            ("./total.json", json.as_bytes()),
        ];
        let bounds = Bounds {
            folder: &host.folder,
            outside: &host.outside,
            macros: &BTreeSet::new(),
            lines: LINES_BUDGET,
        };
        let read = read_exports(
            &targz(files),
            ARCHIVE_BUDGET,
            &bounds,
            &mut Asked::default(),
        )
        .unwrap();
        assert_eq!(
            read.sources,
            ["the host cannot read src/locked.rs: Permission denied (os error 13)"]
        );
        // The macros of the worker are not known: its coverage is no proof.
        assert_eq!(host.add(&[archive(1, &targz(files))]), None);
        let note = host.note().unwrap();
        assert!(
            note.starts_with("archive 1: the macros of the worker: ")
                && note.contains("locked.rs: Permission denied"),
            "{note}"
        );
    }

    /// A Go name of the totals is checked again at each snapshot: when a
    /// link changes and it goes out of the folder, it leaves the totals with
    /// a note, and the new snapshot is good.
    #[cfg(unix)]
    #[test]
    fn go_totals_leave_out_an_older_name_that_goes_out_of_the_folder() {
        let work = tempfile::tempdir().unwrap();
        let mut host = go_host(work.path());
        let folder = host.folder.clone();
        fs::create_dir_all(folder.join("pkg")).unwrap();
        std::os::unix::fs::symlink("pkg", folder.join("link")).unwrap();
        fs::write(folder.join("x.go"), "package main\n\nfunc x() {\n}\n").unwrap();
        fs::create_dir_all(work.path().join("shared/a")).unwrap();
        fs::write(work.path().join("shared/x.go"), "TOKEN\n\nTOKEN\n").unwrap();
        let first = host
            .add(&next(
                &host,
                &[("./covcounters.x", b"m/link/../x.go:3.13,4.2 1 1\n")],
            ))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(first.last["link/../x.go"], [3, 4]);
        // link -> ../shared/a: link/../x.go is shared/x.go now.
        fs::remove_file(folder.join("link")).unwrap();
        std::os::unix::fs::symlink("../shared/a", folder.join("link")).unwrap();
        let second = host
            .add(&next(
                &host,
                &[("./covcounters.x", b"m/main.go:3.13,4.2 1 1\n")],
            ))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(
            host.note(),
            Some(
                "the Go total leaves out \"link/../x.go\": out of the worker folder and of the files of its build"
            )
        );
        assert_eq!(second.total.keys().collect::<Vec<_>>(), ["main.go"]);
        assert!(host.go_totals.keys().all(|(file, _)| file == "main.go"));
    }

    /// One file over the budget: its lines are counted before they are
    /// added.
    #[test]
    fn llvm_lines_of_one_file_over_the_budget_are_an_error() {
        let work = tempfile::tempdir().unwrap();
        fs::create_dir_all(work.path().join("src")).unwrap();
        fs::write(work.path().join("src/main.rs"), "x\n".repeat(10)).unwrap();
        let json: Value = serde_json::from_str(&export(&[(
            &named(work.path(), "src/main.rs"),
            "[[1,1,1,true,true,false],[4294967295,1,0,false,false,false]]",
        )]))
        .unwrap();
        let bounds = Bounds {
            folder: work.path(),
            outside: &BTreeSet::new(),
            macros: &BTreeSet::new(),
            lines: 3,
        };
        let error = export_lines(&json, &bounds, &mut Ends::new(work.path()), None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the llvm-cov export has more than LINES_BUDGET (3) lines"
        );
    }

    /// An LLVM archive with a bad gzip CRC, or bytes after its gzip, is left
    /// out with a note.
    #[test]
    fn llvm_archive_that_does_not_read_to_its_end_is_left_out() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, lines) = rust_worker(work.path());
        let good = lines(&[(1, 1)]);
        let files: &[(&str, &[u8])] = &[
            ("./last.json", good.as_bytes()),
            ("./total.json", good.as_bytes()),
        ];
        let mut bad_crc = targz(files);
        let crc = bad_crc.len() - 8;
        bad_crc[crc] ^= 0xff;
        assert_eq!(host.add(&[archive(1, &bad_crc)]), None);
        assert_eq!(
            host.note(),
            Some(
                "archive 1: its tar.gz does not read: corrupt gzip stream does not have a matching checksum"
            )
        );
        let mut two = targz(files);
        two.extend_from_slice(&targz(files));
        assert_eq!(host.add(&[archive(2, &two)]), None);
        let note = host.note().unwrap();
        assert!(note.contains("bytes after its gzip stream"), "{note}");
        assert_eq!(host.taken(), 2);
        let snapshot = host.add(&[archive(3, &targz(files))]);
        assert_eq!(snapshot.unwrap().last["src/main.rs"], [1]);
    }

    #[test]
    fn llvm_lines_of_no_export_is_an_error_and_of_no_file_is_empty() {
        for export in ["", "not json", r#"{"data":[]}"#] {
            assert!(llvm_lines(export, Path::new("/w")).is_err(), "{export}");
        }
        let empty = llvm_lines(r#"{"data":[{"files":[]}]}"#, Path::new("/w")).unwrap();
        assert!(empty.is_empty());
    }

    /// A tar.gz of `(name, content)` files, as the VM makes it.
    fn targz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (name, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, *content).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// An archive of the manifest, with its bytes.
    fn archive(seq: u64, bytes: &[u8]) -> (Archive, Vec<u8>) {
        let archive = Archive {
            seq,
            path: format!("/run/.iii-fx/coverage-out/{seq}.tar.gz"),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        };
        (archive, bytes.to_vec())
    }

    /// The next archive of the host, a tar.gz of `files`.
    fn next(host: &HostCoverage, files: &[(&str, &[u8])]) -> Vec<(Archive, Vec<u8>)> {
        vec![archive(host.taken() + 1, &targz(files))]
    }

    /// Two summaries in one `add`. In the second one, the lines of `x.ts` are
    /// not known: no line of it ran, also not the ones of the first summary.
    #[test]
    fn a_file_with_unknown_lines_has_no_line_that_ran() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("host");
        let mut host = HostCoverage::new(Tool::V8, work.path(), &folder).unwrap();
        let summary = |seq, x_ran| {
            let y = r#"{"lines":1,"ran":1,"partly":[],"not_run":[]}"#;
            let x = format!(r#"{{"lines":2,"ran":{x_ran},"partly":[],"not_run":[]}}"#);
            let last = if x_ran == 0 { "" } else { r#""x.ts":[1,2],"# };
            let text =
                format!(r#"{{"last":{{{last}"y.ts":[1]}},"total":{{"x.ts":{x},"y.ts":{y}}}}}"#);
            archive(seq, text.as_bytes())
        };
        let snapshot = host.add(&[summary(1, 2), summary(2, 0)]).unwrap();
        assert!(snapshot.total["x.ts"].unknown());
        assert_eq!(snapshot.last.keys().collect::<Vec<_>>(), ["y.ts"]);
    }

    /// The archive of a Rust snapshot, with `files` as `(name, text)`.
    fn exports(seq: u64, files: &[(&str, &str)]) -> (Archive, Vec<u8>) {
        let files: Vec<(&str, &[u8])> = files.iter().map(|(n, t)| (*n, t.as_bytes())).collect();
        archive(seq, &targz(&files))
    }

    /// A worker with a `src/main.rs` of three lines of code, and the export
    /// of its segments with the count of each line of `counts`.
    fn rust_worker(work: &Path) -> (HostCoverage, impl Fn(&[(u32, u64)]) -> String) {
        let folder = work.join("worker");
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(
            folder.join("src/main.rs"),
            "fn main() {\n    a();\n    b();\n}\n",
        )
        .unwrap();
        let host = HostCoverage::new(Tool::Llvm, &folder, &work.join("data")).unwrap();
        // As a JSON string, without its quotes.
        let file = serde_json::to_string(&format!("{}/src/main.rs", folder.display())).unwrap();
        let file = file[1..file.len() - 1].to_string();
        let lines = move |counts: &[(u32, u64)]| {
            let segments: Vec<String> = counts
                .iter()
                .map(|(n, c)| format!("[{n},1,{c},true,true,false],[{n},99,0,false,false,false]"))
                .collect();
            export(&[(&file, &format!("[{}]", segments.join(",")))])
        };
        (host, lines)
    }

    /// A Rust snapshot is the `last` of the exports of the archives since the
    /// last good snapshot, a line run in one of them, and the newest total.
    /// A raw profile that LLVM rejected in the VM is a note.
    #[test]
    fn llvm_last_is_the_union_of_the_pending_exports_and_total_the_newest() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, lines) = rust_worker(work.path());
        let first = host
            .add(&[exports(
                1,
                &[
                    ("./last.json", &lines(&[(1, 1), (2, 0), (3, 0)])),
                    ("./total.json", &lines(&[(1, 1), (2, 0), (3, 0)])),
                    ("./notes", ""),
                ],
            )])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(first.last["src/main.rs"], [1]);
        assert_eq!(first.total["src/main.rs"].ran, 1);
        assert_eq!(host.note(), None);
        // Each raw profile of archive 2 was rejected.
        let rejected = "its raw profile worker.profraw is left out: llvm-profdata merge failed: \
                        worker.profraw: malformed";
        assert_eq!(
            host.add(&[exports(2, &[("./notes", &format!("{rejected}\n"))])]),
            None
        );
        assert_eq!(host.note(), Some(format!("archive 2: {rejected}").as_str()));
        assert_eq!(host.taken(), 2);
        // Two archives in one manifest: line 2 ran in one, line 3 in the other.
        let both = host
            .add(&[
                exports(
                    3,
                    &[
                        ("./last.json", &lines(&[(1, 0), (2, 1), (3, 0)])),
                        ("./total.json", &lines(&[(1, 1), (2, 1), (3, 0)])),
                        ("./notes", &format!("{rejected}\n")),
                    ],
                ),
                exports(
                    4,
                    &[
                        ("./last.json", &lines(&[(1, 0), (2, 0), (3, 2)])),
                        ("./total.json", &lines(&[(1, 1), (2, 1), (3, 2)])),
                        ("./notes", ""),
                    ],
                ),
            ])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(both.last["src/main.rs"], [2, 3]);
        assert_eq!(both.total["src/main.rs"].ran, 3);
        assert_eq!(host.note(), Some(format!("archive 3: {rejected}").as_str()));
        assert_eq!(host.taken(), 4);
        // A cut read of 6 after a good 5: 5 stays pending, and the next
        // snapshot has 5 and 6.
        let five = exports(
            5,
            &[
                ("./last.json", &lines(&[(1, 0), (2, 3), (3, 0)])),
                ("./total.json", &lines(&[(1, 1), (2, 4), (3, 2)])),
            ],
        );
        let six = exports(
            6,
            &[
                ("./last.json", &lines(&[(1, 1), (2, 0), (3, 0)])),
                ("./total.json", &lines(&[(1, 2), (2, 4), (3, 2)])),
            ],
        );
        let cut = (six.0.clone(), six.1[..10].to_vec());
        assert_eq!(host.add(&[five.clone(), cut]), None);
        assert_eq!(host.taken(), 5);
        let again = host
            .add(&[five, six])
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(again.last["src/main.rs"], [1, 2]);
        assert!(host.exports.is_none());
    }

    /// Each call of `with` ran in the first step, and in no other one.
    #[test]
    fn llvm_has_the_calls_of_each_step_that_did_not_run() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = rust_worker(work.path());
        let main = work.path().join("worker/src/main.rs");
        let code = include_str!("../tests/fixtures/llvm-calls/one_line.rs");
        fs::write(&main, code).unwrap();
        let counts = include_str!("../tests/fixtures/llvm-calls/one_line.json");
        let counts: Value = serde_json::from_str(counts).unwrap();
        let run = |name: &str| export(&[(main.to_str().unwrap(), &counts[name].to_string())]);
        for rustc in ["1.97.1", "1.100.1"] {
            let (on, off) = (run(&format!("{rustc} on")), run(&format!("{rustc} off")));
            let seq = host.taken();
            let step = |n, last| exports(seq + n, &[("./last.json", last), ("./total.json", &on)]);
            let mut calls = |archives: &[_]| {
                let snapshot = host.add(archives).expect("a snapshot");
                let with = |calls: Option<&Vec<NotCalled>>| {
                    let calls = calls.into_iter().flatten();
                    calls.filter(|call| call.name.starts_with(".with")).count()
                };
                let total = snapshot.total.get("src/main.rs");
                assert_eq!(with(total.map(|total| &total.not_called)), 0);
                let last = snapshot.not_called.get("src/main.rs");
                for call in last.into_iter().flatten() {
                    assert!(snapshot.last["src/main.rs"].contains(&call.line));
                }
                with(last)
            };
            assert_eq!(calls(&[step(1, &on)]), 0, "{rustc}");
            assert_eq!(calls(&[step(2, &off)]), 18, "{rustc}");
            // Two parts of one step.
            assert_eq!(calls(&[step(3, &off), step(4, &on)]), 0, "{rustc}");
            assert_eq!(calls(&[step(5, &off), step(6, &off)]), 18, "{rustc}");
        }
    }

    /// For `.addr()` alone on a line the counts have only the end of a part, or nothing. For `)?;` they
    /// have only the count of the error.
    #[test]
    fn llvm_last_has_each_line_of_a_statement_that_ran() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = rust_worker(work.path());
        let main = work.path().join("worker/src/main.rs");
        fs::write(&main, include_str!("../tests/fixtures/llvm-calls/chain.rs")).unwrap();
        let counts = include_str!("../tests/fixtures/llvm-calls/chain.json");
        let counts: Value = serde_json::from_str(counts).unwrap();
        for rustc in ["1.97.1", "1.100.1"] {
            let run = |name: &str| {
                let counts = &counts[format!("{rustc} {name}")];
                export(&[(main.to_str().unwrap(), &counts.to_string())])
            };
            let mut lines_of = |name: &str| {
                let (last, total) = (run(name), run("ok"));
                let files = [("./last.json", &*last), ("./total.json", &*total)];
                let archive = exports(host.taken() + 1, &files);
                let snapshot = host.add(&[archive]).expect("a snapshot");
                let last = snapshot.last["src/main.rs"].iter();
                // The ones of `chain`.
                last.copied()
                    .filter(|n| (17..=28).contains(n))
                    .collect::<Vec<u32>>()
            };
            assert_eq!(lines_of("no"), [0; 0], "{rustc}");
            assert_eq!(lines_of("fails"), [17, 18, 19, 20, 21, 22, 28], "{rustc}");
            assert_eq!(lines_of("ok"), (17..=28).collect::<Vec<_>>(), "{rustc}");
        }
    }

    /// An archive with no export, a `last.json` with no `total.json`, an
    /// export that is not JSON, or no tar.gz: it is left out with a note.
    #[test]
    fn llvm_archive_with_no_good_export_is_left_out_with_a_note() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, lines) = rust_worker(work.path());
        let good = lines(&[(1, 1)]);
        for (archive, note) in [
            (
                exports(1, &[("./notes", "")]),
                "archive 1 has no raw profile",
            ),
            (
                exports(2, &[("./last.json", &good)]),
                "archive 2 has a last.json and no total.json",
            ),
            (
                exports(3, &[("./last.json", "{"), ("./total.json", &good)]),
                "archive 3: the llvm-cov export is not JSON",
            ),
            (
                archive(4, b"not a tar"),
                "archive 4: its tar.gz does not read",
            ),
        ] {
            assert_eq!(host.add(&[archive]), None);
            let got = host.note().unwrap();
            assert!(got.starts_with(note), "{got}");
        }
        assert_eq!(host.taken(), 4);
        let snapshot = host.add(&[exports(
            5,
            &[("./last.json", &good), ("./total.json", &good)],
        )]);
        assert_eq!(snapshot.unwrap().last["src/main.rs"], [1]);
    }

    /// An entry that the host does not read is skipped, not kept: only its
    /// decoded bytes count toward the budget.
    #[test]
    fn llvm_archive_skips_an_entry_that_it_does_not_read() {
        let work = tempfile::tempdir().unwrap();
        let (host, lines) = rust_worker(work.path());
        let good = lines(&[(1, 1)]);
        let big = vec![b'x'; 4 << 20];
        let bytes = targz(&[
            ("./big.bin", &big),
            ("./last.json", good.as_bytes()),
            ("./total.json", good.as_bytes()),
            ("./notes", b""),
        ]);
        let bounds = Bounds {
            folder: &host.folder,
            outside: &host.outside,
            macros: &BTreeSet::new(),
            lines: LINES_BUDGET,
        };
        let read = read_exports(&bytes, 5 << 20, &bounds, &mut Asked::default()).unwrap();
        assert_eq!(read.last.unwrap()["src/main.rs"][&1], [1]);
        assert_eq!(read.total.unwrap()["src/main.rs"][&1], [1]);
        let over = read_exports(&bytes, 1 << 20, &bounds, &mut Asked::default()).unwrap_err();
        assert!(over.contains("ARCHIVE_BUDGET"), "{over}");
    }

    /// An archive that decodes to more than the budget is left out with a
    /// note, and taken: the next snapshot does not read it again.
    #[test]
    fn llvm_archive_over_the_budget_is_left_out_with_a_note() {
        assert_eq!(ARCHIVE_BUDGET, 64 * 1024 * 1024);
        let work = tempfile::tempdir().unwrap();
        let (mut host, lines) = rust_worker(work.path());
        host.budget = 64 * 1024;
        let good = lines(&[(1, 1)]);
        // Valid JSON: the spaces after it are white space.
        let long = format!("{good}{}", " ".repeat(100 * 1024));
        let archive = exports(1, &[("./last.json", &long), ("./total.json", &good)]);
        assert_eq!(host.add(&[archive]), None);
        assert_eq!(
            host.note(),
            Some("archive 1: its tar.gz decodes to more than ARCHIVE_BUDGET (65536 bytes)")
        );
        assert_eq!(host.taken(), 1);
        let snapshot = host.add(&[exports(
            2,
            &[("./last.json", &good), ("./total.json", &good)],
        )]);
        assert_eq!(snapshot.unwrap().last["src/main.rs"], [1]);
    }

    /// The names come from the VM: the host reads no file out of the worker folder for them.
    #[test]
    fn v8_summary_naming_a_file_out_of_the_folder_is_rejected() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("a/w");
        fs::create_dir_all(folder.join("src")).unwrap();
        let code = "send(\"secret\")\n";
        fs::write(work.path().join("outside.js"), code).unwrap();
        fs::write(folder.join("src/main.js"), code).unwrap();
        let mut host = HostCoverage::new(Tool::V8, &folder, &work.path().join("data")).unwrap();
        let summary = |name: &str| {
            let total = r#"{"lines":1,"ran":1,"partly":[],"not_run":[]}"#;
            let off = "[[1,1,4294967295]]";
            let name = serde_json::to_string(name).unwrap();
            // Of the files since the start, and of the ones since the last summary.
            [
                format!(r#"{{"last":{{}},"total":{{{name}:{total}}},"off":{{{name}:{off}}}}}"#),
                format!(r#"{{"last":{{}},"total":{{}},"last_off":{{{name}:{off}}}}}"#),
            ]
        };
        let absolute = work.path().join("outside.js").display().to_string();
        let names = ["../../outside.js", "src/../../../outside.js", &absolute];
        for (seq, text) in (1..).zip(names.into_iter().flat_map(summary)) {
            let name = &text;
            assert_eq!(host.add(&[archive(seq, text.as_bytes())]), None, "{name}");
            let note = host.note().unwrap();
            let start = format!("archive {seq}: the summary names ");
            assert!(
                note.starts_with(&start) && !note.contains("secret"),
                "{note}"
            );
            assert_eq!(host.taken(), seq);
        }
        let [own, _] = summary("src/main.js");
        let own = host.add(&[archive(7, own.as_bytes())]).unwrap();
        assert_eq!(own.total["src/main.js"].not_called.len(), 1);

        // coverage.py writes no `last_off`: a worker can.
        let data = work.path().join("python");
        let mut host = HostCoverage::new(Tool::CoveragePy, &folder, &data).unwrap();
        let [_, text] = summary(&absolute);
        assert_eq!(host.add(&[archive(1, text.as_bytes())]), None);
        let note = host.note().unwrap();
        assert!(note.starts_with("archive 1: the summary names "), "{note}");
    }

    /// V8 summaries: `add` skips the archives it took, stops at one whose bytes
    /// are not the ones of the manifest, and gives the `last` of every summary
    /// since the last good snapshot, with the newest total.
    #[test]
    fn add_takes_the_new_archives_and_stops_at_a_bad_one() {
        let work = tempfile::tempdir().unwrap();
        let data = work.path().join("data");
        let mut host = HostCoverage::new(Tool::V8, work.path(), &data).unwrap();
        let summary = |last: &str, ran: u32| {
            format!(
                r#"{{"last":{{"main.js":{last}}},"total":{{"main.js":{{"lines":4,"ran":{ran},"partly":[],"not_run":[]}}}}}}"#
            )
            .into_bytes()
        };
        let one = archive(1, &summary("[1]", 1));
        let two = archive(2, &summary("[2,3]", 3));
        let three = archive(3, &summary("[3,4]", 4));
        assert_eq!(
            host.add(std::slice::from_ref(&one)).unwrap().last["main.js"],
            [1]
        );
        assert_eq!(host.taken(), 1);
        // A cut read of 2: nothing of 2 or 3 is taken.
        let cut = (two.0.clone(), two.1[..10].to_vec());
        assert_eq!(host.add(&[one.clone(), cut, three.clone()]), None);
        let note = host.note().unwrap();
        assert!(
            note.starts_with("archive 2: 10 bytes, the manifest says"),
            "{note}"
        );
        assert_eq!(host.taken(), 1);
        let mut other = two.clone();
        other.1[2] = b'X';
        assert_eq!(host.add(&[other]), None);
        assert!(host.note().unwrap().contains("sha256"), "{:?}", host.note());
        // The read again: 2 and 3 are one snapshot.
        let snapshot = host.add(&[one, two, three]).unwrap();
        assert_eq!(snapshot.last["main.js"], [2, 3, 4]);
        assert_eq!(snapshot.total["main.js"].ran, 4);
        assert_eq!(host.taken(), 3);
        assert_eq!(host.note(), None);
        // A summary that is no JSON is left out, with a note.
        assert_eq!(host.add(&[archive(4, b"{")]), None);
        assert!(
            host.note()
                .unwrap()
                .starts_with("archive 4: no summary JSON")
        );
        assert_eq!(host.taken(), 4);
        assert_eq!(host.add(&[]), None);
        assert_eq!(
            host.note(),
            Some("no new data since the last good snapshot")
        );
    }

    /// The archives after the one of the mark have the lines after it, also when a read fails
    /// between them.
    #[test]
    fn the_lines_after_a_mark_are_the_ones_of_the_later_archives() {
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("main.js"), "1\n2\n3\n4\n").unwrap();
        let data = work.path().join("data");
        let mut host = HostCoverage::new(Tool::V8, work.path(), &data).unwrap();
        let summary = |seq, last: &str| {
            let json = format!(
                r#"{{"last":{{"main.js":{last}}},"total":{{"main.js":{{"lines":4,"ran":4,"partly":[],"not_run":[]}}}}}}"#
            );
            archive(seq, json.as_bytes())
        };
        let manifest = |archives: &[&(Archive, Vec<u8>)]| {
            let archives = archives
                .iter()
                .map(|(archive, _)| archive.clone())
                .collect();
            serde_json::to_string(&crate::Manifest { archives }).unwrap()
        };
        let after = |host: &HostCoverage| host.after().map(|after| after["main.js"].clone());
        let (one, two, three) = (summary(1, "[1]"), summary(2, "[2,3]"), summary(3, "[3,4]"));
        assert!(!host.mark("no manifest"));
        assert!(host.mark(&manifest(&[&one])));
        let mut cut = three.clone();
        cut.1.pop();
        assert_eq!(host.add(&[one, two, cut]), None);
        assert_eq!(after(&host), None);
        let snapshot = host.add(&[three]).unwrap();
        assert_eq!(snapshot.last["main.js"], [1, 2, 3, 4]);
        assert_eq!(after(&host), Some(vec![2, 3, 4]));
        host.add(&[summary(4, "[1]")]).unwrap();
        assert_eq!(after(&host), None);
        // LLVM: the archive says it. Line 3 has a count in the part, and none in the step.
        let rust = work.path().join("rust");
        let (mut host, lines) = rust_worker(&rust);
        let all = lines(&[(1, 1), (2, 1), (3, 0)]);
        let part = lines(&[(1, 0), (2, 1), (3, 1)]);
        let files = [
            ("./last.json", &all[..]),
            ("./total.json", &all),
            ("./after.json", &part),
        ];
        assert!(host.mark(""));
        let snapshot = host.add(&[exports(1, &files)]).unwrap();
        assert_eq!(snapshot.last["src/main.rs"], [1, 2]);
        assert_eq!(host.after().unwrap()["src/main.rs"], [2]);
        host.add(&[exports(2, &files[..2])]).unwrap();
        assert_eq!(host.after(), None);
    }

    #[cfg(unix)]
    #[test]
    fn go_add_runs_covdata_and_sums_the_counters() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("worker");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("main.go"),
            "package main\n\nfunc main() {\n\ta()\n}\n",
        )
        .unwrap();
        // go: writes the profile of the counters file of the snapshot to -o.
        let go = work.path().join("go");
        script(
            &go,
            "for a; do case $a in -i=*) in=${a#-i=};; -o=*) out=${a#-o=};; esac; done\n\
             printf 'mode: atomic\\nm/main.go:3.13,5.2 1 %s\\n' \"$(cat \"$in/covcounters.x\")\" > \"$out\"\n",
        );
        let mut host = HostCoverage::from_parts(
            Tool::GoCover,
            &folder,
            &work.path().join("data"),
            go,
            "m".to_string(),
        )
        .unwrap();
        let first = host
            .add(&next(&host, &[("./covcounters.x", b"0")]))
            .unwrap();
        assert_eq!(first.last["main.go"], Vec::<u32>::new());
        assert_eq!(first.total["main.go"].not_run.len(), 2);
        let second = host
            .add(&next(&host, &[("./covcounters.x", b"2")]))
            .unwrap();
        assert_eq!(second.last["main.go"], [3, 4, 5]);
        assert_eq!(second.total["main.go"].ran, 2);
        assert_eq!(host.go_totals.values().copied().collect::<Vec<_>>(), [2]);
    }

    /// The host cannot read an archive: a tool does not start, a signal stops
    /// it, or the folder of the archive cannot be made. The archive
    /// is not taken, nothing of it stays on the host, and the same archive is
    /// read again with success.
    #[cfg(unix)]
    #[test]
    fn add_keeps_an_archive_that_the_host_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("worker");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("main.go"), "package main\n\nfunc main() {\n}\n").unwrap();
        let data = work.path().join("data");
        let mut host = HostCoverage::from_parts(
            Tool::GoCover,
            &folder,
            &data,
            work.path().join("no-go"),
            "m".to_string(),
        )
        .unwrap();
        let archives = next(&host, &[("./covcounters.x", b"3.13,4.2 1 1")]);
        assert_eq!(host.add(&archives), None);
        let note = host.note().unwrap();
        assert!(note.starts_with("archive 1: cannot run go: "), "{note}");
        assert!(
            note.ends_with("it stays in the VM for the next snapshot"),
            "{note}"
        );
        assert_eq!(host.taken(), 0);
        assert!(!data.join("s1").exists());
        // A signal stops go.
        let go = work.path().join("go");
        script(&go, "kill -9 $$\n");
        host.program = go.clone();
        assert_eq!(host.add(&archives), None);
        let note = host.note().unwrap();
        assert!(note.contains("a signal stopped go tool covdata"), "{note}");
        assert_eq!(host.taken(), 0);
        script(
            &go,
            "for a; do case $a in -i=*) in=${a#-i=};; -o=*) out=${a#-o=};; esac; done\n\
             printf 'mode: atomic\\nm/main.go:%s\\n' \"$(cat \"$in/covcounters.x\")\" > \"$out\"\n",
        );
        host.program = go;
        let snapshot = host
            .add(&archives)
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(snapshot.last["main.go"], [3, 4]);
        assert_eq!(host.taken(), 1);

        // The folder of the archive cannot be made.
        let data = work.path().join("data");
        fs::set_permissions(&data, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::create_dir(data.join("probe")).is_ok() {
            // root makes folders anywhere: no failure to see.
            fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let archives = next(&host, &[("./covcounters.x", b"3.13,4.2 1 1")]);
        let added = host.add(&archives);
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(added, None);
        let note = host.note().unwrap();
        assert!(note.contains("cannot unpack it in"), "{note}");
        assert_eq!(host.taken(), 1);
        assert!(host.add(&archives).is_some(), "{:?}", host.note());
        assert_eq!(host.taken(), 2);
    }

    /// A file whose lines the summary in the VM does not know: the check warns of it.
    #[test]
    fn a_note_of_the_v8_summary_is_a_part_that_is_lost() {
        let work = tempfile::tempdir().unwrap();
        let mut host = HostCoverage::new(Tool::V8, work.path(), &work.path().join("host")).unwrap();
        let first = br#"{"last": {"a.ts": [1]}, "total": {}, "notes": ["b.ts: no map"]}"#;
        let snapshot = host.add(&[archive(1, first)]).unwrap();
        assert_eq!(snapshot.last["a.ts"], [1]);
        assert_eq!(host.lost(), Some("b.ts: no map"));
        host.add(&[archive(2, br#"{"last": {}, "total": {}}"#)])
            .unwrap();
        assert_eq!(host.lost(), None);
    }

    #[test]
    fn add_of_an_archive_that_is_no_tar_gives_a_note() {
        let work = tempfile::tempdir().unwrap();
        let mut host = HostCoverage::from_parts(
            Tool::GoCover,
            work.path(),
            &work.path().join("data"),
            work.path().join("no-go"),
            "m".to_string(),
        )
        .unwrap();
        assert_eq!(host.add(&[archive(1, b"not a tar")]), None);
        assert!(
            host.note().unwrap().starts_with("archive 1: "),
            "{:?}",
            host.note()
        );
        assert_eq!(host.taken(), 1);
    }

    #[test]
    fn new_refuses_a_go_worker_with_no_go_mod() {
        let work = tempfile::tempdir().unwrap();
        let data = work.path().join("data");
        // Rust needs no tool and no binary on the host.
        for tool in [Tool::V8, Tool::CoveragePy, Tool::Llvm] {
            assert!(
                HostCoverage::new(tool, work.path(), &data).is_ok(),
                "{tool}"
            );
        }
        assert!(HostCoverage::new(Tool::GoCover, work.path(), &data).is_err());
        fs::write(
            work.path().join("go.mod"),
            "// x\nmodule example.com/w\n\ngo 1.24\n",
        )
        .unwrap();
        let host = HostCoverage::new(Tool::GoCover, work.path(), &data).unwrap();
        assert_eq!(host.module, "example.com/w");
    }

    /// covdata writes no profile for a folder: it stays pending, and the next
    /// good snapshot has its counters, added to the totals once. A folder
    /// that covdata rejects is left out.
    #[cfg(unix)]
    #[test]
    fn go_last_has_the_folders_since_the_last_good_snapshot() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("worker");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("main.go"),
            "package main\n\nfunc main() {\n\ta()\n\tb()\n}\n",
        )
        .unwrap();
        let log = work.path().join("log");
        let silent = work.path().join("silent");
        // go: a profile with the block of each -i folder, in the -o file.
        let go = work.path().join("go");
        script(
            &go,
            &"for a; do case $a in -i=*) in=${a#-i=};; -o=*) out=${a#-o=};; esac; done\n\
              echo \"$in\" >> LOG\n\
              if [ -e SILENT ]; then exit 0; fi\n\
              { echo 'mode: atomic'; IFS=,; for d in $in; do c=$(cat \"$d/covcounters.x\"); \
              if [ \"$c\" = bad ]; then echo 'bad counters' >&2; exit 1; fi; \
              echo \"m/main.go:$c\"; done; } > \"$out\"\n"
                .replace("LOG", &log.display().to_string())
                .replace("SILENT", &silent.display().to_string()),
        );
        let mut host = HostCoverage::from_parts(
            Tool::GoCover,
            &folder,
            &work.path().join("data"),
            go,
            "m".to_string(),
        )
        .unwrap();
        let block = |host: &HostCoverage, b: &[u8]| next(host, &[("./covcounters.x", b)]);
        let first = host.add(&block(&host, b"3.13,6.2 1 0")).unwrap();
        assert_eq!(first.last["main.go"], Vec::<u32>::new());
        // s2: covdata writes no profile. s3 reads s2 and s3 together.
        fs::write(&silent, "").unwrap();
        assert_eq!(host.add(&block(&host, b"4.2,4.5 1 2")), None);
        assert!(host.note().unwrap().starts_with("go tool covdata wrote no"));
        fs::remove_file(&silent).unwrap();
        let third = host
            .add(&block(&host, b"5.2,5.5 1 1"))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(third.last["main.go"], [4, 5]);
        let data = work.path().join("data");
        let dir = |n: u32| format!("{}/s{n}", data.display());
        let log_ends = |end: String| {
            let log = fs::read_to_string(&log).unwrap();
            assert!(log.ends_with(&end), "{log}");
        };
        log_ends(format!("{}\n{},{}\n", dir(3), dir(2), dir(3)));
        // s4: no profile again; an add with no new archive reads it again.
        fs::write(&silent, "").unwrap();
        assert_eq!(host.add(&block(&host, b"3.13,3.20 1 1")), None);
        fs::remove_file(&silent).unwrap();
        let again = host.add(&[]).unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(again.last["main.go"], [3]);
        log_ends(format!("{}\n{}\n{}\n", dir(4), dir(4), dir(4)));
        // s5: covdata rejects it; it is left out.
        assert_eq!(host.add(&block(&host, b"bad")), None);
        assert_eq!(host.note(), Some("go tool covdata failed: bad counters"));
        assert!(host.pending.is_empty());
        assert_eq!(
            host.go_totals.values().copied().collect::<Vec<_>>(),
            [1, 0, 2, 1]
        );
        let sixth = host.add(&block(&host, b"4.2,4.5 1 1")).unwrap();
        assert_eq!(sixth.last["main.go"], [4]);
    }
}
