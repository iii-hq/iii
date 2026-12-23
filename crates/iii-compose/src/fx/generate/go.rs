// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Go library: the module `worker-clients`.
//!
//! ```text
//! go.mod                 the module: the Go SDK at the version of the Go workers
//! client/client.go       the client of a call: iii.CurrentClient(ctx), or the given one
//! <worker>/<package>.go  the calls of a container: state.Set(ctx, input)
//! ```
//!
//! A package per container of the compose file, in the folder of its key; the
//! package name is the key in lower case with each character that is not a
//! letter or a digit left out (`iii-http` is `iiihttp`). The name of a call is
//! the names of its id after the first, joined (`http::webhook-listener::status`
//! is `WebhookListenerStatus`). The text is in the style of `gofmt`.

use std::path::Path;

use super::super::error::FxError;
use super::super::json::{Json, Obj};
use super::calls;
use super::schema::{Lang, Schemas, Ty};
use super::select::Interface;
use super::text::{
    GENERATED, comment_text, function_doc, header, id_of, public_functions, worker_line,
};
use super::typed::{Def, DefField, Namer, Shape, is_identifier, literal_kind, type_name, unique};
use super::{Exports, File, Found, Writer, files_in, found_by_header, shell_word};
use crate::config::ComposeFile;

/// The language of [`binding_names`](super::super::target::binding_names).
const NAMES: &str = "go";

/// The module of the library.
pub const MODULE: &str = "worker-clients";

/// The `go` line of `go.mod`: the first Go with generics and the toolchain
/// line. The Go SDK asks for its own.
const GO: &str = "1.21";

/// The keywords of Go: no package can have one as its name.
const KEYWORDS: [&str; 25] = [
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "type",
    "var",
];

/// The folders that the go command reads in another way: no package can be in one.
const FOLDERS: [&str; 4] = ["internal", "vendor", "testdata", "main"];

/// The names of each package that no call or type can have.
const FIXED: [&str; 2] = ["Calls", "With"];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The Go writer.
pub struct Go;

impl Writer for Go {
    fn existing(
        &self,
        folder: &Path,
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Found, FxError> {
        let mut paths = Vec::new();
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Found::default());
            }
            Err(error) => return Err(bad(format!("cannot read {}: {error}", folder.display()))),
        };
        let mut dirs: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "client")
            .collect();
        dirs.sort();
        for dir in dirs {
            paths.extend(files_in(folder, &dir, &|name| name.ends_with(".go"))?);
        }
        found_by_header(folder, &paths, shown_file)
    }

    fn worker_files(&self, interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
        let (file, package) = worker_file(interface)?;
        Ok((
            vec![file],
            Exports {
                calls: vec![vec![package]],
                types: Vec::new(),
            },
        ))
    }

    fn kept_exports(
        &self,
        _folder: &Path,
        worker: &str,
        _files: &[String],
        _shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Exports, FxError> {
        Ok(Exports {
            calls: vec![vec![package_of(worker)]],
            types: Vec::new(),
        })
    }

    /// One package name, one container: `foo-bar` and `foobar` both give
    /// `foobar`, and a file that imports both must rename one.
    fn clash(&self, first: &str, worker: &str, names: &[String]) -> String {
        let name = names.concat();
        format!(
            "`{first}` and `{worker}` both give the Go package `{name}`: the library has one \
             package of a name. Give one of the containers another key."
        )
    }

    fn common_files(
        &self,
        compose: &ComposeFile,
        _folder: &Path,
        _workers: &[(String, Exports)],
    ) -> Result<(Vec<File>, Vec<String>), FxError> {
        let (version, warnings) = super::sdk::go_requirement(compose)?;
        Ok((
            vec![
                File {
                    name: "go.mod".into(),
                    text: format!(
                        "// {GENERATED}\n\nmodule {MODULE}\n\ngo {GO}\n\nrequire {} {version}\n",
                        super::sdk::GO_MODULE
                    ),
                },
                File {
                    name: "client/client.go".into(),
                    text: CLIENT.into(),
                },
            ],
            warnings,
        ))
    }

    fn marker(&self) -> &'static str {
        "go.mod"
    }

    fn installs_in(&self, language: &str) -> bool {
        language == "go"
    }

    fn install(&self, path: &str, windows: bool) -> String {
        format!(
            "go mod edit -require={MODULE}@v0.0.0 {}",
            shell_word(&format!("-replace={MODULE}={path}"), windows)
        )
    }
}

