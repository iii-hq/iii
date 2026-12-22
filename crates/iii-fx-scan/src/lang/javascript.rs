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

use super::scopes::{Declared, Own, Scopes, Uses};
use super::{
    Asked, Bound, Lang, REQUEST_STEPS, Site, TypeDefinition, bound, fn_id, is_field, walk_down,
};
use crate::Bindings;
use crate::tree::{N, called, object_of, strip_chars, text, unquote, within};
use crate::value::{effect_kind, value_of};

/// The package of the library of `fx::generate`.
const LIBRARY: &str = "worker-clients";
/// The package of the SDK, which exports `fn`.
pub(super) const SDK: &str = "iii-sdk";

// The demo module of the bindings: `./workers.ts`. Python's `$` also matches before a last newline.
static WORKERS_MODULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)workers(\.\w+)?\n?\z").expect("a valid regex"));

/// The methods of the client that call a function.
const CALLS: [&str; 2] = ["call", "trigger"];

pub(super) fn engine_calls<'a>(scopes: &Scopes<'a>) -> Vec<(N<'a>, Vec<Asked<'a>>)> {
    let mut out = Vec::new();
    for node in scopes.root.walk() {
        if node.kind() != "call_expression" {
            continue;
        }
        let args = Lang::JavaScript.call_args(node);
        let (Some(function), Some(&first)) = (called(node), args.first()) else {
            continue;
        };
        if !is_client_call(scopes, function) {
            continue;
        }
        // The code of `bump.call` is in the file: a request that `bump.call(r)` names is one
        // of the code there. One that the call writes counts, as with another object.
        if object_of(first).is_none() && own_method(scopes, function) == Some(Own::Sure) {
            continue;
        }
        let mut asked = asked(scopes, first, REQUEST_STEPS);
        // The client takes one argument. With more, it is `save.call(self, x)`, or
        // `host.iii.call("a::b", x)` of a page: only a request that the scan reads counts.
        let one = args.len() == 1 || object_of(first).is_some() || on_client(scopes, function);
        if !one {
            asked.retain(|part| matches!(part, Asked::Id(_)));
        }
        out.push((node, asked));
    }
    out
}

/// The function of a call is `call` or `trigger` of an object: `iii.call`,
/// `iii['call']`, or a name for it (`const { call: send } = iii`,
/// `const send = iii.call.bind(iii)`). Not `save.call`, with a function `save`.
fn is_client_call<'a>(scopes: &Scopes<'a>, function: N<'a>) -> bool {
    match function.kind() {
        "member_expression" | "subscript_expression" => {
            member(function).is_some_and(|name| CALLS.contains(&name.as_str()))
                && function
                    .field("object")
                    .is_some_and(|o| !is_function(scopes, o))
        }
        "identifier" => match bound_to(scopes, function, &function.text()) {
            Bound::Field(key) => key_name(key).is_some_and(|name| CALLS.contains(&name.as_str())),
            Bound::Value(value, _) => {
                let value = unbound(value);
                value.is(&["member_expression", "subscript_expression"])
                    && is_client_call(scopes, value)
            }
            // `call` that a caller or another file gives.
            Bound::Parameter(_) | Bound::Outside => CALLS.contains(&function.text().as_str()),
            Bound::Other => false,
        },
        _ => false,
    }
}

/// The member that a name is, taken from an object: `save` for `s` in
/// `const { save: s } = store` and `const s = store.save`.
pub(super) fn taken_member<'a>(scopes: &Scopes<'a>, name: N<'a>) -> Option<String> {
    match bound_to(scopes, name, &name.text()) {
        Bound::Field(key) => key_name(key),
        Bound::Value(value, _) => member(unbound(value)),
        _ => None,
    }
}

/// `x.f` of `x.f.bind(x)`, and any other value itself.
fn unbound(value: N) -> N {
    let value = inside(value);
    (value.kind() == "call_expression")
        .then(|| value.field("function"))
        .flatten()
        .filter(|f| member(*f).as_deref() == Some("bind"))
        .and_then(|f| f.field("object"))
        .unwrap_or(value)
}

