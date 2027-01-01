// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What compose checks of iii fx at each start of a worker: whether the
//! `interface.json` of a `path://` worker is older than its source.
//!
//! ```text
//! start ─ package:// ─────────────────────────────► not compared: its digest is the proof
//!       └ path:// ─ fx.stale: ignore ─────────────► not compared
//!                 ├ no interface.json, no `source` ► nothing to compare
//!                 ├ source_of(folder) = `source` ──► start
//!                 └ another source, or no compare ─ warn ──► start + a warning
//!                                                   refuse ► INTERFACE_STALE
//! ```
//!
//! The compare runs after the build and `pre_run`, which can write the file.
//! The engine gets no warning: only the compose output shows it.

use std::collections::BTreeMap;
use std::path::Path;

use super::json::{Json, Obj};
use super::source::{digest, relative, source_of};
use super::target::INTERFACE_FILE;
use crate::config::{ComposeFile, Container, FxStale, WorkerSource};
use crate::error::ComposeError;
use crate::sandbox::{shell_word, string_value};

/// The changed files that a message names; it counts the others.
const NAMED: usize = 3;

/// The `interface.json` of a worker folder against the files of the folder now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Compared {
    /// No `interface.json`, or one with no `source` (a worker with no source).
    NotRecorded,
    /// Its `source` is the files now.
    Current,
    /// It is older than its source, or the compare cannot run: why.
    Stale(String),
}

