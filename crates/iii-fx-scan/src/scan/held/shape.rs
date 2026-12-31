// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The type that the code writes, with its type arguments: what the list of `risks` needs to know
//! which `len` a call runs.
//!
//! ```text
//! Vec<Row>                 Vec of a type of the worker
//! anyhow::Result<String>   Result of a text
//! Arc<HashMap<K, V>>       Map: `Arc`, `Rc`, `Box`, `&` and `Cow` are what they hold
//! ```
//!
//! A type gives no answer in the cases of `receiver`: another item can have its name.

use super::receiver::is_one_of;
use super::*;

/// What a value is, as far as the scan knows it.
#[derive(Clone)]
pub(in crate::scan) enum Shape<'a> {
    /// A struct or an enum of the worker.
    Own(At<'a>),
    /// A type of the lists, with its type arguments.
    Of(&'static str, Vec<Shape<'a>>),
    Unknown,
}

impl<'a> Shape<'a> {
    pub(in crate::scan) fn of(name: &'static str) -> Self {
        Self::Of(name, vec![])
    }

    pub(in crate::scan) fn name(&self) -> &'static str {
        match self {
            Self::Of(name, _) => name,
            _ => "",
        }
    }

    /// The type argument `at`.
    pub(in crate::scan) fn given(&self, at: usize) -> Self {
        match self {
            Self::Of(_, given) => given.get(at).cloned().unwrap_or(Self::Unknown),
            _ => Self::Unknown,
        }
    }

    /// A type of the worker is in it. Where the code wants a `Box<dyn Step>`, the value can have it as
    /// one of many types.
    pub(in crate::scan) fn has_own(&self) -> bool {
        match self {
            Self::Own(_) => true,
            Self::Of(_, given) => given.iter().any(Self::has_own),
            Self::Unknown => false,
        }
    }

    pub(in crate::scan) fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Own((file, item)), Self::Own((of, other))) => file == of && item.same(*other),
            (Self::Of(name, given), Self::Of(of, others)) => {
                let mut pairs = given.iter().zip(others);
                name == of
                    && given.len() == others.len()
                    && pairs.all(|(one, other)| one.is_same(other))
            }
            _ => false,
        }
    }
}

const INTEGERS: &str = "i8 i16 i32 i64 i128 isize u8 u16 u32 u64 u128 usize";
/// The pointers with a `*` to what they hold.
const POINTERS: [&str; 4] = ["Arc", "Box", "Cow", "Rc"];

/// The name in the lists of the type with this path. `None`: the scan does not know it.
fn listed(path: &[String]) -> Option<&'static str> {
    let (of, name) = (path.first()?.as_str(), path.last()?.as_str());
    let has = |module: &str| path.iter().any(|part| part == module);
    Some(match (of, name) {
        ("std" | "core" | "alloc", _) => match name {
            "Error" if has("io") => "Error",
            "Error" => return None,
            "Formatter" if has("fmt") => "Formatter",
            "BTreeMap" | "HashMap" => "Map",
            "BTreeSet" | "HashSet" => "Set",
            "Cell" | "RefCell" => "Cell",
            "Duration" => "Duration",
            "Instant" | "SystemTime" => "Instant",
            "IntoInnerError" => "IntoInnerError",
            "Mutex" | "RwLock" => "Lock",
            "Option" => "Option",
            "OsStr" | "OsString" => "OsStr",
            "Path" | "PathBuf" => "Path",
            "Result" => "Result",
            "String" => "str",
            "Iter" | "IterMut" if has("slice") => "iterator",
            "OpenOptions" => "OpenOptions",
            "Ordering" if has("cmp") => "Ordering",
            "Vec" | "VecDeque" => "Vec",
            _ if name.starts_with("Atomic") => "Atomic",
            _ => return None,
        },
        ("tokio", "Instant") => "Instant",
        ("tokio", "OpenOptions") => "OpenOptions",
        ("tokio", "Mutex" | "RwLock") => "tokio Lock",
        ("parking_lot", "Mutex" | "RwLock") => "parking_lot Lock",
        ("anyhow", "Result") | ("redis", "RedisResult") => "Result",
        ("anyhow", "Error") | ("serde_json", "Error") => "Error",
        ("redis", "RedisError") => "RedisError",
        ("serde_json", "Value") => "Value",
        ("serde_json", "Map") => "JsonMap",
        ("serde_json", "Number") => "Number",
        ("serde_json", "Values") => "iterator",
        ("chrono", "DateTime") => "DateTime",
        ("tokio_postgres" | "postgres_types", "Type") => "pg Type",
        ("tokio_postgres", "Row") => "pg Row",
        ("url", "Url") => "Url",
        _ => return None,
    })
}

