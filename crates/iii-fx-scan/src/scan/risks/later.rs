// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a value of JavaScript or Python can still do. `const query = store.select()`: the library can
//! start its work only when somebody waits for the value or reads it. When it kept an error, a fault in
//! the run hides that work. So a use of such a value is a risk on its own line, wherever it is: returned,
//! in an object, given to another name or to a function.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{Does, File, NO_CODE, is_awaited_call, is_in_awaited_call, without_js_types};
use crate::lang::Lang;
use crate::tree::{N, last_part, text, unquote};

/// In doubt, the higher one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    /// It does nothing more: a text, a number, the input of a function.
    #[default]
    Plain,
    /// A parameter, or what an `await` gave.
    Unknown,
    /// A library gave it with no `await`.
    Later,
}

type Bytes = (usize, usize);
const MOST_DEEP: usize = 200;
/// The longest text of a field that has a value of its own: `this.query`.
const LONGEST: usize = 100;
/// What the functions of the worker give, and what an object of its classes holds, by the file and the
/// first byte of each one.
pub(super) type Gives = RefCell<HashMap<(usize, usize), Kind>>;

/// The names of a file, and where their values come from.
#[derive(Default)]
pub(super) struct Origins<'a> {
    /// For each name, the functions that declare it, or the whole file. A field (`box.rows`) is of the
    /// function that declares `box`. `box.`: what `box` is by itself, without the fields that the code
    /// gives it.
    names: HashMap<String, Vec<(Bytes, Kind)>>,
    file: Bytes,
    given: Vec<Given<'a>>,
    /// Python: the parameters with a type of the language, `data: dict[str, str]`.
    typed: HashSet<(String, Bytes)>,
    /// The first byte of a function and a value that it returns, or of a class and a value of a field.
    returned: Vec<(usize, N<'a>)>,
    /// Python: the functions out of a class, `None` for two of one name.
    functions: HashMap<String, Option<N<'a>>>,
    classes: HashMap<String, Option<N<'a>>>,
    calls: RefCell<HashMap<usize, Rc<Called<'a>>>>,
    /// For each node, what [`File::js_place_gives_on`] says.
    places: RefCell<HashMap<usize, bool>>,
    depth: Cell<usize>,
}

struct Given<'a> {
    name: String,
    around: Bytes,
    value: N<'a>,
    /// The name has a part of the value: `const { rows } = value`, `for (const row of value)`.
    is_part: bool,
}

