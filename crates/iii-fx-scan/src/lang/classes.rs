// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The code of a class that runs with no call by its name, in JavaScript and Python: `new Store()`
//! runs the constructor. And the decorators of a function.

use super::javascript::{FUNCTIONS, WRAPPERS};
use super::{Bound, Key, Lang, Part, Scopes, Shapes, javascript, python};
use crate::tree::{N, called, last_part, text};

const CLASSES: [&str; 4] = [
    "abstract_class_declaration",
    "class",
    "class_declaration",
    "class_definition",
];
const FIELDS: [&str; 2] = ["field_definition", "public_field_definition"];
/// The methods that Python and JavaScript call for an object, and not the code by their name.
const RUN: [&str; 22] = [
    "[Symbol.asyncDispose]",
    "[Symbol.asyncIterator]",
    "[Symbol.dispose]",
    "[Symbol.iterator]",
    "__aenter__",
    "__aexit__",
    "__aiter__",
    "__anext__",
    "__attrs_post_init__",
    "__await__",
    "__call__",
    "__del__",
    "__enter__",
    "__exit__",
    "__getitem__",
    "__init__",
    "__iter__",
    "__new__",
    "__next__",
    "__post_init__",
    "constructor",
    "model_post_init",
];

/// The functions of the language that go over their argument: `list(rows)`.
const ITERATE: [&str; 28] = [
    "Array.from",
    "Map",
    "Object.fromEntries",
    "Promise.all",
    "Promise.allSettled",
    "Promise.any",
    "Promise.race",
    "Set",
    "aiter",
    "all",
    "anext",
    "any",
    "dict",
    "enumerate",
    "filter",
    "frozenset",
    "iter",
    "list",
    "map",
    "max",
    "min",
    "next",
    "reversed",
    "set",
    "sorted",
    "sum",
    "tuple",
    "zip",
];

/// A new object of the class of the method can run it (see [`Lang::made`]).
pub(crate) fn runs_for_object(method: &str) -> bool {
    RUN.contains(&method)
}

/// What runs when the code makes an object of a class.
#[derive(Default)]
pub(crate) struct Made<'a> {
    /// The constructor, and the values of the fields that have a call.
    pub(crate) code: Vec<N<'a>>,
    /// The other values: their names can be functions.
    pub(crate) values: Vec<N<'a>>,
    /// The classes that it extends.
    pub(crate) bases: Vec<N<'a>>,
}

/// What a name says about the class that it names.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Makes {
    /// `new Store()`, `Store()`, and `Store` as a value: other code can make an object of it.
    Object,
    /// `Store.make()`: only a method of a library makes one, `Store.model_validate(data)`.
    Member,
    /// `cls()`, `new this()`: the class around, or one that extends it.
    Own,
}

impl Lang {
    pub(crate) fn is_class(self, node: N) -> bool {
        matches!(self, Lang::JavaScript | Lang::Python)
            && node.is(&CLASSES)
            // The token `class`.
            && node.field("body").is_some()
    }

    /// The keys that find a class from a name in the code.
    pub(crate) fn class_keys(self, class: N) -> Vec<Key> {
        let mut names: Vec<String> = self.function_name(class).into_iter().collect();
        if self == Lang::JavaScript {
            // `const Store = class Base {}`
            names.extend(javascript::function_name(class));
            if javascript::is_default(class) {
                names.push("default".to_string());
            }
        }
        let both = |name: String| [Key::Name(name.clone()), Key::Member(self, name)];
        names.into_iter().flat_map(both).collect()
    }

    /// The last name of each class that `class` extends.
    pub(crate) fn base_names(self, class: N) -> Vec<String> {
        let bases = self.made(class).bases.into_iter();
        let name = |base: N| last_part(&base.text(), ".").to_string();
        bases.map(name).collect()
    }

