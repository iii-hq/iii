// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The types of a function in a language whose object types have names
//! (Rust, Python, Go): each object of a schema is a [`Def`], a struct or a
//! `TypedDict`, named from the place where the schema has it.
//!
//! ```text
//! SetInput            the request of `state::set`
//! StatusOutputApplied the object at `applied` of the response of `status`
//! ListOutputItem      the object of each item of an array
//! ```

use std::collections::HashSet;

use super::super::json::Json;
use super::super::target::pascal;
use super::schema::{Field, Ty};

/// A type name longer than this is cut: each level of a schema adds a part
/// to the name, and a deep schema with long keys has long names.
const MAX_NAME: usize = 120;

/// A named object type: a struct, or a `TypedDict`.
#[derive(Clone, Debug, PartialEq)]
pub struct Def {
    pub name: String,
    pub doc: Option<String>,
    pub fields: Vec<DefField>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DefField {
    pub key: String,
    pub doc: Option<String>,
    pub optional: bool,
    pub shape: Shape,
}

/// A type with each object as a name.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Unknown,
    Never,
    /// `string`, `integer`, `number`, `boolean` or `null`.
    Kind(&'static str),
    /// One of these values: strings, numbers, booleans.
    Literals(Vec<Json>),
    Array(Box<Shape>),
    Map(Box<Shape>),
    Named(String),
    /// A type, or null.
    Nullable(Box<Shape>),
    /// Two or more types, none null. Only in a language with unions.
    Union(Vec<Shape>),
}

/// The names of one module of a language, and the rules of its types.
pub struct Namer {
    taken: HashSet<String>,
    /// The language has a union type (Python); else a union of two types
    /// that are not null is [`Shape::Unknown`].
    unions: bool,
    /// The defs of the root of now, in pre-order: a def before the defs of
    /// its fields.
    defs: Vec<Def>,
    /// The name of the root of now, for a cut name.
    root: String,
    cut: usize,
    /// The defs in post-order: a def after the defs of its fields (Python
    /// reads a class name when it reads the class).
    post: bool,
    /// Two names that the compiler reads as one are one name: NFKC
    /// (Python), NFC (Rust), or none (Go).
    fold: Fold,
}

/// How a language reads a name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fold {
    Exact,
    Nfc,
    Nfkc,
}

impl Namer {
    pub fn new(unions: bool) -> Self {
        Namer {
            taken: HashSet::new(),
            unions,
            defs: Vec::new(),
            root: String::new(),
            cut: 0,
            post: false,
            fold: Fold::Exact,
        }
    }

    /// The defs of each root in post-order.
    pub fn post_order(mut self) -> Self {
        self.post = true;
        self
    }

    /// Names that are one name in NFKC are one name.
    pub fn nfkc(mut self) -> Self {
        self.fold = Fold::Nfkc;
        self
    }

    /// Names that are one name in NFC are one name.
    pub fn nfc(mut self) -> Self {
        self.fold = Fold::Nfc;
        self
    }

    fn key(&self, name: &str) -> String {
        match self.fold {
            Fold::Exact => name.to_string(),
            Fold::Nfc => folded(name, false),
            Fold::Nfkc => folded(name, true),
        }
    }

    /// A name that no type of the module can get: a function, or a fixed
    /// name of the module.
    pub fn reserve(&mut self, name: &str) {
        self.taken.insert(self.key(name));
    }

    pub fn is_taken(&self, name: &str) -> bool {
        self.taken.contains(&self.key(name))
    }

    /// The defs and the shape of the type of a root, `name` (reserved before).
    /// An object root is a def of that name; another root is a shape, and
    /// the language names it with an alias.
    pub fn root(&mut self, name: &str, ty: &Ty) -> (Vec<Def>, Shape) {
        self.defs.clear();
        self.root = name.to_string();
        self.cut = 0;
        let shape = match object_of(ty) {
            Some(fields) => self.object(name.to_string(), &fields),
            None => self.shape(ty, name),
        };
        (std::mem::take(&mut self.defs), shape)
    }

