// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The peers of a run: for each one an engine and a VM of its own.
//!
//! ```text
//! worker VM ──main:49134──► forward ──► the engine of the peer ◄── peer VM
//!     │                                  (listener of the workers)
//!     └────────────────► the engine of the check: the record that the grades read
//! ```
//!
//! The engine of a peer is one more engine of a check: each connection needs the token of its
//! worker, and it opens the same functions to a worker as the engine of the check. The worker
//! under test has there the token and the name that it has on the engine of the check, and it
//! reaches only the port of the workers. The peer reaches only its own engine.
//!
//! Nothing here measures: the VM of a peer has no tool of the coverage, and the check reads
//! neither its disk nor its network. The record of its engine says that the peer is up, that it is
//! quiet ([`Peers::quiet`]), and what the worker under test does there: a use of the peer in a
//! step is a connection to its address ([`Peers::step`]), as for a `service`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use iii_sandbox_contract::{NetworkForward, NetworkMode};
use serde_json::json;
use tokio::time::Instant;

use super::Fixture;
use crate::fx::call_faults::relay::Relay;
use crate::fx::clients::Alias;
use crate::fx::error::FxError;
use crate::fx::gate::{Payload, Token};
use crate::fx::mocks::{Destination, FunctionMocks, Mocks, Place};
use crate::fx::refusals::{Act, Did, Refused, RefusedAction, no_token_text};
use crate::fx::report::Progress;
use crate::fx::run::{DbSeen, Flow};
use crate::fx::service;
use crate::fx::stack::{CallsReader, RecordedCall, Stack, Traffic, WORKER_UP, set_mocks};
use crate::fx::vm::{Size, Vm};
use crate::spawn::INTERFACE_ENV;

pub const NO_JAIL: &str = "a `peer` of the `fixtures` of cases.json needs a VM: this check runs in \
a jail. Run the check on a host with KVM or HVF.";

/// The texts of `not_seen`, after the address of the peer: the same in each check.
const LATE: &str = "was in use while no case ran (a heartbeat, a loop, or work after the answer)";
const TOLD: &str = "called the worker in a case where the worker did not use it";

/// A peer is quiet when its engine records nothing for this time.
const QUIET: Duration = Duration::from_millis(500);
/// The most time that a step waits for that. A peer that is not quiet then lowers each function, so
/// this is long also for a machine under load.
pub const QUIET_LIMIT: Duration = Duration::from_secs(30);
/// The same for a peer that was not quiet in an earlier step: the functions are lower already.
const LOUD_LIMIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
const SHORT: Duration = Duration::from_secs(10);

/// What the VM of a peer gets: the build of the worker under test, as its own VM has it.
pub struct Build<'a> {
    pub worker: &'a str,
    pub image: &'a str,
    pub files: Payload,
    /// The library `worker-clients`, its place, and its alias.
    pub library: Option<(Payload, &'a str, Option<&'a Alias>)>,
    pub install: &'a str,
    pub start: &'a str,
}

/// The peers of a run. With no fixture it does nothing.
#[derive(Default)]
pub struct Peers {
    fixtures: Vec<Fixture>,
    /// The worker under test.
    worker: String,
    list: Vec<Peer>,
    /// The peers that were not quiet at the end of a step.
    loud: Vec<Destination>,
    /// The places in the `mocks` of the run of the ones that answered on the engine of a peer.
    pub used_of_run: BTreeSet<usize>,
}

struct Peer {
    at: Destination,
    name: String,
    engine: Stack,
    /// Between the worker under test and the engine, when a case has a call there that fails or waits.
    relay: Option<Relay>,
    vm: Vm,
    calls: CallsReader,
    /// The calls of the step on its engine.
    seen: Vec<RecordedCall>,
    mocks: FunctionMocks,
    /// The traffic of the worker under test there, at the end of the last step.
    known: Traffic,
    /// The worker or the peer used the other one while no case ran.
    late: bool,
}

/// What the peers saw in a step.
#[derive(Debug, Default)]
pub struct Seen {
    /// The ones in use, with what is of no function for sure.
    pub peers: Vec<DbSeen>,
    /// The places in the case of the mocks that answered.
    pub used: Vec<usize>,
}

