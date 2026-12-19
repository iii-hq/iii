// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Publishing a bundle as a private worker: release, assets, presigned upload, publish. Signed in
//! with a token iii cloud gives the team (`Authorization: Bearer`), or with a publish key
//! (`X-API-Key`), never both on one request.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iii_compose::registry::{RegistryArtifact, ResolvedPackage};
use reqwest::{Method, StatusCode};
use semver::Version;
use serde_json::{Value, json};

use super::CliError;
use super::binary::Built;
use super::bundle::Bundle;
use crate::cli::cloud::{self, Credential, TOKEN_ENV, Team};

const KEY_ENV: &str = "REGISTRY_API_KEY";
const KEY_FILE: &str = "~/.iii/registry-api-key";
const URL_ENV: &str = "III_REGISTRY_URL";
/// A token is asked for again when less than this is left of it.
const MARGIN: Duration = Duration::from_secs(60);
/// The longest a token iii cloud gives lives, whatever its `expires_at` says.
const LIFETIME: Duration = Duration::from_secs(600);

/// One file of a release; `target` is set for a binary's.
struct Asset<'a> {
    file: String,
    target: Option<&'a str>,
    sha256: &'a str,
    bytes: &'a [u8],
}

pub struct Registry {
    http: reqwest::Client,
    base: String,
    auth: Auth,
}

enum Auth {
    /// A publish key of the organization, where it was found, and whether it stands in for an
    /// iii cloud that publishes no workers on its server yet.
    Key {
        key: String,
        from: &'static str,
        instead_of_cloud: bool,
    },
    /// Tokens iii cloud gives the team, and the team's scope (`acme`, without `@`).
    Cloud { tokens: Tokens, scope: String },
}

/// Where the iii cloud credential came from: what messages call it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Signer {
    ApiKey,
    GithubActions,
    Session,
}

impl Signer {
    fn text(self) -> &'static str {
        match self {
            Self::ApiKey => "the API key in III_TOKEN",
            Self::GithubActions => "the environment's GitHub Actions key",
            Self::Session => "your `iii cloud login` session",
        }
    }
}

/// Where `iii build --publish` signs in: the iii cloud, and what picks a team or an environment.
pub struct SignIn<'a> {
    pub cloud_url: &'a str,
    /// A session's team, by slug or id (`--team`).
    pub team: Option<&'a str>,
    /// In GitHub Actions, the environment whose key signs in, when several trust the branch.
    pub env: Option<&'a str>,
}

/// The key the `registry` CLI saved in `~/.iii/registry-api-key`.
fn saved_key(home: Option<&Path>) -> Option<String> {
    let text = std::fs::read_to_string(home?.join(".iii/registry-api-key")).ok()?;
    Some(text.trim().to_string()).filter(|k| !k.is_empty())
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("iii/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("a default HTTP client")
}

/// Tokens iii cloud gives for publishing the team's private workers
/// (`POST /api/v1/teams/{team}/workers/publish-token`), asked for with the cloud credential. One
/// is held while more than [`MARGIN`] of it is left; it is never written anywhere.
struct Tokens {
    http: reqwest::Client,
    cloud: String,
    credential: String,
    signer: Signer,
    team_id: String,
    team: String,
    held: Mutex<Option<(String, Instant)>>,
}

/// A token iii cloud gave, where it publishes, and the team's scope.
struct Minted {
    token: String,
    url: String,
    scope: String,
}

/// iii cloud gave no token: why, and whether this server publishes no workers yet
/// (`503 NOT_CONFIGURED`), the one refusal the saved key may stand in for. A missing permission,
/// a role, another team or a server that is down stay errors.
struct Refused {
    error: CliError,
    not_configured: bool,
}

impl From<CliError> for Refused {
    fn from(error: CliError) -> Self {
        Self {
            error,
            not_configured: false,
        }
    }
}

impl From<Refused> for CliError {
    fn from(refused: Refused) -> Self {
        refused.error
    }
}

impl Tokens {
    /// A token with more than [`MARGIN`] left: the one held, else a new one.
    async fn current(&self) -> Result<String, CliError> {
        let held = self
            .held
            .lock()
            .expect("the token lock")
            .as_ref()
            .filter(|(_, until)| until.saturating_duration_since(Instant::now()) > MARGIN)
            .map(|(token, _)| token.clone());
        match held {
            Some(token) => Ok(token),
            None => Ok(self.mint().await?.token),
        }
    }

    /// Drops the token held, so the next request asks for a new one.
    fn forget(&self) {
        *self.held.lock().expect("the token lock") = None;
    }

    async fn mint(&self) -> Result<Minted, Refused> {
        let url = format!(
            "{}/api/v1/teams/{}/workers/publish-token",
            self.cloud,
            segment(&self.team_id)
        );
        let response = self
            .http
            .post(url)
            .bearer_auth(&self.credential)
            .send()
            .await
            .map_err(|e| unreachable_cloud(&self.cloud, e))?;
        // When the answer arrived: `expires_in` counts from here.
        let arrived = Instant::now();
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(Refused {
                error: self.refusal(status, &body),
                not_configured: status == 503 && body["code"] == json!("NOT_CONFIGURED"),
            });
        }
        let field = |key: &str| body[key].as_str().filter(|v| !v.is_empty());
        let (Some(token), Some(url), Some(scope)) = (
            field("token"),
            field("url"),
            field("scope").and_then(|s| s.strip_prefix('@')),
        ) else {
            return Err(unexpected(&self.cloud, "workers.publish_token").into());
        };
        // The token goes only over https, or http to a loopback host.
        cloud::secure_url(url)?;
        // How long it lives, at most [`LIFETIME`]: `expires_in`, the seconds iii cloud counted,
        // from when the answer arrived, so this machine's clock plays no part. Only an iii cloud
        // that does not send it is read by `expires_at` against this machine's clock, where a clock
        // that runs ahead shortens the token and one that runs late is caught by the registry's
        // `401 token_expired`. With neither, [`LIFETIME`].
        let lasts = match body["expires_in"].as_u64() {
            Some(seconds) => Duration::from_secs(seconds).min(LIFETIME),
            None => field("expires_at")
                .and_then(|at| at.parse::<jiff::Timestamp>().ok())
                .map_or(LIFETIME, |at| {
                    let left = at.as_second() - jiff::Timestamp::now().as_second();
                    Duration::from_secs(left.clamp(0, LIFETIME.as_secs() as i64) as u64)
                }),
        };
        *self.held.lock().expect("the token lock") = Some((token.to_string(), arrived + lasts));
        Ok(Minted {
            token: token.to_string(),
            url: url.trim_end_matches('/').to_string(),
            scope: scope.to_string(),
        })
    }

    /// iii cloud did not give a token: why, and what to do.
    fn refusal(&self, status: u16, body: &Value) -> CliError {
        let (team, signer) = (&self.team, self.signer);
        match (status, body["code"].as_str().unwrap_or_default()) {
            // Only a server without the cloud's publishing (self-hosted, staging) says it, and only
            // with no saved key to stand in: the one message that names the registry, since a key
            // of it is the only way out there.
            (503, "NOT_CONFIGURED") => CliError::failed(format!(
                "iii cloud at {} doesn't publish private workers (publishing isn't set up on this server): set {KEY_ENV} to a key of your registry organization",
                self.cloud
            )),
            (503, _) => CliError::failed(
                "publishing private workers isn't available in iii cloud right now: run `iii build --publish` again in a minute",
            ),
            (401, _) if signer == Signer::Session => {
                CliError::usage("your iii cloud session ended: run `iii cloud login` again")
            }
            (401, _) => CliError::usage(format!(
                "{} can't publish private workers: it lacks the `publish` permission. Create a key with `publish` on the team's API keys page{}",
                signer.text(),
                if signer == Signer::GithubActions {
                    ""
                } else {
                    ", and set III_TOKEN to it"
                }
            )),
            (403, _) => CliError::usage(format!(
                "publishing team {team}'s private workers needs the Developer role or above{}: ask an Owner or an Admin of the team",
                if signer == Signer::Session {
                    ""
                } else {
                    " (an API key acts with the role of the person who created it)"
                }
            )),
            (404, _) if signer == Signer::Session => CliError::usage(format!(
                "iii cloud has no team {team} for {}: check --team and --cloud-url",
                signer.text()
            )),
            // A key names its own team (`team_of`), so `--team` is not the cause: the control
            // plane lacks the route.
            (404, _) => CliError::usage(format!(
                "iii cloud at {} has no route to publish private workers: it is an older or self-hosted control plane. Check --cloud-url",
                self.cloud
            )),
            _ => CliError::failed(format!(
                "iii cloud did not give a token to publish private workers (HTTP {status}){}",
                body["message"]
                    .as_str()
                    .map_or(String::new(), |m| format!(": {m}"))
            )),
        }
    }
}

