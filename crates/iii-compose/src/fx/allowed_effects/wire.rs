// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::path::PathBuf;

use iii_fx_policy::NamedEffectSet;
use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

// Strict: an unknown field is refused. The handler decodes it with `crate::request::decode`,
// which drops the field that the engine adds to each call. (Not a doc comment: it would be the
// schema's description.)
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectSetsRequest {
    /// Compose file relative to the daemon's working directory, or an absolute path.
    /// Defaults to the daemon's chosen Compose file.
    pub file: Option<String>,
    /// Report only this Compose container. Its calls can still use all local interfaces.
    pub container: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EffectSetsResult {
    /// Canonical Compose file path.
    pub file: PathBuf,
    pub grant_union: &'static str,
    pub limitations: &'static str,
    /// Containers in name order.
    pub workers: Vec<WorkerEffectSets>,
    /// Incomplete or unavailable evidence, including from unselected containers.
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WorkerEffectSets {
    pub container: String,
    #[schemars(schema_with = "ceiling_schema")]
    pub ceiling: &'static str,
    /// Full named effect sets in assignment order; an empty array is unrestricted by worker effect sets.
    #[schemars(schema_with = "effect_sets_schema")]
    pub allowed_effects: Vec<NamedEffectSet>,
    /// Declaring functions, in function id order. Inherited copies are not callsites.
    pub sources: Vec<SourceCalls>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SourceCalls {
    pub source: String,
    /// Distinct explicit targets, in function id order.
    pub calls: Vec<CallDecision>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CallDecision {
    pub function_id: String,
    #[serde(flatten)]
    pub outcome: Decision,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Decision {
    Allowed,
    /// Allowed only while each listed container runs with a live seal
    /// (`fx.sealed: true`). Offline this is a requirement, not a live seal.
    #[serde(rename = "requires-seal")]
    RequiresSeal {
        workers: Vec<String>,
    },
    Denied {
        error: Refusal,
    },
    Unknown {
        reason: String,
    },
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Refusal {
    #[schemars(schema_with = "refusal_code_schema")]
    pub code: &'static str,
    pub message: String,
    #[schemars(schema_with = "details_schema")]
    pub details: Map<String, Value>,
}

const POLICY_GRADES: [&str; 5] = [
    "self-declared",
    "declared",
    "confirmed",
    "enforced",
    "proven",
];
const EARNED_GRADES: [&str; 4] = ["unknown", "self-declared", "declared", "confirmed"];

fn ceiling_schema(_: &mut SchemaGenerator) -> Schema {
    serde_json::from_value(json!({"enum": ["self-declared", "confirmed"]}))
        .expect("valid ceiling schema")
}

fn effect_sets_schema(_: &mut SchemaGenerator) -> Schema {
    let grant = json!({"oneOf": [{"const": "all"}, {"type": "array", "uniqueItems": true, "items": {"type": "string"}}]});
    serde_json::from_value(json!({"type": "array", "items": {
        "type": "object", "required": ["name", "grade", "effects"], "additionalProperties": false,
        "properties": {
            "name": {"type": "string"}, "grade": {"enum": POLICY_GRADES}, "unknown": grant,
            "effects": {"type": "object", "additionalProperties": false, "properties": {
                "read": grant, "write": grant, "delete": grant, "connects": grant, "io": {"const": true}
            }}
        }
    }})).expect("valid named effect set schema")
}

fn refusal_code_schema(_: &mut SchemaGenerator) -> Schema {
    serde_json::from_value(json!({"const": "FX_DENIED"})).expect("valid refusal code schema")
}

fn details_schema(_: &mut SchemaGenerator) -> Schema {
    serde_json::from_value(json!({
        "type": "object", "additionalProperties": false,
        "required": ["function_id", "effect_set", "effect_set_from", "grade_required", "grade_found", "path", "change", "missing_text"],
        "properties": {
            "function_id": {"type": "string"}, "effect_set": {"type": "string"},
            "effect_set_from": {"type": "object", "required": ["worker"], "additionalProperties": false,
                "properties": {"worker": {"type": "string"}}},
            "grade_required": {"enum": POLICY_GRADES}, "grade_found": {"enum": EARNED_GRADES},
            "path": {"type": "array", "items": {"type": "string"}},
            "change": {"type": "string"}, "missing_text": {"type": "string"},
            "missing": {"type": "array", "items": {"type": "object", "additionalProperties": false,
                "required": ["kind", "name"], "properties": {"kind": {"enum": ["read", "write", "delete"]}, "name": {"type": "string"}}}},
            "missing_connects": {"type": "array", "items": {"type": "string"}}
        }
    })).expect("valid refusal details schema")
}