impl Peers {
    pub fn new(fixtures: Vec<Fixture>) -> Peers {
        Peers {
            fixtures,
            ..Peers::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.fixtures.is_empty()
    }

    /// Starts each peer, and waits until it has its functions. One that does not start stays in
    /// the list, for its logs, until [`Peers::stop`].
    pub async fn start(
        &mut self,
        stack: &Stack,
        build: &Build<'_>,
        progress: &Progress,
    ) -> Result<(), FxError> {
        self.worker = build.worker.to_string();
        for (number, fixture) in (1..).zip(&self.fixtures) {
            let (at, name) = (&fixture.destination, name_of(build.worker, number));
            progress
                .working(&name, "starting its engine and its VM")
                .await;
            let vm = Vm::create(stack, &name, build.image, Size::WORKER);
            let started = match tokio::try_join!(stack.beside(), vm) {
                Ok((engine, vm)) => {
                    self.list.push(Peer {
                        at: at.clone(),
                        name: name.clone(),
                        engine,
                        relay: None,
                        vm,
                        calls: CallsReader::new(),
                        seen: Vec::new(),
                        mocks: FunctionMocks::default(),
                        known: Traffic::default(),
                        late: false,
                    });
                    let peer = self.list.last_mut().expect("the peer");
                    peer.start(stack, fixture, build).await
                }
                Err(error) => Err(error),
            };
            if let Err(error) = started {
                progress.failed(&name, "not up").await;
                return Err(of_peer(at, error));
            }
            progress.done(&name, "ready").await;
        }
        Ok(())
    }

    /// Lets the worker under test in, with the token that it has on the engine of the check. It
    /// has no configuration there: its name is the entry of the peer.
    pub async fn admit(&self, token: &Arc<Token>) -> Result<(), FxError> {
        for peer in &self.list {
            let entry = format!("none-{}", uuid::Uuid::new_v4().simple());
            let admitted = peer
                .engine
                .admit(&self.worker, &entry, Vec::new(), token.clone());
            admitted.await.map_err(|error| of_peer(&peer.at, error))?;
        }
        Ok(())
    }

    /// Before the worker under test starts: a relay beside `relay` for each of these peers.
    pub async fn relay(
        &mut self,
        relay: &Relay,
        named: &BTreeSet<Destination>,
    ) -> std::io::Result<()> {
        for peer in self.list.iter_mut().filter(|peer| named.contains(&peer.at)) {
            let port = peer.engine.guest_port();
            peer.relay = Some(relay.beside(port, peer.at.clone()).await?);
        }
        Ok(())
    }

    /// The forwards of the network of the worker under test, for all of its run.
    pub fn forwards(&self) -> Vec<NetworkForward> {
        self.list
            .iter()
            .map(|peer| NetworkForward {
                name: peer.at.host.clone(),
                port: peer.at.port,
                to_port: match &peer.relay {
                    Some(relay) => relay.port,
                    None => peer.engine.guest_port(),
                },
            })
            .collect()
    }

    /// Starts a step: what came since the last one is of no case. `mocks`: the ones of the run.
    pub async fn open(&mut self, mocks: &Mocks) -> Result<(), FxError> {
        for peer in &mut self.list {
            let calls = peer.between(&self.worker).await?;
            self.used_of_run.extend(peer.of_run(&calls));
            let mocks = mocks.function_mocks_at(Some(&peer.at));
            if mocks != peer.mocks {
                let set = set_mocks(peer.engine.client(), &mocks).await;
                set.map_err(|error| of_peer(&peer.at, error))?;
                peer.mocks = mocks;
            }
        }
        Ok(())
    }

    /// Ends a step, after [`Peers::quiet`]. `flows`: its connections, by the sandbox. Each use of
    /// a peer is one more: the connection can be the one of the start.
    pub fn step(&mut self, flows: &mut Vec<Flow>) -> Seen {
        let mut seen = Seen::default();
        for peer in &mut self.list {
            let traffic = peer.traffic(&self.worker);
            let flow = peer.flow();
            if traffic.sent > 0 && !flows.iter().any(|known| is_same(known, &flow)) {
                flows.push(flow);
            }
            if traffic != Traffic::default() {
                let told = (traffic.sent == 0).then_some(TOLD);
                seen.peers.push(peer.in_use(told));
            }
            let calls = std::mem::take(&mut peer.seen);
            self.used_of_run.extend(peer.of_run(&calls));
            let mocks = calls.iter().filter_map(|call| call.mock);
            seen.used
                .extend(mocks.filter_map(|mock| peer.mocks.case_index(mock)));
        }
        seen
    }

    /// After the last case: the peers in use while no case ran.
    pub async fn left(&mut self) -> Result<Vec<DbSeen>, FxError> {
        self.quiet().await?;
        let mut late = Vec::new();
        for peer in &mut self.list {
            let mut calls = std::mem::take(&mut peer.seen);
            calls.extend(peer.between(&self.worker).await?);
            self.used_of_run.extend(peer.of_run(&calls));
            if peer.late {
                late.push(peer.in_use(Some(LATE)));
            }
        }
        Ok(late)
    }

    /// Waits until each peer is quiet: the events that it sends for a case come after the answer,
    /// and they are of that case. At most [`QUIET_LIMIT`].
    pub async fn quiet(&mut self) -> Result<(), FxError> {
        let loud = &self.loud;
        let waits = self.list.iter_mut().map(|peer| async {
            let limit = limit_of(loud, &peer.at);
            let quiet = quiet(&mut peer.calls, &peer.engine, &mut peer.seen, limit).await;
            let quiet = quiet.map_err(|error| of_peer(&peer.at, error))?;
            Ok::<_, FxError>((!quiet).then(|| peer.at.clone()))
        });
        let loud = futures::future::try_join_all(waits).await?;
        for at in loud.into_iter().flatten() {
            if !self.loud.contains(&at) {
                self.loud.push(at);
            }
        }
        Ok(())
    }

    /// The peers that were not quiet: what they sent can be of another case.
    pub fn acts(&self) -> impl Iterator<Item = Act> {
        self.loud.iter().map(|at| Act {
            did: Did::NotQuiet,
            worker: self.worker.clone(),
            function_id: shown(at),
            during: None,
            after: None,
        })
    }

    /// What the engine of a peer refused to the worker under test. It changes no grade: the check
    /// sees a connection to that engine, and says nothing of what is in it.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for peer in &self.list {
            let refused = &peer.calls.refusals().refused;
            let of_peer = |refused: &&Refused| refused.worker.as_ref() == Some(&peer.name);
            for refused in refused.iter().filter(|refused| !of_peer(refused)) {
                let text = refusal(&peer.at, &self.worker, refused);
                if !out.contains(&text) {
                    out.push(text);
                }
            }
            if peer.calls.is_gone(&peer.name) {
                out.push(format!(
                    "the peer {} stopped while the cases ran: the cases after that had no other end.",
                    shown(&peer.at)
                ));
            }
        }
        out
    }

    pub fn vms(&self) -> impl Iterator<Item = &Vm> {
        self.list.iter().map(|peer| &peer.vm)
    }

    /// The log of the engine of each peer, in `logs`.
    pub fn save_logs(&self, logs: &Path) {
        for peer in &self.list {
            if let Ok(bytes) = std::fs::read(peer.engine.engine_log()) {
                let text = peer.engine.hide(String::from_utf8_lossy(&bytes).into());
                let _ = std::fs::write(logs.join(format!("engine-{}.log", peer.name)), text);
            }
        }
    }

    pub async fn stop(&mut self, stack: &Stack) {
        let stops = self.list.drain(..).map(|peer| async move {
            // When this stop fails, the cleanup of the stack stops it.
            let _ = peer.vm.stop(stack).await;
            peer.engine.close().await;
        });
        futures::future::join_all(stops).await;
    }
}

