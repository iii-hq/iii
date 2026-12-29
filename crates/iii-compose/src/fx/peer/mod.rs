// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The worker under test a second time, on an engine of its own: a type of the list `fixtures`
//! of `cases.json`, for a worker that dials another iii engine.
//!
//! ```json
//! { "config": { "adapter": { "name": "bridge", "config": { "url": "ws://main:49134" } } },
//!   "fixtures": [ { "type": "peer", "host": "main", "port": 49134,
//!                   "config": { "adapter": { "name": "fs" } } } ],
//!   "cases": [ ... ] }
//! ```
//!
//! The peer is the other end, not the thing under test: it has the build of the worker, and
//! nothing of `cases.json` or of the compose file but its own `config` and `env`. Its lines, its
//! functions, its effects, its calls and its refusals are in no result (see [`server`]).

pub mod server;

use super::fixtures::{destination_of, needs};
use super::json::{Json, Obj, py_str};
use super::live::references_in;
use super::mocks::Destination;

/// The type of the fixture.
pub const TYPE: &str = "peer";

/// The second instance of the worker under test, and where the worker dials its engine.
#[derive(Clone, Debug, PartialEq)]
pub struct Fixture {
    /// What the worker dials: the engine of the peer.
    pub destination: Destination,
    /// The configuration of the peer, with no reference: an object.
    pub config: Json,
    /// The env of the peer, over the one of the check.
    pub env: Vec<(String, String)>,
}

