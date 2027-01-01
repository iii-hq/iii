// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the runs of a `cases.json` saw, as one: the grades are of all of them.
//!
//! ```text
//! a line          ran when it ran in a run. A line that did not run in a run, and that no other
//!                 run shows, did not run: also when the other runs do not have its file
//! a file          is exact when it is exact in each run that has it
//! an effect type  has a known place when it has one in each run where a line of it ran, and in
//!                 one run at least. In doubt, the line ran
//! a table         on a test database in each run where a line of it ran, and a case showed it
//! a case          that passes in a run is enough: one that fails in another run lowers nothing
//! an ERROR, a refusal of the engine, a thing with no type    count in each run
//! a case that breaks something    its run goes two times: without that, and as it is written. Only
//!                 the first one is a run here. See [`Runs::written`]
//! ```
//!
//! The types of a run have the places that its own configuration gives, so what a run saw is
//! judged in the run ([`super::run::run_cases`]). Here only the results come together. With one
//! run, each value is the one of the run.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use iii_fx_coverage::{FileTotal, NotCalled};
use iii_fx_scan::{Call, Risk, START};
use indexmap::{IndexMap, IndexSet};

use super::acts::Acts;
use super::databases::Databases;
use super::faults::record::{
    Broken, FaultStep, can_be_of_called, does_not_count, is_beside_a_use, not_of_it,
};
use super::helpers::Helpers;
use super::hide::Hidden;
use super::json::{Json, Obj};
use super::judge::{
    self, Found, Thing, calls_of, covers, does, is_name, is_on_the_way, kind_of, not_seen,
};
use super::list::{self, Fault, not_reached, numbers_of, own_types};
use super::places::resolved;
use super::refusals::{Act, Did};
use super::run::{
    Case, Coverage, Function, Lines, MockSums, OneRun, Plan, PrivateRun, RunError, RunResult,
    Start, Told, does_call, source_of, spans, take_background,
};
use super::shared::{self, Answered, Doubt, Open, Shown};

/// The runs of a check, and what they are as one.
#[derive(Clone, Debug, Default)]
pub struct Runs {
    pub each: Vec<OneRun>,
    /// The runs with the cases that break something, as they are written. They only add: an ERROR, a
    /// refusal of the engine, a call, and lines that ran behind what a case breaks (see
    /// [`Runs::added`]).
    pub written: Option<Box<Runs>>,
    /// The plan of the first run. Of each type, the place of the run that says the least.
    pub plan: Plan,
    /// The sums. What is judged against the place of a type is in [`Runs::sight`].
    pub run: RunResult,
    /// The calls of the background that no one run shows: the worker made one at the start of a run,
    /// and in a case of another one (see [`OneRun::background`]).
    pub background: BTreeSet<String>,
    /// The observers of a call that failed (see [`super::refusals::Refusals::events`]).
    pub events: BTreeMap<String, String>,
    /// Each function that a worker of a run registered, with the worker.
    pub owners: IndexMap<String, String>,
    /// A function that is not the same in two runs.
    pub errors: Vec<Fault>,
    pub warnings: Vec<String>,
    /// The values that the cases of each run took.
    pub hidden: Hidden,
    /// For each type, the run whose place `plan` has.
    of: Vec<usize>,
    /// What the test databases of each run saw.
    tested: Vec<Databases>,
    /// The runs that do not count for a function (see [`Runs::is_away`]). Only functions with one.
    away: BTreeMap<String, BTreeSet<usize>>,
    /// The sums without these runs.
    without: BTreeMap<BTreeSet<usize>, RunResult>,
    /// The lines that ran in a case of any run, for the lines that functions share.
    pub(super) in_cases: Lines,
    acts: Acts,
    pub(super) helpers: Helpers,
}

/// See [`Runs::known`].
#[derive(Clone, Debug, Default)]
pub struct Known<'a> {
    pub not_clear: Vec<String>,
    pub coverage: Option<Cow<'a, Coverage>>,
    pub added: Added,
    /// The lines that ran only in the steps of others, and that do not count for the function (see
    /// [`super::shared`]).
    pub not_its: Open,
}

const OTHER_SCAN: &str = "the runs of the check have other effect types";

/// The methods of the SDK that call a function. A type of another library can have them too.
const SDK_CALLS: [&str; 6] = [
    "call",
    "call_async",
    "trigger",
    "trigger_async",
    "Call",
    "Trigger",
];

/// What the runs saw of an effect type of a function.
#[derive(Clone, Debug, Default)]
pub struct Sight<'a> {
    pub items: Vec<Item<'a>>,
    /// It is a table on a test database.
    pub on_database: bool,
    /// Why the check did not see what the type says, for the author.
    pub blind: Vec<String>,
}

/// An effect type with the place that some runs give it, and what the check saw of it there.
#[derive(Clone, Debug)]
pub struct Item<'a> {
    pub found: &'a Found,
    /// `seen`, `ran` or `in code` (see [`super::list::build_list`]).
    pub evidence: &'static str,
    /// The folders that the worker made on the way to this place (see [`is_on_the_way`]).
    pub made: Vec<Thing>,
    /// The first run with this place.
    pub run: &'a str,
}

/// The lines of a function that ran only in a run with what its cases break.
#[derive(Clone, Debug, Default)]
pub struct Added {
    /// The ones that count: `(case, file)`, and the lines.
    pub lines: BTreeMap<(String, String), BTreeSet<u32>>,
    /// Its types with such a line.
    pub types: BTreeSet<usize>,
    /// Why the other ones do not count, for the author.
    pub why_not: Vec<String>,
}

/// `text`, with the run that it is of. The first run has no name: most workers have one run.
pub fn in_run(text: String, run: &str) -> String {
    match run {
        "" => text,
        run => format!("{text} (run `{run}`)"),
    }
}

/// Adds the text of a run, but not one that a run before it has.
pub fn add_text(into: &mut Vec<String>, text: String, run: &str) {
    let named = in_run(text.clone(), run);
    if run.is_empty() || !(into.contains(&text) || into.contains(&named)) {
        into.push(named);
    }
}

/// Without the ones that it has two times. A run and the same one as it is written say the same.
pub fn unique<T: PartialEq>(of: &mut Vec<T>) {
    let mut out: Vec<T> = Vec::with_capacity(of.len());
    for one in of.drain(..) {
        if !out.contains(&one) {
            out.push(one);
        }
    }
    *of = out;
}

/// Adds the ERROR of a run, but not one that a run before it has.
pub fn add_fault(into: &mut Vec<Fault>, fault: Fault, run: &str) {
    let named = Fault {
        text: in_run(fault.text.clone(), run),
        ..fault.clone()
    };
    if run.is_empty() || !(into.contains(&fault) || into.contains(&named)) {
        into.push(named);
    }
}

impl Runs {
    /// The error: the runs are not of one scan, or a run with a case that breaks something has no
    /// run without it.
    pub fn new(all: Vec<OneRun>) -> Result<Runs, RunError> {
        let breaks = |one: &OneRun| one.plan.cases.iter().any(Case::breaks);
        if all.iter().any(|one| breaks(one) && !one.plan.written) {
            return Err(RunError::Driver(
                "a run has a case that breaks something, and does not say it".into(),
            ));
        }
        let (mut errors, mut warnings) = other_functions(&all);
        let other_owners = other_owners(&all);
        let mut hidden = Hidden::default();
        for one in &all {
            hidden.extend(&one.hidden);
        }
        let sources = all.iter().map(|one| source_of(&one.plan, &one.run.catalog));
        hidden.know(|| sources.collect());
        for one in &all {
            hidden.cut(&(&one.refusals, &one.run.engine));
        }
        let (written, each): (Vec<_>, Vec<_>) = all.into_iter().partition(|one| one.plan.written);
        let mut out = Runs::of(each)?;
        if !written.is_empty() {
            let mut written = Runs::of(written)?;
            if !written.is_of_scan(&out.plan) {
                return Err(RunError::Driver(OTHER_SCAN.into()));
            }
            written.hidden = hidden.clone();
            let known = &out.run.mine;
            errors.extend((&written.run.mine - known).into_iter().map(|id| Fault {
                text: format!(
                    "{id}: the worker registers it only in a case that breaks something, so \
                     interface.json does not have it"
                ),
                functions: Some(vec![id]),
            }));
            for step in written.each.iter().flat_map(|one| &one.run.faults.steps) {
                shared::add(&mut out.in_cases, &step.lines);
            }
            out.written = Some(Box::new(written));
        }
        // No owner counts, and no file: each one says only what one of the two workers does.
        for (id, text) in other_owners {
            out.owners.shift_remove(&id);
            for file in out.plan.files.values_mut() {
                list::remove(file, &id);
            }
            if out.run.mine.contains(&id) {
                let functions = Some(vec![id]);
                errors.push(Fault { text, functions });
            } else {
                warnings.push(text);
            }
        }
        out.hidden = hidden;
        out.errors = errors;
        out.warnings = warnings;
        Ok(out)
    }

    fn is_of_scan(&self, plan: &Plan) -> bool {
        let (types, others) = (&self.plan.types, &plan.types);
        let same = |(a, b): (&Found, &Found)| (&a.file, a.lines) == (&b.file, b.lines);
        types.len() == others.len() && types.iter().zip(others).all(same)
    }

