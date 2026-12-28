// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The round trip of the library: `fx::generate` writes the calls of the
//! fixture interfaces in each target, a worker calls each of them (with the
//! client of the code that runs, and with a given client), and the scan of
//! `fx::check` reads each call back as its function id.
//!
//! ```text
//! interface.json ──fx::generate──▶ worker-clients/<target>/   the names of each id
//!      ▲                                  │ the test reads each name and its id
//!      │                                  ▼
//! function id ◀──Target::reads──── a worker with each call form
//! ```
//!
//! The names of a call come from the files that the generator wrote, not
//! from `binding_names`: a name that the writer and the scan give in two
//! forms is a failure here.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use iii_compose::fx::Place;
use iii_compose::fx::generate::{GenerateRequest, generate};
use iii_compose::fx::target::{load_compose, read_target};

/// The workers of a fixture: the container key, whether it is a `path://`
/// worker (else a package), and its function ids.
type Fixture = &'static [(&'static str, bool, &'static [&'static str])];

/// Multi-part ids, `-` and `_` and a mix of both, camel case, keyword parts, a
/// second first name in one worker, and a package whose key is not its first name.
const MAIN: Fixture = &[
    (
        "state",
        true,
        &[
            "state::set",
            "state::get",
            "state::list-keys",
            "state::list_groups",
            "state::compare-and-set",
            "state::claim_name-space",
            "state::abortMultipartUpload",
            "state::rowStore::getURLs",
            "state::webhook-listener::status",
            "state::a::b::c-d",
            "state::type",
            "state::class",
            "kv::put",
        ],
    ),
    (
        "iii-http",
        false,
        &["http::status", "http::webhook-listener::status"],
    ),
];

/// A name that starts with a digit: Go refuses it.
const DIGIT: Fixture = &[("digit", true, &["digit::1x", "digit::get"])];

/// Names that Python reads in NFKC: `ｓｔａｔｅ` is `state` and `ﬁnd` is
/// `find`. JavaScript refuses an export name out of ASCII.
const NFKC: Fixture = &[("wide", true, &["ｓｔａｔｅ::get", "ｓｔａｔｅ::ﬁnd-all"])];

const ALL: [&str; 4] = ["javascript", "rust", "python", "go"];

/// One call of the generated library: the import that gives its first name,
/// its names, and the function id that it calls.
#[derive(Debug)]
struct Call {
    import: String,
    names: Vec<String>,
    id: String,
}

#[test]
fn each_call_of_the_library_is_read_back_as_its_id() {
    let cases: [(Fixture, &[&str]); 3] = [
        (MAIN, &ALL),
        (DIGIT, &["javascript", "rust", "python"]),
        (NFKC, &["rust", "python", "go"]),
    ];
    for (fixture, targets) in cases {
        for target in targets {
            round_trip(fixture, target);
        }
    }
}

/// The names in the files of an id in camel case: they do not change after a
/// release, the code of a caller has them.
#[test]
fn an_id_in_camel_case_has_these_names() {
    let ids = &["storage::completeMultipartUpload"][..];
    for (target, file, names) in [
        (
            "python",
            "worker_clients/storage.py",
            [
                "def complete_multipart_upload(",
                "async def complete_multipart_upload_async(",
                "CompleteMultipartUploadInput",
            ],
        ),
        (
            "rust",
            "src/storage.rs",
            [
                "pub async fn complete_multipart_upload(",
                "CompleteMultipartUploadInput",
                "CompleteMultipartUploadOutput",
            ],
        ),
    ] {
        let fixture = [("storage", true, ids)];
        let root = tempfile::tempdir().expect("a temp folder");
        project(root.path(), &fixture, None);
        generate(&request(&fixture, target), &place(root.path())).expect(target);
        let path = root.path().join("worker-clients").join(target).join(file);
        let text = fs::read_to_string(path).expect(file);
        for name in names
            .iter()
            .chain(&["\"storage::completeMultipartUpload\""])
        {
            assert!(text.contains(name), "{target}: no `{name}` in\n{text}");
        }
    }
}

