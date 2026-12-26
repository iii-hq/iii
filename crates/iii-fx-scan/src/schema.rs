// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The JSON Schema of the request and of the response of a TypeScript handler,
//! from its plain types: the type of its first parameter, and its return type.
//!
//! ```text
//! type OrderId = string & { readonly brand: 'OrderId' }
//! type GetOrder = { id: OrderId }
//! fn(async function get(p: GetOrder): Promise<Order | null> { .. })
//!
//! request   {"$defs": {"OrderId": {"type": "string"}},
//!            "properties": {"id": {"$ref": "#/$defs/OrderId"}}, "required": ["id"], "type": "object"}
//! response  {"$defs": {"Order": {..}, "OrderId": {..}}, "anyOf": [{"$ref": "#/$defs/Order"}, {"type": "null"}]}
//! ```
//!
//! The types that it reads:
//!
//! ```text
//! string, number, boolean            {"type": "string"}, ...
//! any, unknown                       {}
//! null                               {"type": "null"}
//! 'a', 1, -1.5, true                 {"const": "a"}, ...
//! A | B                              {"anyOf": [A, B]}; only literals and null: {"enum": [...]}
//! undefined, void                    no value: dropped from a union, a property that can be absent
//! { a: A; b?: B; readonly c: C }     {"type": "object", "properties": {..}, "required": ["a", "c"]}
//! { [key: string]: A }               "additionalProperties": A
//! interface X { .. }                 as an object type
//! T[], Array<T>, ReadonlyArray<T>    {"type": "array", "items": T}
//! [A, B?]                            {"type": "array", "prefixItems": [A, B], "minItems": 1, "maxItems": 2}
//! Record<string, T>                  {"type": "object", "additionalProperties": T}
//! string & { readonly brand: 'X' }   the primitive: {"type": "string"}
//! Promise<T>, the result only        T
//! X, a type alias or an interface    {"$ref": "#/$defs/X"}; the type at the top is written in place
//! ```
//!
//! A name is found in the scopes around it, then in a relative import of
//! the worker (`import type { X } from './x'`). Any other type gives no
//! schema and a warning with the type and its line, never an ERROR.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value as Json};

use crate::lang::{Lang, string_value};
use crate::source::Source;
use crate::tree::{N, squeeze, text, unquote};

/// What the types of a handler give for its request or its response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Derived {
    /// The JSON Schema of the type.
    Schema(Json),
    /// The check does not read the type: the warning, with the type and its line.
    Unread(String),
}

/// The schemas that the TypeScript types of a function's handler give. None:
/// the handler states no type for it (no annotation, `void`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schemas {
    pub request: Option<Derived>,
    pub response: Option<Derived>,
}

/// The longest import chain that a name is followed through.
const HOPS: usize = 8;
/// The deepest type that is read.
const DEPTH: usize = 64;
/// The longest type text in a warning.
const SHOWN: usize = 60;

/// A type that the check does not read: where it is, and what it is.
struct Unread<'a> {
    file: usize,
    node: N<'a>,
    why: &'static str,
}

type Read<'a, T> = Result<T, Unread<'a>>;

fn unread<'a, T>(file: usize, node: N<'a>, why: &'static str) -> Read<'a, T> {
    Err(Unread { file, node, why })
}

/// A type that is read: its schema (None: only `undefined` or `void`), and
/// whether its value can be absent.
struct Out {
    schema: Option<Json>,
    absent: bool,
}

impl Out {
    fn of(schema: Json) -> Out {
        Out {
            schema: Some(schema),
            absent: false,
        }
    }
}

fn object(pairs: impl IntoIterator<Item = (&'static str, Json)>) -> Json {
    Json::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn kind(name: &str) -> Json {
    object([("type", Json::from(name))])
}

/// The node in parentheses, or the node.
fn unwrapped(node: N) -> N {
    inner(node, &["parenthesized_type", "type_annotation"])
}

/// The node inside the wrappers of these kinds. A loop: the count of
/// wrappers does not grow the stack.
fn inner<'a>(mut node: N<'a>, wrappers: &[&str]) -> N<'a> {
    while node.is(wrappers)
        && let Some(&inner) = node.named_without(&["comment"]).first()
    {
        node = inner;
    }
    node
}

