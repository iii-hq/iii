// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The Proven grade. A registration names its proof, and it is accepted whatever that is worth:
//! the engine has the proof checked in the background, asks who vouches for the program that
//! runs, and only the grade differs.
//!
//! The proof is the one of `proofs/lean/examples/Stock.lean`. Most tests have checkers that say
//! yes or no at once; the last ones take the real ones from `III_FX_CHECKERS`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use super::*;
use crate::protocol::ErrorBody;
use base64::Engine as _;
use iii_sandbox_contract::{
    ContentDigest, PROOF_OFFER, PROOF_VOUCH, PROOF_WITHDRAW, ProofOfferResponse, ProofState,
};

/// `stock::count` reads `stock:Stock`, and `stock::adjust` reads and writes it.
const PROOF: &[u8] = include_bytes!("../../../../../crates/iii-fx-proof/tests/stock.gz");

/// The fingerprint of the program of each function in it, and of the store that it has for
/// `stock::count`.
static PROGRAMS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    let mut export = Vec::new();
    std::io::copy(&mut flate2::read::GzDecoder::new(PROOF), &mut export).unwrap();
    let claims = iii_fx_proof::Export::read(&export)
        .unwrap()
        .claims()
        .unwrap();
    (claims.into_iter())
        .flat_map(|claim| {
            let function = std::iter::once((claim.function, claim.program));
            function.chain(claim.stores)
        })
        .collect()
});

