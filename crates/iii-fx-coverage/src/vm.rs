// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The side of the VM: the files and the commands that the check runs there.
//! The paths are of the VM: `state` is the folder of the check (validate.py
//! has `/run/.iii-fx`), `root` is the folder of the worker (`/work`).

use crate::snapshot::{Snapshot, py_last_line};
use crate::{DATA, PIDS, Tool, V8_STATE, shims};

/// The files to write into the state folder before the worker starts:
/// `(name, content)`. Go and LLVM need none: their additions are in the build.
pub fn vm_files(tool: Tool) -> Vec<(&'static str, &'static str)> {
    match tool {
        Tool::V8 => vec![
            ("coverage-preload.cjs", shims::COVERAGE_PRELOAD),
            ("coverage-summary.cjs", shims::COVERAGE_SUMMARY),
        ],
        Tool::CoveragePy => vec![
            ("coverage_preload.py", shims::PY_COVERAGE_PRELOAD),
            ("coverage_summary.py", shims::PY_COVERAGE_SUMMARY),
        ],
        Tool::GoCover | Tool::Llvm => Vec::new(),
    }
}

/// The command that makes the folders of the coverage under the state folder,
/// after the files of [`vm_files`] and before the worker starts.
pub fn prepare_command(state: &str) -> String {
    format!("mkdir -p {state}/{DATA} {state}/{PIDS}")
}

/// The command to run in the VM after the worker's install, or `None`. For
/// coverage.py: it installs coverage.py and, only when pip succeeds, a `.pth`
/// file that starts it before the worker when `III_FX_COVERAGE` is set. It
/// fails when pip fails.
pub fn install_command(tool: Tool) -> Option<String> {
    if tool != Tool::CoveragePy {
        return None;
    }
    let pth = shims::PY_COVERAGE_PTH.replace('\'', "'\\''");
    Some(format!(
        "out=$(pip install -q coverage 2>&1); status=$?; \
         [ -z \"$out\" ] || printf '%s\\n' \"$out\" | tail -2; \
         [ $status -eq 0 ] && \
         site=$(python -c \"import sysconfig; print(sysconfig.get_paths()['purelib'])\") && \
         printf '%s' '{pth}' > \"$site/iii_fx_coverage.pth\""
    ))
}

/// The env of the worker's start command, over the env of the worker.
pub fn start_env(tool: Tool, state: &str, root: &str) -> Vec<(String, String)> {
    let mut env = vec![(
        "III_FX_COVERAGE_PIDS".to_string(),
        format!("{state}/{PIDS}"),
    )];
    let mut add = |key: &str, value: String| env.push((key.to_string(), value));
    match tool {
        Tool::V8 => {
            add("NODE_V8_COVERAGE", format!("{state}/{DATA}"));
            add(
                "NODE_OPTIONS",
                format!("--require {state}/coverage-preload.cjs"),
            );
        }
        Tool::CoveragePy => {
            add("III_FX_COVERAGE", format!("{state}/coverage_preload.py"));
            add("III_FX_COVERAGE_STATE", state.to_string());
            add("III_FX_COVERAGE_ROOT", root.to_string());
            // It keeps the lines of each context.
            add("COVERAGE_CORE", "ctrace".to_string());
        }
        Tool::GoCover => add("GOCOVERDIR", format!("{state}/{DATA}")),
        Tool::Llvm => add(
            "LLVM_PROFILE_FILE",
            format!("{state}/{DATA}/worker.profraw"),
        ),
    }
    env
}

/// The first words of the line that a [`snapshot_command`] prints, on stderr,
/// when it fails. It then exits with 3.
pub const FAILED: &str = "iii-fx-coverage: snapshot failed";

