// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The lines that a function shares with other code, as a helper of two functions.
//!
//! ```text
//! a line of the function
//!   a case of the function ran it                                              it counts
//!   the function is private, no other one has the line, and a case of one
//!   that calls it ran it. The private function lists each use of the step, or
//!   nothing on the line can have an effect                                     it counts
//!   a clean step ran it, and the function lists each use that the check saw     it counts
//!   only the start ran it, and no case ran a function around it: code of the
//!   registration                                                                it counts
//!   else                                                                        it did not run
//!
//! a clean step   the start, or a step of a case that breaks nothing, with no mock that answers with
//!                an error, with no second call, and not without the mocks of the case. For a step
//!                with something broken: `Runs::added`
//! ```
//!
//! With other arguments, the line can do in the function what it did in the other step. When the
//! function does not list that, nothing says it. For a function that states no effect at all, a line
//! that only the case of another function ran does not count.
//!
//! ```text
//! iii.register_function("w::f", RegisterFunction::new(save).description(text()));
//!                                                     ^^^^ a call runs `save`, and what it calls
//!     only the start runs the line, and `text`: code of the registration
//! ```
//!
//! A whole function that a call can run is no code of the registration, also when only the start ran it:
//! `let step = if input.all { flush } else { noop };`, where the start ran `flush` and the case `noop`.
//! So it needs a step whose uses the function lists.
//!
//! A step says which calls on its lines did not run (`urgent && save()`). When no step that counts for
//! the function ran a call, the line did not run for it. But for a call that can do nothing: see
//! [`Acts`].

use std::collections::{BTreeMap, BTreeSet};

use iii_fx_scan::Call;

use super::acts::Acts;
use super::judge::{Found, Ran, Thing, covers, kind_of};
use super::run::{Case, Lines, OneRun, Plan, Step, does_call, is_private, spans};
use super::runs::Runs;

/// Something that a step did, and the functions that list it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Use {
    /// For the author: `write of the file /work/x`.
    pub what: String,
    pub listed_by: BTreeSet<String>,
}

/// Of each line, the calls on it, by the column of their names.
pub type Calls = BTreeMap<String, BTreeMap<u32, BTreeSet<u32>>>;

/// What did not run for a function, of each line: these calls on it, or the line itself (`None`).
pub type Open = BTreeMap<String, BTreeMap<u32, Option<BTreeSet<u32>>>>;

/// What a private function ran in a step of a function that calls it.
#[derive(Clone, Debug, Default)]
pub struct Its {
    /// The lines that no other function has.
    pub lines: Lines,
    /// What the check saw in the step, and the private function does not list. A call on one of its
    /// lines can have done it, and only the list of the other function says it.
    pub not_listed: Vec<Use>,
}

/// The lines of a step, for the functions that it is not of.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    /// The functions of the case. None for the start, and for a case that the engine refused.
    pub functions: Vec<String>,
    /// Each private function that states an effect, when the function of the case calls it. The engine
    /// refuses its own cases.
    pub private: BTreeMap<String, Its>,
    /// The private functions with no effect that the function of the case calls: each line counts for
    /// one that is in [`RunResult::shown`](super::run::RunResult::shown). [`Runs`] keeps only these.
    pub bare: Vec<String>,
    /// For the author: "`a case` of w::f". None: the start.
    pub case: Option<String>,
    pub lines: Lines,
    /// The calls on `lines` that did not run.
    pub off: Calls,
    /// `None`: the step is not clean.
    pub uses: Option<Vec<Use>>,
}

/// The function and what it calls: the list of the function says what each of them lists.
fn chain_of(id: &str, plan: &Plan) -> BTreeSet<String> {
    let mut chain = does_call(&[id.to_string()], &plan.project);
    chain.insert(id.to_string());
    chain
}

/// What each private function ran in the step (`lines`), with what the check saw there.
pub fn of_private(
    lines: BTreeMap<String, Lines>,
    step: &Step,
    seen: &[Thing],
    plan: &Plan,
) -> BTreeMap<String, Its> {
    if lines.is_empty() {
        return BTreeMap::new();
    }
    let ran = step.snapshot.as_ref().map(|snapshot| &snapshot.last);
    let no_line = with_no_line(seen, &step.calls, ran, &plan.sites);
    let uses = seen.iter().filter_map(|thing| {
        let types = plan.types.iter();
        let types = types.filter(|found| covers(found.effect.as_ref(), thing));
        let listed_by = types.flat_map(|found| found.functions.clone()).collect();
        listed(thing, listed_by, &no_line, &plan.sites)
    });
    let uses: Vec<Use> = uses.chain(unclear(step)).collect();
    let its = lines.into_iter().map(|(id, lines)| {
        let chain = chain_of(&id, plan);
        let not_listed = uses.iter().filter(|one| one.listed_by.is_disjoint(&chain));
        let not_listed = not_listed.cloned().collect();
        (id, Its { lines, not_listed })
    });
    its.collect()
}

/// The called functions that no line of the step explains. A line that ran with a call of an unknown id
/// explains one that no line with its id does. That one can be a function of the worker: it is in
/// `calls`, the ones of the step, and `seen` does not have it.
fn with_no_line<'a>(
    seen: &'a [Thing],
    calls: &'a [String],
    ran: Option<&Ran>,
    sites: &[Call],
) -> BTreeSet<&'a String> {
    let sites = sites
        .iter()
        .filter(|site| is_in(ran, &site.file, site.line));
    let (known, unknown): (Vec<&Call>, _) = sites.partition(|site| site.target.is_some());
    let known: BTreeSet<&String> = known.iter().flat_map(|site| &site.target).collect();
    let called = seen.iter().filter_map(|thing| match thing {
        Thing::Call(called) => Some(called),
        _ => None,
    });
    let called = called.chain(calls);
    let left: BTreeSet<&String> = called.filter(|called| !known.contains(called)).collect();
    let places: BTreeSet<_> = unknown.iter().map(|site| (&site.file, site.line)).collect();
    match left.len() > places.len() {
        true => left,
        false => BTreeSet::new(),
    }
}

/// The use, with the functions that have a type for it, and for a call the ones that can make it.
/// `None`: a call that is not in `no_line`: its line is of the functions that have the call.
fn listed(
    thing: &Thing,
    mut listed_by: BTreeSet<String>,
    no_line: &BTreeSet<&String>,
    sites: &[Call],
) -> Option<Use> {
    if let Thing::Call(called) = thing {
        if !no_line.contains(called) {
            return None;
        }
        let can_be = |site: &&Call| site.target.as_ref().is_none_or(|id| id == called);
        let can_be = sites.iter().filter(can_be);
        listed_by.extend(can_be.flat_map(|site| site.functions.clone()));
    }
    Some(Use {
        what: thing.text(),
        listed_by,
    })
}

/// The first use of a database that the check could not read to its end.
fn unclear(step: &Step) -> Option<Use> {
    let db = step.databases.iter().find(|db| !db.complete)?;
    Some(Use {
        what: format!(
            "something on {}:{} that the check does not know",
            db.host, db.port
        ),
        listed_by: BTreeSet::new(),
    })
}

/// The first thing that a function does not list, or `None`.
pub fn not_listed<'a>(uses: &'a Option<Vec<Use>>, function_id: &str) -> Option<&'a str> {
    let Some(uses) = uses else {
        return Some("the case has a second call, or ran without its mocks");
    };
    let unlisted = |one: &&Use| !one.listed_by.contains(function_id);
    uses.iter().find(unlisted).map(|one| one.what.as_str())
}

