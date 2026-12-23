// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Python library: the package `worker_clients`.
//!
//! ```text
//! pyproject.toml              the package: iii-sdk, typing-extensions
//! worker_clients/__init__.py  a module per worker name, with_client(client)
//! worker_clients/client.py    the client of a call: iii.current_client(), or the given one
//! worker_clients/py.typed     the package has types (PEP 561)
//! worker_clients/<name>.py    the calls of one name: state.set(input), state.set_async(input)
//! ```
//!
//! The first name of a function id is a module; each other name but the last
//! is a namespace in it (`http.webhook_listener.status(input)`). The types are
//! `TypedDict`s.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use indexmap::IndexMap;

use super::super::error::FxError;
use super::super::json::Json;
use super::calls::{self, Node, first_id};
use super::schema::{Lang, Schemas, Ty};
use super::sdk::{Published, published, tree_version};
use super::select::Interface;
use super::text::{GENERATED, comment_text, function_doc, header, id_of, names_of, worker_line};
use super::typed::{Def, Namer, Shape, folded, is_identifier, literal_kind, type_name};
use super::{Exports, File, Found, Writer, files_in, found_by_header, shell_word};
use crate::config::ComposeFile;

/// The language of [`binding_names`](super::super::target::binding_names).
const NAMES: &str = "python";

/// The package folder.
const PACKAGE: &str = "worker_clients";

/// The end of the name of the async call of a function.
const ASYNC: &str = "_async";

/// The names in lower case that `worker_clients/__init__.py` gives: no module
/// of a worker can have one. Its other names (`Client`, `Clients`) have an
/// upper-case letter, and no name of a call can (see [`check_name`]).
const ROOT: [&str; 1] = ["with_client"];

/// The files of the package, in lower case: a file system that folds case
/// reads `Client.py` as `client.py`.
const FILES: [&str; 1] = ["client"];

/// The keywords of Python: a key that is one is no name of a class field.
const KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// The names that the types use, from typing and typing_extensions: no type
/// of a module can have one.
const TYPING: [&str; 6] = [
    "Any",
    "Literal",
    "NotRequired",
    "TypeAlias",
    "TypedDict",
    "Calls",
];

/// The builtins that the types use. A module with a call of one of these
/// names reads the builtin from `builtins`, as `_<name>`.
const BUILTINS: [&str; 6] = ["bool", "dict", "float", "int", "list", "str"];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The Python writer.
pub struct Python;

