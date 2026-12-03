// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud deploy`: `cloud::deployments::create` by commit or by compose files, and with
//! `--wait` the deployment's events until it ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use clap::Args;
use futures_util::StreamExt;
use iii_sdk::{InputStream, protocol::StreamChannelRef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CliError, Cloud, CloudUrlArgs};

#[derive(Args, Debug, Clone)]
pub struct DeployArgs {
    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// The environment to deploy, by name (`production`, `staging`...).
    #[arg(long, value_name = "NAME")]
    pub env: String,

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
    repository: Repository,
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
            projects
                .iter()
                .find(|p| p.repository.full_name.eq_ignore_ascii_case(r))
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
}

/// An explicit `-f` wins; else the files `iii build --publish` wrote when both exist; else
/// `worker-compose.yaml`. The lock sits beside its compose file.
fn read_files(dir: &Path, file: Option<&Path>) -> Result<Files, CliError> {
    let published = dir.join(".iii/cloud/worker-compose.yaml");
    let compose = match file {
        Some(f) => dir.join(f),
        None if published.is_file() && published.with_extension("lock").is_file() => published,
        None => dir.join("worker-compose.yaml"),
    };
    let lock = compose.with_extension("lock");
    let read = |path: &Path, fix: &str| {
        std::fs::read_to_string(path)
            .map_err(|e| CliError::usage(format!("cannot read {}: {e}. {fix}", path.display())))
    };
    let files = Files {
        compose: read(&compose, "Pass -f with your compose file.")?,
        lock: read(&lock, "Run `iii compose build` to write it.")?,
    };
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

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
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
    let commit = match &args.commit {
        Some(commit) => commit.clone(),
        None => git(&["rev-parse", "HEAD"]).ok_or_else(|| {
            CliError::usage(
                "iii cloud deploy sends your files with the commit they come from: run it inside \
                 your project's git checkout, or deploy a pushed commit with --commit <sha>",
            )
        })?,
    };

    let remote = git(&["remote", "get-url", "origin"]);
    let cloud = Cloud::connect(&args.cloud.cloud_url).await?;
    execute(&cloud, args, files, Some(commit), remote.as_deref()).await
}

/// The calls to iii cloud, once the local files and git facts are known.
async fn execute(
    cloud: &Cloud,
    args: &DeployArgs,
    files: Option<Files>,
    commit: Option<String>,
    remote: Option<&str>,
) -> Result<i32, CliError> {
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
    let environment = pick_environment(&environments, &args.env)?;

    let created = cloud
        .call(
            "deployments::create",
            json!({
                "team_id": team.id,
                "environment_id": environment.id,
                "idempotency_key": uuid::Uuid::new_v4().to_string(),
                "body": request_body(files.as_ref(), commit, args.confirm),
            }),
        )
        .await?;
    let number = created["number"].as_u64().unwrap_or_default();
    let url = format!(
        "{}/{}/{}/{}/deployments/{number}",
        cloud.url, team.slug, project.name, environment.name
    );
    println!("Deployment #{number} of {}: {url}", environment.name);
    if !args.wait {
        return Ok(0);
    }

    let ids = (
        team.id.as_str(),
        environment.id.as_str(),
        created["id"].as_str().unwrap_or_default(),
    );
    let code = follow(cloud, ids).await?;
    if code == 3 {
        eprintln!(
            "The deployment needs your action: review it at {url}, or run again with --confirm."
        );
    }
    Ok(code)
}

