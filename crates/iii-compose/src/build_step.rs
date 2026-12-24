// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `scripts.build` (spec 4.1): whether a container builds before it runs (its first build, or a
//! package change, spec 5.2 and 5.3), the warnings of a build that is out of date (5.5), and one
//! run of the command, for a start or for `compose::build` (7.4).

use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    sync::watch,
};

use crate::build_record as record;
use crate::{
    build_record::{BuildRecord, BuildSource, Change, SCHEMA},
    config::{Container, WorkerSource},
    error::{ComposeError, Result},
    logs::{LogSink, LogStream},
    manifest::StartSpec,
    sandbox::is_sandbox_build,
    shutdown::ShutdownSignal,
    spawn::{SpawnCtx, spawn_plan},
};

/// How many of the build's last output lines a failure carries (spec 4.1).
const TAIL_LINES: usize = 20;
/// What every build line starts with in the container's logs.
pub(crate) const BUILD_LOG_PREFIX: &str = "[build] ";
/// What a VM build gets beyond `build_timeout`, so `sandbox::build`, which enforces it through its
/// `timeout_ms`, reports its own `TIMED_OUT` first.
const VM_TIMEOUT_SLACK: Duration = Duration::from_secs(30);
/// How long the output of a build that ended may take to drain: a process it left behind can hold
/// the pipes open.
const DRAIN: Duration = Duration::from_secs(2);
/// The grace of a build that is stopped.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long [`stop`] waits for a stopped build to end.
const STOP_WAIT: Duration = Duration::from_secs(30);

/// The builds running in this process, by build directory: what stops one, and what says it
/// ended. A container's VM cannot be destroyed while its build runs (S509), so `remove` stops it
/// first, through [`stop`].
type Running = BTreeMap<PathBuf, (watch::Sender<bool>, watch::Receiver<bool>)>;

fn running() -> &'static Mutex<Running> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    RUNNING.get_or_init(Mutex::default)
}

/// A build's entry in [`running`], dropped with the build: it says the build ended.
struct Registered {
    dir: PathBuf,
    ended: watch::Sender<bool>,
}

impl Registered {
    /// Registers the build of `dir`; the receiver turns `true` when [`stop`] asks it to stop.
    fn new(dir: &Path) -> (Self, watch::Receiver<bool>) {
        let (stop, stopped) = watch::channel(false);
        let (ended, ends) = watch::channel(false);
        running()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dir.to_path_buf(), (stop, ends));
        (
            Self {
                dir: dir.to_path_buf(),
                ended,
            },
            stopped,
        )
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut running = running()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if running
            .get(&self.dir)
            .is_some_and(|(_, ends)| ends.same_channel(&self.ended.subscribe()))
        {
            running.remove(&self.dir);
        }
        self.ended.send_replace(true);
    }
}

/// What this process knows of one `.iii/build/<container>`.
#[derive(Default)]
struct Entry {
    /// Who decides on and runs its build now: see [`Slot`].
    slot: Arc<tokio::sync::Mutex<()>>,
    /// Removes of the container under way ([`Stopping`]): a taker of the slot builds nothing.
    stopping: usize,
    /// Rebuilt by an add or update, and not yet run: its container still runs its previous
    /// build (spec 5.3). Cleared when the container next starts.
    unrestarted: bool,
}

/// The [`Entry`] of every build directory this process met.
fn entries() -> &'static Mutex<BTreeMap<PathBuf, Entry>> {
    static ENTRIES: OnceLock<Mutex<BTreeMap<PathBuf, Entry>>> = OnceLock::new();
    ENTRIES.get_or_init(Mutex::default)
}

fn with_entry<T>(dir: &Path, f: impl FnOnce(&mut Entry) -> T) -> T {
    f(entries()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(dir.to_path_buf())
        .or_default())
}

/// The right to decide whether container `key` builds, and to run that build. A start, a rebuild
/// and `compose::build` each hold it from [`due`] to the end of the build, so one `.iii/build/<c>`
/// never has two builds at once: the second would write over the first, or meet S509.
pub(crate) struct Slot {
    dir: PathBuf,
    _held: tokio::sync::OwnedMutexGuard<()>,
}

impl Slot {
    /// Whether the container is being removed: its taker then builds nothing, and gives up with
    /// [`Outcome::stopped`].
    pub(crate) fn stopping(&self) -> bool {
        with_entry(&self.dir, |entry| entry.stopping > 0)
    }

    /// The container starts on the build this slot leaves: a rebuild it had not run is now its
    /// own.
    pub(crate) fn starting(&self) {
        with_entry(&self.dir, |entry| entry.unrestarted = false);
    }
}

/// Takes the build slot of container `key`, waiting while a start, rebuild or build holds it.
/// Callers race the wait with their cancel: dropping it gives nothing up.
pub(crate) async fn slot(compose_file: &Path, key: &str) -> Slot {
    let dir = build_dir(compose_file, key);
    let lock = with_entry(&dir, |entry| Arc::clone(&entry.slot));
    Slot {
        dir,
        _held: lock.lock_owned().await,
    }
}

/// Records that an add or update rebuilt container `key` while it runs its previous build: a
/// retried add or update restarts it ([`rebuilt_unrestarted`]) until it starts again.
pub(crate) fn mark_rebuilt(compose_file: &Path, key: &str) {
    with_entry(&build_dir(compose_file, key), |entry| {
        entry.unrestarted = true
    });
}

/// Whether an add or update rebuilt container `key`, and it has not started since. A build made
/// by `compose::build` or `iii call sandbox::build` is never this: its restart is the user's.
pub(crate) fn rebuilt_unrestarted(compose_file: &Path, key: &str) -> bool {
    with_entry(&build_dir(compose_file, key), |entry| entry.unrestarted)
}

/// A remove of one container under way, from [`stop`]: while it lives, whoever takes the
/// container's build slot builds nothing. Dropped when the remove ends.
#[must_use = "the container counts as being removed only while this lives"]
pub(crate) struct Stopping {
    dir: PathBuf,
}

impl Drop for Stopping {
    fn drop(&mut self) {
        with_entry(&self.dir, |entry| {
            entry.stopping = entry.stopping.saturating_sub(1);
        });
    }
}

/// Marks container `key` as being removed, then stops the build of it running in this process, if
/// one is, and waits for it to end: its process stops, so `iii call sandbox::build` closes its channel
/// and the adapter aborts the build (spec 6.2). The build fails with `BUILD_STOPPED`, and so does
/// any start, rebuild or build that takes the slot while the mark lives: one waiting for it, or
/// one that had it but had not started its build yet.
pub(crate) async fn stop(compose_file: &Path, key: &str) -> Stopping {
    let dir = build_dir(compose_file, key);
    with_entry(&dir, |entry| entry.stopping += 1);
    let running = running()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&dir)
        .cloned();
    if let Some((stop, mut ends)) = running {
        stop.send_replace(true);
        let _ = tokio::time::timeout(STOP_WAIT, ends.wait_for(|ended| *ended)).await;
    }
    Stopping { dir }
}

/// The compose file's directory, as `III_COMPOSE_DIR` names it: [`build_record::compose_dir`] of
/// the canonical file.
///
/// [`build_record::compose_dir`]: crate::build_record::compose_dir
fn compose_dir(compose_file: &Path) -> PathBuf {
    let file = crate::spawn::canonical_compose_file(compose_file);
    crate::build_record::compose_dir(&file).to_path_buf()
}

