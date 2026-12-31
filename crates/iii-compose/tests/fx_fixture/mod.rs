// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A replay fixture of `tests/fx`: its files, and the plan of its run.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use iii_compose::fx::json::{Json, Obj};
use iii_compose::fx::list::Checked;
use iii_compose::fx::places::Given;
use iii_compose::fx::run::{
    Case, Observed, Plan, Read, Recorded, Replay, RunError, by_function, conclude, one_run,
};
use iii_fx_scan::Scan;
use indexmap::IndexMap;
use serde::Deserialize;

/// The other path:// workers of the run, and the interfaces of the dependencies.
#[derive(Deserialize)]
pub struct ProjectFile {
    interfaces: IndexMap<String, Obj>,
    workers: IndexMap<String, WorkerFile>,
}

#[derive(Deserialize)]
pub struct WorkerFile {
    env: Json,
    config: Json,
    scan: Scan,
}

/// The errors and warnings of `build_list`, and each type with its place resolved.
#[derive(Deserialize)]
pub struct CheckFile {
    /// None for a worker with no source.
    #[serde(default)]
    pub resolved: Vec<Resolved>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Deserialize, PartialEq, Debug)]
pub struct Resolved {
    pub effect: Option<Obj>,
    pub why: String,
}

pub struct Fixture {
    pub folder: PathBuf,
}

impl Fixture {
    pub fn new(worker: &str) -> Self {
        Fixture {
            folder: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fx")
                .join(worker),
        }
    }

    pub fn text(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.folder.join(file)).ok()
    }

    pub fn json<T: for<'de> Deserialize<'de>>(&self, file: &str) -> T {
        let text = self
            .text(file)
            .unwrap_or_else(|| panic!("{file} is not in the fixture"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"))
    }

    pub fn plan(&self, observed: &Observed) -> Plan {
        let scan = self
            .text("scan.json")
            .map(|text| serde_json::from_str(&text).expect("scan.json"));
        self.plan_with(observed, scan)
    }

    /// The `interface.json` of each dependency of the target.
    pub fn interfaces(&self) -> IndexMap<String, Obj> {
        self.json::<ProjectFile>("project.json").interfaces
    }

    /// The plan of the run with `scan` as the scan of the target.
    pub fn plan_with(&self, observed: &Observed, scan: Option<Scan>) -> Plan {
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
                no_code: Default::default(),
            })
            .collect();
        if let Some(scan) = scan {
            read.push(Read {
                name: observed.worker.clone(),
                scan,
                compose: observed.compose.clone(),
                test: observed.test.clone(),
                no_code: Default::default(),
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
        plan.build = observed.build.clone();
        plan
    }
}

/// The runs that the check makes of a recorded one. With a case that breaks something there are two:
/// without that, and as it is written, until the last such case.
pub fn runs_of(plan: Plan, observed: Observed) -> Vec<(Plan, Observed)> {
    let order: Vec<&Case> = by_function(&plan.cases).into_values().flatten().collect();
    let Some(last) = order.iter().rposition(|case| case.breaks()) else {
        return vec![(plan, observed)];
    };
    let written: Vec<Case> = order[..=last].iter().map(|case| (*case).clone()).collect();
    // The step of a case as the file has it: with its mocks, when it has some.
    let step_in = |cases: &[Case], run: &Recorded| {
        let mut cases = cases.iter();
        cases.any(|case| {
            (&case.function, &case.name) == (&run.function, &run.case)
                && run.with_mocks != case.mocks.is_empty()
        })
    };
    let errors = plan.cases.iter().filter(|case| case.has_error_answer());
    let errors: Vec<Case> = errors.cloned().collect();
    let with = |keeps: &dyn Fn(&Recorded) -> bool| {
        let mut observed = observed.clone();
        observed.runs.retain(keeps);
        count_again(&mut observed);
        observed
    };
    let clean = Plan {
        cases: plan.cases.iter().map(Case::clean).collect(),
        ..plan.clone()
    };
    let of_clean = with(&|run| !step_in(&errors, run));
    let of_written = with(&|run| step_in(&written, run));
    let written = Plan {
        cases: written,
        written: true,
        ..plan
    };
    vec![(clean, of_clean), (written, of_written)]
}

/// The totals of a run that has only some of the recorded steps: a line of another one did not run.
fn count_again(observed: &mut Observed) {
    let start = observed.start.step.snapshot.as_ref();
    let Some(at_start) = start.map(|snapshot| snapshot.total.clone()) else {
        return;
    };
    let mut ran: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let steps = observed.runs.iter_mut();
    for snapshot in steps.filter_map(|run| run.step.snapshot.as_mut()) {
        for (file, lines) in &snapshot.last {
            ran.entry(file.clone()).or_default().extend(lines);
        }
        for (file, total) in &mut snapshot.total {
            let Some(at_start) = at_start.get(file).filter(|_| !total.unknown()) else {
                continue;
            };
            let did_run = |line: u32| ran.get(file).is_some_and(|lines| lines.contains(&line));
            let not_run = at_start.not_run.iter().filter(|(line, _)| !did_run(*line));
            total.not_run = not_run.cloned().collect();
            let not_run: BTreeSet<u32> = total.not_run.iter().map(|(line, _)| *line).collect();
            total.partly.retain(|(line, _)| !not_run.contains(line));
            total.ran = total.lines - (total.partly.len() + total.not_run.len()) as u32;
        }
    }
}

/// The check of these runs. Each step of each one was asked for.
pub async fn check_all(runs: Vec<(Plan, Observed)>) -> Result<Checked, RunError> {
    let (mut each, mut last) = (Vec::new(), None);
    for (plan, observed) in runs {
        let mut driver = Replay::new(observed);
        each.push(one_run(&plan, &mut driver).await?);
        assert_eq!(driver.left(), 0, "steps that no call asked for");
        last = Some(driver);
    }
    conclude(each, &mut last.expect("a run")).await
}

/// The check of a recorded run.
pub async fn check_recorded(plan: &Plan, observed: Observed) -> Result<Checked, RunError> {
    check_all(runs_of(plan.clone(), observed)).await
}
