// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The projects of the tests of `fx::generate`: the six fixture interfaces
//! (`tests/fx/<worker>/interface.json`), or workers with only function ids.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use iii_compose::fx::Place;
use iii_compose::fx::generate::GenerateRequest;

/// The fixture workers, and the language of each one (`None`: a package).
pub const WORKERS: [(&str, Option<&str>); 6] = [
    ("audit", Some("python")),
    ("http", None),
    ("notes", Some("rust")),
    ("orders", Some("typescript")),
    ("state", Some("rust")),
    ("stock", Some("go")),
];

/// The iii-sdk of the Rust workers of the project, and the Go SDK of its Go worker.
pub const RUST_SDK: &str = "iii-sdk = \"=0.28.0-alpha.4\"\n";
pub const GO_SDK: &str = "v0.28.0-alpha.4";

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fx")
}

pub fn cargo_toml(dependency: &str) -> String {
    format!(
        "[package]\nname = \"w\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependency}"
    )
}

pub fn go_mod(version: &str) -> String {
    format!(
        "module stock\n\ngo 1.26.0\n\nrequire github.com/iii-hq/iii/sdk/packages/go/iii {version}\n"
    )
}

/// The folder of a `path://` worker, with its manifest.
pub fn path_worker(root: &Path, name: &str, language: &str) -> PathBuf {
    let folder = root.join("workers").join(name);
    fs::create_dir_all(&folder).expect("folder");
    fs::write(
        folder.join("iii.worker.yaml"),
        format!("name: {name}\nlanguage: {language}\n"),
    )
    .expect("manifest");
    folder
}

/// An `interface.json` of these function ids.
pub fn interface(folder: &Path, ids: &[&str]) {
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

/// A project of the six fixtures: the compose file, and a folder for each
/// worker with `iii.worker.yaml`, `interface.json`, and the SDK of its language.
pub fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a temp folder");
    let mut compose = String::from("containers:\n");
    for (name, language) in WORKERS {
        let folder = match language {
            Some(language) => {
                compose.push_str(&format!("  {name}:\n    worker: path://workers/{name}\n"));
                let folder = path_worker(root.path(), name, language);
                match language {
                    "rust" => fs::write(folder.join("Cargo.toml"), cargo_toml(RUST_SDK)),
                    "go" => fs::write(folder.join("go.mod"), go_mod(GO_SDK)),
                    _ => Ok(()),
                }
                .expect("the SDK");
                folder
            }
            None => {
                compose.push_str(&format!(
                    "  {name}:\n    worker: package://{name}\n    version: 0.23.6\n"
                ));
                let folder = root.path().join(".iii/workers").join(name);
                fs::create_dir_all(&folder).expect("folder");
                folder
            }
        };
        fs::copy(
            fixtures().join(name).join("interface.json"),
            folder.join("interface.json"),
        )
        .expect("interface");
    }
    fs::write(root.path().join("worker-compose.yaml"), compose).expect("compose");
    root
}

/// A project in `root`: each worker, of `language`, with an interface of
/// these function ids.
pub fn small_project(root: &Path, language: &str, workers: &[(&str, &[&str])]) -> PathBuf {
    let mut compose = String::from("containers:\n");
    for (name, ids) in workers {
        compose.push_str(&format!("  {name}:\n    worker: path://workers/{name}\n"));
        interface(&path_worker(root, name, language), ids);
    }
    fs::write(root.join("worker-compose.yaml"), compose).expect("compose");
    root.to_path_buf()
}

pub fn place(root: &Path) -> Place {
    Place {
        compose: Some(root.join("worker-compose.yaml")),
        working: root.to_path_buf(),
    }
}

pub fn request(target: &str, workers: &[&str]) -> GenerateRequest {
    GenerateRequest {
        file: None,
        target: target.into(),
        workers: workers.iter().map(|w| w.to_string()).collect(),
        ..GenerateRequest::default()
    }
}

/// The files under a folder, by path with `/`, with their text.
pub fn files(folder: &Path) -> Vec<(String, String)> {
    fn walk(folder: &Path, prefix: &str, out: &mut Vec<(String, String)>) {
        for entry in fs::read_dir(folder).expect("read the folder") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), &format!("{name}/"), out);
            } else {
                out.push((name, fs::read_to_string(entry.path()).expect("read")));
            }
        }
    }
    let mut out = Vec::new();
    walk(folder, "", &mut out);
    out.sort();
    out
}

pub fn names(folder: &Path) -> Vec<String> {
    files(folder).into_iter().map(|(name, _)| name).collect()
}

pub fn all() -> Vec<&'static str> {
    WORKERS.iter().map(|(name, _)| *name).collect()
}
