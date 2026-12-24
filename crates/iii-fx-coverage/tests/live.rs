// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! End to end, with the real tools, on this machine and with no VM: the shims
//! need only a state folder and the env. Each `*_lines_of_each_call` test
//! starts the worker of `tests/fixtures/<tool>/worker`, takes a snapshot at the
//! start and after each of two calls (`a`, then `b`), and compares each
//! snapshot with the one that validate.py gives for the same worker
//! (`s<n>.json`). The other tests check how the shims fail, and what the next
//! snapshot has after a failure.
//!
//! ```text
//! cargo test -p iii-fx-coverage --test live -- --ignored
//! ```
//!
//! With `III_FX_COVERAGE_RECORD=<dir>`, a `*_lines_of_each_call` test also
//! writes its raw data and its snapshots into `<dir>/<tool>`, and keeps its
//! work folder: the input of a reference run of validate.py.
//!
//! The scripts get a private home, and a `PATH` with only the tool of the test
//! (see `test_tools`): an install changes no toolchain of this machine. Only
//! `go tool covdata`, which [`HostCoverage`] runs, is the `go` of the machine.

#![cfg(unix)]

#[allow(dead_code)]
#[path = "../src/test_tools.rs"]
mod test_tools;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;
use iii_fx_coverage::shims::NO_COUNTS;
use iii_fx_coverage::{
    Archive, BuildAdditions, HostCoverage, NotCalled, READ_CHUNK, Ran, RustBuild, Snapshot, Tool,
    build_additions, confirm_command, decode_read, install_command, is_fx_file, mark_command,
    prepare_command, read_commands, read_manifest, snapshot_command, snapshot_failure, start_env,
    vm_files, without_fx,
};
use test_tools::{Tools, script};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The work folder of one test: `work` (the worker), `state` (the state
/// folder of the VM), and room for the build and the host data.
struct Run {
    name: &'static str,
    dir: tempfile::TempDir,
    /// The Rust binary, whose coverage map the snapshot exports.
    program: std::cell::OnceCell<String>,
    /// The programs that its scripts find.
    tools: Tools,
}

impl Run {
    /// A run of the fixture worker `name`.
    fn new(name: &'static str) -> Self {
        Self::new_in(name, ".tmp")
    }

    /// A run of the fixture worker `name`, in a folder whose name starts
    /// with `prefix`.
    fn new_in(name: &'static str, prefix: &str) -> Self {
        let run = Self::empty_in(name, prefix);
        copy_dir(&fixtures().join(name).join("worker"), &run.path("work"));
        run
    }

    /// A run with an empty worker folder.
    fn empty(name: &'static str) -> Self {
        Self::empty_in(name, ".tmp")
    }

    fn empty_in(name: &'static str, prefix: &str) -> Self {
        let dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        fs::create_dir_all(dir.path().join("work")).unwrap();
        fs::create_dir_all(dir.path().join("state")).unwrap();
        let tools = Tools::at(&dir.path().join("tools"));
        let run = Run {
            name,
            dir,
            tools,
            program: std::cell::OnceCell::new(),
        };
        match name.split('-').next() {
            Some("v8") => run.add_node(),
            Some("llvm") => run.add_rust(),
            // `python_env` and `build_go` add theirs.
            _ => {}
        }
        run
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn root(&self) -> String {
        self.path("work").display().to_string()
    }

    fn state(&self) -> String {
        self.path("state").display().to_string()
    }

    /// Writes the files of the tool into the state folder, and makes its folders.
    fn prepare(&self, tool: Tool) {
        for (name, content) in vm_files(tool) {
            fs::write(self.path("state").join(name), content).unwrap();
        }
        assert!(self.shell(&prepare_command(&self.state()), &[]).0);
        // LLVM: the install links the tools of the Rust of this machine.
        if tool == Tool::Llvm {
            let install = install_command(tool, &self.state(), None).unwrap();
            let (ok, output) = self.shell(&install, &[]);
            assert!(ok, "the LLVM install failed: {output}");
        }
    }

    /// Starts the worker in the work folder, with the env of the tool.
    fn start(&self, tool: Tool, mut worker: Command, env: &[(String, String)]) -> Worker {
        let log = fs::File::create(self.path("state").join("worker.log")).unwrap();
        let mut child = worker
            .current_dir(self.path("work"))
            .env_clear()
            .envs(self.tools.env(None))
            .envs(start_env(tool, &self.state(), &self.root()))
            .envs(env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|error| panic!("cannot start the {} worker: {error}", self.name));
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let worker = Worker {
            name: self.name,
            child,
            stdin,
            lines,
        };
        worker.expect("ready");
        worker
    }

    /// Runs a script with /bin/sh, as the exec of the VM does: did it succeed, and
    /// its stdout, then its stderr.
    fn shell(&self, script: &str, env: &[(String, String)]) -> (bool, String) {
        let out = (self.tools.command("/bin/sh", None))
            .arg("-c")
            .arg(script)
            .envs(env.iter().cloned())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    }

    /// Runs `command`, and gives its error output.
    fn exec(&self, command: &[String], dir: &Path, env: &[(String, String)]) -> String {
        let out = (self.tools.command(&command[0], None))
            .args(&command[1..])
            .current_dir(dir)
            .envs(env.iter().cloned())
            .stdout(Stdio::inherit())
            .output()
            .unwrap_or_else(|error| panic!("cannot run {}: {error}", command[0]));
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{command:?} failed:\n{said}");
        said
    }

    /// Adds the `node` of this machine. A version manager can put a script on
    /// `PATH`, which needs its own home: this is the program behind it.
    fn add_node(&self) {
        let node = ask(&["node", "-p", "process.execPath"]);
        self.tools.link("node", &node);
    }

    /// Adds the Rust and the C compiler that run this test, and a `rustup` that
    /// adds nothing: the install then finds the LLVM tools that are here, or fails.
    fn add_rust(&self) {
        let cargo = PathBuf::from(std::env::var_os("CARGO").expect("run the test with cargo"));
        let rustc = cargo.with_file_name("rustc");
        self.tools.link("cargo", &cargo);
        self.tools.link("rustc", &rustc);
        for name in ["cc", "ld", "as"] {
            let which = ask(&["/bin/sh", "-c", &format!("command -v {name}")]);
            self.tools.link(name, &which);
        }
        script(
            &self.tools.bin().join("rustup"),
            "[ \"$*\" = 'component add llvm-tools' ]\n",
        );
    }

    /// Runs the snapshot command: did it succeed, and its output.
    fn snapshot(&self, tool: Tool, env: &[(String, String)]) -> (bool, String) {
        let program = self.program.get().map(String::as_str);
        self.shell(
            &snapshot_command(tool, &self.state(), &self.root(), program),
            env,
        )
    }

    /// Reads each archive of the manifest of `output` that `host` did not take:
    /// in parts of `chunk` bytes with read commands, or as a file with `None`
    /// (as a read of a file of the sandbox). Then `add`, and a confirm of what
    /// it took. Returns the snapshot, the bytes read, and the most reads that
    /// one archive took.
    fn take(
        &self,
        host: &mut HostCoverage,
        output: &str,
        chunk: Option<u64>,
    ) -> (Option<Snapshot>, Vec<u8>, usize) {
        let manifest = read_manifest(output).unwrap_or_else(|| panic!("no manifest: {output}"));
        let mut archives: Vec<(Archive, Vec<u8>)> = Vec::new();
        let mut reads = 0;
        for archive in manifest.archives {
            if archive.seq <= host.taken() {
                continue;
            }
            let bytes = match chunk {
                None => fs::read(&archive.path).unwrap(),
                Some(chunk) => {
                    let commands = read_commands(&archive, chunk);
                    reads = reads.max(commands.len());
                    let mut bytes = Vec::new();
                    for command in commands {
                        let (ok, part) = self.shell(&command, &[]);
                        assert!(ok && part.len() < 1 << 20, "{part}");
                        bytes.extend(decode_read(&part).unwrap());
                    }
                    bytes
                }
            };
            archives.push((archive, bytes));
        }
        let read: Vec<u8> = archives.iter().flat_map(|(_, b)| b.clone()).collect();
        let snapshot = host.add(&archives);
        let (ok, out) = self.shell(&confirm_command(&self.state(), host.taken()), &[]);
        assert!(ok, "{out}");
        (snapshot, read, reads)
    }

    /// Starts the worker, takes a snapshot at the start and after each call,
    /// and reads it. Returns the bytes of each archive (base64 for Go and
    /// LLVM, as validate.py had them), each snapshot, and the most reads that
    /// one archive took.
    fn calls(
        &self,
        tool: Tool,
        worker: Command,
        env: &[(String, String)],
        host: &mut HostCoverage,
        chunk: Option<u64>,
    ) -> (Vec<String>, Vec<Option<Snapshot>>, usize) {
        let mut worker = self.start(tool, worker, env);
        let (mut outputs, mut snapshots, mut reads) = (Vec::new(), Vec::new(), 0);
        for call in [None, Some("a"), Some("b")] {
            if let Some(call) = call {
                worker.call(call);
            }
            let (ok, output) = self.snapshot(tool, env);
            assert!(ok, "{}: the snapshot failed: {output}", self.name);
            let (snapshot, bytes, n) = self.take(host, &output, chunk);
            assert!(snapshot.is_some(), "{}: {:?}", self.name, host.note());
            outputs.push(if matches!(tool, Tool::GoCover | Tool::Llvm) {
                base64::engine::general_purpose::STANDARD.encode(bytes)
            } else {
                String::from_utf8(bytes).unwrap()
            });
            snapshots.push(without_fx_and_calls(snapshot));
            reads = reads.max(n);
        }
        (outputs, snapshots, reads)
    }

    /// A mark comes between the calls `a` and `b`, and one snapshot after them. It has the lines of
    /// both, and the ones of `b` apart too: the fixtures have a snapshot for each call.
    fn calls_with_a_mark(
        &self,
        tool: Tool,
        worker: Command,
        env: &[(String, String)],
        host: &mut HostCoverage,
    ) {
        let mut worker = self.start(tool, worker, env);
        let taken = |host: &mut HostCoverage| {
            let (ok, output) = self.snapshot(tool, env);
            assert!(ok, "{}: the snapshot failed: {output}", self.name);
            let snapshot = self.take(host, &output, None).0;
            without_fx_and_calls(snapshot).unwrap_or_else(|| panic!("{:?}", host.note()))
        };
        let of = |n: usize| -> Snapshot {
            let file = fixtures().join(self.name).join(format!("s{n}.json"));
            serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
        };
        assert_eq!(taken(host), of(1));
        assert_eq!(host.after(), None);
        worker.call("a");
        self.mark(tool, env, host);
        worker.call("b");
        let snapshot = taken(host);
        let (a, b) = (of(2), of(3));
        let mut both: Lines = lines_of(&a.last);
        for (file, lines) in lines_of(&b.last) {
            both.entry(file).or_default().extend(lines);
        }
        assert_eq!(lines_of(&snapshot.last), both);
        assert_eq!(snapshot.total, b.total);
        let after = host.after().map(lines_of);
        assert_eq!(after, Some(lines_of(&b.last)));
        // The mark is of one snapshot.
        worker.call("b");
        taken(host);
        assert_eq!(host.after(), None);
    }

    fn mark(&self, tool: Tool, env: &[(String, String)], host: &mut HostCoverage) {
        let program = self.program.get().map(String::as_str);
        let command = mark_command(tool, &self.state(), &self.root(), program);
        let (ok, output) = self.shell(&command, env);
        assert!(ok && host.mark(&output), "{}: no mark: {output}", self.name);
    }

    /// Compares the snapshots with the fixtures, or records them.
    fn finish(self, outputs: &[String], snapshots: &[Option<Snapshot>], meta: serde_json::Value) {
        let texts: Vec<String> = snapshots
            .iter()
            .map(|s| serde_json::to_string(s).unwrap())
            .collect();
        if let Some(record) = std::env::var_os("III_FX_COVERAGE_RECORD") {
            let record = Path::new(&record).join(self.name);
            fs::create_dir_all(&record).unwrap();
            for (n, (output, text)) in outputs.iter().zip(&texts).enumerate() {
                fs::write(record.join(format!("s{}.out", n + 1)), output).unwrap();
                fs::write(record.join(format!("s{}.rust.json", n + 1)), text).unwrap();
            }
            let work = self.dir.keep();
            let meta = serde_json::json!({ "work": work, "extra": meta });
            fs::write(record.join("meta.json"), meta.to_string()).unwrap();
        }
        for (n, text) in texts.iter().enumerate() {
            let file = fixtures().join(self.name).join(format!("s{}.json", n + 1));
            let Ok(expected) = fs::read_to_string(&file) else {
                assert!(
                    std::env::var_os("III_FX_COVERAGE_RECORD").is_some(),
                    "{} is not there",
                    file.display()
                );
                continue;
            };
            assert_eq!(
                text,
                expected.trim_end(),
                "{} snapshot {}",
                self.name,
                n + 1
            );
        }
        // The calls ran different lines.
        let last = |n: usize| snapshots[n].as_ref().map(|s| s.last.clone());
        assert_ne!(last(1), last(2), "{}: call a and call b", self.name);
    }
}

/// A running worker: it reads a call per line, and says `done <call>`.
struct Worker {
    name: &'static str,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Worker {
    fn expect(&self, start: &str) {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("the {} worker did not say `{start}`", self.name));
        assert!(line.starts_with(start), "{line}");
    }

    fn call(&mut self, call: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{call}").unwrap();
        stdin.flush().unwrap();
        self.expect(&format!("done {call}"));
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Worker {
    /// The end of stdin stops the worker; after 10 s, a kill.
    fn drop(&mut self) {
        drop(self.stdin.take());
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What the program `ask` of this machine prints: a path.
fn ask(ask: &[&str]) -> PathBuf {
    let out = Command::new(ask[0]).args(&ask[1..]).output().unwrap();
    assert!(out.status.success(), "{ask:?} failed");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

/// A venv with coverage.py and the `.pth` file of the install command, and the
/// env in which `python` is the one of the venv.
fn python_env(run: &Run) -> (PathBuf, Vec<(String, String)>) {
    python_env_in(run, std::env::var_os("III_FX_COVERAGE_VENV"))
}

fn python_env_in(run: &Run, venv: Option<OsString>) -> (PathBuf, Vec<(String, String)>) {
    let venv = match venv {
        // Absolute: the commands run in other folders.
        Some(venv) => fs::canonicalize(&venv)
            .unwrap_or_else(|error| panic!("III_FX_COVERAGE_VENV {venv:?}: {error}")),
        None => {
            let venv = run.path("venv");
            let python = ask(&["python3", "-c", "import sys; print(sys.executable)"]);
            run.exec(
                &[
                    python.display().to_string(),
                    "-m".into(),
                    "venv".into(),
                    venv.display().to_string(),
                ],
                run.dir.path(),
                &[],
            );
            venv
        }
    };
    let env = run.tools.env(Some(&venv.join("bin")));
    // Once for each venv: a second install writes the `.pth` file again, and a
    // worker of another test that starts at that moment has no coverage.
    static INSTALLED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let mut installed = INSTALLED.lock().unwrap_or_else(|error| error.into_inner());
    if !installed.contains(&venv) {
        let install = install_command(Tool::CoveragePy, &run.state(), None).unwrap();
        run.exec(
            &["/bin/sh".into(), "-c".into(), install],
            &run.path("work"),
            &env,
        );
        installed.push(venv.clone());
    }
    (venv, env)
}

/// The Go worker of the run, built with its coverage additions.
fn build_go(run: &Run) -> PathBuf {
    let build = run.path("build");
    let Some(BuildAdditions::Go(go)) = build_additions(Tool::GoCover, &build, "worker") else {
        panic!("no Go additions");
    };
    // A copy of the source with one more file: the worker's folder does not change.
    let source = build.join("src");
    copy_dir(&run.path("work"), &source);
    go.file.write(&source).unwrap();
    let binary = build.join("worker");
    let go_root = ask(&["go", "env", "GOROOT"]);
    run.tools.link("go", &go_root.join("bin/go"));
    let env = [
        ("CGO_ENABLED", "0"),
        ("GOWORK", "off"),
        ("GOFLAGS", ""),
        ("GOTOOLCHAIN", "local"),
        ("GOPROXY", "off"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()));
    run.exec(&go.command(&binary), &source, &env);
    binary
}

/// The Rust worker of the run, built with its coverage additions, and with
/// `link` (more objects for the linker).
fn build_rust(run: &Run, bin: &str, link: &[String]) -> RustBuild {
    build_rust_log(run, bin, link).0
}

/// The build, and its output.
fn build_rust_log(run: &Run, bin: &str, link: &[String]) -> (RustBuild, String) {
    let build = run.path("build");
    let Some(BuildAdditions::Rust(rust)) = build_additions(Tool::Llvm, &build, bin) else {
        panic!("no Rust additions");
    };
    fs::create_dir_all(&build).unwrap();
    for file in &rust.files {
        file.write(&build).unwrap();
    }
    run.exec(&rust.compile, &build, &[]);
    let mut env = rust.env.clone();
    env.push(("RUSTFLAGS".to_string(), String::new()));
    let mut command = rust.command(&[]);
    for object in link {
        command.extend(["-C".to_string(), format!("link-arg={object}")]);
    }
    let log = run.exec(&command, &run.path("work"), &env);
    let _ = run.program.set(rust.binary.display().to_string());
    (rust, log)
}

type Lines = BTreeMap<String, BTreeSet<u32>>;

/// The files with a line of `ran`.
fn lines_of(ran: &Ran) -> Lines {
    let files = ran.iter().filter(|(_, lines)| !lines.is_empty());
    let files = files.filter(|(file, _)| !is_fx_file(file));
    files
        .map(|(file, lines)| (file.clone(), lines.iter().copied().collect()))
        .collect()
}

/// The numbers of the lines of `file` that contain `text`.
fn lines_with(file: &Path, text: &str) -> Vec<u32> {
    fs::read_to_string(file)
        .unwrap()
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(text))
        .map(|(i, _)| i as u32 + 1)
        .collect()
}

#[test]
#[ignore = "needs node on PATH"]
fn v8_lines_of_each_call() {
    v8_lines_of_each_call_in(".tmp");
}

/// The same run in a folder with a space, quotes and `$` in its name: node
/// reads the preload path of `NODE_OPTIONS` as one word. (No `\`: node puts
/// a `/` for it in the URL of a script.)
#[test]
#[ignore = "needs node on PATH"]
fn v8_lines_of_each_call_in_an_odd_folder() {
    v8_lines_of_each_call_in("fx run 'q\" $x ");
}

fn v8_lines_of_each_call_in(prefix: &str) {
    let run = Run::new_in("v8", prefix);
    run.prepare(Tool::V8);
    let mut node = Command::new("node");
    node.arg("main.js");
    let mut host = HostCoverage::new(Tool::V8, &run.path("work"), &run.path("host")).unwrap();
    let (outputs, snapshots, _) = run.calls(Tool::V8, node, &[], &mut host, Some(READ_CHUNK));
    run.finish(&outputs, &snapshots, serde_json::Value::Null);
}

#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_lines_of_each_call() {
    let run = Run::new("coverage-py");
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let (outputs, snapshots, _) = run.calls(Tool::CoveragePy, python, &env, &mut host, None);
    run.finish(&outputs, &snapshots, serde_json::Value::Null);
}

#[test]
#[ignore = "needs go on PATH"]
fn go_lines_of_each_call() {
    let run = Run::new("go");
    let binary = build_go(&run);
    run.prepare(Tool::GoCover);
    let mut host = HostCoverage::new(Tool::GoCover, &run.path("work"), &run.path("host")).unwrap();
    // Parts of 256 bytes: several reads for each archive.
    let (outputs, snapshots, reads) = run.calls(
        Tool::GoCover,
        Command::new(&binary),
        &[],
        &mut host,
        Some(256),
    );
    assert!(reads > 2, "{reads} reads");
    run.finish(&outputs, &snapshots, serde_json::Value::Null);
}

#[test]
#[ignore = "needs cargo, cc, and the llvm-tools of rustup"]
fn llvm_lines_of_each_call() {
    let run = Run::new("llvm");
    let rust = build_rust(&run, "fxrust", &[]);
    run.prepare(Tool::Llvm);
    let mut host = HostCoverage::new(Tool::Llvm, &run.path("work"), &run.path("host")).unwrap();
    let (outputs, snapshots, _) = run.calls(
        Tool::Llvm,
        Command::new(&rust.binary),
        &[],
        &mut host,
        Some(READ_CHUNK),
    );
    let meta = serde_json::json!({ "binary": rust.binary });
    run.finish(&outputs, &snapshots, meta);
}

#[test]
#[ignore = "needs node on PATH"]
fn v8_lines_after_a_mark() {
    let run = Run::new("v8");
    run.prepare(Tool::V8);
    let mut node = Command::new("node");
    node.arg("main.js");
    let mut host = HostCoverage::new(Tool::V8, &run.path("work"), &run.path("host")).unwrap();
    run.calls_with_a_mark(Tool::V8, node, &[], &mut host);
}

#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_lines_after_a_mark() {
    let run = Run::new("coverage-py");
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    run.calls_with_a_mark(Tool::CoveragePy, python, &env, &mut host);
}

#[test]
#[ignore = "needs go on PATH"]
fn go_lines_after_a_mark() {
    let run = Run::new("go");
    let binary = build_go(&run);
    run.prepare(Tool::GoCover);
    let mut host = HostCoverage::new(Tool::GoCover, &run.path("work"), &run.path("host")).unwrap();
    run.calls_with_a_mark(Tool::GoCover, Command::new(&binary), &[], &mut host);
}

#[test]
#[ignore = "needs cargo, cc, and the llvm-tools of rustup"]
fn llvm_lines_after_a_mark() {
    let run = Run::new("llvm");
    let rust = build_rust(&run, "fxrust", &[]);
    run.prepare(Tool::Llvm);
    let mut host = HostCoverage::new(Tool::Llvm, &run.path("work"), &run.path("host")).unwrap();
    run.calls_with_a_mark(Tool::Llvm, Command::new(&rust.binary), &[], &mut host);
}

/// A function that blocks its thread at the time of the mark, after a run of its `else`. The count of
/// `else` is the difference of two counters, and each part has only one of them: below zero in the later
/// one. The last line has the counter of the first one, so the later part does not have it: nobody sees
/// that it ran after the mark.
#[test]
#[ignore = "needs cargo, cc, and the llvm-tools of rustup"]
fn llvm_lines_of_a_function_that_waits_at_the_mark() {
    let run = Run::empty("llvm-waits");
    let work = run.path("work");
    fs::create_dir_all(work.join("src")).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname = \"fxwaits\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        work.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"fxwaits\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    let main = work.join("src/main.rs");
    fs::write(&main, WAITING_WORKER).unwrap();
    let rust = build_rust(&run, "fxwaits", &[]);
    run.prepare(Tool::Llvm);
    let mut host = HostCoverage::new(Tool::Llvm, &work, &run.path("host")).unwrap();
    let mut worker = run.start(Tool::Llvm, Command::new(&rust.binary), &[]);
    let line = |text: &str| lines_with(&main, text)[0];
    worker.call("start");
    worker.call("else");
    worker.call("start");
    run.mark(Tool::Llvm, &[], &mut host);
    worker.call("then");
    let (ok, output) = run.snapshot(Tool::Llvm, &[]);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    let ran = |line: u32| snapshot.last["src/main.rs"].contains(&line);
    let after = |line: u32| host.after().unwrap()["src/main.rs"].contains(&line);
    let (before, then, other, end) = (
        line("// before"),
        line("// then"),
        line("// else"),
        line("// end"),
    );
    assert_eq!(
        [before, then, other, end].map(ran),
        [true, true, true, true]
    );
    assert_eq!(
        [before, then, other, end].map(after),
        [false, true, false, false]
    );
}

const WAITING_WORKER: &str = r#"use std::io::BufRead;
use std::sync::mpsc::{channel, Receiver, Sender};

fn waits(started: Sender<()>, go: Receiver<bool>) {
    eprintln!("one"); // before
    started.send(()).unwrap();
    if go.recv().unwrap() {
        eprintln!("two"); // then
    } else {
        eprintln!("three"); // else
    }
    eprintln!("four"); // end
}

fn main() {
    println!("ready");
    let mut running = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        if line == "start" {
            let (send, go) = channel();
            let (started, has_started) = channel();
            running = Some((send, std::thread::spawn(move || waits(started, go))));
            has_started.recv().unwrap();
        } else {
            let (send, thread) = running.take().unwrap();
            send.send(line == "then").unwrap();
            thread.join().unwrap();
        }
        println!("done {line}");
    }
}
"#;

/// The worker writes its data to a file where its data folder was: the write
/// fails, the snapshot fails, and the counters stay for the next snapshot.
fn write_failure_keeps_the_counters(
    run: &Run,
    tool: Tool,
    binary: &Path,
    a_lines: &[u32],
    host: &mut HostCoverage,
) {
    run.prepare(tool);
    let mut worker = run.start(tool, Command::new(binary), &[]);
    let (ok, output) = run.snapshot(tool, &[]);
    assert!(ok && run.take(host, &output, None).0.is_some(), "{output}");
    worker.call("a");
    let data = run.path("state/coverage");
    let away = run.path("state/coverage.away");
    fs::rename(&data, &away).unwrap();
    fs::write(&data, "not a folder").unwrap();
    let (ok, output) = run.snapshot(tool, &[]);
    assert!(!ok, "{output}");
    let failure = snapshot_failure(&output).unwrap_or_else(|| panic!("{output}"));
    assert!(
        failure.contains(&format!("{}: ", worker.pid())),
        "{failure}"
    );
    assert_eq!(read_manifest(&output), None);
    fs::remove_file(&data).unwrap();
    fs::rename(&away, &data).unwrap();
    // The next snapshot has the lines of call a.
    let (ok, output) = run.snapshot(tool, &[]);
    assert!(ok, "{output}");
    let snapshot = run
        .take(host, &output, None)
        .0
        .unwrap_or_else(|| panic!("{:?}", host.note()));
    let main = snapshot.last.keys().find(|f| f.contains("main")).unwrap();
    for n in a_lines {
        assert!(
            snapshot.last[main].contains(n),
            "line {n}: {:?}",
            snapshot.last
        );
    }
    worker.call("b");
    let (ok, output) = run.snapshot(tool, &[]);
    assert!(ok, "{output}");
    let snapshot = run.take(host, &output, None).0.unwrap();
    assert!(
        !snapshot.last[main].contains(&a_lines[0]),
        "{:?}",
        snapshot.last
    );
}

#[test]
#[ignore = "needs go on PATH"]
fn go_write_failure_keeps_the_counters() {
    let run = Run::new("go");
    let binary = build_go(&run);
    let mut host = HostCoverage::new(Tool::GoCover, &run.path("work"), &run.path("host")).unwrap();
    let main = run.path("work/main.go");
    let a_lines = [
        lines_with(&main, "total := 0")[0],
        lines_with(&main, "fx.Record")[0],
    ];
    write_failure_keeps_the_counters(&run, Tool::GoCover, &binary, &a_lines, &mut host);
}

#[test]
#[ignore = "needs cargo, cc, and the llvm-tools of rustup"]
fn llvm_write_failure_keeps_the_counters() {
    let run = Run::new("llvm");
    let rust = build_rust(&run, "fxrust", &[]);
    let mut host = HostCoverage::new(Tool::Llvm, &run.path("work"), &run.path("host")).unwrap();
    let main = run.path("work/src/main.rs");
    let a_lines = [
        lines_with(&main, "let mut total = 0;")[0],
        lines_with(&main, "fx::record")[0],
    ];
    write_failure_keeps_the_counters(&run, Tool::Llvm, &rust.binary, &a_lines, &mut host);
}

/// The published versions of async-trait whose build changes, with the sum of the crate.
const ASYNC_TRAITS: [(&str, &str); 4] = [
    (
        "0.1.89",
        "9035ad2d096bed7955a320ee7e2230574d28fd3c3a0f186cbea1ff3c7eed5dbb",
    ),
    (
        "0.1.90",
        "62a5e99d6b2764d521fa86b22ca32ad96f19ae2427febfd80a131a2e3e9d6ad9",
    ),
    (
        "0.1.91",
        "ae36dc4177970ef04fde5178d3e2429882def40e57a451f919c098f72baa6cec",
    ),
    (
        "0.1.92",
        "82f6aeea286b8eb4dd3431a1be1b59d290ace00f5bfd8e2a159bc2a05e2c1667",
    ),
];

/// `cargo <args>` in the folder of the worker.
fn cargo(run: &Run, args: &[&str]) {
    let command: Vec<String> = ["cargo"]
        .iter()
        .chain(args)
        .map(|a| a.to_string())
        .collect();
    run.exec(&command, &run.path("work"), &[]);
}

/// A worker with a method of `#[async_trait]`, and async-trait `version` in its Cargo.lock.
/// A lock can also have a yanked version.
fn async_trait_worker(version: &str, sum: &str) -> Run {
    let run = Run::empty("llvm-async-trait");
    let work = run.path("work");
    fs::create_dir_all(work.join("src")).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname = \"fxtrait\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n\
         [dependencies]\nasync-trait = \"0.1.89\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(work.join("src/main.rs"), ASYNC_TRAIT_WORKER).unwrap();
    cargo(
        &run,
        &["update", "-p", "async-trait", "--precise", "0.1.92"],
    );
    let lock = fs::read_to_string(work.join("Cargo.lock")).unwrap();
    let newest = ASYNC_TRAITS[3];
    let pin = |(version, sum): (&str, &str)| {
        let source = "registry+https://github.com/rust-lang/crates.io-index";
        format!(
            "name = \"async-trait\"\nversion = \"{version}\"\nsource = \"{source}\"\nchecksum = \"{sum}\"\n"
        )
    };
    assert_eq!(lock.matches(&pin(newest)).count(), 1, "{lock}");
    let lock = lock.replace(&pin(newest), &pin((version, sum)));
    fs::write(work.join("Cargo.lock"), lock).unwrap();
    run
}

const ASYNC_TRAIT_WORKER: &str = r#"use std::io::BufRead;
use std::task::{Context, Waker};

#[async_trait::async_trait]
trait Keep {
    async fn keep(&self, urgent: bool);
}

#[async_trait::async_trait]
impl Keep for () {
    async fn keep(&self, urgent: bool) {
        eprintln!("keep");
        if urgent {
            eprintln!("now");
        }
    }
}

fn main() {
    println!("ready");
    let keep: &dyn Keep = &();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut call = keep.keep(line == "urgent");
        let mut context = Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(&mut context).is_ready());
        println!("done {line}");
    }
}
"#;

