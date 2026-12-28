// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Calls the engine forwards as they are.
//!
//! Most calls go from one worker to a function of another with nothing to do
//! on the way: no observer, no fx limit, no record of calls, no span of the
//! engine. Such a call takes no task of its own. The reader of the caller's
//! socket hands the frame to the executor's writer, and the reader of the
//! executor's socket hands the answer to the caller's writer; what the engine
//! keeps meanwhile is the call's [`Invocation`], as for any other.

use std::sync::Arc;

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{Completion, Invocation, InvocationHandler};
use crate::{
    engine::Outbound,
    function::EncodedHandler,
    invocation::encoded::EncodedJson,
    observer::ObserverRegistry,
    protocol::Message,
    worker_connections::{Execution, WorkerConnection},
};

/// Who gets the end of a call.
pub enum ReplyTo {
    /// The task that waits for it.
    Waiting(oneshot::Sender<Completion>),
    /// The caller's connection: the engine forwarded the call.
    Forwarded(Forwarded),
}

/// The two ends of a forwarded call.
pub struct Forwarded {
    caller: Arc<WorkerConnection>,
    target: Arc<EncodedHandler>,
    observers: Option<(Arc<ObserverRegistry>, String)>,
}

/// A call to forward. `traceparent` and `baggage` go back with the answer.
pub(crate) struct Forward<'a> {
    pub caller: &'a Arc<WorkerConnection>,
    pub target: Arc<EncodedHandler>,
    pub id: Uuid,
    pub namespace: &'a str,
    pub function_id: String,
    pub frame: EncodedJson,
    pub traceparent: Option<String>,
    pub baggage: Option<String>,
}

impl InvocationHandler {
    /// Sends `call` to its executor. `false`: nothing was sent and nothing is
    /// kept of it, because an end of it is closing, the executor's queue is
    /// full, or its id is in use. The caller then takes the full path, which
    /// waits, or answers with the reason.
    pub(crate) fn forward(&self, call: Forward<'_>) -> bool {
        let Forward {
            caller,
            target,
            id,
            namespace,
            function_id,
            frame,
            traceparent,
            baggage,
        } = call;
        let started = std::time::Instant::now();
        let handler = target.clone();
        let Some(executor) = &handler.forward_to else {
            return false;
        };
        let Ok(permit) = executor.channel.try_reserve() else {
            return false;
        };
        let generation = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let counted = function_id.clone();
        {
            let dashmap::mapref::entry::Entry::Vacant(slot) = self.invocations.entry(id) else {
                return false;
            };
            slot.insert(Invocation {
                generation,
                fx: None,
                observer_set: None,
                observer_delivery: None,
                id,
                function_id,
                worker_id: Some(caller.id),
                reply: ReplyTo::Forwarded(Forwarded {
                    caller: caller.clone(),
                    target,
                    observers: self
                        .observers
                        .get()
                        .filter(|_| executor.features.observe_v2())
                        .map(|observers| (observers.clone(), namespace.to_string())),
                }),
                traceparent,
                baggage,
            });
        }
        let closing = |worker: &WorkerConnection| {
            worker
                .cleanup_claimed
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        // Each connection's cleanup sets its flag before it takes this lock to
        // drain the ids: either it ends the call, or the call is not sent.
        let known = {
            let mut ids = caller.invocations.lock();
            let open = !closing(caller);
            if open {
                ids.insert(id, Some(generation));
                if caller.features.observe_v2() {
                    caller.lock_pending_requests().insert(id, id, generation);
                }
            }
            open
        };
        let sent = known && {
            let mut ids = executor.invocations.lock();
            let mut executions = executor.executions.lock();
            let free = !closing(executor)
                && !executor.channel.is_closed()
                && !executions.contains_key(&id);
            if free {
                executions.insert(
                    id,
                    Execution {
                        generation: Some(generation),
                        ..Execution::default()
                    },
                );
                ids.insert(id, Some(generation));
                permit.send(Outbound::Invoke {
                    invocation_id: Some(id),
                    frame,
                });
            }
            free
        };
        if sent {
            self.record_deferred(&counted, started.elapsed().as_secs_f64());
            return true;
        }
        match self.take_if(&id, |pending| pending.generation == generation) {
            Some(Invocation {
                reply: ReplyTo::Forwarded(ends),
                ..
            }) => {
                ends.forget(&id, generation);
                false
            }
            // The caller left meanwhile, and its cleanup ended the call.
            _ => true,
        }
    }

    /// Whether `id` is a call that the engine forwarded.
    pub(crate) fn is_forwarded(&self, id: &Uuid) -> bool {
        self.invocations
            .get(id)
            .is_some_and(|pending| matches!(pending.reply, ReplyTo::Forwarded(_)))
    }
}

impl Invocation {
    /// Ends the call, taken out of the calls in flight before. The caller of
    /// this holds no lock of a connection.
    pub(crate) fn complete(self, completion: Completion) {
        let ends = match self.reply {
            ReplyTo::Waiting(sender) => {
                let _ = sender.send(completion);
                return;
            }
            ReplyTo::Forwarded(ends) => ends,
        };
        ends.forget(&self.id, self.generation);
        // The observers a match hook named without one being active when the
        // call began are counted, not activated.
        if let (Some(delivered), Some((observers, namespace))) =
            (&completion.delivered, &ends.observers)
        {
            observers.not_held(namespace, &self.function_id, delivered.delivery.named());
        }
        let (result, error) = match completion.result {
            Ok(result) => (result, None),
            Err(error) => (None, Some(error)),
        };
        send_or_wait(
            &ends.caller,
            Outbound::Protocol(Message::InvocationResult {
                invocation_id: self.id,
                function_id: self.function_id,
                result,
                error,
                traceparent: self.traceparent,
                baggage: self.baggage,
                matched: None,
                delivered: false,
            }),
        );
    }

