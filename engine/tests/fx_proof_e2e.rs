// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `proven` over real connections, with the Rust SDK: a worker names its proof, is live at once,
//! and its grade rises when the checkers are done. With `III_FX_CHECKERS` they are the real ones.

#![cfg(unix)]

mod common;

use std::sync::OnceLock;
use std::time::Duration;

use common::fx_seal::{SealedEngine, Start, call, guest, plain, trusted};
use iii_sdk::{IIIClient, InitOptions, Proof, RegisterFunction};
use serde_json::{Value, json};

const APPS: &str = "apps";

/// `stock::count` reads `stock:Stock`, and `stock::adjust` reads and writes it: the proof of
/// `proofs/lean/examples/Stock.lean`.
static PROOF: Proof = Proof::new(include_bytes!("../../crates/iii-fx-proof/tests/stock.gz"));

/// Before the first worker and the first proof: what this process has in its environment.
fn environment() {
    static SET: OnceLock<tempfile::TempDir> = OnceLock::new();
    SET.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let entry = |id: &str, effects: Value| {
            json!({"id": id, "grade": "declared", "laws": [], "effects": effects})
        };
        let on = |kind: &str| json!({"kind": kind, "name": "stock:Stock"});
        let functions = [
            entry("stock::adjust", json!([on("read"), on("write")])),
            entry("stock::count", json!([on("read")])),
        ];
        let interface = json!({"worker": "stock", "functions": functions});
        std::fs::write(folder.path().join("interface.json"), interface.to_string()).unwrap();
        let count = r#"echo "accepted $(grep -cE '^."(axiom|def|thm|opaque|inductive)"' "$2") declarations""#;
        for (checker, does) in [("con-ron", count), ("nanoda_bin", "exit 0")] {
            let program = folder.path().join(checker);
            std::fs::write(&program, format!("#!/bin/sh\n{does}\n")).unwrap();
            std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        }
        // SAFETY: each test calls this first, and none of them reads the environment before it.
        unsafe {
            std::env::set_var("III_INTERFACE", folder.path().join("interface.json"));
            std::env::set_var("III_FX_PROOFS", "");
            if std::env::var_os("III_FX_CHECKERS").is_none() {
                std::env::set_var("III_FX_CHECKERS", folder.path());
            }
        }
        folder
    });
}

/// The programs in the proof, as the record of `fx::prove` has them.
fn programs() -> Value {
    use std::io::Read as _;
    let mut export = Vec::new();
    let packed = &include_bytes!("../../crates/iii-fx-proof/tests/stock.gz")[..];
    flate2::read::GzDecoder::new(packed)
        .read_to_end(&mut export)
        .unwrap();
    let claims = iii_fx_proof::Export::read(&export)
        .unwrap()
        .claims()
        .unwrap();
    claims
        .into_iter()
        .flat_map(|claim| {
            let function = std::iter::once((claim.function, claim.program));
            function.chain(claim.stores)
        })
        .map(|(of, program)| (of, Value::from(program)))
        .collect()
}

/// The worker: it registers both functions with the proof, and answers with what it is given.
fn stock(iii: &IIIClient) {
    for id in ["stock::adjust", "stock::count"] {
        let echo = RegisterFunction::new(|input: Value| Ok::<_, iii_sdk::Error>(input));
        iii.register_function(id, echo.proof(&PROOF).store("stock:Stock"));
    }
}

/// A caller whose one tier takes `grade` and better.
fn caller(engine: &SealedEngine, name: &str, grade: &str) -> IIIClient {
    let everything = json!({"read": "all", "write": "all", "delete": "all", "connects": "all"});
    let tiers = json!({"tiers": [{"name": "work", "grade": grade, "effects": everything}]});
    iii_sdk::register_worker(
        &engine.main,
        InitOptions {
            metadata: Some(iii_sdk::iii::WorkerMetadata {
                name: name.to_owned(),
                ..Default::default()
            }),
            namespace: Some(APPS.to_owned()),
            identity: iii_sdk::WorkerIdentityMode::Explicit,
            fx: Some(tiers),
            ..Default::default()
        },
    )
}

