// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Rust.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use regex::Regex;

use super::{BindingsCache, Id, Key, Lang, Site, TypeDefinition, bound};
use crate::Bindings;
use crate::tree::{N, last_part, starts_lower, starts_upper, strip, text, unquote, within};
use crate::value::{dict_set, effect_field, value_of};

/// The crate of the library of `fx::generate`.
const LIBRARY: &str = "worker_clients";
/// The crate of the SDK, and its attribute macro of an `fn` definition.
const SDK: [&str; 2] = ["iii_sdk", "function"];

static GENERICS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<.*").expect("a valid regex"));

pub(super) fn engine_calls<'a>(root: N<'a>) -> Vec<(N<'a>, Option<N<'a>>)> {
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() == "struct_expression" {
            let name = text(node.field("name"));
            if !["CallRequest", "TriggerRequest"].contains(&last_part(&name, "::")) {
                continue;
            }
            for item in node.field("body").map(|b| b.named()).unwrap_or_default() {
                if item.kind() == "field_initializer" && text(item.field("field")) == "function_id"
                {
                    out.push((node, item.field("value")));
                } else if item.kind() == "shorthand_field_initializer"
                    && item.text() == "function_id"
                {
                    out.push((node, Some(item)));
                }
            }
        } else if node.kind() == "call_expression"
            && node.field("function").is_some_and(request_new)
            && let Some(&first) = Lang::Rust.call_args(node).first()
        {
            out.push((node, Some(first)));
        }
    }
    out
}

/// `CallRequest::new`, `TriggerRequest::new`, and the same with a path, as `iii_sdk::CallRequest::new`.
fn request_new(function: N) -> bool {
    if function.kind() != "scoped_identifier" || text(function.field("name")) != "new" {
        return false;
    }
    let path = function.field("path");
    let path = match path {
        Some(p) if p.kind() == "scoped_identifier" => p.field("name"),
        _ => path,
    };
    path.is_some_and(|p| p.kind() == "identifier")
        && ["CallRequest", "TriggerRequest"].contains(&text(path).as_str())
}

/// "x".into(), "x".to_string(), String::from("x"), &x -> the inner value.
pub(super) fn unwrap(node: Option<N>) -> Option<N> {
    let mut node = node;
    while let Some(current) = node {
        if current.kind() == "call_expression" {
            let function = current.field("function");
            let args = Lang::Rust.call_args(current);
            if let Some(f) = function
                && f.kind() == "field_expression"
                && ["into", "to_string", "to_owned", "clone"]
                    .contains(&text(f.field("field")).as_str())
                && args.is_empty()
            {
                node = f.field("value");
                continue;
            }
            if let Some(f) = function
                && f.text().replace(' ', "") == "String::from"
                && args.len() == 1
            {
                node = Some(args[0]);
                continue;
            }
        }
        if current.kind() == "reference_expression" {
            node = current.field("value");
            continue;
        }
        return node;
    }
    node
}

pub(super) fn constants(root: N) -> Vec<(String, String)> {
    root.walk()
        .filter(|node| node.is(&["const_item", "static_item"]))
        .filter_map(|node| {
            unquote(node.field("value")).map(|value| (text(node.field("name")), value))
        })
        .collect()
}

pub(super) fn function_name(node: N) -> Option<String> {
    let parent = node.parent()?;
    (parent.kind() == "let_declaration").then(|| text(parent.field("pattern")))
}

/// `KvStore` of `KvStore`, `KvStore<T>`, `KvStore::<T>` or `crate::store::KvStore`.
pub(crate) fn type_name(node: Option<N>) -> Option<String> {
    let node = node?;
    let bare = GENERICS.replace_all(&node.text(), "").into_owned();
    let bare = strip(&bare).trim_end_matches("::");
    Some(last_part(bare, "::").to_string())
}

/// The type of the nearest `impl` (or trait) around a node, or None.
pub(crate) fn impl_of(node: N) -> Option<String> {
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| !p.is(&["impl_item", "trait_item"])) {
        parent = p.parent();
    }
    let parent = parent?;
    type_name(parent.field(if parent.kind() == "impl_item" {
        "type"
    } else {
        "name"
    }))
}

/// The trait path of the nearest `impl Trait for T` around a node, with no
/// generics: `crate::StateAdapter` of `impl crate::StateAdapter<X> for Kv`.
/// None in an `impl T`, out of an `impl`, or in a `trait` body.
pub(crate) fn impl_trait_path(node: N) -> Option<String> {
    let mut parent = node.parent();
    while let Some(p) = parent.filter(|p| !p.is(&["impl_item", "trait_item"])) {
        parent = p.parent();
    }
    let parent = parent.filter(|p| p.kind() == "impl_item")?;
    let text = parent.field("trait")?.text();
    Some(strip(&GENERICS.replace_all(&text, "")).trim().to_string())
}