/// The object is a function, so its `call` is the one of JavaScript:
/// `(function () {})`, a function of the file, `[].slice`, `Array.prototype.slice`.
fn is_function<'a>(scopes: &Scopes<'a>, object: N<'a>) -> bool {
    let object = inside(object);
    if object.is(&FUNCTIONS) {
        return true;
    }
    if object.kind() == "identifier" {
        return function_named(scopes, object, &object.text()).is_some();
    }
    let (start, names) = chain(Some(object));
    !names.is_empty()
        && (names.iter().any(|name| name == "prototype")
            || start.is_some_and(|start| start.is(&["array", "string", "object"])))
}

/// The method that the file writes for the object of a call: `bump.call` of
/// `const bump = { call(r) { .. } }`, or of `new Bump()` with a method `call` in the class,
/// and `this.call`. None for `{ call: iii.call }`: it is the client.
fn own_method<'a>(scopes: &Scopes<'a>, function: N<'a>) -> Option<Own> {
    let object = function.field("object").map(inside)?;
    let method = member(function)?;
    let mut bodies = Vec::new();
    if object.kind() == "this" {
        // An arrow function has the `this` of the code around it.
        let holds = |part: &N| {
            part.is(&FUNCTIONS) && part.kind() != "arrow_function"
                || part.is(&["field_definition", "public_field_definition"])
        };
        let mut around = object.parent();
        while let Some(part) = around.filter(|part| !holds(part)) {
            around = part.parent();
        }
        let value = around.filter(|part| part.is(&["function_expression", "generator_function"]));
        let pair = value
            .and_then(N::parent)
            .filter(|part| part.kind() == "pair");
        let body = pair.or(around).and_then(N::parent);
        bodies.extend(body.filter(|body| body.is(&["object", "class_body"])));
    } else if object.kind() == "identifier" {
        let Bound::Value(made, _) = bound_to(scopes, object, &object.text()) else {
            return None;
        };
        let made = inside(made);
        if made.kind() == "object" {
            bodies.push(made);
        } else if let Some(class) = made.field("constructor").map(inside) {
            let classes = &scopes.uses(uses).classes;
            bodies.extend(classes.get(&class.text()).into_iter().flatten());
        }
    }
    let mut own = false;
    let mut once = true;
    for body in bodies {
        let mut found = 0;
        for part in body.named() {
            let shorthand = part.kind() == "shorthand_property_identifier";
            let key = match part.kind() {
                "shorthand_property_identifier" => Some(part),
                "method_definition" | "field_definition" => {
                    part.field("name").or(part.field("property"))
                }
                "pair" | "public_field_definition" => part.field("key").or(part.field("name")),
                "comment" => continue,
                kind => {
                    once &= !["spread_element", "decorator"].contains(&kind);
                    continue;
                }
            };
            let key = key.and_then(key_name);
            once &= key.is_some();
            if key.is_none_or(|key| key != method) {
                continue;
            }
            found += 1;
            let value = part
                .field("value")
                .map(inside)
                .or(shorthand.then_some(part));
            own |= part.kind() == "method_definition"
                || value.is_some_and(|value| {
                    value.is(&FUNCTIONS)
                        || ["identifier", "shorthand_property_identifier"].contains(&value.kind())
                            && function_named(scopes, value, &value.text()).is_some()
                });
            let other = |token: &N| ["get", "static"].contains(&token.kind());
            once &= !part.children().iter().any(other);
        }
        once &= found == 1;
    }
    own.then(|| scopes.uses(uses).own(&method, once))
}