impl Peer {
    /// What the worker under test did here, and got, since the last call of this function.
    fn traffic(&mut self, worker: &str) -> Traffic {
        let now = self.calls.traffic(worker);
        let known = std::mem::replace(&mut self.known, now);
        Traffic {
            sent: now.sent - known.sent,
            got: now.got - known.got,
        }
    }

    /// Reads what came while no case ran.
    async fn between(&mut self, worker: &str) -> Result<Vec<RecordedCall>, FxError> {
        let read = self.calls.read(self.engine.client()).await;
        let calls = read.map_err(|error| of_peer(&self.at, error))?;
        self.late |= self.traffic(worker) != Traffic::default();
        Ok(calls)
    }

    /// The places of the mocks of the run that answered `calls`.
    fn of_run(&self, calls: &[RecordedCall]) -> Vec<usize> {
        let place = |call: &RecordedCall| match self.mocks.place(call.mock?) {
            Some(Place::Run(at)) => Some(at),
            _ => None,
        };
        calls.iter().filter_map(place).collect()
    }

    fn flow(&self) -> Flow {
        Flow {
            protocol: "tcp".into(),
            host: self.at.host.clone(),
            port: self.at.port,
            action: "forwarded".into(),
            count: 1,
        }
    }

    /// A peer has no tables: for the grades it is a service.
    fn in_use(&self, unclear: Option<&str>) -> DbSeen {
        DbSeen {
            engine: service::TYPE.into(),
            host: self.at.host.clone(),
            port: self.at.port,
            complete: unclear.is_none(),
            unexplained: unclear.into_iter().map(String::from).collect(),
            ..DbSeen::default()
        }
    }