// A name finds a function by how the code calls it, as rustc does:
//   f(x)       a free function, or a closure: Fn(f)
//   x.f()      a method of any type, as a trait object can be any: Method(f);
//              not a function with no `self`, which only a path calls
//   T::f(x)    the function f of `impl T`; Self is the impl around: Path(T, f)
// So `Vec::new()` or a variable named `update` finds no function of the worker.
pub(super) fn definition_keys(node: N) -> Vec<Key> {
    let name = match Lang::Rust.function_name(node) {
        Some(name) if !name.is_empty() => name,
        _ => return vec![],
    };
    let in_impl = node.kind() == "function_item"
        && node.parent().is_some_and(|body| {
            body.kind() == "declaration_list"
                && body
                    .parent()
                    .is_some_and(|item| item.is(&["impl_item", "trait_item"]))
        });
    if in_impl {
        let by_path = Key::Path(impl_of(node), name.clone());
        if !has_self(node) {
            return vec![by_path];
        }
        return vec![Key::Method(name), by_path];
    }
    vec![Key::Fn(name)]
}

/// The key of `owner::name(...)`: a type's function, or a function of a module.
fn path_key(owner: &str, name: String, at: N) -> Key {
    if owner == "Self" {
        return Key::Path(impl_of(at), name);
    }
    if starts_upper(owner) {
        return Key::Path(Some(owner.to_string()), name);
    }
    Key::Fn(name)
}

/// The names that the function around a node binds: its parameters, and each
/// `let`, `for`, closure and `match` pattern in it.
fn bindings(node: N, file: usize, cache: &BindingsCache) -> Rc<HashSet<String>> {
    let mut function = node.parent();
    while let Some(f) = function.filter(|f| f.kind() != "function_item") {
        function = f.parent();
    }
    let Some(function) = function else {
        return Rc::new(HashSet::new());
    };
    let key = (file, function.start(), function.end());
    if let Some(found) = cache.borrow().get(&key) {
        return found.clone();
    }
    let mut out = HashSet::new();
    for n in function.walk() {
        let pattern = if n.is(&[
            "let_declaration",
            "parameter",
            "for_expression",
            "let_condition",
        ]) {
            n.field("pattern")
        } else if n.is(&["closure_parameters", "match_pattern"]) {
            Some(n)
        } else {
            None
        };
        if let Some(pattern) = pattern {
            out.extend(
                pattern
                    .walk()
                    .filter(|i| i.kind() == "identifier")
                    .map(|i| i.text()),
            );
        }
    }
    let out = Rc::new(out);
    cache.borrow_mut().insert(key, out.clone());
    out
}

/// A call in the tokens of a macro: `f(`, `.f(` or `T::f(`. A name alone is a variable.
fn macro_keys(node: N) -> Vec<Key> {
    let after = node.next_sibling();
    if !after.is_some_and(|a| a.kind() == "token_tree" && a.text().starts_with('(')) {
        return vec![];
    }
    match node.prev_sibling() {
        Some(before) if before.kind() == "." => vec![Key::Method(node.text())],
        Some(before) if before.kind() == "::" => {
            let owner = text(before.prev_sibling());
            vec![path_key(&owner, node.text(), node)]
        }
        _ => vec![Key::Fn(node.text())],
    }
}

/// The keys of a name, and of the names that a `use .. as ..` of the worker
/// gives it (see [`renames`]).
pub(super) fn reference_keys(
    node: N,
    file: usize,
    cache: &BindingsCache,
    renamed: &HashMap<String, BTreeSet<String>>,
) -> Vec<Key> {
    let mut keys = written_keys(node, file, cache);
    for key in keys.clone() {
        match key {
            Key::Fn(name) => {
                keys.extend(
                    renamed
                        .get(&name)
                        .into_iter()
                        .flatten()
                        .cloned()
                        .map(Key::Fn),
                );
            }
            Key::Path(Some(owner), name) => keys.extend(
                (renamed.get(&owner).into_iter().flatten())
                    .map(|owner| path_key(owner, name.clone(), node)),
            ),
            _ => {}
        }
    }
    keys
}

