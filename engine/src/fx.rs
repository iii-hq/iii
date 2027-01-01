// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the effects that a function registers.
//!
//! The SDK of a worker reads the worker's `interface.json` and sends, with the
//! registration of each function, its `effects`:
//! `{"list": [..], "laws": [..], "earned_by": {..}}`. The engine keeps them with
//! the function and shows them in `engine::functions::info`.
//!
//! No worker says its grade. `earned_by` says what a tool did to know the
//! effects, in any language, and the engine gives the grade for that. A `grade`
//! in the registration only lowers it.
//!
//! A worker may send effect sets and a grade ceiling (`fx` of
//! `engine::workers::register`). The ceiling caps the grade of its functions.

use iii_fx_policy::{
    EarnedBy, EarnedGrade, Name, NamedEffectSet, Origin, ScopeLimit, earned_grade,
};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub mod context;
pub(crate) mod enforced;
pub(crate) mod function_policy;
pub mod graph;
pub(crate) mod refusal;
pub(crate) mod route;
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
    /// The effects cover all that the code can do: a test in which each case passed ran
    /// every line, or a compiler followed each path, and nothing can hide an effect.
    Confirmed,
}

impl Grade {
    fn of(earned: EarnedGrade) -> Self {
        match earned {
            EarnedGrade::Unknown => Self::Unknown,
            EarnedGrade::SelfDeclared => Self::SelfDeclared,
            EarnedGrade::Declared => Self::Declared,
            EarnedGrade::Confirmed | EarnedGrade::Enforced => Self::Confirmed,
        }
    }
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
    /// An ordered, nonempty list of the worker's named effect set blocks, when present.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<Vec<Value>>")]
    pub(crate) allowed_effects: Option<Vec<NamedEffectSet>>,
}

impl WorkerFx {
    /// The names of its effect sets, in order.
    pub(crate) fn effect_set_names(&self) -> Vec<String> {
        let allowed_effects = self.allowed_effects.iter().flatten();
        allowed_effects
            .map(|effect_set| effect_set.name().to_string())
            .collect()
    }

    pub(crate) fn scope(
        &self,
        name: Option<&str>,
        worker_id: &str,
    ) -> Result<Option<ScopeLimit>, String> {
        let Some(allowed_effects) = &self.allowed_effects else {
            return Ok(None);
        };
        // Friendly worker labels need not fit the effect set grammar. The registered
        // connection id is the stable origin in that case.
        let name = name
            .and_then(|name| Name::new(name).ok())
            .map_or_else(|| Name::new(worker_id), Ok)
            .map_err(|error| error.to_string())?;
        ScopeLimit::new(Origin { worker: name }, allowed_effects.clone())
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// Reads the `fx` object. Refuses malformed declarations before the worker
    /// can register a function or route a call without its intended limit.
    pub fn parse(value: &Value) -> Result<Self, String> {
        if !value.is_object() {
            return Err("expected an object containing ceiling or allowed_effects".into());
        }
        let fx = Self::deserialize(value).map_err(|error| error.to_string())?;
        if let Some(allowed_effects) = &fx.allowed_effects {
            ScopeLimit::validate_effect_sets(allowed_effects).map_err(|error| error.to_string())?;
        } else if fx.ceiling.is_none() {
            return Err("expected at least one of ceiling or allowed_effects".into());
        }
        Ok(fx)
    }
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// An error that a function ends with, as its callers get it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Throws {
    /// The code of the error, as `OUT_OF_STOCK`.
    pub code: String,
    /// How it is known: `seen` when a test saw it. Absent: the word of the author, or of the
    /// compiler that `earned_by` names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// The JSON Schema of what the error carries beside its code. Absent: nobody says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Value>")]
    pub payload: Option<Value>,
}

/// A law that the author of a function states. `earned_by.laws` says which ones a test kept.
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
    /// What the function earned. In a registration: an upper limit, and none when absent.
    #[serde(default = "no_limit", deserialize_with = "limit")]
    pub grade: Grade,
    /// `null` or absent: no laws, as for a function with no source.
    #[serde(default)]
    pub laws: Option<Vec<Law>>,
    /// The errors that the function ends with. Absent: nobody says, and it can have some.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throws: Option<Vec<Throws>>,
    /// What a tool did to know the effects: its name, its method (`stated`, `read`, `tested`,
    /// `compiled` or `proved`), and its `gaps`. Absent: they are the word of the author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Value>")]
    pub earned_by: Option<EarnedBy>,
    /// What the function needs for a higher grade. The engine writes it.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub needs: Option<String>,
}

/// An SDK sends `null` for an entry with no `grade`.
fn limit<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Grade, D::Error> {
    Ok(Option::<Grade>::deserialize(deserializer)?.unwrap_or_else(no_limit))
}

fn no_limit() -> Grade {
    Grade::Confirmed
}

/// The kinds of an item that name a resource or a host in `name`.
const NAMED_KINDS: [&str; 6] = ["read", "write", "delete", "get", "post", "connect"];
/// The kinds of an item that name a function in `function`: a call, a
/// call to a function that has no `interface.json`, and an observer that the
/// function makes of another one.
const FUNCTION_KINDS: [&str; 3] = ["call", "unknown", "observe"];

