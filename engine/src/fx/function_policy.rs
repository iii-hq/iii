// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::HashSet;

use iii_fx_policy::{FunctionId, NamedTier, Origin, ScopeLimit, builtin};
use serde_json::{Map, Value};

const MARKER: &str = "x-iii-function-ref";
const SCHEMA_LIMIT: usize = 4096;
const DEPTH_LIMIT: usize = 64;

pub(crate) struct FunctionPolicy {
    pub bound: Option<FunctionBound>,
    pub references: Option<ReferencePlan>,
}

pub(crate) struct FunctionBound {
    pub scope: ScopeLimit,
    declared: Value,
    private: bool,
}

impl FunctionBound {
    pub(crate) fn public_declaration(&self) -> Option<&Value> {
        (!self.private).then_some(&self.declared)
    }
}

impl FunctionPolicy {
    pub(crate) fn compile(
        id: &str,
        bound: Option<&Value>,
        schema: Option<&Value>,
        assigned: Option<&ScopeLimit>,
        private: bool,
    ) -> Result<Option<Self>, &'static str> {
        let references = schema.map(ReferencePlan::compile).transpose()?.flatten();
        if bound.is_none() && references.is_none() {
            return Ok(None);
        }
        let id = FunctionId::new(id).map_err(|_| "function policy requires a valid function id")?;
        let bound = bound
            .map(|value| {
                resolve_bound(id, value, assigned).map(|scope| FunctionBound {
                    scope,
                    declared: value.clone(),
                    private,
                })
            })
            .transpose()?;
        Ok(Some(Self { bound, references }))
    }
}

fn resolve_bound(
    id: FunctionId,
    value: &Value,
    assigned: Option<&ScopeLimit>,
) -> Result<ScopeLimit, &'static str> {
    let invalid =
        "invalid function bound: expected a tier name or an object with grade and effects";
    let tier = match value {
        Value::String(name) => match name.as_str() {
            "read-only" => builtin::read_only(),
            "enforced" => builtin::enforced(),
            name => assigned
                .and_then(|scope| {
                    scope
                        .tiers()
                        .iter()
                        .find(|tier| tier.name().as_str() == name)
                })
                .cloned()
                .ok_or(
                    "function bound names neither a built-in nor a tier assigned to this worker",
                )?,
        },
        Value::Object(fields) if !fields.contains_key("name") => {
            // Reuse the shared strict NamedTier grammar and supply only its engineering label.
            let mut fields = fields.clone();
            fields.insert("name".into(), Value::String("inline".into()));
            serde_json::from_value::<NamedTier>(Value::Object(fields)).map_err(|_| invalid)?
        }
        _ => return Err(invalid),
    };
    ScopeLimit::new(Origin::Bound(id), vec![tier]).map_err(|_| invalid)
}

#[derive(Clone)]
pub(crate) enum ReferencePlan {
    Reference,
    Object(Vec<Property>),
    /// Each item of an array. Only the args of an observer have one.
    List(Box<ReferencePlan>),
}

#[derive(Clone)]
pub(crate) struct Property {
    name: String,
    required: bool,
    plan: ReferencePlan,
}

// Only visit subschemas, never arbitrary values from examples/default/const, etc.
const MAPS: &[&str] = &[
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
];
const LISTS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];
const SINGLE: &[&str] = &[
    "additionalProperties",
    "additionalItems",
    "unevaluatedProperties",
    "unevaluatedItems",
    "propertyNames",
    "items",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];
const DEFINITIONS: &[&str] = &["$defs", "definitions"];

fn children<'a>(
    schema: &'a Map<String, Value>,
    keyword: &str,
) -> Box<dyn Iterator<Item = &'a Value> + 'a> {
    let value = schema.get(keyword);
    if MAPS.contains(&keyword) || DEFINITIONS.contains(&keyword) {
        Box::new(
            value
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(Map::values),
        )
    } else if LISTS.contains(&keyword) || keyword == "items" && value.is_some_and(Value::is_array) {
        Box::new(value.and_then(Value::as_array).into_iter().flatten())
    } else {
        Box::new(value.into_iter())
    }
}

