// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The iii SDK that a library takes. A call needs the current client of the
//! SDK, which not each published version has ([`published`]). The Rust and the
//! Go library take the requirement of the `path://` workers of that language
//! in the compose file:
//!
//! ```text
//! one requirement     the library takes it: the worker and the library share one SDK
//! two requirements    FX_BAD_REQUEST: give the workers one requirement (for Cargo,
//!                     `0.28.0-alpha.4` and `=0.28.0-alpha.4` are one: see the next line)
//! none                the SDK version of this iii: 0.29.0 (Rust), v0.29.0 (Go)
//! an alpha in Rust    exactly it: `=0.28.0-alpha.4`, where Cargo reads `0.28.0-alpha.4` as 0.28.1 too
//! can take a version  a warning
//! with no such client
//! ```
//!
//! The JavaScript library names no SDK: npm does not read what the package of a
//! linked folder asks for. A worker whose `package.json` can take a version with
//! no current client gives the warning.
//!
//! Cargo makes two copies of an SDK for two requirements that do not match
//! (`=0.27.1-alpha.1` and `0.28`), and the library then finds no client: its
//! copy has none. Go takes the highest version of each module, so the version
//! of the library must not raise a worker's: it is the one of the workers.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::super::error::FxError;
use super::super::source::{read_toml, relative, workspace_root};
use super::super::target::read_manifest;
use crate::config::{ComposeFile, WorkerSource};

/// The Rust SDK of this tree: its version is the version of iii.
const RUST_MANIFEST: &str = include_str!("../../../../../sdk/packages/rust/iii/Cargo.toml");

/// The module of the Go SDK.
pub const GO_MODULE: &str = "github.com/iii-hq/iii/sdk/packages/go/iii";

/// The keys of a Cargo dependency that say which crate it is. The others
/// (`features`, `optional`, ...) do not.
const SOURCE_KEYS: [&str; 7] = ["version", "path", "git", "branch", "tag", "rev", "registry"];

/// The end of a pseudo-version of Go: a commit, whose SDK can have anything.
static GO_COMMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9]{14}-[0-9a-f]{12}$").expect("a valid regex"));

/// A version of a Go module: `v0.28.0`, `v0.28.0-rc.2`, a pseudo-version.
static GO_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$")
        .expect("a valid regex")
});

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The version of the SDK of this iii: the version of the Rust SDK of its tree.
pub fn tree_version() -> String {
    RUST_MANIFEST
        .parse::<toml::Table>()
        .ok()
        .and_then(|table| {
            table
                .get("package")?
                .get("version")?
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| "0.0.0".into())
}

/// The published SDKs of a version of iii that have the current client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// This version and no other: an alpha is of a feature branch, so a
    /// higher version can be of `main` with less in it.
    Only,
    /// This version and each one after it.
    From,
    /// None: the SDK of this version is published from another source. This
    /// iii is built from source.
    Nowhere,
}

/// The first release, or release candidate, that has the current client. An
/// earlier version that is not an alpha counts as one without it.
const FIRST_RELEASE: Option<&str> = Some("0.29.0-rc.1");

/// The first alpha that has it.
const FIRST_ALPHA: &str = "0.27.1-alpha.2";

/// Which published SDKs have the current client, for the SDK of `version`.
pub fn published(version: &str) -> Published {
    published_since(version, FIRST_RELEASE)
}

/// [`published`], with the first release that has the current client.
pub(super) fn published_since(version: &str, release: Option<&str>) -> Published {
    let parse = |version: &str| semver::Version::parse(version).ok();
    let Some(version) = parse(version) else {
        return Published::Nowhere;
    };
    if version.pre.starts_with("alpha") && Some(&version) >= parse(FIRST_ALPHA).as_ref() {
        Published::Only
    } else if release
        .and_then(parse)
        .is_some_and(|first| version >= first)
    {
        Published::From
    } else {
        Published::Nowhere
    }
}

