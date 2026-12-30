// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::generate`: the typed client library of the workers of a compose file.
//! It reads the compose file and the `interface.json` of each worker, and
//! writes `worker-clients/<target>/` beside the compose file. It reads files
//! only: no engine runs, and nothing is downloaded.
//!
//! ```text
//! select      the compose file, the interfaces, the add rules
//! text        the header and the comment of a function, in each language
//! calls       the calls of a worker as a tree of names
//! schema      a JSON Schema as a type of no language, with the budget
//! typed       the named types of Rust, Python and Go
//! sdk         the iii SDK that the Rust and the Go library take
//! javascript  the JavaScript library and its .d.ts types
//! rust        the Rust crate
//! python      the Python package
//! go          the Go module
//! ```
//!
//! A call checks each file before its first write: each file must parse, and
//! each file that it writes over or removes must read and be a file of the
//! generator. A refusal there changes nothing. An error of a write or a
//! removal after that can leave a part of the update: call again.

pub mod calls;
pub mod go;
pub mod javascript;
pub mod python;
pub mod rust;
pub mod schema;
pub mod sdk;
pub mod select;
pub mod text;
pub mod typed;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iii_sdk::RegisterFunction;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::clients::library_path;
use super::error::FxError;
use super::json::Json;
use super::target::{self, read_manifest};
use super::{Place, place_of, write_new};
use crate::config::{ComposeFile, WorkerSource};
use crate::daemon::Daemon;
use select::{Interface, Selection, shown};
use text::MARK;

/// The id of the function.
pub const FUNCTION_ID: &str = "fx::generate";

/// The folder of the libraries, beside the compose file.
pub const LIBRARY: &str = "worker-clients";

/// The targets: the languages of a library.
const TARGETS: [&str; 4] = ["javascript", "rust", "python", "go"];

const DESCRIPTION: &str = "Write the typed client library of the workers of a compose file: \
worker-clients/<target>/ beside the compose file (javascript, rust, python or go), from the \
interface.json of each worker. Named workers get their files; with no names, each file of the \
library is made again. It reads files only. With verify=true it writes nothing: a file whose header \
hash is not the interface.json now is FX_STALE.";

/// The request of `fx::generate`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GenerateRequest {
    /// The compose file. Default: the daemon's own file. A relative file is relative to the
    /// daemon's working folder.
    pub file: Option<String>,
    /// The language of the library: `javascript` (ES modules with `.d.ts` types), `rust`,
    /// `python` or `go`.
    pub target: String,
    /// The containers that get their file (`iii call` collects each `worker=`). Empty: each
    /// worker file of the library is made again.
    pub workers: Vec<String>,
    /// Write nothing: compare the `from <file> sha256:<hex>` line of the header of each file of
    /// these workers with the `interface.json` now. A difference is `FX_STALE`.
    pub verify: bool,
}

/// What `fx::generate` answers.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GenerateResult {
    pub target: String,
    /// The folder of the library, absolute.
    pub library: PathBuf,
    /// The workers of the library after the call.
    pub workers: Vec<String>,
    /// The files with new bytes, from the folder of the compose file. Empty with `verify`.
    pub written: Vec<String>,
    /// The files that left the library: their container left the compose file, or the
    /// worker has no such name now.
    pub removed: Vec<String>,
    pub warnings: Vec<String>,
    /// How each `path://` worker of the language of the target installs the library.
    pub installs: Vec<Install>,
}

/// The install of the library in one worker.
#[derive(Debug, Serialize, JsonSchema, PartialEq, Eq)]
pub struct Install {
    pub worker: String,
    /// The worker folder, from the folder of the compose file.
    pub folder: String,
    /// The command, in the worker folder.
    pub command: String,
}

/// A file of the library: its path in the folder, with `/`, and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub name: String,
    pub text: String,
}

/// The names that the files of a worker give the library: its calls and its
/// types.
#[derive(Clone, Debug, Default)]
pub struct Exports {
    /// The names of each call, from the first (`["cron", "runs", "list"]`); a
    /// Go package, or a module that the call keeps, as one name.
    pub calls: Vec<Vec<String>>,
    pub types: Vec<String>,
}

/// The files of the library that the generator wrote, by worker, as the
/// folder has them now.
#[derive(Debug, Default)]
pub struct Found {
    /// Each worker and its files, by name.
    pub workers: BTreeMap<String, Vec<String>>,
    /// A warning for each file of the form of a worker file that is not a file
    /// of the generator.
    pub warnings: Vec<String>,
}

