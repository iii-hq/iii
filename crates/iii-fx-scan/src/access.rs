// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Rust calls that rustc refuses, so a call by the same name is of another
//! function: a private function called out of its module, and a call with
//! another number of arguments.
//!
//! ```text
//! no `pub`              the module of the function, and the modules in it
//! pub(crate), pub(..)   its crate
//! pub, a trait's        any code
//! ```
//!
//! rustc checks the visibility at the place of the call, also for the code of
//! a `macro_rules!` or of a procedural macro. An attribute macro can change
//! the function itself (`#[visibility::make(pub)]`, `#[no_mangle]`): only the
//! attributes of [`INERT`] keep the rule.
//!
//! The modules are the files: a file is in the module of each file that can
//! name it, by `mod x;`, `#[path]`, `include!`, or a `mod` in the tokens of a
//! macro. A file that no other one names, and that is no crate root, can be
//! in any module (a macro such as `automod::dir!` names it): no limit.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::lang::Lang;
use crate::source::{Source, attributes, built_parts, in_test_code, parse_rust, rust_string};
use crate::tree::{N, text};

/// The attributes that change neither who can call a function nor its parameters.
const INERT: [&str; 20] = [
    "allow",
    "async_trait",
    "async_trait::async_trait",
    "cfg",
    "cold",
    "deny",
    "deprecated",
    "doc",
    "expect",
    "forbid",
    "inline",
    "instrument",
    "macro_use",
    "must_use",
    "path",
    "rustfmt::skip",
    "tokio::main",
    "tracing::instrument",
    "track_caller",
    "warn",
];

/// The attributes of a whole crate (`#![no_std]`) that change no function.
const INNER: [&str; 8] = [
    "crate_name",
    "crate_type",
    "feature",
    "no_main",
    "no_std",
    "recursion_limit",
    "type_length_limit",
    "windows_subsystem",
];

/// Who can call a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Any,
    Crate,
    Module,
}

pub(crate) fn is_inert(attribute: N) -> bool {
    let path = text(attribute.named().first().copied()).replace(' ', "");
    INERT.contains(&path.as_str())
}

/// The attributes of `item`, and of each item around it, are all in [`INERT`],
/// also the ones in a file or in a module (`#![..]`).
pub(crate) fn inert(item: N) -> bool {
    inert_but(item, |_| false)
}

/// As [`inert`], also with an attribute that `known` accepts.
pub(crate) fn inert_but(item: N, known: impl Fn(N) -> bool) -> bool {
    let mut up = Some(item);
    while let Some(node) = up {
        let mut all = attributes(node);
        if node.is(&["source_file", "declaration_list"]) {
            let inner = (node.named().into_iter())
                .filter(|n| n.kind() == "inner_attribute_item")
                .filter_map(|n| n.named().first().copied());
            all.extend(inner.filter(|a| {
                let path = text(a.named().first().copied());
                !INNER.contains(&path.as_str())
            }));
        }
        if !all.into_iter().all(|a| is_inert(a) || known(a)) {
            return false;
        }
        up = node.parent();
    }
    true
}

/// The function is in a trait, or in an `impl Trait for T`.
pub(crate) fn of_trait(definition: N) -> bool {
    let mut up = definition.parent();
    while let Some(node) = up {
        if node.is(&["trait_item", "impl_item"]) {
            return node.kind() == "trait_item" || node.field("trait").is_some();
        }
        // A function in the body of a method is no method.
        if node.is(&["function_item", "mod_item"]) {
            return false;
        }
        up = node.parent();
    }
    false
}

/// Who can call the function `definition`. A closure has the scope of its
/// `let`, but a caller can give it to another function: any code.
pub(crate) fn access(definition: N) -> Access {
    if definition.kind() != "function_item" {
        return Access::Any;
    }
    let written = definition
        .named()
        .into_iter()
        .find(|n| n.kind() == "visibility_modifier")
        .map(|n| n.text().split_whitespace().collect::<String>());
    match written.as_deref() {
        Some("pub") => Access::Any,
        _ if of_trait(definition) || !inert(definition) => Access::Any,
        None | Some("pub(self)" | "pub(inself)") => Access::Module,
        Some(_) => Access::Crate,
    }
}

