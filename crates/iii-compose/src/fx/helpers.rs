// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A private function is a helper of the functions that call it: only its own worker can call it.
//!
//! ```text
//! w::put (public) ──► w::on-change (private) ──► w::log (private)
//!
//! the lines of w::put    the ones of all three. Each one needs what a line that functions share
//!                        needs (see `shared`): a case of w::put ran it, or w::put lists each use of
//!                        the step that did. A type of w::on-change is in the list of w::put
//! w::on-change           a line counts when a case ran it whose function calls w::on-change, and
//!                        each use of the step has a type of that function or of what it calls
//! ```
//!
//! So a use that the type of w::put explains, and that w::on-change did, is in the list of w::put.
//! Another function that calls w::on-change needs the same line in a step whose uses it lists.

use std::collections::{BTreeMap, BTreeSet};

use super::judge::calls_of;
use super::run::{OneRun, Plan, is_private};
use super::shared::Use;

/// (file, first, last)
type Span = (String, usize, usize);

#[derive(Clone, Debug, Default)]
pub struct Helpers {
    /// The private functions that each public one calls, also through another private one.
    of: BTreeMap<String, BTreeSet<String>>,
    /// The lines of each public one of `of` without the ones of its helpers.
    own: BTreeMap<String, Vec<Span>>,
    /// The private functions with code that the scan did not find, or not all of it.
    not_read: BTreeSet<String>,
    /// The private functions that can run code that the scan does not know: see `Plan::limits_of`.
    limited: BTreeSet<String>,
    /// The private functions with a call whose id the check does not know: it can be another one.
    calls_any: BTreeSet<String>,
}

impl Helpers {
    pub fn new(each: &[OneRun]) -> Helpers {
        let Some((plan, handlers)) = each
            .first()
            .and_then(|one| Some((&one.plan, one.plan.handlers.as_ref()?)))
        else {
            return Helpers::default();
        };
        let is_private = |id: &str| {
            let mut runs = each.iter();
            plan.private.contains(id) || runs.any(|one| is_private(&one.run.catalog, id))
        };
        let ids = each.iter().flat_map(|one| one.run.catalog.keys());
        let ids = ids.chain(handlers.keys()).filter(|id| is_private(id));
        let private: BTreeSet<String> = ids.cloned().collect();
        // From the source, and not from the `interface.json` of another worker with the same id.
        let calls = |id: &String| calls_of(id, &plan.types, &plan.sites).into_keys();
        let calls: BTreeMap<&String, Vec<Option<String>>> = handlers
            .keys()
            .map(|id| (id, calls(id).collect()))
            .collect();
        let of = |id: &String| {
            let mut out: BTreeSet<String> = BTreeSet::new();
            let mut todo = vec![id.clone()];
            while let Some(id) = todo.pop() {
                for called in calls.get(&id).into_iter().flatten().flatten() {
                    if private.contains(called) && out.insert(called.clone()) {
                        todo.push(called.clone());
                    }
                }
            }
            (id.clone(), out)
        };
        let public = handlers.keys().filter(|id| !private.contains(*id));
        let of: BTreeMap<_, _> = public.map(of).filter(|(_, of)| !of.is_empty()).collect();
        let own = of.keys().map(|id| (id.clone(), handlers[id].clone()));
        let is_read = |id: &String| {
            let mut unread = plan.unread.iter();
            handlers.get(id).is_some_and(|lines| !lines.is_empty())
                && !unread.any(|unread| unread.id.as_ref() == Some(id))
        };
        let calls_an_unknown = |id: &&String| {
            let calls = calls.get(*id);
            calls.is_some_and(|calls| calls.contains(&None))
        };
        let is_limited = |id: &&String| plan.limits_of.contains_key(*id);
        Helpers {
            limited: private.iter().filter(is_limited).cloned().collect(),
            calls_any: private.iter().filter(calls_an_unknown).cloned().collect(),
            own: own.collect(),
            of,
            not_read: private.into_iter().filter(|id| !is_read(id)).collect(),
        }
    }