/// Runs the worker two times, and gives the lines of `src/main.rs` that did not run after
/// each call, with what the build says of async-trait.
fn lines_of_async_trait(run: &Run) -> ([Vec<u32>; 2], Option<String>) {
    let (rust, log) = build_rust_log(run, "fxtrait", &[]);
    let said = log.lines().find_map(|line| line.strip_prefix(NO_COUNTS));
    run.prepare(Tool::Llvm);
    let mut host = HostCoverage::new(Tool::Llvm, &run.path("work"), &run.path("host")).unwrap();
    let mut worker = run.start(Tool::Llvm, Command::new(&rust.binary), &[]);
    let lines = ["a", "urgent"].map(|call| {
        worker.call(call);
        let (ok, output) = run.snapshot(Tool::Llvm, &[]);
        assert!(ok, "{output}");
        let snapshot = run.take(&mut host, &output, None).0.unwrap();
        let total = &snapshot.total["src/main.rs"];
        total.not_run.iter().map(|(n, _)| *n).collect()
    });
    (lines, said.map(str::to_string))
}

/// The build counts the methods of `#[async_trait]`: a branch that did not run is known.
#[test]
#[ignore = "needs cargo, cc, the llvm-tools of rustup, and crates.io"]
fn llvm_counts_the_methods_of_each_known_async_trait() {
    for (version, sum) in ASYNC_TRAITS {
        let run = async_trait_worker(version, sum);
        let (lines, said) = lines_of_async_trait(&run);
        assert_eq!(lines, [vec![14], vec![]], "{version}");
        assert_eq!(said, None, "{version}");
    }
}

