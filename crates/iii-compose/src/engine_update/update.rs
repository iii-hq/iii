// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `compose::engine-update` on the engine it replaces: everything up to the restart.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{
    ENGINE_CONTAINER, Management, ReleaseArchive, WorkerCheck, WorkerStatus,
    check::{lookup, owner_for, unavailable, workers_on},
    current_version, parse_version, phase,
    record::{self, Locked, Paths, Phase, Record, WorkerMove},
    refusal, release,
    restart::{self, RestartPlan},
    timeouts,
};
use crate::{
    daemon::Daemon,
    error::{ComposeError, Result},
    operation::{Operation, OperationStatus},
};

/// An engine update the daemon accepted: the release is there, this daemon can install it, and
/// it holds every project's mutation lock. Dropped, it lets other operations run again.
pub(crate) struct Accepted {
    daemon: Arc<Daemon>,
    owner: PathBuf,
    from: String,
    to: String,
    archive: ReleaseArchive,
    exe_path: PathBuf,
    argv: Vec<String>,
    /// Where the daemon runs, and where the restart starts it again: a relative `-f` in `argv`
    /// names a file there.
    cwd: PathBuf,
    /// What the update moves: the `update` rows of a fresh check, or what the caller named.
    workers: Vec<String>,
    /// Workers no newer version of which runs on the target, with why: left as they are,
    /// never verified.
    incompatible: BTreeMap<String, (Option<String>, String)>,
    supervision: record::Supervision,
    _mutations: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for Accepted {
    fn drop(&mut self) {
        self.daemon.set_engine_update_running(false);
    }
}

impl Accepted {
    /// How many workers the update moves, for the accepted outcome.
    pub fn requested(&self) -> usize {
        self.workers.len()
    }

