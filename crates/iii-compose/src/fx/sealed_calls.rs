// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls to engine functions that a sealed worker cannot make. The seal opens
//! [`SEALED_ENGINE_FUNCTIONS`] in `default`, [`SEALED_OWN_CONFIGURATION_CALLS`] in `default`
//! with `id` = the worker's own configuration entry, and [`SEALED_OWN_FUNCTION_CALLS`] in
//! `default` with `function_id` = a function that the worker registered. The engine refuses each
//! other function that it hosts with `FORBIDDEN`. The check warns before the run does:
//!
//! ```text
//! interface.json  an own `call` item to F ─────────┐
//! the run record  a call of the target to F (R3) ──┤ F hosted by the engine ─► open? no ─► warning
//! ```
//!
//! An item does not say the payload of a call: only the run tells if the worker reads another
//! entry, or asks about another worker's function. The lists are the engine's, from the contract
//! crate.

use std::collections::{BTreeMap, BTreeSet};

use iii_sandbox_contract::{
    SEALED_ENGINE_FUNCTIONS, SEALED_OWN_CONFIGURATION_CALLS, SEALED_OWN_FUNCTION_CALLS,
};
use serde::{Deserialize, Serialize};

use super::json::{Json, Obj};
use super::refusals::shown;

/// The namespace of the functions of the engine, and of the worker in a run of the check.
const DEFAULT_NAMESPACE: &str = "default";

/// A call of the target to a function that no worker of the run registered, and that no
/// mock answered. The run record keeps it out of the calls of a step (R3); the seal warning
/// reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineCall {
    pub function_id: String,
    pub namespace: String,
    /// The function whose handler made the call. None: outside a handler.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_function: Option<String>,
    /// The `id` of the payload, when it is a text: the entry of a configuration call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The `function_id` of the payload, when it is a text: the function that it asks about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// The `namespace` of the payload, when it is there and not null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about_namespace: Option<String>,
    /// Nobody had the function: nothing ran.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nobody: bool,
    /// The worker got no error for that: it waits for no answer, or a mock gave it one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_error: bool,
}

/// What is the worker's own in a run of the check.
#[derive(Clone, Copy, Debug)]
pub struct Own<'a> {
    /// Its configuration entry (`III_CONFIG_NAME`).
    pub entry: &'a str,
    /// The functions that it registered.
    pub functions: &'a BTreeSet<String>,
}

/// What the seal opens of an engine function in a namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    Always,
    /// Only with `id` = the worker's own configuration entry.
    OwnEntry,
    /// Only with `function_id` = a function that the worker registered.
    OwnFunction,
    Never,
}

fn open(namespace: &str, function_id: &str) -> Open {
    if namespace != DEFAULT_NAMESPACE {
        return Open::Never;
    }
    if SEALED_ENGINE_FUNCTIONS.contains(&function_id) {
        Open::Always
    } else if SEALED_OWN_CONFIGURATION_CALLS.contains(&function_id) {
        Open::OwnEntry
    } else if SEALED_OWN_FUNCTION_CALLS.contains(&function_id) {
        Open::OwnFunction
    } else {
        Open::Never
    }
}

impl EngineCall {
    fn namespace(&self) -> &str {
        match self.namespace.as_str() {
            "" => DEFAULT_NAMESPACE,
            namespace => namespace,
        }
    }

    /// Whether the seal refuses this call when the engine hosts its function.
    fn refused(&self, own: Own) -> bool {
        match open(self.namespace(), &self.function_id) {
            Open::Always => false,
            Open::OwnEntry => self.id.as_deref() != Some(own.entry),
            Open::OwnFunction => {
                self.other_namespace().is_some()
                    || self
                        .about
                        .as_ref()
                        .is_none_or(|about| !own.functions.contains(about))
            }
            Open::Never => true,
        }
    }

    /// The namespace of the payload, when it is not the one of the worker.
    fn other_namespace(&self) -> Option<&str> {
        self.about_namespace
            .as_deref()
            .filter(|namespace| *namespace != DEFAULT_NAMESPACE)
    }

    /// What the payload names, as a warning shows it. None: no text.
    fn named(&self, open: Open) -> Option<String> {
        if open != Open::OwnFunction {
            return self.id.as_ref().map(|id| format!("`{}`", shown(id)));
        }
        let about = shown(self.about.as_ref()?);
        Some(match self.other_namespace() {
            Some(namespace) => format!("`{about}` of the namespace `{}`", shown(namespace)),
            None => format!("`{about}`"),
        })
    }
}