/// The writer of the library of one target.
pub trait Writer {
    /// The workers with files in the library folder now.
    fn existing(
        &self,
        folder: &Path,
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Found, FxError>;

    /// The files of a worker that the call writes, and the names that they give.
    fn worker_files(&self, interface: &Interface) -> Result<(Vec<File>, Exports), FxError>;

    /// The names that the files of a worker that the call keeps give, as the
    /// files on the disk have them: the call does not make them again. Here:
    /// the module of each file ([`Self::module_of`]).
    fn kept_exports(
        &self,
        _folder: &Path,
        _worker: &str,
        files: &[String],
        _shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Exports, FxError> {
        let modules = files.iter().filter_map(|file| self.module_of(file));
        Ok(Exports {
            calls: modules.map(|module| vec![module]).collect(),
            types: Vec::new(),
        })
    }

    /// The first name of the calls of a file that more than one worker can
    /// give: `src/cron.rs` is `cron`. None: a file is of one worker.
    fn module_of(&self, _file: &str) -> Option<String> {
        None
    }

    /// The file of `module` with the calls of each of these workers there.
    fn module_file(&self, module: &str, _interfaces: &[&Interface]) -> Result<File, FxError> {
        Err(bad(format!("`{module}` is a name of one worker.")))
    }

    /// A name as the language and the file system compare it: two names of
    /// one form are a clash.
    fn fold(&self, name: &str) -> String {
        name.to_string()
    }

    /// The message when two workers give one name: the names of a call, or
    /// one name (a type, a module, a package).
    fn clash(&self, first: &str, worker: &str, names: &[String]) -> String;

    /// The common files for the workers of the library after the call, and
    /// warnings.
    fn common_files(
        &self,
        compose: &ComposeFile,
        folder: &Path,
        workers: &[(String, Exports)],
    ) -> Result<(Vec<File>, Vec<String>), FxError>;

    /// The file of a library that a worker can install.
    fn marker(&self) -> &'static str;

    /// Whether a worker of this `language` (of its `iii.worker.yaml`) installs the library.
    fn installs_in(&self, language: &str) -> bool;

    /// The install of the library at `path` (from the worker folder, local),
    /// in the worker folder.
    fn install(&self, path: &str, windows: bool) -> String;
}

/// The writer of a target.
fn writer_of(target: &str) -> Option<Box<dyn Writer>> {
    Some(match target {
        "javascript" => Box::new(javascript::JavaScript),
        "rust" => Box::new(rust::Rust),
        "python" => Box::new(python::Python),
        "go" => Box::new(go::Go),
        _ => return None,
    })
}

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The library of a request: it writes the files of the target, and removes
/// the files of a container that left the compose file.
pub fn generate(request: &GenerateRequest, place: &Place) -> Result<GenerateResult, FxError> {
    let target_name = request.target.trim();
    if target_name.is_empty() {
        return Err(bad(format!(
            "`target` is empty. It names the language of the library: {}.",
            TARGETS.join(", ")
        )));
    }
    let Some(writer) = writer_of(target_name) else {
        let why = match target_name {
            "typescript" => {
                "TypeScript is `javascript`: the library has `.d.ts` types.".to_string()
            }
            other => format!("`{other}` is not a target."),
        };
        return Err(bad(format!("{why} The targets: {}.", TARGETS.join(", "))));
    };
    let writer = writer.as_ref();
    let compose = compose_of(request, place)?;
    let folder = compose.base_dir.join(LIBRARY).join(target_name);
    let shown_file = |name: &str| shown(&compose, &folder.join(name));

    let found = writer.existing(&folder, &shown_file)?;
    let mut warnings = found.warnings.clone();
    let existing: Vec<String> = found.workers.keys().cloned().collect();
    if request.workers.is_empty() && existing.is_empty() {
        warnings.push(format!(
            "{} has no worker file. Name the workers: `iii call fx::generate target={target_name} worker=<name>`.",
            shown(&compose, &folder)
        ));
        // An index with no worker is still a library to install.
        let folder = fs::canonicalize(&folder).unwrap_or(folder);
        let (installs, unread) = installs(writer, target_name, &compose, &folder);
        warnings.extend(unread);
        return Ok(GenerateResult {
            target: target_name.to_string(),
            library: folder,
            workers: Vec::new(),
            written: Vec::new(),
            removed: Vec::new(),
            warnings,
            installs,
        });
    }
    let selection = select::select(&compose, &existing, &request.workers)?;
    warnings.extend(selection.warnings.iter().cloned());
    if request.verify {
        let named = &request.workers;
        let library = Library {
            target: target_name,
            folder: &folder,
            found: &found,
            shown_file: &shown_file,
        };
        verify_headers(writer, &library, named, &selection)?;
        let folder = fs::canonicalize(&folder).unwrap_or(folder);
        let (installs, unread) = installs(writer, target_name, &compose, &folder);
        warnings.extend(unread);
        return Ok(GenerateResult {
            target: target_name.to_string(),
            library: folder,
            workers: existing,
            written: Vec::new(),
            removed: Vec::new(),
            warnings,
            installs,
        });
    }

    let update = files_of(writer, &compose, &folder, &selection, &found, &shown_file)?;
    let files = update.files;
    warnings.extend(update.warnings);
    let removed = removed_files(&found, &selection, &files);
    check_files(&folder, &files, &removed, &shown_file)?;
    let (written, removed) = change_files(&folder, &files, &removed, &shown_file, &same_file)
        .map_err(|error| with_warnings(error, &warnings))?;
    let folder = fs::canonicalize(&folder).unwrap_or(folder);
    let (installs, unread) = installs(writer, target_name, &compose, &folder);
    warnings.extend(unread);
    Ok(GenerateResult {
        target: target_name.to_string(),
        library: folder,
        workers: update.workers,
        written,
        removed,
        warnings,
        installs,
    })
}

/// The library folder of a call with `verify`, as the call found it.
struct Library<'a> {
    target: &'a str,
    folder: &'a Path,
    found: &'a Found,
    shown_file: &'a dyn Fn(&str) -> String,
}

/// `verify`: each file that the call would write for a worker must be there
/// and name the interface of the worker now in its header (`from <file>
/// sha256:<hex>`); no other file of the worker may be there, and no worker
/// of the library may have left the compose file. Else `FX_STALE`, with a
/// line for each file. The files are made in memory only.
fn verify_headers(
    writer: &dyn Writer,
    library: &Library<'_>,
    named: &[String],
    selection: &Selection,
) -> Result<(), FxError> {
    let (found, shown_file) = (library.found, library.shown_file);
    let mut lines = Vec::new();
    for worker in &selection.remove {
        for name in found.workers.get(worker).into_iter().flatten() {
            lines.push(format!(
                "{}: `{worker}` left the compose file.",
                shown_file(name)
            ));
        }
    }
    for interface in &selection.write {
        let names = found
            .workers
            .get(&interface.worker)
            .map_or(&[][..], Vec::as_slice);
        let (files, _) = writer.worker_files(interface)?;
        let wanted: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        for name in wanted
            .iter()
            .filter(|name| !names.iter().any(|n| n == *name))
        {
            let (file, worker) = (shown_file(name), &interface.worker);
            lines.push(if found.workers.values().flatten().any(|n| n == *name) {
                format!("{file}: its header does not name `{worker}`: it has no calls of it.")
            } else {
                format!("{file}: the file of `{worker}` is not there.")
            });
        }
        for name in names.iter().filter(|name| !wanted.contains(&name.as_str())) {
            lines.push(format!(
                "{}: `{}` does not give this file now.",
                shown_file(name),
                interface.worker
            ));
        }
        let from = text::one_line(&interface.shown);
        for name in names.iter().filter(|name| wanted.contains(&name.as_str())) {
            let text = fs::read_to_string(library.folder.join(name))
                .map_err(|error| bad(format!("cannot read {}: {error}", shown_file(name))))?;
            match source_in(&text, interface) {
                Some(sha256) if sha256 == interface.sha256 => {}
                Some(sha256) => lines.push(format!(
                    "{}: from {from} sha256:{sha256}, and the file has sha256:{} now.",
                    shown_file(name),
                    interface.sha256
                )),
                None => lines.push(format!(
                    "{}: its header has no `from {from}` line.",
                    shown_file(name)
                )),
            }
        }
    }
    if lines.is_empty() {
        return Ok(());
    }
    let workers: String = named.iter().map(|name| format!(" worker={name}")).collect();
    let target = library.target;
    Err(FxError::Stale(format!(
        "the library is older than the interfaces. `iii call fx::generate target={target}{workers}` \
         makes it again.\n{}",
        lines.join("\n")
    )))
}

/// The compose file of the request, else the daemon's.
fn compose_of(request: &GenerateRequest, place: &Place) -> Result<ComposeFile, FxError> {
    let file = match request.file.as_deref().filter(|f| !f.trim().is_empty()) {
        Some(file) => target::resolve_path(file, &place.working),
        None => place.compose.clone().ok_or_else(|| {
            bad("no compose file: fx::generate reads the containers of a compose file. Give `file=<path>`.")
        })?,
    };
    if !file.is_file() {
        return Err(bad(format!(
            "the compose file {} is not there.",
            file.display()
        )));
    }
    target::load_compose(&file)
}

/// The error of a change of the library with the warnings of the call: the
/// next call finds the changed files, and may not give them again.
fn with_warnings(error: FxError, warnings: &[String]) -> FxError {
    match error {
        FxError::BadRequest(message) if !warnings.is_empty() => bad(format!(
            "{message}\nThe call can have changed other files of the library before this error. \
             Its warnings:\n{}",
            warnings.join("\n")
        )),
        error => error,
    }
}

/// What a call makes of the library.
struct Update {
    files: Vec<File>,
    /// The workers with a file in the library after the call, by name.
    workers: Vec<String>,
    warnings: Vec<String>,
}

/// The files that the call writes: each file of a written worker, then the
/// common files. The names that the workers give must differ, the names of the
/// kept files included.
///
/// A module of more than one worker has the calls of each one, in one file:
/// `cron::state::get` of `state` is in the module `cron` of `cron`. The call
/// makes it again when one of its workers is written or leaves it, from the
/// interface of each worker: of a kept one too, with a warning when that
/// interface is not the one of the file.
fn files_of(
    writer: &dyn Writer,
    compose: &ComposeFile,
    folder: &Path,
    selection: &Selection,
    found: &Found,
    shown_file: &dyn Fn(&str) -> String,
) -> Result<Update, FxError> {
    let mut files = Vec::new();
    let mut exports: BTreeMap<&str, Exports> = BTreeMap::new();
    // {a file: the workers whose calls the call writes in it}
    let mut givers: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for interface in &selection.write {
        let worker = interface.worker.as_str();
        let (written, names) = writer.worker_files(interface)?;
        for file in &written {
            givers.entry(file.name.clone()).or_default().insert(worker);
        }
        files.extend(written);
        exports.insert(worker, names);
    }
    // {a file on the disk: the workers of its header}
    let mut on_disk: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (worker, names) in &found.workers {
        for name in names {
            on_disk.entry(name).or_default().push(worker);
        }
    }
    for worker in &selection.keep {
        let names = found.workers.get(worker).map_or(&[][..], Vec::as_slice);
        let names = writer.kept_exports(folder, worker, names, shown_file)?;
        exports.insert(worker, names);
    }
    // The kept workers of a module that the call makes again.
    let mut kept: BTreeMap<&str, Interface> = BTreeMap::new();
    let mut warnings = Vec::new();
    // The workers with a file that the call does not make again.
    let mut in_library: BTreeSet<&str> = BTreeSet::new();
    for (name, workers) in on_disk {
        let stays = |worker: &&&str| selection.keep.iter().any(|keep| keep == **worker);
        let staying: Vec<&str> = workers.iter().filter(stays).copied().collect();
        let Some(module) = writer.module_of(name) else {
            in_library.extend(staying);
            continue;
        };
        if staying.len() == workers.len() && !givers.contains_key(name) {
            // No worker of the module changes. Its file is one name of the
            // library: the first worker has it for the check of the names.
            for worker in staying.iter().skip(1) {
                let names = exports.entry(worker).or_default();
                names.calls.retain(|names| names[0] != module);
            }
            in_library.extend(staying);
            continue;
        }
        let text = fs::read_to_string(folder.join(name))
            .map_err(|error| bad(format!("cannot read {}: {error}", shown_file(name))))?;
        for worker in staying {
            if !kept.contains_key(worker) {
                let interface = select::required(compose, worker).map_err(|error| {
                    bad(format!(
                        "{} has calls of `{worker}` too, and the call makes it again: {error}",
                        shown_file(name)
                    ))
                })?;
                kept.insert(worker, interface);
            }
            let interface = &kept[worker];
            if source_in(&text, interface).as_deref() != Some(interface.sha256.as_str()) {
                warnings.push(format!(
                    "{} is made again with the new {} of `{worker}`: a call of `{worker}` there \
                     can change or leave. Name `{worker}` in the call too, to make its other files again.",
                    shown_file(name),
                    interface.shown
                ));
            }
            let (_, mut now) = writer.worker_files(interface)?;
            now.calls.retain(|names| names[0] == module);
            if !now.calls.is_empty() {
                givers.entry(name.to_string()).or_default().insert(worker);
            }
            let names = exports.entry(worker).or_default();
            names.calls.retain(|names| names[0] != module);
            names.calls.extend(now.calls);
        }
    }
    let exports: Vec<(String, Exports)> = exports
        .into_iter()
        .map(|(worker, names)| (worker.to_string(), names))
        .collect();
    check_exports(writer, &exports)?;
    for (name, workers) in &givers {
        if workers.len() == 1 && files.iter().any(|file| file.name == *name) {
            continue;
        }
        let interfaces: Vec<&Interface> = workers
            .iter()
            .filter_map(|worker| {
                let written = selection.write.iter().find(|one| one.worker == *worker);
                written.or_else(|| kept.get(worker))
            })
            .collect();
        let module = writer.module_of(name).unwrap_or_default();
        files.retain(|file| file.name != *name);
        files.push(writer.module_file(&module, &interfaces)?);
    }
    let (common, more) = writer.common_files(compose, folder, &exports)?;
    files.extend(common);
    warnings.extend(more);
    in_library.extend(givers.values().flatten());
    Ok(Update {
        files,
        workers: in_library.into_iter().map(str::to_string).collect(),
        warnings,
    })
}

/// The SHA-256 (lower case) that the header of a file has for an interface.
fn source_in(text: &str, interface: &Interface) -> Option<String> {
    let from = text::one_line(&interface.shown);
    let sources = super::clients::sources_of(text);
    let source = sources.into_iter().find(|(path, _)| *path == from);
    source.map(|(_, sha256)| sha256.to_ascii_lowercase())
}

/// Two workers of one library cannot give one name: a call or a type of both,
/// or a call of one that is a group of calls of the other. Two groups of one
/// name are one group, with the calls of each worker.
fn check_exports(writer: &dyn Writer, workers: &[(String, Exports)]) -> Result<(), FxError> {
    struct Owner<'a> {
        worker: &'a str,
        /// The first name, as the worker has it.
        start: &'a str,
        group: bool,
    }
    let mut owners: HashMap<Vec<String>, Owner> = HashMap::new();
    for (worker, exports) in workers {
        let types = exports.types.iter().map(std::slice::from_ref);
        for path in exports.calls.iter().map(Vec::as_slice).chain(types) {
            let mut key = Vec::new();
            for (at, name) in path.iter().enumerate() {
                key.push(writer.fold(name));
                let (start, group) = (path[0].as_str(), at + 1 < path.len());
                let owner = owners.entry(key.clone()).or_insert(Owner {
                    worker,
                    start,
                    group,
                });
                if owner.worker == worker {
                    owner.group &= group;
                } else if !(owner.group && group && owner.start == start) {
                    return Err(bad(writer.clash(owner.worker, worker, &path[..=at])));
                }
            }
        }
    }
    Ok(())
}

