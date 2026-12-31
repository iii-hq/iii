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
//! Two things change in the properties. An email address is replaced by
//! [`EMAIL_PLACEHOLDER`]: any worker in the project can call this function,
//! and the person who typed the address knows it. And more than
//! [`MAX_BYTES`] of them are a note with the size.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
};

use once_cell::sync::Lazy;
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use super::{identify::MAX_EMAIL_LENGTH, posthog::PostHogClient};
use crate::{
    engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest},
    function::FunctionResult,
};

pub const SENT_FN_ID: &str = "iii-telemetry::sent";
const DESCRIPTION: &str = "The anonymous usage events this engine sent to iii since it \
     started, newest first and at most 20, with every property as it was sent (an email address \
     is replaced, and more than 512 KiB of properties is a note with the size). Events from the \
     console in the browser and from other `iii` commands are not included. With usage telemetry \
     off, `enabled` is false and `events` is empty. The answer names every function in the \
     project, also those a listener with limited rights hides from its sessions, so do not expose \
     it on such a listener.";

/// Events kept.
const KEPT: usize = 20;
/// The largest event kept whole, as JSON. Some events carry what a worker
/// published, which has no limit of its own; a heartbeat that names thousands
/// of functions stays far below this.
const MAX_BYTES: usize = 512 * 1024;
// The whole answer is one message, and a worker's connection may take no more
// than 16 MiB.
const _: () = assert!(KEPT * MAX_BYTES < 16 * 1024 * 1024);
const EMAIL_PLACEHOLDER: &str = "<email address>";

/// Text with the shape of an address, in letters of any script. Before the `@`
/// it takes what the sign-up takes: all but blanks, commas, semicolons and
/// angle brackets. The last part of the domain begins with a letter, so
/// `package@1.2.3` is none.
static ADDRESS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"[^\s\p{Cc}@,;<>]+@[\p{L}\p{M}\p{N}-]+(?:\.[\p{L}\p{M}\p{N}-]+)*\.\p{L}[\p{L}\p{M}\p{N}-]+",
    )
    .expect("the address pattern is a literal and compiles")
});

/// One event as it left.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SentEvent {
    /// The event's name, for example `heartbeat`.
    pub event: String,
    /// When it happened.
    pub timestamp: String,
    /// The id it was sent with.
    pub uuid: Option<String>,
    /// Who confirmed it (scheme, host and port). Null when no confirmation came
    /// back after every retry, which does not say that nobody got it: an answer
    /// can be lost on its way.
    pub accepted_by: Option<String>,
    /// Everything the event carried; a note when that was more than 512 KiB,
    /// or when its `email` is too long for an address.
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
        // Again after: what stands in for an address can be longer than it.
        cap(&mut event.properties);
        hide_email(&mut event.properties);
        cap(&mut event.properties);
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

/// A note with the size in place of properties over [`MAX_BYTES`].
fn cap(properties: &mut Value) {
    let bytes = properties.to_string().len();
    if bytes > MAX_BYTES {
        *properties = json!(format!("not kept: {bytes} bytes"));
    }
}

/// Replace the addresses in the event, in values and in keys: whatever has the
/// usual shape of one, and the text of `email` and `$set.email` in any letter case,
/// which also finds an address of another shape.
fn hide_email(properties: &mut Value) {
    let typed: Result<Vec<Regex>, ()> = ["/email", "/$set/email"]
        .iter()
        .filter_map(|pointer| properties.pointer(pointer)?.as_str())
        .map(str::trim)
        .filter(|text| text.contains('@'))
        .map(|text| {
            if text.len() > MAX_EMAIL_LENGTH {
                return Err(());
            }
            RegexBuilder::new(&regex::escape(text))
                .case_insensitive(true)
                .build()
                .map_err(drop)
        })
        .collect();
    // Longer than the sign-up takes, it is no address, and may be too long to
    // look for: then none of the properties are shown.
    let Ok(typed) = typed else {
        *properties = json!("not kept: `email` is too long for an address");
        return;
    };
    replace_text(properties, &|text: &str| {
        // Found in the text as it was, and those that overlap as one: either
        // can hold a part of the other.
        let mut found: Vec<_> = std::iter::once(&*ADDRESS)
            .chain(&typed)
            .flat_map(|address| address.find_iter(text).map(|m| m.range()))
            .collect();
        found.sort_by_key(|range| range.start);
        let (mut shown, mut done) = (String::with_capacity(text.len()), 0);
        for range in found {
            if range.start >= done {
                shown.push_str(&text[done..range.start]);
                shown.push_str(EMAIL_PLACEHOLDER);
            }
            done = done.max(range.end);
        }
        shown.push_str(&text[done..]);
        shown
    });
}

