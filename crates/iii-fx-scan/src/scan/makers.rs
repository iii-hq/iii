// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A member of JavaScript or Python that keeps the function that a call gave:
//!
//! ```text
//! self.put = logged(save)      `self.put(x)` runs the function in `logged`
//! self.db = connect()          `self.db.query(x)`, and `connect` gives no function
//! ```

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::names::{Named, Visited};
use super::risks::gives_data;
use super::{At, Scanner, span_of};
use crate::Doubt;
use crate::lang::{Bound, Form, Lang};
use crate::tree::{N, called, text, within};

/// How many values of a function, and how many functions, the scan reads to see that a function
/// gives no function.
const MOST_VALUES: usize = 64;
const MOST_FUNCTIONS: usize = 200;

/// The values that are no function, next to the ones of [`Form::Literal`].
const DATA: [&str; 16] = [
    "binary_operator",
    "class",
    "comparison_operator",
    "ellipsis",
    "import",
    "jsx_element",
    "jsx_self_closing_element",
    "meta_property",
    "not_operator",
    "object",
    "super",
    "this",
    "unary_expression",
    "unary_operator",
    "undefined",
    "update_expression",
];
/// The types of Python that are the ones of no function.
pub(super) const PYTHON_DATA: [&str; 6] = ["None", "bool", "bytes", "float", "int", "str"];
const MEMBERS: [&str; 4] = [
    "attribute",
    "member_expression",
    "subscript",
    "subscript_expression",
];
/// The methods that give one thing of a list.
const TAKES: [&str; 4] = ["at", "find", "pop", "shift"];
const CALLS: [&str; 2] = ["call", "call_expression"];
const ASSIGNS: [&str; 3] = [
    "assignment_expression",
    "augmented_assignment_expression",
    "named_expression",
];

impl<'a> Scanner<'a> {
    /// The code that runs when other code calls the result of a call of `function`, into `todo`.
    pub(super) fn result_of(
        &self,
        function: At<'a>,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let made = self.makers_of(function);
        for (named, calls) in &made.makers {
            if !visited.givers.insert((named.id, *calls)) {
                continue;
            }
            for &(at, keeps) in &self.givers(named).functions {
                self.of_maker(at, *calls, visited, todo);
                todo.extend(keeps.then_some(at));
            }
        }
        for &(at, calls) in &made.written {
            if self.gives(at, &mut Look::default()) == Gives::Function {
                self.of_maker(at, calls, visited, todo);
                todo.extend(self.keeps(at).then_some(at));
            }
        }
        let not_in = |to: usize, node: N<'a>| node.is(self.langs[to].function_types());
        for &(file, given) in &made.given {
            self.add_functions(file, given, todo);
            self.follow(file, given, &not_in, visited, todo);
        }
    }