/// The type of a `type_annotation` field.
fn annotation<'a>(node: N<'a>, field: &str) -> Option<N<'a>> {
    node.field(field).map(unwrapped)
}

/// The statements of a scope, with the declaration of each `export`.
fn statements(scope: N) -> Vec<N> {
    scope
        .named()
        .into_iter()
        .map(|statement| match statement.kind() {
            "export_statement" => statement.field("declaration").unwrap_or(statement),
            _ => statement,
        })
        .collect()
}

/// An expression without its parentheses, `as`, `satisfies` and `!`.
fn bare(node: N) -> N {
    inner(
        node,
        &[
            "parenthesized_expression",
            "as_expression",
            "satisfies_expression",
            "non_null_expression",
        ],
    )
}

/// The function of a handler expression: `async (p: In) => ..`, `function f() {}`,
/// or the declaration that the handler of an `fn` definition names.
fn function_of(node: N) -> Option<N> {
    let node = bare(node);
    node.is(&[
        "arrow_function",
        "function_expression",
        "function",
        "function_declaration",
    ])
    .then_some(node)
}

/// A decimal number literal, with a fraction and an exponent: not `0x10`, `0o7`, `0b1`, `10n`.
/// Its value is the one of JavaScript: the nearest double, an integer when it is one.
/// The largest integer that a JavaScript number holds exactly.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn number(text: &str) -> Option<Number> {
    let value = text.replace('_', "").parse::<f64>().ok()?;
    // Below 2^63, an integer double is an exact `i64`.
    if value.fract() == 0.0 && value.abs() < 9_223_372_036_854_775_808.0 {
        return Some((value as i64).into());
    }
    Number::from_f64(value)
}

/// The TypeScript files of a worker, by their path in the worker folder.
pub(crate) struct Modules<'a> {
    files: &'a [Source],
    roots: Vec<N<'a>>,
    by_name: HashMap<&'a str, usize>,
}

impl<'a> Modules<'a> {
    pub(crate) fn new(files: &'a [Source]) -> Self {
        Modules {
            files,
            roots: files
                .iter()
                .map(|src| N::new(src.root(), &src.code))
                .collect(),
            by_name: files
                .iter()
                .enumerate()
                .map(|(at, src)| (src.name.as_str(), at))
                .collect(),
        }
    }

