// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Compose form of named FX policy: definitions at the top level and references on workers.

use std::collections::BTreeMap;

use iii_fx_policy::{Name, NamedTier, ScopeLimit, builtin};
use schemars::{r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::json;
use serde_yaml::Value;

pub(super) type Definitions = BTreeMap<Name, NamedTier>;

const READ_ONLY: &str = "read-only";
const ENFORCED: &str = "enforced";

pub(super) fn deserialize_definitions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Definitions, D::Error> {
    // The initial Compose YAML document read rejects duplicate mapping keys, including inside
    // each tier. Read a Value here to distinguish null from an empty map and numbers from names.
    let Value::Mapping(map) = Value::deserialize(deserializer)? else {
        return Err(D::Error::custom(
            "fx.tiers must be a map of tier definitions",
        ));
    };
    map.into_iter()
        .map(|(key, body)| {
            let Value::String(key) = key else {
                return Err(D::Error::custom("fx.tiers definition keys must be strings"));
            };
            let name = Name::new(&key).map_err(D::Error::custom)?;
            if matches!(name.as_str(), READ_ONLY | ENFORCED) {
                return Err(D::Error::custom(format!(
                    "cannot redefine built-in tier '{name}'"
                )));
            }
            let Value::Mapping(mut body) = body else {
                return Err(D::Error::custom(format!("tier '{name}' must be a map")));
            };
            if body.insert(Value::from("name"), Value::from(key)).is_some() {
                return Err(D::Error::custom(format!(
                    "tier '{name}' takes its name from the map key"
                )));
            }
            // Use the strict policy wire reader, not YAML struct coercions (e.g. null as an
            // empty map). Adding the name is the only difference from the wire shape.
            let tier = serde_json::to_value(body)
                .and_then(serde_json::from_value::<NamedTier>)
                .map_err(|err| D::Error::custom(format!("tier '{name}': {err}")))?;
            Ok((name, tier))
        })
        .collect()
}

pub(super) fn deserialize_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Name>>, D::Error> {
    let Value::Sequence(names) = Value::deserialize(deserializer)? else {
        return Err(D::Error::custom("fx.tiers must be a list of tier names"));
    };
    names
        .into_iter()
        .map(|name| match name {
            Value::String(name) => Name::new(&name).map_err(D::Error::custom),
            _ => Err(D::Error::custom("fx.tiers entries must be strings")),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

pub(super) fn resolve(names: &[Name], definitions: &Definitions) -> Result<Vec<NamedTier>, String> {
    let tiers = names
        .iter()
        .map(|name| match name.as_str() {
            READ_ONLY => Ok(builtin::read_only()),
            ENFORCED => Ok(builtin::enforced()),
            _ => definitions
                .get(name)
                .cloned()
                .ok_or_else(|| format!("undefined tier '{name}'")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    ScopeLimit::validate_tiers(&tiers).map_err(|err| err.to_string())?;
    Ok(tiers)
}

const NAME_PATTERN: &str = "^[a-z0-9][a-z0-9_.-]*$";

pub(super) fn definitions_schema(_: &mut SchemaGenerator) -> Schema {
    let grant = |pattern| {
        json!({"anyOf": [
            {"const": "all"},
            {"type": "array", "uniqueItems": true, "items": {"type": "string", "pattern": pattern}}
        ]})
    };
    let selector = grant("^([a-z0-9][a-z0-9_.-]*|[^:]+:[^:]+)$");
    serde_json::from_value(json!({
        "type": "object",
        "propertyNames": {"pattern": NAME_PATTERN, "not": {"enum": [READ_ONLY, ENFORCED]}},
        "additionalProperties": {
            "type": "object",
            "required": ["effects", "grade"],
            "additionalProperties": false,
            "properties": {
                "grade": {"enum": ["self-declared", "declared", "confirmed", "enforced", "proven"]},
                "unknown": grant("^[A-Za-z0-9_-]+(::[A-Za-z0-9_-]+)+$"),
                "effects": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "read": selector, "write": selector, "delete": selector,
                        "connects": grant("^[a-z0-9][a-z0-9_.-]*:[A-Za-z0-9_.-]+$"),
                        "io": {"const": true}
                    }
                }
            }
        }
    }))
    .expect("tier definition schema literal is valid")
}

pub(super) fn names_schema(_: &mut SchemaGenerator) -> Schema {
    serde_json::from_value(json!({
        "type": "array", "minItems": 1, "uniqueItems": true,
        "items": {"type": "string", "pattern": NAME_PATTERN}
    }))
    .expect("tier assignment schema literal is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ComposeFile, worker_compose_schema_json};

    const DEFINITION: &str = "{grade: confirmed, effects: {read: all, write: [orders:Ticket], connects: [orders:DB]}, unknown: [orders::legacy]}";

    fn compose(definitions: &str, assignment: &str) -> String {
        format!(
            "fx: {{tiers: {definitions}}}\ncontainers:\n  api: {{worker: path://./api, fx: {{tiers: {assignment}}}}}\n  plain: {{worker: path://./plain}}\n"
        )
    }

    fn parse(text: &str) -> crate::error::Result<ComposeFile> {
        ComposeFile::parse(text, "/srv/app/worker-compose.yaml")
    }

    #[test]
    fn expands_custom_and_shipped_tiers_in_assignment_order() {
        let text = compose(
            &format!("{{support: {DEFINITION}}}"),
            "[enforced, support, read-only]",
        );
        let file = parse(&text).unwrap();
        let tiers = file.containers["api"].fx.tiers();
        assert_eq!(tiers[0], builtin::enforced());
        assert_eq!(tiers[2], builtin::read_only());
        assert_eq!(tiers.len(), 3);
        assert_eq!(
            serde_json::to_value(&tiers[1]).unwrap(),
            json!({
                "name": "support", "grade": "confirmed",
                "effects": {"read": "all", "write": ["orders:Ticket"], "connects": ["orders:DB"]},
                "unknown": ["orders::legacy"]
            })
        );
        assert!(file.containers["plain"].fx.tiers().is_empty());
        let builtins =
            parse("containers: {api: {worker: path://./api, fx: {tiers: [read-only, enforced]}}}")
                .unwrap();
        assert_eq!(
            builtins.containers["api"].fx.tiers(),
            &[builtin::read_only(), builtin::enforced()]
        );
    }

    #[test]
    fn rejects_invalid_tier_definitions_including_unused_ones() {
        let definitions = [
            "null",
            "[]",
            "bad",
            "{support: null}",
            "{support: [confirmed, {}]}",
            "{support: {}}",
            "{support: {grade: confirmed}}",
            "{support: {effects: {}}}",
            "{support: {name: support, grade: confirmed, effects: {}}}",
            "{support: {grade: unknown, effects: {}}}",
            "{support: {grade: null, effects: {}}}",
            "{support: {grade: confirmed, effects: null}}",
            "{support: {grade: confirmed, effects: []}}",
            "{support: {grade: confirmed, effects: {}, unknown: null}}",
            "{support: {grade: confirmed, effects: {}, unknown: [orders]}}",
            "{support: {grade: confirmed, effects: {}, extra: true}}",
            "{support: {grade: confirmed, effects: {extra: all}}}",
            "{support: {grade: confirmed, effects: {io: false}}}",
            "{support: {grade: confirmed, effects: {io: 'true'}}}",
            "{support: {grade: confirmed, effects: {read: null}}}",
            "{support: {grade: confirmed, effects: {read: orders}}}",
            "{support: {grade: confirmed, effects: {read: [true]}}}",
            "{support: {grade: confirmed, effects: {read: [orders, orders]}}}",
            "{support: {grade: confirmed, effects: {connects: [orders]}}}",
            "{'Bad name': {grade: confirmed, effects: {}}}",
            "{12: {grade: confirmed, effects: {}}}",
            "{true: {grade: confirmed, effects: {}}}",
            "{null: {grade: confirmed, effects: {}}}",
            "{read-only: {grade: confirmed, effects: {}}}",
            "{enforced: {grade: confirmed, effects: {}}}",
            "{support: {grade: declared, effects: {}}, support: {grade: confirmed, effects: {}}}",
            "{support: {grade: declared, grade: confirmed, effects: {}}}",
            "{support: {grade: confirmed, effects: {read: all, read: []}}}",
        ];
        for definition in definitions {
            let text = compose(definition, "[read-only]");
            let error = parse(&text).unwrap_err();
            assert_eq!(error.code(), "INVALID_COMPOSE_FILE", "{definition}");
        }
    }

    #[test]
    fn rejects_invalid_tier_assignments_before_start() {
        for assignment in [
            "null",
            "[]",
            "read-only",
            "{}",
            "[null]",
            "[12]",
            "[true]",
            "['']",
            "['Read-only']",
            "[support, support]",
            "[read-only, read-only]",
            "[support, missing]",
        ] {
            let text = compose(&format!("{{support: {DEFINITION}}}"), assignment);
            let error = parse(&text).unwrap_err();
            assert_eq!(error.code(), "INVALID_COMPOSE_FILE", "{assignment}");
        }
        let error = parse(&compose("{}", "[missing]")).unwrap_err().to_string();
        assert!(
            error.contains("containers.api.fx.tiers: undefined tier 'missing'"),
            "{error}"
        );
    }

    #[test]
    fn schema_checks_tier_shapes_and_list_cardinality() {
        let validator = jsonschema::validator_for(&worker_compose_schema_json()).unwrap();
        let document = |definitions, assignment| {
            json!({
                "fx": {"tiers": definitions},
                "containers": {"api": {"worker": "path://./api", "fx": {"tiers": assignment}}}
            })
        };
        let good_def = json!({"support": {
            "grade": "confirmed", "effects": {"read": "all", "io": true, "connects": ["orders:DB"]},
            "unknown": ["orders::legacy"]
        }});
        let good_list = json!(["read-only", "support"]);
        assert!(validator.is_valid(&document(good_def.clone(), good_list.clone())));
        for definitions in [
            json!(null),
            json!([]),
            json!({"Bad": {"grade": "confirmed", "effects": {}}}),
            json!({"read-only": {"grade": "confirmed", "effects": {}}}),
            json!({"support": {"grade": "unknown", "effects": {}}}),
            json!({"support": {"grade": "confirmed", "effects": null}}),
            json!({"support": {"grade": "confirmed", "effects": {}, "unknown": null}}),
            json!({"support": {"grade": "confirmed", "effects": {"io": false}}}),
            json!({"support": {"grade": "confirmed", "effects": {"write": ["orders", "orders"]}}}),
            json!({"support": {"grade": "confirmed", "effects": {"connect": "all"}}}),
            json!({"support": {"grade": "confirmed", "effects": {}, "name": "support"}}),
        ] {
            let doc = document(definitions, good_list.clone());
            assert!(!validator.is_valid(&doc), "{doc}");
        }
        for assignment in [
            json!(null),
            json!("read-only"),
            json!([]),
            json!([null]),
            json!([12]),
            json!(["INVALID"]),
            json!(["read-only", "read-only"]),
        ] {
            let doc = document(good_def.clone(), assignment);
            assert!(!validator.is_valid(&doc), "{doc}");
        }
    }
}
