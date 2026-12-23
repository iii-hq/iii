// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The inputs of `fx::check`: the worker folder, its `iii.worker.yaml`, its
//! compose entry and the workers that run with it, and its `cases.json`. A
//! port of `load_project`, `describe`, `bindings_of` and `cases_of` of the
//! demo. Nothing here builds, starts or downloads a worker; see
//! [`fetch_package`] for the one download.
//!
//! ```text
//! path ─► worker_folder ─► compose entry? ─┬─ yes: load_project (target + needs + dependents)
//!                                          └─ no:  the target alone
//!      ─► read_cases ─► Target ─► interfaces ─► reads (scan) ─► plan
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use iii_fx_coverage::Tool;
use iii_fx_scan::Bindings;
use indexmap::IndexMap;
use regex::Regex;

use super::clients::{self, Library};
use super::error::FxError;
use super::gate::{self, read_text};
use super::generate::text::{id_of, public_functions};
use super::json::{Json, Obj, py_str};
use super::list::repeated_id;
use super::mocks::{Destination, Kind, check_mock, destinations};
use super::places::{Given, yaml_to_json};
use super::postgres::{self, Fixture};
use super::run::{Case, Plan, Read};
use super::source::{admitted, unquoted};
use super::verify::Stale;
use crate::config::{ComposeFile, Container, WorkerSource};
use crate::registry::{Payload, Platform};
use crate::sandbox;

pub use crate::manifest::MANIFEST_FILE;

pub const CASES_FILE: &str = "cases.json";
pub const INTERFACE_FILE: &str = "interface.json";

/// The image of a binary: a Linux with glibc, and no more.
pub const BINARY_IMAGE: &str = "node";

/// The image of each source language.
const IMAGES: [(&str, &str); 3] = [
    ("javascript", "node"),
    ("typescript", "node"),
    ("python", "python"),
];

/// The install command when the manifest has none, by the file that asks for it.
const INSTALLS: [(&str, &str); 2] = [
    ("package.json", "npm install"),
    ("requirements.txt", "pip install -r requirements.txt"),
];

/// The language of the names of the bindings of each worker language: the
/// names of the library `worker-clients` and of the demo module `workers`.
const BINDINGS: [(&str, &str); 5] = [
    ("javascript", "typescript"),
    ("typescript", "typescript"),
    ("rust", "rust"),
    ("python", "python"),
    ("go", "go"),
];

/// The end of the name of the async call of a function in the Python library:
/// `state.set_async`.
const PYTHON_ASYNC: &str = "_async";

const RUST_KEYWORDS: [&str; 39] = [
    "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "yield",
];

/// `keyword.kwlist` of Python 3.13.
const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

// ---------------------------------------------------------------------------
// The folder and the manifest
// ---------------------------------------------------------------------------

/// The folder that a relative `path` is relative to: the folder of the
/// daemon's compose file, else the daemon's working folder.
pub fn base_dir(compose_file: Option<&Path>, working: &Path) -> PathBuf {
    compose_file
        .and_then(Path::parent)
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(working)
        .to_path_buf()
}

/// `path` as given, or under `base` when it is relative, with no `.` part. It
/// reads no file.
pub fn resolve_path(path: &str, base: &Path) -> PathBuf {
    crate::config::normalize(&base.join(path))
}

/// The worker folder of a request: a folder with an `iii.worker.yaml`, as its
/// canonical path.
pub fn worker_folder(path: &str, base: &Path) -> Result<PathBuf, FxError> {
    if path.trim().is_empty() {
        return Err(bad("`path` is empty. It names the folder of the worker."));
    }
    let joined = resolve_path(path, base);
    let folder = fs::canonicalize(&joined)
        .ok()
        .filter(|folder| folder.is_dir())
        .ok_or_else(|| bad(format!("{} is not a folder.", joined.display())))?;
    if !folder.join(MANIFEST_FILE).is_file() {
        return Err(bad(format!("{} has no {MANIFEST_FILE}.", folder.display())));
    }
    Ok(folder)
}

/// The `build` of an `iii.worker.yaml`: the block as written, and what the
/// check applies of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Build {
    /// The block as written; `{}` when the manifest has none.
    pub written: Obj,
    /// `features` of a Rust worker: `cargo build --features`.
    pub features: Vec<String>,
    /// `tags` of a Go worker: `go build -tags`.
    pub tags: Vec<String>,
}

/// What the check reads of an `iii.worker.yaml`. Other keys are not read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkerManifest {
    pub name: Option<String>,
    pub language: Option<String>,
    pub deploy: Option<String>,
    pub bin: Option<String>,
    /// `scripts.install`.
    pub install: Option<String>,
    /// `scripts.start`.
    pub start: Option<String>,
    /// The keys of `dependencies` (or its items, when it is a list).
    pub dependencies: Vec<String>,
    pub build: Build,
    /// `fx.stale`: what a check with `verify` does with a stale `interface.json`.
    pub stale: Stale,
}

/// The language that a manifest gives when it has no `language`: its
/// `runtime.kind`. The one reader of this fallback: the VM call and the
/// generator both read a worker's language through the manifest.
pub fn runtime_kind(map: &serde_yaml::Mapping) -> Option<String> {
    map.get("runtime")?
        .get("kind")?
        .as_str()
        .map(str::to_string)
}

/// The language of the worker in `folder`, as the manifest gives it
/// (`language`, else `runtime.kind`). None when the manifest is missing or
/// has none.
pub fn worker_language(folder: &Path) -> Option<String> {
    let value = manifest_yaml(&folder.join(MANIFEST_FILE)).ok()??;
    let map = value.as_mapping()?;
    match map.get("language") {
        None | Some(serde_yaml::Value::Null) => runtime_kind(map),
        Some(language) => language.as_str().map(str::to_string),
    }
}

/// The manifest in `folder`, or None when there is none.
pub fn read_manifest(folder: &Path) -> Result<Option<WorkerManifest>, FxError> {
    let path = folder.join(MANIFEST_FILE);
    let Some(value) = manifest_yaml(&path)? else {
        return Ok(None);
    };
    manifest_of(&value, &path).map(Some)
}

/// The `dependencies` of the manifest in `folder`, and no other key: a worker
/// out of the run is not checked.
fn read_dependencies(folder: &Path) -> Result<Vec<String>, FxError> {
    let path = folder.join(MANIFEST_FILE);
    let Some(value) = manifest_yaml(&path)? else {
        return Ok(Vec::new());
    };
    let empty = serde_yaml::Mapping::new();
    dependencies_of(mapping_of(&value, &path, &empty)?, &path)
}

fn manifest_yaml(path: &Path) -> Result<Option<serde_yaml::Value>, FxError> {
    let text = match read_text(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(bad(format!("cannot read {}: {error}", path.display()))),
    };
    serde_yaml::from_str(&text)
        .map(Some)
        .map_err(|error| bad(format!("{} is not YAML: {error}", path.display())))
}

fn mapping_of<'a>(
    value: &'a serde_yaml::Value,
    path: &Path,
    empty: &'a serde_yaml::Mapping,
) -> Result<&'a serde_yaml::Mapping, FxError> {
    match value {
        serde_yaml::Value::Mapping(map) => Ok(map),
        serde_yaml::Value::Null => Ok(empty),
        _ => Err(bad(format!("{} must be a mapping.", path.display()))),
    }
}

/// The keys of `dependencies` (or its items, when it is a list).
fn dependencies_of(map: &serde_yaml::Mapping, path: &Path) -> Result<Vec<String>, FxError> {
    use serde_yaml::Value;
    let names = |items: &mut dyn Iterator<Item = &Value>| -> Result<Vec<String>, FxError> {
        items
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    bad(format!(
                        "each of the `dependencies` in {} must be a name.",
                        path.display()
                    ))
                })
            })
            .collect()
    };
    match map.get("dependencies") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Mapping(deps)) => names(&mut deps.keys()),
        Some(Value::Sequence(deps)) => names(&mut deps.iter()),
        Some(_) => Err(bad(format!(
            "`dependencies` in {} must be a mapping.",
            path.display()
        ))),
    }
}

fn manifest_of(value: &serde_yaml::Value, path: &Path) -> Result<WorkerManifest, FxError> {
    use serde_yaml::Value;
    let empty = serde_yaml::Mapping::new();
    let map = mapping_of(value, path, &empty)?;
    let text = |map: &serde_yaml::Mapping, key: &str| -> Result<Option<String>, FxError> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(bad(format!(
                "`{key}` in {} must be a text.",
                path.display()
            ))),
        }
    };
    let scripts = match map.get("scripts") {
        None | Some(Value::Null) => &empty,
        Some(Value::Mapping(scripts)) => scripts,
        Some(_) => {
            return Err(bad(format!(
                "`scripts` in {} must be a mapping.",
                path.display()
            )));
        }
    };
    let dependencies = dependencies_of(map, path)?;
    let language = match text(map, "language")? {
        Some(language) => Some(language),
        None => runtime_kind(map),
    };
    let build = build_of(map.get("build"), language.as_deref(), path)?;
    let stale = stale_of(map.get("fx"), path)?;
    Ok(WorkerManifest {
        name: text(map, "name")?,
        language,
        deploy: text(map, "deploy")?,
        bin: text(map, "bin")?,
        install: text(scripts, "install")?,
        start: text(scripts, "start")?,
        dependencies,
        build,
        stale,
    })
}

/// The `fx` group: `stale`, one of [`Stale::NAMES`]. Any other key or value is
/// refused: the check would not do what it says.
fn stale_of(value: Option<&serde_yaml::Value>, path: &Path) -> Result<Stale, FxError> {
    use serde_yaml::Value;
    let map = match value {
        None | Some(Value::Null) => return Ok(Stale::default()),
        Some(Value::Mapping(map)) => map,
        Some(_) => {
            return Err(bad(format!(
                "`fx` in {} must be a mapping.",
                path.display()
            )));
        }
    };
    let mut stale = Stale::default();
    for (key, value) in map {
        let key = key.as_str().unwrap_or_default();
        if key != "stale" {
            return Err(bad(format!(
                "`fx.{key}` in {}: fx::check reads `stale` of `fx`.",
                path.display()
            )));
        }
        stale = match value {
            Value::Null => Stale::default(),
            Value::String(text) => Stale::parse(text).ok_or_else(|| {
                bad(format!(
                    "`fx.stale` in {} is `{text}`: it takes {}.",
                    path.display(),
                    names(&Stale::NAMES)
                ))
            })?,
            _ => {
                return Err(bad(format!(
                    "`fx.stale` in {} must be one of {}.",
                    path.display(),
                    names(&Stale::NAMES)
                )));
            }
        };
    }
    Ok(stale)
}

/// `a`, `b` or `c`.
fn names(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// The `build` block: `features` (Rust) and `tags` (Go), each a list of names.
/// The check does not run a `prebuild` step yet: a worker with one is refused.
fn build_of(
    value: Option<&serde_yaml::Value>,
    language: Option<&str>,
    path: &Path,
) -> Result<Build, FxError> {
    use serde_yaml::Value;
    let map = match value {
        None | Some(Value::Null) => return Ok(Build::default()),
        Some(Value::Mapping(map)) => map,
        Some(_) => {
            return Err(bad(format!(
                "`build` in {} must be a mapping.",
                path.display()
            )));
        }
    };
    let mut out = Build {
        written: yaml_to_json(&Value::Mapping(map.clone()))
            .as_obj()
            .cloned()
            .unwrap_or_default(),
        ..Build::default()
    };
    for (key, value) in map {
        let key = key.as_str().unwrap_or_default();
        let (names, needs) = match key {
            "prebuild" => {
                return Err(bad(format!(
                    "`build.prebuild` in {}: fx::check does not run a prebuild step yet.",
                    path.display()
                )));
            }
            "features" => (&mut out.features, "rust"),
            "tags" => (&mut out.tags, "go"),
            _ => {
                return Err(bad(format!(
                    "`build.{key}` in {}: fx::check reads `features` (Rust) and `tags` (Go) of `build`.",
                    path.display()
                )));
            }
        };
        let list = match value {
            Value::Null => continue,
            Value::Sequence(items) => items.iter().map(Value::as_str).collect::<Option<Vec<_>>>(),
            _ => None,
        };
        let Some(list) = list.filter(|list| list.iter().all(|name| !name.trim().is_empty())) else {
            return Err(bad(format!(
                "`build.{key}` in {} must be a list of names.",
                path.display()
            )));
        };
        if language != Some(needs) {
            return Err(bad(format!(
                "`build.{key}` in {} is for a worker with `language: {needs}`.",
                path.display()
            )));
        }
        *names = list.into_iter().map(str::to_string).collect();
    }
    Ok(out)
}

/// Loads a compose file for the check, with its lock: it has the name of the package behind an
/// alias. A lock that cannot be read changes nothing: the check does not run its versions.
pub fn load_compose(path: &Path) -> Result<ComposeFile, FxError> {
    let mut compose =
        ComposeFile::load(path).map_err(|error| bad(format!("the compose file: {error}")))?;
    let _ = crate::lockfile::attach(&mut compose);
    Ok(compose)
}

/// The key of the compose entry whose `path://` is `folder` (a canonical path).
pub fn entry_of<'a>(compose: &'a ComposeFile, folder: &Path) -> Result<Option<&'a str>, FxError> {
    let found: Vec<&str> = compose
        .containers
        .iter()
        .filter(|(_, container)| match &container.worker {
            WorkerSource::Path { dir, .. } => fs::canonicalize(dir).is_ok_and(|dir| dir == folder),
            WorkerSource::Package { .. } => false,
        })
        .map(|(key, _)| key.as_str())
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [key] => Ok(Some(key)),
        keys => Err(bad(format!(
            "{} runs {} in {} containers: {}. The check takes a folder of one container.",
            compose.path.display(),
            folder.display(),
            keys.len(),
            keys.join(", ")
        ))),
    }
}

// ---------------------------------------------------------------------------
// The workers of the run
// ---------------------------------------------------------------------------

/// How a worker gets to its VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Run {
    /// JavaScript, TypeScript or Python source. The VM installs and starts it.
    /// Its files are the build's ([`super::build::source_files`]).
    Source {
        language: String,
        install: String,
        start: String,
    },
    /// A `deploy: binary` worker whose source the build step builds: Rust with
    /// a `Cargo.toml`, Go with a `go.mod`.
    Build {
        language: String,
        bin: String,
        start: String,
    },
    /// A `deploy: binary` worker with its binary beside its manifest.
    Binary { path: PathBuf, start: String },
    /// A `package://` worker: the Linux build of the registry (see [`fetch_package`]).
    /// It starts as `./<the name of its binary>`.
    Package { reference: String, version: String },
}

impl Run {
    /// The image of the VM.
    pub fn image(&self) -> &'static str {
        match self {
            Run::Source { language, .. } => image_of(language).unwrap_or(BINARY_IMAGE),
            _ => BINARY_IMAGE,
        }
    }

    /// The language of a worker with source.
    pub fn language(&self) -> Option<&str> {
        match self {
            Run::Source { language, .. } | Run::Build { language, .. } => Some(language),
            _ => None,
        }
    }
}

fn image_of(language: &str) -> Option<&'static str> {
    IMAGES
        .iter()
        .find(|(name, _)| *name == language)
        .map(|(_, image)| *image)
}

