// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The calls of code that is not of the worker, and that can act outside of it.
//!
//! ```text
//! rows = client.query(sql)                 the library can do another thing for another input
//! ok = is_new and stripe.charge(order)     and the line ran, also when `charge` did not
//! ```
//!
//! A case that runs each line of a function says nothing of the lines of a library, and the coverage of
//! Go and Python counts lines, not calls. So the check needs the two: the calls of other code, and the
//! ones that a condition on their own line can skip.
//!
//! For Rust and JavaScript they are the calls in [`risks`](super::risks), and their coverage says which
//! ones ran. For Go and Python, a call is not here when it only makes a value: a function of the
//! language, of a package of the lists below, or a method of a text, a list or a map.

use std::collections::HashSet;

use super::Scanner;
use super::risks::{Uses, go_uses, python_uses};
use crate::counts::range;
use crate::lang::Lang;
use crate::tree::{N, text, within};
use crate::{Outside, Outsides, Risks};

/// The functions of Python that only make a value, or write to the log of the process.
const PYTHON: &[&str] = &[
    "abs",
    "all",
    "any",
    "ascii",
    "bin",
    "bool",
    "bytearray",
    "bytes",
    "callable",
    "cast",
    "chr",
    "classmethod",
    "complex",
    "dict",
    "dir",
    "divmod",
    "enumerate",
    "filter",
    "float",
    "format",
    "frozenset",
    "getattr",
    "hasattr",
    "hash",
    "hex",
    "id",
    "int",
    "isinstance",
    "issubclass",
    "iter",
    "len",
    "list",
    "map",
    "max",
    "min",
    "next",
    "object",
    "oct",
    "ord",
    "pow",
    "print",
    "property",
    "range",
    "repr",
    "reversed",
    "round",
    "set",
    "setattr",
    "slice",
    "sorted",
    "staticmethod",
    "str",
    "sum",
    "super",
    "tuple",
    "type",
    "vars",
    "zip",
];
/// The modules of Python whose functions only make a value, write a log, or wait.
const PYTHON_MODULES: &[&str] = &[
    "abc",
    "asyncio",
    "base64",
    "bisect",
    "calendar",
    "cmath",
    "collections",
    "contextvars",
    "copy",
    "dataclasses",
    "datetime",
    "decimal",
    "difflib",
    "enum",
    "fractions",
    "functools",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "inspect",
    "itertools",
    "json",
    "logging",
    "math",
    "operator",
    "pathlib",
    "random",
    "re",
    "secrets",
    "statistics",
    "string",
    "struct",
    "textwrap",
    "time",
    "traceback",
    "types",
    "typing",
    "typing_extensions",
    "unicodedata",
    "uuid",
    "zlib",
    "zoneinfo",
    "os.path",
    "urllib.parse",
    "email.utils",
];
/// The packages of Go whose functions only make a value, write a log, or wait.
const GO_PACKAGES: &[&str] = &[
    "bytes",
    "cmp",
    "context",
    "crypto/hmac",
    "crypto/md5",
    "crypto/sha1",
    "crypto/sha256",
    "crypto/sha512",
    "crypto/rand",
    "crypto/subtle",
    "encoding/base64",
    "encoding/binary",
    "encoding/hex",
    "encoding/json",
    "errors",
    "fmt",
    "hash",
    "html",
    "iter",
    "log",
    "log/slog",
    "maps",
    "math",
    "math/big",
    "math/bits",
    "math/rand",
    "math/rand/v2",
    "net/url",
    "path",
    "path/filepath",
    "reflect",
    "regexp",
    "runtime",
    "slices",
    "sort",
    "strconv",
    "strings",
    "sync",
    "sync/atomic",
    "time",
    "unicode",
    "unicode/utf16",
    "unicode/utf8",
];
/// Functions of these packages that do act.
const GO_ACTS: &[&str] = &[
    "path/filepath.Glob",
    "path/filepath.Walk",
    "path/filepath.WalkDir",
    "path/filepath.EvalSymlinks",
    "fmt.Fprint",
    "fmt.Fprintf",
    "fmt.Fprintln",
];
/// What the language of Go has itself.
const GO: &[&str] = &[
    "any", "append", "bool", "byte", "cap", "clear", "close", "complex", "copy", "delete", "error",
    "float32", "float64", "imag", "int", "int16", "int32", "int64", "int8", "len", "make", "max",
    "min", "new", "panic", "print", "println", "real", "recover", "rune", "string", "uint",
    "uint16", "uint32", "uint64", "uint8", "uintptr",
];
/// The methods of a text, a list, a map, a time, a lock and an error. On a name of the whole module, as
/// `client.get(url)`, they can be the ones of a client.
const METHODS: &[&str] = &[
    // Python
    "append",
    "capitalize",
    "casefold",
    "center",
    "clear",
    "copy",
    "count",
    "decode",
    "digest",
    "difference",
    "discard",
    "encode",
    "end",
    "endswith",
    "expandtabs",
    "extend",
    "find",
    "findall",
    "finditer",
    "format",
    "format_map",
    "fullmatch",
    "get",
    "group",
    "groupdict",
    "groups",
    "hexdigest",
    "index",
    "insert",
    "intersection",
    "isalnum",
    "isalpha",
    "isascii",
    "isdecimal",
    "isdigit",
    "isidentifier",
    "islower",
    "isnumeric",
    "isoformat",
    "isspace",
    "issubset",
    "issuperset",
    "istitle",
    "isupper",
    "items",
    "join",
    "keys",
    "ljust",
    "lower",
    "lstrip",
    "match",
    "model_copy",
    "model_dump",
    "model_dump_json",
    "model_validate",
    "partition",
    "pop",
    "popitem",
    "popleft",
    "removeprefix",
    "removesuffix",
    "replace",
    "reverse",
    "rfind",
    "rindex",
    "rjust",
    "rpartition",
    "rsplit",
    "rstrip",
    "search",
    "setdefault",
    "sort",
    "split",
    "splitlines",
    "start",
    "startswith",
    "strftime",
    "strip",
    "sub",
    "swapcase",
    "symmetric_difference",
    "timestamp",
    "title",
    "total_seconds",
    "translate",
    "union",
    "update",
    "upper",
    "utcoffset",
    "values",
    "zfill",
    // Go
    "Add",
    "AddDate",
    "After",
    "As",
    "Before",
    "Bytes",
    "Compare",
    "Date",
    "Day",
    "Deadline",
    "Done",
    "Equal",
    "Err",
    "Error",
    "Float64",
    "Format",
    "Hour",
    "Int64",
    "Is",
    "IsZero",
    "Len",
    "Load",
    "Local",
    "Lock",
    "Minute",
    "Month",
    "RLock",
    "RUnlock",
    "Round",
    "Second",
    "Seconds",
    "Since",
    "Store",
    "String",
    "Sub",
    "Truncate",
    "UTC",
    "Unix",
    "UnixMilli",
    "UnixNano",
    "Unlock",
    "Unwrap",
    "BitLen",
    "Cmp",
    "Encode",
    "FindAllString",
    "FindString",
    "FindStringSubmatch",
    "Hostname",
    "Kind",
    "Match",
    "MatchString",
    "Mode",
    "Name",
    "Port",
    "Query",
    "ReplaceAllString",
    "Sign",
    "Size",
    "Type",
    "Weekday",
    "WriteByte",
    "WriteRune",
    "WriteString",
    "Year",
];

