// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{collections::BTreeMap, fs, path::Path};

use super::*;

struct Project(tempfile::TempDir);

impl Project {
    fn new(compose: &str) -> Self {
        let project = Self(tempfile::tempdir().unwrap());
        project.write("worker-compose.yaml", compose.as_bytes());
        project
    }

    fn write(&self, path: &str, content: &[u8]) {
        let path = self.0.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn interface(&self, worker: &str, functions: Value) {
        self.interface_with(worker, json!({"functions": functions}));
    }

    fn interface_with(&self, worker: &str, contents: Value) {
        self.write(
            &format!("{worker}/interface.json"),
            contents.to_string().as_bytes(),
        );
    }

    fn inspect(&self, container: Option<&str>) -> Value {
        let request = TiersRequest {
            file: Some("worker-compose.yaml".into()),
            container: container.map(str::to_owned),
        };
        let place = Place {
            compose: None,
            working: self.0.path().to_owned(),
        };
        serde_json::to_value(inspect(&request, &place).unwrap()).unwrap()
    }
}

const PROJECT: &str = "\
containers:
  orders: {worker: path://./orders}
  support: {worker: path://./support, fx: {tiers: [read-only]}}
";

fn function(id: &str, grade: &str, effects: Value) -> Value {
    json!({"id": id, "grade": grade, "effects": effects})
}

fn call(target: &str) -> Value {
    json!({"kind": "call", "function": target})
}

fn effect(kind: &str, name: &str) -> Value {
    json!({"kind": kind, "name": name})
}

#[test]
fn previews_known_calls_with_live_refusal_fields_and_valid_schemas() {
    let project = Project::new(PROJECT);
    project.interface(
        "support",
        json!([function(
            "help::handle",
            "declared",
            json!([
                call("orders::get"),
                call("orders::create"),
                call("orders::get")
            ])
        )]),
    );
    project.interface(
        "orders",
        json!([
            function(
                "orders::get",
                "declared",
                json!([effect("read", "orders:Table")])
            ),
            function(
                "orders::create",
                "confirmed",
                json!([effect("write", "orders:Table")])
            )
        ]),
    );
    let result = project.inspect(Some("support"));
    let worker = &result["workers"][0];
    assert_eq!(worker["ceiling"], "confirmed");
    assert_eq!(
        worker["tiers"],
        json!([{"name":"read-only", "grade":"declared", "effects":{"read":"all", "connects":"all"}}])
    );
    assert_eq!(worker["sources"][0]["source"], "help::handle");
    let calls = worker["sources"][0]["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1],
        json!({"function_id":"orders::get", "status":"allowed"})
    );
    let refused = &calls[0];
    assert_eq!(refused["status"], "denied");
    let error = &refused["error"];
    let details = &error["details"];
    assert_eq!(error["code"], "FX_DENIED");
    assert_eq!(error["message"], details["missing_text"]);
    assert_eq!(details["function_id"], "orders::create");
    assert_eq!(details["tier"], "read-only");
    assert_eq!(details["tier_from"], json!({"worker":"support"}));
    assert_eq!(details["path"], json!(["orders::create"]));
    assert_eq!(
        details["missing"],
        json!([{"kind":"write", "name":"orders:Table"}])
    );
    assert_eq!(details["grade_required"], "declared");
    assert_eq!(details["grade_found"], "confirmed");
    assert!(details["change"].is_string());
    assert!(details.get("graph_version").is_none());
    assert_eq!(result["warnings"], json!([]));

    let schema = schema_for_value::<TiersResult>().unwrap();
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&result)
        .unwrap();
    let schema = schema_for_value::<TiersRequest>().unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&json!({})));
    assert!(validator.is_valid(&json!({"file":"some.yaml", "container":"support"})));
    assert!(!validator.is_valid(&json!({"container":42})));
    assert!(!validator.is_valid(&json!({"worker":"support"})));
}

