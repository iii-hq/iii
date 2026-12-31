// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A JSON Schema as a type of no language: the rules that each writer
//! shares. A `$ref` expands again at each use, so the schemas of one worker
//! have a [`Budget`]: a small schema can expand to billions of types.
//!
//! ```text
//! schema ──► Types::of ──► Ty ──► each writer: TypeScript, Rust, Python, Go
//! ```

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::super::json::Json;

/// The deepest schema that the generator reads; deeper is `Unknown`.
pub const DEPTH: usize = 32;

/// The most types that the schemas of one worker expand to.
pub const MAX_NODES: usize = 100_000;

/// The most bytes of property names, comments and literals that they expand to.
pub const MAX_TEXT: usize = 4 << 20;

/// A type of a schema.
#[derive(Clone, Debug, PartialEq)]
pub enum Ty {
    /// Any JSON value: no schema, or a schema that the generator does not read.
    Unknown,
    /// No value: the schema `false`.
    Never,
    /// A JSON type with no parts: `string`, `integer`, `number`, `boolean` or `null`.
    Kind(&'static str),
    /// One value of a `const` or an `enum`: a string, a number or a boolean.
    Literal(Json),
    Array(Box<Ty>),
    /// An object with no `properties`: the type of each value.
    Record(Box<Ty>),
    Object(Vec<Field>),
    Union(Vec<Ty>),
    Intersection(Vec<Ty>),
}

/// A property of an object type.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub key: String,
    /// The key is out of `required`.
    pub optional: bool,
    /// The `description` of the property.
    pub doc: Option<String>,
    pub ty: Ty,
}

/// What a language gives the rules of a type.
pub trait Lang {
    /// The text of a type that tells two types of a union apart: two types
    /// with one text are one type of the union.
    fn key(&self, ty: &Ty) -> String;
    /// The bytes of a literal in a file of the language, for the budget.
    fn literal_len(&self, value: &Json) -> usize;
}

/// What the schemas of one worker can still expand to.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    nodes: usize,
    text: usize,
    /// It ran out: each type after is `Unknown`, and the worker is an error.
    over: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Self::new()
    }
}

impl Budget {
    pub fn new() -> Self {
        Self::of(1)
    }

    /// The budget of `workers` workers.
    pub fn of(workers: usize) -> Self {
        Budget {
            nodes: MAX_NODES * workers,
            text: MAX_TEXT * workers,
            over: false,
        }
    }

    /// Takes `nodes` and `text` from the budget; false when it ran out.
    pub fn spend(&mut self, nodes: usize, text: usize) -> bool {
        match (self.nodes.checked_sub(nodes), self.text.checked_sub(text)) {
            (Some(nodes), Some(text)) if !self.over => {
                self.nodes = nodes;
                self.text = text;
                true
            }
            _ => {
                self.over = true;
                false
            }
        }
    }

    /// Whether it ran out.
    pub fn over(&self) -> bool {
        self.over
    }
}

/// The types of one schema: `root` is the schema whose `$ref`s it reads.
pub struct Types<'a, 'l> {
    root: &'a Json,
    lang: &'l dyn Lang,
    /// The schemas on the way, by address (0: not a `$ref`): a `$ref` to one
    /// of them is `Unknown`.
    path: Vec<usize>,
    pub budget: Budget,
    /// The `required` names of each object schema, by its address, read once:
    /// a `$ref` reads the same schema again at each use.
    required: HashMap<usize, Rc<HashSet<&'a str>>>,
    /// The target of each `$ref`, by the address of its text: a `$ref` is
    /// read, and its bytes spent, once.
    targets: HashMap<usize, Option<&'a Json>>,
}

impl<'a, 'l> Types<'a, 'l> {
    pub fn new(root: &'a Json, budget: Budget, lang: &'l dyn Lang) -> Self {
        Types {
            root,
            lang,
            path: Vec::new(),
            budget,
            required: HashMap::new(),
            targets: HashMap::new(),
        }
    }

