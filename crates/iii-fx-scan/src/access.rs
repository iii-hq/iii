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

use std::collections::{HashMap, HashSet};

use crate::lang::Lang;
use crate::source::{Source, attributes};
use crate::tree::{N, text, unquote};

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

/// Who can call a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Any,
    Crate,
    Module,
}

/// The attributes of `item`, and of each item around it, are all in [`INERT`].
pub(crate) fn inert(item: N) -> bool {
    let mut up = Some(item);
    while let Some(node) = up {
        let known = attributes(node).into_iter().all(|attribute| {
            let path = text(attribute.named().first().copied()).replace(' ', "");
            INERT.contains(&path.as_str())
        });
        if !known {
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

/// The number of parameters of a function, `self` counted; None when the scan
/// is not sure: a closure, an attribute on a parameter (`#[cfg]`), `...`.
pub(crate) fn parameters(definition: N) -> Option<usize> {
    let parameters = definition
        .field("parameters")
        .filter(|_| definition.kind() == "function_item" && inert(definition))?
        .named_without(&["comment"]);
    parameters
        .iter()
        .all(|p| p.is(&["parameter", "self_parameter"]))
        .then_some(parameters.len())
}

/// The number of arguments of the call whose callee is the name `name`, the
/// receiver of `x.f()` counted; None for a name that is no callee, a call in
/// the tokens of a macro, or an attribute on an argument.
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
    let arguments = call.field("arguments")?.named_without(&["comment"]);
    (!arguments.iter().any(|a| a.is(&["attribute_item", "ERROR"])))
        .then_some(arguments.len() + receiver)
}

/// The files that a file can be a module of (see the module text).
pub(crate) struct Places {
    /// For each file, itself and the files whose modules hold it; None when
    /// the scan is not sure of them.
    around: Vec<Option<HashSet<usize>>>,
    /// The crates of these files: two for a file that another crate names too.
    crates: Vec<HashSet<usize>>,
}

impl Places {
    pub(crate) fn new(files: &[Source], roots: &[N], crate_of: &[usize]) -> Self {
        let by_name: HashMap<&str, usize> = files
            .iter()
            .enumerate()
            .map(|(file, src)| (src.name.as_str(), file))
            .collect();
        let mut parents = vec![HashSet::new(); files.len()];
        for (file, &root) in roots.iter().enumerate() {
            if files[file].lang() != Lang::Rust {
                continue;
            }
            let mut named = Named::default();
            named.read(root);
            for module in named.modules {
                for name in module.files(&files[file].name) {
                    if let Some(&child) = by_name.get(name.as_str()) {
                        parents[child].insert(file);
                    }
                }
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
                    if parents[current].is_empty() && !is_root(&files[current].name) {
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
        Places { around, crates }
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

/// A crate root that Cargo finds by itself, in the worker or in a crate of it.
fn is_root(name: &str) -> bool {
    let name = format!("/{name}");
    ["/src/main.rs", "/src/lib.rs", "/build.rs"]
        .iter()
        .any(|root| name.ends_with(root))
        || name.contains("/src/bin/")
}

/// `name` is the file of `path`, as it is written: by its last part, and for a
/// `mod.rs` its folder too, as `..` and `concat!` change the parts before.
fn ends_with_path(name: &str, path: &str) -> bool {
    let last = |path: &str| {
        let parts: Vec<String> = path.split(['/', '\\']).map(str::to_string).collect();
        let keep = if path.ends_with("mod.rs") { 2 } else { 1 };
        parts[parts.len().saturating_sub(keep)..].to_vec()
    };
    last(name) == last(path)
}

/// A `mod x;`, with the inline modules around it: `["a", "x"]`.
struct Module(Vec<String>);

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
            parts.extend(self.0.iter().map(String::as_str));
            let path = parts.join("/");
            out.push(format!("{path}.rs"));
            out.push(format!("{path}/mod.rs"));
        }
        out
    }
}

/// The modules and the files that a file names.
#[derive(Default)]
struct Named {
    modules: Vec<Module>,
    /// A path that a `#[path]` or an `include!` writes: (the path, an `include!`).
    paths: Vec<(String, bool)>,
}

impl Named {
    fn read(&mut self, root: N) {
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
                }
                _ => {}
            }
        }
    }

    fn module(&mut self, item: N) {
        let name = plain(&text(item.field("name")));
        let mut parts = vec![name.clone()];
        let mut moved = false;
        let mut up = Some(item);
        while let Some(node) = up {
            if node.kind() == "mod_item" {
                if !node.same(item) {
                    parts.insert(0, plain(&text(node.field("name"))));
                }
                for attribute in attributes(node) {
                    // Also in a `#[cfg_attr(unix, path = "x.rs")]`.
                    for token in attribute.walk() {
                        moved |= token.text() == "path";
                        self.paths
                            .extend(rust_path(token).map(|path| (path, false)));
                    }
                }
            }
            up = node.parent();
        }
        if moved {
            self.paths.push((format!("{name}.rs"), false));
            self.paths.push((format!("{name}/mod.rs"), false));
        }
        self.modules.push(Module(parts));
    }
}

/// `r#type` is the module `type`.
fn plain(name: &str) -> String {
    name.strip_prefix("r#").unwrap_or(name).to_string()
}

/// The text of a string that is the path of a Rust file.
fn rust_path(node: N) -> Option<String> {
    let path = match node.kind() {
        "raw_string_literal" => node
            .text()
            .trim_start_matches('r')
            .trim_matches('#')
            .trim_matches('"')
            .to_string(),
        _ => unquote(Some(node))?,
    };
    path.ends_with(".rs").then_some(path)
}