/// Folders with two checkers each: `yes`, `no`, `slow` (it waits for a file) and `one`, which
/// has only one of them. Made once, before any check runs.
static CHECKERS: LazyLock<tempfile::TempDir> = LazyLock::new(|| {
    use std::os::unix::fs::PermissionsExt;
    let folder = tempfile::tempdir().unwrap();
    let count = r#"for proof; do :; done
        echo "accepted $(grep -cE '^."(axiom|def|thm|opaque|inductive)"' "$proof") declarations""#;
    let wait = format!(
        "while [ ! -e {}/go ]; do sleep 0.02; done\n{count}",
        folder.path().display()
    );
    for (kind, checker, does) in [
        ("yes", "con-ron", count),
        ("yes", "nanoda_bin", "exit 0"),
        ("no", "con-ron", count),
        (
            "no",
            "nanoda_bin",
            "echo 'theorem 7 does not follow'; exit 101",
        ),
        ("slow", "con-ron", &wait),
        ("slow", "nanoda_bin", "exit 0"),
        ("one", "con-ron", count),
    ] {
        let program = folder.path().join(kind).join(checker);
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(&program, format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
    }
    folder
});

fn checkers(kind: &str) -> Vec<PathBuf> {
    vec![CHECKERS.path().join(kind)]
}

/// An engine with checkers that accept every proof that reads.
async fn proving_engine() -> Arc<Engine> {
    let engine = sealing_engine().await;
    engine.fx_seal.set_proof_check(checkers("yes"), None);
    engine
}

fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

fn name() -> String {
    ContentDigest::of(PROOF).as_str().to_owned()
}

/// Any worker: here is a proof.
async fn offer_only(engine: &Arc<Engine>, proof: &[u8]) -> Result<ProofOfferResponse, ErrorBody> {
    let content = base64::engine::general_purpose::STANDARD.encode(proof);
    let digest = ContentDigest::of(proof);
    engine
        .fx_proof_offer(json!({"proof": digest, "content": content}))
        .await
}

async fn known(engine: &Arc<Engine>, proof: &[u8]) -> ProofOfferResponse {
    let digest = ContentDigest::of(proof);
    engine
        .fx_proof_offer(json!({"proof": digest}))
        .await
        .unwrap()
}

/// Offers it, and waits for the checkers.
async fn offer_this(engine: &Arc<Engine>, proof: &[u8]) -> Result<ProofOfferResponse, ErrorBody> {
    let mut answer = offer_only(engine, proof).await?;
    while answer.state == ProofState::Checking {
        tokio::time::sleep(Duration::from_millis(5)).await;
        answer = known(engine, proof).await;
    }
    Ok(answer)
}

async fn offer(engine: &Arc<Engine>) {
    let answer = offer_this(engine, PROOF).await.unwrap();
    assert_eq!(answer.state, ProofState::Checked, "{answer:?}");
}

/// Compose: this run executes these programs.
fn vouch(engine: &Engine, seal: &TestSeal) -> Result<(), ErrorBody> {
    engine.fx_proof_vouch(vouch_request(seal)).map(|_| ())
}

fn vouch_request(seal: &TestSeal) -> Value {
    json!({
        "control_token": testing::secret().as_str(),
        "namespace": seal.namespace,
        "worker": seal.worker,
        "seal_id": seal.seal_id,
        "package": digest('1'),
        "programs": *PROGRAMS,
    })
}

fn withdraw(engine: &Engine) {
    let request = json!({"control_token": testing::secret().as_str(), "proof": name()});
    engine.fx_proof_withdraw(request).unwrap();
}

/// `ready` with the package of `arm`: nothing changed while the worker started.
fn ready(engine: &Engine, seal: &TestSeal) {
    engine
        .fx_seal_ready(json!({
            "control_token": testing::secret().as_str(),
            "namespace": seal.namespace,
            "worker": seal.worker,
            "package": digest('1'),
            "receipt": {"run": seal.run, "boundary": SealBoundary::Jail},
        }))
        .expect("ready");
}

/// `items` at the file grade `grade`, with the proof.
fn with_proof(items: Value, grade: &str) -> Option<Value> {
    Some(json!({"list": items, "grade": grade, "proof": name()}))
}

fn reads_stock() -> Option<Value> {
    with_proof(json!([{"kind":"read","name":"stock:Stock"}]), "confirmed")
}

fn writes_stock(grade: &str) -> Option<Value> {
    with_proof(json!([{"kind":"write","name":"stock:Stock"}]), grade)
}

/// A live sealed `stock` worker with `stock::adjust` at the file grade `grade`. Compose vouches
/// for its programs, and nobody offered its proof yet.
async fn stock(
    engine: &Arc<Engine>,
    grade: &str,
) -> (TestSeal, WorkerConnection, mpsc::Receiver<Outbound>) {
    let seal = arm(engine, "stock", "confirmed");
    let (worker, mut rx) = testing::connect(engine, &seal).await;
    enable_fx_delivery(&worker);
    register_fx(
        engine,
        &worker,
        &mut rx,
        "stock::adjust",
        writes_stock(grade),
    )
    .await;
    ready(engine, &seal);
    vouch(engine, &seal).unwrap();
    (seal, worker, rx)
}

async fn info(engine: &Arc<Engine>, name: &str) -> Value {
    let module = EngineFunctionsWorker::new(engine.clone());
    let input = FunctionInfoInput {
        function_id: Some(name.to_owned()),
        function_ids: None,
        namespace: Some(NS.to_owned()),
    };
    match module.functions_info(input, None).await {
        FunctionResult::Success(FunctionInfoOutput::Single(detail)) => {
            serde_json::to_value(*detail).unwrap()
        }
        _ => panic!("no info for {name}"),
    }
}

/// Why the proof of `name` does not count, as the engine tells a reader.
async fn missing(engine: &Arc<Engine>, name: &str) -> String {
    let proof = info(engine, name).await["proof"].clone();
    assert_eq!(proof["counts"], false, "{proof}");
    proof["missing"].to_string()
}

/// Calls `stock::adjust` for real, from a caller whose one tier requires `grade`: whether
/// the worker got the call.
async fn reaches(engine: &Engine, grade: &str, delivered: &mut mpsc::Receiver<Outbound>) -> bool {
    let source = format!("{grade}::run");
    let (caller, mut replies) = caller_requiring(engine, grade, Uuid::new_v4()).await;
    let decision = preview(engine, &caller, &source, "stock::adjust", &mut replies).await;
    let sent = call("stock::adjust", Some(NS), Some((source.as_str(), &caller)));
    engine.router_msg(&caller, &sent).await.unwrap();
    let allowed = decision["allowed"] == true;
    if allowed {
        assert!(matches!(
            next_protocol_frame(delivered).await,
            Message::InvokeFunction { function_id, .. } if function_id == "stock::adjust"
        ));
    } else {
        match next_protocol_frame(&mut replies).await {
            Message::InvocationResult {
                error: Some(error), ..
            } => {
                assert_eq!(error.code, "FX_DENIED", "the preview and the call agree")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(delivered.try_recv().is_err(), "the worker never sees it");
    }
    engine.cleanup_worker(&caller).await;
    allowed
}

/// The same registration from five workers. All are accepted and can be called: what each one
/// can show for itself sets the grade, and nothing else.
#[tokio::test]
async fn every_registration_is_accepted_and_only_the_grade_differs() {
    let engine = proving_engine().await;
    offer(&engine).await;

    // Unsealed, and it names a proof: only its word.
    let (plain, mut rx) = connect(&engine, NS).await;
    enable_fx_delivery(&plain);
    register_fx(
        &engine,
        &plain,
        &mut rx,
        "stock::adjust",
        writes_stock("confirmed"),
    )
    .await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Confirmed);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("only the worker says")
    );
    assert!(reaches(&engine, "confirmed", &mut rx).await);
    assert!(!reaches(&engine, "enforced", &mut rx).await);
    // A proof that nobody offered, and one that is no text: the same grade as with none.
    for named in [json!("sha256:what"), json!(7), Value::Null] {
        let mut effects = writes_stock("confirmed").unwrap();
        effects["proof"] = named;
        register_fx(&engine, &plain, &mut rx, "stock::adjust", Some(effects)).await;
        assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Confirmed);
    }
    assert!(reaches(&engine, "confirmed", &mut rx).await);
    engine.cleanup_worker(&plain).await;

    // Sealed, with programs that nobody vouches for.
    let seal = arm(&engine, "stock", "confirmed");
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    enable_fx_delivery(&worker);
    register_fx(
        &engine,
        &worker,
        &mut rx,
        "stock::adjust",
        writes_stock("confirmed"),
    )
    .await;
    ready(&engine, &seal);
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("only the worker says")
    );
    assert!(reaches(&engine, "enforced", &mut rx).await);
    assert!(!reaches(&engine, "proven", &mut rx).await);

    // The same run, vouched for.
    vouch(&engine, &seal).unwrap();
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);
    assert_eq!(
        info(&engine, "stock::adjust").await["proof"]["counts"],
        true
    );
    assert!(reaches(&engine, "proven", &mut rx).await);
}