    async fn start(
        &mut self,
        stack: &Stack,
        fixture: &Fixture,
        build: &Build<'_>,
    ) -> Result<(), FxError> {
        let (vm, engine) = (&mut self.vm, &self.engine);
        vm.upload(stack, build.files.clone()).await?;
        if let Some((files, place, alias)) = &build.library {
            vm.upload_library(stack, files.clone(), place, *alias)
                .await?;
        }
        vm.policy(stack, NetworkMode::Allow, Vec::new(), Vec::new())
            .await?;
        vm.install(stack, build.install).await?;

        let entry = entry_of(build.worker, &fixture.env);
        let token = engine.arm(&self.name, &entry, Vec::new()).await?;
        if fixture.config.truthy() {
            let asked = json!({ "id": entry, "value": fixture.config, "flush": false });
            let given = engine.call("configuration::set", asked, SHORT).await;
            given.map_err(|error| FxError::EngineFailed {
                message: format!("cannot give its configuration to its engine: {error}"),
                log: None,
            })?;
        }
        let port = engine.guest_port();
        vm.policy(stack, NetworkMode::Observe, vec![port], Vec::new())
            .await?;
        let env = env_of(vm.engine_url(port), &self.name, &fixture.env);
        vm.start(stack, &env, &token, build.start).await?;

        let name = &self.name;
        let up = self
            .calls
            .wait_up(engine.client(), name, WORKER_UP, |reader| {
                !reader.functions_of(name).is_empty()
            })
            .await;
        match up {
            // It registers its functions one after the other.
            Ok(_) => quiet(&mut self.calls, &self.engine, &mut Vec::new(), QUIET_LIMIT)
                .await
                .map(drop),
            Err(FxError::WorkerNotUp {
                message, refused, ..
            }) => Err(FxError::WorkerNotUp {
                message,
                tail: engine.hide(vm.log_tail(stack).await),
                refused,
            }),
            Err(error) => Err(error),
        }
    }
}

/// Reads the record of `engine` until it has nothing new for [`QUIET`]. False: not in `limit`.
/// `seen` gets the calls.
pub async fn quiet(
    calls: &mut CallsReader,
    engine: &Stack,
    seen: &mut Vec<RecordedCall>,
    limit: Duration,
) -> Result<bool, FxError> {
    let first = calls.position();
    let mut of = (calls, engine, seen);
    let read = stays(&mut of, first, limit, |(calls, engine, seen)| {
        async move {
            seen.extend(calls.read(engine.client()).await?);
            Ok(calls.position())
        }
        .boxed()
    });
    read.await
}

/// How long a step waits for the peer at `at`. `loud`: the peers that were not quiet before.
fn limit_of(loud: &[Destination], at: &Destination) -> Duration {
    match loud.contains(at) {
        true => LOUD_LIMIT,
        false => QUIET_LIMIT,
    }
}