/// Whether the bytes of a file of the library are a file of the generator: a
/// first line of `// iii:generated` (`#` in Python and TOML), white space
/// before it allowed, or a `"//"` key of `package.json` that starts with it.
pub fn is_generated(file_name: &str, bytes: &[u8]) -> bool {
    let base = file_name.rsplit('/').next().unwrap_or(file_name);
    if base == "package.json" {
        return serde_json::from_slice::<Json>(bytes).is_ok_and(|value| {
            value
                .get("//")
                .and_then(Json::as_str)
                .is_some_and(|text| text.starts_with(MARK))
        });
    }
    let mark = if base.ends_with(".py") || base.ends_with(".toml") || base == "py.typed" {
        "#"
    } else {
        "//"
    };
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    bytes[start..].starts_with(format!("{mark} {MARK}").as_bytes())
}

/// The files of the library folder that the generator wrote, by each worker
/// that a file names in its header (`worker: <key>`), from `paths`: the
/// files of the form of a worker file. A file with no header is a warning.
fn found_by_header(
    folder: &Path,
    paths: &[String],
    shown_file: &dyn Fn(&str) -> String,
) -> Result<Found, FxError> {
    let mut found = Found::default();
    for name in paths {
        let bytes = fs::read(folder.join(name))
            .map_err(|error| bad(format!("cannot read {}: {error}", shown_file(name))))?;
        if !is_generated(name, &bytes) {
            found.warnings.push(format!(
                "{} has no iii:generated header: fx::generate leaves it as it is, and the library does not use it.",
                shown_file(name)
            ));
            continue;
        }
        let workers = text::workers_of_header(&String::from_utf8_lossy(&bytes));
        if workers.is_empty() {
            found.warnings.push(format!(
                "{} names no worker in its header: fx::generate leaves it as it is.",
                shown_file(name)
            ));
        }
        for worker in workers {
            found.workers.entry(worker).or_default().push(name.clone());
        }
    }
    for files in found.workers.values_mut() {
        files.sort();
    }
    found.warnings.sort();
    Ok(found)
}