/// `.iii/build/<container>` beside the compose file.
pub(crate) fn build_dir(compose_file: &Path, key: &str) -> PathBuf {
    crate::build_record::build_dir(&compose_dir(compose_file), key)
}

/// What container `key` is built from: its `path://` directory, or its `.iii/workers/<container>/`.
pub(crate) fn worker_dir(compose_file: &Path, key: &str, container: &Container) -> PathBuf {
    container.worker_dir().map_or_else(
        || crate::build_record::package_dir(&compose_dir(compose_file), key),
        Path::to_path_buf,
    )
}

/// Why a container builds before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reason {
    /// It has no `build.json` yet (spec 5.2).
    First,
    /// Its package is not the one `build.json` was made from (spec 5.3).
    PackageChanged { old: String, new: String },
    /// `build.json` records a build of the other kind than `scripts.build` makes (spec 5.2): a
    /// host build where it is now `iii call sandbox::build` (`to_vm`), or an image where it is now a
    /// host command.
    ModeChanged { to_vm: bool },
}

impl Reason {
    /// The line logged before the build (spec 10).
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::First => "no build yet; running scripts.build".to_string(),
            Self::PackageChanged { old, new } => {
                format!("package changed ({old} -> {new}); rebuilding")
            }
            Self::ModeChanged { to_vm: true } => {
                "its build is a host build, and scripts.build now builds a VM image; rebuilding"
                    .to_string()
            }
            Self::ModeChanged { to_vm: false } => {
                "its build is a VM image, and scripts.build now runs on the host; rebuilding"
                    .to_string()
            }
        }
    }
}

/// A build's source as its log lines name it: `name@version`, or the `path://` directory.
fn describe_source(source: &BuildSource) -> String {
    match source {
        BuildSource::Package { name, version, .. } => format!("{name}@{version}"),
        BuildSource::Path { dir } => dir.clone(),
    }
}

/// `BUILD_INPUT_CHANGED`'s message when container `key`'s source, read again (`now`) as its build
/// ends, is not `before`, the one read as it began (spec 5.4); `None` when it is the same. A
/// package no longer installed counts as changed: the first read found it, so its directory is
/// being replaced (`materialize_project` takes its entry out of `.packages.json` meanwhile).
pub(crate) fn input_changed(
    key: &str,
    before: &BuildSource,
    now: Result<BuildSource>,
) -> Result<Option<String>> {
    let now = match now {
        Ok(now) if now == *before => return Ok(None),
        Ok(now) => describe_source(&now),
        Err(ComposeError::PackageNotInstalled { .. }) => "none, being replaced".to_string(),
        Err(error) => return Err(error),
    };
    Ok(Some(format!(
        "the source of {key} changed while it built ({} -> {now}), so the build is not \
         recorded; build it again",
        describe_source(before)
    )))
}

/// Spec 5.2, 5.3 and 5.5 before container `key` runs: `Some` when it builds first, because it has
/// a non-empty `scripts.build` and no `build.json` yet, or one of the other kind (an image for a
/// host command, or a host build for `iii call sandbox::build`), or its package changed. Logs the other
/// differences, once per start, and lets it run on its current build. The check only informs: one
/// that fails is logged and the container runs.
pub(crate) async fn due(compose_file: &Path, key: &str, container: &Container) -> Option<Reason> {
    assess(compose_file, key, container, true).await
}

/// Whether running container `key`'s build was made from another package than the one locked
/// now: a rebuild for a new package left undone, which a retried add or update finishes. Logs
/// nothing.
pub(crate) async fn package_changed(compose_file: &Path, key: &str, container: &Container) -> bool {
    let Some(command) = container.scripts.build_command() else {
        return false;
    };
    let vm = is_sandbox_build(command);
    let dir = build_dir(compose_file, key);
    let file = crate::spawn::canonical_compose_file(compose_file);
    let key = key.to_string();
    // Keep record/source errors informational, as in `due`, without hashing dependencies.
    matches!(
        tokio::task::spawn_blocking(move || -> Result<bool> {
            let Some(record) = record::read(&dir)? else {
                return Ok(false);
            };
            if record.image.is_some() != vm {
                return Ok(false);
            }
            Ok(record.source != record::source(&file, &key)?)
        })
        .await,
        Ok(Ok(true))
    )
}

/// [`due`], saying what it finds only when `log` is set.
async fn assess(
    compose_file: &Path,
    key: &str,
    container: &Container,
    log: bool,
) -> Option<Reason> {
    let vm = is_sandbox_build(container.scripts.build_command()?);
    let dir = build_dir(compose_file, key);
    if !dir.join("build.json").is_file() {
        return Some(Reason::First);
    }
    let (file, owned_key, worker) = (
        crate::spawn::canonical_compose_file(compose_file),
        key.to_string(),
        worker_dir(compose_file, key, container),
    );
    /// What `build.json` says against the container's current inputs.
    enum Recorded {
        Missing,
        /// A build of the other kind: told apart by its image alone, so a new command text of
        /// the same kind is not a change (spec 5.5).
        OtherKind,
        Changes(Vec<Change>),
    }
    // Use the same parsed plan value passed to the build child, never its overridden env.
    let base_image = container.base_image.clone();
    // Blocking: the dependency files are hashed, and a lock file can be large.
    let checked = tokio::task::spawn_blocking(move || -> Result<Recorded> {
        let Some(record) = record::read(&dir)? else {
            return Ok(Recorded::Missing);
        };
        if record.image.is_some() != vm {
            return Ok(Recorded::OtherKind);
        }
        record::changes(&record, &file, &owned_key, &worker, base_image.as_deref())
            .map(Recorded::Changes)
    })
    .await;
    let changes = match checked {
        Ok(Ok(Recorded::Changes(changes))) => changes,
        Ok(Ok(Recorded::OtherKind)) => return Some(Reason::ModeChanged { to_vm: vm }),
        Ok(Ok(Recorded::Missing)) => return Some(Reason::First),
        Ok(Err(_)) | Err(_) if !log => return None,
        Ok(Err(error)) => {
            stale_check_failed(key, &error.to_string());
            return None;
        }
        // A panic is a bug, not a build that cannot be read: said apart, so it is not taken for
        // one.
        Err(error) => {
            crate::report::daemon_line(
                &format!(
                    "{key}: the check whether its build is up to date panicked (a bug): {error}"
                ),
                true,
            );
            return None;
        }
    };
    if let Some(Change::Source { old, new }) = changes
        .iter()
        .find(|change| matches!(change, Change::Source { .. }))
    {
        return Some(Reason::PackageChanged {
            old: describe_source(old),
            new: describe_source(new),
        });
    }
    for change in changes {
        let line = match change {
            Change::Dependencies(files) => format!(
                "{key}: dependencies changed since the last build ({}); run `iii call compose::build \
                 worker={key}`",
                files.join(", ")
            ),
            Change::BaseImage { old, new } => format!(
                "{key}: base image changed since the last build ({} -> {}); run `iii call \
                 compose::build worker={key}`",
                old.as_deref().unwrap_or("the adapter's default"),
                new.as_deref().unwrap_or("the adapter's default")
            ),
            Change::Source { .. } => continue,
        };
        if log {
            crate::report::daemon_line(&line, true);
        }
    }
    None
}