fn written_keys(node: N, file: usize, cache: &BindingsCache) -> Vec<Key> {
    match node.kind() {
        "scoped_identifier" => {
            let parent = node.parent();
            if let Some(parent) = parent
                && parent.kind() == "scoped_identifier"
                && parent.field("path").is_some_and(|path| path.same(node))
            {
                return vec![]; // the start of a longer path
            }
            let path = node.field("path");
            let path_text = text(path);
            let last = last_part(&path_text, "::");
            let name = text(node.field("name"));
            let owner = if starts_upper(last) {
                type_name(path).unwrap_or_default()
            } else {
                last.to_string()
            };
            vec![path_key(&owner, name, node)] // a module of the worker: crate::store::f, store::f
        }
        "identifier" => {
            let Some(parent) = node.parent() else {
                return vec![];
            };
            if parent.is(&["scoped_identifier", "scoped_type_identifier"]) {
                return vec![];
            }
            if parent.kind() == "token_tree" {
                return macro_keys(node);
            }
            // f(..), and f::<T>(..): the callee is in a `generic_function`.
            let callee = if parent.kind() == "generic_function"
                && parent.field("function").is_some_and(|f| f.same(node))
            {
                parent
            } else {
                node
            };
            if let Some(call) = callee.parent()
                && call.kind() == "call_expression"
                && call.field("function").is_some_and(|f| f.same(callee))
            {
                return vec![Key::Fn(node.text())];
            }
            // A function as a value, as `.map(parse)`, `Ctx { save: save_file }`,
            // `let f = save_file`, `ctx.f = save_file`; a variable of the same name is not one.
            let value = parent.kind() == "arguments"
                || ["field_initializer", "let_declaration"].contains(&parent.kind())
                    && parent.field("value").is_some_and(|v| v.same(node))
                || parent.kind() == "assignment_expression"
                    && parent.field("right").is_some_and(|v| v.same(node));
            if value && !bindings(node, file, cache).contains(&node.text()) {
                return vec![Key::Fn(node.text())];
            }
            vec![]
        }
        "field_identifier" => {
            let Some(parent) = node.parent().filter(|p| p.kind() == "field_expression") else {
                return vec![];
            };
            let mut call = parent.parent();
            if let Some(c) = call.filter(|c| c.kind() == "generic_function") {
                call = c.parent();
            }
            if call.is_some_and(|c| c.kind() == "call_expression") {
                return vec![Key::Method(node.text())];
            }
            vec![]
        }
        _ => vec![],
    }
}

/// A `self` parameter: `&self`, `mut self`, or `self: &Arc<Self>`.
fn is_self(param: N) -> bool {
    param.kind() == "self_parameter"
        || (param.kind() == "parameter"
            && param
                .field("pattern")
                .is_some_and(|p| p.text().trim_start_matches("mut ").trim() == "self"))
}

/// The function has a `self` parameter.
pub(super) fn has_self(node: N) -> bool {
    node.field("parameters")
        .is_some_and(|p| p.named().into_iter().any(is_self))
}

pub(super) fn params(node: N) -> Vec<String> {
    let params = node
        .field("parameters")
        .map(|p| p.named_without(&["comment", "attribute_item"]))
        .unwrap_or_default();
    params
        .into_iter()
        .filter(|&p| !is_self(p))
        .map(|p| {
            let written = p.field("pattern").unwrap_or(p).text();
            let before_type = written.split(':').next().unwrap_or("");
            strip(&before_type.replace("mut ", "")).to_string()
        })
        .collect()
}

pub(super) fn markers<'a>(root: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    // value.fx::<E>()
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "generic_function" {
            continue;
        }
        if let Some(function) = node.field("function")
            && function.kind() == "field_expression"
            && text(function.field("field")) == "fx"
            && let Some(args) = node.field("type_arguments")
            && let Some(&first) = args.named().first()
            && let Some(marked) = node.parent()
        {
            out.push((marked, first));
        }
    }
    out
}

pub(super) fn foreign(node: N, modules: &HashSet<String>) -> bool {
    // reqwest::get, std::fs::write: the first name is a crate, not a module of the worker.
    if node.kind() != "scoped_identifier" {
        return false;
    }
    let path = text(node.field("path"));
    let first = path.split("::").next().unwrap_or("");
    starts_lower(first) && !["self", "crate", "super"].contains(&first) && !modules.contains(first)
}

/// The parts of a path: `workers :: state` is ["workers", "state"].
fn parts(node: Option<N>) -> Vec<String> {
    match node {
        Some(node) => node
            .text()
            .replace(' ', "")
            .split("::")
            .map(str::to_string)
            .collect(),
        None => vec![],
    }
}

/// The full path of the attribute path `path` at `node`: the `use` of the
/// innermost block or module around it that names its first part, else a
/// `use iii_sdk::*` there for a bare name. A module sees the names of its
/// parent only through `use super::*`.
fn resolved(node: N, path: &[String]) -> Vec<String> {
    let sdk = [SDK[0].to_string()];
    let mut part = node.parent();
    while let Some(scope) = part {
        part = scope.parent();
        let module = scope.kind() == "source_file"
            || (scope.kind() == "declaration_list"
                && scope.parent().is_some_and(|p| p.kind() == "mod_item"));
        if !module && scope.kind() != "block" {
            continue;
        }
        let mut names = HashMap::new();
        let mut globs = Vec::new();
        for child in scope.named() {
            if child.kind() == "use_declaration"
                && let Some(argument) = child.field("argument")
            {
                uses(argument, &[], &mut names, &mut globs);
            }
        }
        // `use ::iii_sdk::function` is `use iii_sdk::function`.
        for imported in names.values_mut().chain(globs.iter_mut()) {
            imported.retain(|part| !part.is_empty());
        }
        if let Some(prefix) = names.get(&path[0]) {
            return joined(prefix, path[1..].iter().cloned());
        }
        if path.len() == 1 && globs.iter().any(|glob| glob[..] == sdk[..]) {
            return joined(&sdk, path.iter().cloned());
        }
        if module && !globs.iter().any(|glob| glob[..] == ["super".to_string()]) {
            break;
        }
    }
    path.to_vec()
}