/// A registration never waits for a check, and neither does a call. The grade rises by itself
/// when the checkers are done, whether the proof or the registration came first.
#[tokio::test]
async fn a_function_is_live_at_once_and_its_grade_rises_when_the_check_is_done() {
    let engine = sealing_engine().await;
    engine.fx_seal.set_proof_check(checkers("slow"), None);
    let (_seal, worker, mut rx) = stock(&engine, "declared").await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Declared);
    assert!(missing(&engine, "stock::adjust").await.contains("offer it"));

    let answer = offer_only(&engine, PROOF).await.unwrap();
    assert_eq!(answer.state, ProofState::Checking);
    register_fx(&engine, &worker, &mut rx, "stock::count", reads_stock()).await;
    for name in ["stock::adjust", "stock::count"] {
        assert!(missing(&engine, name).await.contains("read the proof now"));
    }
    assert!(reaches(&engine, "declared", &mut rx).await);

    std::fs::write(CHECKERS.path().join("go"), "").unwrap();
    while known(&engine, PROOF).await.state == ProofState::Checking {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);
    assert_eq!(grade(&engine, "stock::count"), EarnedGrade::Proven);
    assert!(reaches(&engine, "proven", &mut rx).await);
    let proof = info(&engine, "stock::count").await["proof"].clone();
    assert_eq!(proof["checked_by"], json!(["con-ron", "nanoda_bin"]));
}

/// The proof of `stock::count` has its store too, and the one of `stock::adjust` does not. The
/// engine says what is taken for granted, for the store that the worker says it uses.
#[tokio::test]
async fn what_a_proof_takes_for_granted_is_shown() {
    let engine = proving_engine().await;
    offer(&engine).await;
    let (seal, worker, mut rx) = stock(&engine, "confirmed").await;
    let assumes = async |engine: &Arc<Engine>, name: &str| {
        let proof = info(engine, name).await["proof"].clone();
        assert_eq!(proof["counts"], true, "{proof}");
        proof["assumes"].clone()
    };
    let store = json!(["store stock:Stock"]);
    assert_eq!(assumes(&engine, "stock::adjust").await, store);

    // It does not say which store it uses: Redis, perhaps.
    register_fx(&engine, &worker, &mut rx, "stock::count", reads_stock()).await;
    assert_eq!(assumes(&engine, "stock::count").await, store);

    let mut effects = reads_stock().unwrap();
    effects["stores"] = json!(["stock:Stock", 7]);
    let named = Some(effects);
    register_fx(&engine, &worker, &mut rx, "stock::count", named.clone()).await;
    assert_eq!(assumes(&engine, "stock::count").await, Value::Null);
    // A store that the proof does not have is still taken for granted.
    let mut effects = writes_stock("confirmed").unwrap();
    effects["stores"] = json!(["stock:Stock"]);
    register_fx(&engine, &worker, &mut rx, "stock::adjust", Some(effects)).await;
    assert_eq!(assumes(&engine, "stock::adjust").await, store);

    // The build made another store than the proven one.
    let mut request = vouch_request(&seal);
    request["programs"]["stock:Stock"] = json!(digest('b'));
    engine.fx_proof_vouch(request).unwrap();
    assert_eq!(assumes(&engine, "stock::count").await, store);
    // A wrong value of `stores` is none, and costs the function nothing.
    let mut effects = reads_stock().unwrap();
    effects["stores"] = json!("stock:Stock");
    register_fx(&engine, &worker, &mut rx, "stock::count", Some(effects)).await;
    assert_eq!(grade(&engine, "stock::count"), EarnedGrade::Proven);
    assert_eq!(assumes(&engine, "stock::count").await, store);
}

