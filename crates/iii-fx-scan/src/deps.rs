// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The local path dependencies of a Rust worker: their code runs in the worker,
//! so the scan reads it too.
//!
//! ```text
//! read      [dependencies] and [target.*.dependencies] with `path = "..."`, or with
//!           `workspace = true` and a `path` in [workspace.dependencies] of the root
//!           (`package.workspace`, else the nearest [workspace] above); and theirs
//! not read  a registry or git dependency, a dev- or build-dependency, a folder out of
//!           the repository of the worker (its real path, links followed), a folder in
//!           the worker folder (the worker's code), a folder under a skipped or hidden
//!           folder (`vendor/`, `examples/`, `.x/`), a folder with no Cargo.toml, a
//!           package of `fx::generate` (`# iii:generated`), a package of the SDK
//! bounded   each folder once; at most MOST_DEPENDENCIES folders
//! refused   a path dependency out of the repository (also of a worker in no
//!           repository), through a link out of it, with no folder or no
//!           Cargo.toml there, with no `.rs` file that the scan reads, or past
//!           MOST_DEPENDENCIES: the scan cannot read it. Not when its name is a
//!           package of the SDK or of `fx::generate`
//! ```
//!
//! The repository is the nearest folder at or above the worker with a `.git`.
//! A refused dependency makes each function of the worker unread: the check
//! gives it no grade from code (see [`Refused`]). The local dependencies of
//! Go, JavaScript and Python are in [`crate::local`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use crate::lang::Lang;
use crate::source::{skipped_for_rust, skipped_name, third_party};

/// The most path dependencies that the scan reads for one worker.
pub const MOST_DEPENDENCIES: usize = 64;

/// The tables of a Cargo.toml whose dependencies run in the worker.
const TABLES: [&str; 1] = ["dependencies"];

/// The packages of the iii SDK (`sdk/packages/rust`): the scan knows their
/// calls, as it does from a registry, and does not read their code.
const SDK_PACKAGES: [&str; 3] = ["iii-sdk", "iii-helpers", "iii-observability"];

/// The name of the packages of `fx::generate`, in each language: the scan
/// knows their calls as bindings.
pub(crate) const LIBRARY: &str = "worker-clients";

/// A local path dependency of the worker.
pub(crate) struct Dependency {
    /// The language of the code that the scan reads in it.
    pub lang: Lang,
    /// Its real folder.
    pub folder: PathBuf,
    /// Its folder from the real folder of the worker: `../crates/x`.
    pub prefix: String,
    /// The names that the code calls it by: `iii_console_ui`.
    pub names: Vec<String>,
    /// The files of its build script and its binaries that its Cargo.toml
    /// names, from its folder: they do not run in the worker.
    pub not_lib: Vec<String>,
    /// The real folder of the repository of the worker.
    pub repository: PathBuf,
    /// The real folders of its own path dependencies, also the ones that the
    /// scan does not read: the crates whose code its code can name. None when
    /// the walk stopped (at [`MOST_DEPENDENCIES`]) before its Cargo.toml.
    pub uses: Option<Vec<PathBuf>>,
    /// Where a manifest names it (`why` empty): a dependency in which the scan
    /// finds no file to read is refused there.
    pub named: Refused,
}

impl Dependency {
    /// The refusal of a dependency in which the scan finds no file to read: a
    /// package of built code only (`dist/`), or of another language.
    pub(crate) fn no_code(&self) -> Refused {
        Refused {
            why: "the scan finds no code of its language in it (built code only?)".to_string(),
            ..self.named.clone()
        }
    }
}

/// A local dependency that the scan cannot read: its code runs in the worker,
/// so each function of the worker is unread.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Refused {
    /// The manifest that names it, from the worker folder: `go.mod`, `../lib/package.json`.
    pub file: String,
    /// The line of the manifest that names it, from 1: 1 when the scan does not find it.
    pub line: usize,
    /// What the manifest says: `` `my-ui` (`../../ui`) ``.
    pub what: String,
    /// Why the scan does not read it.
    pub why: String,
}

/// The local dependencies of a worker that the scan reads, and the ones that it cannot read.
#[derive(Default)]
pub(crate) struct Found {
    pub read: Vec<Dependency>,
    pub refused: Vec<Refused>,
}

/// The first line, from 1, of the manifest `text` that holds each of `parts`; 1 with none.
pub(crate) fn line_of(text: &str, parts: &[&str]) -> usize {
    text.lines()
        .position(|line| parts.iter().all(|part| line.contains(part)))
        .map_or(1, |at| at + 1)
}

