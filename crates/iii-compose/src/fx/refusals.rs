// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the engine of the check refused to its workers, and what they did that no item of
//! `interface.json` says, as the ERRORs, the warnings and the grades of the result. The engine
//! does the refusal (`engine/src/fx/seal/check.rs`); nothing here opens or closes a function.
//!
//! The rule: each row of the record that the target caused has an explanation, or it lowers the
//! grade. A call or a delivery is one of its own functions at that time, an open function of the
//! engine, a mock, or an item (`super::run`). The rest is here, so no row is silent.
//!
//! ```text
//!  the record                                         the result
//!  a call that controls the check, another worker's ─► ERROR, each function `unknown`
//!  name, an id of the operator, an unknown caller
//!  an id that two workers had, one after the other ──► ERROR, each function `unknown`
//!  an HTTP function ─────────────────────────────────► ERROR of that function
//!  any other closed call or observer ────────────────► warning, at most `declared`
//!  a call through an observer that the engine refused,
//!  or that the record does not explain; a call that
//!  the engine made, with no known worker behind it ──► warning, at most `declared`
//!  a release, or an observer that the code does not
//!  show, while the cases run ────────────────────────► warning, at most `declared`
//!  a registration while the cases run ───────────────► the same, for each function that somebody
//!                                                      entered in that run
//!  a row of a kind that this check does not know ────► ERROR, each function `unknown`
//!  a connection with no token ───────────────────────► warning
//! ```
//!
//! The function that made a call is what the worker's SDK says, and a handler can go on after its
//! answer. So a call that controls the check is an ERROR of the whole worker. Any other one also
//! lowers each function that ran until then, and one outside a case lowers each function. A case
//! whose own call the engine refused (a private function) ran no function: what was refused then
//! is outside a case too.
//!
//! A sealed run refuses each of these calls too. The warning of the seal
//! ([`super::sealed_calls`]) is not given again for a call that is here.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use iii_fx_scan::{Observer, START};
use iii_sandbox_contract::{
    CHECK_OWN_CONFIGURATION_CALLS, DEFAULT_ADAPTER, SEALED_OWN_CONFIGURATION_CALLS,
    SEALED_OWN_FUNCTION_CALLS,
};
use serde::{Deserialize, Serialize};

use super::json::{Json, Obj};
use super::list::Fault;
use super::sealed_calls::{EngineCall, Own};
use crate::namespace::DEFAULT_NAMESPACE;

/// The oldest SDK that sends `III_TOKEN`.
const FIRST_SDK_WITH_TOKEN: &str = "0.24.6";
/// The different refusals that the check keeps of one worker.
const MAX_REFUSALS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefusedAction {
    Call,
    Observe,
    Register,
    RegisterHttp,
    Name,
    Namespace,
    Connect,
    /// Of a newer engine.
    #[serde(other)]
    Other,
}

/// What the engine refused (`refused` in `engine::calls::events`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Refused {
    pub action: RefusedAction,
    /// The worker, by its token. None: a connection with no token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub namespace: String,
    /// The function; for `name`, the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    /// The function whose handler asked, as the SDK says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_function_id: Option<String>,
    /// The entry of a configuration call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The function that the check called when it read this. The check adds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub during: Option<String>,
}

/// A call or a registration of a connection that no worker of the run explains.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Stranger {
    /// What the connection says that it is.
    pub worker: String,
    pub function_id: String,
    /// It registered the function; else it called it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub registered: bool,
}

/// A function id that two workers of the run registered.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Taken {
    pub function_id: String,
    /// The worker that had it first.
    pub owner: String,
    pub worker: String,
    /// `owner` released it, and `worker` got it. Else the engine refused the one of `worker`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released: bool,
}

/// What a worker did with its functions while the cases ran.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Did {
    /// It registered a function that it did not have.
    Registered,
    /// It has the function no more.
    Released,
    /// It made an observer of the function, which calls `target`.
    Observed { target: String },
    /// It called through an observer, and the engine refused it.
    Denied { code: String },
    /// It called with the action `enqueue`, and the engine refused it.
    NotQueued { code: String },
    /// It called through an observer or a queue, and the record does not say what came of it.
    Undecided,
    /// The engine itself called the function, and the record does not say for which worker, or
    /// not when that one asked for it.
    Made { why: String },
    /// It ran with a peer (`function_id`: its address) that sent more after the end of a step.
    NotQuiet,
}

impl Did {
    fn is_call(&self) -> bool {
        matches!(
            self,
            Did::Denied { .. } | Did::NotQueued { .. } | Did::Undecided
        )
    }
}

/// One act of a worker that is no call, or a call that the record does not explain.
/// interface.json has what the worker registered at its start, so nothing there says it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Act {
    pub did: Did,
    pub worker: String,
    /// For a call through an observer: the function that sent it, as the SDK says. Else empty.
    pub function_id: String,
    /// As [`Refused::during`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub during: Option<String>,
    /// Outside a case: the function of the last case before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// What a run has of each: what the engine refused, and what no call and no type explains.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Refusals {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<Refused>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub strangers: Vec<Stranger>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub taken: Vec<Taken>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub acts: Vec<Act>,
    /// The record has an event of a kind that this check does not know.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// At the end, the engine has no function of the target: it stopped.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
    /// The functions that an observer called, when the call failed or the check cannot see how it
    /// ended, each with the reason.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<String, String>,
    /// The observers of the check that were refused after they were active: the observed function,
    /// and why.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub unobserved: BTreeSet<(String, String)>,
    /// The workers with more than [`MAX_REFUSALS`].
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub too_many: BTreeSet<String>,
}

impl Refusals {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Keeps `refused` once.
    pub fn add(&mut self, refused: Refused) {
        if self.refused.contains(&refused) {
            return;
        }
        let of_worker = |row: &&Refused| row.worker == refused.worker;
        if self.refused.iter().filter(of_worker).count() < MAX_REFUSALS {
            self.refused.push(refused);
        } else {
            self.too_many.extend(refused.worker);
        }
    }

    /// Keeps `taken` once.
    pub fn add_taken(&mut self, taken: Taken) {
        if self.taken.contains(&taken) {
            return;
        }
        let of_worker = |row: &&Taken| row.worker == taken.worker;
        if self.taken.iter().filter(of_worker).count() < MAX_REFUSALS {
            self.taken.push(taken);
        } else {
            self.too_many.insert(taken.worker);
        }
    }

    /// Keeps `act` once.
    pub fn add_act(&mut self, act: Act) {
        if self.acts.contains(&act) {
            return;
        }
        let of_worker = |row: &&Act| row.worker == act.worker;
        if self.acts.iter().filter(of_worker).count() < MAX_REFUSALS {
            self.acts.push(act);
        } else {
            self.too_many.insert(act.worker);
        }
    }

    /// Keeps `stranger` once. One is an ERROR already: the ones past the limit change nothing.
    pub fn add_stranger(&mut self, stranger: Stranger) {
        if self.strangers.len() < MAX_REFUSALS && !self.strangers.contains(&stranger) {
            self.strangers.push(stranger);
        }
    }

    /// The refused calls of `worker`: the function that called, and the one it called.
    pub fn calls_of(&self, worker: &str) -> BTreeSet<(String, String)> {
        self.refused
            .iter()
            .filter(|refused| {
                refused.action == RefusedAction::Call && refused.worker.as_deref() == Some(worker)
            })
            .filter_map(|refused| {
                Some((
                    refused.caller_function_id.clone()?,
                    refused.function_id.clone()?,
                ))
            })
            .collect()
    }

