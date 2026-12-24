// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::super::Nothing;
use super::*;

const MASK: Option<[u8; 4]> = Some([7, 0, 250, 33]);
const WAIT: Duration = Duration::from_secs(10);

fn request(path: &str) -> Vec<u8> {
    format!(
        "GET {path} HTTP/1.1\r\nHost: engine\r\nAuthorization: Bearer t-1\r\nX-Odd:  a \r\n\r\n"
    )
    .into_bytes()
}

const UPGRADE: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nx-iii: a\r\n\r\n";

/// A connection through the relay, and the engine's side of it, after the upgrade.
struct Line {
    worker: TcpStream,
    engine: TcpStream,
}

impl Line {
    async fn new(relay: &Relay, engine: &TcpListener, path: &str) -> Line {
        let mut worker = TcpStream::connect(("127.0.0.1", relay.port))
            .await
            .expect("the relay");
        worker.write_all(&request(path)).await.expect("a request");
        let (mut engine, _) = engine.accept().await.expect("a connection");
        assert_eq!(exact(&mut engine, request(path).len()).await, request(path));
        engine.write_all(UPGRADE).await.expect("an answer");
        assert_eq!(exact(&mut worker, UPGRADE.len()).await, UPGRADE);
        Line { worker, engine }
    }

    async fn worker_sends(&mut self, message: &Value) {
        let frame = Frame::text(&message.to_string(), MASK);
        self.worker.write_all(&frame.raw).await.expect("a message");
    }

    /// The next message that the engine gets.
    async fn engine_gets(&mut self) -> Value {
        json_of(&mut self.engine).await
    }

    async fn worker_gets(&mut self) -> Value {
        json_of(&mut self.worker).await
    }

    async fn has_ended(mut self) {
        for stream in [&mut self.worker, &mut self.engine] {
            let read = tokio::time::timeout(WAIT, stream.read(&mut [0; 8])).await;
            // A reset is an end too.
            assert_eq!(read.expect("the end").unwrap_or(0), 0);
        }
    }
}

async fn exact(from: &mut TcpStream, length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    let read = tokio::time::timeout(WAIT, from.read_exact(&mut bytes)).await;
    read.expect("in time").expect("bytes");
    bytes
}

async fn json_of(from: &mut TcpStream) -> Value {
    let read = tokio::time::timeout(WAIT, Frame::read(from)).await;
    let frame = read.expect("in time").expect("a frame").expect("a frame");
    let mut text = Vec::new();
    frame.add_to(&mut text);
    serde_json::from_slice(&text).expect("JSON")
}

async fn bench() -> (TcpListener, Relay) {
    let engine = TcpListener::bind(("127.0.0.1", 0)).await.expect("a port");
    let port = engine.local_addr().expect("an address").port();
    (engine, Relay::start(port).await.expect("the relay"))
}

fn call(function: &str, id: u32) -> Value {
    json!({ "type": "invokefunction", "function_id": function, "invocation_id": id,
            "data": { "id": id }, "namespace": "default",
            "caller": { "function_id": "queue::run" } })
}

fn fails(function: &str, error: CallError, after: u64, times: Option<u64>) -> CallFail {
    CallFail {
        function: function.into(),
        peer: None,
        error,
        after,
        times,
    }
}

fn restart() -> CallError {
    CallError::Restart {
        restart: Nothing {},
    }
}

fn answer(code: &str) -> CallError {
    CallError::Answer {
        code: code.into(),
        message: "no answer".into(),
    }
}

/// Bytes with no meaning, the same in each run.
fn noise(length: usize) -> Vec<u8> {
    let mut seed = 0x9e37_79b9_u32;
    let next = |_| {
        seed = seed.wrapping_mul(0x01f1_23bb).rotate_left(7) ^ 0x5bd1;
        seed as u8
    };
    (0..length).map(next).collect()
}

