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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::given::callees;
use super::{At, Scanner, span_of};
use crate::lang::{Bound, Lang, Span};
use crate::tree::{N, called, within};

/// The parameters with a function that the scan does not follow to its end.
#[derive(Default)]
pub(super) struct AllLost<'a> {
    pub(super) all: Vec<Lost<'a>>,
    /// The code that reads each place that has a value.
    readers: Vec<Vec<At<'a>>>,
    /// What a parameter gets: from the callers, and from the decorators (see
    /// [`Scanner::kept_by_decorators`]).
    given: Vec<[Vec<Given<'a>>; 2]>,
}

/// A parameter with a function that the scan does not follow to its end.
pub(super) struct Lost<'a> {
    /// Where the code keeps the value.
    pub(super) at: At<'a>,
    /// The parameter.
    pub(super) name: String,
    owner: N<'a>,
    /// See [`AllLost::given`].
    given: usize,
    /// See [`AllLost::readers`].
    place: Option<usize>,
}

/// A function or a class that a parameter gets.
struct Given<'a> {
    at: At<'a>,
    is_class: bool,
}

/// A function with a parameter, and the names in its code.
struct Inside<'a> {
    at: At<'a>,
    uses: HashMap<String, Vec<N<'a>>>,
    /// The values that the code gives a name.
    values: HashMap<String, Vec<N<'a>>>,
    /// How many parts the code has.
    size: usize,
}

/// The place that has a value: a variable of a scope, or a member.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

/// The most reasons that a function has: more of them do not change its grade.
const MOST_REASONS: usize = 5;

