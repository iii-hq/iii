// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Which frames of a call go through without being decoded: see
//! [`crate::invocation::InvocationHandler::forward`].

use std::{borrow::Cow, sync::Arc};

use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use tracing::Level;
use uuid::Uuid;

use super::Engine;
use crate::{
    function::EncodedHandler,
    invocation::{Forward, caller_stamp::may_hold_caller_stamp, encoded::EncodedJson},
    observer::InvocationCtx,
    protocol::{
        Caller, deserialize_lenient, effective_namespace, invoke_frame, is_blank_namespace,
    },
    telemetry::{
        extract_context, inject_baggage_from_context, inject_traceparent_from_context,
        with_function_id_baggage,
    },
    worker_connections::WorkerConnection,
};

/// A string of a frame, borrowed when it has no escape.
#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

/// The fields of an `invokefunction` that a forwarded call can have. Any other
/// (`action`, `metadata`, an observer's or an fx one) leaves the frame to
/// [`crate::protocol::Message`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallFrame<'a> {
    #[serde(rename = "type", borrow)]
    kind: Text<'a>,
    invocation_id: Uuid,
    #[serde(borrow)]
    function_id: Text<'a>,
    #[serde(borrow)]
    data: &'a RawValue,
    traceparent: Option<String>,
    baggage: Option<String>,
    #[serde(borrow)]
    namespace: Option<Text<'a>>,
    #[serde(default, deserialize_with = "deserialize_lenient")]
    caller: Option<Box<Caller>>,
    #[serde(default, deserialize_with = "deserialize_lenient")]
    observe_depth: Option<u32>,
}

/// The fields of an `invocationresult` that says nothing but the result.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerFrame<'a> {
    #[serde(rename = "type", borrow)]
    kind: Text<'a>,
    invocation_id: Uuid,
    #[serde(borrow, rename = "function_id")]
    _function_id: Text<'a>,
    #[serde(default, borrow, deserialize_with = "present")]
    result: Option<&'a RawValue>,
    #[serde(borrow, rename = "traceparent")]
    _traceparent: Option<Text<'a>>,
    #[serde(borrow, rename = "baggage")]
    _baggage: Option<Text<'a>>,
}

/// `null` is a result, unlike a missing field.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

/// The key the engine sets in each call's input.
const CALLER_KEY: &str = "_caller_worker_id";

