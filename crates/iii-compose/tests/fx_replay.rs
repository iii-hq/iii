// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check` over recorded runs of the demo: the list and the interface of
//! each worker must be the bytes that the demo wrote. See `tests/fx/README.md`.

mod fx_fixture;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use fx_fixture::{CheckFile, Fixture, Resolved, check_recorded};
use iii_compose::fx::json::{Json, to_json};
use iii_compose::fx::list::{Checked, Fault};
use iii_compose::fx::report::report;
use iii_compose::fx::run::{Driver, Observed, Plan, Replay, Run, RunError, Started, Step, check};
use iii_compose::fx::sealed_calls::EngineCall;
use iii_compose::fx::target::read_target;
use iii_fx_scan::Scan;
use indexmap::IndexMap;

fn replay(worker: &str) {
    let fixture = Fixture::new(worker);
    let observed: Observed = fixture.json("observed.json");
    let plan = fixture.plan(&observed);
    replay_plan(worker, plan);
}

/// The check of the recorded run of `worker` with `plan` gives the files of the fixture.
fn replay_plan(worker: &str, plan: Plan) {
    let fixture = Fixture::new(worker);
    let observed: Observed = fixture.json("observed.json");
    let wanted: CheckFile = fixture.json("check.json");
    assert_eq!(
        plan.has_source(),
        observed.has_source,
        "{worker}: has source"
    );

    // The places, before the run.
    let resolved: Vec<Resolved> = plan
        .types
        .iter()
        .map(|t| Resolved {
            effect: t.effect.clone(),
            why: t.why.clone(),
        })
        .collect();
    assert_eq!(resolved, wanted.resolved, "{worker}: the resolved types");

    let checked = futures::executor::block_on(check_recorded(&plan, observed.clone()));
    let checked = checked.expect("the replay");

    assert_eq!(checked.error_texts(), wanted.errors, "{worker}: errors");
    assert_eq!(checked.warnings, wanted.warnings, "{worker}: warnings");

    let list = fixture.text("effects.json").expect("effects.json");
    assert_eq!(checked.list_text(), list, "{worker}: effects.json");
    // The list of the file, parsed and written again, is the same text.
    let parsed: Json = serde_json::from_str(&list).expect("effects.json");
    assert_eq!(
        to_json(&parsed) + "\n",
        list,
        "{worker}: to_json of effects.json"
    );

    let interface = fixture.text("interface.json").expect("interface.json");
    assert_eq!(
        checked.interface_text(),
        interface,
        "{worker}: interface.json"
    );
}

#[test]
fn orders_typescript_with_mocks_and_observers() {
    replay("orders");
}

#[test]
fn notes_rust() {
    replay("notes");
}

#[test]
fn stock_go() {
    replay("stock");
}

#[test]
fn audit_python() {
    replay("audit");
}

#[test]
fn http_package_with_no_source() {
    replay("http");
}

#[test]
fn state_rust_golden() {
    replay("state");
}

