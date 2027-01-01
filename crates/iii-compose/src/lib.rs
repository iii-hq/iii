// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Compose daemon for iii.
//!
//! A compose project declares several workers, their dependencies and how each
//! one starts; the daemon validates the declaration, resolves configuration,
//! starts the graph in order and supervises the children it created.
//!
//! One daemon serves an engine and holds any number of projects, each named by
//! an id its operator chose. It registers `compose::*` in `default`, validates
//! a project before taking it on, starts and stops each graph, installs
//! `package://` workers from the registry, keeps watching its children after
//! they are ready, and adopts whatever survived a restart.

pub mod build;
pub mod build_record;
mod build_step;
pub mod caller_report;
pub mod cli;
pub mod config;
pub mod configuration;
pub mod daemon;
pub mod dag;
mod dependencies;
pub mod edit;
pub mod engine;
pub mod engine_compat;
pub mod engine_update;
pub mod error;
pub mod fx;
pub mod hooks;
mod identity;
pub mod interpolate;
pub mod lifecycle;
mod lockfile;
pub mod logs;
mod managed_engine;
pub mod manifest;
pub mod operation;
mod parallelism;
pub mod process;
pub mod process_title;
pub mod project;
pub mod ps;
pub mod registry;
pub mod remote;
pub mod report;
mod request;
mod restart;
pub mod sandbox;
mod shutdown;
pub mod spawn;
pub mod state;
pub mod telemetry;
pub mod update_plan;
pub mod vm_binary;
pub mod vm_call;

pub use build_step::run_host_build;
pub use cli::{BuildCli, ComposeCli, ComposeCommand, ComposeLogsCli, ComposeSubcommand};
pub use config::{ComposeFile, Container, EngineSpec, RestartConfig, RestartPolicy, WorkerSource};
pub use error::{ComposeError, Result};
pub use iii_compose_base::{ci, namespace};
pub use lockfile::lock_published;
pub use manifest::{StartSpec, ValidationReport};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineMode {
    Managed { url: String },
    External { url: String },
}

/// Resolves the engine URL and ownership after the compose file is parsed.
///
/// The order is `--engine`, then `III_URL`, then the compose file, then the
/// local engine address. The environment beats the file: an exported variable
/// is the caller's live intent, while the file is only what the working
/// directory happens to hold. `iii call` resolves its endpoint the same
/// way.
///
/// `III_URL` selects an engine exactly as `--engine` does, ownership included:
/// an address that comes from outside the file names an engine that is already
/// running, so compose connects to it and starts none of its own. Only the
/// file can hand compose an engine to own, and only `--up` takes it: an
/// `engine:` section carries the engine's whole configuration, not just an
/// address, so a bare URL is not a thing compose could spawn from. A bare
/// daemon connects to the file's engine without taking ownership.
pub fn resolve_engine_mode(
    file: Option<&ComposeFile>,
    start: bool,
    explicit_engine_url: Option<&str>,
    environment_engine_url: Option<&str>,
) -> EngineMode {
    if let Some(url) = explicit_engine_url {
        return EngineMode::External {
            url: url.to_string(),
        };
    }

    if let Some(url) = environment_engine_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return EngineMode::External {
            url: url.to_string(),
        };
    }

    let file_engine = file.and_then(|file| file.engine.as_ref());

    if start && let Some(engine) = file_engine {
        return EngineMode::Managed {
            url: engine.url.clone(),
        };
    }

    let url = file_engine
        .map(|engine| engine.url.as_str())
        .unwrap_or(config::DEFAULT_ENGINE_URL);
    EngineMode::External {
        url: url.to_string(),
    }
}

/// What `--up` says when `III_URL` keeps it from starting the engine that the file declares. The
/// variable often stays in a terminal after its project stopped, and then no engine answers there.
/// `--engine` gets no line: the caller typed it in the same command.
fn unused_engine_section(
    file: Option<&ComposeFile>,
    start: bool,
    explicit_engine_url: Option<&str>,
    environment_engine_url: Option<&str>,
) -> Option<String> {
    let file = file.filter(|file| file.engine.is_some())?;
    let url = environment_engine_url
        .map(str::trim)
        .filter(|url| !url.is_empty())?;
    (start && explicit_engine_url.is_none()).then(|| {
        format!(
            "warning: III_URL is set, so Compose uses the engine at {url}, which must already run, \
             and does not start the engine of the `engine:` section of {}. To start that engine, \
             unset III_URL and run the command again.",
            file.path.display()
        )
    })
}

/// Where a project's daemon is reached: its engine, its namespace and the compose file.
// Used by `iii compose logs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTarget {
    /// The engine URL, resolved as [`resolve_engine_mode`] does.
    pub engine_url: String,
    /// The namespace the project's daemon serves `compose::*` in.
    pub daemon_namespace: String,
    /// The `--file` to send in `compose::*` calls, as given (a path on the daemon host); `None`
    /// lets the daemon use its default file.
    pub file: Option<std::path::PathBuf>,
}

/// The discovery `iii compose logs` does today, shared with `iii call sandbox::build`. Takes the raw
/// `--file`, `--namespace` and `--engine`: checks the namespace (`INVALID_NAMESPACE`), ignores a
/// blank engine, reads `III_URL`, and reads the local file (`--file` or `worker-compose.yaml`)
/// only for the namespace and the engine.
pub fn resolve_project_target(
    file: Option<&std::path::Path>,
    namespace: Option<String>,
    engine: Option<String>,
) -> Result<ProjectTarget> {
    let explicit_namespace = cli::validated_namespace(namespace.as_deref())?;
    let explicit_engine = engine.filter(|url| !url.trim().is_empty());
    let local_config_path = file.unwrap_or_else(|| std::path::Path::new(cli::DEFAULT_COMPOSE_FILE));
    let local_file = load_invocation_file(local_config_path, false)?;
    let daemon_namespace = resolve_daemon_namespace(explicit_namespace, local_file.as_ref());
    let environment_engine_url = std::env::var("III_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let engine_url = match resolve_engine_mode(
        local_file.as_ref(),
        false,
        explicit_engine.as_deref(),
        environment_engine_url.as_deref(),
    ) {
        EngineMode::Managed { url } | EngineMode::External { url } => url,
    };
    Ok(ProjectTarget {
        engine_url,
        daemon_namespace,
        file: file.map(std::path::Path::to_path_buf),
    })
}