/// The calls of the SDK that register a function or an observer: the cases ran them, and they say nothing
/// of what a function does.
const REGISTERS: &[&str] = &[
    "RegisterFunction",
    "RegisterFunction::new",
    "RegisterFunction::new_async",
    "description",
    "observe",
    "registerFunction",
    "register_function",
];
/// What JavaScript has itself and only makes a value.
const JAVASCRIPT: &[&str] = &["Promise", "parse", "reject", "resolve", "stringify"];

impl<'a> Scanner<'a> {
    /// The calls of other code in each file that the scan reads.
    pub(super) fn outside(&self, risks: &Risks) -> Outsides {
        let own = self.own_names();
        let mut out = Outsides::new();
        for (at, &root) in self.roots.iter().enumerate() {
            let lang = self.langs[at];
            let of = match lang {
                Lang::Rust | Lang::JavaScript => {
                    let Some(risks) = risks.get(self.name(at)) else {
                        continue;
                    };
                    let calls = risks
                        .iter()
                        .filter(|risk| risk.is_call && risk.own.is_empty());
                    calls
                        .map(|risk| Outside {
                            line: risk.line,
                            column: risk.column,
                            what: name_of(&risk.what),
                            can_skip: false,
                            typed: risk.typed.is_some(),
                        })
                        .filter(|call| {
                            let what = call.what.as_str();
                            let is_value = lang == Lang::JavaScript && JAVASCRIPT.contains(&what);
                            !is_value && !REGISTERS.contains(&what)
                        })
                        .collect()
                }
                Lang::Python | Lang::Go => calls(lang, root, &own),
            };
            out.insert(self.name(at).to_string(), of);
        }
        out
    }

