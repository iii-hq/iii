// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a Rust name stands for, where it is written: the `use` and the items
//! of the block and of the module around it.
//!
//! ```text
//! use crate::reg::register as add;   `add` is `register`, in this file only
//! pub use crate::reg::register as add;
//!                                    also in a file that imports it: `use crate::a::add`,
//!                                    `use crate::a::*`, `crate::a::add(..)`
//! ```
//!
//! The scan does not follow the path of an import to its file: a name of
//! another file is not sure.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use super::rust::{is_macro, parts, uses, uses_in_macro};
use crate::source::{conditional, in_test_code};
use crate::tree::{N, starts_lower, starts_upper, text};

/// What the code around a name says of it.
pub(crate) enum Name {
    /// `use path`, `use path as name`, `extern crate path as name`: the path,
    /// the place of the block or of the module that has it, and whether each
    /// build has it: a `#[cfg(..)]` can take it out.
    Import(Vec<String>, (usize, usize), bool),
    /// An item of a block or of a module around it.
    Item,
    /// Nothing but these `use path::*`, if any.
    Globs(Vec<Vec<String>>),
}

/// The names of a block or of a module.
struct Scope {
    imports: HashMap<String, (Vec<String>, bool)>,
    globs: Vec<Vec<String>>,
    items: HashSet<String>,
}

impl Scope {
    fn new(scope: N) -> Self {
        let mut out = Scope {
            imports: HashMap::new(),
            globs: Vec::new(),
            items: HashSet::new(),
        };
        for child in scope.named() {
            // A `use` for the tests is not of the worker.
            if in_test_code(child) && !in_test_code(scope) {
                continue;
            }
            match child.kind() {
                "use_declaration" | "extern_crate_declaration" => {
                    let mut names = HashMap::new();
                    imports(child, &mut names, &mut out.globs);
                    let sure = !conditional(child);
                    let names = names.into_iter().map(|(name, path)| (name, (path, sure)));
                    out.imports.extend(names);
                }
                "let_declaration" | "impl_item" => {}
                _ if is_macro(child) => uses_in_macro(child, &mut |item| {
                    let mut names = HashMap::new();
                    imports(item, &mut names, &mut out.globs);
                    for (name, path) in names {
                        out.imports.entry(name).or_insert((path, false));
                    }
                }),
                _ => out.items.extend(child.field("name").map(N::text)),
            }
        }
        out
    }
}

/// The names of a `use` or of an `extern crate`, with their paths.
fn imports(node: N, names: &mut HashMap<String, Vec<String>>, globs: &mut Vec<Vec<String>>) {
    if node.kind() == "extern_crate_declaration" {
        let name = node.field("alias").or_else(|| node.field("name"));
        names.insert(text(name), parts(node.field("name")));
    } else if let Some(argument) = node.field("argument") {
        uses(argument, &[], names, globs);
    }
    for path in names.values_mut().chain(globs.iter_mut()) {
        // `use ::my_ui::save` is `use my_ui::save`.
        path.retain(|part| !part.is_empty());
        // `use my_ui::{self as config_client}`
        if path.len() > 1 && path.last().is_some_and(|last| last == "self") {
            path.pop();
        }
    }
}

/// The paths of the names that the `use` at `node` gives, and of its `use path::*`.
pub(crate) fn used(node: N) -> (HashMap<String, Vec<String>>, Vec<Vec<String>>) {
    let (mut names, mut globs) = (HashMap::new(), Vec::new());
    imports(node, &mut names, &mut globs);
    (names, globs)
}

/// One `use path as name`.
struct Rename {
    file: usize,
    /// The block or the module that has it.
    scope: (usize, usize),
    /// In a module: another file can import it.
    shared: bool,
    /// `extern crate path as name`: a name of each module.
    everywhere: bool,
    /// Not in a macro, and not under a `#[cfg(..)]`.
    sure: bool,
    path: Vec<String>,
    /// The names of the code of the worker that it can be, and whether each one
    /// is sure. None for a crate that the scan does not read.
    names: HashMap<String, bool>,
}

/// The names that the Rust code of the worker gives to other names.
#[derive(Default)]
pub(crate) struct Renames {
    /// The modules and the crates that the scan reads.
    modules: HashSet<String>,
    by_name: HashMap<String, Vec<Rename>>,
    /// Each block and module that a search read, by its node.
    scopes: RefCell<HashMap<usize, Scope>>,
}

/// What a name is by a `use .. as ..`.
pub(crate) enum Renamed {
    /// These names of the code of the worker, and whether each one is sure.
    To(Vec<(String, bool)>),
    /// A name of a crate that the scan does not read.
    Foreign,
}