impl Writer for Python {
    fn existing(
        &self,
        folder: &Path,
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Found, FxError> {
        let paths = files_in(folder, PACKAGE, &|name| {
            name.ends_with(".py") && name != "__init__.py" && name != "client.py"
        })?;
        found_by_header(folder, &paths, shown_file)
    }

    fn worker_files(&self, interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
        worker_files(interface)
    }

    fn kept_exports(
        &self,
        _folder: &Path,
        _worker: &str,
        files: &[String],
        _shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Exports, FxError> {
        let modules = files.iter().filter_map(|file| self.module_of(file));
        Ok(Exports {
            calls: modules.map(|module| vec![module]).collect(),
            types: Vec::new(),
        })
    }

    fn module_of(&self, file: &str) -> Option<String> {
        file.strip_prefix(&format!("{PACKAGE}/"))?
            .strip_suffix(".py")
            .map(str::to_string)
    }

    fn module_file(&self, name: &str, interfaces: &[&Interface]) -> Result<File, FxError> {
        let mut node = IndexMap::new();
        for interface in interfaces {
            for (raw, item) in calls::tree(interface, NAMES, ".")? {
                if let Node::Group(children) = item
                    && folded(&raw, true) == name
                {
                    calls::merge(&mut node, children);
                }
            }
        }
        let mut schemas = Schemas::of(interfaces.len(), &PythonLang);
        module_file(interfaces, name, &node, &mut schemas)
    }

    /// Python reads a name in NFKC; a file system can read a name in any case.
    fn fold(&self, name: &str) -> String {
        folded(name, true).to_lowercase()
    }

    fn clash(&self, first: &str, worker: &str, names: &[String]) -> String {
        let shown = names.join(".");
        if names.len() > 1 {
            return format!(
                "`{first}` and `{worker}` both give `{shown}`: the package has one call of a name."
            );
        }
        format!(
            "`{first}` and `{worker}` both give the module `{shown}` (as Python or the file \
             system reads it): the package has one module of a name."
        )
    }

    fn common_files(
        &self,
        _compose: &ComposeFile,
        _folder: &Path,
        workers: &[(String, Exports)],
    ) -> Result<(Vec<File>, Vec<String>), FxError> {
        let modules: BTreeSet<&str> = workers
            .iter()
            .flat_map(|(_, exports)| exports.calls.iter().map(|names| names[0].as_str()))
            .collect();
        let version = tree_version();
        let sdk = sdk_requirement(&version, published(&version));
        let mut warnings = Vec::new();
        if sdk.is_none() {
            warnings.push(format!(
                "the Python library names no iii-sdk: the published {} can be one with no current client. \
                 Give the Python workers the iii-sdk of the source of this iii.",
                pep440(&version)
            ));
        }
        let file = |name: &str, text: String| File {
            name: name.into(),
            text,
        };
        Ok((
            vec![
                file("pyproject.toml", manifest(sdk.as_deref())),
                file(&format!("{PACKAGE}/__init__.py"), init(&modules)),
                file(&format!("{PACKAGE}/client.py"), CLIENT.into()),
                file(&format!("{PACKAGE}/py.typed"), format!("# {GENERATED}\n")),
            ],
            warnings,
        ))
    }

    fn marker(&self) -> &'static str {
        "pyproject.toml"
    }

    fn installs_in(&self, language: &str) -> bool {
        language == "python"
    }

    fn install(&self, path: &str, windows: bool) -> String {
        format!("pip install -e {}", shell_word(path, windows))
    }
}

/// The files of a worker: one `worker_clients/<name>.py` per first name of its ids.
pub fn worker_files(interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
    let worker = &interface.worker;
    let tree = calls::tree(interface, NAMES, ".")?;
    let mut schemas = Schemas::new(&PythonLang);
    let mut files = Vec::new();
    let mut modules = HashSet::new();
    for (name, node) in &tree {
        let Node::Group(children) = node else {
            let Node::Function { entry, .. } = node else {
                unreachable!()
            };
            return Err(bad(format!(
                "`{worker}`: the function id `{}` has one part: a Python call is \
                 `<module>.<call>(input)`.",
                id_of(entry)
            )));
        };
        let id = first_id(children);
        check_name(worker, name, id)?;
        // Python reads a name in NFKC: `from worker_clients import ｓｔａｔｅ`
        // reads `state.py`. The SDK call keeps the function id.
        let name = folded(name, true);
        check_name(worker, &name, id)?;
        let lower = name.to_lowercase();
        if ROOT.contains(&name.as_str())
            || FILES.contains(&lower.as_str())
            || super::rust::WINDOWS.contains(&lower.as_str())
        {
            return Err(bad(format!(
                "`{worker}`: `{id}` gives the module `{name}`, a name that the package cannot \
                 give a module."
            )));
        }
        if !modules.insert(name.to_lowercase()) {
            return Err(bad(format!(
                "`{worker}`: `{id}` gives the module `{name}` (as Python or the file system reads \
                 it), the module of another function of the worker."
            )));
        }
        files.push(module_file(&[interface], &name, children, &mut schemas)?);
    }
    let mut calls = calls::paths(&tree);
    for names in &mut calls {
        names[0] = folded(&names[0], true); // the module, as Python reads it
    }
    let types = Vec::new();
    Ok((files, Exports { calls, types }))
}

/// A name of a module, a namespace or a call that Python takes, else why not.
///
/// `binding_names` gives a name in lower case, and the classes, types and
/// imports of the package have an upper-case letter or start with `_`. A
/// letter with no lower case can still give an upper-case letter in NFKC,
/// as Python reads a name (`ℂalls` is `Calls`): such a name is refused, so
/// that no call replaces a name of the package.
fn check_name(worker: &str, name: &str, id: &str) -> Result<(), FxError> {
    if !is_identifier(name) {
        return Err(bad(format!(
            "`{worker}`: `{id}` gives the Python name `{name}`, which is not a name of Python."
        )));
    }
    let read = folded(name, true);
    if KEYWORDS.contains(&read.as_str()) {
        return Err(bad(format!(
            "`{worker}`: `{id}` gives the Python name `{name}`, which Python reads as the \
             keyword `{read}`."
        )));
    }
    if read != read.to_lowercase() {
        return Err(bad(format!(
            "`{worker}`: `{id}` gives the Python name `{name}`, which Python reads as `{read}`: \
             a name with an upper-case letter can be a name of the package."
        )));
    }
    Ok(())
}

/// A group of calls: its path of names, and its class.
struct Group<'a> {
    path: Vec<String>,
    class: String,
    node: &'a IndexMap<String, Node<'a>>,
}

