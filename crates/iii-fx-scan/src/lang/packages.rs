// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The modules that are surely no code of the worker: `dayjs`, `node:fs`, `toolz`. The default
//! import of one is not the default export of a file of the worker, and `import { get as g }`
//! of one is not its function `get`. A module that a setting can give to a file, as the
//! `paths` of a `tsconfig.json`, is code of the worker here.
//!
//! The settings are the ones in the folders of the code, up to the folder of its package (the
//! worker, or a local dependency). Each one is in the `source` of `interface.json` (see
//! [`crate::setting_files`]), so a change of it makes the file stale.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::Value as Json;

use super::Lang;
use crate::deps::repository;
use crate::source::Source;

/// The modules of Node that an import can name with no `node:`.
const NODE: &str = "assert async_hooks buffer child_process cluster console constants crypto \
    dgram diagnostics_channel dns domain events fs http http2 https inspector module net os path \
    perf_hooks process punycode querystring readline stream string_decoder timers tls tty url \
    util v8 vm worker_threads zlib";

/// The modules of the packages of the SDK in Python, and its packages for JavaScript.
const PYTHON_SDK: [&str; 3] = [super::python::SDK, "iii_helpers", "iii_observability"];
const NODE_SDK: [&str; 4] = [
    super::javascript::SDK,
    "iii-browser-sdk",
    "@iii-dev/helpers",
    "@iii-dev/observability",
];

/// The most bytes of a setting.
const MOST_BYTES: u64 = 1 << 20;

#[derive(Default)]
pub(crate) struct Packages {
    /// The names of the files and the folders of the code, and for JavaScript the words of
    /// the settings and the names of the local packages.
    own: HashSet<String>,
    /// The names of the folder of each package, and of the folders above it in the repository.
    above: HashSet<String>,
    /// JavaScript: what each `package.json` takes from a registry.
    registry: HashSet<String>,
    /// Python: a setting gives a folder the name of another module.
    renamed: bool,
    /// The scan cannot read a setting, or a file is a link out of its package: no module is
    /// surely a package.
    unsure: bool,
}

impl Packages {
    /// The packages of a worker with the code `files`, each with the folder of its package.
    pub(crate) fn new<'f>(files: impl Iterator<Item = (&'f Path, &'f Source)>) -> Self {
        let mut out = Self::default();
        let real = |path: &Path| fs::canonicalize(path).unwrap_or(path.to_path_buf());
        let mut packages: BTreeMap<&Path, Vec<&str>> = BTreeMap::new();
        for (folder, file) in files {
            if !matches!(file.lang(), Lang::JavaScript | Lang::Python) {
                continue;
            }
            let (real_file, real_folder) = (real(&file.path), real(folder));
            out.unsure |= !real_file.starts_with(&real_folder);
            let bound = repository(&real_folder).unwrap_or_else(|| real_folder.clone());
            for (path, bound, package) in [
                (&real_file, &*bound, &*real_folder),
                (&file.path, folder, folder),
            ] {
                // The code imports the folder of the package by its name: `from store import db`.
                let is_module = *path == package.join("__init__.py");
                for part in path.ancestors().take_while(|part| part.starts_with(bound)) {
                    let Some(name) = part.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
                    let names = [name, stem, name.split('.').next().unwrap_or_default()];
                    let is_own = part.starts_with(package) && (part != package || is_module);
                    let names_of = if is_own { &mut out.own } else { &mut out.above };
                    names_of.extend(names.map(str::to_string));
                }
            }
            let inner = file.path.strip_prefix(folder).ok().and_then(Path::to_str);
            packages.entry(folder).or_default().extend(inner);
        }
        for (folder, files) in packages {
            for (path, bytes) in settings(folder, files.into_iter()) {
                match bytes {
                    Ok(bytes) => out.add(&path, &String::from_utf8_lossy(&bytes)),
                    Err(_) => out.unsure = true,
                }
            }
        }
        out
    }

    /// Adds the setting `path` with this text.
    fn add(&mut self, path: &Path, text: &str) {
        match path.file_name().and_then(|name| name.to_str()) {
            Some("package.json") => {
                self.add_package(&serde_json::from_str(text).unwrap_or_default());
            }
            Some("pyproject.toml" | "setup.cfg" | "setup.py") => {
                let has = |word: &str| text.contains(word);
                self.renamed |= has("package-dir") || has("package_dir") || has("force-include");
                self.renamed |= has("hatch") && has("sources");
            }
            _ => {
                let word = |c: char| c.is_alphanumeric() || "_$-.".contains(c);
                let words = text.split(|c| !word(c)).filter(|word| !word.is_empty());
                self.own.extend(words.map(str::to_string));
            }
        }
    }

    fn add_package(&mut self, package: &Json) {
        const LOCAL: [&str; 7] = ["file:", "link:", "portal:", "workspace:", ".", "/", "~/"];
        self.own.extend(package["name"].as_str().map(last_part));
        let mut todo = vec![("", package)];
        while let Some((of, table)) = todo.pop() {
            for (name, value) in table.as_object().into_iter().flatten() {
                match value.as_str() {
                    // `"overrides": { "dayjs": "file:./clock" }`, `"browser": { "ws": "./ws.js" }`
                    Some(value) if LOCAL.iter().any(|start| value.starts_with(start)) => {
                        self.own.insert(last_part(name));
                    }
                    Some(_) if of.ends_with("ependencies") => {
                        self.registry.insert(name.clone());
                    }
                    _ => todo.push((name, value)),
                }
            }
        }
    }

    /// A `package.json` takes the JavaScript module from a registry. Another setting can still
    /// give its name to a file.
    pub(super) fn registered(&self, module: &str) -> bool {
        self.registry.contains(&package_of(module))
    }

    /// The module `module` of an import is no code of the worker.
    pub(super) fn has(&self, lang: Lang, module: &str) -> bool {
        let relative = module.is_empty() || module.starts_with(['.', '/', '#', '~', '$']);
        if relative || self.unsure {
            return false;
        }
        if lang == Lang::Python {
            let first = module.split('.').next().unwrap_or_default();
            return !self.renamed && !self.names(first, PYTHON_SDK.contains(&first));
        }
        if module.starts_with("node:") {
            return true;
        }
        let name = package_of(module);
        // With no `package.json` in the worker, one above it can give the name to a file.
        let known = self.registry.contains(&name) || NODE.split(' ').any(|node| node == name);
        let is_sdk = NODE_SDK.contains(&&*name);
        !module.starts_with("@/") && !self.names(&last_part(&name), is_sdk) && known
    }

    /// The name is one of the code of the worker, or of a folder above it. The name of such a
    /// folder says nothing of a package of the SDK: a clone of a repository can have any name.
    fn names(&self, name: &str, is_sdk: bool) -> bool {
        self.own.contains(name) || !is_sdk && self.above.contains(name)
    }
}

