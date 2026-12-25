// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

mod cli;
mod cli_call;
mod cli_observe;
mod missing_function_hints;

use clap::{CommandFactory, Parser, Subcommand};
use cli_call::CallArgs;
use iii::{EngineBuilder, logging, workers::config::EngineConfig};

/// Walk the clap Command tree to find the deepest matching subcommand for the
/// given argv. Skips flags and the auto-generated `help` token (so
/// `iii help update` resolves to the same Command as `iii update --help`).
/// Falls back to the root command on miss.
fn resolve_help_target<'a>(root: &'a clap::Command, argv: &[String]) -> &'a clap::Command {
    let mut cmd = root;
    for token in argv.iter().skip(1) {
        if token.starts_with('-') || token == "help" {
            continue;
        }
        match cmd.find_subcommand(token) {
            Some(sub) => cmd = sub,
            None => break,
        }
    }
    cmd
}

/// Render a clap Command's help via clap-help, then exit.
fn print_help_and_exit(argv: &[String]) -> ! {
    let mut root = Cli::command();
    root.build();
    let target = resolve_help_target(&root, argv).clone();
    render_clap_help(target);
    std::process::exit(0);
}

/// Render a clap Command's help via clap-help with our shared styling
/// (suppress the empty author stub, surface `about` under the title, and
/// append a Commands listing because clap-help 1.x has no subcommand
/// section). Does not exit.
pub fn render_clap_help(target: clap::Command) {
    let mut printer = clap_help::Printer::new(target.clone());
    // Author line is rendered as a useless "by " stub when no author is set.
    printer.set_template("author", "");
    // Surface the command's long help under the title, else its `about`: the
    // paragraphs after a doc comment's summary are `long_about`. clap-help 1.x
    // pulls neither from the Command, so inject it manually. The Commands
    // listing keeps each subcommand's short `about`.
    if let Some(about) = target.get_long_about().or_else(|| target.get_about()) {
        printer.expander_mut().set("about", about.to_string());
        printer.set_template("introduction", "\n${about}\n");
    }
    printer.print_help();
    print_subcommands_section(&target);
}

/// Look up a subcommand on the Cli command tree by name.
pub fn cli_subcommand(name: &str) -> Option<clap::Command> {
    let mut root = Cli::command();
    root.build();
    root.find_subcommand(name).cloned()
}

/// clap-help 1.x does not render subcommand listings; print our own table.
fn print_subcommands_section(cmd: &clap::Command) {
    use colored::Colorize;
    let subs: Vec<&clap::Command> = cmd.get_subcommands().filter(|s| !s.is_hide_set()).collect();
    if subs.is_empty() {
        return;
    }
    let max_name = subs.iter().map(|s| s.get_name().len()).max().unwrap_or(0);
    println!();
    println!("{}", "Commands:".bold());
    for sub in subs {
        let name = sub.get_name();
        let mut about = sub.get_about().map(|s| s.to_string()).unwrap_or_default();
        let aliases: Vec<&str> = sub.get_visible_aliases().collect();
        if !aliases.is_empty() {
            about = format!("{about} [aliases: {}]", aliases.join(", "))
                .trim_start()
                .to_string();
        }
        let padded = format!("{:<width$}", name, width = max_name);
        if about.is_empty() {
            println!("  {}", padded.bold());
        } else {
            println!("  {}  {}", padded.bold(), about);
        }
    }
    println!();
}

#[cfg(test)]
#[allow(unused_imports)]
use cli::project::{InitArgs, ProjectAction};

