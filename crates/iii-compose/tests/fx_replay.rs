// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check` over recorded runs of the demo: the list and the interface of
//! each worker must be the bytes that the demo wrote. See `tests/fx/README.md`.

use std::path::PathBuf;

use iii_compose::fx::json::{Json, Obj, to_json};
use iii_compose::fx::places::Given;
use iii_compose::fx::run::{Observed, Plan, Read, Replay, check};
use iii_fx_scan::Scan;
use indexmap::IndexMap;
use serde::Deserialize;

/// The other path:// workers of the run, and the interfaces of the dependencies.
#[derive(Deserialize)]
struct ProjectFile {
    interfaces: IndexMap<String, Obj>,
    workers: IndexMap<String, WorkerFile>,
}

#[derive(Deserialize)]
struct WorkerFile {
    env: Json,
    config: Json,
    scan: Scan,
}

/// The errors and warnings of `build_list`, and each type with its place resolved.
#[derive(Deserialize)]
struct CheckFile {
    /// None for a worker with no source.
    #[serde(default)]
    resolved: Vec<Resolved>,
    errors: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Deserialize, PartialEq, Debug)]
struct Resolved {
    effect: Option<Obj>,
    why: String,
}

struct Fixture {
    folder: PathBuf,
}

impl Fixture {
    fn new(worker: &str) -> Self {
        Fixture {
            folder: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fx")
                .join(worker),
        }
    }

    fn text(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.folder.join(file)).ok()
    }

    fn json<T: for<'de> Deserialize<'de>>(&self, file: &str) -> T {
        let text = self
            .text(file)
            .unwrap_or_else(|| panic!("{file} is not in the fixture"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"))
    }

    fn plan(&self, observed: &Observed) -> Plan {
        let project: ProjectFile = self.json("project.json");
        let mut read: Vec<Read> = project
            .workers
            .into_iter()
            .map(|(name, worker)| Read {
                name,
                scan: worker.scan,
                compose: Given {
                    env: worker.env,
                    config: worker.config,
                },
                test: Given::default(),
            })
            .collect();
        if let Some(text) = self.text("scan.json") {
            read.push(Read {
                name: observed.worker.clone(),
                scan: serde_json::from_str(&text).expect("scan.json"),
                compose: observed.compose.clone(),
                test: observed.test.clone(),
            });
        }
        let mut plan = Plan::new(
            &observed.worker,
            observed.tool,
            observed.cases.clone(),
            &read,
            &project.interfaces,
        );
        plan.source = observed.source.clone();
        plan.problems = observed.client_problems.clone();
        plan
    }
}

fn replay(worker: &str) {
    let fixture = Fixture::new(worker);
    let observed: Observed = fixture.json("observed.json");
    let wanted: CheckFile = fixture.json("check.json");
    let plan = fixture.plan(&observed);
    assert_eq!(
        plan.has_source(),
        observed.has_source,
        "{worker}: has source"
    );

    // The places, before the run.
    let resolved: Vec<Resolved> = plan
        .types
        .iter()
        .map(|t| Resolved {
            effect: t.effect.clone(),
            why: t.why.clone(),
        })
        .collect();
    assert_eq!(resolved, wanted.resolved, "{worker}: the resolved types");

    let mut driver = Replay::new(observed.clone());
    let checked = futures::executor::block_on(check(&plan, &mut driver)).expect("the replay");
    assert_eq!(driver.left(), 0, "{worker}: steps that no call asked for");

    // `build_list` adds the client problems and the refusal after the dump.
    let mut errors = wanted.errors.clone();
    errors.extend(observed.client_problems.iter().cloned());
    assert_eq!(checked.errors, errors, "{worker}: errors");
    assert_eq!(checked.warnings, wanted.warnings, "{worker}: warnings");

    let list = fixture.text("effects.json").expect("effects.json");
    assert_eq!(checked.list_text(), list, "{worker}: effects.json");
    // The list of the file, parsed and written again, is the same text.
    let parsed: Json = serde_json::from_str(&list).expect("effects.json");
    assert_eq!(
        to_json(&parsed) + "\n",
        list,
        "{worker}: to_json of effects.json"
    );

    let interface = fixture.text("interface.json").expect("interface.json");
    assert_eq!(
        checked.interface_text().as_deref(),
        Some(interface.as_str()),
        "{worker}: interface.json"
    );
}

#[test]
fn orders_typescript_with_mocks_and_observers() {
    replay("orders");
}

#[test]
fn notes_rust() {
    replay("notes");
}

#[test]
fn stock_go() {
    replay("stock");
}

#[test]
fn audit_python() {
    replay("audit");
}

#[test]
fn http_package_with_no_source() {
    replay("http");
}

#[test]
fn state_rust_golden() {
    replay("state");
}

/// A step of another run is an error of the replay, not a wrong list.
#[test]
fn the_replay_refuses_a_step_of_another_run() {
    let fixture = Fixture::new("orders");
    let mut observed: Observed = fixture.json("observed.json");
    let plan = fixture.plan(&observed);
    observed.runs.swap(0, 1);
    let mut driver = Replay::new(observed);
    let error =
        futures::executor::block_on(check(&plan, &mut driver)).expect_err("a step of another run");
    assert!(
        error.to_string().starts_with("the replay: the step 0 is"),
        "{error}"
    );
}