    /// The sums, without what is of all the runs together.
    fn of(mut each: Vec<OneRun>) -> Result<Runs, RunError> {
        let acts = each.first().map(|one| &one.plan);
        let acts = acts.map(|plan| Acts::of(&plan.risks, &plan.implicit, &plan.flows));
        let acts = acts.unwrap_or_default();
        // Only these calls are calls that did not run.
        for run in each.iter_mut().map(|one| &mut one.run) {
            for step in &mut run.steps {
                step.bare.retain(|id| run.shown.contains_key(id));
                shared::only_acts(&mut step.off, &acts);
            }
            for step in &mut run.faults.steps {
                shared::only_acts(&mut step.off, &acts);
            }
            let files = run.coverage.iter_mut().flat_map(|of| &mut of.files);
            for (file, total) in files {
                let calls = &mut total.not_called;
                calls.retain(|call| acts.holds(file, call.line, call.column));
            }
        }
        let helpers = Helpers::new(&each);
        for run in each.iter_mut().map(|one| &mut one.run) {
            let steps = run.steps.iter_mut().map(|step| &mut step.uses);
            let of_faults = run.faults.steps.iter_mut();
            let of_faults = of_faults.flat_map(|step| [&mut step.uses, &mut step.uses_of_called]);
            steps.chain(of_faults).for_each(|uses| helpers.add_to(uses));
        }
        let Some(first) = each.first() else {
            return Err(RunError::Driver("the check has no run".into()));
        };
        let of_one_scan = |one: &OneRun| {
            let (types, others) = (&one.plan.types, &first.plan.types);
            let same = |(a, b): (&Found, &Found)| (&a.file, a.lines) == (&b.file, b.lines);
            types.len() == others.len() && types.iter().zip(others).all(same)
        };
        if !each.iter().all(of_one_scan) {
            return Err(RunError::Driver(OTHER_SCAN.into()));
        }
        let of: Vec<usize> = (0..first.plan.types.len())
            .map(|t| type_of(&each, t))
            .collect();
        let mut plan = first.plan.clone();
        for (t, &at) in of.iter().enumerate() {
            plan.types[t] = each[at].plan.types[t].clone();
        }
        for one in &each[1..] {
            for (into, from) in [
                (&mut plan.warnings, &one.plan.warnings),
                (&mut plan.faults, &one.plan.faults),
            ] {
                for text in from {
                    if !into.contains(text) {
                        into.push(text.clone());
                    }
                }
            }
        }
        helpers.give_lines(&mut plan);
        let mut events = BTreeMap::new();
        let mut owners = IndexMap::new();
        for one in &each {
            for (id, why) in &one.refusals.events {
                let why = || in_run(why.clone(), &one.plan.run);
                events.entry(id.clone()).or_insert_with(why);
            }
            for (id, worker) in &one.owners {
                owners.entry(id.clone()).or_insert_with(|| worker.clone());
            }
        }
        let mut run = match each.as_slice() {
            [one] => one.run.clone(),
            each => sum(&each.iter().collect::<Vec<_>>()),
        };
        if let Some(coverage) = &mut run.coverage {
            coverage.files = files(each.iter());
        }
        let mut runs = Runs {
            background: take_background(&mut run.absent),
            run,
            tested: each.iter().map(tested).collect(),
            plan,
            events,
            owners,
            of,
            in_cases: shared::in_cases(&each),
            acts,
            helpers,
            each,
            ..Runs::default()
        };
        let ids = runs.plan.entries.keys();
        let of = ids.map(|id| (id.clone(), runs.away_of(id)));
        runs.away = of.filter(|(_, away)| !away.is_empty()).collect();
        let all = runs.each.len();
        runs.without = (runs.away.values())
            .filter(|away| away.len() < all)
            .map(|away| (away.clone(), runs.sum_without(away)))
            .collect();
        Ok(runs)
    }

    /// Each run, also the ones with what their cases break.
    pub fn all(&self) -> impl Iterator<Item = &OneRun> {
        let written = self.written.iter().flat_map(|written| &written.each);
        self.each.iter().chain(written)
    }

    /// The runs are the ones of [`Runs::written`].
    pub fn is_written(&self) -> bool {
        self.plan.written
    }

    /// What the cases of the function, or the start for [`START`], did.
    pub fn things_of(&self, function_id: &str) -> Vec<&Thing> {
        let seen = match function_id {
            START => Some(&self.run.start.seen),
            id => self.run.functions.get(id).map(|function| &function.seen),
        };
        let things = seen.into_iter().flat_map(|seen| seen.keys());
        things.filter(|thing| !is_name(thing)).collect()
    }

    /// The runs of a check with one run.
    #[cfg(test)]
    pub fn of_one(plan: Plan, run: RunResult) -> Runs {
        let one = OneRun {
            plan,
            run,
            ..OneRun::default()
        };
        Runs::new(vec![one]).unwrap_or_default()
    }

    /// The warning `text` for the type `t`, whose place the check does not know, with its run. That
    /// can be a run where the author expects no such effect: the text says when the line ran there
    /// only in doubt.
    pub fn no_place(&self, t: usize, text: String) -> String {
        let one = &self.each[self.of[t]];
        if self.each.len() == 1 {
            return text;
        }
        let doubt = if shows_run(one, &one.plan.types[t]) {
            ""
        } else {
            ", and the coverage does not say if the line ran"
        };
        in_run(format!("{text}{doubt}"), name_of(one))
    }

    /// The name of the first run where a case of the function, or the start for
    /// [`START`], used a thing that no type says.
    pub fn untyped_in(&self, function_id: &str, thing: &Thing) -> &str {
        let untyped = |one: &&OneRun| {
            let function = one.run.functions.get(function_id).map(|f| &f.seen);
            let start = (function_id == START).then_some(&one.run.start.seen);
            let by = start.or(function).and_then(|seen| seen.get(thing));
            by.is_some_and(Vec::is_empty)
        };
        let one = self.each.iter().find(untyped);
        one.map_or("", |one| &one.plan.run)
    }

    /// The name of the run whose place the type `t` has.
    pub fn run_of(&self, t: usize) -> &str {
        &self.each[self.of[t]].plan.run
    }

