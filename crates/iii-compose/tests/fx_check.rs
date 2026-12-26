// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The path of `fx::check` with no VM: a request in, the result out, and
//! `interface.json` written into a copy of a replay fixture (`tests/fx`).

mod fx_fixture;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fx_fixture::{Fixture, check_recorded};
use iii_compose::fx::boundary::{Boundary, Chosen, SandboxChoice};
use iii_compose::fx::error::FxError;
use iii_compose::fx::json::{Json, Obj};
use iii_compose::fx::list::Checked;
use iii_compose::fx::report::{Progress, report};
use iii_compose::fx::run::{FileChange, Observed, Replay, RunError, Step, check};
use iii_compose::fx::sealed_calls::EngineCall;
use iii_compose::fx::stack::Registered;
use iii_compose::fx::{Bench, CheckRequest, LiveBench, Place, check_request, target};
use serde_json::Value;
use tokio::sync::Semaphore;

const WORKERS: [&str; 6] = ["audit", "http", "notes", "orders", "state", "stock"];

/// The run of a fixture: the folder of the request has its files.
struct ReplayBench;

fn replay(folder: &Path) -> impl Future<Output = Result<Checked, FxError>> + Send + use<> {
    let fixture = Fixture {
        folder: folder.to_path_buf(),
    };
    async move {
        let observed: Observed = fixture.json("observed.json");
        let plan = fixture.plan(&observed);
        Ok(check_recorded(&plan, observed).await?)
    }
}

impl Bench for ReplayBench {
    fn check(
        &self,
        folder: &Path,
        _compose: Option<&Path>,
        _sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        replay(folder)
    }
}

/// A replay of a fixture with a change to what the run saw.
struct Changed(fn(&mut Observed));

impl Bench for Changed {
    fn check(
        &self,
        folder: &Path,
        _compose: Option<&Path>,
        _sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        let fixture = Fixture {
            folder: folder.to_path_buf(),
        };
        let change = self.0;
        async move {
            let mut observed: Observed = fixture.json("observed.json");
            change(&mut observed);
            let plan = fixture.plan(&observed);
            Ok(check_recorded(&plan, observed).await?)
        }
    }
}

/// The first case of `state::set` writes a file that no type of it says.
fn untyped_write(observed: &mut Observed) {
    let run = observed
        .runs
        .iter_mut()
        .find(|run| run.function == "state::set")
        .expect("a run of state::set");
    run.step.files.push(FileChange {
        access: "write".into(),
        path: "/work/x.log".into(),
        detail: "created".into(),
    });
}

/// The engine refused a second client of the worker.
fn refused(observed: &mut Observed) {
    observed.refused = true;
}

/// The engine calls of the run that a sealed `state` could not make: at its start a
/// `configuration::register`, and in `state::get` a read of another entry.
fn closed_engine_calls(observed: &mut Observed) {
    let call = |function_id: &str, caller: Option<&str>, id: &str| EngineCall {
        function_id: function_id.into(),
        namespace: "default".into(),
        caller_function: caller.map(String::from),
        id: Some(id.into()),
        ..EngineCall::default()
    };
    observed.hosted.insert("configuration::register".into());
    observed
        .start
        .step
        .engine
        .push(call("configuration::register", None, "state"));
    observed
        .runs
        .iter_mut()
        .find(|run| run.function == "state::get")
        .expect("a run of state::get")
        .step
        .engine = vec![
        call("configuration::get", Some("state::get"), "state"),
        call("configuration::get", Some("state::get"), "secrets"),
    ];
}

/// A bench that fails with the error it makes.
struct Failing(Make);

impl Bench for Failing {
    fn check(
        &self,
        _folder: &Path,
        _compose: Option<&Path>,
        _sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        let error = (self.0)();
        async move { Err(error) }
    }
}

/// A replay that ran in the boundary it was given: a jail for `auto`, as on
/// a Linux host without KVM. It keeps the choice that it got.
#[derive(Default)]
struct Bounded {
    asked: std::sync::Mutex<Vec<SandboxChoice>>,
}

impl Bench for Bounded {
    fn check(
        &self,
        folder: &Path,
        _compose: Option<&Path>,
        sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        self.asked.lock().expect("asked").push(sandbox);
        let checked = replay(folder);
        async move {
            let boundary = match sandbox {
                SandboxChoice::Vm => Boundary::Vm,
                SandboxChoice::Auto | SandboxChoice::Jail => Boundary::Jail,
            };
            Ok(Checked {
                boundary: Some(Chosen {
                    boundary,
                    why: "the bench".into(),
                }),
                ..checked.await?
            })
        }
    }
}

/// A folder and a compose file that a bench was given.
type Asked = (PathBuf, Option<PathBuf>);

/// An error of a bench.
type Make = fn() -> FxError;

/// A bench that says where it was asked to run, and waits for a `go`.
#[derive(Clone)]
struct Waiting {
    entered: Arc<Semaphore>,
    go: Arc<Semaphore>,
    seen: Arc<std::sync::Mutex<Vec<Asked>>>,
}

impl Default for Waiting {
    fn default() -> Self {
        Waiting {
            entered: Arc::new(Semaphore::new(0)),
            go: Arc::new(Semaphore::new(0)),
            seen: Arc::default(),
        }
    }
}

impl Waiting {
    async fn entered(&self) {
        self.entered.acquire().await.expect("entered").forget();
    }

    fn go(&self, runs: usize) {
        self.go.add_permits(runs);
    }
}

impl Bench for Waiting {
    fn check(
        &self,
        folder: &Path,
        compose: Option<&Path>,
        _sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        self.seen
            .lock()
            .expect("seen")
            .push((folder.to_path_buf(), compose.map(Path::to_path_buf)));
        let (entered, go) = (self.entered.clone(), self.go.clone());
        async move {
            entered.add_permits(1);
            go.acquire().await.expect("go").forget();
            Err(FxError::bad("released"))
        }
    }
}

/// A copy of the fixture of `worker` in `root/<worker>`, with a manifest and
/// no `interface.json`.
fn copy(worker: &str, root: &Path) -> PathBuf {
    let from = Fixture::new(worker).folder;
    let to = root.join(worker);
    std::fs::create_dir_all(&to).expect("folder");
    for entry in std::fs::read_dir(&from).expect("fixture") {
        let path = entry.expect("entry").path();
        let name = path.file_name().expect("name");
        if name != "interface.json" {
            std::fs::copy(&path, to.join(name)).expect("copy");
        }
    }
    std::fs::write(to.join("iii.worker.yaml"), format!("name: {worker}\n")).expect("manifest");
    to
}

fn request(path: &str) -> CheckRequest {
    CheckRequest {
        path: path.into(),
        ..CheckRequest::default()
    }
}

fn place(working: &Path) -> Place {
    Place {
        compose: None,
        working: working.to_path_buf(),
    }
}

async fn run<B: Bench>(bench: &B, request: &CheckRequest, place: &Place) -> Result<Value, FxError> {
    check_request(request, place, bench, &Progress::default())
        .await
        .map(|result| serde_json::to_value(result).expect("JSON"))
}

