// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The observers of the check: `observe` of `cases.json`. A worker can run a part of its code
//! only when somebody observes a function of it (`is_observed`), so the check observes it, as
//! each other worker can: `iii.observe` of the SDK, and what the engine or the worker refuses is
//! an error of the check.
//!
//! ```text
//!  the check ── iii.observe(function, EVENTS) ─► the engine ─► the worker under test
//!      ▲                                                            │ a call, its event
//!      └────────── EVENTS: answers null, does nothing ◄─────────────┘
//! ```
//!
//! With `error`, the first events of the observer get that error: a worker that delivers has code
//! for a subscriber that fails. With `refused`, the worker must refuse the observer with that code:
//! its hook has code for an observer that it cannot serve.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use iii_sdk::{
    Capture, Error, IIIClient, ObserverHandle, ObserverOptions, ObserverState, RegisterFunction,
    Source, current_invocation,
};
use serde_json::Value;
use uuid::Uuid;

use super::error::FxError;
use super::json::{Json, Obj};
use super::live::SETTLE;
use super::mocks::error_of;
use super::stack::{CallsReader, RecordedCall, Stack, WORKER_UP};

/// The function of the check that each event goes to. No worker may call or register it.
pub const EVENTS: &str = "iii-fx-check::on-event";

/// More than the engine gives a worker to answer.
const ACTIVE: Duration = Duration::from_secs(40);

const KEYS: [&str; 9] = [
    "function",
    "args",
    "filters",
    "capture",
    "metadata",
    "max_fires",
    "max_in_flight",
    "error",
    "refused",
];
const ERROR_KEYS: [&str; 3] = ["code", "message", "times"];

/// One observer of the check, with the fields of `iii.observe`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Observe {
    /// A function of the worker under test.
    pub function: String,
    pub args: Option<Json>,
    pub filters: Option<Obj>,
    pub capture: Option<Vec<Capture>>,
    pub metadata: Option<Json>,
    pub max_fires: Option<u64>,
    pub max_in_flight: Option<u32>,
    pub error: Option<EventError>,
    /// The code of its `refused`: the refusal that it must get.
    pub refused: Option<String>,
}

/// The `error` of an observer: what [`EVENTS`] answers to its events.
#[derive(Clone, Debug, PartialEq)]
pub struct EventError {
    pub code: String,
    pub message: String,
    /// The first ones get it, and the later ones `null`. None: each event gets it.
    pub times: Option<u32>,
}

/// The `observe` list of the worker `name`.
pub fn observers_of(given: Option<&Json>, name: &str) -> Result<Vec<Observe>, FxError> {
    let list = match given {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => {
            return Err(FxError::bad(format!(
                "the `observe` of `{name}` must be a list."
            )));
        }
    };
    (1..)
        .zip(list)
        .map(|(number, entry)| {
            observer_of(entry)
                .map_err(|why| FxError::bad(format!("observer {number} of `{name}` {why}")))
        })
        .collect()
}

fn observer_of(entry: &Json) -> Result<Observe, String> {
    let entry = entry.as_obj().ok_or("must be an object.")?;
    if let Some(key) = entry.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(format!(
            "has the key `{key}`. The keys are: {}.",
            KEYS.join(", ")
        ));
    }
    let function = entry.get("function").ok_or("has no `function`.")?;
    let function = function
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or("must have a function id as its `function`.")?;
    let filters = match entry.get("filters") {
        None => None,
        Some(Json::Object(filters)) => Some(filters.clone()),
        Some(_) => return Err("must have an object as its `filters`.".into()),
    };
    let capture = match entry.get("capture") {
        None => None,
        Some(given) => Some(capture_of(given).ok_or(
            "must have a list of input, output, error, caller, metadata as its `capture`.",
        )?),
    };
    let refused = match entry.get("refused") {
        None => None,
        Some(_) if entry.contains_key("error") => {
            return Err("has `refused` and `error`. A refused observer gets no event.".into());
        }
        Some(given) => Some(
            code_of(given)
                .ok_or("must have a text as the `code` of its `refused`, and no other key.")?,
        ),
    };
    let count = |key: &str| count_of(entry, key).map_err(|why| format!("must have {why}"));
    Ok(Observe {
        function: function.to_string(),
        args: entry.get("args").cloned(),
        filters,
        capture,
        metadata: entry.get("metadata").cloned(),
        max_fires: count("max_fires")?.map(u64::from),
        max_in_flight: count("max_in_flight")?,
        error: match entry.get("error") {
            None => None,
            Some(given) => {
                Some(event_error_of(given).map_err(|why| format!("has an `error` {why}"))?)
            }
        },
        refused,
    })
}