    /// The functions of the worker whose code gives the function that a call of `function` gives.
    fn makers_of(&self, (file, function): At<'a>) -> Rc<Made<'a>> {
        let span = span_of(file, function);
        if let Some(known) = self.names.made_by.borrow().get(&span) {
            return known.clone();
        }
        let mut out = Made::default();
        let mut todo = vec![((file, function), 0)];
        let mut next = 0;
        while let Some(&((file, function), calls)) = todo.get(next) {
            next += 1;
            let (first, more) = first_of(function);
            let is_first = calls == 0;
            let calls = calls + more;
            if first.is(self.langs[file].function_types()) {
                out.written.push(((file, first), calls));
            }
            let named = self.functions_named(file, first);
            // `logged` of `compose(logged)(save)`, and of `wrap = compose(logged)`, `wrap(save)`
            if !self.givers(&named).is_data || self.is_of_other(file, first) {
                let is_call = |of: &N| of.is(&CALLS);
                let around = std::iter::successors(function.parent(), |of| of.parent());
                let around = around.filter(|_| !is_first).find(is_call);
                let inner = std::iter::successors(Some(function), |of| unwrapped(*of));
                let calls = around.into_iter().chain(inner.filter(is_call));
                let given = calls.filter_map(|call| call.field("arguments"));
                out.given.extend(given.map(|given| (file, given)));
            }
            out.makers.push((named, calls));
            // `wrap(save)`, for a `wrap = retry(3)` or a `self.wrap = retry(3)`
            for of in self.makers_named(file, first) {
                let is_known = |known: &(At<'a>, usize)| known.0.0 == of.0 && known.0.1.same(of.1);
                if todo.iter().any(is_known) {
                    continue;
                }
                if todo.len() == MOST_VALUES {
                    let line = first.first_line();
                    self.names.cut.borrow_mut().insert((file, line));
                    break;
                }
                todo.push((of, calls + 1));
            }
        }
        let out = Rc::new(out);
        self.names.made_by.borrow_mut().insert(span, out.clone());
        out
    }

    /// The first call with more makers than the scan reads: the code of the others is in no function.
    pub(super) fn cut_makers(&self) -> Option<Doubt> {
        let &(file, line) = self.names.cut.borrow().first()?;
        Some(Doubt {
            file: self.name(file).to_string(),
            line,
            why: format!(
                "more than {MOST_VALUES} calls can give the function that this call uses, and the \
                 scan does not read all of them, so no function of the worker is `confirmed`. Give \
                 the member with the function a name that no other member has"
            ),
            limits: true,
        })
    }

    /// The functions of `named` that give a function.
    fn givers<'n>(&self, named: &'n Named<'a>) -> &'n Givers<'a> {
        named.givers.get_or_init(|| {
            let mut out = Givers {
                is_data: !named.functions.is_empty(),
                functions: vec![],
            };
            for &at in &named.functions {
                let gives = self.gives(at, &mut Look::default());
                out.is_data &= gives == Gives::Data;
                if gives == Gives::Function {
                    out.functions.push((at, self.keeps(at)));
                }
            }
            out
        })
    }

    /// The function gives a thing that it did not make at that place, so all its code can run:
    /// `return cache.get(key)`, `return ready` for a `ready = logged(run)`.
    fn keeps(&self, (file, maker): At<'a>) -> bool {
        let lang = self.langs[file];
        let is_kept = |value: &N<'a>| {
            let scope = lang.scope_of(&self.scopes[file], *value);
            let is_own = scope.is_some_and(|scope| within(scope, maker));
            let member = called(*value).unwrap_or(*value);
            !self.put_into(file, maker, member).is_empty()
                || !is_own && !self.makers_named(file, *value).is_empty()
        };
        lang.returned(maker).iter().any(is_kept)
    }

    /// The functions of the calls that make the value of the name or the member `node`: `retry` of
    /// `wrap = retry(3)`.
    fn makers_named(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        let lang = self.langs[file];
        if let Some((_, name)) = lang.member(node) {
            return self
                .names
                .members
                .makers
                .get(&(lang, name))
                .cloned()
                .unwrap_or_default();
        }
        let makers = lang.makers_of_name(&self.scopes[file], node).into_iter();
        makers.map(|maker| (file, maker)).collect()
    }

    /// The function gives data: no call of its result can run code of the worker.
    pub(super) fn gives_only_data(&self, function: At<'a>) -> bool {
        self.gives(function, &mut Look::default()) == Gives::Data
    }

    fn gives(&self, (file, maker): At<'a>, look: &mut Look<'a>) -> Gives {
        let span = span_of(file, maker);
        if let Some(&known) = self.names.gives.borrow().get(&span) {
            return known;
        }
        let is_it = |open: &At<'a>| open.0 == file && open.1.same(maker);
        if let Some(at) = look.open.iter().position(is_it) {
            look.first = look.first.min(at);
            return Gives::Data;
        }
        if look.seen == MOST_FUNCTIONS {
            return Gives::Function;
        }
        look.seen += 1;
        let own = look.open.len();
        let first = std::mem::replace(&mut look.first, own);
        look.open.push((file, maker));
        let gives = self.gives_of((file, maker), look);
        look.open.pop();
        // Without the answer of a function around it, this one is not complete.
        let is_whole = look.first == own || gives == Gives::Function;
        look.first = look.first.min(first);
        if is_whole && look.seen < MOST_FUNCTIONS {
            self.names.gives.borrow_mut().insert(span, gives);
        }
        gives
    }

