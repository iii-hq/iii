// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What this engine reported, for the person who runs it to read.
//!
//! [`SentLog`] keeps the last events in the form they left in, taken from the
//! payload after it was sent, so nobody has to trust a description of them.
//! In memory only: it starts empty with the engine, and with telemetry off
//! there is nothing to keep.
//!
//! The one change is an email address, which is replaced by
//! [`EMAIL_PLACEHOLDER`] wherever the event has it: any worker in the project
//! can call this function, and the person who typed the address knows it.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
};

use regex::{NoExpand, Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use super::posthog::PostHogClient;
use crate::{
    engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest},
    function::FunctionResult,
};

pub const SENT_FN_ID: &str = "iii-telemetry::sent";
const DESCRIPTION: &str = "The anonymous usage events this engine sent to iii since it started, \
     newest first and at most 20, with every property as it was sent (an email address is \
     replaced). Events from the console in the browser and from other `iii` commands are not \
     included. With usage telemetry off, `enabled` is false and `events` is empty. The answer names \
     every function in the project, also those a listener with limited rights hides from its \
     sessions, so do not expose it on such a listener.";

/// Events kept. A heartbeat names every function in the project, so this is
/// a bound on memory as well as on the answer; at four heartbeats a day it is
/// still several days.
const KEPT: usize = 20;
const EMAIL_PLACEHOLDER: &str = "<the email address you entered>";

/// One event as it left.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SentEvent {
    /// The event's name, for example `heartbeat`.
    pub event: String,
    /// When it happened.
    pub timestamp: String,
    /// The host that accepted it; null when none did after every retry.
    pub accepted_by: Option<String>,
    /// Everything the event carried.
    pub properties: Value,
}

/// The answer of [`SENT_FN_ID`].
#[derive(Debug, Serialize, JsonSchema)]
pub struct SentAnswer {
    /// Whether usage telemetry is on in this engine.
    pub enabled: bool,
    /// The events, newest first.
    pub events: Vec<SentEvent>,
}

/// The last [`KEPT`] events, oldest first.
#[derive(Default)]
pub struct SentLog(Mutex<VecDeque<SentEvent>>);

impl SentLog {
    pub(super) fn record(&self, mut event: SentEvent) {
        hide_email(&mut event.properties);
        let mut events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if events.len() == KEPT {
            events.pop_front();
        }
        events.push_back(event);
    }

    pub fn newest_first(&self) -> Vec<SentEvent> {
        let events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.iter().rev().cloned().collect()
    }
}

/// Replace the address in `email` and `$set.email`, and the same text in every
/// other field, in any letter case: a worker that publishes an address can
/// repeat it, for example in `source`.
fn hide_email(properties: &mut Value) {
    for pointer in ["/email", "/$set/email"] {
        let Some(field) = properties.pointer_mut(pointer) else {
            continue;
        };
        let address = std::mem::replace(field, json!(EMAIL_PLACEHOLDER));
        if let Some(address) = address.as_str().map(str::trim).filter(|a| !a.is_empty())
            && let Ok(address) = RegexBuilder::new(&regex::escape(address))
                .case_insensitive(true)
                .build()
        {
            replace_text(properties, &address);
        }
    }
}

fn replace_text(value: &mut Value, text: &Regex) {
    match value {
        Value::String(s) if text.is_match(s) => {
            *s = text
                .replace_all(s, NoExpand(EMAIL_PLACEHOLDER))
                .into_owned();
        }
        Value::Array(items) => items.iter_mut().for_each(|item| replace_text(item, text)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| replace_text(field, text)),
        _ => {}
    }
}

