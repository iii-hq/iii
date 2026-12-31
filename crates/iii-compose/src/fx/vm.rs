// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! One worker in its own VM, as the `Vm` class of the demo, over the
//! ephemeral `sandbox::*` calls of the stack's adapter.
//!
//! ```text
//! create    sandbox::create {image, network: true, memory_mb, cpus, boundary}, 3 tries
//! upload    one tar.gz (sandbox::fs::write, a stream), then tar -xzf in /work, as the
//!           user of the guest (a jail maps one uid: a chown to another fails);
//!           the library worker-clients the same way, read-only, at its place from
//!           the worker folder: /worker-clients, or /work/worker-clients at the compose folder
//! disk      scan.sh in /run/.iii-fx: a listing of the disk, against the last one
//! install   policy allow; the install command, run with nohup and polled
//! start     policy observe (the engine's port open); nohup <start> > worker.log
//! a step    its flows (sandbox::network::events), the disk, the coverage
//! stop      sandbox::stop {wait}
//! ```
//!
//! [`Measure`] is the coverage of the worker under test: the files and the
//! env of its tool in the VM, and a snapshot after each step, whose archives
//! come back with `sandbox::fs::read`. A Rust worker reads its own coverage:
//! its install adds the LLVM tools of its Rust, and each snapshot sends the
//! `llvm-cov export` of its binary.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use iii_fx_coverage::{
    HostCoverage, Ran, Snapshot, Tool, confirm_command, install_command, mark_command,
    prepare_command, read_manifest, snapshot_command, snapshot_failure, start_env, vm_files,
};
use iii_sandbox_contract::{NetworkForward, NetworkMode, NetworkPolicy, NetworkSetRequest};
use iii_sdk::InputStream;
use iii_sdk::protocol::StreamChannelRef;
use regex::Regex;
use serde_json::{Value, json};

use super::build;
use super::builder::VM_ENV;
use super::clients::Alias;
use super::error::FxError;
use super::faults::program::Supervisor;
use super::gate::{Body, Payload, Token};
use super::mocks::FileMock;
use super::placed::Placed;
use super::run::FileChange;
use super::stack::{
    Flows, NetworkReader, OWN_ADDRESSES, Stack, addresses_in, answers_for, flows_of,
};

/// The folder of the check in the VM. The disk listing skips it.
pub const STATE: &str = "/run/.iii-fx";
/// The token of a worker for the engine: its SDK sends it on each connection.
const TOKEN_ENV: &str = "III_TOKEN";
/// Where the start of a worker reads the token, once.
const TOKEN_FILE: &str = "/run/.iii-fx/token";
/// The folder of the worker in the VM.
pub const WORK: &str = "/work";

/// The guest RAM cap: the root is a tmpfs, so uploads and installs use it.
pub const MEMORY_MB: u32 = 2048;

/// The vCPUs and the memory of a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    /// None: the adapter's default.
    pub cpus: Option<u32>,
    pub memory_mb: u32,
}

impl Size {
    /// The VM of a worker of the run.
    pub const WORKER: Size = Size {
        cpus: None,
        memory_mb: MEMORY_MB,
    };
}
const CREATE_TRIES: u32 = 3;
/// The first create pulls the image.
const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
/// Under the adapter's `max_exec_timeout_ms` (300 s).
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(240);
/// A short command.
const SHORT: Duration = Duration::from_secs(30);
/// An install, polled.
pub const INSTALL_LIMIT: Duration = Duration::from_secs(900);
/// Before each new try of a failed download of the coverage tools. Each run of a check downloads
/// them, so a server or a name that is away for a moment does not end a check of an hour.
const DOWNLOAD_PAUSES: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(40),
];
const POLL: Duration = Duration::from_secs(1);
const STOP: Duration = Duration::from_secs(60);
/// The network record has an event once the packet arrives.
const FLOW_DELAY: Duration = Duration::from_millis(250);
const SNAPSHOT_TRIES: u32 = 3;
const LOG_LINES: usize = 20;

/// Prints what changed on the disk since its last run: C (created), M
/// (changed) or D (deleted), a tab, and the path. It compares two listings, so
/// it sees writes and not reads. The demo's `scan.sh`, with the status of `find` checked.
pub const SCAN: &str = r#"#!/bin/sh
state=/run/.iii-fx
tab=$(printf '\t')
# Not a pipe: sh gives the status of its last command. A file deleted on the way is no error.
find / /tmp /run /dev/shm -xdev -ignore_readdir_race \( -path "$state" -prune \) -o \
  \( -type f -o -type l -o -type d \) -printf '%p\t%y\t%C@\t%s\n' > "$state/found" 2>/dev/null || exit 1
LC_ALL=C sort -u -t "$tab" -k1,1 "$state/found" > "$state/new" || exit 1
if [ -f "$state/old" ]; then
  awk -F '\t' '
    NR == FNR { kind[$1] = $2; mark[$1] = $3 FS $4; next }
    !($1 in kind) { print ($2 == "d" ? "F" : "C") "\t" $1; next }
    { if ($2 != "d" && mark[$1] != $3 FS $4) print "M\t" $1; delete kind[$1] }
    END { for (path in kind) print "D\t" path }
  ' "$state/old" "$state/new" > "$state/delta" || exit 1
  LC_ALL=C sort -t "$tab" -k2 "$state/delta" || exit 1
elif [ "$1" != first ]; then
  # With no base nobody knows what the step changed.
  echo 'the last listing of the disk is gone: the worker removed it' >&2
  exit 1
fi
# A failed listing keeps the last one: its changes come in the next.
mv "$state/new" "$state/old"
"#;

/// The listing of the disk with the script in `state`: its output, only when
/// it did not fail. Only the first one can have no last listing.
fn listing(state: &str, is_first: bool) -> String {
    format!(
        "sh {state}/scan.sh{} > {changes} && cat {changes}",
        if is_first { " first" } else { "" },
        changes = quote(&format!("{state}/changes"))
    )
}

/// Writes the `.py` files of the last listing, links too, in `{state}/sources`.
fn python_sources(state: &str) -> String {
    format!(
        "awk -F '\\t' '$2 != \"d\" && $1 ~ /\\.py$/ {{ print $1 }}' {old} > {sources}",
        old = quote(&format!("{state}/old")),
        sources = quote(&format!("{state}/sources")),
    )
}

/// The source of a cache that Python makes when it imports: `/a/m.py` for
/// `/a/__pycache__/m.cpython-312.pyc`, also with `.opt-1`, and whether the path is the temporary
/// name (`.pyc.<number>`) that Python renames to it. None for any other path.
fn source_of_cache(path: &str) -> Option<(String, bool)> {
    static CACHE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(.*/)__pycache__/([^/]+)\.(?:cpython-|pypy)[0-9]+t?(?:\.opt-[0-9]+)?",
            r"\.pyc(\.[0-9]+)?$",
        ))
        .expect("a regex")
    });
    let parts = CACHE.captures(path)?;
    let source = format!("{}{}.py", &parts[1], &parts[2]);
    Some((source, parts.get(3).is_some()))
}

/// `changes` without the writes that Python itself makes: the cache of a file of `sources`, and
/// the new `__pycache__` folder next to such a file, which Python makes before the cache. Any
/// other file with such a name stays.
pub fn without_python_caches(
    mut changes: Vec<FileChange>,
    sources: &BTreeSet<String>,
) -> Vec<FileChange> {
    let folders: BTreeSet<_> = sources.iter().map(|s| Path::new(s).parent()).collect();
    changes.retain(|change| {
        if change.detail == FOLDER_CREATED {
            let path = Path::new(&change.path);
            return !(path.ends_with("__pycache__") && folders.contains(&path.parent()));
        }
        let made = source_of_cache(&change.path).is_some_and(|(source, temporary)| {
            sources.contains(&source) && (change.access == "write" || temporary)
        });
        !made
    });
    changes
}

/// The guest tools that the listing, the upload and the coverage scripts use.
/// GNU `find`: the listing prints with `-printf`.
pub const TOOLS: &str = r#"missing=''
for t in find awk sort tar gzip sha256sum wc grep; do
  command -v "$t" >/dev/null 2>&1 || missing="$missing $t"
done
command -v find >/dev/null 2>&1 && { find / -maxdepth 0 -printf '' >/dev/null 2>&1 || missing="$missing find(GNU)"; }
[ -z "$missing" ] || { echo "missing:$missing"; exit 3; }"#;

/// What an exec gave back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exec {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// The adapter cut the stdout at its cap.
    pub truncated: bool,
}

impl Exec {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// Its stdout, then its stderr.
    pub fn output(&self) -> String {
        let mut text = self.stdout.clone();
        if !self.stderr.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&self.stderr);
        }
        text
    }
}

/// One worker's VM.
pub struct Vm {
    pub name: String,
    pub id: String,
    /// The port of the host that the worker dials as its engine, when it is not the one of the
    /// engine: see [`super::call_faults`].
    pub dials: Option<u16>,
    /// The host, as the guest sees it: its nameserver.
    gateway: String,
    /// The name of the machine.
    hostname: String,
    /// The addresses of its interfaces, and the ones that the resolver gave for its name.
    addresses: BTreeSet<IpAddr>,
    network: NetworkReader,
    /// In a run with `loopback`: what sees the connections on it.
    pub loopback: Option<Arc<Supervisor>>,
    /// Python: the `.py` files on its disk before its start.
    python_sources: BTreeSet<String>,
}

