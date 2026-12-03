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

    /// Deploy this commit of the project's repository instead of sending files.
    #[arg(long, value_name = "SHA", conflicts_with = "file")]
    pub commit: Option<String>,

    /// The compose file to send, with its lock beside it. Default: `.iii/cloud/` when it holds
    /// both published files, else `worker-compose.yaml`.
    #[arg(short = 'f', long = "file", value_name = "COMPOSE")]
    pub file: Option<PathBuf>,

    /// Wait for the deployment to end, printing each stage change.
    #[arg(long)]
    pub wait: bool,

    /// Approve a plan that creates resources or overrides settings changed in the console.
    #[arg(long)]
    pub confirm: bool,
}

#[derive(Debug, Deserialize)]
struct Team {
    id: String,
    slug: String,
}

#[derive(Debug, Deserialize)]
struct Project {
    id: String,
    name: String,
    endpoint_slug: String,
    /// Not in the answer of `keys.current`.
    #[serde(default)]
    repository: Option<Repository>,
}

#[derive(Debug, Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Debug, Deserialize)]
struct Environment {
    id: String,
    name: String,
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

/// An explicit `-f` wins; else the files `iii build --publish` wrote when both exist; else
/// `worker-compose.yaml`. The lock sits beside its compose file. Files `iii build --publish` wrote
/// must still be fresh.
fn read_files(dir: &Path, file: Option<&Path>) -> Result<Files, CliError> {
    let published = dir.join(".iii/cloud/worker-compose.yaml");
    let use_published =
        file.is_none() && published.is_file() && published.with_extension("lock").is_file();
    let compose = match file {
        Some(f) => dir.join(f),
        None if use_published => published,
        None => dir.join("worker-compose.yaml"),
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
    Ok(files)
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

/// The exit code a deployment's status ends the command with; `None` while it goes on.
fn exit_for(status: &str) -> Option<i32> {
    match status {
        "ready" => Some(0),
        "failed" | "canceled" | "replaced" => Some(1),
        "needs_action" => Some(3),
        _ => None,
    }
}

fn request_body(files: Option<&Files>, commit: Option<String>, confirm: bool) -> Value {
    let mut body = json!({ "confirm_resources": confirm, "confirm_overrides": confirm });
    if let Some(files) = files {
        body["files"] = json!({ "compose": files.compose, "lock": files.lock });
    }
    if let Some(commit) = commit {
        body["commit"] = json!(commit);
    }
    body
}

pub async fn run(args: &DeployArgs) -> Result<i32, CliError> {
    // Read and refuse before the first call to iii cloud.
    let cwd = std::env::current_dir().map_err(|e| CliError::failed(e.to_string()))?;
    let files = match args.commit {
        Some(_) => None,
        None => Some(read_files(&cwd, args.file.as_deref())?),
    };
    // iii cloud takes files only with the full commit they come from: the deployment shows it, and the
    // static site uploaded for that commit is found by it.
    let recorded = files.as_ref().and_then(|f| f.built_at.clone());
    let commit = match (args.commit.clone(), recorded) {
        (Some(commit), _) | (None, Some(commit)) => commit,
        (None, None) => git(&cwd, &["rev-parse", "HEAD"]).ok_or_else(|| {
            CliError::usage(
                "iii cloud deploy sends your files with the commit they come from: run it inside \
                 your project's git checkout, or deploy a pushed commit with --commit <sha>",
            )
        })?,
    };

    let remote = git(&cwd, &["remote", "get-url", "origin"]);
    let cloud = Cloud::connect(&args.cloud.cloud_url).await?;
    execute(&cloud, args, files, Some(commit), remote.as_deref(), PACE).await
}

/// Where a deployment goes, and the names its console URL is made of.
struct Target {
    team_id: String,
    team_slug: String,
    project_slug: String,
    environment_id: String,
    environment_name: String,
}

#[derive(Debug, Deserialize)]
struct KeyInfo {
    team: Team,
    project: Project,
    environment: Environment,
    #[serde(default)]
    permissions: Vec<String>,
}

/// An API key is for one environment: `--team/--project/--env`, when given, must name it.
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
    // Following a deployment reads it: a key with `deploy` alone can start one, not watch it.
    if args.wait && !key.permissions.iter().any(|p| p == "read") {
        return Err(CliError::usage(
            "--wait follows the deployment, which needs the API key's read permission: give the key \
             deploy and read, or deploy without --wait",
        ));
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
        let key = serde_json::from_value(key)
            .map_err(|_| CliError::failed("iii cloud sent an unexpected `keys::current` answer"))?;
        return key_target(args, key);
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
    let number = created["number"].as_u64().unwrap_or_default();
    let url = format!(
        "{}/{}/{}/{}/deployments/{number}",
        cloud.url, target.team_slug, target.project_slug, target.environment_name
    );
    println!("Deployment #{number} of {}: {url}", target.environment_name);
    if !args.wait {
        return Ok(0);
    }

    let ids = (
        target.team_id.as_str(),
        target.environment_id.as_str(),
        created["id"].as_str().unwrap_or_default(),
    );
    let (code, blocked) = follow(cloud, ids, pace).await?;
    if code == 3 {
        // Blocking plan issues need a change to the files; only resources waiting for approval
        // take --confirm.
        eprintln!(
            "The deployment needs your action: review it at {url}{}.",
            if args.confirm || blocked {
                ""
            } else {
                ", or run again with --confirm"
            }
        );
    }
    Ok(code)
}

/// Prints one line per stage change until the deployment ends: its exit code, and whether it ended
/// on an error (for one that needs action: blocking plan issues). With no event for `pace.idle` the
/// stream is given up and the status is polled every `pace.poll`.
async fn follow(
    cloud: &Cloud,
    (team, environment, deployment): (&str, &str, &str),
    pace: Pace,
) -> Result<(i32, bool), CliError> {
    let ids =
        json!({ "team_id": team, "environment_id": environment, "deployment_id": deployment });
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut last_id: Option<String> = None;
    let mut polling = false;
    let mut last_status = String::new();
    loop {
        let mut input = ids.clone();
        if let Some(id) = &last_id {
            input["last_event_id"] = json!(id);
        }
        // A stream that cannot be opened or breaks is not the end: the status below decides.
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
                if let Some((key, line)) = stage_line(&message["data"])
                    && seen.insert(key, line.clone()).as_deref() != Some(line.as_str())
                {
                    println!("{line}");
                }
                if message["data"]["type"] == "status"
                    && message["data"]["status"]
                        .as_str()
                        .and_then(exit_for)
                        .is_some()
                {
                    break;
                }
            }
            channel.cancel().await;
        }
        let deployment = cloud.call_retrying("deployments::get", ids.clone()).await?;
        let status = deployment["status"].as_str().unwrap_or_default();
        if let Some(code) = exit_for(status) {
            let error = deployment["error"].as_object();
            if let Some(error) = error {
                eprintln!(
                    "{} at {}: {} {}",
                    if code == 3 {
                        "Needs your action"
                    } else {
                        "Failed"
                    },
                    error["stage"].as_str().unwrap_or("?"),
                    error["hint"].as_str().unwrap_or_default(),
                    error["action"].as_str().unwrap_or_default()
                );
            }
            println!("Deployment {status}.");
            return Ok((code, error.is_some()));
        }
        if polling && status != last_status {
            println!("Deployment {status}...");
            last_status = status.to_string();
        }
        tokio::time::sleep(if polling {
            pace.poll
        } else {
            Duration::from_secs(2)
        })
        .await;
    }
}

/// `(stage name, "stage: status (detail)")` of a stage event.
fn stage_line(data: &Value) -> Option<(String, String)> {
    if data["type"] != "stage" {
        return None;
    }
    let stage = &data["stage"];
    let name = stage["name"].as_str()?;
    let detail = stage["detail"]
        .as_str()
        .map_or(String::new(), |d| format!(" ({d})"));
    Some((
        name.to_string(),
        format!("{name}: {}{detail}", stage["status"].as_str()?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn team(slug: &str) -> Team {
        Team {
            id: format!("id-{slug}"),
            slug: slug.into(),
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
    fn published_files_win_over_the_default_and_an_explicit_file_wins_over_both() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "worker-compose.yaml", PUBLISHED);
        write(dir.path(), "worker-compose.lock", "default-lock");
        assert_eq!(read_files(dir.path(), None).unwrap().lock, "default-lock");

        let header = BuiltFrom::of(dir.path(), Path::new("worker-compose.yaml"))
            .unwrap()
            .header();
        write(
            dir.path(),
            ".iii/cloud/worker-compose.yaml",
            &format!("{header}{PUBLISHED}"),
        );
        // One of the two published files is not enough.
        assert_eq!(read_files(dir.path(), None).unwrap().lock, "default-lock");
        write(
            dir.path(),
            ".iii/cloud/worker-compose.lock",
            "published-lock",
        );
        assert_eq!(read_files(dir.path(), None).unwrap().lock, "published-lock");

        write(dir.path(), "other.yaml", PUBLISHED);
        write(dir.path(), "other.lock", "other-lock");
        assert_eq!(
            read_files(dir.path(), Some(Path::new("other.yaml")))
                .unwrap()
                .lock,
            "other-lock"
        );
    }

    #[test]
    fn a_missing_file_or_lock_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_files(dir.path(), None).err().unwrap();
        assert!(error.message.contains("worker-compose.yaml") && error.code == 2);
        write(dir.path(), "worker-compose.yaml", PUBLISHED);
        assert!(
            read_files(dir.path(), None)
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
        let error = read_files(dir.path(), None).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("iii build --publish"));
    }

    #[test]
    fn exit_codes_follow_the_contract() {
        assert_eq!(exit_for("ready"), Some(0));
        assert_eq!(exit_for("failed"), Some(1));
        assert_eq!(exit_for("canceled"), Some(1));
        assert_eq!(exit_for("needs_action"), Some(3));
        assert_eq!(exit_for("queued"), None);
        assert_eq!(exit_for("in_progress"), None);
    }

    #[test]
    fn the_body_is_a_commit_or_files_with_an_optional_label() {
        assert_eq!(
            request_body(None, Some("abc1234".into()), false),
            json!({"commit": "abc1234", "confirm_resources": false, "confirm_overrides": false})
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
    fn a_stage_event_is_one_line_and_other_events_none() {
        let data = json!({"type": "stage", "stage": {"name": "resources", "status": "running", "detail": "2/4"}});
        assert_eq!(stage_line(&data).unwrap().1, "resources: running (2/4)");
        assert!(stage_line(&json!({"type": "log"})).is_none());
    }

    fn key(env: &str) -> KeyInfo {
        serde_json::from_value(json!({
            "team": {"id": "t1", "slug": "acme"},
            "project": {"id": "p1", "name": "web", "endpoint_slug": "web-x1"},
            "environment": {"id": "e1", "name": env},
            "permissions": ["deploy"]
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
            confirm: false,
        }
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
        assert!(
            error.message.contains("read permission"),
            "{}",
            error.message
        );
        let mut reader = key("staging");
        reader.permissions.push("read".into());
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
        let files = read_files(root, None).unwrap();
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

        /// `quiet`: the event stream opens and says nothing; `get` then answers `in_progress`
        /// once before `ready`.
        async fn fake(dir: &Path, source: Source, quiet: bool) -> Fake {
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
            answer(
                "cloud::keys::current",
                json!({"team": {"id": "t1", "slug": "acme"}, "project": {"id": "p1", "name": "web", "endpoint_slug": "web-x1"}, "environment": {"id": "e1", "name": "staging"}, "permissions": ["deploy", "read"]}),
            );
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
                        let status = if quiet && *n == 1 {
                            "in_progress"
                        } else {
                            "ready"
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
            let fake = fake(dir.path(), saved(), false).await;
            let mut args = args(Some("staging"));
            args.wait = true;
            args.confirm = true;
            let code = execute(
                &fake.cloud,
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
            let fake = fake(dir.path(), Source::Env, false).await;
            // No --env, --project or --team, and no git remote.
            let code = execute(
                &fake.cloud,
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
            let fake = fake(dir.path(), saved(), true).await;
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
    }
}