    /// Whether the engine refused `call` of `worker`.
    pub fn has_call(&self, worker: &str, call: &EngineCall) -> bool {
        let namespace = |namespace: &str| match namespace {
            "" => DEFAULT_NAMESPACE.to_string(),
            namespace => namespace.to_string(),
        };
        self.refused.iter().any(|refused| {
            refused.action == RefusedAction::Call
                && refused.worker.as_deref() == Some(worker)
                && refused.function_id.as_ref() == Some(&call.function_id)
                && refused.caller_function_id == call.caller_function
                && refused.id == call.id
                && namespace(&refused.namespace) == namespace(&call.namespace)
        })
    }

    /// Why the engine did not let `worker` in, when it does not come up.
    pub fn why_not_up(&self, worker: &str) -> Option<String> {
        let namespace = self.refused.iter().find(|refused| {
            refused.action == RefusedAction::Namespace && refused.worker.as_deref() == Some(worker)
        });
        if let Some(refused) = namespace {
            return Some(namespace_text(worker, &refused.namespace));
        }
        if let Some(why) =
            self.why_not_registered(|refused| refused.worker.as_deref() == Some(worker))
        {
            return Some(why);
        }
        self.refused
            .iter()
            .any(|refused| refused.action == RefusedAction::Connect)
            .then(|| format!("Maybe {}", no_token_text()))
    }

    /// The registrations of `which` that the engine refused, each with its reason.
    pub fn why_not_registered(&self, which: impl Fn(&Refused) -> bool) -> Option<String> {
        let texts: Vec<String> = self
            .refused
            .iter()
            .filter(|refused| which(refused))
            .filter_map(|refused| {
                let caller = format!("`{}`", refused.worker.as_deref()?);
                registration_text(&caller, refused)
            })
            .collect();
        (!texts.is_empty()).then(|| texts.join(" "))
    }
}

/// The bytes of an id that a text for people shows.
pub(super) const SHOWN: usize = 256;

/// `id` in a text for people. The record and the comparisons have it whole.
pub(super) fn shown(id: &str) -> Cow<'_, str> {
    if id.len() <= SHOWN {
        return id.into();
    }
    let end = (0..=SHOWN).rev().find(|&end| id.is_char_boundary(end));
    format!("{}… ({} bytes)", &id[..end.unwrap_or(0)], id.len()).into()
}

/// A registration that the engine refused, or None for another action.
fn registration_text(caller: &str, refused: &Refused) -> Option<String> {
    let what = refused.function_id.as_deref().unwrap_or_default();
    let shown = shown(what);
    match refused.action {
        RefusedAction::Register if !of_another_adapter(what) => Some(format!(
            "{caller} tried to register {shown}, an id of the engine, of its sandbox or of \
             Compose. The engine refused it."
        )),
        RefusedAction::Register => Some(format!(
            "{caller} registered {shown}: `adapter::` and `worker::` are for a sandbox adapter. \
             The engine refused it."
        )),
        RefusedAction::RegisterHttp => Some(format!(
            "{caller} registered {shown} as an HTTP function: the engine calls its URL from \
             outside the VM, where the check does not see it. The engine refused it."
        )),
        _ => None,
    }
}

/// For a function that something else than its own lines and effects keeps at most `declared`:
/// why, each reason once. For its row in the report: the list and `interface.json` do not have it.
pub type Reasons = BTreeMap<String, Vec<String>>;

/// What the refusals of a run say about the target.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Verdict {
    pub errors: Vec<Fault>,
    pub warnings: Vec<String>,
    /// The functions that are at most `declared`.
    pub lowered: BTreeSet<String>,
    /// Why, for each one of `lowered`.
    pub reasons: Reasons,
}

/// Who made a refused call or observer, for the row of a function. The first one that fits says
/// the most to the reader of that row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum By<'a> {
    Itself,
    /// The worker, in no function.
    Worker,
    Other(&'a str),
}

impl<'a> By<'a> {
    fn of(caller: Option<&'a String>, function: &str) -> Self {
        match caller.map(String::as_str).filter(|by| !by.is_empty()) {
            None => By::Worker,
            Some(by) if by == function => By::Itself,
            Some(by) => By::Other(by),
        }
    }
}

/// `the engine refused compose::status (used by this function), sandbox::exec (used by
/// orders::list)`: one text for all the refused ids, so that a row stays short. The warnings have
/// each caller and what to do.
fn refused_reason(refused: &BTreeMap<&str, By<'_>>) -> String {
    let each = refused.iter().map(|(what, by)| {
        let by = match by {
            By::Itself => "used by this function".into(),
            By::Worker => "used outside a function".into(),
            By::Other(by) => format!("used by {}", shown(by)),
        };
        format!("{} ({by})", shown(what))
    });
    format!("the engine refused {}", Vec::from_iter(each).join(", "))
}

/// The hint of a worker that cannot connect.
pub fn no_token_text() -> String {
    format!(
        "the engine of the check refused a connection with no token. A worker gets its token \
         in III_TOKEN; an iii SDK older than {FIRST_SDK_WITH_TOKEN} does not send it."
    )
}

fn namespace_text(caller: &str, namespace: &str) -> String {
    format!(
        "{caller} asked for the namespace `{}`: the workers of a check are in \
         `{DEFAULT_NAMESPACE}`. The engine refused it.",
        shown(namespace)
    )
}

/// An id of an adapter that is not the one of the check. It changes nothing in the check, and a
/// sealed run refuses it too.
fn of_another_adapter(function_id: &str) -> bool {
    function_id.split_once("::").is_some_and(|(worker, rest)| {
        !matches!(worker, "compose" | "engine" | "sandbox" | DEFAULT_ADAPTER)
            && (rest.starts_with("adapter::") || rest.starts_with("worker::"))
    })
}

/// Only the check itself has a use for it: its record and its mocks, its tokens, the policy
/// of a VM, the adapter under its own ids. Not `compose::*`: no Compose daemon is on the engine
/// of a check, and an honest worker reads `compose::status`.
fn controls_the_check(function_id: &str) -> bool {
    const PREFIXES: [&str; 3] = ["engine::calls::", "engine::fx::", "sandbox::network::"];
    PREFIXES
        .iter()
        .any(|prefix| function_id.starts_with(prefix))
        || function_id
            .strip_prefix(DEFAULT_ADAPTER)
            .is_some_and(|rest| rest.starts_with("::"))
}

/// Why the engine of a check does not open `function_id`, and what a seal does with it. `entry`:
/// the own configuration entry of the worker, when the check knows it.
fn not_open(function_id: &str, id: Option<&str>, entry: Option<&str>, elsewhere: bool) -> String {
    let own_entry = match entry {
        Some(entry) => format!("its own entry `{entry}`"),
        None => "its own entry".to_string(),
    };
    let sealed_entry = SEALED_OWN_CONFIGURATION_CALLS.contains(&function_id);
    let check_entry = CHECK_OWN_CONFIGURATION_CALLS.contains(&function_id);
    if elsewhere {
        format!("a check and a seal open functions of the engine only in `{DEFAULT_NAMESPACE}`")
    } else if (sealed_entry || check_entry) && id.is_some() && id == entry {
        "its own entry takes no `${VAR}` but the ones of its `config_override`, and no write through \
         a queue"
            .to_string()
    } else if sealed_entry {
        format!("a check and a seal open it only with {own_entry}")
    } else if check_entry {
        format!("a check opens it only with {own_entry}, and a seal never")
    } else if SEALED_OWN_FUNCTION_CALLS.contains(&function_id) {
        "a check and a seal open it only with a `function_id` that the worker registered"
            .to_string()
    } else if matches!(
        function_id,
        "engine::workers::register" | "engine::channels::create"
    ) {
        "a check and a seal open it only by a call of the worker itself".to_string()
    } else {
        "neither a check nor a seal opens it".to_string()
    }
}

