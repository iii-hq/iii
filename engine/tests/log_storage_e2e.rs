//! Logs live on over a crash of the engine, under the same store id. Drives
//! the real binary.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Engine {
    process: Child,
    url: String,
}

impl Engine {
    fn start(project: &Path) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        std::fs::write(
            project.join("config.yaml"),
            format!(
                "workers:\n  - name: iii-worker-manager\n    config:\n      host: 127.0.0.1\n      port: {port}\n"
            ),
        )
        .unwrap();
        let process = iii(project)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the engine");
        let url = format!("ws://127.0.0.1:{port}");
        Self { process, url }
    }

    /// Calls `function`, waiting for the engine to come up.
    fn call(&self, project: &Path, function: &str, payload: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let answer = iii(project)
                .args(["call", function, "--engine", &self.url, "--json"])
                .arg(payload.to_string())
                .output()
                .expect("call the engine");
            if answer.status.success() {
                return serde_json::from_slice(&answer.stdout).unwrap_or(Value::Null);
            }
            assert!(
                Instant::now() < deadline,
                "{function} never answered: {}",
                String::from_utf8_lossy(&answer.stderr)
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Engine {
    /// It opens with the stored configuration, a moment after the start.
    fn wait_for_archive(&self, project: &Path) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let health = self.call(project, "engine::health::check", json!({}));
            let archive = &health["components"]["logs"]["details"]["archive"];
            if archive["archive"] == "healthy" {
                return;
            }
            assert!(Instant::now() < deadline, "no archive: {health}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Engine {
    /// No goodbye: what is on disk by now has to do.
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn iii(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_iii"));
    command
        .current_dir(project)
        .env("III_TELEMETRY_ENABLED", "false")
        .env_remove("OTEL_ENABLED")
        .env_remove("III_URL")
        .env_remove("III_CALL_DEFAULTS");
    command
}

#[test]
fn logs_live_on_after_the_engine_was_killed() {
    logs_live_on(tempfile::tempdir().unwrap());
}

/// A stored configuration from before `log_storage`, with the block added by
/// hand and nothing else in it.
#[test]
fn an_older_configuration_needs_only_the_block() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("config")).unwrap();
    std::fs::write(
        project.path().join("config/iii-observability.yaml"),
        "id: iii-observability\nname: Observability\ndescription: Telemetry\n\
         value:\n  logs_max_count: 500\n  log_storage:\n    enabled: true\n",
    )
    .unwrap();
    logs_live_on(project);
}

/// Until the record is in the file, so that killing the engine can't lose it.
fn wait_until_written(project: &Path, sequence: &Value) {
    let file = project.join("data/observability/logs/logs.sqlite3");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let written = rusqlite::Connection::open(&file).and_then(|connection| {
            connection.query_row(
                "SELECT COUNT(*) FROM logs WHERE sequence = ?1",
                [sequence.as_i64()],
                |row| row.get::<_, i64>(0),
            )
        });
        if written.is_ok_and(|count| count == 1) {
            return;
        }
        assert!(Instant::now() < deadline, "never written: {sequence}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn logs_live_on(project: tempfile::TempDir) {
    let ours = json!({ "service_name": "log-storage-e2e" });
    let (store_id, sequence) = {
        let engine = Engine::start(project.path());
        engine.wait_for_archive(project.path());
        engine.call(
            project.path(),
            "engine::log::info",
            json!({ "message": "before", "service_name": "log-storage-e2e" }),
        );
        let list = engine.call(project.path(), "engine::logs::list", ours.clone());
        assert_eq!(list["total"], 1, "{list}");
        wait_until_written(project.path(), &list["logs"][0]["sequence"]);
        (
            list["store_id"].clone(),
            list["logs"][0]["sequence"].clone(),
        )
    };

    let engine = Engine::start(project.path());
    engine.wait_for_archive(project.path());
    let list = engine.call(project.path(), "engine::logs::list", ours);
    assert_eq!(list["total"], 1, "{list}");
    assert_eq!(list["logs"][0]["body"], "before");
    assert_eq!(list["logs"][0]["sequence"], sequence);
    assert_eq!(list["store_id"], store_id);
}
