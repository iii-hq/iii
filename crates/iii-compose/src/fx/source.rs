// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `source` of `interface.json`: each file that the interface of a worker
//! depends on, with its hash. A change to one of them makes the file stale.
//!
//! ```text
//! the code                 the files that the scan reads (no tests, no bindings)
//! the manifests            iii.worker.yaml, cases.json, Cargo.toml, package.json, ...
//! the settings             of the JavaScript and Python code, beside it or above it in the
//!                          worker folder: `tsconfig.json`, `ui/package.json`
//! the fixtures             the files of each one of cases.json
//! the lockfile             the worker's own, at the top of its folder
//! Rust path dependencies   their code and their Cargo.toml (not their lockfile),
//!                          each one also of a path dependency: `../crates/x/src/lib.rs`
//! Rust workspace roots     the Cargo.toml of each root that a `{ workspace = true }`
//!                          dependency reads (not its lockfile): `../Cargo.toml`
//! Rust modules             the file of a module of that code that the scan does not read:
//!                          of a `#[path]`, or in a folder that the scan skips (`vendor`):
//!                          `../crates/config-client/src/initialization.rs`,
//!                          when it is of the project (see [`super::includes`])
//! Rust includes            the file that `include_str!` or `include_bytes!` of that code
//!                          names by a literal path: `../kits/a.md`
//! Go, JavaScript, Python   the code that the scan reads of each local dependency, and
//! local dependencies       its manifest and its settings: `../lib/index.ts`,
//!                          `../lib/package.json`
//! ```
//!
//! [`build_closure`] is the other list of this module: each host file that the
//! build of a Rust worker reads, for its upload to the builder VM.
//!
//! A key is a path from the worker folder. A local dependency of Go,
//! JavaScript or Python that the scan reads has its code and its manifest in
//! `source` (`../lib/index.ts`, `../lib/package.json`); one that the scan
//! cannot read is a warning (see `iii_fx_scan::local_dependency_files`). A path
//! dependency on a package of the library `worker-clients` (its manifest has
//! the `iii:generated` mark) is not in `source` and gives no warning: the
//! library is made from the interfaces of other workers, not from this one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use iii_fx_coverage::Tool;
use sha2::{Digest, Sha256};

use super::build::source_files;
use super::clients::generated_package;
use super::error::FxError;
use super::fixtures;
use super::gate::{Gate, of_the_host, read_text};
use super::includes::{Included, Refused, git_ignores, included, output, project_rule};
use super::json::{Json, Obj};
use super::placed;
use super::run::{Plan, RunResult};

/// The files at the top of a worker folder that its interface depends on:
/// the manifest of iii, the cases, and the manifest and the lockfile of each
/// language.
pub const FILES: [&str; 22] = [
    "iii.worker.yaml",
    "cases.json",
    "Cargo.toml",
    "Cargo.lock",
    "go.mod",
    "go.sum",
    "go.work",
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "pyproject.toml",
    "requirements.txt",
    "setup.cfg",
    "Pipfile",
    "Pipfile.lock",
    "uv.lock",
    "poetry.lock",
    "pdm.lock",
];

/// The tables of a `Cargo.toml` whose path dependencies go into the build:
/// not `dev-dependencies`, which only the tests use.
const CARGO_TABLES: [&str; 3] = ["dependencies", "build-dependencies", "build_dependencies"];

/// The tables of the `Cargo.toml` of a worker whose path dependencies its
/// build reads: cargo resolves the `dev-dependencies` of a workspace member
/// too, so their folders must be there.
const BUILD_TABLES: [&str; 5] = [
    "dependencies",
    "build-dependencies",
    "build_dependencies",
    "dev-dependencies",
    "dev_dependencies",
];