/// What the check saw in a step. `case`: `None` for the start. `no_count`: the types on a line that can
/// have run, and nobody knows it. `None`: the step is not clean.
pub fn uses_of(
    case: Option<&Case>,
    step: &Step,
    seen: &[Thing],
    types: &[Found],
    no_count: &BTreeSet<usize>,
    sites: &[Call],
) -> Option<Vec<Use>> {
    if !step.second.is_empty() {
        return None;
    }
    let ran = step.snapshot.as_ref().map(|snapshot| &snapshot.last);
    let did_run = |file: &String, line: usize| is_in(ran, file, line);
    let types = types.iter().enumerate();
    let types: Vec<(&Found, bool)> = types
        .map(|(t, found)| {
            (
                found,
                no_count.contains(&t) || did_run(&found.file, found.line),
            )
        })
        .collect();
    let no_line = with_no_line(seen, &step.calls, ran, sites);
    let mut out = Vec::new();
    for thing in seen {
        let by = || {
            let types = types.iter();
            types.filter(|(found, _)| covers(found.effect.as_ref(), thing))
        };
        let mut listed_by: BTreeSet<String> = by().flat_map(|(t, _)| t.functions.clone()).collect();
        // The connection does not show the operation: each kind that the step states there.
        if let Thing::External { .. } = thing {
            let stated = by().filter(|(_, ran)| *ran);
            let stated: BTreeSet<Option<&str>> = stated.map(|(found, _)| kind_in(found)).collect();
            listed_by.retain(|id| {
                let its = by().filter(|(found, _)| found.functions.contains(id));
                stated.is_subset(&its.map(|(found, _)| kind_in(found)).collect())
            });
        }
        out.extend(listed(thing, listed_by, &no_line, sites));
    }
    out.extend(unclear(step));
    // The step can have stopped before an effect that a type on a line of it states. With something
    // broken, also one that ended well.
    if case.is_some_and(|case| !step.ok || case.breaks()) {
        for (found, _) in types.iter().filter(|(_, ran)| *ran) {
            let is_same = |(other, _): &&(&Found, bool)| match &found.effect {
                Some(_) => other.effect == found.effect,
                None => std::ptr::eq(*other, *found),
            };
            let same = types.iter().filter(is_same);
            out.push(Use {
                what: format!("`{}` at {}", found.text, found.place()),
                listed_by: same.flat_map(|(t, _)| t.functions.clone()).collect(),
            });
        }
    }
    Some(out)
}

fn kind_in(found: &Found) -> Option<&str> {
    found.effect.as_ref().and_then(kind_of)
}

fn is_in(ran: Option<&Ran>, file: &String, line: usize) -> bool {
    let lines = ran.and_then(|ran| ran.get(file));
    lines.is_some_and(|lines| lines.iter().any(|n| *n as usize == line))
}

/// The lines of `step` as a set.
pub fn lines_of(step: &Step) -> Lines {
    let files = step.snapshot.iter().flat_map(|snapshot| &snapshot.last);
    let files = files.map(|(file, lines)| (file.clone(), lines.iter().copied().collect()));
    files.collect()
}

/// The calls on the lines of `step` that did not run.
pub fn off_of(step: &Step) -> Calls {
    let mut out = Calls::new();
    let files = step.snapshot.iter().flat_map(|step| &step.not_called);
    for (file, calls) in files.filter(|(_, calls)| !calls.is_empty()) {
        let into = out.entry(file.clone()).or_default();
        for call in calls {
            into.entry(call.line).or_default().insert(call.column);
        }
    }
    out
}

/// Keeps the calls that hold a function.
pub fn only_acts(off: &mut Calls, acts: &Acts) {
    for (file, lines) in off {
        for (line, calls) in lines {
            calls.retain(|column| acts.holds(file, *line, *column));
        }
    }
}

/// Adds a step that ran the line, but for the calls in `off`, to what is open of the line.
pub fn ran(open: &mut Option<BTreeSet<u32>>, off: &Calls, file: &str, line: u32) {
    let off = off.get(file).and_then(|lines| lines.get(&line));
    match open {
        Some(open) => open.retain(|at| off.is_some_and(|off| off.contains(at))),
        None => *open = Some(off.cloned().unwrap_or_default()),
    }
}

/// The lines that are in one of the spans.
fn within(lines: &Lines, of: &[(String, usize, usize)]) -> Lines {
    let mut out = Lines::new();
    for (file, first, last) in of {
        let Some(lines) = lines.get(file) else {
            continue;
        };
        let mut its = lines.range(*first as u32..=*last as u32).peekable();
        if its.peek().is_some() {
            out.entry(file.clone()).or_default().extend(its);
        }
    }
    out
}

pub fn add(into: &mut Lines, lines: &Lines) {
    for (file, lines) in lines {
        into.entry(file.clone()).or_default().extend(lines);
    }
}

/// The lines that ran in a case.
pub fn in_cases(each: &[OneRun]) -> Lines {
    let mut out = Lines::new();
    let steps = each.iter().flat_map(|one| &one.run.steps);
    for step in steps.filter(|step| step.case.is_some()) {
        add(&mut out, &step.lines);
    }
    out
}

/// For the author.
pub fn call_at(file: &str, line: u32, column: u32) -> String {
    format!("the call at {file}:{line}:{column}")
}

pub fn text_of(lines: &Lines) -> String {
    let lines = lines.iter();
    let lines = lines.map(|(file, lines)| format!("{file}:{}", spans(lines)));
    Vec::from_iter(lines).join(", ")
}

impl Runs {
    /// The lines of the function that ran, and that do not count for it (see the module). `strict`:
    /// no line of the case of another function counts.
    pub(super) fn not_its(&self, function_id: &str, strict: bool) -> Open {
        let mut open = Open::new();
        let handlers = self.plan.handlers.as_ref();
        let Some(own) = handlers.and_then(|handlers| handlers.get(function_id)) else {
            return open;
        };
        let is_shown = self
            .of_function(function_id)
            .shown
            .contains_key(function_id);
        let is_all_of = |step: &Shown| {
            let its = step.private.get(function_id);
            its.is_none_or(|its| its.not_listed.is_empty())
        };
        // The steps in which another function can have done something come last.
        let steps = self.shown_to(function_id);
        let (last, first): (Vec<_>, _) = steps.partition(|step| !is_all_of(step));
        for step in first.into_iter().chain(last) {
            let is_in = |ids: &[String]| ids.iter().any(|id| id == function_id);
            let is_its = is_in(&step.functions) || is_shown && is_in(&step.bare);
            let private = step.private.get(function_id);
            let is_all = is_all_of(step);
            let can_count = step.case.is_none() || !strict;
            let counts = is_its || can_count && not_listed(&step.uses, function_id).is_none();
            for (file, lines) in within(&step.lines, own) {
                let private = private.and_then(|its| its.lines.get(&file));
                let into = open.entry(file.clone()).or_default();
                for line in lines {
                    let left = into.entry(line).or_default();
                    let is_private = private.is_some_and(|private| private.contains(&line));
                    if !(counts || is_private) {
                        continue;
                    }
                    if !counts && !is_all {
                        self.ran_with_another(own, left, &step.off, (&file, line));
                    } else {
                        ran(left, &step.off, &file, line);
                    }
                }
            }
        }
        for (file, lines) in &mut open {
            let no_code = self.plan.no_code.get(file);
            lines.retain(|line, left| {
                if let Some(calls) = left {
                    calls.retain(|column| self.is_its_code(function_id, file, *line, *column));
                }
                !left.as_ref().is_some_and(BTreeSet::is_empty)
                    && !no_code.is_some_and(|lines| lines.contains(line))
                    && (!self.is_of_the_start(file, *line)
                        || self.is_called(function_id, file, *line))
            });
        }
        open.retain(|_, lines| !lines.is_empty());
        open
    }