/// Frames of each kind: text in parts with a ping between them, binary, long, empty.
fn frames(mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for length in [0, 5, 125, 126, 70_000] {
        let text = json!({ "type": "logs", "text": "é".repeat(length) }).to_string();
        bytes.extend(Frame::text(&text, mask).raw);
    }
    let whole = Frame::text(&call("shop::other", 1).to_string(), None).raw;
    let payload = whole[whole.len() - call("shop::other", 1).to_string().len()..].to_vec();
    let (first, second) = payload.split_at(20);
    let part = |opcode: u8, payload: &[u8]| {
        let mut frame = vec![
            opcode,
            payload.len() as u8 | if mask.is_some() { 0x80 } else { 0 },
        ];
        frame.extend(mask.iter().flatten());
        let mask = mask.unwrap_or_default();
        let masked = payload.iter().zip(mask.iter().cycle());
        frame.extend(masked.map(|(byte, mask)| byte ^ mask));
        frame
    };
    assert!(second.len() > 125, "{}", second.len());
    let (second, third) = second.split_at(100);
    bytes.extend(part(0x01, first));
    bytes.extend(part(0x89, b"a ping"));
    bytes.extend(part(0x00, second));
    bytes.extend(part(0x00, b""));
    bytes.extend(part(0x80, third));
    bytes.extend(part(0x82, &noise(90)));
    bytes.extend(part(0x02, &noise(3)));
    bytes.extend(part(0x80, &noise(4)));
    bytes.extend(part(0x8a, b""));
    bytes
}

/// The relay has an entry, and no call of its function: each byte is the one that came.
#[tokio::test]
async fn each_byte_goes_through_as_it_came() {
    let (engine, relay) = bench().await;
    relay.open(&[fails("shop::job", restart(), 0, None)]);
    let binary = noise(300_000);
    for (path, asked, told) in [
        ("/", frames(MASK), frames(None)),
        ("/?a=1", frames(MASK), frames(None)),
        ("/otel", binary.clone(), binary.clone()),
        ("/ws/channels/c-1?dir=read", binary.clone(), binary),
    ] {
        let mut line = Line::new(&relay, &engine, path).await;
        let Line { worker, engine } = &mut line;
        let send = async {
            // In parts that end in the middle of a frame.
            for part in asked.chunks(1_021) {
                worker.write_all(part).await.expect("bytes");
            }
        };
        let (got, ()) = tokio::join!(exact(engine, asked.len()), send);
        assert!(got == asked, "{path}: what the engine got");
        let send = async { engine.write_all(&told).await.expect("bytes") };
        let (got, ()) = tokio::join!(exact(worker, told.len()), send);
        assert!(got == told, "{path}: what the worker got");
        // The end of the worker is the end for the engine, and there is no byte more.
        worker.shutdown().await.expect("the end");
        let mut rest = Vec::new();
        engine.read_to_end(&mut rest).await.expect("the end");
        assert_eq!(rest, b"");
    }
    let taken = relay.close();
    assert!(taken.stopped.is_empty() && taken.happened.is_empty());
    relay.readable().expect("each message");
}

/// The engine refuses a connection with no token before the upgrade.
#[tokio::test]
async fn a_refusal_of_the_engine_is_the_answer() {
    let (engine, relay) = bench().await;
    let mut worker = TcpStream::connect(("127.0.0.1", relay.port))
        .await
        .expect("the relay");
    let mut two = request("/otel");
    two.extend(request("/"));
    worker.write_all(&two).await.expect("two requests");
    let (mut side, _) = engine.accept().await.expect("a connection");
    let refusal = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 4\r\n\r\nno t";
    assert_eq!(
        exact(&mut side, request("/otel").len()).await,
        request("/otel")
    );
    side.write_all(refusal).await.expect("an answer");
    // A second request on this connection would be one that nobody read.
    assert_eq!(side.read(&mut [0; 8]).await.expect("the end"), 0);
    drop(side);
    let mut got = Vec::new();
    let _ = worker.read_to_end(&mut got).await;
    assert_eq!(got, refusal);
}