/// The `fn` form of a demo worker (`workers/fn/<worker>` of the fixtures of
/// iii-fx-scan), read as `fx::check` reads it: `read_target` and `reads`, with
/// the worker name of its `iii.worker.yaml` and the bindings of the fixture's
/// interfaces. Returns the scan of the target.
fn fn_form_scan(worker: &str, fixture: &Fixture) -> Scan {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../iii-fx-scan/tests/fixtures/workers/fn")
        .join(worker);
    let root = tempfile::tempdir().expect("a temp folder");
    let folder = root.path().join(worker);
    copy(&source, &folder);
    fs::write(folder.join("cases.json"), r#"{"cases": []}"#).expect("write cases.json");
    let target = read_target(worker, root.path(), None).expect("the target");
    let reads = target.reads(&fixture.interfaces()).expect("the scan");
    reads
        .into_iter()
        .find(|read| read.name == worker)
        .expect("the read of the target")
        .scan
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("make the folder");
    for entry in fs::read_dir(from).expect("read the folder") {
        let entry = entry.expect("an entry");
        let path = entry.path();
        if path.is_dir() {
            copy(&path, &to.join(entry.file_name()));
        } else {
            fs::copy(&path, to.join(entry.file_name())).expect("copy the file");
        }
    }
}

/// The `fn` form of `orders` (TypeScript) and of `stock` (Go) scans as the
/// registration form, and the check of its recorded run writes the same
/// `effects.json` and `interface.json`, with the same errors and warnings.
#[test]
fn the_fn_form_checks_as_the_registration_form() {
    for worker in ["orders", "stock"] {
        let fixture = Fixture::new(worker);
        let observed: Observed = fixture.json("observed.json");
        let scan = fn_form_scan(worker, &fixture);
        // What the recorded scans do not have, or have with the lines of the other form.
        // `the_two_forms_have_the_same_code` of iii-fx-scan compares it.
        let compared = |scan: Scan| Scan {
            inferred: Vec::new(),
            entries: Default::default(),
            called: Default::default(),
            bodies: Default::default(),
            risks: Default::default(),
            values: Default::default(),
            flows: Default::default(),
            implicit: Default::default(),
            parts: Default::default(),
            hooks: Default::default(),
            ..scan
        };
        let recorded: Scan = fixture.json("scan.json");
        // The recorded scan does not say which lines give no value.
        let values = recorded.values.clone();
        assert_eq!(
            compared(scan.clone()),
            compared(recorded),
            "{worker}: the scan"
        );
        let scan = Scan { values, ..scan };
        replay_plan(worker, fixture.plan_with(&observed, Some(scan)));
    }
}

/// The worker registers one function directly and gives the other to a
/// workspace package that registers a list of contracts.
fn workspace_registration_plan() -> Plan {
    let root = tempfile::tempdir().expect("a temp folder");
    let write = |file: &str, text: &str| {
        let path = root.path().join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    };
    fs::create_dir(root.path().join(".git")).expect("the repository root");
    write(
        "pnpm-workspace.yaml",
        "packages:\n  - orders\n  - registry\n",
    );
    write(
        "registry/package.json",
        r#"{"name":"registry","type":"module","exports":"./index.ts"}"#,
    );
    write(
        "registry/index.ts",
        r#"export function implement(contract, handler) { return { contract, handler } }
export function serve(iii, entries) {
  for (const { contract, handler } of entries) iii.registerFunction(contract.id, handler)
}
"#,
    );
    write(
        "orders/iii.worker.yaml",
        "name: orders\nlanguage: typescript\nscripts:\n  start: node worker.ts\n",
    );
    write(
        "orders/package.json",
        r#"{"name":"orders","type":"module","dependencies":{"iii-sdk":"*","registry":"workspace:*"}}"#,
    );
    write(
        "orders/contracts.ts",
        "export const get = { id: 'orders::get' }\n",
    );
    write(
        "orders/worker.ts",
        r#"import { registerWorker } from 'iii-sdk'
import { implement, serve } from 'registry'
import { get } from './contracts.ts'
const iii = registerWorker(process.env.III_URL!)
serve(iii, [implement(get, async () => 1)])
iii.registerFunction('orders::count', async () => 2)
"#,
    );
    write(
        "orders/cases.json",
        r#"{"cases":[{"function":"orders::get"},{"function":"orders::count"}]}"#,
    );
    let target = read_target("orders", root.path(), None).expect("the target");
    let interfaces = IndexMap::new();
    let reads = target.reads(&interfaces).expect("the scan");
    target.plan(&reads, &interfaces).expect("the plan")
}

/// The scan reads the loop but cannot resolve contract.id. Both calls succeed.
#[test]
fn only_the_typescript_registration_with_a_dynamic_id_is_unknown() {
    let plan = workspace_registration_plan();
    let observed: Observed = serde_json::from_str(
        r#"{
        "start":{"mine":["orders::get","orders::count"],"ok":true,
                 "snapshot":{"last":{"worker.ts":[1,2,3,4,5,6],"contracts.ts":[1]},
                             "total":{"worker.ts":{"lines":6,"ran":4,"not_run":[],
                                       "partly":[[5,"serve(iii, [implement(get, async () => 1)])"],
                                                 [6,"iii.registerFunction('orders::count', async () => 2)"]]},
                                      "contracts.ts":{"lines":1,"ran":1,"partly":[],"not_run":[]}}}},
        "catalog":{"orders::get":{},"orders::count":{}},
        "runs":[
            {"function":"orders::get","case":"case 1","with_mocks":false,"ok":true,
             "snapshot":{"last":{"worker.ts":[5]},
                         "total":{"worker.ts":{"lines":6,"ran":5,"not_run":[],
                                   "partly":[[6,"iii.registerFunction('orders::count', async () => 2)"]]},
                                  "contracts.ts":{"lines":1,"ran":1,"partly":[],"not_run":[]}}}},
            {"function":"orders::count","case":"case 2","with_mocks":false,"ok":true,
             "snapshot":{"last":{"worker.ts":[6]},
                         "total":{"worker.ts":{"lines":6,"ran":6,"partly":[],"not_run":[]},
                                  "contracts.ts":{"lines":1,"ran":1,"partly":[],"not_run":[]}}}}
        ]
    }"#,
    )
    .expect("the run");
    let checked = futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay");

    let missing = "orders::get: the check found no registration of it in the code that the scan reads \
        (the scan cannot read the id at ../registry/index.ts:3)";
    assert_eq!(
        checked.errors,
        [Fault {
            text: missing.into(),
            functions: Some(vec!["orders::get".into()]),
        }]
    );
    assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);

    let source = checked.interface["source"].as_obj().expect("source");
    assert_eq!(
        source.keys().collect::<Vec<_>>(),
        [
            "../registry/index.ts",
            "../registry/package.json",
            "cases.json",
            "contracts.ts",
            "iii.worker.yaml",
            "package.json",
            "worker.ts",
        ]
    );
    assert_eq!(told(&checked, "orders::get").0, "unknown");
    assert_eq!(told(&checked, "orders::count").0, "confirmed");
}

