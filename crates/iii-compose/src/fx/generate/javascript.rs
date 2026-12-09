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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use super::super::error::FxError;
use super::super::json::{Json, Obj};
use super::super::target::{binding_names, pascal};
use super::select::Interface;
use super::text::{MARK, function_doc, header, id_of, public_functions};

/// The language of [`binding_names`] for this library.
const NAMES: &str = "typescript";

/// The most `::` parts of a function id: each part is one level of objects
/// in the files. Real ids have two to four.
const MAX_PARTS: usize = 32;

/// The key of `globalThis` where the SDK puts its `currentClient`.
const CURRENT_CLIENT: &str = "iii-sdk.current-client";

/// The start of each name of a worker module that is not a call: a call name
/// cannot start with it, so `calls::save` is a call like any other.
const INTERNAL: &str = "__iii_";

/// The function of a worker module that gives its calls, and the import of
/// `currentClient` there.
const CALLS: &str = "__iii_calls";
const CURRENT: &str = "__iii_currentClient";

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

/// A file of the library: its name in the folder and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub name: String,
    pub text: String,
}

/// The names that the files of a worker export: its calls and its types.
#[derive(Clone, Debug, Default)]
pub struct Exports {
    pub calls: Vec<String>,
    pub types: Vec<String>,
}

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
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

/// The common files of the library.
pub fn common_names() -> [&'static str; 4] {
    ["package.json", "client.js", "index.js", "index.d.ts"]
}

/// Whether the bytes of a file of the folder are a file of the generator.
pub fn is_generated(file_name: &str, bytes: &[u8]) -> bool {
    if file_name == "package.json" {
        return serde_json::from_slice::<Json>(bytes).is_ok_and(|value| {
            value
                .get("//")
                .and_then(Json::as_str)
                .is_some_and(|text| text.starts_with(MARK))
        });
    }
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    bytes[start..].starts_with(format!("// {MARK}").as_bytes())
}

// ---------------------------------------------------------------------------
// The files of a worker
// ---------------------------------------------------------------------------

/// A function, or a group of names: `http.webhookListener.status`.
enum Node<'a> {
    Function { entry: &'a Obj, base: String },
    Group(IndexMap<String, Node<'a>>),
}

/// The calls of the public functions of an interface, as a tree of names.
fn tree<'a>(interface: &'a Interface) -> Result<IndexMap<String, Node<'a>>, FxError> {
    let mut root = IndexMap::new();
    for entry in public_functions(&interface.value) {
        let id = id_of(entry);
        let names = binding_names(id, NAMES);
        if names.len() > MAX_PARTS {
            let start: String = id.chars().take(64).collect();
            return Err(bad(format!(
                "`{}`: the function id `{start}…` has {} parts; a function id has at most {MAX_PARTS}.",
                interface.worker,
                names.len()
            )));
        }
        if names.iter().any(String::is_empty) {
            return Err(bad(format!(
                "`{}`: the function id `{id}` has an empty part.",
                interface.worker
            )));
        }
        insert(&mut root, &names, entry, type_base(&names)).map_err(|()| {
            bad(format!(
                "`{}`: the call `{}` of `{id}` is the name of another function of the worker.",
                interface.worker,
                names.join(".")
            ))
        })?;
    }
    Ok(root)
}

/// The start of the type names of a call: `StateListKeys` of `state.listKeys`.
/// A name that would start with a digit starts with `_`.
fn type_base(names: &[String]) -> String {
    let base: String = names.iter().map(|name| pascal(name)).collect();
    match base.chars().next() {
        Some(first) if !first.is_alphabetic() && first != '_' => format!("_{base}"),
        _ => base,
    }
}

