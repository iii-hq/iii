// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud login | logout | whoami | deploy | plan | status | rollback | package | unpack`: the CLI of iii cloud.
//!
//! iii cloud's API is iii functions on `wss://<host>/_iii/ws`, one per OpenAPI operation
//! (`deployments.create` is `cloud::deployments::create`), called with the session or API key
//! (`III_TOKEN`, `iii_…`) as a Bearer on the handshake. Two calls are plain HTTP: the device
//! sign-in (nobody has a credential yet), and `uploads.create`, whose body is the gzip archive of
//! the code `deploy` sends (a function's input is JSON).

mod ci;
mod deploy;
mod export;
mod fail;
#[cfg(test)]
mod fake;
mod inventory;
mod login;
mod oidc;
mod out;
mod pack;
mod package;
mod plan;
mod rollback;
mod session;
mod status;
mod unpack;

use std::collections::HashMap;
use std::time::Duration;

use clap::{Args, Subcommand};
use iii_helpers::observability::OtelConfig;
use iii_sdk::{
    CallRequest, Error, IIIClient, InitOptions, WorkerIdentityMode, register_worker,
    runtime::WorkerMetadata,
};
use out::{Out, Paint};
use serde_json::Value;

pub use deploy::{BuiltFrom, DeployArgs, Team, pick_team};
pub use package::PackageArgs;
pub use plan::PlanArgs;
pub use rollback::RollbackArgs;
use session::Source;
pub use session::{Session, TOKEN_ENV, path_in as session_file, saved as saved_session};
pub use status::StatusArgs;
pub use unpack::UnpackArgs;

#[derive(Args, Debug, Clone)]
pub struct CloudUrlArgs {
    /// The iii cloud to use.
    #[arg(
        long,
        env = "III_CLOUD_URL",
        value_name = "URL",
        default_value = "https://cloud.iii.dev"
    )]
    pub cloud_url: String,
}