    /// The code of `class` that runs for a new object.
    pub(crate) fn made<'a>(self, class: N<'a>) -> Made<'a> {
        let mut out = Made::default();
        const RUNS: [&str; 4] = [
            "await_expression",
            "call_expression",
            "new_expression",
            "yield",
        ];
        let calls = |value: N| value.walk().any(|n| n.is(&RUNS));
        let mut values = Vec::new();
        for part in self.parts_of_class(class) {
            let part = part.field("definition").unwrap_or(part);
            if part.is(self.function_types()) {
                let name = text(part.field("name"));
                let is_run = runs_for_object(&name) || self == Lang::Python && validates(part);
                out.code.extend(is_run.then_some(part));
            } else if part.is(&FIELDS) {
                let is_static = part.children().iter().any(|n| n.kind() == "static");
                values.extend(part.field("value").filter(|_| !is_static));
            } else if self == Lang::Python {
                // `items = field(default_factory=load)`
                let given = part.walk().filter(|n| n.kind() == "argument_list");
                let given = given.flat_map(N::named);
                out.values
                    .extend(given.map(|given| given.field("value").unwrap_or(given)));
            }
        }
        for value in values {
            let mut inside = value;
            while let Some(part) = inside
                .named()
                .into_iter()
                .next()
                .filter(|_| inside.is(&WRAPPERS))
            {
                inside = part;
            }
            if inside.is(&FUNCTIONS) {
                continue;
            }
            match calls(value) {
                true => out.code.push(value),
                false => out.values.push(value),
            }
        }
        let bases = match self {
            Lang::Python => class
                .field("superclasses")
                .map(N::named)
                .unwrap_or_default(),
            _ => {
                let of = class
                    .children()
                    .into_iter()
                    .find(|n| n.kind() == "class_heritage");
                let mut parts = of.map(N::named).unwrap_or_default();
                parts.retain(|n| n.kind() != "implements_clause");
                let clause = parts.iter().find(|n| n.kind() == "extends_clause");
                match clause {
                    Some(clause) => clause.fields("value"),
                    None => parts,
                }
            }
        };
        for base in bases {
            let base = base
                .field("value")
                .filter(|_| base.kind() == "keyword_argument")
                .unwrap_or(base);
            match base.is(&["identifier", "attribute", "member_expression"]) {
                true => out.bases.push(base),
                // `class Store extends Mixed(Base) {}`
                false => out.values.push(base),
            }
        }
        out
    }

    /// The members of a class, also the ones in an `if` of Python.
    fn parts_of_class<'a>(self, class: N<'a>) -> Vec<N<'a>> {
        let mut out = Vec::new();
        let mut todo: Vec<N> = class.field("body").into_iter().collect();
        while let Some(body) = todo.pop() {
            for part in body.named() {
                match part.is(&[
                    "block",
                    "if_statement",
                    "else_clause",
                    "elif_clause",
                    "try_statement",
                ]) {
                    true => todo.push(part),
                    false => out.push(part),
                }
            }
        }
        out
    }

    /// What the node says about the class that it names.
    pub(crate) fn makes<'a>(self, scopes: &Scopes<'a>, node: N<'a>) -> Option<Makes> {
        match self {
            Lang::JavaScript => javascript::makes(scopes, node),
            Lang::Python => python::makes(scopes, node),
            _ => None,
        }
    }

    /// The code makes an object of the value `node`: `new Store()`.
    pub(crate) fn is_made<'a>(self, scopes: &Scopes<'a>, node: N<'a>) -> bool {
        self == Lang::JavaScript && javascript::is_made(scopes, node)
    }

    /// The object that a pattern takes the field `key` of. JavaScript only.
    pub(crate) fn taken_from<'a>(self, scopes: &Scopes<'a>, key: N<'a>) -> Option<N<'a>> {
        let is_one = self == Lang::JavaScript;
        is_one.then(|| javascript::taken_from(scopes, key))?
    }

    /// The name is one of an import, and has no other value there: a file can have
    /// `try: from fast import Store`, `except ImportError: class Store: ..`.
    pub(crate) fn is_import<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> bool {
        let is_one = match self.bound(scopes, name) {
            Some(Bound::Outside | Bound::Field(_)) => true,
            // `const Store = require('./store')`
            Some(Bound::Value(value, _)) => {
                self == Lang::JavaScript && javascript::required(Some(value)).is_some()
            }
            _ => false,
        };
        is_one && self.imported(scopes, &name.text()).is_some()
    }

    /// The name can be only a class, or something of another module: no parameter, and no name
    /// with a second value.
    pub(crate) fn is_only_class<'a>(self, scopes: &Scopes<'a>, name: N<'a>) -> bool {
        self.is_import(scopes, name) || self == Lang::Python && python::names_class(scopes, name)
    }

    /// The keys of the classes that the name or the member `node` can be.
    pub(crate) fn made_keys<'a>(
        self,
        scopes: &Scopes<'a>,
        node: N<'a>,
        file: usize,
        shapes: &Shapes,
    ) -> Vec<Key> {
        let member = node.field(match self {
            Lang::JavaScript => "property",
            _ => "attribute",
        });
        let mut out = match (node.kind(), member) {
            ("shorthand_property_identifier", _) => vec![Key::Name(node.text())],
            (_, Some(member)) => vec![Key::Member(self, member.text())],
            _ => self.reference_keys(node, file, shapes),
        };
        if node.is(&["identifier", "shorthand_property_identifier"]) {
            out.extend(self.origin_keys(scopes, node));
        }
        out
    }

    /// The names of the values that the name `node` can hold: `Store = Other`.
    pub(crate) fn origin_keys<'a>(self, scopes: &Scopes<'a>, node: N<'a>) -> Vec<Key> {
        let origins = self.origins_of_name(scopes, node);
        let keys = origins.iter().filter_map(|part| match part {
            Part::Member(name, _) => Some(Key::Member(self, name.clone())),
            Part::Name(name) => Some(Key::Name(name.text())),
            // `const Store = require('./store')`
            Part::Unknown(Some(name)) => Some(Key::Member(self, name.text())),
            _ => None,
        });
        keys.collect()
    }

    /// The members of a class that the statement `node` calls: `with store:` calls `__enter__`
    /// and `__exit__`. Also the object, when the node has one.
    pub(crate) fn runs(self, node: N) -> Vec<(&'static [&'static str], Option<N>)> {
        let has = |token: &str| node.children().iter().any(|n| n.kind() == token);
        let is_async = || has("async") || has("await");
        let is_list = |field: &str| {
            let of = node.field(field);
            of.is_some_and(|of| {
                of.is(&[
                    "array_pattern",
                    "list_pattern",
                    "pattern_list",
                    "tuple_pattern",
                ])
            })
        };
        let given = |lang: Lang, names: &'static [&'static str]| {
            let all = lang
                .call_args(node)
                .into_iter()
                .filter(|_| !names.is_empty());
            all.map(|object| (names, Some(object))).collect()
        };
        let each: &'static [&'static str] = match self {
            Lang::JavaScript => &["[Symbol.iterator]", "[Symbol.asyncIterator]"],
            _ if is_async() => &["__aiter__", "__anext__"],
            _ => &["__iter__", "__next__", "__getitem__"],
        };
        let of = match (self, node.kind()) {
            (Lang::JavaScript, "for_in_statement") => (each, node.field("right")),
            (Lang::JavaScript, "spread_element") => (each, node.named().first().copied()),
            (Lang::JavaScript, "yield_expression") if has("*") => {
                (each, node.named().first().copied())
            }
            // `const [first] = rows`
            (Lang::JavaScript, "variable_declarator") if is_list("name") => {
                (each, node.field("value"))
            }
            (Lang::JavaScript, "assignment_expression") if is_list("left") => {
                (each, node.field("right"))
            }
            (Lang::JavaScript, "call_expression" | "new_expression") => {
                let function = text(node.field("function").or(node.field("constructor")));
                return given(
                    self,
                    if ITERATE.contains(&function.as_str()) {
                        each
                    } else {
                        &[]
                    },
                );
            }
            // `store[Symbol.iterator]()`
            (Lang::JavaScript, "subscript_expression") => {
                let index = text(node.field("index"));
                let names: &[&str] = match index.as_str() {
                    "Symbol.iterator" => &["[Symbol.iterator]"],
                    "Symbol.asyncIterator" => &["[Symbol.asyncIterator]"],
                    "Symbol.dispose" => &["[Symbol.dispose]"],
                    "Symbol.asyncDispose" => &["[Symbol.asyncDispose]"],
                    _ => return vec![],
                };
                (names, node.field("object"))
            }
            (Lang::Python, "for_statement" | "for_in_clause") => (each, node.field("right")),
            (Lang::Python, "list_splat") => (each, node.named().first().copied()),
            (Lang::Python, "yield") if has("from") => (each, node.named().first().copied()),
            // `first, last = rows`
            (Lang::Python, "assignment") if is_list("left") => (each, node.field("right")),
            (Lang::Python, "await") => (&["__await__"][..], node.named().first().copied()),
            (Lang::Python, "call") => {
                let function = text(node.field("function"));
                return given(
                    self,
                    if ITERATE.contains(&function.as_str()) {
                        each
                    } else {
                        &[]
                    },
                );
            }
            (Lang::Python, "subscript") if text(node.field("value")) != "fx" => {
                (&["__getitem__"][..], node.field("value"))
            }
            (Lang::Python, "with_statement") => {
                let names: &[&str] = match is_async() {
                    true => &["__aenter__", "__aexit__"],
                    false => &["__enter__", "__exit__"],
                };
                let items = node
                    .children()
                    .into_iter()
                    .filter(|n| n.kind() == "with_clause");
                let mut parts: Vec<N> = items.flat_map(N::named).collect();
                let mut objects = Vec::new();
                while let Some(part) = parts.pop() {
                    match part.kind() {
                        "with_item" => parts.extend(part.field("value")),
                        "as_pattern" => parts.extend(part.named().first()),
                        // `with (first(), second()):`
                        "tuple" | "parenthesized_expression" => parts.extend(part.named()),
                        _ => objects.push((names, Some(part))),
                    }
                }
                return objects;
            }
            _ => return vec![],
        };
        vec![of]
    }

    /// The decorators of the function or class `node`, and the ones of the class with it.
    pub(crate) fn decorators<'a>(self, node: N<'a>) -> Vec<N<'a>> {
        match self {
            Lang::JavaScript => javascript::decorators(node),
            Lang::Python => python::decorators(node),
            _ => vec![],
        }
    }

    /// The function of a decorator, and the calls that give it: `audit` and the call for
    /// `@audit('x')`.
    pub(crate) fn decorator<'a>(self, decorator: N<'a>) -> Option<(N<'a>, Vec<N<'a>>)> {
        let mut function = *decorator.named_without(&["comment"]).first()?;
        let mut calls = Vec::new();
        while let Some(of) = called(function).filter(|_| function.is(self.call_types())) {
            calls.push(function);
            function = of;
        }
        Some((function, calls))
    }

    /// What the code of `function` gives back.
    pub(crate) fn returned<'a>(self, function: N<'a>) -> Vec<N<'a>> {
        let body = function.field("body");
        let mut out: Vec<N> = Vec::new();
        out.extend(body.filter(|body| !body.is(&["statement_block", "block"])));
        for node in self.own_nodes(function) {
            if node.kind() == "return_statement" {
                out.extend(node.named_without(&["comment"]));
            }
        }
        out
    }

    /// The outer function that gives the name more values than the scan follows: `run ??= ..`,
    /// `[run] = ..`, `for (run of ..)`, a second `run = ..`. `is_own`: a parameter of `function` or
    /// a function in it, whose simple values the scan follows.
    pub(crate) fn rewriter<'a>(self, function: N<'a>, name: &str, is_own: bool) -> Option<N<'a>> {
        const WRITES: [&str; 8] = [
            "assignment",
            "assignment_expression",
            "augmented_assignment",
            "augmented_assignment_expression",
            "named_expression",
            "for_in_statement",
            "for_statement",
            "as_pattern",
        ];
        let is_it = |left: N| {
            let mut walk = left.walk();
            while let Some(node) = walk.next() {
                if !self.root_of(node).same(node) {
                    walk.pass();
                } else if node.children().is_empty() && node.text() == name {
                    return true;
                }
            }
            false
        };
        let known = match is_own {
            true => (self.assigned(function, &|of| of.text() == name, false)).len(),
            // The first value of a name in Python has no declaration.
            false => usize::from(self == Lang::Python),
        };
        let (mut outer, mut at) = (function, function);
        while let Some(parent) = at.parent() {
            at = parent;
            if at.is(self.function_types()) {
                outer = at;
            }
        }
        let writes = outer.walk().filter(|node| node.is(&WRITES));
        let left = writes.filter_map(|node| {
            let left = node.field("left").or(node.field("name"));
            left.or(node.field("alias"))
        });
        left.filter(|left| is_it(*left)).nth(known).map(|_| outer)
    }

    /// The values that the function writes into a name or an object that `is_it` takes: `call` of
    /// `call = logged(call)`, and with `parts` instead `descriptor.value = ..`, `target[key] = ..`.
    pub(crate) fn assigned<'a>(
        self,
        function: N<'a>,
        is_it: &dyn Fn(&N<'a>) -> bool,
        parts: bool,
    ) -> Vec<N<'a>> {
        const WRITES: [&str; 4] = [
            "assignment",
            "assignment_expression",
            "augmented_assignment_expression",
            "named_expression",
        ];
        let is_it = |left: N<'a>| {
            let first = self.root_of(left);
            first.same(left) != parts && is_it(&first)
        };
        let writes = self.own_nodes(function).into_iter();
        let writes = writes.filter(|node| node.is(&WRITES));
        let writes = writes.filter(|node| {
            let left = node.field("left").or(node.field("name"));
            left.is_some_and(is_it)
        });
        writes
            .filter_map(|node| node.field("right").or(node.field("value")))
            .collect()
    }

    /// The first object of a member: `target` of `target[key].value`.
    pub(crate) fn root_of(self, member: N) -> N {
        const MEMBERS: [&str; 4] = [
            "attribute",
            "member_expression",
            "subscript",
            "subscript_expression",
        ];
        let mut first = member;
        while first.is(&MEMBERS)
            && let Some(object) = first.field("object").or(first.field("value"))
        {
            first = object;
        }
        first
    }

    /// The nodes of the function, without the ones of a function in it.
    fn own_nodes(self, function: N) -> Vec<N> {
        let mut out = Vec::new();
        let mut walk = function.walk();
        while let Some(node) = walk.next() {
            if !node.same(function) && node.is(self.function_types()) {
                walk.pass();
            } else {
                out.push(node);
            }
        }
        out
    }
}

