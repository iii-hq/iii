// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What is test code. In Rust the code says it: `#[cfg(test)]` on the `mod` of
//! the file or on a parent, or the `tests/`, `benches/` or `examples/` of the
//! package beside `src`. The name of a file or of a module says nothing:
//! `database::testConnection` is in `src/handlers/test_connection.rs`. In the
//! other languages the names of their test tools count.

use std::fs;
use std::path::{Path, PathBuf};

use iii_fx_scan::{path_modules, scan, source_files};
use serde_json::{Value, json};

/// The folder `w` of a new repository with these files.
fn worker(base: &tempfile::TempDir, files: &[(&str, &str)]) -> PathBuf {
    let root = fs::canonicalize(base.path()).expect("the real path");
    fs::create_dir_all(root.join(".git")).expect("make the folder");
    for (file, text) in files {
        let path = root.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    root.join("w")
}

fn scan_json(folder: &Path) -> Value {
    serde_json::to_value(scan(folder, None).expect("the scan")).expect("JSON")
}

const TOML: (&str, &str) = ("w/Cargo.toml", "[package]\nname = \"w\"\n");

/// A file that registers `w::ping`, whose handler calls `db::write`.
const HANDLER: &str = r#"
pub fn register(iii: &IIIClient) {
    iii.register_function("w::ping", RegisterFunction::new(ping));
}

pub fn ping(input: In) -> Out {
    iii.call(CallRequest::new("db::write", input))
}
"#;

/// Whether the scan finds `w::ping` with its call to `db::write`; false when
/// it finds nothing of the two.
fn finds(files: &[(&str, &str)]) -> bool {
    let base = tempfile::tempdir().expect("a temp folder");
    let found = scan_json(&worker(&base, &[&[TOML], files].concat()));
    let function = found["functions"].get("w::ping").is_some();
    let calls = found["calls"].as_array().expect("the calls");
    let call = calls
        .iter()
        .any(|c| c["target"] == "db::write" && c["functions"] == serde_json::json!(["w::ping"]));
    assert_eq!(function, call, "{files:?}: {found:#}");
    assert!(call || calls.is_empty(), "{files:?}: {found:#}");
    call
}

/// Product code in a file, a folder or a module with the name of a test.
#[test]
fn a_name_does_not_make_rust_code_a_test() {
    let inline = format!("mod tests {{\n{HANDLER}\n}}\nfn main() {{ tests::register(&iii); }}\n");
    let nested = format!("mod test {{ mod tests {{\n{HANDLER}\n}} }}\nfn main() {{}}\n");
    let both = "#[cfg(test)]\nmod t { mod x; }\n#[cfg(not(test))]\nmod test_x;\nfn main() {}\n";
    let any = "#[cfg(any(test, feature = \"x\"))]\nmod load_test;\nfn main() {}\n";
    let not = "#[cfg(not(test))]\nmod load_test;\nfn main() {}\n";
    let string = "#[cfg(feature = \"all(test)\")]\nmod load_test;\nfn main() {}\n";
    let cases: Vec<Vec<(&str, &str)>> = vec![
        // As `database` and `storage` of the workers.
        vec![
            ("w/src/main.rs", "mod handlers;\nfn main() {}\n"),
            ("w/src/handlers/mod.rs", "pub mod test_connection;\n"),
            ("w/src/handlers/test_connection.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod load_test;\nfn main() {}\n"),
            ("w/src/load_test.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod load_tests;\nfn main() {}\n"),
            ("w/src/load_tests.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod tests;\nfn main() {}\n"),
            ("w/src/tests.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod tests;\nfn main() {}\n"),
            ("w/src/tests/mod.rs", "mod ping;\n"),
            ("w/src/tests/ping.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod test;\nfn main() {}\n"),
            ("w/src/test/mod.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod a;\nfn main() {}\n"),
            ("w/src/a.rs", "mod examples;\n"),
            ("w/src/a/examples.rs", "mod ping;\n"),
            ("w/src/a/examples/ping.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod benches;\nfn main() {}\n"),
            ("w/src/benches/mod.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod e2e;\nfn main() {}\n"),
            ("w/src/e2e/mod.rs", HANDLER),
        ],
        // A folder that is not of tests, which a `mod` names.
        vec![
            ("w/src/main.rs", "mod target;\nfn main() {}\n"),
            ("w/src/target/mod.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod vendor { mod dist; }\nfn main() {}\n"),
            ("w/src/vendor/dist.rs", HANDLER),
        ],
        // A crate root that is not in `src`.
        vec![
            ("w/main.rs", "mod examples;\nfn main() {}\n"),
            ("w/examples/mod.rs", "mod ping;\n"),
            ("w/examples/ping.rs", HANDLER),
        ],
        // A module in the source, with no `#[cfg(test)]`.
        vec![("w/src/main.rs", &inline)],
        vec![("w/src/main.rs", &nested)],
        // No `mod` names it that the scan reads: a macro, an `include!`, nothing.
        vec![
            ("w/src/main.rs", "modules! { load_test }\nfn main() {}\n"),
            ("w/src/load_test.rs", HANDLER),
        ],
        vec![
            (
                "w/src/main.rs",
                "include!(\"load_test.rs\");\n#[cfg(test)]\nmod load_test;\nfn main() {}\n",
            ),
            ("w/src/load_test.rs", HANDLER),
        ],
        vec![
            (
                "w/src/main.rs",
                "mod a;\ncfg_if! { if #[cfg(unix)] { mod load; } }\nfn main() {}\n",
            ),
            ("w/src/a.rs", "#[cfg(test)]\nmod load;\n"),
            ("w/src/a/load.rs", ""),
            ("w/src/load.rs", HANDLER),
        ],
        // Also in the build that is not of the tests.
        vec![
            ("w/src/main.rs", both),
            ("w/src/test_x.rs", HANDLER),
            ("w/src/t/x.rs", ""),
        ],
        vec![("w/src/main.rs", any), ("w/src/load_test.rs", HANDLER)],
        vec![("w/src/main.rs", not), ("w/src/load_test.rs", HANDLER)],
        vec![("w/src/main.rs", string), ("w/src/load_test.rs", HANDLER)],
        vec![
            (
                "w/src/main.rs",
                "mod a;\n#[cfg(test)]\nmod checks;\nfn main() {}\n",
            ),
            ("w/src/a.rs", "#[path = \"load_test.rs\"]\nmod load;\n"),
            (
                "w/src/checks.rs",
                "#[path = \"load_test.rs\"]\nmod load;\n#[test]\nfn t() {}\n",
            ),
            ("w/src/load_test.rs", HANDLER),
        ],
        // A binary that a module of tests names too.
        vec![
            ("w/src/lib.rs", "#[cfg(test)]\nmod tool;\n"),
            ("w/src/tool.rs", &inline),
        ],
    ];
    for files in cases {
        assert!(finds(&files), "{files:?}");
    }
}

/// The code says that it is a test: no function and no call of it is the worker's.
#[test]
fn the_code_says_that_rust_code_is_a_test() {
    let inline = format!("#[cfg(test)]\nmod checks {{\n{HANDLER}\n}}\nfn main() {{}}\n");
    let nested =
        format!("#[cfg(test)]\nmod checks {{ mod deep {{\n{HANDLER}\n}} }}\nfn main() {{}}\n");
    let all = format!(
        "#[cfg(all(test, target_os = \"linux\"))]\nmod checks {{\n{HANDLER}\n}}\nfn main() {{}}\n"
    );
    let function = "#[tokio::test]\nasync fn t() {\n    iii.register_function(\"w::ping\", RegisterFunction::new(|x| iii.call(CallRequest::new(\"db::write\", x))));\n}\nfn main() {}\n";
    let inner = format!("#![cfg(test)]\n{HANDLER}");
    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![("w/src/main.rs", &inline)],
        vec![("w/src/main.rs", &nested)],
        vec![("w/src/main.rs", &all)],
        vec![("w/src/main.rs", function)],
        // In its own file, also with a name that is not of a test.
        vec![
            (
                "w/src/main.rs",
                "#[cfg(test)]\nmod test_support;\nfn main() {}\n",
            ),
            ("w/src/test_support.rs", HANDLER),
        ],
        vec![
            (
                "w/src/main.rs",
                "/// Data.\n#[cfg(test)]\n#[allow(unused)]\npub(crate) mod fixtures;\nfn main() {}\n",
            ),
            ("w/src/fixtures/mod.rs", HANDLER),
        ],
        vec![
            (
                "w/src/main.rs",
                "#[cfg(all(test, any(target_os = \"linux\", feature = \"x\")))]\nmod kernel;\nfn main() {}\n",
            ),
            ("w/src/kernel.rs", HANDLER),
        ],
        vec![
            (
                "w/src/main.rs",
                "#[cfg(any(test, all(test, unix),))]\nmod kernel;\nfn main() {}\n",
            ),
            ("w/src/kernel.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod store;\nfn main() {}\n"),
            (
                "w/src/store.rs",
                "#[cfg(test)]\n#[path = \"store_checks.rs\"]\nmod tests;\n",
            ),
            ("w/src/store_checks.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod checks;\nfn main() {}\n"),
            ("w/src/checks.rs", &inner),
        ],
        // A parent of the module says it, in the same file or in another one.
        vec![
            (
                "w/src/main.rs",
                "#[cfg(test)]\nmod outer { pub mod ping; }\nfn main() {}\n",
            ),
            ("w/src/outer/ping.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "mod keeper;\nfn main() {}\n"),
            ("w/src/keeper.rs", "#[cfg(test)]\nmod tests;\n"),
            ("w/src/keeper/tests.rs", "mod edges;\n"),
            ("w/src/keeper/tests/edges.rs", "mod more;\n"),
            ("w/src/keeper/tests/edges/more.rs", HANDLER),
        ],
        // The folders of the package beside `src`.
        vec![
            ("w/src/main.rs", "fn main() {}\n"),
            ("w/tests/ping.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "#[cfg(test)]\nmod tests;\nfn main() {}\n"),
            ("w/src/tests.rs", "#[test]\nfn t() {}\n"),
            ("w/tests/common/mod.rs", HANDLER),
        ],
        vec![
            ("w/src/main.rs", "fn main() {}\n"),
            ("w/examples/ping.rs", HANDLER),
            ("w/crates/inner/src/lib.rs", ""),
            ("w/crates/inner/benches/ping.rs", HANDLER),
        ],
    ];
    for files in cases {
        assert!(!finds(&files), "{files:?}");
    }
}

/// Cargo builds the roots that the manifest names: a `#[cfg(test)] mod` of
/// another root does not make one a test.
#[test]
fn a_root_of_the_manifest_is_no_test() {
    let toml = |more: &str| format!("[package]\nname = \"w\"\n{more}");
    let main = "#[cfg(test)]\nmod runtime;\nfn main() {}\n";
    let lib = toml("[lib]\npath = \"src/runtime.rs\"\n");
    let dotted = toml("[lib]\npath = \"./src/../src/runtime.rs\"\n");
    let bin = toml("[[bin]]\nname = \"runtime\"\npath = \"src/runtime.rs\"\n");
    let example = toml("[[bin]]\nname = \"x\"\npath = \"examples/server.rs\"\n");
    let for_tests = toml(
        "[[bin]]\nname = \"x\"\npath = \"tests/fixtures/fake.rs\"\nrequired-features = [\"fake\"]\n",
    );
    let inner = "[package]\nname = \"inner\"\n[lib]\npath = \"src/runtime.rs\"\n";
    let support = "#[cfg(test)]\nmod support;\nfn main() {}\n";
    type Files<'a> = Vec<(&'a str, &'a str)>;
    let cases: Vec<(&str, bool, Files)> = vec![
        (
            "a lib",
            true,
            vec![
                ("w/Cargo.toml", &lib),
                ("w/src/main.rs", main),
                ("w/src/runtime.rs", HANDLER),
            ],
        ),
        (
            "a lib with dots",
            true,
            vec![
                ("w/Cargo.toml", &dotted),
                ("w/src/main.rs", main),
                ("w/src/runtime.rs", HANDLER),
            ],
        ),
        (
            "a bin",
            true,
            vec![
                ("w/Cargo.toml", &bin),
                ("w/src/main.rs", main),
                ("w/src/runtime.rs", HANDLER),
            ],
        ),
        (
            "no root",
            false,
            vec![("w/src/main.rs", main), ("w/src/runtime.rs", HANDLER)],
        ),
        (
            "a bin in a folder of examples",
            true,
            vec![
                ("w/Cargo.toml", &example),
                ("w/examples/server.rs", "mod ping;\nfn main() {}\n"),
                ("w/examples/ping.rs", HANDLER),
            ],
        ),
        (
            "a bin for the tests",
            false,
            vec![
                ("w/Cargo.toml", &for_tests),
                ("w/src/main.rs", "fn main() {}\n"),
                ("w/tests/fixtures/fake.rs", HANDLER),
            ],
        ),
        (
            "a package in the worker",
            true,
            vec![
                ("w/src/main.rs", "fn main() {}\n"),
                ("w/crates/inner/Cargo.toml", inner),
                ("w/crates/inner/src/main.rs", main),
                ("w/crates/inner/src/runtime.rs", HANDLER),
            ],
        ),
        (
            "a file of src/bin",
            true,
            vec![
                ("w/src/bin/server.rs", HANDLER),
                (
                    "w/src/bin/other.rs",
                    "#[cfg(test)]\n#[path = \"server.rs\"]\nmod server;\nfn main() {}\n",
                ),
            ],
        ),
        (
            "a module of a bin",
            false,
            vec![
                ("w/src/bin/server/main.rs", support),
                ("w/src/bin/server/support.rs", HANDLER),
            ],
        ),
        (
            "a test of a package in src",
            false,
            vec![
                ("w/src/main.rs", "fn main() {}\n"),
                ("w/src/helper/Cargo.toml", "[package]\nname = \"helper\"\n"),
                ("w/src/helper/src/lib.rs", ""),
                ("w/src/helper/tests/probe.rs", HANDLER),
            ],
        ),
        (
            "a module of a package in src",
            true,
            vec![
                ("w/src/main.rs", "fn main() {}\n"),
                ("w/src/helper/Cargo.toml", "[package]\nname = \"helper\"\n"),
                ("w/src/helper/src/lib.rs", "mod tests;\n"),
                ("w/src/helper/src/tests/mod.rs", HANDLER),
            ],
        ),
    ];
    for (name, found, files) in cases {
        assert_eq!(finds(&files), found, "{name}");
    }
}

/// The crate roots of a package in the worker are not known: no function of the
/// worker is read in full. No text of the file is in the reason.
#[test]
fn a_cargo_toml_that_does_not_parse_is_said() {
    let files = [
        ("w/src/main.rs", HANDLER),
        (
            "w/crates/inner/Cargo.toml",
            "[lib]\npath = \"src/secret.rs\"\npath =",
        ),
        ("w/crates/inner/src/main.rs", "#[cfg(test)]\nmod secret;\n"),
        ("w/crates/inner/src/secret.rs", ""),
    ];
    let base = tempfile::tempdir().expect("a temp folder");
    let folder = worker(&base, &[&[TOML], &files[..]].concat());
    let unread = json!([{
        "file": "crates/inner/Cargo.toml",
        "line": 1,
        "id": "w::ping",
        "why": "the worker has the local dependency `crates/inner` that the scan does not read: \
                the crate roots of its Cargo.toml are not known, it is not TOML",
    }]);
    assert_eq!(scan_json(&folder)["unread"], unread);

    // The manifest of the worker itself is an error.
    fs::write(folder.join("Cargo.toml"), "[lib]\npath =").expect("write the file");
    assert!(scan(&folder, None).is_err());
}

/// The library `crates/helper`, a path dependency of the worker.
fn with_library<'a>(files: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut all = vec![
        (
            "w/Cargo.toml",
            "[package]\nname = \"w\"\n\n[dependencies]\nhelper = { path = \"../crates/helper\" }\n",
        ),
        ("w/src/main.rs", "fn main() { helper::register(&iii); }\n"),
        ("crates/helper/Cargo.toml", "[package]\nname = \"helper\"\n"),
    ];
    all.extend(files);
    all
}

