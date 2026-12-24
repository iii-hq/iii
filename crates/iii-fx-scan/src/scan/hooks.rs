// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions that the hooks of the SDK are for (see [`crate::lang::Hook`]). No code of the
//! worker calls a hook, so its code is in the function that it is for:
//!
//! ```text
//! deliver          the function. The SDK runs it only for a call of the function
//! match            the function and the start. Also for each observer that is added
//! added, removed   the function and the start. When an observer comes or goes
//! ```
//!
//! A hook whose function the scan does not know, or that is for all of them, is in each
//! function, with a [`Doubt`].

use super::*;
use crate::lang::{Hook, HookOf, HookUse, When, hook_name, hook_object, hook_uses};
use crate::{Doubt, HELPER_STEPS};

/// The functions of a hook. `Each`: all of them, and why.
enum Whose {
    Known(BTreeSet<String>),
    Each(&'static str),
}

struct Found<'a> {
    file: usize,
    hook: Hook<'a>,
    whose: Whose,
    /// The hook itself: the arguments of the call, and the ones of each caller of a helper.
    code: Vec<At<'a>>,
}

#[derive(Default)]
pub(super) struct Hooks<'a> {
    found: Vec<Found<'a>>,
    /// Where the code uses the name of a hook in a form that the scan does not read.
    not_read: Vec<At<'a>>,
}

/// The code of the hooks.
#[derive(Default)]
pub(super) struct Code<'a> {
    pub(super) of: BTreeMap<String, Vec<At<'a>>>,
    /// The ones of `of` that a call of the function runs.
    pub(super) of_calls: BTreeMap<String, Vec<At<'a>>>,
    pub(super) at_start: Vec<At<'a>>,
    pub(super) unread: Vec<Unread>,
    pub(super) doubts: Vec<Doubt>,
}

type Registrations<'a> = [(usize, N<'a>, Option<String>)];