/// Each new name of a `use path as name` or an `extern crate path as name`,
/// with its path: (`config_client`, `["iii_config_client"]`). Not the names in
/// a module of tests.
pub(crate) fn renames(root: N) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for node in root.walk() {
        let mut names = HashMap::new();
        match node.kind() {
            "use_declaration" => {
                if let Some(argument) = node.field("argument") {
                    uses(argument, &[], &mut names, &mut Vec::new());
                }
            }
            "extern_crate_declaration" => {
                names.insert(text(node.field("alias")), parts(node.field("name")));
            }
            _ => continue,
        }
        if crate::scan::in_tests(node) {
            continue;
        }
        for (name, mut path) in names {
            path.retain(|part| !part.is_empty());
            // `use my_ui::{self as config_client}`
            if path.len() > 1 && path.last().is_some_and(|last| last == "self") {
                path.pop();
            }
            if !["", "_"].contains(&name.as_str()) && path.last().is_some_and(|p| *p != name) {
                out.push((name, path));
            }
        }
    }
    out
}

fn joined(prefix: &[String], rest: impl IntoIterator<Item = String>) -> Vec<String> {
    prefix.iter().cloned().chain(rest).collect()
}

fn uses(
    node: N,
    prefix: &[String],
    names: &mut HashMap<String, Vec<String>>,
    globs: &mut Vec<Vec<String>>,
) {
    match node.kind() {
        "use_as_clause" => {
            names.insert(
                text(node.field("alias")),
                joined(prefix, parts(node.field("path"))),
            );
        }
        "scoped_use_list" => {
            let inner = joined(prefix, parts(node.field("path")));
            for item in node.field("list").map(|l| l.named()).unwrap_or_default() {
                uses(item, &inner, names, globs);
            }
        }
        "use_list" => {
            for item in node.named() {
                uses(item, prefix, names, globs);
            }
        }
        "use_wildcard" => {
            globs.push(joined(
                prefix,
                parts(Some(node)).into_iter().filter(|part| part != "*"),
            ));
        }
        // state::{self}: the name `state`
        "self" if !prefix.is_empty() => {
            names.insert(prefix[prefix.len() - 1].clone(), prefix.to_vec());
        }
        _ => {
            let path = joined(prefix, parts(Some(node)));
            names.insert(path.last().cloned().unwrap_or_default(), path);
        }
    }
}

pub(super) fn binding_calls<'a>(root: N<'a>, bindings: &Bindings) -> Vec<(N<'a>, String)> {
    // A call through a binding, with each form of `use`, of the library crate
    // `worker_clients` or of the demo module `workers`:
    //   worker_clients::state::get(input)
    //   use worker_clients::{audit, state};      state::get(input)
    //   use worker_clients::audit::record;       record(event)
    //   use worker_clients::state as st;         st::get(input)
    //   use worker_clients::*;                   state::get(input)
    // And with one client: worker_clients::with_client(&other).state().get(input)
    let mut names = HashMap::new(); // {a name of the file: its path}
    let mut globs = Vec::new(); // the paths of each `use path::*`
    for node in root.walk() {
        if node.kind() == "use_declaration"
            && let Some(argument) = node.field("argument")
        {
            uses(argument, &[], &mut names, &mut globs);
        }
    }
    // A function of the file comes before a name of a `use path::*`.
    let local: HashSet<String> = root
        .named()
        .into_iter()
        .filter(|n| n.kind() == "function_item")
        .map(|n| text(n.field("name")))
        .collect();

    // The path under the root of the bindings: the crate `worker_clients`, or the demo module `workers`.
    let under_workers = |path: Vec<String>| -> Option<Vec<String>> {
        let path: Vec<String> = path
            .into_iter()
            .filter(|part| !["", "crate", "self", "super"].contains(&part.as_str()))
            .collect();
        matches!(path.first().map(String::as_str), Some(LIBRARY | "workers"))
            .then(|| path[1..].to_vec())
    };
    // The paths that the name of a called function can have, with the `use` of the file.
    let paths_of = |function: N| -> Vec<Option<Vec<String>>> {
        let called = parts(Some(function));
        let mut paths = vec![called.clone()];
        if let Some(path) = names.get(&called[0]) {
            paths.push(joined(path, called[1..].iter().cloned()));
        }
        if !(called.len() == 1 && local.contains(&called[0])) {
            paths.extend(
                globs
                    .iter()
                    .map(|glob| joined(glob, called.iter().cloned())),
            );
        }
        paths.into_iter().map(under_workers).collect()
    };

    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "call_expression" {
            continue;
        }
        let Some(function) = node.field("function") else {
            continue;
        };
        if function.kind() == "field_expression" {
            // A chain of methods on `with_client(&other)`: the bindings with one client.
            let mut methods = Vec::new();
            let mut value = Some(function);
            while let Some(v) = value.filter(|v| v.kind() == "field_expression") {
                methods.insert(0, text(v.field("field")));
                value = v
                    .field("value")
                    .filter(|inner| inner.kind() == "call_expression")
                    .and_then(|inner| inner.field("function"));
            }
            let with_client = vec!["with_client".to_string()];
            let starts = value.filter(|v| {
                v.is(&["identifier", "scoped_identifier"])
                    && paths_of(*v).contains(&Some(with_client.clone()))
            });
            // The scopes are read for a call of the library only.
            if let Some(v) = starts
                && let Some(id) = bound(bindings, &methods)
                && !shadowed(v)
            {
                out.push((node, id));
            }
            continue;
        }
        if !function.is(&["identifier", "scoped_identifier"]) {
            continue;
        }
        let id = paths_of(function)
            .into_iter()
            .flatten()
            .find_map(|path| bound(bindings, &path));
        if let Some(id) = id
            && !shadowed(function)
        {
            out.push((node, id));
        }
    }
    out
}

