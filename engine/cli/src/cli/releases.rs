// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii's own releases, as the iii registry serves them: the ones its installer installs. `iii
//! update` and the engine update of `iii compose` both read them here.
//!
//! `iii` is public on the registry, so no request carries a token, not even one that
//! `III_REGISTRY_TOKEN` or `~/.iii/credentials.toml` holds: an expired one would otherwise stop
//! an update that needs none.

use std::time::Duration;

use iii_compose::engine_update::{
    EngineRelease, ReleaseArchive, ReleaseError, ReleaseSource, release::ReleaseFuture,
};
use iii_registry::{
    DEFAULT_REGISTRY,
    artifact::{self, FetchProgress},
    http::{self, RegistryAuth},
};

use super::{download, platform};

/// iii's name on the registry, and the program inside its archives.
pub const III: &str = "iii";

/// In a debug build only, the variable that points release lookups at another server: `iii
/// update` and the engine update of `iii compose` then read their releases from
/// `<it>/download/iii`, as a test that serves its own builds needs. A release build always asks
/// the registry.
#[cfg(debug_assertions)]
const RELEASE_API_ENV: &str = "III_RELEASE_API_URL";

/// How long one lookup may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the registry and its CDN may take to start answering a download.
const HEADERS_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_ATTEMPTS: usize = 3;
const DOWNLOAD_RETRY_DELAY: Duration = Duration::from_millis(500);
/// The largest archive a download keeps in memory. An iii release is a few tens of MiB; a server
/// that sends more is refused rather than allowed to fill the memory of a daemon.
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;

/// Where releases are looked up: the registry, unless a debug build's `III_RELEASE_API_URL`
/// names another base.
fn api_base() -> String {
    #[cfg(debug_assertions)]
    if let Some(base) = std::env::var(RELEASE_API_ENV)
        .ok()
        .map(|base| base.trim().trim_end_matches('/').to_string())
        .filter(|base| !base.is_empty())
    {
        return base;
    }
    DEFAULT_REGISTRY.to_string()
}

/// The latest stable release, or the one `version` names, pre-release or not.
pub async fn release(version: Option<&str>) -> Result<EngineRelease, ReleaseError> {
    release_at(&api_base(), version).await
}

async fn release_at(base: &str, version: Option<&str>) -> Result<EngineRelease, ReleaseError> {
    let requested = match version {
        // Only stable releases get the registry's `latest` tag.
        None => "latest".to_string(),
        // Any other name would be read as a tag.
        Some(version) => semver::Version::parse(version.trim().trim_start_matches('v'))
            .map_err(|_| ReleaseError::NotFound(format!("{version} is not an iii version")))?
            .to_string(),
    };
    let client = http::client_builder()
        .timeout(LOOKUP_TIMEOUT)
        .build()
        .map_err(|error| ReleaseError::Unavailable(format!("no HTTP client: {error}")))?;
    let found = artifact::executable(&client, base, III, &requested, &RegistryAuth::default())
        .await
        .map_err(|error| {
            ReleaseError::Unavailable(format!(
                "could not look iii {requested} up on the iii registry: {error}"
            ))
        })?
        .ok_or_else(|| {
            ReleaseError::NotFound(format!("the iii registry has no iii {requested}"))
        })?;
    let version = semver::Version::parse(&found.version).map_err(|error| {
        ReleaseError::Unavailable(format!(
            "the iii registry answered with a version that is not one: {error}"
        ))
    })?;
    Ok(EngineRelease {
        page: release_page(&version),
        version: version.to_string(),
        archive: found
            .binaries
            .unwrap_or_default()
            .remove(platform::current_target())
            .map(|build| ReleaseArchive {
                name: platform::asset_name(III),
                url: build.url,
                sha256: build.sha256,
            }),
    })
}

/// The page with the release notes of `version`, for a person to open: they are on GitHub, under
/// the tag of the release. Alpha releases have tags of their own.
fn release_page(version: &semver::Version) -> String {
    let tags = if version.pre.starts_with("alpha") {
        "iii-alpha"
    } else {
        "iii"
    };
    format!("https://github.com/iii-hq/iii/releases/tag/{tags}/v{version}")
}

