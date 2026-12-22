// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A JavaScript or Python file that needs too much work (see [`crate::MOST_STEPS`]). The
//! scan leaves out its code, and keeps what one walk says of it: the names that it gives to
//! other files, and the values that it writes. A function that uses one of them reaches code
//! that nobody read: it has a call that is not known. The other functions stay as they are.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;

use super::{At, Scanner, Span, own_registration, span_of};
use crate::lang::{Bound, Given, Held, Id, Key, Lang, Loads, Members, Scopes, Site};
use crate::source::Source;
use crate::tree::{N, text, unquote};
use crate::{Call, HELPER_STEPS, Unread};

/// What the scan keeps of a file that it leaves out.
pub(super) struct LeftOut {
    pub(super) file: usize,
    /// The members that the file gives a value.
    given: Rc<Given>,
    /// The names that `export *` and `from x import *` take from the file. None: not known.
    names: Option<BTreeSet<String>>,
    /// JavaScript: the names that it gives to all the files: `globalThis.save = f`.
    globals: BTreeSet<String>,
    /// The names of the packages of the worker that it is in.
    packages: Vec<String>,
    loads: Loads,
    /// The line and the id of each registration.
    registrations: Vec<(usize, Option<String>)>,
    pub(super) constants: Vec<(String, String)>,
    pub(super) held: Held,
    pub(super) own_registration: bool,
    pub(super) written: Members,
}

impl LeftOut {
    /// Takes the code out of the file `file`.
    pub(super) fn of(file: usize, folder: &Path, source: &mut Source) -> Result<Self> {
        let lang = source.lang();
        let root = N::new(source.root(), &source.code);
        let scopes = Scopes::new(root);
        let registration = |site: Site| {
            let id = match site.id {
                Id::Written(id) => unquote(Some(id)),
                _ => None,
            };
            (site.call.first_line(), id)
        };
        let registrations = lang.registrations(root).into_iter().map(registration);
        let mut held = Held::default();
        lang.values(root, file, &HashSet::new(), &mut held.values);
        if lang == Lang::Python {
            held.dynamic = crate::lang::python_imports(root, &mut held.imported);
        }
        let out = Self {
            file,
            given: Rc::new(lang.given(&scopes)),
            names: lang.top_names(&scopes),
            globals: lang.globals(root),
            packages: packages(folder, &source.path),
            loads: lang.loads(root),
            registrations: registrations.collect(),
            constants: lang.constants(root),
            held,
            own_registration: own_registration(lang, root),
            written: Lang::written(&[(lang, &scopes)]),
        };
        source.empty()?;
        Ok(out)
    }

    pub(super) fn name(&self, files: &[Source]) -> String {
        files[self.file].name.clone()
    }
}

/// The files to leave out after `runs` scans that did too much: the ones with the most work,
/// until the other ones have a half of `most_steps`, then a quarter, and so on. So a worker
/// with many large files needs few scans.
pub(super) fn too_large(
    steps: &[usize],
    left_out: &[LeftOut],
    most_steps: usize,
    runs: u32,
) -> Vec<usize> {
    let known = |file: &usize| left_out.iter().any(|out| out.file == *file);
    let mut files: Vec<usize> = (0..steps.len()).filter(|file| !known(file)).collect();
    files.retain(|file| steps[*file] > 0);
    files.sort_by_key(|file| (std::cmp::Reverse(steps[*file]), *file));
    let mut rest: usize = files.iter().map(|file| steps[*file]).sum();
    let most = most_steps.checked_shr(runs).unwrap_or(0);
    let mut out = Vec::new();
    for file in files {
        if !out.is_empty() && rest <= most {
            break;
        }
        rest -= steps[file];
        out.push(file);
    }
    out
}

/// The names in the `package.json` of each folder of `folder` around the file `path`.
fn packages(folder: &Path, path: &Path) -> Vec<String> {
    let folders = path.ancestors().skip(1);
    let folders = folders.take_while(|dir| dir.starts_with(folder));
    let name = |dir: &Path| {
        let manifest = fs::read(dir.join("package.json")).ok()?;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest).ok()?;
        Some(manifest.get("name")?.as_str()?.to_string())
    };
    folders.filter_map(name).collect()
}

/// The text of each file beside the code, or in a folder around it, that can say which file a
/// name is in an import: `paths` of `tsconfig.json`, `imports` of `package.json`, the `alias`
/// of a build tool.
fn aliases(files: &[Source]) -> Vec<String> {
    let js = files.iter().filter(|file| file.lang() == Lang::JavaScript);
    let folders = js.flat_map(|file| {
        let depth = file.name.split('/').count();
        file.path.ancestors().skip(1).take(depth)
    });
    let folders: BTreeSet<&Path> = folders.collect();
    let entries = folders.into_iter().flat_map(fs::read_dir).flatten();
    let mut todo: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    let mut read = BTreeSet::new();
    let mut out = Vec::new();
    while let Some(path) = todo.pop() {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let settings = name.starts_with("tsconfig") || name.starts_with("jsconfig");
        let key = match &*name {
            "package.json" | "deno.json" | "deno.jsonc" | "import_map.json" => "\"imports\"",
            _ if settings => "\"paths\"",
            _ if name.contains(".config.") => "alias",
            _ => continue,
        };
        if !path.is_file() || !read.insert(path.clone()) {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        // `"extends": "../tsconfig.base.json"`
        if settings && text.contains("\"extends\"") {
            let folder = path.parent().unwrap_or(&path);
            let others = text.split('"').filter(|part| part.starts_with('.'));
            todo.extend(others.map(|other| folder.join(other)));
        }
        if text.contains(key) {
            out.push(text);
        }
    }
    out
}

/// An import: the files that it can name.
struct Import<'a> {
    files: Vec<usize>,
    /// It can be each file: `await import(path)`.
    any: bool,
    /// The name in the file that it names, or `*` for all of it.
    original: String,
    to: Imported<'a>,
}

