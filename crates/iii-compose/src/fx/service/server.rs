// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The services of a run: a VM for each one, from its own image.
//!
//! ```text
//! worker VM ──redis:6379──► forward ──► Proxy (host) ──► Relay ◄── nc ── the VM of redis
//! service VM ─redis:6379──► forward ──► a second Proxy ──► the same Relay
//! ```
//!
//! The image is of another one, and the check does not trust it. Its VM reaches the relay and the
//! other services of the run, and nothing else: no engine, no network.
//!
//! What a step shows ([`Services::step`]):
//!
//! ```text
//! a connection of the worker, or its bytes on an open one   the worker used host:port
//! only bytes of the server, or of another service           not clear whose they are
//! a use while no case runs (a heartbeat, late work)         not clear, for the whole run
//! ```
//!
//! In a case with the service in its `down`, the connections close and a new one ends at once. The
//! server goes on: after the case it answers again, with the same data. The step waits for the
//! client to connect again, so that this is of its case.
//!
//! What is not clear keeps a function `declared` when no type of it has that address (see
//! `databases`).

use std::sync::Arc;
use std::time::Duration;

use iii_sandbox_contract::{NetworkForward, NetworkMode};
use serde::Deserialize;

use super::proxy::{CONNECTIONS_MAX, Proxy};
use super::{Fixture, TYPE};
use crate::fx::error::FxError;
use crate::fx::gate::Payload;
use crate::fx::mocks::Destination;
use crate::fx::postgres::relay::{self, Relay};
use crate::fx::report::Progress;
use crate::fx::run::{DbSeen, Flow};
use crate::fx::stack::Stack;
use crate::fx::vm::{Exec, MEMORY_MB, STATE, Size, Vm, quote};

/// The VM of a service. A server uses what it needs of the memory: MySQL 8.4 about 750 MB.
const SIZE: Size = Size {
    cpus: Some(2),
    memory_mb: MEMORY_MB,
};
const LOOK: &str = include_str!("image.sh");
const START: &str = include_str!("start.sh");
const READY: &str = include_str!("ready.sh");
const RELAY: &str = include_str!("relay.sh");
/// What the image says of its command: the adapter writes it.
const IMAGE_CONFIG: &str = "/.oci-config.json";
/// The way of `relay.sh` in the image: `nc`, `bash`, or nothing.
const WAY: &str = r#"case "$(nc 2>&1)" in *BusyBox*"-e "*) echo nc ;; *) command -v bash ;; esac"#;

/// A short command.
const SHORT: Duration = Duration::from_secs(30);
/// From the start of the command to the open port.
const START_LIMIT: Duration = Duration::from_secs(180);
/// [`READY`] looks some times less than one each 0.2 s.
const START_TRIES: u64 = START_LIMIT.as_millis() as u64 / 210;
/// The one of an image that names none.
const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The exit code of a process that the kernel killed: in this VM, for its memory.
const KILLED: &str = "137";

/// Why a check with a service does not run in a jail.
pub const NO_JAIL: &str = "the `service` of the `fixtures` of cases.json needs a VM: this check \
runs in a jail, which has no network of its own that a server can listen on, and root as its only \
user. Run the check on a host with KVM or HVF.";

/// The services of a run. With none it does nothing.
#[derive(Default)]
pub struct Services {
    list: Vec<Service>,
    /// For the author. No grade needs them.
    pub warnings: Vec<String>,
}

struct Service {
    at: Destination,
    relay: Arc<Relay>,
    /// What the worker under test dials.
    worker: Proxy,
    /// What the other services dial.
    peers: Proxy,
    vm: Option<Vm>,
    /// The worker used it in the last step: bytes that come after it can be the answer.
    asked: bool,
    /// Something went through while no case ran.
    late: bool,
    /// It does not answer in this step.
    down: bool,
}

/// What the services saw in a step.
#[derive(Debug, Default)]
pub struct Seen {
    /// The ones that the worker used.
    pub flows: Vec<Flow>,
    /// The ones that it used while they were down: nobody saw a statement or a request.
    pub tried: Vec<Flow>,
    /// The ones that something used, with what is of no function for sure.
    pub services: Vec<DbSeen>,
}

