// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::pin::Pin;

use futures::Future;
use serde_json::Value;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;

use crate::{
    engine::Outbound,
    function::{FunctionHandler, FunctionResult},
    invocation::encoded::EncodedJson,
    protocol::{ErrorBody, Message},
    telemetry::{inject_baggage_from_context, inject_traceparent_from_context},
    worker_connections::WorkerConnection,
};

/// What a worker connection sends as an invocation's `data`.
pub(crate) enum Input {
    Value(Value),
    /// Already encoded: sent as is (see [`crate::protocol::invoke_frame`]).
    Encoded(EncodedJson),
}

/// An invocation a connection did not queue for its worker: nothing was
/// sent, so another replica of the function may take it. Carries the input
/// back, so a retry copies nothing.
pub(crate) struct NotSent {
    pub input: Input,
    pub metadata: Option<std::sync::Arc<Value>>,
    pub error: ErrorBody,
}

type Invoked<'a> =
    Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>>;

impl FunctionHandler for WorkerConnection {
    fn handle_function<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Value,
        metadata: Option<std::sync::Arc<Value>>,
    ) -> Invoked<'a> {
        self.invoke(invocation_id, function_id, Input::Value(input), metadata)
    }

    fn takes_encoded(&self) -> bool {
        true
    }

    fn handle_encoded<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: EncodedJson,
        metadata: Option<std::sync::Arc<Value>>,
    ) -> Invoked<'a> {
        self.invoke(invocation_id, function_id, Input::Encoded(input), metadata)
    }
}

/// The OTel context an invocation's frame carries, read when the call is
/// made (before any `.await`): the current tracing span's, or the ambient
/// one when that span carries none.
pub(crate) fn invocation_context() -> opentelemetry::Context {
    // Capture OTel context from current tracing span BEFORE async move
    // This ensures we get the trace context from the #[tracing::instrument] span.
    let current_span = Span::current();
    let span_cx = current_span.context();
    // Fall back to the ambient OTel context when the active tracing span
    // carries no valid span context — e.g. the engine intentionally
    // suppressed its per-invocation `call` span for this worker-routed call
    // (see `invocation/mod.rs`). Without this the worker invocation would
    // inject an empty traceparent and start a new, orphaned trace instead of
    // nesting under the caller. Every existing flow has a valid tracing
    // span here, so this is a no-op for them.
    if inject_traceparent_from_context(&span_cx).is_some() {
        span_cx
    } else {
        opentelemetry::Context::current()
    }
}

