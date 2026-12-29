// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The lines that give a value to the code after them.
//!
//! ```text
//! if (!answer.ok) {                       gives none: the lines in it say what it does
//!   console.error('no answer')            gives none
//!   throw new Error('no answer')          gives none: the caller has a line for the error, or no line
//!   return '/work/data/two/x'             the caller can write to that path
//! }
//! return []                               the caller can delete what is not in the list
//! ```
//!
//! When only the case of another function ran a line that gives a value, nothing shows what this
//! function does with it. In doubt, a line gives one.

use std::collections::{BTreeSet, HashSet};

use super::Scanner;
use super::risks::shapes;
use crate::Values;
use crate::calls::rust_names;
use crate::counts::range;
use crate::lang::Lang;
use crate::tree::{N, last_part, text};

const NO_CODE: &[&str] = &[
    "accessibility_modifier",
    "attribute_item",
    "block_comment",
    "comment",
    "extern_modifier",
    "function_modifiers",
    "generic_type",
    "html_comment",
    "inner_attribute_item",
    "interface_declaration",
    "interface_type",
    "line_comment",
    "never_type",
    "override_modifier",
    "package_clause",
    "predefined_type",
    "primitive_type",
    "reference_type",
    "scoped_type_identifier",
    "struct_type",
    "type_alias_declaration",
    "type_annotation",
    "type_arguments",
    "type_identifier",
    "type_parameters",
    "unit_type",
    "use_declaration",
    "visibility_modifier",
];
/// With no part in them, they hold no value: `{}` of a block, the `()` of a call. Each other node with
/// no part is one, as `[]`, `""` and `true`, and as `continue`: the loop leaves out a value.
const NO_VALUE: &[&str] = &[
    "argument_list",
    "arguments",
    "block",
    "class_body",
    "closure_parameters",
    "debugger_statement",
    "declaration_list",
    "default_case",
    "empty_statement",
    "expression_switch_statement",
    "fallthrough_statement",
    "for_clause",
    "formal_parameters",
    "match_block",
    "module",
    "parameter_list",
    "parameters",
    "pass_statement",
    "program",
    "return_expression",
    "return_statement",
    "select_statement",
    "source_file",
    "statement_block",
    "switch_body",
    "switch_default",
    // The only value of its type.
    "unit_expression",
];
/// A value with code in it, and maybe with no name: `return () => {}`.
const CODE_VALUES: &[&str] = &[
    "arrow_function",
    "async_block",
    "class",
    "closure_expression",
    "func_literal",
    "function_expression",
    "generator_function",
    "lambda",
];
/// The code that a `return` ends.
const FUNCTIONS: &[&str] = &[
    "arrow_function",
    "func_literal",
    "function_declaration",
    "function_definition",
    "function_expression",
    "generator_function",
    "generator_function_declaration",
    "method_declaration",
    "method_definition",
];
/// A `break` ends the nearest one of them, or of the loops.
const SWITCHES: &[&str] = &[
    "expression_switch_statement",
    "select_statement",
    "switch_statement",
    "type_switch_statement",
];
const COMMENTS: &[&str] = &["block_comment", "comment", "html_comment", "line_comment"];
/// The parts of a statement of Python that have a count of their own.
const CLAUSES: &[&str] = &[
    "case_clause",
    "elif_clause",
    "else_clause",
    "except_clause",
    "except_group_clause",
    "finally_clause",
];
pub(super) const ASSIGNS: &[&str] = &[
    "assignment",
    "assignment_expression",
    "assignment_statement",
    "augmented_assignment",
    "augmented_assignment_expression",
    "compound_assignment_expr",
    "dec_statement",
    "inc_statement",
    "named_expression",
    "short_var_declaration",
    "update_expression",
];
/// The methods that change the value that they are of. The lists of `risks::shapes` have marks for more.
const CHANGES: &[&str] = &[
    "add",
    "advance",
    "and_modify",
    "append",
    "append_pair",
    "as_mut",
    "borrow_mut",
    "clear",
    "clone_from",
    "clone_from_slice",
    "compare_exchange",
    "copyWithin",
    "copy_from_slice",
    "dedup",
    "dedup_by",
    "dedup_by_key",
    "delete",
    "drain",
    "drain_filter",
    "entry",
    "entry_ref",
    "extend",
    "extend_from_slice",
    "extend_from_within",
    "extract_if",
    "fetch_add",
    "fetch_and",
    "fetch_max",
    "fetch_min",
    "fetch_or",
    "fetch_sub",
    "fetch_update",
    "fill",
    "first_mut",
    "get_mut",
    "get_or_insert",
    "get_or_insert_default",
    "get_or_insert_with",
    "insert",
    "insert_entry",
    "insert_str",
    "iter_mut",
    "last_mut",
    "make_ascii_lowercase",
    "make_ascii_uppercase",
    "make_mut",
    "or_default",
    "or_insert",
    "or_insert_with",
    "or_insert_with_key",
    "pop",
    "pop_back",
    "pop_first",
    "pop_front",
    "pop_last",
    "push",
    "push_back",
    "push_front",
    "push_str",
    "push_within_capacity",
    "put",
    "remove",
    "removeItem",
    "remove_entry",
    "replace",
    "replace_range",
    "replace_with",
    "resize",
    "retain",
    "retain_mut",
    "reverse",
    "rotate_left",
    "rotate_right",
    "select_nth_unstable",
    "set",
    "setItem",
    "set_extension",
    "set_file_name",
    "set_host",
    "set_len",
    "set_path",
    "set_port",
    "set_query",
    "shift",
    "shift_insert",
    "shift_remove",
    "sort",
    "sort_by",
    "sort_by_cached_key",
    "sort_by_key",
    "sort_unstable",
    "sort_unstable_by",
    "sort_unstable_by_key",
    "splice",
    "split_first_mut",
    "split_off",
    "store",
    "store_if",
    "swap",
    "swap_remove",
    "swap_remove_entry",
    "swap_with_slice",
    "take",
    "take_if",
    "truncate",
    "unshift",
    "update",
    "values_mut",
    "write_fmt",
    "write_str",
];
/// They move an iterator.
const MOVES: &[&str] = &[
    "all",
    "any",
    "by_ref",
    "find",
    "find_map",
    "next",
    "next_back",
    "nth",
    "peek",
    "position",
    "rfind",
    "rposition",
    "try_fold",
    "try_for_each",
];
/// They make an iterator that only this line has: `rows.iter().any(..)`.
const MAKE_ITERATORS: &[&str] = &[
    "ancestors",
    "bytes",
    "chain",
    "char_indices",
    "chars",
    "chunks",
    "cloned",
    "components",
    "copied",
    "enumerate",
    "filter",
    "filter_map",
    "flat_map",
    "flatten",
    "into_iter",
    "into_keys",
    "into_values",
    "iter",
    "keys",
    "lines",
    "map",
    "map_while",
    "matches",
    "peekable",
    "rev",
    "rsplit",
    "rsplitn",
    "skip",
    "skip_while",
    "split",
    "split_terminator",
    "split_whitespace",
    "splitn",
    "step_by",
    "take",
    "take_while",
    "values",
    "windows",
    "zip",
];
pub(super) const MACROS: [&str; 15] = [
    "bail",
    "debug",
    "ensure",
    "eprint",
    "eprintln",
    "error",
    "event",
    "info",
    "log",
    "panic",
    "print",
    "println",
    "trace",
    "unreachable",
    "warn",
];