/// The code of `{"code": "UNKNOWN_DB"}`.
fn code_of(refused: &Json) -> Option<String> {
    let refused = refused.as_obj().filter(|refused| refused.len() == 1)?;
    let code = refused.get("code")?.as_str()?;
    (!code.trim().is_empty()).then(|| code.to_string())
}

fn count_of(given: &Obj, key: &str) -> Result<Option<u32>, String> {
    let Some(given) = given.get(key) else {
        return Ok(None);
    };
    let count = given.as_i64().and_then(|n| u32::try_from(n).ok());
    match count.filter(|n| *n > 0) {
        None => Err(format!("a whole number from 1 as its `{key}`.")),
        count => Ok(count),
    }
}

fn event_error_of(given: &Json) -> Result<EventError, String> {
    let error = given.as_obj().ok_or("that is no object.")?;
    if let Some(key) = error.keys().find(|key| !ERROR_KEYS.contains(&key.as_str())) {
        return Err(format!(
            "with the key `{key}`. The keys are: {}.",
            ERROR_KEYS.join(", ")
        ));
    }
    for key in ["code", "message"] {
        let text = |text: &Json| text.as_str().is_some_and(|text| !text.trim().is_empty());
        if !error.get(key).is_none_or(text) {
            return Err(format!("that must have a text as its `{key}`."));
        }
    }
    let (code, message) = error_of(given);
    Ok(EventError {
        code,
        message,
        times: count_of(error, "times").map_err(|why| format!("that must have {why}"))?,
    })
}

fn capture_of(given: &Json) -> Option<Vec<Capture>> {
    let known = |part: &Json| match Capture::from(part.as_str()?) {
        Capture::Unknown(_) => None,
        known => Some(known),
    };
    given.as_array()?.iter().map(known).collect()
}

/// What [`EVENTS`] answers: the errors that are left, by the id of the observer.
#[derive(Clone, Debug, Default)]
pub struct Events(Arc<Mutex<HashMap<String, EventError>>>);

/// Registers [`EVENTS`]. Before the code of any worker runs: then none can have the name.
pub fn take_events(client: &IIIClient) -> Events {
    let events = Events::default();
    let answers = events.clone();
    client.register_function(
        EVENTS,
        RegisterFunction::new_async(move |_: Value| {
            let answers = answers.clone();
            async move {
                let observer = current_invocation().and_then(|call| call.activation);
                answers.next(observer.map(|by| by.observer_id).as_deref())
            }
        }),
    );
    events
}

impl Events {
    fn fail(&self, observer: &str, error: EventError) {
        let mut left = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        left.insert(observer.to_string(), error);
    }

    /// The answer to an event of `observer`. It is one of the counted ones.
    fn next(&self, observer: Option<&str>) -> Result<Value, Error> {
        let mut left = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let error = observer.and_then(|observer| left.get_mut(observer));
        let Some(error) = error.filter(|error| error.times != Some(0)) else {
            return Ok(Value::Null);
        };
        error.times = error.times.map(|times| times - 1);
        Err(Error::Remote {
            code: error.code.clone(),
            message: error.message.clone(),
            stacktrace: None,
            details: None,
        })
    }
}