    fn gives_of(&self, (file, maker): At<'a>, look: &mut Look<'a>) -> Gives {
        let lang = self.langs[file];
        let is_data = self.states_data(file, maker);
        let inner = self.inner(file, maker);
        let params = lang.params(maker);
        let mut gives = Gives::Data;
        let mut values = lang.returned(maker);
        let mut at = 0;
        while let Some(&value) = values.get(at) {
            at += 1;
            if at > MOST_VALUES || value.is(lang.function_types()) {
                return Gives::Function;
            }
            let more = match lang.form(value) {
                Form::Literal | Form::Call(None) => continue,
                // `new Store()`, and not `new Proxy(run, ..)`, or `resolve(run)` in a new `Promise`
                Form::Call(function) if value.kind() == "new_expression" => {
                    match text(function).as_str() {
                        "Proxy" => return Gives::Function,
                        "Promise" if !is_data => return Gives::Function,
                        _ => continue,
                    }
                }
                Form::Parts(parts) => parts,
                Form::Call(Some(function)) => {
                    let given = self.given_by(file, function, look);
                    if is_data {
                        continue;
                    }
                    let mut more = match given {
                        Gives::Function => return Gives::Function,
                        Gives::Data => vec![],
                        Gives::Argument => {
                            let mut more = self.passed_on(file, value, function);
                            // `open(run).timeout(100)`: what `open` gives, with a limit.
                            let object = lang.member(function).map(|(object, _)| object);
                            more.extend(object.filter(|of| of.is(lang.call_types())));
                            more
                        }
                        Gives::Result => {
                            let mut more = Vec::new();
                            for given in lang.call_args(value) {
                                if given.is(lang.function_types()) {
                                    more.extend(lang.returned(given));
                                    continue;
                                }
                                match self.given_by(file, given, look) {
                                    Gives::Function => return Gives::Function,
                                    Gives::Result => gives = gives.max(Gives::Result),
                                    Gives::Argument | Gives::Data => {}
                                }
                            }
                            let method = method_of(function);
                            if method.is_some_and(|method| method != "then") {
                                more.extend(function.field("object"));
                            }
                            more
                        }
                    };
                    // `cache.get(key)`, also when the worker has a method `get`: the name does not
                    // say which one runs.
                    more.extend(self.put_into(file, maker, function));
                    more.extend(self.taken_from(file, maker, function));
                    more
                }
                Form::Other if value.kind() == "identifier" => {
                    let written = value.text();
                    let mut names = inner.iter().filter_map(|of| lang.function_name(*of));
                    if names.any(|name| name == written) {
                        return Gives::Function;
                    }
                    let mut given = lang.assigned(maker, &|name| name.text() == written, false);
                    if params.iter().any(|param| param.name == written) {
                        gives = gives.max(Gives::Argument);
                    } else if let Some(Bound::Value(first, scope)) =
                        lang.bound(&self.scopes[file], value)
                        && within(scope, maker)
                    {
                        given.push(first);
                    } else if given.is_empty() && !is_data && self.names_function(file, value, look)
                    {
                        return Gives::Function;
                    }
                    given
                }
                Form::Other if value.is(&ASSIGNS) => {
                    // `return this.run ??= logged(run)`
                    let value = value.field("right").or(value.field("value"));
                    value.into_iter().collect()
                }
                Form::Other if is_data || value.is(&DATA) => continue,
                Form::Other if !value.is(&MEMBERS) => return Gives::Function,
                Form::Other => match self.names_function(file, value, look) {
                    true => return Gives::Function,
                    false => self.put_into(file, maker, value),
                },
            };
            for value in more {
                if !values.iter().any(|known| known.same(value)) {
                    values.push(value);
                }
            }
        }
        gives
    }