/// The members of a list that say nothing about the functions in it.
const COUNTS: [&str; 6] = ["clear", "delete", "discard", "has", "length", "size"];
/// The ones of one language only: `routes.index` in JavaScript can be a function of the worker.
const COUNTS_JS: [&str; 2] = ["includes", "indexOf"];
const COUNTS_PY: [&str; 3] = ["count", "index", "remove"];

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
    pub(super) fn lost(&self, registrations: &HashSet<Span>) -> AllLost<'a> {
        let mut out = AllLost::default();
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
            let params = self.given_names(file, owner);
            if params.is_empty() {
                continue;
            }
            let inside = Inside::new((file, owner));
            self.scopes[file].step(inside.size);
            for (name, is_rest) in params {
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
                    for at in self.uses_of(&inside, &text, scope) {
                        match self.goes(&inside, at, is_rest, registrations) {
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
                    let uses = self.uses_of(&inside, &name, None);
                    uses.first().copied()
                });
                let given = first.map(|first| self.functions_for((file, first)));
                let given = given.unwrap_or_default();
                let decorated = decorated.map(|(_, of)| of.clone()).unwrap_or_default();
                if given.is_empty() && decorated.is_empty() {
                    continue;
                }
                for (at, holder) in found {
                    out.all.push(Lost {
                        at: (file, at),
                        name: name.clone(),
                        owner,
                        given: out.given.len(),
                        place: None,
                    });
                    holders.push(holder);
                }
                let is_class = |at: At<'a>| self.langs[at.0].is_class(at.1);
                let with_kind = |at: At<'a>| Given {
                    at,
                    is_class: is_class(at),
                };
                self.scopes[file].step(given.len() + decorated.len());
                let given = [given, decorated].map(|of| of.into_iter().map(with_kind).collect());
                out.given.push(given);
            }
        }
        let readers = self.readers(holders.iter().flatten().cloned().collect());
        let places: HashMap<&Holder, usize> = (readers.keys().enumerate())
            .map(|(at, of)| (of, at))
            .collect();
        for (lost, holder) in out.all.iter_mut().zip(&holders) {
            lost.place = holder.as_ref().and_then(|of| places.get(of).copied());
        }
        out.readers = readers.into_values().collect();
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

    /// The uses of the name `name` in the function: the ones of its parameter, or of a variable of
    /// `scope`.
    fn uses_of(&self, inside: &Inside<'a>, name: &str, scope: Option<N<'a>>) -> Vec<N<'a>> {
        let (file, owner) = inside.at;
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let is_it = |node: &&N<'a>| match scope {
            None => lang
                .function_of(scopes, **node)
                .is_some_and(|of| of.same(owner)),
            Some(scope) => {
                let of = lang.scope_of(scopes, **node);
                of.is_none_or(|of| of.same(scope))
            }
        };
        let uses = inside.uses.get(name).into_iter().flatten();
        uses.filter(is_it).copied().collect()
    }

    /// The code is in `function`, and in no function in it.
    fn is_direct(&self, (file, function): At<'a>, node: N<'a>) -> bool {
        let around = self.function_around(file, node);
        around.is_none_or(|around| around.same(function))
    }

    /// Where the code of the function gives the value of `node`. `is_list`: the function is in a
    /// list there.
    fn goes(
        &self,
        inside: &Inside<'a>,
        mut node: N<'a>,
        mut is_list: bool,
        registrations: &HashSet<Span>,
    ) -> Goes<'a> {
        let file = inside.at.0;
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
                "binary_expression" if ["??", "||", "&&"].contains(&operator(up).as_str()) => {}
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
                            return self.goes_to(inside, *name, false);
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
                    let holder = object.and_then(|object| self.holder(inside, object));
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
                        Some(name) if !name.same(node) => self.goes_to(inside, name, is_list),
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
    fn goes_to(&self, inside: &Inside<'a>, to: N<'a>, is_list: bool) -> Goes<'a> {
        let is_name = to.is(&["private_property_identifier", "property_identifier"]);
        match to.kind() {
            _ if is_list => Goes::Lost(self.holder(inside, to)),
            "identifier" => Goes::Variable(to),
            // `const { put } = deps`
            "object_pattern" => Goes::Known,
            _ if is_name || self.langs[inside.at.0].member_key(to).is_some() => Goes::Known,
            _ => Goes::Lost(self.holder(inside, to)),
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
    /// through a variable of the function.
    fn holder(&self, inside: &Inside<'a>, object: N<'a>) -> Option<Holder> {
        let (file, owner) = inside.at;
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
                            let values = inside.values.get(&object.text());
                            let values = values.into_iter().flatten().take(MOST_STEPS);
                            let mut values: Vec<_> = values.copied().collect();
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
            let is_of_lang = match lang {
                Lang::Python => name == "keys" || COUNTS_PY.contains(&name),
                _ => COUNTS_JS.contains(&name),
            };
            return is_of_lang || COUNTS.contains(&name) || KEEPS.contains(&name);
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

    /// The code only writes the place, or gets no function of it: `items.push(put)`,
    /// `items[name] = put`, `items.get(name).push(put)`, `items = [...items, put]`.
    fn is_only_written(&self, file: usize, place: N<'a>) -> bool {
        let lang = self.langs[file];
        // The code uses a part of the place: `items = items[0]` reads it.
        let mut is_part = false;
        let mut node = place;
        while let Some(up) = node.parent() {
            // `items.get(name)` gives a part, and `items.push(put)` gives no function.
            let part = lang.member(up).filter(|(object, _)| object.same(node));
            let part = part.filter(|(_, name)| PARTS.contains(&name.as_str()));
            if part.is_none() && self.is_count(file, node) {
                return true;
            }
            let is = |field: &str| up.field(field).is_some_and(|of| of.same(node));
            node = match up.kind() {
                "binary_expression" if !["??", "||", "&&"].contains(&operator(up).as_str()) => {
                    return true;
                }
                "comparison_operator"
                | "delete_statement"
                | "expression_statement"
                | "if_statement"
                | "not_operator"
                | "unary_expression"
                | "while_statement" => {
                    return true;
                }
                "augmented_assignment_expression" if is("left") => up,
                "assignment"
                | "assignment_expression"
                | "augmented_assignment"
                | "variable_declarator" => {
                    let to = up.field("left").or(up.field("name"));
                    let is_own = |to: N| !is_part && to.text() == place.text();
                    if to.is_some_and(|to| to.same(node)) {
                        return true;
                    }
                    if !to.is_some_and(is_own) {
                        return false;
                    }
                    if up.kind() == "variable_declarator" {
                        return true;
                    }
                    // `(items = items || []).map(run)` reads it.
                    up
                }
                "array"
                | "binary_expression"
                | "list"
                | "list_splat"
                | "parenthesized_expression"
                | "spread_element" => up,
                "subscript" if is("value") => {
                    is_part = true;
                    up
                }
                "subscript_expression" if is("object") => {
                    is_part = true;
                    up
                }
                _ => {
                    let call = part.and_then(|_| up.parent());
                    let call = call.filter(|call| {
                        call.is(lang.call_types()) && called(*call).is_some_and(|of| of.same(up))
                    });
                    match call {
                        Some(call) => {
                            is_part = true;
                            call
                        }
                        None => return false,
                    }
                }
            };
        }
        false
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
                scopes.step(places.len());
                places.retain(|holder| holders.contains(holder));
                if places.is_empty() {
                    continue;
                }
                let up = node.parent();
                // `rows.map(..)` does not read a list with the name `map`.
                let is_called = up.is_some_and(|up| {
                    up.is(lang.call_types()) && called(up).is_some_and(|of| of.same(node))
                });
                // `save(items=1)`, `def save(items)` and `global items` have only the name.
                let is_name = up.is_some_and(|up| match up.kind() {
                    "keyword_argument" | "default_parameter" | "typed_default_parameter" => {
                        up.field("name").is_some_and(|of| of.same(node))
                    }
                    "global_statement" | "lambda_parameters" | "nonlocal_statement"
                    | "parameters" | "typed_parameter" => true,
                    _ => false,
                });
                if !is_called && !is_name && !self.is_only_written(file, node) {
                    for holder in places {
                        out.entry(holder).or_default().push((file, node));
                    }
                }
            }
        }
        out
    }
}