impl Services {
    /// Starts each service in its VM, all at a time.
    pub async fn start(
        stack: &Stack,
        fixtures: &[Fixture],
        progress: &Progress,
    ) -> Result<Services, FxError> {
        let mut list = Vec::new();
        for fixture in fixtures {
            list.push(Service::new(&fixture.destination).await?);
        }
        let starts = list.iter().zip(fixtures).map(|(service, fixture)| {
            let others = list.iter().filter(|other| other.at != service.at);
            let forwards = others.map(|other| forward(&other.at, &other.peers));
            service.start(stack, fixture, forwards.collect(), progress)
        });
        let started = futures::future::try_join_all(starts).await?;
        let mut warnings = Vec::new();
        for (service, (vm, warning)) in list.iter_mut().zip(started) {
            service.vm = Some(vm);
            warnings.extend(warning);
        }
        Ok(Services { list, warnings })
    }

    /// The forwards of the network of the worker, for all of its run.
    pub fn forwards(&self) -> Vec<NetworkForward> {
        let of = |service: &Service| forward(&service.at, &service.worker);
        self.list.iter().map(of).collect()
    }

    /// Whether `flow` is a connection to a service: [`Services::look`] says which step has it.
    pub fn has(&self, flow: &Flow) -> bool {
        let is_at = |at: &Destination| at.host == flow.host && at.port == flow.port;
        flow.protocol == "tcp"
            && flow.action == "forwarded"
            && self.list.iter().any(|service| is_at(&service.at))
    }

    /// Starts a step: what went through since the last one is of no case. `down`: the services
    /// that do not answer in it.
    pub async fn open(&mut self, down: &[String]) {
        for service in &mut self.list {
            service.between();
            service.down = down.contains(&service.at.to_string());
            if service.down {
                tokio::join!(service.worker.down(), service.peers.down());
            }
        }
    }

    /// Before the end of a step: the services that were down answer again, and a client can connect
    /// again in the same step.
    pub async fn up(&mut self) -> Result<(), FxError> {
        self.settle().await?;
        let down = self.list.iter().filter(|service| service.down);
        futures::future::join_all(
            down.map(|service| futures::future::join(service.worker.up(), service.peers.up())),
        )
        .await;
        Ok(())
    }

    /// What went through since the last look, or since the start of the step.
    pub async fn look(&mut self) -> Result<Seen, FxError> {
        self.settle().await?;
        let mut seen = Seen::default();
        for service in &mut self.list {
            service.look(&mut seen);
        }
        Ok(seen)
    }

    /// After the last case: the services with a use while no case ran. An error when a server
    /// ended on the way: the cases after its end say nothing.
    pub async fn left(&mut self, stack: &Stack) -> Result<Vec<DbSeen>, FxError> {
        self.settle().await?;
        let mut late = Vec::new();
        for service in &mut self.list {
            service.between();
            service.is_up(stack).await?;
            if service.late {
                late.push(in_use(&service.at, [LATE]));
            }
        }
        Ok(late)
    }

    /// Closes the connections and stops the VMs.
    pub async fn stop(&mut self, stack: &Stack) {
        let vms: Vec<Vm> = self
            .list
            .drain(..)
            .filter_map(|service| service.vm)
            .collect();
        futures::future::join_all(vms.iter().map(|vm| vm.stop(stack))).await;
    }

    async fn settle(&self) -> Result<(), FxError> {
        let proxies = self.list.iter().flat_map(|s| [&s.worker, &s.peers]);
        futures::future::join_all(proxies.map(Proxy::settle)).await;
        for service in &self.list {
            if service.worker.is_crowded() || service.peers.is_crowded() {
                return Err(FxError::bad(format!(
                    "more than {CONNECTIONS_MAX} connections at a time to the service {}: this is \
                     the most.",
                    service.at
                )));
            }
        }
        Ok(())
    }
}

