// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `${VAR}` and `${VAR:default}` in configuration values.

use std::env;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// Regex matching a single `${VAR}` / `${VAR:default}` reference. The class
/// `[^}:]+` / `[^}]*` mirrors `EngineConfig::expand_env_vars`
/// (`engine/src/workers/config.rs`) and the console's `env-template.ts`
/// parser, so all three readers agree on the grammar.
/// The grammar is the sealed-run contract's: a sealed run's read expands only the references
/// that its operator lists, by this same pattern (iii fx).
static ENV_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(iii_sandbox_contract::CONFIG_REFERENCE_PATTERN).unwrap());

/// Matches a string that is a single whole `${...}` placeholder (optionally
/// padded by whitespace) and nothing else. Only such "lone" placeholders get
/// scalar type-coercion after substitution — mirroring how an unquoted YAML
/// scalar (`port: ${HTTP_PORT:3111}`) used to infer its type back when
/// `config.yaml` expanded env vars on raw text *before* parsing. Mixed /
/// embedded templates (surrounding text or multiple placeholders) stay strings.
static LONE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\$\{[^}]*\}\s*$").unwrap());

/// Non-panicking env-var substitution for one string. Mirrors the legacy
/// worker CLI's `expand_env_vars`: on a missing
/// var with no default, the var name is recorded in `missing` and the literal
/// `${VAR}` is left in place so partial output stays usable. The engine-only
/// `__III_ENGINE_VERSION__` sentinel default is honored (config.rs parity).
///
/// Unlike `EngineConfig::expand_env_vars` this NEVER panics — the configuration
/// worker's read/boot paths must surface a missing var as a loggable error, not
/// brick the engine.
fn expand_leaf(s: &str, missing: &mut Vec<String>) -> String {
    ENV_VAR_RE
        .replace_all(s, |caps: &regex::Captures| {
            let var_name = &caps[1];
            let default_value = caps.get(2).map(|m| m.as_str());
            match env::var(var_name) {
                Ok(value) => value,
                Err(_) => match default_value {
                    Some("__III_ENGINE_VERSION__") => env!("CARGO_PKG_VERSION").to_string(),
                    Some(default) => default.to_string(),
                    None => {
                        missing.push(var_name.to_string());
                        caps[0].to_string()
                    }
                },
            }
        })
        .to_string()
}

/// Expand one string leaf, coercing scalar types when the original is a lone
/// `${...}` placeholder. The substituted text of a lone placeholder is
/// re-parsed as a YAML 1.2 scalar (`serde_yaml`) so `"8080"`→`8080`,
/// `"true"`→`true`, while bare words / `007` / `on`/`off` stay strings — the
/// same type inference unquoted YAML applied to the legacy `config.yaml` reader.
///
/// IMPORTANT: keep this coercion in lock-step with the console's
/// `coerceScalar` in
/// `workers/console/web/.../schema-form/validate.ts`, or UI and engine will
/// disagree about which env-driven values are valid.
fn expand_string(s: &str, missing: &mut Vec<String>) -> Value {
    let substituted = expand_leaf(s, missing);
    if LONE_PLACEHOLDER.is_match(s) {
        let trimmed = substituted.trim();
        // `${X:}` (empty default) keeps an empty string; YAML would read "" as null.
        if trimmed.is_empty() {
            return Value::String(substituted);
        }
        if let Ok(parsed) = serde_yaml::from_str::<Value>(trimmed) {
            return parsed;
        }
    }
    Value::String(substituted)
}

/// Walk a JSON value, replacing every string leaf with its env-expanded +
/// type-coerced form (`${VAR:default}` → process env or default). Maps and
/// arrays are walked recursively; non-string scalars pass through unchanged.
///
/// Returns the expanded value plus the list of `${VAR}` references that had no
/// env value and no default (deduplicated by occurrence order). A non-empty
/// list means the value cannot be fully evaluated: read/boot callers must log
/// an ERROR and skip loading rather than handing back a value still carrying
/// literal `${VAR}` text.
pub fn expand_value(v: &Value) -> (Value, Vec<String>) {
    let mut missing: Vec<String> = Vec::new();
    let expanded = expand_value_inner(v, &mut missing);
    (expanded, missing)
}

fn expand_value_inner(v: &Value, missing: &mut Vec<String>) -> Value {
    match v {
        Value::String(s) => expand_string(s, missing),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|i| expand_value_inner(i, missing))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out: Map<String, Value> = Map::with_capacity(map.len());
            for (k, val) in map {
                out.insert(k.clone(), expand_value_inner(val, missing));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Whether a string leaf of `v` holds a `${VAR}` reference: what [`expand_value`] would
/// fill from the engine's environment.
pub fn holds_placeholder(v: &Value) -> bool {
    match v {
        Value::String(s) => ENV_VAR_RE.is_match(s),
        Value::Array(items) => items.iter().any(holds_placeholder),
        Value::Object(map) => map.values().any(holds_placeholder),
        _ => false,
    }
}