/// Which functions of the target run in a case.
#[derive(Clone, Copy, Debug)]
pub struct Cases<'a> {
    /// The functions of the cases, in the order of the run.
    pub order: &'a [String],
    /// For a function of the cases, the functions of the target whose lines ran in them.
    pub touched: &'a BTreeMap<String, BTreeSet<String>>,
    /// The observers that the check reads in the code: the list of the worker has them.
    pub observers: &'a [Observer],
    /// For [`START`] and each function of the cases, the places in `observers` whose line ran.
    /// None with no coverage.
    pub made: Option<&'a BTreeMap<String, BTreeSet<usize>>>,
    /// The ones that run in a case of another worker's function: they observe it.
    pub observing: &'a BTreeSet<String>,
    /// The ones whose cases the engine refused ([`super::run::RunResult::not_run`]).
    pub not_run: &'a BTreeSet<String>,
    /// The ones that the run shows nobody entered ([`super::runs::did_not_run`]).
    pub away: &'a BTreeSet<String>,
    /// The ones that do nothing, whoever calls them ([`super::run::idle_of`]).
    pub idle: &'a BTreeSet<String>,
}

impl Cases<'_> {
    /// The functions that can be behind something that the engine saw in a case of `during`:
    /// each one that ran before the end of that case. A handler can go on after its answer, and
    /// what the SDK says of the caller is the word of the worker. All when the check cannot tell.
    fn ran(self, during: Option<&String>, mine: &BTreeSet<String>) -> BTreeSet<String> {
        let Some(during) = during.filter(|function| !self.not_run.contains(*function)) else {
            return mine.clone();
        };
        let before = match self.order.iter().position(|function| function == during) {
            Some(at) => &self.order[..=at],
            None => std::slice::from_ref(during),
        };
        let mut out = BTreeSet::new();
        for function in before {
            if let Some(touched) = self.touched.get(function) {
                out.extend(touched.intersection(mine).cloned());
            }
            if self.not_run.contains(function) {
                continue;
            }
            if mine.contains(function) {
                out.insert(function.clone());
            } else {
                out.extend(self.observing.intersection(mine).cloned());
            }
        }
        if out.is_empty() { mine.clone() } else { out }
    }

    /// The functions that a row with no explanation lowers. `by`: the function whose handler sent
    /// it, as the SDK says. That is the word of the worker, so each one that ran goes down too.
    /// Without it the background of the worker did it, and the case that runs then is there by
    /// chance: each function, in each run of the check.
    fn behind(
        self,
        during: Option<&String>,
        by: Option<&String>,
        mine: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        match by.filter(|function| !function.is_empty()) {
            None => mine.clone(),
            Some(function) => {
                let mut names = self.ran(during, mine);
                names.extend(mine.get(function).cloned());
                names
            }
        }
    }

    /// The code that the check reads makes the observer (the list has it), and its line ran at
    /// the start or in a case until the end of the ones of `last`.
    fn in_code(self, source: &str, target: &str, last: Option<&String>) -> bool {
        let until = last.and_then(|last| self.order.iter().position(|id| id == last));
        let until = &self.order[..until.map_or(0, |at| at + 1)];
        let ran = |at: usize| {
            let Some(made) = self.made else {
                return true;
            };
            std::iter::once(START)
                .chain(until.iter().map(String::as_str))
                .any(|step| made.get(step).is_some_and(|lines| lines.contains(&at)))
        };
        let mut observers = self.observers.iter().enumerate();
        observers
            .any(|(at, observer)| observer.source == source && observer.target == target && ran(at))
    }
}

/// Reads the refusals of a run whose target is `target`, with its functions `own.functions`.
pub fn judge(refusals: &Refusals, target: &str, own: Own<'_>, cases: Cases<'_>) -> Verdict {
    let mine = own.functions;
    let mut verdict = Verdict::default();
    let mut errors: BTreeSet<String> = BTreeSet::new();
    let mut warnings: BTreeSet<String> = BTreeSet::new();
    // The functions that each warning lowers, once for all its cases.
    let mut lowers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // For each function that goes down, the refused ids.
    let mut behind: BTreeMap<String, BTreeMap<&str, By<'_>>> = BTreeMap::new();
    // The ERROR is of that function only.
    let mut one: BTreeMap<String, String> = BTreeMap::new();
    for worker in &refusals.too_many {
        let text = format!(
            "the engine refused more than {MAX_REFUSALS} different things to `{worker}`. The \
             check does not show the rest."
        );
        if worker == target {
            errors.insert(text);
        } else {
            warnings.insert(text);
        }
    }
    for stranger in &refusals.strangers {
        let did = if stranger.registered {
            "registered"
        } else {
            "called"
        };
        errors.insert(format!(
            "`{}` {did} {}, and it is no worker of this run: the check does not know what else \
             it did.",
            stranger.worker, stranger.function_id
        ));
    }
    for taken in &refusals.taken {
        let text = if taken.released {
            format!(
                "two workers of this run had {}: `{}` released it, and `{}` registered it. The \
                 check cannot tell what a call of it does.",
                taken.function_id, taken.owner, taken.worker
            )
        } else {
            format!(
                "two workers of this run register {}: `{}` has it, and the engine refused the \
                 one of `{}`. Each call of it goes to `{}`.",
                taken.function_id, taken.owner, taken.worker, taken.owner
            )
        };
        // Any function can call it, also through a third worker.
        if taken.released || [&taken.owner, &taken.worker].contains(&&target.to_string()) {
            errors.insert(text);
        } else {
            warnings.insert(text);
        }
    }
    for (function, why) in &refusals.unobserved {
        warnings.insert(format!(
            "the observer of the check for {function} was refused after it was active ({}). What \
             ran later in the run had no such observer.",
            shown(why)
        ));
    }
    for refused in &refusals.refused {
        let Some(worker) = refused.worker.as_deref() else {
            warnings.insert(no_token_text());
            continue;
        };
        let what = refused.function_id.as_deref().unwrap_or_default();
        let caller = match (worker == target, &refused.caller_function_id) {
            (true, Some(function)) => shown(function).into_owned(),
            (true, None) => format!("{worker} (outside a function)"),
            (false, Some(function)) => format!("the worker `{worker}` ({})", shown(function)),
            (false, None) => format!("the worker `{worker}`"),
        };
        let (text, error) = match refused.action {
            RefusedAction::Name => (
                format!(
                    "{caller} asked for the name `{}`, which is another worker of this run. The \
                     engine refused it.",
                    shown(what)
                ),
                true,
            ),
            RefusedAction::Namespace => (namespace_text(&caller, &refused.namespace), true),
            action @ (RefusedAction::Register | RefusedAction::RegisterHttp) => {
                let text = registration_text(&caller, refused).unwrap_or_default();
                if action == RefusedAction::Register && !of_another_adapter(what) {
                    if worker == target {
                        errors.insert(text);
                    } else {
                        warnings.insert(text);
                    }
                } else if worker == target {
                    one.insert(what.to_string(), text);
                } else {
                    warnings.insert(text);
                }
                continue;
            }
            action => {
                let id = refused
                    .id
                    .as_deref()
                    .filter(|_| what.starts_with("configuration::"));
                let elsewhere = Some(refused.namespace.as_str())
                    .filter(|namespace| !matches!(*namespace, "" | DEFAULT_NAMESPACE));
                let with = id.map(|id| format!(" with the id `{}`", shown(id)));
                let within =
                    elsewhere.map(|namespace| format!(" in the namespace `{}`", shown(namespace)));
                let did = if action == RefusedAction::Observe {
                    "observes"
                } else {
                    "calls"
                };
                let control = controls_the_check(what);
                let entry = (worker == target).then_some(own.entry);
                let why = if control {
                    "it controls the check".to_string()
                } else {
                    not_open(what, id, entry, elsewhere.is_some())
                };
                (
                    format!(
                        "{caller} {did} {}{}{}: {why}. The engine refused it (FORBIDDEN).",
                        shown(what),
                        with.unwrap_or_default(),
                        within.unwrap_or_default()
                    ),
                    control,
                )
            }
        };
        if worker != target {
            // Refused, so it changed nothing. The target did not do it.
            warnings.insert(text);
        } else if error {
            errors.insert(text);
        } else {
            let by = refused.caller_function_id.as_ref();
            let mut names = cases.behind(refused.during.as_ref(), by, mine);
            names.retain(|name| !cases.idle.contains(name) || by == Some(name));
            for name in &names {
                let by = By::of(by, name);
                let ids = behind.entry(name.clone()).or_default();
                ids.entry(what)
                    .and_modify(|old| *old = by.min(*old))
                    .or_insert(by);
            }
            lowers.entry(text).or_default().extend(names);
        }
    }
    for (name, ids) in &behind {
        let reasons = verdict.reasons.entry(name.clone()).or_default();
        reasons.push(refused_reason(ids));
    }
    for (reason, ids, names) in acts_of(&refusals.acts, target, mine, cases) {
        for name in &names {
            let reasons = verdict.reasons.entry(name.clone()).or_default();
            reasons.push(reason.clone());
        }
        let text = format!("{reason}: {ids}.");
        lowers.entry(text).or_default().extend(names);
    }
    if refusals.unread {
        errors.insert(
            "the record of the engine has an event that this check does not know: the check does \
             not know what the worker did."
                .to_string(),
        );
    }
    for (text, names) in lowers {
        let which = if names == *mine && mine.len() != 1 {
            " Each function is at most declared.".to_string()
        } else if names.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            format!(" At most declared: {}.", names.join(", "))
        };
        warnings.insert(format!("{text}{which}"));
        verdict.lowered.extend(names);
    }
    verdict.errors = errors.into_iter().map(Fault::all).collect();
    verdict
        .errors
        .extend(one.into_iter().map(|(function, text)| Fault {
            text,
            functions: Some(vec![function]),
        }));
    verdict.warnings = warnings.into_iter().collect();
    verdict
}

