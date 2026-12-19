// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::sync::Arc;

use async_trait::async_trait;
use iii_helpers::stream::{StreamDeleteResult, StreamSetResult, StreamUpdateResult, UpdateOp};
use iii_sdk::protocol::CallRequest;
use iii_sdk::{Capture, IIIClient, Source, register_worker};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    builtins::pubsub_lite::BuiltInPubSubLite,
    engine::Engine,
    workers::stream::{
        StreamMetadata, StreamWrapperMessage,
        adapters::{StreamAdapter, StreamConnection},
        registry::{StreamAdapterFuture, StreamAdapterRegistration},
        structs::{
            StreamDeleteInput, StreamGetInput, StreamListGroupsInput, StreamListInput,
            StreamSetInput, StreamUpdateInput,
        },
    },
};

#[derive(Clone, Debug, Serialize)]
struct PubSubInput {
    topic: String,
    data: Value,
}

/// A [`PubSubInput`] on [`STREAM_EVENTS_TOPIC`], as the observer of
/// [`PUBLISH_FUNCTION_ID`] receives it.
#[derive(Deserialize)]
struct PublishedStreamEvent {
    data: StreamWrapperMessage,
}

pub const STREAM_EVENTS_TOPIC: &str = "stream.events";
/// The pubsub worker's publish function: every engine bridged to the remote
/// instance publishes its stream events through it, and observes its calls on
/// [`STREAM_EVENTS_TOPIC`] to receive the others'.
const PUBLISH_FUNCTION_ID: &str = "publish";

pub struct BridgeAdapter {
    pub_sub: Arc<BuiltInPubSubLite>,
    handler_function_id: String,
    bridge: Arc<IIIClient>,
}

fn bridge_error(context: &str, error: iii_sdk::Error) -> anyhow::Error {
    let message = format!("{context}: {error}");
    anyhow::Error::new(error).context(message)
}

impl BridgeAdapter {
    pub async fn new(bridge_url: String) -> anyhow::Result<Self> {
        tracing::info!(bridge_url = %bridge_url, "Connecting to bridge");

        let bridge = Arc::new(register_worker(
            &bridge_url,
            crate::workers::bridge::bridge_init_options("iii-stream-bridge"),
        ));
        let handler_function_id = format!("stream::bridge::on_pub::{}", uuid::Uuid::new_v4());

        Ok(Self {
            bridge,
            pub_sub: Arc::new(BuiltInPubSubLite::new(None)),
            handler_function_id,
        })
    }
}