/// Downloads `archive`, telling `progress` the bytes received and the length announced. A
/// connection that fails or breaks off is tried again.
pub async fn download(
    archive: &ReleaseArchive,
    progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<Vec<u8>, ReleaseError> {
    download_capped(archive, MAX_DOWNLOAD, progress).await
}

async fn download_capped(
    archive: &ReleaseArchive,
    limit: u64,
    progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<Vec<u8>, ReleaseError> {
    let failed = |why: &str| {
        ReleaseError::Unavailable(format!("could not download {}: {why}", archive.name))
    };
    let client = artifact::download_client(iii_compose_base::ci::is_ci_environment())
        .map_err(|error| failed(&format!("no HTTP client: {error}")))?;
    let mut attempt = 1;
    loop {
        let too_large = tokio::sync::Notify::new();
        let mut total = None;
        let auth = RegistryAuth::default();
        let fetch = artifact::fetch(&client, &archive.url, &auth, HEADERS_TIMEOUT, |update| {
            let received = match update {
                FetchProgress::Started(length) => {
                    total = length;
                    0
                }
                FetchProgress::Received(received) => received,
            };
            if received.max(total.unwrap_or_default()) > limit {
                too_large.notify_one();
            } else {
                progress(received, total);
            }
        });
        let fetched = tokio::select! {
            biased;
            () = too_large.notified() => {
                return Err(failed(&format!("it is larger than {limit} bytes")));
            }
            fetched = fetch => fetched,
        };
        match fetched {
            // Received whole before the refusal above could stop it.
            Ok(fetched) if fetched.downloaded > limit => {
                return Err(failed(&format!("it is larger than {limit} bytes")));
            }
            Ok(fetched) => return Ok(fetched.bytes),
            Err(failure) if failure.retry && attempt < DOWNLOAD_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(DOWNLOAD_RETRY_DELAY).await;
            }
            Err(failure) => return Err(failed(&failure.message)),
        }
    }
}

/// Where the engine update of `iii compose` finds iii releases: the same as `iii update`, with a
/// version argument.
pub struct RegistryReleases;

impl ReleaseSource for RegistryReleases {
    fn release<'a>(&'a self, version: Option<&'a str>) -> ReleaseFuture<'a, EngineRelease> {
        Box::pin(release(version))
    }

    fn download<'a>(
        &'a self,
        archive: &'a ReleaseArchive,
        progress: &'a mut (dyn FnMut(u64, Option<u64>) + Send),
    ) -> ReleaseFuture<'a, Vec<u8>> {
        Box::pin(download(archive, progress))
    }

    fn extract(&self, archive: &[u8]) -> Result<Vec<u8>, ReleaseError> {
        download::extract_binary(III, archive)
            .map_err(|error| ReleaseError::Unavailable(error.to_string()))
    }

    fn api_base(&self) -> String {
        api_base()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    /// A registry with iii `version` under `reference`, built for this machine.
    async fn serve(server: &MockServer, reference: &str, version: &str) {
        Mock::given(matchers::path("/download/iii"))
            .and(matchers::query_param("version", reference))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "iii", "type": "executable", "version": version, "config": null,
                "binaries": {
                    "another-target": {"url": "https://other.invalid", "sha256": "00"},
                    platform::current_target(): {
                        "url": format!("{}/download/iii/{version}/target", server.uri()),
                        "sha256": "ab",
                    },
                },
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_latest_release_and_a_named_one_come_from_the_registry() {
        let server = MockServer::start().await;
        serve(&server, "latest", "0.28.2").await;
        serve(&server, "0.29.0-rc.1", "0.29.0-rc.1").await;

        let latest = release_at(&server.uri(), None).await.unwrap();
        assert_eq!(latest.version, "0.28.2");
        let archive = latest.archive.unwrap();
        assert_eq!(archive.name, platform::asset_name("iii"));
        assert_eq!(archive.sha256, "ab");
        assert!(archive.url.ends_with("/download/iii/0.28.2/target"));

        let named = release_at(&server.uri(), Some("v0.29.0-rc.1"))
            .await
            .unwrap();
        assert_eq!(named.version, "0.29.0-rc.1");
        assert!(matches!(
            release_at(&server.uri(), Some("9.9.9")).await,
            Err(ReleaseError::NotFound(_))
        ));
        // A tag is not a version, and is never asked for.
        assert!(matches!(
            release_at(&server.uri(), Some("latest")).await,
            Err(ReleaseError::NotFound(_))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_release_without_a_build_for_this_machine_has_no_archive() {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/download/iii"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"type": "executable", "version": "0.25.1", "binaries": {}}),
            ))
            .mount(&server)
            .await;
        let release = release_at(&server.uri(), Some("0.25.1")).await.unwrap();
        assert!(release.archive.is_none());
    }

    #[test]
    fn the_release_notes_are_under_the_tag_of_the_release() {
        let page = |version: &str| release_page(&semver::Version::parse(version).unwrap());
        let tag = "https://github.com/iii-hq/iii/releases/tag";
        assert_eq!(page("0.28.2"), format!("{tag}/iii/v0.28.2"));
        assert_eq!(page("0.28.2-rc.1"), format!("{tag}/iii/v0.28.2-rc.1"));
        assert_eq!(
            page("0.28.1-alpha.4"),
            format!("{tag}/iii-alpha/v0.28.1-alpha.4")
        );
    }

    #[tokio::test]
    async fn a_download_is_tried_again_and_follows_the_registry_to_its_cdn() {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/download/iii/0.28.2/target"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(matchers::path("/download/iii/0.28.2/target"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/cdn/iii.tar.gz"))
            .mount(&server)
            .await;
        Mock::given(matchers::path("/cdn/iii.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bytes".to_vec()))
            .mount(&server)
            .await;
        let archive = ReleaseArchive {
            name: "iii.tar.gz".to_string(),
            url: format!("{}/download/iii/0.28.2/target", server.uri()),
            sha256: String::new(),
        };
        let mut seen = Vec::new();
        let bytes = download(&archive, &mut |received, total| {
            seen.push((received, total))
        })
        .await
        .unwrap();
        assert_eq!(bytes, b"bytes");
        assert_eq!(seen.first(), Some(&(0, Some(5))));
        assert_eq!(seen.last(), Some(&(5, Some(5))));
    }
    #[tokio::test]
    async fn a_download_larger_than_the_cap_is_refused() {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/big"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 4096]))
            .mount(&server)
            .await;
        let archive = ReleaseArchive {
            name: "iii.tar.gz".to_string(),
            url: format!("{}/big", server.uri()),
            sha256: String::new(),
        };
        let error = download_capped(&archive, 1024, &mut |_, _| {})
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("larger than 1024 bytes"),
            "{error}"
        );
        let fits = download_capped(&archive, 4096, &mut |_, _| {})
            .await
            .unwrap();
        assert_eq!(fits.len(), 4096);
    }
}