/// Prints one line per stage change until the deployment ends: its exit code.
async fn follow(
    cloud: &Cloud,
    (team, environment, deployment): (&str, &str, &str),
) -> Result<i32, CliError> {
    let ids =
        json!({ "team_id": team, "environment_id": environment, "deployment_id": deployment });
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut last_id: Option<String> = None;
    loop {
        let mut input = ids.clone();
        if let Some(id) = &last_id {
            input["last_event_id"] = json!(id);
        }
        // A stream that cannot be opened or breaks is not the end: the status below decides.
        if let Ok(answer) = cloud.call("deployments::events", input).await
            && let Ok(end) = serde_json::from_value::<StreamChannelRef>(answer["events"].clone())
            && let Ok(channel) = InputStream::from_ref(end, &cloud.iii)
        {
            let mut messages = channel.messages::<Value>();
            while let Some(Ok(message)) = messages.next().await {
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
        let deployment = cloud.call("deployments::get", ids.clone()).await?;
        let status = deployment["status"].as_str().unwrap_or_default();
        if let Some(code) = exit_for(status) {
            if let Some(error) = deployment["error"].as_object() {
                eprintln!(
                    "Failed at {}: {} {}",
                    error["stage"].as_str().unwrap_or("?"),
                    error["hint"].as_str().unwrap_or_default(),
                    error["action"].as_str().unwrap_or_default()
                );
            }
            println!("Deployment {status}.");
            return Ok(code);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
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
            repository: Repository {
                full_name: repo.into(),
            },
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

        write(dir.path(), ".iii/cloud/worker-compose.yaml", PUBLISHED);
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

    /// The real client against an in-process engine that registers fake `cloud::*` functions.
    /// The engine serves its workers at `/`, iii cloud under `/_iii/ws` (channels at
    /// `/_iii/ws/ws/channels/..`): a small proxy drops the prefix.
    mod against_a_fake_cloud {
        use super::super::*;
        use super::PUBLISHED;
        use crate::cli::cloud::session::Source;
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

        #[tokio::test(flavor = "multi_thread")]
        async fn a_deploy_by_files_follows_the_events_to_the_exit_code() {
            let dir = tempfile::tempdir().unwrap();
            let engine_port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let engine = iii::EngineBuilder::new()
                .add_worker(
                    "configuration",
                    Some(json!({"adapter":{"name":"fs","config":{"directory":dir.path()}}})),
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
            let answer = |id: &'static str, value: Value| {
                fake.register_function(
                    id,
                    iii_sdk::RegisterFunction::new_async(move |_: Value| {
                        let value = value.clone();
                        async move { Ok::<_, iii_sdk::Error>(value) }
                    }),
                )
            };
            let _functions = [
                answer(
                    "cloud::identity::me",
                    json!({"user": {"email": "a@b.c"}, "teams": [{"id": "t1", "slug": "acme", "name": "Acme", "role": "owner"}]}),
                ),
                answer(
                    "cloud::projects::list",
                    json!({"projects": [{"id": "p1", "name": "web", "repository": {"full_name": "acme/web"}}]}),
                ),
                answer(
                    "cloud::environments::list",
                    json!({"environments": [{"id": "e1", "name": "staging"}]}),
                ),
                answer(
                    "cloud::deployments::get",
                    json!({"status": "ready", "error": null}),
                ),
            ];
            let seen = created.clone();
            let _create = fake.register_function(
                "cloud::deployments::create",
                iii_sdk::RegisterFunction::new_async(move |input: Value| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(input);
                        Ok::<_, iii_sdk::Error>(json!({"id": "d1", "number": 7}))
                    }
                }),
            );
            let writer = fake.clone();
            let _events = fake.register_function(
                "cloud::deployments::events",
                iii_sdk::RegisterFunction::new_async(move |_: Value| {
                    let writer = writer.clone();
                    async move {
                        let pipe = writer.pipe().await?;
                        tokio::spawn(async move {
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
            );
            tokio::time::sleep(Duration::from_millis(300)).await;

            let port = proxy(engine_port).await;
            let cloud =
                Cloud::connect_with(format!("http://127.0.0.1:{port}"), Source::Env, "a-key")
                    .await
                    .unwrap();
            let args = DeployArgs {
                cloud: CloudUrlArgs {
                    cloud_url: cloud.url.clone(),
                },
                env: "staging".into(),
                project: None,
                team: None,
                commit: None,
                file: None,
                wait: true,
                confirm: true,
            };
            let files = Files {
                compose: PUBLISHED.into(),
                lock: "lock".into(),
            };
            let code = execute(
                &cloud,
                &args,
                Some(files),
                Some("abc1234".into()),
                Some("git@github.com:acme/web.git"),
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let sent = created.lock().unwrap();
            assert_eq!(sent[0]["team_id"], "t1");
            assert_eq!(sent[0]["environment_id"], "e1");
            assert!(sent[0]["idempotency_key"].as_str().unwrap().len() >= 32);
            assert_eq!(sent[0]["body"]["files"]["lock"], "lock");
            assert_eq!(sent[0]["body"]["commit"], "abc1234");
            assert_eq!(sent[0]["body"]["confirm_resources"], true);
        }
    }
}
