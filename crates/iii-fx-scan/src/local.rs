// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The local dependencies of a Go, JavaScript or Python worker: their code
//! runs in the worker, so the scan reads it too, in the bounds of the Rust
//! path dependencies (see [`crate::deps`]).
//!
//! ```text
//! Go          go.mod: `replace m => ./path`; the nearest go.work at or above the worker:
//!             `use ./path`, `replace m => ./path`, from its folder (Go reads no
//!             `replace` of a dependency)
//! JavaScript  package.json `dependencies`, `optionalDependencies`, `peerDependencies`:
//!             `file:path`, `link:path`, `portal:path`, a bare `./path`, and `workspace:`
//!             (the package of that name in the pnpm, npm or yarn workspace above);
//!             and theirs in turn
//! Python      requirements.txt and its `-r` files: `-e path`, `path`, `name @ file:...`;
//!             pyproject.toml: `tool.uv.sources` `{ path }` or `{ workspace = true }` (the
//!             member of that name in the uv workspace above), `tool.poetry` `{ path }`
//!             (also of a group), `project.dependencies` `name @ file:...`; and the
//!             pyproject.toml of theirs
//! not read    a registry, git or URL dependency, a packed one (`.tgz`, `.whl`), a dev
//!             dependency, a folder in the worker folder (the worker's code), a package
//!             of the SDK (by its own manifest) or of `fx::generate`
//! refused     a folder out of the repository (also of a worker in no repository), through
//!             a link out of it, not there, under a folder that the scan skips, with no
//!             manifest of its language, a `workspace:` package that no workspace has, a
//!             manifest that does not parse, past MOST_DEPENDENCIES; not when the manifest
//!             names the SDK or `fx::generate`
//! ```

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value as Json;

use crate::deps::{
    Dependency, Found, LIBRARY, MOST_DEPENDENCIES, Refused, file_in, line_of, relative, repository,
    root_of, skipped,
};
use crate::lang::Lang;

/// The packages of the iii SDK of JavaScript and of Python, and the module of Go.
const NODE_SDK: [&str; 4] = [
    "iii-sdk",
    "iii-browser-sdk",
    "@iii-dev/helpers",
    "@iii-dev/observability",
];
const PYTHON_SDK: [&str; 3] = ["iii-sdk", "iii-helpers", "iii-observability"];
const GO_SDK: &str = "github.com/iii-hq/iii/sdk/packages/go/";

/// The suffixes of a packed dependency: its lockfile, not a folder, says what it is.
const ARCHIVES: [&str; 5] = [".tgz", ".tar.gz", ".tar", ".whl", ".zip"];

/// The most folders that the patterns of one workspace visit.
const MOST_FOLDERS: usize = 4096;

/// The manifests of a Python package: one of them makes a folder a package.
const PYTHON_MANIFESTS: [&str; 3] = ["pyproject.toml", "setup.py", "setup.cfg"];

/// A local dependency as a manifest names it.
struct Declared {
    lang: Lang,
    /// The manifest, from the folder that it is read for: `go.mod`, `../go.work`.
    manifest: String,
    /// The folder that its path is from, when not the folder that it is read for:
    /// the folder of a `go.work` above the worker.
    base: Option<PathBuf>,
    line: usize,
    /// What the manifest says: `` `lib` (`file:../lib`) ``.
    what: String,
    /// The name of the package or module, when the manifest gives one.
    name: Option<String>,
    to: To,
}

enum To {
    /// A folder, from the folder of the manifest.
    Path(String),
    /// The package of this name in the JavaScript workspace above.
    NodeWorkspace(String),
    /// The member of this name in the uv workspace above.
    UvWorkspace(String),
    /// A manifest that the scan cannot parse: why.
    Broken(String),
}

/// The language of the files that the scan reads in a dependency, and the
/// manifests that make a folder a package of it.
pub(crate) fn package_files(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::Rust => &["Cargo.toml"],
        Lang::Go => &["go.mod"],
        Lang::JavaScript => &["package.json"],
        Lang::Python => &PYTHON_MANIFESTS,
    }
}

fn is_archive(path: &str) -> bool {
    ARCHIVES.iter().any(|suffix| path.ends_with(suffix))
}

fn is_local(path: &str) -> bool {
    path == "." || path == ".." || ["./", "../", "/", "~/"].iter().any(|p| path.starts_with(p))
}