fn insert<'a>(
    node: &mut IndexMap<String, Node<'a>>,
    names: &[String],
    entry: &'a Obj,
    base: String,
) -> Result<(), ()> {
    let Some((first, rest)) = names.split_first() else {
        return Err(());
    };
    if rest.is_empty() {
        if node.contains_key(first) {
            return Err(());
        }
        node.insert(first.clone(), Node::Function { entry, base });
        return Ok(());
    }
    match node
        .entry(first.clone())
        .or_insert_with(|| Node::Group(IndexMap::new()))
    {
        Node::Group(children) => insert(children, rest, entry, base),
        Node::Function { .. } => Err(()),
    }
}

/// The two files of a worker, `<worker>.js` and `<worker>.d.ts`, and the
/// names that they export.
pub fn worker_files(interface: &Interface) -> Result<(Vec<File>, Exports), FxError> {
    let worker = &interface.worker;
    let tree = tree(interface)?;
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
        calls: tree.keys().cloned().collect(),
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
    let mut budget = Budget::new();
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
            let too_big = || {
                bad(format!(
                    "`{worker}`: the schemas of its functions expand to more than {MAX_NODES} types \
                     or {MAX_TEXT} bytes of names and comments, at `{}`: a `$ref` expands again at \
                     each use. Make the schemas smaller.",
                    id_of(entry)
                ))
            };
            let schema = entry.get(key).unwrap_or(&Json::Null);
            let description = schema.get("description").and_then(Json::as_str);
            // The comment of the type counts before it is made.
            if !budget.spend(0, description.map_or(0, str::len)) {
                return Err(too_big());
            }
            if let Some(text) = description {
                ts.extend(doc_block(&lines_of(text), ""));
            }
            let mut types = Types::new(schema, budget);
            let ty = types.of(schema);
            budget = types.budget;
            if budget.over {
                return Err(too_big());
            }
            ts.push(format!("export type {name} = {}", ty.render("")));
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
            Node::Function { entry, base } => {
                out.extend(doc_block(&function_doc(entry), pad));
                out.push(format!(
                    "{pad}{}(input: {base}Input): Promise<{base}Output>",
                    property(key)
                ));
            }
            Node::Group(children) => {
                out.push(format!("{pad}{}: {{", property(key)));
                ts_members(children, &format!("{pad}  "), out);
                out.push(format!("{pad}}}"));
            }
        }
    }
}

/// The export of a call in a `.d.ts`, and of a type.
static DECLARED_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^export declare const ([A-Za-z_$][A-Za-z0-9_$]*):").expect("a valid regex")
});
/// A type name is any name of [`type_base`]: letters and digits of each
/// language (`ShopCaféInput`), and `_`.
static DECLARED_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^export type (\w+) =").expect("a valid regex"));
/// The export of the calls in a `.js`: `export const { state, http } = ...`.
static EXPORTED_CALLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^export const \{ ([^}]*) \} =").expect("a valid regex"));

/// The names that the files of a worker on the disk export, as the generator
/// wrote them: a file that a call keeps is not made again.
pub fn exports_on_disk(js: Option<&str>, ts: Option<&str>) -> Exports {
    let mut calls = BTreeSet::new();
    let mut types = BTreeSet::new();
    if let Some(ts) = ts {
        calls.extend(DECLARED_CALL.captures_iter(ts).map(|c| c[1].to_string()));
        types.extend(DECLARED_TYPE.captures_iter(ts).map(|c| c[1].to_string()));
    }
    if let Some(js) = js {
        for list in EXPORTED_CALLS.captures_iter(js) {
            calls.extend(list[1].split(',').map(|name| name.trim().to_string()));
        }
    }
    calls.remove("");
    Exports {
        calls: calls.into_iter().collect(),
        types: types.into_iter().collect(),
    }
}

