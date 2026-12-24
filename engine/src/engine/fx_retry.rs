// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: one more attempt for a call whose worker left before it answered.
//!
//! Without a proof, nobody knows whether the lost call did something, so the caller gets the
//! error. With a proof that shows only reads, there is nothing that it could have done:
//! `Within.changes_nothing` in `proofs/lean/Iii/Effects.lean` holds whatever happened between
//! the two attempts. The law `retry` is not enough for the engine: it is about tries with no
//! change of others between them, and only the caller knows whether that holds.
//!
//! What else could tell the two apart:
//!
//! - **An observer** would see two calls. A function with an observer is not tried again.
//! - **The proof can be gone.** It is read before each attempt. Between the two, the target
//!   can only be a function that has such a proof itself.
//! - **The policy can have changed.** The second attempt is decided as a new call.
//!
//! `III_FX_SAFE_RETRY=0` turns it off, to compare. A function without a proof never gets here.

use std::sync::LazyLock;
use std::time::Duration;

use iii_fx_policy::{EarnedGrade, FunctionId};
use tokio::{sync::oneshot::error::RecvError, time::Instant};

use super::Engine;
use crate::{fx::enforced::sealed_now, protocol::ErrorBody};

/// How long a call waits for the function to come back.
const WAIT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(20);

static ON: LazyLock<bool> =
    LazyLock::new(|| std::env::var("III_FX_SAFE_RETRY").map_or(true, |value| value != "0"));

/// Whether the call ended because the connection that ran it is gone.
pub(super) fn lost_its_worker<T>(result: &Result<Result<T, ErrorBody>, RecvError>) -> bool {
    matches!(result, Ok(Err(error)) if error.code == "invocation_stopped")
}

impl Engine {
    /// Whether a second call of `function_id` can change nothing that the first one did not,
    /// and nobody would notice it.
    pub(super) fn fx_retry_is_safe(&self, namespace: &str, function_id: &str) -> bool {
        // A graph with no proof answers here: the usual case costs one lock and a lookup.
        if !*ON || !self.fx_seal.has_proofs() {
            return false;
        }
        let Ok(id) = FunctionId::new(function_id) else {
            return false;
        };
        let Some(snapshot) = self.fx_graphs.snapshot(namespace) else {
            return false;
        };
        let Some(view) = snapshot.function(&id) else {
            return false;
        };
        let Ok(owner) = view.owner.parse() else {
            return false;
        };
        view.run_grade() == EarnedGrade::Proven
            && sealed_now(&self.fx_seal, owner)
            && self
                .fx_seal
                .standing(&owner, &id, &view.own)
                .is_some_and(|standing| standing.changes_nothing())
            && self.observers.observer_count(namespace, function_id) == 0
    }

    /// Waits for a function that is safe to call again. `false`: none came back in time.
    pub(super) async fn fx_retry_target(&self, namespace: &str, function_id: &str) -> bool {
        let end = Instant::now() + WAIT;
        while !self.fx_retry_is_safe(namespace, function_id) {
            if Instant::now() >= end {
                return false;
            }
            tokio::time::sleep(TICK).await;
        }
        tracing::info!(%namespace, %function_id, "fx: a call lost its worker; its proof shows no change, so it runs again");
        true
    }
}
