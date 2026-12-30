// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Explicit VM declarations, adapter provisioning and migration from 0.26 (spec 7.3).
//! Compose queries, stops and destroys VMs; `iii call sandbox::start`, not Compose, boots them.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::ExitStatus,
    time::Duration,
};

use iii_sandbox_contract::{
    self as contract, DEFAULT_ADAPTER, SandboxErrorCode, State, WORKER_DESTROY, WORKER_STATUS,
    WORKER_STOP, WorkerDestroyRequest, WorkerDestroyResponse, WorkerStartResponse, WorkerStatus,
    WorkerStatusRequest, WorkerStopRequest, adapter_function_id, code_of,
};
use iii_sdk::{IIIClient, protocol::CallRequest, runtime::IIIConnectionState};
use sha2::{Digest, Sha256};

use crate::{
    config::{ComposeFile, Container, WorkerSource},
    edit::{self, NewContainer, Source},
    engine::EngineClient,
    error::{ComposeError, Result},
    lifecycle::LifecycleCtx,
    lockfile::PreparedLock,
    manifest::read_manifest,
    process::Outcome,
    state::{Reconciliation, VmRecord},
    vm_call,
};

/// The adapter release range that implements contract major [`contract::CONTRACT_MAJOR`] with
/// `worker.build`, `worker.binary` and `worker.prune` (spec 6.6, 6.7), changed together with it.
pub const ADAPTER_RANGE: &str = "^0.5";

/// The `scripts.run` that boots a container's VM: `iii call sandbox::start worker=<container>`
/// (tech-specs/2026-11-19-iii-call-sandbox, section 2).
pub const SANDBOX_RUN: &str = "iii call sandbox::start";
/// The `scripts.build` that builds a container's VM image:
/// `iii call sandbox::build worker=<container>`.
pub const SANDBOX_BUILD: &str = "iii call sandbox::build";

/// Whether the first words of `command` are `words`.
fn starts_with_words(command: &str, words: &str) -> bool {
    let expected: Vec<&str> = words.split_whitespace().collect();
    command
        .split_whitespace()
        .take(expected.len())
        .eq(expected.iter().copied())
}

/// Whether `command` boots a container's VM: `iii call sandbox::start`, with or without
/// arguments.
pub fn is_sandbox_run(command: &str) -> bool {
    starts_with_words(command, SANDBOX_RUN)
}

/// Whether `command` builds a container's VM image: `iii call sandbox::build`, with or without
/// arguments.
pub fn is_sandbox_build(command: &str) -> bool {
    starts_with_words(command, SANDBOX_BUILD)
}

/// `word` as one `sh` word: as it is when it needs no quoting, else single-quoted.
pub(crate) fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-:/@%+,=".contains(&byte))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// `value` as `iii call` must receive it in `name=value` to read the string `value`: as it is,
/// unless it decodes as JSON (`123`, `true`, `"api"`), which `iii call` would take instead; that
/// one is written as a JSON string.
pub(crate) fn string_value(value: &str) -> std::borrow::Cow<'_, str> {
    match serde_json::from_str::<serde_json::Value>(value) {
        Ok(_) => serde_json::Value::from(value).to_string().into(),
        Err(_) => value.into(),
    }
}

/// The `worker=` argument for container `key`, one `sh` word that `iii call` reads as the key.
fn worker_argument(key: &str) -> String {
    match string_value(key) {
        std::borrow::Cow::Borrowed(key) => format!("worker={}", shell_word(key)),
        std::borrow::Cow::Owned(json) => shell_word(&format!("worker={json}")),
    }
}

/// The `scripts.run` Compose writes for container `key`'s VM, with the guest command of a
/// `path://` worker that runs its own.
pub fn start_line(key: &str, command: Option<&str>) -> String {
    match command {
        None => format!("{SANDBOX_RUN} {}", worker_argument(key)),
        Some(command) => format!(
            "{SANDBOX_RUN} {} {}",
            worker_argument(key),
            shell_word(&format!("command={}", string_value(command)))
        ),
    }
}

/// The `scripts.build` Compose writes for container `key`'s VM.
pub fn build_line(key: &str) -> String {
    format!("{SANDBOX_BUILD} {}", worker_argument(key))
}

/// The words of the first command `sh` runs out of `command`, with single and double quotes and
/// backslashes taken away and comments left out; enough for the `key=value` arguments of an
/// `iii call` line. An unquoted newline, `;`, `&` or `|` ends that command; the `&` or `|` of a
/// redirection does not.
pub(crate) fn shell_words(command: &str) -> Vec<String> {
    shell_scan(command).0
}

/// [`shell_words`] of `command`, and whether `sh` replaces a part of them: a `$` or a backquote
/// that no single quote or backslash protects.
fn shell_scan(command: &str) -> (Vec<String>, bool) {
    fn end(tokens: &mut Vec<(String, bool)>, word: &mut String, on: &mut bool, quoted: &mut bool) {
        if std::mem::take(on) {
            tokens.push((std::mem::take(word), std::mem::take(quoted)));
        }
    }
    let mut replaced = false;
    // Each word, and whether any of it was quoted or escaped: only an unquoted word can be a
    // redirection, whose operand can be quoted.
    let mut tokens: Vec<(String, bool)> = Vec::new();
    let (mut word, mut in_word, mut quoted) = (String::new(), false, false);
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                quoted |= redirection(&word).is_none();
                word.extend(chars.by_ref().take_while(|c| *c != '\''));
            }
            '"' => {
                in_word = true;
                quoted |= redirection(&word).is_none();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        // In double quotes `sh` takes away only the backslash before one of
                        // these; before another character it stays.
                        '\\' => match chars.next() {
                            Some('\n') => {}
                            Some(c @ ('$' | '`' | '"' | '\\')) => word.push(c),
                            next => {
                                word.push('\\');
                                word.extend(next);
                            }
                        },
                        c => {
                            replaced |= matches!(c, '$' | '`');
                            word.push(c);
                        }
                    }
                }
            }
            '\\' => match chars.next() {
                // A line continued: no character, and no word ends.
                Some('\n') => {}
                next => {
                    in_word = true;
                    quoted |= redirection(&word).is_none();
                    word.extend(next);
                }
            },
            // A redirection (`2>&1`, `>&2`, `<&0`, `>|file`, `&>file`) is part of the command: its
            // `&` or `|` ends nothing.
            '&' | '|' if !quoted && word.ends_with(['>', '<']) => word.push(c),
            '&' if chars.clone().next() == Some('>') => {
                end(&mut tokens, &mut word, &mut in_word, &mut quoted);
                in_word = true;
                word.push('&');
            }
            // It ends the word before it, but for its own number or `&`.
            '<' | '>' => {
                let own = word == "&"
                    || word.chars().all(|c| c.is_ascii_digit())
                    || redirection(&word) == Some("");
                if quoted || !own {
                    end(&mut tokens, &mut word, &mut in_word, &mut quoted);
                }
                in_word = true;
                word.push(c);
            }
            '\n' | ';' | '&' | '|' => break,
            c if c.is_whitespace() => end(&mut tokens, &mut word, &mut in_word, &mut quoted),
            // A `#` that starts a word starts a comment, to the end of its line, which ends the
            // command.
            '#' if !in_word => break,
            c => {
                in_word = true;
                replaced |= matches!(c, '$' | '`');
                word.push(c);
            }
        }
    }
    end(&mut tokens, &mut word, &mut in_word, &mut quoted);
    // A redirection and its operand are no arguments: `> worker=log` names a file.
    let mut words = Vec::with_capacity(tokens.len());
    let mut tokens = tokens.into_iter();
    while let Some((word, quoted)) = tokens.next() {
        match redirection(&word).filter(|_| !quoted) {
            Some("") => {
                tokens.next();
            }
            Some(_) => {}
            None => words.push(word),
        }
    }
    (words, replaced)
}

/// What follows the operator when `word` starts with a redirection (`>`, `>>`, `>|`, `>&`, `<`,
/// `<<`, `<<<`, `<>`, `<&`, `&>`, with a descriptor number before it): the attached operand, `""`
/// when the next word is it.
fn redirection(word: &str) -> Option<&str> {
    let rest = word.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest
        .strip_prefix('&')
        .filter(|rest| rest.starts_with('>'))
        .unwrap_or(rest);
    let operator = ["<<<", ">>", "<<", ">|", ">&", "<>", "<&", ">", "<"]
        .into_iter()
        .find(|operator| rest.starts_with(operator))?;
    Some(&rest[operator.len()..])
}

/// A `key=value` value as `iii call` decodes it: JSON when it parses, else the text.
fn cli_value(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

/// The value of `key=` among the arguments of an `iii call sandbox::*` line, as `iii call`
/// decodes it; `None` when there is none, or it is not a string.
pub(crate) fn call_argument(command: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    shell_words(command)
        .into_iter()
        .skip(3)
        .rev()
        .find_map(|word| word.strip_prefix(&prefix).map(cli_value))
        .and_then(|value| value.as_str().map(str::to_string))
}

/// The `worker` of the payload an `iii call sandbox::*` line sends, as `iii call` builds it: the
/// last `worker=` over the `worker` of `--json`. `None` when the line sets neither, so the
/// defaults Compose hands it give the container's own.
fn call_worker(command: &str) -> Option<serde_json::Value> {
    let (mut worker, mut json) = (None, None);
    let words = shell_words(command);
    let mut words = words.iter().skip(3);
    while let Some(word) = words.next() {
        if word == "--json" {
            json = words.next().cloned();
        } else if let Some(raw) = word.strip_prefix("--json=") {
            json = Some(raw.to_string());
        } else if let Some(raw) = word.strip_prefix("worker=") {
            worker = Some(cli_value(raw));
        }
    }
    worker.or_else(|| {
        serde_json::from_str::<serde_json::Value>(&json?)
            .ok()?
            .get("worker")
            .cloned()
    })
}

/// The text of `command` with quotes, backslashes and comments taken away, and whether a quote in
/// it is not closed.
fn unquoted(command: &str) -> (String, bool) {
    let (mut text, mut quote) = (String::new(), None);
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' if quote.is_none() => quote = Some(c),
            c if quote == Some(c) => quote = None,
            '\\' if quote != Some('\'') => text.extend(chars.next().filter(|c| *c != '\n')),
            '#' if quote.is_none() && text.chars().next_back().is_none_or(ends_word) => {
                chars.by_ref().find(|c| *c == '\n');
                text.push('\n');
            }
            c => text.push(c),
        }
    }
    (text, quote.is_some())
}

/// Whether an unquoted `c` ends a word of `sh`.
fn ends_word(c: char) -> bool {
    c.is_whitespace() || ";&|()<>`".contains(c)
}

/// Whether `command` calls `sandbox::start`, in any form that `sh` runs: the words `iii`, `call`
/// and `sandbox::start` in this order, also in a quoted script for another program, with another
/// path to `iii`, or with a variable in its place. The words of a comment do not count.
pub(crate) fn calls_sandbox_start(command: &str) -> bool {
    let (text, _) = unquoted(command);
    // `iii` and then `call`, or a variable that can hold them, before the function.
    let (mut iii, mut called, mut before) = (false, false, "");
    for word in text
        .split(ends_word)
        .map(|word| word.trim_matches(['\'', '"']))
    {
        if word.is_empty() {
            continue;
        }
        if word == contract::SANDBOX_START && (called || before.contains('$')) {
            return true;
        }
        // `iii-dev call`, but not `iii-worker.js --about 'call ...'`.
        let near = before
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("iii"));
        called |= word == "call" && (iii || near);
        iii |= word.contains('$') || word.rsplit(['/', '=']).next() == Some("iii");
        before = word;
    }
    false
}

/// What the guest of container `key` runs for its [`is_sandbox_run`] line, with the arguments as
/// `iii call` reads them: the `command`, or `None` for the start command of the worker. `Err`
/// says what in the line gives no such answer before the line runs.
pub(crate) fn guest_command(key: &str, line: &str) -> std::result::Result<Option<String>, String> {
    use serde_json::{Map, Value};
    let (words, replaced) = shell_scan(line);
    if unquoted(line).1 {
        return Err("a quote in it is not closed".into());
    }
    if !is_sandbox_run(line) || !words.iter().take(3).eq(SANDBOX_RUN.split(' ')) {
        return Err(format!("it does not start with `{SANDBOX_RUN}`"));
    }
    if replaced {
        return Err("the shell of the host replaces a `$` or a backquote in it".into());
    }
    let (mut payload, mut set) = (Map::new(), Map::new());
    let mut words = words.into_iter().skip(3);
    while let Some(word) = words.next() {
        let json = match word.strip_prefix("--json") {
            Some("") => words.next(),
            Some(rest) => rest.strip_prefix('=').map(str::to_string),
            None => None,
        };
        if let Some(json) = json {
            payload = serde_json::from_str(&json)
                .map_err(|_| "its `--json` is not a JSON object".to_string())?;
        } else if let Some((name, value)) = word.split_once('=').filter(|_| !word.starts_with('-'))
        {
            set.insert(name.to_string(), cli_value(value));
        } else {
            return Err("an argument of it is neither `key=value` nor `--json`".into());
        }
    }
    payload.extend(set);
    let known = ["worker", "command", "stop_grace_ms"];
    if let Some(name) = payload.keys().find(|name| !known.contains(&name.as_str())) {
        return Err(format!("it has the argument `{name}`"));
    }
    if payload.get("worker").is_some_and(|worker| worker != key) {
        return Err("its `worker` is another container".into());
    }
    match payload.remove("command") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(command)) if !command.trim().is_empty() => Ok(Some(command)),
        Some(_) => Err("its `command` is empty or not a text".into()),
    }
}

/// Why a project needs the sandbox adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// A registry bundle container that runs in a VM, or that the migration will put in one.
    VmBundle(String),
    /// A registry binary container that runs in a VM, or that the migration will put in one.
    VmBinary(String),
    /// A `path://` container that runs in a VM, or that the migration will put in one.
    VmLocal(String),
    /// The file sets `engine.sandbox`, bound to its own namespace.
    Explicit,
}

/// The VM containers in declaration order, then `engine.sandbox` when it is
/// bound to `project_namespace`, the one the project runs in (`--namespace`
/// wins over the file's). Only a lock-attached package is known to be a
/// bundle, so call it after `lockfile::attach` or `prepare`.
pub fn needs(file: &ComposeFile, project_namespace: &str) -> Vec<Need> {
    let mut needs = vm_needs(file);
    // A binding to another namespace is served there: an adapter installed
    // here would never be reached.
    if file
        .engine
        .as_ref()
        .and_then(|engine| engine.sandbox.as_ref())
        .is_some_and(|sandbox| {
            sandbox
                .namespace
                .as_deref()
                .is_none_or(|namespace| namespace == project_namespace)
        })
    {
        needs.push(Need::Explicit);
    }
    needs
}

/// The VM containers in declaration order: those whose `scripts.run` is `iii call sandbox::start`, and
/// those [`migration_due`] will rewrite into it (spec 7.2).
fn vm_needs(file: &ComposeFile) -> Vec<Need> {
    file.containers
        .iter()
        .filter(|(_, container)| runs_in_vm(container) || migration_due(file, container))
        .map(|(key, container)| match container.worker {
            WorkerSource::Package { .. } if is_binary(container) => Need::VmBinary(key.clone()),
            WorkerSource::Package { .. } => Need::VmBundle(key.clone()),
            WorkerSource::Path { .. } => Need::VmLocal(key.clone()),
        })
        .collect()
}

/// `--no-vm`: this host runs what the file puts in a VM as processes of its own.
static NO_VM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets `--no-vm` for this process, before it reads any file.
pub(crate) fn set_no_vm() {
    NO_VM.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
tokio::task_local! {
    /// `--no-vm`, in place of this process's.
    pub(crate) static TEST_NO_VM: bool;
}

/// Whether this process runs with `--no-vm`.
pub(crate) fn no_vm() -> bool {
    #[cfg(test)]
    if let Ok(no_vm) = TEST_NO_VM.try_with(|no_vm| *no_vm) {
        return no_vm;
    }
    NO_VM.load(std::sync::atomic::Ordering::Relaxed)
}

/// `container`, just read from the file, as a `--no-vm` host runs it: the command its VM would
/// run is a process here (its worker's `scripts.start` when the line names none), and there is no
/// image to build. The file keeps what it says. A sealed worker is left as it is: it runs behind
/// its seal or not at all.
pub(crate) fn on_this_host(key: &str, container: &mut Container) -> Result<()> {
    if container.fx.sealed || !(runs_in_vm(container) || container.base_image.is_some()) {
        return Ok(());
    }
    container.vm_in_file = Some(crate::config::VmInFile {
        build: container.scripts.build.clone(),
        run: container.scripts.run.clone(),
        base_image: container.base_image.take(),
    });
    if let Some(run) = container
        .scripts
        .run
        .take_if(|run| is_sandbox_run(run.as_str()))
    {
        container.scripts.run =
            guest_command(key, &run).map_err(|reason| ComposeError::NoVmRunUnreadable {
                container: key.to_string(),
                reason,
            })?;
    }
    container
        .scripts
        .build
        .take_if(|build| is_sandbox_build(build.as_str()));
    Ok(())
}

/// Whether container `key` runs in a VM elsewhere and is a process here, for `--no-vm`. `file`
/// must be lock-attached.
fn out_of_its_vm(file: &ComposeFile, container: &Container) -> bool {
    no_vm()
        && !container.fx.sealed
        && (container.vm_in_file.is_some() || vm_unwritten(file, container))
}

/// The `env` of its manifest, which its VM would give container `key`, under what `vars` has.
pub(crate) fn layer_manifest_env(
    file: &ComposeFile,
    key: &str,
    vars: &mut std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let container = &file.containers[key];
    if out_of_its_vm(file, container) {
        let dir = crate::build_step::worker_dir(&file.path, key, container);
        for (name, value) in crate::manifest::env(&dir)? {
            vars.entry(name).or_insert(value);
        }
    }
    Ok(())
}

/// Whether `container`'s `scripts.run` is `iii call sandbox::start`: to Compose a process, which boots
/// the container's VM through the adapter.
pub(crate) fn runs_in_vm(container: &Container) -> bool {
    container.scripts.run.as_deref().is_some_and(is_sandbox_run)
}

/// [`runs_in_vm`] for container `key` of `file`.
pub(crate) fn runs_own_vm(file: &ComposeFile, key: &str) -> bool {
    file.containers.get(key).is_some_and(runs_in_vm)
}

/// Whether `container` is a registry bundle. Only a lock-attached package is known to be one.
pub(crate) fn is_bundle(container: &Container) -> bool {
    matches!(container.worker, WorkerSource::Package { .. })
        && container
            .resolved_package
            .as_ref()
            .is_some_and(|package| package.kind == "bundle")
}

/// Whether `container` is a binary package. Only a lock-attached package is known to be one.
fn is_binary(container: &Container) -> bool {
    crate::vm_binary::is_binary(container)
}

/// Whether `container` sets `runtime.base_image`, or is a `path://` worker whose manifest does.
/// A broken manifest is `validate_offline`'s to report.
fn has_base_image(container: &Container) -> bool {
    container.base_image.is_some()
        || container.worker_dir().is_some_and(|dir| {
            read_manifest(dir)
                .ok()
                .flatten()
                .is_some_and(|manifest| manifest.base_image.is_some())
        })
}

/// Whether `container` runs in a VM and the file does not yet say how (spec 7.1, 7.3): a bundle
/// without `scripts.run`; a container with `runtime.base_image`, its own or its `path://`
/// manifest's, and no `scripts.build`, or its own and no `scripts.run`; or an
/// `iii call sandbox::start` without `scripts.build` or the adapter in `start_after`. Keyed on
/// `scripts` alone, so a rewritten container is never due again. Nor is one of a `--no-vm` host.
pub(crate) fn migration_due(file: &ComposeFile, container: &Container) -> bool {
    (container.fx.sealed || !no_vm()) && vm_unwritten(file, container)
}

/// [`migration_due`], on any host.
fn vm_unwritten(file: &ComposeFile, container: &Container) -> bool {
    if is_bundle(container) && container.scripts.run.is_none() {
        return true;
    }
    if container.base_image.is_some() && container.scripts.run.is_none() {
        return true;
    }
    if container.scripts.build.is_none() && has_base_image(container) {
        return true;
    }
    runs_in_vm(container)
        && (container.scripts.build.is_none()
            || !adapter_key(file, adapter_name(file))
                .ok()
                .flatten()
                .is_some_and(|adapter| container.start_after.contains(&adapter)))
}

/// Every container [`migration_due`], in declaration order. `file` must be lock-attached.
pub fn due_migrations(file: &ComposeFile) -> Vec<String> {
    file.containers
        .iter()
        .filter(|(_, container)| migration_due(file, container))
        .map(|(key, _)| key.clone())
        .collect()
}

/// The VM container keys in `needs`, or `engine.sandbox` when the section is
/// the only need: what a message names as needing the adapter.
pub(crate) fn needed_by(needs: &[Need]) -> Vec<&str> {
    let keys: Vec<&str> = needs
        .iter()
        .filter_map(|need| match need {
            Need::VmBundle(key) | Need::VmBinary(key) | Need::VmLocal(key) => Some(key.as_str()),
            Need::Explicit => None,
        })
        .collect();
    if keys.is_empty() {
        vec!["engine.sandbox"]
    } else {
        keys
    }
}

/// `--frozen` never edits the file. A container to rewrite fails first (`VM_SCRIPTS_MISSING`,
/// whose `up` without `--frozen` adds a missing adapter too), then a need with no declared
/// adapter, then an adapter outside [`ADAPTER_RANGE`] in a project with a VM container (spec 7.2,
/// 7.3). `file` must be lock-attached, as for [`needs`].
pub(crate) fn require_declared_adapter(file: &ComposeFile, project_namespace: &str) -> Result<()> {
    let due = due_migrations(file);
    if !due.is_empty() {
        return Err(ComposeError::VmScriptsMissing {
            containers: due.join(", "),
        });
    }
    let adapter = adapter_name(file);
    let needs = needs(file, project_namespace);
    if needs.is_empty() {
        return Ok(());
    }
    let Some(key) = adapter_key(file, adapter)? else {
        return Err(ComposeError::SandboxAdapterNotDeclared {
            adapter: adapter.to_string(),
            needed_by: needed_by(&needs)[0].to_string(),
        });
    };
    if !vm_needs(file).is_empty() {
        refuse_adapter_out_of_range(file, &key, None)?;
    }
    Ok(())
}

/// The longest the sandbox adapter's own graceful VM stop takes
/// (`BOOT_STOP_GRACE` of `sandbox-libkrun`: 10 s cgroup retire + 5 s backend exit).
pub const ADAPTER_VM_STOP_GRACE: Duration = Duration::from_secs(15);
/// What the adapter's stop gets beyond [`ADAPTER_VM_STOP_GRACE`] before compose kills it.
pub const ADAPTER_STOP_MARGIN: Duration = Duration::from_secs(5);

/// The grace for stopping container `key`: `stop_timeout`, but for the sandbox adapter at least
/// [`ADAPTER_VM_STOP_GRACE`] + [`ADAPTER_STOP_MARGIN`], so the adapter is not killed while it ends
/// its VMs.
pub fn stop_grace(file: &ComposeFile, key: &str) -> Duration {
    match adapter_key(file, adapter_name(file)) {
        Ok(Some(adapter)) if adapter == key => file
            .stop_timeout
            .max(ADAPTER_VM_STOP_GRACE + ADAPTER_STOP_MARGIN),
        _ => file.stop_timeout,
    }
}

/// `engine.sandbox.adapter`, else [`DEFAULT_ADAPTER`]. An attached project has
/// no `engine:`, so its VMs go through the default adapter.
pub fn adapter_name(file: &ComposeFile) -> &str {
    file.engine
        .as_ref()
        .and_then(|engine| engine.sandbox.as_ref())
        .map_or(DEFAULT_ADAPTER, |sandbox| sandbox.adapter.as_str())
}

/// The first container that runs `adapter`, known by its package or manifest
/// name, never by its key: the key only becomes `III_WORKER_NAME`.
pub fn adapter_key(file: &ComposeFile, adapter: &str) -> Result<Option<String>> {
    adapter_key_by(file, adapter, |dir| {
        Ok(read_manifest(dir)?.and_then(|manifest| manifest.name))
    })
}

/// [`adapter_key`], with `name_of` as the reader of the manifest name in the folder of a
/// `path://` worker.
pub(crate) fn adapter_key_by(
    file: &ComposeFile,
    adapter: &str,
    name_of: impl Fn(&Path) -> Result<Option<String>>,
) -> Result<Option<String>> {
    for (key, container) in &file.containers {
        let name = match &container.worker {
            WorkerSource::Package { reference } => Some(match &container.resolved_package {
                Some(package) => package
                    .alias_of
                    .clone()
                    .unwrap_or_else(|| package.name.clone()),
                None => crate::registry::split_reference(reference).1,
            }),
            WorkerSource::Path { dir, .. } => name_of(dir)?,
        };
        if name.as_deref() == Some(adapter) {
            return Ok(Some(key.clone()));
        }
    }
    Ok(None)
}

/// The release adapter container `key` runs: what the lock selected, else an exact declared
/// version. `None` for a `path://` adapter, which has no release to check.
fn adapter_version(
    file: &ComposeFile,
    prepared: Option<&PreparedLock>,
    key: &str,
) -> Option<String> {
    let container = file.containers.get(key)?;
    if !matches!(container.worker, WorkerSource::Package { .. }) {
        return None;
    }
    prepared
        .and_then(|prepared| prepared.resolved_version(key).map(str::to_string))
        .or_else(|| {
            container
                .resolved_package
                .as_ref()
                .map(|package| package.version.clone())
        })
        .or_else(|| {
            container
                .version
                .clone()
                .filter(|version| semver::Version::parse(version).is_ok())
        })
}

/// Whether `version` is in [`ADAPTER_RANGE`]. A version that does not parse is not.
fn in_adapter_range(version: &str) -> bool {
    let range = semver::VersionReq::parse(ADAPTER_RANGE).expect("ADAPTER_RANGE parses");
    semver::Version::parse(version).is_ok_and(|version| range.matches(&version))
}

/// `SANDBOX_ADAPTER_TOO_OLD` for adapter container `key` when the release it runs is outside
/// [`ADAPTER_RANGE`].
fn refuse_adapter_out_of_range(
    file: &ComposeFile,
    key: &str,
    prepared: Option<&PreparedLock>,
) -> Result<()> {
    match adapter_version(file, prepared, key) {
        Some(version) if !in_adapter_range(&version) => Err(ComposeError::SandboxAdapterTooOld {
            container: key.to_string(),
            version,
            range: ADAPTER_RANGE.to_string(),
        }),
        _ => Ok(()),
    }
}

/// The rules of spec 4.2, on a lock-attached file: a package whose kind is not known yet is
/// checked for what does not depend on it. A missing `scripts.build`, adapter in `start_after`
/// or bundle `scripts.run` is [`migration_due`], not refused.
pub(crate) fn validate_scripts(file: &ComposeFile) -> Result<()> {
    check_scripts(file, no_vm_here())
}

#[cfg(test)]
tokio::task_local! {
    /// Whether this host runs no VM, in place of the platform's answer.
    pub(crate) static TEST_NO_VM_HERE: bool;
}

/// Whether this host runs no VM: Windows.
fn no_vm_here() -> bool {
    #[cfg(test)]
    if let Ok(no_vm_here) = TEST_NO_VM_HERE.try_with(|no_vm_here| *no_vm_here) {
        return no_vm_here;
    }
    cfg!(windows)
}

/// [`validate_scripts`] without the platform rule. `iii compose build` locks and downloads a
/// file that may run on another machine, so it checks what the file says, not where it runs.
pub(crate) fn validate_script_rules(file: &ComposeFile) -> Result<()> {
    check_scripts(file, false)
}

/// The rules of [`validate_scripts`]; `no_vm_here` refuses any container that runs in a VM.
fn check_scripts(file: &ComposeFile, no_vm_here: bool) -> Result<()> {
    check_sealed(file)?;
    for (key, container) in &file.containers {
        let scripts = &container.scripts;
        // A binary's scripts run on the host like any other's; one in a VM needs its image.
        crate::vm_binary::check(key, container)?;
        if !runs_in_vm(container) {
            if scripts.build.as_deref().is_some_and(is_sandbox_build)
                && !(container.base_image.is_some() && scripts.run.is_none())
            {
                return Err(ComposeError::SandboxBuildWithoutRun {
                    container: key.clone(),
                });
            }
            continue;
        }
        if no_vm_here {
            return Err(ComposeError::SandboxUnsupportedPlatform {
                container: key.clone(),
            });
        }
        let vm_worker = match container.worker {
            WorkerSource::Package { .. } => {
                container.resolved_package.is_none() || is_bundle(container) || is_binary(container)
            }
            WorkerSource::Path { .. } => has_base_image(container),
        };
        if !vm_worker {
            return Err(ComposeError::SandboxRunNotAVmWorker {
                container: key.clone(),
            });
        }
        for (script, command) in [("run", &scripts.run), ("build", &scripts.build)] {
            if let Some(worker) = command
                .as_deref()
                .and_then(call_worker)
                .filter(|worker| worker.as_str() != Some(key.as_str()))
            {
                return Err(ComposeError::SandboxWorkerMismatch {
                    container: key.clone(),
                    script,
                    worker: match worker {
                        serde_json::Value::String(worker) => worker,
                        other => other.to_string(),
                    },
                });
            }
        }
        if let Some(build) = &scripts.build
            && !is_sandbox_build(build)
        {
            return Err(ComposeError::SandboxRunWithoutBuild {
                container: key.clone(),
            });
        }
    }
    Ok(())
}

/// The rules of `fx.sealed`: a sealed worker runs in a VM, the adapter is never one,
/// and Compose alone sets the `III_*` variables of the guest.
fn check_sealed(file: &ComposeFile) -> Result<()> {
    let sealed: Vec<(&String, &Container)> = file
        .containers
        .iter()
        .filter(|(_, container)| container.fx.sealed)
        .collect();
    if sealed.is_empty() {
        return Ok(());
    }
    let adapter = adapter_key(file, adapter_name(file))?;
    for (key, container) in sealed {
        if adapter.as_deref() == Some(key.as_str()) {
            return Err(ComposeError::FxSealedAdapter {
                container: key.clone(),
            });
        }
        if !runs_in_vm(container) {
            return Err(ComposeError::FxSealedNeedsVm {
                container: key.clone(),
            });
        }
        if let Some(name) = container
            .environment
            .keys()
            .find(|name| crate::fx::seal::guest_env::is_reserved_sealed_env(name))
        {
            return Err(ComposeError::FxSealedReservedEnv {
                container: key.clone(),
                name: name.clone(),
            });
        }
    }
    Ok(())
}

/// Whether a VM of `adapter` went with its adapter container: this file
/// declares one, and it is not running here (absent, or exited). An adapter the file does not
/// declare is never presumed gone.
pub(crate) fn adapter_gone(
    file: &ComposeFile,
    adapter: &str,
    children: &crate::lifecycle::Children,
) -> bool {
    adapter_key(file, adapter)
        .ok()
        .flatten()
        .is_some_and(|key| {
            children
                .get(&key)
                .is_none_or(|child| matches!(child.poll(), Outcome::Exited(_)))
        })
}

/// `package://<adapter>` at the newest release in [`ADAPTER_RANGE`], pinned to
/// that exact version.
pub(crate) async fn adapter_request(adapter: &str) -> Result<NewContainer> {
    selected_adapter_request(adapter)
        .await
        .map(|(request, _)| request)
}

async fn selected_adapter_request(
    adapter: &str,
) -> Result<(NewContainer, crate::registry::Selection)> {
    let mut request = edit::parse_worker(adapter)?;
    let Source::Package { reference, version } = &mut request.source else {
        unreachable!("adapter requests are registry packages");
    };
    let mut selection = crate::registry::resolve_selection_on(
        &request.key,
        reference,
        ADAPTER_RANGE,
        crate::registry::Platform::Host,
    )
    .await?;
    *version = Some(selection.package.version.clone());
    // Preserve the range echo unchanged; record separately why the edit is exact.
    selection.derived_pin = selection.root_binding.is_some();
    Ok((request, selection))
}

/// The first pass ([`crate::lockfile::prepare_metadata`]), with the adapter a
/// project with no lock yet would add resolved alongside it, so that inside
/// [`crate::registry::remembering`] adding it costs no round trip after the
/// pass.
///
/// It is waited for only when the pass succeeded and the adapter is to be
/// added: a failed pass, or a project that needs no adapter, does not wait on
/// it. A failure of it is the later, real request's to report.
pub(crate) async fn prepare_metadata_with_adapter_ahead(
    compose: &mut ComposeFile,
    project_namespace: &str,
) -> Result<crate::lockfile::PreparedLock> {
    let adapter = adapter_to_resolve_ahead(compose);
    let ahead = async move {
        if let Some(adapter) = adapter {
            let _ = adapter_request(&adapter).await;
        }
    };
    tokio::pin!(ahead);
    let mut resolved_ahead = false;
    let prepared = {
        let none = BTreeSet::new();
        let first = crate::lockfile::prepare_metadata(compose, &none);
        tokio::pin!(first);
        loop {
            tokio::select! {
                prepared = &mut first => break prepared?,
                () = &mut ahead, if !resolved_ahead => resolved_ahead = true,
            }
        }
    };
    let adds = !needs(compose, project_namespace).is_empty()
        && adapter_key(compose, adapter_name(compose))?.is_none();
    if adds && !resolved_ahead {
        ahead.await;
    }
    Ok(prepared)
}

/// The adapter [`prepare_metadata_with_adapter_ahead`] resolves for `file`, if
/// any.
pub(crate) fn adapter_to_resolve_ahead(file: &ComposeFile) -> Option<String> {
    let adapter = adapter_name(file);
    // The first pass goes to the registry only for a package with no lock, and
    // the adapter takes a resolve slot of its own: only a spare one, so the
    // two never exceed the operator's limit.
    let packages = file
        .containers
        .values()
        .filter(|container| matches!(container.worker, WorkerSource::Package { .. }))
        .count();
    let spare = packages < crate::parallelism::max_parallel_resolves();
    let undeclared = adapter_key(file, adapter).ok()?.is_none();
    (packages > 0 && spare && undeclared && !crate::lockfile::lock_path(&file.path).exists())
        .then(|| adapter.to_string())
}

/// What the sandbox step does to the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdapterChange {
    Upsert(NewContainer),
    Remove(String),
}