/// Validates a compose project offline: schema, dependency graph, worker
/// directories, manifests and start commands. Also reports the namespace the
/// project would register under.
pub fn validate_project(
    file: &std::path::Path,
    namespace: Option<&str>,
) -> Result<ValidationReport> {
    let compose = ComposeFile::load(file)?;
    let namespace = namespace::project_namespace(namespace, compose.namespace.as_deref());
    manifest::validate_offline(&compose, &namespace)
}

/// Records the version of the binary hosting Compose. A managed engine runs
/// this same binary, so startup shows this version beside the engine.
pub fn set_host_version(version: impl Into<String>) {
    iii_registry::set_host_version(version);
}

pub(crate) fn host_version() -> Option<&'static str> {
    iii_registry::host_version()
}

/// Entry point behind `iii compose`. Returns the process exit code, matching
/// the other `iii` subcommands.
pub async fn run(cli: ComposeCli) -> i32 {
    engine_update::remember_running_binary();
    if cli.no_vm {
        sandbox::set_no_vm();
    }
    let command = match cli.plan() {
        Ok(command) => command,
        Err(err) => return report_error(&err),
    };

    match command {
        ComposeCommand::Build { file, frozen } => match if frozen {
            build::build_frozen(&file).await
        } else {
            build::build(&file).await
        } {
            Ok(_) => 0,
            Err(err) => report_error(&err),
        },
        ComposeCommand::Serve {
            explicit_engine_url,
            explicit_daemon_namespace,
            file,
            start,
            frozen,
            take_over,
            leave_running,
            config_function,
        } => match serve(
            explicit_engine_url,
            explicit_daemon_namespace,
            file,
            start,
            frozen,
            take_over,
            leave_running,
            config_function,
        )
        .await
        {
            Ok(()) => 0,
            Err(err) => {
                // A file that does not parse, or a lock that is out of date,
                // fails here without a daemon to report it. Every failure the
                // daemon did report stays silent.
                if start {
                    telemetry::report_up_never_started(
                        telemetry::ProjectShape::default(),
                        frozen,
                        err.code(),
                    )
                    .await;
                }
                report_error(&err)
            }
        },
        ComposeCommand::Logs {
            explicit_engine_url,
            explicit_daemon_namespace,
            file,
            container,
            tail,
            follow,
            stream,
        } => match follow_worker_logs(
            explicit_engine_url,
            explicit_daemon_namespace,
            file,
            container,
            tail,
            follow,
            stream,
        )
        .await
        {
            Ok(()) => 0,
            Err(err) => report_error(&err),
        },
    }
}

async fn follow_worker_logs(
    explicit_engine_url: Option<String>,
    explicit_daemon_namespace: Option<String>,
    file: Option<std::path::PathBuf>,
    container: Option<String>,
    tail: usize,
    follow: bool,
    stream: Option<logs::LogStream>,
) -> Result<()> {
    use iii_sdk::{InitOptions, protocol::CallRequest, register_worker};

    let ProjectTarget {
        engine_url,
        daemon_namespace,
        file,
    } = resolve_project_target(
        file.as_deref(),
        explicit_daemon_namespace,
        explicit_engine_url,
    )?;

    let client = register_worker(
        &engine_url,
        InitOptions {
            headers: iii_compose_base::operator::command_header(&engine_url),
            metadata: Some(iii_sdk::iii::WorkerMetadata {
                name: format!(
                    "compose-logs:{}:{}",
                    std::process::id(),
                    uuid::Uuid::new_v4()
                ),
                description: Some("Read retained Compose worker output".to_string()),
                ..Default::default()
            }),
            // Environment namespace belongs to managed workers, not to this
            // short-lived operator client. Every call below routes explicitly.
            namespace: Some(namespace::DEFAULT_NAMESPACE.to_string()),
            ..Default::default()
        },
    );
    let mut cursors = std::collections::BTreeMap::new();
    let mut first = true;

    loop {
        let mut payload = serde_json::Map::new();
        if let Some(file) = &file {
            payload.insert(
                "file".to_string(),
                serde_json::Value::String(file.to_string_lossy().into_owned()),
            );
        }
        if let Some(container) = &container {
            payload.insert(
                "container".to_string(),
                serde_json::Value::String(container.clone()),
            );
        }
        if let Some(stream) = stream {
            payload.insert(
                "stream".to_string(),
                serde_json::Value::String(match stream {
                    logs::LogStream::Stdout => "stdout".to_string(),
                    logs::LogStream::Stderr => "stderr".to_string(),
                }),
            );
        }
        payload.insert("tail".to_string(), serde_json::json!(tail));
        if !cursors.is_empty() {
            let values = cursors
                .iter()
                .map(|(container, cursor): (&String, &logs::LogCursor)| {
                    (
                        container.clone(),
                        serde_json::json!({
                            "generation": cursor.generation,
                            "offset": cursor.offset,
                        }),
                    )
                })
                .collect();
            payload.insert("cursors".to_string(), serde_json::Value::Object(values));
        }
        if follow {
            payload.insert("wait_ms".to_string(), serde_json::json!(logs::MAX_WAIT_MS));
        }

        let request = CallRequest {
            function_id: "compose::logs".to_string(),
            payload: serde_json::Value::Object(payload),
            action: None,
            timeout_ms: Some(10_000),
        }
        .namespace(&daemon_namespace);

        let result = tokio::select! {
            result = client.call(request) => Some(result),
            _ = tokio::signal::ctrl_c(), if follow => None,
        };
        let Some(result) = result else {
            client.shutdown_async().await;
            return Ok(());
        };
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                client.shutdown_async().await;
                return Err(ComposeError::EngineCallFailed {
                    function: "compose::logs".to_string(),
                    message: error.to_string(),
                });
            }
        };
        let outcome: logs::LogsOutcome = match serde_json::from_value(value) {
            Ok(outcome) => outcome,
            Err(error) => {
                client.shutdown_async().await;
                return Err(ComposeError::EngineCallFailed {
                    function: "compose::logs".to_string(),
                    message: format!("daemon returned an invalid log response: {error}"),
                });
            }
        };

        if let Err(source) = print_worker_logs(outcome, &mut cursors) {
            client.shutdown_async().await;
            if source.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(ComposeError::Io {
                path: std::path::PathBuf::from("<stdout>"),
                source,
            });
        }

        if !follow {
            client.shutdown_async().await;
            return Ok(());
        }
        if first && cursors.is_empty() {
            // A project can be declared before any worker has produced output.
            // Avoid a hot loop until the daemon has a file it can long-poll.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        first = false;
    }
}