enum Called<'a> {
    Plain,
    Unknown,
    /// Plain, but for what its arguments hold: `Object.values(rows)`.
    OfArguments,
    /// Python: it reads its argument to the end, and has what is in it: `dict(rows=query)`.
    OfParts,
    /// Plain, but not of a client: `client.split(..)`.
    OfText(N<'a>),
    /// Objects of these classes of the worker, which can hold what their arguments hold.
    New(Vec<(usize, usize)>, Kind),
    /// A method that reads its value: `.get(..)`, `.map(..)`.
    OfValue(N<'a>),
    /// The same in Python, of a text or the input of the function. A parameter can be a client, and
    /// `job = redis.get(id)` starts with its `await`.
    OfPlain(N<'a>),
    /// The functions of the worker.
    Own(Vec<(usize, usize)>),
    Later,
}

const FUNCTIONS: [&str; 9] = [
    "arrow_function",
    "function_declaration",
    "function_definition",
    "function_expression",
    "generator_function",
    "generator_function_declaration",
    "lambda",
    "method_definition",
    "program",
];
/// The code of a value that holds no other one.
const PLAIN: [&str; 25] = [
    "arrow_function",
    "comparison_operator",
    "concatenated_string",
    "false",
    "float",
    "function_expression",
    "generator_function",
    "integer",
    "lambda",
    "method_definition",
    "none",
    "not_operator",
    "null",
    "number",
    "regex",
    "string",
    "template_string",
    "true",
    "typeof",
    "unary_expression",
    "unary_operator",
    "undefined",
    "update_expression",
    "void",
    "class",
];
/// The methods that put a value into a name: `jobs.push(store.delete(id))`.
const PUTS: [&str; 9] = [
    "add",
    "append",
    "extend",
    "insert",
    "push",
    "set",
    "setdefault",
    "unshift",
    "update",
];
/// The functions and classes of JavaScript itself.
const JS_PLAIN: [&str; 26] = [
    "Array",
    "BigInt",
    "Boolean",
    "Date",
    "Map",
    "Number",
    "Object",
    "RegExp",
    "Set",
    "Symbol",
    "TextDecoder",
    "TextEncoder",
    "URL",
    "URLSearchParams",
    "Uint8Array",
    "WeakMap",
    "WeakSet",
    "atob",
    "btoa",
    "decodeURIComponent",
    "encodeURI",
    "encodeURIComponent",
    "isNaN",
    "parseFloat",
    "parseInt",
    "structuredClone",
];
/// `Math.max(..)`, `JSON.parse(..)`: not `Array.fromAsync(..)`.
const JS_OBJECTS: [&str; 14] = [
    "Array",
    "BigInt",
    "Buffer",
    "Date",
    "Intl",
    "JSON",
    "Math",
    "Number",
    "Object",
    "String",
    "Symbol",
    "crypto",
    "performance",
    "process",
];
const NODE_MODULES: [&str; 7] = [
    "buffer",
    "crypto",
    "os",
    "path",
    "querystring",
    "url",
    "util",
];
/// The methods that only a text, a number or a date has, and `crypto.randomUUID()`.
const JS_TEXT_METHODS: [&str; 22] = [
    "charAt",
    "charCodeAt",
    "codePointAt",
    "endsWith",
    "getTime",
    "includes",
    "indexOf",
    "lastIndexOf",
    "localeCompare",
    "padEnd",
    "padStart",
    "randomUUID",
    "replaceAll",
    "split",
    "startsWith",
    "toFixed",
    "toISOString",
    "toLowerCase",
    "toUpperCase",
    "trim",
    "trimEnd",
    "trimStart",
];
/// The methods of an array or a `Map` that a library can have too.
const JS_ARRAY_METHODS: [&str; 12] = [
    "at", "concat", "entries", "get", "has", "join", "keys", "pop", "replace", "shift", "slice",
    "values",
];
/// The same, with a function: `rows.find((row) => ..)`, and not `Notes.find({ .. })`.
const JS_EACH_METHODS: [&str; 10] = [
    "every",
    "filter",
    "find",
    "findIndex",
    "flatMap",
    "map",
    "reduce",
    "some",
    "sort",
    "toSorted",
];
/// The functions of Python itself: they read a value to its end.
const PYTHON_PLAIN: [&str; 24] = [
    "abs",
    "all",
    "any",
    "bool",
    "bytes",
    "chr",
    "dict",
    "float",
    "frozenset",
    "int",
    "isinstance",
    "len",
    "list",
    "max",
    "min",
    "ord",
    "repr",
    "round",
    "set",
    "sorted",
    "str",
    "sum",
    "tuple",
    "type",
];
/// The ones that make a value with the things in another one.
const PYTHON_PARTS: [&str; 6] = ["dict", "frozenset", "list", "set", "sorted", "tuple"];
const PYTHON_MODULES: [&str; 13] = [
    "base64", "datetime", "decimal", "hashlib", "hmac", "json", "math", "pathlib", "random", "re",
    "secrets", "time", "uuid",
];
const PYTHON_PATHS: [&str; 5] = [
    "os.environ.",
    "os.getcwd",
    "os.getenv",
    "os.path.",
    "urllib.parse.",
];
const PYTHON_TEXT_METHODS: [&str; 17] = [
    "decode",
    "digest",
    "encode",
    "endswith",
    "hexdigest",
    "isoformat",
    "lower",
    "lstrip",
    "rsplit",
    "rstrip",
    "split",
    "splitlines",
    "startswith",
    "strftime",
    "strip",
    "title",
    "upper",
];
/// The methods of a text, a list or a dictionary that a library can have too.
const PYTHON_VALUE_METHODS: [&str; 9] = [
    "copy", "format", "get", "index", "items", "join", "keys", "replace", "values",
];

/// A call of `function` gives a text, a number, a list or a thing of a list, also when it gets a
/// function: `rows.map((row) => row.id)`, `sorted(rows, key=lambda row: row.id)`. Not `reduce`.
pub(in crate::scan) fn gives_data(function: N, lang: Lang) -> bool {
    const JS_DATA: [&str; 6] = ["BigInt", "Date", "JSON", "Math", "Number", "String"];
    let name = function.text();
    let method = function.field("property").or(function.field("attribute"));
    let Some(method) = method.map(N::text) else {
        return match lang {
            Lang::JavaScript => name == "String" || JS_PLAIN.contains(&name.as_str()),
            Lang::Python => name == "map" || PYTHON_PLAIN.contains(&name.as_str()),
            Lang::Go | Lang::Rust => false,
        };
    };
    let method = method.as_str();
    match lang {
        Lang::JavaScript => {
            let object = text(function.field("object"));
            method != "reduce" && JS_EACH_METHODS.contains(&method)
                || JS_ARRAY_METHODS.contains(&method)
                || JS_TEXT_METHODS.contains(&method)
                || JS_DATA.contains(&object.as_str())
        }
        Lang::Python => {
            PYTHON_TEXT_METHODS.contains(&method) || PYTHON_VALUE_METHODS.contains(&method)
        }
        Lang::Go | Lang::Rust => false,
    }
}

/// The function that the node is in, or the file.
fn around<'a>(node: N<'a>, root: N<'a>) -> N<'a> {
    let mut up = node.parent();
    while let Some(of) = up {
        if of.is(&FUNCTIONS) {
            return of;
        }
        up = of.parent();
    }
    root
}

fn bytes(node: N) -> Bytes {
    (node.start(), node.end())
}

/// A function comes after the ones around it.
fn place((first, last): Bytes) -> (usize, Reverse<usize>) {
    (first, Reverse(last))
}

fn is_in(node: N, (first, last): Bytes) -> bool {
    first <= node.start() && node.end() <= last
}

/// The names that a pattern, a parameter or the left side of an assignment gives a value.
fn names_in(of: N) -> Vec<String> {
    let names = ["identifier", "shorthand_property_identifier_pattern"];
    // A type (`rows: list[str]`), or the value of a parameter with no argument.
    let is_other = |node: N| {
        let of = |up: N| {
            let others = ["type", "value", "right"].map(|name| up.field(name));
            !up.is(&["pair_pattern"]) && others.into_iter().flatten().any(|of| of.same(node))
        };
        node.is(&["type"]) || node.parent().is_some_and(of)
    };
    let mut out = Vec::new();
    let mut walk = of.walk();
    while let Some(node) = walk.next() {
        if is_other(node) {
            walk.pass();
        } else if node.is(&names) {
            out.push(node.text());
        }
    }
    out
}

/// `dict[str, str]`, `None`.
fn is_python_type(of: &str) -> bool {
    let of = of.split('[').next().unwrap_or_default().trim();
    ["None", "dict", "list", "str"].contains(&of)
}

const FIELDS: [&str; 4] = [
    "attribute",
    "member_expression",
    "subscript",
    "subscript_expression",
];
/// The code of a value that the file makes itself, with its parts.
const PARTS: [&str; 6] = ["array", "dictionary", "list", "object", "set", "tuple"];

/// `box.rows` of `box.rows.first`, and `box`.
fn under(field: N) -> Option<N> {
    let of = field.field("object").or(field.field("value"));
    of.filter(|_| field.is(&FIELDS)).map(without_js_types)
}

/// `box` of `box.rows.first`.
fn base(field: N) -> Option<N> {
    let mut at = under(field)?;
    while let Some(of) = under(at) {
        at = of;
    }
    Some(at)
}

fn is_self(node: N) -> bool {
    node.is(&["this"]) || node.is(&["identifier"]) && node.text() == "self"
}

/// The class whose method the node is in.
fn class_of(node: N) -> Option<N> {
    let mut up = node.parent();
    while let Some(of) = up.filter(|of| !of.is(&CLASSES)) {
        up = of.parent();
    }
    up
}

const CLASSES: [&str; 4] = [
    "abstract_class_declaration",
    "class",
    "class_declaration",
    "class_definition",
];

/// The names of the classes under a class: `Page` of `class Rows extends Page<Row>`.
fn classes_under(class: N) -> Vec<String> {
    let of = class.children().into_iter();
    let of = of.filter(|n| n.is(&["class_heritage"]) || is_python_list(class, *n));
    let all = of.flat_map(|of| match of.is(&["class_heritage"]) {
        true => {
            let of = of.text();
            let of = of
                .strip_prefix("extends")
                .map(str::trim)
                .unwrap_or_default();
            let end = |c: char| c.is_whitespace() || "<({".contains(c);
            let of = of.split(end).next().unwrap_or_default();
            Some(of.to_string())
                .filter(|of| !of.is_empty())
                .into_iter()
                .collect()
        }
        // Not `metaclass=Meta`.
        false => {
            let all = of.named_without(NO_CODE).into_iter();
            let all = all.filter(|n| !n.is(&["keyword_argument"]));
            all.map(N::text).collect::<Vec<_>>()
        }
    });
    all.collect()
}

fn is_python_list(class: N, of: N) -> bool {
    class.field("superclasses").is_some_and(|all| all.same(of))
}

/// Reads the values of each file until nothing changes.
pub(super) fn follow(files: &mut [&mut File]) {
    let mut changed = true;
    while changed {
        changed = false;
        for file in files.iter_mut() {
            changed |= file.follow_once();
        }
    }
}

impl<'a> Origins<'a> {
    /// `data`: the functions whose first parameter is the input of a call.
    pub(super) fn new(lang: Lang, root: N<'a>, at: usize, data: &[N<'a>], gives: &Gives) -> Self {
        let mut out = Origins {
            file: bytes(root),
            ..Origins::default()
        };
        let mut assigned: Vec<(N<'a>, N<'a>, bool)> = Vec::new();
        let mut passed: Vec<N> = Vec::new();
        // `global rows`, `nonlocal rows` in a function.
        let of_others = |kind: &'static str| -> Vec<(N, Vec<String>)> {
            let all = root.walk().filter(|n| n.is(&[kind]));
            all.map(|n| (around(n, root), names_in(n))).collect()
        };
        let globals = of_others("global_statement");
        let nonlocals = of_others("nonlocal_statement");
        for node in root.walk() {
            let mut give = |to: Option<N<'a>>, value: Option<N<'a>>, is_part| {
                if let (Some(to), Some(value)) = (to, value) {
                    assigned.push((to, value, is_part));
                }
            };
            match node.kind() {
                "variable_declarator" => {
                    let name = node.field("name");
                    let of = bytes(around(node, root));
                    for name in name.into_iter().flat_map(names_in) {
                        out.declare(name, of, Kind::Plain);
                    }
                    give(name, node.field("value"), false);
                }
                "assignment_expression" | "augmented_assignment_expression" => {
                    give(node.field("left"), node.field("right"), false);
                }
                // `query = store.select()` of a class.
                "field_definition" | "public_field_definition" => {
                    let name = node.field("name").or(node.field("property"));
                    if let (Some(name), Some(value)) = (name, node.field("value")) {
                        out.give_field(out.file, format!("this.{}", name.text()), value);
                        out.hold(node, value);
                    }
                }
                "call" | "call_expression" => {
                    let of = node.field("function");
                    let method = of.and_then(|of| of.field("property").or(of.field("attribute")));
                    let to = of.and_then(|of| of.field("object"));
                    let given = node.field("arguments").map(|n| n.named_without(NO_CODE));
                    let puts = PUTS.contains(&text(method).as_str());
                    let to = to.map(without_js_types);
                    let to = to.filter(|to| puts && (to.is(&["identifier"]) || to.is(&FIELDS)));
                    let full = text(of);
                    let is_assign = full == "Object.assign";
                    let first = full.split('.').next().unwrap_or_default();
                    let changes = !["Error", "String", "console"].contains(&first)
                        && !JS_OBJECTS.contains(&first)
                        && !JS_PLAIN.contains(&first);
                    let given = given.unwrap_or_default();
                    let to = match is_assign {
                        true => given.first().copied().map(without_js_types),
                        false => to,
                    };
                    for value in given.into_iter().skip(usize::from(is_assign)) {
                        if let Some(to) = to {
                            // `out.update(rows=query)`
                            let is_named = value.is(&["keyword_argument"]);
                            let of = value.field("value").filter(|_| is_named);
                            assigned.push((to, of.unwrap_or(value), true));
                        }
                        if changes && value.is(&["identifier"]) {
                            passed.push(value);
                        }
                    }
                }
                "for_in_statement" => {
                    let left = node.field("left");
                    let of = bytes(around(node, root));
                    let is_new = node.field("kind").is_some();
                    for name in left.into_iter().filter(|_| is_new).flat_map(names_in) {
                        out.declare(name, of, Kind::Plain);
                    }
                    give(left, node.field("right"), true);
                }
                "assignment"
                | "augmented_assignment"
                | "named_expression"
                | "for_statement"
                | "for_in_clause"
                    if lang == Lang::Python =>
                {
                    let left = node.field("left").or(node.field("name"));
                    let right = node.field("right").or(node.field("value"));
                    let function = around(node, root);
                    let left_name = left.filter(|to| !to.is(&FIELDS));
                    for name in left_name.into_iter().flat_map(names_in) {
                        let has = |all: &[(N, Vec<String>)]| {
                            let mut all = all.iter();
                            all.any(|(of, names)| of.same(function) && names.contains(&name))
                        };
                        // A function around it has the name, with a value of its own.
                        if has(&nonlocals) {
                            continue;
                        }
                        let of = if has(&globals) { root } else { function };
                        out.declare(name, bytes(of), Kind::Plain);
                    }
                    let is_part = node.is(&["for_statement", "for_in_clause"]);
                    give(left, right, is_part);
                }
                "as_pattern" => {
                    let to = node.field("alias");
                    for name in to.into_iter().flat_map(names_in) {
                        out.declare(name, bytes(around(node, root)), Kind::Unknown);
                    }
                }
                "catch_clause" => {
                    for name in node.field("parameter").into_iter().flat_map(names_in) {
                        out.declare(name, bytes(node), Kind::Unknown);
                    }
                }
                "return_statement" => {
                    let value = node.named_without(NO_CODE).first().copied();
                    let of = around(node, root).start();
                    out.returned.extend(value.map(|value| (of, value)));
                }
                _ if node.is(&CLASSES) && node.field("body").is_some() => {
                    let known = out.classes.entry(text(node.field("name")));
                    known
                        .and_modify(|known| *known = None)
                        .or_insert(Some(node));
                    let mut gives = gives.borrow_mut();
                    gives.entry((at, node.start())).or_default();
                }
                "yield" | "yield_expression" => {
                    gives
                        .borrow_mut()
                        .insert((at, around(node, root).start()), Kind::Later);
                }
                _ if node.is(&FUNCTIONS) && !node.same(root) => {
                    out.function(lang, node, data.iter().any(|of| of.same(node)));
                    let is_async = node.children().iter().any(|n| n.is(&["async"]));
                    let kind = match lang {
                        _ if !is_async => Kind::Plain,
                        // Its code starts with the `await`.
                        Lang::Python => Kind::Later,
                        _ => Kind::Unknown,
                    };
                    let mut gives = gives.borrow_mut();
                    let known = gives.entry((at, node.start())).or_default();
                    *known = kind.max(*known);
                }
                _ => {}
            }
        }
        for (to, value, is_part) in assigned {
            out.give(to, value, is_part);
        }
        // The function can put something into the object that it gets.
        for value in passed.into_iter().filter(|_| lang == Lang::JavaScript) {
            if let Some((of, _)) = out.scope(&value.text(), value) {
                out.declare(value.text(), of, Kind::Unknown);
            }
        }
        out
    }

    fn function(&mut self, lang: Lang, node: N<'a>, is_data: bool) {
        let all = node.field("parameters").or(node.field("parameter"));
        let parameters = match all {
            Some(all) if all.is(&["formal_parameters", "lambda_parameters", "parameters"]) => {
                all.named_without(NO_CODE)
            }
            all => all.into_iter().collect(),
        };
        for (at, parameter) in parameters.into_iter().enumerate() {
            let kind = match at == 0 && is_data {
                true => Kind::Plain,
                false => Kind::Unknown,
            };
            for name in names_in(parameter) {
                self.declare(name, bytes(node), kind);
            }
            let name = parameter.named_without(NO_CODE).first().copied();
            let name = name.filter(|name| name.is(&["identifier"]));
            let of = text(parameter.field("type"));
            let is_typed = !of.is_empty() && of.split('|').all(is_python_type);
            if let Some(name) = name.filter(|_| lang == Lang::Python && is_typed) {
                self.typed.insert((name.text(), bytes(node)));
            }
        }
        let body = node.field("body");
        if let Some(body) = body.filter(|body| !body.is(&["block", "statement_block"])) {
            self.returned.push((node.start(), body));
        }
        let in_class = || {
            let up = node.parent().and_then(N::parent);
            up.is_some_and(|up| up.is(&["class_definition"]))
        };
        if lang == Lang::Python && node.is(&["function_definition"]) && !in_class() {
            let known = self.functions.entry(text(node.field("name")));
            known
                .and_modify(|known| *known = None)
                .or_insert(Some(node));
        }
    }

    fn declare(&mut self, name: String, of: Bytes, kind: Kind) {
        self.put(format!("{name}."), of, kind);
        self.put(name, of, kind);
    }

    fn put(&mut self, name: String, of: Bytes, kind: Kind) {
        let all = self.names.entry(name).or_default();
        match all.binary_search_by_key(&place(of), |(known, _)| place(*known)) {
            Ok(at) => all[at].1 = kind.max(all[at].1),
            Err(at) => all.insert(at, (of, kind)),
        }
    }

    /// The object that a field of the class is in has this value.
    fn hold(&mut self, node: N<'a>, value: N<'a>) {
        let class = class_of(node).map(N::start);
        self.returned.extend(class.map(|class| (class, value)));
    }

    /// `box.rows = query`: `box` has the value too.
    fn give_to_field(&mut self, to: N<'a>, value: N<'a>, is_part: bool) {
        let Some(of) = base(to) else { return };
        let around = self.of_base(of);
        let is_short = |of: N| of.end() - of.start() <= LONGEST;
        let mut names = Vec::new();
        if is_short(to) {
            names.push(to.text());
            match value.is(&PARTS) {
                true => self.give_parts(&to.text(), around, value),
                false => names.push(format!("{}.", to.text())),
            }
        }
        for name in &names {
            self.put(name.clone(), around, Kind::Plain);
        }
        if is_self(of) {
            // `this.id = id` of the constructor: the arguments of the call say what it is.
            let mut up = Some(to);
            while let Some(at) = up.filter(|at| !at.is(&FUNCTIONS)) {
                up = at.parent();
            }
            let makes = up.filter(|up| {
                ["__init__", "constructor"].contains(&text(up.field("name")).as_str())
            });
            let given = makes.and_then(|up| up.field("parameters")).map(names_in);
            let is_given = given.is_some_and(|given| given.contains(&value.text()));
            if !(value.is(&["identifier"]) && is_given) {
                self.hold(to, value);
            }
        }
        let mut up = under(to);
        while let Some(of) = up.filter(|of| !is_self(*of)) {
            if is_short(of) || of.is(&["identifier"]) {
                names.push(of.text());
            }
            up = under(of);
        }
        // A name that the file does not declare, as an import, gets nothing: see `follow_once`.
        self.given.extend(names.into_iter().map(|name| Given {
            name,
            around,
            value,
            is_part,
        }));
    }

    /// `const box = { rows: query }` gives `box.rows` a value.
    fn give_parts(&mut self, name: &str, around: Bytes, value: N<'a>) {
        for field in value.named().into_iter().filter(|_| value.is(&["object"])) {
            let (key, of) = match field.kind() {
                "pair" => (field.field("key"), field.field("value")),
                "shorthand_property_identifier" => (Some(field), Some(field)),
                _ => continue,
            };
            if let (Some(key), Some(value)) = (key, of) {
                self.give_field(around, format!("{name}.{}", key.text()), value);
            }
        }
    }

    /// The function that declares the first name of a field.
    fn of_base(&self, of: N) -> Bytes {
        let of = Some(of).filter(|of| !is_self(*of));
        let scope = of.and_then(|of| self.scope(&of.text(), of));
        scope.map_or(self.file, |(around, _)| around)
    }

    /// What a field holds, when the code gives it a value; and what the object around it is.
    fn field(&self, node: N) -> Option<Kind> {
        let around = self.of_base(base(node)?);
        let of = |name: &str| {
            let all = self.names.get(name)?;
            let at = all.binary_search_by_key(&place(around), |(known, _)| place(*known));
            at.ok().map(|at| all[at].1)
        };
        let mut kind = of(&node.text())?;
        let mut up = under(node);
        while let Some(object) = up {
            kind = kind.max(of(&format!("{}.", object.text())).unwrap_or_default());
            up = under(object);
        }
        Some(kind)
    }

    fn give(&mut self, to: N<'a>, value: N<'a>, is_part: bool) {
        let value = without_js_types(value);
        if to.is(&FIELDS) {
            return self.give_to_field(to, value, is_part);
        }
        let is_name = to.is(&["identifier"]);
        for name in names_in(to) {
            let around = self.scope(&name, to).map_or(self.file, |(of, _)| of);
            self.declare(name.clone(), around, Kind::Plain);
            let is_part = is_part || !is_name;
            if is_name {
                self.give_parts(&name, around, value);
            }
            let of = format!("{name}.");
            let of = (is_part || !value.is(&PARTS)).then_some(of);
            self.given
                .extend(of.into_iter().chain([name]).map(|name| Given {
                    name,
                    around,
                    value,
                    is_part,
                }));
        }
    }

    /// The name is a parameter with a type of Python, and nothing gives it another value.
    fn is_typed(&self, of: N) -> bool {
        let name = of.text();
        let Some((around, _)) = self.scope(&name, of).filter(|_| of.is(&["identifier"])) else {
            return false;
        };
        let is_it = |given: &Given| given.name == name && given.around == around;
        !self.given.iter().any(is_it) && self.typed.contains(&(name.clone(), around))
    }

    fn give_field(&mut self, around: Bytes, name: String, value: N<'a>) {
        self.put(name.clone(), around, Kind::Plain);
        self.given.push(Given {
            name,
            around,
            value,
            is_part: false,
        });
    }

    /// The function nearest to the node that declares the name, and what the name holds there.
    fn scope(&self, name: &str, node: N) -> Option<(Bytes, Kind)> {
        let all = self.names.get(name)?;
        let before = all.partition_point(|((first, _), _)| *first <= node.start());
        let mut all = all[..before].iter().rev();
        all.find(|(of, _)| is_in(node, *of)).copied()
    }

    fn kind(&self, name: &str, node: N) -> Option<Kind> {
        self.scope(name, node).map(|(_, kind)| kind)
    }
}