fn has_declaration(schema: &Value) -> bool {
    let mut pending = vec![schema];
    while let Some(schema) = pending.pop() {
        if let Some(schema) = schema.as_object() {
            if schema.contains_key(MARKER) {
                return true;
            }
            for keyword in MAPS.iter().chain(LISTS).chain(SINGLE).chain(DEFINITIONS) {
                pending.extend(children(schema, keyword));
            }
        }
    }
    false
}

fn nullable_type(schema: &Map<String, Value>, expected: &str) -> bool {
    match schema.get("type") {
        None => false,
        Some(Value::String(t)) => t == expected,
        Some(Value::Array(types)) if types.len() == 2 => {
            types.iter().any(|t| t == expected) && types.iter().any(|t| t == "null")
        }
        _ => false,
    }
}

const UNSUPPORTED: &str = "unsupported or ambiguous marked function-reference schema";
const INDIRECTION: &str =
    "marked function-reference schema requires acyclic local definition pointers";

struct Compiler<'a> {
    root: &'a Value,
    /// Whether an array can have marked items.
    lists: bool,
    active: Vec<&'a Value>,
    remaining: usize,
}

impl ReferencePlan {
    /// `(name, required, plan)` of each property, in the order of the names.
    pub(crate) fn object<const N: usize>(properties: [(&str, bool, Self); N]) -> Self {
        debug_assert!(properties.is_sorted_by(|a, b| a.0 < b.0));
        Self::Object(
            properties
                .into_iter()
                .map(|(name, required, plan)| Property {
                    name: name.to_owned(),
                    required,
                    plan,
                })
                .collect(),
        )
    }

    pub(crate) fn property(&self, name: &str) -> Option<(&str, &Self)> {
        let Self::Object(properties) = self else {
            return None;
        };
        let index = properties
            .binary_search_by(|p| p.name.as_str().cmp(name))
            .ok()?;
        let property = &properties[index];
        Some((&property.name, &property.plan))
    }

    pub(crate) fn properties(&self) -> impl Iterator<Item = (&str, &Self)> {
        match self {
            Self::Reference | Self::List(_) => &[][..],
            Self::Object(properties) => properties.as_slice(),
        }
        .iter()
        .map(|p| (p.name.as_str(), &p.plan))
    }

    fn compile(schema: &Value) -> Result<Option<Self>, &'static str> {
        Self::compile_with(schema, false)
    }

    /// The plan of an `args_format`.
    pub(crate) fn compile_args(schema: &Value) -> Result<Option<Self>, &'static str> {
        Self::compile_with(schema, true)
    }

    fn compile_with(schema: &Value, lists: bool) -> Result<Option<Self>, &'static str> {
        if !has_declaration(schema) {
            return Ok(None);
        }
        let mut compiler = Compiler {
            root: schema,
            lists,
            active: Vec::new(),
            remaining: SCHEMA_LIMIT,
        };
        // A declared annotation must not silently disappear behind an unsupported path.
        compiler.visit(schema)?.map(Some).ok_or(UNSUPPORTED)
    }

    pub(crate) fn resolve<'a>(&self, input: &'a Value, ids: &mut Vec<&'a str>) -> Result<(), ()> {
        match self {
            Self::Reference => ids.push(input.as_str().ok_or(())?),
            Self::Object(properties) => {
                let fields = input.as_object().ok_or(())?;
                for property in properties {
                    match fields.get(&property.name) {
                        Some(value) => property.plan.resolve(value, ids)?,
                        None if property.required => return Err(()),
                        None => (),
                    }
                }
            }
            Self::List(item) => {
                for value in input.as_array().ok_or(())? {
                    item.resolve(value, ids)?;
                }
            }
        }
        Ok(())
    }

    /// Each function id in `args`, which their schema accepted, with the field that has it. `null`
    /// names no function.
    pub(crate) fn named<'a>(
        &self,
        args: &'a Value,
        field: &str,
        found: &mut impl FnMut(&str, &'a str),
    ) {
        match (self, args) {
            (Self::Reference, Value::String(id)) => found(field, id),
            (Self::Object(properties), Value::Object(fields)) => {
                for property in properties {
                    if let Some(value) = fields.get(&property.name) {
                        let field = match field {
                            "" => property.name.clone(),
                            parent => format!("{parent}.{}", property.name),
                        };
                        property.plan.named(value, &field, found);
                    }
                }
            }
            (Self::List(item), Value::Array(items)) => {
                for value in items {
                    item.named(value, field, found);
                }
            }
            _ => (),
        }
    }
}

