// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! JavaScript and TypeScript.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;

use super::{Lang, TypeDefinition, bound};
use crate::Bindings;
use crate::tree::{N, strip_chars, text, unquote};
use crate::value::{effect_kind, value_of};

// The module of the bindings: `./workers.ts`. Python's `$` also matches before a last newline.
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
    // A call through a binding, with each form of import:
    //   import { notes } from './workers.ts'         notes.save(input)
    //   import { notes as n } from './workers.ts'    n.save(input)
    //   import * as w from './workers.ts'            w.notes.save(input)
    // And with one client: withClient(other).notes.save(input)
    let mut names: HashMap<String, Vec<String>> = HashMap::new(); // {a name of the file: its path in the module of the bindings}
    for node in root.walk() {
        let source = if node.kind() == "import_statement" {
            unquote(node.field("source"))
        } else {
            None
        };
        if !source.is_some_and(|s| WORKERS_MODULE.is_match(&s)) {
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
        let mut members = Vec::new();
        let mut part = node.field("function");
        while let Some(p) = part.filter(|p| p.kind() == "member_expression") {
            members.insert(0, text(p.field("property")));
            part = p.field("object");
        }
        if let Some(p) = part.filter(|p| p.kind() == "call_expression")
            && !members.is_empty()
        {
            // The chain starts at a call. `withClient(other)` gives the bindings with one client.
            let mut made = Vec::new();
            let mut maker = p.field("function");
            while let Some(m) = maker.filter(|m| m.kind() == "member_expression") {
                made.insert(0, text(m.field("property")));
                maker = m.field("object");
            }
            let known = maker
                .filter(|m| m.kind() == "identifier")
                .and_then(|m| names.get(&m.text()));
            if let Some(known) = known {
                let path: Vec<String> = known.iter().chain(&made).cloned().collect();
                if path == ["withClient"]
                    && let Some(id) = bound(bindings, &members)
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
        if let Some(id) = bound(bindings, &path) {
            out.push((node, id));
        }
    }
    out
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