/// The texts of `not_seen`, after the address of the service: the same in each check.
pub(crate) const LATE: &str =
    "was in use while no case ran (a heartbeat, a loop, or work after the answer)";
const TOLD: &str = "sent bytes in a case where the worker asked for none";
const PEER: &str = "was in use by another service in a case";

/// `at` was in use. A service has no tables; a peer is a service for the grades.
pub(crate) fn in_use<'t>(at: &Destination, unclear: impl IntoIterator<Item = &'t str>) -> DbSeen {
    let unexplained: Vec<String> = unclear.into_iter().map(str::to_string).collect();
    DbSeen {
        engine: TYPE.into(),
        host: at.host.clone(),
        port: at.port,
        complete: unexplained.is_empty(),
        unexplained,
        ..DbSeen::default()
    }
}

fn forward(at: &Destination, proxy: &Proxy) -> NetworkForward {
    NetworkForward {
        name: at.host.clone(),
        port: at.port,
        to_port: proxy.port,
    }
}

fn failed(message: String) -> FxError {
    FxError::NoSandbox(message)
}

/// What the adapter says of an image with no folder `bin`.
const NO_BIN: &str = "bin/ is missing";

fn no_shell(name: &str, image: &str, error: &dyn std::fmt::Display) -> FxError {
    FxError::bad(format!(
        "the service {name}: the check starts it with /bin/sh, and {image} has none that works. {error}"
    ))
}

/// What the image runs, as its config says it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Image {
    config: ImageConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ImageConfig {
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    working_dir: Option<String>,
}

impl ImageConfig {
    /// The words of the server of `fixture`, as a container runs it: its entry point, and the
    /// `command` in the place of its `CMD`. None: it has no command.
    fn words(&self, fixture: &Fixture) -> Option<Vec<String>> {
        let command = match fixture.command.as_slice() {
            [] => self.cmd.as_deref().unwrap_or_default(),
            command => command,
        };
        let entry = self.entrypoint.as_deref().unwrap_or_default();
        let words: Vec<String> = entry.iter().chain(command).cloned().collect();
        (!words.is_empty()).then_some(words)
    }

    /// The script that starts the server, with no variable of the VM. A name in an env can be none
    /// of a shell, as `discovery.type`: `env` takes each one, and the last one of a name counts.
    fn script(&self, fixture: &Fixture) -> Option<String> {
        let words = self.words(fixture)?;
        let dir = self.working_dir.as_deref().filter(|dir| !dir.is_empty());
        let own = self.env.as_deref().unwrap_or_default();
        let host = &fixture.destination.host;
        let base = ["HOME=/root".into(), PATH.into(), format!("HOSTNAME={host}")];
        let env = base
            .into_iter()
            .chain(own.iter().filter(|pair| pair.contains('=')).cloned())
            .chain(
                fixture
                    .env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}")),
            );
        let line: Vec<String> = env.chain(words).map(|word| quote(&word)).collect();
        Some(format!(
            "state={STATE}\nhost={}\ndir={}\nset -- env -i {}\n{START}",
            quote(host),
            quote(dir.unwrap_or("/")),
            line.join(" ")
        ))
    }
}

impl Service {
    async fn new(at: &Destination) -> Result<Service, FxError> {
        let bad = |error| failed(format!("the listener of the service {}: {error}", at));
        let relay = Arc::new(Relay::start().await.map_err(bad)?);
        Ok(Service {
            at: at.clone(),
            worker: Proxy::start(relay.clone(), at.port).await.map_err(bad)?,
            peers: Proxy::start(relay.clone(), at.port).await.map_err(bad)?,
            relay,
            vm: None,
            asked: false,
            late: false,
            down: false,
        })
    }