#[tokio::test]
async fn a_call_that_fails_does_not_reach_the_engine() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[fails("shop::job", answer("TIMEOUT"), 1, Some(2))]);
    assert_eq!(relay.pending(), Pending::Call);

    // The first one goes well.
    line.worker_sends(&call("shop::job", 1)).await;
    assert_eq!(line.engine_gets().await, call("shop::job", 1));
    for id in [2, 3] {
        line.worker_sends(&call("shop::job", id)).await;
        let error = json!({ "code": "TIMEOUT", "message": "no answer" });
        assert_eq!(
            line.worker_gets().await,
            json!({ "type": "invocationresult", "invocation_id": id,
                    "function_id": "shop::job", "error": error })
        );
    }
    assert_eq!(relay.pending(), Pending::Nothing);
    line.worker_sends(&call("shop::other", 4)).await;
    line.worker_sends(&call("shop::job", 5)).await;
    assert_eq!(line.engine_gets().await, call("shop::other", 4));
    assert_eq!(line.engine_gets().await, call("shop::job", 5));
    assert_eq!(relay.pending(), Pending::Nothing);
    assert_eq!(relay.calls(), 4);

    let taken = relay.close();
    assert_eq!(taken.happened, BTreeSet::from([0]));
    assert_eq!(taken.restarts, 0);
    let ids: Vec<&Value> = taken
        .stopped
        .iter()
        .map(|call| &call.payload["id"])
        .collect();
    assert_eq!(ids, [2, 3]);
    let first = &taken.stopped[0];
    assert_eq!(first.function_id, "shop::job");
    assert_eq!(first.namespace.as_deref(), Some("default"));
    assert_eq!(first.caller_function.as_deref(), Some("queue::run"));

    // After the step nothing fails.
    line.worker_sends(&call("shop::job", 6)).await;
    assert_eq!(line.engine_gets().await, call("shop::job", 6));
    assert!(relay.close().stopped.is_empty());
}

fn waits(function: &str, after: u64) -> CallWait {
    CallWait {
        function: function.into(),
        peer: None,
        after,
        steps: Vec::new(),
    }
}

async fn waiting(relay: &Relay) -> BTreeSet<usize> {
    let waiting = tokio::time::timeout(WAIT, relay.waiting()).await;
    waiting.expect("a call that waits")
}

/// What the worker sends after a call that waits goes on, and then the call, each with the bytes
/// that came.
#[tokio::test]
async fn a_call_that_waits_stops_no_other_message() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[]);
    relay.hold(&[waits("shop::job", 1), waits("shop::none", 0)]);
    let frame = |id: u32| Frame::text(&call("shop::job", id).to_string(), MASK).raw;
    let late = [frame(3), frames(MASK), frame(4)].concat();
    for bytes in [&frame(1), &frame(2), &late] {
        line.worker.write_all(bytes).await.expect("messages");
    }
    assert_eq!(waiting(&relay).await, BTreeSet::from([0]));
    let first = [frame(1), late].concat();
    assert_eq!(exact(&mut line.engine, first.len()).await, first);
    // The engine still answers the worker.
    let answer = frames(None);
    line.engine.write_all(&answer).await.expect("an answer");
    assert_eq!(exact(&mut line.worker, answer.len()).await, answer);

    relay.go(&BTreeSet::from([0]));
    assert_eq!(exact(&mut line.engine, frame(2).len()).await, frame(2));
    assert!(!relay.is_done(), "nobody called shop::none");
    let taken = relay.close();
    assert_eq!(taken.waited, BTreeSet::from([0]));
    assert!(taken.stopped.is_empty() && taken.happened.is_empty());
}

/// An entry of `fails` names the call that waits too: it fails when the check lets it go. A call of
/// the same function in between goes well.
#[tokio::test]
async fn a_call_that_waits_can_fail_then() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[fails("shop::job", answer("DENIED"), 0, Some(1))]);
    relay.hold(&[waits("shop::job", 0)]);
    for id in [1, 2] {
        line.worker_sends(&call("shop::job", id)).await;
    }
    assert_eq!(waiting(&relay).await, BTreeSet::from([0]));
    assert_eq!(line.engine_gets().await, call("shop::job", 2));
    assert!(!relay.is_done(), "it waits");
    relay.go(&BTreeSet::from([0]));
    assert!(relay.is_done());
    let failed = line.worker_gets().await;
    assert_eq!(failed["invocation_id"], 1);
    assert_eq!(failed["error"]["code"], "DENIED");
    let taken = relay.close();
    assert_eq!(taken.happened, BTreeSet::from([0]));
    assert_eq!(taken.stopped.len(), 1);
    assert_eq!(taken.stopped[0].payload["id"], 1);
}

