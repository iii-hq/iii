// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! End to end, with the real tools, on this machine and with no VM: the shims
//! need only a state folder and the env. Each test starts the worker of
//! `tests/fixtures/<tool>/worker`, takes a snapshot at the start and after
//! each of two calls (`a`, then `b`), and compares each snapshot with the one
//! that validate.py gives for the same worker (`s<n>.json`).
//!
//! ```text
//! cargo test -p iii-fx-coverage --test live -- --ignored
//! ```
//!
//! With `III_FX_COVERAGE_RECORD=<dir>`, a test also writes its raw data and
//! its snapshots into `<dir>/<tool>`, and keeps its work folder: the input of
//! a reference run of validate.py.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use iii_fx_coverage::{
    BuildAdditions, HostCoverage, Snapshot, Tool, build_additions, install_command, llvm_tools,
    prepare_command, read_vm_snapshot, snapshot_command, start_env, vm_files, without_fx,
};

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

/// The work folder of one test: `work` (a copy of the worker), `state` (the
/// state folder of the VM), and room for the build and the host data.
struct Run {
    name: &'static str,
    dir: tempfile::TempDir,
}

impl Run {
    fn new(name: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(
            &fixtures().join(name).join("worker"),
            &dir.path().join("work"),
        );
        fs::create_dir_all(dir.path().join("state")).unwrap();
        Run { name, dir }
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
        shell(&prepare_command(&self.state()), &[]);
    }

    /// Starts the worker, takes a snapshot at the start and after each call,
    /// and returns the output of each snapshot command.
    fn calls(&self, tool: Tool, mut worker: Command, env: &[(String, String)]) -> Vec<String> {
        let log = fs::File::create(self.path("state").join("worker.log")).unwrap();
        let mut child = worker
            .current_dir(self.path("work"))
            .envs(start_env(tool, &self.state(), &self.root()))
            .envs(env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|error| panic!("cannot start the {} worker: {error}", self.name));
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let expect = |start: &str| {
            let line = lines
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|_| panic!("the {} worker did not say `{start}`", self.name));
            assert!(line.starts_with(start), "{line}");
        };
        let command = snapshot_command(tool, &self.state(), &self.root());
        expect("ready");
        let mut outputs = vec![shell(&command, env)];
        for call in ["a", "b"] {
            writeln!(stdin, "{call}").unwrap();
            stdin.flush().unwrap();
            expect(&format!("done {call}"));
            outputs.push(shell(&command, env));
        }
        drop(stdin);
        child.wait().unwrap();
        outputs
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

/// Runs a script with /bin/sh, as the exec of the VM does: stdout, then stderr.
fn shell(script: &str, env: &[(String, String)]) -> String {
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .envs(env.iter().cloned())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn exec(command: &[String], dir: &Path, env: &[(String, String)]) {
    let status = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(dir)
        .envs(env.iter().cloned())
        .status()
        .unwrap_or_else(|error| panic!("cannot run {}: {error}", command[0]));
    assert!(status.success(), "{command:?} failed");
}

fn path_with(bin: &Path) -> Vec<(String, String)> {
    let path = std::env::var("PATH").unwrap_or_default();
    vec![("PATH".to_string(), format!("{}:{path}", bin.display()))]
}

#[test]
#[ignore = "needs node on PATH"]
fn v8_lines_of_each_call() {
    let run = Run::new("v8");
    run.prepare(Tool::V8);
    let mut node = Command::new("node");
    node.arg("main.js");
    let outputs = run.calls(Tool::V8, node, &[]);
    let snapshots: Vec<_> = outputs
        .iter()
        .map(|output| without_fx(read_vm_snapshot(output)))
        .collect();
    run.finish(&outputs, &snapshots, serde_json::Value::Null);
}

#[test]
#[ignore = "needs python3 with venv and pip access to coverage (or a venv in III_FX_COVERAGE_VENV)"]
fn coverage_py_lines_of_each_call() {
    let run = Run::new("coverage-py");
    let venv = match std::env::var_os("III_FX_COVERAGE_VENV") {
        Some(venv) => PathBuf::from(venv),
        None => {
            let venv = run.path("venv");
            exec(
                &[
                    "python3".into(),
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
    // The worker and the summary run the `python` of the venv.
    let env = path_with(&venv.join("bin"));
    let install = install_command(Tool::CoveragePy).unwrap();
    exec(
        &["/bin/sh".into(), "-c".into(), install],
        &run.path("work"),
        &env,
    );
    run.prepare(Tool::CoveragePy);
    let mut python = Command::new(venv.join("bin/python"));
    python.args(["-I", "-B", "main.py"]);
    let outputs = run.calls(Tool::CoveragePy, python, &env);
    let snapshots: Vec<_> = outputs
        .iter()
        .map(|output| without_fx(read_vm_snapshot(output)))
        .collect();
    run.finish(&outputs, &snapshots, serde_json::Value::Null);
}

#[test]
#[ignore = "needs go on PATH"]
fn go_lines_of_each_call() {
    let run = Run::new("go");
    let build = run.path("build");
    let Some(BuildAdditions::Go(go)) = build_additions(Tool::GoCover, &build, "worker") else {
        panic!("no Go additions");
    };
    // A copy of the source with one more file: the worker's folder does not change.
    let source = build.join("src");
    copy_dir(&run.path("work"), &source);
    go.file.write(&source).unwrap();
    let binary = build.join("worker");
    let env = [("CGO_ENABLED", "0"), ("GOWORK", "off"), ("GOFLAGS", "")]
        .map(|(k, v)| (k.to_string(), v.to_string()));
    exec(&go.command(&binary), &source, &env);
    run.prepare(Tool::GoCover);
    let outputs = run.calls(Tool::GoCover, Command::new(&binary), &[]);
    let mut host =
        HostCoverage::new(Tool::GoCover, &run.path("work"), &run.path("host"), None).unwrap();
    let snapshots: Vec<_> = outputs
        .iter()
        .map(|output| {
            let snapshot = host.add(output);
            assert!(snapshot.is_some(), "{:?}", host.note());
            without_fx(snapshot)
        })
        .collect();
    run.finish(&outputs, &snapshots, serde_json::Value::Null);
}

#[test]
#[ignore = "needs cargo, cc, and the llvm-tools of rustup"]
fn llvm_lines_of_each_call() {
    let run = Run::new("llvm");
    let build = run.path("build");
    let Some(BuildAdditions::Rust(rust)) = build_additions(Tool::Llvm, &build, "fxrust") else {
        panic!("no Rust additions");
    };
    // Before the build: the coverage needs them.
    llvm_tools(&run.path("work")).unwrap();
    fs::create_dir_all(&build).unwrap();
    for file in &rust.files {
        file.write(&build).unwrap();
    }
    exec(&rust.compile, &build, &[]);
    let mut env = rust.env.clone();
    env.push(("RUSTFLAGS".to_string(), String::new()));
    exec(&rust.command(&[]), &run.path("work"), &env);
    run.prepare(Tool::Llvm);
    let outputs = run.calls(Tool::Llvm, Command::new(&rust.binary), &[]);
    let mut host = HostCoverage::new(
        Tool::Llvm,
        &run.path("work"),
        &run.path("host"),
        Some(rust.binary.clone()),
    )
    .unwrap();
    let snapshots: Vec<_> = outputs
        .iter()
        .map(|output| {
            let snapshot = host.add(output);
            assert!(snapshot.is_some(), "{:?}", host.note());
            without_fx(snapshot)
        })
        .collect();
    let meta = serde_json::json!({ "binary": rust.binary });
    run.finish(&outputs, &snapshots, meta);
}