/// A name that the writer refuses has no call to read back.
#[test]
fn the_writers_refuse_these_names() {
    // Python reads `ｃｌａｓｓ` as the keyword `class`, and `ℂalls` as `Calls`.
    for ids in [
        &["ｃｌａｓｓ::get"][..],
        &["ℂalls::get"],
        &["state::ｃｌａｓｓ"],
    ] {
        let fixture = vec![("refused", true, ids)];
        let error = refused(&fixture, "python");
        assert!(error.contains("which Python reads as"), "{error}");
    }
    // One name in each language: only the letter case or the `_` differs.
    for target in ALL {
        let ids = &["state::saveAll", "state::save_all"][..];
        let error = refused(&[("state", true, ids)], target);
        assert!(error.contains("`state::save_all`"), "{target}: {error}");
    }
    let error = refused(
        &[("state", true, &["state::set", "state::setAsync"])],
        "python",
    );
    assert!(error.contains("set_async"), "{error}");
    assert!(refused(DIGIT, "go").contains("which Go does not export"));
    assert!(refused(NFKC, "javascript").contains("cannot name a JavaScript export"));
}

/// `fx::generate` of the fixture in `target`, a worker `caller` with each
/// call form, and the scan of `fx::check`: each call is its function id.
fn round_trip(fixture: Fixture, target: &str) {
    let root = tempfile::tempdir().expect("a temp folder");
    let root = root.path();
    project(root, fixture, Some(target));
    generate(&request(fixture, target), &place(root))
        .unwrap_or_else(|error| panic!("{target}: {error}"));

    let library = root.join("worker-clients").join(target);
    let calls = match target {
        "javascript" => javascript_calls(&library),
        "rust" => rust_calls(&library),
        "python" => python_calls(&library),
        _ => go_calls(&library),
    };
    // Each public function of the fixture has its call, and no other id is there.
    let ids: BTreeSet<&str> = calls.iter().map(|call| call.id.as_str()).collect();
    let wanted: BTreeSet<&str> = fixture
        .iter()
        .flat_map(|(_, _, ids)| ids.iter().copied())
        .collect();
    assert_eq!(ids, wanted, "{target}: the ids of the generated calls");

    let (file, text, expected) = match target {
        "javascript" => javascript_caller(&calls),
        "rust" => rust_caller(&calls),
        "python" => python_caller(&calls),
        _ => go_caller(&calls),
    };
    let caller = root.join("workers/caller");
    fs::create_dir_all(caller.join(&file).parent().expect("a parent")).expect("folder");
    fs::write(caller.join(&file), &text).expect("the caller");

    let compose = load_compose(&root.join("worker-compose.yaml")).expect("compose");
    let checked = read_target("workers/caller", &compose.base_dir, Some(&compose))
        .unwrap_or_else(|error| panic!("{target}: {error}"));
    let interfaces = checked.interfaces(&HashMap::new()).expect("interfaces");
    let reads = checked.reads(&interfaces).expect("reads");
    let read = reads
        .iter()
        .find(|read| read.name == "caller")
        .expect("the read of the caller");
    let found: Vec<(usize, String)> = read
        .scan
        .calls
        .iter()
        .filter(|call| call.how == "binding")
        .map(|call| (call.line, call.target.clone().unwrap_or_default()))
        .collect();
    assert_eq!(found, expected, "{target}: the calls of\n{text}");
}

/// The error of `fx::generate` for the fixture in `target`.
fn refused(fixture: &[(&str, bool, &[&str])], target: &str) -> String {
    let root = tempfile::tempdir().expect("a temp folder");
    project(root.path(), fixture, None);
    generate(&request(fixture, target), &place(root.path()))
        .expect_err("refused")
        .to_string()
}