/// The step ends, or the connection: the call goes on, or it is lost and in the record.
#[tokio::test]
async fn no_call_waits_for_ever_and_none_is_lost_in_silence() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[]);
    relay.hold(&[waits("shop::job", 0)]);
    line.worker_sends(&call("shop::job", 1)).await;
    waiting(&relay).await;
    assert!(relay.close().stopped.is_empty());
    assert_eq!(line.engine_gets().await, call("shop::job", 1));

    relay.open(&[]);
    relay.hold(&[waits("shop::job", 0)]);
    line.worker_sends(&call("shop::job", 2)).await;
    waiting(&relay).await;
    line.worker.shutdown().await.expect("the end");
    line.has_ended().await;
    relay.go(&BTreeSet::from([0]));
    let taken = relay.close();
    assert_eq!(taken.stopped.len(), 1);
    assert_eq!(taken.stopped[0].payload["id"], 2);
}

/// A call that still waits at the end of its case goes on, or fails, before that end. So no entry of
/// the next case is for it, and that case has no use by it.
#[tokio::test]
async fn a_call_that_waits_at_the_end_is_of_its_own_case() {
    let (relay, _beside, _here, mut there) = with_a_peer().await;
    let fail = |code: &str| CallFail {
        peer: Some(peer(1)),
        ..fails("shop::job", answer(code), 0, Some(1))
    };
    let wait = CallWait {
        peer: Some(peer(1)),
        ..waits("shop::job", 0)
    };
    for (id, fails_there) in [(1, true), (2, false)] {
        let entries = [fail("FIRST")];
        relay.open(&entries[..usize::from(fails_there)]);
        relay.hold(std::slice::from_ref(&wait));
        there.worker_sends(&call("shop::job", id)).await;
        waiting(&relay).await;
        relay.let_all_go(WAIT).await.expect("no call waits");
        let first = relay.close();
        relay.open(&[fail("NEXT")]);
        if fails_there {
            assert_eq!(there.worker_gets().await["error"]["code"], "FIRST");
        } else {
            assert_eq!(there.engine_gets().await, call("shop::job", id));
        }
        let failed = usize::from(fails_there);
        assert_eq!(
            (first.happened.len(), first.stopped.len()),
            (failed, failed)
        );
        let next = relay.close();
        assert!(next.happened.is_empty() && next.stopped.is_empty());
    }
}

/// The peer takes no message: the check ends with an error that names the call and the peer.
// Windows takes one send of any size into its own buffer, so this call goes on there.
#[cfg(unix)]
#[tokio::test]
async fn a_call_that_cannot_go_on_ends_the_check() {
    let (relay, _beside, _here, mut there) = with_a_peer().await;
    relay.open(&[]);
    relay.hold(&[CallWait {
        peer: Some(peer(1)),
        ..waits("shop::job", 0)
    }]);
    let mut large = call("shop::job", 1);
    large["data"]["text"] = "a".repeat(12 << 20).into();
    there.worker_sends(&large).await;
    waiting(&relay).await;
    let error = relay.let_all_go(Duration::from_secs(1)).await;
    let error = error.expect_err("it does not go on").to_string();
    let call = "a call of `shop::job` to the engine of the `peer` main:1 waited";
    assert!(error.contains(call), "{error}");
}

/// After the end of the connection of a case nobody lets a call go: not one that waits, and not a
/// later one.
#[tokio::test]
async fn with_no_more_steps_no_call_of_the_step_waits() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[]);
    relay.hold(&[waits("shop::job", 0), waits("shop::job", 1)]);
    line.worker_sends(&call("shop::job", 1)).await;
    waiting(&relay).await;
    relay.let_all_go(WAIT).await.expect("no call waits");
    line.worker_sends(&call("shop::job", 2)).await;
    for id in [1, 2] {
        assert_eq!(line.engine_gets().await, call("shop::job", id));
    }
    assert_eq!(relay.close().waited, BTreeSet::from([0]));
}

/// What the engine calls itself is no call of the worker, and nobody waits for a `void`.
#[tokio::test]
async fn which_messages_are_the_call() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[fails("shop::job", answer("E"), 0, None)]);
    let with = |key: &str, value: Value| {
        let mut message = call("shop::job", 1);
        message[key] = value;
        message
    };
    for passes in [
        with("activation", json!({ "observer_id": "o" })),
        with("action", json!({ "type": "enqueue", "queue": "q" })),
        with("type", json!("invocationresult")),
        with("function_id", json!("shop::job2")),
    ] {
        line.worker_sends(&passes).await;
        assert_eq!(line.engine_gets().await, passes);
    }
    line.worker_sends(&with("action", json!({ "type": "void" })))
        .await;
    line.worker_sends(&with("invocation_id", Value::Null)).await;
    line.worker_sends(&with("activation", Value::Null)).await;
    // The first answer is the one of the last call.
    assert_eq!(line.worker_gets().await["invocation_id"], 1);
    // Only a call that waits for an answer has its id in the record.
    let ids = relay
        .close()
        .stopped
        .into_iter()
        .map(|call| call.invocation_id);
    assert_eq!(ids.collect::<Vec<_>>(), [None, None, Some("1".into())]);
}

