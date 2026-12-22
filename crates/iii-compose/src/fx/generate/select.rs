// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Which workers a call writes, keeps and removes: the add rules.
//!
//! ```text
//! named      each named container gets its file; the other files stay as they are
//! no names   each file of the library is made again from the interface of its container
//! each call  the files of a container that left the compose file leave the library
//! ```
//!
//! The interface of a container is `interface.json` in its folder: the
//! `path://` folder, or `.iii/workers/<container>/` for a package. Nothing is
//! downloaded: a package with no folder is an error.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use super::super::error::FxError;
use super::super::json::{Json, Obj};
use super::super::list::repeated_id;
use super::super::source::{relative, source_of};
use super::super::target::INTERFACE_FILE;
use crate::config::{ComposeFile, Container, WorkerSource};

/// The files of the library that are not of one worker.
pub const COMMON: [&str; 2] = ["index", "client"];

/// A container key that can name the files of its worker: `orders-a.js`.
static FILE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").expect("a valid regex"));

/// The interface of a worker, read for its files of the library.
#[derive(Clone, Debug)]
pub struct Interface {
    /// The container key: the name of its files.
    pub worker: String,
    /// The file, from the folder of the compose file: `.iii/workers/http/interface.json`.
    pub shown: String,
    /// The SHA-256 of its bytes, in hex.
    pub sha256: String,
    pub value: Obj,
}

/// What a call does to the workers of the library.
#[derive(Debug, Default)]
pub struct Selection {
    /// The workers whose files the call writes, by name.
    pub write: Vec<Interface>,
    /// The workers whose files stay as they are, by name.
    pub keep: Vec<String>,
    /// The workers whose files leave: their container left the compose file.
    pub remove: Vec<String>,
    pub warnings: Vec<String>,
}

impl Selection {
    /// The workers of the library after the call, by name.
    pub fn workers(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .write
            .iter()
            .map(|interface| interface.worker.clone())
            .chain(self.keep.iter().cloned())
            .collect();
        out.sort();
        out
    }
}

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The selection of a call. `existing`: the workers that have files in the
/// library now. `named`: the `workers` of the request.
pub fn select(
    compose: &ComposeFile,
    existing: &[String],
    named: &[String],
) -> Result<Selection, FxError> {
    let mut selection = Selection::default();
    for worker in existing {
        if !compose.containers.contains_key(worker) {
            selection.warnings.push(format!(
                "`{worker}` left the compose file: its files leave the library."
            ));
            selection.remove.push(worker.clone());
        }
    }
    let named: BTreeSet<&str> = named.iter().map(String::as_str).collect();
    if named.iter().any(|name| name.trim().is_empty()) {
        return Err(bad("`workers` has an empty name."));
    }
    if named.is_empty() {
        let staying = existing.iter().filter(|w| !selection.remove.contains(w));
        for worker in staying {
            let container = &compose.containers[worker];
            match read(compose, worker, container)? {
                Some(interface) => {
                    selection
                        .warnings
                        .extend(stale(compose, &interface, container));
                    selection.write.push(interface);
                }
                None => {
                    selection.warnings.push(format!(
                        "`{worker}` has no {INTERFACE_FILE} now, in {}: its files stay as they were.",
                        shown_dir(compose, worker, container)
                    ));
                    selection.keep.push(worker.clone());
                }
            }
        }
        return Ok(selection);
    }
    for &worker in &named {
        let Some(container) = compose.containers.get(worker) else {
            let keys: Vec<&str> = compose.containers.keys().map(String::as_str).collect();
            return Err(bad(format!(
                "the compose file has no container `{worker}`. It has: {}.",
                keys.join(", ")
            )));
        };
        check_name(worker)?;
        let interface = required(compose, worker)?;
        selection
            .warnings
            .extend(stale(compose, &interface, container));
        selection.write.push(interface);
    }
    selection.keep = existing
        .iter()
        .filter(|w| !selection.remove.contains(w) && !named.contains(w.as_str()))
        .cloned()
        .collect();
    Ok(selection)
}

/// The interface of a container of the compose file, or an error with what to
/// do when its folder has none.
pub fn required(compose: &ComposeFile, worker: &str) -> Result<Interface, FxError> {
    let container = &compose.containers[worker];
    if let Some(interface) = read(compose, worker, container)? {
        return Ok(interface);
    }
    let dir = shown_dir(compose, worker, container);
    Err(bad(match container.worker {
        WorkerSource::Path { .. } => format!(
            "`{worker}` has no {INTERFACE_FILE} in {dir}. `iii call fx::check path={dir}` writes it."
        ),
        WorkerSource::Package { .. } => {
            format!("the package of `{worker}` has no {INTERFACE_FILE}, in {dir}.")
        }
    }))
}

