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
//!   that calls it ran it                                                       it counts
//!   a clean step ran it, and the function lists each use that the check saw     it counts
//!   only the start ran it, and no case ran a function around it                 it counts
//!   else                                                                        it did not run
//!
//! a clean step   the start, or a step of a case that breaks nothing, with no mock that answers with
//!                an error, with no second call, and not without the mocks of the case
//! ```
//!
//! With other arguments, the line can do in the function what it did in the other step. When the
//! function does not list that, nothing says it. For a function that states no effect at all, a line
//! that only the case of another function ran does not count.

use std::collections::{BTreeMap, BTreeSet};

use iii_fx_scan::Call;

use super::judge::{Found, Ran, Thing, covers, kind_of};
use super::run::{Case, Lines, OneRun, ShownLines, Step, spans};
use super::runs::Runs;

/// Something that a step did, and the functions that list it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Use {
    /// For the author: `write of the file /work/x`.
    pub what: String,
    pub listed_by: BTreeSet<String>,
}

/// The lines of a step, for the functions that it is not of.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    /// The functions of the case. None for the start, and for a case that the engine refused.
    pub functions: Vec<String>,
    /// The lines of each private function that states an effect, when the function of the case calls
    /// it and no other function has them. The engine refuses its own cases.
    pub private: ShownLines,
    /// For the author: "`a case` of w::f". None: the start.
    pub case: Option<String>,
    pub lines: Lines,
    /// `None`: the step is not clean.
    pub uses: Option<Vec<Use>>,
}