#[derive(Args, Debug, Clone)]
pub struct WhoamiArgs {
    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// Print the answer as JSON on stdout; the lines go to stderr.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CloudArgs {
    #[command(subcommand)]
    pub command: CloudCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CloudCommand {
    /// Sign in to iii cloud: prints a code to approve in the console
    ///
    /// In CI, set `III_TOKEN` to an iii cloud API key (`iii_…`) instead, or, in GitHub Actions,
    /// give the job `permissions: id-token: write` to sign in with GitHub's OIDC token. The
    /// session lasts 90 days and is saved in `~/.iii/cloud.toml`, readable only by you.
    Login(CloudUrlArgs),

    /// Sign out of iii cloud: ends the saved session and forgets it
    Logout(CloudUrlArgs),

    /// Show who is signed in to iii cloud, or what the API key in `III_TOKEN` is for
    Whoami(WhoamiArgs),

    /// Send the folder's code and deploy it to an iii cloud environment, or deploy a commit
    ///
    /// Without `--commit`, the code of the folder (`--dir`, else the current one) is sent and
    /// deployed: its files but `.git/`, `.iii/` and what its `.gitignore` files or a
    /// `.iiicloudignore` at its root (gitignore syntax) leave out, at most 100 MB packed. The
    /// compose file and lock `iii build --publish` wrote to `.iii/cloud/` are sent in place of
    /// the ones they were built from. With `--commit <sha>`, iii cloud deploys that commit of
    /// the project's GitHub repository instead. In a CI, the run that asks (GitHub Actions,
    /// GitLab CI, Bitbucket Pipelines, Jenkins, Azure DevOps or another) goes with it.
    ///
    /// An environment built by its CI (Built by your CI, in its settings) builds nothing: only
    /// that compose file and lock are sent, at the path of the environment's compose file, and
    /// the rest of the folder stays here. Run `iii build --publish` first, in the folder of the
    /// compose file; in a git checkout, git must be installed, to check that they were built
    /// from that compose file. Without its files, with files built from another compose file, or
    /// with `--commit`, the deploy is refused before anything is sent. An iii cloud that doesn't
    /// say how the environment deploys gets the whole folder, with a warning.
    ///
    /// `III_TOKEN` (an API key, `iii_…`) names the environment, or, for a key of several
    /// environments, `--env` picks one of them. In GitHub Actions without it, a job with
    /// `permissions: id-token: write` signs in with GitHub's OIDC token, which the environment's
    /// GitHub Actions key (created in the console) trusts; `--env` picks one when several
    /// environments deploy the branch. Otherwise, sign in with `iii cloud login` and pass `--env`.
    ///
    /// Exit codes: 0 live (without --wait: created), 1 failed, canceled or replaced, or the API
    /// failed, 2 bad usage, code iii cloud can't take, or a credential that is missing, not valid
    /// or lacks a permission, 3 needs your action (the console URL is printed), 4 --wait timed
    /// out.
    Deploy(DeployArgs),

    /// Roll an iii cloud environment back to an earlier deployment
    ///
    /// The rollback is a new deployment that runs that deployment's code, worker images, config
    /// version and machine groups again; data, secrets, resources created since, group sizes and
    /// the environment's settings stay as they are. Without a number, it goes back to the newest
    /// deployment before the current one that iii cloud can roll back to (one that was Ready and
    /// kept its images). It first prints what returns, what stays, the side effects and the
    /// queue, then asks to confirm on a terminal; without one (in CI), or with --json, pass
    /// --yes.
    ///
    /// Where, as for `iii cloud deploy`: an API key (`III_TOKEN`, with the `deploy` and `read`
    /// permissions) names its environment, or `--env` picks one of a key's several; in GitHub
    /// Actions, GitHub's OIDC token; otherwise the saved session and `--env`.
    ///
    /// Exit codes: 0 live (without --wait: started), 1 failed, canceled or replaced, the API
    /// failed, or not confirmed, 2 bad usage, no deployment to roll back to, or a credential that
    /// is missing, not valid or lacks a permission, 3 needs your action (the console URL is
    /// printed), 4 --wait timed out.
    Rollback(RollbackArgs),

    /// Show what iii cloud would deploy, without deploying: blocks, warnings, cost, changes and risks
    ///
    /// iii cloud's server reads the code and answers; nothing is deployed or approved. By default
    /// it plans the environment's branch head; `--commit <sha>` plans a commit of the project's
    /// GitHub repository, `--upload <id>` code already sent, and `--dir <folder>` the folder: it
    /// is sent as `iii cloud deploy` sends it (the key needs `deploy` for that) and the server
    /// analyses that upload. It prints the estimate of a month, what changes since the last
    /// deployment, the risks (a resource that leaves the file keeps its data), and whether a
    /// person must approve the deployment. It shows no setting value, command or secret.
    ///
    /// Where, as for `iii cloud deploy`: an API key (`III_TOKEN`, with the `read` permission) names
    /// its environment, or `--env` picks one of a key's several; otherwise the saved session and
    /// `--env`.
    ///
    /// Exit codes: 0 no blocking issue, 1 the API failed, 2 bad usage or a credential that is
    /// missing, not valid or lacks a permission, 3 the plan has a blocking issue.
    Plan(PlanArgs),

    /// Show a deployment: its status, stage, error and what to do next
    ///
    /// Reads one deployment once, by its number (45 or #45) or its id; without one, the newest of
    /// the environment. A deployment that failed is still a good read: exit 0. To follow a
    /// deployment as it runs, use `iii cloud deploy --wait`. Where, as for `iii cloud deploy`; the
    /// key needs `read`.
    Status(StatusArgs),

    /// Show, on this machine, the package `iii cloud deploy` would send from a folder
    ///
    /// Packs the folder exactly as `deploy` does (the same files, `.gitignore` and
    /// `.iiicloudignore`, the same limits) and lists its files, size and SHA-256 digest. It
    /// uploads and deploys nothing and needs no sign-in. With `--output-file <file>` it also
    /// writes the archive to a new file outside the folder, which `iii cloud unpack` restores.
    /// A path whose name may hold a secret (`.env`, `*.pem`, `id_rsa`...) is listed and the file is
    /// not written: only names are checked, never what files contain, so review the list.
    ///
    /// Exit codes: 0 ready (or written), 1 the folder or the file can't be read or written, 2 bad
    /// usage or a folder iii cloud can't take, 3 a path may hold a secret (nothing is written).
    Package(PackageArgs),

    /// Restore, on this machine, a package that `package --output-file` wrote, into a new folder
    ///
    /// Nothing is written unless the file's SHA-256 is the `--digest` `package` printed. The folder
    /// must not exist and is never replaced or merged. It holds source code only: no data, secret
    /// or setting of iii cloud. Needs no sign-in.
    ///
    /// Exit codes: 0 restored, 1 the package can't be read, does not match `--digest`, is over a
    /// limit or holds a path or link that would leave the folder (nothing is written), 2 bad usage.
    Unpack(UnpackArgs),
}

/// What ends the command: an exit code, and what to tell the person.
#[derive(Debug, PartialEq)]
pub struct CliError {
    pub code: i32,
    pub message: String,
}

impl CliError {
    /// Exit 2: usage or sign-in.
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }

    /// Exit 1.
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }
}

pub async fn run_cloud(args: &CloudArgs) -> i32 {
    match &args.command {
        CloudCommand::Login(url) => finish(login::run(&url.cloud_url).await),
        CloudCommand::Logout(url) => finish(logout(&url.cloud_url).await),
        CloudCommand::Whoami(whoami) => finish(self::whoami(whoami).await),
        CloudCommand::Deploy(deploy) => finish(deploy::run(deploy).await),
        CloudCommand::Rollback(rollback) => finish(rollback::run(rollback).await),
        CloudCommand::Plan(plan) => finish(plan::run(plan).await),
        CloudCommand::Status(status) => finish(status::run(status).await),
        CloudCommand::Package(package) => {
            finish(package::run(&Out::from_env(package.json), package).map(|exit| exit as i32))
        }
        CloudCommand::Unpack(unpack) => {
            finish(unpack::run(&Out::from_env(unpack.json), unpack).map(|exit| exit as i32))
        }
    }
}

