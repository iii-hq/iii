// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a line can do that a fault can hide.
//!
//! ```text
//! catch {                              only a case that breaks the file of the keys runs this line. The
//!   await store.del('x1')              library reads its keys first, so the check sees no delete
//! }
//! ```
//!
//! So a line that ran only with a fault is known when each node on it is one of these, and a node of
//! another kind is a [`Risk`]:
//!
//! ```text
//! a value         names, literals, fields, operators, `if`, `match`, `return`, `throw`, and the calls of
//!                 the lists below, which only make a value, write a log, or wait
//! one operation   `remove_file(p)` of `std::fs`, with an effect type on it: no code is between it and
//!                 the system, so no fault hides it
//! own code        a call of a function of the worker, when each line of it counts by itself
//! ```
//!
//! `await job` is a risk: an earlier line made the job, and this one starts it. In Go and Python only
//! the first group is known, with no call but the ones that make an error.

mod implicit;
mod later;
mod logs;
pub(super) mod shapes;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) use self::later::gives_data;
use self::later::{Gives, Origins};
use super::held::Around;
use super::held::Known;
use super::held::shape::Shape;
use super::names::Visited;
use super::values::own_console;
use super::{At, Scanner};
use crate::calls::{Own, await_of, is_lock, js_names, name_of, rust_names, short, unlocks};
use crate::counts::{calls_in, is_literal, range};
use crate::entry::fixed_names;
use crate::lang::{Key, Lang};
use crate::tree::{N, last_part, squeeze, text};
use crate::{Risk, Risks};

const RUST: &[&str] = &[
    "arguments",
    "array_expression",
    "assignment_expression",
    "base_field_initializer",
    "binary_expression",
    "block",
    "boolean_literal",
    "break_expression",
    "captured_pattern",
    "char_literal",
    "closure_expression",
    "closure_parameters",
    "compound_assignment_expr",
    "const_block",
    "const_item",
    "continue_expression",
    "crate",
    "else_clause",
    "empty_statement",
    "escape_sequence",
    "expression_statement",
    "field_expression",
    "field_identifier",
    "field_initializer",
    "field_initializer_list",
    "field_pattern",
    "float_literal",
    "function_item",
    "function_modifiers",
    "generic_function",
    "generic_pattern",
    "identifier",
    "if_expression",
    "index_expression",
    "integer_literal",
    "label",
    "let_chain",
    "let_condition",
    "let_declaration",
    "loop_expression",
    "match_arm",
    "match_block",
    "match_expression",
    "match_pattern",
    "mut_pattern",
    "mutable_specifier",
    "negative_literal",
    "or_pattern",
    "parameter",
    "parameters",
    "parenthesized_expression",
    "range_expression",
    "range_pattern",
    "raw_string_literal",
    "ref_pattern",
    "reference_expression",
    "reference_pattern",
    "remaining_field_pattern",
    "return_expression",
    "scoped_identifier",
    "self",
    "self_parameter",
    "shorthand_field_identifier",
    "shorthand_field_initializer",
    "slice_pattern",
    "string_content",
    "string_literal",
    "struct_expression",
    "struct_pattern",
    "super",
    "try_expression",
    "tuple_expression",
    "tuple_pattern",
    "tuple_struct_pattern",
    "type_cast_expression",
    "unary_expression",
    "unit_expression",
    "unsafe_block",
    "visibility_modifier",
    "while_expression",
];
const JAVASCRIPT: &[&str] = &[
    "arguments",
    "array",
    "arrow_function",
    "as_expression",
    "assignment_expression",
    "augmented_assignment_expression",
    "binary_expression",
    "break_statement",
    "catch_clause",
    "computed_property_name",
    "continue_statement",
    "do_statement",
    "else_clause",
    "empty_statement",
    "escape_sequence",
    "export_statement",
    "expression_statement",
    "false",
    "finally_clause",
    "for_statement",
    "formal_parameters",
    "function_declaration",
    "function_expression",
    "generator_function",
    "generator_function_declaration",
    "identifier",
    "if_statement",
    "import",
    "instantiation_expression",
    "labeled_statement",
    "lexical_declaration",
    "member_expression",
    "method_definition",
    "non_null_expression",
    "null",
    "number",
    "object",
    "object_assignment_pattern",
    "object_pattern",
    "optional_chain",
    "optional_parameter",
    "pair",
    "pair_pattern",
    "parenthesized_expression",
    "private_property_identifier",
    "property_identifier",
    "regex",
    "regex_flags",
    "regex_pattern",
    "required_parameter",
    "return_statement",
    "satisfies_expression",
    "sequence_expression",
    "shorthand_property_identifier",
    "shorthand_property_identifier_pattern",
    "statement_block",
    "statement_identifier",
    "string",
    "string_fragment",
    "subscript_expression",
    "super",
    "switch_body",
    "switch_case",
    "switch_default",
    "switch_statement",
    "template_string",
    "template_substitution",
    "ternary_expression",
    "this",
    "throw_statement",
    "true",
    "try_statement",
    "unary_expression",
    "undefined",
    "update_expression",
    "variable_declaration",
    "variable_declarator",
    "while_statement",
];
/// An operator can be code of a library there, so only these ones.
const PYTHON: &[&str] = &[
    "argument_list",
    "as_pattern",
    "as_pattern_target",
    "assignment",
    "attribute",
    "block",
    "boolean_operator",
    "break_statement",
    "case_clause",
    "case_pattern",
    "comparison_operator",
    "concatenated_string",
    "conditional_expression",
    "continue_statement",
    "dictionary",
    "dotted_name",
    "elif_clause",
    "ellipsis",
    "else_clause",
    "escape_interpolation",
    "escape_sequence",
    "except_clause",
    "expression_list",
    "expression_statement",
    "false",
    "finally_clause",
    "float",
    "format_specifier",
    "identifier",
    "if_statement",
    "integer",
    "interpolation",
    "keyword_argument",
    "line_continuation",
    "list",
    "match_statement",
    "none",
    "not_operator",
    "pair",
    "parenthesized_expression",
    "pass_statement",
    "raise_statement",
    "return_statement",
    "string",
    "string_content",
    "string_end",
    "string_start",
    "true",
    "try_statement",
    "tuple",
    "type_conversion",
];
/// No operator is code of a library.
const GO: &[&str] = &[
    "argument_list",
    "assignment_statement",
    "binary_expression",
    "blank_identifier",
    "block",
    "break_statement",
    "composite_literal",
    "const_declaration",
    "const_spec",
    "continue_statement",
    "dec_statement",
    "default_case",
    "empty_statement",
    "escape_sequence",
    "expression_case",
    "expression_list",
    "expression_statement",
    "expression_switch_statement",
    "fallthrough_statement",
    "false",
    "field_identifier",
    "float_literal",
    "identifier",
    "if_statement",
    "imaginary_literal",
    "inc_statement",
    "index_expression",
    "int_literal",
    "interpreted_string_literal",
    "interpreted_string_literal_content",
    "iota",
    "keyed_element",
    "label_name",
    "labeled_statement",
    "literal_element",
    "literal_value",
    "nil",
    "package_identifier",
    "parenthesized_expression",
    "raw_string_literal",
    "raw_string_literal_content",
    "return_statement",
    "rune_literal",
    "selector_expression",
    "short_var_declaration",
    "slice_expression",
    "statement_list",
    "true",
    "type_assertion_expression",
    "type_case",
    "type_switch_statement",
    "unary_expression",
    "var_declaration",
    "var_spec",
    "var_spec_list",
];
/// Types, attributes and comments: they do nothing.
const NO_CODE: &[&str] = &[
    "attribute_item",
    "block_comment",
    "comment",
    "generic_type",
    "generic_type_with_turbofish",
    "html_comment",
    "inner_attribute_item",
    "interface_declaration",
    "line_comment",
    "macro_definition",
    "return_type",
    "scoped_type_identifier",
    "trait_bounds",
    "type",
    "type_alias_declaration",
    "type_annotation",
    "type_arguments",
    "type_identifier",
    "type_item",
    "type_parameters",
    "type_predicate_annotation",
    "use_declaration",
    "where_clause",
];

/// The macros that make a value or an error, write a text of the process, or end the function. Their
/// arguments have calls of their own.
const MACROS: [&str; 16] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "bail",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "ensure",
    "eprint",
    "eprintln",
    "panic",
    "print",
    "println",
    "todo",
    "unimplemented",
    "unreachable",
];
const LOGS: [&str; 7] = ["debug", "error", "event", "info", "log", "trace", "warn"];
/// The methods of `std` and `anyhow` for an error. The scan does not know the type of `x` in
/// `x.kind()`, so none of them has a name that the client of a server has.
const METHODS: [&str; 4] = [".context", ".kind", ".map_err", ".with_context"];
const DURATIONS: [&str; 3] = [
    "core::time::Duration::",
    "std::time::Duration::",
    "tokio::time::Duration::",
];
const WAITS: [&str; 2] = ["std::thread::sleep", "tokio::time::sleep"];
/// The functions of `schemars::JsonSchema`.
const SCHEMA: [&str; 4] = [
    "is_referenceable",
    "json_schema",
    "schema_id",
    "schema_name",
];
/// The functions of `std::fs` and `tokio::fs` that do one operation.
const RUST_FILES: [&str; 6] = [
    "create_dir",
    "create_dir_all",
    "remove_dir",
    "remove_file",
    "rename",
    "write",
];
/// The ones of `node:fs/promises`, and with `Sync` the ones of `node:fs`.
const NODE_FILES: [&str; 5] = ["mkdir", "rename", "rmdir", "unlink", "writeFile"];
const JS_ERRORS: [&str; 9] = [
    "AggregateError",
    "Date",
    "Error",
    "EvalError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "TypeError",
    "URIError",
];