#[tokio::test]
async fn replay_requires_the_exact_bound_publication_not_just_catalog_names() {
    let fixture = Fixture::new("state");
    let mut observed: Observed = fixture.json("observed.json");
    let id = "state::get";
    let mut detail = observed.catalog[id].as_obj().unwrap().clone();
    let namespace = detail["namespace"].as_str().unwrap().to_owned();
    let worker = observed.worker.clone();
    assert_eq!(detail["function_id"].as_str(), Some(id));
    assert_eq!(detail["worker_name"].as_str(), Some(worker.as_str()));
    detail.insert("bound".into(), "read-only".into());
    detail.insert("bound_owner_id".into(), "current".into());
    observed.catalog.insert(id.into(), Json::Object(detail));
    observed.registered.insert(id.into(), worker.clone());

    let registration =
        |function_id: &str, namespace: &str, worker: &str, owner_id: &str| Registered {
            function_id: function_id.into(),
            namespace: namespace.into(),
            worker: worker.into(),
            owner_id: Some(owner_id.into()),
            proof: None,
        };
    let exact = registration(id, &namespace, &worker, "current");
    let prior = registration(id, &namespace, &worker, "prior");
    let ambiguous = "no unambiguous recorded namespace and owner";
    for (publications, reason) in [
        (vec![], ambiguous),
        (
            vec![prior.clone()],
            "cannot prove that the bound belongs to the recorded connection",
        ),
        (
            vec![registration("state::set", &namespace, &worker, "current")],
            ambiguous,
        ),
        (
            vec![registration(id, "other-namespace", &worker, "current")],
            "catalog identity does not match the recorded publication",
        ),
        (
            vec![registration(id, &namespace, "other-worker", "current")],
            ambiguous,
        ),
        (
            vec![
                exact.clone(),
                registration(id, "other-namespace", &worker, "current"),
            ],
            ambiguous,
        ),
    ] {
        observed.publications = publications;
        let plan = fixture.plan(&observed);
        let error = check(&plan, &mut Replay::new(observed.clone()))
            .await
            .unwrap_err();
        assert!(
            matches!(error, RunError::Replay(message) if message == format!("catalog for `{id}`: {reason}"))
        );
    }
    observed.publications = vec![prior, exact];
    let plan = fixture.plan(&observed);
    let checked = check(&plan, &mut Replay::new(observed)).await.unwrap();
    let interface = serde_json::to_value(checked.interface).unwrap();
    let entry = interface["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == id)
        .unwrap();
    assert_eq!(entry["bound"], "read-only");
    assert!(entry.get("bound_owner_id").is_none());
}

#[tokio::test]
async fn each_fixture_through_the_function_writes_the_interface_of_the_demo() {
    for worker in WORKERS {
        let root = tempfile::tempdir().expect("root");
        let folder = copy(worker, root.path());
        let fixture = Fixture::new(worker);
        let wanted = fixture.text("interface.json").expect("interface.json");

        let result = run(
            &ReplayBench,
            &request(&format!("./{worker}")),
            &place(root.path()),
        )
        .await
        .unwrap_or_else(|error| panic!("{worker}: {error}"));
        let written = std::fs::read_to_string(folder.join("interface.json")).expect("written");
        assert_eq!(written, wanted, "{worker}: the bytes of interface.json");

        // The order of the keys is serde_json's: sorted, with no `preserve_order`.
        let mut keys: Vec<&str> = result
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "boundary",
                "changed",
                "coverage",
                "diff",
                "errors",
                "functions",
                "interface",
                "list",
                "path",
                "relinked",
                "stale",
                "warnings",
                "worker"
            ],
            "{worker}"
        );
        let canonical = folder.canonicalize().expect("canonical");
        assert_eq!(result["worker"], worker);
        assert_eq!(result["path"], canonical.display().to_string());
        assert_eq!(
            result["interface"],
            canonical.join("interface.json").display().to_string()
        );
        assert_eq!(result["changed"], true, "{worker}: the first check writes");
        assert_eq!(result["stale"], false, "{worker}: no compare");
        assert_eq!(result["diff"], Value::Null, "{worker}");
        assert_eq!(result["relinked"], false, "{worker}");

        let list: Value =
            serde_json::from_str(&fixture.text("effects.json").expect("effects")).expect("list");
        assert_eq!(result["list"], list, "{worker}: the list");
        let check: Value = fixture.json("check.json");
        assert_eq!(result["warnings"], check["warnings"], "{worker}: warnings");
        assert_eq!(result["errors"], check["errors"], "{worker}: errors");
        assert_eq!(
            result["boundary"],
            Value::Null,
            "{worker}: a replay runs no sandbox"
        );

        let functions = result["functions"].as_array().expect("functions");
        let listed = list["functions"].as_object().expect("listed");
        assert_eq!(functions.len(), listed.len() - 1, "{worker}: all but start");
        for function in functions {
            let id = function["id"].as_str().expect("id");
            let data = &listed[id];
            assert_eq!(function["grade"], data["grade"], "{worker}: {id}");
            assert_eq!(
                function["cases"],
                data.get("cases").cloned().unwrap_or(0.into()),
                "{worker}: {id}"
            );
            assert_eq!(
                function["not_reached"],
                data.get("not_reached")
                    .cloned()
                    .unwrap_or(serde_json::json!({})),
                "{worker}: {id}"
            );
            assert_eq!(
                function["not_seen"],
                data.get("not_seen")
                    .cloned()
                    .unwrap_or(serde_json::json!([])),
                "{worker}: {id}"
            );
        }
        match list.get("coverage").filter(|c| !c.is_null()) {
            Some(coverage) => {
                let files = coverage["files"].as_object().expect("files");
                let sum = |key: &str| -> u64 {
                    files.values().map(|f| f[key].as_u64().expect("n")).sum()
                };
                assert_eq!(result["coverage"]["tool"], coverage["tool"]);
                assert_eq!(result["coverage"]["lines"], sum("lines"), "{worker}");
                assert_eq!(result["coverage"]["ran"], sum("ran"), "{worker}");
            }
            None => assert!(result["coverage"].is_null(), "{worker}"),
        }

        let again = run(&ReplayBench, &request(worker), &place(root.path()))
            .await
            .expect("again");
        assert_eq!(again["changed"], false, "{worker}: the same bytes");
        let written = std::fs::read_to_string(folder.join("interface.json")).expect("written");
        assert_eq!(written, wanted, "{worker}: the bytes stay");
    }
}

/// The request's `sandbox` reaches the bench, `auto` by default; the result
/// names the boundary, and `interface.json` has the same bytes in a jail.
#[tokio::test]
async fn the_result_names_the_boundary_and_the_file_does_not() {
    let read = |value: Value| serde_json::from_value::<CheckRequest>(value).expect("a request");
    assert_eq!(
        read(serde_json::json!({ "path": "state" })).sandbox,
        SandboxChoice::Auto
    );
    assert!(
        serde_json::from_value::<CheckRequest>(serde_json::json!({
            "path": "state",
            "sandbox": "container"
        }))
        .is_err()
    );
    let wanted = Fixture::new("state")
        .text("interface.json")
        .expect("interface");
    for (sandbox, boundary) in [("auto", "jail"), ("jail", "jail"), ("vm", "vm")] {
        let root = tempfile::tempdir().expect("root");
        let folder = copy("state", root.path());
        let bench = Bounded::default();
        let request = read(serde_json::json!({ "path": "state", "sandbox": sandbox }));
        let result = run(&bench, &request, &place(root.path()))
            .await
            .expect("check");
        assert_eq!(
            serde_json::to_value(&*bench.asked.lock().expect("asked")).expect("json"),
            serde_json::json!([sandbox])
        );
        assert_eq!(result["boundary"], boundary, "sandbox={sandbox}");
        let written = std::fs::read_to_string(folder.join("interface.json")).expect("written");
        assert_eq!(
            written, wanted,
            "sandbox={sandbox}: the bytes of interface.json"
        );
        assert!(!written.contains("boundary") && !written.contains("jail"));
    }
}

#[tokio::test]
async fn a_changed_file_is_written_again() {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("stock", root.path());
    std::fs::write(folder.join("interface.json"), "{}\n").expect("old");
    let result = run(&ReplayBench, &request("stock"), &place(root.path()))
        .await
        .expect("check");
    assert_eq!(result["changed"], true);
    let wanted = Fixture::new("stock")
        .text("interface.json")
        .expect("interface");
    assert_eq!(
        std::fs::read_to_string(folder.join("interface.json")).expect("written"),
        wanted
    );
    let left: Vec<String> = std::fs::read_dir(&folder)
        .expect("folder")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect();
    assert!(left.is_empty(), "no temp file stays: {left:?}");
}

/// The written `interface.json` of `state`, and the fixture's, by function id.
fn entries(text: &str) -> Vec<(String, Value)> {
    let interface: Value = serde_json::from_str(text).expect("interface.json");
    interface["functions"]
        .as_array()
        .expect("functions")
        .iter()
        .map(|entry| (entry["id"].as_str().expect("id").to_string(), entry.clone()))
        .collect()
}

#[tokio::test]
async fn an_error_makes_its_function_unknown_and_the_file_is_written() {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("state", root.path());
    std::fs::write(folder.join("interface.json"), "old\n").expect("old");
    let result = run(
        &Changed(untyped_write),
        &request("state"),
        &place(root.path()),
    )
    .await
    .expect("a result, not an error");
    let error = "state::set: write of the file /work/x.log: seen, no type on a line that ran";
    // The other ERRORs of the fixture: the code that the check did not read (see check.json).
    let mut errors = vec![Value::from(error)];
    errors.extend(
        Fixture::new("state").json::<Value>("check.json")["errors"]
            .as_array()
            .expect("errors")
            .iter()
            .filter(|e| !e.as_str().is_some_and(|e| e.starts_with("state::set:")))
            .cloned(),
    );
    assert_eq!(result["errors"], Value::Array(errors));
    assert_eq!(result["changed"], true);

    let wanted = entries(
        &Fixture::new("state")
            .text("interface.json")
            .expect("fixture"),
    );
    let written =
        entries(&std::fs::read_to_string(folder.join("interface.json")).expect("written"));
    assert_eq!(written.len(), wanted.len());
    for ((id, entry), (_, before)) in written.iter().zip(&wanted) {
        // The result has the functions of the list (no observer).
        let graded = result["functions"]
            .as_array()
            .expect("functions")
            .iter()
            .find(|f| f["id"] == id.as_str())
            .map(|f| f["grade"].clone());
        if id != "state::set" {
            assert_eq!(entry, before, "{id}: no change");
            if let Some(grade) = graded {
                assert_eq!(grade, before["grade"], "{id}");
            }
            continue;
        }
        // The function keeps its known items, and not the untyped one.
        assert_eq!(entry["grade"], "unknown");
        assert_eq!(graded, Some("unknown".into()));
        assert_eq!(entry["errors"], serde_json::json!([error]));
        assert_eq!(entry["effects"], before["effects"]);
    }
    // The keys in the order of the file: `errors` after `grade`.
    let text = std::fs::read_to_string(folder.join("interface.json")).expect("written");
    let interface: Json = serde_json::from_str(&text).expect("JSON");
    let set = interface
        .get("functions")
        .and_then(Json::as_array)
        .expect("functions")
        .iter()
        .filter_map(Json::as_obj)
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some("state::set"))
        .expect("state::set");
    let keys: Vec<&str> = set.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "id",
            "description",
            "request",
            "response",
            "grade",
            "errors",
            "laws",
            "effects"
        ]
    );
}