#[derive(Parser, Debug)]
#[command(name = "iii", about = "Process communication engine")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Path to the config file [default: config.yaml]. When the file does
    /// not exist, `iii` offers to create it with an empty workers list (and
    /// creates it without asking in non-interactive sessions).
    // Option (not default_value) so direct engine startup can distinguish an
    // explicit file from its `config.yaml` fallback.
    #[arg(short, long)]
    config: Option<String>,

    /// Print version and exit.
    #[arg(short = 'v', long)]
    version: bool,

    /// Accepted for compatibility: iii makes no background update checks.
    #[arg(long, hide = true)]
    #[allow(dead_code)]
    no_update_check: bool,

    /// Initialize telemetry IDs and optionally emit install lifecycle events.
    #[arg(long, hide = true)]
    install_only_generate_ids: bool,

    /// Install lifecycle event type (e.g. install_succeeded, upgrade_succeeded).
    #[arg(long, hide = true, requires = "install_only_generate_ids")]
    install_event_type: Option<String>,

    /// Install lifecycle event properties as JSON.
    #[arg(long, hide = true, requires = "install_only_generate_ids")]
    install_event_properties: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Call a function on a running iii engine
    ///
    /// When the function's request schema has a stream field named `stdout` or
    /// `stderr` that the function writes, or `stdin` that it reads, the call
    /// connects it to its own stdout, stderr or stdin. Streams named `stdout`
    /// or `stderr` in the result are printed as well. The call ends once the
    /// function answered and its streams ended. `--no-follow` turns all of
    /// this off and prints the result JSON instead.
    ///
    /// While streams run, the first Ctrl+C or SIGTERM (Ctrl+Break on Windows)
    /// asks the function to stop and waits for its answer; a second one exits
    /// at once.
    ///
    /// III_CALL_DEFAULTS holds a JSON object keyed by namespace, each holding
    /// entries keyed by function id: the entry of the called function in the
    /// namespace the call resolves in (`default` without `-n`) is the base
    /// payload, and `--json` and key=value override its keys. A parent process
    /// uses it to hand a call fields that must not appear in its arguments.
    #[command(visible_aliases = ["trigger", "t"])]
    Call(CallArgs),

    /// Observe a function on a running iii engine, printing each call as JSON
    ///
    /// The engine delivers an observation for each successful call of
    /// FUNCTION_PATH that `--filter` matches. Each delivered observation is
    /// printed to stdout as one line of compact JSON: the call's input, output
    /// and caller, its ids and timings. Each line is flushed at once, and
    /// messages go to stderr, so a pipe reads observations only. While no
    /// worker hosts the function, the command says so on stderr and waits for
    /// one to register it.
    ///
    /// Delivery is best effort. When stdout is not read fast enough, an
    /// observation that waits 10 s for room is dropped, and the command says so
    /// once on stderr. Under load the engine can drop observations too.
    ///
    /// It runs until Ctrl+C or SIGTERM (exit 128 plus the signal's number),
    /// until `--timeout-ms` runs out (exit 0), or with `--once` until the first
    /// observation is printed (exit 0). With `--once`, it exits 124 when
    /// `--timeout-ms` ran out and no observation was written before the command
    /// ended. These timeout codes apply once the engine was reached. An engine that
    /// cannot be reached exits 1, also when `--timeout-ms` runs out first. An
    /// observer the engine refuses, such as one with an invalid filter,
    /// exits 1. The observer is removed on every way out. On the way out,
    /// lines already observed are still written for up to 2 s. A reader that
    /// stopped reading can lose them, and the last line can be cut off.
    ///
    /// `iii observe state::on-changed --filter '{"input.scope":{"$eq":"run"}}'`
    /// prints each change of a state scope.
    ///
    /// `iii observe cron::on-tick --args '{"expression":"0 */5 * * * * *"}' --once`
    /// waits for the next five-minute tick and exits.
    Observe(cli_observe::ObserveArgs),

    /// Build the `path://` containers of a compose file as bundles or binaries, and publish them
    ///
    /// Each container's `scripts.build` runs on this machine. A Node or Python container's
    /// directory is packed (without `node_modules/`, `.venv/`, `__pycache__/`, `.git/` and
    /// `.iii/`) into `.iii/build/<container>.tar.gz`; a Rust or Go container is compiled for each
    /// `--target` into `.iii/build/<container>-<target>.tar.gz`. With `--publish` they are
    /// published as the team's private workers, signed in with iii cloud, and `.iii/cloud/` gets
    /// the compose file and lock `iii cloud deploy` sends.
    ///
    /// `--publish` signs in with the credential `iii cloud` uses: `III_TOKEN` (an API key with
    /// the `publish` permission), else in GitHub Actions the environment's GitHub Actions key,
    /// else the `iii cloud login` session. A registry publish key still works:
    /// `REGISTRY_API_KEY`, when set, comes first, and `~/.iii/registry-api-key` last, or in
    /// place of an iii cloud that can't publish workers on its server yet.
    Build(cli::build::BuildArgs),

    /// iii cloud: sign in, plan, deploy, check and roll back (`iii cloud login | logout | whoami | plan | deploy | status | rollback | package | unpack`)
    Cloud(cli::cloud::CloudArgs),

    /// Manage iii projects (init, generate-docker)
    Project(crate::cli::project::ProjectArgs),

    /// Serve worker-compose projects or prepare their registry packages.
    ///
    /// Without `--up`, worker-compose.yaml supplies daemon defaults but no
    /// project starts. Projects are then managed through `compose::*` calls.
    /// With `--up`, the initial project also starts, together with its declared
    /// engine unless `--engine` selects an existing one.
    /// `build` downloads packages without starting an engine or worker.
    Compose(iii_compose::ComposeCli),

    /// Sign in to a worker registry, so Compose can install its private workers
    ///
    /// `login` saves a token for a registry in `~/.iii/credentials.toml` once
    /// the registry confirms it, `whoami` shows who the token belongs to, and
    /// `logout` removes it. Compose reads the saved tokens on every operation,
    /// so a running daemon needs no restart. `III_REGISTRY_TOKEN`, set on the
    /// process that runs Compose (the `iii compose` daemon, or `iii compose
    /// build`), wins over the saved token for the default registry.
    Registry(iii_registry::cli::RegistryCli),

    /// List iii processes on this machine: engines, compose daemons and
    /// workers, with the compose project each belongs to
    Ps {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },

    /// Stop iii processes by engine port, by compose project, or every
    /// orphaned worker
    Kill(cli::ps::KillArgs),

    /// Generate the committed MDX CLI reference page from this binary's
    /// clap definitions (build tooling; see scripts/generate-cli-docs.sh)
    #[command(name = "gen-cli-docs", hide = true)]
    GenDocs {
        /// Write the page to this file instead of stdout
        #[arg(long, value_name = "FILE")]
        out: Option<std::path::PathBuf>,
    },

    /// Update iii to its latest version
    Update {
        /// What to update: "self" or "iii". Omitted, iii is updated.
        #[arg(
            name = "command",
            value_name = "COMMAND",
            conflicts_with = "list_targets"
        )]
        target: Option<String>,

        /// List the targets you can pass to `iii update [COMMAND]` and exit.
        #[arg(long = "list-targets")]
        list_targets: bool,
    },
}

fn cli_usage_command_path(cli: &Cli) -> String {
    if cli.version {
        return "version".to_string();
    }
    if cli.install_only_generate_ids {
        return "install-only-generate-ids".to_string();
    }

    match &cli.command {
        // Every form (`call`, `trigger`, `t`) is counted as `call`.
        Some(Commands::Call(_)) => "call".to_string(),
        Some(Commands::Observe(_)) => "observe".to_string(),
        Some(Commands::Build(_)) => "build".to_string(),
        Some(Commands::Cloud(args)) => match args.command {
            cli::cloud::CloudCommand::Login(_) => "cloud login".to_string(),
            cli::cloud::CloudCommand::Logout(_) => "cloud logout".to_string(),
            cli::cloud::CloudCommand::Whoami(_) => "cloud whoami".to_string(),
            cli::cloud::CloudCommand::Deploy(_) => "cloud deploy".to_string(),
            cli::cloud::CloudCommand::Rollback(_) => "cloud rollback".to_string(),
            cli::cloud::CloudCommand::Plan(_) => "cloud plan".to_string(),
            cli::cloud::CloudCommand::Status(_) => "cloud status".to_string(),
            cli::cloud::CloudCommand::Package(_) => "cloud package".to_string(),
            cli::cloud::CloudCommand::Unpack(_) => "cloud unpack".to_string(),
        },
        Some(Commands::Project(args)) => match args.action {
            cli::project::ProjectAction::Init(_) => "project init".to_string(),
            cli::project::ProjectAction::GenerateDocker(_) => "project generate-docker".to_string(),
        },
        Some(Commands::Compose(args)) => match &args.command {
            Some(iii_compose::ComposeSubcommand::Build(_)) => "compose build".to_string(),
            Some(iii_compose::ComposeSubcommand::Logs(_)) => "compose logs".to_string(),
            None => "compose".to_string(),
        },
        Some(Commands::Registry(args)) => match &args.command {
            iii_registry::cli::RegistrySubcommand::Login(_) => "registry login",
            iii_registry::cli::RegistrySubcommand::Logout(_) => "registry logout",
            iii_registry::cli::RegistrySubcommand::Whoami(_) => "registry whoami",
        }
        .to_string(),
        Some(Commands::GenDocs { .. }) => "gen-cli-docs".to_string(),
        Some(Commands::Ps { .. }) => "ps".to_string(),
        Some(Commands::Kill(_)) => "kill".to_string(),
        Some(Commands::Update {
            list_targets: true, ..
        }) => "update list-targets".to_string(),
        Some(Commands::Update {
            target: Some(_), ..
        }) => "update target".to_string(),
        Some(Commands::Update { target: None, .. }) => "update".to_string(),
        None => "serve".to_string(),
    }
}