    /// The schema at a `$ref`; None when the document has none there or the
    /// budget ran out.
    fn target(&mut self, reference: &'a Json) -> Option<&'a Json> {
        let address = std::ptr::from_ref(reference) as usize;
        if let Some(target) = self.targets.get(&address) {
            return *target;
        }
        let text = reference.as_str()?;
        let target = if self.budget.spend(0, text.len()) {
            pointer(self.root, text)
        } else {
            None
        };
        self.targets.insert(address, target);
        target
    }

    fn required_of(&mut self, schema: &'a Json) -> Rc<HashSet<&'a str>> {
        let names = self
            .required
            .entry(std::ptr::from_ref(schema) as usize)
            .or_insert_with(|| {
                Rc::new(
                    schema
                        .get("required")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(Json::as_str)
                        .collect(),
                )
            });
        Rc::clone(names)
    }

    /// The type of a schema. A schema that the generator does not read is `Unknown`.
    pub fn of(&mut self, schema: &'a Json) -> Ty {
        if !self.budget.spend(1, 0) {
            return Ty::Unknown;
        }
        match schema {
            Json::Bool(false) => return Ty::Never,
            Json::Object(map) if !map.is_empty() => {}
            _ => return Ty::Unknown,
        }
        if self.path.len() > DEPTH {
            return Ty::Unknown;
        }
        if let Some(reference) = schema.get("$ref").filter(|r| r.as_str().is_some()) {
            let Some(target) = self.target(reference) else {
                return Ty::Unknown;
            };
            let address = std::ptr::from_ref(target) as usize;
            if self.path.contains(&address) {
                return Ty::Unknown; // a schema that holds itself
            }
            self.path.push(address);
            let ty = self.of(target);
            self.path.pop();
            return ty;
        }
        for (key, join) in [("anyOf", false), ("oneOf", false), ("allOf", true)] {
            if let Some(items) = schema.get(key).and_then(Json::as_array) {
                self.path.push(0);
                let types: Vec<Ty> = items.iter().map(|item| self.of(item)).collect();
                self.path.pop();
                return if join {
                    self.intersection(types)
                } else {
                    self.union(types)
                };
            }
        }
        if let Some(value) = schema.get("const") {
            return self.literal(value);
        }
        if let Some(values) = schema.get("enum").and_then(Json::as_array) {
            let types = values.iter().map(|value| self.literal(value)).collect();
            return self.union(types);
        }
        match schema.get("type") {
            Some(Json::String(kind)) => self.of_kind(kind, schema),
            Some(Json::Array(kinds)) => {
                let kinds: Vec<&str> = kinds.iter().filter_map(Json::as_str).collect();
                let types = kinds
                    .into_iter()
                    .map(|kind| self.of_kind(kind, schema))
                    .collect();
                self.union(types)
            }
            _ if schema.get("properties").is_some() => self.of_kind("object", schema),
            _ if schema.get("items").is_some() => self.of_kind("array", schema),
            _ => Ty::Unknown,
        }
    }

    fn of_kind(&mut self, kind: &str, schema: &'a Json) -> Ty {
        if !self.budget.spend(1, 0) {
            return Ty::Unknown;
        }
        match kind {
            "string" => Ty::Kind("string"),
            "integer" => Ty::Kind("integer"),
            "number" => Ty::Kind("number"),
            "boolean" => Ty::Kind("boolean"),
            "null" => Ty::Kind("null"),
            "array" => {
                self.path.push(0);
                let item = match schema.get("items") {
                    Some(item @ (Json::Object(_) | Json::Bool(_))) => self.of(item),
                    _ => Ty::Unknown,
                };
                self.path.pop();
                Ty::Array(Box::new(item))
            }
            "object" => {
                let properties = schema.get("properties").and_then(Json::as_obj);
                let required = self.required_of(schema);
                self.path.push(0);
                let ty = match properties.filter(|p| !p.is_empty()) {
                    Some(properties) => {
                        let mut fields = Vec::with_capacity(properties.len());
                        for (key, value) in properties {
                            let doc = value.get("description").and_then(Json::as_str);
                            if !self.budget.spend(0, key.len() + doc.map_or(0, str::len)) {
                                break;
                            }
                            fields.push(Field {
                                key: key.clone(),
                                optional: !required.contains(key.as_str()),
                                doc: doc.map(str::to_string),
                                ty: self.of(value),
                            });
                        }
                        Ty::Object(fields)
                    }
                    None => match schema.get("additionalProperties") {
                        Some(extra @ Json::Object(_)) => Ty::Record(Box::new(self.of(extra))),
                        _ => Ty::Record(Box::new(Ty::Unknown)),
                    },
                };
                self.path.pop();
                ty
            }
            _ => Ty::Unknown,
        }
    }

    fn literal(&mut self, value: &Json) -> Ty {
        let ty = match value {
            Json::String(_) | Json::Number(_) | Json::Bool(_) => Ty::Literal(value.clone()),
            Json::Null => Ty::Kind("null"),
            _ => Ty::Unknown,
        };
        let text = match &ty {
            Ty::Literal(value) => self.lang.literal_len(value),
            _ => 0,
        };
        if self.budget.spend(1, text) {
            ty
        } else {
            Ty::Unknown
        }
    }

    /// A union with no nested union and each type once.
    fn union(&self, types: Vec<Ty>) -> Ty {
        let mut out: Vec<Ty> = Vec::new();
        let mut seen = HashSet::new();
        for ty in types {
            let parts = match ty {
                Ty::Union(parts) => parts,
                other => vec![other],
            };
            for part in parts {
                if seen.insert(self.lang.key(&part)) {
                    out.push(part);
                }
            }
        }
        match out.len() {
            0 => Ty::Never,
            1 => out.remove(0),
            _ => Ty::Union(out),
        }
    }

    fn intersection(&self, types: Vec<Ty>) -> Ty {
        let mut out: Vec<Ty> = Vec::new();
        let mut seen = HashSet::new();
        for ty in types {
            if seen.insert(self.lang.key(&ty)) {
                out.push(ty);
            }
        }
        match out.len() {
            0 => Ty::Unknown,
            1 => out.remove(0),
            _ => Ty::Intersection(out),
        }
    }
}

/// The schema at a `$ref` of this document: `#/definitions/Expect`.
pub fn pointer<'a>(root: &'a Json, reference: &str) -> Option<&'a Json> {
    let path = reference.strip_prefix('#')?;
    if path.is_empty() {
        return Some(root);
    }
    let mut at = root;
    for part in path.strip_prefix('/')?.split('/') {
        let part = part.replace("~1", "/").replace("~0", "~");
        at = match at {
            Json::Object(map) => map.get(&part)?,
            Json::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(at)
}

/// The types of the request and the response of each function of a worker,
/// with one budget: the top-level `description` of a schema counts before it
/// is read. `Err(id)`: the budget ran out at that function.
pub struct Schemas<'a> {
    pub budget: Budget,
    lang: &'a dyn Lang,
}

/// The type of one schema of a function, and its top-level `description`.
pub struct Root<'a> {
    pub doc: Option<&'a str>,
    pub ty: Ty,
}