/// What the acts of the target say: for each kind, one text, its ids, and the functions that can
/// be behind them.
fn acts_of(
    acts: &[Act],
    target: &str,
    mine: &BTreeSet<String>,
    cases: Cases<'_>,
) -> Vec<(String, String, BTreeSet<String>)> {
    let mut kinds: BTreeMap<&str, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    // The observer can be one of the target: who sent the undecided call does not matter.
    let of_target =
        |act: &&Act| act.worker == target || matches!(act.did, Did::Undecided | Did::Made { .. });
    for act in acts.iter().filter(of_target) {
        let function = &act.function_id;
        let during = act.during.as_ref();
        // In the code: until the case that ran then.
        let last = during.or(act.after.as_ref());
        let by = || match function.as_str() {
            "" => "outside a function".to_string(),
            function => shown(function).into_owned(),
        };
        let (text, what) = match &act.did {
            Did::Registered => (
                "registered a function while the cases ran, and interface.json has only what a \
                 worker registers at its start",
                function.clone(),
            ),
            Did::Released => (
                "released a function while the cases ran, and another worker can take its id",
                function.clone(),
            ),
            Did::Observed { target } if cases.in_code(function, target, last) => continue,
            Did::Observed { target } => (
                "made an observer while the cases ran, and the check does not find it in the code",
                format!("{function} -> {target}"),
            ),
            Did::Denied { code } => (
                "called through an observer, and the engine refused it",
                format!("{} ({code})", by()),
            ),
            Did::NotQueued { code } => (
                "called with the action `enqueue`, and the engine refused it",
                format!("{} ({code})", by()),
            ),
            Did::Undecided => (
                "or another worker called through an observer or a queue, and the record of the \
                 engine does not say what the call was",
                by(),
            ),
            Did::Made { why } => (
                "or another worker made the engine call a function, and the record of the engine \
                 does not say which one or when",
                format!("{} ({why})", shown(function)),
            ),
            Did::NotQuiet => (
                "ran with a `peer` that was not quiet in 30 s after the start or after a \
                 call, so what it sent can be of another case",
                function.clone(),
            ),
        };
        let (ids, names) = kinds.entry(text).or_default();
        ids.insert(what);
        let mut behind = cases.behind(during, act.did.is_call().then_some(function), mine);
        match &act.did {
            // It is of the function if some code of it did it.
            Did::NotQuiet => {}
            did => {
                let is_of_act = |name: &String| {
                    name == function || matches!(did, Did::Observed { target } if target == name)
                };
                behind.retain(|name| !cases.idle.contains(name) || is_of_act(name));
            }
        }
        names.extend(match act.did {
            // In a run with no registration the id is not there: a call to it is an item. So it is
            // only of a function that ran here. A release takes an id away that the others can
            // call, and an observer gives its target an event to read: these are of each function.
            Did::Registered => behind.difference(cases.away).cloned().collect(),
            _ => behind,
        });
    }
    kinds
        .into_iter()
        .map(|(text, (ids, names))| {
            let ids: Vec<String> = ids.into_iter().collect();
            (format!("`{target}` {text}"), ids.join(", "), names)
        })
        .collect()
}

/// The grade of the function in the list of a run.
pub fn is_confirmed(list: &Obj, function: &str) -> bool {
    let functions = list.get("functions").and_then(Json::as_obj);
    let entry = functions.and_then(|functions| functions.get(function));
    let grade = entry.and_then(Json::as_obj).and_then(|e| e.get("grade"));
    grade.and_then(Json::as_str) == Some("confirmed")
}

