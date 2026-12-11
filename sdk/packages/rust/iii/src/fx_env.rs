//! iii fx: the ceiling that iii compose gives the worker.
//!
//! Compose sets `III_FX` for each worker that it starts: a JSON object such as
//! `{"ceiling":"self-declared"}`. The SDK reads it once, when the client is
//! made, and sends it as `fx` in `engine::workers::register`. The engine then
//! counts no grade of the worker's functions above the ceiling. Not set or
//! empty: no `fx`. Any other value stops the worker at the start.
//!
//! The SDK reads it in every [`crate::WorkerIdentityMode`], as `III_ISOLATION`.

use serde_json::{Value, json};

/// The variable. Compose sets it for each worker that it starts.
pub(crate) const FX_ENV: &str = "III_FX";

/// The grades, from the lowest to the highest.
const GRADES: [&str; 4] = ["unknown", "self-declared", "declared", "confirmed"];

/// The `fx` of `engine::workers::register` from the value of `III_FX`
/// (`None`: not set). The error says why any other value is refused.
pub(crate) fn parse(env: Option<&str>) -> Result<Option<Value>, String> {
    let env = match env {
        None | Some("") => return Ok(None),
        Some(env) => env,
    };
    let value: Value = serde_json::from_str(env)
        .map_err(|error| format!("{FX_ENV} is not valid JSON: {error}"))?;
    let Value::Object(object) = &value else {
        return Err(format!(
            r#"{FX_ENV} must be a JSON object such as {{"ceiling":"confirmed"}}, not {value}"#
        ));
    };
    if let Some(key) = object.keys().filter(|key| *key != "ceiling").min() {
        return Err(format!(
            r#"{FX_ENV} has an unknown key {}: the only key is "ceiling""#,
            Value::from(key.as_str())
        ));
    }
    let grades = GRADES.join(", ");
    let Some(ceiling) = object.get("ceiling") else {
        return Err(format!(
            r#"{FX_ENV} has no "ceiling": give one of {grades}"#
        ));
    };
    match ceiling.as_str() {
        Some(grade) if GRADES.contains(&grade) => Ok(Some(json!({ "ceiling": grade }))),
        _ => Err(format!(
            r#"{FX_ENV} "ceiling" must be one of {grades}, not {ceiling}"#
        )),
    }
}

/// Reads `III_FX` once, when the client is made.
///
/// # Panics
///
/// When the value is bad, before any connection, so the worker stops at the
/// start as for a blank namespace.
pub(crate) fn from_env() -> Option<Value> {
    let env = match std::env::var(FX_ENV) {
        Ok(env) => Some(env),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!("{FX_ENV} is not valid JSON: it is not UTF-8")
        }
    };
    parse(env.as_deref()).unwrap_or_else(|error| panic!("{error}"))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// The cases that every SDK runs: `sdk/fixtures/fx/iii-fx-cases.json`.
    #[test]
    fn the_shared_cases() {
        let cases: Value = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../fixtures/fx/iii-fx-cases.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let cases = cases["cases"].as_array().unwrap();
        assert!(cases.len() >= 20);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let got = parse(case.get("env").and_then(Value::as_str));
            match case["expect"].get("error").and_then(Value::as_str) {
                Some(error) => {
                    let message = got.expect_err(name);
                    assert!(message.contains(error), "{name}: {message}");
                }
                None => {
                    let fx = got.unwrap_or_else(|error| panic!("{name}: {error}"));
                    assert_eq!(fx.unwrap_or(Value::Null), case["expect"]["fx"], "{name}");
                }
            }
        }
    }
}
