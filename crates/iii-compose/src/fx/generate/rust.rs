// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Rust library: the crate `worker-clients` (lib `worker_clients`).
//!
//! ```text
//! Cargo.toml     the crate: iii-sdk as the Rust workers of the compose file take it
//! src/lib.rs     a module per worker name, with_client(&client), Result
//! src/client.rs  the client of a call: iii_sdk::current_client(), or the given one
//! src/<name>.rs  the calls of one name: worker_clients::state::set(input).await
//! ```
//!
//! The names of a call are the names that the scan reads (see
//! [`binding_names`](super::super::target::binding_names)): the first name of
//! a function id is a module of the crate, each other name but the last a
//! module in it. The types of a call are in the module of the call. The text
//! is in the style of `rustfmt` (edition 2021, width 100).

use std::path::Path;

use indexmap::IndexMap;

use super::super::error::FxError;
use super::super::json::Json;
use super::calls::{self, Node, first_id};
use super::select::Interface;
use super::text::{GENERATED, comment_text, function_doc, header, id_of, names_of, worker_line};
use super::typed::{
    Def, DefField, Namer, Shape, folded, is_identifier, literal_kind, type_name, unique,
};
use super::{Exports, File, Found, Writer, files_in, found_by_header, shell_word};
use crate::config::ComposeFile;

/// The language of [`binding_names`](super::super::target::binding_names).
const NAMES: &str = "rust";

/// The width of a line of `rustfmt`.
const WIDTH: usize = 100;

/// The words that edition 2021 reserves (or 2024: `gen`) and that
/// `binding_names` keeps: no name of a call or a module can be one.
const RESERVED: [&str; 12] = [
    "abstract", "become", "do", "final", "gen", "macro", "override", "priv", "try", "typeof",
    "unsized", "virtual",
];

/// The keywords of Rust, for the names of fields.
const KEYWORDS: [&str; 39] = [
    "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "yield",
];

/// The names of the crate root that no module of a worker can have.
const ROOT: [&str; 2] = ["client", "with_client"];

/// The names of each module that no type can have.
const FIXED: [&str; 4] = ["Calls", "CURRENT", "Deserialize", "Serialize"];

/// The names that Windows does not give a file, with any suffix.
pub(crate) const WINDOWS: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The Rust writer.
pub struct Rust;