impl Fixture {
    /// The fixture of an object of the type [`TYPE`].
    pub(super) fn of(fixture: &Obj) -> Result<Fixture, String> {
        needs(fixture, TYPE, &["host", "port"])?;
        // A `setup`, or a wrong name for `config`: the peer would run with its defaults.
        let known = ["type", "host", "port", "config", "env"];
        if let Some(key) = fixture.keys().find(|key| !known.contains(&key.as_str())) {
            return Err(format!("a `{TYPE}` fixture has no key `{key}`."));
        }
        let object = |key: &str| match fixture.get(key) {
            None => Ok(Obj::new()),
            Some(Json::Object(object)) => Ok(object.clone()),
            Some(_) => Err(format!(
                "the `{key}` of a `{TYPE}` fixture must be an object."
            )),
        };
        let config = Json::Object(object("config")?);
        if let Some(reference) = references_in(&config).first() {
            return Err(format!(
                "the `config` of a `{TYPE}` fixture has `{}`: no `${{NAME}}` expands there. Write \
                 a value.",
                reference.value
            ));
        }
        Ok(Fixture {
            destination: destination_of(fixture, TYPE)?,
            config,
            env: object("env")?
                .iter()
                .map(|(key, value)| (key.clone(), py_str(value)))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::boundary::Boundary;
    use super::super::faults::Faults;
    use super::super::fixtures::{self, fixtures, peers_of_mocks, run_in};
    use super::super::mocks::{FunctionMocks, check_mock};
    use super::super::run::Case;
    use super::*;

    fn read(text: &str) -> Result<Vec<fixtures::Fixture>, String> {
        let list: Json = serde_json::from_str(text).expect("JSON");
        fixtures(Some(&list), &[]).map_err(|error| error.to_string())
    }

    const MAIN: &str = r#"{"type": "peer", "host": "Main", "port": "49134", "config": {"mode": "main"}, "env": {"N": 1, "ON": true, "T": "x"}}"#;

    #[test]
    fn a_peer_has_its_own_config_and_env() {
        let text = |key: &str, value: &str| (key.to_string(), value.to_string());
        let read = read(&format!(
            r#"[{MAIN}, {{"type": "peer", "host": "b", "port": 1}}]"#
        ));
        let [
            fixtures::Fixture::Peer(main),
            fixtures::Fixture::Peer(plain),
        ] = &read.expect("two")[..]
        else {
            panic!("two peers")
        };
        assert_eq!(
            main.destination,
            Destination {
                host: "main".into(),
                port: 49134
            }
        );
        assert_eq!(main.config.get("mode"), Some(&"main".into()));
        // As the `env` of the file.
        assert_eq!(
            main.env,
            [text("N", "1"), text("ON", "True"), text("T", "x")]
        );
        assert_eq!(plain.config, Json::Object(Obj::new()));
        assert!(plain.env.is_empty());
    }

    #[test]
    fn a_bad_peer_is_refused() {
        let with = |from: &str, to: &str| format!("[{}]", MAIN.replace(from, to));
        for (list, why) in [
            (with("\"host\"", "\"h\""), "a `peer` fixture has no `host`."),
            (
                with("\"49134\"", "0"),
                "the `port` of a `peer` fixture must be a port number.",
            ),
            (
                with(r#"{"mode": "main"}"#, "[]"),
                "the `config` of a `peer` fixture must be an object.",
            ),
            (
                with(r#"{"N": 1, "ON": true, "T": "x"}"#, r#"["A"]"#),
                "the `env` of a `peer` fixture must be an object.",
            ),
            (
                with("\"config\"", "\"conf\""),
                "a `peer` fixture has no key `conf`.",
            ),
            (
                with("\"main\"}", "\"${HOME}/x\"}"),
                "the `config` of a `peer` fixture has `${HOME}/x`: no `${NAME}` expands there. \
                 Write a value.",
            ),
        ] {
            let error = read(&list).expect_err("refused");
            assert_eq!(error, format!("fixture 1: {why}"), "{list}");
        }
        let two = read(&format!("[{MAIN}, {MAIN}]")).expect_err("refused");
        assert_eq!(two, "main:49134 has two fixtures. A destination has one.");
    }

    #[test]
    fn a_peer_needs_a_vm() {
        let peer = read(&format!("[{MAIN}]")).expect("a peer");
        run_in(Boundary::Vm, &peer).expect("a VM");
        let error = run_in(Boundary::Jail, &peer).expect_err("a jail");
        assert_eq!(error.code(), "FX_NO_SANDBOX");
        assert_eq!(error.to_string(), server::NO_JAIL);
    }

    /// A mock with an address is on the engine of that peer only.
    #[test]
    fn a_function_mock_is_on_one_engine() {
        let case = |mocks: &str| Case {
            name: "c".into(),
            mocks: serde_json::from_str(mocks).expect("JSON"),
            ..Case::default()
        };
        let peers = read(&format!("[{MAIN}]")).expect("a peer");
        let both = case(
            r#"[{"type": "function", "function": "a::b"},
                {"type": "function", "function": "a::c", "host": "MAIN", "port": 49134}]"#,
        );
        peers_of_mocks(std::slice::from_ref(&both), &[], &peers).expect("the peer is there");
        // The engine of the check has the first one only.
        let here = FunctionMocks::of(&both.mocks);
        assert_eq!(here.mocks.len(), 1);
        assert_eq!(here.mocks[0]["function_id"], "a::b");

        let none = peers_of_mocks(&[both], &[], &[]).expect_err("no peer");
        assert_eq!(
            none.to_string(),
            "case `c`: a `function` mock is on main:49134, and the run has no `peer` fixture with \
             this host and port."
        );
        // A call that fails or waits there is the same.
        for (keys, of) in [
            (
                r#"{"fails": [{"op": "call", "function": "a::b", "host": "main", "port": 49134,
                               "error": {"code": "X", "message": ""}}]}"#,
                "an entry of `fails`",
            ),
            (
                r#"{"during": [{"op": "call", "function": "a::b", "host": "main", "port": 49134,
                                "do": [{"wait": {"ms": 1}}]}]}"#,
                "an entry of `during`",
            ),
        ] {
            let keys: Json = serde_json::from_str(keys).expect("JSON");
            let faults = Faults::of(keys.as_obj().expect("an object"), "c").expect("faults");
            let case = Case {
                faults,
                ..case("[]")
            };
            peers_of_mocks(std::slice::from_ref(&case), &[], &peers).expect("the peer is there");
            let none = peers_of_mocks(&[case], &[], &[]).expect_err("no peer");
            assert_eq!(
                none.to_string(),
                format!(
                    "case `c`: {of} is on main:49134, and the run has no `peer` fixture with \
                     this host and port."
                )
            );
        }
        // An address of an http mock is no peer.
        let http = case(r#"[{"type": "http", "host": "api", "port": 80}]"#);
        peers_of_mocks(&[http], &[], &[]).expect("no function mock");
        for (mock, why) in [
            (
                r#"{"type": "function", "function": "a::b", "host": "main"}"#,
                "case `c`: a `function` mock on the engine of a peer has no `port`.",
            ),
            (
                r#"{"type": "function", "function": "a::b", "host": "main", "port": 0}"#,
                "case `c`: the `host` of a `function` mock must be a text, and its `port` a port \
                 number.",
            ),
        ] {
            let mock: Json = serde_json::from_str(mock).expect("JSON");
            let error = check_mock("c", &mock).expect_err("refused");
            assert_eq!(error.to_string(), why);
        }
    }
}