impl Scanner<'_> {
    pub(super) fn values(&self) -> Values {
        let own = self.other_meanings();
        let each = self.roots.iter().enumerate();
        let each = each.map(|(at, &root)| {
            let code = Code {
                lang: self.langs[at],
                own: &own,
            };
            let mut lines = BTreeSet::new();
            read(root, code, &mut lines);
            (self.name(at).to_string(), lines)
        });
        each.collect()
    }

    pub(super) fn other_meanings(&self) -> BTreeSet<String> {
        let mut own = BTreeSet::new();
        for (&root, &lang) in self.roots.iter().zip(&self.langs) {
            other_meanings(root, lang, &mut own);
        }
        own
    }
}

/// The names that the code of the worker makes: its `macro_rules! warn` or its `console` can do
/// anything with a value.
fn other_meanings(root: N, lang: Lang, own: &mut BTreeSet<String>) {
    match lang {
        Lang::Rust => rust_names(root, own),
        Lang::JavaScript => own.extend(root.walk().filter_map(own_console)),
        _ => {}
    }
}

/// `console` in a place that is not a call of a method of it: `console.log = keep`. Or what it writes
/// with: `process.stdout.write = keep`.
pub(super) fn own_console(node: N) -> Option<String> {
    const WRITES: [&str; 2] = ["process.stdout.write", "process.stderr.write"];
    let left = node.field("left");
    if node.is(&["assignment_expression"])
        && left.is_some_and(|left| WRITES.contains(&&*left.text()))
    {
        return Some("console".into());
    }
    let is_call = || {
        let of = node.parent()?;
        let call = of.parent()?;
        let is_method = of.is(&["member_expression"]) && of.field("object")?.same(node);
        Some(is_method && call.is(&["call_expression"]) && call.field("function")?.same(of))
    };
    let is_name = node.children().is_empty() && node.text() == "console";
    (is_name && is_call() != Some(true)).then(|| node.text())
}

