// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Where the engine update of `iii compose` finds iii releases: the same releases, assets and
//! checksums as `iii update`, with a version argument.

use iii_compose::engine_update::{EngineRelease, ReleaseAsset, ReleaseError, ReleaseSource};

use super::{download, github, platform, registry::SELF_SPEC};

pub struct GithubReleases;

impl GithubReleases {
    /// The client for the archive and its checksum: it never carries the GitHub token.
    fn client() -> Result<reqwest::Client, ReleaseError> {
        github::build_streaming_client()
            .map_err(|error| ReleaseError::Unavailable(format!("no HTTP client: {error}")))
    }
}

impl ReleaseSource for GithubReleases {
    fn release<'a>(
        &'a self,
        version: Option<&'a str>,
    ) -> iii_compose::engine_update::release::ReleaseFuture<'a, EngineRelease> {
        Box::pin(async move {
            platform::check_platform_support(&SELF_SPEC)
                .map_err(|error| ReleaseError::Unavailable(error.to_string()))?;
            let client = github::build_client()
                .map_err(|error| ReleaseError::Unavailable(format!("no HTTP client: {error}")))?;
            let release = match version {
                None => github::fetch_latest_release(&client, &SELF_SPEC)
                    .await
                    .map_err(|error| ReleaseError::Unavailable(error.to_string()))?,
                Some(version) => {
                    // Only a version goes into the release URL.
                    let version = semver::Version::parse(version.trim().trim_start_matches('v'))
                        .map_err(|_| {
                            ReleaseError::NotFound(format!("{version} is not an iii version"))
                        })?
                        .to_string();
                    let version = version.as_str();
                    github::fetch_release_by_version(&client, &SELF_SPEC, version)
                        .await
                        .map_err(|error| ReleaseError::Unavailable(error.to_string()))?
                        .ok_or_else(|| {
                            ReleaseError::NotFound(format!("no iii release is tagged {version}"))
                        })?
                }
            };
            let parsed = github::parse_release_version(&release.tag_name).map_err(|error| {
                ReleaseError::Unavailable(format!(
                    "release tag {} is not a version: {error}",
                    release.tag_name
                ))
            })?;
            let asset = |name: String| {
                github::find_asset(&release, &name).map(|asset| ReleaseAsset {
                    name: asset.name.clone(),
                    url: asset.browser_download_url.clone(),
                })
            };
            let page = if release.html_url.is_empty() {
                format!(
                    "https://github.com/{}/releases/tag/{}",
                    SELF_SPEC.repo, release.tag_name
                )
            } else {
                release.html_url.clone()
            };
            Ok(EngineRelease {
                version: parsed.to_string(),
                prerelease: release.prerelease,
                page,
                archive: asset(platform::asset_name(SELF_SPEC.name)),
                checksum: asset(platform::checksum_asset_name(SELF_SPEC.name)),
            })
        })
    }

    fn download<'a>(
        &'a self,
        asset: &'a ReleaseAsset,
        progress: &'a mut (dyn FnMut(u64, Option<u64>) + Send),
    ) -> iii_compose::engine_update::release::ReleaseFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let client = Self::client()?;
            download::download_reporting(&client, &asset.url, progress)
                .await
                .map_err(|error| {
                    ReleaseError::Unavailable(format!("could not download {}: {error}", asset.name))
                })
        })
    }

    fn verify<'a>(
        &'a self,
        archive_name: &'a str,
        checksum: &'a ReleaseAsset,
        archive: &'a [u8],
    ) -> iii_compose::engine_update::release::ReleaseFuture<'a, ()> {
        Box::pin(async move {
            let client = Self::client()?;
            download::verify_checksum(&client, &checksum.url, archive, archive_name)
                .await
                .map_err(|error| ReleaseError::Unavailable(error.to_string()))
        })
    }

    fn extract(&self, archive: &[u8]) -> Result<Vec<u8>, ReleaseError> {
        download::extract_binary(SELF_SPEC.name, archive)
            .map_err(|error| ReleaseError::Unavailable(error.to_string()))
    }

    fn api_base(&self) -> String {
        github::api_base()
    }
}
