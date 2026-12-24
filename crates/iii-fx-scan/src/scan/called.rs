// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a call of a registered function can run, and not only its registration.
//!
//! ```text
//! iii.register_function("w::f", options(&state, save).description(text()));
//!                               ^^^^^^^               ^^^^^^^^^^^ ^^^^   calls: they run now
//!                                               ^^^^                     a value: a call of `w::f` can run it
//!
//! fn options(state: &State, f: fn(In) -> Out) -> RegisterFunction {
//!     let name = name_of(state);                                         a call: it runs now
//!     RegisterFunction::new(move |input| f(input))                       a closure: a call of `w::f` can run it
//! }
//! ```
//!
//! The code that registers runs one time. What it calls by its name runs with it, and no more. All
//! that it only names or makes, a call of the function can run later: a function as a value, a
//! closure, an `async` block, what a macro names, the `drop` of a value. So is what a called name
//! only holds: `const guarded = withFallback(purge)`, then `guarded(save)`, keeps `purge`. And what
//! goes on after the call: `go serve()`, a generator, an `async` function that nobody awaits. In
//! doubt it is one of these.

use std::collections::HashSet;

use super::names::Visited;
use super::{At, Scanner, span_of};
use crate::lang::{Lang, Use};
use crate::tree::{N, called, text};

impl<'a> Scanner<'a> {
    /// The code that a call of the function with the handlers `handlers` can start with. The code that
    /// registers it calls `makers`.
    pub(super) fn starts_of(
        &self,
        handlers: &[At<'a>],
        makers: Vec<At<'a>>,
        is_handler: &dyn Fn(usize, N<'a>) -> bool,
    ) -> Vec<At<'a>> {
        let is_function = |at: &&At<'a>| at.1.is(self.langs[at.0].function_types());
        let (functions, others): (Vec<&At>, Vec<&At>) = handlers.iter().partition(is_function);
        let mut later: Vec<At> = functions.into_iter().copied().collect();
        let mut now = makers;
        now.extend(others);
        let mut seen = HashSet::new();
        while let Some((file, node)) = now.pop() {
            if !seen.insert(span_of(file, node)) {
                continue;
            }
            match self.runs_later(file, node) {
                true => later.push((file, node)),
                false => self.split((file, node), is_handler, &mut now, &mut later),
            }
        }
        later
    }

    /// A call of the function `node` does not run its code, or not all of it.
    fn runs_later(&self, file: usize, node: N<'a>) -> bool {
        let lang = self.langs[file];
        let is_async = match lang {
            Lang::Rust => {
                let modifiers = node.children().into_iter();
                let mut modifiers = modifiers.filter(|part| part.kind() == "function_modifiers");
                modifiers.any(|all| all.text().contains("async"))
            }
            Lang::Python => text(node.children().first().copied()) == "async",
            _ => false,
        };
        node.is(lang.function_types())
            && (is_async || node.walk().any(|n| n.is(&["yield", "yield_expression"])))
    }

    /// The functions that the code at `node` calls, into `now`, and what else it names, into `later`.
    fn split(
        &self,
        (file, node): At<'a>,
        is_handler: &dyn Fn(usize, N<'a>) -> bool,
        now: &mut Vec<At<'a>>,
        later: &mut Vec<At<'a>>,
    ) {
        let lang = self.langs[file];
        let (mut calls, mut awaited) = (HashSet::new(), HashSet::new());
        let mut names = Vec::new();
        let mut walk = node.walk();
        while let Some(current) = walk.next() {
            if current.same(node) && node.is(lang.function_types()) {
                continue;
            }
            if current.is(lang.function_types()) || current.is(LATER) {
                later.push((file, current));
                walk.pass();
            } else if !current.same(node) && is_handler(file, current) {
                walk.pass();
            } else if current.is(lang.call_types())
                && let Some((whole, name)) = called_name(current)
            {
                let spans = [span_of(file, whole), span_of(file, name)];
                if (current.parent()).is_some_and(|up| up.kind() == "await_expression") {
                    awaited.extend(spans);
                }
                calls.extend(spans);
                names.push(name);
            }
        }
        // The name of the function itself.
        let own = (node.is(lang.function_types()).then(|| node.field("name"))).flatten();
        let own = own.map(|name| span_of(file, name));
        if matches!(lang, Lang::JavaScript | Lang::Python) {
            let mut visited: [Visited; 3] = Default::default();
            let [ended, started, named] = &mut visited;
            let mut walk = node.walk();
            while let Some(current) = walk.next() {
                let is_node = current.same(node);
                let is_inner =
                    !is_node && (current.is(lang.function_types()) || is_handler(file, current));
                let span = span_of(file, current);
                if is_inner || self.bound_names.contains(&span) || own == Some(span) {
                    walk.pass();
                    continue;
                }
                for key in lang.held_keys(&self.scopes[file], current, Use::Reach) {
                    self.definitions_of(file, &key, true, named, later);
                }
                let is_ended = awaited.contains(&span);
                let visited = match (is_ended, calls.contains(&span)) {
                    (true, _) => &mut *ended,
                    (_, true) => &mut *started,
                    _ => &mut *named,
                };
                let mut found = Vec::new();
                for key in lang.reference_keys(current, file, &self.shapes) {
                    self.definitions_of(file, &key, false, visited, &mut found);
                }
                let runs_now = |at: &At| calls.contains(&span) && (is_ended || !is_async(at.1));
                let (first, others): (Vec<At>, Vec<At>) = found.into_iter().partition(runs_now);
                now.extend(first);
                later.extend(others);
            }
            return;
        }
        for name in names {
            self.step((file, name), is_handler, &mut Visited::default(), now);
            if lang == Lang::Rust {
                later.extend(self.drops(file, name));
            }
        }
        let stop = |file: usize, current: N<'a>| {
            let span = span_of(file, current);
            let is_name = calls.contains(&span) && current.children().is_empty()
                || calls.contains(&span) && current.kind() == "scoped_identifier";
            is_name
                || own == Some(span)
                || current.is(lang.function_types())
                || current.kind() == "async_block"
                || is_handler(file, current)
                // Its value is of the code before it.
                || lang == Lang::Rust && current.kind() == "identifier" && self.is_local(current)
        };
        self.step((file, node), &stop, &mut Visited::default(), later);
    }
}

/// The parts of the code that go on after the code around them.
const LATER: &[&str] = &["async_block", "generator_expression", "go_statement"];

/// The function of JavaScript or Python has an `async`.
fn is_async(function: N) -> bool {
    let mut parts = function.children().into_iter();
    parts.any(|part| part.kind() == "async")
}

/// The function of the call as the code writes it, and its name: `kit.save` and `save` of
/// `kit.save(x)`. None for `(self.save)(x)`, `make()(x)`.
fn called_name(call: N) -> Option<(N, N)> {
    let mut whole = called(call)?;
    if whole.kind() == "generic_function" {
        whole = whole.field("function")?;
    }
    let name = match whole.kind() {
        "identifier" | "scoped_identifier" => whole,
        "field_expression" | "selector_expression" => whole.field("field")?,
        "member_expression" => whole.field("property")?,
        "attribute" => whole.field("attribute")?,
        _ => return None,
    };
    Some((whole, name))
}