/// Forgets the saved session and ends it in iii cloud (`POST /api/v1/auth/sign-out`), so a copy of
/// the token stops working too. Unreachable, it is forgotten here all the same and the person is
/// told to revoke it in the console.
async fn logout(cloud_url: &str) -> Result<i32, CliError> {
    let url = cloud_url.trim_end_matches('/');
    let Some(saved) = session::forget(&session::path()?, url)? else {
        println!("Not signed in: nothing to forget.");
        return Ok(0);
    };
    match sign_out(url, &saved.token).await {
        Ok(()) => println!("Signed out: the session is ended."),
        Err(why) => eprintln!(
            "Signed out here, but iii cloud could not end the session ({why}): revoke it in Sessions in the console."
        ),
    }
    Ok(0)
}

/// Ends the app session `token` in iii cloud. A 401 is a session that had already ended.
async fn sign_out(url: &str, token: &str) -> Result<(), String> {
    // A token goes to the cloud only over https, or http to a loopback host.
    engine_address(url).map_err(|e| e.message)?;
    let answer = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent(concat!("iii/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?
        .post(format!("{url}/api/v1/auth/sign-out"))
        .bearer_auth(token)
        .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
        .send()
        .await
        .map_err(|e| e.to_string())?;
    match answer.status().as_u16() {
        200..=299 | 401 => Ok(()),
        status => Err(format!("HTTP {status}")),
    }
}

async fn whoami(args: &WhoamiArgs) -> Result<i32, CliError> {
    let out = Out::from_env(args.json);
    let cloud = Cloud::connect(&args.cloud.cloud_url, None).await?;
    if cloud.source == Source::Env {
        // An API key cannot ask who it is: ask what it is for.
        let answer = cloud.call("keys::current", serde_json::json!({})).await?;
        let key = deploy::KeyInfo::read(&answer)?;
        out.json(&key_json(answer));
        for line in key_lines(&out, &key) {
            out.line(&line);
        }
        return Ok(0);
    }
    let me = cloud.call("identity::me", serde_json::json!({})).await?;
    out.json(&me);
    let user = &me["user"];
    let who = user["name"]
        .as_str()
        .map_or(String::new(), |n| format!("{n} "));
    out.line(&format!(
        "{who}<{}> on {}",
        user["email"].as_str().unwrap_or("?"),
        cloud.url
    ));
    if let Source::Saved(s) = &cloud.source {
        out.line(&format!(
            "Credential: the saved session{}.",
            s.expires_at
                .as_deref()
                .map_or(String::new(), |t| format!(", expires {t}"))
        ));
    }
    for team in me["teams"].as_array().into_iter().flatten() {
        out.line(&format!(
            "  {} ({}) as {}",
            team["name"].as_str().unwrap_or("?"),
            team["slug"].as_str().unwrap_or("?"),
            team["role"].as_str().unwrap_or("?")
        ));
    }
    Ok(0)
}

/// What `whoami --json` prints for an API key: the answer of `keys.current`, with `environments`
/// made of its `environment` when it lists none (an older iii cloud sends only that one), as
/// [`deploy::KeyInfo::read`] reads it.
fn key_json(mut answer: Value) -> Value {
    if answer["environments"]
        .as_array()
        .is_none_or(|all| all.is_empty())
    {
        answer["environments"] = Value::Array(vec![answer["environment"].clone()]);
    }
    answer
}

/// What `whoami` says of an API key: its team, project, environments, permissions and expiry.
fn key_lines(out: &Out, key: &deploy::KeyInfo) -> Vec<String> {
    const WIDTH: usize = 13;
    let label = |text: &str| out.paint(Paint::Dim, &format!("{text:<WIDTH$}"));
    let mut lines = vec![
        format!("{}{} ({})", label("Team"), key.team.name, key.team.slug),
        format!("{}{}", label("Project"), key.project.name),
    ];
    match key.environments.as_slice() {
        [one] => lines.push(format!("{}{}", label("Environment"), one.text())),
        several => {
            for (i, environment) in several.iter().enumerate() {
                let head = if i == 0 {
                    label("Environments")
                } else {
                    " ".repeat(WIDTH)
                };
                lines.push(format!("{head}{}", environment.text()));
            }
            lines.push(format!(
                "{}{}",
                " ".repeat(WIDTH),
                out.paint(
                    Paint::Dim,
                    "deploy and rollback take --env <name> to pick one"
                )
            ));
        }
    }
    lines.push(format!(
        "{}{} (key id {})",
        label("API key"),
        key.key.name,
        key.key.key_id
    ));
    lines.push(format!(
        "{}{}",
        label("Permissions"),
        out.paint(Paint::Bold, &key.key.permissions_text())
    ));
    lines.push(format!(
        "{}{}",
        label("Expires"),
        key.key.expires_at.as_deref().unwrap_or("never")
    ));
    lines
}

fn finish(result: Result<i32, CliError>) -> i32 {
    match result {
        Ok(code) => code,
        Err(e) => {
            Out::from_env(false).fail(&e.message, &[]);
            e.code
        }
    }
}

/// `wss://<host>/_iii/ws` of an `https://<host>` cloud. `http://` (`ws://`) only for a loopback
/// host: the Bearer must not cross a network in clear. The host is the parsed one, the one the
/// SDK connects to, and a URL with a user name or password is refused.
fn engine_address(cloud_url: &str) -> Result<String, CliError> {
    let base = cloud_url.trim_end_matches('/');
    let not_a_url = || CliError::usage(format!("{base} is not a URL: use https://<host>"));
    let url = url::Url::parse(base).map_err(|_| not_a_url())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CliError::usage(format!(
            "{base} carries a user name or password: use https://<host>"
        )));
    }
    let rest = base
        .split_once("://")
        .map(|(_, r)| r)
        .ok_or_else(not_a_url)?;
    match url.scheme() {
        "https" => Ok(format!("wss://{rest}/_iii/ws")),
        "http" => {
            let loopback = match url.host() {
                Some(url::Host::Domain(d)) => d == "localhost",
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if !loopback {
                return Err(CliError::usage(format!(
                    "{base} is plain http: your credential would cross the network unencrypted, use https://{}",
                    url.host_str().unwrap_or_default()
                )));
            }
            Ok(format!("ws://{rest}/_iii/ws"))
        }
        _ => Err(not_a_url()),
    }
}

/// A connection to iii cloud's functions with the credential in use.
struct Cloud {
    iii: IIIClient,
    url: String,
    source: Source,
    /// The credential, for the one call that is plain HTTP (`uploads.create`).
    token: String,
}

/// A credential of iii cloud, and where it was found.
pub enum Credential {
    /// The API key in `III_TOKEN`.
    ApiKey(String),
    /// The token of the environment's GitHub Actions key, for GitHub's OIDC token.
    GithubActions(String),
    /// The session `iii cloud login` saved.
    Session(Session),
}

impl Credential {
    fn into_source(self) -> (Source, String) {
        match self {
            Self::ApiKey(token) | Self::GithubActions(token) => (Source::Env, token),
            Self::Session(session) => (Source::Saved(session.clone()), session.token),
        }
    }
}

/// The credential `iii cloud` uses for `cloud_url`, in its order: `III_TOKEN` when it is an API
/// key; else, in a GitHub Actions job that may ask for an OIDC token, the token of the
/// environment's GitHub Actions key (`environment`, `--env`, picks one when several trust the
/// branch); else the session saved in `sessions`. `None` when there is none. A cloud URL that
/// would send a credential in clear is refused first.
pub async fn find_credential(
    cloud_url: &str,
    environment: Option<&str>,
    var: &dyn Fn(&str) -> Option<String>,
    sessions: Option<&std::path::Path>,
) -> Result<Option<Credential>, CliError> {
    let url = cloud_url.trim_end_matches('/');
    // A token goes to the cloud only over https, or http to a loopback host.
    engine_address(url)?;
    if let Some(key) = session::api_key(var(TOKEN_ENV)) {
        return Ok(Some(Credential::ApiKey(key)));
    }
    if let Some(token) = oidc::exchange(url, environment, var).await? {
        return Ok(Some(Credential::GithubActions(token)));
    }
    match sessions {
        Some(path) => Ok(session::saved(path, url)?.map(Credential::Session)),
        None => Ok(None),
    }
}

/// Refuses a URL a credential would cross the network to in clear: https, or http to a loopback
/// host, without a user name or password.
pub fn secure_url(url: &str) -> Result<(), CliError> {
    engine_address(url).map(|_| ())
}

impl Cloud {
    /// Connects with the credential [`find_credential`] finds.
    async fn connect(cloud_url: &str, environment: Option<&str>) -> Result<Self, CliError> {
        let url = cloud_url.trim_end_matches('/').to_string();
        let sessions = session::path();
        let var = |name: &str| std::env::var(name).ok();
        let found = find_credential(&url, environment, &var, sessions.as_deref().ok()).await?;
        let Some(credential) = found else {
            sessions?;
            let error = session::not_signed_in(&url);
            return Err(
                if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
                    CliError::usage(format!(
                        "{}; or give the job `permissions: id-token: write` to sign in with GitHub's OIDC token",
                        error.message
                    ))
                } else {
                    error
                },
            );
        };
        let (source, token) = credential.into_source();
        Self::connect_with(url, source, &token).await
    }

    async fn connect_with(url: String, source: Source, token: &str) -> Result<Self, CliError> {
        let iii = register_worker(
            &engine_address(&url)?,
            InitOptions {
                metadata: Some(WorkerMetadata {
                    name: "iii-cli".into(),
                    ..Default::default()
                }),
                // A second connection must never take the caller's worker name or namespace
                // (`III_WORKER_NAME`, `III_NAMESPACE`): the cloud's functions are in `default`.
                identity: WorkerIdentityMode::Explicit,
                namespace: Some("default".into()),
                // The SDK exports spans to `<cloud>/_iii/ws/otel` with the Bearer: not for a CLI.
                otel: Some(OtelConfig {
                    enabled: Some(false),
                    ..Default::default()
                }),
                headers: Some(HashMap::from([(
                    "authorization".to_owned(),
                    format!("Bearer {token}"),
                )])),
            },
        );
        if iii
            .wait_until_registered(Duration::from_secs(15))
            .await
            .is_err()
        {
            return Err(CliError::failed(format!(
                "cannot reach iii cloud at {url}: check the address (--cloud-url, III_CLOUD_URL) and your network"
            )));
        }
        Ok(Self {
            iii,
            url,
            source,
            token: token.to_owned(),
        })
    }

    /// `cloud::<operation>` with its input object: the answer's JSON, or the API's error.
    async fn call(&self, operation: &str, input: Value) -> Result<Value, CliError> {
        self.call_within(operation, input, Duration::from_secs(60))
            .await
    }

    async fn call_within(
        &self,
        operation: &str,
        input: Value,
        timeout: Duration,
    ) -> Result<Value, CliError> {
        self.once(operation, input, timeout)
            .await
            .map_err(api_error)
    }

    async fn once(&self, operation: &str, input: Value, timeout: Duration) -> Result<Value, Error> {
        let request = CallRequest {
            timeout_ms: Some(timeout.as_millis() as u64),
            ..CallRequest::new(format!("cloud::{operation}"), input)
        };
        self.iii.call(request).await
    }

    /// A call that only reads: a transport error (not an answer of the API) is tried again, 3
    /// tries with a growing pause.
    async fn call_retrying(&self, operation: &str, input: Value) -> Result<Value, CliError> {
        retrying(&[Duration::from_secs(1), Duration::from_secs(3)], || {
            self.once(operation, input.clone(), Duration::from_secs(60))
        })
        .await
        .map_err(api_error)
    }
}

