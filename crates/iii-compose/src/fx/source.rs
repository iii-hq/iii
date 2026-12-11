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
//! the lockfile             the worker's own, at the top of its folder
//! Rust path dependencies   their code and their Cargo.toml (not their lockfile),
//!                          each one also of a path dependency: `../crates/x/src/lib.rs`
//! Rust workspace roots     the Cargo.toml of each root that a `{ workspace = true }`
//!                          dependency reads (not its lockfile): `../Cargo.toml`
//! Rust `#[path]` modules   the file of a `#[path]` module of that code that the scan
//!                          does not read: `../crates/config-client/src/initialization.rs`
//! ```
//!
//! [`build_closure`] is the other list of this module: each host file that the
//! build of a Rust worker reads, for its upload to the builder VM.
//!
//! A key is a path from the worker folder. A local path dependency of Go,
//! JavaScript or Python is a warning: its code is not in `source`. A path
//! dependency on a package of the library `worker-clients` (its manifest has
//! the `iii:generated` mark) is not in `source` and gives no warning: the
//! library is made from the interfaces of other workers, not from this one.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use super::build::source_files;
use super::clients::generated_package;
use super::error::FxError;
use super::json::{Json, Obj};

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

/// The suffixes of a packed dependency: its lockfile, not a folder, says what it is.
const ARCHIVES: [&str; 5] = [".tgz", ".tar.gz", ".tar", ".whl", ".zip"];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// The `source` of the worker in `folder` (a canonical path), in the order of
/// the path parts, and the warnings of its local path dependencies.
pub fn source_of(folder: &Path) -> Result<(Obj, Vec<String>), FxError> {
    let mut files = code(folder, folder)?;
    files.extend(top_files(folder, "", &FILES)?);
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
    let warnings = local_dependencies(folder);
    files.sort_by(|(a, _), (b, _)| a.split('/').cmp(b.split('/')));
    files.dedup_by(|(a, _), (b, _)| a == b);
    let source = files
        .into_iter()
        .map(|(name, hash)| (name, Json::String(hash)))
        .collect();
    Ok((source, warnings))
}

/// The files that the scan reads in `dir` (the worker folder `folder`, or a
/// path dependency), and the Rust modules that a `#[path]` of them names, each
/// keyed from `folder`.
fn code(folder: &Path, dir: &Path) -> Result<Vec<(String, String)>, FxError> {
    let failed =
        |error: &dyn std::fmt::Display| bad(format!("the source of {}: {error:#}", dir.display()));
    let prefix = prefix_of(folder, dir);
    let mut files: Vec<(String, String)> = iii_fx_scan::source_files(dir)
        .map_err(|error| failed(&error))?
        .into_iter()
        .map(|(name, hash)| (format!("{prefix}{name}"), hash))
        .collect();
    let roots = crate_roots(dir)?;
    for file in iii_fx_scan::path_modules(dir, &roots).map_err(|error| failed(&error))? {
        let bytes =
            fs::read(&file).map_err(|e| bad(format!("cannot read {}: {e}", file.display())))?;
        files.push((relative(folder, &file), digest(&bytes)));
    }
    Ok(files)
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
    let text = fs::read_to_string(path)
        .map_err(|e| bad(format!("cannot read {}: {e}", path.display())))?;
    text.parse::<toml::Table>()
        .map_err(|e| bad(format!("{} is not TOML: {e}", path.display())))
}

/// The folders of the Rust path dependencies of the crate in `folder`, and of
/// theirs in turn, each once (`seen`), as canonical paths. `roots` gets the
/// root of each workspace that a `{ workspace = true }` dependency reads.
fn path_dependencies(
    folder: &Path,
    seen: &mut BTreeSet<PathBuf>,
    roots: &mut BTreeSet<PathBuf>,
) -> Result<Vec<PathBuf>, FxError> {
    path_crates(folder, seen, roots, &CARGO_TABLES, false)
}