/// A worker of the run: the target, a dependency or a dependent.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    /// The compose key, or the name of the target that runs alone.
    pub name: String,
    /// The folder of a `path://` worker.
    pub folder: Option<PathBuf>,
    /// The env from compose: `III_CONFIG_NAME` first, then `environment`.
    pub environment: IndexMap<String, String>,
    /// `config_override`, or `{}`.
    pub config: Json,
    /// `start_after`, then the `dependencies` of its manifest.
    pub needs: Vec<String>,
    pub run: Run,
    /// Why the check cannot start it: it has no start command, or its `scripts.run` boots a VM
    /// in a form that the check cannot read. A check that starts no worker does not need it.
    pub no_start: Option<String>,
    /// The `interface.json` of a `path://` worker that is not the target: it
    /// goes beside its program, and its SDK reads it.
    pub interface: Option<PathBuf>,
}

impl Member {
    /// What compose gives to the worker.
    pub fn compose(&self) -> Given {
        Given {
            env: Json::Object(
                self.environment
                    .iter()
                    .map(|(key, value)| (key.clone(), Json::from(value.as_str())))
                    .collect(),
            ),
            config: self.config.clone(),
        }
    }

    /// The name of the configuration of the worker.
    pub fn config_name(&self) -> &str {
        self.environment
            .get("III_CONFIG_NAME")
            .map_or(self.name.as_str(), String::as_str)
    }
}

fn describe(
    name: &str,
    container: &Container,
    base: &Path,
    is_target: bool,
) -> Result<Member, FxError> {
    let mut environment = IndexMap::new();
    environment.insert(
        "III_CONFIG_NAME".to_string(),
        container
            .config_name
            .clone()
            .unwrap_or_else(|| name.to_string()),
    );
    environment.extend(container.environment.clone());
    let config = container
        .config_override
        .as_ref()
        .map(yaml_to_json)
        .filter(Json::truthy)
        .unwrap_or_else(|| Json::Object(Obj::new()));
    let mut member = Member {
        name: name.to_string(),
        folder: None,
        environment,
        config,
        needs: container.start_after.clone(),
        run: Run::Package {
            reference: String::new(),
            version: String::new(),
        },
        no_start: None,
        interface: None,
    };
    let line = container.scripts.run.as_deref();
    match &container.worker {
        WorkerSource::Package { reference } => {
            member.run = Run::Package {
                reference: reference.clone(),
                version: container.version.clone().unwrap_or_else(|| "*".into()),
            };
            member.no_start = match line.filter(|line| sandbox::calls_sandbox_start(line)) {
                Some(line) => match guest_run(name, Some(line), false) {
                    Ok(None) => None,
                    // `sandbox::start` refuses it too.
                    Ok(Some(_)) => Some(format!(
                        "the `scripts.run` of `{name}` in the compose file has a `command`, which \
                         only a `path://` worker takes."
                    )),
                    Err(why) => Some(why),
                },
                None => None,
            };
        }
        WorkerSource::Path { dir, .. } => {
            let folder = gate::worker_folder(base, dir).map_err(|why| {
                let dir = dir.display();
                bad(format!(
                    "the check does not use the folder of `{name}`, {dir}: {why}."
                ))
            })?;
            let manifest = read_manifest(&folder)?.unwrap_or_default();
            member.needs.extend(manifest.dependencies.iter().cloned());
            let interface = folder.join(INTERFACE_FILE);
            member.interface = (!is_target && interface.is_file()).then_some(interface);
            let start;
            (start, member.no_start) = start_of(name, &manifest, line);
            member.run = run_of(name, &folder, &manifest, start.as_deref())?;
            member.folder = Some(folder);
        }
    }
    Ok(member)
}

/// The target with no compose entry: it runs alone.
fn alone(name: &str, folder: &Path, manifest: &WorkerManifest) -> Result<Member, FxError> {
    let mut environment = IndexMap::new();
    environment.insert("III_CONFIG_NAME".to_string(), name.to_string());
    let (start, no_start) = start_of(name, manifest, None);
    Ok(Member {
        name: name.to_string(),
        folder: Some(folder.to_path_buf()),
        environment,
        config: Json::Object(Obj::new()),
        needs: Vec::new(),
        run: run_of(name, folder, manifest, start.as_deref())?,
        no_start,
        interface: None,
    })
}

/// The start command that the compose `scripts.run`, `line`, gives a `path://` worker, or `None`
/// for its own; and why the check cannot start it, with a command that the check never runs.
fn start_of(
    name: &str,
    manifest: &WorkerManifest,
    line: Option<&str>,
) -> (Option<String>, Option<String>) {
    let own = manifest.start.is_some() || manifest.deploy.as_deref() == Some("binary");
    match guest_run(name, line, true) {
        Ok(None) if !own => (Some(String::new()), Some(no_command(name))),
        Ok(start) => (start, None),
        Err(why) => (Some(String::new()), Some(why)),
    }
}

fn no_command(name: &str) -> String {
    format!("`{name}` has no start command.")
}

/// The command that the compose `scripts.run` gives the guest. The check starts the VM, so of a
/// line that boots one (`iii call sandbox::start`) it runs what that VM runs: its `command`, or
/// `None` for the start of the worker. A form of that line that it cannot read is an error: the
/// guest has no `iii`. Any other line is the command. `takes_command`: not a `package://` worker.
fn guest_run(name: &str, run: Option<&str>, takes_command: bool) -> Result<Option<String>, String> {
    let or_command = if takes_command {
        ", with or without `'command=<command>'`"
    } else {
        ""
    };
    match run {
        Some(line) if sandbox::calls_sandbox_start(line) => sandbox::guest_command(name, line)
            .map_err(|why| {
                format!(
                    "the check cannot read the `scripts.run` of `{name}` in the compose file: {why}. \
                     It reads `{}`{or_command}.",
                    sandbox::start_line(name, None)
                )
            }),
        line => Ok(line.map(str::to_string)),
    }
}

/// How a `path://` worker runs. `run`: the command of the compose file ([`guest_run`]).
fn run_of(
    name: &str,
    folder: &Path,
    manifest: &WorkerManifest,
    run: Option<&str>,
) -> Result<Run, FxError> {
    if manifest.deploy.as_deref() == Some("binary") {
        let Some(bin) = manifest.bin.clone() else {
            return Err(bad(format!(
                "`{name}` is a binary worker (`deploy: binary`), and its manifest has no `bin`."
            )));
        };
        let file_name = Path::new(&bin)
            .file_name()
            .map_or_else(|| bin.clone(), |n| n.to_string_lossy().into_owned());
        let start = run.map_or_else(|| format!("./{file_name}"), str::to_string);
        let language = manifest.language.clone().unwrap_or_default();
        let source = match language.as_str() {
            "rust" => "Cargo.toml",
            "go" => "go.mod",
            _ => "",
        };
        if !source.is_empty() && folder.join(source).exists() {
            return Ok(Run::Build {
                language,
                bin,
                start,
            });
        }
        let path =
            super::build::prebuilt(folder, &bin).map_err(|m| bad(format!("`{name}`: {m}")))?;
        if !path.is_file() {
            return Err(bad(format!(
                "`{name}` is a binary worker, and {} is not there.",
                path.display()
            )));
        }
        return Ok(Run::Binary { path, start });
    }
    let language = manifest.language.clone().unwrap_or_else(|| {
        if folder.join("package.json").exists() {
            "javascript".into()
        } else {
            "python".into()
        }
    });
    if image_of(&language).is_none() {
        let names: Vec<&str> = IMAGES.iter().map(|(name, _)| *name).collect();
        return Err(bad(format!(
            "`{name}` is source in `{language}`. The check has an image for: {}.",
            names.join(", ")
        )));
    }
    let install = manifest.install.clone().unwrap_or_else(|| {
        INSTALLS
            .iter()
            .find(|(file, _)| folder.join(file).exists())
            .map_or_else(String::new, |(_, command)| command.to_string())
    });
    let Some(start) = run.map(str::to_string).or_else(|| manifest.start.clone()) else {
        return Err(bad(no_command(name)));
    };
    Ok(Run::Source {
        language,
        install,
        start,
    })
}

/// The workers that a container needs: its `start_after`, and the
/// `dependencies` of its manifest. It builds nothing, and reads no other key.
fn needs_of(container: &Container) -> Result<Vec<String>, FxError> {
    let mut needs = container.start_after.clone();
    if let WorkerSource::Path { dir, .. } = &container.worker {
        needs.extend(read_dependencies(dir)?);
    }
    Ok(needs)
}

/// The container that Compose takes as the sandbox adapter of the project
/// ([`sandbox::adapter_key`]). It reads a manifest as [`needs_of`] does, so one that
/// it cannot read stops [`load_project`] there. It takes the name also from a
/// manifest that [`read_manifest`] refuses: Compose can take it, and a second
/// container with that name is then a worker of the run.
fn adapter_of(compose: &ComposeFile) -> Option<String> {
    let name = |dir: &Path| {
        let manifest = manifest_yaml(&dir.join(MANIFEST_FILE)).ok()??;
        manifest.get("name")?.as_str().map(str::to_string)
    };
    let adapter = sandbox::adapter_name(compose);
    let key = sandbox::adapter_key_by(compose, adapter, |dir| Ok(name(dir)));
    key.ok().flatten()
}

/// The target, the workers it needs, and the workers that need it, in the
/// order of the start. A worker that needs the target starts after it: it can
/// observe a function of it. The sandbox adapter of the project ([`adapter_of`])
/// is not in the run, but as the target: the check has its own.
pub fn load_project(compose: &ComposeFile, target: &str) -> Result<Vec<Member>, FxError> {
    let containers = &compose.containers;
    let mut workers: IndexMap<String, Option<Member>> = IndexMap::new();

    fn visit(
        name: &str,
        target: &str,
        compose: &ComposeFile,
        workers: &mut IndexMap<String, Option<Member>>,
    ) -> Result<(), FxError> {
        let Some(container) = compose.containers.get(name) else {
            return Ok(());
        };
        if workers.contains_key(name) {
            return Ok(());
        }
        // Two workers can need each other: one calls, the other observes.
        workers.insert(name.to_string(), None);
        let member = describe(name, container, &compose.base_dir, name == target)?;
        for need in &member.needs {
            visit(need, target, compose, workers)?;
        }
        workers.insert(name.to_string(), Some(member));
        Ok(())
    }

    if !containers.contains_key(target) {
        return Err(bad(format!(
            "the compose file has no container `{target}`."
        )));
    }
    if let Some(adapter) = adapter_of(compose).filter(|adapter| adapter != target) {
        workers.insert(adapter, None);
    }
    visit(target, target, compose, &mut workers)?;
    for (name, container) in containers {
        if needs_of(container)?.iter().any(|need| need == target) {
            visit(name, target, compose, &mut workers)?;
        }
    }

    // The order of the start is the order of `start_after`.
    fn place(
        name: &str,
        compose: &ComposeFile,
        workers: &IndexMap<String, Option<Member>>,
        placing: &mut HashSet<String>,
        ordered: &mut Vec<String>,
    ) {
        if ordered.iter().any(|placed| placed == name)
            || !workers.contains_key(name)
            || !placing.insert(name.to_string())
        {
            return;
        }
        if let Some(container) = compose.containers.get(name) {
            for before in &container.start_after {
                place(before, compose, workers, placing, ordered);
            }
        }
        ordered.push(name.to_string());
    }

    let mut ordered = Vec::new();
    let mut placing = HashSet::new();
    for name in workers.keys() {
        place(name, compose, &workers, &mut placing, &mut ordered);
    }
    Ok(ordered
        .iter()
        .filter_map(|name| workers.get_mut(name).and_then(Option::take))
        .collect())
}

// ---------------------------------------------------------------------------
// cases.json
// ---------------------------------------------------------------------------

/// The `cases.json` of the target.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cases {
    /// What the file gives to the target: `{"env", "config"}`.
    pub test: Given,
    /// In the order of the file. A case with no `payload` is called with `{}`.
    pub cases: Vec<Case>,
    /// The destination of each http and tcp mock: one listener each.
    pub destinations: Vec<(Destination, Kind)>,
    /// The test databases, up from the start of the workers to the last case.
    pub fixtures: Vec<Fixture>,
}

/// The `cases.json` in the worker folder.
pub fn read_cases(folder: &Path, name: &str) -> Result<Cases, FxError> {
    let path = folder.join(CASES_FILE);
    let text = match read_text(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(bad(format!(
                "`{name}` has no {CASES_FILE} in its folder {}.",
                folder.display()
            )));
        }
        Err(error) => return Err(bad(format!("cannot read {}: {error}", path.display()))),
    };
    let file: Json = serde_json::from_str(&text)
        .map_err(|error| bad(format!("the {CASES_FILE} of `{name}` is not JSON: {error}")))?;
    let mut cases = cases_of(&file, name)?;
    postgres::read_setups(folder, &mut cases.fixtures)?;
    Ok(cases)
}

/// The cases of a `cases.json`: `{"env": {...}, "config": {...}, "fixtures": [...],
/// "cases": [case]}`, a case `{"function", "name", "payload", "mocks"}`. The `setup`
/// files of the fixtures are not read yet.
pub fn cases_of(file: &Json, name: &str) -> Result<Cases, FxError> {
    let shape = || {
        bad(format!(
            "the {CASES_FILE} of `{name}` must be {{\"env\": {{...}}, \"config\": {{...}}, \"cases\": [...]}}."
        ))
    };
    let map = file.as_obj().ok_or_else(shape)?;
    let list = map
        .get("cases")
        .and_then(Json::as_array)
        .ok_or_else(shape)?;
    let mut cases = Vec::with_capacity(list.len());
    for (number, case) in (1..).zip(list) {
        let Some(case) = case.as_obj() else {
            return Err(bad(format!("case {number} of `{name}` must be an object.")));
        };
        let Some(function) = case.get("function") else {
            return Err(bad(format!("case {number} of `{name}` has no `function`.")));
        };
        let Some(function) = function.as_str() else {
            return Err(bad(format!(
                "the `function` of case {number} of `{name}` must be a text."
            )));
        };
        let case_name = match case.get("name") {
            None => format!("case {number}"),
            Some(Json::String(text)) => text.clone(),
            Some(_) => {
                return Err(bad(format!(
                    "the `name` of case {number} of `{name}` must be a text."
                )));
            }
        };
        if case.contains_key("vm_command") {
            return Err(bad(format!(
                "case `{case_name}` of `{name}` runs a command in the VM (`vm_command`). \
                 fx::check does not run such cases yet."
            )));
        }
        let mocks = match case.get("mocks") {
            None => &[][..],
            Some(Json::Array(mocks)) => mocks.as_slice(),
            Some(_) => return Err(bad(format!("case `{case_name}`: `mocks` must be a list."))),
        };
        for mock in mocks {
            check_mock(&case_name, mock)?;
        }
        cases.push(Case {
            function: function.to_string(),
            name: case_name,
            payload: case.get("payload").cloned(),
            mocks: mocks.iter().filter_map(Json::as_obj).cloned().collect(),
            vm_command: None,
        });
    }
    let config = match map.get("config") {
        Some(config @ Json::Object(_)) => config.clone(),
        Some(config) if config.truthy() => {
            return Err(bad(format!(
                "the `config` of the {CASES_FILE} of `{name}` must be an object."
            )));
        }
        _ => Json::Object(Obj::new()),
    };
    let env = match map.get("env") {
        Some(Json::Object(env)) => env
            .iter()
            .map(|(key, value)| (key.clone(), Json::String(py_str(value))))
            .collect(),
        Some(env) if env.truthy() => {
            return Err(bad(format!(
                "the `env` of the {CASES_FILE} of `{name}` must be an object."
            )));
        }
        _ => Obj::new(),
    };
    let destinations = destinations(&cases)?;
    let fixtures = postgres::fixtures(map.get("fixtures"), &destinations)?;
    Ok(Cases {
        test: Given {
            env: Json::Object(env),
            config,
        },
        cases,
        destinations,
        fixtures,
    })
}