/// A call that the seal never opens is a warning of the result. It changes no byte of
/// `interface.json`: the run record makes no item for an engine function.
#[tokio::test]
async fn an_engine_call_that_the_seal_never_opens_is_a_warning() {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("state", root.path());
    let result = run(
        &Changed(closed_engine_calls),
        &request("state"),
        &place(root.path()),
    )
    .await
    .expect("a result");
    let check: Value = Fixture::new("state").json("check.json");
    let mut wanted: Vec<Value> = check["warnings"].as_array().expect("warnings").clone();
    wanted.extend([
        "state (outside a function) calls configuration::register: a sealed worker cannot call it (FORBIDDEN at run time).".into(),
        "state::get calls configuration::get with the id `secrets`: a sealed worker can call it only with its own configuration id `state` (FORBIDDEN at run time).".into(),
    ]);
    assert_eq!(result["warnings"], Value::Array(wanted));
    // The warnings add no ERROR: the ERRORs of the fixture stay.
    assert_eq!(result["errors"], check["errors"]);
    let written = std::fs::read_to_string(folder.join("interface.json")).expect("written");
    let golden = Fixture::new("state")
        .text("interface.json")
        .expect("fixture");
    assert_eq!(written, golden, "the bytes of interface.json");
}

/// The engine refused `function_id` to `stock::refill`.
fn refused_call(observed: &mut Observed, function_id: &str) {
    let refused = serde_json::json!({
        "action": "call",
        "worker": "stock",
        "function_id": function_id,
        "caller_function_id": "stock::refill",
        "during": "stock::refill",
    });
    observed
        .refusals
        .refused
        .push(serde_json::from_value(refused).expect("a refusal"));
}

/// The grade of each function in the file and in the result, and the result.
async fn graded(change: fn(&mut Observed)) -> (Vec<(String, String)>, Value) {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("stock", root.path());
    let result = run(&Changed(change), &request("stock"), &place(root.path()))
        .await
        .expect("a result");
    let written =
        entries(&std::fs::read_to_string(folder.join("interface.json")).expect("written"));
    let grades = written
        .into_iter()
        .map(|(id, entry)| (id, entry["grade"].as_str().expect("a grade").to_string()))
        .collect();
    (grades, result)
}

/// A call that the check closes keeps its function from `confirmed`, and is a warning.
#[tokio::test]
async fn a_refused_call_keeps_its_function_from_confirmed() {
    let (before, _) = graded(|_| {}).await;
    assert!(before.contains(&("stock::refill".into(), "confirmed".into())));
    let (after, result) = graded(|run| refused_call(run, "sandbox::exec")).await;
    let wanted: Vec<(String, String)> = before
        .into_iter()
        .map(|(id, grade)| match id.as_str() {
            "stock::refill" => (id, "declared".into()),
            _ => (id, grade),
        })
        .collect();
    assert_eq!(after, wanted);
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("stock::refill calls sandbox::exec"),
        "{warnings}"
    );
    assert_eq!(result["errors"], serde_json::json!([]));
}

/// `stock::refill` calls `sandbox::exec` in each of its cases. The record has the call and its
/// refusal.
fn refused_and_recorded(observed: &mut Observed) {
    refused_call(observed, "sandbox::exec");
    observed.hosted.insert("sandbox::exec".into());
    for run in &mut observed.runs {
        if run.function == "stock::refill" {
            run.step.engine.push(EngineCall {
                function_id: "sandbox::exec".into(),
                namespace: "default".into(),
                caller_function: Some("stock::refill".into()),
                ..EngineCall::default()
            });
        }
    }
}

/// [`refused_and_recorded`], and the engine refused the call of the case too: the function is
/// private.
fn refused_in_a_refused_step(observed: &mut Observed) {
    refused_and_recorded(observed);
    let detail = serde_json::json!({ "private": true });
    observed.catalog.insert(
        "stock::refill".into(),
        serde_json::from_value(detail).expect("a detail"),
    );
    for run in &mut observed.runs {
        if run.function == "stock::refill" {
            (run.step.ok, run.step.refused) = (false, true);
        }
    }
}

/// One refused call has one warning, not the one of the seal too.
#[tokio::test]
async fn one_refused_call_has_one_result() {
    let grade = |grades: &[(String, String)], id: &str| {
        let found = grades.iter().find(|(function, _)| function == id);
        found.expect("the function").1.clone()
    };
    for change in [refused_and_recorded, refused_in_a_refused_step] {
        let (grades, result) = graded(change).await;
        let warnings = result["warnings"].as_array().expect("warnings");
        let about = warnings
            .iter()
            .filter(|text| text.as_str().is_some_and(|t| t.contains("sandbox::exec")))
            .count();
        assert_eq!(about, 1, "{warnings:?}");
        assert_eq!(grade(&grades, "stock::refill"), "declared");
    }
    // In the refused step, `stock::refill` did not run: the call is of any function.
    let (grades, _) = graded(refused_in_a_refused_step).await;
    assert!(
        grades.iter().all(|(_, grade)| grade != "confirmed"),
        "{grades:?}"
    );
}

/// A check of `stock`, and the row of each function in its report: the grade and the notes.
async fn rows(change: fn(&mut Observed)) -> (Checked, BTreeMap<String, (String, String)>) {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("stock", root.path());
    let checked = Changed(change)
        .check(&folder, None, SandboxChoice::Auto, &Progress::default())
        .await
        .expect("a check");
    let rows = report(&checked)
        .into_iter()
        .skip_while(|line| !line.starts_with("== the grade"))
        .skip(2)
        .take_while(|line| !line.is_empty())
        .map(|line| {
            let mut words = line.trim_start().splitn(2, ' ');
            let grade = words.next().expect("a grade").to_string();
            let rest = words.next().expect("a function").trim_start();
            let (id, notes) = rest.split_once(' ').unwrap_or((rest, ""));
            (id.to_string(), (grade, notes.trim_start().to_string()))
        })
        .collect();
    (checked, rows)
}

/// A warning on other code of the worker lowers a function: its row in the report says why, also
/// when its lines keep it at `declared` already. The reason is only in the row: the list and each
/// byte of `interface.json` but the grade are as with nothing refused.
#[tokio::test]
async fn the_row_of_a_function_says_why_a_warning_lowers_it() {
    const REFILL: &str = "stock::refill";
    /// Of no function: `ghost::run`, at the start and in a case.
    fn background(run: &mut Observed) {
        let mut call = to_nobody("ghost::run", "");
        call.caller_function = None;
        run.runs.last_mut().expect("a case").step.engine = vec![call.clone()];
        run.start.step.engine.push(call);
    }
    fn refused_to(run: &mut Observed, by: Option<&str>) {
        refused_call(run, "sandbox::exec");
        let refused = run.refusals.refused.last_mut().expect("a refusal");
        refused.caller_function_id = by.map(String::from);
    }
    fn failed(run: &mut Observed) {
        for run in &mut run.runs {
            if run.function == "stock::refill" {
                (run.step.ok, run.step.error) = (false, Some("no stock".into()));
            }
        }
    }
    let (quiet, before) = rows(|_| {}).await;
    let ids = Vec::from_iter(before.keys().map(String::as_str));
    let others = ["stock::on-reserved", "stock::reserve"];
    assert_eq!(ids, [others[0], REFILL, others[1]]);
    assert_eq!(before[REFILL], ("confirmed".into(), String::new()));
    for id in others {
        let (grade, notes) = &before[id];
        assert!(grade == "declared" && !notes.is_empty(), "{id}: {notes}");
        assert!(!notes.contains("at most declared"), "{notes}");
    }

    let of_ghost = "`stock` calls ghost::run in no function, and no worker of the run has it";
    let outside = "the engine refused sandbox::exec (used outside a function)";
    let itself = "the engine refused sandbox::exec (used by this function)";
    let by_other = "the engine refused sandbox::exec (used by stock::refill)";
    let private =
        "the engine refused each of its cases: a private function runs only in its own worker";
    // What happens in the run, the reason in the row of `stock::refill`, and the one in the others.
    type Case = (fn(&mut Observed), &'static str, Option<&'static str>);
    let cases: [Case; 5] = [
        (background, of_ghost, Some(of_ghost)),
        (|run| refused_to(run, None), outside, Some(outside)),
        (|run| refused_to(run, Some(REFILL)), itself, Some(by_other)),
        (|run| forbidden(run, true, |_| {}), private, None),
        (failed, "each of its cases failed: ", None),
    ];
    for (change, why, why_others) in cases {
        let (checked, after) = rows(change).await;
        let (grade, notes) = &after[REFILL];
        assert_eq!(grade, "declared", "{why}");
        let wanted = format!("at most declared: {why}");
        // The lines of a case that the engine refused are no lines of the function: they come first.
        assert!(notes.contains(&wanted), "{wanted}\n{notes}");
        assert!(notes.starts_with(&wanted) || why == private, "{notes}");
        for id in others {
            let (grade, notes) = &before[id];
            let more = why_others.map(|why| format!(" · at most declared: {why}"));
            let wanted = (grade.clone(), notes.clone() + &more.unwrap_or_default());
            assert_eq!(after[id], wanted, "{why}");
        }
        assert!(!checked.warnings.is_empty());

        // `stock::refill` is the only one that was `confirmed`. A `from` has the grade of a
        // function of another worker, deeper in the file.
        let grade = |grade: &str| format!("\n      \"grade\": \"{grade}\"");
        let file = quiet.interface_text();
        assert_eq!(file.matches(&grade("confirmed")).count(), 1, "{file}");
        let file = file.replace(&grade("confirmed"), &grade("declared"));
        // A private function has other bytes for that alone.
        if why != private {
            assert_eq!(checked.interface_text(), file, "{why}");
        }
        // The note of the list explains `not_seen` with "at most declared, ..".
        for text in [checked.interface_text(), checked.list_text()] {
            assert!(!text.contains("at most declared: "), "{text}");
            assert!(!text.contains(why), "{text}");
        }
    }
}

