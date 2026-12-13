//! Resolves `engine::workers::register`'s `fx` once, before connecting.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// The variable. Compose sets it for each worker that it starts.
const FX_ENV: &str = "III_FX";
const CEILINGS: [&str; 4] = ["unknown", "self-declared", "declared", "confirmed"];
const TIER_GRADES: [&str; 5] = [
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
        .filter(|key| !matches!(key.as_str(), "ceiling" | "tiers"))
        .min()
    {
        return Err(format!(
            r#"{FX_ENV} has an unknown key {}: the only keys are "ceiling" and "tiers""#,
            Value::from(key.as_str())
        ));
    }
    if object.is_empty() {
        return Err(format!(r#"{FX_ENV} must contain "ceiling" or "tiers""#));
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
    if let Some(tiers) = object.get("tiers") {
        validate_tiers(tiers).map_err(|error| format!(r#"{FX_ENV} "tiers" {error}"#))?;
    }
    Ok(Some(object))
}

fn option_tiers(fx: Value) -> Result<Value, String> {
    if let Value::Object(mut object) = fx {
        if object.len() == 1 {
            if let Some(tiers) = object.remove("tiers") {
                validate_tiers(&tiers)
                    .map_err(|error| format!(r#"InitOptions.fx "tiers" {error}"#))?;
                return Ok(tiers);
            }
        }
    }
    Err(r#"InitOptions.fx must be an object with only a "tiers" key"#.to_owned())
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
        let tiers = option_tiers(option)?;
        let fx = fx.get_or_insert_with(Map::new);
        if fx.contains_key("tiers") {
            tracing::warn!("III_FX tiers override InitOptions.fx tiers");
        } else {
            fx.insert("tiers".to_owned(), tiers);
        }
    }
    Ok(fx.map(Value::Object))
}

// Mirror iii-fx-policy's input rules without depending on that workspace crate.
// The SDK forwards the original JSON, including grant order and empty lists.
fn validate_tiers(value: &Value) -> Result<(), String> {
    let tiers = value
        .as_array()
        .filter(|tiers| !tiers.is_empty())
        .ok_or_else(|| "must be a nonempty array".to_owned())?;
    let mut names = HashSet::with_capacity(tiers.len());
    for (i, tier) in tiers.iter().enumerate() {
        let name = validate_tier(tier).map_err(|error| format!("[{i}]: {error}"))?;
        if !names.insert(name) {
            return Err(format!("[{i}]: duplicate tier name {name:?}"));
        }
    }
    Ok(())
}

fn validate_tier(value: &Value) -> Result<&str, String> {
    let tier = value.as_object().ok_or("must be an object")?;
    if let Some(key) = tier
        .keys()
        .find(|key| !matches!(key.as_str(), "name" | "grade" | "effects" | "unknown"))
    {
        return Err(format!("unknown tier key {key:?}"));
    }
    let name = tier
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| name_ok(name))
        .ok_or("name must match [a-z0-9][a-z0-9_.-]*")?;
    validate_limit(tier)?;
    Ok(name)
}

/// Check the wire shape; named bounds are resolved only by the engine.
pub(crate) fn validate_bound(value: &Value) -> Result<(), String> {
    if value.as_str().is_some_and(name_ok) {
        return Ok(());
    }
    let bound = value
        .as_object()
        .ok_or("must be a tier name or an inline object")?;
    if let Some(key) = bound
        .keys()
        .find(|key| !matches!(key.as_str(), "grade" | "effects" | "unknown"))
    {
        return Err(format!("unknown bound key {key:?}"));
    }
    validate_limit(bound)
}

fn validate_limit(tier: &Map<String, Value>) -> Result<(), String> {
    tier.get("grade")
        .and_then(Value::as_str)
        .filter(|grade| TIER_GRADES.contains(grade))
        .ok_or("grade must be self-declared, declared, confirmed, enforced or proven")?;
    let effects = tier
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
    if let Some(unknown) = tier.get("unknown") {
        validate_grant(unknown, function_id_ok).map_err(|error| format!("unknown {error}"))?;
    }
    Ok(())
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
        let tiers = json!([{"name":"0.a_b-c", "grade":"proven", "effects":{
            "delete":["A B:Kind"], "write":"all", "read":["0.a_b-c"], "connects":["0.a_b-c:Var_1.-"]
        }, "unknown":["A_::0-::c"]}]);
        assert_eq!(option_tiers(json!({"tiers":tiers})), Ok(tiers.clone()));
        for ceiling in ["enforced", "proven"] {
            let env = json!({"ceiling":ceiling, "tiers":tiers}).to_string();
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
        let fx = json!({"tiers":[{"name":"tier", "grade":"confirmed", "effects":{}}]});
        let env = fx.to_string();
        assert!(resolve_sources(Some(&env), Some(json!({"tiers":null}))).is_err());
        assert!(resolve_sources(Some(&env), None).is_ok());
        assert!(resolve_sources(Some(r#"{"ceiling":"declared"}"#), Some(fx.clone())).is_ok());
        assert!(resolve_sources(Some(&env), Some(fx)).is_ok());
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| {
                    line.contains("WARN")
                        && line.contains("III_FX tiers override InitOptions.fx tiers")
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
    fn invalid_tiers_are_refused_in_both_sources() {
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
            let mut tier = json!({"name":"tier", "grade":"confirmed", "effects":{}});
            tier[key] = value;
            let fx = json!({"tiers":[tier]});
            assert!(
                parse(Some(&fx.to_string()))
                    .unwrap_err()
                    .contains(r#"III_FX "tiers""#),
                "{fx}"
            );
            assert!(
                option_tiers(fx.clone())
                    .unwrap_err()
                    .contains(r#"InitOptions.fx "tiers""#),
                "{fx}"
            );
        }
    }
}