#[tokio::test]
async fn a_proof_that_a_checker_refuses_costs_nothing_and_says_why() {
    let engine = sealing_engine().await;
    engine.fx_seal.set_proof_check(checkers("no"), None);
    let (_seal, _worker, mut rx) = stock(&engine, "confirmed").await;
    let answer = offer_this(&engine, PROOF).await.unwrap();
    assert_eq!(answer.state, ProofState::Refused);
    assert!(
        answer
            .reason
            .unwrap()
            .contains("nanoda_bin says: theorem 7")
    );
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("theorem 7 does not follow")
    );
    assert!(reaches(&engine, "enforced", &mut rx).await);

    // One checker is not enough.
    engine.fx_seal.set_proof_check(checkers("one"), None);
    let answer = offer_this(&engine, PROOF).await.unwrap();
    assert!(answer.reason.unwrap().contains("1 of the 2 checkers"));

    // It is not lost for good: with other checkers it is checked again.
    engine.fx_seal.set_proof_check(checkers("yes"), None);
    offer(&engine).await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);

    // What is no proof never gets to a checker.
    for bad in [&b"not gzip"[..], &PROOF[..PROOF.len() / 2]] {
        let answer = offer_this(&engine, bad).await.unwrap();
        assert_eq!(answer.state, ProofState::Refused, "{answer:?}");
    }
    let content = base64::engine::general_purpose::STANDARD.encode(b"another file");
    let lied = json!({"proof": digest('7'), "content": content});
    engine.fx_proof_offer(lied).await.unwrap();
    let answer = loop {
        let answer = engine
            .fx_proof_offer(json!({"proof": digest('7')}))
            .await
            .unwrap();
        if answer.state != ProofState::Checking {
            break answer;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(answer.reason.unwrap().contains("another digest"));
}

/// A proof can come in pieces, so that its worker can say other things meanwhile. A worker offers
/// it when it connects and when it registers, so two uploads of it can go at once.
#[tokio::test]
async fn a_proof_can_come_in_pieces() {
    let engine = proving_engine().await;
    let content = base64::engine::general_purpose::STANDARD.encode(PROOF);
    let size = content.len() / 3 + 1;
    let pieces: Vec<_> = content.as_bytes().chunks(size).collect();
    assert_eq!(pieces.len(), 3);
    let piece = async |proof: &str, at: usize| {
        let content = std::str::from_utf8(pieces[at]).unwrap();
        let offer = json!({"proof": proof, "content": content, "at": at * size, "more": at < 2});
        let answer = engine.fx_proof_offer(offer).await;
        answer.map(|answer| answer.state)
    };
    let (proof, other) = (name(), digest('7'));

    let missing = piece(&proof, 1).await.unwrap_err();
    assert!(missing.message.contains("is missing"), "{missing:?}");
    for (of, at) in [
        (&proof, 0),
        (&proof, 0),
        (&other, 0),
        (&proof, 1),
        (&proof, 0),
        (&other, 1),
    ] {
        assert_eq!(piece(of, at).await.unwrap(), ProofState::Needed);
        assert_eq!(known(&engine, PROOF).await.state, ProofState::Needed);
    }
    assert_eq!(piece(&proof, 2).await.unwrap(), ProofState::Checking);
    offer(&engine).await;
    // Now it is known, and nobody needs to send the rest.
    assert_eq!(piece(&proof, 0).await.unwrap(), ProofState::Checked);

    // Nobody fills the memory of the engine with pieces.
    let much = json!({"proof": digest('8'), "content": "A".repeat(100 << 20), "more": true});
    let refused = engine.fx_proof_offer(much).await.unwrap_err();
    assert!(refused.message.contains("bytes of base64"), "{refused:?}");
    let first = |of| json!({"proof": digest(of), "content": "AAAA", "more": true});
    for of in '0'..'7' {
        engine.fx_proof_offer(first(of)).await.unwrap();
    }
    let refused = engine.fx_proof_offer(first('9')).await.unwrap_err();
    assert!(refused.message.contains("too many"), "{refused:?}");
}

/// A worker works on a call of a restricted caller, and the engine refuses each call of the worker
/// that does not belong to it. A proof belongs to no call, and must not wait for a quiet moment.
#[tokio::test]
async fn a_proof_arrives_while_its_worker_is_busy() {
    let engine = proving_engine().await;
    let (_seal, worker, mut rx) = stock(&engine, "confirmed").await;
    let scope = serde_json::from_value(json!({
        "origin": {"worker": "agent"},
        "tiers": [{"name": "agent", "grade": "declared", "effects": {"read": "all"}}],
    }));
    let path = crate::fx::context::FxPath::try_from(vec![scope.unwrap()]).unwrap();
    let _busy = worker.fx_bindings.issue(DEFAULT_NAMESPACE, path).unwrap();
    for (function, code) in [("engine::fx::find", Some("FX_DENIED")), (PROOF_OFFER, None)] {
        let source = Some(("stock::adjust", &worker));
        let mut frame = call(function, Some(DEFAULT_NAMESPACE), source);
        if let Message::InvokeFunction { data, .. } = &mut frame {
            *data = json!({"proof": name()});
        }
        engine.router_msg(&worker, &frame).await.unwrap();
        match next_protocol_frame(&mut rx).await {
            Message::InvocationResult { error, .. } => {
                let said = error.map(|error| error.code);
                assert_eq!(said.as_deref(), code, "{function}");
            }
            other => panic!("expected an answer, got {other:?}"),
        }
    }
}

/// An engine that starts again asks for no content and runs no checker, as long as the checkers
/// are the same.
#[tokio::test]
async fn what_the_checkers_said_outlives_the_engine() {
    let records = tempfile::tempdir().unwrap();
    let engine_with = async |kind: &str| {
        let engine = sealing_engine().await;
        let records = records.path().to_owned();
        engine
            .fx_seal
            .set_proof_check(checkers(kind), Some(records));
        engine
    };
    let engine = engine_with("yes").await;
    assert_eq!(known(&engine, PROOF).await.state, ProofState::Needed);
    offer(&engine).await;

    let engine = engine_with("yes").await;
    let (_seal, _worker, _rx) = stock(&engine, "confirmed").await;
    assert_eq!(known(&engine, PROOF).await.state, ProofState::Checked);
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);

    let engine = engine_with("no").await;
    assert_eq!(known(&engine, PROOF).await.state, ProofState::Needed);
    let record = std::fs::read_dir(records.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(&record).unwrap();
    // Another meaning of `proven`, or of a store that is.
    for library in [iii_fx_proof::LIBRARY, iii_fx_proof::STORE] {
        let changed = text.replace(library, &digest('0'));
        assert_ne!(changed, text);
        std::fs::write(&record, changed).unwrap();
        let engine = engine_with("yes").await;
        assert_eq!(known(&engine, PROOF).await.state, ProofState::Needed);
    }
}

#[tokio::test]
async fn a_withdrawn_proof_leaves_enforced_and_every_function_registered() {
    let engine = proving_engine().await;
    let (_seal, _worker, mut delivered) = stock(&engine, "confirmed").await;
    offer(&engine).await;
    let detail = info(&engine, "stock::adjust").await;
    assert_eq!(detail["grade"], "proven");
    assert_eq!(
        detail["proof"]["claim"]["effects"],
        json!(["read stock:Stock", "write stock:Stock"])
    );
    assert_eq!(detail["proof"]["claim"]["laws"], json!([]));
    assert_eq!(
        detail["proof"]["claim"]["program"],
        PROGRAMS["stock::adjust"]
    );
    assert!(reaches(&engine, "proven", &mut delivered).await);

    withdraw(&engine);
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("withdrawn")
    );
    assert!(!reaches(&engine, "proven", &mut delivered).await);
    assert!(reaches(&engine, "enforced", &mut delivered).await);
    // Offering it again does not bring it back.
    assert_eq!(
        offer_only(&engine, PROOF).await.unwrap_err().code,
        "FX_PROOF_REFUSED"
    );
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
}