/// `worker_clients/<name>.py`: the calls of `node`, which these workers give.
fn module_file(
    interfaces: &[&Interface],
    name: &str,
    node: &IndexMap<String, Node>,
    schemas: &mut Schemas,
) -> Result<File, FxError> {
    let worker = &names_of(interfaces);
    // Each group, from the module, and its class.
    let mut groups = vec![Group {
        path: vec![name.to_string()],
        class: "Calls".into(),
        node,
    }];
    // Two paths can give one class name (`a_b` and `a.b`): the second gets a number.
    let mut classes = HashSet::from([folded("Calls", true)]);
    let mut at = 0;
    while at < groups.len() {
        let path = groups[at].path.clone();
        let node = groups[at].node;
        let mut seen = HashSet::new();
        for (key, item) in node {
            let id = match item {
                Node::Function { entry, .. } => id_of(entry),
                Node::Group(children) => first_id(children),
            };
            check_name(worker, key, id)?;
            let mut names = vec![key.clone()];
            if matches!(item, Node::Function { .. }) {
                names.push(format!("{key}{ASYNC}"));
            }
            for call in names {
                if !seen.insert(folded(&call, true)) {
                    return Err(bad(format!(
                        "`{worker}`: `{id}` gives the Python name `{}`, the name of another call \
                         of the module.",
                        [&path[..], &[call]].concat().join(".")
                    )));
                }
            }
            if let Node::Group(children) = item {
                let mut inside = path.clone();
                inside.push(key.clone());
                let base = format!("{}Calls", type_name(&inside[1..]));
                let mut class = base.clone();
                let mut n = 2;
                while !classes.insert(folded(&class, true)) {
                    class = format!("{base}{n}");
                    n += 1;
                }
                groups.push(Group {
                    class,
                    path: inside,
                    node: children,
                });
            }
        }
        at += 1;
    }
    // The names of the module: its calls shadow the builtins of the types.
    let module_names: HashSet<String> = node
        .iter()
        .flat_map(|(key, item)| match item {
            Node::Function { .. } => vec![key.clone(), format!("{key}{ASYNC}")],
            Node::Group(_) => vec![key.clone()],
        })
        .map(|key| folded(&key, true))
        .collect();
    let shadowed: Vec<&str> = BUILTINS
        .iter()
        .copied()
        .filter(|name| module_names.contains(*name))
        .collect();
    let names = Names {
        shadowed: shadowed.iter().map(|name| name.to_string()).collect(),
    };
    let mut namer = Namer::new(true).post_order().nfkc();
    for name in TYPING {
        namer.reserve(name);
    }
    for group in &groups[1..] {
        namer.reserve(&group.class);
    }
    // The types of each call, by group.
    let mut types: Vec<String> = Vec::new();
    for group in &groups {
        for (key, item) in group.node {
            let Node::Function {
                entry,
                names: id_names,
            } = item
            else {
                continue;
            };
            let base = type_name(&id_names[1..]);
            for part in ["Input", "Output"] {
                let type_name = format!("{base}{part}");
                if namer.is_taken(&type_name) {
                    return Err(bad(format!(
                        "`{worker}`: `{}` gives the Python type `{type_name}`, the name of \
                         another type of the module `{name}`.",
                        id_of(entry)
                    )));
                }
                namer.reserve(&type_name);
            }
            let _ = key;
        }
    }
    for group in &groups {
        for item in group.node.values() {
            let Node::Function {
                entry,
                names: id_names,
            } = item
            else {
                continue;
            };
            let base = type_name(&id_names[1..]);
            for (part, key) in [("Input", "request"), ("Output", "response")] {
                let schema = entry.get(key).unwrap_or(&Json::Null);
                let root = schemas
                    .root(schema)
                    .ok_or_else(|| super::javascript::too_big(worker, id_of(entry)))?;
                let type_name = format!("{base}{part}");
                let (defs, shape) = namer.root(&type_name, &root.ty);
                // A class names the classes above it only: the defs are in post-order.
                for def in &defs {
                    let doc = (def.name == type_name).then_some(root.doc).flatten();
                    types.push(String::new());
                    types.push(String::new());
                    types.extend(names.definition(def, doc));
                }
                if shape != Shape::Named(type_name.clone()) {
                    types.push(String::new());
                    types.push(String::new());
                    types.extend(comments(root.doc, ""));
                    types.push(format!("{type_name}: TypeAlias = {}", names.ty(&shape)));
                }
            }
        }
    }

    let mut lines: Vec<String> = header(interfaces)
        .into_iter()
        .chain(interfaces.iter().map(|one| worker_line(&one.worker)))
        .map(|line| format!("# {}", comment_text(&line)))
        .collect();
    lines.push(String::new());
    lines.push(format!(
        "\"\"\"The calls of `{}`: `from worker_clients import {name}`, then `{name}.<call>(input)`.\"\"\"",
        doc_text(name)
    ));
    lines.push(String::new());
    lines.push("from typing import Any, Literal".into());
    lines.push("from typing import cast as _cast".into());
    lines.push(String::new());
    lines.push("from typing_extensions import NotRequired, TypeAlias, TypedDict".into());
    lines.push(String::new());
    lines.push("from . import client as _client".into());
    for builtin in &shadowed {
        lines.push(format!("from builtins import {builtin} as _{builtin}"));
    }
    lines.extend(types);
    for group in &groups {
        lines.push(String::new());
        lines.push(String::new());
        lines.extend(calls_class(group, &groups));
    }
    lines.push(String::new());
    lines.push(String::new());
    lines.push("_CURRENT = Calls(_client.CURRENT)".into());
    lines.push(String::new());
    for (key, item) in node {
        match item {
            Node::Function { .. } => {
                lines.push(format!("{key} = _CURRENT.{key}"));
                lines.push(format!("{key}{ASYNC} = _CURRENT.{key}{ASYNC}"));
            }
            Node::Group(_) => lines.push(format!("{key} = _CURRENT.{key}")),
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    Ok(File {
        name: format!("{PACKAGE}/{name}.py"),
        text,
    })
}

/// The class of the calls of a group, with a client.
fn calls_class(group: &Group, groups: &[Group]) -> Vec<String> {
    let shown = group.path.join(".");
    let mut out = vec![
        format!("class {}:", group.class),
        format!(
            "    \"\"\"The calls of `{}` with one client. See `worker_clients.with_client`.\"\"\"",
            doc_text(&shown)
        ),
        String::new(),
        "    def __init__(self, client: _client.Given) -> None:".into(),
        "        self._client = client".into(),
    ];
    for (key, item) in group.node {
        if let Node::Group(_) = item {
            let mut inside = group.path.clone();
            inside.push(key.clone());
            let class = groups
                .iter()
                .find(|other| other.path == inside)
                .map_or("", |other| other.class.as_str());
            out.push(format!("        self.{key} = {class}(client)"));
        }
    }
    for (key, item) in group.node {
        let Node::Function { entry, names } = item else {
            continue;
        };
        let base = type_name(&names[1..]);
        let id = py_string(id_of(entry));
        let doc = docstring(&function_doc(entry), "        ");
        out.push(String::new());
        out.push(format!(
            "    def {key}(self, input: {base}Input) -> {base}Output:"
        ));
        out.extend(doc.iter().cloned());
        out.push(format!(
            "        return _cast({base}Output, self._client.call({id}, input))"
        ));
        out.push(String::new());
        out.push(format!(
            "    async def {key}{ASYNC}(self, input: {base}Input) -> {base}Output:"
        ));
        out.extend(doc);
        out.push(format!(
            "        return _cast({base}Output, await self._client.call_async({id}, input))"
        ));
    }
    out
}

/// The builtins that a module reads from `builtins`.
struct Names {
    shadowed: HashSet<String>,
}

impl Names {
    fn builtin(&self, name: &str) -> String {
        if self.shadowed.contains(name) {
            format!("_{name}")
        } else {
            name.to_string()
        }
    }

    /// The Python type of a shape.
    fn ty(&self, shape: &Shape) -> String {
        match shape {
            Shape::Unknown | Shape::Never => "Any".into(),
            Shape::Kind("string") => self.builtin("str"),
            Shape::Kind("integer") => self.builtin("int"),
            Shape::Kind("number") => self.builtin("float"),
            Shape::Kind("boolean") => self.builtin("bool"),
            Shape::Kind(_) => "None".into(),
            Shape::Literals(values) => {
                let exact: Option<Vec<String>> = values.iter().map(py_literal).collect();
                match (exact, literal_kind(values)) {
                    (Some(items), _) => format!("Literal[{}]", items.join(", ")),
                    (None, Some(kind)) => self.ty(&Shape::Kind(kind)),
                    (None, None) => "Any".into(),
                }
            }
            Shape::Array(item) => format!("{}[{}]", self.builtin("list"), self.ty(item)),
            Shape::Map(value) => format!(
                "{}[{}, {}]",
                self.builtin("dict"),
                self.builtin("str"),
                self.ty(value)
            ),
            Shape::Named(name) => name.clone(),
            Shape::Nullable(inner) => format!("{} | None", self.ty(inner)),
            Shape::Union(members) => members
                .iter()
                .map(|member| self.ty(member))
                .collect::<Vec<_>>()
                .join(" | "),
        }
    }

    /// A `TypedDict` for a def: a class when each key is a plain name that its
    /// types do not use, else the call form.
    fn definition(&self, def: &Def, doc: Option<&str>) -> Vec<String> {
        let fields: Vec<(String, String)> = def
            .fields
            .iter()
            .map(|field| {
                let ty = self.ty(&field.shape);
                let ty = if field.optional {
                    format!("NotRequired[{ty}]")
                } else {
                    ty
                };
                (field.key.clone(), ty)
            })
            .collect();
        let used: HashSet<&str> = fields
            .iter()
            .flat_map(|(_, ty)| ty.split(|c: char| !(c.is_alphanumeric() || c == '_')))
            .collect();
        let plain = fields.iter().all(|(key, _)| {
            key.is_ascii()
                && is_identifier(key)
                && !KEYWORDS.contains(&key.as_str())
                && !key.starts_with("__")
                && !used.contains(key.as_str())
        });
        let mut out = Vec::new();
        if plain {
            out.push(format!("class {}(TypedDict):", def.name));
            let docs = doc
                .map(|doc| docstring(&lines_of(doc), "    "))
                .unwrap_or_default();
            let empty = docs.is_empty() && fields.is_empty();
            out.extend(docs);
            for (field, (key, ty)) in def.fields.iter().zip(&fields) {
                out.extend(comments(field.doc.as_deref(), "    "));
                out.push(format!("    {key}: {ty}"));
            }
            if empty {
                out.push("    pass".into());
            }
            return out;
        }
        out.extend(comments(doc, ""));
        out.push(format!("{} = TypedDict(", def.name));
        out.push(format!("    {},", py_string(&def.name)));
        out.push("    {".into());
        for (field, (key, ty)) in def.fields.iter().zip(&fields) {
            out.extend(comments(field.doc.as_deref(), "        "));
            out.push(format!("        {}: {ty},", py_string(key)));
        }
        out.push("    },".into());
        out.push(")".into());
        out
    }
}

/// A literal that `Literal[...]` takes: a string, an integer, a boolean.
fn py_literal(value: &Json) -> Option<String> {
    match value {
        Json::String(text) => Some(py_string(text)),
        Json::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        Json::Bool(true) => Some("True".into()),
        Json::Bool(false) => Some("False".into()),
        _ => None,
    }
}

fn lines_of(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// `#` lines at `pad`.
fn comments(text: Option<&str>, pad: &str) -> Vec<String> {
    text.into_iter()
        .flat_map(str::lines)
        .map(|line| match comment_text(line).as_str() {
            "" => format!("{pad}#"),
            line => format!("{pad}# {line}"),
        })
        .collect()
}

/// A text for a docstring: a `\` and a `"` are escaped, each character that
/// ends a line is a space.
fn doc_text(text: &str) -> String {
    comment_text(text)
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// A docstring at `pad` of lines.
fn docstring(lines: &[String], pad: &str) -> Vec<String> {
    let lines: Vec<String> = lines.iter().map(|line| doc_text(line)).collect();
    match lines.as_slice() {
        [] => Vec::new(),
        [one] => vec![format!("{pad}\"\"\"{one}\"\"\"")],
        [first, rest @ ..] => {
            let mut out = vec![format!("{pad}\"\"\"{first}")];
            out.extend(rest.iter().map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("{pad}{line}")
                }
            }));
            out.push(format!("{pad}\"\"\""));
            out
        }
    }
}

/// A text as a Python string literal.
fn py_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The rules of a type in Python.
struct PythonLang;

impl Lang for PythonLang {
    fn key(&self, ty: &Ty) -> String {
        format!("{ty:?}")
    }

    fn literal_len(&self, value: &Json) -> usize {
        py_literal(value).map_or(8, |text| text.len())
    }
}

// ---------------------------------------------------------------------------
// The common files
// ---------------------------------------------------------------------------

/// The iii-sdk of the library for a version of iii, or None when no published
/// one has `iii.current_client`: the worker then gives its own, and
/// `client.py` tells it when that one has none.
pub fn sdk_requirement(version: &str, published: Published) -> Option<String> {
    let equal = match published {
        Published::Only => "==",
        Published::From => ">=",
        Published::Nowhere => return None,
    };
    Some(format!("iii-sdk{equal}{}", pep440(version)))
}

/// `pyproject.toml`: the package, with its iii-sdk.
fn manifest(sdk: Option<&str>) -> String {
    let sdk = sdk.map_or_else(String::new, |sdk| format!("\"{sdk}\", "));
    format!(
        "# {GENERATED}\n\n[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \
         \"hatchling.build\"\n\n[project]\nname = \"worker-clients\"\nversion = \"0.0.0\"\n\
         description = \"The typed calls of the workers of the compose file.\"\n\
         requires-python = \">=3.10\"\ndependencies = [{sdk}\"typing-extensions>=4.7\"]\n\n\
         [tool.hatch.build.targets.wheel]\npackages = [\"{PACKAGE}\"]\n"
    )
}

/// A version of Cargo as PEP 440 has it: `0.28.0-rc.2` is `0.28.0rc2`.
fn pep440(version: &str) -> String {
    let Some((base, pre)) = version.split_once('-') else {
        return version.to_string();
    };
    let pre = pre.replace('.', "");
    let pre = pre.replace("alpha", "a").replace("beta", "b");
    format!("{base}{pre}")
}

/// `worker_clients/__init__.py`.
fn init(modules: &BTreeSet<&str>) -> String {
    let mut lines = vec![
        format!("# {GENERATED}"),
        String::new(),
        "\"\"\"The typed calls of the workers of the compose file: a module per worker.".into(),
        String::new(),
        "A call with no client takes the client of the code that runs now".into(),
        "(`iii.current_client()`): in a handler, the client of the handler; else the only".into(),
        "client of the process. `with_client(client)` gives the calls with that client.".into(),
        "\"\"\"".into(),
        String::new(),
    ];
    if !modules.is_empty() {
        let names: Vec<&str> = modules.iter().copied().collect();
        lines.push(format!("from . import {}", names.join(", ")));
    }
    lines.push("from .client import Client".into());
    lines.push("from .client import Given as _Given".into());
    lines.push(String::new());
    let mut all: Vec<String> = vec!["\"Client\"".into(), "\"Clients\"".into()];
    all.extend(modules.iter().map(|name| py_string(name)));
    all.push("\"with_client\"".into());
    lines.push(format!("__all__ = [{}]", all.join(", ")));
    lines.extend([
        String::new(),
        String::new(),
        "class Clients:".into(),
        "    \"\"\"The calls of each worker with one client. See `with_client`.\"\"\"".into(),
        String::new(),
        // `_self`: a module can be `self` (`self::get`), and a module name
        // never starts with `_`.
        "    def __init__(_self, client: Client) -> None:".into(),
    ]);
    if modules.is_empty() {
        lines.push("        _self._client = _Given(client)".into());
    } else {
        lines.push("        _given = _Given(client)".into());
        for name in modules {
            lines.push(format!("        _self.{name} = {name}.Calls(_given)"));
        }
    }
    lines.extend([
        String::new(),
        String::new(),
        "def with_client(client: Client) -> Clients:".into(),
        "    \"\"\"The calls of each worker with this client, and no other:".into(),
        "    `with_client(client).state.set(input)`.".into(),
        "    \"\"\"".into(),
        "    return Clients(client)".into(),
    ]);
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// `worker_clients/client.py`: where a call gets its client.
const CLIENT: &str = r#"# iii:generated by fx::generate. Do not edit.

"""The client of a call: the iii client of the code that runs now, or a given one."""

from typing import Any, Protocol

try:
    from iii import current_client
except ImportError as error:
    raise ImportError(
        "worker-clients: this worker has no iii-sdk with `current_client`. Install the iii-sdk of your version "
        "of iii (`iii --version`), or the one of its source for an iii that you built from source."
    ) from error


class Client(Protocol):
    """What a call needs of an iii client. The client of iii-sdk has it."""

    def call(self, request: dict[str, Any]) -> Any: ...

    async def call_async(self, request: dict[str, Any]) -> Any: ...


class Given:
    """Where a call gets its client: the given one, or `iii.current_client()`."""

    def __init__(self, client: Client | None = None) -> None:
        self._client = client

    def _get(self) -> Client:
        if self._client is not None:
            return self._client
        return current_client()

    def call(self, function_id: str, payload: object) -> Any:
        """Calls `function_id` with `payload` and waits for its output."""
        return self._get().call({"function_id": function_id, "payload": payload})

    async def call_async(self, function_id: str, payload: object) -> Any:
        """Calls `function_id` with `payload` and awaits its output."""
        return await self._get().call_async({"function_id": function_id, "payload": payload})


CURRENT = Given()
"""The client of the code that runs now."""
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cargo_version_is_a_pep_440_version() {
        assert_eq!(pep440("0.28.0-rc.2"), "0.28.0rc2");
        assert_eq!(pep440("0.27.1-alpha.1"), "0.27.1a1");
        assert_eq!(pep440("1.0.0"), "1.0.0");
    }

    #[test]
    fn the_package_takes_no_iii_sdk_without_the_current_client() {
        use super::super::sdk::published_since;
        let dependencies = |version: &str| {
            let published = published_since(version, Some("0.29.0-rc.1"));
            let text = manifest(sdk_requirement(version, published).as_deref());
            let table: toml::Table = text.parse().expect("toml");
            table["project"]["dependencies"].to_string()
        };
        // pip takes the highest version that fits: `>=0.28.0a4` is 0.28.1, which has none.
        assert_eq!(
            dependencies("0.28.0-alpha.4"),
            r#"["iii-sdk==0.28.0a4", "typing-extensions>=4.7"]"#
        );
        for (version, sdk) in [("0.29.0", "0.29.0"), ("0.29.0-rc.1", "0.29.0rc1")] {
            assert_eq!(
                dependencies(version),
                format!(r#"["iii-sdk>={sdk}", "typing-extensions>=4.7"]"#)
            );
        }
        // Built from source: the published 0.28.1rc1 is another source.
        assert_eq!(dependencies("0.28.1-rc.1"), r#"["typing-extensions>=4.7"]"#);
    }

    #[test]
    fn a_call_that_shadows_a_builtin_reads_it_from_builtins() {
        let names = Names {
            shadowed: HashSet::from(["list".to_string()]),
        };
        assert_eq!(
            names.ty(&Shape::Array(Box::new(Shape::Kind("string")))),
            "_list[str]"
        );
    }

    #[test]
    fn a_key_that_is_no_plain_name_gives_the_call_form() {
        let names = Names {
            shadowed: HashSet::new(),
        };
        let field = |key: &str| super::super::typed::DefField {
            key: key.into(),
            doc: None,
            optional: false,
            shape: Shape::Kind("string"),
        };
        for key in ["from", "a-b", "__x", "str", "café"] {
            let def = Def {
                name: "A".into(),
                doc: None,
                fields: vec![field(key)],
            };
            assert_eq!(names.definition(&def, None)[0], "A = TypedDict(", "{key}");
        }
        let def = Def {
            name: "A".into(),
            doc: None,
            fields: vec![field("key")],
        };
        assert_eq!(
            names.definition(&def, None),
            ["class A(TypedDict):", "    key: str"]
        );
        let empty = Def {
            name: "E".into(),
            doc: None,
            fields: Vec::new(),
        };
        assert_eq!(
            names.definition(&empty, None),
            ["class E(TypedDict):", "    pass"]
        );
    }

    #[test]
    fn a_docstring_keeps_its_quotes_in() {
        assert_eq!(
            docstring(&["a\"\"\"b\\".into()], ""),
            ["\"\"\"a\\\"\\\"\\\"b\\\\\"\"\""]
        );
    }
}
