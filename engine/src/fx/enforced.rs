// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the Enforced grade.
//!
//! A function is Enforced while it is Confirmed, its ceiling does not cap it, and
//! the connection that registered it has a live seal now. The seal state comes
//! only from the engine's own seal evidence ([`SealRegistry::live_seal`]); this
//! module reads it as one bit. The boundary of the seal (`vm` or `jail`), its run
//! and its package never reach the policy, so the same tier and call get the same
//! decision on every boundary.

use iii_fx_policy::{EarnedGrade, run_grade};
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use super::Grade;
use super::seal::SealRegistry;

/// Whether the connection `owner` has a live seal now. The one reader of
/// [`super::seal::LiveSeal`] for grades: everything but the bit is dropped here.
pub(crate) fn sealed_now(seals: &SealRegistry, owner: Uuid) -> bool {
    seals.live_seal(owner).is_some()
}

/// [`sealed_now`] for a graph owner, which is a connection id in text.
pub(crate) fn owner_sealed_now(seals: &SealRegistry, owner: &str) -> bool {
    Uuid::parse_str(owner).is_ok_and(|owner| sealed_now(seals, owner))
}

/// The grade the engine shows for a function (`engine::functions::info`).
/// Output only: no input of the engine parses it, so nobody can send `enforced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ShownGrade {
    /// The check could not read the function.
    Unknown,
    /// The author of the worker says so. Nobody that the user trusts checked it.
    SelfDeclared,
    /// The check read every effect of the function in its code.
    Declared,
    /// Declared, and a test ran every line of the function.
    Confirmed,
    /// Confirmed, from a trusted package, and its worker runs under a live seal now.
    Enforced,
}

impl From<EarnedGrade> for ShownGrade {
    fn from(grade: EarnedGrade) -> Self {
        match grade {
            EarnedGrade::Unknown => Self::Unknown,
            EarnedGrade::SelfDeclared => Self::SelfDeclared,
            EarnedGrade::Declared => Self::Declared,
            EarnedGrade::Confirmed => Self::Confirmed,
            EarnedGrade::Enforced => Self::Enforced,
        }
    }
}

/// The grade that counts for one function: the file grade under the ceiling, and
/// `enforced` under a live seal. The same rule as the graph (`run_grade`).
pub(crate) fn shown_grade(entry: Grade, ceiling: Option<Grade>, sealed: bool) -> ShownGrade {
    let ceiling = ceiling.map_or(EarnedGrade::Confirmed, Into::into);
    run_grade(entry.into(), ceiling, sealed).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_grade_follows_the_graph_rule() {
        assert_eq!(
            shown_grade(Grade::Confirmed, None, true),
            ShownGrade::Enforced
        );
        assert_eq!(
            shown_grade(Grade::Confirmed, Some(Grade::Confirmed), true),
            ShownGrade::Enforced
        );
        assert_eq!(
            shown_grade(Grade::Confirmed, Some(Grade::SelfDeclared), true),
            ShownGrade::SelfDeclared
        );
        assert_eq!(
            shown_grade(Grade::Declared, None, true),
            ShownGrade::Declared
        );
        assert_eq!(
            shown_grade(Grade::Confirmed, None, false),
            ShownGrade::Confirmed
        );
        assert_eq!(
            shown_grade(Grade::Confirmed, Some(Grade::Unknown), true),
            ShownGrade::Unknown
        );
        assert_eq!(
            serde_json::to_value(ShownGrade::Enforced).unwrap(),
            "enforced"
        );
    }

    #[test]
    fn a_connection_without_a_binding_is_not_sealed() {
        let seals = SealRegistry::default();
        assert!(!sealed_now(&seals, Uuid::new_v4()));
        assert!(!owner_sealed_now(&seals, "not-a-uuid"));
    }
}