    /// What the test databases saw in a run, at the start or in the cases of the function.
    fn databases_of<'a>(one: &'a OneRun, function_id: &str) -> Option<&'a Databases> {
        match function_id {
            START => Some(&one.run.start.databases),
            id => one.run.functions.get(id).map(|f| &f.databases),
        }
    }

    /// The runs that say the place of the type `t`: the ones where a line of it ran, the ones with
    /// the same place together. When it ran in no run, the ones with the place of `plan`. Not for a
    /// type that one run cannot read: it is an ERROR, and `plan` has no effect for it.
    fn places(&self, t: usize) -> Vec<Vec<usize>> {
        let of = |at: usize| &self.each[at].plan.types[t];
        let mut out: Vec<Vec<usize>> = Vec::new();
        for at in 0..self.each.len() {
            match out
                .iter_mut()
                .find(|runs| of(runs[0]).effect == of(at).effect)
            {
                Some(runs) => runs.push(at),
                None => out.push(vec![at]),
            }
        }
        let has_ran = |runs: &Vec<usize>| runs.iter().any(|&at| ran(&self.each[at], of(at)));
        if out.iter().any(has_ran) {
            out.retain(has_ran);
        } else {
            out.retain(|runs| runs.contains(&self.of[t]));
        }
        out
    }

    /// What the runs saw of the type `t` of a function, or of [`START`]. `private`: the engine
    /// refuses the cases of the function.
    pub fn sight(&self, function_id: &str, t: usize, private: bool, added: &Added) -> Sight<'_> {
        let nothing = Databases::default();
        let views: Vec<_> = self
            .each
            .iter()
            .zip(&self.tested)
            .map(|(one, tested)| {
                let databases = Self::databases_of(one, function_id).unwrap_or(&nothing);
                // A test database sees the table: there, the connection does not show the effect.
                let shown = databases.shows(tested, &one.plan.types, t);
                (one, databases, shown)
            })
            .collect();
        // What it explains, and whether that is only a folder on the way.
        let explained = |at: usize| {
            let one = &self.each[at];
            let seen = match function_id {
                START => Some(&one.run.start.seen),
                id => one.run.functions.get(id).map(|f| &f.seen),
            };
            let its = seen
                .into_iter()
                .flatten()
                .filter(move |(thing, by)| by.contains(&t) && !is_name(thing));
            let effect = one.plan.types[t].effect.as_ref();
            its.map(move |(thing, _)| (thing, is_on_the_way(effect, thing)))
        };
        let shown_in_one = views.iter().any(|(.., shown)| *shown == Some(true));
        // The runs that say something of it: where a line of it ran, else the first one.
        let ran = |one: &OneRun| ran(one, &one.plan.types[t]);
        let ran_in_none = !self.each.iter().any(ran);
        let mut blind = Vec::new();
        for (at, (one, databases, shown)) in views.iter().enumerate() {
            let says = ran(one) || (ran_in_none && at == 0);
            if !says {
                continue;
            }
            let why = match shown {
                Some(true) => None,
                Some(false) if shown_in_one => None,
                Some(false) => databases.not_shown(&one.plan.types, t, private),
                None => one.plan.types[t].effect.as_ref().and_then(not_seen),
            };
            if let Some(why) = why {
                add_text(&mut blind, why, &one.plan.run);
            }
        }
        let is_seen = |at: usize| {
            let (.., shown) = &views[at];
            shown.unwrap_or_else(|| explained(at).any(|(_, is_on_the_way)| !is_on_the_way))
        };
        let did_run = |at: usize| {
            let run = &self.each[at].run;
            let ran = match function_id {
                START => Some(&run.start.ran),
                id => run.functions.get(id).map(|f| &f.ran),
            };
            ran.is_some_and(|ran| ran.contains(&t))
        };
        let items = self.places(t).into_iter().map(|runs| {
            let one = &self.each[runs[0]].plan;
            let found = &one.types[t];
            let has_place = found.effect.as_ref().is_some_and(resolved);
            let evidence = if runs.iter().any(|&at| is_seen(at)) {
                "seen"
            } else if has_place && (runs.iter().any(|&at| did_run(at)) || added.types.contains(&t))
            {
                "ran"
            } else {
                "in code"
            };
            let folders = runs.iter().flat_map(|&at| explained(at));
            let folders = folders.filter(|(_, is_on_the_way)| *is_on_the_way);
            let mut made: Vec<Thing> = folders.map(|(thing, _)| thing.clone()).collect();
            made.sort_by_cached_key(Thing::repr);
            made.dedup();
            Item {
                found,
                evidence,
                made,
                run: &one.run,
            }
        });
        Sight {
            items: items.collect(),
            on_database: views.iter().any(|(.., shown)| shown.is_some()),
            blind,
        }
    }

    /// Each database with a statement that nothing explains, in the cases of the function or at
    /// the start. Also in [`Runs::written`]: the statement can be behind what a case breaks.
    pub fn not_told(&self, function_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        for of in [function_id, START] {
            for one in self.all() {
                let databases = Self::databases_of(one, of);
                for text in databases.into_iter().flat_map(Databases::not_told) {
                    add_text(&mut out, text, &one.plan.run);
                }
            }
        }
        out
    }

    /// What the check cannot say of each service of the run `at`: it is of each function that ran in
    /// the run, because the use can be late work. Not of one that says in this run that it uses the
    /// service: with a type for the address, or with an ERROR (see [`Databases::not_clear`]).
    fn late(&self, at: usize, function_id: &str) -> Vec<String> {
        let one = &self.each[at];
        let own = own_types(&self.plan.types, function_id);
        let function = one.run.functions.get(function_id);
        let has = |host: &str, port: u16| {
            let at = Thing::External {
                protocol: "tcp".into(),
                host: host.into(),
                port,
            };
            let mut effects = own.iter().map(|&t| one.plan.types[t].effect.as_ref());
            let error = function.and_then(|f| f.seen.get(&at));
            effects.any(|effect| covers(effect, &at)) || error.is_some_and(Vec::is_empty)
        };
        self.tested[at].not_clear(has).collect()
    }

    /// The runs that do not count for the function: nobody entered it, and a function that ran there
    /// did what the check cannot give to one of them. That is a use of a service (see
    /// [`Runs::late`]), or the registration of a function. The function did not do it. But other
    /// code ran lines of it, and these lines can be the ones that did.
    fn away_of(&self, function_id: &str) -> BTreeSet<usize> {
        let in_doubt =
            |at: usize| registers(&self.each[at]) || !self.late(at, function_id).is_empty();
        let is_away = |at: &usize| in_doubt(*at) && did_not_run(&self.each[*at], function_id);
        (0..self.each.len()).filter(is_away).collect()
    }

    fn sum_without(&self, away: &BTreeSet<usize>) -> RunResult {
        let others = self.each.iter().enumerate();
        let others = others.filter(|(at, _)| !away.contains(at));
        sum(&others.map(|(_, one)| one).collect::<Vec<_>>())
    }

    /// The sums of the runs that count for the function: the lines, and what hides them. Of all the
    /// runs when nobody entered it in any one: then it has no proof.
    pub fn of_function(&self, function_id: &str) -> &RunResult {
        let away = self.away.get(function_id);
        let without = away.and_then(|away| self.without.get(away));
        without.unwrap_or(&self.run)
    }

    /// The mocks of the cases of the function. The ones of a case that is left out are in
    /// [`Runs::written`], with no lines: [`Runs::added`] has them.
    pub fn mocks_of(&self, function_id: &str) -> Option<MockSums> {
        let written = self.written.iter().map(|written| &written.run);
        let runs = std::iter::once(&self.run).chain(written);
        let functions = runs.filter_map(|run| run.functions.get(function_id));
        let all = functions.filter_map(|function| function.mocks.clone());
        all.reduce(|mut sums, more| {
            sums.given += more.given;
            sums.used += more.used;
            sums
        })
    }

    /// The start and the steps of the runs that count for the function, for the lines that it shares.
    /// Of all the runs when nobody entered it in any one, as in [`Runs::of_function`].
    pub(super) fn shown_to(&self, function_id: &str) -> impl Iterator<Item = &Shown> {
        let away = self.away.get(function_id);
        let away = away.filter(|away| away.len() < self.each.len());
        let runs = self.each.iter().enumerate();
        let runs = runs.filter(move |(at, _)| away.is_none_or(|away| !away.contains(at)));
        runs.flat_map(|(_, one)| &one.run.steps)
    }

    /// The steps with a fault, of the runs that count for the function. No one when nobody entered it
    /// in any one.
    fn steps_of(&self, function_id: &str) -> &[FaultStep] {
        let away = self.away.get(function_id);
        match away.is_some_and(|away| away.len() == self.each.len()) {
            true => &[],
            false => &self.of_function(function_id).faults.steps,
        }
    }

    /// Why the function can have an effect that its own cases do not show, when it states none. In
    /// another run, with something else for the worker, the same line can do more. With one run, a
    /// line that only the cases of others ran did not run for it.
    pub fn not_shown(&self, function_id: &str) -> Option<String> {
        if self.each.len() == 1 {
            return None;
        }
        let nothing = Told::default();
        let runs = self.each.iter().map(|one| {
            let told = one.run.told.get(function_id).unwrap_or(&nothing);
            (&one.plan.gives, told)
        });
        let runs: Vec<(&Json, &Told)> = runs.collect();
        let (at, file, line) = Told::not_shown(&runs)?;
        let text = format!(
            "it states no effect, and {file}:{line} ran in a case of another function that has one: \
             give this run a case of {function_id} that passes and runs the line"
        );
        Some(in_run(text, name_of(&self.each[at])))
    }

    /// Why a function that states no effect can have the effect of a call that no function made: it
    /// can give a loop of the worker its work. When the call comes says nothing, so each run counts
    /// where it ran. A call to a function of the worker is no effect: `does` has what that one states.
    pub fn not_of_loop(&self, function_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let project = &self.plan.project;
        let is_own = |effect: &Obj| {
            let called = effect.get("function").and_then(Json::as_str);
            let called = called.filter(|_| kind_of(effect) == Some("call"));
            let known = called.and_then(|id| project.get(id));
            matches!(known, Some(judge::Known::Source { worker, .. }) if *worker == self.plan.name)
        };
        if !does(function_id, project).iter().all(is_own) {
            return out;
        }
        let written = self.written.iter().flat_map(|written| &written.each);
        for one in self.each.iter().chain(written) {
            let calls = one.run.loose.later.iter().map(|id| self.hidden.id(id));
            let calls = calls
                .map(|id| format!("`{id}`"))
                .collect::<Vec<_>>()
                .join(", ");
            if calls.is_empty() || did_not_run(one, function_id) {
                continue;
            }
            let text = format!(
                "it states no effect and no call to another worker, and `{}` called {calls} in no \
                 function after its start: a loop can do that for this function. Write the type of the call on the line that gives \
                 the loop its work, or give {function_id} a run with no such call",
                one.plan.name
            );
            add_text(&mut out, text, &one.plan.run);
        }
        out
    }

    /// What the check cannot say of each service, in the runs that count for the function.
    pub fn not_clear(&self, function_id: &str) -> Vec<String> {
        let away = self.away.get(function_id);
        let mut out = Vec::new();
        for (at, one) in self.each.iter().enumerate() {
            if away.is_some_and(|away| away.contains(&at)) {
                continue;
            }
            for text in self.late(at, function_id) {
                add_text(&mut out, text, &one.plan.run);
            }
        }
        out
    }

    /// What the check knows of a function: the reasons of [`Runs::not_clear`], its coverage in the
    /// runs that count for it with the lines of [`Runs::added`], and these.
    ///
    /// `strict`: for a function that states no effect. Nothing says what a line did in the case of
    /// another function, so it does not count.
    pub fn known(&self, function_id: &str, strict: bool) -> Known<'_> {
        let coverage = self.of_function(function_id).coverage.as_ref();
        let mut coverage = coverage.map(Cow::Borrowed);
        let mut not_clear = self.not_clear(function_id);
        let written = self.written.iter();
        for text in written.flat_map(|written| written.not_clear(function_id)) {
            if !not_clear.contains(&text) {
                not_clear.push(text);
            }
        }
        let mut not_its = self.not_its(function_id, strict);
        let mut added = match &coverage {
            Some(coverage) => self.added(function_id, coverage, &not_its),
            None => Added::default(),
        };
        let down = self.down_with_no_type(function_id, &added.why_not);
        added.why_not.extend(down);
        for ((_, file), lines) in &added.lines {
            if let Some(open) = not_its.get_mut(file) {
                open.retain(|line, _| !lines.contains(line));
            }
        }
        // Another line than one that did not run for anybody: the coverage says that.
        for (file, open) in &mut not_its {
            let total = coverage
                .as_ref()
                .and_then(|coverage| coverage.files.get(file));
            let not_run = total.into_iter().flat_map(|total| &total.not_run);
            let not_run: BTreeSet<u32> = not_run.map(|(line, _)| *line).collect();
            open.retain(|line, calls| calls.is_none() || !not_run.contains(line));
        }
        not_its.retain(|_, open| !open.is_empty());
        if !added.lines.is_empty()
            && let Some(coverage) = &mut coverage
        {
            for ((_, file), lines) in &added.lines {
                if let Some(total) = coverage.to_mut().files.get_mut(file) {
                    let left = total.partly.len() + total.not_run.len();
                    total.partly.retain(|(line, _)| !lines.contains(line));
                    total.not_run.retain(|(line, _)| !lines.contains(line));
                    total.not_called.retain(|call| !lines.contains(&call.line));
                    total.ran += (left - total.partly.len() - total.not_run.len()) as u32;
                }
            }
        }
        // A line that no case ran holds the function already, and a case that runs it can give the
        // answers too: until then, only what is open with them is of use to the author.
        let handlers = self.plan.handlers.as_ref();
        let own = handlers.and_then(|handlers| handlers.get(function_id));
        let own = own.map(Vec::as_slice).unwrap_or_default();
        if !not_reached(own, coverage.as_deref()).is_empty() {
            let mut sure = self.not_its_with(function_id, strict, false);
            not_its.retain(|file, open| {
                let mut sure = sure.remove(file).unwrap_or_default();
                open.retain(|line, calls| {
                    let left = sure.remove(line);
                    left.map(|left| *calls = left).is_some()
                });
                !open.is_empty()
            });
        }
        Known {
            not_clear,
            coverage,
            added,
            not_its,
        }
    }

    /// What the function calls, and the types of all of them: they are in its chain.
    fn chain_of(&self, function_id: &str) -> (BTreeSet<String>, BTreeSet<usize>) {
        let called = does_call(
            std::slice::from_ref(&function_id.to_string()),
            &self.plan.project,
        );
        let is_its = |f: &String| f == function_id || called.contains(f);
        let types = self.plan.types.iter().enumerate();
        let types = types.filter(|(_, found)| found.functions.iter().any(is_its));
        let types = types.map(|(t, _)| t).collect();
        (called, types)
    }

    /// With its server down, a client can refuse the use by itself: no line and no record shows it. So
    /// the function needs a type of each service that a case of its own has in `down`. `known`: the
    /// reasons that the function has already.
    fn down_with_no_type(&self, function_id: &str, known: &[String]) -> Vec<String> {
        let Some(written) = &self.written else {
            return vec![];
        };
        let (_, types) = self.chain_of(function_id);
        let mut out: BTreeMap<&Broken, String> = BTreeMap::new();
        for step in written.steps_of(function_id) {
            if !step.functions.iter().any(|id| id == function_id) {
                continue;
            }
            for (what, needs) in step.down_with_no_type(&types) {
                if known.iter().any(|why| why.ends_with(&needs)) {
                    continue;
                }
                out.entry(what).or_insert_with(|| {
                    format!(
                        "a client can refuse the use of a service in `down` by itself, which nobody \
                         sees (case {}): the function needs {needs}",
                        step.case
                    )
                });
            }
        }
        out.into_values().collect()
    }

    /// The lines of the function that no clean run has in full, or only for others (`not_its`), and
    /// that ran in full in a step of a case that breaks something. The step must be of a function that
    /// reaches the line: another line is the late work of an earlier case, or of a function that
    /// `during` calls. And it is of this function, or this function lists each use in it. For a
    /// function that states no effect, it is of this function.
    fn added(&self, function_id: &str, clean: &Coverage, not_its: &Open) -> Added {
        let mut out = Added::default();
        let (Some(written), Some(handlers)) = (&self.written, &self.plan.handlers) else {
            return out;
        };
        let Some(own) = handlers.get(function_id) else {
            return out;
        };
        let is_in = |spans: &[(String, usize, usize)], file: &String, line: u32| {
            let mut spans = spans.iter();
            spans.any(|(of, first, last)| of == file && (*first..=*last).contains(&(line as usize)))
        };
        let (called, types) = self.chain_of(function_id);
        let went_well = self.run.faults.calls_of(function_id);
        let calls = &(&called | &went_well) | &written.run.faults.calls_of(function_id);
        // What is open of each line: with no call, a step that ran the line in full closes it.
        let mut left = not_its.clone();
        for file in own.iter().map(|(file, ..)| file).collect::<BTreeSet<_>>() {
            let Some(total) = clean.files.get(file).filter(|total| !total.unknown()) else {
                left.remove(file);
                continue;
            };
            let into = left.entry(file.clone()).or_default();
            let partly = total.partly.iter().map(|(line, _)| (*line, None));
            let calls = total.not_called.iter();
            let calls = calls.map(|call| (call.line, Some(call.column)));
            for (line, call) in partly.chain(calls) {
                if is_in(own, file, line)
                    && let Some(open) = into.entry(line).or_insert_with(|| Some(BTreeSet::new()))
                {
                    open.extend(call);
                }
            }
            for (line, _) in &total.not_run {
                if is_in(own, file, *line) {
                    into.entry(*line).or_default();
                }
            }
        }
        // A line that ran in part does not lower the function, so no reason is of it. The part that did
        // not run can have no effect when nothing on the line can, but for calls with a count.
        let in_part = |(file, open): (&String, &BTreeMap<u32, Option<BTreeSet<u32>>>)| {
            let has_counts = |line: u32| {
                let risks = self.risks_at(function_id, own, file, line);
                risks.iter().all(|risk| risk.is_call)
            };
            let lines = open.iter();
            let lines = lines.filter(|(line, open)| {
                open.as_ref().is_some_and(BTreeSet::is_empty) && has_counts(**line)
            });
            (file.clone(), lines.map(|(line, _)| *line).collect())
        };
        let in_part: Lines = left.iter().map(in_part).collect();
        let is_in_part =
            |file: &String, line: &u32| in_part.get(file).is_some_and(|of| of.contains(line));
        let mut counted = Lines::new();
        let mut why_not: Vec<(Lines, String)> = Vec::new();
        // The first step that ran each line with a risk.
        let mut hidden: BTreeMap<(String, u32), (&str, Vec<String>)> = BTreeMap::new();
        let is_bare = does(function_id, &self.plan.project).is_empty();
        for step in written.steps_of(function_id) {
            let is_own = step.functions.iter().any(|id| id == function_id)
                && !step.not_clear.contains(function_id);
            if step.called.contains(function_id) || is_bare && !is_own {
                continue;
            }
            let of_step = |file: &String, line: u32| {
                let mut of_step = step.functions.iter().filter_map(|id| handlers.get(id));
                of_step.any(|spans| is_in(spans, file, line))
            };
            let mut lines = Lines::new();
            for (file, ran) in &step.lines {
                let open = left.get(file).into_iter().flat_map(BTreeMap::keys);
                let ran = open.filter(|line| ran.contains(line) && of_step(file, **line));
                let ran: BTreeSet<u32> = ran.copied().collect();
                if !ran.is_empty() {
                    lines.insert(file.clone(), ran);
                }
            }
            // The coverage does not say which call ran a line of the time of the called function.
            if !step.called.is_empty() {
                let mut of_called = Lines::new();
                let ids = step.called.union(&step.beside).cloned();
                let mut ids: Vec<String> = ids.collect();
                ids.extend(does_call(&ids, &self.plan.project));
                // When one of them calls this function, its code is still its own.
                ids.retain(|id| id != function_id);
                // With a call of an id that the scan does not know, it can run any function in the process.
                let has_code = |id: &String| {
                    handlers.get(id).is_some_and(|of| !of.is_empty())
                        && !calls_of(id, &self.plan.types, &self.plan.sites).contains_key(&None)
                };
                let not_known = |id: &&String| self.run.mine.contains(*id) && !has_code(id);
                let not_known = ids.iter().find(not_known);
                for (file, lines) in &mut lines {
                    let can_run = |line: &u32| {
                        if step.is_after(file, *line) {
                            return false;
                        }
                        let mut spans = ids.iter().filter_map(|id| handlers.get(id));
                        not_known.is_some() || spans.any(|spans| is_in(spans, file, *line))
                    };
                    let all = std::mem::take(lines).into_iter();
                    let (its, rest) = all.partition(can_run);
                    of_called.insert(file.clone(), its);
                    *lines = rest;
                }
                lines.retain(|_, lines| !lines.is_empty());
                of_called.retain(|_, lines| !lines.is_empty());
                if !of_called.is_empty() {
                    why_not.push((of_called, can_be_of_called(step, not_known)));
                }
            }
            if lines.is_empty() {
                continue;
            }
            let not_said = step.not_said(&types, &calls);
            if !not_said.is_empty() {
                why_not.push((lines, does_not_count(step, &not_said)));
                continue;
            }
            if let Some(what) = shared::not_listed(&step.uses, function_id).filter(|_| !is_own) {
                why_not.push((lines, not_of_it(step, what)));
                continue;
            }
            // With no type of this function, a type of the called one explains it, and nothing says so.
            if let Some(what) = shared::not_listed(&step.uses_of_called, function_id) {
                let mut held = Lines::new();
                for (file, lines) in &mut lines {
                    let all = std::mem::take(lines).into_iter();
                    let (after, rest) = all.partition(|line| step.is_after(file, *line));
                    *lines = after;
                    held.insert(file.clone(), rest);
                }
                why_not.push((held, is_beside_a_use(step, what)));
            }
            if !is_own {
                let values = self.values_of(&mut lines);
                if !values.is_empty() {
                    let why = format!(
                        "ran only with a fault in the case {}, and gives a value to other lines: add a \
                         case of this function that runs it",
                        step.case,
                    );
                    why_not.push((values, why));
                }
            }
            for (file, lines) in &lines {
                let Some(left) = left.get_mut(file) else {
                    continue;
                };
                let mut new = BTreeSet::new();
                for line in lines {
                    let open = left.entry(*line).or_default();
                    let before = open.clone();
                    shared::ran(open, &step.off, file, *line);
                    let risks = self.risks_at(function_id, own, file, *line);
                    // A call that a clean run ran is no risk here.
                    let risks = risks.iter().filter(|risk| match &before {
                        Some(before) if risk.is_call => before.contains(&risk.column),
                        _ => true,
                    });
                    let risks: Vec<&Risk> = risks.collect();
                    if let Some(open) = open {
                        open.extend(risks.iter().map(|risk| risk.column));
                    }
                    if !risks.is_empty() {
                        let what = risks
                            .iter()
                            .map(|risk| format!("{} at {file}:{line}:{}", risk.what, risk.column));
                        let first = hidden.entry((file.clone(), *line));
                        first.or_insert_with(|| (&step.case, what.collect()));
                    }
                    if open.as_ref().is_some_and(BTreeSet::is_empty) {
                        left.remove(line);
                        new.insert(*line);
                    }
                }
                if !new.is_empty() {
                    counted.entry(file.clone()).or_default().extend(&new);
                    let into = out.lines.entry((step.case.clone(), file.clone()));
                    into.or_default().extend(new);
                }
            }
        }
        hidden.retain(|(file, line), _| {
            let of_file = left.get(file);
            of_file.is_some_and(|left| left.contains_key(line)) && !is_in_part(file, line)
        });
        let mut by_case: BTreeMap<&str, (Lines, Vec<String>)> = BTreeMap::new();
        for ((file, line), (case, what)) in hidden {
            let known = counted.entry(file.clone()).or_default();
            known.insert(line);
            let (lines, all) = by_case.entry(case).or_default();
            lines.entry(file).or_default().insert(line);
            all.extend(what);
        }
        for (case, (lines, mut what)) in by_case {
            let more = what.len().saturating_sub(5);
            what.truncate(5);
            if more > 0 {
                what.push(format!("{more} more"));
            }
            out.why_not.push(format!(
                "{} ran only with a fault that the check made (case {case}), which can hide what \
                 these do: {}. In `fails`, `\"times\": 1` can show it. To count, the line needs a \
                 case that runs it with no fault",
                shared::text_of(&lines),
                what.join(", ")
            ));
        }
        for (mut lines, why) in why_not {
            for (file, lines) in &mut lines {
                let known = counted.entry(file.clone()).or_default();
                lines.retain(|line| !is_in_part(file, line) && known.insert(*line));
            }
            lines.retain(|_, lines| !lines.is_empty());
            if !lines.is_empty() {
                out.why_not
                    .push(format!("{} {why}", shared::text_of(&lines)));
            }
        }
        for called in written.run.faults.only_stopped(function_id) {
            if !went_well.contains(called) {
                out.why_not.push(format!(
                    "the check made its call of `{called}` fail in each case that made it"
                ));
            }
        }
        let only_failed = written.run.faults.only_failed();
        for t in own_types(&self.plan.types, function_id) {
            let found = &self.plan.types[t];
            let (first, last) = found.lines;
            let is_in = |line: &u32| (first..=last).contains(&(*line as usize));
            let mut lines = out.lines.iter();
            if !lines.any(|((_, file), lines)| *file == found.file && lines.iter().any(is_in)) {
                continue;
            }
            out.types.insert(t);
            if only_failed.contains(&t) {
                out.why_not.push(format!(
                    "the check made `{}` at {} fail in each case that ran it",
                    found.text,
                    found.place()
                ));
            }
        }
        out
    }

    /// Whether nothing on the line can have an effect, and no other line gets a value from it. What the
    /// check saw in the step is then not of this line.
    pub(super) fn does_nothing(
        &self,
        function_id: &str,
        own: &[(String, usize, usize)],
        file: &str,
        line: u32,
    ) -> bool {
        let values = self.plan.values.get(file);
        values.is_some_and(|values| !values.contains(&line))
            && self.acts.knows(file)
            && self.all_risks_at(function_id, own, file, line).is_empty()
    }

    /// Takes the lines that give a value out of `lines`.
    fn values_of(&self, lines: &mut Lines) -> Lines {
        let mut out = Lines::new();
        for (file, lines) in lines.iter_mut() {
            let values = self.plan.values.get(file);
            let gives = |line: &u32| values.is_none_or(|values| values.contains(line));
            let of: BTreeSet<u32> = lines.iter().copied().filter(gives).collect();
            lines.retain(|line| !of.contains(line));
            if !of.is_empty() {
                out.insert(file.clone(), of);
            }
        }
        lines.retain(|_, lines| !lines.is_empty());
        out
    }

    /// As [`shared::ran`], for a step that can hide what the line did: what can have an effect on it
    /// stays open, but for what another step showed.
    pub(super) fn ran_in_doubt(
        &self,
        function_id: &str,
        own: &[(String, usize, usize)],
        open: &mut Option<BTreeSet<u32>>,
        off: &shared::Calls,
        (file, line): (&str, u32),
        doubt: &Doubt,
    ) {
        let before = open.clone();
        shared::ran(open, off, file, line);
        let mut acts = match doubt {
            Doubt::Another => self.all_risks_at(function_id, own, file, line),
            Doubt::NoAnswer(step) => {
                let is_in = |of: &&Answered| {
                    of.file == file && (of.lines.0..=of.lines.1).contains(&(line as usize))
                };
                let of_line: Vec<_> = step.answered.iter().filter(is_in).collect();
                let is_answered = |text: &String| of_line.iter().any(|of| of.text == *text);
                let mut acts = self.risks_at(function_id, own, file, line);
                acts.retain(|risk| !risk.typed.as_ref().is_some_and(is_answered));
                if !step.no_answer {
                    // The engine saw a call, and no site with a known id is it. So it can be the one of a
                    // site whose id the scan did not read: `iii.trigger({ function_id: input.target })`.
                    let is_its = |site: &&Call| site.functions.iter().any(|id| id == function_id);
                    let sites = self.plan.sites.iter().filter(is_its);
                    let known: Vec<_> = sites.filter_map(|site| site.target.as_ref()).collect();
                    let is_open = step.called.iter().any(|id| !known.contains(&id));
                    acts.retain(|risk| !self.is_sdk_call(file, risk, is_open));
                }
                acts
            }
        };
        acts.retain(|risk| match &before {
            Some(before) if risk.is_call => before.contains(&risk.column),
            Some(before) => !before.is_empty(),
            None => true,
        });
        if let Some(open) = open {
            open.extend(acts.iter().map(|risk| risk.column));
        }
    }

    /// A call of the SDK or of a binding, which the engine sees, or the `.catch` of its promise.
    /// `is_open`: one whose id the scan did not read counts too.
    fn is_sdk_call(&self, file: &str, risk: &Risk, is_open: bool) -> bool {
        // `trigger` of `const { trigger } = iii` has no dot.
        fn name(risk: &Risk) -> &str {
            risk.what.strip_prefix('.').unwrap_or(&risk.what)
        }
        let of_file = self.plan.risks.get(file).into_iter().flatten();
        let is_its = |site: &Call, of: &Risk| match site.how.as_str() {
            "binding" => site.text.rsplit('.').next() == Some(name(of)),
            // The site is a call of the helper.
            "helper" => false,
            _ => SDK_CALLS.contains(&name(of)),
        };
        // A site has the first line of its call, and the name can be on one of the next lines: the first
        // such name. In Rust it has the line of the request, which can be far before the call.
        let last = |site: &Call| match file.ends_with(".rs") {
            true => usize::MAX,
            false => site.line + 9,
        };
        let is_call = |site: &&Call| {
            let mut before = of_file.clone().filter(|of| of.line < risk.line);
            site.file == file
                && (site.target.is_some() || is_open)
                && (site.line..=last(site)).contains(&(risk.line as usize))
                && is_its(site, risk)
                && !before.any(|of| of.line as usize >= site.line && is_its(site, of))
        };
        let sites: Vec<&Call> = self.plan.sites.iter().filter(is_call).collect();
        // With more such names than sites on the line, one of them is of another object.
        let is_sure = |site: &&Call| {
            let of_line = of_file.clone().filter(|of| of.line == risk.line);
            of_line.filter(|of| is_its(site, of)).count() <= sites.len()
        };
        let is_of_promise = [".catch", ".finally"].contains(&risk.what.as_str());
        risk.is_call && risk.own.is_empty() && (is_of_promise || sites.first().is_some_and(is_sure))
    }

    /// What the line can do that a fault can hide: not one operation.
    fn risks_at(
        &self,
        function_id: &str,
        own: &[(String, usize, usize)],
        file: &str,
        line: u32,
    ) -> Vec<Risk> {
        let mut risks = self.all_risks_at(function_id, own, file, line);
        risks.retain(|risk| !risk.is_operation);
        risks
    }

    /// What the line can do. `own`: the lines of a function. A call of code that is all in them is no
    /// risk: each line of it counts by itself, or not. Nor is the call that registers the function.
    fn all_risks_at(
        &self,
        function_id: &str,
        own: &[(String, usize, usize)],
        file: &str,
        line: u32,
    ) -> Vec<Risk> {
        let Some(risks) = self.plan.risks.get(file) else {
            return vec![Risk {
                line,
                column: 1,
                what: "code that the scan does not know".into(),
                is_call: false,
                own: vec![],
                is_operation: false,
                typed: None,
            }];
        };
        let first = risks.partition_point(|risk| risk.line < line);
        let its = risks[first..].iter().take_while(|risk| risk.line == line);
        let is_own = |(of, first, last): &(String, usize, usize)| {
            let mut own = own.iter();
            own.any(|(file, from, to)| file == of && from <= first && last <= to)
        };
        let is_risk = |risk: &&Risk| risk.own.is_empty() || !risk.own.iter().all(is_own);
        let is_its = |risk: &&Risk| {
            let plan = &self.plan;
            (self.helpers).is_code_of(plan, function_id, file, line, risk.column)
        };
        its.filter(is_risk).filter(is_its).cloned().collect()
    }
}

