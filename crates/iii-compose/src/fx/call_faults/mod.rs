// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A call of the worker that the check makes fail or wait: `"op": "call"` in the `fails` and in the
//! `during` of a case.
//!
//! ```text
//! the worker ──► relay ──► the engine of the check, which knows nothing of it
//!                  │ a call that an entry names goes no further: the worker gets the error,
//!                  │   or each of its connections closes and the engine has a new start time
//!                  │ the call is in the record of the check: the worker tried it
//!                  └ a call that waits stays here until the check did its steps. What the worker
//!                    sends after it goes on
//! ```
//!
//! The engine of a `peer` has a relay of its own when an entry names it: the same step, with the
//! calls to that engine. There, what an entry stops is a use of the address and no call.
//!
//! `restart` is what a worker sees when its engine starts again. The engine of the check goes on:
//! its record, its rules and the other workers stay.

pub mod frames;
pub mod relay;
pub mod settle;

use serde::{Deserialize, Serialize};

use super::faults::Change;
use super::json::{Json, Obj};
use super::mocks::Destination;

/// The `op` of these entries.
pub const OP: &str = "call";
/// What is wrong with a `host` or a `port`.
const PLACE: &str = "must have the `host` and the `port` of a `peer`, or none of the two.";
const KEYS: [&str; 7] = ["op", "function", "host", "port", "error", "after", "times"];
const WAIT_KEYS: [&str; 6] = ["op", "function", "host", "port", "after", "do"];

/// What the worker sees in place of the answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CallError {
    Restart { restart: Nothing },
    Answer { code: String, message: String },
}

/// `{}`
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nothing {}

/// An entry of `fails` with the op `call`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallFail {
    pub function: String,
    /// The `peer` whose engine gets the call. None: the engine of the check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<Destination>,
    pub error: CallError,
    /// How many calls go well before.
    #[serde(default)]
    pub after: u64,
    /// None: each one until the end of the case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times: Option<u64>,
}

/// An entry of `during` with the op `call`: one call waits, one time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallWait {
    pub function: String,
    /// As [`CallFail::peer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<Destination>,
    /// How many calls go on before.
    #[serde(default)]
    pub after: u64,
    #[serde(rename = "do")]
    pub steps: Vec<Change>,
}

/// The `function` of an entry that has only `keys`.
fn function_of(entry: &Obj, keys: &[&str]) -> Result<String, String> {
    if let Some(key) = entry.keys().find(|key| !keys.contains(&key.as_str())) {
        return Err(format!(
            "has the key `{key}`. The keys of the op `{OP}` are: {}.",
            keys.join(", ")
        ));
    }
    let function = entry.get("function").and_then(Json::as_str);
    let function = function.filter(|id| !id.trim().is_empty());
    let function = function.ok_or("must have a function id as its `function`.")?;
    Ok(function.to_string())
}

/// The peer whose engine gets the call. As in a `function` mock.
fn peer_of(entry: &Obj) -> Result<Option<Destination>, String> {
    if entry.get("host").is_none() && entry.get("port").is_none() {
        return Ok(None);
    }
    let peer = Destination::of(entry).filter(|at| !at.host.is_empty() && at.port > 0);
    peer.map(Some).ok_or_else(|| PLACE.into())
}

/// The entry did not happen, for the author. `why`: what is missing then.
fn missing(function: &str, peer: Option<&Destination>, why: &str) -> String {
    let (at, look) = match peer {
        Some(at) => (
            format!(" on {at}"),
            "its `function`, its `host`, its `port` and its `after`",
        ),
        None => (
            String::new(),
            "its `function` and its `after`. A call to the engine of a `peer` needs the `host` and \
             the `port` of the peer",
        ),
    };
    format!("the {OP} of {function}{at} did not happen, so nothing {why}. Look at {look}")
}

