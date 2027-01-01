//! FX registration over an in-process WebSocket mock. Each environment is
//! isolated in a child process so the test never mutates a live client's env.

// Import the mock alone: `common` also installs a live-engine shutdown hook.
#[path = "common/mock_engine.rs"]
mod mock_engine;

use std::{process::Command, time::Duration};

use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};

use iii_helpers::observability::OtelConfig;
use iii_sdk::{InitOptions, WorkerIdentityMode, iii::WorkerMetadata, register_worker};

use mock_engine::MockEngine;

const WAIT: Duration = Duration::from_secs(5);
const CASE: &str = "III_SDK_TEST_FX_CASE";
const CEILING: &str = r#"{"ceiling":"self-declared"}"#;
const ENV_EFFECT_SETS: &str =
    r#"[{"name":"env-effect-set","grade":"confirmed","effects":{"read":"all"}}]"#;

fn options(fx: Option<Value>) -> InitOptions {
    InitOptions {
        metadata: Some(WorkerMetadata {
            name: "fx-worker".to_owned(),
            ..WorkerMetadata::default()
        }),
        otel: Some(OtelConfig {
            enabled: Some(false),
            ..OtelConfig::default()
        }),
        identity: WorkerIdentityMode::Explicit,
        fx,
        ..InitOptions::default()
    }
}

async fn registers(mock: &MockEngine, count: usize) -> Vec<Value> {
    let is_register = |m: &&Value| m["function_id"] == "engine::workers::register";
    let frames = mock
        .wait_for(|m| m.iter().filter(is_register).count() >= count, WAIT)
        .await;
    let data: Vec<Value> = frames
        .iter()
        .filter(is_register)
        .map(|m| m["data"].clone())
        .collect();
    assert_eq!(data.len(), count, "engine::workers::register frames");
    data
}

#[tokio::test]
async fn iii_fx_on_the_register_frame() {
    if let Ok(case) = std::env::var(CASE) {
        check_case(&case).await;
        return;
    }

    let env_only = format!(r#"{{"allowed_effects":{ENV_EFFECT_SETS}}}"#);
    let both_env_fields =
        format!(r#"{{"ceiling":"confirmed","allowed_effects":{ENV_EFFECT_SETS}}}"#);
    for (case, env) in [
        ("absent", None),
        ("ceiling", Some(CEILING)),
        ("env", Some(env_only.as_str())),
        ("option", Some("")),
        ("combined", Some(CEILING)),
        ("conflict", Some(both_env_fields.as_str())),
        (
            "bad-env",
            Some(r#"{"ceiling":"confirmed","allowed_effects":{}}"#),
        ),
        ("bad-option", Some(env_only.as_str())),
        ("option-ceiling", None),
    ] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "iii_fx_on_the_register_frame", "--nocapture"])
            .env(CASE, case)
            .env("III_INTERFACE", "")
            .env("III_WORKER_NAME", "managed-worker")
            .env_remove("HOME")
            .env_remove("USERPROFILE");
        if let Some(env) = env {
            child.env("III_FX", env);
        } else {
            child.env_remove("III_FX");
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{case} failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

async fn check_case(case: &str) {
    let env_effect_sets: Value = serde_json::from_str(ENV_EFFECT_SETS).unwrap();
    let option_effect_sets = json!([{"name":"option-effect-set", "grade":"declared", "effects":{"write":[]}, "unknown":"all"}]);
    let option = json!({"allowed_effects":option_effect_sets});
    let (fx, expected) = match case {
        "absent" => (None, None),
        "ceiling" => (None, Some(json!({"ceiling":"self-declared"}))),
        "env" => (None, Some(json!({"allowed_effects":env_effect_sets}))),
        "option" => (Some(option.clone()), Some(option)),
        "combined" => (
            Some(option),
            Some(json!({"ceiling":"self-declared", "allowed_effects":option_effect_sets})),
        ),
        "conflict" => (
            Some(option),
            Some(json!({"ceiling":"confirmed", "allowed_effects":env_effect_sets})),
        ),
        "bad-env" => {
            assert_stops_before_dialing(option, r#"III_FX "allowed_effects""#).await;
            return;
        }
        "bad-option" => {
            assert_stops_before_dialing(
                json!({"allowed_effects":null}),
                r#"InitOptions.fx "allowed_effects""#,
            )
            .await;
            return;
        }
        "option-ceiling" => {
            assert_stops_before_dialing(
                json!({"ceiling":"unknown", "allowed_effects":option_effect_sets}),
                r#"InitOptions.fx must be an object with only a "allowed_effects" key"#,
            )
            .await;
            return;
        }
        _ => panic!("unknown FX test case {case}"),
    };

    let mock = MockEngine::start().await;
    let mut options = options(fx);
    let expected_name = if case == "ceiling" {
        options.identity = WorkerIdentityMode::Managed;
        "managed-worker"
    } else {
        "fx-worker"
    };
    let iii = register_worker(mock.url(), options);
    let first = registers(&mock, 1).await;
    assert_eq!(first[0].get("fx"), expected.as_ref());
    assert_eq!(first[0]["name"], expected_name);
    assert_eq!(first[0]["telemetry"]["framework"], "iii-rust");
    assert!(first[0]["features"].is_array());
    if case == "conflict" {
        mock.close_active_connection();
        let both = registers(&mock, 2).await;
        assert_eq!(both[1].get("fx"), expected.as_ref());
    }
    iii.shutdown_async().await;
}

async fn assert_stops_before_dialing(fx: Value, error: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let started = std::panic::catch_unwind(|| register_worker(&url, options(Some(fx))));
    let panic = started.err().expect("invalid FX must stop the worker");
    let message = panic.downcast_ref::<String>().expect("panic message");
    assert!(message.contains(error), "{message}");
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}