/// The members that `node` writes, into `out`. See [`Uses::members`].
fn written_members(node: N, out: &mut HashSet<String>) {
    let mut add = |name: Option<String>| out.insert(name.unwrap_or_else(|| "*".to_string()));
    match node.kind() {
        "member_expression" => {
            add(member(node));
        }
        // `pending[id] = f` can write the method of a name, `this.pending[id] = f` cannot.
        "subscript_expression" => {
            let object = node.field("object").map(inside);
            let name = member(node);
            if name.is_some() || object.is_some_and(|o| o.is(&["identifier", "this"])) {
                add(name);
            }
        }
        "field_definition" | "public_field_definition" => {
            let value = node.field("value").map(inside);
            if !value.is_some_and(|value| value.is(&FUNCTIONS)) {
                add(node
                    .field("property")
                    .or(node.field("name"))
                    .and_then(key_name));
            }
        }
        "call_expression" => {
            let args = node.field("arguments").map(N::named).unwrap_or_default();
            let on_literal = args.first().is_some_and(|first| first.kind() == "object");
            match text(node.field("function")).as_str() {
                "Object.assign" | "Object.defineProperties" | "Object.setPrototypeOf"
                    if !on_literal =>
                {
                    add(None);
                }
                "Object.defineProperty" | "Reflect.defineProperty" | "Reflect.set" => {
                    add(string_value(args.get(1).copied()));
                }
                _ => {}
            }
        }
        // `constructor() { return iii }`
        "method_definition" if text(node.field("name")) == "constructor" => {
            let mut todo: Vec<N> = node.field("body").into_iter().collect();
            while let Some(part) = todo.pop() {
                if part.kind() == "return_statement" && !part.named().is_empty() {
                    add(None);
                }
                let inner = part.named().into_iter();
                todo.extend(
                    inner.filter(|part| !part.is(&FUNCTIONS) && part.kind() != "class_body"),
                );
            }
        }
        "object_pattern"
        | "array_pattern"
        | "pair_pattern"
        | "assignment_pattern"
        | "rest_pattern"
        | "object_assignment_pattern" => {
            for part in node.named() {
                written_members(part, out);
            }
        }
        _ => {}
    }
}

/// The call is on a client that the file makes: `const iii = registerWorker(..)`.
fn on_client<'a>(scopes: &Scopes<'a>, function: N<'a>) -> bool {
    let Some(object) = function.field("object").map(inside) else {
        return false;
    };
    object.kind() == "identifier"
        && matches!(
            bound_to(scopes, object, &object.text()),
            Bound::Value(value, _)
                if Lang::JavaScript.callee_name(inside(value)).as_deref() == Some("registerWorker")
        )
}

/// The value in parentheses, a type, `!` or `await`.
fn inside(node: N) -> N {
    let mut node = node;
    while node.is(&WRAPPERS) {
        // TypeScript `<any>{ .. }` has its type first.
        match node.named_without(&["comment", "type_arguments"]).first() {
            Some(part) => node = *part,
            None => break,
        }
    }
    node
}

const WRAPPERS: [&str; 6] = [
    "parenthesized_expression",
    "as_expression",
    "satisfies_expression",
    "non_null_expression",
    "type_assertion",
    "await_expression",
];

/// The name in `x.name` and `x['name']`. None for a computed one.
fn member(node: N) -> Option<String> {
    match node.kind() {
        "member_expression" => key_name(node.field("property")?),
        "subscript_expression" => string_value(node.field("index")),
        _ => None,
    }
}

/// The name of a key of an object or a pattern: `a`, `'a'`, `['a']`. None for
/// a key that the code computes, and for one with an escape (`function\u005fid`).
fn key_name(key: N) -> Option<String> {
    match key.kind() {
        "string" => string_value(Some(key)),
        "computed_property_name" => string_value(key.named().first().copied()),
        _ => Some(key.text()).filter(|name| !name.contains('\\')),
    }
}

/// What `expression` gives as a request: an object, or a name with one value
/// that no code changes. `steps`: the names and the values that it can go through.
pub(super) fn asked<'a>(scopes: &Scopes<'a>, expression: N<'a>, steps: usize) -> Vec<Asked<'a>> {
    let unread = vec![Asked::Unread(expression)];
    let Some(steps) = steps.checked_sub(1) else {
        return unread;
    };
    let node = inside(expression);
    match node.kind() {
        "object" => id_of(scopes, node, steps),
        "identifier" => match bound_to(scopes, node, &node.text()) {
            Bound::Value(value, scope) if !changed(scopes, scope, node) => {
                asked(scopes, value, steps)
            }
            Bound::Parameter(parameter) => {
                let written = text(parameter.field("type"));
                if strip_chars(&written, &[':', ' ']) == "string" {
                    vec![Asked::Text]
                } else if changed(scopes, declaring(scopes, node, &node.text()), node) {
                    unread
                } else {
                    vec![Asked::Passed(node)]
                }
            }
            Bound::Outside if node.text() == "arguments" => vec![Asked::Nothing],
            _ => unread,
        },
        "ternary_expression" => ["consequence", "alternative"]
            .into_iter()
            .filter_map(|part| node.field(part))
            .flat_map(|part| asked(scopes, part, steps))
            .collect(),
        "binary_expression" => {
            let parts: &[&str] = match text(node.field("operator")).as_str() {
                "&&" => &["right"],
                "||" | "??" => &["left", "right"],
                _ => return vec![Asked::Nothing],
            };
            parts
                .iter()
                .filter_map(|part| node.field(part))
                .flat_map(|part| asked(scopes, part, steps))
                .collect()
        }
        "call_expression" if text(node.field("function")) == "Object.freeze" => {
            match Lang::JavaScript.call_args(node).as_slice() {
                [value] => asked(scopes, *value, steps),
                _ => unread,
            }
        }
        "string" | "template_string" => vec![Asked::Text],
        "this" | "undefined" | "null" | "true" | "false" | "number" | "regex" | "array"
        | "class" | "unary_expression" | "update_expression" => vec![Asked::Nothing],
        _ if node.is(&FUNCTIONS) => vec![Asked::Nothing],
        _ => unread,
    }
}