/// Answer with what `client` sent. `None` is an engine that sends nothing:
/// telemetry is off, or it is on without a project key.
pub(super) fn register_handler(
    engine: &Arc<Engine>,
    enabled: bool,
    client: Option<Arc<PostHogClient>>,
) {
    engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: SENT_FN_ID.to_string(),
            description: Some(DESCRIPTION.to_string()),
            request_format: Some(json!({ "type": "object", "properties": {} })),
            response_format: serde_json::to_value(schemars::schema_for!(SentAnswer)).ok(),
            metadata: None,
        },
        Handler::new(move |_input: Value| {
            let answer = SentAnswer {
                enabled,
                events: client
                    .as_ref()
                    .map(|client| client.sent().newest_first())
                    .unwrap_or_default(),
            };
            async move { FunctionResult::Success(Some(json!(answer))) }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, properties: Value) -> SentEvent {
        SentEvent {
            event: name.to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            accepted_by: Some("https://e.iii.dev".to_string()),
            properties,
        }
    }

    async fn ask(engine: &Arc<Engine>) -> Value {
        crate::workers::observability::metrics::ensure_default_meter();
        engine
            .call(SENT_FN_ID, json!({}))
            .await
            .expect("sent call succeeds")
            .expect("sent returns a value")
    }

    #[test]
    fn events_come_newest_first_and_the_oldest_goes() {
        let log = SentLog::default();
        for n in 0..=KEPT {
            log.record(event(&format!("e{n}"), json!({})));
        }
        let events = log.newest_first();
        assert_eq!(events.len(), KEPT);
        assert_eq!(events[0].event, format!("e{KEPT}"));
        assert_eq!(events[KEPT - 1].event, "e1");
    }

    #[test]
    fn an_address_is_replaced_and_nothing_else() {
        let log = SentLog::default();
        log.record(event(
            "user_identified",
            json!({ "$set": { "email": "a@example.com" }, "source": "console" }),
        ));
        assert_eq!(
            log.newest_first()[0].properties,
            json!({ "$set": { "email": EMAIL_PLACEHOLDER }, "source": "console" })
        );
    }

    #[test]
    fn an_address_is_replaced_wherever_the_event_repeats_it() {
        let log = SentLog::default();
        log.record(event(
            "user_identified",
            json!({
                "$set": { "email": "a@example.com" },
                "source": "typed A@Example.com twice: a@example.com",
                "nested": { "list": ["a@example.com", 1, "b@example.com"] },
            }),
        ));
        log.record(event(
            "onboarding_step",
            json!({ "email": "a@example.com", "step_title": "Hello a@example.com" }),
        ));
        let events = log.newest_first();
        assert_eq!(
            events[1].properties,
            json!({
                "$set": { "email": EMAIL_PLACEHOLDER },
                "source": format!("typed {EMAIL_PLACEHOLDER} twice: {EMAIL_PLACEHOLDER}"),
                "nested": { "list": [EMAIL_PLACEHOLDER, 1, "b@example.com"] },
            })
        );
        assert_eq!(
            events[0].properties,
            json!({
                "email": EMAIL_PLACEHOLDER,
                "step_title": format!("Hello {EMAIL_PLACEHOLDER}"),
            })
        );
    }

    #[tokio::test]
    async fn an_engine_that_sends_nothing_answers_with_no_events() {
        let engine = Arc::new(Engine::new());
        register_handler(&engine, false, None);
        assert_eq!(
            ask(&engine).await,
            json!({ "enabled": false, "events": [] })
        );
    }

    #[tokio::test]
    async fn the_answer_holds_what_the_client_sent() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/batch/"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = Arc::new(PostHogClient::new("phc_test".into(), server.uri()));
        let engine = Arc::new(Engine::new());
        register_handler(&engine, true, Some(Arc::clone(&client)));
        client
            .send_event(super::super::posthog::ProductEvent {
                device_id: "device-1".to_string(),
                user_id: None,
                event_type: "heartbeat".to_string(),
                event_properties: json!({ "functions": ["orders::charge"] }),
                user_properties: None,
                platform: "iii-engine".to_string(),
                os_name: "linux".to_string(),
                app_version: "0.0.0".to_string(),
                time: 1_700_000_000_000,
                insert_id: None,
                country: None,
                language: None,
                ip: None,
            })
            .await
            .unwrap();

        let body: Value = server.received_requests().await.unwrap()[0]
            .body_json()
            .unwrap();
        let answer = ask(&engine).await;
        assert_eq!(answer["enabled"], true);
        assert_eq!(answer["events"][0]["accepted_by"], server.uri());
        assert_eq!(answer["events"][0]["event"], body["batch"][0]["event"]);
        assert_eq!(
            answer["events"][0]["properties"],
            body["batch"][0]["properties"]
        );
        assert!(!answer.to_string().contains("phc_test"));
    }
}