    /// The schemas of each function site: (function id, file, handler
    /// expression), in the order of the source. The first site of an id
    /// with a type counts. A `fn(handler)` site is one more site. A
    /// JavaScript file has no types: its handlers give none.
    pub(crate) fn schemas(&self, sites: &[(String, usize, N<'a>)]) -> BTreeMap<String, Schemas> {
        let mut out = BTreeMap::new();
        for (id, file, handler) in sites {
            if out.contains_key(id) {
                continue;
            }
            let schemas = self.of_handler(id, *file, *handler);
            if schemas.request.is_some() || schemas.response.is_some() {
                out.insert(id.clone(), schemas);
            }
        }
        out
    }

    /// The schemas of the handler at `node`: a function, or the name of one.
    pub(crate) fn of_handler(&self, id: &str, file: usize, node: N<'a>) -> Schemas {
        let node = bare(node);
        let found = match node.kind() {
            "identifier" => self.find_function(file, node, &node.text(), 0),
            _ => function_of(node).map(|function| (file, function)),
        };
        let Some((file, function)) = found else {
            return Schemas::default();
        };
        let generic = function.field("type_parameters").is_some();
        // `this: T` is not a parameter that a caller gives.
        let first = function.field("parameters").and_then(|params| {
            params
                .named_without(&["comment"])
                .into_iter()
                .find(|param| text(param.field("pattern")) != "this")
        });
        let request = first.and_then(|param| {
            let ty = annotation(param, "type")?;
            let read = match param.field("pattern") {
                Some(pattern) if pattern.kind() == "rest_pattern" => {
                    unread(file, param, "a rest parameter")
                }
                _ => self.root(file, ty, generic, false),
            };
            self.derived(id, "request", read)
        });
        let response = annotation(function, "return_type").and_then(|ty| {
            let read = self.root(file, ty, generic, true);
            self.derived(id, "response", read)
        });
        Schemas { request, response }
    }

    fn root(
        &self,
        file: usize,
        node: N<'a>,
        generic: bool,
        result: bool,
    ) -> Read<'a, Option<Json>> {
        if generic {
            return unread(file, node, "a type of a generic handler");
        }
        Converter::new(self).root(file, node, result)
    }

    fn derived(&self, id: &str, part: &str, read: Read<'a, Option<Json>>) -> Option<Derived> {
        match read {
            Ok(schema) => schema.map(Derived::Schema),
            Err(Unread { file, node, why }) => {
                let mut shown = squeeze(&node.text());
                if shown.chars().count() > SHOWN {
                    shown = shown.chars().take(SHOWN - 3).collect::<String>() + "...";
                }
                Some(Derived::Unread(format!(
                    "{}:{}: {id} has no {part} schema: `{shown}` is {why}",
                    self.files[file].name,
                    node.first_line()
                )))
            }
        }
    }

    /// The file of a relative import: `./x`, `./x.js` and `./x.ts` are `x.ts`.
    fn module(&self, from: usize, spec: &str) -> Option<usize> {
        if !spec.starts_with("./") && !spec.starts_with("../") {
            return None; // a package
        }
        let mut parts: Vec<&str> = self.files[from].name.split('/').collect();
        parts.pop();
        for part in spec.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                part => parts.push(part),
            }
        }
        let base = parts.join("/");
        // As TypeScript finds them: an import names the output, `./types.mjs` of `types.mts`.
        let of = |stem: &str, ends: &[&str]| -> Vec<String> {
            ends.iter().map(|end| format!("{stem}{end}")).collect()
        };
        let candidates = match base.rsplit_once('.') {
            Some((_, "ts" | "tsx" | "mts" | "cts")) => vec![base],
            Some((stem, "js")) => of(stem, &[".ts", ".tsx", ".d.ts"]),
            Some((stem, "jsx")) => of(stem, &[".tsx", ".d.ts"]),
            Some((stem, "mjs")) => of(stem, &[".mts", ".d.mts"]),
            Some((stem, "cjs")) => of(stem, &[".cts", ".d.cts"]),
            _ => of(
                &base,
                &[
                    ".ts",
                    ".tsx",
                    ".d.ts",
                    "/index.ts",
                    "/index.tsx",
                    "/index.d.ts",
                ],
            ),
        };
        candidates
            .iter()
            .find_map(|name| self.by_name.get(name.as_str()).copied())
    }

    /// The module of an imported name, and its name there:
    /// `import { A as B } from './x'` gives `B` as (x.ts, `A`).
    fn imported(&self, file: usize, name: &str) -> Option<(usize, String)> {
        for statement in self.roots[file].named() {
            if statement.kind() != "import_statement" {
                continue;
            }
            let Some(source) = unquote(statement.field("source")) else {
                continue;
            };
            for part in statement.walk() {
                if part.kind() != "import_specifier" {
                    continue;
                }
                let original = text(part.field("name"));
                let local = part.field("alias").map_or(original.clone(), N::text);
                if local == name {
                    return Some((self.module(file, &source)?, original));
                }
            }
        }
        None
    }

    /// The type can be `undefined`: `void`, `undefined`, a union with one of
    /// them, or an alias of one. The converter knows it before it reads the
    /// type, for the references from inside the type. `known` has each alias
    /// already walked, by (file, start, depth): each alias is walked once at
    /// each depth. The depth is in the key: past the depth limit, the walk
    /// stops, and a nearer visit can find more.
    fn absent(
        &self,
        file: usize,
        node: N<'a>,
        depth: usize,
        known: &mut HashMap<(usize, usize, usize), bool>,
    ) -> bool {
        let node = unwrapped(node);
        match node.kind() {
            "predefined_type" => matches!(node.text().as_str(), "void" | "undefined"),
            "literal_type" => node
                .named_without(&["comment"])
                .first()
                .is_some_and(|value| value.kind() == "undefined"),
            "union_type" => {
                let mut members = Vec::new();
                flatten(node, "union_type", &mut members);
                members
                    .into_iter()
                    .any(|member| self.absent(file, member, depth + 1, known))
            }
            "type_identifier" if depth < DEPTH => {
                let Some((at, declaration)) = self.find_type(file, node, &node.text(), 0) else {
                    return false;
                };
                let place = (at, declaration.start(), depth);
                if let Some(&absent) = known.get(&place) {
                    return absent;
                }
                let absent = declaration
                    .field("value")
                    .is_some_and(|value| self.absent(at, value, depth + 1, known));
                known.insert(place, absent);
                absent
            }
            _ => false,
        }
    }

    /// An import of `file` gives the name `name`, from a file of the worker
    /// or not: `import { A as name }`, `import name`, `import * as name`.
    fn imports(&self, file: usize, name: &str) -> bool {
        self.roots[file]
            .named()
            .into_iter()
            .filter(|statement| statement.kind() == "import_statement")
            .flat_map(N::walk)
            .any(|part| {
                let local = match part.kind() {
                    "import_specifier" => part.field("alias").or(part.field("name")),
                    "import_clause" | "namespace_import" => part
                        .named()
                        .into_iter()
                        .find(|child| child.kind() == "identifier"),
                    _ => None,
                };
                text(local) == name
            })
    }

    /// The declaration of the type `name`, seen from `at`: in a scope around
    /// it, then through the imports of its file.
    fn find_type(&self, file: usize, at: N<'a>, name: &str, hops: usize) -> Option<(usize, N<'a>)> {
        let mut scope = Some(at);
        while let Some(s) = scope {
            if s.is(&["program", "statement_block"]) {
                for statement in statements(s) {
                    if statement.is(&TYPE_DECLARATIONS) && text(statement.field("name")) == name {
                        return Some((file, statement));
                    }
                }
            }
            // `function setup<T>()`, `class S<T>`: the name is a type parameter there.
            if let Some(parameter) = s.field("type_parameters").and_then(|parameters| {
                parameters
                    .named()
                    .into_iter()
                    .find(|p| text(p.field("name")) == name)
            }) {
                return Some((file, parameter));
            }
            scope = s.parent();
        }
        if hops >= HOPS {
            return None;
        }
        let (module, original) = self.imported(file, name)?;
        self.find_type(module, self.roots[module], &original, hops + 1)
    }

    /// The function that the name `name` at `at` is: a function declaration,
    /// or a `const` with a function, in a scope around it or in a relative
    /// import. None for a parameter.
    fn find_function(
        &self,
        file: usize,
        at: N<'a>,
        name: &str,
        hops: usize,
    ) -> Option<(usize, N<'a>)> {
        let mut scope = Some(at);
        while let Some(s) = scope {
            if s.is(Lang::JavaScript.function_types()) && binds(s, name) {
                return None;
            }
            if s.is(&["program", "statement_block"]) {
                for statement in statements(s) {
                    if statement.kind() == "function_declaration"
                        && text(statement.field("name")) == name
                    {
                        return Some((file, statement));
                    }
                    if !statement.is(&["lexical_declaration", "variable_declaration"]) {
                        continue;
                    }
                    for declarator in statement.named() {
                        if declarator.kind() == "variable_declarator"
                            && text(declarator.field("name")) == name
                        {
                            return declarator
                                .field("value")
                                .and_then(function_of)
                                .map(|function| (file, function));
                        }
                    }
                }
            }
            scope = s.parent();
        }
        if hops >= HOPS {
            return None;
        }
        let (module, original) = self.imported(file, name)?;
        self.find_function(module, self.roots[module], &original, hops + 1)
    }
}

