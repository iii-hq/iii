// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The code of the worker that runs with no call that somebody can see.
//!
//! ```text
//! Rust         each method of an `impl` of a trait of `std` or `serde`: the `From` of a `?`,
//!              `Display`, an operator. A macro of the worker with one. Not `Drop`: a function that can
//!              make the value has its lines (see `Scanner::drops`)
//! JavaScript   a getter, a setter, `toString`, `valueOf`, `toJSON`, `then`, `[Symbol.iterator]`, a `Proxy`
//! Python       `__eq__` and the others, but `__init__`; `@property`
//! Go           the methods that `fmt` and `encoding/json` call
//! ```

use super::*;
use crate::source::in_test_code;

/// The traits that code of the lists can run: an operator, `?`, `format!`, `.clone()`, `serde_json`.
/// The `impl` of another trait of a library runs in a call of the library, which is a risk itself.
/// Not the ones of the logs.
const TRAITS: &str = "
    Add AddAssign AsMut AsRef AsyncFn AsyncFnMut AsyncFnOnce Binary BitAnd BitAndAssign BitOr
    BitOrAssign BitXor BitXorAssign Borrow BorrowMut BuildHasher Clone Debug Default Deref DerefMut
    Deserialize DeserializeOwned DeserializeSeed Deserializer Display Div DivAssign
    DoubleEndedIterator Eq Error ExactSizeIterator Extend Fn FnMut FnOnce From FromIterator FromStr
    Hash Hasher Index IndexMut Into IntoFuture IntoIterator Iterator LowerExp LowerHex Mul MulAssign
    Neg Not Octal Ord PartialEq PartialOrd Pointer Product RangeBounds Rem RemAssign Serialize
    Serializer Shl ShlAssign Shr ShrAssign Sub SubAssign Sum ToOwned ToString TryFrom TryInto
    UpperExp UpperHex Visitor";
const JS_METHODS: [&str; 4] = ["then", "toJSON", "toString", "valueOf"];
const JS_MAKERS: [&str; 4] = [
    "__defineGetter__",
    "__defineSetter__",
    "defineProperties",
    "defineProperty",
];
const GO_METHODS: [&str; 12] = [
    "As",
    "Error",
    "Format",
    "GoString",
    "Is",
    "MarshalJSON",
    "MarshalText",
    "Scan",
    "String",
    "UnmarshalJSON",
    "UnmarshalText",
    "Unwrap",
];

/// A place with such code: its name for the author, and the code. `None`: the scan cannot read it.
pub(super) type Place<'a> = (N<'a>, String, Option<N<'a>>);

type NameOf<'s, 'a> = dyn Fn(N<'a>) -> Option<String> + 's;

/// `name_of`: the name of a trait, by its `use`.
pub(super) fn places<'a>(lang: Lang, root: N<'a>, name_of: &NameOf<'_, 'a>) -> Vec<Place<'a>> {
    let mut out = Vec::new();
    for node in root.walk() {
        match lang {
            Lang::Rust => rust(node, name_of, &mut out),
            Lang::JavaScript => javascript(node, &mut out),
            Lang::Python => python(node, &mut out),
            Lang::Go if node.is(&["method_declaration"]) => {
                let name = text(node.field("name"));
                if GO_METHODS.contains(&name.as_str()) {
                    out.push((node, format!("`{name}`"), Some(node)));
                }
            }
            Lang::Go => {}
        }
    }
    out
}