    /// Whether this place on a line of the function is its code. The other part of its first line can
    /// be the call that registers it.
    fn is_its_code(&self, function_id: &str, file: &str, line: u32, column: u32) -> bool {
        let parts = self.plan.parts.get(function_id).into_iter().flatten();
        let mut parts = parts.filter(|part| part.0 == file && part.1 == line as usize);
        let mut parts = parts.by_ref().peekable();
        parts.peek().is_none() || parts.any(|part| (part.2..part.3).contains(&(column as usize)))
    }

    /// The functions around the line, the innermost one first: a closure and a loop are one too (see
    /// [`Scan::bodies`](iii_fx_scan::Scan::bodies)). None at the top of the file.
    fn around(&self, file: &str, line: u32) -> Vec<(usize, usize)> {
        let bodies = self.plan.bodies.get(file).into_iter().flatten();
        let around = bodies.filter(|(first, last)| (*first..=*last).contains(&(line as usize)));
        let mut around: Vec<(usize, usize)> = around.copied().collect();
        around.sort_by_key(|(first, last)| last - first);
        around
    }

    /// Whether a call of the function can run a whole function around the line: not only a part of one,
    /// as the statement of the registration.
    fn is_called(&self, function_id: &str, file: &str, line: u32) -> bool {
        let all = self.plan.called.get(function_id);
        let all = all.or_else(|| self.plan.handlers.as_ref()?.get(function_id));
        let around = self.around(file, line);
        let mut own = all.into_iter().flatten().filter(|span| span.0 == file);
        own.any(|of| around.iter().any(|body| of.1 <= body.0 && body.1 <= of.2))
    }

    /// Whether only the start ran the line, and no case ran a function around it. A case that ran a
    /// closure, or a loop of the start that goes on, did not run the function around that.
    fn is_of_the_start(&self, file: &str, line: u32) -> bool {
        let Some(in_cases) = self.in_cases.get(file) else {
            return true;
        };
        if in_cases.contains(&line) {
            return false;
        }
        // The first line of a function says that somebody called it. Not in Python, where it can be a
        // docstring: there, the line of a small `lambda` is also one of the function around it.
        let is_python = file.ends_with(".py");
        let ran = |body: &(usize, usize)| {
            let mut lines = in_cases.range(body.0 as u32..=body.1 as u32);
            lines.any(|&line| {
                let around = self.around(file, line);
                let mut of = around
                    .iter()
                    .filter(|(first, last)| !is_python || first < last);
                line as usize == body.0 || of.next() == Some(body)
            })
        };
        !self.around(file, line).iter().any(ran)
    }

    /// Why these lines and calls of [`Runs::not_its`] do not count, for the author: each one with the
    /// first step that ran it.
    pub(super) fn why_not_its(&self, function_id: &str, open: &Open) -> Vec<String> {
        let mut left = open.clone();
        let mut out = Vec::new();
        let to_do = match is_private(&self.run.catalog, function_id) {
            true => "add a case of a function that calls it, with no such use, that runs it",
            false => "add a case of this function that runs it",
        };
        for step in self.shown_to(function_id) {
            let (mut its, mut calls) = (Lines::new(), Vec::new());
            for (file, lines) in &mut left {
                let Some(in_step) = step.lines.get(file) else {
                    continue;
                };
                lines.retain(|line, open| {
                    if !in_step.contains(line) {
                        return true;
                    }
                    let Some(open) = open else {
                        its.entry(file.clone()).or_default().insert(*line);
                        return false;
                    };
                    let before = open.clone();
                    let mut after = Some(std::mem::take(open));
                    ran(&mut after, &step.off, file, *line);
                    *open = after.unwrap_or_default();
                    let ran = before.difference(open);
                    calls.extend(ran.map(|column| call_at(file, *line, *column)));
                    !open.is_empty()
                });
            }
            let more = calls.len().saturating_sub(5);
            calls.truncate(5);
            if more > 0 {
                calls.push(format!("{more} more calls"));
            }
            if !its.is_empty() {
                calls.insert(0, text_of(&its));
            }
            if calls.is_empty() {
                continue;
            }
            let lines = calls.join(", ");
            let of = match &step.case {
                Some(case) => format!("in the case {case}"),
                None => "at the start".to_string(),
            };
            let of_private = step.private.get(function_id);
            let of_private = of_private.and_then(|its| its.not_listed.first());
            let what = of_private.map(|one| one.what.as_str());
            let what = what.or_else(|| not_listed(&step.uses, function_id));
            let why = match what {
                Some(what) => format!(", with a use that this function does not list ({what})"),
                None => String::new(),
            };
            out.push(format!("{lines} ran only {of}{why}: {to_do}"));
        }
        out
    }

    /// For the author: what a private function ran only in a step with a use that it does not list,
    /// when a function that calls it, and that `is_sure` names, does not list the use, and no case of
    /// that function ran the line. When the private function did it, that list is without it.
    pub(super) fn only_with_others(&self, is_sure: impl Fn(&str) -> bool) -> Vec<String> {
        let steps = || self.each.iter().flat_map(|one| &one.run.steps);
        let with_faults = self.written.iter().flat_map(|written| &written.each);
        let with_faults = with_faults.flat_map(|one| &one.run.faults.steps);
        let of_cases = steps().map(|s| (&s.functions, &s.lines, &s.off, false));
        let of_cases = of_cases.chain(with_faults.map(|s| (&s.functions, &s.lines, &s.off, true)));
        let of_cases: Vec<(&Vec<String>, &Lines, &Calls, bool)> = of_cases.collect();
        let callers = self.plan.handlers.iter().flat_map(BTreeMap::keys);
        let callers = callers.filter(|id| is_sure(id));
        let callers: Vec<_> = callers.map(|id| (id, chain_of(id, &self.plan))).collect();
        let private: BTreeSet<&String> = steps().flat_map(|step| step.private.keys()).collect();
        // Of each private function, case and use: what ran, and the callers that do not say it.
        let mut found: BTreeMap<[&str; 3], (BTreeSet<String>, BTreeSet<&str>)> = BTreeMap::new();
        for id in private {
            let its = || steps().filter_map(|step| Some((step, step.private.get(id)?)));
            let mut open = Open::new();
            for (file, lines) in its().flat_map(|(_, its)| &its.lines) {
                let no_code = self.plan.no_code.get(file);
                let lines = lines
                    .iter()
                    .filter(|line| !no_code.is_some_and(|no| no.contains(line)));
                let into = open.entry(file.clone()).or_default();
                into.extend(lines.map(|line| (*line, None)));
            }
            let own = self.plan.handlers.as_ref().and_then(|all| all.get(id));
            let own = own.map(Vec::as_slice).unwrap_or_default();
            let take = |open: &mut Open, lines: &Lines, off: &Calls, can_hide: bool| {
                each_of(open, lines, |open, file, line| match can_hide {
                    true => self.ran_with_another(own, open, off, (file, line)),
                    false => ran(open, off, file, line),
                });
            };
            for (step, its) in its() {
                let can_hide = !its.not_listed.is_empty();
                take(&mut open, &its.lines, &step.off, can_hide);
            }
            for (caller, chain) in callers.iter().filter(|(_, chain)| chain.contains(id)) {
                let mut open = open.clone();
                for (functions, lines, off, can_hide) in &of_cases {
                    if functions.contains(caller) {
                        take(&mut open, lines, off, *can_hide);
                    }
                }
                for (step, its) in its() {
                    let is_new = |one: &&Use| one.listed_by.is_disjoint(chain);
                    let (Some(one), Some(case)) = (its.not_listed.iter().find(is_new), &step.case)
                    else {
                        continue;
                    };
                    let what = open_in(&open, &its.lines, &step.off);
                    if !what.is_empty() {
                        let of = [id.as_str(), case.as_str(), one.what.as_str()];
                        let (all, callers) = found.entry(of).or_default();
                        all.extend(what);
                        callers.insert(caller);
                    }
                }
            }
        }
        let texts = found.into_iter().map(|([id, case, what], (lines, callers))| {
            let lines = Vec::from_iter(lines).join(", ");
            let callers = Vec::from_iter(callers).join(", ");
            format!(
                "{id}: {lines} ran in the case {case}, with a use that {id} does not list ({what}). \
                 The check does not know which function did it. When it was {id}, add the type: \
                 without it, interface.json does not show the use on {callers}, and no case of \
                 {callers} ran this."
            )
        });
        texts.collect()
    }
}