impl Renames {
    /// The renames of the files `roots`. Not the ones in a module of tests.
    pub(crate) fn new(roots: &[(usize, N)], modules: &HashSet<String>) -> Self {
        let mut out = Renames {
            modules: modules.clone(),
            ..Renames::default()
        };
        for &(file, root) in roots {
            for node in root.walk() {
                let mut names = Vec::new();
                let mut read = |item: N| {
                    let mut found = HashMap::new();
                    imports(item, &mut found, &mut Vec::new());
                    names.extend(found);
                };
                let in_macro = is_macro(node);
                match node.kind() {
                    "use_declaration" | "extern_crate_declaration" => read(node),
                    _ if in_macro => uses_in_macro(node, &mut read),
                    _ => continue,
                }
                // Not the macro of a statement again: its parent is the statement.
                let scopes = ["source_file", "declaration_list", "block"];
                let scope = node.parent().filter(|scope| scope.is(&scopes));
                let Some(scope) = scope.filter(|_| !in_test_code(node)) else {
                    continue;
                };
                let sure = !in_macro && !conditional(node);
                for (name, path) in names {
                    let same = path.last().is_none_or(|last| *last == name);
                    if same || ["", "_"].contains(&name.as_str()) {
                        continue;
                    }
                    out.by_name.entry(name).or_default().push(Rename {
                        file,
                        scope: (scope.start(), scope.end()),
                        shared: scope.kind() != "block",
                        everywhere: node.kind() == "extern_crate_declaration",
                        sure,
                        path,
                        names: HashMap::new(),
                    });
                }
            }
        }
        // A path can start with a name that another `use` gives, or end with it.
        loop {
            let mut found = Vec::new();
            for (name, renames) in &out.by_name {
                for (at, rename) in renames.iter().enumerate() {
                    if !out.is_local(&rename.path) {
                        continue;
                    }
                    let last = &rename.path[rename.path.len() - 1];
                    let mut names = HashMap::from([(last.clone(), true)]);
                    for next in out.by_name.get(last).into_iter().flatten() {
                        if next.shared || next.file == rename.file {
                            for name in next.names.keys() {
                                names.entry(name.clone()).or_insert(false);
                            }
                        }
                    }
                    if names.len() > rename.names.len() {
                        found.push((name.clone(), at, names));
                    }
                }
            }
            if found.is_empty() {
                return out;
            }
            for (name, at, names) in found {
                if let Some(renames) = out.by_name.get_mut(&name) {
                    renames[at].names = names;
                }
            }
        }
    }

    /// What gives `name` its meaning at `node`. A module sees the names of its
    /// parent only through `use super::*`.
    pub(crate) fn named(&self, node: N, name: &str) -> Name {
        let mut globs = Vec::new();
        let mut up = node.parent();
        while let Some(node) = up {
            up = node.parent();
            let module = node.kind() == "source_file"
                || (node.kind() == "declaration_list"
                    && node.parent().is_some_and(|p| p.kind() == "mod_item"));
            if !module && node.kind() != "block" {
                continue;
            }
            let mut scopes = self.scopes.borrow_mut();
            let scope = scopes
                .entry(node.node.id())
                .or_insert_with(|| Scope::new(node));
            if let Some((path, sure)) = scope.imports.get(name) {
                return Name::Import(path.clone(), (node.start(), node.end()), *sure);
            }
            if scope.items.contains(name) {
                return Name::Item;
            }
            globs.extend(scope.globs.iter().cloned());
            if module && !scope.globs.iter().any(|glob| glob[..] == ["super"]) {
                break;
            }
        }
        Name::Globs(globs)
    }

    /// The path is of code that the scan reads: of the crate, of a module, or
    /// of a type.
    pub(crate) fn is_local(&self, path: &[String]) -> bool {
        path.first().is_some_and(|first| {
            ["crate", "self", "super", "Self"].contains(&first.as_str())
                || starts_upper(first)
                || self.modules.contains(first)
                || (self.by_name.get(first).into_iter().flatten()).any(|r| !r.names.is_empty())
        })
    }

    /// Whether a `use .. as ..` of any file gives the name `name`.
    pub(crate) fn gives(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// Each name that a `use .. as ..` of any file gives to `name`.
    pub(crate) fn names_of(&self, name: &str) -> impl Iterator<Item = &String> {
        self.by_name
            .iter()
            .filter(move |(_, all)| all.iter().any(|rename| rename.names.contains_key(name)))
            .map(|(new, _)| new)
    }

    /// What a `use .. as ..` makes of `name` at `node` of `file`; None when none
    /// gives it. `qualified`: `name` is after a path, as in `a::name`.
    pub(crate) fn at(&self, file: usize, node: N, name: &str, qualified: bool) -> Option<Renamed> {
        let all = self.by_name.get(name)?;
        let shared = || {
            let names = all.iter().filter(|rename| rename.shared);
            let names = names.flat_map(|rename| rename.names.keys());
            Some(Renamed::To(names.map(|n| (n.clone(), false)).collect()))
        };
        if qualified {
            return shared();
        }
        match self.named(node, name) {
            Name::Import(path, scope, sure) => {
                // In another build, a module of the worker can have the name.
                let foreign = || sure.then_some(Renamed::Foreign);
                // More than one of them: each has its `#[cfg]`.
                let own = all.iter().filter(|r| r.file == file && r.scope == scope);
                let own: Vec<&Rename> = own.collect();
                if own.is_empty() {
                    return match self.is_local(&path) {
                        true => shared(),
                        false => foreign(),
                    };
                }
                let one = own.len() == 1;
                let names = own.iter().flat_map(|r| {
                    let sure = one && r.sure;
                    r.names.iter().map(move |(n, s)| (n.clone(), *s && sure))
                });
                let names: Vec<_> = names.collect();
                match names.is_empty() {
                    true => foreign(),
                    false => Some(Renamed::To(names)),
                }
            }
            Name::Globs(globs) if globs.iter().any(|glob| self.is_local(glob)) => shared(),
            Name::Globs(_) if all.iter().any(|rename| rename.everywhere) => shared(),
            Name::Item | Name::Globs(_) => None,
        }
    }

    /// Whether the path `path`, written at `node` of `file`, is of a crate that
    /// the scan does not read: `reqwest::get`, `std::fs::write`.
    pub(crate) fn foreign(&self, file: usize, node: N, path: &str) -> bool {
        let first = path.split("::").next().unwrap_or("").trim();
        if !starts_lower(first) || ["self", "crate", "super"].contains(&first) {
            return false;
        }
        match self.at(file, node, first, false) {
            Some(Renamed::Foreign) => true,
            Some(Renamed::To(names)) if !names.is_empty() => false,
            _ => !self.modules.contains(first),
        }
    }
}
