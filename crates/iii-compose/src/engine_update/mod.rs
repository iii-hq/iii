// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `compose::engine-check` and `compose::engine-update`: the daemon replaces the `iii` binary
//! it runs, and the engine it manages, with another release, then restarts on it.
//!
//! The update never leaves the project without a working engine:
//!
//! 1. The old daemon saves the binary, the compose file and the lock, downloads and checks the
//!    new release, prepares the workers that need a new version for it, writes the new file and
//!    lock, and records all of it in `engine-update.json`.
//! 2. It stops the project and its engine as a signal would, swaps the binary in place, starts a
//!    guard from its saved copy, and `exec`s the new binary under the same pid: a supervisor sees
//!    the same process, and a `nohup` run keeps its output.
//! 3. The new binary reads the record before it starts anything. It counts its attempts, so a
//!    crash loop under systemd or launchd rolls back by itself, then starts the project and waits
//!    for every worker that was ready before the update.
//! 4. Any failure puts the old binary, file and lock back and `exec`s the old binary, which
//!    finishes the operation as rolled back. The guard does the same for a new binary that dies
//!    before it reads the record, or hangs, and starts the old daemon itself when nothing else
//!    will.

mod check;
mod guard;
pub mod record;
pub mod release;
mod restart;
mod trial;
mod update;

use std::{path::PathBuf, time::Duration};

pub(crate) use check::check as engine_check;
pub use check::{EngineCheck, WorkerCheck, WorkerStatus};
pub use guard::{ENV as GUARD_ENV, requested as guard_requested, run as run_guard};
pub use release::{EngineRelease, ReleaseAsset, ReleaseError, ReleaseSource, set_release_source};
pub(crate) use restart::after_serve;
pub(crate) use trial::{Resume, finish_rolled_back, on_startup, resume, spawn_verification};
pub(crate) use update::{accept, run};

/// The first iii that can update itself from here. An older target would not read the record
/// after the restart, so the update could only end in the guard's rollback.
///
/// This is the release that ships the engine update; until a stable one exists, every check
/// answers `can_update: false`.
pub const MINIMUM_SELF_UPDATE_VERSION: &str = "0.28.0";

/// How long the new engine waits for the workers that ran before.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the new binary has, from the swap, to start verifying.
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(90);
/// How many starts of the new binary a supervisor gets before it rolls back.
pub const MAX_ATTEMPTS: u32 = 3;

/// The progress phases of an engine update, in order.
pub mod phase {
    pub const SAVING: &str = "saving";
    pub const DOWNLOADING: &str = crate::operation::DOWNLOADING_PHASE;
    pub const VERIFYING_DOWNLOAD: &str = "verifying-download";
    pub const UPDATING: &str = "updating";
    pub const UPDATED: &str = "updated";
    pub const RESTARTING: &str = "restarting";
    pub const VERIFYING: &str = "verifying";
    pub const READY: &str = "ready";
    pub const ROLLING_BACK: &str = "rolling-back";
    pub const WARNING: &str = "warning";
}

/// The container `downloading` names for the engine's own binary.
pub const ENGINE_CONTAINER: &str = "iii";

/// Whether this daemon can replace and restart its engine, and if not, why.
#[derive(Debug, Clone)]
pub(crate) struct Management {
    pub exe_path: Option<PathBuf>,
    /// `None` when it can; the sentence otherwise.
    pub unmanaged: Option<String>,
    pub manual_command: Option<String>,
}

impl Management {
    pub fn of(daemon: &crate::daemon::Daemon) -> Self {
        let exe_path = std::env::current_exe()
            .ok()
            .map(|path| path.canonicalize().unwrap_or(path));
        let owns_engine = matches!(
            daemon.engine_policy(),
            crate::daemon::EnginePolicy::Managed { .. }
        );
        Self::classify(exe_path, owns_engine, writable)
    }