/// A Python name as pip compares it: `Lib_x` is `lib-x`.
fn python_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.extend(c.to_lowercase());
        }
    }
    out
}

/// The local dependencies of Go, JavaScript and Python of the worker in
/// `folder` (see the module), each once, and the ones that the scan cannot read.
pub(crate) fn local_dependencies(folder: &Path) -> Result<Found> {
    let worker = fs::canonicalize(folder)
        .with_context(|| format!("read the folder {}", folder.display()))?;
    let in_repository = repository(&worker);
    let bound = in_repository.clone().unwrap_or_else(|| root_of(&worker));
    let mut found = Found::default();
    let mut seen = BTreeSet::from([worker.clone()]);
    let mut todo: VecDeque<(PathBuf, Option<Lang>)> = VecDeque::from([(worker.clone(), None)]);
    while let Some((dir, lang)) = todo.pop_front() {
        let file_of = |manifest: &str| match relative(&worker, &dir).as_str() {
            "" => manifest.to_string(),
            prefix => format!("{prefix}/{manifest}"),
        };
        for declared in declared_in(&dir, lang, &bound)? {
            let named = Refused {
                file: file_of(&declared.manifest),
                line: declared.line,
                what: declared.what.clone(),
                why: String::new(),
            };
            // A package of the SDK or of `fx::generate`, by its name: no gap
            // when the scan cannot read it. One that it can read is known by
            // its own manifest.
            let is_known = declared
                .name
                .as_deref()
                .is_some_and(|name| known(declared.lang, name));
            let mut refuse = |why: &str| {
                if !is_known {
                    found.refused.push(Refused {
                        why: why.to_string(),
                        ..named.clone()
                    });
                }
            };
            let from = declared.base.as_deref().unwrap_or(&dir);
            let real = match &declared.to {
                To::Broken(why) => {
                    refuse(why);
                    continue;
                }
                To::Path(path) if is_archive(path) => continue,
                To::Path(path) if path.starts_with('~') => {
                    refuse("a path from the home folder");
                    continue;
                }
                To::Path(path) => fs::canonicalize(from.join(path)).ok(),
                // A workspace whose manifest the scan cannot read has no such package.
                To::NodeWorkspace(name) => node_workspace(&dir, name, &bound).unwrap_or(None),
                To::UvWorkspace(name) => uv_workspace(&dir, name, &bound).unwrap_or(None),
            };
            let Some(real) = real else {
                refuse(match declared.to {
                    To::Path(_) => "its folder is not there",
                    _ => "the scan finds no package of that name in a workspace of the repository",
                });
                continue;
            };
            // A package of `fx::generate` is known wherever it is: its manifest only is read.
            if generated_package(declared.lang, &real) {
                continue;
            }
            let prefix = relative(&worker, &real);
            if skipped(&prefix) {
                refuse(
                    "it is under a folder that the scan does not read (`vendor`, `dist`, a hidden folder, ...)",
                );
                continue;
            }
            if real.starts_with(&worker) {
                // The scan reads its code with the worker's; npm and uv read its own dependencies.
                if seen.insert(real.clone()) && declared.lang != Lang::Go {
                    todo.push_back((real, Some(declared.lang)));
                }
                continue;
            }
            if in_repository.is_none() || !real.starts_with(&bound) {
                refuse(match in_repository {
                    None => "the worker is in no repository (no `.git` above it)",
                    Some(_) => "its real folder is out of the repository of the worker",
                });
                continue;
            }
            let manifests: Vec<PathBuf> = package_files(declared.lang)
                .iter()
                .filter_map(|name| file_in(&real, name, &bound))
                .collect();
            if manifests.is_empty() {
                let names = package_files(declared.lang).join(" or ");
                refuse(&format!(
                    "it has no {names} in the repository of the worker"
                ));
                continue;
            }
            if sdk(declared.lang, &manifests) {
                continue;
            }
            if seen.contains(&real) {
                continue;
            }
            // The worker is in `seen`: at most MOST_DEPENDENCIES folders more, before a read.
            if seen.len() > MOST_DEPENDENCIES {
                found.refused.push(Refused {
                    why: format!(
                        "the worker has more than {MOST_DEPENDENCIES} local dependencies of Go, JavaScript and Python"
                    ),
                    ..named
                });
                return Ok(found);
            }
            seen.insert(real.clone());
            // Go reads no `replace` of a dependency; npm and uv read theirs.
            if declared.lang != Lang::Go {
                todo.push_back((real.clone(), Some(declared.lang)));
            }
            found.read.push(Dependency {
                lang: declared.lang,
                folder: real,
                prefix,
                names: Vec::new(),
                not_lib: Vec::new(),
                repository: bound.clone(),
                uses: None,
                named,
            });
        }
    }
    Ok(found)
}

