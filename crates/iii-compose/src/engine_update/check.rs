// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `compose::engine-check`: the release an update would install, whether this daemon can
//! install it, and what each worker does on it.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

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
    /// Why the update counts on no supervisor although a service manager's environment is
    /// there (systemd's `INVOCATION_ID`, launchd's `XPC_SERVICE_NAME`): this process is not the
    /// one the manager starts again, so after a crash the update's guard starts the old daemon
    /// itself. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervision_note: Option<String>,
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
    let version = version
        .map(|version| valid_version(version).map(|parsed| parsed.to_string()))
        .transpose()?;
    let version = version.as_deref();
    let source = release::source().map_err(unavailable)?;
    source.release(version).await.map_err(|error| match error {
        ReleaseError::NotFound(_) => ComposeError::EngineVersionNotFound {
            version: version.unwrap_or("latest").to_string(),
        },
        ReleaseError::Unavailable(_) => unavailable(error),
    })
}

/// How long `compose::engine-check` answers with the latest stable release it looked up.
pub(crate) const LATEST_RELEASE_TTL: Duration = Duration::from_secs(10 * 60);

/// The latest stable release each API base answered, and when. Several apps may check one
/// engine, each from every device, and GitHub allows an address 60 unauthenticated lookups an
/// hour: `compose::engine-check` without `version` looks it up at most once per
/// [`LATEST_RELEASE_TTL`] for all of them, unless a call asks for `fresh`. Only answers are
/// kept, never a failure.
#[derive(Default)]
pub(crate) struct LatestReleases {
    /// Held across a lookup, so callers that arrive meanwhile take its answer.
    looked_up: tokio::sync::Mutex<BTreeMap<String, (Instant, EngineRelease)>>,
}

impl LatestReleases {
    /// The latest stable release: the one looked up less than [`LATEST_RELEASE_TTL`] ago, or,
    /// past that or with `fresh`, a new lookup, which every later call then gets.
    pub(crate) async fn latest(&self, fresh: bool) -> Result<EngineRelease> {
        let base = release::source().map_err(unavailable)?.api_base();
        self.latest_with(&base, fresh, Instant::now(), || lookup(None))
            .await
    }

    async fn latest_with<F, Fut>(
        &self,
        base: &str,
        fresh: bool,
        now: Instant,
        look_up: F,
    ) -> Result<EngineRelease>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<EngineRelease>>,
    {
        let mut looked_up = self.looked_up.lock().await;
        if !fresh
            && let Some((at, release)) = looked_up.get(base)
            && now.saturating_duration_since(*at) < LATEST_RELEASE_TTL
        {
            return Ok(release.clone());
        }
        let release = look_up().await?;
        looked_up.insert(base.to_string(), (now, release.clone()));
        Ok(release)
    }
}

/// `version` when it is a version, `v` or not: nothing else goes into a release URL.
pub(crate) fn valid_version(version: &str) -> Result<semver::Version> {
    super::parse_version(version).ok_or_else(|| ComposeError::EngineVersionNotFound {
        version: version.to_string(),
    })
}

pub(crate) fn unavailable(error: ReleaseError) -> ComposeError {
    ComposeError::EngineReleaseUnavailable {
        reason: error.to_string(),
    }
}

/// The compose file whose engine an update replaces, canonical: the managed engine's owner,
/// else the one the call names, else the daemon's default. A call that names another file than
/// the managed engine's owner is refused, by the check and the update alike.
pub(crate) async fn owner_for(
    daemon: &crate::daemon::Daemon,
    file: Option<&Path>,
) -> Result<PathBuf> {
    let owner = match daemon.engine_policy() {
        crate::daemon::EnginePolicy::Managed { owner, .. } => owner.clone(),
        _ => daemon.resolve_file(file).await?,
    };
    let owner = canonical(&owner);
    if let Some(file) = file
        && canonical(file) != owner
    {
        return Err(ComposeError::EngineNotManaged {
            reason: format!(
                "This daemon's engine belongs to {}; name that file, or none.",
                owner.display()
            ),
        });
    }
    Ok(owner)
}