#[test]
fn a_path_dependency_has_the_same_rule() {
    assert!(finds(&with_library(&[
        ("crates/helper/src/lib.rs", "pub mod test_ping;\n"),
        ("crates/helper/src/test_ping.rs", HANDLER),
    ])));
    assert!(finds(&with_library(&[
        ("crates/helper/src/lib.rs", "mod examples;\n"),
        ("crates/helper/src/examples/mod.rs", HANDLER),
    ])));
    assert!(finds(&with_library(&[
        (
            "crates/helper/Cargo.toml",
            "[package]\nname = \"helper\"\n[lib]\npath = \"src/ping.rs\"\n"
        ),
        ("crates/helper/src/other.rs", "#[cfg(test)]\nmod ping;\n"),
        ("crates/helper/src/ping.rs", HANDLER),
    ])));
    assert!(!finds(&with_library(&[
        ("crates/helper/src/lib.rs", "#[cfg(test)]\nmod support;\n"),
        ("crates/helper/src/support.rs", HANDLER),
        ("crates/helper/tests/ping.rs", HANDLER),
        ("crates/helper/examples/ping.rs", HANDLER),
    ])));
}

/// `[dependencies]` says that a crate is in the worker, also a crate in a
/// folder of tests, in the worker or beside it. A vendored crate is not read.
#[test]
fn a_path_dependency_in_a_folder_of_tests_is_read() {
    for (path, folder, found) in [
        ("../tests/helper", "tests/helper", true),
        ("../examples/e2e/helper", "examples/e2e/helper", true),
        ("tests/helper", "w/tests/helper", true),
        ("src/examples/helper", "w/src/examples/helper", true),
        ("../vendor/helper", "vendor/helper", false),
        ("../vendor/tests/helper", "vendor/tests/helper", false),
    ] {
        let toml = format!(
            "[package]\nname = \"w\"\n\n[dependencies]\nhelper = {{ path = \"{path}\" }}\n"
        );
        let manifest = format!("{folder}/Cargo.toml");
        let lib = format!("{folder}/src/lib.rs");
        let files = [
            ("w/Cargo.toml", toml.as_str()),
            ("w/src/main.rs", "fn main() { helper::register(&iii); }\n"),
            (manifest.as_str(), "[package]\nname = \"helper\"\n"),
            (lib.as_str(), HANDLER),
        ];
        assert_eq!(finds(&files), found, "{path}");
    }
}