/// Whether adapter container `key` is the one Compose generated, which it may refresh or remove.
fn is_generated_adapter(text: &str, file: &ComposeFile, key: &str) -> Result<bool> {
    if !matches!(file.containers[key].worker, WorkerSource::Package { .. }) {
        return Ok(false);
    }
    let graphs = crate::lockfile::graphs(file)?;
    Ok(crate::daemon::generated_dependencies(text, file, &graphs)?.contains(key))
}

/// Adds the adapter a VM needs, re-resolves (`refresh`) or removes
/// (`allow_remove`) the one Compose generated. An operator's adapter, of any
/// key, version or source, written by hand or asked for by name, is never
/// touched. `file` must be lock-attached.
async fn selected_adapter_change(
    text: &str,
    file: &ComposeFile,
    project_namespace: &str,
    refresh: bool,
    allow_remove: bool,
) -> Result<Option<(AdapterChange, Option<crate::registry::Selection>)>> {
    let adapter = adapter_name(file);
    let needed = !needs(file, project_namespace).is_empty();
    let Some(key) = adapter_key(file, adapter)? else {
        if !needed {
            return Ok(None);
        }
        refuse_key_taken(file, adapter)?;
        let (request, selection) = selected_adapter_request(adapter).await?;
        return Ok(Some((AdapterChange::Upsert(request), Some(selection))));
    };
    if !is_generated_adapter(text, file, &key)? {
        return Ok(None);
    }
    if !needed {
        return Ok(allow_remove.then_some((AdapterChange::Remove(key), None)));
    }
    if !refresh {
        return Ok(None);
    }
    let container = &file.containers[&key];
    let (mut request, selection) = selected_adapter_request(adapter).await?;
    let unchanged = matches!(&request.source, Source::Package { version, .. }
        if version.as_deref() == container.version.as_deref());
    request.key = key;
    Ok((!unchanged).then_some((AdapterChange::Upsert(request), Some(selection))))
}

/// What [`migrate`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Migration {
    /// The containers rewritten to the explicit VM mode.
    pub containers: Vec<String>,
    /// The generated adapter it added or updated, when it did.
    pub adapter: Option<AdapterChange>,
}

/// Spec 7.2 and 7.3, run before [`apply_adapter_change`]: updates a generated adapter outside
/// [`ADAPTER_RANGE`] to the newest release in range (7.2), then rewrites the containers 0.26 ran
/// in a VM (7.3). Also adds the adapter container when a container it rewrites needs one and
/// none is declared, as [`selected_adapter_change`] would; [`apply_adapter_change`] keeps re-resolving
/// (`refresh`) and removing (`allow_remove`) it. Edits `edited`, `file` and `prepared` in place
/// and logs each rewrite; writes nothing and acquires nothing: when `adapter` is `Some`, the
/// caller runs `PreparedLock::install`, then writes the file and the lock, as after
/// [`apply_adapter_change`]. `None` when nothing changed. Not called under `--frozen`: there
/// [`require_declared_adapter`] checks for a due migration first and refuses it with
/// `VM_SCRIPTS_MISSING`, whose `up` without `--frozen` also adds a missing adapter; only then
/// does it refuse a missing adapter (`SANDBOX_ADAPTER_NOT_DECLARED`) or an out-of-range one
/// (`SANDBOX_ADAPTER_TOO_OLD`). A rewrite that breaks a rule of spec 4.2 is refused with that
/// rule's code, leaving all three as they were.
pub(crate) async fn migrate(
    path: &Path,
    edited: &mut String,
    file: &mut ComposeFile,
    prepared: &mut PreparedLock,
) -> Result<Option<Migration>> {
    rewrite_due(path, edited, file, prepared, &BTreeSet::new()).await
}

/// [`migrate`] for `iii compose build`, which checks the rewritten scripts with
/// [`validate_script_rules`]: the file may run on another machine than the one that builds it.
pub(crate) async fn migrate_offline(
    path: &Path,
    edited: &mut String,
    file: &mut ComposeFile,
    prepared: &mut PreparedLock,
) -> Result<Option<Migration>> {
    rewrite_checked(
        path,
        edited,
        file,
        prepared,
        &BTreeSet::new(),
        validate_script_rules,
    )
    .await
}

/// [`migrate`], logging no rewrite of the containers in `quiet`: `compose::add` writes the
/// explicit mode of the containers it adds the same way, and they were never migrated.
pub(crate) async fn rewrite_due(
    path: &Path,
    edited: &mut String,
    file: &mut ComposeFile,
    prepared: &mut PreparedLock,
    quiet: &BTreeSet<String>,
) -> Result<Option<Migration>> {
    rewrite_checked(path, edited, file, prepared, quiet, validate_scripts).await
}

/// [`rewrite_due`], checking the rewritten file with `check`.
async fn rewrite_checked(
    path: &Path,
    edited: &mut String,
    file: &mut ComposeFile,
    prepared: &mut PreparedLock,
    quiet: &BTreeSet<String>,
    check: fn(&ComposeFile) -> Result<()>,
) -> Result<Option<Migration>> {
    // What runs in a VM decides, whatever namespace `engine.sandbox` binds: a project with only
    // ephemeral sandboxes keeps its adapter (spec 7.2).
    if vm_needs(file).is_empty() {
        return Ok(None);
    }
    let due = due_migrations(file);
    let adapter = adapter_name(file).to_string();
    let declared = adapter_key(file, &adapter)?;
    let mut update = None;
    match &declared {
        None => {
            refuse_key_taken(file, &adapter)?;
            let (request, selection) = selected_adapter_request(&adapter).await?;
            update = Some((None, request, selection));
        }
        Some(key) => {
            if let Some(version) = adapter_version(file, Some(prepared), key)
                && !in_adapter_range(&version)
            {
                if !is_generated_adapter(edited, file, key)? {
                    return Err(ComposeError::SandboxAdapterTooOld {
                        container: key.clone(),
                        version,
                        range: ADAPTER_RANGE.to_string(),
                    });
                }
                let (mut request, selection) = selected_adapter_request(&adapter).await?;
                request.key.clone_from(key);
                update = Some((Some(version), request, selection));
            }
        }
    }
    let adapter_key = match (&update, declared) {
        (Some((_, request, _)), _) => request.key.clone(),
        (None, Some(key)) => key,
        (None, None) => unreachable!("a missing adapter is always added"),
    };

    let mut text = edited.clone();
    if let Some((_, request, _)) = &update {
        match edit::upsert_container(&text, request)? {
            edit::Outcome::Added(next) | edit::Outcome::Replaced { text: next, .. } => text = next,
            edit::Outcome::Unchanged => {}
        }
    }
    let mut rewritten = Vec::new();
    for key in &due {
        if let Some(rewrite) = edit::explicit_vm_mode(&text, key, &adapter_key)? {
            text = rewrite.text;
            rewritten.push((key.clone(), rewrite.wrapped));
        }
    }
    if update.is_none() && rewritten.is_empty() {
        return Ok(None);
    }

    let mut next = ComposeFile::parse_as_loaded(&text, path)?;
    prepared.attach_to(&mut next);
    check(&next)?;
    crate::dag::validate_dependencies(&next)?;
    *edited = text;
    *file = next;
    if let Some((_, request, selection)) = &update
        && let Source::Package {
            version: Some(version),
            ..
        } = &request.source
    {
        reprepare(
            path,
            edited,
            file,
            prepared,
            &BTreeSet::from([request.key.clone()]),
            &BTreeMap::from([(request.key.clone(), version.clone())]),
            &BTreeMap::from([(request.key.clone(), selection.clone())]),
        )
        .await?;
    }

    if let Some((Some(from), request, _)) = &update
        && let Source::Package {
            version: Some(to), ..
        } = &request.source
    {
        crate::report::daemon_line(
            &format!(
                "{}: sandbox adapter {from} -> {to}, the newest release in {ADAPTER_RANGE}, which \
                 builds VM images",
                request.key
            ),
            false,
        );
    }
    for (key, wrapped) in &rewritten {
        if quiet.contains(key) {
            continue;
        }
        crate::report::daemon_line(
            &format!(
                "{key}: migrated to the explicit VM mode (scripts.build/scripts.run: iii call sandbox::...)"
            ),
            false,
        );
        if *wrapped {
            crate::report::daemon_line(
                &format!(
                    "{key}: scripts.run now runs inside the VM (iii call sandbox::start \
                     command=...); to keep it on the host, set scripts.build (\"\" when there is \
                     nothing to build)"
                ),
                true,
            );
        }
    }
    Ok(Some(Migration {
        containers: rewritten.into_iter().map(|(key, _)| key).collect(),
        adapter: update.map(|(_, request, _)| AdapterChange::Upsert(request)),
    }))
}

/// The adapter's container would go under the key `adapter`. A container
/// already there that is not the adapter is the operator's, and their
/// declaration wins (spec 7.2): refused, never rewritten.
fn refuse_key_taken(file: &ComposeFile, adapter: &str) -> Result<()> {
    if !file.containers.contains_key(adapter) {
        return Ok(());
    }
    Err(ComposeError::InvalidWorkerSpec {
        spec: adapter.to_string(),
        reason: format!(
            "container '{adapter}' does not run the sandbox adapter '{adapter}' (its package or \
             manifest name differs), so Compose will not install the adapter over it. Give that \
             worker the name '{adapter}', rename the container, or set engine.sandbox.adapter to \
             the adapter it runs"
        ),
    })
}

/// `compose::add iii-sandbox`: the engine's router is built in, so the request
/// means its adapter.
pub(crate) fn is_iii_sandbox(worker: &NewContainer) -> bool {
    worker.key == "iii-sandbox" && matches!(worker.source, Source::Package { .. })
}

/// What `compose::add iii-sandbox` asks for: the declared adapter as it is
/// declared, else a new one.
pub(crate) async fn iii_sandbox_request(file: &ComposeFile) -> Result<NewContainer> {
    let adapter = adapter_name(file);
    let Some(key) = adapter_key(file, adapter)? else {
        refuse_key_taken(file, adapter)?;
        // Let the ordinary graph planner resolve the range once. The caller
        // pins that complete selection, rather than resolving here and losing it.
        let mut request = edit::parse_worker(adapter)?;
        if let Source::Package { version, .. } = &mut request.source {
            *version = Some(ADAPTER_RANGE.to_string());
        }
        return Ok(request);
    };
    let container = &file.containers[&key];
    let mut request = edit::parse_worker(&match &container.worker {
        WorkerSource::Package { reference } => format!("package://{reference}"),
        WorkerSource::Path { declared, .. } => declared.clone(),
    })?;
    request.key = key;
    if let Source::Package { version, .. } = &mut request.source {
        version.clone_from(&container.version);
    }
    Ok(request)
}

/// Re-reads `edited` into `current` and prepares the lock again: each `force`d entry at its
/// `selected` version, every other at the version `prepared` chose, so nothing else resolves
/// differently. Only what changed reaches the registry: an entry at the exact version `prepared`
/// already resolved reuses that result.
async fn reprepare(
    path: &Path,
    edited: &str,
    current: &mut ComposeFile,
    prepared: &mut PreparedLock,
    force: &BTreeSet<String>,
    selected: &BTreeMap<String, String>,
    selections: &BTreeMap<String, crate::registry::Selection>,
) -> Result<()> {
    *current = ComposeFile::parse_as_loaded(edited, path)?;
    let mut versions = selected.clone();
    for key in current.containers.keys() {
        if let Some(version) = prepared.resolved_version(key) {
            versions
                .entry(key.clone())
                .or_insert_with(|| version.to_string());
        }
    }
    *prepared = crate::lockfile::prepare_metadata_reusing_selections(
        current, force, &versions, prepared, selections,
    )
    .await?;
    Ok(())
}

/// Applies [`selected_adapter_change`] to `edited` and `current`, then prepares the lock
/// again: the adapter at its exact version, every other entry at the version
/// the first pass chose, so nothing else resolves differently. Only the adapter
/// reaches the registry: the rest reuse what the first pass resolved. Call it
/// before installing, so the adapter downloads with everything else.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_adapter_change(
    path: &Path,
    edited: &mut String,
    current: &mut ComposeFile,
    project_namespace: &str,
    prepared: &mut PreparedLock,
    force: &mut BTreeSet<String>,
    selected: &mut BTreeMap<String, String>,
    refresh: bool,
    allow_remove: bool,
) -> Result<Option<AdapterChange>> {
    // The adapter's range and then its exact version: one request, not two.
    crate::registry::remembering(async move {
        let Some((change, selection)) =
            selected_adapter_change(edited, current, project_namespace, refresh, allow_remove)
                .await?
        else {
            return Ok(None);
        };
        let mut selections = BTreeMap::new();
        let next = match &change {
            AdapterChange::Upsert(request) => {
                if let Some(selection) = selection {
                    selections.insert(request.key.clone(), selection);
                }
                if let Source::Package {
                    version: Some(version),
                    ..
                } = &request.source
                {
                    force.insert(request.key.clone());
                    selected.insert(request.key.clone(), version.clone());
                }
                match edit::upsert_container(edited, request)? {
                    edit::Outcome::Added(text) | edit::Outcome::Replaced { text, .. } => Some(text),
                    edit::Outcome::Unchanged => None,
                }
            }
            AdapterChange::Remove(key) => edit::remove_container(edited, key)?,
        };
        if let Some(next) = next {
            *edited = next;
        }
        reprepare(
            path,
            edited,
            current,
            prepared,
            force,
            selected,
            &selections,
        )
        .await?;
        Ok(Some(change))
    })
    .await
}

/// What only the adapter container gets, over its own environment: the worker
/// token, the host directories a guest may mount from (the compose file's, the
/// package cache, and each `vm_dirs`), the one of them that holds the project, which sealed
/// mounts must be inside, and `III_DISABLE_TRACE_PAYLOADS` so iii-sdk records
/// no handler input (`auth`, the guest `env`, `channel.access_key`) as the
/// `iii.invocation.input` span event.
pub(crate) fn adapter_env(
    token: &str,
    compose_file: &Path,
    package_cache: &Path,
    vm_dirs: &[&Path],
) -> BTreeMap<String, String> {
    let compose_dir = compose_file.parent().unwrap_or(Path::new(""));
    // A root that cannot be joined (a path separator in it) is dropped alone and
    // loudly, so the others survive; the adapter then refuses host_path
    // mounts under the dropped one (S501).
    let roots: Vec<&Path> = [compose_dir, package_cache]
        .into_iter()
        .chain(vm_dirs.iter().copied())
        .filter(|root| {
            let joinable = std::env::join_paths([root]).is_ok();
            if !joinable {
                crate::report::daemon_line(
                    &format!(
                        "sandbox: {} contains a path separator, so it is not a host root for \
                         the adapter; host_path mounts under it will be refused",
                        root.display()
                    ),
                    true,
                );
            }
            joinable
        })
        .collect();
    // iii fx: unset when the compose directory is no host root.
    let project_root = (!compose_dir.as_os_str().is_empty() && roots.contains(&compose_dir))
        .then(|| compose_dir.to_string_lossy().into_owned());
    let roots = std::env::join_paths(roots).unwrap_or_default();
    let mut env = BTreeMap::from([
        ("III_SANDBOX_WORKER_TOKEN".to_string(), token.to_string()),
        (
            "III_SANDBOX_HOST_ROOTS".to_string(),
            roots.to_string_lossy().into_owned(),
        ),
        ("III_DISABLE_TRACE_PAYLOADS".to_string(), "1".to_string()),
    ]);
    if let Some(root) = project_root {
        env.insert("III_SANDBOX_PROJECT_ROOT".to_string(), root);
    }
    env
}

