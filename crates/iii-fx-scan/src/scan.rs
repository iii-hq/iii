// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The scan of a worker folder.

mod bodies;
mod called;
mod classes;
mod drops;
mod flows;
mod given;
mod held;
mod hooks;
mod left_out;
mod lost;
mod makers;
mod names;
mod outside;
mod predicates;
mod risks;
mod structs;
mod values;

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow};
use regex::Regex;

use crate::access::{Access, Places, access, parameters};
use crate::deps::{Found, path_dependencies};
use crate::entry;
use crate::lang::{
    Asked, Bound, Held, Id, Key, Lang, Library, Packages, Piece, Renames, Scopes, Shapes, Site,
    Span, Work, binds_once, go_imports, held_by_vars, imports_name, module_name, module_path,
    names_class, varied_constants,
};
use crate::schema::Modules;
use crate::source::{
    Source, built, conditions, dependency_sources, in_test_code, sources, unsure_parts,
};
use crate::tree::{N, last_part, object_of, squeeze, starts_upper, text, unquote, within};
use crate::value::{Defined, Definition, read_stated, read_type, statement};
use crate::{
    Bindings, Call, Echo, HELPER_STEPS, HookLines, Inferred, Limit, NODE_STEPS, OTHER_ID, Observer,
    START, Scan, Type, Unread,
};
use classes::Classes;
use held::{Around, Registration};
use left_out::LeftOut;
use names::{Bodies, Names, Visited};
use structs::Named;

// A private function is one that only its worker can call. Python's `\s` also has U+001C to U+001F.
static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\.private\(\)|\bprivate[\s\x1c-\x1f]*[:=][\s\x1c-\x1f]*(true|True)|\bPrivate:[\s\x1c-\x1f]*true")
        .expect("a valid regex")
});
// The names of a Rust crate in its Cargo.toml.
static CRATE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^name[\s\x1c-\x1f]*=[\s\x1c-\x1f]*"([^"]+)""#).expect("a valid regex")
});

/// A node, and the index of its file.
type At<'a> = (usize, N<'a>);

/// The ids that [`Scanner::rust_ids`] reads.
#[derive(Default)]
struct Ids<'a> {
    /// (id, the handler: a caller's call, or None for the registration's; weak).
    found: Vec<(String, Option<At<'a>>, bool)>,
    /// Where the scan cannot read the id.
    unknown: Vec<At<'a>>,
}

fn span_of(file: usize, node: N) -> Span {
    (file, node.start(), node.end())
}

fn enclosing_function<'a>(node: N<'a>, lang: Lang) -> Option<N<'a>> {
    let mut parent = node.parent();
    while let Some(p) = parent {
        if p.is(lang.function_types()) {
            return Some(p);
        }
        parent = p.parent();
    }
    None
}

/// The name that a Rust handler is, when it is one: `save`, or the argument of
/// `RegisterFunction::new(save)` (also `new_async`, with a path).
fn handler_parameter(handler: N, lang: Lang) -> Option<String> {
    let mut node = lang.unwrap(Some(handler))?;
    if node.kind() == "call_expression"
        && node
            .field("function")
            .is_some_and(|f| last_part(&f.text(), "::").starts_with("new"))
        && let [argument] = lang.call_args(node).as_slice()
    {
        node = lang.unwrap(Some(*argument))?;
    }
    (node.kind() == "identifier").then(|| node.text())
}

/// A `let` of `function` before `at` binds `name` to another value than the
/// parameter itself (`let worker = format!("{worker}-x")`), or an assignment
/// changes it. A conversion of the parameter, `let worker = worker.into()`, keeps it.
fn rebound(function: N, at: N, name: &str, lang: Lang) -> bool {
    function.walk().any(|node| {
        // `worker = format!(..)`, `worker += ..`: a `mut` parameter changes too.
        if node.is(&["assignment_expression", "compound_assignment_expr"])
            && node.start() < at.start()
            && node.field("left").is_some_and(|left| left.text() == name)
        {
            return true;
        }
        node.kind() == "let_declaration"
            && node.start() < at.start()
            && node.field("pattern").is_some_and(|pattern| {
                pattern
                    .walk()
                    .any(|n| n.kind() == "identifier" && n.text() == name)
            })
            && !(node
                .field("pattern")
                .is_some_and(|p| p.kind() == "identifier")
                && lang
                    .unwrap(node.field("value"))
                    .is_some_and(|v| v.kind() == "identifier" && v.text() == name))
    })
}

/// For the worker (0) and each path dependency (1, 2, ...), the crates whose
/// code it can name: itself and its path dependencies, in turn. A dependency
/// in the worker folder is code of the worker (0).
fn crate_sees(folder: &Path, dependencies: &[crate::deps::Dependency]) -> Vec<HashSet<usize>> {
    let worker = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let index: HashMap<&Path, usize> = dependencies
        .iter()
        .enumerate()
        .map(|(i, d)| (d.folder.as_path(), i + 1))
        .collect();
    let crate_of = |folder: &PathBuf| {
        index
            .get(folder.as_path())
            .copied()
            .or_else(|| folder.starts_with(&worker).then_some(0))
    };
    let mut sees = vec![(0..=dependencies.len()).collect::<HashSet<usize>>()];
    for start in 1..=dependencies.len() {
        let mut seen = HashSet::from([start]);
        let mut todo = vec![start];
        while let Some(current) = todo.pop() {
            if current == 0 {
                // A dependency of code in the worker folder sees the worker.
                seen.extend(0..=dependencies.len());
                break;
            }
            // Edges not known (the walk stopped before it): no limit.
            let Some(uses) = &dependencies[current - 1].uses else {
                seen.extend(0..=dependencies.len());
                break;
            };
            for used in uses {
                match crate_of(used) {
                    Some(next) => {
                        if seen.insert(next) {
                            todo.push(next);
                        }
                    }
                    // Through a crate that the scan does not read (vendor, SDK,
                    // out of the bounds), it can name any code: no limit.
                    None => {
                        seen.extend(0..=dependencies.len());
                        todo.clear();
                    }
                }
            }
        }
        sees.push(seen);
    }
    sees
}

/// `bool(text)`: a text that is there and not empty.
fn truthy(text: &Option<String>) -> bool {
    text.as_deref().is_some_and(|t| !t.is_empty())
}

/// A parameter of a helper (see [`Scanner::passed_by`]). Two with one value have the same callers.
#[derive(PartialEq, Eq, Hash)]
enum Passed {
    /// JavaScript, Python: the place of the parameter in the calls of `keys`, and its name
    /// when a caller can give it by the name.
    Place {
        lang: Lang,
        keys: Vec<Key>,
        at: Option<usize>,
        name: Option<String>,
        omissible: bool,
    },
    Name(Span, String),
}

/// The text of a constant. None: the scan does not find one text for it.
type Constant = Option<String>;

/// A call of a helper: its file, the call, the argument, and whether it is weak.
type Step<'a> = (usize, N<'a>, Option<N<'a>>, bool);

/// What a node names: with the number of arguments of a call, and what the scan knows of it.
type Called = (Key, Option<usize>, Option<held::Known>);

struct Scanner<'a> {
    files: &'a [Source],
    langs: Vec<Lang>,
    roots: Vec<N<'a>>,
    /// The names of each JavaScript and Python file.
    scopes: Vec<Scopes<'a>>,
    /// The constants of each crate: the worker first, then each path dependency. A constant
    /// counts for code of its own language: a page in TypeScript gives none to Rust.
    constants: Vec<HashMap<(Lang, String), String>>,
    /// The names of `constants` with two values: the scan does not know which one a file means.
    /// Of Rust it keeps one (see `varied`).
    ambiguous: HashSet<(Lang, String)>,
    /// The constants in the body of a Python class: (file, class, name). None: two values.
    in_classes: HashMap<(usize, String, String), Constant>,
    /// The Python names that an object can have its own value for: `self.SAVE = ..`, and
    /// `SAVE: str = ..` in a class, which a dataclass takes as a parameter.
    own_fields: HashSet<String>,
    /// The members of objects that the worker writes, `ids.SAVE = ..`, each with its files (see
    /// [`Lang::written_members`]).
    written: HashMap<(Lang, String), HashSet<usize>>,
    /// The Rust constants with another value in another build, with their crate:
    /// the value is not known.
    varied: HashSet<(usize, String)>,
    /// The crate of each file: an index in `constants`.
    crate_of: Vec<usize>,
    /// For each crate, the crates whose code its code can name: itself and
    /// its path dependencies, in turn. The worker (0) names each one.
    sees: Vec<HashSet<usize>>,
    /// The files that hold the module of each file (see [`Places`]).
    places: Option<Places>,
    /// The crates that define a trait of this name.
    traits: HashMap<String, HashSet<usize>>,
    definitions: HashMap<Key, Vec<At<'a>>>,
    names: Names<'a>,
    given: given::Calls<'a>,
    classes: Classes<'a>,
    /// What lets an object hold a free function, and for each file, whether
    /// another module can import its free functions (see [`Lang::definition_keys`]).
    held: Held,
    exported: Vec<bool>,
    shapes: Shapes,
    handlers: BTreeMap<String, Vec<At<'a>>>,
    handler_spans: HashSet<Span>,
    modules: HashSet<String>,
    /// The path dependencies, by the names that the code calls them: the index in `sees`.
    crates: HashMap<String, usize>,
    bound_names: HashSet<Span>,
    function_reach: BTreeMap<String, Vec<At<'a>>>,
    bodies: Bodies,
    /// Who can call each Rust definition, and its number of parameters.
    callable: RefCell<HashMap<Span, (Access, Option<usize>)>>,
    /// The types of the Rust code, and the code of each field that holds a
    /// function (see [`held`]).
    types: OnceCell<held::Types<'a>>,
    held_fields: RefCell<held::Fields<'a>>,
    /// The Rust types with a `drop` (see [`drops`]).
    drops: OnceCell<drops::Drops<'a>>,
    /// The functions in the values of a field whose type the scan does not know.
    given_fields: RefCell<held::Fields<'a>>,
    /// What the scan knows of each Rust call (see [`Scanner::known`]).
    known: RefCell<HashMap<Span, Option<held::Known>>>,
    /// The callers of the helpers (see [`Self::one_step`]).
    steps: RefCell<HashMap<Passed, Rc<Vec<Step<'a>>>>>,
    /// The parameters of the helpers that give a request, which the scan followed to their
    /// callers, and whether a caller gives a request.
    passed: RefCell<HashMap<Passed, bool>>,
    /// The same of the ones that give an id: whether a caller gives one.
    passed_ids: RefCell<HashMap<Passed, bool>>,
    /// What each argument gives (see [`Scanner::asked`]).
    arguments: RefCell<HashMap<(usize, usize), Vec<Asked<'a>>>>,
    /// The keys whose kept values are calls already (see [`Self::kept_calls`]).
    kept_keys: RefCell<HashSet<Key>>,
    /// See [`Scanner::exported_constant`], by the file, the name and the steps.
    exported_constants: RefCell<HashMap<(usize, String, usize), Option<Constant>>>,
}

