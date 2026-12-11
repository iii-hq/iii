// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The host side of the coverage: it checks the archives that the snapshots
//! left in the VM, and reads them. V8 and coverage.py made their summary in
//! the VM; Go and Rust give their raw data, read on the host with the tools of
//! the language.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::snapshot::{Lines, Snapshot, py_splitlines, py_strip, result, source_lines};
use crate::{Archive, Tool, llvm_tools};

/// The Go counters since the start: `(file, span)` to the sum of its counts.
pub type GoTotals = BTreeMap<(String, String), u64>;

/// Takes the archives of the snapshots of one worker, in order, and gives one
/// [`Snapshot`] for each good snapshot (`HostCoverage` of validate.py, for
/// all four tools). It keeps the total since the start.
#[derive(Debug)]
pub struct HostCoverage {
    tool: Tool,
    folder: PathBuf,
    /// The folder of the paths of the coverage map: the worker's folder where
    /// its build ran.
    map_folder: PathBuf,
    dir: PathBuf,
    binary: Option<PathBuf>,
    /// The `go` program (Go), or the LLVM tools folder (Rust).
    program: PathBuf,
    /// The module of the worker's go.mod (Go).
    module: String,
    /// The number of the last archive it took.
    taken: u64,
    /// Go: block to count, since the start.
    go_totals: GoTotals,
    /// Rust: the raw profiles since the start.
    raws: Vec<PathBuf>,
    /// The data of the archives since the last good snapshot (Go: their
    /// folders, Rust: their raw profiles). Each one passed the check of its
    /// tool; the `last` of the next good snapshot has all of them.
    pending: Vec<PathBuf>,
    /// V8, coverage.py: the summaries since the last good snapshot, as one:
    /// each line of their `last`, and the newest total.
    summaries: Option<Snapshot>,
    note: Option<String>,
}

impl HostCoverage {
    /// For the worker in `worker_folder` (the folder of its source, as its
    /// build saw it). `dir` is a folder of the check for the raw data: it is
    /// removed and made again, as validate.py does. `binary` is the Rust
    /// binary that the build made with [`crate::build_additions`]. V8 and
    /// coverage.py need no tool on the host.
    pub fn new(
        tool: Tool,
        worker_folder: &Path,
        dir: &Path,
        binary: Option<PathBuf>,
    ) -> Result<Self> {
        let (program, module) = match tool {
            Tool::GoCover => {
                let go_mod = worker_folder.join("go.mod");
                let text = fs::read_to_string(&go_mod)
                    .with_context(|| format!("cannot read {}", go_mod.display()))?;
                let module = go_module(&text)
                    .with_context(|| format!("{} has no module line", go_mod.display()))?;
                (PathBuf::from("go"), module)
            }
            Tool::Llvm => {
                if binary.is_none() {
                    bail!("the coverage of a Rust worker needs its binary");
                }
                (llvm_tools(worker_folder, None)?, String::new())
            }
            Tool::V8 | Tool::CoveragePy => (PathBuf::new(), String::new()),
        };
        Self::from_parts(tool, worker_folder, dir, binary, program, module)
    }

    /// For a Rust worker in `worker_folder` whose build ran in another place
    /// (the builder VM): the paths of its coverage map are under `map_folder`,
    /// and `llvm_tools` is the LLVM tools folder of the Rust of that build.
    pub fn for_rust_build(
        worker_folder: &Path,
        map_folder: &Path,
        llvm_tools: PathBuf,
        dir: &Path,
        binary: PathBuf,
    ) -> Result<Self> {
        let mut coverage = Self::from_parts(
            Tool::Llvm,
            worker_folder,
            dir,
            Some(binary),
            llvm_tools,
            String::new(),
        )?;
        coverage.map_folder = map_folder.to_path_buf();
        Ok(coverage)
    }

