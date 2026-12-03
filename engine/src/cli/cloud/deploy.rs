// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud deploy`: `cloud::deployments::create` by commit or by compose files, and with
//! `--wait` the deployment's events until it ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use futures_util::StreamExt;
use iii_sdk::{InputStream, protocol::StreamChannelRef};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::out::{Out, Paint};
use super::{CliError, Cloud, CloudUrlArgs, git, session::Source};

#[derive(Args, Debug, Clone)]
pub struct DeployArgs {
    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// The environment to deploy, by name (`production`, `staging`...). Not needed with an API
    /// key: the key is for one environment.
    #[arg(long, value_name = "NAME")]
    pub env: Option<String>,

    /// The project, by name. Default: the project of this repository's `origin` remote.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,

    /// The team, by slug or id. Default: your only team.
    #[arg(long, value_name = "SLUG|ID")]
    pub team: Option<String>,

    /// The commit to deploy, 7 to 40 hexadecimal characters. Without it, iii cloud deploys the
    /// head of the environment's branch. With built files, it must be the commit they were built
    /// from.
    #[arg(long, value_name = "SHA", value_parser = commit)]
    pub commit: Option<String>,

    /// Send this compose file, with its lock beside it, instead of a commit. Default: the files
    /// `iii build --publish` wrote to `.iii/cloud/`, when both are there.
    #[arg(short = 'f', long = "file", value_name = "COMPOSE")]
    pub file: Option<PathBuf>,

    /// Follow the deployment, one line per stage, until it is live, fails or needs your action.
    #[arg(long)]
    pub wait: bool,

    /// How long --wait follows the deployment, such as 90s, 30m or 1h30m.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "30m",
        value_parser = duration,
        requires = "wait"
    )]
    pub timeout: Duration,

    /// Approve a plan that creates resources or overrides settings changed in the console.
    #[arg(long)]
    pub confirm: bool,

    /// Print the result as JSON on stdout (`url`, `deployment`, and `timed_out` on a timeout);
    /// the progress lines go to stderr.
    #[arg(long)]
    pub json: bool,
}

/// A commit as `deployments.create` takes it: `^[0-9a-f]{7,40}$`, lowercased.
fn commit(raw: &str) -> Result<String, String> {
    let sha = raw.trim().to_ascii_lowercase();
    if (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(sha)
    } else {
        Err("a commit is 7 to 40 hexadecimal characters, such as f0c2b9a".to_owned())
    }
}

/// At most a week: no deployment waits that long.
const LONGEST: u64 = 7 * 24 * 3600;

/// `90s`, `30m`, `1h30m`, `2h`, or seconds alone (`600`): hours, minutes and seconds in that
/// order, each once. The grammar of the `iii-cloud` CLI.
fn duration(raw: &str) -> Result<Duration, String> {
    let text = raw.trim();
    let bad = || format!("`{text}` is not a duration: use h, m and s, such as 90s, 30m or 1h30m");
    if text.is_empty() {
        return Err(bad());
    }
    let mut total: u64 = 0;
    if text.bytes().all(|b| b.is_ascii_digit()) {
        total = text.parse().map_err(|_| bad())?;
    } else {
        let mut digits = String::new();
        // The rank of the last unit: each comes once, larger first.
        let mut last = u8::MAX;
        for c in text.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
                continue;
            }
            let (rank, seconds) = match c {
                'h' => (3, 3600),
                'm' => (2, 60),
                's' => (1, 1),
                _ => return Err(bad()),
            };
            if digits.is_empty() || rank >= last {
                return Err(bad());
            }
            let n: u64 = digits.parse().map_err(|_| bad())?;
            total = n
                .checked_mul(seconds)
                .and_then(|s| total.checked_add(s))
                .ok_or_else(bad)?;
            digits.clear();
            last = rank;
        }
        if !digits.is_empty() {
            return Err(bad());
        }
    }
    if total == 0 {
        return Err("the timeout must be longer than 0s".to_owned());
    }
    if total > LONGEST {
        return Err("the timeout is at most 7 days (168h)".to_owned());
    }
    Ok(Duration::from_secs(total))
}

/// A duration as `--timeout` takes it, for a message: `30m`, `1h30m`, `90s` is `1m30s`.
fn show_duration(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct Team {
    pub id: String,
    pub slug: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub endpoint_slug: String,
    /// Not in the answer of `keys.current`.
    #[serde(default)]
    repository: Option<Repository>,
}

#[derive(Debug, Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Debug, Deserialize)]
pub struct Environment {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub production: bool,
    #[serde(default)]
    pub branch: String,
}

/// What `keys.current` answers: the key, and the one environment it acts in.
#[derive(Debug, Deserialize)]
pub struct KeyInfo {
    pub key: KeyMeta,
    pub team: Team,
    pub project: Project,
    pub environment: Environment,
}

#[derive(Debug, Deserialize)]
pub struct KeyMeta {
    pub key_id: String,
    #[serde(default)]
    pub name: String,
    pub permissions: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl KeyInfo {
    pub fn read(answer: &Value) -> Result<Self, CliError> {
        serde_json::from_value(answer.clone()).map_err(|e| {
            CliError::failed(format!(
                "iii cloud sent an unexpected `keys::current` answer ({e}): check --cloud-url, it is the address of iii cloud"
            ))
        })
    }
}

impl KeyMeta {
    pub fn permissions_text(&self) -> String {
        match self.permissions.as_slice() {
            [] => "none".to_owned(),
            all => all.join(", "),
        }
    }

    /// Exit 2 when the key lacks `permission`, naming it and what it is for.
    fn needs(&self, permission: &str, purpose: &str) -> Result<(), CliError> {
        if self.permissions.iter().any(|p| p == permission) {
            return Ok(());
        }
        Err(CliError::usage(format!(
            "the API key \"{}\" lacks the `{permission}` permission, which it needs {purpose}; it has {}: create a key of the environment with that permission on the team's API keys page, and put it in III_TOKEN",
            self.name,
            self.permissions_text()
        )))
    }
}

fn list<T: for<'de> Deserialize<'de>>(answer: &Value, key: &str) -> Result<Vec<T>, CliError> {
    serde_json::from_value(answer[key].clone())
        .map_err(|_| CliError::failed(format!("iii cloud sent an unexpected `{key}` answer")))
}

fn pick_team<'a>(teams: &'a [Team], wanted: Option<&str>) -> Result<&'a Team, CliError> {
    match (wanted, teams) {
        (Some(w), _) => teams
            .iter()
            .find(|t| t.slug == w || t.id == w)
            .ok_or_else(|| CliError::usage(format!("you are in no team `{w}`: {}", slugs(teams)))),
        (None, [only]) => Ok(only),
        (None, []) => Err(CliError::usage(
            "you belong to no team: create one in the console",
        )),
        (None, _) => Err(CliError::usage(format!(
            "you are in several teams: pass --team with one of {}",
            slugs(teams)
        ))),
    }
}