/// The shell script, in the VM, for one snapshot.
///
/// It sends SIGUSR2 to each live pid in the pids folder, and waits up to 5 s
/// for its `<pid>.ack`. The snapshot fails, with no summary and no change to
/// the data, when a worker process writes `<pid>.fail` (it could not write its
/// data, and keeps it for the next snapshot), when the wait times out, or when
/// the signal of an earlier snapshot that timed out is still pending: a
/// process gets no second signal before it answers the first one.
///
/// Then it runs the summary. V8 and coverage.py print a [`Snapshot`] as JSON
/// ([`read_vm_snapshot`]); Go and LLVM print the raw data as a base64 tar.gz
/// ([`crate::HostCoverage::add`]), and remove it only when the archive and its
/// encoding succeed. A snapshot after a failed one covers both.
pub fn snapshot_command(tool: Tool, state: &str, root: &str) -> String {
    let signal_and_wait = format!(
        r#"pids="{state}/{PIDS}"
failed=''
waiting=''
for p in $(ls "$pids" | grep -E '^[0-9]+$'); do
  kill -0 $p 2>/dev/null || continue
  if [ -f "$pids/$p.pending" ] && [ ! -f "$pids/$p.ack" ] && [ ! -f "$pids/$p.fail" ]; then
    failed="$failed; $p: the signal of an earlier snapshot is still pending"; continue
  fi
  rm -f "$pids/$p.ack" "$pids/$p.fail"; : > "$pids/$p.pending"
  kill -USR2 $p 2>/dev/null || {{ rm -f "$pids/$p.pending"; continue; }}
  waiting="$waiting $p"
done
for p in $waiting; do
  i=0; while [ ! -f "$pids/$p.ack" ] && [ ! -f "$pids/$p.fail" ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done
  if [ -f "$pids/$p.fail" ]; then
    failed="$failed; $p: $(head -c 200 "$pids/$p.fail" | tr '
' ' ')"; rm -f "$pids/$p.pending"
  elif [ -f "$pids/$p.ack" ]; then
    rm -f "$pids/$p.pending"
  else
    failed="$failed; $p: no answer in 5 s"
  fi
done
if [ -n "$failed" ]; then echo "{FAILED}: ${{failed#; }}" >&2; exit 3; fi
"#
    );
    let summary = match tool {
        Tool::V8 => {
            format!("node {state}/coverage-summary.cjs {state}/{DATA} {root} {state}/{V8_STATE}")
        }
        Tool::CoveragePy => format!("python {state}/coverage_summary.py {state} {root}"),
        // The tools of Go and LLVM are on the host. The raw data goes there.
        Tool::GoCover | Tool::Llvm => format!(
            r#"archive="{state}/{DATA}.tar.gz"
cd "{state}/{DATA}" && tar -czf "$archive" . 2>/dev/null || {{ echo "{FAILED}: cannot archive {state}/{DATA}" >&2; exit 3; }}
base64 -w0 "$archive" || {{ echo "{FAILED}: cannot encode the archive" >&2; exit 3; }}
rm -f "$archive" covcounters.* *.profraw"#
        ),
    };
    signal_and_wait + &summary
}

/// The failure line of the output of a [`snapshot_command`], when it failed.
pub fn snapshot_failure(output: &str) -> Option<&str> {
    output
        .lines()
        .find(|line| line.starts_with(FAILED))
        .map(str::trim_end)
}

/// The snapshot that the summary of V8 or coverage.py printed: the JSON on
/// the last line of the output of [`snapshot_command`]. `None` when the
/// snapshot failed ([`snapshot_failure`]) or printed no snapshot.
pub fn read_vm_snapshot(output: &str) -> Option<Snapshot> {
    if snapshot_failure(output).is_some() {
        return None;
    }
    serde_json::from_str(py_last_line(output)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = "/run/.iii-fx";

    fn env(tool: Tool) -> Vec<(String, String)> {
        start_env(tool, STATE, "/work")
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn start_env_per_tool() {
        assert_eq!(
            env(Tool::V8),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("NODE_V8_COVERAGE", "/run/.iii-fx/coverage"),
                (
                    "NODE_OPTIONS",
                    "--require /run/.iii-fx/coverage-preload.cjs"
                ),
            ])
        );
        assert_eq!(
            env(Tool::CoveragePy),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("III_FX_COVERAGE", "/run/.iii-fx/coverage_preload.py"),
                ("III_FX_COVERAGE_STATE", "/run/.iii-fx"),
                ("III_FX_COVERAGE_ROOT", "/work"),
                ("COVERAGE_CORE", "ctrace"),
            ])
        );
        assert_eq!(
            env(Tool::GoCover),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("GOCOVERDIR", "/run/.iii-fx/coverage"),
            ])
        );
        assert_eq!(
            env(Tool::Llvm),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("LLVM_PROFILE_FILE", "/run/.iii-fx/coverage/worker.profraw"),
            ])
        );
    }

    #[test]
    fn vm_files_per_tool() {
        let names = |tool| vm_files(tool).iter().map(|(n, _)| *n).collect::<Vec<_>>();
        assert_eq!(
            names(Tool::V8),
            ["coverage-preload.cjs", "coverage-summary.cjs"]
        );
        assert_eq!(
            names(Tool::CoveragePy),
            ["coverage_preload.py", "coverage_summary.py"]
        );
        assert!(vm_files(Tool::GoCover).is_empty() && vm_files(Tool::Llvm).is_empty());
        assert!(vm_files(Tool::V8)[0].1.contains("v8.takeCoverage()"));
    }

    #[test]
    fn install_command_is_for_coverage_py_only() {
        for tool in [Tool::V8, Tool::GoCover, Tool::Llvm] {
            assert_eq!(install_command(tool), None);
        }
        let command = install_command(Tool::CoveragePy).unwrap();
        assert!(command.starts_with("out=$(pip install -q coverage 2>&1); status=$?;"));
        assert!(command.ends_with(
            "printf '%s' 'import os; exec(open(os.environ['\\''III_FX_COVERAGE'\\'']).read(), \
             {'\\''__name__'\\'': '\\''iii_fx_coverage'\\''}) \
             if os.environ.get('\\''III_FX_COVERAGE'\\'') else None\n' > \"$site/iii_fx_coverage.pth\""
        ));
    }

    /// Runs the install command with a fake pip and python on PATH.
    #[cfg(unix)]
    fn install_with_pip(exit: u8) -> (bool, String, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let site = dir.path().join("site");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&site).unwrap();
        script(
            &bin.join("pip"),
            &format!("echo 'ERROR: pip says {exit}'\nexit {exit}\n"),
        );
        script(&bin.join("python"), &format!("echo {}\n", site.display()));
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(install_command(Tool::CoveragePy).unwrap())
            .env("PATH", path)
            .output()
            .unwrap();
        let pth = std::fs::read_to_string(site.join("iii_fx_coverage.pth")).ok();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            pth,
        )
    }

    #[cfg(unix)]
    #[test]
    fn install_command_fails_and_writes_no_pth_when_pip_fails() {
        let (ok, output, pth) = install_with_pip(1);
        assert!(!ok, "the install succeeded: {output}");
        assert!(output.contains("ERROR: pip says 1"), "{output}");
        assert_eq!(pth, None);
        let (ok, _, pth) = install_with_pip(0);
        assert!(ok);
        assert_eq!(pth.as_deref(), Some(shims::PY_COVERAGE_PTH));
    }

    #[test]
    fn prepare_command_makes_both_folders() {
        assert_eq!(
            prepare_command(STATE),
            "mkdir -p /run/.iii-fx/coverage /run/.iii-fx/coverage-pids"
        );
    }

    #[test]
    fn snapshot_command_signals_waits_then_summarizes() {
        let command = |tool| snapshot_command(tool, STATE, "/work");
        for tool in [Tool::V8, Tool::CoveragePy, Tool::GoCover, Tool::Llvm] {
            let text = command(tool);
            assert!(
                text.starts_with("pids=\"/run/.iii-fx/coverage-pids\"\n"),
                "{text}"
            );
            assert!(text.contains("kill -USR2 $p"), "{text}");
            assert!(
                text.contains(
                    "echo \"iii-fx-coverage: snapshot failed: ${failed#; }\" >&2; exit 3"
                )
            );
        }
        let last_line = |tool| command(tool).lines().last().unwrap().to_string();
        assert_eq!(
            last_line(Tool::V8),
            "node /run/.iii-fx/coverage-summary.cjs /run/.iii-fx/coverage /work /run/.iii-fx/coverage-state.json"
        );
        assert_eq!(
            last_line(Tool::CoveragePy),
            "python /run/.iii-fx/coverage_summary.py /run/.iii-fx /work"
        );
        assert_eq!(command(Tool::GoCover), command(Tool::Llvm));
        assert_eq!(
            last_line(Tool::GoCover),
            "rm -f \"$archive\" covcounters.* *.profraw"
        );
    }

    #[cfg(unix)]
    fn script(path: &std::path::Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{text}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A worker process in sh: it writes its pid file, and runs `on_usr2` on SIGUSR2.
    #[cfg(unix)]
    struct FakeWorker(std::process::Child);

    #[cfg(unix)]
    impl FakeWorker {
        fn start(pids: &std::path::Path, on_usr2: &str) -> Self {
            let child = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!(
                    "trap '{on_usr2}' USR2\n: > {}/$$\nwhile :; do sleep 0.05; done\n",
                    pids.display()
                ))
                .spawn()
                .unwrap();
            let pid = pids.join(child.id().to_string());
            for _ in 0..100 {
                if pid.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(pid.exists(), "the fake worker did not start");
            FakeWorker(child)
        }

        fn file(&self, pids: &std::path::Path, end: &str) -> std::path::PathBuf {
            pids.join(format!("{}{end}", self.0.id()))
        }
    }

    #[cfg(unix)]
    impl Drop for FakeWorker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A state folder with the raw data of a Go worker: its meta and counters files.
    #[cfg(unix)]
    fn go_state() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        run_sh(&prepare_command(&state.display().to_string()));
        let data = state.join(DATA);
        std::fs::write(data.join("covmeta.x"), "meta").unwrap();
        std::fs::write(data.join("covcounters.x"), "counters").unwrap();
        (dir, state.join(PIDS), data)
    }

    #[cfg(unix)]
    fn run_sh(text: &str) -> (Option<i32>, String, String) {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(text)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[cfg(unix)]
    fn go_snapshot(pids: &std::path::Path) -> (Option<i32>, String, String) {
        let state = pids.parent().unwrap().display().to_string();
        run_sh(&snapshot_command(Tool::GoCover, &state, "/work"))
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_fails_on_a_timeout_and_on_a_pending_signal_then_recovers() {
        let (dir, pids, data) = go_state();
        let block = dir.path().join("block");
        std::fs::write(&block, "").unwrap();
        let worker = FakeWorker::start(
            &pids,
            &format!(
                "[ -f {} ] || : > {}/$$.ack",
                block.display(),
                pids.display()
            ),
        );
        // A blocked worker: no answer, so no summary and no change to the data.
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(
            err.contains("snapshot failed") && err.contains("no answer in 5 s"),
            "{err}"
        );
        assert_eq!(out, "");
        assert!(data.join("covcounters.x").exists());
        assert_eq!(
            snapshot_failure(&err).map(|l| l.contains("no answer")),
            Some(true)
        );
        // Its signal is still pending: no second signal, and a failure at once.
        let started = std::time::Instant::now();
        let (code, _, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3));
        assert!(err.contains("still pending"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(data.join("covcounters.x").exists());
        // The late answer comes: the next snapshot signals again, and has the data.
        std::fs::remove_file(&block).unwrap();
        std::fs::write(worker.file(&pids, ".ack"), "").unwrap();
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(0), "{err}");
        assert!(!out.is_empty() && snapshot_failure(&err).is_none());
        assert!(!data.join("covcounters.x").exists());
        assert!(data.join("covmeta.x").exists());
        assert!(!worker.file(&pids, ".pending").exists());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_fails_when_a_worker_could_not_write_its_data() {
        let (_dir, pids, data) = go_state();
        let worker = FakeWorker::start(
            &pids,
            &format!("echo disk full > {}/$$.fail", pids.display()),
        );
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(
            err.contains(&format!("{}: disk full", worker.0.id())),
            "{err}"
        );
        assert_eq!(out, "");
        assert!(data.join("covcounters.x").exists());
        assert!(!worker.file(&pids, ".pending").exists());
    }

    #[cfg(unix)]
    #[test]
    fn raw_snapshot_keeps_the_data_when_tar_fails() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, pids, data) = go_state();
        let unreadable = data.join("covcounters.y");
        std::fs::write(&unreadable, "counters").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&unreadable).is_ok() {
            // root reads any file: no tar failure to see.
            return;
        }
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot archive"), "{err}");
        assert_eq!(out, "");
        assert!(data.join("covcounters.x").exists());
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn raw_snapshot_sends_the_data_then_removes_it() {
        use std::io::Read;
        let (_dir, pids, data) = go_state();
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(0), "{err}");
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(out.trim())
            .unwrap();
        let mut names = Vec::new();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().display().to_string();
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            names.push((name, text));
        }
        assert!(names.contains(&("./covcounters.x".to_string(), "counters".to_string())));
        assert!(!data.join("covcounters.x").exists());
        assert!(data.join("covmeta.x").exists());
        assert!(!data.with_extension("tar.gz").exists());
    }

    #[test]
    fn read_vm_snapshot_takes_the_last_line() {
        let json = r#"{"last":{"main.js":[1,2]},"total":{"main.js":{"lines":2,"ran":2,"partly":[],"not_run":[]}}}"#;
        let snapshot = read_vm_snapshot(&format!("a warning\n{json}\n")).unwrap();
        assert_eq!(snapshot.last["main.js"], [1, 2]);
        assert_eq!(snapshot.total["main.js"].ran, 2);
        assert_eq!(read_vm_snapshot(""), None);
        assert_eq!(read_vm_snapshot("node: not found\n"), None);
        assert_eq!(read_vm_snapshot(&format!("{json}\nTraceback")), None);
        assert_eq!(read_vm_snapshot(r#"{"last":{}}"#), None);
        let failed = format!("{FAILED}: 12: no answer in 5 s\n{json}");
        assert_eq!(read_vm_snapshot(&failed), None);
        assert_eq!(
            snapshot_failure(&failed),
            Some("iii-fx-coverage: snapshot failed: 12: no answer in 5 s")
        );
        assert_eq!(snapshot_failure(json), None);
    }
}