    pub fn detail(&self) -> String {
        format!("updating iii {} to {}", self.from, self.to)
    }
}

/// Checks everything the update needs before it is accepted: each refusal leaves the daemon as
/// it was.
pub(crate) async fn accept(
    daemon: &Arc<Daemon>,
    file: Option<&Path>,
    version: &str,
    workers: Option<Vec<String>>,
) -> Result<Accepted> {
    let management = Management::of(daemon);
    if let Some(reason) = management.unmanaged {
        return Err(ComposeError::EngineNotManaged { reason });
    }
    let Some(exe_path) = management.exe_path else {
        return Err(ComposeError::EngineNotManaged {
            reason: "This daemon cannot tell where its iii binary is.".to_string(),
        });
    };
    // Canonical, as the restarted daemon names its project when it reads the record.
    let owner = owner_for(daemon, file).await?;
    let Some(argv) = std::env::args_os()
        .map(|arg| arg.into_string().ok())
        .collect::<Option<Vec<_>>>()
    else {
        return Err(ComposeError::EngineNotManaged {
            reason: "This daemon's command line is not text, so it cannot be started again."
                .to_string(),
        });
    };
    // Refused here, before anything downloads: started anywhere else, the new engine would read a
    // relative `-f` from the wrong directory, fail after the swap, and roll back.
    let cwd = std::env::current_dir().map_err(|error| ComposeError::EngineNotManaged {
        reason: format!(
            "This daemon's working directory cannot be read ({error}), so it cannot be started \
             again in it."
        ),
    })?;

    let release = lookup(Some(version)).await?;
    let from = current_version();
    if let Some(refused) = refusal(&from, &release.version, true) {
        return Err(refused);
    }
    let Some(archive) = release.archive else {
        return Err(ComposeError::EngineReleaseUnavailable {
            reason: format!("iii {} has no build for this machine", release.version),
        });
    };

    if !daemon.set_engine_update_running(true) {
        return Err(daemon.engine_update_running());
    }
    // From here a refusal must clear the flag again: `Accepted` does it when dropped.
    let mutations = match daemon.try_lock_every_mutation(&owner).await {
        Ok(mutations) => mutations,
        Err(error) => {
            daemon.set_engine_update_running(false);
            return Err(error);
        }
    };
    let mut accepted = Accepted {
        daemon: Arc::clone(daemon),
        owner,
        from,
        to: release.version,
        archive,
        exe_path,
        argv,
        cwd,
        workers: Vec::new(),
        incompatible: BTreeMap::new(),
        supervision: management.supervision,
        _mutations: mutations,
    };
    // The restart stops the project, and neither binary could start this file again.
    daemon.check_file(&accepted.owner)?;
    let rows = workers_on(&accepted.owner, &accepted.to).await?;
    accepted.incompatible = rows
        .iter()
        .filter(|row| row.status == WorkerStatus::Incompatible)
        .map(|row| {
            let why = row
                .message
                .clone()
                .unwrap_or_else(|| format!("no version runs on iii {}", accepted.to));
            (row.key.clone(), (row.version.clone(), why))
        })
        .collect();
    accepted.workers = moved_workers(workers, &rows, &accepted.to)?;
    Ok(accepted)
}

/// The workers an update moves: those the caller named, none for an empty list (the engine
/// alone), or without a list every `update` row.
fn moved_workers(
    named: Option<Vec<String>>,
    rows: &[WorkerCheck],
    target: &str,
) -> Result<Vec<String>> {
    Ok(match named {
        Some(named) => named_workers(named, rows, target)?,
        // By key: the update resolves each one's declared selector for the target, which
        // keeps a `latest` declared as it is. Only the forward moves the target needs.
        None => rows
            .iter()
            .filter(|row| row.status == WorkerStatus::Update)
            .map(|row| row.key.clone())
            .collect(),
    })
}

/// The workers the caller named, as `name` or `name@version`: still never moved backwards, so
/// each must be declared, its row `compatible` or `update` on the target (not `incompatible`,
/// which nothing in its selector fixes, nor `unknown`, which the registry could not tell), and
/// any version it names no lower than the locked one. All the refused ones are named at once.
fn named_workers(named: Vec<String>, rows: &[WorkerCheck], target: &str) -> Result<Vec<String>> {
    let mut refused = Vec::new();
    for spec in &named {
        let parsed = crate::edit::WorkerInput::Spec(spec.clone()).parse()?;
        let Some(row) = rows.iter().find(|row| row.key == parsed.key) else {
            refused.push(format!("{spec} (no worker {} is declared)", parsed.key));
            continue;
        };
        let said = |fallback: String| row.message.clone().unwrap_or(fallback);
        match row.status {
            WorkerStatus::Incompatible => {
                refused.push(format!(
                    "{spec} ({})",
                    said(format!("no version of it runs on iii {target}"))
                ));
                continue;
            }
            WorkerStatus::Unknown => {
                refused.push(format!(
                    "{spec} (whether it runs on iii {target} is not known: {})",
                    said("the registry could not say".to_string())
                ));
                continue;
            }
            WorkerStatus::Compatible | WorkerStatus::Update => {}
        }
        if let crate::edit::Source::Package {
            version: Some(asked),
            ..
        } = &parsed.source
            && let (Some(wanted), Some(locked)) = (
                parse_version(asked),
                row.version.as_deref().and_then(parse_version),
            )
            && wanted.cmp_precedence(&locked).is_lt()
        {
            refused.push(format!(
                "{spec} ({} is locked at {locked}; {wanted} would move it back)",
                row.key
            ));
        }
    }
    if refused.is_empty() {
        Ok(named)
    } else {
        Err(ComposeError::EngineUpdateWorkersRefused { refused })
    }
}

/// The moves a staged update would make that go back: a range or a tag the caller named can
/// resolve below the locked version.
fn backward_moves(changed: &BTreeMap<String, (Option<String>, String)>) -> Vec<String> {
    changed
        .iter()
        .filter_map(|(key, (was, now))| {
            let was = was.as_deref()?;
            let backward = parse_version(now)?
                .cmp_precedence(&parse_version(was)?)
                .is_lt();
            backward.then(|| format!("{key} ({now} would move it back from {was})"))
        })
        .collect()
}

/// Runs an accepted update up to its restart. On success it never returns: it holds the
/// mutation locks until the daemon `exec`s the new binary.
pub(crate) async fn run(operation: Arc<Operation>, accepted: Accepted) {
    // The operation is registered by now: the refusals name it from here on.
    accepted.daemon.name_engine_update(operation.id());
    let paths = Paths::for_project(&accepted.owner);
    match prepare(&operation, &accepted, &paths).await {
        Ok(()) => std::future::pending::<()>().await,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&paths.backup);
            let status = if matches!(error, ComposeError::OperationCancelled { .. }) {
                OperationStatus::Cancelled
            } else {
                OperationStatus::Failed
            };
            crate::report::daemon_line(&format!("engine update failed: {error}"), true);
            operation.finish(status, error.to_string()).await;
        }
    }
}

