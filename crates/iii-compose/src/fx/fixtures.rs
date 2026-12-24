// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The list `fixtures` of `cases.json`: real servers that only the worker under test reaches,
//! up from the start of the workers to the last case. A mock is of a case; a fixture is of the
//! file.
//!
//! ```text
//! postgres   a test database: the check sees each table (postgres/)
//! service    a server from an image: the check sees that the worker used it (service/)
//! peer       the worker under test again, on an engine of its own (peer/)
//! ```
//!
//! A type has a [`Destination`], which the worker dials, and the files of the worker folder
//! that it reads: the grades depend on them, so `source` has their hashes. [`Running`] has the
//! servers of the run:
//!
//! ```text
//! start      while the workers build
//! peers      what needs the build: before the workers start
//! forwards   the network of the worker under test, for all of its run
//! go_on      the start step ended, and the target can go on with its start
//! open       a step starts
//! quiet      the call of a step has its answer: the work that goes on is of this step
//! step       a step ends: what each server saw in it
//! left       after the last case
//! stop       with the VMs of the workers
//! ```

use std::path::{Component, Path};

use iii_sandbox_contract::NetworkForward;

use super::boundary::Boundary;
use super::error::FxError;
use super::json::{Json, Obj, py_str};
use super::mocks::{Destination, Kind, peer_of, port_of};
use super::peer;
use super::peer::server::Peers;
use super::placed;
use super::postgres;
use super::postgres::server::{self, Databases};
use super::report::Progress;
use super::run::{Case, DbSeen, Flow};
use super::service;
use super::service::server::Services;
use super::source::digest;
use super::stack::Stack;

/// The types of fixture.
pub const TYPES: [&str; 3] = [postgres::TYPE, service::TYPE, peer::TYPE];

/// The most fixtures of a file.
pub const FIXTURES_MAX: usize = 4;

/// A fixture of `cases.json`.
#[derive(Clone, Debug, PartialEq)]
pub enum Fixture {
    Postgres(postgres::Fixture),
    Service(service::Fixture),
    Peer(peer::Fixture),
}

impl Fixture {
    /// Its `type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Fixture::Postgres(_) => postgres::TYPE,
            Fixture::Service(_) => service::TYPE,
            Fixture::Peer(_) => peer::TYPE,
        }
    }

    /// What the worker dials.
    pub fn destination(&self) -> &Destination {
        match self {
            Fixture::Postgres(fixture) => &fixture.destination,
            Fixture::Service(fixture) => &fixture.destination,
            Fixture::Peer(fixture) => &fixture.destination,
        }
    }

    /// Why it does not start in a jail.
    fn no_jail(&self) -> &'static str {
        match self {
            Fixture::Postgres(_) => server::NO_JAIL,
            Fixture::Service(_) => service::server::NO_JAIL,
            Fixture::Peer(_) => peer::server::NO_JAIL,
        }
    }

    fn of(fixture: &Json) -> Result<Fixture, String> {
        let Some(fixture) = fixture.as_obj() else {
            return Err("a fixture must be an object.".into());
        };
        let kind = fixture.get("type");
        match kind.and_then(Json::as_str) {
            Some(postgres::TYPE) => postgres::Fixture::of(fixture).map(Fixture::Postgres),
            Some(service::TYPE) => service::Fixture::of(fixture).map(Fixture::Service),
            Some(peer::TYPE) => peer::Fixture::of(fixture).map(Fixture::Peer),
            _ => Err(format!(
                "a fixture has the type `{}`. The types are: {}.",
                kind.map_or_else(|| "None".into(), py_str),
                TYPES.join(", ")
            )),
        }
    }

    /// Reads the files that it names in the worker folder.
    fn read(&mut self, folder: &Path) -> Result<(), FxError> {
        match self {
            Fixture::Postgres(fixture) => fixture.read(folder),
            Fixture::Service(fixture) => fixture.read(folder),
            Fixture::Peer(_) => Ok(()),
        }
    }

    /// The files that it names, each with the hash of what the check uses.
    fn files(&self) -> Vec<(String, String)> {
        match self {
            Fixture::Postgres(fixture) => vec![(
                name_in_source(&fixture.setup),
                digest(fixture.sql.text().as_bytes()),
            )],
            Fixture::Service(fixture) => placed::in_source(&fixture.files).collect(),
            Fixture::Peer(_) => Vec::new(),
        }
    }
}