/// Lays [`adapter_env`] over `user_env` when `key` is this project's adapter
/// container, and only then: the token never reaches a container that runs
/// user code. It goes after the operator's own variables, so an operator
/// `III_DISABLE_TRACE_PAYLOADS=0` cannot undo it.
pub(crate) fn layer_adapter_env(
    file: &ComposeFile,
    key: &str,
    token: &str,
    package_cache: &Path,
    user_env: &mut BTreeMap<String, String>,
) -> Result<()> {
    if adapter_key(file, adapter_name(file))?.as_deref() == Some(key) {
        // `path://../w` puts a VM's own directory outside the compose file's.
        // shortcut: read when the adapter starts, so such a VM added while it
        // runs is refused (S501) until the adapter restarts.
        let vm_dirs: Vec<&Path> = vm_needs(file)
            .into_iter()
            .filter_map(|need| match need {
                Need::VmLocal(vm) => file.containers[&vm].worker_dir(),
                Need::VmBundle(_) | Need::VmBinary(_) | Need::Explicit => None,
            })
            .collect();
        user_env.extend(adapter_env(token, &file.path, package_cache, &vm_dirs));
    }
    Ok(())
}

/// `path` as the UTF-8 the adapter is handed, or the container's start fails.
fn utf8_path(key: &str, path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| ComposeError::SpawnFailed {
            container: key.to_string(),
            message: format!(
                "{} is not UTF-8, so the sandbox adapter cannot be handed it",
                path.display()
            ),
        })
}

/// Lays `III_PACKAGE_DIR` and `III_PACKAGE_NAME` over `user_env` when container `key` is a
/// registry bundle, in a VM or on the host (spec 7.5): its `.iii/workers/<container>/`, and its
/// manifest name, which for an alias is the package it stands for.
pub(crate) fn layer_package_env(
    file: &ComposeFile,
    key: &str,
    user_env: &mut BTreeMap<String, String>,
) -> Result<()> {
    let Some(container) = file.containers.get(key) else {
        return Ok(());
    };
    let WorkerSource::Package { reference } = &container.worker else {
        return Ok(());
    };
    // A package's scripts reach its directory: a host `scripts.run` of a binary runs the build
    // copied there (spec 4.2, 7.5).
    let scripts = &container.scripts;
    let has_scripts = [
        &scripts.build,
        &scripts.pre_run,
        &scripts.run,
        &scripts.post_run,
    ]
    .into_iter()
    .any(Option::is_some);
    if !is_bundle(container) && !runs_in_vm(container) && !has_scripts {
        return Ok(());
    }
    if let Some(package) = &container.resolved_package {
        user_env.insert(vm_call::PACKAGE_KIND_ENV.to_string(), package.kind.clone());
    }
    let name = match &container.resolved_package {
        Some(package) => package
            .alias_of
            .clone()
            .unwrap_or_else(|| package.name.clone()),
        None => crate::registry::split_reference(reference).1,
    };
    let compose_file = crate::spawn::canonical_compose_file(&file.path);
    let compose_dir = compose_file.parent().unwrap_or(Path::new("."));
    user_env.extend([
        (
            vm_call::PACKAGE_DIR_ENV.to_string(),
            utf8_path(key, &crate::build_record::package_dir(compose_dir, key))?,
        ),
        (vm_call::PACKAGE_NAME_ENV.to_string(), name),
    ]);
    Ok(())
}

/// The reserved variables that are inputs of `sandbox::start` and `sandbox::build` themselves,
/// which never reach the guest (spec 8.3, 9.4). A container's own variables all do.
fn host_only(name: &str) -> bool {
    crate::spawn::RESERVED_ENV.contains(&name)
        && (name == "III_URL"
            || name.starts_with("III_SANDBOX_")
            || [
                vm_call::BUILD_DIR_ENV,
                vm_call::BUILD_TIMEOUT_ENV,
                vm_call::BUILD_BASE_IMAGE_ENV,
                vm_call::BUILD_WORKER_ENV,
                vm_call::BUILD_COMPOSE_FILE_ENV,
                vm_call::PACKAGE_DIR_ENV,
                vm_call::PACKAGE_NAME_ENV,
                vm_call::PACKAGE_KIND_ENV,
                vm_call::CALL_DEFAULTS_ENV,
            ]
            .contains(&name))
}

/// Lays what `sandbox::start` and `sandbox::build` read over `user_env` when container `key`
/// [`runs_in_vm`], and only then (spec 8.3). The token only opens this container's VM: the
/// project's stays with the adapter.
pub(crate) fn layer_own_vm_env(
    file: &ComposeFile,
    key: &str,
    project_token: &str,
    state_dir: &Path,
    project_namespace: &str,
    user_env: &mut BTreeMap<String, String>,
) -> Result<()> {
    let Some(container) = file
        .containers
        .get(key)
        .filter(|container| runs_in_vm(container))
    else {
        return Ok(());
    };
    let source = match container.worker_dir() {
        Some(worker_dir) => (
            vm_call::WORKER_DIR_ENV.to_string(),
            utf8_path(key, worker_dir)?,
        ),
        None => {
            // A local directory the container declares itself is not its package either.
            user_env.remove(vm_call::WORKER_DIR_ENV);
            layer_package_env(file, key, user_env)?;
            (
                vm_call::PACKAGE_DIR_ENV.to_string(),
                user_env[vm_call::PACKAGE_DIR_ENV].clone(),
            )
        }
    };
    // The guest gets its own variables and what it reads of the reserved contract, such as the
    // namespace readiness watches; the adapter gives it its engine URL.
    let worker_env_keys: Vec<&str> = user_env
        .keys()
        .map(String::as_str)
        .chain(crate::spawn::RESERVED_ENV)
        .chain([crate::spawn::HOST_USER_ID_ENV])
        .filter(|name| !host_only(name))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // A JSON list: a name is taken whole, whatever it holds, never split into others.
    let worker_env_keys = serde_json::Value::from(worker_env_keys).to_string();
    // `iii` in the command is this binary. A PATH that cannot lead with its directory is left as
    // it is.
    // shortcut: a user-set PATH reaches the guest with this host directory first, which matches
    // nothing there; hand the guest the user's own value if that ever matters.
    let path = user_env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let path = std::env::current_exe()
        .ok()
        .and_then(|binary| Some(binary.parent()?.to_path_buf()))
        .and_then(|lead| {
            std::env::join_paths(std::iter::once(lead).chain(std::env::split_paths(&path))).ok()
        })
        .and_then(|path| path.into_string().ok());
    if let Some(path) = path {
        user_env.insert("PATH".to_string(), path);
    }
    let compose_file = crate::spawn::canonical_compose_file(&file.path);
    let compose_dir = compose_file.parent().unwrap_or(Path::new("."));
    let state_key = state_key(state_dir, key);
    user_env.extend([
        (
            vm_call::TOKEN_ENV.to_string(),
            contract::scoped_auth_token(project_token, &state_key),
        ),
        (vm_call::STATE_KEY_ENV.to_string(), state_key),
        (
            vm_call::ADAPTER_ENV.to_string(),
            adapter_name(file).to_string(),
        ),
        (
            vm_call::ADAPTER_NAMESPACE_ENV.to_string(),
            project_namespace.to_string(),
        ),
        source,
        (vm_call::WORKER_ENV_KEYS_ENV.to_string(), worker_env_keys),
        (
            vm_call::STOP_TIMEOUT_ENV.to_string(),
            file.stop_timeout.as_millis().to_string(),
        ),
        (
            vm_call::BUILD_DIR_ENV.to_string(),
            utf8_path(key, &crate::build_record::build_dir(compose_dir, key))?,
        ),
        (
            vm_call::BUILD_BASE_IMAGE_ENV.to_string(),
            container.base_image.clone().unwrap_or_default(),
        ),
        (
            vm_call::BUILD_WORKER_ENV.to_string(),
            crate::build_record::plan_worker(
                &compose_file,
                key,
                match &container.worker {
                    WorkerSource::Path { declared, .. } => declared.clone(),
                    WorkerSource::Package { reference } => format!("package://{reference}"),
                },
            )?,
        ),
        (
            vm_call::BUILD_TIMEOUT_ENV.to_string(),
            container.scripts.build_timeout.as_millis().to_string(),
        ),
        (
            vm_call::BUILD_COMPOSE_FILE_ENV.to_string(),
            utf8_path(key, &compose_file)?,
        ),
    ]);
    Ok(())
}

/// The VM of container `key` can have the project's library, as `iii call` will read it from
/// `user_env`, which [`layer_own_vm_env`] laid. Its build and its start check it first, so a VM
/// that cannot fails before them, with what to do. A stop does not: a library changed since the
/// start never keeps its `post_run` from running.
pub(crate) fn check_vm_library(
    file: &ComposeFile,
    key: &str,
    user_env: &BTreeMap<String, String>,
) -> Result<()> {
    if !file.containers.get(key).is_some_and(runs_in_vm) {
        return Ok(());
    }
    vm_call::mounts(user_env, key)
        .map(drop)
        .map_err(|message| ComposeError::SpawnFailed {
            container: key.to_string(),
            message,
        })
}

/// What `build.json` records of the project's adapter after a VM build: what `adapter::info` says,
/// or its name alone when it does not answer.
pub(crate) async fn vm_adapter(ctx: &LifecycleCtx<'_>, key: &str) -> crate::build_step::VmAdapter {
    let name = adapter_name(ctx.file);
    let info = start_call::<contract::AdapterInfo>(
        ctx.engine,
        key,
        name,
        ctx.project_namespace,
        contract::ADAPTER_INFO_SUFFIX,
        &contract::AdapterInfoRequest {},
        CALL_SLACK,
        true,
    )
    .await;
    match info {
        Ok(info) => crate::build_step::VmAdapter {
            name: info.adapter,
            version: info.adapter_version,
            contract: (info.contract.major, info.contract.minor),
        },
        Err(_) => crate::build_step::VmAdapter {
            name: name.to_string(),
            version: String::new(),
            contract: (contract::CONTRACT_MAJOR, contract::CONTRACT_MINOR),
        },
    }
}

/// The VM's identity at the adapter: hex SHA-256 over the project's state
/// directory, a NUL, then the container key.
pub fn state_key(state_dir: &Path, key: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(state_dir.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(key.as_bytes());
    hex::encode(digest.finalize())
}

/// The `vm_id` the adapter gives `state_key`: the first 32 hex chars of its
/// SHA-256. shortcut: the contract calls `vm_id` opaque and this is
/// sandbox-libkrun's derivation, so another adapter answers S504 to it; add a
/// call by `state_key` to the contract if one ships.
fn vm_id(state_key: &str) -> String {
    hex::encode(Sha256::digest(state_key))[..32].to_string()
}

/// iii fx: the adapters whose VM ids [`vm_id`] derives, by the name they give themselves in
/// `adapter::info`. A known derivation, not a proof: adapters are trusted code, and one that lies
/// about its name breaks far more than this check. For any other adapter, an answer about a
/// derived id is no evidence that a sealed run ended.
pub(crate) const DERIVED_VM_ID_ADAPTERS: &[&str] = &["sandbox-libkrun"];

/// iii fx: whether Compose derives the VM ids of `adapter`, the name from its `adapter::info`.
pub(crate) fn derives_vm_ids(adapter: &str) -> bool {
    DERIVED_VM_ID_ADAPTERS.contains(&adapter)
}

/// How long an adapter may take to register a function that Compose calls once it runs, such as
/// `adapter::info` or `worker::stop`: it registers them one by one after it connects, and Compose
/// reports it ready once it connects. Short under test.
pub(crate) const INFO_RETRY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// The pause between asks of a function that the adapter has not registered yet.
pub(crate) const REGISTER_POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 200 });
/// How long an adapter call waits for the engine to reconnect; short under test.
const RECONNECT_GRACE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 10 });
/// `worker::destroy` removes a VM's whole state, rootfs included.
const DESTROY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `worker::destroy` is asked again while the adapter aborts a stopped build of the same
/// state (S509); short under test.
const BUILD_ABORT_GRACE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });
/// The pause between those asks.
const BUILD_ABORT_RETRY: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 500 });
/// A status call's budget, and what a stop call gets beyond its grace.
const CALL_SLACK: Duration = Duration::from_secs(10);

/// VM container `key` at instance 0, which no boot is: the adapter answers with the one it holds.
fn boot_probe(ctx: &LifecycleCtx<'_>, key: &str) -> VmRecord {
    VmRecord {
        adapter: adapter_name(ctx.file).to_string(),
        namespace: ctx.project_namespace.to_string(),
        vm_id: vm_id(&state_key(ctx.state_dir, key)),
        instance: 0,
    }
}

/// The functions of an adapter that Compose calls as soon as the adapter is ready.
const CALLED_WHEN_READY: [&str; 3] = [contract::ADAPTER_INFO_SUFFIX, WORKER_STATUS, WORKER_STOP];

/// When container `key` is the project's adapter, waits up to [`INFO_RETRY`] for it to register
/// the functions that Compose calls as soon as it is ready: a worker is ready once it connects,
/// and an adapter registers its functions one by one after that. The daemon log names one still
/// not registered then; a sealed start or settle waits for it again (see [`registering`]). An
/// adapter `child` that exits in the wait did not get ready.
pub(crate) async fn await_adapter_functions(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    child: &crate::lifecycle::Child,
) -> crate::error::Result<()> {
    let adapter = adapter_name(ctx.file);
    if !matches!(adapter_key(ctx.file, adapter), Ok(Some(found)) if found == key) {
        return Ok(());
    }
    let wanted: Vec<String> = CALLED_WHEN_READY
        .iter()
        .map(|suffix| adapter_function_id(adapter, suffix))
        .collect();
    let deadline = tokio::time::Instant::now() + INFO_RETRY;
    let mut missing = wanted.clone();
    loop {
        if let Outcome::Exited(status) = child.poll() {
            return Err(ComposeError::ChildExitedBeforeReady {
                container: key.to_string(),
                code: status.code().unwrap_or(-1),
                tail: crate::engine::log_tail(ctx.logs.dir(), key),
            });
        }
        let listed = tokio::time::timeout_at(
            deadline,
            ctx.engine.unregistered(ctx.project_namespace, key, &wanted),
        )
        .await;
        match listed {
            // No answer from the engine: each call waits for itself.
            Ok(Err(_)) => return Ok(()),
            Ok(Ok(now_missing)) if now_missing.is_empty() => return Ok(()),
            Ok(Ok(now_missing)) => missing = now_missing,
            // A list still out at the deadline: the last one names what is missing.
            Err(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            crate::report::daemon_line(
                &format!(
                    "{key}: the adapter has not registered {} {}s after it connected; a sealed \
                     start or settle waits for it again",
                    missing.join(", "),
                    INFO_RETRY.as_secs()
                ),
                true,
            );
            return Ok(());
        }
        tokio::time::sleep(REGISTER_POLL).await;
    }
}

/// The boot of container `key`, one that [`runs_own_vm`], that is running at its adapter: the VM
/// outlived the `iii call sandbox::start` that ran it, and the next one reattaches. Its guest is not a
/// stranger holding the worker's name. A boot still preparing cannot hold that name yet.
pub(crate) async fn own_vm_running(ctx: &LifecycleCtx<'_>, key: &str) -> Option<VmRecord> {
    running_boot(ctx, key, Duration::ZERO).await
}

/// [`own_vm_running`], with a function that the adapter has not registered asked again for up to
/// `registering` (see [`until_registered`]).
async fn running_boot(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    registering: Duration,
) -> Option<VmRecord> {
    if !runs_own_vm(ctx.file, key) || ctx.engine.has_exited() {
        return None;
    }
    let probe = boot_probe(ctx, key);
    let latest = superseded_by(&status_of(ctx, &probe, registering).await, &probe)?;
    let status = status_of(ctx, &latest, registering).await.ok()?;
    matches!(status.state, State::Running).then_some(latest)
}

/// What [`stop_own_vm`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VmStop {
    /// It found none running, or the status probe gave no answer: no proof that none runs.
    None,
    /// The adapter confirmed the stop.
    Stopped,
    /// One ran, and the adapter did not confirm its stop.
    Unconfirmed(NotEnded),
}

/// Why the adapter does not say that a boot ended: it gave no answer, or one that does not say so.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NotEnded {
    /// Why, when Compose knows more than that: such as the function of the adapter that the
    /// engine had no registration of, also after the wait of [`until_registered`].
    pub(crate) why: Option<String>,
}

impl NotEnded {
    /// The engine had no `function`, an id of the adapter: the adapter does not run, or does not
    /// serve it.
    pub(crate) fn unregistered(function: &str) -> Self {
        Self::because(format!(
            "the engine had no {function}: the adapter does not run, or does not serve it"
        ))
    }

    pub(crate) fn because(why: String) -> Self {
        Self { why: Some(why) }
    }

    /// What a refusal adds for it: why, else nothing.
    pub(crate) fn note(&self) -> String {
        self.why
            .as_ref()
            .map_or_else(String::new, |why| format!(" ({why})"))
    }
}

/// Stops what [`own_vm_running`] finds, for a start that must boot the VM anew or a `down`. One
/// that does not stop keeps the name, which the start then refuses.
pub(crate) async fn stop_own_vm(ctx: &LifecycleCtx<'_>, key: &str) -> VmStop {
    stop_vm(ctx, key, Duration::ZERO).await
}

/// iii fx: [`stop_own_vm`] for a sealed start, or the settle of a sealed stop that the adapter
/// did not confirm. Both can come right after the adapter starts, so a function that it has not
/// registered yet is asked again (see [`registering`]).
pub(crate) async fn stop_earlier_run(ctx: &LifecycleCtx<'_>, key: &str) -> VmStop {
    stop_vm(ctx, key, registering(ctx).await).await
}

/// iii fx: how long a sealed start or settle asks again a function that the adapter has not
/// registered (see [`until_registered`]): [`INFO_RETRY`], as it can come right after the adapter
/// starts. Zero when the worker of the project's adapter container is not connected: none of its
/// functions comes then, and a `down` with the adapter gone does not wait for each worker.
pub(crate) async fn registering(ctx: &LifecycleCtx<'_>) -> Duration {
    let connected = match adapter_key(ctx.file, adapter_name(ctx.file)) {
        Ok(Some(key)) => ctx
            .engine
            .is_registered(ctx.project_namespace, &key)
            .await
            .unwrap_or(true),
        // An adapter that the file does not run, or a file that does not read: Compose cannot
        // tell, so it waits.
        _ => true,
    };
    if connected {
        INFO_RETRY
    } else {
        Duration::ZERO
    }
}

async fn stop_vm(ctx: &LifecycleCtx<'_>, key: &str, registering: Duration) -> VmStop {
    let Some(running) = running_boot(ctx, key, registering).await else {
        return VmStop::None;
    };
    let reply = stop_of(ctx, &running, registering).await;
    match ended_by(&reply, &running, WORKER_STOP) {
        Ok(()) => VmStop::Stopped,
        Err(not_ended) => VmStop::Unconfirmed(not_ended),
    }
}

/// iii fx: whether the adapter says that no VM of container `key` runs: it holds no boot of its
/// state, or the latest one ended. One that does not answer says nothing. For a sealed start or
/// settle, so a function that the adapter has not registered yet is asked again (see
/// [`registering`]).
pub(crate) async fn own_vm_ended(
    ctx: &LifecycleCtx<'_>,
    key: &str,
) -> std::result::Result<(), NotEnded> {
    if ctx.engine.has_exited() {
        return Err(NotEnded::default());
    }
    let registering = registering(ctx).await;
    let probe = boot_probe(ctx, key);
    let reply = status_of(ctx, &probe, registering).await;
    match superseded_by(&reply, &probe) {
        Some(latest) => ended_by(
            &status_of(ctx, &latest, registering).await,
            &latest,
            WORKER_STATUS,
        ),
        None => ended_by(&reply, &probe, WORKER_STATUS),
    }
}

/// iii fx: stops `boot`, the exact boot of a sealed run at the adapter that ran it, and says
/// whether the adapter confirms that it ended. An S504 counts for this boot only. When another
/// boot of its state is live (S503), that one must stop too. The settle that asks can come right
/// after the adapter starts, so a `worker::stop` that it has not registered yet is asked again
/// (see [`registering`]).
pub(crate) async fn stop_sealed_boot(
    ctx: &LifecycleCtx<'_>,
    boot: &VmRecord,
) -> std::result::Result<(), NotEnded> {
    if ctx.engine.has_exited() {
        return Err(NotEnded::default());
    }
    let registering = registering(ctx).await;
    let mut reply = stop_of(ctx, boot, registering).await;
    if let Some(live) = superseded_by(&reply, boot) {
        reply = stop_of(ctx, &live, registering).await;
    }
    ended_by(&reply, boot, WORKER_STOP)
}

/// Whether a `worker::stop` or `worker::status` reply says that the boot ended: stopped, exited,
/// or gone from the adapter (S504). No answer, and a boot superseded by another, say nothing.
fn says_ended(reply: &std::result::Result<WorkerStatus, iii_sdk::Error>) -> bool {
    match reply {
        Ok(status) => matches!(status.state, State::Exited | State::Stopped),
        Err(error) => sandbox_code(error) == Some(SandboxErrorCode::S504),
    }
}

/// [`says_ended`] of a reply to `suffix` of `vm`'s adapter, which it names when the engine had no
/// such function.
fn ended_by(
    reply: &std::result::Result<WorkerStatus, iii_sdk::Error>,
    vm: &VmRecord,
    suffix: &str,
) -> std::result::Result<(), NotEnded> {
    match reply {
        _ if says_ended(reply) => Ok(()),
        Err(error) if not_registered(error) => Err(NotEnded::unregistered(&adapter_function_id(
            &vm.adapter,
            suffix,
        ))),
        _ => Err(NotEnded::default()),
    }
}

/// Whether `error` is the engine's answer to a call of a function that no worker registered.
pub(crate) fn not_registered(error: &iii_sdk::Error) -> bool {
    matches!(error, iii_sdk::Error::Remote { code, .. } if code == "function_not_found")
}

/// Asks `ask` until it gives an answer other than a function that is not registered, which
/// `unregistered` tells. An adapter registers its functions one by one after it connects, and
/// Compose reports it ready once it connects: the engine answers `function_not_found` to a call
/// in that window, as it does when no adapter runs. So that answer is asked again for up to
/// `registering` from the first one, and one still not registered then is the answer. With
/// `registering` zero, the first answer is.
pub(crate) async fn until_registered<T, E, F>(
    registering: Duration,
    unregistered: impl Fn(&E) -> bool,
    mut ask: impl FnMut() -> F,
) -> std::result::Result<T, E>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
{
    let mut missing_since = None;
    loop {
        let reply = ask().await;
        let now = tokio::time::Instant::now();
        match &reply {
            Err(error)
                if unregistered(error) && now < *missing_since.get_or_insert(now) + registering =>
            {
                tokio::time::sleep(REGISTER_POLL).await;
                // `unregistered` can also stop the wait, such as on a shutdown: no ask after it.
                if !unregistered(error) {
                    return reply;
                }
            }
            _ => return reply,
        }
    }
}

/// [`worker_status`] of `vm` for `ctx`, with `registering` for [`until_registered`].
async fn status_of(
    ctx: &LifecycleCtx<'_>,
    vm: &VmRecord,
    registering: Duration,
) -> std::result::Result<WorkerStatus, iii_sdk::Error> {
    until_registered(registering, not_registered, || {
        worker_status(ctx.engine.client(), vm, ctx.sandbox_token)
    })
    .await
}

/// [`worker_stop`] of `vm` for `ctx`, with its `stop_timeout` as the grace and `registering` for
/// [`until_registered`].
async fn stop_of(
    ctx: &LifecycleCtx<'_>,
    vm: &VmRecord,
    registering: Duration,
) -> std::result::Result<WorkerStatus, iii_sdk::Error> {
    until_registered(registering, not_registered, || {
        worker_stop(
            ctx.engine.client(),
            vm,
            ctx.sandbox_token,
            ctx.file.stop_timeout,
        )
    })
    .await
}

/// [`call`] for `destroy_vm`: retry idempotent adapter calls after an engine reconnect,
/// unless the managed engine exited. Reconnects get [`RECONNECT_GRACE`], while the first
/// connection gets `timeout`. Missing functions get [`INFO_RETRY`] while registering.
#[allow(clippy::too_many_arguments)]
async fn start_call<T: serde::de::DeserializeOwned>(
    engine: &EngineClient,
    container: &str,
    adapter: &str,
    namespace: &str,
    suffix: &str,
    request: &impl serde::Serialize,
    timeout: Duration,
    mut registering: bool,
) -> std::result::Result<T, iii_sdk::Error> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut missing_since = None;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let client = engine.client();
        let reply = match client.get_connection_state() {
            IIIConnectionState::Connected | IIIConnectionState::Reconnecting => {
                send(client, adapter, namespace, suffix, request, left).await
            }
            _ => call(client, adapter, namespace, suffix, request, left).await,
        };
        let now = tokio::time::Instant::now();
        match &reply {
            Err(iii_sdk::Error::NotConnected) if now < deadline && !engine.has_exited() => {
                let wait = RECONNECT_GRACE.min(deadline - now);
                crate::report::daemon_line(
                    &reconnect_line(container, &adapter_function_id(adapter, suffix), wait),
                    true,
                );
                if tokio::time::timeout(wait, connection(client, true))
                    .await
                    .is_err()
                {
                    return reply;
                }
                (registering, missing_since) = (true, None);
            }
            Err(iii_sdk::Error::Remote { code, .. })
                if registering
                    && code == "function_not_found"
                    && now < deadline
                    && now < *missing_since.get_or_insert(now) + INFO_RETRY =>
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            _ => return reply,
        }
    }
}

