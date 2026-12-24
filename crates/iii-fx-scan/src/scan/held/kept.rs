// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The rule for each function that the code of a worker keeps in a place: a
//! field, a part of an enum, a `static`.
//!
//! ```text
//! (self.f)(x), self.0(x)                      a call
//! if let Some(f) = &self.f { f(x) }           a read: `f` can be called here, or in the
//! run(&self.f, x), let Spec { f, .. } = spec  function that gets it
//! ```
//!
//! Code that calls or reads such a place gets the functions of each value of
//! the place, or the function of the worker is unread. A read counts by the
//! type of the place, so the form of the call after it is not important. The
//! other functions that the code can call are named in it, or are parameters
//! whose arguments are in the code that calls it.
//!
//! These reads run nothing: `Reload { f: self.f.clone() }`, where the function
//! goes to another field, `self.f.is_some()`, and `self.f = value`.

use super::taken::{in_closure, in_struct};
use super::*;

/// The methods that tell something of a value, and do not give it.
const TELLS: [&str; 4] = ["is_empty", "is_none", "is_some", "len"];

/// The types whose value the code can replace behind a `&`.
const CHANGED_INSIDE: [&str; 9] = [
    "ArcSwap",
    "ArcSwapOption",
    "Cell",
    "Mutex",
    "OnceCell",
    "OnceLock",
    "RefCell",
    "RwLock",
    "UnsafeCell",
];

/// The most values that the scan goes back through, from a field of a type of
/// another crate to the function in it.
const MOST_VALUES: usize = 64;

/// The type of a value that is a tuple: it has no field of a type of the worker.
const TUPLE: &str = "()";

/// The functions of a place, or None when the scan is not sure that it has all.
pub(crate) type Kept<'a> = Option<Vec<At<'a>>>;