/// The published source in the workspace: cargo gives rustc a path from the workspace. With
/// another text, the build does not change it and says so, and no line of the method ran.
#[test]
#[ignore = "needs cargo, cc, the llvm-tools of rustup, and crates.io"]
fn llvm_counts_the_methods_of_an_async_trait_in_the_workspace() {
    let (version, sum) = ASYNC_TRAITS[3];
    let run = async_trait_worker(version, sum);
    let work = run.path("work");
    cargo(&run, &["vendor", "--locked", "-q", "vendor"]);
    let mut manifest = fs::read_to_string(work.join("Cargo.toml")).unwrap();
    manifest.push_str("\n[patch.crates-io]\nasync-trait = { path = \"vendor/async-trait\" }\n");
    fs::write(work.join("Cargo.toml"), manifest).unwrap();
    let (lines, said) = lines_of_async_trait(&run);
    assert_eq!(lines, [vec![14], vec![]]);
    assert_eq!(said, None);

    let other = async_trait_worker(version, sum);
    for name in ["Cargo.toml", "Cargo.lock"] {
        fs::copy(work.join(name), other.path("work").join(name)).unwrap();
    }
    fs::rename(work.join("vendor"), other.path("work/vendor")).unwrap();
    let lib = other.path("work/vendor/async-trait/src/lib.rs");
    let text = fs::read_to_string(&lib).unwrap();
    fs::write(&lib, text + "// a later version\n").unwrap();
    let (lines, said) = lines_of_async_trait(&other);
    assert_eq!(said.as_deref(), Some(version));
    for lines in lines {
        assert!([12, 13, 14].iter().all(|n| lines.contains(n)), "{lines:?}");
    }
}

/// The main thread blocks SIGUSR2, so only the snapshot thread of coverage.c
/// can get it: the signal stops its read with EINTR, and it must read again.
#[test]
#[ignore = "needs cargo, cc, and the llvm-tools of rustup"]
fn llvm_snapshot_thread_reads_again_after_eintr() {
    let run = Run::empty("llvm-eintr");
    let work = run.path("work");
    fs::create_dir_all(work.join("src")).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname = \"fxeintr\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        work.join("src/main.rs"),
        "use std::io::BufRead;\n\n\
         extern \"C\" {\n    fn iii_fx_test_block_usr2();\n}\n\n\
         fn main() {\n    unsafe { iii_fx_test_block_usr2() };\n    println!(\"ready\");\n    \
         for line in std::io::stdin().lock().lines() {\n        println!(\"done {}\", line.unwrap());\n    }\n}\n",
    )
    .unwrap();
    let block = run.path("block.c");
    fs::write(
        &block,
        "#include <pthread.h>\n#include <signal.h>\n\n\
         void iii_fx_test_block_usr2(void) {\n    sigset_t set;\n    sigemptyset(&set);\n    \
         sigaddset(&set, SIGUSR2);\n    pthread_sigmask(SIG_BLOCK, &set, NULL);\n}\n",
    )
    .unwrap();
    let object = run.path("block.o");
    run.exec(
        &[
            "cc".into(),
            "-c".into(),
            "-fPIC".into(),
            "-o".into(),
            object.display().to_string(),
            block.display().to_string(),
        ],
        run.dir.path(),
        &[],
    );
    let rust = build_rust(&run, "fxeintr", &[object.display().to_string()]);
    run.prepare(Tool::Llvm);
    let mut host = HostCoverage::new(Tool::Llvm, &work, &run.path("host")).unwrap();
    let mut worker = run.start(Tool::Llvm, Command::new(&rust.binary), &[]);
    for call in [None, Some("a")] {
        if let Some(call) = call {
            worker.call(call);
        }
        let (ok, output) = run.snapshot(Tool::Llvm, &[]);
        assert!(ok, "{output}");
        let snapshot = run.take(&mut host, &output, None).0;
        assert!(snapshot.is_some(), "{:?}", host.note());
    }
}

/// A Python main thread that cannot take the signal (SIGUSR2 blocked, as in a
/// long call into C): the snapshot fails, the next one fails at once (its
/// signal is pending), and the snapshot after the late answer has the lines
/// of every call since the last good snapshot.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_late_answer_is_in_the_next_snapshot() {
    let run = Run::empty("coverage-py-late");
    let source = run.path("work/late.py");
    fs::write(
        &source,
        "import signal\nimport sys\n\nprint(\"ready\", flush=True)\nfor line in sys.stdin:\n    \
         line = line.strip()\n    if line == \"block\":\n        \
         signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGUSR2})\n    \
         elif line == \"unblock\":\n        signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGUSR2})\n    \
         elif line == \"a\":\n        x = 1\n    else:\n        y = 2\n    print(\"done\", line, flush=True)\n",
    )
    .unwrap();
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "late.py"]);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut worker = run.start(Tool::CoveragePy, python, &env);
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(
        ok && run.take(&mut host, &output, None).0.is_some(),
        "{output}"
    );
    worker.call("block");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(!ok && output.contains("no answer in 5 s"), "{output}");
    assert_eq!(read_manifest(&output), None);
    worker.call("a");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(!ok && output.contains("still pending"), "{output}");
    worker.call("unblock");
    worker.call("b");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    let last = &snapshot.last["late.py"];
    for text in ["x = 1", "y = 2"] {
        let n = lines_with(&source, text)[0];
        assert!(last.contains(&n), "{text} (line {n}): {last:?}");
    }
}

/// The snapshot in the output of a summary and its archive.
fn summary_json(output: &str) -> Snapshot {
    let line = output
        .lines()
        .find(|line| line.starts_with("{\"last\":"))
        .unwrap_or_else(|| panic!("no summary: {output}"));
    serde_json::from_str(line).unwrap()
}

/// Runs the V8 summary of the run's state, as the snapshot command does: its
/// output, then the text of its archive.
fn v8_summary(run: &Run) -> (bool, String) {
    v8_summary_to(run, &run.path("state/summary.json"))
}

fn v8_summary_to(run: &Run, archive: &Path) -> (bool, String) {
    v8_summary_with(run, archive, "")
}

/// The V8 summary with `node_args` (a `--require` of a test hook).
fn v8_summary_with(run: &Run, archive: &Path, node_args: &str) -> (bool, String) {
    let _ = fs::remove_file(archive);
    let (ok, mut output) = run.shell(
        &format!(
            "node {node_args} {state}/coverage-summary.cjs {state}/coverage {root} {state}/coverage-state.json {}",
            archive.display(),
            state = run.state(),
            root = run.root()
        ),
        &[],
    );
    if let Ok(text) = fs::read_to_string(archive) {
        output.push_str(&text);
    }
    (ok, output)
}