    /// The name or the member can be a function of the worker, or keep one that a call gave.
    fn names_function(&self, file: usize, node: N<'a>, look: &mut Look<'a>) -> bool {
        let is_name = node.kind() == "identifier";
        if !is_name && self.langs[file].member(node).is_none() {
            return false;
        }
        !self.functions_named(file, node).functions.is_empty()
            || (self.makers_named(file, node).into_iter())
                .any(|(file, maker)| self.given_by(file, maker, look) == Gives::Function)
    }

    /// What a call of `function` gives.
    fn given_by(&self, file: usize, function: N<'a>, look: &mut Look<'a>) -> Gives {
        let lang = self.langs[file];
        let (function, calls) = first_of(function);
        if function.is(lang.function_types()) {
            // `(() => { .. })()`
            return self.gives((file, function), look);
        }
        let named = self.functions_named(file, function);
        let mut own = Gives::Data;
        for &of in &named.functions {
            own = own.max(self.gives(of, look));
            if own == Gives::Function {
                break;
            }
        }
        // `retry(3)(run)`, when `retry(3)` gives no function of the worker
        if calls > 0 && [Gives::Argument, Gives::Result].contains(&own) {
            own = Gives::Function;
        }
        if own == Gives::Function
            || !named.functions.is_empty() && !self.is_of_other(file, function)
        {
            return own;
        }
        own.max(self.given_by_other(file, function))
    }

    /// The member can be of an object that has no code in the worker, also when the worker has a
    /// method with its name: `limiter.wrap`, and not `this.wrap`.
    fn is_of_other(&self, file: usize, member: N<'a>) -> bool {
        const OWN: [&str; 4] = ["cls", "self", "super", "this"];
        let member = self.langs[file].member(member);
        member.is_some_and(|(object, _)| !OWN.contains(&object.text().as_str()))
    }