fn replace_text(value: &mut Value, replace: &impl Fn(&str) -> String) {
    match value {
        Value::String(text) => *text = replace(text),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| replace_text(item, replace)),
        Value::Object(fields) => {
            let mut taken = 1;
            for (key, mut field) in std::mem::take(fields) {
                replace_text(&mut field, replace);
                // Two addresses become the same key: the second is numbered,
                // so its value isn't lost.
                let shown = replace(&key);
                let mut key = shown.clone();
                while fields.contains_key(&key) {
                    taken += 1;
                    key = format!("{shown} {taken}");
                }
                fields.insert(key, field);
            }
        }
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
            uuid: None,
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

    fn kept(properties: Value) -> Value {
        let log = SentLog::default();
        log.record(event("user_identified", properties));
        log.newest_first().remove(0).properties
    }

    #[test]
    fn an_address_is_replaced_wherever_it_is() {
        assert_eq!(
            kept(json!({
                "$set": { "email": "a@example.com" },
                "source": "typed A@Example.com twice: a@example.com",
                "user_email": "b@example.com",
                "nested": { "c@example.com": ["d@example.com", 1] },
                "functions": ["orders::charge"],
            })),
            json!({
                "$set": { "email": EMAIL_PLACEHOLDER },
                "source": format!("typed {EMAIL_PLACEHOLDER} twice: {EMAIL_PLACEHOLDER}"),
                "user_email": EMAIL_PLACEHOLDER,
                "nested": { EMAIL_PLACEHOLDER: [EMAIL_PLACEHOLDER, 1] },
                "functions": ["orders::charge"],
            })
        );
    }

    #[test]
    fn an_address_in_letters_of_any_script_is_replaced_at_any_depth() {
        assert_eq!(
            kept(
                json!({ "nested": { "email": "jörg@bücher.example" }, "text": "из почта@пример.рф!" })
            ),
            json!({
                "nested": { "email": EMAIL_PLACEHOLDER },
                "text": format!("из {EMAIL_PLACEHOLDER}!"),
            })
        );
    }

    #[test]
    fn a_typed_address_of_another_shape_is_replaced_too() {
        assert_eq!(
            kept(json!({ "email": "a@10.0.0.1", "source": "typed A@10.0.0.1" })),
            json!({ "email": EMAIL_PLACEHOLDER, "source": format!("typed {EMAIL_PLACEHOLDER}") })
        );
    }

    #[test]
    fn a_typed_address_the_pattern_finds_only_in_part_is_replaced_whole() {
        // The sign-up takes both; the pattern ends the second at `.com`.
        for typed in ["alice😀bob@example.com", "bob@example.com😀.org"] {
            assert_eq!(
                kept(
                    json!({ "$set": { "email": typed }, "nested": { typed: format!("({typed}") } })
                ),
                json!({
                    "$set": { "email": EMAIL_PLACEHOLDER },
                    "nested": { EMAIL_PLACEHOLDER: EMAIL_PLACEHOLDER },
                })
            );
        }
    }

    #[test]
    fn an_email_field_too_long_for_an_address_is_not_shown_anywhere() {
        // One too long to compile as a pattern, too.
        for length in [MAX_EMAIL_LENGTH, 200_000] {
            let long = format!("a@{}", "b".repeat(length));
            for properties in [
                json!({ "email": long, "source": long }),
                json!({ "$set": { "email": long }, "source": long }),
            ] {
                assert_eq!(
                    kept(properties),
                    json!("not kept: `email` is too long for an address")
                );
            }
        }
    }

    #[test]
    fn an_address_that_holds_the_typed_one_is_replaced_whole() {
        assert_eq!(
            kept(json!({ "email": "smith@x.co", "source": "john.smith@x.co, smith@x.com" })),
            json!({
                "email": EMAIL_PLACEHOLDER,
                "source": format!("{EMAIL_PLACEHOLDER}, {EMAIL_PLACEHOLDER}"),
            })
        );
    }

    #[test]
    fn a_package_with_its_version_is_no_address() {
        let properties =
            json!({ "worker_names": ["codex-acp@2.13.0", "@scope/name@1.2.3-beta.1"] });
        assert_eq!(kept(properties.clone()), properties);
    }

    #[test]
    fn addresses_as_keys_keep_their_values() {
        assert_eq!(
            kept(json!({ EMAIL_PLACEHOLDER: 1, "a@example.com": 2, "b@example.com": 3 })),
            json!({ EMAIL_PLACEHOLDER: 1, "<email address> 2": 2, "<email address> 3": 3 })
        );
    }

    #[test]
    fn an_email_field_without_an_address_changes_nothing() {
        let properties = json!({ "email": "a", "os_name": "macos", "source": "a banana" });
        assert_eq!(kept(properties.clone()), properties);
    }

    #[test]
    fn a_huge_event_is_not_kept_whole() {
        // The second one grows past the limit as its addresses are replaced.
        for text in ["x".repeat(MAX_BYTES), "a@b.co ".repeat(MAX_BYTES / 8)] {
            let properties = kept(json!({ "step_title": text }));
            let note = properties.as_str().unwrap_or_default();
            assert!(
                note.starts_with("not kept: "),
                "a note in place of the properties"
            );
        }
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
                insert_id: Some("ins-1".to_string()),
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
        for field in ["event", "timestamp", "uuid", "properties"] {
            assert_eq!(answer["events"][0][field], body["batch"][0][field]);
        }
        assert!(!answer.to_string().contains("phc_test"));
    }
}
