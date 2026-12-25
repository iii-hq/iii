// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The predicate of a registration: the code that says for each call of the function if its payloads
//! go on the span. The SDK calls it, and no code of the worker does.
//!
//! ```text
//! JavaScript  iii.registerFunction('a::b', f, { tracePayloads: rule })    fn(f, { tracePayloads: rule })
//! Python      iii.register_function("a::b", f, trace_payloads=rule)       @fn(trace_payloads=rule)
//! Go          c.RegisterFunction("a::b", f, iii.RegisterFunctionOptions{TracePayloadsWhen: rule})
//! Rust        RegisterFunction::new(f).trace_payloads_when(rule)
//!             #[iii_sdk::function(trace_payloads_when = rule)]
//! ```

use std::sync::LazyLock;

use regex::Regex;

use super::{Bound, Lang, Scopes, go, javascript, names, python, rust};
use crate::source::in_test_code;
use crate::tree::{N, called, object_of, text, unquote, within};

/// The name of the option.
pub(crate) fn option(lang: Lang) -> &'static str {
    match lang {
        Lang::JavaScript => "tracePayloads",
        Lang::Python => "trace_payloads",
        Lang::Go => "TracePayloadsWhen",
        Lang::Rust => "trace_payloads_when",
    }
}

/// The option at a registration: its name, and its value (for a Rust attribute, the tokens of it).
pub(crate) type Written<'a> = (N<'a>, Vec<N<'a>>);

/// The options that the registration `call` has itself, and not by another name.
pub(crate) fn at_call<'a>(lang: Lang, call: N<'a>, handler: N<'a>) -> Vec<Written<'a>> {
    let one = |(name, value)| (name, vec![value]);
    match lang {
        Lang::Rust if call.kind() == "attribute_item" => in_attribute(call).into_iter().collect(),
        Lang::Rust => in_builder(handler).into_iter().map(one).collect(),
        Lang::Python => {
            let expression = match call.kind() {
                "decorator" => call.named().first().copied(),
                _ => Some(call),
            };
            let arguments = expression.and_then(|call| call.field("arguments"));
            let arguments = arguments.map(N::named).unwrap_or_default().into_iter();
            arguments
                .filter_map(|one| of_field(lang, one))
                .map(one)
                .collect()
        }
        Lang::JavaScript | Lang::Go => {
            let arguments = lang.call_args(call);
            let is_in = |one: &N| one.start() <= handler.start() && handler.end() <= one.end();
            // The handler of `fn(save)` is the function `save`: it is the first argument.
            let at = arguments.iter().position(is_in).unwrap_or(0);
            let options = arguments.get(at + 1).copied().and_then(object_of);
            let fields = match options {
                Some(object) if object.kind() == "composite_literal" => object.field("body"),
                object => object,
            };
            let fields = fields.map(N::named).unwrap_or_default().into_iter();
            fields
                .filter_map(|one| of_field(lang, one))
                .map(one)
                .collect()
        }
    }
}

/// The name of the option and its value in `field`: a pair, a method or a keyword argument.
fn of_field<'a>(lang: Lang, field: N<'a>) -> Option<(N<'a>, N<'a>)> {
    let (name, value) = match field.kind() {
        "pair" | "keyed_element" => {
            let [key, value] = field.named_without(&["comment"])[..] else {
                return None;
            };
            // Go `TracePayloadsWhen: rule` has an element around each of the two.
            let inner = |one: N<'a>| {
                let inner = one.named().first().copied();
                inner
                    .filter(|_| one.kind() == "literal_element")
                    .unwrap_or(one)
            };
            (inner(key), inner(value))
        }
        "keyword_argument" => (field.field("name")?, field.field("value")?),
        // A getter gives the predicate: its own code is not the one that a call runs.
        "method_definition" if field.children().iter().any(|part| part.kind() == "get") => {
            return None;
        }
        "method_definition" => (field.field("name")?, field),
        "shorthand_property_identifier" => (field, field),
        _ => return None,
    };
    is_option(lang, name).then_some((name, value))
}

