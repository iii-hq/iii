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