/// What [`start_call`] prints while `container` waits up to `wait` for the
/// engine to come back.
fn reconnect_line(container: &str, function: &str, wait: Duration) -> String {
    format!(
        "{container}: no engine connection for {function}; waiting up to {}s for it to come back",
        wait.as_millis().div_ceil(1000)
    )
}

/// `worker::destroy` for VM container `key`'s state, by its `state_key`. The
/// adapter refuses it while the VM runs, so it goes after the stop, and once more
/// after stopping a VM the refusal names: one whose `iii call sandbox::start` died is up
/// until its lease ends it, and nothing asks again then. A build of the same state that the
/// adapter is still aborting refuses it too (S509): the caller stops the build first, and the
/// destroy is asked again for [`BUILD_ABORT_GRACE`]. A failure only leaves the state behind, and
/// says where.
pub(crate) async fn destroy_vm(
    ctx: &LifecycleCtx<'_>,
    key: &str,
    adapter: &str,
    namespace: &str,
    prune: bool,
) {
    let state_key = state_key(ctx.state_dir, key);
    let vm_id = vm_id(&state_key);
    // An adapter without `worker.prune` ignores `prune: false` and deletes everything: a destroy
    // that keeps the data asks it first, and leaves the VM alone rather than delete it (spec 7.2).
    if !prune {
        let info = start_call::<contract::AdapterInfo>(
            ctx.engine,
            key,
            adapter,
            namespace,
            contract::ADAPTER_INFO_SUFFIX,
            &contract::AdapterInfoRequest {},
            DESTROY_TIMEOUT,
            true,
        )
        .await;
        let unsupported = match info {
            Ok(info) if info.supports(contract::FEATURE_PRUNE) => None,
            Ok(info) => Some(format!(
                "{adapter} {} cannot keep its data (no {})",
                info.adapter_version,
                contract::FEATURE_PRUNE
            )),
            Err(error) => Some(format!(
                "{adapter} did not say whether it keeps a VM's data: {}",
                spawn_failed_message(&error)
            )),
        };
        if let Some(reason) = unsupported {
            crate::report::daemon_line(
                &format!(
                    "{key}: kept VM {vm_id}: {reason}; its state stays in \
                     ~/.iii/sandbox/workers/{vm_id}, and a container added again as {key} boots \
                     with it"
                ),
                true,
            );
            return;
        }
    }
    let request = WorkerDestroyRequest {
        auth: ctx.sandbox_token.to_string(),
        state_key: state_key.clone(),
        prune,
    };
    // Registering: an adapter started for this call may not list it yet.
    let destroy = || {
        start_call::<WorkerDestroyResponse>(
            ctx.engine,
            key,
            adapter,
            namespace,
            WORKER_DESTROY,
            &request,
            DESTROY_TIMEOUT,
            true,
        )
    };
    let aborting_until = tokio::time::Instant::now() + BUILD_ABORT_GRACE;
    let mut stopped_boot = false;
    let mut destroyed = destroy().await;
    while let Err(error) = &destroyed {
        if sandbox_code(error) == Some(SandboxErrorCode::S509)
            && tokio::time::Instant::now() < aborting_until
        {
            tokio::time::sleep(BUILD_ABORT_RETRY).await;
        } else if !stopped_boot
            && stop_busy_boot(
                ctx.engine,
                adapter,
                namespace,
                error,
                ctx.sandbox_token,
                ctx.file.stop_timeout,
            )
            .await
        {
            stopped_boot = true;
        } else {
            break;
        }
        destroyed = destroy().await;
    }
    match destroyed {
        Ok(reply) => {
            if let Some(mut line) = destroyed_line(&state_key, prune, &reply) {
                // The data belongs to the container key (spec 8.2).
                if !prune && !reply.kept.is_empty() {
                    line.push_str(&format!("; a container added again as {key} boots with it"));
                }
                crate::report::daemon_line(&format!("{key}: {line}"), false);
            }
        }
        Err(error) => {
            let error = ComposeError::EngineCallFailed {
                function: adapter_function_id(adapter, WORKER_DESTROY),
                message: spawn_failed_message(&error),
            };
            crate::report::daemon_line(
                &format!(
                    "{key}: could not destroy VM {vm_id} through {adapter}: {error}; its state \
                     stays in ~/.iii/sandbox/workers/{vm_id}"
                ),
                true,
            );
        }
    }
}

/// What a destroy of the VM of `state_key` did, as `compose::remove` says it
/// (spec 8.2): `None` when there was nothing to remove and nothing stayed.
pub(crate) fn destroyed_line(
    state_key: &str,
    prune: bool,
    reply: &WorkerDestroyResponse,
) -> Option<String> {
    let kept = reply.kept.join(", ");
    match (reply.destroyed, prune, kept.is_empty()) {
        (true, true, _) => Some(format!("removed the VM state and data of {state_key}")),
        (true, false, false) => Some(format!(
            "removed the VM state of {state_key}; kept its data in {kept}"
        )),
        (true, false, true) => Some(format!("removed the VM state of {state_key}")),
        (false, _, false) => Some(format!(
            "no VM state for {state_key}; its data stays in {kept}"
        )),
        (false, _, true) => None,
    }
}

/// Stops the VM a 0.26 daemon left running for container `key` (its `vm` record in
/// `state.json`), before the container's first build (spec 7.3, step 2), and forgets it. One the
/// adapter no longer holds is already stopped. A stop nobody answers fails the start, and the
/// next one asks again. `worker::destroy` is never called: the VM's data stays.
pub(crate) async fn stop_legacy_vm(ctx: &LifecycleCtx<'_>, key: &str) -> Result<()> {
    let Some(vm) = ctx.legacy_vm(key) else {
        return Ok(());
    };
    let (client, token) = (ctx.engine.client(), ctx.sandbox_token);
    let mut reply = worker_stop(client, &vm, token, ctx.file.stop_timeout).await;
    if let Some(live) = superseded_by(&reply, &vm) {
        reply = worker_stop(client, &live, token, ctx.file.stop_timeout).await;
    }
    if let Err(error) = &reply
        && !matches!(
            sandbox_code(error),
            Some(SandboxErrorCode::S503 | SandboxErrorCode::S504)
        )
    {
        return Err(ComposeError::SpawnFailed {
            container: key.to_string(),
            message: format!(
                "could not stop VM {} instance {} that a 0.26 daemon left running: {}",
                vm.vm_id,
                vm.instance,
                spawn_failed_message(error)
            ),
        });
    }
    ctx.forget_legacy_vm(key);
    crate::report::daemon_line(
        &format!(
            "{key}: stopped VM {} instance {}, which a 0.26 daemon left running",
            vm.vm_id, vm.instance
        ),
        false,
    );
    Ok(())
}

/// What a reopened project does with a recorded VM. With its owner gone, the
/// adapter's lifeline took it; otherwise `worker::status` decides, and a reply
/// that says nothing adopts it, to be stopped when its container next starts.
pub(crate) fn vm_reconciliation(
    owner_alive: bool,
    status: std::result::Result<WorkerStatus, iii_sdk::Error>,
) -> Reconciliation {
    if !owner_alive {
        return Reconciliation::Stopped;
    }
    match outcome_of(status) {
        Outcome::Running | Outcome::Unknown => Reconciliation::Adopt,
        Outcome::Exited(_) => Reconciliation::Gone,
    }
}

/// An S-code error as `S501: <the adapter's words> (<docs_url>)`, else the
/// bus error as is.
pub(crate) fn spawn_failed_message(error: &iii_sdk::Error) -> String {
    sandbox_payload(error)
        .and_then(|payload| {
            let line = format!(
                "{}: {}",
                payload["code"].as_str()?,
                payload["message"].as_str()?
            );
            Some(match payload["docs_url"].as_str() {
                Some(docs) => format!("{line} ({docs})"),
                None => line,
            })
        })
        .unwrap_or_else(|| error.to_string())
}

/// What one `worker::status` (or `worker::stop`) reply says about the VM. A
/// bus error says nothing (`Unknown`); a VM superseded by another boot (S503
/// after its retry) or gone from the adapter (S504) has exited with no code.
pub(crate) fn outcome_of(status: std::result::Result<WorkerStatus, iii_sdk::Error>) -> Outcome {
    match status {
        Ok(status) => match status.state {
            State::Preparing | State::Running => Outcome::Running,
            State::Unknown => Outcome::Unknown,
            State::Exited | State::Stopped => {
                Outcome::Exited(vm_exit(status.exit_code, status.signal))
            }
        },
        Err(error) => match sandbox_code(&error) {
            Some(SandboxErrorCode::S503 | SandboxErrorCode::S504) => {
                Outcome::Exited(vm_exit(None, None))
            }
            _ => Outcome::Unknown,
        },
    }
}

/// The live VM an S502 or S503 names in its `fix`.
pub(crate) fn live_instance(error: &iii_sdk::Error) -> Option<WorkerStartResponse> {
    if !matches!(
        sandbox_code(error)?,
        SandboxErrorCode::S502 | SandboxErrorCode::S503
    ) {
        return None;
    }
    serde_json::from_value(sandbox_payload(error)?.get("fix")?.clone()).ok()
}

/// The S-code an adapter answered with; `None` for anything else on the bus.
pub(crate) fn sandbox_code(error: &iii_sdk::Error) -> Option<SandboxErrorCode> {
    match error {
        iii_sdk::Error::Remote { message, .. } => code_of(message),
        _ => None,
    }
}

/// An S-code error's whole payload, read from the first `{` as [`code_of`]
/// does: the SDK sends it as `handler error: {json}`.
fn sandbox_payload(error: &iii_sdk::Error) -> Option<serde_json::Value> {
    let iii_sdk::Error::Remote { message, .. } = error else {
        return None;
    };
    code_of(message)?;
    serde_json::from_str(&message[message.find('{')?..]).ok()
}

/// On S503 another boot of `vm` is live: the one to stop before asking again,
/// so a restart never starts a second VM beside it.
fn superseded_by(
    reply: &std::result::Result<WorkerStatus, iii_sdk::Error>,
    vm: &VmRecord,
) -> Option<VmRecord> {
    let error = reply.as_ref().err()?;
    if sandbox_code(error) != Some(SandboxErrorCode::S503) {
        return None;
    }
    let live = live_instance(error)?;
    Some(VmRecord {
        vm_id: live.vm_id,
        instance: live.instance,
        ..vm.clone()
    })
}

/// A VM's end as a process status, so the restart policy reads it unchanged.
/// No code (a stop, a lost VM) reads as SIGKILL, so `code()` is `None`.
pub(crate) fn vm_exit(code: Option<i32>, signal: Option<i32>) -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(match (code, signal) {
            (Some(code), _) => (code & 0xff) << 8,
            (None, Some(signal)) if (1..0x7f).contains(&signal) => signal,
            (None, _) => 9,
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        let _ = signal;
        ExitStatus::from_raw(code.unwrap_or(1) as u32)
    }
}

pub(crate) async fn worker_status(
    client: &IIIClient,
    vm: &VmRecord,
    token: &str,
) -> std::result::Result<WorkerStatus, iii_sdk::Error> {
    let request = WorkerStatusRequest {
        auth: token.to_string(),
        vm_id: vm.vm_id.clone(),
        instance: vm.instance,
    };
    call(
        client,
        &vm.adapter,
        &vm.namespace,
        WORKER_STATUS,
        &request,
        CALL_SLACK,
    )
    .await
}

/// Whether `error` is an S502, whose live boot this has then stopped with `grace` for the one
/// retry of what it refused. A stop that fails (S502 on a boot still preparing) still gets that.
async fn stop_busy_boot(
    engine: &EngineClient,
    adapter: &str,
    namespace: &str,
    error: &iii_sdk::Error,
    token: &str,
    grace: Duration,
) -> bool {
    if sandbox_code(error) != Some(SandboxErrorCode::S502) {
        return false;
    }
    if let Some(live) = live_instance(error) {
        let live = VmRecord {
            adapter: adapter.to_string(),
            namespace: namespace.to_string(),
            vm_id: live.vm_id,
            instance: live.instance,
        };
        let _ = worker_stop(engine.client(), &live, token, grace).await;
    }
    true
}

pub(crate) async fn worker_stop(
    client: &IIIClient,
    vm: &VmRecord,
    token: &str,
    grace: Duration,
) -> std::result::Result<WorkerStatus, iii_sdk::Error> {
    let request = WorkerStopRequest {
        auth: token.to_string(),
        vm_id: vm.vm_id.clone(),
        instance: vm.instance,
        grace_ms: grace.as_millis() as u64,
    };
    call(
        client,
        &vm.adapter,
        &vm.namespace,
        WORKER_STOP,
        &request,
        grace + CALL_SLACK,
    )
    .await
}

/// `<adapter>::<suffix>` in the adapter's namespace. A reply that is not a `T`
/// is a `Serde` error, and a call whose connection drops ends at once as
/// `NotConnected`; `outcome_of` reads both as `Unknown`.
pub(crate) async fn call<T: serde::de::DeserializeOwned>(
    client: &IIIClient,
    adapter: &str,
    namespace: &str,
    suffix: &str,
    request: &impl serde::Serialize,
    timeout: Duration,
) -> std::result::Result<T, iii_sdk::Error> {
    // The SDK keeps a call pending across a reconnect until its timeout, and
    // an engine that died or restarted never answers it. So the call goes out
    // once connected, and that connection dropping ends it.
    let sent = async {
        connection(client, true).await;
        send(client, adapter, namespace, suffix, request, timeout).await
    };
    tokio::time::timeout(timeout, sent)
        .await
        .unwrap_or(Err(iii_sdk::Error::Timeout))
}

/// [`call`] of any function: `function_id` in `namespace`.
pub(crate) async fn call_id<T: serde::de::DeserializeOwned>(
    client: &IIIClient,
    function_id: String,
    namespace: &str,
    request: &impl serde::Serialize,
    timeout: Duration,
) -> std::result::Result<T, iii_sdk::Error> {
    let sent = async {
        connection(client, true).await;
        send_id(client, function_id, namespace, request, timeout).await
    };
    tokio::time::timeout(timeout, sent)
        .await
        .unwrap_or(Err(iii_sdk::Error::Timeout))
}

/// [`call`] without its wait for the connection: one that is down when this
/// begins, or drops, ends it at once as `NotConnected`.
async fn send<T: serde::de::DeserializeOwned>(
    client: &IIIClient,
    adapter: &str,
    namespace: &str,
    suffix: &str,
    request: &impl serde::Serialize,
    timeout: Duration,
) -> std::result::Result<T, iii_sdk::Error> {
    send_id(
        client,
        adapter_function_id(adapter, suffix),
        namespace,
        request,
        timeout,
    )
    .await
}

async fn send_id<T: serde::de::DeserializeOwned>(
    client: &IIIClient,
    function_id: String,
    namespace: &str,
    request: &impl serde::Serialize,
    timeout: Duration,
) -> std::result::Result<T, iii_sdk::Error> {
    let request = CallRequest {
        function_id,
        payload: serde_json::to_value(request)?,
        action: None,
        timeout_ms: Some(timeout.as_millis() as u64),
    }
    .namespace(namespace);
    let sent = async {
        tokio::select! {
            // First, so a call that begins disconnected is never queued in the
            // SDK, which would send it on the next connection.
            biased;
            () = connection(client, false) => Err(iii_sdk::Error::NotConnected),
            reply = client.call(request) => reply,
        }
    };
    let reply = tokio::time::timeout(timeout, sent)
        .await
        .unwrap_or(Err(iii_sdk::Error::Timeout))?;
    Ok(serde_json::from_value(reply)?)
}

