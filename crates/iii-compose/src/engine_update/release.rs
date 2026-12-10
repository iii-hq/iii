// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Where iii releases come from. The `iii` binary installs its own source at startup, the one
//! `iii update` reads: the same releases, assets and checksum sidecars.

use std::{future::Future, pin::Pin, sync::OnceLock};

/// One iii release, as this machine would install it.
#[derive(Debug, Clone)]
pub struct EngineRelease {
    /// Without the tag's prefix: `0.28.0`.
    pub version: String,
    pub prerelease: bool,
    /// The release's page.
    pub page: String,
    /// The archive holding this machine's build, if the release has one.
    pub archive: Option<ReleaseAsset>,
    /// The SHA-256 sidecar of [`Self::archive`].
    pub checksum: Option<ReleaseAsset>,
}

#[derive(Debug, Clone)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ReleaseError {
    /// No release has the version asked for.
    #[error("{0}")]
    NotFound(String),
    /// The release could not be looked up, downloaded or checked.
    #[error("{0}")]
    Unavailable(String),
}

pub type ReleaseFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ReleaseError>> + Send + 'a>>;

/// Looks iii releases up, downloads and checks them.
pub trait ReleaseSource: Send + Sync + 'static {
    /// The latest stable release, or the one `version` names, pre-release or not.
    fn release<'a>(&'a self, version: Option<&'a str>) -> ReleaseFuture<'a, EngineRelease>;

    /// Downloads `asset`, telling `progress` the bytes received and the length announced.
    fn download<'a>(
        &'a self,
        asset: &'a ReleaseAsset,
        progress: &'a mut (dyn FnMut(u64, Option<u64>) + Send),
    ) -> ReleaseFuture<'a, Vec<u8>>;

    /// Checks `archive` against the SHA-256 in `checksum`.
    fn verify<'a>(
        &'a self,
        archive_name: &'a str,
        checksum: &'a ReleaseAsset,
        archive: &'a [u8],
    ) -> ReleaseFuture<'a, ()>;

    /// The `iii` binary inside `archive`.
    fn extract(&self, archive: &[u8]) -> Result<Vec<u8>, ReleaseError>;

    /// Where releases are looked up, such as `https://api.github.com`: what the daemon keeps
    /// the latest stable release under. One place unless a source says otherwise.
    fn api_base(&self) -> String {
        String::new()
    }
}

static SOURCE: OnceLock<Box<dyn ReleaseSource>> = OnceLock::new();

/// Installs where releases come from. The first call wins.
pub fn set_release_source(source: impl ReleaseSource) {
    let _ = SOURCE.set(Box::new(source));
}

/// The installed source, if the binary hosting Compose installed one.
pub(crate) fn source() -> Result<&'static dyn ReleaseSource, ReleaseError> {
    SOURCE.get().map(Box::as_ref).ok_or_else(|| {
        ReleaseError::Unavailable("this iii build cannot look up its own releases".to_string())
    })
}