fn print_worker_logs(
    outcome: logs::LogsOutcome,
    cursors: &mut std::collections::BTreeMap<String, logs::LogCursor>,
) -> std::io::Result<()> {
    use colored::Colorize;
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();
    for batch in outcome.containers {
        let color = report::container_color(&batch.container);
        for entry in batch.entries {
            let tag = match entry.stream {
                logs::LogStream::Stdout => format!("[{}]", batch.container).color(color),
                logs::LogStream::Stderr => format!("[{}]", batch.container).color(color).bold(),
            };
            writeln!(stdout, "{tag} {}", entry.message)?;
        }
        if batch.truncated {
            eprintln!(
                "{}",
                format!(
                    "[{}] older output is no longer retained; showing the most recent retained lines",
                    batch.container
                )
                .yellow()
            );
        }
        if let Some(cursor) = batch.cursor {
            cursors.insert(batch.container, cursor);
        }
    }
    stdout.flush()
}

/// Serves `compose::*` until asked to stop.
///
/// `file` configures the daemon when it exists. `start` controls only whether
/// that file is also brought up before the first remote call.
///
/// An engine update in progress is read first, before anything starts: this
/// may be the new binary on trial, or the old one back after a rollback. When
/// the daemon stops, a restart the update asked for `exec`s the next binary
/// instead of returning.
#[expect(
    clippy::too_many_arguments,
    reason = "The parsed command line, as it arrived"
)]
async fn serve(
    explicit_engine_url: Option<String>,
    explicit_daemon_namespace: Option<String>,
    file: std::path::PathBuf,
    start: bool,
    frozen: bool,
    take_over: bool,
    leave_running: Vec<String>,
    config_function: Option<String>,
) -> Result<()> {
    // An engine update checking this binary before it swaps it in: read what a start reads,
    // say so, and touch nothing.
    if std::env::var_os(engine_update::SELFTEST_ENV).is_some() {
        return serve_project(
            explicit_engine_url,
            explicit_daemon_namespace,
            file,
            start,
            frozen,
            take_over,
            leave_running,
            config_function,
            None,
            None,
        )
        .await;
    }
    // The stop handlers come first: a stop while the hook below puts an old binary back is
    // marked for the update rather than killing this process half way, and ends it.
    let shutdown = shutdown::ShutdownSignal::install()?;
    // An engine update's `exec` holds the stop signals back until the handlers above exist.
    engine_update::release_stop_signals();
    let resume = engine_update::on_startup(&file, start, || shutdown.requested())?;
    // Stopped as it restarted onto a new engine: rolled back, and nothing to serve.
    if matches!(resume, Some(engine_update::Resume::Stopped)) {
        return Ok(());
    }
    let result = serve_project(
        explicit_engine_url,
        explicit_daemon_namespace,
        file,
        start,
        frozen,
        take_over,
        leave_running,
        config_function,
        resume.as_ref(),
        Some(shutdown),
    )
    .await;
    engine_update::after_serve(resume.as_ref(), result)
}

