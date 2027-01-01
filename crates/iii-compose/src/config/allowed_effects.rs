// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Compose form of named FX policy: definitions at the top level and references on workers.

use std::collections::BTreeMap;

use iii_fx_policy::{Name, NamedEffectSet, ScopeLimit, builtin};
use schemars::{r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::json;
use serde_yaml::Value;

pub(super) type Definitions = BTreeMap<Name, NamedEffectSet>;

const READ_ONLY: &str = "read-only";
const ENFORCED: &str = "enforced";

pub(super) fn deserialize_definitions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Definitions, D::Error> {
    // The initial Compose YAML document read rejects duplicate mapping keys, including inside
    // each effect set. Read a Value here to distinguish null from an empty map and numbers from names.
    let Value::Mapping(map) = Value::deserialize(deserializer)? else {
        return Err(D::Error::custom(
            "fx.allowed_effects must be a map of effect set definitions",
        ));
    };
    map.into_iter()
        .map(|(key, body)| {
            let Value::String(key) = key else {
                return Err(D::Error::custom(
                    "fx.allowed_effects definition keys must be strings",
                ));
            };
            let name = Name::new(&key).map_err(D::Error::custom)?;
            if matches!(name.as_str(), READ_ONLY | ENFORCED) {
                return Err(D::Error::custom(format!(
                    "cannot redefine built-in effect set '{name}'"
                )));
            }
            let Value::Mapping(mut body) = body else {
                return Err(D::Error::custom(format!(
                    "effect set '{name}' must be a map"
                )));
            };
            if body.insert(Value::from("name"), Value::from(key)).is_some() {
                return Err(D::Error::custom(format!(
                    "effect set '{name}' takes its name from the map key"
                )));
            }
            // Use the strict policy wire reader, not YAML struct coercions (e.g. null as an
            // empty map). Adding the name is the only difference from the wire shape.
            let effect_set = serde_json::to_value(body)
                .and_then(serde_json::from_value::<NamedEffectSet>)
                .map_err(|err| D::Error::custom(format!("effect set '{name}': {err}")))?;
            Ok((name, effect_set))
        })
        .collect()
}

/// An entry of a worker's `fx.allowed_effects`: the name of a shared effect set, or one of its own,
/// written where it is used. `engine::fx::needs` answers in the second form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Assigned {
    Shared(Name),
    Own(NamedEffectSet),
}