/// The ids that an object gives: the last `function_id` of its fields, in their
/// order. A spread after it can give another one.
fn id_of<'a>(scopes: &Scopes<'a>, object: N<'a>, steps: usize) -> Vec<Asked<'a>> {
    let mut found = vec![Asked::Nothing];
    for field in object.named_without(&["comment"]) {
        match field.kind() {
            "pair" | "method_definition" => {
                let key = field.field("key").or(field.field("name"));
                let value = field.field("value");
                match (key.and_then(key_name), value) {
                    (Some(name), _) if name != "function_id" => {}
                    (Some(_), Some(value)) => found = vec![Asked::Id(value)],
                    (Some(_), None) => found = vec![Asked::Unread(field)],
                    (None, _) => found.push(Asked::Unread(field)),
                }
            }
            "shorthand_property_identifier" if field.text() == "function_id" => {
                found = vec![Asked::Id(field)];
            }
            "spread_element" => {
                let more = match field.named_without(&["comment"]).first() {
                    Some(value) => asked(scopes, *value, steps),
                    None => vec![Asked::Unread(field)],
                };
                if more.iter().all(|part| matches!(part, Asked::Id(_))) {
                    found.clear();
                }
                found.extend(more);
            }
            _ => {}
        }
    }
    found
}

/// Code in `scope` can change the object that a name holds: it writes
/// `function_id` or a computed field, or gives the object to other code. Not
/// the use `at`, which the scan follows.
fn changed<'a>(scopes: &Scopes<'a>, scope: N<'a>, at: N<'a>) -> bool {
    let name = at.text();
    scopes.changed(scope, &name, at, || {
        let mut uses = scopes.uses(uses).named(&name, scope);
        uses.retain(|node| {
            !only_read(scopes, *node) && declaring(scopes, *node, &name).same(scope)
        });
        uses
    })
}

/// The uses of each name of a file, and the code that writes it: `name = ..`,
/// `[name] = ..`, `name += ..`, `for (name of ..)`.
fn uses(root: N) -> Uses {
    let mut out = Uses::default();
    for node in root.walk() {
        if node.is(&[
            "call_expression",
            "field_definition",
            "public_field_definition",
            "method_definition",
        ]) {
            written_members(node, &mut out.members);
            continue;
        }
        let left = match node.kind() {
            "identifier" | "shorthand_property_identifier" => {
                out.names.entry(node.text()).or_default().push(node);
                continue;
            }
            "assignment_expression" | "augmented_assignment_expression" => node.field("left"),
            "for_in_statement" if node.field("kind").is_none() => node.field("left"),
            "import_statement" | "variable_declarator" => {
                for (name, module, original) in imports(node) {
                    let from = out.imports.entry(name).or_default();
                    from.push((module, original));
                }
                // `const Bump = class { .. }`
                let class = node.field("value").filter(|value| value.kind() == "class");
                if let Some(body) = class.and_then(|class| class.field("body")) {
                    let name = text(node.field("name"));
                    out.classes.entry(name).or_default().push(body);
                }
                continue;
            }
            "class_declaration" => {
                let bodies = out.classes.entry(text(node.field("name")));
                bodies.or_default().extend(node.field("body"));
                continue;
            }
            _ => continue,
        };
        if let Some(left) = left {
            written_members(left, &mut out.members);
        }
        let mut names = Vec::new();
        pattern_names(left, &mut names);
        for name in names {
            out.writes.entry(name).or_default().push(node);
        }
    }
    out
}