fn is_option(lang: Lang, name: N) -> bool {
    let text = unquote(Some(name)).unwrap_or_else(|| name.text());
    text.trim_matches('`') == option(lang)
}

/// `rule` of `RegisterFunction::new(f).private().trace_payloads_when(rule)`.
fn in_builder<'a>(handler: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    let mut out = Vec::new();
    for (name, call) in methods(handler) {
        let arguments = Lang::Rust.call_args(call);
        if let (true, [value]) = (is_option(Lang::Rust, name), &arguments[..]) {
            out.push((name, *value));
        }
    }
    out
}

/// The name and the call of each method of a Rust builder, the last one first.
fn methods<'a>(handler: N<'a>) -> Vec<(N<'a>, N<'a>)> {
    let mut out = Vec::new();
    let mut at = Some(handler);
    while let Some(call) = at.filter(|at| at.kind() == "call_expression") {
        let method = called(call).filter(|f| f.kind() == "field_expression");
        out.extend(
            method
                .and_then(|f| f.field("field"))
                .map(|name| (name, call)),
        );
        at = method.and_then(|f| f.field("value"));
    }
    out
}

/// The Rust handler without its predicate: `new(f)` and the arguments of the other methods.
/// `None`: it has no predicate.
pub(crate) fn without<'a>(handler: N<'a>) -> Option<Vec<N<'a>>> {
    let methods = methods(handler);
    let is_it = |(name, _): &(N<'a>, N<'a>)| is_option(Lang::Rust, *name);
    methods.iter().any(is_it).then(|| {
        let others = methods.iter().filter(|one| !is_it(one));
        let mut out: Vec<N> = others
            .flat_map(|(_, call)| Lang::Rust.call_args(*call))
            .collect();
        let first = methods
            .last()
            .and_then(|(_, call)| called(*call)?.field("value"));
        out.extend(first);
        out
    })
}

/// The option in a Rust attribute, with the tokens of its value: `|input| input["db"] == "public"`.
fn in_attribute<'a>(item: N<'a>) -> Option<Written<'a>> {
    let attribute = item.named().into_iter().find(|n| n.kind() == "attribute")?;
    let tokens = attribute.field("arguments")?.children();
    let is_it = |pair: &[N]| is_option(Lang::Rust, pair[0]) && pair[1].text() == "=";
    let at = tokens.windows(2).position(is_it)?;
    // A comma of the value, as in `kit::<A, B>::rule`, has no option after it: a name with `=`,
    // or a name alone (`private`).
    let is_end = |after: &[N]| match after {
        [close] => close.text() == ")",
        [comma, next, then, ..] => {
            comma.text() == ","
                && (next.text() == ")"
                    || next.kind() == "identifier" && ["=", ",", ")"].contains(&&*then.text()))
        }
        [comma, close] => comma.text() == "," && close.text() == ")",
        [] => true,
    };
    let value = &tokens[at + 2..];
    let end = (0..value.len()).find(|&index| is_end(&value[index..]));
    Some((tokens[at], value[..end.unwrap_or(value.len())].to_vec()))
}

/// Each place of the file with the name of the option, and its value when it has one there. Not
/// the declaration of a type.
pub(crate) fn mentions<'a>(lang: Lang, root: N<'a>) -> Vec<(N<'a>, Option<N<'a>>)> {
    let kinds: &[&str] = match lang {
        Lang::JavaScript => &[
            "property_identifier",
            "shorthand_property_identifier",
            "shorthand_property_identifier_pattern",
            "string",
            "template_string",
        ],
        Lang::Python => &["identifier", "string"],
        Lang::Go => &[
            "field_identifier",
            "identifier",
            "interpreted_string_literal",
            "raw_string_literal",
        ],
        Lang::Rust => &["field_identifier", "identifier"],
    };
    const TYPES: &[&str] = &[
        "field_declaration",
        "function_item",
        "function_signature_item",
        "method_signature",
        "property_signature",
    ];
    let mut out = Vec::new();
    for node in root.walk() {
        if !node.is(kinds) || !is_option(lang, node) {
            continue;
        }
        let Some(parent) = node.parent().filter(|parent| !parent.is(TYPES)) else {
            continue;
        };
        // A variable or a parameter of Python with the name says nothing: the option has the name of
        // an argument or of a member.
        let is_name = node.kind() == "identifier"
            && lang == Lang::Python
            && !(parent.kind() == "keyword_argument" && is(parent, "name", node))
            && !(parent.kind() == "attribute" && is(parent, "attribute", node))
            && !(parent.kind() == "assignment" && python::in_class_body(parent));
        if is_name {
            continue;
        }
        let field = match parent.kind() {
            "literal_element" => parent.parent().unwrap_or(parent),
            _ => parent,
        };
        let value = of_field(lang, field).filter(|(name, _)| name.same(node));
        out.push((node, value.map(|(_, value)| value)));
    }
    out
}

