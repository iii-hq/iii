// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The modules that are surely no code of the worker: `dayjs`, `node:fs`, `toolz`. The default
//! import of one is not the default export of a file of the worker, and `import { get as g }`
//! of one is not its function `get`. A module that a setting can give to a file, as the
//! `paths` of a `tsconfig.json`, is code of the worker here.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value as Json;

use super::Lang;
use crate::deps::repository;
use crate::source::Source;

/// The modules of Node that an import can name with no `node:`.
const NODE: &str = "assert async_hooks buffer child_process cluster console constants crypto \
    dgram diagnostics_channel dns domain events fs http http2 https inspector module net os path \
    perf_hooks process punycode querystring readline stream string_decoder timers tls tty url \
    util v8 vm worker_threads zlib";

#[derive(Default)]
pub(crate) struct Packages {
    /// The names of the files and the folders of the code, and for JavaScript the words of
    /// the settings and the names of the local packages.
    own: HashSet<String>,
    /// JavaScript: what each `package.json` takes from a registry. None: there is no setting.
    registry: Option<HashSet<String>>,
    /// Python: a setting gives a folder the name of another module.
    renamed: bool,
}

impl Packages {
    /// The packages of the worker in `folder`, with the code `files`.
    pub(crate) fn new(folder: &Path, files: &[Source]) -> Self {
        let mut out = Self::default();
        let real = |path: &Path| fs::canonicalize(path).unwrap_or(path.to_path_buf());
        let real_folder = real(folder);
        let bound = repository(&real_folder).unwrap_or(real_folder);
        let mut dirs = BTreeSet::new();
        for file in files {
            if matches!(file.lang(), Lang::JavaScript | Lang::Python) {
                // Also a folder that is a link: `lib` with the files of `../shared`.
                for (file, bound) in [(&real(&file.path), &*bound), (&file.path, folder)] {
                    let around = file.ancestors().skip(1);
                    let around = around.take_while(|dir| dir.starts_with(bound));
                    dirs.extend(around.map(Path::to_path_buf));
                }
            }
        }
        for dir in dirs {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            out.own.insert(name.into_owned());
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                out.add(&entry.file_name().to_string_lossy(), &entry.path());
            }
        }
        out
    }

    /// Adds the file or the folder `name`.
    fn add(&mut self, name: &str, path: &Path) {
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let first = name.split('.').next().unwrap_or_default();
        self.own.extend([stem, first].map(str::to_string));
        let read = || {
            let text = fs::read(path).unwrap_or_default();
            String::from_utf8_lossy(&text).into_owned()
        };
        match name {
            "package.json" => self.add_package(&serde_json::from_str(&read()).unwrap_or_default()),
            "pyproject.toml" | "setup.cfg" | "setup.py" => {
                let text = read();
                let has = |word: &str| text.contains(word);
                self.renamed |= has("package-dir") || has("package_dir") || has("force-include");
                self.renamed |= has("hatch") && has("sources");
            }
            _ => {
                let settings = ["tsconfig", "jsconfig", "deno", "import", "pnpm-workspace"];
                let config = settings.iter().any(|start| name.starts_with(start))
                    && [".json", ".jsonc", ".yaml"]
                        .iter()
                        .any(|end| name.ends_with(end));
                if config || name.contains(".config.") || name.starts_with(".babelrc") {
                    self.registry.get_or_insert_default();
                    let text = read();
                    let word = |c: char| c.is_alphanumeric() || "_$-.".contains(c);
                    let words = text.split(|c| !word(c)).filter(|word| !word.is_empty());
                    self.own.extend(words.map(str::to_string));
                }
            }
        }
    }

    fn add_package(&mut self, package: &Json) {
        const LOCAL: [&str; 7] = ["file:", "link:", "portal:", "workspace:", ".", "/", "~/"];
        let registry = self.registry.get_or_insert_default();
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
                        registry.insert(name.clone());
                    }
                    _ => todo.push((name, value)),
                }
            }
        }
    }

    /// The module `module` of an import is no code of the worker.
    pub(super) fn has(&self, lang: Lang, module: &str) -> bool {
        if module.is_empty() || module.starts_with(['.', '/', '#', '~', '$']) {
            return false;
        }
        if lang == Lang::Python {
            let first = module.split('.').next().unwrap_or_default();
            return !self.renamed && !self.own.contains(first);
        }
        if module.starts_with("node:") {
            return true;
        }
        let parts = if module.starts_with('@') { 2 } else { 1 };
        let name = module.split('/').take(parts).collect::<Vec<_>>().join("/");
        let known =
            |all: &HashSet<String>| all.contains(&name) || NODE.split(' ').any(|node| node == name);
        !module.starts_with("@/")
            && !self.own.contains(&last_part(&name))
            && self.registry.as_ref().is_none_or(known)
    }
}

/// `store` of `@acme/store`.
fn last_part(name: &str) -> String {
    name.rsplit('/').next().unwrap_or_default().to_string()
}