/// The repository of `folder` (a real path): the nearest folder at or above it
/// with a `.git` file or folder.
pub(crate) fn repository(folder: &Path) -> Option<PathBuf> {
    folder
        .ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

/// `declared` (a path of a Cargo.toml, with `/` or `\\`) from the folder `from`,
/// as cargo joins it: with no `.`, and each `..` taken out with the name before it.
/// Each part is pushed alone: a real Windows path (`\\?\\C:\\w`) reads no `/`.
fn join(from: &Path, declared: &str) -> PathBuf {
    if Path::new(declared).is_absolute() {
        return lexical(Path::new(declared));
    }
    let mut out = from.to_path_buf();
    for part in declared.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// `path` with no `.`, and each `..` taken out with the name before it, as
/// cargo joins the path of a dependency.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// `to` from `from`, two real folders: `../crates/x`.
pub(crate) fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<Component> = from.components().collect();
    let to: Vec<Component> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let parts: Vec<String> = std::iter::repeat_n("..".to_string(), from.len() - common)
        .chain(
            to[common..]
                .iter()
                .map(|part| part.as_os_str().to_string_lossy().into_owned()),
        )
        .collect();
    parts.join("/")
}

/// The Cargo.toml of the folder `dir`, by its real path, when that file is in
/// `repository`: a Cargo.toml that links out of the repository is not read.
fn manifest_in(dir: &Path, repository: &Path) -> Option<PathBuf> {
    file_in(dir, "Cargo.toml", repository)
}

/// The file `name` of the folder `dir`, by its real path, when that file is
/// in `repository`: a file that links out of the repository is not read.
pub(crate) fn file_in(dir: &Path, name: &str, repository: &Path) -> Option<PathBuf> {
    fs::canonicalize(dir.join(name))
        .ok()
        .filter(|file| file.starts_with(repository) && file.is_file())
}

/// A folder that the scan skips in a worker, on the path `prefix` from the
/// worker: `vendor/`, `examples/`, a hidden folder.
pub(crate) fn skipped(prefix: &str) -> bool {
    prefix
        .split('/')
        .any(|part| skipped_name(part) || hidden(part))
}

fn hidden(part: &str) -> bool {
    part.starts_with('.') && part != ".."
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    text.parse::<toml::Table>()
        .with_context(|| format!("{} is not TOML", path.display()))
}

/// The name of a crate in Rust code: `iii-console-ui` is `iii_console_ui`.
fn crate_name(name: &str) -> String {
    name.replace('-', "_")
}

/// The root of the workspace of the crate in `dir` (a real folder), with its
/// Cargo.toml: the folder of `package.workspace` of `manifest`, else the
/// nearest folder at or above `dir` whose Cargo.toml has a `[workspace]`. In
/// `repository` only.
fn workspace_of(
    dir: &Path,
    manifest: &toml::Table,
    repository: &Path,
) -> Result<Option<(PathBuf, toml::Table)>> {
    let named = manifest
        .get("package")
        .and_then(|p| p.get("workspace"))
        .and_then(toml::Value::as_str);
    if let Some(named) = named {
        let Ok(root) = fs::canonicalize(join(dir, named)) else {
            return Ok(None);
        };
        let file = manifest_in(&root, repository).filter(|_| root.starts_with(repository));
        return match file {
            Some(file) => Ok(Some((root, read_toml(&file)?))),
            None => Ok(None),
        };
    }
    for folder in dir.ancestors() {
        if !folder.starts_with(repository) {
            break;
        }
        let Some(manifest) = manifest_in(folder, repository) else {
            continue;
        };
        let table = read_toml(&manifest)?;
        if table.get("workspace").is_some_and(toml::Value::is_table) {
            return Ok(Some((folder.to_path_buf(), table)));
        }
    }
    Ok(None)
}

/// The dependency tables of a Cargo.toml: [`TABLES`], also under each `[target.*]`.
fn tables(manifest: &toml::Table) -> Vec<&toml::Table> {
    let mut out: Vec<&toml::Table> = TABLES
        .iter()
        .filter_map(|key| manifest.get(*key).and_then(toml::Value::as_table))
        .collect();
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    for target in targets.into_iter().flat_map(|t| t.values()) {
        out.extend(
            TABLES
                .iter()
                .filter_map(|key| target.get(*key).and_then(toml::Value::as_table)),
        );
    }
    out
}

/// The local dependencies of the worker in `folder`: the Rust path
/// dependencies, and theirs in turn, then the local dependencies of Go,
/// JavaScript and Python ([`crate::local`]), each once, in the order that
/// they are found; and the ones that the scan cannot read. A manifest that
/// the scan cannot parse is an error, as a file that the scan cannot read.
pub(crate) fn path_dependencies(folder: &Path) -> Result<Found> {
    let mut found = walk(folder, &mut Vec::new())?;
    let local = crate::local::local_dependencies(folder)?;
    found.read.extend(local.read);
    found.refused.extend(local.refused);
    Ok(found)
}

/// The real folders of the path dependencies of the Rust worker in `folder`
/// that the scan reads, in the worker folder or out of it: the crates whose
/// code the coverage of the worker must also measure. The same bounds as the
/// scan: no registry or git crate, no SDK, nothing out of the repository.
pub fn path_dependency_folders(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut inner = Vec::new();
    let out = walk(folder, &mut inner)?;
    inner.extend(out.read.into_iter().map(|dependency| dependency.folder));
    Ok(inner)
}

/// The first folder of the real path `folder`: the bound of a worker in no repository.
pub(crate) fn root_of(folder: &Path) -> PathBuf {
    folder.ancestors().last().unwrap_or(folder).to_path_buf()
}

/// A dependency that the scan knows by its name, with no read of its code:
/// a package of the SDK, or of `fx::generate`.
fn known(names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| SDK_PACKAGES.contains(name) || *name == LIBRARY)
}