/// The files that the check hashes are the files that the scan reads.
#[test]
fn the_hashed_files_are_the_ones_that_the_scan_reads() {
    let base = tempfile::tempdir().expect("a temp folder");
    let folder = worker(
        &base,
        &[
            TOML,
            (
                "w/src/main.rs",
                "mod test_ping;\nmod target;\n#[cfg(test)]\nmod fixtures;\n#[path = \"../tests/out.rs\"]\nmod out;\nfn main() {}\n",
            ),
            ("w/src/test_ping.rs", HANDLER),
            ("w/src/target/mod.rs", ""),
            ("w/src/fixtures.rs", ""),
            ("w/tests/ping.rs", ""),
            ("w/tests/out.rs", ""),
            ("w/target/debug/x.rs", ""),
        ],
    );
    let files = source_files(&folder).expect("the files");
    let files: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        files,
        ["src/main.rs", "src/target/mod.rs", "src/test_ping.rs"]
    );
    let modules = path_modules(&folder, &[]).expect("the modules");
    assert_eq!(modules, [folder.join("tests/out.rs")]);
}

/// The names of the test tools of a language, and only of that language: Go
/// compiles `test_ping.go`, and no TypeScript tool reads `test_ping.ts`.
#[test]
fn the_other_languages_keep_the_names_of_their_tools() {
    let base = tempfile::tempdir().expect("a temp folder");
    let names = [
        "a.ts",
        "ping.test.js",
        "ping.test.ts",
        "ping.spec.js",
        "ping.spec.ts",
        "ping_test.go",
        "ping_test.py",
        "test_ping.go",
        "test_ping.js",
        "test_ping.py",
        "test_ping.ts",
        "src/tests/ping.go",
        "src/tests/ping.py",
        "src/tests/ping.ts",
    ];
    let paths: Vec<String> = names.iter().map(|name| format!("w/{name}")).collect();
    let files: Vec<(&str, &str)> = paths.iter().map(|path| (path.as_str(), "")).collect();
    let files = source_files(&worker(&base, &files)).expect("the files");
    let files: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        files,
        ["a.ts", "test_ping.go", "test_ping.js", "test_ping.ts"]
    );
}