fn slugs(teams: &[Team]) -> String {
    teams
        .iter()
        .map(|t| t.slug.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `owner/repo` of a GitHub remote, in its https, ssh or `git@` spelling.
fn repository_of(remote: &str) -> Option<String> {
    let path = remote.trim().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let tail = path
        .rsplit_once("github.com")?
        .1
        .trim_start_matches([':', '/']);
    let mut parts = tail.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    (parts.next().is_none() && !owner.is_empty() && !repo.is_empty())
        .then(|| format!("{owner}/{repo}"))
}

fn pick_project<'a>(
    projects: &'a [Project],
    wanted: Option<&str>,
    remote: Option<&str>,
) -> Result<&'a Project, CliError> {
    let names = || {
        projects
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(w) = wanted {
        return projects
            .iter()
            .find(|p| p.name == w)
            .ok_or_else(|| CliError::usage(format!("the team has no project `{w}`: {}", names())));
    }
    let repo = remote.and_then(repository_of);
    repo.as_deref()
        .and_then(|r| {
            projects.iter().find(|p| {
                p.repository
                    .as_ref()
                    .is_some_and(|x| x.full_name.eq_ignore_ascii_case(r))
            })
        })
        .ok_or_else(|| {
            CliError::usage(format!(
                "no project matches this repository's origin: pass --project with one of {}",
                names()
            ))
        })
}

fn pick_environment<'a>(
    environments: &'a [Environment],
    name: &str,
) -> Result<&'a Environment, CliError> {
    environments.iter().find(|e| e.name == name).ok_or_else(|| {
        let names: Vec<_> = environments.iter().map(|e| e.name.as_str()).collect();
        CliError::usage(format!(
            "the project has no environment `{name}`: {}",
            names.join(", ")
        ))
    })
}

struct Files {
    compose: String,
    lock: String,
    /// The commit `iii build --publish` recorded, when these are its files.
    built_at: Option<String>,
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// What `iii build --publish` records in the header of `.iii/cloud/worker-compose.yaml`: the
/// source compose and lock it was built from, and the commit.
#[derive(Debug, PartialEq)]
pub struct BuiltFrom {
    /// The source compose file, relative to the project directory.
    pub source: String,
    pub compose_sha256: String,
    /// `none` when the source has no lock.
    pub lock_sha256: String,
    pub commit: Option<String>,
}

impl BuiltFrom {
    /// The state of `source` (a compose file in `dir`) and of `dir`'s git HEAD now.
    pub fn of(dir: &Path, source: &Path) -> Result<Self, CliError> {
        let compose = std::fs::read(dir.join(source)).map_err(|e| {
            CliError::usage(format!("cannot read {}: {e}", dir.join(source).display()))
        })?;
        let lock = std::fs::read(dir.join(source.with_extension("lock")))
            .map_or_else(|_| "none".to_string(), |bytes| sha256(&bytes));
        Ok(Self {
            source: source.to_string_lossy().into_owned(),
            compose_sha256: sha256(&compose),
            lock_sha256: lock,
            commit: git(dir, &["rev-parse", "HEAD"]),
        })
    }

    pub fn header(&self) -> String {
        format!(
            "# source: {}\n# source-sha256: {}\n# lock-sha256: {}\n# commit: {}\n",
            self.source,
            self.compose_sha256,
            self.lock_sha256,
            self.commit.as_deref().unwrap_or("none")
        )
    }