/// [`path_dependencies`] of the dependency `tables` of `folder`, and of
/// [`CARGO_TABLES`] below it. `library`: a package of the library
/// `worker-clients` is in the list too.
fn path_crates(
    folder: &Path,
    seen: &mut BTreeSet<PathBuf>,
    roots: &mut BTreeSet<PathBuf>,
    keys: &[&str],
    library: bool,
) -> Result<Vec<PathBuf>, FxError> {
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
        let path = match spec.get("path").and_then(toml::Value::as_str) {
            Some(path) => folder.join(path),
            None if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                if workspace.is_none() {
                    workspace = Some(workspace_root(folder, &table)?);
                }
                let Some(Some((root, root_table))) = &workspace else {
                    continue;
                };
                roots.insert(root.clone());
                match workspace_path(root, root_table, name) {
                    Some(path) => path,
                    None => continue,
                }
            }
            None => continue,
        };
        let dependency = fs::canonicalize(&path).map_err(|e| {
            bad(format!(
                "the path dependency `{name}` of {}: {}: {e}",
                manifest.display(),
                path.display()
            ))
        })?;
        if (!library && generated_package(&dependency)) || !seen.insert(dependency.clone()) {
            continue;
        }
        let more = path_crates(&dependency, seen, roots, &CARGO_TABLES, library)?;
        out.push(dependency);
        out.extend(more);
    }
    Ok(out)
}

/// The host files that the build of the Rust worker in `folder` (a canonical
/// path) reads, as canonical paths, sorted: the upload to the builder VM.
///
/// ```text
/// folders   the worker folder; each Rust path dependency, a package of the
///           library `worker-clients` too, and the dev-dependencies of the
///           worker; the root of the worker's workspace when it is another
///           folder: each file of them, as `source_files` lists it
/// roots     the Cargo.toml of the workspace root of each path dependency
/// #[path]   each module file that a `#[path]` of their code names
/// config    .cargo/config(.toml) and rust-toolchain(.toml) of `folder` and of
///           each folder above it, but the config of `cargo_home`: the build
///           in the VM has its own
/// ```
pub fn build_closure(folder: &Path, cargo_home: Option<&Path>) -> Result<Vec<PathBuf>, FxError> {
    let manifest = read_toml(&folder.join("Cargo.toml"))?;
    let mut folders = vec![folder.to_path_buf()];
    // A member of a workspace: cargo loads each member of it, and its lockfile.
    if let Some((root, _)) = workspace_root(folder, &manifest)?
        && root != folder
    {
        folders.push(root);
    }
    let mut seen = BTreeSet::from([folder.to_path_buf()]);
    let mut roots = BTreeSet::new();
    let crates = path_crates(folder, &mut seen, &mut roots, &BUILD_TABLES, true)?;
    // A path dependency reads the fields that it inherits from its workspace.
    for dependency in &crates {
        let table = read_toml(&dependency.join("Cargo.toml"))?;
        if let Some((root, _)) = workspace_root(dependency, &table)?
            && root != *dependency
        {
            roots.insert(root);
        }
    }
    folders.extend(crates);
    let mut files = BTreeSet::new();
    for dir in &folders {
        let failed = |error: &dyn std::fmt::Display| {
            bad(format!("the build files of {}: {error:#}", dir.display()))
        };
        files.extend(source_files(dir).map_err(|error| failed(&error))?);
        let modules = iii_fx_scan::path_modules(dir, &crate_roots(dir)?);
        files.extend(modules.map_err(|error| failed(&error))?);
    }
    files.extend(
        roots
            .iter()
            .map(|root| root.join("Cargo.toml"))
            .filter(|manifest| manifest.is_file()),
    );
    files.extend(config_files(folder, cargo_home));
    Ok(files.into_iter().collect())
}

/// The [`CONFIG_FILES`] of `folder` and of each folder above it, but the
/// cargo config of `cargo_home`.
fn config_files(folder: &Path, cargo_home: Option<&Path>) -> Vec<PathBuf> {
    let home = cargo_home.map(|home| fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()));
    folder
        .ancestors()
        .flat_map(|dir| CONFIG_FILES.map(|name| dir.join(name)))
        .filter(|file| file.is_file())
        .filter(|file| {
            let dir = file
                .parent()
                .map(|dir| fs::canonicalize(dir).unwrap_or(dir.to_path_buf()));
            home.is_none() || dir != home
        })
        .collect()
}