fn count(entry: &Obj, key: &str, least: u64) -> Result<Option<u64>, String> {
    let Some(given) = entry.get(key) else {
        return Ok(None);
    };
    let number = given.as_i64().and_then(|n| u64::try_from(n).ok());
    let number = number.filter(|n| *n >= least);
    let why = || format!("must have a whole number from {least} as its `{key}`.");
    number.map(Some).ok_or_else(why)
}

impl CallWait {
    /// As [`CallFail::of`], after "an entry of `during` ". `steps`: its `do`.
    pub fn of(entry: &Obj, steps: Vec<Change>) -> Result<CallWait, String> {
        Ok(CallWait {
            function: function_of(entry, &WAIT_KEYS)?,
            peer: peer_of(entry)?,
            after: count(entry, "after", 0)?.unwrap_or_default(),
            steps,
        })
    }

    /// The entry did not happen, for the author.
    pub fn missing(&self) -> String {
        missing(&self.function, self.peer.as_ref(), "waited")
    }
}

impl CallFail {
    /// The worker gets an error in place of the answer.
    pub fn is_error(&self) -> bool {
        matches!(self.error, CallError::Answer { .. })
    }

    /// The entry, or what is wrong with it: a text that goes on after "an entry of `fails` ".
    pub fn of(entry: &Obj) -> Result<CallFail, String> {
        let function = function_of(entry, &KEYS)?;
        let error = error_of(entry.get("error")).ok_or(
            "must have as its `error` an object with a `code` and a `message`, or \
             `{ \"restart\": {} }`.",
        )?;
        let peer = peer_of(entry)?;
        if peer.is_some() && matches!(error, CallError::Restart { .. }) {
            return Err(
                "has a `restart` and a `host`: only the engine of the check can start again."
                    .into(),
            );
        }
        Ok(CallFail {
            function,
            peer,
            error,
            after: count(entry, "after", 0)?.unwrap_or_default(),
            times: count(entry, "times", 1)?,
        })
    }

    pub fn is_restart(&self) -> bool {
        matches!(self.error, CallError::Restart { .. })
    }

    /// The entry did not happen, for the author.
    pub fn missing(&self) -> String {
        missing(&self.function, self.peer.as_ref(), "failed")
    }

    /// Whether the call number `n` of its function fails, from 0.
    fn stops(&self, n: u64) -> bool {
        n >= self.after && self.times.is_none_or(|times| n - self.after < times)
    }

    /// The calls of its function until the last one that fails. None: there is no last one.
    fn until(&self) -> Option<u64> {
        self.times.map(|times| self.after.saturating_add(times))
    }
}

