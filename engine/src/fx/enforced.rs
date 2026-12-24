// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the Enforced grade of functions whose worker runs sealed.
//!
//! A function is Enforced while it is Confirmed, its ceiling does not cap it, and
//! the connection that registered it has a live seal now. The seal state comes
//! only from the engine's own seal evidence ([`SealRegistry::live_seal`]); this
//! module reads it as one bit. The boundary of the seal (`vm` or `jail`), its run
//! and its package never reach the policy, so the same tier and call get the same
//! decision on every boundary. A breach sets the ceiling to Unknown.

use iii_fx_policy::{EarnedGrade, Evidence, run_grade};
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use super::{Grade, seal::SealRegistry};
use crate::{engine::Engine, worker_connections::WorkerConnectionRegistry};

/// Whether the connection `owner` has a live seal now: [`Engine::live_seal`] as one bit.
pub(crate) fn sealed_now(seals: &SealRegistry, owner: Uuid) -> bool {
    seals.live_seal(owner).is_some()
}

/// [`Engine::fx_breached`] for a reader that holds the registries, not the engine.
pub(crate) fn breached_now(
    seals: &SealRegistry,
    workers: &WorkerConnectionRegistry,
    owner: &Uuid,
) -> bool {
    workers
        .fx_worker_of(owner)
        .is_some_and(|(namespace, worker)| seals.is_breached(&namespace, &worker))
}

/// [`Engine::effective_ceiling`] for a reader that holds the registries, not the engine.
pub(crate) fn ceiling_now(
    seals: &SealRegistry,
    workers: &WorkerConnectionRegistry,
    owner: &Uuid,
) -> EarnedGrade {
    if breached_now(seals, workers, owner) {
        return EarnedGrade::Unknown;
    }
    workers
        .fx_ceiling(owner)
        .map_or(EarnedGrade::Confirmed, Into::into)
}

/// The grade the engine shows for a function (`engine::functions::info`).
/// Output only: no input of the engine parses it, so nobody can send `enforced` or `proven`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ShownGrade {
    /// The check could not read the function, or its worker has a recorded breach.
    Unknown,
    /// The author of the worker says so. Nobody that the user trusts checked it.
    SelfDeclared,
    /// The check read every effect of the function in its code.
    Declared,
    /// Declared, and a test ran every line of the function.
    Confirmed,
    /// Confirmed, from a trusted package, and its worker runs under a live seal now.
    Enforced,
    /// Under a live seal, and two checkers accepted a proof about the program that runs: no
    /// execution has an effect that the function does not state (`proof`).
    Proven,
}

impl From<EarnedGrade> for ShownGrade {
    fn from(grade: EarnedGrade) -> Self {
        match grade {
            EarnedGrade::Unknown => Self::Unknown,
            EarnedGrade::SelfDeclared => Self::SelfDeclared,
            EarnedGrade::Declared => Self::Declared,
            EarnedGrade::Confirmed => Self::Confirmed,
            EarnedGrade::Enforced => Self::Enforced,
            EarnedGrade::Proven => Self::Proven,
        }
    }
}

/// The grade that counts for one function: the file grade under the ceiling, and
/// more under live evidence. The same rule as the graph (`run_grade`).
pub(crate) fn shown_grade(entry: Grade, ceiling: EarnedGrade, evidence: Evidence) -> ShownGrade {
    run_grade(entry.into(), ceiling, evidence).into()
}

impl Engine {
    /// Called after every change of live seal or breach state of the connections `owners`
    /// in `namespace`: arm, ready, revoke, lease loss, resume, control loss, bind while live,
    /// unbind, breach and clear, and a new worker name of a connection (a breach is
    /// recorded by name). Called outside the seal registry lock.
    ///
    /// Reads the live seal and the effective ceiling of each owner again, then the
    /// observers of `namespace`: a lost seal or a breach lowers the grade at once.
    pub(crate) fn sync_fx_seal(&self, namespace: &str, owners: &[Uuid]) {
        self.fx_sync_owners(namespace, owners);
    }

    /// The grade that `engine::functions::info` shows for `function`. `None` without effects,
    /// or when another handler, or none, holds its id now: the owner of the id says nothing of
    /// this handler then.
    pub(crate) fn fx_info_grade(
        &self,
        namespace: &str,
        function_id: &str,
        function: &crate::function::Function,
    ) -> Option<ShownGrade> {
        let effects = function.effects.as_deref()?;
        // The graph's grade when it holds the function: the one every tier counts.
        if let Some(grade) = self.fx_run_grade(namespace, function_id, &function.handler) {
            return Some(grade.into());
        }
        let host = self.current_handler_owner(namespace, function_id, &function.handler)?;
        let ceiling = host.map_or(EarnedGrade::Confirmed, |host| self.effective_ceiling(&host));
        // No graph node ties this handler to the owner: no live evidence (the owner may run
        // a replacement of it).
        Some(shown_grade(effects.grade, ceiling, Evidence::NONE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_grade_follows_the_graph_rule() {
        use EarnedGrade::{Confirmed, SelfDeclared, Unknown};
        assert_eq!(
            shown_grade(Grade::Confirmed, Confirmed, Evidence::SEALED),
            ShownGrade::Enforced
        );
        assert_eq!(
            shown_grade(Grade::Confirmed, SelfDeclared, Evidence::SEALED),
            ShownGrade::SelfDeclared
        );
        assert_eq!(
            shown_grade(Grade::Declared, Confirmed, Evidence::SEALED),
            ShownGrade::Declared
        );
        assert_eq!(
            shown_grade(Grade::Confirmed, Confirmed, Evidence::NONE),
            ShownGrade::Confirmed
        );
        // A breach: the ceiling is Unknown, sealed or not.
        assert_eq!(
            shown_grade(Grade::Confirmed, Unknown, Evidence::SEALED),
            ShownGrade::Unknown
        );
        assert_eq!(
            serde_json::to_value(ShownGrade::Enforced).unwrap(),
            "enforced"
        );
    }

    #[test]
    fn a_connection_without_a_binding_is_not_sealed_nor_breached() {
        let seals = SealRegistry::default();
        let workers = WorkerConnectionRegistry::new();
        let owner = Uuid::new_v4();
        assert!(!sealed_now(&seals, owner));
        assert!(!breached_now(&seals, &workers, &owner));
        assert_eq!(
            ceiling_now(&seals, &workers, &owner),
            EarnedGrade::Confirmed
        );
    }
}