    pub fn parse(text: &str) -> Option<Self> {
        let field = |name: &str| {
            let prefix = format!("# {name}: ");
            text.lines()
                .take_while(|l| l.starts_with('#'))
                .find_map(|l| l.strip_prefix(prefix.as_str()))
                .map(str::to_string)
        };
        Some(Self {
            source: field("source")?,
            compose_sha256: field("source-sha256")?,
            lock_sha256: field("lock-sha256")?,
            commit: field("commit").filter(|c| c != "none"),
        })
    }
}

/// Refuses `.iii/cloud/` files whose source compose or lock changed, or whose commit is no longer
/// HEAD, since `iii build --publish` wrote them: the commit it recorded.
fn check_fresh(dir: &Path, compose: &str) -> Result<Option<String>, CliError> {
    let again = "run `iii build --publish` again";
    let built = BuiltFrom::parse(compose).ok_or_else(|| {
        CliError::usage(format!(
            ".iii/cloud/worker-compose.yaml was not written by `iii build --publish`: {again}"
        ))
    })?;
    let now = BuiltFrom::of(dir, Path::new(&built.source))?;
    if now.compose_sha256 != built.compose_sha256 || now.lock_sha256 != built.lock_sha256 {
        return Err(CliError::usage(format!(
            "{} or its lock changed since the files in .iii/cloud/ were built: {again}",
            built.source
        )));
    }
    if built.commit.is_some() && now.commit != built.commit {
        let short = |c: &Option<String>| {
            c.as_deref()
                .map_or("?", |c| &c[..c.len().min(7)])
                .to_string()
        };
        return Err(CliError::usage(format!(
            "built from {}, now at {}: {again}",
            short(&built.commit),
            short(&now.commit)
        )));
    }
    Ok(built.commit)
}

/// The files to send: an explicit `-f` wins; else the files `iii build --publish` wrote, when both
/// exist; else none, and the deployment is a commit. The lock sits beside its compose file. Files
/// `iii build --publish` wrote must still be fresh.
fn read_files(dir: &Path, file: Option<&Path>) -> Result<Option<Files>, CliError> {
    let published = dir.join(".iii/cloud/worker-compose.yaml");
    let use_published =
        file.is_none() && published.is_file() && published.with_extension("lock").is_file();
    let compose = match file {
        Some(f) => dir.join(f),
        None if use_published => published,
        None => return Ok(None),
    };
    let lock = compose.with_extension("lock");
    let read = |path: &Path, fix: &str| {
        std::fs::read_to_string(path)
            .map_err(|e| CliError::usage(format!("cannot read {}: {e}. {fix}", path.display())))
    };
    let mut files = Files {
        compose: read(&compose, "Pass -f with your compose file.")?,
        lock: read(&lock, "Run `iii compose build` to write it.")?,
        built_at: None,
    };
    // Files `iii build --publish` wrote are checked however they were chosen, `-f` included,
    // against the project they were built in: the directory that holds their `.iii/cloud/`.
    if use_published || BuiltFrom::parse(&files.compose).is_some() {
        let project = compose
            .parent()
            .filter(|d| d.ends_with(".iii/cloud"))
            .and_then(|d| d.parent()?.parent())
            .unwrap_or(dir);
        files.built_at = check_fresh(project, &files.compose)?;
    }
    refuse_path_workers(&files.compose)?;
    Ok(Some(files))
}

/// iii cloud runs published workers only.
fn refuse_path_workers(compose: &str) -> Result<(), CliError> {
    let document: serde_yaml::Value = serde_yaml::from_str(compose)
        .map_err(|e| CliError::usage(format!("the compose file is not valid YAML: {e}")))?;
    let has_path = document["containers"]
        .as_mapping()
        .is_some_and(|containers| {
            containers.values().any(|c| {
                c["worker"]
                    .as_str()
                    .is_some_and(|w| w.starts_with("path://"))
            })
        });
    if has_path {
        return Err(CliError::usage(
            "iii cloud runs published workers: run `iii build --publish` first",
        ));
    }
    Ok(())
}

/// The body of `deployments.create`: the files and/or the commit, and the approvals only when asked.
fn request_body(files: Option<&Files>, commit: Option<String>, confirm: bool) -> Value {
    let mut body = json!({});
    if let Some(files) = files {
        body["files"] = json!({ "compose": files.compose, "lock": files.lock });
    }
    if let Some(commit) = commit {
        body["commit"] = json!(commit);
    }
    if confirm {
        body["confirm_resources"] = json!(true);
        body["confirm_overrides"] = json!(true);
    }
    body
}

/// The commit sent with built files: the one the build recorded; a `--commit` must be that one.
fn pick_commit(
    built_at: Option<String>,
    given: Option<String>,
) -> Result<Option<String>, CliError> {
    match (built_at, given) {
        (Some(built), Some(given)) if !built.starts_with(&given) => Err(CliError::usage(format!(
            "--commit {given} is not {}, the commit the files in .iii/cloud/ were built from: run `iii build --publish` again, or drop --commit",
            &built[..built.len().min(7)]
        ))),
        (Some(built), _) => Ok(Some(built)),
        (None, given) => Ok(given),
    }
}

pub async fn run(args: &DeployArgs) -> Result<i32, CliError> {
    // Read and refuse before the first call to iii cloud.
    let cwd = std::env::current_dir().map_err(|e| CliError::failed(e.to_string()))?;
    let files = read_files(&cwd, args.file.as_deref())?;
    // Files go with the full commit they come from: the deployment shows it, and the static site
    // uploaded for that commit is found by it. Without files, iii cloud fetches the commit given,
    // or the head of the environment's branch.
    let commit = match &files {
        Some(f) => match pick_commit(f.built_at.clone(), args.commit.clone())? {
            Some(commit) => Some(commit),
            None => Some(git(&cwd, &["rev-parse", "HEAD"]).ok_or_else(|| {
                CliError::usage(
                    "iii cloud deploy sends your files with the commit they come from: run it inside \
                     your project's git checkout, or pass --commit <sha>",
                )
            })?),
        },
        None => args.commit.clone(),
    };

    let remote = git(&cwd, &["remote", "get-url", "origin"]);
    let out = Out::from_env(args.json);
    let cloud = Cloud::connect(&args.cloud.cloud_url).await?;
    execute(&cloud, &out, args, files, commit, remote.as_deref(), PACE).await
}

/// Where a deployment goes, and the names its console URL is made of.
struct Target {
    team_id: String,
    team_slug: String,
    project_slug: String,
    environment_id: String,
    environment_name: String,
}

/// An API key is for one environment: `--team/--project/--env`, when given, must name it, and the
/// key must hold what the command needs.
fn key_target(args: &DeployArgs, key: KeyInfo) -> Result<Target, CliError> {
    let differs = |given: &Option<String>, names: &[&str]| {
        given.as_deref().is_some_and(|g| !names.contains(&g))
    };
    let (team, project, environment) = (&key.team, &key.project, &key.environment);
    if differs(&args.team, &[&team.slug, &team.id])
        || differs(
            &args.project,
            &[&project.name, &project.endpoint_slug, &project.id],
        )
        || differs(&args.env, &[&environment.name, &environment.id])
    {
        return Err(CliError::usage(format!(
            "this API key is for environment `{}` of project `{}` in team `{}`: drop --team/--project/--env, or use a key for the environment you mean",
            environment.name, project.name, team.slug
        )));
    }
    key.key.needs("deploy", "to start a deployment")?;
    // Following a deployment reads it: a key with `deploy` alone can start one, not watch it.
    if args.wait {
        key.key
            .needs("read", "to follow the deployment with --wait")?;
    }
    Ok(Target {
        team_id: key.team.id,
        team_slug: key.team.slug,
        project_slug: key.project.endpoint_slug,
        environment_id: key.environment.id,
        environment_name: key.environment.name,
    })
}

/// With an API key, the key says it. With a session, the team, project and environment are
/// chosen from what the person can see.
async fn resolve(
    cloud: &Cloud,
    args: &DeployArgs,
    remote: Option<&str>,
) -> Result<Target, CliError> {
    if cloud.source == Source::Env {
        let key = cloud.call("keys::current", json!({})).await?;
        return key_target(args, KeyInfo::read(&key)?);
    }
    let wanted = args.env.as_deref().ok_or_else(|| {
        CliError::usage("pass --env with the environment to deploy (production, staging...)")
    })?;
    let me = cloud.call("identity::me", json!({})).await?;
    let teams: Vec<Team> = list(&me, "teams")?;
    let team = pick_team(&teams, args.team.as_deref())?;
    let projects: Vec<Project> = list(
        &cloud
            .call("projects::list", json!({ "team_id": team.id }))
            .await?,
        "projects",
    )?;
    let project = pick_project(&projects, args.project.as_deref(), remote)?;
    let environments: Vec<Environment> = list(
        &cloud
            .call(
                "environments::list",
                json!({ "team_id": team.id, "project_id": project.id }),
            )
            .await?,
        "environments",
    )?;
    let environment = pick_environment(&environments, wanted)?;
    Ok(Target {
        team_id: team.id.clone(),
        team_slug: team.slug.clone(),
        project_slug: project.endpoint_slug.clone(),
        environment_id: environment.id.clone(),
        environment_name: environment.name.clone(),
    })
}

/// How long to wait: with no event, and between polls once the stream is given up.
#[derive(Clone, Copy)]
struct Pace {
    idle: Duration,
    poll: Duration,
}

const PACE: Pace = Pace {
    idle: Duration::from_secs(60),
    poll: Duration::from_secs(5),
};

/// The calls to iii cloud, once the local files and git facts are known.
async fn execute(
    cloud: &Cloud,
    out: &Out,
    args: &DeployArgs,
    files: Option<Files>,
    commit: Option<String>,
    remote: Option<&str>,
    pace: Pace,
) -> Result<i32, CliError> {
    let target = resolve(cloud, args, remote).await?;
    // The server's own deadline for the whole create is 300 s.
    let created = cloud
        .call_within(
            "deployments::create",
            json!({
                "team_id": target.team_id,
                "environment_id": target.environment_id,
                "idempotency_key": uuid::Uuid::new_v4().to_string(),
                "body": request_body(files.as_ref(), commit, args.confirm),
            }),
            Duration::from_secs(330),
        )
        .await?;
    let (Some(id), Some(number)) = (
        created["id"].as_str().map(str::to_owned),
        created["number"].as_u64(),
    ) else {
        return Err(CliError::failed(
            "iii cloud created a deployment but did not say its id and number: look for it on the environment's Deployments page",
        ));
    };
    let url = format!(
        "{}/{}/{}/{}/deployments/{number}",
        cloud.url, target.team_slug, target.project_slug, target.environment_name
    );
    out.line(&format!("Deployment #{number} started: {url}"));
    if !args.wait {
        // The answer of the create decides: a plan with blocking issues, or resources to approve, already waits.
        return Ok(conclude(out, &created, number, &url, args.confirm));
    }
    if let Some(detail) = waiting(&created) {
        out.line(&format!("  Queued: {detail}"));
    }
    let mut latest = created;
    let ids = (
        target.team_id.as_str(),
        target.environment_id.as_str(),
        id.as_str(),
    );
    match tokio::time::timeout(args.timeout, follow(cloud, out, ids, &mut latest, pace)).await {
        Ok(result) => {
            result?;
            Ok(conclude(out, &latest, number, &url, args.confirm))
        }
        Err(_) => {
            out.json(&result_json(&url, &latest, true));
            out.fail(
                &format!(
                    "Stopped waiting after {}: deployment #{number} is still {}. It goes on without the CLI.",
                    show_duration(args.timeout),
                    still(&latest)
                ),
                &[format!("  {url}")],
            );
            Ok(4)
        }
    }
}

/// Over, or waiting for someone: what `--wait` waits for.
fn settles(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("ready" | "failed" | "replaced" | "canceled" | "needs_action")
    )
}