/// A parameter of `function` binds `name`: `name`, `{ name }`, `{ k: name }`,
/// `[name]`. A name in a default value counts too: no schema is the safe side.
fn binds(function: N, name: &str) -> bool {
    let params = match function.field("parameter") {
        Some(single) => vec![single],
        None => function
            .field("parameters")
            .map(|params| params.named())
            .unwrap_or_default(),
    };
    params.into_iter().any(|param| {
        param.field("pattern").unwrap_or(param).walk().any(|n| {
            n.is(&["identifier", "shorthand_property_identifier_pattern"]) && n.text() == name
        })
    })
}

/// Two declarations or more of the name of `declaration` in its scope:
/// TypeScript merges the interfaces.
fn merged(declaration: N) -> bool {
    let name = text(declaration.field("name"));
    let mut scope = declaration.parent();
    while let Some(s) = scope
        && !s.is(&["program", "statement_block"])
    {
        scope = s.parent();
    }
    scope.is_some_and(|scope| {
        statements(scope)
            .into_iter()
            .filter(|s| s.is(&TYPE_DECLARATIONS) && text(s.field("name")) == name)
            .count()
            > 1
    })
}

/// The declarations that give a type a name.
const TYPE_DECLARATIONS: [&str; 5] = [
    "type_alias_declaration",
    "interface_declaration",
    "enum_declaration",
    "class_declaration",
    "abstract_class_declaration",
];