/// A container key that names no file of the library is an error.
fn check_name(worker: &str) -> Result<(), FxError> {
    if COMMON.iter().any(|name| name.eq_ignore_ascii_case(worker)) {
        return Err(bad(format!(
            "the container `{worker}` has the name of a file of the library ({}). Give it another key.",
            COMMON.join(", ")
        )));
    }
    if !FILE_NAME.is_match(worker) {
        return Err(bad(format!(
            "the container key `{worker}` cannot name a file of the library: it takes letters, \
             digits, `.`, `_` and `-`, and starts with a letter or a digit."
        )));
    }
    Ok(())
}

/// The folder of a container: its `path://` folder, or `.iii/workers/<container>/`.
fn folder_of(compose: &ComposeFile, worker: &str, container: &Container) -> PathBuf {
    let dir = crate::build_step::worker_dir(&compose.path, worker, container);
    fs::canonicalize(&dir).unwrap_or(dir)
}

/// A path from the folder of the compose file, with `/`.
pub fn shown(compose: &ComposeFile, path: &Path) -> String {
    relative(&compose.base_dir, path)
}

fn shown_dir(compose: &ComposeFile, worker: &str, container: &Container) -> String {
    shown(compose, &folder_of(compose, worker, container))
}

/// The interface of a container, or None when its folder has no `interface.json`.
fn read(
    compose: &ComposeFile,
    worker: &str,
    container: &Container,
) -> Result<Option<Interface>, FxError> {
    let dir = folder_of(compose, worker, container);
    if matches!(container.worker, WorkerSource::Package { .. }) && !dir.is_dir() {
        return Err(bad(format!(
            "`{worker}` is a package, and its folder {} is not there. Run `iii compose build` first.",
            shown(compose, &dir)
        )));
    }
    let file = dir.join(INTERFACE_FILE);
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(bad(format!("cannot read {}: {error}", file.display()))),
    };
    let shown_file = shown(compose, &file);
    let value = serde_json::from_slice::<Json>(&bytes)
        .ok()
        .and_then(|value| value.as_obj().cloned())
        .filter(|value| value.get("functions").and_then(Json::as_array).is_some())
        .ok_or_else(|| {
            bad(format!(
                "{shown_file} is not an interface: a JSON object with a `functions` list."
            ))
        })?;
    if let Some(reason) = repeated_id(&value) {
        return Err(bad(format!("{shown_file}: {reason}.")));
    }
    Ok(Some(Interface {
        worker: worker.to_string(),
        shown: shown_file,
        sha256: hex::encode(Sha256::digest(&bytes)),
        value,
    }))
}

/// A warning when the interface of a `path://` worker is older than its
/// source: its `source` is not the files of the folder now.
fn stale(compose: &ComposeFile, interface: &Interface, container: &Container) -> Option<String> {
    let WorkerSource::Path { .. } = container.worker else {
        return None;
    };
    let written = interface.value.get("source")?.as_obj()?;
    let dir = folder_of(compose, &interface.worker, container);
    let shown_dir = shown(compose, &dir);
    let now = match source_of(&dir) {
        Ok((now, _)) => now,
        Err(error) => {
            return Some(format!(
                "cannot compare {} with the source of `{}`: {error}",
                interface.shown, interface.worker
            ));
        }
    };
    let pairs = |source: &Obj| -> BTreeSet<(String, Option<String>)> {
        source
            .iter()
            .map(|(file, hash)| (file.clone(), hash.as_str().map(str::to_string)))
            .collect()
    };
    (pairs(written) != pairs(&now)).then(|| {
        format!(
            "{} is older than the source of `{}`. `iii call fx::check path={shown_dir}` writes it again.",
            interface.shown, interface.worker
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interface_with_an_id_twice_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("worker-compose.yaml");
        fs::write(&file, "containers:\n  a:\n    worker: path://./a\n").expect("compose");
        fs::create_dir(dir.path().join("a")).expect("folder");
        fs::write(
            dir.path().join("a/interface.json"),
            r#"{"functions": [{"id": "a::f"}, {"id": "a::f"}]}"#,
        )
        .expect("interface");
        let compose = ComposeFile::load(&file).expect("compose");
        let Err(FxError::BadRequest(message)) = read(&compose, "a", &compose.containers["a"])
        else {
            panic!("the file is taken");
        };
        assert_eq!(
            message,
            "a/interface.json: functions[1] repeats the id `a::f`."
        );
    }

    #[test]
    fn a_key_names_a_file_or_is_refused() {
        for good in ["state", "orders-a", "notes_2", "v1.2"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for refused in ["index", "Client", "-a", ".a", "a b", "a#b", "é"] {
            assert!(check_name(refused).is_err(), "{refused}");
        }
    }
}