/// The root of the workspace of the crate in `folder` (its manifest is
/// `table`), with the root's manifest: the crate itself when it has
/// `[workspace]`, else the folder of `package.workspace`, else the first
/// folder above with `[workspace]`. None: the crate is in no workspace.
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
        let root = fs::canonicalize(folder.join(named)).map_err(|e| {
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
            if root_table.contains_key("workspace") {
                return Ok(Some((dir.to_path_buf(), root_table)));
            }
        }
        above = dir.parent();
    }
    Ok(None)
}

/// The path that the workspace in `root` gives to the dependency `name`
/// (`[workspace.dependencies]`), or None: a version.
fn workspace_path(root: &Path, table: &toml::Table, name: &str) -> Option<PathBuf> {
    table
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(|d| d.get(name))
        .and_then(|d| d.get("path"))
        .and_then(toml::Value::as_str)
        .map(|path| root.join(path))
}

fn is_archive(path: &str) -> bool {
    ARCHIVES.iter().any(|suffix| path.ends_with(suffix))
}

fn is_local(path: &str) -> bool {
    path == "." || ["./", "../", "/", "~/"].iter().any(|p| path.starts_with(p))
}

/// A local path dependency: what the manifest says, and the folder, when it
/// is a path (`workspace:*` is not).
type Local = (String, Option<String>);

/// The warnings of the local path dependencies of Go, JavaScript and Python
/// in `folder`: the check does not read their code. A package of the library
/// `worker-clients` gives none.
pub fn local_dependencies(folder: &Path) -> Vec<String> {
    let mut found: Vec<(&str, Local)> = Vec::new();
    let read = |name: &str| fs::read_to_string(folder.join(name)).ok();
    if let Some(text) = read("go.mod") {
        found.extend(go_replaces(&text).into_iter().map(|d| ("go.mod", d)));
    }
    if let Some(text) = read("go.work") {
        found.extend(go_uses(&text).into_iter().map(|d| ("go.work", d)));
        found.extend(go_replaces(&text).into_iter().map(|d| ("go.work", d)));
    }
    if let Some(text) = read("package.json") {
        found.extend(node_paths(&text).into_iter().map(|d| ("package.json", d)));
    }
    if let Some(text) = read("requirements.txt") {
        found.extend(
            requirement_paths(&text)
                .into_iter()
                .map(|d| ("requirements.txt", d)),
        );
    }
    if let Some(text) = read("pyproject.toml") {
        found.extend(
            pyproject_paths(&text)
                .into_iter()
                .map(|d| ("pyproject.toml", d)),
        );
    }
    found
        .into_iter()
        .filter(|(_, (_, path))| !path.as_deref().is_some_and(|path| library(folder, path)))
        .map(|(file, (what, _))| {
            format!("{file}: {what} is a local path dependency: its code is not in `source`.")
        })
        .collect()
}

/// Whether the local `path` of a dependency of the worker in `folder` is a
/// package of the library `worker-clients`. `~/` is not read.
fn library(folder: &Path, path: &str) -> bool {
    !path.starts_with("~/") && generated_package(&folder.join(path))
}

/// A Go line without its `//` comment; a `//` inside a quoted path stays.
fn go_code(line: &str) -> &str {
    let mut quote = None;
    let mut slash = false;
    for (at, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '`' => quote = Some(c),
            None if c == '/' && slash => return &line[..at - 1],
            None => {}
        }
        slash = quote.is_none() && c == '/';
    }
    line
}

/// The words of the Go directives `keyword` of a file, one line or a block.
fn go_lines<'a>(text: &'a str, keyword: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut block = false;
    for line in text.lines() {
        let line = go_code(line).trim();
        if block {
            if line == ")" {
                block = false;
            } else if !line.is_empty() {
                out.push(line);
            }
        } else if let Some(rest) = line.strip_prefix(keyword) {
            let rest = rest.trim();
            if rest == "(" {
                block = true;
            } else if !rest.is_empty() && line.as_bytes()[keyword.len()].is_ascii_whitespace() {
                out.push(rest);
            }
        }
    }
    out
}