/// Who can name a field of the struct `item`; the fields of a tuple struct
/// (`field`, their list) together. A variant of an `enum` has the scope of it.
pub(crate) fn field_access(item: N, field: N) -> Access {
    if item.kind() == "enum_variant" || !inert(field) {
        return Access::Any;
    }
    let written: Vec<String> = (field.named().into_iter())
        .filter(|n| n.kind() == "visibility_modifier")
        .map(|n| n.text().split_whitespace().collect())
        .collect();
    let private = |v: &String| ["pub(self)", "pub(inself)"].contains(&v.as_str());
    match written.iter().any(|v| v == "pub") {
        true => Access::Any,
        false if written.iter().all(private) => Access::Module,
        false => Access::Crate,
    }
}

/// The number of parameters of a function, `self` counted; None when the scan
/// is not sure: a closure, an attribute on a parameter (`#[cfg(unix)]`), `...`.
pub(crate) fn parameters(definition: N) -> Option<usize> {
    let parameters = definition
        .field("parameters")
        .filter(|_| definition.kind() == "function_item" && inert(definition))
        .map(built_parts)?;
    parameters
        .iter()
        .all(|p| p.is(&["parameter", "self_parameter"]))
        .then_some(parameters.len())
}

/// The number of arguments of the call whose callee is the name `name`, the
/// receiver of `x.f()` counted; None for a name that is no callee, a call in
/// the tokens of a macro, or an attribute on an argument (`#[cfg(unix)]`).
pub(crate) fn arguments(name: N) -> Option<usize> {
    let mut callee = name;
    let mut receiver = 0;
    if name.kind() == "field_identifier" {
        callee = name.parent()?;
        receiver = 1;
    }
    let mut call = callee.parent()?;
    if call.kind() == "generic_function" {
        callee = call;
        call = call.parent()?;
    }
    if call.kind() != "call_expression" || !call.field("function")?.same(callee) {
        return None;
    }
    let arguments = built_parts(call.field("arguments")?);
    (!arguments.iter().any(|a| a.is(&["attribute_item", "ERROR"])))
        .then_some(arguments.len() + receiver)
}

/// The files that a file can be a module of (see the module text).
pub(crate) struct Places {
    /// For each file, the files that name it.
    parents: Vec<HashSet<usize>>,
    /// For each file, itself and the files whose modules hold it; None when
    /// the scan is not sure of them.
    around: Vec<Option<HashSet<usize>>>,
    /// The crates of these files: two for a file that another crate names too.
    crates: Vec<HashSet<usize>>,
    /// The names in the modules that the scan does not read, as
    /// `src/examples/mod.rs`, `src/load_test.rs` or a `#[path]` out of the
    /// worker; None when it does not know the file of one.
    hidden: Option<HashSet<String>>,
}

impl Places {
    /// `admitted`: the real files that the `source` of the worker has.
    pub(crate) fn new(
        files: &[Source],
        roots: &[N],
        crate_of: &[usize],
        admitted: &BTreeSet<PathBuf>,
    ) -> Self {
        let by_name: HashMap<&str, usize> = files
            .iter()
            .enumerate()
            .map(|(file, src)| (src.name.as_str(), file))
            .collect();
        let mut parents = vec![HashSet::new(); files.len()];
        let read: HashSet<PathBuf> = (files.iter())
            .filter_map(|file| file.path.canonicalize().ok())
            .collect();
        let mut hidden = Some(HashSet::new());
        for (file, &root) in roots.iter().enumerate() {
            if files[file].lang() != Lang::Rust {
                continue;
            }
            let mut named = Named::default();
            named.read(root);
            for module in &named.modules {
                let mut found = false;
                for name in module.files(&files[file].name) {
                    if let Some(&child) = by_name.get(name.as_str()) {
                        parents[child].insert(file);
                        found = true;
                    }
                }
                if module.of_tests
                    || found && module.paths.is_empty()
                    || is_build_script(&files[file].name)
                {
                    continue;
                }
                let words = module.words(&files[file].path, &read, admitted);
                hidden = hidden.zip(words).map(|(mut all, words)| {
                    all.extend(words);
                    all
                });
            }
            for (path, included) in named.paths {
                for child in (0..files.len()).filter(|&c| ends_with_path(&files[c].name, &path)) {
                    parents[child].insert(file);
                    if included {
                        // The code of the two files is in one module.
                        parents[file].insert(child);
                    }
                }
            }
        }
        let around: Vec<Option<HashSet<usize>>> = (0..files.len())
            .map(|file| {
                let mut seen = HashSet::from([file]);
                let mut todo = vec![file];
                while let Some(current) = todo.pop() {
                    if parents[current].is_empty() && !files[current].root {
                        return None;
                    }
                    todo.extend(parents[current].iter().filter(|&&p| seen.insert(p)));
                }
                Some(seen)
            })
            .collect();
        let crates = around
            .iter()
            .map(|files| files.iter().flatten().map(|&f| crate_of[f]).collect())
            .collect();
        Places {
            parents,
            around,
            crates,
            hidden,
        }
    }

