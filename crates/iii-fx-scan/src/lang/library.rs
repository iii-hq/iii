// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls of Rust code through the library crate `worker_clients`, or
//! through the demo module `workers`:
//!
//! ```text
//! worker_clients::state::get(input)
//! use worker_clients::{audit, state};      state::get(input)
//! use worker_clients::audit::record;       record(event)
//! use worker_clients::state as st;         st::get(input)
//! use worker_clients::*;                   state::get(input)
//! worker_clients::with_client(&other).state().get(input)
//! ```
//!
//! The worker can have a `state::get` of its own, so the names are read as
//! rustc reads them: from the block of the call out to its module. In each
//! one, a `use` or an item with the name is before a `use path::*`. A path
//! that goes to a module of the worker is read there: `pub use
//! worker_clients::state;` gives the library again.
//!
//! With `#[cfg]`, with a `use` in a macro, or with two globs, the library and
//! the function of the worker are both possible: the scan takes the two.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use super::bound;
use super::rust::{joined, parts, shadowed, uses};
use crate::Bindings;
use crate::access::{Access, Places, is_root};
use crate::source::{Source, attributes, in_test_code, parse_rust};
use crate::tree::{N, text};

/// The most `use` declarations that the search goes through at one time, and
/// the most before it goes in a `use path::*`.
const MOST_USES: usize = 8;
const MOST_BEFORE_GLOB: usize = 3;

/// The library crate, and the module of a demo.
const ROOTS: [&str; 2] = ["worker_clients", "workers"];

/// `use path`, `use path as name`, `use path::*`.
#[derive(Clone)]
struct Import {
    path: Vec<String>,
    /// `pub use`, `pub(crate) use`.
    shared: bool,
    /// Not in a macro.
    sure: bool,
}

/// The names of a block or of a module.
struct Scope<'a> {
    imports: HashMap<String, Vec<Import>>,
    globs: Vec<Import>,
    items: Vec<(String, N<'a>)>,
}

/// What a scope says of a path.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Answer {
    /// It does not have the name.
    No,
    /// The scan does not know what it is.
    Unknown,
    Found,
}

/// What a path can be.
#[derive(Default)]
struct Readings {
    /// The names in the library.
    library: BTreeSet<Vec<String>>,
    /// Also something that is not of the library.
    other: bool,
    /// The path ends at a function that has the name of a module, or the reverse.
    other_kind: bool,
    /// The number of names after the first name of the call.
    tail: usize,
    /// The scopes and the paths that the search read.
    seen: HashSet<(usize, Vec<String>)>,
    /// The `use` declarations that the search is in: the path of one does not
    /// start with a name that the same one gives.
    active: Vec<*const Import>,
}

impl Readings {
    /// For a part of the search: it does not read again what this one read.
    fn start(&mut self) -> Self {
        Readings {
            seen: std::mem::take(&mut self.seen),
            active: std::mem::take(&mut self.active),
            tail: self.tail,
            ..Readings::default()
        }
    }

    fn enter(&mut self, import: &Import) -> bool {
        let import: *const Import = import;
        let enters = !self.active.contains(&import);
        if enters {
            self.active.push(import);
        }
        enters
    }

    fn end(&mut self, part: Readings, keep: bool) {
        self.seen = part.seen;
        self.active = part.active;
        if keep {
            self.library.extend(part.library);
            self.other |= part.other;
        }
    }
}

fn other_kind(out: &mut Readings) -> Answer {
    out.other_kind = true;
    Answer::No
}

/// A call of the library.
pub(crate) struct LibraryCall<'a> {
    pub(crate) call: N<'a>,
    pub(crate) id: String,
    /// It can be no other function.
    pub(crate) sure: bool,
}

type At<'a> = (usize, N<'a>);

/// The Rust files of the worker.
pub(crate) struct Library<'a, 'b> {
    roots: &'b [At<'a>],
    files: &'b [Source],
    places: &'b Places,
    /// The crates that the scan reads.
    crates: &'b HashSet<String>,
    bindings: &'b Bindings,
    scopes: RefCell<HashMap<usize, Rc<Scope<'a>>>>,
}