/// A build tool renamed the function `create` of the `fn` form of `orders`:
/// the worker registered `orders::create2`. The check gives a warning on the
/// line of the definition, and no ERROR for it.
#[test]
fn an_inferred_id_that_the_run_did_not_register_is_a_warning() {
    let fixture = Fixture::new("orders");
    let mut observed: Observed = fixture.json("observed.json");
    let plan = fixture.plan_with(&observed, Some(fn_form_scan("orders", &fixture)));
    assert!(observed.start.mine.remove("orders::create"));
    observed.start.mine.insert("orders::create2".to_string());
    let checked = futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay");
    let warning = "worker.ts:81: the worker did not register orders::create, the id that `fn` \
        infers from the name of the function. It registered orders::create2. A build tool can \
        rename the function: set `function_id`, or keep the names (`keepNames` in esbuild).";
    let renamed: Vec<&String> = checked
        .warnings
        .iter()
        .filter(|w| w.contains("infers from the name"))
        .collect();
    assert_eq!(renamed, [warning], "{:?}", checked.warnings);
    assert!(
        checked.error_texts().iter().all(|e| !e.contains("infers")),
        "{:?}",
        checked.error_texts()
    );
}

/// The schema that `orders::price` registers in the typed runs.
const PRICE_REQUEST: &str = r#"{"properties": {"qty": {"type": "integer"}}, "type": "object"}"#;

/// The recorded run of `orders` with these schemas of the types: `orders::price`
/// registered a request schema in the run, and no other function did.
fn typed_check(schemas: std::collections::BTreeMap<String, iii_fx_scan::Schemas>) -> Checked {
    let fixture = Fixture::new("orders");
    let mut observed: Observed = fixture.json("observed.json");
    let registered: Json = serde_json::from_str(PRICE_REQUEST).expect("JSON");
    let Some(Json::Object(price)) = observed.catalog.get_mut("orders::price") else {
        panic!("orders::price is in the catalog");
    };
    price.insert("request_schema".into(), registered);
    let mut plan = fixture.plan(&observed);
    plan.schemas = schemas;
    futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay")
}

/// The `interface.json` of the registration form, `typed/source`.
fn typed_source_check() -> Checked {
    let typed = Fixture::new("typed");
    typed_check(
        iii_fx_scan::scan(&typed.folder.join("source"), None)
            .expect("the scan")
            .schemas,
    )
}

/// The golden file is written by one test only, and compared when it is not
/// written: the other tests compare with the registration form in memory.
fn blessing() -> bool {
    std::env::var_os("FX_TYPED_BLESS").is_some()
}