enum Imported<'a> {
    /// The name `local` of the scope of the node.
    Name(N<'a>, String),
    /// The call itself: `(await import('./x.js')).save`.
    Call(N<'a>),
}

/// The values that the code of a worker takes from a file that the scan leaves out.
struct Taken<'s, 'a> {
    scan: &'s Scanner<'a>,
    from: &'s LeftOut,
    /// The names that hold one, by the file and the scope.
    names: HashSet<(usize, usize, String)>,
    members: HashSet<(Lang, String)>,
    /// The names of the exports that are one, by the file. `*`: all the exports.
    exports: HashSet<(usize, String)>,
    /// The code that uses one.
    uses: HashSet<Span>,
    /// The uses of each member in the worker, and of each type in a file.
    of_members: &'s HashMap<(Lang, String), Vec<At<'a>>>,
    of_types: &'s HashMap<(usize, String), Vec<N<'a>>>,
    todo: Vec<At<'a>>,
    /// The nodes that [`Taken::follow`] went through.
    seen: HashSet<(usize, usize)>,
}

impl<'a> Taken<'_, 'a> {
    fn scopes(&self, file: usize) -> &Scopes<'a> {
        &self.scan.scopes[file]
    }

    fn used(&mut self, file: usize, node: N<'a>) {
        if self.uses.insert(span_of(file, node)) {
            self.todo.push((file, node));
        }
    }

    /// The name `name` at `node` holds a value of the file.
    fn name(&mut self, file: usize, node: N<'a>, name: &str) -> bool {
        let lang = self.scan.langs[file];
        let scope = lang.scope_of(self.scopes(file), node, name).node.id();
        if !self.names.insert((file, scope, name.to_string())) {
            return false;
        }
        for used in lang.uses_of(self.scopes(file), name) {
            if lang.scope_of(self.scopes(file), used, name).node.id() == scope {
                self.used(file, used);
            }
        }
        true
    }

    fn member(&mut self, lang: Lang, name: String) {
        let key = (lang, name);
        if self.members.contains(&key) {
            return;
        }
        // `globalThis.store = lib`
        self.global(lang, &key.1);
        for &(file, node) in self.of_members.get(&key).into_iter().flatten() {
            self.used(file, node);
        }
        self.members.insert(key);
    }

    /// The uses of `name` in the files that do not declare it.
    fn global(&mut self, lang: Lang, name: &str) {
        for file in 0..self.scan.files.len() {
            let scopes = self.scopes(file);
            if self.scan.langs[file] != lang
                || lang.uses_of(scopes, name).is_empty()
                || lang.imported(scopes, name).is_some()
                || !matches!(lang.at_top(scopes, name), Bound::Outside)
            {
                continue;
            }
            self.name(file, scopes.root, name);
        }
    }

    /// `target` gets a value: a name, a pattern, a member. `key`: the value is an object that
    /// has the value of the file there.
    fn gets(&mut self, file: usize, target: N<'a>, key: Option<&str>) {
        let lang = self.scan.langs[file];
        let names = lang.names_of(target, key);
        for name in &names {
            self.name(file, target, name);
        }
        if !names.is_empty() {
            return;
        }
        let written = text(Some(target));
        if lang == Lang::JavaScript && written == "module.exports" {
            let key = key.unwrap_or("*").to_string();
            self.exports.insert((file, key));
            return;
        }
        // `pending[id] = f`: each value of the object.
        let mut target = target;
        while let Some(object) = target.field("object").or(target.field("value")) {
            if let Some(name) = lang.member(target) {
                if ["exports", "module.exports"].contains(&object.text().as_str()) {
                    self.exports.insert((file, name.clone()));
                }
                self.elements(file, object);
                return self.member(lang, name);
            }
            target = object;
        }
        // `this[name] = lib.save`
        if target.kind() == "this" {
            let nodes = self.scopes(file).root.walk();
            for this in nodes.filter(|node| node.kind() == "this") {
                self.used(file, this);
            }
        }
        if target.kind() == "identifier" {
            self.name(file, target, &target.text());
        }
    }

    /// The code that takes any element of `object` gets one: `handlers[name]`,
    /// `getattr(handlers, name)`, `for (const f of Object.values(handlers))`.
    fn elements(&mut self, file: usize, object: N<'a>) {
        let lang = self.scan.langs[file];
        let uses: Vec<At> = if object.kind() == "identifier" {
            let (scopes, name) = (self.scopes(file), object.text());
            let scope = lang.scope_of(scopes, object, &name);
            let uses = lang.uses_of(scopes, &name).into_iter();
            uses.filter(|used| lang.scope_of(scopes, *used, &name).same(scope))
                .map(|used| (file, used))
                .collect()
        } else {
            let name = lang.member(object).map(|name| (lang, name));
            name.and_then(|name| self.of_members.get(&name))
                .cloned()
                .unwrap_or_default()
        };
        for (file, used) in uses {
            let around = self.scopes(file).around(used);
            let takes = around.first().is_some_and(|parent| match parent.kind() {
                "subscript_expression" | "subscript" => lang.member(*parent).is_none(),
                "arguments" | "argument_list" => {
                    let name = around.get(1).map(|call| lang.last_name(*call));
                    const TAKE: [&str; 5] = ["getattr", "values", "entries", "list", "vars"];
                    name.is_some_and(|name| TAKE.contains(&name.as_str()))
                }
                "spread_element" | "for_in_statement" | "for_statement" | "for_in_clause" => true,
                _ => ["values", "items"].contains(&&*lang.member(*parent).unwrap_or_default()),
            });
            if takes {
                self.used(file, used);
            }
        }
    }

    /// The function `function` gives a value of the file: `return lib.open()`.
    fn gives(&mut self, file: usize, function: N<'a>) {
        let lang = self.scan.langs[file];
        let name = text(function.field("name"));
        if lang.is_method(function) {
            self.member(lang, name);
        } else if function.kind().ends_with("_declaration")
            || function.kind().ends_with("_definition")
        {
            let parent = function.parent().filter(|p| p.kind() == "export_statement");
            let parts = parent.map(N::children).unwrap_or_default();
            if parts.iter().any(|part| part.kind() == "default") {
                self.exports.insert((file, "default".to_string()));
            }
            self.name(file, function, &name);
        } else {
            self.todo.push((file, function));
        }
    }

    /// The parameters of `function` get a value of the file: the one at `at`, or all.
    fn passes(&mut self, file: usize, function: N<'a>, at: Option<&Argument>, key: Option<&str>) {
        let lang = self.scan.langs[file];
        for (index, name, target) in lang.parameters(function) {
            let gets = match at {
                None => true,
                Some(Argument::At(at)) => index.is_none_or(|index| index == *at),
                Some(Argument::Named(given)) => *given == name,
            };
            if gets {
                let field = lang.is_field(target);
                for name in lang.names_of(target, key) {
                    let body = function.field("body").unwrap_or(function);
                    // `x => x.save()`
                    let inner = body.child_around(body).unwrap_or(body);
                    self.name(file, inner, &name);
                    if field {
                        self.member(lang, name);
                    }
                }
            }
        }
    }

    /// `call` gets a value of the file as `argument`, or is a call of one with none.
    /// Whether its result can be one too.
    fn called(
        &mut self,
        file: usize,
        call: N<'a>,
        argument: Option<N<'a>>,
        key: Option<&str>,
    ) -> bool {
        let lang = self.scan.langs[file];
        let args = lang.call_args(call);
        // `lib.on('open', (store) => ..)`, `lib.on('open', save)`
        for &arg in args
            .iter()
            .filter(|arg| argument.is_none_or(|a| !a.same(**arg)))
        {
            if arg.is(lang.function_types()) {
                self.passes(file, arg, None, None);
            } else if arg.kind() == "identifier" && argument.is_none() {
                for (to, function) in self.scan.functions(file, &arg.text()) {
                    self.passes(to, function, None, None);
                }
            }
        }
        let Some(argument) = argument else {
            return true;
        };
        let name = lang.last_name(call);
        const ENGINE: [&str; 7] = [
            "call",
            "trigger",
            "call_async",
            "trigger_async",
            "registerFunction",
            "register_function",
            "register_function_async",
        ];
        if ENGINE.contains(&name.as_str()) {
            return false;
        }
        let spread = |arg: &N| arg.kind().contains("splat") || arg.kind() == "spread_element";
        let at = match args.iter().position(|arg| arg.same(argument)) {
            Some(at) if args[..=at].iter().any(spread) => None,
            Some(at) => Some(Argument::At(at)),
            None => argument
                .field("name")
                .map(|name| Argument::Named(name.text())),
        };
        let functions = self.scan.functions(file, &name);
        for &(to, function) in &functions {
            self.passes(to, function, at.as_ref(), key);
        }
        // `all.push(lib.save)`, `Object.assign(store, lib)`
        const HOLDS: [&str; 14] = [
            "push",
            "unshift",
            "splice",
            "set",
            "add",
            "append",
            "insert",
            "extend",
            "update",
            "setdefault",
            "register",
            "provide",
            "use",
            "emit",
        ];
        let object = called_object(call).filter(|_| HOLDS.contains(&name.as_str()));
        let first = args.first().copied();
        let first = first.filter(|_| ["assign", "setattr", "defineProperty"].contains(&&*name));
        for target in object.into_iter().chain(first) {
            self.gets(file, target, None);
        }
        functions.is_empty()
    }

    /// Where the value of `node` goes: the names, the members and the functions that get it.
    fn follow(&mut self, file: usize, node: N<'a>) {
        let around = self.scopes(file).around(node);
        let mut child = node;
        let mut key: Option<String> = None;
        let mut around = around.into_iter().peekable();
        while let Some(parent) = around.next() {
            let id = (file, child.node.id());
            if key.is_none() && !child.same(node) && !self.seen.insert(id) {
                return;
            }
            let field = |name: &str| parent.field(name);
            let is = |name: &str| field(name).is_some_and(|part| part.same(child));
            match parent.kind() {
                "variable_declarator"
                | "assignment_expression"
                | "augmented_assignment_expression"
                | "assignment"
                | "augmented_assignment"
                | "named_expression"
                | "for_in_statement"
                | "for_statement"
                | "for_in_clause"
                | "assignment_pattern"
                | "object_assignment_pattern"
                | "default_parameter"
                | "typed_default_parameter"
                | "required_parameter"
                | "optional_parameter" => {
                    if !is("right") && !is("value") {
                        return;
                    }
                    let left = field("left").or(field("name")).or(field("pattern"));
                    if let Some(left) = left {
                        self.gets(file, left, key.as_deref());
                    }
                    // `a = b = lib`
                    let more = ["assignment_expression", "assignment", "named_expression"];
                    if !parent.is(&more) {
                        return;
                    }
                }
                "field_definition" | "public_field_definition" => {
                    let name = field("property").or(field("name"));
                    let lang = self.scan.langs[file];
                    if let Some(name) = name.filter(|_| is("value")) {
                        self.member(lang, name.text());
                    }
                    return;
                }
                "pair" => {
                    let name = field("key").filter(|_| is("value"));
                    key = name.and_then(|name| self.scan.langs[file].key_name(name));
                }
                "as_pattern" => {
                    let alias = field("alias").and_then(|alias| alias.named().first().copied());
                    if let Some(alias) = alias {
                        self.gets(file, alias, None);
                    }
                    return;
                }
                // `store: Store`
                "type_annotation" | "type" => {
                    let Some(of) = around.next() else {
                        return;
                    };
                    let lang = self.scan.langs[file];
                    let name = of
                        .field("name")
                        .or(of.field("property"))
                        .or(of.field("left"));
                    if of.kind().ends_with("field_definition") {
                        name.into_iter()
                            .for_each(|name| self.member(lang, name.text()));
                        return;
                    }
                    self.gets(file, name.unwrap_or(of), None);
                    if lang.is_field(of) {
                        let names = lang.names_of(of, None).into_iter();
                        names.for_each(|name| self.member(lang, name));
                    }
                    return;
                }
                "return_statement" | "yield_expression" | "yield" => {
                    let function = self.scan.function_around(file, parent);
                    if let Some(function) = function {
                        self.gives(file, function);
                    }
                    return;
                }
                // A class that has the file as its base.
                "class_heritage" | "class_definition" => {
                    let class = match parent.kind() {
                        "class_definition" => Some(parent),
                        _ => around.next(),
                    };
                    if let Some(class) = class {
                        self.gives(file, class);
                    }
                    return;
                }
                "decorated_definition" => {
                    if let Some(definition) = field("definition") {
                        self.uses.insert(span_of(file, definition));
                        self.gives(file, definition);
                    }
                    return;
                }
                "export_statement" => {
                    self.exports.insert((file, "default".to_string()));
                    return;
                }
                "arguments" | "argument_list" => {
                    let Some(call) = around.peek().copied() else {
                        return;
                    };
                    let is_call = call.is(&["call_expression", "new_expression", "call"]);
                    if is_call && !self.called(file, call, Some(child), key.as_deref()) {
                        return;
                    }
                    key = None;
                    if is_call {
                        around.next();
                        child = call;
                        continue;
                    }
                }
                "call_expression" | "new_expression" | "call" => {
                    self.called(file, parent, None, None);
                    key = None;
                }
                "object" | "dictionary" | "parenthesized_expression" | "keyword_argument" => {
                    if child.kind() == "shorthand_property_identifier" {
                        key = Some(child.text());
                    }
                }
                // `@lib.logged save(r) { .. }`
                "class_body" if child.kind() == "decorator" => {
                    let mut method = child.next_sibling();
                    while method.is_some_and(|m| m.is(&["decorator", "comment"])) {
                        method = method.and_then(N::next_sibling);
                    }
                    if let Some(method) = method {
                        self.uses.insert(span_of(file, method));
                        self.gives(file, method);
                    }
                    return;
                }
                "class_declaration" | "class" if child.kind() == "decorator" => {
                    self.gives(file, parent);
                    return;
                }
                kind => {
                    let ends = ["statement", "block", "_body", "_declaration", "program"];
                    if kind == "module" || ends.iter().any(|end| kind.ends_with(end)) {
                        return;
                    }
                    key = None;
                }
            }
            child = parent;
        }
    }

    /// The export `name` of `file` is a value of the file that the scan leaves out.
    /// `all`: the name comes from an `export *`, or from a `from x import *`.
    fn exported(&self, file: usize, name: &str, all: bool, steps: usize) -> bool {
        if file == self.from.file {
            let names = self.from.names.as_ref().filter(|_| all && name != "*");
            return names.is_none_or(|names| names.contains(name));
        }
        let Some(steps) = steps.checked_sub(1) else {
            return true;
        };
        let (lang, scopes) = (self.scan.langs[file], self.scopes(file));
        let root = scopes.root.node.id();
        let has = |name: &str| self.names.contains(&(file, root, name.to_string()));
        let export = |name: &str| self.exports.contains(&(file, name.to_string()));
        if name == "*" {
            let of_file = |of: &usize| *of == file;
            let mut names = self.names.iter().filter(|name| name.1 == root);
            let mut exports = self.exports.iter();
            if names.any(|name| of_file(&name.0)) || exports.any(|name| of_file(&name.0)) {
                return true;
            }
        }
        if has(name) || export(name) || export("*") {
            return true;
        }
        let mut from = match name {
            "*" => lang.all_exports(scopes),
            name => lang.exports(scopes, name),
        };
        if lang == Lang::Python {
            let all = lang.imported(scopes, "*").unwrap_or_default().iter();
            from.extend(all.map(|(module, _)| (Some(module.clone()), "*".to_string())));
        }
        from.into_iter().any(|(module, original)| {
            let all = original == "*";
            let original = if all { name } else { &original };
            match module {
                None => has(original),
                Some(module) => {
                    let mut files = self.scan.files_of(file, &module).into_iter();
                    files.any(|to| to != file && self.exported(to, original, all, steps))
                }
            }
        })
    }

    fn import(&mut self, file: usize, import: &Import<'a>) -> bool {
        let original = &import.original;
        let given = |name: &str, all: bool| {
            let mut files = import.files.iter();
            files.any(|to| self.exported(*to, name, all, HELPER_STEPS))
        };
        if !import.any && !given(original, false) {
            return false;
        }
        match &import.to {
            // `from store import *`
            Imported::Name(_, local) if local == "*" => {
                let (lang, scopes) = (self.scan.langs[file], self.scopes(file));
                let mut names = lang.free_names(scopes);
                names.retain(|name| given(name, true));
                let root = scopes.root;
                let mut new = false;
                for name in names {
                    new |= self.name(file, root, &name);
                }
                new
            }
            // `ids.SAVE` of `import * as ids from './ids'`: only that name.
            Imported::Name(node, local) if original == "*" && !import.any => {
                let lang = self.scan.langs[file];
                let scope = lang.scope_of(self.scopes(file), *node, local);
                let mut uses = lang.uses_of(self.scopes(file), local);
                uses.retain(|used| {
                    let scopes = self.scopes(file);
                    let around = scopes.around(*used);
                    let object = |p: &&N| p.field("object").is_some_and(|o| o.same(*used));
                    let member = around.first().filter(object).and_then(|p| lang.member(*p));
                    lang.scope_of(scopes, *used, local).same(scope)
                        && !self.uses.contains(&span_of(file, *used))
                        && member.is_none_or(|name| given(&name, false))
                });
                uses.iter().for_each(|used| self.used(file, *used));
                !uses.is_empty()
            }
            Imported::Name(node, local) => {
                let new = self.name(file, *node, local);
                // `store: Store`, with a class `Store` of the file
                let class = |name| self.from.given.classes.contains(name);
                if new && (class(local) || class(original)) {
                    let types = self.of_types.get(&(file, local.clone()));
                    let types = types.into_iter().flatten().map(|node| (file, *node));
                    self.todo.extend(types);
                }
                new
            }
            Imported::Call(call) => {
                let new = !self.uses.contains(&span_of(file, *call));
                self.used(file, *call);
                new
            }
        }
    }
}