/// Each `fn` definition: a function item with the attribute macro `function` of the SDK:
///
/// ```text
/// #[iii_sdk::function(description = "x")]       async fn create(..)
/// use iii_sdk::function;   #[function(function_id = "orders::create")]
/// use iii_sdk::{function as define};   #[define]; use iii_sdk::*;   #[function]
/// ```
///
/// The id is `function_id = ..`, else the name of the function.
pub(super) fn fn_sites<'a>(root: N<'a>) -> Vec<Site<'a>> {
    let sdk = SDK.map(str::to_string);
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "attribute_item" {
            continue;
        }
        let Some(attribute) = node.named().into_iter().find(|n| n.kind() == "attribute") else {
            continue;
        };
        let mut path = parts(attribute.named().first().copied());
        // `::iii_sdk::function` names the crate: a `use` does not change it.
        let rooted = path.first().is_some_and(String::is_empty);
        path.retain(|part| !part.is_empty());
        let full = if rooted || path.is_empty() {
            path
        } else {
            resolved(node, &path)
        };
        if full != sdk {
            continue;
        }
        // The item of the attribute: the function after it and its other attributes.
        let mut item = node.next_sibling();
        while let Some(next) =
            item.filter(|n| n.is(&["attribute_item", "line_comment", "block_comment"]))
        {
            item = next.next_sibling();
        }
        let Some(handler) = item.filter(|n| n.kind() == "function_item") else {
            continue;
        };
        // `function_id = <value>` in the arguments of the attribute.
        let tokens = attribute
            .field("arguments")
            .map(|args| args.children())
            .unwrap_or_default();
        let written = tokens.windows(3).find_map(|three| {
            (three[0].text() == "function_id" && three[1].text() == "=").then_some(three[2])
        });
        let id = match written {
            Some(value) => Id::Written(value),
            None => Id::Inferred(text(handler.field("name"))),
        };
        out.push(Site {
            call: node,
            id,
            handler,
        });
    }
    out
}