/// What the test databases and the services saw in the whole run.
fn tested(one: &OneRun) -> Databases {
    let mut out = Databases::default();
    let functions = || one.run.functions.values();
    let start = &one.run.start;
    let databases = functions().map(|function| &function.databases);
    for databases in databases.chain([&start.databases]) {
        out.merge(databases);
    }
    let seen = functions().map(|function| &function.seen);
    let untyped = seen
        .chain([&start.seen])
        .flatten()
        .filter(|(_, by)| by.is_empty());
    out.mark(untyped.map(|(thing, _)| thing));
    out
}

/// Whether the worker registered a function while the cases ran.
fn registers(one: &OneRun) -> bool {
    let is_one = |act: &Act| act.did == Did::Registered && act.worker == one.plan.name;
    one.refusals.acts.iter().any(is_one)
}

/// The coverage of a file in a run.
fn total_of<'a>(one: &'a OneRun, file: &str) -> Option<&'a FileTotal> {
    one.run.coverage.as_ref()?.files.get(file)
}

fn has(lines: &[(u32, String)], line: u32) -> bool {
    lines.iter().any(|(n, _)| *n == line)
}

/// Whether the run ran one of the lines from `first` to `last`: at the start, in a step, or after
/// the last case.
fn ran_in(one: &OneRun, file: &str, (first, last): (usize, usize)) -> bool {
    let is_in = |line: &u32| (first..=last).contains(&(*line as usize));
    let later = one.run.after_start.as_ref();
    let later = later.and_then(|after| after.get(file));
    let mut lines = one.run.proved.get(file).into_iter().chain(later).flatten();
    lines.any(is_in)
}