/// The compose file, a folder or a package folder with `interface.json` for
/// each worker of the fixture, and a worker `caller` in the language of `target`.
fn project(root: &Path, fixture: &[(&str, bool, &[&str])], target: Option<&str>) {
    let mut compose = String::from("containers:\n");
    for (key, path, ids) in fixture {
        let folder = if *path {
            compose.push_str(&format!("  {key}:\n    worker: path://workers/{key}\n"));
            let folder = root.join("workers").join(key);
            fs::create_dir_all(&folder).expect("folder");
            fs::write(
                folder.join("iii.worker.yaml"),
                format!("name: {key}\nlanguage: rust\n"),
            )
            .expect("manifest");
            folder
        } else {
            compose.push_str(&format!(
                "  {key}:\n    worker: package://{key}\n    version: 0.1.0\n"
            ));
            let folder = root.join(".iii/workers").join(key);
            fs::create_dir_all(&folder).expect("folder");
            folder
        };
        let functions: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect();
        fs::write(
            folder.join("interface.json"),
            serde_json::json!({ "functions": functions }).to_string(),
        )
        .expect("interface");
    }
    if let Some(target) = target {
        compose.push_str("  caller:\n    worker: path://workers/caller\n");
        let folder = root.join("workers/caller");
        fs::create_dir_all(&folder).expect("folder");
        let manifest = match target {
            "javascript" => "language: javascript\nscripts:\n  start: node worker.js\n",
            "python" => "language: python\nscripts:\n  start: python worker.py\n",
            "rust" => "language: rust\ndeploy: binary\nbin: caller\n",
            _ => "language: go\ndeploy: binary\nbin: caller\n",
        };
        fs::write(
            folder.join("iii.worker.yaml"),
            format!("name: caller\n{manifest}"),
        )
        .expect("manifest");
        fs::write(
            folder.join("cases.json"),
            r#"{"cases": [{"function": "caller::run", "payload": {}}]}"#,
        )
        .expect("cases");
        match target {
            "rust" => fs::write(folder.join("Cargo.toml"), "").expect("Cargo.toml"),
            "go" => fs::write(folder.join("go.mod"), "module caller\n").expect("go.mod"),
            _ => {}
        }
    }
    fs::write(root.join("worker-compose.yaml"), compose).expect("compose");
}

fn request(fixture: &[(&str, bool, &[&str])], target: &str) -> GenerateRequest {
    GenerateRequest {
        file: None,
        target: target.into(),
        workers: fixture.iter().map(|(key, _, _)| key.to_string()).collect(),
        ..GenerateRequest::default()
    }
}

fn place(root: &Path) -> Place {
    Place {
        compose: Some(root.join("worker-compose.yaml")),
        working: root.to_path_buf(),
    }
}

/// The files of a folder of the library, by name, with their text.
fn files(folder: &Path, end: &str, skip: &[&str]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = fs::read_dir(folder)
        .expect("read the folder")
        .filter_map(|entry| {
            let path = entry.expect("entry").path();
            let name = path.file_name()?.to_str()?.to_string();
            let stem = name.strip_suffix(end)?.to_string();
            (!skip.contains(&stem.as_str()))
                .then(|| (stem, fs::read_to_string(&path).expect("read")))
        })
        .collect();
    out.sort();
    out
}

/// The text between the first `quote` after `marker` and the next one.
fn quoted(line: &str, marker: &str, quote: char) -> Option<String> {
    let rest = &line[line.find(marker)? + marker.len()..];
    let rest = &rest[rest.find(quote)? + 1..];
    Some(rest[..rest.find(quote)?].to_string())
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

// ---------------------------------------------------------------- the generated calls

/// `<worker>.js`: `export default function __iii_calls(client) { return { state: { set: async (input) =>
/// client().call({ function_id: 'state::set', ... }) } } }`, two spaces a level.
fn javascript_calls(library: &Path) -> Vec<Call> {
    let mut out = Vec::new();
    for (_, text) in files(library, ".js", &["index", "client"]) {
        let mut names: Vec<String> = Vec::new();
        let body = text
            .lines()
            .skip_while(|line| line.trim() != "return {")
            .skip(1);
        for line in body.take_while(|line| line.trim() != "}") {
            let trimmed = line.trim();
            // A doc comment of a call.
            if trimmed.starts_with('/') || trimmed.starts_with('*') {
                continue;
            }
            let Some((key, value)) = trimmed.split_once(": ") else {
                continue;
            };
            let key = key.trim_matches('\'').to_string();
            let depth = indent(line) / 2 - 2;
            names.truncate(depth);
            if value == "{" {
                names.push(key);
            } else if let Some(id) = quoted(line, "function_id:", '\'') {
                let names: Vec<String> = names.iter().cloned().chain([key]).collect();
                out.push(Call {
                    import: names[0].clone(),
                    names,
                    id,
                });
            }
        }
    }
    out
}

/// `src/<module>.rs`: `pub mod <name> {` nests, four spaces a level; a method
/// of `Calls` is `pub async fn <name>(` and its call `client::call(self.client, "<id>"`.
fn rust_calls(library: &Path) -> Vec<Call> {
    let mut out = Vec::new();
    for (module, text) in files(&library.join("src"), ".rs", &["lib", "client"]) {
        let mut mods: Vec<String> = Vec::new();
        let mut method: Option<(usize, String)> = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(name) = trimmed
                .strip_prefix("pub mod ")
                .and_then(|rest| rest.strip_suffix(" {"))
            {
                mods.truncate(indent(line) / 4);
                mods.push(name.to_string());
            } else if let Some(rest) = trimmed.strip_prefix("pub async fn ") {
                let name = rest.split('(').next().unwrap_or_default().to_string();
                method = Some((indent(line) / 4, name));
            } else if let Some(id) = quoted(line, "client::call(self.client,", '"') {
                let (level, name) = method.take().expect("a method before its call");
                let names: Vec<String> = [module.clone()]
                    .into_iter()
                    .chain(mods[..level - 1].iter().cloned())
                    .chain([name])
                    .collect();
                out.push(Call {
                    import: module.clone(),
                    names,
                    id,
                });
            }
        }
    }
    out
}

