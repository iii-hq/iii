// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions a bundle registers, read before it is published so the registry lists them: a
//! temporary engine on a free local port, the bundle's `scripts.start` in its folder against it,
//! and what the engine then lists. The worker runs with `PATH`, `HOME` and `III_URL` and little
//! else, so a CI's secrets never reach it and it can't touch a real database or API.

use std::{
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

/// How long a worker has to register its first function.
const FIRST: Duration = Duration::from_secs(30);
/// How long its list must stay the same to count as complete.
const SETTLED: Duration = Duration::from_secs(2);
/// What the worker may see of this process's environment: enough to find its runtime and its
/// installed dependencies.
const KEPT_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "NODE_PATH",
    "VIRTUAL_ENV",
    "PYTHONPATH",
];

/// The registry's rows for the functions the bundle in `dir` registers when started with `start`,
/// or `[]` with a warning saying why they could not be read: publishing goes on either way.
pub async fn read(key: &str, dir: &Path, start: &str) -> Vec<Value> {
    match capture(dir, start, FIRST).await {
        Ok(rows) => {
            println!(
                "{key}  {} function{} read from a run of `{start}`",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" }
            );
            rows
        }
        Err(why) => {
            eprintln!(
                "warning: {key}: its functions were not read ({why}), so the registry lists none for this version. `iii build --publish` starts the worker with `{start}` in its folder, with only PATH, HOME and III_URL set: install its dependencies first, and let it register its functions without other variables"
            );
            Vec::new()
        }
    }
}

async fn capture(dir: &Path, start: &str, first: Duration) -> Result<Vec<Value>, String> {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("no free local port: {e}"))?
        .port();
    // The engine's own settings go to a folder of its own, not `./config` in the project.
    let settings =
        std::env::temp_dir().join(format!("iii-build-functions-{}-{port}", std::process::id()));
    let result = with_engine(&settings, port, dir, start, first).await;
    let _ = std::fs::remove_dir_all(&settings);
    result
}

async fn with_engine(
    settings: &Path,
    port: u16,
    dir: &Path,
    start: &str,
    first: Duration,
) -> Result<Vec<Value>, String> {
    let failed = |e: anyhow::Error| format!("the temporary engine did not start: {e}");
    let engine = iii::EngineBuilder::new()
        .add_worker(
            "configuration",
            Some(json!({"adapter": {"name": "fs", "config": {"directory": settings}}})),
        )
        .add_worker(
            "iii-worker-manager",
            Some(json!({"host": "127.0.0.1", "port": port})),
        )
        .build()
        .await
        .map_err(failed)?;
    for worker in engine.running() {
        worker
            .worker
            .start_background_tasks(worker.shutdown_tx.subscribe(), worker.shutdown_tx.clone())
            .await
            .map_err(failed)?;
    }
    let url = format!("ws://127.0.0.1:{port}");
    let reader = iii_sdk::register_worker(
        &url,
        iii_sdk::InitOptions {
            identity: iii_sdk::WorkerIdentityMode::Explicit,
            ..Default::default()
        },
    );
    let result = run(&reader, dir, start, &url, first).await;
    reader.shutdown_async().await;
    let _ = engine.destroy().await;
    result
}