#[test]
fn source_and_root_bounds_intersect_using_their_own_assigned_tiers() {
    let project = Project::new(
        "\
fx:
  tiers:
    source-reader: {grade: declared, effects: {read: all, connects: all}}
    source-writer: {grade: declared, effects: {write: all, connects: all}}
    target-reader: {grade: declared, effects: {read: all, connects: all}}
containers:
  support: {worker: path://./support, fx: {tiers: [source-reader, source-writer]}}
  orders: {worker: path://./orders, fx: {tiers: [target-reader]}}
",
    );
    let mut limited = caller(
        "help::limited",
        &["orders::named-read", "orders::plain-write"],
    );
    limited["bound"] = json!("source-reader");
    limited["request"] = json!({"type":"string", "x-iii-function-ref":true});
    let open = caller(
        "help::open",
        &[
            "orders::inline-floor",
            "orders::named-read",
            "orders::named-write",
            "orders::plain-write",
        ],
    );
    project.interface("support", json!([limited, open]));
    let record = |id, kind| function(id, "declared", json!([effect(kind, "orders:Table")]));
    let mut inline = record("orders::inline-floor", "read");
    inline["bound"] = json!({"grade":"confirmed", "effects":{"read":"all", "connects":"all"}});
    let mut read = record("orders::named-read", "read");
    read["bound"] = json!("target-reader");
    let mut write = record("orders::named-write", "write");
    write["bound"] = json!("target-reader");
    project.interface(
        "orders",
        json!([inline, read, write, record("orders::plain-write", "write")]),
    );
    let result = project.inspect(Some("support"));
    let sources = &result["workers"][0]["sources"];
    let limited = &sources[0]["calls"];
    assert_eq!(sources[0]["source"], "help::limited");
    assert_eq!(
        limited[0],
        json!({"function_id":"orders::named-read", "status":"allowed"})
    );
    assert_eq!(limited[1]["function_id"], "orders::plain-write");
    assert_eq!(limited[1]["status"], "denied");
    assert_eq!(
        limited[1]["error"]["details"]["tier_from"],
        json!({"bound":"help::limited"})
    );
    let open = &sources[1]["calls"];
    assert_eq!(open[0]["status"], "denied");
    assert_eq!(open[0]["error"]["details"]["grade_required"], "confirmed");
    assert_eq!(open[1]["status"], "allowed");
    assert_eq!(
        open[2]["error"]["details"]["tier_from"],
        json!({"bound":"orders::named-write"})
    );
    assert_eq!(
        open[3],
        json!({"function_id":"orders::plain-write", "status":"allowed"})
    );
}

fn caller(id: &str, targets: &[&str]) -> Value {
    function(
        id,
        "declared",
        Value::Array(targets.iter().map(|id| call(id)).collect()),
    )
}

#[test]
fn unresolved_private_or_malformed_bounds_and_marked_payloads_are_not_permission() {
    let project = Project::new(
        "\
fx: {tiers: {only-source: {grade: declared, effects: {connects: all}}}}
containers:
  support: {worker: path://./support, fx: {tiers: [only-source]}}
  orders: {worker: path://./orders}
",
    );
    let open = caller(
        "help::open",
        &[
            "orders::legacy",
            "orders::no-grade",
            "orders::not-assigned",
            "orders::null",
            "orders::payload",
            "orders::private",
        ],
    );
    let mut unresolved = caller("help::unresolved", &["orders::legacy"]);
    unresolved["bound"] = json!("absent");
    project.interface("support", json!([open, unresolved]));
    project.interface(
        "orders",
        json!([
            {"id":"orders::legacy", "grade":"confirmed", "effects":[]},
            {"id":"orders::no-grade", "grade":"confirmed", "effects":[], "bound":{"effects":{}}},
            {"id":"orders::not-assigned", "grade":"confirmed", "effects":[], "bound":"only-source"},
            {"id":"orders::null", "grade":"confirmed", "effects":[], "bound":null},
            {"id":"orders::payload", "grade":"confirmed", "effects":[], "bound":"read-only",
                "request":{"type":"string", "x-iii-function-ref":true}},
            {"id":"orders::private", "grade":"confirmed", "effects":[], "private":true},
        ]),
    );
    let result = project.inspect(Some("support"));
    let sources = &result["workers"][0]["sources"];
    let open = sources[0]["calls"].as_array().unwrap();
    assert_eq!(
        open[0],
        json!({"function_id":"orders::legacy", "status":"allowed"})
    );
    assert_eq!(open.len(), 6);
    for (decision, (id, reason)) in open[1..].iter().zip([
        ("orders::no-grade", "invalid function bound"),
        ("orders::not-assigned", "not assigned to container 'orders'"),
        ("orders::null", "invalid function bound"),
        ("orders::payload", "needs actual payload"),
        (
            "orders::private",
            "is private; its function bound is unavailable",
        ),
    ]) {
        assert_eq!(decision["function_id"], id);
        assert_eq!(decision["status"], "unknown", "{decision}");
        assert!(
            decision["reason"].as_str().unwrap().contains(reason),
            "{decision}"
        );
    }
    let unresolved = &sources[1]["calls"][0];
    assert_eq!(unresolved["status"], "unknown");
    assert!(
        unresolved["reason"]
            .as_str()
            .unwrap()
            .contains("not assigned to container 'support'")
    );
}

#[test]
fn deeper_bounds_need_exact_hop_context_unless_a_static_refusal_already_stands() {
    let project = Project::new(PROJECT);
    let source = caller(
        "help::handle",
        &[
            "orders::bridge",
            "orders::copied",
            "orders::cycle",
            "orders::denied",
            "orders::leaf",
        ],
    );
    project.interface("support", json!([source]));
    let entry = |id, effects| function(id, "confirmed", effects);
    let mut cycle = entry("orders::cycle", json!([call("orders::cycle")]));
    cycle["bound"] = json!("read-only");
    let mut leaf = entry("orders::leaf", json!([effect("read", "orders:Table")]));
    leaf["bound"] = json!("read-only");
    project.interface(
        "orders",
        json!([
            entry("orders::bridge", json!([call("orders::leaf")])),
            entry("orders::copied", json!([{
                "kind":"call", "function":"orders::leaf", "from":{"function":"orders::bridge", "grade":"confirmed"}
            }])),
            cycle,
            entry("orders::denied", json!([call("orders::leaf"), effect("write", "orders:Table")])),
            leaf,
        ]),
    );
    let result = project.inspect(Some("support"));
    let calls = result["workers"][0]["sources"][0]["calls"]
        .as_array()
        .unwrap();
    assert_eq!(calls.len(), 5);
    for (decision, (id, expected)) in calls.iter().zip([
        ("orders::bridge", "unknown"),
        ("orders::copied", "allowed"),
        ("orders::cycle", "unknown"),
        ("orders::denied", "denied"),
        ("orders::leaf", "allowed"),
    ]) {
        assert_eq!(decision["function_id"], id);
        assert_eq!(decision["status"], expected, "{decision}");
    }
    for (index, id) in [(0, "orders::leaf"), (2, "orders::cycle")] {
        let reason = calls[index]["reason"].as_str().unwrap();
        assert!(
            reason.contains(id) && reason.contains("exact hop context"),
            "{reason}"
        );
    }
    assert_eq!(
        calls[3]["error"]["details"]["tier_from"],
        json!({"worker":"support"})
    );
}

#[test]
fn marked_request_schemas_need_payload_evidence_without_hiding_static_effect_denials() {
    let project = Project::new(PROJECT);
    let targets = [
        "bridge",
        "bridge-denied",
        "copied",
        "direct",
        "direct-denied",
        "plain",
    ];
    let calls = targets.map(|name| call(&format!("orders::{name}")));
    project.interface(
        "support",
        json!([function("help::handle", "declared", json!(calls))]),
    );
    let marker = json!({"type": "string", "x-iii-function-ref": true});
    let mut direct = function("orders::direct", "confirmed", json!([]));
    direct["request"] = json!({
        "type": "object",
        "properties": {"callback": {"allOf": [{"$ref": "#/$defs/Callback"}]}},
        "$defs": {"Callback": marker}
    });
    let mut direct_denied = function(
        "orders::direct-denied",
        "confirmed",
        json!([effect("write", "orders:Table")]),
    );
    direct_denied["request"] = marker.clone();
    let mut plain = function("orders::plain", "confirmed", json!([]));
    plain["request"] = json!({
        "type": "object",
        "properties": {
            "x-iii-function-ref": {"type": "boolean"},
            "callback": {"type": "string", "default": "orders::direct"},
            "shape": {"const": marker}
        },
        "examples": [{"properties": {"callback": marker}}],
        "default": {"x-iii-function-ref": true}
    });
    plain["response"] = marker;
    project.interface(
        "orders",
        json!([
            direct,
            direct_denied,
            plain,
            function(
                "orders::bridge",
                "confirmed",
                json!([call("orders::direct")])
            ),
            function(
                "orders::bridge-denied",
                "confirmed",
                json!([call("orders::direct"), effect("write", "orders:Table")])
            ),
            function(
                "orders::copied",
                "confirmed",
                json!([{
                    "kind": "call", "function": "orders::direct",
                    "from": {"function": "orders::bridge", "grade": "confirmed"}
                }])
            )
        ]),
    );
    let result = project.inspect(Some("support"));
    let calls = result["workers"][0]["sources"][0]["calls"]
        .as_array()
        .unwrap();
    for ((decision, id), status) in calls.iter().zip(targets).zip([
        "unknown", "denied", "allowed", "unknown", "denied", "allowed",
    ]) {
        assert_eq!(decision["function_id"], format!("orders::{id}"));
        assert_eq!(decision["status"], status, "{decision}");
        if status == "unknown" {
            let reason = decision["reason"].as_str().unwrap();
            assert!(
                reason.contains("'orders::direct' needs actual payload function references"),
                "{reason}"
            );
        }
    }
    assert_eq!(calls.len(), targets.len());
    assert_eq!(
        calls[5],
        json!({"function_id": "orders::plain", "status": "allowed"})
    );
}

#[test]
fn marked_request_does_not_preview_green_without_any_compose_tiers() {
    let compose = PROJECT.replace(", fx: {tiers: [read-only]}", "");
    let project = Project::new(&compose);
    project.interface(
        "support",
        json!([function(
            "help::handle",
            "declared",
            json!([call("orders::get")])
        )]),
    );
    project.interface("orders", json!([{
        "id": "orders::get", "grade": "confirmed", "effects": [],
        "request": {"definitions": {"Callback": {"type": "string", "x-iii-function-ref": true}}, "$ref": "#/definitions/Callback"}
    }]));
    let result = project.inspect(Some("support"));
    let worker = &result["workers"][0];
    assert_eq!(worker["tiers"], json!([]));
    assert_eq!(worker["sources"][0]["calls"][0]["status"], "unknown");
}

#[test]
fn a_root_reference_may_change_an_empty_chain_denial_with_an_unknown_exception() {
    let project = Project::new(
        "\
fx: {tiers: {exception: {grade: declared, effects: {connects: all}, unknown: [orders::get]}}}
containers:
  support: {worker: path://./support, fx: {tiers: [exception]}}
  orders: {worker: path://./orders}
",
    );
    project.interface(
        "support",
        json!([function(
            "help::handle",
            "declared",
            json!([call("orders::get")])
        )]),
    );
    let root = function("orders::get", "self-declared", json!([]));
    let reference = function(
        "orders::arg",
        "declared",
        json!([{"kind": "unknown", "function": "orders::get"}]),
    );
    project.interface("orders", json!([root, reference]));
    let result = project.inspect(Some("support"));
    assert_eq!(
        result["workers"][0]["sources"][0]["calls"][0]["status"],
        "denied"
    );

    let mut marked = root;
    marked["request"] = json!({"type": "string", "x-iii-function-ref": true});
    project.interface("orders", json!([marked.clone(), reference.clone()]));
    let result = project.inspect(Some("support"));
    assert_eq!(
        result["workers"][0]["sources"][0]["calls"][0]["status"],
        "unknown"
    );

    marked["bound"] = json!("read-only");
    project.interface("orders", json!([marked, reference]));
    let result = project.inspect(Some("support"));
    let decision = &result["workers"][0]["sources"][0]["calls"][0];
    assert_eq!(decision["status"], "denied");
    assert_eq!(
        decision["error"]["details"]["tier_from"],
        json!({"bound":"orders::get"})
    );
}

#[test]
fn applies_tiers_to_compose_keys_outside_the_policy_name_grammar() {
    let project = Project::new(
        "\
containers:
  Support: {worker: path://./support, fx: {tiers: [read-only]}}
  compose-key-537570706f7274: {worker: path://./orders}
  'Support Team': {worker: path://./team}
",
    );
    for (folder, source) in [("support", "help::handle"), ("team", "team::handle")] {
        project.interface(
            folder,
            json!([function(
                source,
                "declared",
                json!([call("orders::create"), call("orders::get")])
            )]),
        );
    }
    project.interface(
        "orders",
        json!([
            function(
                "orders::create",
                "confirmed",
                json!([effect("write", "orders:Table")])
            ),
            function(
                "orders::get",
                "confirmed",
                json!([effect("read", "orders:Table")])
            )
        ]),
    );

    let result = project.inspect(Some("Support"));
    let worker = &result["workers"][0];
    assert_eq!(worker["container"], "Support");
    let calls = worker["sources"][0]["calls"].as_array().unwrap();
    assert_eq!(calls[0]["function_id"], "orders::create");
    assert_eq!(calls[0]["status"], "denied");
    let error = &calls[0]["error"];
    assert_eq!(
        error["details"]["tier_from"],
        json!({"worker":"compose-key-537570706f7274-"})
    );
    assert_eq!(error["message"], error["details"]["missing_text"]);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("represents Compose container \"Support\"")
    );
    assert_eq!(
        calls[1],
        json!({"function_id":"orders::get", "status":"allowed"})
    );
    assert_eq!(result["warnings"], json!([]));

    let unrestricted = project.inspect(Some("Support Team"));
    let worker = &unrestricted["workers"][0];
    assert_eq!(worker["tiers"], json!([]));
    assert_eq!(
        worker["sources"][0]["calls"][0],
        json!({"function_id":"orders::create", "status":"allowed"})
    );
}

#[test]
fn checks_the_target_entry_through_a_cycle_without_reporting_copied_callsites() {
    let project = Project::new(PROJECT);
    project.interface("support", json!([function("help::handle", "declared", json!([
        call("orders::get"), {"kind":"call", "function":"orders::leaf", "from":{"function":"orders::get", "grade":"declared"}}
    ]))]));
    project.interface(
        "orders",
        json!([
            function("orders::get", "declared", json!([call("orders::leaf")])),
            function(
                "orders::leaf",
                "declared",
                json!([call("orders::get"), effect("read", "orders:Table")])
            )
        ]),
    );
    let result = project.inspect(Some("support"));
    assert_eq!(
        result["workers"][0]["sources"][0]["calls"],
        json!([{"function_id":"orders::get", "status":"allowed"}])
    );
    project.interface(
        "orders",
        json!([
            function("orders::get", "declared", json!([call("orders::leaf")])),
            function(
                "orders::leaf",
                "declared",
                json!([call("orders::get"), effect("write", "orders:Table")])
            )
        ]),
    );
    let result = project.inspect(Some("support"));
    let decision = &result["workers"][0]["sources"][0]["calls"][0];
    assert_eq!(decision["function_id"], "orders::get");
    assert_eq!(decision["status"], "denied");
    assert_eq!(
        decision["error"]["details"]["missing"],
        json!([{"kind":"write", "name":"orders:Table"}])
    );
}

#[test]
fn explicit_unknown_grants_do_not_allow_missing_ambiguous_or_invalid_definitions() {
    let project = Project::new(
        "\
fx: {tiers: {escape: {grade: declared, effects: {connects: all}, unknown: all}}}
containers:
  support: {worker: path://./support, fx: {tiers: [escape]}}
  one: {worker: path://./one}
  two: {worker: path://./two}
  missing: {worker: path://./missing}
",
    );
    project.interface(
        "support",
        json!([function(
            "help::handle",
            "declared",
            json!([
                call("engine::not-a-known-hosted-route"),
                call("local::ambiguous"),
                call("local::indirect"),
                call("local::known"),
                call("local::malformed"),
                call("local::bad-grade"),
                call("local::bad-effects")
            ])
        )]),
    );
    project.interface(
        "one",
        json!([
            function("local::ambiguous", "declared", json!([])),
            function("local::indirect", "declared", json!([call("local::ambiguous")])),
            {"id":"local::known", "grade":"unknown"},
            function("local::malformed", "unknown", json!([{"kind":"unsupported"}])),
            function("local::bad-grade", "enforced", json!([])),
            {"id":"local::bad-effects", "grade":"declared"}
        ]),
    );
    project.interface(
        "two",
        json!([function("local::ambiguous", "declared", json!([]))]),
    );
    let result = project.inspect(Some("support"));
    let calls = result["workers"][0]["sources"][0]["calls"]
        .as_array()
        .unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|call| call["function_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "engine::not-a-known-hosted-route",
            "local::ambiguous",
            "local::bad-effects",
            "local::bad-grade",
            "local::indirect",
            "local::known",
            "local::malformed",
        ]
    );
    for decision in calls {
        let expected = if decision["function_id"] == "local::known" {
            "allowed"
        } else {
            "unknown"
        };
        assert_eq!(decision["status"], expected, "{decision}");
        if expected == "unknown" {
            assert!(decision["reason"].is_string());
            assert!(decision.get("error").is_none());
        }
    }
    assert!(
        result["warnings"]
            .to_string()
            .contains("container 'missing'")
    );
    assert!(
        result["warnings"]
            .to_string()
            .contains("duplicate definitions by one, two")
    );
    jsonschema::validator_for(&schema_for_value::<TiersResult>().unwrap())
        .unwrap()
        .validate(&result)
        .unwrap();
}

#[test]
fn accepts_omitted_or_null_effects_only_for_an_explicit_unknown_grade() {
    let project = Project::new(
        "\
fx: {tiers: {escape: {grade: declared, effects: {connects: all}, unknown: all}}}
containers:
  support: {worker: path://./support, fx: {tiers: [escape]}}
  orders: {worker: path://./orders}
",
    );
    let targets = [
        ("orders::invalid", "unknown"),
        ("orders::known-empty", "allowed"),
        ("orders::known-null", "unknown"),
        ("orders::known-omitted", "unknown"),
        ("orders::unknown-null", "allowed"),
        ("orders::unknown-omitted", "allowed"),
    ];
    let effects = targets.iter().map(|(id, _)| call(id)).collect();
    project.interface(
        "support",
        json!([function("help::handle", "declared", Value::Array(effects))]),
    );
    project.interface(
        "orders",
        json!([
            function("orders::invalid", "unknown", json!({})),
            function("orders::known-empty", "declared", json!([])),
            function("orders::known-null", "declared", Value::Null),
            {"id":"orders::known-omitted", "grade":"declared"},
            function("orders::unknown-null", "unknown", Value::Null),
            {"id":"orders::unknown-omitted", "grade":"unknown"},
        ]),
    );
    let result = project.inspect(Some("support"));
    let calls = result["workers"][0]["sources"][0]["calls"]
        .as_array()
        .unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|call| (
                call["function_id"].as_str().unwrap(),
                call["status"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        targets
    );
}

#[test]
fn preserves_tier_assignment_and_uses_per_effect_minimum_without_writing() {
    let project = Project::new(
        "\
fx:
  tiers:
    writers: {grade: declared, effects: {write: ['orders:Table']}}
    higher: {grade: confirmed, effects: {read: ['orders:Other']}}
containers:
  support: {worker: path://./support, fx: {tiers: [enforced, writers, higher, read-only]}}
  orders: {worker: path://./orders}
",
    );
    project.interface(
        "support",
        json!([
            function("help::z", "declared", json!([call("orders::run")])),
            function("help::a", "declared", json!([call("orders::run")]))
        ]),
    );
    project.interface(
        "orders",
        json!([function(
            "orders::run",
            "declared",
            json!([
                effect("write", "orders:Table"),
                effect("read", "orders:Other")
            ])
        )]),
    );
    fn snapshot(dir: &Path, prefix: &str, result: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
            if entry.file_type().unwrap().is_dir() {
                snapshot(&entry.path(), &name, result);
                result.insert(name, None);
            } else {
                result.insert(name, Some(fs::read(entry.path()).unwrap()));
            }
        }
    }
    let contents = || {
        let mut found = BTreeMap::new();
        snapshot(project.0.path(), "", &mut found);
        found
    };
    let before = contents();
    let result = project.inspect(None);
    assert_eq!(result, project.inspect(None));
    assert_eq!(before, contents());
    assert_eq!(result["workers"][0]["container"], "orders");
    let support = &result["workers"][1];
    let names: Vec<_> = support["tiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tier| tier["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["enforced", "writers", "higher", "read-only"]);
    assert_eq!(support["sources"][0]["source"], "help::a");
    assert_eq!(support["sources"][1]["source"], "help::z");
    assert_eq!(support["sources"][0]["calls"][0]["status"], "allowed");
}

#[test]
fn refuses_to_infer_allow_from_stale_or_unchecked_source_fingerprints() {
    let project = Project::new(
        "\
fx: {stale: refuse}
containers:
  support: {worker: path://./support, fx: {tiers: [read-only]}}
  orders: {worker: path://./orders}
  skipped: {worker: path://./skipped, fx: {stale: ignore}}
",
    );
    project.interface(
        "support",
        json!([function(
            "help::handle",
            "declared",
            json!([call("orders::get"), call("skipped::get")])
        )]),
    );
    project.interface_with(
        "orders",
        json!({
            "source": {"gone.py": "sha256:old"},
            "functions": [{"id": "orders::get", "grade": "confirmed", "effects": [], "bound": "read-only",
                "request": {"type": "string", "x-iii-function-ref": true}}]
        }),
    );
    project.interface_with(
        "skipped",
        json!({"source":{}, "functions":[function("skipped::get", "confirmed", json!([]))]}),
    );
    let result = project.inspect(Some("support"));
    let calls = result["workers"][0]["sources"][0]["calls"]
        .as_array()
        .unwrap();
    assert_eq!(calls[0]["status"], "unknown");
    assert!(
        calls[0]["reason"]
            .as_str()
            .unwrap()
            .contains("fx.stale: refuse")
    );
    assert_eq!(calls[1]["status"], "unknown");
    assert!(
        calls[1]["reason"]
            .as_str()
            .unwrap()
            .contains("fx.stale: ignore")
    );
}

#[tokio::test]
async fn package_receipt_and_lock_supply_local_evidence_and_exact_trust_ceiling() {
    let project = Project::new(
        "\
fx: {trust: {authors: [acme]}}
containers:
  support: {worker: path://./support, fx: {tiers: [read-only]}}
  pkg: {worker: package://orders, version: '1.0.0'}
",
    );
    let digest = "a".repeat(64);
    let write_lock = |author: &str| {
        let lock = json!({"version":1, "containers":{"pkg":{
            "worker":"package://orders", "requested":"1.0.0", "resolved":{
                "name":"orders", "author":author, "version":"1.0.0", "type":"bundle",
                "artifacts":{(crate::registry::host_target()):{"url":"https://offline.invalid/orders", "sha256":digest}}
            }
        }}});
        let path = lockfile::lock_path(Path::new("worker-compose.yaml"));
        project.write(
            path.to_str().unwrap(),
            serde_yaml::to_string(&lock).unwrap().as_bytes(),
        );
    };
    project.interface(
        "support",
        json!([function(
            "help::handle",
            "declared",
            json!([call("orders::get")])
        )]),
    );
    project.interface(
        ".iii/workers/pkg",
        json!([function(
            "orders::get",
            "confirmed",
            json!([effect("read", "orders:Table")])
        )]),
    );
    write_lock("iii-lookalike");
    let lock_file = ".iii/workers/.lock";
    project.write(lock_file, b"");
    let result = project.inspect(None);
    assert_eq!(result["workers"][0]["ceiling"], "self-declared");
    assert_eq!(
        result["workers"][1]["sources"][0]["calls"][0]["status"],
        "unknown"
    );

    project.write(".iii/workers/.packages.json", json!({"schema":1, "containers":{"pkg":{"name":"orders", "version":"1.0.0", "sha256":format!("sha256:{digest}")}}}).to_string().as_bytes());
    let lock_path = project.0.path().join(lock_file);
    fs::remove_file(&lock_path).unwrap();
    let unguarded = project.inspect(None);
    let decision = &unguarded["workers"][1]["sources"][0]["calls"][0];
    assert_eq!(decision["status"], "unknown");
    assert!(
        decision["reason"]
            .as_str()
            .unwrap()
            .contains("cannot lock installed package evidence")
    );
    assert!(
        !lock_path.exists(),
        "inspection must not create the missing lock"
    );

    project.write(lock_file, b"");
    let result = project.inspect(None);
    let call_result = &result["workers"][1]["sources"][0]["calls"][0];
    assert_eq!(call_result["status"], "denied");
    assert_eq!(
        call_result["error"]["details"]["grade_found"],
        "self-declared"
    );
    write_lock("acme");
    let base = project.0.path();
    let path = base.join("worker-compose.yaml");
    // A plan with no packages cannot resolve or fetch anything. The callback
    // runs under the actual materializer lock and stops before changing packages.
    let mut compose = ComposeFile::parse(
        "containers: {support: {worker: 'path://./support'}}",
        path.clone(),
    )
    .unwrap();
    let prepared = lockfile::prepare_metadata(&mut compose, &BTreeSet::new())
        .await
        .unwrap();
    let error = crate::registry::materialize_project_checked(
        base,
        base,
        &prepared,
        &Default::default(),
        || {
            let overlapping = std::thread::scope(|scope| {
                scope
                    .spawn(|| project.inspect(Some("support")))
                    .join()
                    .unwrap()
            });
            let decision = &overlapping["workers"][0]["sources"][0]["calls"][0];
            assert_eq!(decision["function_id"], "orders::get");
            assert_eq!(decision["status"], "unknown");
            assert!(
                decision["reason"]
                    .as_str()
                    .unwrap()
                    .contains("cannot lock installed package evidence")
            );
            Err(crate::error::ComposeError::BuildPlanStale { path })
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "BUILD_PLAN_STALE");

    let result = project.inspect(None);
    assert_eq!(result["workers"][0]["ceiling"], "confirmed");
    assert_eq!(
        result["workers"][1]["sources"][0]["calls"][0]["status"],
        "allowed"
    );
}

const SEALED: &str = "\
containers:
  agent: {worker: path://./agent, fx: {tiers: [enforced]}}
  orders: {worker: path://./orders, fx: {sealed: true}}
  notes: {worker: path://./notes, fx: {sealed: true}}
  audit: {worker: path://./audit}
";

/// `agent` calls `orders::create`, which calls `notes::put` and copies a fact of `audit::log`.
fn sealed_chain(project: &Project, orders_grade: &str) {
    project.interface(
        "agent",
        json!([function(
            "agent::run",
            "declared",
            json!([call("orders::create")])
        )]),
    );
    project.interface(
        "orders",
        json!([function(
            "orders::create",
            orders_grade,
            json!([effect("write", "orders:Table"), call("notes::put")])
        )]),
    );
    project.interface(
        "notes",
        json!([function(
            "notes::put",
            "confirmed",
            json!([effect("write", "notes:Note")])
        )]),
    );
    project.interface(
        "audit",
        json!([function(
            "audit::log",
            "confirmed",
            json!([effect("write", "audit:Entry")])
        )]),
    );
}

fn agent_decision(result: &Value) -> &Value {
    &result["workers"][0]["sources"][0]["calls"][0]
}

#[test]
fn an_enforced_tier_reports_requires_seal_for_a_sealed_trusted_confirmed_chain() {
    let project = Project::new(SEALED);
    sealed_chain(&project, "confirmed");
    let result = project.inspect(Some("agent"));
    assert_eq!(
        *agent_decision(&result),
        json!({"function_id":"orders::create", "status":"requires-seal", "workers":["notes", "orders"]})
    );
    let limitations = result["limitations"].as_str().unwrap();
    assert!(limitations.contains("requires-seal"), "{limitations}");
    // Offline, a recorded breach is not read; the engine counts that worker as unknown.
    assert!(
        limitations.contains("does not read the breach table"),
        "{limitations}"
    );
    // Only the tier names the grade: offline, no decision reports it as earned.
    assert!(!agent_decision(&result).to_string().contains("enforced"));
    let schema = schema_for_value::<TiersResult>().unwrap();
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&result)
        .unwrap();
}

#[test]
fn an_enforced_tier_is_denied_when_a_chain_worker_has_no_fx_sealed() {
    let project = Project::new(&SEALED.replace(
        "notes: {worker: path://./notes, fx: {sealed: true}}",
        "notes: {worker: path://./notes}",
    ));
    sealed_chain(&project, "confirmed");
    let result = project.inspect(Some("agent"));
    let decision = agent_decision(&result);
    assert_eq!(decision["status"], "denied", "{decision}");
    let details = &decision["error"]["details"];
    assert_eq!(details["grade_required"], "enforced");
    assert_eq!(details["grade_found"], "confirmed");
    let message = decision["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("does not run under a live seal"),
        "{message}"
    );
}

#[test]
fn a_sealed_declared_function_stays_denied() {
    let project = Project::new(SEALED);
    sealed_chain(&project, "declared");
    let decision = agent_decision(&project.inspect(Some("agent"))).clone();
    assert_eq!(decision["status"], "denied", "{decision}");
    assert_eq!(decision["error"]["details"]["grade_found"], "declared");
}

#[test]
fn a_sealed_copy_source_counts_and_an_unsealed_one_does_not() {
    let copied = |from: &str| {
        let mut fact = effect("write", "audit:Entry");
        fact["from"] = json!({"function": from, "grade": "confirmed"});
        fact
    };
    for (sealed, status) in [(true, "requires-seal"), (false, "denied")] {
        let compose = if sealed {
            SEALED.replace(
                "audit: {worker: path://./audit}",
                "audit: {worker: path://./audit, fx: {sealed: true}}",
            )
        } else {
            SEALED.to_owned()
        };
        let project = Project::new(&compose);
        sealed_chain(&project, "confirmed");
        project.interface(
            "notes",
            json!([function(
                "notes::put",
                "confirmed",
                json!([effect("write", "notes:Note"), copied("audit::log")])
            )]),
        );
        let decision = agent_decision(&project.inspect(Some("agent"))).clone();
        assert_eq!(decision["status"], status, "{decision}");
        if sealed {
            assert_eq!(decision["workers"], json!(["audit", "notes", "orders"]));
        }
    }
}

/// The copy guard reads the run grade of the copy's source and of a copied call's target only:
/// what they call or copy in turn needs no seal for this call.
#[test]
fn a_copy_source_and_a_copied_call_target_are_not_expanded() {
    let copied = |from: &str, fact: Value| {
        let mut fact = fact;
        fact["from"] = json!({"function": from, "grade": "confirmed"});
        fact
    };
    let compose = format!(
        "{}  extra: {{worker: path://./extra, fx: {{sealed: true}}}}\n  more: {{worker: path://./more, fx: {{sealed: true}}}}\n",
        SEALED.replace(
            "audit: {worker: path://./audit}",
            "audit: {worker: path://./audit, fx: {sealed: true}}",
        )
    );
    let project = Project::new(&compose);
    sealed_chain(&project, "confirmed");
    // `notes::put` copies a write of `audit::log` and a call of `audit::log` to `audit::read`.
    project.interface(
        "notes",
        json!([function(
            "notes::put",
            "confirmed",
            json!([
                effect("write", "notes:Note"),
                copied("audit::log", effect("write", "audit:Entry")),
                copied("audit::log", call("audit::read")),
            ])
        )]),
    );
    // Neither calls of `audit::log` nor of `audit::read` are on this call's chain.
    project.interface(
        "audit",
        json!([
            function(
                "audit::log",
                "confirmed",
                json!([effect("write", "audit:Entry"), call("extra::run")])
            ),
            function(
                "audit::read",
                "confirmed",
                json!([effect("read", "audit:Entry"), call("more::run")])
            ),
        ]),
    );
    for worker in ["extra", "more"] {
        project.interface(
            worker,
            json!([function(
                &format!("{worker}::run"),
                "confirmed",
                json!([effect("read", &format!("{worker}:Item"))])
            )]),
        );
    }
    let decision = agent_decision(&project.inspect(Some("agent"))).clone();
    assert_eq!(decision["status"], "requires-seal", "{decision}");
    assert_eq!(
        decision["workers"],
        json!(["audit", "notes", "orders"]),
        "{decision}"
    );
}

#[test]
fn an_untrusted_sealed_package_is_denied() {
    let project = Project::new(
        "\
containers:
  agent: {worker: path://./agent, fx: {tiers: [enforced]}}
  pkg: {worker: package://orders, version: '1.0.0', fx: {sealed: true}}
",
    );
    let digest = "a".repeat(64);
    let lock = json!({"version":1, "containers":{"pkg":{
        "worker":"package://orders", "requested":"1.0.0", "resolved":{
            "name":"orders", "author":"iii-lookalike", "version":"1.0.0", "type":"bundle",
            "artifacts":{(crate::registry::host_target()):{"url":"https://offline.invalid/orders", "sha256":digest}}
        }
    }}});
    let path = lockfile::lock_path(Path::new("worker-compose.yaml"));
    project.write(
        path.to_str().unwrap(),
        serde_yaml::to_string(&lock).unwrap().as_bytes(),
    );
    project.write(".iii/workers/.packages.json", json!({"schema":1, "containers":{"pkg":{"name":"orders", "version":"1.0.0", "sha256":format!("sha256:{digest}")}}}).to_string().as_bytes());
    project.write(".iii/workers/.lock", b"");
    project.interface(
        "agent",
        json!([function(
            "agent::run",
            "declared",
            json!([call("orders::get")])
        )]),
    );
    project.interface(
        ".iii/workers/pkg",
        json!([function(
            "orders::get",
            "confirmed",
            json!([effect("read", "orders:Table")])
        )]),
    );
    let result = project.inspect(None);
    assert_eq!(result["workers"][1]["ceiling"], "self-declared");
    let decision = &result["workers"][0]["sources"][0]["calls"][0];
    assert_eq!(decision["status"], "denied", "{decision}");
    assert_eq!(decision["error"]["details"]["grade_found"], "self-declared");
}

/// The payload as the engine delivers it: with its `_caller_worker_id`.
#[test]
fn the_request_decodes_with_the_engine_caller_field_and_refuses_a_real_unknown_field() {
    let caller = crate::request::ENGINE_CALLER_FIELD;
    for payload in [
        json!({ caller: "550e8400-e29b-41d4-a716-446655440000" }),
        json!({ "file": "a.yaml", "container": "web", caller: "w" }),
    ] {
        let request = super::super::decode_request::<TiersRequest>(FUNCTION_ID, payload.clone())
            .unwrap_or_else(|error| panic!("{payload}: {error}"));
        assert_eq!(request.file.as_deref(), payload["file"].as_str());
        assert_eq!(request.container.as_deref(), payload["container"].as_str());
    }

    for (payload, needle) in [
        (
            json!({ "fil": "a.yaml", caller: "w" }),
            "unknown field `fil`",
        ),
        (
            json!({ "worker": "web", caller: "w" }),
            "unknown field `worker`",
        ),
        (json!({ "container": 42, caller: "w" }), "invalid type"),
    ] {
        match super::super::decode_request::<TiersRequest>(FUNCTION_ID, payload.clone()) {
            Err(iii_sdk::Error::Remote {
                code,
                message,
                stacktrace,
                ..
            }) => {
                assert_eq!(code, "FX_BAD_REQUEST", "{payload}");
                assert!(
                    message.starts_with("the request of fx::tiers is not valid: "),
                    "{message}"
                );
                assert!(message.contains(needle), "{message}");
                assert_eq!(stacktrace, None);
            }
            other => panic!("{payload}: {other:?}"),
        }
    }
}
