// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The struct that a Rust type names, and the ids that the code gives to one of
//! its fields: `Spec { function_id: "w::run".into() }`.
//!
//! Two crates, or two modules, can have a struct of the same name. A wrong
//! struct gives a wrong id, so an id comes only from the struct that the scan
//! is sure of: by the `use` and the items around the name.

use std::collections::HashSet;

use super::{At, Ids, Scanner, span_of};
use crate::lang::{Name, Span, field_of_type, impl_type, shorthand, type_name};
use crate::source::{elements, in_test_code};
use crate::tree::{N, text};

/// The most `use` that the scan follows from a name to its type.
const MOST_STEPS: usize = 16;

/// What a type names.
pub(super) enum Named<'a> {
    One(At<'a>),
    /// Surely no struct of the worker with this name.
    Other,
    Unsure,
}

/// The parts of a written type, with no generics: `["my_ui", "Spec"]`.
fn path_of(written: N) -> Vec<String> {
    let mut node = written;
    while let Some(inner) = node.field("type").filter(|_| {
        node.is(&[
            "generic_type",
            "generic_type_with_turbofish",
            "reference_type",
        ])
    }) {
        node = inner;
    }
    let text: String = node.text().split_whitespace().collect();
    text.split("::")
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// The methods that change a text: the ones of `String` with a `&mut self`. The
/// ones with `mut` in the name are not here.
const CHANGES: [&str; 18] = [
    "clear",
    "clone_from",
    "drain",
    "extend",
    "extend_from_within",
    "insert",
    "insert_str",
    "make_ascii_lowercase",
    "make_ascii_uppercase",
    "pop",
    "push",
    "push_str",
    "remove",
    "remove_matches",
    "replace_range",
    "retain",
    "split_off",
    "truncate",
];

/// How the code changes `place`, an expression `x.f`: None when it only reads it,
/// Some(None) when the scan does not know the new value. `reads`: the method,
/// called on the place, does not change it.
pub(super) fn change<'a>(place: N<'a>, reads: &dyn Fn(&str) -> bool) -> Option<Option<N<'a>>> {
    let mut node = place;
    loop {
        let parent = node.parent()?;
        let is = |field: &str| parent.field(field).is_some_and(|n| n.same(node));
        match parent.kind() {
            "parenthesized_expression" => {}
            "unary_expression" if parent.text().starts_with('*') => {}
            // `(a, x.f) = pair`
            "tuple_expression" | "array_expression" | "tuple_struct_pattern" => {
                let mut up = parent;
                while let Some(p) = up.parent().filter(|_| {
                    up.is(&[
                        "tuple_expression",
                        "array_expression",
                        "arguments",
                        "call_expression",
                        "struct_expression",
                        "field_initializer_list",
                        "field_initializer",
                    ])
                }) {
                    if p.kind() == "assignment_expression" {
                        return p.field("left").is_some_and(|l| l.same(up)).then_some(None);
                    }
                    up = p;
                }
                return None;
            }
            "assignment_expression" if is("left") => return Some(parent.field("right")),
            "compound_assignment_expr" if is("left") => return Some(None),
            "reference_expression" => {
                let mut parts = parent.children().into_iter();
                return parts
                    .any(|c| c.kind() == "mutable_specifier")
                    .then_some(None);
            }
            "field_expression" => {
                let called = parent.parent().is_some_and(|p| {
                    p.is(&["call_expression", "generic_function"])
                        && p.field("function").is_some_and(|f| f.same(parent))
                });
                return (called && !reads(&text(parent.field("field")))).then_some(None);
            }
            "let_declaration" | "let_condition" | "match_expression"
                if parent.text().contains("ref mut") =>
            {
                return Some(None);
            }
            _ => return None,
        }
        node = parent;
    }
}