/// What the scan knows of a value from its form.
pub(crate) enum Form<'a> {
    /// A text, a list, a function: no object of a class of the worker.
    Literal,
    /// The value is the one of a part: `rows ?? []`, `(rows)`, `await rows`.
    Parts(Vec<N<'a>>),
    /// The result of a call, and its function.
    Call(Option<N<'a>>),
    Other,
}

impl Lang {
    /// See [`Form`]. JavaScript and Python only.
    pub(crate) fn form(self, value: N) -> Form {
        const LITERALS: [&str; 28] = [
            "array",
            "arrow_function",
            "concatenated_string",
            "dictionary",
            "dictionary_comprehension",
            "expression_list",
            "false",
            "float",
            "function_declaration",
            "function_definition",
            "function_expression",
            "generator_expression",
            "generator_function",
            "generator_function_declaration",
            "integer",
            "lambda",
            "list",
            "list_comprehension",
            "none",
            "null",
            "number",
            "regex",
            "set",
            "set_comprehension",
            "string",
            "template_string",
            "true",
            "tuple",
        ];
        let either = |parts: [&str; 2]| {
            Form::Parts(parts.iter().filter_map(|part| value.field(part)).collect())
        };
        match value.kind() {
            _ if value.is(&LITERALS) => Form::Literal,
            _ if value.is(&WRAPPERS) || value.kind() == "await" => {
                let inner = value.named_without(&["comment", "type_arguments"]);
                Form::Parts(inner.into_iter().take(1).collect())
            }
            "binary_expression" => {
                match ["??", "||", "&&"].contains(&text(value.field("operator")).as_str()) {
                    true => either(["left", "right"]),
                    false => Form::Literal,
                }
            }
            "boolean_operator" => either(["left", "right"]),
            "ternary_expression" => either(["consequence", "alternative"]),
            "conditional_expression" => {
                // `first if all else second`
                let parts = value.named_without(&["comment"]);
                Form::Parts(vec![parts[0], parts[parts.len() - 1]])
            }
            "new_expression" => Form::Call(value.field("constructor")),
            _ if value.is(self.call_types()) => Form::Call(called(value)),
            _ => Form::Other,
        }
    }
}

/// The method checks the values of a new object: `@field_validator('kind')`.
fn validates(method: N) -> bool {
    let decorators = python::decorators(method).into_iter();
    let mut names = decorators.filter_map(|d| Lang::Python.decorator(d));
    names.any(|(name, _)| {
        let name = name.text();
        last_part(&name, ".").ends_with("validator") || name.ends_with(".default")
    })
}