#[tokio::test]
async fn a_proof_stands_in_for_coverage_but_not_for_the_seal() {
    let engine = proving_engine().await;
    let (seal, _worker, _rx) = stock(&engine, "declared").await;
    offer(&engine).await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);

    testing::revoke(&engine, &seal, SealRevokeReason::Lost);
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Declared);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("no live seal")
    );
}

/// The code changed and the proof did not: the build made another program than the one that the
/// proof is about. The function is there, and only its grade goes.
#[tokio::test]
async fn a_program_that_changed_after_its_proof_is_not_proven() {
    let engine = proving_engine().await;
    let (seal, _worker, mut rx) = stock(&engine, "confirmed").await;
    offer(&engine).await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);

    let mut changed = vouch_request(&seal);
    changed["programs"]["stock::adjust"] = json!(digest('b'));
    engine.fx_proof_vouch(changed).unwrap();
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    let why = missing(&engine, "stock::adjust").await;
    assert!(
        why.contains("the code changed after it was proved"),
        "{why}"
    );
    assert!(reaches(&engine, "enforced", &mut rx).await);
    assert!(!reaches(&engine, "proven", &mut rx).await);
}

#[tokio::test]
async fn a_registration_that_hides_an_effect_of_its_proof_is_not_proven() {
    let engine = proving_engine().await;
    let (_seal, worker, mut rx) = stock(&engine, "confirmed").await;
    offer(&engine).await;

    // It states only a read: a policy would not see the write.
    register_fx(&engine, &worker, &mut rx, "stock::adjust", reads_stock()).await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("it can write stock:Stock")
    );

    let deletes = with_proof(json!([{"kind":"delete","name":"stock:Stock"}]), "confirmed");
    register_fx(&engine, &worker, &mut rx, "stock::adjust", deletes).await;
    assert_eq!(
        grade(&engine, "stock::adjust"),
        EarnedGrade::Proven,
        "a delete covers it"
    );

    // A write does not cover a delete: `stock::clear` removes what others stored.
    let on = |kind: &str| json!({"kind": kind, "name": "stock:Stock"});
    let writes = with_proof(json!([on("read"), on("write")]), "confirmed");
    register_fx(&engine, &worker, &mut rx, "stock::clear", writes).await;
    let why = missing(&engine, "stock::clear").await;
    assert!(why.contains("it can delete stock:Stock"), "{why}");
    let deletes = with_proof(json!([on("delete")]), "confirmed");
    register_fx(&engine, &worker, &mut rx, "stock::clear", deletes).await;
    assert_eq!(grade(&engine, "stock::clear"), EarnedGrade::Proven);

    // It names a proof that says nothing of it.
    let other = with_proof(json!([]), "confirmed");
    register_fx(&engine, &worker, &mut rx, "stock::other", other).await;
    assert_eq!(grade(&engine, "stock::other"), EarnedGrade::Enforced);
    assert!(
        missing(&engine, "stock::other")
            .await
            .contains("says nothing of this function")
    );
}

