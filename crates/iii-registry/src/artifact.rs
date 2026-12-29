// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Resolving and downloading an artifact, whatever its kind.
//!
//! The kind of artifact is a parameter, not a given: the registry is meant to serve workers,
//! executables, kits and apps. Only [`ArtifactKind::Worker`] is resolved by the registry today;
//! the others are refused with [`UnsupportedKind`] before any request, and gain a route here
//! when the registry resolves them. What a resolve answers is the caller's to read: its shape
//! depends on the kind (a worker comes back with its dependency graph). An executable has no
//! graph to resolve: [`executable`] looks its builds up.

use std::{collections::BTreeMap, time::Duration};

use sha2::{Digest, Sha256};

use crate::http::{self, RegistryAuth, SendError};

/// What an artifact is. It decides which registry route resolves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArtifactKind {
    /// A worker, as Compose installs it: `POST /resolve`.
    Worker,
    /// A standalone executable, such as iii itself. The registry serves its builds from
    /// `GET /download/{name}` ([`executable`]) and refuses to resolve it into a worker graph.
    Executable,
    /// A kit. Not served by the registry yet.
    Kit,
    /// An app, such as the iii IDE. Not served by the registry yet.
    App,
}

impl ArtifactKind {
    /// The kind in a message: "worker", "executable", "kit" or "app".
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Executable => "executable",
            Self::Kit => "kit",
            Self::App => "app",
        }
    }

    /// The route that resolves this kind, or [`UnsupportedKind`] while the registry has none.
    pub fn resolve_route(self) -> Result<ResolveRoute, UnsupportedKind> {
        match self {
            Self::Worker => Ok(ResolveRoute {
                path: "/resolve",
                name_field: "worker",
            }),
            // Extension point: map a kind here once the registry resolves it.
            Self::Executable | Self::Kit | Self::App => Err(UnsupportedKind(self)),
        }
    }
}

impl std::fmt::Display for ArtifactKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.noun())
    }
}

/// Where the registry resolves one kind of artifact: the path under the registry, and the field
/// of the request body that names the artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveRoute {
    pub path: &'static str,
    pub name_field: &'static str,
}

/// A kind of artifact the registry does not serve yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the registry does not serve {}s yet", .0.noun())]
pub struct UnsupportedKind(pub ArtifactKind);

/// A resolve request is small and idempotent. A short transport outage or overloaded server
/// should not fail it.
pub const RESOLVE_ATTEMPTS: usize = 3;
const RESOLVE_RETRY_DELAY: Duration = Duration::from_millis(250);

/// One resolve: the artifact `name` of `kind`, in `version` (a range), built for `target`.
#[derive(Debug, Clone, Copy)]
pub struct ResolveRequest<'a> {
    pub kind: ArtifactKind,
    pub name: &'a str,
    pub version: &'a str,
    pub target: &'a str,
}

/// Why a resolve got no answer.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error(transparent)]
    Unsupported(#[from] UnsupportedKind),
    #[error("{0}")]
    Send(SendError),
}

/// Sends `request` to the registry reached at `endpoint`, retrying a transport failure, a 5xx,
/// a `408` or a `429`. The answer is returned whatever its status: what it means is the
/// caller's to read. `client` must come from [`http::client_builder`].
pub async fn resolve(
    client: &http::Client,
    endpoint: &str,
    request: &ResolveRequest<'_>,
    auth: &RegistryAuth,
) -> Result<reqwest::Response, ResolveError> {
    let route = request.kind.resolve_route()?;
    let url = format!("{endpoint}{}", route.path);
    let mut body = serde_json::json!({
        route.name_field: request.name,
        "version": request.version,
        "target": request.target,
    });
    if let Some(version) = crate::engine_version() {
        body["iii_version"] = version.into();
    }
    with_retries(|| http::send(client, reqwest::Method::POST, &url, Some(&body), auth))
        .await
        .map_err(ResolveError::Send)
}

/// The answer of `send`, sent again on a transport failure, a 5xx, a `408` or a `429`, up to
/// [`RESOLVE_ATTEMPTS`] times in all.
async fn with_retries<F, Fut>(send: F) -> Result<reqwest::Response, SendError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<reqwest::Response, SendError>>,
{
    for attempt in 1..RESOLVE_ATTEMPTS {
        let result = send().await;
        let should_retry = match &result {
            Err(SendError::Http(_) | SendError::Timeout(_)) => true,
            Err(SendError::Redirect(_)) => false,
            Ok(response) => {
                let status = response.status();
                status.is_server_error()
                    || status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            }
        };
        if !should_retry {
            return result;
        }
        tokio::time::sleep(RESOLVE_RETRY_DELAY * attempt as u32).await;
    }
    send().await
}