/// The items of a function in the written file.
async fn items_in_file(change: fn(&mut Observed), id: &str) -> Vec<Value> {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("stock", root.path());
    run(&Changed(change), &request("stock"), &place(root.path()))
        .await
        .expect("a result");
    let written =
        entries(&std::fs::read_to_string(folder.join("interface.json")).expect("written"));
    let (_, entry) = written
        .iter()
        .find(|(of, _)| of == id)
        .expect("the function");
    entry["effects"].as_array().expect("effects").clone()
}

/// The own `call` items (no `from`) that `change` adds to a function in the written file.
async fn added_calls(change: fn(&mut Observed), id: &str) -> Vec<String> {
    let calls = |items: Vec<Value>| -> Vec<String> {
        let own = |item: &&Value| item["kind"] == "call" && item["from"].is_null();
        let id = |item: &Value| item["function"].as_str().expect("an id").to_string();
        items.iter().filter(own).map(id).collect()
    };
    let before = calls(items_in_file(|_| {}, id).await);
    let mut after = calls(items_in_file(change, id).await);
    after.retain(|call| !before.contains(call));
    after
}

/// The engine calls of a step: `function_id`, which nobody has.
fn to_nobody(function_id: &str, by: &str) -> EngineCall {
    EngineCall {
        function_id: function_id.into(),
        namespace: "default".into(),
        caller_function: Some(by.into()),
        nobody: true,
        ..EngineCall::default()
    }
}

/// Each call that the target caused is an item of a function: to a function that nobody has,
/// to one that it had at its start and another worker has now, and after the last case.
#[tokio::test]
async fn a_call_in_the_record_is_never_silent() {
    let (reserve, refill) = ("stock::reserve", "stock::refill");
    let nobody = |run: &mut Observed| {
        run.runs[0].step.engine = vec![to_nobody("ghost::run", "stock::reserve")];
    };
    assert_eq!(added_calls(nobody, reserve).await, ["ghost::run"]);
    assert_eq!(added_calls(nobody, refill).await, [""; 0]);

    let own = |run: &mut Observed| run.runs[0].step.calls = vec!["stock::refill".into()];
    assert_eq!(added_calls(own, reserve).await, [""; 0]);
    // Another worker has it now. The call is an item, and no function has a grade: the file
    // cannot say of which of the two workers the call was.
    let given_away = |run: &mut Observed| {
        run.runs[0].step.calls = vec!["stock::refill".into()];
        run.runs[0].step.not_own = run.runs[0].step.calls.clone();
        run.registered
            .insert("stock::refill".into(), "audit".into());
        let taken = serde_json::json!({ "function_id": "stock::refill", "owner": "stock",
            "worker": "audit", "released": true });
        run.refusals
            .taken
            .push(serde_json::from_value(taken).expect("two owners"));
    };
    assert_eq!(added_calls(given_away, reserve).await, ["stock::refill"]);
    let (grades, result) = graded(given_away).await;
    assert!(
        grades.iter().all(|(_, grade)| grade == "unknown"),
        "{grades:?}"
    );
    let errors = result["errors"].as_array().expect("errors");
    let [error] = &errors[..] else {
        panic!("one ERROR: {errors:?}")
    };
    let error = error.as_str().expect("a text");
    for name in ["stock::refill", "`stock`", "`audit`"] {
        assert!(error.contains(name), "{error}");
    }

    let after_last = |run: &mut Observed| {
        run.after_last = Some(Step {
            calls: vec!["audit::record".into()],
            engine: vec![to_nobody("ghost::run", "stock::reserve")],
            ..Step::default()
        });
    };
    let last = added_calls(after_last, refill).await;
    assert_eq!(last, ["audit::record", "ghost::run"]);
    // The SDK names this one.
    assert_eq!(added_calls(after_last, reserve).await, ["ghost::run"]);
}

/// A loop of the worker calls a function that no worker of the run has: the case that runs then
/// tells nothing. No function gets the item, and none is `confirmed`.
#[tokio::test]
async fn a_call_of_the_background_to_nobody_is_of_no_function() {
    fn in_a_case(run: &mut Observed) {
        let mut call = to_nobody("ghost::run", "");
        call.caller_function = None;
        run.runs.last_mut().expect("a case").step.engine = vec![call];
    }
    fn also_at_the_start(run: &mut Observed) {
        in_a_case(run);
        let call = run.runs.last().expect("a case").step.engine[0].clone();
        run.start.step.engine.push(call);
    }
    let (before, _) = graded(|_| {}).await;
    let confirmed = ("stock::refill".to_string(), "confirmed".to_string());
    assert!(before.contains(&confirmed));

    // The function of the case can be the one: it has the item.
    let refill = "stock::refill";
    assert_eq!(added_calls(in_a_case, refill).await, ["ghost::run"]);

    assert_eq!(added_calls(also_at_the_start, refill).await, [""; 0]);
    let (after, result) = graded(also_at_the_start).await;
    assert!(
        after.iter().all(|(_, grade)| grade != "confirmed"),
        "{after:?}"
    );
    let warnings = result["warnings"].as_array().expect("warnings");
    let of_ghost = warnings.iter().filter_map(Value::as_str);
    let of_ghost: Vec<&str> = of_ghost
        .filter(|text| text.contains("ghost::run"))
        .collect();
    assert_eq!(of_ghost.len(), 1, "{warnings:?}");

    // Only in the step of a case that the engine refused, or also at the start: the same.
    let changes: [fn(&mut Observed); 2] = [
        |run| {
            forbidden(run, true, |_| {});
            in_a_case(run);
        },
        |run| {
            forbidden(run, true, |_| {});
            also_at_the_start(run);
        },
    ];
    for change in changes {
        let (after, result) = graded(change).await;
        assert!(
            after.iter().all(|(_, grade)| grade != "confirmed"),
            "{after:?}"
        );
        assert_eq!(texts(&result, "ghost::run"), of_ghost);
        assert_eq!(added_calls(change, refill).await, [""; 0]);
    }
}

/// Changes the steps of `stock::refill`, a private function here, whose call ends with
/// `FORBIDDEN`: `refused` by the engine, or the answer of the worker.
fn forbidden(run: &mut Observed, refused: bool, last: fn(&mut Step)) {
    let detail = serde_json::json!({ "private": true });
    let detail = serde_json::from_value(detail).expect("a detail");
    run.catalog.insert("stock::refill".into(), detail);
    for run in &mut run.runs {
        if run.function == "stock::refill" {
            run.step = Step {
                refused,
                snapshot: run.step.snapshot.take(),
                ..Step::default()
            };
        }
    }
    last(&mut run.runs.last_mut().expect("a case").step);
}

fn call_of_audit(step: &mut Step) {
    step.calls = vec!["audit::record".into()];
}

fn call_of_nobody(step: &mut Step) {
    let mut call = to_nobody("audit::record", "");
    call.caller_function = None;
    step.engine = vec![call];
}

async fn grade_of_refill(change: fn(&mut Observed)) -> (String, Value) {
    let (grades, result) = graded(change).await;
    let found = grades.into_iter().find(|(id, _)| id == "stock::refill");
    (found.expect("the function").1, result)
}

fn texts<'a>(result: &'a Value, part: &str) -> Vec<&'a str> {
    let warnings = result["warnings"].as_array().expect("warnings");
    let texts = warnings.iter().filter_map(Value::as_str);
    texts.filter(|text| text.contains(part)).collect()
}

/// The engine refused each case of the function: no case ran it, so it is not `confirmed`. What
/// the step has is of the start, in a warning, and the grade is the same with and without it: a
/// loop of the worker makes it by chance.
#[tokio::test]
async fn a_call_in_a_step_that_the_engine_refused_changes_no_grade() {
    let (quiet, result) = grade_of_refill(|run| forbidden(run, true, |_| {})).await;
    assert_eq!(quiet, "declared");
    let [warning] = texts(&result, "refused each case of")[..] else {
        panic!("one warning: {result}")
    };
    assert!(
        warning.contains("refused each case of stock::refill:"),
        "{warning}"
    );
    // The catalog has it as public by then.
    let (public, _) = grade_of_refill(|run| {
        forbidden(run, true, |_| {});
        let detail = serde_json::from_value(serde_json::json!({})).expect("a detail");
        run.catalog.insert("stock::refill".into(), detail);
    })
    .await;
    assert_eq!(public, quiet);
    // A worker got the first `steps` of its case. The branch for the error ran in the second one: when
    // the engine refused that, it did not run for the function.
    fn got(run: &mut Observed, steps: usize) {
        forbidden(run, true, |_| {});
        let runs = run.runs.iter_mut();
        let runs = runs.filter(|run| run.function == "stock::refill");
        for run in runs.take(steps) {
            (run.step.refused, run.step.ok) = (false, true);
        }
    }
    let one = grade_of_refill(|run| got(run, 1)).await;
    let both = grade_of_refill(|run| got(run, 2)).await;
    assert_eq!([&*one.0, &*both.0], ["declared", "confirmed"]);
    for (_, result) in [one, both] {
        assert!(
            texts(&result, "refused each case of").is_empty(),
            "{result}"
        );
    }
    let change = |run: &mut Observed| forbidden(run, true, call_of_audit);
    let (grade, result) = grade_of_refill(change).await;
    assert_eq!(grade, quiet);
    assert_eq!(result["errors"], serde_json::json!([]));
    let [warning] = texts(&result, "a call audit::record")[..] else {
        panic!("one warning: {result}")
    };
    assert!(
        warning.starts_with("stock::refill, case") && warning.contains("the engine refused"),
        "{warning}"
    );
    assert_eq!(added_calls(change, "stock::refill").await, [""; 0]);
}