/// Whether a line of the type ran in the run. In doubt it did: a step has no coverage, the coverage
/// does not have the file or does not know each of its lines, or it says of no line of the type that
/// it did not run.
fn ran(one: &OneRun, found: &Found) -> bool {
    let total = total_of(one, &found.file);
    let Some(total) = total.filter(|total| !total.unknown()) else {
        return true;
    };
    let (first, last) = found.lines;
    let is_in = |(n, _): &(u32, String)| (first..=last).contains(&(*n as usize));
    one.run.after_start.is_none() || shows_run(one, found) || !total.not_run.iter().any(is_in)
}

/// Whether the coverage of the run shows that a line of the type ran.
fn shows_run(one: &OneRun, found: &Found) -> bool {
    let (first, last) = found.lines;
    let is_in = |(n, _): &(u32, String)| (first..=last).contains(&(*n as usize));
    let total = total_of(one, &found.file);
    ran_in(one, &found.file, found.lines)
        || total.is_some_and(|total| total.partly.iter().any(is_in))
}

/// The name of a run in the file.
fn name_of(one: &OneRun) -> &str {
    match one.plan.run.as_str() {
        "" => super::target::FIRST_RUN,
        run => run,
    }
}

/// Whether the run shows that nobody entered the function in it: it did nothing there. No call
/// reached it, and no line of it ran. The lines alone do not show it: the code of a macro, as
/// `#[cached]`, has none, and can answer the call. In doubt the run does not show it: the scan does
/// not know what runs first in the function, or the coverage does not say it of each function that
/// this can be.
///
/// The start can run the first and the last line of the entry, where the worker registers it, and it
/// can call the function too. The first line tells the two apart: it only opens the entry, so it
/// runs in part until somebody enters it, and then in full.
pub fn did_not_run(one: &OneRun, function_id: &str) -> bool {
    let (Some(after), Some(start)) = (&one.run.after_start, &one.run.start.lines) else {
        return false;
    };
    if one.run.reached.contains(function_id) {
        return false;
    }
    let not_entered = |(file, first, last): &(String, usize, usize)| {
        let Some(total) = total_of(one, file).filter(|total| !total.unknown()) else {
            return false;
        };
        let is_in = |line: u32| (*first..=*last).contains(&(line as usize));
        let is_edge = |line: u32| [*first, *last].contains(&(line as usize));
        let mut later = after.get(file).into_iter().flatten();
        let mut at_start = start.get(file).into_iter().flatten();
        let is_open = has(&total.partly, *first as u32) || has(&total.not_run, *first as u32);
        is_open
            && total.not_run.iter().any(|(line, _)| is_in(*line))
            && at_start.all(|&line| !is_in(line) || is_edge(line))
            && !later.any(|&line| is_in(line))
    };
    let entries = one.plan.entries.get(function_id);
    entries.is_some_and(|entries| !entries.is_empty() && entries.iter().all(not_entered))
}

