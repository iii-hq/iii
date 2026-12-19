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
    ConfigPathStep, ConfigReference, MAX_CONFIG_PATH, MAX_CONFIG_REFERENCES, UnlistedReference,
    config_references, first_unlisted_reference, shown_config_names, shown_config_path,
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
    let listed = operator_references(overrides);
    // The engine's arm takes no more: refused here, for good, rather than at each arm.
    if listed.len() > MAX_CONFIG_REFERENCES
        || listed
            .iter()
            .any(|reference| reference.path.len() > MAX_CONFIG_PATH)
    {
        return Err(Refusal::new(
            CONFIG_REFERENCE,
            format!(
                "config_override holds more than {MAX_CONFIG_REFERENCES} ${{VAR}} references, or one \
                 nested deeper than {MAX_CONFIG_PATH} steps"
            ),
        ));
    }
    // A value that does not convert is refused by the injection itself.
    let Some(merged) = stored(merged) else {
        return Ok(());
    };
    let Some(unlisted) = first_unlisted_reference(&merged, &listed.into_iter().collect()) else {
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
             config_override; {}; to drop {}, set the entry without {} (configuration::set)",
            remedy(unlisted),
            it(unlisted),
            it(unlisted)
        )
    };
    Refusal::new(CONFIG_REFERENCE, reason)
}

/// How the operator passes the reference. Only a lone reference at a top-level key is the
/// short form; a nested path is a path, not a key with dots, and an array is replaced whole.
fn it(unlisted: &UnlistedReference) -> &'static str {
    if unlisted.names.len() == 1 {
        "it"
    } else {
        "them"
    }
}

fn remedy(unlisted: &UnlistedReference) -> String {
    let it = it(unlisted);
    // Only a bare `${NAME}` may be written back from its name: a fallback or any other text
    // would change what the engine fills, and the check needs the same string.
    let lone =
        matches!(unlisted.names.as_slice(), [name] if unlisted.value == format!("${{{name}}}"));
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
                None if path.len() > 1 => format!(
                    "to pass {it}, write the same string at {at} in config_override (a nested \
                     mapping, not a key with dots)"
                ),
                None => format!("to pass {it}, write the same string at {at} in config_override"),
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
             config_override (a nested mapping, not a key with dots); to drop it, set the entry \
             without it (configuration::set)"
        );
        // The operator's override of another path does not cover it.
        assert!(refused("a: ${X}\nb: ${Y}", None, Some("a: ${X}")).is_some());
    }

    #[test]
    fn a_reference_the_worker_wrote_back_needs_the_override_still() {
        let shipped = "port: 1";
        let fetched = yaml("port: 2\napi_key: ${SECRET}");
        // (1) and (2): the override holds it, and the worker wrote it back: it passes.
        let overrides = "api_key: ${SECRET}";
        let merged = crate::configuration::merge(fetched.clone(), yaml(overrides));
        assert_eq!(
            operator_only(&merged, Some(&yaml(shipped)), Some(&yaml(overrides))),
            Ok(())
        );
        // (3) and (4): the operator removes it, or moves it: the start is refused.
        for overrides in [None, Some("port: 3"), Some("other: ${SECRET}")] {
            let overrides = overrides.map(yaml);
            let merged = match &overrides {
                Some(overrides) => crate::configuration::merge(fetched.clone(), overrides.clone()),
                None => fetched.clone(),
            };
            let refusal = operator_only(&merged, Some(&yaml(shipped)), overrides.as_ref())
                .expect_err("a stored reference with no override at its path");
            assert_eq!(refusal.code, CONFIG_REFERENCE);
            assert!(
                refusal
                    .reason
                    .starts_with("the stored configuration api_key references ${SECRET}"),
                "{}",
                refusal.reason
            );
        }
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
                 the whole list servers (an array is replaced whole); to drop them, set the \
                 entry without them (configuration::set)"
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
                 config_override; to drop it, set the entry without it (configuration::set)"
            )
        );
    }

    #[test]
    fn a_top_level_string_with_more_than_a_reference_names_the_key() {
        let reason = refused("url: Bearer ${T}", Some("url: Bearer ${T}"), None).unwrap();
        assert_eq!(
            reason,
            "the package default url references ${T}; to pass it, write the same string at url \
             in config_override"
        );
    }

    #[test]
    fn a_reference_with_a_fallback_or_spaces_is_written_as_the_same_string() {
        for value in ["'${T:local}'", "' ${T}'"] {
            let reason = refused(
                &format!("url: {value}"),
                Some(&format!("url: {value}")),
                None,
            )
            .unwrap();
            assert_eq!(
                reason,
                "the package default url references ${T}; to pass it, write the same string at \
                 url in config_override"
            );
        }
    }

    #[test]
    fn more_references_than_the_engine_takes_are_refused_for_good() {
        let many: String = (0..=MAX_CONFIG_REFERENCES)
            .map(|n| format!("k{n}: ${{X}}\n"))
            .collect();
        let reason = refused(&many, None, Some(&many)).unwrap();
        assert!(
            reason.starts_with("config_override holds more than"),
            "{reason}"
        );
        let deep = format!(
            "{}'${{X}}'{}",
            "{a: ".repeat(MAX_CONFIG_PATH + 1),
            "}".repeat(MAX_CONFIG_PATH + 1)
        );
        assert!(refused(&deep, None, Some(&deep)).is_some());
    }

    #[test]
    fn no_value_is_shown() {
        let reason = refused("db: postgres://user:secret@${HOST}/x", None, None).unwrap();
        assert!(!reason.contains("secret"), "{reason}");
        assert!(reason.contains("${HOST}"), "{reason}");
    }
}
