// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The JavaScript library: ES modules with `.d.ts` types. It imports nothing:
//! the SDK of the process gives the client through `globalThis`.
//!
//! ```text
//! package.json            the package `worker-clients`
//! client.js               currentClient(): globalThis[Symbol.for('iii-sdk.current-client')]()
//! index.js, index.d.ts    each worker file, and withClient(client)
//! <worker>.js, .d.ts      one typed call per public function, its Input and Output types
//! ```
//!
//! The names of a call are the names that the scan reads: `state::list_keys`
//! is `state.listKeys` (see [`binding_names`]). The other names of a module
//! start with `__iii_`, which no call name starts with.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use super::super::error::FxError;
use super::super::json::Json;
use super::super::target::{binding_names, pascal};
use super::calls::{self, Node};
use super::schema::{Lang, MAX_NODES, MAX_TEXT, Schemas, Ty};
use super::select::Interface;
use super::text::{function_doc, header, id_of, public_functions};
use super::{Exports, File, Found, Writer, is_generated, shell_word};
use crate::config::ComposeFile;

/// The language of [`binding_names`] for this library.
const NAMES: &str = "typescript";

/// The key of `globalThis` where the SDK puts its `currentClient`.
const CURRENT_CLIENT: &str = "iii-sdk.current-client";

/// The start of each name of a worker module that is not a call: a call name
/// cannot start with it, so `calls::save` is a call like any other.
const INTERNAL: &str = "__iii_";

/// The function of a worker module that gives its calls, and the import of
/// `currentClient` there.
const CALLS: &str = "__iii_calls";
const CURRENT: &str = "__iii_currentClient";

/// The function of the index that puts the calls of workers in one object,
/// and the start of the name of each such object.
const MERGED: &str = "__iii_merged";
const SHARED: &str = "__iii_shared";

/// The `Client` type of a `.d.ts`: what a call needs of an iii client.
const CLIENT_TYPE: &str = "interface Client {\n  call(request: { function_id: string; payload: unknown }): Promise<unknown>\n}";

/// A JavaScript name, as a binding or a property with no quotes.
static IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_$][A-Za-z0-9_$]*$").expect("a valid regex"));

/// The words that cannot name a binding of a module, and the name of the index.
const RESERVED: &[&str] = &[
    "arguments",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "eval",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
    // The names that the index exports.
    "withClient",
    "Client",
];

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The schemas of a worker expand past the budget, at the function `id`.
pub(crate) fn too_big(worker: &str, id: &str) -> FxError {
    bad(format!(
        "`{worker}`: the schemas of its functions expand to more than {MAX_NODES} types \
         or {MAX_TEXT} bytes of names and comments, at `{id}`: a `$ref` expands again at \
         each use. Make the schemas smaller."
    ))
}

/// The worker of a file of the folder, `state.js` or `state.d.ts`, when it is
/// not a common file.
pub fn worker_of(file_name: &str) -> Option<&str> {
    let worker = file_name
        .strip_suffix(".d.ts")
        .or_else(|| file_name.strip_suffix(".js"))?;
    (!super::select::COMMON.contains(&worker) && !worker.is_empty()).then_some(worker)
}

/// The files of a worker in the folder.
pub fn files_of(worker: &str) -> [String; 2] {
    [format!("{worker}.js"), format!("{worker}.d.ts")]
}

/// The JavaScript writer.
pub struct JavaScript;