/// Whether `json`, valid JSON, can go on as its sender wrote it: every
/// receiver decodes it, as the engine would have. A lone surrogate (any `\u`
/// is taken for one), a number out of range (any exponent or very long run of
/// digits) and deep nesting are left to the engine's own decoder.
fn sound(json: &str) -> bool {
    const DEEPEST: usize = 100;
    const LONGEST: usize = 300;
    let bytes = json.as_bytes();
    let (mut at, mut depth, mut digits) = (0, 0usize, 0);
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        match byte {
            b'0'..=b'9' => {
                digits += 1;
                if digits > LONGEST {
                    return false;
                }
                continue;
            }
            b'e' | b'E' if digits > 0 => return false,
            b'{' | b'[' => {
                depth += 1;
                if depth > DEEPEST {
                    return false;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => loop {
                let Some(found) = memchr::memchr2(b'"', b'\\', &bytes[at..]) else {
                    return false;
                };
                at += found + 1;
                if bytes[at - 1] == b'"' {
                    break;
                }
                if bytes.get(at) == Some(&b'u') {
                    return false;
                }
                at += 1;
            },
            _ => {}
        }
        digits = 0;
    }
    true
}

/// `data` with the calling connection in it, as `stamp_invocation_input` puts
/// it there. `None` when `data` may name one itself: that one is replaced.
fn stamped(data: &str, worker: Uuid) -> Option<EncodedJson> {
    let Some(open) = data.strip_suffix('}') else {
        return Some(EncodedJson::owned(data.to_string()));
    };
    if may_hold_caller_stamp(data) {
        return None;
    }
    let mut id = Uuid::encode_buffer();
    let id = worker.hyphenated().encode_lower(&mut id);
    let open = open.trim_ascii_end();
    let mut out = String::with_capacity(open.len() + CALLER_KEY.len() + id.len() + 8);
    out.push_str(open);
    if !open.ends_with('{') {
        out.push(',');
    }
    for part in ["\"", CALLER_KEY, "\":\"", id, "\"}"] {
        out.push_str(part);
    }
    Some(EncodedJson::owned(out))
}

impl Engine {
    /// Sends the frame of a call, or of its answer, on as it is. `false`: this
    /// is not such a frame, or something in the engine looks into calls, and
    /// the frame takes the full path, which decides everything again.
    pub(super) fn forward_frame(&self, worker: &Arc<WorkerConnection>, text: &str) -> bool {
        // The debug log of the engine and of its invocations shows each call,
        // and so does the record of calls. `enabled!` asks this thread's
        // subscriber about those targets only.
        if tracing::enabled!(target: "iii::engine", Level::DEBUG)
            || tracing::enabled!(target: "iii::invocation", Level::DEBUG)
            || self.calls.is_on()
            || worker.fx_seal.is_some()
        {
            return false;
        }
        match crate::protocol::frame_kind(text).as_deref() {
            Some("invokefunction") => self.forward_call(worker, text).is_some(),
            Some("invocationresult") => self.forward_answer(worker, text).is_some(),
            _ => false,
        }
    }

    fn forward_call(&self, worker: &Arc<WorkerConnection>, text: &str) -> Option<()> {
        // No fx limit on the caller, and no function that sets one.
        if !worker.fx_bindings.unused()
            || worker.fx_scope.current.load().is_some()
            || self.fx_graphs.has_policy()
            // The call may have to wait.
            || self.pauses_open.load(std::sync::atomic::Ordering::SeqCst) > 0
        {
            return None;
        }
        #[cfg(test)]
        if self.pause_admitted_call.is_some() || self.pause_found_call.is_some() {
            return None;
        }
        let call: CallFrame = serde_json::from_str(text).ok()?;
        debug_assert_eq!(call.kind.0, "invokefunction");
        let function_id = &*call.function_id.0;
        let requested = call.namespace.map(|namespace| namespace.0.into_owned());
        // An engine function runs here, and can have a span of its own.
        if is_blank_namespace(&requested)
            || crate::workers::telemetry::is_iii_builtin_function_id(function_id)
        {
            return None;
        }
        let namespace = effective_namespace(&requested);
        let target = self.forward_target(worker, requested.as_deref(), namespace, function_id)?;
        let executor = target.forward_to.as_ref()?;
        // Inside a chain of observers the depth goes along.
        let depth = match call.observe_depth {
            None if !worker.features.observe_v1() => worker.inflight_depth(),
            depth => depth,
        };
        if depth.is_some_and(|depth| depth > 0) || !sound(call.data.get()) {
            return None;
        }
        let data = stamped(call.data.get(), worker.id)?;

        if let Some(caller_id) = call
            .caller
            .as_deref()
            .and_then(|c| c.function_id.as_deref())
        {
            self.learn_fx_call(worker, caller_id, namespace, function_id);
        }
        // The executor continues the caller's trace, under its own name.
        let (traceparent, baggage) = if call.traceparent.is_some() || call.baggage.is_some() {
            let cx = with_function_id_baggage(
                &extract_context(call.traceparent.as_deref(), call.baggage.as_deref()),
                function_id,
            );
            (
                inject_traceparent_from_context(&cx),
                inject_baggage_from_context(&cx),
            )
        } else {
            (None, None)
        };
        let caller = if executor.features.observe_v1() {
            let workers = self.worker_registry.clone();
            InvocationCtx::from_connection(worker.id, workers, call.caller, None)
                .caller()
                .cloned()
        } else {
            None
        };
        let frame = invoke_frame(
            Some(call.invocation_id),
            executor
                .local_function_id(function_id)
                .unwrap_or(function_id),
            data,
            traceparent.as_deref(),
            baggage.as_deref(),
            None,
            caller.as_ref(),
            None,
            None,
        )
        .ok()?;
        self.invocations
            .forward(Forward {
                caller: worker,
                target: target.clone(),
                id: call.invocation_id,
                namespace,
                function_id: function_id.to_string(),
                frame,
                traceparent: call.traceparent,
                baggage: call.baggage,
            })
            .then(crate::workers::telemetry::collector::mark_user_function_invoked)
    }

    /// The handler of a function that `worker` may call and nobody observes,
    /// when it only sends each call to its worker.
    fn forward_target(
        &self,
        worker: &WorkerConnection,
        requested: Option<&str>,
        namespace: &str,
        function_id: &str,
    ) -> Option<Arc<EncodedHandler>> {
        if let Some(session) = &worker.session
            && (session.fx_seal.is_some()
                || session.config.middleware_function_id.is_some()
                || !self.is_function_allowed(session, requested, function_id))
        {
            return None;
        }
        // The handler first, as the full path reads it: a registration makes
        // the function private before it publishes the handler, and opens it
        // after. So the check was for this handler when it is still there.
        let find = || {
            self.functions
                .with_function(namespace, function_id, |function| {
                    function.and_then(|function| function.encoded_handler.clone())
                })
        };
        let handler = find().filter(|handler| handler.forward_to.is_some())?;
        if let (Some(caller), Some(host)) = (
            &worker.session,
            handler
                .forward_to
                .as_ref()
                .and_then(|to| to.session.as_ref()),
        ) && self.identities.any()
            && !crate::identity::reaches(caller, &host.standing)
        {
            // The full path says why, when it does not go through.
            self.refuse_reach(caller, function_id).ok()?;
        }
        let open = matches!(
            self.observers
                .route(namespace, function_id, Some(worker.id)),
            Ok(None)
        );
        let checked = !self.observers.any_hosted_privately()
            || find().is_some_and(|current| Arc::ptr_eq(&current, &handler));
        (open && checked).then_some(handler)
    }

    fn forward_answer(&self, worker: &WorkerConnection, text: &str) -> Option<()> {
        let answer: AnswerFrame = serde_json::from_str(text).ok()?;
        debug_assert_eq!(answer.kind.0, "invocationresult");
        let id = &answer.invocation_id;
        if !self.invocations.is_forwarded(id) || !answer.result.is_none_or(|r| sound(r.get())) {
            return None;
        }
        // Checked and taken as in `dispatch_msg_inner`, which has any answer
        // that is not the one of a running call.
        let pending = {
            let mut ids = worker.invocations.lock();
            let mut executions = worker.executions.lock();
            let generation = executions.get(id).filter(|e| !e.abandoned)?.generation;
            let pending = self
                .invocations
                .take_reply(id, worker.id, generation)
                .ok()??;
            executions.remove(id);
            if ids.get(id) == Some(&generation) {
                ids.remove(id);
            }
            if worker.features.observe_v2() {
                worker.routed_answers.record(*id);
            }
            worker.forget_inflight_depth(id);
            pending
        };
        pending.complete_raw(answer.result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::Outbound, protocol::Message};
    use serde_json::{Value, json};
    use tokio::sync::mpsc::{self, Receiver};

    const ID: &str = "7b0c0a1e-6b0a-4b8e-9c55-0f6d2f1f3a10";

    struct Pair {
        engine: Engine,
        caller: Arc<WorkerConnection>,
        to_caller: Receiver<Outbound>,
        host: Arc<WorkerConnection>,
        to_host: Receiver<Outbound>,
    }

    /// A caller and the worker that hosts `math::add`.
    async fn pair(host_features: &[&str], queue: usize) -> Pair {
        crate::workers::observability::metrics::ensure_default_meter();
        let engine = Engine::new();
        let (tx, to_caller) = mpsc::channel(queue);
        let caller = Arc::new(WorkerConnection::new(tx));
        let (tx, to_host) = mpsc::channel(queue);
        let host = Arc::new(WorkerConnection::new(tx));
        for worker in [&caller, &host] {
            engine.worker_registry.register_worker((**worker).clone());
        }
        let features: Vec<String> = host_features.iter().map(|f| f.to_string()).collect();
        host.features.set(&features);
        let register = json!({"type": "registerfunction", "id": "math::add"});
        let register = Message::from_frame(&register.to_string()).unwrap();
        engine.router_msg(&host, &register).await.unwrap();
        Pair {
            engine,
            caller,
            to_caller,
            host,
            to_host,
        }
    }

    /// The next `kind` message queued, as JSON.
    async fn next(queue: &mut Receiver<Outbound>, kind: &str) -> Value {
        loop {
            let sent = tokio::time::timeout(std::time::Duration::from_secs(5), queue.recv())
                .await
                .expect("a message in time")
                .expect("an open queue");
            let message = serde_json::to_value(sent.into_message().unwrap()).unwrap();
            if message["type"] == kind {
                return message;
            }
        }
    }

    fn call(fields: &str) -> String {
        format!(
            r#"{{"type":"invokefunction","invocation_id":"{ID}","function_id":"math::add",{fields}}}"#
        )
    }

    fn answer(fields: &str) -> String {
        format!(
            r#"{{"type":"invocationresult","invocation_id":"{ID}","function_id":"math::add",{fields}}}"#
        )
    }

    /// Runs a call and its answer; what the host and the caller get, and
    /// whether the frames were forwarded.
    async fn exchange(
        features: &[&str],
        call: &str,
        answer: &str,
        forward: bool,
    ) -> (Value, Value, (bool, bool)) {
        let mut p = pair(features, 8).await;
        let mut forwarded = (false, false);
        forwarded.0 = forward && p.engine.forward_frame(&p.caller, call);
        if !forwarded.0 {
            let message = Message::from_frame(call).unwrap();
            p.engine.router_msg(&p.caller, &message).await.unwrap();
        }
        let mut got = next(&mut p.to_host, "invokefunction").await;
        // Each run has connections of its own.
        let id = p.caller.id.to_string();
        if got["data"].is_object() {
            assert_eq!(got["data"][CALLER_KEY], json!(id));
            got["data"][CALLER_KEY] = json!("caller");
        }
        if got["caller"].is_object() {
            assert_eq!(got["caller"]["worker_id"], json!(id));
            got["caller"]["worker_id"] = json!("caller");
        }
        forwarded.1 = forward && p.engine.forward_frame(&p.host, answer);
        if !forwarded.1 {
            let message = Message::from_frame(answer).unwrap();
            p.engine.router_msg(&p.host, &message).await.unwrap();
        }
        let answered = next(&mut p.to_caller, "invocationresult").await;
        for worker in [&p.caller, &p.host] {
            // The task of the full path lets go after it answered.
            for _ in 0..100 {
                if worker.invocations.lock().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(worker.invocations.lock().is_empty());
            assert!(worker.executions.lock().is_empty());
        }
        (got, answered, forwarded)
    }

    /// The full path writes baggage from a hash map: its members have no order.
    fn in_order(mut message: Value) -> Value {
        if let Some(baggage) = message.get("baggage").and_then(Value::as_str) {
            let mut members: Vec<&str> = baggage.split(',').collect();
            members.sort_unstable();
            message["baggage"] = members.join(",").into();
        }
        message
    }

    #[tokio::test]
    async fn a_forwarded_call_reads_as_the_full_path_sends_it() {
        const TRACE: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let traced = format!(
            r#""data":{{"a":1}},"traceparent":"{TRACE}","baggage":"iii.function.id=x,k=v""#
        );
        let lone = format!(r#""data":{{"a":1}},"traceparent":"{TRACE}""#);
        let ok = r#""result":{"sum":3}"#;
        // The frames' fields, and which of the two are forwarded.
        let cases: Vec<(&str, &str, (bool, bool))> = vec![
            (
                r#""data":{"a":1,"b":[1.5,"é\n",null,true]}"#,
                ok,
                (true, true),
            ),
            (r#""data":{}"#, r#""result":null"#, (true, true)),
            (
                r#""data":{ "a" : {} } "#,
                r#""result":[ 1, 2 ]"#,
                (true, true),
            ),
            (r#""data":[1,2]"#, r#""result":"text""#, (true, true)),
            (r#""data":null"#, r#""traceparent":null"#, (true, true)),
            (&traced, ok, (true, true)),
            (&lone, r#""result":1,"traceparent":"other""#, (true, true)),
            (r#""data":{"a":1},"namespace":"default""#, ok, (true, true)),
            (
                r#""data":{},"caller":{"function_id":"up::f","worker_id":"forged"}"#,
                ok,
                (true, true),
            ),
            (r#""data":{},"observe_depth":0"#, ok, (true, true)),
            // An error, and what the engine reads of an answer itself.
            (
                r#""data":{}"#,
                r#""error":{"code":"E","message":"m"}"#,
                (true, false),
            ),
            (
                r#""data":{}"#,
                r#""result":1,"matched":["o"]"#,
                (true, false),
            ),
            // Left to the engine's decoder.
            (
                r#""data":{"_caller_worker_id":"forged"}"#,
                ok,
                (false, false),
            ),
            (
                r#""data":{"_Caller_Worker_ID":"forged"}"#,
                ok,
                (false, false),
            ),
            (
                r#""data":{"\u005fcaller_worker_id":"forged"}"#,
                ok,
                (false, false),
            ),
            (
                r#""data":{"n":1e3}"#,
                r#""result":{"n":1E3}"#,
                (false, false),
            ),
            (r#""data":{},"metadata":{"m":1}"#, ok, (false, false)),
            (r#""data":{},"observe_depth":2"#, ok, (false, false)),
            (r#""data":{}"#, r#""result":"\ud83d\ude00""#, (true, false)),
        ];
        for features in [&[][..], &["observe.v1"][..], &["observe.v2"][..]] {
            for (sent, answered, forwarded) in &cases {
                let (sent, answered) = (call(sent), answer(answered));
                let full = exchange(features, &sent, &answered, false).await;
                let fast = exchange(features, &sent, &answered, true).await;
                assert_eq!(in_order(fast.0), in_order(full.0), "{sent}");
                assert_eq!(in_order(fast.1), in_order(full.1), "{answered}");
                assert_eq!(fast.2, *forwarded, "{sent} {answered}");
            }
        }
    }

    #[tokio::test]
    async fn a_forwarded_call_ends_when_a_connection_does() {
        // The host leaves: its caller is told.
        let mut p = pair(&[], 8).await;
        assert!(p.engine.forward_frame(&p.caller, &call(r#""data":{}"#)));
        p.engine.cleanup_worker(&p.host).await;
        let told = next(&mut p.to_caller, "invocationresult").await;
        assert_eq!(told["error"]["code"], json!("invocation_stopped"));
        assert!(p.caller.invocations.lock().is_empty());

        // The caller leaves: the host's late answer goes nowhere.
        let p = pair(&[], 8).await;
        assert!(p.engine.forward_frame(&p.caller, &call(r#""data":{}"#)));
        p.engine.cleanup_worker(&p.caller).await;
        assert!(!p.engine.invocations.is_forwarded(&ID.parse().unwrap()));
        assert!(!p.engine.forward_frame(&p.host, &answer(r#""result":1"#)));
        // And nothing is forwarded for it any more.
        assert!(!p.engine.forward_frame(&p.caller, &call(r#""data":{}"#)));
    }

    #[tokio::test]
    async fn what_cannot_be_forwarded_leaves_nothing_behind() {
        let mut p = pair(&[], 1).await;
        let sent = call(r#""data":{}"#);
        // The registration's answer fills the queue of one, or this does.
        while p.host.channel.try_reserve().is_ok_and(|slot| {
            slot.send(Outbound::Raw(
                tokio_tungstenite::tungstenite::Message::Ping(Default::default()),
            ));
            true
        }) {}
        assert!(!p.engine.forward_frame(&p.caller, &sent));
        assert!(p.caller.invocations.lock().is_empty());
        assert!(p.host.executions.lock().is_empty());
        while p.to_host.try_recv().is_ok() {}
        assert!(p.engine.forward_frame(&p.caller, &sent));
        next(&mut p.to_host, "invokefunction").await;
        // The same id again: the full path refuses it, and the call goes on.
        assert!(!p.engine.forward_frame(&p.caller, &sent));
        assert!(p.engine.forward_frame(&p.host, &answer(r#""result":1"#)));
        let answered = next(&mut p.to_caller, "invocationresult").await;
        assert_eq!(answered["result"], json!(1));
        // An answer from a connection that does not run the call.
        assert!(p.engine.forward_frame(&p.caller, &sent));
        assert!(!p.engine.forward_frame(&p.caller, &answer(r#""result":2"#)));
        assert!(p.engine.invocations.is_forwarded(&ID.parse().unwrap()));
    }

    #[tokio::test]
    async fn a_function_that_is_missing_built_in_or_refused_is_not_forwarded() {
        let p = pair(&[], 8).await;
        for id in ["math::none", "engine::functions::list"] {
            let sent = call(r#""data":{}"#).replace("math::add", id);
            assert!(!p.engine.forward_frame(&p.caller, &sent), "{id}");
        }
        for fields in [
            r#""data":{},"namespace":"""#,
            r#""data":{},"namespace":"other""#,
            r#""data":{},"action":{"type":"void"}"#,
        ] {
            assert!(
                !p.engine.forward_frame(&p.caller, &call(fields)),
                "{fields}"
            );
        }
    }

    /// Debug for the engine, set for this thread only, takes the full path;
    /// debug for another target does not.
    #[tokio::test]
    async fn the_debug_log_of_the_engine_takes_the_full_path() {
        use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

        let p = pair(&[], 8).await;
        let sent = call(r#""data":{}"#);
        for (directive, forwarded) in [
            ("iii=debug", false),
            ("iii::engine=debug", false),
            ("iii::invocation=debug", false),
            ("info,hyper=debug", true),
        ] {
            let filter = tracing_subscriber::registry().with(EnvFilter::new(directive));
            let _scope = tracing::subscriber::set_default(filter);
            assert_eq!(
                p.engine.forward_frame(&p.caller, &sent),
                forwarded,
                "{directive}"
            );
        }
    }

    #[test]
    fn only_sound_json_goes_on_as_it_is() {
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        for json in [
            r#"{"a":[1,-2.5,true,false,null,"e1 \" \\ {["]}"#,
            &deep(100),
            &"9".repeat(300),
        ] {
            assert!(sound(json), "{json}");
            assert!(serde_json::from_str::<Value>(json).is_ok(), "{json}");
        }
        for json in [
            r#""\ud800""#,
            "1e999",
            "[2E5]",
            &deep(101),
            &"9".repeat(301),
        ] {
            assert!(!sound(json), "{json}");
        }
    }
}
