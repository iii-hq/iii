// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The side of the VM: the files and the commands that the check runs there.
//! The paths are of the VM: `state` is the folder of the check (validate.py
//! has `/run/.iii-fx`), `root` is the folder of the worker (`/work`).

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::{DATA, OUT, PIDS, Tool, V8_STATE, shims};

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

/// The most bytes that one [`read_command`] should read. Its base64 (683 KiB)
/// stays under the 1 MiB cap of the stdout of an exec in the sandbox.
pub const READ_CHUNK: u64 = 512 * 1024;

/// A file of coverage data that a good snapshot left in the VM: the summary
/// JSON of V8 or coverage.py (`<seq>.json`), or the raw data of Go or LLVM
/// (`<seq>.tar.gz`). It stays until a [`confirm_command`] removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archive {
    /// Its number. Each good snapshot takes the next one.
    pub seq: u64,
    /// Its path in the VM.
    pub path: String,
    /// Its size in bytes.
    pub size: u64,
    /// The sha256 of its bytes, in lowercase hex.
    pub sha256: String,
}

/// What a good [`snapshot_command`] prints on its last line: each archive in
/// the VM, oldest first. An archive that no host took is in each later
/// manifest again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub archives: Vec<Archive>,
}

/// The shell script, in the VM, for one snapshot.
///
/// It sends SIGUSR2 to each live pid in the pids folder, and waits up to 5 s
/// for its `<pid>.ack`. The snapshot fails, with no change to the data, when a
/// worker process writes `<pid>.fail` (it could not write its data, and keeps
/// it for the next snapshot), when the wait times out, or when the signal of
/// an earlier snapshot that timed out is still pending: a process gets no
/// second signal before it answers the first one.
///
/// Then it writes the next archive in `<state>/coverage-out`: the output of
/// the summary of V8 or coverage.py, or a tar.gz of the raw data of Go or
/// LLVM. It removes the raw data only when the archive is in place and `tar`
/// reads it. Last, it prints the [`Manifest`] of every archive there
/// ([`read_manifest`]).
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
    let (pack, kind, why, clean) = match tool {
        Tool::V8 => (
            format!(
                "node {state}/coverage-summary.cjs {state}/{DATA} {root} {state}/{V8_STATE} > \"$tmp\""
            ),
            "json",
            "the V8 summary failed".to_string(),
            String::new(),
        ),
        Tool::CoveragePy => (
            format!("python {state}/coverage_summary.py {state} {root} > \"$tmp\""),
            "json",
            "the coverage.py summary failed".to_string(),
            String::new(),
        ),
        // The tools of Go and LLVM are on the host. The raw data goes there.
        Tool::GoCover | Tool::Llvm => (
            format!(
                "(cd \"{state}/{DATA}\" && tar -czf \"$tmp\" .) 2>/dev/null && tar -tzf \"$tmp\" > /dev/null 2>&1"
            ),
            "tar.gz",
            format!("cannot archive {state}/{DATA}"),
            format!("(cd \"{state}/{DATA}\" && rm -f covcounters.* *.profraw)\n"),
        ),
    };
    let archive = format!(
        r#"out="{state}/{OUT}"
mkdir -p "$out" || {{ echo "{FAILED}: cannot make $out" >&2; exit 3; }}
seq=$(( $(cat "$out/seq" 2>/dev/null || echo 0) + 1 ))
echo $seq > "$out/seq" || {{ echo "{FAILED}: cannot write $out/seq" >&2; exit 3; }}
tmp="$out/$seq.tmp"
{{ {pack} && [ -s "$tmp" ] && mv "$tmp" "$out/$seq.{kind}"; }} || {{ rm -f "$tmp"; echo "{FAILED}: {why}" >&2; exit 3; }}
{clean}list=''
for f in $(ls "$out" | grep -E '^[0-9]+\.(json|tar\.gz)$' | sort -n); do
  size=$(wc -c < "$out/$f") && sum=$(sha256sum "$out/$f") || {{ echo "{FAILED}: cannot read $out/$f" >&2; exit 3; }}
  item=$(printf '{{"seq":%s,"path":"%s","size":%s,"sha256":"%s"}}' "${{f%%.*}}" "$out/$f" $size "${{sum%% *}}")
  list="$list${{list:+,}}$item"
done
printf '{{"archives":[%s]}}\n' "$list""#
    );
    signal_and_wait + &archive
}