fn sandbox_error(what: String) -> FxError {
    FxError::NoSandbox(what)
}

impl Vm {
    /// A VM with a network, for `name`. The stack stops it on its cleanup.
    pub async fn create(stack: &Stack, name: &str, image: &str, size: Size) -> Result<Vm, FxError> {
        let mut request = json!({
            "image": image,
            "network": true,
            "memory_mb": size.memory_mb,
        });
        if let Some(cpus) = size.cpus {
            request["cpus"] = json!(cpus);
        }
        let boundary = stack.boundary();
        if let Some(boundary) = boundary {
            request["boundary"] = json!(boundary.as_str());
        }
        let mut last = String::new();
        for _ in 0..CREATE_TRIES {
            match stack
                .call("sandbox::create", request.clone(), CREATE_TIMEOUT)
                .await
            {
                Ok(created) => {
                    let Some(id) = created.get("sandbox_id").and_then(Value::as_str) else {
                        return Err(sandbox_error(format!(
                            "sandbox::create for `{name}` gave no sandbox_id: {created}"
                        )));
                    };
                    stack.vms().add(id);
                    if let Some(boundary) = boundary {
                        super::boundary::made(&created, boundary).map_err(|why| {
                            sandbox_error(format!("sandbox::create for `{name}`: {why}"))
                        })?;
                    }
                    return Ok(Vm {
                        name: name.to_string(),
                        id: id.to_string(),
                        dials: None,
                        gateway: String::new(),
                        hostname: String::new(),
                        addresses: BTreeSet::new(),
                        network: NetworkReader::new(id),
                        loopback: None,
                        python_sources: BTreeSet::new(),
                    });
                }
                Err(error) => last = error.to_string(),
            }
        }
        Err(sandbox_error(format!(
            "the VM of `{name}` did not start ({image} image): {last}"
        )))
    }