/// The files of cargo and rustup that the build reads in the worker folder and
/// in each folder above it.
const CONFIG_FILES: [&str; 4] = [
    ".cargo/config",
    ".cargo/config.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// The `source` of the worker in `folder` (a canonical path), in the order of
/// the path parts, and the warnings of its local path dependencies.
pub fn source_of(folder: &Path) -> Result<(Obj, Vec<String>), FxError> {
    let mut files = code(folder, folder)?;
    let names = files.iter().map(|(name, _)| name.as_str());
    let settings =
        iii_fx_scan::setting_files(folder, names.filter(|name| !name.starts_with("../")));
    files.extend(settings);
    files.extend(top_files(folder, "", &FILES)?);
    files.extend(fixture_files(folder));
    let mut seen = BTreeSet::from([folder.to_path_buf()]);
    let mut roots = BTreeSet::new();
    for dependency in path_dependencies(folder, &mut seen, &mut roots)? {
        files.extend(code(folder, &dependency)?);
        let prefix = prefix_of(folder, &dependency);
        files.extend(top_files(&dependency, &prefix, &["Cargo.toml"])?);
    }
    // A workspace gives the version and the features of a dependency too.
    for root in &roots {
        files.extend(top_files(root, &prefix_of(folder, root), &["Cargo.toml"])?);
    }
    // The local dependencies of Go, JavaScript and Python: their code and manifests.
    let (local, warnings) = iii_fx_scan::local_dependency_files(folder).map_err(|error| {
        let error = unquoted(&format!("{error:#}"));
        bad(format!(
            "the local dependencies of {}: {error}",
            folder.display()
        ))
    })?;
    let warnings = warnings.iter().map(|text| unquoted(text)).collect();
    files.extend(local);
    files.sort_by(|(a, _), (b, _)| a.split('/').cmp(b.split('/')));
    files.dedup_by(|(a, _), (b, _)| a == b);
    let source = files
        .into_iter()
        .map(|(name, hash)| (name, Json::String(hash)))
        .collect();
    Ok((source, warnings))
}

/// The real files of the [`source_of`] of the worker in `folder`: the scan opens
/// no other file for a `#[path]`. None when `source` cannot be made: the
/// functions that need such a file are then `unknown`.
pub fn admitted(folder: &Path) -> BTreeSet<PathBuf> {
    let folder = fs::canonicalize(folder).unwrap_or_default();
    let (source, _) = source_of(&folder).unwrap_or_default();
    let real = |name: &String| fs::canonicalize(folder.join(name)).ok();
    source.keys().filter_map(real).collect()
}

/// The code of the package in `dir` (the worker folder `folder`, or a path
/// dependency), each file keyed from `folder`: see [`package_code`].
fn code(folder: &Path, dir: &Path) -> Result<Vec<(String, String)>, FxError> {
    let prefix = prefix_of(folder, dir);
    let code = package_code(dir, false)?;
    let mut files: Vec<(String, String)> = code
        .listed
        .into_iter()
        .map(|(name, hash)| (format!("{prefix}{name}"), hash))
        .collect();
    let modules = code.modules.into_iter().map(|(_, canonical)| canonical);
    for file in modules.chain(code.included.files) {
        let bytes =
            fs::read(&file).map_err(|e| bad(format!("cannot read {}: {e}", file.display())))?;
        files.push((relative(folder, &file), digest(&bytes)));
    }
    Ok(files)
}

/// The files of a package that its interface depends on: the one list of `source`
/// and of the upload.
struct PackageCode {
    /// The files that the scan reads, by their names in the package, with their hashes.
    listed: Vec<(String, String)>,
    /// The Rust modules that it does not list: the path that rustc opens, and the canonical one.
    modules: Vec<(PathBuf, PathBuf)>,
    /// What the Rust files of the two include.
    included: Included,
}

fn package_code(dir: &Path, upload: bool) -> Result<PackageCode, FxError> {
    let failed = |error: &dyn std::fmt::Display| {
        let error = unquoted(&format!("{error:#}"));
        bad(format!("the source of {}: {error}", dir.display()))
    };
    let package = fs::canonicalize(dir).map_err(|error| failed(&error))?;
    let mut listed = iii_fx_scan::source_files(dir).map_err(|error| failed(&error))?;
    let roots = crate_roots(dir)?;
    let mut modules =
        iii_fx_scan::path_modules_declared(dir, &roots).map_err(|error| failed(&error))?;
    let mut refused = Vec::new();
    listed.retain(|(name, _)| match fs::canonicalize(dir.join(name)) {
        // A link out of the package. One that git ignores is of this host: no ERROR.
        Ok(real) if !real.starts_with(&package) => {
            let link = package.join(name);
            let of_project = of_project(&package, &link, &real, upload, &mut refused);
            if let Some(one) = refused.last_mut().filter(|_| !of_project) {
                one.literal = name.clone();
                one.error = !git_ignores(&package, &link);
            }
            of_project
        }
        _ => true,
    });
    modules.retain(|(at, real)| of_project(&package, at, real, upload, &mut refused));
    let names = listed.iter().map(|(name, _)| name);
    let mut rust: Vec<PathBuf> = names
        .filter(|name| name.ends_with(".rs"))
        .map(|name| dir.join(name))
        .collect();
    rust.extend(modules.iter().map(|(declared, _)| declared.clone()));
    let mut included = included(&package, &rust, upload)?;
    included.refused.extend(refused);
    Ok(PackageCode {
        listed,
        modules,
        included,
    })
}

/// Whether the upload may have `real`, which a `#[path]`, the manifest or a link of `package`
/// names as `path` ([`project_rule`]). If not, `refused` gets it, as an ERROR.
fn of_project(
    package: &Path,
    path: &Path,
    real: &Path,
    upload: bool,
    refused: &mut Vec<Refused>,
) -> bool {
    let why = project_rule(package, path, real, upload);
    if let Some(why) = why {
        refused.push(refusal(package, real, why));
        return false;
    }
    true
}

/// The ERROR of `real`, a file or a folder that `package` names.
fn refusal(package: &Path, real: &Path, why: String) -> Refused {
    Refused {
        literal: relative(package, real),
        path: real.to_path_buf(),
        why,
        error: true,
    }
}

/// The crate roots that the `Cargo.toml` of `dir` names: `package.build`,
/// `lib.path`, and the `path` of each `[[bin]]`. Cargo finds the others.
fn crate_roots(dir: &Path) -> Result<Vec<String>, FxError> {
    let manifest = dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let table = read_toml(&manifest)?;
    fn path(target: &toml::Value) -> Option<&str> {
        target.get("path").and_then(toml::Value::as_str)
    }
    let build = table
        .get("package")
        .and_then(|p| p.get("build"))
        .and_then(toml::Value::as_str);
    let lib = table.get("lib").and_then(path);
    let bins = table
        .get("bin")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(path);
    Ok(build
        .into_iter()
        .chain(lib)
        .chain(bins)
        .map(str::to_string)
        .collect())
}

/// Each of `names` that is a file at the top of `folder`, with its hash.
fn top_files(
    folder: &Path,
    prefix: &str,
    names: &[&str],
) -> Result<Vec<(String, String)>, FxError> {
    let mut out = Vec::new();
    for name in names {
        let path = folder.join(name);
        if !path.is_file() {
            continue;
        }
        let bytes =
            fs::read(&path).map_err(|e| bad(format!("cannot read {}: {e}", path.display())))?;
        out.push((format!("{prefix}{name}"), digest(&bytes)));
    }
    Ok(out)
}

/// The runs of `cases.json`, first the one of the file itself.
fn runs_of(folder: &Path) -> Vec<Obj> {
    let file: Obj = read_text(&folder.join("cases.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let more = file.get("runs").and_then(Json::as_array);
    let more = more.into_iter().flatten().filter_map(Json::as_obj);
    let more: Vec<Obj> = more.cloned().collect();
    std::iter::once(file).chain(more).collect()
}

/// The fixtures of the run that the check can use.
fn fixtures_of(folder: &Path, run: &Obj) -> Vec<fixtures::Fixture> {
    let mut read = fixtures::fixtures(run.get("fixtures"), &[]).unwrap_or_default();
    read.retain_mut(|one| fixtures::read_files(folder, std::slice::from_mut(one)).is_ok());
    read
}

/// Whether a run of `cases.json` has a test database, so its cases can show a table.
pub(super) fn has_database(folder: &Path) -> bool {
    let is_database = |one: &fixtures::Fixture| matches!(one, fixtures::Fixture::Postgres(_));
    let mut runs = runs_of(folder).into_iter();
    runs.any(|run| fixtures_of(folder, &run).iter().any(is_database))
}

/// The files that each run of `cases.json` names, for its fixtures or for the VM of the worker: the
/// grades depend on them. One that the check refuses is not here, and its run says why.
pub(super) fn fixture_files(folder: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for run in runs_of(folder) {
        out.extend(fixtures::files_of(&fixtures_of(folder, &run)));
        let mut files = placed::of_run(run.get("files"), &[]).unwrap_or_default();
        if placed::read_of_run(folder, "", &mut files).is_ok() {
            out.extend(placed::in_source(&files));
        }
    }
    out
}

/// `to` from `from`, two canonical folders: `../crates/x`. With no common
/// root (two Windows volumes), `to` as an absolute path, with no `\\?\`.
pub(crate) fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<Component> = from.components().collect();
    let parts: Vec<Component> = to.components().collect();
    relative_parts(
        &from,
        &parts,
        |part| matches!(part, Component::Prefix(_) | Component::RootDir),
        |part| part.as_os_str().to_string_lossy().into_owned(),
    )
    .unwrap_or_else(|| absolute_shown(&to.to_string_lossy()))
}

/// [`relative`] on the parts of two paths. None when `to` has a root and
/// shares no part with `from`: no relative path goes there.
fn relative_parts<T: PartialEq>(
    from: &[T],
    to: &[T],
    rooted: impl Fn(&T) -> bool,
    name: impl Fn(&T) -> String,
) -> Option<String> {
    let common = from.iter().zip(to).take_while(|(a, b)| a == b).count();
    if common == 0 && to.first().is_some_and(&rooted) {
        return None;
    }
    let parts: Vec<String> = std::iter::repeat_n("..".to_string(), from.len() - common)
        .chain(to[common..].iter().map(name))
        .collect();
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

/// An absolute path as a person or a shell uses it: a canonical Windows path
/// with no `\\?\` (`\\?\C:\lib` is `C:\lib`, `\\?\UNC\host\share` is `\\host\share`).
fn absolute_shown(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// The prefix of the keys of the files in `dir`: `../crates/x/`, or none for `folder`.
fn prefix_of(folder: &Path, dir: &Path) -> String {
    match relative(folder, dir).as_str() {
        "." => String::new(),
        path => format!("{path}/"),
    }
}

pub(crate) fn read_toml(path: &Path) -> Result<toml::Table, FxError> {
    let text = read_text(path).map_err(|e| bad(format!("cannot read {}: {e}", path.display())))?;
    toml_table(path, &text).map_err(bad)
}

/// The message `text` of the scan, with no line of the file: a TOML error quotes the line, and
/// the file can be a link to one that did not pass the gate.
pub(crate) fn unquoted(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_string()
}

/// The table in `text`, of the file `path`. The error does not quote the text.
pub(crate) fn toml_table(path: &Path, text: &str) -> Result<toml::Table, String> {
    text.parse::<toml::Table>().map_err(|error| {
        let at = error.span().map_or(0, |span| span.start);
        let line = 1 + text.bytes().take(at).filter(|byte| *byte == b'\n').count();
        let (path, message) = (path.display(), error.message());
        format!("{path} is not TOML: line {line}: {message}")
    })
}

/// The folders of the Rust path dependencies of the crate in `folder`, of its
/// [`patched`] crates, and of theirs in turn, each once (`seen`), as canonical
/// paths. `roots` gets the root of each workspace that a `{ workspace = true }`
/// dependency or a patch reads.
fn path_dependencies(
    folder: &Path,
    seen: &mut BTreeSet<PathBuf>,
    roots: &mut BTreeSet<PathBuf>,
) -> Result<Vec<PathBuf>, FxError> {
    let mut links = BTreeSet::new();
    let mut crates = path_crates(folder, folder, seen, roots, &mut links, &CARGO_TABLES, None)?;
    let mut refused = Vec::new(); // the build gives the ERROR
    crates.extend(patched(
        folder,
        seen,
        roots,
        &mut links,
        false,
        &mut refused,
    )?);
    Ok(crates
        .into_iter()
        .map(|(_, crate_folder)| crate_folder)
        .collect())
}

/// Where cargo reads the path `declared` of a manifest in `from`: joined with
/// no `.` or `..`, as cargo does, and not through the links of the host.
fn cargo_join(from: &Path, declared: &str) -> PathBuf {
    lexical(&from.join(declared))
}

/// `path` with no `.` and with each `..` taken out with the name before it.
pub(crate) fn lexical(path: &Path) -> PathBuf {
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

/// A link of the host on the way to a place that cargo reads (a path through
/// `alias -> real/m`): the builder VM gets it as it is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Symlink {
    /// The link, in its canonical folder.
    pub path: PathBuf,
    /// What the link has: a relative or an absolute path.
    pub target: PathBuf,
}

/// The upload of a Rust worker to the builder VM: each file at its host path.
#[derive(Clone, Debug, Default)]
pub struct BuildClosure {
    /// Each host file that the build reads, in its canonical folder, sorted.
    /// A link to a file is a file.
    pub files: Vec<PathBuf>,
    /// What may go to the VM: each one of `files`.
    pub gate: Gate,
    /// The links of the host on the way to them.
    pub links: Vec<Symlink>,
    /// The files that the project names, and that it leaves out.
    pub refused: Vec<Refused>,
}

/// The most links on the way to one place, as in Linux.
const MOST_LINKS: usize = 40;

/// The canonical path of the folder `path`, in the form of [`fs::canonicalize`], and each link
/// on the way to it in `links`: a link is followed from the folder that has it, a `..` from
/// the real folder, as the kernel does.
fn follow(path: &Path, links: &mut BTreeSet<Symlink>) -> std::io::Result<PathBuf> {
    fn walk(
        mut real: PathBuf,
        path: &Path,
        links: &mut BTreeSet<Symlink>,
        hops: &mut usize,
    ) -> std::io::Result<PathBuf> {
        for part in path.components() {
            match part {
                Component::Prefix(_) | Component::RootDir => real.push(part.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    real.pop();
                }
                Component::Normal(name) => {
                    let next = real.join(name);
                    if !fs::symlink_metadata(&next)?.file_type().is_symlink() {
                        real = next;
                        continue;
                    }
                    *hops += 1;
                    if *hops > MOST_LINKS {
                        return Err(std::io::Error::other("too many levels of links"));
                    }
                    let target = fs::read_link(&next)?;
                    links.insert(Symlink {
                        path: next,
                        target: target.clone(),
                    });
                    real = walk(real, &target, links, hops)?;
                }
            }
        }
        Ok(real)
    }
    fs::canonicalize(walk(PathBuf::new(), path, links, &mut 0)?)
}

/// The workspace of a build: its root, and the folders that its `exclude` names.
struct Workspace {
    root: PathBuf,
    exclude: Vec<PathBuf>,
}

impl Workspace {
    /// Cargo makes a path dependency in the root a member: it resolves its
    /// dev-dependencies too.
    fn has(&self, place: &Path) -> bool {
        place.starts_with(&self.root) && !self.exclude.iter().any(|out| place.starts_with(out))
    }
}

/// [`path_dependencies`] of the dependency `tables` of `folder`, and of
/// [`CARGO_TABLES`] below it (of [`BUILD_TABLES`] for a member of the
/// workspace of the `build`): where cargo reads each one ([`cargo_join`]),
/// and its canonical folder. `place`: where cargo reads `folder`; `links`
/// gets the links of the host on the way to each place. In a `build`, a
/// package of the library `worker-clients` is in the list too.
fn path_crates(
    folder: &Path,
    place: &Path,
    seen: &mut BTreeSet<PathBuf>,
    roots: &mut BTreeSet<PathBuf>,
    links: &mut BTreeSet<Symlink>,
    keys: &[&str],
    build: Option<&Workspace>,
) -> Result<Vec<(PathBuf, PathBuf)>, FxError> {
    let library = build.is_some();
    let manifest = folder.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let table = read_toml(&manifest)?;
    let mut tables: Vec<&toml::Table> = keys
        .iter()
        .filter_map(|key| table.get(*key).and_then(toml::Value::as_table))
        .collect();
    let targets = table.get("target").and_then(toml::Value::as_table);
    for target in targets.into_iter().flat_map(|t| t.values()) {
        tables.extend(
            keys.iter()
                .filter_map(|key| target.get(*key).and_then(toml::Value::as_table)),
        );
    }
    // Read once, at the first `{ workspace = true }`.
    let mut workspace: Option<Option<(PathBuf, toml::Table)>> = None;
    let mut out = Vec::new();
    for (name, spec) in tables.into_iter().flatten() {
        let Some(spec) = spec.as_table() else {
            continue; // a version
        };
        // The place that the path is from, as cargo reads it: the workspace
        // root is the first one above the place of the crate.
        let (from, declared) = match spec.get("path").and_then(toml::Value::as_str) {
            Some(path) => (place.to_path_buf(), path),
            None if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                if workspace.is_none() {
                    workspace = Some(workspace_root(place, &table)?);
                }
                let Some(Some((root, root_table))) = &workspace else {
                    continue;
                };
                roots.insert(root.clone());
                match workspace_path(root_table, name) {
                    Some(path) => (root.clone(), path),
                    None => continue,
                }
            }
            None => continue,
        };
        let at = cargo_join(&from, declared);
        let dependency = follow(&at, links).map_err(|e| {
            bad(format!(
                "the path dependency `{name}` of {}: {}: {e}",
                manifest.display(),
                at.display()
            ))
        })?;
        if !library && generated_package(&dependency) {
            continue;
        }
        if !seen.insert(dependency.clone()) {
            continue;
        }
        let tables: &[&str] = match build {
            Some(build) if build.has(&at) => &BUILD_TABLES,
            _ => &CARGO_TABLES,
        };
        let more = path_crates(&dependency, &at, seen, roots, links, tables, build)?;
        out.push((at, dependency));
        out.extend(more);
    }
    Ok(out)
}

/// The path crates of the `[patch]` tables that the build of the crate in `folder` reads,
/// the ones of its workspace root, as [`path_crates`] gives them: no registry has their code.
/// A crate out of that root has the rule of [`project_rule`]: `refused` gets another one.
fn patched(
    folder: &Path,
    seen: &mut BTreeSet<PathBuf>,
    roots: &mut BTreeSet<PathBuf>,
    links: &mut BTreeSet<Symlink>,
    upload: bool,
    refused: &mut Vec<Refused>,
) -> Result<Vec<(PathBuf, PathBuf)>, FxError> {
    let manifest = folder.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let table = read_toml(&manifest)?;
    let (root, table) = workspace_root(folder, &table)?.unwrap_or((folder.to_path_buf(), table));
    let registries = table.get("patch").and_then(toml::Value::as_table);
    let crates = registries
        .into_iter()
        .flat_map(|registries| registries.values());
    let mut out = Vec::new();
    for (name, spec) in crates.filter_map(toml::Value::as_table).flatten() {
        let Some(declared) = spec.get("path").and_then(toml::Value::as_str) else {
            continue; // from git
        };
        let at = cargo_join(&root, declared);
        let failed = |e: std::io::Error| {
            let manifest = root.join("Cargo.toml");
            let (manifest, at) = (manifest.display(), at.display());
            bad(format!("the patch `{name}` of {manifest}: {at}: {e}"))
        };
        let mut on_the_way = BTreeSet::new();
        let real = follow(&at, &mut on_the_way).map_err(failed)?;
        let package = fs::canonicalize(&root).map_err(failed)?;
        roots.insert(root.clone());
        if !real.starts_with(&package) && !of_project(&package, &at, &real, upload, refused) {
            continue;
        }
        links.extend(on_the_way);
        if !seen.insert(real.clone()) {
            continue;
        }
        // A patch is no member: cargo does not read its dev-dependencies.
        let more = path_crates(&real, &at, seen, roots, links, &CARGO_TABLES, None)?;
        out.push((at, real));
        out.extend(more);
    }
    Ok(out)
}

/// The host files that the build of the Rust worker in `folder` (a canonical
/// path) reads, sorted, and the links of the host on the way to them: the
/// upload to the builder VM, where each one is at its host path. So cargo
/// reads the same paths as on the host.
///
/// ```text
/// folders   the worker folder; the folder of its workspace and each member of
///           it; each Rust path dependency of them, a package of the library
///           `worker-clients` too, and the dev-dependencies of each member (a
///           path dependency in the root too); each path crate of a `[patch]`
///           ([`patched`]); a target folder of them through
///           a link ([`target_folders`]): each file of them, as `source_files`
///           lists it
/// roots     the Cargo.toml of the workspace root of each path dependency
/// #[path]   each module file that a `#[path]` of their code names, at the
///           path that rustc opens
/// includes  each file that their code includes by a literal path ([`included`])
/// config    .cargo/config(.toml) and rust-toolchain(.toml) of `folder` and of
///           each folder above it
/// not       the config of `cargo_home` (the build in the VM has its own)
/// links     each link of the host on the way to a member, a dependency, a
///           workspace root, a target folder or a file, from where cargo or
///           rustc reads it; not another link to a folder (`data -> ...`)
/// ```
///
/// A module, a target of a manifest or a link that leaves its package has the rule of
/// [`project_rule`]: the build runs `build.rs` with an open network, so no file that is not of
/// the project goes into the upload.
///
/// A path that is not UTF-8 is refused: the VM gets its files by name.
pub fn build_closure(folder: &Path, cargo_home: Option<&Path>) -> Result<BuildClosure, FxError> {
    let manifest = read_toml(&folder.join("Cargo.toml"))?;
    let unread = |dir: &Path, error: &dyn std::fmt::Display| {
        bad(format!("the build files of {}: {error:#}", dir.display()))
    };
    let mut gate = Gate::of(folder).map_err(|error| unread(folder, &error))?;
    let mut refused = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    let mut links = BTreeSet::new();
    // A member of a workspace: cargo loads each member of it, and its lockfile.
    let mut members = vec![(folder.to_path_buf(), folder.to_path_buf())];
    let mut seen = BTreeSet::from([folder.to_path_buf()]);
    let mut workspace = None;
    if let Some((root, root_table)) = workspace_root(folder, &manifest)? {
        let own = Workspace {
            root: root.clone(),
            exclude: excluded(&root, &root_table),
        };
        let all = workspace_members(&root, &root_table);
        if root != folder {
            let mut known: Vec<PathBuf> = all.iter().map(|(_, member)| member.clone()).collect();
            if !known.iter().any(|member| member == folder) {
                known.extend(implicit_members(&own, &all)?);
            }
            match gate.workspace(&root, &known) {
                Ok(()) => folders.push(root.clone()),
                Err(why) => refused.push(refusal(folder, &root, why)),
            }
        }
        workspace = Some(own);
        for (place, member) in all {
            // Also a refused one: a path dependency does not bring it back.
            if !seen.insert(member.clone()) {
                continue;
            }
            if let Err(why) = gate.member(&member) {
                refused.push(refusal(folder, &member, why));
                continue;
            }
            follow(&place, &mut links)
                .map_err(|e| bad(format!("the member {}: {e}", place.display())))?;
            if !member.starts_with(&root) {
                folders.push(member.clone());
            }
            members.push((place, member));
        }
    }
    let mut roots = BTreeSet::new();
    let mut crates = Vec::new();
    for (place, member) in &members {
        crates.extend(path_crates(
            member,
            place,
            &mut seen,
            &mut roots,
            &mut links,
            &BUILD_TABLES,
            // With no workspace, the worker is its own.
            Some(workspace.as_ref().unwrap_or(&Workspace {
                root: folder.to_path_buf(),
                exclude: Vec::new(),
            })),
        )?);
    }
    crates.extend(patched(
        folder,
        &mut seen,
        &mut roots,
        &mut links,
        true,
        &mut refused,
    )?);
    // A path dependency reads the fields that it inherits from its workspace.
    for (place, dependency) in &crates {
        let table = read_toml(&dependency.join("Cargo.toml"))?;
        if let Some((root, _)) = workspace_root(place, &table)?
            && root != *place
        {
            roots.insert(root);
        }
    }
    for (_, dependency) in crates {
        let known = gate.dependency(&dependency);
        known.map_err(|error| unread(&dependency, &error))?;
        folders.push(dependency);
    }
    // Each package: a member in the root too.
    let mut packages = folders.clone();
    for (_, member) in &members {
        if !packages.contains(member) {
            packages.push(member.clone());
        }
    }
    // The files of the upload that the gate passed, each in its real folder.
    let mut files = BTreeSet::new();
    // The folders that a link of a package reaches.
    let mut linked = BTreeSet::new();
    for dir in &packages {
        let code = package_code(dir, true)?;
        let package = fs::canonicalize(dir).map_err(|error| unread(dir, &error))?;
        // Where rustc opens it: the links on the way go into the upload, and
        // a module folder through a link is uploaded whole (`include_str!`).
        for (declared, module) in code.modules {
            let mut on_the_way = BTreeSet::new();
            let parent = declared.parent().unwrap_or(dir);
            let real = follow(parent, &mut on_the_way).map_err(|error| unread(dir, &error))?;
            if !on_the_way.is_empty() {
                if !of_project(&package, parent, &real, true, &mut refused) {
                    continue;
                }
                links.extend(on_the_way);
                linked.insert((package.clone(), real.clone()));
            }
            let Some(name) = declared.file_name() else {
                continue;
            };
            let file = real.join(name);
            match gate.pass(&package, &file) {
                Ok(()) => drop(files.insert(file)),
                Err(why) => refused.push(refusal(&package, &module, why)),
            }
        }
        for file in code.included.files {
            match gate.pass(&package, &file) {
                Ok(()) => drop(files.insert(file)),
                Err(why) => refused.push(refusal(&package, &file, why)),
            }
        }
        refused.extend(code.included.refused);
    }
    // A target folder through a link (`src -> ../shared-src`): the link, and
    // the folder that it reaches.
    for dir in &packages {
        for target in target_folders(dir)? {
            if fs::symlink_metadata(&target).is_err() {
                continue;
            }
            let mut on_the_way = BTreeSet::new();
            let real = follow(&target, &mut on_the_way).map_err(|error| unread(dir, &error))?;
            let package = fs::canonicalize(dir).map_err(|error| unread(dir, &error))?;
            if !on_the_way.is_empty() && of_project(&package, &target, &real, true, &mut refused) {
                links.extend(on_the_way);
                linked.insert((package, real));
            }
        }
    }
    let mut walked = BTreeSet::new();
    for dir in &folders {
        walked.insert(fs::canonicalize(dir).map_err(|error| unread(dir, &error))?);
    }
    for dir in &walked {
        let found = gate.walk(dir, false, None, &mut refused);
        files.extend(found.map_err(|error| unread(dir, &error))?);
    }
    // A linked folder is no package: each file of it has the rule of the project.
    for (package, dir) in &linked {
        for file in source_files(dir).map_err(|error| unread(dir, &error))? {
            match gate.pass(package, &file) {
                Ok(()) => drop(files.insert(file)),
                Err(why) => refused.push(Refused {
                    error: false,
                    ..refusal(package, &file, why)
                }),
            }
        }
    }
    for root in &roots {
        let failed = |error| unread(root, &error);
        let manifest = follow(root, &mut links).map_err(failed)?.join("Cargo.toml");
        match gate.pass_manifest(&manifest) {
            Ok(()) => drop(files.insert(manifest)),
            Err(why) => refused.push(refusal(folder, &manifest, why)),
        }
    }
    // Not the config of the cargo home of the host.
    let home = cargo_home.map(|home| fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()));
    let of_home = |file: &Path| {
        let config = file.ends_with("config") || file.ends_with("config.toml");
        config && home.as_deref() == file.parent()
    };
    for file in config_files(folder) {
        let mut on_the_way = BTreeSet::new();
        let dir = file.parent().unwrap_or(folder);
        let real = follow(dir, &mut on_the_way).map_err(|error| unread(dir, &error))?;
        let at = real.join(file.file_name().unwrap_or_default());
        if of_home(&at) {
            continue;
        }
        match gate.pass_config(&file, &at) {
            Ok(()) => {
                files.insert(at);
                links.extend(on_the_way);
            }
            Err(why) => {
                let real = fs::canonicalize(&file).map_err(|error| unread(&file, &error))?;
                let error = !of_the_host(folder, &file) && !git_ignores(dir, &file);
                refused.push(Refused {
                    literal: relative(folder, &file),
                    error,
                    ..refusal(folder, &real, why)
                });
            }
        }
    }
    // An ERROR says that the upload does not have the file: also not by another way.
    refused.sort();
    refused.dedup();
    let errors: BTreeSet<&Path> = refused
        .iter()
        .filter(|one| one.error)
        .map(|one| one.path.as_path())
        .collect();
    files.retain(|file| {
        let real = fs::canonicalize(file).ok();
        !of_home(file) && !real.is_some_and(|real| errors.contains(real.as_path()))
    });
    let names = files
        .iter()
        .chain(links.iter().flat_map(|link| [&link.path, &link.target]));
    if let Some(path) = names.into_iter().find(|path| path.to_str().is_none()) {
        return Err(bad(format!(
            "{} has a name that is not UTF-8: the builder VM gets each file by its name.",
            path.display()
        )));
    }
    Ok(BuildClosure {
        files: files.into_iter().collect(),
        gate,
        links: links.into_iter().collect(),
        refused,
    })
}

/// The most files that an ERROR of the build names.
const NAMED: usize = 5;

/// The ERROR of a build of the Rust worker in `folder` that read a file of the project that
/// its `source` does not have: a change of that file does not make `interface.json` stale.
/// It does not go into `source`, because the comparison at the start runs no build.
///
/// `reads` has the paths that rustc wrote in its `.d` files, from the folder where it runs,
/// the root of the workspace. Not an ERROR: a file that is not on the host (the build made
/// it), the output of a build in a `dist` folder of the worker or of a path dependency, a
/// file with the `iii:generated` mark, the library `worker-clients`, and a crate of
/// `cargo vendor` ([`Vendored`]).
pub(crate) fn unlisted(
    folder: &Path,
    reads: &[PathBuf],
    source: &Obj,
    refused: &[Refused],
) -> Result<Option<String>, FxError> {
    let manifest = read_toml(&folder.join("Cargo.toml"))?;
    let root = workspace_root(folder, &manifest)?.map_or(folder.to_path_buf(), |(root, _)| root);
    let mut seen = BTreeSet::from([folder.to_path_buf()]);
    let mut packages = path_dependencies(folder, &mut seen, &mut BTreeSet::new())?;
    packages.push(folder.to_path_buf());
    let mut vendored = Vendored::new(&root);
    let mut found = BTreeSet::new();
    let mut advice = [None; 2];
    for read in reads {
        let read = root.join(read);
        let (Some(name), Ok(real)) = (read.file_name(), fs::canonicalize(&read)) else {
            continue;
        };
        // A link to a file has the key of the link.
        let parent = read.parent().and_then(|dir| fs::canonicalize(dir).ok());
        let file = parent.map_or(real.clone(), |dir| dir.join(name));
        let listed = |path: &Path| source.contains_key(&relative(folder, path));
        if listed(&file)
            || listed(&real)
            || packages.iter().any(|package| output(package, &file))
            || file.ancestors().skip(1).any(generated_package)
            || marked(&file)
            || vendored.has(&file)
        {
            continue;
        }
        match file.extension().and_then(|extension| extension.to_str()) {
            Some("rs") => advice[1] = Some(" Make Rust code a module (`mod`)."),
            // Of a C compiler that a `build.rs` runs, with `-MP`.
            Some("h" | "hh" | "hpp" | "hxx" | "inc" | "c" | "cc" | "cpp" | "cxx" | "m" | "S") => {}
            _ => advice[0] = Some(INCLUDE_ADVICE),
        }
        let why = refused.iter().find(|one| one.path == file);
        let why = why.map_or(String::new(), |one| format!(" ({})", one.why));
        found.insert(format!("{}{why}", relative(folder, &file)));
    }
    if found.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "the build reads files that `source` does not have, so a change of them does not make \
         interface.json stale: {}.{}",
        named(found),
        advice.into_iter().flatten().collect::<String>()
    )))
}