async fn prepare(operation: &Arc<Operation>, accepted: &Accepted, paths: &Paths) -> Result<()> {
    let daemon = &accepted.daemon;
    let (from, to) = (accepted.from.as_str(), accepted.to.as_str());
    let cancelled = || -> Result<()> {
        if operation.is_cancelled() {
            return Err(ComposeError::OperationCancelled {
                operation_id: operation.id().to_string(),
            });
        }
        Ok(())
    };

    // saving
    let file_name = accepted
        .owner
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    operation
        .emit(
            None,
            phase::SAVING,
            format!("Saving iii {from}, {file_name} and its lock"),
        )
        .await;
    let lock_file = crate::lockfile::lock_path(&accepted.owner);
    let lock_existed = {
        let (exe_path, owner, paths, lock_file) = (
            accepted.exe_path.clone(),
            accepted.owner.clone(),
            paths.clone(),
            lock_file.clone(),
        );
        blocking(move || save(&exe_path, &owner, &paths, &lock_file)).await?
    };
    let before = states(daemon, &accepted.owner).await?;
    let verify = before
        .iter()
        .filter(|(key, state)| *state == "ready" && !accepted.incompatible.contains_key(*key))
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    let excluded = excluded(&before, &verify, &accepted.incompatible);
    for (key, (version, why)) in &accepted.incompatible {
        let version = version.as_deref().unwrap_or("its locked version");
        operation
            .emit(
                Some(key),
                phase::WARNING,
                format!(
                    "{key} {version} stays as it is: {why}. It may stop working or misbehave \
                     after the update."
                ),
            )
            .await;
    }
    let owner = accepted
        .owner
        .canonicalize()
        .unwrap_or_else(|_| accepted.owner.clone());
    for other in daemon.project_files().await {
        if other.canonicalize().unwrap_or_else(|_| other.clone()) != owner {
            operation
                .emit(
                    None,
                    phase::WARNING,
                    format!(
                        "{} must be brought up again after the restart: only {} comes back with \
                         the engine.",
                        other.display(),
                        owner.display()
                    ),
                )
                .await;
        }
    }
    cancelled()?;

    // downloading
    let source = release::source().map_err(unavailable)?;
    let archive = download(operation, source, &accepted.archive).await?;
    cancelled()?;

    // verifying-download
    operation
        .emit(
            Some(ENGINE_CONTAINER),
            phase::VERIFYING_DOWNLOAD,
            format!("Checking the SHA-256 of {}", accepted.archive.name),
        )
        .await;
    let published = accepted.archive.clone();
    let new_binary = paths.new_binary();
    blocking(move || {
        published.verify(&archive).map_err(failed)?;
        let binary = source.extract(&archive).map_err(failed)?;
        install_staged(&new_binary, &binary)
    })
    .await?;
    preflight(&paths.new_binary(), to, &accepted.argv).await?;
    cancelled()?;

    // updating
    let mut moves = Vec::new();
    let staged = if accepted.workers.is_empty() {
        operation
            .emit(
                None,
                phase::UPDATING,
                format!("Every worker runs on iii {to} as it is"),
            )
            .await;
        None
    } else {
        let staged = iii_registry::for_engine_version(
            to,
            daemon.stage_update(
                &accepted.owner,
                &accepted.workers,
                operation.id().to_string(),
            ),
        )
        .await?;
        if let Some(staged) = &staged {
            let backward = backward_moves(&staged.changed_versions);
            if !backward.is_empty() {
                return Err(ComposeError::EngineUpdateWorkersRefused { refused: backward });
            }
            for (key, (was, now)) in &staged.changed_versions {
                operation
                    .emit(Some(key), phase::UPDATED, format!("Prepared for iii {to}"))
                    .await;
                moves.push(WorkerMove {
                    key: key.clone(),
                    from: was.clone(),
                    to: now.clone(),
                });
            }
        }
        staged
    };
    cancelled()?;

    // restarting: the record goes first, so a crash from here on is rolled back.
    let snapshot = operation.snapshot().await;
    let mut record = Record {
        schema: Record::schema(),
        operation_id: operation.id().to_string(),
        from: from.to_string(),
        to: to.to_string(),
        phase: Phase::Restarting,
        exe_path: accepted.exe_path.clone(),
        argv: accepted.argv.clone(),
        cwd: accepted.cwd.clone(),
        stdout: output_file(1),
        stderr: output_file(2),
        compose_file: accepted.owner.clone(),
        lock_file,
        lock_existed,
        before,
        verify,
        excluded,
        verified: Vec::new(),
        moves,
        attempts: 0,
        restart_deadline: record::deadline(timeouts().restart),
        verify_deadline: None,
        pid: std::process::id(),
        pid_birth: None,
        supervisor: accepted.supervision.supervisor,
        guard_pid: None,
        up_deadline: None,
        heartbeat: None,
        no_restart: false,
        restore_failed: None,
        requested: snapshot.requested,
        accepted_at_ms: record::now_ms()
            .saturating_sub(u64::try_from(operation.elapsed().as_millis()).unwrap_or(u64::MAX)),
        last_sequence: snapshot.last_sequence,
        last_event: None,
        events: Vec::new(),
        reason: None,
        rollback_announced: false,
        finished_at: None,
        outcome: None,
    };
    record.claim();
    let locked = Locked::acquire(paths)?;
    // A stop marked for an earlier update is no stop of this one.
    record::clear_stop(paths);
    if let Err(error) = locked.write(&record) {
        // The rename may have landed before the error (the directory's sync): no record of an
        // update that never restarted stays for a later start to read.
        let _ = std::fs::remove_file(&paths.record);
        return Err(error);
    }
    // A stop from here on is written into the record, so nothing restarts what was stopped.
    restart::watch(paths, &record.operation_id);
    // From the first write on, a failure takes the record and the new file back out, so no
    // later start reads an update that never restarted.
    let written: Result<()> = async {
        if let Some(staged) = &staged {
            staged.persist()?;
        }
        #[cfg(debug_assertions)]
        if staged.is_none() {
            edit_for_tests(&accepted.owner)?;
        }
        operation
            .emit(None, phase::RESTARTING, format!("Restarting on iii {to}"))
            .await;
        let snapshot = operation.snapshot_with_events().await;
        record.last_sequence = snapshot.last_sequence;
        record.last_event = snapshot.last_event;
        record.events = snapshot.events.unwrap_or_default();
        locked.write(&record)
    }
    .await;
    if let Err(error) = written {
        if staged.is_some()
            && let Err(restore) = restart::restore_project(paths, &record)
        {
            crate::report::daemon_line(
                &format!("engine update: could not put the project back: {restore}"),
                true,
            );
        }
        let _ = std::fs::remove_file(&paths.record);
        restart::unwatch();
        return Err(error);
    }
    drop(locked);

    crate::report::daemon_line(&format!("restarting on iii {to}"), false);
    restart::request(RestartPlan::Swap {
        paths: paths.clone(),
        record: Box::new(record),
    });
    daemon.request_restart().await;
    Ok(())
}