/// A dependency that the scan knows by its name, with no read of its code.
fn known(lang: Lang, name: &str) -> bool {
    let name = name.trim();
    name == LIBRARY
        || match lang {
            Lang::Go => name.starts_with(GO_SDK) || name.starts_with("worker-clients/"),
            Lang::JavaScript => NODE_SDK.contains(&name),
            Lang::Python => PYTHON_SDK.contains(&python_name(name).as_str()),
            Lang::Rust => false,
        }
}

/// Whether the folder `dir` is a package of `fx::generate`: a manifest of
/// `lang` there has the `iii:generated` mark (`package.json` as the value of
/// its `//` key). A manifest that the scan cannot read has no mark.
pub(crate) fn generated_package(lang: Lang, dir: &Path) -> bool {
    package_files(lang).iter().any(|name| {
        let Ok(text) = fs::read_to_string(dir.join(name)) else {
            return false;
        };
        if *name == "package.json" {
            return serde_json::from_str::<Json>(&text).is_ok_and(|value| {
                value
                    .get("//")
                    .and_then(Json::as_str)
                    .is_some_and(|mark| mark.starts_with("iii:generated"))
            });
        }
        crate::source::generated(text.as_bytes())
    })
}

/// Whether the package of these manifests is a package of the SDK, by the
/// name in its manifest. A manifest that the scan cannot parse names none.
fn sdk(lang: Lang, manifests: &[PathBuf]) -> bool {
    manifests.iter().any(|manifest| {
        let Ok(text) = fs::read_to_string(manifest) else {
            return false;
        };
        let name = match manifest.file_name().and_then(|n| n.to_str()) {
            Some("package.json") => serde_json::from_str::<Json>(&text)
                .ok()
                .and_then(|value| value.get("name")?.as_str().map(str::to_string)),
            Some("go.mod") => go_lines(&text, "module")
                .first()
                .and_then(|(_, line)| go_token(line))
                .map(str::to_string),
            Some("pyproject.toml") => text.parse::<toml::Table>().ok().and_then(|table| {
                table
                    .get("project")?
                    .get("name")?
                    .as_str()
                    .map(str::to_string)
            }),
            _ => None,
        };
        name.is_some_and(|name| known(lang, &name))
    })
}

