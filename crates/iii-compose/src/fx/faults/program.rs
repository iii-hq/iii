// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The program `guest.rs` in the VM or the jail of the worker, from the host: its build, the start
//! of the worker below it, and the questions of a case.
//!
//! ```text
//! build       in a VM of its own: no code of a worker runs there
//! put         after the install: its processes end, then the program and a new key come
//! start       the program reads and deletes the key, then it starts the worker
//! a question  has a number and a code of the key, and so has its answer
//! ```
//!
//! So a program of the worker in the place of this one, or of its socket, gives no result: the
//! check stops. Only a process that can read the memory of the program (root with
//! `CAP_SYS_PTRACE`, in a VM) gets the key.

use std::collections::BTreeSet;
use std::hash::Hasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::super::builder::{RustImage, VM_ENV};
use super::super::error::FxError;
use super::super::gate::{Payload, Token};
use super::super::run::{FileChange, Flow};
use super::super::stack::Stack;
use super::super::vm::{EXEC_TIMEOUT, Exec, STATE, Size, Vm, quote};
use super::{Change, Faults, Happened, Part, from_hex, parts_of};

/// Its files: the first one has the `main`.
const SOURCES: [(&str, &str); 2] = [
    ("guest.rs", include_str!("guest.rs")),
    ("lo.rs", include_str!("lo.rs")),
];
const SHORT: Duration = Duration::from_secs(30);
/// The time for an operation that comes after the answer of the case: a queue, a timer.
pub const LATE: Duration = Duration::from_secs(5);

/// The program, built one time for a check.
#[derive(Clone, Debug, Default)]
pub struct Program(Option<Vec<u8>>);

/// The program that runs as the first process of the worker.
pub struct Supervisor {
    key: u128,
    /// The number of the last question.
    asked: AtomicU64,
}

/// What it answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Told {
    /// The places in the plan of the ones that happened, with how often.
    happened: Vec<(usize, u64)>,
    tried: Vec<(usize, FileChange)>,
    notes: Vec<String>,
    /// The uses of the loopback.
    uses: Vec<Flow>,
}

impl Told {
    pub fn read(text: &str) -> Option<Told> {
        let mut told = Told::default();
        for line in text.strip_suffix("ok\n")?.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            let place = |text: &str| text.parse::<usize>().ok();
            match parts.as_slice() {
                ["fault", at, _, failed] => {
                    let times: u64 = failed.parse().ok()?;
                    if times > 0 {
                        told.happened.push((place(at)?, times));
                    }
                }
                ["hit", at, access, path] => told.tried.push((
                    place(at)?,
                    FileChange {
                        access: access.to_string(),
                        path: match *path {
                            "-" => String::new(),
                            path => from_hex(path)?,
                        },
                        detail: "failed".into(),
                    },
                )),
                ["note", text] => told.notes.push(from_hex(text)?),
                ["use", protocol, host, port, count] => told.uses.push(Flow {
                    protocol: protocol.to_string(),
                    host: host.to_string(),
                    port: port.parse().ok()?,
                    action: "refused".into(),
                    count: count.parse().ok()?,
                }),
                _ => return None,
            }
        }
        Some(told)
    }
}

/// The image that builds the program.
pub fn image() -> RustImage {
    RustImage::of(None)
}

fn failed(what: &str, vm: &Vm, done: &Exec) -> FxError {
    FxError::NoSandbox(format!(
        "`fails`, `before` and `loopback` of cases.json: {what} in the VM of `{}`: {}",
        vm.name,
        done.output().trim()
    ))
}

/// `<pid>:<start time>` of each line of `/proc/<pid>/stat`.
pub(super) fn processes_in(stats: &str) -> Vec<String> {
    let process = |line: &str| {
        let pid = line.split_once(' ')?.0.parse::<u32>().ok()?;
        // The name can have each character.
        let start = line.rsplit_once(')')?.1.split_whitespace().nth(19)?;
        Some(format!("{pid}:{}", start.parse::<u64>().ok()?))
    };
    stats.lines().filter_map(process).collect()
}

impl Program {
    /// Builds the program in a VM of its own, which stops then: no code of a worker runs there.
    pub async fn build(&mut self, stack: &Stack) -> Result<(), FxError> {
        if self.0.is_some() {
            return Ok(());
        }
        let builder = Vm::create(stack, "faults", &image().key(), Size::WORKER).await?;
        let built = build(stack, &builder).await;
        let stopped = builder.stop(stack).await;
        self.0 = Some(built?);
        stopped
    }

    /// The processes of the VM before the install, for [`Self::put`].
    pub async fn processes(stack: &Stack, vm: &Vm) -> Result<Vec<String>, FxError> {
        let done = vm
            .exec(stack, "cat /proc/[0-9]*/stat 2>/dev/null; true", SHORT)
            .await?;
        Ok(processes_in(&done.stdout))
    }

