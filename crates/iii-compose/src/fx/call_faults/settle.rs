// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The end of a step with a call that fails: a job of the worker can make its call after the
//! answer of the case, and after a restart the worker must come back.

use std::time::Duration;

use iii_sdk::IIIClient;
use tokio::time::Instant;

use super::super::error::FxError;
use super::super::stack::{CallsReader, RecordedCall};
use super::relay::{Pending, Relay};

/// The longest times with nothing new from the worker, and of the whole wait.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Until a restart happens, and until the worker is back after one. A call of the SDK that
    /// lost its connection waits 30 s for its answer.
    pub restart: Duration,
    /// Until a call comes that can still fail, or the one after a restart.
    pub call: Duration,
    /// With nothing more to wait for. A worker that is never quiet has [`Self::call`] for it.
    pub quiet: Duration,
    pub all: Duration,
}

pub const LIMITS: Limits = Limits {
    restart: Duration::from_secs(45),
    call: Duration::from_secs(5),
    quiet: Duration::from_millis(500),
    all: Duration::from_secs(300),
};
const POLL: Duration = Duration::from_millis(100);

/// Waits until each restart of the step happened and `worker` is back, and until the calls that
/// can still fail came or a short time is over. Gives the calls of the record until then. A
/// restart that does not happen, or a worker that does not come back, is an error: there is no
/// grade without it.
pub async fn settle(
    relay: &Relay,
    calls: &mut CallsReader,
    client: &IIIClient,
    worker: &str,
    limits: Limits,
) -> Result<Vec<RecordedCall>, FxError> {
    let start = Instant::now();
    let (mut seen, mut last, mut since) = (Vec::new(), None, start);
    let mut done = None;
    loop {
        seen.extend(calls.read(client).await?);
        relay.readable()?;
        let restarts = relay.restarts();
        let is_back = calls.is_back(restarts);
        let now = (relay.calls(), restarts, calls.traffic(worker), is_back);
        if last != Some(now) {
            (last, since) = (Some(now), Instant::now());
        }
        let pending = relay.pending();
        let is_done = is_back && pending == Pending::Nothing;
        done = done.or(is_done.then(Instant::now));
        let is_late = start.elapsed() >= limits.all
            || is_done && done.is_some_and(|done| done.elapsed() >= limits.call);
        let limit = match &pending {
            _ if !is_back => limits.restart,
            Pending::Restart(_) => limits.restart,
            Pending::Call => limits.call,
            Pending::Nothing => limits.quiet,
        };
        if !is_late && since.elapsed() < limit {
            tokio::time::sleep(POLL).await;
            continue;
        }
        let waited = start.elapsed().as_secs();
        return match pending {
            _ if !is_back => Err(FxError::WorkerNotUp {
                message: format!(
                    "the worker `{worker}` did not register its functions again after a \
                     `restart` of its `fails`. The check waited {waited} s."
                ),
                tail: String::new(),
                refused: false,
            }),
            Pending::Restart(function) => Err(FxError::bad(format!(
                "the `restart` at a call of `{function}` did not happen as often as its `fails` \
                 says: it happened {restarts} times. The check waited {waited} s for the call. \
                 Look at its `function`, `after` and `times`."
            ))),
            Pending::Call | Pending::Nothing => Ok(seen),
        };
    }
}
