// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the run with the faults adds to the one without them.
//!
//! ```text
//! the clean run     the same cases without `fails`, `during`, `before` and `down`, and not the ones
//!                   with a mock that answers with an error. The effects, the places and the grades
//!                   come from it
//! the run as it is  the cases as the file has them. It can only add: an ERROR, and lines that ran
//!                   in a step of a case with a fault
//! such a line       counts for a function that has a type for each thing that the check broke in
//!                   the run until then: a client can keep the error of a file or a server, and refuse
//!                   each next use by itself, which nobody sees
//! ```

use std::collections::{BTreeMap, BTreeSet};

use super::super::call_faults::CallFail;
use super::super::json::{Json, Obj};
use super::super::judge::{Found, Thing, covers, tried};
use super::super::mocks::{self, Destination};
use super::super::run::{Case, Flow, Lines, Step};
use super::super::shared::{self, Calls, Use};
use super::{Change, Happened, NOT_AT_THE_END};

/// What a case breaks, by its keys in the file and not by what happened in the step.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Broken {
    /// The path of the key: it can have a `*`.
    File(String),
    Connection(String, u16),
    /// The check makes a call of the function fail or wait, or a mock answers it with an error.
    Call(String),
    /// A mock answers a request of the method to the host and the port with an error. `None`: each
    /// use of the address.
    Request(String, u16, Option<String>),
    /// No type is of it: `the accept`.
    Other(String),
    /// The same for an operation that has no effect (see [`Which::has_no_effect`]), and that goes
    /// well again in the case. A line that hides nothing counts with no type.
    Ended(String),
}

/// A request of the method, as a mock sees it.
fn request(host: &str, port: u16, method: &str) -> Thing {
    Thing::Http {
        host: host.into(),
        port,
        method: method.to_uppercase(),
    }
}

impl Broken {
    /// What a mock breaks that answers with an error.
    pub(super) fn by(mock: &Obj) -> Option<Broken> {
        if !mocks::is_error(mock) {
            return None;
        }
        let text = |of: Option<&Json>| of.and_then(Json::as_str).map(String::from);
        let function = text(mock.get("function"));
        let Some(Destination { host, port }) = Destination::of(mock) else {
            return function.map(Broken::Call);
        };
        let request = mock.get("request").and_then(Json::as_obj);
        let method = text(request.and_then(|request| request.get("method")));
        // As `of_call`.
        let method = method.filter(|_| function.is_none());
        Some(Broken::Request(host, port, method))
    }

    /// A call that fails or waits. The calls to the engine of a peer are one connection.
    fn of_call(function: &str, peer: Option<&Destination>) -> Broken {
        match peer {
            Some(at) => Broken::Request(at.host.clone(), at.port, None),
            None => Broken::Call(function.into()),
        }
    }

    /// Whether the type says that a function uses it. For a file, a type of any access.
    pub(super) fn is_of(&self, effect: Option<&Obj>) -> bool {
        match self {
            Broken::Call(id) => covers(effect, &Thing::Call(id.clone())),
            Broken::Request(host, port, Some(method)) => {
                covers(effect, &request(host, *port, method))
            }
            Broken::Request(host, port, None) => covers(
                effect,
                &Thing::External {
                    protocol: "tcp".into(),
                    host: host.clone(),
                    port: *port,
                },
            ),
            Broken::File(path) => ["read", "write", "delete"].iter().any(|access| {
                let (access, path) = (access.to_string(), path.clone());
                covers(effect, &Thing::File { access, path })
            }),
            Broken::Connection(host, port) => covers(
                effect,
                &tried(&Flow {
                    host: host.clone(),
                    port: *port,
                    ..Flow::default()
                }),
            ),
            Broken::Other(_) | Broken::Ended(_) => false,
        }
    }

