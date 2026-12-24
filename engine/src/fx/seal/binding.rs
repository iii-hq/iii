// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The binding of one sealed run: its state machine, kept in memory only.
//!
//! ```text
//!            arm             ready (receipt of the armed seal_id)
//!  (none) ───────► Armed ───────────────────────────────► Live ◄────────────┐
//!                    │                                     │  │              │ continuous page
//!                    │ revoke, armed deadline              │  │ lease, lost  │
//!                    ▼                                     │  │ control      │
//!                 Revoked ◄── revoke(stop|failed|reconf) ──┘  └──► Suspended ┘
//!                                                          │
//!              gap, page for another run, events or dropped, revoke(lost) ──► Invalid
//!
//!  page of a replaced seal ──► FX_SEAL_UNBOUND (its final page only: against its own record)
//! ```

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use iii_sandbox_contract::{
    ContentDigest, FX_SEAL_BUSY, FX_SEAL_GAP, FX_SEAL_INVALID, FX_SEAL_UNBOUND, SEAL_LEASE_MS,
    SealBoundary, SealEvent, SealEventsRequest, SealId, SealReadyRequest, SealRevokeReason,
    SealRun, SealState, TokenHash, WorkerSealEventsResponse,
};
use tokio::time::Instant;
use uuid::Uuid;

use super::SealBond;
use super::breach::PageBreach;
use crate::protocol::ErrorBody;

pub(crate) const LEASE: Duration = Duration::from_millis(SEAL_LEASE_MS);

/// What an `arm` asks for, after its fx is parsed.
#[derive(Clone)]
pub(crate) struct Arming {
    pub bond: Arc<SealBond>,
    pub token_hash: TokenHash,
    pub generation: ContentDigest,
    pub package: ContentDigest,
}

impl Arming {
    fn same_start(&self, other: &Binding) -> bool {
        self.bond.seal_id == other.bond.seal_id
            && self.token_hash == other.token_hash
            && self.generation == other.generation
            && self.package == other.package_pre
            && self.bond.fx == other.bond.fx
            && self.bond.config_name == other.bond.config_name
            && self.bond.config_references == other.bond.config_references
            && self.bond.check == other.bond.check
            && self.bond.config_override == other.bond.config_override
    }
}

pub(crate) struct Binding {
    pub bond: Arc<SealBond>,
    pub token_hash: TokenHash,
    pub generation: ContentDigest,
    pub package_pre: ContentDigest,
    pub package_post: Option<ContentDigest>,
    pub state: SealState,
    pub run: Option<SealRun>,
    pub boundary: Option<SealBoundary>,
    pub cursor: u64,
    pub armed_until: Instant,
    pub lease_until: Instant,
    /// The connection that called `arm`, when it was a worker connection.
    pub control: Option<Uuid>,
    /// The guest connections bound by the run token.
    pub connections: HashSet<Uuid>,
    /// Whether the final page after the end of the run was taken.
    pub final_taken: bool,
    /// The ended run this binding replaced, until its final page is taken.
    pub replaced: Option<Replaced>,
    /// What refused pages recorded past the cursor.
    pub recorded: Recorded,
    /// The program of each function of this run, when Compose vouches for them. It ends with the
    /// run: a new binding has none, whoever armed it.
    pub programs: std::collections::BTreeMap<String, ContentDigest>,
}

/// An ended run that a new seal replaced: what its late final page needs.
pub(crate) struct Replaced {
    run: SealRun,
    state: SealState,
    package_pre: ContentDigest,
    package_post: Option<ContentDigest>,
    cursor: u64,
    final_taken: bool,
    recorded: Recorded,
}

impl Replaced {
    pub fn seal_id(&self) -> &SealId {
        &self.run.seal_id
    }