#[tokio::test]
async fn compose_vouches_for_one_run_of_one_package() {
    let engine = proving_engine().await;
    let seal = arm(&engine, "stock", "confirmed");
    let (_worker, _rx) = testing::connect(&engine, &seal).await;
    // Armed only: the package can still change before the receipt.
    let early = vouch(&engine, &seal).unwrap_err();
    assert_eq!(early.code, "FX_SEAL_INVALID");
    ready(&engine, &seal);
    for (key, value, code) in [
        ("package", json!(digest('9')), "FX_PROOF_PACKAGE"),
        (
            "seal_id",
            json!(Uuid::new_v4().simple().to_string()),
            "FX_SEAL_INVALID",
        ),
        ("worker", json!("orders"), "FX_SEAL_UNBOUND"),
    ] {
        let mut request = vouch_request(&seal);
        request[key] = value;
        assert_eq!(
            engine.fx_proof_vouch(request).unwrap_err().code,
            code,
            "{key}"
        );
    }
    // The package changed while the worker started: `testing::ready` says so.
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    let seal = arm(&engine, "stock", "confirmed");
    testing::ready(&engine, &seal, SealBoundary::Vm);
    assert_eq!(vouch(&engine, &seal).unwrap_err().code, "FX_PROOF_PACKAGE");
}

#[tokio::test]
async fn a_new_run_must_be_vouched_for_again() {
    let engine = proving_engine().await;
    let (seal, worker, _rx) = stock(&engine, "confirmed").await;
    offer(&engine).await;
    testing::revoke(&engine, &seal, SealRevokeReason::Stop);
    engine.cleanup_worker(&worker).await;
    assert!(vouch(&engine, &seal).is_err(), "the run has ended");

    let seal = arm(&engine, "stock", "confirmed");
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    enable_fx_delivery(&worker);
    register_fx(
        &engine,
        &worker,
        &mut rx,
        "stock::adjust",
        writes_stock("confirmed"),
    )
    .await;
    ready(&engine, &seal);
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    // What the checkers said still holds: it is about a program, not about a run.
    vouch(&engine, &seal).unwrap();
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);
}

#[tokio::test]
async fn an_untrusted_or_breached_worker_is_never_proven() {
    let engine = proving_engine().await;
    offer(&engine).await;
    let seal = arm(&engine, "stock", "self-declared");
    let (worker, mut rx) = testing::connect(&engine, &seal).await;
    enable_fx_delivery(&worker);
    register_fx(
        &engine,
        &worker,
        &mut rx,
        "stock::adjust",
        writes_stock("confirmed"),
    )
    .await;
    ready(&engine, &seal);
    vouch(&engine, &seal).unwrap();
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::SelfDeclared);
    assert!(
        missing(&engine, "stock::adjust")
            .await
            .contains("a ceiling")
    );

    let engine = proving_engine().await;
    offer(&engine).await;
    let (mut seal, _worker, _rx) = stock(&engine, "confirmed").await;
    testing::page(&engine, &mut seal, &[("evil.example", 443)], 0, false).unwrap();
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Unknown);
}

#[tokio::test]
async fn anyone_offers_and_only_the_control_secret_vouches_or_withdraws() {
    let engine = proving_engine().await;
    let (seal, worker, mut rx) = stock(&engine, "confirmed").await;
    let forged = json!({"control_token": "0".repeat(64), "proof": name()});
    assert!(engine.fx_proof_withdraw(forged).is_err());
    let mut forged = vouch_request(&seal);
    forged["control_token"] = json!("0".repeat(64));
    assert!(engine.fx_proof_vouch(forged).is_err());

    // The sealed worker itself, over its own connection.
    let withdrawal = json!({"control_token": testing::secret().as_str(), "proof": name()});
    let content = base64::engine::general_purpose::STANDARD.encode(PROOF);
    for (function, data, refused) in [
        (PROOF_VOUCH, vouch_request(&seal), true),
        (PROOF_WITHDRAW, withdrawal, true),
        (
            PROOF_OFFER,
            json!({"proof": name(), "content": content}),
            false,
        ),
    ] {
        let source = Some(("stock::adjust", &worker));
        let mut frame = call(function, Some(DEFAULT_NAMESPACE), source);
        if let Message::InvokeFunction { data: sent, .. } = &mut frame {
            *sent = data;
        }
        engine.router_msg(&worker, &frame).await.unwrap();
        match next_protocol_frame(&mut rx).await {
            Message::InvocationResult { error, .. } => {
                let code = error.map(|error| error.code);
                assert_eq!(
                    code.as_deref(),
                    refused.then_some("FORBIDDEN"),
                    "{function}"
                )
            }
            other => panic!("expected an answer, got {other:?}"),
        }
    }
    while known(&engine, PROOF).await.state == ProofState::Checking {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);
}

/// `engine::fx::find` as a call from `caller`'s function `source`.
async fn find(
    engine: &Engine,
    caller: &WorkerConnection,
    source: &str,
    query: Value,
    replies: &mut mpsc::Receiver<Outbound>,
) -> Value {
    let mut frame = call(
        "engine::fx::find",
        Some(DEFAULT_NAMESPACE),
        Some((source, caller)),
    );
    if let Message::InvokeFunction { data, .. } = &mut frame {
        *data = query;
    }
    engine.router_msg(caller, &frame).await.unwrap();
    match next_protocol_frame(replies).await {
        Message::InvocationResult {
            result: Some(value),
            error: None,
            ..
        } => value,
        Message::InvocationResult {
            error: Some(error), ..
        } => json!({"error": error.message}),
        other => panic!("expected an answer, got {other:?}"),
    }
}

