// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The names of a JavaScript or Python file: what each scope declares, and
//! where the code uses and writes each name. Each question walks the file or
//! the scope one time: a walk for each call of the file costs too much.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::Bound;
use crate::tree::{N, within};

/// The scopes of a file.
pub(crate) struct Scopes<'a> {
    pub(crate) root: N<'a>,
    uses: OnceCell<Uses<'a>>,
    /// By the id of the scope.
    declared: RefCell<HashMap<usize, Rc<Declared<'a>>>>,
    /// By the id of the scope and the name (see [`Scopes::changed`]).
    changes: RefCell<HashMap<(usize, String), Vec<N<'a>>>>,
}

/// The names that a scope declares.
#[derive(Default)]
pub(super) struct Declared<'a> {
    /// The names of all the scope. Python: only the ones of a comprehension.
    pub(super) names: HashSet<String>,
    /// JavaScript: the `var`s in the body of a function, and the ones directly in a block.
    pub(super) vars: HashSet<String>,
    pub(super) block_vars: HashSet<String>,
    /// Python: the names of another scope (`global`), and the ones that a function in this
    /// scope writes: their value is not known.
    pub(super) shared: HashSet<String>,
    /// Python: the modules of the imports that give each name.
    pub(super) modules: HashMap<String, Vec<String>>,
    /// What each parameter gives its names, and each other binding.
    pub(super) parameters: HashMap<String, Vec<Bound<'a>>>,
    pub(super) bindings: HashMap<String, Vec<Bound<'a>>>,
}

/// The names in the code of a file, each list in the order of the code.
#[derive(Default)]
pub(super) struct Uses<'a> {
    pub(super) names: HashMap<String, Vec<N<'a>>>,
    /// JavaScript: the code that gives a declared name another value.
    pub(super) writes: HashMap<String, Vec<N<'a>>>,
    /// The module and the name there (`*` for all of it) of each imported name. Python:
    /// `*` has each module that gives all its names.
    pub(super) imports: HashMap<String, Vec<(String, String)>>,
    /// The body of each class with a name.
    pub(super) classes: HashMap<String, Vec<N<'a>>>,
    /// The members that the file writes (`client.call = f`), and `*` when it does not say
    /// their names: `Object.assign(client, iii)`, `setattr(client, name, f)`.
    pub(super) members: HashSet<String>,
}

/// The function of a call is a method that the file writes for its object.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Own {
    /// The object has no other value for the method.
    Sure,
    /// The file can give the method another value: `client.call = iii.call`.
    Maybe,
}

impl<'a> Uses<'a> {
    /// What a method `name` is that is in each of the `found` places, `once` in each one.
    pub(super) fn own(&self, name: &str, once: bool) -> Own {
        let written = self.members.contains(name) || self.members.contains("*");
        if once && !written {
            Own::Sure
        } else {
            Own::Maybe
        }
    }

    /// The uses of `name` in `scope`.
    pub(super) fn named(&self, name: &str, scope: N<'a>) -> Vec<N<'a>> {
        inside(&self.names, name, scope).collect()
    }

    /// Code in `scope` writes `name`.
    pub(super) fn written(&self, name: &str, scope: N<'a>) -> bool {
        inside(&self.writes, name, scope).next().is_some()
    }
}

/// The nodes of `name` that are in `scope`.
fn inside<'s, 'a>(
    nodes: &'s HashMap<String, Vec<N<'a>>>,
    name: &str,
    scope: N<'a>,
) -> impl Iterator<Item = N<'a>> + 's {
    let nodes = nodes.get(name).map(Vec::as_slice).unwrap_or_default();
    let first = nodes.partition_point(|node| node.start() < scope.start());
    nodes[first..]
        .iter()
        .copied()
        .take_while(move |node| node.start() <= scope.end())
        .filter(move |node| within(*node, scope))
}

/// The path that an import of `file` names, without its extension, and whether it starts
/// at the folder of the worker: `./ids.js`, `.ids`. If not, the scan does not know its
/// first folders: `@/lib/ids`, `app.ids`. None for a package, or a path out of the worker.
pub(crate) fn module_path(file: &str, module: &str) -> Option<(String, bool)> {
    let mut folder: Vec<&str> = file.split('/').collect();
    folder.pop();
    if file.ends_with(".py") {
        let name = module.trim_start_matches('.');
        let up = module.len() - name.len();
        if up == 0 {
            return Some((name.replace('.', "/"), false));
        }
        folder.truncate((folder.len() + 1).checked_sub(up)?);
        folder.extend(name.split('.').filter(|part| !part.is_empty()));
        return Some((folder.join("/"), true));
    }
    if !module.starts_with('.') {
        // One name alone is a package: `iii-sdk`.
        let path = ["@/", "~/", "#"]
            .iter()
            .find_map(|p| module.strip_prefix(p));
        let path = path.or(module.contains('/').then_some(module))?;
        return Some((module_name(path).to_string(), false));
    }
    for part in module.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(folder.pop()?),
            part => folder.push(part),
        }
    }
    Some((module_name(&folder.join("/")).to_string(), true))
}

/// The name of the module of a file: `src/ids` of `src/ids.ts` and `src/ids/index.ts`.
pub(crate) fn module_name(path: &str) -> &str {
    const ENDS: [&str; 9] = [
        ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".py",
    ];
    let path = ENDS
        .iter()
        .find_map(|end| path.strip_suffix(end))
        .unwrap_or(path);
    let index = ["/index", "/__init__"].iter();
    index.fold(path, |path, end| path.strip_suffix(end).unwrap_or(path))
}

impl<'a> Scopes<'a> {
    pub(crate) fn new(root: N<'a>) -> Self {
        Self {
            root,
            uses: OnceCell::new(),
            declared: RefCell::new(HashMap::new()),
            changes: RefCell::new(HashMap::new()),
        }
    }

    /// The uses of the names of the file, which `read` finds.
    pub(super) fn uses(&self, read: fn(N<'a>) -> Uses<'a>) -> &Uses<'a> {
        self.uses.get_or_init(|| read(self.root))
    }

    /// The names of `scope`, which `read` finds.
    pub(super) fn of(&self, scope: N<'a>, read: fn(N<'a>) -> Declared<'a>) -> Rc<Declared<'a>> {
        let id = scope.node.id();
        if let Some(known) = self.declared.borrow().get(&id) {
            return known.clone();
        }
        let declared = Rc::new(read(scope));
        self.declared.borrow_mut().insert(id, declared.clone());
        declared
    }

    /// A use of `name`, which `scope` declares, can change the object that it holds: one
    /// of the uses that `read` finds, and not `at`.
    pub(super) fn changed(
        &self,
        scope: N<'a>,
        name: &str,
        at: N<'a>,
        read: impl FnOnce() -> Vec<N<'a>>,
    ) -> bool {
        let key = (scope.node.id(), name.to_string());
        let other = |uses: &Vec<N>| uses.iter().any(|node| !node.same(at));
        if let Some(known) = self.changes.borrow().get(&key) {
            return other(known);
        }
        let uses = read();
        let changed = other(&uses);
        self.changes.borrow_mut().insert(key, uses);
        changed
    }
}