fn unreachable_cloud(cloud: &str, e: reqwest::Error) -> CliError {
    CliError::failed(format!(
        "cannot reach iii cloud at {cloud}: {}. Check the address (--cloud-url, III_CLOUD_URL) and your network",
        e.without_url()
    ))
}

fn unexpected(cloud: &str, operation: &str) -> CliError {
    CliError::failed(format!(
        "iii cloud at {cloud} sent an unexpected `{operation}` answer: check --cloud-url, it is the address of iii cloud"
    ))
}

/// `GET <cloud><path>` with the credential: iii cloud's answer, or why it refused.
async fn cloud_get(
    http: &reqwest::Client,
    cloud: &str,
    path: &str,
    credential: &str,
    signer: Signer,
) -> Result<Value, CliError> {
    let response = http
        .get(format!("{cloud}{path}"))
        .bearer_auth(credential)
        .send()
        .await
        .map_err(|e| unreachable_cloud(cloud, e))?;
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let message = body["message"].as_str().filter(|m| !m.is_empty());
    match status {
        200..=299 => Ok(body),
        401 if signer == Signer::Session => Err(CliError::usage(
            "your iii cloud session ended: run `iii cloud login` again",
        )),
        401 => Err(CliError::usage(format!(
            "iii cloud did not accept {} ({}): set III_TOKEN to a valid API key, or sign in with `iii cloud login`",
            signer.text(),
            message.unwrap_or("not valid")
        ))),
        _ => Err(CliError::failed(format!(
            "iii cloud answered HTTP {status}{}",
            message.map_or(String::new(), |m| format!(": {m}"))
        ))),
    }
}

/// The team whose private workers are published: an API key's own (`keys.current`); for a
/// session, the one `wanted` names, else the only one, as `iii cloud deploy` picks it.
async fn team_of(
    http: &reqwest::Client,
    cloud: &str,
    credential: &str,
    signer: Signer,
    wanted: Option<&str>,
) -> Result<(String, String), CliError> {
    if signer == Signer::Session {
        let me = cloud_get(http, cloud, "/api/v1/me", credential, signer).await?;
        let teams: Vec<Team> = serde_json::from_value(me["teams"].clone())
            .map_err(|_| unexpected(cloud, "identity.me"))?;
        let team = cloud::pick_team(&teams, wanted)?;
        return Ok((team.id.clone(), team.slug.clone()));
    }
    let key = cloud_get(http, cloud, "/api/v1/api-key", credential, signer).await?;
    let team: Team = serde_json::from_value(key["team"].clone())
        .map_err(|_| unexpected(cloud, "keys.current"))?;
    if let Some(w) = wanted
        && w != team.slug
        && w != team.id
    {
        return Err(CliError::usage(format!(
            "{} is of team `{}`: drop --team, or use a key of the team you mean",
            signer.text(),
            team.slug
        )));
    }
    Ok((team.id, team.slug))
}

/// A refusal on the way to publishing with iii cloud's token, by its code: the status and code
/// only, never the text sent with them.
fn cloud_refusal(status: StatusCode, body: &Value, scope: &str) -> CliError {
    let code = body["code"]
        .as_str()
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
    let http = match code {
        Some(code) => format!("HTTP {}, {code}", status.as_u16()),
        None => format!("HTTP {}", status.as_u16()),
    };
    match (status.as_u16(), code) {
        (401, Some("token_expired")) => CliError::failed(format!(
            "iii cloud's token for publishing private workers was refused as expired, a new one too ({http}): run `iii build --publish` again in a few minutes"
        )),
        (401, _) => CliError::failed(format!(
            "iii cloud's token for publishing private workers was refused ({http}): run `iii build --publish` again in a minute"
        )),
        (403, Some("cloud_publishes_private_only")) => CliError::usage(format!(
            "this worker is public, and iii cloud publishes private workers only ({http}): rename the container to publish it as a new private worker"
        )),
        (403, Some("scope_mismatch")) => CliError::usage(format!(
            "this worker's name is outside the team's scope @{scope} ({http})"
        )),
        (403, Some("private_publishing_suspended")) => CliError::failed(format!(
            "publishing the team's private workers is suspended ({http}): contact iii support"
        )),
        (503, _) => CliError::failed(format!(
            "publishing private workers isn't available right now ({http}): run `iii build --publish` again in a minute"
        )),
        _ => CliError::failed(format!(
            "iii cloud refused a step of publishing private workers ({http})"
        )),
    }
}

fn segment(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn error_text(body: &Value) -> String {
    body["error"]
        .as_str()
        .map_or_else(|| body.to_string(), String::from)
}

/// The version of a worker that is not published yet: the one its `package.json`,
/// `pyproject.toml` or `Cargo.toml` (a plain string) declares, else `0.1.0`.
pub fn declared_version(dir: &Path) -> String {
    let json = std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["version"].as_str().map(String::from));
    let toml = || {
        ["pyproject.toml", "Cargo.toml"].iter().find_map(|file| {
            let doc: toml::Value =
                toml::from_str(&std::fs::read_to_string(dir.join(file)).ok()?).ok()?;
            ["project", "package"]
                .iter()
                .find_map(|t| doc.get(t)?.get("version")?.as_str().map(String::from))
        })
    };
    json.or_else(toml)
        .filter(|v| Version::parse(v).is_ok())
        .unwrap_or_else(|| "0.1.0".to_string())
}

/// The highest published release (a prerelease is never the latest), from the answer of `GET /w/:name/versions`.
pub fn latest_of(versions: &Value) -> Option<Version> {
    versions["versions"]
        .as_array()?
        .iter()
        .filter_map(|v| Version::parse(v["version"].as_str()?).ok())
        .filter(|v| v.pre.is_empty())
        .max()
}

/// The next patch over `latest`.
pub fn next_patch(latest: &Version) -> Version {
    Version::new(latest.major, latest.minor, latest.patch + 1)
}