    /// [`Binding::refused_breach`] for this ended run.
    pub fn refused_breach(&mut self, page: &WorkerSealEventsResponse) -> Option<PageBreach> {
        let (events, dropped) = self
            .recorded
            .refused(self.cursor, page, page.run == self.run);
        breach_of(
            packages(&self.package_pre, &self.package_post),
            WorkerSealEventsResponse {
                events,
                dropped,
                ..page.clone()
            },
        )
    }
}

/// What refused pages of the run recorded past the cursor. A refused page does not move the
/// cursor, so a later page of the same interval adds only what they did not record: a refusal
/// they recorded at the same sequence, and as many losses as they recorded. Losses have no
/// sequence: those of two refused pages count once, as the larger number, until a page that
/// holds gives the exact count.
#[derive(Debug, Default, Clone)]
pub(crate) struct Recorded {
    /// Every refusal recorded at each sequence: a page that is refused may name another one.
    events: BTreeMap<u64, Vec<SealEvent>>,
    dropped: u64,
}

fn same(a: &SealEvent, b: &SealEvent) -> bool {
    (a.sequence, a.at_ms, &a.host, a.port) == (b.sequence, b.at_ms, &b.host, b.port)
}

impl Recorded {
    fn has(&self, event: &SealEvent) -> bool {
        self.events
            .get(&event.sequence.get())
            .is_some_and(|recorded| recorded.iter().any(|known| same(known, event)))
    }

    /// The refusals past `cursor` of a refused page, and its losses that fit in the free slots
    /// past it. For a page of the run (`own`), less what is recorded already, and recorded; a
    /// page that names another run is counted whole and recorded nowhere.
    fn refused(
        &mut self,
        cursor: u64,
        page: &WorkerSealEventsResponse,
        own: bool,
    ) -> (Vec<SealEvent>, u64) {
        let past: Vec<SealEvent> = page
            .events
            .iter()
            .filter(|event| event.sequence.get() > cursor)
            .cloned()
            .collect();
        let free_past = page
            .next
            .saturating_sub(cursor)
            .saturating_sub(past.len() as u64);
        let dropped = page.dropped.min(free_past);
        if !own {
            return (past, dropped);
        }
        let events = past
            .into_iter()
            .filter(|event| {
                let seen = self.has(event);
                if !seen {
                    self.events
                        .entry(event.sequence.get())
                        .or_default()
                        .push(event.clone());
                }
                !seen
            })
            .collect();
        let new = dropped.saturating_sub(self.dropped);
        self.dropped = self.dropped.max(dropped);
        (events, new)
    }

    /// `page`, the part past the cursor of a page that holds, less what refused pages
    /// recorded; the cursor moves to `page.next`.
    fn take(&mut self, mut page: WorkerSealEventsResponse) -> WorkerSealEventsResponse {
        page.events.retain(|event| !self.has(event));
        let counted = self.dropped.min(page.dropped);
        page.dropped -= counted;
        self.dropped -= counted;
        self.events = self.events.split_off(&(page.next.saturating_add(1)));
        page
    }
}

fn packages(pre: &ContentDigest, post: &Option<ContentDigest>) -> Vec<ContentDigest> {
    std::iter::once(pre.clone()).chain(post.clone()).collect()
}

/// The answer of a transition, and the connections the caller must close.
pub(crate) struct Outcome {
    pub state: SealState,
    pub cursor: Option<u64>,
    pub close: Vec<Uuid>,
    /// What a page adds to the worker's breach.
    pub breach: Option<PageBreach>,
    /// The package identities (before, after) of a run that just went live.
    pub started: Option<(ContentDigest, ContentDigest)>,
}

impl Outcome {
    pub fn state(state: SealState) -> Self {
        Self {
            state,
            cursor: None,
            close: Vec::new(),
            breach: None,
            started: None,
        }
    }
}

fn error(code: &str, message: &str) -> ErrorBody {
    ErrorBody::new(code, message)
}

fn final_error(code: &'static str) -> ErrorBody {
    error(
        code,
        if code == FX_SEAL_GAP {
            "the final page does not start at the cursor"
        } else {
            "the final page does not account for its interval"
        },
    )
}

