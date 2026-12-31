// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The entry of a registered function: the function of the worker that runs first when somebody calls
//! it. When nobody entered it, the registered function did not run, also when other code ran the
//! local functions that it calls.
//!
//! ```text
//! iii.registerFunction('w::f', async (input) => {      the handler
//! iii.registerFunction('w::f', save)                   the function `save`
//! RegisterFunction::new_async(move |input| {           the closure: the lines of `.description(..)`
//!     save(input)                                      register it, and run at the start
//! }).description("Saves it.")
//! iii.registerFunction('w::f', cached(save))           in doubt: `cached` runs first
//! ```
//!
//! An attribute macro can put code around the function, as `#[cached]`: with an attribute that the
//! scan does not know, the entry is in doubt. `#[iii_sdk::function]` keeps the function as it is.
//!
//! The first line of the entry must only open it:
//!
//! ```text
//! async (input) => {        yes: the body starts on the next line
//! async (input) => send({   no: the call is code of the entry
//! ```
//!
//! The coverage counts such a line in part until somebody enters the function, and then in full. So
//! the line shows if somebody entered it, when no other code of the line can stay out of a run.

use std::collections::HashMap;

use crate::access::inert_but;
use crate::lang::{Lang, is_of_rust_sdk};
use crate::tree::{N, text};

/// The calls of the SDK that take the handler, and the ones after them.
const MAKES: [&str; 2] = ["RegisterFunction::new", "RegisterFunction::new_async"];
const DESCRIBES: [&str; 12] = [
    "args_format",
    "args_format_value",
    "description",
    "fx",
    "local_dispatch",
    "metadata",
    "observable",
    "private",
    "request_format",
    "response_format",
    "trace_error_details",
    "trace_payloads",
];

/// What can be on the line: names, texts, and the calls and the values around them. It has no
/// function, no operator, no default value and no decorator.
const PLAIN: [&str; 86] = [
    // All languages.
    "arguments",
    "array",
    "assignment_statement",
    "block_comment",
    "boolean_literal",
    "call_expression",
    "comment",
    "escape_sequence",
    "expression_statement",
    "identifier",
    "line_comment",
    "parenthesized_expression",
    "raw_string_literal",
    "type_identifier",
    // JavaScript and TypeScript.
    "array_pattern",
    "export_statement",
    "false",
    "formal_parameters",
    "lexical_declaration",
    "member_expression",
    "new_expression",
    "null",
    "number",
    "object",
    "object_pattern",
    "optional_parameter",
    "pair",
    "pair_pattern",
    "program",
    "property_identifier",
    "required_parameter",
    "rest_pattern",
    "shorthand_property_identifier",
    "shorthand_property_identifier_pattern",
    "string",
    "string_fragment",
    "template_string",
    "template_substitution",
    "this",
    "true",
    "type_annotation",
    "type_arguments",
    "type_parameters",
    "undefined",
    "variable_declaration",
    "variable_declarator",
    // Go.
    "argument_list",
    "composite_literal",
    "expression_list",
    "field_identifier",
    "int_literal",
    "interpreted_string_literal",
    "interpreted_string_literal_content",
    "keyed_element",
    "literal_element",
    "literal_value",
    "package_identifier",
    "parameter_declaration",
    "parameter_list",
    "raw_string_literal_content",
    "selector_expression",
    "short_var_declaration",
    "unary_expression",
    "var_declaration",
    "var_spec",
    "variadic_parameter_declaration",
    // Rust.
    "closure_parameters",
    "crate",
    "field_expression",
    "function_modifiers",
    "generic_function",
    "integer_literal",
    "let_declaration",
    "mut_pattern",
    "mutable_specifier",
    "parameter",
    "parameters",
    "reference_expression",
    "reference_pattern",
    "scoped_identifier",
    "self",
    "self_parameter",
    "source_file",
    "string_content",
    "string_literal",
    "visibility_modifier",
];

/// They hold the function. On the line itself, what comes after one can stay out of a run.
const AROUND: [&str; 5] = [
    "await_expression",
    "return_expression",
    "return_statement",
    "satisfies_expression",
    "try_expression",
];