fn is(parent: N, field: &str, node: N) -> bool {
    parent.field(field).is_some_and(|one| one.same(node))
}

/// The value surely is no function: `false`, `!isTest`, `mode === 'dev'`, or a name with such a value.
pub(crate) fn is_no_function<'a>(lang: Lang, scopes: &Scopes<'a>, value: N<'a>) -> bool {
    if is_boolean(value) {
        return true;
    }
    let bound = lang.bound(scopes, value);
    matches!(bound, Some(Bound::Value(value, _)) if is_boolean(value))
}

fn is_boolean(value: N) -> bool {
    let both = || {
        let sides = [value.field("left"), value.field("right")];
        sides.into_iter().all(|side| side.is_some_and(is_boolean))
    };
    match value.kind() {
        "true"
        | "false"
        | "null"
        | "undefined"
        | "none"
        | "nil"
        | "not_operator"
        | "comparison_operator" => true,
        "identifier" => ["undefined", "nil"].contains(&&*value.text()),
        "unary_expression" => text(value.field("operator")) == "!",
        "binary_expression" => match &*text(value.field("operator")) {
            "&&" | "||" => both(),
            operator => ["===", "!==", "==", "!=", "<", ">", "<=", ">="].contains(&operator),
        },
        "boolean_operator" => both(),
        _ => false,
    }
}

/// The function that `value` is, or that it surely names: one of the same file.
pub(crate) fn function<'a>(lang: Lang, scopes: &Scopes<'a>, value: N<'a>) -> Option<N<'a>> {
    if value.is(lang.function_types()) {
        return Some(value);
    }
    if !value.is(&["identifier", "shorthand_property_identifier"]) {
        return None;
    }
    let name = value.text();
    let is_it = |item: &N<'a>, kind: &str| item.kind() == kind && text(item.field("name")) == name;
    match lang {
        Lang::JavaScript | Lang::Python => match lang.bound(scopes, value)? {
            Bound::Value(value, _) if value.is(lang.function_types()) => Some(value),
            _ if lang == Lang::Python => python::function_at_top(scopes, value),
            _ => None,
        },
        Lang::Go => {
            let mut top = scopes.root.named().into_iter();
            let function = top.find(|item| is_it(item, "function_declaration"));
            function.filter(|_| !go::shadowed(value, &name))
        }
        Lang::Rust => {
            let module = |mut node: N<'a>| {
                while let Some(up) = node.parent().filter(|_| node.kind() != "mod_item") {
                    node = up;
                }
                node
            };
            // The only function of the module with the name: no method, and none in a function.
            let here = module(value);
            let is_here = |item: &N<'a>| is_it(item, "function_item") && module(*item).same(here);
            let mut all = here.walk().filter(is_here);
            let function = all.next().filter(|_| all.next().is_none())?;
            let is_item = function.parent().is_some_and(|up| {
                up.kind() == "source_file" || up.parent().is_some_and(|up| up.kind() == "mod_item")
            });
            let is_hidden = rust::shadowed(value).is_some() || used_in_block(value, &name);
            (is_item && !is_hidden).then_some(function)
        }
    }
}

