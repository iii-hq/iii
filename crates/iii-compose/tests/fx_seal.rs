// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The seal compiler (`fx::seal`) against the cases of `tests/fx/seal`: one file per case, with
//! its input and the seal or the diagnostics it gives. See `tests/fx/README.md`.
//!
//! `III_SEAL_BLESS=1` writes the digest of a case whose expected digest is `sha256:pin`, and
//! only when everything else in the case matches.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use iii_compose::fx::seal::{self, InterfaceSource, PathBase, Provenance, SealInput};
use iii_compose::fx::trust::Ceiling;
use iii_sandbox_contract::{SealDestination, SealId, WorkerMount, WorkerStartSealedRequest};
use serde_json::{Value, json};

const PIN: &str = "sha256:pin";

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fx/seal")
}

enum Interface {
    Absent,
    Unreadable,
    Bytes(Vec<u8>),
}

struct Case {
    name: String,
    path: PathBuf,
    fixture: Value,
}

impl Case {
    fn field<'a>(&'a self, key: &str) -> Option<&'a Value> {
        self.fixture.get(key).filter(|value| !value.is_null())
    }

    /// The interface as the case gives it; `None` when it is not a JSON document.
    fn document(&self) -> Option<Value> {
        if let Some(value) = self.field("interface") {
            return Some(value.clone());
        }
        let file = self.field("interface_file")?.as_str()?;
        let text = std::fs::read_to_string(dir().join(file)).expect("interface_file");
        Some(serde_json::from_str(&text).expect("interface_file is JSON"))
    }

    fn interface(&self, document: Option<&Value>) -> Interface {
        if let Some(text) = self.field("interface_text") {
            return Interface::Bytes(text.as_str().expect("text").as_bytes().to_vec());
        }
        if let Some(document) = document {
            return Interface::Bytes(serde_json::to_vec_pretty(document).expect("bytes"));
        }
        match self.field("interface_state").and_then(Value::as_str) {
            Some("unreadable") => Interface::Unreadable,
            Some("absent") | None => Interface::Absent,
            Some(other) => panic!("{}: unknown interface_state {other}", self.name),
        }
    }

    fn provenance(&self) -> Provenance {
        match self.field("provenance").and_then(Value::as_str) {
            None | Some("path-current") => Provenance::PathCurrent,
            Some("path-stale-refuse") => Provenance::PathStale { refuse: true },
            Some("path-stale-warn") => Provenance::PathStale { refuse: false },
            Some("path-not-compared") => Provenance::PathNotCompared,
            Some("package-bound") => Provenance::PackageBound,
            Some("package-unbound") => Provenance::PackageUnbound,
            Some(other) => panic!("{}: unknown provenance {other}", self.name),
        }
    }

    fn ceiling(&self) -> Ceiling {
        match self.field("ceiling").and_then(Value::as_str) {
            None | Some("confirmed") => Ceiling::Confirmed,
            Some("self-declared") => Ceiling::SelfDeclared,
            Some(other) => panic!("{}: unknown ceiling {other}", self.name),
        }
    }

    fn env(&self) -> BTreeMap<String, String> {
        self.field("env")
            .map(|env| serde_json::from_value(env.clone()).expect("env"))
            .unwrap_or_default()
    }

    fn library(&self) -> Vec<WorkerMount> {
        self.field("library")
            .map(|library| serde_json::from_value(library.clone()).expect("library"))
            .unwrap_or_default()
    }

    fn protected(&self) -> Vec<String> {
        self.field("protected")
            .map(|protected| serde_json::from_value(protected.clone()).expect("protected"))
            .unwrap_or_default()
    }

    fn listener_ports(&self) -> Vec<u16> {
        self.field("listener_ports")
            .map(|ports| serde_json::from_value(ports.clone()).expect("listener_ports"))
            .unwrap_or_default()
    }

    fn engine(&self) -> SealDestination {
        serde_json::from_value(
            self.field("engine")
                .cloned()
                .unwrap_or(json!({"host": "100.96.0.1", "port": 49134})),
        )
        .expect("engine")
    }

    /// Compiles the case, with `document` in place of its interface and `library` in place of
    /// its library mounts. `Ok`: the seal, as `{"seal": …}`; else `{"diagnostics": […]}`.
    fn compile(
        &self,
        document: Option<&Value>,
        library: &[WorkerMount],
    ) -> (Value, Option<iii_sandbox_contract::WorkerSeal>) {
        self.compile_without(document, library, &BTreeSet::new())
    }

    /// The same, where the files `absent` do not exist.
    fn compile_without(
        &self,
        document: Option<&Value>,
        library: &[WorkerMount],
        absent: &BTreeSet<String>,
    ) -> (Value, Option<iii_sandbox_contract::WorkerSeal>) {
        let interface = self.interface(document);
        let env = self.env();
        let config = self.field("config").cloned().unwrap_or(json!({}));
        // Without a stored value of the entry, the configuration is its own grant source.
        let grant_config = self
            .field("grant_config")
            .cloned()
            .unwrap_or_else(|| config.clone());
        let operator_config = self.field("operator_config").cloned().unwrap_or(json!({}));
        let compose_dir = self
            .field("compose_dir")
            .and_then(Value::as_str)
            .unwrap_or("/home/op/shop")
            .to_string();
        let home = self
            .field("home")
            .and_then(Value::as_str)
            .map(str::to_string);
        let engine = self.engine();
        let protected = self.protected();
        let listener_ports = self.listener_ports();
        let input = SealInput {
            interface: match &interface {
                Interface::Absent => InterfaceSource::Absent,
                Interface::Unreadable => InterfaceSource::Unreadable,
                Interface::Bytes(bytes) => InterfaceSource::Bytes(bytes),
            },
            provenance: self.provenance(),
            ceiling: self.ceiling(),
            env: &env,
            config: &config,
            grant_config: &grant_config,
            operator_config: &operator_config,
            paths: PathBase {
                compose_dir: &compose_dir,
                home: home.as_deref(),
            },
            engine: &engine,
            listener_ports: &listener_ports,
            library,
            protected: &protected,
        };
        match seal::compile_without(&input, absent) {
            Ok(compiled) => {
                let value = json!({ "seal": serde_json::to_value(&compiled).expect("seal") });
                let id = SealId::try_from("00000000000040008000000000000001".to_string())
                    .expect("seal id");
                (value, Some(compiled.into_seal(id)))
            }
            Err(diagnostics) => (
                json!({ "diagnostics": serde_json::to_value(&diagnostics).expect("diagnostics") }),
                None,
            ),
        }
    }
}