/// Whether what `read` gives stays the same for [`QUIET`], before `limit` ends. The time of a read
/// does not count: its answer can be of its begin.
async fn stays<S: Send, T: PartialEq>(
    of: &mut S,
    first: T,
    limit: Duration,
    read: impl for<'a> Fn(&'a mut S) -> BoxFuture<'a, Result<T, FxError>>,
) -> Result<bool, FxError> {
    let start = Instant::now();
    let mut last = (first, start);
    loop {
        let before = Instant::now();
        let new = read(of).await?;
        let now = Instant::now();
        if new != last.0 {
            last = (new, now);
        }
        if before.saturating_duration_since(last.1) >= QUIET {
            return Ok(true);
        }
        if now - start >= limit {
            return Ok(false);
        }
        tokio::time::sleep(POLL).await;
    }
}

fn is_same(a: &Flow, b: &Flow) -> bool {
    let of = |flow: &Flow| (flow.protocol.clone(), flow.host.clone(), flow.port);
    of(a) == of(b) && a.action == b.action
}

/// The name of a peer on its engine. The worker under test has its own name there, and one engine
/// has a name one time.
fn name_of(worker: &str, number: usize) -> String {
    match number {
        1 => format!("{worker}-peer"),
        _ => format!("{worker}-peer-{number}"),
    }
}

/// The configuration entry of a peer: a worker that has no `III_CONFIG_NAME` reads the one with its
/// own name, not with the name of the peer.
fn entry_of(worker: &str, env: &[(String, String)]) -> String {
    let given = env.iter().rev().find(|(key, _)| key == "III_CONFIG_NAME");
    given.map_or_else(|| worker.to_string(), |(_, value)| value.clone())
}

/// The env of its start. As for the worker under test, its SDK reads no `interface.json`.
fn env_of(url: String, name: &str, given: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = vec![
        ("III_URL".to_string(), url),
        ("III_WORKER_NAME".to_string(), name.to_string()),
    ];
    env.extend_from_slice(given);
    env.push((INTERFACE_ENV.to_string(), String::new()));
    env
}

fn shown(at: &Destination) -> String {
    format!("{}:{}", at.host, at.port)
}

/// `error`, of a peer: the log of the check is of another engine.
fn of_peer(at: &Destination, error: FxError) -> FxError {
    let of = |message: String| format!("the `peer` fixture {}: {message}", shown(at));
    match error {
        FxError::EngineFailed { message, .. } => FxError::EngineFailed {
            message: of(message),
            log: None,
        },
        FxError::WorkerNotUp {
            message,
            tail,
            refused,
        } => FxError::WorkerNotUp {
            message: of(message),
            tail,
            refused,
        },
        FxError::BuildFailed { message, log, tail } => FxError::BuildFailed {
            message: of(message),
            log,
            tail,
        },
        FxError::RecordLost { record, count } => FxError::RecordLost {
            record: of(record),
            count,
        },
        FxError::NoSandbox(message) => FxError::NoSandbox(of(message)),
        FxError::BadRequest(message) => FxError::BadRequest(of(message)),
        other => other,
    }
}