impl Observe {
    /// Makes the observer, and waits for the answer of the engine and the worker: it is active, or
    /// refused.
    async fn start(&self, client: &IIIClient, events: &Events) -> Result<ObserverHandle, String> {
        let value = |json: &Json| serde_json::to_value(json).unwrap_or(Value::Null);
        let mut source = Source::function(&self.function);
        if let Some(args) = &self.args {
            source = source.args(value(args));
        }
        if let Some(filters) = &self.filters {
            source = source.filters(value(&Json::Object(filters.clone())));
        }
        if let Some(capture) = &self.capture {
            source = source.capture(capture.clone());
        }
        let mut options = ObserverOptions::default();
        if let Some(metadata) = &self.metadata {
            options = options.metadata(value(metadata));
        }
        if let Some(max_fires) = self.max_fires {
            options = options.max_fires(max_fires);
        }
        if let Some(max_in_flight) = self.max_in_flight {
            options = options.max_in_flight(max_in_flight);
        }
        if let Some(error) = &self.error {
            // Before the observer is there: its first event can come at once.
            let id = Uuid::new_v4().to_string();
            events.fail(&id, error.clone());
            options = options.id(id);
        }
        let handle = client.observe_with(source, EVENTS, options);
        match tokio::time::timeout(ACTIVE, handle.ready()).await {
            Ok(Err(_)) if refusal(&handle).is_none() => Err("refused with it is not active".into()),
            Ok(_) => Ok(handle),
            Err(_) => Err(format!("refused with no answer in {} s", ACTIVE.as_secs())),
        }
    }

    /// What is wrong in the answer `refused` to the observer: `(its code, its words)`, or None when
    /// it is active.
    fn wrong(&self, refused: Option<(String, String)>) -> Option<String> {
        match (&self.refused, refused) {
            (None, refused) => refused.map(|(_, why)| format!("refused with {why}")),
            (Some(code), None) => Some(format!("accepted. Its `refused` says `{code}`")),
            (Some(code), Some((with, _))) if *code == with => None,
            (Some(code), Some((_, why))) => {
                Some(format!("refused with {why}. Its `refused` says `{code}`"))
            }
        }
    }
}

/// Why `observer` is refused: the code, and the words with it. A worker can do so after it took it.
fn refusal(observer: &ObserverHandle) -> Option<(String, String)> {
    let reason = observer.reason();
    (observer.state() == ObserverState::Error).then(|| {
        reason.map_or_else(
            || (String::new(), "no reason".to_string()),
            |reason| {
                let words = format!("{}: {}", reason.code, reason.message);
                (reason.code, words)
            },
        )
    })
}

