// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: in a sealed start only the operator's `${VAR}` references expand. The engine
//! fills a reference in a configuration value from its own environment when the worker
//! reads the value, so a reference that the package or a stored value brings would give
//! the sealed worker a host value the operator never passed. A reference passes only when
//! `config_override` writes the same string at the same path.

use std::sync::LazyLock;

use regex::Regex;
use serde_yaml::Value;

use super::checks::{CONFIG_REFERENCE, Refusal};

/// The engine configuration store's reference grammar (`ENV_VAR_RE` in
/// `engine/src/workers/configuration/store.rs`): every match in a string is filled from the
/// environment, and nothing escapes it.
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([^}:]+)(?::([^}]*))?\}").unwrap());

/// One step of a path into a value.
#[derive(Clone)]
enum Step<'a> {
    Key(&'a Value),
    Index(usize),
}

/// `Ok` when every `${VAR}` reference in `merged`, the value a sealed start injects, is one
/// that `overrides` writes at the same path. Else the refusal of the first other one, by
/// path and variable names only: never a value.
pub fn operator_only(
    merged: &Value,
    shipped: Option<&Value>,
    overrides: Option<&Value>,
) -> Result<(), Refusal> {
    let mut path = Vec::new();
    walk(merged, &mut path, &mut |path, leaf| {
        let names = references(leaf);
        if names.is_empty() || at(overrides, path).and_then(Value::as_str) == Some(leaf) {
            return Ok(());
        }
        let from_package = at(shipped, path).and_then(Value::as_str) == Some(leaf);
        Err(refusal(&shown(path), &names, from_package))
    })
}

/// The variable names `leaf` references, in order, once each.
fn references(leaf: &str) -> Vec<&str> {
    let mut names: Vec<&str> = Vec::new();
    for found in REFERENCE.captures_iter(leaf) {
        let name = found.get(1).map_or("", |name| name.as_str());
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn walk<'a>(
    value: &'a Value,
    path: &mut Vec<Step<'a>>,
    check: &mut impl FnMut(&[Step<'a>], &str) -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    match value {
        Value::String(leaf) => check(path, leaf),
        Value::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(Step::Index(index));
                walk(item, path, check)?;
                path.pop();
            }
            Ok(())
        }
        Value::Mapping(map) => {
            for (key, item) in map {
                path.push(Step::Key(key));
                walk(item, path, check)?;
                path.pop();
            }
            Ok(())
        }
        Value::Tagged(tagged) => walk(&tagged.value, path, check),
        _ => Ok(()),
    }
}

