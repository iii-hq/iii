// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A function that a caller gives for a parameter, and that the code of JavaScript or Python keeps
//! where the scan does not follow it (see [`super::given`]):
//!
//! ```text
//! add(save)                    the call gives `save` for the parameter `put`
//! items.push(put)              `add` keeps it in a list
//! for (const item of items)    the code of another function can run `save`
//! ```

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::given::callees;
use super::{At, Scanner, span_of};
use crate::lang::{Bound, Lang, Span};
use crate::tree::{N, called, within};

/// A parameter with a function that the scan does not follow to its end.
pub(super) struct Lost<'a> {
    /// Where the code keeps the value.
    pub(super) at: At<'a>,
    /// The parameter.
    pub(super) name: String,
    owner: N<'a>,
    /// What the callers give.
    given: Vec<At<'a>>,
    /// What the decorators give: see [`Scanner::kept_by_decorators`].
    decorated: Vec<At<'a>>,
    /// The code that reads the place that has the value.
    readers: Vec<At<'a>>,
}

/// The place that has a value: a variable of a scope, or a member.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Holder {
    scope: Option<Span>,
    name: String,
}

/// Where the code gives a value.
enum Goes<'a> {
    /// The scan follows it there, or the code does not keep it.
    Known,
    Variable(N<'a>),
    Lost(Option<Holder>),
}

/// The library functions that run a function and do not keep it.
const RUNS: [&str; 17] = [
    "apply",
    "catch",
    "every",
    "filter",
    "finally",
    "find",
    "findIndex",
    "flatMap",
    "forEach",
    "map",
    "reduce",
    "replace",
    "some",
    "sort",
    "sorted",
    "submit",
    "then",
];

/// The library functions that keep a value in their object.
const KEEPS: [&str; 16] = [
    "add",
    "addEventListener",
    "addListener",
    "append",
    "appendleft",
    "extend",
    "insert",
    "on",
    "once",
    "push",
    "register",
    "set",
    "setdefault",
    "subscribe",
    "unshift",
    "use",
];

/// The members of a list or a map that give a part of it.
const PARTS: [&str; 5] = ["concat", "get", "setdefault", "slice", "values"];

/// How far the scan looks for the place that has a value.
const MOST_STEPS: usize = 16;

/// The members of a list that say nothing about the functions in it.
const COUNTS: [&str; 6] = ["clear", "delete", "discard", "has", "length", "size"];

/// Each of these reads its value as data, or runs it now.
const READS: [&str; 24] = [
    "assert_statement",
    "binary_expression",
    "comparison_operator",
    "computed_property_name",
    "delete_statement",
    "do_statement",
    "elif_clause",
    "f_string",
    "formatted_string",
    "if_clause",
    "if_statement",
    "interpolation",
    "not_operator",
    "raise_statement",
    "statement_block",
    "switch_statement",
    "template_substitution",
    "throw_statement",
    "type_arguments",
    "type_query",
    "unary_expression",
    "unary_operator",
    "update_expression",
    "while_statement",
];

