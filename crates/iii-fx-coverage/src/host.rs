// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The coverage of a Go or a Rust worker, read on the host with the tools of
//! its language. The VM sends the raw data of each snapshot as a base64 tar.gz.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use base64::Engine;
use regex::Regex;
use serde_json::Value;

use crate::snapshot::{Lines, Snapshot, py_splitlines, py_strip, result, source_lines};
use crate::{Tool, llvm_tools, snapshot_failure};

/// The Go counters since the start: `(file, span)` to the sum of its counts.
pub type GoTotals = BTreeMap<(String, String), u64>;

static GO_MODULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^module\s+(\S+)").expect("GO_MODULE"));

/// Reads the raw coverage of a Go or a Rust worker with the tools of its
/// language, and keeps the total since the start. Gives the same JSON as the
/// summaries in the VM (`HostCoverage` of validate.py).
#[derive(Debug)]
pub struct HostCoverage {
    tool: Tool,
    folder: PathBuf,
    dir: PathBuf,
    binary: Option<PathBuf>,
    /// The `go` program (Go), or the LLVM tools folder (Rust).
    program: PathBuf,
    /// The module of the worker's go.mod (Go).
    module: String,
    count: u32,
    /// Go: block to count, since the start.
    go_totals: GoTotals,
    /// Rust: the raw profiles since the start.
    raws: Vec<PathBuf>,
    /// The data of the snapshots since the last good one (Go: their folders,
    /// Rust: their raw profiles). Each one passed the check of its tool; the
    /// `last` of the next good snapshot has all of them.
    pending: Vec<PathBuf>,
    note: Option<String>,
}

