// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls to engine functions that a sealed worker cannot make. The seal opens
//! [`SEALED_ENGINE_FUNCTIONS`] in `default`, and [`SEALED_OWN_CONFIGURATION_CALLS`] in
//! `default` with `id` = the worker's own configuration entry. The engine refuses each other
//! function that it hosts with `FORBIDDEN`. The check warns before the run does:
//!
//! ```text
//! interface.json  an own `call` item to F ─────────┐
//! the run record  a call of the target to F (R3) ──┤ F hosted by the engine ─► open? no ─► warning
//! ```
//!
//! An item does not say the `id` of a configuration call: only the run tells if the worker
//! reads another entry. The lists are the engine's, from the contract crate.

use std::collections::BTreeSet;

use iii_sandbox_contract::{SEALED_ENGINE_FUNCTIONS, SEALED_OWN_CONFIGURATION_CALLS};
use serde::{Deserialize, Serialize};

use super::json::{Json, Obj};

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
}

/// What the seal opens of an engine function in a namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    Always,
    /// Only with `id` = the worker's own configuration entry.
    OwnEntry,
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
    fn refused(&self, own_entry: &str) -> bool {
        match open(self.namespace(), &self.function_id) {
            Open::Always => false,
            Open::OwnEntry => self.id.as_deref() != Some(own_entry),
            Open::Never => true,
        }
    }
}

/// The functions of the calls in `run` that the seal refuses if the engine hosts them: the
/// ones to ask the engine about. A function that the seal opens is not asked.
pub fn refused_functions(run: &[EngineCall], own_entry: &str) -> BTreeSet<String> {
    run.iter()
        .filter(|call| call.refused(own_entry))
        .map(|call| call.function_id.clone())
        .collect()
}

const FORBIDDEN: &str = "(FORBIDDEN at run time)";

fn closed(caller: &str, called: &str) -> String {
    format!("{caller} calls {called}: a sealed worker cannot call it {FORBIDDEN}.")
}

/// One warning per function of the worker and engine function that the seal never opens to
/// it: from the own `call` items of `interface`, and from `run`, the engine calls that the
/// run recorded. `hosted`: the functions that the engine hosts. `own_entry`: the
/// configuration entry of the worker (`III_CONFIG_NAME`). Sorted, each text once.
pub fn warnings(
    interface: &Obj,
    hosted: &BTreeSet<String>,
    run: &[EngineCall],
    own_entry: &str,
) -> Vec<String> {
    let worker = interface
        .get("worker")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let mut out = BTreeSet::new();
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
                out.insert(closed(id, called));
            }
        }
    }
    let refused = run
        .iter()
        .filter(|call| hosted.contains(&call.function_id) && call.refused(own_entry));
    for call in refused {
        let caller = match &call.caller_function {
            Some(function) => function.clone(),
            None => format!("{worker} (outside a function)"),
        };
        let called = &call.function_id;
        let namespace = call.namespace();
        match open(namespace, called) {
            Open::Always => {}
            Open::OwnEntry => {
                let id = match &call.id {
                    Some(id) => format!("the id `{id}`"),
                    None => "no text `id`".to_string(),
                };
                out.insert(format!(
                    "{caller} calls {called} with {id}: a sealed worker can call it only with \
                     its own configuration id `{own_entry}` {FORBIDDEN}."
                ));
            }
            Open::Never if namespace != DEFAULT_NAMESPACE => {
                out.insert(format!(
                    "{caller} calls {called} in the namespace `{namespace}`: a sealed worker \
                     cannot call it {FORBIDDEN}."
                ));
            }
            Open::Never => {
                out.insert(closed(&caller, called));
            }
        }
    }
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
        }
    }

    /// The shape of `storage`: `saveBucket` registers a schema, `putObject` reads its own
    /// entry, and `claim` lists the workers. Only the register is closed; a `from` item is
    /// another worker's.
    const STORAGE: &str = r#"{
      "worker": "storage",
      "functions": [
        { "id": "storage::claim", "effects": [
          { "kind": "call", "function": "engine::workers::list", "grade": "in code" } ] },
        { "id": "storage::putObject", "effects": [
          { "kind": "call", "function": "configuration::get", "grade": "in code" },
          { "kind": "call", "function": "state::set", "grade": "in code" },
          { "kind": "call", "function": "configuration::register",
            "from": { "function": "state::set", "grade": "declared" } } ] },
        { "id": "storage::saveBucket", "effects": [
          { "kind": "call", "function": "configuration::register", "grade": "in code" },
          { "kind": "call", "function": "configuration::list", "grade": "in code" } ] }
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
            warnings(&interface(STORAGE), &all, &[], "storage"),
            [
                "storage::saveBucket calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time)."
            ]
        );
        // A function that the engine does not host is a worker's, or nobody's.
        assert!(warnings(&interface(STORAGE), &hosted(&[]), &[], "storage").is_empty());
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
            warnings(&empty, &all, &run, "storage"),
            [
                "storage (outside a function) calls configuration::ensure with no text `id`: a sealed worker can call it only with its own configuration id `storage` (FORBIDDEN at run time).",
                "storage (outside a function) calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time).",
                "storage::claim calls engine::workers::list in the namespace `other`: a sealed worker cannot call it (FORBIDDEN at run time).",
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
            warnings(&interface(STORAGE), &all, &run, "storage").len(),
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
        assert_eq!(warnings(&item, &all, &[], "storage").is_empty(), own);
        let mine = [call(set, Some("storage::saveBucket"), Some("storage"))];
        let empty = interface(r#"{ "worker": "storage", "functions": [] }"#);
        assert_eq!(warnings(&empty, &all, &mine, "storage").is_empty(), own);
        let other = [call(set, Some("storage::saveBucket"), Some("secrets"))];
        assert_eq!(warnings(&empty, &all, &other, "storage").len(), 1);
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
        assert!(warnings(&empty, &all, &run, "w").is_empty());
        // Nothing to ask the engine about.
        assert!(refused_functions(&run, "w").is_empty());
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
            refused_functions(&run, "w"),
            hosted(&[
                "configuration::get",
                "configuration::register",
                "engine::log::info"
            ])
        );
    }
}
