// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The place of an effect that names a key: an env, or a key of the
//! configuration. The list has the value of the compose file, or the default of
//! the type. The check sees the value of the test (`test_host`, `test_folder`).

use serde::{Deserialize, Serialize};

use super::json::{Json, Obj, py_str};
use super::judge::Found;

/// What a worker gets: `{"env": {...}, "config": {...}}`, from the compose file
/// or from its `cases.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Given {
    #[serde(default)]
    pub env: Json,
    #[serde(default)]
    pub config: Json,
}

impl Given {
    fn part(&self, what: &str) -> &Json {
        match what {
            "env" => &self.env,
            _ => &self.config,
        }
    }
}

/// A configuration with another one over it, as compose merges a
/// `config_override` (see [`crate::configuration::merge`]).
pub fn over(base: &Json, top: &Json) -> Json {
    yaml_to_json(&crate::configuration::merge(
        json_to_yaml(base),
        json_to_yaml(top),
    ))
}

fn json_to_yaml(value: &Json) -> serde_yaml::Value {
    match value {
        Json::Null => serde_yaml::Value::Null,
        Json::Bool(value) => serde_yaml::Value::Bool(*value),
        Json::Number(number) => {
            if let Some(n) = number.as_u64() {
                serde_yaml::Value::Number(n.into())
            } else if let Some(n) = number.as_i64() {
                serde_yaml::Value::Number(n.into())
            } else {
                serde_yaml::Value::Number(number.as_f64().unwrap_or(f64::NAN).into())
            }
        }
        Json::String(text) => serde_yaml::Value::String(text.clone()),
        Json::Array(items) => serde_yaml::Value::Sequence(items.iter().map(json_to_yaml).collect()),
        Json::Object(map) => serde_yaml::Value::Mapping(
            map.iter()
                .map(|(key, value)| (serde_yaml::Value::String(key.clone()), json_to_yaml(value)))
                .collect(),
        ),
    }
}

pub(crate) fn yaml_to_json(value: &serde_yaml::Value) -> Json {
    match value {
        serde_yaml::Value::Null => Json::Null,
        serde_yaml::Value::Bool(value) => Json::Bool(*value),
        serde_yaml::Value::Number(number) => {
            if let Some(n) = number.as_u64() {
                Json::from(n)
            } else if let Some(n) = number.as_i64() {
                Json::from(n)
            } else {
                number
                    .as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map_or(Json::Null, Json::Number)
            }
        }
        serde_yaml::Value::String(text) => Json::String(text.clone()),
        serde_yaml::Value::Sequence(items) => Json::Array(items.iter().map(yaml_to_json).collect()),
        serde_yaml::Value::Mapping(map) => Json::Object(
            map.iter()
                .map(|(key, value)| {
                    let key = match key {
                        serde_yaml::Value::String(text) => text.clone(),
                        other => serde_yaml::to_string(other)
                            .unwrap_or_default()
                            .trim_end()
                            .to_string(),
                    };
                    (key, yaml_to_json(value))
                })
                .collect(),
        ),
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(&tagged.value),
    }
}

/// Each value of a configuration, with its key: `("log_service.url", "https://logs.example")`.
pub fn leaves(config: &Json) -> Vec<(String, Json)> {
    let mut out = Vec::new();
    collect_leaves(config, "", &mut out);
    out
}

fn collect_leaves(config: &Json, path: &str, out: &mut Vec<(String, Json)>) {
    let Some(map) = config.as_obj() else {
        return;
    };
    for (key, value) in map {
        match value {
            Json::Object(_) => collect_leaves(value, &format!("{path}{key}."), out),
            _ => out.push((format!("{path}{key}"), value.clone())),
        }
    }
}

/// The value of an env, or of a key of the configuration. `Json::Null` when none.
pub fn value_at(given: &Given, what: &str, key: &Json) -> Json {
    let Some(key) = key.as_str() else {
        return Json::Null;
    };
    // The last one, as `dict(leaves(...))` keeps it.
    leaves(given.part(what))
        .into_iter()
        .rev()
        .find(|(path, _)| path == key)
        .map_or(Json::Null, |(_, value)| value)
}

/// What gives the place of an effect that is not fixed: `("env", key)` or `("config", key)`.
pub fn given_by(effect: &Obj) -> Option<(&'static str, &Json)> {
    ["env", "config"]
        .into_iter()
        .find_map(|what| effect.get(what).map(|key| (what, key)))
}

/// The port of a URL whose value names none, by scheme. The check and the seal
/// (`fx::seal`) read this one table, so both find the same address.
pub const SCHEME_PORTS: [(&str, u16); 2] = [("http", 80), ("https", 443)];

