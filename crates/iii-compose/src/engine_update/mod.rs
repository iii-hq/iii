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
//!    before it reads the record, or hangs. It starts the old daemon itself only when no
//!    supervisor runs it and nobody stopped it; otherwise it ends the update in the record and
//!    leaves the daemon to its supervisor, or stopped.

mod check;
mod guard;
pub mod record;
pub mod release;
mod restart;
mod trial;
mod update;

use std::{path::PathBuf, time::Duration};

pub use record::{GuardLaunch, Supervision};

pub use check::{EngineCheck, WorkerCheck, WorkerStatus};
pub(crate) use check::{LatestReleases, check as engine_check};
pub use guard::{ENV as GUARD_ENV, requested as guard_requested, run as run_guard};
pub use release::{EngineRelease, ReleaseArchive, ReleaseError, ReleaseSource, set_release_source};
pub(crate) use restart::after_serve;
pub use restart::{note_forced_exit, note_user_stop, release_stop_signals};
pub(crate) use trial::{
    Resume, finish_rolled_back, on_startup, ready_in, resume, spawn_verification,
};
pub use update::{SELFTEST_ENV, SELFTEST_OK};
pub(crate) use update::{accept, run};

/// The first iii that can update itself from here. An older target would not read the record
/// after the restart, so the update could only end in the guard's rollback.
///
/// This is the release that ships the engine update; until a stable one exists, every check
/// answers `can_update: false`.
pub const MINIMUM_SELF_UPDATE_VERSION: &str = "0.28.0";

/// How long the new engine waits for the workers that ran before, once its project is up.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the new binary has, from the swap, to start its engine and take the update up.
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(90);
/// How long the new engine has to bring its project up, a slow start included. Past it, or
/// past [`STALL_TIMEOUT`] without a sign of life, the guard takes it for hung.
pub const UP_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long the new daemon may go without a sign of life while its project starts.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How many starts of the new binary a supervisor gets before it rolls back.
pub const MAX_ATTEMPTS: u32 = 3;

/// Every wait of an update. Debug builds shorten them all for tests that wait them out
/// (`III_TEST_ENGINE_UPDATE_FAST=1`); release builds have no such switch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeouts {
    pub restart: Duration,
    pub verify: Duration,
    pub up: Duration,
    pub stall: Duration,
    /// How often the new daemon says it is alive while its project starts.
    pub heartbeat: Duration,
    /// How often the guard looks.
    pub guard_poll: Duration,
    /// How long a supervised daemon may stay dead before the guard rolls back: longer than
    /// systemd's `RestartSec` and launchd's throttle.
    pub supervised_grace: Duration,
    /// How long a supervised daemon may stay dead after a rollback before the guard ends the
    /// update in its record without it. The guard never starts a supervised daemon: its
    /// supervisor does, or it stays stopped.
    pub supervised_start: Duration,
    /// How far past the verification deadline the guard waits for the daemon to decide.
    pub verify_slack: Duration,
    /// How long the old daemon waits for its guard before it gives the update up.
    pub guard_start: Duration,
}

pub(crate) fn timeouts() -> Timeouts {
    #[cfg(debug_assertions)]
    if std::env::var("III_TEST_ENGINE_UPDATE_FAST").as_deref() == Ok("1") {
        return Timeouts {
            restart: Duration::from_secs(15),
            verify: Duration::from_secs(20),
            up: Duration::from_secs(40),
            stall: Duration::from_secs(6),
            heartbeat: Duration::from_secs(1),
            guard_poll: Duration::from_millis(500),
            supervised_grace: Duration::from_secs(4),
            supervised_start: Duration::from_secs(6),
            verify_slack: Duration::from_secs(4),
            guard_start: Duration::from_secs(10),
        };
    }
    Timeouts {
        restart: RESTART_TIMEOUT,
        verify: VERIFY_TIMEOUT,
        up: UP_TIMEOUT,
        stall: STALL_TIMEOUT,
        heartbeat: Duration::from_secs(5),
        guard_poll: Duration::from_secs(2),
        supervised_grace: Duration::from_secs(30),
        supervised_start: Duration::from_secs(60),
        verify_slack: Duration::from_secs(30),
        guard_start: Duration::from_secs(10),
    }
}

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
    pub supervision: record::Supervision,
}

impl Management {
    pub fn of(daemon: &crate::daemon::Daemon) -> Self {
        let running = running_binary();
        let owns_engine = matches!(
            daemon.engine_policy(),
            crate::daemon::EnginePolicy::Managed { .. }
        );
        let mut management = Self::classify(running.path, owns_engine, writable);
        if management.unmanaged.is_none() && running.replaced {
            management.unmanaged = Some(
                "iii was replaced on disk since this daemon started; restart the engine first."
                    .to_string(),
            );
        }
        // A guard the service would kill, a manager that would not start a crashed trial
        // again, or one iii cannot read.
        if management.unmanaged.is_none()
            && let Some(reason) = management.supervision.refusal()
        {
            management.unmanaged = Some(reason.to_string());
        }
        management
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
                (Some(path), _) if record::is_saved_binary(path) => Some(format!(
                    "iii is running from an engine update's backup ({}), because that update \
                     could not put it back in place; reinstall iii.",
                    path.display()
                )),
                (Some(_), Some(Installer::Homebrew)) => Some(
                    "iii was installed by Homebrew; update it with brew upgrade iii.".to_string(),
                ),
                (Some(_), Some(Installer::Nix)) => Some(
                    "iii was installed by Nix; update it through your Nix configuration."
                        .to_string(),
                ),
                (Some(path), Some(Installer::System)) => Some(format!(
                    "iii is installed at {}, where the system's packages live; update it with \
                     the package manager that installed it.",
                    path.display()
                )),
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
            supervision: record::Supervision::detect(),
        }
    }
}