fn arm_compose_engine_lifeline() -> anyhow::Result<()> {
    use std::io::Read;

    const ENV: &str = "III_COMPOSE_ENGINE_LIFELINE_STDIN";
    if std::env::var_os(ENV).is_none() {
        return Ok(());
    }
    // This runs after the Linux process-title re-exec but before the async
    // runtime or any worker exists. Descendants must not inherit the marker or
    // consume or propagate the engine's private stdin lifeline.
    unsafe { std::env::remove_var(ENV) };
    make_stdin_non_inheritable()?;

    std::thread::Builder::new()
        .name("compose-engine-lifeline".to_string())
        .spawn(|| {
            let mut stdin = std::io::stdin().lock();
            let mut byte = [0_u8; 1];
            let code = loop {
                match stdin.read(&mut byte) {
                    Ok(0) => break 0,
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break 1,
                }
            };
            // `exit` skips the drops that remove this process's `iii ps` markers.
            iii_compose::ps::retract_process_markers();
            std::process::exit(code)
        })?;
    Ok(())
}

#[cfg(unix)]
fn make_stdin_non_inheritable() -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) };
    if flags == -1
        || unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn make_stdin_non_inheritable() -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use winapi::um::{handleapi::SetHandleInformation, winbase::HANDLE_FLAG_INHERIT};

    let stdin = std::io::stdin();
    if unsafe { SetHandleInformation(stdin.as_raw_handle().cast(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Make sure the config file exists before the engine loads it.
///
/// Missing file: on an interactive terminal, ask before writing (running
/// `iii` in the wrong directory shouldn't silently litter a config.yaml
/// there); headless sessions (containers, CI, service managers) create it
/// without asking so `iii` keeps booting unattended. Returns `false` when
/// the user declined — the caller aborts without creating anything.
fn ensure_config_file(path: &str) -> anyhow::Result<bool> {
    use std::io::{IsTerminal, Write};

    if std::path::Path::new(path).exists() {
        return Ok(true);
    }

    let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        eprint!(
            "No {} found in {}. Create it and start the engine? [Y/n] ",
            path,
            dir.display()
        );
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        let answer = answer.trim().to_lowercase();
        if !(answer.is_empty() || answer == "y" || answer == "yes") {
            return Ok(false);
        }
    }

    std::fs::write(path, EngineConfig::starter_config_yaml())
        .map_err(|e| anyhow::anyhow!("failed to create config file '{}': {}", path, e))?;
    eprintln!(
        "Created {}. Declare project workers in worker-compose.yaml and start them with `iii compose --up`.",
        path
    );
    Ok(true)
}

/// Effective config file path: the explicit `--config` value, or the
/// `config.yaml` default.
fn config_path_of(cli: &Cli) -> &str {
    cli.config.as_deref().unwrap_or("config.yaml")
}

async fn run_serve(cli: &Cli) -> anyhow::Result<()> {
    let config_path = config_path_of(cli);
    if !ensure_config_file(config_path)? {
        eprintln!(
            "Aborted. Run `iii` from your project directory, or pass --config <path> to an existing config file."
        );
        std::process::exit(1);
    }

    let config = EngineConfig::config_file(config_path)?;
    logging::init_log_from_config(Some(config_path));
    #[cfg(unix)]
    raise_nofile_limit();

    let engine = EngineBuilder::new()
        .with_config(config)
        .with_config_path(config_path)
        .build()
        .await?;
    engine.serve().await?;
    Ok(())
}

/// Raises the soft open-file limit toward the hard one. The engine holds a
/// socket per worker and per attached channel end, and macOS hands processes
/// started from a terminal a soft limit of 256, which a burst of HTTP traffic
/// (two channels per request) exhausts: accept then fails with EMFILE.
#[cfg(unix)]
fn raise_nofile_limit() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return;
    }
    let Some(target) = nofile_target(lim.rlim_cur, lim.rlim_max) else {
        return;
    };
    let raised = libc::rlimit {
        rlim_cur: target,
        ..lim
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
        tracing::info!(from = lim.rlim_cur, to = target, "Raised open file limit");
    } else {
        tracing::warn!(
            limit = lim.rlim_cur,
            error = %std::io::Error::last_os_error(),
            "Could not raise open file limit; the engine may hit EMFILE under load"
        );
    }
}

/// The soft limit to raise to, or `None` when it is already there. macOS
/// rejects a soft `RLIMIT_NOFILE` above `OPEN_MAX` (10240, see setrlimit(2))
/// even when the hard limit is unlimited.
#[cfg(unix)]
fn nofile_target(soft: libc::rlim_t, hard: libc::rlim_t) -> Option<libc::rlim_t> {
    let target = if cfg!(target_os = "macos") {
        hard.min(10_240)
    } else {
        hard
    };
    (soft < target).then_some(target)
}

fn main() -> anyhow::Result<()> {
    // Started by compose to stop its children if it dies; never a CLI call.
    #[cfg(unix)]
    if iii_compose::process::reaper::requested() {
        iii_compose::process::reaper::run();
    }
    // Started by compose's engine update to roll back a new binary that cannot; never a CLI
    // call either.
    #[cfg(unix)]
    if let Some(record) = iii_compose::engine_update::guard_requested() {
        std::process::exit(iii_compose::engine_update::run_guard(&record));
    }

    let argv: Vec<String> = std::env::args().collect();
    let cli_args = match Cli::try_parse_from(&argv) {
        Ok(c) => c,
        Err(err) => match err.kind() {
            // Intercept clap's default help output and re-render it via
            // clap-help for a friendlier layout. Call has its own dynamic
            // help (engine query) and is opted out via disable_help_flag, so
            // this only fires for root + non-call subcommands.
            clap::error::ErrorKind::DisplayHelp
            | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                print_help_and_exit(&argv);
            }
            _ => err.exit(),
        },
    };

    // Re-exec for argv[0] before creating runtime threads or recording usage.
    // Errors in compose configuration still go through its normal reporter.
    #[cfg(target_os = "linux")]
    if !cli_args.version && !cli_args.install_only_generate_ids {
        use iii_compose::process_title::{self, Role};

        let label = match &cli_args.command {
            Some(Commands::Compose(args)) if cli_args.config.is_none() => {
                iii_compose::process_namespace(args)
                    .ok()
                    .flatten()
                    .map(|namespace| (Role::Compose, namespace))
            }
            None => argv
                .first()
                .and_then(|arg0| process_title::engine_namespace(arg0))
                .map(|namespace| (Role::Engine, namespace.to_string())),
            _ => None,
        };
        if let Some((role, namespace)) = label {
            process_title::set_current(role, &namespace)?;
        }
    }

    arm_compose_engine_lifeline()?;

    run(cli_args)
}