/// The warning for a library whose SDK can have no current client. `taken`:
/// who takes which version. `ours`: how to take the SDK of the version `tree`.
fn no_client(taken: &str, language: &str, ours: &str, tree: &str) -> String {
    let take = match published(tree) {
        Published::Nowhere => "the SDK of the source of this iii, by its path".into(),
        _ => format!("the SDK of this iii, `{ours}`"),
    };
    format!(
        "{taken}, which can be a version with no current client: the {language} library does not \
         work with one. Give the {language} workers {take}, and call again."
    )
}

/// The `path://` workers of the compose file whose `iii.worker.yaml` has
/// `language`, with their folders, and a warning for each manifest that does
/// not read.
fn workers_of(compose: &ComposeFile, language: &str) -> (Vec<(String, PathBuf)>, Vec<String>) {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    for (worker, container) in &compose.containers {
        let WorkerSource::Path { dir, .. } = &container.worker else {
            continue;
        };
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        match read_manifest(&dir) {
            Ok(Some(manifest)) if manifest.language.as_deref() == Some(language) => {
                out.push((worker.clone(), dir));
            }
            Ok(_) => {}
            Err(error) => warnings.push(format!("`{worker}`: {error}")),
        }
    }
    (out, warnings)
}

/// The one requirement of the workers, or an error for two. Each is found at
/// a place: the worker, as `stock` or `stock` (in `[target.'cfg(unix)'.dependencies]`).
/// Two requirements with one `key` are one.
fn one<T: Clone>(
    found: &[(String, T)],
    key: impl Fn(&T) -> String,
    text: impl Fn(&T) -> String,
    language: &str,
    sdk: &str,
) -> Result<Option<T>, FxError> {
    let Some((first, requirement)) = found.first() else {
        return Ok(None);
    };
    if let Some((other, different)) = found.iter().find(|(_, r)| key(r) != key(requirement)) {
        return Err(bad(format!(
            "{first} takes {sdk} {} and {other} takes {}: the {language} library takes the \
             SDK of the {language} workers, and they must take one. Give them the same requirement.",
            text(requirement),
            text(different)
        )));
    }
    Ok(Some(requirement.clone()))
}

// ---------------------------------------------------------------------------
// Rust
// ---------------------------------------------------------------------------

/// The `iii-sdk` dependency of the Rust library, as a TOML value, from the
/// folder of the library, and warnings.
pub fn rust_requirement(
    compose: &ComposeFile,
    library: &Path,
) -> Result<(toml::Value, Vec<String>), FxError> {
    let (workers, mut warnings) = workers_of(compose, "rust");
    let mut found = Vec::new();
    for (worker, dir) in workers {
        match rust_dependencies(&dir) {
            Ok(requirements) => found.extend(requirements.into_iter().map(|(table, r)| {
                let place = match table {
                    Some(table) => format!("`{worker}` (in `{table}`)"),
                    None => format!("`{worker}`"),
                };
                (place, r)
            })),
            Err(error) => warnings.push(format!(
                "`{worker}`: {error} The Rust library does not read its iii-sdk."
            )),
        }
    }
    let text = |table: &toml::Table| toml::Value::Table(table.clone()).to_string();
    let tree = tree_version();
    let ours = match published(&tree) {
        Published::From => tree.clone(),
        _ => format!("={tree}"),
    };
    let key = |table: &toml::Table| text(&exact_table(table.clone()));
    let worker = one(&found, key, text, "Rust", "iii-sdk")?;
    let taken = match (&worker, found.first()) {
        (Some(_), Some((place, _))) => format!("{place} takes iii-sdk"),
        _ => "no Rust worker takes iii-sdk, and the library takes".into(),
    };
    let requirement = exact_table(worker.unwrap_or_else(|| version_table(&ours)));
    if let Some(version) = registry_version(&requirement)
        && !has_client(&version, FIRST_RELEASE)
    {
        warnings.push(no_client(
            &format!("{taken} `{version}`"),
            "Rust",
            &ours,
            &tree,
        ));
    }
    Ok((library_value(requirement, library), warnings))
}