async fn run(
    reader: &iii_sdk::IIIClient,
    dir: &Path,
    start: &str,
    url: &str,
    first: Duration,
) -> Result<Vec<Value>, String> {
    // What the engine lists before the worker starts is not the worker's.
    let deadline = Instant::now() + Duration::from_secs(10);
    let before = loop {
        match list(reader).await {
            Ok(ids) => break ids,
            Err(e) if Instant::now() > deadline => {
                return Err(format!("the temporary engine did not answer: {e}"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };

    let mut worker = Worker::start(dir, start, url)?;
    let started = Instant::now();
    let (mut seen, mut since): (Vec<String>, Instant) = (Vec::new(), Instant::now());
    loop {
        if let Some(status) = worker.exited() {
            return Err(format!(
                "it exited ({status}) before registering its functions{}",
                worker.stderr_tail().await
            ));
        }
        let mut ids = list(reader).await?;
        ids.retain(|id| !before.contains(id));
        if ids != seen {
            (seen, since) = (ids, Instant::now());
        } else if !seen.is_empty() && since.elapsed() >= SETTLED {
            break;
        }
        if seen.is_empty() && started.elapsed() > first {
            return Err(format!(
                "it registered no function within {} s{}",
                first.as_secs(),
                worker.stderr_tail().await
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let mut rows = Vec::new();
    for ids in seen.chunks(32) {
        let answer = call(
            reader,
            "engine::functions::info",
            json!({"function_ids": ids}),
        )
        .await?;
        for detail in answer["functions"].as_array().into_iter().flatten() {
            if detail.get("error").is_none() {
                rows.push(row(detail));
            }
        }
    }
    Ok(rows)
}

/// The ids `engine::functions::list` gives, sorted.
async fn list(reader: &iii_sdk::IIIClient) -> Result<Vec<String>, String> {
    let answer = call(reader, "engine::functions::list", json!({})).await?;
    let mut ids: Vec<String> = answer["functions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["function_id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    Ok(ids)
}

async fn call(reader: &iii_sdk::IIIClient, id: &str, input: Value) -> Result<Value, String> {
    reader
        .call(iii_sdk::CallRequest {
            timeout_ms: Some(5_000),
            ..iii_sdk::CallRequest::new(id, input)
        })
        .await
        .map_err(|e| format!("{id}: {e}"))
}

/// A registry function row from an `engine::functions::info` detail, as the Workers release
/// pipeline writes it: a missing description or schema is empty, the observe fields only when set.
fn row(detail: &Value) -> Value {
    let schema = |key: &str| match &detail[key] {
        Value::Object(_) => detail[key].clone(),
        _ => json!({}),
    };
    let mut row = json!({
        "name": detail["function_id"],
        "description": detail["description"].as_str().unwrap_or_default(),
        "request_schema": schema("request_schema"),
        "response_schema": schema("response_schema"),
        "metadata": match &detail["metadata"] { Value::Object(_) => detail["metadata"].clone(), _ => json!({}) },
    });
    for key in ["args_format", "private", "observable"] {
        if let Some(value) = detail.get(key) {
            row[key] = value.clone();
        }
    }
    row
}

/// The worker's process, in its own process group so stopping it stops what it spawned too.
struct Worker {
    child: tokio::process::Child,
}

impl Worker {
    fn start(dir: &Path, start: &str, url: &str) -> Result<Self, String> {
        let mut command = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(start);
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg(start);
            c
        };
        command
            .current_dir(dir)
            .env_clear()
            .envs(
                KEPT_ENV
                    .iter()
                    .filter_map(|k| Some((k, std::env::var_os(k)?))),
            )
            .env("III_URL", url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // ponytail: on Windows only the shell is stopped, not what it spawned. Upgrade: a job
        // object, as iii-compose's process module does.
        let child = command
            .spawn()
            .map_err(|e| format!("`{start}` did not start: {e}"))?;
        Ok(Self { child })
    }

    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// The last lines the worker wrote to stderr, to say why it stopped.
    async fn stderr_tail(&mut self) -> String {
        self.stop();
        let mut text = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), stderr.read_to_string(&mut text))
                .await;
        }
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        match lines.len() {
            0 => String::new(),
            n => format!("; it said: {}", lines[n.saturating_sub(3)..].join(" | ")),
        }
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = self.child.start_kill();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_has_what_the_registry_reads_and_empty_defaults() {
        let full = row(&json!({
            "function_id": "orders::create",
            "namespace": "default",
            "worker_name": "orders",
            "description": "Creates an order",
            "request_schema": {"type": "object"},
            "response_schema": {"type": "object"},
            "metadata": {"tags": ["orders"]},
            "args_format": {"type": "object"},
            "private": true,
            "observable": false,
            "observer_count": 0
        }));
        assert_eq!(
            full,
            json!({
                "name": "orders::create",
                "description": "Creates an order",
                "request_schema": {"type": "object"},
                "response_schema": {"type": "object"},
                "metadata": {"tags": ["orders"]},
                "args_format": {"type": "object"},
                "private": true,
                "observable": false
            })
        );
        let bare = row(&json!({"function_id": "orders::ping", "observer_count": 0}));
        assert_eq!(
            bare,
            json!({
                "name": "orders::ping",
                "description": "",
                "request_schema": {},
                "response_schema": {},
                "metadata": {}
            })
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_that_exits_or_registers_nothing_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let exited = capture(
            dir.path(),
            "echo cannot find module iii-sdk >&2; exit 3",
            FIRST,
        )
        .await
        .unwrap_err();
        assert!(exited.contains("exited"), "{exited}");
        assert!(exited.contains("cannot find module iii-sdk"), "{exited}");

        let silent = capture(dir.path(), "sleep 30", Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(
            silent.contains("registered no function within 1 s"),
            "{silent}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_worker_sees_only_iii_url_and_what_finds_its_runtime() {
        // SAFETY: tests in this module don't read the variable concurrently.
        unsafe { std::env::set_var("III_BUILD_FUNCTIONS_SECRET", "x") };
        let dir = tempfile::tempdir().unwrap();
        let error = capture(
            dir.path(),
            r#"echo "secret=${III_BUILD_FUNCTIONS_SECRET:-none} url=${III_URL%%:*}" >&2; exit 1"#,
            FIRST,
        )
        .await
        .unwrap_err();
        assert!(error.contains("secret=none url=ws"), "{error}");
    }
}
