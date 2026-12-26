// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Code that runs with no call by its name, in JavaScript and Python: the constructor of a class,
//! what a statement calls of an object (`with store:`), and the code of a decorator.
//!
//! An object of a class can come only from code that names the class: `new Store()`, or `Store`
//! as a value that other code gets. So each such name in the code of a function is also a use of
//! the constructor. A type, `x instanceof Store` and `Store.save(..)` make no object. The other
//! methods run by their names.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use super::names::{By, Named, Visited};
use super::{At, Scanner, span_of};
use crate::lang::{Bound, Form, Key, Lang, Makes, Span, Use, runs_for_object};
use crate::tree::{N, called, within};

/// The classes of the worker.
#[derive(Default)]
pub(super) struct Classes<'a> {
    named: HashMap<Key, Vec<At<'a>>>,
    /// The classes that extend the one of a name.
    extending: HashMap<(Lang, String), Vec<At<'a>>>,
    /// See [`Scanner::kept_classes`].
    kept: OnceCell<Vec<At<'a>>>,
    /// The writes in each outermost function and in each decorator (see [`Lang::writes_in`]).
    writes: RefCell<HashMap<Span, HashMap<String, usize>>>,
}

type Stop<'s, 'a> = &'s dyn Fn(usize, N<'a>) -> bool;

impl<'a> Scanner<'a> {
    pub(super) fn add_class(&mut self, file: usize, class: N<'a>) {
        let lang = self.langs[file];
        for key in lang.class_keys(class) {
            let named = self.classes.named.entry(key).or_default();
            named.push((file, class));
        }
        for base in lang.base_names(class) {
            let extending = self.classes.extending.entry((lang, base)).or_default();
            extending.push((file, class));
        }
    }

    /// The classes that the node can make an object of.
    pub(super) fn classes_of(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        if self.classes.named.is_empty() {
            return vec![];
        }
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        match lang.makes(scopes, node) {
            Some(Makes::Object) => match self.classes_named(file, node) {
                found if found.is_empty() && lang == Lang::JavaScript => self.any(file, node),
                found => found,
            },
            Some(Makes::Member) if !self.calls_own_method(file, node) => {
                self.classes_named(file, node)
            }
            Some(Makes::Own) => {
                let around = scopes.around(node).into_iter();
                let class = around.into_iter().find(|part| lang.is_class(*part));
                self.extending(class.map(|class| (file, class)))
            }
            _ => vec![],
        }
    }

    /// `new kinds[x]()`, and `new Kind()` of a parameter: each class that the code has as a value.
    fn any(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        // `iii-sdk@0.27.0` in a `pnpm-workspace.yaml` makes no file of the worker of it.
        let of_library = |module: &str| {
            let is_registered = lang == Lang::JavaScript && scopes.registered(module);
            is_registered || !scopes.own_module(lang, module)
        };
        if !lang.is_made(scopes, node) || self.is_of(file, node, &of_library) {
            return vec![];
        }
        let kept = self.classes.kept.get_or_init(|| self.kept_classes());
        let all = kept.iter().copied();
        all.filter(|&(to, class)| self.can_name(file, to, class))
            .collect()
    }