    /// `/bin/sh -c script`. An error of the call is [`FxError::NoSandbox`]; a
    /// command that fails is not an error here.
    pub async fn exec(
        &self,
        stack: &Stack,
        script: &str,
        timeout: Duration,
    ) -> Result<Exec, FxError> {
        let request = json!({
            "sandbox_id": self.id,
            "cmd": "/bin/sh",
            "args": ["-c", script],
            "timeout_ms": timeout.as_millis() as u64,
        });
        let reply = stack
            .call("sandbox::exec", request, timeout + Duration::from_secs(10))
            .await
            .map_err(|error| {
                sandbox_error(format!("an exec in the VM of `{}`: {error}", self.name))
            })?;
        let text = |key: &str| {
            let text = reply.get(key).and_then(Value::as_str).unwrap_or_default();
            stack.hide(text.to_string())
        };
        Ok(Exec {
            code: reply
                .get("exit_code")
                .and_then(Value::as_i64)
                .map(|code| code as i32),
            stdout: text("stdout"),
            stderr: text("stderr"),
            truncated: reply
                .get("stdout_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// An exec that must end with 0; else an error that says `what`.
    async fn must(&self, stack: &Stack, script: &str, what: &str) -> Result<Exec, FxError> {
        let done = self.exec(stack, script, EXEC_TIMEOUT).await?;
        if done.ok() {
            return Ok(done);
        }
        Err(failure(what, &self.name, &done))
    }

    /// Writes a file; its folders are made. Each byte of the host comes through the gate
    /// ([`super::gate`]).
    pub async fn write(&self, stack: &Stack, path: &str, content: Payload) -> Result<(), FxError> {
        let content = match content.body() {
            Body::Text(text) => Value::String(text),
            Body::Bytes(bytes) => serde_json::to_value(InputStream::from_bytes(bytes))
                .map_err(|error| sandbox_error(format!("a stream for {path}: {error}")))?,
        };
        let request = json!({
            "sandbox_id": self.id,
            "path": path,
            "parents": true,
            "content": content,
        });
        stack
            .call("sandbox::fs::write", request, EXEC_TIMEOUT)
            .await
            .map(drop)
            .map_err(|error| {
                sandbox_error(format!(
                    "cannot write {path} in the VM of `{}`: {error}",
                    self.name
                ))
            })
    }

    /// Reads a file through the stream of `sandbox::fs::read`, bound to the
    /// client of the check: the handler's own client is another engine's.
    pub async fn read(&self, stack: &Stack, path: &str) -> Result<Vec<u8>, FxError> {
        let failed = |error: &dyn std::fmt::Display| {
            sandbox_error(format!(
                "cannot read {path} in the VM of `{}`: {error}",
                self.name
            ))
        };
        let reply = stack
            .call(
                "sandbox::fs::read",
                json!({ "sandbox_id": self.id, "path": path }),
                EXEC_TIMEOUT,
            )
            .await
            .map_err(|error| failed(&error))?;
        let channel: StreamChannelRef = reply
            .get("content")
            .cloned()
            .ok_or_else(|| failed(&"no content"))
            .and_then(|content| serde_json::from_value(content).map_err(|e| failed(&e)))?;
        let stream = InputStream::from_ref(channel, stack.client()).map_err(|e| failed(&e))?;
        tokio::time::timeout(EXEC_TIMEOUT, stream.read_all())
            .await
            .map_err(|_| failed(&"the stream did not end"))?
            .map_err(|error| failed(&error))
    }

    /// The tools of the scripts are in the image.
    pub async fn check_tools(&self, stack: &Stack, image: &str) -> Result<(), FxError> {
        let done = self.exec(stack, TOOLS, SHORT).await?;
        if done.ok() {
            return Ok(());
        }
        Err(sandbox_error(format!(
            "the `{image}` image lacks tools that fx::check runs in its VM (GNU find, awk, \
             sort, tar, gzip, sha256sum): {}",
            done.output().trim()
        )))
    }

    /// Puts the files of a tar.gz in `dir`; `what` names it in an error.
    pub async fn upload_to(
        &self,
        stack: &Stack,
        archive: Payload,
        dir: &str,
        what: &str,
    ) -> Result<(), FxError> {
        let staged = format!("{STATE}/upload.tar.gz");
        self.write(stack, &staged, archive).await?;
        self.must(stack, &upload_script(&staged, dir), what)
            .await
            .map(drop)
    }

    /// Puts the files of the worker in `/work`, and reads the address of the host.
    pub async fn upload(&mut self, stack: &Stack, archive: Payload) -> Result<(), FxError> {
        self.upload_to(stack, archive, WORK, "the upload of the worker")
            .await?;
        let found = self
            .must(
                stack,
                "awk '/^nameserver/ {print $2; exit}' /etc/resolv.conf",
                "the address of the host",
            )
            .await?;
        self.gateway = found.stdout.trim().to_string();
        let hostname = self
            .must(stack, "cat /proc/sys/kernel/hostname", "the name of the VM")
            .await?;
        self.hostname = hostname.stdout.trim().to_string();
        let addresses = self
            .must(stack, OWN_ADDRESSES, "the addresses of the VM")
            .await?;
        self.addresses = addresses_in(&addresses.stdout).collect();
        if self.gateway.is_empty() {
            return Err(sandbox_error(format!(
                "the VM of `{}` has no nameserver in /etc/resolv.conf",
                self.name
            )));
        }
        Ok(())
    }

    /// Puts the library `worker-clients` of the project at `place` (see
    /// [`super::clients::guest_place`]), so a path from the worker folder
    /// (`../../worker-clients/javascript`, `./worker-clients/javascript`)
    /// reads the same files from `/work` as on the host. A linked library has
    /// a link at `alias` too ([`super::clients::alias_of`]). See [`library_script`]
    /// and [`library_outcome`].
    pub async fn upload_library(
        &self,
        stack: &Stack,
        archive: Payload,
        place: &str,
        alias: Option<&Alias>,
    ) -> Result<(), FxError> {
        let staged = format!("{STATE}/worker-clients.tar.gz");
        self.write(stack, &staged, archive).await?;
        let script = library_script(&staged, place, alias.map(|alias| alias.place.as_str()));
        let done = self.exec(stack, &script, EXEC_TIMEOUT).await?;
        library_outcome(&done, alias, &self.name)
    }

    /// The port of the host that the worker dials as its engine.
    pub fn engine_port(&self, stack: &Stack) -> u16 {
        self.dials.unwrap_or(stack.guest_port())
    }

    /// The URL of the engine of the check, as the guest reaches it.
    pub fn engine_url(&self, port: u16) -> String {
        format!("ws://{}:{port}", self.gateway)
    }

    /// The listing script and the first listing.
    pub async fn prepare_disk(&self, stack: &Stack) -> Result<(), FxError> {
        self.write(stack, &format!("{STATE}/scan.sh"), Payload::made(SCAN))
            .await?;
        self.must(stack, &listing(STATE, true), "the listing of the disk")
            .await
            .map(drop)
    }

    /// From here [`Vm::files`] leaves out the caches that Python makes of the `.py` files of the
    /// last listing: the worker's own, and those of its install and its image.
    pub async fn leave_out_python_caches(&mut self, stack: &Stack) -> Result<(), FxError> {
        self.must(
            stack,
            &python_sources(STATE),
            "the listing of the Python files",
        )
        .await?;
        let sources = self.read(stack, &format!("{STATE}/sources")).await?;
        self.python_sources = String::from_utf8_lossy(&sources)
            .lines()
            .map(str::to_string)
            .collect();
        Ok(())
    }

    /// What changed on the disk since the last listing.
    pub async fn files(&self, stack: &Stack) -> Result<Vec<FileChange>, FxError> {
        let changes = self.changes(stack).await?;
        Ok(without_python_caches(changes, &self.python_sources))
    }

    async fn changes(&self, stack: &Stack) -> Result<Vec<FileChange>, FxError> {
        let changes = format!("{STATE}/changes");
        let done = self
            .must(stack, &listing(STATE, false), "the listing of the disk")
            .await?;
        if !done.truncated {
            return Ok(changes_of(&done.stdout));
        }
        // Over the cap of an exec's output: the stream has no cap.
        let bytes = self.read(stack, &changes).await?;
        Ok(changes_of(&String::from_utf8_lossy(&bytes)))
    }

    pub async fn policy(
        &self,
        stack: &Stack,
        mode: NetworkMode,
        open_ports: Vec<u16>,
        forwards: Vec<NetworkForward>,
    ) -> Result<(), FxError> {
        let request = NetworkSetRequest {
            sandbox_id: self.id.clone(),
            policy: NetworkPolicy {
                mode,
                open_ports,
                forwards,
            },
        };
        let request = serde_json::to_value(request)
            .map_err(|error| sandbox_error(format!("a network policy: {error}")))?;
        stack
            .call("sandbox::network::set", request, SHORT)
            .await
            .map(drop)
            .map_err(|error| {
                sandbox_error(format!(
                    "the network policy of the VM of `{}`: {error}",
                    self.name
                ))
            })
    }

    /// Runs `script` in `/work` with `nohup`, and polls for its end: an exec
    /// that passes the adapter's timeout comes back with no output.
    pub async fn run_long(
        &self,
        stack: &Stack,
        name: &str,
        script: &str,
        limit: Duration,
    ) -> Result<Exec, FxError> {
        self.run_long_in(stack, name, WORK, script, limit).await
    }

    /// [`Vm::run_long`] in `dir`. Its output is in `<STATE>/<name>.log`.
    pub async fn run_long_in(
        &self,
        stack: &Stack,
        name: &str,
        dir: &str,
        script: &str,
        limit: Duration,
    ) -> Result<Exec, FxError> {
        let log = format!("{STATE}/{name}.log");
        let exit = format!("{STATE}/{name}.exit");
        let inner = format!(
            "cd {dir} && sh -c {script} > {log} 2>&1 < /dev/null; echo $? > {exit}.tmp && mv {exit}.tmp {exit}",
            dir = quote(dir),
            script = quote(script),
            log = quote(&log),
            exit = quote(&exit),
        );
        self.must(
            stack,
            &format!(
                "rm -f {exit}; nohup sh -c {inner} > /dev/null 2>&1 < /dev/null &",
                exit = quote(&exit),
                inner = quote(&inner)
            ),
            name,
        )
        .await?;
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            tokio::time::sleep(POLL).await;
            let done = self
                .exec(stack, &format!("cat {} 2>/dev/null", quote(&exit)), SHORT)
                .await?;
            if let Ok(code) = done.stdout.trim().parse::<i32>() {
                let log = self
                    .exec(
                        stack,
                        &format!("tail -n {LOG_LINES} {}", quote(&log)),
                        SHORT,
                    )
                    .await?;
                return Ok(Exec {
                    code: Some(code),
                    stdout: log.stdout,
                    ..Exec::default()
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(FxError::BuildFailed {
                    message: format!(
                        "`{name}` of `{}` did not end in {} s",
                        self.name,
                        limit.as_secs()
                    ),
                    log: None,
                    tail: self.tail(stack, &log).await,
                });
            }
        }
    }

    /// The install of the worker, with the network open.
    pub async fn install(&self, stack: &Stack, command: &str) -> Result<(), FxError> {
        if command.trim().is_empty() {
            return Ok(());
        }
        let done = self
            .run_long(stack, "install", command, INSTALL_LIMIT)
            .await?;
        if done.ok() {
            return Ok(());
        }
        Err(FxError::BuildFailed {
            message: format!(
                "the install of `{}` failed in its VM ({}): {command}",
                self.name,
                exit_text(done.code)
            ),
            log: None,
            tail: done.stdout,
        })
    }

    /// Starts the worker in `/work` with its token, its output in `worker.log`. The token goes
    /// in a file: an exec has its script in the arguments of a process and in the record.
    pub async fn start(
        &self,
        stack: &Stack,
        env: &[(String, String)],
        token: &Token,
        command: &str,
    ) -> Result<(), FxError> {
        self.write(stack, TOKEN_FILE, Payload::token(token)).await?;
        self.must(
            stack,
            &start_script(env, command),
            "the start of the worker",
        )
        .await
        .map(drop)
    }

    /// A file of a `file` mock.
    pub async fn put_file(&self, stack: &Stack, mock: &FileMock) -> Result<(), FxError> {
        self.write(stack, &mock.path, Payload::mock(mock)).await
    }

    /// The `files` of the run. The VM can have a file at a place, from the upload or from the
    /// install: the same bytes are fine, and other ones are an error.
    pub async fn put_files(&self, stack: &Stack, files: &[Placed]) -> Result<(), FxError> {
        let staged = format!("{STATE}/placed");
        for file in files {
            self.write(stack, &staged, Payload::fixture(&file.content))
                .await?;
            let done = self
                .exec(stack, &place_script(&staged, &file.at), EXEC_TIMEOUT)
                .await?;
            place_outcome(&done, file, &self.name)?;
        }
        Ok(())
    }

    pub async fn remove_file(&self, stack: &Stack, path: &str) -> Result<(), FxError> {
        self.exec(stack, &format!("rm -f {}", quote(path)), SHORT)
            .await
            .map(drop)
    }

    /// The flows since the last read, without the traffic to the engine. `still`: for how long
    /// the check saw nothing new, which is part of the wait.
    pub async fn flows(&mut self, stack: &Stack, still: Duration) -> Result<Flows, FxError> {
        tokio::time::sleep(FLOW_DELAY.saturating_sub(still)).await;
        let events = self.network.read(stack.client()).await?;
        let mut flows = flows_of(&events, self.engine_port(stack));
        if let Some(loopback) = &self.loopback {
            flows.found.extend(loopback.uses(stack, self).await?);
        }
        self.addresses.extend(answers_for(&events, &self.hostname));
        flows.of_the_machine(&self.hostname, &self.addresses);
        Ok(flows)
    }

    /// The last lines of the worker's output.
    pub async fn log_tail(&self, stack: &Stack) -> String {
        self.tail(stack, &format!("{STATE}/worker.log")).await
    }

    pub(super) async fn tail(&self, stack: &Stack, file: &str) -> String {
        match self
            .exec(
                stack,
                &format!("tail -n {LOG_LINES} {}", quote(file)),
                SHORT,
            )
            .await
        {
            Ok(done) => done.output().trim_end().to_string(),
            Err(error) => format!("({error})"),
        }
    }

    /// Stops the VM. One that does not stop stays for the stack's cleanup,
    /// and the error says why.
    pub async fn stop(&self, stack: &Stack) -> Result<(), FxError> {
        stack
            .call(
                "sandbox::stop",
                json!({ "sandbox_id": self.id, "wait": true }),
                STOP,
            )
            .await
            .map_err(|error| sandbox_error(format!("`{}` did not stop: {error}", self.name)))?;
        stack.vms().remove(&self.id);
        Ok(())
    }
}

/// Runs `command` until it is good, once more after each pause. The answer is that of the last run.
async fn until_ok<F>(pauses: &[Duration], mut command: impl FnMut() -> F) -> Result<Exec, FxError>
where
    F: Future<Output = Result<Exec, FxError>>,
{
    let mut done = command().await?;
    for pause in pauses {
        if done.ok() {
            break;
        }
        tokio::time::sleep(*pause).await;
        done = command().await?;
    }
    Ok(done)
}

/// The coverage of the worker under test.
pub struct Measure {
    pub tool: Tool,
    /// Rust: its binary in the VM, whose coverage map `llvm-cov` reads.
    program: Option<String>,
    /// Rust: the channel whose LLVM tools the install adds; `None`: the Rust
    /// of the image.
    toolchain: Option<String>,
    /// None only while a snapshot runs on its blocking thread.
    host: Option<HostCoverage>,
    /// What the good snapshots left out: a warning of the check for each.
    pub warnings: Vec<String>,
}

impl Measure {
    /// Its host side; `dir` is a folder of the check for the raw data.
    pub async fn new(coverage: &build::Coverage, dir: &Path) -> Result<Measure, FxError> {
        let (tool, folder, dir) = (coverage.tool, coverage.folder.clone(), dir.to_path_buf());
        let files = coverage.build_files.clone();
        let host = tokio::task::spawn_blocking(move || {
            HostCoverage::new(tool, &folder, &dir).map(|host| host.with_build_files(files))
        })
        .await
        .map_err(|error| FxError::CoverageLost(format!("the coverage: {error}")))?
        .map_err(|error| FxError::CoverageLost(format!("the coverage: {error:#}")))?;
        Ok(Measure {
            tool,
            program: program_in_vm(coverage),
            toolchain: coverage.toolchain.clone(),
            host: Some(host),
            warnings: Vec::new(),
        })
    }

    /// Its files in the VM, before the start.
    pub async fn prepare(&self, vm: &Vm, stack: &Stack) -> Result<(), FxError> {
        for (name, content) in vm_files(self.tool) {
            vm.write(stack, &format!("{STATE}/{name}"), Payload::made(content))
                .await?;
        }
        vm.must(
            stack,
            &prepare_command(STATE),
            "the folders of the coverage",
        )
        .await
        .map(drop)
    }

    /// After the worker's install: coverage.py, or the LLVM tools of a Rust
    /// worker (with the env of the Rust of its image).
    pub async fn install(&self, vm: &Vm, stack: &Stack) -> Result<(), FxError> {
        let Some(mut command) = install_command(self.tool, STATE, self.toolchain.as_deref()) else {
            return Ok(());
        };
        if self.tool == Tool::Llvm {
            command = format!("{}{command}", rust_env());
        }
        let install = || vm.run_long(stack, "coverage-install", &command, INSTALL_LIMIT);
        let done = until_ok(&DOWNLOAD_PAUSES, install).await?;
        if done.ok() {
            return Ok(());
        }
        Err(FxError::BuildFailed {
            message: format!(
                "cannot install {} in the VM of `{}` ({})",
                self.tool,
                vm.name,
                exit_text(done.code)
            ),
            log: None,
            tail: done.stdout,
        })
    }

    /// The env of the worker's start.
    pub fn env(&self) -> Vec<(String, String)> {
        start_env(self.tool, STATE, WORK)
    }

    /// The next snapshot has the lines that run from now on apart ([`Measure::after`]). False: it
    /// does not, as a worker that blocks its main thread gives no answer now. No line is lost then.
    pub async fn mark(&mut self, vm: &Vm, stack: &Stack) -> Result<bool, FxError> {
        let command = mark_command(self.tool, STATE, WORK, self.program.as_deref());
        let done = vm.exec(stack, &command, EXEC_TIMEOUT).await?;
        let host = self.host.as_mut().filter(|_| done.ok());
        Ok(host.is_some_and(|host| host.mark(&done.stdout)))
    }

    /// The lines of the last snapshot that ran after its last mark; None with no mark.
    pub fn after(&self) -> Option<&Ran> {
        self.host.as_ref()?.after()
    }

    /// The lines that ran since the last snapshot. With no good snapshot after
    /// a few tries: [`FxError::CoverageLost`], with the note of the host.
    pub async fn snapshot(
        &mut self,
        vm: &Vm,
        stack: &Stack,
        step: &str,
    ) -> Result<Snapshot, FxError> {
        let mut note = String::new();
        for _ in 0..SNAPSHOT_TRIES {
            match self.try_snapshot(vm, stack).await? {
                Ok(snapshot) => return Ok(snapshot),
                Err(why) => note = why,
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(FxError::CoverageLost(format!(
            "no coverage of `{}` for {step}: {note}",
            vm.name
        )))
    }

    /// One snapshot; the inner error says why it gave none.
    async fn try_snapshot(
        &mut self,
        vm: &Vm,
        stack: &Stack,
    ) -> Result<Result<Snapshot, String>, FxError> {
        let done = vm
            .exec(
                stack,
                &snapshot_command(self.tool, STATE, WORK, self.program.as_deref()),
                EXEC_TIMEOUT,
            )
            .await?;
        let output = done.output();
        let Some(manifest) = read_manifest(&done.stdout) else {
            return Ok(Err(snapshot_failure(&output).map_or_else(
                || format!("no manifest ({})", last_lines(&output, 3)),
                str::to_string,
            )));
        };
        let Some(mut host) = self.host.take() else {
            return Ok(Err("the coverage is gone".into()));
        };
        let mut archives = Vec::new();
        for archive in manifest.archives {
            if archive.seq <= host.taken() {
                continue;
            }
            match vm.read(stack, &archive.path).await {
                Ok(bytes) => archives.push((archive, bytes)),
                // It stays in the VM: the next manifest has it.
                Err(error) => {
                    self.host = Some(host);
                    return Ok(Err(error.to_string()));
                }
            }
        }
        let (host, snapshot) = tokio::task::spawn_blocking(move || {
            let snapshot = host.add(&archives);
            (host, snapshot)
        })
        .await
        .map_err(|error| FxError::CoverageLost(format!("the coverage: {error}")))?;
        let taken = host.taken();
        let note = host.note().map(str::to_string);
        let lost = host.lost().map(str::to_string);
        self.host = Some(host);
        if taken > 0 {
            // An archive it did not remove is in the next manifest, and skipped.
            let _ = vm.exec(stack, &confirm_command(STATE, taken), SHORT).await;
        }
        Ok(self.outcome(snapshot, note, lost))
    }

    /// The snapshot that the host made, or its note, which says why it made none. `lost`, the
    /// part of the note on data that no later snapshot has, goes in [`Measure::warnings`].
    fn outcome(
        &mut self,
        snapshot: Option<Snapshot>,
        note: Option<String>,
        lost: Option<String>,
    ) -> Result<Snapshot, String> {
        let warning = lost.map(|lost| format!("the coverage is not whole: {lost}"));
        if let Some(warning) = warning.filter(|warning| !self.warnings.contains(warning)) {
            self.warnings.push(warning);
        }
        snapshot.ok_or_else(|| note.unwrap_or_else(|| "no snapshot".into()))
    }
}

/// The binary of a Rust worker in its VM: `/work/<its name>`, as the run
/// puts it there.
fn program_in_vm(coverage: &build::Coverage) -> Option<String> {
    if coverage.tool != Tool::Llvm {
        return None;
    }
    let name = coverage.binary.as_ref()?.file_name()?.to_string_lossy();
    Some(format!("{WORK}/{name}"))
}

/// The exports of the env of the Rust of a builder image, for a script: the
/// VM may not apply the env of the image.
pub fn rust_env() -> String {
    VM_ENV
        .iter()
        .map(|(key, value)| format!("export {key}={}\n", quote(value)))
        .collect()
}

/// The line of [`place_script`] for a place where the file does not go.
const PLACE_REFUSED: &str = "iii-fx-place:";

/// What a listing says of a folder that was not there.
pub const FOLDER_CREATED: &str = "folder created";

/// The disk changes of a listing: `C\t/path` and the like.
pub fn changes_of(output: &str) -> Vec<FileChange> {
    let mut seen = BTreeSet::new();
    output
        .lines()
        .filter_map(|line| {
            let (action, path) = line.split_once('\t')?;
            let (access, detail) = match action {
                "C" => ("write", "created"),
                "F" => ("write", FOLDER_CREATED),
                "M" => ("write", "changed"),
                "D" => ("delete", "deleted"),
                _ => return None,
            };
            (!path.is_empty() && seen.insert((access, path.to_string()))).then(|| FileChange {
                access: access.into(),
                path: path.into(),
                detail: detail.into(),
            })
        })
        .collect()
}

/// `text` in single quotes, for sh.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The files of the tar.gz `staged` in `dir`. The files belong to the user of
/// the guest, not to the uid of the host that the archive has: a jail maps one
/// uid, and a chown to another fails.
pub fn upload_script(staged: &str, dir: &str) -> String {
    format!(
        "mkdir -p {dir} && cd {dir} && tar --no-same-owner -xzf {staged} && rm {staged}",
        dir = quote(dir),
        staged = quote(staged)
    )
}

/// Moves `staged` to `at`, a file that each user can read. A file at `at` with the same bytes stays,
/// and each user can read it then.
/// What [`place_outcome`] refuses changes nothing at `at`.
pub fn place_script(staged: &str, at: &str) -> String {
    let parent = Path::new(at).parent().unwrap_or(Path::new("/"));
    format!(
        "if [ -e {at} ] || [ -L {at} ]; then \
         if [ -f {at} ] && [ ! -L {at} ] && cmp -s {staged} {at}; then \
         rm {staged} && case $(ls -ld {at}) in ???????r*) ;; *) chmod a+r {at};; esac; exit; fi; \
         echo '{PLACE_REFUSED} taken'; exit 3; fi; \
         if ! mkdir -p {parent}; then echo '{PLACE_REFUSED} folder'; exit 3; fi; \
         if [ \"$(readlink -f {parent})\" != {parent} ]; then echo '{PLACE_REFUSED} link'; exit 3; fi; \
         mv {staged} {at} && chmod 644 {at}",
        at = quote(at),
        staged = quote(staged),
        parent = quote(&parent.to_string_lossy()),
    )
}

/// What [`place_script`] did for `file` in the VM of `worker`.
pub fn place_outcome(done: &Exec, file: &Placed, worker: &str) -> Result<(), FxError> {
    if done.ok() {
        return Ok(());
    }
    let Placed { at, from, .. } = file;
    let mut lines = done.stdout.lines();
    let refused = lines.find_map(|line| line.strip_prefix(PLACE_REFUSED).map(str::trim));
    let why = match refused {
        Some("taken") => format!("the VM of `{worker}` has another file there"),
        Some("folder") => format!("the VM of `{worker}` cannot have its folder"),
        Some(_) => format!("the path goes through a link in the VM of `{worker}`"),
        None => return Err(failure(&format!("the file {at}"), worker, done)),
    };
    Err(FxError::bad(format!(
        "the `files` of the run put {from} at {at}: {why}. Use another path."
    )))
}

/// Unpacks the library archive `staged` at `place` and makes it read-only:
/// no write bit, then a read-only bind mount. `sandbox::fs::write` has no
/// read-only mode, so the guest does it. The mount is best effort: when
/// `mount` is not there or fails, the folder keeps only the mode, which root
/// can still write through.
///
/// With `alias`, a link there goes to `place`. A link there to `place` is
/// kept. Something else there, or a link that cannot be made, stops the
/// script with exit 3 and an [`ALIAS_REFUSED`] line: nothing is written over.
pub fn library_script(staged: &str, place: &str, alias: Option<&str>) -> String {
    let guest = quote(place);
    let link = alias.map_or_else(String::new, |alias| {
        let parent = Path::new(alias).parent().unwrap_or(Path::new("/"));
        format!(
            " && if [ -L {link} ] && [ \"$(readlink {link})\" = {guest} ]; then :; \
             elif [ -e {link} ] || [ -L {link} ]; then echo '{ALIAS_REFUSED} taken'; exit 3; \
             elif ! {{ mkdir -p {parent} && ln -s {guest} {link}; }}; then echo '{ALIAS_REFUSED} failed'; exit 3; fi",
            link = quote(alias),
            parent = quote(&parent.to_string_lossy()),
        )
    });
    format!(
        "mkdir -p {guest} && tar --no-same-owner -xzf {staged} -C {guest} && rm {staged} && chmod -R a-w {guest} && \
         {{ {{ mount --bind {guest} {guest} && mount -o remount,bind,ro {guest}; }} 2>/dev/null || true; }}{link}",
        staged = quote(staged)
    )
}

/// The start of the line of [`library_script`] when the alias cannot be made.
pub const ALIAS_REFUSED: &str = "iii-fx-alias:";

/// The result of [`library_script`] in the VM of `worker`. An
/// [`ALIAS_REFUSED`] line is the error of [`Alias::refused`]: the place
/// holds something, or the link cannot be made. Another failure is a
/// sandbox error.
pub fn library_outcome(done: &Exec, alias: Option<&Alias>, worker: &str) -> Result<(), FxError> {
    if done.ok() {
        return Ok(());
    }
    if let Some(alias) = alias {
        let refused = done
            .stdout
            .lines()
            .find_map(|line| line.strip_prefix(ALIAS_REFUSED).map(str::trim));
        match refused {
            Some("taken") => {
                let why = format!("{} holds a file or a folder of the image", alias.place);
                return Err(alias.refused(worker, &why));
            }
            Some(_) => {
                let why = format!("the link at {} cannot be made", alias.place);
                return Err(alias.refused(worker, &why));
            }
            None => {}
        }
    }
    Err(failure("the upload of worker-clients", worker, done))
}

/// A script that failed in the VM of `worker`: its exit and its last lines.
fn failure(what: &str, worker: &str, done: &Exec) -> FxError {
    sandbox_error(format!(
        "{what} in the VM of `{worker}` failed ({}):\n{}",
        exit_text(done.code),
        last_lines(&done.output(), LOG_LINES)
    ))
}

/// The start of a worker: in `/work`, with its token and its env, apart from the exec.
pub fn start_script(env: &[(String, String)], command: &str) -> String {
    let pairs: Vec<String> = env
        .iter()
        // The one of the check, not one that the compose file or a case gives.
        .filter(|(key, _)| key != TOKEN_ENV)
        .map(|(key, value)| quote(&format!("{key}={value}")))
        .collect();
    format!(
        "{TOKEN_ENV}=\"$(cat {TOKEN_FILE})\" && rm -f {TOKEN_FILE} && export {TOKEN_ENV} || exit 1\n\
         cd {WORK} && env {} nohup sh -c {} > {STATE}/worker.log 2>&1 < /dev/null &",
        pairs.join(" "),
        quote(command)
    )
}

fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit {code}"),
        None => "no exit code: it timed out or was killed".into(),
    }
}

fn last_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::path::PathBuf;

    use super::super::gate::packed;
    use super::*;

    #[test]
    fn a_listing_gives_the_writes_and_the_deletes() {
        let output =
            "C\t/work/a.log\nM\t/tmp/x\nD\t/work/old\nbad line\nC\t\nX\t/y\nC\t/work/a.log\n";
        let changes = changes_of(output);
        let got: Vec<(&str, &str, &str)> = changes
            .iter()
            .map(|c| (c.access.as_str(), c.path.as_str(), c.detail.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("write", "/work/a.log", "created"),
                ("write", "/tmp/x", "changed"),
                ("delete", "/work/old", "deleted"),
            ]
        );
    }

    #[test]
    fn the_start_quotes_each_value_and_the_command() {
        let env = vec![
            ("III_URL".to_string(), "ws://100.96.0.1:4000".to_string()),
            ("NOTE".to_string(), "it's $HOME".to_string()),
            ("III_TOKEN".to_string(), "of-another-engine".to_string()),
        ];
        assert_eq!(
            start_script(&env, "python worker.py --name 'a b'"),
            "III_TOKEN=\"$(cat /run/.iii-fx/token)\" && rm -f /run/.iii-fx/token && \
             export III_TOKEN || exit 1\ncd /work && env 'III_URL=ws://100.96.0.1:4000' 'NOTE=it'\\''s $HOME' nohup sh -c \
             'python worker.py --name '\\''a b'\\''' > /run/.iii-fx/worker.log 2>&1 < /dev/null &"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_start_runs_in_sh() {
        let script = start_script(
            &[("A".into(), "x y".into())],
            "echo \"$A $III_TOKEN\" > out",
        );
        let dir = tempfile::tempdir().expect("dir");
        let token = dir.path().join("token");
        std::fs::write(&token, "secret").expect("the token");
        let local = script
            .replace("/run/.iii-fx/token", &token.display().to_string())
            .replace("cd /work", &format!("cd {}", dir.path().display()))
            .replace("/run/.iii-fx/worker.log", "/dev/null");
        let local = local.strip_suffix(" &").expect("in the background");
        let status = std::process::Command::new("sh")
            .args(["-c", local])
            .status()
            .expect("sh");
        assert!(status.success());
        let out = std::fs::read_to_string(dir.path().join("out")).expect("out");
        assert_eq!(out, "x y secret\n");
        assert!(!token.exists(), "read once");
    }

    /// A jail maps one uid: a tar that keeps the owners of the archive fails
    /// there. The stub `tar` fails as it would, unless the script asks for the
    /// user of the guest.
    #[cfg(unix)]
    #[test]
    fn each_upload_unpacks_as_the_user_of_the_guest() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("dir");
        // On macOS the temporary folder is behind a link.
        let source = std::fs::canonicalize(root.path()).expect("canonical");
        let main = source.join("main.py");
        std::fs::write(&main, "print(1)\n").expect("write");
        let bytes = packed(&source, &[(main, "main.py".into())]);
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        let real = String::from_utf8(
            std::process::Command::new("sh")
                .args(["-c", "command -v tar"])
                .output()
                .expect("sh")
                .stdout,
        )
        .expect("utf-8");
        let stub = bin.join("tar");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\ncase \" $* \" in *' --no-same-owner '*) ;; \
                 *) echo 'tar: Cannot change ownership to uid 1000' >&2; exit 2 ;; esac\n\
                 exec {} \"$@\"\n",
                real.trim()
            ),
        )
        .expect("write");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let run = |script: String| {
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let out = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("PATH", path)
                .output()
                .expect("sh");
            assert!(out.status.success(), "{script}: {out:?}");
        };
        let staged = |name: &str| {
            let staged = root.path().join(name);
            std::fs::write(&staged, &bytes).expect("write");
            staged.display().to_string()
        };
        let work = root.path().join("work");
        run(upload_script(
            &staged("worker.tar.gz"),
            &work.display().to_string(),
        ));
        assert_eq!(
            std::fs::read_to_string(work.join("main.py")).expect("read"),
            "print(1)\n"
        );
        let clients = root.path().join("worker-clients");
        run(library_script(
            &staged("library.tar.gz"),
            &clients.display().to_string(),
            None,
        ));
        assert!(clients.join("main.py").is_file());
    }

    #[test]
    fn the_archive_keeps_the_names_and_the_mode() {
        let dir = tempfile::tempdir().expect("dir");
        let folder = std::fs::canonicalize(dir.path()).expect("canonical");
        let bin = folder.join("stock");
        std::fs::write(&bin, b"\x7fELF").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let interface = folder.join("i.json");
        std::fs::write(&interface, b"{}").expect("write");
        let files = [(bin, "stock".into()), (interface, "interface.json".into())];
        let bytes = packed(&folder, &files);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let mut seen = Vec::new();
        for entry in tar.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let name = entry.path().expect("path").display().to_string();
            let mode = entry.header().mode().expect("mode");
            let mut body = Vec::new();
            entry.read_to_end(&mut body).expect("body");
            seen.push((name, mode & 0o111 != 0, body));
        }
        assert_eq!(
            seen,
            vec![
                ("stock".to_string(), cfg!(unix), b"\x7fELF".to_vec()),
                ("interface.json".to_string(), false, b"{}".to_vec()),
            ]
        );
    }

    /// The library on this host, in a folder in place of `/worker-clients`: its
    /// archive unpacks with the names of the library, with no write bit, and
    /// the script asks for the read-only bind mount (`mount` is a stub here).
    #[cfg(unix)]
    #[test]
    fn the_library_unpacks_read_only_at_its_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let folder = root.join("project/worker-clients");
        std::fs::create_dir_all(folder.join("javascript/node_modules")).expect("mkdir");
        std::fs::write(folder.join("javascript/state.js"), "// iii:generated\n").expect("write");
        std::fs::write(folder.join("javascript/node_modules/x.js"), "").expect("write");
        std::fs::write(folder.join("go.txt"), "go\n").expect("write");
        let library = super::super::clients::Library {
            base: root.join("project"),
            folder,
            workers: Vec::new(),
        };
        let (gate, files) = super::super::clients::files(&library).expect("files");
        let bytes = gate.pack(&files).expect("archive").bytes();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        let log = root.join("mount.log");
        let run = |guest: &Path, mounts: bool, alias: Option<&Path>| {
            let staged = root.join("staged.tar.gz");
            std::fs::write(&staged, &bytes).expect("write");
            let stub = bin.join("mount");
            let exit = if mounts { 0 } else { 1 };
            std::fs::write(
                &stub,
                format!(
                    "#!/bin/sh\necho \"$@\" >> {}\nexit {exit}\n",
                    quote(&log.display().to_string())
                ),
            )
            .expect("write");
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            let alias = alias.map(|alias| alias.display().to_string());
            let script = library_script(
                &staged.display().to_string(),
                &guest.display().to_string(),
                alias.as_deref(),
            );
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let out = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("PATH", path)
                .output()
                .expect("sh");
            assert!(!staged.exists(), "the archive is removed");
            Exec {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                truncated: false,
            }
        };
        let guest = root.join("guest");
        // A free place: the link is made, with its folders.
        let alias = root.join("shared/clients");
        let done = run(&guest, false, Some(&alias));
        assert!(done.ok(), "{done:?}");
        assert_eq!(
            std::fs::read_to_string(guest.join("javascript/state.js")).expect("read"),
            "// iii:generated\n"
        );
        assert_eq!(
            std::fs::read_to_string(guest.join("go.txt")).expect("read"),
            "go\n"
        );
        assert!(!guest.join("javascript/node_modules").exists());
        // The alias is a link to the one copy.
        assert_eq!(std::fs::read_link(&alias).expect("a link"), guest);
        assert_eq!(
            std::fs::read_to_string(alias.join("javascript/state.js")).expect("read"),
            "// iii:generated\n"
        );
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
        };
        assert_eq!(mode(&guest.join("javascript/state.js")) & 0o222, 0);
        assert_eq!(mode(&guest.join("javascript")) & 0o222, 0);
        let g = guest.display().to_string();
        assert_eq!(
            std::fs::read_to_string(&log).expect("log"),
            format!("--bind {g} {g}\n")
        );
        // A guest with `mount`: the bind mount, then read-only. A link to
        // the copy at the alias place is kept.
        let other = root.join("other");
        std::fs::remove_file(&log).expect("rm");
        let linked = root.join("linked");
        std::os::unix::fs::symlink(&other, &linked).expect("a link");
        let done = run(&other, true, Some(&linked));
        assert!(done.ok(), "{done:?}");
        assert_eq!(std::fs::read_link(&linked).expect("a link"), other);
        let o = other.display().to_string();
        assert_eq!(
            std::fs::read_to_string(&log).expect("log"),
            format!("--bind {o} {o}\n-o remount,bind,ro {o}\n")
        );
        // A folder, or a link to another place: taken. Nothing is written
        // there, and the host reads the line.
        let lib = Alias {
            place: String::new(),
            target: "lib".into(),
        };
        let wrong = root.join("wrong");
        std::os::unix::fs::symlink("/nowhere", &wrong).expect("a link");
        let taken = root.join("taken");
        std::fs::create_dir(&taken).expect("mkdir");
        let mut guests = vec![guest, other];
        for (index, place) in [&taken, &wrong].into_iter().enumerate() {
            let guest = root.join(format!("taken-{index}"));
            let done = run(&guest, false, Some(place));
            guests.push(guest);
            assert_eq!(done.code, Some(3), "{done:?}");
            assert_eq!(done.stdout, "iii-fx-alias: taken\n");
            let alias = Alias {
                place: place.display().to_string(),
                ..lib.clone()
            };
            let error = library_outcome(&done, Some(&alias), "web").expect_err("refused");
            assert_eq!(error.code(), "FX_BAD_REQUEST");
            assert!(
                error.to_string().contains(&format!(
                    "needs the library at {0} too, but {0} holds a file or a folder of the image",
                    alias.place
                )),
                "{error}"
            );
        }
        assert_eq!(std::fs::read_dir(&taken).expect("read").count(), 0);
        assert_eq!(
            std::fs::read_link(&wrong).expect("a link"),
            Path::new("/nowhere")
        );
        // A file on the way: the link cannot be made.
        std::fs::write(root.join("file"), "").expect("write");
        let place = root.join("file/clients");
        let guest = root.join("failed");
        let done = run(&guest, false, Some(&place));
        guests.push(guest);
        assert_eq!(done.code, Some(3), "{done:?}");
        assert_eq!(done.stdout, "iii-fx-alias: failed\n");
        let alias = Alias {
            place: place.display().to_string(),
            ..lib
        };
        let error = library_outcome(&done, Some(&alias), "web").expect_err("refused");
        assert!(
            error
                .to_string()
                .contains(&format!("but the link at {} cannot be made", alias.place)),
            "{error}"
        );
        for folder in &guests {
            let status = std::process::Command::new("chmod")
                .args(["-R", "u+w"])
                .arg(folder)
                .status()
                .expect("chmod");
            assert!(status.success());
        }
    }

