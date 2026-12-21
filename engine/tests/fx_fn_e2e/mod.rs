// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The end to end of the `fn` step of iii fx: a TypeScript worker that defines
//! its functions with `fn` and plain types, with no schema in its code, gets the
//! JSON Schemas of those types into the engine.
//!
//! The worker is `crates/iii-compose/tests/fx/fn-e2e/orders`: `fn(create)`,
//! whose id `orders::create` comes from `name: "orders"` of its
//! `iii.worker.yaml`, and an arrow with `function_id: 'orders::status'`. Its
//! `iii-sdk` is `link:../iii-sdk`: the test links the Node SDK of this tree
//! there. Each run copies the worker into a new folder:
//!
//! 1. the worker, the SDK built and linked with pnpm, an engine of this build;
//! 2. `check_request` of `fx::check` on the folder, with the worker on the host
//!    in place of the VMs ([`HostBench`]): the run registers no schema, so the
//!    check writes the schemas of the types in `interface.json`;
//! 3. the worker with that file: the engine lists both ids, and
//!    `engine::functions::info` has the schemas of the file;
//! 4. the worker with `III_INTERFACE` empty: no schema.
//!
//! It is in the `fx_generate_e2e` binary: CI runs that binary with Node, pnpm
//! and the `pnpm install` of this repository (job `fx-generate-e2e-linux`). It
//! says SKIP and passes when `node` (with TypeScript), `pnpm` or that install is
//! not there, but fails when `III_FX_E2E_REQUIRED=1` (CI). `III_FX_E2E_KEEP=1`
//! keeps the folder of the run.
//!
//! `cargo test -p iii --test fx_generate_e2e fx_fn_e2e -- --nocapture`

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use iii_compose::fx::boundary::SandboxChoice;
use iii_compose::fx::error::FxError;
use iii_compose::fx::json::Json;
use iii_compose::fx::list::Checked;
use iii_compose::fx::report::Progress;
use iii_compose::fx::run::{self, Driver, Run, RunError, Started, Step};
use iii_compose::fx::target;
use iii_compose::fx::{Bench, CheckRequest, Place, check_request};
use iii_compose::spawn::INTERFACE_ENV;
use indexmap::IndexMap;
use serde_json::{Value, json};

use super::{
    CALL, KEEP_ENV, Process, REQUIRED_ENV, UP, build_sdk, collect_ids, copy_tree, free_port, iii,
    json_of, repository, run, tool_runs, wait_for,
};

const WORKER: &str = "orders";
const IDS: [&str; 2] = ["orders::create", "orders::status"];

/// What the steps need and do not have.
fn needs() -> Result<(), String> {
    let typescript = Command::new("node")
        .args(["-e", "process.exit(process.features.typescript ? 0 : 1)"])
        .stdin(Stdio::null())
        .output();
    if !typescript.is_ok_and(|output| output.status.success()) {
        return Err(
            "`node` is not in PATH, or does not run TypeScript (Node 22.18 or later)".into(),
        );
    }
    if !tool_runs("pnpm") {
        return Err("`pnpm` is not in PATH".into());
    }
    if !repository()
        .join("sdk/packages/node/iii/node_modules")
        .is_dir()
    {
        return Err("the Node SDK has no node_modules: run `pnpm install` at the root".into());
    }
    Ok(())
}