/// The workers of `before` the update does not wait for, and why: `incompatible` ones (whatever
/// their state), then those that were not ready.
fn excluded(
    before: &BTreeMap<String, String>,
    verify: &[String],
    incompatible: &BTreeMap<String, (Option<String>, String)>,
) -> Vec<record::Excluded> {
    before
        .iter()
        .filter(|(key, _)| !verify.contains(key))
        .map(|(key, state)| match incompatible.get(key) {
            Some((_, why)) => record::Excluded {
                key: key.clone(),
                reason: record::ExcludedReason::Incompatible,
                detail: format!("{key} stays as it is: {why}"),
            },
            None => record::Excluded {
                key: key.clone(),
                reason: record::ExcludedReason::NotReady,
                detail: format!("{key} was {state} before the update"),
            },
        })
        .collect()
}

/// Debug builds only, with `III_TEST_ENGINE_UPDATE_EDIT=1`: a comment appended to the compose
/// file and to its lock, where an update that moves workers writes them, so a test with only
/// path workers sees what a rollback puts back and what an update that stays keeps.
#[cfg(debug_assertions)]
fn edit_for_tests(owner: &Path) -> Result<()> {
    if std::env::var("III_TEST_ENGINE_UPDATE_EDIT").as_deref() != Ok("1") {
        return Ok(());
    }
    for path in [owner.to_path_buf(), crate::lockfile::lock_path(owner)] {
        let Ok(mut bytes) = std::fs::read(&path) else {
            continue;
        };
        bytes.extend_from_slice(b"# edited by the engine update under test\n");
        record::write_atomically_with_mode(&path, &bytes, None)?;
    }
    Ok(())
}

