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
//! the function and shows them in `engine::functions::info`. It does not
//! check a call against them.
//!
//! A worker that compose starts also sends a ceiling (`fx` of
//! `engine::workers::register`). The grade that counts is the grade of the
//! file, at most that ceiling. The engine computes it when it is read.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub mod context;
pub mod graph;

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

impl Grade {
    /// The grade that counts: this grade, at most `ceiling`. No ceiling
    /// keeps this grade.
    pub fn under(self, ceiling: Option<Grade>) -> Grade {
        ceiling.map_or(self, |ceiling| self.min(ceiling))
    }
}

/// The `fx` of `engine::workers::register`: what compose says about a
/// worker that it starts (env `III_FX`, which the SDK sends on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerFx {
    /// The highest grade that a function of the worker can have.
    pub ceiling: Grade,
}

impl WorkerFx {
    /// Reads the `fx` of a registration. An error says what is wrong; the
    /// engine then refuses the registration.
    pub fn parse(value: &Value) -> Result<Self, String> {
        Self::deserialize(value).map_err(|error| error.to_string())
    }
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
                { "kind": "write", "name": "notes:Notes", "place": { "memory": "notes" }, "grade": "ran" },
                { "kind": "call", "function": "state::get", "grade": "seen" },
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
    fn worker_fx_has_a_ceiling_and_nothing_else() {
        assert_eq!(
            WorkerFx::parse(&json!({ "ceiling": "self-declared" })).unwrap(),
            WorkerFx {
                ceiling: Grade::SelfDeclared
            }
        );
        let cases = [
            (json!("confirmed"), "invalid type"),
            (json!({}), "missing field `ceiling`"),
            (json!({ "ceiling": "enforced" }), "unknown variant"),
            (json!({ "ceiling": null }), "invalid type"),
            (
                json!({ "ceiling": "confirmed", "tiers": [] }),
                "unknown field `tiers`",
            ),
        ];
        for (value, reason) in cases {
            let error = WorkerFx::parse(&value).unwrap_err();
            assert!(error.contains(reason), "{value}: {error}");
        }
    }
}