impl WorkerConnection {
    /// Sends the worker an `invokefunction` for the invocation.
    fn invoke<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Input,
        metadata: Option<std::sync::Arc<Value>>,
    ) -> Invoked<'a> {
        let otel_context = invocation_context();
        Box::pin(async move {
            match self
                .try_invoke(
                    invocation_id,
                    function_id,
                    input,
                    metadata,
                    otel_context,
                    None,
                )
                .await
            {
                Ok(result) => result,
                Err(not_sent) => FunctionResult::Failure(not_sent.error),
            }
        })
    }

    /// Queues an `invokefunction` for the worker. `Err` when nothing was
    /// queued: the connection is closing or its channel closed. Once queued,
    /// the answer comes as the invocation's result (`Ok(Deferred)`), and the
    /// call is never sent anywhere else.
    pub(crate) async fn try_invoke(
        &self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Input,
        metadata: Option<std::sync::Arc<Value>>,
        otel_context: opentelemetry::Context,
        mut replica: Option<super::replicas::Admission<'_>>,
    ) -> Result<FunctionResult<Option<Value>, ErrorBody>, NotSent> {
        let traceparent = inject_traceparent_from_context(&otel_context);
        let baggage = inject_baggage_from_context(&otel_context);

        let function_id = if let Some(session) = &self.session {
            if let Some(prefix) = &session.function_registration_prefix {
                let needle = format!("{prefix}::");
                function_id
                    .strip_prefix(&needle)
                    .map(String::from)
                    .unwrap_or(function_id)
            } else {
                function_id
            }
        } else {
            function_id
        };

        let not_sent = |input, metadata, code: &str, message: String| NotSent {
            input,
            metadata,
            error: ErrorBody {
                code: code.into(),
                message,
                stacktrace: None,
            },
        };
        let stopped = |input, metadata| {
            not_sent(
                input,
                metadata,
                "invocation_stopped",
                "Invocation stopped".into(),
            )
        };
        if self
            .cleanup_claimed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(stopped(input, metadata));
        }

        // For a replica, in flight from here: the least loaded gets the next
        // call, and a drain waits for it. Nobody reads another connection's.
        // Untracked again if it is not sent, also when cancelled meanwhile.
        struct Waiting<'a>(&'a WorkerConnection, Option<Uuid>);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.1 {
                    self.0.forget_executing(&id);
                }
            }
        }
        let tracked = invocation_id.filter(|_| replica.is_some());
        if let Some(id) = tracked {
            self.remember_executing(id);
        }
        let mut waiting = Waiting(self, tracked);
        // Read after the call counts as in flight: a drain marks the
        // connection first and counts after, so it waits for this call or
        // this call goes to another replica.
        if replica.as_ref().is_some_and(|admission| !admission.drained) && self.is_draining() {
            return Err(not_sent(
                input,
                metadata,
                "invocation_stopped",
                "the replica is drained".into(),
            ));
        }
        // Reserve before tracking so cancellation while waiting for capacity
        // cannot leave a worker-local ID behind.
        let mut cleanup_done = self.cleanup_done.subscribe();
        let permit = if let Some(admission) = &mut replica {
            match admission
                .room
                .take()
                .map_or_else(|| self.channel.try_reserve(), Ok)
            {
                Ok(permit) => permit,
                Err(err) => {
                    return Err(not_sent(
                        input,
                        metadata,
                        "channel_send_failed",
                        err.to_string(),
                    ));
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = cleanup_done.wait_for(|done| *done) => return Err(stopped(input, metadata)),
                result = self.channel.reserve() => match result {
                    Ok(permit) => permit,
                    Err(err) => {
                        return Err(not_sent(input, metadata, "channel_send_failed", err.to_string()));
                    }
                },
            }
        };

        let mut invocations = self.invocations.write().await;
        // A reserved permit can outlive channel closure. Serialize registration
        // with cleanup's drain, and reject it once cleanup has started.
        if self
            .cleanup_claimed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(stopped(input, metadata));
        }
        if self.channel.is_closed() {
            return Err(not_sent(
                input,
                metadata,
                "channel_send_failed",
                "channel closed".into(),
            ));
        }
        // A replica sends the call only while it is one, and holds the
        // replicas still until it is sent: an `unregisterfunction` read
        // meanwhile (and the answer to a drain's call after it) reaches the
        // worker after the call, never before.
        let _member = match &replica {
            Some(admission) => match admission.set.while_member(&self.id) {
                Some(members) => Some(members),
                None => {
                    return Err(not_sent(
                        input,
                        metadata,
                        "invocation_stopped",
                        "the replica left the function".into(),
                    ));
                }
            },
            None => None,
        };
        if let Some(id) = invocation_id {
            invocations.insert(id);
        }
        waiting.1 = None;
        // The caller, depth and activation of this invocation (D9): only a
        // connection that declared `observe.v1` gets the new fields. The
        // engine keeps the depth for what the connection does meanwhile
        // without saying (see `WorkerConnection::inflight_depth`).
        let current = crate::observer::InvocationCtx::current();
        if let (Some(ctx), Some(id)) = (&current, invocation_id)
            && ctx.observe_depth > 0
        {
            self.remember_inflight_depth(id, ctx.observe_depth);
        }
        let (caller, observe_depth, activation) = match current {
            Some(ctx) if self.features.observe_v1() => (
                ctx.caller().cloned().map(Box::new),
                (ctx.observe_depth > 0).then_some(ctx.observe_depth),
                ctx.activation.clone(),
            ),
            _ => (None, None, None),
        };
        let data = match input {
            Input::Value(data) => data,
            Input::Encoded(data) => match crate::protocol::invoke_frame(
                invocation_id,
                &function_id,
                data,
                traceparent.as_deref(),
                baggage.as_deref(),
                metadata.as_deref(),
                caller.as_deref(),
                observe_depth,
                activation.as_ref(),
            ) {
                Ok(frame) => {
                    permit.send(Outbound::Invoke {
                        invocation_id,
                        frame,
                    });
                    return Ok(FunctionResult::Deferred);
                }
                // Not expected (every field encodes): sent as a message.
                Err(data) => data.to_value(),
            },
        };
        permit.send(Outbound::Protocol(Message::InvokeFunction {
            invocation_id,
            function_id,
            data,
            traceparent,
            baggage,
            action: None,
            metadata,
            namespace: None,
            caller,
            observe_depth,
            activation,
        }));
        Ok(FunctionResult::Deferred)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::mpsc;

    fn make_worker() -> (WorkerConnection, mpsc::Receiver<Outbound>) {
        let (tx, rx) = mpsc::channel(16);
        (WorkerConnection::new(tx), rx)
    }

    /// Calls in flight are counted for replicas only: a connection on a
    /// `reject` or `wait` listener has nobody to share them with.
    #[tokio::test]
    async fn another_connections_calls_are_not_counted() {
        let (worker, mut rx) = make_worker();
        worker
            .handle_function(Some(Uuid::new_v4()), "fn1".into(), json!({}), None)
            .await;
        assert!(rx.try_recv().is_ok());
        assert_eq!(worker.executing_count(), 0);
    }

    #[tokio::test]
    async fn handle_function_returns_deferred() {
        let (worker, mut rx) = make_worker();
        let inv_id = Uuid::new_v4();
        let result = worker
            .handle_function(
                Some(inv_id),
                "fn1".into(),
                json!({"key": "val"}),
                Some(std::sync::Arc::new(json!({"session_id": "s_1"}))),
            )
            .await;
        assert!(matches!(result, FunctionResult::Deferred));

        let msg = rx.recv().await.unwrap();
        match msg {
            Outbound::Protocol(Message::InvokeFunction {
                invocation_id,
                function_id,
                data,
                metadata,
                ..
            }) => {
                assert_eq!(invocation_id, Some(inv_id));
                assert_eq!(function_id, "fn1");
                assert_eq!(data, json!({"key": "val"}));
                // Metadata rides as a distinct field on the wire message, not
                // folded into `data`.
                assert_eq!(metadata.as_deref(), Some(&json!({"session_id": "s_1"})));
            }
            _ => panic!("Expected InvokeFunction message"),
        }

        // Verify invocation was tracked
        assert!(worker.invocations.read().await.contains(&inv_id));
    }

    /// Activations queued with an encoded input above
    /// [`crate::protocol::INVOKE_FRAME_WHOLE_UP_TO`] share it: each frame
    /// holds the input's text, not a copy, and decodes to the message.
    #[tokio::test]
    async fn handle_encoded_queues_frames_that_share_the_input() {
        use std::sync::Arc;

        let (worker, mut rx) = make_worker();
        let value = json!({ "key": "v".repeat(crate::protocol::INVOKE_FRAME_WHOLE_UP_TO) });
        let input: Arc<str> = Arc::from(value.to_string());
        let mut ids = Vec::new();
        for _ in 0..3 {
            let id = Uuid::new_v4();
            let result = worker
                .handle_encoded(
                    Some(id),
                    "fn1".into(),
                    EncodedJson::shared(input.clone()),
                    None,
                )
                .await;
            assert!(matches!(result, FunctionResult::Deferred));
            ids.push(id);
        }
        assert_eq!(Arc::strong_count(&input), 4);

        for id in ids {
            match rx.recv().await.unwrap() {
                Outbound::Invoke {
                    invocation_id,
                    frame,
                } => {
                    assert_eq!(invocation_id, Some(id));
                    let message: Message = serde_json::from_str(&frame.into_text()).unwrap();
                    assert!(matches!(
                        message,
                        Message::InvokeFunction { invocation_id, function_id, data, .. }
                            if invocation_id == Some(id)
                                && function_id == "fn1"
                                && data == value
                    ));
                }
                other => panic!("expected an encoded invokefunction, got {other:?}"),
            }
        }
        assert_eq!(Arc::strong_count(&input), 1);
    }
}