/// Makes the observers of the check for `worker`, the worker under test, which is up, with the
/// `events` of [`take_events`]. What the worker does for an observer, also for one that it refuses,
/// is of its start. Returns the calls read on the way.
pub async fn start(
    stack: &Stack,
    events: &Events,
    calls: &mut CallsReader,
    worker: &str,
    observers: &[Observe],
) -> Result<Vec<RecordedCall>, FxError> {
    let failed = |number: usize, why: String| {
        let function = &observers[number].function;
        FxError::bad(format!(
            "observer {} of `{worker}`, of `{function}`: {}",
            number + 1,
            stack.hide(why)
        ))
    };
    let ids = || observers.iter().map(|observer| observer.function.as_str());
    let read = calls
        .wait_up(stack.client(), worker, WORKER_UP, |reader| {
            // A function of another worker ends the wait too.
            let mine = reader.functions_of(worker);
            reader.has_all(ids()) || ids().any(|id| reader.has_all([id]) && !mine.contains(id))
        })
        .await;
    let read = match read {
        Err(error) if error.code() != "FX_WORKER_NOT_UP" => return Err(error),
        read => read,
    };
    let mine = calls.functions_of(worker);
    if let Some(number) = ids().position(|id| !mine.contains(id)) {
        let why = format!(
            "`{worker}` has no such function. The check observes only the worker under test."
        );
        return Err(failed(number, why));
    }
    let read = read?;
    let mut all = Vec::new();
    for (number, observer) in observers.iter().enumerate() {
        let made = observer.start(stack.client(), events).await;
        let made = made.map_err(|why| failed(number, why))?;
        if observer.refused.is_none() {
            if let Some(why) = observer.wrong(refusal(&made)) {
                return Err(failed(number, why));
            }
            calls.watch(made.id());
        }
        all.push(made);
    }
    tokio::time::sleep(SETTLE).await;
    for (number, (observer, made)) in observers.iter().zip(&all).enumerate() {
        if let Some(why) = observer.wrong(refusal(made)) {
            return Err(failed(number, why));
        }
        // The engine does not try it again when the worker changes: it watches nothing.
        if observer.refused.is_some() {
            let _ = tokio::time::timeout(ACTIVE, made.dispose()).await;
        }
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    #[test]
    fn an_observer_has_the_fields_of_the_sdk() {
        assert_eq!(observers_of(None, "w").expect("none"), []);
        let given = json(
            r#"[{"function": "w::on-change"},
                {"function": "w::on-comment", "args": {"ticket_id": "K-1"}, "filters": {},
                 "capture": ["input", "caller"], "metadata": {"a": 1}, "max_fires": 2,
                 "max_in_flight": 1, "error": {"code": "DOWN", "message": "no", "times": 4}},
                {"function": "w::on-comment", "error": {}},
                {"function": "w::on-comment", "refused": {"code": "TICKET_REQUIRED"}}]"#,
        );
        let read = observers_of(Some(&given), "w").expect("observers");
        let plain = Observe {
            function: "w::on-change".into(),
            ..Observe::default()
        };
        let full = Observe {
            function: "w::on-comment".into(),
            args: Some(json(r#"{"ticket_id": "K-1"}"#)),
            filters: Some(Obj::new()),
            capture: Some(vec![Capture::Input, Capture::Caller]),
            metadata: Some(json(r#"{"a": 1}"#)),
            max_fires: Some(2),
            max_in_flight: Some(1),
            error: Some(error("DOWN", "no", Some(4))),
            refused: None,
        };
        // The words of the `error` of a mock with no words.
        let fails = Observe {
            function: "w::on-comment".into(),
            error: Some(error("MOCK", "an error of a mock", None)),
            ..Observe::default()
        };
        let refused = Observe {
            function: "w::on-comment".into(),
            refused: Some("TICKET_REQUIRED".into()),
            ..Observe::default()
        };
        assert_eq!(read, [plain, full, fails, refused]);
    }

    #[test]
    fn an_observer_gets_the_answer_that_its_entry_says() {
        let gone = || Some(("GONE".to_string(), "GONE: no table".to_string()));
        for (refused, answer, wrong) in [
            (None, None, None),
            (None, gone(), Some("refused with GONE: no table")),
            (Some("GONE"), gone(), None),
            (
                Some("GONE"),
                None,
                Some("accepted. Its `refused` says `GONE`"),
            ),
            (
                Some("NO_TABLE"),
                gone(),
                Some("refused with GONE: no table. Its `refused` says `NO_TABLE`"),
            ),
        ] {
            let observer = Observe {
                refused: refused.map(String::from),
                ..Observe::default()
            };
            let said = observer.wrong(answer.clone());
            assert_eq!(said.as_deref(), wrong, "{refused:?} {answer:?}");
        }
    }

    fn error(code: &str, message: &str, times: Option<u32>) -> EventError {
        EventError {
            code: code.into(),
            message: message.into(),
            times,
        }
    }

    /// Each observer has its own count, and what is not one of its events uses none of it.
    #[test]
    fn the_first_events_of_an_observer_get_its_error() {
        let events = Events::default();
        events.fail("two", error("DOWN", "no", Some(2)));
        events.fail("each", error("GONE", "never", None));
        let next = |observer: Option<&str>| match events.next(observer) {
            Ok(value) => value.to_string(),
            Err(error) => error.to_string(),
        };
        let (down, gone) = ("remote error (DOWN): no", "remote error (GONE): never");
        for (observer, answer) in [
            (Some("two"), down),
            (Some("each"), gone),
            (Some("other"), "null"),
            (None, "null"),
            (Some("two"), down),
            (Some("two"), "null"),
            (Some("each"), gone),
            (Some("two"), "null"),
        ] {
            assert_eq!(next(observer), answer, "{observer:?}");
        }
    }

    #[test]
    fn each_refusal_of_an_observer() {
        let keys = "The keys are: function, args, filters, capture, metadata, max_fires, \
                    max_in_flight, error, refused.";
        let capture =
            "must have a list of input, output, error, caller, metadata as its `capture`.";
        let code = "must have a text as the `code` of its `refused`, and no other key.";
        for (entry, why) in [
            ("1", "must be an object.".to_string()),
            ("{}", "has no `function`.".into()),
            (
                r#"{"function": " "}"#,
                "must have a function id as its `function`.".into(),
            ),
            (
                r#"{"function": "w::e", "config": {}}"#,
                format!("has the key `config`. {keys}"),
            ),
            (
                r#"{"function": "w::e", "id": "mine"}"#,
                format!("has the key `id`. {keys}"),
            ),
            (
                r#"{"function": "w::e", "namespace": "other"}"#,
                format!("has the key `namespace`. {keys}"),
            ),
            (
                r#"{"function": "w::e", "expires_in_ms": 5}"#,
                format!("has the key `expires_in_ms`. {keys}"),
            ),
            (
                r#"{"function": "w::e", "filters": []}"#,
                "must have an object as its `filters`.".into(),
            ),
            (
                r#"{"function": "w::e", "capture": "input"}"#,
                capture.into(),
            ),
            (
                r#"{"function": "w::e", "capture": ["all"]}"#,
                capture.into(),
            ),
            (
                r#"{"function": "w::e", "max_fires": 0}"#,
                "must have a whole number from 1 as its `max_fires`.".into(),
            ),
            (
                r#"{"function": "w::e", "max_in_flight": 1.5}"#,
                "must have a whole number from 1 as its `max_in_flight`.".into(),
            ),
            (
                r#"{"function": "w::e", "error": "DOWN"}"#,
                "has an `error` that is no object.".into(),
            ),
            (
                r#"{"function": "w::e", "error": {"code": "DOWN", "time": 1}}"#,
                "has an `error` with the key `time`. The keys are: code, message, times.".into(),
            ),
            (
                r#"{"function": "w::e", "error": {"code": 7}}"#,
                "has an `error` that must have a text as its `code`.".into(),
            ),
            (
                r#"{"function": "w::e", "error": {"message": ""}}"#,
                "has an `error` that must have a text as its `message`.".into(),
            ),
            (
                r#"{"function": "w::e", "error": {"times": 0}}"#,
                "has an `error` that must have a whole number from 1 as its `times`.".into(),
            ),
            (r#"{"function": "w::e", "refused": "GONE"}"#, code.into()),
            (r#"{"function": "w::e", "refused": {}}"#, code.into()),
            (
                r#"{"function": "w::e", "refused": {"code": " "}}"#,
                code.into(),
            ),
            (
                r#"{"function": "w::e", "refused": {"code": "GONE", "message": "no"}}"#,
                code.into(),
            ),
            (
                r#"{"function": "w::e", "refused": {"code": "GONE"}, "error": {}}"#,
                "has `refused` and `error`. A refused observer gets no event.".into(),
            ),
        ] {
            let list = json(&format!(r#"[{{"function": "w::a"}}, {entry}]"#));
            let refused = observers_of(Some(&list), "w").expect_err(entry);
            assert_eq!(refused.to_string(), format!("observer 2 of `w` {why}"));
        }
        let refused = observers_of(Some(&json("{}")), "w").expect_err("refused");
        assert_eq!(refused.to_string(), "the `observe` of `w` must be a list.");
    }
}