/// The functions of the calls in `run` that the seal refuses if the engine hosts them: the
/// ones to ask the engine about. A function that the seal opens is not asked.
pub fn refused_functions(run: &[EngineCall], own: Own) -> BTreeSet<String> {
    run.iter()
        .filter(|call| call.refused(own))
        .map(|call| call.function_id.clone())
        .collect()
}

const FORBIDDEN: &str = "(FORBIDDEN at run time)";

/// Why the seal refuses the calls of one function of the worker to one engine function.
#[derive(Default)]
struct Refusal {
    /// A call in `default` (an item is one) to a function that the seal never opens there.
    in_default: bool,
    /// The other entries or functions that it names (own-entry and own-function calls only).
    names: BTreeSet<String>,
    /// A call that names none (own-entry and own-function calls only).
    no_name: bool,
    /// The other namespaces of its calls.
    namespaces: BTreeSet<String>,
}

fn listed(one: &str, many: &str, names: Vec<String>) -> String {
    let noun = if names.len() == 1 { one } else { many };
    format!("{noun} {}", names.join(", "))
}

fn namespaces(names: &BTreeSet<String>) -> String {
    let names = names.iter().map(|name| format!("`{name}`")).collect();
    listed("the namespace", "the namespaces", names)
}

impl Refusal {
    /// The text: the rule is the one of `called` in `default`.
    fn text(&self, caller: &str, called: &str, own: Own) -> String {
        let opened = open(DEFAULT_NAMESPACE, called);
        let (one, many, field) = match opened {
            Open::OwnFunction => ("the function", "the functions", "function_id"),
            _ => ("the id", "the ids", "id"),
        };
        let only = match opened {
            Open::OwnFunction => "with a `function_id` that it registered".to_string(),
            _ => format!("with its own configuration id `{}`", own.entry),
        };
        let rule = match opened {
            Open::Never if self.namespaces.is_empty() => {
                return format!(
                    "{caller} calls {called}: a sealed worker cannot call it {FORBIDDEN}."
                );
            }
            Open::Never => {
                let mut all = self.namespaces.clone();
                if self.in_default {
                    all.insert(DEFAULT_NAMESPACE.to_string());
                }
                return format!(
                    "{caller} calls {called} in {}: a sealed worker cannot call it {FORBIDDEN}.",
                    namespaces(&all)
                );
            }
            Open::Always => format!("can call it only in `{DEFAULT_NAMESPACE}`"),
            Open::OwnEntry | Open::OwnFunction if self.namespaces.is_empty() => {
                format!("can call it only {only}")
            }
            Open::OwnEntry | Open::OwnFunction => {
                format!("can call it only in `{DEFAULT_NAMESPACE}` {only}")
            }
        };
        let mut with = Vec::new();
        if !self.names.is_empty() {
            with.push(listed(one, many, self.names.iter().cloned().collect()));
        }
        if self.no_name {
            with.push(format!("no text `{field}`"));
        }
        let mut how = Vec::new();
        if !with.is_empty() {
            how.push(format!("with {}", with.join(" and ")));
        }
        if !self.namespaces.is_empty() {
            how.push(format!("in {}", namespaces(&self.namespaces)));
        }
        format!(
            "{caller} calls {called} {}: a sealed worker {rule} {FORBIDDEN}.",
            how.join(", and ")
        )
    }
}