    /// What the function needs for its lines to count.
    fn needs(&self) -> String {
        match self {
            Broken::File(path) => format!("a type of {path}"),
            Broken::Connection(host, port) => format!("its `Connect` type for {host}:{port}"),
            Broken::Call(id) => format!("a call of `{id}`"),
            Broken::Request(host, port, None) => format!("a type of {host}:{port}"),
            Broken::Request(host, port, Some(method))
                if request(host, *port, method).unsupported_http_method() =>
            {
                format!(
                    "a line that runs without a fault: the {method} to {host}:{port} has no effect \
                     type for its HTTP method"
                )
            }
            Broken::Request(host, port, Some(method)) => {
                format!("its type of the {method} to {host}:{port}")
            }
            Broken::Other(what) | Broken::Ended(what) => {
                format!("a line that runs without a fault: no type is of {what}")
            }
        }
    }
}

impl Case {
    /// It has a key that breaks something, or that acts on the worker in the case, or a mock that
    /// answers with an error.
    pub fn breaks(&self) -> bool {
        let has_key = !self.faults.is_empty() || !self.down.is_empty();
        !self.cleaned && (has_key || self.has_error_answer())
    }

    /// A call or a request of the worker gets an error in place of an answer. A client can keep the
    /// error for the cases after it. The case has no meaning without it, so only the run as it is
    /// written has the case.
    pub fn has_error_answer(&self) -> bool {
        self.mocks.iter().any(mocks::is_error) || self.faults.calls.iter().any(CallFail::is_error)
    }

    /// The same case without these keys. It keeps its mocks (see [`Case::has_error_answer`]).
    pub fn clean(&self) -> Case {
        Case {
            faults: Default::default(),
            down: Vec::new(),
            cleaned: self.breaks(),
            left_out: self.has_error_answer(),
            ..self.clone()
        }
    }

    /// Each thing that the case breaks or changes. `ended`: see [`Happened::ended`].
    pub fn broken_things(&self, ended: &BTreeSet<usize>) -> BTreeSet<Broken> {
        let mut out = BTreeSet::new();
        for (at, which) in self.faults.all().enumerate() {
            let files = [&which.path, &which.to].into_iter().flatten();
            out.extend(files.cloned().map(Broken::File));
            if let (Some(host), Some(port)) = (&which.host, which.port) {
                out.insert(Broken::Connection(host.clone(), port));
            }
            if [&which.path, &which.to, &which.host]
                .iter()
                .all(|of| of.is_none())
            {
                out.insert(match which.has_no_effect() && ended.contains(&at) {
                    true => Broken::Ended(which.text()),
                    false => Broken::Other(which.text()),
                });
            }
        }
        let restarts = self.faults.calls.iter().filter(|call| !call.is_error());
        out.extend(restarts.map(|call| Broken::of_call(&call.function, call.peer.as_ref())));
        let waits = self.faults.waits.iter();
        out.extend(waits.map(|wait| Broken::of_call(&wait.function, wait.peer.as_ref())));
        let steps = self.faults.waits.iter().flat_map(|wait| &wait.steps);
        for step in self.faults.before.iter().chain(steps) {
            match step {
                Change::WriteFile { path, .. }
                | Change::MakeFolder { path }
                | Change::Delete { path } => {
                    out.insert(Broken::File(path.clone()));
                }
                Change::Wait { .. } | Change::Call { .. } => {}
            }
        }
        out.extend(self.services_down());
        out
    }

    fn services_down(&self) -> impl Iterator<Item = Broken> {
        self.down.iter().map(|at| {
            let (host, port) = at.rsplit_once(':').unwrap_or((at, ""));
            match port.parse() {
                Ok(port) => Broken::Connection(host.into(), port),
                Err(_) => Broken::Other(at.clone()),
            }
        })
    }
}

/// Of a thing that the check broke.
#[derive(Clone, Debug, Default)]
pub struct By {
    /// The first case that breaks it.
    pub case: String,
    /// The types that say that a function uses it, with the configuration of the run: another run can
    /// give the worker another server.
    pub types: BTreeSet<usize>,
}

impl By {
    fn of(what: &Broken, case: &str, types: &[Found]) -> By {
        let is_of = |(t, found): (usize, &Found)| what.is_of(found.effect.as_ref()).then_some(t);
        By {
            case: case.to_string(),
            types: types.iter().enumerate().filter_map(is_of).collect(),
        }
    }
}

