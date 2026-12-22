// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What JavaScript and Python code loads, and what gets a value: for the files that the
//! scan leaves out (see `scan::left_out`). Go and Rust have no such file.

use std::collections::BTreeSet;
use std::iter::successors;

use super::scopes::Uses;
use super::{Bound, Lang, Scopes, called, javascript, python};
use crate::HELPER_STEPS;
use crate::tree::{N, text, unquote};

/// The files that the code of a file loads.
#[derive(Clone, Default)]
pub(crate) struct Loads {
    /// The modules, as the code names them: `./ids.js`, `app.ids`.
    pub(crate) modules: BTreeSet<String>,
    /// It can load each file: `await import(path)`.
    pub(crate) any: bool,
}

impl Loads {
    /// A call that loads the file that `args` name. With `path`, it is a path of a file: the
    /// scan reads only one that starts at the file of the call, `./x.js`.
    pub(super) fn call(
        &mut self,
        args: &[N],
        path: bool,
        text_of: impl Fn(Option<N>) -> Option<String>,
    ) {
        let Some(first) = args.first() else {
            return;
        };
        // `new URL('./x.js', import.meta.url)`, `path.join(__dirname, 'x.js')`
        const PATH: [&str; 12] = [
            "URL",
            "import",
            "meta",
            "url",
            "path",
            "join",
            "resolve",
            "__dirname",
            "__filename",
            "dirname",
            "fileURLToPath",
            "href",
        ];
        if let Some(text) = text_of(Some(*first)) {
            self.any |= path && !text.starts_with('.');
            self.modules.insert(text);
            return;
        }
        let mut texts = Vec::new();
        let mut known = true;
        for node in first.walk() {
            texts.extend(text_of(Some(node)));
            known &= !node.is(&[
                "binary_expression",
                "binary_operator",
                "template_substitution",
            ]) && !node.kind().starts_with("interpolation")
                && (!node.is(&["identifier", "property_identifier"])
                    || PATH.contains(&node.text().as_str()));
        }
        let start = if texts.first().is_some_and(|text| text.starts_with('.')) {
            ""
        } else {
            "./"
        };
        self.any |= !known || texts.is_empty();
        self.modules.insert(format!("{start}{}", texts.join("/")));
    }
}

/// The members that a file gives a value that can be a function.
#[derive(Default)]
pub(crate) struct Given {
    /// Each one: `save` of `store.save = f`, `{ save }`, a method, an export.
    pub(crate) members: BTreeSet<String>,
    /// The ones that get a function, or a name that can be the one of a function. When the
    /// file writes a member that it does not name (`api[name] = f`), also each text that can
    /// be the name.
    pub(crate) functions: BTreeSet<String>,
    /// The ones of an object that the file does not make: `Array.prototype.last = f`.
    pub(crate) outside: BTreeSet<String>,
    /// The file writes a member of such an object, and does not name it.
    pub(crate) outside_any: bool,
    pub(crate) classes: BTreeSet<String>,
}

/// The literals whose members are the ones of the language.
const VALUES: [&str; 9] = [
    "array",
    "string",
    "template_string",
    "concatenated_string",
    "regex",
    "list",
    "list_comprehension",
    "tuple",
    "dictionary",
];

/// The functions of the language that give such a value.
const GIVE_VALUES: [&str; 11] = [
    "Object.keys",
    "Object.values",
    "Object.entries",
    "Array.from",
    "JSON.stringify",
    "String",
    "str",
    "list",
    "dict",
    "sorted",
    "len",
];

/// The methods of such a value that give another one.
const SAME: [&str; 8] = [
    "map", "filter", "slice", "sort", "split", "trim", "join", "concat",
];

/// The functions that write a member of their first argument.
const WRITERS: [&str; 5] = [
    "assign",
    "defineProperty",
    "defineProperties",
    "setPrototypeOf",
    "setattr",
];

/// The values that are no function, and hold none under a name that the scan does not see.
const DATA: [&str; 15] = [
    "string",
    "template_string",
    "concatenated_string",
    "number",
    "integer",
    "float",
    "true",
    "false",
    "null",
    "none",
    "undefined",
    "regex",
    "object",
    "dictionary",
    "unary_expression",
];