/// `path` as `ComposeFile::load` names a project: canonical when it exists, absolute when not.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// `compose::engine-check`. A named `version` is always looked up; the latest stable release
/// comes from [`LatestReleases`], looked up again with `fresh`.
pub(crate) async fn check(
    daemon: &crate::daemon::Daemon,
    file: Option<&Path>,
    version: Option<&str>,
    fresh: bool,
) -> Result<EngineCheck> {
    let release = match version {
        Some(_) => lookup(version).await?,
        None => daemon.latest_releases().latest(fresh).await?,
    };
    let current = current_version();
    let management = Management::of(daemon);
    let workers = match owner_for(daemon, file).await {
        Ok(owner) if owner.is_file() => workers_on(&owner, &release.version).await?,
        // Named another file than the engine's: the update would refuse it too.
        Err(error @ ComposeError::EngineNotManaged { .. }) => return Err(error),
        // No compose file here: nothing to say about workers.
        Ok(_) | Err(_) => Vec::new(),
    };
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
        supervision_note: management.supervision.note,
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
/// `target` would. Only the registry's own "no build for this engine" makes a worker
/// incompatible; any other failure leaves it unknown. A worker never moves backwards, and one
/// without a locked version never moves at all: what it runs now is not known.
async fn on_target(
    key: &str,
    reference: &str,
    name: &str,
    locked: Option<&str>,
    requested: Option<&str>,
    platform: crate::registry::Platform,
    target: &str,
) -> (WorkerStatus, Option<String>, Option<String>) {
    let selector = requested.unwrap_or("*");
    let resolve = |range: String| async move {
        crate::registry::resolve_package_on(key, reference, &range, platform).await
    };
    let none_runs = || {
        Some(format!(
            "No {name} version within {selector} runs on iii {target}"
        ))
    };
    let Some(locked) = locked else {
        return match resolve(selector.to_string()).await {
            Ok(found) => (
                WorkerStatus::Unknown,
                None,
                Some(format!(
                    "Not locked, so the version it runs is not known; {name} {} runs on iii \
                     {target}",
                    found.version
                )),
            ),
            Err(error) if engine_incompatible(&error) => {
                (WorkerStatus::Incompatible, None, none_runs())
            }
            Err(error) => (WorkerStatus::Unknown, None, Some(error.to_string())),
        };
    };
    match resolve(locked.to_string()).await {
        Ok(_) => return (WorkerStatus::Compatible, None, None),
        Err(error) if !engine_incompatible(&error) => {
            return (WorkerStatus::Unknown, None, Some(error.to_string()));
        }
        Err(_) => {}
    }
    match resolve(selector.to_string()).await {
        Ok(found) => match newer(&found.version, locked) {
            Some(true) => (WorkerStatus::Update, Some(found.version), None),
            Some(false) => (
                WorkerStatus::Incompatible,
                None,
                Some(format!(
                    "{name} {locked} does not run on iii {target}, and {selector} offers no newer \
                     version that does ({} would be a downgrade)",
                    found.version
                )),
            ),
            None => (
                WorkerStatus::Unknown,
                None,
                Some(format!(
                    "{name} {} and {locked} cannot be compared as versions",
                    found.version
                )),
            ),
        },
        Err(error) if engine_incompatible(&error) => {
            (WorkerStatus::Incompatible, None, none_runs())
        }
        Err(error) => (WorkerStatus::Unknown, None, Some(error.to_string())),
    }
}

/// Whether `found` is a newer version than `locked`; `None` when either is no version.
fn newer(found: &str, locked: &str) -> Option<bool> {
    let found = super::parse_version(found)?;
    let locked = super::parse_version(locked)?;
    Some(found.cmp_precedence(&locked).is_gt())
}

/// The registry answered that no build of that version runs on the target engine.
fn engine_incompatible(error: &ComposeError) -> bool {
    matches!(error, ComposeError::PackageEngineIncompatible { .. })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    const TARGET: &str = "0.28.1";

    /// A registry that answers each version of `tool` with `answers`: a version it builds for
    /// the target, `409 incompatible_engine`, or another status.
    async fn registry(answers: &[(&str, Answer)]) -> MockServer {
        let server = MockServer::start().await;
        for (asked, answer) in answers {
            let response = match answer {
                Answer::Resolves(version) => {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "graph": [{"name": "tool", "version": version, "type": "binary",
                                   "binaries": {(crate::registry::host_target()): {
                                       "url": format!("{}/artifact", server.uri()),
                                       "sha256": "0".repeat(64)}}}],
                        "edges": []
                    }))
                }
                Answer::NoBuildForEngine => {
                    ResponseTemplate::new(409).set_body_json(serde_json::json!({
                        "error": {"code": "incompatible_engine",
                                  "message": format!("tool requires another iii, running {TARGET}")}
                    }))
                }
                Answer::Status(status) => ResponseTemplate::new(*status).set_body_json(
                    serde_json::json!({"error": {"code": "unavailable", "message": "try later"}}),
                ),
            };
            Mock::given(matchers::method("POST"))
                .and(matchers::path("/resolve"))
                .and(matchers::body_partial_json(serde_json::json!({
                    "version": asked,
                    "iii_version": TARGET,
                })))
                .respond_with(response)
                .mount(&server)
                .await;
        }
        server
    }

    #[derive(Clone, Copy)]
    enum Answer {
        Resolves(&'static str),
        NoBuildForEngine,
        Status(u16),
    }

    async fn status_of(
        answers: &[(&str, Answer)],
        locked: Option<&str>,
        requested: Option<&str>,
    ) -> (WorkerStatus, Option<String>, Option<String>) {
        let server = registry(answers).await;
        crate::registry::TEST_REGISTRY
            .scope(
                server.uri(),
                iii_registry::for_engine_version(
                    TARGET,
                    on_target(
                        "tool",
                        "tool",
                        "tool",
                        locked,
                        requested,
                        crate::registry::Platform::Host,
                        TARGET,
                    ),
                ),
            )
            .await
    }

    #[tokio::test]
    async fn a_locked_version_that_runs_on_the_target_is_compatible() {
        let (status, target_version, _) = status_of(
            &[("1.0.0", Answer::Resolves("1.0.0"))],
            Some("1.0.0"),
            Some("^1"),
        )
        .await;
        assert_eq!(status, WorkerStatus::Compatible);
        assert_eq!(target_version, None);
    }

    #[tokio::test]
    async fn a_newer_version_within_the_selector_is_an_update() {
        let (status, target_version, _) = status_of(
            &[
                ("1.0.0", Answer::NoBuildForEngine),
                ("^1", Answer::Resolves("1.2.0")),
            ],
            Some("1.0.0"),
            Some("^1"),
        )
        .await;
        assert_eq!(status, WorkerStatus::Update);
        assert_eq!(target_version.as_deref(), Some("1.2.0"));
    }

    #[tokio::test]
    async fn an_older_version_within_the_selector_is_never_an_update() {
        let (status, target_version, message) = status_of(
            &[
                ("1.5.0", Answer::NoBuildForEngine),
                ("^1", Answer::Resolves("1.2.0")),
            ],
            Some("1.5.0"),
            Some("^1"),
        )
        .await;
        assert_eq!(status, WorkerStatus::Incompatible, "{message:?}");
        assert_eq!(target_version, None);
        assert!(message.unwrap().contains("downgrade"));
    }

    #[tokio::test]
    async fn no_version_for_the_engine_is_incompatible() {
        let (status, _, message) = status_of(
            &[
                ("1.0.0", Answer::NoBuildForEngine),
                ("^1", Answer::NoBuildForEngine),
            ],
            Some("1.0.0"),
            Some("^1"),
        )
        .await;
        assert_eq!(status, WorkerStatus::Incompatible);
        assert!(
            message
                .unwrap()
                .contains("No tool version within ^1 runs on iii 0.28.1")
        );
    }

    #[tokio::test]
    async fn a_registry_that_fails_says_nothing_about_the_engine() {
        for failure in [503, 429, 404, 500] {
            let (status, _, message) = status_of(
                &[("1.0.0", Answer::Status(failure))],
                Some("1.0.0"),
                Some("^1"),
            )
            .await;
            assert_eq!(status, WorkerStatus::Unknown, "{failure}: {message:?}");
            // And when only the selector's lookup fails.
            let (status, _, _) = status_of(
                &[
                    ("1.0.0", Answer::NoBuildForEngine),
                    ("^1", Answer::Status(failure)),
                ],
                Some("1.0.0"),
                Some("^1"),
            )
            .await;
            assert_eq!(status, WorkerStatus::Unknown, "{failure}");
        }
    }

    #[tokio::test]
    async fn an_unlocked_worker_is_never_moved() {
        let (status, target_version, message) =
            status_of(&[("^1", Answer::Resolves("1.2.0"))], None, Some("^1")).await;
        assert_eq!(status, WorkerStatus::Unknown, "{message:?}");
        assert_eq!(target_version, None);
        let (status, _, _) = status_of(&[("^1", Answer::NoBuildForEngine)], None, Some("^1")).await;
        assert_eq!(status, WorkerStatus::Incompatible);
    }

    #[test]
    fn only_a_semver_version_names_a_release() {
        assert!(valid_version("0.28.1").is_ok());
        assert!(valid_version("v0.28.1-rc.1").is_ok());
        for bad in [
            "latest",
            "0.28",
            "../../etc",
            "0.28.1/../../x",
            "0.28.1?x=1",
            "",
        ] {
            assert!(
                matches!(
                    valid_version(bad),
                    Err(ComposeError::EngineVersionNotFound { .. })
                ),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn the_latest_release_is_looked_up_once_in_ten_minutes_unless_fresh() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let cache = LatestReleases::default();
        let lookups = AtomicUsize::new(0);
        let look_up = |version: &'static str| {
            let lookups = &lookups;
            move || async move {
                lookups.fetch_add(1, SeqCst);
                Ok::<_, ComposeError>(EngineRelease {
                    version: version.to_string(),
                    prerelease: false,
                    page: String::new(),
                    archive: None,
                    checksum: None,
                })
            }
        };
        let latest = |base: &'static str, fresh: bool, now: Instant, answer: &'static str| {
            let (cache, look_up) = (&cache, &look_up);
            async move {
                cache
                    .latest_with(base, fresh, now, look_up(answer))
                    .await
                    .map(|release| release.version)
            }
        };
        let github = "https://api.github.com";
        let start = Instant::now();

        assert_eq!(
            latest(github, false, start, "0.28.1").await.unwrap(),
            "0.28.1"
        );
        // Within ten minutes every caller gets that answer, whatever was published since.
        let later = start + LATEST_RELEASE_TTL - Duration::from_secs(1);
        assert_eq!(
            latest(github, false, later, "0.28.2").await.unwrap(),
            "0.28.1"
        );
        assert_eq!(lookups.load(SeqCst), 1);
        // Another API base keeps its own.
        let other = "http://127.0.0.1:49999";
        assert_eq!(
            latest(other, false, later, "0.29.0").await.unwrap(),
            "0.29.0"
        );
        // `fresh` looks it up again, and the callers after it get that answer.
        assert_eq!(
            latest(github, true, later, "0.28.2").await.unwrap(),
            "0.28.2"
        );
        assert_eq!(
            latest(github, false, later, "0.28.3").await.unwrap(),
            "0.28.2"
        );
        assert_eq!(lookups.load(SeqCst), 3);
        // Ten minutes on, it is looked up again.
        let expired = later + LATEST_RELEASE_TTL;
        assert_eq!(
            latest(github, false, expired, "0.28.3").await.unwrap(),
            "0.28.3"
        );
        assert_eq!(lookups.load(SeqCst), 4);

        // A failure is never kept: the answer before it stays, and the next lookup asks again.
        let failed = cache
            .latest_with(github, true, expired, || async {
                Err(ComposeError::EngineReleaseUnavailable {
                    reason: "offline".to_string(),
                })
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(
            latest(github, false, expired, "0.28.4").await.unwrap(),
            "0.28.3"
        );
        let past = expired + LATEST_RELEASE_TTL;
        let empty = LatestReleases::default();
        assert!(
            empty
                .latest_with(github, false, past, || async {
                    Err(ComposeError::EngineReleaseUnavailable {
                        reason: "offline".to_string(),
                    })
                })
                .await
                .is_err()
        );
        assert_eq!(
            empty
                .latest_with(github, false, past, look_up("0.28.4"))
                .await
                .unwrap()
                .version,
            "0.28.4"
        );
        assert_eq!(lookups.load(SeqCst), 5);
    }

    /// A release source that records the versions it is asked for: 0.28.1 exists, 0.27.0 is
    /// gone, and anything else is unreachable.
    struct FakeReleases;

    static ASKED: std::sync::Mutex<Vec<Option<String>>> = std::sync::Mutex::new(Vec::new());

    impl release::ReleaseSource for FakeReleases {
        fn release<'a>(
            &'a self,
            version: Option<&'a str>,
        ) -> release::ReleaseFuture<'a, EngineRelease> {
            ASKED.lock().unwrap().push(version.map(str::to_string));
            Box::pin(async move {
                match version {
                    None | Some("0.28.1") => Ok(EngineRelease {
                        version: "0.28.1".to_string(),
                        prerelease: false,
                        page: "https://example.invalid/0.28.1".to_string(),
                        archive: None,
                        checksum: None,
                    }),
                    Some("0.27.0") => Err(ReleaseError::NotFound("gone".to_string())),
                    Some(_) => Err(ReleaseError::Unavailable("offline".to_string())),
                }
            })
        }

        fn download<'a>(
            &'a self,
            _: &'a release::ReleaseAsset,
            _: &'a mut (dyn FnMut(u64, Option<u64>) + Send),
        ) -> release::ReleaseFuture<'a, Vec<u8>> {
            Box::pin(async { Err(ReleaseError::Unavailable("not here".to_string())) })
        }

        fn verify<'a>(
            &'a self,
            _: &'a str,
            _: &'a release::ReleaseAsset,
            _: &'a [u8],
        ) -> release::ReleaseFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn extract(&self, _: &[u8]) -> std::result::Result<Vec<u8>, ReleaseError> {
            Err(ReleaseError::Unavailable("not here".to_string()))
        }
    }

    #[tokio::test]
    async fn a_release_is_asked_for_by_its_version_only() {
        release::set_release_source(FakeReleases);
        ASKED.lock().unwrap().clear();

        assert_eq!(lookup(Some("v0.28.1")).await.unwrap().version, "0.28.1");
        assert_eq!(lookup(None).await.unwrap().version, "0.28.1");
        assert!(matches!(
            lookup(Some("0.27.0")).await,
            Err(ComposeError::EngineVersionNotFound { version }) if version == "0.27.0"
        ));
        assert!(matches!(
            lookup(Some("0.26.0")).await,
            Err(ComposeError::EngineReleaseUnavailable { .. })
        ));
        // Never asked: no release URL is made of it.
        assert!(matches!(
            lookup(Some("../../repos/other/x")).await,
            Err(ComposeError::EngineVersionNotFound { .. })
        ));
        assert_eq!(
            *ASKED.lock().unwrap(),
            vec![
                Some("0.28.1".to_string()),
                None,
                Some("0.27.0".to_string()),
                Some("0.26.0".to_string()),
            ],
            "the source gets the version without its v, and nothing that is not one"
        );
    }
}
