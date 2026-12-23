// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The protected project objects of a sealed start, by identity (R7 task 6). The compiler
//! refuses a grant at, under or above a protected path by its text; this checks the objects on
//! the path of each grant. A grant is refused when a symbolic link is on its path, when it is a
//! file with another hard link, or when it is, holds or is under a protected object, by the
//! identity of the objects on its path. The content of a granted folder is not read: a hard link
//! in it to a protected file is not found (hard links in a folder are allowed). The window left
//! is a host process that moves an object between this check and the adapter's pin.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use iii_sandbox_contract::{SealMount, SealMountKind};

use super::checks::{MAX_LISTED, PROTECTED, Refusal};
use super::path::in_home;
use super::{KeyRef, PathFrom, PathSources, short, shown};
use crate::config::ComposeFile;

/// Compose's own state, also where `III_COMPOSE_STATE_DIR` moves it out of the compose folder.
#[derive(Debug, Default)]
pub struct OwnState {
    /// The project state directory: every daemon namespace of the project.
    pub project_dir: Option<PathBuf>,
    /// This daemon's state: `state.json`, the engine config and log, the breach table.
    pub state_dir: Option<PathBuf>,
    /// The state root: the state of every project and the package cache.
    pub root: Option<PathBuf>,
    /// The operator's home: its `.iii` holds `credentials.toml` and the default state root.
    pub home: Option<PathBuf>,
}

impl OwnState {
    /// The state of the daemon of `file` whose state directory is `state_dir`.
    pub fn of(file: &ComposeFile, state_dir: &Path) -> Self {
        Self {
            project_dir: Some(crate::state::StateStore::project_dir(&file.path)),
            state_dir: Some(state_dir.to_path_buf()),
            root: crate::state::StateStore::root().ok(),
            home: dirs::home_dir(),
        }
    }

    fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        [
            self.project_dir.clone(),
            self.state_dir.clone(),
            self.root.clone(),
            self.home.as_ref().map(|home| home.join(".iii")),
        ]
        .into_iter()
        .flatten()
        .map(|path| std::path::absolute(&path).unwrap_or(path))
    }
}

/// The paths no grant may be, hold or be under: the compose file, its lock, every `env_file`,
/// `.iii` of the compose folder, and Compose's own state.
pub fn protected_paths(file: &ComposeFile, own: &OwnState) -> Vec<PathBuf> {
    let compose_dir = file.path.parent().unwrap_or(Path::new("/"));
    let mut paths = vec![
        file.path.clone(),
        crate::lockfile::lock_path(&file.path),
        compose_dir.join(".iii"),
    ];
    for container in file.containers.values() {
        paths.extend(container.env_file.iter().cloned());
    }
    paths.extend(own.paths());
    paths.sort();
    paths.dedup();
    paths
}