/// Each line of `open` that is one of these.
fn each_of(
    open: &mut Open,
    lines: &Lines,
    mut of: impl FnMut(&mut Option<BTreeSet<u32>>, &str, u32),
) {
    for (file, open) in open {
        let Some(lines) = lines.get(file) else {
            continue;
        };
        for (line, open) in open.iter_mut().filter(|(line, _)| lines.contains(line)) {
            of(open, file, *line);
        }
    }
}

/// For the author: what the step ran of what is open.
fn open_in(open: &Open, lines: &Lines, off: &Calls) -> Vec<String> {
    let (mut whole, mut calls) = (Lines::new(), Vec::new());
    for (file, lines) in lines {
        let of_file = open.get(file).into_iter().flatten();
        for (line, open) in of_file.filter(|(line, _)| lines.contains(line)) {
            let off = off.get(file).and_then(|lines| lines.get(line));
            match open {
                None => drop(whole.entry(file.clone()).or_default().insert(*line)),
                Some(open) => {
                    let ran = open
                        .iter()
                        .filter(|at| !off.is_some_and(|off| off.contains(at)));
                    calls.extend(ran.map(|column| call_at(file, *line, *column)));
                }
            }
        }
    }
    if !whole.is_empty() {
        calls.insert(0, text_of(&whole));
    }
    calls
}

#[cfg(test)]
mod tests {
    use iii_fx_coverage::Snapshot;
    use iii_fx_scan::Risk;
    use indexmap::IndexMap;

    use super::super::json::{Json, Obj};
    use super::super::judge::{Scanned, project_of};
    use super::super::run::{DbSeen, Second};
    use super::*;

    const A: &str = "w::a";
    const B: &str = "w::b";

    fn obj(text: &str) -> Obj {
        let json: Json = serde_json::from_str(text).expect("JSON");
        json.as_obj().expect("an object").clone()
    }

    fn found(line: usize, effect: &str, functions: &[&str]) -> Found {
        Found {
            file: "w.ts".into(),
            line,
            // The statement of a type can be too large: nothing here reads it.
            lines: (1, 99),
            text: format!("T{line}"),
            effect: (!effect.is_empty()).then(|| obj(effect)),
            why: String::new(),
            functions: functions.iter().map(|id| id.to_string()).collect(),
        }
    }

    fn step(ran: &[u32]) -> Step {
        Step {
            ok: true,
            snapshot: Some(Snapshot {
                last: [("w.ts".to_string(), ran.to_vec())].into(),
                ..Snapshot::default()
            }),
            ..Step::default()
        }
    }

    fn file(access: &str, path: &str) -> Thing {
        Thing::File {
            access: access.into(),
            path: path.into(),
        }
    }

    /// Whether `w::a` lists each use of the step of `w::b`.
    fn lists(step: &Step, seen: &[Thing], types: &[Found], sites: &[Call]) -> bool {
        let uses = uses_of(
            Some(&Case::default()),
            step,
            seen,
            types,
            &BTreeSet::new(),
            sites,
        );
        not_listed(&uses, A).is_none()
    }