// ---------------------------------------------------------------------------
// The target
// ---------------------------------------------------------------------------

/// The worker of the check, with the workers that run with it.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub name: String,
    pub folder: PathBuf,
    /// The compose file whose entry runs the folder. None: the worker runs alone.
    pub compose: Option<PathBuf>,
    /// The workers of the run, in the order of the start.
    pub members: Vec<Member>,
    /// The place of the target in `members`.
    at: usize,
    pub cases: Cases,
    /// Each other `path://` container of the compose file, and its folder: its
    /// `interface.json` says what its functions do, in the run or not.
    pub containers: Vec<(String, PathBuf)>,
    /// The library `worker-clients` beside the compose file, when the target
    /// has a compose entry and the folder is there.
    pub library: Option<Library>,
}

/// Reads the target of a request. `path` is relative to `base` (see
/// [`base_dir`]); `compose` is the compose file that can run the folder.
pub fn read_target(
    path: &str,
    base: &Path,
    compose: Option<&ComposeFile>,
) -> Result<Target, FxError> {
    let folder = worker_folder(path, base)?;
    let manifest = read_manifest(&folder)?.unwrap_or_default();
    let entry = match compose {
        Some(file) => entry_of(file, &folder)?.map(|key| (file, key)),
        None => None,
    };
    let (name, members, compose) = match entry {
        Some((file, key)) => (
            key.to_string(),
            load_project(file, key)?,
            Some(file.path.clone()),
        ),
        None => {
            let name = manifest.name.clone().unwrap_or_else(|| {
                folder
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            });
            let member = alone(&name, &folder, &manifest)?;
            (name, vec![member], None)
        }
    };
    let at = members
        .iter()
        .position(|member| member.name == name)
        .ok_or_else(|| bad(format!("`{name}` is not in its own run.")))?;
    let cases = read_cases(&folder, &name)?;
    let (containers, library) = match (&compose, entry) {
        (Some(_), Some((file, _))) => (path_containers(file, &folder), clients::library_of(file)),
        _ => (Vec::new(), None),
    };
    Ok(Target {
        name,
        folder,
        compose,
        members,
        at,
        cases,
        containers,
        library,
    })
}

/// The `path://` containers of the compose file, but the one of `target`.
fn path_containers(compose: &ComposeFile, target: &Path) -> Vec<(String, PathBuf)> {
    compose
        .containers
        .iter()
        .filter_map(|(name, container)| match &container.worker {
            WorkerSource::Path { dir, .. } => {
                let folder = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
                (folder != target).then(|| (name.clone(), folder))
            }
            WorkerSource::Package { .. } => None,
        })
        .collect()
}

impl Target {
    pub fn target(&self) -> &Member {
        &self.members[self.at]
    }

    /// The coverage tool of the target.
    pub fn tool(&self) -> Option<Tool> {
        match &self.target().run {
            Run::Source { language, .. } | Run::Build { language, .. } => {
                Tool::for_language(language)
            }
            _ => None,
        }
    }

    /// An error when the check cannot start a worker of the run.
    pub fn can_start(&self) -> Result<(), FxError> {
        let why = self
            .members
            .iter()
            .find_map(|member| member.no_start.clone());
        why.map_or(Ok(()), |why| Err(bad(why)))
    }

    /// The warning for a worker of the run that has the adapter of the project in the
    /// `dependencies` of its manifest. Compose writes it only in `start_after`.
    pub fn adapter_warning(&self, compose: Option<&ComposeFile>) -> Option<String> {
        let compose = compose?;
        let adapter = adapter_of(compose).filter(|adapter| *adapter != self.name)?;
        let asks = |member: &&Member| {
            let after = compose.containers.get(&member.name);
            let after = after.map_or(0, |container| container.start_after.len());
            member.needs.iter().skip(after).any(|need| *need == adapter)
        };
        let member = &self.members.iter().find(asks)?.name;
        Some(format!(
            "`{member}` has `{adapter}` in the `dependencies` of its manifest. `{adapter}` is the \
             sandbox adapter of the project, and the check does not start it: it has its own. A \
             call of a function of `{adapter}` fails. If it is not the adapter, change the `name` in \
             its manifest, or `engine.sandbox.adapter` in the compose file."
        ))
    }

    /// The `package://` workers of the run: each needs the Linux build of its
    /// package (see [`fetch_package`]).
    pub fn packages(&self) -> impl Iterator<Item = &Member> {
        self.members
            .iter()
            .filter(|member| matches!(member.run, Run::Package { .. }))
    }

    /// The workers that the target needs, once each, in its order.
    pub fn needed(&self) -> Vec<&Member> {
        let mut seen = HashSet::new();
        self.target()
            .needs
            .iter()
            .filter(|need| seen.insert(need.as_str()))
            .filter_map(|need| self.members.iter().find(|member| &member.name == need))
            .collect()
    }

    /// Reads the library again just before the interfaces of the run: the
    /// fetch of the packages takes time, and the bindings and the stale
    /// warnings must read the same files as the plan. A target with no
    /// compose entry has no library.
    pub fn read_library(&mut self, compose: Option<&ComposeFile>) {
        if self.compose.is_some()
            && let Some(compose) = compose
        {
            self.library = clients::library_of(compose);
        }
    }

    /// The `interface.json` of each worker that the target needs, by name. A
    /// `path://` worker has it in its folder; a package beside its binary,
    /// whose folder `packages` gives by name. A worker with none is skipped.
    pub fn interfaces(
        &self,
        packages: &HashMap<String, PathBuf>,
    ) -> Result<IndexMap<String, Obj>, FxError> {
        let mut out = IndexMap::new();
        for member in self.needed() {
            let file = match &member.folder {
                Some(folder) => folder.join(INTERFACE_FILE),
                None => match packages.get(&member.name) {
                    Some(folder) => folder.join(INTERFACE_FILE),
                    None => continue,
                },
            };
            let text = match read_text(&file) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(bad(format!("cannot read {}: {error}", file.display())));
                }
            };
            let interface = serde_json::from_str::<Json>(&text)
                .ok()
                .and_then(|value| value.as_obj().cloned())
                .ok_or_else(|| bad(format!("{} is not a JSON object.", file.display())))?;
            if let Some(reason) = repeated_id(&interface) {
                return Err(bad(format!("{}: {reason}.", file.display())));
            }
            out.insert(member.name.clone(), interface);
        }
        Ok(out)
    }

    /// The `interface.json` of each other worker of the compose file, by name:
    /// what the functions of the target call do. A `path://` worker has it in
    /// its folder; a package of the run beside its binary (`packages`). A file
    /// that does not read is a warning, and is not used.
    pub fn files(
        &self,
        packages: &HashMap<String, PathBuf>,
    ) -> (IndexMap<String, Obj>, Vec<String>) {
        let mut out = IndexMap::new();
        let mut warnings = Vec::new();
        let packaged = self.packages().filter_map(|member| {
            packages
                .get(&member.name)
                .map(|folder| (member.name.clone(), folder.clone()))
        });
        for (name, folder) in self.containers.iter().cloned().chain(packaged) {
            let file = folder.join(INTERFACE_FILE);
            let text = match read_text(&file) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    warnings.push(format!("cannot read {}: {error}", file.display()));
                    continue;
                }
            };
            match serde_json::from_str::<Json>(&text) {
                Ok(Json::Object(interface)) => match repeated_id(&interface) {
                    Some(reason) => warnings.push(format!(
                        "{}: {reason}: the check reads nothing of it.",
                        file.display()
                    )),
                    None => {
                        out.insert(name, interface);
                    }
                },
                _ => warnings.push(format!(
                    "{} is not a JSON object: the check reads nothing of it.",
                    file.display()
                )),
            }
        }
        (out, warnings)
    }

    /// The language of the names of the bindings of the target, or None.
    fn bindings_language(&self) -> Option<&'static str> {
        let language = self.target().run.language()?;
        BINDINGS
            .iter()
            .find(|(name, _)| *name == language)
            .map(|(_, names)| *names)
    }

    /// The bindings of the target: a call such as `notes.save(...)` is a call
    /// to `notes::save`. The function ids are the public functions of
    /// `interfaces` and of each worker of the library. A name of two ids is
    /// left out: the scan cannot tell which one it calls. Empty for a
    /// language with no bindings.
    ///
    /// ```text
    /// all          names: binding_names(id)                 state.set, state::set
    /// Python       names: the last name + `_async`          state.set_async   (library)
    /// Go           packages: {worker: {the names after the first, joined: id}}
    ///              state::set of `state` is state.Set; http::webhook-listener::status
    ///              of `iii-http` is iiihttp.WebhookListenerStatus             (library)
    /// ```
    pub fn bindings(&self, interfaces: &IndexMap<String, Obj>) -> Bindings {
        let Some(language) = self.bindings_language() else {
            return Bindings::default();
        };
        let library = self
            .library
            .iter()
            .flat_map(|library| &library.workers)
            .map(|worker| (worker.name.as_str(), &worker.value, true));
        let all = interfaces
            .iter()
            .map(|(name, interface)| (name.as_str(), interface, false))
            .chain(library);
        let mut names = Unique::default();
        let mut packages: HashMap<&str, Unique<String>> = HashMap::new();
        for (worker, interface, in_library) in all {
            for entry in public_functions(interface) {
                let id = id_of(entry);
                let mut parts = binding_names(id, language);
                // Python reads a name in NFKC: `ﬁnd_key` and `find_key` are one name.
                if language == "python" {
                    parts = parts
                        .iter()
                        .map(|part| iii_fx_scan::python_name(part))
                        .collect();
                }
                names.add(parts.clone(), id);
                if !in_library {
                    continue;
                }
                if language == "python"
                    && let Some((last, first)) = parts.split_last()
                {
                    let mut call = first.to_vec();
                    call.push(format!("{last}{PYTHON_ASYNC}"));
                    names.add(call, id);
                }
                if language == "go" {
                    let name = match parts.split_first() {
                        Some((only, [])) => only.clone(),
                        Some((_, rest)) => rest.concat(),
                        None => continue,
                    };
                    packages.entry(worker).or_default().add(name, id);
                }
            }
        }
        Bindings {
            names: names.known(),
            packages: packages
                .into_iter()
                .map(|(worker, calls)| (worker.to_string(), calls.known()))
                .collect(),
        }
    }

    /// The scan of each `path://` worker of the run, in the order of the start.
    /// The target is scanned with its bindings and gets the place of its test.
    /// The `name` of each manifest gives the ids that its `fn` definitions infer.
    pub fn reads(&self, interfaces: &IndexMap<String, Obj>) -> Result<Vec<Read>, FxError> {
        let bindings = self.bindings(interfaces);
        let mut out = Vec::new();
        for (index, member) in self.members.iter().enumerate() {
            let Some(folder) = &member.folder else {
                continue;
            };
            let is_target = index == self.at;
            let worker = read_manifest(folder)?.and_then(|manifest| manifest.name);
            let mut scan = iii_fx_scan::scan_with_modules(
                folder,
                is_target.then_some(&bindings),
                worker.as_deref(),
                &admitted(folder),
            )
            .map_err(|error| {
                let error = unquoted(&format!("{error:#}"));
                bad(format!("the scan of `{}`: {error}", member.name))
            })?;
            for unread in &mut scan.unread {
                unread.why = unquoted(&unread.why);
            }
            out.push(Read {
                name: member.name.clone(),
                no_code: super::run::no_code_lines(folder, &scan.functions),
                scan,
                compose: member.compose(),
                test: if is_target {
                    self.cases.test.clone()
                } else {
                    Given::default()
                },
            });
        }
        Ok(out)
    }

    /// The plan of the check, with the source of the target, and a warning
    /// for each file of the library that is older than the interface of a
    /// worker that the target calls through it.
    pub fn plan(
        &self,
        reads: &[Read],
        interfaces: &IndexMap<String, Obj>,
    ) -> Result<Plan, FxError> {
        let mut plan = Plan::new(
            &self.name,
            self.tool(),
            self.cases.cases.clone(),
            reads,
            interfaces,
        );
        let (source, warnings) = super::source::source_of(&self.folder)?;
        // The grades are of the text that `setup` runs: it was read before.
        for (name, hash) in super::source::setups_of(&self.cases.fixtures) {
            if source.get(&name).and_then(Json::as_str) != Some(&hash) {
                return Err(bad(format!(
                    "the setup file {name} changed while the check read the worker. Run the check again."
                )));
            }
        }
        plan.source = Some(source);
        let generated = |folder: &Path| {
            iii_fx_scan::generated_files(folder)
                .map_err(|error| bad(unquoted(&format!("{error:#}"))))
        };
        plan.generated = generated(&self.folder)?;
        if let Some(library) = &self.library
            && let Ok(place) = library.base.strip_prefix(&self.folder)
        {
            // The VM has it as a folder, also when it is a link here.
            let files = generated(&library.folder)?;
            let place = place.join(crate::vm_call::WORKER_CLIENTS_DIR);
            let place = super::builder::slash_path(&place);
            let names = files.iter().map(|file| format!("{place}/{file}"));
            plan.generated.extend(names);
        }
        plan.warnings = warnings;
        plan.warnings.extend(self.stale_library(reads));
        plan.warnings.extend(plan.left_out.iter().map(|file| {
            let language = match file.ends_with(".py") {
                true => "Python",
                false => "JavaScript and TypeScript",
            };
            format!(
                "{file}: the scan does not read this file, because it needs too much work. The \
                 {language} functions of the worker are `unknown`, and its start has an \
                 `unknown` item. Use a smaller file. If no code of the worker loads it, put it in a folder that the scan does \
                 not read, as `dist/`."
            )
        }));
        let manifest = read_manifest(&self.folder)?.unwrap_or_default();
        plan.build = Some(manifest.build.written);
        plan.databases = !self.cases.fixtures.is_empty();
        Ok(plan)
    }

    /// The warnings of [`clients::stale`]: the workers whose functions the
    /// scan of the target found called through a binding.
    fn stale_library(&self, reads: &[Read]) -> Vec<String> {
        let Some(library) = &self.library else {
            return Vec::new();
        };
        let Some(target) = self.target().run.language().and_then(clients::target_of) else {
            return Vec::new();
        };
        let Some(read) = reads.iter().find(|read| read.name == self.name) else {
            return Vec::new();
        };
        let ids: HashSet<&str> = read
            .scan
            .calls
            .iter()
            .filter(|call| call.how == "binding")
            .filter_map(|call| call.target.as_deref())
            .collect();
        let called = library
            .workers
            .iter()
            .filter(|worker| {
                public_functions(&worker.value)
                    .iter()
                    .any(|entry| ids.contains(id_of(entry)))
            })
            .map(|worker| worker.name.as_str())
            .collect();
        clients::stale(library, target, &called)
    }
}

/// The Linux build of a package worker, for its VM: the path of its binary.
/// It is in compose's package cache, or the registry gives it.
pub async fn fetch_package(member: &Member, cache: &Path) -> Result<PathBuf, FxError> {
    let Run::Package { reference, version } = &member.run else {
        return Err(bad(format!("`{}` is not a package worker.", member.name)));
    };
    let installed =
        crate::registry::install_on(&member.name, reference, version, Platform::Vm, cache)
            .await
            .map_err(|error| FxError::BuildFailed {
                message: format!("the Linux build of `{}`: {error}", member.name),
                log: None,
                tail: String::new(),
            })?;
    match installed.payload {
        Payload::Binary(binary) => Ok(binary),
        Payload::Bundle(_) => Err(bad(format!(
            "`{}` is a bundle package. fx::check runs binary packages only.",
            member.name
        ))),
    }
}

// ---------------------------------------------------------------------------
// The names of the bindings
// ---------------------------------------------------------------------------