/// The first token of a Go directive operand: a quoted path (`"..."` or
/// a backquoted one) without its quotes, or the first word.
fn go_token(text: &str) -> Option<&str> {
    let text = text.trim_start();
    for quote in ['"', '`'] {
        if let Some(rest) = text.strip_prefix(quote) {
            return rest.find(quote).map(|end| &rest[..end]);
        }
    }
    text.split_whitespace().next()
}

/// The local folders of the `replace` directives of a `go.mod` or a
/// `go.work`.
fn go_replaces(text: &str) -> Vec<Local> {
    go_lines(text, "replace")
        .into_iter()
        .filter_map(|line| line.split("=>").nth(1))
        .filter_map(go_token)
        .filter(|path| is_local(path))
        .map(|path| (format!("`replace` => `{path}`"), Some(path.to_string())))
        .collect()
}

/// The folders of the `use` directives of a `go.work`, but the worker's own.
fn go_uses(text: &str) -> Vec<Local> {
    go_lines(text, "use")
        .into_iter()
        .filter_map(go_token)
        .filter(|path| !matches!(*path, "." | "./"))
        .map(|path| (format!("`use` `{path}`"), Some(path.to_string())))
        .collect()
}

/// The dependencies of a `package.json` on a local folder.
fn node_paths(text: &str) -> Vec<Local> {
    let Ok(Json::Object(package)) = serde_json::from_str::<Json>(text) else {
        return Vec::new();
    };
    let local = |spec: &str| {
        let path = spec.strip_prefix("file:").unwrap_or(spec);
        let protocol = ["link:", "portal:", "workspace:"]
            .iter()
            .any(|p| spec.starts_with(p));
        protocol || ((spec.starts_with("file:") || is_local(spec)) && !is_archive(path))
    };
    [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ]
    .iter()
    .filter_map(|key| package.get(*key).and_then(Json::as_obj))
    .flatten()
    .filter_map(|(name, spec)| Some((name, spec.as_str()?)))
    .filter(|(_, spec)| local(spec))
    .map(|(name, spec)| {
        let path = ["file:", "link:", "portal:"]
            .iter()
            .find_map(|protocol| spec.strip_prefix(protocol))
            .or_else(|| is_local(spec).then_some(spec))
            .map(|path| path.strip_prefix("//").unwrap_or(path).to_string());
        (format!("`{name}` (`{spec}`)"), path)
    })
    .collect()
}

/// The lines of a `requirements.txt` that install a local folder.
fn requirement_paths(text: &str) -> Vec<Local> {
    let mut out = Vec::new();
    for line in text.lines() {
        // A `#` after a space starts a comment; in a URL it does not.
        let line = match line.find(" #") {
            Some(at) => &line[..at],
            None => line,
        };
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let target = ["-e", "--editable"]
            .iter()
            .find_map(|flag| line.strip_prefix(flag))
            .filter(|rest| rest.starts_with([' ', '=']))
            .map(|rest| rest.trim_start_matches([' ', '=']).trim());
        let target = target.unwrap_or(line);
        let path = target
            .split_once(" @ ")
            .map_or(target, |(_, url)| url.trim())
            .trim_start_matches("file://")
            .trim_start_matches("file:");
        let named_file = target.contains("file:");
        if (named_file || is_local(path)) && !is_archive(path) && !path.contains("://") {
            out.push((format!("`{line}`"), Some(path.to_string())));
        }
    }
    out
}