/// A dependency on a registry with [`exact_alpha`].
fn exact_table(mut requirement: toml::Table) -> toml::Table {
    if let Some(version) = registry_version(&requirement) {
        requirement.insert("version".into(), exact_alpha(&version).into());
    }
    requirement
}

/// The version of a dependency on a registry, not on a folder or a repository.
fn registry_version(requirement: &toml::Table) -> Option<String> {
    if requirement.contains_key("path") || requirement.contains_key("git") {
        return None;
    }
    let version = requirement.get("version")?.as_str()?;
    Some(version.trim().to_string())
}

/// Whether each version that a requirement of Cargo takes has the current
/// client: it is one alpha (`=0.28.0-alpha.4`), or it has a lower bound that is
/// `release` or higher.
fn has_client(requirement: &str, release: Option<&str>) -> bool {
    let parsed = semver::VersionReq::parse(requirement).unwrap_or_default();
    parsed.comparators.iter().any(|bound| {
        match published_since(&version_of(bound).to_string(), release) {
            Published::Only => bound.op == semver::Op::Exact,
            Published::From => !matches!(bound.op, semver::Op::Less | semver::Op::LessEq),
            Published::Nowhere => false,
        }
    })
}

/// The version of a bound: `>=0.28` is 0.28.0.
fn version_of(bound: &semver::Comparator) -> semver::Version {
    let (minor, patch) = (bound.minor.unwrap_or(0), bound.patch.unwrap_or(0));
    let mut version = semver::Version::new(bound.major, minor, patch);
    version.pre = bound.pre.clone();
    version
}

/// A requirement of Cargo that names an alpha as that alpha only: Cargo reads
/// `0.28.0-alpha.4`, `~0.28.0-alpha.4` and `>=0.28.0-alpha.4` as 0.28.1 too.
/// The worker and the library still share one SDK: Cargo takes the version that
/// fits both.
fn exact_alpha(requirement: &str) -> String {
    let parsed = semver::VersionReq::parse(requirement).unwrap_or_default();
    let mut versions = parsed.comparators.iter().map(version_of);
    let alpha = versions.find(|version| {
        parsed.matches(version) && published(&version.to_string()) == Published::Only
    });
    alpha.map_or_else(|| requirement.to_string(), |alpha| format!("={alpha}"))
}

/// An `iii-sdk` dependency, and its table: None for `[dependencies]`, else
/// `[target.'<cfg>'.dependencies]`.
type SdkDependency = (Option<String>, toml::Table);

/// The `iii-sdk` dependencies of the crate in `dir`, each with its keys of
/// [`SOURCE_KEYS`] and an absolute `path`. A `{ workspace = true }` dependency
/// is the one of `[workspace.dependencies]` by its key, read before its package
/// name: `iii = { workspace = true }` can be `iii-sdk`.
fn rust_dependencies(dir: &Path) -> Result<Vec<SdkDependency>, FxError> {
    let manifest = dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let table = read_toml(&manifest)?;
    let mut tables = vec![(None, table.get("dependencies"))];
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for (cfg, target) in targets {
            let name = format!("[target.'{cfg}'.dependencies]");
            tables.push((Some(name), target.get("dependencies")));
        }
    }
    let mut workspace: Option<Option<(PathBuf, toml::Table)>> = None;
    let mut out = Vec::new();
    for (name, dependencies) in tables {
        let Some(dependencies) = dependencies.and_then(toml::Value::as_table) else {
            continue;
        };
        for (key, spec) in dependencies {
            let inherited = spec.get("workspace").and_then(toml::Value::as_bool) == Some(true);
            let (spec, base) = if inherited {
                if workspace.is_none() {
                    workspace = Some(workspace_root(dir, &table)?);
                }
                let Some(Some((root, root_table))) = &workspace else {
                    if key == "iii-sdk" {
                        return Err(bad(format!(
                            "{} takes iii-sdk from a workspace, and no workspace is above it.",
                            manifest.display()
                        )));
                    }
                    continue; // Cargo refuses the crate
                };
                let entry = root_table
                    .get("workspace")
                    .and_then(|workspace| workspace.get("dependencies"))
                    .and_then(|dependencies| dependencies.get(key));
                let Some(entry) = entry else {
                    continue;
                };
                (entry, root.as_path())
            } else {
                (spec, dir)
            };
            let package = spec.get("package").and_then(toml::Value::as_str);
            if package.unwrap_or(key) != "iii-sdk" {
                continue;
            }
            match spec {
                toml::Value::String(version) => out.push((name.clone(), version_table(version))),
                toml::Value::Table(spec) => out.push((name.clone(), source_of(spec, base))),
                _ => {}
            }
        }
    }
    Ok(out)
}