/// One version of a standalone executable, as `GET /download/{name}` answers it.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Executable {
    pub version: String,
    /// Its builds by target triple; none for a version published without them.
    #[serde(default)]
    pub binaries: Option<BTreeMap<String, ExecutableBuild>>,
}

/// The build of an [`Executable`] for one target.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ExecutableBuild {
    /// On the registry, which counts the download and redirects to the archive.
    pub url: String,
    /// The SHA-256 of the archive, in hex.
    pub sha256: String,
}

/// Asks the registry reached at `endpoint` for the executable `name` in `version`: an exact
/// version, or a release tag such as `latest`. `None` when it has no such version. It counts no
/// download: fetching a build's URL does. Retried as [`resolve`] is; the error is a message.
pub async fn executable(
    client: &http::Client,
    endpoint: &str,
    name: &str,
    version: &str,
    auth: &RegistryAuth,
) -> Result<Option<Executable>, String> {
    let mut url = url::Url::parse(&format!("{endpoint}/download/{name}"))
        .map_err(|error| format!("not a valid URL: {error}"))?;
    url.query_pairs_mut().append_pair("version", version);
    let response =
        with_retries(|| http::send(client, reqwest::Method::GET, url.as_str(), None, auth))
            .await
            .map_err(|error| error.to_string())?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status != reqwest::StatusCode::OK {
        return Err(format!("the registry answered {}", status.as_u16()));
    }
    response
        .json()
        .await
        .map(Some)
        .map_err(|error| format!("unexpected answer: {}", error.without_url()))
}

/// Downloads get their own budget: an artifact is megabytes over a link we do not control.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// A body that sends nothing for this long counts as broken off: a stalled CDN connection
/// otherwise sat about 30 s before it reset. Even a slow link delivers some bytes every fraction
/// of a second.
pub const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Marks an artifact fetch made on a CI runner, so the registry counts it as a CI download
/// (`ci_count`) rather than as a person installing it. A header, not a resolve field: a frozen
/// install replays the URLs recorded in a lock without resolving, and a URL that carried the flag
/// into a lock would mark a developer's later install as CI.
pub const CI_HEADER: &str = "x-iii-ci";

/// The client artifact fetches go through: the same `iii/<version>` user agent as a resolve,
/// and [`CI_HEADER`] on every request when `ci`. It follows no redirect itself: [`http::send`]
/// does, deciding at each hop whether the token may go along.
pub fn download_client(ci: bool) -> reqwest::Result<http::Client> {
    let mut builder = http::client_builder().timeout(DOWNLOAD_TIMEOUT);
    if ci {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(CI_HEADER, reqwest::header::HeaderValue::from_static("true"));
        builder = builder.default_headers(headers);
    }
    builder.build()
}

/// Why one artifact fetch failed, and whether fetching it again may help.
#[derive(Debug)]
pub struct FetchFailure {
    pub retry: bool,
    pub message: String,
    /// The registry itself answered `401`, with this body.
    pub registry_unauthorized: Option<String>,
    /// The registry itself answered `404`. A `404` from storage a redirect led to is not one:
    /// it says nothing about the registry's view of the artifact or of the token.
    pub not_found: bool,
}

impl FetchFailure {
    fn new(retry: bool, message: impl Into<String>) -> Self {
        Self {
            retry,
            message: message.into(),
            registry_unauthorized: None,
            not_found: false,
        }
    }
}

/// How a fetch is going, for a progress display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchProgress {
    /// The answer arrived; its length, when it gave one.
    Started(Option<u64>),
    /// This many bytes arrived so far.
    Received(u64),
}

/// A fetched artifact: its bytes, their SHA-256 (hex) and their count.
#[derive(Debug)]
pub struct Fetched {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub downloaded: u64,
}