impl HostCoverage {
    /// For the worker in `worker_folder` (the folder of its source, as its
    /// build saw it). `dir` is a folder of the check for the raw data: it is
    /// removed and made again, as validate.py does. `binary` is the Rust
    /// binary that the build made with [`crate::build_additions`].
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
                let module = GO_MODULE
                    .captures(&text)
                    .with_context(|| format!("{} has no module line", go_mod.display()))?[1]
                    .to_string();
                (PathBuf::from("go"), module)
            }
            Tool::Llvm => {
                if binary.is_none() {
                    bail!("the coverage of a Rust worker needs its binary");
                }
                (llvm_tools(worker_folder)?, String::new())
            }
            Tool::V8 | Tool::CoveragePy => {
                bail!("the coverage of {tool} is read in the VM, not on the host")
            }
        };
        Self::from_parts(tool, worker_folder, dir, binary, program, module)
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
            dir: dir.to_path_buf(),
            binary,
            program,
            module,
            count: 0,
            go_totals: GoTotals::new(),
            raws: Vec::new(),
            pending: Vec::new(),
            note: None,
        })
    }

    /// The snapshot of the raw data that [`crate::snapshot_command`] printed,
    /// with the total since the start, or `None` ([`HostCoverage::note`] says
    /// why when it can). Data that the tool of the language accepts and that a
    /// later step fails on stays pending: the next good snapshot has it in
    /// `last`. Data that the tool rejects is left out.
    pub fn add(&mut self, encoded: &str) -> Option<Snapshot> {
        self.note = None;
        if let Some(failure) = snapshot_failure(encoded) {
            // The data stayed in the VM: the next snapshot has it.
            self.note = Some(failure.to_string());
            return None;
        }
        self.count += 1;
        let snapshot = self.dir.join(format!("s{}", self.count));
        if let Err(error) = unpack(py_strip(encoded), &snapshot) {
            // The output of an exec in the VM stops at about 1 MiB.
            self.note = Some(format!(
                "no coverage from the VM, or more than 1 MiB of it ({error:#})"
            ));
            return None;
        }
        match self.tool {
            Tool::GoCover => self.go(&snapshot),
            Tool::Llvm => self.llvm(&snapshot),
            Tool::V8 | Tool::CoveragePy => None,
        }
    }

    /// Why the last [`HostCoverage::add`] gave `None`, when it says.
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    fn source(&self, file: &str) -> Vec<String> {
        read_source(&self.folder, file)
    }

    fn go(&mut self, snapshot: &Path) -> Option<Snapshot> {
        // The counters of the snapshot are read alone first. A folder that
        // covdata rejects stays out: every later read would fail with it.
        let profile = snapshot.join("profile.txt");
        if let Err(note) = self.textfmt(&[snapshot.to_path_buf()], &profile) {
            self.note = Some(note);
            return None;
        }
        self.pending.push(snapshot.to_path_buf());
        if self.pending.len() > 1 {
            let _ = fs::remove_file(&profile);
            if let Err(note) = self.textfmt(&self.pending, &profile) {
                self.note = Some(note);
                return None;
            }
        }
        let Ok(bytes) = fs::read(&profile) else {
            self.note = Some(format!("go tool covdata wrote no {}", profile.display()));
            return None;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // The totals add the counters of the pending folders once, here.
        let (last, total) = go_lines(&text, &self.module, &mut self.go_totals);
        self.pending.clear();
        Some(result(&last, &total, |file| self.source(file)))
    }

    /// `go tool covdata textfmt` of the counters in `folders` (their sum) into
    /// `profile`, or the note of its failure.
    fn textfmt(&self, folders: &[PathBuf], profile: &Path) -> Result<(), String> {
        let folders: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
        let done = Command::new(&self.program)
            .arg("tool")
            .arg("covdata")
            .arg("textfmt")
            .arg(format!("-i={}", folders.join(",")))
            .arg(format!("-o={}", profile.display()))
            .output();
        let stderr = match done {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => String::from_utf8_lossy(&out.stderr).into_owned(),
            Err(error) => error.to_string(),
        };
        let short: String = py_strip(&stderr).chars().take(60).collect();
        Err(format!("go tool covdata failed: {short}"))
    }

    fn llvm(&mut self, snapshot: &Path) -> Option<Snapshot> {
        let name = format!("s{}", self.count);
        let raw = snapshot.join("worker.profraw");
        if !raw.exists() {
            self.note = Some(format!("snapshot {name} has no worker.profraw"));
            return None;
        }
        // The raw profile merged alone first. One that LLVM rejects stays out
        // of the totals: every later total would fail with it.
        let last_data = snapshot.join("last.profdata");
        if let Err(error) = self.merge(std::slice::from_ref(&raw), &last_data) {
            self.note = Some(format!(
                "snapshot {name}: its raw profile is left out: {error:#}"
            ));
            return None;
        }
        self.raws.push(raw.clone());
        self.pending.push(raw);
        match self.last_and_total(&last_data, &snapshot.join("total.profdata")) {
            Ok((last, total)) => {
                self.pending.clear();
                Some(result(&last, &total, |file| self.source(file)))
            }
            Err(error) => {
                self.note = Some(format!("snapshot {name}: {error:#}"));
                None
            }
        }
    }

    /// The lines of `last` (the pending raws: `last_data` has the one of this
    /// snapshot alone) and of the total since the start.
    fn last_and_total(&self, last_data: &Path, total_data: &Path) -> Result<(Lines, Lines)> {
        if self.pending.len() > 1 {
            self.merge(&self.pending, last_data)?;
        }
        let last = self.export(last_data)?;
        self.merge(&self.raws, total_data)?;
        Ok((last, self.export(total_data)?))
    }

    /// `llvm-profdata merge` of `raws` into `data`.
    fn merge(&self, raws: &[PathBuf], data: &Path) -> Result<()> {
        let out = Command::new(self.program.join("llvm-profdata"))
            .args(["merge", "-sparse"])
            .args(raws)
            .arg("-o")
            .arg(data)
            .output()
            .context("cannot run llvm-profdata")?;
        if !out.status.success() {
            bail!("llvm-profdata merge failed: {}", short(&out.stderr));
        }
        Ok(())
    }

    /// The lines of the worker's files in the `llvm-cov export` of `data`.
    fn export(&self, data: &Path) -> Result<Lines> {
        let binary = self.binary.as_ref().context("no binary to export")?;
        let out = Command::new(self.program.join("llvm-cov"))
            .args(["export", "-format=text"])
            .arg(format!("-instr-profile={}", data.display()))
            .arg(binary)
            .output()
            .context("cannot run llvm-cov")?;
        if !out.status.success() {
            bail!("llvm-cov export failed: {}", short(&out.stderr));
        }
        llvm_lines(&String::from_utf8_lossy(&out.stdout), &self.folder)
    }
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

/// Decodes the base64 tar.gz of the VM into `snapshot`. As Python's
/// `b64decode`, it skips the characters that are not of base64. It unpacks
/// the files and the folders only, inside `snapshot`.
fn unpack(encoded: &str, snapshot: &Path) -> Result<()> {
    fs::create_dir(snapshot).with_context(|| format!("cannot make {}", snapshot.display()))?;
    let kept: String = encoded
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .collect();
    let bytes = base64::engine::general_purpose::STANDARD.decode(kept)?;
    if bytes.is_empty() {
        bail!("empty file");
    }
    let archive = snapshot.join("data.tar.gz");
    fs::write(&archive, &bytes)?;
    let reader: Box<dyn Read> = if bytes.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(fs::File::open(&archive)?))
    } else {
        Box::new(fs::File::open(&archive)?)
    };
    let mut tar = tar::Archive::new(reader);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_file() || kind.is_dir() {
            entry.unpack_in(snapshot)?;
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

    /// A base64 tar.gz of `(name, content)` files, as the VM sends it.
    fn encoded(files: &[(&str, &[u8])]) -> String {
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
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        base64::engine::general_purpose::STANDARD.encode(bytes)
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
        let first = host.add(&encoded(&[("./worker.profraw", b"one")])).unwrap();
        let second = host.add(&encoded(&[("./worker.profraw", b"two")])).unwrap();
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
        assert_eq!(host.add(&encoded(&[("./other", b"x")])), None);
        assert_eq!(host.note(), Some("snapshot s3 has no worker.profraw"));
        assert_eq!(host.raws.len(), 2);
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
            host.add(&encoded(&[("./worker.profraw", b"one")]))
                .is_some()
        );
        assert_eq!(host.add(&encoded(&[("./worker.profraw", b"bad")])), None);
        let note = host.note().unwrap();
        assert!(
            note.starts_with("snapshot s2: its raw profile is left out"),
            "{note}"
        );
        assert!(note.contains("malformed"), "{note}");
        let third = host.add(&encoded(&[("./worker.profraw", b"three")]));
        assert!(third.is_some(), "{:?}", host.note());
        // The total of s3 is s1 and s3: not the raw of s2.
        let data = work.path().join("data");
        let raw = |n: u32| format!("{}/s{n}/worker.profraw", data.display());
        let log = fs::read_to_string(log).unwrap();
        assert!(
            log.ends_with(&format!(
                "{}\nmerge\n{}\n{}\nmerge\n",
                raw(3),
                raw(1),
                raw(3)
            )),
            "{log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn llvm_tool_failures_give_no_snapshot_and_an_empty_export_gives_one() {
        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = fake_llvm(work.path(), "", true);
        assert_eq!(host.add(&encoded(&[("./worker.profraw", b"one")])), None);
        let note = host.note().unwrap();
        assert!(
            note.contains("llvm-cov export failed: llvm-cov: bad binary"),
            "{note}"
        );

        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = fake_llvm(work.path(), r#"{"data":[{"files":[]}]}"#, false);
        let snapshot = host.add(&encoded(&[("./worker.profraw", b"one")]));
        assert_eq!(snapshot, Some(Snapshot::default()));

        let work = tempfile::tempdir().unwrap();
        let (mut host, _) = fake_llvm(work.path(), "", false);
        let fails = host.add(&encoded(&[("./worker.profraw", b"bad")]));
        assert_eq!(fails, None);
        assert!(host.note().unwrap().contains("llvm-profdata merge failed"));
    }

    #[test]
    fn add_of_a_failed_snapshot_gives_its_line() {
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
        let output = "iii-fx-coverage: snapshot failed: 41: no answer in 5 s\n";
        assert_eq!(host.add(output), None);
        assert_eq!(
            host.note(),
            Some("iii-fx-coverage: snapshot failed: 41: no answer in 5 s")
        );
        assert_eq!(host.count, 0);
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
        let first = host.add(&encoded(&[("./covcounters.x", b"0")])).unwrap();
        assert_eq!(first.last["main.go"], Vec::<u32>::new());
        assert_eq!(first.total["main.go"].not_run.len(), 2);
        let second = host.add(&encoded(&[("./covcounters.x", b"2")])).unwrap();
        assert_eq!(second.last["main.go"], [3, 4, 5]);
        assert_eq!(second.total["main.go"].ran, 2);
        assert_eq!(host.go_totals.values().copied().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn add_of_no_data_gives_a_note() {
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
        assert_eq!(host.add(""), None);
        assert!(
            host.note().unwrap().contains("empty file"),
            "{:?}",
            host.note()
        );
        assert_eq!(host.add("bm90IGEgdGFy"), None);
        assert!(host.note().unwrap().starts_with("no coverage from the VM"));
    }

    #[test]
    fn new_refuses_the_tools_of_the_vm_and_a_rust_worker_with_no_binary() {
        let work = tempfile::tempdir().unwrap();
        let data = work.path().join("data");
        assert!(HostCoverage::new(Tool::V8, work.path(), &data, None).is_err());
        assert!(HostCoverage::new(Tool::CoveragePy, work.path(), &data, None).is_err());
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
        let first = host.add(&encoded(&[("./worker.profraw", b"1\n")]));
        assert_eq!(first.unwrap().last["src/main.rs"], [1]);
        fs::write(&busy, "").unwrap();
        assert_eq!(host.add(&encoded(&[("./worker.profraw", b"2\n")])), None);
        let note = host.note().unwrap();
        assert!(note.contains("llvm-cov: busy"), "{note}");
        fs::remove_file(&busy).unwrap();
        let third = host
            .add(&encoded(&[("./worker.profraw", b"3\n")]))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(third.last["src/main.rs"], [2, 3]);
        assert_eq!(third.total["src/main.rs"].ran, 3);
        let fourth = host.add(&encoded(&[("./worker.profraw", b"1\n")])).unwrap();
        assert_eq!(fourth.last["src/main.rs"], [1]);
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

    /// covdata writes no profile for s2: its folder stays pending. It rejects
    /// the folder of s3: that one is left out. The `last` of s4 has the
    /// counters of s2 and s4, and the totals add them once.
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
        let block = |b: &[u8]| encoded(&[("./covcounters.x", b)]);
        let first = host.add(&block(b"3.13,6.2 1 0")).unwrap();
        assert_eq!(first.last["main.go"], Vec::<u32>::new());
        fs::write(&silent, "").unwrap();
        assert_eq!(host.add(&block(b"4.2,4.5 1 2")), None);
        assert!(host.note().unwrap().starts_with("go tool covdata wrote no"));
        fs::remove_file(&silent).unwrap();
        assert_eq!(host.add(&block(b"bad")), None);
        assert_eq!(host.note(), Some("go tool covdata failed: bad counters"));
        let fourth = host
            .add(&block(b"5.2,5.5 1 1"))
            .unwrap_or_else(|| panic!("{:?}", host.note()));
        assert_eq!(fourth.last["main.go"], [4, 5]);
        assert_eq!(
            host.go_totals.values().copied().collect::<Vec<_>>(),
            [0, 2, 1]
        );
        assert!(host.pending.is_empty());
        let data = work.path().join("data");
        let dir = |n: u32| format!("{}/s{n}", data.display());
        assert!(fs::read_to_string(log).unwrap().ends_with(&format!(
            "{}\n{},{}\n",
            dir(4),
            dir(2),
            dir(4)
        )),);
        let fifth = host.add(&block(b"3.13,3.20 1 1")).unwrap();
        assert_eq!(fifth.last["main.go"], [3]);
    }
}
