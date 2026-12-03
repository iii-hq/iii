// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud login | logout | whoami | deploy`: the CLI of iii cloud.
//!
//! iii cloud's API is iii functions on `wss://<host>/_iii/ws`, one per OpenAPI operation
//! (`deployments.create` is `cloud::deployments::create`), called with the session or API key
//! (`III_TOKEN`, `iii_…`) as a Bearer on the handshake. Only the device sign-in is plain HTTP:
//! nobody has a credential yet.

mod deploy;
mod login;
mod out;
mod session;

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

pub use deploy::{BuiltFrom, DeployArgs};
use session::{Source, TOKEN_ENV};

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
    /// In CI, set `III_TOKEN` to an iii cloud API key (`iii_…`) instead. The session lasts 90
    /// days and is saved in `~/.iii/cloud.toml`, readable only by you.
    Login(CloudUrlArgs),

    /// Forget the saved iii cloud session
    Logout(CloudUrlArgs),

    /// Show who is signed in to iii cloud, or what the API key in `III_TOKEN` is for
    Whoami(WhoamiArgs),

    /// Deploy to an iii cloud environment, from a commit or from built files
    ///
    /// With the files `iii build --publish` wrote to `.iii/cloud/` (or a compose file given with
    /// `-f`, with its lock beside it), those files are sent, and `--commit`, if given, must be
    /// the commit they were built from. Otherwise iii cloud deploys a commit of the project's
    /// repository: `--commit <sha>`, or the head of the environment's branch.
    ///
    /// `III_TOKEN` (an API key, `iii_…`) names the environment; without it, sign in with
    /// `iii cloud login` and pass `--env`.
    ///
    /// Exit codes: 0 live (without --wait: created), 1 failed, canceled or replaced, or the API
    /// failed, 2 bad usage or a credential that is missing, not valid or lacks a permission,
    /// 3 needs your action (the console URL is printed), 4 --wait timed out.
    Deploy(DeployArgs),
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
        CloudCommand::Logout(url) => finish(logout(&url.cloud_url)),
        CloudCommand::Whoami(whoami) => finish(self::whoami(whoami).await),
        CloudCommand::Deploy(deploy) => finish(deploy::run(deploy).await),
    }
}

fn logout(cloud_url: &str) -> Result<i32, CliError> {
    let forgotten = session::forget(&session::path()?, cloud_url)?;
    println!(
        "{}",
        if forgotten {
            "Signed out. The session stays valid until it expires: revoke it in Sessions in the console to end it now."
        } else {
            "Not signed in: nothing to forget."
        }
    );
    Ok(0)
}

async fn whoami(args: &WhoamiArgs) -> Result<i32, CliError> {
    let out = Out::from_env(args.json);
    let cloud = Cloud::connect(&args.cloud.cloud_url).await?;
    if cloud.source == Source::Env {
        // An API key belongs to one environment and cannot ask who it is: ask what it is for.
        let answer = cloud.call("keys::current", serde_json::json!({})).await?;
        let key = deploy::KeyInfo::read(&answer)?;
        out.json(&answer);
        let label = |text: &str| out.paint(Paint::Dim, &format!("{text:<13}"));
        out.line(&format!(
            "{}{} ({})",
            label("Team"),
            key.team.name,
            key.team.slug
        ));
        out.line(&format!("{}{}", label("Project"), key.project.name));
        out.line(&format!(
            "{}{} ({}branch {})",
            label("Environment"),
            key.environment.name,
            if key.environment.production {
                "production, "
            } else {
                ""
            },
            key.environment.branch
        ));
        out.line(&format!(
            "{}{} (key id {})",
            label("API key"),
            key.key.name,
            key.key.key_id
        ));
        out.line(&format!(
            "{}{}",
            label("Permissions"),
            out.paint(Paint::Bold, &key.key.permissions_text())
        ));
        out.line(&format!(
            "{}{}",
            label("Expires"),
            key.key.expires_at.as_deref().unwrap_or("never")
        ));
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
}

impl Cloud {
    async fn connect(cloud_url: &str) -> Result<Self, CliError> {
        let url = cloud_url.trim_end_matches('/').to_string();
        let (source, token) =
            session::credential(&session::path()?, &url, std::env::var(TOKEN_ENV).ok())?;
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
        Ok(Self { iii, url, source })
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
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// An error of a cloud function carries `stacktrace` = `{"status", "body"}`: the HTTP answer.
fn api_error(error: Error) -> CliError {
    match error {
        Error::Remote {
            code,
            message,
            stacktrace,
        } => {
            let status = stacktrace
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v["status"].as_u64());
            match status {
                // A request iii cloud calls malformed is bad usage, as `iii-cloud` exits.
                Some(422) if code == "VALIDATION_FAILED" => CliError::usage(message),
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
    }
}
