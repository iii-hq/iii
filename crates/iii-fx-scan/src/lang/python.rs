// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Python.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, anyhow};

use super::{Lang, Param, TypeDefinition, bound};
use crate::Bindings;
use crate::tree::{N, last_part, text, unquote};
use crate::value::{dict_set, effect_field, effect_kind, value_of};

/// The package of the library of `fx::generate`.
const LIBRARY: &str = "worker_clients";

pub(super) fn engine_calls<'a>(root: N<'a>) -> Vec<(N<'a>, Option<N<'a>>)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call" {
            continue;
        }
        let Some(function) = node.field("function") else {
            continue;
        };
        if function.kind() != "attribute"
            || !["call", "trigger"].contains(&text(function.field("attribute")).as_str())
        {
            continue;
        }
        let args = Lang::Python.call_args(node);
        let Some(first) = args.first().filter(|a| a.kind() == "dictionary") else {
            continue;
        };
        for pair in first.named() {
            if pair.kind() == "pair" && unquote(pair.field("key")).as_deref() == Some("function_id")
            {
                out.push((node, pair.field("value")));
            }
        }
    }
    out
}

pub(super) fn constants(root: N) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "assignment" {
            continue;
        }
        let value = unquote(node.field("right"));
        let left = node.field("left");
        if let (Some(value), Some(left)) = (value, left)
            && left.kind() == "identifier"
        {
            out.push((left.text(), value));
        }
    }
    out
}

pub(super) fn function_name(node: N) -> Option<String> {
    let parent = node.parent()?;
    (parent.kind() == "assignment").then(|| text(parent.field("left")))
}

/// The parameters of a function, without `self` and `cls`. A parameter after
/// `*args` or a bare `*` has no place: a caller gives it only by its name. `/`,
/// `**kwargs` and comments are not parameters that a caller fills by place.
pub(super) fn params(node: N) -> Vec<Param> {
    let mut out = Vec::new();
    let mut keyword_only = false;
    for p in node
        .field("parameters")
        .map(|p| p.named())
        .unwrap_or_default()
    {
        // `*args: int` and `**kw: dict` are typed parameters around the splat.
        let inner = if p.kind() == "typed_parameter" {
            p.named().first().copied().unwrap_or(p)
        } else {
            p
        };
        match inner.kind() {
            "list_splat_pattern" | "keyword_separator" => {
                keyword_only = true;
                continue;
            }
            "dictionary_splat_pattern" | "positional_separator" | "comment" => continue,
            _ => {}
        }
        let name = if p.kind() != "identifier" {
            p.field("name")
        } else {
            Some(p)
        };
        let name = name.unwrap_or(p).text();
        if name == "self" || name == "cls" {
            continue;
        }
        let at = (!keyword_only).then(|| out.iter().filter(|q: &&Param| q.at.is_some()).count());
        out.push(Param {
            name,
            at,
            by_name: true,
            omissible: p.is(&["default_parameter", "typed_default_parameter"]),
        });
    }
    out
}

/// The value of the argument `key=value` of a call, or None.
pub(super) fn keyword_argument<'a>(call: N<'a>, key: &str) -> Option<N<'a>> {
    call.field("arguments")?
        .named()
        .into_iter()
        .filter(|arg| arg.kind() == "keyword_argument")
        .find(|arg| text(arg.field("name")) == key)
        .and_then(|arg| arg.field("value"))
}