    fn from_parts(
        tool: Tool,
        folder: &Path,
        dir: &Path,
        binary: Option<PathBuf>,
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
            map_folder: folder.to_path_buf(),
            dir: dir.to_path_buf(),
            binary,
            program,
            module,
            taken: 0,
            go_totals: GoTotals::new(),
            raws: Vec::new(),
            pending: Vec::new(),
            summaries: None,
            note: None,
        })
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
    /// error) is left out, with a note, and taken. When the host cannot read
    /// an archive (a write fails, or a tool does not start or a signal stops
    /// it), it is not taken: `add` stops there, as at a bad read. Data that
    /// the tool accepts, and that a later step fails on, stays pending: the
    /// `last` of the next good snapshot has it.
    pub fn add(&mut self, archives: &[(Archive, Vec<u8>)]) -> Option<Snapshot> {
        self.note = None;
        let mut notes = Vec::new();
        let mut stopped = false;
        for (archive, bytes) in archives {
            if archive.seq <= self.taken {
                continue;
            }
            if let Err(why) = check(archive, bytes) {
                notes.push(format!(
                    "archive {}: {why}; it stays in the VM for the next snapshot",
                    archive.seq
                ));
                stopped = true;
                break;
            }
            match self.take(archive.seq, bytes, &mut notes) {
                Ok(()) => self.taken = archive.seq,
                Err(Failure::Rejected(note)) => {
                    self.taken = archive.seq;
                    notes.push(note);
                }
                Err(Failure::Host(note)) => {
                    notes.push(format!(
                        "archive {}: {note}; it stays in the VM for the next snapshot",
                        archive.seq
                    ));
                    stopped = true;
                    break;
                }
            }
        }
        let pending = !self.pending.is_empty() || self.summaries.is_some();
        let snapshot = if stopped {
            None
        } else if !pending {
            if notes.is_empty() {
                notes.push("no new data since the last good snapshot".to_string());
            }
            None
        } else {
            let done = match self.tool {
                Tool::GoCover => self.go(),
                Tool::Llvm => self.llvm(),
                Tool::V8 | Tool::CoveragePy => Ok(self.summaries.take().unwrap_or_default()),
            };
            done.map_err(|note| notes.push(note)).ok()
        };
        if !notes.is_empty() {
            self.note = Some(notes.join("; "));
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

    fn source(&self, file: &str) -> Vec<String> {
        read_source(&self.folder, file)
    }

    /// Takes the data of one archive into `pending` (or `summaries`). A part
    /// that the tool rejects gets a note in `notes`.
    fn take(&mut self, seq: u64, bytes: &[u8], notes: &mut Vec<String>) -> Result<(), Failure> {
        if matches!(self.tool, Tool::V8 | Tool::CoveragePy) {
            let summary: Snapshot = serde_json::from_slice(bytes).map_err(|error| {
                Failure::Rejected(format!("archive {seq}: no summary JSON: {error}"))
            })?;
            self.summaries = Some(match self.summaries.take() {
                None => summary,
                Some(mut all) => {
                    for (file, lines) in summary.last {
                        let known = all.last.entry(file).or_default();
                        known.extend(lines);
                        known.sort_unstable();
                        known.dedup();
                    }
                    all.total = summary.total;
                    all
                }
            });
            return Ok(());
        }
        let folder = self.dir.join(format!("s{seq}"));
        let taken = self.take_raw(seq, bytes, &folder, notes);
        if let Err(Failure::Host(_)) = taken {
            // Nothing of it stays on the host: the next `add` unpacks it again.
            let _ = fs::remove_dir_all(&folder);
        }
        taken
    }

    /// Unpacks the raw data of an archive into `folder`, and checks it with
    /// the tool of the language.
    fn take_raw(
        &mut self,
        seq: u64,
        bytes: &[u8],
        folder: &Path,
        notes: &mut Vec<String>,
    ) -> Result<(), Failure> {
        unpack(bytes, folder)
            .map_err(|failure| failure.map(|note| format!("archive {seq}: {note}")))?;
        if self.tool == Tool::GoCover {
            // The counters of the archive are read alone first. A folder
            // that covdata rejects stays out: every later read would fail
            // with it.
            self.textfmt(
                std::slice::from_ref(&folder.to_path_buf()),
                &folder.join("profile.txt"),
            )?;
            self.pending.push(folder.to_path_buf());
            return Ok(());
        }
        let raws = raw_profiles(folder)
            .map_err(|error| Failure::Host(format!("cannot list {}: {error}", folder.display())))?;
        if raws.is_empty() {
            return Err(Failure::Rejected(format!(
                "archive {seq} has no raw profile"
            )));
        }
        // Each raw profile is merged alone first. One that LLVM rejects
        // stays out of the totals, with a note: every later total would fail
        // with it. The others of its archive stay in.
        let last = folder.join("last.profdata");
        let alone = raws.len() == 1;
        let mut good = Vec::new();
        for raw in raws {
            let data = if alone {
                last.clone()
            } else {
                raw.with_extension("profdata")
            };
            match self.merge(std::slice::from_ref(&raw), &data) {
                Ok(()) => good.push(raw),
                Err(Failure::Rejected(note)) => {
                    let name = raw.file_name().unwrap_or_default().to_string_lossy();
                    notes.push(format!(
                        "archive {seq}: its raw profile {name} is left out: {note}"
                    ));
                }
                Err(failure) => return Err(failure),
            }
        }
        if !alone && !good.is_empty() {
            self.merge(&good, &last)?;
        }
        self.raws.extend(good.iter().cloned());
        self.pending.extend(good);
        Ok(())
    }

    /// The Go snapshot of the pending folders: the profile of the check of
    /// the one folder, or else of all of them.
    fn go(&mut self) -> Result<Snapshot, String> {
        let newest = self.pending.last().cloned().unwrap_or_default();
        let mut profile = newest.join("profile.txt");
        if self.pending.len() > 1 || !profile.exists() {
            profile = newest.join("pending.txt");
            let _ = fs::remove_file(&profile);
            self.textfmt(&self.pending, &profile)
                .map_err(Failure::into_note)?;
        }
        let Ok(bytes) = fs::read(&profile) else {
            return Err(format!("go tool covdata wrote no {}", profile.display()));
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // The totals add the counters of the pending folders once, here.
        let (last, total) = go_lines(&text, &self.module, &mut self.go_totals);
        self.pending.clear();
        Ok(result(&last, &total, |file| self.source(file)))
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

    /// The LLVM snapshot of the pending raws.
    fn llvm(&mut self) -> Result<Snapshot, String> {
        let newest = self
            .pending
            .last()
            .and_then(|raw| raw.parent())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let (last, total) = self.last_and_total(&newest).map_err(Failure::into_note)?;
        self.pending.clear();
        Ok(result(&last, &total, |file| self.source(file)))
    }

    /// The lines of `last` (the pending raws: the `last.profdata` of the newest
    /// folder has its raws alone) and of the total since the start.
    fn last_and_total(&self, newest: &Path) -> Result<(Lines, Lines), Failure> {
        let last_data = newest.join("last.profdata");
        if self.pending.iter().any(|raw| raw.parent() != Some(newest)) {
            self.merge(&self.pending, &last_data)?;
        }
        let last = self.export(&last_data)?;
        let total_data = newest.join("total.profdata");
        self.merge(&self.raws, &total_data)?;
        Ok((last, self.export(&total_data)?))
    }

    /// `llvm-profdata merge` of `raws` into `data`.
    fn merge(&self, raws: &[PathBuf], data: &Path) -> Result<(), Failure> {
        let mut command = Command::new(self.program.join("llvm-profdata"));
        command
            .args(["merge", "-sparse"])
            .args(raws)
            .arg("-o")
            .arg(data);
        run_tool(&mut command, "llvm-profdata", "merge").map(drop)
    }

    /// The lines of the worker's files in the `llvm-cov export` of `data`.
    fn export(&self, data: &Path) -> Result<Lines, Failure> {
        let binary = self
            .binary
            .as_ref()
            .ok_or_else(|| Failure::Host("no binary to export".to_string()))?;
        let mut command = Command::new(self.program.join("llvm-cov"));
        command
            .args(["export", "-format=text"])
            .arg(format!("-instr-profile={}", data.display()))
            .arg(binary);
        let stdout = run_tool(&mut command, "llvm-cov", "export")?;
        llvm_lines(&String::from_utf8_lossy(&stdout), &self.map_folder)
            .map_err(|error| Failure::Rejected(format!("{error:#}")))
    }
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

/// Runs `<tool> <step> ...`: its stdout, or a failure. A tool that does not
/// start, or that a signal stops, is a failure of the host; one that exits
/// with an error rejects its input.
fn run_tool(command: &mut Command, tool: &str, step: &str) -> Result<Vec<u8>, Failure> {
    let out = command
        .output()
        .map_err(|error| Failure::Host(format!("cannot run {tool}: {error}")))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let stderr = short(&out.stderr);
    if out.status.code().is_none() {
        return Err(Failure::Host(format!(
            "a signal stopped {tool} {step}: {stderr}"
        )));
    }
    Err(Failure::Rejected(format!("{tool} {step} failed: {stderr}")))
}

/// The raw LLVM profiles of a folder, sorted.
fn raw_profiles(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut raws = Vec::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "profraw") && path.is_file() {
            raws.push(path);
        }
    }
    raws.sort();
    Ok(raws)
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

/// The start of the stderr of a tool, for a note.
fn short(stderr: &[u8]) -> String {
    py_strip(&String::from_utf8_lossy(stderr))
        .chars()
        .take(200)
        .collect()
}

/// The lines of a file of the worker, or none when it is not there.
fn read_source(folder: &Path, file: &str) -> Vec<String> {
    match fs::read(folder.join(file)) {
        Ok(bytes) => source_lines(&String::from_utf8_lossy(&bytes)),
        Err(_) => Vec::new(),
    }
}

/// Unpacks the tar.gz of an archive into `folder`: the files and the folders
/// only, inside `folder`. It reads the whole archive in memory first: a tar.gz
/// that does not read is rejected. Then a failure is the host's.
fn unpack(bytes: &[u8], folder: &Path) -> Result<(), Failure> {
    let reader = || -> Box<dyn Read + '_> {
        if bytes.starts_with(&[0x1f, 0x8b]) {
            Box::new(flate2::read::GzDecoder::new(bytes))
        } else {
            Box::new(bytes)
        }
    };
    read_all(tar::Archive::new(reader()))
        .map_err(|error| Failure::Rejected(format!("its tar.gz does not read: {error}")))?;
    write_all(tar::Archive::new(reader()), folder).map_err(|error| {
        Failure::Host(format!("cannot unpack it in {}: {error}", folder.display()))
    })
}

fn read_all(mut tar: tar::Archive<Box<dyn Read + '_>>) -> std::io::Result<()> {
    for entry in tar.entries()? {
        std::io::copy(&mut entry?, &mut std::io::sink())?;
    }
    Ok(())
}

fn write_all(mut tar: tar::Archive<Box<dyn Read + '_>>, folder: &Path) -> std::io::Result<()> {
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
/// relative to the module; the file of the coverage build is left out.
pub fn go_lines(profile: &str, module: &str, totals: &mut GoTotals) -> (Lines, Lines) {
    let prefix = format!("{module}/");
    let mut last = Lines::new();
    for line in py_splitlines(profile).into_iter().skip(1) {
        let Some((file, span, count)) = go_block(line, &prefix) else {
            continue;
        };
        let Some((first, end)) = go_span(&span) else {
            continue;
        };
        *totals.entry((file.clone(), span)).or_insert(0) += count;
        for n in first..=end {
            last.entry(file.clone())
                .or_default()
                .entry(n)
                .or_default()
                .push(count);
        }
    }
    let mut total = Lines::new();
    for ((file, span), &count) in totals.iter() {
        let Some((first, end)) = go_span(span) else {
            continue;
        };
        for n in first..=end {
            total
                .entry(file.clone())
                .or_default()
                .entry(n)
                .or_default()
                .push(count);
        }
    }
    (last, total)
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
    let file = file.strip_prefix(prefix).unwrap_or(file);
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
/// with no segment of its own, gets the count of the segment before it. An
/// export that is not JSON, or has no `data[0].files`, is an error; one with
/// no file is no error.
pub fn llvm_lines(export: &str, folder: &Path) -> Result<Lines> {
    let mut out = Lines::new();
    let json: Value = serde_json::from_str(export).context("the llvm-cov export is not JSON")?;
    let files = json
        .get("data")
        .and_then(|data| data.get(0))
        .and_then(|data| data.get("files"))
        .and_then(Value::as_array)
        .context("the llvm-cov export has no data[0].files")?;
    // As Python's str(Path): no trailing slash.
    let folder: PathBuf = folder.components().collect();
    let prefix = format!("{}/", folder.display());
    for entry in files {
        let Some(file) = entry
            .get("filename")
            .and_then(Value::as_str)
            .and_then(|name| name.strip_prefix(&prefix))
        else {
            continue;
        };
        let lines = out.entry(file.to_string()).or_default();
        let segments: Vec<Segment> = entry
            .get("segments")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(segment).collect())
            .unwrap_or_default();
        for &(line, _, count, has_count, _, gap) in &segments {
            if has_count && !gap {
                lines.entry(line).or_default().push(count);
            }
        }
        let mut sorted = segments;
        sorted.sort();
        for (i, &(line, _, count, has_count, _, gap)) in sorted.iter().enumerate() {
            let stop = sorted.get(i + 1).map_or(line, |next| next.0);
            if has_count && !gap {
                for n in line.saturating_add(1)..stop {
                    lines.entry(n).or_insert_with(|| vec![count]);
                }
            }
        }
    }
    Ok(out)
}

/// `(line, column, count, has count, region entry, gap)`.
type Segment = (u32, u64, u64, bool, bool, bool);

fn segment(value: &Value) -> Option<Segment> {
    let list = value.as_array()?;
    if list.len() != 6 {
        return None;
    }
    Some((
        u32::try_from(list[0].as_u64()?).ok()?,
        list[1].as_u64()?,
        list[2].as_u64()?,
        list[3].as_bool()?,
        list[4].as_bool()?,
        list[5].as_bool()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut totals = GoTotals::new();
        let (last, total) = go_lines(PROFILE_1, "example.com/w", &mut totals);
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
        let mut totals = GoTotals::new();
        go_lines(PROFILE_1, "example.com/w", &mut totals);
        let (last, total) = go_lines(PROFILE_2, "example.com/w", &mut totals);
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
        let (last, _) = go_lines(profile, "m", &mut GoTotals::new());
        assert_eq!(counts(&last, "a.go"), [(2, vec![1, 0])]);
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
        let json = export(&[
            (
                "/w/src/main.rs",
                "[[1,1,1,true,true,false],[3,5,0,true,true,false],[3,9,1,true,false,false],[5,2,0,false,false,false],[7,1,4,true,true,true],[8,1,0,false,false,false]]",
            ),
            ("/elsewhere/lib.rs", "[[1,1,1,true,true,false]]"),
            ("/w/src/empty.rs", "[]"),
        ]);
        let lines = llvm_lines(&json, Path::new("/w/")).unwrap();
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

    #[cfg(unix)]
    fn script(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, format!("#!/bin/sh\n{text}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn llvm_total_merges_all_the_raws_since_the_start() {
        let work = tempfile::tempdir().unwrap();
        let tools = work.path().join("tools");
        let folder = work.path().join("worker");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), "fn main() {\n    a();\n}\n").unwrap();
        let log = work.path().join("log");
        // llvm-profdata: logs its raws, and makes the -o file.
        script(
            &tools.join("llvm-profdata"),
            &format!(
                "out=''; for a; do case $a in *.profraw) echo \"$a\" >> {log};; esac; out=$a; done\n\
                 echo merge >> {log}\ntouch \"$out\"\n",
                log = log.display()
            ),
        );
        script(
            &tools.join("llvm-cov"),
            &format!(
                "cat <<'EOF'\n{}\nEOF\n",
                export(&[(
                    &format!("{}/src/main.rs", folder.display()),
                    "[[1,11,1,true,true,false],[3,2,0,false,false,false]]"
                )])
            ),
        );
        let mut host = HostCoverage::from_parts(
            Tool::Llvm,
            &folder,
            &work.path().join("data"),
            Some(work.path().join("bin")),
            tools,
            String::new(),
        )
        .unwrap();
        let first = host
            .add(&next(&host, &[("./worker.profraw", b"one")]))
            .unwrap();
        let second = host
            .add(&next(&host, &[("./worker.profraw", b"two")]))
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(second.last["src/main.rs"], [1, 2]);
        assert_eq!(second.total["src/main.rs"].ran, 2);
        let log = fs::read_to_string(&log).unwrap();
        let data = work.path().join("data");
        let raw = |n: u32| format!("{}/s{n}/worker.profraw", data.display());
        // s1: last [s1], total [s1]. s2: last [s2], total [s1, s2].
        assert_eq!(
            log,
            format!(
                "{}\nmerge\n{}\nmerge\n{}\nmerge\n{}\n{}\nmerge\n",
                raw(1),
                raw(1),
                raw(2),
                raw(1),
                raw(2)
            )
        );
        // No raw data: no snapshot, and the totals stay.
        assert_eq!(host.add(&next(&host, &[("./other", b"x")])), None);
        assert_eq!(host.note(), Some("archive 3 has no raw profile"));
        assert_eq!(host.taken(), 3);
        assert_eq!(host.raws.len(), 2);
        // Two raw profiles in one archive (the VM put one back next to a
        // newer one): both are in `last` and in the total.
        let log_file = work.path().join("log");
        let before = fs::read_to_string(&log_file).unwrap().len();
        let both = [
            ("./7.worker.profraw", b"old".as_slice()),
            ("./worker.profraw", b"new".as_slice()),
        ];
        assert!(host.add(&next(&host, &both)).is_some(), "{:?}", host.note());
        let s4 = |name: &str| format!("{}/s4/{name}", data.display());
        let (old, new) = (s4("7.worker.profraw"), s4("worker.profraw"));
        assert_eq!(
            fs::read_to_string(&log_file).unwrap()[before..],
            format!(
                "{old}\nmerge\n{new}\nmerge\n{old}\n{new}\nmerge\n{}\n{}\n{old}\n{new}\nmerge\n",
                raw(1),
                raw(2)
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rust_build_in_a_vm_has_its_tools_and_the_paths_of_the_vm() {
        let work = tempfile::tempdir().unwrap();
        let tools = work.path().join("tools");
        let folder = work.path().join("worker");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), "fn main() {\n    a();\n}\n").unwrap();
        script(
            &tools.join("llvm-profdata"),
            "out=''; for a; do out=$a; done\ntouch \"$out\"\n",
        );
        let guest = Path::new("/fx/src").join(folder.strip_prefix("/").unwrap());
        script(
            &tools.join("llvm-cov"),
            &format!(
                "cat <<'EOF'\n{}\nEOF\n",
                export(&[(
                    &format!("{}/src/main.rs", guest.display()),
                    "[[1,11,1,true,true,false],[3,2,0,false,false,false]]"
                )])
            ),
        );
        let mut host = HostCoverage::for_rust_build(
            &folder,
            &guest,
            tools.clone(),
            &work.path().join("data"),
            work.path().join("bin"),
        )
        .unwrap();
        assert_eq!((host.tool, &host.program), (Tool::Llvm, &tools));
        let snapshot = host
            .add(&next(&host, &[("./worker.profraw", b"one")]))
            .unwrap();
        assert_eq!(snapshot.last["src/main.rs"], [1, 2]);
    }

    /// Fake LLVM tools: llvm-profdata logs its raws, rejects a raw that says
    /// `bad`, and writes the others into its output; llvm-cov prints
    /// `export`, or fails when `cov_fails`.
    #[cfg(unix)]
    fn fake_llvm(work: &Path, export: &str, cov_fails: bool) -> (HostCoverage, PathBuf) {
        let tools = work.join("tools");
        let folder = work.join("worker");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), "fn main() {\n    a();\n}\n").unwrap();
        let log = work.join("log");
        script(
            &tools.join("llvm-profdata"),
            &format!(
                "out=''; for a; do case $a in *.profraw) echo \"$a\" >> {log}; \
                 if [ \"$(cat \"$a\")\" = bad ]; then echo \"$a: malformed\" >&2; exit 1; fi;; esac; out=$a; done\n\
                 echo merge >> {log}\n: > \"$out\"\n\
                 for a; do case $a in *.profraw) cat \"$a\" >> \"$out\";; esac; done\n",
                log = log.display()
            ),
        );
        let cov = if cov_fails {
            "echo 'llvm-cov: bad binary' >&2\nexit 1\n".to_string()
        } else {
            format!("cat <<'EOF'\n{export}\nEOF\n")
        };
        script(&tools.join("llvm-cov"), &cov);
        let host = HostCoverage::from_parts(
            Tool::Llvm,
            &folder,
            &work.join("data"),
            Some(work.join("bin")),
            tools,
            String::new(),
        )
        .unwrap();
        (host, log)
    }

    #[cfg(unix)]
    #[test]
    fn llvm_leaves_out_a_raw_profile_that_llvm_rejects() {
        let work = tempfile::tempdir().unwrap();
        let folder = work.path().join("worker");
        let export = export(&[(
            &format!("{}/src/main.rs", folder.display()),
            "[[1,11,1,true,true,false],[3,2,0,false,false,false]]",
        )]);
        let (mut host, log) = fake_llvm(work.path(), &export, false);
        assert!(
            host.add(&next(&host, &[("./worker.profraw", b"one")]))
                .is_some()
        );
        assert_eq!(
            host.add(&next(&host, &[("./worker.profraw", b"bad")])),
            None
        );
        let note = host.note().unwrap();
        assert!(
            note.starts_with("archive 2: its raw profile worker.profraw is left out"),
            "{note}"
        );
        assert!(note.contains("malformed"), "{note}");
        let third = host.add(&next(&host, &[("./worker.profraw", b"three")]));
        assert!(third.is_some(), "{:?}", host.note());
        // An archive with a bad raw profile and a good one: the good one stays.
        let both = [
            ("./1.worker.profraw", b"bad".as_slice()),
            ("./worker.profraw", b"four".as_slice()),
        ];
        let fourth = host.add(&next(&host, &both));
        assert!(fourth.is_some(), "{:?}", host.note());
        let note = host.note().unwrap();
        assert!(
            note.starts_with("archive 4: its raw profile 1.worker.profraw is left out"),
            "{note}"
        );
        assert_eq!(host.taken(), 4);
        let data = work.path().join("data");
        assert_eq!(
            host.raws,
            [1, 3, 4].map(|n| data.join(format!("s{n}/worker.profraw")))
        );
        // The total of s4 is s1, s3 and the good raw of s4: not the raw of s2.
        let raw = |n: u32| format!("{}/s{n}/worker.profraw", data.display());
        let log = fs::read_to_string(log).unwrap();
        assert!(
            log.ends_with(&format!(
                "{}\nmerge\n{}\n{}\n{}\nmerge\n",
                raw(4),
                raw(1),
                raw(3),
                raw(4)
            )),
            "{log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn llvm_tool_failures_give_no_snapshot_and_an_empty_export_gives_one() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = fake_llvm(work.path(), "", true);
        assert_eq!(
            host.add(&next(&host, &[("./worker.profraw", b"one")])),
            None
        );
        let note = host.note().unwrap();
        assert!(
            note.contains("llvm-cov export failed: llvm-cov: bad binary"),
            "{note}"
        );

        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = fake_llvm(work.path(), r#"{"data":[{"files":[]}]}"#, false);
        let snapshot = host.add(&next(&host, &[("./worker.profraw", b"one")]));
        assert_eq!(snapshot, Some(Snapshot::default()));

        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = fake_llvm(work.path(), "", false);
        let fails = host.add(&next(&host, &[("./worker.profraw", b"bad")]));
        assert_eq!(fails, None);
        assert!(host.note().unwrap().contains("llvm-profdata merge failed"));
    }

    /// V8 summaries: `add` skips the archives it took, stops at one whose bytes
    /// are not the ones of the manifest, and gives the `last` of every summary
    /// since the last good snapshot, with the newest total.
    #[test]
    fn add_takes_the_new_archives_and_stops_at_a_bad_one() {
        let work = tempfile::tempdir().unwrap();
        let data = work.path().join("data");
        let mut host = HostCoverage::new(Tool::V8, work.path(), &data, None).unwrap();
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
            None,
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
            None,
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

        // LLVM: a signal stops llvm-profdata, once.
        let work = tempfile::tempdir().unwrap();
        let export = export(&[(
            &format!("{}/worker/src/main.rs", work.path().display()),
            "[[1,11,1,true,true,false],[3,2,0,false,false,false]]",
        )]);
        let (mut host, _) = fake_llvm(work.path(), &export, false);
        let archives = next(&host, &[("./worker.profraw", b"one")]);
        // llvm-profdata does not start.
        let tools = std::mem::replace(&mut host.program, work.path().join("no-tools"));
        assert_eq!(host.add(&archives), None);
        let note = host.note().unwrap();
        assert!(note.contains("cannot run llvm-profdata"), "{note}");
        assert_eq!(host.taken(), 0);
        host.program = tools;
        let profdata = work.path().join("tools/llvm-profdata");
        let good = fs::read_to_string(&profdata).unwrap();
        script(&profdata, "kill -9 $$\n");
        assert_eq!(host.add(&archives), None);
        let note = host.note().unwrap();
        assert!(
            note.contains("a signal stopped llvm-profdata merge"),
            "{note}"
        );
        assert_eq!(host.taken(), 0);
        assert!(!work.path().join("data/s1").exists());
        fs::write(&profdata, good).unwrap();
        assert!(host.add(&archives).is_some(), "{:?}", host.note());
        assert_eq!(host.taken(), 1);
        assert_eq!(host.raws.len(), 1);

        // The folder of the archive cannot be made.
        let data = work.path().join("data");
        fs::set_permissions(&data, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::create_dir(data.join("probe")).is_ok() {
            // root makes folders anywhere: no failure to see.
            fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let archives = next(&host, &[("./worker.profraw", b"two")]);
        let added = host.add(&archives);
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(added, None);
        let note = host.note().unwrap();
        assert!(note.contains("cannot unpack it in"), "{note}");
        assert_eq!(host.taken(), 1);
        assert!(host.add(&archives).is_some(), "{:?}", host.note());
        assert_eq!(host.taken(), 2);
    }

    #[test]
    fn add_of_an_archive_that_is_no_tar_gives_a_note() {
        let work = tempfile::tempdir().unwrap();
        let mut host = HostCoverage::from_parts(
            Tool::GoCover,
            work.path(),
            &work.path().join("data"),
            None,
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
    fn new_refuses_a_go_worker_with_no_go_mod_and_a_rust_worker_with_no_binary() {
        let work = tempfile::tempdir().unwrap();
        let data = work.path().join("data");
        assert!(HostCoverage::new(Tool::V8, work.path(), &data, None).is_ok());
        assert!(HostCoverage::new(Tool::CoveragePy, work.path(), &data, None).is_ok());
        assert!(HostCoverage::new(Tool::Llvm, work.path(), &data, None).is_err());
        assert!(HostCoverage::new(Tool::GoCover, work.path(), &data, None).is_err());
        fs::write(
            work.path().join("go.mod"),
            "// x\nmodule example.com/w\n\ngo 1.24\n",
        )
        .unwrap();
        let host = HostCoverage::new(Tool::GoCover, work.path(), &data, None).unwrap();
        assert_eq!(host.module, "example.com/w");
    }

    /// llvm-cov fails on s2: its raw stays pending, and the `last` of s3
    /// merges the raws of s2 and s3. The fake llvm-profdata writes the lines
    /// of its raws into its output; the fake llvm-cov gives those lines.
    #[cfg(unix)]
    #[test]
    fn llvm_last_has_the_raws_since_the_last_good_snapshot() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, log) = fake_llvm(work.path(), "", false);
        let busy = work.path().join("busy");
        script(
            &work.path().join("tools/llvm-cov"),
            &"for a; do case $a in -instr-profile=*) data=${a#-instr-profile=};; esac; done\n\
              if [ -e BUSY ]; then echo 'llvm-cov: busy' >&2; exit 1; fi\n\
              segments=''; for n in $(cat \"$data\"); do \
              segments=\"$segments${segments:+,}[$n,1,1,true,true,false],[$n,99,0,false,false,false]\"; done\n\
              printf '{\"data\":[{\"files\":[{\"filename\":\"%s\",\"segments\":[%s]}]}]}\\n' FILE \"$segments\"\n"
                .replace("BUSY", &busy.display().to_string())
                .replace("FILE", &format!("{}/worker/src/main.rs", work.path().display())),
        );
        fs::write(
            work.path().join("worker/src/main.rs"),
            "fn main() {\n    a();\n    b();\n}\n",
        )
        .unwrap();
        let first = host.add(&next(&host, &[("./worker.profraw", b"1\n")]));
        assert_eq!(first.unwrap().last["src/main.rs"], [1]);
        fs::write(&busy, "").unwrap();
        assert_eq!(
            host.add(&next(&host, &[("./worker.profraw", b"2\n")])),
            None
        );
        let note = host.note().unwrap();
        assert!(note.contains("llvm-cov: busy"), "{note}");
        fs::remove_file(&busy).unwrap();
        let third = host
            .add(&next(&host, &[("./worker.profraw", b"3\n")]))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(third.last["src/main.rs"], [2, 3]);
        assert_eq!(third.total["src/main.rs"].ran, 3);
        let fourth = host
            .add(&next(&host, &[("./worker.profraw", b"1\n")]))
            .unwrap();
        assert_eq!(fourth.last["src/main.rs"], [1]);
        // Two archives in one manifest: one snapshot.
        let raw = |n: &[u8]| targz(&[("./worker.profraw", n)]);
        let both = host
            .add(&[archive(5, &raw(b"2\n")), archive(6, &raw(b"3\n"))])
            .unwrap();
        assert_eq!(both.last["src/main.rs"], [2, 3]);
        assert_eq!(host.taken(), 6);
        // s3: alone, then the pending s2 and s3, then all for the total.
        let data = work.path().join("data");
        let raw = |n: u32| format!("{}/s{n}/worker.profraw", data.display());
        let log = fs::read_to_string(log).unwrap();
        let s3 = format!(
            "{}\nmerge\n{}\n{}\nmerge\n{}\n{}\n{}\nmerge\n",
            raw(3),
            raw(2),
            raw(3),
            raw(1),
            raw(2),
            raw(3)
        );
        assert!(log.contains(&s3), "{log}");
        assert!(host.pending.is_empty());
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
            None,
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