/// The names of a file that come from a `use` or an `import`.
#[derive(Default)]
pub(super) struct Uses(HashMap<String, Option<String>>);

impl Uses {
    fn add(&mut self, name: String, path: String) {
        let known = self.0.entry(name).or_insert_with(|| Some(path.clone()));
        if known.as_ref() != Some(&path) {
            *known = None;
        }
    }

    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.as_deref()
    }

    /// The ones of a Rust file.
    pub(super) fn of_rust(root: N) -> Uses {
        let mut uses = Uses::default();
        for node in root.walk().filter(|n| n.is(&["use_declaration"])) {
            if let Some(of) = node.field("argument") {
                rust_uses(of, "", &mut uses);
            }
        }
        uses
    }

    /// `std::fs::write` of `fs::write`.
    pub(super) fn full(&self, name: &str) -> Option<String> {
        let name = name.trim_start_matches("::");
        let (first, rest) = name.split_once("::").unwrap_or((name, ""));
        let first = match self.0.contains_key(first) {
            true => self.get(first)?,
            false => first,
        };
        Some(match rest {
            "" => first.to_string(),
            rest => format!("{first}::{rest}"),
        })
    }
}

/// How a line does what a call says.
enum Does<'a> {
    /// It makes a value, or writes a log.
    Value,
    /// It waits.
    Itself,
    /// One operation, with its type on it.
    Operation,
    /// It is one of these functions of the worker.
    Own(Vec<Owned<'a>>),
    Unknown,
}

struct Owned<'a> {
    at: At<'a>,
    lines: (String, usize, usize),
    is_async: bool,
}

/// What the scan of a file takes from the other files.
#[derive(Clone, Copy)]
struct OfWorker<'s, 'a> {
    changed: &'s HashSet<String>,
    foreign: &'s HashSet<String>,
    inherent: &'s HashSet<String>,
    logs: &'s logs::Logs<'a>,
    schemas: &'s Schemas<'s, 'a>,
    gives: &'s Gives,
    has_own_body: bool,
}

/// A file, and what the scan reads one time of it.
struct File<'s, 'a> {
    scanner: &'s Scanner<'a>,
    at: usize,
    lang: Lang,
    own: &'s Own,
    uses: Uses,
    /// The calls with an effect type on them.
    typed: HashSet<usize>,
    /// {the node of such a call, or of one before it: the type} (see [`Risk::typed`]).
    chains: HashMap<usize, String>,
    /// The calls `x.fx::<T>()`.
    marks: HashSet<usize>,
    /// JavaScript: the functions whose names have one value.
    fixed: HashMap<String, N<'a>>,
    /// The names that the file gives to a variable, a parameter, a function or a class.
    bound: HashSet<String>,
    /// Rust: the functions, the modules and the types of the file, by their names.
    items: HashMap<String, Vec<N<'a>>>,
    /// JavaScript: the constants that are an array, `const names = ['a']`.
    arrays: HashSet<String>,
    /// JavaScript and Python: where the values of the names come from.
    origins: Origins<'a>,
    gives: &'s Gives,
    /// The bytes in which a `return` runs code of a library that has no line there: the end of a
    /// transaction or of a temporary file, a `defer`, a `with`, a `using`.
    guarded: Vec<(usize, usize)>,
    /// See [`is_own_body`].
    has_own_body: bool,
    /// JavaScript: the fields that a file of the worker gives a value: `globalThis.fetch = ..`.
    changed: &'s HashSet<String>,
    /// Rust: the methods of each `impl` of the worker with no trait: `Store::from`.
    inherent: &'s HashSet<String>,
    /// Rust: the types of the constants.
    constants: HashMap<String, Vec<N<'a>>>,
    /// Rust: the `static`s in the tokens of a macro, with the macro and the tokens of the type.
    task_locals: HashMap<String, Vec<(N<'a>, Vec<N<'a>>)>>,
    /// Rust: what the scan knows of the type of each expression.
    shapes: RefCell<HashMap<usize, Shape<'a>>>,
    /// How many of them the scan reads now, each one for the one before it.
    deep: Cell<usize>,
    /// Rust: the names that a `use` of the worker takes from a library, with `*` for all of them.
    foreign: &'s HashSet<String>,
    /// Rust: what a log line runs.
    logs: &'s logs::Logs<'a>,
    /// Rust: what each `schema_for!` of these runs.
    schemas: &'s Schemas<'s, 'a>,
    out: Vec<Risk>,
}

/// {(file, node): code of the worker}
type Schemas<'s, 'a> = HashMap<(usize, usize), &'s [At<'a>]>;

impl<'a> Scanner<'a> {
    /// The code of the worker that a log line runs. None: the scan does not know what one does.
    pub(super) fn log_code(&self) -> Option<Vec<At<'a>>> {
        match self.logs() {
            logs::Logs::Code(code) => Some(code),
            logs::Logs::Unknown => None,
        }
    }

    /// The risks of each file with code of a registered function, or with code that runs with no call
    /// (see [`implicit`]), or in `echoes`; and the places of the code with no call.
    pub(super) fn risks(&self, echoes: &BTreeMap<String, Around<'a>>) -> (Risks, Risks) {
        let schemas = echoes.values().flat_map(|around| &around.schemas);
        let schemas = schemas.map(|((at, node), code)| ((*at, node.node.id()), &code[..]));
        let schemas: Schemas = schemas.collect();
        let mut own: HashMap<Lang, Own> = HashMap::new();
        for (at, &root) in self.roots.iter().enumerate() {
            let of = own.entry(self.langs[at]).or_default();
            match self.langs[at] {
                Lang::Rust => rust_names(root, &mut of.0),
                Lang::JavaScript => js_names(root, &mut of.0),
                _ => {}
            }
        }
        let files = |lang: Lang| {
            let of = (0..self.roots.len()).filter(move |at| self.langs[*at] == lang);
            of.flat_map(|at| self.roots[at].walk())
        };
        let changed: HashSet<String> = files(Lang::JavaScript)
            .filter(|node| node.is(&["assignment_expression"]))
            .filter_map(|node| Some(node.field("left")?.field("property")?.text()))
            .chain(files(Lang::JavaScript).filter_map(own_console))
            .collect();
        let has_own_body = files(Lang::Go).any(is_own_body);
        let foreign = files(Lang::Rust).filter(|node| node.is(&["use_declaration"]));
        let foreign: HashSet<String> = foreign.flat_map(|node| self.foreign_names(node)).collect();
        let inherent = files(Lang::Rust).filter(|node| {
            let up = node.parent().and_then(N::parent);
            node.is(&["function_item"]) && up.is_some_and(|up| up.field("trait").is_none())
        });
        let inherent = inherent.map(|node| {
            let name = text(node.field("name"));
            format!("{}::{name}", impl_of(node).unwrap_or_default())
        });
        let inherent: HashSet<String> = inherent.collect();
        let mut files: BTreeMap<usize, Vec<N>> = BTreeMap::new();
        // The code of a page, or of a program in another language, does not run with a function.
        let langs: HashSet<Lang> = (self.function_reach.values().flatten())
            .map(|(at, _)| self.langs[*at])
            .collect();
        let mut implicit = Risks::new();
        let mut bodies: Vec<At> = echoes.values().flat_map(Around::code).copied().collect();
        for (at, &root) in self.roots.iter().enumerate() {
            if !langs.is_empty() && !langs.contains(&self.langs[at]) {
                continue;
            }
            let trait_of = |of| self.trait_name(of);
            for (node, what, body) in implicit::places(self.langs[at], root, &trait_of) {
                let (line, column) = range(node).start;
                let lines = |body: N| (self.name(at).into(), body.first_line(), body.last_line());
                bodies.extend(body.map(|body| (at, body)));
                implicit
                    .entry(self.name(at).into())
                    .or_default()
                    .push(Risk {
                        line,
                        column,
                        what,
                        is_call: false,
                        own: body.map(lines).into_iter().collect(),
                        is_operation: false,
                        typed: None,
                    });
            }
        }
        let logs = self.logs();
        if let logs::Logs::Code(code) = &logs {
            bodies.extend(code);
        }
        let reached = self.reach(&bodies, &|_, _| false);
        let of_functions = self.function_reach.values().flatten();
        for &(at, node) in of_functions.chain(&bodies).chain(&reached) {
            files.entry(at).or_default().push(node);
        }
        let mut read = HashSet::new();
        let gives = Gives::default();
        let of_worker = OfWorker {
            changed: &changed,
            foreign: &foreign,
            inherent: &inherent,
            logs: &logs,
            schemas: &schemas,
            gives: &gives,
            has_own_body,
        };
        let with_input = self.with_input();
        let files = files.into_iter().map(|(at, nodes)| {
            let own = &own[&self.langs[at]];
            let file = File::new(self, at, own, of_worker, &with_input);
            (file, nodes)
        });
        let mut files: Vec<(File, Vec<N>)> = files.collect();
        later::follow(&mut files.iter_mut().map(|(file, _)| file).collect::<Vec<_>>());
        let files = files.into_iter().map(|(mut file, nodes)| {
            let at = file.at;
            let mut seen = HashSet::new();
            let mut todo = nodes;
            while let Some(node) = todo.pop() {
                if seen.insert(node.node.id()) {
                    read.insert((at, node.first_line(), node.last_line()));
                    todo.extend(file.read(node));
                }
            }
            file.out.sort();
            (self.name(at).to_string(), file.out)
        });
        let mut files: Risks = files.collect();
        // A function that this list did not read has no risk in it, and says nothing.
        let read = read.into_iter().map(|(at, a, b)| (self.name(at), a, b));
        let read: HashSet<(&str, usize, usize)> = read.collect();
        for risk in files.values_mut().chain(implicit.values_mut()).flatten() {
            if !risk
                .own
                .iter()
                .all(|(file, a, b)| read.contains(&(&**file, *a, *b)))
            {
                risk.own.clear();
            }
        }
        (files, implicit)
    }
}