/// The local dependencies that the manifests of `dir` name: of each language
/// for the worker (`lang` None), else of the language of the dependency. A
/// manifest that links out of `bound` is not read.
fn declared_in(dir: &Path, lang: Option<Lang>, bound: &Path) -> Result<Vec<Declared>> {
    let read = |name: &str| -> Result<Option<String>> {
        match file_in(dir, name, bound) {
            Some(file) => fs::read_to_string(&file)
                .map(Some)
                .with_context(|| format!("read {}", file.display())),
            None => Ok(None),
        }
    };
    let mut out = Vec::new();
    if lang.is_none() {
        if let Some(text) = read("go.mod")? {
            out.extend(go_replaces(&text, "go.mod"));
        }
        // Go reads the nearest go.work at or above the module.
        let work = dir
            .ancestors()
            .take_while(|up| up.starts_with(bound))
            .find_map(|up| Some((up, file_in(up, "go.work", bound)?)));
        if let Some((up, file)) = work {
            let text =
                fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
            let manifest = match relative(dir, up).as_str() {
                "" => "go.work".to_string(),
                up => format!("{up}/go.work"),
            };
            for mut declared in go_uses(&text)
                .into_iter()
                .chain(go_replaces(&text, "go.work"))
            {
                declared.manifest = manifest.clone();
                declared.base = Some(up.to_path_buf());
                out.push(declared);
            }
        }
        out.extend(requirement_files(dir, bound)?);
    }
    // A manifest that the scan cannot parse can name any dependency.
    let broken = |lang: Lang, manifest: &str, error: anyhow::Error| Declared {
        lang,
        manifest: manifest.to_string(),
        base: None,
        line: 1,
        what: format!("`{manifest}`"),
        name: None,
        to: To::Broken(format!("the scan cannot parse it: {error}")),
    };
    if matches!(lang, None | Some(Lang::JavaScript))
        && let Some(text) = read("package.json")?
    {
        match node_dependencies(&text) {
            Ok(found) => out.extend(found),
            Err(error) => out.push(broken(Lang::JavaScript, "package.json", error)),
        }
    }
    if matches!(lang, None | Some(Lang::Python))
        && let Some(text) = read("pyproject.toml")?
    {
        match pyproject(&text) {
            Ok(found) => out.extend(found),
            Err(error) => out.push(broken(Lang::Python, "pyproject.toml", error)),
        }
    }
    Ok(out)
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

/// The operands of the Go directives `keyword` of a file, one line or a
/// block, each with its line from 1.
fn go_lines<'a>(text: &'a str, keyword: &str) -> Vec<(usize, &'a str)> {
    let mut out = Vec::new();
    let mut block = false;
    for (at, line) in text.lines().enumerate() {
        let line = go_code(line).trim();
        if block {
            if line == ")" {
                block = false;
            } else if !line.is_empty() {
                out.push((at + 1, line));
            }
        } else if let Some(rest) = line.strip_prefix(keyword) {
            let rest = rest.trim();
            if rest == "(" {
                block = true;
            } else if !rest.is_empty() && line.as_bytes()[keyword.len()].is_ascii_whitespace() {
                out.push((at + 1, rest));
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

/// The local folders of the `replace` directives of a `go.mod` or a `go.work`.
fn go_replaces(text: &str, manifest: &str) -> Vec<Declared> {
    go_lines(text, "replace")
        .into_iter()
        .filter_map(|(line, operand)| {
            let (module, path) = operand.split_once("=>")?;
            let path = go_token(path)?;
            is_local(path).then(|| Declared {
                lang: Lang::Go,
                manifest: manifest.to_string(),
                base: None,
                line,
                what: format!("`replace` => `{path}`"),
                name: go_token(module).map(str::to_string),
                to: To::Path(path.to_string()),
            })
        })
        .collect()
}

/// The folders of the `use` directives of a `go.work`, but the worker's own.
fn go_uses(text: &str) -> Vec<Declared> {
    go_lines(text, "use")
        .into_iter()
        .filter_map(|(line, operand)| Some((line, go_token(operand)?)))
        .filter(|(_, path)| !matches!(*path, "." | "./"))
        .map(|(line, path)| Declared {
            lang: Lang::Go,
            manifest: "go.work".to_string(),
            base: None,
            line,
            what: format!("`use` `{path}`"),
            name: None,
            to: To::Path(path.to_string()),
        })
        .collect()
}

/// The local dependencies of a `package.json` that run in the worker: not
/// `devDependencies`.
fn node_dependencies(text: &str) -> Result<Vec<Declared>> {
    let package: Json = serde_json::from_str(text)?;
    let mut out = Vec::new();
    for key in ["dependencies", "optionalDependencies", "peerDependencies"] {
        let Some(table) = package.get(key).and_then(Json::as_object) else {
            continue;
        };
        for (name, spec) in table {
            let Some(spec) = spec.as_str() else {
                continue;
            };
            let path = ["file:", "link:", "portal:"]
                .iter()
                .find_map(|protocol| spec.strip_prefix(protocol))
                .or_else(|| is_local(spec).then_some(spec));
            let to = if let Some(rest) = spec.strip_prefix("workspace:") {
                if is_local(rest) {
                    To::Path(rest.to_string())
                } else {
                    To::NodeWorkspace(name.clone())
                }
            } else if let Some(path) = path {
                // `file://../x` is `../x`, `file:///x` is `/x`.
                let path = path.strip_prefix("//").unwrap_or(path);
                To::Path(path.to_string())
            } else {
                continue; // a version, a git or a URL dependency
            };
            out.push(Declared {
                lang: Lang::JavaScript,
                manifest: "package.json".to_string(),
                base: None,
                line: line_of(text, &[&format!("\"{name}\""), spec]),
                what: format!("`{name}` (`{spec}`)"),
                name: Some(name.clone()),
                to,
            });
        }
    }
    Ok(out)
}

/// The most requirement files that one worker reads: its `requirements.txt`
/// and the ones that `-r` names, in turn.
const MOST_REQUIREMENT_FILES: usize = 16;

/// The local folders that the `requirements.txt` of `dir` installs, and the
/// files that its `-r` lines name in turn (from the folder of the file that
/// names them, in `bound`). A path of a line is from `dir`, where pip runs.
fn requirement_files(dir: &Path, bound: &Path) -> Result<Vec<Declared>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    // Each file, and (the file that names it, its line, the name) for a `-r` one.
    type NamedBy = Option<(String, usize, String)>;
    let mut todo: VecDeque<(PathBuf, NamedBy)> =
        VecDeque::from([(dir.join("requirements.txt"), None)]);
    while let Some((file, named_by)) = todo.pop_front() {
        let broken = |(manifest, line, name): (String, usize, String), why: &str| Declared {
            lang: Lang::Python,
            manifest,
            base: None,
            line,
            what: format!("`-r {name}`"),
            name: None,
            to: To::Broken(why.to_string()),
        };
        let real = fs::canonicalize(&file)
            .ok()
            .filter(|real| real.starts_with(bound) && real.is_file());
        let Some(real) = real else {
            // The worker's own one is not there: no requirement file.
            if let Some(named_by) = named_by {
                let why = "the scan cannot read the file that it names (not there, or out of the repository)";
                out.push(broken(named_by, why));
            }
            continue;
        };
        if !seen.insert(real.clone()) {
            continue;
        }
        if seen.len() > MOST_REQUIREMENT_FILES {
            if let Some(named_by) = named_by {
                let why =
                    format!("the worker has more than {MOST_REQUIREMENT_FILES} requirement files");
                out.push(broken(named_by, &why));
            }
            break;
        }
        let text = fs::read_to_string(&real).with_context(|| format!("read {}", real.display()))?;
        let manifest = relative(dir, &real);
        for (line, include) in requirements_included(&text) {
            let next = real.parent().unwrap_or(dir).join(include);
            todo.push_back((next, Some((manifest.clone(), line, include.to_string()))));
        }
        for mut declared in requirements(&text) {
            declared.manifest = manifest.clone();
            out.push(declared);
        }
    }
    Ok(out)
}

/// The `-r` and `--requirement` lines of a requirement file: (line, file).
fn requirements_included(text: &str) -> Vec<(usize, &str)> {
    text.lines()
        .enumerate()
        .filter_map(|(at, line)| {
            let line = line.split(" #").next().unwrap_or_default().trim();
            let rest = ["-r", "--requirement"]
                .iter()
                .find_map(|flag| line.strip_prefix(flag))
                .filter(|rest| rest.starts_with([' ', '=']))?;
            Some((at + 1, rest.trim_start_matches([' ', '=']).trim()))
        })
        .filter(|(_, file)| !file.is_empty() && !file.contains("://"))
        .collect()
}

/// The lines of a requirement file that install a local folder, with no
/// extras (`[fast]`) and no markers (`; python_version > "3"`).
fn requirements(text: &str) -> Vec<Declared> {
    let mut out = Vec::new();
    for (at, line) in text.lines().enumerate() {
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
        let target = target.split(';').next().unwrap_or_default().trim();
        let (name, url) = match target.split_once(" @ ") {
            Some((name, url)) => (Some(without_extras(name).to_string()), url.trim()),
            None => (None, target),
        };
        let path = url
            .trim_start_matches("file://localhost")
            .trim_start_matches("file://")
            .trim_start_matches("file:");
        let path = without_extras(path);
        let named_file = url.starts_with("file:");
        if (named_file || is_local(path)) && !is_archive(path) && !path.contains("://") {
            out.push(Declared {
                lang: Lang::Python,
                manifest: "requirements.txt".to_string(),
                base: None,
                line: at + 1,
                what: format!("`{line}`"),
                name,
                to: To::Path(path.to_string()),
            });
        }
    }
    out
}

/// A requirement with no extras: `../lib[fast]` is `../lib`.
fn without_extras(text: &str) -> &str {
    let text = text.trim();
    match (text.rfind('['), text.ends_with(']')) {
        (Some(at), true) => text[..at].trim_end(),
        _ => text,
    }
}

/// The local dependencies of a `pyproject.toml`: `tool.uv.sources` with a
/// `path` or `workspace = true`, `tool.poetry.dependencies` with a `path`,
/// and `name @ file:` in `project.dependencies`.
fn pyproject(text: &str) -> Result<Vec<Declared>> {
    let table = text.parse::<toml::Table>()?;
    let tool = table.get("tool");
    let line = |name: &str| line_of(text, &[name]);
    let mut out = Vec::new();
    let uv = tool
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("sources"))
        .and_then(toml::Value::as_table);
    for (name, spec) in uv.into_iter().flatten() {
        // One source, or a list of sources with markers: each one can be the one.
        let specs: Vec<&toml::Value> = match spec.as_array() {
            Some(list) => list.iter().collect(),
            None => vec![spec],
        };
        for spec in specs {
            let to = if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                To::Path(path.to_string())
            } else if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                To::UvWorkspace(name.clone())
            } else {
                continue;
            };
            let said = match &to {
                To::Path(path) => path.clone(),
                _ => "workspace = true".to_string(),
            };
            out.push(Declared {
                lang: Lang::Python,
                manifest: "pyproject.toml".to_string(),
                base: None,
                line: line(name),
                what: format!("`{name}` (`{said}`)"),
                name: Some(name.clone()),
                to,
            });
        }
    }
    // Poetry installs its groups too, by default.
    let poetry = tool.and_then(|t| t.get("poetry"));
    let groups = poetry
        .and_then(|p| p.get("group"))
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|groups| groups.values())
        .filter_map(|group| group.get("dependencies"));
    let poetry_tables = poetry
        .and_then(|p| p.get("dependencies"))
        .into_iter()
        .chain(groups)
        .filter_map(toml::Value::as_table);
    for (name, spec) in poetry_tables.flatten() {
        let Some(path) = spec.get("path").and_then(toml::Value::as_str) else {
            continue;
        };
        out.push(Declared {
            lang: Lang::Python,
            manifest: "pyproject.toml".to_string(),
            base: None,
            line: line(name),
            what: format!("`{name}` (`{path}`)"),
            name: Some(name.clone()),
            to: To::Path(path.to_string()),
        });
    }
    let listed = table
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(toml::Value::as_array);
    for spec in listed.into_iter().flatten().filter_map(toml::Value::as_str) {
        let Some((name, url)) = spec.split_once('@') else {
            continue;
        };
        let Some(path) = url.trim().strip_prefix("file:") else {
            continue;
        };
        let path = path.strip_prefix("//").unwrap_or(path);
        // uv: `file:///${PROJECT_ROOT}/../lib` is from the folder of the project.
        let path = match path.strip_prefix("/${PROJECT_ROOT}") {
            Some(rest) => format!(".{rest}"),
            None => path.to_string(),
        };
        let path = path
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        out.push(Declared {
            lang: Lang::Python,
            manifest: "pyproject.toml".to_string(),
            base: None,
            line: line(spec),
            what: format!("`{spec}`"),
            name: Some(without_extras(name).to_string()),
            to: To::Path(path),
        });
    }
    Ok(out)
}