impl FunctionEffects {
    /// Reads the `effects` of a registration. An error says what is wrong;
    /// the function then registers with no effects, as `unknown`.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let mut effects = Self::deserialize(value).map_err(|error| error.to_string())?;
        for (index, item) in effects.list.iter().flatten().enumerate() {
            check_item(item).map_err(|reason| format!("list[{index}]: {reason}"))?;
        }
        if effects.throws.iter().flatten().any(|e| e.code.is_empty()) {
            return Err("an error of `throws` has no `code`".into());
        }
        let earned = earned_grade(
            effects.list.is_some(),
            Some(effects.grade.into()),
            effects.earned_by.as_ref(),
        );
        effects.grade = Grade::of(earned);
        effects.needs = match &effects.earned_by {
            _ if effects.list.is_none() => None,
            Some(by) => by.supports().1,
            None => Some("no tool says how it knows the effects (`earned_by`)".into()),
        };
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
            "laws": ["idempotent"],
            "throws": [
                { "code": "NOT_FOUND", "evidence": "seen", "payload": { "type": "object", "properties": { "id": { "type": "string" } } } },
                { "code": "FULL" }
            ],
            "earned_by": { "tool": "test", "method": "compiled", "gaps": [] }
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

    /// The worker of any language sends what its tool did; the engine gives the grade for it,
    /// and says what a higher one needs. The word of the worker alone is only its word.
    #[test]
    fn the_engine_gives_the_grade_for_what_the_tool_did() {
        let parse = |value: Value| FunctionEffects::parse(&value).unwrap();
        let word = parse(json!({ "list": [], "grade": "confirmed" }));
        assert_eq!(word.grade, Grade::SelfDeclared);
        assert!(word.needs.unwrap().contains("earned_by"));

        let compiled = json!({ "tool": "blood", "method": "compiled", "gaps": [] });
        for grade in [None, Some(Value::Null)] {
            let mut value = json!({ "list": [], "earned_by": compiled });
            if let Some(grade) = grade {
                value["grade"] = grade;
            }
            let earned = parse(value);
            assert_eq!((earned.grade, earned.needs), (Grade::Confirmed, None));
        }
        let lowered = parse(json!({ "list": [], "grade": "declared", "earned_by": compiled }));
        assert_eq!(lowered.grade, Grade::Declared);

        let gap = json!({ "tool": "blood", "method": "compiled", "gaps": ["calls C: `getpid`"] });
        let earned = parse(json!({ "list": [], "grade": "confirmed", "earned_by": gap }));
        assert_eq!(earned.grade, Grade::Declared);
        assert!(earned.needs.unwrap().contains("getpid"));
        // The answer of the engine is never read back as the word of a worker.
        let told = FunctionEffects::parse(&json!({ "list": [], "needs": "nothing" }));
        assert_ne!(
            told.ok().and_then(|told| told.needs).as_deref(),
            Some("nothing")
        );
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

        let none = json!({ "list": [], "grade": "declared", "laws": [],
            "earned_by": { "tool": "test", "method": "compiled", "gaps": [] } });
        let effects = FunctionEffects::parse(&none).unwrap();
        assert_eq!(effects.list, Some(Vec::new()));
        assert_eq!(serde_json::to_value(&effects).unwrap(), none);
    }

    #[test]
    fn malformed_effects_say_what_is_wrong() {
        let cases = [
            (json!("write notes:Notes"), "invalid type"),
            (json!({ "grade": "confirmed" }), "missing field `list`"),
            (json!({ "list": [], "earned_by": "blood" }), "invalid type"),
            (
                json!({ "list": [], "grade": "enforced" }),
                "unknown variant",
            ),
            (
                json!({ "list": [], "grade": "declared", "laws": ["pure"] }),
                "unknown variant",
            ),
            (
                json!({ "list": [], "grade": "declared", "effect_set": "x" }),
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
    fn worker_fx_accepts_ceiling_and_effect_sets_without_reencoding_legacy_frames() {
        let ceiling = json!({ "ceiling": "self-declared" });
        let allowed_effects = json!([{
            "name": "read-only", "grade": "declared",
            "effects": { "read": "all", "write": [], "io": true },
            "unknown": ["legacy::read"]
        }]);
        let legacy = WorkerFx::parse(&ceiling).unwrap();
        assert_eq!(legacy.ceiling, Some(Grade::SelfDeclared));
        assert!(legacy.allowed_effects.is_none());
        for wire in [
            ceiling,
            json!({ "allowed_effects": allowed_effects }),
            json!({
                "ceiling": "confirmed", "allowed_effects": [{ "name": "closed", "grade": "enforced", "effects": {} }]
            }),
        ] {
            let parsed = WorkerFx::parse(&wire).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
        }
    }

    #[test]
    fn worker_fx_never_accepts_an_invalid_effect_set_as_unrestricted() {
        let effect_set =
            json!({ "name": "read-only", "grade": "declared", "effects": { "read": "all" } });
        for wire in [
            json!("confirmed"),
            json!({}),
            Value::Null,
            json!([]),
            json!({ "ceiling": "enforced" }),
            json!({ "ceiling": null }),
            json!({ "ceiling": "confirmed", "allowed_effects": [] }),
            json!({ "allowed_effects": null }),
            json!({ "allowed_effects": [effect_set, effect_set] }),
            json!({ "allowed_effects": [["a", {}, "declared"]] }),
            json!({ "allowed_effects": [{ "name": "a", "grade": "declared", "effects": [] }] }),
            json!({ "allowed_effects": [{ "name": "read-only", "grade": "declared", "effects": { "read": ["worker:"] } }] }),
            json!({ "ceiling": "confirmed", "sealed": false }),
        ] {
            assert!(WorkerFx::parse(&wire).is_err(), "{wire}");
        }
    }
}