    #[test]
    fn the_library_outcome_reads_the_alias_line_only() {
        let alias = Alias {
            place: "/lib".into(),
            target: "lib".into(),
        };
        let exec = |code: i32, stdout: &str| Exec {
            code: Some(code),
            stdout: stdout.into(),
            ..Exec::default()
        };
        assert!(library_outcome(&exec(0, ""), Some(&alias), "web").is_ok());
        let error = library_outcome(&exec(3, "iii-fx-alias: taken\n"), Some(&alias), "web")
            .expect_err("refused");
        assert_eq!(
            error.to_string(),
            "`worker-clients` links to `lib`. npm saves that folder in the `package.json` of \
             `web`, so its VM needs the library at /lib too, but /lib holds a file or a folder \
             of the image. Make `worker-clients` a real folder, or link it to a folder whose \
             place in the VM is free, as a folder in the compose folder."
        );
        // Another failure, or the line with no alias: the sandbox error.
        for (done, alias) in [
            (exec(2, "tar: bad\n"), Some(&alias)),
            (exec(3, "iii-fx-alias: taken\n"), None),
        ] {
            let error = library_outcome(&done, alias, "web").expect_err("failed");
            assert_eq!(error.code(), "FX_NO_SANDBOX");
            assert!(
                error
                    .to_string()
                    .starts_with("the upload of worker-clients in the VM of `web` failed (exit"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_rust_worker_reads_its_coverage_in_its_vm() {
        let coverage = |tool, binary: Option<&str>| build::Coverage {
            tool,
            folder: PathBuf::from("/w"),
            binary: binary.map(PathBuf::from),
            toolchain: None,
            build_files: Vec::new(),
        };
        let state = coverage(Tool::Llvm, Some("/t/build/state/state"));
        assert_eq!(program_in_vm(&state).as_deref(), Some("/work/state"));
        let stock = coverage(Tool::GoCover, Some("/t/build/stock/stock"));
        assert_eq!(program_in_vm(&stock), None);
        assert_eq!(program_in_vm(&coverage(Tool::Llvm, None)), None);
        // The install runs with the Rust of the image.
        assert_eq!(
            rust_env(),
            "export PATH='/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'\n\
             export HOME='/root'\nexport RUSTUP_HOME='/usr/local/rustup'\nexport CARGO_HOME='/usr/local/cargo'\n\
             export RUSTC_WRAPPER=''\nexport RUSTC_WORKSPACE_WRAPPER=''\n"
        );
    }

    async fn llvm_measure(worker: &Path, data: &Path) -> Measure {
        let coverage = build::Coverage {
            tool: Tool::Llvm,
            folder: worker.to_path_buf(),
            binary: None,
            toolchain: None,
            build_files: Vec::new(),
        };
        Measure::new(&coverage, data).await.expect("measure")
    }

    /// The archive `seq` of a snapshot, with these files.
    fn coverage_archive(seq: u64, files: &[(&str, &str)]) -> (iii_fx_coverage::Archive, Vec<u8>) {
        use sha2::Digest as _;
        let mut tar = tar::Builder::new(Vec::new());
        for (name, text) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, text.as_bytes())
                .expect("entry");
        }
        let bytes = tar.into_inner().expect("tar");
        let archive = iii_fx_coverage::Archive {
            seq,
            path: format!("{seq}.tar.gz"),
            size: bytes.len() as u64,
            sha256: format!("{:x}", sha2::Sha256::digest(&bytes)),
        };
        (archive, bytes)
    }

    impl Measure {
        /// The snapshot of `archives`, as [`Measure::try_snapshot`] takes it.
        fn took(
            &mut self,
            archives: &[(iii_fx_coverage::Archive, Vec<u8>)],
        ) -> Result<Snapshot, String> {
            let host = self.host.as_mut().expect("host");
            let snapshot = host.add(archives);
            let note = host.note().map(str::to_string);
            let lost = host.lost().map(str::to_string);
            self.outcome(snapshot, note, lost)
        }
    }

    /// A good snapshot with a source that the host does not read (here a FIFO) says so, once.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_good_snapshot_keeps_the_note_of_a_source_that_is_not_readable() {
        let dir = tempfile::tempdir().expect("dir");
        let worker = dir.path().join("w");
        std::fs::create_dir_all(worker.join("src")).expect("src");
        std::fs::write(worker.join("src/main.rs"), "fn main() {\n}\n").expect("main.rs");
        nix::unistd::mkfifo(
            &worker.join("src/pipe.rs"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .expect("mkfifo");
        let mut measure = llvm_measure(&worker, &dir.path().join("coverage")).await;
        let file = |name: &str| {
            json!({
                "filename": worker.join(name),
                "segments": [[1, 1, 1, true, true, false], [2, 2, 0, false, false, false]],
            })
        };
        let export = json!({ "data": [{ "files": [file("src/main.rs"), file("src/pipe.rs")] }] });
        let export = export.to_string();
        for seq in 1..=2 {
            let archive = coverage_archive(seq, &[("last.json", &export), ("total.json", &export)]);
            let snapshot = measure.took(&[archive]).expect("a good snapshot");
            assert_eq!(snapshot.last["src/main.rs"], [1]);
        }
        assert_eq!(
            measure.warnings,
            [
                "the coverage is not whole: src/pipe.rs is not a regular file: the host does not read it"
            ]
        );
    }

    /// Raw profiles that LLVM rejected are lost when their snapshot is taken, also when it gives
    /// no lines: the next good snapshot does not hide that. A snapshot that the host could not
    /// read stays in the VM, and loses nothing.
    #[tokio::test]
    async fn lines_that_are_lost_before_a_good_snapshot_are_a_warning() {
        let dir = tempfile::tempdir().expect("dir");
        let worker = dir.path().join("w");
        std::fs::create_dir_all(worker.join("src")).expect("src");
        std::fs::write(worker.join("src/main.rs"), "fn main() {\n}\n").expect("main.rs");
        let mut measure = llvm_measure(&worker, &dir.path().join("coverage")).await;
        let segments = json!([[1, 1, 1, true, true, false], [2, 2, 0, false, false, false]]);
        let file = json!({ "filename": worker.join("src/main.rs"), "segments": segments });
        let export = json!({ "data": [{ "files": [file] }] }).to_string();
        let good = |seq| coverage_archive(seq, &[("last.json", &export), ("total.json", &export)]);
        let rejected = coverage_archive(1, &[("notes", "a.profraw: malformed")]);
        let mut cut = good(2);
        cut.1.pop();

        assert!(measure.took(&[rejected]).is_err());
        assert!(measure.took(&[cut]).is_err());
        assert!(measure.took(&[good(2)]).is_ok());
        let lost = "the coverage is not whole: archive 1: a.profraw: malformed";
        assert_eq!(measure.warnings, [lost]);
    }

    /// A file of the worker in a folder `workers`, or with the name `fx`, is code as any other:
    /// a line of it that did not run is in the snapshot.
    #[tokio::test]
    async fn the_snapshot_has_each_file_of_the_worker() {
        let dir = tempfile::tempdir().expect("dir");
        let mut measure = llvm_measure(dir.path(), &dir.path().join("coverage")).await;
        let mut snapshot = Snapshot::default();
        let files = ["src/fx.rs", "src/workers/a.rs"].map(String::from);
        let total = |file: &String| (file.clone(), Default::default());
        snapshot.total = files.iter().map(total).collect();
        let kept = measure
            .outcome(Some(snapshot), None, None)
            .expect("a snapshot");
        assert!(kept.total.keys().eq(&files));
    }

    /// The first good run ends it. Each failed one waits longer, and the last one is the answer. A
    /// VM that gives no answer is not asked again.
    #[tokio::test(start_paused = true)]
    async fn a_failed_download_runs_again_after_a_pause() {
        let run = async |codes: &[Option<i32>]| {
            let start = tokio::time::Instant::now();
            let mut runs = 0;
            let done = until_ok(&DOWNLOAD_PAUSES, || {
                let code = codes[runs];
                runs += 1;
                std::future::ready(match code {
                    Some(_) => Ok(Exec {
                        code,
                        ..Exec::default()
                    }),
                    None => Err(FxError::CoverageLost("no answer".into())),
                })
            })
            .await;
            let code = done.ok().and_then(|done| done.code);
            (code, runs, start.elapsed().as_secs())
        };
        assert_eq!(run(&[Some(0)]).await, (Some(0), 1, 0));
        assert_eq!(run(&[Some(1), Some(0)]).await, (Some(0), 2, 5));
        let failed = [Some(1), Some(1), Some(1), Some(7)];
        assert_eq!(run(&failed).await, (Some(7), 4, 60));
        assert_eq!(run(&[Some(1), None]).await, (None, 2, 5));
    }

    /// The listing script on this host: two runs, a write, a change and a delete.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_listing_script_sees_writes_on_a_gnu_host() {
        let dir = tempfile::tempdir().expect("dir");
        let state = dir.path().join("state");
        let root = dir.path().join("root");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(root.join("keep"), "1").expect("write");
        std::fs::write(root.join("gone"), "1").expect("write");
        let script = SCAN
            .replace("state=/run/.iii-fx", &format!("state={}", state.display()))
            .replace(
                "find / /tmp /run /dev/shm -xdev",
                &format!("find {}", root.display()),
            );
        let run = |which: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", &script, "sh", which])
                .output()
                .expect("sh");
            assert!(out.status.success(), "{out:?}");
            changes_of(&String::from_utf8_lossy(&out.stdout))
        };
        assert!(run("first").is_empty(), "the first listing prints nothing");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(root.join("keep"), "22").expect("write");
        std::fs::write(root.join("new"), "1").expect("write");
        std::fs::remove_file(root.join("gone")).expect("rm");
        let changes: Vec<(String, String)> =
            run("").into_iter().map(|c| (c.detail, c.path)).collect();
        let path = |name: &str| root.join(name).display().to_string();
        assert_eq!(
            changes,
            vec![
                ("deleted".to_string(), path("gone")),
                ("changed".to_string(), path("keep")),
                ("created".to_string(), path("new")),
            ]
        );
    }

    /// `scan.sh` in `dir/state`, over `dir/root` only: (state, root, the listing).
    #[cfg(target_os = "linux")]
    fn scan_in(dir: &Path) -> (PathBuf, PathBuf, String) {
        let state = dir.join("state");
        let root = dir.join("root");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::create_dir_all(&root).expect("root");
        let script = SCAN
            .replace("state=/run/.iii-fx", &format!("state={}", state.display()))
            .replace(
                "find / /tmp /run /dev/shm -xdev",
                &format!("find {}", root.display()),
            );
        std::fs::write(state.join("scan.sh"), script).expect("scan.sh");
        let command = listing(&state.display().to_string(), false);
        (state, root, command)
    }

    /// The file of a run is no effect, and what the worker does to it is one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_that_the_check_puts_in_the_vm_is_no_change() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let top = dir.path().canonicalize().expect("a real folder");
        let (state, root, command) = scan_in(&top);
        let run = |command: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", command])
                .output();
            let out = out.expect("sh");
            Exec {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                truncated: false,
            }
        };
        let staged = state.join("placed");
        let place = |at: &Path, bytes: &[u8]| {
            std::fs::write(&staged, bytes).expect("staged");
            let at = at.display().to_string();
            let done = run(&place_script(&staged.display().to_string(), &at));
            let file = Placed {
                at,
                from: "x".into(),
                content: Default::default(),
            };
            place_outcome(&done, &file, "w").map_err(|error| match error {
                FxError::BadRequest(why) => why,
                other => panic!("{other:?}"),
            })
        };
        assert!(run(&first_of(&command)).ok());