impl<'a> Scanner<'a> {
    /// The parameters that get a function and that the scan does not follow to their end.
    /// `registrations`: the calls that register a function.
    pub(super) fn lost(&self, registrations: &HashSet<Span>) -> Vec<Lost<'a>> {
        let mut out: Vec<Lost> = Vec::new();
        let mut holders: Vec<Option<Holder>> = Vec::new();
        let by_decorators = self.kept_by_decorators();
        let mut owners = self.called_functions();
        let known: HashSet<Span> = owners.iter().map(|of| span_of(of.0, of.1)).collect();
        let more = by_decorators.iter().filter(|(of, _)| !known.contains(of));
        owners.extend(more.map(|(_, (owner, _))| *owner));
        for (file, owner) in owners {
            let lang = self.langs[file];
            if self.scopes[file].over() {
                break;
            }
            let mut by_decorator = by_decorators.get(&span_of(file, owner));
            for (name, is_rest) in self.given_names(file, owner) {
                let decorated = match ["self", "cls"].contains(&name.as_str()) {
                    true => None,
                    false => by_decorator.take(),
                };
                let mut seen = HashSet::new();
                let mut names = vec![(name.clone(), None, is_rest)];
                let mut found = Vec::new();
                while let Some((text, scope, is_rest)) = names.pop() {
                    if !seen.insert((text.clone(), is_rest)) {
                        continue;
                    }
                    for at in self.uses_of(file, owner, &text, scope) {
                        match self.goes((file, owner), at, is_rest, registrations) {
                            Goes::Known => {}
                            // An inner function gives it to other code, and a reach with that
                            // function has the value (see `Scanner::captured_by`).
                            Goes::Lost(None) if !is_rest && !self.is_direct((file, owner), at) => {}
                            Goes::Variable(name) => {
                                let scope = lang.scope_of(&self.scopes[file], name);
                                if scope.is_some_and(|scope| within(scope, owner)) {
                                    names.push((name.text(), scope, false));
                                }
                            }
                            Goes::Lost(holder) => found.push((at, holder)),
                        }
                    }
                }
                let first = found.first().and_then(|_| {
                    let uses = self.uses_of(file, owner, &name, None);
                    uses.first().copied()
                });
                let given = first.map(|first| self.functions_for((file, first)));
                let given = given.unwrap_or_default();
                let decorated = decorated.map(|(_, of)| of.clone()).unwrap_or_default();
                if given.is_empty() && decorated.is_empty() {
                    continue;
                }
                for (at, holder) in found {
                    out.push(Lost {
                        at: (file, at),
                        name: name.clone(),
                        owner,
                        given: given.clone(),
                        decorated: decorated.clone(),
                        readers: vec![],
                    });
                    holders.push(holder);
                }
            }
        }
        let readers = self.readers(holders.iter().flatten().cloned().collect());
        for (lost, holder) in out.iter_mut().zip(holders) {
            let of = holder.and_then(|holder| readers.get(&holder));
            let own = |at: &&At<'a>| !(at.0 == lost.at.0 && within(at.1, lost.statement()));
            lost.readers = of.into_iter().flatten().filter(own).copied().collect();
        }
        out
    }

    /// The functions and the classes that each function gets as a decorator, for its first
    /// parameter: `save` of `@register def save(x)`, and of `@register('save')` for the function
    /// that `register` gives back.
    fn kept_by_decorators(&self) -> BTreeMap<Span, (At<'a>, Vec<At<'a>>)> {
        let mut out: BTreeMap<Span, (At, Vec<At>)> = BTreeMap::new();
        for (file, root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            // A decorator of a method in TypeScript gets the class first.
            let is_kept = |of: &N| match lang {
                Lang::Python => lang.is_class(*of) || of.is(lang.function_types()),
                Lang::JavaScript => lang.is_class(*of),
                _ => false,
            };
            for node in root.walk().filter(is_kept) {
                for decorator in lang.decorators(node) {
                    if (self.held.registered).contains(&span_of(file, decorator)) {
                        continue;
                    }
                    let Some((function, calls)) = lang.decorator(decorator) else {
                        continue;
                    };
                    let mut owners = self.functions_named(file, function).functions.clone();
                    for _ in calls {
                        owners = owners.iter().flat_map(|of| self.made_in(*of)).collect();
                    }
                    for owner in owners {
                        let of = out.entry(span_of(owner.0, owner.1));
                        of.or_insert((owner, vec![])).1.push((file, node));
                    }
                }
            }
        }
        out
    }

    /// The uses of the name `name` in `owner`: the ones of its parameter, or of a variable of
    /// `scope`.
    fn uses_of(&self, file: usize, owner: N<'a>, name: &str, scope: Option<N<'a>>) -> Vec<N<'a>> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let is_it = |node: &N<'a>| {
            node.is(&["identifier", "shorthand_property_identifier"])
                && node.text() == name
                && match scope {
                    None => lang
                        .function_of(scopes, *node)
                        .is_some_and(|of| of.same(owner)),
                    Some(scope) => {
                        let of = lang.scope_of(scopes, *node);
                        of.is_none_or(|of| of.same(scope))
                    }
                }
        };
        owner.walk().filter(is_it).collect()
    }

    /// The code is in `function`, and in no function in it.
    fn is_direct(&self, (file, function): At<'a>, node: N<'a>) -> bool {
        let around = self.function_around(file, node);
        around.is_none_or(|around| around.same(function))
    }

    /// Where the code of `owner` gives the value of `node`. `is_list`: the function is in a list
    /// there.
    fn goes(
        &self,
        (file, owner): At<'a>,
        mut node: N<'a>,
        mut is_list: bool,
        registrations: &HashSet<Span>,
    ) -> Goes<'a> {
        let lang = self.langs[file];
        if !is_list && !lang.can_run(&self.scopes[file], node) {
            return Goes::Known;
        }
        let mut is_of_library = false;
        while let Some(up) = node.parent() {
            let is = |field: &str| up.field(field).is_some_and(|of| of.same(node));
            match up.kind() {
                "formal_parameters" | "required_parameter" | "optional_parameter"
                | "rest_pattern" | "parameters" | "lambda_parameters" | "typed_parameter"
                | "list_splat_pattern" => return Goes::Known,
                "ternary_expression" if is("condition") => return Goes::Known,
                "conditional_expression" if up.named().get(1).is_some_and(|of| of.same(node)) => {
                    return Goes::Known;
                }
                "binary_expression"
                    if ["??", "||", "&&"].contains(
                        &up.field("operator")
                            .map(N::text)
                            .unwrap_or_default()
                            .as_str(),
                    ) => {}
                "as_expression"
                | "await"
                | "await_expression"
                | "boolean_operator"
                | "conditional_expression"
                | "keyword_argument"
                | "list_splat"
                | "non_null_expression"
                | "parenthesized_expression"
                | "satisfies_expression"
                | "sequence_expression"
                | "spread_element"
                | "ternary_expression" => {}
                "array" | "list" | "set" | "tuple" => is_list = true,
                // `self.a, self.b = a, b`
                "expression_list" => {
                    let names = up.parent().and_then(|of| of.field("left"));
                    let names = names.filter(|of| of.is(&["pattern_list", "tuple_pattern"]));
                    let names = names.map(N::named).unwrap_or_default();
                    let values = up.named();
                    let at = values.iter().position(|of| of.same(node));
                    match at.and_then(|at| names.get(at)) {
                        Some(name) if names.len() == values.len() && !is_list => {
                            return self.goes_to((file, owner), *name, false);
                        }
                        _ => is_list = true,
                    }
                }
                "arguments" | "argument_list" => {
                    let Some(call) = up.parent() else {
                        return Goes::Known;
                    };
                    if registrations.contains(&span_of(file, call)) || self.is_handler(file, call) {
                        return Goes::Known;
                    }
                    let callee = called(call).or(call.field("constructor"));
                    let (object, name) = match callee.and_then(|of| lang.member(of)) {
                        Some((object, name)) => (Some(object), name),
                        None => (None, callee.map(N::text).unwrap_or_default()),
                    };
                    let holder = object.and_then(|object| self.holder((file, owner), object));
                    // Also when the worker has a method with the name: `this.items.add(put)`.
                    let is_other = object.is_some_and(|object| !self.is_object(file, object));
                    if is_other && KEEPS.contains(&name.as_str()) {
                        return Goes::Lost(holder);
                    }
                    // `add(...calls)` gives each one to a parameter.
                    let is_spread = node.is(&["spread_element", "list_splat"]);
                    let is_own = |(callee, _): &(N<'a>, usize)| self.is_own(file, *callee);
                    if callees(lang, call).iter().any(is_own) {
                        return match is_list && !is_spread {
                            true => Goes::Lost(None),
                            false => Goes::Known,
                        };
                    }
                    if RUNS.contains(&name.as_str()) && !is_list {
                        return Goes::Known;
                    }
                    if KEEPS.contains(&name.as_str()) && object.is_some() {
                        return Goes::Lost(holder);
                    }
                    is_of_library = true;
                    node = call;
                    continue;
                }
                "pair" => {
                    let name = up.field("key").and_then(|key| lang.key_of(key));
                    match (name, is_list) {
                        (Some(_), false) => return Goes::Known,
                        (Some(name), true) => {
                            return Goes::Lost(Some(Holder { scope: None, name }));
                        }
                        (None, _) => is_list = true,
                    }
                }
                "object" | "dictionary" if is_list => {}
                "object" | "dictionary" => return Goes::Known,
                "assignment"
                | "assignment_expression"
                | "augmented_assignment"
                | "augmented_assignment_expression"
                | "field_definition"
                | "named_expression"
                | "public_field_definition"
                | "variable_declarator" => {
                    let name = up
                        .field("left")
                        .or(up.field("name"))
                        .or(up.field("property"));
                    return match name {
                        // The value of a library call can be anything.
                        Some(name) if is_of_library && !is_list && name.kind() == "identifier" => {
                            Goes::Known
                        }
                        Some(name) if !name.same(node) => {
                            self.goes_to((file, owner), name, is_list)
                        }
                        _ => Goes::Known,
                    };
                }
                "arrow_function" | "lambda" | "return_statement" if !is_list => return Goes::Known,
                // The code calls it, or makes an object of it.
                "call" | "call_expression" | "new_expression" => return Goes::Known,
                "attribute" | "member_expression" | "subscript" | "subscript_expression" => {
                    let call = up.parent().filter(|call| {
                        call.is(lang.call_types()) && called(*call).is_some_and(|of| of.same(up))
                    });
                    match call {
                        Some(call) if is_list => {
                            node = call;
                            continue;
                        }
                        // `put.bind(null)`
                        Some(call) if lang.member(up).is_some_and(|(_, name)| name == "bind") => {
                            node = call;
                            continue;
                        }
                        _ if is_list && !self.is_count(file, node) => return Goes::Lost(None),
                        _ => return Goes::Known,
                    }
                }
                // `setTimeout(put, 10)`, `bus.emit(put)`
                "expression_statement" => {
                    return match is_of_library {
                        true => Goes::Lost(None),
                        false => Goes::Known,
                    };
                }
                kind if READS.contains(&kind) => return Goes::Known,
                // The scan does not know what a library gives: `with open(path) as file`.
                _ if is_of_library && !is_list => return Goes::Known,
                _ => return Goes::Lost(None),
            }
            node = up;
        }
        Goes::Known
    }

    /// The code gives the value to `to`: a name, a member or a pattern.
    fn goes_to(&self, owner: At<'a>, to: N<'a>, is_list: bool) -> Goes<'a> {
        let is_name = to.is(&["private_property_identifier", "property_identifier"]);
        match to.kind() {
            _ if is_list => Goes::Lost(self.holder(owner, to)),
            "identifier" => Goes::Variable(to),
            // `const { put } = deps`
            "object_pattern" => Goes::Known,
            _ if is_name || self.langs[owner.0].member_key(to).is_some() => Goes::Known,
            _ => Goes::Lost(self.holder(owner, to)),
        }
    }

    /// The code calls a function or a class of the worker.
    fn is_own(&self, file: usize, callee: N<'a>) -> bool {
        callee.is(self.langs[file].function_types())
            || !self.functions_named(file, callee).functions.is_empty()
            || !self.classes_made(file, callee).0.is_empty()
    }

    /// The object is one of a class of the worker: `this`, `self`, and `store` of
    /// `const store = new Store()`.
    fn is_object(&self, file: usize, object: N<'a>) -> bool {
        let made = match self.langs[file].bound(&self.scopes[file], object) {
            Some(Bound::Value(value, _)) => called(value).or(value.field("constructor")),
            _ => None,
        };
        ["cls", "self", "super", "super()", "this"].contains(&object.text().as_str())
            || made.is_some_and(|of| !self.classes_made(file, of).0.is_empty())
    }

    /// The place that has `object`: `items` of `items[0]`, and `subs` of `this.subs.get(name)`, also
    /// through a variable of `owner`.
    fn holder(&self, (file, owner): At<'a>, object: N<'a>) -> Option<Holder> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let mut todo = vec![object];
        for _ in 0..MOST_STEPS {
            let object = todo.pop()?;
            if let Some((_, name)) = lang.member(object) {
                return Some(Holder { scope: None, name });
            }
            let first = |of: N<'a>| of.named_without(&["comment"]).first().copied();
            let next = match object.kind() {
                "identifier" if !["self", "cls"].contains(&object.text().as_str()) => {
                    let scope = lang.scope_of(scopes, object)?;
                    if !within(scope, owner) {
                        return Some(Holder {
                            scope: Some(span_of(file, scope)),
                            name: object.text(),
                        });
                    }
                    match lang.bound(scopes, object) {
                        Some(Bound::Value(value, _)) => Some(value),
                        // `let list = all.get(name)`, and then `if (!list) { list = []; .. }`
                        Some(Bound::Other) => {
                            let name = object.text();
                            let is_it = |of: &N<'a>| {
                                let to = of.field("left").or(of.field("name"));
                                to.is_some_and(|to| to.text() == name)
                            };
                            let values = owner.walk().filter(is_it);
                            let value = |of: N<'a>| of.field("right").or(of.field("value"));
                            let mut values: Vec<_> = values.filter_map(value).collect();
                            values.reverse();
                            todo.extend(values);
                            None
                        }
                        _ => None,
                    }
                }
                "property_identifier" | "private_property_identifier" => {
                    let (scope, name) = (None, object.text());
                    return Some(Holder { scope, name });
                }
                "subscript_expression" => object.field("object"),
                "subscript" => object.field("value"),
                "call" | "call_expression" => {
                    let list = called(object).and_then(|of| lang.member(of));
                    let list = list.filter(|(_, name)| PARTS.contains(&name.as_str()));
                    list.map(|(list, _)| list)
                }
                "assignment"
                | "assignment_expression"
                | "augmented_assignment_expression"
                | "binary_expression" => object.field("left"),
                "boolean_operator" | "parenthesized_expression" => first(object),
                _ => None,
            };
            todo.extend(next);
        }
        None
    }

    /// `items.length`, `items.push`, `len(items)`, `name in items`, `Object.keys(items)`: the code
    /// gets no function of `node`.
    fn is_count(&self, file: usize, node: N<'a>) -> bool {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let Some(up) = node.parent() else {
            return false;
        };
        if let Some((_, name)) = lang.member(up) {
            let name = name.as_str();
            let is_keys = lang == Lang::Python && name == "keys";
            return is_keys || COUNTS.contains(&name) || KEEPS.contains(&name);
        }
        // A list gives its functions there, and a dictionary gives its names.
        let is_dictionary = || {
            let value = lang.bound(scopes, node);
            matches!(value, Some(Bound::Value(value, _)) if value.kind() == "dictionary")
        };
        let parts = up.children();
        let before = parts.iter().take_while(|of| !of.same(node)).last();
        if before.is_some_and(|of| of.is(&["in", "not in"])) {
            return !up.is(&["for_statement", "for_in_clause"]) || is_dictionary();
        }
        let call = up.parent().filter(|call| call.is(lang.call_types()));
        let callee = call.and_then(called).filter(|_| !lang.is_class(up));
        let callee = callee.filter(|of| !of.same(up) && !self.is_own(file, *of));
        match callee.map(N::text).as_deref() {
            Some("len" | "Object.keys") => true,
            Some("list" | "set" | "sorted" | "tuple") => is_dictionary(),
            _ => false,
        }
    }

    /// The code that reads each of these places.
    fn readers(&self, holders: BTreeSet<Holder>) -> BTreeMap<Holder, Vec<At<'a>>> {
        let mut out: BTreeMap<Holder, Vec<At>> = BTreeMap::new();
        if holders.is_empty() {
            return out;
        }
        let names: HashSet<String> = holders.iter().map(|of| of.name.clone()).collect();
        // A name at the top of a file is the same place in a file that imports it.
        let is_top =
            |of: &&Holder| (of.scope).is_some_and(|at| at == span_of(at.0, self.roots[at.0]));
        let mut tops: BTreeMap<&str, Vec<&Holder>> = BTreeMap::new();
        for holder in holders.iter().filter(is_top) {
            tops.entry(&holder.name).or_default().push(holder);
        }
        for (file, root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            if !matches!(lang, Lang::JavaScript | Lang::Python) {
                continue;
            }
            let scopes = &self.scopes[file];
            let imported = |of: N<'a>| {
                let from = lang.imported(scopes, &of.text());
                from.filter(|_| of.kind() == "identifier" && lang.is_import(scopes, of))
            };
            for node in root.walk() {
                let mut places: Vec<Holder> = Vec::new();
                let mut add = |name: &str| {
                    let of = tops.get(name).into_iter().flatten();
                    places.extend(of.map(|of| (*of).clone()));
                };
                match lang.member(node) {
                    // `import * as registry from './registry'`
                    Some((object, name)) => {
                        if tops.contains_key(name.as_str()) && imported(object).is_some() {
                            add(&name);
                        }
                        places.push(Holder { scope: None, name });
                    }
                    None if node.kind() == "identifier" => {
                        let own = node.text();
                        // `import { items as all } from './items'`
                        for (_, name) in imported(node).into_iter().flatten() {
                            add(if name == "*" { &own } else { name });
                        }
                        if names.contains(&own) {
                            let scope = lang.scope_of(scopes, node);
                            places.push(Holder {
                                scope: scope.map(|scope| span_of(file, scope)),
                                name: own,
                            });
                        }
                    }
                    None => continue,
                }
                places.retain(|holder| holders.contains(holder));
                if places.is_empty() {
                    continue;
                }
                let up = node.parent();
                let is_written = up.is_some_and(|up| {
                    let is = |field: &str| up.field(field).is_some_and(|of| of.same(node));
                    is("left") || is("name")
                });
                // `rows.map(..)` does not read a list with the name `map`.
                let is_called = up.is_some_and(|up| {
                    up.is(lang.call_types()) && called(up).is_some_and(|of| of.same(node))
                });
                if !is_written && !is_called && !self.is_count(file, node) {
                    for holder in places {
                        out.entry(holder).or_default().push((file, node));
                    }
                }
            }
        }
        out
    }
}

impl<'a> Lost<'a> {
    /// The statement that keeps the value.
    fn statement(&self) -> N<'a> {
        let mut node = self.at.1;
        while let Some(up) = node
            .parent()
            .filter(|_| !node.kind().ends_with("_statement"))
        {
            node = up;
        }
        node
    }

    /// A function with the code of `reached` can run the value, and the scan does not say so.
    pub(super) fn is_in(&self, reached: &[At<'a>], is_class: impl Fn(At<'a>) -> bool) -> bool {
        let (file, owner) = (self.at.0, self.owner);
        let has = |at: &At<'a>| reached.iter().any(|of| of.0 == at.0 && within(at.1, of.1));
        let is_new = |given: &At<'a>| match is_class(*given) {
            true => !(reached.iter()).any(|of| of.0 == given.0 && within(of.1, given.1)),
            false => !has(given),
        };
        let is_inner = |of: &At<'a>| of.0 == file && !of.1.same(owner) && within(of.1, owner);
        let is_read = self.readers.iter().any(has);
        let is_kept = is_read || reached.iter().any(is_inner);
        is_kept && self.given.iter().any(is_new) || is_read && self.decorated.iter().any(is_new)
    }
}