    /// A free name from `natural`: cut when it is too long, a number after
    /// it when it is taken.
    fn name(&mut self, natural: &str) -> String {
        let base = if natural.len() > MAX_NAME {
            self.cut += 1;
            format!("{}T{}", self.root, self.cut)
        } else {
            natural.to_string()
        };
        let mut name = base.clone();
        let mut n = 2;
        while self.is_taken(&name) {
            name = format!("{base}{n}");
            n += 1;
        }
        self.reserve(&name);
        name
    }

    /// A def named `name` (taken) for the fields.
    fn object(&mut self, name: String, fields: &[Field]) -> Shape {
        let at = self.defs.len();
        if !self.post {
            self.defs.push(Def {
                name: name.clone(),
                doc: None,
                fields: Vec::new(),
            });
        }
        let mut out = Vec::with_capacity(fields.len());
        for field in fields {
            let hint = format!("{name}{}", type_part(&field.key));
            out.push(DefField {
                key: field.key.clone(),
                doc: field.doc.clone(),
                optional: field.optional,
                shape: self.shape(&field.ty, &hint),
            });
        }
        if self.post {
            self.defs.push(Def {
                name: name.clone(),
                doc: None,
                fields: out,
            });
        } else {
            self.defs[at].fields = out;
        }
        Shape::Named(name)
    }

    fn shape(&mut self, ty: &Ty, hint: &str) -> Shape {
        match ty {
            Ty::Unknown => Shape::Unknown,
            Ty::Never => Shape::Never,
            Ty::Kind(kind) => Shape::Kind(kind),
            Ty::Literal(value) => Shape::Literals(vec![value.clone()]),
            Ty::Array(item) => Shape::Array(Box::new(self.shape(item, &format!("{hint}Item")))),
            Ty::Record(value) => Shape::Map(Box::new(self.shape(value, &format!("{hint}Value")))),
            Ty::Object(fields) => {
                let name = self.name(hint);
                self.object(name, fields)
            }
            Ty::Intersection(_) => match object_of(ty) {
                Some(fields) => {
                    let name = self.name(hint);
                    self.object(name, &fields)
                }
                None => Shape::Unknown,
            },
            Ty::Union(types) => self.union(types, hint),
        }
    }

    fn union(&mut self, types: &[Ty], hint: &str) -> Shape {
        let null = types.iter().any(|ty| *ty == Ty::Kind("null"));
        let rest: Vec<&Ty> = types.iter().filter(|ty| **ty != Ty::Kind("null")).collect();
        let literals: Vec<Json> = rest
            .iter()
            .filter_map(|ty| match ty {
                Ty::Literal(value) => Some(value.clone()),
                _ => None,
            })
            .collect();
        let others: Vec<&Ty> = rest
            .iter()
            .copied()
            .filter(|ty| !matches!(ty, Ty::Literal(_)))
            .collect();
        let shape = match (literals.is_empty(), others.as_slice()) {
            (true, []) => return Shape::Kind("null"),
            (false, []) => Shape::Literals(literals),
            (true, [one]) => self.shape(one, hint),
            _ if !self.unions => Shape::Unknown,
            _ => {
                let mut members = Vec::new();
                if !literals.is_empty() {
                    members.push(Shape::Literals(literals));
                }
                for (at, ty) in others.iter().enumerate() {
                    members.push(self.shape(ty, &format!("{hint}{}", at + 1)));
                }
                Shape::Union(members)
            }
        };
        if null {
            Shape::Nullable(Box::new(shape))
        } else {
            shape
        }
    }
}