    /// The files with the `mod` of the file `file`; none for a crate root, and
    /// for a file that the scan finds no `mod` for.
    pub(crate) fn parents(&self, file: usize) -> &HashSet<usize> {
        &self.parents[file]
    }

    /// Whether the file `file` is in the module of the file `module`, or can be.
    pub(crate) fn holds(&self, module: usize, file: usize) -> bool {
        (self.around[file].as_ref()).is_none_or(|files| files.contains(&module))
    }

    /// Whether a module that the scan does not read can have the name `name`.
    pub(crate) fn hides(&self, name: &str) -> bool {
        (self.hidden.as_ref()).is_none_or(|words| words.contains(name))
    }

    /// Whether code of the file `from` can call a function of the file `to`.
    pub(crate) fn sees(&self, from: usize, to: usize, access: Access) -> bool {
        if from == to || access == Access::Any {
            return true;
        }
        let (Some(around), Some(_)) = (&self.around[from], &self.around[to]) else {
            return true;
        };
        match access {
            Access::Any => true,
            Access::Module => around.contains(&to),
            Access::Crate => !self.crates[from].is_disjoint(&self.crates[to]),
        }
    }
}

/// The `build.rs` of a package: its modules are not in the worker.
fn is_build_script(name: &str) -> bool {
    let mut parts = name.rsplit('/');
    parts.next() == Some("build.rs") && !parts.any(|folder| folder == "src")
}

/// `name` is the file of `path`, as it is written: by its last part, and for a
/// `mod.rs` its folder too, as `..` and `concat!` change the parts before.
pub(crate) fn ends_with_path(name: &str, path: &str) -> bool {
    let last = |path: &str| {
        let parts: Vec<String> = path.split(['/', '\\']).map(str::to_string).collect();
        let keep = if path.ends_with("mod.rs") { 2 } else { 1 };
        parts[parts.len().saturating_sub(keep)..].to_vec()
    };
    last(name) == last(path)
}

/// A `mod x;`.
pub(crate) struct Module {
    /// With the inline modules around it: `["a", "x"]`.
    parts: Vec<String>,
    pub(crate) of_tests: bool,
    /// The files that its `#[path]` can name; `""` for one that the scan cannot read.
    pub(crate) paths: Vec<String>,
}

impl Module {
    /// The files that the module can be, for a `mod` in the file `file`: a
    /// `mod.rs` and a crate root have their modules beside them, another file
    /// `y.rs` has them in `y/`. The two are given for each file.
    fn files(&self, file: &str) -> Vec<String> {
        let (dir, name) = file.rsplit_once('/').unwrap_or(("", file));
        let stem = name.strip_suffix(".rs").unwrap_or(name);
        let mut out = Vec::new();
        for start in [vec![dir], vec![dir, stem]] {
            let mut parts: Vec<&str> = start.into_iter().filter(|p| !p.is_empty()).collect();
            parts.extend(self.parts.iter().map(String::as_str));
            let path = parts.join("/");
            out.push(format!("{path}.rs"));
            out.push(format!("{path}/mod.rs"));
        }
        out
    }

    /// The files that are there and that the module can be, for a `mod` in
    /// the file at `file`, also by its `#[path]`.
    pub(crate) fn on_disk(&self, file: &Path) -> Vec<PathBuf> {
        let named = self.files(&file.to_string_lossy());
        let mut out: Vec<PathBuf> = named.iter().map(PathBuf::from).collect();
        if !self.paths.is_empty() {
            // The path is from the folder of the file, or of the inline modules.
            let below = named.iter().map(|name| Path::new(name).parent());
            let folders: Vec<&Path> = below.chain([file.parent()]).flatten().collect();
            for path in &self.paths {
                out.extend(folders.iter().map(|folder| folder.join(path)));
            }
        }
        out.retain(|path| path.is_file());
        out
    }