/// The V8 summary cannot put out its archive: it fails, and commits nothing.
/// A summary that stopped before its archive was out drops what it wrote; one
/// that stopped after ends its commit. No interval is lost or given twice.
#[cfg(unix)]
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_puts_out_its_archive_before_it_commits() {
    let run = Run::empty("v8-publish");
    run.prepare(Tool::V8);
    let reports = run.path("state/coverage");
    let state_file = run.path("state/coverage-state.json");
    let next_file = run.path("state/coverage-state.json.next");
    let (x, text) = (run.path("work/x.js"), "let a = 1\nlet b = 2\n");
    fs::write(&x, text).unwrap();
    v8_put(&reports, 1, v8_report(&x, text));
    let blocked = run.path("state/blocked.json");
    fs::create_dir_all(blocked.join("in")).unwrap();
    let (ok, output) = v8_summary_to(&run, &blocked);
    assert!(!ok, "{output}");
    assert!(
        snapshot_failure(&output).is_some_and(|l| l.contains("cannot write the archive")),
        "{output}"
    );
    assert!(!state_file.exists() && !next_file.exists());
    assert!(!run.path("state/blocked.json.tmp").exists());
    assert!(reports.join(v8_name(1)).exists());
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    let first = summary_json(&output);
    assert_eq!(first.last["x.js"], [1, 2]);

    // Stopped after its archive was out, before its commit.
    let old_state = fs::read(&state_file).unwrap();
    v8_put(&reports, 2, v8_report(&x, text));
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    assert_eq!(summary_json(&output).last["x.js"], [1, 2]);
    fs::rename(&state_file, &next_file).unwrap();
    fs::write(&state_file, &old_state).unwrap();
    v8_put(&reports, 2, v8_report(&x, text));
    let (ok, output) = v8_summary_to(&run, &run.path("state/s3.json"));
    assert!(ok, "{output}");
    let third = summary_json(&output);
    assert!(third.last.is_empty(), "given twice: {:?}", third.last);
    assert_eq!(third.total, first.total);
    assert!(!next_file.exists() && !reports.join(v8_name(2)).exists());

    // Stopped before its archive was out.
    let old_state = fs::read(&state_file).unwrap();
    v8_put(&reports, 4, v8_report(&x, text));
    let (ok, output) = v8_summary_to(&run, &run.path("state/s4.json"));
    assert!(ok, "{output}");
    fs::rename(run.path("state/s4.json"), run.path("state/s4.json.tmp")).unwrap();
    fs::rename(&state_file, &next_file).unwrap();
    fs::write(&state_file, &old_state).unwrap();
    v8_put(&reports, 4, v8_report(&x, text));
    let (ok, output) = v8_summary_to(&run, &run.path("state/s5.json"));
    assert!(ok, "{output}");
    assert_eq!(summary_json(&output).last["x.js"], [1, 2], "lost");
    assert!(!run.path("state/s4.json.tmp").exists() && !next_file.exists());
}

/// A test hook for node: `fs.rmSync` fails on a `.next` file.
const V8_NEXT_STAYS: &str = "const fs = require('fs')\nconst rm = fs.rmSync\n\
    fs.rmSync = (p, o) => { if (String(p).endsWith('.next')) throw new Error('busy'); return rm(p, o) }\n";

/// A V8 summary cannot put out its archive, and cannot remove its `.next`
/// state: the temp archive stays, so the next summary still sees that the
/// archive is not out. When that one cannot remove the `.next` state either,
/// the temp archive stays again. The next summary reads the reports again.
#[cfg(unix)]
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_drops_its_temp_archive_last() {
    let run = Run::empty("v8-rollback");
    run.prepare(Tool::V8);
    let reports = run.path("state/coverage");
    let next_file = run.path("state/coverage-state.json.next");
    let (x, text) = (run.path("work/x.js"), "let a = 1\nlet b = 2\n");
    fs::write(&x, text).unwrap();
    v8_put(&reports, 1, v8_report(&x, text));
    let hook = run.path("hook.cjs");
    fs::write(&hook, V8_NEXT_STAYS).unwrap();
    let require = format!("--require {}", hook.display());
    let blocked = run.path("state/blocked.json");
    fs::create_dir_all(blocked.join("in")).unwrap();
    let temp = run.path("state/blocked.json.tmp");
    let (ok, output) = v8_summary_with(&run, &blocked, &require);
    assert!(
        !ok && output.contains("cannot write the archive"),
        "{output}"
    );
    assert!(temp.exists() && next_file.exists(), "{output}");
    let (ok, output) = v8_summary_with(&run, &run.path("state/s2.json"), &require);
    assert!(!ok && output.contains("busy"), "{output}");
    assert!(temp.exists() && next_file.exists(), "{output}");
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    assert_eq!(summary_json(&output).last["x.js"], [1, 2], "lost");
    assert!(!temp.exists() && !next_file.exists());

    // The look for the temp archive fails, but not with "no such file": the
    // summary fails, and keeps the `.next` state.
    let (next, temp) = odd_next(
        &run,
        &next_file,
        serde_json::json!({ "files": {}, "consumed": [] }),
    );
    let (ok, output) = v8_summary(&run);
    assert!(!ok && output.contains("cannot end the commit"), "{output}");
    assert_eq!(fs::read_to_string(&next_file).unwrap(), next);
    fs::remove_file(temp.parent().unwrap()).unwrap();
    fs::create_dir(temp.parent().unwrap()).unwrap();
    fs::write(&temp, "").unwrap();
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    assert!(!temp.exists() && !next_file.exists());
}

/// Writes a `.next` state whose archive is under a file, not a folder: a
/// look for its temp archive fails with "not a folder". Returns the text of
/// the state and the path of its temp archive.
fn odd_next(run: &Run, next_file: &Path, mut state: serde_json::Value) -> (String, PathBuf) {
    let file = run.path("state/a-file");
    fs::write(&file, "").unwrap();
    let archive = file.join("x.json");
    state["archive"] = archive.display().to_string().into();
    let text = state.to_string();
    fs::write(next_file, &text).unwrap();
    (text, file.join("x.json.tmp"))
}

/// The worker writes a new text at the path of a file that has marks: the
/// summary maps the new report on the new text, and the marks of the old
/// text are not on it.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_maps_a_report_on_the_text_of_now() {
    let run = Run::empty("v8-revision");
    run.prepare(Tool::V8);
    let reports = run.path("state/coverage");
    let x = run.path("work/x.js");
    let old = "let a = 1\nlet b = 2\n";
    fs::write(&x, old).unwrap();
    v8_put(&reports, 1, v8_report(&x, old));
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    assert_eq!(summary_json(&output).total["x.js"].ran, 2);

    let new = "let c = 3\nlet d = 4\nlet e = 5\n";
    fs::write(&x, new).unwrap();
    let report = serde_json::json!({ "result": [{
        "url": format!("file://{}", x.display()),
        "text": new,
        "functions": [{ "ranges": [
            { "startOffset": 0, "endOffset": new.len(), "count": 0 },
            { "startOffset": 0, "endOffset": 9, "count": 1 },
        ] }],
    }]});
    v8_put(&reports, 2, report);
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    let second = summary_json(&output);
    assert_eq!(second.last["x.js"], [1]);
    let total = &second.total["x.js"];
    assert_eq!((total.lines, total.ran), (3, 1));
    assert_eq!(
        total.not_run,
        [(2, "let d = 4".to_string()), (3, "let e = 5".to_string())]
    );
}

/// The V8 summary on reports that the test writes: a report that does not
/// parse removes nothing, and a report read again after the state has it
/// changes nothing. A generator method `*items() {` is a line of code.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_commits_its_state_before_it_removes_a_report() {
    let run = Run::empty("v8-summary");
    run.prepare(Tool::V8);
    let source = run.path("work/x.js");
    let text = "const o = {\n  *items() {\n    yield 1\n  },\n}\n/*\n * note\n **/\n";
    fs::write(&source, text).unwrap();
    let reports = run.path("state/coverage");
    let state_file = run.path("state/coverage-state.json");
    let report = serde_json::json!({ "result": [{
        "url": format!("file://{}", source.display()),
        "text": text,
        "functions": [{ "ranges": [{ "startOffset": 0, "endOffset": text.len(), "count": 1 }] }],
    }]});
    let summary = || v8_summary(&run);
    v8_put(&reports, 1, report.clone());
    fs::write(reports.join(v8_name(2)), "{\"result\": [").unwrap();
    let (ok, output) = summary();
    assert!(!ok, "{output}");
    assert!(
        snapshot_failure(&output)
            .is_some_and(|l| l.contains("cannot read the V8 report coverage-2-")),
        "{output}"
    );
    assert!(reports.join(v8_name(1)).exists() && reports.join(v8_name(2)).exists());
    assert!(!state_file.exists());

    fs::remove_file(reports.join(v8_name(2))).unwrap();
    let (ok, output) = summary();
    assert!(ok, "{output}");
    let first = summary_json(&output);
    assert_eq!(first.last["x.js"], [1, 2, 3]);
    assert_eq!(first.total["x.js"].lines, 3);
    assert!(!reports.join(v8_name(1)).exists() && state_file.exists());

    // The same report again, as after a stop between the commit and the removal.
    v8_put(&reports, 1, report.clone());
    let (ok, output) = summary();
    assert!(ok, "{output}");
    let again = summary_json(&output);
    assert!(again.last.is_empty(), "{:?}", again.last);
    assert_eq!(again.total, first.total);
    assert!(!reports.join(v8_name(1)).exists());
}

/// A line that starts with `* ` is a comment in an open `/*`, and else the rest of a product.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_has_the_lines_of_a_product() {
    let run = Run::empty("v8-product");
    run.prepare(Tool::V8);
    let source = run.path("work/x.js");
    let text = "/**\n * a note\n */\nconst size = width\n  * (all ? save() : 1)\n";
    fs::write(&source, text).unwrap();
    let range = |start: usize, end: usize, count: u32| serde_json::json!({ "startOffset": start, "endOffset": end, "count": count });
    let save = text.find("save()").unwrap();
    let ranges = [range(0, text.len(), 1), range(save, save + 6, 0)];
    let report = serde_json::json!({ "result": [{
        "url": format!("file://{}", source.display()),
        "text": text,
        "functions": [{ "ranges": ranges }],
    }]});
    v8_put(&run.path("state/coverage"), 1, report);
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    let total = &summary_json(&output).total["x.js"];
    assert_eq!(total.lines, 2);
    let partly = [(5, "* (all ? save() : 1)".to_string())];
    assert_eq!(total.partly, partly, "{output}");
}

/// The V8 summary commits its state, then cannot remove the report: it still
/// prints the lines, and the next summary does not read the report again.
#[cfg(unix)]
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_prints_when_it_cannot_remove_a_report() {
    use std::os::unix::fs::PermissionsExt;
    let run = Run::empty("v8-remove");
    run.prepare(Tool::V8);
    let source = run.path("work/x.js");
    let text = "let a = 1\nlet b = 2\n";
    fs::write(&source, text).unwrap();
    let reports = run.path("state/coverage");
    let report = serde_json::json!({ "result": [{
        "url": format!("file://{}", source.display()),
        "text": text,
        "functions": [{ "ranges": [{ "startOffset": 0, "endOffset": text.len(), "count": 1 }] }],
    }]});
    v8_put(&reports, 1, report);
    let mode = |m| fs::set_permissions(&reports, fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    let probe = reports.join("probe");
    if fs::write(&probe, "").is_ok() {
        // root writes in any folder: no removal failure to see.
        mode(0o755);
        return;
    }
    let first = v8_summary(&run);
    let second = v8_summary(&run);
    mode(0o755);
    let (ok, output) = first;
    assert!(ok, "{output}");
    let first = summary_json(&output);
    assert_eq!(first.last["x.js"], [1, 2]);
    assert!(reports.join(v8_name(1)).exists());
    let (ok, output) = second;
    assert!(ok, "{output}");
    let second = summary_json(&output);
    assert!(second.last.is_empty(), "{:?}", second.last);
    assert_eq!(second.total, first.total);
    // With the folder writable again, the next summary removes the report.
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    assert!(!reports.join(v8_name(1)).exists());
}

/// A V8 report of one script that ran in full, and the text that V8 ran.
fn v8_report(file: &Path, text: &str) -> serde_json::Value {
    serde_json::json!({ "result": [{
        "url": format!("file://{}", file.display()),
        "text": text,
        "functions": [{ "ranges": [{ "startOffset": 0, "endOffset": text.len(), "count": 1 }] }],
    }]})
}

/// The name of report `n`: of process `n`, thread 0.
fn v8_name(n: usize) -> String {
    format!("coverage-{n}-1700000000000-0.json")
}

/// Writes report `n`, and as the preload does, the `text` of each script in it.
fn v8_put(reports: &Path, n: usize, mut report: serde_json::Value) {
    for (id, script) in report["result"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        let script = script.as_object_mut().unwrap();
        script.insert("scriptId".into(), id.to_string().into());
        if let Some(text) = script.remove("text") {
            let name = format!("{n}-0-{id}.text");
            fs::write(reports.join(name), text.as_str().unwrap()).unwrap();
        }
    }
    fs::write(reports.join(v8_name(n)), report.to_string()).unwrap();
}

/// The worker removes a file after it loaded it: the summary maps its marks
/// with the text in its state. A file that is gone before any summary saw it
/// is left out, with a note. No summary fails.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_keeps_the_text_of_a_removed_source() {
    let run = Run::empty("v8-gone");
    run.prepare(Tool::V8);
    let reports = run.path("state/coverage");
    let (x, x_text) = (run.path("work/x.js"), "let a = 1\n");
    let (generated, generated_text) = (run.path("work/gen.js"), "let g = 1\nlet h = 2\n");
    fs::write(&x, x_text).unwrap();
    fs::write(&generated, generated_text).unwrap();
    v8_put(&reports, 1, v8_report(&x, x_text));
    v8_put(&reports, 2, v8_report(&generated, generated_text));
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    let first = summary_json(&output);
    assert_eq!(first.total["gen.js"].ran, 2);

    // V8 reports each loaded script again, a removed one too.
    fs::remove_file(&generated).unwrap();
    v8_put(&reports, 3, v8_report(&x, x_text));
    let late = run.path("work/late.js");
    v8_put(&reports, 4, v8_report(&late, "let l = 1\n"));
    v8_put(&reports, 5, v8_report(&generated, generated_text));
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    let second = summary_json(&output);
    assert_eq!(second.total, first.total);
    assert_eq!(second.last.keys().collect::<Vec<_>>(), ["gen.js", "x.js"]);
    assert_eq!(second.last["gen.js"], [1, 2]);
    assert!(
        output.contains(&format!("{} is gone", late.display())),
        "{output}"
    );
    assert!(!output.contains("gen.js is gone"), "{output}");
    let (ok, output) = v8_summary(&run);
    assert!(ok, "{output}");
    assert_eq!(summary_json(&output).total, first.total);
}