pub(super) fn binding_calls<'a>(root: N<'a>, bindings: &Bindings) -> Vec<(N<'a>, String)> {
    // A call through a binding, with each form of import, of the library or of the demo module:
    //   from worker_clients import state         state.set(payload), state.set_async(payload)
    //   from worker_clients import state as s    s.set(payload)
    //   import worker_clients                    worker_clients.state.set(payload)
    //   import worker_clients as w               w.state.set(payload)
    //   from worker_clients import *             state.set(payload)
    //   from worker_clients.state import set     set(payload), with `as`
    //   import worker_clients.state as s         s.set(payload)
    //   from workers import notes                notes.get(payload)
    //   from .workers import notes               notes.get(payload)
    // And with one client: with_client(other).state.set(payload).
    // Python reads each name in NFKC: `ｓｔａｔｅ` is `state`.
    let bindings = nfkc_bindings(bindings);
    let mut names: HashMap<String, Vec<String>> = HashMap::new(); // {a name of the file: its path in the module of the bindings}
    let mut star = false;
    // The names that the module binds again after the `*`: another import, an assignment, a `def`.
    let mut rebound: HashSet<String> = HashSet::new();
    for node in root.walk() {
        let module_level = || scope_of(node).is_none();
        if node.kind() == "import_from_statement" {
            let library = library_path(&nfkc(&text(node.field("module_name"))));
            for part in node.named().into_iter().skip(1) {
                let (name, bound_as) = match part.kind() {
                    "aliased_import" => (
                        nfkc(&text(part.field("name"))),
                        nfkc(&text(part.field("alias"))),
                    ),
                    "wildcard_import" => (String::new(), String::new()),
                    _ => (nfkc(&part.text()), nfkc(&part.text())),
                };
                match &library {
                    // `from worker_clients.state import *` is not read.
                    Some(prefix) if part.kind() == "wildcard_import" => {
                        if prefix.is_empty() {
                            star = true;
                            rebound.clear();
                        }
                    }
                    Some(prefix) => {
                        let path = prefix.iter().cloned().chain([name]).collect();
                        names.insert(bound_as, path);
                    }
                    None if part.kind() != "wildcard_import" && module_level() => {
                        rebind(&mut names, &mut rebound, bound_as);
                    }
                    None => {}
                }
            }
        } else if node.kind() == "import_statement" {
            for part in node.named() {
                let aliased = part.kind() == "aliased_import";
                let name = nfkc(&if aliased {
                    text(part.field("name"))
                } else {
                    part.text()
                });
                let bound_as = if aliased {
                    nfkc(&text(part.field("alias")))
                } else {
                    name.split('.').next().unwrap_or_default().to_string()
                };
                match import_of(&name, aliased) {
                    Some(prefix) => {
                        names.insert(bound_as, prefix);
                    }
                    None if module_level() => rebind(&mut names, &mut rebound, bound_as),
                    None => {}
                }
            }
        } else {
            let mut bound_here = Vec::new();
            binds(node, &mut bound_here);
            if !bound_here.is_empty() && module_level() {
                for name in bound_here {
                    rebind(&mut names, &mut rebound, name);
                }
            }
        }
    }
    // The path of a name of the file in the module of the bindings.
    let path_of = |first: N, rest: Vec<String>| -> Option<Vec<String>> {
        let name = nfkc(&first.text());
        if shadowed(first, &name) {
            return None;
        }
        match names.get(&name) {
            Some(prefix) => Some(prefix.iter().cloned().chain(rest).collect()),
            None if star && !rebound.contains(&name) => {
                Some(std::iter::once(name).chain(rest).collect())
            }
            None => None,
        }
    };
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call" {
            continue;
        }
        // `set(payload)` after `from worker_clients.state import set` has no members.
        let (part, members) = attributes(node.field("function"));
        if let Some(p) = part.filter(|p| p.kind() == "call") {
            // The chain starts at a call. `with_client(other)` gives the bindings with one client.
            let (maker, made) = attributes(p.field("function"));
            let made = maker
                .filter(|m| m.kind() == "identifier")
                .and_then(|m| path_of(m, made));
            if made.is_some_and(|path| path == ["with_client"])
                && let Some(id) = bound(&bindings, &members)
            {
                out.push((node, id));
            }
            continue;
        }
        let Some(start) = part.filter(|p| p.kind() == "identifier") else {
            continue;
        };
        let Some(path) = path_of(start, members) else {
            continue;
        };
        if let Some(id) = bound(&bindings, &path) {
            out.push((node, id));
        }
    }
    out
}

/// A name in NFKC, as Python reads it.
fn nfkc(name: &str) -> String {
    if name.is_ascii() {
        return name.to_string();
    }
    icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
        .normalize(name)
        .into_owned()
}