/// Why a value gives no address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressProblem {
    /// No host, or not a URL or `host:port`.
    NotAnAddress,
    /// A host with no port, and a scheme that [`SCHEME_PORTS`] does not have.
    NoPort,
}

/// The host and the port in the value of an env, or of a key of the
/// configuration: a URL, or `host:port` (`urllib.parse.urlsplit`). Or None.
pub fn address_of(value: &Json) -> Option<(String, u16)> {
    address_parts(value.as_str()?).ok()
}

/// [`address_of`] of a text, with the reason when it gives no address.
pub fn address_parts(text: &str) -> Result<(String, u16), AddressProblem> {
    let text = if text.contains("//") {
        text.to_string()
    } else {
        format!("//{text}")
    };
    let (scheme, host, port) = split_url(&text).ok_or(AddressProblem::NotAnAddress)?;
    let host = host
        .filter(|host| !host.is_empty())
        .ok_or(AddressProblem::NotAnAddress)?;
    let port = match port {
        Some(port) if port != 0 => port,
        _ => SCHEME_PORTS
            .iter()
            .find(|(name, _)| *name == scheme)
            .map(|(_, port)| *port)
            .ok_or(AddressProblem::NoPort)?,
    };
    Ok((host.to_lowercase(), port))
}

/// The scheme, the host name and the port of a URL as `urlsplit` reads them. None
/// where Python raises a ValueError: a bracket alone, a port that is no number
/// or out of range.
fn split_url(url: &str) -> Option<(String, Option<String>, Option<u16>)> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut scheme = String::new();
    let mut rest = url.as_str();
    if let Some(colon) = url.find(':')
        && colon > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..colon]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        scheme = url[..colon].to_lowercase();
        rest = &url[colon + 1..];
    }
    let Some(after) = rest.strip_prefix("//") else {
        return Some((scheme, None, None));
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let netloc = &after[..end];
    if netloc.contains('[') != netloc.contains(']') {
        return None;
    }
    let info = netloc.rsplit_once('@').map_or(netloc, |(_, info)| info);
    let (host, port) = match info.split_once('[') {
        Some((_, bracketed)) => {
            let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (host, after.split_once(':').map_or("", |(_, port)| port))
        }
        None => info.split_once(':').unwrap_or((info, "")),
    };
    let port = if port.is_empty() {
        None
    } else if port.bytes().all(|b| b.is_ascii_digit()) {
        Some(
            port.trim_start_matches('0')
                .parse::<u16>()
                .ok()
                .or_else(|| {
                    // All zeros is 0; more digits than a port has is out of range.
                    port.bytes().all(|b| b == b'0').then_some(0)
                })?,
        )
    } else {
        return None;
    };
    let host = (!host.is_empty()).then(|| match host.split_once('%') {
        Some((name, zone)) => format!("{}%{zone}", name.to_lowercase()),
        None => host.to_lowercase(),
    });
    Some((scheme, host, port))
}

/// Gives its host and its port to each type that names a key in their place.
/// The list has the address of `real` (the compose file), or the default of the
/// type; the check uses the address of `test`. A type with no address in either
/// is not readable.
pub fn resolve_addresses(types: &mut [Found], real: &Given, test: &Given) {
    for found in types {
        let Some(effect) = found.effect.as_mut() else {
            continue;
        };
        let Some((what, key)) = given_by(effect).map(|(what, key)| (what, key.clone())) else {
            continue;
        };
        if effect.contains_key("folder") || effect.contains_key("file") {
            continue;
        }
        let value = value_at(real, what, &key);
        let at_real = if value.is_null() {
            address_of(effect.get("default").unwrap_or(&Json::Null))
        } else {
            address_of(&value)
        };
        let at_test = address_of(&value_at(test, what, &key));
        let Some((host, port)) = at_real.clone().or_else(|| at_test.clone()) else {
            let key = py_str(&key);
            let no_address = if what == "env" {
                format!("the env {key} has no address")
            } else {
                format!("the configuration has no address at `{key}`,")
            };
            found.effect = None;
            found.why = format!("{no_address} in the compose file or in the test");
            continue;
        };
        effect.insert("host".into(), Json::from(host.clone()));
        effect.insert("port".into(), Json::from(port));
        if let Some((test_host, test_port)) = at_test
            && (test_host.as_str(), test_port) != (host.as_str(), port)
        {
            effect.insert("test_host".into(), Json::from(test_host));
            effect.insert("test_port".into(), Json::from(test_port));
        }
    }
}