fn stale_check_failed(key: &str, error: &str) {
    crate::report::daemon_line(
        &format!("{key}: could not check whether its build is up to date: {error}"),
        true,
    );
}

/// How one run of `scripts.build` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Exited 0; `build_id` is the image's, for a VM build whose `build.json` names one.
    Built { build_id: Option<String> },
    /// The `code` and `message` of spec 4.1.
    Failed { code: String, message: String },
    /// Stopped by `cancel`.
    Cancelled,
}

impl Outcome {
    /// The start failure of container `key`: `BUILD_FAILED` with the build's own code.
    /// A build stopped, or given up, because its container is being removed.
    pub(crate) fn stopped() -> Self {
        Self::Failed {
            code: "BUILD_STOPPED".to_string(),
            message: "stopped: the container is being removed".to_string(),
        }
    }

    pub(crate) fn into_error(self, key: &str) -> Option<ComposeError> {
        match self {
            Self::Failed { code, message } => Some(ComposeError::BuildFailed {
                container: key.to_string(),
                code,
                message,
            }),
            Self::Built { .. } | Self::Cancelled => None,
        }
    }
}

/// The end of a build process.
enum End {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
    /// By [`stop`].
    Stopped,
}

/// Runs `container`'s `scripts.build` once (spec 4.1), as `sh -c` with what `spawn` gives its
/// `scripts.run`: environment and working directory. Its output goes into the container's logs,
/// each line prefixed with `[build] `. `scripts.build_timeout` bounds it, outside
/// `startup_timeout`, and `cancel` stops it. Once it exits 0, `build.json` records it; a VM build,
/// `iii call sandbox::build`, with the image `image.id` names and `adapter`, the adapter it went
/// through.
pub(crate) async fn run(
    spawn: &SpawnCtx<'_>,
    container: &Container,
    logs: &LogSink,
    cancel: Option<&ShutdownSignal>,
    adapter: Option<&VmAdapter>,
) -> Outcome {
    let Some(command) = container.scripts.build_command() else {
        return Outcome::Built { build_id: None };
    };
    let vm = is_sandbox_build(command);
    let key = spawn.container_key;
    let dir = build_dir(spawn.compose_file, key);
    // Registered before anything runs, then the remove mark read: [`stop`] marks first and then
    // looks for the build, so it either finds this one or marked the container before this read.
    let (_registered, mut stopped) = Registered::new(&dir);
    if *stopped.borrow() || with_entry(&dir, |entry| entry.stopping > 0) {
        return Outcome::stopped();
    }
    if let Err(error) = prepare_build_dir(spawn.compose_file, &dir) {
        return Outcome::Failed {
            code: error.code().to_string(),
            message: error.to_string(),
        };
    }
    // A build is recorded with the source it was built from, read before it runs and again after
    // (spec 5.4).
    let before = match host_source(spawn.compose_file, key).await {
        Ok(source) => source,
        Err(error) => {
            return Outcome::Failed {
                code: error.code().to_string(),
                message: format!("the build could not be recorded, so it did not run: {error}"),
            };
        }
    };
    // The script runs where the plan says, so the source it records must be the plan's. A plan
    // is the declaration the project holds, which takes an edit of the file on only once `up`
    // applies it: until then, a changed source is not built.
    if !planned_source(container, &before) {
        return Outcome::Failed {
            code: crate::vm_call::BUILD_INPUT_CHANGED.to_string(),
            message: format!(
                "the source of {key} in the file ({}) is not the one the project holds, so it \
                 did not run; apply the file with compose::up, which builds it, or build again \
                 once it is applied",
                describe_source(&before)
            ),
        };
    }
    let proved = match (vm, &before) {
        (true, BuildSource::Path { .. }) => {
            proved_source(worker_dir(spawn.compose_file, key, container)).await
        }
        _ => None,
    };
    let start = StartSpec::Shell(command.to_string());
    let plan = spawn_plan(&SpawnCtx {
        start: &start,
        ..spawn.clone()
    });
    let Some(process) = plan.command() else {
        return Outcome::Failed {
            code: "SPAWN_FAILED".to_string(),
            message: "scripts.build has no program to run".to_string(),
        };
    };
    let (child, output) = match crate::process::spawn_supervised_piped(process) {
        Ok(spawned) => spawned,
        Err(error) => {
            return Outcome::Failed {
                code: "SPAWN_FAILED".to_string(),
                message: error.to_string(),
            };
        }
    };
    let tail = Arc::new(Mutex::new(Tail::default()));
    let mut readers = Vec::new();
    if let Some(stdout) = output.stdout {
        readers.push(tokio::spawn(capture(
            stdout,
            LogStream::Stdout,
            logs.clone(),
            tail.clone(),
        )));
    }
    if let Some(stderr) = output.stderr {
        readers.push(tokio::spawn(capture(
            stderr,
            LogStream::Stderr,
            logs.clone(),
            tail.clone(),
        )));
    }

    let budget =
        container.scripts.build_timeout + if vm { VM_TIMEOUT_SLACK } else { Duration::ZERO };
    let waited = async {
        tokio::select! {
            waited = tokio::time::timeout(budget, child.wait()) => match waited {
                Ok(status) => End::Exited(status),
                Err(_) => End::TimedOut,
            },
            _ = stopped.wait_for(|stopped| *stopped) => End::Stopped,
        }
    };
    let end = match cancel {
        Some(signal) => signal.run(waited).await.unwrap_or(End::Cancelled),
        None => waited.await,
    };
    if !matches!(end, End::Exited(_)) {
        // Stopping `iii call sandbox::build` closes its streams, which aborts the build.
        child.stop(STOP_GRACE).await;
    }
    // A process the build left behind can hold a pipe open: its reader is stopped, so no line
    // lands in the logs once the build is reported.
    for mut reader in readers {
        if tokio::time::timeout(DRAIN, &mut reader).await.is_err() {
            reader.abort();
            let _ = reader.await;
        }
    }
    let tail = std::mem::take(
        &mut *tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let lines: Vec<String> = tail.lines.into_iter().collect();

    match end {
        End::Cancelled => Outcome::Cancelled,
        End::Stopped => Outcome::stopped(),
        End::TimedOut => Outcome::Failed {
            code: "TIMED_OUT".to_string(),
            message: lines.join("\n"),
        },
        End::Exited(status) if status.success() => {
            let worker = worker_dir(spawn.compose_file, key, container);
            let image = if vm {
                match vm_image(&dir, &worker, container, adapter).await {
                    Ok(image) => Some(image),
                    Err(error) => {
                        return Outcome::Failed {
                            code: error.code().to_string(),
                            message: format!("the build ran, but its image is not there: {error}"),
                        };
                    }
                }
            } else {
                None
            };
            let build_id = image.as_ref().map(|image| image.build_id.clone());
            match record_build(
                spawn.compose_file,
                key,
                command,
                &worker,
                &dir,
                before,
                image,
            )
            .await
            {
                Ok(None) => {
                    if let (Some(source), Some(build_id)) = (proved, build_id.clone())
                        && let Err(error) = image_built(worker, source, build_id).await
                    {
                        let line = format!("{key}: no function of it can be proven: {error}");
                        crate::report::daemon_line(&line, true);
                    }
                    Outcome::Built { build_id }
                }
                Ok(Some(message)) => Outcome::Failed {
                    code: crate::vm_call::BUILD_INPUT_CHANGED.to_string(),
                    message,
                },
                Err(error) => Outcome::Failed {
                    code: error.code().to_string(),
                    message: format!("the build ran, but build.json could not be written: {error}"),
                },
            }
        }
        // `iii call` names a failed call on its `Error:` line, whichever stream it went to: stderr's
        // is asked first, as the other stream's reader may still have queued output.
        End::Exited(status) => match [tail.last_stderr, tail.last_stdout]
            .iter()
            .flatten()
            .find_map(|line| cli_failure(line))
            .filter(|_| vm)
        {
            Some((code, message)) => Outcome::Failed { code, message },
            None => Outcome::Failed {
                code: format!("EXIT_{}", exit_number(status)),
                message: lines.join("\n"),
            },
        },
    }
}

/// Runs `scripts.build` of container `key` once on the host, for `iii build`: as `sh -c` with the
/// container's environment, in its working directory, its output on this terminal, inside
/// `scripts.build_timeout`. A container with no build is left alone. No engine runs during
/// `iii build`, so the build gets no `III_URL` or `III_NAMESPACE`. The build is its own process
/// group: a timeout stops what the shell started too.
pub async fn run_host_build(file: &crate::ComposeFile, key: &str) -> Result<()> {
    let container = &file.containers[key];
    let Some(command) = container.scripts.build_command() else {
        return Ok(());
    };
    let failed = |code: &str, message: String| ComposeError::BuildFailed {
        container: key.to_string(),
        code: code.to_string(),
        message,
    };
    let working_dir = container
        .working_dir
        .clone()
        .or_else(|| container.worker_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| file.base_dir.clone());
    let user_env = container.resolve_user_env(key)?;
    let start = StartSpec::Shell(command.to_string());
    let plan = spawn_plan(&SpawnCtx {
        engine_url: "",
        namespace: "default",
        compose_namespace: "default",
        compose_file: &file.path,
        container_key: key,
        start: &start,
        config_name: None,
        working_dir: &working_dir,
        user_env: &user_env,
    });
    let mut process = plan
        .command()
        .ok_or_else(|| failed("SPAWN_FAILED", "scripts.build has no program to run".into()))?;
    process.env_remove("III_URL").env_remove("III_NAMESPACE");
    let child = crate::process::spawn_supervised(process)
        .map_err(|error| failed("SPAWN_FAILED", error.to_string()))?;
    match tokio::time::timeout(container.scripts.build_timeout, child.wait()).await {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(failed(
            &format!("EXIT_{}", exit_number(status)),
            "the command failed; its output is above".into(),
        )),
        Err(_) => {
            child.stop(STOP_GRACE).await;
            Err(failed(
                "TIMED_OUT",
                "it ran past scripts.build_timeout".into(),
            ))
        }
    }
}

/// `dir`, the container's `.iii/build/<container>/`, and the `.gitignore` of `.iii/build/`, as
/// `build_record::write` and `materialize_project` make theirs, so the project's own
/// `.gitignore` needs no edit (spec 3.2).
fn prepare_build_dir(compose_file: &Path, dir: &Path) -> Result<()> {
    let builds = crate::build_record::builds_root(&compose_dir(compose_file));
    crate::build_record::ignore_all(&builds)?;
    std::fs::create_dir_all(dir).map_err(|source| ComposeError::Io {
        path: dir.to_path_buf(),
        source,
    })
}

/// The exit code a failure is named after: the code, or 128 plus the signal that ended it.
fn exit_number(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(-1)
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}

/// The `code` and `message` of the `Error:` line `iii call` prints for a failed
/// `sandbox::build`.
fn cli_failure(line: &str) -> Option<(String, String)> {
    crate::vm_call::call_failure(line)
}

/// What a build's output leaves for its failure: its last [`TAIL_LINES`], and the last line of each
/// stream.
#[derive(Default)]
struct Tail {
    lines: VecDeque<String>,
    last_stdout: Option<String>,
    last_stderr: Option<String>,
}

/// Writes each line of `reader` into `logs` with [`PREFIX`], keeping it in `tail`.
async fn capture(
    reader: impl AsyncRead + Unpin,
    stream: LogStream,
    logs: LogSink,
    tail: Arc<Mutex<Tail>>,
) {
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buffer)
            .trim_end_matches(['\n', '\r'])
            .to_string();
        logs.write_line(stream, &format!("{BUILD_LOG_PREFIX}{line}"))
            .await;
        let mut tail = tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tail.lines.len() == TAIL_LINES {
            tail.lines.pop_front();
        }
        tail.lines.push_back(line.clone());
        match stream {
            LogStream::Stdout => tail.last_stdout = Some(line),
            LogStream::Stderr => tail.last_stderr = Some(line),
        }
    }
}