/// Runs file work that blocks (copies, a write and its fsync, an extraction) on tokio's blocking
/// pool, so the daemon's runtime keeps serving other operations while the disk takes its time.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ComposeError::EngineUpdateFailed {
            reason: format!("the update's file work did not finish: {error}"),
        })?
}

/// Saves the binary, the compose file and its lock into a fresh backup directory, readable and
/// writable by this user alone: a rollback `exec`s the binary saved there. Whether the lock
/// existed. The copies are made beside it first, and only then replace an earlier backup: its
/// `iii.old` may be the binary that runs.
fn save(exe_path: &Path, owner: &Path, paths: &Paths, lock_file: &Path) -> Result<bool> {
    let saving = paths.backup.with_extension("saving");
    let fresh = |dir: &Path| match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(record::io(dir)(error)),
    };
    fresh(&saving)?;
    record::create_private_dir(&saving)?;
    let staged = Paths {
        backup: saving.clone(),
        ..paths.clone()
    };
    std::fs::copy(exe_path, staged.old_binary()).map_err(record::io(exe_path))?;
    std::fs::copy(owner, staged.old_compose()).map_err(record::io(owner))?;
    let existed = lock_file.exists();
    if existed {
        std::fs::copy(lock_file, staged.old_lock()).map_err(record::io(lock_file))?;
    }
    fresh(&paths.backup)?;
    std::fs::rename(&saving, &paths.backup).map_err(record::io(&paths.backup))?;
    Ok(existed)
}

/// The state of every container of `file`, as `compose::status` says it.
async fn states(daemon: &Daemon, file: &Path) -> Result<BTreeMap<String, String>> {
    let project = daemon.project(file).await?;
    Ok(project
        .status()
        .await?
        .into_iter()
        .map(|status| {
            let state = serde_json::to_value(status.state)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            (status.container, state)
        })
        .collect())
}

