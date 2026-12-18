// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! JavaScript and TypeScript.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;

use super::{Lang, Site, TypeDefinition, bound, fn_id};
use crate::Bindings;
use crate::tree::{N, strip_chars, text, unquote, within};
use crate::value::{effect_kind, value_of};

/// The package of the library of `fx::generate`.
const LIBRARY: &str = "worker-clients";
/// The package of the SDK, which exports `fn`.
const SDK: &str = "iii-sdk";

// The demo module of the bindings: `./workers.ts`. Python's `$` also matches before a last newline.
static WORKERS_MODULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)workers(\.\w+)?\n?\z").expect("a valid regex"));

pub(super) fn engine_calls<'a>(root: N<'a>) -> Vec<(N<'a>, Option<N<'a>>)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call_expression" {
            continue;
        }
        let Some(function) = node.field("function") else {
            continue;
        };
        if function.kind() != "member_expression" {
            continue;
        }
        if !["call", "trigger"].contains(&text(function.field("property")).as_str()) {
            continue;
        }
        let args = Lang::JavaScript.call_args(node);
        let Some(first) = args.first().filter(|a| a.kind() == "object") else {
            continue;
        };
        for pair in first.children() {
            if pair.kind() == "pair"
                && strip_chars(&text(pair.field("key")), &['\'', '"']) == "function_id"
            {
                out.push((node, pair.field("value")));
            } else if pair.kind() == "shorthand_property_identifier" && pair.text() == "function_id"
            {
                out.push((node, Some(pair)));
            }
        }
    }
    out
}

pub(super) fn constants(root: N) -> Vec<(String, String)> {
    root.walk()
        .filter(|node| node.kind() == "variable_declarator")
        .filter_map(|node| {
            unquote(node.field("value")).map(|value| (text(node.field("name")), value))
        })
        .collect()
}

pub(super) fn function_name(node: N) -> Option<String> {
    let parent = node.parent()?;
    (parent.kind() == "variable_declarator").then(|| text(parent.field("name")))
}

/// A function declaration, or the value of a `const`, `let` or `var`: a free
/// function. Another one with a name is a method, or a value that an object
/// can hold (`Store.prototype.save = function save() {}`).
pub(super) fn is_declaration(node: N) -> bool {
    node.is(&["function_declaration", "generator_function_declaration"])
        || node.parent().is_some_and(|p| {
            p.kind() == "variable_declarator" && p.field("value").is_some_and(|v| v.same(node))
        })
}

/// The node is in an `export`: a namespace import of its module holds it.
pub(super) fn exported(node: N) -> bool {
    let mut part = node.parent();
    while let Some(p) = part {
        if p.kind() == "export_statement" {
            return true;
        }
        part = p.parent();
    }
    false
}

/// The names that the file uses as a value (see `Held::values`): each name,
/// and each `{ save }`, but the callee of a call, the name of a function, a
/// class or a variable, and a name in an import.
pub(super) fn values(root: N, out: &mut HashSet<String>) {
    for node in root.walk() {
        if !node.is(&["identifier", "shorthand_property_identifier"]) {
            continue;
        }
        let Some(parent) = node.parent() else {
            continue;
        };
        let named = |kinds: &[&str], field: &str| {
            parent.is(kinds) && parent.field(field).is_some_and(|f| f.same(node))
        };
        if named(&["call_expression"], "function")
            || named(
                &[
                    "function_declaration",
                    "generator_function_declaration",
                    "function_expression",
                    "function",
                    "generator_function",
                    "class_declaration",
                    "class",
                    "variable_declarator",
                ],
                "name",
            )
            || in_import(node)
        {
            continue;
        }
        out.insert(node.text());
    }
}

fn in_import(node: N) -> bool {
    let mut part = Some(node);
    while let Some(p) = part {
        if p.kind() == "import_statement" {
            return true;
        }
        part = p.parent();
    }
    false
}