/// Whether nothing is at the host path of `mount`.
pub(super) fn is_absent(mount: &SealMount) -> bool {
    std::fs::symlink_metadata(&mount.host_path)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// The host paths of the files of `mounts` that do not exist.
pub fn absent_files(mounts: &[SealMount]) -> BTreeSet<String> {
    mounts
        .iter()
        .filter(|mount| mount.kind == SealMountKind::File && is_absent(mount))
        .map(|mount| mount.host_path.clone())
        .collect()
}

/// Refuses the grants of `mounts` whose file or folder does not exist, with what the operator
/// does for each. `sources` says who chose the path: only one that the author wrote is shown.
pub fn check_exist(mounts: &[SealMount], sources: &PathSources) -> Result<(), Refusal> {
    let missing: Vec<String> = mounts
        .iter()
        .filter(|mount| is_absent(mount))
        .filter_map(|mount| Some(missing(mount.kind, sources.get(&mount.host_path)?.first()?)))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let more = missing.len().saturating_sub(MAX_LISTED);
    let mut reason = missing[..missing.len() - more].join("; ");
    if more > 0 {
        reason.push_str(&format!("; {more} more"));
    }
    Err(Refusal::new(PROTECTED, reason))
}

pub(super) fn missing(kind: SealMountKind, from: &PathFrom) -> String {
    let kind = match kind {
        SealMountKind::File => "file",
        SealMountKind::Directory => "folder",
    };
    let which = match (&from.written, &from.key) {
        (Some(path), key) => {
            let who = key.as_ref().map_or_else(
                || "which the author wrote in the type".to_string(),
                |key| format!("the default of {key}"),
            );
            format!("the {kind} {:?}, {who},", short(path))
        }
        (None, Some(key)) => format!("the {kind} that {key} names"),
        (None, None) => format!("the {kind}"),
    };
    let effect = shown(&from.effect);
    let to_do = to_exist(kind, from.key.as_ref(), from.written.as_deref());
    format!("{effect}: {which} does not exist: {to_do}")
}

/// What the operator does for a `kind` (a file or a folder) that does not exist. `written`: its
/// path, when the author chose it. A `~` is another folder in the guest, so to make the file is no
/// help when a key can name it.
pub(super) fn to_exist(kind: &str, key: Option<&KeyRef>, written: Option<&str>) -> String {
    let relative = written.is_some_and(|path| !(path.starts_with('/') || in_home(path)));
    let create = if relative {
        "create it in the compose folder"
    } else {
        "create it"
    };
    let set_in = match key {
        Some(KeyRef::Env(_)) => "environment",
        Some(KeyRef::Config(_)) => "config_override",
        None => return create.to_string(),
    };
    let set = format!("set the key in {set_in} to a {kind} that exists");
    if written.is_some_and(in_home) {
        return set;
    }
    format!("{create}, or {set}")
}

/// Refuses a grant of `mounts` that aliases or reaches a protected object.
pub fn check_grants(mounts: &[SealMount], protected: &[PathBuf]) -> Result<(), Refusal> {
    imp::check_grants(mounts, protected)
}

/// macOS privacy (TCC): Compose reads a grant's path before the adapter does, so a folder that
/// macOS keeps from Compose gets the same remedy as the adapter's S305, not a generic refusal.
#[cfg(unix)]
const PRIVACY: &str = "a file or folder grant of the seal is in a folder that macOS protects \
     (TCC): give Full Disk Access to the app that runs Compose (System Settings > Privacy & \
     Security > Full Disk Access), or move the folder";

/// TCC refuses with `EPERM`; a plain permission refusal is `EACCES`.
#[cfg(unix)]
fn unreadable(error: &std::io::Error, what: &str) -> Refusal {
    if cfg!(target_os = "macos") && error.raw_os_error() == Some(nix::libc::EPERM) {
        Refusal::new(PROTECTED, PRIVACY)
    } else {
        refused(what)
    }
}

fn refused(what: &str) -> Refusal {
    Refusal::new(
        PROTECTED,
        format!(
            "a file or folder grant of the seal {what}; the compose file, its lock, the env \
             files, .iii, Compose's state and ~/.iii are never granted"
        ),
    )
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    use iii_sandbox_contract::{SealMount, SealMountKind};

    use super::{Refusal, refused, unreadable};

    type Id = (u64, u64);

    fn id(meta: &std::fs::Metadata) -> Id {
        (meta.dev(), meta.ino())
    }

    /// The objects of `path`: the link itself and what it names, each when it exists.
    fn ids_of(path: &Path) -> Vec<Id> {
        [std::fs::symlink_metadata(path), std::fs::metadata(path)]
            .into_iter()
            .flatten()
            .map(|meta| id(&meta))
            .collect()
    }

    /// Every folder above `path`, by identity, up to the root.
    fn ancestors(path: &Path) -> Vec<Id> {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        path.ancestors()
            .skip(1)
            .filter_map(|folder| std::fs::metadata(folder).ok())
            .map(|meta| id(&meta))
            .collect()
    }

    pub(super) fn check_grants(mounts: &[SealMount], protected: &[PathBuf]) -> Result<(), Refusal> {
        let protected_ids: Vec<Id> = protected.iter().flat_map(|path| ids_of(path)).collect();
        let protected_ancestors: Vec<Id> = protected
            .iter()
            .filter(|path| std::fs::symlink_metadata(path).is_ok())
            .flat_map(|path| ancestors(path))
            .collect();
        for mount in mounts {
            let path = Path::new(&mount.host_path);
            let canonical = std::fs::canonicalize(path)
                .map_err(|error| unreadable(&error, "names an object that cannot be resolved"))?;
            if canonical != path {
                return Err(refused("has a link on its path"));
            }
            let meta = std::fs::symlink_metadata(path)
                .map_err(|error| unreadable(&error, "names an object that cannot be read"))?;
            if mount.kind == SealMountKind::File && meta.nlink() != 1 {
                return Err(refused("is a file with another hard link"));
            }
            let grant = id(&meta);
            if protected_ids.contains(&grant) {
                return Err(refused("is a protected object"));
            }
            if mount.kind == SealMountKind::Directory && protected_ancestors.contains(&grant) {
                return Err(refused("holds a protected object"));
            }
            if ancestors(path)
                .iter()
                .any(|folder| protected_ids.contains(folder))
            {
                return Err(refused("is under a protected folder"));
            }
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod imp {
    use std::path::PathBuf;

    use iii_sandbox_contract::SealMount;

    use super::{Refusal, refused};

    /// No sealed boundary runs here: a grant is never checked, so none passes.
    pub(super) fn check_grants(mounts: &[SealMount], _: &[PathBuf]) -> Result<(), Refusal> {
        if mounts.is_empty() {
            Ok(())
        } else {
            Err(refused("cannot be checked on this platform"))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use iii_sandbox_contract::SealMountKind;

    use super::*;

    fn grant(path: &Path, kind: SealMountKind) -> SealMount {
        SealMount {
            host_path: path.to_string_lossy().into_owned(),
            guest_path: path.to_string_lossy().into_owned(),
            kind,
            read_only: true,
        }
    }

    /// `EPERM` is the TCC refusal on macOS and only there; any other error keeps its text.
    #[test]
    fn a_grant_that_macos_privacy_keeps_from_compose_names_the_remedy() {
        let eperm = std::io::Error::from_raw_os_error(nix::libc::EPERM);
        let eacces = std::io::Error::from_raw_os_error(nix::libc::EACCES);
        let refusal = unreadable(&eperm, "cannot be read");
        assert_eq!(refusal.code, PROTECTED);
        assert_eq!(
            refusal.reason.contains("Full Disk Access"),
            cfg!(target_os = "macos"),
            "{refusal:?}"
        );
        let refusal = unreadable(&eacces, "cannot be read");
        assert!(refusal.reason.contains("cannot be read"), "{refusal:?}");
        assert!(!refusal.reason.contains("TCC"), "{refusal:?}");
    }

    #[test]
    fn a_grant_that_is_holds_or_is_under_a_protected_object_by_identity_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let env = root.join("secrets.env");
        std::fs::write(&env, "TOKEN=x").unwrap();
        std::fs::create_dir_all(root.join(".iii/compose")).unwrap();
        std::fs::create_dir_all(root.join("data/notes")).unwrap();
        std::fs::write(root.join("data/notes/a.txt"), "a").unwrap();
        std::fs::write(root.join("data/b.txt"), "b").unwrap();
        let protected = vec![env.clone(), root.join(".iii")];

        // Clean grants pass.
        check_grants(
            &[grant(&root.join("data/notes"), SealMountKind::Directory)],
            &protected,
        )
        .unwrap();
        check_grants(
            &[grant(&root.join("data/b.txt"), SealMountKind::File)],
            &protected,
        )
        .unwrap();

        // A hard link of the env file under another name.
        let hard = root.join("data/copy.env");
        std::fs::hard_link(&env, &hard).unwrap();
        // A symlink to the env file.
        let soft = root.join("data/link.env");
        std::os::unix::fs::symlink(&env, &soft).unwrap();
        // A folder that holds the env file, and an object under .iii.
        for (mount, kind) in [
            (hard.clone(), SealMountKind::File),
            (soft.clone(), SealMountKind::File),
            (root.clone(), SealMountKind::Directory),
            (root.join(".iii/compose"), SealMountKind::Directory),
            (env.clone(), SealMountKind::File),
        ] {
            let error = check_grants(&[grant(&mount, kind)], &protected).unwrap_err();
            assert_eq!(error.code, PROTECTED, "{}", mount.display());
            assert!(!error.reason.contains(root.to_str().unwrap()));
        }
    }

    /// Compose's own state outside the compose folder: `~/.iii` and a state root that
    /// `III_COMPOSE_STATE_DIR` moves. A folder grant can be writable now, so `~` or the state
    /// root is never granted.
    #[test]
    fn a_grant_of_home_or_of_the_state_root_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".iii/compose/packages")).unwrap();
        std::fs::write(home.join(".iii/credentials.toml"), "token = 'x'").unwrap();
        std::fs::create_dir_all(home.join("notes")).unwrap();
        let state_root = root.join("state");
        let project_state = state_root.join("app-1234/blue");
        std::fs::create_dir_all(&project_state).unwrap();
        std::fs::write(project_state.join("fx-breaches.v1.json"), "{}").unwrap();
        let file = ComposeFile::parse(
            "containers:\n  api: {worker: path://./api}\n",
            root.join("app/worker-compose.yaml"),
        )
        .unwrap();
        let own = OwnState {
            project_dir: Some(state_root.join("app-1234")),
            state_dir: Some(project_state.clone()),
            root: Some(state_root.clone()),
            home: Some(home.clone()),
        };
        let protected = protected_paths(&file, &own);
        for path in [
            state_root.join("app-1234"),
            project_state.clone(),
            state_root.clone(),
            home.join(".iii"),
        ] {
            assert!(
                protected.contains(&path),
                "{}: {protected:?}",
                path.display()
            );
        }

        let mut writable = grant(&home, SealMountKind::Directory);
        writable.read_only = false;
        check_grants(
            &[grant(&home.join("notes"), SealMountKind::Directory)],
            &protected,
        )
        .unwrap();
        for mount in [
            writable,
            grant(&state_root, SealMountKind::Directory),
            grant(&project_state, SealMountKind::Directory),
            grant(
                &project_state.join("fx-breaches.v1.json"),
                SealMountKind::File,
            ),
            grant(&home.join(".iii/credentials.toml"), SealMountKind::File),
            grant(
                &home.join(".iii/compose/packages"),
                SealMountKind::Directory,
            ),
        ] {
            let error = check_grants(std::slice::from_ref(&mount), &protected).unwrap_err();
            assert_eq!(error.code, PROTECTED, "{}", mount.host_path);
            assert!(!error.reason.contains(root.to_str().unwrap()));
        }
    }

    #[test]
    fn protected_paths_are_the_file_the_lock_the_env_files_and_dot_iii() {
        let file = ComposeFile::parse(
            "containers:\n  api: {worker: path://./api, env_file: [.env]}\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let paths = protected_paths(&file, &OwnState::default());
        for expected in [
            "/srv/app/worker-compose.yaml",
            "/srv/app/.iii",
            "/srv/app/.env",
        ] {
            assert!(paths.contains(&PathBuf::from(expected)), "{paths:?}");
        }
        assert!(paths.contains(&crate::lockfile::lock_path(&file.path)));
    }
}