/// The binary this process runs, and whether the file at its path is still it.
struct RunningBinary {
    path: Option<PathBuf>,
    /// Another file is at the path now (an `iii update` since this daemon started), or none.
    replaced: bool,
}

fn running_binary() -> RunningBinary {
    let Ok(path) = std::env::current_exe() else {
        return RunningBinary {
            path: None,
            replaced: false,
        };
    };
    // Linux names a binary that was renamed over or deleted `<path> (deleted)`.
    let text = path.to_string_lossy();
    let (path, deleted) = match text.strip_suffix(" (deleted)") {
        Some(stripped) => (PathBuf::from(stripped), true),
        None => (path.clone(), false),
    };
    let path = path.canonicalize().unwrap_or(path);
    let replaced = deleted || !path.is_file() || !same_file_as_running(&path);
    RunningBinary {
        path: Some(path),
        replaced,
    }
}

/// Whether `path` is the file this process was started from.
fn same_file_as_running(path: &std::path::Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata("/proc/self/exe"), std::fs::metadata(path)) {
            (Ok(running), Ok(on_disk)) => {
                running.dev() == on_disk.dev() && running.ino() == on_disk.ino()
            }
            _ => false,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::MetadataExt;
        match (STARTED_FROM.get(), std::fs::metadata(path)) {
            (Some((dev, ino)), Ok(on_disk)) => *dev == on_disk.dev() && *ino == on_disk.ino(),
            // Not remembered: nothing to compare with.
            (None, Ok(_)) => true,
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
static STARTED_FROM: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();

/// Remembers the file this process started from, where the platform cannot name it later, and
/// its parent then ([`record::remember_parent`]).
pub fn remember_running_binary() {
    record::remember_parent();
    #[cfg(all(unix, not(target_os = "linux")))]
    if let Ok(path) = std::env::current_exe()
        && let Ok(metadata) = std::fs::metadata(path)
    {
        use std::os::unix::fs::MetadataExt;
        let _ = STARTED_FROM.set((metadata.dev(), metadata.ino()));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Installer {
    Homebrew,
    Nix,
    /// A system directory: a distribution package, even for a root daemon that could write it.
    System,
}

fn installer(path: &std::path::Path) -> Option<Installer> {
    let text = path.to_string_lossy();
    if text.contains("/Cellar/") || text.starts_with("/opt/homebrew/") {
        Some(Installer::Homebrew)
    } else if text.starts_with("/nix/store/") {
        Some(Installer::Nix)
    } else if ["/usr/bin/", "/usr/sbin/", "/bin/", "/sbin/"]
        .iter()
        .any(|dir| text.starts_with(dir))
    {
        Some(Installer::System)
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
    // Build metadata names no other release: `0.28.1+abc` is 0.28.1.
    let order = wanted.cmp_precedence(&running);
    if order.is_eq() || (!explicit && order.is_lt()) {
        return Some(crate::ComposeError::EngineUpToDate {
            version: current.to_string(),
        });
    }
    if wanted.cmp_precedence(&minimum).is_lt() {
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

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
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

        let system = Management::classify(Some("/usr/bin/iii".into()), true, |_| true);
        assert!(
            system
                .unmanaged
                .as_deref()
                .is_some_and(|reason| reason.contains("package manager")),
            "a root daemon in /usr/bin still leaves it to the packages: {system:?}"
        );
        assert_eq!(system.manual_command, None);

        let root = Management::classify(Some("/usr/local/bin/iii".into()), true, |_| false);
        assert!(
            root.unmanaged
                .unwrap()
                .contains("/usr/local/bin/iii, which this user cannot replace")
        );
        assert_eq!(root.manual_command, None, "a custom path has no command");
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_every_engine_update_before_it_touches_a_file() {
        let management =
            Management::classify(Some(r"C:\Users\u\tools\iii.exe".into()), true, |_| true);
        assert_eq!(
            management.unmanaged.as_deref(),
            Some("Updating the engine from here isn't supported on Windows yet.")
        );
    }

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn a_daemon_running_from_the_updates_backup_is_not_managed() {
        let saved = record::Paths::in_dir(Path::new("/home/u/project/.iii/compose")).old_binary();
        let management = Management::classify(Some(saved.clone()), true, |_| true);
        let reason = management.unmanaged.unwrap();
        assert!(
            reason.contains("backup") && reason.contains("reinstall iii"),
            "{reason}"
        );
        assert!(record::is_saved_binary(&saved));
        assert!(!record::is_saved_binary(Path::new("/home/u/bin/iii")));
        assert!(!record::is_saved_binary(Path::new(
            "/home/u/engine-update/iii"
        )));
    }

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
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
        assert!(
            matches!(
                refusal("0.28.1+linux", "0.28.1", false),
                Some(crate::ComposeError::EngineUpToDate { .. })
            ),
            "build metadata is the same release"
        );
        assert!(
            matches!(
                refusal("0.28.1", "0.28.0-rc.1", true),
                Some(crate::ComposeError::EngineVersionUnsupported { .. })
            ),
            "a pre-release of the first self-updating release is older than it"
        );
    }
}