/// The modules that give `name` to a file, and the name there (see [`Uses::imports`]).
pub(super) fn imported<'s>(scopes: &'s Scopes, name: &str) -> Option<&'s [(String, String)]> {
    scopes.uses(uses).imports.get(name).map(Vec::as_slice)
}

/// The names that `import { A as a } from './x'` or `const { A: a } = require('./x')`
/// gives, each with its module and its name there: (`a`, `./x`, `A`).
fn imports(node: N) -> Vec<(String, String, String)> {
    if node.kind() == "import_statement" {
        let module = string_value(node.field("source")).unwrap_or_default();
        let clause = node.walk().filter_map(|part| match part.kind() {
            "import_specifier" => {
                let name = part.field("name");
                Some((text(part.field("alias").or(name)), text(name)))
            }
            "import_clause" | "namespace_import" => {
                let local = part
                    .named()
                    .into_iter()
                    .find(|n| n.kind() == "identifier")?;
                Some((local.text(), "*".to_string()))
            }
            _ => None,
        });
        return clause
            .map(|(local, name)| (local, module.clone(), name))
            .collect();
    }
    let (Some(target), Some(call)) = (node.field("name"), required(node.field("value"))) else {
        return vec![];
    };
    let module = Lang::JavaScript.call_args(call).first().copied();
    let module = string_value(module).unwrap_or_default();
    let mut names = Vec::new();
    pattern_names(Some(target), &mut names);
    let original = |name: &str| match taken(target, name) {
        Bound::Field(key) => key_name(key),
        _ => None,
    };
    names
        .into_iter()
        .map(|name| {
            let original = original(&name).unwrap_or_else(|| "*".to_string());
            (name, module.clone(), original)
        })
        .collect()
}

/// The call `require('./x')` or `import('./x')` that a value is.
fn required(value: Option<N>) -> Option<N> {
    let call = inside(value?);
    let function = call.field("function")?;
    (function.kind() == "import" || function.text() == "require").then_some(call)
}

/// The largest expression around `node` whose value can be the one of `node`, as
/// `(r)`, `r!`, `p ? r : q` and `r ?? q`, and its parent.
fn whole_value(mut node: N) -> (N, Option<N>) {
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| {
        p.is(&WRAPPERS)
            || p.kind() == "ternary_expression"
                && !p.field("condition").is_some_and(|c| c.same(node))
            || p.kind() == "binary_expression"
                && ["&&", "||", "??"].contains(&text(p.field("operator")).as_str())
    }) {
        node = p;
        parent = p.parent();
    }
    (node, parent)
}

/// The use of a name reads the object, or writes a field that is not `function_id`.
fn only_read<'a>(scopes: &Scopes<'a>, name: N<'a>) -> bool {
    let (node, parent) = whole_value(name);
    let Some(parent) = parent else {
        return false;
    };
    let is = |field: &str| parent.field(field).is_some_and(|f| f.same(node));
    match parent.kind() {
        // Another file can change an exported object.
        "variable_declarator" if is("name") => !parent
            .parent()
            .and_then(N::parent)
            .is_some_and(|p| p.kind() == "export_statement"),
        "variable_declarator" => parent
            .field("name")
            .is_some_and(|name| name.kind() == "object_pattern"),
        "member_expression" | "subscript_expression" if is("object") => {
            let (field, around) = whole_value(parent);
            let Some(around) = around else {
                return false;
            };
            let is = |name: &str| around.field(name).is_some_and(|f| f.same(field));
            let written = match around.kind() {
                "call_expression" => return !is("function"), // `r.set()` can change `r`
                "assignment_expression"
                | "augmented_assignment_expression"
                | "assignment_pattern"
                | "for_in_statement" => is("left"),
                "update_expression" | "array_pattern" | "pair_pattern" | "rest_pattern" => true,
                "unary_expression" => text(around.field("operator")) == "delete",
                _ => false,
            };
            !written || member(parent).is_some_and(|field| field != "function_id")
        }
        "arguments" => parent.parent().is_some_and(|call| {
            called(call).is_some_and(|function| {
                let name = function.text();
                is_client_call(scopes, function) && own_method(scopes, function).is_none()
                    || name.starts_with("console.")
                    || ["JSON.stringify", "Object.keys", "structuredClone"].contains(&name.as_str())
            })
        }),
        "arrow_function" => is("parameter"),
        "assignment_pattern" => is("left"),
        "formal_parameters"
        | "required_parameter"
        | "optional_parameter"
        | "spread_element"
        | "type_query"
        | "unary_expression"
        | "binary_expression"
        | "ternary_expression"
        | "if_statement"
        | "expression_statement" => true,
        _ => false,
    }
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
    // `const save = (x) => ..`, `{ save: (x) => .. }`, `client.save = (x) => ..`, and
    // `save = (x) => ..` of a class.
    let mut value = node;
    let mut parent = node.parent()?;
    while parent.is(&WRAPPERS) {
        value = parent;
        parent = parent.parent()?;
    }
    let is = |field: &str| parent.field(field).is_some_and(|f| f.same(value));
    match parent.kind() {
        "variable_declarator" => Some(text(parent.field("name"))),
        "pair" if is("value") => key_name(parent.field("key")?),
        "public_field_definition" | "field_definition" if is("value") => {
            key_name(parent.field("name").or(parent.field("property"))?)
        }
        "assignment_expression" if is("right") => {
            let left = parent.field("left")?;
            match left.kind() {
                "identifier" => Some(left.text()),
                _ => member(left),
            }
        }
        _ => None,
    }
}