/// The `fixtures` of a `cases.json`, in the order of the file; their files are not read yet. A
/// destination has one fixture, and no mock (`mocks`: the destinations of the cases).
pub fn fixtures(
    list: Option<&Json>,
    mocks: &[(Destination, Kind)],
) -> Result<Vec<Fixture>, FxError> {
    let list = match list {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => return Err(FxError::bad("`fixtures` must be a list.")),
    };
    if list.len() > FIXTURES_MAX {
        return Err(FxError::bad(format!(
            "`fixtures` has {} objects, and the most is {FIXTURES_MAX}.",
            list.len()
        )));
    }
    let mut out: Vec<Fixture> = Vec::new();
    for (number, fixture) in (1..).zip(list) {
        let fixture =
            Fixture::of(fixture).map_err(|why| FxError::bad(format!("fixture {number}: {why}")))?;
        let at = fixture.destination();
        let Destination { host, port } = at;
        if let Some((_, kind)) = mocks.iter().find(|(mock, _)| mock == at) {
            let article = if *kind == Kind::Http { "an" } else { "a" };
            return Err(FxError::bad(format!(
                "{host}:{port} has {article} {} mock and a {} fixture. A destination has one type.",
                kind.as_str(),
                fixture.kind()
            )));
        }
        if out.iter().any(|known| known.destination() == at) {
            return Err(FxError::bad(format!(
                "{host}:{port} has two fixtures. A destination has one."
            )));
        }
        out.push(fixture);
    }
    Ok(out)
}

/// An error for a function mock, or a call that fails or waits, on the engine of a peer that its run
/// does not have.
pub fn peers_of_mocks(cases: &[Case], of_run: &[Obj], fixtures: &[Fixture]) -> Result<(), FxError> {
    let has = |at: &Destination| {
        let mut peers = fixtures.iter().filter(|f| matches!(f, Fixture::Peer(_)));
        peers.any(|peer| peer.destination() == at)
    };
    let of_mocks = |mocks: &[Obj]| -> Vec<(String, Destination)> {
        let at = mocks.iter().filter_map(peer_of);
        at.map(|at| ("a `function` mock".into(), at)).collect()
    };
    let of_cases = cases.iter().map(|case| {
        let entries = case.faults.peers();
        let entries = entries.map(|(list, at)| (format!("an entry of `{list}`"), at.clone()));
        let all = of_mocks(&case.mocks).into_iter().chain(entries);
        (format!("case `{}`", case.name), all.collect())
    });
    let of_run = ("the `mocks` of the run".to_string(), of_mocks(of_run));
    for (of, all) in of_cases.chain([of_run]) {
        if let Some((what, at)) = all.into_iter().find(|(_, at)| !has(at)) {
            return Err(FxError::bad(format!(
                "{of}: {what} is on {at}, and the run has no `{}` fixture with this host and port.",
                peer::TYPE
            )));
        }
    }
    Ok(())
}

/// The `down` of a case: the services that do not answer in it.
pub fn down_of(case: &Obj) -> Result<Vec<String>, String> {
    let bad = || "`down` must be a list of services, each as `redis:6379`.".to_string();
    let list = match case.get("down") {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => return Err(bad()),
    };
    let one = |at: &Json| Some(at.as_str()?.to_lowercase());
    list.iter().map(|at| one(at).ok_or_else(bad)).collect()
}

/// An error for a case whose `down` names no `service` of its run.
pub fn can_be_down(cases: &[Case], fixtures: &[Fixture]) -> Result<(), FxError> {
    for case in cases {
        for down in &case.down {
            let named = fixtures
                .iter()
                .find(|fixture| fixture.destination().to_string() == *down);
            let why = match named {
                Some(Fixture::Service(_)) => continue,
                Some(other) => format!("it is a `{}` fixture", other.kind()),
                None => "the run has no fixture with this host and port".into(),
            };
            return Err(FxError::bad(format!(
                "case `{}` has `{down}` in its `down`, and {why}. Only a `{}` can be down.",
                case.name,
                service::TYPE
            )));
        }
    }
    Ok(())
}

