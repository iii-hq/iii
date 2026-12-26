// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Which function a text of `cases.json` can make the check call, besides the one of a case.
//!
//! The client of the check is no worker of the run, so the engine refuses nothing to it. With an id
//! of the file it could run `sandbox::run` or `configuration::set`, which the worker under test may
//! not call. So each such call goes through here:
//!
//! ```text
//! the parser    an id of the engine or of the sandbox      ─► FX_BAD_REQUEST, before a build
//! the start     an id that the worker did not register     ─► FX_BAD_REQUEST, before a case
//! the call      who has it now: the record and the engine  ─► only the worker under test
//! ```

use std::time::Duration;

use serde_json::{Value, json};

use super::error::FxError;
use super::run::{publication_detail, recorded_identity};
use super::stack::{ADAPTER, CLIENT_NAME, CallsReader, Stack};

/// What an engine of a check hosts. The list only gives the error early: the record decides.
const HOSTED: [&str; 4] = ["engine::", "sandbox::", "configuration::", "compose::"];
const INFO: Duration = Duration::from_secs(30);

fn refused(function_id: &str, worker: &str, why: &str) -> FxError {
    FxError::bad(format!(
        "a step of cases.json calls `{function_id}`: {why}. A step may call only functions of \
         `{worker}`, the worker under test."
    ))
}

/// For the parser: what is wrong with an id, when no worker can have it.
pub fn hosted(function_id: &str) -> Option<&'static str> {
    let is_hosted = HOSTED.iter().any(|prefix| function_id.starts_with(prefix));
    is_hosted.then_some(
        "is of the engine or of the sandbox: a step may call only functions of this worker",
    )
}

/// The name of a worker, or the id of a function, that is of the check itself.
pub fn is_of_check(name: &str) -> bool {
    let worker = name.split("::").next().unwrap_or_default();
    worker == ADAPTER || worker == CLIENT_NAME || worker == "fx"
}

/// Only `worker` has the function, by the record of the run. Read the record before.
pub fn by_record(
    calls: &CallsReader,
    worker: &str,
    function_id: &str,
) -> Result<(String, Option<String>), FxError> {
    let bad = |why: &str| refused(function_id, worker, why);
    if !calls.is_worker_function(function_id) {
        return Err(bad("no worker of the run registered it"));
    }
    if !calls.functions_of(worker).contains(function_id) {
        return Err(bad("it is of another worker, or its worker released it"));
    }
    let (namespace, connection) = recorded_identity(calls, function_id, worker)
        .map_err(|_| bad("more than one worker of the run has it"))?;
    Ok((namespace.to_string(), connection.map(str::to_string)))
}

/// What the engine says of the function is what the record says.
fn by_engine(
    (namespace, connection): &(String, Option<String>),
    worker: &str,
    function_id: &str,
    detail: Value,
) -> Result<(), FxError> {
    publication_detail(
        function_id,
        namespace,
        worker,
        connection.as_deref(),
        detail,
    )
    .map(drop)
    .map_err(|why| refused(function_id, worker, why))
}

/// Just before a call: only `worker` has the function now.
pub async fn check(
    stack: &Stack,
    calls: &CallsReader,
    worker: &str,
    function_id: &str,
) -> Result<(), FxError> {
    let recorded = by_record(calls, worker, function_id)?;
    let asked = json!({ "function_id": function_id, "namespace": recorded.0 });
    let detail = stack
        .call("engine::functions::info", asked, INFO)
        .await
        .map_err(|_| refused(function_id, worker, "the engine does not know who has it"))?;
    by_engine(&recorded, worker, function_id, detail)
}

#[cfg(test)]
mod tests {
    use super::super::stack::Registered;
    use super::*;

    fn registered(worker: &str, function_id: &str) -> Registered {
        serde_json::from_value(json!({
            "function_id": function_id, "namespace": "default", "worker": worker,
            "owner_id": format!("{worker}-1"),
        }))
        .expect("a registration")
    }

    /// The worker under test is `w`. `other` runs with it.
    fn record() -> CallsReader {
        let mut calls = CallsReader::default();
        calls.record(registered("w", "w::f"));
        calls.record(registered("other", "other::f"));
        calls.record(registered("w", "both::f"));
        calls.record(registered("other", "both::f"));
        calls
    }

    #[test]
    fn a_step_calls_only_a_function_of_the_worker_under_test() {
        let calls = record();
        assert!(by_record(&calls, "w", "w::f").is_ok());
        for (id, why) in [
            ("sandbox::run", "no worker of the run registered it"),
            ("configuration::set", "no worker of the run registered it"),
            // With an empty list it would take the function mocks of the check away.
            ("engine::calls::set", "no worker of the run registered it"),
            (
                "engine::functions::info",
                "no worker of the run registered it",
            ),
            // A peer is on an engine of its own: its functions are in no record of the run.
            ("peer::f", "no worker of the run registered it"),
            ("other::f", "of another worker"),
            ("both::f", "more than one worker"),
            ("", "no worker of the run registered it"),
        ] {
            let error = by_record(&calls, "w", id).expect_err(id).to_string();
            assert!(error.contains(why), "{id}: {error}");
            assert!(error.contains("only functions of `w`"), "{id}: {error}");
        }
    }

    /// The record can be older than the engine: another one can have the function now.
    #[test]
    fn the_engine_must_name_the_same_worker() {
        let recorded = by_record(&record(), "w", "w::f").expect("w::f");
        let says = |id: &str, namespace: &str, worker: &str| {
            let detail =
                json!({ "function_id": id, "namespace": namespace, "worker_name": worker });
            by_engine(&recorded, "w", "w::f", detail)
        };
        assert!(says("w::f", "default", "w").is_ok());
        for (id, namespace, worker) in [
            ("w::f", "default", "other"),
            ("w::f", "other", "w"),
            ("w::g", "default", "w"),
        ] {
            let error = says(id, namespace, worker)
                .expect_err("another one")
                .to_string();
            assert!(error.contains("only functions of `w`"), "{error}");
        }
        // A function that the engine hosts has no worker.
        let hosted = json!({ "function_id": "w::f", "namespace": "default" });
        assert!(by_engine(&recorded, "w", "w::f", hosted).is_err());
    }

    #[test]
    fn the_parser_refuses_what_the_engine_hosts() {
        for id in [
            "sandbox::run",
            "configuration::set",
            "engine::calls::set",
            "engine::functions::info",
            "compose::up",
            "compose::update-check",
        ] {
            assert!(hosted(id).is_some(), "{id}");
        }
        assert_eq!(hosted("sandboxes::list"), None);
    }
}