/// The names of the files in `folder` (from the folder of the library, with
/// `/`) that pass `keep`; none when the folder is not there.
fn files_in(
    library: &Path,
    folder: &str,
    keep: &dyn Fn(&str) -> bool,
) -> Result<Vec<String>, FxError> {
    let path = if folder.is_empty() {
        library.to_path_buf()
    } else {
        library.join(folder)
    };
    let entries = match fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(bad(format!("cannot read {}: {error}", path.display()))),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep(&name) {
            out.push(if folder.is_empty() {
                name
            } else {
                format!("{folder}/{name}")
            });
        }
    }
    out.sort();
    Ok(out)
}

/// Each file must parse before any is written: a `.js` as JavaScript, a
/// `.d.ts` as TypeScript, `.rs`, `.py` and `.go` in their grammar, a `.json`
/// as JSON, a `.toml` as TOML. `go.mod` and `py.typed` have no parse: the
/// generator checks the parts of `go.mod` before.
fn check_parse(files: &[File], shown_file: &dyn Fn(&str) -> String) -> Result<(), FxError> {
    for file in files {
        let at = if file.name.ends_with(".json") {
            serde_json::from_str::<Value>(&file.text)
                .err()
                .map(|error| (error.line(), error.column()))
        } else if file.name.ends_with(".toml") {
            file.text.parse::<toml::Table>().err().map(|error| {
                let at = error.span().map_or(0, |span| span.start);
                line_column(&file.text, at)
            })
        } else if file.name.ends_with("go.mod") || file.name.ends_with("py.typed") {
            None
        } else {
            let suffix = match file.name.rsplit_once('.').map(|(_, suffix)| suffix) {
                _ if file.name.ends_with(".d.ts") => ".ts",
                Some("rs") => ".rs",
                Some("py") => ".py",
                Some("go") => ".go",
                _ => ".js",
            };
            iii_fx_scan::syntax_error(suffix, file.text.as_bytes()).map_err(|error| {
                FxError::GenerateFailed(format!("cannot parse {}: {error:#}", file.name))
            })?
        };
        if let Some((line, column)) = at {
            return Err(FxError::GenerateFailed(format!(
                "fx::generate made {} with a syntax error at line {line}, column {column}. \
                 It wrote nothing.",
                shown_file(&file.name)
            )));
        }
    }
    Ok(())
}