fn version_table(version: &str) -> toml::Table {
    let mut table = toml::Table::new();
    table.insert("version".into(), version.into());
    table
}

/// The keys of [`SOURCE_KEYS`] of a dependency, with its `path` absolute.
fn source_of(spec: &toml::Table, base: &Path) -> toml::Table {
    let mut out = toml::Table::new();
    for key in SOURCE_KEYS {
        let Some(value) = spec.get(key) else {
            continue;
        };
        let value = match (key, value.as_str()) {
            ("path", Some(path)) => {
                let path = base.join(path);
                let path = fs::canonicalize(&path).unwrap_or(path);
                toml::Value::String(path.to_string_lossy().into_owned())
            }
            _ => value.clone(),
        };
        out.insert(key.into(), value);
    }
    out
}

/// The dependency as the Cargo.toml of the library has it: a version alone is
/// a string; a `path` is from the folder of the library.
fn library_value(mut requirement: toml::Table, library: &Path) -> toml::Value {
    if let Some(path) = requirement.get("path").and_then(toml::Value::as_str) {
        let library = fs::canonicalize(library).unwrap_or_else(|_| library.to_path_buf());
        let path = relative(&library, Path::new(path));
        requirement.insert("path".into(), path.into());
    }
    match (requirement.len(), requirement.get("version")) {
        (1, Some(version)) => version.clone(),
        _ => toml::Value::Table(requirement),
    }
}

// ---------------------------------------------------------------------------
// JavaScript
// ---------------------------------------------------------------------------

/// A warning for each JavaScript worker whose `package.json` can take an
/// `iii-sdk` with no current client.
pub fn node_warnings(compose: &ComposeFile) -> Vec<String> {
    node_warnings_at(compose, &tree_version())
}

/// [`node_warnings`] of the iii of the version `tree`. Without `--save-exact`,
/// npm saves `^` and the warning comes again.
fn node_warnings_at(compose: &ComposeFile, tree: &str) -> Vec<String> {
    let ours = format!("npm install --save-exact iii-sdk@{tree}");
    let mut out = Vec::new();
    for language in ["javascript", "typescript"] {
        let (workers, _) = workers_of(compose, language);
        for (worker, dir) in workers {
            let text = fs::read_to_string(dir.join("package.json")).unwrap_or_default();
            let package: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            let Some(range) = package["dependencies"]["iii-sdk"].as_str() else {
                continue;
            };
            if !npm_has_client(range, FIRST_RELEASE) {
                let taken = format!("`{worker}` takes iii-sdk `{range}`");
                out.push(no_client(&taken, "JavaScript", &ours, tree));
            }
        }
    }
    out
}