/// The patterns of the JavaScript workspace whose root is `dir`: the
/// `packages` of its pnpm-workspace.yaml, else the `workspaces` of its
/// package.json. None when `dir` is no workspace root.
fn node_patterns(dir: &Path, bound: &Path) -> Result<Option<Vec<String>>> {
    if let Some(file) = file_in(dir, "pnpm-workspace.yaml", bound) {
        let text = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
        return Ok(Some(yaml_list(&text, "packages")));
    }
    let Some(file) = file_in(dir, "package.json", bound) else {
        return Ok(None);
    };
    let text = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let package: Json =
        serde_json::from_str(&text).with_context(|| format!("{} is not JSON", file.display()))?;
    let workspaces = package.get("workspaces");
    let list = workspaces.and_then(Json::as_array).or_else(|| {
        workspaces
            .and_then(|w| w.get("packages"))
            .and_then(Json::as_array)
    });
    Ok(list.map(|list| {
        list.iter()
            .filter_map(Json::as_str)
            .map(str::to_string)
            .collect()
    }))
}

/// The items of the top list `key` of a YAML file, as pnpm-workspace.yaml has
/// them: a block of `- item` lines, or a `[a, b]` flow list.
fn yaml_list(text: &str, key: &str) -> Vec<String> {
    let unquote = |item: &str| {
        let item = item.split(" #").next().unwrap_or_default().trim();
        item.trim_matches(['"', '\'']).to_string()
    };
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key).and_then(|r| r.strip_prefix(':')) {
            let rest = rest.split(" #").next().unwrap_or_default().trim();
            if let Some(flow) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                return flow
                    .split(',')
                    .map(unquote)
                    .filter(|i| !i.is_empty())
                    .collect();
            }
            inside = true;
            continue;
        }
        if !inside {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        match trimmed.strip_prefix('-') {
            Some(item) if line.starts_with([' ', '-']) => out.push(unquote(item)),
            _ => break,
        }
    }
    out
}