/// The line and the column, from 1, of a byte of `text`.
fn line_column(text: &str, at: usize) -> (usize, usize) {
    let before = &text[..at.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |last| last.chars().count())
        + 1;
    (line, column)
}

/// The checks before [`change_files`]: each file must parse, and each file that
/// the call writes over or removes must read and be a file of the generator. A
/// refusal here changes nothing.
fn check_files(
    folder: &Path,
    files: &[File],
    removed: &[String],
    shown_file: &dyn Fn(&str) -> String,
) -> Result<(), FxError> {
    check_parse(files, shown_file)?;
    let names = files.iter().map(|file| file.name.as_str());
    for name in names.chain(removed.iter().map(String::as_str)) {
        match fs::read(folder.join(name)) {
            Ok(bytes) if !is_generated(name, &bytes) => {
                return Err(bad(format!(
                    "{} is not a file of fx::generate: it has no iii:generated header. Move it, then call again.",
                    shown_file(name)
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(bad(format!(
                    "cannot read {}: {error}. The call changed nothing.",
                    shown_file(name)
                )));
            }
        }
    }
    Ok(())
}

/// Writes `files` into `folder` and removes `removed`. An error can leave a
/// part of the update. `same`: whether two paths name one file. Returns the
/// files written and removed, as shown.
fn change_files(
    folder: &Path,
    files: &[File],
    removed: &[String],
    shown_file: &dyn Fn(&str) -> String,
    same: &dyn Fn(&Path, &Path) -> bool,
) -> Result<(Vec<String>, Vec<String>), FxError> {
    fs::create_dir_all(folder).map_err(|error| {
        bad(format!(
            "cannot make the folder {}: {error}",
            folder.display()
        ))
    })?;
    let mut written = Vec::new();
    for file in files {
        let path = folder.join(&file.name);
        if let Some(parent) = path.parent().filter(|parent| *parent != folder) {
            fs::create_dir_all(parent).map_err(|error| {
                bad(format!(
                    "cannot make the folder {}: {error}",
                    parent.display()
                ))
            })?;
        }
        if write_new(&path, &file.text)? {
            written.push(shown_file(&file.name));
        }
    }
    let mut gone = Vec::new();
    for name in removed {
        let path = folder.join(name);
        // On a case-insensitive volume, `state.js` and a new `State.js` are one file.
        if files
            .iter()
            .any(|file| same(&path, &folder.join(&file.name)))
        {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => gone.push(shown_file(name)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(bad(format!("cannot remove {}: {error}", shown_file(name))));
            }
        }
        // A folder of the library with no file now goes too: a Go package.
        if let Some(parent) = path.parent().filter(|parent| *parent != folder) {
            let _ = fs::remove_dir(parent);
        }
    }
    Ok((written, gone))
}

/// Whether two paths name one file.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!(
            (fs::metadata(a), fs::metadata(b)),
            (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino()
        )
    }
    #[cfg(not(unix))]
    {
        // The final path of an open file has the case of the volume.
        matches!(
            (fs::canonicalize(a), fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
    }
}

/// The files that leave the library: each file of a worker that leaves, and
/// each file of a written worker, that the call does not write now (a name
/// that the worker does not give any more).
fn removed_files(found: &Found, selection: &Selection, files: &[File]) -> Vec<String> {
    let written: std::collections::HashSet<&str> =
        files.iter().map(|file| file.name.as_str()).collect();
    let workers = selection.write.iter().map(|interface| &interface.worker);
    let mut out: Vec<String> = Vec::new();
    for worker in selection.remove.iter().chain(workers) {
        for name in found.workers.get(worker).into_iter().flatten() {
            if !written.contains(name.as_str()) && !out.contains(name) {
                out.push(name.clone());
            }
        }
    }
    out
}

/// The install of the library in each `path://` worker of the compose file
/// whose language the writer takes, and a warning for each manifest that
/// does not read. `library` is the canonical folder of the target. The
/// path of an install goes through the name `worker-clients`, a link or a
/// folder ([`library_path`]): the VMs of `fx::check` and its Go build copy
/// have the library there.
fn installs(
    writer: &dyn Writer,
    target: &str,
    compose: &ComposeFile,
    library: &Path,
) -> (Vec<Install>, Vec<String>) {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    if !library.join(writer.marker()).is_file() {
        return (out, warnings);
    }
    let base = fs::canonicalize(&compose.base_dir).unwrap_or_else(|_| compose.base_dir.clone());
    for (worker, container) in &compose.containers {
        let WorkerSource::Path { dir, .. } = &container.worker else {
            continue;
        };
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        let language = match read_manifest(&dir) {
            Ok(manifest) => manifest.and_then(|manifest| manifest.language),
            Err(error) => {
                warnings.push(format!("`{worker}`: {error}"));
                continue;
            }
        };
        if !language
            .as_deref()
            .is_some_and(|language| writer.installs_in(language))
        {
            continue;
        }
        let path = local_path(&library_path(&dir, &base, target));
        out.push(Install {
            worker: worker.clone(),
            folder: shown(compose, &dir),
            command: writer.install(&path, cfg!(windows)),
        });
    }
    (out, warnings)
}

/// A path that npm reads as a folder: `worker-clients/javascript` is a GitHub
/// repository to npm, `./worker-clients/javascript` is a folder.
fn local_path(path: &str) -> String {
    let local = path == "."
        || path.starts_with("./")
        || path.starts_with("../")
        || Path::new(path).is_absolute();
    if local {
        path.to_string()
    } else {
        format!("./{path}")
    }
}

/// A word of a shell command: as it is with no special character, else in
/// quotes (single for `sh`, double for the shells of Windows).
fn shell_word(text: &str, windows: bool) -> String {
    let plain = |c: char| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | '/' | ':' | '@' | '%' | '+' | '=' | ',')
            || (windows && c == '\\')
    };
    if !text.is_empty() && text.chars().all(plain) {
        text.to_string()
    } else if windows {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

// ---------------------------------------------------------------------------
// The function in the daemon
// ---------------------------------------------------------------------------

/// One call at a time writes a library.
static GENERATING: Mutex<()> = Mutex::new(());

/// Registers `fx::generate` on the daemon's engine.
pub fn register(daemon: &Arc<Daemon>) {
    let shared = Arc::clone(daemon);
    let mut registration = RegisterFunction::new_async(move |input: Value| {
        let daemon = Arc::clone(&shared);
        let request = super::decode_request::<GenerateRequest>(FUNCTION_ID, input);
        async move { handle(daemon, request?).await }
    })
    .description(DESCRIPTION)
    .metadata(json!({ "default_timeout_ms": 60_000, "idempotent": true }));
    if let Some(schema) = crate::remote::schema_for_value::<GenerateRequest>() {
        registration = registration.request_format(schema);
    }
    if let Some(schema) = crate::remote::schema_for_value::<GenerateResult>() {
        registration = registration.response_format(schema);
    }
    daemon
        .engine()
        .client()
        .register_function(FUNCTION_ID, registration);
}

async fn handle(daemon: Arc<Daemon>, request: GenerateRequest) -> Result<Value, iii_sdk::Error> {
    let place = place_of(&daemon, request.file.as_deref())
        .await
        .map_err(|error| error.to_remote())?;
    let result = tokio::task::spawn_blocking(move || {
        let _one = GENERATING.lock().unwrap_or_else(|p| p.into_inner());
        generate(&request, &place)
    })
    .await
    .map_err(|error| bad(format!("fx::generate stopped: {error}")).to_remote())?;
    result
        .map(|result| serde_json::to_value(result).unwrap_or(Value::Null))
        .map_err(|error| error.to_remote())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_all(
        folder: &Path,
        files: &[File],
        removed: &[String],
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<(Vec<String>, Vec<String>), FxError> {
        check_files(folder, files, removed, shown_file)?;
        change_files(folder, files, removed, shown_file, &same_file)
    }

    fn file(name: &str, text: &str) -> File {
        File {
            name: name.into(),
            text: text.into(),
        }
    }

    #[test]
    fn a_file_that_does_not_parse_writes_nothing() {
        let root = tempfile::tempdir().expect("a temp folder");
        let folder = root.path().join("worker-clients/javascript");
        let shown = |name: &str| format!("lib/{name}");
        let files = [
            file("a.js", "// iii:generated\nexport const a = 1\n"),
            file("b.d.ts", "// iii:generated\nexport type B = {\n"),
        ];
        let error = write_all(&folder, &files, &[], &shown).expect_err("b.d.ts does not parse");
        assert_eq!(error.code(), "FX_GENERATE_FAILED");
        assert!(
            error
                .to_string()
                .contains("lib/b.d.ts with a syntax error at line"),
            "{error}"
        );
        assert!(!folder.exists(), "nothing is written, not even the folder");
        let package = [file("package.json", "{\"//\": \"iii:generated\",}")];
        let error = write_all(&folder, &package, &[], &shown).expect_err("not JSON");
        assert_eq!(error.code(), "FX_GENERATE_FAILED");
        assert!(!folder.exists());
        // Each language of a library, and its manifest.
        let bad = [
            ("src/a.rs", "// iii:generated\npub fn a( {}\n"),
            ("a/a.py", "# iii:generated\ndef a(:\n"),
            ("a/a.go", "// iii:generated\npackage a\nfunc A( {}\n"),
            ("Cargo.toml", "# iii:generated\n[package\n"),
        ];
        for (name, text) in bad {
            let files = [
                file("src/ok.rs", "// iii:generated\npub fn ok() {}\n"),
                file(name, text),
            ];
            let error = write_all(&folder, &files, &[], &shown).expect_err(name);
            assert_eq!(error.code(), "FX_GENERATE_FAILED", "{name}");
            assert!(
                error.to_string().contains(&format!("lib/{name}")),
                "{error}"
            );
            assert!(!folder.exists(), "{name}: nothing is written");
        }
    }

    #[test]
    fn a_file_of_a_person_is_not_written_over_or_removed() {
        let root = tempfile::tempdir().expect("a temp folder");
        let folder = root.path();
        let shown = |name: &str| name.to_string();
        fs::write(folder.join("state.js"), "export const mine = 1\n").expect("write");
        let files = [
            file("index.js", "// iii:generated\nexport {}\n"),
            file("state.js", "// iii:generated\nexport const state = {}\n"),
        ];
        let error = write_all(folder, &files, &[], &shown).expect_err("state.js is mine");
        assert!(
            error
                .to_string()
                .contains("state.js is not a file of fx::generate"),
            "{error}"
        );
        assert!(!folder.join("index.js").exists(), "nothing is written");
        let error = write_all(folder, &files[..1], &["state.js".into()], &shown)
            .expect_err("state.js is mine");
        assert!(
            error
                .to_string()
                .contains("state.js is not a file of fx::generate"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("state.js")).expect("read"),
            "export const mine = 1\n"
        );
    }

    #[test]
    fn a_file_that_does_not_read_stops_the_call_before_any_write() {
        let root = tempfile::tempdir().expect("a temp folder");
        let folder = root.path();
        let shown = |name: &str| name.to_string();
        let old = "// iii:generated\nexport const notes = 1\n";
        fs::write(folder.join("notes.js"), old).expect("write");
        // A read that fails, and not as NotFound: a folder at the name of a file.
        fs::create_dir(folder.join("index.d.ts")).expect("folder");
        fs::create_dir(folder.join("gone.d.ts")).expect("folder");
        let files = [
            file("state.js", "// iii:generated\nexport const state = {}\n"),
            file("index.d.ts", "// iii:generated\nexport {}\n"),
        ];
        let error = write_all(folder, &files, &["notes.js".into()], &shown)
            .expect_err("index.d.ts does not read");
        assert!(
            error.to_string().starts_with("cannot read index.d.ts: "),
            "{error}"
        );
        let error = write_all(folder, &files[..1], &["gone.d.ts".into()], &shown)
            .expect_err("gone.d.ts does not read");
        assert!(
            error.to_string().starts_with("cannot read gone.d.ts: "),
            "{error}"
        );
        assert!(!folder.join("state.js").exists(), "nothing is written");
        assert_eq!(
            fs::read_to_string(folder.join("notes.js")).expect("read"),
            old
        );
    }

    #[test]
    fn a_removal_of_the_file_that_the_call_wrote_does_not_remove_it() {
        let root = tempfile::tempdir().expect("a temp folder");
        let folder = root.path();
        let shown = |name: &str| name.to_string();
        let old = "// iii:generated\nexport const state = 1\n";
        let new = "// iii:generated\nexport const State = 2\n";
        fs::write(folder.join("state.js"), old).expect("write");
        let files = [file("State.js", new)];
        let removed = ["state.js".to_string()];
        // A case-insensitive volume, as macOS and Windows have: one file.
        let one_file = |a: &Path, b: &Path| {
            a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        };
        let (written, gone) =
            change_files(folder, &files, &removed, &shown, &one_file).expect("written");
        assert_eq!(written, ["State.js"]);
        assert!(gone.is_empty(), "{gone:?}");
        assert_eq!(
            fs::read_to_string(folder.join("State.js")).expect("read"),
            new
        );
        // This volume: two files on a case-sensitive one, else one.
        fs::write(folder.join("state.js"), old).expect("write");
        let sensitive = !folder.join("STATE.JS").exists();
        let (_, gone) = write_all(folder, &files, &removed, &shown).expect("written");
        assert_eq!(
            fs::read_to_string(folder.join("State.js")).expect("read"),
            new
        );
        if sensitive {
            assert_eq!(gone, ["state.js"]);
            assert!(!folder.join("state.js").exists());
        } else {
            assert!(gone.is_empty(), "{gone:?}");
        }
    }

    #[test]
    fn a_path_in_the_worker_folder_starts_with_a_dot() {
        assert_eq!(
            local_path("worker-clients/javascript"),
            "./worker-clients/javascript"
        );
        assert_eq!(
            local_path("../../worker-clients/javascript"),
            "../../worker-clients/javascript"
        );
        assert_eq!(local_path("."), ".");
        #[cfg(unix)]
        assert_eq!(local_path("/w/worker-clients"), "/w/worker-clients");
        #[cfg(windows)]
        assert_eq!(local_path(r"C:\w\worker-clients"), r"C:\w\worker-clients");
    }

    #[test]
    fn a_path_with_a_space_is_one_word_of_the_command() {
        assert_eq!(
            shell_word("../../worker-clients/javascript", false),
            "../../worker-clients/javascript"
        );
        assert_eq!(
            shell_word("../../my project/worker-clients/javascript", false),
            "'../../my project/worker-clients/javascript'"
        );
        assert_eq!(shell_word("../it's/lib", false), r"'../it'\''s/lib'");
        assert_eq!(shell_word(r"..\lib", false), r"'..\lib'");
        assert_eq!(shell_word(r"C:\lib\x", true), r"C:\lib\x");
        assert_eq!(
            shell_word(r"C:\my project\lib", true),
            r#""C:\my project\lib""#
        );
    }
}