/// Compares the `source` of `folder/interface.json` (`folder` canonical) with the files of
/// `folder` now. `shown` names the file in a message.
pub(crate) fn compare(folder: &Path, shown: &str) -> Compared {
    match std::fs::read(folder.join(INTERFACE_FILE)) {
        Ok(bytes) => compare_bytes(folder, shown, &bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Compared::NotRecorded,
        Err(error) => Compared::Stale(format!("cannot read {shown}: {error}")),
    }
}

/// [`compare`] of the `interface.json` bytes the caller already read.
pub(crate) fn compare_bytes(folder: &Path, shown: &str, bytes: &[u8]) -> Compared {
    let Ok(Json::Object(interface)) = serde_json::from_slice(bytes) else {
        return Compared::Stale(format!("{shown} is not a JSON object"));
    };
    interface
        .get("source")
        .map_or(Compared::NotRecorded, |source| {
            compare_source(folder, shown, source)
        })
}

/// Compares an already-parsed fingerprint without reopening the interface.
pub(crate) fn compare_source(folder: &Path, shown: &str, source: &Json) -> Compared {
    let Some(written) = source.as_obj() else {
        return Compared::Stale(format!("the `source` of {shown} is not an object"));
    };
    match source_of(folder) {
        Ok((now, _)) => match changes(folder, written, &now) {
            Some(changes) => {
                Compared::Stale(format!("{shown} is older than its source: {changes}"))
            }
            None => Compared::Current,
        },
        Err(error) => Compared::Stale(format!("cannot compare {shown} with its source: {error}")),
    }
}

/// What differs between the `source` a file records and the one now, in the order of the
/// paths: `src/lib.rs changed, src/new.rs is new, and 2 more`. None when they are equal.
fn changes(folder: &Path, written: &Obj, now: &Obj) -> Option<String> {
    let mut found = BTreeMap::new();
    for (file, hash) in now {
        match written.get(file) {
            None => {
                found.insert(file, "is new");
            }
            Some(old) if old != hash => {
                found.insert(file, "changed");
            }
            Some(_) => {}
        }
    }
    // A tool of another language records files that the scan does not read, such as `src/main.zig`.
    for (file, old) in written.iter().filter(|(file, _)| !now.contains_key(*file)) {
        let path = folder.join(file);
        let same = path.is_file().then(|| std::fs::read(&path).ok()).flatten();
        match same.map(|bytes| digest(&bytes)) {
            Some(hash) if old.as_str() == Some(&hash) => {}
            Some(_) => {
                found.insert(file, "changed");
            }
            None => {
                found.insert(file, "is gone");
            }
        }
    }
    if found.is_empty() {
        return None;
    }
    let mut named: Vec<String> = found
        .iter()
        .take(NAMED)
        .map(|(file, what)| format!("{file} {what}"))
        .collect();
    if found.len() > NAMED {
        named.push(format!("and {} more", found.len() - NAMED));
    }
    Some(named.join(", "))
}

/// The `iii call fx::check` that writes the `interface.json` of folder `dir` (from the folder of
/// compose file `file`) again. It names the file: a daemon with several projects reads `path`
/// against the one named. Each value stays a string for `iii call`, which reads `path=123` as a
/// number, and each `name=value` is one `sh` word.
fn rewrite_command(file: &Path, dir: &str) -> String {
    let argument = |name: &str, value: &str| shell_word(&format!("{name}={}", string_value(value)));
    format!(
        "iii call fx::check {} {}",
        argument("file", &file.display().to_string()),
        argument("path", dir)
    )
}

/// Compares container `key` of `file` before its start, as its `fx.stale` says: `warn` puts a
/// warning in `operation`, else on the daemon's output, and starts it; `refuse` fails with
/// `INTERFACE_STALE`.
pub(crate) async fn check(
    file: &ComposeFile,
    key: &str,
    container: &Container,
    operation: Option<&crate::operation::Operation>,
) -> Result<(), ComposeError> {
    let rule = container.fx.stale;
    if rule == FxStale::Ignore {
        return Ok(());
    }
    let WorkerSource::Path { dir, .. } = &container.worker else {
        return Ok(());
    };
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let folder = canonical(dir);
    let base = canonical(&file.base_dir);
    let shown_dir = match relative(&base, &folder) {
        dir if dir.is_empty() => ".".to_string(),
        dir => dir,
    };
    let shown = format!("{}/{INTERFACE_FILE}", shown_dir.trim_end_matches('/'));
    let compared = tokio::task::spawn_blocking(move || compare(&folder, &shown))
        .await
        .unwrap_or_else(|error| Compared::Stale(format!("the compare failed: {error}")));
    let Compared::Stale(reason) = compared else {
        return Ok(());
    };
    let command = rewrite_command(&file.path, &shown_dir);
    match rule {
        FxStale::Refuse => Err(ComposeError::InterfaceStale {
            container: key.to_string(),
            reason,
            command,
        }),
        FxStale::Warn => {
            let detail =
                format!("{reason}. Its effects can be wrong: `{command}` writes it again.");
            match operation {
                Some(operation) => {
                    operation
                        .warn_once(format!("fx-stale/{key}"), key, detail)
                        .await;
                }
                None => crate::report::daemon_line(&format!("warning: {key}: {detail}"), true),
            }
            Ok(())
        }
        FxStale::Ignore => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A worker of one Python file in `root/<name>`, and its `interface.json` with the `source`
    /// of its files now, made stale when `stale`.
    fn worker(root: &Path, name: &str, stale: bool) -> PathBuf {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("iii.worker.yaml"), format!("name: {name}\n")).unwrap();
        std::fs::write(folder.join("worker.py"), "print('up')\n").unwrap();
        let folder = folder.canonicalize().unwrap();
        let (source, _) = source_of(&folder).unwrap();
        let interface = serde_json::json!({
            "worker": name,
            "source": source.iter().map(|(file, hash)| (file.clone(), hash.as_str().unwrap().into())).collect::<serde_json::Map<String, serde_json::Value>>(),
            "build": {},
            "functions": [],
        });
        std::fs::write(folder.join(INTERFACE_FILE), interface.to_string()).unwrap();
        if stale {
            std::fs::write(folder.join("worker.py"), "print('changed')\n").unwrap();
        }
        folder
    }

    #[test]
    fn the_source_now_is_compared_with_the_one_the_file_records() {
        let root = tempfile::tempdir().unwrap();
        let current = worker(root.path(), "current", false);
        assert_eq!(
            compare(&current, "current/interface.json"),
            Compared::Current
        );

        let edited = worker(root.path(), "edited", true);
        assert_eq!(
            compare(&edited, "edited/interface.json"),
            Compared::Stale(
                "edited/interface.json is older than its source: worker.py changed".into()
            )
        );

        let moved = worker(root.path(), "moved", false);
        std::fs::rename(moved.join("worker.py"), moved.join("main.py")).unwrap();
        assert_eq!(
            compare(&moved, "moved/interface.json"),
            Compared::Stale(
                "moved/interface.json is older than its source: main.py is new, worker.py is gone"
                    .into()
            )
        );

        let many = worker(root.path(), "many", false);
        for name in ["a.py", "b.py", "c.py", "d.py"] {
            std::fs::write(many.join(name), "x = 1\n").unwrap();
        }
        assert_eq!(
            compare(&many, "many/interface.json"),
            Compared::Stale(
                "many/interface.json is older than its source: a.py is new, b.py is new, \
                 c.py is new, and 1 more"
                    .into()
            )
        );
    }

    /// A tool of another language records files that the scan does not read. Their digest counts.
    #[test]
    fn a_recorded_file_that_the_scan_does_not_read_is_compared_by_its_digest() {
        let root = tempfile::tempdir().unwrap();
        let folder = worker(root.path(), "desk", false);
        let main = folder.join("main.zig");
        std::fs::write(&main, "export fn a() { }\n").unwrap();
        let path = folder.join(INTERFACE_FILE);
        let mut file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        file["source"]["main.zig"] = digest(&std::fs::read(&main).unwrap()).into();
        std::fs::write(&path, file.to_string()).unwrap();
        let shown = "desk/interface.json";
        assert_eq!(compare(&folder, shown), Compared::Current);

        std::fs::write(&main, "export fn b() { }\n").unwrap();
        assert_eq!(
            compare(&folder, shown),
            Compared::Stale(format!(
                "{shown} is older than its source: main.zig changed"
            ))
        );
        std::fs::remove_file(&main).unwrap();
        assert_eq!(
            compare(&folder, shown),
            Compared::Stale(format!(
                "{shown} is older than its source: main.zig is gone"
            ))
        );
    }

    /// No file, or a file with no `source` (a worker with no source), is not compared; a file
    /// that does not read cannot be.
    #[test]
    fn a_file_without_a_source_is_not_compared_and_a_bad_one_cannot_be() {
        let root = tempfile::tempdir().unwrap();
        let folder = worker(root.path(), "api", true);
        let file = folder.join(INTERFACE_FILE);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            compare(&folder, "api/interface.json"),
            Compared::NotRecorded
        );

        std::fs::write(&file, r#"{"worker": "api", "functions": []}"#).unwrap();
        assert_eq!(
            compare(&folder, "api/interface.json"),
            Compared::NotRecorded
        );

        for (text, reason) in [
            ("not json", "api/interface.json is not a JSON object"),
            ("[]", "api/interface.json is not a JSON object"),
            (
                r#"{"source": ["worker.py"]}"#,
                "the `source` of api/interface.json is not an object",
            ),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(
                compare(&folder, "api/interface.json"),
                Compared::Stale(reason.into()),
                "{text}"
            );
        }
    }

    fn project(root: &Path, entries: &str) -> ComposeFile {
        ComposeFile::parse(
            &format!("containers:\n{entries}"),
            root.join("worker-compose.yaml"),
        )
        .unwrap()
    }

    /// `warn` starts the worker with one warning in the operation, else on the daemon's
    /// output; `refuse` fails with `INTERFACE_STALE`; `ignore` and a current file say nothing.
    /// The command that writes the file again names the compose file, in quotes when it must be:
    /// a daemon with several projects reads `path` against the file it names.
    #[tokio::test]
    async fn the_rule_of_the_entry_warns_refuses_or_ignores() {
        let root = tempfile::tempdir().unwrap();
        let app = root.path().join("my app");
        std::fs::create_dir(&app).unwrap();
        worker(&app, "api", true);
        worker(&app, "fresh", false);
        let file = project(
            &app,
            "  warned: {worker: path://./api}\n  refused: {worker: path://./api, fx: {stale: refuse}}\n  \
             ignored: {worker: path://./api, fx: {stale: ignore}}\n  fresh: {worker: path://./fresh, fx: {stale: refuse}}\n",
        );
        let run = |key: &'static str| {
            crate::report::capture_daemon_lines(check(&file, key, &file.containers[key], None))
        };

        let command = format!("iii call fx::check 'file={}' path=api", file.path.display());

        let (warned, lines) = run("warned").await;
        assert!(warned.is_ok());
        assert_eq!(
            lines,
            [format!(
                "warning: warned: api/interface.json is older than its source: worker.py changed. \
                 Its effects can be wrong: `{command}` writes it again."
            )]
        );

        let (refused, lines) = run("refused").await;
        let error = refused.unwrap_err();
        assert_eq!(error.code(), "INTERFACE_STALE");
        assert_eq!(
            error.to_string(),
            format!(
                "container 'refused' does not start: api/interface.json is older than its \
                 source: worker.py changed. Its fx.stale is refuse: run `{command}` to write the \
                 file again, or set fx.stale to warn"
            )
        );
        assert!(lines.is_empty(), "{lines:?}");

        for key in ["ignored", "fresh"] {
            let (result, lines) = run(key).await;
            assert!(result.is_ok(), "{key}");
            assert!(lines.is_empty(), "{key}: {lines:?}");
        }
    }

    /// `sh` and then `iii call` read the command back with `file` and `path` as strings: a
    /// folder named `123` or `true`, one that looks like JSON, and one with a space too.
    #[test]
    fn the_command_keeps_each_value_a_string() {
        // As `iii call` reads `name=value`: JSON when the value decodes, else the text.
        let read = |word: &String| {
            let (name, value) = word.split_once('=').unwrap();
            let value = serde_json::from_str(value)
                .unwrap_or_else(|_| serde_json::Value::String(value.into()));
            (name.to_string(), value)
        };
        for (file, dir) in [
            ("/srv/app/worker-compose.yaml", "api"),
            ("/srv/app/worker-compose.yaml", "123"),
            ("/srv/app/worker-compose.yaml", "true"),
            ("/srv/app/worker-compose.yaml", r#""api""#),
            ("/srv/my app/worker-compose.yaml", "../my api"),
        ] {
            let command = rewrite_command(Path::new(file), dir);
            let words = crate::sandbox::shell_words(&command);
            assert_eq!(words[..3], ["iii", "call", "fx::check"], "{command}");
            assert_eq!(
                words[3..].iter().map(read).collect::<Vec<_>>(),
                [
                    ("file".to_string(), serde_json::json!(file)),
                    ("path".to_string(), serde_json::json!(dir)),
                ],
                "{command}"
            );
        }
        let file = Path::new("/srv/app/worker-compose.yaml");
        assert_eq!(
            rewrite_command(file, "api"),
            "iii call fx::check file=/srv/app/worker-compose.yaml path=api"
        );
        assert_eq!(
            rewrite_command(file, "123"),
            r#"iii call fx::check file=/srv/app/worker-compose.yaml 'path="123"'"#
        );
    }

    /// In an operation, the warning is an event of the worker, once.
    #[tokio::test]
    async fn the_warning_is_an_event_of_the_operation_once() {
        let root = tempfile::tempdir().unwrap();
        worker(root.path(), "api", true);
        let file = project(root.path(), "  api: {worker: path://./api}\n");
        let client = iii_sdk::IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = crate::operation::OperationManager::new(&client)
            .create(1)
            .await;
        for _ in 0..2 {
            check(&file, "api", &file.containers["api"], Some(&operation))
                .await
                .unwrap();
        }
        let snapshot = operation.snapshot().await;
        assert_eq!(snapshot.last_sequence, 1);
        let event = snapshot.last_event.unwrap();
        assert_eq!(event.phase, "warning");
        assert_eq!(event.container.as_deref(), Some("api"));
        assert!(
            event.detail.contains("worker.py changed"),
            "{}",
            event.detail
        );
    }

    /// A package is not compared, whatever its rule and its files: its digest is the proof.
    #[tokio::test]
    async fn a_package_is_not_compared() {
        let root = tempfile::tempdir().unwrap();
        let file = project(
            root.path(),
            "  state: {worker: package://state, version: 1.0.0, fx: {stale: refuse}}\n",
        );
        let installed =
            crate::build_step::worker_dir(&file.path, "state", &file.containers["state"]);
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        let folder = worker(root.path(), "state", true);
        std::fs::rename(folder, &installed).unwrap();
        assert!(matches!(
            compare(&installed.canonicalize().unwrap(), "x"),
            Compared::Stale(_)
        ));

        let (result, lines) = crate::report::capture_daemon_lines(check(
            &file,
            "state",
            &file.containers["state"],
            None,
        ))
        .await;
        assert!(result.is_ok());
        assert!(lines.is_empty(), "{lines:?}");
    }

    /// The time of the compare on a real worker, and that it finds its `interface.json`
    /// current: `III_FX_SOURCE_WORKER=<a worker folder with interface.json>`.
    #[test]
    #[ignore = "needs III_FX_SOURCE_WORKER=<a worker folder with an interface.json>"]
    fn the_compare_of_a_real_worker() {
        let folder = std::env::var_os("III_FX_SOURCE_WORKER").expect("III_FX_SOURCE_WORKER");
        let folder = Path::new(&folder).canonicalize().unwrap();
        let mut times = Vec::new();
        for _ in 0..10 {
            let began = std::time::Instant::now();
            assert_eq!(compare(&folder, "interface.json"), Compared::Current);
            times.push(began.elapsed());
        }
        times.sort();
        let (files, _) = source_of(&folder).unwrap();
        eprintln!(
            "{}: {} files in `source`; compare min {:?}, median {:?}, max {:?}",
            folder.display(),
            files.len(),
            times[0],
            times[times.len() / 2],
            times[times.len() - 1]
        );
    }
}
