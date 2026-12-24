// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a case makes happen to an operation of the worker: `fails`, `during` and `before`.
//!
//! ```text
//! cases.json   fails: an operation gets an error of the operating system, or a call gets no
//!              answer (`call_faults`). during: a call waits while the check does some steps.
//!              before: the steps, before the call
//! guest.rs     the program in the VM or the jail that does it, the parent of the worker
//! lo.rs        its part for `loopback` of a run: who takes a connection on the loopback
//! live         tells it the plan of a case before the call, and reads what happened after it
//! run          an operation that failed is an effect that was tried: it needs a type
//! ```
//!
//! What it never does: a function is not `confirmed` by a case of these alone, and an operation
//! that the check made fail does not show that the function can do it.

pub mod program;
pub mod record;

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::boundary::Boundary;
use super::build::Arch;
use super::call_faults::{self, CallFail, CallWait};
use super::error::FxError;
use super::json::{Json, Obj};
use super::mocks::Destination;
use super::own;
use super::run::{FileChange, Flow};
use super::vm::STATE;

/// What an operation works on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum On {
    Path,
    /// A connection: `host` and `port`.
    Address,
    Nothing,
}

/// An operation, the errors that Linux gives there, and what it works on.
const OPS: [(&str, &str, On); 17] = [
    (
        "open",
        "EACCES EDQUOT EIO EMFILE ENFILE ENOENT ENOMEM ENOSPC ENOTDIR EPERM EROFS",
        On::Path,
    ),
    ("read", "EIO ENOMEM", On::Path),
    ("readdir", "EIO ENOMEM", On::Path),
    ("write", "EDQUOT EFBIG EIO ENOSPC", On::Path),
    ("fsync", "EDQUOT EIO ENOSPC EROFS", On::Path),
    ("truncate", "EACCES EFBIG EIO EPERM EROFS", On::Path),
    (
        "rename",
        "EACCES EBUSY EDQUOT EIO ENOENT ENOSPC EPERM EROFS EXDEV",
        On::Path,
    ),
    ("unlink", "EACCES EBUSY EIO ENOENT EPERM EROFS", On::Path),
    (
        "rmdir",
        "EACCES EBUSY EIO ENOENT ENOTEMPTY EPERM EROFS",
        On::Path,
    ),
    (
        "mkdir",
        "EACCES EDQUOT EEXIST EIO ENOENT ENOSPC EPERM EROFS",
        On::Path,
    ),
    ("stat", "EACCES EIO ENOENT ENOMEM ENOTDIR", On::Path),
    ("close", "EDQUOT EIO ENOSPC", On::Path),
    (
        "connect",
        "ECONNREFUSED ECONNRESET EHOSTUNREACH ENETUNREACH ETIMEDOUT",
        On::Address,
    ),
    ("send", "ECONNRESET EPIPE ETIMEDOUT", On::Address),
    ("receive", "ECONNRESET ETIMEDOUT", On::Address),
    ("start_thread", "EAGAIN ENOMEM", On::Nothing),
    (
        "accept",
        "ECONNABORTED EMFILE ENFILE ENOBUFS ENOMEM",
        On::Nothing,
    ),
];
/// What a write on `stdout` or `stderr` can also give.
const STREAM_ERROR: &str = "EPIPE";

/// An error when the check cannot make an operation fail there: it runs no case without its
/// fault.
pub fn run_in(boundary: Boundary, guest: Arch) -> Result<(), FxError> {
    match (boundary, guest) {
        (Boundary::Jail, Arch::Aarch64) => Err(FxError::bad(
            "`fails` of cases.json does not run in a jail on an aarch64 processor yet: use a VM, \
             or a host with an x86_64 processor. The check runs no case without its fault.",
        )),
        _ => Ok(()),
    }
}