/// The TypeScript types of `tests/fx/typed/source` over the recorded run of
/// `orders`: each function that registered no schema in the run gets the
/// schemas of its handler's types, and a type that the check does not read is
/// a warning. `FX_TYPED_BLESS=1` writes `typed/interface.json` again.
#[test]
fn typescript_types_give_the_schemas_that_the_run_did_not_register() {
    let fixture = Fixture::new("orders");
    let registered: Json = serde_json::from_str(PRICE_REQUEST).expect("JSON");
    let typed = Fixture::new("typed");
    let checked = typed_source_check();
    assert!(checked.errors.is_empty(), "{:?}", checked.errors);
    assert_eq!(
        checked.warnings,
        ["worker.ts:33: orders::summary has no response schema: `Page<Order>` is a generic type"]
    );

    let text = checked.interface_text();
    if blessing() {
        std::fs::write(typed.folder.join("interface.json"), &text).expect("write the golden file");
    }
    assert_eq!(
        text,
        typed.text("interface.json").expect("interface.json"),
        "typed/interface.json"
    );

    // Against the file of the run with no types: only these schemas differ.
    let before: Json =
        serde_json::from_str(&fixture.text("interface.json").expect("interface")).expect("JSON");
    let after = Json::Object(checked.interface.clone());
    let entries = |interface: &Json| -> Vec<Json> {
        interface
            .get("functions")
            .and_then(Json::as_array)
            .expect("functions")
            .to_vec()
    };
    let mut changed = Vec::new();
    for (new, old) in entries(&after).iter().zip(entries(&before)) {
        let id = new.get("id").and_then(Json::as_str).expect("id");
        for key in ["id", "description", "grade", "laws", "effects"] {
            assert_eq!(new.get(key), old.get(key), "{id}: {key}");
        }
        for key in ["request", "response"] {
            if new.get(key) != old.get(key) {
                changed.push(format!("{id} {key}"));
            }
        }
    }
    assert_eq!(
        changed,
        [
            "orders::create request",
            "orders::create response",
            "orders::get request",
            "orders::get response",
            "orders::price request",
            "orders::price response",
            "orders::summary request",
        ]
    );
    let price = entries(&after)
        .into_iter()
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some("orders::price"))
        .expect("orders::price");
    assert_eq!(price.get("request"), Some(&registered));
}

/// The `fn` form of the same functions, `typed/fn` of the worker `orders`:
/// each id is the name of the handler, or the `function_id` of an arrow. The
/// check writes the same `interface.json` as for the registration form, and
/// so the same `typed/interface.json`. An arrow with no `function_id` has an
/// id that the scan does not know: no schema, and no ERROR.
#[test]
fn typescript_types_of_fn_definitions_give_the_same_schemas() {
    let typed = Fixture::new("typed");
    let scan =
        iii_fx_scan::scan_worker(&typed.folder.join("fn"), None, Some("orders")).expect("the scan");
    assert_eq!(
        scan.schemas.keys().collect::<Vec<_>>(),
        [
            "orders::create",
            "orders::get",
            "orders::price",
            "orders::summary"
        ]
    );
    let checked = typed_check(scan.schemas);
    assert!(checked.errors.is_empty(), "{:?}", checked.errors);
    assert_eq!(
        checked.warnings,
        ["worker.ts:28: orders::summary has no response schema: `Page<Order>` is a generic type"]
    );
    let text = checked.interface_text();
    assert_eq!(
        text,
        typed_source_check().interface_text(),
        "the registration form"
    );
    if !blessing() {
        assert_eq!(
            text,
            typed.text("interface.json").expect("interface.json"),
            "typed/interface.json"
        );
    }
}

/// A step of another run is an error of the replay, not a wrong list.
#[test]
fn the_replay_refuses_a_step_of_another_run() {
    let fixture = Fixture::new("orders");
    let mut observed: Observed = fixture.json("observed.json");
    let plan = fixture.plan(&observed);
    observed.runs.swap(0, 1);
    let error = futures::executor::block_on(check_recorded(&plan, observed))
        .expect_err("a step of another run");
    assert!(
        error.to_string().starts_with("the replay: the step 0 is"),
        "{error}"
    );
}

/// The check of `stock` with a change to its plan: the ERRORs, and the entries
/// of its interface that differ from the fixture.
fn stock_with(change: impl FnOnce(&mut Plan)) -> (Vec<Fault>, Vec<String>) {
    let fixture = Fixture::new("stock");
    let observed: Observed = fixture.json("observed.json");
    let mut plan = fixture.plan(&observed);
    change(&mut plan);
    let checked = futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay");
    let wanted: Json =
        serde_json::from_str(&fixture.text("interface.json").expect("interface")).expect("JSON");
    let entries = |interface: &Json| -> Vec<Json> {
        interface
            .get("functions")
            .and_then(Json::as_array)
            .expect("functions")
            .to_vec()
    };
    let changed = entries(&Json::Object(checked.interface.clone()))
        .iter()
        .zip(entries(&wanted))
        .filter(|(new, old)| *new != old)
        .map(|(new, _)| {
            let id = new.get("id").and_then(Json::as_str).expect("id");
            assert_eq!(new.get("grade"), Some(&Json::from("unknown")), "{id}");
            id.to_string()
        })
        .collect();
    (checked.errors, changed)
}