fn settled(d: &Value) -> bool {
    settles(d["status"].as_str())
}

/// Prints one line per stage change until the deployment is settled, keeping `latest` as last
/// read. With no event for `pace.idle` the stream is given up and the deployment is read every
/// `pace.poll`.
async fn follow(
    cloud: &Cloud,
    out: &Out,
    (team, environment, deployment): (&str, &str, &str),
    latest: &mut Value,
    pace: Pace,
) -> Result<(), CliError> {
    let ids =
        json!({ "team_id": team, "environment_id": environment, "deployment_id": deployment });
    let mut shown: HashMap<String, String> = HashMap::new();
    let mut last_id: Option<String> = None;
    let mut polling = false;
    while !settled(latest) {
        let mut input = ids.clone();
        if let Some(id) = &last_id {
            input["last_event_id"] = json!(id);
        }
        // A stream that cannot be opened or breaks is not the end: the deployment below decides.
        if !polling
            && let Ok(answer) = cloud.call("deployments::events", input).await
            && let Ok(end) = serde_json::from_value::<StreamChannelRef>(answer["events"].clone())
            && let Ok(channel) = InputStream::from_ref(end, &cloud.iii)
        {
            let mut messages = channel.messages::<Value>();
            loop {
                let message = match tokio::time::timeout(pace.idle, messages.next()).await {
                    Err(_) => {
                        polling = true;
                        break;
                    }
                    Ok(Some(Ok(message))) => message,
                    Ok(_) => break,
                };
                if let Some(id) = message["id"].as_str() {
                    last_id = Some(id.to_string());
                }
                if let Some(line) = stage_line(out, &mut shown, &message["data"]["stage"]) {
                    out.line(&line);
                }
                // The stream replays the statuses of the past: the deployment says if it is over.
                if message["data"]["type"] == "status"
                    && settles(message["data"]["status"].as_str())
                {
                    break;
                }
            }
            channel.cancel().await;
        }
        *latest = cloud.call_retrying("deployments::get", ids.clone()).await?;
        for stage in latest["stages"].as_array().into_iter().flatten() {
            if let Some(line) = stage_line(out, &mut shown, stage) {
                out.line(&line);
            }
        }
        if !settled(latest) {
            tokio::time::sleep(if polling {
                pace.poll
            } else {
                Duration::from_secs(2)
            })
            .await;
        }
    }
    Ok(())
}

/// How far a stage status is: a stage never goes back, so a status read late (from the deployment,
/// ahead of the stream) is not shown again behind a later one.
fn rank(status: &str) -> u8 {
    match status {
        "pending" => 0,
        "running" => 1,
        _ => 2,
    }
}

/// The line of a stage that got further: `  Build: running`, `  Resources: running (2/4)`,
/// `  Build: failed`.
fn stage_line(out: &Out, shown: &mut HashMap<String, String>, stage: &Value) -> Option<String> {
    let name = stage["name"].as_str()?;
    let status = stage["status"].as_str()?;
    if rank(status) <= shown.get(name).map_or(0, |s| rank(s)) {
        return None;
    }
    shown.insert(name.to_owned(), status.to_owned());
    let paint = match status {
        "passed" => Paint::Green,
        "failed" => Paint::Red,
        "running" => Paint::Cyan,
        _ => Paint::Yellow,
    };
    let detail = stage["detail"]
        .as_str()
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    Some(format!(
        "  {}: {}{detail}",
        label(name),
        out.paint(paint, status)
    ))
}

/// The stage as the console names it.
fn label(stage: &str) -> &str {
    match stage {
        "validation" => "Validation",
        "build" => "Build",
        "resources" => "Resources",
        "config_secrets" => "Config & secrets",
        "workers" => "Workers",
        "routes_tls" => "Routes & TLS",
        other => other,
    }
}

/// What a queued deployment waits for (`waiting for #46`).
fn waiting(d: &Value) -> Option<&str> {
    (d["status"].as_str() == Some("queued"))
        .then(|| d["status_detail"].as_str())
        .flatten()
}

/// Where a deployment still is, for the timeout: its detail, else its status.
fn still(d: &Value) -> String {
    let status = d["status"]
        .as_str()
        .unwrap_or("in_progress")
        .replace('_', " ");
    match d["status_detail"].as_str() {
        Some(detail) if !detail.is_empty() => format!("{status} ({detail})"),
        _ => status,
    }
}

/// What `--json` prints: the console link and the deployment as last read.
fn result_json(url: &str, deployment: &Value, timed_out: bool) -> Value {
    let mut result = json!({ "url": url, "deployment": deployment });
    if timed_out {
        result["timed_out"] = json!(true);
    }
    result
}

