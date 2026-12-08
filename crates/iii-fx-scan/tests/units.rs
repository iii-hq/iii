// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Small workers for the parts of the scan that break first. Each expected
//! value is the output of the reference scanner (scan.py) for the same files.

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::{EFFECT, LANGUAGES, START, language_of, scan, source_files};
use serde_json::{Value, json};

/// A new worker folder with these files, under the temp folder of the tests.
fn worker(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan")
        .join(name);
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    folder
}

fn scan_json(folder: &Path) -> Value {
    serde_json::to_value(scan(folder, None).expect("the scan")).expect("JSON")
}

const TYPESCRIPT: &str = r#"import { registerWorker } from 'iii-sdk'
const iii = registerWorker(process.env.III_URL!)
const SAVE = 'notes::save'

async function callIt(id: string, payload: unknown) {
  return iii.call({ function_id: id, payload })
}

await iii.call({ function_id: 'state::get', payload: {} })

iii.registerFunction('orders::save', async (input) => {
  await iii.call({ function_id: SAVE, payload: input })
  return callIt('audit::log', input)
}) satisfies Fx<Idempotent>

iii.registerFunction('orders::price', async ({ qty }) => {
  return { total: qty } satisfies Fx<Deterministic>
})
"#;

/// A fixed text, a constant, a parameter of a helper (one step), the start,
/// a law on a registration, and a law inside a handler.
#[test]
fn typescript_constant_helper_start_and_laws() {
    let folder = worker("typescript", &[("worker.ts", TYPESCRIPT)]);
    assert_eq!(
        scan_json(&folder),
        json!({
            "calls": [
                {"file": "worker.ts", "line": 9, "target": "state::get", "how": "fixed text", "text": "'state::get'", "functions": ["start"]},
                {"file": "worker.ts", "line": 12, "target": "notes::save", "how": "constant", "text": "SAVE", "functions": ["orders::save"]},
                {"file": "worker.ts", "line": 13, "target": "audit::log", "how": "helper", "text": "'audit::log'", "functions": ["orders::save"]}
            ],
            "types": [
                {"file": "worker.ts", "line": 17, "lines": [17, 17], "text": "Deterministic", "effect": null,
                 "why": "a law goes on the statement that registers one function", "functions": ["orders::price"]}
            ],
            "functions": {
                "orders::price": [["worker.ts", 16, 18]],
                "orders::save": [["worker.ts", 5, 7], ["worker.ts", 11, 14]]
            },
            "observers": [],
            "private": [],
            "laws": {"orders::save": ["idempotent"]}
        })
    );
}

const PYTHON: &str = r#"from iii import register_worker

iii = register_worker("ws://localhost:49134")
AUDIT = "audit::log"


def review(payload):
    iii.call({"function_id": AUDIT, "payload": payload})
    return payload


iii.register_function("audit::review", review, private=True)
iii.observe({"function_id": "http::on-request", "args": {"method": "POST", "path": "/review"}}, "audit::review")
"#;

/// A constant, a handler by its name, a private function, and an observer.
#[test]
fn python_constant_private_and_observer() {
    let folder = worker("python", &[("worker.py", PYTHON)]);
    assert_eq!(
        scan_json(&folder),
        json!({
            "calls": [
                {"file": "worker.py", "line": 8, "target": "audit::log", "how": "constant", "text": "AUDIT", "functions": ["audit::review"]}
            ],
            "types": [],
            "functions": {"audit::review": [["worker.py", 7, 9], ["worker.py", 12, 12]]},
            "observers": [
                {"file": "worker.py", "line": 13, "source": "http::on-request", "target": "audit::review",
                 "args": "{\"method\": \"POST\", \"path\": \"/review\"}", "functions": ["start"]}
            ],
            "private": ["audit::review"],
            "laws": {}
        })
    );
}

const RUST: &str = r#"use iii_sdk::{CallRequest, RegisterFunction, register_worker};

const GET: &str = "state::get";

async fn fetch(iii: &III, id: &str) -> Value {
    iii.call(CallRequest::new(id, json!({}))).await
}