/// Two workers of one library cannot export the same name: the index exports
/// each name of each worker file.
pub fn check_exports(workers: &[(String, Exports)]) -> Result<(), FxError> {
    let mut owner: IndexMap<&str, &str> = IndexMap::new();
    for (worker, exports) in workers {
        for name in exports.calls.iter().chain(&exports.types) {
            if let Some(first) = owner.insert(name, worker)
                && first != worker
            {
                return Err(bad(format!(
                    "`{first}` and `{worker}` both give `{name}`: the index exports one name once."
                )));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The common files
// ---------------------------------------------------------------------------

/// `package.json`, `client.js`, `index.js` and `index.d.ts`, for these workers.
pub fn common_files(workers: &[String]) -> Vec<File> {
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
        "      'worker-clients: no iii SDK of this process gives its client. Call registerWorker of iii-sdk first, or use withClient(client).',".into(),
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
    if !workers.is_empty() {
        index.push(String::new());
        types.push(String::new());
    }
    for worker in workers {
        index.push(format!("export * from {}", module(worker)));
        types.push(format!("export * from {}", module(worker)));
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
            '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if c.is_control() => {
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
// JSON Schema as a TypeScript type
// ---------------------------------------------------------------------------

/// A TypeScript type.
#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Unknown,
    Never,
    Name(&'static str),
    Literal(String),
    Array(Box<Ty>),
    Record(Box<Ty>),
    Object(Vec<Field>),
    Union(Vec<Ty>),
    Intersection(Vec<Ty>),
}

#[derive(Clone, Debug, PartialEq)]
struct Field {
    key: String,
    optional: bool,
    doc: Option<String>,
    ty: Ty,
}

/// The deepest schema that the generator reads; deeper is `unknown`.
const DEPTH: usize = 32;

/// The most types that the schemas of one worker expand to: a `$ref` expands
/// again at each use, so a small schema can expand to billions.
const MAX_NODES: usize = 100_000;

/// The most bytes of property names, comments and literals that they expand to.
const MAX_TEXT: usize = 4 << 20;

/// What the schemas of one worker can still expand to.
#[derive(Clone, Copy, Debug)]
struct Budget {
    nodes: usize,
    text: usize,
    /// It ran out: each type after is `unknown`, and the worker is an error.
    over: bool,
}

impl Budget {
    fn new() -> Self {
        Budget {
            nodes: MAX_NODES,
            text: MAX_TEXT,
            over: false,
        }
    }

    /// Takes `nodes` and `text` from the budget; false when it ran out.
    fn spend(&mut self, nodes: usize, text: usize) -> bool {
        match (self.nodes.checked_sub(nodes), self.text.checked_sub(text)) {
            (Some(nodes), Some(text)) if !self.over => {
                self.nodes = nodes;
                self.text = text;
                true
            }
            _ => {
                self.over = true;
                false
            }
        }
    }
}

/// The types of one schema: `root` is the schema whose `$ref`s it reads.
struct Types<'a> {
    root: &'a Json,
    /// The `$ref`s on the way: a `$ref` to one of them is `unknown`.
    path: Vec<String>,
    budget: Budget,
    /// The `required` names of each object schema, by its address, read once:
    /// a `$ref` reads the same schema again at each use.
    required: HashMap<usize, Rc<HashSet<&'a str>>>,
}

impl<'a> Types<'a> {
    fn new(root: &'a Json, budget: Budget) -> Self {
        Types {
            root,
            path: Vec::new(),
            budget,
            required: HashMap::new(),
        }
    }

    fn required_of(&mut self, schema: &'a Json) -> Rc<HashSet<&'a str>> {
        let names = self
            .required
            .entry(std::ptr::from_ref(schema) as usize)
            .or_insert_with(|| {
                Rc::new(
                    schema
                        .get("required")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(Json::as_str)
                        .collect(),
                )
            });
        Rc::clone(names)
    }

    /// The type of a schema. A schema that the generator does not read is `unknown`.
    fn of(&mut self, schema: &'a Json) -> Ty {
        if !self.budget.spend(1, 0) {
            return Ty::Unknown;
        }
        match schema {
            Json::Bool(false) => return Ty::Never,
            Json::Object(map) if !map.is_empty() => {}
            _ => return Ty::Unknown,
        }
        if self.path.len() > DEPTH {
            return Ty::Unknown;
        }
        if let Some(reference) = schema.get("$ref").and_then(Json::as_str) {
            if self.path.iter().any(|seen| seen == reference) {
                return Ty::Unknown; // a schema that holds itself
            }
            let Some(target) = pointer(self.root, reference) else {
                return Ty::Unknown;
            };
            self.path.push(reference.to_string());
            let ty = self.of(target);
            self.path.pop();
            return ty;
        }
        for (key, join) in [("anyOf", false), ("oneOf", false), ("allOf", true)] {
            if let Some(items) = schema.get(key).and_then(Json::as_array) {
                self.path.push(String::new());
                let types: Vec<Ty> = items.iter().map(|item| self.of(item)).collect();
                self.path.pop();
                return if join {
                    intersection(types)
                } else {
                    union(types)
                };
            }
        }
        if let Some(value) = schema.get("const") {
            return self.literal(value);
        }
        if let Some(values) = schema.get("enum").and_then(Json::as_array) {
            return union(values.iter().map(|value| self.literal(value)).collect());
        }
        match schema.get("type") {
            Some(Json::String(kind)) => self.of_kind(kind, schema),
            Some(Json::Array(kinds)) => {
                let kinds: Vec<&str> = kinds.iter().filter_map(Json::as_str).collect();
                union(
                    kinds
                        .into_iter()
                        .map(|kind| self.of_kind(kind, schema))
                        .collect(),
                )
            }
            _ if schema.get("properties").is_some() => self.of_kind("object", schema),
            _ if schema.get("items").is_some() => self.of_kind("array", schema),
            _ => Ty::Unknown,
        }
    }

    fn of_kind(&mut self, kind: &str, schema: &'a Json) -> Ty {
        if !self.budget.spend(1, 0) {
            return Ty::Unknown;
        }
        match kind {
            "string" => Ty::Name("string"),
            "integer" | "number" => Ty::Name("number"),
            "boolean" => Ty::Name("boolean"),
            "null" => Ty::Name("null"),
            "array" => {
                self.path.push(String::new());
                let item = match schema.get("items") {
                    Some(item @ (Json::Object(_) | Json::Bool(_))) => self.of(item),
                    _ => Ty::Unknown,
                };
                self.path.pop();
                Ty::Array(Box::new(item))
            }
            "object" => {
                let properties = schema.get("properties").and_then(Json::as_obj);
                let required = self.required_of(schema);
                self.path.push(String::new());
                let ty = match properties.filter(|p| !p.is_empty()) {
                    Some(properties) => {
                        let mut fields = Vec::with_capacity(properties.len());
                        for (key, value) in properties {
                            let doc = value.get("description").and_then(Json::as_str);
                            if !self.budget.spend(0, key.len() + doc.map_or(0, str::len)) {
                                break;
                            }
                            fields.push(Field {
                                key: key.clone(),
                                optional: !required.contains(key.as_str()),
                                doc: doc.map(str::to_string),
                                ty: self.of(value),
                            });
                        }
                        Ty::Object(fields)
                    }
                    None => match schema.get("additionalProperties") {
                        Some(extra @ Json::Object(_)) => Ty::Record(Box::new(self.of(extra))),
                        _ => Ty::Record(Box::new(Ty::Unknown)),
                    },
                };
                self.path.pop();
                ty
            }
            _ => Ty::Unknown,
        }
    }

    fn literal(&mut self, value: &Json) -> Ty {
        let ty = literal(value);
        let text = match &ty {
            Ty::Literal(text) => text.len(),
            _ => 0,
        };
        if self.budget.spend(1, text) {
            ty
        } else {
            Ty::Unknown
        }
    }
}

/// The schema at a `$ref` of this document: `#/definitions/Expect`.
fn pointer<'a>(root: &'a Json, reference: &str) -> Option<&'a Json> {
    let path = reference.strip_prefix('#')?;
    if path.is_empty() {
        return Some(root);
    }
    let mut at = root;
    for part in path.strip_prefix('/')?.split('/') {
        let part = part.replace("~1", "/").replace("~0", "~");
        at = match at {
            Json::Object(map) => map.get(&part)?,
            Json::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(at)
}

fn literal(value: &Json) -> Ty {
    match value {
        Json::String(text) => Ty::Literal(js_string(text)),
        Json::Number(number) => Ty::Literal(number.to_string()),
        Json::Bool(value) => Ty::Literal(value.to_string()),
        Json::Null => Ty::Name("null"),
        _ => Ty::Unknown,
    }
}

/// A union with no nested union and each type once.
fn union(types: Vec<Ty>) -> Ty {
    let mut out: Vec<Ty> = Vec::new();
    let mut seen = HashSet::new();
    for ty in types {
        let parts = match ty {
            Ty::Union(parts) => parts,
            other => vec![other],
        };
        for part in parts {
            if seen.insert(part.render("")) {
                out.push(part);
            }
        }
    }
    match out.len() {
        0 => Ty::Never,
        1 => out.remove(0),
        _ => Ty::Union(out),
    }
}

fn intersection(types: Vec<Ty>) -> Ty {
    let mut out: Vec<Ty> = Vec::new();
    let mut seen = HashSet::new();
    for ty in types {
        if seen.insert(ty.render("")) {
            out.push(ty);
        }
    }
    match out.len() {
        0 => Ty::Unknown,
        1 => out.remove(0),
        _ => Ty::Intersection(out),
    }
}

impl Ty {
    /// The type as text; `pad` is the indent of its line.
    fn render(&self, pad: &str) -> String {
        match self {
            Ty::Unknown => "unknown".into(),
            Ty::Never => "never".into(),
            Ty::Name(name) => (*name).into(),
            Ty::Literal(text) => text.clone(),
            Ty::Array(item) => match **item {
                Ty::Union(_) | Ty::Intersection(_) => format!("({})[]", item.render(pad)),
                _ => format!("{}[]", item.render(pad)),
            },
            Ty::Record(value) => format!("Record<string, {}>", value.render(pad)),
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
                        "{inner}{}{}: {}",
                        property(&field.key),
                        if field.optional { "?" } else { "" },
                        field.ty.render(&inner)
                    );
                }
                out.push_str(pad);
                out.push('}');
                out
            }
            Ty::Union(types) => types
                .iter()
                .map(|ty| ty.render(pad))
                .collect::<Vec<_>>()
                .join(" | "),
            Ty::Intersection(types) => types
                .iter()
                .map(|ty| match ty {
                    Ty::Union(_) => format!("({})", ty.render(pad)),
                    _ => ty.render(pad),
                })
                .collect::<Vec<_>>()
                .join(" & "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(schema: serde_json::Value) -> String {
        let schema = Json::from(&schema);
        Types::new(&schema, Budget::new()).of(&schema).render("")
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
            "{\n  /** one *\\/ two */\n  'a-b': string\n  c?: unknown\n}"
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
            "{\n  next?: unknown\n  v: number\n} | boolean | unknown"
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
        assert_eq!(exports.calls, ["calls", "currentClient"]);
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
            serde_json::json!([{ "id": "orders::save" }, { "id": "shop::list" }]),
        );
        let (files, exports) = worker_files(&calls).expect("the files");
        let read = exports_on_disk(Some(&files[0].text), Some(&files[1].text));
        assert_eq!(read.calls, ["orders", "shop"]);
        let mut types = exports.types.clone();
        types.sort();
        assert_eq!(read.types, types);
        assert_eq!(
            exports_on_disk(Some(&files[0].text), None).calls,
            ["orders", "shop"]
        );
        assert_eq!(
            exports_on_disk(None, Some(&files[1].text)).calls,
            ["orders", "shop"]
        );
    }

    #[test]
    fn generated_files_are_known_by_their_header() {
        assert!(is_generated("a.js", b"\n// iii:generated by fx::generate."));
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