/// [`has_client`] of a range of npm: a bare version is that version only, a
/// space is an "and", and `||` an "or". A folder, a URL, `workspace:*`,
/// `catalog:`, an alias (`npm:`) and the tag `alpha` count as yes: they do not
/// say a version, or say it in another place or form.
fn npm_has_client(range: &str, release: Option<&str>) -> bool {
    range.contains([':', '/'])
        || range.trim() == "alpha"
        || range.split("||").all(|part| {
            let part = part.split_whitespace().collect::<Vec<_>>().join(", ");
            match semver::Version::parse(part.trim_start_matches(['=', 'v'])) {
                Ok(version) => published_since(&version.to_string(), release) != Published::Nowhere,
                Err(_) => has_client(&part, release),
            }
        })
}

// ---------------------------------------------------------------------------
// Go
// ---------------------------------------------------------------------------

/// The version of the Go SDK that the Go library requires, and warnings.
pub fn go_requirement(compose: &ComposeFile) -> Result<(String, Vec<String>), FxError> {
    let (workers, mut warnings) = workers_of(compose, "go");
    let mut found = Vec::new();
    // The first worker with the SDK of the version: with no `replace`.
    let mut registry = None;
    for (worker, dir) in workers {
        let file = dir.join("go.mod");
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warnings.push(format!(
                    "`{worker}`: cannot read {}: {error}. The Go library does not read its SDK.",
                    file.display()
                ));
                continue;
            }
        };
        let Some(version) = go_required(&text, GO_MODULE) else {
            continue;
        };
        if !GO_VERSION.is_match(&version) {
            warnings.push(format!(
                "`{worker}`: {} requires {GO_MODULE} `{version}`, which is not a version of a \
                 Go module. The Go library does not read it.",
                file.display()
            ));
            continue;
        }
        let worker = format!("`{worker}`");
        if registry.is_none() && !go_replaced(&text, GO_MODULE, &version) {
            registry = Some(format!("{worker} takes {GO_MODULE}"));
        }
        found.push((worker, version));
    }
    let tree = tree_version();
    let ours = format!("v{tree}");
    if found.is_empty() {
        registry = Some(format!(
            "no Go worker takes {GO_MODULE}, and the library takes"
        ));
    }
    let version = one(&found, String::clone, String::clone, "Go", GO_MODULE)?;
    let version = version.unwrap_or(ours.clone());
    if !GO_VERSION.is_match(&version) {
        return Err(bad(format!("`{version}` is not a version of a Go module.")));
    }
    if let Some(taken) = registry
        && !GO_COMMIT.is_match(&version)
        && published(&version[1..]) == Published::Nowhere
    {
        warnings.push(no_client(
            &format!("{taken} `{version}`"),
            "Go",
            &ours,
            &tree,
        ));
    }
    Ok((version, warnings))
}

/// Whether a `go.mod` replaces `module` at `version`: `replace <module> =>
/// ../iii`, one line or in a block, or `<module> <version> => ../iii`, which is
/// for that version only. The version of its `require` is not the one of the
/// SDK then.
fn go_replaced(text: &str, module: &str, version: &str) -> bool {
    text.lines()
        .filter_map(|line| line.split("//").next()?.split_once("=>"))
        .any(|(from, _)| {
            let from = from.trim().trim_start_matches("replace");
            let mut words = from.split_whitespace().map(|word| word.trim_matches('"'));
            words.next() == Some(module) && words.next().is_none_or(|old| old == version)
        })
}