/// One run: its folder, the engine, and the env of each process.
struct Chain {
    _engine: Process,
    url: String,
    /// The program of `node`, not a shim: a shim reads the HOME of the run.
    node: PathBuf,
    worker: PathBuf,
    logs: PathBuf,
    env: Vec<(&'static str, OsString)>,
    _folder: Option<tempfile::TempDir>,
}

impl Chain {
    /// Step 1.
    fn new() -> Chain {
        let folder = tempfile::Builder::new()
            .prefix("fx-fn-e2e-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("a folder");
        let root = folder.path().to_path_buf();
        let folder = if std::env::var_os(KEEP_ENV).is_some_and(|value| value == "1") {
            eprintln!("the run stays in {}", root.display());
            drop(folder.keep());
            None
        } else {
            Some(folder)
        };

        build_sdk();
        let sdk = repository().join("sdk/packages/node/iii");
        std::os::unix::fs::symlink(&sdk, root.join("iii-sdk")).expect("the link to the SDK");
        let worker = root.join(WORKER);
        copy_tree(
            &repository().join("crates/iii-compose/tests/fx/fn-e2e/orders"),
            &worker,
        );
        // `--ignore-workspace`: a run folder in the target of this repository
        // is below its pnpm workspace. A `link:` needs no registry.
        run(
            Command::new("pnpm")
                .args(["install", "--ignore-workspace", "--offline"])
                .current_dir(&worker),
            "pnpm install in the worker",
        );
        let linked = std::fs::canonicalize(worker.join("node_modules/iii-sdk")).expect("iii-sdk");
        assert_eq!(linked, std::fs::canonicalize(&sdk).expect("the SDK"));
        eprintln!(
            "step 1: the worker in {}, iii-sdk -> {}",
            worker.display(),
            linked.display()
        );

        let node = run(
            Command::new("node").args(["-p", "process.execPath"]),
            "node",
        );
        let node = PathBuf::from(String::from_utf8_lossy(&node.stdout).trim());

        // The engine, the worker and each `iii call` have their own HOME.
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let env: Vec<(&'static str, OsString)> = vec![
            ("HOME", home.into_os_string()),
            ("III_TELEMETRY_ENABLED", "false".into()),
            ("NO_COLOR", "1".into()),
        ];
        let logs = root.join("logs");
        let engine_dir = root.join("engine");
        std::fs::create_dir_all(&logs).expect("logs");
        std::fs::create_dir_all(&engine_dir).expect("engine folder");
        let port = free_port();
        std::fs::write(
            engine_dir.join("config.yaml"),
            format!(
                "workers:\n  - name: iii-worker-manager\n    config:\n      host: 127.0.0.1\n      port: {port}\n"
            ),
        )
        .expect("engine config");
        let engine_log = logs.join("engine.log");
        let engine = Process::start(
            iii(&env).args(["-c", "config.yaml", "--no-update-check"]),
            &engine_dir,
            &engine_log,
        );
        wait_for("the engine", &engine_log, UP, || {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        Chain {
            _engine: engine,
            url: format!("ws://127.0.0.1:{port}"),
            node,
            worker,
            logs,
            env,
            _folder: folder,
        }
    }

    /// `iii call` of `function` with `input`: its JSON, or the error text.
    fn call(&self, function: &str, input: &Value) -> Result<Value, String> {
        let output = iii(&self.env)
            .args(["call", function, "--engine", &self.url])
            .args(["--timeout-ms", &CALL.as_millis().to_string()])
            .args(["--json", &input.to_string()])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("iii call {function}: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "iii call {function} {input} ({}):\n{}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(json_of(&output, function))
    }

    /// The function ids of the engine's list, with the worker of each.
    fn functions(&self) -> IndexMap<String, String> {
        let Ok(list) = self.call("engine::functions::list", &json!({})) else {
            return IndexMap::new();
        };
        let mut ids = Vec::new();
        collect_ids(&list, &mut ids);
        let rows = list["functions"].as_array().cloned().unwrap_or_default();
        ids.into_iter()
            .map(|id| {
                let worker = rows
                    .iter()
                    .find(|row| row["function_id"] == id.as_str())
                    .and_then(|row| row["worker_name"].as_str())
                    .unwrap_or_default()
                    .to_string();
                (id, worker)
            })
            .collect()
    }

    /// The worker as a person starts it (`node src/index.ts`), with
    /// `III_INTERFACE` set to `interface` (None: not set).
    fn start_worker(&self, interface: Option<&str>, log: &str) -> Process {
        let mut command = Command::new(&self.node);
        command
            .arg("src/index.ts")
            .env_remove("III_NAMESPACE")
            .env_remove(INTERFACE_ENV)
            .envs(self.env.iter().map(|(key, value)| (*key, value)))
            .env("III_URL", &self.url)
            .env("III_WORKER_NAME", WORKER);
        if let Some(interface) = interface {
            command.env(INTERFACE_ENV, interface);
        }
        let log = self.logs.join(log);
        let process = Process::start(&mut command, &self.worker, &log);
        wait_for("the functions of the worker", &log, UP, || {
            let listed = self.functions();
            IDS.iter().all(|id| listed.contains_key(*id))
        });
        process
    }

    /// Stops the worker and waits until the engine drops its functions.
    fn stop_worker(&self, worker: Process, log: &str) {
        drop(worker);
        wait_for("the end of the worker", &self.logs.join(log), UP, || {
            let listed = self.functions();
            !IDS.iter().any(|id| listed.contains_key(*id))
        });
    }

    /// `engine::functions::info` of each id: (request_schema, response_schema).
    fn schemas(&self) -> Vec<(String, Value, Value)> {
        let info = self
            .call("engine::functions::info", &json!({ "function_ids": IDS }))
            .unwrap_or_else(|error| panic!("{error}"));
        let details = info["functions"]
            .as_array()
            .unwrap_or_else(|| panic!("engine::functions::info: {info}"));
        IDS.iter()
            .map(|id| {
                let detail = details
                    .iter()
                    .find(|detail| detail["function_id"] == *id)
                    .unwrap_or_else(|| panic!("{id} in engine::functions::info: {info}"));
                assert!(detail.get("error").is_none(), "{id}: {detail}");
                (
                    id.to_string(),
                    detail["request_schema"].clone(),
                    detail["response_schema"].clone(),
                )
            })
            .collect()
    }
}

/// `fx::check` with the worker on the host, on the engine of the chain: the
/// same reading of the folder, run of the cases and `interface.json` as in
/// the VMs, with no network policy, no disk record and no coverage.
struct HostBench {
    chain: Arc<Chain>,
}

impl Bench for HostBench {
    async fn check(
        &self,
        folder: &Path,
        compose: Option<&Path>,
        _sandbox: SandboxChoice,
        _progress: &Progress,
    ) -> Result<Checked, FxError> {
        assert!(compose.is_none(), "the worker runs alone");
        // As `live::check` reads the worker, with no package and no library.
        let target = target::read_target(&folder.to_string_lossy(), folder, None)?;
        let none = std::collections::HashMap::new();
        let interfaces = target.interfaces(&none)?;
        let (files, unread) = target.files(&none);
        let reads = target.reads(&interfaces)?;
        let mut plan = target.plan(&reads, &interfaces)?;
        plan.files = files;
        plan.warnings.extend(unread);
        let mut driver = HostDriver {
            chain: &self.chain,
            name: target.name.clone(),
            worker: None,
            mine: BTreeSet::new(),
            catalog: IndexMap::new(),
        };
        let checked = run::check(&plan, &mut driver).await?;
        if let Some(worker) = driver.worker.take() {
            self.chain.stop_worker(worker, "check.log");
        }
        let catalog = driver.catalog;
        // The run registered no schema: the ones of the file come from the types.
        for (id, detail) in &catalog {
            for key in ["request_schema", "response_schema"] {
                assert!(
                    detail.get(key).is_none_or(|schema| *schema == Json::Null),
                    "{id} registered a {key} in the check: the worker read a file"
                );
            }
        }
        Ok(checked)
    }
}

/// The [`Driver`] of [`HostBench`]: the target is `node src/index.ts` with
/// `III_INTERFACE` empty, as the check starts it in its VM.
struct HostDriver<'a> {
    chain: &'a Chain,
    name: String,
    worker: Option<Process>,
    mine: BTreeSet<String>,
    catalog: IndexMap<String, Json>,
}

impl HostDriver<'_> {
    fn info(&self, function_id: &str) -> Result<Value, String> {
        self.chain.call(
            "engine::functions::info",
            &json!({ "function_id": function_id }),
        )
    }
}

impl Driver for HostDriver<'_> {
    async fn start(&mut self) -> Result<Started, RunError> {
        self.worker = Some(self.chain.start_worker(Some(""), "check.log"));
        self.mine = self
            .chain
            .functions()
            .into_iter()
            .filter(|(_, worker)| *worker == self.name)
            .map(|(id, _)| id)
            .collect();
        Ok(Started {
            mine: self.mine.clone(),
            step: Step {
                ok: true,
                ..Step::default()
            },
        })
    }

    async fn catalog(
        &mut self,
        functions: &BTreeSet<String>,
    ) -> Result<IndexMap<String, Json>, RunError> {
        for function_id in functions {
            let detail = self.info(function_id).map_err(RunError::Driver)?;
            self.catalog
                .insert(function_id.clone(), Json::from(&detail));
        }
        Ok(self.catalog.clone())
    }

    async fn call(&mut self, run: Run<'_>) -> Result<Step, RunError> {
        let payload = run
            .case
            .payload
            .as_ref()
            .map(|payload| serde_json::to_value(payload).expect("a payload"))
            .unwrap_or_else(|| json!({}));
        let answer = self.chain.call(run.function, &payload);
        eprintln!(
            "step 2: case `{}` of {}: {answer:?}",
            run.case.name, run.function
        );
        Ok(Step {
            ok: answer.is_ok(),
            ..Step::default()
        })
    }

    async fn clear_mocks(&mut self) -> Result<(), RunError> {
        Ok(())
    }

    async fn refused(&mut self) -> Result<bool, RunError> {
        Ok(false)
    }

    async fn hosted(&mut self, functions: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
        Ok(functions
            .iter()
            .filter(|id| !self.mine.contains(*id) && self.info(id).is_ok())
            .cloned()
            .collect())
    }

    async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
        Ok(self
            .mine
            .iter()
            .map(|id| (id.clone(), self.name.clone()))
            .collect())
    }
}

/// The `request` and `response` of each id in `interface.json`.
fn written(worker: &Path) -> Vec<(String, Value, Value)> {
    let text = std::fs::read_to_string(worker.join("interface.json")).expect("interface.json");
    let interface: Value = serde_json::from_str(&text).expect("interface.json is JSON");
    IDS.iter()
        .map(|id| {
            let entry = interface["functions"]
                .as_array()
                .and_then(|all| all.iter().find(|entry| entry["id"] == *id))
                .unwrap_or_else(|| panic!("{id} in interface.json: {interface}"));
            (
                id.to_string(),
                entry["request"].clone(),
                entry["response"].clone(),
            )
        })
        .collect()
}

/// The JSON Schemas of the types in `src/index.ts`: (id, request, response).
fn typed() -> Vec<(String, Value, Value)> {
    let object = |properties: Value, required: &[&str]| json!({ "type": "object", "properties": properties, "required": required });
    let string = json!({ "type": "string" });
    vec![
        (
            "orders::create".into(),
            object(
                json!({ "sku": string, "qty": { "type": "number" } }),
                &["sku", "qty"],
            ),
            object(json!({ "id": string }), &["id"]),
        ),
        (
            "orders::status".into(),
            object(json!({ "id": string }), &["id"]),
            object(
                json!({ "id": string, "open": { "type": "boolean" } }),
                &["id", "open"],
            ),
        ),
    ]
}

#[test]
fn fn_types_give_the_schemas_that_the_engine_lists() {
    match needs() {
        Ok(()) => {}
        Err(why) if std::env::var_os(REQUIRED_ENV).is_some_and(|value| value == "1") => {
            panic!("{REQUIRED_ENV}=1, but {why}")
        }
        Err(why) => {
            eprintln!("SKIP fn_types_give_the_schemas_that_the_engine_lists: {why}");
            return;
        }
    }
    let chain = Arc::new(Chain::new());

    // Step 2: the check of the folder writes `interface.json`.
    let began = Instant::now();
    let place = Place {
        compose: None,
        working: chain.worker.parent().expect("the run folder").to_path_buf(),
    };
    let request = CheckRequest {
        path: format!("./{WORKER}"),
        ..CheckRequest::default()
    };
    let bench = HostBench {
        chain: chain.clone(),
    };
    let result = futures::executor::block_on(check_request(
        &request,
        &place,
        &bench,
        &Progress::default(),
    ))
    .unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    eprintln!(
        "step 2: the check took {} s: {}",
        began.elapsed().as_secs(),
        json!({ "worker": result.worker, "errors": result.errors, "warnings": result.warnings })
    );
    assert_eq!(result.worker, WORKER);
    // The worker states no effect type, and the bench on the host measures no
    // coverage: the check cannot read what its functions do. Each one has an
    // ERROR (it is `unknown`); the schemas of its types are in the file.
    let unread: Vec<String> = IDS
        .iter()
        .map(|id| {
            format!(
                "{id}: the run measured no coverage of it, and the worker states no effect type: \
                 the check cannot read what its code does"
            )
        })
        .collect();
    assert_eq!(result.errors, unread, "the ERRORs of the check");
    assert!(result.changed, "the check wrote no interface.json");
    let file = written(&chain.worker);
    for (id, request, response) in &file {
        eprintln!("step 2: interface.json, {id}: request {request}, response {response}");
    }
    assert_eq!(file, typed(), "the schemas of interface.json");

    // Step 3: the worker reads the file beside its `iii.worker.yaml`.
    let worker = chain.start_worker(None, "with-interface.log");
    let listed = chain.functions();
    for id in IDS {
        assert_eq!(listed.get(id).map(String::as_str), Some(WORKER), "{id}");
    }
    let engine = chain.schemas();
    for (id, request, response) in &engine {
        eprintln!(
            "step 3: engine::functions::info {id}: request_schema {request}, response_schema {response}"
        );
    }
    assert_eq!(
        engine, file,
        "the request_format and response_format of the engine"
    );
    chain.stop_worker(worker, "with-interface.log");

    // Step 4: `III_INTERFACE` empty: the SDK reads no file.
    let worker = chain.start_worker(Some(""), "no-interface.log");
    let engine = chain.schemas();
    for (id, request, response) in &engine {
        eprintln!(
            "step 4: engine::functions::info {id}: request_schema {request}, response_schema {response}"
        );
    }
    let none: Vec<(String, Value, Value)> = IDS
        .iter()
        .map(|id| (id.to_string(), Value::Null, Value::Null))
        .collect();
    assert_eq!(engine, none, "schemas with III_INTERFACE empty");
    chain.stop_worker(worker, "no-interface.log");
}
