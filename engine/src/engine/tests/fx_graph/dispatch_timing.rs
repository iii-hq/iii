// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Opt-in, in-process measurement. No sockets or external services. A real engine
//! routes InvokeFunction frames to a worker channel. Each request receives a reply
//! before the next starts; reply time is outside the measured dispatch interval.

use super::*;
use std::time::{Duration, Instant};

const SOURCE: &str = "probe::source";
const TARGET: &str = "probe::target";
const NS: &str = "dispatch-probe";

struct Client {
    caller: WorkerConnection,
    callee: WorkerConnection,
    caller_rx: mpsc::Receiver<Outbound>,
    callee_rx: mpsc::Receiver<Outbound>,
}

impl Client {
    async fn dispatch(&mut self, engine: &Engine) -> (Instant, Duration) {
        let msg = call(TARGET, Some(NS), Some((SOURCE, &self.caller)));
        let Message::InvokeFunction {
            invocation_id: Some(request),
            ..
        } = &msg
        else {
            unreachable!()
        };
        let start = Instant::now();
        engine.router_msg(&self.caller, &msg).await.unwrap();
        let frame = next_protocol_frame(&mut self.callee_rx).await;
        let latency = start.elapsed();
        let Message::InvokeFunction {
            invocation_id: Some(id),
            function_id,
            ..
        } = frame
        else {
            panic!("expected worker delivery")
        };
        assert_eq!(function_id, TARGET);
        let reply = serde_json::from_value(json!({"type":"invocationresult", "invocation_id":id,"function_id":TARGET,"result":true})).unwrap();
        engine.router_msg(&self.callee, &reply).await.unwrap();
        assert!(
            matches!(next_protocol_frame(&mut self.caller_rx).await, Message::InvocationResult {invocation_id, error: None, ..} if invocation_id == *request)
        );
        (start, latency)
    }
}

fn report(phase: &str, samples: &mut [Duration]) {
    if samples.is_empty() {
        eprintln!("dispatch {phase}: n=0 (no dispatch started within the measured window)");
        return;
    }
    samples.sort_unstable();
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
    eprintln!(
        "dispatch {phase}: n={} p50={:?} p95={:?} p99={:?} max={:?}",
        samples.len(),
        percentile(50),
        percentile(95),
        percentile(99),
        samples.last().unwrap()
    );
}

fn in_window(samples: Vec<(Instant, Duration)>, start: Instant, end: Instant) -> Vec<Duration> {
    samples
        .into_iter()
        .filter_map(|(begin, elapsed)| (start <= begin && begin < end).then_some(elapsed))
        .collect()
}

#[test]
fn samples_outside_the_registration_window_do_not_make_a_percentile() {
    let early = Instant::now();
    let step = Duration::from_millis(1);
    let start = early + step;
    let end = start + step;
    let mut none = in_window(vec![(early, step), (end, step)], start, end);
    assert!(none.is_empty());
    report("empty window", &mut none);
    assert_eq!(
        in_window(vec![(start, step), (end, step)], start, end),
        [step]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local dispatch latency probe; no wall-clock assertion"]
async fn dispatch_during_500_chain_registrations() {
    ensure_default_meter();
    for run in 1..=3 {
        let engine = Arc::new(Engine::new());
        let (caller, caller_rx) = connect(&engine, NS).await;
        let (callee, callee_rx) = connect(&engine, NS).await;
        let (registrar, mut registrar_rx) = connect(&engine, NS).await;
        let drain = tokio::spawn(async move { while registrar_rx.recv().await.is_some() {} });
        register(&engine, &caller, SOURCE, effects(json!([]))).await;
        register(&engine, &callee, TARGET, effects(json!([]))).await;
        let mut client = Client {
            caller,
            callee,
            caller_rx,
            callee_rx,
        };
        client.dispatch(&engine).await; // Learn the caller/target edge outside timing.
        assert!(
            view(&engine, NS, SOURCE)
                .unwrap()
                .learned
                .contains(&id(TARGET))
        );
        let mut idle = Vec::new();
        for _ in 0..256 {
            idle.push(client.dispatch(&engine).await.1);
        }
        eprintln!("run={run}");
        report("idle", &mut idle);
        let messages: Vec<_> = (0..500)
            .map(|i| {
                let mut msg = register_function_msg(&format!("chain::f{i}"));
                let Message::RegisterFunction { effects: slot, .. } = &mut msg else {
                    unreachable!()
                };
                *slot = effects(if i == 499 {
                    json!([])
                } else {
                    json!([{"kind":"call","function":format!("chain::f{}", i+1)}])
                });
                msg
            })
            .collect();
        let ready = Arc::new(tokio::sync::Barrier::new(2));
        let writer_ready = Arc::clone(&ready);
        let writer_engine = Arc::clone(&engine);
        let writer = tokio::spawn(async move {
            writer_ready.wait().await;
            let start = Instant::now();
            for msg in messages {
                writer_engine.router_msg(&registrar, &msg).await.unwrap();
            }
            (start, Instant::now())
        });
        ready.wait().await;
        let mut samples = Vec::new();
        while !writer.is_finished() {
            samples.push(client.dispatch(&engine).await);
        }
        let (start, end) = writer.await.unwrap();
        let mut active = in_window(samples, start, end);
        eprintln!(
            "500 registrations with concurrent dispatch: {:?}",
            end - start
        );
        report("during-registration", &mut active);
        assert_eq!(
            engine.fx_graphs.snapshot(NS).unwrap().functions().count(),
            502
        );
        drain.abort();
    }
}