/// One GET of an artifact at `url`, hashed as it arrives. The token goes only to the registry
/// `auth` names; a redirect to a presigned URL elsewhere is followed without it. The error says
/// whether fetching it again may help: a connection that failed, broke off or stalled, or a 5xx,
/// may; any other status, or an attempt that ran out the whole [`DOWNLOAD_TIMEOUT`], will not.
/// `headers_timeout` is how long the response headers may take.
pub async fn fetch(
    client: &http::Client,
    url: &str,
    auth: &RegistryAuth,
    headers_timeout: Duration,
    mut progress: impl FnMut(FetchProgress),
) -> Result<Fetched, FetchFailure> {
    let mut response = tokio::time::timeout(
        headers_timeout,
        http::send(client, reqwest::Method::GET, url, None, auth),
    )
    .await
    .map_err(|_| {
        FetchFailure::new(
            true,
            format!("no response for {}s", headers_timeout.as_secs()),
        )
    })?
    .map_err(|err| {
        let retry = matches!(err, SendError::Http(_)) && (err.is_connect() || !err.is_timeout());
        FetchFailure::new(retry, err.to_string())
    })?;
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        // Never the URL: past the registry's redirect it is a presigned one, signature and all.
        // Never the reason phrase the server sent either, which could hold anything (a token
        // among it): only the status and its standard reason.
        let kind = if status.is_client_error() {
            "client"
        } else {
            "server"
        };
        let mut message = format!(
            "HTTP status {kind} error ({} {})",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )
        .replace(" )", ")");
        if url::Url::parse(url).is_ok_and(|first| first.origin() != response.url().origin()) {
            message.push_str(" from the location it was redirected to");
        }
        let mut failure = FetchFailure::new(status.is_server_error(), message);
        let from_registry = auth.is_registry(response.url());
        failure.not_found = status == reqwest::StatusCode::NOT_FOUND && from_registry;
        if status == reqwest::StatusCode::UNAUTHORIZED && from_registry {
            failure.registry_unauthorized = Some(refusal_body(response).await);
        }
        return Err(failure);
    }
    if response.status().is_redirection() {
        return Err(FetchFailure::new(
            false,
            format!("HTTP {} without a usable Location", response.status()),
        ));
    }
    progress(FetchProgress::Started(response.content_length()));

    let capacity = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or_default()
        .min(8 * 1024 * 1024);
    let mut bytes = Vec::with_capacity(capacity);
    let mut hasher = Sha256::new();
    let mut downloaded = 0_u64;
    while let Some(chunk) = tokio::time::timeout(DOWNLOAD_STALL_TIMEOUT, response.chunk())
        .await
        .map_err(|_| {
            FetchFailure::new(
                true,
                format!("no data for {}s", DOWNLOAD_STALL_TIMEOUT.as_secs()),
            )
        })?
        .map_err(|err| FetchFailure::new(!err.is_timeout(), err.without_url().to_string()))?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        hasher.update(&chunk);
        bytes.extend_from_slice(&chunk);
        progress(FetchProgress::Received(downloaded));
    }
    Ok(Fetched {
        bytes,
        sha256: hex::encode(hasher.finalize()),
        downloaded,
    })
}

/// The most of a refusal's body read for its diagnostic: a registry error is a short JSON object.
const REFUSAL_BODY_LIMIT: usize = 8 * 1024;
/// How long a refusal's body may take. The status already arrived; a body that stalls must not
/// hold the install (and its cache lock) until the whole download budget runs out.
const REFUSAL_BODY_TIMEOUT: Duration = Duration::from_secs(2);