/// A step of a case that breaks something.
#[derive(Clone, Debug, Default)]
pub struct FaultStep {
    /// The functions that the case is of.
    pub functions: Vec<String>,
    /// The ones of `functions` with a thing in the step that only the type of another one explains.
    pub not_clear: BTreeSet<String>,
    /// The ones that `during` calls in it: their lines are not of the case.
    pub called: BTreeSet<String>,
    /// The ones that the engine called at the time of these.
    pub beside: BTreeSet<String>,
    pub case: String,
    /// What the check broke in the run until the end of the step. A call that a mock answers with an
    /// error is only in the steps of its case: a worker that keeps the error, and does less in a
    /// later case, is not seen here.
    pub broken: BTreeMap<Broken, By>,
    /// The ones of `broken` that the case itself has in `down`.
    pub down: BTreeSet<Broken>,
    /// The lines that ran in the step, and with no part that did not run until its end.
    pub lines: Lines,
    /// The calls on `lines` that did not run in the step.
    pub off: Calls,
    /// What the check saw in it (see [`uses_of`](super::super::shared::uses_of)).
    pub uses: Option<Vec<Use>>,
    /// The same at the time of the ones of `called`: a type of one of them can explain it.
    pub uses_of_called: Option<Vec<Use>>,
    /// Of `lines`, the ones that ran after the last one of `called` ended.
    pub after: Lines,
}

/// What the check saw in a step, and at the time of the calls of its `during`.
pub struct Uses {
    pub step: Option<Vec<Use>>,
    pub called: Option<Vec<Use>>,
}

impl FaultStep {
    /// The line ran after the last one of `called` ended, so it did nothing before that.
    pub fn is_after(&self, file: &str, line: u32) -> bool {
        self.after
            .get(file)
            .is_some_and(|after| after.contains(&line))
    }

    /// What the function with these types and these calls does not say of the things that are
    /// broken: with nothing here, a line of the step can count for it.
    pub fn not_said(
        &self,
        types: &BTreeSet<usize>,
        calls: &BTreeSet<String>,
    ) -> Vec<(&Broken, &By)> {
        let is_said = |what: &Broken, by: &By| {
            let is_call = matches!(what, Broken::Call(id) if calls.contains(id));
            is_call || matches!(what, Broken::Ended(_)) || !by.types.is_disjoint(types)
        };
        let broken = self.broken.iter();
        broken.filter(|(what, by)| !is_said(what, by)).collect()
    }

    /// Of the services that the case has in `down`, the ones that none of these types says, each with
    /// what the function needs.
    pub fn down_with_no_type(&self, types: &BTreeSet<usize>) -> Vec<(&Broken, String)> {
        let broken = self.broken.iter();
        let down =
            broken.filter(|(what, by)| self.down.contains(what) && by.types.is_disjoint(types));
        down.map(|(what, _)| (what, what.needs())).collect()
    }
}

/// Why lines of a function that ran only in the step do not count, after the lines.
pub fn does_not_count(step: &FaultStep, not_said: &[(&Broken, &By)]) -> String {
    let (what, by) = not_said[0];
    let before = match by.case == step.case {
        true => String::new(),
        false => format!(" and after the case {}", by.case),
    };
    format!(
        "ran only with a fault that the check made (case {}){before}: to count, the function needs {}",
        step.case,
        what.needs()
    )
}

/// The same for a step of another function, with a use that this one does not list.
pub fn not_of_it(step: &FaultStep, what: &str) -> String {
    format!(
        "ran only with a fault in the case {} of {}, with a use that this function does not list \
         ({what}): add a case of this function that runs it",
        step.case,
        step.functions.join(", ")
    )
}

/// Why lines that a function of `called` can have run do not count for the one of the case.
/// `not_known`: one that can have run too, and the check does not know which lines it can run.
pub fn can_be_of_called(step: &FaultStep, not_known: Option<&String>) -> String {
    let who = match not_known {
        Some(id) => format!("`{id}`, whose code or calls the check does not know,"),
        None => format!("{}, which `during` calls there,", called_in(step)),
    };
    format!(
        "ran only in the case {}, and {who} can have run it: add a case of this function that runs it",
        step.case
    )
}