/// A local name hides a function of a `use`: `set(x)` is not the library's
/// in `|set| set(x)`, or after `let set = ..;`. A path (`state::set`) is not a
/// local value, so a local name does not hide it.
fn shadowed(function: N) -> bool {
    if function.kind() != "identifier" {
        return false;
    }
    let name = function.text();
    let at = function.start();
    let inside = |node: Option<N>| node.is_some_and(|node| within(function, node));
    let mut part = function.parent();
    // Out of a function item, only items are seen: not the values of the
    // functions around it.
    let mut items_only = false;
    while let Some(scope) = part {
        let mut local = Vec::new();
        match scope.kind() {
            _ if items_only && scope.kind() != "block" => {}
            "function_item" => {
                for parameter in scope
                    .field("parameters")
                    .map(|p| p.named())
                    .unwrap_or_default()
                {
                    pattern_names(parameter.field("pattern"), &mut local);
                }
            }
            "closure_expression" => pattern_names(scope.field("parameters"), &mut local),
            // The pattern of `for` is in its body only: not in the value it reads.
            "for_expression" if inside(scope.field("body")) => {
                pattern_names(scope.field("pattern"), &mut local);
            }
            "match_arm" => pattern_names(scope.field("pattern"), &mut local),
            // The patterns of `if let` are in its block and in the conditions
            // after them, not in `else`.
            "if_expression" | "while_expression" => {
                let in_block = inside(scope.field("consequence").or(scope.field("body")));
                let mut todo: Vec<N> = scope.field("condition").into_iter().collect();
                while let Some(n) = todo.pop() {
                    match n.kind() {
                        "let_condition"
                            if in_block || n.end() <= at && inside(scope.field("condition")) =>
                        {
                            pattern_names(n.field("pattern"), &mut local);
                        }
                        "let_chain" => todo.extend(n.named()),
                        _ => {}
                    }
                }
            }
            "block" => {
                for statement in scope.named() {
                    match statement.kind() {
                        "let_declaration" if !items_only && statement.end() <= at => {
                            pattern_names(statement.field("pattern"), &mut local);
                        }
                        // A function of a block is its name in all of the block.
                        "function_item" => local.push(text(statement.field("name"))),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if local.contains(&name) {
            return true;
        }
        items_only |= scope.kind() == "function_item";
        part = scope.parent();
    }
    false
}

/// The names that a pattern binds: `a`, `(a, b)`, `Some(a)`, `S { a, b: c }`,
/// `ref mut a`, `a @ 1..=9`, the parameters of a closure.
fn pattern_names(node: Option<N>, out: &mut Vec<String>) {
    let Some(node) = node else {
        return;
    };
    match node.kind() {
        "identifier" | "shorthand_field_identifier" => out.push(node.text()),
        "field_pattern" => match node.field("pattern") {
            Some(pattern) => pattern_names(Some(pattern), out),
            None => pattern_names(node.field("name"), out),
        },
        "parameter" => pattern_names(node.field("pattern"), out),
        // Not the path of `Some(a)`, or the guard of a match arm.
        "tuple_struct_pattern" | "match_pattern" => {
            let skip = node.field("type").or(node.field("condition"));
            for part in node.named() {
                if !skip.is_some_and(|skip| skip.same(part)) {
                    pattern_names(Some(part), out);
                }
            }
        }
        "closure_parameters" | "tuple_pattern" | "slice_pattern" | "struct_pattern"
        | "captured_pattern" | "mut_pattern" | "ref_pattern" | "reference_pattern"
        | "or_pattern" => {
            for part in node.named() {
                pattern_names(Some(part), out);
            }
        }
        _ => {}
    }
}

pub(super) fn type_definitions(root: N) -> Result<Vec<TypeDefinition>> {
    // impl Resource for Notes { const PLACE: Place = Place::Memory { name: "notes" }; }
    // impl Function for StateGet { const ID: &str = "state::get"; }
    // impl Host for Pg { const ADDRESS: Address = Address::Fixed { host: "pg.internal", port: 5432 }; }
    let mut out = Vec::new();
    for node in root.walk() {
        if node.kind() != "impl_item" || node.field("trait").is_none() {
            continue;
        }
        let trait_name = text(node.field("trait"));
        let trait_name = last_part(&trait_name, "::");
        let name = text(node.field("type"));
        let body = node
            .field("body")
            .ok_or_else(|| anyhow!("an impl without a body at line {}", node.first_line()))?;
        let mut consts: HashMap<String, Option<N>> = HashMap::new();
        for c in body.named() {
            if c.kind() == "const_item" {
                consts.insert(text(c.field("name")), c.field("value"));
            }
        }
        let get = |key: &str| consts.get(key).copied().flatten();
        if trait_name == "Function" {
            let fields = vec![("id".to_string(), value_of(get("ID"))?)];
            out.push((name, "Function".to_string(), fields, Vec::new()));
        } else if trait_name == "Host" {
            let fields = vec![("address".to_string(), value_of(get("ADDRESS"))?)];
            out.push((name, "Host".to_string(), fields, Vec::new()));
        } else if trait_name == "Resource"
            && let Some(place) = get("PLACE").filter(|p| p.kind() == "struct_expression")
        {
            let kind = last_part(&text(place.field("name")), "::").to_string();
            let mut fields = Vec::new();
            let items = place.field("body").map(|b| b.named()).unwrap_or_default();
            for item in items {
                let key = text(item.field("field"));
                if item.kind() == "field_initializer" && effect_field(&kind, &key) {
                    let value = value_of(item.field("value"))?;
                    dict_set(&mut fields, &key, value);
                }
            }
            out.push((name, kind, fields, Vec::new()));
        }
    }
    Ok(out)
}

/// A piece of the text that a `format!` makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    Text(String),
    /// A name: a constant, or a parameter of the function around the macro.
    Name(String),
}

/// The pieces of the text of `format!(..)` (or `std::format!`, `alloc::format!`):
/// `format!("{worker}::ui-content")` is [Name(worker), Text(::ui-content)]. An
/// argument is one name or one text: `format!("{}::x", w)`, `format!("{w}::x", w = a)`.
/// None for another node, or a format that the scan does not read: a spec
/// (`{w:?}`), an escape (`\n`), a place out of the arguments, an argument that
/// is another expression (`w.name()`), or an argument that the text does not use.
pub(crate) fn format_pieces(node: N) -> Option<Vec<Piece>> {
    if node.kind() != "macro_invocation"
        || !matches!(
            node.field("macro")?.text().replace(' ', "").as_str(),
            "format" | "std::format" | "alloc::format" | "::std::format"
        )
    {
        return None;
    }
    let tree = node
        .named()
        .into_iter()
        .find(|n| n.kind() == "token_tree")?;
    let tokens = tree.children();
    let inner = tokens.get(1..tokens.len().checked_sub(1)?)?;
    let mut groups: Vec<Vec<N>> = vec![vec![]];
    for &token in inner {
        if token.kind() == "," {
            groups.push(vec![]);
        } else if let Some(last) = groups.last_mut() {
            last.push(token);
        }
    }
    if groups.last().is_some_and(Vec::is_empty) && groups.len() > 1 {
        groups.pop(); // a trailing comma
    }
    let mut groups = groups.into_iter();
    let template = match groups.next()?.as_slice() {
        [literal] if literal.kind() == "string_literal" => unquote(Some(*literal))?,
        _ => return None,
    };
    if template.contains('\\') {
        return None;
    }
    let argument = |token: N| match token.kind() {
        "identifier" => Some(Piece::Name(token.text())),
        "string_literal" => unquote(Some(token))
            .filter(|t| !t.contains('\\'))
            .map(Piece::Text),
        _ => None,
    };
    let mut positional = Vec::new();
    let mut named = HashMap::new();
    for group in groups {
        match group.as_slice() {
            [value] => positional.push(argument(*value)?),
            [name, equal, value] if name.kind() == "identifier" && equal.kind() == "=" => {
                named.insert(name.text(), argument(*value)?);
            }
            _ => return None,
        }
    }
    let mut used = vec![false; positional.len()];
    let mut used_named = HashSet::new();
    let mut next = 0;
    let mut out: Vec<Piece> = Vec::new();
    fn push(piece: Piece, out: &mut Vec<Piece>) {
        match (out.last_mut(), piece) {
            (Some(Piece::Text(before)), Piece::Text(text)) => before.push_str(&text),
            (_, piece) => out.push(piece),
        }
    }
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                push(Piece::Text("{".into()), &mut out);
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                push(Piece::Text("}".into()), &mut out);
            }
            '}' => return None,
            '{' => {
                let mut place = String::new();
                loop {
                    match chars.next()? {
                        '}' => break,
                        c => place.push(c),
                    }
                }
                let place = place.trim();
                let piece = if place.is_empty() {
                    next += 1;
                    *used.get_mut(next - 1)? = true;
                    positional[next - 1].clone()
                } else if let Ok(at) = place.parse::<usize>() {
                    *used.get_mut(at)? = true;
                    positional[at].clone()
                } else if place.chars().all(|c| c.is_alphanumeric() || c == '_')
                    && !place.starts_with(|c: char| c.is_ascii_digit())
                {
                    match named.get(place) {
                        Some(piece) => {
                            used_named.insert(place.to_string());
                            piece.clone()
                        }
                        None => Piece::Name(place.to_string()),
                    }
                } else {
                    return None; // a spec: `{w:?}`, `{:>8}`
                };
                push(piece, &mut out);
            }
            c => push(Piece::Text(c.to_string()), &mut out),
        }
    }
    // rustc refuses an argument that the text does not use.
    if used.contains(&false) || used_named.len() != named.len() {
        return None;
    }
    Some(out)
}