/// The package name of a container key: `iii-http` is `iiihttp`.
pub fn package_of(worker: &str) -> String {
    worker
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The package of a container that Go can import, else why not.
fn check_package(worker: &str) -> Result<String, FxError> {
    let package = package_of(worker);
    let why = if package.is_empty() || package.starts_with(|c: char| c.is_ascii_digit()) {
        Some(format!(
            "its package name `{package}` does not start with a letter"
        ))
    } else if KEYWORDS.contains(&package.as_str()) {
        Some(format!("its package name `{package}` is a keyword of Go"))
    } else if FOLDERS.contains(&worker.to_ascii_lowercase().as_str())
        || FOLDERS.contains(&package.as_str())
    {
        Some("the go command reads that folder or package in another way".to_string())
    } else if worker.ends_with('.') {
        Some("a folder of a Go import path does not end with `.`".to_string())
    } else if super::rust::WINDOWS.contains(
        &worker
            .split('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
    ) {
        Some("Windows does not give a folder that name".to_string())
    } else {
        None
    };
    match why {
        Some(why) => Err(bad(format!(
            "the container `{worker}` cannot have a Go package: {why}. Give it another key."
        ))),
        None => Ok(package),
    }
}

/// The name of the Go function of an id: the names after the first, joined,
/// or the only name.
fn call_name(worker: &str, entry: &Obj) -> Result<String, FxError> {
    let id = id_of(entry);
    let names = calls::names_of(worker, id, NAMES)?;
    let name = match names.split_first() {
        Some((only, [])) => only.clone(),
        Some((_, rest)) => rest.concat(),
        None => String::new(),
    };
    let exported = name.chars().next().is_some_and(char::is_uppercase);
    if !exported || !is_identifier(&name) {
        return Err(bad(format!(
            "`{worker}`: `{id}` gives the Go name `{name}`, which Go does not export: the name \
             of a call starts with an upper case letter."
        )));
    }
    Ok(name)
}

/// The file of a container: `<key>/<package>.go`, and its package name.
fn worker_file(interface: &Interface) -> Result<(File, String), FxError> {
    let worker = &interface.worker;
    let package = check_package(worker)?;
    let mut namer = Namer::new(false);
    for name in FIXED {
        namer.reserve(name);
    }
    let mut functions: Vec<(&Obj, String)> = Vec::new();
    for entry in public_functions(&interface.value) {
        functions.push((entry, call_name(worker, entry)?));
    }
    // Each name of the package once: the calls, then the types of each call.
    for (entry, name) in &functions {
        let mut names = vec![name.clone()];
        names.extend(
            ["Input", "Output"]
                .map(|part| format!("{}{part}", type_name(std::slice::from_ref(name)))),
        );
        for name in names {
            if namer.is_taken(&name) {
                return Err(bad(format!(
                    "`{worker}`: `{}` gives the Go name `{name}`, the name of another call or \
                     type of the package `{package}`.",
                    id_of(entry)
                )));
            }
            namer.reserve(&name);
        }
    }
    let mut schemas = Schemas::new(&GoLang);
    let mut lines: Vec<String> = header(&[interface])
        .iter()
        .chain([&worker_line(worker)])
        .map(|line| format!("// {}", comment_text(line)))
        .collect();
    lines.push("// Code generated by fx::generate. DO NOT EDIT.".into());
    lines.push(String::new());
    lines.push(format!(
        "// Package {package} has the calls of the worker `{}`: {package}.Name(ctx, input), or",
        comment_text(worker)
    ));
    lines.push(format!("// {package}.With(client).Name(ctx, input)."));
    lines.push(format!("package {package}"));
    lines.push(String::new());
    if functions.is_empty() {
        lines.push(format!("import \"{}\"", super::sdk::GO_MODULE));
    } else {
        lines.extend([
            "import (".to_string(),
            "\t\"context\"".into(),
            String::new(),
            format!("\t\"{}\"", super::sdk::GO_MODULE),
            format!("\t\"{MODULE}/client\""),
            ")".into(),
        ]);
    }
    lines.extend([
        String::new(),
        "// Calls are the calls of the package with one client. See [With].".into(),
        "type Calls struct {".into(),
        "\tclient *iii.Client".into(),
        "}".into(),
        String::new(),
        "// With gives the calls of the package with this client, and no other.".into(),
        "func With(c *iii.Client) Calls {".into(),
        "\treturn Calls{client: c}".into(),
        "}".into(),
    ]);
    let mut types = Vec::new();
    for (entry, name) in &functions {
        let base = type_name(std::slice::from_ref(name));
        let doc = call_doc(entry);
        lines.push(String::new());
        lines.extend(doc.iter().cloned());
        lines.extend([
            format!("func {name}(ctx context.Context, input {base}Input) ({base}Output, error) {{"),
            format!("\treturn Calls{{}}.{name}(ctx, input)"),
            "}".into(),
            String::new(),
            format!("// {name} is [{name}] with the client of c."),
            format!(
                "func (c Calls) {name}(ctx context.Context, input {base}Input) ({base}Output, error) {{"
            ),
            format!(
                "\treturn client.Call[{base}Output](ctx, c.client, {}, input)",
                go_string(id_of(entry))
            ),
            "}".into(),
        ]);
        for (part, key) in [("Input", "request"), ("Output", "response")] {
            let schema = entry.get(key).unwrap_or(&Json::Null);
            let root = schemas
                .root(schema)
                .ok_or_else(|| super::javascript::too_big(worker, id_of(entry)))?;
            let type_name = format!("{base}{part}");
            let ty = go_root(&root.ty);
            let (defs, shape) = namer.root(&type_name, &ty);
            let doc = paragraph(root.doc, "");
            if shape != Shape::Named(type_name.clone()) {
                types.push(String::new());
                types.extend(doc.iter().cloned());
                types.push(format!("type {type_name} = {}", go_type(&shape, false)));
            }
            for def in &defs {
                types.push(String::new());
                if def.name == type_name {
                    types.extend(doc.iter().cloned());
                }
                types.extend(definition(def));
            }
        }
    }
    lines.extend(types);
    let mut text = lines.join("\n");
    text.push('\n');
    Ok((
        File {
            name: format!("{worker}/{package}.go"),
            text,
        },
        package,
    ))
}

/// The type of a root, with each object whose keys a json tag cannot name
/// as a map: Go reads it, and writes it, as JSON.
fn go_root(ty: &Ty) -> Ty {
    match ty {
        Ty::Object(fields) if fields.iter().any(|field| !valid_tag(&field.key)) => {
            Ty::Record(Box::new(Ty::Unknown))
        }
        Ty::Object(fields) => Ty::Object(
            fields
                .iter()
                .map(|field| super::schema::Field {
                    ty: go_root(&field.ty),
                    ..field.clone()
                })
                .collect(),
        ),
        Ty::Array(item) => Ty::Array(Box::new(go_root(item))),
        Ty::Record(value) => Ty::Record(Box::new(go_root(value))),
        Ty::Union(types) => Ty::Union(types.iter().map(go_root).collect()),
        Ty::Intersection(types) => Ty::Intersection(types.iter().map(go_root).collect()),
        other => other.clone(),
    }
}

/// A key that `encoding/json` reads from a tag: letters, digits and
/// ``!#$%&()*+-./:;<=>?@[]^_{|}~`` and space.
fn valid_tag(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || "!#$%&()*+-./:;<=>?@[]^_{|}~ ".contains(c))
}

/// The comment of a call: its description as one paragraph, then its
/// effects and grade as a block that `gofmt` keeps as it is.
fn call_doc(entry: &Obj) -> Vec<String> {
    let lines = function_doc(entry);
    let split = lines.iter().rposition(String::is_empty).unwrap_or(0);
    let description = lines[..split].join("\n");
    let mut out = paragraph(Some(&description), "");
    out.push("//".into());
    out.extend(
        lines[split + 1..]
            .iter()
            .map(|line| format!("//\t{}", comment_text(line))),
    );
    out
}

/// A text as one paragraph of `//` lines at `pad`: `gofmt` makes a heading,
/// a list or a block of code of a doc comment with more paragraphs, or with
/// a line that starts with a space.
fn paragraph(text: Option<&str>, pad: &str) -> Vec<String> {
    text.into_iter()
        .flat_map(str::lines)
        .map(|line| comment_text(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .map(|line| format!("{pad}// {line}"))
        .collect()
}

/// A struct for a def, with its fields aligned as `gofmt` aligns them: in
/// each run of field lines with no comment between them.
fn definition(def: &Def) -> Vec<String> {
    if def.fields.is_empty() {
        return vec![format!("type {} struct{{}}", def.name)];
    }
    let mut out = vec![format!("type {} struct {{", def.name)];
    let names = unique(def.fields.iter().map(|field| field_name(&field.key)), "");
    let mut run: Vec<[String; 3]> = Vec::new();
    for (field, name) in def.fields.iter().zip(names) {
        let doc = paragraph(field.doc.as_deref(), "\t");
        if !doc.is_empty() {
            flush(&mut run, &mut out);
            out.extend(doc);
        }
        let ty = field_type(field);
        let key = if field.key == "-" { "-," } else { &field.key };
        let tag = if field.optional {
            format!("`json:\"{key},omitempty\"`")
        } else {
            format!("`json:\"{key}\"`")
        };
        run.push([name, ty, tag]);
    }
    flush(&mut run, &mut out);
    out.push("}".into());
    out
}

/// The type of a field. An optional field is a pointer when its zero value
/// is a value: `omitempty` leaves out a nil pointer and keeps `""`, `0`, and
/// an empty array or map that it points to.
fn field_type(field: &DefField) -> String {
    let value = match &field.shape {
        Shape::Nullable(inner) => inner.as_ref(),
        shape => shape,
    };
    match value {
        Shape::Array(_) | Shape::Map(_) if field.optional => format!("*{}", go_type(value, false)),
        _ if field.optional && !matches!(field.shape, Shape::Nullable(_)) => {
            go_type(&field.shape, true)
        }
        _ => go_type(&field.shape, false),
    }
}

/// The lines of a run of fields, each column as wide as its widest cell.
fn flush(run: &mut Vec<[String; 3]>, out: &mut Vec<String>) {
    let width = |at: usize| {
        run.iter()
            .map(|cells| cells[at].chars().count())
            .max()
            .unwrap_or(0)
    };
    let (name, ty) = (width(0), width(1));
    for [field, kind, tag] in run.drain(..) {
        let pad_name = " ".repeat(name - field.chars().count() + 1);
        let pad_type = " ".repeat(ty - kind.chars().count() + 1);
        out.push(format!("\t{field}{pad_name}{kind}{pad_type}{tag}"));
    }
}

/// The Go type of a shape. `optional`: the field can be left out, so a value
/// that has a zero is a pointer.
fn go_type(shape: &Shape, optional: bool) -> String {
    let pointer = |inner: String| format!("*{inner}");
    match shape {
        Shape::Unknown | Shape::Never | Shape::Union(_) | Shape::Kind("null") => "any".into(),
        Shape::Kind(kind) => {
            let base = match *kind {
                "string" => "string",
                "integer" => "int64",
                "number" => "float64",
                _ => "bool",
            };
            if optional {
                pointer(base.into())
            } else {
                base.into()
            }
        }
        Shape::Literals(values) => match literal_kind(values) {
            Some(kind) => go_type(&Shape::Kind(kind), optional),
            None => "any".into(),
        },
        Shape::Array(item) => format!("[]{}", go_type(item, false)),
        Shape::Map(value) => format!("map[string]{}", go_type(value, false)),
        Shape::Named(name) if optional => pointer(name.clone()),
        Shape::Named(name) => name.clone(),
        Shape::Nullable(inner) => go_type(inner, true),
    }
}

/// The name of a field from a key: exported, ASCII letters and digits in
/// Pascal case, `X` before a name that does not start with a letter.
fn field_name(key: &str) -> String {
    let name = super::typed::type_part(key);
    match name.chars().next() {
        Some(first) if first.is_uppercase() => name,
        _ => format!("X{name}"),
    }
}

/// A text as a Go string literal. Go refuses a byte order mark in a file, a
/// string included.
fn go_string(text: &str) -> String {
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

/// The rules of a type in Go.
struct GoLang;

impl Lang for GoLang {
    fn key(&self, ty: &Ty) -> String {
        format!("{ty:?}")
    }

    fn literal_len(&self, value: &Json) -> usize {
        match value {
            Json::String(text) => go_string(text).len(),
            other => format!("{other:?}").len(),
        }
    }
}

/// `client/client.go`: where a call gets its client.
const CLIENT: &str = "// iii:generated by fx::generate. Do not edit.
// Code generated by fx::generate. DO NOT EDIT.

// Package client gives a call its iii client: the client of the code that runs
// now, or a given one.
package client

import (
\t\"context\"
\t\"encoding/json\"

\t\"github.com/iii-hq/iii/sdk/packages/go/iii\"
)

// Call calls functionID with c, or with the client of the code that runs now
// (iii.CurrentClient) when c is nil. The input and the output go as JSON.
func Call[Out any](ctx context.Context, c *iii.Client, functionID string, input any) (Out, error) {
\tvar out Out
\tif c == nil {
\t\tcurrent, err := iii.CurrentClient(ctx)
\t\tif err != nil {
\t\t\treturn out, err
\t\t}
\t\tc = current
\t}
\tpayload, err := json.Marshal(input)
\tif err != nil {
\t\treturn out, err
\t}
\traw, err := c.Call(ctx, iii.CallRequest{FunctionID: functionID, Payload: payload})
\tif err != nil {
\t\treturn out, err
\t}
\tif len(raw) == 0 {
\t\treturn out, nil
\t}
\terr = json.Unmarshal(raw, &out)
\treturn out, err
}
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_key_gives_its_package_name() {
        assert_eq!(package_of("iii-http"), "iiihttp");
        assert_eq!(package_of("State.V2"), "statev2");
        assert!(check_package("go").is_err());
        assert!(check_package("1x").is_err());
        assert!(check_package("internal").is_err());
        assert!(check_package("a.").is_err());
        assert!(check_package("con").is_err());
        assert_eq!(check_package("iii-http").expect("a package"), "iiihttp");
    }

    #[test]
    fn a_key_that_a_tag_cannot_name_makes_the_object_a_map() {
        assert!(valid_tag("a-b.c"));
        assert!(!valid_tag("a,b"));
        assert!(!valid_tag("a\"b"));
        assert!(!valid_tag(""));
        let ty = Ty::Object(vec![super::super::schema::Field {
            key: "a,b".into(),
            optional: false,
            doc: None,
            ty: Ty::Kind("string"),
        }]);
        assert_eq!(go_root(&ty), Ty::Record(Box::new(Ty::Unknown)));
    }

    #[test]
    fn an_optional_array_or_map_is_a_pointer_so_an_empty_one_is_sent() {
        let field = |optional: bool, shape: Shape| super::super::typed::DefField {
            key: "items".into(),
            doc: None,
            optional,
            shape,
        };
        let array = Shape::Array(Box::new(Shape::Kind("string")));
        let map = Shape::Map(Box::new(Shape::Kind("integer")));
        let nullable = Shape::Nullable(Box::new(array.clone()));
        assert_eq!(field_type(&field(true, array.clone())), "*[]string");
        assert_eq!(field_type(&field(true, map.clone())), "*map[string]int64");
        assert_eq!(field_type(&field(true, nullable.clone())), "*[]string");
        assert_eq!(field_type(&field(false, array)), "[]string");
        assert_eq!(field_type(&field(false, map)), "map[string]int64");
        assert_eq!(field_type(&field(false, nullable)), "[]string");
        assert_eq!(field_type(&field(true, Shape::Kind("string"))), "*string");
        assert_eq!(field_type(&field(true, Shape::Unknown)), "any");
    }

    #[test]
    fn fields_align_in_runs_with_no_comment() {
        let field = |key: &str, doc: Option<&str>| super::super::typed::DefField {
            key: key.into(),
            doc: doc.map(str::to_string),
            optional: false,
            shape: Shape::Kind("string"),
        };
        let def = Def {
            name: "A".into(),
            doc: None,
            fields: vec![field("a", None), field("bcd", None), field("e", Some("x"))],
        };
        assert_eq!(
            definition(&def),
            [
                "type A struct {",
                "\tA   string `json:\"a\"`",
                "\tBcd string `json:\"bcd\"`",
                "\t// x",
                "\tE string `json:\"e\"`",
                "}"
            ]
        );
    }

    #[test]
    fn the_install_quotes_the_replace_as_one_word() {
        assert_eq!(
            Go.install("../../worker-clients/go", false),
            "go mod edit -require=worker-clients@v0.0.0 -replace=worker-clients=../../worker-clients/go"
        );
        assert_eq!(
            Go.install("./my lib/go", false),
            "go mod edit -require=worker-clients@v0.0.0 '-replace=worker-clients=./my lib/go'"
        );
        assert_eq!(
            Go.install("./my lib/go", true),
            "go mod edit -require=worker-clients@v0.0.0 \"-replace=worker-clients=./my lib/go\""
        );
    }

    #[test]
    fn a_string_of_a_worker_stays_a_string() {
        assert_eq!(go_string("a\"\u{feff}"), "\"a\\\"\\ufeff\"");
    }
}