    /// The decision, apart from the process it is made in.
    pub fn classify(
        exe_path: Option<PathBuf>,
        owns_engine: bool,
        writable: impl Fn(&std::path::Path) -> bool,
    ) -> Self {
        let installer = exe_path.as_deref().and_then(installer);
        let manual_command = match (&exe_path, installer) {
            (_, Some(Installer::Homebrew)) => Some("brew upgrade iii".to_string()),
            (Some(path), _) if Some(path.as_path()) == managed_install().as_deref() => {
                Some("iii update".to_string())
            }
            _ => None,
        };
        let unmanaged = if !owns_engine {
            Some(
                "This daemon connects to an engine it did not start; update that engine where it \
                 runs."
                    .to_string(),
            )
        } else if cfg!(windows) {
            Some("Updating the engine from here isn't supported on Windows yet.".to_string())
        } else {
            match (&exe_path, installer) {
                (None, _) => Some("This daemon cannot tell where its iii binary is.".to_string()),
                (Some(_), Some(Installer::Homebrew)) => Some(
                    "iii was installed by Homebrew; update it with brew upgrade iii.".to_string(),
                ),
                (Some(_), Some(Installer::Nix)) => Some(
                    "iii was installed by Nix; update it through your Nix configuration."
                        .to_string(),
                ),
                (Some(path), None) if !writable(path) => Some(format!(
                    "iii is installed at {}, which this user cannot replace.",
                    path.display()
                )),
                (Some(_), None) => None,
            }
        };
        Self {
            exe_path,
            unmanaged,
            manual_command,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Installer {
    Homebrew,
    Nix,
}

fn installer(path: &std::path::Path) -> Option<Installer> {
    let text = path.to_string_lossy();
    if text.contains("/Cellar/") || text.starts_with("/opt/homebrew/") {
        Some(Installer::Homebrew)
    } else if text.starts_with("/nix/store/") {
        Some(Installer::Nix)
    } else {
        None
    }
}

/// Where `iii update` and the installer put iii: `~/.local/bin/iii`.
fn managed_install() -> Option<PathBuf> {
    let path = dirs::home_dir()?.join(".local").join("bin").join("iii");
    Some(path.canonicalize().unwrap_or(path))
}

/// Whether this user can replace `path`: rename another file over it, which takes its
/// directory. (Asking about the file itself answers `ETXTBSY` for a binary that runs.)
fn writable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        path.parent().is_some_and(|dir| {
            nix::unistd::access(
                dir,
                nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK,
            )
            .is_ok()
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// `version` as semver, without a leading `v`.
pub(crate) fn parse_version(version: &str) -> Option<semver::Version> {
    semver::Version::parse(version.trim().trim_start_matches('v')).ok()
}

/// The version of the running binary.
pub(crate) fn current_version() -> String {
    crate::host_version()
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_string()
}

/// Why `target` can't be installed from `current`, if it can't: up to date, or older than self
/// update. `explicit` is whether the caller named it.
pub(crate) fn refusal(current: &str, target: &str, explicit: bool) -> Option<crate::ComposeError> {
    let (Some(running), Some(wanted)) = (parse_version(current), parse_version(target)) else {
        return (current == target).then(|| crate::ComposeError::EngineUpToDate {
            version: current.to_string(),
        });
    };
    let minimum = parse_version(MINIMUM_SELF_UPDATE_VERSION).expect("a valid minimum");
    if wanted == running || (!explicit && wanted < running) {
        return Some(crate::ComposeError::EngineUpToDate {
            version: current.to_string(),
        });
    }
    if wanted < minimum {
        return Some(crate::ComposeError::EngineVersionUnsupported {
            version: target.to_string(),
            minimum: MINIMUM_SELF_UPDATE_VERSION.to_string(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_daemon_that_did_not_start_its_engine_does_not_update_it() {
        let management = Management::classify(Some("/home/u/bin/iii".into()), false, |_| true);
        assert!(
            management
                .unmanaged
                .as_deref()
                .is_some_and(|reason| reason.contains("did not start")),
            "{management:?}"
        );
    }

    #[test]
    fn package_managers_and_read_only_paths_keep_their_own_updates() {
        let brew = Management::classify(
            Some("/opt/homebrew/Cellar/iii/0.28.0/bin/iii".into()),
            true,
            |_| true,
        );
        assert_eq!(brew.manual_command.as_deref(), Some("brew upgrade iii"));
        assert!(brew.unmanaged.unwrap().contains("Homebrew"));

        let nix = Management::classify(Some("/nix/store/abc-iii/bin/iii".into()), true, |_| true);
        assert!(nix.unmanaged.unwrap().contains("Nix"));
        assert_eq!(nix.manual_command, None);

        let root = Management::classify(Some("/usr/local/bin/iii".into()), true, |_| false);
        assert!(
            root.unmanaged
                .unwrap()
                .contains("/usr/local/bin/iii, which this user cannot replace")
        );
        assert_eq!(root.manual_command, None, "a custom path has no command");
    }

    #[test]
    fn a_writable_binary_of_a_managed_engine_is_updated_here() {
        let custom = Management::classify(Some("/home/u/tools/iii".into()), true, |path| {
            path == Path::new("/home/u/tools/iii")
        });
        assert_eq!(custom.unmanaged, None);
        assert_eq!(custom.manual_command, None);
        assert_eq!(
            custom.exe_path.as_deref(),
            Some(Path::new("/home/u/tools/iii"))
        );

        if let Some(installed) = managed_install() {
            let managed = Management::classify(Some(installed), true, |_| true);
            assert_eq!(managed.manual_command.as_deref(), Some("iii update"));
        }
    }

    #[test]
    fn a_target_is_refused_when_it_is_running_or_older_than_self_update() {
        assert!(matches!(
            refusal("0.28.1", "0.28.1", true),
            Some(crate::ComposeError::EngineUpToDate { .. })
        ));
        assert!(matches!(
            refusal("0.28.2", "0.28.1", false),
            Some(crate::ComposeError::EngineUpToDate { .. })
        ));
        assert!(
            refusal("0.28.2", "0.28.1", true).is_none(),
            "an older release named explicitly is installed"
        );
        assert!(matches!(
            refusal("0.27.1", "0.27.2", true),
            Some(crate::ComposeError::EngineVersionUnsupported { .. })
        ));
        assert!(refusal("0.28.0", "0.28.1", false).is_none());
        assert!(refusal("0.28.0-rc.2", "0.28.0", false).is_none());
    }
}