#[async_trait]
impl StreamAdapter for BridgeAdapter {
    async fn update(
        &self,
        stream_name: &str,
        group_id: &str,
        item_id: &str,
        ops: Vec<UpdateOp>,
    ) -> anyhow::Result<StreamUpdateResult> {
        let data = StreamUpdateInput {
            stream_name: stream_name.to_string(),
            group_id: group_id.to_string(),
            item_id: item_id.to_string(),
            ops,
            caller_worker_id: None,
        };

        let result = self
            .bridge
            .call(CallRequest {
                function_id: "stream::update".to_string(),
                payload: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to update value via bridge", e))?;

        serde_json::from_value::<StreamUpdateResult>(result)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize update result: {}", e))
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        self.bridge.shutdown_async().await;
        Ok(())
    }

    async fn emit_event(&self, message: StreamWrapperMessage) -> anyhow::Result<()> {
        let data = PubSubInput {
            topic: STREAM_EVENTS_TOPIC.to_string(),
            data: serde_json::to_value(&message)
                .map_err(|e| anyhow::anyhow!("Failed to serialize message: {}", e))?,
        };

        tracing::debug!(data = ?data.clone(), "Emitting event");

        self.bridge
            .call(CallRequest {
                function_id: PUBLISH_FUNCTION_ID.to_string(),
                payload: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to publish event", e))?;
        Ok(())
    }

    async fn set(
        &self,
        stream_name: &str,
        group_id: &str,
        item_id: &str,
        data: Value,
    ) -> anyhow::Result<StreamSetResult> {
        let input = StreamSetInput {
            stream_name: stream_name.to_string(),
            group_id: group_id.to_string(),
            item_id: item_id.to_string(),
            data,
            caller_worker_id: None,
        };
        let result = self
            .bridge
            .call(CallRequest {
                function_id: "stream::set".to_string(),
                payload: serde_json::to_value(input).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to set value via bridge", e))?;

        serde_json::from_value::<StreamSetResult>(result)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize set result: {}", e))
    }

    async fn get(
        &self,
        stream_name: &str,
        group_id: &str,
        item_id: &str,
    ) -> anyhow::Result<Option<Value>> {
        let data = StreamGetInput {
            stream_name: stream_name.to_string(),
            group_id: group_id.to_string(),
            item_id: item_id.to_string(),
            caller_worker_id: None,
        };
        let result = self
            .bridge
            .call(CallRequest {
                function_id: "stream::get".to_string(),
                payload: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to get value via bridge", e))?;

        serde_json::from_value::<Option<Value>>(result)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize get result: {}", e))
    }

    async fn delete(
        &self,
        stream_name: &str,
        group_id: &str,
        item_id: &str,
    ) -> anyhow::Result<StreamDeleteResult> {
        let data = StreamDeleteInput {
            stream_name: stream_name.to_string(),
            group_id: group_id.to_string(),
            item_id: item_id.to_string(),
            caller_worker_id: None,
        };
        let result = self
            .bridge
            .call(CallRequest {
                function_id: "stream::delete".to_string(),
                payload: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to delete value via bridge", e))?;

        serde_json::from_value::<StreamDeleteResult>(result)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize delete result: {}", e))
    }

    async fn get_group(&self, stream_name: &str, group_id: &str) -> anyhow::Result<Vec<Value>> {
        let data = StreamListInput {
            stream_name: stream_name.to_string(),
            group_id: group_id.to_string(),
            caller_worker_id: None,
        };

        let result = self
            .bridge
            .call(CallRequest {
                function_id: "stream::list".to_string(),
                payload: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to get group via bridge", e))?;

        serde_json::from_value::<Vec<Value>>(result)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize get group result: {}", e))
    }

    async fn list_groups(&self, stream_name: &str) -> anyhow::Result<Vec<String>> {
        let data = StreamListGroupsInput {
            stream_name: stream_name.to_string(),
            caller_worker_id: None,
        };
        let result = self
            .bridge
            .call(CallRequest {
                function_id: "stream::list_groups".to_string(),
                payload: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
                action: None,
                timeout_ms: None,
            })
            .await
            .map_err(|e| bridge_error("Failed to list groups via bridge", e))?;

        serde_json::from_value::<Vec<String>>(result)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize list groups result: {}", e))
    }

    async fn list_all_stream(&self) -> anyhow::Result<Vec<StreamMetadata>> {
        Ok(vec![])
    }

    async fn subscribe(
        &self,
        id: String,
        connection: Arc<dyn StreamConnection>,
    ) -> anyhow::Result<()> {
        self.pub_sub.subscribe(id, connection).await;
        Ok(())
    }
    async fn unsubscribe(&self, id: String) -> anyhow::Result<()> {
        self.pub_sub.unsubscribe(id).await;
        Ok(())
    }

    async fn watch_events(&self) -> anyhow::Result<()> {
        let handler_function_id = self.handler_function_id.clone();
        let pub_sub = self.pub_sub.clone();
        self.bridge.register_function(
            handler_function_id.clone(),
            iii_sdk::RegisterFunction::new_async(move |data: Value| {
                let pub_sub = pub_sub.clone();

                async move {
                    match decode_published(data) {
                        Ok(PublishedStreamEvent { data }) => {
                            tracing::debug!(data = ?data, "Event: Received event");
                            pub_sub.send_msg(data);
                            Ok(Value::Null)
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "Failed to deserialize stream message");
                            Err(iii_sdk::Error::Remote {
                                code: "DESERIALIZATION_ERROR".to_string(),
                                message: format!("Failed to deserialize stream message: {}", e),
                                details: None,
                                stacktrace: None,
                            })
                        }
                    }
                }
            }),
        );

        self.bridge.observe(
            Source::function(PUBLISH_FUNCTION_ID)
                .filters(json!({ "input.topic": { "$eq": STREAM_EVENTS_TOPIC } }))
                .capture([Capture::Input]),
            handler_function_id,
        );

        self.pub_sub.watch_events().await;
        Ok(())
    }
}

/// The [`PublishedStreamEvent`] an activation of the relay carries: the
/// payload's `input` is what `publish` was called with. Taken out of the
/// payload, which the relay owns, rather than copied.
fn decode_published(mut payload: Value) -> serde_json::Result<PublishedStreamEvent> {
    let input = payload
        .get_mut("input")
        .map(Value::take)
        .unwrap_or(Value::Null);
    serde_json::from_value(input)
}

fn make_adapter(_engine: Arc<Engine>, config: Option<Value>) -> StreamAdapterFuture {
    Box::pin(async move {
        let bridge_url = config
            .as_ref()
            .and_then(|c| c.get("bridge_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("ws://localhost:49134")
            .to_string();
        Ok(Arc::new(BridgeAdapter::new(bridge_url).await?) as Arc<dyn StreamAdapter>)
    })
}

crate::register_adapter!(<StreamAdapterRegistration> name: "bridge", make_adapter);

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapper() -> Value {
        json!({
            "type": "stream",
            "timestamp": 7,
            "streamName": "chat",
            "groupId": "room-1",
            "id": "msg-1",
            "event": { "type": "create", "data": { "text": "hi" } },
        })
    }

    /// The relay decodes the observed `publish` call's input out of the
    /// envelope it receives (the input is taken, not cloned).
    #[test]
    fn the_relay_decodes_the_published_event_from_the_envelope() {
        let payload = json!({
            "observer_id": "o",
            "activation_id": "a",
            "function_id": PUBLISH_FUNCTION_ID,
            "invocation_id": "i",
            "status": "success",
            "input": { "topic": STREAM_EVENTS_TOPIC, "data": wrapper() },
            "started_at_ms": 1,
            "duration_ms": 0.5,
        });
        let event = decode_published(payload).expect("decoded");
        assert_eq!(event.data.stream_name, "chat");
        assert_eq!(event.data.group_id, "room-1");
        assert_eq!(event.data.id.as_deref(), Some("msg-1"));
        assert_eq!(event.data.timestamp, 7);
        assert_eq!(
            serde_json::to_value(&event.data).unwrap()["event"],
            wrapper()["event"]
        );
    }

    /// An envelope without the input (or with a malformed one) is an error,
    /// as before.
    #[test]
    fn the_relay_refuses_an_envelope_without_a_published_event() {
        assert!(decode_published(json!({ "observer_id": "o" })).is_err());
        assert!(decode_published(json!({ "input": { "topic": "t" } })).is_err());
        assert!(decode_published(json!(null)).is_err());
    }
}
