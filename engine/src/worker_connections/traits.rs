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
    worker_connections::{Execution, WorkerConnection},
};

/// What a worker connection sends as an invocation's `data`.
enum Input {
    Value(Value),
    /// Already encoded: sent as is (see [`crate::protocol::invoke_frame`]).
    Encoded(EncodedJson),
}

/// Captured by both closures of one registration. Never resolve these fields by name
/// at send time: a replacement on the very same socket has a different identity.
#[derive(Clone, Copy, Default)]
struct Publication {
    id: Option<Uuid>,
    policy_bearing: bool,
}

impl Publication {
    fn stamp(
        self,
        worker: &WorkerConnection,
        function_id: &str,
        has_path: bool,
        checked: bool,
    ) -> Result<Option<Uuid>, ErrorBody> {
        if !checked && !self.policy_bearing {
            return Ok(None);
        }
        if has_path && let Some(error) = worker.fx_transport_refusal(function_id) {
            return Err(error);
        }
        if !worker.features.fx_publication_v1() {
            return Err(missing_feature(
                function_id,
                crate::protocol::FEATURE_FX_PUBLICATION_V1,
            ));
        }
        self.id.map(Some).ok_or_else(|| {
            ErrorBody::new("FX_DENIED", "No identity for this FX function publication")
        })
    }
}

fn missing_feature(function_id: &str, feature: &str) -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        format!(
            "Upgrade the worker hosting {function_id}: restricted deliveries require {feature}"
        ),
    )
    .with_details(serde_json::Map::from_iter([
        ("function_id".into(), Value::String(function_id.into())),
        ("required_feature".into(), Value::String(feature.into())),
    ]))
}

struct PublishedHandler {
    worker: WorkerConnection,
    publication: Publication,
}

impl FunctionHandler for PublishedHandler {
    fn handle_function<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Value,
        metadata: Option<std::sync::Arc<Value>>,
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>> {
        self.worker.invoke(
            invocation_id,
            function_id,
            Input::Value(input),
            metadata,
            self.publication,
        )
    }

    fn forward_to(&self) -> Option<WorkerConnection> {
        (!self.publication.policy_bearing).then(|| self.worker.clone())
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
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>> {
        self.worker.invoke(
            invocation_id,
            function_id,
            Input::Encoded(input),
            metadata,
            self.publication,
        )
    }
}

/// One call counted in [`WorkerConnection::calls_queueing`], until dropped.
struct Queueing<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Queueing<'a> {
    fn new(calls: &'a std::sync::atomic::AtomicUsize) -> Self {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(calls)
    }
}

impl Drop for Queueing<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl FunctionHandler for WorkerConnection {
    fn handle_function<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Value,
        metadata: Option<std::sync::Arc<Value>>,
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>> {
        self.invoke(
            invocation_id,
            function_id,
            Input::Value(input),
            metadata,
            Publication::default(),
        )
    }

    fn forward_to(&self) -> Option<WorkerConnection> {
        Some(self.clone())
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
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>> {
        self.invoke(
            invocation_id,
            function_id,
            Input::Encoded(input),
            metadata,
            Publication::default(),
        )
    }
}

impl WorkerConnection {
    pub(crate) fn published_handler(
        &self,
        publication_id: Option<Uuid>,
        policy_bearing: bool,
    ) -> Box<dyn FunctionHandler + Send + Sync> {
        Box::new(PublishedHandler {
            worker: self.clone(),
            publication: Publication {
                id: publication_id.filter(|_| self.features.fx_publication_v1()),
                policy_bearing,
            },
        })
    }