    #[test]
    fn a_file_needs_a_type_of_its_kind_and_place() {
        let delete = r#"{"kind": "delete", "folder": "/d/"}"#;
        let seen = [file("delete", "/d/x")];
        for (effect, is_listed) in [
            (delete, true),
            (r#"{"kind": "delete", "file": "/d/x"}"#, true),
            (r#"{"kind": "delete", "file": "/d/y"}"#, false),
            (r#"{"kind": "write", "folder": "/d/"}"#, false),
            ("", false),
        ] {
            // Its line did not run: `w::a` lists it all the same.
            let types = [found(1, delete, &[B]), found(2, effect, &[A])];
            assert_eq!(
                lists(&step(&[1]), &seen, &types, &[]),
                is_listed,
                "{effect}"
            );
        }
        assert!(lists(&step(&[1]), &[], &[], &[]));
    }

    /// Nobody knows if the line of the type ran: the step can have done what it states.
    #[test]
    fn a_type_on_a_line_with_no_count_can_have_run() {
        let at = |kind: &str| format!(r#"{{"kind": "{kind}", "host": "api", "port": 80}}"#);
        let seen = [Thing::External {
            protocol: "tcp".into(),
            host: "api".into(),
            port: 80,
        }];
        let types = [found(1, &at("get"), &[A, B]), found(2, &at("post"), &[B])];
        let with = |no_count: BTreeSet<usize>| {
            let uses = uses_of(None, &step(&[1]), &seen, &types, &no_count, &[]);
            not_listed(&uses, A).is_none()
        };
        assert!(with([].into()));
        assert!(!with([1].into()));
    }

    /// The connection does not say what the step did there: the types on its lines do.
    #[test]
    fn a_connection_needs_each_kind_of_the_step() {
        let at = |kind: &str| format!(r#"{{"kind": "{kind}", "host": "api", "port": 80}}"#);
        let seen = [Thing::External {
            protocol: "tcp".into(),
            host: "api".into(),
            port: 80,
        }];
        let types = [
            found(1, &at("get"), &[A]),
            found(2, &at("get"), &[B]),
            found(3, &at("post"), &[B]),
        ];
        assert!(lists(&step(&[2]), &seen, &types, &[]));
        assert!(!lists(&step(&[2, 3]), &seen, &types, &[]));
        assert!(!lists(&step(&[2]), &seen, &types[1..], &[]));
        // The mock shows it: the kind is in the thing.
        let posted = [Thing::Http {
            host: "api".into(),
            port: 80,
            method: "POST".into(),
        }];
        assert!(!lists(&step(&[2, 3]), &posted, &types, &[]));
    }

    #[test]
    fn a_call_is_of_the_line_that_makes_it() {
        let site = |line: usize, target: Option<&str>, of: &str| Call {
            file: "w.ts".into(),
            line,
            target: target.map(String::from),
            how: "fixed text".into(),
            text: String::new(),
            functions: vec![of.into()],
        };
        let seen = [Thing::Call("x::y".into())];
        let with = |sites: &[Call]| lists(&step(&[1]), &seen, &[], sites);
        // No line of the source shows it.
        assert!(!with(&[]));
        assert!(!with(&[site(1, Some("x::z"), B)]));
        // The line of the call ran, and it is not a line of `w::a`.
        assert!(with(&[site(1, Some("x::y"), B)]));
        assert!(with(&[site(1, None, B)]));
        // The line did not run: only the functions that have the call list it.
        assert!(!with(&[site(2, Some("x::y"), B)]));
        assert!(with(&[site(2, Some("x::y"), A)]));

        // Two calls, and one line with an unknown id: the other call has no line.
        let seen = ["x::y", "x::z"].map(|id| Thing::Call(id.into()));
        let with = |sites: &[Call]| lists(&step(&[1, 3]), &seen, &[], sites);
        assert!(!with(&[site(1, None, B)]));
        assert!(with(&[site(1, None, B), site(3, None, B)]));
        assert!(!with(&[site(1, None, B), site(2, None, B)]));
        assert!(with(&[site(1, None, B), site(3, Some("x::z"), B)]));
        assert!(!with(&[site(1, None, B), site(3, Some("x::w"), B)]));
        // The line with the unknown id can have called a function of the worker.
        let own = Step {
            calls: vec!["x::y".into(), "w::c".into()],
            ..step(&[1, 3])
        };
        let of_library = [Thing::Call("x::y".into())];
        let with_own = |sites: &[Call]| lists(&own, &of_library, &[], sites);
        assert!(!with_own(&[site(1, None, B)]));
        assert!(with_own(&[site(1, None, B), site(3, Some("w::c"), B)]));
        // Two sites of one line are one place.
        assert!(!with(&[site(1, None, B), site(1, None, B)]));
        // `w::a` has each call.
        let both = [Some("x::y"), Some("x::z")].map(|id| site(2, id, A));
        assert!(with(&[&[site(1, None, B)], &both[..]].concat()));
    }

    /// The step can have stopped before the effect that its line states.
    #[test]
    fn a_step_with_an_error_needs_each_type_that_ran() {
        let delete = r#"{"kind": "delete", "folder": "/d/"}"#;
        let failed = |ran: &[u32]| Step {
            ok: false,
            ..step(ran)
        };
        let of_b = [found(1, delete, &[B])];
        assert!(lists(&step(&[1]), &[], &of_b, &[]));
        assert!(!lists(&failed(&[1]), &[], &of_b, &[]));
        assert!(lists(&failed(&[2]), &[], &of_b, &[]));
        let both = [found(1, delete, &[B]), found(5, delete, &[A])];
        assert!(lists(&failed(&[1]), &[], &both, &[]));
        // A type that the check cannot read is of its own functions only.
        let unread = [found(1, "", &[B]), found(5, "", &[A])];
        assert!(!lists(&failed(&[1]), &[], &unread, &[]));
    }

    #[test]
    fn a_step_that_is_not_clean_shows_nothing() {
        // With an error as the answer, the uses are the ones that the check saw, and the types on the
        // lines that ran.
        let types = [found(1, r#"{"kind": "delete", "folder": "/d/"}"#, &[B])];
        let with = |mock: &str| {
            let case = Case {
                mocks: vec![obj(mock)],
                ..Case::default()
            };
            uses_of(Some(&case), &step(&[1]), &[], &types, &BTreeSet::new(), &[])
        };
        let is_listed = |mock: &str| not_listed(&with(mock), A).is_none();
        assert!(is_listed(
            r#"{"type": "http", "response": {"status": 204}}"#
        ));
        assert!(!is_listed(
            r#"{"type": "http", "response": {"status": 503}}"#
        ));
        assert!(!is_listed(
            r#"{"type": "function", "response": {"error": {}}}"#
        ));
        let second = Step {
            second: vec![Second {
                function: A.into(),
                step: Step::default(),
                did_not_end: false,
            }],
            ..step(&[1])
        };
        assert!(
            uses_of(
                Some(&Case::default()),
                &second,
                &[],
                &[],
                &BTreeSet::new(),
                &[]
            )
            .is_none()
        );
        assert!(not_listed(&None, A).is_some());
    }

    /// The start and the steps of a run, for `w::a` with these spans.
    fn runs(own: &[(usize, usize)], start: &[u32], cases: &[(&str, &[u32], &[&str])]) -> Runs {
        Runs::new(vec![run_of(own, start, cases)]).expect("a run")
    }

    fn run_of(own: &[(usize, usize)], start: &[u32], cases: &[(&str, &[u32], &[&str])]) -> OneRun {
        let own = own
            .iter()
            .map(|(first, last)| ("w.ts".to_string(), *first, *last));
        let plan = Plan {
            handlers: Some([(A.to_string(), own.collect())].into()),
            no_code: [("w.ts".to_string(), [19].into())].into(),
            bodies: [(
                "w.ts".to_string(),
                [
                    (10, 12),
                    (20, 22),
                    (38, 50),
                    (42, 44),
                    (70, 76),
                    (72, 72),
                    (73, 75),
                    (80, 95),
                    (90, 94),
                ]
                .into(),
            )]
            .into(),
            ..Plan::default()
        };
        let uses = |by: &[&str]| {
            Some(vec![Use {
                what: "delete of the file /d/x".into(),
                listed_by: by.iter().map(|id| id.to_string()).collect(),
            }])
        };
        let mut steps = vec![Shown {
            lines: lines_of(&step(start)),
            uses: uses(&[]),
            ..Shown::default()
        }];
        steps.extend(cases.iter().map(|(id, ran, by)| Shown {
            functions: vec![id.to_string()],
            case: Some(format!("`x` of {id}")),
            lines: lines_of(&step(ran)),
            uses: uses(by),
            ..Shown::default()
        }));
        let mut one = OneRun {
            plan,
            ..OneRun::default()
        };
        one.run.steps = steps;
        one
    }

    fn open(runs: &Runs) -> String {
        text_of_open(&runs.not_its(A, false))
    }

    /// `w.ts:21-22`, and `w.ts:25:7` for a call.
    fn text_of_open(open: &Open) -> String {
        let mut lines = Lines::new();
        let mut calls = Vec::new();
        for (file, open) in open {
            for (line, of_line) in open {
                match of_line {
                    None => drop(lines.entry(file.clone()).or_default().insert(*line)),
                    Some(at) => calls.extend(at.iter().map(|at| format!("{file}:{line}:{at}"))),
                }
            }
        }
        if !lines.is_empty() {
            calls.insert(0, text_of(&lines));
        }
        calls.join(", ")
    }

    fn risk(line: u32, column: u32) -> Risk {
        Risk {
            line,
            column,
            what: ".drop".into(),
            is_call: true,
            own: vec![],
            is_operation: false,
        }
    }

    fn off(calls: &[(u32, u32)]) -> Calls {
        let mut lines: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
        for (line, column) in calls {
            lines.entry(*line).or_default().insert(*column);
        }
        [("w.ts".to_string(), lines)].into()
    }

    /// Line 20 is `urgent && save()`, and line 21 has two calls.
    #[test]
    fn a_call_that_only_another_function_ran_needs_a_step_that_the_function_lists() {
        type Of<'a> = (&'a str, &'a [&'a str], &'a [(u32, u32)]);
        let with = |cases: &[Of], start: &[(u32, u32)], strict: bool| {
            let steps = cases.iter().map(|(id, by, _)| (*id, &[20, 21][..], *by));
            let steps: Vec<_> = steps.collect();
            let mut one = run_of(&[(20, 22)], &[], &steps);
            one.run.steps[0].off = off(start);
            for (step, (_, _, calls)) in one.run.steps[1..].iter_mut().zip(cases) {
                step.off = off(calls);
            }
            let runs = Runs::new(vec![one]).expect("a run");
            let open = runs.not_its(A, strict);
            let why = runs.why_not_its(A, &open);
            (text_of_open(&open), why)
        };
        let save = (20, 11);
        let b: Of = (B, &[B], &[]);
        let (open, why) = with(&[(A, &[], &[save]), b], &[], false);
        assert_eq!(open, "w.ts:20:11");
        let text = "the call at w.ts:20:11 ran only in the case `x` of w::b, with a use that this \
                    function does not list (delete of the file /d/x): add a case of this function \
                    that runs it";
        assert_eq!(why, [text]);
        // The case of the function ran it, or the function lists what the step did.
        let open = |cases: &[Of], strict| with(cases, &[], strict).0;
        assert_eq!(open(&[(A, &[], &[]), b], false), "");
        assert_eq!(open(&[(A, &[], &[save]), (B, &[A, B], &[])], false), "");
        assert_eq!(
            open(&[(A, &[], &[save]), (B, &[A, B], &[])], true),
            "w.ts:20:11"
        );
        // Each case ran one of two calls. That is each call of the line.
        let halves: [Of; 2] = [(A, &[], &[(21, 5)]), (A, &[], &[(21, 14)])];
        assert_eq!(open(&halves, true), "");
        assert_eq!(open(&[halves[0], (B, &[A], &[(21, 14)]), b], false), "");
        assert_eq!(
            open(&[halves[0], (B, &[B], &[(21, 14)])], false),
            "w.ts:21:5"
        );
        // No step of the function ran the line: the line is open, with each call on it.
        assert_eq!(open(&[b], false), "w.ts:20-21");
    }

    /// The case of the function that calls a private one is its proof, for the calls too.
    #[test]
    fn a_call_of_a_private_function_needs_a_case_that_is_its_proof() {
        let with = |private: &[&str], is_shown: bool| {
            let mut one = run_of(&[(20, 22)], &[], &[(B, &[20], &[]), (B, &[20], &[])]);
            one.run.steps[1].off = off(&[(20, 11)]);
            for step in &mut one.run.steps[1..] {
                step.bare = private.iter().map(|id| id.to_string()).collect();
            }
            if is_shown {
                one.run.shown.insert(A.to_string(), lines_of(&step(&[20])));
            }
            let two = one.clone();
            one.run.steps.pop();
            let of = |one| open(&Runs::new(vec![one]).expect("a run"));
            (of(one), of(two))
        };
        assert_eq!(with(&[A], true), ("w.ts:20:11".into(), "".into()));
        assert_eq!(with(&[A], false), ("w.ts:20".into(), "w.ts:20".into()));
        assert_eq!(with(&[], true), ("w.ts:20".into(), "w.ts:20".into()));
        // The second run does not show the function: its lines there are of `w::b` only.
        let one = |line: u32, is_shown: bool| {
            let mut one = run_of(&[(20, 22)], &[], &[(B, &[line], &[])]);
            one.run.steps[1].bare = vec![A.to_string()];
            if is_shown {
                let lines = lines_of(&step(&[line]));
                one.run.shown.insert(A.to_string(), lines);
            }
            one
        };
        let two = |is_shown| {
            let runs = Runs::new(vec![one(20, true), one(21, is_shown)]);
            open(&runs.expect("two runs"))
        };
        assert_eq!(two(true), "");
        assert_eq!(two(false), "w.ts:21");
    }

    #[test]
    fn a_line_that_only_another_function_ran_needs_a_step_that_the_function_lists() {
        let own = [(10, 12), (20, 22)];
        let a: (&str, &[u32], &[&str]) = (A, &[10, 11, 12, 20], &[]);
        let of_b =
            |by: &'static [&'static str]| -> (&str, &[u32], &[&str]) { (B, &[20, 21, 22, 30], by) };
        let one = runs(&own, &[], &[a, of_b(&[B])]);
        assert_eq!(open(&one), "w.ts:21-22");
        let why = "w.ts:21-22 ran only in the case `x` of w::b, with a use that this function does \
                   not list (delete of the file /d/x): add a case of this function that runs it";
        assert_eq!(one.why_not_its(A, &one.not_its(A, false)), [why]);
        assert_eq!(open(&runs(&own, &[], &[a, of_b(&[A, B])])), "");
        // For a function that states no effect, no step of another function is enough.
        let listed = runs(&own, &[], &[a, of_b(&[A, B])]);
        assert_eq!(text_of_open(&listed.not_its(A, true)), "w.ts:21-22");
        // One of two steps is enough.
        assert_eq!(open(&runs(&own, &[], &[a, of_b(&[B]), of_b(&[A])])), "");
        // Two halves are not one step.
        let first: (&str, &[u32], &[&str]) = (B, &[21], &[A]);
        assert_eq!(open(&runs(&own, &[], &[a, of_b(&[B]), first])), "w.ts:22");
        // A line with no code is no line that did not run.
        let more: (&str, &[u32], &[&str]) = (B, &[19], &[B]);
        assert_eq!(open(&runs(&[(10, 19)], &[], &[a, more])), "");
        // The case of another run is a case of the function.
        let other = run_of(&own, &[], &[(A, &[20, 21, 22], &[])]);
        let two = vec![run_of(&own, &[], &[of_b(&[B])]), other];
        let two = Runs::new(two).expect("two runs");
        assert_eq!(open(&two), "");
    }

    /// The engine refuses the cases of a private function: the case of the one that calls it is its
    /// case, for the lines that only it has.
    #[test]
    fn a_line_of_a_private_function_counts_in_the_case_of_its_caller() {
        let of_b: (&str, &[u32], &[&str]) = (B, &[10, 11, 12, 20, 21, 22], &[B]);
        let mut one = run_of(&[(10, 12), (20, 22)], &[], &[of_b]);
        assert_eq!(
            open(&Runs::new(vec![one.clone()]).expect("a run")),
            "w.ts:10-12,20-22"
        );
        let its = Its {
            lines: Lines::from([("w.ts".to_string(), [10, 11, 12].into())]),
            not_listed: vec![],
        };
        one.run.steps[1].private = [(A.to_string(), its)].into();
        let runs = Runs::new(vec![one.clone()]).expect("a run");
        assert_eq!(open(&runs), "w.ts:20-22");
        // The caller deletes a file, and `w::a` does not list a delete: the call on line 11 can do it.
        let uses = one.run.steps[1].uses.clone().expect("a clean step");
        let its = one.run.steps[1].private.get_mut(A).expect("w::a");
        its.not_listed = uses;
        let private = Json::Object(obj(r#"{"private": true}"#));
        one.run.catalog.insert(A.into(), private);
        one.plan.risks = [("w.ts".to_string(), vec![risk(11, 5)])].into();
        let runs = Runs::new(vec![one.clone()]).expect("a run");
        assert_eq!(open(&runs), "w.ts:20-22, w.ts:11:5");
        let why = "w.ts:20-22, the call at w.ts:11:5 ran only in the case `x` of w::b, with a use that \
                   this function does not list (delete of the file /d/x): add a case of a function \
                   that calls it, with no such use, that runs it";
        assert_eq!(runs.why_not_its(A, &runs.not_its(A, false)), [why]);
        // Another step of the caller has no such use, and it did not run the call.
        let mut clean = one.run.steps[1].clone();
        let its = clean.private.get_mut(A).expect("w::a");
        its.not_listed.clear();
        clean.off = off(&[(11, 5)]);
        one.run.steps.push(clean);
        let runs = Runs::new(vec![one.clone()]).expect("a run");
        assert_eq!(open(&runs), "w.ts:20-22, w.ts:11:5");
        one.run.steps[2].off.clear();
        assert_eq!(open(&Runs::new(vec![one]).expect("a run")), "w.ts:20-22");
    }

    /// What the step of the caller shows, against what the private function and its calls list.
    #[test]
    fn a_use_in_the_step_of_the_caller_needs_a_type_of_the_private_function() {
        let delete = r#"{"kind": "delete", "folder": "/d/"}"#;
        let ran = || BTreeMap::from([(A.to_string(), Lines::new())]);
        let with = |step: &Step, seen: &[Thing], types: Vec<Found>, sites: Vec<Call>| {
            let mut plan = Plan {
                types,
                sites,
                ..Plan::default()
            };
            plan.project = project_of(
                &[Scanned {
                    name: "w",
                    types: &plan.types,
                    sites: &plan.sites,
                    functions: &[A, B, "w::c"].map(|id| (id.to_string(), vec![])).into(),
                    unread: &[],
                }],
                &IndexMap::new(),
            );
            let mut its = of_private(ran(), step, seen, &plan);
            let its = its.remove(A).expect("w::a").not_listed;
            Vec::from_iter(its.into_iter().map(|one| one.what))
        };
        let seen = [file("delete", "/d/x")];
        let of_b = || found(1, delete, &[B]);
        assert_eq!(
            with(&step(&[1]), &seen, vec![of_b()], vec![]),
            ["delete of the file /d/x"]
        );
        let own = found(2, delete, &[A]);
        let none: [&str; 0] = [];
        assert_eq!(with(&step(&[1]), &seen, vec![of_b(), own], vec![]), none);
        // It is in the chain of `w::a`.
        let of_c = found(3, delete, &["w::c"]);
        let call = Call {
            file: "w.ts".into(),
            line: 4,
            target: Some("w::c".into()),
            how: String::new(),
            text: String::new(),
            functions: vec![A.into()],
        };
        assert_eq!(
            with(&step(&[1]), &seen, vec![of_b(), of_c], vec![call]),
            none
        );
        // A step that ended with an error, or with a mock that answers with one, is as another one.
        let failed = Step {
            ok: false,
            ..step(&[1])
        };
        assert_eq!(with(&failed, &[], vec![of_b()], vec![]), none);
        // The connection does not show the operation, as in a case of the function itself.
        let connection = [Thing::External {
            protocol: "tcp".into(),
            host: "api".into(),
            port: 80,
        }];
        let at = |kind: &str| format!(r#"{{"kind": "{kind}", "host": "api", "port": 80}}"#);
        let types = vec![found(1, &at("post"), &[B]), found(2, &at("get"), &[A])];
        assert_eq!(with(&step(&[1, 2]), &connection, types, vec![]), none);
        let of_b = vec![found(1, &at("post"), &[B])];
        assert_eq!(with(&step(&[1]), &connection, of_b, vec![]).len(), 1);
        let mut unread = step(&[1]);
        unread.databases = vec![DbSeen {
            host: "db".into(),
            port: 5432,
            complete: false,
            ..DbSeen::default()
        }];
        assert_eq!(with(&unread, &[], vec![], vec![]).len(), 1);
    }

    /// `w::p` is private, of 10-12. `w::b` deletes a file and calls it, and `w::a` calls it too.
    #[test]
    fn a_caller_that_did_not_run_a_line_with_a_use_of_another_function_gets_a_warning() {
        const P: &str = "w::p";
        type Of<'a> = (&'a str, &'a [u32], &'a [&'a str], &'a [(u32, u32)]);
        let with_risks = |cases: &[Of], risks: &[Risk], is_sure: &dyn Fn(&str) -> bool| {
            let steps = cases.iter().map(|(id, ran, by, _)| (*id, *ran, *by));
            let mut one = run_of(&[(30, 31)], &[], &Vec::from_iter(steps));
            let handlers = one.plan.handlers.as_mut().expect("handlers");
            handlers.insert(P.into(), vec![("w.ts".into(), 10, 19)]);
            handlers.insert(B.into(), vec![("w.ts".into(), 40, 41)]);
            let call = |id: &str| Call {
                file: "w.ts".into(),
                line: 1,
                target: Some(P.into()),
                how: String::new(),
                text: String::new(),
                functions: vec![id.into()],
            };
            one.plan.sites = vec![call(A), call(B)];
            one.plan.types = vec![found(2, r#"{"kind": "write", "folder": "/p/"}"#, &[P])];
            one.plan.project = project_of(
                &[Scanned {
                    name: "w",
                    types: &one.plan.types,
                    sites: &one.plan.sites,
                    functions: &[A, B, P].map(|id| (id.to_string(), vec![])).into(),
                    unread: &[],
                }],
                &IndexMap::new(),
            );
            for (step, (_, ran, _, calls)) in one.run.steps[1..].iter_mut().zip(cases) {
                step.off = off(calls);
                let its = ran.iter().copied().filter(|line| (10..=19).contains(line));
                let not_listed = step.uses.iter().flatten();
                let not_listed = not_listed.filter(|one| !one.listed_by.contains(P));
                let its = Its {
                    lines: [("w.ts".to_string(), its.collect())].into(),
                    not_listed: not_listed.cloned().collect(),
                };
                step.private = [(P.to_string(), its)].into();
            }
            one.plan.risks = [("w.ts".to_string(), risks.to_vec())].into();
            let runs = Runs::new(vec![one]).expect("a run");
            runs.only_with_others(is_sure)
        };
        let with = |cases: &[Of], is_sure: &dyn Fn(&str) -> bool| {
            with_risks(cases, &[risk(12, 7)], is_sure)
        };
        let all = |id: &str| id != P;
        let of_b: Of = (B, &[10, 11, 12, 19], &[B], &[]);
        let some: Of = (A, &[10, 11], &[A, B, P], &[]);
        let why = "w::p: the call at w.ts:12:7 ran in the case `x` of w::b, with a use that w::p does \
                   not list (delete of the file /d/x). The check does not know which function did it. \
                   When it was w::p, add the type: without it, interface.json does not show the use \
                   on w::a, and no case of w::a ran this.";
        assert_eq!(with(&[of_b, some], &all), [why]);
        let none: [&str; 0] = [];
        // Nothing on line 12 can have an effect.
        assert_eq!(with_risks(&[of_b, some], &[risk(11, 7)], &all), none);
        // A function that is not `confirmed` has its own reasons.
        assert_eq!(with(&[of_b, some], &|id| id == B), none);
        // It ran the line, or it lists the use, or a step with no such use ran the line.
        let whole: Of = (A, &[10, 11, 12], &[B], &[]);
        assert_eq!(with(&[of_b, whole], &all), none);
        let listed: Of = (B, &[10, 11, 12], &[A, B], &[]);
        assert_eq!(with(&[listed, some], &all), none);
        let clean: Of = (B, &[12], &[B, P], &[]);
        assert_eq!(with(&[of_b, some, clean], &all), none);
        // Its case ran the line, and not the call on it.
        let not_called: Of = (A, &[10, 11, 12], &[A, B, P], &[(12, 7)]);
        assert_eq!(with(&[of_b, not_called], &all), [why]);
    }

    /// The start is a step too. And it can run code that is not of the function: the registration, and a
    /// helper that only the registration calls.
    #[test]
    fn a_line_that_only_the_start_ran_counts_when_no_case_ran_the_code_around_it() {
        // The registration of `w::a` in Rust: its chain has the whole call, with the closure in 42-44,
        // in the function of 38-50.
        let own = [(40, 45), (20, 22)];
        let a: (&str, &[u32], &[&str]) = (A, &[42, 43, 44], &[]);
        assert_eq!(open(&runs(&own, &[40, 41, 45], &[a])), "");
        // A case registers a function too, and does not come to line 45.
        let registers: (&str, &[u32], &[&str]) = (B, &[39], &[B]);
        assert_eq!(
            open(&runs(&own, &[40, 41, 45], &[a, registers])),
            "w.ts:40-41,45"
        );
        // The top of the file.
        assert_eq!(open(&runs(&[(60, 61)], &[60, 61], &[a])), "");
        // The start ran the helper, and no case did: a call of the function can run it.
        assert_eq!(open(&runs(&own, &[20, 21, 22], &[a])), "w.ts:20-22");
        // Only the registration runs it.
        let mut one = run_of(&own, &[20, 21, 22], &[a]);
        let of_a = |spans: &[(usize, usize)]| {
            let spans = spans.iter().map(|of| ("w.ts".to_string(), of.0, of.1));
            [(A.to_string(), spans.collect())].into()
        };
        one.plan.called = of_a(&[(42, 44)]);
        assert_eq!(open(&Runs::new(vec![one.clone()]).expect("a run")), "");
        one.plan.called = of_a(&own);
        // The function lists each use of the start.
        one.run.steps[0].uses = Some(vec![]);
        assert_eq!(open(&Runs::new(vec![one]).expect("a run")), "");
        // A case ran it, and not to its end: also the case of another function.
        let some: (&str, &[u32], &[&str]) = (A, &[20, 43], &[]);
        let one = runs(&own, &[20, 21, 22], &[some]);
        assert_eq!(open(&one), "w.ts:21-22");
        let why = "w.ts:21-22 ran only at the start, with a use that this function does not list \
                   (delete of the file /d/x): add a case of this function that runs it";
        assert_eq!(one.why_not_its(A, &one.not_its(A, false)), [why]);
        let of_b: (&str, &[u32], &[&str]) = (B, &[20], &[B]);
        assert_eq!(open(&runs(&own, &[21, 22], &[a, of_b])), "w.ts:20-22");
        // A line of the closure that only the start ran.
        assert_eq!(open(&runs(&own, &[43], &[(A, &[42, 44], &[])])), "w.ts:43");
    }

    /// A helper of 70-76 with a closure on line 72, and one in 73-75: the start ran each of them. A case
    /// of the function that came to the first line only did not see them.
    #[test]
    fn a_line_of_a_closure_is_not_of_the_start_when_a_case_ran_the_function_around_it() {
        let own = [(10, 12), (70, 76)];
        let start = [70, 71, 72, 73, 74, 75, 76];
        let with = |ran: &[u32]| {
            let mut one = run_of(&own, &start, &[(A, ran, &[])]);
            // The registration calls the helper.
            one.plan.called = [(A.to_string(), vec![("w.ts".to_string(), 10, 12)])].into();
            open(&Runs::new(vec![one]).expect("a run"))
        };
        assert_eq!(with(&[10]), "");
        assert_eq!(with(&[10, 70]), "w.ts:71-76");
        assert_eq!(with(&[10, 70, 71, 72, 76]), "w.ts:73-75");
        // The case ran the closure that the start made, and not the function around it.
        assert_eq!(with(&[10, 73, 74]), "w.ts:75");
        assert_eq!(with(&[10, 72]), "");
    }

    /// `main` of 80-95 registers `w::a` on line 82, and has a loop in 90-94, which goes on in the cases.
    #[test]
    fn a_loop_of_the_start_does_not_take_the_registration_away() {
        let own = [(10, 12), (82, 82), (90, 94)];
        let with = |start: &[u32], ran: &[u32]| open(&runs(&own, start, &[(A, ran, &[])]));
        assert_eq!(with(&[80, 81, 82], &[10, 90, 91]), "");
        // The start ran line 92 of the loop, and no case did.
        assert_eq!(with(&[82, 90, 91, 92], &[10, 91]), "w.ts:90,92");
        // A case ran the function again.
        assert_eq!(with(&[82], &[10, 80, 81]), "w.ts:82");
        assert_eq!(with(&[82], &[10, 81]), "w.ts:82");
    }

    /// The open lines of `w::a`, which has the lines `own` of this `w.py`: its case ran the lines of `case`.
    fn open_of_python(code: &str, own: (usize, usize), start: &[u32], case: &[u32]) -> String {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::write(folder.path().join("w.py"), code).expect("write");
        let mut one = run_of(&[], &[], &[]);
        let own = vec![("w.py".to_string(), own.0, own.1)];
        one.plan.handlers = Some([(A.to_string(), own)].into());
        one.plan.bodies = iii_fx_scan::scan(folder.path(), None)
            .expect("a scan")
            .bodies;
        let shown = |case: Option<&str>, ran: &[u32]| Shown {
            functions: case.iter().map(|_| A.to_string()).collect(),
            case: case.map(String::from),
            lines: Lines::from([("w.py".to_string(), ran.iter().copied().collect())]),
            ..Shown::default()
        };
        one.run.steps = vec![shown(None, start), shown(Some("`x` of w::a"), case)];
        open(&Runs::new(vec![one]).expect("a run"))
    }

    /// Only the line of the `lambda` says that the case ran the function. The line of `def` runs at the
    /// start.
    #[test]
    fn a_line_with_a_lambda_is_one_of_the_function_around_it() {
        let code = r#"def a(rows):
    rows = [row for row in map(lambda row: row, rows) if row] or give_up()
    save(rows)
"#;
        assert_eq!(open_of_python(code, (1, 3), &[1, 2, 3], &[2]), "w.py:3");
    }

    /// The docstring has no line that ran, so the lines of the loop are all that the case ran.
    #[test]
    fn a_case_that_leaves_a_python_function_in_its_first_loop_ran_the_function() {
        let code = r#"def first(rows):
    """The first good row."""
    for row in rows:
        if row: return row
    save()
"#;
        assert_eq!(
            open_of_python(code, (1, 5), &[1, 3, 4, 5], &[3, 4]),
            "w.py:5"
        );
        let main = r#"def main():
    """Starts the worker."""
    worker.register_function("w::a", a)
    while True:
        tick()
"#;
        assert_eq!(open_of_python(main, (3, 3), &[1, 3, 4, 5], &[4, 5]), "");
    }

    #[test]
    fn a_statement_that_is_not_known_is_listed_by_nobody() {
        let mut one = step(&[1]);
        one.databases = vec![DbSeen {
            host: "db".into(),
            port: 5432,
            complete: false,
            ..Default::default()
        }];
        assert!(!lists(&one, &[], &[], &[]));
        one.databases[0].complete = true;
        assert!(lists(&one, &[], &[], &[]));
    }
}