impl Lang {
    /// The files that the code of a file loads.
    pub(crate) fn loads(self, root: N) -> Loads {
        let mut out = Loads::default();
        for node in root.walk() {
            self.add_loads(node, &mut out);
        }
        out
    }

    /// The files that `node` loads.
    pub(crate) fn loads_of(self, node: N) -> Loads {
        let mut out = Loads::default();
        self.add_loads(node, &mut out);
        out
    }

    fn add_loads(self, node: N, out: &mut Loads) {
        match self {
            Lang::JavaScript => javascript::loads(node, out),
            Lang::Python => python::loads(node, out),
            Lang::Go | Lang::Rust => {}
        }
    }

    fn uses<'s, 'a>(self, scopes: &'s Scopes<'a>) -> Option<&'s Uses<'a>> {
        match self {
            Lang::JavaScript => Some(javascript::all_uses(scopes)),
            Lang::Python => Some(python::all_uses(scopes)),
            Lang::Go | Lang::Rust => None,
        }
    }

    /// The uses of the name `name` in a file.
    pub(crate) fn uses_of<'a>(self, scopes: &Scopes<'a>, name: &str) -> Vec<N<'a>> {
        let uses = self.uses(scopes).and_then(|uses| uses.names.get(name));
        uses.cloned().unwrap_or_default()
    }

    /// The scope that declares the name `name` at `node`, or the file.
    pub(crate) fn scope_of<'a>(self, scopes: &Scopes<'a>, node: N<'a>, name: &str) -> N<'a> {
        match self {
            Lang::JavaScript => javascript::declaring(scopes, node, name),
            Lang::Python if python::names_parameter(scopes, node) => {
                let around = scopes.around(node).into_iter();
                let mut functions = around.filter(|part| part.is(self.function_types()));
                functions.next().unwrap_or(scopes.root)
            }
            // `global store`
            Lang::Python => match python::bound_in(scopes, node, name).1 {
                scope if python::shares(scopes, scope, name) => scopes.root,
                scope => scope,
            },
            Lang::Go | Lang::Rust => scopes.root,
        }
    }

    /// The members that a file gives a value (see [`Given`]). Not `call` and the other methods
    /// of the client: the scan counts each call of one.
    pub(crate) fn given<'a>(self, scopes: &Scopes<'a>) -> Given {
        let mut out = Given::default();
        let (fields, calls): (_, &[&str]) = match self {
            Lang::JavaScript => (javascript::fields(scopes.root), &javascript::CALLS),
            Lang::Python => (python::fields(scopes.root), &python::CALLS),
            Lang::Go | Lang::Rust => return out,
        };
        const NAMES: [&str; 2] = ["identifier", "shorthand_property_identifier"];
        for (name, value) in fields {
            // `const put = save`
            let value_of = |name: &N<'a>| match self.bound(scopes, *name) {
                Some(Bound::Value(value, _)) => Some(value),
                _ => None,
            };
            let mut names = successors(Some(value), value_of).take(HELPER_STEPS);
            if value.is(self.function_types())
                || value.is(&NAMES)
                    && names.any(|name| name.is(&NAMES) && self.names_function(scopes, name))
            {
                out.functions.insert(name.clone());
            }
            if !value.is(&DATA) {
                out.members.insert(name);
            }
        }
        // `window[name] = f` changes no object that the code of the worker makes.
        let of_page = |left: Option<N>| {
            const PAGE: [&str; 6] = [
                "window",
                "globalThis",
                "self",
                "global",
                "document",
                "process",
            ];
            let object = left.map(|left| left.text());
            object.is_some_and(|object| PAGE.iter().any(|page| object.starts_with(page)))
        };
        let mut computed = false;
        let mut texts = BTreeSet::new();
        for node in scopes.root.walk() {
            if node.is(self.function_types()) {
                out.functions.extend(self.function_name(node));
            }
            let mut left = node
                .field("left")
                .filter(|left| left.field("object").is_some());
            let call = node.is(self.call_types()).then(|| self.last_name(node));
            if let Some(name) = call.filter(|name| WRITERS.contains(&name.as_str())) {
                let args = self.call_args(node);
                computed |= name != "assign";
                left = args.first().copied();
                if self.is_outside(scopes, left) {
                    let written = args.get(1).copied();
                    match unquote(written) {
                        Some(name) => out.outside.extend([name]),
                        None => out.outside_any = true,
                    }
                }
            } else if self.is_outside(scopes, left) {
                match left.and_then(|left| self.member(left)) {
                    Some(name) => out.outside.extend([name]),
                    None => out.outside_any |= !of_page(left),
                }
            }
            let subscript = left.filter(|left| left.is(&["subscript_expression", "subscript"]));
            computed |= subscript.is_some_and(|left| self.member(left).is_none())
                || node.kind() == "computed_property_name";
            if node.kind() == "string" {
                let name = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
                let text = unquote(Some(node));
                texts.extend(text.filter(|text| !text.is_empty() && text.chars().all(name)));
            }
        }
        if computed {
            out.functions.append(&mut texts);
        }
        let uses = self.uses(scopes);
        for (name, from) in uses.into_iter().flat_map(|uses| &uses.exports) {
            let mut from = from.iter();
            if from.any(|(_, local)| out.functions.contains(local)) {
                out.functions.insert(name.clone());
            }
            out.members.insert(name.clone());
        }
        out.members.extend(out.functions.iter().cloned());
        for names in [&mut out.members, &mut out.functions, &mut out.outside] {
            names.retain(|name| !calls.contains(&name.as_str()));
        }
        let classes = uses.map(|uses| uses.classes.keys().cloned());
        out.classes = classes.into_iter().flatten().collect();
        out
    }

    /// `node` is, or is of, an object that the file does not make: `Array.prototype`, or a
    /// name that it imports. Not its own exports.
    fn is_outside<'a>(self, scopes: &Scopes<'a>, node: Option<N<'a>>) -> bool {
        let mut node = node;
        while let Some(object) = node.and_then(|n| n.field("object").or(n.field("value"))) {
            node = Some(object);
        }
        let Some(name) = node.filter(|node| node.kind() == "identifier") else {
            return false;
        };
        let written = name.text();
        !["exports", "module"].contains(&written.as_str()) && self.is_free(scopes, name, &written)
    }

    /// Whether the code at `node` can use a member that a file outside of it gives, as `given`
    /// says: it calls the member, or takes it as a value and the member is a function.
    pub(crate) fn takes<'a>(self, scopes: &Scopes<'a>, node: N<'a>, given: &Given) -> bool {
        let name = self.member(node);
        let Some(name) = name.filter(|name| given.members.contains(name)) else {
            return false;
        };
        if !given.functions.contains(&name) && !self.is_called(scopes, node) {
            return false;
        }
        given.outside.contains(&name)
            || given.outside_any
            || !self.is_outside(scopes, Some(node)) && !self.is_value(scopes, node.field("object"))
    }

    /// `node` is surely a value of the language: `[a, b]`, `Object.keys(x)`,
    /// `[a, b].filter(f)`. No code of the worker gives it a member.
    fn is_value<'a>(self, scopes: &Scopes<'a>, node: Option<N<'a>>) -> bool {
        let mut node = node;
        while let Some(value) = node.filter(|value| !value.is(&VALUES)) {
            let function = value.field("function");
            let Some(function) = function.filter(|_| value.is(self.call_types())) else {
                return false;
            };
            if GIVE_VALUES.contains(&function.text().as_str()) {
                return self.is_outside(scopes, Some(function));
            }
            let same = self.member(function);
            node = function.field("object");
            if !same.is_some_and(|name| SAME.contains(&name.as_str())) {
                return false;
            }
        }
        node.is_some()
    }

    /// `node` is the function of a call.
    pub(crate) fn is_called<'a>(self, scopes: &Scopes<'a>, node: N<'a>) -> bool {
        let around = scopes.around(node);
        let call = around.first().filter(|call| call.is(self.call_types()));
        call.is_some_and(|call| call.field("function").is_some_and(|f| f.same(node)))
    }

    /// The name of the field that a pattern takes at `node`, and the name that gets it:
    /// `save` and `put` of `const { save: put } = store`.
    pub(crate) fn taken_field(self, node: N) -> Option<(String, String)> {
        match node.kind() {
            "shorthand_property_identifier_pattern" => Some((node.text(), node.text())),
            "pair_pattern" => {
                let mut names = Vec::new();
                javascript::pattern_names(node.field("value"), &mut names);
                Some((self.key_name(node.field("key")?)?, names.pop()?))
            }
            _ => None,
        }
    }

    /// The name `name` at `node` has no declaration in the file, or an import gives it.
    pub(crate) fn is_free<'a>(self, scopes: &Scopes<'a>, node: N<'a>, name: &str) -> bool {
        self.scope_of(scopes, node, name).same(scopes.root)
            && (matches!(self.at_top(scopes, name), Bound::Outside)
                || self.imported(scopes, name).is_some_and(|from| {
                    from.iter()
                        .any(|(_, original)| self == Lang::JavaScript || original != "*")
                }))
    }

    /// JavaScript: the names that a file gives to each file: `globalThis.save = f`.
    pub(crate) fn globals(self, root: N) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        if self == Lang::JavaScript {
            for node in root.walk() {
                let left = node.field("left");
                let object = left.and_then(|left| left.field("object"));
                let global = object.filter(|object| {
                    object.kind() == "identifier"
                        && ["globalThis", "global", "window", "self"]
                            .contains(&object.text().as_str())
                });
                out.extend(global.and(left).and_then(|left| self.member(left)));
            }
        }
        out
    }

    /// The name of the type that `node` uses: `Store` of `store: Store`.
    pub(crate) fn type_name(self, node: N) -> Option<String> {
        (self == Lang::JavaScript && node.kind() == "type_identifier").then(|| node.text())
    }

    /// Each name that `node` imports, with its module and its name there.
    pub(crate) fn imports_in(self, node: N) -> Vec<(String, String, String)> {
        match (self, node.kind()) {
            (Lang::JavaScript, "import_statement" | "variable_declarator") => {
                javascript::imports(node)
            }
            (Lang::Python, "import_statement" | "import_from_statement") => {
                let mut out = Vec::new();
                for (local, module, original) in python::import_names(node) {
                    // `from app import ids`: a module too.
                    if original != "*" {
                        let module = python::module_in(&module, &original);
                        out.push((local.clone(), module, "*".to_string()));
                    }
                    out.push((local, module, original));
                }
                out
            }
            _ => vec![],
        }
    }

    /// JavaScript: the call that loads the file of a declaration: `const x = require('./x')`.
    pub(crate) fn required(self, node: N) -> Option<N> {
        let value = node.field("value");
        let value = value.filter(|_| node.kind() == "variable_declarator");
        value.and_then(|value| javascript::required(Some(value)))
    }

    /// The names that `export *` and `from x import *` take from a file. None when the file
    /// takes them from another one too, or makes them as it runs.
    pub(crate) fn top_names(self, scopes: &Scopes) -> Option<BTreeSet<String>> {
        let uses = self.uses(scopes)?;
        let made = ["globals", "__getattr__", "vars", "__all__"];
        let made = self == Lang::Python && made.iter().any(|name| uses.names.contains_key(*name));
        let other = uses.exports.contains_key("*") || uses.imports.contains_key("*");
        let given = uses.exports.keys().cloned();
        let names = match self {
            Lang::JavaScript => javascript::top_names(scopes),
            _ => python::top_names(scopes),
        };
        (!made && !other).then(|| given.chain(names).collect())
    }

    /// The names of a file that it does not declare.
    pub(crate) fn free_names(self, scopes: &Scopes) -> Vec<String> {
        let names = self.uses(scopes).map(|uses| uses.names.keys());
        let names = names.into_iter().flatten();
        let free = names.filter(|name| matches!(self.at_top(scopes, name), Bound::Outside));
        let mut free: Vec<String> = free.cloned().collect();
        free.sort();
        free
    }

    /// Each module that a file exports from, with the name there, and each name of the file
    /// that it exports (see [`Lang::exports`]).
    pub(crate) fn all_exports(self, scopes: &Scopes) -> Vec<(Option<String>, String)> {
        let uses = self.uses(scopes);
        let all = uses.into_iter().flat_map(|uses| uses.exports.values());
        all.flatten().cloned().collect()
    }

    /// The name of the member that `node` is: `save` of `store.save` and `store['save']`.
    pub(crate) fn member(self, node: N) -> Option<String> {
        match self {
            Lang::JavaScript => javascript::member(node),
            Lang::Python => python::member(node),
            Lang::Go | Lang::Rust => None,
        }
    }

    /// The name of the key of an object, or None for a computed one.
    pub(crate) fn key_name(self, key: N) -> Option<String> {
        match self {
            Lang::JavaScript => javascript::key_name(key),
            _ => unquote(Some(key)),
        }
    }

    /// The names that `target` binds: `a`, `{ a, b: c }`, `(a, b)`. With `key`, only the ones
    /// that get the field `key` of the value, when the pattern says it.
    pub(crate) fn names_of(self, target: N, key: Option<&str>) -> Vec<String> {
        let mut out = Vec::new();
        match self {
            Lang::JavaScript => {
                let pattern = match target.is(&["required_parameter", "optional_parameter"]) {
                    true => target.field("pattern"),
                    false => target.field("left").or(Some(target)),
                };
                let fields = pattern.filter(|p| p.kind() == "object_pattern").zip(key);
                let Some((pattern, key)) = fields else {
                    javascript::pattern_names(pattern, &mut out);
                    return out;
                };
                for part in pattern.named() {
                    let name = match part.kind() {
                        "pair_pattern" => part.field("key").and_then(javascript::key_name),
                        "object_assignment_pattern" => part.field("left").map(N::text),
                        "shorthand_property_identifier_pattern" => Some(part.text()),
                        _ => None,
                    };
                    if name.is_none_or(|name| name == key) {
                        javascript::pattern_names(Some(part), &mut out);
                    }
                }
            }
            Lang::Python => {
                python::targets(Some(target), &mut out);
                if out.is_empty() {
                    python::names_of_parameter(target, &mut out);
                }
            }
            Lang::Go | Lang::Rust => {}
        }
        out
    }

    /// The parameters of `function`: the place of each one (None: it can get each argument),
    /// its name and its node.
    pub(crate) fn parameters<'a>(self, function: N<'a>) -> Vec<(Option<usize>, String, N<'a>)> {
        if let Some(only) = function.field("parameter") {
            return vec![(Some(0), only.text(), only)];
        }
        let all = function.field("parameters");
        let all = all.map(|all| all.named_without(&["comment"]));
        // `self` gets no argument.
        let own = usize::from(self == Lang::Python && self.is_method(function));
        let of = |(at, node): (usize, N<'a>)| {
            let rest = node.walk().take(3);
            let rest = rest.filter(|n| n.kind().contains("splat") || n.kind() == "rest_pattern");
            let name = match self {
                Lang::Python => python::parameter_name(node),
                _ => String::new(),
            };
            let at = at.checked_sub(own)?;
            Some(((rest.count() == 0).then_some(at), name, node))
        };
        let all = all.unwrap_or_default().into_iter().enumerate();
        all.filter_map(of).collect()
    }

    /// TypeScript: the parameter is a field of the class: `constructor(private store: Store)`.
    pub(crate) fn is_field(self, parameter: N) -> bool {
        parameter.kind() == "required_parameter"
            && (parameter.children().iter())
                .any(|part| part.is(&["accessibility_modifier", "readonly"]))
    }

    pub(crate) fn is_method(self, function: N) -> bool {
        match self {
            Lang::Python => python::in_class_body(function),
            _ => function.kind() == "method_definition",
        }
    }

    /// The methods of the classes `name` of a file that run for `new Store(..)`.
    pub(crate) fn constructors<'a>(self, scopes: &Scopes<'a>, name: &str) -> Vec<N<'a>> {
        let bodies = self.uses(scopes).and_then(|uses| uses.classes.get(name));
        let bodies = bodies.into_iter().flatten();
        let methods = bodies.flat_map(|body| body.named());
        let methods = methods.map(|part| part.field("definition").unwrap_or(part));
        let is_one = |method: &N| {
            let name = method.field("name");
            name.is_some_and(|name| ["constructor", "__init__", "__new__"].contains(&&*name.text()))
        };
        methods.filter(is_one).collect()
    }

    /// The last name of what a call calls: `save` of `store.save(r)` and `new app.save()`.
    pub(crate) fn last_name(self, call: N) -> String {
        let function = call.field("constructor").or_else(|| called(call));
        let Some(function) = function else {
            return String::new();
        };
        match function.kind() {
            "identifier" => text(Some(function)),
            _ => self.member(function).unwrap_or_default(),
        }
    }
}