impl<'a> Scanner<'a> {
    /// The struct that the type `written` of `file` names.
    pub(super) fn struct_of(&self, file: usize, written: N<'a>) -> Named<'a> {
        let mut path = path_of(written);
        let [first, ..] = path.as_slice() else {
            return Named::Unsure;
        };
        if first == "Self" {
            return match impl_type(written) {
                Some(own) if path.len() == 1 && path_of(own) != path => self.struct_of(file, own),
                _ => Named::Unsure,
            };
        }
        // Each step replaces the first name by the path of its `use`.
        for step in 0.. {
            if step == MOST_STEPS {
                return Named::Unsure;
            }
            let first = path[0].clone();
            match self.shapes.renames.named(written, &first) {
                // `#[cfg(windows)] use other::Spec;`
                Name::Import(_, _, false) => return Named::Unsure,
                Name::Import(import, ..) if import != path[..1] => {
                    // `use spec::spec;` names a module or a crate.
                    let ends = import[0] == first;
                    path.splice(..1, import);
                    if ends {
                        break;
                    }
                }
                Name::Item if path.len() == 1 => return self.nearest_struct(file, written, &first),
                Name::Globs(globs) if path.len() == 1 => {
                    let all = self.structs(&first);
                    if all.is_empty() && !self.types().has_alias(&first) {
                        return Named::Other;
                    }
                    let local = |glob: &Vec<String>| self.shapes.renames.is_local(glob);
                    if globs.is_empty() || !globs.iter().all(local) {
                        return Named::Unsure;
                    }
                    let crates: HashSet<usize> =
                        globs.iter().map(|g| self.crate_named(file, g)).collect();
                    return one(all
                        .iter()
                        .filter(|at| crates.contains(&self.crate_of[at.0])));
                }
                _ => break,
            }
            if ["crate", "self", "super"].contains(&path[0].as_str()) {
                break;
            }
        }
        if !self.shapes.renames.is_local(&path) {
            return Named::Other;
        }
        let last = &path[path.len() - 1];
        let all = self.structs(last);
        let home = self.crate_named(file, &path);
        let own: Vec<&At> = (all.iter())
            .filter(|at| self.crate_of[at.0] == home)
            .collect();
        match own.len() {
            // `pub use other::Spec` in the crate
            0 => one(all.iter()),
            1 => one(own.into_iter()),
            _ => {
                let module = path.len().checked_sub(2).map(|at| path[at].as_str());
                one(own.into_iter().filter(|at| {
                    let name = self.name(at.0).trim_end_matches("/mod.rs");
                    let name = name.trim_end_matches(".rs");
                    module.is_some_and(|m| name.rsplit('/').next() == Some(m))
                }))
            }
        }
    }

    fn structs(&self, name: &str) -> &[At<'a>] {
        self.types().structs_named(name)
    }

    /// The struct `name` of the nearest block or module around `node`.
    fn nearest_struct(&self, file: usize, node: N<'a>, name: &str) -> Named<'a> {
        let around = self.structs(name).iter().filter(|(to, item)| {
            *to == file
                && (item.parent())
                    .is_some_and(|p| p.start() <= node.start() && node.end() <= p.end())
        });
        match around.max_by_key(|(_, item)| item.parent().map(N::start)) {
            Some(&at) => Named::One(at),
            None if self.types().has_alias(name) => Named::Unsure,
            None => Named::Other,
        }
    }

    /// The crate of the first name of `path`, in `file`.
    fn crate_named(&self, file: usize, path: &[String]) -> usize {
        let own = self.crate_of[file];
        let first = path.first().map(String::as_str).unwrap_or_default();
        self.crates.get(first).copied().unwrap_or(own)
    }

    /// The ids of the field `field` of the struct `item`: what the code of its
    /// crate, and of each crate that uses it, gives the field in a struct
    /// expression and in `x.field = value`. A value that is a field of another
    /// struct is the ids of that field: `Spec { function_id: self.function_id.clone() }`.
    /// `seen`: the fields that the scan reads already.
    pub(super) fn field_ids(
        &self,
        item: At<'a>,
        field: &str,
        seen: &mut HashSet<(Span, String)>,
    ) -> Ids<'a> {
        let mut ids = Ids::default();
        let span = span_of(item.0, item.1);
        if !seen.insert((span, field.to_string())) {
            return ids;
        }
        let home = self.crate_of[item.0];
        let name = text(item.1.field("name"));
        let is_it = |named: &Named| matches!(named, Named::One(at) if span_of(at.0, at.1) == span);
        for (file, root) in self.rust_files() {
            let own = self.crate_of[file] == home;
            let sees = |from: &HashSet<usize>| from.contains(&home);
            if !own && !self.sees.get(self.crate_of[file]).is_some_and(sees) {
                continue;
            }
            // Each value; None for one that the scan does not know.
            let mut values: Vec<(N, Option<N>)> = Vec::new();
            let mut builds = false;
            for node in root.walk().filter(|n| n.kind() == "struct_expression") {
                let Some(written) = node.field("name") else {
                    continue;
                };
                let last = type_name(Some(written)).unwrap_or_default();
                let can_be = last == name
                    || last == "Self"
                    || self.types().has_alias(&last)
                    || self.shapes.renames.names_of(&name).any(|new| *new == last);
                if !can_be || in_test_code(node) {
                    continue;
                }
                let named = self.struct_of(file, written);
                if matches!(named, Named::Other) || matches!(named, Named::One(_)) && !is_it(&named)
                {
                    continue;
                }
                let sure = is_it(&named);
                builds |= sure;
                for part in node.field("body").map(elements).unwrap_or_default() {
                    let value = match part.kind() {
                        "field_initializer" if text(part.field("field")) == field => {
                            part.field("value")
                        }
                        _ => match shorthand(part).filter(|name| name.text() == field) {
                            Some(name) => Some(name),
                            None => continue,
                        },
                    };
                    values.push((part, value.filter(|_| sure)));
                }
            }
            for node in root.walk().filter(|n| n.kind() == "field_expression") {
                if text(node.field("field")) != field || in_test_code(node) {
                    continue;
                }
                let Some(changed) = change(node, &|method| {
                    !CHANGES.contains(&method) && !method.contains("mut")
                }) else {
                    continue;
                };
                // `x` of `x.field` can be of any type; `self` is of its `impl`.
                let of_self = node.field("value").is_some_and(|v| v.kind() == "self");
                let is_field = match impl_type(node).filter(|_| of_self) {
                    Some(own) => is_it(&self.struct_of(file, own)),
                    None => builds || own && changed.is_some(),
                };
                if is_field {
                    values.push((node, changed));
                }
            }
            for (at, value) in values {
                let Some(value) = value else {
                    ids.unknown.push((file, at));
                    continue;
                };
                let inner = self.langs[file].unwrap(Some(value)).unwrap_or(value);
                let read = match field_of_type(inner) {
                    Some((owner, field)) => match self.struct_of(file, owner) {
                        Named::One(item) => self.field_ids(item, &field, seen),
                        _ => Ids {
                            unknown: vec![(file, value)],
                            ..Ids::default()
                        },
                    },
                    None => self.rust_values(file, value, false),
                };
                ids.found.extend(read.found);
                ids.unknown.extend(read.unknown);
            }
        }
        ids
    }
}

/// The one struct of `all`, when there is one.
fn one<'i, 'a: 'i>(mut all: impl Iterator<Item = &'i At<'a>>) -> Named<'a> {
    match (all.next(), all.next()) {
        (Some(&at), None) => Named::One(at),
        _ => Named::Unsure,
    }
}