/// The function takes no value of a function around it, as `check` in `(input) => check(input)`. A
/// comparison with one, `input.db === only.db`, runs no code. Not for Rust: see `Scanner::captured`.
pub(crate) fn stands_alone<'a>(lang: Lang, scopes: &Scopes<'a>, function: N<'a>) -> bool {
    let own = function.field("name");
    // `err` of the Go `err := read(input)` is a new name.
    let is_new = |name: &N| {
        let list = name.parent();
        let declares = |one: N| {
            let left = one
                .field("left")
                .filter(|_| one.kind() == "short_var_declaration");
            left.is_some_and(|left| list.is_some_and(|list| list.same(left)))
        };
        lang == Lang::Go && list.and_then(N::parent).is_some_and(declares)
    };
    let is_taken = |name: &N<'a>| {
        let written = name.text();
        let scope = match lang {
            Lang::JavaScript => Some(javascript::declaring(scopes, *name, &written)),
            Lang::Python => Some(python::declaring(scopes, *name, &written)),
            Lang::Go => go::declaring(*name, &written),
            Lang::Rust => None,
        };
        scope.is_some_and(|scope| !scope.same(scopes.root) && !within(scope, function))
    };
    let names = function.walk().filter(|node| {
        node.is(&["identifier", "shorthand_property_identifier"])
            && own.is_none_or(|own| !own.same(*node))
            && !is_new(node)
    });
    names.filter(is_taken).all(is_compared)
}

/// `only` of `input.db === only.db`.
fn is_compared(name: N) -> bool {
    let mut node = name;
    while let Some(up) = node.parent() {
        let object = ["object", "value", "operand"]
            .into_iter()
            .find_map(|f| up.field(f));
        let is_member = up.is(&[
            "attribute",
            "index_expression",
            "member_expression",
            "selector_expression",
            "subscript",
            "subscript_expression",
        ]);
        if !is_member || object.is_none_or(|object| !object.same(node)) {
            return is_boolean(up);
        }
        node = up;
    }
    false
}

/// A `use` of a Rust block around `node` can give the name `name` to another function.
fn used_in_block(node: N, name: &str) -> bool {
    let mut around = node.parent();
    while let Some(scope) = around {
        let gives = |one: &N| {
            let names = |n: N| n.kind() == "use_wildcard" || n.text() == name;
            one.kind() == "use_declaration" && one.walk().any(names)
        };
        if scope.kind() == "block" && scope.named().iter().any(gives) {
            return true;
        }
        around = scope.parent();
    }
    false
}

/// Functions of `std` and `serde_json` that only read a value.
const READS: &[&str] = &[
    "all",
    "any",
    "as_array",
    "as_bool",
    "as_deref",
    "as_f64",
    "as_i64",
    "as_object",
    "as_ref",
    "as_str",
    "as_u64",
    "contains",
    "contains_key",
    "ends_with",
    "eq",
    "first",
    "get",
    "is_array",
    "is_empty",
    "is_none",
    "is_none_or",
    "is_null",
    "is_object",
    "is_some",
    "is_some_and",
    "is_string",
    "iter",
    "last",
    "len",
    "map",
    "map_or",
    "ne",
    "pointer",
    "starts_with",
    "unwrap_or",
    "unwrap_or_default",
];

/// The lifetime of `&'a str`.
static LIFETIME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"'\w+\s+").expect("a valid regex"));

/// The types with no code of the worker. Another one can have its own `get`, field with a function, or
/// `==`.
const PLAIN: &[&str] = &[
    "&str",
    "Option<&str>",
    "Option<String>",
    "String",
    "bool",
    "f64",
    "i64",
    "u64",
    "usize",
];

/// The file gives the name `String` or `Option` to another type: it declares or imports it, or a type
/// parameter has it.
fn has_own_text(root: N) -> bool {
    let is_new = |node: N| {
        let up = node.parent();
        let is_name = up.is_some_and(|up| {
            let of_item = ["enum_item", "struct_item", "type_item", "union_item"];
            up.is(&["type_parameter", "type_parameters"])
                || up.is(&of_item) && up.field("name").is_some_and(|name| name.same(node))
        });
        let mut around = std::iter::successors(up, |of| of.parent());
        is_name || around.any(|of| of.kind() == "use_declaration")
    };
    let is_text = |node: &N| {
        node.is(&["identifier", "type_identifier"])
            && ["Option", "String"].contains(&node.text().as_str())
    };
    root.walk().filter(is_text).any(is_new)
}