#[test]
fn an_unreadable_type_makes_its_functions_unknown() {
    let (errors, changed) = stock_with(|plan| {
        let post = plan
            .types
            .iter_mut()
            .find(|t| t.text == "fx.Post[Supplier]")
            .expect("the type");
        post.effect = None;
        post.why = "a test".into();
    });
    assert!(
        errors
            .iter()
            .any(|e| e.text.contains("the test cannot read it: a test")),
        "{errors:?}"
    );
    for error in &errors {
        assert_eq!(
            error.functions,
            Some(vec!["stock::refill".to_string()]),
            "{error:?}"
        );
    }
    assert_eq!(changed, ["stock::refill"]);
}

#[test]
fn a_call_type_of_another_function_makes_the_callers_unknown() {
    let (errors, changed) = stock_with(|plan| {
        let mut call = plan.types[0].clone();
        call.lines = (52, 52);
        call.line = 52;
        call.text = "fx.Call[audit.Other]".into();
        call.effect = Some(
            [("kind", "call"), ("function", "audit::other")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), Json::from(v)))
                .collect(),
        );
        plan.types.push(call);
    });
    assert!(
        errors
            .iter()
            .any(|e| e.text == "main.go:52: the type says audit::other, the call is to audit::log"),
        "{errors:?}"
    );
    for error in &errors {
        assert_eq!(
            error.functions,
            Some(vec!["stock::reserve".to_string()]),
            "{error:?}"
        );
    }
    assert_eq!(changed, ["stock::reserve"]);
}