/// The numbers of Linux on x86_64 and aarch64: the host can be another system.
const ERRORS: [(&str, u16); 25] = [
    ("EPERM", 1),
    ("ENOENT", 2),
    ("EIO", 5),
    ("EAGAIN", 11),
    ("ENOMEM", 12),
    ("EACCES", 13),
    ("EBUSY", 16),
    ("EEXIST", 17),
    ("EXDEV", 18),
    ("ENOTDIR", 20),
    ("ENFILE", 23),
    ("EMFILE", 24),
    ("EFBIG", 27),
    ("ENOSPC", 28),
    ("EROFS", 30),
    ("EPIPE", 32),
    ("ENOTEMPTY", 39),
    ("ENETUNREACH", 101),
    ("ECONNABORTED", 103),
    ("ECONNRESET", 104),
    ("ENOBUFS", 105),
    ("ECONNREFUSED", 111),
    ("EHOSTUNREACH", 113),
    ("EDQUOT", 122),
    ("ETIMEDOUT", 110),
];

/// The most bytes of the plan of a case: it goes in the arguments of a command.
const PLAN_MAX: usize = 48 << 10;
/// The longest `wait`, and the longest time of a `call`.
pub const WAIT_MAX_MS: u64 = 10_000;
/// How a `call` with `"wait": false` ended that gave no answer.
pub const NOT_AT_THE_END: &str = "no answer in 10 s after the end of the case";

/// Which operations of the worker, by what they are and where.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Which {
    pub op: String,
    /// `*` is any text with no `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The new name of a `rename`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// `stdout` or `stderr`, in place of a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    /// The other end of a connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// How many go well before.
    #[serde(default)]
    pub after: u64,
}

/// An entry of `fails`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Fail {
    #[serde(flatten)]
    pub which: Which,
    pub error: String,
    /// None: each one until the end of the case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times: Option<u64>,
}

/// What the check does itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    WriteFile {
        path: String,
        content: String,
    },
    MakeFolder {
        path: String,
    },
    Delete {
        path: String,
    },
    Wait {
        ms: u64,
    },
    Call {
        function: String,
        payload: Json,
        /// False: the check does its next step, and takes the answer before the case ends.
        #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
        wait: bool,
    },
}

fn yes() -> bool {
    true
}

/// The keys `fails`, `during` and `before` of a case.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Faults {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fails: Vec<Fail>,
    /// The entries of `fails` with the op `call`, which has no program in the VM.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<CallFail>,
    /// The entries of `during`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<CallWait>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<Change>,
}

/// What the entries of a case did in a step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Happened {
    /// The places in `fails` of the ones that happened.
    pub fails: BTreeSet<usize>,
    /// The ones that happened as often as their `times`: the next operation goes well.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub ended: BTreeSet<usize>,
    /// The places in `calls` of the ones that happened.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub calls: BTreeSet<usize>,
    /// The places in `waits` of the ones whose steps the check did.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub waits: BTreeSet<usize>,
    /// The functions of the calls that the check stopped.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub stopped: BTreeSet<String>,
    /// What the operations that failed are when they go well: `write`, `delete` or `read`.
    pub tried: Vec<FileChange>,
    /// The connections of the ones that failed, each with the operation as its `action`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tried_at: Vec<Flow>,
    /// What the program could not do, for the author.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl Happened {
    pub fn is_empty(&self) -> bool {
        *self == Happened::default()
    }
}

impl Which {
    /// The operation is no effect: no type can say that a function uses it.
    pub(super) fn has_no_effect(&self) -> bool {
        ["accept", "start_thread"].contains(&self.op.as_str())
    }
    /// `the rename of /data/a to /data/b`.
    pub fn text(&self) -> String {
        let of = match (&self.path, &self.stream, &self.host, self.port) {
            (Some(path), ..) => format!(" of {path}"),
            (_, Some(stream), ..) => format!(" on {stream}"),
            (_, _, Some(host), Some(port)) => format!(" of {host}:{port}"),
            _ => String::new(),
        };
        let to = self.to.iter().map(|to| format!(" to {to}"));
        format!("the {}{of}{}", self.op, to.collect::<String>())
    }

    fn line(&self, errno: u16, times: Option<u64>) -> String {
        let hex = |text: &Option<String>| match text {
            Some(text) => to_hex(text.as_bytes()),
            None => "-".into(),
        };
        let times = times.map_or("-".into(), |times| times.to_string());
        format!(
            "{}\t{errno}\t{}\t{times}\t{}\t{}\t{}\t{}\t{}\n",
            self.op,
            self.after,
            hex(&self.path),
            hex(&self.to),
            self.stream.as_deref().unwrap_or("-"),
            hex(&self.host),
            self.port.map_or("-".into(), |port| port.to_string()),
        )
    }
}