/// The engine reads a call in a binary message as one in a text. Another binary message goes on as
/// it came: telemetry, and what is no JSON.
#[tokio::test]
async fn a_call_in_a_binary_message_is_a_call() {
    let (engine, relay) = bench().await;
    let mut line = Line::new(&relay, &engine, "/").await;
    relay.open(&[
        fails("shop::job", answer("E"), 0, None),
        fails("shop::stop", restart(), 0, None),
    ]);
    let binary = |text: &str| {
        let mut raw = Frame::text(text, MASK).raw;
        raw[0] = 0x82;
        raw
    };
    let other = binary(&format!(" {}", call("shop::other", 1)));
    let telemetry = binary("OTLP{\"type\":\"invokefunction\"}");
    for passes in [other, telemetry, binary("no JSON"), binary("")] {
        line.worker.write_all(&passes).await.expect("a message");
        assert_eq!(exact(&mut line.engine, passes.len()).await, passes);
    }
    let of = |function: &str, id: u32| binary(&call(function, id).to_string());
    let job = of("shop::job", 2);
    line.worker.write_all(&job).await.expect("a call");
    assert_eq!(line.worker_gets().await["error"]["code"], "E");

    // The last one comes on a closed connection: lost, and in the record.
    let last = [of("shop::stop", 3), of("shop::other", 4)].concat();
    line.worker.write_all(&last).await.expect("two calls");
    line.has_ended().await;
    let taken = relay.close();
    let ids: Vec<&Value> = taken
        .stopped
        .iter()
        .map(|call| &call.payload["id"])
        .collect();
    assert_eq!(ids, [2, 3, 4]);
    assert_eq!(taken.restarts, 1);
    relay.readable().expect("each message");
}

#[tokio::test]
async fn a_restart_closes_each_connection_and_changes_the_start_time() {
    let (engine, relay) = bench().await;
    let rows = |start: &str| {
        // Spaces and an order of keys that no writer of JSON makes.
        format!(
            r#"{{"type":"invocationresult", "function_id":"engine::workers::list","result":{{"workers":[
              {{"runtime":"engine","connected_at_ms": {start} ,"name":"a"}},{{"connected_at_ms":7,"runtime":"rust","z":1.50}},
              {{"name":"é","connected_at_ms":{start},"runtime":"engine"}},{{"runtime":"engine"}}], "at":{{"connected_at_ms":7}}}}}}"#
        )
    };
    let told = |text: &str| Frame::text(text, None).raw;
    let mut line = Line::new(&relay, &engine, "/").await;
    let channel = Line::new(&relay, &engine, "/ws/channels/c").await;
    relay.open(&[fails("shop::job", restart(), 0, Some(2))]);
    line.engine
        .write_all(&told(&rows("5")))
        .await
        .expect("rows");
    assert_eq!(
        exact(&mut line.worker, told(&rows("5")).len()).await,
        told(&rows("5"))
    );

    let before = now_ms();
    line.worker_sends(&call("shop::other", 1)).await;
    line.worker_sends(&call("shop::job", 2)).await;
    line.worker_sends(&call("shop::other", 3)).await;
    let mut enqueue = call("shop::later", 4);
    enqueue["action"] = json!({ "type": "enqueue", "queue": "q" });
    line.worker_sends(&enqueue).await;
    // What came before is not lost, and the call and what came after it are.
    assert_eq!(line.engine_gets().await, call("shop::other", 1));
    line.has_ended().await;
    channel.has_ended().await;
    // Lost, and in the record: the worker made it.
    let ids = || {
        let state = relay.shared.state();
        let of = |call: &Stopped| (call.function_id.clone(), call.payload["id"].clone());
        state.taken.stopped.iter().map(of).collect::<Vec<_>>()
    };
    let lost = [
        ("shop::job".into(), json!(2)),
        ("shop::other".into(), json!(3)),
        (ENQUEUE.into(), json!(4)),
        ("shop::later".into(), json!(4)),
    ];
    assert_eq!(ids(), lost);
    assert_eq!(relay.pending(), Pending::Restart("shop::job".into()));
    assert_eq!(relay.restarts(), 1);

    let mut starts = Vec::new();
    for _ in 0..2 {
        let mut line = Line::new(&relay, &engine, "/").await;
        line.engine
            .write_all(&told(&rows("5")))
            .await
            .expect("rows");
        let frame = Frame::read(&mut line.worker).await.expect("a frame");
        let mut text = Vec::new();
        frame.expect("a frame").add_to(&mut text);
        let text = String::from_utf8(text).expect("a text");
        let answer: Value = serde_json::from_str(&text).expect("JSON");
        let start = answer["result"]["workers"][0]["connected_at_ms"].as_u64();
        let start = start.expect("a time");
        assert!(start >= before);
        // Each other byte is the one that came.
        assert_eq!(text, rows(&start.to_string()));
        starts.push(start);
        // Another answer has no start time.
        let other = rows("5").replace("workers::list", "workers::info");
        line.engine.write_all(&told(&other)).await.expect("rows");
        assert_eq!(
            exact(&mut line.worker, told(&other).len()).await,
            told(&other)
        );
        if relay.pending() == Pending::Restart("shop::job".into()) {
            line.worker_sends(&call("shop::job", 4)).await;
            line.has_ended().await;
        }
    }
    assert!(starts[1] > starts[0], "{starts:?}");
    let taken = relay.close();
    assert_eq!((taken.restarts, taken.stopped.len()), (2, 5));
    assert_eq!(taken.happened, BTreeSet::from([0]));
    relay.readable().expect("each message");
}