fn cases() -> Vec<Case> {
    let mut cases: Vec<Case> = std::fs::read_dir(dir())
        .expect("tests/fx/seal")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| Case {
            name: path
                .file_stem()
                .expect("stem")
                .to_string_lossy()
                .into_owned(),
            fixture: serde_json::from_str(&std::fs::read_to_string(&path).expect("read"))
                .expect("fixture is JSON"),
            path,
        })
        .collect();
    cases.sort_by(|a, b| a.name.cmp(&b.name));
    assert!(cases.len() >= 40, "the seal fixtures are missing");
    cases
}

/// Writes the digest of a `sha256:pin` case when the rest matches.
fn bless(case: &Case, actual: &Value) -> bool {
    if std::env::var_os("III_SEAL_BLESS").is_none() {
        return false;
    }
    let expected = &case.fixture["expected"];
    if expected.pointer("/seal/digest").and_then(Value::as_str) != Some(PIN) {
        return false;
    }
    let mut pinned = actual.clone();
    pinned["seal"]["digest"] = json!(PIN);
    if &pinned != expected {
        return false;
    }
    let digest = actual["seal"]["digest"].as_str().expect("digest");
    let text = std::fs::read_to_string(&case.path).expect("read");
    std::fs::write(&case.path, text.replacen(PIN, digest, 1)).expect("write");
    true
}

/// `actual` without the hosts and paths that the author wrote in the type. Only a place left out
/// that has no key shows one, and it is in `interface.json` as it is shown.
fn without_fixed_places(actual: &Value, case: &Case) -> Value {
    let mut rest = actual.clone();
    let left_out = rest.pointer_mut("/seal/left_out");
    for item in left_out.and_then(Value::as_array_mut).into_iter().flatten() {
        let item = item.as_object_mut().expect("a place left out");
        if item.contains_key("key") {
            continue;
        }
        let (field, wrote): (_, &[&str]) = if item.contains_key("path") {
            ("path", &["file", "folder"])
        } else {
            ("host", &["host"])
        };
        let shown = item.remove(field).expect("a fixed place names itself");
        let effects = case.fixture["interface"]["functions"]
            .as_array()
            .expect("functions")
            .iter()
            .flat_map(|function| function["effects"].as_array().expect("effects"));
        assert!(
            effects
                .filter(|effect| effect["name"] == item["effect"])
                .any(|effect| wrote.iter().any(|name| effect["place"][*name] == shown)),
            "{}: {shown} is not a place of the type",
            case.name
        );
        let reason = item["reason"].as_str().expect("reason");
        let shown = match field {
            "path" => format!("{:?}", shown.as_str().expect("path")),
            _ => shown.as_str().expect("host").to_string(),
        };
        assert!(reason.contains(&shown), "{}: {reason}", case.name);
        item["reason"] = json!(reason.replace(&shown, "…"));
    }
    rest
}