/// The run whose type `t` says the least: one that cannot read it; one where a line of it ran and
/// its place is not known. Else the first one that knows its place.
fn type_of(each: &[OneRun], t: usize) -> usize {
    let effect = |one: &OneRun| one.plan.types[t].effect.clone();
    let known = |one: &OneRun| effect(one).as_ref().is_some_and(resolved);
    let find = |which: &dyn Fn(&OneRun) -> bool| each.iter().position(which);
    find(&|one| effect(one).is_none())
        .or_else(|| find(&|one| !known(one) && ran(one, &one.plan.types[t])))
        .or_else(|| find(&known))
        .unwrap_or_default()
}

/// The functions that two runs registered in another way. `interface.json` has the ones of the
/// first run. Who can call a function must be the same: it is an ERROR.
fn other_functions(each: &[OneRun]) -> (Vec<Fault>, Vec<String>) {
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    let mut known: IndexMap<&String, (&OneRun, &Json)> = IndexMap::new();
    for one in each {
        for (id, detail) in &one.run.catalog {
            let (first, was) = *known.entry(id).or_insert((one, detail));
            let of = |detail: &Json, key: &str| {
                let value = detail.as_obj().and_then(|detail| detail.get(key).cloned());
                value.filter(Json::truthy)
            };
            for (key, is_error) in [
                ("private", true),
                ("description", false),
                ("request_schema", false),
                ("response_schema", false),
            ] {
                if of(was, key) == of(detail, key) {
                    continue;
                }
                let text = format!(
                    "{id}: its `{key}` in the run `{}` is not the one in the run `{}`, which \
                     interface.json has",
                    name_of(one),
                    name_of(first)
                );
                if is_error {
                    errors.push(Fault {
                        text,
                        functions: Some(vec![id.clone()]),
                    });
                } else {
                    warnings.push(text);
                }
            }
        }
    }
    (errors, warnings)
}

/// Each function that one worker registered in a run and another worker in another run, with the text
/// that says so.
fn other_owners(each: &[OneRun]) -> IndexMap<String, String> {
    let mut known: IndexMap<&String, (&OneRun, &String)> = IndexMap::new();
    let mut out = IndexMap::new();
    for one in each {
        for (id, worker) in &one.owners {
            let (first, was) = *known.entry(id).or_insert((one, worker));
            if was != worker && !out.contains_key(id) {
                let text = format!(
                    "{id}: `{was}` registered it in the run `{}`, and `{worker}` registered it in \
                     the run `{}`. The check cannot tell what a call of it does.",
                    name_of(first),
                    name_of(one)
                );
                out.insert(id.clone(), text);
            }
        }
    }
    out
}

/// The coverage of each file in the runs.
fn files<'a>(each: impl Iterator<Item = &'a OneRun>) -> BTreeMap<String, FileTotal> {
    let mut of: BTreeMap<&String, Vec<(&OneRun, &FileTotal)>> = BTreeMap::new();
    for one in each {
        for (file, total) in one.run.coverage.iter().flat_map(|coverage| &coverage.files) {
            of.entry(file).or_default().push((one, total));
        }
    }
    of.into_iter()
        .map(|(file, of)| (file.clone(), file_total(file, &of)))
        .collect()
}

/// The coverage of a file in the runs that have it.
fn file_total(file: &str, of: &[(&OneRun, &FileTotal)]) -> FileTotal {
    let mut total = match of {
        [(_, total)] => (*total).clone(),
        of => join(file, of),
    };
    if !total.unknown() {
        lines_of_calls(&mut total);
    }
    total
}

/// A line with a call that did not run is a line that did not run. After it, `not_called` has only
/// the calls on a line that looked as if it ran: for another one, the line says it.
fn lines_of_calls(total: &mut FileTotal) {
    let mut not_run: BTreeMap<u32, String> = total.not_run.drain(..).collect();
    total
        .not_called
        .retain(|call| !not_run.contains_key(&call.line));
    for call in &total.not_called {
        let text = || call.text().to_string();
        not_run.entry(call.line).or_insert_with(text);
    }
    total.partly.retain(|(line, _)| !not_run.contains_key(line));
    total.not_run = not_run.into_iter().collect();
    let others = (total.partly.len() + total.not_run.len()) as u32;
    total.lines = total.lines.max(others);
    total.ran = total.lines - others;
}

/// The coverage of a file in more than one run.
fn join(file: &str, of: &[(&OneRun, &FileTotal)]) -> FileTotal {
    // One that does not know its lines: the numbers of its lines are of another text.
    if let Some((_, total)) = of.iter().find(|(_, total)| total.unknown()) {
        return (*total).clone();
    }
    let ran = |(one, total): &(&OneRun, &FileTotal), line: u32| {
        ran_in(one, file, (line as usize, line as usize)) && !has(&total.not_run, line)
    };
    let partly = |line: u32| of.iter().any(|(_, total)| has(&total.partly, line));
    let in_full = |line: u32| {
        of.iter()
            .any(|run| ran(run, line) && !has(&run.1.partly, line))
    };
    let all = |of_total: fn(&FileTotal) -> &Vec<(u32, String)>| -> BTreeMap<u32, String> {
        let mut out = BTreeMap::new();
        for (line, code) in of.iter().flat_map(|(_, total)| of_total(total)) {
            out.entry(*line).or_insert_with(|| code.clone());
        }
        out
    };
    let mut not_run = all(|total| &total.not_run);
    not_run.retain(|&line, _| !partly(line) && !in_full(line));
    let mut in_part = all(|total| &total.partly);
    in_part.retain(|&line, _| !in_full(line));
    // A call did not run when it ran in none of them.
    let mut times: BTreeMap<(u32, u32), (usize, &NotCalled)> = BTreeMap::new();
    for call in of.iter().flat_map(|(_, total)| &total.not_called) {
        times.entry((call.line, call.column)).or_insert((0, call)).0 += 1;
    }
    let calls = times.into_values().filter(|(n, _)| *n == of.len());
    let lines = of.iter().map(|(_, total)| total.lines).max().unwrap_or(0);
    let others = (in_part.len() + not_run.len()) as u32;
    FileTotal {
        lines: lines.max(others),
        ran: lines.saturating_sub(others),
        partly: in_part.into_iter().collect(),
        not_run: not_run.into_iter().collect(),
        not_called: calls.map(|(_, call)| call.clone()).collect(),
        // The same in each run.
        no_count: of
            .first()
            .map_or_else(Vec::new, |(_, total)| total.no_count.clone()),
    }
}