        let new = root.join("a b/it's.db");
        place(&new, &[0, 255]).expect("a new file");
        assert_eq!(std::fs::read(&new).expect("the file"), [0, 255]);
        // The folder of a script worker has it already.
        let same = root.join("same");
        let mode = std::fs::Permissions::from_mode;
        std::fs::write(&same, "1").expect("write");
        std::fs::set_permissions(&same, mode(0o700)).expect("a mode");
        place(&same, b"1").expect("the same bytes");
        assert!(!staged.exists());
        // Each user can read it, and it keeps what it had.
        let now = std::fs::metadata(&same).expect("the file").permissions();
        assert_eq!(now.mode() & 0o777, 0o744);
        // One of another user that each user can read: nothing to change.
        let system = Path::new("/etc/passwd");
        let same = std::fs::read(system).expect("a file of the system");
        place(system, &same).expect("the same bytes");

        // The program, or a file of the install: not replaced.
        std::fs::write(root.join("program"), "code").expect("write");
        std::os::unix::fs::symlink(&root, top.join("way")).expect("a link");
        std::os::unix::fs::symlink(root.join("same"), root.join("link")).expect("a link");
        for (at, why) in [
            (root.join("program"), "has another file there"),
            (root.join("a b"), "has another file there"),
            (root.join("link"), "has another file there"),
            (root.join("program/x"), "cannot have its folder"),
            (top.join("way/x"), "goes through a link"),
        ] {
            let refused = place(&at, b"1").expect_err(why);
            assert!(refused.contains(why), "{refused}");
        }
        assert_eq!(std::fs::read(root.join("program")).expect("it"), b"code");
        assert!(!root.join("x").exists());