/// The package of a JavaScript module: `@iii-dev/helpers` of `@iii-dev/helpers/http`.
fn package_of(module: &str) -> String {
    let parts = if module.starts_with('@') { 2 } else { 1 };
    module.split('/').take(parts).collect::<Vec<_>>().join("/")
}

/// Whether a file of this name can give a module another name.
pub fn is_setting(name: &str) -> bool {
    const FILES: [&str; 4] = ["package.json", "pyproject.toml", "setup.cfg", "setup.py"];
    const STARTS: [&str; 5] = ["tsconfig", "jsconfig", "deno", "import", "pnpm-workspace"];
    const CODE: [&str; 8] = [
        ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".json", ".jsonc",
    ];
    let ends = |all: &[&str]| all.iter().any(|end| name.ends_with(end));
    FILES.contains(&name)
        || STARTS.iter().any(|start| name.starts_with(start)) && ends(&[".json", ".jsonc", ".yaml"])
        || name.contains(".config.") && ends(&CODE)
        || name.starts_with(".babelrc")
}

/// The settings of the JavaScript and Python code `files` (paths in `folder`), with their
/// bytes: the ones in the folder of a file, and in each folder above it up to `folder`.
pub(crate) fn settings<'n>(
    folder: &Path,
    files: impl Iterator<Item = &'n str>,
) -> BTreeMap<PathBuf, io::Result<Vec<u8>>> {
    let files = files.map(|file| folder.join(file));
    let dirs: BTreeSet<PathBuf> = files
        .flat_map(|file| {
            let around = file.ancestors().skip(1);
            let around = around.take_while(|dir| dir.starts_with(folder));
            around.map(Path::to_path_buf).collect::<Vec<_>>()
        })
        .collect();
    let mut out = BTreeMap::new();
    for entry in (dirs.iter().flat_map(fs::read_dir).flatten()).flatten() {
        if entry.file_name().to_str().is_some_and(is_setting) {
            let path = entry.path();
            let bytes = read(folder, &path);
            out.insert(path, bytes);
        }
    }
    out
}

/// The bytes of the setting `path`: a regular file whose real path is in `folder`.
fn read(folder: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let real = fs::canonicalize(path)?;
    // Not a pipe or a device: to open one can wait for ever.
    if !real.starts_with(fs::canonicalize(folder)?) || !fs::metadata(&real)?.is_file() {
        return Err(io::Error::other("it is no file of the package"));
    }
    let mut bytes = Vec::new();
    let file = fs::File::open(&real)?;
    file.take(MOST_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MOST_BYTES {
        return Err(io::Error::other("it is too large"));
    }
    Ok(bytes)
}

/// `store` of `@acme/store`.
fn last_part(name: &str) -> String {
    name.rsplit('/').next().unwrap_or_default().to_string()
}