/// The bindings with each name in NFKC. Two ids of one NFKC path give no name.
fn nfkc_bindings(bindings: &Bindings) -> Bindings {
    let mut names: BTreeMap<Vec<String>, Option<String>> = BTreeMap::new();
    for (path, id) in &bindings.names {
        let path = path.iter().map(|part| nfkc(part)).collect();
        names
            .entry(path)
            .and_modify(|known| {
                if known.as_ref() != Some(id) {
                    *known = None;
                }
            })
            .or_insert_with(|| Some(id.clone()));
    }
    names
        .into_iter()
        .filter_map(|(path, id)| Some((path, id?)))
        .collect()
}

/// A name that the module binds again: it is not the import of the library.
fn rebind(names: &mut HashMap<String, Vec<String>>, rebound: &mut HashSet<String>, name: String) {
    names.remove(&name);
    rebound.insert(name);
}

/// The function, lambda, class or comprehension around a node, or None in
/// the module.
fn scope_of(node: N) -> Option<N> {
    let mut part = node.parent();
    while let Some(p) = part {
        if p.is(&SCOPES) {
            return Some(p);
        }
        part = p.parent();
    }
    None
}

const SCOPES: [&str; 7] = [
    "function_definition",
    "lambda",
    "class_definition",
    "list_comprehension",
    "set_comprehension",
    "dictionary_comprehension",
    "generator_expression",
];

/// The names that one node binds in its scope: an assignment, a `for`, an
/// `as` (of `with`, `except` and `case`), `:=`, a `def` or `class`, an
/// import of another module.
fn binds(node: N, out: &mut Vec<String>) {
    match node.kind() {
        "assignment" | "augmented_assignment" | "for_statement" => targets(node.field("left"), out),
        "named_expression" => out.push(nfkc(&text(node.field("name")))),
        "as_pattern" => targets(
            node.field("alias")
                .and_then(|alias| alias.named().first().copied()),
            out,
        ),
        "function_definition" | "class_definition" => out.push(nfkc(&text(node.field("name")))),
        "import_statement" => {
            for part in node.named() {
                let aliased = part.kind() == "aliased_import";
                let name = nfkc(&if aliased {
                    text(part.field("name"))
                } else {
                    part.text()
                });
                if import_of(&name, aliased).is_none() {
                    out.push(if aliased {
                        nfkc(&text(part.field("alias")))
                    } else {
                        name.split('.').next().unwrap_or_default().to_string()
                    });
                }
            }
        }
        "import_from_statement"
            if library_path(&nfkc(&text(node.field("module_name")))).is_none() =>
        {
            for part in node.named().into_iter().skip(1) {
                match part.kind() {
                    "aliased_import" => out.push(nfkc(&text(part.field("alias")))),
                    "wildcard_import" => {}
                    _ => out.push(nfkc(&part.text())),
                }
            }
        }
        _ => {}
    }
}

/// The names of an assignment target: `a`, `a, b`, `[a, *b]`. Not `a.b` or `a[0]`.
fn targets(node: Option<N>, out: &mut Vec<String>) {
    let Some(node) = node else {
        return;
    };
    match node.kind() {
        "identifier" => out.push(nfkc(&node.text())),
        "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "list_splat_pattern"
        | "parenthesized_expression"
        | "tuple"
        | "list" => {
            for part in node.named() {
                targets(Some(part), out);
            }
        }
        _ => {}
    }
}

/// The names of the parameters of a function or a lambda.
fn parameter_names(parameters: Option<N>, out: &mut Vec<String>) {
    for part in parameters.map(|p| p.named()).unwrap_or_default() {
        let name = match part.kind() {
            "identifier" => Some(part),
            "default_parameter" | "typed_default_parameter" => part.field("name"),
            "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => part
                .named()
                .into_iter()
                .find(|n| n.kind() != "type")
                .and_then(|n| {
                    if n.kind() == "identifier" {
                        Some(n)
                    } else {
                        n.named().into_iter().find(|i| i.kind() == "identifier")
                    }
                }),
            _ => None,
        };
        if let Some(name) = name.filter(|n| n.kind() == "identifier") {
            out.push(nfkc(&name.text()));
        }
    }
}