/// The fields of an object type, or of an intersection of object types (a
/// key of two objects is optional only when it is optional in both).
fn object_of(ty: &Ty) -> Option<Vec<Field>> {
    match ty {
        Ty::Object(fields) => Some(fields.clone()),
        Ty::Intersection(types) => {
            let mut out: Vec<Field> = Vec::new();
            for ty in types {
                let Ty::Object(fields) = ty else {
                    return None;
                };
                for field in fields {
                    match out.iter_mut().find(|known| known.key == field.key) {
                        Some(known) => known.optional &= field.optional,
                        None => out.push(field.clone()),
                    }
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// The part of a type name of a key, or of a name of an id: letters and
/// digits (as a name of Rust, Python and Go has them), each piece with its
/// first letter in upper case. `""` when none is left.
pub fn type_part(text: &str) -> String {
    pascal(text)
        .chars()
        .filter(|c| c.is_alphanumeric() && unicode_ident::is_xid_continue(*c))
        .collect()
}

/// Whether a name is a name of Rust, Python and Go: XID characters, and a
/// first one that is a letter or `_`.
pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}

/// A name as its compiler reads it: NFC (Rust), or NFKC (`nfkc`, Python).
/// Two names of one form are one name.
pub fn folded(name: &str, nfkc: bool) -> String {
    let normalizer = if nfkc {
        icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
    } else {
        icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
    };
    normalizer.normalize(name).into_owned()
}

/// A type name from its parts: `X` before a name that does not start with a
/// letter, `X` alone for no name.
pub fn type_name(parts: &[String]) -> String {
    let name: String = parts.iter().map(|part| type_part(part)).collect();
    match name.chars().next() {
        Some(first) if first.is_ascii_alphabetic() => name,
        _ => format!("X{name}"),
    }
}

/// The base of each literal, when they have one: strings, integers, numbers
/// or booleans. Integers and numbers together are numbers.
pub fn literal_kind(values: &[Json]) -> Option<&'static str> {
    let kind = |value: &Json| match value {
        Json::String(_) => Some("string"),
        Json::Number(number) if number.is_i64() || number.is_u64() => Some("integer"),
        Json::Number(_) => Some("number"),
        Json::Bool(_) => Some("boolean"),
        _ => None,
    };
    let mut out: Option<&'static str> = None;
    for value in values {
        let this = kind(value)?;
        out = match (out, this) {
            (None, this) => Some(this),
            (Some(a), b) if a == b => Some(a),
            (Some("integer" | "number"), "integer" | "number") => Some("number"),
            _ => return None,
        };
    }
    out
}

/// A name of a field from a key, with each name once in the object: `a_b`,
/// then `a_b_2`.
pub fn unique(names: impl IntoIterator<Item = String>, join: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    names
        .into_iter()
        .map(|name| {
            let mut out = name.clone();
            let mut n = 2;
            while !seen.insert(out.clone()) {
                out = format!("{name}{join}{n}");
                n += 1;
            }
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, optional: bool, ty: Ty) -> Field {
        Field {
            key: key.into(),
            optional,
            doc: None,
            ty,
        }
    }

    #[test]
    fn each_object_gets_a_name_from_its_place() {
        let ty = Ty::Object(vec![
            field(
                "applied",
                true,
                Ty::Union(vec![
                    Ty::Object(vec![field("host", true, Ty::Kind("string"))]),
                    Ty::Kind("null"),
                ]),
            ),
            field(
                "items",
                false,
                Ty::Array(Box::new(Ty::Object(vec![field(
                    "a",
                    false,
                    Ty::Kind("integer"),
                )]))),
            ),
        ]);
        let mut namer = Namer::new(false);
        namer.reserve("StatusOutput");
        let (defs, shape) = namer.root("StatusOutput", &ty);
        assert_eq!(shape, Shape::Named("StatusOutput".into()));
        let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "StatusOutput",
                "StatusOutputApplied",
                "StatusOutputItemsItem"
            ]
        );
        assert_eq!(
            defs[0].fields[0].shape,
            Shape::Nullable(Box::new(Shape::Named("StatusOutputApplied".into())))
        );
    }

    #[test]
    fn post_order_puts_a_def_after_the_defs_of_its_fields() {
        let ty = Ty::Object(vec![
            field(
                "b",
                false,
                Ty::Object(vec![field("c", false, Ty::Object(Vec::new()))]),
            ),
            field("d", false, Ty::Object(Vec::new())),
        ]);
        let mut namer = Namer::new(true).post_order();
        namer.reserve("A");
        let names: Vec<String> = namer
            .root("A", &ty)
            .0
            .into_iter()
            .map(|def| def.name)
            .collect();
        assert_eq!(names, ["ABC", "AB", "AD", "A"]);
    }

    #[test]
    fn an_nfkc_namer_reads_two_names_of_one_nfkc_form_as_one() {
        let ty = Ty::Object(vec![field(
            "shop",
            false,
            Ty::Object(vec![field("a", false, Ty::Unknown)]),
        )]);
        let mut namer = Namer::new(true).nfkc();
        namer.reserve("X\u{ff33}hop"); // fullwidth S
        assert!(namer.is_taken("XShop"));
        assert_eq!(namer.root("X", &ty).0[1].name, "XShop2");
        let mut namer = Namer::new(true);
        namer.reserve("X\u{ff33}hop");
        assert!(!namer.is_taken("XShop"));
    }

    #[test]
    fn an_nfc_namer_reads_two_names_of_one_nfc_form_as_one() {
        // `Å` (U+212B, the angstrom sign) is `Å` (U+00C5) in NFC.
        let ty = Ty::Object(vec![
            field(
                "\u{212b}",
                false,
                Ty::Object(vec![field("a", false, Ty::Unknown)]),
            ),
            field(
                "\u{c5}",
                false,
                Ty::Object(vec![field("a", false, Ty::Unknown)]),
            ),
        ]);
        let names = |namer: Namer| -> Vec<String> {
            let mut namer = namer;
            namer
                .root("X", &ty)
                .0
                .into_iter()
                .map(|def| def.name)
                .collect()
        };
        assert_eq!(names(Namer::new(false).nfc())[2], "X\u{c5}2");
        // Exact comparison (Go) keeps two names.
        assert_ne!(names(Namer::new(false))[2], "X\u{c5}2");
    }

    #[test]
    fn a_taken_name_gets_a_number_and_a_long_one_is_cut() {
        let mut namer = Namer::new(false);
        namer.reserve("XOutputInput");
        let ty = Ty::Object(vec![field(
            "input",
            false,
            Ty::Object(vec![field("a", false, Ty::Unknown)]),
        )]);
        let (defs, _) = namer.root("XOutput", &ty);
        assert_eq!(defs[1].name, "XOutputInput2");
        let long = "k".repeat(MAX_NAME);
        let ty = Ty::Object(vec![field(
            &long,
            false,
            Ty::Object(vec![field("a", false, Ty::Unknown)]),
        )]);
        let (defs, _) = namer.root("YOutput", &ty);
        assert_eq!(defs[1].name, "YOutputT1");
    }

    #[test]
    fn a_union_is_a_union_only_where_the_language_has_one() {
        let ty = Ty::Union(vec![
            Ty::Kind("string"),
            Ty::Kind("integer"),
            Ty::Kind("null"),
        ]);
        assert_eq!(
            Namer::new(false).root("A", &ty).1,
            Shape::Nullable(Box::new(Shape::Unknown))
        );
        assert_eq!(
            Namer::new(true).root("A", &ty).1,
            Shape::Nullable(Box::new(Shape::Union(vec![
                Shape::Kind("string"),
                Shape::Kind("integer")
            ])))
        );
        let literals = Ty::Union(vec![
            Ty::Literal(Json::from("a")),
            Ty::Literal(Json::from("b")),
        ]);
        assert_eq!(
            Namer::new(false).root("A", &literals).1,
            Shape::Literals(vec![Json::from("a"), Json::from("b")])
        );
    }

    #[test]
    fn a_type_name_starts_with_an_ascii_letter() {
        assert_eq!(
            type_name(&["webhook-listener".into(), "status".into()]),
            "WebhookListenerStatus"
        );
        assert_eq!(type_name(&["1x".into()]), "X1x");
        assert_eq!(type_name(&["café".into()]), "Café");
        assert_eq!(type_name(&["élan".into()]), "XÉlan");
        assert_eq!(type_name(&["cafe".into()]), "Cafe");
        assert!(is_identifier("café") && is_identifier("_1x") && !is_identifier("1x"));
        assert!(!is_identifier("a-b") && !is_identifier(""));
        assert_eq!(folded("cafe\u{301}", false), "café");
        assert_eq!(folded("\u{fb01}le", true), "file");
        assert_eq!(folded("\u{fb01}le", false), "\u{fb01}le");
        assert_eq!(type_name(&["名前".into()]), "X名前");
        assert_eq!(type_name(&["-".into()]), "X");
        assert_eq!(literal_kind(&[Json::from(1i64), Json::from("a")]), None);
        assert_eq!(
            unique(["a".to_string(), "a".into(), "a_2".into()], "_"),
            ["a", "a_2", "a_2_2"]
        );
    }
}