impl Fail {
    /// `the rename of /data/a gives ENOSPC`.
    pub fn text(&self) -> String {
        format!("{} gives {}", self.which.text(), self.error)
    }
}

impl Faults {
    pub fn is_empty(&self) -> bool {
        !self.has_program() && !self.has_relay()
    }

    /// Whether a call of the worker fails or waits.
    pub fn has_relay(&self) -> bool {
        !(self.calls.is_empty() && self.waits.is_empty())
    }

    /// The peers with a call that fails or waits, each with the list of its entry.
    pub fn peers(&self) -> impl Iterator<Item = (&'static str, &Destination)> {
        let calls = self.calls.iter().filter_map(|call| call.peer.as_ref());
        let waits = self.waits.iter().filter_map(|wait| wait.peer.as_ref());
        let calls = calls.map(|at| ("fails", at));
        calls.chain(waits.map(|at| ("during", at)))
    }

    /// Whether the program in the VM or the jail does something for the case.
    pub fn has_program(&self) -> bool {
        let mut in_waits = self.waits.iter().flat_map(|wait| &wait.steps);
        !(self.fails.is_empty() && self.before.is_empty())
            || in_waits.any(|step| !matches!(step, Change::Wait { .. } | Change::Call { .. }))
    }

    /// The operations that must wait for the program: the worker starts with it only for these.
    pub fn ops(&self) -> impl Iterator<Item = &str> {
        self.all().map(|which| which.op.as_str())
    }

    /// The functions that the steps of `during` call.
    pub fn called(&self) -> impl Iterator<Item = &str> {
        self.calls_of_steps().map(|(function, _)| function)
    }

    /// Each `call` of a `do`, with its `wait`.
    fn calls_of_steps(&self) -> impl Iterator<Item = (&str, bool)> {
        let steps = self.waits.iter().flat_map(|wait| &wait.steps);
        steps.filter_map(|step| match step {
            Change::Call { function, wait, .. } => Some((function.as_str(), *wait)),
            _ => None,
        })
    }

    pub(super) fn all(&self) -> impl Iterator<Item = &Which> {
        self.fails.iter().map(|fail| &fail.which)
    }

    /// The plan for the program.
    pub fn plan(&self) -> String {
        let fails = self.fails.iter().map(|one| {
            let errno = ERRORS.iter().find(|(name, _)| *name == one.error);
            one.which.line(errno.map_or(5, |(_, n)| *n), one.times)
        });
        fails.collect()
    }

    /// The entries of `fails` that did not happen, for the author.
    pub fn missing(&self, happened: &Happened) -> Vec<String> {
        let fails = self.fails.iter().enumerate();
        let fails = fails.filter(|(at, _)| !happened.fails.contains(at));
        let calls = self.calls.iter().enumerate();
        let calls = calls.filter(|(at, _)| !happened.calls.contains(at));
        let text = |(_, one): (usize, &Fail)| {
            format!(
                "{} did not happen, so nothing failed. Look at its `op`, its place and its `after`",
                one.which.text()
            )
        };
        let calls = calls.map(|(_, one)| one.missing());
        fails.map(text).chain(calls).collect()
    }

    /// The entries of `during` whose steps the check did not do: the case is not the one of the
    /// file.
    pub fn not_done(&self, happened: &Happened) -> Vec<String> {
        let waits = self.waits.iter().enumerate();
        let waits = waits.filter(|(at, _)| !happened.waits.contains(at));
        let waits = waits.map(|(_, one)| one.missing());
        waits.collect()
    }