    /// Why the function has lines that the check does not know.
    pub fn not_read(&self, function_id: &str) -> Option<String> {
        let its = self.of.get(function_id)?;
        let first = |of: &BTreeSet<String>| its.intersection(of).next().cloned();
        let reasons = [
            (&self.not_read, "the check cannot read the code of that one"),
            (
                &self.limited,
                "the scan does not follow each function that that one can run",
            ),
            (
                &self.calls_any,
                "that one calls an id that the check does not know",
            ),
        ];
        let mut reasons = reasons.into_iter();
        let (id, why) = reasons.find_map(|(of, why)| Some((first(of)?, why)))?;
        Some(format!("it calls {id}, a private function, and {why}"))
    }

    /// The function lists what each of its helpers lists.
    pub fn add_to(&self, uses: &mut Option<Vec<Use>>) {
        for one in uses.iter_mut().flatten() {
            let lists = |(id, helpers): (&String, &BTreeSet<String>)| {
                (!helpers.is_disjoint(&one.listed_by)).then(|| id.clone())
            };
            let more: Vec<String> = self.of.iter().filter_map(lists).collect();
            one.listed_by.extend(more);
        }
    }

    /// Gives each function the lines of its helpers that a call can run. Not the ones that only the
    /// registration of the helper runs, or an observer that comes or goes.
    pub fn give_lines(&self, plan: &mut Plan) {
        for (id, helpers) in &self.of {
            // The lines that a hook alone does not run.
            let mut plain = without_hooks(plan, id, &self.own[id]);
            for helper in helpers {
                plain.extend(without_hooks(plan, helper, code_of(plan, helper)));
                let hooks = plan.hooks.get(helper).cloned().unwrap_or_default();
                let of_calls = |span: &&Span| !hooks.of_observers.contains(span);
                let lines: Vec<Span> = code_of(plan, helper)
                    .iter()
                    .filter(of_calls)
                    .cloned()
                    .collect();
                if let Some(called) = plan.called.get_mut(id) {
                    add_spans(called, &lines);
                }
                let handlers = plan.handlers.get_or_insert_default();
                add_spans(handlers.entry(id.clone()).or_default(), &lines);
                if !hooks.of_calls.is_empty() {
                    let into = plan.hooks.entry(id.clone()).or_default();
                    add_spans(&mut into.of_calls, &hooks.of_calls);
                }
            }
            if let Some(hooks) = plan.hooks.get_mut(id) {
                hooks.of_calls.retain(|span| !plain.contains(span));
            }
        }
    }

    /// Whether this place is code of the function or of a helper, and not of what is around it on the
    /// line, as the call that registers it.
    pub fn is_code_of(
        &self,
        plan: &Plan,
        function_id: &str,
        file: &str,
        line: u32,
        column: u32,
    ) -> bool {
        let (line, column) = (line as usize, column as usize);
        // `None`: the line is not of this one.
        let is_code = |id: &str| {
            let spans = self.own.get(id);
            let spans = spans.or_else(|| plan.handlers.as_ref()?.get(id));
            let mut spans = spans.into_iter().flatten();
            let has_line = spans.any(|span| span.0 == file && (span.1..=span.2).contains(&line));
            let parts = plan.parts.get(id).into_iter().flatten();
            let parts = parts.filter(|part| part.0 == file && part.1 == line);
            let mut parts = parts.peekable();
            has_line.then(|| {
                parts.peek().is_none() || parts.any(|part| (part.2..part.3).contains(&column))
            })
        };
        let helpers = self.of.get(function_id).into_iter().flatten();
        let ids = helpers.map(String::as_str).chain([function_id]);
        let of_each: Vec<bool> = ids.filter_map(is_code).collect();
        of_each.is_empty() || of_each.contains(&true)
    }
}

/// The lines of the function that a call of it can run. With its hooks.
pub fn code_of<'a>(plan: &'a Plan, id: &str) -> &'a [Span] {
    let all = plan.called.get(id);
    let all = all.or_else(|| plan.handlers.as_ref()?.get(id));
    all.map(Vec::as_slice).unwrap_or_default()
}

/// The lines that a hook alone does not run.
pub fn without_hooks(plan: &Plan, id: &str, lines: &[Span]) -> Vec<Span> {
    let of_hooks = plan.hooks.get(id);
    let is_hook = |span: &&Span| of_hooks.is_some_and(|hooks| hooks.all().any(|one| one == *span));
    lines
        .iter()
        .filter(|span| !is_hook(span))
        .cloned()
        .collect()
}

fn add_spans(into: &mut Vec<Span>, more: &[Span]) {
    into.extend_from_slice(more);
    into.sort();
    into.dedup();
}