impl<'a> Scanner<'a> {
    /// The functions whose first parameter is the input of a call.
    fn with_input(&self) -> Vec<At<'a>> {
        let mut out = Vec::new();
        let is_function = |(file, node): &At| node.is(self.langs[*file].function_types());
        for &(file, node) in self.handlers.values().flatten() {
            if is_function(&(file, node)) {
                out.push((file, node));
            } else if matches!(self.langs[file], Lang::JavaScript | Lang::Python)
                && node.is(&["identifier"])
            {
                let mut named = Vec::new();
                let mut visited = Visited::default();
                self.step((file, node), &|_, _| false, &mut visited, &mut named);
                // `const save = async (input) => {}`, or a function with a decorator.
                let inner = |(file, node): At<'a>| {
                    let of = node.field("value").or(node.field("definition"));
                    [(file, node)].into_iter().chain(of.map(|of| (file, of)))
                };
                out.extend(named.into_iter().flat_map(inner).filter(is_function));
            }
        }
        out
    }

    /// The names that the `use` takes from a library. `*` only for one that other modules see:
    /// `pub use lib::*`.
    fn foreign_names(&self, node: N<'a>) -> Vec<String> {
        let mut uses = Uses::default();
        if let Some(of) = node.field("argument") {
            rust_uses(of, "", &mut uses);
        }
        let is_public = node
            .children()
            .iter()
            .any(|n| n.is(&["visibility_modifier"]));
        let is_own = |path: &str| {
            let of = path.split("::").next().unwrap_or_default();
            ["crate", "self", "super"].contains(&of) || self.modules.contains(of)
        };
        let of = uses.0.into_iter().filter(|(name, path)| {
            (is_public || name != "*") && !path.as_deref().is_some_and(is_own)
        });
        of.map(|(name, _)| name).collect()
    }
}

impl<'s, 'a> File<'s, 'a> {
    fn new(
        scanner: &'s Scanner<'a>,
        at: usize,
        own: &'s Own,
        of_worker: OfWorker<'s, 'a>,
        with_input: &[At<'a>],
    ) -> Self {
        let (lang, root) = (scanner.langs[at], scanner.roots[at]);
        let mut file = File {
            scanner,
            at,
            lang,
            own,
            uses: Uses::default(),
            typed: HashSet::new(),
            chains: HashMap::new(),
            marks: HashSet::new(),
            fixed: HashMap::new(),
            bound: HashSet::new(),
            arrays: HashSet::new(),
            origins: Origins::default(),
            gives: of_worker.gives,
            guarded: vec![],
            has_own_body: of_worker.has_own_body,
            items: HashMap::new(),
            changed: of_worker.changed,
            inherent: of_worker.inherent,
            constants: HashMap::new(),
            task_locals: HashMap::new(),
            shapes: RefCell::default(),
            deep: Cell::default(),
            foreign: of_worker.foreign,
            logs: of_worker.logs,
            schemas: of_worker.schemas,
            out: Vec::new(),
        };
        for (marked, effect) in lang.markers(root) {
            file.marks.insert(marked.node.id());
            let effect = squeeze(&effect.text());
            let chain = chain_of(lang, marked).into_iter();
            file.chains.extend(chain.map(|id| (id, effect.clone())));
            file.typed
                .extend(call_of(marked).map(|call| call.node.id()));
        }
        match lang {
            Lang::Rust => {
                let kinds = ["enum_item", "function_item", "mod_item", "struct_item"];
                for node in root.walk() {
                    if node.is(&kinds) {
                        let of = file.items.entry(text(node.field("name")));
                        of.or_default().push(node);
                    }
                    if node.is(&["const_item", "static_item"]) {
                        let of = file.constants.entry(text(node.field("name")));
                        of.or_default().extend(node.field("type"));
                    }
                    for (name, of) in shapes::statics_in(node) {
                        let all = file.task_locals.entry(name).or_default();
                        all.push((node, of));
                    }
                    let of = node.field("argument");
                    if let Some(of) = of.filter(|_| node.is(&["use_declaration"])) {
                        rust_uses(of, "", &mut file.uses);
                    }
                }
            }
            Lang::JavaScript => {
                file.fixed = fixed_names(root);
                js_uses(root, &mut file.uses);
                for node in root.walk() {
                    let is_array = node.is(&["variable_declarator"])
                        && node
                            .field("value")
                            .is_some_and(|value| value.is(&["array"]))
                        && node
                            .parent()
                            .is_some_and(|all| all.text().starts_with("const"));
                    match node.field("name").filter(|_| is_array) {
                        Some(name) if file.arrays.insert(name.text()) => {}
                        _ => js_bound(node, &mut file.bound),
                    }
                }
                let bound = &file.bound;
                file.arrays.retain(|name| !bound.contains(name));
            }
            Lang::Go => {
                go_uses(root, &mut file.uses);
                root.walk().for_each(|node| go_bound(node, &mut file.bound));
            }
            Lang::Python => {
                root.walk()
                    .for_each(|node| python_bound(node, &mut file.bound));
                python_uses(root, &mut file.uses);
            }
        }
        if matches!(lang, Lang::JavaScript | Lang::Python) {
            let data = with_input.iter().filter(|of| of.0 == at);
            let data: Vec<N> = data.map(|of| of.1).collect();
            file.origins = Origins::new(lang, root, at, &data, of_worker.gives);
        }
        let guarded = root.walk().filter_map(|node| file.guarded_by(node));
        file.guarded = guarded.collect();
        file
    }

    /// See [`File::guarded`].
    fn guarded_by(&self, node: N<'a>) -> Option<(usize, usize)> {
        match self.lang {
            Lang::Rust => {}
            Lang::Go => return self.deferred(node),
            _ => return guarded(self.lang, node),
        }
        let value = node.field("value");
        let value = value.filter(|_| node.is(&["let_declaration", "let_condition"]))?;
        let calls = value.walk().filter(|n| n.is(&["call_expression"]));
        let is_guard = |name: &N<'a>| {
            let text = name.field("field").unwrap_or(*name).text();
            text.split("::").any(|part| GUARDS.contains(&part)) && !self.makes_own_type(*name)
        };
        let mut names = calls.filter_map(|call| call.field("function"));
        names.find(is_guard)?;
        let mut of = node.parent()?;
        // `if let Ok(mut tx) = pool.begin().await {}`: also in `a && let ..`.
        while node.is(&["let_condition"]) && of.field("consequence").or(of.field("body")).is_none()
        {
            of = of.parent()?;
        }
        let block = of.field("consequence").or(of.field("body"));
        let block = block.filter(|_| node.is(&["let_condition"]));
        Some((node.end(), block.unwrap_or(of).end()))
    }

    /// Go: from a `defer` to the end of its function. Not for a call that only frees something: an
    /// unlock, the end of a context, the `Close` of an answer that the code read.
    fn deferred(&self, node: N<'a>) -> Option<(usize, usize)> {
        if !node.is(&["defer_statement"]) {
            return None;
        }
        let call = node.named_without(NO_CODE).first().copied()?;
        let mut up = node.parent()?;
        while !up.is(&["func_literal", "function_declaration", "method_declaration"]) {
            up = up.parent()?;
        }
        let function = call.field("function");
        let name = text(function);
        let is_guard = match last_part(&name, ".") {
            _ if function.is_some_and(|of| of.is(&["func_literal"])) => self.ends_value(call, up),
            "Done" | "RUnlock" | "Unlock" => false,
            "Close" if name.ends_with(".Body.Close") => self.has_own_body,
            _ => !ends_context(&name, up),
        };
        is_guard.then(|| (node.end(), up.end()))
    }

    /// The lines of `defer func() { .. }()` are of the worker: each one counts by itself. Not the end
    /// of a value ([`ENDS`]): after the `Commit` or the `Close` of a case with no fault, the same line
    /// does nothing. Also in a function that the code calls, and in a closure that a name of the
    /// function `around` holds.
    fn ends_value(&self, call: N<'a>, around: N<'a>) -> bool {
        let closures = around.walk().filter(|of| {
            let is_given = |up: N| up.is(&["expression_list"]);
            of.is(&["func_literal"]) && of.parent().is_some_and(is_given)
        });
        let code: Vec<At> = closures.chain([call]).map(|of| (self.at, of)).collect();
        // By its name, the `Close` of a body can be each `Close` of the worker.
        let is_read = |of: N| {
            let name = of.field("function").unwrap_or(of);
            name.is(&["selector_expression"]) && name.text().ends_with(".Body.Close")
        };
        // `span.End.Sub(start)`: the `End` is a field.
        let is_object = |of: N| {
            of.parent()
                .is_some_and(|up| up.is(&["selector_expression"]))
        };
        let stop = |_, of: N<'a>| !self.has_own_body && is_read(of);
        let reached = self.scanner.reach(&code, &stop);
        let mut all = reached.iter().flat_map(|(_, node)| node.walk());
        all.any(|of| match of.kind() {
            "selector_expression" if is_read(of) => self.has_own_body,
            "selector_expression" if NO_ENDS.contains(&&*of.text()) || is_object(of) => false,
            "selector_expression" => is_end(&text(of.field("field"))),
            "interpreted_string_literal" | "raw_string_literal" => {
                of.text().to_lowercase().contains("rollback")
            }
            _ => false,
        })
    }

    /// `Delivery::begin()` of the worker, which gives a `Delivery` with no guard of a library in it: the
    /// scan reads the `drop` of the types of the worker.
    fn makes_own_type(&self, name: N<'a>) -> bool {
        let made = || {
            let (_, item) = self.scanner.own_item(self.at, name.field("path")?)?;
            let own = text(item.field("name"));
            let key = Key::Path(Some(own.clone()), text(name.field("name")));
            let [(_, function)] = self.scanner.definitions.get(&key)?[..] else {
                return None;
            };
            let is_it = ["Self", &own].contains(&&*text(function.field("return_type")));
            Some(is_it && !GUARD_TYPES.iter().any(|one| item.text().contains(one)))
        };
        made() == Some(true)
    }

