// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A replay fixture of `tests/fx`: its files, and the plan of its run.

#![allow(dead_code)]

use std::path::PathBuf;

use iii_compose::fx::json::{Json, Obj};
use iii_compose::fx::places::Given;
use iii_compose::fx::run::{Observed, Plan, Read};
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