/// The `host` and the `port` of a fixture of the type `kind`.
pub(super) fn destination_of(fixture: &Obj, kind: &str) -> Result<Destination, String> {
    Ok(Destination {
        host: text_of(fixture, kind, "host")?.to_lowercase(),
        port: fixture
            .get("port")
            .and_then(port_of)
            .ok_or_else(|| format!("the `port` of a `{kind}` fixture must be a port number."))?,
    })
}

pub(super) fn text_of(fixture: &Obj, kind: &str, key: &str) -> Result<String, String> {
    fixture
        .get(key)
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("the `{key}` of a `{kind}` fixture must be a text."))
}

/// The first of `keys` that is not there is an error.
pub(super) fn needs(fixture: &Obj, kind: &str, keys: &[&str]) -> Result<(), String> {
    match keys.iter().find(|key| !fixture.contains_key(**key)) {
        Some(key) => Err(format!("a `{kind}` fixture has no `{key}`.")),
        None => Ok(()),
    }
}

/// True for the path of a file from the worker folder, with no way out of it.
pub(super) fn is_inside(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Reads the files of each fixture in the worker folder.
pub fn read_files(folder: &Path, fixtures: &mut [Fixture]) -> Result<(), FxError> {
    fixtures
        .iter_mut()
        .try_for_each(|fixture| fixture.read(folder))
}

/// The files of the fixtures as `source` names them, and the hashes of what the check uses.
pub fn files_of(fixtures: &[Fixture]) -> Vec<(String, String)> {
    fixtures.iter().flat_map(Fixture::files).collect()
}

/// `./cases/a.sql` as `cases/a.sql`.
pub(super) fn name_in_source(path: &str) -> String {
    let parts = Path::new(path).components();
    let names: Vec<_> = parts
        .filter(|part| matches!(part, Component::Normal(_)))
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    names.join("/")
}

/// The images of the VMs of the fixtures: the key in the adapter's `custom_images`, and the
/// reference.
pub fn images(fixtures: &[Fixture]) -> Vec<(String, String)> {
    let image = |fixture: &Fixture| match fixture {
        Fixture::Postgres(_) => Some((server::IMAGE_KEY.into(), server::IMAGE.into())),
        Fixture::Service(service) => Some((service.image_key(), service.image.clone())),
        // The one of the worker.
        Fixture::Peer(_) => None,
    };
    fixtures.iter().filter_map(image).collect()
}

/// An error when a fixture does not run behind `boundary`: before the check builds anything.
pub fn run_in(boundary: Boundary, fixtures: &[Fixture]) -> Result<(), FxError> {
    match fixtures.first() {
        Some(fixture) if boundary == Boundary::Jail => {
            Err(FxError::NoSandbox(fixture.no_jail().into()))
        }
        _ => Ok(()),
    }
}

/// What the servers saw in a step.
#[derive(Debug, Default)]
pub struct Seen {
    pub databases: Vec<DbSeen>,
    /// The connections of the step (see [`Running::look`]).
    pub flows: Vec<Flow>,
    /// The ones to a service that was down.
    pub tried: Vec<Flow>,
    /// The places in the case of the mocks that answered on the engine of a peer.
    pub used: Vec<usize>,
}

/// The servers of a run. With no fixture it does nothing.
#[derive(Default)]
pub struct Running {
    databases: Databases,
    services: Services,
    pub peers: Peers,
}

impl Running {
    /// Starts each server that needs no build.
    pub async fn start(
        stack: &Stack,
        fixtures: &[Fixture],
        progress: &Progress,
    ) -> Result<Running, FxError> {
        let (mut databases, mut services, mut peers) = (Vec::new(), Vec::new(), Vec::new());
        for fixture in fixtures {
            match fixture {
                Fixture::Postgres(fixture) => databases.push(fixture.clone()),
                Fixture::Service(fixture) => services.push(fixture.clone()),
                Fixture::Peer(fixture) => peers.push(fixture.clone()),
            }
        }
        let (databases, services) = tokio::try_join!(
            Databases::start(stack, &databases, progress),
            Services::start(stack, &services, progress),
        )?;
        Ok(Running {
            databases,
            services,
            peers: Peers::new(peers),
        })
    }

    /// The forwards of the network of the worker under test, for all of its run.
    pub fn forwards(&self) -> Vec<NetworkForward> {
        let mut forwards = self.databases.forwards();
        forwards.extend(self.services.forwards());
        forwards.extend(self.peers.forwards());
        forwards
    }

    /// What the servers say to the author. It changes no grade.
    pub fn warnings(&self) -> Vec<String> {
        [self.services.warnings.clone(), self.peers.warnings()].concat()
    }

    /// Whether a server of the run can have uses that are of no function for sure.
    pub fn has_uses(&self) -> bool {
        !self.services.forwards().is_empty() || !self.peers.is_empty()
    }

    /// After the start step: what the target sends to a database now is of the first case.
    pub fn go_on(&self) {
        self.databases.open();
    }

    /// Starts a step. `down`: the services that do not answer in it.
    pub async fn open(&mut self, down: &[String]) {
        self.databases.open();
        self.services.open(down).await;
    }

    /// Ends a step: what the servers saw since the last look.
    pub async fn step(&mut self, flows: Vec<Flow>) -> Result<Seen, FxError> {
        self.services.up().await?;
        self.look(flows).await
    }

    /// What the servers saw in the step until now. `flows`: the connections of the
    /// step, by the sandbox. It knows nothing of the use of an open connection, and it can have a
    /// connection from before the step: a service says itself if the step used it.
    pub async fn look(&mut self, mut flows: Vec<Flow>) -> Result<Seen, FxError> {
        let mut databases = self.databases.step().await?;
        let services = self.services.look().await?;
        flows.retain(|flow| !self.services.has(flow));
        flows.extend(services.flows);
        databases.extend(services.services);
        let peers = self.peers.step(&mut flows);
        databases.extend(peers.peers);
        Ok(Seen {
            databases,
            flows,
            tried: services.tried,
            used: peers.used,
        })
    }

    /// Ends the time after the last case.
    pub async fn left(&mut self, stack: &Stack) -> Result<Vec<DbSeen>, FxError> {
        let mut left = self.databases.step().await?;
        left.extend(self.services.left(stack).await?);
        left.extend(self.peers.left().await?);
        Ok(left)
    }

    /// Closes the connections of the worker and stops the servers.
    pub async fn stop(&mut self, stack: &Stack) {
        tokio::join!(
            self.databases.stop(stack),
            self.services.stop(stack),
            self.peers.stop(stack)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check calls it when it knows its boundary, before it builds a worker.
    #[test]
    fn a_fixture_does_not_run_in_a_jail() {
        let image = format!("redis@sha256:{}", "0".repeat(64));
        for (fixture, why) in [
            (
                r#"{"type": "postgres", "host": "pg", "port": 5432, "database": "d", "setup": "a.sql"}"#.into(),
                "root is the only user, and Postgres does not run as root",
            ),
            (
                format!(r#"{{"type": "service", "host": "redis", "port": 6379, "image": "{image}"}}"#),
                "no network of its own that a server can listen on",
            ),
        ] {
            let list: Json = serde_json::from_str(&format!("[{fixture}]")).expect("JSON");
            let list = fixtures(Some(&list), &[]).expect("a fixture");
            run_in(Boundary::Vm, &list).expect("a VM");
            let error = run_in(Boundary::Jail, &list).expect_err("no jail");
            assert_eq!(error.code(), "FX_NO_SANDBOX");
            let error = error.to_string();
            let where_to = "Run the check on a host with KVM or HVF.";
            assert!(error.contains(why) && error.contains(where_to), "{error}");
        }
        run_in(Boundary::Jail, &[]).expect("a run with no fixture");
    }
}