/// Gives its path to each type of a folder or a file that names a key: the path of
/// `real`, or the default of the type. The check uses the path of `test`.
pub fn resolve_paths(types: &mut [Found], real: &Given, test: &Given) {
    for found in types {
        let Some(effect) = found.effect.as_mut() else {
            continue;
        };
        let Some(place) = ["folder", "file"]
            .into_iter()
            .find(|place| effect.contains_key(*place))
        else {
            continue;
        };
        let Some((what, key)) = given_by(effect).map(|(what, key)| (what, key.clone())) else {
            continue;
        };
        let value = value_at(real, what, &key);
        let at_test = value_at(test, what, &key);
        let path = match value {
            Json::String(_) => value,
            _ => effect.get("default").cloned().unwrap_or(Json::Null),
        };
        if path.is_null() && at_test.as_str().is_none() {
            let key = py_str(&key);
            let place_of = if what == "env" {
                format!("the env {key}")
            } else {
                format!("the configuration at `{key}`")
            };
            found.effect = None;
            found.why = format!(
                "{place_of} has no path in the compose file or in the test, and the type has no default"
            );
            continue;
        }
        let path = if path.is_null() {
            at_test.clone()
        } else {
            path
        };
        effect.insert(place.to_string(), path.clone());
        if at_test.as_str().is_some() && at_test != path {
            effect.insert(format!("test_{place}"), at_test);
        }
    }
}