/// The version that a `go.mod` requires of `module`: `require <module> <v>`,
/// one line or in a `require ( ... )` block.
pub fn go_required(text: &str, module: &str) -> Option<String> {
    let mut block = false;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        let item = if block {
            if line == ")" {
                block = false;
                continue;
            }
            line
        } else if let Some(rest) = line.strip_prefix("require") {
            let rest = rest.trim();
            if rest == "(" {
                block = true;
                continue;
            }
            rest
        } else {
            continue;
        };
        let mut words = item.split_whitespace();
        if words.next().map(|word| word.trim_matches('"')) == Some(module) {
            return words.next().map(str::to_string);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_of_the_tree_is_the_version_of_the_rust_sdk() {
        let version = tree_version();
        assert!(semver::Version::parse(&version).is_ok(), "{version}");
        assert!(GO_VERSION.is_match(&format!("v{version}")));
    }

    #[test]
    fn a_published_sdk_has_the_current_client_or_not() {
        // An alpha has it, and says nothing of the versions after it.
        for alpha in ["0.28.0-alpha.4", "0.27.1-alpha.2", "0.28.1-alpha.1"] {
            for release in [None, Some("0.29.0-rc.1")] {
                assert_eq!(published_since(alpha, release), Published::Only, "{alpha}");
            }
        }
        // Each other version is one without it, until a release says that it has it.
        for (version, after) in [
            ("0.27.1-alpha.1", Published::Nowhere),
            ("0.28.1", Published::Nowhere),
            ("0.28.2", Published::Nowhere),
            ("0.29.0-rc.1", Published::From),
            ("0.29.0", Published::From),
            ("1.0.0", Published::From),
        ] {
            assert_eq!(published_since(version, None), Published::Nowhere);
            assert_eq!(published_since(version, Some("0.29.0-rc.1")), after);
        }
        assert_eq!(published("0.28.2"), Published::Nowhere);
        assert_eq!(published("0.29.0-rc.1"), Published::From);
        assert_eq!(published("0.29.0"), Published::From);
    }

    #[test]
    fn a_requirement_of_cargo_for_an_alpha_takes_no_later_release() {
        // Cargo reads `0.28.0-alpha.4` as 0.28.1 too, which has no current client.
        for alpha in [
            "0.28.0-alpha.4",
            "^0.28.0-alpha.4",
            "~0.28.0-alpha.4",
            ">=0.28.0-alpha.4",
            ">=0.28.0-alpha.4, <0.29",
            "=0.28.0-alpha.4",
        ] {
            let exact = exact_alpha(alpha);
            assert_eq!(exact, "=0.28.0-alpha.4", "{alpha}");
            let exact = semver::VersionReq::parse(&exact).expect("a requirement");
            for stable in ["0.28.0", "0.28.1"] {
                let stable = stable.parse().expect("a version");
                assert!(!exact.matches(&stable), "{alpha} takes {stable}");
            }
        }
        for same in [
            "0.29",
            "0.29.0-rc.1",
            "=0.28.1",
            ">0.28.0-alpha.4",
            "<0.29",
            "*",
            "not one",
        ] {
            assert_eq!(exact_alpha(same), same);
        }
        assert!(has_client("=0.28.0-alpha.4", None));
        // Each of these takes 0.28.1, or can.
        for range in [
            "~0.28.0-alpha.4",
            ">=0.28.0-alpha.4",
            ">=0.28.0-alpha.4, <0.29",
            "<0.29",
            "<=0.29.0",
            "0.28",
            "*",
            "not one",
        ] {
            assert!(!has_client(range, None), "{range}");
            assert!(!has_client(range, Some("0.29.0")), "{range}");
        }
        for range in ["0.29", "=0.29.0", ">=0.29.1, <0.31", "~0.30", "1"] {
            assert!(!has_client(range, None), "{range}");
            assert!(has_client(range, Some("0.29.0")), "{range}");
        }
    }

    #[test]
    fn the_warning_of_a_javascript_worker_gives_the_command_that_ends_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("worker-compose.yaml");
        fs::write(&file, "containers:\n  a:\n    worker: path://./a\n").expect("compose");
        fs::create_dir(dir.path().join("a")).expect("folder");
        let manifest = "name: a\nlanguage: typescript\n";
        fs::write(dir.path().join("a/iii.worker.yaml"), manifest).expect("manifest");
        let compose = ComposeFile::load(&file).expect("compose");
        let warned = |range: &str| {
            let package = serde_json::json!({ "dependencies": { "iii-sdk": range } }).to_string();
            fs::write(dir.path().join("a/package.json"), package).expect("package");
            node_warnings_at(&compose, "0.28.0-alpha.4")
        };
        assert_eq!(
            warned("^0.28.0-alpha.4"),
            [
                "`a` takes iii-sdk `^0.28.0-alpha.4`, which can be a version with no current client: \
              the JavaScript library does not work with one. Give the JavaScript workers the SDK of \
              this iii, `npm install --save-exact iii-sdk@0.28.0-alpha.4`, and call again."
            ]
        );
        // What the command saves.
        assert!(warned("0.28.0-alpha.4").is_empty());
    }

    #[test]
    fn a_range_of_npm_that_takes_a_stable_with_no_current_client_is_known() {
        let first = Some("0.29.0");
        // npm installs 0.28.1 for each of these, or can.
        for range in [
            "^0.28.0-alpha.4",
            "~0.28.0-alpha.4",
            ">=0.28.0-alpha.4 <0.29.0",
            "0.28.1",
            "0.28.x",
            "0.28.0-alpha.4 || ^0.28.0",
            "latest",
            "*",
            "",
        ] {
            assert!(!npm_has_client(range, None), "{range}");
            assert!(!npm_has_client(range, first), "{range}");
        }
        for range in [
            "0.28.0-alpha.4",
            "=0.28.0-alpha.4",
            "alpha",
            "file:../../sdk",
            "workspace:*",
            "catalog:",
            "npm:iii-sdk@^0.28.0",
            "github:iii-hq/iii",
        ] {
            assert!(npm_has_client(range, None), "{range}");
        }
        for range in ["^0.29.0", ">=0.29.0 <0.31.0", "0.29.0 || ^0.30.0"] {
            assert!(!npm_has_client(range, None), "{range}");
            assert!(npm_has_client(range, first), "{range}");
        }
    }

    #[test]
    fn a_go_mod_gives_the_version_of_the_sdk() {
        let block = "module w\n\ngo 1.26.0\n\nrequire (\n\tgithub.com/google/uuid v1.6.0\n\t\
                     github.com/iii-hq/iii/sdk/packages/go/iii v0.28.0-rc.4 // indirect\n)\n";
        assert_eq!(
            go_required(block, GO_MODULE).as_deref(),
            Some("v0.28.0-rc.4")
        );
        let line = "module w\nrequire github.com/iii-hq/iii/sdk/packages/go/iii v0.0.0\n\
                    replace github.com/iii-hq/iii/sdk/packages/go/iii => ../iii\n";
        assert_eq!(go_required(line, GO_MODULE).as_deref(), Some("v0.0.0"));
        assert!(go_replaced(line, GO_MODULE, "v0.0.0"));
        assert!(!go_replaced(block, GO_MODULE, "v0.28.0-rc.4"));
        // A `replace` with a version is for that version only.
        for (from, replaced) in [
            ("replace M => ../iii", true),
            ("replace \"M\" v0.28.1 => ../iii", true),
            (
                "replace (\n\tx => y\n\tM v0.28.1 => ../iii // ours\n)",
                true,
            ),
            ("replace(\r\n\tM => ../iii\r\n)", true),
            ("replace M v0.28.0 => ../iii", false),
            ("replace (\n\tM v0.28.0 => ../iii\n)", false),
            ("replace x => M v0.28.1", false),
            ("// replace M => ../iii", false),
        ] {
            let text = format!("module w\n{}\n", from.replace('M', GO_MODULE));
            assert_eq!(go_replaced(&text, GO_MODULE, "v0.28.1"), replaced, "{text}");
        }
        assert!(GO_COMMIT.is_match("v0.28.2-0.20261222000000-abcdef123456"));
        assert_eq!(go_required("module w\n", GO_MODULE), None);
        assert!(!GO_VERSION.is_match("v1.0.0\nrequire x v1"));
        assert!(GO_VERSION.is_match("v0.0.0-20240101000000-abcdef123456"));
    }

    #[test]
    fn a_cargo_dependency_keeps_the_keys_of_its_source() {
        let root = tempfile::tempdir().expect("a temp folder");
        let dir = root.path().join("w");
        fs::create_dir_all(dir.join("sdk")).expect("folder");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"w\"\n\n[dependencies]\n\
             iii = { package = \"iii-sdk\", path = \"sdk\", version = \"0.28.0\", features = [\"x\"] }\n",
        )
        .expect("write");
        let mut found = rust_dependencies(&dir).expect("read");
        assert_eq!(found.len(), 1, "{found:?}");
        let (place, table) = found.remove(0);
        assert_eq!(place, None);
        assert_eq!(table.len(), 2, "{table:?}");
        let library = root.path().join("worker-clients/rust");
        fs::create_dir_all(&library).expect("folder");
        assert_eq!(
            library_value(table, &library).to_string(),
            "{ path = \"../../w/sdk\", version = \"0.28.0\" }"
        );
        assert_eq!(
            library_value(version_table("=0.27.1-alpha.1"), &library).to_string(),
            "\"=0.27.1-alpha.1\""
        );
    }

    /// The SDK dependencies of `member` in a workspace of `root` and `member`.
    fn found_in(root: &str, member: &str) -> Vec<(Option<String>, String)> {
        let folder = tempfile::tempdir().expect("a temp folder");
        let dir = folder.path().join("w");
        fs::create_dir_all(folder.path().join("sdk")).expect("folder");
        fs::create_dir_all(&dir).expect("folder");
        fs::write(folder.path().join("Cargo.toml"), root).expect("write");
        fs::write(dir.join("Cargo.toml"), member).expect("write");
        let sdk = fs::canonicalize(folder.path().join("sdk")).expect("canonical");
        rust_dependencies(&dir)
            .expect("read")
            .into_iter()
            .map(|(place, table)| {
                let text = toml::Value::Table(table).to_string();
                let path = toml::Value::String(sdk.to_string_lossy().into_owned()).to_string();
                (place, text.replace(&path, "<sdk>"))
            })
            .collect()
    }

    #[test]
    fn a_workspace_dependency_is_read_before_its_package_name() {
        let root = "[workspace]\nmembers = [\"w\"]\n\n[workspace.dependencies]\n\
                    iii = { package = \"iii-sdk\", path = \"sdk\" }\nserde = \"1\"\n";
        let member = "[package]\nname = \"w\"\n\n[dependencies]\n\
                      iii = { workspace = true }\nserde = { workspace = true }\n";
        assert_eq!(
            found_in(root, member),
            [(None, "{ path = <sdk> }".to_string())]
        );
        // A direct alias stays an alias; another package of a key `iii` is not the SDK.
        let other = "[workspace]\n\n[workspace.dependencies]\niii = { package = \"other\" }\n";
        assert_eq!(found_in(other, member), []);
    }

    #[test]
    fn a_target_table_gives_an_sdk_too() {
        let root = "[workspace]\n\n[workspace.dependencies]\niii-sdk = \"0.28\"\n";
        let member = "[package]\nname = \"w\"\n\n\
                      [target.'cfg(unix)'.dependencies]\niii-sdk = { workspace = true }\n\n\
                      [target.'cfg(windows)'.dependencies]\niii-sdk = \"0.27\"\n";
        assert_eq!(
            found_in(root, member),
            [
                (
                    Some("[target.'cfg(unix)'.dependencies]".to_string()),
                    "{ version = \"0.28\" }".to_string()
                ),
                (
                    Some("[target.'cfg(windows)'.dependencies]".to_string()),
                    "{ version = \"0.27\" }".to_string()
                ),
            ]
        );
    }
}
