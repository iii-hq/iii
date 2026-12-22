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
//! With `#[cfg]`, with a `use` or a `mod` in a macro, or with two globs, the
//! library and the function of the worker are both possible: the scan takes
//! the two.
//!
//! A name of the library that is not called is a call too: `map(state::set)`,
//! `join!(state::set(x))`. The code around a name that the scan cannot follow
//! is unread: a name behind too many `use`.
//!
//! The code can keep a client, and call it in another function:
//! `let c = with_client(&other); move |x| c.state().set(x)`. The scan follows a
//! variable; for a field, an argument or a result, each `x.state().set(..)` of the
//! worker can be a call of the client.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use super::bound;
use super::rust::{in_use, is_macro, is_value_name, joined, parts, shadowed, uses, uses_in_macro};
use crate::Bindings;
use crate::access::{Access, Places};
use crate::source::{Source, attributes, conditional, in_test_code};
use crate::tree::{N, starts_upper, text};

/// The most `use` declarations that the search is in at one time, and the most
/// paths that it reads for one name. Past them, the name is not known.
const MOST_USES: usize = 64;
const MOST_PATHS: usize = 1024;

/// The function of the library that gives a client.
const CLIENT: &str = "with_client";
/// The type of a client, and of each module of it.
const TYPE: &str = "With";

/// The code around a value that gives the same value.
const TRANSPARENT: [&str; 4] = [
    "parenthesized_expression",
    "reference_expression",
    "unary_expression",
    "try_expression",
];

/// The library crate, and the module of a demo.
const ROOTS: [&str; 2] = ["worker_clients", "workers"];

/// `use path`, `use path as name`, `use path::*`.
#[derive(Clone)]
struct Import {
    path: Vec<String>,
    /// `pub use`, `pub(crate) use`.
    shared: bool,
    /// Not in a macro, and not under a `#[cfg(..)]`.
    sure: bool,
}

/// An item with a name.
struct Item<'a> {
    name: String,
    /// None for one in the tokens of a macro.
    node: Option<N<'a>>,
    /// A `mod`.
    module: bool,
    /// Each build has it.
    sure: bool,
}

/// The names of a block or of a module.
struct Scope<'a> {
    imports: HashMap<String, Vec<Import>>,
    globs: Vec<Import>,
    items: Vec<Item<'a>>,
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
    /// The search stopped before its end.
    stopped: bool,
    /// The name can be of code that only a macro has.
    of_macro: bool,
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
        self.stopped |= part.stopped;
        self.of_macro |= part.of_macro;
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
    /// The call; the name itself for a function that is a value, or in a macro.
    pub(crate) call: N<'a>,
    pub(crate) id: String,
    /// It can be no other function.
    pub(crate) sure: bool,
}

/// What the files have of the library, each with its file.
#[derive(Default)]
pub(crate) struct LibraryCalls<'a> {
    pub(crate) calls: Vec<(usize, LibraryCall<'a>)>,
    /// The names that can be of the library, and that the scan does not follow.
    pub(crate) unread: Vec<At<'a>>,
    /// The nodes of `calls`, with their ids.
    known: HashSet<(usize, String)>,
    /// The clients that the code keeps: the modules that it took of each one.
    clients: BTreeSet<Vec<String>>,
    /// The variables that the search followed.
    read: HashSet<(usize, Vec<String>)>,
}

impl<'a> LibraryCalls<'a> {
    fn add(&mut self, file: usize, call: LibraryCall<'a>) {
        if self.known.insert((call.call.node.id(), call.id.clone())) {
            self.calls.push((file, call));
        }
    }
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