#[test]
fn every_fixture_compiles_to_its_expected_seal_or_diagnostics() {
    let mut failed = Vec::new();
    for case in cases() {
        let document = case.document();
        let (actual, _) = case.compile(document.as_ref(), &case.library());
        let rest = without_fixed_places(&actual, &case);
        assert!(
            !rest.to_string().to_lowercase().contains("canary"),
            "{}: a value reached the output: {rest}",
            case.name
        );
        if actual != case.fixture["expected"] && !bless(&case, &actual) {
            failed.push(format!(
                "{}:\n{}",
                case.name,
                serde_json::to_string_pretty(&actual).expect("pretty")
            ));
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n\n"));
}

#[test]
fn every_compiled_fixture_passes_the_contract_validation() {
    let wire: Value = serde_json::from_str(include_str!(
        "../../iii-sandbox-contract/tests/fixtures/worker_seal.json"
    ))
    .expect("contract fixture");
    let mut checked = 0;
    for case in cases() {
        let document = case.document();
        let (_, sealed) = case.compile(document.as_ref(), &case.library());
        let Some(sealed) = sealed else {
            continue;
        };
        let mut start = wire["start"].clone();
        start["seal"] = serde_json::to_value(&sealed).expect("seal");
        let request: WorkerStartSealedRequest =
            serde_json::from_value(start).unwrap_or_else(|e| panic!("{}: {e}", case.name));
        request
            .validate()
            .unwrap_or_else(|e| panic!("{}: {e}", case.name));
        checked += 1;
    }
    assert!(checked >= 20, "only {checked} fixtures compiled");
}

/// Functions, items and library mounts in reverse order give the same answer. An item's
/// diagnostics name its index, so they move with it.
#[test]
fn every_fixture_is_independent_of_input_order() {
    for case in cases() {
        let mut library = case.library();
        let Some(document) = case.document() else {
            let (expected, _) = case.compile(None, &library);
            library.reverse();
            assert_eq!(case.compile(None, &library).0, expected, "{}", case.name);
            continue;
        };
        let (mut expected, _) = case.compile(Some(&document), &library);
        library.reverse();
        let mut permuted = document.clone();
        let mut counts = BTreeMap::new();
        if let Some(functions) = permuted["functions"].as_array_mut() {
            functions.reverse();
            for function in functions {
                if let (Some(id), Some(items)) = (
                    function["id"].as_str().map(str::to_string),
                    function["effects"].as_array_mut(),
                ) {
                    items.reverse();
                    counts.insert(id, items.len());
                }
            }
        }
        let (mut actual, _) = case.compile(Some(&permuted), &library);
        if let Some(diagnostics) = expected
            .get_mut("diagnostics")
            .and_then(Value::as_array_mut)
        {
            for diagnostic in diagnostics.iter_mut() {
                let count = diagnostic["function"]
                    .as_str()
                    .and_then(|id| counts.get(id));
                if let (Some(count), Some(item)) = (count, diagnostic["item"].as_u64()) {
                    diagnostic["item"] = json!(*count as u64 - 1 - item);
                }
            }
            diagnostics.sort_by_key(Value::to_string);
            if let Some(actual) = actual.get_mut("diagnostics").and_then(Value::as_array_mut) {
                actual.sort_by_key(Value::to_string);
            }
        }
        assert_eq!(actual, expected, "{}", case.name);
    }
}
/// `document` with the index of each item in its effect name, so no two items share one.
fn numbered(mut document: Value) -> Value {
    for function in document["functions"].as_array_mut().expect("functions") {
        for (index, item) in function["effects"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if let Some(name) = item["name"].as_str() {
                item["name"] = json!(format!("{name} {index}"));
            }
        }
    }
    document
}

/// `document` with each item whose key has one `*` as an item for each entry of the map in
/// `config`, with the key of that entry.
fn entry_by_entry(mut document: Value, config: &Value) -> Value {
    for function in document["functions"].as_array_mut().expect("functions") {
        let Some(items) = function["effects"].as_array_mut() else {
            continue;
        };
        *items = std::mem::take(items)
            .into_iter()
            .flat_map(|item| {
                let key = item["place"]["config"].as_str().unwrap_or_default();
                let Some((map, rest)) = key.split_once(".*.") else {
                    return vec![item];
                };
                let map = config.pointer(&format!("/{}", map.replace('.', "/")));
                map.and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(|(name, _)| {
                        let mut item = item.clone();
                        item["place"]["config"] = json!(key.replacen('*', name, 1));
                        assert!(!rest.contains('*'), "one `*` a key in the fixtures");
                        item
                    })
                    .collect()
            })
            .collect();
    }
    document
}

/// A key with `*` gives the seal of its entries written one by one: nothing more is open.
#[test]
fn a_key_with_each_is_the_seal_of_its_entries() {
    let mut checked = 0;
    for case in cases() {
        let Some(document) = case.document() else {
            continue;
        };
        if !document.to_string().contains(".*.") || case.fixture["expected"]["seal"].is_null() {
            continue;
        }
        let config = case.field("config").cloned().unwrap_or(json!({}));
        let one_by_one = entry_by_entry(document.clone(), &config);
        assert_ne!(one_by_one, document, "{}", case.name);
        let (with, _) = case.compile(Some(&document), &case.library());
        let (without, _) = case.compile(Some(&one_by_one), &case.library());
        assert_eq!(with, without, "{}", case.name);
        checked += 1;
    }
    assert!(checked >= 1, "no fixture has a key with `*`");
}

/// With every file absent, a seal is the same one without some of its files: no other grant
/// changes, no new one opens, and each file that is gone is named.
#[test]
fn a_seal_without_its_absent_files_only_loses_files() {
    let list = |value: &Value, field: &str| -> Vec<Value> {
        let items = value["seal"][field].as_array();
        items.cloned().unwrap_or_default()
    };
    let is_file = |mount: &Value| mount["kind"] == "file";
    let mut checked = 0;
    for case in cases() {
        let document = case.document();
        let (all, _) = case.compile(document.as_ref(), &case.library());
        let mounts = list(&all, "mounts");
        let absent: BTreeSet<String> = mounts
            .iter()
            .filter(|mount| is_file(mount))
            .map(|mount| mount["host_path"].as_str().expect("path").to_string())
            .collect();
        if absent.is_empty() {
            continue;
        }
        let (some, _) = case.compile_without(document.as_ref(), &case.library(), &absent);
        let left = list(&some, "mounts");
        assert_eq!(
            some["seal"]["network"], all["seal"]["network"],
            "{}",
            case.name
        );
        let (kept, gone): (Vec<_>, Vec<_>) =
            mounts.into_iter().partition(|mount| left.contains(mount));
        assert_eq!(kept, left, "{}", case.name);
        assert!(gone.iter().all(is_file), "{}: {gone:?}", case.name);
        let named = |value: &Value| list(value, "left_out").len();
        assert!(named(&some) >= named(&all) + gone.len(), "{}", case.name);
        let dir = case.field("compose_dir").and_then(Value::as_str);
        let dir = dir.unwrap_or("/home/op/shop");
        let paths: BTreeSet<String> = list(&some, "left_out")
            .iter()
            .filter_map(|place| place["path"].as_str())
            .map(|path| path.strip_prefix("./").unwrap_or(path))
            .map(|path| match path.starts_with('/') {
                true => path.to_string(),
                false => format!("{dir}/{path}"),
            })
            .collect();
        for mount in &gone {
            let path = mount["host_path"].as_str().expect("path");
            assert!(paths.contains(path), "{}: {path} in {paths:?}", case.name);
        }
        if gone.is_empty() {
            assert_eq!(some, all, "{}", case.name);
        }
        if case.name == "default-files" {
            let path = |mount: &Value| mount["host_path"].clone();
            let kept: Vec<_> = kept.iter().map(path).collect();
            assert_eq!(
                kept,
                ["/home/op/shop/data/lite.db", "/home/op/shop/logs/audit.log"]
            );
        }
        checked += gone.len();
    }
    assert!(checked >= 2, "only {checked} files are left out");
}

/// A place left out opens nothing and changes no other grant: the seal is the one of the same
/// interface without that item.
#[test]
fn a_seal_with_places_left_out_is_the_seal_without_those_items() {
    let mut checked = 0;
    for case in cases() {
        let Some(document) = case.document() else {
            continue;
        };
        let config = case.field("config").cloned().unwrap_or(json!({}));
        let mut document = entry_by_entry(numbered(document), &config);
        let (with, _) = case.compile(Some(&document), &case.library());
        let left_out = match with["seal"]["left_out"].as_array() {
            Some(left_out) => left_out.clone(),
            None => continue,
        };
        for function in document["functions"].as_array_mut().expect("functions") {
            let id = function["id"].clone();
            let Some(items) = function["effects"].as_array_mut() else {
                continue;
            };
            items.retain(|item| {
                !left_out.iter().any(|place| {
                    let key = ["env", "config"].iter().find_map(|what| {
                        let key = item["place"][what].as_str()?;
                        Some(json!({ *what: key }))
                    });
                    place["effect"] == item["name"]
                        && place.get("key") == key.as_ref()
                        && place["functions"]
                            .as_array()
                            .expect("functions")
                            .contains(&id)
                })
            });
        }
        let (without, _) = case.compile(Some(&document), &case.library());
        let mut expected = with.clone();
        expected["seal"]
            .as_object_mut()
            .expect("seal")
            .remove("left_out");
        assert_eq!(without, expected, "{}", case.name);
        checked += 1;
    }
    assert!(checked >= 12, "only {checked} fixtures leave a place out");
}