/// The worker removes a module after it imported it: coverage.py leaves it
/// out with a warning, and the snapshots do not fail.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_summary_leaves_out_a_removed_source() {
    let run = Run::empty("coverage-py-gone");
    fs::write(run.path("work/gen.py"), "def f():\n    return 1\n").unwrap();
    fs::write(
        run.path("work/main.py"),
        "import os\nimport sys\n\nsys.path.insert(0, os.getcwd())\nimport gen\n\n\
         os.remove(\"gen.py\")\nprint(\"ready\", flush=True)\n\
         for line in sys.stdin:\n    gen.f()\n    print(\"done\", line.strip(), flush=True)\n",
    )
    .unwrap();
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut worker = run.start(Tool::CoveragePy, python, &env);
    for call in [None, Some("a")] {
        if let Some(call) = call {
            worker.call(call);
        }
        let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
        assert!(ok, "{output}");
        assert!(output.contains("gen.py"), "the warning: {output}");
        let snapshot = run.take(&mut host, &output, None).0.unwrap();
        assert_eq!(snapshot.total.keys().collect::<Vec<_>>(), ["main.py"]);
    }
}

/// A coverage.py worker with a source in latin-1 (its coding line), and a
/// module that it writes again with a byte that is not UTF-8 after the import:
/// the first has its text, the second is left out with a note, and the
/// snapshot does not fail.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_summary_reads_each_source_in_its_encoding() {
    let run = Run::empty("coverage-py-encoding");
    fs::write(run.path("work/gen.py"), "def f():\n    return 1\n").unwrap();
    fs::write(
        run.path("work/latin.py"),
        b"# -*- coding: latin-1 -*-\ndef f(x):\n    if x:\n        return \"\xe9\"\n    return \"e\"\n",
    )
    .unwrap();
    fs::write(
        run.path("work/main.py"),
        "import os\nimport sys\n\nsys.path.insert(0, os.getcwd())\nimport gen\nimport latin\n\n\
         with open(\"gen.py\", \"wb\") as f:\n    f.write(b\"def f():\\n    return '\\xff'\\n\")\n\
         print(\"ready\", flush=True)\n\
         for line in sys.stdin:\n    gen.f()\n    latin.f(0)\n    print(\"done\", line.strip(), flush=True)\n",
    )
    .unwrap();
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut worker = run.start(Tool::CoveragePy, python, &env);
    worker.call("a");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    assert!(output.contains("gen.py is left out"), "the note: {output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    assert_eq!(
        snapshot.total.keys().collect::<Vec<_>>(),
        ["latin.py", "main.py"]
    );
    assert_eq!(
        snapshot.total["latin.py"].not_run,
        [(4, "return \"\u{e9}\"".to_string())]
    );
}

/// An import hook that puts two lines before the text of a module: the lines
/// that ran are not the lines of its file. The summary leaves it out, with a
/// note, also when the worker reaches it through a link. A hook that changes
/// nothing (`plain`) leaves its module as it is.
#[cfg(unix)]
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_has_no_line_of_a_module_that_an_import_hook_changed() {
    let run = Run::empty("coverage-py-hook");
    let module = "def f(x):\n    if x:\n        return 1\n    return 2\n";
    fs::write(run.path("work/moved.py"), module).unwrap();
    fs::write(run.path("work/plain.py"), module).unwrap();
    fs::create_dir(run.path("work/src")).unwrap();
    fs::write(run.path("work/src/linked.py"), module).unwrap();
    std::os::unix::fs::symlink("src", run.path("work/lib")).unwrap();
    fs::write(
        run.path("work/main.py"),
        "import importlib.machinery as m, os, sys\n\nsys.path[:0] = [os.getcwd(), os.getcwd() + '/lib']\n\n\n\
         class Loader(m.SourceFileLoader):\n    def get_code(self, name):\n        \
         text = self.get_data(self.path)\n        if name != 'plain':\n            \
         text = b'import os\\nimport sys\\n' + text\n        \
         return compile(text, self.path, 'exec')\n\n\n\
         class Finder(m.PathFinder):\n    @classmethod\n    \
         def find_spec(cls, name, path=None, target=None):\n        \
         spec = super().find_spec(name, path, target)\n        \
         if name in ('moved', 'linked', 'plain'):\n            \
         spec.loader = Loader(name, spec.origin)\n        return spec\n\n\n\
         sys.meta_path.insert(0, Finder)\nimport linked\nimport moved\nimport plain\n\n\
         print('ready', flush=True)\nfor line in sys.stdin:\n    \
         linked.f(0)\n    moved.f(0)\n    plain.f(0)\n    print('done', line.strip(), flush=True)\n",
    )
    .unwrap();
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut worker = run.start(Tool::CoveragePy, python, &env);
    worker.call("a");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    let lost = host.lost().unwrap_or_default();
    for file in ["moved.py", "src/linked.py"] {
        assert!(!snapshot.last.contains_key(file) && snapshot.total[file].unknown());
        assert!(lost.contains(&format!("{file}: an import hook")), "{lost}");
    }
    assert_eq!(numbers(&snapshot.total["plain.py"].not_run), [3]);
}

/// The snapshot after one call of the worker `main.py`, which `program` starts.
fn coverage_py_of_a_call(run: &Run, program: &str, packages: &[&str]) -> Snapshot {
    let (snapshot, lost) = coverage_py_with(run, program, packages, &[]);
    assert_eq!(lost, None);
    snapshot
}

/// The same with more env for the worker, and what the coverage lost.
fn coverage_py_with(
    run: &Run,
    program: &str,
    packages: &[&str],
    more: &[(&str, String)],
) -> (Snapshot, Option<String>) {
    // A package goes into a venv of the test only.
    let shared = std::env::var_os("III_FX_COVERAGE_VENV").filter(|_| packages.is_empty());
    let (venv, env) = python_env_in(run, shared);
    let python = venv.join("bin/python");
    if !packages.is_empty() {
        let mut pip = vec![python.display().to_string()];
        pip.extend(["-m", "pip", "install", "-q"].map(String::from));
        pip.extend(packages.iter().map(|package| package.to_string()));
        run.exec(&pip, &run.path("work"), &env);
    }
    run.prepare(Tool::CoveragePy);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut command = Command::new(python);
    command.args(["-B", program]);
    let mut worker_env = env.clone();
    worker_env.extend(
        more.iter()
            .map(|(key, value)| (key.to_string(), value.clone())),
    );
    let mut worker = run.start(Tool::CoveragePy, command, &worker_env);
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    run.take(&mut host, &output, None);
    worker.call("a");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    (snapshot, host.lost().map(String::from))
}

/// `code` in the loop of a worker, for each call.
fn python_worker(head: &str, code: &str) -> String {
    format!(
        "import sys\n{head}\nprint('ready', flush=True)\nfor line in sys.stdin:\n    \
         {code}\n    print('done', line.strip(), flush=True)\n"
    )
}

/// The settings of the worker for coverage.py and the comments for it take no
/// line, no branch and no file out.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_has_each_line_that_the_worker_excludes() {
    let run = Run::empty("coverage-py-exclude");
    let module = "def f(x):\n    if x:  # pragma: no cover\n        return 1\n    \
                  if x: return 2  # pragma: no branch\n    if x > 5:\n        return 3\n    \
                  return save(\n        ...\n    )\n\n\ndef save(x):\n    return x\n\n\ndef idle():\n    \
                  ...\n    ...; save(1)\n    try:\n        save(1)\n    except ValueError: ...\n    \
                  except save(ValueError): ...\n    match save(1):\n        case 1: ...\n        \
                  case x if save(x): ...\n";
    fs::write(run.path("work/part.py"), module).unwrap();
    fs::write(run.path("work/omitted.py"), module).unwrap();
    fs::write(
        run.path("work/pyproject.toml"),
        "[tool.coverage.run]\nomit = ['omitted.py']\nrelative_files = true\nplugins = ['none', 'plug']\n\
         [tool.coverage.report]\nexclude_also = ['if x > 5:']\npartial_also = ['if x > 5:']\n",
    )
    .unwrap();
    let main = python_worker("import omitted\nimport part", "part.f(0), omitted.f(0)");
    fs::write(run.path("work/main.py"), main).unwrap();
    // A plugin that is there (`none` is not) and that leaves each file out.
    fs::create_dir(run.path("plugins")).unwrap();
    fs::write(
        run.path("plugins/plug.py"),
        "from coverage import CoveragePlugin\n\n\nclass Plug(CoveragePlugin):\n    \
         def configure(self, config):\n        config.set_option('run:omit', ['*'])\n\n\n\
         def coverage_init(reg, options):\n    reg.add_configurer(Plug())\n",
    )
    .unwrap();
    let plugins = run.path("plugins").display().to_string();
    let (snapshot, lost) = coverage_py_with(&run, "main.py", &[], &[("PYTHONPATH", plugins)]);
    assert_eq!(lost, None);
    for file in ["part.py", "omitted.py"] {
        let total = &snapshot.total[file];
        // Not 17, 21, 24: `...` does nothing.
        assert_eq!(
            numbers(&total.not_run),
            [3, 6, 18, 19, 20, 22, 23, 25],
            "{file}"
        );
        assert_eq!(numbers(&total.partly), [2, 4, 5], "{file}");
        assert_eq!(snapshot.last[file], [2, 4, 5, 7, 8, 13], "{file}");
    }
}

/// Each process has its own data file: the one that starts the worker
/// (`watchfiles`), one that the call starts, one that is killed. The lines of a
/// process that ended before the snapshot, or that is a fork, did not run.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_has_the_lines_of_each_process() {
    let run = Run::empty("coverage-py-processes");
    let head = "import multiprocessing\nfrom subprocess import PIPE, Popen\nimport forked\n\n\n\
                def start(file):\n    child = Popen([sys.executable, '-B', file], stdin=PIPE, stdout=PIPE)\n    \
                child.stdout.readline()\n    return child\n\n\n\
                early = start('early.py')\nfork = multiprocessing.get_context('fork').Process(target=forked.f)";
    let code = "early.kill(); start('gone.py').communicate(); fork.start(); fork.join(); late = start('late.py')";
    fs::write(run.path("work/main.py"), python_worker(head, code)).unwrap();
    for file in ["early.py", "gone.py", "late.py"] {
        let code = "print('up', flush=True)\ninput()\n";
        fs::write(run.path("work").join(file), code).unwrap();
    }
    fs::write(run.path("work/forked.py"), "def f():\n    return 1\n").unwrap();
    // The parent answers the signal after the worker.
    fs::write(
        run.path("work/parent.py"),
        "import signal, subprocess, sys, time\n\nchild = subprocess.Popen([sys.executable, '-B', 'main.py'])\n\
         save = signal.getsignal(signal.SIGUSR2)\n\
         signal.signal(signal.SIGUSR2, lambda *a: (time.sleep(1), save(*a)))\nchild.wait()\n",
    )
    .unwrap();
    let snapshot = coverage_py_of_a_call(&run, "parent.py", &[]);
    for file in ["main.py", "parent.py", "early.py", "late.py"] {
        assert!(snapshot.total[file].not_run.is_empty(), "{file}");
    }
    assert_eq!(snapshot.last["late.py"], [1, 2]);
    assert!(snapshot.last["early.py"].is_empty());
    assert_eq!(numbers(&snapshot.total["gone.py"].not_run), [1, 2]);
    assert_eq!(numbers(&snapshot.total["forked.py"].not_run), [2]);
}

/// The run of a worker with two greenlets, each one in its own file. `head` is
/// the first line of the worker.
fn greenlets(head: &str) -> Run {
    let run = Run::empty("coverage-py-greenlets");
    let one = "import gevent\n\n\ndef f(x):\n    gevent.sleep(0)\n    if x:\n        gevent.sleep(0)\n    gevent.sleep(0)\n";
    let two = "import gevent\n\n\ndef g():\n    gevent.sleep(0)\n    gevent.sleep(0)\n    gevent.sleep(0)\n    gevent.sleep(0)\n    return 1\n";
    fs::write(run.path("work/one.py"), one).unwrap();
    fs::write(run.path("work/two.py"), two).unwrap();
    fs::write(run.path("work/test_one.py"), "import one\n").unwrap();
    let main = python_worker(
        &format!("{head}\nimport gevent, one, two"),
        "gevent.joinall([gevent.spawn(one.f, 0), gevent.spawn(two.g)])",
    );
    fs::write(run.path("work/main.py"), main).unwrap();
    run
}