    /// Adds the risk of the node, and gives the nodes under it that can have one.
    fn read(&mut self, node: N<'a>) -> Vec<N<'a>> {
        if node.is(NO_CODE) {
            return vec![];
        }
        let mut under = node.named_without(NO_CODE);
        // `value as Type`, `value satisfies Type`.
        if node.is(&["as_expression", "satisfies_expression"]) {
            under.truncate(1);
        }
        for field in ["type", "return_type", "result", "superclass"] {
            let of = node.field(field);
            under.retain(|child| !of.is_some_and(|of| of.same(*child)));
        }
        if let Some(from) = leaves(node, self.lang) {
            let is_left = |(first, last): &(usize, usize)| {
                from <= *first && *first <= node.start() && node.end() <= *last
            };
            if self.guarded.iter().any(is_left) {
                self.other(node);
            }
        }
        match self.lang {
            Lang::Rust => {
                self.rust(node);
                // The grammar has no nodes for the code in a macro.
                if node.is(&["macro_invocation"]) {
                    under.clear();
                }
                if unlocks(node, self.own) {
                    under.retain(|part| !part.is(&["arguments"]));
                }
            }
            Lang::JavaScript => self.javascript(node),
            Lang::Python => self.python(node, &mut under),
            Lang::Go => self.go(node, &mut under),
        }
        under
    }

    fn add(&mut self, at: N, what: String, is_call: bool, own: Vec<(String, usize, usize)>) {
        let (line, column) = range(at).start;
        self.out.push(Risk {
            line,
            column,
            what,
            is_call,
            own,
            is_operation: false,
            typed: self.chains.get(&at.node.id()).cloned(),
        });
    }

    fn add_operation(&mut self, at: N, what: String) {
        self.add(at, what, true, vec![]);
        if let Some(last) = self.out.last_mut() {
            last.is_operation = true;
        }
    }

    /// The start of the text of the node.
    fn other(&mut self, node: N) {
        let text = node.text();
        let line = text.lines().next().unwrap_or_default().trim_end();
        let what = match line.char_indices().nth(40) {
            Some((end, _)) => format!("`{}..`", &line[..end]),
            None => format!("`{line}`"),
        };
        // coverage.py counts a statement by its first line.
        let first = match self.lang {
            Lang::Python => statement_of(node),
            _ => node,
        };
        if first.first_line() != node.first_line() {
            self.add(first, what.clone(), false, vec![]);
        }
        self.add(node, what, false, vec![]);
    }

    /// The count of the first line of a statement says nothing of its other lines.
    fn on_later_lines(&mut self, node: N<'a>, value: Option<N<'a>>) {
        for one in self.kept_on_later_lines(node, value) {
            self.other(one);
        }
    }

    fn rust(&mut self, node: N<'a>) {
        match node.kind() {
            "call_expression" => {
                let Some((name, at)) = name_of(node) else {
                    return self.other(node);
                };
                match self.rust_call(node, &name) {
                    Does::Value => {
                        if let Some(method) = name.strip_prefix('.') {
                            self.code_given(node, method);
                        }
                    }
                    Does::Itself => {}
                    Does::Operation => self.add_operation(at, name),
                    Does::Own(of) => self.add(at, name, true, lines_of(of)),
                    // `HOOK(x)` has no count of its own (see [`crate::calls`]).
                    Does::Unknown => {
                        let is_counted = !starts_upper(last_part(&name, "::"));
                        self.add(at, name, is_counted, vec![]);
                    }
                }
            }
            "macro_invocation" => self.rust_macro(node),
            "await_expression" => {
                let of = node.named_without(NO_CODE).first().copied();
                let is_made_here = of.is_some_and(|of| self.is_made_here(of));
                if let Some(at) = await_of(node).filter(|_| !is_made_here) {
                    self.add(at, format!("`{}`", one_line(node)), true, vec![]);
                }
            }
            "assignment_expression" => {
                if let Some(left) = node.field("left").filter(|_| self.ends_a_value(node)) {
                    self.add_operation(left, format!("`{} = ..`", one_line(left)));
                }
            }
            "function_item" => {
                for one in self.ended_here(node) {
                    self.add_operation(one, format!("the end of `{}`", one_line(one)));
                }
            }
            "for_expression" => {
                let value = node.field("value");
                let known = ["array_expression", "range_expression"];
                let is_known = |value: N<'a>| value.is(&known) || self.is_known_loop(value);
                if !value.is_some_and(is_known) {
                    self.other(node);
                }
            }
            _ if node.is(RUST) => {}
            _ => self.other(node),
        }
    }

    /// The call in `x.await` starts what the `await` waits for.
    fn is_made_here(&self, of: N<'a>) -> bool {
        let of = match of.is(&["parenthesized_expression"]) {
            true => of.named_without(NO_CODE).first().copied().unwrap_or(of),
            false => of,
        };
        // `write(..).fx::<T>()` gives the future of `write(..)`.
        let is_mark = self.lang == Lang::Rust && self.marks.contains(&of.node.id());
        let of = match is_mark {
            true => marked_value(of).unwrap_or(of),
            false => of,
        };
        let does = match (self.lang, of.kind()) {
            (Lang::Rust, "call_expression") => {
                let Some((name, _)) = name_of(of) else {
                    return false;
                };
                self.rust_call(of, &name)
            }
            (Lang::JavaScript, "call_expression" | "new_expression") => self.js_call(of),
            _ => return false,
        };
        match does {
            Does::Itself | Does::Operation => true,
            Does::Own(of) => of.iter().all(|one| one.is_async),
            // The call is the risk.
            Does::Unknown => true,
            // The lock of `tokio`: `self.rows.lock().await`.
            Does::Value => self.shape(of).name() == "future",
        }
    }

    fn rust_call(&self, node: N<'a>, name: &str) -> Does<'a> {
        if self.marks.contains(&node.node.id()) {
            return Does::Value;
        }
        if let Some(method) = name.strip_prefix('.') {
            if self.typed.contains(&node.node.id()) && self.is_open(node, name) {
                return Does::Operation;
            }
            let of_worker = self.scanner.methods_named(method);
            let is_listed = METHODS.contains(&name);
            if is_listed && of_worker.is_empty()
                || self.own.is_value(name)
                || self.is_value_call(node, method)
            {
                return Does::Value;
            }
            // `e.kind()` is the one of the worker, or the one of the lists.
            return match self.own_rust(node) {
                Does::Unknown if is_listed || shapes::is_by_name(method) => {
                    Does::Own(of_worker.into_iter().map(|at| self.owned(at)).collect())
                }
                does => does,
            };
        }
        let own = self.own_rust(node);
        let is_local = node
            .field("function")
            .is_some_and(|of| of.is(&["identifier"]) && self.scanner.is_local(of));
        if is_local {
            let closure = node
                .field("function")
                .and_then(|of| self.scanner.closure_of(of));
            return closure.map_or(own, |of| Does::Own(vec![self.owned((self.at, of))]));
        }
        if matches!(own, Does::Own(_)) {
            return own;
        }
        let last = last_part(name, "::");
        // `HOOK(x)` can be a constant with a function, `PQexec(x)` and `SSL_write(x)` are of C.
        let is_constant = last.len() > 1 && !last.contains(char::is_lowercase);
        let is_std = ["Err", "Ok", "Some"].contains(&last);
        let is_of_c = last.contains('_') || in_unsafe(node) && !is_std;
        if starts_upper(last) && !is_constant && !is_of_c && !self.own.has(last) {
            return Does::Value;
        }
        let Some(path) = self.full(name) else {
            return match self.is_trait_path(name) {
                true => Does::Value,
                false => Does::Unknown,
            };
        };
        let is_file = ["std::fs::", "tokio::fs::"].iter().any(|of| {
            path.strip_prefix(of)
                .is_some_and(|name| RUST_FILES.contains(&name))
        });
        if (is_file || self.is_open(node, name)) && self.typed.contains(&node.node.id()) {
            return Does::Operation;
        }
        if WAITS.contains(&path.as_str()) {
            return Does::Itself;
        }
        let is_time = DURATIONS.iter().any(|of| path.starts_with(of));
        let is_of_serde = last == "deserialize" && self.is_of_serde(node);
        // The `JsonSchema` of a JSON value.
        let is_schema = path
            .strip_prefix("serde_json::Value::")
            .is_some_and(|name| {
                SCHEMA.contains(&name)
                    && self.full("JsonSchema").as_deref() == Some("schemars::JsonSchema")
            });
        let is_made = is_schema || shapes::made(&path).is_some();
        match is_time || is_of_serde || is_made || self.is_trait_path(name) {
            true => Does::Value,
            false => Does::Unknown,
        }
    }

    /// The path of a name in Rust, from the crate: `std::fs::write` of `fs::write`.
    fn full(&self, name: &str) -> Option<String> {
        let path = self.uses.full(name)?;
        let of = path.split("::").next().unwrap_or_default();
        (!self.scanner.modules.contains(of)).then_some(path)
    }

    /// The function of the worker that the Rust call is of.
    fn own_rust(&self, node: N<'a>) -> Does<'a> {
        let Some(of) = node.field("function") else {
            return Does::Unknown;
        };
        let of = match of.is(&["generic_function"]) {
            true => of.field("function").unwrap_or(of),
            false => of,
        };
        match of.kind() {
            "field_expression" => {
                let name = of.field("field").unwrap_or(of);
                let found = self.own_rust_name(name);
                let value = of.field("value").map(|value| self.shape(value));
                // `self.rows.first()?.save()`: the scan knows the type only by the calls before it.
                match (found, value) {
                    (Does::Unknown, Some(Shape::Own((_, item)))) => {
                        let one = self.scanner.method_of(item, &name.text());
                        one.map_or(Does::Unknown, |at| Does::Own(vec![self.owned(at)]))
                    }
                    (found, _) => found,
                }
            }
            "identifier" | "scoped_identifier" => self.own_rust_name(of),
            _ => Does::Unknown,
        }
    }

    /// The function of the worker with the name, or the path, `name`.
    fn own_rust_name(&self, name: N<'a>) -> Does<'a> {
        let Some(known) = self.scanner.known(self.at, name) else {
            return Does::Unknown;
        };
        match known {
            Known::Receiver(of) => self.own_of(name, of.is_of_types_only(), |_| true),
            Known::Name => {
                let owner = self.owner_of(name);
                let is_it = |at: At<'a>| self.is_in(at, owner.as_deref());
                self.own_of(name, self.is_own_path(name), is_it)
            }
        }
    }

    /// `Store` of `Store::discard`, and of `Self::discard` in its `impl`; `store` of
    /// `store::discard`, and of `discard` with `use crate::store::discard`. `None`: a function of
    /// the module, or of one that the path does not name (`super::discard`).
    fn owner_of(&self, name: N<'a>) -> Option<String> {
        let path = name.text();
        let (first, rest) = path.split_once("::").unwrap_or((&path, ""));
        let used = self.uses.get(first).unwrap_or(first);
        let whole = match rest {
            "" => used.to_string(),
            rest => format!("{used}::{rest}"),
        };
        let owner = last_part(whole.rsplit_once("::")?.0, "::").to_string();
        match owner.as_str() {
            "crate" | "self" | "super" => None,
            _ if self.scanner.is_own_crate(&owner) => None,
            "Self" => Some(impl_of(name).unwrap_or(owner)),
            _ => Some(owner),
        }
    }

    /// The function is a method of the type, or a function of the module.
    fn is_in(&self, (file, node): At<'a>, owner: Option<&str>) -> bool {
        // A function in the body of a method is not of the type.
        let up = node.parent().and_then(N::parent);
        let is_method = up.is_some_and(|up| up.is(&["impl_item", "trait_item"]));
        let of_type = impl_of(node).filter(|_| is_method);
        let Some(owner) = owner else {
            return of_type.is_none();
        };
        let module = module_of(node);
        let module = match module.is(&["mod_item"]) {
            true => text(module.field("name")),
            false => {
                let name = self.scanner.name(file).trim_end_matches(".rs");
                let name = name.trim_end_matches("/mod").trim_end_matches("/lib.rs");
                last_part(name, "/").to_string()
            }
        };
        of_type.unwrap_or(module) == owner
    }

    /// The path surely starts at an item of the worker: not one that a `use` of the worker takes
    /// from a library, also with `*`.
    fn is_own_path(&self, name: N<'a>) -> bool {
        let path = name.text();
        let first = path.split("::").next().unwrap_or_default();
        if first == "Self" {
            return true;
        }
        let used = match self.uses.0.contains_key(first) {
            true => self.uses.get(first).unwrap_or_default(),
            false => first,
        };
        let of = used.split("::").next().unwrap_or_default();
        let is_foreign = |part: &str| self.foreign.contains(part);
        // `worker_paths::default_path`: another crate that the scan reads.
        if ["crate", "self", "super"].contains(&of) || self.scanner.is_own_crate(of) {
            let parts = used.split("::").chain(path.split("::").skip(1));
            return !is_foreign("*") && !parts.into_iter().any(is_foreign);
        }
        // An item of the same module comes before each `use` with `*`.
        let around = module_of(name);
        let items = self.items.get(first).into_iter().flatten();
        !self.uses.0.contains_key(first) && items.into_iter().any(|item| is_right_in(*item, around))
    }

    /// Each function that the name can be, when one of them is the one that `is_it` says.
    fn own_of(&self, name: N<'a>, is_sure: bool, is_it: impl Fn(At<'a>) -> bool) -> Does<'a> {
        let mut found = Vec::new();
        if is_sure {
            let mut visited = Visited::default();
            let none = |_: usize, _: N<'a>| false;
            self.scanner
                .step((self.at, name), &none, &mut visited, &mut found);
        }
        match found.iter().any(|at| is_it(*at)) {
            false => Does::Unknown,
            true => Does::Own(found.into_iter().map(|at| self.owned(at)).collect()),
        }
    }

    fn owned(&self, (file, node): At<'a>) -> Owned<'a> {
        Owned {
            at: (file, node),
            lines: (
                self.scanner.name(file).to_string(),
                node.first_line(),
                node.last_line(),
            ),
            is_async: is_async(node),
        }
    }

    fn rust_macro(&mut self, node: N<'a>) {
        let Some(of) = node.field("macro") else {
            return self.other(node);
        };
        let name = of.text();
        let last = last_part(&name, "::").to_string();
        let path = self.full(&name).unwrap_or_default();
        let is_own = self.own.has(&format!("{last}!"));
        let is_log = path
            .split_once("::")
            .is_some_and(|(of, _)| ["log", "tracing"].contains(&of) && LOGS.contains(&&*last));
        let is_std = |path: &str| {
            let of = path.split_once("::").map_or("std", |(of, _)| of);
            let is_write = ["write", "writeln"].contains(&&*last) && self.writes_a_text(node);
            ["anyhow", "core", "std"].contains(&of)
                && (is_write || last == "format_args" || MACROS.contains(&&*last))
        };
        let call = format!("{name}!");
        let is_known = is_literal(&last) || is_log || is_std(&path) || self.own.is_value(&call);
        if let Some(code) = self.schemas.get(&(self.at, node.node.id())) {
            let code: Vec<_> = code.iter().map(|at| self.owned(*at)).collect();
            if !code.is_empty() {
                let at = of.field("name").unwrap_or(of);
                self.add(at, call, true, lines_of(code));
            }
        } else if is_own || !is_known {
            let at = of.field("name").unwrap_or(of);
            self.add(at, call, true, vec![]);
        } else if is_log {
            let at = of.field("name").unwrap_or(of);
            match self.logs {
                logs::Logs::Code(code) if code.is_empty() => {}
                logs::Logs::Code(code) => {
                    let code = code.iter().map(|at| self.owned(*at)).collect();
                    self.add(at, call, false, lines_of(code));
                }
                logs::Logs::Unknown => self.add(at, call, false, vec![]),
            }
        }
        for list in node.walk().filter(|n| n.is(&["token_tree"])) {
            let tokens = list.children();
            for call in calls_in(list) {
                let at = |n: &N| range(*n).start == call.place.start;
                let at = tokens
                    .iter()
                    .position(at)
                    .filter(|_| call.name.starts_with('.'));
                let is_value = at.is_some_and(|at| self.is_value_token(&tokens, at))
                    || [".context", ".kind"].contains(&call.name.as_str())
                        && !self.own.has(call.name.trim_start_matches('.'))
                    || at.is_none() && self.is_value_path(&call.name);
                if !is_value && !self.own.is_value(&call.name) {
                    let (line, column) = call.place.start;
                    let token = tokens.iter().find(|n| range(**n).start == call.place.start);
                    let own = token.filter(|token| {
                        !call.name.contains([':', '.', '!']) && !self.scanner.is_local(**token)
                    });
                    let own = own.map(|token| {
                        self.own_of(*token, self.is_own_path(*token), |at| self.is_in(at, None))
                    });
                    let own = match own {
                        Some(Does::Own(of)) => lines_of(of),
                        _ => at.map_or(vec![], |at| self.own_of_token(&tokens, at)),
                    };
                    self.out.push(Risk {
                        line,
                        column,
                        what: call.name,
                        is_call: true,
                        own,
                        is_operation: false,
                        typed: None,
                    });
                }
            }
            for token in list.children() {
                let word = token.text();
                if ["await", "for", "yield"].contains(&word.as_str()) {
                    self.add(token, format!("`{word}`"), word == "await", vec![]);
                }
            }
        }
    }

    fn javascript(&mut self, node: N<'a>) {
        match node.kind() {
            "call_expression" | "new_expression" => {
                let (name, at) = js_name(node);
                match self.js_call(node) {
                    Does::Value | Does::Itself => {}
                    Does::Operation => self.add_operation(at, name),
                    Does::Own(of) => self.add(at, name, true, lines_of(of)),
                    Does::Unknown => self.add(at, name, true, vec![]),
                }
            }
            "await_expression" => {
                let of = match is_awaited_call(node) {
                    true => node.parent(),
                    false => node.named_without(NO_CODE).first().copied(),
                };
                let of = of.map(without_js_types);
                if !of.is_some_and(|of| self.is_made_here(of)) {
                    self.add(node, format!("`{}`", one_line(node)), true, vec![]);
                    self.on_later_lines(node, of);
                }
            }
            // The caller of an `async` function waits for what it returns.
            "return_statement" => {
                let value = node.named_without(NO_CODE).first().copied();
                if value.is_some_and(|value| !self.kept(value).is_empty()) && in_async(node) {
                    self.other(node);
                    self.on_later_lines(node, value);
                }
            }
            "identifier"
            | "member_expression"
            | "shorthand_property_identifier"
            | "subscript_expression"
                if self.js_gives_on(node) =>
            {
                self.other(node);
            }
            // The end of the block runs code of the value: `using file = open()`.
            "expression_statement" if is_using(node) => self.other(node),
            "for_in_statement" => {
                let is_in = text(node.field("operator")) == "in";
                let waits = node.children().iter().any(|n| n.is(&["await"]));
                let of = node.field("right");
                if waits || !is_in && !of.is_some_and(|n| self.is_array(n)) {
                    self.other(node);
                    self.on_later_lines(node, of);
                }
            }
            "spread_element" => {
                let of = node.named_without(NO_CODE).first().copied();
                let in_object = node.parent().is_some_and(|n| n.is(&["object"]));
                if !in_object && !of.is_some_and(|of| self.is_array(of)) {
                    self.other(node);
                }
            }
            "arrow_function" if in_async_itself(node) => {
                let body = node.field("body").map(without_js_types);
                if let Some(body) = body.filter(|body| !self.kept(*body).is_empty()) {
                    self.other(body);
                    self.on_later_lines(body, Some(body));
                }
            }
            "array_pattern" => {
                let of = node.parent().filter(|n| n.is(&["variable_declarator"]));
                let value = of.and_then(|n| n.field("value"));
                if !value.is_some_and(|value| self.is_array(value)) {
                    self.other(node);
                }
            }
            _ if node.is(JAVASCRIPT) => {}
            _ => self.other(node),
        }
    }

    /// An array of the file: `[a, b]`, or the name of a constant one.
    fn is_array(&self, node: N<'a>) -> bool {
        node.is(&["array"]) || node.is(&["identifier"]) && self.arrays.contains(&node.text())
    }

    /// No code of the worker gives another thing the name.
    fn is_global(&self, name: &str) -> bool {
        !(self.bound.contains(name)
            || self.arrays.contains(name)
            || self.uses.0.contains_key(name)
            || self.changed.contains(name))
    }

    fn js_call(&self, node: N<'a>) -> Does<'a> {
        let id = node.node.id();
        let field = match node.is(&["new_expression"]) {
            true => "constructor",
            false => "function",
        };
        let of = node.field(field).map(|of| match is_awaited_call(of) {
            true => of.named_without(NO_CODE).first().copied().unwrap_or(of),
            false => of,
        });
        let Some(of) = of.map(without_js_types) else {
            return Does::Unknown;
        };

        if of.is(&["member_expression"]) {
            let method = text(of.field("property"));
            let value = of.field("object").map(without_js_types);
            let is_console = value.is_some_and(|value| value.text() == "console");
            if self.own.is_js_value(&format!(".{method}"))
                || is_console && self.is_global("console")
                || self.is_sdk_action(value, &method)
            {
                return Does::Value;
            }
        }
        if self.is_node_file(of) && self.typed.contains(&id) {
            return Does::Operation;
        }
        if !of.is(&["identifier"]) {
            return Does::Unknown;
        }
        let name = of.text();
        if self.is_wait(node, &name) {
            return Does::Itself;
        }
        let is_used = |of: &dyn Fn(&str) -> bool| {
            self.uses.get(&name).is_some_and(of) && !self.bound.contains(&name)
        };
        if is_used(&|path| path == "node:timers/promises setTimeout") {
            return Does::Itself;
        }
        let is_error = JS_ERRORS.contains(&name.as_str()) && self.is_global(&name);
        if is_error || self.own.is_js_value(&name) {
            return Does::Value;
        }
        if node.is(&["new_expression"]) {
            return Does::Unknown;
        }
        if let Some(&function) = self.fixed.get(&name) {
            return Does::Own(vec![self.owned((self.at, function))]);
        }
        match self.exported(&name).filter(|_| !self.bound.contains(&name)) {
            Some(at) => Does::Own(vec![self.owned(at)]),
            None => Does::Unknown,
        }
    }

    /// `TriggerAction.Enqueue({ queue: 'jobs' })` of the SDK only makes a value.
    fn is_sdk_action(&self, of: Option<N<'a>>, method: &str) -> bool {
        let path = of.and_then(|of| match of.kind() {
            "member_expression" => {
                let from = self.path_of(of.field("object").map(without_js_types)?)?;
                let from = from.strip_suffix(" *")?.to_string();
                Some(format!("{from} {}", text(of.field("property"))))
            }
            _ => self.path_of(of),
        });
        let action = path
            .as_deref()
            .and_then(|path| path.strip_prefix("iii-sdk "));
        action.is_some_and(|of| ["CallAction", "TriggerAction"].contains(&of))
            && ["Enqueue", "Void"].contains(&method)
            && !self.changed.contains(method)
    }

    /// The function of another file of the worker that the import `name` is.
    fn exported(&self, name: &str) -> Option<At<'a>> {
        let (module, name) = self.uses.get(name)?.split_once(' ')?;
        if !module.starts_with("./") && !module.starts_with("../") {
            return None;
        }
        let without = |path: &str| match path.rsplit_once('.') {
            Some((of, "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts")) => {
                of.to_string()
            }
            _ => path.to_string(),
        };
        let here = self.scanner.name(self.at);
        let mut path: Vec<&str> = here.split('/').collect();
        path.pop();
        for part in module.split('/') {
            match part {
                "." => {}
                ".." => drop(path.pop()?),
                part => path.push(part),
            }
        }
        let path = without(&path.join("/"));
        let index = format!("{path}/index");
        let mut files = (0..self.scanner.roots.len()).filter(|at| {
            let name = without(self.scanner.name(*at));
            self.scanner.langs[*at] == Lang::JavaScript && (name == path || name == index)
        });
        let (Some(at), None) = (files.next(), files.next()) else {
            return None;
        };
        let function = *fixed_names(self.scanner.roots[at]).get(name)?;
        // `export { drop as name }`, `export * from 'lib'`.
        let is_other = |node: N| match node.kind() {
            "export_specifier" => {
                let alias = node.field("alias").or(node.field("name"));
                alias.is_some_and(|alias| alias.text() == name) && node.field("alias").is_some()
            }
            "export_statement" => node.field("source").is_some(),
            _ => false,
        };
        let is_exported = |node: N| match node.kind() {
            "export_statement" => {
                let of = node.field("declaration");
                of.is_some_and(|of| {
                    of.node.byte_range().start <= function.node.start_byte()
                        && of.node.end_byte() >= function.node.end_byte()
                })
            }
            "export_specifier" => text(node.field("name")) == name,
            _ => false,
        };
        let nodes = || self.scanner.roots[at].walk();
        (nodes().any(is_exported) && !nodes().any(is_other)).then_some((at, function))
    }

    /// `new Promise((done) => setTimeout(done, 50))`, or the `setTimeout` in it.
    fn is_wait(&self, node: N<'a>, name: &str) -> bool {
        let promise = match name {
            "Promise" => Some(node),
            "setTimeout" => {
                let mut up = node.parent();
                while let Some(n) = up.filter(|n| !n.is(&["new_expression", "program"])) {
                    up = n.parent();
                }
                up
            }
            _ => None,
        };
        let waits = || {
            let promise = promise.filter(|n| text(n.field("constructor")) == "Promise")?;
            let given = promise.field("arguments")?.named_without(NO_CODE);
            let [function] = given[..] else { return None };
            let parameter = function.field("parameter").or_else(|| {
                let all = function.field("parameters")?.named_without(NO_CODE);
                let [one] = all[..] else { return None };
                one.field("pattern").or(Some(one))
            })?;
            let mut body = function.field("body")?;
            while body.is(&["statement_block", "expression_statement"]) {
                let inside = body.named_without(NO_CODE);
                let [one] = inside[..] else { return None };
                body = one;
            }
            let arguments = body.field("arguments")?.named_without(NO_CODE);
            let is_it = text(body.field("function")) == "setTimeout"
                && arguments.first()?.text() == parameter.text()
                && arguments.len() <= 2;
            Some(is_it && (name == "Promise" || body.same(node)))
        };
        self.is_global("Promise") && self.is_global("setTimeout") && waits() == Some(true)
    }

    /// `unlink` of `node:fs/promises`, `fs.unlinkSync` of `node:fs`.
    fn is_node_file(&self, of: N<'a>) -> bool {
        let path = match of.kind() {
            "identifier" => self.path_of(of),
            "member_expression" => {
                let property = text(of.field("property"));
                let object = of.field("object").map(without_js_types);
                object.and_then(|object| match object.kind() {
                    "identifier" => Some(format!("{}.{property}", self.path_of(object)?)),
                    "member_expression" => {
                        let from = self.path_of(object.field("object")?)?;
                        let part = text(object.field("property"));
                        Some(format!("{from}.{part}.{property}"))
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        let Some(path) = path else { return false };
        let path = path.replace(" *.", " ").replace(" default.", " ");
        let path = path.strip_prefix("node:").unwrap_or(&path);
        let Some((module, name)) = path.split_once(' ') else {
            return false;
        };
        match (
            module,
            name.strip_prefix("promises."),
            name.strip_suffix("Sync"),
        ) {
            ("fs/promises", None, None) => NODE_FILES.contains(&name),
            ("fs", Some(name), None) => NODE_FILES.contains(&name),
            ("fs", None, Some(name)) => NODE_FILES.contains(&name),
            _ => false,
        }
    }

    fn path_of(&self, name: N<'a>) -> Option<String> {
        let name = name.is(&["identifier"]).then(|| name.text())?;
        let path = self.uses.get(&name)?;
        (!self.bound.contains(&name)).then(|| path.to_string())
    }

    fn python(&mut self, node: N<'a>, under: &mut Vec<N<'a>>) {
        let is_value = node.is(&["attribute", "identifier", "subscript"]);
        if is_value && self.python_gives_on(node) {
            self.other(node);
        }
        // coverage.py has a count of its own for each line of these.
        if node.is(&["await", "for_statement"]) {
            let of = node.field("right");
            let of = of.or(node.named_without(NO_CODE).first().copied());
            self.on_later_lines(node, of);
        }
        let is_known = match node.kind() {
            "assignment" => (node.field("left")).is_some_and(|to| to.is(&["identifier"])),
            "call" => {
                let of = node.field("function");
                let is_raise = node.parent().is_some_and(|n| n.is(&["raise_statement"]));
                let is_error = of.is_some_and(|of| {
                    let name = of.text();
                    let is_error = PYTHON_ERRORS.contains(&name.as_str());
                    is_error && !["*", &name].iter().any(|name| self.bound.contains(*name))
                });
                if is_raise && is_error {
                    let given = node.field("arguments").map(|n| n.named_without(NO_CODE));
                    *under = given.unwrap_or_default();
                }
                is_raise && is_error
            }
            // `x in rows` can ask a server for the rows.
            "comparison_operator" => {
                let is_in = node.children().iter().any(|n| n.is(&["in", "not in"]));
                let of = node.named_without(NO_CODE).last().copied();
                let literal = ["dictionary", "list", "set", "string", "tuple"];
                !is_in || of.is_some_and(|of| of.is(&literal))
            }
            _ => node.is(PYTHON),
        };
        if !is_known {
            self.other(node);
        }
    }

    fn go(&mut self, node: N<'a>, under: &mut Vec<N<'a>>) {
        let is_known = match node.kind() {
            "assignment_statement" | "short_var_declaration" => {
                let to = node.field("left").map(N::named).unwrap_or_default();
                to.iter().all(|n| n.is(&["identifier", "blank_identifier"]))
            }
            "unary_expression" => text(node.field("operator")) != "<-",
            "call_expression" => {
                let of = text(node.field("function"));
                let package = of.split('.').next().unwrap_or_default();
                let path = self.uses.get(package).map(|path| {
                    format!("{path}.{}", of.split_once('.').map_or("", |(_, name)| name))
                });
                let is_error = ["fmt.Errorf", "errors.New"];
                let is_error = path.is_some_and(|path| is_error.contains(&path.as_str()));
                if is_error && !self.bound.contains(package) {
                    let given = node.field("arguments").map(|n| n.named_without(NO_CODE));
                    *under = given.unwrap_or_default();
                    true
                } else {
                    false
                }
            }
            _ => node.is(GO),
        };
        if !is_known {
            self.other(node);
        }
    }
}

/// The exceptions of Python itself.
const PYTHON_ERRORS: [&str; 30] = [
    "ArithmeticError",
    "AssertionError",
    "AttributeError",
    "BlockingIOError",
    "BrokenPipeError",
    "BufferError",
    "ConnectionAbortedError",
    "ConnectionError",
    "ConnectionRefusedError",
    "ConnectionResetError",
    "EOFError",
    "Exception",
    "FileExistsError",
    "FileNotFoundError",
    "IOError",
    "IndexError",
    "InterruptedError",
    "IsADirectoryError",
    "KeyError",
    "LookupError",
    "NotADirectoryError",
    "NotImplementedError",
    "OSError",
    "OverflowError",
    "PermissionError",
    "RuntimeError",
    "TimeoutError",
    "TypeError",
    "ValueError",
    "ZeroDivisionError",
];

fn lines_of(of: Vec<Owned>) -> Vec<(String, usize, usize)> {
    of.into_iter().map(|one| one.lines).collect()
}

fn starts_upper(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

fn is_async(node: N) -> bool {
    node.children().iter().any(|child| {
        child.is(&["async"]) || child.is(&["function_modifiers"]) && child.text().contains("async")
    })
}

fn one_line(node: N) -> String {
    let text = node.text();
    let words: Vec<&str> = text.split_whitespace().collect();
    let line = words.join(" ");
    match line.char_indices().nth(40) {
        Some((end, _)) => format!("{}..", &line[..end]),
        None => line,
    }
}

/// The statement of Python that the node is in, or the clause of one: `elif save():`.
fn statement_of(node: N) -> N {
    let mut at = node;
    while !at.kind().ends_with("_statement") && !at.kind().ends_with("_clause") {
        let Some(up) = at.parent() else { break };
        at = up;
    }
    at
}

/// The `mod` around the node, or the file.
fn module_of(node: N) -> N {
    let mut at = node;
    while let Some(up) = at.parent() {
        at = up;
        if at.is(&["mod_item"]) {
            break;
        }
    }
    at
}

/// The type of the `impl` around the node, with no path and no types: `Store`. For a `trait`, its
/// name.
fn impl_of(node: N) -> Option<String> {
    let mut at = node.parent()?;
    while !at.is(&["impl_item", "trait_item", "mod_item"]) {
        at = at.parent()?;
    }
    let of = match at.kind() {
        "impl_item" => at.field("type")?,
        "trait_item" => at.field("name")?,
        _ => return None,
    };
    let of = of.text();
    let name = of.split('<').next().unwrap_or_default();
    Some(last_part(name, "::").trim().to_string())
}

/// Not a method, or an item of a function.
fn is_right_in(item: N, module: N) -> bool {
    let up = item.parent();
    let up = match up.filter(|n| n.is(&["declaration_list"])) {
        Some(list) => list.parent(),
        None => up,
    };
    up.is_some_and(|up| up.same(module))
}

/// `x` of `x.fx::<T>()`.
fn marked_value(call: N) -> Option<N> {
    call.field("function")?.field("function")?.field("value")
}

/// The nodes of the mark, of the call that the effect type is on, and of the ones before it in its chain.
fn chain_of(lang: Lang, marked: N) -> Vec<usize> {
    let mut out = Vec::new();
    // `fx[T](value)`, `fx.Do[T](value)`.
    let mut is_mark = matches!(lang, Lang::Go | Lang::Python);
    let mut at = Some(marked);
    while let Some(node) = at {
        out.push(node.node.id());
        let of = node.field("function").or(node.field("constructor"));
        at = if is_mark {
            is_mark = false;
            let of = of.or(node.field("type"));
            out.extend(of.into_iter().flat_map(N::walk).map(|n| n.node.id()));
            let given = node.field("arguments").map(|n| n.named_without(NO_CODE));
            given.map_or(node.field("operand"), |given| given.first().copied())
        } else if let Some(of) = of {
            // `.json::<T>()`
            let of = match of.is(&["generic_function"]) {
                true => of.field("function").unwrap_or(of),
                false => of,
            };
            let name = ["attribute", "field", "name", "property"];
            let name = name.iter().find_map(|name| of.field(name));
            out.extend([Some(of), name].into_iter().flatten().map(|n| n.node.id()));
            let before = ["object", "operand", "value"];
            before.iter().find_map(|name| of.field(name))
        } else if node.is(&[
            "as_expression",
            "await",
            "await_expression",
            "non_null_expression",
            "parenthesized_expression",
            "satisfies_expression",
            "try_expression",
        ]) {
            node.named_without(NO_CODE).first().copied()
        } else {
            None
        };
    }
    out
}

/// The call that an effect type is on: `remove_file(p)` of `remove_file(p).await?.fx::<T>()`.
fn call_of(marked: N) -> Option<N> {
    let mut at = marked;
    loop {
        at = match at.kind() {
            "await_expression"
            | "parenthesized_expression"
            | "try_expression"
            | "satisfies_expression"
            | "as_expression"
            | "non_null_expression" => *at.named_without(NO_CODE).first()?,
            "call_expression" => {
                let of = at.field("function")?;
                let is_mark = of.is(&["generic_function"])
                    && (of.field("function")).is_some_and(|of| text(of.field("field")) == "fx");
                if !is_mark {
                    return Some(at);
                }
                marked_value(at)?
            }
            _ => return None,
        };
    }
}

fn rust_uses(node: N, before: &str, out: &mut Uses) {
    let join = |path: &str| match before {
        "" => path.trim_start_matches("::").to_string(),
        before => format!("{before}::{path}"),
    };
    match node.kind() {
        "use_as_clause" => out.add(text(node.field("alias")), join(&text(node.field("path")))),
        "scoped_use_list" => {
            let path = match node.field("path") {
                Some(path) => join(&path.text()),
                None => before.to_string(),
            };
            if let Some(list) = node.field("list") {
                rust_uses(list, &path, out);
            }
        }
        "use_list" => node
            .named()
            .into_iter()
            .for_each(|n| rust_uses(n, before, out)),
        "self" => out.add(last_part(before, "::").to_string(), before.to_string()),
        "use_wildcard" => out.add("*".into(), join(&node.text())),
        "identifier" | "scoped_identifier" => {
            let path = node.text();
            out.add(last_part(&path, "::").to_string(), join(&path));
        }
        _ => {}
    }
}

/// The names of the imports, each as `module name`: `node:fs/promises unlink`, `node:fs *`.
fn js_uses(root: N, out: &mut Uses) {
    for node in root
        .named()
        .into_iter()
        .filter(|n| n.is(&["import_statement"]))
    {
        let Some(module) = crate::tree::unquote(node.field("source")) else {
            continue;
        };
        let mut add = |name: String, of: &str| out.add(name, format!("{module} {of}"));
        for one in node.walk() {
            match one.kind() {
                "import_specifier" => {
                    let name = text(one.field("name"));
                    let alias = one.field("alias").map_or(name.clone(), N::text);
                    add(alias, &name);
                }
                "namespace_import" => {
                    if let Some(name) = one.named().first() {
                        add(name.text(), "*");
                    }
                }
                "import_clause" => {
                    for name in one.named().iter().filter(|n| n.is(&["identifier"])) {
                        add(name.text(), "default");
                    }
                }
                _ => {}
            }
        }
    }
}

/// The names that the node gives to something, but not the ones of an import.
fn js_bound(node: N, out: &mut HashSet<String>) {
    let of = match node.kind() {
        "variable_declarator" | "function_declaration" | "class_declaration" => node.field("name"),
        "assignment_expression" | "for_in_statement" => node.field("left"),
        "arrow_function" | "catch_clause" => node.field("parameter"),
        "formal_parameters" => Some(node),
        _ => None,
    };
    let names = ["identifier", "shorthand_property_identifier_pattern"];
    let of = of.filter(|of| !of.is(&["member_expression", "subscript_expression"]));
    let of = of.into_iter().flat_map(N::walk).filter(|n| n.is(&names));
    out.extend(of.map(N::text));
}

/// With `*` for `from store import *`.
fn python_bound(node: N, out: &mut HashSet<String>) {
    let of = match node.kind() {
        "import_statement"
        | "import_from_statement"
        | "parameters"
        | "lambda_parameters"
        | "global_statement"
        | "as_pattern_target"
        | "case_pattern" => Some(node),
        "class_definition" | "function_definition" | "named_expression" => node.field("name"),
        "assignment" | "for_statement" | "for_in_clause" => node.field("left"),
        _ => None,
    };
    let of = of.into_iter().flat_map(N::walk);
    let of = of.filter(|n| n.is(&["identifier", "wildcard_import"]));
    out.extend(of.map(N::text));
}

/// The path of each name of an `import`: `datetime.datetime` for `from datetime import datetime`.
pub(super) fn python_uses(root: N, out: &mut Uses) {
    for node in root.walk() {
        let module = match node.kind() {
            "import_statement" => String::new(),
            "import_from_statement" => format!("{}.", text(node.field("module_name"))),
            _ => continue,
        };
        for one in node.fields("name") {
            let path = one.field("name").unwrap_or(one).text();
            let name = one.field("alias").map(N::text);
            // `import os.path` gives the name `os`.
            let first = path.split('.').next().unwrap_or_default().to_string();
            let full = match name.is_none() && module.is_empty() {
                true => first.clone(),
                false => format!("{module}{path}"),
            };
            out.add(name.unwrap_or(first), full);
        }
    }
}

fn go_bound(node: N, out: &mut HashSet<String>) {
    let of = match node.kind() {
        "short_var_declaration" | "range_clause" => {
            node.field("left").map(N::named).unwrap_or_default()
        }
        "var_spec" | "const_spec" | "parameter_declaration" | "function_declaration" => {
            node.fields("name")
        }
        _ => vec![],
    };
    out.extend(of.into_iter().map(N::text));
}

pub(super) fn go_uses(root: N, out: &mut Uses) {
    for node in root.walk().filter(|n| n.is(&["import_spec"])) {
        if let Some(path) = crate::tree::unquote(node.field("path")) {
            let last = last_part(&path, "/").to_string();
            out.add(node.field("name").map_or(last, N::text), path);
        }
    }
}

/// The expression of `x!`, `(x)` and `x as T`.
fn without_js_types(mut node: N) -> N {
    let around = [
        "as_expression",
        "non_null_expression",
        "parenthesized_expression",
        "satisfies_expression",
    ];
    while node.is(&around) {
        let Some(inner) = node.named_without(NO_CODE).first().copied() else {
            break;
        };
        node = inner;
    }
    node
}

/// The grammar reads `await save<T>(x)` as `(await save<T>)(x)`: whether `node` is such an `await`.
fn is_awaited_call(node: N) -> bool {
    let call = node.parent().and_then(|up| up.field("function"));
    node.is(&["await_expression"]) && call.is_some_and(|of| of.same(node))
}

/// `node` is such a call, or one after it in its chain: the `await` of `await save<T>(x).catch(..)` is of
/// the whole chain. Not `(await save<T>(x)).pipe(y)`.
fn is_in_awaited_call(node: N) -> bool {
    let mut at = Some(node);
    while let Some(of) = at.filter(|of| !is_awaited_call(*of)) {
        at = of.field("function").or(of.field("object"));
    }
    at.is_some()
}

/// The name of a call, and the place of its last part, as in [`crate::calls`].
fn js_name(node: N) -> (String, N) {
    let of = node.field("function").or(node.field("constructor"));
    let mut of = of.unwrap_or(node);
    // See [`is_awaited_call`].
    while of.is(&["await_expression", "non_null_expression"])
        && let Some(inner) = of.named_without(&["comment"]).first()
    {
        of = *inner;
    }
    match of
        .field("property")
        .filter(|_| of.is(&["member_expression"]))
    {
        Some(name) => (format!(".{}", name.text()), name),
        None => (short(of), of),
    }
}

fn in_async_itself(function: N) -> bool {
    function.children().iter().any(|n| n.is(&["async"]))
}

/// The node leaves each block around it that starts at this byte or later: a `break` or a `continue`
/// only the ones in its loop. In Go they run no `defer`.
fn leaves(node: N, lang: Lang) -> Option<usize> {
    let kinds = [
        "raise_statement",
        "return_expression",
        "return_statement",
        "throw_statement",
        "try_expression",
    ];
    let is_break = node.is(&["break_expression", "break_statement"]);
    if is_break || node.is(&["continue_expression", "continue_statement"]) {
        let is_label = |n: &N| n.is(&["label", "statement_identifier"]);
        if lang == Lang::Go || node.children().iter().any(is_label) {
            return (lang != Lang::Go).then_some(0);
        }
        let loops = [
            "do_statement",
            "for_expression",
            "for_in_statement",
            "for_statement",
            "loop_expression",
            "while_expression",
            "while_statement",
        ];
        let mut up = node.parent()?;
        while !up.is(&loops) && !(is_break && up.is(&["switch_statement"])) {
            up = up.parent()?;
        }
        return Some(up.start());
    }
    let name = || text(node.field("macro"));
    let is_macro = || ["bail", "ensure"].contains(&last_part(&name(), "::"));
    (node.is(&kinds) || node.is(&["macro_invocation"]) && is_macro()).then_some(0)
}

/// The names in a call that gives a transaction or a temporary file.
const GUARDS: [&str; 13] = [
    "NamedTempFile",
    "TempDir",
    "begin",
    "begin_transaction",
    "begin_with",
    "build_transaction",
    "savepoint",
    "scopeguard",
    "tempdir",
    "tempfile",
    "transaction",
    "transaction_with_behavior",
    "unchecked_transaction",
];

/// Go: how the name of a method starts that ends a value. The second call does nothing.
const ENDS: [&str; 7] = [
    "Abort", "Close", "Discard", "End", "Finish", "Flush", "Rollback",
];

/// Go: a writer or a handler that keeps nothing.
const NO_ENDS: [&str; 3] = ["io.Discard", "ioutil.Discard", "slog.DiscardHandler"];

/// `Close`, `EndSession`. Not `Closed`, `Endpoints`.
fn is_end(name: &str) -> bool {
    let is_word = |rest: &str| !rest.starts_with(|c: char| c.is_ascii_lowercase());
    let rest = |end: &&str| name.strip_prefix(end);
    ENDS.iter().filter_map(rest).any(is_word)
}

const GUARD_TYPES: [&str; 5] = [
    "NamedTempFile",
    "Savepoint",
    "ScopeGuard",
    "TempDir",
    "Transaction",
];

/// `using file = open()`, `await using ..`. The grammar of TypeScript has no node for it: it reads
/// `using`, and then `file = open()`.
fn is_using(node: N) -> bool {
    let text = node.text();
    let first = text.trim_start_matches("await ").split_whitespace().next();
    let first = first.map(|word| word.trim_end_matches(';'));
    node.is(&["using_declaration"]) || node.is(&["expression_statement"]) && first == Some("using")
}

/// See [`File::guarded`]. For Rust and Go, see [`File::guarded_by`].
fn guarded(lang: Lang, node: N) -> Option<(usize, usize)> {
    match (lang, node.kind()) {
        (Lang::JavaScript, _) if is_using(node) => Some((node.end(), node.parent()?.end())),
        (Lang::Python, "with_statement") => Some((node.start(), node.end())),
        _ => None,
    }
}

/// Go: `cancel` of `ctx, cancel := context.WithTimeout(..)`, and of nothing else in the function.
fn ends_context(name: &str, function: N) -> bool {
    let gives = |of: N| {
        let left = text(of.field("left"));
        let is_in = |all: Vec<N>| all.iter().any(|one| one.text() == name);
        match of.kind() {
            "assignment_statement"
            | "range_clause"
            | "receive_statement"
            | "short_var_declaration" => {
                let is_last = last_part(&left, ",").trim() == name;
                let of_context = text(of.field("right")).starts_with("context.With");
                let is_one = left.split(',').any(|one| one.trim() == name);
                is_one.then_some(is_last && of_context)
            }
            "parameter_declaration" | "var_spec" => is_in(of.fields("name")).then_some(false),
            _ => None,
        }
    };
    let all: Vec<bool> = function.walk().filter_map(gives).collect();
    !all.is_empty() && !all.contains(&false)
}

/// Go: a `Body` of the worker itself, and its `Close` can write.
fn is_own_body(node: N) -> bool {
    if !node.is(&["field_declaration", "var_spec"]) {
        return false;
    }
    let of = node.field("type");
    let names = node.fields("name");
    if names.is_empty() {
        return last_part(&text(of), ".") == "Body";
    }
    let read = [
        "any",
        "io.ReadCloser",
        "io.Reader",
        "json.RawMessage",
        "string",
    ];
    let is_read =
        |of: N| of.is(&["array_type", "map_type", "slice_type"]) || read.contains(&&*of.text());
    names.iter().any(|name| name.text() == "Body") && !of.is_some_and(is_read)
}

fn in_unsafe(node: N) -> bool {
    let mut up = node.parent();
    while let Some(of) = up {
        match of.kind() {
            "unsafe_block" => return true,
            "function_item" => {
                let of = of.children();
                let of = of.iter().filter(|n| n.is(&["function_modifiers"]));
                return of.into_iter().any(|n| n.text().contains("unsafe"));
            }
            _ => up = of.parent(),
        }
    }
    false
}

/// The function of JavaScript or Python that the node is in.
fn function_around(node: N) -> Option<N> {
    let kinds = [
        "arrow_function",
        "function_declaration",
        "function_definition",
        "function_expression",
        "generator_function",
        "generator_function_declaration",
        "method_definition",
    ];
    let mut up = node.parent();
    while let Some(of) = up.filter(|of| !of.is(&kinds)) {
        up = of.parent();
    }
    up
}

fn in_async(node: N) -> bool {
    function_around(node).is_some_and(in_async_itself)
}
