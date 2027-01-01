// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Who each worker is: what Compose tells the engine when it starts one, and gives the worker.
//!
//! ```text
//! start ─► engine::identity::issue {worker, token_hash, fx, provides, config} ─► III_TOKEN
//! stop  ─► nothing: the name and the ids wait for it
//! the engine comes back ─► issued again, with the same tokens
//! remove ─► engine::identity::revoke
//! ```
//!
//! A worker starts without one when the user gave it an `III_TOKEN`, when the engine is older, and
//! when the engine is of another user. What that means is the policy of the mesh.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use iii_compose_base::namespace::DEFAULT_NAMESPACE;
use iii_compose_base::operator::{operator_token, worker_token};
use iii_sandbox_contract::TokenHash;
use iii_sdk::{CallRequest, Error};
use serde_json::{Value, json};

use crate::config::{ComposeFile, Container};
use crate::edit::{NewContainer, Source};
use crate::engine::EngineClient;

pub(crate) const TOKEN_ENV: &str = "III_TOKEN";

const ISSUE: &str = "engine::identity::issue";
const REVOKE: &str = "engine::identity::revoke";
const ADD: &str = "engine::identity::add";
/// The fields of an entry that leave the program of a package as it was published.
const PUBLISHED_WITH: [&str; 6] = [
    "config_override",
    "fx",
    "namespace",
    "required",
    "restart",
    "start_after",
];
const WITHIN: Duration = Duration::from_secs(10);

/// What was issued on a connection, by namespace and worker.
pub(crate) type Issued = std::sync::Mutex<BTreeMap<(String, String), Value>>;

/// Gives container `key` its identity: the token goes to `env`, which has its `III_FX`.
pub(crate) async fn issue(
    engine: &EngineClient,
    compose_file: &Path,
    namespace: &str,
    key: &str,
    container: &Container,
    config: &str,
    env: &mut BTreeMap<String, String>,
) {
    let has = |value: Option<&str>| value.is_some_and(|value| !value.trim().is_empty());
    if has(env.get(TOKEN_ENV).map(String::as_str)) || has(std::env::var(TOKEN_ENV).ok().as_deref())
    {
        return;
    }
    let Some(operator) = operator_token() else {
        return;
    };
    let token = worker_token(&operator, namespace, key);
    let folder = crate::build_step::worker_dir(compose_file, key, container);
    let fx: Option<Value> = env
        .get(crate::spawn::FX_ENV)
        .and_then(|fx| serde_json::from_str(fx).ok());
    let input = json!({
        "worker": key,
        "namespace": namespace,
        "token_hash": TokenHash::of(&token),
        "fx": fx,
        "provides": provides(&folder),
        "config": config,
    });
    if call(engine, ISSUE, input.clone()).await {
        engine
            .issued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((namespace.to_owned(), key.to_owned()), input);
        env.insert(TOKEN_ENV.to_owned(), token);
    }
}

/// An engine that started again knows nobody: says it all once more.
pub(crate) async fn issue_again(engine: &EngineClient) {
    let all: Vec<Value> = engine
        .issued
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    for input in all {
        call(engine, ISSUE, input).await;
    }
}

/// How each of `workers` would run, for the engine: with what the request says, and with what `file`
/// says of a worker that it has and the request leaves as it is.
pub(crate) fn as_it_would_run(workers: &[NewContainer], file: Option<&ComposeFile>) -> Vec<Value> {
    let one = |new: &NewContainer| {
        let old = file.and_then(|file| file.containers.get(&new.key));
        let (limited, sealed) = match new.fields.get("fx") {
            Some(fx) => (
                fx.get("allowed_effects")
                    .is_some_and(|sets| !sets.is_null()),
                fx.get("sealed").and_then(serde_yaml::Value::as_bool) == Some(true),
            ),
            None => old.map_or((false, false), |old| {
                (!old.fx.allowed_effects().is_empty(), old.fx.sealed)
            }),
        };
        // With another program or another environment, what runs is not what was published.
        let as_published = new.fields.keys().all(|key| {
            key.as_str()
                .is_some_and(|key| PUBLISHED_WITH.contains(&key))
        });
        json!({
            "worker": new.key,
            "package": matches!(new.source, Source::Package { .. }) && as_published,
            "limited": limited,
            "sealed": sealed,
        })
    };
    workers.iter().map(one).collect()
}