/// The last lines, the JSON, and the exit code of how the deployment stands.
fn conclude(out: &Out, d: &Value, number: u64, url: &str, confirmed: bool) -> i32 {
    out.json(&result_json(url, d, false));
    let error = d.get("error").filter(|e| e.is_object());
    let text = |v: Option<&Value>, key: &str| {
        v.and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let (code, line) = match d["status"].as_str().unwrap_or_default() {
        "ready" => {
            out.line(&format!(
                "Deployment #{number} is {}: {url}",
                out.paint(Paint::Green, "live")
            ));
            return 0;
        }
        "failed" => {
            let at = text(error, "stage")
                .map(|stage| {
                    let worker = text(error, "worker")
                        .map(|w| format!(" ({w})"))
                        .unwrap_or_default();
                    format!(" at {}{worker}", label(&stage))
                })
                .unwrap_or_default();
            let why = text(error, "hint")
                .or_else(|| text(Some(d), "status_detail"))
                .map(|why| format!(": {why}"))
                .unwrap_or_else(|| ".".to_owned());
            (1, format!("Deployment #{number} failed{at}{why}"))
        }
        "canceled" => (1, format!("Deployment #{number} was canceled.")),
        "replaced" => (
            1,
            format!("Deployment #{number} was replaced by a newer deployment before it went live."),
        ),
        "needs_action" => (
            3,
            format!("Deployment #{number} needs your action: {}", needs(d)),
        ),
        // Queued or in progress, without --wait: created is done.
        _ => return 0,
    };
    let next = match text(error, "action") {
        Some(action) => format!("  {action}"),
        // Blocking plan issues (an error with its code): --confirm can't approve them.
        None if code == 3 && error.is_some() => "  See the plan in the console:".to_owned(),
        // Resources waiting for approval: --confirm approves them.
        None if code == 3 && !confirmed => {
            "  Approve it in the console, or run again with --confirm:".to_owned()
        }
        None if code == 3 => "  Approve or fix it in the console:".to_owned(),
        None => "  See it in the console:".to_owned(),
    };
    out.fail(&line, &[next, format!("  {url}")]);
    code
}

/// Why a deployment waits for someone: the plan's blocking issues, else what its detail says
/// ("Needs your action: approve the resources it creates").
fn needs(d: &Value) -> String {
    if let Some(hint) = d.pointer("/error/hint").and_then(Value::as_str) {
        return hint.to_owned();
    }
    let detail = d["status_detail"].as_str().unwrap_or_default();
    let rest = detail
        .strip_prefix("Needs your action")
        .unwrap_or(detail)
        .trim_start_matches([':', ' '])
        .trim();
    if rest.is_empty() || rest.starts_with('(') {
        "it waits for someone to approve or fix it in the console.".to_owned()
    } else if rest.ends_with('.') {
        rest.to_owned()
    } else {
        format!("{rest}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn team(slug: &str) -> Team {
        Team {
            id: format!("id-{slug}"),
            slug: slug.into(),
            name: slug.into(),
        }
    }

    fn project(name: &str, repo: &str) -> Project {
        Project {
            id: format!("id-{name}"),
            name: name.into(),
            endpoint_slug: format!("{name}-slug"),
            repository: Some(Repository {
                full_name: repo.into(),
            }),
        }
    }

    #[test]
    fn the_team_is_asked_for_by_slug_or_id_else_the_only_one_else_an_error_lists_them() {
        let teams = [team("a"), team("b")];
        assert_eq!(pick_team(&teams, Some("b")).unwrap().slug, "b");
        assert_eq!(pick_team(&teams, Some("id-a")).unwrap().slug, "a");
        let error = pick_team(&teams, None).unwrap_err();
        assert!(error.message.contains("a, b") && error.code == 2);
        assert!(pick_team(&teams, Some("zz")).is_err());
        assert_eq!(pick_team(&teams[..1], None).unwrap().slug, "a");
        assert!(pick_team(&[], None).is_err());
    }

    #[test]
    fn the_project_is_the_one_named_or_the_one_of_the_origin_remote() {
        let projects = [project("web", "iii-hq/web"), project("api", "iii-hq/api")];
        assert_eq!(
            pick_project(&projects, Some("api"), None).unwrap().name,
            "api"
        );
        for remote in [
            "git@github.com:III-HQ/web.git",
            "https://github.com/iii-hq/web",
            "https://x-access-token:t@github.com/iii-hq/web.git/",
            "ssh://git@github.com/iii-hq/web.git",
        ] {
            assert_eq!(
                pick_project(&projects, None, Some(remote)).unwrap().name,
                "web",
                "{remote}"
            );
        }
        let error =
            pick_project(&projects, None, Some("git@gitlab.com:iii-hq/web.git")).unwrap_err();
        assert!(error.message.contains("web, api"));
        assert!(pick_project(&projects, None, None).is_err());
        assert!(pick_project(&projects, Some("nope"), None).is_err());
    }

    #[test]
    fn the_environment_is_found_by_name_or_the_names_are_listed() {
        let envs = [Environment {
            id: "1".into(),
            name: "production".into(),
            production: true,
            branch: "main".into(),
        }];
        assert_eq!(pick_environment(&envs, "production").unwrap().id, "1");
        assert!(
            pick_environment(&envs, "staging")
                .unwrap_err()
                .message
                .contains("production")
        );
    }

    fn write(dir: &Path, name: &str, text: &str) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const PUBLISHED: &str =
        "containers:\n  api:\n    worker: package://@acme/api\n    version: 1.0.0\n";

    #[test]
    fn built_files_or_an_explicit_file_are_sent_and_nothing_else_is() {
        let dir = tempfile::tempdir().unwrap();
        // The project's own compose and lock are not sent without -f: the deployment is a commit.
        write(dir.path(), "worker-compose.yaml", PUBLISHED);
        write(dir.path(), "worker-compose.lock", "default-lock");
        assert!(read_files(dir.path(), None).unwrap().is_none());

        let header = BuiltFrom::of(dir.path(), Path::new("worker-compose.yaml"))
            .unwrap()
            .header();
        write(
            dir.path(),
            ".iii/cloud/worker-compose.yaml",
            &format!("{header}{PUBLISHED}"),
        );
        // One of the two built files is not enough.
        assert!(read_files(dir.path(), None).unwrap().is_none());
        write(
            dir.path(),
            ".iii/cloud/worker-compose.lock",
            "published-lock",
        );
        assert_eq!(
            read_files(dir.path(), None).unwrap().unwrap().lock,
            "published-lock"
        );

        write(dir.path(), "other.yaml", PUBLISHED);
        write(dir.path(), "other.lock", "other-lock");
        assert_eq!(
            read_files(dir.path(), Some(Path::new("other.yaml")))
                .unwrap()
                .unwrap()
                .lock,
            "other-lock"
        );
    }

    #[test]
    fn built_files_take_only_the_commit_they_were_built_from() {
        let built = "0123456789abcdef0123456789abcdef01234567".to_string();
        // No --commit: the recorded one. A prefix or the whole of it: fine.
        for given in [None, Some("0123456"), Some(built.as_str())] {
            assert_eq!(
                pick_commit(Some(built.clone()), given.map(String::from)).unwrap(),
                Some(built.clone())
            );
        }
        let error = pick_commit(Some(built.clone()), Some("fedcba9".into())).unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("--commit fedcba9")
                && error.message.contains("iii build --publish")
                && error.message.contains("drop --commit"),
            "{}",
            error.message
        );
        // Files with no recorded commit take the one given, and a commit alone is a commit.
        assert_eq!(
            pick_commit(None, Some("abc1234".into())).unwrap(),
            Some("abc1234".into())
        );
        assert_eq!(pick_commit(None, None).unwrap(), None);
    }

    #[test]
    fn a_missing_file_or_lock_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_files(dir.path(), Some(Path::new("worker-compose.yaml")))
            .err()
            .unwrap();
        assert!(error.message.contains("worker-compose.yaml") && error.code == 2);
        write(dir.path(), "worker-compose.yaml", PUBLISHED);
        assert!(
            read_files(dir.path(), Some(Path::new("worker-compose.yaml")))
                .err()
                .unwrap()
                .message
                .contains("iii compose build")
        );
    }

    #[test]
    fn a_path_container_is_refused_before_anything_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "worker-compose.yaml",
            "containers:\n  api:\n    worker: package://@acme/api\n  mine:\n    worker: path://./mine\n",
        );
        write(dir.path(), "worker-compose.lock", "lock");
        let error = read_files(dir.path(), Some(Path::new("worker-compose.yaml")))
            .err()
            .unwrap();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("iii build --publish"));
    }

    #[test]
    fn exit_codes_follow_the_iii_cloud_table() {
        let exit = |d: Value| conclude(&Out::plain(), &d, 7, "https://x/d/7", false);
        assert_eq!(exit(json!({"status": "ready"})), 0);
        assert_eq!(exit(json!({"status": "queued"})), 0);
        assert_eq!(exit(json!({"status": "in_progress"})), 0);
        assert_eq!(exit(json!({"status": "failed"})), 1);
        assert_eq!(exit(json!({"status": "canceled"})), 1);
        assert_eq!(exit(json!({"status": "replaced"})), 1);
        assert_eq!(exit(json!({"status": "needs_action"})), 3);
        assert!(settled(&json!({"status": "replaced"})));
        assert!(!settled(&json!({"status": "queued"})));
    }

    #[test]
    fn the_body_is_the_commit_and_or_the_files_and_approvals_only_when_asked() {
        // The head of the environment's branch: an empty body.
        assert_eq!(request_body(None, None, false), json!({}));
        assert_eq!(
            request_body(None, Some("abc1234".into()), false),
            json!({"commit": "abc1234"})
        );
        let files = Files {
            compose: "c".into(),
            lock: "l".into(),
            built_at: None,
        };
        assert_eq!(
            request_body(Some(&files), None, true),
            json!({"files": {"compose": "c", "lock": "l"}, "confirm_resources": true, "confirm_overrides": true})
        );
        assert_eq!(
            request_body(Some(&files), Some("abc".into()), false)["commit"],
            "abc"
        );
    }

    #[test]
    fn timeout_and_commit_read_like_the_iii_cloud_cli() {
        for (text, secs) in [("90s", 90), ("30m", 1800), ("1h30m", 5400), ("600", 600)] {
            assert_eq!(duration(text), Ok(Duration::from_secs(secs)), "{text}");
        }
        for text in ["", "0s", "1d", "5s1m", "169h"] {
            assert!(duration(text).is_err(), "{text}");
        }
        assert_eq!(show_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(commit(" F0C2B9A "), Ok("f0c2b9a".to_string()));
        assert!(commit("f0c2b9").is_err() && commit("xyz1234").is_err());
    }

    #[test]
    fn the_result_json_has_the_url_the_deployment_and_timed_out_only_on_a_timeout() {
        let d = json!({"id": "d1", "status": "in_progress"});
        assert_eq!(
            result_json("https://x/d/7", &d, false),
            json!({"url": "https://x/d/7", "deployment": d})
        );
        assert_eq!(
            result_json("https://x/d/7", &d, true),
            json!({"url": "https://x/d/7", "deployment": d, "timed_out": true})
        );
    }

    #[test]
    fn a_stage_event_is_one_line_and_other_events_none() {
        let out = Out::plain();
        let mut shown = HashMap::new();
        let stage = json!({"name": "resources", "status": "running", "detail": "2/4"});
        assert_eq!(
            stage_line(&out, &mut shown, &stage).unwrap(),
            "  Resources: running (2/4)"
        );
        // Shown once, and never again behind a status that got further.
        assert!(stage_line(&out, &mut shown, &stage).is_none());
        assert!(
            stage_line(
                &out,
                &mut shown,
                &json!({"name": "resources", "status": "pending"})
            )
            .is_none()
        );
        assert!(stage_line(&out, &mut shown, &Value::Null).is_none());
    }

    fn key(env: &str) -> KeyInfo {
        KeyInfo::read(&json!({
            "key": {"key_id": "k1", "name": "ci", "permissions": ["deploy"], "expires_at": null},
            "team": {"id": "t1", "name": "Acme", "slug": "acme"},
            "project": {"id": "p1", "name": "web", "endpoint_slug": "web-x1"},
            "environment": {"id": "e1", "name": env, "production": false, "branch": "main"}
        }))
        .unwrap()
    }

    fn args(env: Option<&str>) -> DeployArgs {
        DeployArgs {
            cloud: CloudUrlArgs {
                cloud_url: "https://x".into(),
            },
            env: env.map(String::from),
            project: None,
            team: None,
            commit: None,
            file: None,
            wait: false,
            timeout: Duration::from_secs(1800),
            confirm: false,
            json: false,
        }
    }

    #[test]
    fn the_command_line_takes_timeout_only_with_wait_and_json() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            deploy: DeployArgs,
        }
        let parse =
            |a: &[&str]| Cli::try_parse_from(std::iter::once("deploy").chain(a.iter().copied()));
        let ok = parse(&[
            "--commit",
            "ABC1234",
            "--wait",
            "--timeout",
            "90s",
            "--json",
        ])
        .unwrap();
        assert_eq!(ok.deploy.commit.as_deref(), Some("abc1234"));
        assert_eq!(ok.deploy.timeout, Duration::from_secs(90));
        assert!(ok.deploy.json);
        assert_eq!(
            parse(&[]).unwrap().deploy.timeout,
            Duration::from_secs(1800)
        );
        for bad in [
            &["--timeout", "10m"][..],
            &["--commit", "xyz"],
            &["--wait", "--timeout", "0s"],
        ] {
            assert_eq!(parse(bad).err().unwrap().exit_code(), 2, "{bad:?}");
        }
        // --commit and -f together: the commit must match the built files, checked at run time.
        assert!(parse(&["--commit", "abc1234", "-f", "x.yaml"]).is_ok());
    }

    #[test]
    fn a_key_without_deploy_is_refused_before_anything_is_created() {
        let mut reader = key("staging");
        reader.key.permissions = vec!["read".into()];
        let error = key_target(&args(None), reader).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("`deploy`") && error.message.contains("it has read"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_api_key_names_its_environment_and_a_different_flag_is_a_usage_error() {
        let target = key_target(&args(None), key("staging")).unwrap();
        assert_eq!(
            (
                target.team_id.as_str(),
                target.project_slug.as_str(),
                target.environment_id.as_str()
            ),
            ("t1", "web-x1", "e1")
        );
        // The same environment, by name or id, is fine.
        assert!(key_target(&args(Some("staging")), key("staging")).is_ok());
        assert!(key_target(&args(Some("e1")), key("staging")).is_ok());
        let mut other = args(Some("production"));
        let error = key_target(&other, key("staging")).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("environment `staging`"),
            "{}",
            error.message
        );
        other.env = None;
        other.team = Some("other".into());
        assert!(key_target(&other, key("staging")).is_err());
        other.team = Some("acme".into());
        other.project = Some("nope".into());
        assert!(key_target(&other, key("staging")).is_err());
    }

    #[test]
    fn wait_with_a_key_that_cannot_read_is_refused_before_anything_is_created() {
        let mut wait = args(None);
        wait.wait = true;
        let error = key_target(&wait, key("staging")).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("`read`"), "{}", error.message);
        let mut reader = key("staging");
        reader.key.permissions.push("read".into());
        assert!(key_target(&wait, reader).is_ok());
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=a@b.c", "-c", "user.name=a"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn built_files_are_refused_when_their_source_or_the_commit_moved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "worker-compose.yaml", PUBLISHED);
        write(root, "worker-compose.lock", "lock");
        git_in(root, &["init", "-q"]);
        git_in(root, &["add", "."]);
        git_in(root, &["commit", "-qm", "one"]);
        let built = BuiltFrom::of(root, Path::new("worker-compose.yaml")).unwrap();
        assert!(built.commit.is_some());
        let header = built.header();
        write(
            root,
            ".iii/cloud/worker-compose.yaml",
            &format!("{header}{PUBLISHED}"),
        );
        write(root, ".iii/cloud/worker-compose.lock", "cloud-lock");
        assert_eq!(BuiltFrom::parse(&header), Some(built));

        // Fresh: sent, with the recorded commit.
        let files = read_files(root, None).unwrap().unwrap();
        assert_eq!(files.lock, "cloud-lock");
        assert!(files.built_at.is_some());

        // The source compose changed.
        write(
            root,
            "worker-compose.yaml",
            &format!("{PUBLISHED}# edited\n"),
        );
        let error = read_files(root, None).err().unwrap();
        assert!(error.message.contains("changed") && error.message.contains("iii build --publish"));
        write(root, "worker-compose.yaml", PUBLISHED);
        assert!(read_files(root, None).is_ok());

        // The source lock changed.
        write(root, "worker-compose.lock", "other lock");
        assert!(read_files(root, None).is_err());
        write(root, "worker-compose.lock", "lock");

        // HEAD moved: the message names both commits.
        git_in(root, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let error = read_files(root, None).err().unwrap();
        assert!(
            error.message.contains("built from ") && error.message.contains(", now at "),
            "{}",
            error.message
        );

        // An explicit -f of the project's own compose is not checked; of the built one, it is.
        assert!(read_files(root, Some(Path::new("worker-compose.yaml"))).is_ok());
        assert!(read_files(root, Some(Path::new(".iii/cloud/worker-compose.yaml"))).is_err());
        // ... from another directory too: the project is the one that holds `.iii/cloud/`.
        let parent = root.parent().unwrap();
        let from_parent = root.file_name().unwrap();
        assert!(
            read_files(
                parent,
                Some(&Path::new(from_parent).join(".iii/cloud/worker-compose.yaml"))
            )
            .err()
            .unwrap()
            .message
            .contains("built from ")
        );

        // Files with no header are not ours.
        write(root, ".iii/cloud/worker-compose.yaml", PUBLISHED);
        assert!(
            read_files(root, None)
                .err()
                .unwrap()
                .message
                .contains("iii build --publish")
        );
    }

    /// The real client against an in-process engine that registers fake `cloud::*` functions.
    /// The engine serves its workers at `/`, iii cloud under `/_iii/ws` (channels at
    /// `/_iii/ws/ws/channels/..`): a small proxy drops the prefix.
    mod against_a_fake_cloud {
        use super::super::*;
        use super::{PUBLISHED, args};
        use crate::cli::cloud::out::Out;
        use crate::cli::cloud::session::{Session, Source};
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncReadExt;

        async fn proxy(engine_port: u16) -> u16 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut first = vec![0; 8192];
                        let n = client.read(&mut first).await.unwrap();
                        let head = String::from_utf8_lossy(&first[..n]).replacen(
                            "GET /_iii/ws",
                            "GET ",
                            1,
                        );
                        let head = head.replacen("GET  ", "GET / ", 1);
                        let mut engine = tokio::net::TcpStream::connect(("127.0.0.1", engine_port))
                            .await
                            .unwrap();
                        tokio::io::AsyncWriteExt::write_all(&mut engine, head.as_bytes())
                            .await
                            .unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut engine).await;
                    });
                }
            });
            port
        }

        struct Fake {
            cloud: Cloud,
            created: Arc<Mutex<Vec<Value>>>,
            called: Arc<Mutex<Vec<String>>>,
            _alive: Vec<Box<dyn std::any::Any>>,
        }

        /// What the fake cloud does.
        #[derive(Clone, Copy)]
        struct Behavior {
            /// The event stream opens and says nothing; `get` then answers `in_progress` once
            /// before the final status.
            quiet: bool,
            /// `get` never leaves `in_progress`.
            stuck: bool,
            /// Where the deployment ends.
            status: &'static str,
            /// `keys.current` answers 401 with this message.
            revoked: bool,
        }

        const NORMAL: Behavior = Behavior {
            quiet: false,
            stuck: false,
            status: "ready",
            revoked: false,
        };

        async fn fake(dir: &Path, source: Source, behavior: Behavior) -> Fake {
            let Behavior {
                quiet,
                stuck,
                status: final_status,
                revoked,
            } = behavior;
            let engine_port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let engine = iii::EngineBuilder::new()
                .add_worker(
                    "configuration",
                    Some(json!({"adapter":{"name":"fs","config":{"directory":dir}}})),
                )
                .add_worker(
                    "iii-worker-manager",
                    Some(json!({"host":"127.0.0.1","port":engine_port})),
                )
                .build()
                .await
                .unwrap();
            for worker in engine.running() {
                worker
                    .worker
                    .start_background_tasks(
                        worker.shutdown_tx.subscribe(),
                        worker.shutdown_tx.clone(),
                    )
                    .await
                    .unwrap();
            }

            let fake = iii_sdk::register_worker(
                &format!("ws://127.0.0.1:{engine_port}"),
                iii_sdk::InitOptions {
                    identity: iii_sdk::WorkerIdentityMode::Explicit,
                    ..Default::default()
                },
            );
            let created = Arc::new(Mutex::new(Vec::<Value>::new()));
            let called = Arc::new(Mutex::new(Vec::<String>::new()));
            let mut alive: Vec<Box<dyn std::any::Any>> = vec![Box::new(engine)];
            let mut answer = |id: &'static str, value: Value| {
                let called = called.clone();
                alive.push(Box::new(fake.register_function(
                    id,
                    iii_sdk::RegisterFunction::new_async(move |_: Value| {
                        let (value, called) = (value.clone(), called.clone());
                        async move {
                            called.lock().unwrap().push(id.to_string());
                            Ok::<_, iii_sdk::Error>(value)
                        }
                    }),
                )));
            };
            answer(
                "cloud::identity::me",
                json!({"user": {"email": "a@b.c"}, "teams": [{"id": "t1", "slug": "acme", "name": "Acme", "role": "owner"}]}),
            );
            answer(
                "cloud::projects::list",
                json!({"projects": [{"id": "p1", "name": "web", "endpoint_slug": "web-x1", "repository": {"full_name": "acme/web"}}]}),
            );
            answer(
                "cloud::environments::list",
                json!({"environments": [{"id": "e1", "name": "staging"}]}),
            );
            if revoked {
                alive.push(Box::new(fake.register_function(
                    "cloud::keys::current",
                    iii_sdk::RegisterFunction::new_async(move |_: Value| async move {
                        Err::<Value, _>(iii_sdk::Error::Remote {
                            code: "UNAUTHENTICATED".into(),
                            message: "This API key was revoked.".into(),
                            stacktrace: Some(r#"{"status":401,"body":{}}"#.into()),
                        })
                    }),
                )));
            } else {
                answer(
                    "cloud::keys::current",
                    json!({"key": {"key_id": "k1", "name": "ci", "permissions": ["deploy", "read"], "expires_at": null}, "team": {"id": "t1", "name": "Acme", "slug": "acme"}, "project": {"id": "p1", "name": "web", "endpoint_slug": "web-x1"}, "environment": {"id": "e1", "name": "staging", "production": false, "branch": "main"}}),
                );
            }
            let gets = Arc::new(Mutex::new(0));
            let (get_called, seen_gets) = (called.clone(), gets.clone());
            alive.push(Box::new(fake.register_function(
                "cloud::deployments::get",
                iii_sdk::RegisterFunction::new_async(move |_: Value| {
                    let (called, gets) = (get_called.clone(), seen_gets.clone());
                    async move {
                        called
                            .lock()
                            .unwrap()
                            .push("cloud::deployments::get".into());
                        let mut n = gets.lock().unwrap();
                        *n += 1;
                        let status = if stuck || (quiet && *n == 1) {
                            "in_progress"
                        } else {
                            final_status
                        };
                        Ok::<_, iii_sdk::Error>(json!({"status": status, "error": null}))
                    }
                }),
            )));
            let seen = created.clone();
            alive.push(Box::new(fake.register_function(
                "cloud::deployments::create",
                iii_sdk::RegisterFunction::new_async(move |input: Value| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(input);
                        Ok::<_, iii_sdk::Error>(json!({"id": "d1", "number": 7}))
                    }
                }),
            )));
            let writer = fake.clone();
            alive.push(Box::new(fake.register_function(
                "cloud::deployments::events",
                iii_sdk::RegisterFunction::new_async(move |_: Value| {
                    let writer = writer.clone();
                    async move {
                        let pipe = writer.pipe().await?;
                        tokio::spawn(async move {
                            if quiet {
                                // Open and silent, longer than the test lasts.
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                let _ = pipe.output.close().await;
                                return;
                            }
                            for (id, data) in [
                                ("1", json!({"type": "stage", "stage": {"name": "build", "status": "running", "detail": null}})),
                                ("2", json!({"type": "stage", "stage": {"name": "build", "status": "passed", "detail": null}})),
                                ("3", json!({"type": "status", "status": "ready"})),
                            ] {
                                let _ = pipe.output.send(&json!({"event": data["type"], "id": id, "data": data})).await;
                            }
                            let _ = pipe.output.close().await;
                        });
                        Ok::<_, iii_sdk::Error>(json!({"events": pipe.input}))
                    }
                }),
            )));
            alive.push(Box::new(fake));
            tokio::time::sleep(Duration::from_millis(300)).await;

            let port = proxy(engine_port).await;
            let cloud = Cloud::connect_with(format!("http://127.0.0.1:{port}"), source, "a-key")
                .await
                .unwrap();
            called.lock().unwrap().clear();
            Fake {
                cloud,
                created,
                called,
                _alive: alive,
            }
        }

        fn files() -> Files {
            Files {
                compose: PUBLISHED.into(),
                lock: "lock".into(),
                built_at: None,
            }
        }

        fn saved() -> Source {
            Source::Saved(Session {
                token: "iiia_x".into(),
                expires_at: None,
                email: None,
            })
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_deploy_by_files_follows_the_events_to_the_exit_code() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(dir.path(), saved(), NORMAL).await;
            let mut args = args(Some("staging"));
            args.wait = true;
            args.confirm = true;
            let code = execute(
                &fake.cloud,
                &Out::plain(),
                &args,
                Some(files()),
                Some("abc1234".into()),
                Some("git@github.com:acme/web.git"),
                PACE,
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let sent = fake.created.lock().unwrap();
            assert_eq!(sent[0]["team_id"], "t1");
            assert_eq!(sent[0]["environment_id"], "e1");
            assert!(sent[0]["idempotency_key"].as_str().unwrap().len() >= 32);
            assert_eq!(sent[0]["body"]["files"]["lock"], "lock");
            assert_eq!(sent[0]["body"]["commit"], "abc1234");
            assert_eq!(sent[0]["body"]["confirm_resources"], true);
            assert_eq!(sent[0]["body"]["confirm_overrides"], true);
            assert!(
                !fake
                    .called
                    .lock()
                    .unwrap()
                    .contains(&"cloud::keys::current".into())
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_api_key_asks_its_environment_and_calls_nothing_it_may_not() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(dir.path(), Source::Env, NORMAL).await;
            // No --env, --project or --team, and no git remote.
            let code = execute(
                &fake.cloud,
                &Out::plain(),
                &args(None),
                Some(files()),
                Some("abc1234".into()),
                None,
                PACE,
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            assert_eq!(fake.created.lock().unwrap()[0]["environment_id"], "e1");
            assert_eq!(
                *fake.called.lock().unwrap(),
                ["cloud::keys::current"],
                "only keys::current before create"
            );
            // A different --env is refused before create.
            let before = fake.created.lock().unwrap().len();
            let error = execute(
                &fake.cloud,
                &Out::plain(),
                &args(Some("production")),
                Some(files()),
                None,
                None,
                PACE,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, 2);
            assert_eq!(fake.created.lock().unwrap().len(), before);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_silent_stream_falls_back_to_polling_the_status() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(
                dir.path(),
                saved(),
                Behavior {
                    quiet: true,
                    ..NORMAL
                },
            )
            .await;
            let mut args = args(Some("staging"));
            args.wait = true;
            let pace = Pace {
                idle: Duration::from_millis(300),
                poll: Duration::from_millis(50),
            };
            let code = tokio::time::timeout(
                Duration::from_secs(20),
                execute(
                    &fake.cloud,
                    &Out::plain(),
                    &args,
                    Some(files()),
                    Some("abc1234".into()),
                    Some("git@github.com:acme/web.git"),
                    pace,
                ),
            )
            .await
            .expect("polling ends the wait")
            .unwrap();
            assert_eq!(code, 0);
            let gets = fake
                .called
                .lock()
                .unwrap()
                .iter()
                .filter(|c| *c == "cloud::deployments::get")
                .count();
            assert!(gets >= 2, "{gets}");
        }

        async fn wait_for(
            fake: &Fake,
            mut args: DeployArgs,
            files: Option<Files>,
            commit: Option<&str>,
        ) -> Result<i32, CliError> {
            args.wait = true;
            execute(
                &fake.cloud,
                &Out::plain(),
                &args,
                files,
                commit.map(String::from),
                Some("git@github.com:acme/web.git"),
                Pace {
                    idle: Duration::from_millis(300),
                    poll: Duration::from_millis(50),
                },
            )
            .await
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_commit_deployment_sends_the_commit_or_an_empty_body() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(dir.path(), Source::Env, NORMAL).await;
            assert_eq!(
                wait_for(&fake, args(None), None, Some("abc1234"))
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(wait_for(&fake, args(None), None, None).await.unwrap(), 0);
            let sent = fake.created.lock().unwrap();
            assert_eq!(sent[0]["body"], json!({"commit": "abc1234"}));
            assert_eq!(sent[1]["body"], json!({}));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_deployment_that_outlasts_the_timeout_exits_4() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(
                dir.path(),
                saved(),
                Behavior {
                    quiet: true,
                    stuck: true,
                    ..NORMAL
                },
            )
            .await;
            let mut args = args(Some("staging"));
            args.timeout = Duration::from_millis(600);
            let code =
                tokio::time::timeout(Duration::from_secs(20), wait_for(&fake, args, None, None))
                    .await
                    .expect("the timeout ends the wait")
                    .unwrap();
            assert_eq!(code, 4);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_replaced_deployment_exits_1() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(
                dir.path(),
                saved(),
                Behavior {
                    status: "replaced",
                    ..NORMAL
                },
            )
            .await;
            let code = wait_for(&fake, args(Some("staging")), None, None)
                .await
                .unwrap();
            assert_eq!(code, 1);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_revoked_key_exits_2_with_the_message_of_iii_cloud() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(
                dir.path(),
                Source::Env,
                Behavior {
                    revoked: true,
                    ..NORMAL
                },
            )
            .await;
            let error = wait_for(&fake, args(None), None, None).await.unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (2, "This API key was revoked.")
            );
            assert!(fake.created.lock().unwrap().is_empty());
        }
    }
}