/// The same for all lines of the step: the check does not know whose the use is.
pub fn is_beside_a_use(step: &FaultStep, what: &str) -> String {
    format!(
        "ran only in the case {}, where the worker did something that this function does not list \
         ({what}) at the time of {}, and the line can have done it: add a case with no such use",
        step.case,
        called_in(step)
    )
}

fn called_in(step: &FaultStep) -> String {
    let called = step.called.iter().map(|id| format!("`{id}`"));
    called.collect::<Vec<_>>().join(", ")
}

/// What the steps of a run say of the faults.
#[derive(Clone, Debug, Default)]
pub struct Record {
    pub steps: Vec<FaultStep>,
    /// What the check broke until now.
    broken: BTreeMap<Broken, By>,
    /// The types whose line ran in a step where the check made their operation fail.
    failed: BTreeSet<usize>,
    /// The types whose line ran in another step.
    well: BTreeSet<usize>,
    /// The files that a step with a failed operation made, each with its last case: a worker can leave a file
    /// there when an operation fails, and remove it in a later step.
    pub left: BTreeMap<String, String>,
    /// Each ERROR of a case, with its functions.
    pub errors: BTreeSet<(Vec<String>, String)>,
    /// The calls of the steps where the check stopped one of the same function: `(function, called)`.
    stopped: BTreeSet<(String, String)>,
    /// The calls of the other steps.
    called: BTreeSet<(String, String)>,
}

/// Whether the type is of something that the check made fail.
fn is_of(found: &Found, happened: &Happened) -> bool {
    let files = happened.tried.iter().map(|change| Thing::File {
        access: change.access.clone(),
        path: change.path.clone(),
    });
    let calls = happened.stopped.iter().cloned().map(Thing::Call);
    let mut all = files
        .chain(happened.tried_at.iter().map(tried))
        .chain(calls);
    all.any(|thing| covers(found.effect.as_ref(), &thing))
}

/// A connection to `host:port`.
fn server(at: &str) -> Option<Thing> {
    let (host, port) = at.rsplit_once(':')?;
    Some(Thing::External {
        protocol: "tcp".into(),
        host: host.into(),
        port: port.parse().ok()?,
    })
}

impl Record {
    /// A step of the run as it is, with the types whose line ran. `case`: its name for the author. For
    /// `functions`, see [`FaultStep::functions`] and [`FaultStep::not_clear`].
    pub fn add(
        &mut self,
        (functions, not_clear): (&[String], &BTreeSet<String>),
        case: (&Case, &str),
        step: &Step,
        types: &[Found],
        active: &[usize],
        uses: Uses,
    ) {
        let (case, name) = case;
        // The client of a server can keep an error. The SDK keeps none of a call: see below.
        let requests = case.mocks.iter().filter(|mock| mocks::is_http(mock));
        let requests = requests.filter_map(Broken::by);
        for what in case
            .broken_things(&step.happened.ended)
            .into_iter()
            .chain(requests)
        {
            let by = By::of(&what, name, types);
            self.broken.entry(what).or_insert(by);
        }
        // With the server down, a client can refuse the use by itself, and nothing says it.
        let down: Vec<Thing> = case.down.iter().filter_map(|at| server(at)).collect();
        let is_down = |t: usize| {
            let effect = types[t].effect.as_ref();
            down.iter().any(|at| covers(effect, at))
        };
        for &t in active {
            // Also when it explains a change of the step: another line can have made that one, and
            // what comes after the failed operation on this line did not run.
            if is_of(&types[t], &step.happened) || is_down(t) {
                self.failed.insert(t);
            } else if step.snapshot.is_some() {
                // With no lines, each type counts as one whose line ran.
                self.well.insert(t);
            }
        }
        if !step.happened.fails.is_empty() {
            let made = step.files.iter().filter(|file| file.detail == "created");
            let made = made.map(|file| (file.path.clone(), name.to_string()));
            self.left.extend(made);
        }
        let Some(snapshot) = step.snapshot.as_ref().filter(|_| case.breaks()) else {
            return;
        };
        let mut broken = self.broken.clone();
        let calls = case.mocks.iter().filter(|mock| !mocks::is_http(mock));
        let fails = case.faults.calls.iter().filter(|call| call.is_error());
        let fails = fails.map(|call| Broken::of_call(&call.function, call.peer.as_ref()));
        for what in calls.filter_map(Broken::by).chain(fails) {
            let by = By::of(&what, name, types);
            broken.entry(what).or_insert(by);
        }
        // A part that did not run can be behind the fault, and hide its effect there.
        let whole = |(file, lines): (&String, &Vec<u32>)| {
            let total = snapshot.total.get(file).filter(|total| !total.unknown())?;
            let lines = lines
                .iter()
                .filter(|line| total.ran_in_full(**line))
                .copied();
            Some((file.clone(), lines.collect()))
        };
        self.steps.push(FaultStep {
            functions: functions.to_vec(),
            not_clear: not_clear.clone(),
            called: case.faults.called().map(String::from).collect(),
            beside: step
                .second
                .iter()
                .flat_map(|second| second.step.reached.clone())
                .collect(),
            case: name.to_string(),
            broken,
            down: case.services_down().collect(),
            lines: snapshot.last.iter().filter_map(whole).collect(),
            off: shared::off_of(step),
            uses: uses.step,
            uses_of_called: uses.called,
            after: step
                .after_second
                .iter()
                .flatten()
                .map(|(file, lines)| (file.clone(), lines.iter().copied().collect()))
                .collect(),
        });
    }