/// An effect as the list has it: without the place of the test.
pub fn public(effect: &Obj) -> Obj {
    effect
        .iter()
        .filter(|(key, _)| !key.starts_with("test_"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn found(effect: &str) -> Found {
        Found {
            file: "w.ts".into(),
            line: 1,
            lines: (1, 1),
            text: "Post<Carrier>".into(),
            effect: json(effect).as_obj().cloned(),
            why: String::new(),
            functions: vec!["w::f".into()],
        }
    }

    fn given(env: &str, config: &str) -> Given {
        Given {
            env: json(env),
            config: json(config),
        }
    }

    #[test]
    fn an_address_is_a_url_or_a_host_and_a_port() {
        let cases = [
            (
                r#""https://api.carrier.example""#,
                Some(("api.carrier.example", 443)),
            ),
            (
                r#""http://Api.Example:8080/v1?x=1""#,
                Some(("api.example", 8080)),
            ),
            (r#""redis://localhost:6379""#, Some(("localhost", 6379))),
            (r#""redis://localhost""#, None),
            (r#""cache.internal:6379""#, Some(("cache.internal", 6379))),
            (r#""cache.internal""#, None),
            (r#""host:abc""#, None),
            (r#""host:70000""#, None),
            (r#""https://host:0""#, Some(("host", 443))),
            (r#""https://user@host:8443""#, Some(("host", 8443))),
            (r#""http://[::1]:8080""#, Some(("::1", 8080))),
            (r#""http://[::1:8080""#, None),
            (r#""https://""#, None),
            ("8080", None),
        ];
        for (value, want) in cases {
            assert_eq!(
                address_of(&json(value)),
                want.map(|(host, port)| (host.to_string(), port)),
                "{value}"
            );
        }
    }

    #[test]
    fn a_value_with_no_address_says_why() {
        for (text, want) in [
            ("redis://cache", AddressProblem::NoPort),
            ("cache.internal", AddressProblem::NoPort),
            ("https://", AddressProblem::NotAnAddress),
            ("host:abc", AddressProblem::NotAnAddress),
            ("http://[::1:8080", AddressProblem::NotAnAddress),
            ("", AddressProblem::NotAnAddress),
        ] {
            assert_eq!(address_parts(text), Err(want), "{text}");
        }
        assert_eq!(
            address_parts("redis://cache:6379"),
            Ok(("cache".into(), 6379))
        );
    }

    #[test]
    fn leaves_and_values_of_a_configuration() {
        let config = json(
            r#"{"supplier": {"url": "https://s.example", "retry": {"max": 3}}, "flag": true}"#,
        );
        assert_eq!(
            leaves(&config),
            vec![
                ("supplier.url".into(), json(r#""https://s.example""#)),
                ("supplier.retry.max".into(), json("3")),
                ("flag".into(), json("true")),
            ]
        );
        let given = Given {
            env: Json::Null,
            config,
        };
        assert_eq!(
            value_at(&given, "config", &json(r#""supplier.url""#)),
            json(r#""https://s.example""#)
        );
        assert_eq!(
            value_at(&given, "config", &json(r#""supplier""#)),
            Json::Null
        );
        assert_eq!(value_at(&given, "env", &json(r#""FLAG""#)), Json::Null);
    }

    #[test]
    fn the_list_has_the_compose_address_and_the_check_the_test_one() {
        let mut types = vec![found(r#"{"kind": "post", "env": "CARRIER_URL"}"#)];
        resolve_addresses(
            &mut types,
            &given(r#"{"CARRIER_URL": "https://api.carrier.example"}"#, "{}"),
            &given(r#"{"CARRIER_URL": "http://carrier.mock:8080"}"#, "{}"),
        );
        assert_eq!(
            Json::from(types[0].effect.clone()),
            json(
                r#"{"kind": "post", "env": "CARRIER_URL", "host": "api.carrier.example", "port": 443,
                    "test_host": "carrier.mock", "test_port": 8080}"#
            )
        );
    }

    #[test]
    fn the_default_of_a_key_when_compose_has_no_value() {
        let mut types = vec![found(
            r#"{"kind": "connect", "config": "adapter.redis_url", "default": "redis://localhost:6379"}"#,
        )];
        resolve_addresses(&mut types, &Given::default(), &Given::default());
        let effect = types[0].effect.clone().expect("readable");
        assert_eq!(effect.get("host"), Some(&json(r#""localhost""#)));
        assert!(!effect.contains_key("test_host"));
    }

    #[test]
    fn a_key_with_no_address_makes_the_type_unreadable() {
        let mut types = vec![
            found(r#"{"kind": "post", "env": "NONE_URL"}"#),
            found(r#"{"kind": "post", "config": "a.url"}"#),
        ];
        resolve_addresses(&mut types, &Given::default(), &Given::default());
        assert!(types.iter().all(|t| t.effect.is_none()));
        assert_eq!(
            types[0].why,
            "the env NONE_URL has no address in the compose file or in the test"
        );
        assert_eq!(
            types[1].why,
            "the configuration has no address at `a.url`, in the compose file or in the test"
        );
    }

    #[test]
    fn a_folder_has_the_path_of_compose_or_the_default() {
        let effect = r#"{"kind": "write", "folder": null, "config": "adapter.config.file_path", "default": "data/state"}"#;
        let test = given(
            "{}",
            r#"{"adapter": {"name": "kv", "config": {"file_path": "/tmp/state"}}}"#,
        );
        let mut types = vec![found(effect)];
        resolve_paths(&mut types, &Given::default(), &test);
        // The key stays in its place, the test path comes after the others.
        assert_eq!(
            dumps_of(&types[0]),
            r#"{"kind": "write", "folder": "data/state", "config": "adapter.config.file_path", "default": "data/state", "test_folder": "/tmp/state"}"#
        );
        let mut types = vec![found(effect)];
        resolve_paths(
            &mut types,
            &given(
                "{}",
                r#"{"adapter": {"config": {"file_path": "/srv/state"}}}"#,
            ),
            &Given::default(),
        );
        assert_eq!(
            types[0].effect.as_ref().and_then(|e| e.get("folder")),
            Some(&json(r#""/srv/state""#))
        );
        // No value and no default: only the test gives a path.
        let mut types = vec![found(
            r#"{"kind": "write", "file": null, "env": "LOG_FILE"}"#,
        )];
        resolve_paths(
            &mut types,
            &Given::default(),
            &given(r#"{"LOG_FILE": "/tmp/a.log"}"#, "{}"),
        );
        assert_eq!(
            dumps_of(&types[0]),
            r#"{"kind": "write", "file": "/tmp/a.log", "env": "LOG_FILE"}"#
        );
        let mut types = vec![found(
            r#"{"kind": "write", "file": null, "env": "LOG_FILE"}"#,
        )];
        resolve_paths(&mut types, &Given::default(), &Given::default());
        assert_eq!(
            types[0].why,
            "the env LOG_FILE has no path in the compose file or in the test, and the type has no default"
        );
    }

    fn dumps_of(found: &Found) -> String {
        super::super::json::dumps(&Json::from(found.effect.clone()))
    }

    #[test]
    fn over_merges_as_compose_and_a_new_name_replaces() {
        let base = json(
            r#"{"adapter": {"name": "kv", "config": {"store_method": "file_based", "x": 1}}, "port": 1}"#,
        );
        let top = json(r#"{"adapter": {"config": {"file_path": "/tmp/state"}}, "extra": [1]}"#);
        assert_eq!(
            super::super::json::dumps(&over(&base, &top)),
            r#"{"adapter": {"name": "kv", "config": {"store_method": "file_based", "x": 1, "file_path": "/tmp/state"}}, "port": 1, "extra": [1]}"#
        );
        let top = json(r#"{"adapter": {"name": "redis", "config": {"url": "redis://r:6379"}}}"#);
        assert_eq!(
            super::super::json::dumps(&over(&base, &top)),
            r#"{"adapter": {"name": "redis", "config": {"url": "redis://r:6379"}}, "port": 1}"#
        );
    }

    #[test]
    fn public_drops_the_place_of_the_test() {
        let effect =
            json(r#"{"kind": "post", "host": "a", "port": 1, "test_host": "b", "test_port": 2}"#);
        let effect = effect.as_obj().expect("object");
        assert_eq!(
            Json::from(public(effect)),
            json(r#"{"kind": "post", "host": "a", "port": 1}"#)
        );
    }
}
