// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `compose::engine-check`: the release an update would install, whether this daemon can
//! install it, and what each worker does on it.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Serialize;

use super::{EngineRelease, Management, ReleaseError, current_version, refusal, release};
use crate::{
    config::WorkerSource,
    error::{ComposeError, Result},
};

/// The answer of `compose::engine-check`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EngineCheck {
    /// The version this daemon runs.
    pub current: String,
    /// The latest stable release, or the one asked for.
    pub target: String,
    /// Nothing newer to install.
    pub up_to_date: bool,
    /// Whether `compose::engine-update` would accept this target here.
    pub can_update: bool,
    /// Why not, in one sentence; null when it can.
    pub reason: Option<String>,
    /// The target release's page.
    pub release_url: String,
    /// Whether this daemon can replace and restart its engine.
    pub managed: bool,
    /// Why not, in one sentence; null when it can.
    pub unmanaged_reason: Option<String>,
    /// How to update by hand: `iii update` for `~/.local/bin/iii`, `brew upgrade iii` for
    /// Homebrew, null for any other path (see `exe_path`).
    pub manual_command: Option<String>,
    /// Where the running iii binary is.
    pub exe_path: Option<String>,
    /// Every declared worker, and what it does on the target.
    pub workers: Vec<WorkerCheck>,
}

/// What one worker does on the target engine.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WorkerCheck {
    pub key: String,
    /// The package name, or the key of a path worker.
    pub name: String,
    /// The locked version, or `local` for a path worker. Absent while unlocked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The selector the compose file declares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested: Option<String>,
    pub status: WorkerStatus,
    /// For `update`: the version within the selector that runs on the target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    /// The locked version runs on the target.
    Compatible,
    /// It does not, but a newer version within the selector does: an update moves it.
    Update,
    /// No version within the selector runs on the target. An update leaves it as it is, and it
    /// may stop working.
    Incompatible,
    /// A path worker, or the registry could not say.
    Unknown,
}

/// The release `version` names, or the latest stable one.
pub(crate) async fn lookup(version: Option<&str>) -> Result<EngineRelease> {
    let source = release::source().map_err(unavailable)?;
    source.release(version).await.map_err(|error| match error {
        ReleaseError::NotFound(_) => ComposeError::EngineVersionNotFound {
            version: version.unwrap_or("latest").to_string(),
        },
        ReleaseError::Unavailable(_) => unavailable(error),
    })
}

pub(crate) fn unavailable(error: ReleaseError) -> ComposeError {
    ComposeError::EngineReleaseUnavailable {
        reason: error.to_string(),
    }
}

/// The compose file whose engine an update replaces: the managed engine's owner, else the one
/// the call names, else the daemon's default.
pub(crate) async fn project_file(
    daemon: &crate::daemon::Daemon,
    file: Option<&Path>,
) -> Result<PathBuf> {
    if let crate::daemon::EnginePolicy::Managed { owner, .. } = daemon.engine_policy() {
        return Ok(owner.clone());
    }
    daemon.resolve_file(file).await
}

pub(crate) async fn check(
    daemon: &crate::daemon::Daemon,
    file: Option<&Path>,
    version: Option<&str>,
) -> Result<EngineCheck> {
    let release = lookup(version).await?;
    let current = current_version();
    let management = Management::of(daemon);
    let file = project_file(daemon, file).await?;
    let workers = workers_on(&file, &release.version).await?;
    let refused = refusal(&current, &release.version, version.is_some());
    let up_to_date = matches!(refused, Some(ComposeError::EngineUpToDate { .. }));
    let reason = if up_to_date {
        refused.map(|error| format!("{error}."))
    } else if let Some(unmanaged) = &management.unmanaged {
        Some(unmanaged.clone())
    } else if let Some(refused) = refused {
        Some(format!("{refused}."))
    } else if release.archive.is_none() || release.checksum.is_none() {
        Some(format!(
            "iii {} has no build with a checksum for this machine.",
            release.version
        ))
    } else {
        None
    };
    Ok(EngineCheck {
        current,
        target: release.version,
        up_to_date,
        can_update: reason.is_none(),
        reason,
        release_url: release.page,
        managed: management.unmanaged.is_none(),
        unmanaged_reason: management.unmanaged,
        manual_command: management.manual_command,
        exe_path: management
            .exe_path
            .map(|path| path.to_string_lossy().into_owned()),
        workers,
    })
}

/// What each worker of `file` does on iii `target`, asking the registry as that engine would.
pub(crate) async fn workers_on(file: &Path, target: &str) -> Result<Vec<WorkerCheck>> {
    let compose = crate::ComposeFile::load(file)?;
    let locked = crate::lockfile::concrete_versions(&compose)?;
    let rows = compose
        .containers
        .iter()
        .map(|(key, container)| async {
            let requested = container.version.clone();
            match &container.worker {
                WorkerSource::Path { .. } => WorkerCheck {
                    key: key.clone(),
                    name: key.clone(),
                    version: Some("local".to_string()),
                    requested: None,
                    status: WorkerStatus::Unknown,
                    target_version: None,
                    message: Some("path worker".to_string()),
                },
                WorkerSource::Package { reference } => {
                    let version = locked.get(key).cloned();
                    let (_, name) = crate::registry::split_reference(reference);
                    let (status, target_version, message) = iii_registry::for_engine_version(
                        target,
                        on_target(
                            key,
                            reference,
                            &name,
                            version.as_deref(),
                            requested.as_deref(),
                            crate::vm_binary::platform(container),
                            target,
                        ),
                    )
                    .await;
                    WorkerCheck {
                        key: key.clone(),
                        name,
                        version,
                        requested,
                        status,
                        target_version,
                        message,
                    }
                }
            }
        })
        .collect::<Vec<_>>();
    Ok(futures::future::join_all(rows).await)
}

/// Asks the registry for `reference` at its locked version, then within its selector, as iii
/// `target` would.
async fn on_target(
    key: &str,
    reference: &str,
    name: &str,
    locked: Option<&str>,
    requested: Option<&str>,
    platform: crate::registry::Platform,
    target: &str,
) -> (WorkerStatus, Option<String>, Option<String>) {
    if let Some(locked) = locked {
        match crate::registry::resolve_package_on(key, reference, locked, platform).await {
            Ok(_) => return (WorkerStatus::Compatible, None, None),
            Err(error) if !runs_nowhere(&error) => {
                return (WorkerStatus::Unknown, None, Some(error.to_string()));
            }
            Err(_) => {}
        }
    }
    let selector = requested.unwrap_or("*");
    match crate::registry::resolve_package_on(key, reference, selector, platform).await {
        Ok(found) if Some(found.version.as_str()) == locked => {
            (WorkerStatus::Compatible, None, None)
        }
        Ok(found) => (WorkerStatus::Update, Some(found.version), None),
        Err(error) if runs_nowhere(&error) => (
            WorkerStatus::Incompatible,
            None,
            Some(format!("No {name} version runs on iii {target}")),
        ),
        Err(error) => (WorkerStatus::Unknown, None, Some(error.to_string())),
    }
}

/// The registry answered, and has no build of the version asked for on this engine.
fn runs_nowhere(error: &ComposeError) -> bool {
    matches!(
        error,
        ComposeError::PackageNotResolved { .. } | ComposeError::UnsupportedPlatform { .. }
    )
}