/// Names with one id each: a name of two ids has none.
struct Unique<K>(BTreeMap<K, Option<String>>);

impl<K> Default for Unique<K> {
    fn default() -> Self {
        Unique(BTreeMap::new())
    }
}

impl<K: Ord> Unique<K> {
    fn add(&mut self, name: K, id: &str) {
        let known = self.0.entry(name).or_insert_with(|| Some(id.to_string()));
        if known.as_deref() != Some(id) {
            *known = None;
        }
    }

    fn known(self) -> BTreeMap<K, String> {
        self.0
            .into_iter()
            .filter_map(|(name, id)| Some((name, id?)))
            .collect()
    }
}

static NOT_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\W+").expect("a valid regex"));
static CAMEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_]+(\w)").expect("a valid regex"));
static PARTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\W+|_").expect("a valid regex"));

/// The names of a binding in a language: `notes::save-all` is
/// `notes.saveAll` in TypeScript.
pub fn binding_names(function_id: &str, language: &str) -> Vec<String> {
    function_id
        .split("::")
        .map(|part| match language {
            "typescript" => CAMEL
                .replace_all(part, |caps: &regex::Captures| caps[1].to_uppercase())
                .into_owned(),
            "rust" => snake(part, &RUST_KEYWORDS),
            "python" => snake(part, &PYTHON_KEYWORDS),
            _ => pascal(part),
        })
        .collect()
}

/// A name of JSON as a Rust or a Python name: `claim-namespace` is
/// `claim_namespace`, and `type` is `type_`.
fn snake(text: &str, keywords: &[&str]) -> String {
    let name = NOT_WORD.replace_all(text, "_");
    let mut name = name.trim_matches('_').to_lowercase();
    if name.is_empty() {
        name = "value".into();
    }
    if name.chars().next().is_some_and(char::is_numeric) {
        name.insert(0, '_');
    }
    if keywords.contains(&name.as_str()) {
        name.push('_');
    }
    name
}