#[expect(
    clippy::too_many_arguments,
    reason = "The parsed command line, as it arrived"
)]
async fn serve_project(
    explicit_engine_url: Option<String>,
    explicit_daemon_namespace: Option<String>,
    file: std::path::PathBuf,
    start: bool,
    frozen: bool,
    take_over: bool,
    leave_running: Vec<String>,
    config_function: Option<String>,
    resume: Option<&engine_update::Resume>,
    shutdown: Option<shutdown::ShutdownSignal>,
) -> Result<()> {
    use colored::Colorize;

    // Parse before any child is started. A bare daemon can run outside a
    // project, but an existing default file still supplies its URL and
    // namespace.
    let initial_file = load_invocation_file(&file, start)?;
    if start
        && frozen
        && let Some(initial_file) = &initial_file
    {
        lockfile::preflight_frozen(initial_file)?;
    }
    if let Some(container) = leave_running.iter().find(|name| {
        !initial_file
            .as_ref()
            .is_some_and(|file| file.containers.contains_key(*name))
    }) {
        return Err(ComposeError::UnknownContainer {
            container: container.clone(),
        });
    }
    let daemon_namespace =
        resolve_daemon_namespace(explicit_daemon_namespace.clone(), initial_file.as_ref());
    let environment_engine_url = std::env::var("III_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let engine_mode = resolve_engine_mode(
        initial_file.as_ref(),
        start,
        explicit_engine_url.as_deref(),
        environment_engine_url.as_deref(),
    );
    if take_over {
        shares_an_engine(&engine_mode)?;
        initial_file.as_ref().map_or(Ok(()), seals_no_worker)?;
    }
    let engine_url = match &engine_mode {
        EngineMode::Managed { url } | EngineMode::External { url } => url.clone(),
    };

    let engine_policy = match &engine_mode {
        EngineMode::Managed { .. } => {
            let Some(policy) = initial_file
                .as_ref()
                .and_then(daemon::EnginePolicy::managed)
            else {
                unreachable!("managed mode is selected only from an engine section");
            };
            policy
        }
        EngineMode::External { .. } => {
            // An address from outside the file overrides the file's engine, so
            // the file's declared engine is no longer what this daemon must
            // match. `III_URL` counts here for the same reason `--engine`
            // does: it named the engine that won.
            let overridden = explicit_engine_url.is_some() || environment_engine_url.is_some();
            match initial_file.as_ref().filter(|file| file.engine.is_some()) {
                Some(file) if overridden => daemon::EnginePolicy::external_overriding(file),
                Some(file) => daemon::EnginePolicy::external_from_file(file),
                None => daemon::EnginePolicy::External,
            }
        }
    };

    if std::env::var_os(engine_update::SELFTEST_ENV).is_some() {
        println!(
            "{}: iii {} reads {} (namespace {daemon_namespace}, engine {engine_url})",
            engine_update::SELFTEST_OK,
            host_version().unwrap_or(env!("CARGO_PKG_VERSION")),
            file.display(),
        );
        return Ok(());
    }

    if let Some(warning) = unused_engine_section(
        initial_file.as_ref(),
        start,
        explicit_engine_url.as_deref(),
        environment_engine_url.as_deref(),
    ) {
        report::line(&warning.yellow().to_string());
    }

    // Installed before the first owned process starts (by `serve`, before an engine update's
    // startup hook). Signal delivery uses separate process groups, so compose must stay alive
    // long enough to stop each child itself.
    let shutdown = match shutdown {
        Some(shutdown) => shutdown,
        None => shutdown::ShutdownSignal::install()?,
    };
    // An engine update's `exec` holds the stop signals back until the handlers above exist.
    engine_update::release_stop_signals();

    let mut start_project = start.then(|| InitialProject {
        file: file.clone(),
        frozen,
        // An engine update's restart is this same copy coming back.
        take_over: (take_over && resume.is_none()).then(|| leave_running.into_iter().collect()),
        // How long the copy being taken over may take to leave, when it cannot hand over.
        startup_timeout: initial_file
            .as_ref()
            .and_then(|file| {
                file.containers
                    .values()
                    .map(|container| container.startup_timeout)
                    .max()
            })
            .unwrap_or_default(),
        progress: report::StartupProgress::start(
            matches!(engine_mode, EngineMode::Managed { .. }),
            &file,
        ),
        shape: initial_file
            .as_ref()
            .map(telemetry::ProjectShape::of)
            .unwrap_or_default(),
        resume: resume.cloned(),
    });
    let managed_engine = match engine_mode {
        EngineMode::Managed { .. } => {
            let Some(owner) = initial_file.as_ref() else {
                unreachable!("managed mode is selected only from a compose file");
            };
            let Some(spec) = owner.engine.as_ref() else {
                unreachable!("managed mode is selected only from an engine section");
            };
            let Some(engine) = shutdown
                .run(managed_engine::ManagedEngine::start(
                    spec,
                    &daemon_namespace,
                    &owner.path,
                ))
                .await
            else {
                if let Some(project) = &mut start_project {
                    project.progress.finish(false, "Cancelled");
                }
                return Ok(());
            };
            let engine = engine?;
            if let Some(project) = &start_project {
                project.progress.engine_waiting();
            }
            report::line(&format!("  {} {}", "pid:".dimmed(), engine.pid()));
            report::line(&format!("  {} {}", "owner:".dimmed(), owner.path.display()));
            report::line(&format!(
                "  {} {}",
                "config:".dimmed(),
                engine.config_path().display()
            ));
            report::line(&format!(
                "  {} {}",
                "logs:".dimmed(),
                engine.log_path().display()
            ));
            report::line(&format!(
                "  {} {}",
                "follow logs:".dimmed(),
                engine.follow_command()
            ));
            report::line("");
            Some(engine)
        }
        EngineMode::External { .. } => None,
    };

    let result = if shutdown.requested() {
        if let Some(project) = &mut start_project {
            project.progress.finish(false, "Cancelled");
        }
        Ok(())
    } else {
        serve_daemon(
            engine_url,
            daemon_namespace,
            explicit_daemon_namespace,
            start_project,
            config_function,
            managed_engine.as_ref(),
            engine_policy,
            shutdown,
        )
        .await
    };

    shutdown::drain_blocking_jobs().await;
    if let Some(engine) = &managed_engine {
        report::line(&"stopping engine...".dimmed().to_string());
        engine.stop_with_default_grace().await;
    }

    result
}

/// Reports one foreground `iii compose --up`, and the containers that did not
/// come up with it.
///
/// `exits` says whether the process is about to leave. A process that stays
/// has somewhere for the send to finish and nothing waits for it; one that
/// leaves has to wait, or the report never goes out.
async fn report_up(
    project: &InitialProject,
    outcome: telemetry::UpOutcome,
    daemon: &daemon::Daemon,
    started: std::time::Instant,
    result: Option<&lifecycle::OpResult>,
    error_kind: Option<&str>,
    exits: bool,
) {
    let reports = telemetry::up_reports(
        telemetry::up_properties(
            outcome,
            project.shape,
            project.frozen,
            Some(daemon.daemon_namespace.as_str()),
            started.elapsed(),
            result,
            error_kind,
        ),
        result,
    );
    telemetry::send_waiting(reports, exits).await;
}

/// Resolves the daemon's process label before the CLI starts its async runtime.
/// Build and logs commands do not serve a namespace and need no process label.
pub fn process_namespace(cli: &ComposeCli) -> Result<Option<String>> {
    let ComposeCommand::Serve {
        explicit_daemon_namespace,
        file,
        start,
        ..
    } = cli.plan()?
    else {
        return Ok(None);
    };
    let initial_file = load_invocation_file(&file, start)?;
    Ok(Some(resolve_daemon_namespace(
        explicit_daemon_namespace,
        initial_file.as_ref(),
    )))
}

fn resolve_daemon_namespace(
    explicit_daemon_namespace: Option<String>,
    initial_file: Option<&ComposeFile>,
) -> String {
    namespace::project_namespace(
        explicit_daemon_namespace.as_deref(),
        initial_file.and_then(|file| file.namespace.as_deref()),
    )
}

/// A second engine would share nothing with the copy to take over.
fn shares_an_engine(mode: &EngineMode) -> Result<()> {
    match mode {
        EngineMode::Managed { .. } => Err(ComposeError::TakeOverNeedsEngine),
        EngineMode::External { .. } => Ok(()),
    }
}