/// What the engine of the peer at `at` refused to `worker`.
fn refusal(at: &Destination, worker: &str, refused: &Refused) -> String {
    let at = shown(at);
    if refused.action == RefusedAction::Connect {
        return format!("the engine of the peer {at}: {}", no_token_text());
    }
    let id = refused.function_id.as_deref().unwrap_or_default();
    let what = match refused.action {
        RefusedAction::Call => format!("the call of `{id}`"),
        RefusedAction::Observe => format!("an observer of `{id}`"),
        RefusedAction::Register => format!("the registration of `{id}`"),
        RefusedAction::RegisterHttp => format!("the HTTP function `{id}`"),
        RefusedAction::Name => format!("the name `{id}`"),
        RefusedAction::Namespace => format!("the namespace `{}`", refused.namespace),
        RefusedAction::Connect | RefusedAction::Other => format!("`{id}`"),
    };
    format!(
        "the engine of the peer {at} refused {what} to `{worker}`: it opens what the engine of a \
         check opens to a worker, and a real engine can open more. No grade changes."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::refusals::Refusals;

    fn at() -> Destination {
        Destination {
            host: "main".into(),
            port: 49134,
        }
    }

    fn text(key: &str, value: &str) -> (String, String) {
        (key.into(), value.into())
    }

    /// The env of the peer has no tool of the coverage, and no `III_INTERFACE` of the worker.
    #[test]
    fn the_start_of_a_peer_has_its_own_env_only() {
        let given = [text("LEVEL", "debug"), text("III_INTERFACE", "x.json")];
        let env = env_of("ws://e".into(), "orders-peer", &given);
        assert_eq!(
            env,
            [
                text("III_URL", "ws://e"),
                text("III_WORKER_NAME", "orders-peer"),
                text("LEVEL", "debug"),
                text("III_INTERFACE", "x.json"),
                text("III_INTERFACE", ""),
            ]
        );
        assert_eq!(entry_of("orders", &given), "orders");
        let named = [text("III_CONFIG_NAME", "a"), text("III_CONFIG_NAME", "b")];
        assert_eq!(entry_of("orders", &named), "b");
    }

    #[test]
    fn each_peer_has_a_name_of_its_own() {
        let names = [1, 2, 3].map(|number| name_of("orders", number));
        assert_eq!(names, ["orders-peer", "orders-peer-2", "orders-peer-3"]);
    }

    /// The log of the check is not the one of the peer's engine.
    #[test]
    fn an_error_of_a_peer_names_its_fixture() {
        let not_up = FxError::WorkerNotUp {
            message: "`orders-peer` registered no function in 40 s.".into(),
            tail: "no disk".into(),
            refused: false,
        };
        assert_eq!(
            of_peer(&at(), not_up).to_string(),
            "the `peer` fixture main:49134: `orders-peer` registered no function in 40 s.\nIts \
             log:\nno disk"
        );
        let failed = FxError::EngineFailed {
            message: "it stopped.".into(),
            log: Some("/x/engine.log".into()),
        };
        let FxError::EngineFailed { message, log } = of_peer(&at(), failed) else {
            panic!("the same error")
        };
        assert_eq!(
            (message.as_str(), log),
            ("the `peer` fixture main:49134: it stopped.", None)
        );
    }

    /// A peer on a machine under load can need more than some seconds for its events.
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_gets_quiet_late_is_quiet() {
        let ends = async |events_for: u64, limit| {
            let start = Instant::now();
            let quiet = stays(&mut (), Duration::ZERO, limit, |()| {
                let events = start.elapsed().min(Duration::from_secs(events_for));
                async move { Ok(events) }.boxed()
            })
            .await;
            (quiet.expect("a record"), start.elapsed().as_secs())
        };
        assert_eq!(ends(0, QUIET_LIMIT).await, (true, 0));
        assert_eq!(ends(20, QUIET_LIMIT).await, (true, 20));
        assert_eq!(ends(1000, QUIET_LIMIT).await, (false, 30));
        assert_eq!(ends(1000, LOUD_LIMIT).await, (false, 5));

        assert_eq!(limit_of(&[], &at()), QUIET_LIMIT);
        assert_eq!(limit_of(&[at()], &at()), LOUD_LIMIT);
        let other = Destination { port: 1, ..at() };
        assert_eq!(limit_of(&[other], &at()), QUIET_LIMIT);
    }

    /// The answer of a slow read can be of its begin: an event can come in the time of the read.
    #[tokio::test(start_paused = true)]
    async fn a_slow_read_is_not_a_quiet_time() {
        let start = Instant::now();
        let mut found = false;
        let quiet = stays(&mut found, false, QUIET_LIMIT, |found| {
            async move {
                let event = start.elapsed() >= Duration::from_millis(300);
                tokio::time::sleep(Duration::from_millis(600)).await;
                *found |= event;
                Ok(event)
            }
            .boxed()
        });
        assert!(quiet.await.expect("a record"));
        assert!(found, "the step ended before a read gave the event");
    }

    /// Peers that were not quiet lower each function: an event can be of another case.
    #[test]
    fn a_peer_that_is_not_quiet_is_an_act_of_the_worker_under_test() {
        let mut peers = Peers::new(Vec::new());
        peers.worker = "orders".into();
        assert_eq!(peers.acts().count(), 0);
        peers.loud.push(at());
        let mut refusals = Refusals::default();
        for act in peers.acts() {
            assert_eq!(act.worker, "orders");
            refusals.add_act(act);
        }
        assert_eq!(refusals.acts.len(), 1);
    }
}
