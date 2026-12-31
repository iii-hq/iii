// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The crate roots of a folder: the files that Cargo builds with no `mod`. Each
//! `Cargo.toml` of the folder says them, by a path (`[lib] path`, `[[bin]] path`,
//! `build`) or by the names that Cargo finds by itself. A folder with no
//! `Cargo.toml` is one package too.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::Result;
use toml::{Table, Value};

use crate::deps::{Refused, lexical, repository, root_of};
use crate::source::manifests;

/// The names are from the folder: `crates/ui/src/lib.rs`.
pub(crate) struct Roots {
    /// The folder of each package, with a `/` at its end; `""` is the folder itself.
    packages: BTreeSet<String>,
    /// The files that a `Cargo.toml` names by a path.
    named: BTreeSet<String>,
    /// The ones of `named` with `required-features`: Cargo builds them only on request.
    on_request: BTreeSet<String>,
}

impl Roots {
    /// `manifests`: each `Cargo.toml` of `folder`, by its name. One that cannot
    /// be read names no file: see [`broken`].
    pub(crate) fn new(folder: &Path, manifests: &[String]) -> Self {
        let mut out = Roots {
            packages: BTreeSet::from([String::new()]),
            named: BTreeSet::new(),
            on_request: BTreeSet::new(),
        };
        for manifest in manifests {
            let package = manifest.trim_end_matches("Cargo.toml").to_string();
            if let Ok(table) = read(folder, manifest) {
                let paths = lib(&table).into_iter().chain(not_lib(&table));
                out.named.extend(paths.map(|path| plain(&package, path)));
                let on_request = bins(&table).filter(|bin| bin.get("required-features").is_some());
                let paths = on_request.filter_map(|bin| bin.get("path")?.as_str());
                out.on_request
                    .extend(paths.map(|path| plain(&package, path)));
            }
            out.packages.insert(package);
        }
        out
    }

    /// The files that a `Cargo.toml` names, to read also in a folder of tests. Not
    /// a program for the tests: `[[bin]]` with `required-features`.
    pub(crate) fn to_read(&self) -> impl Iterator<Item = &String> {
        self.named.difference(&self.on_request)
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        let by_itself = |package: &String| name.strip_prefix(package).is_some_and(found_by_cargo);
        self.named.contains(name) || self.packages.iter().any(by_itself)
    }
}

/// The `Cargo.toml` with the name `manifest` in `folder`, or why the scan does
/// not read it. The reason has no text of the file.
fn read(folder: &Path, manifest: &str) -> Result<Table, &'static str> {
    let path = folder.join(manifest);
    let real = fs::canonicalize(&path).map_err(|_| "it cannot be read")?;
    let worker = fs::canonicalize(folder).map_err(|_| "it cannot be read")?;
    if !real.starts_with(repository(&worker).unwrap_or_else(|| root_of(&worker))) {
        return Err("it links out of the repository");
    }
    let text = fs::read_to_string(real).map_err(|_| "it cannot be read")?;
    text.parse().map_err(|_| "it is not TOML")
}

/// Each package in the worker `folder` whose `Cargo.toml` the scan cannot read: a
/// crate root that it names can be missing in the scan.
pub(crate) fn broken(folder: &Path) -> Result<Vec<Refused>> {
    let manifests = manifests(folder)?.into_iter();
    let refused = manifests.filter_map(|file| {
        let why = read(folder, &file).err()?;
        Some(Refused {
            what: format!("`{}`", file.trim_end_matches("/Cargo.toml")),
            why: format!("the crate roots of its Cargo.toml are not known, {why}"),
            line: 1,
            file,
        })
    });
    Ok(refused.collect())
}

/// `src/bin/server.rs` and `src/bin/server/main.rs`, not `src/bin/server/other.rs`.
fn found_by_cargo(name: &str) -> bool {
    let bin = name.strip_prefix("src/bin/");
    let bin = bin.map(|bin| bin.strip_suffix("/main.rs").unwrap_or(bin));
    ["src/main.rs", "src/lib.rs", "build.rs"].contains(&name)
        || bin.is_some_and(|bin| !bin.contains('/'))
}

/// The path of `[lib]`.
fn lib(manifest: &Table) -> Option<&str> {
    manifest.get("lib")?.get("path")?.as_str()
}

fn bins(manifest: &Table) -> impl Iterator<Item = &Value> {
    let bins = manifest.get("bin").and_then(Value::as_array);
    bins.into_iter().flatten()
}

/// The paths of the build script and of the binaries.
pub(crate) fn not_lib(manifest: &Table) -> impl Iterator<Item = &str> {
    let build = manifest.get("package").and_then(|p| p.get("build"));
    let bins = bins(manifest).map(|bin| bin.get("path"));
    [build]
        .into_iter()
        .chain(bins)
        .flatten()
        .filter_map(Value::as_str)
}

/// `path` of the package in `folder`, with no `.` and `..`.
pub(crate) fn plain(folder: &str, path: &str) -> String {
    let path = lexical(&Path::new(folder).join(path));
    path.to_string_lossy().replace('\\', "/")
}