    /// What a call of `function` gives, when no function of the worker is known for it.
    fn given_by_other(&self, file: usize, function: N<'a>) -> Gives {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        if !self.classes_named(file, function).is_empty() || gives_data(function, lang) {
            return Gives::Data;
        }
        let method = method_of(function);
        if ["catch", "finally", "reduce", "then"].contains(&method.unwrap_or_default().as_str()) {
            return Gives::Result;
        }
        match lang.bound(scopes, function) {
            Some(Bound::Parameter(_)) => Gives::Result,
            // `const wrap = retry(3)`, and then `wrap(run)`
            Some(_) if !self.is_of_library(file, function) => Gives::Function,
            // `debounce(run)` of a library
            _ => Gives::Argument,
        }
    }

    /// The function has a type that says that it gives no function: `: string`, `: Promise<Row[]>`,
    /// `: Config` for an `interface Config { .. }` of the worker. Not the `-> str` of Python: no
    /// compiler checks it.
    fn states_data(&self, file: usize, function: N<'a>) -> bool {
        let lang = self.langs[file];
        let Some(stated) = function.field("return_type") else {
            return false;
        };
        // `return logged(run) as any`
        let returned = lang.returned(function);
        if lang != Lang::JavaScript || returned.iter().any(|of| of.kind() == "as_expression") {
            return false;
        }
        self.is_data_type(stated, false)
    }

    /// The type of TypeScript is the one of no function. `with_parts`: and it does not name a
    /// function for its parts, as `Put[]` and `Record<string, Put>` do. `any[]` is no such type.
    pub(super) fn is_data_type(&self, stated: N<'a>, with_parts: bool) -> bool {
        const HOLDERS: [&str; 7] = [
            "Array",
            "Date",
            "Map",
            "ReadonlyArray",
            "Record",
            "Set",
            "z.infer",
        ];
        let mut names = HashSet::new();
        // Each type, and if it is the one of a part.
        let mut todo = vec![(stated, false)];
        while let Some((stated, is_part)) = todo.pop() {
            let parts = stated.named_without(&["comment"]);
            let given = stated.field("type_arguments");
            let given = given.map(|given| given.named_without(&["comment"]));
            let of = |parts: Vec<N<'a>>, is_part| parts.into_iter().map(move |of| (of, is_part));
            match stated.kind() {
                "array_type" | "tuple_type" if with_parts => todo.extend(of(parts, true)),
                "array_type" | "literal_type" | "template_literal_type" | "tuple_type" => {}
                "predefined_type" => {
                    if !is_part && ["any", "object", "unknown"].contains(&stated.text().as_str()) {
                        return false;
                    }
                }
                "extends_type_clause"
                | "intersection_type"
                | "parenthesized_type"
                | "type_annotation"
                | "union_type" => todo.extend(of(parts, is_part)),
                "interface_body" | "object_type" => {
                    if parts.iter().any(|part| part.kind() == "call_signature") {
                        return false;
                    }
                }
                "generic_type" => match text(stated.field("name")).as_str() {
                    "Promise" => todo.extend(of(given.unwrap_or_default(), is_part)),
                    "z.infer" => {}
                    name if HOLDERS.contains(&name) => {
                        let given = given.filter(|_| with_parts).unwrap_or_default();
                        todo.extend(of(given, true));
                    }
                    _ => return false,
                },
                "type_identifier" => {
                    let name = stated.text();
                    let declared = self.declared_types().get(&name);
                    if HOLDERS.contains(&name.as_str()) || !names.insert((name, is_part)) {
                        continue;
                    }
                    let Some(declared) = declared else {
                        return false;
                    };
                    for named in declared {
                        let body = named.field("body").or(named.field("value"));
                        let mut parts = named.named_without(&["comment"]);
                        parts.retain(|part| part.kind() == "extends_type_clause");
                        parts.extend(body);
                        todo.extend(of(parts, is_part));
                    }
                }
                _ => return false,
            }
        }
        true
    }

    /// The interfaces and the types that the code of the worker declares, by name.
    fn declared_types(&self) -> &HashMap<String, Vec<N<'a>>> {
        self.names.types.get_or_init(|| {
            let mut out: HashMap<String, Vec<N>> = HashMap::new();
            let files = self.langs.iter().zip(&self.scopes);
            for (_, scopes) in files.filter(|(lang, _)| **lang == Lang::JavaScript) {
                let is_type = |of: &N| of.is(&["interface_declaration", "type_alias_declaration"]);
                for of in scopes.root.walk().filter(is_type) {
                    out.entry(text(of.field("name"))).or_default().push(of);
                }
            }
            out
        })
    }

    /// The values that the code of `maker` puts into the object of `member`, for `cache[key]` and
    /// `cache.get`: `cache[key] = logged(run)`, `cache.set(key, logged(run))`.
    pub(super) fn put_into(&self, file: usize, maker: N<'a>, member: N<'a>) -> Vec<N<'a>> {
        const PUTS: [&str; 6] = ["add", "append", "push", "set", "setdefault", "unshift"];
        let lang = self.langs[file];
        let root = lang.root_of(member);
        if root.same(member) {
            return vec![];
        }
        let is_it = |name: &N<'a>| name.text() == root.text();
        let mut out = lang.assigned(maker, &is_it, true);
        for node in lang.own_nodes(maker) {
            if node.is(lang.call_types())
                && let Some(function) = called(node)
                && lang
                    .member(function)
                    .is_some_and(|(_, put)| PUTS.contains(&put.as_str()))
                && is_it(&lang.root_of(function))
            {
                out.extend(lang.call_args(node));
            }
        }
        out
    }

    /// The things of the list that `function` takes one from: `[logged(run)].pop`, and `all.pop` for
    /// an `all = [logged(run)]` in `maker`.
    fn taken_from(&self, file: usize, maker: N<'a>, function: N<'a>) -> Vec<N<'a>> {
        let lang = self.langs[file];
        let method = function.field("property").or(function.field("attribute"));
        let list = function.field("object");
        let Some(list) = list.filter(|_| TAKES.contains(&text(method).as_str())) else {
            return vec![];
        };
        // `let all = [logged(run)]`, also when the code writes `all` again.
        let is_let = |of: &N| of.kind() == "variable_declarator";
        let lets: Vec<_> = (lang.own_nodes(maker).into_iter().filter(is_let))
            .filter_map(|of| Some((of.field("name")?.text(), of.field("value")?)))
            .collect();
        let mut lists = vec![list];
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(&list) = lists.get(at) {
            at += 1;
            if list.is(&["array", "list", "tuple"]) {
                out.extend(list.named_without(&["comment"]));
            }
            // `([logged(run)] as any[])`, `all ?? [logged(run)]`
            let mut more = match lang.form(list) {
                Form::Parts(parts) => parts,
                Form::Other => {
                    let name = list.text();
                    let mut more = lang.assigned(maker, &|of| of.text() == name, false);
                    let declared = lets.iter().filter(|(of, _)| *of == name);
                    more.extend(declared.map(|(_, value)| *value));
                    more
                }
                _ => vec![],
            };
            more.retain(|of| !lists.iter().any(|known| known.same(*of)));
            lists.extend(more);
        }
        out.truncate(MOST_VALUES + 1);
        out
    }

    /// The arguments of the call `call` of `function` that its result can be.
    fn passed_on(&self, file: usize, call: N<'a>, function: N<'a>) -> Vec<N<'a>> {
        match method_of(function).as_deref() {
            // `logged(run).bind(this)`
            Some("bind") => function.field("object").into_iter().collect(),
            _ => self.langs[file].call_args(call),
        }
    }
}