fn found(answer: &Value, list: &str) -> Vec<String> {
    let items = answer[list].as_array().cloned().unwrap_or_default();
    items
        .iter()
        .map(|item| item["function_id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_search_by_effect_follows_the_proof_and_the_scope_of_the_caller() {
    let engine = proving_engine().await;
    let (_seal, worker, mut rx) = stock(&engine, "confirmed").await;
    register_fx(&engine, &worker, &mut rx, "stock::count", reads_stock()).await;
    offer(&engine).await;
    // The convincing one: it states no write itself, and calls the one that writes.
    let (shop, mut shop_rx) = connect(&engine, NS).await;
    enable_fx_delivery(&shop);
    let calls = |target: &str| effects(json!([{"kind":"call","function":target}]));
    register_fx(
        &engine,
        &shop,
        &mut shop_rx,
        "shop::report",
        calls("stock::adjust"),
    )
    .await;
    register_fx(
        &engine,
        &shop,
        &mut shop_rx,
        "shop::legacy",
        calls("old::sync"),
    )
    .await;
    register_fx(
        &engine,
        &shop,
        &mut shop_rx,
        "shop::quiet",
        calls("stock::count"),
    )
    .await;

    let (agent, mut replies) = caller_requiring(&engine, "proven", Uuid::new_v4()).await;
    let clean = json!({"namespace": NS, "never": ["write", "connect", "io"],
        "function_ids": ["stock::adjust", "stock::count", "shop::report", "shop::legacy", "shop::quiet"]});
    let answer = find(&engine, &agent, "proven::run", clean.clone(), &mut replies).await;
    assert_eq!(
        found(&answer, "matches"),
        ["stock::count", "shop::quiet"],
        "{answer}"
    );
    assert_eq!(found(&answer, "undecided"), ["shop::legacy"]);
    assert_eq!(
        answer["undecided"][0]["missing"],
        json!(["old::sync is called, and nothing registers it now"])
    );
    assert_eq!(answer["matches"][0]["laws"], json!(["retry", "silent"]));
    assert_eq!(answer["matches"][0]["safe_to_retry"], true);
    assert_eq!(
        answer["matches"][1]["safe_to_retry"], false,
        "no proof of its own"
    );

    // Only what this caller may call now: its tier wants proven chains.
    let mut callable = clean.clone();
    callable["callable"] = json!(true);
    let answer = find(
        &engine,
        &agent,
        "proven::run",
        callable.clone(),
        &mut replies,
    )
    .await;
    assert_eq!(found(&answer, "matches"), ["stock::count"]);
    let refused = answer["refused"].as_array().unwrap();
    assert!(
        refused
            .iter()
            .any(|item| item["function_id"] == "shop::quiet"
                && item["error"]["details"]["grade_required"] == "proven"),
        "{answer}"
    );
    // What the search says and what a call gets are the same decision.
    for (id, expected) in [("stock::count", true), ("shop::quiet", false)] {
        let decision = preview(&engine, &agent, "proven::run", id, &mut replies).await;
        assert_eq!(decision["allowed"], expected, "{id}");
    }

    // The proof goes: the same search from the same session has another answer at once, and
    // says what the condition is.
    let laws = json!({"namespace": NS, "laws": ["silent"], "callable": true});
    let answer = find(&engine, &agent, "proven::run", laws.clone(), &mut replies).await;
    assert_eq!(found(&answer, "matches"), ["stock::count"]);
    let version = answer["graph_version"].clone();
    withdraw(&engine);
    let answer = find(&engine, &agent, "proven::run", laws, &mut replies).await;
    assert_eq!(found(&answer, "matches"), Vec::<String>::new());
    assert_ne!(answer["graph_version"], version);
    assert!(
        answer["hint"].as_str().unwrap().contains("checked proof"),
        "{answer}"
    );
    let answer = find(&engine, &agent, "proven::run", callable, &mut replies).await;
    assert_eq!(found(&answer, "matches"), Vec::<String>::new());
    assert!(
        answer["hint"]
            .as_str()
            .unwrap()
            .contains("refuses each of them"),
        "{answer}"
    );

    // The indirect writer, with the way to the write.
    let writers = json!({"namespace": NS, "does": ["write stock:Stock"]});
    let answer = find(&engine, &agent, "proven::run", writers, &mut replies).await;
    let via = |id: &str| {
        let items = answer["matches"].as_array().unwrap();
        items.iter().find(|item| item["function_id"] == id).unwrap()["via"].clone()
    };
    assert_eq!(found(&answer, "matches").len(), 2, "{answer}");
    assert_eq!(via("stock::adjust"), json!([["stock::adjust"]]));
    assert_eq!(
        via("shop::report"),
        json!([["shop::report", "stock::adjust"]])
    );

    for bad in [
        json!({"never": ["append x"]}),
        json!({"laws": ["pure"]}),
        json!({"limit": 0}),
        json!({"nevr": ["write"]}),
    ] {
        let answer = find(&engine, &agent, "proven::run", bad, &mut replies).await;
        assert!(answer["error"].is_string(), "{answer}");
    }
    // No search called a candidate.
    assert!(rx.try_recv().is_err() && shop_rx.try_recv().is_err());
}

/// Sends a call of `target` and lets the worker leave before it answers. The new connection of
/// the same run registers both functions again. Whether the call reached it.
async fn after_a_lost_worker(target: &str, proved: bool, observed: bool) -> bool {
    let engine = proving_engine().await;
    let (seal, first, mut delivered) = stock(&engine, "confirmed").await;
    register_fx(
        &engine,
        &first,
        &mut delivered,
        "stock::count",
        reads_stock(),
    )
    .await;
    if proved {
        offer(&engine).await;
    }
    let (caller, mut replies) = connect(&engine, NS).await;
    register(&engine, &caller, "app::run", effects(json!([]))).await;
    if observed {
        let observe = serde_json::from_value(json!({"type": "observe", "id": "watch",
            "source": {"function_id": target, "namespace": NS},
            "target": {"function_id": "app::run", "namespace": NS}}))
        .unwrap();
        engine.router_msg(&caller, &observe).await.unwrap();
        while engine.observers.observer_count(NS, target) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    let sent = call(target, Some(NS), Some(("app::run", &caller)));
    engine.router_msg(&caller, &sent).await.unwrap();
    loop {
        if let Message::InvokeFunction { function_id, .. } =
            next_protocol_frame(&mut delivered).await
        {
            assert_eq!(function_id, target);
            break;
        }
    }
    engine.cleanup_worker(&first).await;

    let (second, mut delivered) = testing::connect(&engine, &seal).await;
    enable_fx_delivery(&second);
    register_fx(
        &engine,
        &second,
        &mut delivered,
        "stock::adjust",
        writes_stock("confirmed"),
    )
    .await;
    register_fx(
        &engine,
        &second,
        &mut delivered,
        "stock::count",
        reads_stock(),
    )
    .await;
    tokio::select! {
        again = next_protocol_frame(&mut delivered) => {
            let Message::InvokeFunction { invocation_id, function_id, .. } = again else {
                panic!("expected the call again, got {again:?}");
            };
            assert_eq!(function_id, target);
            let answer = Message::InvocationResult {
                invocation_id: invocation_id.unwrap(), function_id, result: Some(json!(42)),
                error: None, traceparent: None, baggage: None, matched: None, delivered: false,
            };
            engine.router_msg(&second, &answer).await.unwrap();
            loop {
                if let Message::InvocationResult { result, error, .. } = next_protocol_frame(&mut replies).await {
                    assert_eq!((result, error.map(|error| error.code)), (Some(json!(42)), None));
                    return true;
                }
            }
        }
        error = async {
            loop {
                if let Message::InvocationResult { error: Some(error), .. } = next_protocol_frame(&mut replies).await {
                    return error;
                }
            }
        } => {
            assert_eq!(error.code, "invocation_stopped");
            false
        }
    }
}

#[tokio::test]
async fn a_lost_call_runs_again_only_when_a_proof_shows_that_it_changed_nothing() {
    assert!(after_a_lost_worker("stock::count", true, false).await);
    // Without the proof nobody knows, whatever the function states.
    assert!(!after_a_lost_worker("stock::count", false, false).await);
    // Proven, and it writes: another write can have come between.
    assert!(!after_a_lost_worker("stock::adjust", true, false).await);
    // An observer would be told twice.
    assert!(!after_a_lost_worker("stock::count", true, true).await);
}

/// With `III_FX_CHECKERS`: the real checkers, on the real proof and on one that lies.
#[tokio::test]
async fn the_real_checkers_decide() {
    let Some(folder) = std::env::var_os("III_FX_CHECKERS").map(PathBuf::from) else {
        return;
    };
    let engine = sealing_engine().await;
    engine.fx_seal.set_proof_check(vec![folder], None);
    let (_seal, _worker, _rx) = stock(&engine, "confirmed").await;
    let lie = lied();
    let answer = offer_this(&engine, &lie).await.unwrap();
    assert_eq!(answer.state, ProofState::Refused, "{answer:?}");
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Enforced);
    offer(&engine).await;
    assert_eq!(grade(&engine, "stock::adjust"), EarnedGrade::Proven);
}

/// The proof of `stock::count` as the proof of `stock::adjust`.
fn lied() -> Vec<u8> {
    use std::io::{Read as _, Write as _};
    let mut text = String::new();
    flate2::read::GzDecoder::new(PROOF)
        .read_to_string(&mut text)
        .unwrap();
    let mut lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let theorems: Vec<usize> = (0..lines.len())
        .filter(|at| lines[*at].get("thm").is_some())
        .collect();
    let [.., count, adjust, _] = theorems[..] else {
        panic!("three theorems")
    };
    lines[adjust]["thm"]["value"] = lines[count]["thm"]["value"].clone();
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    for line in lines {
        writeln!(packed, "{line}").unwrap();
    }
    packed.finish().unwrap()
}