impl Cloud {
    /// `uploads.create` (`POST /api/v1/teams/{team}/environments/{env}/uploads`): the gzip
    /// archive of the code to deploy, always with the same Idempotency-Key, so the API stores it
    /// once. Sent again once after a network failure or a 502, 503 or 504; and while iii cloud is
    /// busy receiving code (429: as many archives as it takes, or another upload of the team),
    /// after each `Retry-After` for [`BUSY`] from the first 429, calling `busy` before the first
    /// wait.
    async fn upload(
        &self,
        team: &str,
        environment: &str,
        archive: bytes::Bytes,
        busy: impl FnOnce(),
    ) -> Result<Value, CliError> {
        let url = format!(
            "{}/api/v1/teams/{team}/environments/{environment}/uploads",
            self.url
        );
        let key = uuid::Uuid::new_v4().to_string();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(UPLOAD)
            .user_agent(concat!("iii/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| CliError::failed(format!("cannot send the code: {e}")))?;
        let mut busy = Some(busy);
        let mut since: Option<tokio::time::Instant> = None;
        let mut retried = false;
        loop {
            let sent = http
                .post(&url)
                .bearer_auth(&self.token)
                .header("Idempotency-Key", &key)
                .header(reqwest::header::CONTENT_TYPE, "application/gzip")
                .body(archive.clone())
                .send()
                .await;
            let response = match sent {
                Ok(response) => response,
                Err(_) if !retried => {
                    retried = true;
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
                Err(e) => {
                    return Err(CliError::failed(format!(
                        "cannot send the code to iii cloud at {}: {e}",
                        self.url
                    )));
                }
            };
            let status = response.status().as_u16();
            if response.status().is_success() {
                return response.json().await.map_err(|e| {
                    CliError::failed(format!(
                        "iii cloud stored the code but its answer is not JSON ({e}): run it again"
                    ))
                });
            }
            if matches!(status, 502..=504) && !retried {
                retried = true;
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let body: Value = response.json().await.unwrap_or(Value::Null);
            if status == 429 {
                let waited = since
                    .get_or_insert_with(tokio::time::Instant::now)
                    .elapsed();
                if let Some(pause) = busy_pause(retry_after, waited) {
                    if let Some(busy) = busy.take() {
                        busy();
                    }
                    tokio::time::sleep(pause).await;
                    continue;
                }
                return Err(CliError::failed(format!(
                    "iii cloud stayed busy receiving code (or another upload of this team was in progress) for {} minutes, and did not take this code. Run the deployment again in a few minutes.",
                    BUSY.as_secs() / 60
                )));
            }
            return Err(upload_refusal(status, &body, &self.source));
        }
    }
}

/// `uploads.create`: up to 100 MiB from a CI's network, then checked by the API.
const UPLOAD: Duration = Duration::from_secs(900);
/// How long an upload is sent again for, from its first 429: then the CI run fails rather than
/// hold its runner.
const BUSY: Duration = Duration::from_secs(300);
/// The pause after such a 429 when its `Retry-After` is missing or not a number of seconds.
const BUSY_PAUSE: Duration = Duration::from_secs(10);

/// The pause before an upload iii cloud was too busy to receive is sent again: its `Retry-After`
/// (at least a second), or [`BUSY_PAUSE`]; `None` when that would end past [`BUSY`] from the
/// first 429, `waited` ago.
fn busy_pause(retry_after: Option<Duration>, waited: Duration) -> Option<Duration> {
    let pause = retry_after
        .unwrap_or(BUSY_PAUSE)
        .max(Duration::from_secs(1));
    waited
        .checked_add(pause)
        .is_some_and(|total| total <= BUSY)
        .then_some(pause)
}

/// A refusal of `uploads.create`, from its error body `{code, message, fix}`: exit 2 for a
/// credential, code iii cloud can't take (413 `UPLOAD_TOO_LARGE`, 422 `INVALID_ARCHIVE`) or a
/// request it judged wrong; 1 for the rest.
fn upload_refusal(status: u16, body: &Value, source: &Source) -> CliError {
    let text = |key: &str| body[key].as_str().filter(|s| !s.is_empty());
    let code = text("code").unwrap_or_default();
    let fix = match status {
        // The API answers a key without `deploy` 401, as one that is not valid: it may be either.
        401 if *source == Source::Env => {
            "Sending code takes a key of this environment with the `deploy` permission, neither revoked nor expired: `iii cloud whoami` shows the key.".to_owned()
        }
        401 => "Sign in again with `iii cloud login`.".to_owned(),
        _ => text("fix").map(str::to_owned).unwrap_or_else(|| match status {
            // A proxy's own limit, before the API's.
            413 => "Send less: leave out what the build does not need in a .iiicloudignore file at the root of the folder.".to_owned(),
            _ => String::new(),
        }),
    };
    let message = text("message")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("iii cloud refused the code (HTTP {status})."));
    let message = format!("{message} {fix}").trim_end().to_owned();
    match (status, code) {
        (401 | 403 | 413, _)
        | (422, "VALIDATION_FAILED" | "INVALID_ARCHIVE" | "UPLOAD_REQUIRED") => {
            CliError::usage(message)
        }
        _ => CliError::failed(message),
    }
}

/// `attempt` again after each pause while it fails without an answer from the API.
async fn retrying<T, F, Fut>(pauses: &[Duration], mut attempt: F) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Error>>,
{
    let mut last = attempt().await;
    for pause in pauses {
        if !matches!(&last, Err(e) if !matches!(e, Error::Remote { .. })) {
            break;
        }
        tokio::time::sleep(*pause).await;
        last = attempt().await;
    }
    last
}

/// Runs `git -C <dir> <args>`: its trimmed output, or `None` when git fails or says nothing.
pub fn git(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    // The repository of `dir`, not one the environment names (a git hook sets `GIT_DIR`).
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The HTTP answer an error of a cloud function carries in `stacktrace`: its status and error body
/// (`{code, message, fix}`). `None` for an error of the engine or the transport.
fn http_answer(error: &Error) -> Option<(u16, Value)> {
    let Error::Remote {
        stacktrace: Some(stacktrace),
        ..
    } = error
    else {
        return None;
    };
    let mut answer = serde_json::from_str::<Value>(stacktrace).ok()?;
    let status = u16::try_from(answer["status"].as_u64()?).ok()?;
    Some((status, answer["body"].take()))
}

/// An error of a cloud function carries `stacktrace` = `{"status", "body"}`: the HTTP answer.
fn api_error(error: Error) -> CliError {
    let status = http_answer(&error).map(|(status, _)| status);
    match error {
        Error::Remote { code, message, .. } => {
            match status {
                // A commit where only code sent deploys: the fix is to drop --commit.
                Some(422) if code == "UPLOAD_REQUIRED" => CliError::usage(
                    "this environment has no repository, so it can't deploy a commit: run `iii cloud deploy` without --commit, which sends the folder",
                ),
                // A request iii cloud calls malformed, or code it can't take, is bad usage, as
                // `iii-cloud` exits.
                Some(422) if matches!(code.as_str(), "VALIDATION_FAILED" | "INVALID_ARCHIVE") => {
                    CliError::usage(message)
                }
                Some(413) => CliError::usage(message),
                // 401 says which case it is (not valid, revoked, expired); 403, a missing permission.
                Some(401 | 403) => CliError::usage(if message.is_empty() {
                    format!(
                        "iii cloud did not accept the credential: run `iii cloud login`, or check {TOKEN_ENV}"
                    )
                } else {
                    message
                }),
                _ => CliError::failed(message),
            }
        }
        Error::Timeout => CliError::failed("iii cloud did not answer in time: try again"),
        other => CliError::failed(format!("iii cloud call failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_api_key_in_the_environment_wins_over_the_session_and_nothing_else_does() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cloud.toml");
        let none = |_: &str| None;
        assert!(
            find_credential("https://x", None, &none, Some(&file))
                .await
                .unwrap()
                .is_none()
        );
        let saved = Session {
            token: "iiia_saved".into(),
            expires_at: None,
            email: None,
        };
        session::save(&file, "https://x", saved.clone()).unwrap();
        let key = |name: &str| (name == TOKEN_ENV).then(|| " iii_k1_secret \n".to_owned());
        let found = find_credential("https://x/", None, &key, Some(&file))
            .await
            .unwrap();
        assert!(matches!(found, Some(Credential::ApiKey(k)) if k == "iii_k1_secret"));
        // A worker pod's machine token (hex) is never sent: the session is the credential.
        let machine = |name: &str| (name == TOKEN_ENV).then(|| "a".repeat(61));
        let found = find_credential("https://x", None, &machine, Some(&file))
            .await
            .unwrap();
        assert!(matches!(found, Some(Credential::Session(s)) if s == saved));
        // A URL that would send it in clear is refused before anything is read.
        assert_eq!(
            find_credential("http://cloud.example", None, &key, Some(&file))
                .await
                .err()
                .map(|e| e.code),
            Some(2)
        );
    }

    #[test]
    fn a_cloud_url_has_its_engine_under_iii_ws() {
        assert_eq!(
            engine_address("https://cloud.iii.dev/").unwrap(),
            "wss://cloud.iii.dev/_iii/ws"
        );
        assert_eq!(
            engine_address("http://127.0.0.1:3111").unwrap(),
            "ws://127.0.0.1:3111/_iii/ws"
        );
        assert_eq!(
            engine_address("http://[::1]:3111").unwrap(),
            "ws://[::1]:3111/_iii/ws"
        );
        assert_eq!(
            engine_address("http://localhost").unwrap(),
            "ws://localhost/_iii/ws"
        );
        assert_eq!(engine_address("cloud.iii.dev").unwrap_err().code, 2);
    }

    #[test]
    fn a_bearer_never_goes_over_plain_http_to_another_host() {
        for url in [
            "http://cloud.iii.dev",
            "http://10.0.0.5:3111",
            "http://127.0.0.1.evil.test",
            "http://localhost@evil.test",
            "http://127.0.0.1:3111@evil.test",
        ] {
            let error = engine_address(url).unwrap_err();
            assert_eq!(error.code, 2, "{url}");
            assert!(error.message.contains("https://"), "{url}");
        }
    }

    #[tokio::test]
    async fn a_transport_error_is_tried_again_and_an_api_answer_is_not() {
        let pause = [Duration::from_millis(1); 2];
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let count = || tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let ok = retrying(&pause, || {
            let n = count();
            async move { if n < 3 { Err(Error::Timeout) } else { Ok(n) } }
        })
        .await;
        assert!(ok.is_ok());
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 3);

        let tries = std::sync::atomic::AtomicUsize::new(0);
        let remote = retrying(&pause, || async {
            tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), _>(Error::Remote {
                code: "X".into(),
                message: "no".into(),
                stacktrace: None,
            })
        })
        .await;
        assert!(remote.is_err());
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 1);

        let tries = std::sync::atomic::AtomicUsize::new(0);
        let down = retrying(&pause, || async {
            tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), _>(Error::Timeout)
        })
        .await;
        assert!(down.is_err());
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn a_401_or_403_is_a_credential_problem_shown_as_it_is_and_any_other_status_is_the_apis_message()
     {
        let remote = |status: u64, message: &str| Error::Remote {
            code: if status == 422 { "PLAN_BLOCKED" } else { "X" }.into(),
            message: message.into(),
            stacktrace: Some(format!(r#"{{"status":{status},"body":{{}}}}"#)),
        };
        let revoked = api_error(remote(401, "This API key was revoked."));
        assert_eq!(
            (revoked.code, revoked.message.as_str()),
            (2, "This API key was revoked.")
        );
        assert_eq!(api_error(remote(403, "No.")).code, 2);
        let other = api_error(remote(422, "Fix the compose."));
        assert_eq!(
            (other.code, other.message.as_str()),
            (1, "Fix the compose.")
        );
        let malformed = api_error(Error::Remote {
            code: "VALIDATION_FAILED".into(),
            message: "commit is not a SHA.".into(),
            stacktrace: Some(r#"{"status":422,"body":{}}"#.into()),
        });
        assert_eq!(malformed.code, 2);
        // A commit for an environment without a repository: the fix is to drop --commit.
        let commit = api_error(Error::Remote {
            code: "UPLOAD_REQUIRED".into(),
            message: "This project has no repository.".into(),
            stacktrace: Some(r#"{"status":422,"body":{}}"#.into()),
        });
        assert_eq!(commit.code, 2);
        assert!(
            commit.message.contains("without --commit"),
            "{}",
            commit.message
        );
    }

    #[tokio::test]
    async fn sign_out_ends_the_session_in_iii_cloud_and_an_ended_one_is_fine() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::post;
        use std::sync::{Arc, Mutex};
        for (status, ended) in [(204, true), (401, true), (500, false)] {
            let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
            let got = seen.clone();
            let app = axum::Router::new().route(
                "/api/v1/auth/sign-out",
                post(move |headers: HeaderMap| {
                    let got = got.clone();
                    async move {
                        got.lock().unwrap().push((
                            headers["authorization"].to_str().unwrap().to_owned(),
                            headers.contains_key("idempotency-key"),
                        ));
                        StatusCode::from_u16(status).unwrap()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            assert_eq!(
                sign_out(&url, "iiia_session").await.is_ok(),
                ended,
                "{status}"
            );
            assert_eq!(
                seen.lock().unwrap().as_slice(),
                [("Bearer iiia_session".to_owned(), true)]
            );
        }
        // Never to a plain http host that is not this machine.
        assert!(
            sign_out("http://cloud.example", "iiia_session")
                .await
                .is_err()
        );
    }

    #[test]
    fn whoami_lists_every_environment_of_a_key_of_several() {
        use fake::{Key, key_answer};
        let out = Out::plain();
        let two = key_answer(Key::Two, &["deploy", "read"]);
        let lines = key_lines(&out, &deploy::KeyInfo::read(&two).unwrap());
        assert_eq!(
            lines,
            [
                "Team         Acme (acme)",
                "Project      web",
                "Environments staging (branch main)",
                "             production (production, branch main)",
                "             deploy and rollback take --env <name> to pick one",
                "API key      ci (key id k1)",
                "Permissions  deploy, read",
                "Expires      never",
            ]
        );
        // --json carries them as iii cloud lists them.
        assert_eq!(key_json(two.clone()), two);
        // A key of one: one line, as before; from an older iii cloud, `environments` is added.
        let older = key_answer(Key::Older, &["deploy"]);
        let lines = key_lines(&out, &deploy::KeyInfo::read(&older).unwrap());
        assert_eq!(lines[2], "Environment  staging (branch main)");
        assert_eq!(lines.len(), 6);
        assert_eq!(
            key_json(older.clone())["environments"],
            serde_json::json!([fake::staging()])
        );
        // So is a list that is empty or null: what the lines show.
        for none in [serde_json::json!([]), Value::Null] {
            let mut answer = older.clone();
            answer["environments"] = none;
            let key = deploy::KeyInfo::read(&answer).unwrap();
            assert_eq!(
                key_lines(&out, &key)[2],
                "Environment  staging (branch main)"
            );
            assert_eq!(
                key_json(answer)["environments"],
                serde_json::json!([fake::staging()])
            );
        }
    }

    #[test]
    fn the_http_answer_of_a_cloud_error_is_its_status_and_body() {
        let error = fake::refusal(404, "NOT_FOUND", "No such deployment.", "Check it.");
        assert_eq!(
            http_answer(&error),
            Some((
                404,
                serde_json::json!({"code": "NOT_FOUND", "message": "No such deployment.", "fix": "Check it."})
            ))
        );
        assert_eq!(http_answer(&Error::Timeout), None);
    }

    #[test]
    fn a_busy_cloud_gets_the_upload_again_after_its_retry_after_for_five_minutes_in_all() {
        let s = Duration::from_secs;
        assert_eq!(busy_pause(Some(s(10)), Duration::ZERO), Some(s(10)));
        assert_eq!(
            busy_pause(None, Duration::ZERO),
            Some(s(10)),
            "no Retry-After"
        );
        assert_eq!(
            busy_pause(Some(s(0)), Duration::ZERO),
            Some(s(1)),
            "at least a second"
        );
        assert_eq!(
            busy_pause(Some(s(10)), s(290)),
            Some(s(10)),
            "up to 5 minutes"
        );
        assert_eq!(busy_pause(Some(s(10)), s(291)), None, "never past them");
        assert_eq!(
            busy_pause(Some(s(301)), Duration::ZERO),
            None,
            "asked to wait longer"
        );
        assert_eq!(busy_pause(Some(Duration::MAX), s(1)), None);
    }

    #[test]
    fn code_iii_cloud_cant_take_exits_2_and_an_expired_upload_1() {
        let body =
            |code: &str| serde_json::json!({"code": code, "message": "No.", "fix": "Fix it."});
        for (status, code) in [
            (413, "UPLOAD_TOO_LARGE"),
            (422, "INVALID_ARCHIVE"),
            (422, "VALIDATION_FAILED"),
            (403, "FORBIDDEN"),
        ] {
            let error = upload_refusal(status, &body(code), &Source::Env);
            assert_eq!(
                (error.code, error.message.as_str()),
                (2, "No. Fix it."),
                "{code}"
            );
        }
        assert_eq!(
            upload_refusal(422, &body("UPLOAD_EXPIRED"), &Source::Env).code,
            1
        );
        assert_eq!(upload_refusal(500, &body("INTERNAL"), &Source::Env).code, 1);
        // A key without `deploy` is a 401 too: the fix says both.
        let error = upload_refusal(401, &body("UNAUTHENTICATED"), &Source::Env);
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("`deploy` permission"),
            "{}",
            error.message
        );
        assert!(
            upload_refusal(
                401,
                &body("UNAUTHENTICATED"),
                &Source::Saved(session::Session {
                    token: "iiia_x".into(),
                    expires_at: None,
                    email: None,
                })
            )
            .message
            .contains("iii cloud login")
        );
        // A proxy's own 413, without the API's body.
        let error = upload_refusal(413, &serde_json::Value::Null, &Source::Env);
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains(".iiicloudignore"),
            "{}",
            error.message
        );
    }
}
