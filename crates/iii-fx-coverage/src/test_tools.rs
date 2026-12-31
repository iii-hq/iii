// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The programs that a test can run. The scripts of this crate install tools
//! (`rustup toolchain install`, `pip install`): in a test they must reach the
//! stubs of the test, and never a tool of the machine.
//!
//! A `PATH` with the stubs first and then the `PATH` of the machine is not
//! enough: when a stub is missing or does not start ("Text file busy"), sh runs
//! the next program of that name on `PATH`. So [`Tools`] gives a `PATH` with
//! nothing after the stubs but links to the tools of [`COMMON`].

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The tools of the machine that a script finds. None of them installs a
/// program.
const COMMON: &str = "base64 cat chmod cp echo grep gzip head ln ls mkdir mkfifo mktemp mv rm sed \
                      sha256sum sleep sort tail tar tee touch tr wc";

/// The path on this machine of a tool of [`COMMON`].
pub fn common(name: &str) -> PathBuf {
    assert!(
        COMMON.split_whitespace().any(|tool| tool == name),
        "{name} is not a tool that a test can run"
    );
    find(name).unwrap_or_else(|| panic!("no {name} on PATH"))
}

fn find(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|folder| folder.join(name))
        .find(|file| {
            let meta = fs::metadata(file);
            file.is_absolute()
                && meta.is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// A folder with links to the tools of [`COMMON`], and the home folders of the
/// programs that run with it.
pub struct Tools {
    root: PathBuf,
    /// The folder, when it is this value that removes it.
    _temp: Option<tempfile::TempDir>,
}

impl Tools {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let mut tools = Self::at(&temp.path().join("tools"));
        tools._temp = Some(temp);
        tools
    }

    /// The same in `root`, which the caller removes.
    pub fn at(root: &Path) -> Self {
        let tools = Tools {
            root: root.to_path_buf(),
            _temp: None,
        };
        if !root.exists() {
            for folder in ["bin", "home", "rustup", "cargo"] {
                fs::create_dir_all(root.join(folder)).unwrap();
            }
            // A script that needs a tool that is not here fails.
            for name in COMMON.split_whitespace() {
                if let Some(real) = find(name) {
                    tools.link(name, &real);
                }
            }
        }
        tools
    }

    /// Adds the program `real` of the machine, as `name`.
    pub fn link(&self, name: &str, real: &Path) {
        symlink(real, self.bin().join(name)).unwrap();
    }

    /// The folder that `PATH` has.
    pub fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// `PATH`, with the programs of `stubs` first, and the home folders. The scripts run on Linux in a
    /// check: the `tar` of a Mac adds a file `._<name>` for the attributes of each file, without this.
    pub fn env(&self, stubs: Option<&Path>) -> Vec<(String, String)> {
        let folders = stubs.map(Path::to_path_buf).into_iter().chain([self.bin()]);
        let path = std::env::join_paths(folders).unwrap();
        let mut env = vec![
            ("PATH".to_string(), path.into_string().unwrap()),
            ("COPYFILE_DISABLE".to_string(), "1".to_string()),
        ];
        for (key, folder) in [
            ("HOME", "home"),
            ("RUSTUP_HOME", "rustup"),
            ("CARGO_HOME", "cargo"),
        ] {
            env.push((
                key.to_string(),
                self.root.join(folder).display().to_string(),
            ));
        }
        env
    }

    /// The command `program`, with the env of [`Self::env`] and no other.
    pub fn command(&self, program: impl AsRef<OsStr>, stubs: Option<&Path>) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(self.env(stubs));
        command
    }
}

/// Writes the program `path`. Another process writes it: a file that this one
/// has open for write is open too in each child that another thread forks, and
/// until that child starts its program, a run of the file fails with "Text file
/// busy". A rename does not change that.
pub fn executable(path: &Path, text: &str) {
    let mut tee = Command::new(common("tee"))
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let written = tee.stdin.take().unwrap().write_all(text.as_bytes());
    assert!(tee.wait().unwrap().success(), "cannot write {path:?}");
    written.unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Writes the program `path`: the sh script `text`.
pub fn script(path: &Path, text: &str) {
    executable(path, &format!("#!/bin/sh\n{text}"));
}

/// [`script`] for a program that the code under test starts, with the env of
/// the test: the script sets the env of [`Tools::env`] itself.
pub fn script_with_tools(path: &Path, text: &str) {
    let mut root = path.as_os_str().to_owned();
    root.push(".tools");
    let env: String = (Tools::at(Path::new(&root)).env(None).iter())
        .map(|(key, value)| format!("export {key}='{}'\n", value.replace('\'', "'\\''")))
        .collect();
    script(path, &(env + text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_finds_no_tool_that_installs() {
        let tools = Tools::new();
        let out = tools
            .command("/bin/sh", None)
            .arg("-c")
            .arg(
                "for tool in rustup rustc cargo npm npx node pip pip3 python python3 uv go \
                 apt apt-get brew curl wget sudo; do command -v $tool; done; \
                 echo \"$HOME $RUSTUP_HOME $CARGO_HOME [$RUSTUP_TOOLCHAIN]\"",
            )
            .output()
            .unwrap();
        let root = tools.root.display();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{root}/home {root}/rustup {root}/cargo []\n")
        );
    }

    #[test]
    #[should_panic(expected = "rustup is not a tool that a test can run")]
    fn a_tool_that_installs_is_no_common_tool() {
        common("rustup");
    }

    /// The code under test starts the script with the env of the test.
    #[test]
    fn a_script_with_tools_sets_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("it's go");
        script_with_tools(&path, "command -v cargo; echo \"$PATH $HOME\"\n");
        let out = Command::new(&path).output().unwrap();
        let root = format!("{}.tools", path.display());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{root}/bin {root}/home\n")
        );
    }

    #[test]
    fn a_new_script_runs_while_other_threads_fork() {
        use std::sync::atomic::{AtomicBool, Ordering};
        /// Stops the threads also when the test panics: the scope waits for them.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let stop = Stop(&done);
            for _ in 0..4 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        let _ = Command::new("/bin/sh").arg("-c").arg(":").status();
                    }
                });
            }
            let runs: Vec<_> = (0..100)
                .map(|n| {
                    let path = dir.path().join(n.to_string());
                    script(&path, "exit 0\n");
                    Command::new(&path).status().map_err(|e| e.to_string())
                })
                .collect();
            drop(stop);
            for run in runs {
                assert!(run.as_ref().is_ok_and(|status| status.success()), "{run:?}");
            }
        });
    }
}