impl Writer for JavaScript {
    /// The workers with a file in the library now (`<key>.js` or `<key>.d.ts`),
    /// and a warning for each such file that the generator did not write.
    fn existing(
        &self,
        folder: &Path,
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Found, FxError> {
        let mut found = Found::default();
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
            Err(error) => {
                return Err(bad(format!("cannot read {}: {error}", folder.display())));
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(worker) = worker_of(&name) else {
                continue;
            };
            let bytes = std::fs::read(entry.path())
                .map_err(|error| bad(format!("cannot read {}: {error}", shown_file(&name))))?;
            if is_generated(&name, &bytes) {
                found
                    .workers
                    .entry(worker.to_string())
                    .or_default()
                    .push(name);
            } else {
                found.warnings.push(format!(
                    "{} has no iii:generated header: fx::generate leaves it as it is, and the index does not export it.",
                    shown_file(&name)
                ));
            }
        }
        // `<key>.js`, then `<key>.d.ts`: the order of `files_of`.
        for files in found.workers.values_mut() {
            files.sort_by_key(|name| name.ends_with(".d.ts"));
        }
        found.warnings.sort();
        Ok(found)
    }

    fn worker_files(&self, interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
        worker_files(interface)
    }

    /// The index imports both files of a worker, so each must be there, with
    /// the iii:generated header.
    fn kept_exports(
        &self,
        folder: &Path,
        worker: &str,
        _files: &[String],
        shown_file: &dyn Fn(&str) -> String,
    ) -> Result<Exports, FxError> {
        let read = |name: &str| {
            let problem = match std::fs::read(folder.join(name)) {
                Ok(bytes) if is_generated(name, &bytes) => {
                    return Ok(String::from_utf8_lossy(&bytes).into_owned());
                }
                Ok(_) => "has no iii:generated header",
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => "is not there",
                Err(error) => {
                    return Err(bad(format!("cannot read {}: {error}", shown_file(name))));
                }
            };
            Err(bad(format!(
                "`{worker}` stays in the library, and {} {problem}: the index imports both files \
                 of a worker. Name `{worker}` to make its files again, or remove its other file.",
                shown_file(name)
            )))
        };
        let [js, ts] = files_of(worker);
        let (js, ts) = (read(&js)?, read(&ts)?);
        Ok(exports_on_disk(&js, &ts))
    }

    fn clash(&self, first: &str, worker: &str, names: &[String]) -> String {
        format!(
            "`{first}` and `{worker}` both give `{}`: the index exports one name once.",
            names.join(".")
        )
    }

    fn common_files(
        &self,
        compose: &ComposeFile,
        _folder: &Path,
        workers: &[(String, Exports)],
    ) -> Result<(Vec<File>, Vec<String>), FxError> {
        Ok((common_files(workers), super::sdk::node_warnings(compose)))
    }

    fn marker(&self) -> &'static str {
        "index.js"
    }

    fn installs_in(&self, language: &str) -> bool {
        matches!(language, "javascript" | "typescript")
    }

    fn install(&self, path: &str, windows: bool) -> String {
        format!("npm install {}", shell_word(path, windows))
    }
}

// ---------------------------------------------------------------------------
// The files of a worker
// ---------------------------------------------------------------------------

/// The start of the type names of a call: `StateListKeys` of `state.listKeys`.
/// A name that would start with a digit starts with `_`.
fn type_base(names: &[String]) -> String {
    let base: String = names.iter().map(|name| pascal(name)).collect();
    match base.chars().next() {
        Some(first) if !first.is_alphabetic() && first != '_' => format!("_{base}"),
        _ => base,
    }
}

/// The two files of a worker, `<worker>.js` and `<worker>.d.ts`, and the
/// names that they export.
pub fn worker_files(interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
    let worker = &interface.worker;
    let tree = calls::tree(interface, NAMES, ".")?;
    // The files are `<worker>.js` and `<worker>.d.ts`: Windows reads the name
    // before the first dot as a device.
    let stem = worker.split('.').next().unwrap_or("").to_lowercase();
    if super::rust::WINDOWS.contains(&stem.as_str()) {
        return Err(bad(format!(
            "`{worker}`: Windows does not give a file the name `{worker}.js`."
        )));
    }
    for name in tree.keys() {
        if !IDENTIFIER.is_match(name)
            || RESERVED.contains(&name.as_str())
            || name.starts_with(INTERNAL)
        {
            return Err(bad(format!(
                "`{worker}`: its calls start with `{name}`, which cannot name a JavaScript export."
            )));
        }
    }
    let mut exports = Exports {
        calls: calls::paths(&tree),
        types: Vec::new(),
    };
    let head: Vec<String> = header(&[interface])
        .iter()
        .map(|line| format!("// {line}"))
        .collect();
    let names = tree.keys().cloned().collect::<Vec<_>>().join(", ");

    // <worker>.js
    let mut js = head.clone();
    js.push(String::new());
    js.push(format!(
        "import {{ currentClient as {CURRENT} }} from './client.js'"
    ));
    js.push(String::new());
    js.push(format!(
        "/** The calls of `{worker}`, with the client that `client` gives at each call. */"
    ));
    js.push(format!("export default function {CALLS}(client) {{"));
    js.push("  return {".into());
    js_members(&tree, "    ", &mut js);
    js.push("  }".into());
    js.push("}".into());
    if !tree.is_empty() {
        js.push(String::new());
        js.push(
            "// The client of the SDK: in a handler, the client of the handler; else the only client of the process."
                .into(),
        );
        js.push(format!("export const {{ {names} }} = {CALLS}({CURRENT})"));
    }

    // <worker>.d.ts
    let mut ts = head;
    ts.push(String::new());
    ts.push("/** What a call needs of an iii client. The client of iii-sdk has it. */".into());
    ts.push(CLIENT_TYPE.into());
    let mut seen = BTreeSet::new();
    let mut schemas = Schemas::new(&TypeScript);
    for entry in public_functions(&interface.value) {
        let base = type_base(&binding_names(id_of(entry), NAMES));
        ts.push(String::new());
        for (part, key) in [("Input", "request"), ("Output", "response")] {
            let name = format!("{base}{part}");
            if !seen.insert(name.clone()) {
                return Err(bad(format!(
                    "`{worker}`: two functions give the type name `{name}`; one is `{}`.",
                    id_of(entry)
                )));
            }
            let schema = entry.get(key).unwrap_or(&Json::Null);
            let root = schemas
                .root(schema)
                .ok_or_else(|| too_big(worker, id_of(entry)))?;
            if let Some(text) = root.doc {
                ts.extend(doc_block(&lines_of(text), ""));
            }
            ts.push(format!("export type {name} = {}", render(&root.ty, "")));
            exports.types.push(name);
        }
    }
    ts.push(String::new());
    ts.push(format!(
        "/** The calls of `{worker}`, with the client that `client` gives at each call. */"
    ));
    ts.push(format!(
        "export default function {CALLS}(client: () => Client): {{"
    ));
    ts_members(&tree, "  ", &mut ts);
    ts.push("}".into());
    for name in tree.keys() {
        ts.push(String::new());
        ts.push(
            "/** The client of the SDK: in a handler, the client of the handler; else the only client of the process. */"
                .into(),
        );
        ts.push(format!(
            "export declare const {name}: ReturnType<typeof {CALLS}>['{name}']"
        ));
    }
    ts.push(String::new());
    ts.push("export {}".into());

    let [js_name, ts_name] = files_of(worker);
    Ok((
        vec![
            File {
                name: js_name,
                text: joined(&js),
            },
            File {
                name: ts_name,
                text: joined(&ts),
            },
        ],
        exports,
    ))
}