impl<'a, 'b> Library<'a, 'b> {
    /// `roots`: the Rust files; `files`: each file of the worker.
    pub(crate) fn new(
        roots: &'b [At<'a>],
        files: &'b [Source],
        places: &'b Places,
        crates: &'b HashSet<String>,
        bindings: &'b Bindings,
    ) -> Self {
        Library {
            roots,
            files,
            places,
            crates,
            bindings,
            scopes: RefCell::default(),
        }
    }

    /// The calls of the library in all the files, with the file of each one.
    pub(crate) fn calls(&self) -> Vec<(usize, LibraryCall<'a>)> {
        let mut out = Vec::new();
        let named = |node: N| ROOTS.contains(&node.text().as_str());
        let uses_it = |&(_, root): &At| root.walk().any(|n| n.kind() == "identifier" && named(n));
        if self.bindings.names.is_empty() || !self.roots.iter().any(uses_it) {
            return out;
        }
        for &(file, root) in self.roots {
            for node in root.walk() {
                if node.kind() == "call_expression" {
                    let calls = self.call(file, node).into_iter();
                    out.extend(calls.map(|call| (file, call)));
                }
            }
        }
        out
    }

    fn call(&self, file: usize, call: N<'a>) -> Vec<LibraryCall<'a>> {
        // A chain of methods on `with_client(&other)`: the bindings with one client.
        let mut methods = Vec::new();
        let mut start = call.field("function");
        while let Some(value) = start.filter(|v| v.kind() == "field_expression") {
            methods.insert(0, text(value.field("field")));
            start = value
                .field("value")
                .filter(|inner| inner.kind() == "call_expression")
                .and_then(|inner| inner.field("function"));
        }
        let Some(start) = start.filter(|v| v.is(&["identifier", "scoped_identifier"])) else {
            return vec![];
        };
        // The names are read for a call that can be of the library only.
        if !methods.is_empty() && bound(self.bindings, &methods).is_none() {
            return vec![];
        }
        let path = parts(Some(start));
        let mut out = Readings {
            tail: path.len() - 1,
            ..Readings::default()
        };
        let (_, scope) = self.path((file, start), &path, &mut out);
        // `set` of `|set| set(x)`, and not of a `use` that is nearer.
        let hidden = shadowed(start);
        let nearer = |hidden: N| {
            scope.is_some_and(|s| s.start() > hidden.start() && s.end() <= hidden.end())
        };
        if hidden.is_some_and(|hidden| !nearer(hidden)) {
            return vec![];
        }
        let sure = !out.other;
        let ids = out.library.into_iter().filter_map(|path| {
            if methods.is_empty() {
                return bound(self.bindings, &path);
            }
            (path == ["with_client"]).then(|| bound(self.bindings, &methods))?
        });
        ids.map(|id| LibraryCall { call, id, sure }).collect()
    }

    /// What `path` is, written at the node `at`. With the scope that says it.
    fn path(&self, at: At<'a>, path: &[String], out: &mut Readings) -> (Answer, Option<N<'a>>) {
        let (file, node) = at;
        let (first, rest) = match path {
            // `::worker_clients::state`
            [root, first, rest @ ..] if root.is_empty() => {
                return (self.other(first, rest, out), None);
            }
            [first, rest @ ..] => (first.as_str(), rest),
            [] => return (self.unknown(out), None),
        };
        if ["crate", "self", "super"].contains(&first) {
            let module = (file, module_of(node));
            let scopes = match first {
                "crate" => self.crate_roots(file),
                "self" => vec![module],
                _ => self.parents(module),
            };
            if scopes.is_empty() {
                return (self.unknown(out), None);
            }
            let each = scopes.into_iter().map(|scope| match rest.first() {
                // `super::super::state`
                Some(next) if next == "super" => {
                    let inner = scope.1.children().first().copied().unwrap_or(scope.1);
                    self.path((scope.0, inner), rest, out).0
                }
                _ => self.scope_path(scope, rest, at, out),
            });
            let answers: Vec<Answer> = each.collect();
            return (answers.into_iter().max().unwrap_or(Answer::No), None);
        }
        let mut unknown = false;
        let mut up = Some(node);
        while let Some(scope) = up {
            up = scope.parent();
            if !is_module(scope) && scope.kind() != "block" {
                continue;
            }
            match self.scope_path((file, scope), path, at, out) {
                Answer::Found => return (Answer::Found, Some(scope)),
                Answer::Unknown => unknown = true,
                Answer::No => {}
            }
            if is_module(scope) {
                break;
            }
        }
        // `extern crate worker_clients as clients;` of the crate root is in each module.
        for root in self.crate_roots(file) {
            let named = self
                .scope(root)
                .items
                .iter()
                .any(|(name, item)| name == first && item.kind() == "extern_crate_declaration");
            if named && !root.1.same(module_of(node)) {
                return (self.scope_path(root, path, at, out), None);
            }
        }
        let answer = self.other(first, rest, out);
        // No other crate gives the name of the library.
        let unknown = unknown && !ROOTS.contains(&first);
        (if unknown { Answer::Unknown } else { answer }, None)
    }

    /// The path `rest` of the crate `first`.
    fn other(&self, first: &str, rest: &[String], out: &mut Readings) -> Answer {
        if ROOTS.contains(&first) {
            return self.library(rest, out);
        }
        // The library crate of the package: `my_worker::clients::state`.
        if self.crates.contains(first) && !rest.is_empty() {
            for &(file, root) in self.roots {
                if self.files[file].name.ends_with("lib.rs") {
                    self.scope_path((file, root), rest, (file, root), out);
                }
            }
        }
        self.unknown(out)
    }

    fn library(&self, path: &[String], out: &mut Readings) -> Answer {
        let known = path == ["with_client"]
            || path.is_empty()
            || self
                .bindings
                .names
                .keys()
                .any(|name| name.starts_with(path));
        if !known {
            // As a function that the bindings do not have.
            return self.unknown(out);
        }
        out.library.insert(path.to_vec());
        Answer::Found
    }

    fn unknown(&self, out: &mut Readings) -> Answer {
        out.other = true;
        Answer::Unknown
    }

    /// What the scope `at` says of `path`, without the scopes around it.
    /// `from`: the node that has the path.
    fn scope_path(&self, at: At<'a>, path: &[String], from: At<'a>, out: &mut Readings) -> Answer {
        let Some((name, rest)) = path.split_first() else {
            return self.unknown(out);
        };
        if !out.seen.insert((at.1.node.id(), path.to_vec())) {
            return Answer::No;
        }
        let scope = self.scope(at);
        // The parent of a `use`: its names are the ones of this scope and around it.
        let inside = (at.0, at.1.children().first().copied().unwrap_or(at.1));
        // The name of the call is here, also when the scan does not find the rest:
        // it is not the name of a scope around this one.
        let has_name = rest.len() <= out.tail;
        let mut answer = Answer::No;
        for import in scope.imports.get(name).into_iter().flatten() {
            if out.active.len() >= MOST_USES || !out.enter(import) {
                answer = answer.max(Answer::Unknown);
                continue;
            }
            let full = joined(&import.path, rest.iter().cloned());
            let mut found = out.start();
            // `use worker_clients;`, `use state::set as state;`
            let given = match import.path.first() {
                Some(first) if first == name => self.outside(at, &full, &mut found),
                _ => self.path(inside, &full, &mut found).0,
            };
            let of_kind = !found.other_kind || !found.library.is_empty();
            out.end(found, of_kind);
            out.active.pop();
            answer = answer.max(match given {
                _ if !of_kind => Answer::No,
                Answer::No if !has_name => Answer::No,
                _ if import.sure && self.sees(from, at, import) => Answer::Found,
                _ => Answer::Unknown,
            });
            out.other |= given == Answer::No && of_kind && has_name;
        }
        for (_, item) in scope.items.iter().filter(|(item, _)| item == name) {
            answer = answer.max(match item.kind() {
                "extern_crate_declaration" => self.other(&text(item.field("name")), rest, out),
                "mod_item" if !rest.is_empty() => match self.module(at.0, *item, rest, out) {
                    Answer::No if !has_name => Answer::No,
                    Answer::Found => Answer::Found,
                    _ => {
                        out.other = true;
                        Answer::Found
                    }
                },
                // A path goes through a module or a type; a function is called alone.
                "mod_item" => other_kind(out),
                "function_item" | "const_item" | "static_item" if !rest.is_empty() => {
                    other_kind(out)
                }
                "macro_definition" => Answer::No,
                _ => {
                    out.other = true;
                    Answer::Found
                }
            });
        }
        if answer == Answer::Found {
            return answer;
        }
        for glob in &scope.globs {
            if out.active.len() > MOST_BEFORE_GLOB {
                answer = answer.max(Answer::Unknown);
                break;
            }
            if !out.enter(glob) {
                continue;
            }
            let mut found = out.start();
            let full = joined(&glob.path, path.iter().cloned());
            let given = self.path(inside, &full, &mut found).0;
            answer = answer.max(match given {
                Answer::Found if glob.sure && self.sees(from, at, glob) => Answer::Found,
                Answer::Unknown | Answer::Found => Answer::Unknown,
                Answer::No => Answer::No,
            });
            // A glob of another crate can have the name, if no other one has it.
            let known = given == Answer::Found || !found.library.is_empty();
            out.end(found, known);
            out.active.pop();
        }
        if answer == Answer::Unknown && !ROOTS.contains(&name.as_str()) {
            out.other = true;
        }
        answer
    }

    /// The path `full` of a `use` whose first name is the name that it gives:
    /// what is around the scope `at`, or a crate.
    fn outside(&self, at: At<'a>, full: &[String], out: &mut Readings) -> Answer {
        let around = at.1.parent().filter(|_| !is_module(at.1));
        match around {
            Some(node) => self.path((at.0, node), full, out).0,
            None => self.other(&full[0], &full[1..], out),
        }
    }

    /// The code at `from` can use the name that `import`, in the scope `at`, gives.
    fn sees(&self, from: At<'a>, at: At<'a>, import: &Import) -> bool {
        let mut up = Some(from.1);
        while let Some(node) = up.filter(|node| !node.same(at.1)) {
            up = node.parent();
        }
        let is_file = at.1.kind() == "source_file";
        import.shared || up.is_some() || is_file && self.places.sees(from.0, at.0, Access::Module)
    }

    /// What the module of `item` in `file` says of `path`.
    fn module(&self, file: usize, item: N<'a>, path: &[String], out: &mut Readings) -> Answer {
        let scopes = self.scopes_of(file, item);
        let name = text(item.field("name"));
        if scopes.is_empty() && ROOTS.contains(&name.as_str()) {
            // `mod workers;`: the generator wrote its file.
            return self.library(path, out);
        }
        let each = scopes.into_iter();
        each.map(|scope| self.scope_path(scope, path, (file, item), out))
            .max()
            .unwrap_or(Answer::No)
    }

    /// The body of a `mod x { .. }`, the files of a `mod x;`.
    fn scopes_of(&self, file: usize, item: N<'a>) -> Vec<At<'a>> {
        if let Some(body) = item.field("body") {
            return vec![(file, body)];
        }
        let name = text(item.field("name"));
        let name = name.strip_prefix("r#").unwrap_or(&name);
        let moved = attributes(item).iter().any(|a| a.text().contains("path"));
        (self.roots.iter().copied())
            .filter(|&(child, _)| {
                self.places.parents(child).contains(&file)
                    && (moved || module_name(&self.files[child].name) == name)
            })
            .collect()
    }

    /// The modules with the module `at` in them.
    fn parents(&self, at: At<'a>) -> Vec<At<'a>> {
        let (file, module) = at;
        if let Some(item) = module.parent() {
            return vec![(file, module_of(item))];
        }
        let mut out: Vec<At<'a>> = Vec::new();
        for &(parent, root) in self.roots {
            if !self.places.parents(file).contains(&parent) {
                continue;
            }
            let mods = root.walk().filter(|n| {
                n.kind() == "mod_item"
                    && self
                        .scopes_of(parent, *n)
                        .iter()
                        .any(|(child, _)| *child == file)
            });
            let before = out.len();
            out.extend(mods.map(|item| (parent, module_of(item))));
            if out.len() == before {
                // A `mod` in a macro.
                out.push((parent, root));
            }
        }
        out
    }

    /// The crate roots that have the file `file`; none when the scan is not sure.
    fn crate_roots(&self, file: usize) -> Vec<At<'a>> {
        let mut seen = HashSet::from([file]);
        let mut todo = vec![file];
        let mut out = Vec::new();
        while let Some(current) = todo.pop() {
            let parents = self.places.parents(current);
            if parents.is_empty() && !is_root(&self.files[current].name) {
                return vec![];
            }
            if is_root(&self.files[current].name) {
                out.extend(self.roots.iter().filter(|(root, _)| *root == current));
            }
            todo.extend(parents.iter().filter(|&&parent| seen.insert(parent)));
        }
        out
    }

    fn scope(&self, at: At<'a>) -> Rc<Scope<'a>> {
        let id = at.1.node.id();
        if let Some(known) = self.scopes.borrow().get(&id) {
            return known.clone();
        }
        let scope = Rc::new(Scope::new(at.1));
        self.scopes.borrow_mut().insert(id, scope.clone());
        scope
    }
}

impl<'a> Scope<'a> {
    fn new(scope: N<'a>) -> Self {
        let mut out = Scope {
            imports: HashMap::new(),
            globs: Vec::new(),
            items: Vec::new(),
        };
        for child in scope.named() {
            let is_macro = child.is(&["macro_invocation", "macro_definition"])
                || child.kind() == "expression_statement"
                    && (child.named().first()).is_some_and(|n| n.kind() == "macro_invocation");
            if is_macro {
                out.of_macro(child);
            }
            // A `use` for the tests is not of the worker.
            if in_test_code(child) && !in_test_code(scope) {
                continue;
            }
            match child.kind() {
                "use_declaration" => out.import(child, true),
                "let_declaration" | "impl_item" => {}
                _ => {
                    let name = child.field("alias").or_else(|| child.field("name"));
                    out.items.extend(name.map(|name| (name.text(), child)));
                }
            }
        }
        out
    }

    fn import(&mut self, node: N, sure: bool) {
        let Some(argument) = node.field("argument") else {
            return;
        };
        let shared = node
            .named()
            .iter()
            .any(|n| n.kind() == "visibility_modifier");
        let mut names = HashMap::new();
        let mut globs = Vec::new();
        uses(argument, &[], &mut names, &mut globs);
        let import = |mut path: Vec<String>| {
            // `use worker_clients::{self as clients}`
            if path.len() > 1 && path.last().is_some_and(|last| last == "self") {
                path.pop();
            }
            Import { path, shared, sure }
        };
        for (name, path) in names {
            self.imports.entry(name).or_default().push(import(path));
        }
        self.globs.extend(globs.into_iter().map(import));
    }

    /// Each `use .. ;` in the tokens of a macro.
    fn of_macro(&mut self, node: N) {
        let tokens: Vec<N> = node.walk().filter(|n| n.children().is_empty()).collect();
        for (at, _) in tokens.iter().enumerate().filter(|(_, t)| t.text() == "use") {
            let written: Vec<String> = (tokens[at..].iter())
                .map(|t| t.text())
                .take_while(|t| t != ";")
                .collect();
            let code = format!("{};", written.join(" "));
            let Ok(tree) = parse_rust(Path::new("a macro"), code.as_bytes()) else {
                continue;
            };
            let root = N::new(tree.root_node(), code.as_bytes());
            for child in root.named() {
                if child.kind() == "use_declaration" {
                    self.import(child, false);
                }
            }
        }
    }
}

fn is_module(node: N) -> bool {
    node.kind() == "source_file"
        || node.kind() == "declaration_list"
            && node.parent().is_some_and(|p| p.kind() == "mod_item")
}

/// The module that has `node`: the body of a `mod`, or the file.
fn module_of(node: N) -> N {
    let mut node = node;
    while !is_module(node) {
        let Some(parent) = node.parent() else { break };
        node = parent;
    }
    node
}

/// The name of the module of the file `name`: `state` of `src/state/mod.rs`.
fn module_name(name: &str) -> &str {
    let name = name.strip_suffix(".rs").unwrap_or(name);
    let name = name.strip_suffix("/mod").unwrap_or(name);
    name.rsplit('/').next().unwrap_or(name)
}
