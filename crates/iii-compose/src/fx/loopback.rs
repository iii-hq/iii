// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `"loopback": true` of a run of `cases.json`: the loopback interface of the VM of the worker is
//! up, for a worker that connects to itself (an SSH tunnel, a proxy).
//!
//! ```text
//! no key    lo is down: each connection to a loopback address leaves the VM, and is an effect
//! loopback  lo is up:   one to a process of the worker is no effect
//!                       one that nobody takes is an effect: `faults/lo.rs` sees it
//! ```

use std::net::IpAddr;

use super::boundary::Boundary;
use super::error::FxError;
use super::json::Json;
use super::mocks::Destination;
use super::target::Cases;

/// The `loopback` of a run, with the destinations of its mocks and fixtures.
pub fn loopback_of<'a>(
    given: Option<&Json>,
    mut destinations: impl Iterator<Item = &'a Destination>,
) -> Result<bool, String> {
    match given {
        None | Some(Json::Bool(false)) => return Ok(false),
        Some(Json::Bool(true)) => {}
        Some(_) => return Err("`loopback` must be true or false.".into()),
    }
    match destinations.find(|at| is_loopback(&at.host)) {
        Some(Destination { host, port }) => Err(format!(
            "the mock or the fixture of {host}:{port} gets no connection in a run with `loopback`: \
             it does not leave the VM. Put the case in a run without `loopback`."
        )),
        None => Ok(true),
    }
}

fn is_loopback(host: &str) -> bool {
    let ip: Result<IpAddr, _> = host.trim_matches(['[', ']']).parse();
    host == "localhost"
        || ip.is_ok_and(|ip| ip.to_canonical().is_loopback() || ip.to_canonical().is_unspecified())
}

/// An error when `boundary` cannot run each run of the file: before the check builds anything.
pub fn run_in(boundary: Boundary, cases: &Cases) -> Result<(), FxError> {
    if boundary == Boundary::Jail && cases.each_run().any(|run| run.loopback) {
        return Err(FxError::NoSandbox(
            "`loopback` in cases.json needs a VM: the check cannot see the connections on the \
             loopback interface of a jail. Run it on a host with KVM, with `sandbox=vm`."
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::target::cases_of;

    fn read(text: &str) -> Result<Cases, String> {
        let file = serde_json::from_str(text).expect("JSON");
        cases_of(&file, "w").map_err(|error| error.to_string())
    }

    #[test]
    fn a_run_says_if_its_loopback_is_up() {
        let text = r#"{"cases": [], "runs": [
            {"name": "a", "loopback": true, "cases": []}, {"name": "b", "loopback": false, "cases": []}]}"#;
        let cases = read(text).expect("the runs");
        let ups: Vec<bool> = cases.each_run().map(|run| run.loopback).collect();
        assert_eq!(ups, [false, true, false]);
        // Each run of a check has the same boundary.
        run_in(Boundary::Vm, &cases).expect("a VM");
        let why = run_in(Boundary::Jail, &cases).expect_err("a jail");
        assert!(
            why.to_string()
                .contains("`loopback` in cases.json needs a VM")
        );
        let without = read(r#"{"cases": []}"#).expect("no key");
        run_in(Boundary::Jail, &without).expect("no key");

        let why = read(r#"{"cases": [], "loopback": "yes"}"#).expect_err("a text");
        assert!(why.contains("`loopback` must be true or false."), "{why}");
    }

    #[test]
    fn a_mock_or_a_fixture_on_the_loopback_is_an_error() {
        let run = |host: &str, up: bool| {
            read(&format!(
                r#"{{"loopback": {up}, "cases": [{{"function": "w::f", "mocks": [
                    {{"type": "http", "host": "{host}", "port": 80, "response": {{"status": 200}}}}]}}]}}"#
            ))
        };
        for host in [
            "localhost",
            "LocalHost",
            "127.0.0.1",
            "127.9.0.1",
            "::1",
            "0.0.0.0",
        ] {
            let why = run(host, true).expect_err(host);
            assert!(
                why.contains(":80 gets no connection in a run with `loopback`"),
                "{why}"
            );
            run(host, false).expect(host);
        }
        run("api.example", true).expect("a host outside");

        let peer = r#"{"loopback": true, "cases": [], "fixtures": [
            {"type": "peer", "host": "127.0.0.1", "port": 49134}]}"#;
        let why = read(peer).expect_err("a fixture");
        assert!(why.contains("the fixture of 127.0.0.1:49134"), "{why}");
    }
}
