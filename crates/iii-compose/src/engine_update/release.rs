// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Where iii releases come from. The `iii` binary installs its own source at startup, the one
//! `iii update` reads: iii's versions on the iii registry.

use std::{future::Future, pin::Pin, sync::OnceLock};

use sha2::{Digest, Sha256};

/// One iii release, as this machine would install it.
#[derive(Debug, Clone)]
pub struct EngineRelease {
    /// Such as `0.28.0`.
    pub version: String,
    /// The release's page.
    pub page: String,
    /// The archive holding this machine's build, if the release has one.
    pub archive: Option<ReleaseArchive>,
}

#[derive(Debug, Clone)]
pub struct ReleaseArchive {
    pub name: String,
    pub url: String,
    /// The SHA-256 the release was published with, in hex.
    pub sha256: String,
}

impl ReleaseArchive {
    /// Checks the downloaded `bytes` against [`Self::sha256`].
    pub fn verify(&self, bytes: &[u8]) -> Result<(), ReleaseError> {
        let actual = hex::encode(Sha256::digest(bytes));
        if actual.eq_ignore_ascii_case(&self.sha256) {
            return Ok(());
        }
        Err(ReleaseError::Unavailable(format!(
            "SHA-256 mismatch for {}: expected {}, got {actual}. The downloaded file may be \
             corrupted; try again",
            self.name, self.sha256
        )))
    }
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

/// Looks iii releases up and downloads them.
pub trait ReleaseSource: Send + Sync + 'static {
    /// The latest stable release, or the one `version` names, pre-release or not.
    fn release<'a>(&'a self, version: Option<&'a str>) -> ReleaseFuture<'a, EngineRelease>;

    /// Downloads `archive`, telling `progress` the bytes received and the length announced. The
    /// caller checks them with [`ReleaseArchive::verify`].
    fn download<'a>(
        &'a self,
        archive: &'a ReleaseArchive,
        progress: &'a mut (dyn FnMut(u64, Option<u64>) + Send),
    ) -> ReleaseFuture<'a, Vec<u8>>;

    /// The `iii` binary inside `archive`.
    fn extract(&self, archive: &[u8]) -> Result<Vec<u8>, ReleaseError>;

    /// Where releases are looked up, such as `https://api.workers.iii.dev`: what the daemon
    /// keeps the latest stable release under. One place unless a source says otherwise.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_published_bytes_pass_the_check() {
        let archive = ReleaseArchive {
            name: "iii-x86_64-unknown-linux-musl.tar.gz".to_string(),
            url: String::new(),
            sha256: hex::encode(Sha256::digest(b"iii")).to_uppercase(),
        };
        assert!(archive.verify(b"iii").is_ok());
        let error = archive.verify(b"iiI").unwrap_err().to_string();
        assert!(error.contains("SHA-256 mismatch for iii-x86_64"), "{error}");
        assert!(error.contains(&archive.sha256), "{error}");
    }
}
