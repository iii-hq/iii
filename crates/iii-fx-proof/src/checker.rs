// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! The checkers: programs of others that decide whether a proof is right.
//!
//! Each one is a kernel for Lean that was written apart from Lean and from the other ones:
//!
//! - `con-ron` (Rust) and `con-leche` (Lean) come with Lean. A machine-checked proof says that
//!   they never accept a proof of `False`.
//! - `nanoda_bin` (Rust) is by Chris Bailey.
//!
//! A proof counts when two of them accept it, so a mistake in one of them is not enough.

use std::path::{Path, PathBuf};

/// A checker that is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checker {
    pub kind: &'static str,
    pub program: PathBuf,
}

/// What one checker says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Accepted,
    /// The proof is wrong, or the checker does not know a part of it.
    Refused(String),
}

/// The first two that are there check: they share no code, and they are the fastest.
const KINDS: [&str; 3] = ["con-ron", "nanoda_bin", "con-leche"];

/// The most workers that `con-ron` gets. Each one reserves 1 GiB of address space for its stack.
pub const WORKERS: usize = 4;

impl Checker {
    /// The checkers in the first folder that has them, in the order that they are used in.
    pub fn installed(folders: &[PathBuf]) -> Vec<Self> {
        KINDS
            .into_iter()
            .filter_map(|kind| {
                let mut programs = folders.iter().map(|folder| folder.join(kind));
                let program = programs.find(|program| program.is_file())?;
                Some(Self { kind, program })
            })
            .collect()
    }

    /// The arguments to check `proof`. A checker that reads a settings file finds it in
    /// `folder`, which nobody else writes to.
    pub fn arguments(&self, proof: &Path, folder: &Path) -> std::io::Result<Vec<PathBuf>> {
        if self.kind != "nanoda_bin" {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            let workers = format!("--jobs={}", cores.min(WORKERS));
            return Ok(vec![workers.into(), proof.to_owned()]);
        }
        let settings = folder.join("nanoda.json");
        let axioms = crate::AXIOMS.map(|(name, _)| name);
        let text = serde_json::json!({
            "export_file_path": proof,
            "permitted_axioms": axioms,
            "unpermitted_axiom_hard_error": true,
            "nat_extension": true,
            "string_extension": true,
            "num_threads": 1,
        });
        std::fs::write(&settings, text.to_string())?;
        Ok(vec![settings])
    }

    /// Reads how it ended. Its words count too: a checker that ended well and did not say how
    /// many declarations it accepted could have read less than all of them.
    pub fn verdict(&self, ended_well: bool, output: &str, declarations: usize) -> Verdict {
        let said = output.lines().rev().find(|line| !line.trim().is_empty());
        let accepted = match self.kind {
            "nanoda_bin" => ended_well,
            _ => {
                let all = format!("accepted {declarations} declarations");
                ended_well && said.is_some_and(|said| said.contains(&all))
            }
        };
        match accepted {
            true => Verdict::Accepted,
            false => Verdict::Refused(said.unwrap_or("it did not say why").trim().to_owned()),
        }
    }
}