pub(super) fn params(node: N) -> Vec<String> {
    if let Some(single) = node.field("parameter") {
        return vec![single.text()];
    }
    let params = node
        .field("parameters")
        .map(|p| p.named())
        .unwrap_or_default();
    params
        .into_iter()
        .map(|p| {
            p.field("left")
                .or_else(|| p.field("pattern"))
                .unwrap_or(p)
                .text()
        })
        .collect()
}

/// For each parameter of `params`: a caller can leave it out (`id = 'x'`, `id?: string`).
pub(super) fn omissible(node: N) -> Vec<bool> {
    if node.field("parameter").is_some() {
        return vec![false];
    }
    let params = node
        .field("parameters")
        .map(|p| p.named())
        .unwrap_or_default();
    params
        .into_iter()
        .map(|p| {
            p.is(&["assignment_pattern", "optional_parameter"])
                || (p.kind() == "required_parameter" && p.field("value").is_some())
        })
        .collect()
}

pub(super) fn binding_calls<'a>(root: N<'a>, bindings: &Bindings) -> Vec<(N<'a>, String)> {
    // A call through a binding, with each form of import, of the library or of the demo module:
    //   import { state } from 'worker-clients'          state.set(input)
    //   import { state as s } from 'worker-clients'     s.set(input)
    //   import * as w from 'worker-clients'             w.state.set(input)
    //   import { notes } from './workers.ts'            notes.save(input)
    // And with one client: withClient(other).state.set(input). A name that is not a
    // JavaScript name is a quoted key: state['1x'](input).
    let mut names: HashMap<String, Vec<String>> = HashMap::new(); // {a name of the file: its path in the module of the bindings}
    for node in root.walk() {
        let source = if node.kind() == "import_statement" {
            unquote(node.field("source"))
        } else {
            None
        };
        if !source.is_some_and(|s| s == LIBRARY || WORKERS_MODULE.is_match(&s)) {
            continue;
        }
        for part in node.walk() {
            if part.kind() == "import_specifier" {
                let name = part.field("name");
                names.insert(text(part.field("alias").or(name)), vec![text(name)]);
            } else if part.kind() == "namespace_import" {
                for c in part.named() {
                    if c.kind() == "identifier" {
                        names.insert(c.text(), vec![]);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call_expression" {
            continue;
        }
        let (part, members) = chain(node.field("function"));
        if let Some(p) = part.filter(|p| p.kind() == "call_expression")
            && !members.is_empty()
        {
            // The chain starts at a call. `withClient(other)` gives the bindings with one client.
            let (maker, made) = chain(p.field("function"));
            let maker = maker.filter(|m| m.kind() == "identifier");
            if let Some(m) = maker
                && let Some(known) = names.get(&m.text())
            {
                let path: Vec<String> = known.iter().chain(&made).cloned().collect();
                if path == ["withClient"]
                    && let Some(id) = bound(bindings, &members)
                    && !shadowed(m, &m.text())
                {
                    out.push((node, id));
                }
            }
            continue;
        }
        let Some(start) = part.filter(|p| p.kind() == "identifier") else {
            continue;
        };
        if members.is_empty() {
            continue;
        }
        let Some(prefix) = names.get(&start.text()) else {
            continue;
        };
        let path: Vec<String> = prefix.iter().chain(&members).cloned().collect();
        // The scopes are read for a call of the library only.
        if let Some(id) = bound(bindings, &path)
            && !shadowed(start, &start.text())
        {
            out.push((node, id));
        }
    }
    out
}

/// Each `fn` definition: `fn(handler, options?)`, with `fn` of the SDK:
///
/// ```text
/// import { fn } from 'iii-sdk'          fn(async function create(p) {..}, { description: 'x' })
/// import { fn as define } from 'iii-sdk'  define(create), with `function create` or `const create = ..`
/// import * as iii from 'iii-sdk'        iii.fn(async (p) => {..}, { function_id: 'orders::create' })
/// ```
///
/// The id is `function_id` of the options, else the name of the handler, as
/// `Function.name` gives it: the name of a function expression, or of the
/// function that a name in scope declares. An arrow has none.
pub(super) fn fn_sites<'a>(root: N<'a>) -> Vec<Site<'a>> {
    let mut names = Vec::new(); // the names of `fn` in the file
    let mut spaces = Vec::new(); // the names of the SDK module
    for node in root.walk() {
        if node.kind() != "import_statement"
            || unquote(node.field("source")).as_deref() != Some(SDK)
        {
            continue;
        }
        for part in node.walk() {
            if part.kind() == "import_specifier" && text(part.field("name")) == "fn" {
                names.push(text(part.field("alias").or(part.field("name"))));
            } else if part.kind() == "namespace_import" {
                spaces.extend(
                    part.named()
                        .into_iter()
                        .filter(|c| c.kind() == "identifier")
                        .map(N::text),
                );
            }
        }
    }
    if names.is_empty() && spaces.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for call in root.walk() {
        if call.kind() != "call_expression" {
            continue;
        }
        let Some(function) = call.field("function") else {
            continue;
        };
        // The name that the call starts at: `fn` or `define`, or the module of `iii.fn`.
        let head = match function.kind() {
            "identifier" if names.contains(&function.text()) => function,
            "member_expression" if text(function.field("property")) == "fn" => {
                match function.field("object") {
                    Some(object)
                        if object.kind() == "identifier" && spaces.contains(&object.text()) =>
                    {
                        object
                    }
                    _ => continue,
                }
            }
            _ => continue,
        };
        // A local name hides the import.
        if shadowed(head, &head.text()) {
            continue;
        }
        let args = Lang::JavaScript.call_args(call);
        let Some(&argument) = args.first() else {
            continue;
        };
        // A name passed: the handler is the function that it declares in scope. Else the reach
        // starts at the name, as in a registration.
        let (handler, name) = match argument.kind() {
            "function_expression" | "function" => (argument, argument.field("name").map(N::text)),
            "identifier" => match function_named(argument, &argument.text()) {
                Some((handler, name)) => (handler, Some(name)),
                None => (argument, None),
            },
            _ => (argument, None),
        };
        out.push(Site {
            call,
            id: fn_id(args.get(1).copied(), "function_id", name),
            handler,
        });
    }
    out
}

/// The function that `name` is at `node`, and its name as `Function.name`
/// gives it: a function declaration, or a `const`, `let` or `var` of a
/// function or an arrow in the innermost scope that declares the name. None
/// when that scope binds the name to another value (a parameter, a pattern, a
/// call), binds it more than once, or the code writes the name again: then
/// the value at the call is not known.
fn function_named<'a>(node: N<'a>, name: &str) -> Option<(N<'a>, String)> {
    let mut part = node.parent();
    let mut scope = loop {
        let scope = part?;
        if scope.kind() == "program" || declares(scope, node, name) {
            break scope;
        }
        part = scope.parent();
    };
    // A `var` in a block belongs to the function or the program around it,
    // with each other `var` of the name there.
    if scope.kind() != "program"
        && function_of(scope).is_none()
        && statements(scope).into_iter().any(|s| {
            let mut names = Vec::new();
            if s.kind() == "variable_declaration" {
                declared(s, &mut names);
            }
            names.iter().any(|bound| bound == name)
        })
    {
        let mut part = scope.parent();
        scope = loop {
            let owner = part?;
            if owner.kind() == "program" || owner.is(&FUNCTIONS) {
                break owner;
            }
            part = owner.parent();
        };
    }
    if assigned(scope, name) {
        return None;
    }
    // Each binding of the name in the scope: the function and its name, or None.
    let mut found = Vec::new();
    let function = function_of(scope);
    // The block whose `var`s are the scope's, in any block in it.
    let hoisting = match function {
        Some(function) => function.field("body"),
        None => (scope.kind() == "program").then_some(scope),
    };
    for child in statements(scope) {
        let child = match child.field("declaration") {
            Some(declaration) if child.kind() == "export_statement" => declaration,
            _ => child,
        };
        if !(hoisting.is_some() && child.kind() == "variable_declaration") {
            bindings_named(child, name, &mut found);
        }
    }
    if let Some(block) = hoisting {
        let mut todo = vec![block];
        while let Some(n) = todo.pop() {
            if n.kind() == "variable_declaration" {
                bindings_named(n, name, &mut found);
            }
            if !n.is(&FUNCTIONS) && n.kind() != "class_body" {
                todo.extend(n.named());
            }
        }
    }
    // A parameter of the function: its value comes from the caller.
    let mut other = Vec::new();
    let owner = function.unwrap_or(scope);
    pattern_names(owner.field("parameters"), &mut other);
    pattern_names(owner.field("parameter"), &mut other);
    if other.iter().any(|bound| bound == name) {
        found.push(None);
    }
    match found.as_slice() {
        [Some(function)] => Some(function.clone()),
        _ => None,
    }
}