    /// Puts the program and a new key in the VM of the worker, after its install and before its
    /// start. `kept`: the processes from before the install. The other ones end first, so none
    /// can read the key.
    pub async fn put(
        &self,
        stack: &Stack,
        vm: &Vm,
        kept: &[String],
    ) -> Result<Supervisor, FxError> {
        let path = format!("{STATE}/faults");
        vm.exec(stack, &format!("rm -rf {path} {path}.*"), SHORT)
            .await?;
        let bytes = self.0.clone().unwrap_or_default();
        vm.write(stack, &path, Payload::program(bytes)).await?;
        let clean = format!("chmod 755 {path} && {path} clean {}", kept.join(" "));
        let done = vm.exec(stack, &clean, SHORT).await?;
        if done.stdout != "ok\n" {
            return Err(failed("the processes of the install do not end", vm, &done));
        }
        let key = Token::new();
        vm.write(stack, &format!("{path}.key"), Payload::token(&key))
            .await?;
        let done = vm.exec(stack, &format!("chmod 755 {path}"), SHORT).await?;
        if !done.ok() {
            return Err(failed("the program cannot be put", vm, &done));
        }
        Supervisor::new(&key)
    }
}

async fn build(stack: &Stack, vm: &Vm) -> Result<Vec<u8>, FxError> {
    for (name, source) in SOURCES {
        vm.write(stack, &format!("{STATE}/{name}"), Payload::made(source))
            .await?;
    }
    let env: Vec<String> = VM_ENV
        .iter()
        .map(|(key, value)| format!("{key}={}", quote(value)))
        .collect();
    let env = env.join(" ");
    // Static: the image of the worker can have another C library, or none.
    let script = format!(
        "export {env} && cd {STATE} && rustc --edition 2024 -C opt-level=s -C strip=symbols \
         -C target-feature=+crt-static -o faults.built guest.rs"
    );
    let done = vm.exec(stack, &script, EXEC_TIMEOUT).await?;
    if !done.ok() {
        return Err(failed("the program cannot be built", vm, &done));
    }
    let bytes = vm.read(stack, &format!("{STATE}/faults.built")).await?;
    let clean = format!("rm -f {STATE}/faults.built {STATE}/guest.rs {STATE}/lo.rs");
    vm.exec(stack, &clean, SHORT).await?;
    Ok(bytes)
}

/// The one of `ops` that is no operation: the loopback is up.
pub const LOOPBACK: &str = "loopback";

/// The start command of the worker, below the program: only the syscalls of `ops` wait for it.
pub fn under<'a>(ops: impl IntoIterator<Item = &'a str>, command: &str) -> String {
    let ops: BTreeSet<&str> = ops.into_iter().collect();
    let ops: Vec<&str> = ops.into_iter().collect();
    format!(
        "exec {STATE}/faults run {STATE} {} -- sh -c {}",
        ops.join(","),
        quote(command)
    )
}

/// The code of a text, that only the key makes: the one of `guest.rs`.
#[allow(deprecated)]
pub(super) fn code_of(key: u128, parts: &[&str]) -> String {
    let mut hasher = std::hash::SipHasher::new_with_keys((key >> 64) as u64, key as u64);
    for part in parts {
        hasher.write(&(part.len() as u64).to_le_bytes());
        hasher.write(part.as_bytes());
    }
    format!("{:016x}", hasher.finish())
}

/// The command of a question, for the program in `state`.
pub(super) fn question(state: &str, key: u128, number: u64, verb: &str, plan: &str) -> String {
    let number = number.to_string();
    let code = code_of(key, &["ask", verb, &number, plan]);
    let ask = format!("{state}/faults {verb} {state} {number} {code}");
    match plan {
        "" => format!("{ask} < /dev/null"),
        plan => format!("printf %s {} | {ask}", quote(plan)),
    }
}

/// The answer of the program to a question. None: another one gave it.
pub(super) fn answer(key: u128, number: u64, verb: &str, plan: &str, text: &str) -> Option<Told> {
    let (told, code) = text.strip_suffix('\n')?.rsplit_once("code\t")?;
    let parts = ["told", verb, &number.to_string(), plan, told];
    (code == code_of(key, &parts)).then(|| Told::read(told))?
}

impl Supervisor {
    pub(super) fn new(key: &Token) -> Result<Supervisor, FxError> {
        let key = u128::from_str_radix(key.text(), 16);
        Ok(Supervisor {
            key: key.map_err(|error| FxError::NoSandbox(format!("the key: {error}")))?,
            asked: AtomicU64::new(0),
        })
    }