fn rust<'a>(node: N<'a>, name_of: &NameOf<'_, 'a>, out: &mut Vec<Place<'a>>) {
    let is_listed = |name: &str| TRAITS.split_whitespace().any(|one| one == name);
    match node.kind() {
        "impl_item" => {
            let Some(of) = node.field("trait").filter(|_| !in_test_code(node)) else {
                return;
            };
            let bare = match of.is(&["generic_type"]) {
                true => of.field("type").unwrap_or(of),
                false => of,
            };
            // Not the real name: in doubt, it is one of these.
            let name = name_of(of).unwrap_or_else(|| last_part(&bare.text(), "::").to_string());
            if !is_listed(&name) {
                return;
            }
            let what = format!("`{name}` of `{}`", text(node.field("type")));
            for part in node.field("body").map(N::named).unwrap_or_default() {
                match part.kind() {
                    "function_item" => out.push((part, what.clone(), Some(part))),
                    "macro_invocation" => out.push((part, what.clone(), None)),
                    _ => {}
                }
            }
        }
        // `macro_rules! shown { ($name:ident) => { impl Display for $name { .. } } }`
        "macro_definition" if !in_test_code(node) => {
            let words: Vec<String> = node.walk().map(N::text).collect();
            let is_impl = words.iter().any(|word| word == "impl");
            let of = words.iter().find(|word| is_listed(word) || *word == "Drop");
            if let Some(of) = of.filter(|_| is_impl) {
                let name = text(node.field("name"));
                out.push((node, format!("`{of}` in `{name}!`"), None));
            }
        }
        _ => {}
    }
}

fn javascript<'a>(node: N<'a>, out: &mut Vec<Place<'a>>) {
    match node.kind() {
        "method_definition" | "pair" | "public_field_definition" | "field_definition" => {
            let name = node.field("name").or(node.field("key"));
            let name = name.or(node.field("property"));
            let is_access = node.children().iter().any(|n| n.is(&["get", "set"]));
            // `[inspect.custom]() {}`: the name of a method can be a symbol that the log reads.
            let is_symbol = name.is_some_and(|name| {
                let text = name.text();
                let has = |part| text.contains(part);
                name.is(&["computed_property_name"])
                    && (has("Symbol") || has("custom") || node.is(&["method_definition"]))
            });
            let name = text(name);
            let is_named = JS_METHODS.contains(&name.trim_matches(['"', '\'']));
            // A key with a value and no function: `{ then: 'x' }`.
            let code = match node.is(&["method_definition"]) {
                true => Some(node),
                false => node.field("value"),
            };
            let is_code = code.is_some_and(|code| {
                !code.is(&[
                    "false",
                    "null",
                    "number",
                    "string",
                    "template_string",
                    "true",
                ])
            });
            if (is_access || is_symbol || is_named) && is_code {
                out.push((node, format!("`{name}`"), code));
            }
        }
        "new_expression" if text(node.field("constructor")) == "Proxy" => {
            out.push((node, "`Proxy`".into(), None));
        }
        "call_expression" => {
            let of = node.field("function").and_then(|of| of.field("property"));
            let name = text(of);
            if JS_MAKERS.contains(&name.as_str()) {
                out.push((node, format!("`{name}`"), None));
            }
        }
        // `note.toString = ..`
        "assignment_expression" => {
            let name = text(node.field("left").and_then(|of| of.field("property")));
            if JS_METHODS.contains(&name.as_str()) {
                out.push((node, format!("`{name}`"), None));
            }
        }
        _ => {}
    }
}

fn python<'a>(node: N<'a>, out: &mut Vec<Place<'a>>) {
    if !node.is(&["function_definition"]) {
        return;
    }
    let name = text(node.field("name"));
    let is_special = name.starts_with("__") && name.ends_with("__") && name != "__init__";
    let around = node.parent().filter(|up| up.is(&["decorated_definition"]));
    let given = around.map(N::named).unwrap_or_default();
    let mut given = given.into_iter().filter(|n| n.is(&["decorator"]));
    let is_property = given.any(|of| {
        let of = of.text();
        let ends = [".setter", ".getter", ".deleter"];
        of.contains("property") || ends.iter().any(|end| of.trim_end().ends_with(end))
    });
    if is_special || is_property {
        out.push((node, format!("`{name}`"), Some(node)));
    }
}