/// One warning per function of the worker and engine function that the seal refuses to it:
/// from the own `call` items of `interface`, and from `run`, the engine calls that the run
/// recorded. The warning names each other entry, function and namespace of these calls.
/// `hosted`: the functions that the engine hosts. `told`: the function of the worker and the
/// engine function of each item that another warning is about. Sorted.
pub fn warnings(
    interface: &Obj,
    hosted: &BTreeSet<String>,
    run: &[EngineCall],
    own: Own,
    told: &BTreeSet<(String, String)>,
) -> Vec<String> {
    let worker = interface
        .get("worker")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let mut refusals: BTreeMap<(String, String), Refusal> = BTreeMap::new();
    let functions = interface
        .get("functions")
        .and_then(Json::as_array)
        .unwrap_or_default();
    for entry in functions.iter().filter_map(Json::as_obj) {
        let Some(id) = entry.get("id").and_then(Json::as_str) else {
            continue;
        };
        let items = entry
            .get("effects")
            .and_then(Json::as_array)
            .unwrap_or_default();
        for item in items.iter().filter_map(Json::as_obj) {
            let own = !item.contains_key("from") && !item.contains_key("by");
            let called = (item.get("kind").and_then(Json::as_str) == Some("call"))
                .then(|| item.get("function").and_then(Json::as_str))
                .flatten();
            // An item has no namespace: an SDK calls an engine function in `default`.
            if let Some(called) = called.filter(|called| own && hosted.contains(*called))
                && open(DEFAULT_NAMESPACE, called) == Open::Never
            {
                let key = (id.to_string(), called.to_string());
                if !told.contains(&key) {
                    refusals.entry(key).or_default().in_default = true;
                }
            }
        }
    }
    let refused = run
        .iter()
        .filter(|call| hosted.contains(&call.function_id) && call.refused(own));
    for call in refused {
        let caller = match &call.caller_function {
            Some(function) => function.clone(),
            None => format!("{worker} (outside a function)"),
        };
        let namespace = call.namespace();
        let open = open(namespace, &call.function_id);
        if open == Open::Always {
            continue;
        }
        let refusal = refusals
            .entry((caller, call.function_id.clone()))
            .or_default();
        if namespace != DEFAULT_NAMESPACE {
            refusal.namespaces.insert(namespace.to_string());
        } else if open == Open::Never {
            refusal.in_default = true;
        } else if let Some(name) = call.named(open) {
            refusal.names.insert(name);
        } else {
            refusal.no_name = true;
        }
    }
    let out: BTreeSet<String> = refusals
        .iter()
        .map(|((caller, called), refusal)| refusal.text(caller, called, own))
        .collect();
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(text: &str) -> Obj {
        serde_json::from_str::<Json>(text)
            .expect("JSON")
            .as_obj()
            .cloned()
            .expect("an object")
    }

    fn hosted(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn call(function_id: &str, caller: Option<&str>, id: Option<&str>) -> EngineCall {
        EngineCall {
            function_id: function_id.into(),
            namespace: "default".into(),
            caller_function: caller.map(String::from),
            id: id.map(String::from),
            ..EngineCall::default()
        }
    }

    static NO_FUNCTIONS: BTreeSet<String> = BTreeSet::new();
    static NOTHING_TOLD: BTreeSet<(String, String)> = BTreeSet::new();

    /// The own entry `entry`, and no function.
    fn entry(entry: &str) -> Own<'_> {
        Own {
            entry,
            functions: &NO_FUNCTIONS,
        }
    }

    /// The shape of `storage`: `saveBucket` registers a schema, `putObject` reads its own
    /// entry, and `claim` lists the workers. Only the register is closed; a `from` item is
    /// another worker's.
    const STORAGE: &str = r#"{
      "worker": "storage",
      "functions": [
        { "id": "storage::claim", "effects": [
          { "kind": "call", "function": "engine::workers::list", "evidence": "in code" } ] },
        { "id": "storage::putObject", "effects": [
          { "kind": "call", "function": "configuration::get", "evidence": "in code" },
          { "kind": "call", "function": "state::set", "evidence": "in code" },
          { "kind": "call", "function": "configuration::register",
            "from": { "function": "state::set", "grade": "declared" } } ] },
        { "id": "storage::saveBucket", "effects": [
          { "kind": "call", "function": "configuration::register", "evidence": "in code" },
          { "kind": "call", "function": "configuration::list", "evidence": "in code" } ] }
      ]
    }"#;

    #[test]
    fn an_own_call_item_to_an_engine_function_that_the_seal_never_opens_is_a_warning() {
        let all = hosted(&[
            "configuration::get",
            "configuration::register",
            "engine::workers::list",
        ]);
        assert_eq!(
            warnings(
                &interface(STORAGE),
                &all,
                &[],
                entry("storage"),
                &NOTHING_TOLD
            ),
            [
                "storage::saveBucket calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time)."
            ]
        );
        // A function that the engine does not host is a worker's, or nobody's.
        assert!(
            warnings(
                &interface(STORAGE),
                &hosted(&[]),
                &[],
                entry("storage"),
                &NOTHING_TOLD
            )
            .is_empty()
        );
    }

    #[test]
    fn the_run_tells_the_entry_of_a_configuration_call() {
        let all = hosted(&[
            "configuration::get",
            "configuration::ensure",
            "configuration::register",
            "engine::workers::list",
            "engine::log::info",
        ]);
        let run = [
            // Open: its own entry, and a function of the list.
            call(
                "configuration::get",
                Some("storage::putObject"),
                Some("storage"),
            ),
            call("configuration::ensure", None, Some("storage")),
            call("engine::log::info", None, None),
            // Closed: another entry, and a function that the seal never opens.
            call(
                "configuration::get",
                Some("storage::putObject"),
                Some("secrets"),
            ),
            call("configuration::ensure", None, None),
            call(
                "configuration::register",
                Some("storage::saveBucket"),
                Some("storage"),
            ),
            call("configuration::register", None, Some("storage")),
            // Not hosted: not an engine function.
            call("ghost::run", Some("storage::saveBucket"), None),
            EngineCall {
                namespace: "other".into(),
                ..call("engine::workers::list", Some("storage::claim"), None)
            },
        ];
        let empty = interface(r#"{ "worker": "storage", "functions": [] }"#);
        assert_eq!(
            warnings(&empty, &all, &run, entry("storage"), &NOTHING_TOLD),
            [
                "storage (outside a function) calls configuration::ensure with no text `id`: a sealed worker can call it only with its own configuration id `storage` (FORBIDDEN at run time).",
                "storage (outside a function) calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time).",
                "storage::claim calls engine::workers::list in the namespace `other`: a sealed worker can call it only in `default` (FORBIDDEN at run time).",
                "storage::putObject calls configuration::get with the id `secrets`: a sealed worker can call it only with its own configuration id `storage` (FORBIDDEN at run time).",
                "storage::saveBucket calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time).",
            ]
        );
    }

    #[test]
    fn an_item_and_a_run_of_one_call_give_one_warning() {
        let all = hosted(&["configuration::register"]);
        let run = [call(
            "configuration::register",
            Some("storage::saveBucket"),
            Some("storage"),
        )];
        assert_eq!(
            warnings(
                &interface(STORAGE),
                &all,
                &run,
                entry("storage"),
                &NOTHING_TOLD
            )
            .len(),
            1
        );
    }

    /// `configuration::set` follows the lists: closed while the seal does not open it, and
    /// then open for the own entry only. Of another entry it stays closed.
    #[test]
    fn a_configuration_write_follows_the_lists_of_the_seal() {
        let set = "configuration::set";
        let own = SEALED_OWN_CONFIGURATION_CALLS.contains(&set);
        let item = interface(
            r#"{ "worker": "storage", "functions": [ { "id": "storage::saveBucket",
                 "effects": [ { "kind": "call", "function": "configuration::set" } ] } ] }"#,
        );
        let all = hosted(&[set]);
        assert_eq!(
            warnings(&item, &all, &[], entry("storage"), &NOTHING_TOLD).is_empty(),
            own
        );
        let mine = [call(set, Some("storage::saveBucket"), Some("storage"))];
        let empty = interface(r#"{ "worker": "storage", "functions": [] }"#);
        assert_eq!(
            warnings(&empty, &all, &mine, entry("storage"), &NOTHING_TOLD).is_empty(),
            own
        );
        let other = [call(set, Some("storage::saveBucket"), Some("secrets"))];
        assert_eq!(
            warnings(&empty, &all, &other, entry("storage"), &NOTHING_TOLD).len(),
            1
        );
    }

    /// The lists are the engine's: a function that the seal opens gives no warning.
    #[test]
    fn each_function_that_the_seal_opens_gives_no_warning() {
        let run: Vec<EngineCall> = SEALED_ENGINE_FUNCTIONS
            .iter()
            .chain(&SEALED_OWN_CONFIGURATION_CALLS)
            .map(|id| call(id, Some("w::f"), Some("w")))
            .collect();
        let all: BTreeSet<String> = run.iter().map(|c| c.function_id.clone()).collect();
        let empty = interface(r#"{ "worker": "w", "functions": [] }"#);
        assert!(warnings(&empty, &all, &run, entry("w"), &NOTHING_TOLD).is_empty());
        // Nothing to ask the engine about.
        assert!(refused_functions(&run, entry("w")).is_empty());
    }

    /// `engine::observers::list` is open about a function that the worker registered, in its
    /// own namespace or in none.
    #[test]
    fn a_listing_of_observers_is_open_about_an_own_function_only() {
        let list = "engine::observers::list";
        let functions = hosted(&["cron::on-tick", "cron::list"]);
        let own = Own {
            entry: "cron",
            functions: &functions,
        };
        let about = |about: Option<&str>, namespace: Option<&str>| EngineCall {
            about: about.map(String::from),
            about_namespace: namespace.map(String::from),
            ..call(list, Some("cron::list"), None)
        };
        let item = interface(
            r#"{ "worker": "cron", "functions": [ { "id": "cron::list",
                 "effects": [ { "kind": "call", "function": "engine::observers::list" } ] } ] }"#,
        );
        let all = hosted(&[list, "engine::observers::get"]);
        // An item does not say the function that it asks about.
        let open = [
            about(Some("cron::on-tick"), None),
            about(Some("cron::on-tick"), Some("default")),
        ];
        assert!(warnings(&item, &all, &open, own, &NOTHING_TOLD).is_empty());
        assert!(refused_functions(&open, own).is_empty());

        let closed = [
            about(Some("billing::event"), None),
            about(Some("cron::on-tick"), Some("other")),
            about(None, None),
            EngineCall {
                namespace: "ops".into(),
                ..about(Some("cron::on-tick"), None)
            },
            EngineCall {
                caller_function: None,
                ..about(None, Some("default"))
            },
            EngineCall {
                function_id: "engine::observers::get".into(),
                ..about(Some("cron::on-tick"), None)
            },
        ];
        for one in &closed {
            assert_eq!(
                refused_functions(std::slice::from_ref(one), own).len(),
                1,
                "{one:?}"
            );
        }
        assert_eq!(
            warnings(&item, &all, &closed, own, &NOTHING_TOLD),
            [
                "cron (outside a function) calls engine::observers::list with no text `function_id`: a sealed worker can call it only with a `function_id` that it registered (FORBIDDEN at run time).",
                "cron::list calls engine::observers::get: a sealed worker cannot call it (FORBIDDEN at run time).",
                "cron::list calls engine::observers::list with the functions `billing::event`, `cron::on-tick` of the namespace `other` and no text `function_id`, and in the namespace `ops`: a sealed worker can call it only in `default` with a `function_id` that it registered (FORBIDDEN at run time).",
            ]
        );
    }

    /// One warning per function of the worker and engine function: it names each other entry
    /// and namespace, and the rule is the one of `default`.
    #[test]
    fn one_warning_names_each_entry_and_namespace_of_a_pair() {
        let in_ns = |function_id: &str, namespace: &str| EngineCall {
            namespace: namespace.into(),
            ..call(function_id, Some("w::f"), Some("w"))
        };
        let run = [
            call("configuration::get", Some("w::f"), Some("secrets")),
            call("configuration::get", Some("w::f"), Some("billing")),
            call("configuration::get", Some("w::f"), None),
            in_ns("configuration::get", "ops"),
            in_ns("configuration::get", "audit"),
            call("configuration::get", Some("w::g"), Some("billing")),
            call("configuration::get", Some("w::g"), Some("billing")),
            in_ns("configuration::register", "ops"),
            // Only in another namespace: the rule is the one of `default`.
            EngineCall {
                namespace: "ops".into(),
                ..call("configuration::register", Some("w::h"), None)
            },
            EngineCall {
                namespace: "ops".into(),
                ..call("configuration::get", Some("w::k"), Some("w"))
            },
        ];
        let item = interface(
            r#"{ "worker": "w", "functions": [ { "id": "w::f",
                 "effects": [ { "kind": "call", "function": "configuration::register" } ] } ] }"#,
        );
        let all = hosted(&["configuration::get", "configuration::register"]);
        assert_eq!(
            warnings(&item, &all, &run, entry("w"), &NOTHING_TOLD),
            [
                "w::f calls configuration::get with the ids `billing`, `secrets` and no text `id`, and in the namespaces `audit`, `ops`: a sealed worker can call it only in `default` with its own configuration id `w` (FORBIDDEN at run time).",
                "w::f calls configuration::register in the namespaces `default`, `ops`: a sealed worker cannot call it (FORBIDDEN at run time).",
                "w::g calls configuration::get with the id `billing`: a sealed worker can call it only with its own configuration id `w` (FORBIDDEN at run time).",
                "w::h calls configuration::register in the namespace `ops`: a sealed worker cannot call it (FORBIDDEN at run time).",
                "w::k calls configuration::get in the namespace `ops`: a sealed worker can call it only in `default` with its own configuration id `w` (FORBIDDEN at run time).",
            ]
        );
    }

    /// The engine is asked only about the calls that the seal refuses.
    #[test]
    fn the_engine_is_asked_only_about_the_refused_calls() {
        let mut other = call("engine::log::info", Some("w::f"), None);
        other.namespace = "ops".into();
        let run = [
            call("engine::log::info", Some("w::f"), None),
            call("configuration::get", Some("w::f"), Some("w")),
            call("configuration::get", Some("w::f"), Some("secrets")),
            call("configuration::register", None, Some("w")),
            other,
        ];
        assert_eq!(
            refused_functions(&run, entry("w")),
            hosted(&[
                "configuration::get",
                "configuration::register",
                "engine::log::info"
            ])
        );
    }
}