fn error_of(given: Option<&Json>) -> Option<CallError> {
    let error = given?.as_obj()?;
    let text = |key: &str| error.get(key).and_then(Json::as_str).map(String::from);
    match (error.len(), error.get("restart")) {
        (1, Some(restart)) if restart.as_obj()?.is_empty() => Some(CallError::Restart {
            restart: Nothing {},
        }),
        (2, None) => Some(CallError::Answer {
            code: text("code").filter(|code| !code.trim().is_empty())?,
            message: text("message")?,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str) -> Result<CallFail, String> {
        CallFail::of(&serde_json::from_str(text).expect("JSON"))
    }

    #[test]
    fn an_entry_names_the_call_and_its_error() {
        let restart = of(
            r#"{"op": "call", "function": "shop::job", "error": {"restart": {}},
                             "after": 1, "times": 4}"#,
        )
        .expect("a restart");
        assert!(restart.is_restart());
        let failed: Vec<u64> = (0..9).filter(|n| restart.stops(*n)).collect();
        assert_eq!(failed, [1, 2, 3, 4]);
        assert_eq!(restart.until(), Some(5));

        let answer = of(r#"{"op": "call", "function": "engine::functions::info",
                            "error": {"code": "TIMEOUT", "message": "no answer"}}"#)
        .expect("an error");
        assert!(!answer.is_restart() && answer.stops(0) && answer.stops(1_000));
        assert_eq!(answer.until(), None);
        for entry in [restart, answer] {
            let text = serde_json::to_string(&entry).expect("JSON");
            assert_eq!(serde_json::from_str::<CallFail>(&text).expect(&text), entry);
        }
    }

    /// With an address, the call is one to the engine of that peer.
    #[test]
    fn an_entry_can_name_a_peer() {
        let main = Destination {
            host: "main".into(),
            port: 49134,
        };
        let fails = of(
            r#"{"op": "call", "function": "a::b", "host": "Main", "port": "49134",
                             "error": {"code": "X", "message": ""}}"#,
        )
        .expect("an error");
        assert_eq!(fails.peer, Some(main.clone()));
        assert_eq!(
            fails.missing(),
            "the call of a::b on main:49134 did not happen, so nothing failed. Look at its \
             `function`, its `host`, its `port` and its `after`"
        );
        let text = serde_json::to_string(&fails).expect("JSON");
        assert_eq!(serde_json::from_str::<CallFail>(&text).expect(&text), fails);

        let wait = |text: &str| {
            let entry = serde_json::from_str(text).expect("JSON");
            CallWait::of(&entry, Vec::new())
        };
        let there = r#"{"op": "call", "function": "a::b", "host": "main", "port": 49134}"#;
        let there = wait(there).expect("a wait");
        assert_eq!(there.peer, Some(main));
        let here = wait(r#"{"op": "call", "function": "a::b"}"#).expect("a wait");
        assert_eq!(here.peer, None);
        assert_eq!(
            here.missing(),
            "the call of a::b did not happen, so nothing waited. Look at its `function` and its \
             `after`. A call to the engine of a `peer` needs the `host` and the `port` of the peer"
        );
        let error = wait(r#"{"op": "call", "function": "a::b", "port": 1}"#);
        assert_eq!(error.expect_err("no host"), PLACE);
    }

    #[test]
    fn a_bad_entry_is_refused() {
        let error = "must have as its `error` an object with a `code` and a `message`, or \
                     `{ \"restart\": {} }`.";
        for (entry, why) in [
            (
                r#"{"op": "call", "path": "/work/a"}"#,
                "has the key `path`. The keys of the op `call` are: op, function, host, port, \
                 error, after, times.",
            ),
            (
                r#"{"op": "call", "error": {"restart": {}}}"#,
                "must have a function id as its `function`.",
            ),
            (r#"{"op": "call", "function": "a::b"}"#, error),
            (
                r#"{"op": "call", "function": "a::b", "error": "EIO"}"#,
                error,
            ),
            (
                r#"{"op": "call", "function": "a::b", "error": {"restart": true}}"#,
                error,
            ),
            (
                r#"{"op": "call", "function": "a::b", "error": {"code": "X"}}"#,
                error,
            ),
            (
                r#"{"op": "call", "function": "a::b",
                    "error": {"code": "X", "message": "", "restart": {}}}"#,
                error,
            ),
            (
                r#"{"op": "call", "function": "a::b", "error": {"restart": {}}, "times": 0}"#,
                "must have a whole number from 1 as its `times`.",
            ),
            (
                r#"{"op": "call", "function": "a::b", "error": {"restart": {}}, "after": -1}"#,
                "must have a whole number from 0 as its `after`.",
            ),
            (
                r#"{"op": "call", "function": "a::b", "host": "main",
                    "error": {"code": "X", "message": ""}}"#,
                PLACE,
            ),
            (
                r#"{"op": "call", "function": "a::b", "host": "main", "port": 0,
                    "error": {"code": "X", "message": ""}}"#,
                PLACE,
            ),
            (
                r#"{"op": "call", "function": "a::b", "host": "main", "port": 1,
                    "error": {"restart": {}}}"#,
                "has a `restart` and a `host`: only the engine of the check can start again.",
            ),
        ] {
            assert_eq!(of(entry).expect_err(entry), why);
        }
    }
}