/// The node of `root` at `path`, when there is one.
fn at<'v>(root: Option<&'v Value>, path: &[Step<'_>]) -> Option<&'v Value> {
    let mut node = root?;
    for step in path {
        if let Value::Tagged(tagged) = node {
            node = &tagged.value;
        }
        node = match (step, node) {
            (Step::Key(key), Value::Mapping(map)) => map.get(*key)?,
            (Step::Index(index), Value::Sequence(items)) => items.get(*index)?,
            _ => return None,
        };
    }
    if let Value::Tagged(tagged) = node {
        node = &tagged.value;
    }
    Some(node)
}

/// `path` as a reader writes it: `auth.token`, `servers[0].url`.
fn shown(path: &[Step<'_>]) -> String {
    let mut out = String::new();
    for step in path {
        match step {
            Step::Index(index) => out.push_str(&format!("[{index}]")),
            Step::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                match key {
                    Value::String(key) => out.push_str(key),
                    other => {
                        out.push_str(serde_yaml::to_string(other).unwrap_or_default().trim_end())
                    }
                }
            }
        }
    }
    if out.is_empty() {
        out.push_str("(the whole value)");
    }
    out
}

fn refusal(path: &str, names: &[&str], from_package: bool) -> Refusal {
    let refs: Vec<String> = names.iter().map(|name| format!("${{{name}}}")).collect();
    let listed = refs.join(", ");
    let remedy = match refs.as_slice() {
        [one] => format!("to pass it, write {path}: {one} in config_override"),
        _ => format!("to pass them, write {path} in config_override with {listed}"),
    };
    let reason = if from_package {
        format!("the package default {path} references {listed}; {remedy}")
    } else {
        format!(
            "the stored configuration {path} references {listed}, and a sealed start expands only \
             config_override; {remedy}"
        )
    };
    Refusal::new(CONFIG_REFERENCE, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(text: &str) -> Value {
        serde_yaml::from_str(text).expect("fixture should parse")
    }

    fn refused(merged: &str, shipped: Option<&str>, overrides: Option<&str>) -> Option<String> {
        let shipped = shipped.map(yaml);
        let overrides = overrides.map(yaml);
        operator_only(&yaml(merged), shipped.as_ref(), overrides.as_ref())
            .err()
            .map(|refusal| {
                assert_eq!(refusal.code, CONFIG_REFERENCE);
                refusal.reason
            })
    }

    #[test]
    fn a_package_default_reference_is_refused_with_the_remedy() {
        let shipped = "token: ${GH_TOKEN}";
        assert_eq!(
            refused(shipped, Some(shipped), None).as_deref(),
            Some(
                "the package default token references ${GH_TOKEN}; to pass it, write token: \
                 ${GH_TOKEN} in config_override"
            )
        );
    }

    #[test]
    fn the_operators_reference_passes() {
        let merged = "token: ${GH_TOKEN}\nport: 1";
        assert_eq!(
            refused(
                merged,
                Some("token: ${GH_TOKEN}"),
                Some("token: ${GH_TOKEN}")
            ),
            None
        );
        assert_eq!(refused("port: 1\nname: plain", Some("port: 1"), None), None);
    }

    #[test]
    fn a_stored_reference_is_refused_whoever_wrote_it() {
        let reason = refused("auth:\n  key: ${API_KEY}", None, None).unwrap();
        assert_eq!(
            reason,
            "the stored configuration auth.key references ${API_KEY}, and a sealed start expands \
             only config_override; to pass it, write auth.key: ${API_KEY} in config_override"
        );
        // The operator's override of another path does not cover it.
        assert!(refused("a: ${X}\nb: ${Y}", None, Some("a: ${X}")).is_some());
    }

    #[test]
    fn a_reference_in_an_array_or_part_of_a_string_is_found() {
        let reason = refused(
            "servers:\n  - url: https://x\n  - url: Bearer ${GH_TOKEN}-${GH_TOKEN} ${ORG:acme}",
            None,
            None,
        )
        .unwrap();
        assert!(
            reason.starts_with(
                "the stored configuration servers[1].url references ${GH_TOKEN}, ${ORG}"
            ),
            "{reason}"
        );
        assert!(
            reason.contains("write servers[1].url in config_override with"),
            "{reason}"
        );
        assert!(!reason.contains("acme"), "a default is a value: {reason}");
        assert!(refused("- [a, '${HOME}']", None, None).is_some());
        // A YAML tag does not hide it, and the operator's tagged leaf covers it.
        assert!(refused("key: !secret ${HOME}", None, None).is_some());
        assert_eq!(
            refused("key: !secret ${HOME}", None, Some("key: !secret ${HOME}")),
            None
        );
    }

    #[test]
    fn an_override_that_changes_the_string_does_not_cover_the_reference() {
        // The merged leaf is not the operator's: a stored value replaced it.
        assert!(refused("url: Bearer ${GH_TOKEN}", None, Some("url: ${GH_TOKEN}")).is_some());
    }

    #[test]
    fn only_what_the_store_fills_is_a_reference() {
        // The store has no escape: `$${X}` and `\\${X}` still hold `${X}`, which it fills.
        assert!(refused("a: $${HOME}", None, None).is_some());
        assert!(refused(r"a: \${HOME}", None, None).is_some());
        // No match, no fill: these pass.
        for plain in ["a: $HOME", "a: ${}", "a: '{HOME}'", "a: ${HOME", "a: 5"] {
            assert_eq!(refused(plain, None, None), None, "{plain}");
        }
    }

    #[test]
    fn no_value_is_shown() {
        let reason = refused("db: postgres://user:secret@${HOST}/x", None, None).unwrap();
        assert!(!reason.contains("secret"), "{reason}");
        assert!(reason.contains("${HOST}"), "{reason}");
    }
}