    /// Its VM, with the server on its port. `others`: the other services.
    async fn start(
        &self,
        stack: &Stack,
        fixture: &Fixture,
        others: Vec<NetworkForward>,
        progress: &Progress,
    ) -> Result<(Vm, Option<String>), FxError> {
        let name = self.at.to_string();
        progress.working(&name, "starting its VM").await;
        let vm = Vm::create(stack, &name, &fixture.image_key(), SIZE)
            .await
            .map_err(|error| match error.to_string() {
                // An image with no folder `bin`: the adapter says that it is one of another platform.
                text if text.contains(NO_BIN) => no_shell(&name, &fixture.image, &text),
                text => failed(format!(
                    "the service {name} runs in {}: {text}",
                    fixture.image
                )),
            })?;
        match self.start_in(&vm, stack, fixture, others, progress).await {
            Ok(warning) => {
                progress.done(&name, "ready").await;
                Ok((vm, warning))
            }
            Err(error) => {
                progress.failed(&name, "not ready").await;
                // When this stop fails, the cleanup of the stack stops it.
                let _ = vm.stop(stack).await;
                Err(error)
            }
        }
    }

    /// Gives a warning for the author when the server is ready with less than its image has.
    async fn start_in(
        &self,
        vm: &Vm,
        stack: &Stack,
        fixture: &Fixture,
        others: Vec<NetworkForward>,
        progress: &Progress,
    ) -> Result<Option<String>, FxError> {
        let name = self.at.to_string();
        let image = &fixture.image;
        // Before anything of the image runs.
        vm.policy(stack, NetworkMode::Observe, vec![self.relay.port], others)
            .await?;
        let look = format!("state={STATE}\nconfig={IMAGE_CONFIG}\n{LOOK}");
        let told = vm.exec(stack, &look, SHORT).await;
        let told = told.map_err(|error| no_shell(&name, image, &error))?;
        let (missing, config) = told.stdout.split_once('\n').unwrap_or_default();
        let bare = (!missing.is_empty()).then(|| {
            format!(
                "the service {name}: {image} has no `{missing}` that works. The check needs it to copy \
                 the folders of the image below /run and /tmp into its VM, and they are not there."
            )
        });
        let config: Image = serde_json::from_str(config)
            .map_err(|error| failed(format!("the config of {image}: {error}")))?;
        let script = config.config.script(fixture).ok_or_else(|| {
            FxError::bad(format!(
                "the service {name}: {image} has no command of its own. Give it a `command`."
            ))
        })?;
        for file in &fixture.files {
            vm.write(stack, &file.at, Payload::fixture(&file.content))
                .await?;
        }
        progress.working(&name, "starting its server").await;
        let started = vm.exec(stack, &script, SHORT).await?;
        if !started.ok() {
            return Err(failed(format!(
                "the service {name} did not start: {}",
                started.output().trim()
            )));
        }
        let ready = self.wait_ready(vm, stack).await;
        ready.map_err(|error| match (error, &bare) {
            (FxError::BadRequest(error), Some(bare)) => FxError::bad(format!("{error}\n{bare}")),
            (error, _) => error,
        })?;
        self.start_relay(vm, stack, image).await?;
        Ok(bare)
    }

    /// [`READY`] for the port of the fixture.
    async fn listens(&self, vm: &Vm, stack: &Stack, tries: u64) -> Result<Exec, FxError> {
        let head = format!("state={STATE}\nport={}\ntries={tries}\n", self.at.port);
        let limit = START_LIMIT + SHORT;
        vm.exec(stack, &format!("{head}{READY}"), limit).await
    }

    /// Waits for a socket that listens on the port of the fixture.
    async fn wait_ready(&self, vm: &Vm, stack: &Stack) -> Result<(), FxError> {
        let ready = self.listens(vm, stack, START_TRIES).await?;
        if ready.ok() {
            return Ok(());
        }
        if ready.code == Some(4) {
            return self.is_up_in(vm, stack, "at its start").await;
        }
        let ended = match self.ended(vm, stack).await?.as_str() {
            "" => String::new(),
            code => format!(" Its command ended with the code {code}."),
        };
        Err(FxError::bad(format!(
            "the service {} did not listen on its port in {} s. It must listen on all addresses \
             of its VM (0.0.0.0), not only on one of them.{ended}{}",
            self.at,
            START_LIMIT.as_secs(),
            log_of(vm, stack).await
        )))
    }