    pub(crate) fn local_function_id<'a>(&self, id: &'a str) -> Option<&'a str> {
        let prefix = self
            .session
            .as_ref()?
            .function_registration_prefix
            .as_deref()?;
        id.strip_prefix(prefix)?.strip_prefix("::")
    }

    pub(crate) fn fx_transport_refusal(&self, local_id: &str) -> Option<ErrorBody> {
        (!self.features.fx_context_v1())
            .then(|| missing_feature(local_id, crate::protocol::FEATURE_FX_CONTEXT_V1))
    }

    /// Sends the worker an `invokefunction` for the invocation.
    fn invoke<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Input,
        metadata: Option<std::sync::Arc<Value>>,
        publication: Publication,
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>> {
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
        let otel_context = if inject_traceparent_from_context(&span_cx).is_some() {
            span_cx
        } else {
            opentelemetry::Context::current()
        };

        Box::pin(async move {
            let traceparent = inject_traceparent_from_context(&otel_context);
            let baggage = inject_baggage_from_context(&otel_context);

            let current = crate::observer::InvocationCtx::current();
            let delivery = current.as_ref().and_then(|ctx| ctx.fx_delivery());
            let checked = current.as_ref().is_some_and(|ctx| ctx.needs_publication());
            let stamp = publication.stamp(self, &function_id, delivery.is_some(), checked);
            let publication_id = match stamp {
                Ok(id) => id,
                Err(error) => {
                    crate::invocation::mark_fx_delivery_denied(invocation_id);
                    return FunctionResult::Failure(error);
                }
            };
            // Only a stamped delivery uses the effective id from the receipt. Legacy
            // dispatch still addresses the worker's local (unprefixed) function.
            let function_id = if publication_id.is_some() {
                function_id
            } else {
                self.local_function_id(&function_id)
                    .map(str::to_owned)
                    .unwrap_or(function_id)
            };

            let stopped = || {
                FunctionResult::Failure(ErrorBody {
                    code: "invocation_stopped".into(),
                    message: "Invocation stopped".into(),
                    stacktrace: None,
                    details: None,
                })
            };
            if self
                .cleanup_claimed
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return stopped();
            }

            // Counted while it waits, until it is tracked below or given up.
            let queueing = Queueing::new(&self.calls_queueing);

            // Reserve before tracking so cancellation while waiting for capacity
            // cannot leave a worker-local ID behind.
            let mut cleanup_done = self.cleanup_done.subscribe();
            let permit = tokio::select! {
                biased;
                _ = cleanup_done.wait_for(|done| *done) => return stopped(),
                result = self.channel.reserve() => match result {
                    Ok(permit) => permit,
                    Err(err) => return FunctionResult::Failure(ErrorBody {
                        code: "channel_send_failed".into(),
                        message: err.to_string(),
                        stacktrace: None,
                        details: None,
                    }),
                },
            };

            let mut invocations = self.invocations.lock();
            // A reserved permit can outlive channel closure. Serialize registration
            // with cleanup's drain, and reject it once cleanup has started.
            if self
                .cleanup_claimed
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return stopped();
            }
            if self.channel.is_closed() {
                return FunctionResult::Failure(ErrorBody {
                    code: "channel_send_failed".into(),
                    message: "channel closed".into(),
                    stacktrace: None,
                    details: None,
                });
            }
            let fx_context = match delivery {
                None => None,
                Some(delivery) => match delivery.attach(self.id, &self.fx_bindings) {
                    Ok(reference) => Some(reference),
                    Err(error) => {
                        crate::invocation::mark_fx_delivery_denied(invocation_id);
                        return FunctionResult::Failure(error);
                    }
                },
            };
            if let Some(id) = invocation_id {
                let mut executions = self.executions.lock();
                if executions.contains_key(&id) {
                    return FunctionResult::Failure(ErrorBody::new(
                        "invocation_id_in_use",
                        "Executor is still running this invocation ID",
                    ));
                }
                let generation = crate::invocation::DELIVERY_INDEX
                    .try_with(|index| {
                        index.executor.get_or_init(|| self.clone());
                        index.generation
                    })
                    .ok();
                let mut above = None;
                if delivery.is_some()
                    && let Some(ctx) = current.as_ref()
                    && let Some(caller) = ctx.caller().and_then(|c| c.invocation_id.as_deref())
                    && let Ok(caller) = Uuid::parse_str(caller)
                    && let Some(execution) = executions.get_mut(&caller)
                {
                    // Before the frame can be written.
                    execution.limited_below = execution.limited_below.saturating_add(1);
                    above = Some((caller, execution.generation));
                }
                executions.insert(
                    id,
                    Execution {
                        generation,
                        limited: delivery.is_some(),
                        above,
                        ..Execution::default()
                    },
                );
                invocations.insert(id, generation);
            }
            // Under the same lock: whoever reads both finds the call once.
            drop(queueing);
            // The caller, depth and activation of this invocation (D9): only a
            // connection that declared `observe.v1` gets the new fields. The
            // engine keeps the depth for what the connection does meanwhile
            // without saying (see `WorkerConnection::inflight_depth`).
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
                Input::Encoded(data) => match crate::protocol::invoke_frame_with_fx(
                    invocation_id,
                    &function_id,
                    data,
                    traceparent.as_deref(),
                    baggage.as_deref(),
                    metadata.as_deref(),
                    caller.as_deref(),
                    observe_depth,
                    activation.as_ref(),
                    fx_context,
                    publication_id,
                ) {
                    Ok(frame) => {
                        permit.send(Outbound::Invoke {
                            invocation_id,
                            frame,
                        });
                        return FunctionResult::Deferred;
                    }
                    // Not expected (every field encodes): sent as a message.
                    Err(data) => data.to_value(),
                },
            };
            permit.send(Outbound::Protocol(Message::InvokeFunction {
                fx_context,
                publication_id,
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
            FunctionResult::Deferred
        })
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

    #[tokio::test]
    async fn missing_publication_refuses_only_the_identity_dependent_delivery() {
        use crate::protocol::{FEATURE_FX_CONTEXT_V1, FEATURE_FX_PUBLICATION_V1};

        for encoded in [false, true] {
            for (features, token, late) in [
                (
                    vec![FEATURE_FX_CONTEXT_V1.into()],
                    Some(Uuid::new_v4()),
                    false,
                ),
                (vec![FEATURE_FX_PUBLICATION_V1.into()], None, false),
                (
                    vec![FEATURE_FX_PUBLICATION_V1.into()],
                    Some(Uuid::new_v4()),
                    true,
                ),
            ] {
                let (worker, mut rx) = make_worker();
                if !late {
                    worker.features.set(&features);
                }
                let marked = worker.published_handler(token, true);
                if late {
                    worker.features.set(&features);
                }
                let id = Uuid::new_v4();
                let result = if encoded {
                    marked
                        .handle_encoded(
                            Some(id),
                            "target".into(),
                            EncodedJson::shared("null".into()),
                            None,
                        )
                        .await
                } else {
                    marked
                        .handle_function(Some(id), "target".into(), Value::Null, None)
                        .await
                };
                assert!(
                    matches!(result, FunctionResult::Failure(error) if error.code == "FX_DENIED")
                );
                assert!(rx.try_recv().is_err());
                assert!(worker.fx_bindings.unused());
                assert!(!worker.executions.read().await.contains(&id));

                let ordinary = worker.published_handler(token, false);
                let sent = ordinary
                    .handle_function(None, "target".into(), Value::Null, None)
                    .await;
                assert!(matches!(sent, FunctionResult::Deferred));
                assert!(matches!(
                    rx.try_recv(),
                    Ok(Outbound::Protocol(Message::InvokeFunction {
                        publication_id: None,
                        fx_context: None,
                        ..
                    }))
                ));
            }
        }
    }
}