/// A `use kit::*` next to `function` can bring a type with the name `String` or `Option`.
fn can_import_text(function: N) -> bool {
    // The crates with no such type, and the modules of the worker.
    const KNOWN: [&str; 7] = ["alloc", "core", "crate", "iii_sdk", "self", "std", "super"];
    let around = function.parent().map(N::named).unwrap_or_default();
    let uses = around.iter().filter(|of| of.kind() == "use_declaration");
    let uses = uses.filter(|of| !in_test_code(**of));
    let mut globs = uses.flat_map(|of| names::used(*of).1);
    globs.any(|path| {
        // `use Kind::*` has the variants of an enum.
        path.first()
            .is_some_and(|of| !KNOWN.contains(&of.as_str()) && !of.starts_with(char::is_uppercase))
    })
}

/// The functions of the file that the predicate `tokens` of an attribute calls: the name of one, or a
/// closure. `None` for a closure that can call another function than these and the ones that only
/// read: the scan does not read its tokens as code. So each of these functions gives a plain value.
pub(crate) fn functions_of_tokens<'a>(scopes: &Scopes<'a>, tokens: &[N<'a>]) -> Option<Vec<N<'a>>> {
    if let [name] = tokens {
        return function(Lang::Rust, scopes, *name).map(|function| vec![function]);
    }
    let is_leaf = |node: &N<'a>| node.children().is_empty();
    let leaves: Vec<N> = tokens
        .iter()
        .flat_map(|one| one.walk().filter(is_leaf))
        .collect();
    let written: Vec<String> = leaves.iter().map(|leaf| leaf.text()).collect();
    let is = |at: Option<usize>, all: &[&str]| {
        at.and_then(|at| written.get(at))
            .is_some_and(|one| all.contains(&one.as_str()))
    };
    // `|input|`, `|input: &Value|` or `move |input|`: one name, and the SDK gives it a `&Value`.
    let start = usize::from(is(Some(0), &["move"]));
    let end = (start + 2..written.len()).find(|&at| is(Some(at), &["|"]))?;
    let has_type = is(Some(start + 2), &[":"]);
    if !is(Some(start), &["|"]) || end != start + 2 && !has_type {
        return None;
    }
    let mut out = Vec::new();
    for (at, leaf) in leaves.iter().enumerate().skip(end + 1) {
        let before = |all| is(at.checked_sub(1), all);
        // For the grammar, a function `fn default(..)` or `fn str(..)` has no name here.
        let is_word = leaf.is(&["default", "gen", "union"])
            || leaf.kind() == "primitive_type" && !before(&["as", "->"]);
        if is_word {
            return None;
        }
        if !leaf.is(&["identifier", "self", "super", "crate"]) {
            continue;
        }
        let is_called = is(Some(at + 1), &["("]);
        let name = written[at].as_str();
        match is_called {
            false if before(&["."]) && !is(Some(at + 1), &["::"]) => {}
            false if name == written[start + 1] && !before(&["::"]) => {}
            true if before(&["."]) && READS.contains(&name) => {}
            true if !before(&[".", "::"]) && ["Some", "Ok", "Err"].contains(&name) => {}
            true if !before(&[".", "::"]) => {
                let called = function(Lang::Rust, scopes, *leaf)?;
                let gives = called.field("return_type").map(N::text);
                let is_plain = |gives: String| PLAIN.contains(&&*LIFETIME.replace_all(&gives, ""));
                let is_own = |gives: &String| {
                    ["Option", "String"].iter().any(|of| gives.contains(of))
                        && (has_own_text(scopes.root) || can_import_text(called))
                };
                if gives.as_ref().is_some_and(is_own) || !gives.is_none_or(is_plain) {
                    return None;
                }
                out.push(called);
            }
            // A path, a function that is no call, a constant, or a variable of the closure.
            _ => return None,
        }
    }
    Some(out)
}