/// The language of a file, and the names that the worker makes.
#[derive(Clone, Copy)]
struct Code<'a> {
    lang: Lang,
    own: &'a BTreeSet<String>,
}

/// A node to read, and what the code around it says.
struct At<'a> {
    node: N<'a>,
    /// The value of the node goes to no code after the line.
    is_free: bool,
    /// Python: the first line of the statement. coverage.py has no count for the others.
    first: Option<u32>,
    function: Option<N<'a>>,
    /// In the branch of a Go `if err != nil`.
    has_error: bool,
    /// A `break` ends a `switch`, and no loop.
    in_switch: bool,
}

/// It has a list of the nodes to read, and no recursion: a tool can write an expression with some
/// thousand parts.
fn read(root: N, code: Code, out: &mut BTreeSet<u32>) {
    let mut todo = vec![At {
        node: root,
        is_free: false,
        first: None,
        function: None,
        has_error: false,
        in_switch: false,
    }];
    // The functions with a `return` that has a value, and each `return` that has none.
    let (mut give, mut bare) = (HashSet::new(), Vec::new());
    while let Some(at) = todo.pop() {
        let node = at.node;
        if node.is(NO_CODE) {
            continue;
        }
        let line = range(node).start.0;
        let children = node.children();
        let is_free = !changes(node, code.lang) && (at.is_free || leaves(node, code));
        let has_part = children
            .iter()
            .any(|child| child.node.is_named() && !child.is(COMMENTS));
        let is_value = match node.is(CODE_VALUES) {
            true => !is_called(node),
            false if at.in_switch && node.is(&["break_statement"]) => false,
            false => !has_part && !node.is(NO_VALUE),
        };
        // The words of the grammar have no name: `class`, `lambda`.
        if node.node.is_named() && !is_free && is_value {
            out.insert(line);
            out.extend(at.first);
        }
        if node.is(&["return_statement"])
            && let Some(function) = at.function
        {
            let id = function.node.id();
            match code.lang {
                _ if has_part => {
                    give.insert(id);
                }
                // It gives the named results.
                Lang::Go if function.field("result").is_some() => {
                    if !(at.has_error && gives_err(function)) {
                        out.insert(line);
                    }
                }
                Lang::JavaScript | Lang::Python => bare.push((id, line)),
                _ => {}
            }
        }
        // The caller gets no value more, and from another line one.
        if node.is(&["yield", "yield_expression"])
            && let Some(function) = at.function
        {
            give.insert(function.node.id());
        }
        let free: Vec<usize> = tested(node, code)
            .iter()
            .map(|part| part.node.id())
            .collect();
        let with_error = has_error(node, code.lang).map(|branch| branch.node.id());
        let is_list = node.is(&["block", "module"]);
        let in_switch = match node.is(SWITCHES) || node.is(code.lang.loop_types()) {
            true => node.is(SWITCHES),
            false => at.in_switch && !node.is(FUNCTIONS),
        };
        for child in children {
            let is_function = child.is(FUNCTIONS);
            let is_statement = code.lang == Lang::Python && (is_list || child.is(CLAUSES));
            todo.push(At {
                node: child,
                is_free: is_free || free.contains(&child.node.id()),
                first: match is_statement {
                    true => Some(range(child).start.0),
                    false => at.first,
                },
                function: if is_function {
                    Some(child)
                } else {
                    at.function
                },
                has_error: !is_function && (at.has_error || with_error == Some(child.node.id())),
                in_switch,
            });
        }
    }
    // The caller gets `undefined` or `None`, and from another line a value.
    let bare = bare.into_iter().filter(|(id, _)| give.contains(id));
    out.extend(bare.map(|(_, line)| line));
}

/// `func() {..}` of `defer func() {..}()`.
fn is_called(function: N) -> bool {
    let call = function.parent();
    let of = call.and_then(|call| call.field("function"));
    of.is_some_and(|of| of.same(function))
}

/// The branch of a Go `if err != nil`: a `return` in it leaves with the error.
fn has_error(node: N, lang: Lang) -> Option<N> {
    if lang != Lang::Go || !node.is(&["if_statement"]) {
        return None;
    }
    let mut parts = Vec::from_iter(node.field("condition"));
    while let Some(part) = parts.pop() {
        if part.text() == "err != nil" {
            return node.field("consequence");
        }
        let is_both = text(part.field("operator")) == "&&";
        if is_both || part.is(&["parenthesized_expression"]) {
            parts.extend(part.named());
        }
    }
    None
}