/// The suffixes of data that a loader gives to node as code, such as `export default "<text>"`.
const DATA: [&str; 8] = [
    ".json", ".sql", ".graphql", ".gql", ".txt", ".md", ".yaml", ".yml",
];

/// The ERROR of the files of the worker that ran and that the scan did not read: a suffix that
/// it does not know, a folder of tests, a link. The scan gives no function a line of such a
/// file, so a line that did not run says nothing by itself. The names are of the VM: the host
/// opens no file by them.
///
/// Not an ERROR: a file whose lines all ran at the start, with no line in a case; code that is
/// not of the worker, which the docs name (a folder as `dist` and `vendor`, a hidden name); a
/// file of the generator; a file of data ([`DATA`]). A Rust build has [`unlisted`].
pub(crate) fn not_scanned(plan: &Plan, source: &Obj, run: &RunResult) -> Option<String> {
    let tool = plan.tool.filter(|tool| *tool != Tool::Llvm)?;
    // With no case, only the start ran.
    let files = run.coverage.as_ref().map_or(&run.start.files, |c| &c.files);
    let others = |file: &str| {
        let mut parts = file.split('/');
        DATA.iter().any(|suffix| file.ends_with(suffix))
            || parts.any(|part| part.starts_with('.') || iii_fx_scan::third_party(part))
    };
    let in_a_case = |file: &str| {
        let mut cases = run.functions.values().map(|function| &function.lines);
        cases.any(|lines| lines.get(file).is_some_and(|lines| !lines.is_empty()))
    };
    let mut found = BTreeSet::new();
    for (file, total) in files {
        let whole = !total.unknown() && total.not_run.is_empty() && total.partly.is_empty();
        // Python lists the files that nothing imported too, as the tests.
        let ran = total.unknown() || total.ran > 0 || !total.partly.is_empty();
        let loaded = tool != Tool::CoveragePy || ran;
        let own = !source.contains_key(file) && !others(file) && !plan.generated.contains(file);
        if own && loaded && !(whole && !in_a_case(file)) {
            found.insert(file.clone());
        }
    }
    (!found.is_empty()).then(|| {
        format!(
            "the worker ran code that the scan does not read, so a call or an effect of it can be \
             missing: {}. The scan reads a file with a suffix of its language (`.ts`, `.py`, `.go`) \
             that is not of tests, and a `.tsx` or `.jsx` file that code of the package of \
             the worker imports.",
            named(found)
        )
    })
}

const INCLUDE_ADVICE: &str =
    " Give `include_str!` or `include_bytes!` a literal path (`\"../kits/a.md\"`).";

/// The crates of `cargo vendor` that the `Cargo.lock` of a build pins: cargo compares the sum
/// of the crate in `.cargo-checksum.json` with the one of the lockfile.
struct Vendored {
    /// The name, the version and the sum of each crate of a registry.
    lock: BTreeSet<[String; 3]>,
    /// Each folder of a crate, and whether it is pinned.
    known: BTreeMap<PathBuf, bool>,
}

impl Vendored {
    fn new(root: &Path) -> Self {
        let lock = read_toml(&root.join("Cargo.lock")).unwrap_or_default();
        let crates = lock.get("package").and_then(toml::Value::as_array);
        let pins = crates.into_iter().flatten().filter_map(|one| {
            let text = |key| one.get(key).and_then(toml::Value::as_str);
            Some([text("name")?, text("version")?, text("checksum")?].map(str::to_string))
        });
        Vendored {
            lock: pins.collect(),
            known: BTreeMap::new(),
        }
    }

    fn has(&mut self, file: &Path) -> bool {
        let sums = |dir: &Path| dir.join(".cargo-checksum.json");
        let Some(dir) = file.ancestors().skip(1).find(|dir| sums(dir).is_file()) else {
            return false;
        };
        if let Some(pinned) = self.known.get(dir) {
            return *pinned;
        }
        let pin = || {
            let sums: Json = serde_json::from_slice(&fs::read(sums(dir)).ok()?).ok()?;
            let table = read_toml(&dir.join("Cargo.toml")).ok()?;
            let text = |key| table.get("package")?.get(key)?.as_str();
            Some(
                [
                    text("name")?,
                    text("version")?,
                    sums.get("package")?.as_str()?,
                ]
                .map(str::to_string),
            )
        };
        let pinned = pin().is_some_and(|pin| self.lock.contains(&pin));
        self.known.insert(dir.to_path_buf(), pinned);
        pinned
    }
}

/// The ERROR of the files that a `#[path]`, the manifest or a link names and that the upload
/// leaves out, also when the build does not read them.
pub(crate) fn not_uploaded(folder: &Path, refused: &[Refused]) -> Option<String> {
    let errors = refused.iter().filter(|one| one.error);
    let found: BTreeSet<String> = errors
        .map(|one| format!("{} ({})", relative(folder, &one.path), one.why))
        .collect();
    (!found.is_empty()).then(|| {
        format!(
            "a `#[path]`, a Cargo.toml, or a link names a file that the upload leaves \
             out: {}.",
            named(found)
        )
    })
}

/// The text of the links and the files of the worker in `folder` that its upload leaves out.
pub(crate) fn links_not_uploaded<'a>(
    folder: &Path,
    refused: impl IntoIterator<Item = &'a Refused>,
) -> Option<String> {
    let mut what = "the upload leaves out";
    let mut found = BTreeSet::new();
    for one in refused {
        let target = relative(folder, &one.path);
        let mut text = one.literal.clone();
        if text != target {
            what = "a link goes to a place that the upload leaves out";
            text = format!("{text} -> {target}");
        }
        found.insert(format!("{text} ({})", one.why));
    }
    (!found.is_empty()).then(|| format!("{what}: {}.", named(found)))
}