/// The schema of one type: its `$defs` as it goes.
struct Converter<'m, 'a> {
    modules: &'m Modules<'a>,
    defs: Map<String, Json>,
    /// The declaration of each name of `$defs`, from the start of its read.
    declared: HashMap<String, (usize, usize)>,
    /// The names of `$defs` whose value can be absent, known before the
    /// read of the type: a reference from inside it needs it.
    absent: HashMap<String, bool>,
    /// The names of aliases with no JSON value (`type N = undefined`): no
    /// entry of `$defs`.
    nothing: HashSet<String>,
    depth: usize,
}

impl<'m, 'a> Converter<'m, 'a> {
    fn new(modules: &'m Modules<'a>) -> Self {
        Converter {
            modules,
            defs: Map::new(),
            declared: HashMap::new(),
            absent: HashMap::new(),
            nothing: HashSet::new(),
            depth: 0,
        }
    }

    /// The schema of a request or a response, with its `$defs`. A named type
    /// at the top is written in place. None: `void` or `undefined`.
    fn root(mut self, file: usize, node: N<'a>, result: bool) -> Read<'a, Option<Json>> {
        let mut node = unwrapped(node);
        if result && let Some(inner) = self.promised(file, node) {
            node = inner;
        }
        let out = match node.kind() {
            "type_identifier" => self.named(file, node, true)?,
            _ => self.read(file, node)?,
        };
        let Some(mut schema) = out.schema else {
            return Ok(None);
        };
        if !self.defs.is_empty()
            && let Json::Object(map) = &mut schema
        {
            map.insert("$defs".into(), Json::Object(std::mem::take(&mut self.defs)));
        }
        Ok(Some(schema))
    }

    /// `T` of `Promise<T>`, when `Promise` is the built-in one.
    fn promised(&self, file: usize, node: N<'a>) -> Option<N<'a>> {
        if node.kind() != "generic_type" || text(node.field("name")) != "Promise" {
            return None;
        }
        if self.modules.find_type(file, node, "Promise", 0).is_some()
            || self.modules.imports(file, "Promise")
        {
            return None;
        }
        match arguments(node).as_slice() {
            [inner] => Some(unwrapped(*inner)),
            _ => None,
        }
    }

    fn read(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        self.deeper(file, node, |converter| {
            converter.read_kind(file, unwrapped(node))
        })
    }

    /// One level deeper: a type nested too deep is not read.
    fn deeper(
        &mut self,
        file: usize,
        node: N<'a>,
        read: impl FnOnce(&mut Self) -> Read<'a, Out>,
    ) -> Read<'a, Out> {
        if self.depth >= DEPTH {
            return unread(file, node, "a type nested too deep");
        }
        self.depth += 1;
        let out = read(self);
        self.depth -= 1;
        out
    }

    /// The schema of a value: a type with no value (`undefined`) is not read.
    fn value(&mut self, file: usize, node: N<'a>) -> Read<'a, Json> {
        match self.read(file, node)?.schema {
            Some(schema) => Ok(schema),
            None => unread(file, node, "a type with no JSON value"),
        }
    }

    fn read_kind(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        match node.kind() {
            "predefined_type" => match node.text().as_str() {
                name @ ("string" | "number" | "boolean") => Ok(Out::of(kind(name))),
                "any" | "unknown" => Ok(Out::of(object([]))),
                "void" | "undefined" => Ok(Out {
                    schema: None,
                    absent: true,
                }),
                _ => unread(file, node, "a type that fx::check does not read"),
            },
            "literal_type" => self.literal(file, node),
            "union_type" => self.union(file, node),
            "intersection_type" => self.brand(file, node),
            "array_type" | "readonly_type" => {
                let Some(&inner) = node.named_without(&["comment"]).last() else {
                    return unread(file, node, "a type that fx::check does not read");
                };
                if node.kind() == "readonly_type" {
                    return self.read(file, inner);
                }
                let items = self.value(file, inner)?;
                Ok(Out::of(object([
                    ("type", "array".into()),
                    ("items", items),
                ])))
            }
            "tuple_type" => self.tuple(file, node),
            "generic_type" => self.generic(file, node),
            "object_type" | "interface_body" => self.members(file, node),
            "type_identifier" => self.named(file, node, false),
            "conditional_type" => unread(file, node, "a conditional type"),
            "type_query" => unread(file, node, "a `typeof` type"),
            _ => unread(file, node, "a type that fx::check does not read"),
        }
    }

    fn literal(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        let Some(&value) = node.named_without(&["comment"]).first() else {
            return unread(file, node, "a type that fx::check does not read");
        };
        let constant = match value.kind() {
            "null" => return Ok(Out::of(kind("null"))),
            "undefined" => {
                return Ok(Out {
                    schema: None,
                    absent: true,
                });
            }
            "true" => Json::Bool(true),
            "false" => Json::Bool(false),
            "string" => match string_value(Some(value)) {
                Some(text) => Json::String(text),
                None => return unread(file, node, "a type that fx::check does not read"),
            },
            "number" => match number(&value.text()) {
                Some(number) => Json::Number(number),
                None => return unread(file, node, "a number other than a decimal literal"),
            },
            "unary_expression"
                if text(value.field("operator")) == "-"
                    && value
                        .field("argument")
                        .is_some_and(|a| a.kind() == "number") =>
            {
                match number(&format!("-{}", text(value.field("argument")))) {
                    Some(number) => Json::Number(number),
                    None => return unread(file, node, "a number other than a decimal literal"),
                }
            }
            _ => return unread(file, node, "a type that fx::check does not read"),
        };
        Ok(Out::of(object([("const", constant)])))
    }

    fn union(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        let mut members = Vec::new();
        flatten(node, "union_type", &mut members);
        let mut schemas = Vec::new();
        let mut absent = false;
        for member in members {
            let out = self.read(file, member)?;
            absent |= out.absent;
            schemas.extend(out.schema);
        }
        let schema = match schemas.len() {
            0 => None,
            1 => schemas.pop(),
            _ if schemas.iter().all(is_literal) => {
                let values = schemas
                    .into_iter()
                    .map(|schema| match schema.get("const") {
                        Some(value) => value.clone(),
                        None => Json::Null,
                    })
                    .collect();
                Some(object([("enum", Json::Array(values))]))
            }
            _ => Some(object([("anyOf", Json::Array(schemas))])),
        };
        Ok(Out { schema, absent })
    }

    /// `string & { readonly brand: 'OrderId' }`: the primitive. An object type
    /// beside a primitive has no JSON value: it only marks the type.
    fn brand(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        let mut members = Vec::new();
        flatten(node, "intersection_type", &mut members);
        let others: Vec<N> = members
            .into_iter()
            .filter(|m| m.kind() != "object_type")
            .collect();
        match others.as_slice() {
            // The other members, one at least, are object types.
            [base] if ["string", "number", "boolean"].contains(&base.text().as_str()) => {
                Ok(Out::of(kind(&base.text())))
            }
            _ => unread(
                file,
                node,
                "an intersection other than a brand (`string & { readonly brand: 'X' }`)",
            ),
        }
    }

    fn tuple(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        let mut items = Vec::new();
        let mut required = 0;
        for element in node.named_without(&["comment"]) {
            let (ty, optional) = match element.kind() {
                "optional_type" => match element.named_without(&["comment"]).first() {
                    Some(&inner) => (inner, true),
                    None => return unread(file, element, "a type that fx::check does not read"),
                },
                "rest_type" => return unread(file, element, "a rest element"),
                "required_parameter" | "optional_parameter" => {
                    if element
                        .field("name")
                        .is_some_and(|n| n.kind() == "rest_pattern")
                    {
                        return unread(file, element, "a rest element");
                    }
                    match annotation(element, "type") {
                        Some(ty) => (ty, element.kind() == "optional_parameter"),
                        None => {
                            return unread(file, element, "a type that fx::check does not read");
                        }
                    }
                }
                _ => (element, false),
            };
            items.push(self.value(file, ty)?);
            if !optional {
                required = items.len();
            }
        }
        let count = items.len();
        Ok(Out::of(object([
            ("type", "array".into()),
            ("prefixItems", Json::Array(items)),
            ("minItems", required.into()),
            ("maxItems", count.into()),
        ])))
    }

    /// `Array<T>`, `ReadonlyArray<T>`, `Record<string, T>`. A generic type of
    /// the worker is not read, and an imported name is not the built-in one.
    fn generic(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        let name = text(node.field("name"));
        if self.modules.find_type(file, node, &name, 0).is_some() {
            return unread(file, node, "a generic type");
        }
        if self.modules.imports(file, &name) {
            return unread(
                file,
                node,
                "a type that fx::check does not find in the worker",
            );
        }
        match (name.as_str(), arguments(node).as_slice()) {
            ("Array" | "ReadonlyArray", [item]) => {
                let items = self.value(file, *item)?;
                Ok(Out::of(object([
                    ("type", "array".into()),
                    ("items", items),
                ])))
            }
            ("Record", [key, value]) => {
                let key = unwrapped(*key);
                if key.text() != "string" {
                    return unread(file, key, "a key type other than `string`");
                }
                let values = self.value(file, *value)?;
                Ok(Out::of(object([
                    ("type", "object".into()),
                    ("additionalProperties", values),
                ])))
            }
            ("Promise", _) => unread(file, node, "a `Promise` inside a value"),
            _ => unread(file, node, "a generic type"),
        }
    }

    /// The members of an object type or of an interface.
    fn members(&mut self, file: usize, node: N<'a>) -> Read<'a, Out> {
        let mut properties = Map::new();
        let mut required = Vec::new();
        let mut additional = None;
        for member in node.named_without(&["comment"]) {
            match member.kind() {
                "property_signature" => {
                    let key = member.field("name");
                    let name = match key.map(N::kind) {
                        Some("property_identifier") => text(key),
                        // `1_000` and `1e3` are the key "1000" in JavaScript.
                        // Past 2^53 - 1 a double rounds the key, so the name
                        // JavaScript prints is not the exact integer.
                        Some("number") => match number(&text(key)) {
                            Some(n)
                                if n.as_i64()
                                    .is_some_and(|v| v.unsigned_abs() <= MAX_SAFE_INTEGER) =>
                            {
                                n.to_string()
                            }
                            _ => {
                                return unread(
                                    file,
                                    member,
                                    "a number key other than a safe decimal integer",
                                );
                            }
                        },
                        Some("string") => match string_value(key) {
                            Some(name) => name,
                            None => return unread(file, member, "a computed key"),
                        },
                        _ => return unread(file, member, "a computed key"),
                    };
                    let out = match annotation(member, "type") {
                        Some(ty) => self.read(file, ty)?,
                        None => Out::of(object([])),
                    };
                    let Some(schema) = out.schema else {
                        return unread(file, member, "a type with no JSON value");
                    };
                    let optional = member.children().iter().any(|c| c.kind() == "?");
                    if !optional && !out.absent {
                        required.push(Json::String(name.clone()));
                    }
                    properties.insert(name, schema);
                }
                "index_signature" => {
                    if member
                        .named()
                        .iter()
                        .any(|c| c.kind() == "mapped_type_clause")
                    {
                        return unread(file, member, "a mapped type");
                    }
                    let key = member.field("index_type");
                    if text(key) != "string" {
                        return unread(file, member, "a key type other than `string`");
                    }
                    let Some(ty) = annotation(member, "type") else {
                        return unread(file, member, "a type that fx::check does not read");
                    };
                    additional = Some(self.value(file, ty)?);
                }
                _ => return unread(file, member, "a method"),
            }
        }
        let mut schema = Map::new();
        schema.insert("type".into(), "object".into());
        if !properties.is_empty() {
            schema.insert("properties".into(), Json::Object(properties));
        }
        if !required.is_empty() {
            schema.insert("required".into(), Json::Array(required));
        }
        if let Some(additional) = additional {
            schema.insert("additionalProperties".into(), additional);
        }
        Ok(Out::of(Json::Object(schema)))
    }

    /// A named type: a `$ref` to its entry of `$defs`, or its schema in place
    /// (`inline`, the type at the top).
    fn named(&mut self, file: usize, node: N<'a>, inline: bool) -> Read<'a, Out> {
        let name = node.text();
        let Some((at, declaration)) = self.modules.find_type(file, node, &name, 0) else {
            return unread(
                file,
                node,
                "a type that fx::check does not find in the worker",
            );
        };
        let body = match declaration.kind() {
            "type_alias_declaration" => declaration.field("value"),
            "interface_declaration" => declaration.field("body"),
            "enum_declaration" => return unread(file, node, "an enum"),
            "type_parameter" => return unread(file, node, "a type parameter"),
            _ => return unread(file, node, "a class"),
        };
        if declaration.field("type_parameters").is_some() {
            return unread(file, node, "a generic type");
        }
        if declaration
            .named()
            .iter()
            .any(|c| c.kind() == "extends_type_clause")
        {
            return unread(file, node, "an interface that extends another");
        }
        if merged(declaration) {
            return unread(file, node, "a type declared more than once");
        }
        let Some(body) = body.map(unwrapped) else {
            return unread(file, node, "a type that fx::check does not read");
        };
        if inline {
            // `type In = Details`: the type that the alias names is in place too.
            return match body.kind() {
                "type_identifier" => self.deeper(at, body, |c| c.named(at, body, true)),
                _ => self.read(at, body),
            };
        }
        let key = text(declaration.field("name"));
        let place = (at, declaration.start());
        let reference = |absent: bool| Out {
            schema: Some(object([("$ref", format!("#/$defs/{key}").into())])),
            absent,
        };
        match self.declared.get(&key) {
            Some(seen) if *seen != place => return unread(file, node, "a name of two types"),
            Some(_) if self.nothing.contains(&key) => {
                return Ok(Out {
                    schema: None,
                    absent: true,
                });
            }
            Some(_) => return Ok(reference(self.absent.get(&key).copied().unwrap_or(false))),
            None => {}
        }
        self.declared.insert(key.clone(), place);
        let absent = self.modules.absent(at, body, 0, &mut HashMap::new());
        self.absent.insert(key.clone(), absent);
        let out = self.read(at, body)?;
        let Some(schema) = out.schema else {
            self.nothing.insert(key); // `type Nothing = void`: no entry
            return Ok(out);
        };
        self.defs.insert(key.clone(), schema);
        Ok(reference(out.absent))
    }
}

/// The type arguments of a generic type.
fn arguments(node: N) -> Vec<N> {
    node.field("type_arguments")
        .map(|args| args.named_without(&["comment"]))
        .unwrap_or_default()
}

/// The members of `A | B | C`, through the nested nodes of one operator. A
/// loop: the count of members does not grow the stack.
fn flatten<'a>(node: N<'a>, operator: &str, out: &mut Vec<N<'a>>) {
    let mut todo: Vec<N> = node.named_without(&["comment"]).into_iter().rev().collect();
    while let Some(part) = todo.pop() {
        if part.kind() == operator {
            todo.extend(part.named_without(&["comment"]).into_iter().rev());
        } else {
            out.push(part);
        }
    }
}

/// `{"const": x}` or `{"type": "null"}`: a member of an `enum`.
fn is_literal(schema: &Json) -> bool {
    schema.get("const").is_some() || schema.get("type") == Some(&"null".into())
}