    /// Ends the call with the executor's result as it wrote it. `result` is
    /// one that decodes: see [`crate::engine::Engine::forward_frame`].
    pub(crate) fn complete_raw(self, result: Option<&RawValue>) {
        /// `Message::InvocationResult` of a success, written as it is.
        #[derive(Serialize)]
        struct Frame<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            invocation_id: Uuid,
            function_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            result: Option<&'a RawValue>,
            #[serde(skip_serializing_if = "Option::is_none")]
            traceparent: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            baggage: Option<&'a str>,
        }
        let decoded = || result.and_then(|raw| serde_json::from_str(raw.get()).ok());
        let ReplyTo::Forwarded(ends) = &self.reply else {
            let result = decoded();
            return self.complete(Completion::from(Ok(result)));
        };
        let size = result.map_or(0, |raw| raw.get().len())
            + self.function_id.len()
            + self.traceparent.as_ref().map_or(0, String::len)
            + self.baggage.as_ref().map_or(0, String::len);
        let mut frame = Vec::with_capacity(size + 160);
        let written = serde_json::to_writer(
            &mut frame,
            &Frame {
                kind: "invocationresult",
                invocation_id: self.id,
                function_id: &self.function_id,
                result,
                traceparent: self.traceparent.as_deref(),
                baggage: self.baggage.as_deref(),
            },
        );
        match String::from_utf8(frame) {
            Ok(frame) if written.is_ok() => {
                ends.forget(&self.id, self.generation);
                send_or_wait(&ends.caller, Outbound::Answer(frame));
            }
            // Not expected: every field encodes.
            _ => {
                let result = decoded();
                self.complete(Completion::from(Ok(result)));
            }
        }
    }
}

impl Forwarded {
    /// Takes the call out of what its two connections keep.
    fn forget(&self, id: &Uuid, generation: u64) {
        if self.caller.features.observe_v2() {
            self.caller.lock_pending_requests().remove(id, generation);
        }
        self.caller.forget_generation(id, generation);
        if let Some(executor) = &self.target.forward_to {
            executor.forget_generation(id, generation);
        }
    }
}

/// Queues `message` for `worker`, in a task when its queue is full: nobody
/// else's frames wait for a caller that does not read.
fn send_or_wait(worker: &WorkerConnection, message: Outbound) {
    use tokio::sync::mpsc::error::TrySendError;
    if let Err(TrySendError::Full(message)) = worker.channel.try_send(message)
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        let channel = worker.channel.clone();
        runtime.spawn(async move {
            let _ = channel.send(message).await;
        });
    }
}
