// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use semver::Version;
use serde::Deserialize;

use super::error::{NetworkError, RegistryError};
use super::registry::BinarySpec;

/// A GitHub release from the /releases/latest endpoint.
#[derive(Debug, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub prerelease: bool,
    /// An unpublished release, listed only to its repository's maintainers.
    #[serde(default)]
    pub draft: bool,
    /// The release's page.
    #[serde(default)]
    pub html_url: String,
    pub assets: Vec<ReleaseAsset>,
}

/// In a debug build only, the variable that points release lookups at another server: `iii
/// update` and the engine update of `iii compose` then read their releases from
/// `<it>/repos/<repo>/releases/...`, as a test that serves its own builds needs. A release build
/// always asks GitHub.
pub const RELEASE_API_ENV: &str = "III_RELEASE_API_URL";

/// Where releases are looked up: the GitHub API, unless a debug build's [`RELEASE_API_ENV`]
/// names another base.
pub fn api_base() -> String {
    #[cfg(debug_assertions)]
    if let Some(base) = std::env::var(RELEASE_API_ENV)
        .ok()
        .map(|base| base.trim().trim_end_matches('/').to_string())
        .filter(|base| !base.is_empty())
    {
        return base;
    }
    GITHUB_API.to_string()
}

const GITHUB_API: &str = "https://api.github.com";

/// A single asset in a GitHub release.
#[derive(Debug, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

/// The client for the release API: the one that carries the GitHub token, if there is one.
pub fn build_client() -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent())
        .timeout(std::time::Duration::from_secs(30));

    // Support optional GitHub token for higher rate limits.
    if let Some(value) = api_authorization(&api_base(), github_token()) {
        use reqwest::header::{AUTHORIZATION, HeaderMap};
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }

    builder.build()
}

/// A client for a download as long as the release is large: no deadline on the whole of it,
/// only on connecting and on each read, so a slow link still finishes and a dead one fails.
/// It never carries the GitHub token: an asset is served from another host than the API.
pub fn build_streaming_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(user_agent())
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
}

fn user_agent() -> String {
    format!("iii/{}", env!("CARGO_PKG_VERSION"))
}

/// The `Authorization` header the API client sends to `base`: the token, and only to GitHub's
/// own API, never to a server a debug build's [`RELEASE_API_ENV`] names.
fn api_authorization(base: &str, token: Option<String>) -> Option<reqwest::header::HeaderValue> {
    if base != GITHUB_API {
        return None;
    }
    reqwest::header::HeaderValue::from_str(&format!("token {}", token?)).ok()
}

/// Get the GitHub token from environment variables.
fn github_token() -> Option<String> {
    std::env::var("III_GITHUB_TOKEN")
        .or_else(|_| std::env::var("GITHUB_TOKEN"))
        .ok()
}

pub async fn fetch_latest_release(
    client: &reqwest::Client,
    spec: &BinarySpec,
) -> Result<Release, IiiGithubError> {
    match spec.tag_prefix {
        Some(prefix) => fetch_latest_release_by_prefix(client, spec, prefix).await,
        None => fetch_latest_release_simple(client, spec).await,
    }
}

async fn fetch_latest_release_simple(
    client: &reqwest::Client,
    spec: &BinarySpec,
) -> Result<Release, IiiGithubError> {
    let url = format!("{}/repos/{}/releases/latest", api_base(), spec.repo);

    let response = client.get(&url).send().await?;

    match response.status() {
        status if status.is_success() => {
            let release: Release = response.json().await?;
            Ok(release)
        }
        status if status == reqwest::StatusCode::FORBIDDEN => {
            Err(IiiGithubError::Network(NetworkError::RateLimited))
        }
        status if status == reqwest::StatusCode::NOT_FOUND => Err(IiiGithubError::Registry(
            RegistryError::NoReleasesAvailable {
                binary: spec.name.to_string(),
            },
        )),
        _status => Err(IiiGithubError::Network(NetworkError::RequestFailed(
            response.error_for_status().unwrap_err(),
        ))),
    }
}

async fn fetch_latest_release_by_prefix(
    client: &reqwest::Client,
    spec: &BinarySpec,
    prefix: &str,
) -> Result<Release, IiiGithubError> {
    latest_release_by_prefix_at(client, &api_base(), spec, prefix).await
}