/// What `handler`, the argument of a registration, gives the SDK: a function, or the name of one.
/// `None`: other code can run before it.
pub(crate) fn given(lang: Lang, handler: N) -> Option<N> {
    let mut at = handler;
    while lang == Lang::Rust && at.kind() == "call_expression" {
        let function = at.field("function")?;
        let function = match function.kind() {
            "generic_function" => function.field("function")?,
            _ => function,
        };
        at = match function.kind() {
            "field_expression" => {
                let method = text(function.field("field"));
                let describes = DESCRIBES.contains(&method.as_str());
                function.field("value").filter(|_| describes)?
            }
            _ => {
                let path = function.text();
                let makes = |name: &str| path == name || path.ends_with(&format!("::{name}"));
                if !MAKES.into_iter().any(makes) {
                    return None;
                }
                let arguments = at.field("arguments")?;
                let arguments = arguments.named_without(&["block_comment", "line_comment"]);
                let [one] = arguments[..] else {
                    return None;
                };
                one
            }
        };
    }
    let is_name = at.is(&["identifier", "scoped_identifier"]);
    (is_name || at.is(lang.function_types())).then_some(at)
}

/// Where a JavaScript name is read, and gets no other value.
const READS: [&str; 16] = [
    "arguments",
    "array",
    "await_expression",
    "binary_expression",
    "call_expression",
    "export_specifier",
    "export_statement",
    "expression_statement",
    "member_expression",
    "new_expression",
    "pair",
    "parenthesized_expression",
    "return_statement",
    "spread_element",
    "template_substitution",
    "ternary_expression",
];

/// The functions of a JavaScript or TypeScript file by their names: `function save() {` and
/// `const save = () => {`. Not one whose name can have another value in the file: a second function,
/// a parameter, an import, `save = cached(save)`.
pub(crate) fn fixed_names(root: N) -> HashMap<String, N> {
    let mut names: HashMap<String, Option<N>> = HashMap::new();
    let is_name = |node: &N| node.is(&["identifier", "shorthand_property_identifier_pattern"]);
    for node in root.walk().filter(is_name) {
        let Some(parent) = node.parent() else {
            continue;
        };
        let is_field = |field| parent.field(field).is_some_and(|name| name.same(node));
        let function = match parent.kind() {
            "function_declaration" | "generator_function_declaration" if is_field("name") => {
                Some(parent)
            }
            "variable_declarator" if is_field("value") => continue,
            "variable_declarator" => {
                let keeps = |all: N| text(all.children().first().copied()) == "const";
                let value = parent.field("value").filter(|_| is_field("name"));
                let value = value.filter(|value| value.is(Lang::JavaScript.function_types()));
                value.filter(|_| parent.parent().is_some_and(keeps))
            }
            _ if parent.is(&READS) => continue,
            _ => None,
        };
        let known = names.entry(node.text());
        known.and_modify(|known| *known = None).or_insert(function);
    }
    let names = names.into_iter();
    names.filter_map(|(name, of)| Some((name, of?))).collect()
}

/// Whether the first line of `function` only opens it. In doubt it does not.
pub(crate) fn only_opens(lang: Lang, function: N) -> bool {
    let line = function.first_line();
    // A `def` runs in full where the code defines the function.
    if lang == Lang::Python || function.has_error() || function.last_line() == line {
        return false;
    }
    if lang == Lang::Rust && !inert_but(function, is_of_rust_sdk) {
        return false;
    }
    let Some(body) = body_of(function) else {
        return false;
    };
    let mut whole = function;
    while let Some(parent) = whole.parent().filter(|parent| parent.first_line() == line) {
        whole = parent;
    }
    let known = whole.same(function) || is_plain(whole, line);
    known && whole.starts_its_line() && on_line(whole, line, function, body)
}

/// The block of the function: of its body, or of the `async` block that is its body.
fn body_of(function: N) -> Option<N> {
    let body = function.field("body")?;
    let block = match body.kind() {
        "async_block" => body.children().into_iter().find(|n| n.kind() == "block")?,
        _ => body,
    };
    block.is(&["statement_block", "block"]).then_some(block)
}

/// Each node under `node` that starts on the line is plain, but the function and its body.
fn on_line(node: N, line: usize, function: N, body: N) -> bool {
    let types = ["type", "result", "return_type", "type_parameters"];
    let types = types.map(|field| node.field(field));
    let is_type = |child: N| types.iter().flatten().any(|of| of.same(child));
    // `f(input = 1)` in TypeScript.
    if node.is(&["required_parameter", "optional_parameter"]) && node.field("value").is_some() {
        return false;
    }
    let children = node.children().into_iter();
    let mut children = children.take_while(|child| child.first_line() <= line);
    children.all(|child| {
        let holds_body = child.start() <= body.start() && body.end() <= child.end();
        let known = child.same(function)
            || child.same(body)
            || (child.kind() == "async_block" && holds_body)
            || is_plain(child, line);
        // A type has no code.
        !child.node.is_named() || is_type(child) || known && on_line(child, line, function, body)
    })
}

fn is_plain(node: N, line: usize) -> bool {
    node.is(&PLAIN) || node.is(&AROUND) && node.last_line() > line
}
