// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the effects that a function registers.
//!
//! The SDK of a worker reads the worker's `interface.json` and sends, with the
//! registration of each function, its `effects`:
//! `{"list": [..], "grade": "..", "laws": [..]}`. The engine keeps them with
//! the function and shows them in `engine::functions::info`.
//!
//! A worker may send tiers and a grade ceiling (`fx` of
//! `engine::workers::register`). The ceiling caps the grade of its functions.

use iii_fx_policy::{EarnedGrade, Name, NamedTier, Origin, ScopeLimit};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub mod context;
pub(crate) mod enforced;
pub(crate) mod function_policy;
pub mod graph;
pub(crate) mod refusal;
pub mod seal;

/// The grade of a function in `interface.json`, or the ceiling of a worker.
/// The order is `unknown < self-declared < declared < confirmed`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Grade {
    /// The check could not read the function.
    Unknown,
    /// The author of the worker says so. Nobody that the user trusts checked it.
    SelfDeclared,
    /// The check read every effect of the function in its code.
    Declared,
    /// Declared, and a test ran every line of the function.
    Confirmed,
}

impl From<Grade> for EarnedGrade {
    fn from(grade: Grade) -> Self {
        match grade {
            Grade::Unknown => Self::Unknown,
            Grade::SelfDeclared => Self::SelfDeclared,
            Grade::Declared => Self::Declared,
            Grade::Confirmed => Self::Confirmed,
        }
    }
}

impl Grade {
    /// The grade that counts: this grade, at most `ceiling`. No ceiling
    /// keeps this grade.
    pub fn under(self, ceiling: Option<Grade>) -> Grade {
        ceiling.map_or(self, |ceiling| self.min(ceiling))
    }
}

/// The optional `fx` of `engine::workers::register`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerFx {
    /// The highest grade that a function of the worker can have.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ceiling: Option<Grade>,
    /// An ordered, nonempty list of the worker's named tier blocks, when present.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<Vec<Value>>")]
    pub(crate) tiers: Option<Vec<NamedTier>>,
}

impl WorkerFx {
    pub(crate) fn scope(
        &self,
        name: Option<&str>,
        worker_id: &str,
    ) -> Result<Option<ScopeLimit>, String> {
        let Some(tiers) = &self.tiers else {
            return Ok(None);
        };
        // Friendly worker labels need not fit the tier grammar. The registered
        // connection id is the stable origin in that case.
        let name = name
            .and_then(|name| Name::new(name).ok())
            .map_or_else(|| Name::new(worker_id), Ok)
            .map_err(|error| error.to_string())?;
        ScopeLimit::new(Origin::Worker(name), tiers.clone())
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// Reads the `fx` object. Refuses malformed declarations before the worker
    /// can register a function or route a call without its intended limit.
    pub fn parse(value: &Value) -> Result<Self, String> {
        if !value.is_object() {
            return Err("expected an object containing ceiling or tiers".into());
        }
        let fx = Self::deserialize(value).map_err(|error| error.to_string())?;
        if let Some(tiers) = &fx.tiers {
            ScopeLimit::validate_tiers(tiers).map_err(|error| error.to_string())?;
        } else if fx.ceiling.is_none() {
            return Err("expected at least one of ceiling or tiers".into());
        }
        Ok(fx)
    }
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// A law that the author of a function states. No test proves a law.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Law {
    /// Two calls with one payload leave what one call leaves.
    Idempotent,
    /// Two calls leave the same in any order.
    Commutative,
    /// One payload gives one result.
    Deterministic,
}

/// The effects of a function, as its worker registered them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FunctionEffects {
    /// The items of `interface.json`, as the worker sent them. An item with
    /// `from` is inherited from the function that `from` names. `null`: a
    /// function with no source, nothing known (`[]` is no effects).
    #[serde(deserialize_with = "required_or_null")]
    pub list: Option<Vec<Value>>,
    pub grade: Grade,
    /// `null` or absent: no laws, as for a function with no source.
    #[serde(default)]
    pub laws: Option<Vec<Law>>,
    /// `sha256:` of the proof that the worker names for it. Only its word, so a value that is
    /// no text is no proof, and costs the function nothing.
    #[serde(
        default,
        deserialize_with = "text_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub proof: Option<String>,
    /// The entities that the worker keeps in the store that the proof is about, such as
    /// `state:Entry`. Only its word, as `proof`.
    #[serde(
        default,
        deserialize_with = "texts_or_none",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub stores: Vec<String>,
}

fn texts_or_none<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Vec<String>, D::Error> {
    let value = Value::deserialize(value)?;
    let texts = value.as_array().into_iter().flatten();
    Ok(texts
        .filter_map(|text| text.as_str().map(str::to_owned))
        .collect())
}