impl Registry {
    /// Signs in, in this order: [`KEY_ENV`] when it is set, a publish key; else the iii cloud
    /// credential `iii cloud` would use (`III_TOKEN`, GitHub Actions' OIDC token, the
    /// `iii cloud login` session), for tokens of the team; else the key in [`KEY_FILE`].
    pub async fn sign_in(
        at: &SignIn<'_>,
        var: &dyn Fn(&str) -> Option<String>,
        home: Option<&Path>,
    ) -> Result<Self, CliError> {
        let registry_url = || {
            var(URL_ENV)
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| iii_registry::DEFAULT_REGISTRY.to_string())
        };
        if let Some(key) = var(KEY_ENV)
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
        {
            return Ok(Self::with_key(&registry_url(), key, KEY_ENV));
        }
        // `III_TOKEN`, then GitHub Actions' OIDC token, then the saved session, as `iii cloud`.
        let found = cloud::find_credential(at.cloud_url, at.env, var, None)
            .await
            .map_err(|e| CliError {
                // GitHub Actions' refusal of several environments names `iii cloud deploy`.
                message: e
                    .message
                    .replace("iii cloud deploy --env", "iii build --publish --env"),
                ..e
            })?;
        let found = match (found, home.map(cloud::session_file)) {
            (Some(found), _) => Some(found),
            (None, None) => None,
            (None, Some(sessions)) => match cloud::saved_session(&sessions, at.cloud_url) {
                Ok(session) => session.map(Credential::Session),
                // An unreadable sessions file does not hide the saved key, which worked before.
                Err(e) if saved_key(home).is_some() => {
                    eprintln!("warning: {}", e.message);
                    None
                }
                Err(e) => return Err(e),
            },
        };
        if let Some(credential) = found {
            return match Self::with_cloud(at, credential).await {
                Ok(registry) => Ok(registry),
                Err(Refused {
                    not_configured: true,
                    error,
                }) => match saved_key(home) {
                    Some(key) => {
                        Ok(Self::with_key(&registry_url(), key, KEY_FILE).instead_of_cloud())
                    }
                    None => Err(error),
                },
                Err(refused) => Err(refused.error),
            };
        }
        if let Some(key) = saved_key(home) {
            return Ok(Self::with_key(&registry_url(), key, KEY_FILE));
        }
        let github = if var("GITHUB_ACTIONS").as_deref() == Some("true") {
            "; or give the job `permissions: id-token: write` to sign in with the environment's GitHub Actions key"
        } else {
            ""
        };
        Err(CliError::usage(format!(
            "not signed in to iii cloud: run `iii cloud login`, or set {TOKEN_ENV} to an API key (iii_…) with the `publish` permission{github}"
        )))
    }

    /// A publish key for `base`, as `REGISTRY_API_KEY` gives it.
    #[cfg(test)]
    pub fn new(base: &str, key: String) -> Self {
        Self::with_key(base, key, KEY_ENV)
    }

    fn with_key(base: &str, key: String, from: &'static str) -> Self {
        Self {
            http: client(),
            base: base.trim_end_matches('/').to_string(),
            auth: Auth::Key {
                key,
                from,
                instead_of_cloud: false,
            },
        }
    }

    /// The saved key, standing in for an iii cloud that publishes no workers on its server yet.
    fn instead_of_cloud(mut self) -> Self {
        if let Auth::Key {
            instead_of_cloud, ..
        } = &mut self.auth
        {
            *instead_of_cloud = true;
        }
        self
    }

    /// Publishes with tokens iii cloud gives the credential's team: the first says where and
    /// under which scope.
    async fn with_cloud(at: &SignIn<'_>, credential: Credential) -> Result<Self, Refused> {
        let cloud = at.cloud_url.trim_end_matches('/').to_string();
        let (signer, credential) = match credential {
            Credential::ApiKey(token) => (Signer::ApiKey, token),
            Credential::GithubActions(token) => (Signer::GithubActions, token),
            Credential::Session(session) => (Signer::Session, session.token),
        };
        let http = client();
        let (team_id, team) = team_of(&http, &cloud, &credential, signer, at.team).await?;
        let tokens = Tokens {
            http: http.clone(),
            cloud,
            credential,
            signer,
            team_id,
            team,
            held: Mutex::new(None),
        };
        let first = tokens.mint().await?;
        Ok(Self {
            http,
            base: first.url,
            auth: Auth::Cloud {
                tokens,
                scope: first.scope,
            },
        })
    }

    /// What it signs in with, for the line `iii build --publish` prints first.
    pub fn signed_in_with(&self) -> String {
        match &self.auth {
            Auth::Key {
                from,
                instead_of_cloud: true,
                ..
            } => format!(
                "iii cloud can't publish workers on this server yet: publishing with the registry publish key saved in {from}"
            ),
            Auth::Key { from, .. } => format!("publishing with the registry publish key in {from}"),
            Auth::Cloud { tokens, .. } => format!(
                "publishing team {}'s private workers with {}",
                tokens.team,
                tokens.signer.text()
            ),
        }
    }

    /// Who answers, as messages name it.
    fn who(&self) -> &'static str {
        match self.auth {
            Auth::Key { .. } => "the registry",
            Auth::Cloud { .. } => "iii cloud",
        }
    }

    /// One call with the key, or with the token held. A token the registry finds expired is
    /// replaced, and the call sent again, once.
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), CliError> {
        let mut renewed = false;
        loop {
            let mut request = self
                .http
                .request(method.clone(), format!("{}{path}", self.base));
            request = match &self.auth {
                Auth::Key { key, .. } => request.header("X-API-Key", key),
                Auth::Cloud { tokens, .. } => request.bearer_auth(tokens.current().await?),
            };
            if let Some(body) = body {
                request = request.json(body);
            }
            let unreachable = |e: reqwest::Error| match self.auth {
                Auth::Key { .. } => CliError::failed(format!(
                    "cannot reach the registry at {}: {}. Check your network, or {URL_ENV}",
                    self.base,
                    e.without_url()
                )),
                Auth::Cloud { .. } => CliError::failed(format!(
                    "cannot reach iii cloud's private workers at {}: {}. Check your network",
                    self.base,
                    e.without_url()
                )),
            };
            let response = request.send().await.map_err(unreachable)?;
            let status = response.status();
            let text = response.text().await.map_err(unreachable)?;
            let parsed = serde_json::from_str(&text).unwrap_or(Value::String(text));
            if let Auth::Cloud { tokens, .. } = &self.auth
                && status == StatusCode::UNAUTHORIZED
                && parsed["code"] == json!("token_expired")
                && !renewed
            {
                renewed = true;
                tokens.forget();
                continue;
            }
            return Ok((status, parsed));
        }
    }

    /// A refused call: what the registry said, and for a bad key what to do; with iii cloud's
    /// token, its status and code.
    fn refusal(&self, path: &str, status: StatusCode, body: &Value) -> CliError {
        if let Auth::Cloud { scope, .. } = &self.auth {
            return cloud_refusal(status, body, scope);
        }
        let fix = if status == StatusCode::UNAUTHORIZED {
            format!(". Run `registry login`, or check {KEY_ENV}")
        } else {
            String::new()
        };
        CliError::failed(format!(
            "{}{path} -> {status}: {}{fix}",
            self.base,
            error_text(body)
        ))
    }

    async fn ok(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CliError> {
        let (status, body) = self.request(method, path, body).await?;
        if status.is_success() {
            Ok(body)
        } else {
            Err(self.refusal(path, status, &body))
        }
    }

    /// The scope private workers are published under: the key's organization's handle, or the
    /// team's scope iii cloud named.
    pub async fn scope(&self) -> Result<String, CliError> {
        if let Auth::Cloud { scope, .. } = &self.auth {
            return Ok(scope.clone());
        }
        let who = self.ok(Method::GET, "/whoami", None).await?;
        who["author"]["handle"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| {
                CliError::usage(
                    "this publish key belongs to no organization, so it has no @scope to publish private workers under: use a key of your organization",
                )
            })
    }

    /// The highest published version of `name`; `None` when it was never published.
    pub async fn latest(&self, name: &str) -> Result<Option<Version>, CliError> {
        let path = format!("/w/{}/versions", segment(name));
        let (status, body) = self.request(Method::GET, &path, None).await?;
        match status {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => Ok(latest_of(&body)),
            s => Err(self.refusal(&path, s, &body)),
        }
    }

    /// The sha256 of what is published as `name@version`: a bundle's under the empty key, a
    /// binary's per target.
    pub async fn shas_of(
        &self,
        name: &str,
        version: &Version,
    ) -> Result<BTreeMap<String, String>, CliError> {
        let path = format!(
            "/download/{}?version={}&ci=true&force=true",
            segment(name),
            segment(&version.to_string())
        );
        let body = self.ok(Method::GET, &path, None).await?;
        let shas = if let Some(sha) = body["sha256"].as_str() {
            BTreeMap::from([(String::new(), sha.to_ascii_lowercase())])
        } else {
            // A binary: `{binaries: {target: {url, sha256}}}`.
            body["binaries"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(t, a)| Some((t.clone(), a["sha256"].as_str()?.to_ascii_lowercase())))
                .collect()
        };
        if shas.is_empty() {
            return Err(CliError::failed(format!(
                "{} sent no sha256 for {name}@{version}",
                self.who()
            )));
        }
        Ok(shas)
    }

    /// The sha256 of the bundle published as `name@version`.
    pub async fn sha256_of(&self, name: &str, version: &Version) -> Result<String, CliError> {
        let mut shas = self.shas_of(name, version).await?;
        shas.remove("").ok_or_else(|| {
            CliError::failed(format!(
                "{} sent no sha256 for {name}@{version}",
                self.who()
            ))
        })
    }

    /// `name@version` as the lock records it, from `POST /resolve` (which takes the publish key or
    /// the token).
    /// `target` is the one a binary is resolved for (the cloud's, not this host's).
    pub async fn resolve(
        &self,
        name: &str,
        version: &Version,
        target: Option<&str>,
    ) -> Result<ResolvedPackage, CliError> {
        let body = json!({
            "worker": name,
            "version": version.to_string(),
            "target": target.unwrap_or(iii_compose::registry::host_target()),
        });
        let answer = self.ok(Method::POST, "/resolve", Some(&body)).await?;
        let node = answer["graph"]
            .as_array()
            .and_then(|g| g.iter().find(|n| n["name"] == json!(name)))
            .ok_or_else(|| {
                CliError::failed(format!("{} did not resolve {name}@{version}", self.who()))
            })?;
        let binaries: BTreeMap<String, RegistryArtifact> = match &node["binaries"] {
            Value::Null => BTreeMap::new(),
            given => serde_json::from_value(given.clone()).map_err(|e| {
                CliError::failed(format!(
                    "{} resolved {name}@{version} with binaries this iii cannot read ({e}): update iii",
                    self.who()
                ))
            })?,
        };
        if !binaries.is_empty() {
            return Ok(ResolvedPackage {
                name: name.to_string(),
                alias_of: None,
                registry: iii_registry::DEFAULT_REGISTRY.to_string(),
                author: self.author(node),
                version: version.to_string(),
                kind: "binary".to_string(),
                artifacts: binaries
                    .into_iter()
                    .map(|(t, a)| {
                        let sha256 = a.sha256.to_ascii_lowercase();
                        (t, RegistryArtifact { sha256, ..a })
                    })
                    .collect(),
                default_config: None,
            });
        }
        let (Some(url), Some(sha)) = (node["archive_url"].as_str(), node["sha256"].as_str()) else {
            return Err(CliError::failed(format!(
                "{} resolved {name}@{version} without an archive: publish it again",
                self.who()
            )));
        };
        Ok(ResolvedPackage {
            name: name.to_string(),
            alias_of: None,
            // The official registry, whatever `base` is: the compose file names the package
            // `package://<scope>/<name>`, which a lock validates only against this registry, and
            // iii cloud reads `DEFAULT_REGISTRY` as its own registry (another one is never asked
            // about nor named in the token that downloads a team's private workers).
            registry: iii_registry::DEFAULT_REGISTRY.to_string(),
            author: self.author(node),
            version: version.to_string(),
            kind: "bundle".to_string(),
            artifacts: std::iter::once((
                iii_compose::registry::host_target().to_string(),
                RegistryArtifact {
                    sha256: sha.to_ascii_lowercase(),
                    url: url.to_string(),
                },
            ))
            .collect(),
            default_config: None,
        })
    }

    /// iii fx: the author of a `/resolve` graph node, which compose's trust rule reads from the
    /// lock. Kept only when the registry that answered is the default one: [`Self::resolve`]
    /// locks the default registry whatever `base` is, and another registry can name any author.
    fn author(&self, node: &Value) -> Option<String> {
        let default = iii_registry::credentials::RegistryOrigin::default_registry();
        url::Url::parse(&self.base)
            .ok()
            .and_then(|base| iii_registry::credentials::RegistryOrigin::of(&base))
            .filter(|origin| *origin == default)
            .and_then(|_| {
                iii_compose::fx::trust::lock_author(
                    iii_registry::DEFAULT_REGISTRY,
                    node["author"]["handle"].as_str(),
                )
            })
    }

    /// Publishes `bundle` as the private worker `name@version`. `false` when that version was
    /// already published with the same bytes.
    pub async fn publish(
        &self,
        name: &str,
        version: &Version,
        bundle: &Bundle,
        readme: &str,
        functions: &[Value],
    ) -> Result<bool, CliError> {
        let file = format!(
            "{}-{version}.tar.gz",
            name.rsplit('/').next().unwrap_or(name)
        );
        let asset = Asset {
            file,
            target: None,
            sha256: &bundle.sha256,
            bytes: &bundle.bytes,
        };
        self.release(
            name,
            version,
            "bundle",
            &bundle.manifest,
            &[asset],
            readme,
            functions,
        )
        .await
    }

    /// Publishes one archive per target as the private binary worker `name@version`, in one
    /// release. `manifest` only lends its `description` and `license`.
    pub async fn publish_binary(
        &self,
        name: &str,
        version: &Version,
        manifest: &serde_yaml::Value,
        built: &[Built],
        readme: &str,
    ) -> Result<bool, CliError> {
        let assets: Vec<Asset> = built
            .iter()
            .map(|b| Asset {
                file: b.file.clone(),
                target: Some(&b.target),
                sha256: &b.sha256,
                bytes: &b.bytes,
            })
            .collect();
        // ponytail: binaries publish no functions; running the built executable would read them.
        self.release(name, version, "binary", manifest, &assets, readme, &[])
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn release(
        &self,
        name: &str,
        version: &Version,
        kind: &str,
        manifest: &serde_yaml::Value,
        assets: &[Asset<'_>],
        readme: &str,
        functions: &[Value],
    ) -> Result<bool, CliError> {
        let worker = format!("/w/{}", segment(name));
        let version = version.to_string();
        let start = json!({"version": version, "type": kind, "access": "private"});
        let (status, body) = self
            .request(Method::POST, &format!("{worker}/releases"), Some(&start))
            .await?;
        if status == StatusCode::CONFLICT && body["code"] == json!("version_already_published") {
            let published = self
                .shas_of(name, &Version::parse(&version).expect("a semver"))
                .await?;
            let same = assets
                .iter()
                .all(|a| published.get(a.target.unwrap_or("")) == Some(&a.sha256.to_string()));
            return if same {
                Ok(false)
            } else {
                Err(CliError::failed(format!(
                    "{name}@{version} is already published with other contents: build again to get the next version"
                )))
            };
        }
        if !status.is_success() {
            return Err(self.refusal(&format!("{worker}/releases"), status, &body));
        }
        let release = body["release"]["id"]
            .as_str()
            .ok_or_else(|| {
                CliError::failed(match self.auth {
                    Auth::Key { .. } => format!("unexpected answer from the registry: {body}"),
                    Auth::Cloud { .. } => {
                        format!("unexpected answer from iii cloud when publishing {name}@{version}")
                    }
                })
            })?
            .to_string();

        let listed: Vec<Value> = assets
            .iter()
            .map(|a| {
                let mut asset = json!({
                    "name": a.file, "sha256": a.sha256, "size_bytes": a.bytes.len()
                });
                if let Some(target) = a.target {
                    asset["target"] = json!(target);
                }
                asset
            })
            .collect();
        let registered = self
            .ok(
                Method::POST,
                &format!("{worker}/releases/{release}/assets"),
                Some(&json!({"assets": listed})),
            )
            .await?;
        for asset in assets {
            let upload = registered["assets"]
                .as_array()
                .and_then(|a| a.iter().find(|u| u["name"] == json!(asset.file)))
                .map(|u| &u["upload"])
                .ok_or_else(|| {
                    CliError::failed(format!("{} gave no upload instruction", self.who()))
                })?;
            self.put_presigned(upload, asset.bytes).await?;
        }

        let mut payload = json!({
            "worker_name": name,
            "type": kind,
            "version": version,
            "tag": "latest",
            "readme": readme,
            "experimental": false,
            "dependencies": [],
            // Triggers stay empty: iii 0.26 removed trigger types.
            "functions": functions,
            "triggers": [],
            "access": "private",
            "release_id": release,
        });
        for field in ["description", "license"] {
            if let Some(text) = manifest.get(field).and_then(|v| v.as_str()) {
                payload[field] = json!(text);
            }
        }
        let (mut status, mut answer) = self
            .request(Method::POST, "/publish", Some(&payload))
            .await?;
        // The functions are read from a run of the worker, best effort: schemas the registry
        // refuses (it checks them against the JSON Schema metaschema) must not stop the publish.
        if status == StatusCode::UNPROCESSABLE_ENTITY && !functions.is_empty() {
            eprintln!(
                "warning: {name}@{version}: {}, so the registry lists no functions for this version",
                self.refusal("/publish", status, &answer).message
            );
            payload["functions"] = json!([]);
            (status, answer) = self
                .request(Method::POST, "/publish", Some(&payload))
                .await?;
        }
        if !status.is_success() {
            return Err(self.refusal("/publish", status, &answer));
        }
        Ok(answer["changed"] != json!(false))
    }

    /// Sends `bytes` to the presigned URL with exactly the headers the registry signed, retrying
    /// what may get better.
    async fn put_presigned(&self, upload: &Value, bytes: &[u8]) -> Result<(), CliError> {
        let url = upload["url"]
            .as_str()
            .ok_or_else(|| CliError::failed("the upload instruction has no url"))?;
        let mut last = String::new();
        for attempt in 1..=3u64 {
            // Not the registry's origin: neither the key nor the token goes along (the client
            // sends no default header; `request` adds one per registry call). A bundle may be
            // large: 10 minutes.
            let mut request = self
                .http
                .put(url)
                .timeout(Duration::from_secs(600))
                .body(bytes.to_vec());
            for (name, value) in upload["headers"].as_object().into_iter().flatten() {
                if let (false, Some(v)) =
                    (name.eq_ignore_ascii_case("content-length"), value.as_str())
                {
                    request = request.header(name.as_str(), v);
                }
            }
            match request.send().await {
                Ok(r) if r.status().is_success() => return Ok(()),
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    last = format!("{status}: {}", text.chars().take(300).collect::<String>());
                    if status.is_client_error()
                        && status != StatusCode::REQUEST_TIMEOUT
                        && status != StatusCode::TOO_MANY_REQUESTS
                        && !text.contains("expired")
                    {
                        break;
                    }
                }
                Err(e) => last = e.without_url().to_string(),
            }
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
        }
        Err(CliError::failed(format!(
            "uploading failed ({last}): run `iii build --publish` again"
        )))
    }
}

#[cfg(test)]
pub(super) mod fake_cloud {
    //! iii cloud on a wiremock server: the API key [`KEY`] and the session [`SESSION`] of team
    //! acme, and its tokens, which publish on the same server.

    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;

    pub const KEY: &str = "iii_k1_secret";
    pub const SESSION: &str = "iiia_session";

    /// How the tokens iii cloud gives live.
    #[derive(Clone, Copy)]
    pub struct Lasts {
        /// The seconds each lives, by iii cloud's count.
        pub seconds: i64,
        /// Whether the answer says them in `expires_in`, or only `expires_at` (an older iii cloud).
        pub expires_in: bool,
        /// How far ahead of iii cloud's clock this machine's runs, in seconds: `expires_at` reads
        /// that much earlier here.
        pub ahead: i64,
    }

    /// Gives `cloud-token-1`, `cloud-token-2`..., each living as `lasts` says.
    struct Minter {
        given: AtomicUsize,
        lasts: Lasts,
        url: String,
    }

    impl Respond for Minter {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            let n = self.given.fetch_add(1, Ordering::SeqCst) + 1;
            let Lasts {
                seconds,
                expires_in,
                ahead,
            } = self.lasts;
            let expires = jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_secs(seconds - ahead))
                .unwrap();
            let mut answer = json!({
                "token": format!("cloud-token-{n}"),
                "expires_at": expires.to_string(),
                "scope": "@acme",
                "url": self.url,
            });
            if expires_in {
                answer["expires_in"] = json!(seconds);
            }
            ResponseTemplate::new(200)
                .insert_header("cache-control", "no-store")
                .set_body_json(answer)
        }
    }

    /// `keys.current` for [`KEY`] and `identity.me` for [`SESSION`]: both of team acme.
    pub async fn mount_team(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/v1/api-key"))
            .and(header("authorization", "Bearer iii_k1_secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": {"key_id": "k1", "name": "CI", "permissions": ["publish"]},
                "team": {"id": "team-1", "slug": "acme", "name": "Acme"},
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/me"))
            .and(header("authorization", "Bearer iiia_session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "user": {"email": "ada@example.com"},
                "teams": [{"id": "team-1", "slug": "acme", "name": "Acme", "role": "developer"}],
            })))
            .mount(server)
            .await;
    }

    /// The team and its tokens, each living `seconds`, as iii cloud says it now.
    pub async fn mount(server: &MockServer, seconds: i64) {
        mount_lasting(
            server,
            Lasts {
                seconds,
                expires_in: true,
                ahead: 0,
            },
        )
        .await;
    }

    /// The team and its tokens, each living as `lasts` says.
    pub async fn mount_lasting(server: &MockServer, lasts: Lasts) {
        mount_team(server).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/teams/team-1/workers/publish-token"))
            .respond_with(Minter {
                given: AtomicUsize::new(0),
                lasts,
                url: server.uri(),
            })
            .mount(server)
            .await;
    }

    pub fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    /// Signs in with iii cloud at `server`, with these variables and home directory.
    pub async fn sign_in(
        server: &MockServer,
        vars: &[(&str, &str)],
        home: Option<&Path>,
    ) -> Result<Registry, CliError> {
        let url = server.uri();
        let at = SignIn {
            cloud_url: &url,
            team: None,
            env: None,
        };
        Registry::sign_in(&at, &env(vars), home).await
    }

    /// How many tokens iii cloud gave.
    pub async fn minted(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/workers/publish-token"))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn bundle() -> Bundle {
        Bundle {
            bytes: b"bytes".to_vec(),
            sha256: "ab".repeat(32),
            manifest: serde_yaml::from_str("name: '@acme/orders'\nlicense: MIT\n").unwrap(),
        }
    }

    #[test]
    fn the_version_rule() {
        let v = |s: &str| Version::parse(s).unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(declared_version(dir.path()), "0.1.0");
        std::fs::write(dir.path().join("package.json"), r#"{"version":"2.0.1"}"#).unwrap();
        assert_eq!(declared_version(dir.path()), "2.0.1");
        std::fs::remove_file(dir.path().join("package.json")).unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nversion = \"0.3.0\"\n",
        )
        .unwrap();
        assert_eq!(declared_version(dir.path()), "0.3.0");
        std::fs::remove_file(dir.path().join("pyproject.toml")).unwrap();
        let cargo = |text: &str| std::fs::write(dir.path().join("Cargo.toml"), text).unwrap();
        cargo("[package]\nname = \"w\"\nversion = \"0.4.2\"\n");
        assert_eq!(declared_version(dir.path()), "0.4.2");
        cargo("[package]\nname = \"w\"\nversion.workspace = true\n");
        assert_eq!(declared_version(dir.path()), "0.1.0");
        std::fs::remove_file(dir.path().join("Cargo.toml")).unwrap();
        let listed = json!({"versions": [{"version": "1.4.0"}, {"version": "1.10.2"}, {"version": "1.9.9"}]});
        assert_eq!(latest_of(&listed), Some(v("1.10.2")));
        assert_eq!(latest_of(&json!({"versions": []})), None);
        let with_pre = json!({"versions": [{"version": "1.4.0"}, {"version": "2.0.0-rc.1"}]});
        assert_eq!(latest_of(&with_pre), Some(v("1.4.0")));
        assert_eq!(next_patch(&v("1.4.0")), v("1.4.1"));
    }

    use super::fake_cloud::{self, KEY, SESSION};

    /// What signs in, as a test reads it.
    fn signed(registry: &Registry) -> String {
        match &registry.auth {
            Auth::Key { key, from, .. } => format!("key {key} from {from}"),
            Auth::Cloud { tokens, scope } => {
                format!("{:?} of team {} under @{scope}", tokens.signer, tokens.team)
            }
        }
    }

    async fn signed_in(
        server: &MockServer,
        vars: &[(&str, &str)],
        home: Option<&Path>,
    ) -> Result<String, CliError> {
        fake_cloud::sign_in(server, vars, home)
            .await
            .map(|r| signed(&r))
    }

    fn home_with(key: bool, session_for: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".iii")).unwrap();
        if key {
            std::fs::write(home.path().join(".iii/registry-api-key"), "wk_file\n").unwrap();
        }
        if let Some(cloud) = session_for {
            std::fs::write(
                home.path().join(".iii/cloud.toml"),
                format!("[\"{cloud}\"]\ntoken = \"{SESSION}\"\n"),
            )
            .unwrap();
        }
        home
    }

    /// Every message a developer may read on the iii cloud path.
    fn says_only_iii_cloud(message: &str) {
        let lower = message.to_lowercase();
        for word in [
            "registry",
            "publish key",
            "wk_",
            "cloud-token",
            KEY,
            SESSION,
        ] {
            assert!(
                !lower.contains(&word.to_lowercase()),
                "{word} in: {message}"
            );
        }
    }

    #[tokio::test]
    async fn the_key_variable_comes_first_then_iii_cloud_then_the_saved_key() {
        let server = MockServer::start().await;
        fake_cloud::mount(&server, 600).await;
        let both = home_with(true, Some(&server.uri()));
        // 1. REGISTRY_API_KEY, set: the key, and iii cloud is not asked.
        let vars = &[(KEY_ENV, "wk_env"), (TOKEN_ENV, KEY)];
        assert_eq!(
            signed_in(&server, vars, Some(both.path())).await.unwrap(),
            "key wk_env from REGISTRY_API_KEY"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        // 2. Else the iii cloud credential, as `iii cloud` finds it: III_TOKEN, then the session.
        assert_eq!(
            signed_in(&server, &[(TOKEN_ENV, KEY)], Some(both.path()))
                .await
                .unwrap(),
            "ApiKey of team acme under @acme"
        );
        assert_eq!(fake_cloud::minted(&server).await, 1);
        // A blank key variable is no key; a worker pod's machine token is no API key.
        let machine = "a".repeat(61);
        assert_eq!(
            signed_in(
                &server,
                &[(KEY_ENV, " "), (TOKEN_ENV, machine.as_str())],
                Some(both.path())
            )
            .await
            .unwrap(),
            "Session of team acme under @acme"
        );
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert!(paths.contains(&"/api/v1/me".to_string()), "{paths:?}");

        // An unreadable sessions file does not hide the saved key; without one, it is the error.
        let broken = home_with(true, None);
        std::fs::write(broken.path().join(".iii/cloud.toml"), "not toml [").unwrap();
        assert_eq!(
            signed_in(&server, &[], Some(broken.path())).await.unwrap(),
            "key wk_file from ~/.iii/registry-api-key"
        );
        std::fs::remove_file(broken.path().join(".iii/registry-api-key")).unwrap();
        let error = signed_in(&server, &[], Some(broken.path()))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("is not readable"),
            "{}",
            error.message
        );

        // 3. Else the key `registry login` saved.
        let key_only = home_with(true, None);
        assert_eq!(
            signed_in(&server, &[], Some(key_only.path()))
                .await
                .unwrap(),
            "key wk_file from ~/.iii/registry-api-key"
        );

        // 4. Else: sign in to iii cloud, or an API key with `publish`.
        let error = signed_in(&server, &[], Some(home_with(false, None).path()))
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("`iii cloud login`")
                && error.message.contains("III_TOKEN")
                && error.message.contains("`publish` permission"),
            "{}",
            error.message
        );
        says_only_iii_cloud(&error.message);
        let error = signed_in(&server, &[("GITHUB_ACTIONS", "true")], None)
            .await
            .unwrap_err();
        assert!(
            error.message.contains("id-token: write"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn in_github_actions_the_environments_key_signs_in_and_env_picks_one_of_several() {
        use wiremock::matchers::body_partial_json;
        let server = MockServer::start().await;
        fake_cloud::mount(&server, 600).await;
        let github = |server: &MockServer| {
            let url = format!("{}/github-token", server.uri());
            fake_cloud::env(&[
                ("ACTIONS_ID_TOKEN_REQUEST_URL", url.as_str()),
                ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token"),
            ])
        };
        Mock::given(method("GET"))
            .and(path("/github-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": "github.jwt"})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/api-key/github-oidc"))
            .and(body_partial_json(
                json!({"token": "github.jwt", "environment": "staging"}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": KEY})))
            .mount(&server)
            .await;
        let url = server.uri();
        let at = SignIn {
            cloud_url: &url,
            team: None,
            env: Some("staging"),
        };
        let registry = Registry::sign_in(&at, &github(&server), None)
            .await
            .unwrap();
        assert_eq!(signed(&registry), "GithubActions of team acme under @acme");

        // Several environments trust the branch: --env, of this command, picks one.
        let several = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/github-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": "github.jwt"})))
            .mount(&several)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/api-key/github-oidc"))
            .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                "code": "CONFLICT",
                "message": "Several environments trust GitHub Actions of acme/web on branch main: production, staging.",
                "fix": "Say which one: iii cloud deploy --env production.",
            })))
            .mount(&several)
            .await;
        let url = several.uri();
        let at = SignIn {
            cloud_url: &url,
            team: None,
            env: None,
        };
        let error = match Registry::sign_in(&at, &github(&several), None).await {
            Err(error) => error,
            Ok(_) => panic!("several environments sign in"),
        };
        assert_eq!(error.code, 2);
        assert!(
            error
                .message
                .contains("iii build --publish --env production"),
            "{}",
            error.message
        );
    }

    /// The `Authorization` of each request to `route`, without `Bearer `.
    async fn bearers(server: &MockServer, route: &str) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == route)
            .map(|r| {
                let value = r.headers.get("authorization").unwrap().to_str().unwrap();
                value.trim_start_matches("Bearer ").to_string()
            })
            .collect()
    }

    const VERSIONS: &str = "/w/%40acme%2Forders/versions";

    async fn versions(server: &MockServer, answer: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(VERSIONS))
            .respond_with(answer)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_token_is_asked_for_once_and_used_until_less_than_a_minute_is_left() {
        for (lasts, used, minted) in [
            (600, ["cloud-token-1", "cloud-token-1"], 1),
            (30, ["cloud-token-2", "cloud-token-3"], 3),
        ] {
            let server = MockServer::start().await;
            fake_cloud::mount(&server, lasts).await;
            versions(
                &server,
                ResponseTemplate::new(200)
                    .set_body_json(json!({"versions": [{"version": "1.4.0"}]})),
            )
            .await;
            let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
                .await
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    registry.latest("@acme/orders").await.unwrap(),
                    Some(Version::new(1, 4, 0))
                );
            }
            assert_eq!(bearers(&server, VERSIONS).await, used, "lasts {lasts}");
            assert_eq!(fake_cloud::minted(&server).await, minted, "lasts {lasts}");
            // The cloud credential asked for every token, and only it.
            let asked = bearers(&server, "/api/v1/teams/team-1/workers/publish-token").await;
            assert!(asked.iter().all(|t| t == KEY), "{asked:?}");
        }
    }

    #[tokio::test]
    async fn a_token_lives_by_expires_in_from_its_answer_and_by_expires_at_only_without_it() {
        use fake_cloud::Lasts;
        // This machine's clock runs 9 minutes ahead: `expires_at` leaves it 60 s of 600.
        for (lasts, minted) in [
            // `expires_in` counts from the answer: one token for the sign-in and both calls.
            (
                Lasts {
                    seconds: 600,
                    expires_in: true,
                    ahead: 540,
                },
                1,
            ),
            // An older iii cloud: `expires_at` by this clock, under a minute left, so each call
            // asks for a new one.
            (
                Lasts {
                    seconds: 600,
                    expires_in: false,
                    ahead: 540,
                },
                3,
            ),
            // A short `expires_in` is kept to.
            (
                Lasts {
                    seconds: 30,
                    expires_in: true,
                    ahead: 0,
                },
                3,
            ),
        ] {
            let server = MockServer::start().await;
            fake_cloud::mount_lasting(&server, lasts).await;
            versions(
                &server,
                ResponseTemplate::new(200)
                    .set_body_json(json!({"versions": [{"version": "1.4.0"}]})),
            )
            .await;
            let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
                .await
                .unwrap();
            for _ in 0..2 {
                registry.latest("@acme/orders").await.unwrap();
            }
            let case = (lasts.seconds, lasts.expires_in, lasts.ahead);
            assert_eq!(fake_cloud::minted(&server).await, minted, "{case:?}");
        }

        // An `expires_in` over 10 minutes is held for 10 minutes at most.
        let server = MockServer::start().await;
        fake_cloud::mount(&server, 3600).await;
        let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
            .await
            .unwrap();
        let Auth::Cloud { tokens, .. } = &registry.auth else {
            panic!("signed in with iii cloud");
        };
        let until = tokens.held.lock().unwrap().as_ref().unwrap().1;
        assert!(until <= Instant::now() + LIFETIME);
    }

    #[tokio::test]
    async fn a_token_the_registry_finds_expired_is_replaced_once() {
        let expired = || {
            ResponseTemplate::new(401).set_body_json(json!({
                "error": "The iii cloud token has expired: cloud-token-2 at the registry",
                "code": "token_expired",
            }))
        };
        let server = MockServer::start().await;
        fake_cloud::mount(&server, 600).await;
        Mock::given(method("GET"))
            .and(path(VERSIONS))
            .respond_with(expired())
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        versions(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({"versions": [{"version": "1.4.0"}]})),
        )
        .await;
        let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
            .await
            .unwrap();
        assert_eq!(
            registry.latest("@acme/orders").await.unwrap(),
            Some(Version::new(1, 4, 0))
        );
        assert_eq!(
            bearers(&server, VERSIONS).await,
            ["cloud-token-1", "cloud-token-2"]
        );

        // Refused again with the new token: only one new token, then the refusal.
        let server = MockServer::start().await;
        fake_cloud::mount(&server, 600).await;
        versions(&server, expired()).await;
        let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
            .await
            .unwrap();
        let error = registry.latest("@acme/orders").await.unwrap_err();
        assert_eq!(bearers(&server, VERSIONS).await.len(), 2);
        assert_eq!(fake_cloud::minted(&server).await, 2);
        assert!(error.message.contains("expired"), "{}", error.message);
        says_only_iii_cloud(&error.message);
    }

    #[tokio::test]
    async fn every_refusal_of_iii_cloud_has_its_message_and_none_shows_a_credential() {
        let cases = [
            (503, "UNAVAILABLE", false, 1, "again in a minute"),
            (
                503,
                "NOT_CONFIGURED",
                false,
                1,
                "publishing isn't set up on this server",
            ),
            (
                401,
                "UNAUTHENTICATED",
                false,
                2,
                "lacks the `publish` permission",
            ),
            (
                401,
                "UNAUTHENTICATED",
                true,
                2,
                "run `iii cloud login` again",
            ),
            (
                403,
                "FORBIDDEN",
                true,
                2,
                "needs the Developer role or above",
            ),
            (
                403,
                "FORBIDDEN",
                false,
                2,
                "role of the person who created it",
            ),
            (
                404,
                "NOT_FOUND",
                false,
                2,
                "has no route to publish private workers: it is an older or self-hosted control plane",
            ),
            (404, "NOT_FOUND", true, 2, "iii cloud has no team acme"),
            (500, "INTERNAL", false, 1, "(HTTP 500): Something failed."),
        ];
        for (status, code, session, exit, says) in cases {
            let server = MockServer::start().await;
            fake_cloud::mount_team(&server).await;
            Mock::given(method("POST"))
                .and(path("/api/v1/teams/team-1/workers/publish-token"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(json!({"code": code, "message": "Something failed."})),
                )
                .mount(&server)
                .await;
            let home = home_with(false, session.then(|| server.uri()).as_deref());
            let vars: &[(&str, &str)] = if session { &[] } else { &[(TOKEN_ENV, KEY)] };
            let Err(error) = fake_cloud::sign_in(&server, vars, Some(home.path())).await else {
                panic!("{status} {code} signed in");
            };
            assert_eq!(error.code, exit, "{status} {code}: {}", error.message);
            assert!(
                error.message.contains(says),
                "{status} {code}: {}",
                error.message
            );
            if code == "NOT_CONFIGURED" {
                // A server without the cloud's publishing: a registry key is the only way out.
                assert!(
                    error
                        .message
                        .ends_with(": set REGISTRY_API_KEY to a key of your registry organization"),
                    "{}",
                    error.message
                );
                assert!(!error.message.contains(KEY) && !error.message.contains("cloud-token"));
            } else {
                says_only_iii_cloud(&error.message);
            }
        }

        // A key iii cloud does not take at all: its words, and what to do.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/api-key"))
            .respond_with(ResponseTemplate::new(401).set_body_json(
                json!({"code": "UNAUTHENTICATED", "message": "This API key was revoked."}),
            ))
            .mount(&server)
            .await;
        let Err(error) = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None).await else {
            panic!("a revoked key signed in");
        };
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("This API key was revoked.")
                && error.message.contains("III_TOKEN"),
            "{}",
            error.message
        );
        says_only_iii_cloud(&error.message);
    }

    #[tokio::test]
    async fn only_a_server_that_publishes_no_workers_yet_falls_back_to_the_saved_key() {
        let cases = [
            (503, "NOT_CONFIGURED", true, None),
            (
                503,
                "NOT_CONFIGURED",
                false,
                Some("publishing isn't set up on this server"),
            ),
            (503, "UNAVAILABLE", true, Some("again in a minute")),
            (
                401,
                "UNAUTHENTICATED",
                true,
                Some("lacks the `publish` permission"),
            ),
            (
                403,
                "FORBIDDEN",
                true,
                Some("needs the Developer role or above"),
            ),
            (
                404,
                "NOT_FOUND",
                true,
                Some("has no route to publish private workers"),
            ),
        ];
        for (status, code, saved, refused) in cases {
            let server = MockServer::start().await;
            fake_cloud::mount_team(&server).await;
            Mock::given(method("POST"))
                .and(path("/api/v1/teams/team-1/workers/publish-token"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(json!({"code": code, "message": "No."})),
                )
                .mount(&server)
                .await;
            let home = home_with(saved, None);
            let result = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], Some(home.path())).await;
            match (result, refused) {
                (Ok(registry), None) => {
                    assert_eq!(
                        signed(&registry),
                        "key wk_file from ~/.iii/registry-api-key"
                    );
                    assert_eq!(
                        registry.signed_in_with(),
                        "iii cloud can't publish workers on this server yet: publishing with the registry publish key saved in ~/.iii/registry-api-key"
                    );
                }
                (Err(error), Some(says)) => {
                    assert!(
                        error.message.contains(says),
                        "{status} {code}: {}",
                        error.message
                    );
                    // With no saved key, a registry key is the way out it names.
                    if code != "NOT_CONFIGURED" {
                        says_only_iii_cloud(&error.message);
                    }
                }
                (Ok(_), Some(_)) => panic!("{status} {code} fell back to the saved key"),
                (Err(error), None) => panic!("{status} {code}: {}", error.message),
            }
        }
    }

    #[tokio::test]
    async fn a_refusal_on_the_way_to_publishing_says_iii_cloud_by_its_code_and_echoes_nothing() {
        let cases = [
            (
                403,
                Some("cloud_publishes_private_only"),
                2,
                "iii cloud publishes private workers only",
            ),
            (
                403,
                Some("scope_mismatch"),
                2,
                "outside the team's scope @acme",
            ),
            (
                401,
                Some("invalid_token"),
                1,
                "was refused (HTTP 401, invalid_token)",
            ),
            (503, Some("cloud_unavailable"), 1, "again in a minute"),
            (500, None, 1, "(HTTP 500)"),
        ];
        for (status, code, exit, says) in cases {
            let server = MockServer::start().await;
            fake_cloud::mount(&server, 600).await;
            let mut body = json!({"error": "The registry refused cloud-token-1 (wk_ keys only)"});
            if let Some(code) = code {
                body["code"] = json!(code);
            }
            versions(&server, ResponseTemplate::new(status).set_body_json(body)).await;
            let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
                .await
                .unwrap();
            let error = registry.latest("@acme/orders").await.unwrap_err();
            assert_eq!(error.code, exit, "{status}: {}", error.message);
            assert!(error.message.contains(says), "{status}: {}", error.message);
            says_only_iii_cloud(&error.message);
        }
    }

    /// iii cloud and a registry on one server, for a whole publish with the token.
    async fn publish_server() -> MockServer {
        let server = MockServer::start().await;
        fake_cloud::mount(&server, 600).await;
        let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        let upload = format!("{}/upload/orders", server.uri());
        for (verb, route, answer) in [
            (
                "POST",
                "/w/%40acme%2Forders/releases",
                ok(json!({"release": {"id": "rel-1"}})),
            ),
            (
                "POST",
                "/w/%40acme%2Forders/releases/rel-1/assets",
                ok(json!({"assets": [{"name": "orders-1.4.1.tar.gz", "upload": {"url": upload}}]})),
            ),
            ("PUT", "/upload/orders", ResponseTemplate::new(200)),
            ("POST", "/publish", ok(json!({"changed": true}))),
        ] {
            Mock::given(method(verb))
                .and(path(route))
                .respond_with(answer)
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn a_key_and_a_token_never_go_on_one_request() {
        let server = publish_server().await;
        let registry = fake_cloud::sign_in(&server, &[(TOKEN_ENV, KEY)], None)
            .await
            .unwrap();
        let changed = registry
            .publish(
                "@acme/orders",
                &Version::new(1, 4, 1),
                &bundle(),
                "# Orders",
                &[],
            )
            .await
            .unwrap();
        assert!(changed);
        let requests = server.received_requests().await.unwrap();
        for request in &requests {
            let route = request.url.path();
            let bearer = request
                .headers
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_string());
            assert!(!request.headers.contains_key("x-api-key"), "{route}");
            if route == "/upload/orders" {
                assert_eq!(bearer, None, "nothing goes to the upload host");
            } else if route.starts_with("/api/v1/") {
                assert_eq!(bearer.as_deref(), Some("Bearer iii_k1_secret"), "{route}");
            } else {
                assert_eq!(bearer.as_deref(), Some("Bearer cloud-token-1"), "{route}");
            }
        }
        let publish = requests
            .iter()
            .find(|r| r.url.path() == "/publish")
            .unwrap();
        let body: Value = serde_json::from_slice(&publish.body).unwrap();
        assert_eq!(body["access"], "private");
        assert_eq!(registry.scope().await.unwrap(), "acme");
    }

    #[tokio::test]
    async fn whoami_and_versions_read_with_the_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/whoami"))
            .and(header("X-API-Key", "wk_1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"author": {"name": "A", "handle": "acme"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/w/%40acme%2Forders/versions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"versions": [{"version": "1.4.0"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/w/%40acme%2Fnew/versions"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": "no"})))
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        assert_eq!(registry.scope().await.unwrap(), "acme");
        assert_eq!(
            registry.latest("@acme/orders").await.unwrap(),
            Some(Version::new(1, 4, 0))
        );
        assert_eq!(registry.latest("@acme/new").await.unwrap(), None);
        let bad = Registry::new(&server.uri(), "wk_bad".into());
        assert!(bad.scope().await.is_err());
    }

    #[tokio::test]
    async fn a_publish_stages_uploads_and_publishes_private() {
        let server = MockServer::start().await;
        let upload = format!("{}/upload/orders", server.uri());
        Mock::given(method("POST"))
            .and(path("/w/%40acme%2Forders/releases"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"release": {"id": "rel-1"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/w/%40acme%2Forders/releases/rel-1/assets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"assets": [{
                "name": "orders-1.4.1.tar.gz",
                "upload": {"url": upload, "method": "PUT", "headers": {"x-signed": "yes"}}
            }]})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload/orders"))
            .and(header("x-signed", "yes"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/publish"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"changed": true})))
            .expect(1)
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        let changed = registry
            .publish(
                "@acme/orders",
                &Version::new(1, 4, 1),
                &bundle(),
                "# Orders",
                &[json!({"name": "orders::create", "request_schema": {}, "response_schema": {}})],
            )
            .await
            .unwrap();
        assert!(changed);
        let requests = server.received_requests().await.unwrap();
        let publish = requests
            .iter()
            .find(|r| r.url.path() == "/publish")
            .unwrap();
        let body: Value = serde_json::from_slice(&publish.body).unwrap();
        assert_eq!(body["access"], "private");
        assert_eq!(body["release_id"], "rel-1");
        assert_eq!(body["version"], "1.4.1");
        assert_eq!(body["functions"][0]["name"], "orders::create");
        assert_eq!(body["license"], "MIT");
        // The key never goes to the upload host, and no request carries a token beside it.
        let put = requests
            .iter()
            .find(|r| r.method.as_str() == "PUT")
            .unwrap();
        assert!(!put.headers.contains_key("x-api-key"));
        assert!(
            requests
                .iter()
                .all(|r| !r.headers.contains_key("authorization"))
        );
    }

    #[tokio::test]
    async fn functions_the_registry_refuses_are_dropped_not_the_publish() {
        let server = MockServer::start().await;
        let upload = format!("{}/upload/orders", server.uri());
        Mock::given(method("POST"))
            .and(path("/w/%40acme%2Forders/releases"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"release": {"id": "rel-1"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/w/%40acme%2Forders/releases/rel-1/assets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"assets": [{
                "name": "orders-1.4.1.tar.gz", "upload": {"url": upload, "method": "PUT"}
            }]})))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/publish"))
            .respond_with(
                ResponseTemplate::new(422).set_body_json(
                    json!({"error": "functions.0.request_schema: Invalid JSON Schema"}),
                ),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/publish"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"changed": true})))
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        let bad = json!({"name": "a", "request_schema": {"properties": {"x": "string"}}});
        let changed = registry
            .publish(
                "@acme/orders",
                &Version::new(1, 4, 1),
                &bundle(),
                "",
                &[bad],
            )
            .await
            .unwrap();
        assert!(changed);
        let sent: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/publish")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["functions"][0]["name"], "a");
        assert_eq!(sent[1]["functions"], json!([]));
    }

    #[tokio::test]
    async fn resolve_reads_the_bundle_for_the_lock() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/resolve"))
            .and(header("X-API-Key", "wk_1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"graph": [{
                "name": "@acme/orders", "version": "1.4.1", "type": "bundle",
                "archive_url": "https://cdn/orders.tar.gz", "sha256": "AB".repeat(32),
                "author": {"handle": "iii", "verified": true}
            }]})))
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        let resolved = registry
            .resolve("@acme/orders", &Version::new(1, 4, 1), None)
            .await
            .unwrap();
        assert_eq!(
            (resolved.kind.as_str(), resolved.version.as_str()),
            ("bundle", "1.4.1")
        );
        let artifact = resolved.artifacts.values().next().unwrap();
        assert_eq!(artifact.sha256, "ab".repeat(32));
        assert_eq!(artifact.url, "https://cdn/orders.tar.gz");
        // iii fx: this registry is not the default one, so its word on the author is not kept.
        assert_eq!(resolved.author, None);
    }

    /// iii fx: the lock keeps the author of an answer of the default registry only, whatever
    /// `III_REGISTRY_URL` names, so a custom registry cannot make a worker `iii`'s.
    #[test]
    fn the_author_counts_only_from_the_default_registry() {
        let node = json!({"author": {"handle": "iii", "verified": true}});
        for base in [
            iii_registry::DEFAULT_REGISTRY,
            "https://api.workers.iii.dev/",
            "https://API.workers.iii.dev:443",
        ] {
            assert_eq!(
                Registry::new(base, "wk_1".into()).author(&node).as_deref(),
                Some("iii"),
                "{base}"
            );
        }
        for base in [
            "https://registry.example.test",
            "http://api.workers.iii.dev",
            "https://api.workers.iii.dev:8443",
            "https://api.workers.iii.dev.example.test",
            "http://127.0.0.1:49200",
        ] {
            assert_eq!(
                Registry::new(base, "wk_1".into()).author(&node),
                None,
                "{base}"
            );
        }
        let registry = Registry::new(iii_registry::DEFAULT_REGISTRY, "wk_1".into());
        assert_eq!(registry.author(&json!({"author": null})), None);
        assert_eq!(
            registry.author(&json!({"author": {"handle": "Acme"}})),
            None
        );
    }
}