/// The worker got the call and answered `FORBIDDEN`: the case ran, so what it did is an item of
/// the function, as in each other case.
#[tokio::test]
async fn a_forbidden_that_the_worker_answers_is_a_case_as_each_other() {
    let changes: [fn(&mut Observed); 2] = [
        |run| forbidden(run, false, call_of_audit),
        |run| forbidden(run, false, call_of_nobody),
    ];
    for change in changes {
        assert_eq!(
            added_calls(change, "stock::refill").await,
            ["audit::record"]
        );
        let (_, result) = grade_of_refill(change).await;
        assert!(
            texts(&result, "counts for the start").is_empty(),
            "{result}"
        );
    }
}

/// `compose::status` in a function: refused with no mock, so a warning and no item; an answer of
/// a mock is a call as each other.
#[tokio::test]
async fn a_call_of_the_compose_daemon_is_refused_or_mocked() {
    fn refused(run: &mut Observed) {
        refused_call(run, "compose::status");
        for run in &mut run.runs {
            if run.function == "stock::refill" {
                let call = to_nobody("compose::status", "stock::refill");
                run.step.engine = vec![call];
            }
        }
    }
    let (grades, result) = graded(refused).await;
    assert!(grades.contains(&("stock::refill".into(), "declared".into())));
    assert_eq!(result["errors"], serde_json::json!([]));
    assert_eq!(added_calls(refused, "stock::refill").await, [""; 0]);

    let mocked = |run: &mut Observed| {
        for run in &mut run.runs {
            if run.function == "stock::refill" {
                run.step.calls = vec!["compose::status".into()];
                run.step.not_own = run.step.calls.clone();
                run.step.mocked = run.step.calls.clone();
            }
        }
    };
    let (_, result) = graded(mocked).await;
    assert_eq!(result["errors"], serde_json::json!([]));
    let calls = added_calls(mocked, "stock::refill").await;
    assert_eq!(calls, ["compose::status"]);
}

/// A call that controls the check, and a caller that no worker of the run explains, are an
/// ERROR of each function.
#[tokio::test]
async fn a_call_that_controls_the_check_or_an_unknown_caller_leaves_no_grade() {
    for (change, named) in [
        (
            (|run| refused_call(run, "engine::calls::set")) as fn(&mut Observed),
            "engine::calls::set",
        ),
        (
            |run| {
                let stranger = serde_json::json!({ "worker": "ghost", "function_id": "a::b" });
                run.refusals
                    .strangers
                    .push(serde_json::from_value(stranger).expect("a stranger"));
            },
            "`ghost`",
        ),
    ] {
        let (grades, result) = graded(change).await;
        assert!(!grades.is_empty() && grades.iter().all(|(_, grade)| grade == "unknown"));
        let errors = result["errors"].as_array().expect("errors");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].as_str().is_some_and(|text| text.contains(named)));
    }
}

#[tokio::test]
async fn a_refused_client_makes_each_function_unknown() {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("stock", root.path());
    let result = run(&Changed(refused), &request("stock"), &place(root.path()))
        .await
        .expect("a result");
    let errors = result["errors"].as_array().expect("errors");
    assert_eq!(errors.len(), 1, "{errors:?}");
    let written =
        entries(&std::fs::read_to_string(folder.join("interface.json")).expect("written"));
    assert!(!written.is_empty());
    for (id, entry) in written {
        assert_eq!(entry["grade"], "unknown", "{id}");
        assert_eq!(entry["errors"], serde_json::json!(errors), "{id}");
    }
    for function in result["functions"].as_array().expect("functions") {
        assert_eq!(function["grade"], "unknown");
    }
}

#[tokio::test]
async fn errors_keep_their_codes() {
    let root = tempfile::tempdir().expect("root");
    copy("audit", root.path());
    let cases: [(Make, &str); 5] = [
        (
            || FxError::BuildFailed {
                message: "the build of `audit` failed".into(),
                log: Some("/t/logs/build-audit.log".into()),
                tail: "error".into(),
            },
            "FX_BUILD_FAILED",
        ),
        (|| FxError::NoSandbox("no KVM".into()), "FX_NO_SANDBOX"),
        (
            || FxError::WorkerNotUp {
                message: "not up".into(),
                tail: "panic".into(),
                refused: false,
            },
            "FX_WORKER_NOT_UP",
        ),
        (|| FxError::CoverageLost("lost".into()), "FX_COVERAGE_LOST"),
        (
            || FxError::EngineFailed {
                message: "the engine".into(),
                log: None,
            },
            "FX_ENGINE_FAILED",
        ),
    ];
    for (make, code) in cases {
        let error = run(&Failing(make), &request("audit"), &place(root.path()))
            .await
            .expect_err("an error");
        let iii_sdk::Error::Remote { code: sent, .. } = error.to_remote() else {
            panic!("a remote error");
        };
        assert_eq!(sent, code);
    }

    // The request itself.
    std::fs::create_dir_all(root.path().join("bare")).expect("bare");
    for (path, file) in [
        ("", None),
        ("./nothing", None),
        ("./bare", None),
        ("audit", Some("missing.yaml")),
    ] {
        let mut asked = request(path);
        asked.file = file.map(str::to_string);
        let error = run(&ReplayBench, &asked, &place(root.path()))
            .await
            .expect_err("a bad request");
        assert_eq!(error.code(), "FX_BAD_REQUEST", "{path} {file:?}: {error}");
    }
}

#[tokio::test]
async fn one_check_of_a_folder_at_a_time() {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("audit", root.path());
    copy("stock", root.path());
    let bench = Waiting::default();
    let first = {
        let (bench, place) = (bench.clone(), place(root.path()));
        tokio::spawn(async move { run(&bench, &request("audit"), &place).await })
    };
    bench.entered().await;

    // The same folder by another path.
    let other = folder.display().to_string();
    let busy = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run(&bench, &request(&other), &place(root.path())),
    )
    .await
    .expect("refused at once, not run")
    .expect_err("busy");
    assert_eq!(busy.code(), "FX_BUSY");

    // Another folder runs.
    let second = {
        let (bench, place) = (bench.clone(), place(root.path()));
        tokio::spawn(async move { run(&bench, &request("stock"), &place).await })
    };
    bench.entered().await;
    bench.go(2);
    let first = first.await.expect("first").expect_err("released");
    let second = second.await.expect("second").expect_err("released");
    assert_eq!(
        (first.code(), second.code()),
        ("FX_BAD_REQUEST", "FX_BAD_REQUEST")
    );

    // Free again.
    let bench = Waiting::default();
    bench.go(1);
    let again = run(&bench, &request("audit"), &place(root.path()))
        .await
        .expect_err("released");
    assert_eq!(again.code(), "FX_BAD_REQUEST");
}