impl<'a> File<'_, 'a> {
    /// Reads each value one time. Whether one of them is another than before.
    fn follow_once(&mut self) -> bool {
        let mut changed = false;
        for at in 0..self.origins.given.len() {
            let given = &self.origins.given[at];
            let (kind, around) = (self.kind_of(given.value), given.around);
            let kind = match given.is_part {
                true => kind.max(Kind::Unknown),
                false => kind,
            };
            let name = given.name.clone();
            let known = self.origins.names.get_mut(&name);
            let known = known.into_iter().flatten();
            for (_, known) in known.filter(|(of, _)| *of == around) {
                changed |= *known < kind;
                *known = kind.max(*known);
            }
        }
        for (function, value) in &self.origins.returned {
            let kind = self.kind_of(*value);
            let mut gives = self.gives.borrow_mut();
            let known = gives.entry((self.at, *function)).or_default();
            changed |= *known < kind;
            *known = kind.max(*known);
        }
        changed
    }

    pub(super) fn kind_of(&self, value: N<'a>) -> Kind {
        let depth = self.origins.depth.get();
        // A program made this code.
        if depth > MOST_DEEP {
            return Kind::Later;
        }
        self.origins.depth.set(depth + 1);
        let kind = self.kind_in(value);
        self.origins.depth.set(depth);
        kind
    }

    fn kind_in(&self, value: N<'a>) -> Kind {
        let most = |all: Vec<N<'a>>| {
            let kinds = all.into_iter().map(|one| self.kind_of(one));
            kinds.max().unwrap_or_default()
        };
        let operator = || text(value.field("operator"));
        match value.kind() {
            "identifier" | "shorthand_property_identifier" | "undefined" => {
                let name = value.text();
                let is_function =
                    || self.fixed.contains_key(&name) || self.origins.functions.contains_key(&name);
                match self.origins.kind(&name, value) {
                    Some(kind) => kind,
                    None if name == "undefined" || is_function() => Kind::Plain,
                    None => Kind::Unknown,
                }
            }
            "attribute" | "member_expression" | "subscript" | "subscript_expression" => {
                let is_short = value.end() - value.start() <= LONGEST;
                let of_field = is_short.then(|| self.origins.field(value)).flatten();
                let of = || under(value).map_or(Kind::Unknown, |of| self.kind_of(of));
                of_field.unwrap_or_else(of)
            }
            "call" | "call_expression" | "new_expression" => self.kind_of_call(value),
            "await" | "await_expression" => Kind::Unknown,
            "generator_expression" => Kind::Later,
            "as_expression"
            | "non_null_expression"
            | "parenthesized_expression"
            | "satisfies_expression"
            | "spread_element"
            | "list_splat"
            | "dictionary_splat" => {
                let of = value.named_without(NO_CODE).first().copied();
                of.map_or(Kind::Plain, |of| self.kind_of(of))
            }
            "ternary_expression" => {
                let of = ["consequence", "alternative"].map(|name| value.field(name));
                most(of.into_iter().flatten().collect())
            }
            "conditional_expression" => {
                let all = value.named_without(NO_CODE);
                let sides = all.into_iter().enumerate().filter(|(at, _)| *at != 1);
                most(sides.map(|(_, one)| one).collect())
            }
            "binary_expression" if !["&&", "||", "??"].contains(&operator().as_str()) => {
                Kind::Plain
            }
            "assignment_expression" => value
                .field("right")
                .map_or(Kind::Unknown, |of| self.kind_of(of)),
            "pair" => {
                let of = value.field("value");
                of.map_or(Kind::Unknown, |of| self.kind_of(of))
            }
            "dictionary_comprehension" | "list_comprehension" | "set_comprehension" => {
                let of = value.field("body");
                of.map_or(Kind::Unknown, |of| self.kind_of(of))
            }
            "array" | "binary_expression" | "binary_operator" | "boolean_operator"
            | "dictionary" | "expression_list" | "list" | "object" | "set" | "tuple" => {
                most(value.named_without(NO_CODE))
            }
            "sequence_expression" => {
                let last = value.named_without(NO_CODE).last().copied();
                last.map_or(Kind::Unknown, |of| self.kind_of(of))
            }
            _ if value.is(&PLAIN) => Kind::Plain,
            _ => Kind::Unknown,
        }
    }

    fn kind_of_call(&self, call: N<'a>) -> Kind {
        let id = call.node.id();
        let known = self.origins.calls.borrow().get(&id).cloned();
        let called = known.unwrap_or_else(|| {
            let called = Rc::new(match self.lang {
                Lang::Python => self.python_called(call),
                _ => self.js_called(call),
            });
            self.origins.calls.borrow_mut().insert(id, called.clone());
            called
        });
        let given = || {
            let given = call
                .field("arguments")
                .map(|n| match n.is(&["generator_expression"]) {
                    true => vec![n],
                    false => n.named_without(NO_CODE),
                });
            let given = given.unwrap_or_default().into_iter();
            given.map(|one| match one.is(&["keyword_argument"]) {
                true => (true, one.field("value").unwrap_or(one)),
                false => (false, one),
            })
        };
        let of_arguments = || {
            let is_later = given().map(|(_, one)| self.kind_of(one)).max() == Some(Kind::Later);
            is_later.then_some(Kind::Later)
        };
        match &*called {
            Called::Plain => Kind::Plain,
            Called::Unknown => Kind::Unknown,
            Called::OfArguments => of_arguments().unwrap_or(Kind::Plain),
            Called::OfParts => {
                let of = given().map(|(is_named, one)| match one.kind() {
                    "generator_expression" => {
                        let of = one.field("body");
                        of.map_or(Kind::Unknown, |of| self.kind_of(of))
                    }
                    "dictionary_comprehension"
                    | "dictionary_splat"
                    | "list_comprehension"
                    | "set_comprehension" => self.kind_of(one),
                    _ if is_named || one.is(&PARTS) => self.kind_of(one),
                    _ => Kind::Plain,
                });
                of.max().unwrap_or_default()
            }
            Called::OfText(of) => match self.kind_of(*of) {
                Kind::Later => Kind::Later,
                _ => Kind::Plain,
            },
            Called::New(all, kind) => {
                let gives = self.gives.borrow();
                let all = all.iter().map(|at| gives.get(at).copied());
                let all = all.map(|kind| kind.unwrap_or(Kind::Unknown));
                let kind = all.max().unwrap_or(Kind::Unknown).max(*kind);
                drop(gives);
                of_arguments().unwrap_or(kind)
            }
            Called::OfValue(of) => self.kind_of(*of).max(Kind::Unknown),
            Called::OfPlain(of) => match self.kind_of(*of) {
                Kind::Plain => Kind::Plain,
                Kind::Unknown if self.origins.is_typed(*of) => Kind::Unknown,
                _ => Kind::Later,
            },
            Called::Own(all) => {
                let gives = self.gives.borrow();
                // With no function that the scan read, nothing is known.
                let all = all.iter().map(|at| gives.get(at).copied());
                let kind = all.map(|kind| kind.unwrap_or(Kind::Later)).max();
                let kind = kind.unwrap_or(Kind::Later);
                drop(gives);
                match kind {
                    Kind::Unknown => of_arguments().unwrap_or(kind),
                    kind => kind,
                }
            }
            Called::Later => Kind::Later,
        }
    }

    fn js_called(&self, call: N<'a>) -> Called<'a> {
        if is_in_awaited_call(call) {
            return Called::Unknown;
        }
        match self.js_call(call) {
            Does::Value => return Called::Plain,
            Does::Itself | Does::Operation => return Called::Unknown,
            Does::Own(all) => {
                let all = all.into_iter().map(|one| (one.at.0, one.at.1.start()));
                return Called::Own(all.collect());
            }
            Does::Unknown => {}
        }
        let of = call.field("function").or(call.field("constructor"));
        let Some(of) = of.map(without_js_types) else {
            return Called::Later;
        };
        let node_module = |name: N<'a>| {
            let path = self.uses.get(&name.text())?;
            let (module, function) = path.split_once(' ')?;
            let module = module.strip_prefix("node:").unwrap_or(module);
            let is_plain = NODE_MODULES.contains(&module);
            Some(is_plain || module == "fs" && function.ends_with("Sync"))
        };
        match of.kind() {
            "await_expression" => Called::Unknown,
            "identifier" => {
                let name = of.text();
                let is_js = JS_PLAIN.contains(&name.as_str()) && self.is_global(&name);
                // The client starts nothing later: `ask(iii, input.id)`.
                let is_client = self.path_of(of).as_deref() == Some("iii-sdk registerWorker");
                let is_new = call.is(&["new_expression"]);
                let given = call.field("arguments").map(|n| n.named_without(NO_CODE));
                let given = given.unwrap_or_default().first().copied();
                let module = unquote(given).filter(|_| name == "require" && self.is_global(&name));
                let module = module.unwrap_or_default();
                let module = module.strip_prefix("node:").unwrap_or(&module);
                if node_module(of) == Some(true) || NODE_MODULES.contains(&module) {
                    Called::Plain
                } else if is_client {
                    Called::Unknown
                } else if is_js {
                    Called::OfArguments
                } else {
                    let class = is_new.then(|| self.class(&name)).flatten();
                    class.unwrap_or(Called::Later)
                }
            }
            "member_expression" => {
                let method = text(of.field("property"));
                let Some(object) = of.field("object").map(without_js_types) else {
                    return Called::Later;
                };
                let name = object.text();
                let is_import = object.is(&["identifier"]) && self.uses.0.contains_key(&name);
                let is_fs = || {
                    let path = self.uses.get(&name).unwrap_or_default();
                    let path = path.strip_prefix("node:").unwrap_or(path);
                    path.starts_with("fs ") && method.ends_with("Sync")
                };
                let has_function = || {
                    let given = call.field("arguments").map(|n| n.named_without(NO_CODE));
                    let first = given.unwrap_or_default().first().copied();
                    first.is_some_and(|of| of.is(&["arrow_function", "function_expression"]))
                };
                let method = method.as_str();
                let is_js = JS_OBJECTS.contains(&name.as_str()) && self.is_global(&name);
                let is_module = is_import && (node_module(object) == Some(true) || is_fs());
                let is_of_array = JS_ARRAY_METHODS.contains(&method)
                    || JS_EACH_METHODS.contains(&method) && has_function();
                if is_js && !method.ends_with("Async") {
                    Called::OfArguments
                } else if is_module {
                    Called::Plain
                } else if is_import && !self.is_own_import(&name) {
                    Called::Later
                } else if method == "split" {
                    Called::OfText(object)
                } else if JS_TEXT_METHODS.contains(&method) {
                    Called::Plain
                } else if object.is(&["this"]) {
                    self.own_method(call, method)
                } else if is_of_array && !is_import && !is_js {
                    Called::OfValue(object)
                } else {
                    Called::Later
                }
            }
            _ => Called::Later,
        }
    }

    /// The import is of another file of the worker.
    fn is_own_import(&self, name: &str) -> bool {
        let path = self.uses.get(name).unwrap_or_default();
        match self.lang {
            Lang::Python => {
                let (module, _) = path.rsplit_once('.').unwrap_or((path, ""));
                path.starts_with('.') || self.python_file(module).is_some()
            }
            _ => path.starts_with("./") || path.starts_with("../"),
        }
    }

    /// `new Page(..)`, `Page(..)` of a class of the worker.
    fn class(&self, name: &str) -> Option<Called<'a>> {
        let mut kind = Kind::Plain;
        let mut all = Vec::new();
        let mut names = vec![name.to_string()];
        while let Some(name) = names.pop() {
            match self.origins.classes.get(&name) {
                Some(Some(class)) => {
                    let of = (self.at, class.start());
                    if !all.contains(&of) {
                        all.push(of);
                        names.extend(classes_under(*class));
                    }
                }
                // Two of one name, or of another file.
                Some(None) => kind = Kind::Unknown,
                None if all.is_empty() => {
                    let of = self.uses.get(&name).is_some() && self.is_own_import(&name);
                    return of.then_some(Called::New(vec![], Kind::Unknown));
                }
                None if name.ends_with("Error") || name.ends_with("Exception") => {}
                None if name == "object" => {}
                None => kind = Kind::Unknown,
            }
        }
        Some(Called::New(all, kind))
    }

    /// `this.load()`, `self.load()`.
    fn own_method(&self, call: N<'a>, name: &str) -> Called<'a> {
        let mut up = call.parent();
        while let Some(of) = up.filter(|of| !of.is(&["class_body", "class_definition"])) {
            up = of.parent();
        }
        let methods = ["function_definition", "method_definition"];
        let all = up.into_iter().flat_map(N::walk);
        let mut all = all.filter(|n| n.is(&methods) && text(n.field("name")) == name);
        match (all.next(), all.next()) {
            (Some(one), None) => Called::Own(vec![(self.at, one.start())]),
            _ => Called::Later,
        }
    }

    fn python_called(&self, call: N<'a>) -> Called<'a> {
        let Some(of) = call.field("function") else {
            return Called::Later;
        };
        let full = of.text();
        let root = full.split('.').next().unwrap_or_default();
        // `from datetime import datetime`: the path of the name.
        let path = self.uses.get(root).map(|path| {
            let rest = &full[root.len()..];
            format!("{path}{rest}")
        });
        let module = path.as_deref().unwrap_or_default();
        let is_plain = PYTHON_MODULES.contains(&module.split('.').next().unwrap_or_default())
            || PYTHON_PATHS.iter().any(|of| module.starts_with(of));
        if of.is(&["identifier"]) {
            let is_local = self.origins.kind(&full, of).is_some();
            return match self.origins.functions.get(&full) {
                _ if is_local => Called::Later,
                Some(Some(one)) => Called::Own(vec![(self.at, one.start())]),
                Some(None) => Called::Later,
                None if is_plain => Called::Plain,
                None if self.origins.classes.contains_key(&full) => {
                    self.class(&full).unwrap_or(Called::Later)
                }
                None if path.is_some() => self.python_exported(module),
                None if PYTHON_PARTS.contains(&full.as_str()) => Called::OfParts,
                None if PYTHON_PLAIN.contains(&full.as_str()) => Called::Plain,
                None => Called::Later,
            };
        }
        let method = text(of.field("attribute"));
        let Some(object) = of.field("object") else {
            return Called::Later;
        };
        let has_arguments = || {
            let given = call.field("arguments").map(|n| n.named_without(NO_CODE));
            !given.unwrap_or_default().is_empty()
        };
        let method = method.as_str();
        let reads_all = ["items", "keys", "values"].contains(&method);
        let is_of_value = PYTHON_VALUE_METHODS.contains(&method) && !(reads_all && has_arguments());
        let is_import = object.is(&["identifier"]) && path.is_some();
        if is_plain {
            Called::Plain
        } else if is_import && !self.is_own_import(root) {
            Called::Later
        } else if ["rsplit", "split"].contains(&method) {
            Called::OfText(object)
        } else if PYTHON_TEXT_METHODS.contains(&method) {
            Called::Plain
        } else if path.is_some() {
            Called::Later
        } else if object.text() == "self" {
            self.own_method(call, method)
        } else if is_of_value {
            Called::OfPlain(object)
        } else {
            Called::Later
        }
    }

    /// The function of another file of the worker: `from .store import make_id`.
    fn python_exported(&self, path: &str) -> Called<'a> {
        let (module, name) = path.rsplit_once('.').unwrap_or(("", path));
        let Some(at) = self.python_file(module) else {
            return Called::Later;
        };
        let all = self.scanner.roots[at].named().into_iter();
        let all = all.map(|node| node.field("definition").unwrap_or(node));
        let mut all = all.filter(|node| {
            let kinds = ["class_definition", "function_definition"];
            node.is(&kinds) && text(node.field("name")) == name
        });
        match (all.next(), all.next()) {
            (Some(one), None) if one.is(&["class_definition"]) => {
                let is_open = classes_under(one).iter().any(|name| name != "object");
                let kind = if is_open { Kind::Unknown } else { Kind::Plain };
                Called::New(vec![(at, one.start())], kind)
            }
            (Some(one), None) => Called::Own(vec![(at, one.start())]),
            _ => Called::Later,
        }
    }

    /// The file of the module, when only one has its name.
    fn python_file(&self, module: &str) -> Option<usize> {
        let stem = last_part(module, ".");
        let files = 0..self.scanner.roots.len();
        let mut found = files.filter(|at| {
            let file = self.scanner.name(*at);
            let file = file.strip_suffix(".py").unwrap_or_default();
            let file = file.strip_suffix("/__init__").unwrap_or(file);
            !stem.is_empty() && last_part(file, "/") == stem
        });
        match (found.next(), found.next()) {
            (Some(at), None) => Some(at),
            _ => None,
        }
    }

    /// The place of the node gives the value on, or can start it: not `query === null`, not
    /// `` `${query}` ``, and not the receiver of a call, which is a call by itself.
    pub(super) fn js_gives_on(&self, node: N<'a>) -> bool {
        self.kind_of(node) == Kind::Later && self.js_place_gives_on(node)
    }

    fn js_place_gives_on(&self, node: N<'a>) -> bool {
        let mut at = node;
        // All the places on the way up have the same answer. The parts of a long expression read it.
        let mut on_the_way = Vec::new();
        let gives_on = loop {
            let known = self.origins.places.borrow().get(&at.node.id()).copied();
            if let Some(known) = known {
                break known;
            }
            on_the_way.push(at.node.id());
            let Some(up) = at.parent() else {
                break false;
            };
            let is = |name: &str| up.field(name).is_some_and(|of| of.same(at));
            match up.kind() {
                "array"
                | "as_expression"
                | "non_null_expression"
                | "object"
                | "parenthesized_expression"
                | "satisfies_expression"
                | "sequence_expression"
                | "spread_element" => {}
                "pair" if is("value") => {}
                "ternary_expression" if !is("condition") => {}
                "binary_expression" => {
                    let operator = text(up.field("operator"));
                    if !["&&", "||", "??"].contains(&operator.as_str()) {
                        break false;
                    }
                }
                "arguments" => {
                    let does = up.parent().map(|call| self.js_call(call));
                    break !matches!(does, Some(Does::Value));
                }
                "variable_declarator" => break is("value"),
                "assignment_expression"
                | "augmented_assignment_expression"
                | "for_in_statement" => break is("right"),
                "arrow_function" => break is("body"),
                "await_expression" if is_awaited_call(up) => break false,
                "await_expression" | "return_statement" | "throw_statement"
                | "yield_expression" => {
                    break true;
                }
                _ => break false,
            }
            at = up;
        };
        let all = on_the_way.into_iter().map(|id| (id, gives_on));
        self.origins.places.borrow_mut().extend(all);
        gives_on
    }

    /// The same for Python, where `if rows`, `f"{rows}"` and `rows.first` run code of the library too.
    pub(super) fn python_gives_on(&self, node: N<'a>) -> bool {
        if self.kind_of(node) != Kind::Later {
            return false;
        }
        let Some(up) = node.parent() else {
            return false;
        };
        let is = |of: N, name: &str, at: N| of.field(name).is_some_and(|of| of.same(at));
        match up.kind() {
            // The call is a risk by itself.
            "attribute" => {
                let call = up.parent().filter(|n| n.is(&["call"]));
                is(up, "object", node) && !call.is_some_and(|call| is(call, "function", up))
            }
            "assignment" | "augmented_assignment" | "for_in_clause" | "for_statement" => {
                is(up, "right", node)
            }
            "comparison_operator" => {
                let is_same = |n: &N| n.is(&["is", "is not"]);
                !up.children().iter().any(is_same)
            }
            "keyword_argument" | "named_expression" | "pair" => is(up, "value", node),
            "call" | "expression_statement" => false,
            _ => true,
        }
    }

    /// The values that an earlier line can have made, and that start when somebody waits for them.
    pub(super) fn kept(&self, value: N<'a>) -> Vec<N<'a>> {
        let mut out = Vec::new();
        let mut parts = vec![value];
        while let Some(part) = parts.pop() {
            let part = without_js_types(part);
            let operator = || text(part.field("operator"));
            let mut all = part.named_without(NO_CODE);
            match part.kind() {
                "attribute"
                | "identifier"
                | "member_expression"
                | "subscript"
                | "subscript_expression" => {
                    if self.kind_of(part) != Kind::Plain {
                        out.push(part);
                    }
                    continue;
                }
                // The condition is no value of it.
                "conditional_expression" if all.len() == 3 => drop(all.remove(1)),
                "ternary_expression" if all.len() == 3 => drop(all.remove(0)),
                "binary_expression" if ["&&", "||", "??"].contains(&operator().as_str()) => {}
                "boolean_operator" | "sequence_expression" => {}
                _ => continue,
            }
            parts.extend(all.into_iter().rev());
        }
        out
    }

    /// The ones on another line than `node`, but for the ones that are a risk by themselves.
    pub(super) fn kept_on_later_lines(&self, node: N<'a>, value: Option<N<'a>>) -> Vec<N<'a>> {
        let mut all = value.map(|value| self.kept(value)).unwrap_or_default();
        let is_later = |one: N<'a>| self.kind_of(one) == Kind::Later;
        all.retain(|one| one.first_line() != node.first_line() && !is_later(*one));
        all
    }
}
