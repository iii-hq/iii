// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `iii` program: the command line of `iii-cli` over the engine.

use std::path::PathBuf;

use futures_util::future::BoxFuture;
use iii::{EngineBuilder, logging, workers::config::EngineConfig};
use serde_json::json;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    iii_cli::main(iii_cli::Host {
        serve: |config_path, fx_bootstrap| Box::pin(run_serve(config_path, fx_bootstrap)),
        temporary_engine,
    })
}

/// An engine of its own for `iii build`: see [`iii_cli::Host`].
fn temporary_engine(
    settings: PathBuf,
    port: u16,
) -> BoxFuture<'static, anyhow::Result<BoxFuture<'static, ()>>> {
    Box::pin(async move {
        let engine = EngineBuilder::new()
            .add_worker(
                "configuration",
                Some(json!({"adapter": {"name": "fs", "config": {"directory": settings}}})),
            )
            .add_worker(
                "iii-worker-manager",
                Some(json!({"host": "127.0.0.1", "port": port})),
            )
            .build()
            .await?;
        let mut started = Ok(());
        for worker in engine.running() {
            started = worker
                .worker
                .start_background_tasks(worker.shutdown_tx.subscribe(), worker.shutdown_tx.clone())
                .await;
            if started.is_err() {
                break;
            }
        }
        if let Err(e) = started {
            let _ = engine.destroy().await;
            return Err(e);
        }
        let stop: BoxFuture<'static, ()> = Box::pin(async move {
            let _ = engine.destroy().await;
        });
        Ok(stop)
    })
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

async fn run_serve(
    config_path: String,
    fx_bootstrap: Option<iii_sandbox_contract::FxBootstrap>,
) -> anyhow::Result<()> {
    let config_path = config_path.as_str();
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

    let mut builder = EngineBuilder::new()
        .with_config(config)
        .with_config_path(config_path);
    if let Some(bootstrap) = fx_bootstrap {
        builder = builder.with_fx_bootstrap(bootstrap);
    }
    let engine = builder.build().await?;
    if let Some(token) = iii_compose_base::operator::operator_token() {
        engine.engine().identities.set_operator(&token);
    }
    if let Err(err) = engine.serve().await {
        if let Some(code) = serve_exit_code(&err) {
            eprintln!("{err}");
            iii_compose::ps::retract_process_markers();
            std::process::exit(code);
        }
        return Err(err);
    }
    Ok(())
}

/// The exit code Compose reads to start its managed engine again: `None` for any other error.
fn serve_exit_code(err: &anyhow::Error) -> Option<i32> {
    err.is::<iii::fx::seal::listener::SealedListenerInUse>()
        .then_some(iii_compose::fx::seal::ENGINE_EXIT_SEALED_PORT_IN_USE)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_sealed_port_exits_with_the_code_compose_retries() {
        let address = "127.0.0.1:1".parse().unwrap();
        let taken = anyhow::Error::from(iii::fx::seal::listener::SealedListenerInUse(address));
        assert_eq!(
            serve_exit_code(&taken),
            Some(iii_compose::fx::seal::ENGINE_EXIT_SEALED_PORT_IN_USE)
        );
        assert_eq!(serve_exit_code(&anyhow::anyhow!("other")), None);
    }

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
}