/// The type of the parameter `name` of `function`, through references and
/// `Arc`, `Rc` and `Box`: `Spec` of `spec: &Arc<Spec>`. None when the function
/// binds the name again, or the type is no name (`impl Trait`, a tuple).
fn parameter_type(function: N, name: &str) -> Option<String> {
    let parameter = function
        .field("parameters")?
        .named()
        .into_iter()
        .find(|p| text(p.field("pattern")) == name)?;
    let bound = function
        .walk()
        .filter(|n| {
            n.is(&["identifier", "shorthand_field_identifier"])
                && n.text() == name
                && n.parent().is_some_and(|p| {
                    p.kind().ends_with("_pattern")
                        || p.kind() == "closure_parameters"
                        || p.field("pattern").is_some_and(|pattern| pattern.same(*n))
                })
        })
        .count();
    if bound != 1 {
        return None;
    }
    let mut written = parameter.field("type")?;
    loop {
        written = match written.kind() {
            "reference_type" => written.field("type")?,
            "generic_type"
                if type_name(Some(written))
                    .is_some_and(|name| ["Arc", "Rc", "Box"].contains(&name.as_str())) =>
            {
                *written.field("type_arguments")?.named().first()?
            }
            "type_identifier" | "scoped_type_identifier" | "generic_type" => {
                return type_name(Some(written));
            }
            _ => return None,
        };
    }
}

