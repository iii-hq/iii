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
        .env_remove("III_URL")
        .env_remove("III_CALL_DEFAULTS");
    command
}

#[test]
fn logs_live_on_after_the_engine_was_killed() {
    let project = tempfile::tempdir().unwrap();
    let ours = json!({ "service_name": "log-storage-e2e" });
    let (store_id, sequence) = {
        let engine = Engine::start(project.path());
        engine.call(
            project.path(),
            "engine::log::info",
            json!({ "message": "before", "service_name": "log-storage-e2e" }),
        );
        let list = engine.call(project.path(), "engine::logs::list", ours.clone());
        assert_eq!(list["total"], 1, "{list}");
        // Records reach the disk within a quarter of a second.
        std::thread::sleep(Duration::from_secs(1));
        (
            list["store_id"].clone(),
            list["logs"][0]["sequence"].clone(),
        )
    };

    let engine = Engine::start(project.path());
    let list = engine.call(project.path(), "engine::logs::list", ours);
    assert_eq!(list["total"], 1, "{list}");
    assert_eq!(list["logs"][0]["body"], "before");
    assert_eq!(list["logs"][0]["sequence"], sequence);
    assert_eq!(list["store_id"], store_id);
    let health = engine.call(project.path(), "engine::health::check", json!({}));
    assert_eq!(
        health["components"]["logs"]["details"]["archive"]["archive"], "healthy",
        "{health}"
    );
}