/// The part of a page past `cursor`. Compose reads from its own cursor: when it lost the
/// answer to a page the engine took, it sends that interval again, and only the rest is new.
/// `Err` is the code of a page that does not start at or before the cursor, or does not hold.
fn unseen_at(
    cursor: u64,
    run: &SealRun,
    request: &SealEventsRequest,
) -> Result<WorkerSealEventsResponse, &'static str> {
    let page = &request.page;
    if request.after > cursor {
        return Err(FX_SEAL_GAP);
    }
    if page.validate_cursor(run, request.after).is_err() || page.next < cursor {
        return Err(FX_SEAL_INVALID);
    }
    let events: Vec<SealEvent> = page
        .events
        .iter()
        .filter(|event| event.sequence.get() > cursor)
        .cloned()
        .collect();
    let seen_returned = (page.events.len() - events.len()) as u64;
    let seen_dropped = (cursor - request.after)
        .checked_sub(seen_returned)
        .ok_or(FX_SEAL_INVALID)?;
    Ok(WorkerSealEventsResponse {
        run: page.run.clone(),
        events,
        next: page.next,
        dropped: page
            .dropped
            .checked_sub(seen_dropped)
            .ok_or(FX_SEAL_INVALID)?,
    })
}

fn breach_of(packages: Vec<ContentDigest>, page: WorkerSealEventsResponse) -> Option<PageBreach> {
    (!page.events.is_empty() || page.dropped > 0).then_some(PageBreach {
        packages,
        events: page.events,
        dropped: page.dropped,
    })
}

impl Binding {
    pub fn armed(arming: Arming, control: Option<Uuid>, deadline: Instant, now: Instant) -> Self {
        Self {
            bond: arming.bond,
            token_hash: arming.token_hash,
            generation: arming.generation,
            package_pre: arming.package,
            package_post: None,
            state: SealState::Armed,
            run: None,
            boundary: None,
            cursor: 0,
            armed_until: deadline,
            lease_until: now,
            control,
            connections: HashSet::new(),
            final_taken: false,
            replaced: None,
            recorded: Recorded::default(),
            programs: Default::default(),
        }
    }

    /// What a late final page of this ended run needs once a new seal replaces it. `None`
    /// for a run that never started.
    pub fn retire(&self) -> Option<Replaced> {
        Some(Replaced {
            run: self.run.clone()?,
            state: self.state,
            package_pre: self.package_pre.clone(),
            package_post: self.package_post.clone(),
            cursor: self.cursor,
            final_taken: self.final_taken,
            recorded: self.recorded.clone(),
        })
    }

    /// The state that [`Self::refresh`] would give at `now`, without changing it. Readers
    /// use it; only the transitions (control calls, the watcher, a closed connection)
    /// change the state, and each of them tells the fx views.
    pub fn state_at(&self, now: Instant) -> SealState {
        match self.state {
            SealState::Armed if now >= self.armed_until => SealState::Revoked,
            SealState::Live if now >= self.lease_until => SealState::Suspended,
            state => state,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.state,
            SealState::Armed | SealState::Live | SealState::Suspended
        )
    }