/// `worker_clients/<module>.py`: the class `Calls` of the module, a group
/// `self.<name> = <Class>(client)`, a call `def <name>(self` (and `async def`)
/// with `call("<id>"` (or `call_async`).
fn python_calls(library: &Path) -> Vec<Call> {
    let mut out = Vec::new();
    for (module, text) in files(
        &library.join("worker_clients"),
        ".py",
        &["__init__", "client"],
    ) {
        let mut paths: HashMap<String, Vec<String>> =
            HashMap::from([("Calls".to_string(), vec![module.clone()])]);
        let mut class = None;
        let mut def = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(name) = line
                .strip_prefix("class ")
                .and_then(|rest| rest.strip_suffix(':'))
            {
                class = paths.get(name).cloned();
            } else if let Some((attribute, value)) = trimmed
                .strip_prefix("self.")
                .and_then(|rest| rest.split_once(" = "))
                && let Some(child) = value.strip_suffix("(client)")
                && let Some(path) = &class
            {
                let path = path
                    .iter()
                    .cloned()
                    .chain([attribute.to_string()])
                    .collect();
                paths.insert(child.to_string(), path);
            } else if let Some(rest) = trimmed
                .strip_prefix("def ")
                .or_else(|| trimmed.strip_prefix("async def "))
                && rest.contains("(self")
            {
                def = rest.split('(').next().map(str::to_string);
            } else if let Some(id) = quoted(line, "._client.call", '"')
                && let Some(path) = &class
            {
                let name = def.take().expect("a def before its call");
                out.push(Call {
                    import: module.clone(),
                    names: path.iter().cloned().chain([name]).collect(),
                    id,
                });
            }
        }
    }
    out
}