/// The first [`NAMED`] of `found`, and how many more there are.
fn named(found: BTreeSet<String>) -> String {
    let more = found.len().saturating_sub(NAMED);
    let mut names: Vec<String> = found.into_iter().take(NAMED).collect();
    if more > 0 {
        names.push(format!("and {more} more"));
    }
    one_line(&names.join(", "))
}

/// `text` with each control character as its escape: a name can have a line break.
pub(crate) fn one_line(text: &str) -> String {
    let shown = |c: char| match c.is_control() {
        true => c.escape_default().to_string(),
        false => c.to_string(),
    };
    text.chars().map(shown).collect()
}

/// Whether the text of `file` starts with the mark of the generator, as the scan reads it.
fn marked(file: &Path) -> bool {
    fs::read(file).is_ok_and(|code| iii_fx_scan::generated(&code))
}

/// The folders of the targets of the package in `dir` that the compiler
/// reads, from `dir`: `src`, the folder of each `path` of `[lib]`, `[[bin]]`,
/// `[[example]]`, `[[test]]`, `[[bench]]`, and of the build script.
fn target_folders(dir: &Path) -> Result<Vec<PathBuf>, FxError> {
    let manifest = dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let table = read_toml(&manifest)?;
    fn path(target: &toml::Value) -> Option<&str> {
        target.get("path").and_then(toml::Value::as_str)
    }
    let lists = ["bin", "example", "test", "bench"]
        .into_iter()
        .filter_map(|key| table.get(key).and_then(toml::Value::as_array))
        .flatten();
    let build = table
        .get("package")
        .and_then(|p| p.get("build"))
        .and_then(toml::Value::as_str);
    let files = table
        .get("lib")
        .and_then(path)
        .into_iter()
        .chain(lists.filter_map(path));
    let mut folders = vec![dir.join("src")];
    for file in files.chain(build) {
        if let Some(parent) = Path::new(file).parent()
            && parent != Path::new("")
        {
            folders.push(dir.join(parent));
        }
    }
    folders.dedup();
    Ok(folders)
}