/// The real folder of the JavaScript package `name` of the nearest workspace
/// at or above `from`, in `bound`; None when that workspace has none.
fn node_workspace(from: &Path, name: &str, bound: &Path) -> Result<Option<PathBuf>> {
    for dir in from.ancestors().take_while(|dir| dir.starts_with(bound)) {
        let Some(patterns) = node_patterns(dir, bound)? else {
            continue;
        };
        let members = members(dir, &patterns, bound);
        for member in members {
            let Some(file) = file_in(&member, "package.json", bound) else {
                continue;
            };
            let text =
                fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
            let Ok(package) = serde_json::from_str::<Json>(&text) else {
                continue;
            };
            if package.get("name").and_then(Json::as_str) == Some(name) {
                return Ok(Some(member));
            }
        }
        return Ok(None);
    }
    Ok(None)
}

/// The real folder of the Python package `name` of the nearest uv workspace
/// at or above `from`, in `bound`; None when that workspace has none.
fn uv_workspace(from: &Path, name: &str, bound: &Path) -> Result<Option<PathBuf>> {
    let wanted = python_name(name);
    let project_name = |dir: &Path| -> Result<Option<String>> {
        let Some(file) = file_in(dir, "pyproject.toml", bound) else {
            return Ok(None);
        };
        let text = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
        let table = text
            .parse::<toml::Table>()
            .with_context(|| format!("{} is not TOML", file.display()))?;
        Ok(table
            .get("project")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .map(python_name))
    };
    for dir in from.ancestors().take_while(|dir| dir.starts_with(bound)) {
        let Some(file) = file_in(dir, "pyproject.toml", bound) else {
            continue;
        };
        let text = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
        let table = text
            .parse::<toml::Table>()
            .with_context(|| format!("{} is not TOML", file.display()))?;
        let Some(workspace) = table
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("workspace"))
        else {
            continue;
        };
        let list = |key: &str| -> Vec<String> {
            workspace
                .get(key)
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect()
        };
        let mut patterns = list("members");
        patterns.extend(list("exclude").into_iter().map(|p| format!("!{p}")));
        // The root is a member too.
        let mut candidates = vec![fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())];
        candidates.extend(members(dir, &patterns, bound));
        for member in candidates {
            if project_name(&member)?.as_deref() == Some(wanted.as_str()) {
                return Ok(Some(member));
            }
        }
        return Ok(None);
    }
    Ok(None)
}

