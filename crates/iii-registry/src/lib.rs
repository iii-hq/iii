// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The client side of the iii registry, shared by everything iii installs from it.
//!
//! - [`credentials`]: the registry tokens of this machine (`III_REGISTRY_TOKEN` and
//!   `~/.iii/credentials.toml`), and which one a registry gets.
//! - [`http`]: requests that may carry a token, sent only to the registry's own origin and
//!   followed hop by hop through redirects (a private artifact answers with a presigned URL), and
//!   the messages that explain a refused or unusable token.
//! - [`artifact`]: resolving and downloading an artifact of a given [`ArtifactKind`].
//! - [`cli`]: `iii registry login | logout | whoami`.
//!
//! What is done with an artifact once downloaded (installing a worker for Compose, its lockfile,
//! its dependencies) belongs to the crate that uses it, not here.

pub mod artifact;
pub mod cli;
pub mod credentials;
pub mod http;

pub use artifact::{ArtifactKind, UnsupportedKind};
pub use cli::{RegistryCli, RegistrySubcommand};

/// The registry a reference that names no host uses.
pub const DEFAULT_REGISTRY: &str = "https://api.workers.iii.dev";

static HOST_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the version of the `iii` binary making registry requests: they carry it as their
/// `iii/<version>` user agent, and a resolve sends it as `iii_version`.
pub fn set_host_version(version: impl Into<String>) {
    let _ = HOST_VERSION.set(version.into());
}

/// The version [`set_host_version`] recorded, if any.
pub fn host_version() -> Option<&'static str> {
    HOST_VERSION.get().map(String::as_str)
}

tokio::task_local! {
    static ENGINE_VERSION: &'static str;
}

/// Runs `future` as if the engine were iii `version`: its resolves send that `iii_version`, so
/// the registry answers with the builds that run on it. An engine update prepares the workers of
/// the engine it installs this way, while the running one still serves them.
pub fn for_engine_version<F: std::future::Future>(
    version: &str,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    ENGINE_VERSION.scope(intern(version), future)
}

/// The engine version a resolve asks builds for: the one [`for_engine_version`] set for this
/// task, else the host's.
pub fn engine_version() -> Option<&'static str> {
    ENGINE_VERSION
        .try_with(|version| *version)
        .ok()
        .or_else(host_version)
}

/// One `'static` copy of each version asked for: a daemon checks a handful of releases in its
/// lifetime, not one per call.
fn intern(version: &str) -> &'static str {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(known) = seen.get(version) {
        return known;
    }
    let leaked: &'static str = Box::leak(version.to_string().into_boxed_str());
    seen.insert(leaked);
    leaked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_resolve_asks_for_the_engine_version_of_its_task() {
        set_host_version("0.27.0");
        let host = host_version();
        assert!(host.is_some());
        assert_eq!(engine_version(), host);
        let inside =
            for_engine_version("0.28.1", async { (engine_version(), host_version()) }).await;
        assert_eq!(inside, (Some("0.28.1"), host), "the host keeps its own");
        assert_eq!(engine_version(), host, "only inside the scope");
        assert!(std::ptr::eq(intern("0.28.1"), intern("0.28.1")));
    }
}