/// iii fx: a sealed worker runs only on the engine its Compose manages, so no copy of it can take
/// over on one that neither copy runs. Said here, before the running worker is asked to stop.
fn seals_no_worker(file: &ComposeFile) -> Result<()> {
    let sealed = file.containers.iter().find(|(_, it)| it.fx.sealed);
    sealed.map_or(Ok(()), |(key, _)| {
        Err(ComposeError::SealRefused {
            container: key.clone(),
            code: fx::seal::checks::NEEDS_MANAGED_ENGINE,
            reason: "a sealed worker runs only on the engine that Compose starts, and \
                     --take-over needs an engine that neither copy runs: stop the running copy, \
                     then start this one without --take-over"
                .to_string(),
        })
    })
}

fn load_invocation_file(file: &std::path::Path, required: bool) -> Result<Option<ComposeFile>> {
    match ComposeFile::load(file) {
        Ok(file) => Ok(Some(file)),
        Err(ComposeError::Io { source, .. })
            if !required && source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

struct InitialProject {
    file: std::path::PathBuf,
    frozen: bool,
    /// `--take-over`, with the containers `--leave-running` names.
    take_over: Option<std::collections::BTreeSet<String>>,
    startup_timeout: std::time::Duration,
    progress: report::StartupProgress,
    /// Counted from the file before anything starts, so a startup that fails
    /// on its first container still reports what the project declared.
    shape: telemetry::ProjectShape,
    /// The engine update this start belongs to, if any.
    resume: Option<engine_update::Resume>,
}

#[expect(clippy::too_many_arguments, reason = "What `serve_project` resolved")]
async fn serve_daemon(
    engine_url: String,
    daemon_namespace: String,
    project_namespace_override: Option<String>,
    mut start: Option<InitialProject>,
    config_function: Option<String>,
    managed_engine: Option<&managed_engine::ManagedEngine>,
    engine_policy: daemon::EnginePolicy,
    shutdown: shutdown::ShutdownSignal,
) -> Result<()> {
    use colored::Colorize;

    let resume = start.as_mut().and_then(|project| project.resume.take());
    let resume = resume.as_ref();
    let on_trial = matches!(resume, Some(engine_update::Resume::Trial { .. }));
    // Times the whole foreground startup, connection included: what an
    // operator waits through is the number worth reporting.
    let started = std::time::Instant::now();
    // Before the daemon connects: its own name is held by the copy it takes over.
    let token = start
        .as_ref()
        .is_some_and(|project| project.take_over.is_some())
        .then(|| uuid::Uuid::new_v4().simple().to_string());
    let own_handover = match start.as_ref().zip(token.as_deref()) {
        Some((project, token)) => {
            let wait = project.startup_timeout;
            let file = config::ComposeFile::load(&project.file)?;
            let project_namespace = namespace::project_namespace(
                project_namespace_override.as_deref(),
                file.namespace.as_deref(),
            );
            match shutdown
                .clone()
                .run(daemon::open_own_handover(
                    &engine_url,
                    &daemon_namespace,
                    &project_namespace,
                    &file,
                    wait,
                    token,
                ))
                .await
            {
                Some(handover) => handover.map(|handover| (handover, token.to_string())),
                None => return Ok(()),
            }
        }
        None => None,
    };
    let daemon = daemon::Daemon::start_with_shutdown(
        engine_url.clone(),
        daemon_namespace,
        project_namespace_override,
        engine_policy,
        shutdown::ShutdownController::with_parent(shutdown.clone()),
        token.as_deref(),
    );
    // iii fx: a sealed start needs the engine Compose manages, and its control.
    if let Some(control) = managed_engine.and_then(managed_engine::ManagedEngine::seal_control) {
        daemon.engine().set_seal_control(control.clone());
    }
    if let Some(function) = config_function {
        daemon.engine().use_config_function(function);
    }
    // From here on: an engine restarted while this copy prepares would give it the name.
    if token.is_some() {
        if own_handover.is_some() {
            daemon.engine().mark_handover();
        }
        daemon.engine().watch_for_loss();
    }

    // Announce only once the engine has accepted this daemon. A rejection
    // arrives within a round trip, and printing "serving" before hearing it
    // would put a success line above the error that contradicts it.
    //
    // Bounded, because not being connected yet is not a failure: a daemon
    // started before its engine waits and reconnects, and should say it is
    // there rather than sit silent until the engine appears.
    const EXTERNAL_ACCEPTED_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);
    const MANAGED_READY_WITHIN: std::time::Duration = std::time::Duration::from_secs(30);
    let accepted_within = if managed_engine.is_some() {
        MANAGED_READY_WITHIN
    } else {
        EXTERNAL_ACCEPTED_WITHIN
    };
    let deadline = tokio::time::Instant::now() + accepted_within;
    while tokio::time::Instant::now() < deadline {
        if let Some(error) = daemon.fatal_error() {
            daemon.abandon().await;
            return Err(rejected(&daemon, &error));
        }
        if daemon.engine().is_connected() {
            break;
        }
        if let Some(engine) = managed_engine
            && let Some(status) = engine.poll_exit(daemon.engine())
        {
            daemon.shutdown().await;
            return Err(engine_exited(engine, status).await);
        }
        let mut interrupted = shutdown.clone();
        tokio::select! {
            _ = interrupted.wait() => {
                if let Some(project) = &mut start {
                    project.progress.finish(false, "Cancelled");
                }
                daemon.shutdown().await;
                return Ok(());
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    }

    if let Some(engine) = managed_engine
        && !daemon.engine().is_connected()
    {
        // Built before the report so the event carries the same code the
        // operator sees, and cannot drift from it.
        let error = ComposeError::EngineReadinessTimeout {
            engine_url: daemon.engine_url.clone(),
            seconds: accepted_within.as_secs(),
            tail: engine.log_tail(),
        };
        if let Some(project) = &mut start {
            project.progress.finish(false, "Connection timed out");
            report_up(
                project,
                telemetry::UpOutcome::Failed,
                &daemon,
                started,
                None,
                Some(error.code()),
                true,
            )
            .await;
        }
        daemon.shutdown().await;
        return Err(error);
    }

    if daemon.engine().is_connected()
        && let Some(project) = &start
    {
        project.progress.engine_ready();
    }
    report::line(&format!("compose {}", "serving".green()));
    report::line(&format!("  {} {}", "engine:".dimmed(), daemon.engine_url));
    report::line(&format!(
        "  {} {}",
        "namespace:".dimmed(),
        daemon.daemon_namespace
    ));
    // Printed with this daemon's own address already in it. Several daemons
    // can share an engine, and which one a call reaches is a flag an operator
    // should not have to work out.
    //
    // Not printed when a project was named: the operator already started one,
    // and the line would be telling them to do what they just did.
    if start.is_none() {
        report::line(&format!(
            "  {} iii call compose::up --namespace {} file=./worker-compose.yaml",
            "start a project:".dimmed(),
            daemon.daemon_namespace
        ));
    }

    // The engine update this start belongs to answers `compose::operation` from here, under
    // the id it was accepted with.
    let update_operation = match resume {
        Some(resume) => match engine_update::resume(&daemon, resume).await {
            Ok(operation) => Some(operation),
            Err(error) => {
                if let Some(project) = &mut start {
                    project.progress.finish(false, "Failed");
                }
                daemon.shutdown().await;
                return Err(error);
            }
        },
        None => None,
    };

    let startup_operation = if start.is_some() {
        Some(daemon.operations.create(1).await)
    } else {
        None
    };
    // Read-only operations, cancellation, and stop remain available while the
    // foreground renderer owns the initial startup tree.
    remote::register_controls(&daemon);

    // The workers the initial up saw register with the engine: on a new engine, those the
    // update's verification takes for connected even if they have exited cleanly since.
    let mut ready_in_up = std::collections::BTreeSet::new();
    if let Some(leave_running) = start.as_ref().and_then(|project| project.take_over.clone()) {
        daemon.set_take_over(own_handover, leave_running);
    }
    // Set when a take-over ends with workers still with the other copy: this one keeps what it
    // took, and its exit says so.
    let mut incomplete = None;
    // Whether this copy runs workers it took from another: it does not drop them because the
    // engine, restarted, gave that copy the daemon's name.
    let mut took_over = false;
    // A failed initial project still ends the command. Cancellation rolls its
    // partial startup back but leaves the daemon available for later calls.
    if let (Some(project), Some(operation)) = (&mut start, startup_operation) {
        let file = &project.file;
        report::line("");
        project.progress.downloads_starting();
        let operation_id = operation.id().to_string();
        let mut startup_shutdown = shutdown.clone().or(shutdown::ShutdownSignal::from_receiver(
            operation.cancellation(),
        ));
        if project.take_over.is_some() {
            startup_shutdown = startup_shutdown.or(daemon.engine().lost_signal());
        }
        let up = daemon.up_until_shutdown(
            Some(file),
            None,
            operation_id,
            startup_shutdown,
            project.frozen,
        );
        tokio::pin!(up);
        let mut connected = daemon.engine().is_connected();
        if connected {
            project.progress.engine_ready();
        }
        // An engine that dies during the startup is recorded as soon as it is
        // seen, so no stop waits out `worker::stop` over its bus. It also ends
        // the startup: cancelled, not dropped, so the startup still rolls back
        // what it started while its calls to the dead bus are dropped at once.
        // A start that failed first, on its call's dropped connection, still
        // reports the exit.
        let note_engine_exit = || {
            let engine = managed_engine?;
            Some((engine, engine.poll_exit(daemon.engine())?))
        };
        let mut engine_exit = None;
        let result = loop {
            tokio::select! {
                result = &mut up => break result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                    if !connected && daemon.engine().is_connected() {
                        connected = true;
                        project.progress.engine_ready();
                    }
                    if engine_exit.is_none()
                        && let Some(exit) = note_engine_exit()
                    {
                        operation.cancel();
                        engine_exit = Some(exit);
                    }
                }
            }
        };
        if engine_exit.is_none() {
            engine_exit = note_engine_exit();
        }
        // The old engine is back and its project has started: a rollback ends here.
        if let (Some(resume), Some(update)) = (resume, &update_operation) {
            engine_update::finish_rolled_back(&daemon, update, resume).await;
        }
        if daemon.engine().is_connected() {
            project.progress.engine_ready();
        }
        if let Some((engine, status)) = engine_exit {
            project.progress.finish(false, "Failed");
            let error = engine_exited(engine, status).await;
            report_up(
                project,
                telemetry::UpOutcome::Failed,
                &daemon,
                started,
                None,
                Some(error.code()),
                true,
            )
            .await;
            operation
                .finish(operation::OperationStatus::Failed, error.to_string())
                .await;
            println!(
                "{}",
                "managed engine exited; stopping every project...".dimmed()
            );
            daemon.shutdown().await;
            return Err(error);
        }
        if daemon.engine().is_lost() {
            project.progress.finish(false, "Failed");
            let error = ComposeError::TakeOverEngineLost;
            report_up(
                project,
                telemetry::UpOutcome::Failed,
                &daemon,
                started,
                None,
                Some(error.code()),
                true,
            )
            .await;
            operation
                .finish(operation::OperationStatus::Failed, error.to_string())
                .await;
            daemon.shutdown().await;
            return Err(error);
        }
        match result {
            Ok(None) => {
                project.progress.finish(false, "Cancelled");
                let exits = shutdown.requested() || daemon.stop_requested();
                report_up(
                    project,
                    telemetry::UpOutcome::Cancelled,
                    &daemon,
                    started,
                    None,
                    None,
                    exits,
                )
                .await;
                operation
                    .finish(
                        operation::OperationStatus::Cancelled,
                        "initial project startup cancelled",
                    )
                    .await;
                if exits {
                    println!(
                        "{}",
                        "startup interrupted; stopping every project...".dimmed()
                    );
                    daemon.shutdown().await;
                    return Ok(());
                }
                if project.take_over.is_some() {
                    // Nothing moved: the other copy is the project's daemon still.
                    daemon.shutdown().await;
                    return Ok(());
                }
                println!("{}", "startup cancelled; daemon remains available".dimmed());
            }
            // On a new engine, only a worker that ran before the update decides: the
            // verification rolls back when one of those failed, and nothing else does. The
            // startup is not the one to settle, so it does not end as failed: the update does.
            Ok(Some(result)) if result.status == lifecycle::OpStatus::Failed && on_trial => {
                ready_in_up = engine_update::ready_in(&result);
                project.progress.finish(false, "Failed");
                let error = ComposeError::ProjectDidNotStart { path: file.clone() };
                report_up(
                    project,
                    telemetry::UpOutcome::Failed,
                    &daemon,
                    started,
                    Some(&result),
                    Some(
                        result
                            .primary_error
                            .as_ref()
                            .map_or(error.code(), |failure| failure.code.as_str()),
                    ),
                    false,
                )
                .await;
                let update = update_operation
                    .as_ref()
                    .map(|update| update.id().to_string())
                    .unwrap_or_default();
                operation
                    .finish(
                        operation::OperationStatus::Succeeded,
                        format!(
                            "initial project started with failures; engine update {update} \
                             decides whether they matter"
                        ),
                    )
                    .await;
            }
            Ok(Some(result))
                if result
                    .primary_error
                    .as_ref()
                    .is_some_and(|error| error.code == "TAKE_OVER_INCOMPLETE") =>
            {
                project.progress.finish(false, "Incomplete");
                took_over = true;
                let message = result
                    .primary_error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_default();
                report_up(
                    project,
                    telemetry::UpOutcome::Failed,
                    &daemon,
                    started,
                    Some(&result),
                    Some("TAKE_OVER_INCOMPLETE"),
                    true,
                )
                .await;
                operation
                    .finish(operation::OperationStatus::Failed, message)
                    .await;
                incomplete = Some(
                    result
                        .containers
                        .iter()
                        .filter(|container| container.state == state::ChildStatus::Failed)
                        .map(|container| container.container.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            Ok(Some(result)) if result.status == lifecycle::OpStatus::Failed => {
                project.progress.finish(false, "Failed");
                let error = ComposeError::ProjectDidNotStart { path: file.clone() };
                report_up(
                    project,
                    telemetry::UpOutcome::Failed,
                    &daemon,
                    started,
                    Some(&result),
                    Some(
                        result
                            .primary_error
                            .as_ref()
                            .map_or(error.code(), |failure| failure.code.as_str()),
                    ),
                    true,
                )
                .await;
                operation
                    .finish(operation::OperationStatus::Failed, error.to_string())
                    .await;
                daemon.shutdown().await;
                return Err(error);
            }
            Ok(Some(result)) => {
                ready_in_up = engine_update::ready_in(&result);
                project.progress.finish(true, "Ready");
                report_up(
                    project,
                    telemetry::UpOutcome::Ready,
                    &daemon,
                    started,
                    Some(&result),
                    None,
                    false,
                )
                .await;
                operation
                    .finish(
                        operation::OperationStatus::Succeeded,
                        "initial project is ready",
                    )
                    .await;
            }
            Err(err) => {
                project.progress.finish(false, "Failed");
                report_up(
                    project,
                    telemetry::UpOutcome::Failed,
                    &daemon,
                    started,
                    None,
                    Some(err.code()),
                    true,
                )
                .await;
                operation
                    .finish(operation::OperationStatus::Failed, err.to_string())
                    .await;
                daemon.shutdown().await;
                return Err(err);
            }
        }
    }
    if let (Some(resume), Some(update)) = (resume, update_operation) {
        engine_update::spawn_verification(&daemon, update, resume, ready_in_up);
    }
    // Publish project mutations only after the foreground startup tree is complete.
    // The renderer intentionally owns one global in-place block; admitting a
    // remote mutation during initial --up would replace that block and interleave
    // two operations' cursor movement.
    remote::register_mutations(&daemon);
    fx::register(&daemon);
    fx::generate::register(&daemon);
    fx::allowed_effects::register(&daemon);
    // The last name to move, so `compose::*` answers from the copy running the project.
    let _ = shutdown.clone().run(daemon.take_own_name_over()).await;

    // Serve until asked to stop, or until the engine refuses this identity.
    //
    let mut refused = false;
    loop {
        let mut interrupted = shutdown.clone();
        let stop = tokio::select! {
            _ = interrupted.wait() => true,
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => false,
        };

        // `compose::stop` answered its caller a moment ago; leaving now is
        // what makes that answer true.
        if stop || daemon.stop_requested() {
            break;
        }

        if let Some(engine) = managed_engine
            && let Some(status) = engine.poll_exit(daemon.engine())
        {
            println!(
                "{}",
                "managed engine exited; stopping every project...".dimmed()
            );
            daemon.shutdown().await;
            return Err(engine_exited(engine, status).await);
        }

        if let Some(error) = daemon.fatal_error() {
            // With nothing taken over it was a plain `--up`.
            if took_over || daemon.engine().took_over() {
                if !refused {
                    refused = true;
                    report::daemon_line(
                        &format!(
                            "the engine gave compose::* to the other copy: what this one runs \
                             stays, unsupervised, until it is stopped: {error}"
                        ),
                        true,
                    );
                }
                continue;
            }
            // Not `shutdown`: children recorded under these ids may belong to
            // the daemon that already holds them.
            daemon.abandon().await;
            return Err(rejected(&daemon, &error));
        }
    }

    println!("{}", "stopping every project...".dimmed());
    daemon.shutdown().await;
    match incomplete {
        Some(containers) => Err(ComposeError::TakeOverIncomplete { containers }),
        None => Ok(()),
    }
}

async fn engine_exited(
    engine: &managed_engine::ManagedEngine,
    status: std::process::ExitStatus,
) -> ComposeError {
    engine.finish_logging().await;
    ComposeError::EngineExited {
        code: status.code().unwrap_or(-1),
        tail: engine.log_tail(),
    }
}

/// A registration rejection, as the thing it always is in practice.
fn rejected(daemon: &daemon::Daemon, error: &iii_sdk::Error) -> ComposeError {
    ComposeError::DaemonAlreadyServing {
        engine_url: daemon.engine_url.clone(),
        detail: error.to_string(),
    }
}

fn report_error(err: &ComposeError) -> i32 {
    use colored::Colorize;
    eprintln!("{} {err}", format!("error[{}]:", err.code()).red().bold());
    1
}

#[cfg(test)]
mod tests {
    use super::{
        ComposeFile, load_invocation_file, resolve_daemon_namespace, serve, unused_engine_section,
    };

    fn compose_with_namespace() -> ComposeFile {
        ComposeFile::parse(
            "namespace: orders\ncontainers:\n  api:\n    worker: path://./api\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap()
    }

    #[test]
    fn only_an_environment_engine_that_beats_the_file_one_gives_a_warning() {
        let managed = ComposeFile::parse(
            "engine: { url: 'ws://127.0.0.1:35711', workers: {} }\ncontainers: {}\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let external = compose_with_namespace();
        let set = Some("ws://127.0.0.1:35700");

        let warning = unused_engine_section(Some(&managed), true, None, set).unwrap();
        for part in [
            "III_URL is set",
            "ws://127.0.0.1:35700",
            "/srv/app/worker-compose.yaml",
            "unset III_URL",
        ] {
            assert!(warning.contains(part), "{part}: {warning}");
        }

        // The file has no engine, Compose was not asked to start one, the caller typed the
        // address, or the variable holds nothing.
        for (file, start, flag, environment) in [
            (Some(&external), true, None, set),
            (None, true, None, set),
            (Some(&managed), false, None, set),
            (Some(&managed), true, Some("ws://flag:1"), set),
            (Some(&managed), true, None, Some("  ")),
            (Some(&managed), true, None, None),
        ] {
            assert_eq!(unused_engine_section(file, start, flag, environment), None);
        }
    }

    #[test]
    fn initial_compose_namespace_is_inherited() {
        let compose = compose_with_namespace();
        assert_eq!(resolve_daemon_namespace(None, Some(&compose)), "orders");
    }

    #[test]
    fn explicit_daemon_namespace_overrides_compose_file() {
        let compose = compose_with_namespace();
        assert_eq!(
            resolve_daemon_namespace(Some("development".to_string()), Some(&compose)),
            "development"
        );
    }

    #[test]
    fn daemon_without_a_namespace_uses_default() {
        assert_eq!(
            resolve_daemon_namespace(None, None),
            crate::namespace::DEFAULT_NAMESPACE
        );
    }

    #[test]
    fn initial_compose_without_a_namespace_uses_default() {
        let compose = ComposeFile::parse(
            "containers:\n  api:\n    worker: path://./api\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();

        assert_eq!(
            resolve_daemon_namespace(None, Some(&compose)),
            crate::namespace::DEFAULT_NAMESPACE
        );
    }

    #[test]
    fn bare_compose_loads_an_existing_default_file_for_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "namespace: orders\nengine: { workers: {} }\ncontainers: {}\n",
        )
        .unwrap();

        let loaded = load_invocation_file(&path, false).unwrap();

        assert_eq!(
            loaded.and_then(|file| file.namespace).as_deref(),
            Some("orders")
        );
    }

    #[test]
    fn bare_compose_tolerates_a_missing_default_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");

        let loaded = load_invocation_file(&path, false).unwrap();

        assert!(loaded.is_none());
    }

    /// Asked of the mode alone: with `III_URL` set, a whole `serve_project` would reach for a real
    /// engine and take over what runs there.
    #[test]
    fn take_over_refuses_a_file_that_starts_its_own_engine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path, "engine: { workers: {} }\ncontainers: {}\n").unwrap();
        let file = ComposeFile::load(&path).unwrap();
        let mode = |url| super::resolve_engine_mode(Some(&file), true, url, None);

        let error = super::shares_an_engine(&mode(None)).unwrap_err();
        assert_eq!(error.code(), "TAKE_OVER_NEEDS_ENGINE");
        super::shares_an_engine(&mode(Some("ws://127.0.0.1:1"))).unwrap();
    }

    /// iii fx: refused before anything starts or waits for a name.
    #[tokio::test]
    async fn take_over_refuses_a_file_with_a_sealed_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  api: {worker: package://api, version: next}\n  vault:\n    worker: package://vault\n    version: next\n    scripts: {run: iii call sandbox::start}\n    fx: {sealed: true}\n",
        )
        .unwrap();
        // With `--no-vm` too: it takes no sealed worker out of its VM.
        for no_vm in [false, true] {
            // No engine answers there: a start would wait for it.
            let (url, path) = (Some("ws://127.0.0.1:1".to_string()), path.clone());
            let start =
                super::serve_project(url, None, path, true, false, true, vec![], None, None, None);
            let start = crate::sandbox::TEST_NO_VM.scope(no_vm, start);
            let refused = tokio::time::timeout(std::time::Duration::from_secs(5), start).await;
            let error = refused.expect("it does not wait").unwrap_err();
            assert_eq!(error.code(), "FX_SEAL_NEEDS_MANAGED_ENGINE");
            assert!(error.to_string().contains("vault"), "{error}");
        }
    }

    #[tokio::test]
    async fn take_over_refuses_to_leave_running_a_container_the_file_does_not_have() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers: { api: { worker: package://api, version: next } }\n",
        )
        .unwrap();

        let leave = vec!["htpp".to_string()];
        let error =
            super::serve_project(None, None, path, true, false, true, leave, None, None, None)
                .await
                .unwrap_err();

        assert_eq!(error.code(), "UNKNOWN_CONTAINER");
    }

    #[tokio::test]
    async fn frozen_start_checks_the_lock_before_starting_a_managed_engine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let namespace = format!("frozen-preflight-{}", uuid::Uuid::new_v4());
        std::fs::write(
            &path,
            format!(
                "namespace: {namespace}\nengine: {{ workers: {{}} }}\ncontainers:\n  state:\n    worker: package://state\n    version: next\n"
            ),
        )
        .unwrap();
        let compose_path = path.canonicalize().unwrap();
        let state = crate::state::StateStore::for_project(&namespace, &compose_path).unwrap();

        let error = serve(None, None, path, true, true, false, vec![], None)
            .await
            .unwrap_err();

        assert_eq!(error.code(), "COMPOSE_LOCK_REQUIRED");
        assert!(!state.dir().exists());
    }
}