impl<'a> Scanner<'a> {
    pub(super) fn hooks(&self, registrations: &Registrations<'a>) -> Hooks<'a> {
        let mut out = Hooks::default();
        for (file, &root) in self.roots.iter().enumerate() {
            let lang = self.langs[file];
            for used in hook_uses(lang, root) {
                match used {
                    HookUse::Hook(hook) if !in_tests(lang, hook.call) => {
                        let (whose, callers) = self.whose(file, &hook, registrations);
                        let own = hook.code.iter().map(|&node| (file, node));
                        let mut code: Vec<At> = own.chain(callers).collect();
                        code.extend(self.given_hooks(file, &hook));
                        let inner = |&(file, node): &At<'a>| self.functions_in(file, node);
                        let inner: Vec<At> = code.iter().flat_map(inner).collect();
                        code.extend(inner);
                        out.found.push(Found {
                            file,
                            hook,
                            whose,
                            code,
                        });
                    }
                    HookUse::Unread(node) if !in_tests(lang, node) => {
                        out.not_read.push((file, node));
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// The functions in an expression that is none: `async () => {}` of `(..) as Deliver`.
    fn functions_in(&self, file: usize, node: N<'a>) -> Vec<At<'a>> {
        let kinds = self.langs[file].function_types();
        let mut out = Vec::new();
        let mut walk = node.walk();
        while let Some(inner) = walk.next() {
            if inner.is(kinds) {
                out.extend((!inner.same(node)).then_some((file, inner)));
                walk.pass();
            }
        }
        out
    }

    /// The functions that `hook` is for, and what the callers of a helper that sets it give.
    fn whose(
        &self,
        file: usize,
        hook: &Hook<'a>,
        registrations: &Registrations<'a>,
    ) -> (Whose, Vec<At<'a>>) {
        let known = |ids: Vec<String>, code| {
            let all = ids.iter().all(|id| self.handlers.contains_key(id));
            match all && !ids.is_empty() {
                true => (Whose::Known(ids.into_iter().collect()), code),
                false => (
                    Whose::Each("no function that the scan finds has its id"),
                    code,
                ),
            }
        };
        const NOT_KNOWN: &str = "the scan cannot read its id";
        let id = match hook.of {
            HookOf::Ref(object) => {
                let id = object.and_then(|o| self.ref_id(file, o, registrations, HELPER_STEPS));
                return match id {
                    Some(id) => known(vec![id], vec![]),
                    None => (
                        Whose::Each(
                            "it is for each function, or for a ref that the scan does not know",
                        ),
                        vec![],
                    ),
                };
            }
            HookOf::Id(id) => id,
        };
        if let Some(ids) = self.texts(file, id, HELPER_STEPS) {
            return known(ids, vec![]);
        }
        // `format!("{worker}::on-b")`, `self.id`
        if let Some(read) = self.rust_ids(file, hook.call, id, id) {
            return match read.unknown.is_empty() {
                true => known(read.found.into_iter().map(|(id, ..)| id).collect(), vec![]),
                false => (Whose::Each(NOT_KNOWN), vec![]),
            };
        }
        let (mut ids, mut code, mut all) = (Vec::new(), Vec::new(), true);
        for (caller_file, caller, argument, _) in self.helper_steps(file, hook.call, Some(id)) {
            let given = self.langs[caller_file].call_args(caller).into_iter();
            let given = given.filter(|arg| !argument.is_some_and(|id| id.same(*arg)));
            code.extend(given.map(|arg| (caller_file, arg)));
            match argument.and_then(|id| self.texts(caller_file, id, HELPER_STEPS)) {
                Some(found) => ids.extend(found),
                None => all = false,
            }
        }
        match all && !ids.is_empty() {
            true => known(ids, code),
            false => (Whose::Each(NOT_KNOWN), code),
        }
    }

    /// The fixed texts that `written` can be: also the ones of the list of a Rust `for`.
    fn texts(&self, file: usize, written: N<'a>, steps: usize) -> Option<Vec<String>> {
        if let (Some(id), _) = self.resolve(file, Some(written)) {
            return Some(vec![id]);
        }
        let steps = steps.checked_sub(1)?;
        let mut out = Vec::new();
        for (from, value) in self.rust_values_of(file, written)? {
            out.extend(self.texts(from, value, steps)?);
        }
        Some(out)
    }

    /// The id of the ref `object`: of a registration, or a name with that one value.
    fn ref_id(
        &self,
        file: usize,
        object: N<'a>,
        registrations: &Registrations<'a>,
        steps: usize,
    ) -> Option<String> {
        let steps = steps.checked_sub(1)?;
        let lang = self.langs[file];
        let node = lang.unwrap(Some(object))?;
        let next = |node| self.ref_id(file, node, registrations, steps);
        let mut here = registrations.iter().filter(|(from, ..)| *from == file);
        if let Some((_, _, id)) = here.find(|(_, call, _)| call.same(node)) {
            return id.clone();
        }
        if node.is(&["parenthesized_expression", "non_null_expression"]) {
            return next(*node.named().first()?);
        }
        // `ref.onObserverAdded(f).onObserverRemoved(g)`
        if node.is(lang.call_types()) {
            return next(hook_object(lang, node)?);
        }
        if node.kind() != "identifier" {
            return None;
        }
        match lang {
            Lang::Go => next(go_value(node)?),
            Lang::Rust => match &self.rust_values_of(file, node)?[..] {
                [(_, value)] if value.kind() == "call_expression" => next(*value),
                _ => None,
            },
            _ => match lang.bound(&self.scopes[file], node)? {
                Bound::Value(value, _) => next(value),
                // `@fn def log(event): ..`, `@log.on_observer_added`
                Bound::Other if lang == Lang::Python => self.decorated_id(file, node),
                _ => None,
            },
        }
    }

    /// The id of the function that `@fn` makes of the only `def` with the name `node`.
    fn decorated_id(&self, file: usize, node: N<'a>) -> Option<String> {
        let name = node.text();
        let is_top = self.function_around(file, node).is_none();
        if !is_top || !binds_once(&self.scopes[file], self.roots[file], &name) {
            return None;
        }
        let of = |&(from, handler): &At| {
            from == file
                && handler.kind() == "function_definition"
                && text(handler.field("name")) == name
        };
        let mut ids = self.handlers.iter().filter(|(_, all)| all.iter().any(of));
        ids.next()
            .map(|(id, _)| id.clone())
            .filter(|_| ids.next().is_none())
    }

    /// The hook that a parameter or a name holds: `f` of `iii.onObservationDeliver(ID, f)`.
    /// Rust has [`Self::captured`] for it.
    fn given_hooks(&self, file: usize, hook: &Hook<'a>) -> Vec<At<'a>> {
        let mut out = Vec::new();
        if self.langs[file] == Lang::Rust {
            return out;
        }
        let mut seen = HashSet::new();
        let mut todo: Vec<At> = hook.code.iter().map(|&node| (file, node)).collect();
        while let Some((file, node)) = todo.pop() {
            let lang = self.langs[file];
            if !node.is(&["identifier", "keyword_argument"]) || !seen.insert(span_of(file, node)) {
                continue;
            }
            let value = match lang.bound(&self.scopes[file], node) {
                Some(Bound::Value(value, _)) => Some(value),
                _ if lang == Lang::Go => go_value(node),
                _ => None,
            };
            if let Some(value) = value {
                out.push((file, value));
                todo.push((file, value));
            }
            for (from, _, argument, _) in self.helper_steps(file, node, Some(node)) {
                out.extend(argument.map(|argument| (from, argument)));
                todo.extend(argument.map(|argument| (from, argument)));
            }
        }
        out
    }

    pub(super) fn code_of(&self, hooks: Hooks<'a>) -> Code<'a> {
        let mut out = Code::default();
        let place = |file, node: N| (self.name(file).to_string(), node.first_line());
        let mut unread = |file, node: N, ids: &BTreeSet<String>, why: &str| {
            let (file, line) = place(file, node);
            out.unread.extend(ids.iter().map(|id| Unread {
                file: file.clone(),
                line,
                id: Some(id.clone()),
                why: why.to_string(),
            }));
        };
        let each: BTreeSet<String> = self.handlers.keys().cloned().collect();
        for (file, node) in hooks.not_read {
            let why = format!(
                "the scan does not follow `{}`, which can set a hook of any function",
                shortened(&squeeze(&node.text()))
            );
            unread(file, node, &each, &why);
        }
        for Found {
            file,
            hook,
            whose,
            mut code,
        } in hooks.found
        {
            let written = shortened(&squeeze(&hook.call.text()));
            let (ids, why) = match &whose {
                Whose::Known(ids) => (ids, None),
                Whose::Each(why) => (&each, Some(why)),
            };
            let mut methods = Vec::new();
            for (from, node) in code.clone() {
                let of_name =
                    node.is(self.langs[from].function_types()) || node.kind() == "identifier";
                if self.langs[from] == Lang::Python && !of_name {
                    // An object of a class with `__call__`
                    let key = Key::Member(Lang::Python, "__call__".to_string());
                    methods.extend(self.definitions.get(&key).into_iter().flatten());
                }
                if self.langs[from] != Lang::Rust {
                    continue;
                }
                match self.hook_methods(from, node, hook.when) {
                    Some(found) => methods.extend(found),
                    None => {
                        let why =
                            format!("the scan does not find the method of its hook `{written}`");
                        unread(from, node, ids, &why);
                    }
                }
                match self.captured(from, node) {
                    Some(more) => code.extend(more),
                    None => {
                        let why = format!(
                            "its hook `{written}` can call a function of the code around it \
                             that the scan does not follow"
                        );
                        unread(from, node, ids, &why);
                    }
                }
            }
            let is_found = !methods.is_empty()
                || code
                    .iter()
                    .any(|&(from, node)| self.is_rust_function(from, node));
            code.extend(methods);
            let is_handler = |file, node| self.is_handler(file, node);
            if !is_found && !self.names_code(&code, &is_handler, |at| self.has_hook_code(at)) {
                let why = format!(
                    "its hook `{written}` is no function that the scan finds in the worker"
                );
                unread(file, hook.call, ids, &why);
            }
            if let Some(why) = why {
                let (file, line) = place(file, hook.call);
                let why = format!("each function has the code of the hook `{written}`: {why}");
                out.doubts.push(Doubt {
                    file,
                    line,
                    why,
                    limits: false,
                });
            }
            for id in ids {
                let all = out.of.entry(id.clone()).or_default();
                all.extend(&code);
                if matches!(hook.when, When::Match | When::Deliver) {
                    out.of_calls.entry(id.clone()).or_default().extend(&code);
                }
            }
            if hook.when != When::Deliver {
                out.at_start.extend(code);
            }
        }
        out.doubts.sort();
        out.doubts.dedup();
        out
    }
}

impl<'a> Hooks<'a> {
    /// The functions that only a call of their function runs, and not the code that sets them.
    /// None when a function of the worker has the name of a hook: it can run what it gets.
    pub(super) fn only_calls(&self, scanner: &Scanner<'a>) -> Vec<Span> {
        let own = (scanner.roots.iter().zip(&scanner.langs)).any(|(root, &lang)| {
            let functions = root.walk().filter(|node| node.is(lang.function_types()));
            (functions.filter_map(|node| lang.function_name(node)))
                .any(|name| hook_name(lang, &name).is_some())
        });
        if own {
            return vec![];
        }
        let hooks = self
            .found
            .iter()
            .filter(|one| one.hook.when == When::Deliver);
        let mut out = Vec::new();
        for &(file, node) in hooks.flat_map(|one| &one.code) {
            let kinds = scanner.langs[file].function_types();
            const NAMES: [&str; 6] = [
                "identifier",
                "scoped_identifier",
                "field_expression",
                "member_expression",
                "attribute",
                "selector_expression",
            ];
            if node.is(kinds) || node.is(&NAMES) {
                out.push(span_of(file, node));
            }
        }
        out
    }
}

/// The value of the Go variable `name`: of the only `name, err := value` in its function.
fn go_value(name: N) -> Option<N> {
    let mut scope = name;
    while let Some(up) = scope.parent() {
        scope = up;
        if scope.is(&["function_declaration", "method_declaration"]) {
            break;
        }
    }
    let written = name.text();
    let mut value = None;
    for node in scope.walk() {
        let names: Vec<N> = match node.kind() {
            "short_var_declaration" | "assignment_statement" | "range_clause" => {
                node.field("left").map(N::named).unwrap_or_default()
            }
            "var_spec" | "parameter_declaration" => node.fields("name"),
            _ => continue,
        };
        let Some(at) = names.iter().position(|one| one.text() == written) else {
            continue;
        };
        if value.is_some() || at != 0 || node.kind() != "short_var_declaration" {
            return None;
        }
        value = Some(*node.field("right")?.named().first()?);
    }
    value
}
