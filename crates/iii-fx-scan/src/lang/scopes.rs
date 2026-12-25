// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The names of a JavaScript or Python file: what each scope declares, and
//! where the code uses and writes each name. Each question walks the file or
//! the scope one time: a walk for each call of the file costs too much.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{Bound, Lang, Packages, Part};
use crate::tree::{N, within};

/// What a name can hold (see [`Scopes::origins`]).
pub(super) type Origins<'a> = Rc<Vec<Part<'a>>>;

/// The scopes of a file.
pub(crate) struct Scopes<'a> {
    pub(crate) root: N<'a>,
    uses: OnceCell<Uses<'a>>,
    /// By the id of the scope.
    declared: RefCell<HashMap<usize, Rc<Declared<'a>>>>,
    /// By the id of the scope and the name (see [`Scopes::changed`]).
    changes: RefCell<HashMap<(usize, String), Vec<N<'a>>>>,
    /// By the same (see [`Scopes::origins`]).
    origins: RefCell<HashMap<(usize, String), Origins<'a>>>,
    /// The nodes around the last node of [`Scopes::around`], from the root.
    path: RefCell<Vec<N<'a>>>,
    /// The children of the nodes with many of them.
    children: RefCell<HashMap<usize, Vec<N<'a>>>>,
    /// By the id of a function: it only reads its request (see [`Scopes::reads`]).
    reads: RefCell<HashMap<usize, bool>>,
    /// By the id of a name: it can be the one of a function (see [`Scopes::functions`]).
    functions: RefCell<HashMap<usize, bool>>,
    members: OnceCell<Rc<Members>>,
    packages: OnceCell<Rc<Packages>>,
    /// The work of the scan on the file, and on the worker.
    steps: Cell<usize>,
    work: Rc<Work>,
}

/// The work of the scan on the JavaScript and Python files of a worker: the nodes, and the
/// ones that it visits again to find what a name can be.
pub(crate) struct Work {
    steps: Cell<usize>,
    /// The scan stops here (see [`crate::MOST_STEPS`]).
    most: usize,
}

impl Work {
    pub(crate) fn new(most: usize) -> Rc<Self> {
        let steps = Cell::new(0);
        Rc::new(Self { steps, most })
    }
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
    /// The members that the file writes: `client.call = f`.
    pub(super) members: HashSet<String>,
    /// The names of the objects with a member that the file writes and does not name:
    /// `Object.assign(client, iii)`, `setattr(client, name, f)`.
    pub(super) objects: HashSet<String>,
    /// JavaScript: the names that the file exports, each with its module (None: this file) and
    /// its name there: `export { save as put }`, `export * from './ids'`.
    pub(super) exports: HashMap<String, Vec<(Option<String>, String)>>,
}

/// The methods that the file writes for the object of a call.
pub(super) struct Own<'a> {
    pub(super) methods: Vec<N<'a>>,
    /// The object has no other value for the method. If not, a file can give it one, as
    /// `client.call = iii.call`.
    pub(super) sure: bool,
}

/// What the files of a worker say of its members.
#[derive(Default)]
pub(crate) struct Members {
    /// The ones that a file writes, and `*` when one writes a member that it does not name of
    /// an object of another file.
    pub(super) written: HashSet<String>,
    /// The ones that can hold the method of the client that calls: `send` of
    /// `this.send = iii.call`.
    pub(super) clients: HashSet<String>,
}