/// The failure line of the output of a [`snapshot_command`], when it failed.
pub fn snapshot_failure(output: &str) -> Option<&str> {
    output
        .lines()
        .find(|line| line.starts_with(FAILED))
        .map(str::trim_end)
}

/// The manifest of the output of a [`snapshot_command`]: its last line that
/// starts with `{"archives":`. `None` when the snapshot failed
/// ([`snapshot_failure`]) or printed no manifest.
pub fn read_manifest(output: &str) -> Option<Manifest> {
    if snapshot_failure(output).is_some() {
        return None;
    }
    let line = output
        .lines()
        .rev()
        .find(|line| line.starts_with("{\"archives\":"))?;
    serde_json::from_str(line).ok()
}

/// The command that prints, as base64 on one line, the bytes of the file
/// `path` from `offset`, `len` of them at most. It fails with exit 3 when the
/// file is not there.
pub fn read_command(path: &str, offset: u64, len: u64) -> String {
    let quoted = path.replace('\'', "'\\''");
    format!(
        "f='{quoted}'\n\
         [ -f \"$f\" ] || {{ echo \"iii-fx-coverage: read failed: no file $f\" >&2; exit 3; }}\n\
         tail -c +{} \"$f\" | head -c {len} | base64 -w0",
        offset + 1
    )
}

/// The [`read_command`]s that read an archive in parts of `chunk` bytes, in
/// order. The bytes of an archive are the decoded outputs, one after the other.
pub fn read_commands(archive: &Archive, chunk: u64) -> Vec<String> {
    let chunk = chunk.max(1);
    (0..archive.size.div_ceil(chunk))
        .map(|n| read_command(&archive.path, n * chunk, chunk))
        .collect()
}

/// The bytes that a [`read_command`] printed, or `None` when its output is not
/// base64.
pub fn decode_read(output: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(output.trim())
        .ok()
}