/// The recorded run of `state`, with a call to `configuration::register` in the code of
/// `state::set` (an item), a read of another entry in the run of `state::get` (the run
/// record), and a `configuration::list` after the last case: the seal opens none of them.
/// Each is a warning, and the file has the same format: the item is an own `call` item
/// with no `from`.
#[test]
fn a_call_that_the_seal_never_opens_is_a_warning() {
    let fixture = Fixture::new("state");
    let mut observed: Observed = fixture.json("observed.json");
    let mut scan: Scan = fixture.json("scan.json");
    scan.calls.push(iii_fx_scan::Call {
        file: "src/adapters.rs".into(),
        line: 1,
        target: Some("configuration::register".into()),
        how: "fixed text".into(),
        text: "\"configuration::register\"".into(),
        functions: vec!["state::set".into()],
    });
    observed.hosted.insert("configuration::register".into());
    // After the last case: no step took it.
    observed.hosted.insert("configuration::list".into());
    observed.engine_left = vec![EngineCall {
        function_id: "configuration::list".into(),
        namespace: "default".into(),
        caller_function: None,
        id: None,
        ..EngineCall::default()
    }];
    let run = observed
        .runs
        .iter_mut()
        .find(|run| run.function == "state::get")
        .expect("a run of state::get");
    run.step.engine = vec![
        // Its own entry (`III_CONFIG_NAME` of the fixture): open.
        EngineCall {
            function_id: "configuration::get".into(),
            namespace: "default".into(),
            caller_function: Some("state::get".into()),
            id: Some("state".into()),
            ..EngineCall::default()
        },
        EngineCall {
            function_id: "configuration::get".into(),
            namespace: "default".into(),
            caller_function: Some("state::get".into()),
            id: Some("secrets".into()),
            ..EngineCall::default()
        },
    ];
    // The own entry is `III_CONFIG_NAME`: the compose env gives it, the env of `cases.json` wins.
    let mut renamed = observed.clone();
    renamed.compose.env = serde_json::from_str(r#"{"III_CONFIG_NAME": "store"}"#).expect("env");
    assert_eq!(
        fixture.plan_with(&renamed, Some(scan.clone())).config_name,
        "store"
    );
    renamed.test.env = serde_json::from_str(r#"{"III_CONFIG_NAME": "vault"}"#).expect("env");
    assert_eq!(
        fixture.plan_with(&renamed, Some(scan.clone())).config_name,
        "vault"
    );
    let plan = fixture.plan_with(&observed, Some(scan));
    assert_eq!(plan.config_name, "state");
    let checked = futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay");
    let sealed: Vec<&String> = checked
        .warnings
        .iter()
        .filter(|w| w.contains("FORBIDDEN"))
        .collect();
    assert_eq!(
        sealed,
        [
            "state (outside a function) calls configuration::list: a sealed worker cannot call it (FORBIDDEN at run time).",
            "state::get calls configuration::get with the id `secrets`: a sealed worker can call it only with its own configuration id `state` (FORBIDDEN at run time).",
            "state::set calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time).",
        ],
        "{:?}",
        checked.warnings
    );
    let set = checked
        .interface
        .get("functions")
        .and_then(Json::as_array)
        .expect("functions")
        .iter()
        .filter_map(Json::as_obj)
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some("state::set"))
        .expect("state::set");
    let items: Vec<&iii_compose::fx::json::Obj> = set
        .get("effects")
        .and_then(Json::as_array)
        .expect("effects")
        .iter()
        .filter_map(Json::as_obj)
        .filter(|item| {
            item.get("function").and_then(Json::as_str) == Some("configuration::register")
        })
        .collect();
    assert_eq!(items.len(), 1, "{set:?}");
    assert_eq!(items[0].get("kind").and_then(Json::as_str), Some("call"));
    assert!(!items[0].contains_key("from"), "{:?}", items[0]);
}

/// The seal opens `engine::observers::list` about a function that the worker registered in the
/// run, as `state::watchers` asks. The record tells the function of each call.
#[test]
fn a_listing_of_the_observers_of_another_function_is_a_warning() {
    let fixture = Fixture::new("state");
    let mut observed: Observed = fixture.json("observed.json");
    let list = "engine::observers::list";
    observed.hosted.insert(list.into());
    let about = |function_id: &str| EngineCall {
        function_id: list.into(),
        namespace: "default".into(),
        caller_function: Some("state::get".into()),
        about: Some(function_id.into()),
        about_namespace: Some("default".into()),
        ..EngineCall::default()
    };
    let asked = |about: Vec<EngineCall>| {
        let mut observed = observed.clone();
        let run = observed
            .runs
            .iter_mut()
            .find(|run| run.function == "state::get")
            .expect("a run of state::get");
        run.step.engine = about;
        let plan = fixture.plan(&observed);
        let checked =
            futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay");
        checked
            .warnings
            .into_iter()
            .filter(|warning| warning.contains("FORBIDDEN"))
            .collect::<Vec<String>>()
    };
    assert_eq!(
        asked(vec![about("state::set"), about("state::delete")]),
        [""; 0]
    );
    assert_eq!(
        asked(vec![about("state::set"), about("billing::event")]),
        [
            "state::get calls engine::observers::list with the function `billing::event`: a sealed worker can call it only with a `function_id` that it registered (FORBIDDEN at run time)."
        ]
    );
}

/// A replay whose engine does not describe one function.
struct Undescribed {
    replay: Replay,
    function: &'static str,
}

impl Driver for Undescribed {
    async fn start(&mut self) -> Result<Started, RunError> {
        self.replay.start().await
    }

    async fn catalog(
        &mut self,
        functions: &BTreeSet<String>,
    ) -> Result<IndexMap<String, Json>, RunError> {
        self.replay.catalog(functions).await
    }

    async fn call(&mut self, run: Run<'_>) -> Result<Step, RunError> {
        self.replay.call(run).await
    }

    async fn clear_mocks(&mut self) -> Result<(), RunError> {
        self.replay.clear_mocks().await
    }

    async fn refused(&mut self) -> Result<bool, RunError> {
        self.replay.refused().await
    }

    fn after_last(&mut self) -> Step {
        self.replay.after_last()
    }

    async fn hosted(&mut self, functions: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
        if functions.contains(self.function) {
            return Err(RunError::Driver(format!(
                "the engine did not describe `{}`",
                self.function
            )));
        }
        self.replay.hosted(functions).await
    }

    async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
        self.replay.registered().await
    }
}