    /// Applies the deadlines that passed by `now`. Returns the connections to close when the
    /// armed deadline revoked the binding.
    pub fn refresh(&mut self, now: Instant) -> Vec<Uuid> {
        match self.state {
            SealState::Armed if now >= self.armed_until => self.end(SealState::Revoked, true),
            SealState::Live if now >= self.lease_until => {
                self.state = SealState::Suspended;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn end(&mut self, state: SealState, close: bool) -> Vec<Uuid> {
        self.state = state;
        if close {
            self.connections.drain().collect()
        } else {
            Vec::new()
        }
    }

    /// A repeated `arm` of the same start (a new control connection re-establishes it).
    pub fn rearm(&mut self, arming: &Arming, control: Option<Uuid>) -> Result<Outcome, ErrorBody> {
        if !self.is_active() {
            if arming.bond.seal_id == self.bond.seal_id {
                return Err(error(
                    FX_SEAL_INVALID,
                    "this sealed run has ended: start a new run with a new seal_id",
                ));
            }
            return Ok(Outcome::state(self.state));
        }
        if !arming.same_start(self) {
            return Err(error(
                FX_SEAL_BUSY,
                "the worker has another armed or live sealed run: revoke it first",
            ));
        }
        if control.is_some() {
            self.control = control;
        }
        Ok(Outcome::state(self.state))
    }

    pub fn ready(
        &mut self,
        request: &SealReadyRequest,
        now: Instant,
    ) -> Result<Outcome, ErrorBody> {
        if self.bond.check {
            return Err(error(
                FX_SEAL_INVALID,
                "a worker of an fx::check is not a sealed run",
            ));
        }
        let receipt = &request.receipt;
        if receipt.run.seal_id != self.bond.seal_id || receipt.run.vm_id.trim().is_empty() {
            return Err(error(
                FX_SEAL_INVALID,
                "the receipt does not identify the armed start",
            ));
        }
        match (self.state, &self.run) {
            (SealState::Armed, None) => {
                self.run = Some(receipt.run.clone());
                self.boundary = Some(receipt.boundary);
                self.package_post = Some(request.package.clone());
                self.state = SealState::Live;
                self.cursor = 0;
                self.recorded = Recorded::default();
                self.lease_until = now + LEASE;
                Ok(Outcome {
                    started: Some((self.package_pre.clone(), request.package.clone())),
                    ..Outcome::state(self.state)
                })
            }
            (SealState::Live | SealState::Suspended, Some(run))
                if *run == receipt.run && self.boundary == Some(receipt.boundary) =>
            {
                Ok(Outcome::state(self.state))
            }
            (SealState::Live | SealState::Suspended, Some(_)) => {
                self.end(SealState::Invalid, false);
                Err(error(
                    FX_SEAL_INVALID,
                    "the receipt names another run than the live one: the run is invalid",
                ))
            }
            _ => Err(error(FX_SEAL_UNBOUND, "the sealed run is not armed")),
        }
    }

    /// One relayed page. Refusals are a breach of the worker and keep the run live; lost
    /// events are a breach too, and the evidence is incomplete: the run is invalid. The
    /// connection that sends a page that holds is the control connection from then on.
    pub fn events(
        &mut self,
        request: &SealEventsRequest,
        control: Option<Uuid>,
        now: Instant,
    ) -> Result<Outcome, ErrorBody> {
        if request.page.run.seal_id != self.bond.seal_id {
            return self.replaced_page(request);
        }
        if request.last {
            return self.final_page(request);
        }
        let Some(run) = self
            .run
            .clone()
            .filter(|_| matches!(self.state, SealState::Live | SealState::Suspended))
        else {
            return Err(error(FX_SEAL_UNBOUND, "the sealed run is not live"));
        };
        if request.page.run != run {
            self.end(SealState::Invalid, false);
            return Err(error(
                FX_SEAL_INVALID,
                "the page names another run: the run is invalid",
            ));
        }
        let page = match self.unseen(&run, request) {
            Ok(page) => page,
            Err(code) => {
                self.end(SealState::Invalid, false);
                return Err(error(
                    code,
                    if code == FX_SEAL_GAP {
                        "the page does not start at the cursor: the run is invalid"
                    } else {
                        "the page does not account for its interval: the run is invalid"
                    },
                ));
            }
        };
        self.cursor = page.next;
        if page.dropped > 0 {
            self.end(SealState::Invalid, false);
        } else {
            self.state = SealState::Live;
            self.lease_until = now + LEASE;
            if control.is_some() {
                self.control = control;
            }
        }
        Ok(Outcome {
            cursor: Some(self.cursor),
            breach: self.breach_of(page),
            ..Outcome::state(self.state)
        })
    }

    /// The part of a page past the cursor: [`unseen_at`].
    pub fn unseen(
        &self,
        run: &SealRun,
        request: &SealEventsRequest,
    ) -> Result<WorkerSealEventsResponse, &'static str> {
        unseen_at(self.cursor, run, request)
    }

    fn breach_of(&mut self, page: WorkerSealEventsResponse) -> Option<PageBreach> {
        let page = self.recorded.take(page);
        breach_of(packages(&self.package_pre, &self.package_post), page)
    }

    /// What a page refused as a gap or invalid adds to the breach: its refusals past the
    /// cursor and the losses that fit in the free slots past it, less what earlier refused
    /// pages recorded. The cursor does not move.
    pub fn refused_breach(&mut self, page: &WorkerSealEventsResponse) -> Option<PageBreach> {
        let own = self.run.as_ref() == Some(&page.run);
        let (events, dropped) = self.recorded.refused(self.cursor, page, own);
        breach_of(
            packages(&self.package_pre, &self.package_post),
            WorkerSealEventsResponse {
                events,
                dropped,
                ..page.clone()
            },
        )
    }

    /// A page of a seal this binding replaced. Only the final page of the replaced run is
    /// taken, once, against its own packages and cursor; nothing of this binding changes.
    fn replaced_page(&mut self, request: &SealEventsRequest) -> Result<Outcome, ErrorBody> {
        let Some(replaced) = self.replaced.as_mut().filter(|replaced| {
            request.last && !replaced.final_taken && replaced.run == request.page.run
        }) else {
            return Err(error(
                FX_SEAL_UNBOUND,
                "the page is of a replaced seal: only its final page is taken, once",
            ));
        };
        let page = unseen_at(replaced.cursor, &replaced.run, request).map_err(final_error)?;
        replaced.final_taken = true;
        replaced.cursor = page.next;
        let page = replaced.recorded.take(page);
        Ok(Outcome {
            cursor: Some(replaced.cursor),
            breach: breach_of(
                packages(&replaced.package_pre, &replaced.package_post),
                page,
            ),
            ..Outcome::state(replaced.state)
        })
    }

    /// The one page after the end of the run: the refusals flushed during the stop. It never
    /// changes the state, and a wrong one never touches the binding.
    fn final_page(&mut self, request: &SealEventsRequest) -> Result<Outcome, ErrorBody> {
        if self.is_active() {
            return Err(error(
                FX_SEAL_INVALID,
                "a final page comes after revoke: the run is still armed or live",
            ));
        }
        let run = match &self.run {
            Some(run) if !self.final_taken && request.page.run == *run => run,
            _ => {
                return Err(error(
                    FX_SEAL_UNBOUND,
                    "no ended run waits for this final page",
                ));
            }
        };
        let page = self.unseen(run, request).map_err(final_error)?;
        self.final_taken = true;
        self.cursor = page.next;
        Ok(Outcome {
            cursor: Some(self.cursor),
            breach: self.breach_of(page),
            ..Outcome::state(self.state)
        })
    }

    pub fn revoke(
        &mut self,
        seal_id: &SealId,
        reason: SealRevokeReason,
    ) -> Result<Outcome, ErrorBody> {
        if *seal_id != self.bond.seal_id {
            return Err(error(FX_SEAL_UNBOUND, "no sealed run with this seal_id"));
        }
        let close = match reason {
            SealRevokeReason::Lost if self.state != SealState::Revoked => {
                self.end(SealState::Invalid, false)
            }
            SealRevokeReason::Lost => Vec::new(),
            SealRevokeReason::Stop | SealRevokeReason::Failed | SealRevokeReason::Reconfigure => {
                self.end(SealState::Revoked, true)
            }
        };
        Ok(Outcome {
            close,
            ..Outcome::state(self.state)
        })
    }

    /// The control connection closed: live evidence waits for a re-established control.
    pub fn control_lost(&mut self) {
        self.control = None;
        if self.state == SealState::Live {
            self.state = SealState::Suspended;
        }
    }
}