    /// Starts the guest side of the relay, and waits for its control connection.
    async fn start_relay(&self, vm: &Vm, stack: &Stack, image: &str) -> Result<(), FxError> {
        let name = self.at.to_string();
        let way = vm.exec(stack, WAY, SHORT).await?.stdout;
        let (way, shell) = match way.trim() {
            "nc" => ("nc", "/bin/sh"),
            path if path.starts_with('/') => ("bash", path),
            _ => {
                return Err(FxError::bad(format!(
                    "the service {name}: {image} has no `nc` of BusyBox and no `bash`, and the \
                     check needs one of them to connect to its server. An image on Alpine or \
                     Debian has one."
                )));
            }
        };
        let script = format!("{STATE}/relay.sh");
        let log = format!("{STATE}/relay.log");
        vm.write(stack, &script, Payload::made(RELAY)).await?;
        let start = format!(
            "while read -r key host _; do [ \"$key\" = nameserver ] && break; done < /etc/resolv.conf\n\
             export {}={}\ntrap '' HUP\n{} {script} {way} \"$host\" {} > {log} 2>&1 < /dev/null &",
            relay::TOKEN_ENV,
            self.relay.token,
            quote(shell),
            self.relay.port
        );
        vm.exec(stack, &start, SHORT).await?;
        if self.relay.up(SHORT).await {
            return Ok(());
        }
        let log = vm.exec(stack, &format!("cat {log}"), SHORT).await;
        let log = log.map(|done| done.output()).unwrap_or_default();
        Err(failed(format!(
            "the VM of the service {name} does not reach the check. {}",
            log.trim()
        )))
    }

    /// What went through while no case ran.
    fn between(&mut self) {
        let (worker, peers) = (self.worker.take(), self.peers.take());
        // The answer to the last step can come late.
        self.late |= worker.is_use() || peers.any() || (worker.told > 0 && !self.asked);
    }

    fn look(&mut self, seen: &mut Seen) {
        let (worker, peers) = (self.worker.take(), self.peers.take());
        self.asked = worker.is_use();
        let (into, action) = match self.down {
            true => (&mut seen.tried, "down"),
            false => (&mut seen.flows, "forwarded"),
        };
        let mut unclear = Vec::new();
        if self.asked {
            into.push(Flow {
                protocol: "tcp".into(),
                host: self.at.host.clone(),
                port: self.at.port,
                action: action.into(),
                count: worker.connections,
            });
        } else if worker.told > 0 {
            unclear.push(TOLD);
        }
        if peers.any() {
            unclear.push(PEER);
        }
        if self.asked || !unclear.is_empty() {
            seen.services.push(in_use(&self.at, unclear));
        }
    }

    /// After the last case. The exit code is not enough: a server can also end with 0.
    async fn is_up(&self, stack: &Stack) -> Result<(), FxError> {
        let Some(vm) = &self.vm else { return Ok(()) };
        self.is_up_in(vm, stack, "in the run").await?;
        if self.listens(vm, stack, 1).await?.ok() {
            return Ok(());
        }
        Err(FxError::bad(format!(
            "the service {} ended in the run: nothing listens on its port.{}",
            self.at,
            log_of(vm, stack).await
        )))
    }

    /// The exit code of the command of the server, or nothing when it goes on.
    async fn ended(&self, vm: &Vm, stack: &Stack) -> Result<String, FxError> {
        let read = format!("if [ -s {STATE}/service.exit ]; then cat {STATE}/service.exit; fi");
        let code = vm.exec(stack, &read, SHORT).await?.stdout;
        Ok(code.trim().to_string())
    }

    /// An error when the command ended, and not with 0: that one can leave its server behind.
    async fn is_up_in(&self, vm: &Vm, stack: &Stack, when: &str) -> Result<(), FxError> {
        let code = self.ended(vm, stack).await?;
        let code = code.as_str();
        if matches!(code, "" | "0") {
            return Ok(());
        }
        let memory = if code == KILLED {
            format!(
                " Its VM has {} MB of memory, and the files that it writes are in it too.",
                SIZE.memory_mb
            )
        } else {
            String::new()
        };
        Err(FxError::bad(format!(
            "the service {} ended {when}, with the code {code}.{memory}{}",
            self.at,
            log_of(vm, stack).await
        )))
    }
}