impl Writer for Rust {
    fn existing(
        &self,
        folder: &Path,
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Found, FxError> {
        let paths = files_in(folder, "src", &|name| {
            name.ends_with(".rs") && name != "lib.rs" && name != "client.rs"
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
        file.strip_prefix("src/")?
            .strip_suffix(".rs")
            .map(str::to_string)
    }

    fn module_file(&self, module: &str, interfaces: &[&Interface]) -> Result<File, FxError> {
        let mut node = IndexMap::new();
        for interface in interfaces {
            let mut tree = calls::tree(interface, NAMES, "::")?;
            if let Some(Node::Group(children)) = tree.shift_remove(module) {
                calls::merge(&mut node, children);
            }
        }
        let mut budget = super::schema::Schemas::of(interfaces.len(), &RustLang);
        module_file(interfaces, module, &node, &mut budget)
    }

    /// Rust reads a name in NFC; a file system can read a name in any case.
    fn fold(&self, name: &str) -> String {
        folded(name, false).to_lowercase()
    }

    fn clash(&self, first: &str, worker: &str, names: &[String]) -> String {
        let shown = names.join("::");
        if names.len() > 1 {
            return format!(
                "`{first}` and `{worker}` both give `{shown}`: the crate has one call of a name."
            );
        }
        format!(
            "`{first}` and `{worker}` both give the module `{shown}` (as Rust or the file system \
             reads it): the crate has one module of a name."
        )
    }

    fn common_files(
        &self,
        compose: &ComposeFile,
        folder: &Path,
        workers: &[(String, Exports)],
    ) -> Result<(Vec<File>, Vec<String>), FxError> {
        let (sdk, warnings) = super::sdk::rust_requirement(compose, folder)?;
        let mut modules: Vec<&str> = workers
            .iter()
            .flat_map(|(_, exports)| exports.calls.iter().map(|names| names[0].as_str()))
            .collect();
        modules.sort();
        modules.dedup();
        Ok((
            vec![
                File {
                    name: "Cargo.toml".into(),
                    text: manifest(&sdk),
                },
                File {
                    name: "src/lib.rs".into(),
                    text: lib(&modules),
                },
                File {
                    name: "src/client.rs".into(),
                    text: CLIENT.into(),
                },
            ],
            warnings,
        ))
    }

    fn marker(&self) -> &'static str {
        "Cargo.toml"
    }

    fn installs_in(&self, language: &str) -> bool {
        language == "rust"
    }

    fn install(&self, path: &str, windows: bool) -> String {
        format!("cargo add --path {}", shell_word(path, windows))
    }
}

/// A name of a call or a module that Rust takes, else why not.
fn check_name(worker: &str, name: &str, id: &str) -> Result<(), FxError> {
    if !is_identifier(name) {
        return Err(bad(format!(
            "`{worker}`: `{id}` gives the Rust name `{name}`, which is not a name of Rust."
        )));
    }
    if RESERVED.contains(&name) {
        return Err(bad(format!(
            "`{worker}`: `{id}` gives the Rust name `{name}`, a word that Rust reserves."
        )));
    }
    Ok(())
}

/// The files of a worker: one `src/<name>.rs` per first name of its ids.
pub fn worker_files(interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
    let worker = &interface.worker;
    let tree = calls::tree(interface, NAMES, "::")?;
    let mut budget = super::schema::Schemas::new(&RustLang);
    let mut files = Vec::new();
    for (name, node) in &tree {
        let Node::Group(children) = node else {
            let id = match node {
                Node::Function { entry, .. } => id_of(entry),
                Node::Group(_) => "",
            };
            return Err(bad(format!(
                "`{worker}`: the function id `{id}` has one part: a Rust call is \
                 `worker_clients::<module>::<call>`."
            )));
        };
        let id = first_id(children);
        check_name(worker, name, id)?;
        if ROOT.contains(&name.as_str()) || WINDOWS.contains(&name.as_str()) {
            return Err(bad(format!(
                "`{worker}`: `{id}` gives the module `{name}`, a name that the crate cannot give \
                 a module."
            )));
        }
        files.push(module_file(&[interface], name, children, &mut budget)?);
    }
    let exports = Exports {
        calls: calls::paths(&tree),
        types: Vec::new(),
    };
    Ok((files, exports))
}

/// `src/<name>.rs`: the calls of `node`, which these workers give.
fn module_file(
    interfaces: &[&Interface],
    name: &str,
    node: &IndexMap<String, Node>,
    budget: &mut super::schema::Schemas,
) -> Result<File, FxError> {
    let workers = names_of(interfaces);
    let mut lines: Vec<String> = header(interfaces)
        .into_iter()
        .chain(interfaces.iter().map(|one| worker_line(&one.worker)))
        .map(|line| format!("// {}", comment_text(&line)))
        .collect();
    lines.push(String::new());
    lines.push(format!(
        "//! The calls of `{}`: `worker_clients::{name}::<call>(input).await`.",
        comment_text(&workers)
    ));
    lines.push(String::new());
    let path = [name.to_string()];
    module(&workers, node, &path, "", budget, &mut lines)?;
    Ok(File {
        name: format!("src/{name}.rs"),
        text: joined(&lines),
    })
}

/// The items of one module at `pad`: `Calls`, its methods, a function per
/// call, the types of its calls, then a module per group.
fn module(
    worker: &str,
    node: &IndexMap<String, Node>,
    path: &[String],
    pad: &str,
    schemas: &mut super::schema::Schemas,
    out: &mut Vec<String>,
) -> Result<(), FxError> {
    let shown = path.join("::");
    // The names of the types of the calls of this module.
    // Rust reads a name in NFC.
    let mut namer = Namer::new(false).nfc();
    for name in FIXED {
        namer.reserve(name);
    }
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (key, item) in node {
        let id = match item {
            Node::Function { entry, .. } => id_of(entry),
            Node::Group(children) => first_id(children),
        };
        // Rust reads a name in NFC: two names of one NFC are one name.
        if !seen.insert(folded(key, false)) {
            return Err(bad(format!(
                "`{worker}`: `{id}` gives the Rust name `{shown}::{key}`, the name of another \
                 call of the module (as Rust reads it)."
            )));
        }
        match item {
            Node::Function { entry, .. } => {
                check_name(worker, key, id_of(entry))?;
                let base = type_name(std::slice::from_ref(key));
                for part in ["Input", "Output"] {
                    let name = format!("{base}{part}");
                    if namer.is_taken(&name) {
                        return Err(bad(format!(
                            "`{worker}`: two functions give the type name `{name}` in \
                             `worker_clients::{shown}`; one is `{}`.",
                            id_of(entry)
                        )));
                    }
                    namer.reserve(&name);
                }
                roots.push((key, *entry, base));
            }
            Node::Group(children) => check_name(worker, key, first_id(children))?,
        }
    }
    let mut types: Vec<String> = Vec::new();
    let mut structs = false;
    for (_, entry, base) in &roots {
        for (part, key) in [("Input", "request"), ("Output", "response")] {
            let schema = entry.get(key).unwrap_or(&Json::Null);
            let root = schemas
                .root(schema)
                .ok_or_else(|| super::javascript::too_big(worker, id_of(entry)))?;
            let name = format!("{base}{part}");
            let (defs, shape) = namer.root(&name, &root.ty);
            if shape != Shape::Named(name.clone()) {
                types.push(String::new());
                types.extend(docs(root.doc.map(lines_of).unwrap_or_default(), pad));
                types.extend(alias(pad, &name, &rust_type(&shape)));
            }
            structs |= !defs.is_empty();
            for def in &defs {
                let doc = (def.name == name).then_some(root.doc).flatten();
                types.push(String::new());
                types.extend(definition(def, doc, pad));
            }
        }
    }
    let inner = format!("{pad}    ");
    if structs {
        out.push(format!("{pad}use ::serde::{{Deserialize, Serialize}};"));
        out.push(String::new());
    }
    out.extend([
        format!("{pad}/// The calls of `{shown}` with one client. See [`crate::with_client`]."),
        format!("{pad}#[derive(Clone, Copy)]"),
        format!("{pad}pub struct Calls<'a> {{"),
        format!("{inner}pub(crate) client: crate::client::Given<'a>,"),
        format!("{pad}}}"),
        String::new(),
    ]);
    // A module of groups only has no function that reads it.
    if !roots.is_empty() {
        out.extend([
            format!("{pad}/// The calls with the client of the code that runs now."),
            format!("{pad}const CURRENT: Calls<'static> = Calls {{"),
            format!("{inner}client: crate::client::Given::Current,"),
            format!("{pad}}};"),
            String::new(),
        ]);
    }
    out.push(format!("{pad}impl<'a> Calls<'a> {{"));
    let mut first = true;
    for (key, item) in node {
        if !first {
            out.push(String::new());
        }
        first = false;
        match item {
            Node::Function { entry, .. } => {
                let base = type_name(std::slice::from_ref(key));
                out.extend(call_docs(entry, &inner));
                out.extend(signature(
                    &inner,
                    &format!("pub async fn {key}("),
                    &["&self", &format!("input: {base}Input")],
                    &format!("crate::Result<{base}Output>"),
                ));
                out.extend(call_body(&format!("{inner}    "), id_of(entry)));
                out.push(format!("{inner}}}"));
            }
            Node::Group(_) => {
                out.push(format!(
                    "{inner}/// The calls of `{shown}::{key}` with the same client."
                ));
                out.extend(signature(
                    &inner,
                    &format!("pub fn {key}("),
                    &["&self"],
                    &format!("{key}::Calls<'a>"),
                ));
                out.extend([
                    format!("{inner}    {key}::Calls {{"),
                    format!("{inner}        client: self.client,"),
                    format!("{inner}    }}"),
                    format!("{inner}}}"),
                ]);
            }
        }
    }
    out.push(format!("{pad}}}"));
    for (key, item) in node {
        let Node::Function { entry, .. } = item else {
            continue;
        };
        let base = type_name(std::slice::from_ref(key));
        out.push(String::new());
        out.extend(call_docs(entry, pad));
        out.extend(signature(
            pad,
            &format!("pub async fn {key}("),
            &[&format!("input: {base}Input")],
            &format!("crate::Result<{base}Output>"),
        ));
        out.extend(chain(&inner, &format!("CURRENT.{key}(input)")));
        out.push(format!("{pad}}}"));
    }
    out.extend(types);
    for (key, item) in node {
        let Node::Group(children) = item else {
            continue;
        };
        let mut inside = path.to_vec();
        inside.push(key.clone());
        out.push(String::new());
        out.push(format!("{pad}/// The calls of `{}`.", inside.join("::")));
        out.push(format!("{pad}pub mod {key} {{"));
        module(worker, children, &inside, &inner, schemas, out)?;
        out.push(format!("{pad}}}"));
    }
    Ok(())
}

/// The comment of a call: its description, then its effects, grade and laws
/// in a text block (rustdoc joins the lines of a paragraph).
fn call_docs(entry: &super::super::json::Obj, pad: &str) -> Vec<String> {
    let lines = function_doc(entry);
    let split = lines.iter().rposition(String::is_empty).unwrap_or(0);
    let mut out: Vec<String> = lines[..split].to_vec();
    out.push(String::new());
    out.push("```text".into());
    out.extend(lines[split + 1..].iter().cloned());
    out.push("```".into());
    docs(out, pad)
}

/// `///` lines at `pad`.
fn docs(lines: Vec<String>, pad: &str) -> Vec<String> {
    lines
        .iter()
        .map(|line| match comment_text(line).as_str() {
            "" => format!("{pad}///"),
            text => format!("{pad}/// {text}"),
        })
        .collect()
}

fn lines_of(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// A function signature as `rustfmt` writes it: on one line when it fits;
/// else one parameter per line; then the `{` on its own line when the last
/// line does not fit: `rustfmt` counts its indent twice.
fn signature(pad: &str, head: &str, params: &[&str], result: &str) -> Vec<String> {
    let one = format!("{pad}{head}{}) -> {result} {{", params.join(", "));
    if one.chars().count() <= WIDTH {
        return vec![one];
    }
    let mut out = vec![format!("{pad}{head}")];
    out.extend(params.iter().map(|param| format!("{pad}    {param},")));
    let last = format!("{pad}) -> {result} {{");
    if pad.len() + last.chars().count() <= WIDTH {
        out.push(last);
    } else {
        out.push(format!("{pad}) -> {result}"));
        out.push(format!("{pad}{{"));
    }
    out
}

/// `crate::client::call(self.client, "<id>", input).await` as `rustfmt`
/// writes it: `.await` on its own line when the line is wider than [`WIDTH`],
/// the arguments on their own lines when they are wider than 60.
fn call_body(pad: &str, id: &str) -> Vec<String> {
    let id = rust_string(id);
    let args = format!("self.client, {id}, input");
    let one = format!("{pad}crate::client::call({args})");
    let width = one.chars().count();
    if args.chars().count() <= 60 && width <= WIDTH {
        return if width + ".await".len() <= WIDTH {
            vec![format!("{one}.await")]
        } else {
            vec![one, format!("{pad}    .await")]
        };
    }
    vec![
        format!("{pad}crate::client::call("),
        format!("{pad}    self.client,"),
        format!("{pad}    {id},"),
        format!("{pad}    input,"),
        format!("{pad})"),
        format!("{pad}.await"),
    ]
}

/// `<head>.await` as `rustfmt` writes a chain: on one line up to 60
/// characters, else one link per line.
fn chain(pad: &str, call: &str) -> Vec<String> {
    let one = format!("{call}.await");
    if one.chars().count() <= 60 {
        return vec![format!("{pad}{one}")];
    }
    let (head, rest) = call.split_once('.').unwrap_or((call, ""));
    vec![
        format!("{pad}{head}"),
        format!("{pad}    .{rest}"),
        format!("{pad}    .await"),
    ]
}

/// `pub type <name> = <ty>;`, broken after `=` when it is too wide.
fn alias(pad: &str, name: &str, ty: &str) -> Vec<String> {
    let one = format!("{pad}pub type {name} = {ty};");
    if one.chars().count() <= WIDTH {
        return vec![one];
    }
    vec![format!("{pad}pub type {name} ="), format!("{pad}    {ty};")]
}

/// A struct of serde for a def.
fn definition(def: &Def, doc: Option<&str>, pad: &str) -> Vec<String> {
    let inner = format!("{pad}    ");
    let mut out = docs(doc.map(lines_of).unwrap_or_default(), pad);
    out.push(format!(
        "{pad}#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]"
    ));
    out.push(format!("{pad}pub struct {} {{", def.name));
    let names = unique(def.fields.iter().map(|field| field_name(&field.key)), "_");
    for (field, name) in def.fields.iter().zip(names) {
        out.extend(docs(
            field.doc.as_deref().map(lines_of).unwrap_or_default(),
            &inner,
        ));
        if name != field.key {
            let line = format!("{inner}#[serde(rename = {})]", rust_string(&field.key));
            if line.chars().count() <= WIDTH {
                out.push(line);
            } else {
                out.push(format!("{inner}#[serde("));
                out.push(format!("{inner}    rename = {}", rust_string(&field.key)));
                out.push(format!("{inner})]"));
            }
        }
        let ty = field_type(field, &mut out, &inner);
        let line = format!("{inner}pub {name}: {ty},");
        if line.chars().count() <= WIDTH {
            out.push(line);
        } else {
            out.push(format!("{inner}pub {name}:"));
            out.push(format!("{inner}    {ty},"));
        }
    }
    out.push(format!("{pad}}}"));
    out
}

/// The type of a field; an optional one is an `Option` that a value of
/// none leaves out.
fn field_type(field: &DefField, out: &mut Vec<String>, pad: &str) -> String {
    if !field.optional {
        return rust_type(&field.shape);
    }
    out.push(format!(
        "{pad}#[serde(default, skip_serializing_if = \"Option::is_none\")]"
    ));
    match &field.shape {
        Shape::Nullable(_) => rust_type(&field.shape),
        shape => format!("Option<{}>", rust_type(shape)),
    }
}

/// The Rust type of a shape. A union, a type of no value and any JSON value
/// are a `serde_json::Value`.
fn rust_type(shape: &Shape) -> String {
    match shape {
        Shape::Unknown | Shape::Never | Shape::Union(_) => "::serde_json::Value".into(),
        Shape::Kind("string") => "String".into(),
        Shape::Kind("integer") => "i64".into(),
        Shape::Kind("number") => "f64".into(),
        Shape::Kind("boolean") => "bool".into(),
        Shape::Kind(_) => "()".into(),
        Shape::Literals(values) => match literal_kind(values) {
            Some(kind) => rust_type(&Shape::Kind(kind)),
            None => "::serde_json::Value".into(),
        },
        Shape::Array(item) => format!("Vec<{}>", rust_type(item)),
        Shape::Map(value) => format!("::std::collections::BTreeMap<String, {}>", rust_type(value)),
        Shape::Named(name) => name.clone(),
        Shape::Nullable(inner) => format!("Option<{}>", rust_type(inner)),
    }
}

/// The name of a field from a key: ASCII, in snake case (`lastReloadError` is
/// `last_reload_error`), a keyword with `_` after it.
fn field_name(key: &str) -> String {
    let mut out = String::new();
    let mut previous: Option<char> = None;
    for c in key.chars() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase()
                && previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
            {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
        previous = Some(c);
    }
    let mut name = out.trim_matches('_').to_string();
    if name.is_empty() {
        name = "value".into();
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    if KEYWORDS.contains(&name.as_str()) || RESERVED.contains(&name.as_str()) {
        name.push('_');
    }
    name
}

/// A text as a Rust string literal. The characters that change the direction
/// of text are escaped: Rust refuses them in a literal.
pub(crate) fn rust_string(text: &str) -> String {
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
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The rules of a type in Rust: two types are one when their shapes are one.
struct RustLang;

impl super::schema::Lang for RustLang {
    fn key(&self, ty: &super::schema::Ty) -> String {
        format!("{ty:?}")
    }

    fn literal_len(&self, value: &Json) -> usize {
        match value {
            Json::String(text) => rust_string(text).len(),
            other => format!("{other:?}").len(),
        }
    }
}

fn joined(lines: &[String]) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

// ---------------------------------------------------------------------------
// The common files
// ---------------------------------------------------------------------------

/// `Cargo.toml`: the crate, with the requirement of `iii-sdk`.
fn manifest(sdk: &toml::Value) -> String {
    format!(
        "# {GENERATED}\n\n[package]\nname = \"worker-clients\"\nversion = \"0.0.0\"\n\
         edition = \"2021\"\npublish = false\ndescription = \"The typed calls of the workers of \
         the compose file.\"\n\n[lib]\npath = \"src/lib.rs\"\n# The comments are the effects of \
         each call, not code to test.\ndoctest = false\n\n[dependencies]\niii-sdk = {sdk}\n\
         serde = {{ version = \"1\", features = [\"derive\"] }}\nserde_json = \"1\"\n"
    )
}

/// `src/lib.rs`: a module per name, `with_client`, `Clients` and `Result`.
fn lib(modules: &[&str]) -> String {
    let mut lines = vec![
        format!("// {GENERATED}"),
        String::new(),
        "//! The typed calls of the workers of the compose file: a module per worker.".into(),
        "//!".into(),
        "//! A call with no client takes the client of the code that runs now".into(),
        "//! (`iii_sdk::current_client()`): in a handler, the client of the handler; else the only"
            .into(),
        "//! client of the process. `with_client(&client)` gives the calls with that client."
            .into(),
    ];
    if modules.is_empty() {
        lines.push(String::new());
        lines.push("#![allow(dead_code)]".into());
    }
    lines.push(String::new());
    lines.push("mod client;".into());
    if !modules.is_empty() {
        lines.push(String::new());
    }
    for module in modules {
        // A name out of ASCII needs the path of its file.
        if !module.is_ascii() {
            lines.push(format!(
                "#[path = {}]",
                rust_string(&format!("{module}.rs"))
            ));
        }
        lines.push(format!("pub mod {module};"));
    }
    lines.extend([
        String::new(),
        "/// The result of a call: its output, or the error of the SDK.".into(),
        "pub type Result<T> = ::std::result::Result<T, ::iii_sdk::Error>;".into(),
        String::new(),
        "/// The calls of each worker with this client, and no other:".into(),
        "/// `with_client(&client).state().set(input).await`.".into(),
        "pub fn with_client(client: &::iii_sdk::IIIClient) -> Clients<'_> {".into(),
        "    Clients {".into(),
        "        client: client::Given::Client(client),".into(),
        "    }".into(),
        "}".into(),
        String::new(),
        "/// The calls of each worker with one client. See [`with_client`].".into(),
        "#[derive(Clone, Copy)]".into(),
        "pub struct Clients<'a> {".into(),
        "    client: client::Given<'a>,".into(),
        "}".into(),
        String::new(),
    ]);
    if modules.is_empty() {
        lines.push("impl<'a> Clients<'a> {}".into());
    } else {
        lines.push("impl<'a> Clients<'a> {".into());
        for (at, module) in modules.iter().enumerate() {
            if at > 0 {
                lines.push(String::new());
            }
            lines.push(format!("    /// The calls of `{module}`."));
            lines.extend(signature(
                "    ",
                &format!("pub fn {module}("),
                &["&self"],
                &format!("{module}::Calls<'a>"),
            ));
            lines.extend([
                format!("        {module}::Calls {{"),
                "            client: self.client,".into(),
                "        }".into(),
                "    }".into(),
            ]);
        }
        lines.push("}".into());
    }
    joined(&lines)
}

/// `src/client.rs`: where a call gets its client.
const CLIENT: &str = r#"// iii:generated by fx::generate. Do not edit.

//! The client of a call: the iii client of the code that runs now, or a given one.

/// Where a call gets its client.
#[derive(Clone, Copy)]
pub(crate) enum Given<'a> {
    /// The client of the code that runs now: `iii_sdk::current_client()`.
    Current,
    /// This client, and no other.
    Client(&'a ::iii_sdk::IIIClient),
}

/// Calls `function_id` with the client of `given`: the input and the output go as JSON.
pub(crate) async fn call<In, Out>(
    given: Given<'_>,
    function_id: &str,
    input: In,
) -> crate::Result<Out>
where
    In: ::serde::Serialize,
    Out: ::serde::de::DeserializeOwned,
{
    let serde = |error: ::serde_json::Error| ::iii_sdk::Error::Serde(error.to_string());
    let payload = ::serde_json::to_value(input).map_err(serde)?;
    let request = ::iii_sdk::CallRequest::new(function_id, payload);
    let output = match given {
        Given::Current => ::iii_sdk::current_client()?.call(request).await?,
        Given::Client(client) => client.call(request).await?,
    };
    ::serde_json::from_value(output).map_err(serde)
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_name_is_snake_case_ascii() {
        assert_eq!(field_name("lastReloadError"), "last_reload_error");
        assert_eq!(field_name("a-b"), "a_b");
        assert_eq!(field_name("type"), "type_");
        assert_eq!(field_name("try"), "try_");
        assert_eq!(field_name("1x"), "_1x");
        assert_eq!(field_name("café"), "caf");
        assert_eq!(field_name("名前"), "value");
        assert_eq!(field_name("URL"), "url");
    }

    #[test]
    fn a_string_of_a_worker_stays_a_string() {
        assert_eq!(
            rust_string("a\"b\\c\n\u{202e}"),
            "\"a\\\"b\\\\c\\n\\u{202e}\""
        );
    }

    #[test]
    fn a_wide_signature_breaks_as_rustfmt_breaks_it() {
        let short = signature(
            "    ",
            "pub async fn set(",
            &["&self", "input: SetInput"],
            "crate::Result<SetOutput>",
        );
        assert_eq!(
            short,
            ["    pub async fn set(&self, input: SetInput) -> crate::Result<SetOutput> {"]
        );
        let long = "x".repeat(60);
        let wide = signature(
            "",
            &format!("pub async fn {long}("),
            &["input: AInput"],
            "crate::Result<AOutput>",
        );
        assert_eq!(wide.len(), 3, "{wide:?}");
        assert_eq!(wide[2], ") -> crate::Result<AOutput> {");
        let lines = |pad: usize, last: usize| {
            let result = "R".repeat(last - pad - ") ->  {".len());
            signature(&" ".repeat(pad), &long, &["input: AInput"], &result).len()
        };
        assert_eq!((lines(0, 100), lines(0, 101)), (3, 4));
        assert_eq!((lines(12, 88), lines(12, 89)), (3, 4));
    }

    #[test]
    fn a_wide_call_breaks_as_rustfmt_breaks_it() {
        let id = "directory::agents::functions::remove";
        let pad = " ".repeat(16);
        assert_eq!(
            call_body(&pad, id),
            [
                format!("{pad}crate::client::call(self.client, \"{id}\", input)"),
                format!("{pad}    .await"),
            ]
        );
        assert_eq!(call_body(&" ".repeat(12), id).len(), 1);
        assert_eq!(call_body("", &"a".repeat(40)).len(), 6);
    }

    #[test]
    fn a_module_of_groups_has_no_current_calls() {
        // Nothing reads the constant there: a warning of each build of the worker.
        let interface = |id: &str| Interface {
            worker: "w".into(),
            shown: "w/interface.json".into(),
            sha256: "ab".into(),
            value: Json::from(&serde_json::json!({ "functions": [{ "id": id }] }))
                .as_obj()
                .cloned()
                .expect("an object"),
        };
        for (id, constants) in [("w::state::get", 1), ("w::get", 1), ("w::a::b::get", 1)] {
            let (files, _) = worker_files(&interface(id)).expect("the files");
            let text = &files[0].text;
            assert_eq!(text.matches("const CURRENT: ").count(), constants, "{text}");
        }
    }
}