/// The Rust part of [`path_dependencies`]; `inner` gets the real folders of
/// the dependencies in the worker folder.
fn walk(folder: &Path, inner: &mut Vec<PathBuf>) -> Result<Found> {
    if !folder.join("Cargo.toml").is_file() {
        return Ok(Found::default());
    }
    let worker = fs::canonicalize(folder)
        .with_context(|| format!("read the folder {}", folder.display()))?;
    let in_repository = repository(&worker);
    // A worker in no repository reads its manifests in the bound of the root,
    // and no dependency: each one is out of the repository.
    let repository = in_repository.clone().unwrap_or_else(|| root_of(&worker));
    let mut seen = BTreeSet::from([worker.clone()]);
    let mut uses: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut out = Vec::new();
    let mut refused = Vec::new();
    let mut todo = VecDeque::from([worker.clone()]);
    while let Some(dir) = todo.pop_front() {
        // Its edges are known, also with none.
        uses.entry(dir.clone()).or_default();
        let Some(manifest) = manifest_in(&dir, &repository) else {
            continue; // the worker's own Cargo.toml links out of the repository
        };
        let text = fs::read_to_string(&manifest)
            .with_context(|| format!("read {}", manifest.display()))?;
        let manifest = text
            .parse::<toml::Table>()
            .with_context(|| format!("{} is not TOML", manifest.display()))?;
        let file = match relative(&worker, &dir).as_str() {
            "" => "Cargo.toml".to_string(),
            prefix => format!("{prefix}/Cargo.toml"),
        };
        let refuse = |key: &str, declared: &str, why: String| Refused {
            file: file.clone(),
            line: line_of(&text, &[key]),
            what: format!("`{key}` (`{declared}`)"),
            why,
        };
        // Read once, at the first `{ workspace = true }`.
        let mut workspace: Option<Option<(PathBuf, toml::Table)>> = None;
        for (key, spec) in tables(&manifest).into_iter().flatten() {
            let Some(spec) = spec.as_table() else {
                continue; // a version
            };
            let package = spec.get("package").and_then(toml::Value::as_str);
            let is_known = known(&[key.as_str(), package.unwrap_or_default()]);
            let (from, declared) = match spec.get("path").and_then(toml::Value::as_str) {
                Some(path) => (dir.clone(), path.to_string()),
                None if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                    if workspace.is_none() {
                        // A root above the repository (a worker with its own `.git` in a
                        // workspace) only says where each dependency is: one out of the
                        // repository is refused below.
                        let found = match workspace_of(&dir, &manifest, &repository)? {
                            Some(found) => Some(found),
                            None => workspace_of(&dir, &manifest, &root_of(&dir))?,
                        };
                        workspace = Some(found);
                    }
                    let Some(Some((root, table))) = &workspace else {
                        if !is_known {
                            let why = "the scan finds no workspace root of it in the repository";
                            refused.push(refuse(key, "workspace = true", why.to_string()));
                        }
                        continue;
                    };
                    let path = table
                        .get("workspace")
                        .and_then(|w| w.get("dependencies"))
                        .and_then(|d| d.get(key))
                        .and_then(|d| d.get("path"))
                        .and_then(toml::Value::as_str);
                    match path {
                        Some(path) => (root.clone(), path.to_string()),
                        None => continue,
                    }
                }
                None => continue, // a registry or git dependency
            };
            // Its real folder, in the repository: a link out of it is not followed.
            let Ok(real) = fs::canonicalize(join(&from, &declared)) else {
                if !is_known {
                    refused.push(refuse(
                        key,
                        &declared,
                        "its folder is not there".to_string(),
                    ));
                }
                continue;
            };
            // Each edge, also to a crate that the scan does not read.
            uses.entry(dir.clone()).or_default().push(real.clone());
            let prefix = relative(&worker, &real);
            // Vendored code (`vendor/`, ...) is third-party code, as a registry crate: not read.
            // A crate in `tests/` is read: `[dependencies]` says that it is in the worker.
            if prefix
                .split('/')
                .any(|part| third_party(part) || hidden(part))
            {
                continue;
            }
            // A package of `fx::generate` is known wherever it is: its manifest only is read.
            if crate::local::generated_package(Lang::Rust, &real) {
                continue;
            }
            // The worker folder is read, also in no repository.
            let bounded = real.starts_with(&worker)
                || (in_repository.is_some() && real.starts_with(&repository));
            if !bounded {
                if !is_known {
                    let why = match in_repository {
                        None => "the worker is in no repository (no `.git` above it)",
                        Some(_) => "its real folder is out of the repository of the worker",
                    };
                    refused.push(refuse(key, &declared, why.to_string()));
                }
                continue;
            }
            let Some(dependency) = manifest_in(&real, &repository) else {
                if !is_known {
                    let why = "it has no Cargo.toml in the repository of the worker";
                    refused.push(refuse(key, &declared, why.to_string()));
                }
                continue;
            };
            if seen.contains(&real) {
                // Read once; another crate can call it by another name.
                if let Some(read) = out.iter_mut().find(|d: &&mut Dependency| d.folder == real) {
                    read.names.push(crate_name(key));
                    read.names.sort();
                    read.names.dedup();
                }
                continue;
            }
            // The worker is in `seen`: at most MOST_DEPENDENCIES folders more, before a read.
            if seen.len() > MOST_DEPENDENCIES {
                let why =
                    format!("the worker has more than {MOST_DEPENDENCIES} local dependencies");
                refused.push(refuse(key, &declared, why));
                return Ok(with_uses(out, uses, refused));
            }
            seen.insert(real.clone());
            let bytes =
                fs::read(&dependency).with_context(|| format!("read {}", dependency.display()))?;
            if crate::source::generated(&bytes) {
                continue; // a package of `fx::generate`: its calls are bindings
            }
            let table = read_toml(&dependency)?;
            let package = table
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(toml::Value::as_str);
            if package.is_some_and(|name| SDK_PACKAGES.contains(&name)) {
                continue;
            }
            if real.starts_with(&worker) && !skipped_for_rust(prefix.split('/')) {
                // In the worker folder: the scan reads its code with the worker's.
                inner.push(real.clone());
                todo.push_back(real);
                continue;
            }
            let mut names = vec![crate_name(key)];
            let lib = table
                .get("lib")
                .and_then(|l| l.get("name"))
                .and_then(toml::Value::as_str);
            names.extend(package.into_iter().chain(lib).map(crate_name));
            names.sort();
            names.dedup();
            let build = table
                .get("package")
                .and_then(|p| p.get("build"))
                .and_then(toml::Value::as_str);
            let bins = table
                .get("bin")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|bin| bin.get("path").and_then(toml::Value::as_str));
            let not_lib = build
                .into_iter()
                .chain(bins)
                .map(|path| {
                    lexical(Path::new(path))
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect();
            out.push(Dependency {
                lang: Lang::Rust,
                prefix,
                folder: real.clone(),
                names,
                not_lib,
                repository: repository.clone(),
                uses: None,
                named: refuse(key, &declared, String::new()),
            });
            todo.push_back(real);
        }
    }
    Ok(with_uses(out, uses, refused))
}

fn with_uses(
    mut out: Vec<Dependency>,
    mut uses: BTreeMap<PathBuf, Vec<PathBuf>>,
    refused: Vec<Refused>,
) -> Found {
    for dependency in &mut out {
        dependency.uses = uses.remove(&dependency.folder);
    }
    Found { read: out, refused }
}
