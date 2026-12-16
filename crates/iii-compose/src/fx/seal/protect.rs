// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The protected project objects of a sealed start, by identity (R7 task 6). The compiler
//! refuses a grant at, under or above a protected path by its text; this checks the objects
//! that the adapter will mount. A grant is refused when a link is on its path, when it is a
//! file with another hard link, or when it is, holds or is under a protected object. The
//! adapter pins each grant with the same refusals (no symlink, one link, one file system), so
//! the window left is a host process that moves an object between this check and the pin.

use std::path::{Path, PathBuf};

use iii_sandbox_contract::SealMount;

use super::checks::{PROTECTED, Refusal};
use crate::config::ComposeFile;

/// The project paths no grant may be, hold or be under: the compose file, its lock, every
/// `env_file`, and `.iii` of the compose folder.
pub fn protected_paths(file: &ComposeFile) -> Vec<PathBuf> {
    let compose_dir = file.path.parent().unwrap_or(Path::new("/"));
    let mut paths = vec![
        file.path.clone(),
        crate::lockfile::lock_path(&file.path),
        compose_dir.join(".iii"),
    ];
    for container in file.containers.values() {
        paths.extend(container.env_file.iter().cloned());
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Refuses a grant of `mounts` that aliases or reaches a protected object.
pub fn check_grants(mounts: &[SealMount], protected: &[PathBuf]) -> Result<(), Refusal> {
    imp::check_grants(mounts, protected)
}

fn refused(what: &str) -> Refusal {
    Refusal::new(
        PROTECTED,
        format!(
            "a file or folder grant of the seal {what}; the compose file, its lock, the env \
             files and .iii are never granted"
        ),
    )
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    use iii_sandbox_contract::{SealMount, SealMountKind};

    use super::{Refusal, refused};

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
                .map_err(|_| refused("names an object that cannot be resolved"))?;
            if canonical != path {
                return Err(refused("has a link on its path"));
            }
            let meta = std::fs::symlink_metadata(path)
                .map_err(|_| refused("names an object that cannot be read"))?;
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

    #[test]
    fn protected_paths_are_the_file_the_lock_the_env_files_and_dot_iii() {
        let file = ComposeFile::parse(
            "containers:\n  api: {worker: path://./api, env_file: [.env]}\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        let paths = protected_paths(&file);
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