/// The last lines of the server.
async fn log_of(vm: &Vm, stack: &Stack) -> String {
    match vm.tail(stack, &format!("{STATE}/service.log")).await {
        log if log.is_empty() => " It printed nothing.".into(),
        log => format!("\n{log}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(command: &[&str], env: &[(&str, &str)]) -> Fixture {
        let env = env.iter().map(|(a, b)| (a.to_string(), b.to_string()));
        Fixture {
            destination: Destination {
                host: "redis".into(),
                port: 6379,
            },
            image: "redis".into(),
            env: env.collect(),
            command: command.iter().map(|word| word.to_string()).collect(),
            files: Vec::new(),
        }
    }

    fn image(config: &str) -> ImageConfig {
        let image: Image = serde_json::from_str(config).expect("a config");
        image.config
    }

    #[test]
    fn the_server_starts_as_a_container_does() {
        let redis = image(
            r#"{"architecture": "amd64", "config": {"Entrypoint": ["entry.sh"], "Cmd": ["redis-server"],
                "Env": ["PATH=/bin", "bad"], "WorkingDir": "/data", "Labels": null}}"#,
        );
        let plain = fixture(&[], &[]);
        assert_eq!(
            redis.words(&plain).expect("words"),
            ["entry.sh", "redis-server"]
        );
        // `command` is in the place of `CMD`, and not of the entry point.
        let own = fixture(
            &["redis-server", "--save", ""],
            &[("discovery.type", "it's")],
        );
        assert_eq!(
            redis.words(&own).expect("words"),
            ["entry.sh", "redis-server", "--save", ""]
        );
        let script = redis.script(&own).expect("a script");
        let head: Vec<&str> = script.lines().take(4).collect();
        assert_eq!(
            head,
            [
                "state=/run/.iii-fx",
                "host='redis'",
                "dir='/data'",
                r"set -- env -i 'HOME=/root' 'PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin' 'HOSTNAME=redis' 'PATH=/bin' 'discovery.type=it'\''s' 'entry.sh' 'redis-server' '--save' ''",
            ]
        );
        // An image with nothing to start.
        let empty = image(r#"{"config": {"Entrypoint": null, "Cmd": null}}"#);
        assert_eq!(empty.words(&plain), None);
        assert_eq!(empty.words(&own).expect("words").len(), 3);
        assert_eq!(image("{}").words(&plain), None);
    }

    /// The scripts of the VM, on this host: the port that is open, and a server that ends.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_is_ready_when_it_listens_on_all_addresses() {
        let state = tempfile::tempdir().expect("a folder");
        let ready = |port: u16, tries: u32| {
            let head = format!(
                "state={}\nport={port}\ntries={tries}\n",
                quote(&state.path().to_string_lossy())
            );
            let done = std::process::Command::new("sh")
                .args(["-c", &format!("{head}{READY}")])
                .status()
                .expect("sh");
            done.code().expect("a code")
        };
        let port = |socket: &std::net::TcpListener| socket.local_addr().expect("an address").port();
        let bind = |at: &str| std::net::TcpListener::bind((at, 0)).expect("a socket");
        let (open, inner) = (bind("0.0.0.0"), bind("127.0.0.1"));
        assert_eq!(ready(port(&open), 1), 0);
        // The first server of an image, which makes the data.
        assert_eq!(ready(port(&inner), 2), 5);
        // The relay connects to 127.0.0.1: it does not reach a server on one other address.
        let other = bind("127.0.0.2");
        assert_eq!(ready(port(&other), 2), 5);
        let both = std::net::TcpListener::bind(("127.0.0.1", port(&other)));
        if both.is_ok() {
            assert_eq!(ready(port(&other), 1), 0);
        }
        for all in ["::", "::ffff:0.0.0.0"] {
            if let Ok(six) = std::net::TcpListener::bind((all, 0)) {
                assert_eq!(ready(port(&six), 1), 0, "{all}");
            }
        }
        let end = |code: &str| std::fs::write(state.path().join("service.exit"), code);
        // A command that ends with 0 can leave its server behind.
        end("0\n").expect("a file");
        assert_eq!(ready(port(&inner), 2), 5);
        assert_eq!(ready(port(&open), 1), 0);
        end("1\n").expect("a file");
        assert_eq!(ready(port(&inner), 100), 4);
    }

    /// The guest side of the relay, on this host: with bash, and with `nc` of BusyBox when the host has it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_worker_sees_that_the_server_ended_the_connection() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};
        let state = tempfile::tempdir().expect("a folder");
        let script = state.path().join("relay.sh");
        std::fs::write(&script, RELAY).expect("the script");
        let limit = Some(Duration::from_secs(10));
        let accept = |of: &TcpListener| {
            let (stream, _) = of.accept().expect("a connection");
            stream.set_read_timeout(limit).expect("a limit");
            stream
        };
        // It reads no more than the line.
        let line = |mut of: &TcpStream| {
            let mut out = String::new();
            let mut one = [0];
            while !out.ends_with('\n') {
                of.read_exact(&mut one).expect("a line");
                out.push(one[0] as char);
            }
            out
        };
        let listen = || TcpListener::bind(("127.0.0.1", 0)).expect("a socket");
        let port = |of: &TcpListener| of.local_addr().expect("an address").port();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let busybox = std::env::split_paths(&path).map(|folder| folder.join("busybox"));
        let mut ways = vec!["bash"];
        if let Some(busybox) = busybox.into_iter().find(|file| file.exists()) {
            for name in ["sh", "nc", "cat", "sleep"] {
                std::os::unix::fs::symlink(&busybox, state.path().join(name)).expect("a link");
            }
            ways.push("nc");
        }
        for way in ways {
            let (host, server) = (listen(), listen());
            let mut command = match way {
                "nc" => std::process::Command::new(state.path().join("sh")),
                _ => std::process::Command::new("bash"),
            };
            if way == "nc" {
                command.env("PATH", state.path());
            }
            let port_of_host = port(&host).to_string();
            let mut relay = command
                .arg(&script)
                .args([way, "127.0.0.1", &port_of_host])
                .env(relay::TOKEN_ENV, "token")
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("the relay");
            let mut control = accept(&host);
            assert_eq!(line(&control), "token 0\n", "{way}");
            let mut connect = |id: u32| {
                writeln!(control, "{id} {}", port(&server)).expect("the relay reads");
                let worker = accept(&host);
                assert_eq!(line(&worker), format!("token {id}\n"), "{way}");
                (worker, accept(&server))
            };
            // The server answers and closes.
            let (mut worker, of_server) = connect(1);
            worker.write_all(b"ask\n").expect("the relay reads");
            let mut read = BufReader::new(of_server);
            let mut asked = String::new();
            read.read_line(&mut asked).expect("the question");
            assert_eq!(asked, "ask\n", "{way}");
            read.get_mut()
                .write_all(b"answer")
                .expect("the relay reads");
            drop(read);
            let mut answer = String::new();
            worker.read_to_string(&mut answer).expect("the answer");
            assert_eq!(answer, "answer", "{way}");
            // The server resets: Linux does that for a socket that closes with bytes that nobody read.
            let (mut worker, of_server) = connect(2);
            worker.write_all(b"ask\n").expect("the relay reads");
            of_server.peek(&mut [0]).expect("the question");
            let start = std::time::Instant::now();
            drop(of_server);
            let end = worker.read(&mut [0]);
            let time = start.elapsed();
            assert!(
                time < Duration::from_secs(2),
                "{way}: {end:?} after {time:?}"
            );
            assert!(!matches!(end, Ok(1..)), "{way}: {end:?}");
            relay.kill().expect("the relay");
            relay.wait().expect("the relay");
        }
    }

    async fn service() -> (Services, tokio::net::TcpStream, tokio::net::TcpStream) {
        let at = Destination {
            host: "redis".into(),
            port: 6379,
        };
        let service = Service::new(&at).await.expect("a service");
        let dial = |port| tokio::net::TcpStream::connect(("127.0.0.1", port));
        let worker = dial(service.worker.port).await.expect("the proxy");
        let peer = dial(service.peers.port).await.expect("the proxy");
        let services = Services {
            list: vec![service],
            ..Services::default()
        };
        (services, worker, peer)
    }

    fn why(seen: &[DbSeen]) -> Vec<&str> {
        assert!(seen.iter().all(|db| db.engine == TYPE));
        assert!(
            seen.iter()
                .all(|db| db.complete == db.unexplained.is_empty())
        );
        let texts = seen.iter().flat_map(|db| &db.unexplained);
        texts.map(String::as_str).collect()
    }

    #[tokio::test]
    async fn a_step_says_who_used_a_service() {
        let (mut services, _worker, _peer) = service().await;
        // Two connections: of the worker, and of another service.
        services.list[0].worker.came().await;
        services.list[0].peers.came().await;
        let seen = services.look().await.expect("a step");
        assert_eq!(seen.flows.len(), 1);
        assert_eq!(
            (seen.flows[0].host.as_str(), seen.flows[0].port),
            ("redis", 6379)
        );
        assert!(services.has(&seen.flows[0]));
        assert_eq!(why(&seen.services), [PEER]);
        // Nothing: not a flow, and nothing that is not clear.
        services.open(&[]).await;
        let seen = services.look().await.expect("a step");
        assert!(seen.flows.is_empty() && seen.services.is_empty());
        assert!(!services.list[0].late);

        // Only of the worker: nothing that is not clear, and the check knows that it is a service.
        services.open(&[]).await;
        let _again = tokio::net::TcpStream::connect(("127.0.0.1", services.list[0].worker.port))
            .await
            .expect("the proxy");
        services.list[0].worker.came().await;
        let seen = services.look().await.expect("a step");
        assert_eq!((seen.flows.len(), seen.services.len()), (1, 1));
        assert_eq!(why(&seen.services), [""; 0]);

        // Between two cases: no flow of the next one, and the end says it.
        let _late = tokio::net::TcpStream::connect(("127.0.0.1", services.list[0].worker.port))
            .await
            .expect("the proxy");
        services.list[0].worker.came().await;
        services.open(&[]).await;
        let seen = services.look().await.expect("a step");
        assert!(seen.flows.is_empty() && seen.services.is_empty());
        assert!(services.list[0].late);
    }

    /// The next step is a plain one again.
    #[tokio::test]
    async fn the_use_of_a_service_that_is_down_is_only_a_try() {
        let (mut services, _worker, _peer) = service().await;
        for (down, count) in [(vec!["redis:6379".to_string()], (0, 1)), (vec![], (1, 0))] {
            services.open(&down).await;
            let _use = tokio::net::TcpStream::connect(("127.0.0.1", services.list[0].worker.port))
                .await
                .expect("the proxy");
            services.list[0].worker.came().await;
            let seen = services.look().await.expect("a step");
            assert_eq!((seen.flows.len(), seen.tried.len()), count, "{down:?}");
            assert_eq!(seen.services.len(), 1);
        }
    }

    #[test]
    fn a_service_is_no_other_flow() {
        let flow = |protocol: &str, host: &str, port, action: &str| Flow {
            protocol: protocol.into(),
            host: host.into(),
            port,
            action: action.into(),
            count: 1,
        };
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let (services, ..) = runtime.block_on(service());
        for (flow, own) in [
            (flow("tcp", "redis", 6379, "forwarded"), true),
            (flow("tcp", "redis", 6380, "refused"), false),
            (flow("tcp", "other", 6379, "forwarded"), false),
            (flow("udp", "redis", 6379, "refused"), false),
            (flow("tcp", "redis", 6379, "refused"), false),
        ] {
            assert_eq!(services.has(&flow), own, "{flow:?}");
        }
    }
}