async fn latest_release_by_prefix_at(
    client: &reqwest::Client,
    base: &str,
    spec: &BinarySpec,
    prefix: &str,
) -> Result<Release, IiiGithubError> {
    // Try /releases/latest first — single API call, GitHub guarantees non-prerelease
    let latest_url = format!("{base}/repos/{}/releases/latest", spec.repo);

    if let Ok(response) = client.get(&latest_url).send().await
        && response.status().is_success()
        && let Ok(release) = response.json::<Release>().await
        && tag_matches_prefix(&release.tag_name, prefix)
        && !release.prerelease
        && !release.draft
    {
        return Ok(release);
    }

    // Fallback (monorepo edge case): list every release, page by page, and keep the highest
    // published, final version tagged `{prefix}/v*`. The list is ordered by date, not version,
    // so a list cut short could miss the highest: past the last page read it fails instead.
    let mut best: Option<Release> = None;
    let mut read_all = false;
    for page in 1..=RELEASE_LIST_PAGES {
        let list_url = format!(
            "{base}/repos/{}/releases?per_page={RELEASE_LIST_PAGE_SIZE}&page={page}",
            spec.repo
        );
        let response = client.get(&list_url).send().await?;
        let releases: Vec<Release> = match response.status() {
            status if status.is_success() => response.json().await?,
            reqwest::StatusCode::FORBIDDEN => {
                return Err(IiiGithubError::Network(NetworkError::RateLimited));
            }
            _ => {
                return Err(IiiGithubError::Network(NetworkError::RequestFailed(
                    response.error_for_status().unwrap_err(),
                )));
            }
        };
        let last_page = releases.len() < RELEASE_LIST_PAGE_SIZE;
        best = highest_release(best.into_iter().chain(releases), prefix);
        if last_page {
            read_all = true;
            break;
        }
    }
    if !read_all {
        return Err(IiiGithubError::Registry(
            RegistryError::ReleaseListTooLong {
                binary: spec.name.to_string(),
                read: RELEASE_LIST_PAGES * RELEASE_LIST_PAGE_SIZE,
            },
        ));
    }
    best.ok_or_else(|| {
        IiiGithubError::Registry(RegistryError::NoReleasesAvailable {
            binary: spec.name.to_string(),
        })
    })
}

/// Releases asked for per page of the list, GitHub's largest page.
const RELEASE_LIST_PAGE_SIZE: usize = 100;
/// Pages of the list read at most: a bound on the requests one lookup makes.
const RELEASE_LIST_PAGES: usize = 20;

/// The highest version among `releases` tagged `{prefix}/v*` that is published and final: no
/// draft, no pre-release, by GitHub's flag or by the version itself.
fn highest_release(releases: impl IntoIterator<Item = Release>, prefix: &str) -> Option<Release> {
    releases
        .into_iter()
        .filter(|release| {
            !release.draft && !release.prerelease && tag_matches_prefix(&release.tag_name, prefix)
        })
        .filter_map(|release| {
            let version = parse_release_version(&release.tag_name).ok()?;
            version.pre.is_empty().then_some((version, release))
        })
        .max_by(|(a, _), (b, _)| a.cmp_precedence(b))
        .map(|(_, release)| release)
}

/// The release of `spec` tagged `version`, pre-release or not: naming one is asking for it.
/// `None` when no release has that tag.
pub async fn fetch_release_by_version(
    client: &reqwest::Client,
    spec: &BinarySpec,
    version: &str,
) -> Result<Option<Release>, IiiGithubError> {
    let tag = match spec.tag_prefix {
        Some(prefix) => format!("{prefix}/v{version}"),
        None => format!("v{version}"),
    };
    let url = format!("{}/repos/{}/releases/tags/{tag}", api_base(), spec.repo);
    let response = client.get(&url).send().await?;
    match response.status() {
        status if status.is_success() => {
            let release: Release = response.json().await?;
            Ok((!release.draft).then_some(release))
        }
        reqwest::StatusCode::NOT_FOUND => Ok(None),
        reqwest::StatusCode::FORBIDDEN => Err(IiiGithubError::Network(NetworkError::RateLimited)),
        _ => Err(IiiGithubError::Network(NetworkError::RequestFailed(
            response.error_for_status().unwrap_err(),
        ))),
    }
}

/// Helper error that can be either Network or Registry.
#[derive(Debug, thiserror::Error)]
pub enum IiiGithubError {
    #[error(transparent)]
    Network(#[from] NetworkError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
}

/// Find the download URL for a specific asset in a release.
pub fn find_asset<'a>(release: &'a Release, asset_name: &str) -> Option<&'a ReleaseAsset> {
    release.assets.iter().find(|a| a.name == asset_name)
}