    /// The names of the functions, the methods and the types of the worker in Go and Python.
    fn own_names(&self) -> HashSet<(bool, String)> {
        let kinds = [
            "class_definition",
            "function_declaration",
            "function_definition",
        ];
        let mut out = HashSet::new();
        for (&root, &lang) in self.roots.iter().zip(&self.langs) {
            if matches!(lang, Lang::Python | Lang::Go) {
                let of = root.walk().filter(|node| {
                    node.is(&kinds) || node.is(&["method_declaration", "type_alias", "type_spec"])
                });
                out.extend(of.map(|node| (lang == Lang::Go, text(node.field("name")))));
                out.extend(held(root).map(|name| (lang == Lang::Go, name)));
            }
        }
        out
    }
}

/// `connect` of `` `await connect(host) satisfies ..` ``, and of `.connect`.
fn name_of(what: &str) -> String {
    let what = what.trim_matches(['`', '.']);
    let what = what.strip_prefix("await ").unwrap_or(what);
    what.split(['(', '<'])
        .next()
        .unwrap_or(what)
        .trim()
        .to_string()
}

/// The names of `add := func(..) {..}` and `add = lambda ..`, and the end of a context.
fn held(root: N<'_>) -> impl Iterator<Item = String> {
    let kinds = ["assignment", "short_var_declaration", "var_spec"];
    let of = root
        .walk()
        .filter(move |n| n.is(&kinds))
        .filter_map(|node| {
            let value = node.field("right").or(node.field("value"))?;
            let value = match value.is(&["expression_list"]) {
                true => *value.named().first()?,
                false => value,
            };
            let name = node.field("left").or(node.field("name"))?;
            value.is(&["func_literal", "lambda"]).then(|| name.text())
        });
    of.chain(["cancel".to_string()])
}

fn calls(lang: Lang, root: N, own: &HashSet<(bool, String)>) -> Vec<Outside> {
    let mut uses = Uses::default();
    let of_module: HashSet<String> = match lang {
        Lang::Go => {
            go_uses(root, &mut uses);
            HashSet::new()
        }
        _ => {
            python_uses(root, &mut uses);
            let of = root.named().into_iter().flat_map(|n| n.named());
            let of = of.filter(|n| n.is(&["assignment"]));
            of.filter_map(|n| Some(n.field("left")?.text())).collect()
        }
    };
    let marks = marks(lang, root);
    let mut out: Vec<Outside> = Vec::new();
    for node in root.walk().filter(|n| n.is(&["call", "call_expression"])) {
        let Some(function) = node.field("function") else {
            continue;
        };
        // The mark of an effect type: `fx[Write[Store]](..)`, `fx.Do[fx.Write[Store]](..)`.
        if marks.iter().any(|(mark, _)| mark.same(node)) {
            continue;
        }
        let name = function.text();
        let has_input = node
            .field("arguments")
            .is_some_and(|of| !of.named().is_empty());
        if REGISTERS.contains(&name.rsplit('.').next().unwrap_or(&name)) {
            continue;
        }
        if !is_outside(lang, &name, has_input, &uses, &of_module, own) {
            continue;
        }
        let (line, column) = range(node).start;
        let name = name.lines().next().unwrap_or_default();
        out.push(Outside {
            line: line_of(lang, node).unwrap_or(line),
            column,
            what: name.chars().take(40).collect(),
            can_skip: can_skip(lang, node),
            typed: marks.iter().any(|(_, marked)| marked.same(node)),
        });
    }
    out.sort();
    out
}