fn peer(port: u16) -> Destination {
    let host = "main".into();
    Destination { host, port }
}

/// A relay with one more to the engine of a peer, and a connection through each.
async fn with_a_peer() -> (Relay, Relay, Line, Line) {
    let (engine, relay) = bench().await;
    let other = TcpListener::bind(("127.0.0.1", 0)).await.expect("a port");
    let port = other.local_addr().expect("an address").port();
    let beside = relay.beside(port, peer(1)).await.expect("one more");
    let here = Line::new(&relay, &engine, "/").await;
    let there = Line::new(&beside, &other, "/").await;
    (relay, beside, here, there)
}

/// The two engines have a function with one id. An entry is of the calls to one of them, and it
/// counts these only.
#[tokio::test]
async fn an_entry_is_of_the_calls_to_one_engine() {
    let (relay, _beside, mut here, mut there) = with_a_peer().await;
    relay.open(&[
        CallFail {
            peer: Some(peer(1)),
            ..fails("shop::job", answer("DENIED"), 1, Some(1))
        },
        fails("shop::job", answer("TIMEOUT"), 2, Some(1)),
    ]);
    for id in [1, 2] {
        here.worker_sends(&call("shop::job", id)).await;
        assert_eq!(here.engine_gets().await, call("shop::job", id));
    }
    there.worker_sends(&call("shop::job", 3)).await;
    assert_eq!(there.engine_gets().await, call("shop::job", 3));
    there.worker_sends(&call("shop::job", 4)).await;
    assert_eq!(there.worker_gets().await["error"]["code"], "DENIED");
    assert_eq!(relay.pending(), Pending::Call);
    here.worker_sends(&call("shop::job", 5)).await;
    assert_eq!(here.worker_gets().await["error"]["code"], "TIMEOUT");
    assert_eq!(relay.pending(), Pending::Nothing);

    let taken = relay.close();
    assert_eq!(taken.happened, BTreeSet::from([0, 1]));
    let of = |call: &Stopped| (call.peer.clone(), call.payload["id"].clone());
    let stopped: Vec<_> = taken.stopped.iter().map(of).collect();
    assert_eq!(stopped, [(Some(peer(1)), json!(4)), (None, json!(5))]);
}