#[tokio::test]
async fn a_relative_path_starts_at_the_folder_of_the_compose_file() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    let elsewhere = root.path().join("elsewhere");
    let in_project = copy("audit", &project);
    let in_working = copy("audit", &elsewhere);
    let compose = project.join("worker-compose.yaml");
    std::fs::write(&compose, "workers: {}\n").expect("compose");
    let bench = Waiting::default();
    bench.go(3);

    // The daemon's compose file.
    let daemon = Place {
        compose: Some(compose.clone()),
        working: elsewhere.clone(),
    };
    let _ = run(&bench, &request("audit"), &daemon).await;
    // No compose file: the working folder.
    let _ = run(&bench, &request("./audit"), &place(&elsewhere)).await;
    // A compose file of the request, relative to the working folder.
    let mut asked = request("audit");
    asked.file = Some("../project/worker-compose.yaml".into());
    let _ = run(&bench, &asked, &place(&elsewhere)).await;

    let canonical = |path: &Path| path.canonicalize().expect("canonical");
    let seen: Vec<Asked> = bench.seen.lock().expect("seen").clone();
    assert_eq!(
        seen,
        vec![
            (canonical(&in_project), Some(canonical(&compose))),
            (canonical(&in_working), None),
            (canonical(&in_project), Some(canonical(&compose))),
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_relative_path_starts_at_the_folder_of_the_file_a_link_names() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    let links = root.path().join("links");
    let in_project = copy("audit", &project);
    // A folder of the same name beside the link, which is not the worker of the file.
    copy("audit", &links);
    let compose = project.join("worker-compose.yaml");
    std::fs::write(&compose, "workers: {}\n").expect("compose");
    let link = links.join("compose.yaml");
    std::os::unix::fs::symlink(&compose, &link).expect("link");
    let bench = Waiting::default();
    bench.go(2);

    let mut asked = request("./audit");
    asked.file = Some(link.to_string_lossy().into_owned());
    let _ = run(&bench, &asked, &place(root.path())).await;
    // The daemon's compose file, as a link.
    let daemon = Place {
        compose: Some(link.clone()),
        working: root.path().to_path_buf(),
    };
    let _ = run(&bench, &request("./audit"), &daemon).await;

    let canonical = |path: &Path| path.canonicalize().expect("canonical");
    let seen: Vec<Asked> = bench.seen.lock().expect("seen").clone();
    let expected = (canonical(&in_project), Some(canonical(&compose)));
    assert_eq!(seen, vec![expected.clone(), expected]);
}

// ---------------------------------------------------------------------------
// verify=true
// ---------------------------------------------------------------------------

/// The SHA-256 of the golden `interface.json` of `state`: no test changes it.
const STATE_GOLDEN: &str = "55f687325a5611f4099674cf87f859ba8873b3eecb1f2a89dc5e970053837a65";

/// A bench that must not run: a relinked check runs no case and starts no VM.
struct NoRun;

impl Bench for NoRun {
    fn check(
        &self,
        folder: &Path,
        _compose: Option<&Path>,
        _sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        let folder = folder.to_path_buf();
        async move { ran(&folder) }
    }
}

fn ran(folder: &Path) -> Result<Checked, FxError> {
    panic!(
        "the bench ran for {}: a relink runs no VM",
        folder.display()
    )
}

fn verify(path: &str) -> CheckRequest {
    CheckRequest {
        verify: true,
        ..request(path)
    }
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// The `state` fixture with the golden `interface.json` (or `text`), and
/// `manifest` as its `iii.worker.yaml`.
fn state_with(root: &Path, text: &str, manifest: &str) -> PathBuf {
    let folder = copy("state", root);
    std::fs::write(folder.join("iii.worker.yaml"), manifest).expect("manifest");
    std::fs::write(folder.join("interface.json"), text).expect("interface");
    folder
}

fn golden() -> String {
    let text = Fixture::new("state")
        .text("interface.json")
        .expect("the golden file");
    assert_eq!(sha256(text.as_bytes()), STATE_GOLDEN, "the golden file");
    text
}

/// The golden file with one byte changed: the first `"declared"` grade is
/// `"Declared"`. Returns the text, the line before and the line after.
fn one_byte_edited() -> (String, String, String) {
    let text = golden();
    let line = text
        .lines()
        .find(|line| line.contains("\"declared\""))
        .expect("a declared grade")
        .to_string();
    let edited = line.replacen("\"declared\"", "\"Declared\"", 1);
    let at = text.find(&line).expect("the line");
    let mut out = text.clone();
    out.replace_range(at..at + line.len(), &edited);
    assert_eq!(out.len(), text.len());
    (out, edited, line)
}

#[tokio::test]
async fn verify_of_the_same_bytes_passes_and_writes_nothing() {
    let root = tempfile::tempdir().expect("root");
    let folder = state_with(root.path(), &golden(), "name: state\n");
    let result = run(&ReplayBench, &verify("state"), &place(root.path()))
        .await
        .expect("the same bytes pass");
    assert_eq!(result["stale"], false);
    assert_eq!(result["diff"], Value::Null);
    assert_eq!(result["changed"], false);
    // The fixture folder has no source: its `source` is not the folder's, and the cases ran.
    assert_eq!(result["relinked"], false);
    assert_eq!(
        result["errors"],
        Fixture::new("state").json::<Value>("check.json")["errors"]
    );
    let after = std::fs::read(folder.join("interface.json")).expect("the file");
    assert_eq!(sha256(&after), STATE_GOLDEN);
}

#[tokio::test]
async fn verify_of_one_edited_byte_is_fx_stale_with_the_diff() {
    let root = tempfile::tempdir().expect("root");
    let (edited, before, after) = one_byte_edited();
    let folder = state_with(root.path(), &edited, "name: state\n");
    let error = run(&ReplayBench, &verify("state"), &place(root.path()))
        .await
        .expect_err("a stale file");
    assert_eq!(error.code(), "FX_STALE");
    let message = error.to_string();
    let file = folder
        .canonicalize()
        .expect("canonical")
        .join("interface.json");
    assert!(
        message.starts_with(&format!(
            "{} is not what the check makes (fx.stale: refuse).",
            file.display()
        )),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "--- {0} (the file)\n+++ {0} (the check)\n@@ ",
            file.display()
        )),
        "{message}"
    );
    assert!(
        message.contains(&format!("\n-{before}\n+{after}\n")),
        "{message}"
    );
    // One line differs: one `-` line and one `+` line after the header.
    let changed = message
        .lines()
        .filter(|line| {
            (line.starts_with('-') && !line.starts_with("---"))
                || (line.starts_with('+') && !line.starts_with("+++"))
        })
        .count();
    assert_eq!(changed, 2, "{message}");
    assert_eq!(
        std::fs::read_to_string(folder.join("interface.json")).expect("the file"),
        edited,
        "verify writes nothing"
    );
}

#[tokio::test]
async fn verify_with_stale_warn_passes_with_the_diff_and_a_warning() {
    let root = tempfile::tempdir().expect("root");
    let (edited, before, after) = one_byte_edited();
    let folder = state_with(root.path(), &edited, "name: state\nfx:\n  stale: warn\n");
    let result = run(&ReplayBench, &verify("state"), &place(root.path()))
        .await
        .expect("warn passes");
    assert_eq!(result["stale"], true);
    assert_eq!(result["changed"], false);
    let diff = result["diff"].as_str().expect("a diff");
    assert!(diff.contains(&format!("\n-{before}\n+{after}\n")), "{diff}");
    let warnings = result["warnings"].as_array().expect("warnings");
    let warned: Vec<&str> = warnings
        .iter()
        .filter_map(Value::as_str)
        .filter(|w| w.contains("fx.stale: warn"))
        .collect();
    assert_eq!(warned.len(), 1, "{warnings:?}");
    assert_eq!(
        std::fs::read_to_string(folder.join("interface.json")).expect("the file"),
        edited
    );
}

#[tokio::test]
async fn verify_with_stale_ignore_does_not_compare() {
    let root = tempfile::tempdir().expect("root");
    let (edited, _, _) = one_byte_edited();
    let folder = state_with(root.path(), &edited, "name: state\nfx:\n  stale: ignore\n");
    let result = run(&ReplayBench, &verify("state"), &place(root.path()))
        .await
        .expect("ignore passes");
    assert_eq!(result["stale"], false);
    assert_eq!(result["diff"], Value::Null);
    assert!(
        !result["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .any(|w| w.as_str().is_some_and(|w| w.contains("fx.stale"))),
        "{}",
        result["warnings"]
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("interface.json")).expect("the file"),
        edited
    );
}

#[tokio::test]
async fn verify_with_no_file_is_stale_and_writes_none() {
    let root = tempfile::tempdir().expect("root");
    let folder = copy("stock", root.path());
    let error = run(&ReplayBench, &verify("stock"), &place(root.path()))
        .await
        .expect_err("no file is a stale file");
    assert_eq!(error.code(), "FX_STALE");
    assert!(error.to_string().contains("\n+{\n"), "{error}");
    assert!(
        !folder.join("interface.json").exists(),
        "verify writes nothing"
    );
}

#[tokio::test]
async fn an_unknown_value_of_fx_stale_is_refused() {
    let root = tempfile::tempdir().expect("root");
    state_with(root.path(), &golden(), "name: state\nfx:\n  stale: never\n");
    let error = run(&ReplayBench, &verify("state"), &place(root.path()))
        .await
        .expect_err("refused");
    assert_eq!(error.code(), "FX_BAD_REQUEST");
    assert!(
        error
            .to_string()
            .contains("is `never`: it takes `refuse`, `warn` or `ignore`."),
        "{error}"
    );
}

/// The check of a request, up to the sandbox: no guest gets a line that boots a VM.
#[tokio::test]
async fn a_request_with_a_vm_line_that_it_cannot_read_stops_before_the_sandbox() {
    let root = tempfile::tempdir().expect("root");
    for worker in ["caller", "math"] {
        let folder = root.path().join(worker);
        std::fs::create_dir_all(&folder).expect("folder");
        let manifest = "language: python\nscripts: {start: python worker.py}\n";
        std::fs::write(folder.join("iii.worker.yaml"), manifest).expect("manifest");
        std::fs::write(folder.join("cases.json"), "{\"cases\": []}").expect("cases");
    }
    let file = root.path().join("worker-compose.yaml");
    let compose = |line: &str| {
        let text = format!(
            "containers:\n  caller:\n    worker: path://./caller\n    start_after: [math]\n    \
             scripts: {{run: iii call sandbox::start worker=caller}}\n  math:\n    \
             worker: path://./math\n    scripts: {{run: \"{line}\"}}\n"
        );
        std::fs::write(&file, text).expect("compose");
        target::load_compose(&file).expect("a compose file")
    };

    let read = compose("iii call sandbox::start worker=math 'command=python dev.py'");
    let read = target::read_target("caller", root.path(), Some(&read)).expect("caller");
    let starts: Vec<&str> = read
        .members
        .iter()
        .map(|member| match &member.run {
            target::Run::Source { start, .. } => start.as_str(),
            run => panic!("{}: {run:?}", member.name),
        })
        .collect();
    assert_eq!(starts, ["python dev.py", "python worker.py"]);

    compose("iii call sandbox::start worker=math mounts=[]");
    let mut asked = request("caller");
    asked.file = Some(file.to_string_lossy().into_owned());
    let error = run(&LiveBench::default(), &asked, &place(root.path()))
        .await
        .expect_err("refused");
    assert_eq!(error.code(), "FX_BAD_REQUEST");
    let error = error.to_string();
    assert!(
        error.contains("`scripts.run` of `math`") && error.contains("it has the argument `mounts`"),
        "{error}"
    );
}

// ---- the relink: `source` and `build` are the folder now

/// The workers that `orders` calls, with the `interface.json` of each in the
/// fixture of `orders`.
fn callees() -> indexmap::IndexMap<String, Obj> {
    Fixture::new("orders").interfaces()
}

fn text_of(interface: &Obj) -> String {
    iii_compose::fx::json::to_json(&Json::Object(interface.clone())) + "\n"
}