fn method_of(function: N) -> Option<String> {
    function.field("property").map(N::text)
}

/// The function that the code names in `function`, and how many calls of a result come after
/// it: `retry` and 1 for the `retry(3)` of `retry(3)(save)`, `logged` and 0 for `(0, logged)`.
fn first_of(mut function: N) -> (N, usize) {
    let mut calls = 0;
    loop {
        let is_call = function.is(&CALLS);
        let Some(inner) = unwrapped(function) else {
            return (function, calls);
        };
        calls += usize::from(is_call);
        function = inner;
    }
}

/// The function of a call, and the value of `(run)` and of `(0, run)`.
fn unwrapped(node: N) -> Option<N> {
    match node.kind() {
        "parenthesized_expression" | "sequence_expression" => {
            node.named_without(&["comment"]).last().copied()
        }
        _ if node.is(&CALLS) => called(node),
        _ => None,
    }
}

/// What gives the function that a member keeps.
#[derive(Default)]
pub(super) struct Made<'a> {
    /// The functions of a name, and how many times the code calls the result: 1 for `retry` of
    /// `retry(3)(save)`.
    makers: Vec<(Rc<Named<'a>>, usize)>,
    /// The same for a function that the code calls where it writes it: `(() => logged(save))()`.
    written: Vec<(At<'a>, usize)>,
    /// The arguments of the calls that gave the maker: `logged` of `compose(logged)(save)`.
    given: Vec<At<'a>>,
}

/// The functions of a name that give a function of the worker.
pub(super) struct Givers<'a> {
    /// Each one, and if it keeps the function (see [`Scanner::keeps`]).
    functions: Vec<(At<'a>, bool)>,
    /// The name has functions, and each one gives data.
    is_data: bool,
}

/// The functions that the scan reads now, one from the code of the other.
#[derive(Default)]
struct Look<'a> {
    open: Vec<At<'a>>,
    /// The first one of `open` that the code calls again.
    first: usize,
    seen: usize,
}

/// What a function can give back.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Gives {
    /// No function of the worker.
    Data,
    /// What one of its arguments gives: `function timed(run) { return run() }`, and
    /// `opened.then(run)` after an `await`.
    Result,
    /// One of its arguments.
    Argument,
    /// A function of the worker, or the scan does not know.
    Function,
}