    /// The keys of a case.
    pub fn of(case: &Obj, name: &str) -> Result<Faults, FxError> {
        let bad = |why: String| FxError::bad(format!("case `{name}`: {why}"));
        let list = |key: &str| match case.get(key) {
            None => Ok(&[][..]),
            Some(Json::Array(list)) => Ok(list.as_slice()),
            Some(_) => Err(bad(format!("`{key}` must be a list."))),
        };
        let mut out = Faults::default();
        let op = |one: &&Obj| one.get("op").and_then(Json::as_str) == Some(call_faults::OP);
        for one in list("fails")? {
            match one.as_obj().filter(op) {
                Some(call) => {
                    let call = CallFail::of(call);
                    let call = call.map_err(|why| bad(format!("an entry of `fails` {why}")))?;
                    out.calls.push(call);
                }
                None => out.fails.push(fail_of(one).map_err(bad)?),
            }
        }
        for one in list("during")? {
            let what = "an entry of `during`";
            let entry = one.as_obj();
            let entry = entry.ok_or_else(|| bad(format!("{what} must be an object.")))?;
            if !op(&entry) {
                return Err(bad(only_a_call(entry)));
            }
            let steps = steps_of(entry, what).map_err(bad)?;
            let wait = CallWait::of(entry, steps);
            out.waits
                .push(wait.map_err(|why| bad(format!("{what} {why}")))?);
        }
        // What the worker does after a call that the check does not wait for is of two functions.
        if out.calls_of_steps().any(|(_, wait)| !wait) && out.calls_of_steps().count() > 1 {
            return Err(bad(
                "a case with a `call` that has `\"wait\": false` has no other `call` in its `do`."
                    .into(),
            ));
        }
        for one in list("before")? {
            let step = change_of(one).map_err(|why| bad(format!("`before`: {why}")))?;
            if matches!(step, Change::Call { .. }) {
                return Err(bad(
                    "`before` has no `call`: add a case that makes the call.".into(),
                ));
            }
            out.before.push(step);
        }
        let steps = out.waits.iter().map(|wait| steps_text(&wait.steps));
        let sizes = [out.plan(), steps_text(&out.before)]
            .into_iter()
            .chain(steps);
        if sizes.map(|text| text.len()).max() > Some(PLAN_MAX) {
            return Err(bad(format!(
                "the files that the check writes are too long: {} KiB at most for each list.",
                PLAN_MAX >> 11
            )));
        }
        Ok(out)
    }
}

fn keys(of: &Obj, what: &str, known: &[&str]) -> Result<(), String> {
    match of.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!(
            "{what} has no key `{key}`: its keys are {}.",
            known.join(", ")
        )),
        None => Ok(()),
    }
}

fn text(of: &Obj, key: &str, what: &str) -> Result<Option<String>, String> {
    match of.get(key) {
        None => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("the `{key}` of {what} must be a text.")),
    }
}

fn count(of: &Obj, key: &str, what: &str) -> Result<Option<u64>, String> {
    match of.get(key) {
        None => Ok(None),
        Some(Json::Number(n)) if n.as_u64().is_some() => Ok(n.as_u64()),
        Some(_) => Err(format!("the `{key}` of {what} must be a whole number.")),
    }
}

/// A path in the VM or the jail. The files of the check are not of a case.
fn path_of(path: &str, key: &str, what: &str) -> Result<(), String> {
    let parts: Vec<&str> = path.split('/').collect();
    let plain = path.starts_with('/')
        && parts[1..]
            .iter()
            .all(|part| !["", ".", ".."].contains(part))
        && !path.contains('\0');
    if !plain {
        return Err(format!(
            "the `{key}` of {what} must be an absolute path with no `.`, `..` or empty part: `{path}`."
        ));
    }
    if path == STATE || path.starts_with(&format!("{STATE}/")) {
        return Err(format!(
            "the `{key}` of {what} is a file of the check: `{path}`."
        ));
    }
    Ok(())
}

/// The keys that say which operation.
const WHICH: [&str; 7] = ["op", "path", "to", "stream", "host", "port", "after"];