/// The function has its name only from a member: `client.save = (x) => ..`.
pub(super) fn of_member(node: N) -> bool {
    if node.field("name").is_some() {
        return false;
    }
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| p.is(&WRAPPERS)) {
        parent = p.parent();
    }
    parent.is_some_and(|p| {
        p.kind() == "assignment_expression"
            && p.field("left").is_some_and(|left| member(left).is_some())
    })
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
pub(super) fn values(root: N, handler: &dyn Fn(N) -> bool, out: &mut HashSet<String>) {
    const NAMED: [&str; 8] = [
        "function_declaration",
        "generator_function_declaration",
        "function_expression",
        "function",
        "generator_function",
        "class_declaration",
        "class",
        "variable_declarator",
    ];
    for (node, parent, import) in walk_down(root, &["import_statement"]) {
        if !node.is(&["identifier", "shorthand_property_identifier"])
            || import.is_some()
            || is_field(node, parent, "call_expression", "function")
            || NAMED
                .iter()
                .any(|kind| is_field(node, parent, kind, "name"))
        {
            continue;
        }
        if handler(node) {
            continue;
        }
        out.insert(node.text());
    }
}

pub(super) fn params(node: N) -> Vec<String> {
    if let Some(single) = node.field("parameter") {
        return vec![single.text()];
    }
    let params = node
        .field("parameters")
        .map(|p| p.named_without(&["comment"]))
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
        .map(|p| p.named_without(&["comment"]))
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
    let scopes = &Scopes::new(root);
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
        let (part, members) = chain(called(node));
        if let Some(p) = part.filter(|p| p.kind() == "call_expression")
            && !members.is_empty()
        {
            // The chain starts at a call. `withClient(other)` gives the bindings with one client.
            let (maker, made) = chain(called(p));
            let maker = maker.filter(|m| m.kind() == "identifier");
            if let Some(m) = maker
                && let Some(known) = names.get(&m.text())
            {
                let path: Vec<String> = known.iter().chain(&made).cloned().collect();
                if path == ["withClient"]
                    && let Some(id) = bound(bindings, &members)
                    && !shadowed(scopes, m, &m.text())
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
            && !shadowed(scopes, start, &start.text())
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
    let scopes = &Scopes::new(root);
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
        let Some(function) = called(call) else {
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
        if shadowed(scopes, head, &head.text()) {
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
            "identifier" => match function_named(scopes, argument, &argument.text()) {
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
fn function_named<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> Option<(N<'a>, String)> {
    let Bound::Value(value, _) = bound_to(scopes, node, name) else {
        return None;
    };
    value
        .is(&[
            "function_declaration",
            "function_expression",
            "function",
            "arrow_function",
        ])
        .then(|| {
            let own = value.field("name").map(N::text);
            (value, own.unwrap_or_else(|| name.to_string()))
        })
}

/// The innermost scope around `node` that declares `name`, or the program.
fn declaring<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> N<'a> {
    let mut scope = node;
    while let Some(part) = scope.parent() {
        scope = part;
        // An `export` is no scope, and the cases of a switch are one block.
        let none = scope.is(&["export_statement", "switch_case", "switch_default"]);
        if scope.kind() == "program" || !none && declares(scopes, scope, node, name) {
            break;
        }
    }
    // A `var` in a block belongs to the function or the program around it,
    // with each other `var` of the name there.
    if scopes.of(scope, declared_in).block_vars.contains(name) {
        while let Some(owner) = scope.parent() {
            scope = owner;
            if owner.kind() == "program" || owner.is(&FUNCTIONS) {
                break;
            }
        }
    }
    scope
}

/// What `name` is at `node`, in the innermost scope that declares it.
pub(super) fn bound_to<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> Bound<'a> {
    let scope = declaring(scopes, node, name);
    // A binding of the same name in an inner scope counts too.
    if scopes.uses(uses).written(name, scope) {
        return Bound::Other;
    }
    let declared = scopes.of(scope, declared_in);
    let mut found = declared.bindings.get(name).cloned().unwrap_or_default();
    if let Some(parameters) = declared.parameters.get(name) {
        // A parameter of the function: its value comes from the caller.
        let owner = function_of(scope).unwrap_or(scope);
        let around = Lang::JavaScript.function_types();
        let mut part = node.parent();
        while let Some(p) = part.filter(|p| !p.is(around)) {
            part = p.parent();
        }
        let direct = part.is_some_and(|p| p.same(owner));
        found.extend(parameters.iter().map(|parameter| match parameter {
            Bound::Parameter(_) if !direct => Bound::Other,
            parameter => *parameter,
        }));
    }
    match found.as_slice() {
        [one] => *one,
        [] if scope.kind() == "program" => Bound::Outside,
        _ => Bound::Other,
    }
}

/// The names that the node `scope` declares, and each binding of them in it.
fn declared_in(scope: N) -> Declared {
    let mut out = Declared::default();
    let function = function_of(scope);
    // The block whose `var`s are the scope's, in any block in it.
    let hoisting = match function {
        Some(function) => function.field("body"),
        None => (scope.kind() == "program").then_some(scope),
    };
    for child in statements(scope) {
        declared(child, &mut out.names);
        if hoisting.is_none() && child.kind() == "variable_declaration" {
            declared(child, &mut out.block_vars);
        }
        let child = match child.field("declaration") {
            Some(declaration) if child.kind() == "export_statement" => declaration,
            _ => child,
        };
        if !(hoisting.is_some() && child.kind() == "variable_declaration") {
            bindings(child, scope, &mut out.bindings);
        }
    }
    let mut todo: Vec<N> = hoisting.into_iter().collect();
    while let Some(n) = todo.pop() {
        if n.kind() == "variable_declaration" {
            declared(n, &mut out.vars);
            bindings(n, scope, &mut out.bindings);
        }
        // `for (var state of all)`
        if n.kind() == "for_in_statement" && n.field("kind").is_some_and(|k| k.text() == "var") {
            let mut names = Vec::new();
            pattern_names(n.field("left"), &mut names);
            for name in names {
                out.bindings
                    .entry(name.clone())
                    .or_default()
                    .push(Bound::Other);
                out.vars.insert(name);
            }
        }
        if !n.is(&FUNCTIONS) && n.kind() != "class_body" {
            todo.extend(n.named());
        }
    }
    let owner = function.unwrap_or(scope);
    let parameters = match owner.field("parameters") {
        Some(all) => all.named(),
        None => owner.field("parameter").into_iter().collect(),
    };
    for parameter in parameters {
        let mut names = Vec::new();
        pattern_names(Some(parameter), &mut names);
        let pattern = parameter.field("left").or(parameter.field("pattern"));
        let pattern = pattern.unwrap_or(parameter);
        for name in names.into_iter().collect::<HashSet<_>>() {
            let bound = match pattern.kind() {
                "identifier" => Bound::Parameter(parameter),
                _ => taken(pattern, &name),
            };
            out.parameters.entry(name).or_default().push(bound);
        }
    }
    // The name of a function or class expression is its own, inside it.
    if scope.is(&[
        "function_expression",
        "function",
        "generator_function",
        "class",
    ]) {
        out.names.insert(text(scope.field("name")));
    }
    let mut names = Vec::new();
    match scope.kind() {
        "catch_clause" => pattern_names(scope.field("parameter"), &mut names),
        "for_in_statement" if scope.field("kind").is_some() => {
            pattern_names(scope.field("left"), &mut names);
        }
        _ => {}
    }
    out.names.extend(names);
    out
}

/// The key that a pattern takes `name` from: `call` of `{ call: name }`, `{ name }`.
fn taken<'a>(pattern: N<'a>, name: &str) -> Bound<'a> {
    let key = pattern.walk().find_map(|part| match part.kind() {
        "shorthand_property_identifier_pattern" if part.text() == name => Some(part),
        "pair_pattern" => {
            let value = part.field("value")?;
            let value = value.field("left").unwrap_or(value);
            (value.kind() == "identifier" && value.text() == name)
                .then(|| part.field("key"))
                .flatten()
        }
        _ => None,
    });
    key.map_or(Bound::Other, Bound::Field)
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

/// The bindings that a statement of `scope` makes, into `out`.
fn bindings<'a>(statement: N<'a>, scope: N<'a>, out: &mut HashMap<String, Vec<Bound<'a>>>) {
    let mut add = |name: String, bound| out.entry(name).or_default().push(bound);
    match statement.kind() {
        "function_declaration" => {
            add(
                text(statement.field("name")),
                Bound::Value(statement, scope),
            );
        }
        "lexical_declaration" | "variable_declaration" => {
            for declarator in statement.named() {
                if declarator.kind() != "variable_declarator" {
                    continue;
                }
                let Some(target) = declarator.field("name") else {
                    continue;
                };
                let value = declarator.field("value");
                if target.kind() == "identifier" {
                    let bound = value.map_or(Bound::Other, |value| Bound::Value(value, scope));
                    add(target.text(), bound);
                    continue;
                }
                // `const { SAVE } = require('./ids')` is an import.
                let import = required(value).is_some();
                let mut names = Vec::new();
                pattern_names(Some(target), &mut names);
                for name in names.into_iter().collect::<HashSet<_>>() {
                    let bound = match import {
                        true => Bound::Outside,
                        false => taken(target, &name),
                    };
                    add(name, bound);
                }
            }
        }
        "generator_function_declaration" | "class_declaration" => {
            add(text(statement.field("name")), Bound::Other);
        }
        _ => {}
    }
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
fn shadowed<'a>(scopes: &Scopes<'a>, node: N<'a>, name: &str) -> bool {
    let mut part = node.parent();
    while let Some(scope) = part.filter(|p| p.kind() != "program") {
        if declares(scopes, scope, node, name) {
            return true;
        }
        part = scope.parent();
    }
    false
}

/// The scope `scope` around `node` declares `name` (see [`shadowed`]).
fn declares<'a>(scopes: &Scopes<'a>, scope: N<'a>, node: N<'a>, name: &str) -> bool {
    let declared = scopes.of(scope, declared_in);
    if declared.names.contains(name) {
        return true;
    }
    let (parameter, var) = (
        declared.parameters.contains_key(name),
        declared.vars.contains(name),
    );
    // A computed key of a method (`[state.set({})](state) {}`) is outside
    // the scope of its parameters. A default value of a parameter does not
    // see the `var`s of the body.
    scope.is(&FUNCTIONS)
        && (parameter || var)
        && !scope.field("name").is_some_and(|key| within(node, key))
        && (parameter || scope.field("body").is_some_and(|body| within(node, body)))
}

/// The names that a statement declares in its block.
fn declared(node: N, out: &mut HashSet<String>) {
    match node.kind() {
        "lexical_declaration" | "variable_declaration" => {
            let mut names = Vec::new();
            for declarator in node.named() {
                if declarator.kind() == "variable_declarator" {
                    pattern_names(declarator.field("name"), &mut names);
                }
            }
            out.extend(names);
        }
        "function_declaration" | "generator_function_declaration" | "class_declaration" => {
            out.insert(text(node.field("name")));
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
        let Some(&kind) = node.named_without(&["comment"]).last() else {
            continue;
        };
        if kind.kind() == "generic_type"
            && text(kind.field("name")) == "Fx"
            && let Some(args) = kind.field("type_arguments")
            && let Some(&first) = args.named_without(&["comment"]).first()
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