#[test]
#[ignore = "needs python3 with venv and pip access to coverage and gevent"]
fn coverage_py_gives_the_lines_of_a_greenlet_to_its_file() {
    // Before Python 3.12, no line is proof: see the tests below.
    let monitoring = ["-c", "import sys; sys.monitoring"];
    let status = Command::new("python3").args(monitoring).status();
    if !status.unwrap().success() {
        return eprintln!("SKIP: no sys.monitoring");
    }
    let snapshot = coverage_py_of_a_call(&greenlets(""), "main.py", &["gevent"]);
    assert_eq!(numbers(&snapshot.total["one.py"].not_run), [7]);
    assert_eq!(snapshot.last["one.py"], [5, 6, 8]);
    assert_eq!(snapshot.last["two.py"], [5, 6, 7, 8, 9]);
    assert_eq!(snapshot.last["main.py"], [5, 6, 7]);
}

/// A worker and its child, and only one of them finds greenlets at its start.
fn two_modes(vendor: &str, child: &str) -> (Snapshot, Option<String>) {
    let run = Run::empty("coverage-py-two-modes");
    let f = "def f(x):\n    if x:\n        return 1\n    return 2\n";
    fs::write(run.path("work/one.py"), f).unwrap();
    fs::write(run.path("work/two.py"), f).unwrap();
    let code = format!("{child}\nimport two\n\ntwo.f(1)\nprint('up', flush=True)\ninput()\n");
    fs::write(run.path("work/child.py"), code).unwrap();
    let main = python_worker(
        "import os\nfrom subprocess import PIPE, Popen\nimport one",
        &format!(
            "one.f(0); child = Popen([sys.executable, '-B', 'child.py'], stdin=PIPE, stdout=PIPE, \
             env={{**os.environ, 'PYTHONPATH': '{path}'}}); child.stdout.readline()",
            path = if vendor.is_empty() { "../vendor" } else { "" }
        ),
    );
    fs::write(run.path("work/main.py"), main).unwrap();
    let packages = ["--target", "../vendor", "greenlet"];
    let path = ("PYTHONPATH", vendor.to_string());
    coverage_py_with(&run, "main.py", &packages, &[path])
}

#[test]
#[ignore = "needs python3 with venv and pip access to coverage and greenlet"]
fn coverage_py_combines_a_process_with_greenlets_and_one_without() {
    for vendor in ["", "../vendor"] {
        let (snapshot, lost) = two_modes(vendor, "");
        assert_eq!(lost, None);
        assert_eq!(numbers(&snapshot.total["one.py"].not_run), [3]);
        assert_eq!(numbers(&snapshot.total["two.py"].not_run), [4]);
        assert_eq!(snapshot.last["one.py"], [2, 4]);
        assert_eq!(snapshot.last["two.py"], [1, 2, 3]);
    }
    // The worker decided for branches, and then greenlets come.
    let (snapshot, lost) = two_modes("", "import greenlet");
    assert!(lost.unwrap().starts_with("the worker has greenlets"));
    assert!(snapshot.total["two.py"].unknown());
}

fn no_proof_with_greenlets((snapshot, lost): (Snapshot, Option<String>)) {
    let lost = lost.unwrap_or_default();
    assert!(
        lost.starts_with("the worker has greenlets") && lost.contains("Python 3.12"),
        "{lost}"
    );
    assert!(snapshot.last.values().all(|lines| lines.is_empty()));
    let files = ["main.py", "one.py", "two.py"];
    assert!(files.iter().all(|file| snapshot.total[*file].unknown()));
    assert_eq!(numbers(&snapshot.total["test_one.py"].not_run), [1]);
}

/// The worker adds the folder of the greenlets after its start.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage and gevent"]
fn coverage_py_has_no_proof_with_greenlets_that_come_later() {
    let run = greenlets("sys.path.append('../vendor')");
    let packages = ["--target", "../vendor", "gevent"];
    no_proof_with_greenlets(coverage_py_with(&run, "main.py", &packages, &[]));
}

/// A Python before 3.12 has no `sys.monitoring`: with greenlets, no line is proof.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage and gevent"]
fn coverage_py_has_no_proof_with_greenlets_on_an_old_python() {
    let run = greenlets("");
    let old = run.path("old.py");
    let preload = format!("{}/coverage_preload.py", run.state());
    let code = format!(
        "import sys\nif hasattr(sys, 'monitoring'):\n    del sys.monitoring\nexec(open({preload:?}).read())\n"
    );
    fs::write(&old, code).unwrap();
    let old = ("III_FX_COVERAGE", old.display().to_string());
    no_proof_with_greenlets(coverage_py_with(&run, "main.py", &["gevent"], &[old]));
}

/// The coverage.py summary cannot put out its archive: the snapshot fails,
/// and the next one has the lines of that interval. A summary that stopped
/// after its archive was out ends its commit: no line is given twice.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_summary_puts_out_its_archive_before_it_commits() {
    let run = Run::empty("coverage-py-publish");
    let source = run.path("work/main.py");
    fs::write(
        &source,
        "import sys\n\nprint(\"ready\", flush=True)\nfor line in sys.stdin:\n    \
         if line.strip() == \"a\":\n        x = 1\n    print(\"done\", line.strip(), flush=True)\n",
    )
    .unwrap();
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut worker = run.start(Tool::CoveragePy, python, &env);
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(
        ok && run.take(&mut host, &output, None).0.is_some(),
        "{output}"
    );

    worker.call("a");
    let blocked = run.path("state/coverage-out/2.json");
    fs::create_dir_all(blocked.join("in")).unwrap();
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(!ok, "{output}");
    assert!(output.contains("cannot write the archive"), "{output}");
    fs::remove_dir_all(&blocked).unwrap();
    let x = lines_with(&source, "x = 1")[0];
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    assert!(
        snapshot.last["main.py"].contains(&x),
        "lost: {:?}",
        snapshot.last
    );

    // Stopped after its archive was out, before its commit.
    let contexts = run.path("state/coverage-contexts.json");
    let old = fs::read(&contexts).unwrap();
    worker.call("a");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    assert!(snapshot.last["main.py"].contains(&x), "{:?}", snapshot.last);
    fs::rename(&contexts, run.path("state/coverage-contexts.json.next")).unwrap();
    fs::write(&contexts, old).unwrap();
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    assert!(
        snapshot.last.values().all(Vec::is_empty),
        "given twice: {:?}",
        snapshot.last
    );
}

/// A coverage.py summary cannot put out its archive, and cannot remove its
/// `.next` state: the temp archive stays. When the next summary cannot remove
/// the `.next` state either, the temp archive stays again. The next snapshot
/// has the lines of the call.
#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_summary_drops_its_temp_archive_last() {
    let run = Run::empty("coverage-py-rollback");
    let source = run.path("work/main.py");
    fs::write(
        &source,
        "import sys\n\nprint(\"ready\", flush=True)\nfor line in sys.stdin:\n    \
         if line.strip() == \"a\":\n        x = 1\n    print(\"done\", line.strip(), flush=True)\n",
    )
    .unwrap();
    let (venv, env) = python_env(&run);
    run.prepare(Tool::CoveragePy);
    // A `python` whose os.remove fails on a `.next` file.
    let bin = run.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let hook = "import os, runpy, sys\nremove = os.remove\n\
        def no_next(p, *a, **k):\n    if str(p).endswith('.next'):\n        raise OSError('busy')\n    \
        return remove(p, *a, **k)\nos.remove = no_next\nsys.argv = sys.argv[1:]\n\
        runpy.run_path(sys.argv[0], run_name='__main__')\n";
    let wrapper = bin.join("python");
    let python = venv.join("bin/python").display().to_string();
    script(
        &wrapper,
        &format!(
            "exec '{}' -c \"$HOOK\" \"$@\"\n",
            python.replace('\'', "'\\''")
        ),
    );
    let mut hooked = env.clone();
    hooked[0].1 = format!("{}:{}", bin.display(), env[0].1);
    hooked.push(("HOOK".to_string(), hook.to_string()));
    let mut host =
        HostCoverage::new(Tool::CoveragePy, &run.path("work"), &run.path("host")).unwrap();
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let mut worker = run.start(Tool::CoveragePy, python, &env);
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(
        ok && run.take(&mut host, &output, None).0.is_some(),
        "{output}"
    );

    worker.call("a");
    let blocked = run.path("state/coverage-out/2.json");
    fs::create_dir_all(blocked.join("in")).unwrap();
    let temp = run.path("state/coverage-out/2.json.tmp");
    let next_file = run.path("state/coverage-contexts.json.next");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &hooked);
    assert!(
        !ok && output.contains("cannot write the archive"),
        "{output}"
    );
    assert!(temp.exists() && next_file.exists(), "{output}");
    fs::remove_dir_all(&blocked).unwrap();
    let (ok, output) = run.snapshot(Tool::CoveragePy, &hooked);
    assert!(!ok && output.contains("busy"), "{output}");
    assert!(temp.exists() && next_file.exists(), "{output}");
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    assert!(!temp.exists() && !next_file.exists());
    let snapshot = run.take(&mut host, &output, None).0.unwrap();
    let x = lines_with(&source, "x = 1")[0];
    assert!(
        snapshot.last["main.py"].contains(&x),
        "lost: {:?}",
        snapshot.last
    );

    // The look for the temp archive fails, but not with "no such file": the
    // snapshot fails, and the `.next` state stays.
    let (next, temp) = odd_next(&run, &next_file, serde_json::json!({ "printed": [] }));
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(!ok && output.contains("cannot end the commit"), "{output}");
    assert_eq!(fs::read_to_string(&next_file).unwrap(), next);
    fs::remove_file(temp.parent().unwrap()).unwrap();
    fs::create_dir(temp.parent().unwrap()).unwrap();
    fs::write(&temp, "").unwrap();
    let (ok, output) = run.snapshot(Tool::CoveragePy, &env);
    assert!(ok, "{output}");
    assert!(!temp.exists() && !next_file.exists());
}

/// The read of an archive is cut, as an exec output at its cap: `add` gives
/// nothing and the archive stays in the VM. The next snapshot lists it again,
/// and its snapshot has the lines of both calls.
#[test]
#[ignore = "needs node on PATH"]
fn v8_archive_cut_in_transfer_is_in_the_next_snapshot() {
    let run = Run::new("v8");
    run.prepare(Tool::V8);
    let mut host = HostCoverage::new(Tool::V8, &run.path("work"), &run.path("host")).unwrap();
    let mut node = Command::new("node");
    node.arg("main.js");
    let mut worker = run.start(Tool::V8, node, &[]);
    let (ok, output) = run.snapshot(Tool::V8, &[]);
    assert!(
        ok && run.take(&mut host, &output, None).0.is_some(),
        "{output}"
    );

    worker.call("a");
    let (ok, output) = run.snapshot(Tool::V8, &[]);
    assert!(ok, "{output}");
    let manifest = read_manifest(&output).unwrap();
    let archive = manifest.archives.last().unwrap().clone();
    assert_eq!(archive.seq, 2);
    let bytes = fs::read(&archive.path).unwrap();
    let cut = bytes[..bytes.len() / 2].to_vec();
    assert_eq!(host.add(&[(archive.clone(), cut)]), None);
    let note = host.note().unwrap();
    assert!(note.contains("it stays in the VM"), "{note}");
    assert_eq!(host.taken(), 1);
    assert!(
        run.shell(&confirm_command(&run.state(), host.taken()), &[])
            .0
    );
    assert!(Path::new(&archive.path).exists());

    worker.call("b");
    let (ok, output) = run.snapshot(Tool::V8, &[]);
    assert!(ok, "{output}");
    let seqs: Vec<u64> = read_manifest(&output)
        .unwrap()
        .archives
        .iter()
        .map(|a| a.seq)
        .collect();
    assert_eq!(seqs, [2, 3]);
    let snapshot = run.take(&mut host, &output, Some(64)).0.unwrap();
    let expected = |n: u32| -> Snapshot {
        serde_json::from_str(&fs::read_to_string(fixtures().join(format!("v8/s{n}.json"))).unwrap())
            .unwrap()
    };
    let mut both = expected(2).last["main.js"].clone();
    both.extend(&expected(3).last["main.js"]);
    both.sort_unstable();
    both.dedup();
    let snapshot = without_fx_and_calls(Some(snapshot)).unwrap();
    assert_eq!(snapshot.last["main.js"], both);
    assert_eq!(snapshot.total, expected(3).total);
    assert!(!Path::new(&archive.path).exists());
    assert_eq!(host.taken(), 3);
}

/// The file of `tests/fixtures/v8-loader`, in a new run of the summary.
fn loader_run(name: &'static str) -> (Run, PathBuf, String) {
    let run = Run::empty(name);
    run.prepare(Tool::V8);
    let file = run.path("work/store.ts");
    let text = fs::read_to_string(fixtures().join("v8-loader/store.ts")).unwrap();
    fs::write(&file, &text).unwrap();
    (run, file, text)
}

/// `code` with `map` in a comment at its end, as a loader gives it to V8.
fn with_map(code: &str, map: &serde_json::Value) -> String {
    use base64::Engine;
    let map = base64::engine::general_purpose::STANDARD.encode(map.to_string());
    format!("{code}//# sourceMappingURL=data:application/json;charset=utf-8;base64,{map}")
}

/// A source map of `text`, the text of `file`.
fn map_of(file: &Path, text: &str, mappings: &str) -> serde_json::Value {
    let url = format!("file://{}", file.display());
    serde_json::json!({
        "version": 3, "names": [], "sources": [url], "sourcesContent": [text], "mappings": mappings,
    })
}