/// The engine does not describe one function of the run: one warning names it, and the
/// other function still gets its seal warning. The check does not stop.
#[test]
fn an_engine_function_with_no_description_loses_only_its_own_warning() {
    let fixture = Fixture::new("state");
    let mut observed: Observed = fixture.json("observed.json");
    for function_id in ["configuration::list", "configuration::register"] {
        observed.hosted.insert(function_id.into());
    }
    observed.engine_left = ["configuration::list", "configuration::register"]
        .into_iter()
        .map(|function_id| EngineCall {
            function_id: function_id.into(),
            namespace: "default".into(),
            caller_function: None,
            id: None,
            ..EngineCall::default()
        })
        .collect();
    let plan = fixture.plan(&observed);
    let mut driver = Undescribed {
        replay: Replay::new(observed),
        function: "configuration::list",
    };
    let checked = futures::executor::block_on(check(&plan, &mut driver)).expect("the replay");
    let seal: Vec<&String> = checked
        .warnings
        .iter()
        .filter(|w| w.contains("configuration::"))
        .collect();
    assert_eq!(
        seal,
        [
            "the calls that a seal refuses: the engine did not describe `configuration::list`",
            "state (outside a function) calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time).",
        ],
        "{:?}",
        checked.warnings
    );
}

/// The body of `orders::get` in the source of the fixture.
const GET_BODY: &str = "  await pg() satisfies Fx<Read<Orders>>\n  return { id }";

/// What the check says of a table on a Postgres that it reaches as a TCP connection.
const ORDERS_NOT_SEEN: &str = "its table orders is on pg.orders.internal:5432: the check cannot \
    see if the function reads or writes there. \
    For Postgres, add a `postgres` entry to `fixtures` in cases.json";

/// The check of the recorded run of `orders` with this body of `orders::get` (the same number
/// of lines): the real scan of the source, with the calls of the recorded one, whose bindings
/// the source does not have, the ones of the body, and `calls` more.
fn orders_with_get(body: &str, calls: Vec<iii_fx_scan::Call>) -> Checked {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../iii-fx-scan/tests/fixtures/workers/orders");
    let folder = tempfile::tempdir().expect("a temp folder");
    copy(&source, folder.path());
    let worker = folder.path().join("worker.ts");
    // Git on Windows can write the fixture with CRLF.
    let text = fs::read_to_string(&worker)
        .expect("worker.ts")
        .replace("\r\n", "\n");
    assert_eq!(text.matches(GET_BODY).count(), 1);
    assert_eq!(body.lines().count(), GET_BODY.lines().count());
    fs::write(&worker, text.replace(GET_BODY, body)).expect("write worker.ts");

    let fixture = Fixture::new("orders");
    let observed: Observed = fixture.json("observed.json");
    let mut scan = iii_fx_scan::scan(folder.path(), None).expect("the scan");
    scan.calls.retain(|call| call.functions == ["orders::get"]);
    scan.calls.extend(fixture.json::<Scan>("scan.json").calls);
    scan.calls.extend(calls);
    let plan = fixture.plan_with(&observed, Some(scan));
    let checked = futures::executor::block_on(check_recorded(&plan, observed)).expect("the replay");
    assert!(checked.errors.is_empty(), "{:?}", checked.errors);
    checked
}

/// The grade of a function in `interface.json`, its items there (kind, name or function, and
/// the grade of `from`), the reasons in the list, and its line in the report.
fn told(checked: &Checked, function_id: &str) -> (String, Vec<String>, Vec<String>, String) {
    let text = |value: Option<&Json>| value.and_then(Json::as_str).unwrap_or("-").to_string();
    let entry = checked
        .interface
        .get("functions")
        .and_then(Json::as_array)
        .expect("functions")
        .iter()
        .filter_map(Json::as_obj)
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some(function_id))
        .expect("the function");
    assert!(!entry.contains_key("not_seen"), "only the list says why");
    let items = entry
        .get("effects")
        .and_then(Json::as_array)
        .expect("effects")
        .iter()
        .filter_map(Json::as_obj)
        .map(|item| {
            let from = item.get("from").and_then(Json::as_obj);
            let name = item.get("name").or_else(|| item.get("function"));
            let from = from.map(|from| format!(" from {}", text(from.get("grade"))));
            let from = from.unwrap_or_default();
            format!("{} {}{from}", text(item.get("kind")), text(name))
        })
        .collect();
    let listed = checked.list.get("functions").and_then(Json::as_obj);
    let listed = listed.and_then(|l| l.get(function_id)?.as_obj());
    let reasons = listed
        .expect("the function in the list")
        .get("not_seen")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .map(|reason| text(Some(reason)))
        .collect();
    let line = report(checked)
        .into_iter()
        .skip_while(|line| !line.starts_with("== the grade"))
        .find(|line| line.split_whitespace().nth(1) == Some(function_id))
        .expect("the line of the function");
    (text(entry.get("grade")), items, reasons, line)
}