    /// The calls of the library in all the files.
    pub(crate) fn calls(&self) -> LibraryCalls<'a> {
        let mut out = LibraryCalls::default();
        let named = |node: N| ROOTS.contains(&node.text().as_str());
        let uses_it = |&(_, root): &At| root.walk().any(|n| n.kind() == "identifier" && named(n));
        if self.bindings.names.is_empty() || !self.roots.iter().any(uses_it) {
            return out;
        }
        // The names that a function of the library can have in the code.
        let own = self.bindings.names.keys().filter_map(|path| path.last());
        let mut names: HashSet<String> = own.cloned().collect();
        names.insert(CLIENT.to_string());
        let mut others = HashSet::new();
        for node in self.roots.iter().flat_map(|(_, root)| root.walk()) {
            if node.kind() == "as" || node.kind() == "identifier" && node.text() == "as" {
                others.extend(node.next_sibling().map(N::text));
            }
        }
        for &(file, root) in self.roots {
            for node in root.walk() {
                let Some(path) = named_path(node) else {
                    continue;
                };
                let last = &path[path.len() - 1];
                // `Store::set` is of a type.
                let of_type = path.len() > 1 && starts_upper(&path[0]);
                if (names.contains(last) || others.contains(last))
                    && (!of_type || path[0] == TYPE || others.contains(&path[0]))
                {
                    self.name((file, node), &path, &mut out);
                }
            }
        }
        self.kept(&mut out);
        out
    }

    /// Adds what the name or the path `path` at `at` is of the library.
    fn name(&self, at: At<'a>, path: &[String], found: &mut LibraryCalls<'a>) {
        let (file, node) = at;
        let mut out = Readings {
            tail: path.len() - 1,
            ..Readings::default()
        };
        let (_, scope) = self.path(at, path, &mut out);
        // `set` of `|set| set(x)`, and not of a `use` that is nearer.
        let hidden = (path.len() == 1).then(|| shadowed(node)).flatten();
        let nearer = |hidden: N| {
            scope.is_some_and(|s| s.start() > hidden.start() && s.end() <= hidden.end())
        };
        if hidden.is_some_and(|hidden| !nearer(hidden)) {
            return;
        }
        let sure = !out.other;
        let unread = out.of_macro || out.stopped;
        for path in &out.library {
            match bound(self.bindings, path) {
                Some(id) => {
                    let call = called(node);
                    found.add(file, LibraryCall { call, id, sure });
                }
                None if path == &[CLIENT] => {
                    self.client((file, value_of(node)), &[], sure, found);
                }
                None => {}
            }
        }
        if unread {
            found.unread.push(at);
            found.clients.insert(Vec::new());
        }
    }

    /// Follows a client, or a module of one, through the methods that the code
    /// calls on it and the variable that has it: `let s = with_client(&other).state();`.
    /// `names`: the methods before `value`. Else the code keeps it (see [`Self::kept`]).
    fn client(&self, at: At<'a>, names: &[String], sure: bool, found: &mut LibraryCalls<'a>) {
        let (file, mut value) = at;
        let mut names = names.to_vec();
        loop {
            if let Some((name, call, next)) = method_of(value).and_then(method) {
                value = next;
                names.push(name);
                if let Some(id) = bound(self.bindings, &names) {
                    found.add(file, LibraryCall { call, id, sure });
                    return;
                }
                if !self.is_module(&names) {
                    names.pop(); // `.clone()`
                }
                continue;
            }
            match value.parent() {
                Some(out) if out.is(&TRANSPARENT) => value = out,
                _ => break,
            }
        }
        let declared = value.parent().filter(|p| p.kind() == "let_declaration");
        let declared = declared.filter(|p| !conditional(*p));
        let variable = declared.and_then(|d| d.field("pattern").zip(d.parent()));
        let Some((variable, block)) = variable.filter(|(v, _)| v.kind() == "identifier") else {
            found.clients.insert(names);
            return;
        };
        if !found.read.insert((variable.node.id(), names.clone())) {
            return;
        }
        for node in block.walk() {
            let uses_it = node.kind() == "identifier"
                && node.start() > value.end()
                && node.text() == variable.text()
                && is_value_name(node)
                && shadowed(node).is_some_and(|scope| scope.same(block));
            if uses_it {
                self.client((file, node), &names, false, found);
            }
        }
    }

    /// The names of a module of the library, as `with_client(&other)` has them.
    fn is_module(&self, names: &[String]) -> bool {
        let mut all = self.bindings.names.keys();
        all.any(|name| name.len() > names.len() && name.starts_with(names))
    }

    /// The calls of the clients that the code keeps out of a variable: in a field, an
    /// argument or a result. `x.state().set(..)` can be of each one. `x.set(..)`
    /// with a kept `with_client(&other).state()` is unread: a name alone says too little.
    fn kept(&self, found: &mut LibraryCalls<'a>) {
        if found.clients.is_empty() {
            return;
        }
        let mut methods = Vec::new();
        for &(file, root) in self.roots {
            let all = root.walk().filter_map(|node| Some((node, method(node)?)));
            methods.extend(all.map(|(node, method)| (file, node, method)));
        }
        let mut read = 0;
        while read < found.clients.len() {
            read = found.clients.len();
            for client in found.clients.clone() {
                for (file, _, (name, _, value)) in &methods {
                    let names = joined(&client, [name.clone()]);
                    if self.is_module(&names) {
                        self.client((*file, *value), &names, false, found);
                    }
                }
            }
        }
        for (file, node, (name, call, _)) in methods {
            let known = || found.known.iter().any(|(id, _)| *id == call.node.id());
            let of_one = |client: &Vec<String>| {
                let names = joined(client, [name.clone()]);
                bound(self.bindings, &names).is_some()
            };
            if found.clients.iter().any(of_one) && !known() {
                let place = node.parent().filter(|p| p.kind() == "field_expression");
                found.unread.push((file, place.unwrap_or(node)));
            }
        }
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
                // A file that no `mod` names.
                out.stopped = true;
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
                .filter(|item| item.name == *first)
                .filter_map(|item| item.node)
                .any(|item| item.kind() == "extern_crate_declaration");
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
        // `state::With::set(&client, x)`
        let path: Vec<String> = path.iter().filter(|p| *p != TYPE).cloned().collect();
        let known = path == [CLIENT]
            || path.is_empty()
            || self
                .bindings
                .names
                .keys()
                .any(|name| name.starts_with(&path));
        if !known {
            // As a function that the bindings do not have.
            return self.unknown(out);
        }
        out.library.insert(path);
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
        if out.seen.len() > MOST_PATHS || out.active.len() > MOST_USES {
            out.stopped = true;
            return self.unknown(out);
        }
        let scope = self.scope(at);
        // The parent of a `use`: its names are the ones of this scope and around it.
        let inside = (at.0, at.1.children().first().copied().unwrap_or(at.1));
        // The name of the call is here, also when the scan does not find the rest:
        // it is not the name of a scope around this one.
        let has_name = rest.len() <= out.tail;
        let mut answer = Answer::No;
        for import in scope.imports.get(name).into_iter().flatten() {
            if !out.enter(import) {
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
        for item in scope.items.iter().filter(|item| item.name == *name) {
            answer = answer.max(match self.item(at, item, rest, out) {
                // Another build has another item, or none.
                Answer::Found if !item.sure => Answer::Unknown,
                given => given,
            });
        }
        if answer == Answer::Found {
            return answer;
        }
        for glob in &scope.globs {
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

    /// What `rest` is in the item `item` of the scope `at`.
    fn item(&self, at: At<'a>, item: &Item<'a>, rest: &[String], out: &mut Readings) -> Answer {
        // A path goes through a module or a type; a function is called alone.
        if item.module && rest.is_empty() {
            return other_kind(out);
        }
        let Some(node) = item.node else {
            let files = match item.module {
                true => self.files_of(at.0, &item.name),
                false => vec![],
            };
            out.of_macro |= files.is_empty();
            out.other = true;
            for file in files {
                self.scope_path(file, rest, at, out);
            }
            return Answer::Unknown;
        };
        match node.kind() {
            "extern_crate_declaration" => self.other(&text(node.field("name")), rest, out),
            "mod_item" => {
                match self.module(at.0, node, rest, out) {
                    Answer::Found => return Answer::Found,
                    // The name of the call is here (see `has_name`).
                    Answer::No if rest.len() > out.tail => return Answer::No,
                    _ => out.other = true,
                }
                Answer::Found
            }
            "function_item" | "const_item" | "static_item" if !rest.is_empty() => other_kind(out),
            "macro_definition" => Answer::No,
            _ => {
                out.other = true;
                Answer::Found
            }
        }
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
        let moved = attributes(item).iter().any(|a| a.text().contains("path"));
        match moved {
            true => self.files_in(file).collect(),
            false => self.files_of(file, &text(item.field("name"))),
        }
    }

    /// The files of the modules of `file`.
    fn files_in(&self, file: usize) -> impl Iterator<Item = At<'a>> + '_ {
        let all = self.roots.iter().copied();
        all.filter(move |&(child, _)| self.places.parents(child).contains(&file))
    }

    /// The files of a `mod name;` in `file`.
    fn files_of(&self, file: usize, name: &str) -> Vec<At<'a>> {
        let name = name.strip_prefix("r#").unwrap_or(name);
        let is_it = |&(child, _): &At| module_name(&self.files[child].name) == name;
        self.files_in(file).filter(is_it).collect()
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
            if parents.is_empty() && !self.files[current].root {
                return vec![];
            }
            if self.files[current].root {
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
            // A `use` for the tests is not of the worker.
            if in_test_code(child) && !in_test_code(scope) {
                continue;
            }
            if is_macro(child) {
                out.of_macro(child);
            }
            match child.kind() {
                "use_declaration" => out.import(child, !conditional(child)),
                "let_declaration" | "impl_item" => {}
                _ => {
                    let name = child.field("alias").or_else(|| child.field("name"));
                    out.items.extend(name.map(|name| Item {
                        name: name.text(),
                        node: Some(child),
                        module: child.kind() == "mod_item",
                        sure: !conditional(child),
                    }));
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

    /// Each `use .. ;`, `mod name` and `fn name` in the tokens of a macro.
    fn of_macro(&mut self, node: N) {
        let tokens: Vec<N> = node.walk().filter(|n| n.children().is_empty()).collect();
        for pair in tokens.windows(2) {
            let kind = pair[0].text();
            if ["mod", "fn"].contains(&kind.as_str()) && pair[1].kind() == "identifier" {
                self.items.push(Item {
                    name: pair[1].text(),
                    node: None,
                    module: kind == "mod",
                    sure: false,
                });
            }
        }
        uses_in_macro(node, &mut |item| self.import(item, false));
    }
}

/// The name or the path that `node` ends, when the code has it as a value or as
/// a function: `state::set`, not the `state` of it, a pattern or a `use`.
fn named_path(node: N) -> Option<Vec<String>> {
    let parent = node.parent()?;
    if parent.kind() == "token_tree" {
        return (node.kind() == "identifier").then(|| path_in_macro(node))?;
    }
    let names_it = node.is(&["identifier", "scoped_identifier"])
        && is_value_name(node)
        && !in_use(node)
        && parent.kind() != "attribute"
        && !parent.field("name").is_some_and(|name| name.same(node));
    names_it.then(|| parts(Some(node)))
}

/// The same in the tokens of a macro: `state::set`, `state::set::<T>`, and `set`
/// with `( .. )` after it.
fn path_in_macro(node: N) -> Option<Vec<String>> {
    let text_of = |node: Option<N>| node.map(N::text).unwrap_or_default();
    let next = node.next_sibling();
    if text_of(next) == "::" && text_of(next.and_then(N::next_sibling)) != "<" {
        return None;
    }
    let mut path = vec![node.text()];
    let mut before = node.prev_sibling();
    while let Some(colons) = before.filter(|b| b.text() == "::") {
        let part = colons.prev_sibling();
        let part = part.filter(|p| p.is(&["identifier", "crate", "self", "super"]));
        path.insert(0, text_of(part));
        before = part.and_then(N::prev_sibling);
    }
    if text_of(before) == "." {
        return None;
    }
    if path.len() == 1 {
        return text_of(next).starts_with('(').then_some(path);
    }
    // `use a::b;`, `use a::{b::c}`
    let list = node.parent()?.prev_sibling();
    (text_of(before) != "use" && text_of(list) != "::").then_some(path)
}

/// The call of `name`, as `state::set::<T>(x)`; the name itself when the code
/// does not call it.
fn called(name: N) -> N {
    let mut function = name;
    while let Some(up) = function.parent() {
        if !up.field("function").is_some_and(|f| f.same(function)) {
            break;
        }
        match up.kind() {
            "generic_function" => function = up,
            "call_expression" => return up,
            _ => break,
        }
    }
    name
}

/// The value of the call of `name`: in a macro, its arguments.
fn value_of(name: N) -> N {
    let arguments = name.next_sibling().filter(|_| in_macro(name));
    let arguments = arguments.filter(|n| n.kind() == "token_tree");
    arguments.unwrap_or_else(|| called(name))
}

fn in_macro(node: N) -> bool {
    node.parent().is_some_and(|p| p.kind() == "token_tree")
}

/// The name of the method that the code calls on `value`, or of its field.
fn method_of(value: N) -> Option<N> {
    if in_macro(value) {
        let dot = value.next_sibling().filter(|dot| dot.text() == ".");
        return dot.and_then(N::next_sibling);
    }
    let field = value.parent().filter(|p| p.kind() == "field_expression");
    let field = field.filter(|p| p.field("value").is_some_and(|v| v.same(value)));
    field.and_then(|p| p.field("field"))
}

/// The method that `name` is: its name, the call, and the value of the call.
fn method(name: N) -> Option<(String, N, N)> {
    if name.kind() == "field_identifier" {
        let field = name.parent().filter(|p| p.kind() == "field_expression")?;
        let call = called(field);
        return (!call.same(field)).then(|| (name.text(), call, call));
    }
    let after_dot = |n: N| n.prev_sibling().is_some_and(|dot| dot.text() == ".");
    if name.kind() != "identifier" || !in_macro(name) || !after_dot(name) {
        return None;
    }
    let mut arguments = name.next_sibling()?;
    if arguments.text() == "::" {
        // `.set::<Order>(x)`
        while arguments.kind() != "token_tree" {
            arguments = arguments.next_sibling()?;
        }
    }
    (arguments.kind() == "token_tree").then(|| (name.text(), name, arguments))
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