fn text_or_none<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    Ok(Value::deserialize(value)?.as_str().map(str::to_owned))
}

/// The kinds of an item that name a resource or a host in `name`.
const NAMED_KINDS: [&str; 6] = ["read", "write", "delete", "get", "post", "connect"];
/// The kinds of an item that name a function in `function`: a call, and a
/// call to a function that has no `interface.json`.
const FUNCTION_KINDS: [&str; 2] = ["call", "unknown"];

impl FunctionEffects {
    /// Reads the `effects` of a registration. An error says what is wrong;
    /// the function then registers with no effects, as `unknown`.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let effects = Self::deserialize(value).map_err(|error| error.to_string())?;
        for (index, item) in effects.list.iter().flatten().enumerate() {
            check_item(item).map_err(|reason| format!("list[{index}]: {reason}"))?;
        }
        Ok(effects)
    }
}

/// The engine keeps an item as the worker sent it. It checks only the keys
/// that say what the item is: `kind`, then `name` or `function`, and the
/// `function` of `from`.
fn check_item(item: &Value) -> Result<(), String> {
    let item = item.as_object().ok_or("the item is not an object")?;
    let kind = item
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("the item has no `kind`")?;
    let key = if NAMED_KINDS.contains(&kind) {
        "name"
    } else if FUNCTION_KINDS.contains(&kind) {
        "function"
    } else {
        return Err(format!("the kind `{kind}` is not known"));
    };
    if !is_text(item.get(key)) {
        return Err(format!("a `{kind}` item has no `{key}`"));
    }
    if let Some(from) = item.get("from")
        && !is_text(from.get("function"))
    {
        return Err("`from` has no `function`".into());
    }
    Ok(())
}

fn is_text(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
}