pub(crate) fn pascal(text: &str) -> String {
    PARTS
        .split(text)
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree {
        root: tempfile::TempDir,
    }

    impl Tree {
        fn new() -> Self {
            Tree {
                root: tempfile::tempdir().expect("a temp folder"),
            }
        }

        fn path(&self, relative: &str) -> PathBuf {
            fs::canonicalize(self.root.path())
                .expect("canonical")
                .join(relative)
        }

        fn write(&self, relative: &str, text: &str) -> &Self {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
            self
        }

        fn compose(&self, text: &str) -> ComposeFile {
            self.write("worker-compose.yaml", text);
            load_compose(&self.path("worker-compose.yaml")).expect("a compose file")
        }
    }

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn refused<T: std::fmt::Debug>(result: Result<T, FxError>) -> String {
        match result {
            Err(FxError::BadRequest(message)) => message,
            other => panic!("expected FX_BAD_REQUEST, got {other:?}"),
        }
    }

    const NODE: &str = "language: typescript\nscripts:\n  start: node worker.ts\n";
    const CASES: &str = r#"{"cases": [{"function": "w::f", "payload": {}}]}"#;

    // ---- the folder

    #[cfg(unix)]
    /// A parser quotes the text of its error: a file out of the project is not read.
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_is_not_read() {
        for name in [MANIFEST_FILE, CASES_FILE, INTERFACE_FILE] {
            let tree = Tree::new();
            tree.write(".git/HEAD", "")
                .write("w/iii.worker.yaml", "name: w\nlanguage: python\n")
                .write("w/cases.json", "{\"cases\": []}")
                .write("shared/iii.worker.yaml", "name: shared\n")
                .write("shared/cases.json", "{\"cases\": []}")
                .write("shared/interface.json", "{}")
                .write("env", "- TOP-SECRET: [");
            fs::rename(tree.path("env"), tree.path(".env")).expect("rename");
            let folder = tree.path("w");
            let read = |target: &str| {
                let _ = fs::remove_file(folder.join(name));
                std::os::unix::fs::symlink(target, folder.join(name)).expect("link");
                match name {
                    MANIFEST_FILE => read_manifest(&folder).map(drop),
                    CASES_FILE => read_cases(&folder, "w").map(drop),
                    _ => read_text(&folder.join(name)).map(drop).map_err(bad_io),
                }
            };
            read(&format!("../shared/{name}")).expect("a file of the project");
            let error = refused(read("../.env"));
            assert!(error.contains("not of the project"), "{error}");
            assert!(!error.contains("TOP-SECRET"), "{error}");
        }
    }

    #[cfg(unix)]
    fn bad_io(error: std::io::Error) -> FxError {
        bad(error.to_string())
    }

    #[test]
    fn a_relative_path_is_under_the_base() {
        assert_eq!(
            resolve_path("./state", Path::new("/p/."))
                .display()
                .to_string()
                .replace('\\', "/"),
            "/p/state"
        );
        assert_eq!(
            resolve_path("/w/state", Path::new("/p")),
            PathBuf::from("/w/state")
        );
        // The folder of the daemon's compose file, else its working folder.
        assert_eq!(
            base_dir(Some(Path::new("/p/worker-compose.yaml")), Path::new("/cwd")),
            PathBuf::from("/p")
        );
        assert_eq!(base_dir(None, Path::new("/cwd")), PathBuf::from("/cwd"));
        assert_eq!(
            base_dir(Some(Path::new("worker-compose.yaml")), Path::new("/cwd")),
            PathBuf::from("/cwd")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_must_hold_a_manifest() {
        let tree = Tree::new();
        tree.write("w/iii.worker.yaml", NODE).write("x/file", "");
        let base = tree.path("");
        assert_eq!(worker_folder("w", &base).expect("a folder"), tree.path("w"));
        assert_eq!(
            worker_folder("./x/../w/", &base).expect("a folder"),
            tree.path("w")
        );
        assert_eq!(
            refused(worker_folder(" ", &base)),
            "`path` is empty. It names the folder of the worker."
        );
        assert!(refused(worker_folder("nope", &base)).ends_with("/nope is not a folder."));
        assert_eq!(
            refused(worker_folder("./nothing", &tree.path("w/."))),
            format!("{}/nothing is not a folder.", tree.path("w").display())
        );
        assert!(refused(worker_folder("x/file", &base)).ends_with("/x/file is not a folder."));
        assert_eq!(
            refused(worker_folder("x", &base)),
            format!("{} has no iii.worker.yaml.", tree.path("x").display())
        );
    }

    #[test]
    fn the_manifest_gives_what_the_check_reads() {
        let tree = Tree::new();
        tree.write(
            "w/iii.worker.yaml",
            "iii: v1\nname: state\nlanguage: rust\ndeploy: binary\nbin: state\nconfig:\n  a: 1\n\
             scripts:\n  install: make\n  start: ./state\ndependencies:\n  configuration: latest\n  http: '1'\n",
        );
        assert_eq!(
            read_manifest(&tree.path("w")).expect("read"),
            Some(WorkerManifest {
                name: Some("state".into()),
                language: Some("rust".into()),
                deploy: Some("binary".into()),
                bin: Some("state".into()),
                install: Some("make".into()),
                start: Some("./state".into()),
                dependencies: vec!["configuration".into(), "http".into()],
                build: Build::default(),
                stale: Stale::Refuse,
            })
        );
        tree.write("l/iii.worker.yaml", "dependencies: [a, b]\n");
        assert_eq!(
            read_manifest(&tree.path("l"))
                .expect("read")
                .map(|m| m.dependencies),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(read_manifest(&tree.path("none")).expect("no file"), None);
        tree.write("bad/iii.worker.yaml", "bin: [1]\n");
        assert!(refused(read_manifest(&tree.path("bad"))).starts_with("`bin` in "));
    }

    #[test]
    fn the_fx_group_gives_what_a_stale_file_does() {
        let tree = Tree::new();
        let stale = |text: &str| {
            tree.write("w/iii.worker.yaml", text);
            read_manifest(&tree.path("w")).map(|m| m.expect("a manifest").stale)
        };
        for (text, wanted) in [
            ("name: w\n", Stale::Refuse),
            ("fx:\n", Stale::Refuse),
            ("fx:\n  stale:\n", Stale::Refuse),
            ("fx:\n  stale: refuse\n", Stale::Refuse),
            ("fx:\n  stale: warn\n", Stale::Warn),
            ("fx: {stale: ignore}\n", Stale::Ignore),
        ] {
            assert_eq!(stale(text).expect(text), wanted, "{text}");
        }
        let path = tree.path("w/iii.worker.yaml");
        for (text, message) in [
            (
                "fx:\n  stale: maybe\n",
                format!(
                    "`fx.stale` in {} is `maybe`: it takes `refuse`, `warn` or `ignore`.",
                    path.display()
                ),
            ),
            (
                "fx:\n  stale: Warn\n",
                format!(
                    "`fx.stale` in {} is `Warn`: it takes `refuse`, `warn` or `ignore`.",
                    path.display()
                ),
            ),
            (
                "fx:\n  stale: [warn]\n",
                format!(
                    "`fx.stale` in {} must be one of `refuse`, `warn` or `ignore`.",
                    path.display()
                ),
            ),
            (
                "fx:\n  tiers: [a]\n",
                format!(
                    "`fx.tiers` in {}: fx::check reads `stale` of `fx`.",
                    path.display()
                ),
            ),
            (
                "fx: warn\n",
                format!("`fx` in {} must be a mapping.", path.display()),
            ),
        ] {
            assert_eq!(refused(stale(text)), message, "{text}");
        }
    }

    #[test]
    fn the_build_block_gives_features_and_tags_as_written() {
        let tree = Tree::new();
        let build = |language: &str, block: &str| {
            let folder = format!("{language}-{}", block.len());
            tree.write(
                &format!("{folder}/iii.worker.yaml"),
                &format!("language: {language}\nbuild:\n{block}"),
            );
            read_manifest(&tree.path(&folder)).map(|m| m.unwrap_or_default().build)
        };
        let rust = build("rust", "  features: [embed-init, b]\n").expect("rust");
        assert_eq!(rust.features, ["embed-init", "b"]);
        assert!(rust.tags.is_empty());
        assert_eq!(
            Json::Object(rust.written),
            json(r#"{"features": ["embed-init", "b"]}"#)
        );
        let go = build("go", "  tags: [netgo]\n  features: null\n").expect("go");
        assert_eq!(go.tags, ["netgo"]);
        // As written: the null too.
        assert_eq!(
            Json::Object(go.written),
            json(r#"{"tags": ["netgo"], "features": null}"#)
        );
        // No block: `{}`.
        tree.write("none/iii.worker.yaml", "language: rust\n");
        assert_eq!(
            read_manifest(&tree.path("none"))
                .expect("read")
                .expect("a manifest")
                .build,
            Build::default()
        );

        let message = |language: &str, block: &str| refused(build(language, block));
        assert!(
            message("rust", "  prebuild: [scripts/build-init.sh]\n")
                .starts_with("`build.prebuild` in "),
        );
        assert!(
            message("rust", "  prebuild: [scripts/build-init.sh]\n")
                .ends_with("fx::check does not run a prebuild step yet.")
        );
        assert!(
            message("go", "  features: [a]\n").ends_with("is for a worker with `language: rust`.")
        );
        assert!(message("rust", "  tags: [a]\n").ends_with("is for a worker with `language: go`."));
        assert!(message("rust", "  features: a\n").ends_with("must be a list of names."));
        assert!(message("rust", "  features: [\"\"]\n").ends_with("must be a list of names."));
        assert!(
            message("rust", "  env: {A: b}\n")
                .ends_with("fx::check reads `features` (Rust) and `tags` (Go) of `build`.")
        );
        assert!(message("rust", "  - a\n").ends_with("must be a mapping."));
    }

    // ---- how a worker runs

    #[test]
    fn runtime_kind_names_the_language_when_language_is_missing() {
        let tree = Tree::new();
        tree.write("a/iii.worker.yaml", "runtime:\n  kind: typescript\n")
            .write(
                "b/iii.worker.yaml",
                "language: python\nruntime:\n  kind: typescript\n",
            )
            .write("c/iii.worker.yaml", "name: c\n")
            .write(
                "d/iii.worker.yaml",
                "language:\nruntime:\n  kind: typescript\n",
            );
        for (folder, want) in [
            ("a", Some("typescript")),
            ("b", Some("python")),
            ("c", None),
            ("d", Some("typescript")),
        ] {
            let path = tree.path(folder);
            let want = want.map(str::to_string);
            assert_eq!(read_manifest(&path).unwrap().unwrap().language, want);
            assert_eq!(worker_language(&path), want);
        }
    }

    #[test]
    fn a_source_worker_runs_with_the_install_and_start_it_has() {
        let tree = Tree::new();
        tree.write("w/iii.worker.yaml", "scripts:\n  start: node worker.js\n")
            .write("w/package.json", "{}")
            .write("w/worker.js", "");
        let folder = tree.path("w");
        let run = run_of(
            "w",
            &folder,
            &read_manifest(&folder).unwrap().unwrap(),
            None,
        )
        .unwrap();
        // Its files are the build's (`build::source_files`).
        assert_eq!(
            run,
            Run::Source {
                language: "javascript".into(),
                install: "npm install".into(),
                start: "node worker.js".into(),
            }
        );
        assert_eq!(run.image(), "node");
        // The compose `run` wins over the manifest's start.
        let run = run_of(
            "w",
            &folder,
            &read_manifest(&folder).unwrap().unwrap(),
            Some("node other.js"),
        )
        .unwrap();
        assert!(matches!(run, Run::Source { start, .. } if start == "node other.js"));
    }

    #[test]
    fn a_python_worker_and_the_refusals_of_describe() {
        let tree = Tree::new();
        tree.write("py/requirements.txt", "")
            .write("py/worker.py", "");
        let manifest = WorkerManifest {
            start: Some("python worker.py".into()),
            ..WorkerManifest::default()
        };
        let run = run_of("py", &tree.path("py"), &manifest, None).unwrap();
        assert!(
            matches!(&run, Run::Source { language, install, .. }
                if language == "python" && install == "pip install -r requirements.txt"),
            "{run:?}"
        );
        assert_eq!(run.image(), "python");
        assert_eq!(
            refused(run_of(
                "py",
                &tree.path("py"),
                &WorkerManifest::default(),
                None
            )),
            "`py` has no start command."
        );
        let ruby = WorkerManifest {
            language: Some("ruby".into()),
            start: Some("ruby w.rb".into()),
            ..WorkerManifest::default()
        };
        assert_eq!(
            refused(run_of("rb", &tree.path("py"), &ruby, None)),
            "`rb` is source in `ruby`. The check has an image for: javascript, typescript, python."
        );
    }

    #[test]
    fn a_binary_worker_is_built_from_its_source_or_found_beside_its_manifest() {
        let tree = Tree::new();
        tree.write("rs/Cargo.toml", "")
            .write("go/go.mod", "")
            .write("bin/bin/tool", "");
        let binary = |language: &str| WorkerManifest {
            language: Some(language.into()),
            deploy: Some("binary".into()),
            bin: Some("bin/tool".into()),
            ..WorkerManifest::default()
        };
        assert_eq!(
            run_of("rs", &tree.path("rs"), &binary("rust"), None).unwrap(),
            Run::Build {
                language: "rust".into(),
                bin: "bin/tool".into(),
                start: "./tool".into()
            }
        );
        assert!(matches!(
            run_of("go", &tree.path("go"), &binary("go"), Some("./tool --x")).unwrap(),
            Run::Build { language, start, .. } if language == "go" && start == "./tool --x"
        ));
        assert_eq!(
            run_of("b", &tree.path("bin"), &binary("rust"), None).unwrap(),
            Run::Binary {
                path: tree.path("bin/bin/tool"),
                start: "./tool".into()
            }
        );
        assert_eq!(
            refused(run_of("x", &tree.path("go"), &binary("rust"), None)),
            format!(
                "`x` is a binary worker, and {} is not there.",
                tree.path("go/bin/tool").display()
            )
        );
        // The build takes the same path; one out of the folder is refused here too.
        for bin in ["../tool", "/bin/sh"] {
            let outside = WorkerManifest {
                bin: Some(bin.into()),
                ..binary("rust")
            };
            assert_eq!(
                refused(run_of("b", &tree.path("bin"), &outside, None)),
                format!("`b`: `bin` `{bin}` is not a path in the folder of the worker.")
            );
        }
        let no_bin = WorkerManifest {
            deploy: Some("binary".into()),
            ..WorkerManifest::default()
        };
        assert_eq!(
            refused(run_of("x", &tree.path("rs"), &no_bin, None)),
            "`x` is a binary worker (`deploy: binary`), and its manifest has no `bin`."
        );
    }

    // ---- a `scripts.run` that boots a VM

    #[test]
    fn a_line_that_boots_a_vm_gives_the_command_of_its_guest() {
        let own = |run: &str| guest_run("api", Some(run), true).unwrap();
        // The start of the worker.
        for run in [
            "iii call sandbox::start",
            "iii call sandbox::start worker=api",
            "iii  call sandbox::start 'worker=api'\n",
            "iii call sandbox::start \\\n  worker=\"api\"",
            "iii call sandbox::start --json '{\"worker\":\"api\"}' stop_grace_ms=5000",
            "iii call sandbox::start command=null",
            "iii call sandbox::start worker=api 2>&1 # command=x",
            "iii call sandbox::start worker=api && echo $HOME",
            "iii call sandbox::start worker=api # it's the VM",
        ] {
            assert_eq!(own(run), None, "{run}");
        }
        // Its command, in each form that `sh` and `iii call` read.
        for (run, command) in [
            (
                "iii call sandbox::start worker=api 'command=python src/dev.py'",
                "python src/dev.py",
            ),
            (
                "iii call sandbox::start command=\"npm run dev\" worker=api",
                "npm run dev",
            ),
            (
                "iii call sandbox::start command=npm\\ run\\ dev",
                "npm run dev",
            ),
            (
                "iii call sandbox::start 'command=PORT=$PORT node a.js'",
                "PORT=$PORT node a.js",
            ),
            ("iii call sandbox::start 'command=\"true\"'", "true"),
            (
                r#"iii call sandbox::start "command=printf 'a\n' \"\$HOME\"""#,
                r#"printf 'a\n' "$HOME""#,
            ),
            ("iii call sandbox::start --json='{\"command\":\"a\"}'", "a"),
            (
                "iii call sandbox::start command=b --json '{\"command\":\"a\"}'",
                "b",
            ),
        ] {
            assert_eq!(own(run).as_deref(), Some(command), "{run}");
        }
        // What Compose writes reads back.
        for command in [
            "node a.js",
            "it's $HOME",
            "true",
            "a\nb",
            "node a.js > out.log 2>&1",
            "node_modules/.bin/nodemon --watch src --exec 'exec node' src/index.ts",
        ] {
            let line = sandbox::start_line("api", Some(command));
            assert_eq!(own(&line).as_deref(), Some(command), "{line}");
        }
        // A redirection is of the call on the host, with or without a space before it.
        for run in [
            "iii call sandbox::start worker=api 'command=node a.js' >>out.log",
            "iii call sandbox::start worker=api 'command=node a.js'>>out.log 2>&1",
            "iii call sandbox::start 'command=node a.js' worker=api>out.log",
            "iii call sandbox::start 'command=node a.js'>|out.log worker=api",
            "iii call sandbox::start 'command=node a.js'&>out.log",
            "iii call sandbox::start 'command=node a.js' >\"out.log\" 2>&1 worker=api",
            "iii call sandbox::start 'command=node a.js' >& out.log <> in.txt worker=api",
            "iii call sandbox::start 'command=node a.js' <<< command=x",
            "iii call sandbox::start <in.txt 2>out.log 'command=node a.js'",
        ] {
            assert_eq!(own(run).as_deref(), Some("node a.js"), "{run}");
        }
        // Any other line is the command: also one that only names the function.
        for run in [
            "node a.js",
            "sh start.sh $PORT",
            "# iii call sandbox::start worker=api\nnode a.js",
            "node a.js # was: iii call sandbox::start worker=api",
            "python -m iii_watch sandbox::start",
            "node a.js --watch sandbox::started --from ./iii/log",
            "node a.js#1 call",
            "node a.js --description 'call sandbox::start'",
            "node a.js --description \"we call sandbox::start\" --port 1",
            "node a.js --description call\\ sandbox::start",
            "node iii-worker.js --description 'call sandbox::start'",
        ] {
            assert_eq!(own(run).as_deref(), Some(run));
        }
        assert_eq!(guest_run("api", None, true), Ok(None));
    }

    #[test]
    fn a_line_that_boots_a_vm_in_an_unread_form_is_an_error() {
        for (run, why) in [
            (
                "exec iii call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "cd .. && /usr/bin/iii call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "iii call 'sandbox::start' worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "$III call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "${III_CALL} sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "`which iii` call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "sh -c 'exec iii call sandbox::start worker=api'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "PORT=1 bash -lc \"iii call\"' sandbox::start worker=api'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "nodemon --exec 'iii call sandbox::start worker=api' --watch src",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "npx concurrently 'iii call sandbox::start worker=api' 'node b.js'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "watchfiles 'iii call sandbox::start worker=api'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "nodemon -x 'iii call sandbox::start worker=api'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "nodemon --exec='iii call sandbox::start worker=api'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "bash -ce 'iii call sandbox::start worker=api'",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "VM=\"$(iii call sandbox::start worker=api)\" node a.js",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "sh -c \"iii 'call' sandbox::start worker=api\"",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "iii-dev call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "PORT=1 ./bin/iii-dev call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "iii 'call' \"sandbox::start\" worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "iii call sandbox::start worker=api 'command=node a.js",
                "a quote in it is not closed",
            ),
            (
                "iii call sandbox::start worker=api \"command=node 'a.js'",
                "a quote in it is not closed",
            ),
            (
                "iii call sandbox::start worker=api && echo 'done",
                "a quote in it is not closed",
            ),
            (
                "# the VM\niii call sandbox::start worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "iii\ncall sandbox::start",
                "it does not start with `iii call sandbox::start`",
            ),
            (
                "iii call sandbox::start \"command=node $FILE\"",
                "the shell of the host replaces a `$` or a backquote in it",
            ),
            (
                "iii call sandbox::start worker=`hostname`",
                "the shell of the host replaces a `$` or a backquote in it",
            ),
            (
                "iii call sandbox::start command=node a.js",
                "an argument of it is neither `key=value` nor `--json`",
            ),
            (
                "iii call sandbox::start --engine=ws://127.0.0.1:1",
                "an argument of it is neither `key=value` nor `--json`",
            ),
            (
                "iii call sandbox::start --json '[1]'",
                "its `--json` is not a JSON object",
            ),
            (
                "iii call sandbox::start --json",
                "an argument of it is neither `key=value` nor `--json`",
            ),
            (
                "iii call sandbox::start env='{\"A\":\"1\"}'",
                "it has the argument `env`",
            ),
            (
                "iii call sandbox::start worker=other",
                "its `worker` is another container",
            ),
            (
                "iii call sandbox::start command=1",
                "its `command` is empty or not a text",
            ),
            (
                "iii call sandbox::start command=",
                "its `command` is empty or not a text",
            ),
            (
                "iii call sandbox::'start' worker=api",
                "it does not start with `iii call sandbox::start`",
            ),
        ] {
            assert_eq!(
                guest_run("api", Some(run), true).unwrap_err(),
                format!(
                    "the check cannot read the `scripts.run` of `api` in the compose file: {why}. \
                     It reads `iii call sandbox::start worker=api`, with or without \
                     `'command=<command>'`."
                ),
                "{run}"
            );
        }
    }

    /// The compose file as Compose writes it for workers in a VM: the target, a worker that it
    /// needs and one that needs it, source and binary. No guest runs `iii`.
    #[test]
    fn each_worker_of_a_project_in_vms_runs_the_command_of_its_guest() {
        let tree = Tree::new();
        let mut text = "\
containers:
  sandbox-libkrun: {worker: package://sandbox-libkrun, version: 0.5.0}
  caller:
    worker: path://./caller
    runtime: {base_image: node}
    start_after: [math]
  math:
    worker: path://./math
    runtime: {base_image: python}
    scripts:
      run: watchfiles 'python math.py'
  tool:
    worker: path://./tool
    runtime: {base_image: debian}
    start_after: [math]
  flags:
    worker: path://./tool2
    runtime: {base_image: debian}
    start_after: [math]
    scripts: {run: './tool --port ${FX_TEST_NO_PORT:-80}'}
"
        .to_string();
        for key in ["caller", "math", "tool", "flags"] {
            let written = crate::edit::explicit_vm_mode(&text, key, "sandbox-libkrun").unwrap();
            text = written.expect("a rewrite").text;
        }
        assert_eq!(
            text.matches("run: iii call sandbox::start").count(),
            4,
            "{text}"
        );
        for (folder, manifest) in [
            (
                "caller",
                "language: javascript\nscripts: {start: npm run start}\n",
            ),
            (
                "math",
                "language: python\nscripts: {start: python math.py}\n",
            ),
            ("tool", "language: rust\ndeploy: binary\nbin: bin/tool\n"),
            ("tool2", "language: rust\ndeploy: binary\nbin: bin/tool\n"),
        ] {
            tree.write(&format!("{folder}/iii.worker.yaml"), manifest)
                .write(&format!("{folder}/Cargo.toml"), "");
        }
        let compose = tree.compose(&text);
        // The adapter is not in the run: the check has its own.
        let starts: Vec<(String, String)> = load_project(&compose, "math")
            .unwrap()
            .into_iter()
            .map(|member| match member.run {
                Run::Source { start, .. } | Run::Build { start, .. } => (member.name, start),
                run => panic!("{}: {run:?}", member.name),
            })
            .collect();
        let expected = [
            ("math", "watchfiles 'python math.py'"),
            ("caller", "npm run start"),
            ("tool", "./tool"),
            ("flags", "./tool --port 80"),
        ];
        assert_eq!(
            starts,
            expected.map(|(name, start)| (name.to_string(), start.to_string()))
        );
        let own = load_project(&compose, "sandbox-libkrun").unwrap();
        assert_eq!(own[0].name, "sandbox-libkrun");
        // The adapter by its name in a folder, and by the name that the project gives.
        tree.write("dev/iii.worker.yaml", "name: sandbox-libkrun\n");
        let own = "package://sandbox-libkrun, version: 0.5.0";
        for (adapter, engine) in [
            ("path://./dev", ""),
            (
                "package://my-sandbox, version: 1.0.0",
                "engine: {url: 'ws://127.0.0.1:1', sandbox: {adapter: my-sandbox}}\n",
            ),
        ] {
            let compose = tree.compose(&(engine.to_string() + &text.replace(own, adapter)));
            let run = load_project(&compose, "math").unwrap();
            assert!(
                !run.iter().any(|member| member.name == "sandbox-libkrun"),
                "{adapter}"
            );
            assert_eq!(run.len(), 4, "{adapter}");
        }
        // Another worker of the run with a line that the check cannot read: `can_start` says it.
        let compose = tree.compose(&text.replace("worker=tool", "worker=tool env='{}'"));
        let unread: Vec<String> = load_project(&compose, "math")
            .unwrap()
            .into_iter()
            .filter_map(|member| member.no_start)
            .collect();
        assert_eq!(unread.len(), 1, "{unread:?}");
        assert!(unread[0].contains("`scripts.run` of `tool`"), "{unread:?}");
    }

    /// The run of `target` in a compose file with `containers`, and the warning on the adapter.
    fn run_with(tree: &Tree, containers: &str, target: &str) -> (Vec<String>, Option<String>) {
        let compose = tree.compose(containers);
        let read = read_target(target, &tree.path(""), Some(&compose)).unwrap();
        let names = read.members.iter().map(|m| m.name.clone()).collect();
        (names, read.adapter_warning(Some(&compose)))
    }

    #[test]
    fn only_the_adapter_that_compose_takes_is_not_in_the_run() {
        let tree = Tree::new();
        for (folder, name, more) in [
            ("api", "api", ""),
            ("tools", "tools", ""),
            ("copy", "sandbox-libkrun", ""),
            ("asks", "asks", "dependencies: {mine: '*'}\n"),
        ] {
            tree.write(
                &format!("{folder}/iii.worker.yaml"),
                &format!(
                    "name: {name}\nlanguage: javascript\nscripts: {{start: node a.js}}\n{more}"
                ),
            )
            .write(&format!("{folder}/cases.json"), CASES);
        }
        tree.write("bad/iii.worker.yaml", "name: [1]\nscripts: 3\n");
        let sb = "sb: {worker: package://sandbox-libkrun, version: 0.5.0}";
        let mine = "mine: {worker: path://./copy}";
        for (containers, target, run) in [
            // The only one with its name, also after a worker out of the run that does not read.
            (
                vec![
                    "bad: {worker: path://./bad}",
                    "api: {worker: path://./api, start_after: [mine]}",
                    mine,
                ],
                "api",
                vec!["api"],
            ),
            // The second one with its name is a worker as each other.
            (
                vec![
                    sb,
                    "api: {worker: path://./api, start_after: [sb, mine]}",
                    mine,
                ],
                "api",
                vec!["mine", "api"],
            ),
            (
                vec![
                    sb,
                    "api: {worker: path://./api, start_after: [sb, mine]}",
                    "mine: {worker: package://registry.example/sandbox-libkrun, version: 1.0.0}",
                ],
                "api",
                vec!["mine", "api"],
            ),
            // Its key is no name.
            (
                vec![
                    "sandbox-libkrun: {worker: path://./tools}",
                    "api: {worker: path://./api, start_after: [sandbox-libkrun]}",
                ],
                "api",
                vec!["sandbox-libkrun", "api"],
            ),
            // The target is in its own run.
            (vec![mine], "copy", vec!["mine"]),
        ] {
            let text = format!("containers:\n  {}\n", containers.join("\n  "));
            let run: Vec<String> = run.into_iter().map(str::to_string).collect();
            assert_eq!(run_with(&tree, &text, target), (run, None), "{text}");
        }

        // The user asks for it in a manifest: a warning.
        let text = format!("containers:\n  asks: {{worker: path://./asks}}\n  {mine}\n");
        let (run, warning) = run_with(&tree, &text, "asks");
        assert_eq!(run, ["asks"]);
        assert_eq!(
            warning.unwrap(),
            "`asks` has `mine` in the `dependencies` of its manifest. `mine` is the sandbox adapter \
             of the project, and the check does not start it: it has its own. A call of a function \
             of `mine` fails. If it is not the adapter, change the `name` in its manifest, \
             or `engine.sandbox.adapter` in the compose file."
        );
    }

    #[test]
    fn the_lock_names_the_package_behind_an_alias() {
        let tree = Tree::new();
        for (folder, name) in [("api", "api"), ("copy", "sandbox-libkrun")] {
            let text = format!("name: {name}\n{NODE}");
            tree.write(&format!("{folder}/iii.worker.yaml"), &text)
                .write(&format!("{folder}/cases.json"), CASES);
        }
        let entry = |name: &str, alias: Json, version: &str| {
            serde_json::json!({
                "worker": format!("package://{name}"),
                "requested": "next",
                "resolved": {
                    "name": name, "alias_of": alias, "version": version, "type": "binary",
                    "artifacts": {"any": {"url": "https://example.com/a", "sha256": "a".repeat(64)}},
                },
            })
        };
        let containers = serde_json::json!({
            "sb": entry("my-sandbox", "sandbox-libkrun".into(), "0.5.0"),
            "http": entry("http", Json::Null, "1.0.0"),
        });
        let lock = serde_json::json!({"version": 1, "containers": containers}).to_string();
        let packages = "containers:\n  sb: {worker: package://my-sandbox, version: next}\n  \
                        http: {worker: package://http, version: next}\n";
        let mine = "mine: {worker: path://./copy";
        for (lock, more, run) in [
            (
                lock.as_str(),
                format!("api: {{worker: path://./api, start_after: [sb, http, mine]}}\n  {mine}}}"),
                vec!["http", "mine", "api"],
            ),
            (
                &lock,
                format!(
                    "api: {{worker: path://./api, start_after: [sb, http]}}\n  {mine}, start_after: [api]}}"
                ),
                vec!["http", "api", "mine"],
            ),
            // A lock that cannot be read: the names of the compose file.
            (
                "version: 9\n",
                "api: {worker: path://./api, start_after: [sb, http]}".to_string(),
                vec!["sb", "http", "api"],
            ),
        ] {
            tree.write("worker-compose.lock", lock);
            let compose = tree.compose(&format!("{packages}  {more}\n"));
            let read = read_target("api", &tree.path(""), Some(&compose)).unwrap();
            let names: Vec<&str> = read.members.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, run, "{more}");
            assert_eq!(read.adapter_warning(Some(&compose)), None);
            // The version stays the one of the compose file.
            let http = read
                .packages()
                .find(|member| member.name == "http")
                .unwrap();
            assert!(matches!(&http.run, Run::Package { version, .. } if version == "next"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_worker_that_is_not_the_adapter_stays_in_the_run() {
        let outside = Tree::new();
        outside.write("fork/iii.worker.yaml", "name: sandbox-libkrun\n");
        let tree = Tree::new();
        for (folder, name, more) in [
            ("api", "api", ""),
            ("copy", "sandbox-libkrun", ""),
            // Compose takes it, and `read_manifest` refuses it.
            ("odd", "sandbox-libkrun", "build: 3\n"),
        ] {
            let text = format!("name: {name}\n{NODE}{more}");
            tree.write(&format!("{folder}/iii.worker.yaml"), &text);
        }
        tree.write("api/cases.json", CASES);
        std::os::unix::fs::symlink(outside.path("fork"), tree.path("link")).unwrap();
        for first in ["link", "odd"] {
            for (after, run) in [("[dev]", vec!["api"]), ("[dev, mine]", vec!["mine", "api"])] {
                let text = format!(
                    "containers:\n  dev: {{worker: path://./{first}}}\n  api: {{worker: \
                     path://./api, start_after: {after}}}\n  mine: {{worker: path://./copy}}\n"
                );
                let run: Vec<String> = run.into_iter().map(str::to_string).collect();
                assert_eq!(run_with(&tree, &text, "api"), (run, None), "{text}");
                let compose = tree.compose(&text);
                let adapter = sandbox::adapter_key(&compose, "sandbox-libkrun").unwrap();
                assert_eq!(adapter_of(&compose), adapter);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_adapter_is_looked_for_with_the_rules_of_the_check() {
        let outside = Tree::new();
        outside.write("other.yaml", "name: sandbox-libkrun\n");
        let tree = Tree::new();
        tree.write("api/iii.worker.yaml", NODE)
            .write("mine/a.js", "");
        std::os::unix::fs::symlink(
            outside.path("other.yaml"),
            tree.path("mine/iii.worker.yaml"),
        )
        .unwrap();
        let compose = tree.compose(
            "containers:\n  api: {worker: path://./api, start_after: [mine]}\n  mine: {worker: path://./mine}\n",
        );
        assert_eq!(adapter_of(&compose), None);
        let message = refused(load_project(&compose, "api"));
        assert!(message.contains("mine/iii.worker.yaml"), "{message}");
    }

    #[test]
    fn a_package_worker_takes_no_command() {
        let tree = Tree::new();
        tree.write("api/iii.worker.yaml", NODE)
            .write("api/cases.json", CASES);
        let read = |line: &str| {
            let compose = tree.compose(&format!(
                "containers:\n  api: {{worker: path://./api, start_after: [http]}}\n  http:\n    \
                 worker: package://http\n    version: 1.0.0\n    scripts:\n      run: |-\n        {line}\n"
            ));
            read_target("api", &tree.path(""), Some(&compose))
                .unwrap()
                .can_start()
        };
        read("iii call sandbox::start worker=http").unwrap();
        read("./http --port 1").unwrap();
        assert_eq!(
            refused(read(
                "iii call sandbox::start worker=http 'command=./http --x'"
            )),
            "the `scripts.run` of `http` in the compose file has a `command`, which only a \
             `path://` worker takes."
        );
        for line in [
            "exec iii call sandbox::start worker=http",
            "iii call sandbox::start worker=http mounts=[]",
        ] {
            let message = refused(read(line));
            assert!(
                message.contains("cannot read the `scripts.run` of `http`"),
                "{message}"
            );
            assert!(
                message.ends_with("It reads `iii call sandbox::start worker=http`."),
                "{message}"
            );
        }
    }

    #[test]
    fn a_worker_with_no_start_command_is_read_and_not_started() {
        let tree = Tree::new();
        tree.write("api/iii.worker.yaml", "language: javascript\n")
            .write("api/cases.json", CASES);
        let no_start = "`api` has no start command.";
        for more in ["", ", scripts: {run: iii call sandbox::start worker=api}"] {
            let compose = tree.compose(&format!(
                "containers:\n  api: {{worker: path://./api{more}}}\n"
            ));
            let read = read_target("api", &tree.path(""), Some(&compose)).unwrap();
            assert_eq!(refused(read.can_start()), no_start, "{more}");
        }
        let alone = read_target("api", &tree.path(""), None).unwrap();
        assert_eq!(refused(alone.can_start()), no_start);
        let line = "iii call sandbox::start worker=api 'command=node a.js'";
        let compose = tree.compose(&format!(
            "containers:\n  api: {{worker: path://./api, scripts: {{run: \"{line}\"}}}}\n"
        ));
        read_target("api", &tree.path(""), Some(&compose))
            .unwrap()
            .can_start()
            .unwrap();
    }

    // ---- the project of the demo

    /// The project of the demo (`demo-boundary/project`), with its manifests.
    fn demo_project(state: &str) -> Tree {
        let tree = Tree::new();
        tree.write(
            "worker-compose.yaml",
            &format!(
                "containers:
  notes:
    worker: path://./notes
    start_after: [state]
    environment:
      FEED_URL: https://feed.notes.example
  stock:
    worker: path://./stock
    start_after: [notes]
    config_override:
      supplier:
        url: https://api.supplier.example
  audit:
    worker: path://./audit
    start_after: [notes, stock]
    config_override:
      log_service:
        url: https://logs.audit.example
  state:
{state}
  http:
    worker: package://http
    version: \"0.23.6\"
  orders:
    worker: path://./orders
    start_after: [notes, audit, stock, state, http]
    environment:
      CARRIER_URL: https://api.carrier.example
"
            ),
        )
        .write(
            "orders/iii.worker.yaml",
            "name: orders\nlanguage: typescript\nscripts:\n  install: npm install --omit=dev\n  start: node worker.ts\n\
             dependencies:\n  notes: latest\n  audit: latest\n  stock: latest\n  state: latest\n  http: latest\n",
        )
        .write(
            "notes/iii.worker.yaml",
            "name: notes\nlanguage: rust\ndeploy: binary\nbin: notes\ndependencies:\n  audit: latest\n",
        )
        .write("notes/Cargo.toml", "")
        .write(
            "stock/iii.worker.yaml",
            "name: stock\nlanguage: go\ndeploy: binary\nbin: stock\ndependencies:\n  audit: latest\n",
        )
        .write("stock/go.mod", "")
        .write(
            "audit/iii.worker.yaml",
            "name: audit\nlanguage: python\nscripts:\n  install: pip install -r requirements.txt\n  start: python worker.py\n",
        )
        .write(
            "state/iii.worker.yaml",
            "name: state\nlanguage: rust\ndeploy: binary\nbin: state\ndependencies:\n  configuration: latest\n",
        )
        .write("state/Cargo.toml", "");
        for worker in ["orders", "notes", "stock", "audit", "state"] {
            tree.write(&format!("{worker}/cases.json"), CASES);
        }
        tree
    }

    const STATE_PACKAGE: &str = "    worker: package://state\n    version: \"0.22.17\"";
    const STATE_PATH: &str = "    worker: path://./state";

    /// What the demo gave each worker of the run: the replay fixture of `worker`.
    fn demo_givens(worker: &str) -> (Vec<(String, Given)>, Given, Vec<String>) {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fx")
            .join(worker);
        let read = |file: &str| -> Json {
            serde_json::from_str(&fs::read_to_string(fixture.join(file)).expect(file)).expect(file)
        };
        let project = read("project.json");
        let others = project
            .get("workers")
            .and_then(Json::as_obj)
            .expect("workers")
            .iter()
            .map(|(name, worker)| {
                let part = |key: &str| worker.get(key).cloned().unwrap_or_default();
                (
                    name.clone(),
                    Given {
                        env: part("env"),
                        config: part("config"),
                    },
                )
            })
            .collect();
        let observed = read("observed.json");
        let compose = observed.get("compose").expect("compose");
        let given = Given {
            env: compose.get("env").cloned().unwrap_or_default(),
            config: compose.get("config").cloned().unwrap_or_default(),
        };
        let interfaces = project
            .get("interfaces")
            .and_then(Json::as_obj)
            .expect("interfaces")
            .keys()
            .cloned()
            .collect();
        (others, given, interfaces)
    }

    #[test]
    fn the_run_of_each_demo_worker_is_the_one_of_the_demo() {
        for (worker, state, order) in [
            (
                "orders",
                STATE_PACKAGE,
                "state notes stock audit http orders",
            ),
            (
                "notes",
                STATE_PACKAGE,
                "state notes stock audit http orders",
            ),
            (
                "stock",
                STATE_PACKAGE,
                "state notes stock audit http orders",
            ),
            (
                "audit",
                STATE_PACKAGE,
                "state notes stock audit http orders",
            ),
            ("state", STATE_PATH, "state notes stock audit http orders"),
        ] {
            let tree = demo_project(state);
            let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
            let target = read_target(worker, &compose.base_dir, Some(&compose)).expect(worker);
            let names: Vec<&str> = target.members.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names.join(" "), order, "{worker}: the order of the start");
            let (others, given, interfaces) = demo_givens(worker);
            // The path:// workers in the order of the scan, the target apart.
            let read: Vec<(String, Given)> = target
                .members
                .iter()
                .filter(|m| m.folder.is_some() && m.name != worker)
                .map(|m| (m.name.clone(), m.compose()))
                .collect();
            assert_eq!(read, others, "{worker}: the other workers");
            assert_eq!(
                target.target().compose(),
                given,
                "{worker}: what compose gives"
            );
            let needed: Vec<String> = target.needed().iter().map(|m| m.name.clone()).collect();
            assert_eq!(
                needed, interfaces,
                "{worker}: the interfaces of its dependencies"
            );
            assert_eq!(target.compose, Some(compose.path.clone()));
        }
    }

    #[test]
    fn how_each_demo_worker_runs() {
        let tree = demo_project(STATE_PACKAGE);
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        let target = read_target("./orders", &compose.base_dir, Some(&compose)).expect("orders");
        let run = |name: &str| {
            target
                .members
                .iter()
                .find(|m| m.name == name)
                .map(|m| (m.run.clone(), m.interface.is_some()))
                .expect(name)
        };
        assert!(matches!(run("notes").0, Run::Build { language, .. } if language == "rust"));
        assert!(matches!(run("stock").0, Run::Build { language, .. } if language == "go"));
        assert!(matches!(run("audit").0, Run::Source { language, .. } if language == "python"));
        assert_eq!(
            run("state").0,
            Run::Package {
                reference: "state".into(),
                version: "0.22.17".into()
            }
        );
        assert_eq!(
            target
                .packages()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            vec!["state", "http"]
        );
        assert_eq!(target.tool(), Some(Tool::V8));
        assert_eq!(target.target().config_name(), "orders");
        // A dependency carries its interface.json, the target does not.
        tree.write("notes/interface.json", "{}")
            .write("orders/interface.json", "{}");
        let target = read_target("./orders", &compose.base_dir, Some(&compose)).expect("orders");
        let interface = |name: &str| {
            target
                .members
                .iter()
                .find(|m| m.name == name)
                .and_then(|m| m.interface.clone())
        };
        assert_eq!(interface("notes"), Some(tree.path("notes/interface.json")));
        assert_eq!(interface("orders"), None);
    }

    #[test]
    fn a_folder_with_no_compose_entry_runs_alone() {
        let tree = demo_project(STATE_PACKAGE);
        tree.write("solo/iii.worker.yaml", &format!("name: solo\n{NODE}"))
            .write("solo/cases.json", CASES);
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        for compose in [Some(&compose), None] {
            let target = read_target("solo", &tree.path(""), compose).expect("solo");
            assert_eq!(target.name, "solo");
            assert_eq!(target.compose, None);
            assert_eq!(target.members.len(), 1);
            assert_eq!(
                target.target().compose(),
                Given {
                    env: json(r#"{"III_CONFIG_NAME": "solo"}"#),
                    config: json("{}"),
                }
            );
        }
        // No name in the manifest: the name of the folder.
        tree.write("anon/iii.worker.yaml", NODE)
            .write("anon/cases.json", CASES);
        assert_eq!(
            read_target("anon", &tree.path(""), None)
                .expect("anon")
                .name,
            "anon"
        );
    }

    #[test]
    fn the_compose_entry_gives_its_config_name_and_one_folder_has_one_entry() {
        let tree = Tree::new();
        tree.write("w/iii.worker.yaml", NODE)
            .write("w/cases.json", CASES);
        let compose = tree.compose(
            "containers:\n  api:\n    worker: path://./w\n    config_name: api-config\n    \
             environment:\n      Z: '1'\n      A: '2'\n",
        );
        let target = read_target(
            tree.path("w").to_str().expect("text"),
            Path::new("/elsewhere"),
            Some(&compose),
        )
        .expect("api");
        assert_eq!(target.name, "api");
        assert_eq!(target.target().config_name(), "api-config");
        assert_eq!(
            target.target().environment.keys().collect::<Vec<_>>(),
            vec!["III_CONFIG_NAME", "A", "Z"]
        );
        let compose = tree
            .compose("containers:\n  a:\n    worker: path://./w\n  b:\n    worker: path://w/\n");
        let message = refused(read_target("w", &tree.path(""), Some(&compose)));
        assert!(
            message
                .ends_with("w in 2 containers: a, b. The check takes a folder of one container."),
            "{message}"
        );
    }

    #[test]
    fn interfaces_of_the_dependencies_and_of_a_package() {
        let tree = demo_project(STATE_PACKAGE);
        tree.write(
            "notes/interface.json",
            r#"{"worker": "notes", "functions": []}"#,
        )
        .write(
            "pkg/state/interface.json",
            r#"{"worker": "state", "functions": []}"#,
        )
        .write("audit/interface.json", "[]");
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        let target = read_target("orders", &compose.base_dir, Some(&compose)).expect("orders");
        assert_eq!(
            refused(target.interfaces(&HashMap::new())),
            format!(
                "{} is not a JSON object.",
                tree.path("audit/interface.json").display()
            )
        );
        tree.write(
            "audit/interface.json",
            r#"{"worker": "audit", "functions": []}"#,
        );
        let packages = HashMap::from([("state".to_string(), tree.path("pkg/state"))]);
        let found = target.interfaces(&packages).expect("interfaces");
        // In the order of its needs; stock and http have none.
        assert_eq!(
            found.keys().collect::<Vec<_>>(),
            vec!["notes", "audit", "state"]
        );

        // The files of each other container: needed or not; a bad file is a warning.
        tree.write("stock/interface.json", "[]");
        let target = read_target("notes", &compose.base_dir, Some(&compose)).expect("notes");
        tree.write("notes/interface.json", "not read: the target's own");
        let (files, warnings) = target.files(&packages);
        assert_eq!(
            files.keys().collect::<Vec<_>>(),
            vec!["audit", "state"],
            "orders has no file"
        );
        assert_eq!(
            warnings,
            [format!(
                "{} is not a JSON object: the check reads nothing of it.",
                tree.path("stock/interface.json").display()
            )]
        );
    }

    #[test]
    fn an_interface_with_an_id_twice_is_a_bad_file() {
        let tree = demo_project(STATE_PACKAGE);
        let twice = r#"{"functions": [{"id": "audit::f"}, {"id": "audit::f"}]}"#;
        tree.write("audit/interface.json", twice);
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        let target = read_target("orders", &compose.base_dir, Some(&compose)).expect("orders");
        let reason = format!(
            "{}: functions[1] repeats the id `audit::f`",
            tree.path("audit/interface.json").display()
        );
        assert_eq!(
            refused(target.interfaces(&HashMap::new())),
            format!("{reason}.")
        );
        let (files, warnings) = target.files(&HashMap::new());
        assert!(!files.contains_key("audit"), "{files:?}");
        assert_eq!(
            warnings,
            [format!("{reason}: the check reads nothing of it.")]
        );
    }

    // ---- cases.json

    fn cases(text: &str) -> Result<Cases, FxError> {
        cases_of(&json(text), "w")
    }

    #[test]
    fn cases_have_the_defaults_of_the_demo() {
        let read = cases(
            r#"{"env": {"URL": "http://a.mock:8080", "N": 3, "ON": true, "F": 1.0, "X": null},
                "config": {"a": {"b": 1}},
                "cases": [{"function": "w::f"}, {"function": "w::g", "name": "named", "payload": {"x": 1},
                           "mocks": [{"type": "http", "host": "A.mock", "port": 8080}]}]}"#,
        )
        .expect("cases");
        assert_eq!(
            read.test,
            Given {
                // Each value as Python's `str()` writes it.
                env: json(
                    r#"{"URL": "http://a.mock:8080", "N": "3", "ON": "True", "F": "1.0", "X": "None"}"#
                ),
                config: json(r#"{"a": {"b": 1}}"#),
            }
        );
        assert_eq!(read.cases[0].name, "case 1");
        assert_eq!(read.cases[0].payload, None);
        assert!(read.cases[0].mocks.is_empty());
        assert_eq!(read.cases[1].name, "named");
        assert_eq!(read.cases[1].payload, Some(json(r#"{"x": 1}"#)));
        assert_eq!(
            read.destinations,
            vec![(
                Destination {
                    host: "a.mock".into(),
                    port: 8080
                },
                Kind::Http
            )]
        );
        assert!(read.fixtures.is_empty());
        let empty = cases(r#"{"cases": [], "env": null, "config": []}"#).expect("empty");
        assert_eq!(
            empty.test,
            Given {
                env: json("{}"),
                config: json("{}")
            }
        );
    }

    #[test]
    fn each_refusal_of_cases_json() {
        let shape =
            r#"the cases.json of `w` must be {"env": {...}, "config": {...}, "cases": [...]}."#;
        for (text, why) in [
            ("[]", shape),
            (r#"{"cases": {}}"#, shape),
            (r#"{"env": {}}"#, shape),
            (r#"{"cases": [1]}"#, "case 1 of `w` must be an object."),
            (
                r#"{"cases": [{"function": "a"}, {"name": "x"}]}"#,
                "case 2 of `w` has no `function`.",
            ),
            (
                r#"{"cases": [{"function": 1}]}"#,
                "the `function` of case 1 of `w` must be a text.",
            ),
            (
                r#"{"cases": [{"function": "a", "name": 2}]}"#,
                "the `name` of case 1 of `w` must be a text.",
            ),
            (
                r#"{"cases": [{"function": "a", "name": "ping", "vm_command": ["curl", "x"]}]}"#,
                "case `ping` of `w` runs a command in the VM (`vm_command`). fx::check does not run such cases yet.",
            ),
            (
                r#"{"cases": [{"function": "a", "mocks": {}}]}"#,
                "case `case 1`: `mocks` must be a list.",
            ),
            (
                r#"{"cases": [{"function": "a", "mocks": [{"type": "smtp"}]}]}"#,
                "case `case 1`: a mock has the type `smtp`. The types are: http, tcp, function, file.",
            ),
            (
                r#"{"cases": [{"function": "a", "mocks": [{"type": "tcp", "port": 1}]}]}"#,
                "case `case 1`: a `tcp` mock has no `host`.",
            ),
            (
                r#"{"cases": [{"function": "a", "mocks": [{"type": "tcp", "host": "h", "port": 1}]},
                              {"function": "a", "mocks": [{"type": "http", "host": "H", "port": 1}]}]}"#,
                "h:1 has an http mock and a tcp mock. A destination has one type.",
            ),
            (
                r#"{"cases": [{"function": "a", "mocks": [{"type": "tcp", "host": "h", "port": 1}]}],
                    "fixtures": [{"type": "postgres", "host": "H", "port": 1, "database": "d", "setup": "a.sql"}]}"#,
                "h:1 has a tcp mock and a postgres fixture. A destination has one type.",
            ),
            (
                r#"{"cases": [], "fixtures": [{"type": "postgres", "host": "h", "port": 1, "database": "d"}]}"#,
                "fixture 1: a `postgres` fixture has no `setup`.",
            ),
            (
                r#"{"cases": [], "config": "x"}"#,
                "the `config` of the cases.json of `w` must be an object.",
            ),
            (
                r#"{"cases": [], "env": ["A"]}"#,
                "the `env` of the cases.json of `w` must be an object.",
            ),
        ] {
            assert_eq!(refused(cases(text)), why, "{text}");
        }
    }

    #[test]
    fn a_missing_or_broken_cases_json_is_refused() {
        let tree = Tree::new();
        tree.write("w/iii.worker.yaml", NODE);
        assert_eq!(
            refused(read_target("w", &tree.path(""), None)),
            format!(
                "`w` has no cases.json in its folder {}.",
                tree.path("w").display()
            )
        );
        tree.write("w/cases.json", "{");
        assert!(
            refused(read_cases(&tree.path("w"), "w"))
                .starts_with("the cases.json of `w` is not JSON: "),
        );
    }

    #[test]
    fn the_setup_of_a_fixture_is_read_with_the_cases() {
        let tree = Tree::new();
        tree.write(
            "w/cases.json",
            r#"{"cases": [], "fixtures": [
                {"type": "postgres", "host": "pg", "port": 5432, "database": "shop", "setup": "cases/a.sql"}]}"#,
        );
        assert_eq!(
            refused(read_cases(&tree.path("w"), "w")),
            "the setup file cases/a.sql: the worker folder has no such file."
        );
        tree.write("w/cases/a.sql", "create table t ();");
        let read = read_cases(&tree.path("w"), "w").expect("cases");
        assert_eq!(read.fixtures[0].sql.text(), "create table t ();");
        assert!(read.destinations.is_empty());

        // The hash in `source` is of the text that the check runs.
        tree.write("w/iii.worker.yaml", NODE);
        let target = read_target("w", &tree.path(""), None).expect("a target");
        let plan = |target: &Target| target.plan(&[], &IndexMap::new());
        let source = plan(&target).expect("a plan").source.expect("a source");
        assert!(source.contains_key("cases/a.sql"));
        tree.write("w/cases/a.sql", "create table u ();");
        assert_eq!(
            refused(plan(&target)),
            "the setup file cases/a.sql changed while the check read the worker. Run the check again."
        );
    }

    #[test]
    fn a_worker_out_of_the_run_is_read_for_its_dependencies_only() {
        let tree = Tree::new();
        tree.write("api/iii.worker.yaml", NODE)
            // Not in the run of `api`: its bad `scripts` is not read.
            .write(
                "metrics/iii.worker.yaml",
                "scripts: [1]\ndependencies: [other]\n",
            )
            .write(
                "user/iii.worker.yaml",
                &format!("{NODE}dependencies: [api]\n"),
            );
        let compose = tree.compose(
            "containers:\n  api:\n    worker: path://./api\n  metrics:\n    worker: path://./metrics\n",
        );
        let names = |members: Vec<Member>| members.into_iter().map(|m| m.name).collect::<Vec<_>>();
        assert_eq!(
            names(load_project(&compose, "api").expect("api")),
            vec!["api"]
        );
        // In the run, it is read whole.
        let compose = tree.compose(
            "containers:\n  api:\n    worker: path://./api\n  metrics:\n    worker: path://./metrics\n    start_after: [api]\n",
        );
        assert!(refused(load_project(&compose, "api")).contains("`scripts` in "));
        // A dependency that cannot be read leaves the run unknown.
        tree.write("metrics/iii.worker.yaml", "dependencies: 3\n");
        let compose = tree.compose(
            "containers:\n  api:\n    worker: path://./api\n  metrics:\n    worker: path://./metrics\n",
        );
        assert!(refused(load_project(&compose, "api")).contains("`dependencies` in "));
        // A worker that needs the target by its manifest is in the run.
        let compose = tree.compose(
            "containers:\n  api:\n    worker: path://./api\n  user:\n    worker: path://./user\n",
        );
        assert_eq!(
            names(load_project(&compose, "api").expect("api")),
            vec!["api", "user"]
        );
    }

    // ---- the source and the bindings

    #[test]
    fn the_names_of_a_binding_in_each_language() {
        let names = |id: &str, language: &str| binding_names(id, language).join(".");
        assert_eq!(names("notes::save-all", "typescript"), "notes.saveAll");
        assert_eq!(names("a-b::x__y-z", "typescript"), "aB.xYZ");
        assert_eq!(
            names("state::claim-namespace", "rust"),
            "state.claim_namespace"
        );
        assert_eq!(names("w::type", "rust"), "w.type_");
        assert_eq!(names("w::9lives", "rust"), "w._9lives");
        assert_eq!(names("w::--", "rust"), "w.value");
        assert_eq!(names("w::class", "python"), "w.class_");
        assert_eq!(names("w::type", "python"), "w.type");
        assert_eq!(names("notes::save-all", "go"), "Notes.SaveAll");
        assert_eq!(names("w::get_by-id", "go"), "W.GetById");
    }

    #[test]
    fn the_target_is_scanned_with_its_bindings_and_its_test() {
        let tree = demo_project(STATE_PACKAGE);
        tree.write(
            "notes/interface.json",
            r#"{"worker": "notes", "functions": [{"id": "notes::save-all"}, {"id": "notes::on-x", "private": true}]}"#,
        );
        tree.write(
            "orders/cases.json",
            r#"{"env": {"CARRIER_URL": "http://carrier.mock:8080"}, "cases": [{"function": "orders::get"}]}"#,
        );
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        let target = read_target("orders", &compose.base_dir, Some(&compose)).expect("orders");
        let interfaces = target.interfaces(&HashMap::new()).expect("interfaces");
        assert_eq!(
            target.bindings(&interfaces),
            Bindings::from([(
                vec!["notes".to_string(), "saveAll".to_string()],
                "notes::save-all".to_string()
            )])
        );
        let reads = target.reads(&interfaces).expect("reads");
        assert_eq!(
            reads.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["notes", "stock", "audit", "orders"]
        );
        assert_eq!(reads[3].test, target.cases.test);
        assert_eq!(reads[0].test, Given::default());
        assert_eq!(reads[0].compose, target.members[1].compose());
        let plan = target.plan(&reads, &interfaces).expect("plan");
        assert_eq!(plan.name, "orders");
        assert_eq!(plan.tool, Some(Tool::V8));
        assert_eq!(plan.cases.len(), 1);
        assert!(plan.has_source());
    }

    /// The scan of a run opens the `#[path]` files that `source` has, and no other one.
    #[test]
    fn a_scan_of_the_run_reads_the_path_modules_of_the_source() {
        let main = "#[path = \"../../shared/init.rs\"]\nmod shared;\n\
             struct R { f: Box<dyn Fn(In) -> Out> }\n\
             impl R { fn run(&self, x: In) -> Out { (self.f)(x) } }\n\
             fn save(x: In) -> Out { iii.trigger(\"state::set\", x) }\n\
             fn main() { let r = R { f: Box::new(save) }; \
             iii.register_function(\"notes::run\", RegisterFunction::new(move |x: In| r.run(x))); }\n";
        for (ignored, whole) in [("", true), ("shared/\n", false)] {
            let tree = demo_project(STATE_PACKAGE);
            tree.write(".git/HEAD", "")
                .write(".gitignore", ignored)
                .write("notes/Cargo.toml", "[package]\nname = \"notes\"\n")
                .write("notes/src/main.rs", main)
                .write("shared/init.rs", "fn init() {}\n");
            let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
            let target = read_target("notes", &compose.base_dir, Some(&compose)).expect("notes");
            let reads = target.reads(&IndexMap::new()).expect("reads");
            let notes = reads.iter().find(|read| read.name == "notes");
            let unread = &notes.expect("the read of notes").scan.unread;
            assert_eq!(unread.is_empty(), whole, "{ignored}: {unread:?}");
        }
    }

    /// The full folder of each worker goes to a VM. A link must stay in the project, and a folder
    /// out of the project must be the one of a worker.
    #[cfg(unix)]
    #[test]
    fn the_folder_of_a_worker_that_leaves_the_project_is_not_used() {
        use std::os::unix::fs::symlink;
        let out = "it is out of the repository";
        let no_root = "the project has no `.git`, so its root is not known";
        let no_worker =
            "it is out of the project of the compose file, and it has no iii.worker.yaml";
        for (git, link, path, why) in [
            (true, "../../outside", "./js", Some(out)),
            (true, "../../worker", "./js", Some(out)),
            (true, "..", "./js/../outside", Some(out)),
            (true, "../../outside", "./js/deep", Some(out)),
            (true, "../../outside", "./js/../outside", Some(out)),
            (
                true,
                "../.keys",
                "./js",
                Some("`.keys` is a name that the upload leaves out"),
            ),
            (true, "../shared", "./js", None),
            (true, "../shared", "../shared", None),
            (true, "../shared", "../.keys", None),
            (true, "../shared", "../../outside", Some(no_worker)),
            (true, "../shared", "../../worker", None),
            (false, "../shared", "./js", Some(no_root)),
            (false, "../shared", "../shared", Some(no_worker)),
            (false, "../shared", "../../worker", None),
            (false, "own", "./js", None),
        ] {
            let tree = Tree::new();
            tree.write("outside/deep/key.txt", "TOP-SECRET")
                .write("outside/outside/key.txt", "TOP-SECRET")
                .write("worker/iii.worker.yaml", "name: w\n")
                .write("repo/.keys/key.txt", "")
                .write("repo/shared/w.js", "")
                .write("repo/app/own/w.js", "")
                .write("repo/app/w/cases.json", "{\"cases\": []}");
            if git {
                tree.write("repo/.git/HEAD", "");
            }
            symlink(link, tree.path("repo/app/js")).expect("link");
            let compose = format!(
                "containers:\n  js:\n    worker: path://{path}\n    scripts:\n      run: node w.js\n  \
                 w:\n    worker: path://./w\n    start_after: [js]\n"
            );
            tree.write("repo/app/worker-compose.yaml", &compose)
                .write(
                    "repo/app/w/iii.worker.yaml",
                    "name: w\nlanguage: javascript\nscripts:\n  start: node w.js\n",
                )
                .write(
                    "worker/iii.worker.yaml",
                    "name: js\nlanguage: javascript\nscripts:\n  start: node w.js\n",
                );
            let file = tree.path("repo/app/worker-compose.yaml");
            let compose = ComposeFile::load(&file).expect("compose");
            let read = read_target("w", &compose.base_dir, Some(&compose));
            let case = format!("{git} {link} {path}");
            let said = |error: &str| why.is_some_and(|why| error.ends_with(&format!(": {why}.")));
            match read {
                Ok(_) => assert_eq!(why, None, "{case}"),
                Err(error) => assert!(said(&error.to_string()), "{case}: {error}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_plan_does_not_quote_a_manifest_that_the_scan_cannot_parse() {
        let tree = demo_project(STATE_PACKAGE);
        tree.write("secret", "TOKEN: TOP-SECRET\n").write(
            "orders/worker.ts",
            "iii.registerFunction('orders::get', async () => 1)\n",
        );
        std::os::unix::fs::symlink("../secret", tree.path("orders/pyproject.toml")).expect("link");
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        let target = read_target("orders", &compose.base_dir, Some(&compose)).expect("orders");
        let interfaces = target.interfaces(&HashMap::new()).expect("interfaces");
        let reads = target.reads(&interfaces).expect("reads");
        let plan = target.plan(&reads, &interfaces).expect("plan");
        let why: Vec<&str> = plan
            .unread
            .iter()
            .map(|unread| unread.why.as_str())
            .collect();
        assert!(
            why.iter().any(|why| why.contains("cannot parse it")),
            "{why:?}"
        );
        assert!(!plan.warnings.is_empty());
        let text = format!("{why:?} {:?}", plan.warnings);
        assert!(!text.contains("TOP-SECRET"), "{text}");
    }

    /// Its functions are `unknown`, and one warning names the file.
    #[test]
    fn a_file_that_needs_too_much_work_is_in_a_warning() {
        let tree = demo_project(STATE_PACKAGE);
        tree.write(
            "orders/worker.ts",
            "iii.registerFunction('orders::get', async () => 1)\n",
        );
        let filler = |at| format!("function f{at}(a) {{ return a.b{at} + {at} }}\n");
        let built = (0..400).map(filler).collect::<String>();
        tree.write("orders/built.js", &built);
        let compose = ComposeFile::load(tree.path("worker-compose.yaml")).expect("compose");
        let target = read_target("orders", &compose.base_dir, Some(&compose)).expect("orders");
        let interfaces = target.interfaces(&HashMap::new()).expect("interfaces");
        let mut reads = target.reads(&interfaces).expect("reads");
        let read = reads.last_mut().expect("the target");
        assert!(read.scan.left_out.is_empty() && read.scan.unread.is_empty());
        // The limit of the scan is for a file of some megabytes.
        read.scan = iii_fx_scan::scan_with_limit(&tree.path("orders"), "orders", 30_000)
            .expect("the scan reads orders");
        let plan = target.plan(&reads, &interfaces).expect("plan");
        let run = super::super::run::RunResult {
            catalog: [("orders::get".to_string(), Json::Object(Obj::new()))].into(),
            ..Default::default()
        };
        let (list, errors, mut warnings) = super::super::list::build_list(&plan, &run);
        let errors: Vec<_> = errors.iter().map(|error| &*error.text).collect();
        assert_eq!(
            errors,
            [
                "orders::get: built.js:1: the check cannot read its code: the scan does not read \
                 this file, because it needs too much work"
            ]
        );
        let list = super::super::json::dumps(&Json::Object(list));
        assert!(list.contains("an id not known"), "{list}");
        warnings.extend(plan.warnings);
        warnings.retain(|warning| warning.contains("built.js"));
        assert_eq!(
            warnings,
            [
                "built.js: the scan does not read this file, because it needs too much work. The \
                 JavaScript and TypeScript functions of the worker are `unknown`, and its start \
                 has an `unknown` item. Use a smaller file. If no code of the worker loads it, put it in a folder that \
                 the scan does not read, as `dist/`."
            ]
        );
    }

    // ---- the library worker-clients

    const STATE_INTERFACE: &str = r#"{"worker": "state", "functions": [
        {"id": "state::set"}, {"id": "state::list-keys"}, {"id": "state::list_keys"},
        {"id": "state::on-changed", "private": true}]}"#;

    /// A project with a library: `state` (path://, its interface), `iii-http`
    /// (a package with its interface in `.iii/workers/`), and a caller of each
    /// language that names no other worker in its run.
    fn library_project() -> Tree {
        let tree = Tree::new();
        tree.write(
            "worker-compose.yaml",
            "containers:\n  state:\n    worker: path://./workers/state\n  \
             iii-http:\n    worker: package://http\n    version: \"1\"\n  \
             web:\n    worker: path://./workers/web\n  \
             py:\n    worker: path://./workers/py\n  \
             gow:\n    worker: path://./workers/gow\n",
        )
        .write(
            "workers/state/iii.worker.yaml",
            "name: state\nlanguage: rust\ndeploy: binary\nbin: state\n",
        )
        .write("workers/state/Cargo.toml", "")
        .write("workers/state/interface.json", STATE_INTERFACE)
        .write(
            ".iii/workers/iii-http/interface.json",
            r#"{"functions": [{"id": "http::webhook-listener::status"}]}"#,
        )
        .write(
            "workers/web/iii.worker.yaml",
            "name: web\nlanguage: javascript\nscripts:\n  start: node worker.js\n",
        )
        .write(
            "workers/py/iii.worker.yaml",
            "name: py\nlanguage: python\nscripts:\n  start: python w.py\n",
        )
        .write(
            "workers/gow/iii.worker.yaml",
            "name: gow\nlanguage: go\ndeploy: binary\nbin: gow\n",
        )
        .write("workers/gow/go.mod", "module gow\n")
        .write("worker-clients/javascript/index.js", "// iii:generated\n");
        for worker in ["state", "web", "py", "gow"] {
            tree.write(&format!("workers/{worker}/cases.json"), CASES);
        }
        tree
    }

    fn library_target(tree: &Tree, worker: &str) -> Target {
        let compose =
            tree.compose(&fs::read_to_string(tree.path("worker-compose.yaml")).expect("read"));
        read_target(
            &format!("workers/{worker}"),
            &compose.base_dir,
            Some(&compose),
        )
        .expect(worker)
    }

    fn path(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn the_bindings_have_each_worker_of_the_library() {
        let tree = library_project();
        let web = library_target(&tree, "web");
        assert_eq!(web.members.len(), 1, "web names no other worker");
        let bindings = web.bindings(&IndexMap::new());
        // `state::list-keys` and `state::list_keys` are both `state.listKeys`: neither is known.
        assert_eq!(
            bindings,
            Bindings::from([
                (
                    path(&["http", "webhookListener", "status"]),
                    "http::webhook-listener::status".to_string()
                ),
                (path(&["state", "set"]), "state::set".to_string()),
            ])
        );
        let py = library_target(&tree, "py").bindings(&IndexMap::new());
        assert_eq!(
            py.names
                .get(&path(&["state", "set_async"]))
                .map(String::as_str),
            Some("state::set")
        );
        assert_eq!(
            py.names.get(&path(&["state", "set"])).map(String::as_str),
            Some("state::set")
        );
        assert_eq!(
            py.names
                .get(&path(&["http", "webhook_listener", "status_async"]))
                .map(String::as_str),
            Some("http::webhook-listener::status")
        );
        assert!(py.packages.is_empty());
        let go = library_target(&tree, "gow").bindings(&IndexMap::new());
        assert_eq!(
            go.packages,
            BTreeMap::from([
                (
                    "iii-http".to_string(),
                    BTreeMap::from([(
                        "WebhookListenerStatus".to_string(),
                        "http::webhook-listener::status".to_string()
                    )])
                ),
                // `ListKeys` is of two ids.
                (
                    "state".to_string(),
                    BTreeMap::from([("Set".to_string(), "state::set".to_string())])
                ),
            ])
        );
        // The demo names of Go are the names of each part.
        assert_eq!(
            go.names.get(&path(&["State", "Set"])).map(String::as_str),
            Some("state::set")
        );
        // No folder `worker-clients`: no library, and `web` needs no worker.
        fs::remove_dir_all(tree.path("worker-clients")).expect("remove");
        let web = library_target(&tree, "web");
        assert_eq!(web.library, None);
        assert_eq!(web.bindings(&IndexMap::new()), Bindings::default());
    }

    /// The compose file is in a folder of the worker: the names have `/` on each host.
    #[test]
    fn the_names_of_the_generated_files_have_slashes() {
        let tree = Tree::new();
        let compose = "containers:\n  web:\n    worker: path://..\n";
        tree.write("app/worker-compose.yaml", compose)
            .write("app/worker-clients/javascript/a.js", "// iii:generated\n")
            .write("iii.worker.yaml", &format!("name: web\n{NODE}"))
            .write("worker.ts", "")
            .write("cases.json", CASES);
        let compose = ComposeFile::load(tree.path("app/worker-compose.yaml")).expect("compose");
        let target = read_target("..", &compose.base_dir, Some(&compose)).expect("the worker");
        let plan = target.plan(&[], &IndexMap::new()).expect("plan");
        let name = "app/worker-clients/javascript/a.js".to_string();
        assert_eq!(plan.generated, [name].into());
    }

    /// The coverage names a file of the library by its place in the VM, also when
    /// `worker-clients` is a link on the host. A worker in `workers/<w>` has the library out of
    /// its folder.
    #[cfg(unix)]
    #[test]
    fn the_generated_files_of_a_worker_have_the_names_of_the_vm() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let mark = "// iii:generated\n";
        for (link, library) in [(false, "worker-clients"), (true, "shared/clients")] {
            let tree = Tree::new();
            tree.write(
                "worker-compose.yaml",
                "containers:\n  web:\n    worker: path://.\n  \
                 other:\n    worker: path://./workers/other\n",
            )
            .write(&format!("{library}/javascript/a.js"), mark);
            for folder in ["", "workers/other/"] {
                tree.write(
                    &format!("{folder}iii.worker.yaml"),
                    "name: w\nlanguage: javascript\nscripts:\n  start: node w.js\n",
                )
                .write(&format!("{folder}w.js"), "")
                .write(&format!("{folder}gen.js"), mark)
                .write(&format!("{folder}cases.json"), CASES);
            }
            if link {
                symlink(library, tree.path("worker-clients")).expect("a link");
            }
            // The scan does not read a test: the check does not need it.
            tree.write("a.test.ts", "");
            let closed = fs::Permissions::from_mode(0o000);
            fs::set_permissions(tree.path("a.test.ts"), closed).expect("close the file");
            let compose =
                tree.compose(&fs::read_to_string(tree.path("worker-compose.yaml")).expect("read"));
            let generated = |path: &str| {
                let target = read_target(path, &compose.base_dir, Some(&compose)).expect(path);
                assert!(target.library.is_some(), "{path}");
                target.plan(&[], &IndexMap::new()).expect("plan").generated
            };
            let web = generated(".");
            assert!(web.contains("gen.js") && !web.contains("w.js"));
            assert!(web.contains("worker-clients/javascript/a.js"), "{link}");
            assert_eq!(generated("workers/other"), ["gen.js".to_string()].into());
        }
    }

    /// The library is read again with the interfaces of the run: an
    /// interface that changed during the fetch gives its new hash.
    #[test]
    fn the_library_is_read_again_with_the_interfaces() {
        let tree = library_project();
        let compose =
            tree.compose(&fs::read_to_string(tree.path("worker-compose.yaml")).expect("read"));
        let mut web = library_target(&tree, "web");
        let sha = |target: &Target| {
            let library = target.library.as_ref().expect("a library");
            library
                .workers
                .iter()
                .find(|w| w.name == "state")
                .map(|w| w.sha256.clone())
        };
        let before = sha(&web);
        tree.write("workers/state/interface.json", r#"{"functions": []}"#);
        web.read_library(Some(&compose));
        assert_ne!(sha(&web), before);
        // A target with no compose entry has none.
        let mut alone = library_target(&tree, "web");
        alone.compose = None;
        alone.library = None;
        alone.read_library(Some(&compose));
        assert_eq!(alone.library, None);
    }

    /// Python reads a name in NFKC: the names are compared in NFKC before a
    /// name of two ids is left out. The id stays the one of the interface.
    #[test]
    fn python_names_are_unique_in_nfkc() {
        let tree = library_project();
        let interface = |ids: &[&str]| {
            let functions: Vec<String> = ids
                .iter()
                .map(|id| format!(r#"{{"id": "{id}"}}"#))
                .collect();
            serde_json::from_str::<Json>(&format!(r#"{{"functions": [{}]}}"#, functions.join(", ")))
                .ok()
                .and_then(|value| value.as_obj().cloned())
                .expect("an interface")
        };
        let interfaces = IndexMap::from([(
            "other".to_string(),
            interface(&[
                "state::ﬁnd-key",
                "state::ﬁnd_key",
                "state::find_key",
                "ｓｔａｔｅ::get",
            ]),
        )]);
        let py = library_target(&tree, "py").bindings(&interfaces);
        for name in ["find_key", "ﬁnd_key"] {
            assert_eq!(py.names.get(&path(&["state", name])), None, "{name}");
        }
        assert_eq!(
            py.names.get(&path(&["state", "get"])).map(String::as_str),
            Some("ｓｔａｔｅ::get")
        );
        // Another language reads the names as they are.
        let web = library_target(&tree, "web").bindings(&interfaces);
        assert_eq!(
            web.names
                .get(&path(&["state", "findKey"]))
                .map(String::as_str),
            Some("state::find_key")
        );
    }

    #[test]
    fn a_library_file_older_than_the_interface_of_a_called_worker_is_a_warning() {
        let tree = library_project();
        let header = |interface: &str, sha: &str| {
            format!(
                "// iii:generated by fx::generate. Do not edit.\n// from {interface} sha256:{sha}\n"
            )
        };
        let old = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            b"an older interface",
        ));
        tree.write(
            "workers/web/worker.js",
            "import { state } from 'worker-clients'\nawait state.set({})\n",
        )
        .write(
            "worker-clients/javascript/state.js",
            &header("workers/state/interface.json", &old),
        )
        .write(
            "worker-clients/javascript/iii-http.js",
            &header(".iii/workers/iii-http/interface.json", &old),
        );
        let web = library_target(&tree, "web");
        let reads = web.reads(&IndexMap::new()).expect("reads");
        assert_eq!(reads[0].scan.calls.len(), 1);
        let plan = web.plan(&reads, &IndexMap::new()).expect("plan");
        // `iii-http` is older too, and `web` does not call it.
        assert_eq!(
            plan.warnings,
            [
                "worker-clients/javascript/state.js is older than workers/state/interface.json. \
                 `iii call fx::generate target=javascript worker=state` makes it again."
            ]
        );
        let now = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            STATE_INTERFACE.as_bytes(),
        ));
        tree.write(
            "worker-clients/javascript/state.js",
            &header("workers/state/interface.json", &now),
        );
        let web = library_target(&tree, "web");
        let plan = web.plan(&reads, &IndexMap::new()).expect("plan");
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }
}
