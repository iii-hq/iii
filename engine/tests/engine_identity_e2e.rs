//! An engine keeps its id over a restart, on another port, and a copy without
//! the key file gets one of its own. Drives the real binary.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

struct Engine {
    process: Child,
    port: u16,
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
        Self { process, port }
    }

    /// `engine::health::check`, once the engine answers.
    fn health(&self, project: &Path) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let answer = iii(project)
                .args(["call", "engine::health::check", "--engine"])
                .arg(format!("ws://127.0.0.1:{}", self.port))
                .output()
                .expect("call the engine");
            if answer.status.success() {
                return serde_json::from_slice(&answer.stdout).expect("a JSON answer");
            }
            assert!(
                Instant::now() < deadline,
                "the engine never answered: {}",
                String::from_utf8_lossy(&answer.stderr)
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Engine {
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

fn identity_of(project: &Path) -> Value {
    Engine::start(project).health(project)["engine"].take()
}

#[test]
fn an_engine_is_the_same_after_a_restart_and_a_copy_can_be_another() {
    let project = tempfile::tempdir().unwrap();
    let first = identity_of(project.path());
    assert_eq!(first["id"].as_str().map(str::len), Some(64), "{first}");
    assert!(first["public_key"].is_string(), "{first}");

    // Another port, as after a move.
    assert_eq!(identity_of(project.path()), first);

    let key = Path::new("data/engine/identity.pem");
    let copy = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(copy.path().join("data/engine")).unwrap();
    std::fs::copy(project.path().join(key), copy.path().join(key)).unwrap();
    assert_eq!(identity_of(copy.path()), first);
    std::fs::remove_file(copy.path().join(key)).unwrap();
    let other = identity_of(copy.path());
    assert_eq!(other["id"].as_str().map(str::len), Some(64), "{other}");
    assert!(other["public_key"].is_string(), "{other}");
    assert_ne!(other["id"], first["id"]);
}

#[test]
fn an_engine_proves_its_id() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    let project = tempfile::tempdir().unwrap();
    let engine = Engine::start(project.path());
    let identity = engine.health(project.path())["engine"].take();
    let challenge = [42; 32];
    let answer = iii(project.path())
        .args(["call", "engine::identity::prove", "--engine"])
        .arg(format!("ws://127.0.0.1:{}", engine.port))
        .arg(format!("challenge={}", BASE64.encode(challenge)))
        .output()
        .unwrap();
    let proof: Value = serde_json::from_slice(&answer.stdout).expect("a JSON answer");
    assert_eq!(proof["id"], identity["id"]);
    assert_eq!(proof["public_key"], identity["public_key"]);

    let bytes = |field: &str| BASE64.decode(proof[field].as_str().unwrap()).unwrap();
    let signed = [b"iii-engine-identity-v1\n", &challenge[..]].concat();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, bytes("public_key"))
        .verify(&signed, &bytes("signature"))
        .expect("a signature of the challenge");
}

#[test]
fn an_engine_that_cannot_keep_a_key_starts_without_an_id() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("data")).unwrap();
    std::fs::write(project.path().join("data/engine"), "in the way").unwrap();
    let health = Engine::start(project.path()).health(project.path());
    assert!(health["version"].is_string(), "{health}");
    assert!(health.get("engine").is_none(), "{health}");
}