        // As the check does: a listing after the files, and the next one has the work of the worker.
        assert!(run(&command).ok());
        assert_eq!(run(&command).stdout, "");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&new, [0, 254]).expect("the worker");
        let changes = changes_of(&run(&command).stdout);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].access, "write");
        assert_eq!(changes[0].path, new.display().to_string());
    }

    #[cfg(target_os = "linux")]
    fn first_of(command: &str) -> String {
        command.replace("scan.sh", "scan.sh first")
    }

    /// A worker that removes the last listing would hide what it did in the step.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_listing_with_no_last_one_fails() {
        let dir = tempfile::tempdir().expect("dir");
        let (state, root, command) = scan_in(dir.path());
        let run = |command: &str| {
            std::process::Command::new("sh")
                .args(["-c", command])
                .output()
                .expect("sh")
        };
        assert!(run(&first_of(&command)).status.success());
        std::fs::write(root.join("new"), "1").expect("write");
        std::fs::remove_file(state.join("old")).expect("rm");
        for _ in 0..2 {
            let out = run(&command);
            assert!(!out.status.success(), "{out:?}");
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(error.contains("listing of the disk is gone"), "{error}");
        }
    }

    /// Only the caches of the `.py` files that were on the disk before the start are Python's.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_caches_of_the_files_before_the_start_are_left_out() {
        let dir = tempfile::tempdir().expect("dir");
        let (state, root, command) = scan_in(dir.path());
        let sh = |script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .output()
                .expect("sh");
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let write = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
            std::fs::write(path, "1").expect("write");
        };
        for name in ["worker.py", "lib/__init__.py", "lib/data.json", "own/m.py"] {
            write(name);
        }
        std::os::unix::fs::symlink("worker.py", root.join("alias.py")).expect("link");
        sh(&first_of(&command));
        sh(&python_sources(&state.display().to_string()));
        let listed = std::fs::read_to_string(state.join("sources")).expect("sources");
        let sources: BTreeSet<String> = listed.lines().map(str::to_string).collect();
        assert_eq!(sources.len(), 4, "{sources:?}");

        // Python makes the folder before the cache: a listing can come between the two.
        for folder in ["__pycache__", "lib/__pycache__"] {
            std::fs::create_dir(root.join(folder)).expect("folder");
        }
        assert!(without_python_caches(changes_of(&sh(&command)), &sources).is_empty());

        for name in [
            "__pycache__/worker.cpython-312.pyc",
            "__pycache__/alias.cpython-313t.opt-1.pyc",
            "lib/__pycache__/__init__.cpython-312.pyc",
            // Before Python renames it.
            "__pycache__/worker.cpython-312.pyc.139871204377568",
        ] {
            write(name);
        }
        let hidden = [
            // No source, a source of the run, and names that Python does not write.
            "__pycache__/dump.cpython-312.pyc",
            "__pycache__/dump.cpython-312.pyc.139871204377568",
            "__pycache__/dump.json",
            "__pycache__/later.cpython-312.pyc",
            "__pycache__/worker.cpython-312.pyc.data",
            "__pycache__/worker.pyc",
            "data.pyc",
            "later.py",
            "lib/__pycache__/sub/worker.cpython-312.pyc",
            "other/__pycache__",
            "other/__pycache__/worker.cpython-312.pyc",
            // A file, not the folder that Python makes.
            "own/__pycache__",
        ];
        for name in hidden.iter().filter(|name| **name != "other/__pycache__") {
            write(name);
        }
        let left = without_python_caches(changes_of(&sh(&command)), &sources);
        let left: Vec<String> = left
            .iter()
            .map(|change| {
                let path = Path::new(&change.path).strip_prefix(&root).expect("root");
                path.display().to_string()
            })
            .filter(|path| !["other", "lib/__pycache__/sub"].contains(&path.as_str()))
            .collect();
        assert_eq!(left, hidden);

        // Python renames the temporary name, and deletes no cache.
        std::fs::remove_file(root.join("__pycache__/worker.cpython-312.pyc.139871204377568"))
            .expect("rm");
        assert!(without_python_caches(changes_of(&sh(&command)), &sources).is_empty());
        std::fs::remove_file(root.join("__pycache__/worker.cpython-312.pyc")).expect("rm");
        let left = without_python_caches(changes_of(&sh(&command)), &sources);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].access, "delete");
    }

    /// A listing that cannot write fails, and keeps the last one as its base.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_listing_fails_the_step_and_keeps_its_base() {
        let dir = tempfile::tempdir().expect("dir");
        let (state, root, command) = scan_in(dir.path());
        let run_it = |command: &str| {
            std::process::Command::new("sh")
                .args(["-c", command])
                .output()
                .expect("sh")
        };
        let run = || run_it(&command);
        assert!(run_it(&first_of(&command)).status.success());
        std::fs::write(root.join("new"), "1").expect("write");
        // No room for the delta: the step fails with no output, and the base stays.
        std::fs::create_dir(state.join("delta")).expect("a folder in its place");
        let base = std::fs::read(state.join("old")).expect("old");
        let out = run();
        assert!(!out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(std::fs::read(state.join("old")).expect("old"), base);
        // Nor for the listing.
        std::fs::remove_dir(state.join("delta")).expect("rm");
        std::fs::remove_file(state.join("new")).expect("rm");
        std::fs::create_dir(state.join("new")).expect("a folder in its place");
        assert!(!run().status.success());
        assert_eq!(std::fs::read(state.join("old")).expect("old"), base);
        // The next good listing has the change.
        std::fs::remove_dir(state.join("new")).expect("rm");
        let out = run();
        assert!(out.status.success(), "{out:?}");
        let changes: Vec<String> = changes_of(&String::from_utf8_lossy(&out.stdout))
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(changes, vec![root.join("new").display().to_string()]);
    }

    /// A `find` that fails after part of the disk fails the step, and keeps the base.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_find_fails_the_step_and_keeps_its_base() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let (state, root, command) = scan_in(dir.path());
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let find = bin.join("find");
        std::fs::write(
            &find,
            "#!/bin/sh\nprintf '/partial\\tf\\t0\\t0\\n'\nexit 1\n",
        )
        .expect("find");
        std::fs::set_permissions(&find, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let first = first_of(&command);
        let run = |path: Option<&str>| {
            let mut sh = std::process::Command::new("sh");
            let is_first = !state.join("old").exists();
            sh.args(["-c", if is_first { &first } else { &command }]);
            if let Some(path) = path {
                sh.env("PATH", path);
            }
            sh.output().expect("sh")
        };
        assert!(run(None).status.success());
        std::fs::write(root.join("new"), "1").expect("write");
        let base = std::fs::read(state.join("old")).expect("old");
        let out = run(Some(&path));
        assert!(!out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(std::fs::read(state.join("old")).expect("old"), base);
        // The next good listing has the change.
        let out = run(None);
        assert!(out.status.success(), "{out:?}");
        let changes: Vec<String> = changes_of(&String::from_utf8_lossy(&out.stdout))
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(changes, vec![root.join("new").display().to_string()]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_tools_of_a_gnu_host_pass() {
        let out = std::process::Command::new("sh")
            .args(["-c", TOOLS])
            .output()
            .expect("sh");
        assert!(out.status.success(), "{out:?}");
    }
}