impl<'a> Schemas<'a> {
    /// The schemas of one worker.
    pub fn new(lang: &'a dyn Lang) -> Self {
        Self::of(1, lang)
    }

    /// The schemas of `workers` workers in one file: each has its budget.
    pub fn of(workers: usize, lang: &'a dyn Lang) -> Self {
        Schemas {
            budget: Budget::of(workers),
            lang,
        }
    }

    /// The type of `schema`; None when the budget ran out.
    pub fn root<'s>(&mut self, schema: &'s Json) -> Option<Root<'s>> {
        let doc = schema.get("description").and_then(Json::as_str);
        if !self.budget.spend(0, doc.map_or(0, str::len)) {
            return None;
        }
        let mut types = Types::new(schema, self.budget, self.lang);
        let ty = types.of(schema);
        self.budget = types.budget;
        (!self.budget.over()).then_some(Root { doc, ty })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rules with a key of no language.
    struct Plain;

    impl Lang for Plain {
        fn key(&self, ty: &Ty) -> String {
            format!("{ty:?}")
        }
        fn literal_len(&self, value: &Json) -> usize {
            format!("{value:?}").len()
        }
    }

    fn ty(schema: serde_json::Value) -> Ty {
        let schema = Json::from(&schema);
        Types::new(&schema, Budget::new(), &Plain).of(&schema)
    }

    #[test]
    fn integer_and_number_stay_apart() {
        assert_eq!(
            ty(serde_json::json!({ "type": ["integer", "number", "integer"] })),
            Ty::Union(vec![Ty::Kind("integer"), Ty::Kind("number")])
        );
        assert_eq!(
            ty(serde_json::json!({ "enum": ["a", null] })),
            Ty::Union(vec![Ty::Literal(Json::from("a")), Ty::Kind("null")])
        );
    }

    #[test]
    fn a_ref_is_read_and_spent_once() {
        // 20,000 uses of one `$ref` of 2 MiB: read at each use, it is 40 GiB
        // of work; read once, its bytes count once.
        let key = "k".repeat(2 << 20);
        let long = format!("#/definitions/{key}");
        let short = "#/definitions/big";
        let uses = 20_000;
        let schema = serde_json::json!({
            "definitions": { "big": { "$ref": long }, key: { "type": "string" } },
            "anyOf": vec![serde_json::json!({ "$ref": short }); uses]
        });
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let schema = Json::from(&schema);
            let mut types = Types::new(&schema, Budget::new(), &Plain);
            let _ = done.send((types.of(&schema), types.budget));
        });
        let (ty, budget) = wait
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the type within 30 s");
        assert_eq!(ty, Ty::Kind("string"));
        assert!(!budget.over());
        assert_eq!(MAX_TEXT - budget.text, uses * short.len() + long.len());
    }

    #[test]
    fn a_ref_to_a_schema_on_the_way_is_unknown() {
        let schema = serde_json::json!({
            "definitions": {
                "A": { "type": "array", "items": { "$ref": "#/definitions/B" } },
                "B": { "$ref": "#/definitions/A" }
            },
            "$ref": "#/definitions/A"
        });
        assert_eq!(
            ty(schema),
            Ty::Array(Box::new(Ty::Unknown)),
            "B reads A again: A is on the way"
        );
    }

    #[test]
    fn a_budget_that_ran_out_stays_out() {
        let mut budget = Budget::new();
        assert!(budget.spend(MAX_NODES, MAX_TEXT));
        assert!(!budget.spend(1, 0));
        assert!(budget.over());
        assert!(!budget.spend(0, 0), "over stays over");
    }
}