/// Up to [`REFUSAL_BODY_LIMIT`] bytes of `response`'s body, read within [`REFUSAL_BODY_TIMEOUT`].
/// Empty when the read fails or runs out of time, so the caller falls back to its generic
/// diagnostic.
async fn refusal_body(mut response: reqwest::Response) -> String {
    let read = async {
        let mut bytes = Vec::new();
        while bytes.len() < REFUSAL_BODY_LIMIT {
            match response.chunk().await {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
                Ok(None) => break,
                Err(_) => return None,
            }
        }
        bytes.truncate(REFUSAL_BODY_LIMIT);
        Some(String::from_utf8_lossy(&bytes).into_owned())
    };
    tokio::time::timeout(REFUSAL_BODY_TIMEOUT, read)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_workers_have_a_route() {
        let route = ArtifactKind::Worker.resolve_route().unwrap();
        assert_eq!(route.path, "/resolve");
        assert_eq!(route.name_field, "worker");
        for kind in [
            ArtifactKind::Executable,
            ArtifactKind::Kit,
            ArtifactKind::App,
        ] {
            let error = kind.resolve_route().unwrap_err();
            assert_eq!(error, UnsupportedKind(kind));
            assert_eq!(
                error.to_string(),
                format!("the registry does not serve {}s yet", kind.noun())
            );
        }
    }

    #[tokio::test]
    async fn an_unsupported_kind_sends_nothing() {
        let client = http::client_builder().build().unwrap();
        let request = ResolveRequest {
            kind: ArtifactKind::App,
            name: "ide",
            version: "*",
            target: "x86_64-unknown-linux-gnu",
        };
        // An unreachable endpoint: a request would fail differently.
        let error = resolve(
            &client,
            "http://127.0.0.1:9",
            &request,
            &RegistryAuth::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ResolveError::Unsupported(UnsupportedKind(ArtifactKind::App))
        ));
    }

    #[tokio::test]
    async fn an_executable_is_looked_up_by_version_or_tag() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        let answer = |version: &str, body: serde_json::Value| {
            Mock::given(matchers::method("GET"))
                .and(matchers::path("/download/iii"))
                .and(matchers::query_param("version", version))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
        };
        answer(
            "latest",
            serde_json::json!({"name": "iii", "type": "executable", "version": "0.28.2",
                "config": null, "visibility": "public",
                "binaries": {"x86_64-unknown-linux-musl": {"url": "https://r/a", "sha256": "ab"}}}),
        )
        .mount(&server)
        .await;
        // A `+` is part of the version, not a space.
        answer(
            "0.25.1+build",
            serde_json::json!({"type": "executable", "version": "0.25.1+build", "binaries": null}),
        )
        .mount(&server)
        .await;
        Mock::given(matchers::query_param("version", "0.1.0"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let client = http::client_builder().build().unwrap();
        let endpoint = server.uri();
        let find = |version: &'static str| {
            let (client, endpoint) = (&client, &endpoint);
            async move { executable(client, endpoint, "iii", version, &RegistryAuth::default()).await }
        };

        let latest = find("latest").await.unwrap().unwrap();
        assert_eq!(latest.version, "0.28.2");
        let build = &latest.binaries.unwrap()["x86_64-unknown-linux-musl"];
        assert_eq!(
            (build.url.as_str(), build.sha256.as_str()),
            ("https://r/a", "ab")
        );
        let bare = find("0.25.1+build").await.unwrap().unwrap();
        assert!(bare.binaries.is_none());
        assert!(find("9.9.9").await.unwrap().is_none());
        assert_eq!(
            find("0.1.0").await.unwrap_err(),
            "the registry answered 403"
        );
    }

    #[tokio::test]
    async fn an_executable_lookup_is_retried_while_the_registry_is_down() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::path("/download/iii"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(matchers::path("/download/iii"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": "0.28.2"})),
            )
            .mount(&server)
            .await;
        let client = http::client_builder().build().unwrap();
        let found = executable(
            &client,
            &server.uri(),
            "iii",
            "latest",
            &RegistryAuth::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.version, "0.28.2");
    }

    #[tokio::test]
    async fn a_refusal_body_that_stalls_falls_back_to_nothing() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            // The headers promise 100 bytes; the body stalls after a few.
            let _ = stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 100\r\n\r\npartial");
            std::thread::sleep(REFUSAL_BODY_TIMEOUT * 4);
        });
        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(refusal_body(response).await, "");
        assert!(started.elapsed() < REFUSAL_BODY_TIMEOUT * 2);
    }

    /// A connection that is never made (here the TLS handshake gets no answer) is worth another
    /// attempt, though it is a timeout: the whole download's budget did not run out.
    #[tokio::test]
    async fn a_connection_that_times_out_may_be_tried_again() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/artifact", silent.local_addr().unwrap());
        let Err(failure) = fetch(
            &http::client_builder().build().unwrap(),
            &url,
            &RegistryAuth::default(),
            http::CONNECT_TIMEOUT * 4,
            |_| {},
        )
        .await
        else {
            panic!("nobody answers there");
        };
        assert!(failure.retry, "{}", failure.message);
        assert!(!failure.message.contains("no response for"));
    }

    #[tokio::test]
    async fn a_failed_download_never_repeats_the_reason_phrase() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let _ =
                stream.write_all(b"HTTP/1.1 403 wdt_secretInReason\r\ncontent-length: 0\r\n\r\n");
        });
        let client = http::client_builder().build().unwrap();
        let failure = fetch(
            &client,
            &format!("http://{address}/a"),
            &RegistryAuth::default(),
            Duration::from_secs(5),
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(failure.message, "HTTP status client error (403 Forbidden)");
        assert!(!failure.retry);
    }

    #[tokio::test]
    async fn a_refusal_body_is_capped() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::method("GET"))
            .respond_with(ResponseTemplate::new(401).set_body_string("x".repeat(100_000)))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let response = client.get(server.uri()).send().await.unwrap();
        assert_eq!(refusal_body(response).await.len(), REFUSAL_BODY_LIMIT);
    }
}