    /// The names in its files that are not in `read`; None when there is no
    /// file, when one has a module of its own, or when one is not `admitted`: the
    /// scan does not open that one.
    fn words(
        &self,
        file: &Path,
        read: &HashSet<PathBuf>,
        admitted: &BTreeSet<PathBuf>,
    ) -> Option<Vec<String>> {
        if self.paths.iter().any(String::is_empty) {
            return None;
        }
        let mut out = Vec::new();
        let mut found = false;
        for path in self.on_disk(file) {
            found = true;
            let real = fs::canonicalize(&path).ok()?;
            if read.contains(&real) {
                continue;
            }
            if !admitted.contains(&real) {
                return None;
            }
            let code = fs::read(&path).ok()?;
            let tree = parse_rust(&path, &code).ok()?;
            for node in N::new(tree.root_node(), &code).walk() {
                let more = match node.kind() {
                    "mod_item" => node.field("body").is_none(),
                    // In the tokens of a macro.
                    "mod" => node.parent().is_some_and(|p| p.kind() == "token_tree"),
                    _ => false,
                };
                let name = node.is(&[
                    "identifier",
                    "field_identifier",
                    "shorthand_field_identifier",
                    "type_identifier",
                    "metavariable",
                ]);
                if !name && !more || in_test_code(node) {
                    continue;
                }
                if more || node.text() == "include" {
                    return None;
                }
                out.push(node.text());
            }
        }
        found.then_some(out)
    }
}

/// The modules and the files that a file names.
#[derive(Default)]
pub(crate) struct Named {
    pub(crate) modules: Vec<Module>,
    /// A path that a `#[path]` or an `include!` writes: (the path, an `include!`).
    paths: Vec<(String, bool)>,
    /// The paths of `paths` that are in a macro.
    pub(crate) in_macros: Vec<String>,
}

impl Named {
    pub(crate) fn read(&mut self, root: N) {
        for node in root.walk() {
            match node.kind() {
                "mod_item" if node.field("body").is_none() => self.module(node),
                "macro_invocation" | "macro_definition" => {
                    let tokens: Vec<N> = node.walk().collect();
                    let include = tokens
                        .iter()
                        .any(|t| t.kind() == "identifier" && t.text() == "include");
                    if !include && !tokens.iter().any(|t| t.kind() == "mod") {
                        continue;
                    }
                    let before = self.paths.len();
                    for (at, token) in tokens.iter().enumerate() {
                        if let Some(path) = rust_path(*token) {
                            self.paths.push((path, include));
                        }
                        if token.kind() == "mod"
                            && let Some(next) = tokens.get(at + 1)
                        {
                            let name = plain(&next.text());
                            self.paths.push((format!("{name}.rs"), false));
                            self.paths.push((format!("{name}/mod.rs"), false));
                        }
                    }
                    let found = self.paths[before..].iter().map(|(path, _)| path.clone());
                    self.in_macros.extend(found);
                }
                _ => {}
            }
        }
    }

    fn module(&mut self, item: N) {
        let name = plain(&text(item.field("name")));
        let mut parts = vec![name.clone()];
        let mut moved = false;
        let mut paths = Vec::new();
        let mut up = Some(item);
        while let Some(node) = up {
            if node.kind() == "mod_item" {
                if !node.same(item) {
                    parts.insert(0, plain(&text(node.field("name"))));
                }
                for attribute in attributes(node) {
                    // Also in a `#[cfg_attr(unix, path = "x.rs")]`.
                    let before = paths.len();
                    let mut names = false;
                    for token in attribute.walk() {
                        names |= token.text() == "path";
                        paths.extend(rust_path(token));
                    }
                    if names && paths.len() == before {
                        paths.push(String::new());
                    }
                    moved |= names;
                }
            }
            up = node.parent();
        }
        self.paths.extend(paths.iter().map(|p| (p.clone(), false)));
        if moved {
            self.paths.push((format!("{name}.rs"), false));
            self.paths.push((format!("{name}/mod.rs"), false));
        }
        self.modules.push(Module {
            parts,
            of_tests: in_test_code(item),
            paths,
        });
    }
}

/// `r#type` is the module `type`.
fn plain(name: &str) -> String {
    name.strip_prefix("r#").unwrap_or(name).to_string()
}

/// The text of a string that is the path of a Rust file.
fn rust_path(node: N) -> Option<String> {
    rust_string(node).filter(|path| path.ends_with(".rs"))
}