/// A scope around `node` binds `name` again: a parameter, or an assignment,
/// a `for`, an `as`, a `def` or an import in a function around it, unless
/// `global` or `nonlocal`; a variable of a comprehension around it.
fn shadowed(node: N, name: &str) -> bool {
    let mut part = node.parent();
    while let Some(scope) = part {
        let mut local = Vec::new();
        match scope.kind() {
            "function_definition" | "lambda" => {
                parameter_names(scope.field("parameters"), &mut local);
                let mut outside = Vec::new(); // `global` and `nonlocal` names
                let mut todo: Vec<N> = scope.field("body").into_iter().collect();
                while let Some(n) = todo.pop() {
                    binds(n, &mut local);
                    if n.is(&["global_statement", "nonlocal_statement"]) {
                        outside.extend(n.named().into_iter().map(|i| nfkc(&i.text())));
                    }
                    // A nested function, class or comprehension has its own scope;
                    // its name is bound here, and `:=` in a comprehension is too.
                    if !n.is(&["function_definition", "lambda", "class_definition"]) {
                        todo.extend(n.named());
                    }
                }
                local.retain(|bound| !outside.contains(bound));
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                for clause in scope.named() {
                    if clause.kind() == "for_in_clause" {
                        targets(clause.field("left"), &mut local);
                    }
                }
            }
            _ => {}
        }
        if local.iter().any(|bound| bound == name) {
            return true;
        }
        part = scope.parent();
    }
    false
}

/// The path in the bindings of the name that `import <name>` binds (`as`:
/// `aliased`). `import worker_clients.state` binds `worker_clients`, and
/// `import worker_clients.state as s` binds `s` to `state`. None for another module.
fn import_of(name: &str, aliased: bool) -> Option<Vec<String>> {
    if aliased {
        return library_path(name);
    }
    let dotted = name.starts_with(&format!("{LIBRARY}."));
    (name == "workers" || name == LIBRARY || dotted).then(Vec::new)
}

/// The path in the bindings of a module: `worker_clients` and the demo module
/// are `[]`, `worker_clients.state` is `[state]`. None for another module.
fn library_path(module: &str) -> Option<Vec<String>> {
    match module {
        LIBRARY | "workers" | ".workers" => Some(Vec::new()),
        _ => module
            .strip_prefix(LIBRARY)?
            .strip_prefix('.')
            .map(|rest| rest.split('.').map(str::to_string).collect()),
    }
}

/// The names of a chain of attributes, in NFKC, and the node it starts at:
/// `a.b.c` is (`a`, [b, c]).
fn attributes(node: Option<N>) -> (Option<N>, Vec<String>) {
    let mut names = Vec::new();
    let mut part = node;
    while let Some(p) = part.filter(|p| p.kind() == "attribute") {
        names.insert(0, nfkc(&text(p.field("attribute"))));
        part = p.field("object");
    }
    (part, names)
}

pub(super) fn markers<'a>(root: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    // fx[E](value)
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call" {
            continue;
        }
        if let Some(function) = node.field("function")
            && function.kind() == "subscript"
            && text(function.field("value")) == "fx"
            && let Some(effect) = function.field("subscript")
        {
            out.push((node, effect));
        }
    }
    out
}

pub(super) fn type_definitions(root: N) -> Result<Vec<TypeDefinition>> {
    // class AuditLog(File):
    //     path = "/work/audit.log"
    // class Pg(Host):
    //     address = Fixed("pg.internal", 5432)
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "class_definition" {
            continue;
        }
        let kind = node
            .field("superclasses")
            .and_then(|bases| bases.named().first().copied())
            .map(|base| last_part(&base.text(), ".").to_string());
        let Some(kind) = kind else {
            continue;
        };
        // Only the fields of an effect definition are read: `MAX = 18446744073709551615`
        // in another class does not stop the scan.
        let mut fields = Vec::new();
        if effect_kind(&kind) {
            let body = node
                .field("body")
                .ok_or_else(|| anyhow!("a class without a body at line {}", node.first_line()))?;
            for statement in body.named() {
                let assignment = if statement.kind() == "expression_statement" {
                    statement.named().first().copied()
                } else {
                    None
                };
                if let Some(assignment) = assignment.filter(|a| a.kind() == "assignment") {
                    let key = text(assignment.field("left"));
                    if effect_field(&kind, &key) {
                        let value = value_of(assignment.field("right"))?;
                        dict_set(&mut fields, &key, value);
                    }
                }
            }
        }
        out.push((text(node.field("name")), kind, fields, Vec::new()));
    }
    Ok(out)
}