/// A project: `orders` (a TypeScript worker with no code) and a `path://`
/// folder for each worker it calls, with its `interface.json`. The file of
/// `orders` is the fixture's, with the `source` of its folder now: the
/// source and the build are equal, and a check relinks it. Returns the
/// compose file, the folder of `orders` and its file.
fn relink_project(root: &Path, fx: &str) -> (PathBuf, PathBuf, String) {
    let mut compose = String::from("containers:\n  orders:\n    worker: path://./orders\n");
    for (name, interface) in callees() {
        let folder = root.join(&name);
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("iii.worker.yaml"), format!("name: {name}\n")).expect("yaml");
        std::fs::write(folder.join("interface.json"), text_of(&interface)).expect("interface");
        compose.push_str(&format!("  {name}:\n    worker: path://./{name}\n"));
    }
    let file = root.join("worker-compose.yaml");
    std::fs::write(&file, compose).expect("compose");
    let orders = root.join("orders");
    std::fs::create_dir_all(&orders).expect("orders");
    std::fs::write(
        orders.join("iii.worker.yaml"),
        format!("name: orders\nlanguage: typescript\nscripts:\n  start: node index.js\n{fx}"),
    )
    .expect("manifest");
    std::fs::write(orders.join("cases.json"), "{\"cases\": []}\n").expect("cases");
    let orders = orders.canonicalize().expect("canonical");
    let (source, _) = iii_compose::fx::source::source_of(&orders).expect("the source");
    let mut interface: Obj = Fixture::new("orders").json("interface.json");
    interface.insert("source".into(), Json::Object(source));
    let text = text_of(&interface);
    std::fs::write(orders.join("interface.json"), &text).expect("the file");
    (file, orders, text)
}

fn project_place(compose: &Path) -> Place {
    Place {
        compose: Some(compose.to_path_buf()),
        working: compose.parent().expect("a folder").to_path_buf(),
    }
}

/// A relink starts no worker, so it needs no start command and no line that boots a VM.
#[tokio::test]
async fn a_relink_needs_no_start_command() {
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "");
    let plain = std::fs::read_to_string(&compose).expect("compose");
    for (worker, after, line) in [
        ("orders", "", "iii call sandbox::start worker=orders"),
        (
            "orders",
            "",
            "iii call sandbox::start worker=orders mounts=[]",
        ),
        ("orders", "", "exec iii call sandbox::start worker=orders"),
        (
            "notes",
            "orders",
            "iii call sandbox::start worker=notes mounts=[]",
        ),
        // `notes` and `stock` have no start command.
        ("notes", "orders", "iii call sandbox::start worker=notes"),
        ("orders", "stock", "iii call sandbox::start worker=orders"),
    ] {
        let entry = format!("    worker: path://./{worker}\n");
        let more = format!("{entry}    start_after: [{after}]\n    scripts: {{run: \"{line}\"}}\n");
        assert_eq!(plain.matches(&entry).count(), 1);
        std::fs::write(&compose, plain.replace(&entry, &more)).expect("compose");
        let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
            .await
            .unwrap_or_else(|error| panic!("{line}: {error}"));
        assert_eq!(result["relinked"], true, "{line}: {result}");
        assert_eq!(result["stale"], false, "{line}: {result}");
        let now = std::fs::read_to_string(orders.join("interface.json")).expect("the file");
        assert_eq!(now, text, "{line}");
    }
}

/// `notes::save` is `declared` in the file of `notes` now.
fn notes_save_declared(root: &Path) {
    let file = root.join("notes/interface.json");
    let mut interface: Obj =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("notes")).expect("JSON");
    let Some(Json::Array(functions)) = interface.get_mut("functions") else {
        panic!("functions");
    };
    let save = functions
        .iter_mut()
        .filter_map(|entry| match entry {
            Json::Object(entry) => Some(entry),
            _ => None,
        })
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some("notes::save"))
        .expect("notes::save");
    assert_eq!(save.get("grade").and_then(Json::as_str), Some("confirmed"));
    save.insert("grade".into(), "declared".into());
    std::fs::write(&file, text_of(&interface)).expect("notes");
}

#[tokio::test]
async fn equal_source_and_build_relink_with_no_run() {
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "");
    let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect("relinked");
    assert_eq!(result["relinked"], true);
    assert_eq!(result["stale"], false, "{}", result["diff"]);
    assert_eq!(result["list"], Value::Null);
    assert_eq!(result["boundary"], Value::Null, "no worker ran");
    assert_eq!(result["coverage"], Value::Null);
    let interface: Value = serde_json::from_str(&text).expect("JSON");
    let functions = result["functions"].as_array().expect("functions");
    let entries = interface["functions"].as_array().expect("entries");
    assert_eq!(functions.len(), entries.len());
    for (function, entry) in functions.iter().zip(entries) {
        assert_eq!(function["id"], entry["id"]);
        assert_eq!(function["grade"], entry["grade"], "{}", entry["id"]);
        assert_eq!(function["cases"], 0);
    }
    assert_eq!(
        std::fs::read_to_string(orders.join("interface.json")).expect("file"),
        text
    );
}

#[tokio::test]
async fn a_called_file_that_changed_changes_only_the_from_items() {
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "fx:\n  stale: warn\n");
    notes_save_declared(root.path());
    let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect("warn passes");
    assert_eq!(result["relinked"], true);
    assert_eq!(result["stale"], true);
    let diff = result["diff"].as_str().expect("a diff");
    let changed: Vec<&str> = diff
        .lines()
        .filter(|line| {
            (line.starts_with('-') && !line.starts_with("---"))
                || (line.starts_with('+') && !line.starts_with("+++"))
        })
        .collect();
    assert!(!changed.is_empty(), "{diff}");
    for line in &changed {
        let grade = line[1..].trim();
        assert!(
            grade == "\"grade\": \"confirmed\"" || grade == "\"grade\": \"declared\"",
            "only the grade of a `from` item changes: {line}\n{diff}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(orders.join("interface.json")).expect("file"),
        text,
        "verify writes nothing"
    );

    // The same with `fx.stale` at its default: FX_STALE, and no run either.
    let root = tempfile::tempdir().expect("root");
    let (compose, _, _) = relink_project(root.path(), "");
    notes_save_declared(root.path());
    let error = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect_err("stale");
    assert_eq!(error.code(), "FX_STALE");
}

/// `notes/interface.json` with its first entry a second time.
fn notes_twice(root: &Path) -> String {
    let file = root.join("notes/interface.json");
    let mut interface: Obj =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("notes")).expect("JSON");
    let Some(Json::Array(functions)) = interface.get_mut("functions") else {
        panic!("functions");
    };
    functions.push(functions[0].clone());
    text_of(&interface)
}

async fn assert_runs_the_cases(compose: &Path) {
    let error = run(
        &Failing(|| FxError::bad("the bench ran")),
        &verify("./orders"),
        &project_place(compose),
    )
    .await
    .expect_err("the bench ran");
    assert_eq!(error.to_string(), "the bench ran");
}

#[tokio::test]
async fn a_called_file_that_does_not_read_runs_the_cases() {
    for text in [None, Some("{ not json")] {
        let root = tempfile::tempdir().expect("root");
        let (compose, _, _) = relink_project(root.path(), "");
        let text = text.map_or_else(|| notes_twice(root.path()), str::to_string);
        std::fs::write(root.path().join("notes/interface.json"), text).expect("notes");
        assert_runs_the_cases(&compose).await;
    }
}

/// The file that does not read can name the same functions: the other one is
/// not their only owner.
#[tokio::test]
async fn a_second_owner_that_does_not_read_runs_the_cases() {
    let root = tempfile::tempdir().expect("root");
    let (compose, _, _) = relink_project(root.path(), "");
    let other = root.path().join("other");
    std::fs::create_dir_all(&other).expect("folder");
    std::fs::write(other.join("iii.worker.yaml"), "name: other\n").expect("yaml");
    std::fs::write(other.join("interface.json"), notes_twice(root.path())).expect("other");
    let mut text = std::fs::read_to_string(&compose).expect("compose");
    text.push_str("  other:\n    worker: path://./other\n");
    std::fs::write(&compose, text).expect("compose");
    assert_runs_the_cases(&compose).await;
}

/// A file of a test version has `grade` for `evidence`. The check writes such a file again, and
/// does not copy the old name from the file of another worker.
#[tokio::test]
async fn a_file_with_the_old_name_of_evidence_runs_the_cases() {
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "");
    let old = |text: &str| {
        let old = text.replace("\"evidence\": ", "\"grade\": ");
        assert_ne!(old, text);
        old
    };
    let notes = root.path().join("notes/interface.json");
    let called = std::fs::read_to_string(&notes).expect("notes");
    std::fs::write(&notes, old(&called)).expect("notes");
    let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect("relinked");
    assert_eq!(result["stale"], false, "{}", result["diff"]);

    std::fs::write(orders.join("interface.json"), old(&text)).expect("the file");
    assert_runs_the_cases(&compose).await;
}

#[tokio::test]
async fn full_runs_the_cases_with_equal_source_and_build() {
    let root = tempfile::tempdir().expect("root");
    let (compose, _, _) = relink_project(root.path(), "");
    let mut asked = verify("./orders");
    asked.full = true;
    let error = run(
        &Failing(|| FxError::bad("the bench ran")),
        &asked,
        &project_place(&compose),
    )
    .await
    .expect_err("the bench ran");
    assert_eq!(error.to_string(), "the bench ran");

    // A changed source: the cases run.
    std::fs::write(root.path().join("orders/index.ts"), "export {}\n").expect("code");
    let error = run(
        &Failing(|| FxError::bad("the bench ran")),
        &verify("./orders"),
        &project_place(&compose),
    )
    .await
    .expect_err("the bench ran");
    assert_eq!(error.to_string(), "the bench ran");
}

