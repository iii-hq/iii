// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The path of `fx::check` with no VM: a request in, the result out, and
//! `interface.json` written into a copy of a replay fixture (`tests/fx`).

mod fx_fixture;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fx_fixture::Fixture;
use iii_compose::fx::boundary::{Boundary, Chosen, SandboxChoice};
use iii_compose::fx::error::FxError;
use iii_compose::fx::json::Json;
use iii_compose::fx::list::Checked;
use iii_compose::fx::report::Progress;
use iii_compose::fx::run::{FileChange, Observed, Replay, check};
use iii_compose::fx::{Bench, CheckRequest, Place, check_request};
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
        let mut driver = Replay::new(observed);
        Ok(check(&plan, &mut driver).await?)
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
            let mut driver = Replay::new(observed);
            Ok(check(&plan, &mut driver).await?)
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
                "errors",
                "functions",
                "interface",
                "list",
                "path",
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

        let list: Value =
            serde_json::from_str(&fixture.text("effects.json").expect("effects")).expect("list");
        assert_eq!(result["list"], list, "{worker}: the list");
        let check: Value = fixture.json("check.json");
        assert_eq!(result["warnings"], check["warnings"], "{worker}: warnings");
        assert_eq!(result["errors"], serde_json::json!([]), "{worker}: errors");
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
    assert_eq!(result["errors"], serde_json::json!([error]));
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