fn js_members(node: &IndexMap<String, Node>, pad: &str, out: &mut Vec<String>) {
    for (key, item) in node {
        match item {
            Node::Function { entry, .. } => {
                out.extend(doc_block(&function_doc(entry), pad));
                out.push(format!(
                    "{pad}{}: async (input) => client().call({{ function_id: {}, payload: input }}),",
                    property(key),
                    js_string(id_of(entry))
                ));
            }
            Node::Group(children) => {
                out.push(format!("{pad}{}: {{", property(key)));
                js_members(children, &format!("{pad}  "), out);
                out.push(format!("{pad}}},"));
            }
        }
    }
}

fn ts_members(node: &IndexMap<String, Node>, pad: &str, out: &mut Vec<String>) {
    for (key, item) in node {
        match item {
            Node::Function { entry, names } => {
                let base = type_base(names);
                // `new(..)` in a type is a constructor, and `'new'(..)` a method.
                let name = match key.as_str() {
                    "new" => js_string(key),
                    _ => property(key),
                };
                out.extend(doc_block(&function_doc(entry), pad));
                out.push(format!(
                    "{pad}{name}(input: {base}Input): Promise<{base}Output>;"
                ));
            }
            Node::Group(children) => {
                out.push(format!("{pad}{}: {{", property(key)));
                ts_members(children, &format!("{pad}  "), out);
                out.push(format!("{pad}}};"));
            }
        }
    }
}

/// The id of a call in a `.js`, as [`js_members`] writes it. A line of a
/// comment starts with `*` or `/`. Git on Windows can end a line with `\r\n`.
static CALLED_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^ *[^ */].*: async \(input\) => client\(\)\.call\(\{ function_id: '(.*)', payload: input \}\),\r?$")
        .expect("a valid regex")
});
/// The export of a type in a `.d.ts`. A type name is any name of
/// [`type_base`]: letters and digits of each language (`ShopCaféInput`), and `_`.
static DECLARED_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^export type (\w+) =").expect("a valid regex"));