/// The first thing that a function does not list, or `None`.
pub fn not_listed<'a>(uses: &'a Option<Vec<Use>>, function_id: &str) -> Option<&'a str> {
    let Some(uses) = uses else {
        return Some(
            "the case has a mock with an error or a second call, or ran without its mocks",
        );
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
    if !step.second.is_empty() || case.is_some_and(Case::has_error_answer) {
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
    // A line that ran with a call of an unknown id explains one called function that no line with
    // its id does.
    let sites_that_ran = sites.iter().filter(|site| did_run(&site.file, site.line));
    let (known, unknown): (Vec<&Call>, _) = sites_that_ran.partition(|site| site.target.is_some());
    let is_known = |called: &String| {
        known
            .iter()
            .any(|site| site.target.as_ref() == Some(called))
    };
    let called = seen.iter().filter_map(|thing| match thing {
        Thing::Call(called) => Some(called),
        _ => None,
    });
    let left: BTreeSet<&String> = called.filter(|called| !is_known(called)).collect();
    let places: BTreeSet<_> = unknown.iter().map(|site| (&site.file, site.line)).collect();
    let is_left_over = left.len() > places.len();
    let mut out = Vec::new();
    for thing in seen {
        let by = || {
            let types = types.iter();
            types.filter(|(found, _)| covers(found.effect.as_ref(), thing))
        };
        let mut listed_by: BTreeSet<String> = by().flat_map(|(t, _)| t.functions.clone()).collect();
        match thing {
            // The connection does not show the operation: each kind that the step states there.
            Thing::External { .. } => {
                let stated = by().filter(|(_, ran)| *ran);
                let stated: BTreeSet<Option<&str>> =
                    stated.map(|(found, _)| kind_in(found)).collect();
                listed_by.retain(|id| {
                    let its = by().filter(|(found, _)| found.functions.contains(id));
                    stated.is_subset(&its.map(|(found, _)| kind_in(found)).collect())
                });
            }
            Thing::Call(called) => {
                // The call has its own line, which is of the functions that have the call.
                if is_known(called) || !is_left_over {
                    continue;
                }
                let can_be = |site: &&Call| site.target.as_ref().is_none_or(|id| id == called);
                let can_be = sites.iter().filter(can_be);
                listed_by.extend(can_be.flat_map(|site| site.functions.clone()));
            }
            _ => {}
        }
        out.push(Use {
            what: thing.text(),
            listed_by,
        });
    }
    let mut unclear = step.databases.iter().filter(|db| !db.complete);
    if let Some(db) = unclear.next() {
        out.push(Use {
            what: format!(
                "something on {}:{} that the check does not know",
                db.host, db.port
            ),
            listed_by: BTreeSet::new(),
        });
    }
    // The step can have stopped before an effect that a type on a line of it states.
    if case.is_some() && !step.ok {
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

/// Takes the lines of `other` away.
pub fn remove(from: &mut Lines, other: &Lines) {
    for (file, lines) in from.iter_mut() {
        if let Some(other) = other.get(file) {
            lines.retain(|line| !other.contains(line));
        }
    }
    from.retain(|_, lines| !lines.is_empty());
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

pub fn text_of(lines: &Lines) -> String {
    let lines = lines.iter();
    let lines = lines.map(|(file, lines)| format!("{file}:{}", spans(lines)));
    Vec::from_iter(lines).join(", ")
}

impl Runs {
    /// The lines of the function that ran, and that do not count for it (see the module). `strict`:
    /// no line of the case of another function counts.
    pub(super) fn not_its(&self, function_id: &str, strict: bool) -> Lines {
        let handlers = self.plan.handlers.as_ref();
        let Some(own) = handlers.and_then(|handlers| handlers.get(function_id)) else {
            return Lines::new();
        };
        let shown = self.of_function(function_id).shown.get(function_id);
        let mut its = shown.cloned().unwrap_or_default();
        for step in self.shown_to(function_id) {
            if step.functions.iter().any(|id| id == function_id) {
                add(&mut its, &within(&step.lines, own));
            }
            if let Some(lines) = step.private.get(function_id) {
                add(&mut its, lines);
            }
        }
        let (mut open, mut counts) = (Lines::new(), Lines::new());
        for step in self.shown_to(function_id) {
            let mut lines = within(&step.lines, own);
            remove(&mut lines, &its);
            remove(&mut lines, &self.plan.no_code);
            if lines.is_empty() {
                continue;
            }
            let can_count = step.case.is_none() || !strict;
            if can_count && not_listed(&step.uses, function_id).is_none() {
                add(&mut counts, &lines);
            }
            add(&mut open, &lines);
        }
        remove(&mut open, &counts);
        for (file, lines) in &mut open {
            lines.retain(|line| !self.is_of_the_start(file, *line));
        }
        open.retain(|_, lines| !lines.is_empty());
        open
    }

    /// The functions around the line, the innermost one first: a closure is one too. None at the top of
    /// the file.
    fn around(&self, file: &str, line: u32) -> Vec<(usize, usize)> {
        let bodies = self.plan.bodies.get(file).into_iter().flatten();
        let around = bodies.filter(|(first, last)| (*first..=*last).contains(&(line as usize)));
        let mut around: Vec<(usize, usize)> = around.copied().collect();
        around.sort_by_key(|(first, last)| last - first);
        around
    }

    /// Whether only the start ran the line, and no case ran a function around it. A case that ran a
    /// closure did not run the function that made it.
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

    /// Why these lines of [`Runs::not_its`] do not count, for the author: each one with the first
    /// step that ran it.
    pub(super) fn why_not_its(&self, function_id: &str, lines: &Lines) -> Vec<String> {
        let mut left = lines.clone();
        let mut out = Vec::new();
        for step in self.shown_to(function_id) {
            let mut its = BTreeMap::new();
            for (file, lines) in &left {
                let ran = step.lines.get(file);
                let ran = lines
                    .iter()
                    .filter(|line| ran.is_some_and(|ran| ran.contains(line)));
                let ran: BTreeSet<u32> = ran.copied().collect();
                if !ran.is_empty() {
                    its.insert(file.clone(), ran);
                }
            }
            if its.is_empty() {
                continue;
            }
            remove(&mut left, &its);
            let lines = text_of(&its);
            let of = match &step.case {
                Some(case) => format!("in the case {case}"),
                None => "at the start".to_string(),
            };
            let why = match not_listed(&step.uses, function_id) {
                Some(what) => format!(", with a use that this function does not list ({what})"),
                None => String::new(),
            };
            out.push(format!(
                "{lines} ran only {of}{why}: add a case of this function that runs it"
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use iii_fx_coverage::Snapshot;

    use super::super::json::{Json, Obj};
    use super::super::run::{DbSeen, Plan, Second};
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
        let with = |mock: &str| {
            let case = Case {
                mocks: vec![obj(mock)],
                ..Case::default()
            };
            uses_of(Some(&case), &step(&[1]), &[], &[], &BTreeSet::new(), &[])
        };
        assert!(with(r#"{"type": "http", "response": {"status": 204}}"#).is_some());
        assert!(with(r#"{"type": "http", "response": {"status": 503}}"#).is_none());
        assert!(with(r#"{"type": "function", "response": {"error": {}}}"#).is_none());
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
        text_of(&runs.not_its(A, false))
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
        assert_eq!(text_of(&listed.not_its(A, true)), "w.ts:21-22");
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
        let its = Lines::from([("w.ts".to_string(), [10, 11, 12].into())]);
        one.run.steps[1].private = [(A.to_string(), its)].into();
        assert_eq!(open(&Runs::new(vec![one]).expect("a run")), "w.ts:20-22");
    }

    /// The start is a step too. And it can run code that is not of the function: a registration, or a
    /// helper that no case runs.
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
        // The start ran the helper, and no case did.
        assert_eq!(open(&runs(&own, &[20, 21, 22], &[a])), "");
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
        let with = |ran: &[u32]| open(&runs(&own, &start, &[(A, ran, &[])]));
        assert_eq!(with(&[10]), "");
        assert_eq!(with(&[10, 70]), "w.ts:71-76");
        assert_eq!(with(&[10, 70, 71, 72, 76]), "w.ts:73-75");
        // The case ran the closure that the start made, and not the function around it.
        assert_eq!(with(&[10, 73, 74]), "w.ts:75");
        assert_eq!(with(&[10, 72]), "");
    }

    /// `def` on line 1, and a `lambda` on line 2: only that line says that the case ran the function. The
    /// line of `def` runs at the start.
    #[test]
    fn a_line_with_a_lambda_is_one_of_the_function_around_it() {
        let mut one = run_of(&[], &[], &[]);
        let own = vec![("w.py".to_string(), 1, 3)];
        one.plan.handlers = Some([(A.to_string(), own)].into());
        one.plan.bodies = [("w.py".to_string(), [(2, 3), (2, 2)].into())].into();
        let lines =
            |ran: &[u32]| Lines::from([("w.py".to_string(), ran.iter().copied().collect())]);
        let shown = |case: Option<&str>, ran: &[u32]| Shown {
            functions: case.iter().map(|_| A.to_string()).collect(),
            case: case.map(String::from),
            lines: lines(ran),
            ..Shown::default()
        };
        one.run.steps = vec![shown(None, &[1, 2, 3]), shown(Some("`x` of w::a"), &[2])];
        let runs = Runs::new(vec![one]).expect("a run");
        assert_eq!(open(&runs), "w.py:3");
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