/// `orders::get` deletes a row in each call, and its type says `Read<Orders>`. Each line ran, and
/// the run saw only a TCP connection to the Postgres: the grade is not `confirmed`.
#[test]
fn a_get_that_deletes_a_row_and_says_read_is_declared() {
    let checked = orders_with_get(
        "  await db.query('DELETE FROM orders WHERE id = $1', [id]) satisfies Fx<Read<Orders>>\n  return { id }",
        vec![],
    );
    let (grade, items, reasons, line) = told(&checked, "orders::get");
    assert_eq!(grade, "declared");
    assert_eq!(items, ["read orders:Orders"]);
    assert_eq!(reasons, [ORDERS_NOT_SEEN]);
    assert!(line.trim_start().starts_with("declared "), "{line}");
    assert!(line.ends_with(ORDERS_NOT_SEEN), "{line}");
}

/// `orders::get` puts its parameter in the text of the SQL: a caller can make it write.
#[test]
fn a_get_with_its_parameter_in_the_sql_is_declared() {
    let checked = orders_with_get(
        "  const r = await db.query(`SELECT * FROM orders WHERE id = '${id}'`) satisfies Fx<Read<Orders>>\n  return r",
        vec![],
    );
    let (grade, items, reasons, line) = told(&checked, "orders::get");
    assert_eq!(grade, "declared");
    assert_eq!(items, ["read orders:Orders"]);
    assert_eq!(reasons, [ORDERS_NOT_SEEN]);
    assert!(line.ends_with(ORDERS_NOT_SEEN), "{line}");
}

/// `Connect<Pg>` says nothing of reads and writes: the run saw all that it says.
#[test]
fn a_connection_type_of_the_same_host_stays_confirmed() {
    let checked = orders_with_get(
        "  await pg() satisfies Fx<Connect<Pg>>\n  return { id }",
        vec![],
    );
    let (grade, items, reasons, _) = told(&checked, "orders::get");
    assert_eq!(grade, "confirmed");
    assert_eq!(items, ["connect orders:Pg"]);
    assert_eq!(reasons, [""; 0]);
}

/// The type says the id that the request has, and not the one that `...more` can give.
#[test]
fn a_call_type_leaves_the_id_that_a_spread_can_give() {
    let call = |more: &str| {
        format!(
            "  type Save = Fn<'notes::save'>; await pg() satisfies Fx<Connect<Pg>>; \
             await iii.call({{ function_id: 'notes::save', payload: id{more} }}) \
             satisfies Fx<Call<Save>>\n  return {{ id }}"
        )
    };
    let unknown = "unknown an id not known";
    for (more, wanted) in [("", false), (", ...more", true)] {
        let checked = orders_with_get(&call(more), vec![]);
        let (_, items, _, _) = told(&checked, "orders::get");
        assert!(items.contains(&"call notes::save".to_string()), "{items:?}");
        assert_eq!(
            items.iter().any(|item| item == unknown),
            wanted,
            "{items:?}"
        );
        let warned = |warning: &String| warning.contains("write `function_id` after it");
        assert_eq!(checked.warnings.iter().any(warned), wanted);
    }
}

/// `orders::price` calls `orders::get`: the table is not its own effect, so it keeps its grade,
/// and the item says the grade of `orders::get`. The engine takes the lowest grade of the chain.
#[test]
fn a_caller_of_a_function_with_a_table_keeps_its_own_grade() {
    let fixture = Fixture::new("orders");
    let scan: Scan = fixture.json("scan.json");
    let (file, line, _) = scan.functions["orders::price"][0].clone();
    let call = iii_fx_scan::Call {
        file,
        line,
        target: Some("orders::get".into()),
        how: "fixed text".into(),
        text: "\"orders::get\"".into(),
        functions: vec!["orders::price".into()],
    };
    let checked = orders_with_get(GET_BODY, vec![call]);
    let (grade, items, reasons, _) = told(&checked, "orders::price");
    assert_eq!(grade, "confirmed");
    assert_eq!(
        items,
        ["call orders::get", "read orders:Orders from declared"]
    );
    assert_eq!(reasons, [""; 0]);
}
