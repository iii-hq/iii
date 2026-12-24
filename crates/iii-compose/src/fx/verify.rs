// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `verify=true` of `fx::check`: the bytes of the check against the
//! `interface.json` of the folder. Nothing is written.
//!
//! ```text
//! source and build equal ─► relink: the `from` items again, from the files of
//!                           the other workers; no case runs, no VM starts
//! else (or full=true)    ─► the run of the cases
//! compare                ─► fx.stale of iii.worker.yaml:
//!                           refuse (default)  a difference is FX_STALE, with the diff
//!                           warn              the result has `stale`, `diff` and a warning
//!                           ignore            no compare
//! ```

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use super::error::FxError;
use super::json::{Json, Obj};
use super::list::{self, Checked, Fault};
use super::report::Progress;
use super::{source, target};

/// What a check with `verify` does when its bytes differ from the file: the
/// `stale` key of the `fx` group of `iii.worker.yaml`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stale {
    /// The check fails with `FX_STALE`.
    #[default]
    Refuse,
    /// The check passes, with `stale`, `diff` and a warning.
    Warn,
    /// The check does not compare.
    Ignore,
}

impl Stale {
    /// The values of the key, in the order of the docs.
    pub const NAMES: [&str; 3] = ["refuse", "warn", "ignore"];

    pub fn parse(text: &str) -> Option<Stale> {
        match text {
            "refuse" => Some(Stale::Refuse),
            "warn" => Some(Stale::Warn),
            "ignore" => Some(Stale::Ignore),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Stale::Refuse => "refuse",
            Stale::Warn => "warn",
            Stale::Ignore => "ignore",
        }
    }
}

/// The unified diff from `old` (the file) to `new` (the bytes of the check),
/// with 3 lines of context. Empty when they are equal.
pub fn diff(old: &str, new: &str, name: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(
            &format!("{name} (the file)"),
            &format!("{name} (the check)"),
        )
        .to_string()
}

/// Each file of `source` with its hash: the order of the keys does not count.
fn pairs(source: &Obj) -> BTreeSet<(&str, Option<&str>)> {
    source
        .iter()
        .map(|(file, hash)| (file.as_str(), hash.as_str()))
        .collect()
}

/// The check of the folder with no run, when the `source` and the `build` of
/// `committed` (the bytes of its `interface.json`) are the files and the
/// manifest of the folder now: the file with each `from` item made again
/// from the `interface.json` of the other workers (see [`list::relink`]).
/// The ERRORs of the file stay ERRORs. None: the run of the cases must make
/// the file (another source or build, no `source`, a file that does not read,
/// items with the old name of `evidence`, or two files of one called function).
/// The second value: the worker has a test database (`fixtures` of its cases).
pub async fn relinked(
    folder: &Path,
    compose: Option<&Path>,
    committed: &[u8],
    progress: &Progress,
) -> Result<Option<(Checked, bool)>, FxError> {
    let Ok(Json::Object(file)) = serde_json::from_slice::<Json>(committed) else {
        return Ok(None);
    };
    let (Some(Json::Object(written)), Some(Json::Object(build))) =
        (file.get("source"), file.get("build"))
    else {
        return Ok(None);
    };
    progress.phase("comparing the source").await;
    let manifest = target::read_manifest(folder)?.unwrap_or_default();
    if manifest.build.written != *build {
        return Ok(None);
    }
    let owned = folder.to_path_buf();
    let ((now, mut warnings), fixtures) = tokio::task::spawn_blocking(move || {
        let fixtures = !source::fixture_files(&owned).is_empty();
        source::source_of(&owned).map(|source| (source, fixtures))
    })
    .await
    .map_err(|error| FxError::bad(format!("the source stopped: {error}")))??;
    if pairs(written) != pairs(&now) {
        return Ok(None);
    }

    progress
        .phase("reading the interfaces of the other workers")
        .await;
    let compose = compose.map(target::load_compose).transpose()?;
    let target = target::read_target(&folder.to_string_lossy(), folder, compose.as_ref())?;
    let mut packages: HashMap<String, PathBuf> = HashMap::new();
    if target.packages().next().is_some() {
        let cache = crate::state::StateStore::package_cache()
            .map_err(|error| FxError::NoSandbox(format!("the package cache: {error}")))?;
        for member in target.packages() {
            let binary = target::fetch_package(member, &cache).await?;
            if let Some(dir) = binary.parent() {
                packages.insert(member.name.clone(), dir.to_path_buf());
            }
        }
    }
    let (files, unread) = target.files(&packages);
    // A file that is not read can be a dependency or a second owner: the full run says it.
    if !unread.is_empty() {
        return Ok(None);
    }
    let Some((interface, more)) = list::relink(&file, &files, fixtures) else {
        return Ok(None);
    };
    warnings.extend(more);
    let checked = Checked {
        errors: faults_of(&interface),
        warnings,
        interface,
        ..Checked::default()
    };
    Ok(Some((checked, fixtures)))
}

/// The ERRORs of an interface: each text of the `errors` of its functions,
/// once, with the functions that name it.
fn faults_of(interface: &Obj) -> Vec<Fault> {
    let mut out: IndexMap<String, Vec<String>> = IndexMap::new();
    let entries = interface
        .get("functions")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_obj);
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Json::as_str) else {
            continue;
        };
        let texts = entry
            .get("errors")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(Json::as_str);
        for text in texts {
            out.entry(text.to_string())
                .or_default()
                .push(id.to_string());
        }
    }
    out.into_iter()
        .map(|(text, functions)| Fault {
            text,
            functions: Some(functions),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_of_the_key_parses() {
        for name in Stale::NAMES {
            assert_eq!(Stale::parse(name).map(Stale::name), Some(name));
        }
        assert_eq!(Stale::parse("Refuse"), None);
        assert_eq!(Stale::default(), Stale::Refuse);
    }

    #[test]
    fn the_diff_shows_the_lines_that_differ() {
        let old = "{\n  \"a\": 1,\n  \"b\": 2\n}\n";
        let new = "{\n  \"a\": 1,\n  \"b\": 3\n}\n";
        let diff = diff(old, new, "w/interface.json");
        assert!(
            diff.starts_with("--- w/interface.json (the file)\n+++ w/interface.json (the check)\n"),
            "{diff}"
        );
        assert!(diff.contains("\n-  \"b\": 2\n+  \"b\": 3\n"), "{diff}");
        assert_eq!(super::diff(old, old, "w"), "");
    }

    #[test]
    fn the_errors_of_the_file_are_errors_again() {
        let interface: Obj = serde_json::from_str(
            r#"{"functions": [
                {"id": "a", "errors": ["x", "y"]},
                {"id": "b", "errors": ["x"]},
                {"id": "c"}
            ]}"#,
        )
        .expect("JSON");
        let faults = faults_of(&interface);
        assert_eq!(
            faults,
            vec![
                Fault {
                    text: "x".into(),
                    functions: Some(vec!["a".into(), "b".into()]),
                },
                Fault {
                    text: "y".into(),
                    functions: Some(vec!["a".into()]),
                },
            ]
        );
    }
}