/// Resolves once `client`'s connection is up, or down. A dropped connection
/// stays down for the SDK's 2 s retry delay, so the poll cannot miss one.
async fn connection(client: &IIIClient, up: bool) {
    while (client.get_connection_state() == IIIConnectionState::Connected) != up {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use iii_sandbox_contract::{WORKER_PREPARE, WORKER_START, WorkerPrepareResponse};

    use super::*;

    /// `worker::prepare`'s budget in the 0.26 boot: room for an image pull.
    const PREPARE_TIMEOUT: Duration = Duration::from_secs(20 * 60);

    fn wire_message(
        code: SandboxErrorCode,
        message: &str,
        fix: Option<serde_json::Value>,
    ) -> String {
        iii_sdk::Error::Handler(contract::error_payload(code, message, fix, None).to_string())
            .to_string()
    }

    fn drain(
        called: &mut tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) -> Vec<(String, Option<u64>)> {
        let mut calls = Vec::new();
        while let Ok((function, payload)) = called.try_recv() {
            let suffix = function.trim_start_matches("sandbox-libkrun::").to_string();
            calls.push((suffix, payload["instance"].as_u64()));
        }
        calls
    }

    async fn adapter_change(
        text: &str,
        file: &ComposeFile,
        project_namespace: &str,
        refresh: bool,
        allow_remove: bool,
    ) -> Result<Option<AdapterChange>> {
        selected_adapter_change(text, file, project_namespace, refresh, allow_remove)
            .await
            .map(|selected| selected.map(|(change, _)| change))
    }

    fn parse(dir: &Path, text: &str) -> ComposeFile {
        ComposeFile::parse(text, dir.join("worker-compose.yaml")).unwrap()
    }

    pub(crate) fn manifest(dir: &Path, worker: &str, text: &str) {
        std::fs::create_dir_all(dir.join(worker)).unwrap();
        std::fs::write(dir.join(worker).join("iii.worker.yaml"), text).unwrap();
    }

    fn package(fields: &str) -> crate::registry::ResolvedPackage {
        serde_yaml::from_str(&format!("{{version: 1.0.0, artifacts: {{}}, {fields}}}")).unwrap()
    }

    fn vm_project(dir: &Path) -> ComposeFile {
        manifest(
            dir,
            "local",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let mut file = parse(
            dir,
            "engine: {sandbox: {}}\ncontainers:\n  sb: {worker: package://sandbox-libkrun, version: 1.0.0}\n  app: {worker: package://app, version: 1.0.0}\n  bin: {worker: package://bin, version: 1.0.0}\n  local: {worker: path://./local}\n",
        );
        file.containers["app"].resolved_package = Some(package("name: app, type: bundle"));
        file.containers["bin"].resolved_package = Some(package("name: bin, type: binary"));
        file
    }

    #[test]
    fn the_adapter_is_stopped_with_more_grace_than_its_own_vm_stop() {
        let dir = tempfile::tempdir().unwrap();
        let file = vm_project(dir.path());
        assert_eq!(file.stop_timeout, Duration::from_secs(10));
        assert!(stop_grace(&file, "sb") >= ADAPTER_VM_STOP_GRACE + ADAPTER_STOP_MARGIN);
        assert_eq!(stop_grace(&file, "app"), file.stop_timeout);
    }

    #[test]
    fn needs_lists_bundles_base_images_and_the_section() {
        let dir = tempfile::tempdir().unwrap();
        let file = vm_project(dir.path());
        assert_eq!(
            needs(&file, "default"),
            vec![
                Need::VmBundle("app".into()),
                Need::VmLocal("local".into()),
                Need::Explicit
            ]
        );
    }

    #[test]
    fn a_binding_to_another_namespace_needs_no_adapter_here() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = |declared: &str, sandbox: &str, project_namespace: &str| {
            let file = parse(
                dir.path(),
                &format!(
                    "{declared}engine: {{sandbox: {sandbox}}}\ncontainers:\n  app: {{worker: package://app, version: 1.0.0}}\n"
                ),
            );
            needs(&file, project_namespace).contains(&Need::Explicit)
        };
        assert!(explicit("namespace: shop\n", "{}", "shop"));
        assert!(explicit("namespace: shop\n", "{namespace: shop}", "shop"));
        assert!(!explicit("namespace: shop\n", "{namespace: other}", "shop"));
        // `--namespace orders` runs the project, and the router, in `orders`.
        assert!(explicit("", "{namespace: orders}", "orders"));
        assert!(!explicit("", "{namespace: orders}", "default"));
        assert!(!explicit(
            "namespace: orders\n",
            "{namespace: orders}",
            "shop"
        ));

        // A VM still needs the adapter, in the project namespace.
        let mut file = vm_project(dir.path());
        file.engine
            .as_mut()
            .unwrap()
            .sandbox
            .as_mut()
            .unwrap()
            .namespace = Some("other".into());
        assert_eq!(
            needs(&file, "default"),
            vec![Need::VmBundle("app".into()), Need::VmLocal("local".into())]
        );
    }

    #[test]
    fn the_adapter_is_found_by_manifest_name_not_by_key() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        manifest(dir, "other", "name: other\n");
        manifest(dir, "dev", "name: sandbox-libkrun\n");
        let adapter = |text: &str| adapter_key(&parse(dir, text), "sandbox-libkrun").unwrap();
        assert_eq!(
            adapter("containers:\n  sb: {worker: package://sandbox-libkrun, version: 1.0.0}\n"),
            Some("sb".into())
        );
        assert_eq!(
            adapter("containers:\n  sandbox-libkrun: {worker: path://./other}\n"),
            None
        );
        assert_eq!(
            adapter("containers:\n  dev: {worker: path://./dev}\n"),
            Some("dev".into())
        );
        // A resolved alias is known by the package it stands for.
        let mut file = parse(
            dir,
            "containers:\n  sb: {worker: package://my-sandbox, version: 1.0.0}\n",
        );
        file.containers["sb"].resolved_package = Some(package(
            "name: my-sandbox, alias_of: sandbox-libkrun, type: binary",
        ));
        assert_eq!(
            adapter_key(&file, "sandbox-libkrun").unwrap(),
            Some("sb".into())
        );
    }

    /// A registry whose `/resolve` answers exact adapter pins, or latest 0.5.0 for this
    /// host, and serves `archive` as its artifact.
    pub(crate) async fn adapter_registry(archive: &[u8]) -> wiremock::MockServer {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({ "worker": "sandbox-libkrun" }),
            ))
            .respond_with({
                let digest = hex::encode(Sha256::digest(archive));
                let url = format!("{}/artifact", server.uri());
                move |request: &wiremock::Request| {
                    let request: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    let version = match request["version"].as_str().unwrap() {
                        "0.2.0" | "0.3.0" | "0.3.1" => request["version"].as_str().unwrap(),
                        "0.5.0" | "^0.5" | "*" | "latest" => "0.5.0",
                        selector => panic!("unexpected adapter selector: {selector}"),
                    };
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "graph": [{
                        "name": "sandbox-libkrun",
                        "version": version,
                        "type": "binary",
                        "binaries": { (crate::registry::host_targets()[0]): {
                            "sha256": digest,
                            "url": url,
                        }},
                    }]
                        }))
                }
            })
            .mount(&server)
            .await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive.to_vec()))
            .mount(&server)
            .await;
        server
    }

    /// `api` beside the adapter `sb`, with `fields` in its declaration.
    fn own_vm_project(dir: &Path, manifest_text: &str, fields: &str) -> ComposeFile {
        manifest(dir, "api", manifest_text);
        parse(
            dir,
            &format!(
                "containers:\n  sb: {{worker: package://sandbox-libkrun, version: 1.0.0}}\n  api: {{worker: path://./api, {fields}}}\n"
            ),
        )
    }

    const VM_MANIFEST: &str = "runtime: {base_image: python}\nscripts: {start: run}\n";

    /// One lock entry, as Compose writes one.
    #[cfg(unix)]
    fn migration_lock_entry(
        key: &str,
        name: &str,
        requested: &str,
        version: &str,
        kind: &str,
    ) -> String {
        format!(
            "  {key}:\n    worker: package://api.workers.iii.dev/{name}\n    requested: \"{requested}\"\n    resolved:\n      name: {name}\n      version: {version}\n      type: {kind}\n      artifacts:\n        {target}:\n          url: https://example.test/{name}\n          sha256: \"{sha}\"\n",
            target = crate::registry::host_targets()[0],
            sha = "0".repeat(64)
        )
    }

    /// An update followed by adapter migration: `compose::update worker=db` moves `db` (selector `^1` kept) from 1.2.0 to 1.3.0.
    /// The same update migrates a generated 0.3.x adapter. The migration must keep db at 1.3.0.
    // VM migration validates scripts, and VM workers are unsupported on Windows.
    #[cfg(unix)]
    #[tokio::test]
    async fn migration_keeps_the_version_the_update_selected() {
        use wiremock::{Mock, ResponseTemplate, matchers};
        let server = adapter_registry(b"").await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({ "worker": "db" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": "db", "version": "1.3.0", "type": "binary",
                    "binaries": { (crate::registry::host_targets()[0]): {
                        "sha256": "1".repeat(64),
                        "url": format!("{}/artifact", server.uri()),
                    }},
                }]
            })))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "link", VM_MANIFEST);
        let request = crate::edit::parse_worker("sandbox-libkrun@0.3.1").unwrap();
        let crate::edit::Outcome::Added(text) = crate::edit::upsert_container(
            "containers:\n  link: {worker: path://./link}\n  db: {worker: package://api.workers.iii.dev/db, version: \"^1\"}\n",
            &request,
        )
        .unwrap() else {
            panic!("the adapter is new");
        };
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path, &text).unwrap();
        std::fs::write(
            crate::lockfile::lock_path(&path),
            format!(
                "version: 1\ncontainers:\n{}{}",
                migration_lock_entry("db", "db", "^1", "1.2.0", "binary"),
                migration_lock_entry(
                    "sandbox-libkrun",
                    "sandbox-libkrun",
                    "0.3.1",
                    "0.3.1",
                    "binary"
                ),
            ),
        )
        .unwrap();

        let before_lock = std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap();

        // What `Daemon::update` does: the update's own prepare, then `migrate`.
        let mut edited = text.clone();
        let mut current = ComposeFile::parse(&edited, &path).unwrap();
        let mut force = BTreeSet::from(["db".to_string()]);
        let mut selected = BTreeMap::from([("db".to_string(), "1.3.0".to_string())]);
        let (after_update, after_migrate, migration) = crate::registry::TEST_REGISTRY
            .scope(server.uri(), async {
                let mut prepared = crate::lockfile::prepare_metadata_with_versions(
                    &mut current,
                    &force,
                    &selected,
                )
                .await
                .unwrap();
                let after_update = prepared.resolved_version("db").map(str::to_string);
                let migration =
                    crate::sandbox::migrate(&path, &mut edited, &mut current, &mut prepared)
                        .await
                        .unwrap();
                assert_eq!(
                    apply_adapter_change(
                        &path,
                        &mut edited,
                        &mut current,
                        "default",
                        &mut prepared,
                        &mut force,
                        &mut selected,
                        true,
                        false,
                    )
                    .await
                    .unwrap(),
                    None,
                );
                assert!(prepared.package_changed("db"));
                assert_eq!(
                    std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap(),
                    before_lock
                );
                prepared.write_if_changed().unwrap();
                let written: serde_yaml::Value = serde_yaml::from_str(
                    &std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    written["containers"]["db"]["requested"].as_str(),
                    Some("^1")
                );
                assert_eq!(
                    written["containers"]["db"]["resolved"]["version"].as_str(),
                    Some("1.3.0")
                );
                (
                    after_update,
                    prepared.resolved_version("db").map(str::to_string),
                    migration,
                )
            })
            .await;

        let db_requests: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path() == "/resolve")
            .map(|request| serde_json::from_slice::<serde_json::Value>(&request.body).unwrap())
            .filter(|body| body["worker"] == "db")
            .collect();
        assert_eq!(db_requests.len(), 1, "migration must not resolve db again");
        assert_eq!(db_requests[0]["version"], "1.3.0");
        assert_eq!(current.containers["db"].version.as_deref(), Some("^1"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(migration.is_some_and(|migration| migration.adapter.is_some()));
        assert_eq!(
            after_update.as_deref(),
            Some("1.3.0"),
            "the update selected 1.3.0"
        );
        assert_eq!(
            after_migrate.as_deref(),
            Some("1.3.0"),
            "the migration moved db back to the version in the lock on disk"
        );
    }

    /// Migration preserves a multi-line flow `start_after` whose `]` sits at the key's indentation.
    // VM workers are Unix-only; edit's multiline flow parser test remains cross-platform.
    #[cfg(unix)]
    #[tokio::test]
    async fn migration_preserves_multiline_flow_start_after() {
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "sb",
            "name: sandbox-libkrun\nscripts: {start: run}\n",
        );
        manifest(dir.path(), "db", "scripts: {start: run}\n");
        manifest(dir.path(), "link", VM_MANIFEST);
        let text = "containers:\n  sb:\n    worker: path://./sb\n  db:\n    worker: path://./db\n  link:\n    worker: path://./link\n    start_after: [\n      db,\n    ]\n";
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path, text).unwrap();
        let mut file = ComposeFile::load(&path).expect("the 0.26 file is valid YAML");
        assert_eq!(file.containers["link"].start_after, ["db"]);
        let mut prepared = crate::lockfile::prepare_metadata(&mut file, &BTreeSet::new())
            .await
            .unwrap();
        let mut edited = text.to_string();

        let result = crate::sandbox::migrate(&path, &mut edited, &mut file, &mut prepared).await;

        let rewrite = crate::edit::explicit_vm_mode(text, "link", "sb")
            .unwrap()
            .unwrap();
        assert!(
            result.is_ok(),
            "migrate failed: {:?}\nrewritten text:\n{}",
            result.err(),
            rewrite.text
        );
        assert_eq!(file.containers["link"].start_after, ["db", "sb"]);
        assert!(edited.contains("    start_after: [\n      db,\n      sb,\n    ]\n"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(
            migrate(&path, &mut edited, &mut file, &mut prepared)
                .await
                .unwrap(),
            None
        );
    }

    const OWN_VM: &str = "start_after: [sb], scripts: {run: iii call sandbox::start worker=api}";

    /// To Compose it is a plain process, whatever its manifest says, that still needs the
    /// adapter.
    #[test]
    fn a_container_that_runs_its_own_vm_is_a_process_that_needs_the_adapter() {
        let dir = tempfile::tempdir().unwrap();
        for manifest_text in [VM_MANIFEST, "scripts: {start: run}\n"] {
            let file = own_vm_project(dir.path(), manifest_text, OWN_VM);
            assert!(runs_own_vm(&file, "api"));
            assert_eq!(needs(&file, "default"), vec![Need::VmLocal("api".into())]);
            assert_eq!(
                crate::manifest::resolve_start("api", &file.containers["api"]).unwrap(),
                crate::manifest::StartSpec::Shell("iii call sandbox::start worker=api".into())
            );
        }
    }

    #[tokio::test]
    async fn a_generated_adapter_stays_for_a_container_that_runs_its_own_vm() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", "scripts: {start: run}\n");
        let text = with_generated_adapter(
            "containers:\n  api: {worker: path://./api, scripts: {run: iii call sandbox::start worker=api}}\n",
        )
        .replace(
            "{worker: path://./api,",
            "{worker: path://./api, start_after: [sandbox-libkrun],",
        );
        let file = parse(dir.path(), &text);
        assert_eq!(
            adapter_change(&text, &file, "default", false, true)
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn the_directory_of_a_container_that_runs_its_own_vm_is_a_host_root() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        manifest(&dir.path().join("shared"), "api", "scripts: {start: run}\n");
        let file = parse(
            &project,
            &format!(
                "containers:\n  sb: {{worker: package://sandbox-libkrun, version: 1.0.0}}\n  api: {{worker: path://../shared/api, {OWN_VM}}}\n"
            ),
        );
        let mut env = BTreeMap::new();
        layer_adapter_env(&file, "sb", "t0k", Path::new("/pkg"), &mut env).unwrap();
        let roots: Vec<PathBuf> = std::env::split_paths(&env["III_SANDBOX_HOST_ROOTS"]).collect();
        assert_eq!(roots.len(), 3, "{roots:?}");
        assert_eq!(
            roots[2].canonicalize().unwrap(),
            dir.path().join("shared/api").canonicalize().unwrap()
        );
    }

    /// `text` with a generated `sandbox-libkrun` 0.5.0 appended.
    fn with_generated_adapter(text: &str) -> String {
        let request = edit::parse_worker("sandbox-libkrun@0.5.0").unwrap();
        let edit::Outcome::Added(text) = edit::upsert_container(text, &request).unwrap() else {
            panic!("the adapter is new");
        };
        text
    }

    #[tokio::test]
    async fn the_adapter_resolves_within_the_contract_major_and_pins_the_exact_release() {
        let server = adapter_registry(b"").await;
        let request = crate::registry::TEST_REGISTRY
            .scope(server.uri(), adapter_request("sandbox-libkrun"))
            .await
            .unwrap();
        assert_eq!(
            request.source,
            edit::Source::Package {
                reference: "api.workers.iii.dev/sandbox-libkrun".into(),
                version: Some("0.5.0".into())
            }
        );
        let asked: serde_json::Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(asked["version"], ADAPTER_RANGE);
        assert_eq!(ADAPTER_RANGE, "^0.5");
        let edit::Outcome::Added(text) =
            edit::upsert_container("containers: {}\n", &request).unwrap()
        else {
            panic!("the adapter is new");
        };
        assert!(edit::is_generated_container(&text, "sandbox-libkrun").unwrap());
    }

    /// Adding the adapter a bundle needs asks the registry for the adapter only: the bundle the
    /// first pass resolved is not resolved again.
    #[tokio::test]
    async fn adding_the_adapter_resolves_only_the_adapter_again() {
        use wiremock::{Mock, ResponseTemplate, matchers};
        let dir = tempfile::tempdir().unwrap();
        let server = adapter_registry(b"").await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({ "worker": "tour" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": "tour", "version": "1.0.0", "type": "bundle",
                    "archive_url": format!("{}/artifact", server.uri()),
                    "sha256": "a".repeat(64),
                }]
            })))
            .mount(&server)
            .await;
        let text = "containers:\n  tour: {worker: package://tour, version: 1.0.0}\n";
        let mut file = parse(dir.path(), text);
        let mut edited = text.to_string();
        let path = file.path.clone();
        let (change, prepared) = crate::registry::TEST_REGISTRY
            .scope(server.uri(), async {
                let mut prepared = crate::lockfile::prepare_metadata(&mut file, &BTreeSet::new())
                    .await
                    .unwrap();
                let change = apply_adapter_change(
                    &path,
                    &mut edited,
                    &mut file,
                    "default",
                    &mut prepared,
                    &mut BTreeSet::new(),
                    &mut BTreeMap::new(),
                    false,
                    false,
                )
                .await
                .unwrap();
                (change, prepared)
            })
            .await;

        assert!(
            matches!(change, Some(AdapterChange::Upsert(_))),
            "{change:?}"
        );
        assert_eq!(prepared.resolved_version("tour"), Some("1.0.0"));
        assert_eq!(prepared.resolved_version("sandbox-libkrun"), Some("0.5.0"));
        let asked: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/resolve")
            .map(|request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                body["worker"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            asked.iter().filter(|worker| *worker == "tour").count(),
            1,
            "{asked:?}"
        );
        // Its range, then the exact version that range chose: one request.
        assert_eq!(
            asked
                .iter()
                .filter(|worker| *worker == "sandbox-libkrun")
                .count(),
            1,
            "{asked:?}"
        );
    }

    /// `/resolve` answers `name` as one binary or bundle at 1.0.0.
    async fn resolves(server: &wiremock::MockServer, name: &str, kind: &str) {
        use wiremock::{Mock, ResponseTemplate, matchers};
        let url = format!("{}/artifact", server.uri());
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({ "worker": name }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": name, "version": "1.0.0", "type": kind,
                    "binaries": { (crate::registry::host_targets()[0]): {
                        "sha256": "a".repeat(64), "url": url,
                    }},
                    "archive_url": url, "sha256": "a".repeat(64),
                }]
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_project_that_needs_no_adapter_does_not_wait_for_it() {
        use wiremock::{Mock, ResponseTemplate, matchers};
        let dir = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({ "worker": "sandbox-libkrun" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .mount(&server)
            .await;
        resolves(&server, "api", "binary").await;
        let mut file = parse(
            dir.path(),
            "containers:\n  api: {worker: package://api, version: 1.0.0}\n",
        );

        let prepared = tokio::time::timeout(
            Duration::from_secs(5),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                crate::registry::remembering(prepare_metadata_with_adapter_ahead(
                    &mut file, "default",
                )),
            ),
        )
        .await
        .expect("waited for an adapter the project does not need")
        .unwrap();
        assert_eq!(prepared.resolved_version("api"), Some("1.0.0"));
    }

    #[tokio::test]
    async fn the_adapter_resolved_ahead_is_not_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let server = adapter_registry(b"").await;
        resolves(&server, "tour", "bundle").await;
        let text = "containers:\n  tour: {worker: package://tour, version: 1.0.0}\n";
        let mut file = parse(dir.path(), text);
        let mut edited = text.to_string();
        let path = file.path.clone();
        crate::registry::TEST_REGISTRY
            .scope(
                server.uri(),
                crate::registry::remembering(async {
                    let mut prepared = prepare_metadata_with_adapter_ahead(&mut file, "default")
                        .await
                        .unwrap();
                    let asked = adapter_requests(&server).await;
                    apply_adapter_change(
                        &path,
                        &mut edited,
                        &mut file,
                        "default",
                        &mut prepared,
                        &mut BTreeSet::new(),
                        &mut BTreeMap::new(),
                        false,
                        false,
                    )
                    .await
                    .unwrap();
                    assert_eq!(asked, 1, "the pass did not resolve the adapter alongside");
                    assert_eq!(adapter_requests(&server).await, 1);
                    assert_eq!(prepared.resolved_version("sandbox-libkrun"), Some("0.5.0"));
                }),
            )
            .await;
    }

    #[tokio::test]
    async fn bound_adapter_range_selection_survives_edit_and_lock_without_exact_lookup() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        for migrate_first in [false, true] {
            for exact_refuses in [false, true] {
                if migrate_first && cfg!(not(unix)) {
                    continue;
                }
                let server = MockServer::start().await;
                let artifact = serde_json::json!({"url":"https://example.test/selected-adapter", "sha256":"a".repeat(64)});
                Mock::given(matchers::method("POST")).and(matchers::path("/resolve"))
                    .and(matchers::body_partial_json(serde_json::json!({"worker":"sandbox-libkrun","version":ADAPTER_RANGE})))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "root":{"schema":1,"requested":{"worker":"sandbox-libkrun","version":ADAPTER_RANGE},"name":"sandbox-libkrun","version":"0.5.0"},
                        "graph":[{"name":"sandbox-libkrun","version":"0.5.0","type":"binary","binaries":{(crate::registry::host_targets()[0]):artifact}}],"edges":[]
                    }))).expect(1).mount(&server).await;
                let response = if exact_refuses {
                    ResponseTemplate::new(422)
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"graph":[{
                        "name":"sandbox-libkrun","version":"0.5.0","type":"binary",
                        "binaries":{(crate::registry::host_targets()[0]):{"url":"https://example.test/changed","sha256":"b".repeat(64)}}
                    }]}))
                };
                Mock::given(matchers::method("POST"))
                    .and(matchers::path("/resolve"))
                    .and(matchers::body_partial_json(
                        serde_json::json!({"version":"0.5.0"}),
                    ))
                    .respond_with(response)
                    .expect(0)
                    .mount(&server)
                    .await;
                let dir = tempfile::tempdir().unwrap();
                manifest(dir.path(), "vm", VM_MANIFEST);
                let text = "containers:\n  vm: {worker: path://./vm}\n";
                let mut file = parse(dir.path(), text);
                let mut edited = text.to_string();
                let path = file.path.clone();
                crate::registry::TEST_REGISTRY.scope(server.uri(), async {
                    let mut prepared = crate::lockfile::prepare_metadata(&mut file,&BTreeSet::new()).await.unwrap();
                    if migrate_first {
                        migrate(&path,&mut edited,&mut file,&mut prepared).await.unwrap().unwrap();
                    } else {
                        apply_adapter_change(&path,&mut edited,&mut file,"default",&mut prepared,
                            &mut BTreeSet::new(),&mut BTreeMap::new(),false,false).await.unwrap().unwrap();
                    }
                    assert_eq!(prepared.resolved_version("sandbox-libkrun"),Some("0.5.0"));
                    let package = file.containers["sandbox-libkrun"].resolved_package.as_ref().unwrap();
                    assert!(package.artifacts.values().all(|a|a.sha256=="a".repeat(64)));
                    prepared.write_if_changed().unwrap();
                    let mut reload = parse(dir.path(),&edited);
                    crate::lockfile::attach(&mut reload).unwrap();
                    assert_eq!(reload.containers["sandbox-libkrun"].resolved_package.as_ref(),Some(package));
                    let lock: serde_json::Value = serde_yaml::from_str(&std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap()).unwrap();
                    assert_eq!(lock["containers"]["sandbox-libkrun"]["requested"],"0.5.0");
                    assert_eq!(lock["containers"]["sandbox-libkrun"]["root_binding"]["requested"]["version"],ADAPTER_RANGE);
                    assert_eq!(lock["containers"]["sandbox-libkrun"]["derived_pin"],true);
                    assert_eq!(server.received_requests().await.unwrap().len(),1);
                }).await;
                server.verify().await;
            }
        }
    }

    async fn adapter_requests(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| {
                request.url.path() == "/resolve"
                    && serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["worker"]
                        == "sandbox-libkrun"
            })
            .count()
    }

    #[test]
    fn only_a_project_without_a_lock_or_an_adapter_resolves_it_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let file = parse(
            dir.path(),
            "containers:\n  tour: {worker: package://tour, version: 1.0.0}\n",
        );
        assert_eq!(
            adapter_to_resolve_ahead(&file).as_deref(),
            Some("sandbox-libkrun")
        );
        let declared = parse(
            dir.path(),
            "containers:\n  sandbox-libkrun: {worker: package://sandbox-libkrun, version: 0.3.0}\n",
        );
        assert_eq!(adapter_to_resolve_ahead(&declared), None);
        let local = parse(
            dir.path(),
            "containers:\n  w:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        );
        assert_eq!(adapter_to_resolve_ahead(&local), None);
        // No spare resolve slot for it: the pass already fills the limit.
        let limit = crate::parallelism::max_parallel_resolves();
        let full = parse(
            dir.path(),
            &(0..limit).fold(String::from("containers:\n"), |text, index| {
                text + &format!("  w{index}: {{worker: package://w{index}, version: 1.0.0}}\n")
            }),
        );
        assert_eq!(adapter_to_resolve_ahead(&full), None);
        std::fs::write(crate::lockfile::lock_path(&file.path), "").unwrap();
        assert_eq!(adapter_to_resolve_ahead(&file), None);
    }

    #[tokio::test]
    async fn a_generated_adapter_goes_with_its_last_vm() {
        let dir = tempfile::tempdir().unwrap();
        let text = with_generated_adapter("containers: {}\n");
        let file = parse(dir.path(), &text);
        assert_eq!(
            adapter_change(&text, &file, "default", false, true)
                .await
                .unwrap(),
            Some(AdapterChange::Remove("sandbox-libkrun".into()))
        );
        // up, build and add never remove it, so up leaves the file as it is.
        assert_eq!(
            adapter_change(&text, &file, "default", false, false)
                .await
                .unwrap(),
            None
        );
    }

    /// `compose::add` marks the worker asked for like one it generated; only the
    /// lock's graph root tells them apart.
    #[tokio::test]
    async fn an_adapter_asked_for_by_name_is_never_refreshed_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let server = adapter_registry(b"").await;
        let request = edit::parse_worker("sandbox-libkrun@0.2.0").unwrap();
        let edit::Outcome::Added(text) =
            edit::upsert_container("containers: {}\n", &request).unwrap()
        else {
            panic!("the adapter is new");
        };
        let mut file = parse(dir, &text);
        let mut lock = crate::registry::TEST_REGISTRY
            .scope(
                server.uri(),
                crate::lockfile::prepare_metadata(&mut file, &BTreeSet::new()),
            )
            .await
            .unwrap();
        lock.replace_graph(
            "sandbox-libkrun",
            BTreeSet::from(["sandbox-libkrun".to_string()]),
        );
        assert_eq!(lock.resolved_version("sandbox-libkrun"), Some("0.2.0"));
        lock.write_if_changed().unwrap();

        // The last VM is gone: it stays.
        assert_eq!(
            adapter_change(&text, &file, "default", false, true)
                .await
                .unwrap(),
            None
        );
        // A VM still needs it: an update leaves it at the operator's 0.2.0.
        manifest(dir, "local", "runtime: {base_image: python}\n");
        let with_vm = format!("{text}  local: {{worker: path://./local}}\n");
        assert_eq!(
            crate::registry::TEST_REGISTRY
                .scope(
                    server.uri(),
                    adapter_change(&with_vm, &parse(dir, &with_vm), "default", true, true),
                )
                .await
                .unwrap(),
            None
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "operator pin must not be refreshed");
        let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(request["version"], "0.2.0");
    }

    #[tokio::test]
    async fn an_operator_adapter_is_never_added_twice_refreshed_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        // No mock: any registry call fails the test instead of leaving the host.
        let registry = wiremock::MockServer::start().await;
        let change = |text: String, bundle: bool| {
            let mut file = parse(dir, &text);
            if bundle {
                file.containers["app"].resolved_package = Some(package("name: app, type: bundle"));
            }
            crate::registry::TEST_REGISTRY.scope(registry.uri(), async move {
                adapter_change(&text, &file, "default", true, true).await
            })
        };
        let pinned = "containers:\n  sb: {worker: package://sandbox-libkrun, version: 1.0.0}\n";
        let app = "  app: {worker: package://app, version: 1.0.0}\n";
        assert_eq!(change(format!("{pinned}{app}"), true).await.unwrap(), None);
        assert_eq!(change(pinned.to_string(), false).await.unwrap(), None);

        manifest(dir, "dev", "name: sandbox-libkrun\n");
        let checkout = "containers:\n  sandbox-libkrun: {worker: path://./dev}\n";
        assert_eq!(
            change(format!("{checkout}{app}"), true).await.unwrap(),
            None
        );
        // A comment on the key reads like the bare key.
        let commented = "containers:  # workers\n  sandbox-libkrun: {worker: path://./dev}\n";
        assert_eq!(
            change(format!("{commented}{app}"), true).await.unwrap(),
            None
        );
        let commented = pinned.replace("containers:", "containers: # workers");
        assert_eq!(
            change(format!("{commented}{app}"), true).await.unwrap(),
            None
        );

        // Keyed like the adapter but another worker: refused, never rewritten.
        manifest(dir, "other", "name: other\n");
        for taken in [
            "containers:\n  sandbox-libkrun: {worker: package://acme/sandbox-fork, version: 1.0.0}\n",
            "containers:\n  sandbox-libkrun: {worker: path://./other}\n",
        ] {
            let error = change(format!("{taken}{app}"), true).await.unwrap_err();
            assert_eq!(error.code(), "INVALID_WORKER_SPEC");
            assert!(
                error
                    .to_string()
                    .contains("container 'sandbox-libkrun' does not run the sandbox adapter"),
                "{error}"
            );
            // Without a VM the key is the operator's business.
            assert_eq!(change(taken.to_string(), false).await.unwrap(), None);
        }
    }

    #[test]
    fn compose_add_iii_sandbox_names_the_adapter() {
        assert!(is_iii_sandbox(&edit::parse_worker("iii-sandbox").unwrap()));
        assert!(!is_iii_sandbox(
            &edit::parse_worker("./iii-sandbox").unwrap()
        ));
    }

    #[test]
    fn adapter_env_carries_the_token_and_both_roots() {
        let env = adapter_env(
            "t0k",
            Path::new("/srv/app/worker-compose.yaml"),
            Path::new("/home/u/.iii/compose/packages"),
            &[],
        );
        assert_eq!(env["III_SANDBOX_WORKER_TOKEN"], "t0k");
        // Keeps auth, env and channel.access_key out of the trace store.
        assert_eq!(env["III_DISABLE_TRACE_PAYLOADS"], "1");
        assert_eq!(
            std::env::split_paths(&env["III_SANDBOX_HOST_ROOTS"]).collect::<Vec<_>>(),
            vec![
                PathBuf::from("/srv/app"),
                PathBuf::from("/home/u/.iii/compose/packages")
            ]
        );
        assert_eq!(env["III_SANDBOX_PROJECT_ROOT"], "/srv/app");
    }

    // ':' separates PATH entries on Unix only.
    #[cfg(unix)]
    #[test]
    fn a_root_that_cannot_be_joined_is_dropped_alone() {
        let env = adapter_env(
            "t0k",
            Path::new("/srv/a:b/worker-compose.yaml"),
            Path::new("/home/u/.iii/compose/packages"),
            &[],
        );
        assert_eq!(
            std::env::split_paths(&env["III_SANDBOX_HOST_ROOTS"]).collect::<Vec<_>>(),
            vec![PathBuf::from("/home/u/.iii/compose/packages")]
        );
        assert!(!env.contains_key("III_SANDBOX_PROJECT_ROOT"));
        assert_eq!(env["III_SANDBOX_WORKER_TOKEN"], "t0k");
    }

    #[test]
    fn only_the_adapter_container_gets_the_token() {
        let file = parse(
            Path::new("/srv/app"),
            "engine: {sandbox: {}}\ncontainers:\n  sb: {worker: package://sandbox-libkrun, version: 1.0.0}\n  app: {worker: package://app, version: 1.0.0}\n",
        );
        let layer = |key: &str| {
            let mut env = BTreeMap::from([
                ("III_DISABLE_TRACE_PAYLOADS".to_string(), "0".to_string()),
                ("KEEP".to_string(), "me".to_string()),
            ]);
            layer_adapter_env(&file, key, "t0k", Path::new("/pkg"), &mut env).unwrap();
            env
        };

        let adapter = layer("sb");
        assert_eq!(adapter["III_SANDBOX_WORKER_TOKEN"], "t0k");
        assert_eq!(adapter["III_DISABLE_TRACE_PAYLOADS"], "1");
        assert_eq!(adapter["KEEP"], "me");

        let other = layer("app");
        assert!(!other.contains_key("III_SANDBOX_WORKER_TOKEN"));
        assert!(!other.contains_key("III_SANDBOX_HOST_ROOTS"));
        assert!(!other.contains_key("III_SANDBOX_PROJECT_ROOT"));
        assert_eq!(other["III_DISABLE_TRACE_PAYLOADS"], "0");
    }

    /// `path://../shared/vm` is a supported spelling: the adapter must admit
    /// that VM's directory, not only the compose file's.
    #[test]
    fn a_local_vm_outside_the_compose_directory_is_a_host_root() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        manifest(
            &dir.path().join("shared"),
            "vm",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let file = parse(
            &project,
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: 1.0.0}\n  vm: {worker: path://../shared/vm}\n",
        );
        let mut env = BTreeMap::new();
        layer_adapter_env(&file, "sb", "t0k", Path::new("/pkg"), &mut env).unwrap();
        let roots: Vec<PathBuf> = std::env::split_paths(&env["III_SANDBOX_HOST_ROOTS"]).collect();
        assert_eq!(roots[..2], [project, PathBuf::from("/pkg")]);
        assert_eq!(roots.len(), 3, "{roots:?}");
        assert_eq!(
            roots[2].canonicalize().unwrap(),
            dir.path().join("shared/vm").canonicalize().unwrap()
        );
    }

    fn remote(code: &str, message: &str) -> iii_sdk::Error {
        iii_sdk::Error::Remote {
            code: code.into(),
            message: message.into(),
            stacktrace: None,
            details: None,
        }
    }

    pub(crate) fn status(
        state: State,
        exit_code: Option<i32>,
        signal: Option<i32>,
    ) -> WorkerStatus {
        WorkerStatus {
            vm_id: "v".into(),
            instance: 1,
            state,
            exit_code,
            signal,
            started_at_ms: 0,
            ended_at_ms: None,
            end_reason: None,
        }
    }

    #[test]
    fn vm_recovery_follows_the_owner_and_the_status() {
        assert_eq!(
            vm_reconciliation(true, Ok(status(State::Running, None, None))),
            Reconciliation::Adopt
        );
        // Unknown: the poller settles it.
        assert_eq!(
            vm_reconciliation(true, Err(iii_sdk::Error::Timeout)),
            Reconciliation::Adopt
        );
        assert_eq!(
            vm_reconciliation(true, Ok(status(State::Exited, Some(0), None))),
            Reconciliation::Gone
        );
        assert_eq!(
            vm_reconciliation(
                true,
                Err(remote(
                    "invocation_failed",
                    &wire_message(SandboxErrorCode::S504, "no vm", None)
                ))
            ),
            Reconciliation::Gone
        );
        // The adapter's lifeline took it.
        assert_eq!(
            vm_reconciliation(false, Ok(status(State::Running, None, None))),
            Reconciliation::Stopped
        );
    }

    #[test]
    fn spawn_failed_message_keeps_the_s_code_and_its_docs() {
        let e = remote(
            "invocation_failed",
            &wire_message(
                SandboxErrorCode::S501,
                "host_path /etc is outside the host roots",
                None,
            ),
        );
        assert_eq!(
            spawn_failed_message(&e),
            format!(
                "S501: host_path /etc is outside the host roots ({}S501)",
                contract::DOCS_BASE
            )
        );
        assert_eq!(
            spawn_failed_message(&remote("function_not_found", "gone")),
            remote("function_not_found", "gone").to_string()
        );
    }

    #[cfg(unix)]
    #[test]
    fn bus_errors_are_unknown_and_s504_is_an_exit_without_code() {
        assert_eq!(outcome_of(Err(iii_sdk::Error::Timeout)), Outcome::Unknown);
        assert_eq!(
            outcome_of(Err(remote("function_not_found", "gone"))),
            Outcome::Unknown
        );
        let Outcome::Exited(s) = outcome_of(Err(remote(
            "invocation_failed",
            &wire_message(SandboxErrorCode::S504, "no vm", None),
        ))) else {
            panic!()
        };
        assert_eq!(s.code(), None);
        let stale = remote(
            "invocation_failed",
            &wire_message(
                SandboxErrorCode::S503,
                "stale",
                Some(serde_json::json!({"vm_id": "v", "instance": 3})),
            ),
        );
        assert_eq!(
            live_instance(&stale).map(|l| (l.vm_id, l.instance)),
            Some(("v".to_string(), 3))
        );
        // S503 after the retry: superseded.
        let Outcome::Exited(s) = outcome_of(Err(stale)) else {
            panic!()
        };
        assert_eq!(s.code(), None);
        assert!(live_instance(&iii_sdk::Error::Timeout).is_none());
        assert_eq!(
            outcome_of(Ok(status(State::Preparing, None, None))),
            Outcome::Running
        );
        assert_eq!(
            outcome_of(Ok(status(State::Running, None, None))),
            Outcome::Running
        );
        assert_eq!(
            outcome_of(Ok(status(State::Unknown, None, None))),
            Outcome::Unknown
        );
        let Outcome::Exited(s) = outcome_of(Ok(status(State::Exited, Some(3), None))) else {
            panic!()
        };
        assert_eq!(s.code(), Some(3));
        let Outcome::Exited(s) = outcome_of(Ok(status(State::Stopped, None, Some(15)))) else {
            panic!()
        };
        assert_eq!(s.code(), None);
    }

    /// The first message of an engine on each worker connection.
    pub(crate) fn engine_hello() -> tokio_tungstenite::tungstenite::Message {
        use iii_sdk::protocol::*;
        let hello = Message::WorkerRegistered {
            worker_id: "worker".into(),
            reattach_token: None,
            features: [
                FEATURE_OBSERVE_V1,
                FEATURE_OBSERVE_V2,
                FEATURE_OBSERVE_CAPTURE,
                FEATURE_LOCAL_DISPATCH_V1,
                FEATURE_FX_CONTEXT_V1,
                FEATURE_FX_FUNCTION_POLICY_V1,
                FEATURE_FX_PUBLICATION_V1,
            ]
            .map(String::from)
            .into(),
        };
        let hello = serde_json::to_string(&hello).unwrap();
        tokio_tungstenite::tungstenite::Message::Text(hello.into())
    }

    /// An engine stand-in on a local port. It answers `engine::channels::create`
    /// itself, and every other call with `answer`'s reply fields (`result` or
    /// `error`); `true` never answers, a `null` reply drops the connection
    /// instead, and `false` also refuses every later connection, as an engine
    /// that stays dead. Each answered or unanswered call but the SDK's own
    /// registration goes to the receiver as (function id, payload). A channel
    /// socket sends one line at cursor 12, none when the `worker::logs` before
    /// it asked from there or from the end, then closes; it stays open for as
    /// long as `answer` replies `"hold"` to `channel::open`, a VM that runs.
    pub(crate) async fn fake_engine(
        answer: impl Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
    ) -> (
        IIIClient,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        let (url, called) = fake_engine_url(answer).await;
        let client = iii_sdk::register_worker(&url, iii_sdk::InitOptions::default());
        (client, called)
    }

    /// [`fake_engine`]'s address, for an [`EngineClient`].
    pub(crate) async fn fake_engine_url(
        answer: impl Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        use futures::{SinkExt, StreamExt};
        use serde_json::json;
        use tokio_tungstenite::tungstenite::{
            Message,
            handshake::server::{Request, Response},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let answer = std::sync::Arc::new(answer);
        let (calls, called) = tokio::sync::mpsc::unbounded_channel();
        let dead = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let asked_from = std::sync::Arc::new(std::sync::Mutex::new(None));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Kept listening, so no other test's engine can take the port.
                if dead.load(std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                let (calls, answer, dead, asked_from) = (
                    calls.clone(),
                    answer.clone(),
                    dead.clone(),
                    asked_from.clone(),
                );
                tokio::spawn(async move {
                    let mut path = String::new();
                    // tungstenite fixes the callback's error type.
                    #[allow(clippy::result_large_err)]
                    let accept = |request: &Request, response: Response| {
                        path = request.uri().path().to_string();
                        Ok(response)
                    };
                    let mut socket = tokio_tungstenite::accept_hdr_async(stream, accept)
                        .await
                        .unwrap();
                    if path.starts_with("/ws/channels/") {
                        let line =
                            r#"{"stream":"stderr","line":"no /dev/kvm","ts_ms":1,"cursor":12}"#;
                        let cursor = *asked_from.lock().unwrap();
                        if cursor.is_none_or(|cursor: u64| cursor < 12) {
                            socket.send(Message::Text(line.into())).await.unwrap();
                        }
                        while answer("channel::open", &json!({})) == json!("hold") {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        let _ = socket.close(None).await;
                        return;
                    }
                    socket.send(engine_hello()).await.unwrap();
                    while let Some(Ok(frame)) = socket.next().await {
                        let Ok(message) =
                            serde_json::from_slice::<serde_json::Value>(&frame.into_data())
                        else {
                            continue;
                        };
                        let function = message["function_id"].as_str().unwrap_or_default();
                        if message["type"] != "invokefunction"
                            || (function.starts_with("engine::workers::")
                                && !matches!(
                                    function,
                                    "engine::workers::list"
                                        | "engine::workers::info"
                                        | "engine::workers::handover"
                                ))
                        {
                            continue;
                        }
                        if function.ends_with("::worker::logs") {
                            // From the end of a log whose last record is 12: nothing to send.
                            *asked_from.lock().unwrap() = if message["data"]["from_end"] == true {
                                Some(12)
                            } else {
                                message["data"]["cursor"].as_u64()
                            };
                        }
                        let end = |direction| json!({"channel_id": "c", "access_key": "k", "direction": direction});
                        let mut reply = match function {
                            "engine::channels::create" => {
                                json!({"result": {"writer": end("write"), "reader": end("read")}})
                            }
                            _ => answer(function, &message["data"]),
                        };
                        if reply == json!(false) {
                            dead.store(true, std::sync::atomic::Ordering::SeqCst);
                            return;
                        }
                        if reply.is_null() {
                            return;
                        }
                        if reply == json!(true) {
                            let _ = calls.send((function.to_string(), message["data"].clone()));
                            continue;
                        }
                        reply["type"] = json!("invocationresult");
                        reply["invocation_id"] = message["invocation_id"].clone();
                        reply["function_id"] = json!(function);
                        let _ = calls.send((function.to_string(), message["data"].clone()));
                        let _ = socket.send(Message::Text(reply.to_string().into())).await;
                    }
                });
            }
        });
        (format!("ws://{address}"), called)
    }

    pub(crate) fn answered(result: impl serde::Serialize) -> serde_json::Value {
        serde_json::json!({ "result": result })
    }

    /// An S-code refusal whose `fix` names `instance` of VM `v`.
    pub(crate) fn refused(code: SandboxErrorCode, instance: u64) -> serde_json::Value {
        let fix = serde_json::json!({ "vm_id": "v", "instance": instance });
        let message = wire_message(code, "refused", Some(fix));
        serde_json::json!({ "error": { "code": "invocation_failed", "message": message } })
    }

    pub(crate) fn not_found() -> serde_json::Value {
        serde_json::json!({ "error": { "code": "function_not_found", "message": "gone" } })
    }

    /// A removed VM container's state goes by its `state_key`, whatever its
    /// record holds: none for a first boot that failed, no record at all in a
    /// new daemon.
    #[tokio::test]
    async fn a_removed_vm_destroys_its_state_without_a_vm_record() {
        use crate::state::{ChildRecord, ChildStatus};

        let (url, mut called) = fake_engine_url(|function, _| match function {
            "sandbox-libkrun::worker::destroy" => {
                answered(serde_json::json!({ "destroyed": true }))
            }
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "vm",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let file = parse(dir.path(), "containers:\n  vm: {worker: path://./vm}\n");
        let engine = EngineClient::connect(&url, "t", "t");
        let (shutdown, post_runs, diagnostics) = Default::default();
        let logs = crate::logs::LogStore::open(dir.path().join("logs")).unwrap();
        let ctx = LifecycleCtx {
            shutdown: &shutdown,
            file: &file,
            engine: &engine,
            post_runs: &post_runs,
            compose_namespace: "t",
            project_namespace: "shop",
            engine_url: &url,
            package_cache: dir.path(),
            logs: &logs,
            state_dir: dir.path(),
            sandbox_token: "t",
            empty_env_diagnostics: &diagnostics,
            legacy_vms: &Default::default(),
            take_over: None,
        };
        let failed = ChildRecord {
            pid: None,
            birth: None,
            vm: None,
            status: ChildStatus::Failed,
            started_at: 1,
            last_error: Some("container 'vm' was not ready after 60s".into()),
            sealed_run: None,
            last_sealed_run: None,
            ceiling: None,
            started: None,
            update_pending: false,
        };
        for mut records in [
            BTreeMap::from([("vm".to_string(), failed)]),
            BTreeMap::new(),
        ] {
            let removed = crate::lifecycle::remove_one(
                &ctx,
                &mut crate::lifecycle::Children::new(),
                &mut records,
                "vm",
                "rm".into(),
                true,
            )
            .await;
            assert_eq!(removed.status, crate::lifecycle::OpStatus::Ok);
            assert!(records.is_empty());
            let mut destroyed = Vec::new();
            while let Ok((function, payload)) = called.try_recv() {
                if function == "sandbox-libkrun::worker::destroy" {
                    destroyed.push(payload["state_key"].clone());
                }
            }
            assert_eq!(destroyed, [serde_json::json!(state_key(dir.path(), "vm"))]);
        }
    }

    /// A plain VM or process holding its name is not asked about: only a container that runs
    /// its own VM has one that may outlive what ran it.
    #[tokio::test]
    async fn only_a_container_that_runs_its_own_vm_is_asked_about() {
        let (url, mut called) = fake_engine_url(|function, _| match function {
            "sandbox-libkrun::worker::status" => answered(status(State::Running, None, None)),
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "vm",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        manifest(dir.path(), "plain", "scripts: {start: run}\n");
        let file = parse(
            dir.path(),
            "containers:\n  vm: {worker: path://./vm}\n  plain: {worker: path://./plain}\n",
        );
        let engine = EngineClient::connect(&url, "t", "t");
        let (shutdown, post_runs, diagnostics) = Default::default();
        let logs = crate::logs::LogStore::open(dir.path().join("logs")).unwrap();
        let ctx = LifecycleCtx {
            shutdown: &shutdown,
            file: &file,
            engine: &engine,
            post_runs: &post_runs,
            compose_namespace: "t",
            project_namespace: "shop",
            engine_url: &url,
            package_cache: dir.path(),
            logs: &logs,
            state_dir: dir.path(),
            sandbox_token: "t",
            empty_env_diagnostics: &diagnostics,
            legacy_vms: &Default::default(),
            take_over: None,
        };
        for key in ["vm", "plain"] {
            assert!(own_vm_running(&ctx, key).await.is_none());
            stop_own_vm(&ctx, key).await;
        }
        assert_eq!(drain(&mut called), []);
    }

    /// A VM the command that ran it left behind refuses the destroy until its lease stops
    /// it, and nothing would ask again then. So it is stopped now, and asked once more; a
    /// second refusal only leaves the state behind.
    #[tokio::test]
    async fn a_destroy_refused_for_a_live_vm_stops_it_and_asks_once_more() {
        for refusals in [1, 2] {
            let destroys = std::sync::atomic::AtomicUsize::new(0);
            let (url, mut called) = fake_engine_url(move |function, _| match function {
                "sandbox-libkrun::worker::destroy"
                    if destroys.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < refusals =>
                {
                    refused(SandboxErrorCode::S502, 7)
                }
                "sandbox-libkrun::worker::destroy" => {
                    answered(serde_json::json!({ "destroyed": true }))
                }
                "sandbox-libkrun::worker::stop" => answered(status(State::Stopped, None, None)),
                _ => not_found(),
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            manifest(
                dir.path(),
                "vm",
                "runtime: {base_image: python}\nscripts: {start: run}\n",
            );
            let file = parse(dir.path(), "containers:\n  vm: {worker: path://./vm}\n");
            let engine = EngineClient::connect(&url, "t", "t");
            let (shutdown, post_runs, diagnostics) = Default::default();
            let logs = crate::logs::LogStore::open(dir.path().join("logs")).unwrap();
            let ctx = LifecycleCtx {
                shutdown: &shutdown,
                file: &file,
                engine: &engine,
                post_runs: &post_runs,
                compose_namespace: "t",
                project_namespace: "shop",
                engine_url: &url,
                package_cache: dir.path(),
                logs: &logs,
                state_dir: dir.path(),
                sandbox_token: "project-token",
                empty_env_diagnostics: &diagnostics,
                legacy_vms: &Default::default(),
                take_over: None,
            };

            destroy_vm(&ctx, "vm", "sandbox-libkrun", "shop", true).await;

            let mut calls = Vec::new();
            while let Ok((function, payload)) = called.try_recv() {
                let auth = payload["auth"].as_str().unwrap().to_string();
                calls.push((function, payload["instance"].as_u64(), auth));
            }
            let call = |suffix: &str, instance| {
                (
                    format!("sandbox-libkrun::{suffix}"),
                    instance,
                    "project-token".to_string(),
                )
            };
            assert_eq!(
                calls,
                [
                    call("worker::destroy", None),
                    call("worker::stop", Some(7)),
                    call("worker::destroy", None),
                ]
            );
        }
    }

    /// An engine that dies or restarts with a call in flight never answers it:
    /// the call ends with its connection, as a bus error that status and stop
    /// read as `Unknown` and a start retries, not after PREPARE_TIMEOUT. The
    /// retry goes out once the engine is back.
    #[tokio::test]
    async fn a_call_ends_when_its_connection_drops() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (client, _called) = fake_engine(move |_, _| {
            match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => serde_json::Value::Null,
                _ => answered(serde_json::json!({})),
            }
        })
        .await;
        let request = serde_json::json!({});
        let prepare = || {
            tokio::time::timeout(
                Duration::from_secs(5),
                call::<WorkerPrepareResponse>(
                    &client,
                    "sandbox-libkrun",
                    "shop",
                    WORKER_PREPARE,
                    &request,
                    PREPARE_TIMEOUT,
                ),
            )
        };
        let reply = prepare()
            .await
            .expect("the call must end when its connection drops");
        let Err(error) = reply else {
            panic!("nobody answered the call");
        };
        assert!(matches!(error, iii_sdk::Error::NotConnected), "{error:?}");
        assert_eq!(outcome_of(Err(error)), Outcome::Unknown);

        assert!(prepare().await.expect("the engine is back").is_ok());
    }

    /// An external engine that stays dead never sets `has_exited`: a start's
    /// dropped call waits RECONNECT_GRACE for it, then fails as before the
    /// re-send, so the restart policy decides well before PREPARE_TIMEOUT. So
    /// does a step that begins once the connection is already down.
    #[tokio::test]
    async fn a_start_call_whose_engine_stays_dead_fails_after_the_grace() {
        let (url, _called) = fake_engine_url(|_, _| serde_json::Value::Bool(false)).await;
        let engine = EngineClient::connect(&url, "t", "t");
        let request = serde_json::json!({});
        // The second step begins with the connection already down.
        for suffix in [WORKER_PREPARE, WORKER_START] {
            let began = tokio::time::Instant::now();
            let reply = tokio::time::timeout(
                RECONNECT_GRACE + Duration::from_secs(2),
                start_call::<WorkerPrepareResponse>(
                    &engine,
                    "vm",
                    "sandbox-libkrun",
                    "shop",
                    suffix,
                    &request,
                    PREPARE_TIMEOUT,
                    false,
                ),
            )
            .await
            .expect("the start must not wait out PREPARE_TIMEOUT");
            assert!(
                matches!(reply, Err(iii_sdk::Error::NotConnected)),
                "{reply:?}"
            );
            assert!(began.elapsed() >= RECONNECT_GRACE, "{:?}", began.elapsed());
            assert!(!engine.is_connected());
        }
    }

    /// The wait line names the container and the wait it has left, not more.
    #[test]
    fn the_reconnect_line_names_the_container_and_the_wait_left() {
        assert_eq!(
            reconnect_line(
                "web",
                "sandbox-libkrun::worker::start",
                Duration::from_millis(3200)
            ),
            "web: no engine connection for sandbox-libkrun::worker::start; waiting up to 4s \
             for it to come back"
        );
    }

    /// [`await_adapter_functions`] of container `key` in [`vm_project`], whose adapter is `sb`,
    /// against an engine whose `engine::functions::list` gives `listed(ask)`, for `child`. How
    /// many lists it asked, and the daemon lines it printed.
    async fn adapter_functions_wait(
        key: &str,
        child: &crate::lifecycle::Child,
        listed: impl Fn(usize) -> Vec<&'static str> + Send + Sync + 'static,
    ) -> (crate::error::Result<()>, usize, Vec<String>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asks = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = asks.clone();
        let (url, _called) = fake_engine_url(move |function, _| match function {
            "engine::functions::list" => {
                let functions = listed(asked.fetch_add(1, Ordering::SeqCst))
                    .into_iter()
                    .map(|id| serde_json::json!({ "function_id": id, "worker_name": "sb", "namespace": "shop" }))
                    .collect::<Vec<_>>();
                answered(serde_json::json!({ "functions": functions }))
            }
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = vm_project(dir.path());
        let engine = EngineClient::connect(&url, "t", "t");
        while !engine.is_connected() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (shutdown, post_runs, diagnostics) = Default::default();
        let logs = crate::logs::LogStore::open(dir.path().join("logs")).unwrap();
        let ctx = LifecycleCtx {
            shutdown: &shutdown,
            file: &file,
            engine: &engine,
            post_runs: &post_runs,
            compose_namespace: "t",
            project_namespace: "shop",
            engine_url: &url,
            package_cache: dir.path(),
            logs: &logs,
            state_dir: dir.path(),
            sandbox_token: "t",
            empty_env_diagnostics: &diagnostics,
            legacy_vms: &Default::default(),
            take_over: None,
        };
        let (ready, lines) =
            crate::report::capture_daemon_lines(await_adapter_functions(&ctx, key, child)).await;
        (ready, asks.load(Ordering::SeqCst), lines)
    }

    /// Compose reports a worker ready once it connects, and an adapter registers its functions
    /// one by one after that: the adapter is ready once it registered those that Compose calls
    /// at once. Another container does not wait.
    #[tokio::test]
    async fn an_adapter_is_ready_once_it_registers_the_functions_compose_calls() {
        let child = running_child().await;
        let (ready, asks, lines) = adapter_functions_wait("sb", &child, |ask| {
            let mut listed = vec![
                "sandbox-libkrun::adapter::info",
                "sandbox-libkrun::worker::status",
            ];
            // `worker::stop` registers after the third list.
            if ask >= 3 {
                listed.push("sandbox-libkrun::worker::stop");
            }
            listed
        })
        .await;
        assert!(ready.is_ok(), "{ready:?}");
        assert_eq!((asks, lines), (4, Vec::new()));

        let (ready, asks, _) = adapter_functions_wait("app", &child, |_| Vec::new()).await;
        assert!(ready.is_ok(), "{ready:?}");
        assert_eq!(asks, 0);

        // An adapter that exits in the wait did not get ready.
        child.stop(Duration::ZERO).await;
        let (ready, asks, lines) = adapter_functions_wait("sb", &child, |_| Vec::new()).await;
        assert!(
            matches!(&ready, Err(ComposeError::ChildExitedBeforeReady { container, .. }) if container == "sb"),
            "{ready:?}"
        );
        assert_eq!((asks, lines), (0, Vec::new()));
    }

    /// A wait that `unregistered` ends during the pause, as a shutdown does, asks no more.
    #[tokio::test]
    async fn a_wait_ended_during_its_pause_asks_no_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (asks, checks) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let reply: std::result::Result<(), &str> = until_registered(
            INFO_RETRY,
            |_| checks.fetch_add(1, Ordering::SeqCst) == 0,
            || {
                asks.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Err("function_not_found"))
            },
        )
        .await;
        assert_eq!(reply, Err("function_not_found"));
        assert_eq!(asks.load(Ordering::SeqCst), 1);
    }

    /// A child that runs until it is stopped.
    async fn running_child() -> crate::lifecycle::Child {
        let fake = crate::fx::seal::run::tests::Fake::new();
        crate::lifecycle::Child::Sealed(crate::fx::seal::run::tests::started(&fake).await)
    }

    /// The wait is bounded: an adapter that never registers a function that Compose calls is
    /// ready after [`INFO_RETRY`], and the daemon log names the function.
    #[tokio::test]
    async fn an_adapter_that_never_registers_a_called_function_is_named() {
        let child = running_child().await;
        let began = std::time::Instant::now();
        let (ready, asks, lines) = adapter_functions_wait("sb", &child, |_| {
            vec![
                "sandbox-libkrun::adapter::info",
                "sandbox-libkrun::worker::status",
            ]
        })
        .await;
        // The adapter goes on: each sealed call waits for its function again.
        assert!(ready.is_ok(), "{ready:?}");
        assert!(began.elapsed() >= INFO_RETRY);
        assert!(asks > 1);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0]
                .starts_with("sb: the adapter has not registered sandbox-libkrun::worker::stop"),
            "{lines:?}"
        );
        child.stop(Duration::ZERO).await;
    }

    #[test]
    fn state_key_is_stable_per_state_dir_and_container() {
        let key = state_key(Path::new("/srv/app/.iii/compose/shop"), "web");
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            key,
            state_key(Path::new("/srv/app/.iii/compose/shop"), "web")
        );
        assert_ne!(
            key,
            state_key(Path::new("/srv/app/.iii/compose/shop"), "api")
        );
        assert_ne!(
            key,
            state_key(Path::new("/srv/other/.iii/compose/shop"), "web")
        );
    }

    /// A 0.26 project: the operator's adapter, a base-image worker with no scripts, one with a
    /// command of its own, the 0.26 opt-in, one moved to the host, and a plain worker.
    const PROJECT_026: &str = "# my project\ncontainers:\n  # the adapter, declared by hand\n  sb:\n    worker: path://./sb\n  # a VM, as 0.26 ran it\n  link:\n    worker: path://./link\n  dev:\n    worker: path://./dev\n    scripts:\n      run: python src/dev.py   # hot reload\n  opt:\n    worker: path://./opt\n    start_after: [sb]\n    scripts: {run: iii call sandbox::start worker=opt}\n  host:\n    worker: path://./host\n    scripts:\n      build: \"\"\n      run: node index.js\n  plain:\n    worker: path://./plain\n";

    /// [`PROJECT_026`] after its migration: only the three VM containers changed.
    const PROJECT_MIGRATED: &str = "# my project\ncontainers:\n  # the adapter, declared by hand\n  sb:\n    worker: path://./sb\n  # a VM, as 0.26 ran it\n  link:\n    worker: path://./link\n    start_after: [sb]\n    scripts:\n      build: iii call sandbox::build worker=link\n      run: iii call sandbox::start worker=link\n  dev:\n    worker: path://./dev\n    start_after: [sb]\n    scripts:\n      build: iii call sandbox::build worker=dev\n      run: iii call sandbox::start worker=dev 'command=python src/dev.py'\n  opt:\n    worker: path://./opt\n    start_after: [sb]\n    scripts:\n      run: iii call sandbox::start worker=opt\n      build: iii call sandbox::build worker=opt\n  host:\n    worker: path://./host\n    scripts:\n      build: \"\"\n      run: node index.js\n  plain:\n    worker: path://./plain\n";

    /// The workers of [`PROJECT_026`] on disk.
    fn project_026(dir: &Path) -> PathBuf {
        manifest(dir, "sb", "name: sandbox-libkrun\nscripts: {start: run}\n");
        for worker in ["link", "dev", "opt", "host"] {
            manifest(dir, worker, VM_MANIFEST);
        }
        manifest(dir, "plain", "scripts: {start: run}\n");
        let path = dir.join("worker-compose.yaml");
        std::fs::write(&path, PROJECT_026).unwrap();
        path
    }

    /// `path`'s file, lock-attached, with its prepared lock and its text.
    async fn prepared(path: &Path) -> (String, ComposeFile, PreparedLock) {
        let text = std::fs::read_to_string(path).unwrap();
        let mut file = ComposeFile::load(path).unwrap();
        let prepared = crate::lockfile::prepare_metadata(&mut file, &BTreeSet::new())
            .await
            .unwrap();
        (text, file, prepared)
    }

    /// Spec 7.3: per container, keyed on `scripts`, comments kept, and a second run changes
    /// nothing; the lock keeps its format.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_026_project_is_rewritten_container_by_container_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = project_026(dir.path());
        let (mut edited, mut file, mut lock) = prepared(&path).await;
        assert_eq!(due_migrations(&file), ["link", "dev", "opt"]);

        let migration = migrate(&path, &mut edited, &mut file, &mut lock)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(migration.containers, ["link", "dev", "opt"]);
        assert_eq!(migration.adapter, None);
        assert_eq!(edited, PROJECT_MIGRATED);
        assert_eq!(
            file.containers["dev"].scripts.run.as_deref(),
            Some("iii call sandbox::start worker=dev 'command=python src/dev.py'")
        );
        assert_eq!(due_migrations(&file), Vec::<String>::new());
        assert_eq!(
            migrate(&path, &mut edited, &mut file, &mut lock)
                .await
                .unwrap(),
            None
        );
        assert_eq!(edited, PROJECT_MIGRATED);
        // Nothing was written: the caller writes.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PROJECT_026);
        lock.write_if_changed().unwrap();
        let written = std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap();
        assert!(written.starts_with("version: 1\n"), "{written}");

        // A file migrated, read again with its lock, is not due either.
        std::fs::write(&path, PROJECT_MIGRATED).unwrap();
        let (mut edited, mut file, mut lock) = prepared(&path).await;
        assert_eq!(
            migrate(&path, &mut edited, &mut file, &mut lock)
                .await
                .unwrap(),
            None
        );
    }

    /// A lock for `containers`, each `(key, name, version, kind)`, as Compose writes one.
    fn write_lock(path: &Path, containers: &[(&str, &str, &str, &str)]) {
        let entries: String = containers
            .iter()
            .map(|(key, name, version, kind)| {
                format!(
                    "  {key}:\n    worker: package://api.workers.iii.dev/{name}\n    requested: {version}\n    resolved:\n      name: {name}\n      version: {version}\n      type: {kind}\n      artifacts:\n        {target}:\n          url: https://example.test/{name}\n          sha256: \"{sha}\"\n",
                    target = crate::registry::host_targets()[0],
                    sha = "0".repeat(64)
                )
            })
            .collect();
        std::fs::write(
            crate::lockfile::lock_path(path),
            format!("version: 1\ncontainers:\n{entries}"),
        )
        .unwrap();
    }

    /// A bundle without `scripts.run` moves into the VM; one with a host command stays where it
    /// is, with or without its lock; a rewrite that breaks a rule of spec 4.2 writes nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bundle_is_rewritten_unless_it_runs_on_the_host() {
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "sb",
            "name: sandbox-libkrun\nscripts: {start: run}\n",
        );
        let path = dir.path().join("worker-compose.yaml");
        let text = "containers:\n  sb: {worker: path://./sb}\n  onboarding:\n    worker: package://api.workers.iii.dev/onboarding\n    version: 0.2.0\n  web:\n    worker: package://api.workers.iii.dev/web\n    version: 1.0.0\n    scripts: {run: node server.js}\n";
        std::fs::write(&path, text).unwrap();
        write_lock(
            &path,
            &[
                ("onboarding", "onboarding", "0.2.0", "bundle"),
                ("web", "web", "1.0.0", "bundle"),
            ],
        );
        let (mut edited, mut file, mut lock) = prepared(&path).await;

        let migration = migrate(&path, &mut edited, &mut file, &mut lock)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(migration.containers, ["onboarding"]);
        assert_eq!(
            edited,
            "containers:\n  sb: {worker: path://./sb}\n  onboarding:\n    worker: package://api.workers.iii.dev/onboarding\n    version: 0.2.0\n    start_after: [sb]\n    scripts:\n      build: iii call sandbox::build worker=onboarding\n      run: iii call sandbox::start worker=onboarding\n  web:\n    worker: package://api.workers.iii.dev/web\n    version: 1.0.0\n    scripts: {run: node server.js}\n"
        );
        // Without its lock a package's kind is unknown, so nothing is due.
        std::fs::remove_file(crate::lockfile::lock_path(&path)).unwrap();
        let mut bare = ComposeFile::load(&path).unwrap();
        crate::lockfile::attach(&mut bare).unwrap();
        assert_eq!(due_migrations(&bare), Vec::<String>::new());

        let refused = "containers:\n  sb: {worker: path://./sb}\n  onboarding:\n    worker: package://api.workers.iii.dev/onboarding\n    version: 0.2.0\n    scripts: {build: npm ci}\n";
        std::fs::write(&path, refused).unwrap();
        write_lock(&path, &[("onboarding", "onboarding", "0.2.0", "bundle")]);
        let (mut edited, mut file, mut lock) = prepared(&path).await;
        let error = migrate(&path, &mut edited, &mut file, &mut lock)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "SANDBOX_RUN_WITHOUT_BUILD");
        assert_eq!(edited, refused);
        assert!(file.containers["onboarding"].scripts.run.is_none());
    }

    /// `text` with a generated `sandbox-libkrun` at `version` appended, locked at it.
    fn with_locked_generated_adapter(path: &Path, text: &str, version: &str) -> String {
        let request = edit::parse_worker(&format!("sandbox-libkrun@{version}")).unwrap();
        let edit::Outcome::Added(text) = edit::upsert_container(text, &request).unwrap() else {
            panic!("the adapter is new");
        };
        std::fs::write(path, &text).unwrap();
        write_lock(
            path,
            &[("sandbox-libkrun", "sandbox-libkrun", version, "binary")],
        );
        text
    }

    /// Spec 7.2: a generated 0.3.x adapter moves to the newest release in range before the
    /// rewrite, in a project with a VM container; one with ephemeral sandboxes only keeps it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_generated_adapter_too_old_for_a_vm_is_updated_with_its_lock() {
        let server = adapter_registry(b"").await;
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "link", VM_MANIFEST);
        let path = dir.path().join("worker-compose.yaml");
        with_locked_generated_adapter(
            &path,
            "containers:\n  link: {worker: path://./link}\n",
            "0.3.1",
        );
        let (mut edited, mut file, mut lock) = prepared(&path).await;
        assert_eq!(lock.resolved_version("sandbox-libkrun"), Some("0.3.1"));

        let migration = crate::registry::TEST_REGISTRY
            .scope(
                server.uri(),
                migrate(&path, &mut edited, &mut file, &mut lock),
            )
            .await
            .unwrap()
            .unwrap();

        assert_eq!(migration.containers, ["link"]);
        assert!(matches!(
            migration.adapter,
            Some(AdapterChange::Upsert(ref request)) if request.key == "sandbox-libkrun"
        ));
        assert_eq!(lock.resolved_version("sandbox-libkrun"), Some("0.5.0"));
        assert_eq!(
            file.containers["sandbox-libkrun"].version.as_deref(),
            Some("0.5.0")
        );
        assert!(edited.contains("version: \"0.5.0\""), "{edited}");
        assert!(edit::is_generated_container(&edited, "sandbox-libkrun").unwrap());
        assert_eq!(file.containers["link"].start_after, ["sandbox-libkrun"]);

        // Ephemeral sandboxes only: 0.3.x serves them, and nothing is resolved.
        let text = with_locked_generated_adapter(
            &path,
            "engine: {sandbox: {}}\ncontainers:\n  plain: {worker: path://./plain}\n",
            "0.3.1",
        );
        manifest(dir.path(), "plain", "scripts: {start: run}\n");
        let (mut edited, mut file, mut lock) = prepared(&path).await;
        assert_eq!(
            migrate(&path, &mut edited, &mut file, &mut lock)
                .await
                .unwrap(),
            None
        );
        assert_eq!(edited, text);
    }

    /// An adapter the operator declared is theirs to move: refused, the file untouched.
    #[tokio::test]
    async fn an_operator_adapter_too_old_for_a_vm_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "link", VM_MANIFEST);
        let path = dir.path().join("worker-compose.yaml");
        let text = "containers:\n  sb: {worker: package://api.workers.iii.dev/sandbox-libkrun, version: 0.3.1}\n  link: {worker: path://./link}\n";
        std::fs::write(&path, text).unwrap();
        write_lock(&path, &[("sb", "sandbox-libkrun", "0.3.1", "binary")]);
        let (mut edited, mut file, mut lock) = prepared(&path).await;

        let error = migrate(&path, &mut edited, &mut file, &mut lock)
            .await
            .unwrap_err();

        assert_eq!(error.code(), "SANDBOX_ADAPTER_TOO_OLD");
        assert!(
            error
                .to_string()
                .contains("iii call compose::update worker=sb@latest"),
            "{error}"
        );
        assert_eq!(edited, text);
    }

    /// `--frozen` edits nothing: a due migration first, then a missing adapter, then one out of
    /// range.
    #[test]
    fn frozen_refuses_a_due_migration_before_the_adapter_checks() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "link", VM_MANIFEST);
        let due = parse(dir.path(), "containers:\n  link: {worker: path://./link}\n");
        let error = require_declared_adapter(&due, "default").unwrap_err();
        assert_eq!(error.code(), "VM_SCRIPTS_MISSING");
        assert!(error.to_string().starts_with("link: "), "{error}");
        assert!(error.to_string().contains("iii compose --up"), "{error}");

        let explicit = "containers:\n  link:\n    worker: path://./link\n    start_after: [sb]\n    scripts: {build: iii call sandbox::build worker=link, run: iii call sandbox::start worker=link}\n";
        let missing = parse(
            dir.path(),
            &explicit.replace("start_after: [sb]", "start_after: []"),
        );
        // Without an adapter its `start_after` cannot name one: due, and refused as such.
        assert_eq!(
            require_declared_adapter(&missing, "default")
                .unwrap_err()
                .code(),
            "VM_SCRIPTS_MISSING"
        );
        let ephemeral = parse(
            dir.path(),
            "engine: {sandbox: {}}\ncontainers:\n  plain: {worker: path://./link, scripts: {build: \"\", run: x}}\n",
        );
        assert_eq!(
            require_declared_adapter(&ephemeral, "default")
                .unwrap_err()
                .code(),
            "SANDBOX_ADAPTER_NOT_DECLARED"
        );
        let old = parse(
            dir.path(),
            &format!("{explicit}  sb: {{worker: package://sandbox-libkrun, version: 0.3.1}}\n"),
        );
        assert_eq!(
            require_declared_adapter(&old, "default")
                .unwrap_err()
                .code(),
            "SANDBOX_ADAPTER_TOO_OLD"
        );
        let current = parse(
            dir.path(),
            &format!("{explicit}  sb: {{worker: package://sandbox-libkrun, version: 0.5.0}}\n"),
        );
        require_declared_adapter(&current, "default").unwrap();
    }

    /// Spec 4.2, a code per rule. On Windows a container that runs `iii call sandbox::start` is
    /// `SANDBOX_UNSUPPORTED_PLATFORM` first; the other rules hold there too.
    #[test]
    fn the_rules_of_the_explicit_mode_have_their_codes() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "vm", VM_MANIFEST);
        manifest(dir.path(), "host", "scripts: {start: run}\n");
        let check = |containers: &str| {
            let mut file = parse(dir.path(), &format!("containers:\n{containers}"));
            for (key, kind) in [("bin", "binary"), ("app", "bundle")] {
                if let Some(container) = file.containers.get_mut(key) {
                    container.resolved_package =
                        Some(package(&format!("name: {key}, type: {kind}")));
                }
            }
            validate_scripts(&file).err().map(|error| error.code())
        };
        let vm = |key: &str| {
            format!(
                "start_after: [sb], scripts: {{build: iii call sandbox::build worker={key}, run: iii call sandbox::start worker={key}}}"
            )
        };
        let sb = "  sb: {worker: package://sandbox-libkrun, version: 0.5.0}\n";
        // A container that runs `iii call sandbox::start`, and is not a binary package.
        let in_vm = |code: Option<&'static str>| {
            if cfg!(windows) {
                Some("SANDBOX_UNSUPPORTED_PLATFORM")
            } else {
                code
            }
        };
        for (containers, code) in [
            (format!("{sb}  vm: {{worker: path://./vm, {}}}\n", vm("vm")), in_vm(None)),
            (
                format!("{sb}  app: {{worker: package://app, version: 1.0.0, {}}}\n", vm("app")),
                in_vm(None),
            ),
            (
                format!("{sb}  host: {{worker: path://./host, {}}}\n", vm("host")),
                in_vm(Some("SANDBOX_RUN_NOT_A_VM_WORKER")),
            ),
            // A binary in a VM names its image; on the host its scripts are its own (spec 4.2).
            (
                format!("{sb}  bin: {{worker: package://bin, version: 1.0.0, {}}}\n", vm("bin")),
                Some("SANDBOX_BINARY_WITHOUT_BASE_IMAGE"),
            ),
            (
                format!(
                    "{sb}  bin: {{worker: package://bin, version: 1.0.0, runtime: {{base_image: alpine}}, {}}}\n",
                    vm("bin")
                ),
                in_vm(None),
            ),
            (
                "  bin: {worker: package://bin, version: 1.0.0, scripts: {build: make, run: ./bin --serve}}\n"
                    .into(),
                None,
            ),
            (
                "  vm: {worker: path://./vm, scripts: {build: iii call sandbox::build worker=vm, run: node .}}\n"
                    .into(),
                Some("SANDBOX_BUILD_WITHOUT_RUN"),
            ),
            (
                format!("{sb}  vm: {{worker: path://./vm, start_after: [sb], scripts: {{build: npm ci, run: iii call sandbox::start worker=vm}}}}\n"),
                in_vm(Some("SANDBOX_RUN_WITHOUT_BUILD")),
            ),
            (
                format!("{sb}  vm: {{worker: path://./vm, start_after: [sb], scripts: {{build: '', run: iii call sandbox::start worker=vm}}}}\n"),
                in_vm(Some("SANDBOX_RUN_WITHOUT_BUILD")),
            ),
            // On the host, with nothing to build or a build of its own.
            (
                "  vm: {worker: path://./vm, scripts: {build: '', run: node .}}\n".into(),
                None,
            ),
            (
                "  app: {worker: package://app, version: 1.0.0, scripts: {build: npm ci, run: node .}}\n".into(),
                None,
            ),
        ] {
            assert_eq!(check(&containers), code, "{containers}");
        }
    }

    /// `fx.sealed` runs only in a VM, never on the adapter itself, and Compose alone sets
    /// `III_TOKEN` of a sealed guest.
    #[test]
    fn fx_sealed_needs_the_vm_scripts_is_refused_on_the_adapter_and_refuses_a_user_iii_token() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "vm", VM_MANIFEST);
        manifest(dir.path(), "host", "scripts: {start: run}\n");
        manifest(
            dir.path(),
            "sb",
            "name: sandbox-libkrun\nscripts: {start: run}\n",
        );
        let check = |containers: &str| {
            let file = parse(dir.path(), &format!("containers:\n{containers}"));
            check_scripts(&file, false).err().map(|error| error.code())
        };
        let vm = "start_after: [sb], scripts: {build: iii call sandbox::build worker=vm, run: iii call sandbox::start worker=vm}";
        let sb = "  sb: {worker: path://./sb}\n";
        for (containers, code) in [
            (
                format!("{sb}  vm: {{worker: path://./vm, fx: {{sealed: true}}, {vm}}}\n"),
                None,
            ),
            (
                "  host: {worker: path://./host, fx: {sealed: true}}\n".to_string(),
                Some("FX_SEALED_NEEDS_VM"),
            ),
            (
                "  sb: {worker: path://./sb, fx: {sealed: true}}\n".to_string(),
                Some("FX_SEALED_ADAPTER"),
            ),
            (
                format!(
                    "{sb}  vm: {{worker: path://./vm, fx: {{sealed: true}}, environment: {{III_TOKEN: x}}, {vm}}}\n"
                ),
                Some("FX_SEALED_RESERVED_ENV"),
            ),
            // The seal drops every user `III_*` variable: it is refused, not lost.
            (
                format!(
                    "{sb}  vm: {{worker: path://./vm, fx: {{sealed: true}}, environment: {{III_CUSTOM: x}}, {vm}}}\n"
                ),
                Some("FX_SEALED_RESERVED_ENV"),
            ),
            // An unsealed container keeps its own III_TOKEN.
            (
                "  host: {worker: path://./host, environment: {III_TOKEN: x}}\n".to_string(),
                None,
            ),
        ] {
            assert_eq!(check(&containers), code, "{containers}");
        }
    }

    /// `destroy` answers S509 while the adapter aborts a stopped build of the same state: it is
    /// asked again, and a refusal that outlasts the grace only leaves the state behind.
    #[tokio::test]
    async fn a_destroy_refused_for_a_running_build_is_asked_again() {
        for (refusals, destroyed) in [(2_usize, true), (usize::MAX, false)] {
            let destroys = std::sync::atomic::AtomicUsize::new(0);
            let (url, mut called) = fake_engine_url(move |function, _| match function {
                "sandbox-libkrun::worker::destroy" => {
                    if destroys.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < refusals {
                        refused(SandboxErrorCode::S509, 0)
                    } else {
                        answered(json_destroyed())
                    }
                }
                _ => not_found(),
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            manifest(dir.path(), "vm", VM_MANIFEST);
            let file = parse(
                dir.path(),
                "containers:\n  vm: {worker: path://./vm, scripts: {build: iii call sandbox::build worker=vm, run: iii call sandbox::start worker=vm}}\n",
            );
            let engine = EngineClient::connect(&url, "t", "shop");
            while !engine.is_connected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (shutdown, post_runs, diagnostics) = Default::default();
            let logs = crate::logs::LogStore::open(dir.path().join("logs")).unwrap();
            let ctx = LifecycleCtx {
                shutdown: &shutdown,
                file: &file,
                engine: &engine,
                post_runs: &post_runs,
                compose_namespace: "t",
                project_namespace: "shop",
                engine_url: &url,
                package_cache: dir.path(),
                logs: &logs,
                state_dir: dir.path(),
                sandbox_token: "t",
                empty_env_diagnostics: &diagnostics,
                legacy_vms: &Default::default(),
                take_over: None,
            };
            let began = tokio::time::Instant::now();
            destroy_vm(&ctx, "vm", "sandbox-libkrun", "shop", true).await;
            let calls: Vec<String> = drain(&mut called)
                .into_iter()
                .map(|(call, _)| call)
                .collect();
            if destroyed {
                assert_eq!(calls, ["worker::destroy"; 3]);
            } else {
                assert!(calls.len() > 3, "{calls:?}");
                assert!(
                    began.elapsed() >= BUILD_ABORT_GRACE,
                    "{:?}",
                    began.elapsed()
                );
            }
        }
    }

    fn json_destroyed() -> serde_json::Value {
        serde_json::json!({ "destroyed": true })
    }

    /// `worker::destroy` carries `prune` only when asked, and a destroy that keeps the data asks
    /// the adapter for `worker.prune` first: without it nothing is destroyed, since the adapter
    /// would ignore `prune: false` and delete everything (spec 7.2, 8.2).
    #[tokio::test]
    async fn a_destroy_keeps_the_data_only_on_an_adapter_with_worker_prune() {
        type Expected = &'static [(&'static str, Option<bool>)];
        let cases: [(&[&str], bool, Expected); 4] = [
            (
                &[contract::FEATURE_PRUNE],
                false,
                &[("adapter::info", None), ("worker::destroy", None)],
            ),
            (
                &[contract::FEATURE_PRUNE],
                true,
                &[("worker::destroy", Some(true))],
            ),
            (&[], true, &[("worker::destroy", Some(true))]),
            (&[], false, &[("adapter::info", None)]),
        ];
        for (features, prune, expected) in cases {
            let advertised: Vec<String> = features.iter().map(|f| f.to_string()).collect();
            let (url, mut called) = fake_engine_url(move |function, _| match function {
                "sandbox-libkrun::adapter::info" => answered(contract::AdapterInfo {
                    adapter: "sandbox-libkrun".into(),
                    adapter_version: "0.5.0".into(),
                    contract: contract::ContractVersion::CURRENT,
                    features: advertised.clone(),
                    boundaries: None,
                    seal_limits: None,
                    seal_unavailable: None,
                    seal_vm_unavailable: None,
                }),
                "sandbox-libkrun::worker::destroy" => answered(serde_json::json!({
                    "destroyed": true,
                    "kept": ["/home/me/.iii/sandbox/workers/v/upper.ext4"]
                })),
                _ => not_found(),
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            manifest(dir.path(), "vm", VM_MANIFEST);
            let file = parse(
                dir.path(),
                "containers:\n  vm: {worker: path://./vm, scripts: {build: iii call sandbox::build worker=vm, run: iii call sandbox::start worker=vm}}\n",
            );
            let engine = EngineClient::connect(&url, "t", "shop");
            while !engine.is_connected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (shutdown, post_runs, diagnostics) = Default::default();
            let logs = crate::logs::LogStore::open(dir.path().join("logs")).unwrap();
            let ctx = LifecycleCtx {
                shutdown: &shutdown,
                file: &file,
                engine: &engine,
                post_runs: &post_runs,
                compose_namespace: "t",
                project_namespace: "shop",
                engine_url: &url,
                package_cache: dir.path(),
                logs: &logs,
                state_dir: dir.path(),
                sandbox_token: "t",
                empty_env_diagnostics: &diagnostics,
                legacy_vms: &Default::default(),
                take_over: None,
            };
            destroy_vm(&ctx, "vm", "sandbox-libkrun", "shop", prune).await;
            let mut calls = Vec::new();
            while let Ok((function, payload)) = called.try_recv() {
                let suffix = function.trim_start_matches("sandbox-libkrun::").to_string();
                calls.push((
                    suffix,
                    payload.get("prune").and_then(serde_json::Value::as_bool),
                ));
            }
            let expected: Vec<(String, Option<bool>)> = expected
                .iter()
                .map(|(call, prune)| (call.to_string(), *prune))
                .collect();
            assert_eq!(calls, expected, "prune {prune}, features {features:?}");
        }
    }

    #[test]
    fn a_destroy_says_where_the_data_stayed() {
        let reply = |destroyed: bool, kept: &[&str]| WorkerDestroyResponse {
            destroyed,
            kept: kept.iter().map(|path| path.to_string()).collect(),
        };
        let disk = "/home/me/.iii/sandbox/workers/v/upper.ext4";
        assert_eq!(
            destroyed_line("9f2c1e", false, &reply(true, &[disk])).as_deref(),
            Some(format!("removed the VM state of 9f2c1e; kept its data in {disk}").as_str())
        );
        assert_eq!(
            destroyed_line("9f2c1e", true, &reply(true, &[])).as_deref(),
            Some("removed the VM state and data of 9f2c1e")
        );
        assert_eq!(
            destroyed_line("9f2c1e", false, &reply(true, &[])).as_deref(),
            Some("removed the VM state of 9f2c1e")
        );
        assert_eq!(
            destroyed_line("9f2c1e", false, &reply(false, &[disk])).as_deref(),
            Some(format!("no VM state for 9f2c1e; its data stays in {disk}").as_str())
        );
        assert_eq!(destroyed_line("9f2c1e", false, &reply(false, &[])), None);
    }

    /// A container with its own `runtime.base_image` and no `scripts.run` gets the explicit VM
    /// mode written, a binary package among them, and a binary in a VM is a need of its own.
    #[test]
    fn a_base_image_without_scripts_is_due_and_a_vm_binary_is_its_own_need() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "host", "scripts: {start: run}\n");
        let mut file = parse(
            dir.path(),
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: 0.5.0}\n  \
             bin: {worker: package://bin, version: 1.0.0, runtime: {base_image: alpine}}\n  \
             host: {worker: path://./host, runtime: {base_image: alpine}}\n  \
             plain: {worker: package://plain, version: 1.0.0, scripts: {run: ./plain}}\n  \
             done: {worker: package://done, version: 1.0.0, start_after: [sb], runtime: \
             {base_image: alpine}, scripts: {build: iii call sandbox::build worker=done, run: iii call \
             sandbox::start worker=done}}\n",
        );
        for key in ["bin", "plain", "done"] {
            file.containers.get_mut(key).unwrap().resolved_package =
                Some(package(&format!("name: {key}, type: binary")));
        }
        assert_eq!(due_migrations(&file), ["bin", "host"]);
        assert_eq!(
            needs(&file, "default"),
            vec![
                Need::VmBinary("bin".into()),
                Need::VmLocal("host".into()),
                Need::VmBinary("done".into())
            ]
        );
        if cfg!(unix) {
            validate_scripts(&file).unwrap();
        }
    }

    /// Every package container with scripts reaches its package directory, a binary's host
    /// `scripts.run` included, and learns its package's kind; one without scripts on the host
    /// gets none of it (spec 4.2, 7.5).
    #[test]
    fn a_package_with_scripts_gets_its_directory_and_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = parse(
            dir.path(),
            "containers:\n  wrapped: {worker: package://tool, version: 1.0.0, scripts: {run: ./tool --serve}}\n  \
             plain: {worker: package://tool, version: 1.0.0}\n",
        );
        for key in ["wrapped", "plain"] {
            file.containers.get_mut(key).unwrap().resolved_package =
                Some(package("name: tool, type: binary"));
        }
        let mut env = BTreeMap::new();
        layer_package_env(&file, "wrapped", &mut env).unwrap();
        assert_eq!(env[vm_call::PACKAGE_KIND_ENV], "binary");
        assert_eq!(env[vm_call::PACKAGE_NAME_ENV], "tool");
        assert!(
            Path::new(&env[vm_call::PACKAGE_DIR_ENV])
                .ends_with(Path::new(".iii").join("workers").join("wrapped")),
            "{env:?}"
        );
        let mut env = BTreeMap::new();
        layer_package_env(&file, "plain", &mut env).unwrap();
        assert!(env.is_empty(), "{env:?}");
        assert!(host_only(vm_call::PACKAGE_KIND_ENV));
    }

    /// A VM that cannot have the library of the project fails its check, before its build and
    /// its start, and the error says what to do. The check reads what `iii call` reads.
    #[cfg(unix)]
    #[test]
    fn a_vm_with_no_place_for_the_library_fails_before_its_build() {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("p");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("iii.worker.yaml"), VM_MANIFEST).unwrap();
        std::fs::create_dir_all(top.path().join("outside/javascript")).unwrap();
        std::os::unix::fs::symlink("../outside", dir.join("worker-clients")).unwrap();
        let file = parse(
            &dir,
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: 0.5.0}\n  api:\n    worker: path://.\n    start_after: [sb]\n    scripts: {build: iii call sandbox::build worker=api, run: iii call sandbox::start worker=api}\n",
        );
        let mut env = file.containers["api"].resolve_user_env("api").unwrap();
        layer_own_vm_env(&file, "api", "p", Path::new("/state"), "orders", &mut env).unwrap();
        let error = check_vm_library(&file, "api", &env)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "`worker-clients` links to `../outside`, which the copy of the folder of `api` at \
                 /workspace does not have"
            ),
            "{error}"
        );
        // A real folder: the copy has it.
        std::fs::remove_file(dir.join("worker-clients")).unwrap();
        std::fs::create_dir_all(dir.join("worker-clients/javascript")).unwrap();
        check_vm_library(&file, "api", &env).unwrap();
    }

    /// A stop does not check the library: a link that went bad after the start keeps no
    /// `post_run` from running, though a build or a start of the VM now fails.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_runs_post_run_after_the_library_went_bad() {
        let (url, _called) = fake_engine_url(|function, _| match function {
            "sandbox-libkrun::worker::destroy" => {
                answered(serde_json::json!({ "destroyed": true }))
            }
            _ => not_found(),
        })
        .await;
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("p");
        std::fs::create_dir_all(dir.join("worker-clients/javascript")).unwrap();
        std::fs::write(dir.join("iii.worker.yaml"), VM_MANIFEST).unwrap();
        let out = top.path().join("post_run.out");
        let file = parse(
            &dir,
            &format!(
                "containers:\n  api:\n    worker: path://.\n    scripts: {{run: iii call sandbox::start worker=api, post_run: 'echo done > {}'}}\n",
                out.display()
            ),
        );
        let engine = EngineClient::connect(&url, "t", "t");
        let (shutdown, post_runs, diagnostics) = Default::default();
        let logs = crate::logs::LogStore::open(top.path().join("logs")).unwrap();
        let ctx = LifecycleCtx {
            shutdown: &shutdown,
            file: &file,
            engine: &engine,
            post_runs: &post_runs,
            compose_namespace: "t",
            project_namespace: "shop",
            engine_url: &url,
            package_cache: top.path(),
            logs: &logs,
            state_dir: top.path(),
            sandbox_token: "t",
            empty_env_diagnostics: &diagnostics,
            legacy_vms: &Default::default(),
            take_over: None,
        };
        let container = &file.containers["api"];
        let env = crate::lifecycle::container_env(&ctx, "api", container, false).unwrap();
        check_vm_library(&file, "api", &env).unwrap();
        let mut sleep = tokio::process::Command::new("sleep");
        sleep.arg("60");
        let mut children = crate::lifecycle::Children::from([(
            "api".to_string(),
            crate::process::spawn_supervised(sleep).unwrap().into(),
        )]);

        // After the start, `worker-clients` becomes a link out of the folder.
        std::fs::remove_dir_all(dir.join("worker-clients")).unwrap();
        std::fs::create_dir_all(top.path().join("outside/javascript")).unwrap();
        std::os::unix::fs::symlink("../outside", dir.join("worker-clients")).unwrap();
        let env = crate::lifecycle::container_env(&ctx, "api", container, false).unwrap();
        assert!(check_vm_library(&file, "api", &env).is_err());

        let removed = crate::lifecycle::remove_one(
            &ctx,
            &mut children,
            &mut BTreeMap::new(),
            "api",
            "rm".into(),
            false,
        )
        .await;
        assert_eq!(removed.status, crate::lifecycle::OpStatus::Ok);
        post_runs.shutdown().await;
        assert_eq!(std::fs::read_to_string(&out).unwrap_or_default(), "done\n");
    }

    /// A variable's name is forwarded whole: one holding a comma names no other variable, so a
    /// host variable it seems to list stays out of the guest.
    #[test]
    fn a_variable_name_with_a_comma_names_no_other() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", VM_MANIFEST);
        let file = parse(
            dir.path(),
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: 0.5.0}\n  api:\n    worker: path://./api\n    start_after: [sb]\n    environment: {'KEY,HOST_ONLY': v}\n    scripts: {build: iii call sandbox::build worker=api, run: iii call sandbox::start worker=api}\n",
        );
        let mut env = file.containers["api"].resolve_user_env("api").unwrap();
        layer_own_vm_env(&file, "api", "p", Path::new("/state"), "orders", &mut env).unwrap();
        // The process's environment holds the machine's variables beside the container's.
        env.insert("HOST_ONLY".into(), "host secret".into());

        let guest = vm_call::worker_env(&env);

        assert_eq!(guest.get("KEY,HOST_ONLY").map(String::as_str), Some("v"));
        assert!(!guest.contains_key("HOST_ONLY"), "{guest:?}");
    }

    /// `--no-vm`: what the file puts in a VM is a process of this host, and nothing is written.
    #[test]
    fn without_vms_a_worker_runs_the_command_its_vm_would() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", VM_MANIFEST);
        let text = "containers:\n  api:\n    worker: path://./api\n    scripts: {build: iii call sandbox::build worker=api, run: iii call sandbox::start worker=api}\n  own:\n    worker: path://./api\n    scripts: {build: iii call sandbox::build, run: \"iii call sandbox::start worker=own 'command=node it''s.js'\"}\n  plain: {worker: path://./api}\n  tool:\n    worker: package://tool\n    version: 1.0.0\n    runtime: {base_image: python}\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n  host:\n    worker: path://./api\n    scripts: {build: make, run: ./host}\n  sealed:\n    worker: path://./api\n    fx: {sealed: true}\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n";
        let mut file = TEST_NO_VM.sync_scope(true, || parse(dir.path(), text));
        file.containers["tool"].resolved_package = Some(package("name: tool, type: binary"));
        let scripts = |key: &str| {
            let scripts = &file.containers[key].scripts;
            (scripts.build.as_deref(), scripts.run.as_deref())
        };
        assert_eq!(scripts("api"), (None, None));
        assert_eq!(scripts("own"), (None, Some("node its.js")));
        assert_eq!(scripts("tool"), (None, None));
        assert_eq!(file.containers["tool"].base_image, None);
        assert_eq!(scripts("host"), (Some("make"), Some("./host")));
        // An edit starts from what the file says: a new image is one for its VM.
        let mut image = edit::parse_worker("tool@1.0.0").unwrap();
        image.fields = serde_yaml::from_str("runtime: {base_image: node}").unwrap();
        let edited = crate::config::effective_container(&file, &image).unwrap();
        assert!(runs_in_vm(&edited));
        // The seal is the VM's: it is never run without.
        assert!(runs_in_vm(&file.containers["sealed"]));
        assert_eq!(due_migrations(&file), ["api", "own", "plain", "sealed"]);
        TEST_NO_VM.sync_scope(true, || {
            assert_eq!(due_migrations(&file), ["sealed"]);
            let line = "iii call sandbox::start worker=api command=$RUN";
            let odd = format!("containers:\n  api: {{worker: path://./api, scripts: {{build: iii call sandbox::build, run: {line}}}}}\n");
            let refused = ComposeFile::parse(&odd, dir.path().join("worker-compose.yaml"));
            assert_eq!(refused.unwrap_err().code(), "NO_VM_RUN_UNREADABLE");
        });
    }

    /// Spec 8.3 and 9.4: the guest gets the container's own variables, its user's own
    /// `III_SANDBOX_*` included, and the reserved contract, never the inputs of the commands.
    #[test]
    fn the_guest_gets_its_variables_and_the_contract_but_no_command_input() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", VM_MANIFEST);
        let mut file = parse(
            dir.path(),
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: 0.5.0}\n  api:\n    worker: path://./api\n    start_after: [sb]\n    environment: {API_KEY: k, III_SANDBOX_MINE: mine}\n    scripts: {build: iii call sandbox::build worker=api, build_timeout: 90s, run: iii call sandbox::start worker=api}\n  app: {worker: package://app, version: 1.0.0, start_after: [sb], scripts: {build: iii call sandbox::build worker=app, run: iii call sandbox::start worker=app}}\n",
        );
        file.containers["app"].resolved_package = Some(package("name: app, type: bundle"));
        let compose_file = crate::spawn::canonical_compose_file(&file.path);
        let compose_dir = compose_file.parent().unwrap();
        let forwarded = |env: &BTreeMap<String, String>| -> BTreeSet<String> {
            serde_json::from_str(&env[vm_call::WORKER_ENV_KEYS_ENV]).unwrap()
        };
        let host_inputs = [
            "III_BUILD_DIR",
            "III_BUILD_TIMEOUT_MS",
            "III_BUILD_COMPOSE_FILE",
            "III_PACKAGE_DIR",
            "III_PACKAGE_NAME",
            "III_URL",
            "III_SANDBOX_WORKER_TOKEN",
            "III_SANDBOX_HOST_ROOTS",
        ];

        let mut env = file.containers["api"].resolve_user_env("api").unwrap();
        layer_own_vm_env(&file, "api", "p", Path::new("/state"), "orders", &mut env).unwrap();
        let keys = forwarded(&env);
        for kept in [
            "API_KEY",
            "III_SANDBOX_MINE",
            "III_COMPOSE_FILE",
            "III_COMPOSE_DIR",
            "III_WORKER_NAME",
            "III_NAMESPACE",
        ] {
            assert!(keys.contains(kept), "{kept}: {keys:?}");
        }
        for input in host_inputs {
            assert!(!keys.contains(input), "{input}: {keys:?}");
        }
        assert_eq!(
            Path::new(&env[vm_call::BUILD_DIR_ENV]),
            compose_dir.join(".iii/build/api")
        );
        assert_eq!(env[vm_call::BUILD_TIMEOUT_ENV], "90000");
        assert_eq!(
            Path::new(&env[vm_call::BUILD_COMPOSE_FILE_ENV]),
            compose_file
        );

        // A bundle gets its package directory and name, kept from the guest too.
        let mut env = BTreeMap::new();
        layer_own_vm_env(&file, "app", "p", Path::new("/state"), "orders", &mut env).unwrap();
        assert_eq!(
            Path::new(&env[vm_call::PACKAGE_DIR_ENV]),
            compose_dir.join(".iii/workers/app")
        );
        assert_eq!(env[vm_call::PACKAGE_NAME_ENV], "app");
        let keys = forwarded(&env);
        for input in host_inputs {
            assert!(!keys.contains(input), "{input}: {keys:?}");
        }
    }

    /// `worker=` on an `iii call sandbox::*` line names the container's own VM; another name is
    /// refused on load, and the forms written before `iii call` streamed are due for the rewrite.
    #[test]
    fn the_worker_of_an_iii_call_line_is_its_own_container() {
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "vm",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let own = parse(
            dir.path(),
            "containers:\n  vm: {worker: path://./vm, scripts: {build: iii call sandbox::build \
             worker=vm, run: iii call sandbox::start worker=vm}}\n",
        );
        validate_script_rules(&own).unwrap();
        // The build's rules leave the platform out; a host without VMs refuses the same file.
        assert_eq!(
            check_scripts(&own, true).unwrap_err().code(),
            "SANDBOX_UNSUPPORTED_PLATFORM"
        );
        let other = parse(
            dir.path(),
            "containers:\n  vm: {worker: path://./vm, scripts: {build: iii call sandbox::build \
             worker=vm, run: \"iii call sandbox::start 'worker=api'\"}}\n",
        );
        let error = validate_script_rules(&other).unwrap_err();
        assert_eq!(error.code(), "SANDBOX_WORKER_MISMATCH");
        assert!(error.to_string().contains("scripts.run"), "{error}");
        assert!(error.to_string().contains("'api'"), "{error}");
    }

    #[test]
    fn a_refused_build_command_is_named_and_not_quoted() {
        let file = ComposeFile::parse(
            "containers:\n  api: {worker: package://api, version: 1.0.0, scripts: {run: iii call sandbox::start, build: \"npm ci --token ${CARGO_PKG_NAME}\"}}\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let error = validate_script_rules(&file).unwrap_err();
        assert_eq!(error.code(), "SANDBOX_RUN_WITHOUT_BUILD");
        let message = error.to_string();
        assert!(message.contains("scripts.build"), "{message}");
        assert!(!message.contains("iii-compose"), "{message}");
    }

    /// A key or a guest command that `iii call` would decode as other JSON (`123`, `true`,
    /// `"api"`) is written as a JSON string, so the call receives the string; an ordinary one
    /// keeps its bare form.
    #[test]
    fn arguments_iii_call_would_decode_as_json_stay_strings() {
        assert_eq!(
            start_line("api", None),
            "iii call sandbox::start worker=api"
        );
        assert_eq!(build_line("api"), "iii call sandbox::build worker=api");
        for key in ["123", "true", "null", "\"api\"", "1e5", "{}"] {
            for line in [start_line(key, Some("true")), build_line(key)] {
                // What `sh` hands `iii call`, decoded as `iii call` decodes `key=value`.
                for word in &shell_words(&line)[3..] {
                    let (name, raw) = word.split_once('=').unwrap();
                    let expected = if name == "worker" { key } else { "true" };
                    assert_eq!(cli_value(raw), serde_json::json!(expected), "{line}");
                }
                assert_eq!(call_worker(&line), Some(serde_json::json!(key)), "{line}");
            }
            assert_eq!(
                crate::edit::sandbox_guest_command(&start_line(key, Some("true"))),
                Some((key.to_string(), "true".to_string()))
            );
        }
    }

    /// A `#` that starts a word starts a comment, which `sh` drops: a `worker=` in it is no
    /// argument. Inside a word or in quotes, `#` is text.
    #[test]
    fn a_worker_in_a_shell_comment_is_no_argument() {
        let dir = tempfile::tempdir().unwrap();
        let check = |run: &str| {
            let text = serde_yaml::to_string(&serde_json::json!({ "containers": { "vm": {
                "worker": "path://./vm",
                "runtime": { "base_image": "python" },
                "scripts": { "build": "iii call sandbox::build worker=vm", "run": run },
            }}}))
            .unwrap();
            validate_script_rules(&parse(dir.path(), &text))
                .err()
                .map(|error| error.to_string())
        };
        let refused = check("iii call sandbox::start worker=other # worker=vm").unwrap();
        assert!(refused.contains("'other'"), "{refused}");
        assert_eq!(
            check("iii call sandbox::start worker=vm # worker=other"),
            None
        );
        assert_eq!(
            check("iii call sandbox::start worker=vm 'command=a # worker=other' x#y"),
            None
        );
        assert_eq!(
            shell_words("iii call sandbox::start 'command=a #b' c#d # e\nf"),
            ["iii", "call", "sandbox::start", "command=a #b", "c#d"]
        );
    }

    /// Only the arguments of the `iii call` itself are read: the commands after it on other
    /// lines, or after `;`, `&&` or `|`, are not its arguments. A newline inside quotes, or a
    /// line continued with a backslash, is.
    #[test]
    fn only_the_first_command_of_a_script_names_its_worker() {
        let dir = tempfile::tempdir().unwrap();
        let check = |run: &str| {
            let text = serde_yaml::to_string(&serde_json::json!({ "containers": { "vm": {
                "worker": "path://./vm",
                "runtime": { "base_image": "python" },
                "scripts": { "build": "iii call sandbox::build worker=vm", "run": run },
            }}}))
            .unwrap();
            validate_script_rules(&parse(dir.path(), &text))
                .err()
                .map(|error| error.to_string())
        };
        for run in [
            "iii call sandbox::start worker=other\necho worker=vm",
            "iii call sandbox::start worker=other; echo worker=vm",
            "iii call sandbox::start worker=other && echo worker=vm",
            // A redirection is part of the command: the `&` in it ends nothing.
            "iii call sandbox::start 2>&1 worker=other",
            "iii call sandbox::start >&2 worker=other",
            "iii call sandbox::start &>log worker=other",
            "iii call sandbox::start <&0 worker=other",
            // A quoted `>` is an argument, so the word after it is one too.
            "iii call sandbox::start worker=vm '>' worker=other",
            "iii call sandbox::start > log worker=other",
        ] {
            let refused = check(run).unwrap_or_else(|| panic!("{run:?} passed"));
            assert!(refused.contains("'other'"), "{run:?}: {refused}");
        }
        for run in [
            // A redirection's operand is a file name, not an argument.
            "iii call sandbox::start worker=vm > worker=log",
            "iii call sandbox::start worker=vm 2>> worker=log",
            "iii call sandbox::start worker=vm >worker=log",
            "iii call sandbox::start worker=vm 2>worker=log < worker=in",
            "iii call sandbox::start 2>&1 worker=vm",
            "iii call sandbox::start &>log worker=vm & echo worker=other",
            "iii call sandbox::start worker=vm; echo worker=other",
            "iii call sandbox::start worker=vm | tee out worker=other",
            "iii call sandbox::start \\\n  worker=vm",
        ] {
            assert_eq!(check(run), None, "{run:?}");
        }
        let line = "iii call sandbox::start worker=vm 'command=a\nb' x\ny";
        assert_eq!(call_argument(line, "command").as_deref(), Some("a\nb"));
    }

    /// The worker a line sends is checked as `iii call` builds the payload: from `--json` too,
    /// a `worker=` over it, and a value that decodes as another type than a string is no key.
    #[test]
    fn the_worker_a_line_sends_through_json_is_checked_too() {
        let dir = tempfile::tempdir().unwrap();
        let check = |run: &str| {
            let text = serde_yaml::to_string(&serde_json::json!({ "containers": { "vm": {
                "worker": "path://./vm",
                "runtime": { "base_image": "python" },
                "scripts": { "build": "iii call sandbox::build worker=vm", "run": run },
            }}}))
            .unwrap();
            validate_script_rules(&parse(dir.path(), &text))
                .err()
                .map(|error| (error.code(), error.to_string()))
        };
        for (run, sent) in [
            (
                r#"iii call sandbox::start --json '{"worker":"other"}'"#,
                Some("'other'"),
            ),
            (
                r#"iii call sandbox::start --json='{"worker":"other"}'"#,
                Some("'other'"),
            ),
            (
                r#"iii call sandbox::start worker=other --json '{"worker":"vm"}'"#,
                Some("'other'"),
            ),
            ("iii call sandbox::start worker=7", Some("'7'")),
            (
                r#"iii call sandbox::start --json '{"worker":"other"}' worker=vm"#,
                None,
            ),
            (r#"iii call sandbox::start --json '{"worker":"vm"}'"#, None),
            ("iii call sandbox::start", None),
        ] {
            match (check(run), sent) {
                (None, None) => {}
                (Some((code, message)), Some(sent)) => {
                    assert_eq!(code, "SANDBOX_WORKER_MISMATCH", "{run}");
                    assert!(message.contains(sent), "{run}: {message}");
                }
                (got, _) => panic!("{run}: {got:?}"),
            }
        }
    }

    #[test]
    fn call_arguments_are_read_as_sh_reads_them() {
        let line = start_line("my-api", Some("node app.js --name 'x'"));
        assert_eq!(
            line,
            "iii call sandbox::start worker=my-api 'command=node app.js --name '\\''x'\\'''"
        );
        assert_eq!(call_argument(&line, "worker").as_deref(), Some("my-api"));
        assert_eq!(
            call_argument(&line, "command").as_deref(),
            Some("node app.js --name 'x'")
        );
        assert_eq!(
            build_line("my-api"),
            "iii call sandbox::build worker=my-api"
        );
        assert!(is_sandbox_run("iii call sandbox::start worker=a"));
        assert!(!is_sandbox_run("iii sandbox run"));
        assert!(!is_sandbox_build("iii sandbox build"));
        assert!(!is_sandbox_run("iii call sandbox::run"));
    }
}