/// Each mark of an effect type, and the value that it is on.
fn marks(lang: Lang, root: N<'_>) -> Vec<(N<'_>, N<'_>)> {
    let of = lang.markers(root).into_iter();
    of.filter_map(|(mark, _)| {
        let value = mark.field("arguments").map(N::named).unwrap_or_default();
        let value = value.first().copied().or(mark.field("operand"))?;
        // `fx[E](await save())`
        let value = match value.is(&["await"]) {
            true => *value.named().first()?,
            false => value,
        };
        Some((mark, value))
    })
    .collect()
}

/// coverage.py counts a statement by its first line.
fn line_of(lang: Lang, node: N) -> Option<u32> {
    let mut node = node;
    while lang == Lang::Python && !node.kind().ends_with("_statement") {
        let up = node.parent()?;
        if up.is(&["block", "module"]) || node.is(&["elif_clause"]) {
            break;
        }
        node = up;
    }
    (lang == Lang::Python).then(|| node.first_line() as u32)
}

fn is_outside(
    lang: Lang,
    name: &str,
    has_input: bool,
    uses: &Uses,
    of_module: &HashSet<String>,
    own: &HashSet<(bool, String)>,
) -> bool {
    let is_go = lang == Lang::Go;
    let is_own = |name: &str| own.contains(&(is_go, name.to_string()));
    let root = name.split(['.', '(', '[']).next().unwrap_or_default();
    let method = name.rsplit('.').next().unwrap_or_default();
    let is_path = name
        .split('.')
        .all(|part| !part.is_empty() && is_word(part));
    if let Some(path) = uses.get(root).filter(|_| is_path) {
        let path = path.to_string() + &name[root.len()..];
        let is_in = |module: &&str| {
            let rest = path.strip_prefix(module);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        if is_go {
            return !GO_PACKAGES.iter().any(|package| is_in(package))
                || GO_ACTS.contains(&path.as_str());
        }
        // `from datetime import datetime`: `datetime.datetime.now`. And a module of the worker.
        let is_pure = PYTHON_MODULES.iter().any(|module| is_in(module));
        return !is_pure && !is_own(method);
    }
    if !name.contains('.') {
        let known = if is_go { GO } else { PYTHON };
        let is_type = is_go && name.starts_with(['[', '*', '(']) || name.starts_with("func");
        return !known.contains(&name) && !is_own(name) && !is_type && !is_error(name);
    }
    if is_own(method) {
        return false;
    }
    // `ip.IsPrivate()`, `message.GetText()`.
    let asks = ["Is", "Has", "Get"].iter().any(|start| {
        let rest = method.strip_prefix(start);
        rest.is_some_and(|rest| rest.starts_with(|c: char| c.is_uppercase()))
    });
    if is_go && asks && !has_input || ["log", "logger", "logging"].contains(&root) {
        return false;
    }
    // `rows.get(id)` of a map that the function has. `client.get(url)` of a client of the module.
    let is_client = !is_go && of_module.contains(root) && root.to_uppercase() != root;
    !METHODS.contains(&method) || is_client
}

fn is_word(text: &str) -> bool {
    text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// An exception of Python, which only makes a value.
fn is_error(name: &str) -> bool {
    name.starts_with(|c: char| c.is_uppercase())
        && ["Error", "Exception", "Exit"]
            .iter()
            .any(|end| name.ends_with(end))
}

/// A condition on the line of the call, or a loop with nothing in it, can skip the call.
fn can_skip(lang: Lang, call: N) -> bool {
    let mut node = call;
    while let Some(up) = node.parent() {
        let named = up.named();
        let is_in = |field: &str| up.field(field).is_some_and(|of| within(call, of));
        let skips = match up.kind() {
            "boolean_operator" => is_in("right"),
            "binary_expression" => {
                ["&&", "||"].contains(&text(up.field("operator")).as_str()) && is_in("right")
            }
            "conditional_expression" => !named.get(1).is_some_and(|of| of.same(node)),
            "lambda" => is_in("body"),
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let first = named.iter().find(|n| n.is(&["for_in_clause"]));
                let first = first.and_then(|first| first.field("right"));
                !first.is_some_and(|of| within(call, of))
            }
            // `if ok: save()`
            "block" => {
                lang == Lang::Python
                    && up
                        .parent()
                        .is_some_and(|of| of.first_line() == node.first_line())
            }
            _ => false,
        };
        if skips {
            return true;
        }
        let is_body = ["block", "function_definition", "func_literal", "module"];
        if up.is(&is_body) {
            return false;
        }
        node = up;
    }
    false
}