/// `other`: more ops of this list, for the message.
fn which_of(one: &Obj, what: &str, other: &[&str]) -> Result<Which, String> {
    let op = text(one, "op", what)?.ok_or_else(|| format!("{what} has no `op`."))?;
    let Some((_, _, on)) = OPS.iter().find(|(name, ..)| *name == op) else {
        let all = OPS.iter().map(|(name, ..)| *name);
        let all: Vec<&str> = all.chain(other.iter().copied()).collect();
        return Err(format!(
            "{what}: there is no `op` `{op}`. Use one of {}.",
            all.join(", ")
        ));
    };
    let port = count(one, "port", what)?;
    let port = port.map(|port| u16::try_from(port).ok().filter(|port| *port > 0));
    if port == Some(None) {
        return Err(format!("the `port` of {what} is from 1 to 65535."));
    }
    let which = Which {
        host: text(one, "host", what)?,
        port: port.flatten(),
        path: text(one, "path", what)?,
        to: text(one, "to", what)?,
        stream: text(one, "stream", what)?,
        after: count(one, "after", what)?.unwrap_or_default(),
        op,
    };
    for (key, path) in [("path", &which.path), ("to", &which.to)] {
        let Some(path) = path else {
            continue;
        };
        if *on != On::Path {
            return Err(format!("{what}: a `{}` has no `{key}`.", which.op));
        }
        path_of(path, key, what)?;
    }
    if which.to.is_some() && which.op != "rename" {
        return Err(format!("{what}: only a `rename` has a `to`."));
    }
    let has_place = [&which.path, &which.to, &which.stream]
        .iter()
        .any(|of| of.is_some());
    if *on == On::Path && !has_place {
        return Err(format!("{what}: a `{}` needs a `path`.", which.op));
    }
    match (&which.host, which.port) {
        (Some(host), Some(_)) if *on == On::Address => {
            let is_name = |c: char| c.is_ascii_alphanumeric() || ".-_:".contains(c);
            if host.is_empty() || host.len() > 253 || !host.chars().all(is_name) {
                return Err(format!(
                    "the `host` of {what} is a name or an address: `{host}`."
                ));
            }
        }
        (None, None) if *on != On::Address => {}
        _ if *on == On::Address => {
            return Err(format!(
                "{what}: a `{}` needs a `host` and a `port`.",
                which.op
            ));
        }
        _ => {
            return Err(format!(
                "{what}: a `{}` has no `host` and no `port`.",
                which.op
            ));
        }
    }
    if let Some(stream) = &which.stream {
        if which.op != "write" || which.path.is_some() {
            return Err(format!(
                "{what}: a `stream` is only for a `write`, and has no `path`."
            ));
        }
        if !["stdout", "stderr"].contains(&stream.as_str()) {
            return Err(format!("{what}: a `stream` is `stdout` or `stderr`."));
        }
    }
    Ok(which)
}

fn fail_of(one: &Json) -> Result<Fail, String> {
    let what = "an entry of `fails`";
    let one = one
        .as_obj()
        .ok_or_else(|| format!("{what} must be an object."))?;
    keys(one, what, &[&WHICH[..], &["error", "times"]].concat())?;
    let which = which_of(one, what, &[call_faults::OP])?;
    let error = text(one, "error", what)?.ok_or_else(|| format!("{what} has no `error`."))?;
    let of_op = OPS.iter().find(|(name, ..)| *name == which.op);
    let errors = of_op.map_or("", |(_, errors, _)| errors);
    let mut errors: Vec<&str> = errors.split(' ').collect();
    if which.stream.is_some() {
        errors.push(STREAM_ERROR);
    }
    if !errors.contains(&error.as_str()) {
        return Err(format!(
            "{what}: a `{}` does not fail with `{error}` here. Use one of {}.",
            which.op,
            errors.join(", ")
        ));
    }
    let times = count(one, "times", what)?;
    if times == Some(0) {
        return Err(format!("{what}: `times` is at least 1."));
    }
    Ok(Fail {
        which,
        error,
        times,
    })
}

/// Why an entry of `during` with another op is refused.
fn only_a_call(entry: &Obj) -> String {
    let op = entry.get("op").and_then(Json::as_str);
    let op = op.map_or("no `op`".into(), |op| format!("the `op` `{op}`"));
    format!(
        "an entry of `during` has {op}: only a call can wait (`\"op\": \"{}\"`). An operation on a \
         file, a connection or a thread cannot wait in a check: use `fails` or `before`.",
        call_faults::OP
    )
}

/// The `do` of an entry.
fn steps_of(one: &Obj, what: &str) -> Result<Vec<Change>, String> {
    let steps = one.get("do").and_then(Json::as_array);
    let Some(steps) = steps.filter(|steps| !steps.is_empty()) else {
        return Err(format!("{what} has no `do`: a list of the steps."));
    };
    steps.iter().map(change_of).collect()
}

