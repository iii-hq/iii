//! Resolves `engine::workers::register`'s `fx` once, before connecting.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// The variable. Compose sets it for each worker that it starts.
const FX_ENV: &str = "III_FX";
const CEILINGS: [&str; 4] = ["unknown", "self-declared", "declared", "confirmed"];
const EFFECT_SET_GRADES: [&str; 5] = [
    "self-declared",
    "declared",
    "confirmed",
    "enforced",
    "proven",
];

fn parse(env: Option<&str>) -> Result<Option<Map<String, Value>>, String> {
    let env = match env {
        None | Some("") => return Ok(None),
        Some(env) => env,
    };
    let value: Value = serde_json::from_str(env)
        .map_err(|error| format!("{FX_ENV} is not valid JSON: {error}"))?;
    let Value::Object(object) = value else {
        return Err(format!(
            r#"{FX_ENV} must be a JSON object such as {{"ceiling":"confirmed"}}, not {value}"#
        ));
    };
    if let Some(key) = object
        .keys()
        .filter(|key| !matches!(key.as_str(), "ceiling" | "allowed_effects"))
        .min()
    {
        return Err(format!(
            r#"{FX_ENV} has an unknown key {}: the only keys are "ceiling" and "allowed_effects""#,
            Value::from(key.as_str())
        ));
    }
    if object.is_empty() {
        return Err(format!(
            r#"{FX_ENV} must contain "ceiling" or "allowed_effects""#
        ));
    }
    if let Some(ceiling) = object.get("ceiling") {
        if !ceiling
            .as_str()
            .is_some_and(|grade| CEILINGS.contains(&grade))
        {
            let grades = CEILINGS.join(", ");
            return Err(format!(
                r#"{FX_ENV} "ceiling" must be one of {grades}, not {ceiling}"#
            ));
        }
    }
    if let Some(allowed_effects) = object.get("allowed_effects") {
        validate_effect_sets(allowed_effects)
            .map_err(|error| format!(r#"{FX_ENV} "allowed_effects" {error}"#))?;
    }
    Ok(Some(object))
}

fn option_effect_sets(fx: Value) -> Result<Value, String> {
    if let Value::Object(mut object) = fx {
        if object.len() == 1 {
            if let Some(allowed_effects) = object.remove("allowed_effects") {
                validate_effect_sets(&allowed_effects)
                    .map_err(|error| format!(r#"InitOptions.fx "allowed_effects" {error}"#))?;
                return Ok(allowed_effects);
            }
        }
    }
    Err(r#"InitOptions.fx must be an object with only a "allowed_effects" key"#.to_owned())
}

/// Resolve once in every identity mode. Invalid input panics before the connection starts.
/// `option` is owned by the client initialization, so no caller mutation can change it.
pub(crate) fn resolve(option: Option<Value>) -> Option<Value> {
    let env = match std::env::var(FX_ENV) {
        Ok(env) => Some(env),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!("{FX_ENV} is not valid JSON: it is not UTF-8")
        }
    };
    resolve_sources(env.as_deref(), option).unwrap_or_else(|error| panic!("{error}"))
}

fn resolve_sources(env: Option<&str>, option: Option<Value>) -> Result<Option<Value>, String> {
    let mut fx = parse(env)?;
    if let Some(option) = option {
        let allowed_effects = option_effect_sets(option)?;
        let fx = fx.get_or_insert_with(Map::new);
        if fx.contains_key("allowed_effects") {
            tracing::warn!("III_FX effect sets override InitOptions.fx effect sets");
        } else {
            fx.insert("allowed_effects".to_owned(), allowed_effects);
        }
    }
    Ok(fx.map(Value::Object))
}

// Mirror iii-fx-policy's input rules without depending on that workspace crate.
// The SDK forwards the original JSON, including grant order and empty lists.
fn validate_effect_sets(value: &Value) -> Result<(), String> {
    let allowed_effects = value
        .as_array()
        .filter(|allowed_effects| !allowed_effects.is_empty())
        .ok_or_else(|| "must be a nonempty array".to_owned())?;
    let mut names = HashSet::with_capacity(allowed_effects.len());
    for (i, effect_set) in allowed_effects.iter().enumerate() {
        let name = validate_effect_set(effect_set).map_err(|error| format!("[{i}]: {error}"))?;
        if !names.insert(name) {
            return Err(format!("[{i}]: duplicate effect set name {name:?}"));
        }
    }
    Ok(())
}

fn validate_effect_set(value: &Value) -> Result<&str, String> {
    let effect_set = value.as_object().ok_or("must be an object")?;
    if let Some(key) = effect_set
        .keys()
        .find(|key| !matches!(key.as_str(), "name" | "grade" | "effects" | "unknown"))
    {
        return Err(format!("unknown effect set key {key:?}"));
    }
    let name = effect_set
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| name_ok(name))
        .ok_or("name must match [a-z0-9][a-z0-9_.-]*")?;
    effect_set
        .get("grade")
        .and_then(Value::as_str)
        .filter(|grade| EFFECT_SET_GRADES.contains(grade))
        .ok_or("grade must be self-declared, declared, confirmed, enforced or proven")?;
    let effects = effect_set
        .get("effects")
        .and_then(Value::as_object)
        .ok_or("effects must be an object")?;
    for (key, value) in effects {
        match key.as_str() {
            "read" | "write" | "delete" => validate_grant(value, selector_ok),
            "connects" => validate_grant(value, connection_ok),
            "io" if value.as_bool() == Some(true) => Ok(()),
            "io" => Err("must be true when present".to_owned()),
            _ => return Err(format!("unknown effects key {key:?}")),
        }
        .map_err(|error| format!("effects.{key} {error}"))?;
    }
    if let Some(unknown) = effect_set.get("unknown") {
        validate_grant(unknown, function_id_ok).map_err(|error| format!("unknown {error}"))?;
    }
    Ok(name)
}

fn validate_grant(value: &Value, item_ok: fn(&str) -> bool) -> Result<(), String> {
    if value.as_str() == Some("all") {
        return Ok(());
    }
    let items = value.as_array().ok_or(r#"must be "all" or an array"#)?;
    let mut seen = HashSet::with_capacity(items.len());
    for item in items {
        let name = item
            .as_str()
            .filter(|name| item_ok(name))
            .ok_or_else(|| format!("contains invalid entry {item}"))?;
        if !seen.insert(name) {
            return Err(format!("contains duplicate entry {name:?}"));
        }
    }
    Ok(())
}

fn name_ok(value: &str) -> bool {
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let mut bytes = value.bytes();
    bytes.next().is_some_and(is_alnum)
        && bytes.all(|b| is_alnum(b) || matches!(b, b'_' | b'.' | b'-'))
}

fn selector_ok(value: &str) -> bool {
    match value.split_once(':') {
        // Like the policy's EffectName, a qualified selector only constrains colons.
        Some((worker, kind)) => !worker.is_empty() && !kind.is_empty() && !kind.contains(':'),
        None => name_ok(value),
    }
}

fn connection_ok(value: &str) -> bool {
    value.split_once(':').is_some_and(|(worker, variable)| {
        name_ok(worker)
            && !variable.is_empty()
            && variable
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    })
}

pub(crate) fn function_id_ok(value: &str) -> bool {
    let mut segments = value.split("::");
    segments.clone().nth(1).is_some()
        && segments.all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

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
                    assert_eq!(
                        fx.map(Value::Object).unwrap_or(Value::Null),
                        case["expect"]["fx"],
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn policy_names_and_grades_are_distinct_from_earned_ceilings() {
        let allowed_effects = json!([{"name":"0.a_b-c", "grade":"proven", "effects":{
            "delete":["A B:Kind"], "write":"all", "read":["0.a_b-c"], "connects":["0.a_b-c:Var_1.-"]
        }, "unknown":["A_::0-::c"]}]);
        assert_eq!(
            option_effect_sets(json!({"allowed_effects":allowed_effects})),
            Ok(allowed_effects.clone())
        );
        for ceiling in ["enforced", "proven"] {
            let env = json!({"ceiling":ceiling, "allowed_effects":allowed_effects}).to_string();
            assert!(
                parse(Some(&env))
                    .unwrap_err()
                    .contains(r#"III_FX "ceiling""#)
            );
        }
    }

    #[test]
    #[tracing_test::traced_test]
    fn override_warning_only_follows_valid_conflicting_input() {
        let fx =
            json!({"allowed_effects":[{"name":"effect_set", "grade":"confirmed", "effects":{}}]});
        let env = fx.to_string();
        assert!(resolve_sources(Some(&env), Some(json!({"allowed_effects":null}))).is_err());
        assert!(resolve_sources(Some(&env), None).is_ok());
        assert!(resolve_sources(Some(r#"{"ceiling":"declared"}"#), Some(fx.clone())).is_ok());
        assert!(resolve_sources(Some(&env), Some(fx)).is_ok());
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| {
                    line.contains("WARN")
                        && line.contains("III_FX effect sets override InitOptions.fx effect sets")
                })
                .count();
            if warnings == 1 {
                Ok(())
            } else {
                Err(format!("expected one FX override warning, got {warnings}"))
            }
        });
    }

    #[test]
    fn invalid_effect_sets_are_refused_in_both_sources() {
        for (key, value) in [
            ("name", Value::Null),
            ("grade", Value::Null),
            ("effects", Value::Null),
            ("effects", json!({"read":null})),
            ("effects", json!({"delete":[true]})),
            ("effects", json!({"write":["a:b:c"]})),
            ("effects", json!({"io":null})),
            ("effects", json!({"connects":["Upper:VAR"]})),
            ("effects", json!({"connects":["lower:has space"]})),
            ("unknown", Value::Null),
            ("unknown", json!(["a::b.c"])),
            ("unknown", json!(["a::::c"])),
            ("unknown", json!(["a::b", "a::b"])),
        ] {
            let mut effect_set = json!({"name":"effect_set", "grade":"confirmed", "effects":{}});
            effect_set[key] = value;
            let fx = json!({"allowed_effects":[effect_set]});
            assert!(
                parse(Some(&fx.to_string()))
                    .unwrap_err()
                    .contains(r#"III_FX "allowed_effects""#),
                "{fx}"
            );
            assert!(
                option_effect_sets(fx.clone())
                    .unwrap_err()
                    .contains(r#"InitOptions.fx "allowed_effects""#),
                "{fx}"
            );
        }
    }
}