/// Asks the engine whether `by` may have `workers` added. An engine that does not know the
/// question, or that is of another user, asks for nothing.
pub(crate) async fn may_add(
    engine: &EngineClient,
    by: Option<&str>,
    workers: Vec<Value>,
) -> Result<(), Error> {
    let request = CallRequest {
        function_id: ADD.to_owned(),
        payload: json!({"by": by, "workers": workers}),
        action: None,
        timeout_ms: Some(WITHIN.as_millis() as u64),
    };
    let request = request.namespace(DEFAULT_NAMESPACE);
    match engine.client().call(request).await {
        Err(Error::Remote { code, .. }) if code != "WORKER_NOT_CONTAINED" => Ok(()),
        answer => answer.map(|_| ()),
    }
}

/// The worker is gone from the project: its name and its ids are free.
pub(crate) async fn revoke(engine: &EngineClient, namespace: &str, key: &str) {
    let issued = engine
        .issued
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(namespace.to_owned(), key.to_owned()));
    if issued.is_some() && !engine.has_exited() {
        call(
            engine,
            REVOKE,
            json!({"worker": key, "namespace": namespace}),
        )
        .await;
    }
}

/// The first parts of the ids that the `interface.json` in `folder` has.
fn provides(folder: &Path) -> Vec<String> {
    let interface: Option<Value> = std::fs::read(folder.join(crate::fx::target::INTERFACE_FILE))
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok());
    let Some(functions) = interface
        .as_ref()
        .and_then(|all| all["functions"].as_array())
    else {
        return Vec::new();
    };
    let prefixes: BTreeSet<&str> = functions
        .iter()
        .filter_map(|function| Some(function["id"].as_str()?.split_once("::")?.0))
        .collect();
    prefixes.into_iter().map(str::to_owned).collect()
}

/// Whether the engine did it. One that does not is no reason to keep a worker from its start.
async fn call(engine: &EngineClient, function: &str, payload: Value) -> bool {
    let request = CallRequest {
        function_id: function.to_owned(),
        payload,
        action: None,
        timeout_ms: Some(WITHIN.as_millis() as u64),
    };
    engine
        .client()
        .call(request.namespace(DEFAULT_NAMESPACE))
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_asked_for_is_what_would_run() {
        let parse = |input: Value| {
            let input: crate::edit::WorkerInput = serde_json::from_value(input).unwrap();
            as_it_would_run(&[input.parse().unwrap()], None).remove(0)
        };
        let held = json!({"allowed_effects": ["none"], "sealed": true});
        let cases = [
            (json!("./a"), [false, false, false]),
            (json!({"worker": "./a", "fx": held}), [false, true, true]),
            (
                json!({"worker": "./a", "fx": {"sealed": true}}),
                [false, false, true],
            ),
            (json!("state"), [true, false, false]),
            (
                json!({"worker": "state", "scripts": {"run": "sh"}}),
                [false, false, false],
            ),
            (
                json!({"worker": "state", "environment": {"LD_PRELOAD": "a"}}),
                [false, false, false],
            ),
        ];
        for (input, expected) in cases {
            let said = parse(input.clone());
            let found = ["package", "limited", "sealed"].map(|key| said[key] == json!(true));
            assert_eq!(found, expected, "{input}");
        }
    }

    #[test]
    fn a_worker_provides_what_its_interface_says() {
        let folder = tempfile::tempdir().unwrap();
        assert!(provides(folder.path()).is_empty());
        let text = json!({"functions": [
            {"id": "state::get"}, {"id": "state::set"}, {"id": "other::x"}, {"id": "alone"}
        ]});
        std::fs::write(folder.path().join("interface.json"), text.to_string()).unwrap();
        assert_eq!(provides(folder.path()), ["other", "state"]);
    }
}