enum Argument {
    At(usize),
    Named(String),
}

/// `all` of `all.push(x)`.
fn called_object(call: N) -> Option<N> {
    call.field("function")?.field("object")
}

impl<'a> Scanner<'a> {
    /// The work on each file, when the scan did too much.
    pub(super) fn over(&self) -> Option<Vec<usize>> {
        let over = self.scopes.iter().any(Scopes::over);
        over.then(|| self.scopes.iter().map(Scopes::steps).collect())
    }

    /// The files that the scan leaves out and that `node` uses: it takes a value of one, or
    /// a member that one gives to an object that the scan does not know.
    pub(super) fn left_out_at(&self, file: usize, node: N<'a>) -> BTreeSet<usize> {
        let known = self.from_left_out.get(&span_of(file, node));
        let mut out = known.cloned().unwrap_or_default();
        for (of, lang, given) in &self.given {
            if *lang == self.langs[file] && lang.takes(&self.scopes[file], node, given) {
                out.insert(*of);
            }
        }
        out
    }

    /// The functions and the constructors that a call of `name` in `file` can be.
    fn functions(&self, file: usize, name: &str) -> Vec<At<'a>> {
        let lang = self.langs[file];
        let mut out = Vec::new();
        for key in [
            Key::Name(name.to_string()),
            Key::Member(lang, name.to_string()),
        ] {
            let found = self.definitions.get(&key).into_iter().flatten();
            out.extend(found.filter(|(to, _)| self.langs[*to] == lang));
        }
        for (to, scopes) in self.scopes.iter().enumerate() {
            if self.langs[to] == lang {
                let made = lang.constructors(scopes, name).into_iter();
                out.extend(made.map(|function| (to, function)));
            }
        }
        out
    }

    /// The files of `left_out` that the worker can load. Its functions that use one reach it
    /// (see [`Scanner::from_left_out`]). A page in `public/` that no code of the worker loads
    /// is not one of them.
    pub(super) fn leave_out(&mut self, left_out: &[LeftOut], registers: &[bool]) -> Vec<usize> {
        if left_out.is_empty() {
            return vec![];
        }
        let aliases = aliases(self.files);
        let of_file = |file: usize| left_out.iter().find(|out| out.file == file);
        let loads: Vec<Loads> = (self.roots.iter().enumerate())
            .map(|(file, &root)| match of_file(file) {
                Some(out) => out.loads.clone(),
                None => self.langs[file].loads(root),
            })
            .collect();
        let edges: Vec<Vec<usize>> = (loads.iter().enumerate())
            .map(|(file, loads)| {
                let modules = loads.modules.iter();
                modules
                    .flat_map(|m| self.files_with(file, m, left_out, &aliases))
                    .collect()
            })
            .collect();
        // The files of the process: the ones that register a function, the ones that load
        // them, and all that these load.
        let mut process: BTreeSet<usize> =
            (0..edges.len()).filter(|file| registers[*file]).collect();
        if process.is_empty() {
            process.extend(0..edges.len());
        }
        let loaders = |of: &BTreeSet<usize>| -> Vec<usize> {
            let loads = |file: &usize| edges[*file].iter().any(|to| of.contains(to));
            (0..edges.len())
                .filter(|f| !of.contains(f) && loads(f))
                .collect()
        };
        let mut more = loaders(&process);
        while !more.is_empty() {
            process.extend(more);
            more = loaders(&process);
        }
        let mut todo: Vec<usize> = process.iter().copied().collect();
        while let Some(file) = todo.pop() {
            todo.extend(edges[file].iter().filter(|to| process.insert(**to)));
        }
        let any = process.iter().any(|file| loads[*file].any);
        let loaded = left_out
            .iter()
            .filter(|out| any || process.contains(&out.file));
        let loaded: Vec<&LeftOut> = loaded.collect();
        if loaded.is_empty() {
            return vec![];
        }

        let imports = self.imports_of_files(left_out, &aliases);
        let mut of_members: HashMap<(Lang, String), Vec<At>> = HashMap::new();
        let mut of_types: HashMap<(usize, String), Vec<N>> = HashMap::new();
        let mut fields = Vec::new();
        let handlers = self.handlers.values().flatten();
        let handlers: HashSet<String> = handlers
            .filter(|(_, node)| node.kind() == "identifier")
            .map(|(_, node)| node.text())
            .collect();
        for (file, &root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            if matches!(lang, Lang::JavaScript | Lang::Python) {
                for node in root.walk() {
                    if let Some((key, name)) = lang.taken_field(node) {
                        fields.push((file, node, key, name));
                    }
                    if let Some(name) = lang.type_name(node) {
                        of_types.entry((file, name)).or_default().push(node);
                    }
                    if let Some(name) = lang.member(node) {
                        of_members
                            .entry((lang, name))
                            .or_default()
                            .push((file, node));
                    }
                }
            }
        }
        let mut found = Vec::new();
        for out in &loaded {
            let mut taken = Taken {
                scan: self,
                from: out,
                names: HashSet::new(),
                members: HashSet::new(),
                exports: HashSet::new(),
                uses: HashSet::new(),
                of_members: &of_members,
                of_types: &of_types,
                todo: Vec::new(),
                seen: HashSet::new(),
            };
            for name in &out.globals {
                taken.global(self.langs[out.file], name);
            }
            // `({ save }) => save(r)`, for an object that the scan does not know.
            for (file, node, key, name) in &fields {
                let (lang, scopes) = (self.langs[*file], &self.scopes[*file]);
                if lang != self.langs[out.file]
                    || !out.given.functions.contains(key)
                    || lang.imported(scopes, name).is_some()
                {
                    continue;
                }
                let scope = lang.scope_of(scopes, *node, name);
                for used in lang.uses_of(scopes, name) {
                    if lang.is_called(scopes, used) && lang.scope_of(scopes, used, name).same(scope)
                    {
                        taken.used(*file, used);
                    }
                }
            }
            // The file can call the functions of the files that it loads.
            for &to in edges[out.file].iter().filter(|to| **to != out.file) {
                let lang = self.langs[to];
                let functions = self.roots[to]
                    .walk()
                    .filter(|n| n.is(lang.function_types()));
                for function in functions {
                    let name = lang.function_name(function).unwrap_or_default();
                    if self.is_handler(to, function) || handlers.contains(&name) {
                        continue;
                    }
                    let keys = lang.definition_keys(function, to, self.exported[to], &self.held);
                    if !keys.is_empty() && keys.iter().all(|key| self.callers(key).is_empty()) {
                        taken.passes(to, function, None, None);
                    }
                }
            }
            loop {
                let mut more = false;
                for (file, import) in &imports {
                    more |= taken.import(*file, import);
                }
                while let Some((file, node)) = taken.todo.pop() {
                    if taken.scopes(file).over() {
                        return vec![];
                    }
                    taken.follow(file, node);
                }
                if !more {
                    break;
                }
            }
            found.push((out.file, taken.uses));
        }
        for (file, uses) in found {
            for span in uses {
                self.from_left_out.entry(span).or_default().insert(file);
            }
        }
        for out in &loaded {
            let (lang, code) = (self.langs[out.file], (out.file, self.roots[out.file]));
            self.definitions.insert(Key::File(out.file), vec![code]);
            self.given.push((out.file, lang, out.given.clone()));
        }
        loaded.iter().map(|out| out.file).collect()
    }

    /// The files that `module` can be in an import of `file`: also a file of `left_out` that
    /// is in the package `module` of the worker.
    fn files_with(
        &self,
        file: usize,
        module: &str,
        left_out: &[LeftOut],
        aliases: &[String],
    ) -> Vec<usize> {
        let of_package = |out: &&LeftOut| {
            let named = |name: &String| {
                let rest = module.strip_prefix(name.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            self.langs[file] == self.langs[out.file] && out.packages.iter().any(named)
        };
        let mut files = self.files_of(file, module);
        files.extend(left_out.iter().filter(of_package).map(|out| out.file));
        // `import { save } from 'store'`, and a setting that gives the path of `store`.
        let first = module.split('/').next().unwrap_or(module);
        let relative = module.starts_with('.') || first.is_empty();
        if files.is_empty() && !relative && aliases.iter().any(|text| text.contains(first)) {
            let same = |out: &&LeftOut| self.langs[file] == self.langs[out.file];
            files.extend(left_out.iter().filter(same).map(|out| out.file));
        }
        files
    }

    /// The imports of the JavaScript and Python files.
    fn imports_of_files(
        &self,
        left_out: &[LeftOut],
        aliases: &[String],
    ) -> Vec<(usize, Import<'a>)> {
        let mut out = Vec::new();
        for (file, &root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            if !matches!(lang, Lang::JavaScript | Lang::Python) {
                continue;
            }
            let mut named = HashSet::new();
            for node in root.walk() {
                for (local, module, original) in lang.imports_in(node) {
                    let import = Import {
                        files: self.files_with(file, &module, left_out, aliases),
                        any: false,
                        original,
                        to: Imported::Name(node, local),
                    };
                    out.push((file, import));
                }
                // `const { save } = require('./store')`: its names are here.
                named.extend(lang.required(node).map(|call| call.node.id()));
                if node.is(&["call_expression", "new_expression", "call"]) {
                    let loads = lang.loads_of(node);
                    let modules = loads.modules.iter();
                    let files = modules.flat_map(|m| self.files_with(file, m, left_out, aliases));
                    let files: Vec<usize> = files.collect();
                    if loads.any || !files.is_empty() && !named.contains(&node.node.id()) {
                        let import = Import {
                            files,
                            any: loads.any,
                            original: "*".to_string(),
                            to: Imported::Call(node),
                        };
                        out.push((file, import));
                    }
                }
            }
        }
        out
    }

    /// The call that is not known, of the start and of each function that reaches a file of
    /// `loaded`. A file that registers a function runs too.
    pub(super) fn calls_of_left_out(&self, left_out: &[LeftOut], loaded: &[usize]) -> Vec<Call> {
        let runs = |out: &&LeftOut| !out.registrations.is_empty() || loaded.contains(&out.file);
        let calls = left_out.iter().filter(runs).map(|out| Call {
            file: self.name(out.file).to_string(),
            line: 1,
            target: None,
            how: "not known".to_string(),
            text: String::new(),
            functions: self.owners(out.file, self.roots[out.file]),
        });
        calls.collect()
    }
}

/// The registrations of the files of `left_out`: the scan did not read their code.
pub(super) fn unread(left_out: &[LeftOut], files: &[Source]) -> Vec<Unread> {
    let of = |out: &LeftOut| {
        let file = files[out.file].name.clone();
        let registrations = out.registrations.iter();
        let unread = registrations.map(move |(line, id)| Unread {
            file: file.clone(),
            line: *line,
            id: id.clone().filter(|id| !id.is_empty()),
            why: "the scan leaves out its file, which needs too much work".to_string(),
        });
        unread.collect::<Vec<_>>()
    };
    left_out.iter().flat_map(of).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;

    use super::super::scan;
    use crate::{Scan, source_files};

    /// The start of a file with more work than the limit of these tests.
    const JS: &str = "export const save = (r) => iii.call({ function_id: 'db::save' })\n\
                      export const make = () => save\n\
                      export class Store { write(r) { return save(r) } }\n\
                      const alias = save\nexport const store = { put: alias }\n";
    const PY: &str = "def save(r):\n    return iii.call({'function_id': 'db::save'})\n\
                      def make():\n    return save\n";
    const FREE: &str = "iii.registerFunction('u::free', async (r) => {\n\
                          const rows = await iii.call({ function_id: 'db::list' })\n\
                          return rows.filter((row) => row.id === r.id)\n\
                        })\n";
    const PY_FREE: &str = "def free(r):\n    return iii.call({'function_id': 'db::list'})\n\
                           iii.register_function('u::free', free)\n";

    /// `start`, and code that does nothing.
    fn large(file: &str, start: &str) -> String {
        let filler = |at: usize| match file.ends_with(".py") {
            true => format!("def filler{at}(a):\n    return a.field{at} + {at}\n"),
            false => format!("function filler{at}(a) {{ return a.field{at} + {at} }}\n"),
        };
        start.to_string() + &(0..400).map(filler).collect::<String>()
    }

    /// The scan of `files`, where the first one is large, with a limit that leaves it out.
    fn scan_of(files: &[(&str, &str)]) -> Scan {
        let folder = tempfile::tempdir().unwrap();
        for (at, (name, code)) in files.iter().enumerate() {
            let path = folder.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let code = match at {
                0 => large(name, code),
                _ => code.to_string(),
            };
            fs::write(path, code).unwrap();
        }
        assert_eq!(
            source_files(folder.path()).unwrap().len(),
            files.iter().filter(|f| !f.0.ends_with(".json")).count()
        );
        let limited = || scan(folder.path(), None, Some("u"), &BTreeSet::new(), 30_000).unwrap();
        let found = limited();
        assert_eq!(found.left_out, [files[0].0]);
        // The limit counts work and not time: the same worker gives the same bytes.
        let bytes = |scan: &Scan| serde_json::to_string(scan).unwrap();
        assert_eq!(bytes(&found), bytes(&limited()));
        found
    }

    /// The ids that each function calls; `?` for a call that is not known.
    fn called(scan: &Scan) -> BTreeMap<&str, BTreeSet<&str>> {
        let mut out: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for call in &scan.calls {
            for function in &call.functions {
                let ids = out.entry(function).or_default();
                ids.insert(call.target.as_deref().unwrap_or("?"));
            }
        }
        out
    }

    #[test]
    fn a_function_that_uses_a_file_over_the_limit_is_unknown_and_no_other_one() {
        let handler =
            |body: &str| format!("iii.registerFunction('u::uses', async (r) => {{ {body} }})\n");
        let import = "import { save, make, Store } from './big.js'\n";
        let cases = [
            (import, "return save(r)"),
            ("import { save as put } from './big.js'\n", "return put(r)"),
            ("import * as big from './big.js'\n", "return big[r.name](r)"),
            ("", "return (await import('./big.js')).save(r)"),
            ("", "return (await import(r.path)).run(r)"),
            ("const { save } = require('./big.js')\n", "return save(r)"),
            // The value of the file goes through other names.
            (
                "import { make } from './big.js'\nconst send = make()\n",
                "return send(r)",
            ),
            (
                "import { save } from './big.js'\nconst all = new Map()\nall.set('a', save)\n",
                "return all.get(r.name)(r)",
            ),
            (
                "import { save } from './big.js'\nconst all = {}\nall.a = save\n",
                "return all[r.name](r)",
            ),
            (
                "import { Store } from './big.js'\nclass Notes extends Store {}\nconst notes = new Notes()\n",
                "return notes[r.name](r)",
            ),
            (
                "import { save } from './big.js'\nconst help = (r) => save(r)\n",
                "return help(r)",
            ),
            (
                "import { Store } from './big.js'\nfunction open() { return new Store() }\n",
                "return open()[r.name](r)",
            ),
            // The name of a member that the file gives to a class of its own.
            ("import './big.js'\n", "return r.store.write(r)"),
            ("import './big.js'\n", "return each(r.rows, r.store.put)"),
            ("import { put } from './other.js'\n", "return put(r)"),
            (
                "import * as other from './other.js'\n",
                "return other.put(r)",
            ),
        ];
        let other = "import { make } from './big.js'\nexport const put = make()\nexport const one = () => 1\n";
        for (start, body) in cases {
            let index = format!("{start}{}{FREE}", handler(body));
            let mut files = vec![("big.js", JS), ("index.js", index.as_str())];
            if start.contains("other") {
                files.push(("other.js", other));
            }
            let scan = scan_of(&files);
            let called = called(&scan);
            assert_eq!(called["u::uses"], BTreeSet::from(["?"]), "{start}{body}");
            assert_eq!(
                called["u::free"],
                BTreeSet::from(["db::list"]),
                "{start}{body}"
            );
        }
    }

    #[test]
    fn an_import_finds_a_file_over_the_limit_by_each_name_that_it_has() {
        let index = |from: &str| {
            format!(
                "import {{ save }} from '{from}'\nimport {{ list }} from 'other'\n\
                 iii.registerFunction('u::uses', (r) => save(r))\n\
                 iii.registerFunction('u::other', (r) => list(r))\n{FREE}"
            )
        };
        let paths = r#"{"compilerOptions": {"paths": {"@lib/*": ["./lib/*"]}}}"#;
        let settings = [
            ("@lib/big", vec![("tsconfig.json", paths)]),
            (
                "@lib/big",
                vec![
                    (
                        "tsconfig.json",
                        r#"{"extends": "./config/tsconfig.base.json"}"#,
                    ),
                    ("config/tsconfig.base.json", paths),
                ],
            ),
            (
                "#big",
                vec![(
                    "package.json",
                    r##"{"name": "u", "imports": {"#big": "./lib/big.js"}}"##,
                )],
            ),
            (
                "big",
                vec![("vite.config.json", r#"{"alias": {"big": "./lib/big.js"}}"#)],
            ),
        ];
        for (from, settings) in settings {
            let index = index(from);
            let mut files = vec![("lib/big.js", JS), ("index.ts", index.as_str())];
            files.extend(settings);
            let scan = scan_of(&files);
            let known = [("u::free", "db::list"), ("u::uses", "?")];
            let known = known.map(|(function, id)| (function, BTreeSet::from([id])));
            assert_eq!(called(&scan), BTreeMap::from(known), "{files:?}");
        }
    }

    #[test]
    fn a_method_of_a_file_over_the_limit_can_have_the_name_of_one_of_the_language() {
        let big = format!("export class List {{ map(r) {{ return save(r) }} }}\n{JS}");
        let uses = |body: &str| {
            let index = format!(
                "import './big.js'\niii.registerFunction('u::uses', (r) => {body})\n{FREE}"
            );
            let scan = scan_of(&[("big.js", &big), ("index.js", &index)]);
            called(&scan).contains_key("u::uses")
        };
        assert!(uses("r.store.map(r)"));
        for body in [
            "[r.a, r.b].map(f)",
            "Object.keys(r).filter(f).map(f)",
            "'a b'.split(' ').map(f)",
        ] {
            assert!(!uses(body), "{body}");
        }
    }

    #[test]
    fn a_member_that_a_file_over_the_limit_adds_to_each_array_is_of_the_file() {
        let index = "import './big.js'\n\
                     iii.registerFunction('u::uses', (r) => r.rows.last())\n\
                     iii.registerFunction('u::map', (r) => r.rows.map((row) => row.id))\n";
        let big = format!("Array.prototype.last = function () {{ return save(this) }}\n{JS}");
        let scan = scan_of(&[("big.js", &big), ("index.js", index)]);
        assert_eq!(called(&scan).get("u::map"), None);
        assert_eq!(called(&scan)["u::uses"], BTreeSet::from(["?"]));
    }

    #[test]
    fn a_value_of_a_file_over_the_limit_goes_to_the_parameters_that_get_it() {
        let uses = "iii.registerFunction('u::uses', async (r) => send(r))\n";
        let import = "import { make } from './big.js'\n";
        let cases = [
            format!("{import}function start(iii, send) {{\n{uses}{FREE}}}\nstart(iii, make())\n"),
            format!(
                "{import}function start({{ iii, send }}) {{\n{uses}{FREE}}}\nstart({{ iii, send: make() }})\n"
            ),
            format!(
                "import {{ Store }} from './big.js'\nStore.open((send) => {{\n{uses}}})\n{FREE}"
            ),
        ];
        for index in &cases {
            let scan = scan_of(&[("big.js", JS), ("index.js", index)]);
            let called = called(&scan);
            assert_eq!(called["u::uses"], BTreeSet::from(["?"]), "{index}");
            assert_eq!(called["u::free"], BTreeSet::from(["db::list"]), "{index}");
        }
    }

    #[test]
    fn a_python_file_over_the_limit_makes_only_its_functions_unknown() {
        let handler = |body: &str| {
            format!("def uses(r):\n    return {body}\niii.register_function('u::uses', uses)\n")
        };
        let cases = [
            ("from big import save\n", "save(r)"),
            ("from big import *\n", "save(r)"),
            ("import big\n", "getattr(big, r.name)(r)"),
            (
                "import importlib\n",
                "importlib.import_module(r.name).run(r)",
            ),
            ("from big import make\nsend = make()\n", "send(r)"),
            (
                "from big import make\nsend = None\ndef init():\n    global send\n    send = make()\n",
                "send(r)",
            ),
            (
                "from big import save\nALL = {}\nALL['a'] = save\n",
                "ALL[r.name](r)",
            ),
            ("from pkg import put\n", "put(r)"),
        ];
        for (start, body) in cases {
            let main = format!("{start}{}{PY_FREE}", handler(body));
            let package = "from big import make\nput = make()\n";
            let mut files = vec![("big.py", PY), ("main.py", main.as_str())];
            if start.contains("pkg") {
                files.push(("pkg/__init__.py", package));
            }
            let scan = scan_of(&files);
            let called = called(&scan);
            assert_eq!(called["u::uses"], BTreeSet::from(["?"]), "{start}{body}");
            assert_eq!(
                called["u::free"],
                BTreeSet::from(["db::list"]),
                "{start}{body}"
            );
        }
    }

    #[test]
    fn a_built_file_that_no_code_loads_makes_no_function_unknown() {
        // The page has a `save` too, and the handler calls a method of that name.
        let index = format!("iii.registerFunction('u::uses', async (r) => r.db.save(r))\n{FREE}");
        let scan = scan_of(&[("public/app.js", JS), ("index.js", &index)]);
        let known = BTreeMap::from([("u::free", BTreeSet::from(["db::list"]))]);
        assert_eq!(called(&scan), known);
        assert!(scan.unread.is_empty(), "{:?}", scan.unread);
    }

    #[test]
    fn the_scan_does_not_know_the_functions_of_a_file_over_the_limit() {
        let big = format!("{JS}iii.registerFunction('u::big', save)\n");
        let scan = scan_of(&[("big.js", &big), ("index.js", FREE)]);
        let unread: Vec<_> = scan
            .unread
            .iter()
            .map(|u| (u.line, u.id.as_deref()))
            .collect();
        assert_eq!(unread, [(JS.lines().count() + 1, Some("u::big"))]);
        assert_eq!(called(&scan)["u::free"], BTreeSet::from(["db::list"]));
    }

    #[test]
    fn a_name_of_a_file_over_the_limit_is_not_the_one_of_another_file() {
        let big = format!("{JS}export const LIST = 'db::list'\n");
        let index = "import { LIST } from './big.js'\n\
                     iii.registerFunction('u::uses', (r) => iii.call({ function_id: LIST }))\n";
        let other = "export const LIST = 'db::wrong'\n";
        let scan = scan_of(&[("big.js", &big), ("index.js", index), ("other.js", other)]);
        assert_eq!(called(&scan)["u::uses"], BTreeSet::from(["?"]));
    }

    #[test]
    fn many_files_over_the_limit_need_few_scans() {
        let folder = tempfile::tempdir().unwrap();
        for at in 0..12 {
            let name = format!("big{at}.js");
            fs::write(folder.path().join(&name), large(&name, JS)).unwrap();
        }
        let index = format!(
            "import {{ save }} from './big0.js'\niii.registerFunction('u::uses', (r) => save(r))\n{FREE}"
        );
        fs::write(folder.path().join("index.js"), index).unwrap();
        for (limit, left_out) in [(1_000_000, 0), (60_000, 11), (30_000, 12), (1, 13)] {
            let scan = scan(folder.path(), None, Some("u"), &BTreeSet::new(), limit).unwrap();
            assert!(
                scan.left_out.len() >= left_out,
                "{limit}: {:?}",
                scan.left_out
            );
            let uses = called(&scan).get("u::uses").cloned().unwrap_or_default();
            let unread = scan
                .unread
                .iter()
                .any(|unread| unread.id.as_deref() == Some("u::uses"));
            let known = uses == BTreeSet::from(["db::save"]);
            assert_eq!(known, left_out == 0, "{limit}: {uses:?}");
            assert!(known || unread || uses.contains("?"), "{limit}: {uses:?}");
        }
    }
}