/// `<folder>/<package>.go`: `package <name>`, a method `func (c Calls) <Name>(`
/// and its call `client.Call[...](ctx, c.client, "<id>"`. The import is `worker-clients/<folder>`.
fn go_calls(library: &Path) -> Vec<Call> {
    let mut out = Vec::new();
    let mut folders: Vec<String> = fs::read_dir(library)
        .expect("read the library")
        .filter_map(|entry| {
            let path = entry.expect("entry").path();
            path.is_dir()
                .then(|| path.file_name()?.to_str().map(str::to_string))
                .flatten()
        })
        .filter(|name| name != "client")
        .collect();
    folders.sort();
    for folder in folders {
        for (_, text) in files(&library.join(&folder), ".go", &[]) {
            let mut package = String::new();
            let mut method = None;
            for line in text.lines() {
                if let Some(name) = line.strip_prefix("package ") {
                    package = name.to_string();
                } else if let Some(rest) = line.strip_prefix("func (c Calls) ") {
                    method = rest.split('(').next().map(str::to_string);
                } else if let Some(id) = quoted(line, "c.client,", '"') {
                    let name = method.take().expect("a method before its call");
                    out.push(Call {
                        import: format!("worker-clients/{folder}"),
                        names: vec![package.clone(), name],
                        id,
                    });
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------- the callers

/// The text of a caller: lines, and the line and id of each call.
struct Caller {
    lines: Vec<String>,
    expected: Vec<(usize, String)>,
}

impl Caller {
    fn line(&mut self, text: impl Into<String>) {
        self.lines.push(text.into());
    }

    fn call(&mut self, text: String, id: &str) {
        self.lines.push(text);
        self.expected.push((self.lines.len(), id.to_string()));
    }

    fn done(self, file: &str) -> (String, String, Vec<(usize, String)>) {
        (
            file.to_string(),
            self.lines.join("\n") + "\n",
            self.expected,
        )
    }
}

fn new_caller() -> Caller {
    Caller {
        lines: Vec::new(),
        expected: Vec::new(),
    }
}

/// `state.webhookListener.status(x)`; a key that is no name is `['1x']`.
fn javascript_caller(calls: &[Call]) -> (String, String, Vec<(usize, String)>) {
    let name = |key: &str| {
        let mut chars = key.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    };
    let path = |names: &[String]| {
        names[1..].iter().fold(names[0].clone(), |path, key| {
            if name(key) {
                format!("{path}.{key}")
            } else {
                format!("{path}['{key}']")
            }
        })
    };
    let imports: BTreeSet<&str> = calls.iter().map(|call| call.import.as_str()).collect();
    let mut caller = new_caller();
    let imports: Vec<&str> = imports.into_iter().chain(["withClient"]).collect();
    caller.line(format!(
        "import {{ {} }} from 'worker-clients'",
        imports.join(", ")
    ));
    for call in calls {
        caller.call(format!("await {}({{}})", path(&call.names)), &call.id);
        caller.call(
            format!("await withClient(c).{}({{}})", path(&call.names)),
            &call.id,
        );
    }
    caller.done("worker.js")
}

/// `worker_clients::state::a::b::c_d(input).await` and
/// `with_client(c).state().a().b().c_d(input).await`.
fn rust_caller(calls: &[Call]) -> (String, String, Vec<(usize, String)>) {
    let mut caller = new_caller();
    caller.line("use worker_clients::with_client;");
    caller.line("async fn run(c: &iii_sdk::IIIClient, input: Input) {");
    for call in calls {
        caller.call(
            format!(
                "    worker_clients::{}(input).await;",
                call.names.join("::")
            ),
            &call.id,
        );
        let (last, groups) = call.names.split_last().expect("a name");
        let groups: String = groups.iter().map(|group| format!(".{group}()")).collect();
        caller.call(
            format!("    with_client(c){groups}.{last}(input).await;"),
            &call.id,
        );
    }
    caller.line("}");
    caller.done("src/main.rs")
}

/// `state.set({})`, `state.set_async({})` (each is a call of the module) and
/// `with_client(c).state.set({})`.
fn python_caller(calls: &[Call]) -> (String, String, Vec<(usize, String)>) {
    let imports: BTreeSet<&str> = calls.iter().map(|call| call.import.as_str()).collect();
    let imports: Vec<&str> = imports.into_iter().chain(["with_client"]).collect();
    let mut caller = new_caller();
    caller.line(format!("from worker_clients import {}", imports.join(", ")));
    for call in calls {
        caller.call(format!("{}({{}})", call.names.join(".")), &call.id);
        caller.call(
            format!("with_client(c).{}({{}})", call.names.join(".")),
            &call.id,
        );
    }
    caller.done("worker.py")
}

/// `state.Set(ctx, input)` and `state.With(c).Set(ctx, input)`, with the
/// package name that the generated file gives.
fn go_caller(calls: &[Call]) -> (String, String, Vec<(usize, String)>) {
    let imports: BTreeSet<&str> = calls.iter().map(|call| call.import.as_str()).collect();
    let mut caller = new_caller();
    caller.line("package main");
    caller.line("import (");
    caller.line("\t\"context\"");
    for import in imports {
        caller.line(format!("\t\"{import}\""));
    }
    caller.line(")");
    caller.line("func run(ctx context.Context, c *iii.Client, input any) {");
    for call in calls {
        let (package, name) = (&call.names[0], &call.names[1]);
        caller.call(format!("\t{package}.{name}(ctx, input)"), &call.id);
        caller.call(format!("\t{package}.With(c).{name}(ctx, input)"), &call.id);
    }
    caller.line("}");
    caller.done("main.go")
}
