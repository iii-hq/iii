// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: in a sealed start only the operator's `${VAR}` references expand. The engine
//! fills a reference in a configuration value from its own environment when the worker
//! reads the value, so a reference that the package or a stored value brings would give
//! the sealed worker a host value the operator never passed. A reference passes only when
//! `config_override` writes the same string at the same path. The engine holds the run to
//! the same list ([`operator_references`], sent in the seal's `arm`) on every read.

use iii_sandbox_contract::{
    ConfigPathStep, ConfigReference, UnlistedReference, config_references,
    first_unlisted_reference, shown_config_names, shown_config_path,
};

use super::checks::{CONFIG_REFERENCE, Refusal};

/// The value as the engine stores it: what Compose's `configuration::set` sends.
fn stored(value: &serde_yaml::Value) -> Option<serde_json::Value> {
    serde_json::to_value(value).ok()
}

/// The strings of `config_override` that hold a reference, at their paths in the stored
/// value. A value that does not convert lists none: no reference of it expands.
pub fn operator_references(overrides: Option<&serde_yaml::Value>) -> Vec<ConfigReference> {
    overrides
        .and_then(stored)
        .map(|overrides| config_references(&overrides))
        .unwrap_or_default()
}

/// `Ok` when every `${VAR}` reference in `merged`, the value a sealed start injects, is one
/// that `overrides` writes at the same path. Else the refusal of the first other one, by
/// path and variable names only: never a value.
pub fn operator_only(
    merged: &serde_yaml::Value,
    shipped: Option<&serde_yaml::Value>,
    overrides: Option<&serde_yaml::Value>,
) -> Result<(), Refusal> {
    // A value that does not convert is refused by the injection itself.
    let Some(merged) = stored(merged) else {
        return Ok(());
    };
    let Some(unlisted) = first_unlisted_reference(&merged, &operator_references(overrides)) else {
        return Ok(());
    };
    let from_package = shipped
        .and_then(stored)
        .is_some_and(|shipped| at(&shipped, &unlisted.path) == Some(unlisted.value.as_str()));
    Err(refusal(&unlisted, from_package))
}

/// The string of `root` at `path`, when there is one.
fn at<'v>(root: &'v serde_json::Value, path: &[ConfigPathStep]) -> Option<&'v str> {
    let mut node = root;
    for step in path {
        node = match step {
            ConfigPathStep::Key(key) => node.get(key.as_str())?,
            ConfigPathStep::Index(index) => node.get(*index)?,
        };
    }
    node.as_str()
}

fn refusal(unlisted: &UnlistedReference, from_package: bool) -> Refusal {
    let names = shown_config_names(&unlisted.names);
    let path = if unlisted.path.is_empty() {
        "(the whole value)".to_owned()
    } else {
        shown_config_path(&unlisted.path)
    };
    let reason = if from_package {
        format!(
            "the package default {path} references {names}; {}",
            remedy(unlisted)
        )
    } else {
        format!(
            "the stored configuration {path} references {names}, and a sealed start expands only \
             config_override; {}",
            remedy(unlisted)
        )
    };
    Refusal::new(CONFIG_REFERENCE, reason)
}

/// How the operator passes the reference. Only a lone reference at a top-level key is the
/// short form; a nested path is a path, not a key with dots, and an array is replaced whole.
fn remedy(unlisted: &UnlistedReference) -> String {
    let it = if unlisted.names.len() == 1 {
        "it"
    } else {
        "them"
    };
    let lone = unlisted.names.len() == 1
        && unlisted.value.trim().starts_with("${")
        && unlisted.value.trim().ends_with('}')
        && unlisted.value.matches("${").count() == 1;
    match unlisted.path.as_slice() {
        [] => format!("to pass {it}, write the same value as config_override"),
        [ConfigPathStep::Key(_)] if lone => format!(
            "to pass it, write {}: {} in config_override",
            shown_config_path(&unlisted.path),
            shown_config_names(&unlisted.names)
        ),
        path => {
            let at = shown_config_path(path);
            match path
                .iter()
                .position(|step| matches!(step, ConfigPathStep::Index(_)))
            {
                Some(first) => format!(
                    "to pass {it}, write the same string at {at} in config_override, in the whole \
                     list {} (an array is replaced whole)",
                    shown_config_path(&path[..first])
                ),
                None => format!(
                    "to pass {it}, write the same string at {at} in config_override (a nested \
                     mapping, not a key with dots)"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_yaml::Value;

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
             only config_override; to pass it, write the same string at auth.key in \
             config_override (a nested mapping, not a key with dots)"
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
            reason.ends_with(
                "to pass them, write the same string at servers[1].url in config_override, in \
                 the whole list servers (an array is replaced whole)"
            ),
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
    fn a_reference_that_is_the_whole_value_is_refused() {
        assert_eq!(
            refused("${HOME}", None, None).as_deref(),
            Some(
                "the stored configuration (the whole value) references ${HOME}, and a sealed \
                 start expands only config_override; to pass it, write the same value as \
                 config_override"
            )
        );
    }

    #[test]
    fn no_value_is_shown() {
        let reason = refused("db: postgres://user:secret@${HOST}/x", None, None).unwrap();
        assert!(!reason.contains("secret"), "{reason}");
        assert!(reason.contains("${HOST}"), "{reason}");
    }
}