impl<'a> Scanner<'a> {
    /// The type `written` in `file`.
    pub(in crate::scan) fn shape(&self, file: usize, written: N<'a>) -> Shape<'a> {
        let search = self.search();
        let found = search.shape((file, written), &[], super::receiver::MOST_STEPS);
        found.unwrap_or(Shape::Unknown)
    }

    /// The type that the code writes for `value` (see `Search::type_of`).
    pub(in crate::scan) fn written_shape(&self, file: usize, value: N<'a>) -> Shape<'a> {
        let search = self.search();
        let of = search.type_of(file, value, super::receiver::MOST_STEPS);
        of.map_or(Shape::Unknown, |(file, written)| self.shape(file, written))
    }

    /// The type of the field `name` of a struct of the worker, also `0` of `Name(String)`.
    pub(in crate::scan) fn field_shape(&self, (file, item): At<'a>, name: &str) -> Shape<'a> {
        let body = item.field("body");
        let place = name.parse::<usize>().ok();
        let of = match (body, place) {
            (Some(body), Some(place))
                if body.is(&["ordered_field_declaration_list"]) && !has_cfg(body) =>
            {
                body.fields("type").get(place).copied()
            }
            (Some(_), None) if item.is(&["struct_item"]) => {
                let named = fields_of(item).into_iter();
                let mut named = named.filter(|field| text(field.field("name")) == name);
                let one = named.next().filter(|_| named.next().is_none());
                one.and_then(|field| field.field("type"))
            }
            _ => None,
        };
        let is_plain = item.field("type_parameters").is_none();
        of.filter(|_| is_plain)
            .map_or(Shape::Unknown, |of| self.shape(file, of))
    }

    /// The struct or the enum of the worker that a path names.
    pub(in crate::scan) fn own_item(&self, file: usize, written: N<'a>) -> Option<At<'a>> {
        let search = self.search();
        let found = search.item_with_deref(file, written)?;
        (found.1.is(&["enum_item", "struct_item"])).then_some(found)
    }

    /// The name of the trait that the code writes, also of `Shown` with `use std::fmt::Display as Shown`.
    pub(in crate::scan) fn trait_name(&self, written: N<'a>) -> Option<String> {
        self.search().path(written)?.pop()
    }

    /// The name of a library crate that the scan reads, and of no module.
    pub(in crate::scan) fn is_own_crate(&self, name: &str) -> bool {
        self.modules.contains(name) && !self.types().items.modules.contains(name)
    }

    /// A type of the worker has this name.
    pub(in crate::scan) fn has_type(&self, name: &str) -> bool {
        self.types().items.by_name.contains_key(name)
    }

    /// `Kept` of `type Kept = Store;` in the worker.
    pub(in crate::scan) fn is_alias(&self, name: &str) -> bool {
        let all = self.types().items.by_name.get(name).into_iter().flatten();
        all.into_iter().any(|(_, item)| item.is(&["type_item"]))
    }

    /// The one method `name` of the type of the worker.
    pub(in crate::scan) fn method_of(&self, item: N<'a>, name: &str) -> Option<At<'a>> {
        let all = self.search().methods(&text(item.field("name")), name);
        let [one] = &all[..] else {
            return None;
        };
        Some(*one)
    }

    /// The worker gives a type of a library a method with this name: `impl Rows for Vec<Row>`.
    pub(in crate::scan) fn extends_a_library(&self, method: &str) -> bool {
        let types = &self.types().items.by_name;
        let of_type = |name: String, _| types.contains_key(&name);
        !self
            .methods_named(method)
            .iter()
            .all(|(_, found)| is_method_of(*found, of_type))
    }

    /// The worker gives each type a method with this name: `impl<T> Rows for T`.
    pub(in crate::scan) fn extends_each_type(&self, method: &str) -> bool {
        let of_type = |name: String, item: N| {
            let all = item.field("type_parameters");
            !all.is_some_and(|all| all.walk().any(|n| n.text() == name))
        };
        !self
            .methods_named(method)
            .iter()
            .all(|(_, found)| is_method_of(*found, of_type))
    }

    /// Each method of the worker with this name.
    pub(in crate::scan) fn methods_named(&self, method: &str) -> Vec<At<'a>> {
        let key = Key::Method(method.to_string());
        let all = self.definitions.get(&key).into_iter().flatten();
        all.copied().collect()
    }

    /// What gives the name its value where it is. None when a macro, an attribute or another build
    /// can give it another one.
    pub(in crate::scan) fn surely_bound(&self, name: N<'a>) -> Option<Binding<'a>> {
        let search = self.search();
        let function = enclosing_item(name)?;
        let found = search.binding(name)?;
        let own = let_of(found.at());
        let is_sure = !function.has_error()
            && inert(function)
            && !own.is_some_and(|own| !attributes(own).is_empty())
            && !search.changed_by_macro(function, &name.text());
        is_sure.then_some(found)
    }
}

impl<'a> Search<'_, 'a> {
    /// `named`: the shapes of the type parameters of an alias.
    fn shape(
        &self,
        (file, written): At<'a>,
        named: &[(String, Shape<'a>)],
        steps: usize,
    ) -> Option<Shape<'a>> {
        let steps = steps.checked_sub(1)?;
        let each = |all: Vec<N<'a>>| {
            let all = all.into_iter().filter(|n| n.kind() != "lifetime");
            let of = |n| {
                self.shape((file, n), named, steps)
                    .unwrap_or(Shape::Unknown)
            };
            all.map(of).collect::<Vec<_>>()
        };
        match written.kind() {
            "reference_type" => return self.shape((file, written.field("type")?), named, steps),
            "unit_type" => return Some(Shape::of("()")),
            "tuple_type" => return Some(Shape::Of("tuple", each(written.named()))),
            "array_type" => return Some(Shape::Of("Vec", each(written.fields("element")))),
            "primitive_type" => {
                let name = written.text();
                return Some(Shape::of(match name.as_str() {
                    "bool" => "bool",
                    "char" => "char",
                    "f32" | "f64" => "float",
                    "str" => "str",
                    _ if is_one_of(INTEGERS, &name) => "int",
                    _ => return None,
                }));
            }
            "type_identifier" | "scoped_type_identifier" | "generic_type" => {}
            _ => return None,
        }
        let name = written.text();
        if let Some((_, shape)) = named.iter().find(|(known, _)| *known == name) {
            return Some(shape.clone());
        }
        if name == "Self" {
            let of = impl_type(written).filter(|of| {
                let item = of.parent();
                item.is_some_and(|item| item.kind() == "impl_item")
            })?;
            return self.shape((file, of), named, steps);
        }
        if bounds_of(&name, written).is_some() {
            return None;
        }
        let given = written.field("type_arguments").map(N::named);
        let given = each(given.unwrap_or_default());
        let path = self.path(written)?;
        let is_foreign = !self.scanner.modules.contains(&path[0]);
        let prelude = ["Box", "Option", "Result", "String", "Vec"];
        let path = match &path[..] {
            [name] if prelude.contains(&name.as_str()) => {
                match self.is_of_prelude(file, written, name) {
                    true => vec!["std".to_string(), name.clone()],
                    false => path,
                }
            }
            _ => path,
        };
        if is_foreign && path.len() > 1 {
            let last = path.last()?.as_str();
            if ["alloc", "core", "std"].contains(&path[0].as_str()) && POINTERS.contains(&last) {
                return given.last().cloned();
            }
            if let Some(name) = listed(&path) {
                return Some(Shape::Of(name, given));
            }
        }
        let (to, item) = self.item_with_deref(file, written)?;
        match item.kind() {
            "type_item" => {
                let names = type_parameters(item).into_iter();
                let named: Vec<_> = names.zip(given).collect();
                self.shape((to, item.field("type")?), &named, steps)
            }
            "struct_item" | "enum_item" => Some(Shape::Own((to, item))),
            _ => None,
        }
    }
}

/// The method is in an `impl` of a type that `of_type` says. Not one in the body of a `trait`.
fn is_method_of<'a>(method: N<'a>, of_type: impl Fn(String, N<'a>) -> bool) -> bool {
    let item = method.parent().and_then(N::parent);
    let item = item.filter(|item| item.kind() == "impl_item");
    item.is_some_and(|item| type_name(item.field("type")).is_some_and(|name| of_type(name, item)))
}

/// A part of the item is not in each build: `struct Pair(#[cfg(windows)] Vec<u8>, Rows)`.
pub(in crate::scan) fn has_cfg(item: N) -> bool {
    let is_cfg = |n: N| n.is(&["attribute_item"]) && n.text().contains("cfg");
    item.walk().any(is_cfg)
}