/// The dependencies of a `pyproject.toml` on a local folder: `path` in
/// `tool.uv.sources` and `tool.poetry.dependencies`, `@ file:` in `project`.
fn pyproject_paths(text: &str) -> Vec<Local> {
    let Ok(table) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let tool = table.get("tool");
    let tables = [
        tool.and_then(|t| t.get("uv"))
            .and_then(|u| u.get("sources")),
        tool.and_then(|t| t.get("poetry"))
            .and_then(|p| p.get("dependencies")),
    ];
    let mut out: Vec<Local> = tables
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
        .flatten()
        .filter_map(|(name, spec)| {
            let path = spec.get("path").and_then(toml::Value::as_str)?;
            (!is_archive(path)).then(|| (format!("`{name}` (`{path}`)"), Some(path.to_string())))
        })
        .collect();
    let listed = table
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(toml::Value::as_array);
    out.extend(
        listed
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .filter_map(|spec| {
                let (_, path) = spec.split_once("@ file:")?;
                let path = path.trim();
                (!is_archive(path)).then(|| {
                    let path = path.strip_prefix("//").unwrap_or(path);
                    (format!("`{spec}`"), Some(path.to_string()))
                })
            }),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new() -> Self {
            Tree(tempfile::tempdir().expect("a temp folder"))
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
                "worker.ts"
            ]
        );
        // A packed dependency is not a folder: its lockfile says what it is.
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn local_path_dependencies_of_go_node_and_python_are_warnings() {
        let tree = Tree::new();
        tree.write(
            "w/go.mod",
            "module w\n\nreplace a => ../a // a fork\nreplace (\n\tb v1 => ./b\n\tc => c.org/c v1.0.0\n\te => \"../local e\"\n)\n",
        )
        .write(
            "w/go.work",
            "go 1.26\n\nuse (\n\t.\n\t../lib\n\t\"../lib//sub\" // a sub folder\n)\n\nreplace f => `/work/f`\n",
        )
        .write(
            "w/package.json",
            r#"{"dependencies": {"x": "file:../x", "y": "^1", "z": "link:./z", "t": "file:t.tgz"},
                "devDependencies": {"d": "file:../d"}}"#,
        )
        .write(
            "w/requirements.txt",
            "-e ../lib\nrequests==2 # a comment\n./pkg\niii-sdk @ https://x/y.zip#subdirectory=sdk\nwheel @ file:///w/a.whl\n",
        )
        .write(
            "w/pyproject.toml",
            "[project]\ndependencies = [\"m @ file:///w/m\", \"n\"]\n\
             [tool.uv.sources]\nk = { path = \"../k\" }\nl = { git = \"https://x\" }\n",
        );
        assert_eq!(
            local_dependencies(&tree.path("w")),
            [
                "go.mod: `replace` => `../a` is a local path dependency: its code is not in `source`.",
                "go.mod: `replace` => `./b` is a local path dependency: its code is not in `source`.",
                "go.mod: `replace` => `../local e` is a local path dependency: its code is not in `source`.",
                "go.work: `use` `../lib` is a local path dependency: its code is not in `source`.",
                "go.work: `use` `../lib//sub` is a local path dependency: its code is not in `source`.",
                "go.work: `replace` => `/work/f` is a local path dependency: its code is not in `source`.",
                "package.json: `x` (`file:../x`) is a local path dependency: its code is not in `source`.",
                "package.json: `z` (`link:./z`) is a local path dependency: its code is not in `source`.",
                "package.json: `d` (`file:../d`) is a local path dependency: its code is not in `source`.",
                "requirements.txt: `-e ../lib` is a local path dependency: its code is not in `source`.",
                "requirements.txt: `./pkg` is a local path dependency: its code is not in `source`.",
                "pyproject.toml: `k` (`../k`) is a local path dependency: its code is not in `source`.",
                "pyproject.toml: `m @ file:///w/m` is a local path dependency: its code is not in `source`.",
            ]
        );
        assert!(local_dependencies(&tree.path("none")).is_empty());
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
                "[project]\ndependencies = [\"worker-clients @ file://{}\"]\n\
                 [tool.uv.sources]\nworker-clients = {{ path = \"../../worker-clients/python\" }}\n",
                tree.path("worker-clients/python").display()
            ),
        );
        assert_eq!(
            local_dependencies(&tree.path("workers/web")),
            [
                "go.mod: `replace` => `../../lib` is a local path dependency: its code is not in `source`.",
                "package.json: `lib` (`file:../../lib`) is a local path dependency: its code is not in `source`.",
                "requirements.txt: `../../lib` is a local path dependency: its code is not in `source`.",
            ]
        );
    }

    /// The files of [`build_closure`] under the root of `tree`, from it.
    fn closure(tree: &Tree, folder: &str, cargo_home: Option<&Path>) -> Vec<String> {
        let root = tree.path("");
        build_closure(&tree.path(folder), cargo_home)
            .expect("closure")
            .into_iter()
            .filter_map(|file| {
                file.strip_prefix(&root)
                    .ok()
                    .map(|file| file.to_string_lossy().into_owned())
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
}