    pub fn error(&mut self, functions: &[&str], text: String) {
        let functions = functions.iter().map(|id| id.to_string()).collect();
        self.errors.insert((functions, text));
    }

    /// The call of `other` in the case of `function` got no answer: while a call of the worker waited, or
    /// after the end of the case.
    pub fn did_not_end(&mut self, function: &str, other: &str, case: &str, error: Option<&str>) {
        let why = match error {
            Some(NOT_AT_THE_END) => format!(
                "{NOT_AT_THE_END}. Its `call` has `\"wait\": false`: look at what {other} waits for"
            ),
            _ => {
                "the worker does not answer while its call waits. Make this call asynchronous, or \
                  choose another moment"
                    .into()
            }
        };
        let text =
            format!("{function}, case {case}: the second call, of {other}, did not end: {why}");
        self.error(&[function, other], text);
    }

    pub fn merge(&mut self, other: &Record) {
        self.steps.extend(other.steps.iter().cloned());
        for (path, case) in &other.left {
            self.left
                .entry(path.clone())
                .or_insert_with(|| case.clone());
        }
        self.errors.extend(other.errors.iter().cloned());
        self.stopped.extend(other.stopped.iter().cloned());
        self.called.extend(other.called.iter().cloned());
        self.failed.extend(&other.failed);
        self.well.extend(&other.well);
    }

    /// The calls of a step in which `about` ran, and the ones that the check stopped.
    pub fn add_calls(&mut self, step: &Step, about: &[String]) {
        let stopped = &step.happened.stopped;
        let made = step.calls.iter().map(|called| (called, None));
        let callers = step.called_by.iter();
        let callers = callers.map(|by| (&by.function_id, by.caller_function.as_ref()));
        let of_engine = step.engine.iter();
        let of_engine = of_engine.map(|by| (&by.function_id, by.caller_function.as_ref()));
        for (called, caller) in made.chain(callers).chain(of_engine) {
            let into = match stopped.contains(called) {
                true => &mut self.stopped,
                false => &mut self.called,
            };
            for function in about.iter().chain(caller) {
                into.insert((function.clone(), called.clone()));
            }
        }
    }

    /// The calls that the function made, or tried to make.
    pub fn calls_of(&self, function: &str) -> BTreeSet<String> {
        let calls = self.stopped.iter().chain(&self.called);
        let calls = calls.filter(|(by, _)| by == function);
        calls.map(|(_, called)| called.clone()).collect()
    }

    /// The calls of the function that the check never let go well.
    pub fn only_stopped(&self, function: &str) -> impl Iterator<Item = &String> {
        let calls = self.stopped.difference(&self.called);
        calls
            .filter(move |(by, _)| by == function)
            .map(|(_, called)| called)
    }

    /// The types that the check never let go well.
    pub fn only_failed(&self) -> BTreeSet<usize> {
        self.failed.difference(&self.well).copied().collect()
    }
}