/// Parse a version from a release tag (strips leading 'v' if present).
pub fn parse_release_version(tag: &str) -> Result<Version, semver::Error> {
    let without_prefix = tag.rsplit_once('/').map(|(_, rest)| rest).unwrap_or(tag);
    let cleaned = without_prefix.strip_prefix('v').unwrap_or(without_prefix);
    Version::parse(cleaned)
}

/// Check if a release tag matches the expected prefix pattern (`{prefix}/v*`).
fn tag_matches_prefix(tag: &str, prefix: &str) -> bool {
    tag.starts_with(&format!("{}/v", prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_release_version() {
        assert_eq!(
            parse_release_version("v0.2.4").unwrap(),
            Version::new(0, 2, 4)
        );
        assert_eq!(
            parse_release_version("0.2.4").unwrap(),
            Version::new(0, 2, 4)
        );
        assert_eq!(
            parse_release_version("v1.0.0").unwrap(),
            Version::new(1, 0, 0)
        );
        assert_eq!(
            parse_release_version("iii/v1.2.3").unwrap(),
            Version::new(1, 2, 3)
        );
        assert_eq!(
            parse_release_version("motia/v0.5.0").unwrap(),
            Version::new(0, 5, 0)
        );
    }

    #[test]
    fn test_find_asset() {
        let release = Release {
            tag_name: "v0.2.4".to_string(),
            prerelease: false,
            draft: false,
            html_url: String::new(),
            assets: vec![
                ReleaseAsset {
                    name: "iii-cloud-aarch64-apple-darwin.tar.gz".to_string(),
                    browser_download_url: "https://example.com/a".to_string(),
                    size: 1000,
                },
                ReleaseAsset {
                    name: "iii-cloud-x86_64-apple-darwin.tar.gz".to_string(),
                    browser_download_url: "https://example.com/b".to_string(),
                    size: 2000,
                },
            ],
        };

        let found = find_asset(&release, "iii-cloud-aarch64-apple-darwin.tar.gz");
        assert!(found.is_some());
        assert_eq!(found.unwrap().browser_download_url, "https://example.com/a");

        let not_found = find_asset(&release, "nonexistent.tar.gz");
        assert!(not_found.is_none());
    }

    fn release(tag: &str, prerelease: bool, draft: bool) -> Release {
        Release {
            tag_name: tag.to_string(),
            prerelease,
            draft,
            html_url: String::new(),
            assets: vec![],
        }
    }

    fn tags(found: Option<Release>) -> Option<String> {
        found.map(|release| release.tag_name)
    }

    #[test]
    fn the_highest_final_release_wins_whatever_the_list_order() {
        let releases = vec![
            release("iii/v0.9.0", false, false),
            release("iii/v0.28.1", false, false),
            release("iii/v0.10.0", false, false),
        ];
        assert_eq!(
            tags(highest_release(releases, "iii")).as_deref(),
            Some("iii/v0.28.1")
        );
    }

    #[test]
    fn drafts_and_pre_releases_are_never_the_latest() {
        let releases = vec![
            release("iii/v0.30.0", false, true),
            release("iii/v0.29.0", true, false),
            release("iii/v0.29.1-rc.1", false, false),
            release("iii/v0.28.1", false, false),
        ];
        assert_eq!(
            tags(highest_release(releases, "iii")).as_deref(),
            Some("iii/v0.28.1")
        );
    }

    #[test]
    fn only_the_prefix_and_a_version_count() {
        let releases = vec![
            release("console/v9.0.0", false, false),
            release("v9.0.0", false, false),
            release("iii/vnext", false, false),
            release("iii/v0.27.0", false, false),
        ];
        assert_eq!(
            tags(highest_release(releases, "iii")).as_deref(),
            Some("iii/v0.27.0")
        );
        assert!(highest_release(vec![release("iii/v1.0.0", false, true)], "iii").is_none());
    }

    #[test]
    fn the_token_goes_to_the_github_api_only() {
        let token = || Some("secret".to_string());
        assert_eq!(
            api_authorization(GITHUB_API, token()).unwrap(),
            "token secret"
        );
        assert!(api_authorization("http://127.0.0.1:49531", token()).is_none());
        assert!(api_authorization("https://api.github.com.example", token()).is_none());
        assert!(api_authorization(GITHUB_API, None).is_none());
    }

    #[tokio::test]
    async fn a_download_never_carries_the_token() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::path("/asset"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bytes".to_vec()))
            .mount(&server)
            .await;
        // A client reads the token when it is built.
        let client = temp_env::with_vars(
            [
                ("III_GITHUB_TOKEN", Some("secret")),
                ("GITHUB_TOKEN", Some("secret")),
            ],
            || build_streaming_client().unwrap(),
        );
        client
            .get(format!("{}/asset", server.uri()))
            .send()
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn the_list_fallback_reads_every_page_and_keeps_the_highest_final_release() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        let entry = |tag: &str, prerelease: bool, draft: bool| {
            serde_json::json!({"tag_name": tag, "prerelease": prerelease, "draft": draft,
                "assets": []})
        };
        // The latest release is another tool's, so the list is read.
        Mock::given(matchers::path("/repos/iii-hq/iii/releases/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entry(
                "console/v2.0.0",
                false,
                false,
            )))
            .mount(&server)
            .await;
        // A full first page, so the second is read too.
        let mut first: Vec<_> = (0..RELEASE_LIST_PAGE_SIZE)
            .map(|n| entry(&format!("sdk/v1.0.{n}"), false, false))
            .collect();
        first[RELEASE_LIST_PAGE_SIZE - 1] = entry("iii/v0.27.0", false, false);
        Mock::given(matchers::path("/repos/iii-hq/iii/releases"))
            .and(matchers::query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(first))
            .mount(&server)
            .await;
        Mock::given(matchers::path("/repos/iii-hq/iii/releases"))
            .and(matchers::query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![
                entry("iii/v0.30.0", false, true),
                entry("iii/v0.29.0", true, false),
                entry("iii/v0.28.1", false, false),
                entry("iii/v0.26.0", false, false),
            ]))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let found = latest_release_by_prefix_at(
            &client,
            &server.uri(),
            &super::super::registry::SELF_SPEC,
            "iii",
        )
        .await
        .unwrap();
        assert_eq!(found.tag_name, "iii/v0.28.1");
        let pages = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/repos/iii-hq/iii/releases")
            .count();
        assert_eq!(pages, 2, "a short page ends the list");
    }

    /// Every page full up to the last one read: the highest might be further on, so the
    /// lookup fails rather than answer the best of what it read.
    #[tokio::test]
    async fn a_list_longer_than_the_pages_read_is_an_error_not_a_guess() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        let full: Vec<_> = (0..RELEASE_LIST_PAGE_SIZE)
            .map(|n| {
                serde_json::json!({"tag_name": format!("iii/v0.1.{n}"), "prerelease": false,
                    "draft": false, "assets": []})
            })
            .collect();
        Mock::given(matchers::path("/repos/iii-hq/iii/releases/latest"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(matchers::path("/repos/iii-hq/iii/releases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let error = latest_release_by_prefix_at(
            &client,
            &server.uri(),
            &super::super::registry::SELF_SPEC,
            "iii",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &error,
                IiiGithubError::Registry(RegistryError::ReleaseListTooLong { read, .. })
                    if *read == RELEASE_LIST_PAGES * RELEASE_LIST_PAGE_SIZE
            ),
            "{error}"
        );
        assert!(error.to_string().contains("Name the version"), "{error}");
        let pages = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/repos/iii-hq/iii/releases")
            .count();
        assert_eq!(pages, RELEASE_LIST_PAGES);
    }

    #[test]
    fn test_github_token_not_set() {
        // In test environment, token is typically not set
        // This just exercises the function
        let _ = github_token();
    }

    #[test]
    fn test_tag_matches_prefix() {
        assert!(tag_matches_prefix("iii/v0.10.0", "iii"));
        assert!(tag_matches_prefix("iii/v1.0.0", "iii"));
        assert!(!tag_matches_prefix("v0.10.0", "iii"));
        assert!(!tag_matches_prefix("console/v1.0.0", "iii"));
        assert!(!tag_matches_prefix("iii/0.10.0", "iii")); // missing 'v'
        assert!(!tag_matches_prefix("", "iii"));
    }

    #[test]
    fn test_latest_release_tag_validation_accepts_matching_prefix() {
        let release = Release {
            tag_name: "iii/v0.10.0".to_string(),
            prerelease: false,
            draft: false,
            html_url: String::new(),
            assets: vec![],
        };
        assert!(tag_matches_prefix(&release.tag_name, "iii"));
    }

    #[test]
    fn test_latest_release_tag_validation_rejects_wrong_prefix() {
        let release = Release {
            tag_name: "sdk/v1.0.0".to_string(),
            prerelease: false,
            draft: false,
            html_url: String::new(),
            assets: vec![],
        };
        assert!(!tag_matches_prefix(&release.tag_name, "iii"));
    }
}