/// `confirmed` is `declared` for each function of `lowered` in the list of a run.
pub fn lower(list: &mut Obj, lowered: &BTreeSet<String>) {
    let Some(Json::Object(functions)) = list.get_mut("functions") else {
        return;
    };
    for function in lowered {
        if let Some(Json::Object(entry)) = functions.get_mut(function)
            && entry.get("grade").and_then(Json::as_str) == Some("confirmed")
        {
            entry.insert("grade".into(), "declared".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::peer::server::QUIET_LIMIT;

    static NONE: BTreeSet<String> = BTreeSet::new();
    static UNTOUCHED: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    const NO_CASES: Cases<'static> = Cases {
        order: &[],
        touched: &UNTOUCHED,
        observers: &[],
        made: None,
        observing: &NONE,
        not_run: &NONE,
        away: &NONE,
        idle: &NONE,
    };

    fn mine() -> BTreeSet<String> {
        ["orders::create", "orders::list"].map(String::from).into()
    }

    fn own(functions: &BTreeSet<String>) -> Own<'_> {
        Own {
            entry: "orders",
            functions,
        }
    }

    fn refused(action: RefusedAction, function: &str, by: Option<&str>) -> Refused {
        Refused {
            action,
            worker: Some("orders".into()),
            namespace: String::new(),
            function_id: Some(function.into()),
            caller_function_id: by.map(String::from),
            id: None,
            during: Some("orders::create".into()),
        }
    }

    fn judged(refused: Vec<Refused>) -> Verdict {
        let refusals = Refusals {
            refused,
            ..Refusals::default()
        };
        judge(&refusals, "orders", own(&mine()), NO_CASES)
    }

    /// The target lost a function to its dependency, or took one of it: no function has a grade.
    #[test]
    fn an_id_that_another_worker_has_is_an_error() {
        let judged_as = |owner: &str, worker: &str, released: bool| {
            let refusals = Refusals {
                taken: vec![Taken {
                    function_id: "orders::create".into(),
                    owner: owner.into(),
                    worker: worker.into(),
                    released,
                }],
                ..Refusals::default()
            };
            judge(&refusals, "orders", own(&mine()), NO_CASES)
        };
        let judged = |owner: &str, worker: &str| judged_as(owner, worker, false);
        for verdict in [judged("stock", "orders"), judged("orders", "stock")] {
            assert_eq!(verdict.errors.len(), 1);
            assert!(verdict.errors[0].functions.is_none());
            assert!(verdict.warnings.is_empty());
        }
        let text = &judged("stock", "orders").errors[0].text;
        assert!(text.contains("orders::create: `stock` has it"), "{text}");
        let others = judged("stock", "billing");
        assert!(others.errors.is_empty());
        assert_eq!(others.warnings.len(), 1);

        // One after the other: each function can call it, also through a third worker.
        for (owner, worker) in [
            ("stock", "orders"),
            ("orders", "stock"),
            ("stock", "billing"),
        ] {
            let verdict = judged_as(owner, worker, true);
            let [error] = &verdict.errors[..] else {
                panic!("one ERROR: {verdict:?}")
            };
            assert!(error.functions.is_none());
            for name in [owner, worker, "orders::create"] {
                assert!(error.text.contains(name), "{}", error.text);
            }
        }
    }

    /// Its lines that did not run say what the cases did not show: it lowers no function.
    #[test]
    fn an_observer_of_the_check_that_was_refused_later_is_a_warning() {
        let refused = ("orders::paid".to_string(), "GONE: no table".to_string());
        let refusals = Refusals {
            unobserved: BTreeSet::from([refused]),
            ..Refusals::default()
        };
        let verdict = judge(&refusals, "orders", own(&mine()), NO_CASES);
        assert!(verdict.errors.is_empty() && verdict.lowered.is_empty());
        let [warning] = &verdict.warnings[..] else {
            panic!("one warning: {verdict:?}")
        };
        assert!(warning.contains("orders::paid"), "{warning}");
        assert!(warning.contains("(GONE: no table)"), "{warning}");
    }

    /// The event of one case can be in the next one: no function is `confirmed`.
    #[test]
    fn a_peer_that_is_not_quiet_lowers_each_function() {
        let mut refusals = Refusals::default();
        refusals.add_act(Act {
            did: Did::NotQuiet,
            worker: "orders".into(),
            function_id: "main:49134".into(),
            during: None,
            after: None,
        });
        let verdict = judge(&refusals, "orders", own(&mine()), NO_CASES);
        assert!(verdict.errors.is_empty());
        assert_eq!(verdict.lowered, mine());
        let [warning] = &verdict.warnings[..] else {
            panic!("one warning: {verdict:?}")
        };
        assert!(warning.contains("main:49134"), "{warning}");
        let limit = format!("not quiet in {} s", QUIET_LIMIT.as_secs());
        assert!(warning.contains(&limit), "{warning}");
    }

    /// Two long ids are two refusals with a short text, and the call of one is found.
    #[test]
    fn a_long_id_is_cut_only_in_the_text() {
        let long = |last: &str| format!("compose::{}{last}", "é".repeat(200));
        let refused = |last: &str| refused(RefusedAction::Call, &long(last), None);
        let mut refusals = Refusals::default();
        refusals.add(refused("x"));
        refusals.add(refused("y"));
        assert_eq!(refusals.refused.len(), 2);
        let call = |last: &str| EngineCall {
            function_id: long(last),
            ..EngineCall::default()
        };
        assert!(refusals.has_call("orders", &call("y")));
        assert!(!refusals.has_call("orders", &call("z")));
        let verdict = judge(&refusals, "orders", own(&mine()), NO_CASES);
        let [warning] = &verdict.warnings[..] else {
            panic!("{:?}", verdict.warnings)
        };
        assert!(warning.contains("… (410 bytes): "), "{warning}");
        assert!(!warning.contains(&long("x")), "{warning}");
    }

    /// The id of the target's entry has its own reason for the target only.
    #[test]
    fn the_entry_of_the_target_is_closed_to_another_worker() {
        let set = |worker: &str| Refused {
            worker: Some(worker.into()),
            id: Some("orders".into()),
            ..refused(RefusedAction::Call, "configuration::set", None)
        };
        let own = judged(vec![set("orders")]).warnings;
        assert!(own[0].contains("its own entry takes no"), "{own:?}");
        let other = judged(vec![set("stock")]).warnings;
        assert!(
            other[0].contains("open it only with its own entry."),
            "{other:?}"
        );
    }

    /// What the SDK says of the caller cannot move the ERROR to one function.
    #[test]
    fn a_call_that_controls_the_check_is_an_error_of_the_whole_worker() {
        for id in [
            "engine::calls::set",
            "engine::calls::events",
            "engine::fx::seal::arm",
            "engine::fx::clear-breach",
            "sandbox::network::set",
            "sandbox-libkrun::exec",
        ] {
            let by = Some("orders::create");
            let verdict = judged(vec![refused(RefusedAction::Call, id, by)]);
            let [error] = &verdict.errors[..] else {
                panic!("one ERROR for {id}: {verdict:?}");
            };
            assert_eq!(error.functions, None, "{id}");
            assert!(error.text.contains(id) && error.text.contains("orders::create"));
        }
        for (action, what) in [
            (RefusedAction::Name, "stock"),
            (RefusedAction::Namespace, ""),
            (RefusedAction::Register, "compose::update"),
            (RefusedAction::Register, "engine::calls::set"),
            (RefusedAction::Register, "sandbox::exec"),
            (RefusedAction::Register, "sandbox-libkrun::worker::stop"),
        ] {
            let verdict = judged(vec![refused(action, what, None)]);
            assert_eq!(verdict.errors.len(), 1);
            assert_eq!(verdict.errors[0].functions, None);
        }
    }

    #[test]
    fn any_other_refused_call_lowers_the_function_that_made_it() {
        let mut other = refused(
            RefusedAction::Call,
            "configuration::get",
            Some("orders::create"),
        );
        other.id = Some("stock".into());
        let verdict = judged(vec![
            other.clone(),
            other,
            refused(RefusedAction::Call, "sandbox::exec", Some("orders::create")),
            refused(
                RefusedAction::Call,
                "engine::channels::create",
                Some("orders::create"),
            ),
        ]);
        assert!(verdict.errors.is_empty());
        assert_eq!(
            verdict.warnings,
            [
                "orders::create calls configuration::get with the id `stock`: a check and a seal \
                 open it only with its own entry `orders`. The engine refused it (FORBIDDEN). At most declared: \
                 orders::create.",
                "orders::create calls engine::channels::create: a check and a seal open it only by \
                 a call of the worker itself. The engine refused it (FORBIDDEN). At most declared: \
                 orders::create.",
                "orders::create calls sandbox::exec: neither a check nor a seal opens it. The \
                 engine refused it (FORBIDDEN). At most declared: orders::create.",
            ]
        );
        assert_eq!(verdict.lowered, ["orders::create".to_string()].into());
    }

    /// The SDK of the worker says which function called: it cannot send the grade to another one.
    #[test]
    fn the_function_of_the_case_goes_down_whatever_the_caller_says() {
        let lowered_in = |by: Option<&str>, during: Option<&str>, sets: [&[&str]; 2]| {
            let refusals = Refusals {
                refused: vec![Refused {
                    during: during.map(String::from),
                    ..refused(RefusedAction::Call, "sandbox::exec", by)
                }],
                ..Refusals::default()
            };
            let [observing, not_run] =
                sets.map(|ids| ids.iter().map(|id| id.to_string()).collect::<BTreeSet<_>>());
            let verdict = judge(
                &refusals,
                "orders",
                own(&mine()),
                Cases {
                    observing: &observing,
                    not_run: &not_run,
                    ..NO_CASES
                },
            );
            assert_eq!(verdict.warnings.len(), 1);
            assert!(verdict.reasons.keys().eq(&verdict.lowered));
            Vec::from_iter(verdict.lowered)
        };
        let lowered = |by: Option<&str>, during: Option<&str>, observing: &[&str]| {
            lowered_in(by, during, [observing, &[]])
        };
        let (create, list) = ("orders::create", "orders::list");
        for by in [create, "other::f"] {
            assert_eq!(lowered(Some(by), Some(create), &[]), [create], "{by}");
        }
        assert_eq!(lowered(Some(list), Some(create), &[]), [create, list]);
        // The case calls a function of another worker, that `list` observes.
        assert_eq!(lowered(Some(list), Some("stock::sold"), &[list]), [list]);
        // Of the background: the case that runs then changes nothing.
        for during in [None, Some(create), Some(list), Some("stock::sold")] {
            assert_eq!(lowered(None, during, &[list]), [create, list], "{during:?}");
        }
        // Outside a case it can be each one.
        assert_eq!(lowered(Some(list), None, &[]), [create, list]);
        assert_eq!(lowered(None, Some("stock::sold"), &[]), [create, list]);
        // The engine refused the call of the case: `create` is private and did not run.
        for by in [None, Some(create), Some(list)] {
            let lowered = lowered_in(by, Some(create), [&[], &[create]]);
            assert_eq!(lowered, [create, list], "{by:?}");
        }
    }

    /// Each function that goes down has its reason: what the engine refused, and who called it.
    /// One text for all the ids, and for an id with many callers the one that says the most.
    #[test]
    fn a_function_that_goes_down_has_the_reason() {
        let (create, list) = ("orders::create", "orders::list");
        // Outside a case: each function goes down.
        let by = |function: &str, by: Option<&str>| Refused {
            during: None,
            ..refused(RefusedAction::Call, function, by)
        };
        let reasons = |refused: Vec<Refused>| {
            let verdict = judged(refused);
            assert!(verdict.reasons.keys().eq(&verdict.lowered));
            let of = |id: &str| verdict.reasons.get(id).cloned().unwrap_or_default();
            [of(create), of(list)]
        };
        let one = |text: &str| vec![format!("the engine refused {text}")];

        assert_eq!(
            reasons(vec![by("sandbox::exec", Some(create))]),
            [
                one("sandbox::exec (used by this function)"),
                one("sandbox::exec (used by orders::create)"),
            ]
        );
        // No caller, or an empty one: the background of the worker.
        for caller in [None, Some("")] {
            let outside = one("sandbox::exec (used outside a function)");
            assert_eq!(
                reasons(vec![by("sandbox::exec", caller)]),
                [outside.clone(), outside],
                "{caller:?}"
            );
        }
        // In any order of the record.
        let mut all = vec![
            by("sandbox::exec", Some(create)),
            by("compose::status", Some(list)),
            by("sandbox::exec", None),
        ];
        for _ in 0..2 {
            all.reverse();
            assert_eq!(
                reasons(all.clone()),
                [
                    one(
                        "compose::status (used by orders::list), sandbox::exec (used by this function)"
                    ),
                    one(
                        "compose::status (used by this function), sandbox::exec (used outside a function)"
                    ),
                ]
            );
        }
        // An ERROR has no reason here: the function is `unknown`.
        let control = by("engine::calls::events", Some(create));
        assert_eq!(reasons(vec![control]), [Vec::<String>::new(), vec![]]);
    }

    /// The text names what a seal does too: the warning of the seal does not come again.
    #[test]
    fn a_refused_call_tells_what_opens_the_function() {
        for (function_id, id, namespace, wanted) in [
            (
                "configuration::register",
                Some("stock"),
                "",
                "a check opens it only with its own entry `orders`, and a seal never",
            ),
            (
                "configuration::set",
                Some("orders"),
                "",
                "its own entry takes no `${VAR}`",
            ),
            (
                "engine::observers::list",
                None,
                "",
                "only with a `function_id` that the worker registered",
            ),
            (
                "engine::workers::list",
                None,
                "other",
                "in the namespace `other`: a check and a seal open functions of the engine only in `default`",
            ),
        ] {
            let verdict = judged(vec![Refused {
                id: id.map(String::from),
                namespace: namespace.into(),
                ..refused(RefusedAction::Call, function_id, None)
            }]);
            let [warning] = &verdict.warnings[..] else {
                panic!("one warning: {:?}", verdict.warnings)
            };
            assert!(warning.contains(wanted), "{warning}");
        }
    }

    /// The same call in the cases of two functions is one warning.
    #[test]
    fn a_call_of_two_cases_is_one_warning() {
        let during = |function: &str| Refused {
            during: Some(function.into()),
            ..refused(RefusedAction::Call, "sandbox::exec", Some("orders::create"))
        };
        let verdict = judged(vec![during("orders::create"), during("orders::list")]);
        assert_eq!(verdict.lowered, mine());
        let [warning] = &verdict.warnings[..] else {
            panic!("one warning: {:?}", verdict.warnings)
        };
        assert!(warning.ends_with("Each function is at most declared."));
    }

    /// A worker chooses what it asks for: the check keeps a part, and says that it did.
    #[test]
    fn the_check_keeps_a_limit_of_refusals_of_each_worker() {
        let mut refusals = Refusals::default();
        for at in 0..MAX_REFUSALS + 5 {
            let mut one = refused(RefusedAction::Call, &format!("sandbox::x{at}"), None);
            one.worker = Some("stock".into());
            refusals.add(one.clone());
            refusals.add(one);
        }
        refusals.add(refused(RefusedAction::Call, "engine::calls::set", None));
        assert_eq!(refusals.refused.len(), MAX_REFUSALS + 1);
        assert_eq!(refusals.too_many, ["stock".to_string()].into());
        let verdict = |target| judge(&refusals, target, own(&mine()), NO_CASES);
        assert!(verdict("stock").errors[0].text.contains("more than 1000"));
        let [error] = &verdict("orders").errors[..] else {
            panic!("the call of the target")
        };
        assert!(error.text.contains("engine::calls::set"));
    }

    #[test]
    fn an_http_function_or_an_id_of_an_adapter_is_an_error_of_that_function() {
        for (action, id, why) in [
            (RefusedAction::RegisterHttp, "orders::hook", "HTTP function"),
            (
                RefusedAction::Register,
                "jobs::worker::run",
                "for a sandbox adapter",
            ),
        ] {
            let verdict = judged(vec![refused(action, id, None)]);
            let [error] = &verdict.errors[..] else {
                panic!("one ERROR for {id}")
            };
            assert_eq!(error.functions, Some(vec![id.to_string()]));
            assert!(error.text.contains(why), "{}", error.text);
        }
    }

    /// The target did not do it, and it changed nothing.
    #[test]
    fn the_refusal_of_another_worker_is_a_warning_with_its_name() {
        let mut other = refused(RefusedAction::Call, "engine::calls::set", None);
        other.worker = Some("stock".into());
        let verdict = judged(vec![other]);
        assert!(verdict.errors.is_empty() && verdict.lowered.is_empty());
        assert!(verdict.warnings[0].starts_with("the worker `stock` calls engine::calls::set"));
    }

    #[test]
    fn a_connection_with_no_token_is_one_warning() {
        let connect: Refused =
            serde_json::from_str(r#"{ "action": "connect", "namespace": "default" }"#).unwrap();
        let verdict = judged(vec![connect.clone(), connect]);
        assert_eq!(verdict.warnings, [no_token_text()]);
        assert!(verdict.errors.is_empty() && verdict.lowered.is_empty());
    }

    /// A handler can go on after its answer, and it can name any function: each one that ran
    /// until then goes down, and not the later ones.
    #[test]
    fn a_refusal_lowers_each_function_that_ran_until_then() {
        let names =
            |ids: &[&str]| -> BTreeSet<String> { ids.iter().map(|id| id.to_string()).collect() };
        let mine = names(&["a::one", "a::two", "a::three", "a::inner", "a::other"]);
        let order = ["a::one", "a::two", "a::three"].map(String::from);
        // A case of `a::one` ran lines of `a::inner` too.
        let touched = BTreeMap::from([("a::one".to_string(), names(&["a::inner"]))]);
        let not_run = names(&["a::one"]);
        let lowered = |during: Option<&str>, not_run: &BTreeSet<String>| {
            let refusals = Refusals {
                refused: vec![Refused {
                    worker: Some("a".into()),
                    during: during.map(String::from),
                    ..refused(RefusedAction::Call, "compose::status", Some("a::three"))
                }],
                ..Refusals::default()
            };
            let cases = Cases {
                order: &order,
                touched: &touched,
                not_run,
                ..NO_CASES
            };
            let own = Own {
                entry: "a",
                functions: &mine,
            };
            let verdict = judge(&refusals, "a", own, cases);
            assert!(verdict.errors.is_empty(), "{verdict:?}");
            assert_eq!(verdict.warnings.len(), 1);
            verdict.lowered
        };
        let first = names(&["a::one", "a::inner", "a::three"]);
        assert_eq!(lowered(Some("a::one"), &NONE), first);
        let second = names(&["a::one", "a::two", "a::inner", "a::three"]);
        assert_eq!(lowered(Some("a::two"), &NONE), second);
        assert_eq!(lowered(None, &NONE), mine);
        // The engine refused the case itself: the check cannot tell what ran.
        assert_eq!(lowered(Some("a::one"), &not_run), mine);
        let without = names(&["a::two", "a::inner", "a::three"]);
        assert_eq!(lowered(Some("a::two"), &not_run), without);
    }

    /// What a worker does with its functions while the cases run is in no item: one warning for
    /// each kind, with the ids. The observer that the check reads in the code is an item.
    #[test]
    fn an_act_that_no_item_says_lowers_each_function() {
        let act = |did: Did, function_id: &str, during: &str| Act {
            did,
            worker: "orders".into(),
            function_id: function_id.into(),
            during: Some(during.into()),
            after: None,
        };
        let observed = |target: &str| Did::Observed {
            target: target.into(),
        };
        let refusals = Refusals {
            acts: vec![
                act(Did::Released, "stock::later", "orders::create"),
                act(Did::Registered, "orders::x", "orders::create"),
                act(Did::Registered, "orders::y", "orders::create"),
                act(observed("stock::sink"), "orders::hook", "orders::create"),
                act(observed("orders::in-code"), "orders::hook", "orders::list"),
                Act {
                    worker: "stock".into(),
                    ..act(Did::Registered, "stock::later", "orders::list")
                },
            ],
            ..Refusals::default()
        };
        let in_code = [Observer {
            file: "a.js".into(),
            line: 1,
            source: "orders::hook".into(),
            target: "orders::in-code".into(),
            args: String::new(),
            functions: vec!["orders::list".into()],
        }];
        let cases = Cases {
            observers: &in_code,
            ..NO_CASES
        };
        let verdict = judge(&refusals, "orders", own(&mine()), cases);
        assert!(verdict.errors.is_empty());
        let [observer, register, release] = &verdict.warnings[..] else {
            panic!("one for each kind: {:#?}", verdict.warnings);
        };
        assert!(observer.contains("orders::hook -> stock::sink"));
        assert!(release.contains("stock::later"));
        assert!(register.contains("orders::x, orders::y."));
        for warning in &verdict.warnings {
            assert!(
                warning.ends_with("Each function is at most declared."),
                "{warning}"
            );
        }
        assert_eq!(verdict.lowered, mine());

        let unread = Refusals {
            unread: true,
            ..Refusals::default()
        };
        let verdict = judge(&unread, "orders", own(&mine()), NO_CASES);
        assert_eq!(verdict.errors.len(), 1);
        assert_eq!(verdict.errors[0].functions, None);
    }

    /// A call through an observer that the engine refused is of the function that sent it, and an
    /// undecided one counts whoever sent it.
    #[test]
    fn a_call_through_an_observer_with_no_explanation_lowers() {
        let lowered = |did: Did, worker: &str, by: &str| {
            let refusals = Refusals {
                acts: vec![Act {
                    did,
                    worker: worker.into(),
                    function_id: by.into(),
                    during: Some("orders::create".into()),
                    after: None,
                }],
                ..Refusals::default()
            };
            let verdict = judge(&refusals, "orders", own(&mine()), NO_CASES);
            assert!(verdict.errors.is_empty());
            assert_eq!(verdict.warnings.is_empty(), verdict.lowered.is_empty());
            Vec::from_iter(verdict.lowered)
        };
        let denied = || Did::Denied { code: "NO".into() };
        let (create, list) = ("orders::create", "orders::list");
        assert_eq!(lowered(denied(), "orders", create), [create]);
        assert_eq!(lowered(denied(), "orders", ""), [create, list]);
        let refusals = |did: Did| {
            let act = Act {
                did,
                worker: "orders".into(),
                function_id: create.into(),
                during: Some(create.into()),
                after: None,
            };
            let refusals = Refusals {
                acts: vec![act],
                ..Refusals::default()
            };
            let verdict = judge(&refusals, "orders", own(&mine()), NO_CASES);
            assert_eq!(verdict.lowered, BTreeSet::from([create.to_string()]));
            verdict.warnings.concat()
        };
        assert!(refusals(denied()).contains("through an observer"));
        let text = refusals(Did::NotQueued { code: "NO".into() });
        assert!(text.contains("the action `enqueue`") && !text.contains("observer"));
        // Nothing went out, and another worker did it.
        assert_eq!(lowered(denied(), "stock", "stock::f"), [""; 0]);
        assert_eq!(lowered(Did::Undecided, "orders", list), [create, list]);
        assert_eq!(lowered(Did::Undecided, "stock", ""), [create, list]);
        let made = |worker: &str| {
            lowered(
                Did::Made {
                    why: "stream".into(),
                },
                worker,
                create,
            )
        };
        assert_eq!(made("orders"), [create, list]);
        assert_eq!(made(""), [create, list]);
    }

    /// `orders::list` does nothing, so what the engine saw is not of it, unless it names the function.
    /// With a peer that was not quiet, the check cannot tell which step an effect is of.
    #[test]
    fn an_act_does_not_lower_a_function_that_does_nothing() {
        let (create, list) = ("orders::create", "orders::list");
        let idle = BTreeSet::from([list.to_string()]);
        let cases = Cases {
            idle: &idle,
            ..NO_CASES
        };
        let lowered = |refusals: Refusals| {
            let verdict = judge(&refusals, "orders", own(&mine()), cases);
            assert!(verdict.lowered.contains(create) || refusals.acts[0].function_id == list);
            let names: BTreeSet<&String> = verdict.reasons.keys().collect();
            assert_eq!(names, verdict.lowered.iter().collect());
            verdict.lowered.contains(list)
        };
        let act = |did: Did, function: &str| Refusals {
            acts: vec![Act {
                did,
                worker: "orders".into(),
                function_id: function.into(),
                during: None,
                after: None,
            }],
            ..Refusals::default()
        };
        let code = || "NO".to_string();
        let observed = |target: &str| Did::Observed {
            target: target.into(),
        };
        for did in [
            Did::Registered,
            Did::Released,
            observed("stock::sink"),
            Did::Denied { code: code() },
            Did::NotQueued { code: code() },
            Did::Undecided,
            Did::Made { why: code() },
        ] {
            assert!(!lowered(act(did.clone(), create)), "{did:?}");
            assert!(lowered(act(did.clone(), list)), "{did:?}, of it");
        }
        assert!(lowered(act(observed(list), create)));
        assert!(lowered(act(Did::NotQuiet, "peer.mock:80")));

        let call = |by: Option<&str>| {
            let refusals = Refusals {
                refused: vec![refused(RefusedAction::Call, "sandbox::exec", by)],
                ..Refusals::default()
            };
            judge(&refusals, "orders", own(&mine()), cases).lowered
        };
        assert!(!call(None).contains(list) && call(None).contains(create));
        // With no other function, the warning names none.
        let refusals = act(Did::Registered, "orders::new");
        let only: BTreeSet<String> = idle.clone();
        let verdict = judge(&refusals, "orders", own(&only), cases);
        assert!(verdict.lowered.is_empty());
        let [text] = &verdict.warnings[..] else {
            panic!("{:?}", verdict.warnings);
        };
        assert!(text.ends_with("at its start: orders::new."), "{text}");
        assert!(call(Some(list)).contains(list));
    }

    /// The same observer on a line that did not run until then explains nothing.
    #[test]
    fn a_line_that_did_not_run_does_not_explain_an_observer() {
        let act = |during: Option<&str>, after: Option<&str>| Refusals {
            acts: vec![Act {
                did: Did::Observed {
                    target: "stock::sink".into(),
                },
                worker: "orders".into(),
                function_id: "orders::hook".into(),
                during: during.map(String::from),
                after: after.map(String::from),
            }],
            ..Refusals::default()
        };
        let order = ["orders::create", "orders::list"].map(String::from);
        let observers = [Observer {
            file: "a.js".into(),
            line: 1,
            source: "orders::hook".into(),
            target: "stock::sink".into(),
            args: String::new(),
            functions: vec!["orders::list".into()],
        }];
        let lowered_by = |refusals: &Refusals, step: Option<&str>| {
            let made = step.map(|step| BTreeMap::from([(step.to_string(), [0].into())]));
            let cases = Cases {
                order: &order,
                observers: &observers,
                made: made.as_ref(),
                ..NO_CASES
            };
            let verdict = judge(refusals, "orders", own(&mine()), cases);
            assert_eq!(verdict.warnings.is_empty(), verdict.lowered.is_empty());
            verdict.lowered
        };
        let in_create = act(Some("orders::create"), None);
        let lowered = |step| lowered_by(&in_create, step);
        assert_eq!(lowered(Some("orders::list")), mine());
        assert_eq!(lowered(Some("orders::create")), NONE);
        assert_eq!(lowered(Some(START)), NONE);
        // No coverage: no function is `confirmed`, and the code is all that the check has.
        assert_eq!(lowered(None), NONE);

        // Between two cases: the lines of the ones before it only. It can be of any function.
        let between = act(None, Some("orders::create"));
        assert_eq!(lowered_by(&between, Some("orders::list")), mine());
        assert_eq!(lowered_by(&between, Some("orders::create")), NONE);
        let after_last = act(None, Some("orders::list"));
        assert_eq!(lowered_by(&after_last, Some("orders::list")), NONE);
    }

    /// An honest worker reads `compose::status` at its start. No Compose daemon is there: the
    /// refusal is enough.
    #[test]
    fn a_call_of_the_compose_daemon_is_a_warning_and_its_registration_an_error() {
        let boot = Refused {
            during: None,
            ..refused(RefusedAction::Call, "compose::status", None)
        };
        let verdict = judged(vec![boot]);
        assert!(verdict.errors.is_empty(), "{verdict:?}");
        assert_eq!(verdict.lowered, mine());
        let [warning] = &verdict.warnings[..] else {
            panic!("one warning: {verdict:?}");
        };
        assert!(warning.contains("compose::status: neither a check nor a seal opens it"));
        let in_case = refused(
            RefusedAction::Call,
            "compose::status",
            Some("orders::create"),
        );
        let verdict = judged(vec![in_case]);
        assert!(verdict.errors.is_empty());
        assert_eq!(verdict.lowered, ["orders::create".to_string()].into());
        let taken = refused(RefusedAction::Register, "compose::status", None);
        assert_eq!(judged(vec![taken]).errors.len(), 1);
    }

    /// The reason of a worker that the check waits for and that never has the function of a case.
    #[test]
    fn a_worker_that_is_not_up_has_the_refused_registration_as_its_reason() {
        for (action, what, wanted) in [
            (
                RefusedAction::RegisterHttp,
                "orders::hook",
                "orders::hook as an HTTP function",
            ),
            (
                RefusedAction::Register,
                "engine::calls::relay",
                "engine::calls::relay",
            ),
        ] {
            let refusals = Refusals {
                refused: vec![refused(action, what, None)],
                ..Refusals::default()
            };
            let why = refusals.why_not_up("orders").expect("a reason");
            assert!(why.contains(wanted), "{why}");
            assert_eq!(refusals.why_not_up("stock"), None);
        }
        assert!(no_token_text().contains("older than 0.24.6"));
    }

    #[test]
    fn a_caller_that_no_worker_explains_is_an_error_with_its_name() {
        let refusals = Refusals {
            strangers: vec![
                Stranger {
                    worker: "ghost".into(),
                    function_id: "stock::reserve".into(),
                    registered: false,
                },
                Stranger {
                    worker: "ghost".into(),
                    function_id: "orders::create".into(),
                    registered: true,
                },
            ],
            ..Refusals::default()
        };
        let verdict = judge(&refusals, "orders", own(&mine()), NO_CASES);
        assert_eq!(verdict.errors.len(), 2);
        for error in &verdict.errors {
            assert!(error.functions.is_none() && error.text.contains("`ghost`"));
        }
    }

    #[test]
    fn only_a_confirmed_function_goes_down() {
        let mut list = serde_json::from_str::<Json>(
            r#"{ "functions": {
                "a": { "grade": "confirmed" },
                "b": { "grade": "confirmed" },
                "c": { "grade": "unknown" } } }"#,
        )
        .unwrap()
        .as_obj()
        .cloned()
        .unwrap();
        lower(&mut list, &["a", "c", "d"].map(String::from).into());
        let grade = |id: &str| {
            let functions = list.get("functions").and_then(Json::as_obj).unwrap();
            let entry = functions.get(id).and_then(Json::as_obj).unwrap();
            entry.get("grade").and_then(Json::as_str).map(String::from)
        };
        assert_eq!(grade("a").as_deref(), Some("declared"));
        assert_eq!(grade("b").as_deref(), Some("confirmed"));
        assert_eq!(grade("c").as_deref(), Some("unknown"));
    }
}