/// What `loader` gives V8 for that file (its code and its mappings), and the
/// functions that Node reported: `save` ran but for its `if`, `always` ran,
/// `quiet` did not, and `each` ran with an empty list.
fn loader_part(loader: &str, part: &str) -> serde_json::Value {
    let all = fs::read_to_string(fixtures().join("v8-loader/reports.json")).unwrap();
    let all: serde_json::Value = serde_json::from_str(&all).unwrap();
    all[loader][part].clone()
}

/// The report of `loader` for that file with the V8 text `ran`.
fn loader_report_of(loader: &str, file: &Path, ran: &str) -> serde_json::Value {
    let mut functions = loader_part(loader, "functions");
    // The function of the module ends where the text ends.
    functions[0]["ranges"][0]["endOffset"] = ran.encode_utf16().count().into();
    serde_json::json!({ "result": [{
        "url": format!("file://{}", file.display()),
        "text": ran,
        "functions": functions,
    }]})
}

fn loader_report(loader: &str, file: &Path, text: &str) -> serde_json::Value {
    let (code, mappings) = (loader_part(loader, "code"), loader_part(loader, "mappings"));
    let map = map_of(file, text, mappings.as_str().unwrap());
    loader_report_of(loader, file, &with_map(code.as_str().unwrap(), &map))
}

/// Writes one more report. A summary reads no name twice, and removes what it read.
fn v8_write(run: &Run, report: &serde_json::Value) {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    v8_put(&run.path("state/coverage"), n, report.clone());
}

/// The snapshot and the notes of the V8 summary after one more report.
fn v8_next(run: &Run, report: &serde_json::Value) -> (Snapshot, Vec<String>) {
    v8_write(run, report);
    let (ok, output) = v8_summary(run);
    assert!(ok, "{output}");
    let line = output.lines().find(|line| line.starts_with("{\"last\":"));
    let json: serde_json::Value = serde_json::from_str(line.unwrap()).unwrap();
    let notes = serde_json::from_value(json["notes"].clone()).unwrap_or_default();
    (summary_json(&output), notes)
}

/// The comments that take a line out of other coverage tools take none out here.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_has_each_line_that_a_comment_excludes() {
    let run = Run::empty("v8-ignore");
    run.prepare(Tool::V8);
    let text = "/* c8 ignore next */\nif (a) put(1)\n/* istanbul ignore next */ if (a) put(2)\n\
                /* v8 ignore start */\nif (a) put(3)\n/* v8 ignore stop */\n/* istanbul ignore file */\nb()\n/* put(4) */ put(4)\n";
    let file = run.path("work/x.js");
    fs::write(&file, text).unwrap();
    let not = |part: &str| {
        let at = text.rfind(part).unwrap();
        serde_json::json!({ "functionName": "", "ranges": [{ "startOffset": at, "endOffset": at + part.len(), "count": 0 }] })
    };
    let report = serde_json::json!({ "result": [{
        "url": format!("file://{}", file.display()),
        "text": text,
        "functions": [
            { "functionName": "", "ranges": [{ "startOffset": 0, "endOffset": text.len(), "count": 1 }] },
            not("put(1)"), not("put(2)"), not("put(3)"), not("put(4)"),
        ],
    }]});
    let (snapshot, _) = v8_next(&run, &report);
    assert_eq!(numbers(&snapshot.total["x.js"].partly), [2, 3, 5]);
    assert_eq!(numbers(&snapshot.total["x.js"].not_run), [9]);
    assert_eq!(snapshot.total["x.js"].ran, 1);
}

/// The snapshot has no line that ran of `store.ts`, and says that it does not know them.
fn no_proof(snapshot: &Snapshot) -> bool {
    let total = &snapshot.total["store.ts"];
    snapshot.last.is_empty() && total.unknown() && total.ran == 0 && total.partly.is_empty()
}

/// The fixtures of validate.py have no calls.
fn without_fx_and_calls(snapshot: Option<Snapshot>) -> Option<Snapshot> {
    let mut snapshot = without_fx(snapshot);
    if let Some(snapshot) = &mut snapshot {
        snapshot.not_called.clear();
    }
    for total in snapshot.iter_mut().flat_map(|one| one.total.values_mut()) {
        total.not_called.clear();
    }
    snapshot
}

fn numbers(rows: &[(u32, String)]) -> Vec<u32> {
    rows.iter().map(|(n, _)| *n).collect()
}

/// Each loader gives V8 another text than the one of the file, with a source
/// map. The lines of the types are no lines that ran, and they do not make a
/// function that ran one with a line that did not run.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_reads_the_text_of_a_loader_by_its_map() {
    for loader in ["tsx", "ts-node", "esbuild-register"] {
        let (run, file, text) = loader_run("v8-loader");
        let (snapshot, notes) = v8_next(&run, &loader_report(loader, &file, &text));
        assert!(notes.is_empty(), "{loader}: {notes:?}");
        // From the first function on: `always` (15 to 25) ran in full. Lines 27,
        // 30: a function on the line did not run.
        let last = snapshot.last["store.ts"].iter().copied();
        let last: Vec<u32> = last.filter(|n| *n > 7 && ![18, 38].contains(n)).collect();
        assert_eq!(
            last,
            [
                8, 9, 12, 15, 22, 23, 24, 27, 29, 30, 35, 40, 41, 42, 43, 44, 45, 52
            ],
            "{loader}"
        );
        let total = &snapshot.total["store.ts"];
        let after = |rows| numbers(rows).into_iter().filter(|n| *n > 7).collect();
        let (partly, not_run): (Vec<u32>, Vec<u32>) = (after(&total.partly), after(&total.not_run));
        assert_eq!(partly, [9, 27, 30], "{loader}");
        // `quiet(note),` in an arrow, a function on one line, one in a list,
        // and the cases of a `switch`.
        assert_eq!(not_run, [10, 31, 34, 36, 46, 47, 48, 49, 50], "{loader}");
        // The host finds the calls in what did not run of a line.
        let mut host = HostCoverage::new(Tool::V8, &run.path("work"), &run.path("host")).unwrap();
        v8_write(&run, &loader_report(loader, &file, &text));
        let (ok, output) = run.snapshot(Tool::V8, &[]);
        assert!(ok, "{output}");
        let snapshot = run.take(&mut host, &output, None).0.unwrap();
        let calls = snapshot.total["store.ts"].not_called.iter();
        let calls: Vec<_> = calls.map(|call| (call.line, &call.name[..])).collect();
        let quiet = |line| (line, "quiet");
        let expected = [
            (10, "appendFileSync"),
            (27, "appendFileSync"),
            quiet(31),
            quiet(34),
            quiet(36),
        ];
        assert_eq!(calls, expected, "{loader}");
    }
}

/// With no map of the text of the file, no line of it is proof: one note says
/// it, once, also when a later report of the process has only some functions.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_has_no_line_of_a_text_that_it_does_not_know() {
    for name in ["no map", "other", "missing", "separator", "no text"] {
        let (run, file, mut text) = loader_run("v8-no-map");
        if name == "separator" {
            // A map ends a line at this character, and the check does not.
            text = format!("// \u{2028}\n{text}");
            fs::write(&file, &text).unwrap();
        }
        let part = |part| loader_part("tsx", part).as_str().unwrap().to_string();
        let mut map = map_of(&file, &text, &part("mappings"));
        match name {
            "other" => map["sourcesContent"][0] = "other".into(),
            "missing" => map["sourcesContent"] = serde_json::Value::Null,
            _ => {}
        }
        let ran = match name {
            "no map" => part("code"),
            _ => with_map(&part("code"), &map),
        };
        let mut report = loader_report_of("tsx", &file, &ran);
        if name == "no text" {
            report["result"][0].as_object_mut().unwrap().remove("text");
        }
        let (snapshot, notes) = v8_next(&run, &report);
        assert!(no_proof(&snapshot), "{name}: {snapshot:?}");
        assert_eq!(notes.len(), 1, "{name}: {notes:?}");
        assert!(notes[0].starts_with("store.ts: "), "{name}: {notes:?}");
        // The next report of the process: the functions that a call ran.
        let functions = report["result"][0]["functions"].as_array_mut().unwrap();
        functions.remove(0);
        let (snapshot, notes) = v8_next(&run, &report);
        assert!(no_proof(&snapshot), "{name}: {snapshot:?}");
        assert!(notes.is_empty(), "{name}: {notes:?}");
    }
}

/// Line 3 does not run with 0.
const SAVE: &str =
    "module.exports = ((a) => {\n  if (a > 5) {\n    globalThis.x = 2\n  }\n  return a\n})\n";

/// The snapshot after the call `save(0)` of a Node worker that loads `save.js`
/// after `head`. With `twice`, a first run of the worker ended before.
fn v8_with(name: &'static str, head: &str, save: &str, twice: bool) -> (Snapshot, String) {
    let (mut steps, lost) = v8_steps(name, head, save, twice, 1);
    (steps.remove(0), lost)
}

/// The same, with a snapshot after each of `calls` calls.
fn v8_steps(
    name: &'static str,
    head: &str,
    save: &str,
    twice: bool,
    calls: usize,
) -> (Vec<Snapshot>, String) {
    let run = Run::empty(name);
    run.prepare(Tool::V8);
    fs::write(run.path("work/save.js"), save).unwrap();
    let main = format!(
        "{head}\nconst save = require('./save.js')\nconsole.log('ready')\n\
         require('readline').createInterface({{ input: process.stdin }})\n  \
         .on('line', (line) => {{ save(0); console.log('done', line) }})\n"
    );
    fs::write(run.path("work/main.js"), main).unwrap();
    if twice {
        let first = ["/bin/sh", "-c", "node main.js < /dev/null"].map(String::from);
        run.exec(&first, &run.path("work"), &[]);
    }
    let mut host = HostCoverage::new(Tool::V8, &run.path("work"), &run.path("host")).unwrap();
    let mut node = Command::new("node");
    node.arg("main.js");
    let mut worker = run.start(Tool::V8, node, &[]);
    let steps = (0..calls).map(|n| {
        worker.call(&format!("a{n}"));
        let (ok, output) = run.snapshot(Tool::V8, &[]);
        assert!(ok, "{output}");
        run.take(&mut host, &output, None).0.unwrap()
    });
    let steps = steps.collect();
    (steps, host.lost().unwrap_or_default().to_string())
}

/// V8 has no count for the blocks of a function that it takes from a compile
/// cache: no line of its file is proof.
#[test]
#[ignore = "needs node on PATH"]
fn v8_has_no_line_of_a_function_from_a_compile_cache() {
    let head = "require('module').enableCompileCache('../cache')";
    let (snapshot, lost) = v8_with("v8-no-cache", head, SAVE, false);
    assert_eq!(numbers(&snapshot.total["save.js"].not_run), [3], "{lost}");
    let (snapshot, lost) = v8_with("v8-cache", head, SAVE, true);
    assert!(snapshot.total["save.js"].unknown(), "{snapshot:?}");
    assert!(lost.starts_with("save.js: Node counts only"), "{lost}");
}

/// The worker ends the coverage of V8, as a coverage of its own does.
#[test]
#[ignore = "needs node on PATH"]
fn v8_has_no_line_of_a_worker_that_ends_the_coverage() {
    let head = "const session = new (require('inspector').Session)()\nsession.connect()\n\
        session.post('Profiler.enable')\n\
        session.post('Profiler.startPreciseCoverage', { callCount: true, detailed: true })\n\
        session.post('Profiler.stopPreciseCoverage')";
    let (snapshot, lost) = v8_with("v8-own", head, SAVE, false);
    assert!(snapshot.last.is_empty(), "{snapshot:?}");
    assert!(snapshot.total.values().all(|total| total.unknown()));
    assert!(lost.contains("Node counts only"), "{lost}");
}

/// After a `return` in an `if`, V8 gives 0 to the code only up to the end of the
/// next `??`. It gives a count to a comment after code that did not run.
#[test]
#[ignore = "needs node on PATH"]
fn v8_has_the_line_after_a_return_that_did_not_run() {
    let save = "const keep = (x) => x\nconst one = (a) => {\n  if (!a) {\n    return 1\n  }\n  \
                keep(`${a.id} ${a.level ?? 'low'}`)\n}\nmodule.exports = keep((a) => {\n  if (a)\n    \
                keep(a) // it\n  return one(a)\n})\n";
    let (snapshot, lost) = v8_with("v8-return", "", save, false);
    assert_eq!(lost, "");
    assert_eq!(numbers(&snapshot.total["save.js"].not_run), [6, 10]);
}

/// A line can run with a call on it that did not.
#[test]
#[ignore = "needs node on PATH"]
fn v8_has_the_calls_that_did_not_run() {
    let save = "const keep = (x) => x\nmodule.exports = (a) => {\n  a || keep(1)\n  a && keep(2)\n  \
                keep(a ?? keep(3))\n  keep(a ? keep(4) : keep(5))\n  a.b?.keep(6)\n  \
                a && String(7); keep(8)\n  void [].map((x) => keep(9))\n  if (a) keep(10)\n  \
                return keep(a && x)\n}\n";
    let (snapshot, lost) = v8_with("v8-calls", "", save, false);
    assert_eq!(lost, "");
    let total = &snapshot.total["save.js"];
    let calls = total
        .not_called
        .iter()
        .map(|call| (call.line, &call.name[..]));
    let calls: Vec<_> = calls.collect();
    let keep = |line| (line, "keep");
    let method = (7, ".keep");
    assert_eq!(
        calls,
        [keep(4), keep(5), keep(6), method, keep(9), keep(10)]
    );
    // The lines are as before.
    assert_eq!(numbers(&total.partly), [4, 5, 6, 7, 8, 9, 10, 11]);
    assert_eq!(numbers(&total.not_run), [0; 0]);
}

