// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! The `${VAR}` references of a sealed run's configuration entry (iii fx). The engine fills a
//! reference from its own environment when a worker reads the value with `configuration::get`,
//! so a sealed run expands only the references that the operator writes in `config_override`.
//! Compose lists them in [`SealArmRequest::config_references`](crate::SealArmRequest); Compose
//! refuses a start, and the engine refuses a read and a write of the run, when the value holds
//! any other.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The configuration name Compose gives a container with no `config_name`:
/// `{namespace}-{container}`. Two namespaces can give one name (`a-b` + `c` and `a` + `b-c`),
/// so the engine keeps an entry that a sealed run writes from the other worker.
pub fn default_config_name(namespace: &str, container: &str) -> String {
    format!("{namespace}-{container}")
}

/// The reference grammar of the engine's configuration store (`ENV_VAR_RE` in
/// `engine/src/workers/configuration/store.rs`): `${NAME}` or `${NAME:default}`, also as a
/// part of a string. The store fills every match, and nothing escapes it.
pub const CONFIG_REFERENCE_PATTERN: &str = r"\$\{([^}:]+)(?::([^}]*))?\}";

/// The code of a refusal by this rule: Compose's refusal of a sealed start, and the engine's
/// refusal of a sealed run's `configuration::set` of its own entry.
pub const FX_SEAL_CONFIG_REFERENCE: &str = "FX_SEAL_CONFIG_REFERENCE";

static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(CONFIG_REFERENCE_PATTERN).expect("the pattern compiles"));

/// The references a run lists at most.
pub const MAX_CONFIG_REFERENCES: usize = 1024;
/// The steps of one reference's path at most.
pub const MAX_CONFIG_PATH: usize = 64;

/// The characters of a key or a variable name that a refusal shows at most.
const SHOWN: usize = 64;

/// One step into a configuration value: a key of an object, or an index of an array.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ConfigPathStep {
    Key(String),
    Index(usize),
}

/// A string of the operator's `config_override` that holds a `${VAR}` reference, at its path in
/// the value as the engine stores it (JSON: a YAML tag is a key, a number key is a string).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigReference {
    pub path: Vec<ConfigPathStep>,
    /// The exact string.
    pub value: String,
}

/// A string of a configuration value with a reference that no [`ConfigReference`] lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlistedReference {
    pub path: Vec<ConfigPathStep>,
    /// The variable names it references, in order, once each.
    pub names: Vec<String>,
    /// The string itself. Never shown: it can hold a value next to the reference.
    pub value: String,
}

/// The variable names that `text` references, in order, once each.
pub fn referenced_names(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for found in REFERENCE.captures_iter(text) {
        let name = found.get(1).map_or("", |name| name.as_str());
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// Every string of `value` that holds a reference, at its path.
pub fn config_references(value: &Value) -> Vec<ConfigReference> {
    let mut found = Vec::new();
    walk(value, &mut Vec::new(), &mut |path, text| {
        if REFERENCE.is_match(text) {
            found.push(ConfigReference {
                path: path.to_vec(),
                value: text.to_owned(),
            });
        }
        None::<()>
    });
    found
}

/// The first string of `value` that holds a reference that `listed` does not hold as the same
/// string at the same path.
pub fn first_unlisted_reference(
    value: &Value,
    listed: &HashSet<ConfigReference>,
) -> Option<UnlistedReference> {
    walk(value, &mut Vec::new(), &mut |path, text| {
        if !REFERENCE.is_match(text)
            || listed.contains(&ConfigReference {
                path: path.to_vec(),
                value: text.to_owned(),
            })
        {
            return None;
        }
        Some(UnlistedReference {
            path: path.to_vec(),
            names: referenced_names(text),
            value: text.to_owned(),
        })
    })
}

fn walk<T>(
    value: &Value,
    path: &mut Vec<ConfigPathStep>,
    check: &mut impl FnMut(&[ConfigPathStep], &str) -> Option<T>,
) -> Option<T> {
    match value {
        Value::String(text) => check(path, text),
        Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
            path.push(ConfigPathStep::Index(index));
            let found = walk(item, path, check);
            path.pop();
            found
        }),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            path.push(ConfigPathStep::Key(key.clone()));
            let found = walk(item, path, check);
            path.pop();
            found
        }),
        _ => None,
    }
}

