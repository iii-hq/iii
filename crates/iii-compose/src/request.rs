// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The request of a function the daemon serves, as the engine delivers it.
//!
//! The engine adds `_caller_worker_id` at the top level of the payload of every call that a
//! worker makes (`iii call` is a worker too). [`decode`] drops that one field and then decodes,
//! so a strict request (`#[serde(deny_unknown_fields)]`) still refuses every other unknown
//! field. A sandbox adapter reads its `worker::*` requests the same way (see
//! `iii_sandbox_contract::worker`).
//!
//! Each function that the daemon serves to callers (`fx::*`, `compose::*`) takes its payload as a
//! `Value` and decodes it here. A request that does not decode is then an error with the
//! function's own code. Through the SDK's typed handler it was an `invocation_failed` with a Rust
//! backtrace. (The private progress source of `operation.rs` stays typed: only the daemon calls
//! it.)

use serde::de::DeserializeOwned;
use serde_json::Value;

/// The field that the engine adds to the payload of a call from a worker.
pub(crate) const ENGINE_CALLER_FIELD: &str = "_caller_worker_id";

/// The connection that a call is from, when it is from one.
pub(crate) fn caller(input: &Value) -> Option<String> {
    Some(input.get(ENGINE_CALLER_FIELD)?.as_str()?.to_owned())
}

/// The payload of a call to `function_id` as a `T`, without [`ENGINE_CALLER_FIELD`]. The error
/// is the message for the caller.
pub(crate) fn decode<T: DeserializeOwned>(
    function_id: &str,
    mut input: Value,
) -> Result<T, String> {
    if let Some(fields) = input.as_object_mut() {
        fields.remove(ENGINE_CALLER_FIELD);
    }
    serde_json::from_value(input)
        .map_err(|error| format!("the request of {function_id} is not valid: {error}"))
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        file: Option<String>,
    }

    #[test]
    fn drops_the_engine_caller_field_and_refuses_any_other_unknown_field() {
        let stamped = json!({ "file": "a.yaml", ENGINE_CALLER_FIELD: "w-1" });
        assert_eq!(
            decode::<Strict>("t::f", stamped),
            Ok(Strict {
                file: Some("a.yaml".into())
            })
        );

        let typo = json!({ "fil": "a.yaml", ENGINE_CALLER_FIELD: "w-1" });
        let error = decode::<Strict>("t::f", typo).unwrap_err();
        assert!(
            error.starts_with("the request of t::f is not valid: "),
            "{error}"
        );
        assert!(error.contains("unknown field `fil`"), "{error}");
    }

    #[test]
    fn drops_the_field_only_at_the_top_level() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Outer {
            inner: Strict,
        }
        let nested = json!({ "inner": { ENGINE_CALLER_FIELD: "w-1" } });
        let error = decode::<Outer>("t::f", nested).unwrap_err();
        assert!(
            error.contains("unknown field `_caller_worker_id`"),
            "{error}"
        );
    }

    #[test]
    fn a_payload_that_does_not_decode_is_an_error() {
        let error = decode::<Strict>("t::f", json!("a.yaml")).unwrap_err();
        assert!(
            error.starts_with("the request of t::f is not valid: "),
            "{error}"
        );
    }
}
