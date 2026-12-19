// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The iii SDK that the Rust and the Go library take: the requirement of the
//! `path://` workers of that language in the compose file.
//!
//! ```text
//! one requirement     the library takes it: the worker and the library share one SDK
//! two requirements    FX_BAD_REQUEST: give the workers one requirement
//! none                the SDK version of this iii: 0.28.0 (Rust), v0.28.0 (Go)
//! ```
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
fn one<T: PartialEq + Clone>(
    found: &[(String, T)],
    text: impl Fn(&T) -> String,
    language: &str,
    sdk: &str,
) -> Result<Option<T>, FxError> {
    let Some((first, requirement)) = found.first() else {
        return Ok(None);
    };
    if let Some((other, different)) = found.iter().find(|(_, r)| r != requirement) {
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
    let requirement = match one(&found, text, "Rust", "iii-sdk")? {
        Some(requirement) => requirement,
        None => {
            let mut table = toml::Table::new();
            table.insert("version".into(), tree_version().into());
            table
        }
    };
    Ok((library_value(requirement, library), warnings))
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
// Go
// ---------------------------------------------------------------------------

/// The version of the Go SDK that the Go library requires, and warnings.
pub fn go_requirement(compose: &ComposeFile) -> Result<(String, Vec<String>), FxError> {
    let (workers, mut warnings) = workers_of(compose, "go");
    let mut found = Vec::new();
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
        found.push((format!("`{worker}`"), version));
    }
    let version = one(&found, |v: &String| v.clone(), "Go", GO_MODULE)?
        .unwrap_or_else(|| format!("v{}", tree_version()));
    if !GO_VERSION.is_match(&version) {
        return Err(bad(format!("`{version}` is not a version of a Go module.")));
    }
    Ok((version, warnings))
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