/// The field that an id expression is: of `self` (see [`self_field`]), or of a
/// parameter of the function around, by its written type: `spec.function_id`
/// of `spec: &Spec` is (Spec, function_id).
pub(crate) fn typed_field(expression: N) -> Option<(String, String)> {
    if let Some(found) = self_field(expression) {
        return Some(found);
    }
    let value = expression
        .field("value")
        .filter(|v| expression.kind() == "field_expression" && v.kind() == "identifier")?;
    let mut function = expression.parent();
    while let Some(f) = function.filter(|f| f.kind() != "function_item") {
        function = f.parent();
    }
    let owner = parameter_type(function?, &value.text())?;
    Some((owner, text(expression.field("field"))))
}

/// The field of `self` that an id expression is, in the function around it:
/// `self.id`, or a name that a pattern on `self` binds (`let Self { id, .. } = self;`).
/// Its type is the `impl` around: (the type, the field).
fn self_field(expression: N) -> Option<(String, String)> {
    let function = {
        let mut up = expression.parent();
        while let Some(p) = up.filter(|p| p.kind() != "function_item") {
            up = p.parent();
        }
        up?
    };
    let owner = impl_of(function)?;
    if expression.kind() == "field_expression" {
        let value = expression.field("value")?;
        return (value.kind() == "self").then(|| (owner, text(expression.field("field"))));
    }
    if expression.kind() != "identifier" {
        return None;
    }
    let name = expression.text();
    for node in function.walk() {
        if node.kind() != "let_declaration"
            || node.start() > expression.start()
            || !node
                .field("value")
                .is_some_and(|v| v.text().trim_start_matches('*') == "self")
        {
            continue;
        }
        let Some(pattern) = node
            .field("pattern")
            .filter(|p| p.kind() == "struct_pattern")
        else {
            continue;
        };
        let of = type_name(pattern.field("type"));
        if !(of.as_deref() == Some("Self") || of.as_deref() == Some(owner.as_str())) {
            continue;
        }
        for field in pattern
            .named()
            .into_iter()
            .filter(|f| f.kind() == "field_pattern")
        {
            let bound = match field.field("pattern") {
                Some(bound) => bound.text(),
                None => field
                    .text()
                    .trim_start_matches("ref ")
                    .trim_start_matches("mut ")
                    .to_string(),
            };
            if bound == name {
                // A later `let` or assignment of the name before the expression gives it another value.
                let changed = function.walk().any(|other| {
                    other.start() > node.start()
                        && other.start() < expression.start()
                        && match other.kind() {
                            "let_declaration" => other.field("pattern").is_some_and(|p| {
                                p.walk()
                                    .any(|n| n.kind() == "identifier" && n.text() == name)
                            }),
                            "assignment_expression" | "compound_assignment_expr" => {
                                other.field("left").is_some_and(|l| l.text() == name)
                            }
                            _ => false,
                        }
                });
                if changed {
                    return None;
                }
                let field_name = match field.field("name") {
                    Some(n) => n.text(),
                    None => bound,
                };
                return Some((owner, field_name));
            }
        }
    }
    None
}

/// The values that the code gives the field `field` of the type `owner`: in a
/// struct expression `owner { field: value }` (`Self { .. }` in its `impl`),
/// and in `x.field = value`, where `self` is of the `impl` around and another
/// `x` can be of any type. A shorthand `owner { field }` gives the name `field`.
pub(crate) fn field_values<'a>(root: N<'a>, owner: &str, field: &str) -> Vec<N<'a>> {
    let mut out = Vec::new();
    for node in root.walk() {
        match node.kind() {
            "struct_expression" => {
                let name = type_name(node.field("name")).unwrap_or_default();
                let of_owner =
                    name == owner || (name == "Self" && impl_of(node).as_deref() == Some(owner));
                if !of_owner {
                    continue;
                }
                for item in node.field("body").map(|b| b.named()).unwrap_or_default() {
                    if item.kind() == "field_initializer" && text(item.field("field")) == field {
                        out.extend(item.field("value"));
                    } else if item.kind() == "shorthand_field_initializer" && item.text() == field {
                        out.extend(item.named().first().copied());
                    }
                }
            }
            "assignment_expression" => {
                let Some(left) = node
                    .field("left")
                    .filter(|l| l.kind() == "field_expression")
                else {
                    continue;
                };
                let other = left.field("value").is_some_and(|v| v.kind() == "self")
                    && impl_of(node).as_deref() != Some(owner);
                if text(left.field("field")) == field && !other {
                    out.extend(node.field("right"));
                }
            }
            _ => {}
        }
    }
    out
}