/// The folders that the `exclude` of the workspace in `root` names.
fn excluded(root: &Path, table: &toml::Table) -> Vec<PathBuf> {
    table
        .get("workspace")
        .and_then(|w| w.get("exclude"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(|path| lexical(&root.join(path)))
        .collect()
}

/// The [`CONFIG_FILES`] of `folder` and of each folder above it.
fn config_files(folder: &Path) -> Vec<PathBuf> {
    folder
        .ancestors()
        .flat_map(|dir| CONFIG_FILES.map(|name| dir.join(name)))
        .filter(|file| file.is_file())
        .collect()
}

/// The members of the workspace in `root` (its manifest is `table`), each
/// with a `Cargo.toml`: where cargo reads it, and its canonical folder. The
/// root when it has a `[package]`, and each folder of `members` that
/// `exclude` does not name. A `members` entry may have `*` and `?` in its
/// names (one folder each).
fn workspace_members(root: &Path, table: &toml::Table) -> Vec<(PathBuf, PathBuf)> {
    let list = |key: &str| -> Vec<&str> {
        table
            .get("workspace")
            .and_then(|w| w.get(key))
            .and_then(toml::Value::as_array)
            .map(|items| items.iter().filter_map(toml::Value::as_str).collect())
            .unwrap_or_default()
    };
    let exclude = excluded(root, table);
    let mut members: Vec<(PathBuf, PathBuf)> = Vec::new();
    if table.contains_key("package") {
        members.push((root.to_path_buf(), root.to_path_buf()));
    }
    for pattern in list("members") {
        for dir in matching_folders(root, pattern) {
            let place = lexical(&dir);
            if exclude.iter().any(|out| place.starts_with(out)) {
                continue;
            }
            if place.join("Cargo.toml").is_file()
                && let Ok(dir) = fs::canonicalize(&place)
                && !members.iter().any(|(_, known)| *known == dir)
            {
                members.push((place, dir));
            }
        }
    }
    members
}

/// The members of the workspace that its manifest does not list: cargo makes each path
/// dependency of one of its `members` a member too, when it is in the workspace.
fn implicit_members(
    workspace: &Workspace,
    members: &[(PathBuf, PathBuf)],
) -> Result<Vec<PathBuf>, FxError> {
    let mut seen = members.iter().map(|(_, member)| member.clone()).collect();
    let mut found = Vec::new();
    for (place, member) in members {
        found.extend(path_crates(
            member,
            place,
            &mut seen,
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
            &BUILD_TABLES,
            Some(workspace),
        )?);
    }
    found.retain(|(place, _)| workspace.has(place));
    Ok(found.into_iter().map(|(_, member)| member).collect())
}

/// The folders under `root` that the path `pattern` names: a name with `*`
/// or `?` matches each folder of that name.
fn matching_folders(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut found = vec![root.to_path_buf()];
    for component in Path::new(pattern).components() {
        // A drive or a `/` takes the place of the root, as in `Path::join`.
        let part = component.as_os_str().to_string_lossy();
        if !matches!(component, Component::Normal(_)) || !part.contains(['*', '?']) {
            found = found
                .into_iter()
                .map(|dir| dir.join(component.as_os_str()))
                .collect();
            continue;
        }
        let mut next = Vec::new();
        for dir in found {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut names: Vec<PathBuf> = entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .filter(|entry| wildcard(&part, &entry.file_name().to_string_lossy()))
                .map(|entry| entry.path())
                .collect();
            names.sort();
            next.extend(names);
        }
        found = next;
    }
    found
}

/// `name` matches `pattern`: `*` is any text, `?` one character.
fn wildcard(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n, mut star, mut mark) = (0, 0, None, 0);
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = n;
            p += 1;
        } else if let Some(at) = star {
            p = at + 1;
            mark += 1;
            n = mark;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// The root of the workspace of the crate in `folder` (its manifest is
/// `table`), with the root's manifest: the crate itself when it has
/// `[workspace]`, else the folder of `package.workspace`, else the first
/// folder above with `[workspace]` whose `exclude` does not have the crate.
/// None: the crate is in no workspace.
pub(crate) fn workspace_root(
    folder: &Path,
    table: &toml::Table,
) -> Result<Option<(PathBuf, toml::Table)>, FxError> {
    if table.contains_key("workspace") {
        return Ok(Some((folder.to_path_buf(), table.clone())));
    }
    let named = table
        .get("package")
        .and_then(|p| p.get("workspace"))
        .and_then(toml::Value::as_str);
    if let Some(named) = named {
        let manifest = folder.join("Cargo.toml");
        // Cargo joins it with no `.` or `..`, from the place of the crate.
        let root = cargo_join(folder, named);
        fs::canonicalize(&root).map_err(|e| {
            bad(format!(
                "the workspace `{named}` of {}: {e}",
                manifest.display()
            ))
        })?;
        let root_table = read_toml(&root.join("Cargo.toml"))?;
        if !root_table.contains_key("workspace") {
            return Err(bad(format!(
                "the workspace `{named}` of {}: {} has no [workspace].",
                manifest.display(),
                root.join("Cargo.toml").display()
            )));
        }
        return Ok(Some((root, root_table)));
    }
    let mut above = folder.parent();
    while let Some(dir) = above {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            let root_table = read_toml(&manifest)?;
            let excluded = || excluded(dir, &root_table);
            if root_table.contains_key("workspace")
                && !excluded().iter().any(|out| folder.starts_with(out))
            {
                return Ok(Some((dir.to_path_buf(), root_table)));
            }
        }
        above = dir.parent();
    }
    Ok(None)
}

/// The path that a workspace root manifest gives to the dependency `name`
/// (`[workspace.dependencies]`), as written, or None: a version.
fn workspace_path<'a>(table: &'a toml::Table, name: &str) -> Option<&'a str> {
    table
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(|d| d.get(name))
        .and_then(|d| d.get("path"))
        .and_then(toml::Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new() -> Self {
            Tree(tempfile::tempdir().expect("a temp folder"))
        }

        /// A project with a repository: a link and a `#[path]` can leave their package.
        fn repository() -> Self {
            let tree = Tree::new();
            tree.write(".git/HEAD", "");
            tree
        }

        fn path(&self, relative: &str) -> PathBuf {
            fs::canonicalize(self.0.path())
                .expect("canonical")
                .join(relative)
        }

        fn write(&self, relative: &str, text: &str) -> &Self {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
            self
        }
    }

    fn keys(source: &Obj) -> Vec<&str> {
        source.keys().map(String::as_str).collect()
    }

    /// The layout of the workers repository: a worker and its path crates.
    fn workers() -> Tree {
        let tree = Tree::new();
        tree.write(
            "state/Cargo.toml",
            "[workspace]\n[package]\nname = \"state\"\n\
             [dependencies]\npaths = { path = \"../crates/worker-paths\" }\nserde = \"1\"\n\
             [dependencies.ui]\npath = \"../crates/console-ui\"\n\
             [dev-dependencies]\ntesting = { path = \"../crates/testing\" }\n\
             [target.'cfg(unix)'.build-dependencies]\nbuilder = { path = \"../crates/builder\" }\n",
        )
        .write("state/Cargo.lock", "lock")
        .write("state/iii.worker.yaml", "name: state\n")
        .write("state/cases.json", "{}")
        .write("state/build.rs", "fn main() {}\n")
        .write("state/src/main.rs", "fn main() {}\n")
        .write("state/tests/it.rs", "fn t() {}\n")
        .write("state/ui/package.json", "{}")
        .write("state/README.md", "")
        .write("crates/worker-paths/Cargo.toml", "[package]\nname = \"paths\"\n")
        .write("crates/worker-paths/Cargo.lock", "lock")
        .write("crates/worker-paths/src/lib.rs", "pub fn p() {}\n")
        .write(
            "crates/console-ui/Cargo.toml",
            "[package]\nname = \"ui\"\n[dependencies]\npaths = { path = \"../worker-paths\" }\n\
             shared = { workspace = true }\n[workspace.dependencies]\nshared = { path = \"../shared\" }\n",
        )
        .write("crates/console-ui/src/lib.rs", "pub fn u() {}\n")
        .write("crates/console-ui/tests/ui.rs", "fn t() {}\n")
        .write("crates/shared/Cargo.toml", "[package]\nname = \"shared\"\n")
        .write("crates/shared/src/lib.rs", "pub fn s() {}\n")
        .write("crates/builder/Cargo.toml", "[package]\nname = \"builder\"\n")
        .write("crates/builder/src/lib.rs", "pub fn b() {}\n")
        .write("crates/testing/Cargo.toml", "[package]\nname = \"testing\"\n")
        .write("crates/testing/src/lib.rs", "pub fn t() {}\n");
        tree
    }

    #[test]
    fn the_source_of_a_rust_worker_has_its_path_crates_and_its_own_lockfile() {
        let tree = workers();
        let (source, warnings) = source_of(&tree.path("state")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "../crates/builder/Cargo.toml",
                "../crates/builder/src/lib.rs",
                "../crates/console-ui/Cargo.toml",
                "../crates/console-ui/src/lib.rs",
                "../crates/shared/Cargo.toml",
                "../crates/shared/src/lib.rs",
                "../crates/worker-paths/Cargo.toml",
                "../crates/worker-paths/src/lib.rs",
                "Cargo.lock",
                "Cargo.toml",
                "build.rs",
                "cases.json",
                "iii.worker.yaml",
                "src/main.rs",
            ]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            source["Cargo.lock"],
            Json::from("sha256:0c030586945fe504b604ecc2e875c38ede400cd5cd73da9730302162e6b02c6f")
        );
        // A path crate that is gone fails, with its name.
        tree.write(
            "state/Cargo.toml",
            "[package]\nname = \"state\"\n[dependencies]\ngone = { path = \"../gone\" }\n",
        );
        let error = source_of(&tree.path("state")).expect_err("gone");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(
            error.to_string().contains("the path dependency `gone`"),
            "{error}"
        );
    }

    /// Without it, `verify=true` relinks a file whose grades come from other tables and rows.
    #[test]
    fn the_files_of_each_run_are_in_the_source() {
        let tree = Tree::new();
        let runs = r#"{"cases": [], "files": {"/tmp/x": "./t/x.bin", "/tmp/again": "t/x.bin"},
                       "runs": [{"name": "a", "cases": [], "files": {"/tmp/x": "t/y.bin"}}]}"#;
        tree.write("w/index.js", "")
            .write("w/cases.json", runs)
            .write("w/t/x.bin", "x")
            .write("w/t/y.bin", "y")
            .write("w/t/z.bin", "no run names it");
        let source = || source_of(&tree.path("w")).expect("source").0;
        let first = source();
        let names = ["cases.json", "index.js", "t/x.bin", "t/y.bin"];
        assert_eq!(keys(&first), names);
        assert_eq!(first["t/x.bin"], Json::String(digest(b"x")));
        tree.write("w/t/y.bin", "yy");
        assert_ne!(source(), first, "`verify` sees the change");
    }

    #[test]
    fn the_setup_file_of_a_fixture_is_in_the_source() {
        let cases = |setup: &str| {
            format!(
                r#"{{"cases": [], "fixtures": [{{"type": "postgres", "host": "pg", "port": 5432,
                    "database": "shop", "setup": "{setup}"}}]}}"#
            )
        };
        let tree = Tree::new();
        tree.write("w/index.js", "")
            .write("w/cases.json", &cases("./cases/orders.sql"))
            .write("w/cases/orders.sql", "create table orders ();")
            .write("w/cases/other.sql", "")
            .write("out.sql", "");
        let source = || source_of(&tree.path("w")).expect("source").0;
        let first = source();
        assert_eq!(keys(&first), ["cases/orders.sql", "cases.json", "index.js"]);
        assert_eq!(
            first["cases/orders.sql"],
            Json::String(digest(b"create table orders ();"))
        );
        tree.write("w/cases/orders.sql", "create table orders (id int);");
        assert_ne!(source()["cases/orders.sql"], first["cases/orders.sql"]);
        // The one of another run too.
        let more = cases("cases/other.sql").replacen('{', "{\"name\": \"b\", ", 1);
        let runs = format!(r#"{{"cases": [], "runs": [{{"name": "a", "cases": []}}, {more}]}}"#);
        tree.write("w/cases.json", &runs);
        assert_eq!(
            keys(&source()),
            ["cases/other.sql", "cases.json", "index.js"]
        );
        // The run refuses these: the folder still has a source.
        for file in [cases("no.sql"), cases("../out.sql"), "{".to_string()] {
            tree.write("w/cases.json", &file);
            assert_eq!(keys(&source()), ["cases.json", "index.js"], "{file}");
        }
    }

    /// The scan opens the file of a `#[path]` only when `source` has it: a file of
    /// the project. For another one, the function whose field the file can set is
    /// unread, and no text of the file is in the result.
    #[test]
    fn the_scan_opens_only_the_path_modules_of_the_source() {
        let main = |path: &str| {
            format!(
                "#[path = \"{path}\"]\nmod shared;\nstruct R {{ f: Box<dyn Fn(In) -> Out> }}\n\
                 impl R {{ fn run(&self, x: In) -> Out {{ (self.f)(x) }} }}\n\
                 fn save(x: In) -> Out {{ iii.trigger(\"state::set\", x) }}\n\
                 fn main() {{ let r = R {{ f: Box::new(save) }}; \
                 iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| r.run(x))); }}\n"
            )
        };
        let tree = Tree::new();
        tree.write("repo/.git/HEAD", "")
            .write("repo/.gitignore", "*.local.rs\n")
            .write("repo/w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("repo/shared/init.rs", "fn secret_name() {}\n")
            .write("repo/shared/host.local.rs", "fn secret_name() {}\n")
            .write("repo/shared/.env.rs", "fn secret_name() {}\n")
            .write("out/init.rs", "fn secret_name() {}\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(tree.path("out/init.rs"), tree.path("repo/shared/link.rs"))
            .expect("link");
        let cases = [
            ("../../shared/init.rs", true),
            ("../../shared/host.local.rs", false),
            ("../../shared/.env.rs", false),
            ("../../../out/init.rs", false),
            #[cfg(unix)]
            ("../../shared/link.rs", false),
            ("../../shared", false),
            ("../../shared/gone.rs", false),
        ];
        for (path, of_project) in cases {
            tree.write("repo/w/src/main.rs", &main(path));
            let folder = tree.path("repo/w");
            let (source, _) = source_of(&folder).expect("source");
            let has = keys(&source).iter().any(|key| key.starts_with("../"));
            assert_eq!(has, of_project, "{path}: {:?}", keys(&source));
            let scan = iii_fx_scan::scan_with_modules(&folder, None, Some("w"), &admitted(&folder))
                .expect("the scan");
            assert_eq!(
                scan.unread.is_empty(),
                of_project,
                "{path}: {:?}",
                scan.unread
            );
            let text = serde_json::to_string(&scan).expect("JSON");
            assert!(!text.contains("secret_name"), "{path}: {text}");
        }
    }

    #[test]
    fn a_rust_path_module_out_of_the_folder_is_in_the_source() {
        let tree = Tree::new();
        // As `config-client` in the workers of iii-hq/workers.
        tree.write(
            "state/Cargo.toml",
            "[package]\nname = \"state\"\n[dependencies]\npaths = { path = \"../crates/paths\" }\n",
        )
        .write("state/src/main.rs", "mod configuration;\nfn main() {}\n")
        .write(
            "state/src/configuration.rs",
            "#[path = \"../../crates/config-client/src/initialization.rs\"]\nmod initialization;\n",
        )
        .write(
            "crates/config-client/src/initialization.rs",
            "pub fn ensure() {}\n",
        )
        .write("crates/paths/Cargo.toml", "[package]\nname = \"paths\"\n")
        .write(
            "crates/paths/src/lib.rs",
            "#[path = \"../../shared/x.rs\"]\nmod x;\n",
        )
        .write("crates/shared/x.rs", "pub fn x() {}\n");
        let (source, _) = source_of(&tree.path("state")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "../crates/config-client/src/initialization.rs",
                "../crates/paths/Cargo.toml",
                "../crates/paths/src/lib.rs",
                "../crates/shared/x.rs",
                "Cargo.toml",
                "src/configuration.rs",
                "src/main.rs",
            ]
        );
        assert_eq!(
            source["../crates/config-client/src/initialization.rs"],
            Json::String(digest(b"pub fn ensure() {}\n"))
        );
    }

    #[test]
    fn a_crate_root_of_cargo_toml_keeps_its_inline_modules_beside_it() {
        let tree = Tree::new();
        tree.write(
            "w/Cargo.toml",
            "[package]\nname = \"w\"\nbuild = \"tools/make.rs\"\n\
             [lib]\npath = \"src/entry.rs\"\n[[bin]]\nname = \"w\"\npath = \"./cmd/run.rs\"\n",
        )
        .write(
            "w/src/entry.rs",
            "mod vendor {\n    #[path = \"x.rs\"]\n    mod x;\n}\n",
        )
        .write(
            "w/cmd/run.rs",
            "mod vendor {\n    #[path = \"y.rs\"]\n    mod y;\n}\nfn main() {}\n",
        )
        .write(
            "w/tools/make.rs",
            "mod vendor {\n    #[path = \"z.rs\"]\n    mod z;\n}\nfn main() {}\n",
        )
        .write("w/src/vendor/x.rs", "pub fn x() {}\n")
        .write("w/cmd/vendor/y.rs", "pub fn y() {}\n")
        .write("w/tools/vendor/z.rs", "pub fn z() {}\n");
        let (source, _) = source_of(&tree.path("w")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "Cargo.toml",
                "cmd/run.rs",
                "cmd/vendor/y.rs",
                "src/entry.rs",
                "src/vendor/x.rs",
                "tools/make.rs",
                "tools/vendor/z.rs",
            ]
        );
    }

    #[test]
    fn package_workspace_names_the_root_before_the_folders_above() {
        let tree = Tree::new();
        // A workspace above that is not the one of `w`.
        tree.write(
            "Cargo.toml",
            "[workspace]\n[workspace.dependencies]\ndep = { path = \"wrong\" }\n",
        )
        .write("wrong/Cargo.toml", "[package]\nname = \"dep\"\n")
        .write("wrong/src/lib.rs", "pub fn w() {}\n")
        .write(
            "w/Cargo.toml",
            "[package]\nname = \"w\"\nworkspace = \"../ws\"\n[dependencies]\ndep = { workspace = true }\n",
        )
        .write("w/src/main.rs", "fn main() {}\n")
        .write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"../w\"]\n[workspace.dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .write("dep/Cargo.toml", "[package]\nname = \"dep\"\n")
        .write("dep/src/lib.rs", "pub fn d() {}\n");
        let (source, _) = source_of(&tree.path("w")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "../dep/Cargo.toml",
                "../dep/src/lib.rs",
                "../ws/Cargo.toml",
                "Cargo.toml",
                "src/main.rs"
            ]
        );
        // A named folder with no [workspace] fails, with its name.
        tree.write("ws/Cargo.toml", "[package]\nname = \"ws\"\n");
        let error = source_of(&tree.path("w")).expect_err("no workspace");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(
            error.to_string().contains("the workspace `../ws`"),
            "{error}"
        );
    }

    #[test]
    fn the_manifest_of_a_workspace_that_gives_a_dependency_is_in_the_source() {
        let tree = Tree::new();
        let root = "[workspace]\nmembers = [\"w\"]\n\
                    [workspace.dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n";
        tree.write("Cargo.toml", root)
            .write("Cargo.lock", "lock")
            .write(
                "w/Cargo.toml",
                "[package]\nname = \"w\"\n[dependencies]\nserde = { workspace = true }\n",
            )
            .write("w/src/main.rs", "fn main() {}\n");
        let (source, _) = source_of(&tree.path("w")).expect("source");
        // Its manifest, not its lockfile.
        assert_eq!(
            keys(&source),
            ["../Cargo.toml", "Cargo.toml", "src/main.rs"]
        );
        assert_eq!(
            source["../Cargo.toml"],
            Json::String(digest(root.as_bytes()))
        );
    }

    #[test]
    fn the_source_is_in_the_order_of_python_paths() {
        let tree = Tree::new();
        tree.write("w/src/fx.rs", "fn a() {}\n")
            .write("w/src/fx/mod.rs", "fn b() {}\n")
            .write("w/src/fx-x.rs", "fn c() {}\n")
            .write("w/README.md", "");
        let (source, _) = source_of(&tree.path("w")).expect("source");
        assert_eq!(keys(&source), ["src/fx/mod.rs", "src/fx-x.rs", "src/fx.rs"]);
        assert_eq!(source["src/fx.rs"], Json::String(digest(b"fn a() {}\n")));
    }

    #[test]
    fn relative_paths_go_up_from_the_worker_folder() {
        assert_eq!(
            relative(Path::new("/w/state"), Path::new("/w/crates/x")),
            "../crates/x"
        );
        assert_eq!(
            relative(Path::new("/w/state"), Path::new("/w/state/x")),
            "x"
        );
        assert_eq!(relative(Path::new("/w/state"), Path::new("/w/state")), ".");
    }

    /// The parts of Windows paths, as `Path::components` gives them on Windows.
    fn windows(path: &str) -> Vec<String> {
        let (volume, rest) = path.split_once(r":\").expect("a volume");
        let mut parts = vec![format!("{volume}:"), r"\".to_string()];
        parts.extend(rest.split('\\').map(str::to_string));
        parts
    }

    #[test]
    fn two_windows_volumes_give_an_absolute_path() {
        let rooted = |part: &String| part.starts_with(r"\\") || part == r"\";
        let name = |part: &String| part.clone();
        let library = r"\\?\C:\lib\worker-clients\javascript";
        assert_eq!(
            relative_parts(
                &windows(r"\\?\D:\work\web"),
                &windows(library),
                rooted,
                name
            ),
            None
        );
        assert_eq!(absolute_shown(library), r"C:\lib\worker-clients\javascript");
        assert_eq!(
            absolute_shown(r"\\?\UNC\host\share\lib"),
            r"\\host\share\lib"
        );
        assert_eq!(absolute_shown("/w/lib"), "/w/lib");
        // One volume: a relative path, as on Linux.
        assert_eq!(
            relative_parts(
                &windows(r"\\?\C:\work\web"),
                &windows(library),
                rooted,
                name
            )
            .as_deref(),
            Some("../../lib/worker-clients/javascript")
        );
    }

    #[cfg(windows)]
    #[test]
    fn two_windows_volumes_give_an_absolute_path_on_windows() {
        assert_eq!(
            relative(
                Path::new(r"\\?\D:\work\web"),
                Path::new(r"\\?\C:\lib\worker-clients")
            ),
            r"C:\lib\worker-clients"
        );
    }

    #[test]
    fn a_worker_of_another_language_has_its_manifest_and_lockfile() {
        let tree = Tree::new();
        tree.write("orders/iii.worker.yaml", "")
            .write(
                "orders/package.json",
                r#"{"dependencies": {"iii-sdk": "file:vendor/iii-sdk.tgz"}}"#,
            )
            .write("orders/package-lock.json", "{}")
            .write("orders/tsconfig.json", "{}")
            .write("orders/worker.ts", "export {}\n")
            .write("orders/ui/pnpm-lock.yaml", "");
        let (source, warnings) = source_of(&tree.path("orders")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "iii.worker.yaml",
                "package-lock.json",
                "package.json",
                "tsconfig.json",
                "worker.ts"
            ]
        );
        // A packed dependency is not a folder: its lockfile says what it is.
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A local dependency that the scan cannot read is a warning: here the
    /// worker is in no repository, or the folder is not there.
    /// The parser of the scan quotes the line. A manifest can link to a file that did not pass
    /// the gate, and a warning goes in a report.
    #[cfg(unix)]
    #[test]
    fn a_warning_of_the_scan_does_not_quote_the_manifest() {
        let tree = Tree::repository();
        tree.write("w/main.py", "print(1)\n")
            .write("secret", "TOKEN: TOP-SECRET\n");
        std::os::unix::fs::symlink("../secret", tree.path("w/pyproject.toml")).expect("link");
        let (_, warnings) = source_of(&tree.path("w")).expect("source");
        let [warning] = &warnings[..] else {
            panic!("{warnings:?}");
        };
        assert!(
            warning.ends_with("the scan cannot parse it: TOML parse error at line 1, column 8"),
            "{warning}"
        );
    }

    #[test]
    fn local_dependencies_that_the_scan_cannot_read_are_warnings() {
        let tree = Tree::new();
        tree.write(
            "w/go.mod",
            "module w\n\nreplace a => ../a // a fork\nreplace (\n\tb v1 => ./b\n\tc => c.org/c v1.0.0\n)\n",
        )
        .write("w/package.json", r#"{"dependencies": {"x": "file:../x", "y": "^1", "t": "file:t.tgz"},
                "devDependencies": {"d": "file:../d"}}"#)
        .write("w/requirements.txt", "-e ../lib\nrequests==2 # a comment\n")
        .write("w/pyproject.toml", "[tool.uv.sources]\nk = { path = \"../k\" }\n")
        .write("x/package.json", "{}")
        .write("x/index.js", "export {}\n");
        let (source, warnings) = source_of(&tree.path("w")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "go.mod",
                "package.json",
                "pyproject.toml",
                "requirements.txt"
            ]
        );
        let none = "the worker is in no repository (no `.git` above it).";
        let gone = "its folder is not there.";
        assert_eq!(
            warnings,
            [
                format!(
                    "go.mod:3: `replace` => `../a` is a local dependency that the scan does not read: {gone}"
                ),
                format!(
                    "go.mod:5: `replace` => `./b` is a local dependency that the scan does not read: {gone}"
                ),
                format!(
                    "requirements.txt:1: `-e ../lib` is a local dependency that the scan does not read: {gone}"
                ),
                format!(
                    "package.json:1: `x` (`file:../x`) is a local dependency that the scan does not read: {none}"
                ),
                format!(
                    "pyproject.toml:2: `k` (`../k`) is a local dependency that the scan does not read: {gone}"
                ),
            ]
        );
    }

    /// A local dependency that the scan reads has its code and its manifest
    /// in `source`, and gives no warning.
    #[test]
    fn local_dependencies_that_the_scan_reads_are_in_the_source() {
        let tree = Tree::new();
        tree.write(".git/HEAD", "")
            .write(
                "w/package.json",
                r#"{"dependencies": {"lib": "file:../lib"}}"#,
            )
            .write("w/worker.ts", "export {}\n")
            .write("lib/package.json", r#"{"name": "lib"}"#)
            .write("lib/src/index.ts", "export {}\n")
            .write("lib/src/index.test.ts", "export {}\n")
            .write("lib/README.md", "");
        let (source, warnings) = source_of(&tree.path("w")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "../lib/package.json",
                "../lib/src/index.ts",
                "package.json",
                "worker.ts"
            ]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// The scan decides with these files which modules are packages: a change of one makes
    /// `interface.json` stale. It does not read one above the worker folder.
    #[test]
    fn the_settings_of_the_javascript_code_are_in_the_source() {
        let tree = Tree::repository();
        tree.write("package.json", "{}")
            .write("tsconfig.json", "{}")
            .write("w/ui/src/page.ts", "export {}\n")
            .write("w/ui/tsconfig.json", "{}")
            .write("w/ui/package.json", "{}")
            .write("w/.babelrc", "{}")
            .write("w/docs/package.json", "{}")
            .write("w/engine.config.yaml", "");
        let source = || source_of(&tree.path("w")).expect("source").0;
        let before = source();
        assert_eq!(
            keys(&before),
            [
                ".babelrc",
                "ui/package.json",
                "ui/src/page.ts",
                "ui/tsconfig.json"
            ]
        );
        tree.write("w/.babelrc", "{ }");
        assert_ne!(source(), before);
    }

    /// A project with the library of each language beside its workers.
    fn with_library() -> Tree {
        let tree = Tree::new();
        let mark = "iii:generated by fx::generate. Do not edit.";
        tree.write(
            "worker-clients/rust/Cargo.toml",
            &format!("# {mark}\n[package]\nname = \"worker-clients\"\n"),
        )
        .write("worker-clients/rust/src/lib.rs", "// iii:generated\n")
        .write(
            "worker-clients/javascript/package.json",
            &format!("{{\"//\": \"{mark}\", \"name\": \"worker-clients\"}}"),
        )
        .write(
            "worker-clients/python/pyproject.toml",
            &format!("# {mark}\n[project]\nname = \"worker-clients\"\n"),
        )
        .write(
            "worker-clients/go/go.mod",
            &format!("// {mark}\nmodule worker-clients\n"),
        )
        // A folder of a person beside it, with no mark.
        .write("lib/Cargo.toml", "[package]\nname = \"lib\"\n")
        .write("lib/src/lib.rs", "pub fn l() {}\n")
        .write("lib/package.json", "{}");
        tree
    }

    #[test]
    fn a_rust_path_dependency_on_the_library_is_not_in_the_source() {
        let tree = with_library();
        tree.write(
            "workers/notes/Cargo.toml",
            "[package]\nname = \"notes\"\n[dependencies]\n\
             worker-clients = { path = \"../../worker-clients/rust\" }\n\
             lib = { path = \"../../lib\" }\n",
        )
        .write("workers/notes/src/main.rs", "fn main() {}\n");
        let (source, warnings) = source_of(&tree.path("workers/notes")).expect("source");
        assert_eq!(
            keys(&source),
            [
                "../../lib/Cargo.toml",
                "../../lib/src/lib.rs",
                "Cargo.toml",
                "src/main.rs"
            ]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_local_dependency_on_the_library_gives_no_warning() {
        let tree = with_library();
        tree.write(
            "workers/web/package.json",
            r#"{"dependencies": {"worker-clients": "file:../../worker-clients/javascript",
                "lib": "file:../../lib", "self": "link:../../worker-clients/javascript"}}"#,
        )
        .write(
            "workers/web/requirements.txt",
            "-e ../../worker-clients/python\n../../worker-clients/python\n../../lib\n",
        )
        .write(
            "workers/web/go.mod",
            "module web\n\nreplace worker-clients => ../../worker-clients/go\nreplace lib => ../../lib\n",
        )
        .write(
            "workers/web/pyproject.toml",
            &format!(
                // A literal TOML string: a Windows path has `\`.
                "[project]\ndependencies = ['worker-clients @ file://{}']\n\
                 [tool.uv.sources]\nworker-clients = {{ path = \"../../worker-clients/python\" }}\n",
                tree.path("worker-clients/python").display()
            ),
        );
        let (_, warnings) = source_of(&tree.path("workers/web")).expect("source");
        let none = "the worker is in no repository (no `.git` above it).";
        assert_eq!(
            warnings,
            [
                format!(
                    "go.mod:4: `replace` => `../../lib` is a local dependency that the scan does not read: {none}"
                ),
                format!(
                    "requirements.txt:3: `../../lib` is a local dependency that the scan does not read: {none}"
                ),
                format!(
                    "package.json:2: `lib` (`file:../../lib`) is a local dependency that the scan does not read: {none}"
                ),
            ]
        );
    }

    /// The files of [`build_closure`] under the root of `tree`, from it.
    fn closure(tree: &Tree, folder: &str, cargo_home: Option<&Path>) -> Vec<String> {
        let root = tree.path("");
        build_closure(&tree.path(folder), cargo_home)
            .expect("closure")
            .files
            .into_iter()
            .filter_map(|file| {
                file.strip_prefix(&root)
                    .ok()
                    .map(crate::fx::builder::slash_path)
            })
            .collect()
    }

    #[test]
    fn the_build_closure_has_whole_folders_and_the_config_above() {
        let tree = workers();
        tree.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.97.1\"\n")
            .write(".cargo/config.toml", "[env]\nX = \"1\"\n")
            .write("state/.cargo/config", "[build]\n")
            .write("state/rust-toolchain", "1.97.1\n")
            .write("state/interface.json", "{}")
            .write("state/target/release/state", "")
            .write("crates/console-ui/ui/node_modules/x/index.js", "")
            .write("crates/console-ui/ui/dist/index.html", "")
            .write("crates/console-ui/README.md", "")
            .write("other/src/lib.rs", "pub fn o() {}\n");
        let files = closure(&tree, "state", None);
        assert_eq!(
            files,
            [
                ".cargo/config.toml",
                "crates/builder/Cargo.toml",
                "crates/builder/src/lib.rs",
                "crates/console-ui/Cargo.toml",
                "crates/console-ui/README.md",
                "crates/console-ui/src/lib.rs",
                "crates/console-ui/tests/ui.rs",
                "crates/console-ui/ui/dist/index.html",
                "crates/shared/Cargo.toml",
                "crates/shared/src/lib.rs",
                // A dev-dependency: cargo resolves it for the worker.
                "crates/testing/Cargo.toml",
                "crates/testing/src/lib.rs",
                "crates/worker-paths/Cargo.lock",
                "crates/worker-paths/Cargo.toml",
                "crates/worker-paths/src/lib.rs",
                "rust-toolchain.toml",
                "state/.cargo/config",
                "state/Cargo.lock",
                "state/Cargo.toml",
                "state/README.md",
                "state/build.rs",
                "state/iii.worker.yaml",
                "state/rust-toolchain",
                "state/src/main.rs",
                "state/tests/it.rs",
                "state/ui/package.json",
            ]
        );
        // The config of the host's cargo home is not the build's.
        let files = closure(&tree, "state", Some(&tree.path(".cargo")));
        assert!(
            !files.contains(&".cargo/config.toml".to_string()),
            "{files:?}"
        );
        assert!(
            files.contains(&"rust-toolchain.toml".to_string()),
            "{files:?}"
        );
    }

    #[test]
    fn the_build_closure_has_the_library_and_the_path_modules() {
        let tree = with_library();
        tree.write(".git/HEAD", "");
        tree.write(
            "workers/notes/Cargo.toml",
            "[package]\nname = \"notes\"\n[dependencies]\n\
             worker-clients = { path = \"../../worker-clients/rust\" }\n",
        )
        .write("workers/notes/src/main.rs", "mod configuration;\nfn main() {}\n")
        .write(
            "workers/notes/src/configuration.rs",
            "#[path = \"../../../crates/config-client/src/initialization.rs\"]\nmod initialization;\n",
        )
        .write("crates/config-client/Cargo.toml", "[package]\nname = \"cc\"\n")
        .write(
            "crates/config-client/src/initialization.rs",
            "pub fn ensure() {}\n",
        );
        assert_eq!(
            closure(&tree, "workers/notes", None),
            [
                // One file of the crate: the module, not the crate.
                "crates/config-client/src/initialization.rs",
                "worker-clients/rust/Cargo.toml",
                "worker-clients/rust/src/lib.rs",
                "workers/notes/Cargo.toml",
                "workers/notes/src/configuration.rs",
                "workers/notes/src/main.rs",
            ]
        );
    }

    #[test]
    fn the_build_closure_of_a_workspace_member_has_the_whole_workspace() {
        let tree = Tree::new();
        tree.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"w\", \"other\"]\n\
             [workspace.package]\nversion = \"1.0.0\"\n",
        )
        .write("ws/Cargo.lock", "lock")
        .write(
            "ws/w/Cargo.toml",
            "[package]\nname = \"w\"\nversion.workspace = true\n\
             [dependencies]\ndep = { path = \"../../dep\" }\n",
        )
        .write("ws/w/src/main.rs", "fn main() {}\n")
        .write("ws/other/Cargo.toml", "[package]\nname = \"other\"\n")
        .write("ws/other/src/lib.rs", "pub fn o() {}\n")
        // A path dependency that inherits from its own workspace.
        .write(
            "dep/Cargo.toml",
            "[package]\nname = \"dep\"\nversion.workspace = true\n",
        )
        .write("dep/src/lib.rs", "pub fn d() {}\n")
        .write("Cargo.toml", "[workspace]\nmembers = [\"dep\"]\n")
        .write("README.md", "");
        assert_eq!(
            closure(&tree, "ws/w", None),
            [
                "Cargo.toml",
                "dep/Cargo.toml",
                "dep/src/lib.rs",
                "ws/Cargo.lock",
                "ws/Cargo.toml",
                "ws/other/Cargo.toml",
                "ws/other/src/lib.rs",
                "ws/w/Cargo.toml",
                "ws/w/src/main.rs",
            ]
        );
    }

    #[test]
    fn the_build_closure_has_the_path_dependencies_of_each_member() {
        let tree = Tree::repository();
        tree.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"w\", \"other\", \"tools/*\", \"../far\"]\n\
             exclude = [\"tools/old\"]\n",
        )
        .write("ws/w/Cargo.toml", "[package]\nname = \"w\"\n")
        .write("ws/w/src/main.rs", "fn main() {}\n")
        .write(
            "ws/other/Cargo.toml",
            "[package]\nname = \"other\"\n[dev-dependencies]\next = { path = \"../../ext\" }\n",
        )
        .write(
            "ws/tools/gen/Cargo.toml",
            "[package]\nname = \"gen\"\n[dependencies]\nkit = { path = \"../../../kit\" }\n",
        )
        .write(
            "ws/tools/old/Cargo.toml",
            "[package]\nname = \"old\"\n[dependencies]\ngone = { path = \"../../../gone\" }\n",
        )
        .write("ws/tools/notes.txt", "")
        .write(
            "far/Cargo.toml",
            "[package]\nname = \"far\"\nworkspace = \"../ws\"\n",
        )
        .write("far/src/lib.rs", "")
        .write("ext/Cargo.toml", "[package]\nname = \"ext\"\n")
        .write("ext/src/lib.rs", "")
        .write("kit/Cargo.toml", "[package]\nname = \"kit\"\n")
        .write("unused/Cargo.toml", "[package]\nname = \"unused\"\n");
        let files = closure(&tree, "ws/w", None);
        for file in [
            "ext/Cargo.toml",
            "ext/src/lib.rs",
            "kit/Cargo.toml",
            "far/Cargo.toml",
            "far/src/lib.rs",
            "ws/tools/old/Cargo.toml",
        ] {
            assert!(files.contains(&file.to_string()), "{file}: {files:?}");
        }
        assert!(
            !files.iter().any(|file| file.starts_with("unused")),
            "{files:?}"
        );
    }

    #[test]
    fn a_member_pattern_matches_with_star_and_question_mark() {
        assert!(wildcard("*", "gen"));
        assert!(wildcard("tool?", "tools"));
        assert!(wildcard("*-x*", "a-xb"));
        assert!(wildcard("a*b*c", "aXbYbc"));
        assert!(!wildcard("a*", "ba"));
        assert!(!wildcard("tool?", "tool"));
    }

    #[cfg(unix)]
    #[test]
    fn the_build_closure_keeps_the_links_and_the_absolute_paths_of_the_host() {
        let tree = Tree::new();
        let abs = tree.path("abs/lib");
        tree.write(
            "w/Cargo.toml",
            &format!(
                "[package]\nname = \"w\"\n[dependencies]\n\
                 alias = {{ path = \"../alias\" }}\nabs = {{ path = \"{}\" }}\n",
                abs.display()
            ),
        )
        .write("w/src/main.rs", "fn main() {}\n")
        .write("real/lib/Cargo.toml", "[package]\nname = \"alias\"\n")
        .write("real/lib/src/lib.rs", "")
        .write(
            "abs/Cargo.toml",
            "[workspace]\n[workspace.package]\nversion = \"1.0.0\"\n",
        )
        // An absolute crate with a relative path dependency.
        .write(
            "abs/lib/Cargo.toml",
            "[package]\nname = \"abs\"\nversion.workspace = true\n\
             [dependencies]\nchild = { path = \"../child\" }\n",
        )
        .write("abs/lib/src/lib.rs", "")
        .write("abs/child/Cargo.toml", "[package]\nname = \"child\"\n")
        .write("abs/child/src/lib.rs", "");
        std::os::unix::fs::symlink("real/lib", tree.path("alias")).expect("link");
        let built = build_closure(&tree.path("w"), None).expect("closure");
        for file in [
            "real/lib/src/lib.rs",
            "abs/lib/src/lib.rs",
            "abs/child/src/lib.rs",
            "abs/Cargo.toml",
        ] {
            assert!(built.files.contains(&tree.path(file)), "{file}");
        }
        // The files are at their own paths: only the link of the host, as it is.
        assert_eq!(
            built.links,
            [Symlink {
                path: tree.path("alias"),
                target: PathBuf::from("real/lib"),
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_build_closure_reads_a_member_from_where_the_root_names_it() {
        let tree = Tree::repository();
        let absolute = tree.path("absm");
        tree.write(
            "ws/Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"w\", \"alias\", \"{}\"]\n\
                 [workspace.package]\nversion = \"1.0.0\"\n\
                 [workspace.dependencies]\next = {{ path = \"../ext\" }}\n",
                absolute.display()
            ),
        )
        .write("ws/w/Cargo.toml", "[package]\nname = \"w\"\n")
        .write("ws/w/src/main.rs", "fn main() {}\n")
        // Through `ws/alias`: its workspace is `ws`, which gives it `ext`.
        .write(
            "outside/m/Cargo.toml",
            "[package]\nname = \"m\"\n[dependencies]\next = { workspace = true }\n",
        )
        .write("outside/m/src/lib.rs", "")
        .write("ext/Cargo.toml", "[package]\nname = \"ext\"\n")
        .write("ext/src/lib.rs", "")
        // An absolute member with an absolute `package.workspace`.
        .write(
            "absm/Cargo.toml",
            &format!(
                "[package]\nname = \"absm\"\nworkspace = \"{}\"\nversion.workspace = true\n",
                tree.path("ws").display()
            ),
        )
        .write("absm/src/lib.rs", "");
        std::os::unix::fs::symlink("../outside/m", tree.path("ws/alias")).expect("link");
        let built = build_closure(&tree.path("ws/w"), None).expect("closure");
        for file in [
            "ws/Cargo.toml",
            "outside/m/src/lib.rs",
            "ext/src/lib.rs",
            "absm/Cargo.toml",
            "absm/src/lib.rs",
        ] {
            assert!(built.files.contains(&tree.path(file)), "{file}");
        }
        assert_eq!(
            built.links,
            [Symlink {
                path: tree.path("ws/alias"),
                target: PathBuf::from("../outside/m"),
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_is_a_file_in_its_canonical_folder() {
        let tree = Tree::repository();
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("w/src/main.rs", "fn main() {}\n")
            .write("shared/notes.md", "x");
        std::os::unix::fs::symlink(tree.path("shared/notes.md"), tree.path("w/notes.md"))
            .expect("link");
        std::os::unix::fs::symlink("w", tree.path("view")).expect("link");
        let mut links = BTreeSet::new();
        assert_eq!(
            follow(&tree.path("view/src"), &mut links).expect("follow"),
            tree.path("w/src")
        );
        assert_eq!(links.len(), 1);
        let built = build_closure(&tree.path("w"), None).expect("closure");
        assert!(built.files.contains(&tree.path("w/notes.md")));
        assert!(built.links.is_empty(), "{:?}", built.links);
    }

    #[test]
    fn the_build_closure_has_the_dev_dependencies_of_a_path_dependency_in_the_root() {
        let tree = Tree::new();
        let dev = |name: &str, path: &str| {
            format!(
                "[package]\nname = \"{name}\"\n[dev-dependencies]\n{name}-dev = {{ path = \"{path}\" }}\n"
            )
        };
        tree.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"w\"]\nexclude = [\"out\"]\n",
        )
        .write(
            "ws/w/Cargo.toml",
            "[package]\nname = \"w\"\n[dependencies]\ninner = { path = \"../inner\" }\n\
             kept = { path = \"../out\" }\nouter = { path = \"../../outer\" }\n",
        )
        .write("ws/w/src/main.rs", "fn main() {}\n")
        // In the root: a member, whose dev-dependencies cargo resolves.
        .write("ws/inner/Cargo.toml", &dev("inner", "../../tool"))
        .write("tool/Cargo.toml", "[package]\nname = \"inner-dev\"\n")
        // Excluded, or out of the root: cargo does not read them.
        .write("ws/out/Cargo.toml", &dev("kept", "../../skip1"))
        .write("skip1/Cargo.toml", "[package]\nname = \"kept-dev\"\n")
        .write("outer/Cargo.toml", &dev("outer", "../skip2"))
        .write("skip2/Cargo.toml", "[package]\nname = \"outer-dev\"\n");
        let files = closure(&tree, "ws/w", None);
        assert!(files.contains(&"tool/Cargo.toml".to_string()), "{files:?}");
        assert!(
            !files.iter().any(|file| file.starts_with("skip")),
            "{files:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_build_closure_follows_a_link_to_a_target_folder_only() {
        let tree = Tree::repository();
        tree.write(
            "w/Cargo.toml",
            "[package]\nname = \"w\"\n[[bin]]\nname = \"tool\"\npath = \"tools/main.rs\"\n",
        )
        .write("shared-src/main.rs", "mod util;\nfn main() {}\n")
        .write("shared-src/util.rs", "")
        .write("shared-src/data.txt", "x")
        .write("shared-tools/main.rs", "fn main() {}\n")
        .write("datasets/big.bin", &"0".repeat(1 << 16));
        std::os::unix::fs::symlink("../shared-src", tree.path("w/src")).expect("link");
        std::os::unix::fs::symlink("../shared-tools", tree.path("w/tools")).expect("link");
        // Not on the way to a target: left out.
        std::os::unix::fs::symlink("../datasets", tree.path("w/data")).expect("link");
        std::os::unix::fs::symlink("..", tree.path("w/up")).expect("link");
        std::os::unix::fs::symlink(tree.path("shared-src"), tree.path("w/again")).expect("link");
        let built = build_closure(&tree.path("w"), None).expect("closure");
        for file in [
            "shared-src/main.rs",
            "shared-src/util.rs",
            "shared-src/data.txt",
            "shared-tools/main.rs",
        ] {
            assert!(built.files.contains(&tree.path(file)), "{file}");
        }
        assert!(
            !built
                .files
                .iter()
                .any(|file| file.starts_with(tree.path("datasets"))),
            "{:?}",
            built.files
        );
        assert_eq!(
            built.links,
            [
                Symlink {
                    path: tree.path("w/src"),
                    target: PathBuf::from("../shared-src"),
                },
                Symlink {
                    path: tree.path("w/tools"),
                    target: PathBuf::from("../shared-tools"),
                },
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_build_closure_follows_a_target_link_of_a_member_in_the_root() {
        let tree = Tree::repository();
        tree.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"w\", \"other\"]\n",
        )
        .write("ws/w/Cargo.toml", "[package]\nname = \"w\"\n")
        .write("ws/w/src/main.rs", "fn main() {}\n")
        .write("ws/other/Cargo.toml", "[package]\nname = \"other\"\n")
        .write("shared/lib.rs", "");
        std::os::unix::fs::symlink("../../shared", tree.path("ws/other/src")).expect("link");
        let built = build_closure(&tree.path("ws/w"), None).expect("closure");
        assert!(built.files.contains(&tree.path("shared/lib.rs")));
        assert_eq!(
            built.links,
            [Symlink {
                path: tree.path("ws/other/src"),
                target: PathBuf::from("../../shared"),
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_build_closure_follows_a_link_to_a_module_folder() {
        let tree = Tree::repository();
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("w/src/main.rs", "mod util;\nfn main() {}\n")
            .write(
                "ext-util/mod.rs",
                "mod helper;\nconst DATA: &str = include_str!(\"data.txt\");\n",
            )
            .write("ext-util/helper.rs", "")
            .write("ext-util/data.txt", "x")
            .write("junk/big.bin", "x");
        std::os::unix::fs::symlink("../../ext-util", tree.path("w/src/util")).expect("link");
        // No `mod` reads it: left out.
        std::os::unix::fs::symlink("../../junk", tree.path("w/src/junk")).expect("link");
        let built = build_closure(&tree.path("w"), None).expect("closure");
        for file in ["ext-util/mod.rs", "ext-util/helper.rs", "ext-util/data.txt"] {
            assert!(built.files.contains(&tree.path(file)), "{file}");
        }
        assert!(!built.files.contains(&tree.path("junk/big.bin")));
        assert_eq!(
            built.links,
            [Symlink {
                path: tree.path("w/src/util"),
                target: PathBuf::from("../../ext-util"),
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_build_closure_has_the_links_on_the_way_to_a_path_module() {
        let tree = Tree::repository();
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write(
                "w/src/main.rs",
                "#[path = \"../../alias/x.rs\"]\nmod x;\nfn main() {}\n",
            )
            .write("real/x.rs", "");
        std::os::unix::fs::symlink("real", tree.path("alias")).expect("link");
        let built = build_closure(&tree.path("w"), None).expect("closure");
        assert!(built.files.contains(&tree.path("real/x.rs")));
        assert_eq!(
            built.links,
            [Symlink {
                path: tree.path("alias"),
                target: PathBuf::from("real"),
            }]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_build_closure_refuses_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let tree = Tree::new();
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("w/src/main.rs", "fn main() {}\n");
        let name = std::ffi::OsStr::from_bytes(b"data\xff");
        fs::write(tree.path("w/src").join(name), "").expect("a file");
        let error = build_closure(&tree.path("w"), None).expect_err("not UTF-8");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(error.to_string().contains("not UTF-8"), "{error}");
    }

    #[test]
    fn the_build_closure_leaves_out_the_config_of_a_cargo_home_in_the_workspace() {
        let tree = Tree::new();
        tree.write("ws/Cargo.toml", "[workspace]\nmembers = [\"w\"]\n")
            .write("ws/.cargo/config.toml", "[build]\n")
            .write("ws/w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("ws/w/src/main.rs", "fn main() {}\n");
        let files = closure(&tree, "ws/w", Some(&tree.path("ws/.cargo")));
        assert!(
            !files.contains(&"ws/.cargo/config.toml".to_string()),
            "{files:?}"
        );
        let files = closure(&tree, "ws/w", Some(&tree.path("home/.cargo")));
        assert!(
            files.contains(&"ws/.cargo/config.toml".to_string()),
            "{files:?}"
        );
    }

    #[test]
    fn the_build_closure_names_a_path_dependency_that_is_gone() {
        let tree = Tree::new();
        tree.write(
            "w/Cargo.toml",
            "[package]\nname = \"w\"\n[dev-dependencies]\ngone = { path = \"../gone\" }\n",
        )
        .write("w/src/main.rs", "fn main() {}\n");
        let error = build_closure(&tree.path("w"), None).expect_err("gone");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(
            error.to_string().contains("the path dependency `gone`"),
            "{error}"
        );
    }

    /// The files that rustc read, as its `.d` files name them.
    #[test]
    fn a_file_that_the_build_read_and_the_source_does_not_have_is_an_error() {
        let tree = Tree::new();
        tree.write(
            "w/Cargo.toml",
            "[package]\nname = \"w\"\n[dependencies]\nx = { path = \"../x\" }\n\
             worker-clients = { path = \"../worker-clients/rust\" }\n",
        )
        .write(
            "w/src/main.rs",
            "include_str!(\"../../kits/a.md\");\ninclude_str!(\"../../.env\");\n",
        )
        .write("w/src/client.rs", "// iii:generated from b\n")
        .write("w/ui/dist/page.js", "")
        .write("x/Cargo.toml", "[package]\nname = \"x\"\n")
        .write("x/src/lib.rs", "")
        .write("x/assets/dist/a.js", "")
        .write(
            "worker-clients/rust/Cargo.toml",
            "# iii:generated\n[package]\nname = \"c\"\n",
        )
        .write("worker-clients/rust/src/lib.rs", "")
        .write("kits/a.md", "")
        .write("kits/b c.md", "")
        .write("kits/dist/d.md", "")
        .write(".git/HEAD", "")
        .write(".env", "");
        let folder = tree.path("w");
        let (source, _) = source_of(&folder).expect("source");
        let refused = build_closure(&folder, None).expect("closure").refused;
        let text = |reads: &[&str]| {
            let reads: Vec<PathBuf> = reads.iter().map(PathBuf::from).collect();
            unlisted(&folder, &reads, &source, &refused).expect("unlisted")
        };
        let lib = tree.path("x/src/lib.rs");
        let good = [
            "src/main.rs",
            "src/../../kits/a.md",
            lib.to_str().expect("UTF-8"),
            // Generated: the output of a build, a client, the library, a file made in the VM.
            "src/../ui/dist/page.js",
            "../x/assets/dist/a.js",
            "src/client.rs",
            "../worker-clients/rust/src/lib.rs",
            "src/made_by_build.rs",
        ];
        assert_eq!(text(&good), None);
        let bad = [
            "src/main.rs",
            "src/../../kits/b c.md",
            "src/../../.env",
            "../kits/dist/d.md",
        ];
        assert_eq!(
            text(&bad).expect("an ERROR"),
            "the build reads files that `source` does not have, so a change of them does not make \
             interface.json stale: ../.env (`.env` is a name that the upload leaves out), \
             ../kits/b c.md, ../kits/dist/d.md. Give `include_str!` or `include_bytes!` a literal \
             path (`\"../kits/a.md\"`)."
        );
        let many: Vec<String> = (0..7).map(|n| format!("../kits/{n}.md")).collect();
        for name in &many {
            tree.write(&name[3..], "");
        }
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let text = text(&many).expect("an ERROR");
        assert!(text.contains("../kits/4.md, and 2 more. Give"), "{text}");
    }

    /// The name of a file can have a line break.
    #[test]
    fn a_refused_file_is_on_one_line() {
        let refused = Refused {
            literal: "a\nb".into(),
            path: "/w/a\nb".into(),
            why: "it is out of the repository".into(),
            error: true,
        };
        let folder = Path::new("/w");
        for text in [
            links_not_uploaded(folder, [&refused]),
            not_uploaded(folder, std::slice::from_ref(&refused)),
        ] {
            let text = text.expect("a text");
            assert!(
                text.ends_with(": a\\nb (it is out of the repository)."),
                "{text}"
            );
        }
    }

    /// As `voice` in iii-hq/workers: its code is of the project, and no registry has it.
    #[test]
    fn a_patched_path_crate_of_the_project_is_in_the_source_and_in_the_upload() {
        let tree = Tree::repository();
        // Out of the repository: an ERROR, and not in the upload.
        let outside = tempfile::tempdir().expect("a folder");
        let place = fs::canonicalize(outside.path()).expect("canonical");
        fs::write(place.join("Cargo.toml"), "[package]\nname = \"far\"\n").expect("write");
        let far = place.to_str().expect("UTF-8").replace('\\', "/");
        let manifest = "[workspace]\nmembers = [\"w\"]\n[patch.crates-io]\n\
             sys = { path = \"vendor/sys\" }\nlog = { path = \"../forks/log\" }\n\
             far = { path = \"FAR\" }\nweb = { git = \"https://x.dev/web\" }\n\
             [patch.\"https://x.dev/y\"]\ny = { path = \"vendor/y\" }\n";
        tree.write("ws/Cargo.toml", &manifest.replace("FAR", &far))
            .write("ws/w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("ws/w/src/main.rs", "")
            .write(
                "ws/vendor/sys/Cargo.toml",
                "[package]\nname = \"sys\"\n[dependencies]\nin = { path = \"../in\" }\n",
            )
            .write("ws/vendor/sys/src/lib.rs", "")
            .write("ws/vendor/sys/build.rs", "")
            .write("ws/vendor/in/Cargo.toml", "[package]\nname = \"in\"\n")
            .write("ws/vendor/in/src/lib.rs", "")
            .write("ws/vendor/y/Cargo.toml", "[package]\nname = \"y\"\n")
            .write("ws/vendor/y/src/lib.rs", "")
            .write("forks/log/Cargo.toml", "[package]\nname = \"log\"\n")
            .write("forks/log/src/lib.rs", "");
        let folder = tree.path("ws/w");
        let (source, _) = source_of(&folder).expect("source");
        let keys: Vec<&str> = source.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "../../forks/log/Cargo.toml",
                "../../forks/log/src/lib.rs",
                "../Cargo.toml",
                "../vendor/in/Cargo.toml",
                "../vendor/in/src/lib.rs",
                "../vendor/sys/Cargo.toml",
                "../vendor/sys/build.rs",
                "../vendor/sys/src/lib.rs",
                "../vendor/y/Cargo.toml",
                "../vendor/y/src/lib.rs",
                "Cargo.toml",
                "src/main.rs",
            ]
        );
        let closure = build_closure(&folder, None).expect("closure");
        for file in [
            "forks/log/src/lib.rs",
            "ws/vendor/sys/build.rs",
            "ws/vendor/in/src/lib.rs",
        ] {
            assert!(closure.files.contains(&tree.path(file)), "{file}");
        }
        assert!(!closure.files.iter().any(|file| file.starts_with(&place)));
        let refused: Vec<_> = closure
            .refused
            .iter()
            .map(|one| (&one.path, one.error))
            .collect();
        assert_eq!(refused, [(&place, true)]);
        let reads = ["vendor/sys/src/lib.rs", "../forks/log/src/lib.rs"].map(PathBuf::from);
        assert_eq!(
            unlisted(&folder, &reads, &source, &[]).expect("unlisted"),
            None
        );
    }

    /// `cargo vendor`: cargo compares the sum of the crate with the one of `Cargo.lock`.
    #[test]
    fn a_vendored_crate_that_the_lock_pins_is_no_error() {
        let tree = Tree::repository();
        let krate = |name: &str, version: &str| {
            tree.write(
                &format!("w/vendor/{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n"),
            )
            .write(&format!("w/vendor/{name}/src/lib.rs"), "")
            .write(
                &format!("w/vendor/{name}/.cargo-checksum.json"),
                "{\"files\": {}, \"package\": \"aa11\"}",
            );
        };
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("w/src/main.rs", "")
            .write(
                "w/Cargo.lock",
                "[[package]]\nname = \"good\"\nversion = \"1.0.0\"\nchecksum = \"aa11\"\n\
                 [[package]]\nname = \"sum\"\nversion = \"1.0.0\"\nchecksum = \"bb22\"\n\
                 [[package]]\nname = \"old\"\nversion = \"0.9.0\"\nchecksum = \"aa11\"\n\
                 [[package]]\nname = \"none\"\nversion = \"1.0.0\"\n",
            );
        for name in ["good", "sum", "old", "none", "absent"] {
            krate(name, "1.0.0");
        }
        let folder = tree.path("w");
        let (source, _) = source_of(&folder).expect("source");
        let text = |name: &str| {
            let read = PathBuf::from(format!("vendor/{name}/src/lib.rs"));
            unlisted(&folder, &[read], &source, &[]).expect("unlisted")
        };
        assert_eq!(text("good"), None);
        for name in ["sum", "old", "none", "absent"] {
            let error = text(name).expect("an ERROR");
            assert!(
                error.contains(&format!("vendor/{name}/src/lib.rs")),
                "{error}"
            );
        }
    }

    /// `cc -MP` writes the headers of C code in a `.d` file too.
    #[test]
    fn the_advice_of_the_error_is_for_the_files_that_it_names() {
        let tree = Tree::repository();
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("w/src/main.rs", "")
            .write("w/a.md", "")
            .write("b.rs", "")
            .write("w/c/x.h", "");
        let folder = tree.path("w");
        let (source, _) = source_of(&folder).expect("source");
        let text = |read: &str| {
            let error = unlisted(&folder, &[PathBuf::from(read)], &source, &[]);
            let error = error.expect("unlisted").expect("an ERROR");
            let (_, after) = error.split_once("stale: ").expect("the files");
            after.to_string()
        };
        assert_eq!(
            text("a.md"),
            "a.md. Give `include_str!` or `include_bytes!` a literal path (`\"../kits/a.md\"`)."
        );
        assert_eq!(text("../b.rs"), "../b.rs. Make Rust code a module (`mod`).");
        assert_eq!(text("c/x.h"), "c/x.h.");
    }

    /// rustc runs in the root of the workspace: its paths are from there.
    #[test]
    fn the_paths_of_a_workspace_member_are_from_the_root_of_the_workspace() {
        let tree = Tree::new();
        tree.write("ws/Cargo.toml", "[workspace]\nmembers = [\"w\"]\n")
            .write("ws/w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write("ws/w/src/main.rs", "")
            .write("ws/w/a.md", "");
        let folder = tree.path("ws/w");
        let (source, _) = source_of(&folder).expect("source");
        let text =
            |read: &str| unlisted(&folder, &[PathBuf::from(read)], &source, &[]).expect("unlisted");
        assert_eq!(text("w/src/main.rs"), None);
        let error = text("w/src/../a.md").expect("an ERROR");
        assert!(error.contains("stale: a.md. Give"), "{error}");
    }

    #[test]
    fn a_file_that_ran_and_that_the_scan_did_not_read_is_an_error() {
        use super::super::run::{Coverage, Function};
        use iii_fx_coverage::FileTotal;
        let total = |ran, not_run: &[u32], partly: &[u32]| {
            let rows = |lines: &[u32]| lines.iter().map(|n| (*n, String::new())).collect();
            FileTotal {
                lines: 3,
                ran,
                partly: rows(partly),
                not_run: rows(not_run),
                ..FileTotal::default()
            }
        };
        let source = Obj::from_iter([("src/a.ts".to_string(), Json::Null)]);
        let missing = |tool, file: &str, total: &FileTotal, in_a_case: &str| {
            let mut function = Function::default();
            function.lines.insert(file.into(), in_a_case.into());
            let run = RunResult {
                coverage: Some(Coverage {
                    tool,
                    files: BTreeMap::from([(file.to_string(), total.clone())]),
                }),
                functions: [("w::a".to_string(), function)].into_iter().collect(),
                ..RunResult::default()
            };
            let plan = Plan {
                tool: Some(tool),
                generated: ["gen.js".to_string()].into(),
                ..Plan::default()
            };
            let text = not_scanned(&plan, &source, &run);
            text.inspect(|text| assert!(text.contains(&format!("missing: {file}. ")), "{text}"))
                .is_some()
        };
        let some = total(2, &[3], &[]);
        for file in ["src/store.es6", "bin/run", "test/a.ts", "build/a.js"] {
            assert!(missing(Tool::V8, file, &some, ""), "{file}");
        }
        // In `source`, not code of the worker, or of the generator.
        for file in [
            "src/a.ts",
            "package.json",
            "src/names.json",
            "src/note.sql",
            "src/note.yml",
            "dist/a.js",
            "vendor/a.js",
            ".pnp.cjs",
            ".next/a.js",
            "gen.js",
        ] {
            assert!(!missing(Tool::V8, file, &some, "1"), "{file}");
        }
        // The start ran all of it: a case can still give it another value.
        let all = total(3, &[], &[]);
        assert!(!missing(Tool::V8, "bin/run", &all, ""));
        assert!(missing(Tool::V8, "bin/run", &all, "2"));
        assert!(missing(Tool::V8, "bin/run", &total(2, &[], &[2]), ""));
        // No line is known: a loader or an import hook changed the text.
        for tool in [Tool::V8, Tool::CoveragePy] {
            assert!(missing(tool, "test/a.x", &total(0, &[], &[]), ""));
        }
        // Only Python lists a file that nothing imported.
        let none = total(0, &[1, 2, 3], &[]);
        assert!(!missing(Tool::CoveragePy, "test_a.py", &none, ""));
        assert!(missing(Tool::CoveragePy, "test_a.py", &some, ""));
        assert!(missing(Tool::GoCover, "examples/a.go", &none, ""));
        // The `.d` files of rustc say it.
        assert!(!missing(Tool::Llvm, "src/a.rs", &some, "1"));
    }

    /// The names of a coverage come from the VM. The mark of the generator counts only for a
    /// file that the scan found in the worker folder: the host opens no file by such a name.
    #[test]
    #[cfg(unix)]
    fn the_mark_of_a_file_is_the_one_that_the_scan_read() {
        let tree = Tree::new();
        let mark = "// iii:generated\n";
        tree.write("w/src/index.js", "run()\n")
            .write("w/src/gen.js", mark)
            .write("w/gen.py", "# iii:generated\n")
            .write("w/node_modules/gen.js", mark)
            .write("w/run.es6", mark)
            .write("out/gen.js", mark);
        let folder = tree.path("w");
        std::os::unix::fs::symlink(tree.path("out/gen.js"), folder.join("link.es6")).unwrap();
        // A read of a pipe does not end.
        let made = std::process::Command::new("mkfifo")
            .args([folder.join("pipe.es6"), folder.join("pipe.js")])
            .status();
        assert!(made.expect("mkfifo").success());
        let generated = iii_fx_scan::generated_files(&folder).expect("the files");
        assert_eq!(generated, ["gen.py", "src/gen.js"].map(String::from).into());
        let plan = Plan {
            tool: Some(Tool::V8),
            generated,
            ..Plan::default()
        };
        let source = Obj::from_iter([("src/index.js".to_string(), Json::Null)]);
        let of = |file: &str| {
            let total = iii_fx_coverage::FileTotal {
                lines: 1,
                not_run: vec![(1, String::new())],
                ..Default::default()
            };
            let mut run = RunResult::default();
            run.start.files.insert(file.to_string(), total);
            not_scanned(&plan, &source, &run)
        };
        assert_eq!(of("src/gen.js"), None);
        assert_eq!(of("gen.py"), None);
        for file in ["link.es6", "pipe.es6", "pipe.js", "run.es6", "/dev/zero"] {
            assert!(of(file).is_some(), "{file}");
        }
        // No file of the worker folder.
        assert_eq!(of("../out/gen.js"), None);
    }

    /// As `config-client` in 36 files of iii-hq/workers: a literal `#[path]` is no ERROR.
    #[test]
    fn a_path_module_out_of_the_package_is_an_error_only_when_its_path_is_not_read() {
        let tree = Tree::new();
        tree.write("w/Cargo.toml", "[package]\nname = \"w\"\n")
            .write(
                "w/src/main.rs",
                "#[path = \"../../shared/a.rs\"]\nmod a;\n\
                 #[cfg_attr(unix, path = \"../../shared/b.rs\")]\nmod b;\n",
            )
            .write("shared/a.rs", "")
            .write("shared/b.rs", "")
            .write(".git/HEAD", "");
        let folder = tree.path("w");
        let (source, _) = source_of(&folder).expect("source");
        assert!(source.contains_key("../shared/a.rs"), "{source:?}");
        let files = build_closure(&folder, None).expect("closure").files;
        assert!(files.contains(&tree.path("shared/a.rs")));
        let text =
            |read: &str| unlisted(&folder, &[PathBuf::from(read)], &source, &[]).expect("unlisted");
        assert_eq!(text("src/../../shared/a.rs"), None);
        let error = text("src/../../shared/b.rs").expect("an ERROR");
        assert!(error.contains("stale: ../shared/b.rs. Make"), "{error}");
    }
}
