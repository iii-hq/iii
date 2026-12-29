// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The package identity of a sealed start (iii fx): the key a breach is recorded against,
//! and what a start must change to clear it. Content, not place: a copy of a folder at
//! another path, another process or a restart gives the same identity; a changed source
//! file gives a new one.
//!
//! - `package://`: the digest of the artifact the lock names for the container's platform,
//!   when the installed receipt names the same package, version and digest.
//! - `path://`: the SHA-256 of [`PATH_DOMAIN`] and the canonical JSON of the folder's
//!   `source` fingerprint (the code, the manifests, the lockfiles and the path
//!   dependencies). A file outside it (data, a README) is not a new package.
//!
//! Compose computes it before the start and after the receipt: a breach records both,
//! and only a start whose two identities are both new clears it.

use std::path::Path;

use iii_sandbox_contract::ContentDigest;

use crate::{
    build_step::worker_dir,
    config::{ComposeFile, Container, WorkerSource},
    fx::{
        json::{Json, dumps_sorted},
        source::source_of,
    },
    registry, vm_binary,
};

/// Prefix of the bytes hashed for a `path://` identity.
pub const PATH_DOMAIN: &[u8] = b"iii.fx.package/1\npath\n";

/// The identity of the package container `key` runs now. An error says why there is none;
/// a sealed start without an identity is refused.
pub fn package_identity(
    compose: &ComposeFile,
    key: &str,
    container: &Container,
) -> Result<ContentDigest, String> {
    match &container.worker {
        WorkerSource::Package { .. } => registry_identity(compose, key, container),
        WorkerSource::Path { .. } => {
            let folder = worker_dir(&compose.path, key, container);
            path_identity(&folder)
        }
    }
}

fn registry_identity(
    compose: &ComposeFile,
    key: &str,
    container: &Container,
) -> Result<ContentDigest, String> {
    let resolved = container
        .resolved_package
        .as_ref()
        .ok_or("no matching Compose lock entry for the package")?;
    // Held while the receipt is read, as the interface evidence does.
    let _guard = registry::try_read_project_workers_lock(&compose.base_dir)
        .map_err(|error| format!("cannot lock installed package evidence: {error}"))?;
    let receipts = registry::read_project_packages(&compose.base_dir)
        .map_err(|error| format!("cannot read installed package receipts: {error}"))?;
    let digest = registry::installed_artifact(
        receipts.as_ref(),
        key,
        resolved,
        vm_binary::platform(container),
    )
    .ok_or("no installed package receipt matches the locked artifact")?;
    ContentDigest::try_from(format!("sha256:{digest}")).map_err(str::to_owned)
}

/// The identity of the worker in `folder` (a `path://` container).
pub fn path_identity(folder: &Path) -> Result<ContentDigest, String> {
    let folder = folder
        .canonicalize()
        .map_err(|error| format!("cannot read the worker folder: {error}"))?;
    let (source, _) = source_of(&folder).map_err(|error| error.to_string())?;
    let mut bytes = PATH_DOMAIN.to_vec();
    bytes.extend_from_slice(dumps_sorted(&Json::Object(source)).as_bytes());
    Ok(ContentDigest::of(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(root: &Path, name: &str) -> std::path::PathBuf {
        let folder = root.join(name);
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(
            folder.join("package.json"),
            r#"{"name":"orders","version":"1.0.0","main":"src/index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            folder.join("src/index.js"),
            "export const total = (a, b) => a + b;\n",
        )
        .unwrap();
        folder
    }

    #[test]
    fn path_identity_is_the_same_for_a_copy_another_pid_and_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let first = path_identity(&worker(root.path(), "a")).unwrap();
        let copy = path_identity(&worker(root.path(), "b")).unwrap();
        assert_eq!(first, copy);
        assert_eq!(first, path_identity(&root.path().join("a")).unwrap());
        assert!(first.as_str().starts_with("sha256:"));
    }

    #[test]
    fn path_identity_changes_when_a_source_file_changes() {
        let root = tempfile::tempdir().unwrap();
        let folder = worker(root.path(), "a");
        let before = path_identity(&folder).unwrap();
        std::fs::write(
            folder.join("src/index.js"),
            "export const total = (a, b) => a - b;\n",
        )
        .unwrap();
        assert_ne!(before, path_identity(&folder).unwrap());
    }

    #[test]
    fn path_identity_ignores_files_outside_source() {
        let root = tempfile::tempdir().unwrap();
        let folder = worker(root.path(), "a");
        let before = path_identity(&folder).unwrap();
        std::fs::write(folder.join("README.md"), "# orders\n").unwrap();
        std::fs::create_dir_all(folder.join("data")).unwrap();
        std::fs::write(folder.join("data/rates.csv"), "a,1\n").unwrap();
        assert_eq!(before, path_identity(&folder).unwrap());
    }

    #[test]
    fn path_identity_does_not_depend_on_mtime() {
        let root = tempfile::tempdir().unwrap();
        let folder = worker(root.path(), "a");
        let before = path_identity(&folder).unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(folder.join("src/index.js"))
            .unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(before, path_identity(&folder).unwrap());
    }

    #[test]
    fn a_missing_folder_has_no_identity() {
        let root = tempfile::tempdir().unwrap();
        assert!(path_identity(&root.path().join("gone")).is_err());
    }
}