/// Downloads the release archive, its bytes reported as `downloading` events for `iii`. A
/// cancelled operation drops the download at once: it may otherwise hold every project's
/// mutation lock for minutes.
async fn download(
    operation: &Arc<Operation>,
    source: &dyn release::ReleaseSource,
    archive: &ReleaseArchive,
) -> Result<Vec<u8>> {
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let fetch = async move {
        let mut report = crate::operation::DownloadReport::default();
        let fetched = {
            let mut progress = |current: u64, total: Option<u64>| {
                if report.admit(current, total, std::time::Instant::now()) {
                    let _ = events.send((current, total));
                }
            };
            source.download(archive, &mut progress).await
        };
        drop(events);
        (fetched, report)
    };
    let forward = async {
        while let Some((current, total)) = received.recv().await {
            operation
                .emit_download(ENGINE_CONTAINER, current, total)
                .await;
        }
    };
    let mut cancellation = operation.cancellation();
    let (fetched, mut report) = tokio::select! {
        biased;
        _ = cancellation.wait_for(|cancelled| *cancelled) => {
            return Err(ComposeError::OperationCancelled {
                operation_id: operation.id().to_string(),
            });
        }
        (fetched, ()) = async { tokio::join!(fetch, forward) } => fetched,
    };
    let bytes = fetched.map_err(failed)?;
    let length = bytes.len() as u64;
    if report.finish(length) {
        operation
            .emit_download(ENGINE_CONTAINER, length, Some(length))
            .await;
    }
    Ok(bytes)
}

fn failed(error: release::ReleaseError) -> ComposeError {
    ComposeError::EngineUpdateFailed {
        reason: error.to_string(),
    }
}

/// Writes the new binary where the swap takes it from, executable.
fn install_staged(path: &Path, binary: &[u8]) -> Result<()> {
    record::write_atomically_with_mode(path, binary, Some(0o755))
}

/// The variable that makes `iii compose` check what it would start, then exit: the update runs
/// the downloaded binary with the daemon's own command line and this set, before anything stops.
pub const SELFTEST_ENV: &str = "III_COMPOSE_ENGINE_UPDATE_SELFTEST";

/// What the self-test prints once it read everything a start reads.
pub const SELFTEST_OK: &str = "engine-update selftest ok";