/// The step knows of the call that waits on the way to the peer, and lets it go. The end of that
/// connection loses it.
#[tokio::test]
async fn a_call_to_a_peer_waits() {
    let (relay, _beside, mut here, mut there) = with_a_peer().await;
    let wait = CallWait {
        peer: Some(peer(1)),
        ..waits("shop::job", 0)
    };
    for lets_go in [true, false] {
        relay.open(&[]);
        relay.hold(std::slice::from_ref(&wait));
        here.worker_sends(&call("shop::job", 1)).await;
        assert_eq!(here.engine_gets().await, call("shop::job", 1));
        assert!(!relay.is_done());
        there.worker_sends(&call("shop::job", 2)).await;
        there.worker_sends(&call("shop::other", 3)).await;
        assert_eq!(waiting(&relay).await, BTreeSet::from([0]));
        assert_eq!(there.engine_gets().await, call("shop::other", 3));
        if lets_go {
            relay.go(&BTreeSet::from([0]));
            assert_eq!(there.engine_gets().await, call("shop::job", 2));
            assert!(relay.is_done());
            let taken = relay.close();
            assert_eq!((taken.waited.len(), taken.stopped.len()), (1, 0));
        }
    }
    there.worker.shutdown().await.expect("the end");
    there.has_ended().await;
    let is_lost = async {
        while relay.shared.state().taken.stopped.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let is_lost = tokio::time::timeout(WAIT, is_lost).await;
    is_lost.expect("the call that waited is in the record");
    assert_eq!(relay.close().stopped[0].peer, Some(peer(1)));
}

/// Only the engine of the check starts again: the peer has its connections, and its times.
#[tokio::test]
async fn a_restart_leaves_the_peer_as_it_is() {
    let (relay, _beside, mut here, mut there) = with_a_peer().await;
    relay.open(&[fails("shop::job", restart(), 0, Some(1))]);
    here.worker_sends(&call("shop::job", 1)).await;
    here.has_ended().await;
    assert_eq!(relay.restarts(), 1);
    let rows = json!({ "type": "invocationresult", "function_id": WORKERS,
                       "result": { "workers": [{ "runtime": "engine", "connected_at_ms": 5 }] } });
    let frame = Frame::text(&rows.to_string(), None).raw;
    there.engine.write_all(&frame).await.expect("rows");
    assert_eq!(exact(&mut there.worker, frame.len()).await, frame);
    there.worker_sends(&call("shop::job", 2)).await;
    assert_eq!(there.engine_gets().await, call("shop::job", 2));

    // A message that nobody can read stops the check, also from the way to a peer.
    let bad = Frame::text("no JSON", MASK).raw;
    there.worker.write_all(&bad).await.expect("a message");
    there.has_ended().await;
    let error = relay.readable().expect_err("the check stops").to_string();
    let of_peer = format!("and the engine of the `peer` {}: a message", peer(1));
    assert!(error.contains(&of_peer), "{error}");
}

/// A message that the relay does not understand can be a call. It goes no further, and the check
/// stops with it.
#[tokio::test]
async fn a_message_that_it_cannot_read_ends_the_check() {
    let two_names = r#"{"type":"invokefunction","function_id":"a::b","function_id":"shop::job"}"#;
    let mut packed = Frame::text("{}", MASK).raw;
    packed[0] |= 0x40;
    let mut no_start = Frame::text("{}", MASK).raw;
    no_start[0] = 0x80;
    let text = |text: &str| Frame::text(text, MASK).raw;
    // Its header says that it has 2^40 bytes.
    let long = vec![0x82, 0xff, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    for (bytes, why) in [
        (long, "a frame is too long"),
        (text("no json"), "a message that is no JSON"),
        (
            text(r#"{"function_id":"a::b"}"#),
            "a message that is no JSON",
        ),
        (text(two_names), "a message that is no JSON"),
        (packed, "a message in frames that it does not know"),
        (no_start, "a message in frames that it does not know"),
    ] {
        let (engine, relay) = bench().await;
        let mut line = Line::new(&relay, &engine, "/").await;
        relay.readable().expect("each message");
        line.worker.write_all(&bytes).await.expect("bytes");
        // Nothing of it came to the engine.
        line.has_ended().await;
        let said = relay.readable().expect_err("why").to_string();
        assert!(said.contains(why), "{said}");
    }
}

#[test]
fn which_paths_carry_no_call() {
    for path in ["/otel", "/otel?a", "/ws/channels/c?dir=read"] {
        assert!(carries_no_call(&request(path)), "{path}");
    }
    // The engine can read each of these as the path of a worker.
    for path in [
        "/",
        "/?/otel",
        "//",
        "http://engine/otel",
        "/otel/",
        "/ws/channels",
    ] {
        assert!(!carries_no_call(&request(path)), "{path}");
    }
}