/// A Go function with a result of the name `err`.
fn gives_err(function: N) -> bool {
    let results = function.field("result").map(N::named).unwrap_or_default();
    let mut names = results.iter().flat_map(|result| result.fields("name"));
    names.any(|name| name.text() == "err")
}

/// It gives another line a value, also in a condition or in the text of an error.
fn changes(node: N, lang: Lang) -> bool {
    match node.kind() {
        "call_expression" | "call" => is_change(node, lang),
        // The text of a macro has no calls: `ensure!(seen.insert(id), "twice")`.
        "token_tree" => {
            let parts = node.children();
            let mut pairs = parts.windows(2);
            parts.iter().any(|part| part.is(&["mutable_specifier"]))
                || pairs.any(|pair| pair[1].is(&["token_tree"]) && is_change_name(&pair[0].text()))
        }
        // `&mut found`
        "reference_expression" => {
            let parts = node.children();
            parts.iter().any(|part| part.is(&["mutable_specifier"]))
        }
        _ => node.is(ASSIGNS),
    }
}

/// `rows.push(row)`, and `rows.next()`, but not `text.split(' ').next()`.
pub(super) fn is_change(call: N, lang: Lang) -> bool {
    let name = method(call);
    if !MOVES.contains(&name.as_str()) {
        return is_change_name(&name);
    }
    // A list of JavaScript has a `find` too.
    let of = receiver(call).filter(|of| of.is(&["call_expression"]));
    let is_new = of.is_some_and(|of| MAKE_ITERATORS.contains(&method(of).as_str()));
    !is_new && (lang == Lang::Rust || name == "next")
}

/// For the text of a macro too.
pub(super) fn is_change_name(name: &str) -> bool {
    CHANGES.contains(&name) || !MOVES.contains(&name) && shapes::changes(name)
}

/// `rows` of `rows.push(row)`.
pub(super) fn receiver<'a>(call: N<'a>) -> Option<N<'a>> {
    let of = call.field("function")?;
    let of = match of.kind() {
        "generic_function" => of.field("function")?,
        _ => of,
    };
    of.field("value").or(of.field("object"))
}

/// The name of the method that the call calls.
pub(super) fn method(call: N) -> String {
    let of = call.field("function");
    // `.insert::<T>(id)`
    let of = of.and_then(|of| match of.kind() {
        "generic_function" => of.field("function"),
        _ => Some(of),
    });
    let name = of.and_then(|of| {
        ["field", "property", "attribute"]
            .iter()
            .find_map(|field| of.field(field))
    });
    text(name)
}

/// `.map_err(f)`: the value comes from the code before it, and only the error is new. A builder can have
/// a `context` that gives a value: only with a `?` after it.
fn is_of_an_error(call: N, code: Code) -> bool {
    let name = method(call);
    match name.as_str() {
        _ if code.own.contains(&name) => false,
        "map_err" | "ok_or" | "ok_or_else" => true,
        "context" | "with_context" => call.parent().is_some_and(|of| of.is(&["try_expression"])),
        _ => false,
    }
}

/// The value is an error for the caller, or a text of the process.
fn leaves(node: N, code: Code) -> bool {
    match (code.lang, node.kind()) {
        (Lang::JavaScript, "throw_statement") | (Lang::Python, "raise_statement") => true,
        (Lang::JavaScript, "call_expression") => {
            text(node.field("function")).starts_with("console.") && !code.own.contains("console")
        }
        (Lang::Rust, "macro_invocation") => {
            let name = text(node.field("macro"));
            let name = last_part(&name, "::");
            MACROS.contains(&name) && !code.own.contains(&format!("{name}!"))
        }
        (Lang::Rust, "call_expression") => text(node.field("function")) == "Err",
        // The error of `x.map_err(|e| ..)`.
        (Lang::Rust, "arguments") => node.parent().is_some_and(|of| is_of_an_error(of, code)),
        _ => false,
    }
}

/// The error at the end of a Go `return nil, err`, and what is there in place of the other values.
fn go_error<'a>(list: N<'a>) -> Vec<N<'a>> {
    let mut parts = list.named();
    let is_error = |part: &N| {
        let of = text(part.field("function"));
        part.text() == "err" || ["fmt.Errorf", "errors.New"].contains(&of.as_str())
    };
    if !parts.last().is_some_and(is_error) {
        return vec![];
    }
    let last = parts.len() - 1;
    let mut at = 0..;
    // `Note{}` and `&Note{}`, as `nil`: the caller reads the error first.
    let is_empty = |part: &N| {
        let part = part.field("operand").unwrap_or(*part);
        let body = part
            .field("body")
            .filter(|_| part.is(&["composite_literal"]));
        body.is_some_and(|body| body.named().is_empty())
    };
    parts.retain(|part| {
        at.next() == Some(last)
            || is_empty(part)
            || ["nil", "false", "0", "\"\""].contains(&part.text().as_str())
    });
    parts
}