    /// Waits until it answers. A kernel or a jail that refuses the filter is an error: no case runs
    /// without its faults.
    pub async fn up(&self, stack: &Stack, vm: &Vm) -> Result<(), FxError> {
        for _ in 0..20 {
            if self.ask(stack, vm, "read", "").await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let log = vm.log_tail(stack).await;
        Err(FxError::NoSandbox(format!(
            "`fails` and `loopback` of cases.json do not work in the VM or the jail of `{}`: the \
             program that starts the worker does not answer.\n{log}",
            vm.name
        )))
    }

    async fn ask(&self, stack: &Stack, vm: &Vm, verb: &str, plan: &str) -> Result<Told, FxError> {
        let number = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
        let script = question(STATE, self.key, number, verb, plan);
        let done = vm.exec(stack, &script, SHORT).await?;
        let told = answer(self.key, number, verb, plan, &done.stdout);
        told.ok_or_else(|| {
            failed(
                "the program that started it does not answer, so the check does not know what \
                 failed",
                vm,
                &done,
            )
        })
    }

    /// The plan of the next run of a case.
    pub async fn set(&self, stack: &Stack, vm: &Vm, faults: &Faults) -> Result<(), FxError> {
        self.ask(stack, vm, "set", &faults.plan()).await.map(drop)
    }

    /// Whether each entry of the plan happened.
    pub async fn all_happened(
        &self,
        stack: &Stack,
        vm: &Vm,
        faults: &Faults,
    ) -> Result<bool, FxError> {
        let told = self.ask(stack, vm, "read", "").await?;
        Ok(told.happened.len() == faults.fails.len())
    }

    /// What happened in the run of the case. No fault stays.
    pub async fn end(&self, stack: &Stack, vm: &Vm, faults: &Faults) -> Result<Happened, FxError> {
        Ok(happened(self.ask(stack, vm, "end", "").await?, faults))
    }

    /// The connections and the datagrams on the loopback, since the last question, that no process
    /// of the worker took.
    pub async fn uses(&self, stack: &Stack, vm: &Vm) -> Result<Vec<Flow>, FxError> {
        Ok(self.ask(stack, vm, "uses", "").await?.uses)
    }

    /// The longest time that the check waits for an entry that did not happen yet.
    pub fn late(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + LATE
    }
}

pub(super) fn happened(told: Told, faults: &Faults) -> Happened {
    let tried = told.tried.into_iter().map(|(_, change)| change);
    let is_over = |&(at, times): &(usize, u64)| {
        let of = faults.fails.get(at).and_then(|fail| fail.times);
        of.is_some_and(|of| times >= of)
    };
    let ended = told.happened.iter().filter(|one| is_over(one));
    let ended = ended.map(|(at, _)| *at).collect();
    let fails: BTreeSet<usize> = told.happened.into_iter().map(|(at, _)| at).collect();
    let failed = fails.iter().filter_map(|&at| faults.fails.get(at));
    let tried_at = failed.filter_map(|fail| {
        let which = &fail.which;
        Some(Flow {
            protocol: "tcp".into(),
            host: which.host.clone()?,
            port: which.port?,
            action: which.op.clone(),
            count: 1,
        })
    });
    Happened {
        tried_at: tried_at.collect(),
        fails,
        ended,
        tried: tried.filter(|change| change.access != "none").collect(),
        notes: told.notes,
        ..Happened::default()
    }
}

/// The check changes files, and waits between them. What the worker did to them before, which no
/// listing shows now.
pub async fn change(stack: &Stack, vm: &Vm, steps: &[Change]) -> Result<Vec<FileChange>, FxError> {
    let mut seen = Vec::new();
    for part in parts_of(steps) {
        match part {
            Part::Wait(time) => tokio::time::sleep(time).await,
            Part::Files(steps) => seen.extend(change_files(stack, vm, &steps).await?),
        }
    }
    Ok(seen)
}

async fn change_files(stack: &Stack, vm: &Vm, steps: &str) -> Result<Vec<FileChange>, FxError> {
    let script = format!("printf %s {} | {STATE}/faults change {STATE}", quote(steps));
    let done = vm.exec(stack, &script, EXEC_TIMEOUT).await?;
    let seen = done.stdout.strip_suffix("ok\n").filter(|_| done.ok());
    let seen = seen.ok_or_else(|| failed("a step of the check on a file failed", vm, &done))?;
    let read = |line: &str| {
        let mut parts = line.strip_prefix("seen\t")?.split('\t');
        Some(FileChange {
            access: parts.next()?.into(),
            path: from_hex(parts.next()?)?,
            detail: "changed".into(),
        })
    };
    let seen: Option<Vec<FileChange>> = seen.lines().map(read).collect();
    seen.ok_or_else(|| failed("an answer that cannot be read", vm, &done))
}