/// iii fx: [`crate::fx::prove::proved_source`] of a worker's folder.
async fn proved_source(worker: PathBuf) -> Option<iii_sandbox_contract::ContentDigest> {
    let source = move || crate::fx::prove::proved_source(&worker);
    tokio::task::spawn_blocking(source).await.ok().flatten()
}

/// iii fx: [`crate::fx::prove::image_built`]. A build never fails for it.
async fn image_built(
    worker: PathBuf,
    source: iii_sandbox_contract::ContentDigest,
    build_id: String,
) -> std::result::Result<(), String> {
    let built = move || crate::fx::prove::image_built(&worker, &source, &build_id);
    match tokio::task::spawn_blocking(built).await {
        Ok(built) => built.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Container `key`'s source, as its `build.json` records it.
async fn host_source(compose_file: &Path, key: &str) -> Result<BuildSource> {
    let (file, key) = (
        crate::spawn::canonical_compose_file(compose_file),
        key.to_string(),
    );
    tokio::task::spawn_blocking(move || record::source(&file, &key))
        .await
        .map_err(|error| ComposeError::Io {
            path: compose_file.to_path_buf(),
            source: std::io::Error::other(error.to_string()),
        })?
}

/// Whether `source`, the container's current one, is the one its plan `container` builds from:
/// the same `path://` directory, or a package, whose copy in `.iii/workers/` is where it builds.
fn planned_source(container: &Container, source: &BuildSource) -> bool {
    match (&container.worker, source) {
        (WorkerSource::Path { declared, .. }, BuildSource::Path { dir }) => {
            declared.strip_prefix("path://") == Some(dir.as_str())
        }
        (WorkerSource::Package { .. }, BuildSource::Package { .. }) => true,
        _ => false,
    }
}

/// The adapter a VM build went through, as `build.json` records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmAdapter {
    pub name: String,
    /// Empty when the adapter did not say.
    pub version: String,
    pub contract: (u32, u32),
}

/// The image a VM build left in `dir`: its `build_id` from `image.id`, which the adapter writes
/// last, and the base image the build was asked for, the container's or its manifest's. Which
/// image the adapter resolved is in the build's answer, which Compose does not read: `reference`
/// is the one asked for, and `digest` is unknown.
async fn vm_image(
    dir: &Path,
    worker_dir: &Path,
    container: &Container,
    adapter: Option<&VmAdapter>,
) -> Result<record::BuildImage> {
    let (id, worker_dir, base_image) = (
        dir.join("image.id"),
        worker_dir.to_path_buf(),
        container.base_image.clone(),
    );
    let (build_id, declared) = tokio::task::spawn_blocking(move || -> Result<_> {
        let build_id = std::fs::read_to_string(&id)
            .map_err(|source| ComposeError::Io {
                path: id.clone(),
                source,
            })?
            .trim()
            .to_string();
        let declared = match base_image {
            Some(image) => Some(image),
            None => record::declared_base_image(&worker_dir)?,
        };
        Ok((build_id, declared))
    })
    .await
    .map_err(|error| ComposeError::Io {
        path: dir.join("image.id"),
        source: std::io::Error::other(error.to_string()),
    })??;
    let adapter = adapter.cloned().unwrap_or(VmAdapter {
        name: iii_sandbox_contract::DEFAULT_ADAPTER.to_string(),
        version: String::new(),
        contract: (
            iii_sandbox_contract::CONTRACT_MAJOR,
            iii_sandbox_contract::CONTRACT_MINOR,
        ),
    });
    Ok(record::BuildImage {
        file: "image.erofs".to_string(),
        build_id,
        base_image: record::BuildBaseImage {
            reference: declared.clone().unwrap_or_default(),
            declared,
            digest: None,
        },
        adapter: record::BuildAdapter {
            name: adapter.name,
            version: adapter.version,
        },
        contract: record::BuildContract {
            major: adapter.contract.0,
            minor: adapter.contract.1,
        },
    })
}

/// Writes the `build.json` of a build of container `key` made from `before`: the keys of spec 5.4,
/// with `image` for a VM build. `Some` with the message of `BUILD_INPUT_CHANGED`, and nothing
/// written, when its source is no longer that.
async fn record_build(
    compose_file: &Path,
    key: &str,
    command: &str,
    worker_dir: &Path,
    dir: &Path,
    before: BuildSource,
    image: Option<record::BuildImage>,
) -> Result<Option<String>> {
    let (file, key, command, worker_dir, dir) = (
        crate::spawn::canonical_compose_file(compose_file),
        key.to_string(),
        command.to_string(),
        worker_dir.to_path_buf(),
        dir.to_path_buf(),
    );
    let at = dir.join("build.json");
    tokio::task::spawn_blocking(move || {
        if let Some(changed) = input_changed(&key, &before, record::source(&file, &key))? {
            return Ok(Some(changed));
        }
        let record = BuildRecord {
            schema: SCHEMA,
            source: before,
            container: key,
            command,
            dependency_files: record::dependency_files(&worker_dir)?,
            image,
            built_at: format!("{:.0}", jiff::Timestamp::now()),
        };
        record::write(&dir, &record).map(|()| None)
    })
    .await
    .map_err(|error| ComposeError::Io {
        path: at,
        source: std::io::Error::other(error.to_string()),
    })?
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Instant};

    use super::*;
    use crate::{
        build_record::{BuildAdapter, BuildBaseImage, BuildContract, BuildImage},
        config::ComposeFile,
        logs::{LogEntry, LogStore},
    };

    struct Project {
        dir: tempfile::TempDir,
        file: ComposeFile,
        logs: LogStore,
    }

    /// `api`, a `path://` worker declared with `fields`.
    fn project(fields: &str) -> Project {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        std::fs::write(
            dir.path().join("api/iii.worker.yaml"),
            "scripts: {start: run}\n",
        )
        .unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!("containers:\n  api: {{worker: path://./api, {fields}}}\n"),
        )
        .unwrap();
        let file = ComposeFile::load(&path).unwrap();
        let logs = LogStore::open(dir.path().join("logs")).unwrap();
        Project { dir, file, logs }
    }

    impl Project {
        async fn build(&self, path: Option<&Path>, cancel: Option<&ShutdownSignal>) -> Outcome {
            let container = &self.file.containers["api"];
            let start = StartSpec::Shell(String::new());
            let mut user_env = BTreeMap::new();
            if let Some(path) = path {
                user_env.insert(
                    "PATH".to_string(),
                    format!("{}:/usr/bin:/bin", path.display()),
                );
            }
            let working_dir = container.worker_dir().unwrap().to_path_buf();
            let spawn = SpawnCtx {
                engine_url: "ws://127.0.0.1:1",
                namespace: "shop",
                compose_namespace: "compose",
                compose_file: &self.file.path,
                container_key: "api",
                start: &start,
                config_name: None,
                working_dir: &working_dir,
                user_env: &user_env,
            };
            run(&spawn, container, &self.logs.sink("api"), cancel, None).await
        }

        async fn due(&self) -> Option<Reason> {
            due(&self.file.path, "api", &self.file.containers["api"]).await
        }

        fn record(&self) -> Option<BuildRecord> {
            record::read(&build_dir(&self.file.path, "api")).unwrap()
        }

        async fn logs(&self) -> Vec<LogEntry> {
            // The writer is a task: let it catch up.
            tokio::time::sleep(Duration::from_millis(200)).await;
            crate::logs::tests::entries(&self.logs, "api", 50).await
        }
    }

    /// Spec 5.2 and 4.1: no `build.json` yet, so it builds; the output lands in the container's
    /// logs as `[build] `; a host build records `build.json` without an image.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_first_build_runs_into_the_logs_and_records_a_host_build() {
        let project = project("scripts: {build: 'echo built; echo warned >&2', run: x}");
        assert_eq!(project.due().await, Some(Reason::First));

        assert_eq!(
            project.build(None, None).await,
            Outcome::Built { build_id: None }
        );

        let record = project.record().unwrap();
        assert_eq!(record.command, "echo built; echo warned >&2");
        assert_eq!(
            record.source,
            BuildSource::Path {
                dir: "./api".into()
            }
        );
        assert_eq!(record.image, None);
        let built_at: jiff::Timestamp = record.built_at.parse().unwrap();
        assert_eq!(record.built_at, format!("{built_at:.0}"));
        assert_eq!(project.due().await, None);
        let logs = project.logs().await;
        assert!(logs.contains(&LogEntry {
            stream: LogStream::Stdout,
            message: "[build] built".into()
        }));
        assert!(logs.contains(&LogEntry {
            stream: LogStream::Stderr,
            message: "[build] warned".into()
        }));
        assert_eq!(
            std::fs::read_to_string(project.dir.path().join(".iii/build/.gitignore")).unwrap(),
            "*\n"
        );
    }

    /// `scripts.build: ""` declares there is nothing to build: nothing runs, no `build.json`.
    #[tokio::test]
    async fn nothing_to_build_runs_nothing() {
        let project = project("scripts: {build: '', run: x}");
        assert_eq!(project.due().await, None);
        assert_eq!(
            project.build(None, None).await,
            Outcome::Built { build_id: None }
        );
        assert!(!project.dir.path().join(".iii/build").exists());
    }

    /// Spec 4.1: another command fails as `EXIT_<status>` with its last 20 lines, and the start
    /// as `BUILD_FAILED` carrying them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_build_carries_its_code_and_its_last_lines() {
        let project = project(
            "scripts: {build: 'for i in $(seq 1 25); do echo line $i; done; exit 3', run: x}",
        );

        let outcome = project.build(None, None).await;

        let expected = (6..=25)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            outcome,
            Outcome::Failed {
                code: "EXIT_3".into(),
                message: expected.clone()
            }
        );
        assert_eq!(project.record(), None);
        let error = outcome.into_error("api").unwrap();
        assert_eq!(error.code(), "BUILD_FAILED");
        let reported = crate::lifecycle::OpError::from(&error);
        let cause = reported.cause.unwrap();
        assert_eq!((cause.code.as_str(), cause.message), ("EXIT_3", expected));
    }

    /// `iii call sandbox::build` names its failure on its last line (spec 8.1), and Compose records
    /// nothing: the command writes its own `build.json`.
    // Writes an executable shell script, which needs Unix permissions.
    #[cfg(unix)]
    #[tokio::test]
    async fn iii_sandbox_build_names_its_own_failure() {
        let project =
            project("scripts: {build: iii call sandbox::build, run: iii call sandbox::start}");
        let bin = project.dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(
            bin.join("iii"),
            "#!/bin/sh\necho \"$III_BUILD_DIR\"\necho 'Error: {\"code\":\"S507\",\"message\":\"setup exited with 1\"}'\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        assert_eq!(
            project.build(Some(&bin), None).await,
            Outcome::Failed {
                code: "S507".into(),
                message: "setup exited with 1".into()
            }
        );
        assert_eq!(project.record(), None);
    }

    /// `scripts.build_timeout`, `compose::cancel` and a removal each end a build at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_build_ends_at_its_timeout_its_cancel_or_its_stop() {
        let project = project("scripts: {build: 'sleep 30', build_timeout: 1s, run: x}");
        let began = Instant::now();
        let Outcome::Failed { code, .. } = project.build(None, None).await else {
            panic!("the build ran past its timeout");
        };
        assert_eq!(code, "TIMED_OUT");
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );

        let project = self::project("scripts: {build: 'sleep 30', run: x}");
        let controller = crate::shutdown::ShutdownController::default();
        let signal = controller.signal();
        let began = Instant::now();
        let (outcome, ()) = tokio::join!(project.build(None, Some(&signal)), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            controller.cancel();
        });
        assert_eq!(outcome, Outcome::Cancelled);
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );

        let began = Instant::now();
        let (outcome, stopped) = tokio::join!(project.build(None, None), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop(&project.file.path, "api").await
        });
        drop(stopped);
        assert!(
            matches!(outcome, Outcome::Failed { ref code, .. } if code == "BUILD_STOPPED"),
            "{outcome:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        assert!(
            !running()
                .lock()
                .unwrap()
                .contains_key(&build_dir(&project.file.path, "api")),
            "a stopped build stayed registered"
        );
    }

    /// A remove that marked the container before its build registered still stops that build,
    /// which then runs nothing.
    #[tokio::test]
    async fn a_remove_marked_before_the_build_registers_stops_it_unrun() {
        let project = project("scripts: {build: 'touch built', run: x}");
        let stopping = stop(&project.file.path, "api").await;
        let outcome = project.build(None, None).await;
        drop(stopping);
        assert!(
            matches!(outcome, Outcome::Failed { ref code, .. } if code == "BUILD_STOPPED"),
            "{outcome:?}"
        );
        assert!(!project.dir.path().join("api/built").exists());
        assert!(
            !running()
                .lock()
                .unwrap()
                .contains_key(&build_dir(&project.file.path, "api")),
            "a build that never ran stayed registered"
        );
    }

    /// Spec 5.3 and 5.5: a new source rebuilds; changed dependency files or base image only
    /// warn, and the container runs on its build.
    #[tokio::test]
    async fn only_a_new_source_rebuilds() {
        // `exit 0` runs the same in `sh -c` and `cmd /C`.
        let project = project("scripts: {build: 'exit 0', run: x}");
        project.build(None, None).await;
        let dir = build_dir(&project.file.path, "api");
        let built = project.record().unwrap();

        let mut moved = built.clone();
        moved.source = BuildSource::Path {
            dir: "./old".into(),
        };
        record::write(&dir, &moved).unwrap();
        assert_eq!(
            project.due().await,
            Some(Reason::PackageChanged {
                old: "./old".into(),
                new: "./api".into()
            })
        );
        assert_eq!(
            Reason::PackageChanged {
                old: "a@1.0.0".into(),
                new: "a@1.1.0".into()
            }
            .describe(),
            "package changed (a@1.0.0 -> a@1.1.0); rebuilding"
        );

        record::write(&dir, &built).unwrap();
        std::fs::write(project.dir.path().join("api/package.json"), "{}").unwrap();
        assert_eq!(project.due().await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn package_changed_uses_only_source_and_preserves_the_build_kind_gate() {
        for (scripts, image) in [
            ("scripts: {build: 'true', run: x}", None),
            (
                "scripts: {build: iii call sandbox::build, run: iii call sandbox::start}",
                Some(image()),
            ),
        ] {
            let project = project(scripts);
            let container = &project.file.containers["api"];
            let dir = build_dir(&project.file.path, "api");
            assert!(!package_changed(&project.file.path, "api", container).await);
            let mut built = recorded("build", image);
            record::write(&dir, &built).unwrap();
            assert_eq!(project.due().await, None);
            assert!(!package_changed(&project.file.path, "api", container).await);

            built.source = BuildSource::Path {
                dir: "./old".into(),
            };
            record::write(&dir, &built).unwrap();
            assert!(matches!(
                project.due().await,
                Some(Reason::PackageChanged { .. })
            ));
            assert!(package_changed(&project.file.path, "api", container).await);

            // Metadata on a symlink loop fails even as root: any dependency hash check fails.
            let worker = project.dir.path().join("api");
            std::os::unix::fs::symlink("package.json", worker.join("package.json")).unwrap();
            assert!(record::dependency_files(&worker).is_err());
            assert!(package_changed(&project.file.path, "api", container).await);
            built.source = BuildSource::Path {
                dir: "./api".into(),
            };
            record::write(&dir, &built).unwrap();
            assert!(!package_changed(&project.file.path, "api", container).await);

            built.source = BuildSource::Path {
                dir: "./old".into(),
            };
            built.image = if built.image.is_some() {
                None
            } else {
                Some(self::image())
            };
            record::write(&dir, &built).unwrap();
            assert!(!package_changed(&project.file.path, "api", container).await);
        }
    }

    #[tokio::test]
    async fn package_changed_compares_installed_package_facts_without_resolving_a_lock() {
        use crate::registry::{ProjectPackage, ProjectPackages};

        let project = project("scripts: {build: 'true', run: x}");
        std::fs::write(
            &project.file.path,
            "containers:\n  api: {worker: package://api, version: next, scripts: {build: 'true', run: x}}\n",
        ).unwrap();
        let file = ComposeFile::load(&project.file.path).unwrap();
        let container = &file.containers["api"];
        let dir = build_dir(&file.path, "api");
        let mut built = recorded("true", None);
        built.source = BuildSource::Package {
            name: "api".into(),
            version: "1.0.0".into(),
            sha256: "sha256:old".into(),
        };
        record::write(&dir, &built).unwrap();
        assert_eq!(
            record::source(&file.path, "api").unwrap_err().code(),
            "PACKAGE_NOT_INSTALLED"
        );
        assert!(!package_changed(&file.path, "api", container).await);

        let workers = record::workers_root(project.dir.path());
        std::fs::create_dir_all(&workers).unwrap();
        let packages_path = workers.join(".packages.json");
        for (name, version, sha256, changed) in [
            ("api", "1.0.0", "sha256:old", false),
            ("other", "1.0.0", "sha256:old", true),
            ("api", "1.1.0", "sha256:old", true),
            ("api", "1.0.0", "sha256:new", true),
        ] {
            let packages = ProjectPackages {
                containers: BTreeMap::from([(
                    "api".into(),
                    ProjectPackage {
                        name: name.into(),
                        version: version.into(),
                        sha256: sha256.into(),
                    },
                )]),
                ..Default::default()
            };
            let bytes = serde_json::to_vec(&packages).unwrap();
            std::fs::write(&packages_path, &bytes).unwrap();
            assert_eq!(package_changed(&file.path, "api", container).await, changed);
            assert_eq!(
                matches!(
                    due(&file.path, "api", container).await,
                    Some(Reason::PackageChanged { .. })
                ),
                changed
            );
            assert_eq!(std::fs::read(&packages_path).unwrap(), bytes);
        }
        std::fs::write(&packages_path, r#"{"schema":99,"containers":{}}"#).unwrap();
        assert_eq!(
            record::source(&file.path, "api").unwrap_err().code(),
            "IO_ERROR"
        );
        assert!(!package_changed(&file.path, "api", container).await);
        assert!(!crate::lockfile::lock_path(&file.path).exists());
    }

    #[tokio::test]
    async fn package_changed_keeps_invalid_records_and_sources_informational() {
        let project = project("scripts: {build: 'true', run: x}");
        let container = &project.file.containers["api"];
        let dir = build_dir(&project.file.path, "api");
        std::fs::create_dir_all(&dir).unwrap();
        for invalid in ["{", r#"{"schema":99}"#, r#"{"schema":1,"source":false}"#] {
            std::fs::write(dir.join("build.json"), invalid).unwrap();
            assert!(!package_changed(&project.file.path, "api", container).await);
        }
        record::write(&dir, &recorded("true", None)).unwrap();
        std::fs::write(&project.file.path, "containers: [").unwrap();
        assert!(!package_changed(&project.file.path, "api", container).await);
        let mut no_build = container.clone();
        no_build.scripts.build = None;
        assert!(!package_changed(&project.file.path, "api", &no_build).await);
    }

    #[test]
    fn cli_failure_reads_the_error_line_of_iii_call() {
        for (frame, expected) in [
            (
                r#"Error: {"code":"S507","message":"setup: exited with 1","stacktrace":null}"#,
                Some(("S507", "setup: exited with 1")),
            ),
            (
                "  Error: {\"code\":\"TIMED_OUT\",\"message\":\"late\"}  \r\n",
                Some(("TIMED_OUT", "late")),
            ),
            (r#"Error: {"code":"S507"}"#, Some(("S507", ""))),
            (r#"Error: {"message":"no code"}"#, None),
            ("Error: not json", None),
            ("unrelated output", None),
        ] {
            assert_eq!(
                cli_failure(frame),
                expected.map(|(code, message)| (code.to_string(), message.to_string())),
                "{frame}"
            );
        }
    }

    /// Spec 5.4: a host build whose source changed while it ran (here its compose file, which
    /// the build itself replaces) records nothing and fails with `BUILD_INPUT_CHANGED`.
    // Runs `cp`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_build_whose_source_changed_while_it_ran_records_nothing() {
        let project =
            project("scripts: {build: 'cp ../moved.yaml ../worker-compose.yaml', run: x}");
        std::fs::write(
            project.dir.path().join("moved.yaml"),
            "containers:\n  api: {worker: path://./moved, scripts: {build: 'true', run: x}}\n",
        )
        .unwrap();

        let outcome = project.build(None, None).await;

        assert_eq!(
            outcome,
            Outcome::Failed {
                code: "BUILD_INPUT_CHANGED".into(),
                message:
                    "the source of api changed while it built (./api -> ./moved), so the build \
                          is not recorded; build it again"
                        .into(),
            }
        );
        assert_eq!(project.record(), None);
    }

    /// A process the build leaves behind holds its pipes: they are no longer read once the build
    /// is reported, so its later output does not reach the logs.
    #[cfg(unix)]
    #[tokio::test]
    async fn output_left_behind_after_the_drain_does_not_reach_the_logs() {
        // The process left behind writes only once the test says the build returned, and gives up
        // after 10 s.
        let project = project(
            "scripts: {build: '(i=0; while [ ! -e ../go ] && [ $i -lt 200 ]; do sleep 0.05; \
             i=$((i+1)); done; echo late) & echo built', run: x}",
        );
        assert_eq!(
            project.build(None, None).await,
            Outcome::Built { build_id: None }
        );
        std::fs::write(project.dir.path().join("go"), "").unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let logs = project.logs().await;
        assert!(
            logs.iter().any(|entry| entry.message == "[build] built"),
            "{logs:?}"
        );
        assert!(
            !logs.iter().any(|entry| entry.message == "[build] late"),
            "{logs:?}"
        );
    }

    /// A plan made before its container's source changed does not build: the script would run in
    /// the old directory and record the new one as built.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_build_planned_before_its_source_changed_does_not_run() {
        let project = project("scripts: {build: 'touch ../ran', run: x}");
        std::fs::create_dir(project.dir.path().join("moved")).unwrap();
        std::fs::write(
            &project.file.path,
            "containers:\n  api: {worker: path://./moved, scripts: {build: 'touch ../ran', run: x}}\n",
        )
        .unwrap();

        let outcome = project.build(None, None).await;

        assert_eq!(
            outcome,
            Outcome::Failed {
                code: "BUILD_INPUT_CHANGED".into(),
                message: "the source of api in the file (./moved) is not the one the project \
                          holds, so it did not run; apply the file with compose::up, which \
                          builds it, or build again once it is applied"
                    .into(),
            }
        );
        assert!(!project.dir.path().join("ran").exists());
        assert_eq!(project.record(), None);
    }

    /// The image of a VM build of `api`, from `runtime.base_image: docker.io/iiidev/python`.
    fn image() -> BuildImage {
        BuildImage {
            file: "image.erofs".into(),
            build_id: "sha256:1".into(),
            base_image: BuildBaseImage {
                declared: Some("docker.io/iiidev/python".into()),
                reference: "docker.io/iiidev/python:latest".into(),
                digest: None,
            },
            adapter: BuildAdapter {
                name: "sandbox-libkrun".into(),
                version: "0.4.0".into(),
            },
            contract: BuildContract { major: 1, minor: 3 },
        }
    }

    /// A `build.json` of `api` made by `command`, with `image` for a VM build.
    fn recorded(command: &str, image: Option<BuildImage>) -> BuildRecord {
        BuildRecord {
            schema: SCHEMA,
            container: "api".into(),
            source: BuildSource::Path {
                dir: "./api".into(),
            },
            command: command.into(),
            dependency_files: BTreeMap::new(),
            image,
            built_at: "2026-11-10T00:00:00Z".into(),
        }
    }

    /// Spec 5.2: a build of the other kind than `scripts.build` makes rebuilds, in either
    /// direction; another command of the same kind does not (spec 5.5).
    #[tokio::test]
    async fn a_build_of_the_other_kind_rebuilds() {
        let host = project("scripts: {build: 'true', run: x}");
        let dir = build_dir(&host.file.path, "api");
        record::write(&dir, &recorded("iii call sandbox::build", Some(image()))).unwrap();
        assert_eq!(host.due().await, Some(Reason::ModeChanged { to_vm: false }));
        record::write(&dir, &recorded("make", None)).unwrap();
        assert_eq!(host.due().await, None, "another host command rebuilt");

        let vm = project("scripts: {build: iii call sandbox::build, run: iii call sandbox::start}");
        let dir = build_dir(&vm.file.path, "api");
        record::write(&dir, &recorded("true", None)).unwrap();
        assert_eq!(vm.due().await, Some(Reason::ModeChanged { to_vm: true }));
        record::write(&dir, &recorded("iii  sandbox build --x", Some(image()))).unwrap();
        assert_eq!(vm.due().await, None, "an image of the same kind rebuilt");

        assert_eq!(
            Reason::ModeChanged { to_vm: true }.describe(),
            "its build is a host build, and scripts.build now builds a VM image; rebuilding"
        );
        assert_eq!(
            Reason::ModeChanged { to_vm: false }.describe(),
            "its build is a VM image, and scripts.build now runs on the host; rebuilding"
        );
    }

    /// The failure line on stderr names the failure even when stdout's output comes after it.
    // Writes an executable shell script, which needs Unix permissions.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_failure_line_on_stderr_wins_over_later_stdout() {
        let project =
            project("scripts: {build: iii call sandbox::build, run: iii call sandbox::start}");
        let bin = project.dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(
            bin.join("iii"),
            "#!/bin/sh\necho 'Error: {\"code\":\"S507\",\"message\":\"setup exited with 1\"}' >&2\nseq 1 200\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        assert_eq!(
            project.build(Some(&bin), None).await,
            Outcome::Failed {
                code: "S507".into(),
                message: "setup exited with 1".into()
            }
        );
    }

    /// Spec 5.5 and 10: each kind of change is one line, worded as the spec says, and the
    /// container runs on its build.
    #[tokio::test]
    async fn an_out_of_date_build_warns_once_per_kind_and_runs() {
        let project =
            project("scripts: {build: iii call sandbox::build, run: iii call sandbox::start}");
        record::write(
            &build_dir(&project.file.path, "api"),
            &recorded("iii call sandbox::build", Some(image())),
        )
        .unwrap();
        std::fs::write(project.dir.path().join("api/package.json"), "{}").unwrap();

        let (due, lines) = crate::report::capture_daemon_lines(project.due()).await;

        assert_eq!(due, None);
        assert_eq!(
            lines,
            [
                "api: dependencies changed since the last build (package.json); run `iii call compose::build worker=api`",
                "api: base image changed since the last build (docker.io/iiidev/python -> the adapter's default); run `iii call compose::build worker=api`",
            ]
        );
    }

    /// One build at a time per `.iii/build/<container>`: a second taker waits for the first, the
    /// wait gives way to a cancel, and another container's slot is free meanwhile.
    #[tokio::test]
    async fn one_build_slot_per_directory_and_its_wait_gives_way_to_a_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("worker-compose.yaml");
        std::fs::write(&file, "containers: {}\n").unwrap();
        let held = slot(&file, "api").await;
        let other = tokio::time::timeout(Duration::from_secs(1), slot(&file, "web"))
            .await
            .expect("another directory's slot waited");

        let controller = crate::shutdown::ShutdownController::default();
        let signal = controller.signal();
        let cancelled = tokio::spawn({
            let file = file.clone();
            async move { signal.run(slot(&file, "api")).await.is_none() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!cancelled.is_finished(), "a second build took a held slot");
        controller.cancel();
        assert!(cancelled.await.unwrap(), "the wait ignored the cancel");

        let next = tokio::spawn({
            let file = file.clone();
            async move {
                let _ = slot(&file, "api").await;
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!next.is_finished());
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .expect("the slot was not handed on")
            .unwrap();
        drop(other);
    }

    /// A remove marks the slot: whoever takes it while the remove lasts, having waited for it or
    /// not, gives up. The mark ends with the last remove.
    #[tokio::test]
    async fn a_remove_under_way_turns_away_whoever_takes_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("worker-compose.yaml");
        std::fs::write(&file, "containers: {}\n").unwrap();
        let held = slot(&file, "api").await;
        let waiting = tokio::spawn({
            let file = file.clone();
            async move { slot(&file, "api").await.stopping() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let first = stop(&file, "api").await;
        let second = stop(&file, "api").await;
        assert!(held.stopping(), "the holder does not see the remove");
        drop(held);
        assert!(
            waiting.await.unwrap(),
            "a taker that waited missed the remove"
        );

        drop(first);
        assert!(
            slot(&file, "api").await.stopping(),
            "the mark ended with the first remove"
        );
        assert!(!slot(&file, "web").await.stopping());
        drop(second);
        assert!(!slot(&file, "api").await.stopping());
    }

    /// What an add or update rebuilt is pending until the container starts again; a build of
    /// another kind never is.
    #[tokio::test]
    async fn a_rebuild_is_pending_until_its_container_starts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("worker-compose.yaml");
        std::fs::write(&file, "containers: {}\n").unwrap();
        assert!(!rebuilt_unrestarted(&file, "api"));
        mark_rebuilt(&file, "api");
        assert!(rebuilt_unrestarted(&file, "api"));
        assert!(!rebuilt_unrestarted(&file, "web"));
        slot(&file, "api").await.starting();
        assert!(!rebuilt_unrestarted(&file, "api"));
    }

    /// `iii build` runs `scripts.build` in the worker's directory, with the container's
    /// environment, and a failing one names the container and its exit code. Unix only, as the other
    /// shell-script tests here: `cmd` reads `%GREETING%`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_build_runs_in_the_workers_directory_and_reports_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let compose = |build: &str| {
            ComposeFile::parse(
                &format!(
                    "containers:\n  api:\n    worker: path://./api\n    environment:\n      GREETING: hi\n    scripts:\n      build: {build}\n"
                ),
                dir.path().join("worker-compose.yaml"),
            )
            .unwrap()
        };
        run_host_build(&compose("'echo $GREETING > built.txt'"), "api")
            .await
            .unwrap();
        let built = std::fs::read_to_string(dir.path().join("api/built.txt")).unwrap();
        assert_eq!(built.trim(), "hi");
        let error = run_host_build(&compose("'exit 3'"), "api")
            .await
            .unwrap_err();
        assert_eq!(error.code(), "BUILD_FAILED");
        assert!(error.to_string().contains("EXIT_3"), "{error}");
        assert!(!error.to_string().contains("exit 3"), "{error}");
        // No engine runs during `iii build`.
        run_host_build(&compose("'echo \"[$III_URL]\" > url.txt'"), "api")
            .await
            .unwrap();
        let url = std::fs::read_to_string(dir.path().join("api/url.txt")).unwrap();
        assert_eq!(url.trim(), "[]");
    }

    /// A build past its timeout is stopped with what it started: nothing it left behind writes later.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_build_past_its_timeout_stops_its_children_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let file = ComposeFile::parse(
            "containers:\n  api:\n    worker: path://./api\n    scripts:\n      build: '(sleep 2; echo late > late.txt) & wait'\n      build_timeout: 1s\n",
            dir.path().join("worker-compose.yaml"),
        )
        .unwrap();
        let error = run_host_build(&file, "api").await.unwrap_err();
        assert!(error.to_string().contains("TIMED_OUT"), "{error}");
        assert!(!error.to_string().contains("sleep 2"), "{error}");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!dir.path().join("api/late.txt").exists());
    }
}