impl<'a> Uses<'a> {
    /// The uses of `name` in `scope`.
    pub(super) fn named(&self, name: &str, scope: N<'a>) -> Vec<N<'a>> {
        inside(&self.names, name, scope).collect()
    }

    /// The code in `scope` that writes `name`.
    pub(super) fn writes(&self, name: &str, scope: N<'a>) -> impl Iterator<Item = N<'a>> + '_ {
        inside(&self.writes, name, scope)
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
        Self::counted(root, &Work::new(usize::MAX))
    }

    /// A file whose work counts in `work`.
    pub(crate) fn counted(root: N<'a>, work: &Rc<Work>) -> Self {
        Self {
            root,
            uses: OnceCell::new(),
            declared: RefCell::new(HashMap::new()),
            changes: RefCell::new(HashMap::new()),
            origins: RefCell::new(HashMap::new()),
            path: RefCell::new(Vec::new()),
            children: RefCell::new(HashMap::new()),
            reads: RefCell::new(HashMap::new()),
            functions: RefCell::new(HashMap::new()),
            members: OnceCell::new(),
            packages: OnceCell::new(),
            steps: Cell::new(0),
            work: work.clone(),
        }
    }

    /// Counts `more` steps of work on the file.
    pub(crate) fn step(&self, more: usize) {
        for steps in [&self.steps, &self.work.steps] {
            steps.set(steps.get().saturating_add(more));
        }
    }

    pub(crate) fn steps(&self) -> usize {
        self.steps.get()
    }

    /// The scan did too much work on the worker. What it finds from now on does not count, so
    /// the loops stop: it starts again without the file with the most work.
    pub(crate) fn over(&self) -> bool {
        self.work.steps.get() > self.work.most
    }

    /// Tells the file what all the files of the worker say of its members.
    pub(crate) fn tell(&self, members: &Rc<Members>) {
        let _ = self.members.set(members.clone());
    }

    /// Tells the file which modules are no code of the worker.
    pub(crate) fn tell_packages(&self, packages: &Rc<Packages>) {
        let _ = self.packages.set(packages.clone());
    }

    /// The module `module` can have a function of the worker.
    pub(crate) fn own_module(&self, lang: Lang, module: &str) -> bool {
        !self.packages.get().is_some_and(|all| all.has(lang, module))
    }

    /// A `package.json` of the worker takes the module `module` from a registry.
    pub(crate) fn registered(&self, module: &str) -> bool {
        self.packages
            .get()
            .is_some_and(|all| all.registered(module))
    }

    /// The member `name` can hold the method of the client that calls.
    pub(super) fn client(&self, name: &str) -> bool {
        self.members.get().is_some_and(|m| m.clients.contains(name))
    }

    /// A file can write the method `name` of an object of this file.
    pub(super) fn method_written(&self, name: &str, uses: &Uses) -> bool {
        let by_other = |m: &Rc<Members>| m.written.contains(name) || m.written.contains("*");
        uses.members.contains(name)
            || !uses.objects.is_empty()
            || self.members.get().is_some_and(by_other)
    }

    /// The function `node` only reads its request, as `read` finds. A function that calls
    /// itself is not known to.
    pub(super) fn reads(&self, node: N<'a>, read: impl FnOnce() -> bool) -> bool {
        let id = node.node.id();
        if let Some(known) = self.reads.borrow().get(&id) {
            return *known;
        }
        self.reads.borrow_mut().insert(id, false);
        let only = read();
        self.reads.borrow_mut().insert(id, only);
        only
    }

    /// The name `node` can be the one of a function, as `read` finds.
    pub(super) fn functions(&self, node: N<'a>, read: impl FnOnce() -> bool) -> bool {
        let id = node.node.id();
        self.step(1);
        if let Some(known) = self.functions.borrow().get(&id) {
            return *known;
        }
        let found = read();
        self.functions.borrow_mut().insert(id, found);
        found
    }

    /// The parts of each value that `name` can have, and that the names in them can have.
    /// `values` gives the ones of one name, and `scope` the scope that declares it.
    pub(super) fn origins(
        &self,
        name: N<'a>,
        scope: fn(&Self, N<'a>) -> N<'a>,
        values: fn(&Self, N<'a>) -> Vec<Part<'a>>,
    ) -> Origins<'a> {
        let key = |name: N<'a>| (scope(self, name).node.id(), name.text());
        let first = key(name);
        if let Some(known) = self.origins.borrow().get(&first) {
            return known.clone();
        }
        let mut seen = HashSet::from([first.clone()]);
        let mut todo = vec![name];
        let mut out = Vec::new();
        while let Some(name) = todo.pop().filter(|_| !self.over()) {
            let mut unknown = false;
            let parts = values(self, name);
            self.step(1 + parts.len());
            for part in parts {
                match part {
                    Part::Name(other) if !seen.insert(key(other)) => continue,
                    Part::Name(other) => todo.push(other),
                    Part::Unknown(Some(_)) if std::mem::replace(&mut unknown, true) => continue,
                    _ => {}
                }
                out.push(part);
            }
        }
        let out = Rc::new(out);
        self.origins.borrow_mut().insert(first, out.clone());
        out
    }

    /// The nodes around `node`, the nearest first. The parent of a node is slow to find: this
    /// walks down one time, from the nearest node around it that the last walk found.
    pub(crate) fn around(&self, node: N<'a>) -> Vec<N<'a>> {
        let span = (node.start(), node.end());
        let mut path = self.path.borrow_mut();
        // A node with no text can be at the end of a node that does not hold it.
        let holds = |part: &N| {
            let of = (part.start(), part.end());
            span.0 < span.1 && of.0 <= span.0 && span.1 <= of.1 && of != span
        };
        let known = path.partition_point(holds);
        path.truncate(known);
        let first = path.last().and_then(|last| self.child_around(*last, node));
        let mut part = first.unwrap_or(self.root);
        if first.is_none() {
            path.clear();
        }
        while !part.same(node) && !self.over() {
            path.push(part);
            match self.child_around(part, node) {
                Some(child) => part = child,
                None => break,
            }
        }
        // The copy of the path is work too: 16 nodes of it are a step.
        self.step(1 + path.len() - known.min(path.len()) + path.len() / 16);
        path.iter().rev().copied().collect()
    }

    /// The child of `parent` that is `node`, or that holds it.
    fn child_around(&self, parent: N<'a>, node: N<'a>) -> Option<N<'a>> {
        // One search in a few children is faster than a list of them.
        if parent.node.child_count() > 64 {
            let mut lists = self.children.borrow_mut();
            let list = lists.entry(parent.node.id());
            let list = list.or_insert_with(|| parent.children());
            let at = list.partition_point(|child| child.end() <= node.start());
            if let Some(child) = list.get(at).filter(|child| within(node, **child)) {
                return Some(*child);
            }
        }
        parent.child_around(node)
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
        self.step(uses.len());
        let changed = other(&uses);
        self.changes.borrow_mut().insert(key, uses);
        changed
    }
}