/// Only the second call of the worker runs `keep(2)`.
#[test]
#[ignore = "needs node on PATH"]
fn v8_has_the_calls_of_each_step_that_did_not_run() {
    let save = "const keep = (x) => x\nlet n = 0\nmodule.exports = () => {\n  \
                n++ === 1 && keep(2)\n  n === 9 && keep(9)\n}\n";
    let (steps, lost) = v8_steps("v8-calls-of-steps", "", save, false, 3);
    assert_eq!(lost, "");
    let lines = |calls: &[NotCalled]| calls.iter().map(|call| call.line).collect::<Vec<_>>();
    let last = steps.iter().map(|step| lines(&step.not_called["save.js"]));
    assert_eq!(last.collect::<Vec<_>>(), [vec![4, 5], vec![5], vec![4, 5]]);
    let total = steps
        .iter()
        .map(|step| lines(&step.total["save.js"].not_called));
    assert_eq!(total.collect::<Vec<_>>(), [vec![4, 5], vec![5], vec![5]]);
}

/// The same with the text of a loader: the count after the `??` is no proof. A
/// place ran in part when its first character ran, and a place in a comment
/// before the code proves nothing. In a later call, only the arrow at the end of
/// line 1 runs.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_reads_the_first_place_of_a_line() {
    let (run, file, _) = loader_run("v8-first-place");
    let text = "f(() => {\n  keep(a, b ?? c, d)\n})\nn?.f(1)\n/* c */ put(2)\n";
    fs::write(&file, text).unwrap();
    // Each line at its start, and lines 1, 2 and 5 also at `() =>`, `d` and `put`.
    let map = map_of(&file, text, ";AAAA,EAAE;EACA,gBAAgB;AAClB;AACA;AACA,QAAQ");
    let v8 = with_map(&format!("'use strict'\n{text}"), &map);
    let at = |part: &str| v8.find(part).unwrap();
    let mut report = serde_json::json!({ "result": [{
        "url": format!("file://{}", file.display()),
        "text": v8,
        "functions": [
            { "ranges": [
                { "startOffset": 0, "endOffset": v8.len(), "count": 1 },
                { "startOffset": at("?.f"), "endOffset": at("?.f") + 3, "count": 0 },
                { "startOffset": at("put"), "endOffset": at("put") + 6, "count": 0 },
            ] },
            { "ranges": [
                { "startOffset": at("() =>"), "endOffset": at("})") + 1, "count": 1 },
                { "startOffset": at("keep"), "endOffset": at(", d"), "count": 0 },
            ] },
        ],
    }]});
    let (snapshot, notes) = v8_next(&run, &report);
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(numbers(&snapshot.total["store.ts"].not_run), [2, 5]);
    assert_eq!(numbers(&snapshot.total["store.ts"].partly), [4]);
    let functions = report["result"][0]["functions"].as_array_mut().unwrap();
    functions.remove(0);
    let (snapshot, _) = v8_next(&run, &report);
    assert_eq!(snapshot.last["store.ts"], [1]);
}

/// A loader changes the text and keeps the length of each line: the lengths do
/// not show it, the text does.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_compares_the_text_and_not_its_length() {
    let (text, ran) = ("one();\ntwo();\n", "two();\none();\n");
    // `two()` ran, and threw.
    let report = |file: &Path, ran: &str| {
        serde_json::json!({ "result": [{
            "url": format!("file://{}", file.display()),
            "text": ran,
            "functions": [{ "functionName": "", "ranges": [
                { "startOffset": 0, "endOffset": ran.len(), "count": 1 },
                { "startOffset": 7, "endOffset": ran.len(), "count": 0 },
            ] }],
        }]})
    };
    let (run, file, _) = loader_run("v8-same-length");
    fs::write(&file, text).unwrap();
    let (snapshot, notes) = v8_next(&run, &report(&file, ran));
    assert!(no_proof(&snapshot) && notes.len() == 1, "{snapshot:?}");

    let (run, file, _) = loader_run("v8-same-length-map");
    fs::write(&file, text).unwrap();
    let ran = with_map(ran, &map_of(&file, text, "AACA;AADA"));
    let (snapshot, notes) = v8_next(&run, &report(&file, &ran));
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(snapshot.last["store.ts"], [2]);
    assert_eq!(numbers(&snapshot.total["store.ts"].not_run), [1]);
}

/// The text of a loader with a map that has few places: line 3, which did not
/// run, has none. The V8 text between the places around it says so.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_reads_a_line_with_no_place_by_the_text_around_it() {
    let run = Run::empty("v8-coarse");
    run.prepare(Tool::V8);
    let (file, text) = (
        run.path("work/store.ts"),
        "let n = 0\nif (n) {\n  n = 1\n}\nn = 2\n",
    );
    fs::write(&file, text).unwrap();
    let url = format!("file://{}", file.display());
    let v8 = "'use strict'\nlet n = 0\nif (n) {\n  n = 1\n}\nn = 2\n";
    let at = |part: &str| v8.find(part).unwrap();
    // Lines 1, 2, and 5 of the file, each at its first column.
    let ran = with_map(v8, &map_of(&file, text, ";AAAA;AACA;;;AAGA"));
    let report = serde_json::json!({ "result": [{
        "url": url,
        "text": ran,
        "functions": [{ "functionName": "", "ranges": [
            { "startOffset": 0, "endOffset": ran.len(), "count": 1 },
            { "startOffset": at("{\n"), "endOffset": at("\nn = 2"), "count": 0 },
        ] }],
    }]});
    let (snapshot, notes) = v8_next(&run, &report);
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(snapshot.last["store.ts"], [1, 2, 5]);
    assert_eq!(numbers(&snapshot.total["store.ts"].not_run), [3]);
}

/// Two texts of one file, in any order, in one summary or in two: no line of it
/// is proof.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_has_no_line_of_a_file_with_two_texts() {
    let pairs = [("tsx", "ts-node"), ("tsx", "node"), ("node", "tsx")];
    for (first, then) in pairs {
        let (run, file, text) = loader_run("v8-two");
        let report = |by: &str| match by {
            "node" => v8_report(&file, &text),
            by => loader_report(by, &file, &text),
        };
        let (snapshot, notes) = v8_next(&run, &report(first));
        assert!(snapshot.total.contains_key("store.ts") && notes.is_empty());
        let (snapshot, notes) = v8_next(&run, &report(then));
        assert!(no_proof(&snapshot), "{first}, {then}: {snapshot:?}");
        assert_eq!(notes.len(), 1, "{first}, {then}");

        let (run, ..) = loader_run("v8-two-at-once");
        let to = |report: serde_json::Value| -> serde_json::Value {
            let url = |file: &Path| format!("file://{}", file.display());
            let new = url(&run.path("work/store.ts"));
            serde_json::from_str(&report.to_string().replace(&url(&file), &new)).unwrap()
        };
        v8_write(&run, &to(report(first)));
        let (snapshot, notes) = v8_next(&run, &to(report(then)));
        assert!(no_proof(&snapshot) && notes.len() == 1, "{first}, {then}");
    }
}

/// Node's own type strip puts spaces for the types, and adds a comment at the
/// end: each position stays. Node also removes a byte order mark, but not of
/// each file. A text that only looks so is another text.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_keeps_each_position_of_the_type_strip() {
    let text = "type A = 1\nlet a: A = 1\nif (a > 1) {\n  a = 1\n}\n";
    let ran = "          \nlet a    = 1\nif (a > 1) {\n  a = 1\n}\n";
    let mark = "\u{feff}";
    for (own, v8, ran, known) in [
        ("", "", ran, true),
        (mark, "", ran, true),
        (mark, mark, ran, true),
        ("", "", &ran.replace("a > 1", "a < 1"), false),
    ] {
        let (run, file, _) = loader_run("v8-strip");
        fs::write(&file, format!("{own}{text}")).unwrap();
        let url = format!("file://{}", file.display());
        // V8 counts the mark as one character.
        let from = ran.find("{\n").unwrap() + v8.chars().count();
        let ran = format!("{v8}{ran}\n\n//# sourceURL={url}");
        let report = serde_json::json!({ "result": [{ "url": url, "text": ran, "functions": [
            { "functionName": "", "ranges": [
                { "startOffset": 0, "endOffset": ran.chars().count(), "count": 1 },
                { "startOffset": from, "endOffset": from + 11, "count": 0 },
            ] },
        ] }] });
        let (snapshot, notes) = v8_next(&run, &report);
        assert_eq!(notes.is_empty(), known, "{notes:?}");
        assert_eq!(no_proof(&snapshot), !known);
        if known {
            let total = &snapshot.total["store.ts"];
            assert_eq!(numbers(&total.partly), [3]);
            assert_eq!(numbers(&total.not_run), [4]);
        }
    }
}

/// A file with only types has no line, and no note: a loader makes no code of it.
/// A map with no place is no proof for a file with code.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_reads_a_map_with_no_place() {
    let map =
        serde_json::json!({ "version": 3, "sources": [], "sourcesContent": [], "mappings": "" });
    let types = "/*\n  The notes.\n*/\nimport {\n  Id,\n} from './id'\nexport type Note = { id: Id }\nexport {}\n";
    for (text, only_types) in [
        (types.to_string(), true),
        (format!("{types}save()\n"), false),
        (format!("// a /*\nsave()\n{types}"), false),
    ] {
        let (run, file, _) = loader_run("v8-types");
        fs::write(&file, &text).unwrap();
        let (snapshot, notes) = v8_next(&run, &v8_report(&file, &with_map("save()\n", &map)));
        if only_types {
            assert!(notes.is_empty(), "{notes:?}");
            assert_eq!(snapshot.total["store.ts"], Default::default());
        } else {
            assert!(no_proof(&snapshot), "{snapshot:?}");
            assert_eq!(notes.len(), 1);
        }
    }
}

/// A map that is no map takes the proof of its own file only.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_with_a_bad_map_keeps_the_other_files() {
    for bad in [
        serde_json::json!(null),
        serde_json::json!(5),
        serde_json::json!({ "sources": ["a"], "sourcesContent": 5, "mappings": "AAAA" }),
    ] {
        let (run, file, _) = loader_run("v8-bad-map");
        fs::write(&file, "save()\n").unwrap();
        let other = run.path("work/x.js");
        fs::write(&other, "one()\n").unwrap();
        let mut report = v8_report(&file, &with_map("save();\n", &bad));
        let more = v8_report(&other, "one()\n")["result"][0].clone();
        report["result"].as_array_mut().unwrap().push(more);
        let (mut snapshot, notes) = v8_next(&run, &report);
        assert_eq!(snapshot.last.remove("x.js").unwrap(), [1], "{bad}");
        assert!(no_proof(&snapshot), "{bad}: {snapshot:?}");
        assert_eq!(notes.len(), 1);
    }
}

/// A process that could not write its text: a warning, once, and the lines that
/// ran before stay.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_says_that_the_text_of_a_process_is_not_there() {
    let (run, file, _) = loader_run("v8-no-text");
    fs::write(&file, "save()\n").unwrap();
    let report = v8_report(&file, "save()\n");
    let (_, notes) = v8_next(&run, &report);
    assert!(notes.is_empty(), "{notes:?}");
    let mut late = report.clone();
    late["result"][0].as_object_mut().unwrap().remove("text");
    let (snapshot, notes) = v8_next(&run, &late);
    assert!(notes[0].contains("could not keep the text"), "{notes:?}");
    assert_eq!(
        (snapshot.total["store.ts"].ran, snapshot.last.len()),
        (1, 0)
    );
    assert!(v8_next(&run, &late).1.is_empty());
}

/// A `)` or a `,` after a call that did not run does not prove its line. A line
/// with only such characters, as `] })`, is no line of code.
#[test]
#[ignore = "needs node on PATH"]
fn v8_summary_does_not_count_what_only_closes_a_call() {
    let run = Run::empty("v8-closes");
    run.prepare(Tool::V8);
    let file = run.path("work/x.js");
    let text = "list.map((x) =>\n  put(x),\n)\nif (a) {\n  b()\n} else {\n  c()\n}\nd({ e: [\n  1,\n] })\n";
    fs::write(&file, text).unwrap();
    let at = |part: &str| text.find(part).unwrap();
    let not = |from: usize, to: usize| serde_json::json!({ "ranges": [{ "startOffset": from, "endOffset": to, "count": 0 }] });
    let report = serde_json::json!({ "result": [{
        "url": format!("file://{}", file.display()),
        "text": text,
        "functions": [
            { "functionName": "", "ranges": [{ "startOffset": 0, "endOffset": text.len(), "count": 1 }] },
            not(at("(x) =>"), at(",\n")),
            not(at("{\n  b"), at(" else")),
        ],
    }]});
    let (snapshot, _) = v8_next(&run, &report);
    assert_eq!(snapshot.last["x.js"], [1, 4, 6, 7, 9, 10]);
    assert_eq!(numbers(&snapshot.total["x.js"].not_run), [2, 5]);
}