/// `path` as a reader writes it (`auth.token`, `servers[1].url`), with control characters
/// escaped and each key cut to a few characters.
pub fn shown_config_path(path: &[ConfigPathStep]) -> String {
    let mut out = String::new();
    for step in path {
        match step {
            ConfigPathStep::Index(index) => {
                let _ = write!(out, "[{index}]");
            }
            ConfigPathStep::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(&shown(key));
            }
        }
    }
    out
}

/// `names` as references (`${A}, ${B}`), escaped and cut as [`shown_config_path`] does.
pub fn shown_config_names(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("${{{}}}", shown(name)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn shown(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(SHOWN)
        .flat_map(char::escape_debug)
        .collect();
    if text.chars().nth(SHOWN).is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(name: &str) -> ConfigPathStep {
        ConfigPathStep::Key(name.into())
    }

    #[test]
    fn a_reference_is_what_the_store_fills() {
        assert_eq!(
            referenced_names("Bearer ${T}-${T} ${ORG:acme} $${X} \\${Y}"),
            ["T", "ORG", "X", "Y"]
        );
        for plain in ["$HOME", "${}", "{HOME}", "${HOME", "${:x}"] {
            assert!(referenced_names(plain).is_empty(), "{plain}");
        }
    }

    #[test]
    fn the_listed_string_at_its_path_passes_and_nothing_else() {
        let value = json!({"auth": {"key": "Bearer ${K}"}, "servers": [{"url": "x"}, {"url": "${U}"}], "port": 1});
        let found = config_references(&value);
        assert_eq!(
            found,
            [
                ConfigReference {
                    path: vec![key("auth"), key("key")],
                    value: "Bearer ${K}".into()
                },
                ConfigReference {
                    path: vec![key("servers"), ConfigPathStep::Index(1), key("url")],
                    value: "${U}".into()
                },
            ]
        );
        let listed: HashSet<_> = found.iter().cloned().collect();
        assert_eq!(first_unlisted_reference(&value, &listed), None);

        let unlisted =
            first_unlisted_reference(&value, &found[1..].iter().cloned().collect()).unwrap();
        assert_eq!(unlisted.path, [key("auth"), key("key")]);
        assert_eq!(unlisted.names, ["K"]);
        // The same string at another path, or another string at the path, is not listed.
        let moved = json!({"other": "Bearer ${K}"});
        assert!(first_unlisted_reference(&moved, &listed).is_some());
        let changed = json!({"auth": {"key": "${K}"}});
        assert!(first_unlisted_reference(&changed, &listed).is_some());
        assert!(first_unlisted_reference(&json!("${HOME}"), &HashSet::new()).is_some());
    }

    #[test]
    fn the_wire_form_is_explicit() {
        let reference = ConfigReference {
            path: vec![key("servers"), ConfigPathStep::Index(1), key("url")],
            value: "${U}".into(),
        };
        let wire = json!({"path": ["servers", 1, "url"], "value": "${U}"});
        assert_eq!(serde_json::to_value(&reference).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<ConfigReference>(wire).unwrap(),
            reference
        );
    }

    #[test]
    fn a_shown_path_or_name_is_escaped_and_cut() {
        let path = [key("a\nb"), ConfigPathStep::Index(2), key(&"k".repeat(80))];
        let shown_path = shown_config_path(&path);
        assert!(shown_path.starts_with("a\\nb[2]."), "{shown_path}");
        assert!(shown_path.ends_with('…') && !shown_path.contains('\n'));
        assert_eq!(
            shown_config_names(&["A".into(), "\u{1b}[31m".into()]),
            "${A}, ${\\u{1b}[31m}"
        );
    }
}