/// The parts that only choose the lines that run after them, or that leave with an error.
fn tested<'a>(node: N<'a>, code: Code) -> Vec<N<'a>> {
    let fields: &[&str] = match node.kind() {
        "if_expression" | "while_expression" | "if_statement" | "while_statement"
        | "elif_clause" => &["condition"],
        "match_expression" | "switch_statement" | "expression_switch_statement" => &["value"],
        "match_arm" => &["pattern"],
        "switch_case" | "expression_case" => &["value"],
        "catch_clause" => &["parameter"],
        // The line of the call gives the values.
        "function_item"
        | "function_declaration"
        | "generator_function_declaration"
        | "method_definition"
        | "method_declaration" => &["name", "parameters", "receiver", "result", "return_type"],
        "expression_list"
            if code.lang == Lang::Go
                && node.parent().is_some_and(|of| of.is(&["return_statement"])) =>
        {
            return go_error(node);
        }
        "field_expression"
            if code.lang == Lang::Rust
                && node.parent().is_some_and(|of| is_of_an_error(of, code)) =>
        {
            &["field"]
        }
        // `case None:`, and not `case name:`.
        "case_clause" => {
            let is_name = |part: &N| part.walk().any(|inner| inner.is(&["identifier"]));
            let parts = node.named().into_iter();
            return parts
                .filter(|part| part.is(&["case_pattern"]) && !is_name(part))
                .collect();
        }
        "except_clause" => {
            let parts = node.named();
            return parts
                .into_iter()
                .filter(|part| !part.is(&["block"]))
                .collect();
        }
        _ => &[],
    };
    fields.iter().flat_map(|field| node.fields(field)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::parse;
    use std::path::Path;

    #[test]
    fn a_line_gives_a_value_when_the_code_after_it_can_use_it() {
        type Lines = &'static [(&'static str, bool)];
        // `true`: the line gives a value.
        let each: [(&str, Lang, Lines); 4] = [
            (
                "a.ts",
                Lang::JavaScript,
                &[
                    ("if (!answer.ok) {", false),
                    ("  console.error('no', answer)", false),
                    ("  console.error(path = '/two')", true),
                    ("  throw new Error(`no ${answer}`)", false),
                    ("} else {", false),
                    ("  return '/two'", true),
                    ("}", false),
                    ("path = '/two'", true),
                    ("if (n = 1) {", true),
                    ("}", false),
                    ("if (seen.add(id)) {", true),
                    ("}", false),
                    ("try {", false),
                    ("} catch (e) {", false),
                    ("}", false),
                    ("const x = 1", true),
                    ("for (const row of rows) {", true),
                    ("}", false),
                ],
            ),
            (
                "a.rs",
                Lang::Rust,
                &[
                    ("fn f(res: Res) -> Out {", false),
                    ("if let Err(e) = res {", false),
                    ("tracing::warn!(", false),
                    ("count = n.len(),", false),
                    (");", false),
                    ("return Err(refused(e));", false),
                    ("}", false),
                    ("self.path = other;", true),
                    ("let n = res.map_err(|e| no(e))?;", true),
                    ("res", true),
                    (".map_err(|e| {", false),
                    ("no(e)", false),
                    ("})?;", false),
                    ("res", true),
                    (".map_err(write_err)?;", false),
                    ("res", true),
                    (".unwrap_or(other);", true),
                    ("build", true),
                    (".context(\"no\")?;", false),
                    ("build", true),
                    (".context(\"/two\")", true),
                    (".run();", true),
                    ("res", true),
                    (".map_err(|e| { failed.push(e); e })?;", true),
                    ("if !seen.insert(id) {", true),
                    ("}", false),
                    ("if read(&mut found) {", true),
                    ("}", false),
                    ("ensure!(seen.insert(id), \"twice\");", true),
                    ("ensure!(seen.len() < 9, \"nine\");", false),
                    ("match res {", false),
                    ("Err(Remote { code }) if code == 1 => {", false),
                    ("Ok(None)", true),
                    ("}", false),
                    ("Err(e) => Err(StoreError(e)),", false),
                    ("Ok(path) => path,", true),
                    ("}", false),
                    ("}", false),
                ],
            ),
            (
                "a.py",
                Lang::Python,
                &[
                    // It gives its name a function, as `f = ..` does.
                    ("def f(answer):", true),
                    ("    if not answer.ok:", false),
                    ("        raise ValueError(answer)", false),
                    ("    try:", false),
                    ("        path = '/two'", true),
                    ("    except OSError as e:", false),
                    ("        return '/two'", true),
                    ("    if (n := 1):", true),
                    ("        pass", false),
                    ("    print('no')", true),
                ],
            ),
            (
                "a.go",
                Lang::Go,
                &[
                    ("package main", false),
                    ("func f(in In) (string, error) {", false),
                    ("if err != nil {", false),
                    ("return \"\", err", false),
                    ("}", false),
                    ("if err := g(); err != nil {", true),
                    ("return nil, fmt.Errorf(\"no: %w\", err)", false),
                    ("}", false),
                    ("if down {", false),
                    ("return \"/two\", err", true),
                    ("}", false),
                    ("if down {", false),
                    ("return stderr", true),
                    ("}", false),
                    ("path = \"/two\"", true),
                    ("return \"/two\", nil", true),
                    ("}", false),
                ],
            ),
        ];
        for (name, lang, lines) in each {
            check(name, lang, lines);
        }
    }

    fn check(name: &str, lang: Lang, lines: &[(&str, bool)]) {
        let code: Vec<&str> = lines.iter().map(|(code, _)| *code).collect();
        let out = values_in(name, lang, &(code.join("\n") + "\n"));
        let all = (1..).zip(lines);
        let not_right = all.filter(|(at, (_, gives))| out.contains(at) != *gives);
        let not_right: Vec<_> = not_right.map(|(at, (code, _))| (at, *code)).collect();
        assert!(not_right.is_empty(), "{name}: {not_right:?}");
    }

    fn values_in(name: &str, lang: Lang, code: &str) -> BTreeSet<u32> {
        let tree = parse(Path::new(name), code.as_bytes()).unwrap().unwrap();
        let (own, mut out) = (BTreeSet::new(), BTreeSet::new());
        let root = N::new(tree.root_node(), code.as_bytes());
        read(root, Code { lang, own: &own }, &mut out);
        out
    }

    /// `true`: a line that gives a value, and that has no name, number or text in it.
    #[test]
    fn a_line_with_no_name_in_it_can_give_a_value_typescript() {
        #[rustfmt::skip]
        let lines = [
            ("function f(id: string) {", false),
            ("  if (a) {", false),
            ("    return []", true),
            ("  } else if (b) {", false),
            ("    return {}", true),
            ("  }", false),
            ("  switch (id) {", false),
            ("    case 'a':", false),
            ("      return ''", true),
            ("    case 'b':", false),
            ("      return ``", true),
            ("    case 'c':", false),
            ("      return () => {}", true),
            ("    case 'd':", false),
            ("      return function () {}", true),
            ("    case 'e':", false),
            ("      return class {}", true),
            ("    case 'f':", false),
            ("      return [ /* none */ ]", true),
            ("    case 'g':", false),
            ("      return true", true),
            ("    case 'h':", false),
            ("      return null", true),
            ("    case 'i':", false),
            ("      return undefined", true),
            ("    case 'j':", false),
            ("      return /x/", true),
            ("    case 'k':", false),
            ("      return this", true),
            ("    case 'l':", false),
            ("      return -1", true),
            // The caller gets `undefined`, and other lines give it a value.
            ("    case 'm':", false),
            ("      return", true),
            ("    default:", false),
            // It ends the `switch`, and no loop.
            ("      break", false),
            ("  }", false),
            // The caller gets a list with no value of this one.
            ("  for (;;) {", false),
            ("    if (a) {", false),
            ("      continue", true),
            ("    }", false),
            ("    switch (id) {", false),
            ("      case 'a':", false),
            ("        continue", true),
            ("      default: {", false),
            ("        break", false),
            ("      }", false),
            ("    }", false),
            ("    break", true),
            ("  }", false),
            ("  throw new Error('')", false),
            ("}", false),
            // Each caller gets `undefined`, whatever it does.
            ("function g() {", false),
            ("  try {", false),
            ("  } catch {", false),
            ("    return", false),
            ("  } finally {", false),
            ("    ;", false),
            ("  }", false),
            ("}", false),
            ("class A {", false),
            ("  private stop() {", false),
            ("  }", false),
            ("  public override start() {", false),
            ("  }", false),
            ("}", false),
            ("async function* h() {", false),
            ("  if (a) {", false),
            ("    return", true),
            ("  }", false),
            ("  yield 1", true),
            ("}", false),
        ];
        check("a.ts", Lang::JavaScript, &lines);
        let page = [
            ("function f() {", false),
            ("  return <></>", true),
            ("}", false),
        ];
        check("a.tsx", Lang::JavaScript, &page);
    }

    #[test]
    fn a_line_with_no_name_in_it_can_give_a_value_python() {
        #[rustfmt::skip]
        let lines = [
            ("if a:", false),
            ("    x = []", true),
            ("def f():", true),
            ("    if a:", false),
            ("        return []", true),
            ("    elif b:", false),
            ("        return {}", true),
            ("    elif c:", false),
            ("        return ()", true),
            ("    elif d:", false),
            ("        return ''", true),
            ("    elif e:", false),
            ("        return b''", true),
            ("    elif g:", false),
            ("        return False", true),
            ("    elif h:", false),
            ("        return None", true),
            ("    elif i:", false),
            // coverage.py has a count only for the first line of a statement.
            ("        return {", true),
            ("            'a': 1,", true),
            ("        }", false),
            ("    elif j:", false),
            ("        return (", true),
            ("            a", true),
            ("        )", false),
            ("    elif k:", false),
            ("        return [", true),
            ("        ]", false),
            ("    elif (", true),
            ("        m := 1", true),
            ("    ):", false),
            ("        raise ValueError(", false),
            ("            a", false),
            ("        )", false),
            ("    elif n:", false),
            ("        return", true),
            ("    while True:", false),
            ("        if a:", false),
            ("            continue", true),
            ("        break", true),
            ("    raise", false),
            ("def g():", true),
            ("    try:", false),
            ("        pass", false),
            ("    except OSError:", false),
            ("        return", false),
            ("def h():", true),
            ("    if a:", false),
            ("        return", true),
            ("    yield 1", true),
            ("match a:", true),
            ("    case None:", false),
            ("        raise", false),
            ("    case '':", false),
            ("        raise", false),
            ("    case b:", true),
            ("        raise", false),
            ("    case _:", false),
            ("        raise", false),
        ];
        check("a.py", Lang::Python, &lines);
    }

    #[test]
    fn a_line_with_no_name_in_it_can_give_a_value_go() {
        #[rustfmt::skip]
        let lines = [
            ("package main", false),
            ("func f(in interface{}) (string, error) {", false),
            ("switch in {", false),
            ("case 1:", false),
            ("return \"\"", true),
            ("case 2:", false),
            ("return ``", true),
            ("case 3:", false),
            ("return []string{}", true),
            ("case 4:", false),
            ("return map[string]bool{}", true),
            ("case 5:", false),
            ("return struct{}{}", true),
            ("case 6:", false),
            ("return &Note{}", true),
            ("case 7:", false),
            ("return nil", true),
            ("case 8:", false),
            ("return false", true),
            ("case 9:", false),
            ("return func() {}", true),
            ("case 10:", false),
            ("return \"\", err", false),
            ("case 11:", false),
            ("return Note{}, err", false),
            ("return &Note{}, err", false),
            ("case 12:", false),
            ("return Note{ID: id}, err", true),
            ("default:", false),
            ("break", false),
            ("}", false),
            ("switch in.(type) {", true),
            ("case *Note:", false),
            ("}", false),
            ("defer func() {", false),
            ("}()", false),
            ("for {", false),
            ("if a {", false),
            ("continue", true),
            ("}", false),
            ("select {", false),
            ("default:", false),
            ("break", false),
            ("}", false),
            ("break", true),
            ("}", false),
            ("}", false),
            ("func g() (found bool, err error) {", false),
            ("if err != nil {", false),
            ("return", false),
            ("}", false),
            ("if _, err = open(); (err != nil) && !gone(err) {", true),
            ("return", false),
            ("}", false),
            // The caller can get no error.
            ("if gone || err != nil {", false),
            ("return", true),
            ("}", false),
            ("if !(err != nil) {", false),
            ("return", true),
            ("}", false),
            ("if s.err != nil {", false),
            ("return", true),
            ("}", false),
            ("if gone {", false),
            ("return", true),
            ("}", false),
            ("go func() {", false),
            ("return", false),
            ("}()", false),
            ("return", true),
            ("}", false),
            ("func h() {", false),
            ("select {}", false),
            ("return", false),
            ("}", false),
            ("func h() (rows []string) {", false),
            ("if err != nil {", false),
            ("return", true),
            ("}", false),
            ("return", true),
            ("}", false),
        ];
        check("a.go", Lang::Go, &lines);
    }

    #[test]
    fn a_line_with_no_name_in_it_can_give_a_value_rust() {
        #[rustfmt::skip]
        let lines = [
            ("pub(crate) async fn f(id: &str) -> Out {", false),
            ("match id {", false),
            ("\"a\" => return \"\",", true),
            ("\"b\" => return true,", true),
            ("\"c\" => false,", true),
            ("\"d\" => [],", true),
            ("\"e\" => &[],", true),
            ("\"f\" => b\"\",", true),
            ("\"g\" => r\"\",", true),
            ("\"h\" => 'a',", true),
            ("\"i\" => Note {},", true),
            ("\"j\" => || {},", true),
            ("\"k\" => ..,", true),
            ("\"l\" => None,", true),
            ("\"m\" => vec![],", true),
            ("\"n\" => json!({}),", true),
            // `()` is the only value of its type.
            ("\"o\" => (),", false),
            ("\"p\" => return,", false),
            ("\"q\" => {}", false),
            ("_ => Err(false),", false),
            ("}", false),
            ("loop {", false),
            ("if a {", false),
            ("continue;", true),
            ("}", false),
            ("break;", true),
            ("}", false),
            ("}", false),
            ("pub fn g() {", false),
            ("}", false),
            ("unsafe extern \"C\" fn h() -> () {", false),
            ("}", false),
        ];
        check("a.rs", Lang::Rust, &lines);
    }

    /// A tool can write an expression of some thousand parts. The daemon scans in a thread with 2 MiB.
    #[test]
    fn a_long_expression_needs_no_more_stack() {
        let read = || {
            let text = |mark: &str| vec!["'a'"; 20_000].join(mark);
            let code = format!("const text = {}\n", text(" +\n"));
            values_in("a.ts", Lang::JavaScript, &code).len()
        };
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        assert_eq!(thread.spawn(read).unwrap().join().unwrap(), 20_000);
    }

    /// The worker has its own `warn!`, `context` or `console`: the value can stay in it.
    #[test]
    fn a_name_of_the_worker_can_keep_the_value() {
        let gives = |name: &str, lang, line: &str, more: &str| {
            let code = format!("{line}\n{more}\n");
            let tree = parse(Path::new(name), code.as_bytes()).unwrap().unwrap();
            let root = N::new(tree.root_node(), code.as_bytes());
            let (mut own, mut out) = (BTreeSet::new(), BTreeSet::new());
            other_meanings(root, lang, &mut own);
            read(root, Code { lang, own: &own }, &mut out);
            out
        };
        for (more, wanted) in [
            ("macro_rules! warn { () => {} }", true),
            ("macro_rules! keep { () => {} }", false),
        ] {
            let of = gives("a.rs", Lang::Rust, "warn!(path);", more);
            assert_eq!(of.contains(&1), wanted, "{more}");
        }
        for (more, wanted) in [
            ("console.log = keep", true),
            ("function f(console) {}", true),
            ("Object.assign(console, mine)", true),
            ("process.stdout.write = keep", true),
            ("process.stdout.write(text)", false),
            ("console.warn('no')", false),
        ] {
            let of = gives("a.ts", Lang::JavaScript, "console.log(path)", more);
            assert_eq!(of.contains(&1), wanted, "{more}");
        }
        for (more, wanted) in [("fn context() {}", true), ("fn keep() {}", false)] {
            let of = gives(
                "a.rs",
                Lang::Rust,
                "// x",
                &format!("fn f() {{ x\n.context(path)?; }}\n{more}"),
            );
            assert_eq!(of.contains(&3), wanted, "{more}");
        }
    }

    #[test]
    fn a_method_that_changes_its_value_gives_one() {
        let is_one = |lang, code: &str| {
            let name = match lang {
                Lang::Rust => "a.rs",
                _ => "a.ts",
            };
            let tree = parse(Path::new(name), code.as_bytes()).unwrap().unwrap();
            let root = N::new(tree.root_node(), code.as_bytes());
            let mut calls = root.walk().filter(|node| node.is(&["call_expression"]));
            calls.any(|call| is_change(call, lang))
        };
        for (code, wanted) in [
            ("fn f() { rows.push(1) }", true),
            ("fn f() { rows.get_mut::<T>(1) }", true),
            ("fn f() { rows.len() }", false),
            ("fn f() { rows.iter().any(is_one) }", false),
            ("fn f() { text.split(' ').next() }", false),
            ("fn f() { rows.next() }", true),
            ("fn f() { rows.any(is_one) }", true),
            ("fn f() { self.rows.lock().unwrap().next() }", true),
            ("fn f() { rows.by_ref().take(3).any(is_one) }", true),
        ] {
            assert_eq!(is_one(Lang::Rust, code), wanted, "{code}");
        }
        for (code, wanted) in [
            ("rows.shift()", true),
            ("rows.find(isOne)", false),
            ("rows.next()", true),
        ] {
            assert_eq!(is_one(Lang::JavaScript, code), wanted, "{code}");
        }
    }
}