async fn info(iii: &IIIClient) -> Value {
    let request = json!({"function_id": "stock::adjust", "namespace": APPS});
    call(iii, "engine::functions::info", request).await.unwrap()
}

/// Waits until the engine has the checkers' answer.
async fn checked(iii: &IIIClient) -> Value {
    for _ in 0..2000 {
        let shown = info(iii).await;
        if shown["proof"]["claim"].is_object() {
            return shown;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the proof was never checked: {}", info(iii).await);
}

fn refusal(answer: Result<Value, iii_sdk::Error>) -> String {
    match answer {
        Err(iii_sdk::Error::Remote { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The same worker with the same proof, first on its own and then sealed. Both are accepted and
/// both run. Only the evidence of the run is different, and so the grade.
#[tokio::test]
async fn one_worker_is_accepted_everywhere_and_graded_by_the_evidence() {
    environment();
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let strict = caller(&engine, "strict", "proven");
    let loose = caller(&engine, "loose", "declared");

    let open = plain(&engine.main, "stock", APPS);
    stock(&open);
    engine.owner_of(APPS, "stock::adjust").await;
    assert_eq!(call(&loose, "stock::adjust", json!(1)).await.unwrap(), 1);
    let shown = checked(&control).await;
    assert_eq!(shown["grade"], "declared", "{shown}");
    let missing = shown["proof"]["missing"].to_string();
    assert!(
        missing.contains("only the worker says which program it runs"),
        "{missing}"
    );
    assert_eq!(
        refusal(call(&strict, "stock::adjust", json!(1)).await),
        "FX_DENIED"
    );
    open.shutdown_async().await;
    while call(&loose, "stock::adjust", json!(1)).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut start = Start::new(APPS, "stock");
    start.package_post = start.package_pre.clone();
    start.arm(&control, None).await.unwrap();
    let sealed = guest(&engine.sealed_url(), "stock", APPS, &start.token);
    stock(&sealed);
    engine.owner_of(APPS, "stock::adjust").await;
    start.ready(&control).await.unwrap();
    start.vouch(&control, programs()).await.unwrap();
    // The engine knows the proof already: a digest was enough, and nothing is checked again.
    let shown = checked(&control).await;
    assert_eq!(shown["grade"], "proven", "{shown}");
    assert_eq!(
        shown["proof"]["claim"]["effects"],
        json!(["read stock:Stock", "write stock:Stock"])
    );
    // The proof has the store of `stock::count` only.
    assert_eq!(shown["proof"]["assumes"], json!(["store stock:Stock"]));
    let count = json!({"function_id": "stock::count", "namespace": APPS});
    let count = call(&control, "engine::functions::info", count)
        .await
        .unwrap();
    assert_eq!(count["proof"]["counts"], true, "{count}");
    assert_eq!(count["proof"]["assumes"], Value::Null, "{count}");
    assert_eq!(call(&strict, "stock::adjust", json!(2)).await.unwrap(), 2);

    // A build that made another program: the worker is not touched, and only its grade goes.
    let mut changed = programs();
    changed["stock::adjust"] = json!(common::fx_seal::digest('b'));
    start.vouch(&control, changed).await.unwrap();
    assert_eq!(info(&control).await["grade"], "declared");
    assert_eq!(
        refusal(call(&strict, "stock::adjust", json!(3)).await),
        "FX_DENIED"
    );
    assert_eq!(call(&loose, "stock::adjust", json!(3)).await.unwrap(), 3);
    assert_eq!(call(&strict, "stock::count", json!(4)).await.unwrap(), 4);

    for iii in [control, strict, loose, sealed] {
        iii.shutdown_async().await;
    }
}