#[tokio::main]
async fn run(cli_args: Cli) -> anyhow::Result<()> {
    // Docs generation is offline build tooling: handle it before telemetry
    // and any engine setup so the output stays deterministic.
    if let Some(Commands::GenDocs { out }) = &cli_args.command {
        cli::gen_docs::run(Cli::command(), out.as_deref())?;
        return Ok(());
    }

    cli::telemetry::record_cli_usage(&cli_usage_command_path(&cli_args));

    if cli_args.version {
        println!("{}", iii::version::current());
        return Ok(());
    }

    if cli_args.install_only_generate_ids {
        let _ = iii::workers::telemetry::environment::get_or_create_device_id();
        let _ = iii::workers::telemetry::environment::resolve_execution_context();

        if let Some(event_type) = cli_args.install_event_type.as_deref() {
            let properties = if let Some(raw) = cli_args.install_event_properties.as_deref() {
                serde_json::from_str(raw).map_err(|e| {
                    anyhow::anyhow!("invalid --install-event-properties JSON '{}': {}", raw, e)
                })?
            } else {
                serde_json::json!({})
            };
            cli::telemetry::send_install_lifecycle_event(event_type, properties).await;
        }
        return Ok(());
    }

    match &cli_args.command {
        Some(Commands::Call(args)) => match cli_call::run_call(args).await {
            Ok(()) => Ok(()),
            // exec::invoke already printed the structured JSON; exit silently.
            Err(cli_call::CallCliError::RemoteAlreadyReported) => std::process::exit(1),
            Err(cli_call::CallCliError::Usage(e)) => {
                eprintln!("Error: {e:#}");
                std::process::exit(2)
            }
            Err(cli_call::CallCliError::Interrupted(signal)) => std::process::exit(128 + signal),
            Err(cli_call::CallCliError::Other(e)) => Err(e),
        },
        Some(Commands::Observe(args)) => std::process::exit(cli_observe::run(args).await),
        Some(Commands::Build(args)) => {
            // The lock asks the registry for the builds this iii runs, as `iii compose` does:
            // without the version, `latest` resolves to builds made for iii older than 0.26.
            iii_registry::set_host_version(iii::version::current());
            std::process::exit(cli::build::run(args).await)
        }
        Some(Commands::Cloud(args)) => std::process::exit(cli::cloud::run_cloud(args).await),
        Some(Commands::Project(args)) => {
            let exit_code = cli::project::run(args.clone()).await;
            std::process::exit(exit_code);
        }
        // Compose owns its own lifecycle. Its file supplies daemon defaults;
        // an explicit --engine overrides them, and --up decides whether an
        // unoverridden engine section starts a managed engine.
        Some(Commands::Compose(args)) => {
            if cli_args.config.is_some() {
                anyhow::bail!(
                    "--config cannot be used with `iii compose`. Put managed engine settings under \
                     engine: in worker-compose.yaml, or start the external engine separately"
                );
            }
            cli::telemetry::install_compose_reporter();
            iii_compose::set_host_version(iii::version::current());
            iii_compose::engine_update::set_release_source(cli::engine_release::GithubReleases);
            #[cfg(unix)]
            if let Ok(exe) = std::env::current_exe() {
                iii_compose::process::reaper::set_program(exe, Vec::new());
            }
            let exit_code = iii_compose::run(args.clone()).await;
            std::process::exit(exit_code);
        }
        Some(Commands::Registry(args)) => {
            iii_registry::set_host_version(iii::version::current());
            let exit_code = iii_registry::cli::run(args.clone()).await;
            std::process::exit(exit_code);
        }
        Some(Commands::Ps { json }) => cli::ps::ps(*json),
        Some(Commands::Kill(args)) => std::process::exit(cli::ps::kill(args).await?),
        // Handled before telemetry above.
        Some(Commands::GenDocs { .. }) => unreachable!("gen-cli-docs returns early"),
        Some(Commands::Update {
            target,
            list_targets,
        }) => {
            if *list_targets {
                cli::update::print_targets();
                std::process::exit(0);
            }
            let exit_code = cli::handle_update(target.as_deref()).await;
            std::process::exit(exit_code);
        }
        None => run_serve(&cli_args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[cfg(unix)]
    #[test]
    fn nofile_target_raises_soft_toward_hard_and_never_lowers() {
        let cap = if cfg!(target_os = "macos") {
            10_240
        } else {
            65_536
        };
        assert_eq!(nofile_target(256, 65_536), Some(cap));
        assert_eq!(nofile_target(256, 1_024), Some(1_024));
        assert_eq!(nofile_target(1_024, 1_024), None);
        if cfg!(target_os = "macos") {
            assert_eq!(nofile_target(256, libc::RLIM_INFINITY), Some(10_240));
            assert_eq!(nofile_target(1_048_576, libc::RLIM_INFINITY), None);
        }
    }

    #[test]
    fn call_binds_streams_by_name_only() {
        for flag in ["--stdout", "--stderr", "--stdin"] {
            let parsed = Cli::try_parse_from(["iii", "call", "my::fn", flag, "data"]);
            assert!(parsed.is_err(), "{flag} parsed");
        }
        assert!(Cli::try_parse_from(["iii", "call", "my::fn", "--no-bind"]).is_err());
    }

    #[test]
    fn call_parses_with_positional_fn_path_only() {
        let cli = Cli::try_parse_from(["iii", "call", "my::fn"])
            .expect("should parse call with fn path only");
        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.function_path.as_deref(), Some("my::fn"));
                assert!(args.kv.is_empty());
                assert!(args.json.is_none());
                // Absent, not defaulted: the endpoint is resolved later so
                // `III_URL` can fill in whichever half no flag named.
                assert_eq!(args.address, None);
                assert_eq!(args.port, None);
                assert_eq!(args.timeout_ms, None);
                assert!(!args.no_follow && !args.print_result);
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn call_parses_with_kv_pairs() {
        let cli = Cli::try_parse_from(["iii", "call", "my::fn", "a=10", "b=hello"])
            .expect("should parse call with kv args");
        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.function_path.as_deref(), Some("my::fn"));
                assert_eq!(args.kv, vec!["a=10", "b=hello"]);
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn call_parses_with_json_flag() {
        let cli = Cli::try_parse_from(["iii", "call", "my::fn", "--json", r#"{"a":1}"#])
            .expect("should parse call --json");
        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.function_path.as_deref(), Some("my::fn"));
                assert_eq!(args.json.as_deref(), Some(r#"{"a":1}"#));
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn call_parses_with_json_and_kv_together() {
        let cli = Cli::try_parse_from([
            "iii",
            "call",
            "my::fn",
            "--json",
            r#"{"a":1,"b":2}"#,
            "a=99",
        ])
        .expect("should parse call with --json and kv simultaneously");
        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.function_path.as_deref(), Some("my::fn"));
                assert_eq!(args.kv, vec!["a=99"]);
                assert_eq!(args.json.as_deref(), Some(r#"{"a":1,"b":2}"#));
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn trigger_alias_parses_as_call() {
        let cli = Cli::try_parse_from(["iii", "trigger", "my::fn", "a=10"])
            .expect("should parse the trigger alias");
        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.function_path.as_deref(), Some("my::fn"));
                assert_eq!(args.kv, vec!["a=10"]);
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn t_alias_parses_with_kv_pairs() {
        let cli = Cli::try_parse_from(["iii", "t", "my::fn", "a=10", "b=hello"])
            .expect("should parse t alias with kv args");
        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.function_path.as_deref(), Some("my::fn"));
                assert_eq!(args.kv, vec!["a=10", "b=hello"]);
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn call_legacy_function_id_flag_rejected() {
        let result = Cli::try_parse_from(["iii", "call", "--function-id", "my::fn"]);
        assert!(result.is_err(), "--function-id should fail to parse");
    }

    #[test]
    fn call_legacy_payload_flag_rejected() {
        let result = Cli::try_parse_from(["iii", "call", "my::fn", "--payload", r#"{"a":1}"#]);
        assert!(result.is_err(), "--payload should fail to parse");
    }

    #[test]
    fn observe_parses_its_flags() {
        let cli = Cli::try_parse_from([
            "iii",
            "observe",
            "state::on-changed",
            "--args",
            r#"{"scope":"run"}"#,
            "--filter",
            r#"{"input.scope":{"$eq":"run"}}"#,
            "--once",
            "--timeout-ms",
            "500",
            "--engine",
            "ws://127.0.0.1:4300",
            "-n",
            "dev",
        ])
        .expect("should parse observe with every flag");
        assert_eq!(cli_usage_command_path(&cli), "observe");
        match cli.command {
            Some(Commands::Observe(args)) => {
                assert_eq!(args.function_path, "state::on-changed");
                assert_eq!(args.args, Some(serde_json::json!({ "scope": "run" })));
                assert_eq!(
                    args.filter,
                    Some(serde_json::json!({ "input.scope": { "$eq": "run" } }))
                );
                assert!(args.once);
                assert_eq!(args.timeout_ms, Some(500));
                assert_eq!(args.engine.as_deref(), Some("ws://127.0.0.1:4300"));
                assert_eq!(args.namespace.as_deref(), Some("dev"));
            }
            _ => panic!("expected Observe subcommand"),
        }
    }

    #[test]
    fn observe_without_flags_runs_until_stopped() {
        let cli = Cli::try_parse_from(["iii", "observe", "cron::on-tick"])
            .expect("should parse observe with a function path only");
        match cli.command {
            Some(Commands::Observe(args)) => {
                assert_eq!(args.function_path, "cron::on-tick");
                assert!(args.args.is_none() && args.filter.is_none());
                assert!(!args.once);
                assert_eq!(args.timeout_ms, None);
                assert!(args.engine.is_none() && args.namespace.is_none());
            }
            _ => panic!("expected Observe subcommand"),
        }
    }

    /// Each is refused by clap before anything connects, with its usage exit
    /// code 2. `--address` and `--port` are deprecated on `call` and were never
    /// offered here.
    #[test]
    fn observe_usage_errors_exit_2() {
        for argv in [
            &["iii", "observe"][..],
            &["iii", "observe", "a::b", "--args", "{not json"],
            &["iii", "observe", "a::b", "--filter", "[1]"],
            &["iii", "observe", "a::b", "--port", "49134"],
        ] {
            let error = Cli::try_parse_from(argv).expect_err("should not parse");
            assert_eq!(error.exit_code(), 2, "{argv:?}: {error}");
        }
    }

    #[test]
    fn no_subcommand_falls_through_to_serve() {
        let cli = Cli::try_parse_from(["iii"]).expect("should parse with no subcommand");
        assert!(cli.command.is_none());
        assert_eq!(cli_usage_command_path(&cli), "serve");
    }

    #[test]
    fn version_flag_works_globally() {
        let cli = Cli::try_parse_from(["iii", "--version"]).expect("should parse --version");
        assert!(cli.version);
        assert_eq!(cli_usage_command_path(&cli), "version");
    }

    #[test]
    fn use_default_config_is_no_longer_a_flag() {
        // `--use-default-config` was removed: `iii` now creates config.yaml
        // when it's missing, so a file-less mode flag has nothing to do and
        // only bypassed the config.yaml setup (worker add, reload watcher).
        let result = Cli::try_parse_from(["iii", "--use-default-config"]);
        assert!(
            result.is_err(),
            "--use-default-config should no longer parse"
        );
    }

    #[test]
    fn cli_usage_command_path_covers_cloud_commands() {
        let cli = Cli::try_parse_from(["iii", "cloud", "deploy", "--env", "production"])
            .expect("should parse cloud deploy");
        assert_eq!(cli_usage_command_path(&cli), "cloud deploy");
        for command in ["login", "logout", "whoami", "rollback"] {
            let cli = Cli::try_parse_from(["iii", "cloud", command]).expect("should parse");
            assert_eq!(cli_usage_command_path(&cli), format!("cloud {command}"));
        }
    }

    #[test]
    fn cli_usage_command_path_covers_registry_commands() {
        for (command, path) in [
            ("login", "registry login"),
            ("logout", "registry logout"),
            ("whoami", "registry whoami"),
        ] {
            let cli = Cli::try_parse_from(["iii", "registry", command])
                .expect("should parse registry subcommand");
            assert_eq!(cli_usage_command_path(&cli), path);
        }
    }

    #[test]
    fn registry_login_never_takes_the_token_as_an_argument() {
        for argv in [
            &["iii", "registry", "login", "wdt_secret"][..],
            &["iii", "registry", "login", "--token", "wdt_secret"],
            &[
                "iii",
                "registry",
                "login",
                "--registry",
                "https://r.example",
                "wdt_secret",
            ],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
        assert!(Cli::try_parse_from(["iii", "registry", "login", "--token-stdin"]).is_ok());
    }

    #[test]
    fn cli_usage_command_path_covers_update_modes() {
        let cli =
            Cli::try_parse_from(["iii", "update", "self"]).expect("should parse update target");
        assert_eq!(cli_usage_command_path(&cli), "update target");

        let cli = Cli::try_parse_from(["iii", "update", "--list-targets"])
            .expect("should parse update --list-targets");
        assert_eq!(cli_usage_command_path(&cli), "update list-targets");
    }

    #[test]
    fn cli_usage_command_path_does_not_capture_call_function_id() {
        let cli =
            Cli::try_parse_from(["iii", "call", "orders::charge"]).expect("should parse call");
        assert_eq!(cli_usage_command_path(&cli), "call");
    }

    #[test]
    fn cli_usage_command_path_records_every_alias_as_call() {
        for alias in ["call", "trigger", "t"] {
            let cli = Cli::try_parse_from(["iii", alias, "orders::charge"])
                .unwrap_or_else(|e| panic!("should parse {alias}: {e}"));
            assert_eq!(cli_usage_command_path(&cli), "call", "{alias}");
        }
    }

    /// "trigger" appears in the CLI's help only as an alias of `call` (F4):
    /// no command's about text and no argument's help uses the word.
    #[test]
    fn help_text_says_trigger_only_as_an_alias() {
        fn walk(command: &clap::Command, path: &str, hits: &mut Vec<String>) {
            let texts = [command.get_about(), command.get_long_about()]
                .into_iter()
                .flatten()
                .map(|text| (path.to_string(), text.to_string()))
                .chain(command.get_arguments().flat_map(|arg| {
                    [arg.get_help(), arg.get_long_help()]
                        .into_iter()
                        .flatten()
                        .map(move |text| (format!("{path} --{}", arg.get_id()), text.to_string()))
                }));
            for (at, text) in texts {
                if text.to_lowercase().contains("trigger") {
                    hits.push(format!("{at}: {text}"));
                }
            }
            for sub in command.get_subcommands() {
                walk(sub, &format!("{path} {}", sub.get_name()), hits);
            }
        }

        let mut hits = Vec::new();
        walk(&Cli::command(), "iii", &mut hits);
        assert!(hits.is_empty(), "help text says trigger: {hits:#?}");
    }

    #[test]
    fn call_lists_trigger_and_t_as_visible_aliases() {
        let call = cli_subcommand("call").expect("call subcommand");
        let aliases: Vec<&str> = call.get_visible_aliases().collect();
        assert_eq!(aliases, ["trigger", "t"]);
        assert_eq!(
            cli_subcommand("trigger").map(|c| c.get_name().to_string()),
            Some("call".to_string())
        );
    }

    #[test]
    fn console_is_no_longer_a_subcommand() {
        // `iii console` only printed a notice pointing to the console in ADE.
        // The stub is gone, so `iii console` should now fail to parse.
        let result = Cli::try_parse_from(["iii", "console"]);
        assert!(
            result.is_err(),
            "\"console\" should no longer be a valid subcommand"
        );
    }

    #[test]
    fn create_is_no_longer_a_subcommand() {
        // `iii create` was removed in favor of `iii project init --template`.
        // Bare `iii create` should now fail to parse.
        let result = Cli::try_parse_from(["iii", "create"]);
        assert!(
            result.is_err(),
            "\"create\" should no longer be a valid subcommand"
        );
    }

    #[test]
    fn cloud_deploy_parses_its_flags() {
        let cli = Cli::try_parse_from([
            "iii",
            "cloud",
            "deploy",
            "--env",
            "staging",
            "--project",
            "web",
            "--team",
            "acme",
            "--dir",
            "services/web",
            "--wait",
            "--confirm",
            "--cloud-url",
            "http://127.0.0.1:1",
        ])
        .expect("should parse cloud deploy");
        let Some(Commands::Cloud(args)) = cli.command else {
            panic!("expected Cloud subcommand")
        };
        let cli::cloud::CloudCommand::Deploy(deploy) = args.command else {
            panic!("expected deploy")
        };
        assert_eq!(deploy.env.as_deref(), Some("staging"));
        assert_eq!(deploy.team.as_deref(), Some("acme"));
        assert_eq!(deploy.dir, Some(std::path::PathBuf::from("services/web")));
        assert!(deploy.wait && deploy.confirm);
        assert_eq!(deploy.cloud.cloud_url, "http://127.0.0.1:1");
        assert!(Cli::try_parse_from(["iii", "cloud", "deploy", "--env", "x"]).is_ok());
        for old in ["login", "logout", "whoami"] {
            assert!(
                Cli::try_parse_from(["iii", old]).is_err(),
                "iii {old} moved under iii cloud"
            );
            assert!(Cli::try_parse_from(["iii", "cloud", old]).is_ok());
        }
        assert!(
            Cli::try_parse_from(["iii", "cloud", "deploy"]).is_ok(),
            "--env is optional: an API key names its environment"
        );
        // A commit is read from GitHub, a folder is sent: one or the other.
        assert!(
            Cli::try_parse_from([
                "iii", "cloud", "deploy", "--env", "x", "--commit", "abc1234", "--dir", "."
            ])
            .is_err()
        );
    }

    #[test]
    fn cloud_plan_status_package_and_unpack_parse_their_flags() {
        let parse = |args: &[&str]| {
            let mut all = vec!["iii", "cloud"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all).map(|cli| match cli.command {
                Some(Commands::Cloud(args)) => args.command,
                _ => panic!("expected Cloud subcommand"),
            })
        };
        let cli::cloud::CloudCommand::Plan(plan) = parse(&[
            "plan",
            "--env",
            "staging",
            "--dir",
            "app",
            "--manifest",
            "a.yaml",
            "--json",
        ])
        .unwrap() else {
            panic!("expected plan")
        };
        assert_eq!(plan.env.as_deref(), Some("staging"));
        assert_eq!(plan.dir, Some(std::path::PathBuf::from("app")));
        assert_eq!(plan.manifest.as_deref(), Some("a.yaml"));
        assert!(plan.json);
        assert!(parse(&["plan"]).is_ok(), "the branch head is the default");
        assert!(parse(&["plan", "--commit", "abc1234", "--dir", "."]).is_err());
        assert!(parse(&["plan", "--commit", "xyz"]).is_err());
        assert!(
            parse(&[
                "plan",
                "--upload",
                "9f8e7d6c-5b4a-4c3d-8e2f-1a0b9c8d7e6f",
                "--dir",
                "."
            ])
            .is_err()
        );

        let cli::cloud::CloudCommand::Status(status) = parse(&["status", "#45", "--json"]).unwrap()
        else {
            panic!("expected status")
        };
        assert_eq!(format!("{:?}", status.deployment), "Some(Number(45))");
        assert!(
            parse(&["status"]).is_ok(),
            "the newest deployment is the default"
        );
        assert!(parse(&["status", "1f0c2b9a-5b1d-4e7a-9c3f-2d6b8a1e4f90"]).is_ok());
        assert!(parse(&["status", "latest"]).is_err());

        let cli::cloud::CloudCommand::Package(package) =
            parse(&["package", "--dir", "app", "--output-file", "../app.tar.gz"]).unwrap()
        else {
            panic!("expected package")
        };
        assert_eq!(package.dir, Some(std::path::PathBuf::from("app")));
        assert!(package.output_file.is_some() && !package.json);

        let digest = "a".repeat(64);
        let cli::cloud::CloudCommand::Unpack(unpack) = parse(&[
            "unpack",
            "--file",
            "app.tar.gz",
            "--digest",
            &digest,
            "--dir",
            "../restored",
        ])
        .unwrap() else {
            panic!("expected unpack")
        };
        assert_eq!(unpack.digest, format!("sha256:{digest}"));
        assert!(parse(&["unpack", "--file", "f", "--digest", "abc", "--dir", "d"]).is_err());
        assert!(parse(&["unpack", "--file", "f", "--dir", "d"]).is_err());

        // A preview only reads: it neither asks nor follows.
        assert!(parse(&["rollback", "--preview", "--json"]).is_ok());
        assert!(parse(&["rollback", "--preview", "--yes"]).is_err());
        assert!(parse(&["rollback", "--preview", "--wait"]).is_err());
    }

    #[test]
    fn cloud_rollback_parses_its_flags() {
        let cli = Cli::try_parse_from([
            "iii",
            "cloud",
            "rollback",
            "#45",
            "--env",
            "production",
            "--wait",
            "--timeout",
            "10m",
            "--json",
            "--yes",
        ])
        .expect("should parse cloud rollback");
        let Some(Commands::Cloud(args)) = cli.command else {
            panic!("expected Cloud subcommand")
        };
        let cli::cloud::CloudCommand::Rollback(rollback) = args.command else {
            panic!("expected rollback")
        };
        assert_eq!(rollback.deployment, Some(45));
        assert_eq!(rollback.env.as_deref(), Some("production"));
        assert!(rollback.wait && rollback.json && rollback.yes);
        assert_eq!(rollback.timeout, std::time::Duration::from_secs(600));
        assert!(
            Cli::try_parse_from(["iii", "cloud", "rollback"]).is_ok(),
            "the deployment is optional: the newest earlier one"
        );
    }

    #[test]
    fn update_parses_with_target() {
        let cli = Cli::try_parse_from(["iii", "update", "self"])
            .expect("should parse update with target");
        match cli.command {
            Some(Commands::Update {
                target,
                list_targets,
            }) => {
                assert_eq!(target.as_deref(), Some("self"));
                assert!(!list_targets);
            }
            _ => panic!("expected Update subcommand"),
        }
    }

    #[test]
    fn update_parses_without_target() {
        let cli =
            Cli::try_parse_from(["iii", "update"]).expect("should parse update without target");
        match cli.command {
            Some(Commands::Update {
                target,
                list_targets,
            }) => {
                assert!(target.is_none());
                assert!(!list_targets);
            }
            _ => panic!("expected Update subcommand"),
        }
    }

    #[test]
    fn update_parses_with_list_targets_flag() {
        let cli = Cli::try_parse_from(["iii", "update", "--list-targets"])
            .expect("should parse update --list-targets");
        match cli.command {
            Some(Commands::Update {
                target,
                list_targets,
            }) => {
                assert!(target.is_none());
                assert!(list_targets);
            }
            _ => panic!("expected Update subcommand"),
        }
    }

    #[test]
    fn update_target_and_list_targets_conflict() {
        let result = Cli::try_parse_from(["iii", "update", "self", "--list-targets"]);
        assert!(
            result.is_err(),
            "--list-targets should conflict with positional target"
        );
    }

    #[test]
    fn start_is_not_a_valid_subcommand() {
        let result = Cli::try_parse_from(["iii", "start"]);
        assert!(
            result.is_err(),
            "\"start\" should not be a valid subcommand (engine runs via default serve mode)"
        );
    }

    #[test]
    fn no_update_check_flag_works_globally() {
        let cli = Cli::try_parse_from(["iii", "--no-update-check"])
            .expect("should parse --no-update-check");
        assert!(cli.no_update_check);
        assert!(cli.command.is_none());
    }

    #[test]
    fn no_update_check_flag_works_with_subcommand() {
        let cli = Cli::try_parse_from(["iii", "--no-update-check", "cloud", "whoami"])
            .expect("should parse --no-update-check with subcommand");
        assert!(cli.no_update_check);
        assert!(matches!(cli.command, Some(Commands::Cloud(_))));
    }

    #[test]
    fn hidden_install_only_generate_ids_parses() {
        let cli = Cli::try_parse_from(["iii", "--install-only-generate-ids"])
            .expect("should parse hidden install-only flag");
        assert!(cli.install_only_generate_ids);
    }

    #[test]
    fn hidden_install_event_fields_parse() {
        let cli = Cli::try_parse_from([
            "iii",
            "--install-only-generate-ids",
            "--install-event-type",
            "install_succeeded",
            "--install-event-properties",
            r#"{"target_binary":"iii"}"#,
        ])
        .expect("should parse hidden install event flags");
        assert_eq!(cli.install_event_type.as_deref(), Some("install_succeeded"));
        assert_eq!(
            cli.install_event_properties.as_deref(),
            Some(r#"{"target_binary":"iii"}"#)
        );
    }

    #[test]
    fn update_iii_cli_target_is_accepted() {
        // Users with old iii-cli may type "iii update iii-cli" — this must
        // parse successfully (the handler treats it as self-update).
        let cli = Cli::try_parse_from(["iii", "update", "iii-cli"])
            .expect("should parse 'update iii-cli' for backward compat");
        match cli.command {
            Some(Commands::Update {
                target,
                list_targets: _,
            }) => {
                assert_eq!(target.as_deref(), Some("iii-cli"));
            }
            _ => panic!("expected Update subcommand"),
        }
    }

    #[test]
    fn error_messages_do_not_contain_iii_cli() {
        // Read the error.rs source and verify it never references "iii-cli" in user-facing strings.
        // This is a compile-time / source-level regression check.
        let error_source = include_str!("cli/error.rs");
        assert!(
            !error_source.contains("iii-cli"),
            "error.rs should not contain 'iii-cli' references — the binary is now 'iii'"
        );
    }

    /// Bare `iii compose` stays the daemon command. Project lifecycle actions
    /// remain `compose::*` calls; `build` only prepares local packages.
    #[test]
    fn compose_mounts_as_a_single_command() {
        let cli = Cli::try_parse_from(["iii", "compose"]).expect("should parse compose");
        assert_eq!(cli_usage_command_path(&cli), "compose");
        match cli.command {
            Some(Commands::Compose(args)) => {
                assert!(args.engine.is_none());
                assert!(args.ns.is_none());
                assert!(args.command.is_none());
            }
            _ => panic!("expected Compose subcommand"),
        }
    }

    #[test]
    fn compose_build_has_its_own_telemetry_path() {
        let cli =
            Cli::try_parse_from(["iii", "compose", "build"]).expect("should parse compose build");
        assert_eq!(cli_usage_command_path(&cli), "compose build");
        match cli.command {
            Some(Commands::Compose(args)) => {
                assert!(matches!(
                    args.command,
                    Some(iii_compose::ComposeSubcommand::Build(_))
                ));
            }
            _ => panic!("expected Compose subcommand"),
        }
    }

    /// The flags that survived say where the daemon runs and which namespace
    /// it answers in, not what it does. They are parsed here and resolved in
    /// the crate.
    #[test]
    fn compose_carries_its_placement_flags() {
        let cli = Cli::try_parse_from(["iii", "compose", "-n", "dev", "--engine", "ws://host:1"])
            .expect("should parse a placed compose");
        assert_eq!(cli_usage_command_path(&cli), "compose");
        match cli.command {
            Some(Commands::Compose(args)) => {
                assert_eq!(args.ns.as_deref(), Some("dev"));
                assert_eq!(args.engine.as_deref(), Some("ws://host:1"));
            }
            _ => panic!("expected Compose subcommand"),
        }
    }

    /// A word that is not a subcommand must fail rather than be swallowed as a
    /// stray argument: `iii compose down` doing nothing quietly is the failure
    /// mode this guards. Starting the initial project is a flag, not an
    /// exception to this rule.
    #[test]
    fn a_word_that_is_not_a_subcommand_does_not_parse() {
        for removed in [
            ["iii", "compose", "up"],
            ["iii", "compose", "down"],
            ["iii", "compose", "validate"],
        ] {
            assert!(
                Cli::try_parse_from(removed).is_err(),
                "{removed:?} should not parse"
            );
        }
    }

    /// The one step that cannot be a `compose::*` call: a daemon has to exist
    /// before a call can reach it.
    #[test]
    fn compose_up_reaches_the_flag() {
        let cli =
            Cli::try_parse_from(["iii", "compose", "--up", "-n", "dev"]).expect("should parse");
        match cli.command {
            Some(Commands::Compose(args)) => {
                assert_eq!(args.ns.as_deref(), Some("dev"));
                assert!(args.up, "--up should reach the compose arguments");
            }
            _ => panic!("expected Compose subcommand"),
        }
    }

    /// The call aliases share the top-level argument space with every
    /// subcommand, so a new one must not shadow them.
    #[test]
    fn compose_does_not_shadow_the_trigger_alias() {
        let cli = Cli::try_parse_from(["iii", "trigger", "compose::up", "id=host-a"])
            .expect("trigger should still parse");
        assert_eq!(cli_usage_command_path(&cli), "call");
    }

    #[test]
    fn project_init_parses() {
        let cli =
            Cli::try_parse_from(["iii", "project", "init"]).expect("should parse project init");
        assert_eq!(cli_usage_command_path(&cli), "project init");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::Init(_) => {}
                _ => panic!("expected Init action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn project_init_with_positional_name_parses() {
        let cli = Cli::try_parse_from(["iii", "project", "init", "myapp"])
            .expect("should parse project init <name>");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::Init(init) => {
                    assert_eq!(init.name.as_deref(), Some("myapp"));
                    assert!(init.directory.is_none());
                }
                _ => panic!("expected Init action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn project_init_with_directory_parses() {
        let cli = Cli::try_parse_from(["iii", "project", "init", "--directory", "myapp"])
            .expect("should parse project init --directory");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::Init(init) => assert_eq!(init.directory.as_deref(), Some("myapp")),
                _ => panic!("expected Init action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn project_init_with_docker_flag_parses() {
        let cli = Cli::try_parse_from(["iii", "project", "init", "--docker"])
            .expect("should parse project init --docker");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::Init(init) => assert!(init.docker),
                _ => panic!("expected Init action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn project_generate_docker_parses() {
        let cli = Cli::try_parse_from(["iii", "project", "generate-docker"])
            .expect("should parse project generate-docker");
        assert_eq!(cli_usage_command_path(&cli), "project generate-docker");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::GenerateDocker(_) => {}
                _ => panic!("expected GenerateDocker action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn project_init_with_template_parses() {
        let cli = Cli::try_parse_from(["iii", "project", "init", "--template", "node-pdfkit"])
            .expect("should parse project init --template");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::Init(init) => {
                    assert_eq!(init.template.as_deref(), Some("node-pdfkit"));
                    assert!(!init.skip_iii);
                }
                _ => panic!("expected Init action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn project_init_template_full_arg_set_parses() {
        let cli = Cli::try_parse_from([
            "iii",
            "project",
            "init",
            "--template",
            "node-pdfkit",
            "--directory",
            "myapp",
            "--skip-iii",
        ])
        .expect("should parse full template arg set");
        match cli.command {
            Some(Commands::Project(args)) => match args.action {
                ProjectAction::Init(init) => {
                    assert_eq!(init.template.as_deref(), Some("node-pdfkit"));
                    assert_eq!(init.directory.as_deref(), Some("myapp"));
                    assert!(init.skip_iii);
                }
                _ => panic!("expected Init action"),
            },
            _ => panic!("expected Project subcommand"),
        }
    }

    #[test]
    fn config_flag_is_not_global_on_subcommands() {
        // After dropping global=true, the engine config flags should only
        // be parseable before a subcommand. A trailing --config on a
        // subcommand that doesn't define the flag itself must error.
        let result = Cli::try_parse_from(["iii", "project", "init", "--config", "foo.yaml"]);
        assert!(
            result.is_err(),
            "--config after a subcommand should no longer parse globally"
        );
    }

    #[test]
    fn config_flag_still_works_before_subcommand() {
        let cli = Cli::try_parse_from(["iii", "--config", "foo.yaml", "compose", "--up"])
            .expect("config before subcommand should still parse");
        assert_eq!(cli.config.as_deref(), Some("foo.yaml"));
    }

    #[test]
    fn compose_uses_the_root_engine_config_selection() {
        let explicit =
            Cli::try_parse_from(["iii", "--config", "custom.yaml", "compose", "--up"]).unwrap();
        let default = Cli::try_parse_from(["iii", "compose", "--up"]).unwrap();

        assert_eq!(config_path_of(&explicit), "custom.yaml");
        assert_eq!(config_path_of(&default), "config.yaml");
    }

    #[test]
    fn call_parses_namespace_flag_alongside_kv_pairs() {
        let cli = Cli::try_parse_from([
            "iii",
            "call",
            "compose::up",
            "--namespace",
            "host-a",
            "container=api",
        ])
        .expect("should parse call --namespace");

        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.namespace.as_deref(), Some("host-a"));
                assert_eq!(args.function_path.as_deref(), Some("compose::up"));
                assert_eq!(args.kv, vec!["container=api".to_string()]);
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn compose_add_parses_repeated_worker_arguments() {
        let cli = Cli::try_parse_from([
            "iii",
            "call",
            "-n",
            "dev",
            "compose::add",
            "worker=database",
            "worker=web",
        ])
        .expect("compose::add should parse repeated workers");

        match cli.command {
            Some(Commands::Call(args)) => {
                assert_eq!(args.namespace.as_deref(), Some("dev"));
                assert_eq!(args.function_path.as_deref(), Some("compose::add"));
                assert_eq!(args.kv, vec!["worker=database", "worker=web"]);
            }
            _ => panic!("expected Call subcommand"),
        }
    }

    #[test]
    fn call_without_the_flag_carries_no_namespace() {
        let cli = Cli::try_parse_from(["iii", "call", "state::get", "key=a"])
            .expect("should parse a plain call");
        match cli.command {
            Some(Commands::Call(args)) => assert!(args.namespace.is_none()),
            _ => panic!("expected Call subcommand"),
        }
    }
}