fn change_of(one: &Json) -> Result<Change, String> {
    const STEPS: &str = "write_file, make_folder, delete, wait, call";
    let shape = || format!("a step is an object with one key, one of {STEPS}.");
    let one = one
        .as_obj()
        .filter(|one| one.len() == 1)
        .ok_or_else(shape)?;
    let (key, value) = one.iter().next().ok_or_else(shape)?;
    let what = format!("the step `{key}`");
    let given = value
        .as_obj()
        .ok_or_else(|| format!("{what} must be an object."))?;
    let need =
        |key: &str| text(given, key, &what)?.ok_or_else(|| format!("{what} has no `{key}`."));
    let place = || {
        let path = need("path")?;
        path_of(&path, "path", &what)?;
        let of_system = ["/proc", "/sys", "/dev"];
        let of_system = of_system
            .iter()
            .any(|of| path == *of || path.starts_with(&format!("{of}/")));
        if path.contains('*') || of_system {
            return Err(format!(
                "{what}: the `path` must name one file or folder: `{path}`."
            ));
        }
        Ok(path)
    };
    Ok(match key.as_str() {
        "write_file" => {
            keys(given, &what, &["path", "content"])?;
            Change::WriteFile {
                path: place()?,
                content: need("content")?,
            }
        }
        "make_folder" => {
            keys(given, &what, &["path"])?;
            Change::MakeFolder { path: place()? }
        }
        "delete" => {
            keys(given, &what, &["path"])?;
            Change::Delete { path: place()? }
        }
        "wait" => {
            keys(given, &what, &["ms"])?;
            let ms = count(given, "ms", &what)?.filter(|ms| (1..=WAIT_MAX_MS).contains(ms));
            Change::Wait {
                ms: ms.ok_or_else(|| format!("{what}: `ms` is from 1 to {WAIT_MAX_MS}."))?,
            }
        }
        "call" => {
            keys(given, &what, &["function", "payload", "wait"])?;
            let function = need("function")?;
            if let Some(why) = own::hosted(&function) {
                return Err(format!("{what}: `{function}` {why}."));
            }
            Change::Call {
                function,
                payload: given
                    .get("payload")
                    .cloned()
                    .unwrap_or_else(|| Json::Object(Obj::new())),
                wait: match given.get("wait") {
                    None => true,
                    Some(Json::Bool(wait)) => *wait,
                    Some(_) => return Err(format!("{what}: `wait` is `true` or `false`.")),
                },
            }
        }
        _ => return Err(shape()),
    })
}

/// A part of the steps that the check does with no call.
#[derive(Debug, PartialEq)]
enum Part {
    Wait(std::time::Duration),
    /// The [`steps_text`] of steps on files, one after the other.
    Files(String),
}

/// The steps in their order.
fn parts_of(steps: &[Change]) -> Vec<Part> {
    let is_wait = |step: &Change| matches!(step, Change::Wait { .. });
    let parts = steps.chunk_by(|one, next| !is_wait(one) && !is_wait(next));
    let part = |steps: &[Change]| match steps {
        [Change::Wait { ms }] => Part::Wait(std::time::Duration::from_millis(*ms)),
        steps => Part::Files(steps_text(steps)),
    };
    parts.map(part).collect()
}

/// The steps on files, as `change` of the program reads them.
fn steps_text(steps: &[Change]) -> String {
    let hex = |text: &str| to_hex(text.as_bytes());
    steps
        .iter()
        .map(|step| match step {
            Change::WriteFile { path, content } => {
                format!("write\t{}\t{}\n", hex(path), hex(content))
            }
            Change::MakeFolder { path } => format!("folder\t{}\n", hex(path)),
            Change::Delete { path } => format!("delete\t{}\n", hex(path)),
            Change::Wait { .. } | Change::Call { .. } => String::new(),
        })
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<String> {
    let bytes = text.as_bytes().chunks(2).map(|pair| {
        let pair = std::str::from_utf8(pair)
            .ok()
            .filter(|pair| pair.len() == 2)?;
        u8::from_str_radix(pair, 16).ok()
    });
    let bytes: Option<Vec<u8>> = bytes.collect();
    Some(String::from_utf8_lossy(&bytes?).into_owned())
}

#[cfg(all(test, target_os = "linux"))]
mod lo_tests;
#[cfg(test)]
mod tests;