/// The things of all the runs. The second value: the ones that a type explains in a run, and none
/// in another.
fn seen<'a>(
    of: impl Iterator<Item = &'a IndexMap<Thing, Vec<usize>>>,
) -> (IndexMap<Thing, Vec<usize>>, IndexSet<Thing>) {
    let mut out: IndexMap<Thing, Vec<usize>> = IndexMap::new();
    let mut unexplained = IndexSet::new();
    for (thing, by) in of.flatten() {
        if by.is_empty() {
            unexplained.insert(thing.clone());
        }
        let into = out.entry(thing.clone()).or_default();
        for t in by {
            if !into.contains(t) {
                into.push(*t);
            }
        }
    }
    unexplained.retain(|thing| !out[thing].is_empty());
    (out, unexplained)
}

/// `{file: lines}` of all the runs.
fn lines<'a, L: IntoIterator<Item = (&'a String, &'a BTreeSet<u32>)>>(
    of: impl IntoIterator<Item = L>,
) -> BTreeMap<String, BTreeSet<u32>> {
    let mut out: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for (file, lines) in of.into_iter().flatten() {
        out.entry(file.clone()).or_default().extend(lines);
    }
    out
}

/// `{key: values}` of all the runs.
fn sets<'a, T: Ord + Clone + 'a>(
    of: impl Iterator<Item = &'a BTreeMap<String, BTreeSet<T>>>,
) -> BTreeMap<String, BTreeSet<T>> {
    let mut out: BTreeMap<String, BTreeSet<T>> = BTreeMap::new();
    for (key, values) in of.flatten() {
        out.entry(key.clone())
            .or_default()
            .extend(values.iter().cloned());
    }
    out
}

/// But not the coverage, nor if the engine refused a client: these are judged in each run.
fn start_of(each: &[&OneRun]) -> Start {
    let starts = || each.iter().map(|one| &one.run.start);
    let (seen, mut unexplained) = seen(starts().map(|start| &start.seen));
    unexplained.extend(starts().flat_map(|start| start.unexplained.iter().cloned()));
    let measured = starts().any(|start| start.lines.is_some());
    let mut ran: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for (file, lines) in starts().flat_map(|start| &start.lines).flatten() {
        ran.entry(file.clone()).or_default().extend(lines);
    }
    let mut databases = Databases::default();
    for start in starts() {
        databases.merge(&start.databases);
    }
    Start {
        seen,
        unexplained: unexplained.into_iter().collect(),
        ran: starts().flat_map(|start| start.ran.clone()).collect(),
        lines: measured.then(|| {
            let sorted = |(file, lines): (_, BTreeSet<u32>)| (file, lines.into_iter().collect());
            ran.into_iter().map(sorted).collect()
        }),
        databases,
        ..Start::default()
    }
}

fn function_of(each: &[&OneRun], id: &str) -> Function {
    let of: Vec<&Function> = each
        .iter()
        .filter_map(|one| one.run.functions.get(id))
        .collect();
    let (seen, unexplained) = seen(of.iter().map(|function| &function.seen));
    let mut out = Function {
        // A call of its own in one run is a proof.
        copied: seen
            .keys()
            .filter(|thing| {
                let mut with = of.iter().filter(|f| f.seen.contains_key(*thing));
                with.all(|f| f.copied.contains(*thing))
            })
            .cloned()
            .collect::<HashSet<Thing>>(),
        seen,
        unexplained: unexplained.into_iter().collect(),
        ..Function::default()
    };
    let mut ran: IndexMap<String, BTreeSet<u32>> = IndexMap::new();
    for function in of {
        out.cases += function.cases;
        out.left_out += function.left_out;
        out.stopped |= function.stopped;
        out.ran.extend(&function.ran);
        out.databases.merge(&function.databases);
        for (file, lines) in &function.lines {
            ran.entry(file.clone())
                .or_default()
                .extend(numbers_of(lines));
        }
        for warning in &function.warnings {
            if !out.warnings.contains(warning) {
                out.warnings.push(warning.clone());
            }
        }
        if let Some(mocks) = &function.mocks {
            let sums = out.mocks.get_or_insert_default();
            sums.given += mocks.given;
            sums.used += mocks.used;
            sums.new_lines = lines([&sums.new_lines, &mocks.new_lines]);
        }
    }
    out.lines = ran
        .iter()
        .map(|(file, lines)| (file.clone(), spans(lines)))
        .collect();
    out
}

/// The private functions whose cases the engine refused and that no run proves, each with the
/// reason (see [`PrivateRun::no_proof_of`]).
fn no_case_ran<'a>(each: &[&'a OneRun]) -> BTreeMap<String, &'static str> {
    let mut out = BTreeMap::new();
    // The ones that are not private, as a function that the worker did not register.
    for (id, why) in each.iter().flat_map(|one| &one.run.no_case_ran) {
        out.entry(id.clone()).or_insert(*why);
    }
    let ids: BTreeSet<&String> = each.iter().flat_map(|one| one.run.private.keys()).collect();
    for id in ids {
        let of = |one: &&'a OneRun| Some((&one.plan.gives, one.run.private.get(id)?));
        let of: Vec<(&Json, &PrivateRun)> = each.iter().filter_map(of).collect();
        let why = PrivateRun::no_proof_of(&of);
        match why.filter(|_| of.iter().any(|(_, run)| run.refused)) {
            Some(why) => out.insert(id.clone(), why),
            None => out.remove(id),
        };
    }
    out
}