/// The function of a scope: the scope, or the function whose body it is.
fn function_of(scope: N) -> Option<N> {
    if scope.is(&FUNCTIONS) {
        return Some(scope);
    }
    scope
        .parent()
        .filter(|p| p.is(&FUNCTIONS) && p.field("body").is_some_and(|b| b.node == scope.node))
}

/// The statements of a scope: of each case, in a switch, as one block.
fn statements(scope: N) -> Vec<N> {
    if scope.kind() == "switch_body" {
        return scope
            .named()
            .into_iter()
            .flat_map(|case| case.named())
            .collect();
    }
    scope.named()
}

/// The bindings of `name` that a statement makes: `Some` for a function
/// declaration, or a declarator of a function or an arrow, with the name that
/// `Function.name` gives; None for another value.
fn bindings_named<'a>(statement: N<'a>, name: &str, found: &mut Vec<Option<(N<'a>, String)>>) {
    match statement.kind() {
        "function_declaration" if text(statement.field("name")) == name => {
            found.push(Some((statement, name.to_string())));
        }
        "lexical_declaration" | "variable_declaration" => {
            for declarator in statement.named() {
                if declarator.kind() != "variable_declarator" {
                    continue;
                }
                let target = declarator.field("name");
                if target.is_some_and(|t| t.kind() == "identifier" && t.text() == name) {
                    let function = declarator
                        .field("value")
                        .filter(|v| v.is(&["function_expression", "function", "arrow_function"]))
                        .map(|value| {
                            let own = value
                                .field("name")
                                .map_or_else(|| name.to_string(), N::text);
                            (value, own)
                        });
                    found.push(function);
                } else {
                    let mut names = Vec::new();
                    pattern_names(target, &mut names);
                    if names.iter().any(|bound| bound == name) {
                        found.push(None);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The code in `scope` writes the name `name`: `name = ..`, `[name] = ..`,
/// `name += ..`, `for (name of ..)`. A binding of the same name in an inner
/// scope counts too.
fn assigned(scope: N, name: &str) -> bool {
    scope.walk().any(|n| {
        let left = match n.kind() {
            "assignment_expression" | "augmented_assignment_expression" => n.field("left"),
            "for_in_statement" if n.field("kind").is_none() => n.field("left"),
            _ => None,
        };
        let mut names = Vec::new();
        pattern_names(left, &mut names);
        names.iter().any(|bound| bound == name)
    })
}

/// The nodes of a function: their parameters and their `var` names are theirs.
const FUNCTIONS: [&str; 8] = [
    "function_declaration",
    "function_expression",
    "function",
    "generator_function_declaration",
    "generator_function",
    "arrow_function",
    "method_definition",
    // A class static block has its own `var`s, and no parameters.
    "class_static_block",
];

/// A scope around `node` declares `name` again: a parameter, a `let`,
/// `const`, `var`, function or class, a `catch` parameter, a variable of
/// `for`. The top level is the import's own scope.
fn shadowed(node: N, name: &str) -> bool {
    let mut part = node.parent();
    while let Some(scope) = part.filter(|p| p.kind() != "program") {
        if declares(scope, node, name) {
            return true;
        }
        part = scope.parent();
    }
    false
}

/// The scope `scope` around `node` declares `name` (see [`shadowed`]).
fn declares(scope: N, node: N, name: &str) -> bool {
    let mut local = Vec::new();
    for child in scope.named() {
        declared(child, &mut local);
    }
    // The cases of a switch are one block: a case falls through to the next.
    if scope.kind() == "switch_body" {
        for case in scope.named() {
            for child in case.named() {
                declared(child, &mut local);
            }
        }
    }
    // The name of a function or class expression is its own, inside it.
    if scope.is(&[
        "function_expression",
        "function",
        "generator_function",
        "class",
    ]) {
        local.push(text(scope.field("name")));
    }
    // A computed key of a method (`[state.set({})](state) {}`) is outside
    // the scope of its parameters.
    let in_key = scope.field("name").is_some_and(|key| within(node, key));
    if scope.is(&FUNCTIONS) && !in_key {
        pattern_names(scope.field("parameters"), &mut local);
        pattern_names(scope.field("parameter"), &mut local);
        // `var` belongs to the function, in any block of its body. A default
        // value of a parameter does not see it.
        let body = scope.field("body").filter(|body| within(node, *body));
        let mut todo: Vec<N> = body.into_iter().collect();
        while let Some(n) = todo.pop() {
            if n.kind() == "variable_declaration" {
                declared(n, &mut local);
            }
            // `for (var state of all)`
            if n.kind() == "for_in_statement"
                && n.field("kind").is_some_and(|kind| kind.text() == "var")
            {
                pattern_names(n.field("left"), &mut local);
            }
            if !n.is(&FUNCTIONS) && n.kind() != "class_body" {
                todo.extend(n.named());
            }
        }
    }
    match scope.kind() {
        "catch_clause" => pattern_names(scope.field("parameter"), &mut local),
        "for_in_statement" if scope.field("kind").is_some() => {
            pattern_names(scope.field("left"), &mut local);
        }
        _ => {}
    }
    local.iter().any(|declared| declared == name)
}

/// The names that a statement declares in its block.
fn declared(node: N, out: &mut Vec<String>) {
    match node.kind() {
        "lexical_declaration" | "variable_declaration" => {
            for declarator in node.named() {
                if declarator.kind() == "variable_declarator" {
                    pattern_names(declarator.field("name"), out);
                }
            }
        }
        "function_declaration" | "generator_function_declaration" | "class_declaration" => {
            out.push(text(node.field("name")));
        }
        _ => {}
    }
}

/// The names that a parameter list or a pattern binds: `a`, `{ a, b: c }`,
/// `[a, ...b]`, `a = 1`. Not a key, a default value or a type.
fn pattern_names(node: Option<N>, out: &mut Vec<String>) {
    let Some(node) = node else {
        return;
    };
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => out.push(node.text()),
        "assignment_pattern" | "object_assignment_pattern" => {
            pattern_names(node.field("left"), out);
        }
        "required_parameter" | "optional_parameter" => {
            pattern_names(node.field("pattern").or(node.field("name")), out);
        }
        "pair_pattern" => pattern_names(node.field("value"), out),
        "formal_parameters" | "object_pattern" | "array_pattern" | "rest_pattern" => {
            for part in node.named() {
                pattern_names(Some(part), out);
            }
        }
        _ => {}
    }
}

/// The names of a chain of members, and the node it starts at: `a.b['c']` is
/// (`a`, [b, c]). A key in brackets is a name only when it is a string literal.
fn chain(node: Option<N>) -> (Option<N>, Vec<String>) {
    let mut names = Vec::new();
    let mut part = node;
    while let Some(p) = part {
        let name = match p.kind() {
            "member_expression" => text(p.field("property")),
            "subscript_expression" => match string_value(p.field("index")) {
                Some(name) => name,
                None => break,
            },
            _ => break,
        };
        names.insert(0, name);
        part = p.field("object");
    }
    (part, names)
}

/// The value of a string literal, with its escapes: `'s\u0065t'` is `set`.
/// None for another node, or a string that is not text (a lone surrogate).
pub(crate) fn string_value(node: Option<N>) -> Option<String> {
    let node = node.filter(|n| n.kind() == "string")?;
    let mut units: Vec<u16> = Vec::new(); // UTF-16, as JavaScript reads a string
    for part in node.named() {
        match part.kind() {
            "string_fragment" => units.extend(part.text().encode_utf16()),
            "escape_sequence" => units.extend(escape(&part.text())?),
            _ => return None,
        }
    }
    String::from_utf16(&units).ok()
}

/// The UTF-16 units of one escape sequence of a string literal.
fn escape(sequence: &str) -> Option<Vec<u16>> {
    let body = sequence.strip_prefix('\\')?;
    let hex = |digits: &str| u32::from_str_radix(digits, 16).ok();
    let unit = |code: u32| u16::try_from(code).ok().map(|unit| vec![unit]);
    let mut chars = body.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    match first {
        // `\u{D835}\u{DCB3}` is two units, as `\uD835\uDCB3`.
        'u' if rest.starts_with('{') => {
            let code = hex(rest.strip_prefix('{')?.strip_suffix('}')?)?;
            match unit(code) {
                Some(unit) => Some(unit),
                None => Some(char::from_u32(code)?.encode_utf16(&mut [0; 2]).to_vec()),
            }
        }
        'u' | 'x' => unit(hex(rest)?),
        'n' => unit(0x0a),
        'r' => unit(0x0d),
        't' => unit(0x09),
        'b' => unit(0x08),
        'f' => unit(0x0c),
        'v' => unit(0x0b),
        // A legacy octal escape; `\0` is NUL.
        '0'..='7' => unit(u32::from_str_radix(body, 8).ok()?),
        // A line continuation is no text.
        '\n' | '\r' | '\u{2028}' | '\u{2029}' => Some(Vec::new()),
        other => Some(other.encode_utf16(&mut [0; 2]).to_vec()),
    }
}

pub(super) fn markers<'a>(root: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    // expression satisfies Fx<E>
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "satisfies_expression" {
            continue;
        }
        let Some(&kind) = node.named().last() else {
            continue;
        };
        if kind.kind() == "generic_type"
            && text(kind.field("name")) == "Fx"
            && let Some(args) = kind.field("type_arguments")
            && let Some(&first) = args.named().first()
        {
            out.push((node, first));
        }
    }
    out
}

pub(super) fn type_definitions(root: N) -> Result<Vec<TypeDefinition>> {
    // type Orders = Table<Pg, 'orders'>
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "type_alias_declaration" {
            continue;
        }
        let Some(value) = node.field("value").filter(|v| v.kind() == "generic_type") else {
            continue;
        };
        let kind = text(value.field("name"));
        // Only an effect definition has values to read: `type Ratio = Promise<1.5>` keeps none.
        let mut values = Vec::new();
        if effect_kind(&kind)
            && let Some(args) = value.field("type_arguments")
        {
            for arg in args.named_without(&["comment"]) {
                values.push(value_of(Some(arg))?);
            }
        }
        out.push((text(node.field("name")), kind, Vec::new(), values));
    }
    Ok(out)
}