impl<'a> Scanner<'a> {
    /// What the node `node` of the code that runs takes from a place that keeps
    /// a function. None when it takes nothing (see the module text).
    pub(in crate::scan) fn kept(&self, file: usize, node: N<'a>) -> Option<Kept<'a>> {
        if !node.is(&[
            "field_expression",
            "field_identifier",
            "field_pattern",
            "identifier",
            "integer_literal",
            "scoped_identifier",
            "shorthand_field_identifier",
            "tuple_struct_pattern",
        ]) {
            return None;
        }
        match node.kind() {
            "field_expression" => self.kept_field(file, node),
            "field_pattern" | "tuple_struct_pattern" => self.kept_part(file, node),
            _ if in_tokens(node) && follows_dot(node) => self.kept_token(file, node),
            _ => self.kept_global(file, node),
        }
    }

    fn kept_field(&self, file: usize, node: N<'a>) -> Option<Kept<'a>> {
        let field = node.field("field")?;
        let called = is_called_place(node);
        let types = self.types();
        let is_field = || types.holds(place_name(&field.text())) != Function::No;
        if !called && (is_called(field) || !takes(node, types)) {
            return None;
        }
        if !called && !is_field() {
            // A field of a type of another crate.
            return self.is_called_later(node).then_some(None);
        }
        let owner = self.search().owner(file, node.field("value")?, 8);
        let method = node.parent().filter(|p| p.kind() == "field_expression");
        let method = method.map(|p| text(p.field("field")));
        let kept = self.kept_in(file, owner, &field.text(), called, method);
        // `let f = self.f.clone(); f(x)`: it is a function, of any type.
        kept.or_else(|| self.is_called_later(node).then_some(None))
    }

    /// The value of `place` goes to a variable that the code calls.
    fn is_called_later(&self, place: N<'a>) -> bool {
        let mut up = place.parent();
        while let Some(node) = up {
            let pattern = match node.kind() {
                "let_declaration" | "let_condition" | "for_expression" => node.field("pattern"),
                "block" | "closure_expression" | "function_item" | "arguments" => return false,
                _ => None,
            };
            up = node.parent();
            let (Some(pattern), Some(function)) = (pattern, enclosing_item(node)) else {
                continue;
            };
            // `let (open, sink) = (self.open.clone(), self.sink.clone());`
            let value = node.field("value").map(N::named).unwrap_or_default();
            let names = pattern.named();
            let pattern = match value.iter().position(|part| within(place, *part)) {
                Some(part) if pattern.kind() == "tuple_pattern" && names.len() == value.len() => {
                    names[part]
                }
                _ => pattern,
            };
            let search = self.search();
            return !within(place, pattern)
                && function.walk().any(|call| {
                    let callee = (call.kind() == "call_expression")
                        .then(|| call.field("function"))
                        .flatten();
                    callee.is_some_and(|name| {
                        name.kind() == "identifier"
                            && binds(pattern, &name.text()).is_some()
                            && (search.binding(name).is_some_and(|b| within(b.at(), node))
                                // Another `let` has the name in some builds.
                                || node.kind() == "let_declaration" && sometimes(node))
                    })
                });
        }
        false
    }

    /// `(self.f)(x)` and `&x.f` in the tokens of a macro.
    fn kept_token(&self, file: usize, node: N<'a>) -> Option<Kept<'a>> {
        if self.types().holds(place_name(&node.text())) == Function::No {
            return None;
        }
        let list = node.parent()?;
        let last = node.next_sibling().is_none_or(|next| next.kind() == ")");
        let called = last
            && list.text().starts_with('(')
            && (list.next_sibling())
                .is_some_and(|next| next.kind() == "token_tree" && next.text().starts_with('('));
        let next = node.next_sibling();
        let tells = next.is_some_and(|dot| dot.kind() == ".")
            && (next.and_then(N::next_sibling)).is_some_and(|m| TELLS.contains(&m.text().as_str()));
        if !called && (is_called(node) && node.kind() != "integer_literal" || tells) {
            return None;
        }
        let value = node.prev_sibling()?.prev_sibling()?;
        let alone = value
            .prev_sibling()
            .is_none_or(|before| before.kind() != ".");
        let owner = (alone.then(|| self.search().owner(file, value, 8))).flatten();
        self.kept_in(file, owner, &node.text(), called, None)
    }

    /// The field `name` of a value of the type `owner`, None for a type that is
    /// not known: then each field with this name that `file` can name, and that
    /// can have the method `method`, which the code calls on it.
    fn kept_in(
        &self,
        file: usize,
        owner: Option<String>,
        name: &str,
        called: bool,
        method: Option<String>,
    ) -> Option<Kept<'a>> {
        if owner.as_deref() == Some(TUPLE) {
            return called.then_some(None);
        }
        if called && owner.is_none() {
            return Some(None);
        }
        let types = self.types();
        let name = place_name(name);
        let all = types.owners.get(name).into_iter().flatten();
        let all: Vec<&Place> = all.filter(|place| !place.of_variant).collect();
        let of_owner = |place: &&Place<'a>| Some(&place.owner) == owner.as_ref();
        let can_be = |place: &&Place<'a>| {
            // `x.path.len()` is not of a function.
            let function = || {
                matches!(place.types[..], [t] if types.is_function(t, t, 8)
                && !t.text().contains("Option"))
            };
            (self.places.as_ref()).is_none_or(|p| p.sees(file, place.file, place.access))
                && !(method.as_ref()).is_some_and(|m| !reads(m) && function())
        };
        // No field of the type: `x.f` can go through a `Deref`.
        let places: Vec<&Place> = match all.iter().any(of_owner) {
            true => all.into_iter().filter(of_owner).collect(),
            false => all.into_iter().filter(can_be).collect(),
        };
        let holds = (places.iter()).map(|place| types.of_place(place)).max();
        match holds {
            Some(Function::Yes) => {}
            Some(Function::Maybe) if !called => return self.given(&places, name),
            _ if !called => return None,
            _ => return Some(None),
        }
        let owners: HashSet<&String> = places.iter().map(|place| &place.owner).collect();
        let [owner] = Vec::from_iter(owners)[..] else {
            return Some(None);
        };
        Some(self.field_code(owner, name))
    }

    /// The functions that the code surely puts in a field of a type that the
    /// scan does not know: `client: Client::new(|x| save(x))`.
    fn given(&self, places: &[&Place<'a>], name: &str) -> Option<Kept<'a>> {
        let mut code = Vec::new();
        for place in places {
            let key = (place.owner.clone(), name.to_string());
            let known = self.given_fields.borrow().get(&key).cloned();
            let found = known.unwrap_or_else(|| {
                let mut search = self.search();
                let mut all = true;
                for (file, value) in search.each_value(&place.owner, name) {
                    if let Some(value) = value {
                        all &= search.evidence(file, value, MOST_VALUES);
                    }
                }
                let found = all.then_some(search.code);
                self.given_fields.borrow_mut().insert(key, found.clone());
                found
            });
            let Some(found) = found else {
                return Some(None);
            };
            code.extend(found);
        }
        (!code.is_empty()).then_some(Some(code))
    }

    /// `Cmd::Run { f }`, `Cmd::Run(f)`, `let Spec { f, .. } = spec`.
    fn kept_part(&self, file: usize, node: N<'a>) -> Option<Kept<'a>> {
        let types = self.types();
        let (written, name) = match node.kind() {
            "field_pattern" => (node.parent()?.field("type"), text(node.field("name"))),
            _ => (node.field("type"), "0".to_string()),
        };
        let owner = type_name(written)?;
        let owner = match owner.as_str() {
            "Self" => impl_of(node)?,
            _ => owner,
        };
        let binds = node.walk().any(|n| {
            n.is(&["identifier", "shorthand_field_identifier"])
                && !written.is_some_and(|written| within(n, written))
        });
        let places = types.owners.get(&name)?;
        // `type S = Spec;`, `use Spec as S;`
        let owners = self.types_of(file, node, owner);
        let places: Vec<&Place> = (places.iter())
            .filter(|p| owners.contains(&p.owner))
            .collect();
        match places.iter().map(|place| types.of_place(place)).max() {
            Some(Function::Yes) if binds => Some(None),
            Some(Function::Maybe) if binds => self.given(&places, &name),
            _ => None,
        }
    }

    /// The type `name` at `node`, and what a `type` or a `use .. as ..` says it is.
    fn types_of(&self, file: usize, node: N<'a>, name: String) -> HashSet<String> {
        let types = self.types();
        let mut out = HashSet::new();
        let mut todo = vec![name];
        while let Some(name) = todo.pop() {
            if out.contains(&name) {
                continue;
            }
            let aliases = types.aliases.get(&name).into_iter().flatten();
            todo.extend(aliases.filter_map(|&written| type_name(Some(written))));
            if let Some(Renamed::To(names)) = self.shapes.renames.at(file, node, &name, false) {
                todo.extend(names.into_iter().map(|(name, _)| name));
            }
            out.insert(name);
        }
        out
    }

    /// `HOOK`, `TABLE`: a `const` or a `static`.
    fn kept_global(&self, file: usize, node: N<'a>) -> Option<Kept<'a>> {
        let name = match node.kind() {
            "identifier" => node.text(),
            "scoped_identifier" => text(node.field("name")),
            _ => return None,
        };
        let types = self.types();
        let holds = |item: &N<'a>| {
            (item.field("type")).is_some_and(|written| {
                types.function(written, *item, &mut HashSet::new()) == Function::Yes
            })
        };
        // `static CFG: LazyLock<Config> = LazyLock::new(|| load())`: the first read runs it.
        let runs = |item: &N<'a>| {
            item.kind() == "static_item"
                && (item.field("value")).is_some_and(|value| value.kind() == "call_expression")
        };
        let globals = types.globals.get(&name)?;
        let held = globals.iter().any(|(_, item)| holds(item));
        if !(held || globals.iter().any(|(_, item)| runs(item))) || !is_value_name(node) {
            return None;
        }
        let search = self.search();
        if node.kind() == "identifier" && search.binding(node).is_some() {
            return None;
        }
        let mut search = search;
        let items = search.constants(file, node);
        if items.is_empty() {
            // A name that the scan cannot place can be the one with the function.
            return held.then_some(None);
        }
        for (to, item) in items {
            if !holds(&item) {
                let value = item.field("value").filter(|_| runs(&item));
                if value.is_some_and(|value| !search.evidence(to, value, MOST_VALUES)) {
                    return Some(None);
                }
                continue;
            }
            let changes = item.field("type")?.walk().any(|n| {
                n.kind() == "type_identifier" && CHANGED_INSIDE.contains(&n.text().as_str())
            });
            let mutable = item
                .children()
                .iter()
                .any(|c| c.kind() == "mutable_specifier");
            let value = item.field("value").filter(|_| !changes && !mutable);
            if value.and_then(|value| search.function(to, value)).is_none() {
                return Some(None);
            }
        }
        Some(Some(search.code))
    }
}

impl<'a> Types<'a> {
    fn of_place(&self, place: &Place<'a>) -> Function {
        let each = place.types.iter();
        each.map(|&written| self.function(written, written, &mut HashSet::new()))
            .max()
            .unwrap_or(Function::No)
    }
}

impl<'a> Search<'_, 'a> {
    /// The name of the type of the value `value`, through references and
    /// `Arc`, `Rc` and `Box`, when the scan is sure of it.
    pub(super) fn owner(&self, file: usize, value: N<'a>, depth: usize) -> Option<String> {
        let owner = self.written_owner(file, value, depth)?;
        // `use Actual as R;`, and another struct `R`.
        let two = !self.types.structs_named(&owner).is_empty()
            && (self.types.has_alias(&owner) || self.scanner.shapes.renames.gives(&owner));
        (!two).then_some(owner)
    }

    fn written_owner(&self, file: usize, value: N<'a>, depth: usize) -> Option<String> {
        let depth = depth.checked_sub(1)?;
        let of = |value: Option<N<'a>>| self.owner(file, value?, depth);
        // What each of these functions of the worker gives, when it is one type.
        let made = |made: Vec<At<'a>>| {
            let mut types = made.into_iter().map(|(_, definition)| {
                let written = named_type(definition.field("return_type")?)?;
                match written.as_str() {
                    "Self" => impl_of(definition),
                    _ => Some(written),
                }
            });
            let first = types.next()??;
            types.all(|t| t.as_ref() == Some(&first)).then_some(first)
        };
        match value.kind() {
            "self" => impl_of(value),
            "identifier" => match self.binding(value)? {
                Binding::Parameter(parameter) => named_type(parameter.field("type")?),
                Binding::Value(source) => {
                    let written = source.parent().filter(|p| {
                        p.kind() == "let_declaration"
                            && p.field("value").is_some_and(|v| v.same(source))
                    });
                    match written.and_then(|p| p.field("type")) {
                        Some(written) => named_type(written),
                        None => of(Some(source)),
                    }
                }
                // `|input: Input| ..`
                Binding::Unknown(all) => {
                    let name = value.text();
                    let mut typed = all
                        .walk()
                        .filter(|p| p.kind() == "parameter" && text(p.field("pattern")) == name);
                    named_type(typed.next()?.field("type")?)
                }
                Binding::Part(_) => None,
            },
            "parenthesized_expression" | "unary_expression" | "try_expression" => {
                of(value.named().first().copied())
            }
            "reference_expression" => of(value.field("value")),
            "tuple_expression" => Some(TUPLE.to_string()),
            "struct_expression" => match type_name(value.field("name"))?.as_str() {
                "Self" => impl_of(value),
                name => Some(name.to_string()),
            },
            "field_expression" => {
                let owner = of(value.field("value"))?;
                let places = self.types.owners.get(&text(value.field("field")))?;
                let mut own = places.iter().filter(|place| place.owner == owner);
                let (place, None) = (own.next()?, own.next()) else {
                    return None;
                };
                match place.types[..] {
                    [written] => named_type(written),
                    _ => None,
                }
            }
            "call_expression" => {
                let callee = value.field("function")?;
                let given = elements(value.field("arguments")?);
                if callee.kind() == "field_expression" {
                    let same = ["as_ref", "borrow", "clone", "deref", "to_owned", "unwrap"]
                        .contains(&text(callee.field("field")).as_str());
                    let owner = of(callee.field("value"))?;
                    if same && given.is_empty() {
                        return Some(owner);
                    }
                    let methods = self.definitions(file, callee.field("field")?);
                    let mut own = methods;
                    own.retain(|(_, method)| impl_of(*method).as_ref() == Some(&owner));
                    return made(own);
                }
                let path = callee.text();
                let mut parts = path.rsplit("::");
                let (last, owner) = (parts.next()?, parts.next());
                if owner.is_some_and(|owner| ["Arc", "Rc", "Box"].contains(&owner)) {
                    let same = ["new", "from", "clone"].contains(&last) && given.len() == 1;
                    return same.then(|| of(given.first().copied()))?;
                }
                // `Pipe::new(..)`, `installed()`
                made(self.definitions(file, callee))
            }
            _ => None,
        }
    }

    /// Adds the functions that `value` surely gives: a closure (not one that has
    /// ended, see [`super::ended`]), or the name of a function, also through a
    /// local name and the callers of the function.
    /// False when it stops before the last value (see [`MOST_VALUES`]).
    pub(super) fn evidence(&mut self, file: usize, value: N<'a>, depth: usize) -> bool {
        if !self.functions.insert(span_of(file, value)) {
            return true;
        }
        let Some(depth) = depth.checked_sub(1) else {
            return false;
        };
        let mut all = true;
        for node in value.walk() {
            if node.kind() == "closure_expression" && !self.has_ended(file, node) {
                self.code.push((file, node));
            }
            if !node.is(&["identifier", "scoped_identifier"])
                || !is_value_name(node)
                || is_called(node)
                || in_closure(node.parent(), value)
            {
                continue;
            }
            let binding = (node.kind() == "identifier").then(|| self.binding(node));
            match binding.flatten() {
                None => {
                    let found = self.definitions(file, node);
                    self.code.extend(found);
                }
                Some(binding) if within(binding.at(), value) => {}
                Some(Binding::Value(source) | Binding::Part(source)) => {
                    all &= self.evidence(file, source, depth);
                    match self.other_values(node, source) {
                        Some((others, or_item)) => {
                            for other in others {
                                all &= self.evidence(file, other, depth);
                            }
                            if or_item {
                                let found = self.definitions(file, node);
                                self.code.extend(found);
                            }
                        }
                        None => all = false,
                    }
                }
                Some(Binding::Parameter(parameter)) => {
                    let function = enclosing_item(node);
                    let data = parameter
                        .field("type")
                        .zip(function)
                        .is_none_or(|(t, scope)| {
                            self.types.function(t, scope, &mut HashSet::new()) == Function::No
                        });
                    let given = (!data).then(|| self.arguments(file, parameter)).flatten();
                    for (from, argument) in given.into_iter().flatten() {
                        all &= self.evidence(from, argument, depth);
                    }
                }
                Some(Binding::Unknown(_)) => {}
            }
        }
        all
    }
}

/// The name of the type `written`, through references, `Arc`, `Rc` and `Box`.
fn named_type(written: N) -> Option<String> {
    if written.kind() == "tuple_type" {
        return Some(TUPLE.to_string());
    }
    type_name(crate::lang::named_type(written))
}

/// The places of a tuple struct have one name.
fn place_name(field: &str) -> &str {
    let of_tuple = field.starts_with(|c: char| c.is_ascii_digit());
    if of_tuple { "0" } else { field }
}

pub(super) fn in_tokens(node: N) -> bool {
    node.parent().is_some_and(|p| p.kind() == "token_tree")
}

pub(super) fn follows_dot(node: N) -> bool {
    node.prev_sibling()
        .is_some_and(|before| before.kind() == ".")
}

/// The place `x.f` is called: `(x.f)(..)`, `x.0(..)`, `x[0](..)` is not.
fn is_called_place(place: N) -> bool {
    let of_tuple = (place.field("field")).is_some_and(|f| f.kind() == "integer_literal");
    if of_tuple
        && call_of(place).is_some_and(|call| call.field("function").is_some_and(|f| f.same(place)))
    {
        return true;
    }
    let Some(up) = place.parent() else {
        return false;
    };
    let mut node = up;
    while node.is(&["unary_expression", "reference_expression"]) {
        let Some(up) = node.parent() else {
            return false;
        };
        node = up;
    }
    node.kind() == "parenthesized_expression"
        && node.parent().is_some_and(|call| {
            call.kind() == "call_expression" && call.field("function").is_some_and(|f| f.same(node))
        })
}

/// The code takes the value of `place` out of it (see the module text).
fn takes(place: N, types: &Types) -> bool {
    let Some(parent) = place.parent() else {
        return true;
    };
    let is = |field: &str| parent.field(field).is_some_and(|n| n.same(place));
    match parent.kind() {
        "assignment_expression" => !is("left"),
        "field_expression" => !TELLS.contains(&text(parent.field("field")).as_str()),
        _ => !moves(place, types),
    }
}

/// The value of `place`, or its clone, goes to a field of a type of the worker.
fn moves(place: N, types: &Types) -> bool {
    let mut up = place.parent();
    while let Some(node) = up.filter(|n| !n.is(&["struct_expression", "block"])) {
        up = node.parent();
    }
    let name = up.and_then(|node| type_name(node.field("name")));
    in_struct(place) && name.is_some_and(|name| name == "Self" || types.named.contains(&name))
}