pub(super) fn deserialize_assigned<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Assigned>>, D::Error> {
    let Value::Sequence(entries) = Value::deserialize(deserializer)? else {
        return Err(D::Error::custom(
            "fx.allowed_effects must be a list of effect sets",
        ));
    };
    entries
        .into_iter()
        .map(|entry| match entry {
            Value::String(name) => Name::new(&name)
                .map(Assigned::Shared)
                .map_err(D::Error::custom),
            own @ Value::Mapping(_) => serde_json::to_value(own)
                .and_then(serde_json::from_value::<NamedEffectSet>)
                .map(Assigned::Own)
                .map_err(|err| D::Error::custom(format!("fx.allowed_effects: {err}"))),
            _ => Err(D::Error::custom(
                "fx.allowed_effects entries must be names or effect sets",
            )),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

pub(super) fn resolve(
    assigned: &[Assigned],
    definitions: &Definitions,
) -> Result<Vec<NamedEffectSet>, String> {
    let allowed_effects = assigned
        .iter()
        .map(|entry| match entry {
            Assigned::Own(set) if matches!(set.name().as_str(), READ_ONLY | ENFORCED) => Err(
                format!("cannot redefine built-in effect set '{}'", set.name()),
            ),
            // One name for two different limits misleads who reads a refusal.
            Assigned::Own(set) if definitions.contains_key(set.name()) => Err(format!(
                "effect set '{}' is also defined at the top of the file",
                set.name()
            )),
            Assigned::Own(set) => Ok(set.clone()),
            Assigned::Shared(name) => match name.as_str() {
                READ_ONLY => Ok(builtin::read_only()),
                ENFORCED => Ok(builtin::enforced()),
                _ => definitions
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("undefined effect set '{name}'")),
            },
        })
        .collect::<Result<Vec<_>, _>>()?;
    ScopeLimit::validate_effect_sets(&allowed_effects).map_err(|err| err.to_string())?;
    Ok(allowed_effects)
}

const NAME_PATTERN: &str = "^[a-z0-9][a-z0-9_.-]*$";

/// The fields of an effect set, without its name.
fn body_schema() -> serde_json::Value {
    let grant = |pattern| {
        json!({"anyOf": [
            {"const": "all"},
            {"type": "array", "uniqueItems": true, "items": {"type": "string", "pattern": pattern}}
        ]})
    };
    let selector = grant("^([a-z0-9][a-z0-9_.-]*|[^:]+:[^:]+)$");
    json!({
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
    })
}

pub(super) fn definitions_schema(_: &mut SchemaGenerator) -> Schema {
    serde_json::from_value(json!({
        "type": "object",
        "propertyNames": {"pattern": NAME_PATTERN, "not": {"enum": [READ_ONLY, ENFORCED]}},
        "additionalProperties": body_schema()
    }))
    .expect("effect set definition schema literal is valid")
}

pub(super) fn assigned_schema(_: &mut SchemaGenerator) -> Schema {
    let mut own = body_schema();
    own["required"] = json!(["name", "effects", "grade"]);
    own["properties"]["name"] =
        json!({"type": "string", "pattern": NAME_PATTERN, "not": {"enum": [READ_ONLY, ENFORCED]}});
    serde_json::from_value(json!({
        "type": "array", "minItems": 1, "uniqueItems": true,
        "items": {"anyOf": [{"type": "string", "pattern": NAME_PATTERN}, own]}
    }))
    .expect("effect set assignment schema literal is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ComposeFile, worker_compose_schema_json};

    const DEFINITION: &str = "{grade: confirmed, effects: {read: all, write: [orders:Ticket], connects: [orders:DB]}, unknown: [orders::legacy]}";

    fn compose(definitions: &str, assignment: &str) -> String {
        format!(
            "fx: {{allowed_effects: {definitions}}}\ncontainers:\n  api: {{worker: path://./api, fx: {{allowed_effects: {assignment}}}}}\n  plain: {{worker: path://./plain}}\n"
        )
    }

    fn parse(text: &str) -> crate::error::Result<ComposeFile> {
        ComposeFile::parse(text, "/srv/app/worker-compose.yaml")
    }

    #[test]
    fn expands_custom_and_shipped_effect_sets_in_assignment_order() {
        let text = compose(
            &format!("{{support: {DEFINITION}}}"),
            "[enforced, support, read-only]",
        );
        let file = parse(&text).unwrap();
        let allowed_effects = file.containers["api"].fx.allowed_effects();
        assert_eq!(allowed_effects[0], builtin::enforced());
        assert_eq!(allowed_effects[2], builtin::read_only());
        assert_eq!(allowed_effects.len(), 3);
        assert_eq!(
            serde_json::to_value(&allowed_effects[1]).unwrap(),
            json!({
                "name": "support", "grade": "confirmed",
                "effects": {"read": "all", "write": ["orders:Ticket"], "connects": ["orders:DB"]},
                "unknown": ["orders::legacy"]
            })
        );
        assert!(file.containers["plain"].fx.allowed_effects().is_empty());
        let builtins =
            parse("containers: {api: {worker: path://./api, fx: {allowed_effects: [read-only, enforced]}}}")
                .unwrap();
        assert_eq!(
            builtins.containers["api"].fx.allowed_effects(),
            &[builtin::read_only(), builtin::enforced()]
        );
    }

    #[test]
    fn rejects_invalid_effect_set_definitions_including_unused_ones() {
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
    fn a_worker_can_have_an_effect_set_of_its_own() {
        let own = "{name: api, grade: confirmed, effects: {read: [state:Entry]}}";
        let file = parse(&compose(
            &format!("{{support: {DEFINITION}}}"),
            &format!("[{own}, support]"),
        ))
        .unwrap();
        assert_eq!(
            serde_json::to_value(file.containers["api"].fx.allowed_effects()).unwrap()[0],
            json!({"name": "api", "grade": "confirmed", "effects": {"read": ["state:Entry"]}})
        );
        for assignment in [
            format!("[{own}, {own}]"),
            "[{grade: confirmed, effects: {}}]".into(),
            "[{name: read-only, grade: confirmed, effects: {}}]".into(),
            "[{name: support, grade: confirmed, effects: {}}]".into(),
            "[{name: api, grade: confirmed, effects: {extra: all}}]".into(),
        ] {
            let text = compose(&format!("{{support: {DEFINITION}}}"), &assignment);
            let error = parse(&text).unwrap_err();
            assert_eq!(error.code(), "INVALID_COMPOSE_FILE", "{assignment}");
        }
    }

    #[test]
    fn rejects_invalid_effect_set_assignments_before_start() {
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
            error.contains("containers.api.fx.allowed_effects: undefined effect set 'missing'"),
            "{error}"
        );
    }

    #[test]
    fn schema_checks_effect_set_shapes_and_list_cardinality() {
        let validator = jsonschema::validator_for(&worker_compose_schema_json()).unwrap();
        let document = |definitions, assignment| {
            json!({
                "fx": {"allowed_effects": definitions},
                "containers": {"api": {"worker": "path://./api", "fx": {"allowed_effects": assignment}}}
            })
        };
        let good_def = json!({"support": {
            "grade": "confirmed", "effects": {"read": "all", "io": true, "connects": ["orders:DB"]},
            "unknown": ["orders::legacy"]
        }});
        let good_list = json!(["read-only", "support"]);
        assert!(validator.is_valid(&document(good_def.clone(), good_list.clone())));
        let own =
            json!([{"name": "api", "grade": "confirmed", "effects": {"read": ["state:Entry"]}}]);
        assert!(validator.is_valid(&document(good_def.clone(), own)));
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
            json!([{"grade": "confirmed", "effects": {}}]),
            json!([{"name": "enforced", "grade": "confirmed", "effects": {}}]),
        ] {
            let doc = document(good_def.clone(), assignment);
            assert!(!validator.is_valid(&doc), "{doc}");
        }
    }
}