/// The runs as one, but for what depends on the place of a type.
fn sum(each: &[&OneRun]) -> RunResult {
    let runs = || each.iter().map(|one| &one.run);
    let files = files(each.iter().copied());
    let tool = runs().find_map(|run| Some(run.coverage.as_ref()?.tool));
    let mut functions: IndexMap<String, Function> = IndexMap::new();
    for id in runs().flat_map(|run| run.functions.keys()) {
        if !functions.contains_key(id) {
            functions.insert(id.clone(), function_of(each, id));
        }
    }
    let proved = lines(runs().map(|run| &run.proved));
    let mut unproved: BTreeMap<String, BTreeMap<u32, String>> = BTreeMap::new();
    for (file, lines) in runs().flat_map(|run| &run.unproved) {
        let into = unproved.entry(file.clone()).or_default();
        for (line, case) in lines {
            if !proved.get(file).is_some_and(|lines| lines.contains(line)) {
                into.entry(*line).or_insert_with(|| case.clone());
            }
        }
    }
    let in_doubt = |id: &String| runs().any(|run| run.private.get(id).is_some_and(|p| p.doubt));
    let mut out = RunResult {
        start: start_of(each),
        functions,
        no_case_ran: no_case_ran(each),
        ran_with: sets(runs().map(|run| &run.ran_with)),
        untyped_tables: sets(runs().map(|run| &run.untyped_tables)),
        reached: runs().flat_map(|run| run.reached.clone()).collect(),
        touched: sets(runs().map(|run| &run.touched)),
        made: sets(runs().map(|run| &run.made)),
        not_run: runs().flat_map(|run| run.not_run.clone()).collect(),
        passed: runs().flat_map(|run| run.passed.clone()).collect(),
        errors: sets(runs().map(|run| &run.errors)),
        mine: runs().flat_map(|run| run.mine.clone()).collect(),
        proved,
        unproved,
        coverage: tool.map(|tool| Coverage { tool, files }),
        ..RunResult::default()
    };
    for run in runs() {
        out.faults.merge(&run.faults);
        for (id, lines_of) in &run.shown {
            if !in_doubt(id) {
                let into = out.shown.entry(id.clone()).or_default();
                *into = lines([&*into, lines_of]);
            }
        }
        for (id, why) in &run.failed {
            out.failed.entry(id.clone()).or_insert_with(|| why.clone());
        }
        out.not_planned.extend(run.not_planned.iter().cloned());
        for (id, why) in &run.failed_clean {
            let into = out.failed_clean.entry(id.clone());
            into.or_insert_with(|| why.clone());
        }
        for (id, detail) in &run.catalog {
            let into = out.catalog.entry(id.clone());
            into.or_insert_with(|| detail.clone());
        }
        let refused = run.refused_warnings.iter();
        for warning in refused {
            if !out.refused_warnings.contains(warning) {
                out.refused_warnings.push(warning.clone());
            }
        }
        for call in &run.engine {
            if !out.engine.contains(call) {
                out.engine.push(call.clone());
            }
        }
        out.no_answer.extend(run.no_answer.iter().cloned());
        for (id, slow) in &run.beside {
            let into = out.beside.entry(id.clone());
            into.or_insert_with(|| slow.clone());
        }
        out.absent.extend(run.absent.iter().cloned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::json::Obj;

    fn call(id: &str) -> Thing {
        Thing::Call(id.into())
    }

    fn one(change: impl FnOnce(&mut OneRun)) -> OneRun {
        let mut one = OneRun::default();
        change(&mut one);
        one
    }

    #[test]
    fn the_runs_are_of_one_scan() {
        let found = |line| Found {
            file: "a.ts".into(),
            line,
            lines: (line, line),
            text: "Clock".into(),
            effect: None,
            why: String::new(),
            functions: vec![],
        };
        let of =
            |lines: &[usize]| one(|one| one.plan.types = lines.iter().map(|&n| found(n)).collect());
        assert!(Runs::new(vec![of(&[1, 2]), of(&[1, 2])]).is_ok());
        for other in [&[1][..], &[1, 3]] {
            assert!(Runs::new(vec![of(&[1, 2]), of(other)]).is_err());
        }
        assert!(Runs::new(vec![]).is_err());
    }

    /// Who can call a function is the same in each run. Its texts are of the first one.
    #[test]
    fn a_function_is_the_same_in_each_run() {
        let of = |key: &str, value: bool| {
            one(|one| {
                let detail = Obj::from_iter([(key.to_string(), Json::Bool(value))]);
                one.run.catalog.insert("w::f".into(), Json::Object(detail));
            })
        };
        for (key, errors, warnings) in [
            ("private", 1, 0),
            ("description", 0, 1),
            ("request_schema", 0, 1),
            ("response_schema", 0, 1),
            ("metadata", 0, 0),
        ] {
            for each in [[true, false], [false, true]] {
                let found = other_functions(&each.map(|value| of(key, value)));
                assert_eq!((found.0.len(), found.1.len()), (errors, warnings), "{key}");
                let of_f = |fault: &Fault| fault.functions == Some(vec!["w::f".to_string()]);
                assert!(found.0.iter().all(of_f), "{key}");
            }
            let same = other_functions(&[of(key, true), of(key, true)]);
            assert_eq!((same.0.len(), same.1.len()), (0, 0), "{key}");
        }
    }

    /// The type that explains a thing in one run is no proof in the other one.
    #[test]
    fn a_thing_of_the_start_that_one_run_cannot_explain_stays() {
        let of = |by: &[usize], unexplained: &[Thing]| {
            one(|one| {
                one.run.start.seen.insert(call("a::b"), by.to_vec());
                one.run.start.unexplained = unexplained.to_vec();
            })
        };
        let start = |other| start_of(&[&of(&[0], &[]), &other]);
        assert_eq!(start(of(&[1], &[])).unexplained, []);
        // After the last case, the thing is in `seen` only.
        assert_eq!(start(of(&[], &[])).unexplained, [call("a::b")]);
        // A step of a run had it with no type, and another one with a type.
        let in_two_steps = of(&[1], &[call("a::b")]);
        assert_eq!(start(in_two_steps).unexplained, [call("a::b")]);
    }

    /// The function made the call itself in one of the runs.
    #[test]
    fn a_call_is_a_copy_when_it_is_one_in_each_run() {
        let of = |copied: bool| {
            one(|one| {
                let mut function = Function::default();
                function.seen.insert(call("a::b"), vec![]);
                function.copied.extend(copied.then(|| call("a::b")));
                one.run.functions.insert("w::f".into(), function);
            })
        };
        let copied = |each: [bool; 2]| {
            let [a, b] = each.map(of);
            function_of(&[&a, &b], "w::f").copied.len()
        };
        assert_eq!([copied([true, true]), copied([true, false])], [1, 0]);
    }

    /// The ERROR says in which run a name with a value of a case was, and has no value.
    #[test]
    fn a_hidden_name_keeps_the_name_of_its_run() {
        let of = |name: &str, id: Option<&str>| {
            one(|one| {
                one.plan.run = name.into();
                let mut function = Function::default();
                if let Some(id) = id {
                    let value = serde_json::json!(id);
                    one.hidden.take("begin", "/id", &value);
                    let (access, path) = ("write".into(), format!("/work/{id}.f"));
                    function.seen.insert(Thing::File { access, path }, vec![]);
                }
                one.run.functions.insert("w::f".into(), function);
            })
        };
        let errors = |first: Option<&str>, second: Option<&str>| {
            let runs = Runs::new(vec![of("", first), of("b", second)]).expect("the runs");
            let (_, errors, _) = super::super::list::build_list(&runs);
            let texts = errors.into_iter().map(|error| error.text);
            texts
                .filter(|text| text.contains("file /work"))
                .collect::<Vec<_>>()
        };
        let (one, two) = ("0a7f-90210-77", "9b3c-11746-21");
        let text =
            "w::f: write of the file /work/<take begin /id>.f: seen, no type on a line that ran";
        assert_eq!(errors(None, Some(two)), [format!("{text} (run `b`)")]);
        // The same place of the same case in the two runs is one ERROR, of the first run.
        assert_eq!(errors(Some(one), Some(two)), [text]);
        assert_eq!(errors(Some(two), Some(one)), [text]);
    }

    /// A line has code that ran only when each call on it ran, in one run or in another one.
    #[test]
    fn a_line_with_a_call_that_did_not_run_did_not_run() {
        let code = |line: u32| format!("line {line}");
        let rows = |lines: &[u32]| lines.iter().map(|&n| (n, code(n))).collect::<Vec<_>>();
        let of = |partly: &[u32], not_run: &[u32], calls: &[(u32, u32)]| FileTotal {
            lines: 5,
            ran: 5 - (partly.len() + not_run.len()) as u32,
            partly: rows(partly),
            not_run: rows(not_run),
            not_called: calls
                .iter()
                .map(|&(line, column)| NotCalled {
                    line,
                    column,
                    name: format!("c{column}"),
                    code: code(line).into(),
                })
                .collect(),
            ..FileTotal::default()
        };
        let total = |totals: &[FileTotal]| {
            let each = totals.iter().map(|total| {
                one(|one| {
                    let last = BTreeMap::from([("a.rs".into(), BTreeSet::from([1, 2, 3]))]);
                    one.run.after_start = Some(last);
                    one.run.coverage = Some(Coverage {
                        tool: iii_fx_coverage::Tool::Llvm,
                        files: BTreeMap::from([("a.rs".into(), total.clone())]),
                    });
                })
            });
            let runs = Runs::new(each.collect()).expect("the runs");
            runs.run.coverage.expect("the coverage").files["a.rs"].clone()
        };
        // Line 1 has two calls, line 2 has one and is in full for the coverage, line 4 did not run.
        let first = of(&[1], &[4], &[(1, 5), (2, 9), (4, 1)]);
        let second = of(&[1], &[4], &[(1, 7), (4, 1)]);
        assert_eq!(
            total(std::slice::from_ref(&first)),
            of(&[], &[1, 2, 4], &[(1, 5), (2, 9)])
        );
        // Each call of line 1 ran in one of the two.
        assert_eq!(total(&[first.clone(), second]), of(&[1], &[4], &[]));
        assert_eq!(
            total(&[first.clone(), first]),
            of(&[], &[1, 2, 4], &[(1, 5), (2, 9)])
        );
        // The numbers of its lines are of another text.
        let unknown = FileTotal {
            ran: 0,
            ..of(&[], &[], &[(1, 5)])
        };
        assert_eq!(total(std::slice::from_ref(&unknown)), unknown);
    }

    /// `len.map_err(|e| refused(e))?`, where `refused` only makes an error.
    #[test]
    fn a_call_that_can_do_nothing_is_no_call_that_did_not_run() {
        let total = |acts: &[(u32, u32)]| {
            let one = one(|one| {
                let risk = |&(line, column): &(u32, u32)| Risk {
                    line,
                    column,
                    what: "save".into(),
                    is_call: true,
                    own: vec![],
                    is_operation: false,
                    typed: None,
                };
                let risks = acts.iter().map(risk).collect();
                one.plan.risks = [("a.rs".to_string(), risks)].into();
                let errors = std::iter::once((1, 1)..(9, 1)).collect();
                let flow = iii_fx_scan::ValueFlow {
                    errors,
                    ..Default::default()
                };
                one.plan.flows = [("a.rs".to_string(), flow)].into();
                let call = |(line, column)| NotCalled {
                    line,
                    column,
                    name: "refused".into(),
                    code: "".into(),
                };
                let total = FileTotal {
                    lines: 3,
                    ran: 3,
                    not_called: [(1, 5), (1, 20), (2, 9)].map(call).into(),
                    ..FileTotal::default()
                };
                one.run.coverage = Some(Coverage {
                    tool: iii_fx_coverage::Tool::Llvm,
                    files: BTreeMap::from([("a.rs".into(), total)]),
                });
            });
            let runs = Runs::new(vec![one]).expect("a run");
            let total = runs.run.coverage.expect("the coverage").files["a.rs"].clone();
            let not_run = total.not_run.iter().map(|(line, _)| *line);
            let calls = total.not_called.iter().map(|call| (call.line, call.column));
            (not_run.collect::<Vec<_>>(), calls.collect::<Vec<_>>())
        };
        assert_eq!(total(&[]), (vec![], vec![]));
        assert_eq!(total(&[(1, 20)]), (vec![1], vec![(1, 20)]));
        assert_eq!(total(&[(2, 1)]), (vec![], vec![]));
    }

    /// With no entry, and with one that the coverage does not have, the function can have run.
    #[test]
    fn a_function_with_no_entry_can_have_run() {
        let of = |entries: &[(&str, usize, usize)]| {
            one(|one| {
                let entries = entries
                    .iter()
                    .map(|&(file, first, last)| (file.into(), first, last));
                one.plan.entries.insert("w::f".into(), entries.collect());
                one.run.after_start = Some(BTreeMap::new());
                one.run.start.lines = Some(BTreeMap::new());
                let not_run = vec![(1, String::new()), (2, String::new())];
                let total = FileTotal {
                    lines: 2,
                    not_run,
                    ..FileTotal::default()
                };
                one.run.coverage = Some(Coverage {
                    tool: iii_fx_coverage::Tool::V8,
                    files: BTreeMap::from([("a.ts".into(), total)]),
                });
            })
        };
        assert!(did_not_run(&of(&[("a.ts", 1, 3)]), "w::f"));
        assert!(!did_not_run(&of(&[("a.ts", 1, 3)]), "w::g"));
        assert!(!did_not_run(&of(&[]), "w::f"));
        // Each function that the name of the handler can be.
        assert!(!did_not_run(&of(&[("a.ts", 1, 3), ("b.ts", 1, 3)]), "w::f"));
    }
}