impl<'a> Scanner<'a> {
    fn new(files: &'a [Source], most_steps: usize) -> Self {
        let work = Work::new(most_steps);
        let scopes = |src: &'a Source| {
            let root = N::new(src.root(), &src.code);
            if !matches!(src.lang(), Lang::JavaScript | Lang::Python) {
                return Scopes::new(root);
            }
            let scopes = Scopes::counted(root, &work);
            scopes.step(NODE_STEPS * src.root().descendant_count());
            scopes
        };
        Self {
            files,
            langs: files.iter().map(Source::lang).collect(),
            roots: files
                .iter()
                .map(|src| N::new(src.root(), &src.code))
                .collect(),
            scopes: files.iter().map(scopes).collect(),
            constants: vec![HashMap::new()],
            ambiguous: HashSet::new(),
            in_classes: HashMap::new(),
            own_fields: HashSet::new(),
            written: HashMap::new(),
            varied: HashSet::new(),
            crate_of: vec![0; files.len()],
            sees: vec![HashSet::from([0])],
            places: None,
            traits: HashMap::new(),
            definitions: HashMap::new(),
            names: Names::default(),
            given: given::Calls::default(),
            classes: Classes::default(),
            held: Held::default(),
            exported: Vec::new(),
            shapes: Shapes::default(),
            handlers: BTreeMap::new(),
            handler_spans: HashSet::new(),
            modules: HashSet::new(),
            crates: HashMap::new(),
            bound_names: HashSet::new(),
            function_reach: BTreeMap::new(),
            bodies: Bodies::default(),
            callable: RefCell::new(HashMap::new()),
            types: OnceCell::new(),
            drops: OnceCell::new(),
            held_fields: RefCell::new(HashMap::new()),
            given_fields: RefCell::new(HashMap::new()),
            known: RefCell::new(HashMap::new()),
            steps: RefCell::new(HashMap::new()),
            passed: RefCell::new(HashMap::new()),
            arguments: RefCell::new(HashMap::new()),
            passed_ids: RefCell::new(HashMap::new()),
            kept_keys: RefCell::new(HashSet::new()),
            exported_constants: RefCell::new(HashMap::new()),
        }
    }

    fn name(&self, file: usize) -> &'a str {
        &self.files[file].name
    }

    /// (target, how) for an id expression, or (None, "not known").
    fn resolve(&self, file: usize, expression: Option<N<'a>>) -> (Option<String>, &'static str) {
        let value = self.langs[file].unwrap(expression);
        if let Some(literal) = unquote(value) {
            return (Some(literal), "fixed text");
        }
        // The nearest declaration of the name gives its value: a constant of the same
        // name in another function does not.
        match value.and_then(|value| self.langs[file].bound(&self.scopes[file], value)) {
            Some(Bound::Value(value, _)) => {
                return match unquote(Some(value)) {
                    Some(constant) => (Some(constant), "constant"),
                    None => (None, "not known"),
                };
            }
            None => {}
            Some(Bound::Outside) => {
                if let Some(constant) = self.imported(file, &text(value)) {
                    let how = constant.as_ref().map_or("not known", |_| "constant");
                    return (constant, how);
                }
            }
            Some(_) => return (None, "not known"),
        }
        if let Some((object, name)) = value.and_then(|value| self.langs[file].member(value)) {
            return match self.member_constant(file, object, &name) {
                Some(constant) => (Some(constant), "constant"),
                None => (None, "not known"),
            };
        }
        // The last name of a longer expression, `prefix + SAVE`, is not its value.
        let is_name = value.is_some_and(|value| match self.langs[file] {
            Lang::Rust => value.kind() != "binary_expression",
            _ => value.is(&["identifier", "shorthand_property_identifier"]),
        });
        let written = text(value);
        let name = last_part(last_part(&written, "::"), ".");
        match self.constant(file, name).filter(|_| is_name) {
            Some(constant) => (Some(constant), "constant"),
            None => (None, "not known"),
        }
    }

    /// The constant `object.name` of JavaScript, Python and Go. None when the code does not say
    /// which one it is: a field of a payload can have the name of any constant.
    ///
    /// ```text
    /// import * as ids from './ids', import app.ids    `ids.SAVE`: what that file exports
    /// const ids = { SAVE }                             `ids.SAVE`: the name `SAVE`
    /// class Ids: SAVE = "db::a"                        `Ids.SAVE`, also of an import, `self.SAVE`
    /// import "example.com/w/ids"                       `ids.Save`: a constant of the Go code
    /// ```
    fn member_constant(&self, file: usize, object: N<'a>, name: &str) -> Constant {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let written = object.text();
        if lang == Lang::Go {
            let imported = go_imports(self.roots[file], &written);
            return imported.then(|| self.constant(file, name)).flatten();
        }
        let member = (lang, name.to_string());
        let writers = self.written.get(&member);
        let any_written = || self.written.contains_key(&(lang, "*".to_string()));
        let changed = || writers.is_some() || any_written() || lang.writes_any_of(scopes, &written);
        if lang == Lang::Python && changed() {
            return None;
        }
        let of_class = |file: usize, class: String| {
            let key = (file, class, name.to_string());
            self.in_classes.get(&key).cloned()
        };
        if lang == Lang::Python {
            let around = scopes.around(object);
            let class = around.iter().find(|part| part.kind() == "class_definition");
            if let Some(class) = class.filter(|_| ["self", "cls"].contains(&&*written)) {
                // The object, or a class that extends this one, can have another value.
                let one = !self.ambiguous.contains(&member) && !self.own_fields.contains(name);
                let own = of_class(file, text(class.field("name")));
                return own.flatten().filter(|_| one);
            }
            if object.kind() == "identifier" && names_class(scopes, object) {
                return of_class(file, written).flatten();
            }
        }
        // `app.ids` of `import app.ids` starts with a name too.
        let first = object.walk().find(|part| part.kind() == "identifier")?;
        if lang == Lang::Python && !imports_name(scopes, first) {
            return None; // of a `from ids import *`, or not known
        }
        match lang.bound(scopes, first)? {
            // JavaScript: no code can write a member of `import * as ids`.
            Bound::Outside => {}
            Bound::Value(value, _) if lang.is_module(value) => {
                if changed() {
                    return None;
                }
            }
            Bound::Value(value, of) if first.same(object) && !lang.gives(scopes, of, first) => {
                if writers.is_some_and(|files| files.contains(&file)) {
                    return None;
                }
                return self.resolve(file, Some(lang.name_in(value, name)?)).0;
            }
            _ => return None,
        }
        let mut values = BTreeSet::new();
        for (module, original) in lang.imported(scopes, &first.text())? {
            let exported = |module: &str| {
                let from = [(module.to_string(), name.to_string())];
                self.constant_from(file, name, &from, HELPER_STEPS)
            };
            let dot = if module.ends_with('.') { "" } else { "." };
            let part = format!("{module}{dot}{original}");
            let value = if original == "*" {
                // `import app.ids`: `app` is not that module, and `app.ids` is.
                let whole = match module.split_once('.') {
                    Some((package, _)) if lang == Lang::Python && package == first.text() => {
                        *module == written
                    }
                    _ => first.same(object),
                };
                if !whole {
                    continue;
                }
                exported(module)
            } else if lang != Lang::Python || !first.same(object) {
                None
            } else if self.files_of(file, &part).is_empty() {
                let files = self.files_of(file, module).into_iter();
                one_of(
                    files
                        .filter_map(|to| of_class(to, original.clone()))
                        .collect(),
                )
            } else {
                exported(&part) // `from app import ids`
            };
            values.insert(value.flatten());
        }
        one_of(values).flatten()
    }

    /// The constant that an import gives the name `name` in `file`: the one that the file of
    /// the import exports, which can be of another file in turn. None for a name that no import
    /// gives, and `Some(None)` when the scan does not find one text for it.
    fn imported(&self, file: usize, name: &str) -> Option<Constant> {
        let from = self.langs[file].imported(&self.scopes[file], name)?;
        Some(self.constant_from(file, name, from, HELPER_STEPS).flatten())
    }

    /// The constant that the modules `from`, each with the name there, give `name` in `file`.
    /// None when no one has it.
    fn constant_from(
        &self,
        file: usize,
        name: &str,
        from: &[(String, String)],
        steps: usize,
    ) -> Option<Constant> {
        let mut values = BTreeSet::new();
        // Python: `from kit import *` of a package can give the name another value.
        let stars = match self.langs[file] {
            Lang::Python => Lang::Python.imported(&self.scopes[file], "*"),
            _ => None,
        };
        let mut stars = stars.into_iter().flatten();
        if stars.any(|(module, _)| self.files_of(file, module).is_empty()) {
            values.insert(None);
        }
        for (module, original) in from {
            let all = original == "*";
            let original = if all { name } else { original };
            let files = self.files_of(file, module);
            if files.is_empty() && !all {
                values.insert(None);
            }
            for to in files {
                let value = self.exported_constant(to, original, steps);
                // `export *` of two files: the other one can have it.
                if value.is_some() || !all {
                    values.insert(value.flatten());
                }
            }
        }
        one_of(values)
    }

    /// The constant that `file` gives another file as `name`. None when it does not have it.
    fn exported_constant(&self, file: usize, name: &str, steps: usize) -> Option<Constant> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let steps = steps.checked_sub(1).filter(|_| !scopes.over());
        let Some(steps) = steps else {
            return Some(None);
        };
        let key = (file, name.to_string(), steps);
        if let Some(known) = self.exported_constants.borrow().get(&key) {
            return known.clone();
        }
        let of_import = |name: &str| {
            let from = lang.imported(scopes, name)?;
            self.constant_from(file, name, from, steps)
        };
        let own = |name: &str| match lang.at_top(scopes, name) {
            Bound::Value(value, _) => Some(unquote(Some(value))),
            Bound::Outside => of_import(name),
            _ => Some(None),
        };
        let (all, named): (Vec<_>, Vec<_>) =
            (lang.exports(scopes, name).into_iter()).partition(|(_, original)| original == "*");
        let value = if named.is_empty() {
            let from: Vec<_> = (all.into_iter())
                .filter_map(|(module, original)| Some((module?, original)))
                .collect();
            let public = from.is_empty() || lang.declares_export(scopes, name);
            let of_all = || self.constant_from(file, name, &from, steps);
            // A name that the file does not export can be the one of an `export *` too.
            let of_file = || match lang.at_top(scopes, name) {
                // JavaScript: an import is an export only in `named`.
                Bound::Outside if lang == Lang::JavaScript => None,
                _ => own(name),
            };
            (!public).then(of_all).flatten().or_else(of_file)
        } else {
            // `export { A as SAVE }` is `A`, also when the file has its own `SAVE`.
            let of_export = |(module, original): (Option<String>, String)| match module {
                Some(module) => self.constant_from(file, name, &[(module, original)], steps),
                None => own(&original),
            };
            one_of(
                named
                    .into_iter()
                    .map(|one| of_export(one).flatten())
                    .collect(),
            )
        };
        let mut known = self.exported_constants.borrow_mut();
        known.insert(key, value.clone());
        value
    }

    /// The files of the worker that `module` can be in an import of `file`.
    fn files_of(&self, file: usize, module: &str) -> Vec<usize> {
        self.scopes[file].step(1 + self.files.len() / 16);
        let Some((path, whole)) = module_path(self.name(file), module) else {
            return vec![];
        };
        let is_module = |to: &usize| {
            let rest = module_name(self.name(*to)).strip_suffix(path.as_str());
            self.langs[*to] == self.langs[file]
                && rest.is_some_and(|rest| rest.is_empty() || !whole && rest.ends_with('/'))
        };
        (0..self.files.len()).filter(is_module).collect()
    }

    /// Whether `x.f(..)` in `file`, with this number of arguments (None: not
    /// known), can be a call of the Rust method `definition` of `to`, as rustc
    /// sees it (see [`crate::access`]): the scan does not know the type of `x`.
    fn can_call(&self, file: usize, arguments: Option<usize>, to: usize, definition: N) -> bool {
        let (access, parameters) = *self
            .callable
            .borrow_mut()
            .entry(span_of(to, definition))
            .or_insert_with(|| (access(definition), parameters(definition)));
        let same_number = arguments
            .zip(parameters)
            .is_none_or(|(arguments, parameters)| arguments == parameters);
        same_number
            && self
                .places
                .as_ref()
                .is_none_or(|places| places.sees(file, to, access))
    }

    /// Whether code in `file` can call the definition `definition` of `to`: a
    /// path dependency cannot name the code of the worker, or of a crate that
    /// it does not depend on. Only a method of an `impl` of a trait that it
    /// can see (its own, of its dependencies, or of a crate that the scan does
    /// not read, as `std`) can run from it, through a trait object or a generic.
    /// And it is of the same language: a name of Go is no function of a page.
    fn can_name(&self, file: usize, to: usize, definition: N) -> bool {
        if self.langs[file] != self.langs[to] {
            return false;
        }
        let (from, owner) = (self.crate_of[file], self.crate_of[to]);
        let Some(sees) = self.sees.get(from) else {
            return true;
        };
        if sees.contains(&owner) {
            return true;
        }
        // Dropped only when the impl surely names a trait of a crate that the
        // caller cannot see: a local path (`Trait`, `crate::`, `self::`, `super::`)
        // to a trait that the impl's own crate defines. `tower::Service` or
        // `my_ui::Store` can be another trait of the same name.
        let Some(path) = crate::lang::impl_trait_path(definition) else {
            return false;
        };
        let name = last_part(&path, "::").to_string();
        let local = !path.contains("::")
            || ["crate::", "self::", "super::"]
                .iter()
                .any(|prefix| path.starts_with(prefix));
        let defined = |c: &usize| {
            self.traits
                .get(&name)
                .is_some_and(|crates| crates.contains(c))
        };
        let surely_unseen = local
            && defined(&owner)
            && !sees.iter().any(defined)
            && !self.imports_from_out(to, &name);
        !surely_unseen
    }

    /// Whether a `use` of `file` can bring the name `name` from out of its
    /// crate: `use my_ui::Render as Adapter`, `use my_ui::*`. A `use crate::..`,
    /// `self::..` or `super::..` cannot.
    fn imports_from_out(&self, file: usize, name: &str) -> bool {
        self.roots[file].walk().any(|node| {
            if node.kind() != "use_declaration" {
                return false;
            }
            let Some(argument) = node.field("argument") else {
                return true;
            };
            let path = argument.text();
            let local = ["crate::", "self::", "super::"]
                .iter()
                .any(|prefix| path.starts_with(prefix));
            let names = path.contains('*')
                || path
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|word| word == name);
            names && !local
        })
    }

    /// The value of the constant `name` for code in `file`: the one of its own
    /// crate (the worker, or one path dependency), else the one value that the
    /// other crates give it. A dependency's constant does not replace the worker's.
    fn constant(&self, file: usize, name: &str) -> Option<String> {
        let own = self.crate_of.get(file).copied().unwrap_or(0);
        let lang = self.langs[file];
        let rust = lang == Lang::Rust;
        if rust && self.varied.contains(&(own, name.to_string())) {
            return None;
        }
        let key = (lang, name.to_string());
        if !rust && self.ambiguous.contains(&key) {
            return None;
        }
        if let Some(value) = self.constants.get(own).and_then(|c| c.get(&key)) {
            return Some(value.clone());
        }
        if rust && self.varied.iter().any(|(_, varied)| varied == name) {
            return None;
        }
        let mut values = self.constants.iter().filter_map(|c| c.get(&key));
        let first = values.next()?;
        values.all(|value| value == first).then(|| first.clone())
    }

    /// When the id is a parameter of a helper: (caller file, caller call, argument) for each call
    /// of the helper. The argument is None when the caller leaves out a parameter that has a
    /// default value. A call with fewer arguments than a required parameter needs is a call of
    /// another function with the same name, and it is not here.
    fn one_step(&self, file: usize, node: N, expression: Option<N>) -> Rc<Vec<Step<'a>>> {
        self.one_step_of(file, node, &text(self.langs[file].unwrap(expression)))
    }

    /// [`Self::one_step`] of the parameter `name` of the function around `node`.
    fn one_step_of(&self, file: usize, node: N, name: &str) -> Rc<Vec<Step<'a>>> {
        let Some(helper) = self.function_around(file, node) else {
            return Rc::default();
        };
        let key = self.passed_by(file, helper, name.to_string());
        if let Some(known) = self.steps.borrow().get(&key) {
            return known.clone();
        }
        let steps = Rc::new(self.callers_of(file, helper, name));
        self.steps.borrow_mut().insert(key, steps.clone());
        steps
    }

    /// The calls of `helper`, each one with what it gives for the parameter `name`.
    fn callers_of(&self, file: usize, helper: N, name: &str) -> Vec<Step<'a>> {
        let lang = self.langs[file];
        let params = lang.params(helper);
        let Some(param) = params.iter().find(|param| param.name == name) else {
            return vec![];
        };
        // The calls that can call the helper: `x.register("a", f)` is not a call of a
        // free function `register` that nothing holds. A call that only a member key
        // finds (`x.register(..)` of a method, or of a held function) is weak: `x` can be
        // another object. On `self` or `this` it is the method of the object.
        let mut callers: Vec<(usize, N<'a>, bool)> = Vec::new();
        for key in lang.definition_keys(helper, file, self.exported[file], &self.held) {
            let member = matches!(key, Key::Member(..) | Key::Method(..));
            let found = self.callers(&key);
            self.scopes[file].step(found.len());
            for caller in found {
                let (f, call) = caller.at;
                if self.langs[f] != lang {
                    continue;
                }
                let weak = !caller.sure || member && !self.langs[f].on_self(call);
                callers.push((f, call, weak));
            }
        }
        callers
            .sort_by_key(|&(f, call, weak)| (f, call.start(), std::cmp::Reverse(call.end()), weak));
        // A call found by a strong key and a weak one is strong: it sorts first.
        callers.dedup_by_key(|&mut (f, call, _)| span_of(f, call));
        let mut out = Vec::new();
        for (caller_file, caller, weak) in callers {
            let caller_lang = self.langs[caller_file];
            let args = caller_lang.call_args(caller);
            // Rust has no default or rest parameter: a call with another number of
            // arguments is a call of another function of the same name
            // (`configuration::register(&iii, seed)`). A method called by its path,
            // `Type::f(&x, ..)`, has its `self` as the first argument.
            let mut shift = 0;
            if lang == Lang::Rust && caller_lang == Lang::Rust && helper.kind() == "function_item" {
                let by_path = caller
                    .field("function")
                    .is_some_and(|f| f.kind() == "scoped_identifier");
                if lang.has_self(helper) && by_path && args.len() == params.len() + 1 {
                    shift = 1;
                } else if args.len() != params.len() {
                    // `ask(#[cfg(unix)] "a::b", #[cfg(windows)] "a::c", x)`: the argument
                    // is not known. It is no weak caller: a weak one goes away in silence.
                    let lists = [helper.field("parameters"), caller.field("arguments")];
                    if lists.into_iter().flatten().any(unsure_parts) {
                        out.push((caller_file, caller, None, false));
                    }
                    continue;
                }
                // `f(#[cfg(unix)] a: A, b: B)` and `f(b, #[cfg(windows)] c)`: the place
                // of an argument is not the same in each build.
                let of = |list: Option<N>| list.map(conditions).unwrap_or_default();
                let (of_params, of_args) = (
                    of(helper.field("parameters")),
                    of(caller.field("arguments")),
                );
                // The parameters count `self`, and `args` can too.
                let own_self = of_params.len().saturating_sub(params.len());
                if of_params.get(own_self..) != of_args.get(shift..) {
                    out.push((caller_file, caller, None, false));
                    continue;
                }
            }
            // By its place, or by its name: Python `send(id="state::get")`.
            let by_name = || {
                (param.by_name && caller_lang == Lang::Python)
                    .then(|| crate::lang::keyword_argument(caller, name))
                    .flatten()
            };
            let argument = param.at.and_then(|at| args.get(at + shift).copied());
            match argument.or_else(by_name) {
                Some(argument) => out.push((caller_file, caller, Some(argument), weak)),
                None if param.omissible => out.push((caller_file, caller, None, weak)),
                None => {}
            }
        }
        out
    }

    /// [`Self::one_step`], and again from each caller that passes a parameter of
    /// its own function, up to [`HELPER_STEPS`] helpers: `register(ctx, "a::b", f)`
    /// calls `register_with(ctx, id, f)`, which registers `id`. A caller is weak
    /// when one step of its path is weak. A helper that passes the parameter to
    /// itself adds no caller. A caller is one per argument: `relay(a, b)` that
    /// sends `a` or `b` gives both arguments of a call of `relay`.
    fn helper_steps(
        &self,
        file: usize,
        node: N<'a>,
        expression: Option<N<'a>>,
    ) -> Vec<(usize, N<'a>, Option<N<'a>>, bool)> {
        let name = text(self.langs[file].unwrap(expression));
        self.helper_steps_of(file, node, &name, expression)
    }

    /// [`Self::helper_steps`] of the parameter `name`; `expression` is where
    /// it is written, if it is a node.
    fn helper_steps_of(
        &self,
        file: usize,
        node: N<'a>,
        name: &str,
        expression: Option<N<'a>>,
    ) -> Vec<(usize, N<'a>, Option<N<'a>>, bool)> {
        let key = |file, node, argument: Option<N>| {
            (span_of(file, node), argument.map(|a| (a.start(), a.end())))
        };
        let mut out = Vec::new();
        let mut seen = HashSet::from([key(file, node, expression)]);
        let mut todo = vec![(file, node, expression, false, 1)];
        let mut first = true;
        while let Some((file, node, expression, weak, depth)) = todo.pop() {
            let steps = if std::mem::take(&mut first) {
                self.one_step_of(file, node, name)
            } else {
                self.one_step(file, node, expression)
            };
            self.scopes[file].step(steps.len());
            for &(caller_file, caller, argument, caller_weak) in &*steps {
                let weak = weak || caller_weak;
                // A parameter that the caller's function changes before the call is not passed on.
                let changed = argument.is_some_and(|a| {
                    let lang = self.langs[caller_file];
                    let a = lang.unwrap(Some(a)).unwrap_or(a);
                    if let Some(bound) = lang.bound(&self.scopes[caller_file], a) {
                        return !matches!(bound, Bound::Parameter(_));
                    }
                    a.kind() == "identifier"
                        && enclosing_function(caller, lang)
                            .is_some_and(|f| rebound(f, caller, &a.text(), lang))
                });
                let passed_on = depth < HELPER_STEPS
                    && !changed
                    && argument.is_some_and(|a| self.resolve(caller_file, Some(a)).0.is_none())
                    && !self.one_step(caller_file, caller, argument).is_empty();
                if !passed_on {
                    out.push((caller_file, caller, argument, weak));
                } else if seen.insert(key(caller_file, caller, argument)) {
                    todo.push((caller_file, caller, argument, weak, depth + 1));
                }
            }
        }
        // As `one_step`: a caller found strong and weak is strong.
        out.sort_by_key(|&(f, call, argument, weak)| {
            let argument = argument.map(|a| (a.start(), a.end()));
            (
                f,
                call.start(),
                std::cmp::Reverse(call.end()),
                argument,
                weak,
            )
        });
        out.dedup_by_key(|&mut (f, call, argument, _)| key(f, call, argument));
        out
    }

    /// The ids of a Rust registration whose id expression is no fixed text
    /// and no constant, or None for another shape (a parameter of a helper):
    ///
    /// ```text
    /// format!("{worker}::configuration-id")   a `format!` of fixed texts, constants, and at most one
    ///                                         parameter of its function: one id for each caller of
    ///                                         the function; a handler that is a parameter of the
    ///                                         function is the caller's call, as a helper's
    /// self.id, let Self { id, .. } = self     a field of `self`, or of a parameter by its type: each
    /// spec.id, with `spec: &Spec`             value that the code gives the field of that type (see
    ///                                         [`structs`]), each one read as above; the handler is the registration's
    /// ```
    ///
    /// So `ConsoleUi::new("state")`, which sets the field to
    /// `format!("{worker}::ui-content")`, gives `state::ui-content` to the
    /// registration of that field in `ConsoleUi::register`. A value that the scan
    /// cannot read is in `unknown`: (file, node) where the scan cannot read the id.
    fn rust_ids(
        &self,
        file: usize,
        call: N<'a>,
        expression: N<'a>,
        handler: N<'a>,
    ) -> Option<Ids<'a>> {
        let lang = self.langs[file];
        if lang != Lang::Rust {
            return None;
        }
        let value = lang.unwrap(Some(expression))?;
        if crate::lang::format_pieces(value).is_some() {
            // A handler that names a parameter comes from the caller, as with a helper.
            let params: Vec<String> = enclosing_function(call, lang)
                .map(|function| lang.params(function).into_iter().map(|p| p.name).collect())
                .unwrap_or_default();
            let from_caller =
                handler_parameter(handler, lang).is_some_and(|name| params.contains(&name));
            return Some(self.rust_values(file, value, from_caller));
        }
        let (owner, field) = crate::lang::field_of_type(value)?;
        let mut ids = match self.struct_of(file, owner) {
            Named::One(item) => self.field_ids(item, &field, &mut HashSet::new()),
            _ => Ids {
                unknown: vec![(file, call)],
                ..Ids::default()
            },
        };
        if !ids.unknown.is_empty() {
            // The registration has an id that the scan cannot read.
            ids.unknown = vec![(file, call)];
        }
        Some(ids)
    }

    /// The ids of the Rust expression `value`: a fixed text or a constant; a
    /// `format!` of them and of at most one parameter of the function around;
    /// or that parameter alone: then one id for each caller of the function
    /// (see [`Self::helper_steps`]). `at_caller`: the handler of such an id is
    /// the call of its caller. A parameter that no caller passes, or that a
    /// `let` gives another value before the `format!`, is not known.
    fn rust_values(&self, file: usize, value: N<'a>, at_caller: bool) -> Ids<'a> {
        let mut ids = Ids::default();
        let lang = self.langs[file];
        let value = lang.unwrap(Some(value)).unwrap_or(value);
        if let (Some(id), _) = self.resolve(file, Some(value)) {
            ids.found.push((id, None, false));
            return ids;
        }
        let pieces = match crate::lang::format_pieces(value) {
            Some(pieces) => pieces,
            None if value.kind() == "identifier" => vec![Piece::Name(value.text())],
            None => {
                ids.unknown.push((file, value));
                return ids;
            }
        };
        let pieces: Vec<Piece> = pieces
            .into_iter()
            .map(|piece| match piece {
                Piece::Name(name) => match self.constant(file, &name) {
                    Some(constant) => Piece::Text(constant),
                    None => Piece::Name(name),
                },
                piece => piece,
            })
            .collect();
        let fill = |hole: &str| -> String {
            pieces
                .iter()
                .map(|piece| match piece {
                    Piece::Text(text) => text.as_str(),
                    Piece::Name(_) => hole,
                })
                .collect()
        };
        // `{worker}::{worker}` has one parameter.
        let mut holes: Vec<&String> = pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Name(name) => Some(name),
                Piece::Text(_) => None,
            })
            .collect();
        holes.sort();
        holes.dedup();
        let name = match holes.as_slice() {
            [] => {
                ids.found.push((fill(""), None, false));
                return ids;
            }
            [name] => name.to_string(),
            _ => {
                ids.unknown.push((file, value));
                return ids;
            }
        };
        let function = enclosing_function(value, lang);
        let parameter =
            function.is_some_and(|function| lang.params(function).iter().any(|p| p.name == name));
        if !parameter || function.is_some_and(|function| rebound(function, value, &name, lang)) {
            ids.unknown.push((file, value));
            return ids;
        }
        let steps = self.helper_steps_of(file, value, &name, None);
        for &(caller_file, caller, argument, weak) in &steps {
            let id = argument
                .and_then(|argument| self.resolve(caller_file, Some(argument)).0)
                .filter(|id| !id.is_empty());
            match id {
                Some(id) => {
                    ids.found
                        .push((fill(&id), at_caller.then_some((caller_file, caller)), weak))
                }
                // A weak caller can be a call of another object.
                None if !weak => ids.unknown.push((caller_file, caller)),
                None => {}
            }
        }
        if steps.is_empty() {
            ids.unknown.push((file, value));
        }
        ids
    }

    /// The calls that the requests of the engine calls `calls` give: one
    /// for each id, on the line of the call or of the caller that gives the id
    /// or the request. A request that the scan does not know is a call with no
    /// target. Each one with its place: two calls on one line can be equal. All the calls
    /// of a helper are followed together, the ones with the fewest helpers first: so the
    /// scan goes to the callers of a helper one time.
    fn engine_calls(&self, calls: Vec<(usize, N<'a>, Vec<Asked<'a>>)>) -> Vec<(Span, Call)> {
        let mut found = Vec::new();
        let first = calls.into_iter();
        let mut todo: VecDeque<_> = first
            .map(|(file, call, asked)| (file, call, asked, 1))
            .collect();
        while let Some((file, call, asked, depth)) = todo.pop_front() {
            let with_id = asked.iter().any(|part| matches!(part, Asked::Id(_)));
            let not_known = |part| {
                let (at, mut found) = self.call(file, call, None, Some(part));
                if with_id {
                    found.how = OTHER_ID.to_string();
                }
                (at, found)
            };
            for part in asked {
                let name = match part {
                    Asked::Id(id) => {
                        self.call_of_id(file, call, id, &mut found);
                        continue;
                    }
                    Asked::Unread(part) => {
                        found.push(not_known(part));
                        continue;
                    }
                    Asked::Text | Asked::Nothing => continue,
                    Asked::Passed(name) => name,
                };
                // The name can be in a request of another function than the call.
                let helper = self.function_around(file, call);
                let helper = helper.filter(|_| self.one_function(file, name, call));
                let key = helper.map(|helper| self.passed_by(file, helper, name.text()));
                let known = (key.as_ref()).and_then(|key| self.passed.borrow().get(key).copied());
                let mut read = known.unwrap_or(false);
                if let Some(key) = key.filter(|_| known.is_none() && depth <= HELPER_STEPS) {
                    found.extend(self.kept_calls(file, call, name, 1));
                    let steps = self.one_step(file, call, Some(name));
                    self.scopes[file].step(steps.len());
                    for &(file, caller, argument, _) in &*steps {
                        let asked = match argument {
                            Some(argument) => self.asked(file, argument),
                            None => vec![Asked::Unread(caller)],
                        };
                        // `response.send("text")` says nothing of a wrapper `send(request)`.
                        read |= asked.iter().any(|part| match part {
                            Asked::Text => {
                                let id = self.resolve(file, argument).0;
                                id.is_none_or(|id| id.contains("::"))
                            }
                            part => !matches!(part, Asked::Nothing),
                        });
                        todo.push_back((file, caller, asked, depth + 1));
                    }
                    self.passed.borrow_mut().insert(key, read);
                }
                if !read {
                    found.push(not_known(name));
                }
            }
        }
        found
    }

    /// What finds the callers that give the parameter `name` of `helper`: many functions of a
    /// built file have one short name, and each call of that name is one of all of them.
    fn passed_by(&self, file: usize, helper: N, name: String) -> Passed {
        let lang = self.langs[file];
        let of_name = matches!(lang, Lang::JavaScript | Lang::Python);
        let mut params = lang.params(helper).into_iter();
        let param = params.find(|param| of_name && param.name == name);
        match param {
            Some(param) => Passed::Place {
                lang,
                keys: lang.definition_keys(helper, file, self.exported[file], &self.held),
                at: param.at,
                name: param.by_name.then_some(name),
                omissible: param.omissible,
            },
            None => Passed::Name(span_of(file, helper), name),
        }
    }

    /// What the argument `argument` gives as a request. Many wrappers of a built file have one
    /// name, and each call of that name is one of all of them.
    fn asked(&self, file: usize, argument: N<'a>) -> Vec<Asked<'a>> {
        let id = (file, argument.node.id());
        if let Some(known) = self.arguments.borrow().get(&id) {
            return known.clone();
        }
        let asked = self.langs[file].asked(&self.scopes[file], argument);
        self.arguments.borrow_mut().insert(id, asked.clone());
        asked
    }

    /// The calls of the id `expression` of a request, into `found`: the id, or
    /// one for each caller of the helper whose parameter it is.
    fn call_of_id(
        &self,
        file: usize,
        call: N<'a>,
        expression: N<'a>,
        found: &mut Vec<(Span, Call)>,
    ) {
        let (target, how) = self.resolve(file, Some(expression));
        if target.is_some() {
            let how = how.to_string();
            let (at, known) = self.call(file, call, target, Some(expression));
            return found.push((at, Call { how, ..known }));
        }
        // `expression` can be in a request of another function than the call.
        let lang = self.langs[file];
        let parameter = match lang.bound(&self.scopes[file], expression) {
            Some(bound) => matches!(bound, Bound::Parameter(_)),
            None => true,
        };
        let helper = self.function_around(file, call);
        let helper = helper.filter(|_| parameter && self.one_function(file, expression, call));
        // JavaScript and Python have one entry for each call: the first one gives the callers.
        let once = matches!(lang, Lang::JavaScript | Lang::Python);
        let written = || text(lang.unwrap(Some(expression)));
        let key = helper.map(|helper| self.passed_by(file, helper, written()));
        let known = (key.as_ref()).and_then(|key| self.passed_ids.borrow().get(key).copied());
        let mut read = known.unwrap_or(false);
        if let Some(key) = key.filter(|_| known.is_none()) {
            found.extend(self.kept_calls(file, call, expression, HELPER_STEPS));
            for (file, caller, argument, weak) in self.helper_steps(file, call, Some(expression)) {
                let (lang, scopes) = (self.langs[file], &self.scopes[file]);
                // `iii.call({ .. })` is no call of a wrapper `call(id, input)`: it is read by itself.
                let request = argument.is_some_and(|a| {
                    let id = |part: &Asked| matches!(part, Asked::Id(_));
                    matches!(lang, Lang::JavaScript | Lang::Python)
                        && (object_of(a).is_some() || lang.asked(scopes, a).iter().any(id))
                });
                if weak && request {
                    continue;
                }
                read = true;
                // A caller without the argument: the id is not known, and the text is empty.
                let target = argument.and_then(|a| self.resolve(file, Some(a)).0);
                found.push(self.call(file, caller, target, argument));
            }
            if once {
                self.passed_ids.borrow_mut().insert(key, read);
            }
        }
        if !read {
            found.push(self.call(file, call, None, Some(expression)));
        }
    }

    /// The calls that the scan cannot follow, of the helper around `call` whose parameter
    /// `name` gives the id or the request, and of `steps` helpers that call it with their own
    /// parameter: the code keeps the helper as a value, as `send` of `requests.map(send)`.
    fn kept_calls(&self, file: usize, call: N<'a>, name: N<'a>, steps: usize) -> Vec<(Span, Call)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut todo = vec![(file, call, name, steps)];
        while let Some((file, call, name, steps)) = todo.pop() {
            let lang = self.langs[file];
            let written = text(lang.unwrap(Some(name)));
            let Some(helper) = self.function_around(file, call).filter(|helper| {
                matches!(lang, Lang::JavaScript | Lang::Python)
                    && lang.params(*helper).iter().any(|p| p.name == written)
                    // `copy(from, to)` can give each of the two to `send(id)`.
                    && seen.insert(self.passed_by(file, *helper, written.clone()))
            }) else {
                continue;
            };
            for key in lang.definition_keys(helper, file, self.exported[file], &self.held) {
                if !self.kept_keys.borrow_mut().insert(key.clone()) {
                    continue;
                }
                for (file, value) in self.kept_values(&key) {
                    out.push(self.call(file, value, None, Some(value)));
                }
            }
            if steps > 1 {
                let callers = self.one_step(file, call, Some(name));
                self.scopes[file].step(callers.len());
                for &(file, caller, argument, _) in &*callers {
                    todo.extend(argument.map(|argument| (file, caller, argument, steps - 1)));
                }
            }
        }
        out
    }

    /// The two nodes are directly in the same function.
    fn one_function(&self, file: usize, a: N, b: N) -> bool {
        let function = |node| self.function_around(file, node).map(|f| span_of(file, f));
        function(a) == function(b)
    }

    /// A call in `file` of `target`, which `written` gives.
    fn call(
        &self,
        file: usize,
        call: N,
        target: Option<String>,
        written: Option<N>,
    ) -> (Span, Call) {
        let how = if truthy(&target) {
            "helper"
        } else {
            "not known"
        };
        let found = Call {
            file: self.name(file).to_string(),
            line: call.first_line(),
            target,
            how: how.to_string(),
            text: text(written),
            functions: self.owners(file, call),
        };
        (span_of(file, call), found)
    }

    fn is_handler(&self, file: usize, node: N) -> bool {
        self.handler_spans.contains(&span_of(file, node))
    }

    /// The names that a node calls or names, without going into the nodes that `stop`
    /// gives; of a Rust call, with its number of arguments and what `x` of `x.f(..)` is,
    /// when the scan knows them.
    /// Then the functions that it takes from a field or a `static` (see [`held::kept`]), and
    /// the `drop` of the values that it makes (see [`drops`]).
    fn references(
        &self,
        file: usize,
        node: N<'a>,
        stop: &dyn Fn(usize, N<'a>) -> bool,
    ) -> (HashSet<Called>, Vec<At<'a>>) {
        let lang = self.langs[file];
        let mut out = HashSet::new();
        let mut held = Vec::new();
        let mut todo = vec![node];
        let mut first = true;
        while let Some(current) = todo.pop() {
            let is_node = std::mem::take(&mut first);
            if !is_node && stop(file, current) {
                continue;
            }
            if lang.foreign(current, file, &self.shapes)
                || self.bound_names.contains(&span_of(file, current))
            {
                continue;
            }
            let keys = lang.reference_keys(current, file, &self.shapes);
            if !keys.is_empty() {
                let arguments = crate::access::arguments(current);
                let known = (lang == Lang::Rust).then(|| self.known(file, current));
                let known = known.flatten();
                out.extend(keys.into_iter().map(|key| (key, arguments, known.clone())));
            }
            if lang == Lang::Rust {
                held.extend(self.kept(file, current).flatten().into_iter().flatten());
                // The name of a handler, as `Page::load`, makes no value (see `entries_of`).
                if !is_node {
                    held.extend(self.drops(file, current));
                }
            }
            todo.extend(built(current));
        }
        (out, held)
    }

    /// The definitions that the roots name, and the ones those name, and so on.
    fn reach(&self, roots: &[At<'a>], stop: &dyn Fn(usize, N<'a>) -> bool) -> Vec<At<'a>> {
        self.reach_with(roots, stop, Visited::default())
    }

    /// The code names a function of the worker that has code, as `has` says. A new object is none:
    /// a library can call its methods, `kit.handler(new Store())`.
    fn names_code(
        &self,
        roots: &[At<'a>],
        stop: &dyn Fn(usize, N<'a>) -> bool,
        has: impl Fn(At<'a>) -> bool,
    ) -> bool {
        if roots.iter().any(|&at| has(at)) {
            return true;
        }
        let mut visited = Visited::default();
        visited.no_objects = true;
        let reached = self.reach_with(roots, stop, visited);
        reached.into_iter().any(has)
    }

    fn reach_with(
        &self,
        roots: &[At<'a>],
        stop: &dyn Fn(usize, N<'a>) -> bool,
        mut visited: Visited<'a>,
    ) -> Vec<At<'a>> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut todo = roots.to_vec();
        loop {
            if todo.is_empty() {
                self.follow_captured(&mut visited, &mut todo);
            }
            let Some((file, node)) = todo.pop() else {
                break;
            };
            if !seen.insert(span_of(file, node)) {
                continue;
            }
            if self.langs[file].is_class(node) {
                if !visited.no_objects {
                    self.made((file, node), stop, &mut visited, &mut todo);
                }
                continue;
            }
            out.push((file, node));
            self.decorated((file, node), stop, &mut visited, &mut todo);
            self.step((file, node), stop, &mut visited, &mut todo);
        }
        out
    }

    /// The definitions that the node names, into `todo`.
    fn step(
        &self,
        (file, node): At<'a>,
        stop: &dyn Fn(usize, N<'a>) -> bool,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        if matches!(self.langs[file], Lang::JavaScript | Lang::Python) {
            return self.follow(file, node, stop, visited, todo);
        }
        let (names, held) = self.references(file, node, stop);
        todo.extend(held);
        for (name, arguments, known) in names {
            let can_run =
                |to| (known.as_ref()).is_none_or(|known| self.can_run((file, node), known, to));
            let named: Vec<At> = (self.definitions.get(&name).into_iter().flatten())
                .filter(|&&(to, definition)| self.can_name(file, to, definition))
                .filter(|&&to| can_run(to))
                .copied()
                .collect();
            let can_call = |&(to, definition): &At| self.can_call(file, arguments, to, definition);
            // `x.f()` can be a method of any type, also of a crate that the scan does
            // not read. A name or a path that the scan finds is one of its functions.
            let sure = matches!(name, Key::Method(_)) || named.iter().any(can_call);
            todo.extend(named.into_iter().filter(|at| !sure || can_call(at)));
        }
    }

    /// The lines of which only a part is in one of these functions, with other code that has a call
    /// (see [`Scan::parts`]).
    fn parts_of(&self, reached: &[At]) -> Vec<(String, usize, usize, usize)> {
        // Of each line: its text, and the columns of its parts.
        let mut lines = BTreeMap::new();
        let its = |lang: Lang| matches!(lang, Lang::Rust | Lang::JavaScript);
        for &(file, node) in reached.iter().filter(|at| its(self.langs[at.0])) {
            for (line, text, columns) in node.edges() {
                let of_line = lines.entry((file, line)).or_insert((text, vec![]));
                of_line.1.push(columns);
            }
        }
        for &(file, node) in reached {
            let between = (file, node.first_line() + 1)..(file, node.last_line());
            if between.start < between.end {
                let whole: Vec<_> = lines.range(between).map(|(at, _)| *at).collect();
                lines.retain(|at, _| !whole.contains(at));
            }
        }
        let mut out = Vec::new();
        for ((file, line), (text, parts)) in lines {
            let is_around = |at: usize| !parts.iter().any(|part| part.contains(&(at + 1)));
            let mut calls = text.iter().enumerate().filter(|(_, b)| b"(!".contains(b));
            if calls.any(|(at, _)| is_around(at)) {
                let name = self.name(file);
                let part = |part: Range<usize>| (name.to_string(), line, part.start, part.end);
                out.extend(parts.into_iter().map(part));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The functions that can run first when somebody calls the function of `handler` (see
    /// [`entry`]): each one that its name can be. `None`: in doubt.
    fn entries_of(
        &self,
        handler: At<'a>,
        fixed: &mut HashMap<usize, HashMap<String, N<'a>>>,
    ) -> Option<Vec<At<'a>>> {
        let (file, node) = handler;
        let lang = self.langs[file];
        let given = entry::given(lang, node)?;
        let mut entries = Vec::new();
        if given.is(lang.function_types()) {
            entries.push((file, given));
        } else if lang == Lang::JavaScript {
            let names = || entry::fixed_names(self.roots[file]);
            let names = fixed.entry(file).or_insert_with(names);
            entries.push((file, *names.get(&given.text())?));
        } else if lang == Lang::Rust && !self.is_local(given) {
            let mut visited = Visited::default();
            self.step((file, given), &|_, _| false, &mut visited, &mut entries);
        }
        let opens = |&(file, node): &At| {
            let lang = self.langs[file];
            node.is(lang.function_types()) && entry::only_opens(lang, node)
        };
        (!entries.is_empty() && entries.iter().all(opens)).then_some(entries)
    }

    /// The functions that only give back what they get, with the code that runs there (see
    /// [`Self::echo`]).
    fn echoes(&self, all: Vec<(String, Option<Registration<'a>>)>) -> BTreeMap<String, Around<'a>> {
        let mut out: BTreeMap<String, Option<Around>> = BTreeMap::new();
        for (id, of) in all {
            let into = out.entry(id).or_insert_with(|| Some(Around::default()));
            *into = into.take().zip(of).and_then(|(mut all, of)| {
                all.add(self.echo(of)?);
                Some(all)
            });
        }
        out.into_iter()
            .filter_map(|(id, around)| Some((id, around?)))
            .collect()
    }

    /// The node is a function of the worker, or has one in it.
    fn has_code(&self, at: At<'a>) -> bool {
        self.has_one_of(at, self.langs[at.0].function_types())
    }

    /// The node is the code of a hook, or has it in it. For Rust a closure: a function such as
    /// `fn new() -> Hooks` can only make the hook.
    fn has_hook_code(&self, at: At<'a>) -> bool {
        let lang = self.langs[at.0];
        let kinds = match lang {
            Lang::Rust => &["closure_expression"],
            _ => lang.function_types(),
        };
        self.has_one_of(at, kinds)
    }

    fn has_one_of(&self, (file, node): At<'a>, kinds: &[&str]) -> bool {
        let lang = self.langs[file];
        let is_code = |inner: N| inner.is(kinds) && !in_tests(lang, inner);
        node.is(kinds) || node.walk().any(is_code)
    }

    fn owners(&self, file: usize, node: N) -> Vec<String> {
        let ran = self.bodies.ran(file, node);
        self.scopes[file].step(1 + ran.ids.len());
        // A line can run at the start and in a function too, as the build of an adapter.
        let at_start = ran.start && !ran.in_handler || ran.in_hook;
        if at_start || ran.ids.is_empty() && self.function_around(file, node).is_none() {
            return std::iter::once(START.to_string()).chain(ran.ids).collect();
        }
        ran.ids.into_iter().collect()
    }
}

/// The only value of `values`, `Some(None)` for more than one.
fn one_of(mut values: BTreeSet<Constant>) -> Option<Constant> {
    let one = values.pop_first()?;
    Some(one.filter(|_| values.is_empty()))
}

/// What a call names. A function of the library as a value names itself.
fn callee(call: N) -> Option<N> {
    let is_name = call.is(&["identifier", "scoped_identifier"]);
    call.field("function").or(is_name.then_some(call))
}

/// The file has its own function that registers one: it can keep the handler.
fn own_registration(lang: Lang, root: N) -> bool {
    const NAMES: [&str; 6] = [
        "register_function",
        "registerFunction",
        "RegisterFunction",
        "RegisterFunctionTyped",
        "fn",
        "Fn",
    ];
    let mut functions = root.walk().filter(|node| node.is(lang.function_types()));
    functions.any(|node| {
        let name = lang.function_name(node);
        name.is_some_and(|name| NAMES.contains(&name.as_str()))
    })
}

/// A registration at `call` whose id the scan cannot read.
fn unread_id(file: &str, call: N) -> Unread {
    Unread {
        file: file.to_string(),
        line: call.first_line(),
        id: None,
        why: "the scan cannot read its id".to_string(),
    }
}

/// The node is in the tests of the worker. Only Rust has them in the code of the worker, and
/// to go up from each node of a large file is slow.
fn in_tests(lang: Lang, node: N) -> bool {
    lang == Lang::Rust && in_test_code(node)
}

/// A text of at most 80 characters, for a message.
fn shortened(text: &str) -> String {
    if text.chars().count() <= 80 {
        return text.to_string();
    }
    text.chars().take(77).chain("...".chars()).collect()
}

/// The id that `fn` infers: `<worker>::<handler>`, each part `[A-Za-z0-9_-]+`, as
/// the SDKs take it. None with no worker name, or a part out of that pattern
/// (`a.b`, `a::b`, `café`): the SDK refuses the definition without `function_id`.
fn inferred(worker: Option<&str>, handler: &str) -> Option<String> {
    let part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let worker = worker.filter(|worker| part(worker))?;
    part(handler).then(|| format!("{worker}::{handler}"))
}

pub(crate) fn scan(
    folder: &Path,
    bindings: Option<&Bindings>,
    worker: Option<&str>,
    modules: &BTreeSet<PathBuf>,
    most_steps: usize,
) -> Result<Scan> {
    let mut files = sources(folder)?;
    if files.is_empty() {
        return Ok(Scan::default());
    }
    let own = files.len();
    // The code of the local path dependencies runs in the worker too.
    let Found {
        read: dependencies,
        mut refused,
    } = path_dependencies(folder)?;
    let mut crate_of = vec![0; own];
    for (index, dependency) in dependencies.iter().enumerate() {
        let read = dependency_sources(dependency)?;
        if read.is_empty() {
            refused.push(dependency.no_code());
        }
        crate_of.extend(std::iter::repeat_n(index + 1, read.len()));
        files.extend(read);
    }
    let packages = Rc::new(Packages::new(files.iter().zip(&crate_of).map(
        |(file, package)| match package.checked_sub(1) {
            Some(dependency) => (&*dependencies[dependency].folder, file),
            None => (folder, file),
        },
    )));
    let worker = Worker {
        folder,
        own,
        crate_of,
        dependencies,
        refused,
        bindings,
        name: worker,
        modules,
        packages,
    };
    let mut left_out: Vec<LeftOut> = Vec::new();
    let mut most = most_steps;
    for runs in 1.. {
        let steps = match scan_files(&worker, &files, &left_out, most)? {
            Ok(scan) => return Ok(scan),
            Err(steps) => steps,
        };
        let over = left_out::too_large(&steps, &left_out, most_steps, runs);
        if over.is_empty() {
            most = usize::MAX; // no code is left to leave out
        }
        for file in over {
            left_out.push(LeftOut::of(file, &mut files[file])?);
        }
    }
    unreachable!("each scan leaves out a file, and the last one has no limit")
}

/// A worker that the scan reads.
struct Worker<'w> {
    folder: &'w Path,
    /// The number of files in the folder. The ones of the path dependencies are after them.
    own: usize,
    crate_of: Vec<usize>,
    dependencies: Vec<crate::deps::Dependency>,
    refused: Vec<crate::deps::Refused>,
    bindings: Option<&'w Bindings>,
    name: Option<&'w str>,
    modules: &'w BTreeSet<PathBuf>,
    packages: Rc<Packages>,
}

/// What the files of a worker say, or the work on each file when it is too much.
fn scan_files(
    worker: &Worker,
    files: &[Source],
    left_out: &[LeftOut],
    most_steps: usize,
) -> Result<std::result::Result<Scan, Vec<usize>>> {
    let Worker {
        folder,
        own,
        crate_of,
        dependencies,
        refused,
        bindings,
        name: worker,
        modules,
        packages,
    } = worker;
    let (own, bindings, worker) = (*own, *bindings, *worker);
    let mut s = Scanner::new(files, most_steps);
    for scopes in &s.scopes {
        scopes.tell_packages(packages);
    }
    s.constants = vec![HashMap::new(); dependencies.len() + 1];
    s.crate_of = crate_of.clone();
    s.sees = crate_sees(folder, dependencies);

    // The modules of the worker: a name of one of them can be a local function.
    for &root in &s.roots {
        for node in root.walk() {
            if node.kind() == "mod_item" {
                s.modules.insert(text(node.field("name")));
            }
            // `cfg_if! { if #[cfg(unix)] { mod unix; } }`
            if node.kind() == "mod"
                && let Some(name) = node.next_sibling().filter(|n| n.kind() == "identifier")
            {
                s.modules.insert(name.text());
            }
        }
    }
    if let Some(over) = s.over() {
        return Ok(Err(over));
    }
    // A Rust worker with a lib and a bin: `main.rs` names the lib by its crate name, as `iii_state::boot::start`.
    let crate_names = |cargo: &Path| -> Result<Vec<String>> {
        let manifest =
            fs::read_to_string(cargo).with_context(|| format!("read {}", cargo.display()))?;
        // Python reads the text with universal newlines.
        let manifest = manifest.replace("\r\n", "\n").replace('\r', "\n");
        Ok(CRATE_NAME
            .captures_iter(&manifest)
            .map(|found| found[1].replace('-', "_"))
            .collect())
    };
    let cargo = folder.join("Cargo.toml");
    if cargo.exists() {
        s.modules.extend(crate_names(&cargo)?);
    }
    // A crate of a workspace in the folder is the worker's too (`worker_core::reg::register(..)`):
    // the `Cargo.toml` of each folder of a Rust file. One that cannot be read names none.
    let mut manifests = BTreeSet::new();
    for file in files[..own].iter().filter(|file| file.lang() == Lang::Rust) {
        let mut dir = folder.join(&file.name);
        while dir.pop() && dir.starts_with(folder) && dir != *folder {
            manifests.insert(dir.join("Cargo.toml"));
        }
    }
    for cargo in manifests.iter().filter(|cargo| cargo.is_file()) {
        if let Ok(names) = crate_names(cargo) {
            s.modules.extend(names);
        }
    }
    // A path dependency, by the names that the code calls it: `iii_console_ui::register(..)`.
    for dependency in dependencies {
        s.modules.extend(dependency.names.iter().cloned());
    }
    for (index, dependency) in dependencies.iter().enumerate() {
        for name in &dependency.names {
            s.crates.insert(name.clone(), index + 1);
        }
    }
    let rust: Vec<At> = s.rust_files().collect();
    s.shapes.renames = Renames::new(&rust, &s.modules);
    s.places = Some(Places::new(files, &s.roots, &s.crate_of, modules));
    // What lets an object hold a free function: the keys of the definitions need it.
    // The SDK gets the handler of a registration: no object of the worker holds it. Not
    // when the worker has its own `register_function` or `fn` (it can keep the handler),
    // or the receiver is an import of another module (`functions.register_function`).
    let all_sites: Vec<Vec<Site>> = s
        .roots
        .iter()
        .enumerate()
        .map(|(file, &root)| s.langs[file].registrations(root))
        .collect();
    let own = |(file, &root): (usize, &N)| own_registration(s.langs[file], root);
    let own_registration = s.roots.iter().enumerate().any(own);
    if !own_registration {
        for (file, sites) in all_sites.iter().enumerate() {
            let lang = s.langs[file];
            let other = lang.other_imports(s.roots[file]);
            for site in sites {
                let to_sdk = site.call.kind() == "decorator"
                    || lang
                        .receiver_root(site.call)
                        .is_none_or(|root| !other.contains(&root));
                if !to_sdk {
                    continue;
                }
                for node in [site.handler, site.call] {
                    if node.is(&["identifier", "decorator"]) {
                        s.held.registered.insert(span_of(file, node));
                    }
                }
            }
        }
    }
    for (file, &root) in s.roots.iter().enumerate() {
        let lang = s.langs[file];
        lang.values(root, file, &s.held.registered, &mut s.held.values);
        lang.shapes(&s.scopes[file], file, &mut s.shapes, &mut s.names.members);
        if lang == Lang::Python {
            s.held.dynamic |= crate::lang::python_imports(root, &mut s.held.imported);
        }
    }
    let scopes: Vec<_> = s.langs.iter().copied().zip(&s.scopes).collect();
    let members = Rc::new(Lang::members(&scopes, &s.shapes));
    s.scopes.iter().for_each(|scopes| scopes.tell(&members));
    s.exported = (0..files.len())
        .map(|file| s.langs[file].exported(s.roots[file], s.name(file), &s.held))
        .collect();

    let mut go_vars = Vec::new();
    for (file, &root) in s.roots.clone().iter().enumerate() {
        let lang = s.langs[file];
        if lang == Lang::Rust {
            for node in root.walk() {
                if node.kind() == "trait_item" {
                    s.traits
                        .entry(text(node.field("name")))
                        .or_default()
                        .insert(s.crate_of[file]);
                }
            }
        }
        if lang == Lang::Rust {
            let names = varied_constants(root).into_iter();
            s.varied.extend(names.map(|name| (s.crate_of[file], name)));
        }
        for name in lang.written_members(&s.scopes[file]) {
            s.written.entry((lang, name)).or_default().insert(file);
        }
        for (node, name, value) in lang.constants(root) {
            if lang == Lang::Python {
                let around = s.scopes[file].around(node);
                let scope =
                    |part: &&N| part.kind() == "class_definition" || part.is(lang.function_types());
                let class = around.iter().find(scope);
                if let Some(class) = class.filter(|part| part.kind() == "class_definition") {
                    if node.field("type").is_some() {
                        s.own_fields.insert(name.clone());
                    }
                    let once = binds_once(&s.scopes[file], *class, &name);
                    let class = text(class.field("name"));
                    let known = s.in_classes.entry((file, class, name.clone()));
                    let known = known.or_insert_with(|| Some(value.clone()));
                    if !once || known.as_ref() != Some(&value) {
                        *known = None;
                    }
                }
            }
            let name = (lang, name);
            if s.constants[s.crate_of[file]]
                .insert(name.clone(), value.clone())
                .is_some_and(|old| old != value)
            {
                s.ambiguous.insert(name);
            }
        }
        if lang == Lang::Go {
            go_vars.extend(held_by_vars(root));
        }
        for node in root.walk() {
            if lang == Lang::Python && node.is(&["assignment", "augmented_assignment"]) {
                let left = node.field("left").map(N::walk).into_iter().flatten();
                let fields = left.filter(|part| part.kind() == "attribute");
                s.own_fields
                    .extend(fields.map(|field| text(field.field("attribute"))));
            }
            if lang.is_class(node) {
                s.add_class(file, node);
            }
            if node.is(lang.function_types()) && !in_tests(lang, node) {
                for key in lang.definition_keys(node, file, s.exported[file], &s.held) {
                    s.definitions.entry(key).or_default().push((file, node));
                }
            }
            // A call in a Rust `mod tests` is not a caller of a helper.
            if node.is(lang.call_types()) && !in_tests(lang, node) {
                s.add_caller(file, node);
            }
        }
    }

    // `var first = sync.OnceValue(load)`, and then `var other = first`.
    let mut is_done = false;
    while !is_done {
        is_done = true;
        for (name, of) in go_vars.iter().rev() {
            let functions = s.definitions.get(of).cloned().unwrap_or_default();
            for key in [Key::Name(name.clone()), Key::Member(Lang::Go, name.clone())] {
                let known = s.definitions.entry(key).or_default();
                for at in &functions {
                    if !known.iter().any(|one| one.0 == at.0 && one.1.same(at.1)) {
                        known.push(*at);
                        is_done = false;
                    }
                }
            }
        }
    }

    // The registered functions, and the code each one runs first. A private
    // function is one that only its worker can call; other workers observe it.
    let mut private = BTreeSet::new();
    let mut registrations: Vec<(usize, N, Option<String>)> = Vec::new();
    let mut registered: Vec<predicates::Registered> = Vec::new();
    // The handlers that a helper caller gives, by how a key found the caller (see `one_step`).
    let mut weak_handlers: HashSet<Span> = HashSet::new();
    let mut strong_handlers: HashSet<Span> = HashSet::new();
    let mut inferred_ids = Vec::new();
    // The function sites with a known id, whose handler types give the schemas: (id, file, handler).
    let mut sites: Vec<(String, usize, N)> = Vec::new();
    // Each registration, by its id. None: the scan is not sure of the id.
    let mut by_id: Vec<(String, Option<Registration>)> = Vec::new();
    // The registrations whose code the scan cannot read.
    let mut unread: Vec<Unread> = Vec::new();
    for (file, its_sites) in all_sites.into_iter().enumerate() {
        for Site {
            call,
            id: id_of,
            handler,
        } in its_sites
        {
            // A registration in a Rust `mod tests` is not one of the worker.
            if in_tests(s.langs[file], call) {
                continue;
            }
            let mut function_id = match &id_of {
                Id::Written(expression) => s.resolve(file, Some(*expression)).0,
                Id::Inferred(name) => inferred(worker, name),
                Id::Unknown => None,
            };
            let mut all_ids = BTreeSet::new();
            let mut all_known = true;
            if let Some(id) = function_id.clone().filter(|id| !id.is_empty()) {
                // A build tool can rename a JavaScript function: the check compares the id with the run.
                if matches!(id_of, Id::Inferred(_)) && s.langs[file] == Lang::JavaScript {
                    inferred_ids.push(Inferred {
                        file: s.name(file).to_string(),
                        line: call.first_line(),
                        id: id.clone(),
                    });
                }
                s.handlers
                    .entry(id.clone())
                    .or_default()
                    .push((file, handler));
                strong_handlers.insert(span_of(file, handler));
                // The id of a constant with two values can be the other one: no schemas.
                // A fixed text has its quotes: it is not the name of a constant.
                let ambiguous_id = match id_of {
                    Id::Written(expression) => {
                        let written = text(s.langs[file].unwrap(Some(expression)));
                        let name = last_part(last_part(&written, "::"), ".");
                        s.ambiguous.contains(&(s.langs[file], name.to_string()))
                    }
                    _ => false,
                };
                let registration = Registration {
                    file,
                    call,
                    handler,
                    caller: None,
                };
                by_id.push((id.clone(), (!ambiguous_id).then_some(registration)));
                // A registration or an `fn` definition: TypeScript types give the schemas.
                if !ambiguous_id {
                    sites.push((id, file, handler));
                }
            } else if let Id::Written(expression) = id_of
                && let Some(read) = s.rust_ids(file, call, expression, handler)
            {
                // A Rust `format!`, or a field of `self` (see `rust_ids`).
                let mut ids = BTreeSet::new();
                for (id, at, weak) in read.found {
                    let (handler_file, handler) = at.unwrap_or((file, handler));
                    s.handlers
                        .entry(id.clone())
                        .or_default()
                        .push((handler_file, handler));
                    let span = span_of(handler_file, handler);
                    // The registration's own handler is strong; a caller's call can be weak.
                    if weak && at.is_some() {
                        weak_handlers.insert(span);
                    } else {
                        strong_handlers.insert(span);
                    }
                    by_id.push((id.clone(), None));
                    ids.insert(id);
                }
                let mut unknown = read.unknown;
                if ids.is_empty() && unknown.is_empty() {
                    unknown.push((file, call));
                }
                for &(unknown_file, node) in &unknown {
                    unread.push(unread_id(s.name(unknown_file), node));
                }
                all_ids.extend(ids.iter().cloned());
                all_known = unknown.is_empty();
                // Each id of a private registration is private.
                if PRIVATE.is_match(&call.text()) {
                    private.extend(ids.iter().filter(|id| !id.is_empty()).cloned());
                }
                if all_known && ids.len() == 1 {
                    function_id = ids.pop_first();
                }
            } else if let Id::Written(expression) = id_of {
                // A registration helper: the id and the handler come from its callers.
                let mut ids = BTreeSet::new();
                let steps = s.helper_steps(file, call, Some(expression));
                if steps.is_empty() {
                    unread.push(unread_id(s.name(file), call));
                }
                // A caller without the argument gives an id that is not known.
                for (caller_file, caller, argument, weak) in steps {
                    let (caller_id, _) = match argument {
                        Some(argument) => s.resolve(caller_file, Some(argument)),
                        None => (None, "not known"),
                    };
                    match caller_id.filter(|id| !id.is_empty()) {
                        Some(id) => {
                            s.handlers
                                .entry(id.clone())
                                .or_default()
                                .push((caller_file, caller));
                            let registration = Registration {
                                file,
                                call,
                                handler,
                                caller: Some((caller_file, caller)),
                            };
                            by_id.push((id.clone(), (!weak).then_some(registration)));
                            let span = span_of(caller_file, caller);
                            if weak {
                                weak_handlers.insert(span);
                            } else {
                                strong_handlers.insert(span);
                            }
                            ids.insert(id);
                        }
                        None => {
                            all_known = false;
                            // A weak caller can be a call of another object: no function of its own.
                            if !weak {
                                unread.push(unread_id(s.name(caller_file), caller));
                            }
                        }
                    }
                }
                all_ids.extend(ids.iter().cloned());
                // One id for each caller: it is the id of the registration, for `private` and for the laws.
                if all_known && ids.len() == 1 {
                    function_id = ids.pop_first();
                }
            } else {
                // An `fn` definition whose id the scan cannot know.
                unread.push(unread_id(s.name(file), call));
            }
            registrations.push((file, call, function_id.clone()));
            all_ids.extend(function_id.clone().filter(|id| !id.is_empty()));
            registered.push(predicates::Registered {
                file,
                call,
                handler,
                ids: all_ids,
                all_known,
            });
            if truthy(&function_id) && PRIVATE.is_match(&call.text()) {
                private.insert(function_id.unwrap_or_default());
            }
        }
    }
    // A weak handler (see `one_step`) is the start of its function, and not a
    // handler that stops the reach of another function or owns its lines: if
    // `x` of `x.register("a", f)` is another object, the call stays in the
    // function around it.
    weak_handlers.retain(|span| !strong_handlers.contains(span));
    s.handler_spans = s
        .handlers
        .values()
        .flatten()
        .map(|&(file, node)| span_of(file, node))
        .filter(|span| !weak_handlers.contains(span))
        .collect();

    // The calls through a generated binding. The name in one of them, as the `get`
    // of `notes.get(...)`, is a function of another worker, and not a local one.
    let empty = Bindings::default();
    let bindings = bindings.unwrap_or(&empty);
    let mut bound: Vec<Vec<(N, String)>> = (s.roots.iter().enumerate())
        .map(|(file, &root)| s.langs[file].binding_calls(root, bindings))
        .collect();
    let mut unsure: HashSet<Span> = HashSet::new();
    let mut not_followed: HashSet<Span> = HashSet::new();
    if let Some(places) = &s.places {
        let library = Library::new(&rust, s.files, places, &s.modules, bindings).calls();
        for (file, found) in library.calls {
            let span = span_of(file, found.call);
            if !found.sure {
                unsure.insert(span);
            }
            bound[file].push((found.call, found.id));
        }
        not_followed.extend(
            library
                .unread
                .iter()
                .map(|&(file, node)| span_of(file, node)),
        );
    }
    for (file, calls) in bound.iter_mut().enumerate() {
        // A call in a Rust `mod tests` is not one of the worker.
        calls.retain(|(call, _)| !in_tests(s.langs[file], *call));
        for (call, _) in calls {
            let function = callee(*call)
                .ok_or_else(|| anyhow!("a call through a binding without a function"))?;
            // A name that can be of the worker too: the reach goes to its function.
            if !unsure.contains(&span_of(file, *call)) {
                s.bound_names.insert(span_of(file, function));
            }
        }
    }

    if let Some(over) = s.over() {
        return Ok(Err(over));
    }

    // A function reaches its handler, and every local function the handler names. The
    // handler of another function is not run by its registration: the reach stops there.
    let hooks = s.hooks(&registrations);
    // No registration of a hook runs it, as no registration runs a handler.
    s.handler_spans.extend(hooks.only_calls(&s));
    let predicates = s.predicates(&registered);
    s.handler_spans.extend(&predicates.spans);
    let mut hooks = s.code_of(hooks);
    unread.extend(std::mem::take(&mut hooks.unread));
    let is_handler = |file: usize, node: N| s.is_handler(file, node);
    // Rust: also what the handler takes from the function around it, as `h` of
    // `RegisterFunction::new(move |x| h(x))`.
    let mut function_reach: BTreeMap<String, Vec<At>> = BTreeMap::new();
    let mut called: BTreeMap<String, Vec<At>> = BTreeMap::new();
    // The code of a function without the one of its hooks, and with the ones that a call runs.
    let mut with_no_hook: BTreeMap<String, (Vec<At>, Vec<At>)> = BTreeMap::new();
    // The functions with code of the worker in their handler.
    let mut with_code: HashSet<&String> = HashSet::new();
    for (id, regs) in &s.handlers {
        let mut roots = regs.clone();
        // The same with no predicate: its code says nothing about the handler.
        let mut of_handler: Vec<At> = Vec::new();
        // What a call can start with, and the functions that make the handler; none in doubt.
        let mut starts = Some((Vec::new(), Vec::new()));
        for &(file, handler) in regs {
            if s.langs[file] != Lang::Rust {
                of_handler.push((file, handler));
                continue;
            }
            let parts = crate::lang::predicates::without(handler);
            of_handler.extend(parts.is_none().then_some((file, handler)));
            for &node in parts.iter().flatten() {
                of_handler.push((file, node));
                of_handler.extend(s.captured(file, node).into_iter().flatten());
            }
            match s.captured_and_makers(file, handler) {
                Some((code, makers)) => {
                    if parts.is_none() {
                        of_handler.extend(code.iter().chain(&makers));
                    }
                    roots.extend(code.iter().chain(&makers));
                    if let Some(starts) = &mut starts {
                        starts.0.extend(code);
                        starts.1.extend(makers);
                    }
                }
                None => {
                    starts = None;
                    unread.push(Unread {
                        file: s.name(file).to_string(),
                        line: handler.first_line(),
                        id: Some(id.clone()),
                        why: "its handler can call a function of the code around it that the scan \
                              does not follow"
                            .to_string(),
                    });
                }
            }
        }
        let mut reached = s.reach(&roots, &is_handler);
        let has_code = reached.iter().any(|&at| s.has_code(at));
        if has_code && s.names_code(&of_handler, &is_handler, |at| s.has_code(at)) {
            with_code.insert(id);
        }
        if let Some(code) = predicates.of.get(id) {
            if let Some(starts) = &mut starts {
                starts.0.extend(code);
            }
            roots.extend(code);
            reached = s.reach(&roots, &is_handler);
        }
        if let Some(code) = hooks.of.get(id) {
            if let Some(starts) = &mut starts {
                starts.0.extend(code);
            }
            let of_calls = hooks.of_calls.get(id).into_iter().flatten();
            let of_calls: Vec<At> = roots.iter().chain(of_calls).copied().collect();
            let of_calls = s.reach(&of_calls, &is_handler);
            with_no_hook.insert(id.clone(), (reached, of_calls));
            roots.extend(code);
            reached = s.reach(&roots, &is_handler);
        }
        let is_function = |at: &At| at.1.is(s.langs[at.0].function_types());
        if let Some((mut starts, makers)) = starts
            && !regs.iter().all(is_function)
        {
            starts.extend(s.starts_of(regs, makers, &is_handler));
            called.insert(id.clone(), s.reach(&starts, &is_handler));
        }
        function_reach.insert(id.clone(), reached);
    }
    // The start reaches `main`, the top level of each file, and what they name, but not the handlers.
    let mut start_roots: Vec<At> = Vec::new();
    for key in [Key::Name("main".to_string()), Key::Fn("main".to_string())] {
        start_roots.extend(s.definitions.get(&key).into_iter().flatten().copied());
    }
    for (file, &root) in s.roots.iter().enumerate() {
        if matches!(s.langs[file], Lang::JavaScript | Lang::Python) {
            start_roots.push((file, root));
        }
    }
    start_roots.extend(&hooks.at_start);
    let top_level = |file: usize, node: N| {
        node.is(s.langs[file].function_types())
            && !node.same(s.roots[file])
            && node.parent().is_some_and(|p| p.is(&["program", "module"]))
    };
    let start_stop = |file: usize, node: N| is_handler(file, node) || top_level(file, node);
    let start_reach = s.reach(&start_roots, &start_stop);
    // The top of a file is no body: a line there with no function around it is the start's.
    let start_reach: Vec<At> = (start_reach.into_iter())
        .filter(|&(file, node)| !node.same(s.roots[file]))
        .collect();
    if let Some(over) = s.over() {
        return Ok(Err(over));
    }
    let at_start = (hooks.at_start.iter()).map(|&(file, node)| span_of(file, node));
    let at_start = at_start.collect();
    s.bodies = Bodies::new(&function_reach, &start_reach, &s.handler_spans, &at_start);
    s.function_reach = function_reach;

    // A function whose reach holds no function of the worker: its handler is code that
    // the scan does not read, as `other_crate::handle`. A closure is code of the worker.
    for (id, handlers) in &s.handlers {
        if with_code.contains(id) {
            continue;
        }
        for &(file, handler) in handlers {
            unread.push(Unread {
                file: s.name(file).to_string(),
                line: handler.first_line(),
                id: Some(id.clone()),
                why: format!(
                    "its handler `{}` is no function that the scan finds in the worker",
                    shortened(&squeeze(&handler.text()))
                ),
            });
        }
    }
    // A Rust function that a field or a `static` holds, as `(ctx.save)(x)`: where
    // the scan does not follow it (see [`held::kept`]), the code that it runs is not
    // in the function. The handler of another function in the reach is not this
    // function's code.
    let handler_spans: HashSet<(usize, usize, usize)> = s
        .handlers
        .values()
        .flatten()
        .map(|&(file, node)| span_of(file, node))
        .collect();
    let mut places: HashMap<Span, Vec<N>> = HashMap::new();
    for (id, reached) in &s.function_reach {
        let own: HashSet<(usize, usize, usize)> = s.handlers[id]
            .iter()
            .map(|&(file, node)| span_of(file, node))
            .collect();
        let mut first = None;
        for &(file, node) in reached.iter().filter(|at| s.langs[at.0] == Lang::Rust) {
            let places = places.entry(span_of(file, node)).or_insert_with(|| {
                node.walk()
                    .filter(|&n| {
                        let unread = not_followed.contains(&span_of(file, n))
                            || matches!(s.kept(file, n), Some(None));
                        unread && !in_test_code(n)
                    })
                    .collect()
            });
            for place in places.iter() {
                let of_other = || {
                    let mut up = place.parent();
                    while let Some(p) = up.filter(|p| !p.same(node)) {
                        let span = span_of(file, p);
                        if handler_spans.contains(&span) && !own.contains(&span) {
                            return true;
                        }
                        up = p.parent();
                    }
                    false
                };
                let why = match not_followed.contains(&span_of(file, *place)) {
                    true => ("it uses", "of the library `worker_clients`, "),
                    false => ("it calls the function that", "holds, "),
                };
                let at = (s.name(file), place.first_line(), place.text(), why);
                if first.as_ref().is_none_or(|first| at < *first) && !of_other() {
                    first = Some(at);
                }
            }
        }
        if let Some((file, line, place, (before, after))) = first {
            let place = shortened(&squeeze(&place));
            let why = format!("{before} `{place}` {after}which the scan does not follow");
            unread.push(Unread {
                file: file.to_string(),
                line,
                id: Some(id.clone()),
                why,
            });
        }
    }
    // A function that a caller gives and that the code keeps in a list: the scan does not know
    // what runs it.
    let of_registrations = registrations.iter();
    let of_registrations = of_registrations.map(|(file, call, _)| span_of(*file, *call));
    let mut limits: Vec<Limit> = Vec::new();
    let lost = s.lost(&of_registrations.collect());
    let mut held: Vec<Vec<String>> = vec![vec![]; lost.all.len()];
    let (size, first) = (lost.size(), lost.all.first().map(|lost| lost.at.0));
    for (id, reached) in &s.function_reach {
        if let Some(first) = first {
            s.scopes[first].step(size + reached.len());
        }
        if s.over().is_some() {
            break;
        }
        for at in lost.of(reached) {
            held[at].push(id.clone());
        }
    }
    for (lost, functions) in lost.all.iter().zip(held) {
        if !functions.is_empty() {
            let (file, at) = lost.at;
            limits.push(Limit {
                file: s.name(file).to_string(),
                line: at.first_line(),
                why: format!(
                    "the code gets a function for the parameter `{}`, and the scan does not follow \
                     what runs it",
                    lost.name
                ),
                functions,
            });
        }
    }
    // A local dependency that the scan cannot read can run in each function:
    // none of them is read in full.
    if let Some(first) = refused.iter().min() {
        let more = match refused.len() - 1 {
            0 => String::new(),
            n => format!(" (and {n} more)"),
        };
        for id in s.handlers.keys() {
            unread.push(Unread {
                file: first.file.clone(),
                line: first.line,
                id: Some(id.clone()),
                why: format!(
                    "the worker has the local dependency {} that the scan does not read: {}{more}",
                    first.what, first.why
                ),
            });
        }
    }
    unread.extend(s.unread_of(left_out));
    unread.sort_by(|a, b| (&a.file, a.line, &a.id).cmp(&(&b.file, b.line, &b.id)));
    unread.dedup();
    // The SDK writes a log line for each call.
    let of_logs = s.log_code().filter(|_| !own_registration);
    let mut echoes = match &of_logs {
        Some(_) => s.echoes(by_id),
        None => BTreeMap::new(),
    };
    echoes.retain(|id, _| !unread.iter().any(|one| one.id.as_ref() == Some(id)));
    for (id, around) in &mut echoes {
        let of_sdk = [hooks.of.get(id), predicates.of.get(id)];
        let of_sdk: Vec<At> = of_sdk.into_iter().flatten().flatten().copied().collect();
        let code = s.reach(&of_sdk, &|file, node| s.is_handler(file, node));
        around.called.extend(code);
        around.called.extend(of_logs.iter().flatten());
    }

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let (mut once, mut others) = (Vec::new(), Vec::new());
    for file in 0..s.roots.len() {
        let lang = s.langs[file];
        let calls = match lang {
            Lang::JavaScript | Lang::Python => &mut once,
            Lang::Go | Lang::Rust => &mut others,
        };
        let engine_calls = lang.engine_calls(&s.scopes[file]).into_iter();
        let in_worker = engine_calls.filter(|(call, _)| !in_tests(lang, *call));
        calls.extend(in_worker.map(|(call, asked)| (file, call, asked)));
    }
    // `client.call(r)` can be a call of the client and of a wrapper `call`: one entry.
    let mut once = s.engine_calls(once);
    once.retain(|call| seen.insert(call.clone()));
    // All of a call: the scan finds the calls of one line in an order that can change.
    once.sort_by(|(at, a), (bt, b)| {
        (at, &a.target, &a.how, &a.text, &a.functions).cmp(&(
            bt,
            &b.target,
            &b.how,
            &b.text,
            &b.functions,
        ))
    });
    found.extend(once.into_iter().map(|(_, call)| call));
    found.extend(s.engine_calls(others).into_iter().map(|(_, call)| call));
    for (file, calls) in bound.iter().enumerate() {
        for (call, target) in calls {
            found.push(Call {
                file: s.name(file).to_string(),
                line: call.first_line(),
                target: Some(target.clone()),
                how: "binding".to_string(),
                text: text(callee(*call)),
                functions: s.owners(file, *call),
            });
        }
    }
    found.extend(left_out::calls(left_out));
    // In the order of the source. The sort is stable, as Python's.
    found.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));

    let mut defined = Defined::new();
    for (file, &root) in s.roots.iter().enumerate() {
        for (name, kind, fields, values) in s.langs[file].type_definitions(root)? {
            defined.insert(
                name,
                Definition {
                    kind,
                    fields,
                    values,
                },
            );
        }
    }
    let span = |node: Option<N>| node.map(|n| (n.start(), n.end()));

    let mut types = Vec::new();
    let mut laws: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut throws: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (file, &root) in s.roots.iter().enumerate() {
        let lang = s.langs[file];
        for (marked, effect_type) in lang.markers(root) {
            if in_tests(lang, marked) {
                continue;
            }
            let written = squeeze(&effect_type.text());
            if let Some(stated) = read_stated(&written, &defined) {
                // A law, and the errors, are on the statement that registers a function: around the call,
                // or on one of its arguments. It is not in the code of the handler.
                let outside = span(enclosing_function(marked, lang));
                let on: Vec<&Option<String>> = registrations
                    .iter()
                    .filter(|(s_file, call, _)| {
                        *s_file == file
                            && (within(*call, marked)
                                || (within(marked, *call)
                                    && span(enclosing_function(*call, lang)) == outside))
                    })
                    .map(|(_, _, id)| id)
                    .collect();
                let add = |into: &mut BTreeMap<String, Vec<String>>, id: &str, more| {
                    let entry = into.entry(id.to_string()).or_default();
                    let mut all: BTreeSet<String> = entry.drain(..).collect();
                    all.extend::<Vec<String>>(more);
                    *entry = all.into_iter().collect();
                };
                let of_one = on.len() == 1 && truthy(on[0]);
                let why = match stated {
                    stated if !of_one => {
                        let errors = stated.is_ok_and(|stated| stated.laws.is_empty());
                        let what = if errors {
                            "the errors go"
                        } else {
                            "a law goes"
                        };
                        format!("{what} on the statement that registers one function")
                    }
                    Err(why) => why,
                    Ok(stated) => {
                        let id = on[0].clone().unwrap_or_default();
                        if !stated.laws.is_empty() {
                            add(&mut laws, &id, stated.laws);
                        }
                        if let Some(codes) = stated.throws {
                            add(&mut throws, &id, codes);
                        }
                        continue;
                    }
                };
                {
                    types.push(Type {
                        file: s.name(file).to_string(),
                        line: effect_type.first_line(),
                        lines: statement(marked),
                        text: written,
                        effect: None,
                        why,
                        functions: s.owners(file, marked),
                    });
                }
                continue;
            }
            let (effect, why) = read_type(&written, &defined)?;
            types.push(Type {
                file: s.name(file).to_string(),
                line: effect_type.first_line(),
                lines: statement(marked),
                text: written,
                effect,
                why,
                functions: s.owners(file, marked),
            });
        }
    }

    let mut observers = Vec::new();
    let mut unread_sources = BTreeSet::new();
    for (file, &root) in s.roots.iter().enumerate() {
        let lang = s.langs[file];
        for node in root.walk() {
            if !node.is(lang.call_types()) {
                continue;
            }
            if !matches!(
                lang.callee_name(node).as_deref(),
                Some("observe" | "Observe")
            ) {
                continue;
            }
            let args = lang.call_args(node);
            if args.len() < 2 || in_tests(lang, node) {
                continue;
            }
            let first = lang.unwrap(Some(args[0])).ok_or_else(|| {
                anyhow!(
                    "{}:{}: an observe without a source",
                    s.name(file),
                    node.first_line()
                )
            })?;
            // A side is an id, or an object with the id: `{"function_id": "audit::run"}`.
            let from = lang.side_of_observer(first);
            let (source_node, route) = from.unwrap_or((first, None));
            let (source, _) = s.resolve(file, Some(source_node));
            let target = lang
                .unwrap(Some(args[1]))
                .and_then(|t| lang.side_of_observer(t));
            let target_node = target.map_or(args[1], |(id, _)| id);
            let of_side = from.or(target).is_some();
            let (target, _) = s.resolve(file, Some(target_node));
            let Some(target) = target.filter(|id| !id.is_empty()) else {
                continue;
            };
            // Another type of Rust can have the method: `metrics.observe("requests", "POST")`. Only the
            // client surely takes an id with no `::`.
            let is_observer = |source: &String| {
                lang != Lang::Rust
                    || of_side
                    || source.contains("::") && target.contains("::")
                    || s.is_of_client(file, node)
            };
            match source.filter(|id| !id.is_empty()) {
                Some(source) if is_observer(&source) => observers.push(Observer {
                    file: s.name(file).to_string(),
                    line: node.first_line(),
                    source,
                    target,
                    args: route.map(|r| squeeze(&r.text())).unwrap_or_default(),
                    functions: s.owners(file, node),
                }),
                _ => {
                    unread_sources.insert(target);
                }
            }
        }
    }

    // The lines of a function: its handler, and every local function the handler names.
    let part = |&(file, node): &At| {
        let name = s.name(file).to_string();
        (name, node.first_line(), node.last_line())
    };
    let functions = s.function_reach.iter().map(|(id, reached)| {
        let lines: BTreeSet<(String, usize, usize)> = reached.iter().map(part).collect();
        (id.clone(), lines.into_iter().collect())
    });
    let functions = functions.collect();
    // The call that registers a closure is not in `called`.
    let parts = s.function_reach.iter();
    let parts = parts.map(|(id, reached)| (id, called.get(id).unwrap_or(reached)));
    let parts = parts.map(|(id, reached)| (id.clone(), s.parts_of(reached)));
    let parts = parts.filter(|(_, parts)| !parts.is_empty()).collect();
    let called = called.iter().map(|(id, reached)| {
        let lines: BTreeSet<(String, usize, usize)> = reached.iter().map(part).collect();
        (id.clone(), lines.into_iter().collect())
    });
    let called = called.collect();
    let of_hooks = with_no_hook.iter().map(|(id, (reached, of_calls))| {
        let lines = |of: &[At]| of.iter().map(part).collect::<BTreeSet<_>>();
        let (own, of_calls) = (lines(reached), lines(of_calls));
        let all = lines(&s.function_reach[id]);
        let hooks = HookLines {
            of_calls: of_calls.difference(&own).cloned().collect(),
            of_observers: all.difference(&of_calls).cloned().collect(),
        };
        (id.clone(), hooks)
    });
    let of_hooks = of_hooks.collect();
    let mut fixed = HashMap::new();
    // A predicate runs before the handler, also when the call does not get to the handler.
    let of_handlers = (s.handlers.iter()).filter(|(id, _)| !predicates.of.contains_key(*id));
    let entries = of_handlers.filter_map(|(id, handlers)| {
        let entries = handlers.iter().map(|&at| s.entries_of(at, &mut fixed));
        let entries = entries.collect::<Option<Vec<_>>>()?.concat();
        let lines: BTreeSet<(String, usize, usize)> = entries.iter().map(part).collect();
        Some((id.clone(), lines.into_iter().collect()))
    });
    let entries = entries.collect();
    let tasks = s.tasks(&|file, node| s.is_handler(file, node));
    let bodies = s.roots.iter().enumerate().map(|(file, &root)| {
        let its = bodies::bodies(root, s.langs[file]);
        (s.name(file).to_string(), its)
    });
    let bodies = bodies.filter(|(_, its)| !its.is_empty()).collect();

    let values = s.values();
    let flows = s.flows();
    let (risks, implicit) = s.risks(&echoes);
    let outside = s.outside(&risks);
    let lines = |code: &[At]| {
        let lines: BTreeSet<(String, usize, usize)> = code.iter().map(part).collect();
        lines.into_iter().collect()
    };
    let echoes = echoes.into_iter().map(|(id, around)| {
        let (registered, called) = (lines(&around.registered), lines(&around.called));
        (id, Echo { registered, called })
    });
    let echoes = echoes.collect();

    let mut doubts = hooks.doubts;
    doubts.extend(predicates.doubt);
    doubts.extend(s.cut_makers());

    if let Some(over) = s.over() {
        return Ok(Err(over));
    }
    Ok(Ok(Scan {
        calls: found,
        types,
        functions,
        entries,
        called,
        echoes,
        parts,
        hooks: of_hooks,
        bodies,
        observers,
        unread_sources,
        private,
        laws,
        throws,
        inferred: inferred_ids,
        doubts,
        limits,
        tasks,
        risks,
        outside,
        values,
        flows,
        implicit,
        schemas: Modules::new(files).schemas(&sites),
        unread,
        left_out: left_out::names(left_out),
    }))
}