/// The command that removes every archive up to `seq` from the VM: the ones
/// that the host took ([`crate::HostCoverage::taken`]).
pub fn confirm_command(state: &str, seq: u64) -> String {
    format!(
        r#"out="{state}/{OUT}"
status=0
for f in $(ls "$out" 2>/dev/null | grep -E '^[0-9]+\.(json|tar\.gz)$'); do
  if [ "${{f%%.*}}" -le {seq} ]; then rm -f "$out/$f" || status=1; fi
done
exit $status"#
    )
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
        assert!(command(Tool::V8).contains(
            "node /run/.iii-fx/coverage-summary.cjs /run/.iii-fx/coverage /work \
             /run/.iii-fx/coverage-state.json > \"$tmp\""
        ));
        assert!(
            command(Tool::CoveragePy)
                .contains("python /run/.iii-fx/coverage_summary.py /run/.iii-fx /work > \"$tmp\"")
        );
        assert_eq!(command(Tool::GoCover), command(Tool::Llvm));
        assert!(
            command(Tool::GoCover)
                .contains("(cd \"/run/.iii-fx/coverage\" && rm -f covcounters.* *.profraw)")
        );
        for tool in [Tool::V8, Tool::CoveragePy, Tool::GoCover, Tool::Llvm] {
            assert!(command(tool).ends_with("printf '{\"archives\":[%s]}\\n' \"$list\""));
        }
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
        let out_dir = pids.parent().unwrap().join(OUT);
        let left: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["seq"], "no archive and no temp file");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// The tar.gz of the archive, as `(name, text)` of its files.
    #[cfg(unix)]
    fn files_of(bytes: &[u8]) -> Vec<(String, String)> {
        use std::io::Read;
        let mut files = Vec::new();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().display().to_string();
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            files.push((name, text));
        }
        files
    }

    /// The raw data goes into an archive that stays until a confirm; each
    /// manifest lists every archive there, and a read in parts gives its bytes.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_keeps_its_archive_until_a_confirm() {
        use sha2::Digest;
        let (dir, pids, data) = go_state();
        let state = dir.path().display().to_string();
        let manifest = || {
            let (code, out, err) = go_snapshot(&pids);
            assert_eq!(code, Some(0), "{err}");
            read_manifest(&out).unwrap_or_else(|| panic!("{out}"))
        };
        let first = manifest();
        assert_eq!(first.archives.len(), 1);
        let archive = &first.archives[0];
        assert_eq!(archive.seq, 1);
        assert_eq!(archive.path, format!("{state}/{OUT}/1.tar.gz"));
        let bytes = std::fs::read(&archive.path).unwrap();
        assert_eq!(archive.size, bytes.len() as u64);
        assert_eq!(
            archive.sha256,
            format!("{:x}", sha2::Sha256::digest(&bytes))
        );
        assert!(
            files_of(&bytes).contains(&("./covcounters.x".to_string(), "counters".to_string()))
        );
        assert!(!data.join("covcounters.x").exists());
        assert!(data.join("covmeta.x").exists());
        // A read in parts of 100 bytes.
        let commands = read_commands(archive, 100);
        assert_eq!(commands.len() as u64, archive.size.div_ceil(100));
        let mut read = Vec::new();
        for command in &commands {
            let (code, out, err) = run_sh(command);
            assert_eq!(code, Some(0), "{err}");
            assert!(out.len() <= 136, "{out}");
            read.extend(decode_read(&out).unwrap());
        }
        assert_eq!(read, bytes);
        // Not confirmed: the next manifest has it too.
        std::fs::write(data.join("covcounters.y"), "more").unwrap();
        let second = manifest();
        let seqs = |m: &Manifest| m.archives.iter().map(|a| a.seq).collect::<Vec<_>>();
        assert_eq!(seqs(&second), [1, 2]);
        assert_eq!(second.archives[0], first.archives[0]);
        assert_eq!(run_sh(&confirm_command(&state, 1)).0, Some(0));
        assert!(!std::path::Path::new(&archive.path).exists());
        assert_eq!(seqs(&manifest()), [2, 3]);
        assert_eq!(run_sh(&confirm_command(&state, 3)).0, Some(0));
        assert_eq!(seqs(&manifest()), [4]);
        // A read of an archive that is gone fails.
        let (code, out, err) = run_sh(&read_command(&archive.path, 0, 10));
        assert_eq!(code, Some(3), "{out}");
        assert!(err.contains("no file"), "{err}");
    }

    #[test]
    fn read_commands_cover_the_archive_in_order() {
        let archive = Archive {
            seq: 1,
            path: "/s/it's.tar.gz".to_string(),
            size: 250,
            sha256: String::new(),
        };
        let commands = read_commands(&archive, 100);
        assert_eq!(commands.len(), 3);
        assert!(
            commands[0].starts_with("f='/s/it'\\''s.tar.gz'\n"),
            "{}",
            commands[0]
        );
        assert!(commands[0].ends_with("tail -c +1 \"$f\" | head -c 100 | base64 -w0"));
        assert!(commands[2].ends_with("tail -c +201 \"$f\" | head -c 100 | base64 -w0"));
        let empty = Archive { size: 0, ..archive };
        assert!(read_commands(&empty, 100).is_empty());
        assert_eq!(decode_read("aGk=\n"), Some(b"hi".to_vec()));
        assert_eq!(decode_read("not base64!"), None);
    }

    #[test]
    fn read_manifest_takes_the_last_manifest_line() {
        let json =
            r#"{"archives":[{"seq":2,"path":"/s/coverage-out/2.json","size":5,"sha256":"ab"}]}"#;
        let manifest = read_manifest(&format!("a warning\n{json}\n")).unwrap();
        assert_eq!(manifest.archives[0].seq, 2);
        assert_eq!(manifest.archives[0].path, "/s/coverage-out/2.json");
        assert_eq!(read_manifest(""), None);
        assert_eq!(read_manifest("node: not found\n"), None);
        assert_eq!(read_manifest(r#"{"archives":[{"seq":1}]}"#), None);
        assert_eq!(
            read_manifest(&format!("{json}\nTraceback")).map(|m| m.archives.len()),
            Some(1)
        );
        let failed = format!("{FAILED}: 12: no answer in 5 s\n{json}");
        assert_eq!(read_manifest(&failed), None);
        assert_eq!(
            snapshot_failure(&failed),
            Some("iii-fx-coverage: snapshot failed: 12: no answer in 5 s")
        );
        assert_eq!(snapshot_failure(json), None);
    }
}