#[tokio::main]
async fn main() {
    let iii = register_worker("ws://localhost:49134");
    iii.call(CallRequest::new(GET, json!({}))).await;
    iii.register_function("notes::get", RegisterFunction::new_async(get).fx::<Idempotent>());
}

async fn get(input: Value) -> Value {
    fetch(&iii, "state::list").await
}

#[cfg(test)]
mod tests {
    fn helper() {
        iii.call(CallRequest::new("tests::only", json!({})));
    }
}
"#;

/// `main` is the start, a helper with the id as a parameter, a law on the
/// handler of a registration, and a call in `mod tests` that is not the worker's.
#[test]
fn rust_start_helper_law_and_test_module() {
    let folder = worker("rust", &[("src/main.rs", RUST)]);
    assert_eq!(
        scan_json(&folder),
        json!({
            "calls": [
                {"file": "src/main.rs", "line": 12, "target": "state::get", "how": "constant", "text": "GET", "functions": ["start"]},
                {"file": "src/main.rs", "line": 17, "target": "state::list", "how": "helper", "text": "\"state::list\"", "functions": ["notes::get"]}
            ],
            "types": [],
            "functions": {"notes::get": [["src/main.rs", 5, 7], ["src/main.rs", 13, 13], ["src/main.rs", 16, 18]]},
            "observers": [],
            "private": [],
            "laws": {"notes::get": ["idempotent"]}
        })
    );
    assert_eq!(START, "start");
}

/// Hidden files and folders, tests, dependencies, build output, probes and
/// generated bindings are not the worker's source.
#[test]
fn skipped_files() {
    let call = "iii.call({ function_id: \"x::y\" })\n";
    let mut files = vec![
        ("main.ts", "export const a = 1\n"),
        ("sub/lib.py", "x = 1\n"),
    ];
    for skipped in [
        ".hidden/x.ts",
        ".editor.ts",
        "foo.test.ts",
        "foo_test.go",
        "test_foo.py",
        "foo_test.rs",
        "tests/x.py",
        "node_modules/m/index.js",
        "dist/x.js",
        "zz_iii_fx_probe.ts",
        "notes.md",
    ] {
        files.push((skipped, call));
    }
    files.push((
        "gen.ts",
        "\n \t// iii:generated by test\niii.call({ function_id: \"x::y\" })\n",
    ));
    files.push(("gen.py", "# iii:generated\n"));
    let folder = worker("skipped", &files);

    let read = source_files(&folder).expect("the source files");
    let read: Vec<(&str, &str)> = read.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        read,
        [
            (
                "main.ts",
                "sha256:a3b135bcfeaabda5d6780642cf256059889ad4649c9ba4f7a4d5d6e83a68b402"
            ),
            (
                "sub/lib.py",
                "sha256:9e26bf369911c45c243c684147b23fc9e1dcfcf257d299a1c632016a6fcd33f4"
            ),
        ]
    );
    assert_eq!(
        scan_json(&folder),
        json!({"calls": [], "types": [], "functions": {}, "observers": [], "private": [], "laws": {}})
    );
    assert_eq!(scan_json(&folder.join("not-there")), scan_json(&folder));
}

/// Python's int() stops the reference scan on `0x10`: the port stops too.
#[test]
fn a_number_that_is_not_decimal_stops_the_scan() {
    let folder = worker(
        "hex",
        &[(
            "worker.ts",
            "type Pg = Host<'pg.internal', 0x10>\nawait pg() satisfies Fx<Connect<Pg>>\n",
        )],
    );
    let error = scan(&folder, None).expect_err("0x10 is not a decimal integer");
    assert!(error.to_string().contains("0x10"), "{error}");
}

#[test]
fn effect_regex_and_languages() {
    let found = EFFECT.captures("fx.Write[Stock]").expect("an effect type");
    assert_eq!((&found[1], &found[2]), ("Write", "Stock"));
    assert!(EFFECT.captures("Idempotent").is_none());
    assert_eq!(LANGUAGES.len(), 7);
    assert_eq!(language_of(".ts").map(|(name, _)| name), Some("javascript"));
    assert!(language_of(".md").is_none());
}
