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
/// coverage.py: it installs coverage.py, and a `.pth` file that starts it
/// before the worker when `III_FX_COVERAGE` is set.
pub fn install_command(tool: Tool) -> Option<String> {
    if tool != Tool::CoveragePy {
        return None;
    }
    let pth = shims::PY_COVERAGE_PTH.replace('\'', "'\\''");
    Some(format!(
        "pip install -q coverage 2>&1 | tail -2 && \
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

/// The shell script, in the VM, for one snapshot. It sends SIGUSR2 to each
/// live pid in the pids folder, waits up to 5 s for each ack, then runs the
/// summary. V8 and coverage.py print a [`Snapshot`] as JSON
/// ([`read_vm_snapshot`]); Go and LLVM print the raw data as a base64 tar.gz
/// ([`crate::HostCoverage::add`]), and remove it.
pub fn snapshot_command(tool: Tool, state: &str, root: &str) -> String {
    let pids = format!("{state}/{PIDS}");
    let signal_and_wait = format!(
        "waiting=''\n\
         for p in $(ls {pids} | grep -v '\\.ack$'); do\n  \
         kill -0 $p 2>/dev/null || continue\n  \
         rm -f {pids}/$p.ack; kill -USR2 $p; waiting=\"$waiting $p\"\n\
         done\n\
         for p in $waiting; do\n  \
         i=0; while [ ! -f {pids}/$p.ack ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done\n\
         done\n"
    );
    let summary = match tool {
        Tool::V8 => {
            format!("node {state}/coverage-summary.cjs {state}/{DATA} {root} {state}/{V8_STATE}")
        }
        Tool::CoveragePy => format!("python {state}/coverage_summary.py {state} {root}"),
        // The tools of Go and LLVM are on the host. The raw data goes there.
        Tool::GoCover | Tool::Llvm => format!(
            "cd {state}/{DATA} && tar -cz . 2>/dev/null | base64 -w0 && rm -f covcounters.* *.profraw"
        ),
    };
    signal_and_wait + &summary
}

/// The snapshot that the summary of V8 or coverage.py printed: the JSON on
/// the last line of the output of [`snapshot_command`], or `None`.
pub fn read_vm_snapshot(output: &str) -> Option<Snapshot> {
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
        assert_eq!(
            command,
            "pip install -q coverage 2>&1 | tail -2 && \
             site=$(python -c \"import sysconfig; print(sysconfig.get_paths()['purelib'])\") && \
             printf '%s' 'import os; exec(open(os.environ['\\''III_FX_COVERAGE'\\'']).read(), \
             {'\\''__name__'\\'': '\\''iii_fx_coverage'\\''}) \
             if os.environ.get('\\''III_FX_COVERAGE'\\'') else None\n' > \"$site/iii_fx_coverage.pth\""
        );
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
        let loop_ = "waiting=''\n\
            for p in $(ls /run/.iii-fx/coverage-pids | grep -v '\\.ack$'); do\n\
            \x20 kill -0 $p 2>/dev/null || continue\n\
            \x20 rm -f /run/.iii-fx/coverage-pids/$p.ack; kill -USR2 $p; waiting=\"$waiting $p\"\n\
            done\n\
            for p in $waiting; do\n\
            \x20 i=0; while [ ! -f /run/.iii-fx/coverage-pids/$p.ack ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done\n\
            done\n";
        let command = |tool| snapshot_command(tool, STATE, "/work");
        assert_eq!(
            command(Tool::V8),
            format!(
                "{loop_}node /run/.iii-fx/coverage-summary.cjs /run/.iii-fx/coverage /work /run/.iii-fx/coverage-state.json"
            )
        );
        assert_eq!(
            command(Tool::CoveragePy),
            format!("{loop_}python /run/.iii-fx/coverage_summary.py /run/.iii-fx /work")
        );
        let raw = format!(
            "{loop_}cd /run/.iii-fx/coverage && tar -cz . 2>/dev/null | base64 -w0 && rm -f covcounters.* *.profraw"
        );
        assert_eq!(command(Tool::GoCover), raw);
        assert_eq!(command(Tool::Llvm), raw);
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
    }
}