/// Runs the new binary before anything stops, twice: `--version` must name the target, and the
/// daemon's own command line, as a self-test, must parse and read the project as the restart
/// will, binding no port and starting nothing. A build for another machine, a damaged one, or
/// one that cannot read this project fails here and not after the swap.
async fn preflight(binary: &Path, target: &str, argv: &[String]) -> Result<()> {
    let run = |args: &[String], selftest: bool| {
        let mut command = tokio::process::Command::new(binary);
        command
            .args(args)
            .env("III_TELEMETRY_ENABLED", "false")
            .env_remove(super::guard::ENV)
            .env_remove(crate::process::REAPER_ENV)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(debug_assertions)]
        command.env_remove("III_TEST_ENGINE_UPDATE_CRASH");
        if selftest {
            command.env(SELFTEST_ENV, "1");
        }
        command.output()
    };
    let failed = |what: &str| ComposeError::EngineUpdateFailed {
        reason: format!("the downloaded iii {target} {what}"),
    };

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run(&["--version".to_string()], false),
    )
    .await
    .map_err(|_| failed("did not answer --version within 10s"))?
    .map_err(|error| failed(&format!("does not run here: {error}")))?;
    let says = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || says != target {
        return Err(ComposeError::EngineUpdateFailed {
            reason: format!(
                "the downloaded iii says it is '{says}', not {target} ({})",
                output.status
            ),
        });
    }

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run(argv.get(1..).unwrap_or_default(), true),
    )
    .await
    .map_err(|_| failed("did not finish its self-test within 30s"))?
    .map_err(|error| failed(&format!("does not run here: {error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || !stdout.contains(SELFTEST_OK) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("nothing");
        return Err(failed(&format!(
            "failed its self-test on this project ({}): {said}",
            output.status
        )));
    }
    Ok(())
}

/// The file descriptor `fd` writes to, when it is a regular file: a daemon started again writes
/// there too.
fn output_file(fd: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let target = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
        std::fs::metadata(&target)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|_| target)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = fd;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source whose download reports a first byte and then never ends.
    struct Stalled(tokio::sync::Notify);

    impl release::ReleaseSource for Stalled {
        fn release<'a>(
            &'a self,
            _: Option<&'a str>,
        ) -> release::ReleaseFuture<'a, release::EngineRelease> {
            unreachable!("only downloads")
        }

        fn download<'a>(
            &'a self,
            _: &'a ReleaseArchive,
            progress: &'a mut (dyn FnMut(u64, Option<u64>) + Send),
        ) -> release::ReleaseFuture<'a, Vec<u8>> {
            Box::pin(async move {
                progress(1, Some(2));
                self.0.notify_one();
                std::future::pending().await
            })
        }

        fn extract(&self, _: &[u8]) -> std::result::Result<Vec<u8>, release::ReleaseError> {
            unreachable!("only downloads")
        }
    }

    #[tokio::test]
    async fn a_cancelled_update_drops_its_download_at_once() {
        let client = iii_sdk::IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = crate::operation::OperationManager::new(&client)
            .create(1)
            .await;
        let source = Stalled(tokio::sync::Notify::new());
        let archive = ReleaseArchive {
            name: "iii.tar.gz".to_string(),
            url: String::new(),
            sha256: String::new(),
        };
        let cancel = async {
            source.0.notified().await;
            operation.cancel();
        };
        let (downloaded, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(download(&operation, &source, &archive), cancel)
        })
        .await
        .expect("the download went on after the cancellation");
        assert!(matches!(
            downloaded,
            Err(ComposeError::OperationCancelled { .. })
        ));
        client.shutdown_async().await;
    }

    #[test]
    fn saving_again_copies_before_it_removes_the_earlier_backup() {
        let state = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        std::fs::create_dir_all(&paths.backup).unwrap();
        // The engine runs from an earlier update's saved copy, the only good binary left.
        std::fs::write(paths.old_binary(), b"old binary").unwrap();
        std::fs::write(paths.old_compose(), b"stale").unwrap();
        let owner = project.path().join("worker-compose.yaml");
        std::fs::write(&owner, b"compose").unwrap();
        let lock = project.path().join("worker-compose.lock");

        let existed = save(&paths.old_binary(), &owner, &paths, &lock).unwrap();
        assert!(!existed);
        assert_eq!(std::fs::read(paths.old_binary()).unwrap(), b"old binary");
        assert_eq!(std::fs::read(paths.old_compose()).unwrap(), b"compose");
        assert!(!paths.old_lock().exists());
        assert!(!paths.backup.with_extension("saving").exists());

        // A copy that fails leaves the earlier backup as it was.
        let gone = project.path().join("gone");
        assert!(save(&gone, &owner, &paths, &lock).is_err());
        assert_eq!(std::fs::read(paths.old_binary()).unwrap(), b"old binary");
    }

    fn row(key: &str, version: Option<&str>, status: WorkerStatus) -> WorkerCheck {
        WorkerCheck {
            key: key.into(),
            name: key.into(),
            version: version.map(str::to_string),
            requested: Some("latest".into()),
            status,
            target_version: None,
            message: None,
        }
    }

    #[test]
    fn an_empty_list_moves_no_worker_and_no_list_moves_every_update() {
        let rows = [
            row("kanban", Some("0.2.0"), WorkerStatus::Update),
            row("state", Some("1.4.0"), WorkerStatus::Compatible),
            row("queue", Some("0.5.0"), WorkerStatus::Update),
        ];
        assert_eq!(
            moved_workers(None, &rows, "0.28.1").unwrap(),
            ["kanban", "queue"]
        );
        // The engine alone.
        assert!(
            moved_workers(Some(Vec::new()), &rows, "0.28.1")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            moved_workers(Some(vec!["queue".to_string()]), &rows, "0.28.1").unwrap(),
            ["queue"]
        );
    }

    #[test]
    fn a_named_worker_is_still_moved_only_forward_and_only_when_it_is_known() {
        let rows = [
            row("kanban", Some("0.2.0"), WorkerStatus::Update),
            row("state", Some("1.4.0"), WorkerStatus::Compatible),
            WorkerCheck {
                message: Some("No db version within latest runs on iii 0.28.1".into()),
                ..row("db", Some("0.3.0"), WorkerStatus::Incompatible)
            },
            row("api", Some("local"), WorkerStatus::Unknown),
        ];
        let named = |specs: &[&str]| {
            named_workers(
                specs.iter().map(|spec| spec.to_string()).collect(),
                &rows,
                "0.28.1",
            )
        };
        assert_eq!(
            named(&["kanban", "kanban@0.3.0", "state@1.4.0", "state"]).unwrap(),
            ["kanban", "kanban@0.3.0", "state@1.4.0", "state"]
        );

        let refused = named(&["kanban@0.1.9", "db", "api", "queue", "state"]).unwrap_err();
        assert_eq!(refused.code(), "INVALID_WORKER_SPEC");
        let ComposeError::EngineUpdateWorkersRefused {
            refused: named_ones,
        } = &refused
        else {
            panic!("{refused:?}");
        };
        assert_eq!(
            named_ones,
            &[
                "kanban@0.1.9 (kanban is locked at 0.2.0; 0.1.9 would move it back)",
                "db (No db version within latest runs on iii 0.28.1)",
                "api (whether it runs on iii 0.28.1 is not known: the registry could not say)",
                "queue (no worker queue is declared)",
            ]
        );
        let message = refused.to_string();
        assert!(
            message.starts_with("the engine update does not move these workers: kanban@0.1.9")
                && message.ends_with("to move one back, use compose::update"),
            "{message}"
        );
    }

    #[test]
    fn a_staged_move_backwards_is_refused() {
        let changed = BTreeMap::from([
            (
                "kanban".to_string(),
                (Some("0.2.0".to_string()), "0.1.0".to_string()),
            ),
            (
                "state".to_string(),
                (Some("1.4.0".to_string()), "1.5.0".to_string()),
            ),
            ("queue".to_string(), (None, "0.1.0".to_string())),
        ]);
        assert_eq!(
            backward_moves(&changed),
            ["kanban (0.1.0 would move it back from 0.2.0)"]
        );
    }

    #[test]
    fn the_workers_left_out_of_the_verification_say_why() {
        let before = BTreeMap::from([
            ("api".to_string(), "ready".to_string()),
            ("cron".to_string(), "stopped".to_string()),
            ("db".to_string(), "failed".to_string()),
            ("legacy".to_string(), "ready".to_string()),
            ("old".to_string(), "stopped".to_string()),
        ]);
        let incompatible = BTreeMap::from([
            (
                "legacy".to_string(),
                (
                    Some("1.0.0".to_string()),
                    "no version runs on iii 0.28.1".to_string(),
                ),
            ),
            (
                "old".to_string(),
                (None, "no version runs on iii 0.28.1".to_string()),
            ),
        ]);
        let excluded = super::excluded(&before, &["api".to_string()], &incompatible);
        let shown = serde_json::to_value(&excluded).unwrap();
        assert_eq!(
            shown,
            serde_json::json!([
                {"key": "cron", "reason": "not-ready", "detail": "cron was stopped before the update"},
                {"key": "db", "reason": "not-ready", "detail": "db was failed before the update"},
                {
                    "key": "legacy",
                    "reason": "incompatible",
                    "detail": "legacy stays as it is: no version runs on iii 0.28.1",
                },
                // Incompatible whatever its state.
                {
                    "key": "old",
                    "reason": "incompatible",
                    "detail": "old stays as it is: no version runs on iii 0.28.1",
                },
            ])
        );
    }
}