/// The real folders of a workspace in `root` that its `patterns` name (a
/// pattern with `!` takes folders out), in `bound`, sorted. At most
/// [`MOST_FOLDERS`] folders visited.
fn members(root: &Path, patterns: &[String], bound: &Path) -> Vec<PathBuf> {
    let mut budget = MOST_FOLDERS;
    let mut expand = |pattern: &str| {
        let parts: Vec<&str> = pattern
            .split(['/', '\\'])
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        let mut out = Vec::new();
        glob(root, &parts, &mut out, &mut budget);
        out
    };
    let mut keep = BTreeSet::new();
    let mut drop = BTreeSet::new();
    for pattern in patterns {
        match pattern.strip_prefix('!') {
            Some(pattern) => drop.extend(expand(pattern)),
            None => keep.extend(expand(pattern)),
        }
    }
    keep.difference(&drop)
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .filter(|dir| dir.starts_with(bound))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The folders under `dir` that the pattern `parts` names: `*` and `?` in a
/// part, `**` for any number of folders. Not into a skipped or hidden folder,
/// nor through a link.
fn glob(dir: &Path, parts: &[&str], out: &mut Vec<PathBuf>, budget: &mut usize) {
    let Some((first, rest)) = parts.split_first() else {
        out.push(dir.to_path_buf());
        return;
    };
    if *first == ".." {
        return; // out of the workspace root
    }
    if !first.contains(['*', '?']) {
        let next = dir.join(first);
        if fs::symlink_metadata(&next).is_ok_and(|m| m.is_dir()) {
            glob(&next, rest, out, budget);
        }
        return;
    }
    if *first == "**" {
        glob(dir, rest, out, budget);
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subfolders: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .filter(|(name, _)| !name.starts_with('.') && !crate::source::SKIP.contains(&name.as_str()))
        .collect();
    subfolders.sort();
    for (name, path) in subfolders {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        if *first == "**" {
            glob(&path, parts, out, budget);
        } else if wildcard(first, &name) {
            glob(&path, rest, out, budget);
        }
    }
}

/// Whether `name` matches the pattern `pattern` with `*` and `?`.
fn wildcard(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((sp, sn)) = star {
            p = sp + 1;
            n = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(wildcard("*", "lib"));
        assert!(wildcard("pkg-*", "pkg-a"));
        assert!(!wildcard("pkg-*", "lib"));
        assert!(wildcard("l?b", "lib"));
        assert!(wildcard("*-x*", "a-x-b"));
    }

    #[test]
    fn python_names() {
        assert_eq!(python_name("Lib_X.y"), "lib-x-y");
        assert!(known(Lang::Python, "III_SDK"));
        assert!(known(Lang::Go, "github.com/iii-hq/iii/sdk/packages/go/iii"));
        assert!(known(Lang::JavaScript, "worker-clients"));
    }

    #[test]
    fn manifests_name_their_local_dependencies() {
        let go = "module w\n\nreplace a => ../a // a fork\nreplace (\n\tb v1 => ./b\n\tc => c.org/c v1.0.0\n\te => \"../local e\"\n)\n";
        let found: Vec<(usize, String)> = go_replaces(go, "go.mod")
            .into_iter()
            .map(|d| (d.line, d.what))
            .collect();
        assert_eq!(
            found,
            [
                (3, "`replace` => `../a`".to_string()),
                (5, "`replace` => `./b`".to_string()),
                (7, "`replace` => `../local e`".to_string()),
            ]
        );
        let work = "go 1.26\n\nuse (\n\t.\n\t../lib\n)\n";
        assert_eq!(go_uses(work).len(), 1);
        let node = r#"{"dependencies": {"x": "file:../x", "y": "^1", "z": "link:./z", "w": "workspace:^"},
            "devDependencies": {"d": "file:../d"}}"#;
        let found: Vec<String> = node_dependencies(node)
            .expect("JSON")
            .into_iter()
            .map(|d| d.what)
            .collect();
        assert_eq!(
            found,
            [
                "`w` (`workspace:^`)",
                "`x` (`file:../x`)",
                "`z` (`link:./z`)"
            ]
        );
        let requirements_txt = "-e ../lib\nrequests==2 # a comment\n./pkg\niii-sdk @ https://x/y.zip#subdirectory=sdk\nwheel @ file:///w/a.whl\nm @ file:///w/m\n";
        let found: Vec<(usize, String)> = requirements(requirements_txt)
            .into_iter()
            .map(|d| (d.line, d.what))
            .collect();
        assert_eq!(
            found,
            [
                (1, "`-e ../lib`".to_string()),
                (3, "`./pkg`".to_string()),
                (6, "`m @ file:///w/m`".to_string()),
            ]
        );
        let toml = "[project]\ndependencies = [\"m @ file:///${PROJECT_ROOT}/../m\", \"n\"]\n\
                    [tool.uv.sources]\nk = { path = \"../k\" }\nl = { git = \"https://x\" }\nv = { workspace = true }\n\
                    [tool.poetry.dependencies]\np = { path = \"../p\" }\n";
        let found: Vec<String> = pyproject(toml)
            .expect("TOML")
            .into_iter()
            .map(|d| d.what)
            .collect();
        assert_eq!(
            found,
            [
                "`k` (`../k`)",
                "`v` (`workspace = true`)",
                "`p` (`../p`)",
                "`m @ file:///${PROJECT_ROOT}/../m`",
            ]
        );
        assert_eq!(
            yaml_list(
                "packages:\n  - 'a/*'\n  - \"b/**\" # all\n  - '!b/x'\nother: 1\n",
                "packages"
            ),
            ["a/*", "b/**", "!b/x"]
        );
        assert_eq!(
            yaml_list("packages: [a, 'b/*']\n", "packages"),
            ["a", "b/*"]
        );
    }
}