/// `??` of `a ?? b`
fn operator(node: N) -> String {
    node.field("operator").map(N::text).unwrap_or_default()
}

impl<'a> Inside<'a> {
    fn new((file, function): At<'a>) -> Self {
        let (mut uses, mut values, mut size) = (HashMap::new(), HashMap::new(), 0);
        let add = |to: &mut HashMap<String, Vec<N<'a>>>, name: N<'a>, node: N<'a>| {
            to.entry(name.text()).or_default().push(node);
        };
        for node in function.walk() {
            size += 1;
            if node.is(&["identifier", "shorthand_property_identifier"]) {
                add(&mut uses, node, node);
            }
            let to = node.field("left").or(node.field("name"));
            let value = node.field("right").or(node.field("value"));
            if let (Some(to), Some(value)) = (to.filter(|to| to.kind() == "identifier"), value) {
                add(&mut values, to, value);
            }
        }
        Inside {
            at: (file, function),
            uses,
            values,
            size,
        }
    }
}

impl<'a> AllLost<'a> {
    /// The work of [`Self::of`] for one function.
    pub(super) fn size(&self) -> usize {
        let readers = self.readers.iter().map(Vec::len);
        let given = self.given.iter().flatten().map(Vec::len);
        self.all.len() + readers.chain(given).sum::<usize>()
    }

    /// The first ones of `all` that a function with the code of `reached` can run, when the scan
    /// does not say so.
    pub(super) fn of(&self, reached: &[At<'a>]) -> Vec<usize> {
        if self.all.is_empty() {
            return vec![];
        }
        let reached = Reached::new(reached);
        let is_new = |given: &Given<'a>| match given.is_class {
            true => !reached.has_part_of(given.at, false),
            false => !reached.has(given.at),
        };
        let is_read = |readers: &Vec<At<'a>>| readers.iter().any(|at| reached.has(*at));
        let read: Vec<bool> = self.readers.iter().map(is_read).collect();
        let new = self.given.iter();
        let new: Vec<[bool; 2]> = new
            .map(|of| [0, 1].map(|by| of[by].iter().any(is_new)))
            .collect();
        let is_lost = |lost: &Lost<'a>| {
            let is_read = lost.place.is_some_and(|place| read[place]);
            let [by_caller, by_decorator] = new[lost.given];
            by_caller && (is_read || reached.has_part_of((lost.at.0, lost.owner), true))
                || by_decorator && is_read
        };
        let all = self.all.iter().enumerate();
        let lost = all.filter(|(_, lost)| is_lost(lost)).map(|(at, _)| at);
        lost.take(MOST_REASONS).collect()
    }
}

/// The code that a function reaches, for a fast look at one place. Two parts of a file have no part
/// in common, or one is in the other one.
struct Reached {
    /// The parts in each file, from the first one to the last one.
    parts: HashMap<usize, Vec<(usize, usize)>>,
    /// The ones that are in no other part.
    outer: HashMap<usize, Vec<(usize, usize)>>,
}

impl Reached {
    fn new(reached: &[At]) -> Self {
        let mut parts: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        for (file, node) in reached {
            let of = parts.entry(*file).or_default();
            of.push((node.start(), node.end()));
        }
        let mut outer: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        for (file, parts) in &mut parts {
            parts.sort_unstable();
            parts.dedup();
            let outer = outer.entry(*file).or_default();
            for part in parts {
                match outer.last_mut() {
                    Some(last) if part.0 == last.0 => last.1 = last.1.max(part.1),
                    Some(last) if part.0 < last.1 => {}
                    _ => outer.push(*part),
                }
            }
        }
        Reached { parts, outer }
    }

    /// The node is in a part.
    fn has(&self, (file, node): At) -> bool {
        self.outer.get(&file).is_some_and(|outer| {
            let after = outer.partition_point(|part| part.0 <= node.start());
            after > 0 && node.end() <= outer[after - 1].1
        })
    }

    /// A part is in the node. `is_other`: and is not the node itself.
    fn has_part_of(&self, (file, node): At, is_other: bool) -> bool {
        let of = (node.start(), node.end());
        self.parts.get(&file).is_some_and(|parts| {
            let first = parts.partition_point(|part| part.0 < of.0);
            let mut parts = parts[first..].iter().take_while(|part| part.0 < of.1);
            parts.any(|part| part.1 <= of.1 && !(is_other && *part == of))
        })
    }
}