    /// The classes of JavaScript that the code has as a value: `{ store: Store }`.
    fn kept_classes(&self) -> Vec<At<'a>> {
        let mut out: Vec<At> = Vec::new();
        for (file, root) in self.roots.iter().enumerate() {
            let (lang, scopes) = (self.langs[file], &self.scopes[file]);
            if lang != Lang::JavaScript {
                continue;
            }
            for node in root.walk() {
                let is_name = node.is(&["identifier", "shorthand_property_identifier"])
                    && (self.classes.named).contains_key(&Key::Name(node.text()));
                if is_name
                    && lang.makes(scopes, node) == Some(Makes::Object)
                    && !lang.is_made(scopes, node)
                {
                    out.extend(self.classes_named(file, node));
                }
            }
        }
        out
    }

    /// `Store.make()` is a method of the worker: its code makes the object. Not `Store.__init__(x)`.
    fn calls_own_method(&self, file: usize, class: N<'a>) -> bool {
        let lang = self.langs[file];
        let method = class.parent().and_then(|member| lang.member(member));
        method.is_none_or(|(_, name)| {
            let is_run = lang == Lang::Python && runs_for_object(&name);
            !is_run && self.definitions.contains_key(&Key::Member(lang, name))
        })
    }

    /// The class, and each one that extends it.
    fn extending(&self, class: Option<At<'a>>) -> Vec<At<'a>> {
        let mut out: Vec<At> = class.into_iter().collect();
        let mut at = 0;
        while let Some(&(file, class)) = out.get(at) {
            at += 1;
            let lang = self.langs[file];
            for key in lang.class_keys(class) {
                let Key::Name(name) = key else { continue };
                let more = self.classes.extending.get(&(lang, name));
                for &of in more.into_iter().flatten() {
                    if !out
                        .iter()
                        .any(|known| known.1.same(of.1) && known.0 == of.0)
                    {
                        out.push(of);
                    }
                }
            }
        }
        out
    }

    /// The classes of the name or the member `node`.
    pub(super) fn classes_named(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        if self.is_of_library(file, node) {
            return vec![];
        }
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let of_key = |key: &Key| self.classes.named.get(key).into_iter().flatten().copied();
        let mut out: Vec<At> = Vec::new();
        let name = Key::Name(node.text());
        if node.kind() == "identifier" && !lang.is_import(scopes, node) {
            out.extend(of_key(&name).filter(|at| at.0 == file));
        }
        let mut keys = match out.is_empty() {
            true => lang.made_keys(scopes, node, file, &self.shapes),
            // `if fast: Store = Other`
            false => lang.origin_keys(scopes, node),
        };
        if !out.is_empty() {
            keys.retain(|key| *key != name);
        }
        let mut at = 0;
        while let Some(key) = keys.get(at).cloned() {
            at += 1;
            out.extend(of_key(&key).filter(|&(to, class)| self.can_name(file, to, class)));
            // `export { Store as Kept }`
            if let Key::Member(lang, name) = key {
                let others = self.shapes.others.get(&(lang, name)).into_iter().flatten();
                for other in others {
                    if !keys.contains(other) {
                        keys.push(other.clone());
                    }
                }
            }
        }
        out
    }

    /// The name, or the object with the member, is one of a library or of the language.
    pub(super) fn is_of_library(&self, file: usize, node: N<'a>) -> bool {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        self.is_of(file, node, &|module| !scopes.own_module(lang, module))
    }

    /// See [`Self::is_of_library`], with the modules that are of a library.
    fn is_of(&self, file: usize, node: N<'a>, library: &dyn Fn(&str) -> bool) -> bool {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let mut of = node;
        // `app = Kit()`, `@app.get('/')`
        for _ in 0..8 {
            while let Some((object, _)) = lang.member(of) {
                of = object;
            }
            if of.is(lang.call_types()) || of.kind() == "new_expression" {
                match called(of).or(of.field("constructor")) {
                    Some(function) => of = function,
                    None => return false,
                }
                continue;
            }
            if of.kind() != "identifier" {
                return false;
            }
            let imported = lang.imported(scopes, &of.text());
            if let Some(modules) = imported.filter(|_| lang.is_import(scopes, of)) {
                return modules.iter().all(|(module, _)| library(module));
            }
            match lang.bound(scopes, of) {
                Some(Bound::Outside) => {
                    // The name of a file with no modules can be of another file.
                    return !self.definitions.contains_key(&Key::Name(of.text()))
                        && !(self.classes.named).contains_key(&Key::Name(of.text()));
                }
                Some(Bound::Value(value, _)) if !value.same(of) => of = value,
                // `const { Pool } = pg`
                Some(Bound::Field(key)) => match lang.taken_from(scopes, key) {
                    Some(object) => of = object,
                    None => return false,
                },
                _ => return false,
            }
        }
        false
    }

    /// The node names no function by itself: `constructor() {}`; the call `Store.__init__(x)`, which
    /// counts as a new `Store`; and the call `super().__init__()` in an `__init__`, as the class of
    /// the code names its base (see [`Self::made`]).
    pub(super) fn is_of_class(&self, file: usize, node: N<'a>) -> bool {
        let lang = self.langs[file];
        if lang == Lang::JavaScript {
            return node.kind() == "property_identifier"
                && node.text() == "constructor"
                && node
                    .parent()
                    .is_some_and(|up| up.kind() == "method_definition");
        }
        if lang != Lang::Python || !node.is(&["attribute", "identifier"]) {
            return false;
        }
        let whole = match node.kind() {
            "attribute" => node,
            _ => match node.parent().filter(|up| up.kind() == "attribute") {
                Some(up) if up.field("attribute").is_some_and(|name| name.same(node)) => up,
                _ => return false,
            },
        };
        let is_called = whole.parent().is_some_and(|up| {
            up.kind() == "call" && up.field("function").is_some_and(|of| of.same(whole))
        });
        let name = whole.field("attribute").map(N::text).unwrap_or_default();
        let is_one = is_called && runs_for_object(&name);
        let Some(object) = whole.field("object").filter(|_| is_one) else {
            return false;
        };
        if !object.text().starts_with("super(") {
            let mut first = object;
            while let Some((of, _)) = lang.member(first) {
                first = of;
            }
            let is_module = || lang.imported(&self.scopes[file], &first.text()).is_some();
            return first.kind() == "identifier"
                && lang.is_only_class(&self.scopes[file], first)
                && (first.same(object) || is_module())
                && !self.classes_named(file, object).is_empty();
        }
        // The code can have the function of a `__call__` with no new object: `@Audit()`.
        let around = self.scopes[file].around(node).into_iter();
        let method = around.into_iter().find(|up| up.is(lang.function_types()));
        name != "__call__" && method.and_then(|of| lang.function_name(of)) == Some(name)
    }

    /// The methods that the code at `node` calls with no name: `with store:`, `limit(x)`.
    pub(super) fn implicit(&self, file: usize, node: N<'a>) -> Vec<Key> {
        let lang = self.langs[file];
        let mut out = Vec::new();
        for (names, object) in lang.runs(node) {
            let keys = names.iter().map(|name| Key::Member(lang, name.to_string()));
            let keys = keys.filter(|key| self.definitions.contains_key(key));
            let keys: Vec<Key> = keys.collect();
            if !keys.is_empty() && object.is_some_and(|object| self.is_other(file, object)) {
                out.extend(keys);
            }
        }
        let call = Key::Member(lang, "__call__".to_string());
        if lang == Lang::Python && node.kind() == "call" && self.definitions.contains_key(&call) {
            let is_other = |function: N<'a>| {
                let keys = lang.callee_keys(node, file, &self.shapes);
                !keys
                    .iter()
                    .any(|(key, _)| self.definitions.contains_key(key))
                    && self.classes_named(file, function).is_empty()
                    && self.is_other(file, function)
            };
            out.extend(called(node).filter(|f| is_other(*f)).map(|_| call));
        }
        out
    }

    /// The value can be an object whose class this code does not name: a parameter, `self.lock`,
    /// `get_store()`, a name of the module. Not a literal, not a value of a library, and not
    /// `Store()`: a new object reaches its methods.
    fn is_other(&self, file: usize, value: N<'a>) -> bool {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        // Another file can write it: `store.ROWS = Rows()`.
        let is_written = |name: N| {
            let mut names = [name.text(), "*".to_string()].into_iter();
            names.any(|name| self.written.contains_key(&(lang, name)))
        };
        let mut parts = vec![value];
        for _ in 0..64 {
            let Some(part) = parts.pop() else {
                return false;
            };
            match lang.form(part) {
                Form::Literal => continue,
                Form::Parts(more) => {
                    parts.extend(more);
                    continue;
                }
                Form::Call(Some(class)) if !self.classes_named(file, class).is_empty() => continue,
                _ => {}
            }
            match lang.bound(scopes, part) {
                Some(Bound::Value(value, scope))
                    if !value.same(part)
                        && (!scope.is(&["module", "program"])
                            || matches!(lang.form(value), Form::Literal) && !is_written(part)) =>
                {
                    parts.push(value);
                }
                _ if self.is_of_library(file, part) => {}
                _ => return true,
            }
        }
        true
    }

    /// The code that runs for a new object of the class, into `todo`.
    pub(super) fn made(
        &self,
        (file, class): At<'a>,
        stop: Stop<'_, 'a>,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let lang = self.langs[file];
        let made = lang.made(class);
        todo.extend(made.code.into_iter().map(|code| (file, code)));
        let not_in = |to: usize, node: N<'a>| node.is(self.langs[to].function_types());
        for value in made.values {
            if lang == Lang::Python {
                self.add_functions(file, value, todo);
            }
            self.follow(file, value, &not_in, visited, todo);
        }
        for base in made.bases {
            todo.extend(self.classes_named(file, base));
        }
        self.decorated((file, class), stop, visited, todo);
    }

    pub(super) fn add_functions(&self, file: usize, value: N<'a>, todo: &mut Vec<At<'a>>) {
        let mut walk = value.walk();
        while let Some(node) = walk.next() {
            if node.is(self.langs[file].function_types()) {
                todo.push((file, node));
                walk.pass();
            }
        }
    }

    /// The code that the decorators of `node` give for it, into `todo`: `run` of
    /// `def audit(f): def run(): ..; return run`. The code of `audit` itself ran at the start.
    pub(super) fn decorated(
        &self,
        (file, node): At<'a>,
        stop: Stop<'_, 'a>,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        let lang = self.langs[file];
        if !lang.is_class(node) && !node.is(lang.function_types()) {
            return;
        }
        for decorator in lang.decorators(node) {
            if (self.held.registered).contains(&span_of(file, decorator)) {
                continue;
            }
            let Some((function, calls)) = lang.decorator(decorator) else {
                continue;
            };
            for argument in calls.iter().filter_map(|call| call.field("arguments")) {
                self.add_functions(file, argument, todo);
                self.follow(file, argument, stop, visited, todo);
            }
            let mut makers = self.functions_named(file, function).functions.clone();
            makers.extend(self.classes_named(file, function));
            if makers.is_empty() && !self.is_of_library(file, function) {
                // `audit = Audit()`, and then `@audit`: the object of a class with `__call__`.
                let call = Key::Member(lang, "__call__".to_string());
                let all = self.definitions.get(&call).into_iter().flatten();
                makers.extend(all.filter(|&&(to, node)| self.can_name(file, to, node)));
                if let Some(Bound::Value(value, _)) = lang.bound(&self.scopes[file], function) {
                    self.follow(file, value, stop, visited, todo);
                }
            }
            for maker in makers {
                self.of_maker(maker, calls.len(), visited, todo);
            }
        }
    }

    /// The functions of the worker that the name or the member `name` can be.
    pub(super) fn functions_named(&self, file: usize, name: N<'a>) -> Rc<Named<'a>> {
        if self.is_of_library(file, name) {
            return Rc::default();
        }
        let lang = self.langs[file];
        let last = name.field("attribute").or(name.field("property"));
        let keys = lang.reference_keys(last.unwrap_or(name), file, &self.shapes);
        let held = lang.held_keys(&self.scopes[file], name, Use::Call);
        let keys = keys.into_iter().map(|key| (key, By::Name));
        let keys: Vec<_> = keys
            .chain(held.into_iter().map(|key| (key, By::Held)))
            .collect();
        let of = (file, keys);
        if let Some(known) = self.names.named.borrow().get(&of) {
            return known.clone();
        }
        let (mut functions, mut visited) = (Vec::new(), Visited::default());
        for (key, by) in &of.1 {
            self.definitions_of(file, key, *by, &mut visited, &mut functions);
        }
        let mut known = self.names.named.borrow_mut();
        let named = Rc::new(Named {
            id: known.len() + 1,
            functions,
            ..Named::default()
        });
        known.insert(of, named.clone());
        named
    }

    /// The code that a call of the result of `maker` runs, into `todo`. The code around called
    /// the result `calls` more times: one time for `@audit('x')`.
    pub(super) fn of_maker(
        &self,
        (file, maker): At<'a>,
        calls: usize,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) {
        if !visited.given.insert((span_of(file, maker), calls)) {
            return;
        }
        let lang = self.langs[file];
        if lang.is_class(maker) {
            // `@Audit`: the call runs `__call__` of the object.
            let is_call = |of: &N| of.field("name").is_some_and(|n| n.text() == "__call__");
            let call = lang.made(maker).code.into_iter().find(is_call);
            match (call, calls.checked_sub(1)) {
                (Some(call), Some(calls)) => self.of_maker((file, call), calls, visited, todo),
                (Some(call), None) => todo.push((file, call)),
                (None, _) => todo.push((file, maker)),
            }
            return;
        }
        let inner = self.inner(file, maker);
        let is_inner = |name: &N<'a>| {
            let written = name.text();
            let mut names = inner.iter().filter_map(|of| lang.function_name(*of));
            names.any(|of| of == written)
        };
        let params = lang.params(maker);
        let is_param = |name: &N| params.iter().any(|param| param.name == name.text());
        let mut more: Vec<N> = Vec::new();
        let mut is_known = true;
        let mut values = lang.returned(maker);
        let returned = values.len();
        // A name that the decorator declares or writes: not `routes` of the code around it, and not
        // `self` of `@registry.tool`.
        let receiver = lang.receiver(maker);
        let is_own = |name: &N<'a>| {
            let text = name.text();
            let scope = lang.scope_of(&self.scopes[file], *name);
            scope.is_some_and(|scope| within(scope, maker)) && receiver.as_ref() != Some(&text)
                || lang == Lang::JavaScript && text == "arguments"
                || self.writes((file, maker), &text) > 0
        };
        if calls == 0 {
            // `descriptor.value = logged(save)`, `cls.save = logged(cls.save)`, also by another
            // name: `args[2].value = ..`.
            let is_part = |name: &N<'a>| is_param(name) || !is_inner(name) && is_own(name);
            values.extend(lang.assigned(maker, &is_part, true));
        }
        let mut is_sure = true;
        for &value in &values {
            let is_own = |name: &N<'a>| is_inner(name) || is_param(name);
            is_sure &= calls > 0 || self.is_told((file, maker), value, &is_own, visited, todo);
        }
        let mut at = 0;
        while let Some(&value) = values.get(at) {
            at += 1;
            let mut found = false;
            let mut walk = value.walk();
            while let Some(node) = walk.next() {
                if node.kind() == "identifier" {
                    // `wrap = logged(wrap)`: the value is not in `more`.
                    let is_it = |of: &N<'a>| of.text() == node.text() && is_inner(of);
                    let mut others = lang.assigned(maker, &is_it, false).into_iter();
                    is_known &= !others.any(|value| !value.is(lang.function_types()));
                    let is_own = is_inner(&node) || is_param(&node);
                    let rewriter = self.rewriter((file, maker), &node.text(), is_own);
                    is_known &= rewriter.is_none();
                    todo.extend(rewriter.map(|of| (file, of)));
                }
                if node.is(lang.function_types()) {
                    walk.pass();
                    more.push(node);
                    found = true;
                } else if node.kind() == "identifier" && is_inner(&node) {
                    let is_it =
                        |of: &&N<'a>| lang.function_name(**of).as_ref() == Some(&node.text());
                    more.extend(inner.iter().filter(is_it));
                    found = true;
                } else if node.kind() == "identifier" {
                    // `wrapped = logged(f)`, and then `return wrapped`; `f = logged(f)`
                    let held = match lang.bound(&self.scopes[file], node) {
                        _ if is_param(&node) => {
                            lang.assigned(maker, &|name| name.text() == node.text(), false)
                        }
                        Some(Bound::Value(value, scope)) if within(scope, maker) => vec![value],
                        _ => vec![],
                    };
                    for value in held {
                        if !values.iter().any(|known| known.same(value)) {
                            values.push(value);
                        }
                    }
                    // `return Audited(f)`, `return logged(run)`
                    if !is_param(&node) {
                        self.names_any(file, node, visited, todo);
                    }
                } else if lang.member(node).is_some() {
                    // `return kit.logged(f)`, `return self.wrap(f)`
                    self.names_any(file, node, visited, todo);
                }
            }
            is_known &= found || at > returned;
        }
        let Some(calls) = calls.checked_sub(1) else {
            todo.extend((!is_sure).then_some((file, maker)));
            todo.extend(inner.into_iter().map(|of| (file, of)));
            return;
        };
        if !is_known || more.is_empty() {
            todo.push((file, maker));
        }
        for of in inner {
            match more.iter().any(|one| one.same(of)) {
                true => self.of_maker((file, of), calls, visited, todo),
                false => todo.push((file, of)),
            }
        }
    }

    /// The outermost function around `maker`, when its code gives the name more values than the
    /// scan follows. `is_own`: a parameter of `maker` or a function in it, whose simple values the
    /// scan follows.
    fn rewriter(&self, (file, maker): At<'a>, name: &str, is_own: bool) -> Option<N<'a>> {
        let lang = self.langs[file];
        let known = match is_own {
            true => (lang.assigned(maker, &|of| of.text() == name, false)).len(),
            // The first value of a name in Python has no declaration.
            false => usize::from(lang == Lang::Python),
        };
        let up = |of: &N<'a>| self.function_around(file, *of);
        let outer = std::iter::successors(Some(maker), up).last()?;
        (self.writes((file, outer), name) > known).then_some(outer)
    }

    /// How many times the code in `function` writes `name`.
    fn writes(&self, (file, function): At<'a>, name: &str) -> usize {
        let mut writes = self.classes.writes.borrow_mut();
        let of_it = writes.entry(span_of(file, function));
        let of_it = of_it.or_insert_with(|| self.langs[file].writes_in(function));
        of_it.get(name).copied().unwrap_or_default()
    }

    /// The scan can tell the code that runs for a value that the decorator `maker` gives: a
    /// function in it or one of its parameters (`is_own`), or what a function or a class of the
    /// worker gives, into `todo`.
    fn is_told(
        &self,
        (file, maker): At<'a>,
        value: N<'a>,
        is_own: &dyn Fn(&N<'a>) -> bool,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) -> bool {
        let (lang, scopes) = (self.langs[file], &self.scopes[file]);
        let mut parts = vec![value];
        let mut known: Vec<N> = Vec::new();
        while let Some(part) = parts.pop() {
            if known.iter().any(|one| one.same(part)) {
                continue;
            }
            known.push(part);
            if known.len() > 64 {
                return false;
            }
            let (used, is_call) = match lang.form(part) {
                Form::Call(Some(function)) => (function, true),
                _ => (part, false),
            };
            // `call` and `use(call)`: also what `call = logged(call)` gives the name.
            let first = lang.root_of(used);
            if let Some(of) = self.rewriter((file, maker), &first.text(), is_own(&first)) {
                todo.push((file, of));
                return false;
            }
            // `return kept.get(key)!`, with `kept.set(key, logged(run))` in the code of `maker`. The
            // caller of this function has the values of `descriptor.value = ..`.
            if (is_call || !is_own(&first)) && !self.put_into(file, maker, used).is_empty() {
                return false;
            }
            if is_own(&first) {
                parts.extend(lang.assigned(maker, &|of| of.text() == first.text(), false));
            }
            match lang.form(part) {
                Form::Literal => continue,
                Form::Parts(more) => {
                    parts.extend(more);
                    continue;
                }
                Form::Call(Some(function)) => {
                    // `functools.wraps(call)(run)`
                    let arguments = part.field("arguments").map(N::named).unwrap_or_default();
                    let values = arguments
                        .iter()
                        .map(|one| one.field("value").unwrap_or(*one));
                    parts.extend(values);
                    if matches!(lang.form(function), Form::Call(_)) {
                        parts.push(function);
                    } else if !self.names_any(file, function, visited, todo) {
                        return false;
                    }
                    continue;
                }
                _ => {}
            }
            if is_own(&first) {
                // `descriptor.value` is the function under the decorator.
                continue;
            }
            let is_named = self.names_any(file, part, visited, todo);
            match lang.bound(scopes, part) {
                Some(Bound::Value(value, scope)) if within(scope, maker) => parts.push(value),
                Some(_) if is_named => {}
                _ => return false,
            }
        }
        true
    }

    /// The name is one of a function or a class of the worker, into `todo`, or of a library.
    fn names_any(
        &self,
        file: usize,
        name: N<'a>,
        visited: &mut Visited<'a>,
        todo: &mut Vec<At<'a>>,
    ) -> bool {
        let (named, classes) = (
            self.functions_named(file, name),
            self.classes_named(file, name),
        );
        if visited.named.insert(named.id) {
            todo.extend(&named.functions);
        }
        let is_any = !named.functions.is_empty() || !classes.is_empty();
        todo.extend(classes);
        is_any || self.is_of_library(file, name)
    }
}

#[cfg(test)]
mod tests {
    use crate::lang::READ;

    /// How many times the scan of `code` read a function for the writes in it.
    fn read(file: &str, code: &str) -> usize {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::write(folder.path().join(file), code).expect("write");
        READ.set(0);
        let scan = crate::scan(folder.path(), None).expect("the scan");
        assert_eq!(scan.functions.len(), 40, "{:?}", scan.functions);
        READ.get()
    }

    /// `decorators` decorators and 40 functions of the worker that use them, all in one function.
    fn python(decorators: usize) -> String {
        let mut code = "from iii import register_worker\n\n\ndef main(worker):\n".to_string();
        for at in 0..decorators {
            code += &format!(
                "    def logged{at}(call):
        def run{at}(*given):
            return call(*given)

        run{at} = first(run{at})
        return run{at}

"
            );
        }
        for at in 0..40 {
            let decorator = at % decorators;
            code += &format!(
                "    @logged{decorator}
    def f{at}(x):
        return 1

    worker.register_function('w::f{at}', f{at})

"
            );
        }
        code + "\nmain(register_worker())\n"
    }

    /// The same, with a method for each function.
    fn typescript(decorators: usize) -> String {
        let mut code = "import { registerWorker } from 'iii-sdk'
const iii = registerWorker('x')
function main() {
"
        .to_string();
        for at in 0..decorators {
            code += &format!(
                "  function logged{at}(call: any) {{
    let run{at} = () => call()
    run{at} = first(run{at})
    return run{at}
  }}
"
            );
        }
        for at in 0..40 {
            let decorator = at % decorators;
            code += &format!(
                "  class Store{at} {{
    @logged{decorator}
    save{at}() {{
      return 1
    }}
  }}
  const store{at} = new Store{at}()
  iii.registerFunction('w::f{at}', async () => store{at}.save{at}())
"
            );
        }
        code + "}\nmain()\n"
    }

    /// The work for a function with many decorators, or with many functions that use a few, does
    /// not grow with their number.
    #[test]
    fn the_writes_of_a_function_are_read_one_time() {
        for decorators in [40, 3] {
            assert_eq!(read("a.py", &python(decorators)), 1, "Python, {decorators}");
            assert_eq!(
                read("a.ts", &typescript(decorators)),
                1,
                "TypeScript, {decorators}"
            );
        }
    }
}