/// A key that must be there, and may be `null`.
fn required_or_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn notes_save() -> Value {
        json!({
            "list": [
                { "kind": "write", "name": "notes:Notes", "place": { "memory": "notes" }, "evidence": "ran" },
                { "kind": "call", "function": "state::get", "evidence": "seen" },
                { "kind": "read", "name": "state:adapter.config.file_path",
                  "place": { "config": "adapter.config.file_path", "default": "data/state" },
                  "from": { "function": "state::get", "grade": "confirmed" } },
                { "kind": "unknown", "function": "legacy::export" }
            ],
            "grade": "confirmed",
            "laws": ["idempotent"]
        })
    }

    #[test]
    fn the_effects_keep_each_item_as_the_worker_sent_it() {
        let value = notes_save();
        let effects = FunctionEffects::parse(&value).unwrap();
        assert_eq!(effects.grade, Grade::Confirmed);
        assert_eq!(effects.laws, Some(vec![Law::Idempotent]));
        assert_eq!(effects.list.as_ref(), value["list"].as_array());
        // Shown as it came.
        assert_eq!(serde_json::to_value(&effects).unwrap(), value);
    }

    #[test]
    fn no_laws_and_null_laws_are_no_laws() {
        for laws in [None, Some(Value::Null)] {
            let mut value = json!({ "list": [], "grade": "unknown" });
            if let Some(laws) = laws {
                value["laws"] = laws;
            }
            let effects = FunctionEffects::parse(&value).unwrap();
            assert!(effects.laws.is_none());
            assert_eq!(effects.grade, Grade::Unknown);
        }
    }

    /// A function with no source: `interface.json` has `effects: null` and
    /// `laws: null`, which the SDK sends as `list: null`. Nothing is known,
    /// which is not the same as `[]`, no effects.
    #[test]
    fn a_null_list_is_unknown_and_is_kept_as_null() {
        let value = json!({ "list": null, "grade": "unknown", "laws": null });
        let effects = FunctionEffects::parse(&value).unwrap();
        assert_eq!(effects.list, None);
        assert_eq!(effects.grade, Grade::Unknown);
        assert_eq!(serde_json::to_value(&effects).unwrap(), value);

        let none = json!({ "list": [], "grade": "declared", "laws": [] });
        let effects = FunctionEffects::parse(&none).unwrap();
        assert_eq!(effects.list, Some(Vec::new()));
        assert_eq!(serde_json::to_value(&effects).unwrap(), none);
    }

    #[test]
    fn malformed_effects_say_what_is_wrong() {
        let cases = [
            (json!("write notes:Notes"), "invalid type"),
            (json!({ "grade": "confirmed" }), "missing field `list`"),
            (json!({ "list": [] }), "missing field `grade`"),
            (
                json!({ "list": [], "grade": "enforced" }),
                "unknown variant",
            ),
            (
                json!({ "list": [], "grade": "declared", "laws": ["pure"] }),
                "unknown variant",
            ),
            (
                json!({ "list": [], "grade": "declared", "tier": "x" }),
                "unknown field",
            ),
            (
                json!({ "list": "all", "grade": "declared" }),
                "invalid type",
            ),
            (
                json!({ "list": [1], "grade": "declared" }),
                "list[0]: the item is not an object",
            ),
            (
                json!({ "list": [{ "name": "a:B" }], "grade": "declared" }),
                "list[0]: the item has no `kind`",
            ),
            (
                json!({ "list": [{ "kind": "erase", "name": "a:B" }], "grade": "declared" }),
                "list[0]: the kind `erase` is not known",
            ),
            (
                json!({ "list": [{ "kind": "write", "name": "" }], "grade": "declared" }),
                "list[0]: a `write` item has no `name`",
            ),
            (
                json!({ "list": [{ "kind": "call", "name": "a::b" }], "grade": "declared" }),
                "list[0]: a `call` item has no `function`",
            ),
            (
                json!({ "list": [
                    { "kind": "write", "name": "a:B" },
                    { "kind": "read", "name": "a:B", "from": { "grade": "confirmed" } }
                ], "grade": "declared" }),
                "list[1]: `from` has no `function`",
            ),
        ];
        for (value, reason) in cases {
            let error = FunctionEffects::parse(&value).unwrap_err();
            assert!(error.contains(reason), "{value}: {error}");
        }
    }

    #[test]
    fn the_grades_go_from_unknown_to_confirmed() {
        let grades = [
            Grade::Unknown,
            Grade::SelfDeclared,
            Grade::Declared,
            Grade::Confirmed,
        ];
        assert!(grades.windows(2).all(|pair| pair[0] < pair[1]));
        let names: Vec<Value> = grades
            .iter()
            .map(|grade| serde_json::to_value(grade).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                json!("unknown"),
                json!("self-declared"),
                json!("declared"),
                json!("confirmed")
            ]
        );
    }

    #[test]
    fn a_file_can_have_the_grade_self_declared() {
        let effects =
            FunctionEffects::parse(&json!({ "list": [], "grade": "self-declared" })).unwrap();
        assert_eq!(effects.grade, Grade::SelfDeclared);
        assert!(FunctionEffects::parse(&json!({ "list": [], "grade": "self_declared" })).is_err());
    }

    #[test]
    fn the_grade_that_counts_is_the_lower_of_the_file_and_the_ceiling() {
        use Grade::*;
        let cases = [
            (Confirmed, None, Confirmed),
            (Confirmed, Some(Confirmed), Confirmed),
            (Confirmed, Some(SelfDeclared), SelfDeclared),
            (Declared, Some(SelfDeclared), SelfDeclared),
            (SelfDeclared, Some(Confirmed), SelfDeclared),
            (Unknown, Some(Confirmed), Unknown),
            (Unknown, Some(SelfDeclared), Unknown),
            (Declared, Some(Unknown), Unknown),
        ];
        for (file, ceiling, counts) in cases {
            assert_eq!(file.under(ceiling), counts, "{file:?} under {ceiling:?}");
        }
    }

    #[test]
    fn worker_fx_accepts_ceiling_and_tiers_without_reencoding_legacy_frames() {
        let ceiling = json!({ "ceiling": "self-declared" });
        let tiers = json!([{
            "name": "read-only", "grade": "declared",
            "effects": { "read": "all", "write": [], "io": true },
            "unknown": ["legacy::read"]
        }]);
        let legacy = WorkerFx::parse(&ceiling).unwrap();
        assert_eq!(legacy.ceiling, Some(Grade::SelfDeclared));
        assert!(legacy.tiers.is_none());
        for wire in [
            ceiling,
            json!({ "tiers": tiers }),
            json!({
                "ceiling": "confirmed", "tiers": [{ "name": "closed", "grade": "enforced", "effects": {} }]
            }),
        ] {
            let parsed = WorkerFx::parse(&wire).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
        }
    }

    #[test]
    fn worker_fx_never_accepts_an_invalid_tier_as_unrestricted() {
        let tier =
            json!({ "name": "read-only", "grade": "declared", "effects": { "read": "all" } });
        for wire in [
            json!("confirmed"),
            json!({}),
            Value::Null,
            json!([]),
            json!({ "ceiling": "enforced" }),
            json!({ "ceiling": null }),
            json!({ "ceiling": "confirmed", "tiers": [] }),
            json!({ "tiers": null }),
            json!({ "tiers": [tier, tier] }),
            json!({ "tiers": [["a", {}, "declared"]] }),
            json!({ "tiers": [{ "name": "a", "grade": "declared", "effects": [] }] }),
            json!({ "tiers": [{ "name": "read-only", "grade": "declared", "effects": { "read": ["worker:"] } }] }),
            json!({ "ceiling": "confirmed", "sealed": false }),
        ] {
            assert!(WorkerFx::parse(&wire).is_err(), "{wire}");
        }
    }
}