#[test]
fn the_relink_of_a_file_with_the_same_called_files_is_the_file() {
    let orders: Obj = Fixture::new("orders").json("interface.json");
    let (relinked, warnings) =
        iii_compose::fx::list::relink(&orders, &callees(), false).expect("relinked");
    assert_eq!(text_of(&relinked), text_of(&orders));
    assert!(warnings.is_empty(), "{warnings:?}");

    // `state` calls functions that the engine hosts: no file has them, and
    // the file has no `from` item of them.
    let text = golden();
    let state: Obj = serde_json::from_str(&text).expect("JSON");
    let (relinked, _) =
        iii_compose::fx::list::relink(&state, &indexmap::IndexMap::new(), false).expect("relinked");
    assert_eq!(text_of(&relinked), text);
}

#[test]
fn the_relink_changes_only_the_from_items() {
    let root = tempfile::tempdir().expect("root");
    let orders: Obj = Fixture::new("orders").json("interface.json");
    let mut files = callees();
    let notes = root.path().join("notes/interface.json");
    std::fs::create_dir_all(notes.parent().expect("folder")).expect("folder");
    std::fs::write(&notes, text_of(&files["notes"])).expect("notes");
    notes_save_declared(root.path());
    files.insert(
        "notes".into(),
        serde_json::from_str(&std::fs::read_to_string(&notes).expect("notes")).expect("JSON"),
    );
    let (relinked, _) = iii_compose::fx::list::relink(&orders, &files, false).expect("relinked");
    let entries = |interface: &Obj| -> Vec<Obj> {
        interface
            .get("functions")
            .and_then(Json::as_array)
            .expect("functions")
            .iter()
            .filter_map(Json::as_obj)
            .cloned()
            .collect()
    };
    let mut from_save = 0;
    for (before, after) in entries(&orders).iter().zip(entries(&relinked)) {
        let rest = |entry: &Obj| -> Obj {
            entry
                .iter()
                .filter(|(key, _)| *key != "effects")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        assert_eq!(rest(before), rest(&after));
        let items = |entry: &Obj| -> Vec<Obj> {
            entry
                .get("effects")
                .and_then(Json::as_array)
                .expect("effects")
                .iter()
                .filter_map(Json::as_obj)
                .cloned()
                .collect()
        };
        let (old, new) = (items(before), items(&after));
        assert_eq!(old.len(), new.len());
        for (old, new) in old.iter().zip(&new) {
            let from = |item: &Obj| -> Option<String> {
                item.get("from")?
                    .get("function")?
                    .as_str()
                    .map(str::to_string)
            };
            if from(old).as_deref() == Some("notes::save") {
                from_save += 1;
                let grade = new.get("from").and_then(|f| f.get("grade"));
                assert_eq!(grade.and_then(Json::as_str), Some("declared"));
                let strip = |item: &Obj| -> Obj {
                    item.iter()
                        .filter(|(key, _)| *key != "from")
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                };
                assert_eq!(strip(old), strip(new));
            } else {
                assert_eq!(old, new, "an item that is not of notes::save");
            }
        }
    }
    assert!(from_save > 0, "orders calls notes::save");
}

/// The grade of `id` in `interface`.
fn grade_of<'a>(interface: &'a mut Obj, id: &str) -> &'a mut Json {
    let Some(Json::Array(functions)) = interface.get_mut("functions") else {
        panic!("functions");
    };
    functions
        .iter_mut()
        .filter_map(|entry| match entry {
            Json::Object(entry) => Some(entry),
            _ => None,
        })
        .find(|entry| entry.get("id").and_then(Json::as_str) == Some(id))
        .and_then(|entry| entry.get_mut("grade"))
        .expect("the grade")
}

/// The file of `orders` as an older iii wrote it: `confirmed` for each
/// function with an effect on the table of `pg.orders.internal`.
fn an_older_file(interface: &Obj) -> Obj {
    let mut old = interface.clone();
    for id in ["orders::get", "orders::fulfil"] {
        let grade = grade_of(&mut old, id);
        assert_eq!(grade.as_str(), Some("declared"), "{id}");
        *grade = "confirmed".into();
    }
    old
}

/// The relink gives a table no grade that a run would not give: an old
/// `confirmed` is not the way to `enforced`.
#[test]
fn the_relink_lowers_an_old_confirmed_of_a_table() {
    let orders: Obj = Fixture::new("orders").json("interface.json");
    let old = an_older_file(&orders);
    let (relinked, _) = iii_compose::fx::list::relink(&old, &callees(), false).expect("relinked");
    assert_eq!(text_of(&relinked), text_of(&orders));

    // It lowers only: `unknown` stays.
    let mut unknown = orders;
    *grade_of(&mut unknown, "orders::get") = "unknown".into();
    let (mut relinked, _) =
        iii_compose::fx::list::relink(&unknown, &callees(), false).expect("relinked");
    assert_eq!(
        grade_of(&mut relinked, "orders::get").as_str(),
        Some("unknown")
    );
}

#[tokio::test]
async fn verify_refuses_an_old_confirmed_of_a_table_with_no_run() {
    let older = |orders: &Path, text: &str| {
        let interface: Obj = serde_json::from_str(text).expect("JSON");
        let old = text_of(&an_older_file(&interface));
        std::fs::write(orders.join("interface.json"), old).expect("the file");
    };
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "");
    older(&orders, &text);
    let error = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect_err("stale");
    assert_eq!(error.code(), "FX_STALE");

    // The result has the grade and its reason, as the result of a run.
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "fx:\n  stale: warn\n");
    older(&orders, &text);
    let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect("warn passes");
    assert_eq!(result["relinked"], true);
    assert_eq!(result["stale"], true);
    let functions = result["functions"].as_array().expect("functions");
    let get = functions
        .iter()
        .find(|function| function["id"] == "orders::get")
        .expect("orders::get");
    assert_eq!(get["grade"], "declared");
    assert_eq!(
        get["not_seen"],
        serde_json::json!(["its table orders is on pg.orders.internal:5432: \
             the check cannot see if the function reads or writes there. For Postgres, add a \
             `postgres` entry to `fixtures` in cases.json"])
    );
}

/// A file that a run puts in the VM shows no table: the result says what the cases did not show.
#[tokio::test]
async fn verify_does_not_take_a_placed_file_for_a_database() {
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "");
    std::fs::write(orders.join("orders.txt"), "1").expect("a file");
    std::fs::write(
        orders.join("cases.json"),
        r#"{"cases": [], "files": {"/data/orders.txt": "orders.txt"}}"#,
    )
    .expect("cases");
    let (source, _) = iii_compose::fx::source::source_of(&orders).expect("the source");
    assert!(source.contains_key("orders.txt"));
    let mut interface: Obj = serde_json::from_str(&text).expect("JSON");
    interface.insert("source".into(), Json::Object(source));
    std::fs::write(orders.join("interface.json"), text_of(&interface)).expect("the file");

    let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect("current");
    assert_eq!(result["relinked"], true);
    let functions = result["functions"].as_array().expect("functions");
    let get = functions.iter().find(|one| one["id"] == "orders::get");
    let not_seen = get.expect("orders::get")["not_seen"].as_array();
    assert_eq!(not_seen.expect("a list").len(), 1);
}

/// The cases of a worker with a test database can show a table: a `confirmed` of the file is right,
/// and the relink keeps it. The `setup` in its `source` says that no older iii wrote it.
#[tokio::test]
async fn verify_keeps_a_confirmed_that_a_test_database_showed() {
    let root = tempfile::tempdir().expect("root");
    let (compose, orders, text) = relink_project(root.path(), "");
    std::fs::write(orders.join("orders.sql"), "create table orders ();").expect("setup");
    std::fs::write(
        orders.join("cases.json"),
        r#"{"cases": [], "fixtures": [{"type": "postgres", "host": "pg", "port": 5432,
            "database": "shop", "setup": "orders.sql"}]}"#,
    )
    .expect("cases");
    let (source, _) = iii_compose::fx::source::source_of(&orders).expect("the source");
    assert!(source.contains_key("orders.sql"));
    let mut interface = an_older_file(&serde_json::from_str(&text).expect("JSON"));
    interface.insert("source".into(), Json::Object(source));
    std::fs::write(orders.join("interface.json"), text_of(&interface)).expect("the file");

    let result = run(&NoRun, &verify("./orders"), &project_place(&compose))
        .await
        .expect("current");
    assert_eq!(result["relinked"], true);
    assert_eq!(result["stale"], false);
    let functions = result["functions"].as_array().expect("functions");
    let get = |id: &str| functions.iter().find(|function| function["id"] == id);
    for (id, grade) in [("orders::get", "confirmed"), ("orders::create", "declared")] {
        let function = get(id).expect(id);
        assert_eq!(function["grade"], grade, "{id}");
        assert_eq!(function["not_seen"], serde_json::json!([]), "{id}");
    }
}

#[test]
fn two_files_of_one_called_function_need_a_run() {
    let orders: Obj = Fixture::new("orders").json("interface.json");
    let mut files = callees();
    let notes = files["notes"].clone();
    files.insert("notes-copy".into(), notes);
    assert!(iii_compose::fx::list::relink(&orders, &files, false).is_none());
}