/// The names that the files of a worker on the disk export, as the generator
/// wrote them: a file that a call keeps is not made again.
pub fn exports_on_disk(js: &str, ts: &str) -> Exports {
    let id = |text: &str| {
        // A string of `js_string` is a string of JSON, but for its quotes.
        let json = text.replace("\\'", "'").replace('"', "\\\"");
        serde_json::from_str::<String>(&format!("\"{json}\"")).unwrap_or_else(|_| text.into())
    };
    Exports {
        calls: CALLED_ID
            .captures_iter(js)
            .map(|found| binding_names(&id(&found[1]), NAMES))
            .collect(),
        types: DECLARED_TYPE
            .captures_iter(ts)
            .map(|found| found[1].to_string())
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// The common files
// ---------------------------------------------------------------------------

/// `package.json`, `client.js`, `index.js` and `index.d.ts`, for these workers.
///
/// A name that more than one worker gives (`cron` of `cron` and of `state`,
/// with `cron::state::get`) is one object with the calls of each one. Its
/// export in the index is there for both `export *`.
pub fn common_files(workers: &[(String, Exports)]) -> Vec<File> {
    // {the first name of a call: the workers that give it}
    let mut givers: IndexMap<&str, BTreeSet<usize>> = IndexMap::new();
    for (at, (_, exports)) in workers.iter().enumerate() {
        for names in &exports.calls {
            givers.entry(&names[0]).or_default().insert(at);
        }
    }
    givers.retain(|_, workers| workers.len() > 1);
    let workers: Vec<&String> = workers.iter().map(|(worker, _)| worker).collect();
    let package = format!(
        "{{\n  \"//\": {},\n  \"name\": \"worker-clients\",\n  \"version\": \"0.0.0\",\n  \"private\": true,\n  \
         \"type\": \"module\",\n  \"main\": \"./index.js\",\n  \"types\": \"./index.d.ts\",\n  \"exports\": {{\n    \
         \".\": {{\n      \"types\": \"./index.d.ts\",\n      \"default\": \"./index.js\"\n    }}\n  }}\n}}\n",
        serde_json::to_string(super::text::GENERATED).unwrap_or_default()
    );
    let client = [
        format!("// {}", super::text::GENERATED),
        String::new(),
        "// The SDK keeps the client of the code that runs now under this key of globalThis: in a handler,".into(),
        "// the client of the handler; else the only client of the process. No import of iii-sdk: the".into(),
        "// library uses the one SDK of the worker.".into(),
        format!("const CURRENT_CLIENT = Symbol.for({})", js_string(CURRENT_CLIENT)),
        String::new(),
        "/** The iii client of the code that runs now, from the iii SDK of the process. */".into(),
        "export function currentClient() {".into(),
        "  const current = globalThis[CURRENT_CLIENT]".into(),
        "  if (typeof current !== 'function') {".into(),
        "    throw new Error(".into(),
        "      'worker-clients: no iii SDK of this process gives its client. Call registerWorker of iii-sdk first, or use withClient(client). An iii-sdk with no currentClient gives this error too: install the iii-sdk of your version of iii.',".into(),
        "    )".into(),
        "  }".into(),
        "  return current()".into(),
        "}".into(),
    ];
    let module = |worker: &str| js_string(&format!("./{worker}.js"));
    let mut index = vec![
        format!("// {}", super::text::GENERATED),
        "// The typed calls of the workers of the compose file: one file per worker.".into(),
    ];
    let mut types = index.clone();
    if !workers.is_empty() {
        index.push(String::new());
        types.push(String::new());
    }
    for (at, worker) in workers.iter().enumerate() {
        index.push(format!("import calls{at} from {}", module(worker)));
        types.push(format!("import type calls{at} from {}", module(worker)));
    }
    if !givers.is_empty() {
        index.push(format!(
            "import {{ currentClient as {CURRENT} }} from './client.js'"
        ));
    }
    if !workers.is_empty() {
        index.push(String::new());
        types.push(String::new());
    }
    for worker in &workers {
        index.push(format!("export * from {}", module(worker)));
        types.push(format!("export * from {}", module(worker)));
    }
    if !givers.is_empty() {
        index.extend([
            String::new(),
            "// The calls of the workers in one object: a name of two workers has the calls of both.".into(),
            format!("function {MERGED}(...workers) {{"),
            "  const all = {}".into(),
            "  for (const [name, calls] of workers.flatMap(Object.entries)) {".into(),
            format!("    all[name] = Object.hasOwn(all, name) ? {MERGED}(all[name], calls) : calls"),
            "  }".into(),
            "  return all".into(),
            "}".into(),
            String::new(),
        ]);
        types.push(String::new());
    }
    for (at, (name, workers)) in givers.iter().enumerate() {
        let join = |each: &dyn Fn(&usize) -> String, by: &str| {
            workers.iter().map(each).collect::<Vec<_>>().join(by)
        };
        let calls = join(&|worker| format!("calls{worker}({CURRENT})"), ", ");
        let shape = join(
            &|worker| format!("ReturnType<typeof calls{worker}>['{name}']"),
            " & ",
        );
        index.push(format!("const {SHARED}{at} = {MERGED}({calls}).{name}"));
        types.push(format!("declare const {SHARED}{at}: {shape}"));
        let export = format!("export {{ {SHARED}{at} as {name} }}");
        index.push(export.clone());
        types.push(export);
    }
    let with_client = "/** The calls of each worker with this client, and no other: `withClient(client).state.set(input)`. */";
    index.extend([
        String::new(),
        with_client.into(),
        "export function withClient(client) {".into(),
        "  const given = () => client".into(),
    ]);
    if workers.is_empty() {
        index.push("  return {}".into());
    } else if !givers.is_empty() {
        index.push(format!("  return {MERGED}("));
        index.extend((0..workers.len()).map(|at| format!("    calls{at}(given),")));
        index.push("  )".into());
    } else {
        index.push("  return {".into());
        index.extend((0..workers.len()).map(|at| format!("    ...calls{at}(given),")));
        index.push("  }".into());
    }
    index.push("}".into());
    types.extend([
        String::new(),
        "/** What a call needs of an iii client. The client of iii-sdk has it. */".into(),
        format!("export {CLIENT_TYPE}"),
        String::new(),
        with_client.into(),
    ]);
    if workers.is_empty() {
        types.push(
            "export declare function withClient(client: Client): Record<string, never>".into(),
        );
    } else {
        types.push("export declare function withClient(".into());
        types.push("  client: Client,".into());
        let last = workers.len() - 1;
        types.extend((0..workers.len()).map(|at| {
            let start = if at == 0 { "): " } else { "  " };
            let end = if at == last { "" } else { " &" };
            format!("{start}ReturnType<typeof calls{at}>{end}")
        }));
    }
    vec![
        File {
            name: "package.json".into(),
            text: package,
        },
        File {
            name: "client.js".into(),
            text: joined(&client),
        },
        File {
            name: "index.js".into(),
            text: joined(&index),
        },
        File {
            name: "index.d.ts".into(),
            text: joined(&types),
        },
    ]
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

fn joined(lines: &[String]) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// The lines of a text of a worker.
fn lines_of(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_end().to_string())
        .collect()
}

/// A JSDoc comment at `pad`. A line of a worker cannot end the comment.
fn doc_block(lines: &[String], pad: &str) -> Vec<String> {
    let safe = |line: &str| line.replace("*/", "*\\/");
    if let [line] = lines {
        return vec![format!("{pad}/** {} */", safe(line))];
    }
    let mut out = vec![format!("{pad}/**")];
    out.extend(lines.iter().map(|line| {
        if line.is_empty() {
            format!("{pad} *")
        } else {
            format!("{pad} * {}", safe(line))
        }
    }));
    out.push(format!("{pad} */"));
    out
}

/// A text as a JavaScript string with single quotes.
fn js_string(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// A key of an object: a name as it is, another text quoted.
fn property(key: &str) -> String {
    if IDENTIFIER.is_match(key) {
        key.to_string()
    } else {
        js_string(key)
    }
}

// ---------------------------------------------------------------------------
// A type as TypeScript
// ---------------------------------------------------------------------------

/// The rules of a type in TypeScript: two types with one text are one type.
pub(crate) struct TypeScript;

impl Lang for TypeScript {
    fn key(&self, ty: &Ty) -> String {
        render(ty, "")
    }

    fn literal_len(&self, value: &Json) -> usize {
        literal(value).len()
    }
}

/// A literal as TypeScript: a string, a number or a boolean.
fn literal(value: &Json) -> String {
    match value {
        Json::String(text) => js_string(text),
        Json::Number(number) => number.to_string(),
        Json::Bool(value) => value.to_string(),
        _ => "unknown".into(),
    }
}

/// The type as TypeScript; `pad` is the indent of its line. Each member of an
/// object ends with `;`: a parser can read a member that starts with `in`
/// (`in_other`) as the operator `in` of the line before it.
fn render(ty: &Ty, pad: &str) -> String {
    match ty {
        Ty::Unknown => "unknown".into(),
        Ty::Never => "never".into(),
        Ty::Kind("integer" | "number") => "number".into(),
        Ty::Kind(kind) => (*kind).into(),
        Ty::Literal(value) => literal(value),
        Ty::Array(item) => match **item {
            Ty::Union(_) | Ty::Intersection(_) => format!("({})[]", render(item, pad)),
            _ => format!("{}[]", render(item, pad)),
        },
        Ty::Record(value) => format!("Record<string, {}>", render(value, pad)),
        Ty::Object(fields) => {
            let inner = format!("{pad}  ");
            let mut out = String::from("{\n");
            for field in fields {
                if let Some(doc) = &field.doc {
                    for line in doc_block(&lines_of(doc), &inner) {
                        out.push_str(&line);
                        out.push('\n');
                    }
                }
                let _ = writeln!(
                    out,
                    "{inner}{}{}: {};",
                    property(&field.key),
                    if field.optional { "?" } else { "" },
                    render(&field.ty, &inner)
                );
            }
            out.push_str(pad);
            out.push('}');
            out
        }
        Ty::Union(types) => types
            .iter()
            .map(|ty| render(ty, pad))
            .collect::<Vec<_>>()
            .join(" | "),
        Ty::Intersection(types) => types
            .iter()
            .map(|ty| match ty {
                Ty::Union(_) => format!("({})", render(ty, pad)),
                _ => render(ty, pad),
            })
            .collect::<Vec<_>>()
            .join(" & "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::calls::MAX_PARTS;
    use super::super::schema::{Budget, Types};

    fn ty(schema: serde_json::Value) -> String {
        let schema = Json::from(&schema);
        render(
            &Types::new(&schema, Budget::new(), &TypeScript).of(&schema),
            "",
        )
    }

    #[test]
    fn a_js_string_escapes_invisible_and_bidi_characters() {
        let text = js_string("a\u{feff}b\u{202e}c\u{2066}d\u{2069}e\u{2028}");
        assert_eq!(text, "'a\\ufeffb\\u202ec\\u2066d\\u2069e\\u2028'");
    }

    #[test]
    fn a_windows_device_name_cannot_name_a_worker_file() {
        for worker in ["con", "CON", "nul", "com1", "con.x"] {
            let error = worker_files(&interface(worker, serde_json::json!([{ "id": "a::b" }])))
                .expect_err(worker);
            assert!(error.to_string().contains("Windows"), "{error}");
        }
        assert!(worker_files(&interface("console", serde_json::json!([{ "id": "a::b" }]))).is_ok());
    }

    #[test]
    fn schemas_become_types() {
        assert_eq!(ty(serde_json::json!(null)), "unknown");
        assert_eq!(ty(serde_json::json!(true)), "unknown");
        assert_eq!(ty(serde_json::json!(false)), "never");
        assert_eq!(
            ty(serde_json::json!({ "type": ["string", "null"] })),
            "string | null"
        );
        assert_eq!(
            ty(serde_json::json!({ "enum": ["a", "it's", 1, null] })),
            "'a' | 'it\\'s' | 1 | null"
        );
        assert_eq!(
            ty(
                serde_json::json!({ "type": "array", "items": { "anyOf": [{ "type": "string" }, { "type": "integer" }] } })
            ),
            "(string | number)[]"
        );
        assert_eq!(
            ty(
                serde_json::json!({ "type": "object", "additionalProperties": { "type": "integer" } })
            ),
            "Record<string, number>"
        );
        assert_eq!(
            ty(
                serde_json::json!({ "type": "object", "properties": { "a-b": { "type": "string", "description": "one */ two" }, "c": {} }, "required": ["a-b"] })
            ),
            "{\n  /** one *\\/ two */\n  'a-b': string;\n  c?: unknown;\n}"
        );
        assert_eq!(
            ty(
                serde_json::json!({ "allOf": [{ "anyOf": [{ "type": "string" }, { "type": "null" }] }, { "type": "string" }] })
            ),
            "(string | null) & string"
        );
    }

    #[test]
    fn a_ref_is_read_and_a_ref_to_itself_stops() {
        let schema = serde_json::json!({
            "definitions": {
                "Node": { "type": "object", "properties": { "next": { "$ref": "#/definitions/Node" }, "v": { "$ref": "#/definitions/V" } }, "required": ["v"] },
                "V": { "type": "integer" },
                "a/b": { "type": "boolean" }
            },
            "anyOf": [{ "$ref": "#/definitions/Node" }, { "$ref": "#/definitions/a~1b" }, { "$ref": "#/nothing" }]
        });
        assert_eq!(
            ty(schema),
            "{\n  next?: unknown;\n  v: number;\n} | boolean | unknown"
        );
    }

    #[test]
    fn a_type_name_starts_with_a_letter() {
        let names = |id: &str| binding_names(id, NAMES);
        assert_eq!(type_base(&names("state::list_keys")), "StateListKeys");
        assert_eq!(
            type_base(&names("http::webhook-listener::status")),
            "HttpWebhookListenerStatus"
        );
        assert_eq!(type_base(&names("_::1x")), "_1x");
    }

    #[test]
    fn a_string_of_a_worker_stays_a_string() {
        assert_eq!(js_string("a'b\\c\nd\u{2028}"), "'a\\'b\\\\c\\nd\\u2028'");
        assert_eq!(property("ok_1"), "ok_1");
        assert_eq!(property("1x"), "'1x'");
    }

    fn interface(worker: &str, functions: serde_json::Value) -> Interface {
        let value = Json::from(&serde_json::json!({ "functions": functions }));
        Interface {
            worker: worker.into(),
            shown: format!("workers/{worker}/interface.json"),
            sha256: "ab".into(),
            value: value.as_obj().cloned().expect("an object"),
        }
    }

    /// The names that a module binds at its top level, as the generator writes
    /// them: imports, the default function, the exported consts.
    fn bindings(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("import { ") {
                let list = rest.split(" }").next().unwrap_or_default();
                out.extend(
                    list.split(", ")
                        .map(|item| item.rsplit(" as ").next().unwrap_or_default().to_string()),
                );
            } else if let Some(rest) = line.strip_prefix("export default function ") {
                out.push(rest.split('(').next().unwrap_or_default().to_string());
            } else if let Some(rest) = line.strip_prefix("export const { ") {
                let list = rest.split(" }").next().unwrap_or_default();
                out.extend(list.split(", ").map(str::to_string));
            } else if let Some(rest) = line.strip_prefix("export declare const ") {
                out.push(rest.split(':').next().unwrap_or_default().to_string());
            }
        }
        out
    }

    #[test]
    fn a_call_can_have_the_name_of_a_binding_of_the_module() {
        let calls = interface(
            "calls",
            serde_json::json!([{ "id": "calls::save" }, { "id": "currentClient::save" }]),
        );
        let (files, exports) = worker_files(&calls).expect("the files");
        assert_eq!(
            exports.calls,
            [["calls", "save"], ["currentClient", "save"]]
        );
        for file in &files {
            let names = bindings(&file.text);
            let once: BTreeSet<&String> = names.iter().collect();
            assert_eq!(once.len(), names.len(), "{}: {names:?}", file.name);
            assert!(names.contains(&"calls".to_string()), "{names:?}");
        }
        assert!(files[0].text.contains(
            "export const { calls, currentClient } = __iii_calls(__iii_currentClient)\n"
        ));
        assert!(
            files[1]
                .text
                .contains("export declare const calls: ReturnType<typeof __iii_calls>['calls']\n")
        );
        // No call name starts with `__iii_`: `binding_names` drops the `_`.
        assert_eq!(binding_names("__iii_calls::save", NAMES)[0], "IiiCalls");
        // The index exports `withClient` and `Client`: no worker can.
        for id in ["withClient::save", "Client::save"] {
            let error =
                worker_files(&interface("w", serde_json::json!([{ "id": id }]))).expect_err(id);
            assert!(
                error
                    .to_string()
                    .contains("cannot name a JavaScript export"),
                "{error}"
            );
        }
    }

    /// `levels` definitions, each an object of `fields` fields of the next one.
    fn chain(levels: usize, fields: usize) -> serde_json::Value {
        let mut definitions = serde_json::Map::new();
        for level in 0..levels {
            let properties: serde_json::Map<String, serde_json::Value> = (0..fields)
                .map(|field| {
                    let next = format!("#/definitions/D{}", level + 1);
                    (format!("f{field}"), serde_json::json!({ "$ref": next }))
                })
                .collect();
            definitions.insert(
                format!("D{level}"),
                serde_json::json!({ "type": "object", "properties": properties }),
            );
        }
        definitions.insert(
            format!("D{levels}"),
            serde_json::json!({ "type": "string" }),
        );
        serde_json::json!({ "$ref": "#/definitions/D0", "definitions": definitions })
    }

    #[test]
    fn a_schema_that_expands_past_the_limit_is_an_error() {
        // 4^16 strings from 17 small definitions.
        let big = interface(
            "big",
            serde_json::json!([{ "id": "big::get", "request": chain(16, 4) }]),
        );
        let error = worker_files(&big).expect_err("too big");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(
            error.to_string().starts_with(
                "`big`: the schemas of its functions expand to more than 100000 types"
            ),
            "{error}"
        );
        assert!(error.to_string().contains("at `big::get`"), "{error}");
        // The limit is for the worker: two functions of half the limit each pass it.
        let half = interface(
            "half",
            serde_json::json!([
                { "id": "half::a", "request": chain(7, 4) },
                { "id": "half::b", "request": chain(7, 4) }
            ]),
        );
        assert!(worker_files(&half).is_err());
        let small = interface(
            "small",
            serde_json::json!([{ "id": "small::get", "request": chain(7, 4) }]),
        );
        assert!(worker_files(&small).is_ok());
        // Long comments count too.
        let text = "x".repeat(MAX_TEXT / 4 + 1);
        let schema = serde_json::json!({
            "definitions": { "D": { "type": "object", "properties": { "a": { "type": "string", "description": text } } } },
            "type": "object",
            "properties": (0..4).map(|n| (format!("p{n}"), serde_json::json!({ "$ref": "#/definitions/D" }))).collect::<serde_json::Map<_, _>>()
        });
        let wordy = interface(
            "wordy",
            serde_json::json!([{ "id": "wordy::get", "request": schema }]),
        );
        assert!(worker_files(&wordy).is_err());
    }

    #[test]
    fn the_required_names_of_a_schema_are_read_once() {
        // 19,000 `$ref`s to one object with 50,000 required names: within the
        // limit of types, so the names must not be read again at each `$ref`.
        let names: Vec<String> = (0..50_000).map(|n| format!("r{n}")).collect();
        let properties: serde_json::Map<String, serde_json::Value> = (0..19_000)
            .map(|n| {
                let field = serde_json::json!({ "$ref": "#/definitions/D" });
                (format!("p{n}"), field)
            })
            .collect();
        let schema = serde_json::json!({
            "definitions": { "D": {
                "type": "object",
                "properties": { "r0": { "type": "string" } },
                "required": names
            } },
            "type": "object",
            "properties": properties
        });
        let wide = interface(
            "wide",
            serde_json::json!([{ "id": "wide::get", "request": schema }]),
        );
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(worker_files(&wide).map(|(mut files, _)| files.remove(1).text));
        });
        let types = wait
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the types within 30 s")
            .expect("the files");
        assert_eq!(types.matches("r0: string").count(), 19_000);
        assert!(!types.contains("r0?:"));
    }

    #[test]
    fn a_function_id_of_too_many_parts_is_an_error() {
        let id = |parts: usize| {
            let mut names = vec!["deep".to_string()];
            names.extend((1..parts).map(|n| format!("p{n}")));
            names.join("::")
        };
        let deep = |parts: usize| {
            worker_files(&interface("deep", serde_json::json!([{ "id": id(parts) }])))
        };
        assert!(deep(MAX_PARTS).is_ok());
        let error = deep(MAX_PARTS + 1).expect_err("33 parts");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(
            error
                .to_string()
                .ends_with("has 33 parts; a function id has at most 32."),
            "{error}"
        );
    }

    #[test]
    fn the_comment_of_a_schema_counts_in_the_limit() {
        for key in ["request", "response"] {
            let schema = serde_json::json!({
                "type": "string",
                "description": "x".repeat(MAX_TEXT + 1)
            });
            let wordy = interface(
                "wordy",
                serde_json::json!([{ "id": "wordy::get", key: schema }]),
            );
            let error = worker_files(&wordy).expect_err("over the limit");
            assert!(
                error
                    .to_string()
                    .starts_with("`wordy`: the schemas of its functions expand to more than"),
                "{key}: {error}"
            );
        }
    }

    #[test]
    fn the_exports_on_the_disk_are_read_from_the_files() {
        let calls = interface(
            "orders",
            serde_json::json!([
                { "id": "orders::it's\"\\\u{202e}::list_all",
                  "description": "x: async (input) => client().call({ function_id: 'no::call', payload: input })," },
                { "id": "shop::list" }
            ]),
        );
        let (files, exports) = worker_files(&calls).expect("the files");
        let read = exports_on_disk(&files[0].text, &files[1].text);
        assert_eq!(read.calls, exports.calls);
        assert_eq!(read.calls[0][2], "listAll");
        assert_eq!(read.types, exports.types);
    }

    #[test]
    fn a_key_that_starts_with_an_operator_parses() {
        let keys = [
            "a",
            "in_other",
            "in",
            "in1",
            "instanceof_x",
            "is",
            "as",
            "extends",
        ];
        let properties: serde_json::Map<String, serde_json::Value> = keys
            .iter()
            .map(|key| (key.to_string(), serde_json::json!({ "type": "string" })))
            .collect();
        let schema = serde_json::json!({ "type": "object", "properties": properties });
        let functions = keys.iter().map(|key| {
            serde_json::json!({ "id": format!("w::{key}"), "request": schema, "response": schema })
        });
        let (files, _) = worker_files(&interface("w", functions.collect())).expect("the files");
        for (file, suffix) in files.iter().zip([".js", ".ts"]) {
            let at = iii_fx_scan::syntax_error(suffix, file.text.as_bytes()).expect("a parser");
            assert_eq!(at, None, "{}:\n{}", file.name, file.text);
        }
    }

    #[test]
    fn a_call_named_new_is_a_method_and_not_a_constructor() {
        let functions = serde_json::json!([{ "id": "w::new" }, { "id": "w::a::new" }]);
        let (files, _) = worker_files(&interface("w", functions)).expect("the files");
        let types = &files[1].text;
        assert!(
            types.contains("\n    'new'(input: WNewInput): Promise<WNewOutput>;\n"),
            "{types}"
        );
        assert!(types.contains("\n      'new'(input: WANewInput): Promise<WANewOutput>;\n"));
        assert_eq!(files[0].text.matches(" new: async (input) =>").count(), 2);
    }

    #[test]
    fn generated_files_are_known_by_their_header() {
        assert!(is_generated("a.js", b"\n// iii:generated by fx::generate."));
        assert!(is_generated(
            "src/a.rs",
            b"// iii:generated by fx::generate."
        ));
        assert!(is_generated("a/b.py", b"# iii:generated by fx::generate."));
        assert!(!is_generated(
            "a/b.py",
            b"// iii:generated by fx::generate."
        ));
        assert!(is_generated(
            "Cargo.toml",
            b"# iii:generated by fx::generate."
        ));
        assert!(!is_generated("a.js", b"// my own file"));
        assert!(is_generated(
            "package.json",
            b"{\"//\": \"iii:generated by fx::generate.\"}"
        ));
        assert!(!is_generated("package.json", b"{\"name\": \"x\"}"));
        assert_eq!(worker_of("state.js"), Some("state"));
        assert_eq!(worker_of("index.js"), None);
        assert_eq!(worker_of("state.d.ts"), Some("state"));
        assert_eq!(worker_of("index.d.ts"), None);
        assert_eq!(worker_of("notes.ts"), None);
    }
}