impl<'a> Compiler<'a> {
    fn visit(&mut self, value: &'a Value) -> Result<Option<ReferencePlan>, &'static str> {
        let Some(schema) = value.as_object() else {
            return Ok(None);
        };
        if self.remaining == 0 || self.active.len() >= DEPTH_LIMIT {
            return Err(UNSUPPORTED);
        }
        if self.active.iter().any(|node| std::ptr::eq(*node, value)) {
            return Err(INDIRECTION);
        }
        self.remaining -= 1;
        self.active.push(value);
        let plan = self.node(schema);
        self.active.pop();
        plan
    }

    fn node(
        &mut self,
        schema: &'a Map<String, Value>,
    ) -> Result<Option<ReferencePlan>, &'static str> {
        if schema.contains_key("$dynamicRef")
            || schema.contains_key("$recursiveRef")
            || (self.active.len() > 1 && (schema.contains_key("$id") || schema.contains_key("id")))
        {
            return Err(INDIRECTION);
        }
        let mut candidates = Vec::new();
        if let Some(reference) = schema.get("$ref") {
            let pointer = reference
                .as_str()
                .and_then(|s| s.strip_prefix('#'))
                .ok_or(INDIRECTION)?;
            if !(pointer.starts_with("/$defs/") || pointer.starts_with("/definitions/"))
                || pointer.contains('%')
            {
                return Err(INDIRECTION);
            }
            if let Some(plan) = self.visit(
                self.root
                    .pointer(pointer)
                    .filter(|v| v.is_object() || v.is_boolean())
                    .ok_or(INDIRECTION)?,
            )? {
                candidates.push(plan);
            }
        }
        if let Some(marker) = schema.get(MARKER) {
            if marker != &Value::Bool(true) || !nullable_type(schema, "string") {
                return Err(UNSUPPORTED);
            }
            candidates.push(ReferencePlan::Reference);
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            let mut paths = Vec::new();
            let mut required = None;
            for (name, child) in properties {
                if let Some(plan) = self.visit(child)? {
                    if required.is_none() {
                        required = Some(match schema.get("required") {
                            None => HashSet::new(),
                            Some(Value::Array(fields)) => fields
                                .iter()
                                .map(|field| field.as_str().ok_or(UNSUPPORTED))
                                .collect::<Result<HashSet<_>, _>>()?,
                            _ => return Err(UNSUPPORTED),
                        });
                    }
                    paths.push(Property {
                        name: name.clone(),
                        required: required
                            .as_ref()
                            .is_some_and(|names| names.contains(name.as_str())),
                        plan,
                    });
                }
            }
            if !paths.is_empty() {
                if schema.contains_key("type") && !nullable_type(schema, "object") {
                    return Err(UNSUPPORTED);
                }
                // Conditional requiredness isn't an unambiguous property path.
                if [
                    "if",
                    "then",
                    "else",
                    "dependentSchemas",
                    "dependentRequired",
                    "dependencies",
                ]
                .iter()
                .any(|key| schema.contains_key(*key))
                {
                    return Err(UNSUPPORTED);
                }
                paths.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                candidates.push(ReferencePlan::Object(paths));
            }
        }
        let list = self.lists && schema.get("items").is_some_and(Value::is_object);
        if list && let Some(item) = self.visit(&schema["items"])? {
            // `items` is not each item when there are `prefixItems`.
            if !nullable_type(schema, "array") || schema.contains_key("prefixItems") {
                return Err(UNSUPPORTED);
            }
            candidates.push(ReferencePlan::List(Box::new(item)));
        }
        for keyword in MAPS
            .iter()
            .chain(LISTS)
            .chain(SINGLE)
            .copied()
            .filter(|key| *key != "properties" && !(list && *key == "items"))
        {
            let branches = schema.get(keyword).and_then(Value::as_array);
            let unambiguous = match (keyword, branches) {
                ("allOf", Some(list)) => list.len() == 1,
                ("oneOf" | "anyOf", Some(list)) => {
                    list.len() == 2
                        && list.iter().any(|v| {
                            v.as_object().is_some_and(|o| {
                                o.len() == 1 && o.get("type").is_some_and(|t| t == "null")
                            })
                        })
                }
                _ => false,
            };
            for child in children(schema, keyword) {
                if let Some(plan) = self.visit(child)? {
                    if !unambiguous {
                        return Err(UNSUPPORTED);
                    }
                    candidates.push(plan);
                }
            }
        }
        if candidates.len() > 1 {
            return Err(UNSUPPORTED);
        }
        // Constraints that overlay a marked path can change its requiredness.
        if !candidates.is_empty()
            && ["$ref", "allOf", "anyOf", "oneOf"]
                .iter()
                .filter(|k| schema.contains_key(**k))
                .count()
                > 1
        {
            return Err(UNSUPPORTED);
        }
        if !candidates.is_empty()
            && ["$ref", "allOf", "anyOf", "oneOf"]
                .iter()
                .any(|key| schema.contains_key(*key))
            && [
                "properties",
                "required",
                "dependentRequired",
                "dependentSchemas",
                "dependencies",
            ]
            .iter()
            .any(|key| schema.contains_key(*key))
        {
            return Err(UNSUPPORTED);
        }
        Ok(candidates.pop())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_args_can_mark_the_items_of_an_array() {
        let marker = json!({"type":"string", "x-iii-function-ref":true});
        let schema = json!({"type":"object", "properties":{
            "after":{"type":["string", "null"], "x-iii-function-ref":true},
            "hooks":{"type":"object", "properties":{"ids":{"type":"array", "items":marker}}},
            "path":{"type":"string"}
        }});
        assert!(matches!(ReferencePlan::compile(&schema), Err(UNSUPPORTED)));
        let plan = ReferencePlan::compile_args(&schema).unwrap().unwrap();
        let args = json!({"after":null, "hooks":{"ids":["a::b", "c::d"]}, "path":"e::f"});
        let mut named = Vec::new();
        plan.named(&args, "", &mut |field, id| {
            named.push((field.to_owned(), id))
        });
        let field = String::from("hooks.ids");
        assert_eq!(named, [(field.clone(), "a::b"), (field, "c::d")]);

        for unclear in [
            json!({"type":"array", "items":[marker]}),
            json!({"items":marker}),
            json!({"type":"array", "items":marker, "contains":marker}),
            json!({"type":"array", "items":marker, "prefixItems":[{"type":"string"}]}),
            json!({"type":"object", "additionalProperties":marker}),
        ] {
            assert!(ReferencePlan::compile_args(&unclear).is_err(), "{unclear}");
        }
    }

    #[test]
    fn required_names_apply_only_to_objects_with_marked_properties() {
        let marker = json!({"type":"string", "x-iii-function-ref":true});
        let mut schema = json!({
            "properties": {
                "first": marker,
                "second": marker,
                "optional": marker,
                "untouched": {"properties": {"plain":{"type":"string"}}, "required":[42]}
            },
            "required":["first", "second", "second"]
        });
        let plan = ReferencePlan::compile(&schema).unwrap().unwrap();
        let input = json!({"first":"a::read", "second":"b::read"});
        let mut ids = Vec::new();
        plan.resolve(&input, &mut ids).unwrap();
        assert_eq!(ids, ["a::read", "b::read"]);
        assert!(
            plan.resolve(&json!({"first":"a::read"}), &mut Vec::new())
                .is_err()
        );

        schema["required"] = json!(["first", "second", 42]);
        assert!(matches!(ReferencePlan::compile(&schema), Err(UNSUPPORTED)));
    }
}
