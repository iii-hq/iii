// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud deploy`: sends the code of the folder (`uploads.create`, the archive `pack` makes)
//! and creates a deployment of it (`cloud::deployments::create` with `upload`), or, with
//! `--commit`, a deployment of that commit of the project's GitHub repository; either with the CI
//! run that asks for it (`ci`). To an environment built by its CI (`deploy_trigger: prebuilt`),
//! only the compose file and lock `iii build --publish` wrote are sent ([`built_by_ci`]), and a
//! commit is refused; an iii cloud that doesn't say how the environment deploys gets the folder,
//! with a warning. With `--wait`, the deployment's events until it ends. The same
//! contract as `iii-cloud deploy` (iii-cloud's `crates/cli`). Where it goes ([`resolve`]) and how a
//! deployment is followed once created ([`started`]) are `iii cloud rollback`'s too.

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
use super::{BUSY, CliError, Cloud, CloudUrlArgs, ci, git, pack, session::Source};

#[derive(Args, Debug, Clone)]
pub struct DeployArgs {
    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// The environment to deploy, by name (`production`, `staging`...). With an API key, only for
    /// a key of several environments: a key of one names it.
    #[arg(long, value_name = "NAME")]
    pub env: Option<String>,

    /// The project, by name. Default: the project of this repository's `origin` remote.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,

    /// The team, by slug or id. Default: your only team.
    #[arg(long, value_name = "SLUG|ID")]
    pub team: Option<String>,

    /// The folder to send and deploy: its files but what .gitignore and .iiicloudignore leave out
    /// [default: the current folder]
    #[arg(long, value_name = "PATH", conflicts_with = "commit")]
    pub dir: Option<PathBuf>,

    /// Deploy this commit of the project's GitHub repository (7 to 40 hexadecimal characters, on
    /// the environment's branch) instead of sending a folder.
    #[arg(long, value_name = "SHA", value_parser = commit)]
    pub commit: Option<String>,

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

    /// Print the result as JSON on stdout (`url`, `deployment`, the code sent as `upload`, and
    /// `timed_out` on a timeout); the progress lines go to stderr.
    #[arg(long)]
    pub json: bool,
}

impl DeployArgs {
    /// Where the deployment goes, as the command line asks, and what an API key needs for it.
    fn ask(&self) -> Ask<'_> {
        let mut needs = vec![("deploy", "to start a deployment")];
        // Following a deployment reads it: a key with `deploy` alone can start one, not watch it.
        if self.wait {
            needs.push(("read", "to follow the deployment with --wait"));
        }
        Ask {
            env: self.env.as_deref(),
            project: self.project.as_deref(),
            team: self.team.as_deref(),
            action: "deploy",
            needs,
        }
    }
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
pub(super) fn duration(raw: &str) -> Result<Duration, String> {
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

#[derive(Debug, Clone, Deserialize)]
pub struct Environment {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub production: bool,
    /// `None`: an environment without a branch, which deploys only the code its CI sends.
    #[serde(default)]
    pub branch: Option<String>,
    /// What starts a deployment and who builds it: `push`, `ci` or `prebuilt` (built by its CI,
    /// which sends only the compose file and the lock). `None` where iii cloud does not say it,
    /// which deploys as `push` and `ci` do.
    #[serde(default)]
    pub deploy_trigger: Option<String>,
    /// The compose file iii cloud deploys, from the repository root (inside the environment's
    /// root directory). `None` where iii cloud does not say it.
    #[serde(default)]
    pub manifest: Option<String>,
    /// The directory it deploys from, from the repository root, as `keys.current` says it.
    #[serde(default)]
    pub root_directory: Option<String>,
    /// Its settings, as `environments.list` says them: the root directory is there.
    #[serde(default)]
    settings: Option<EnvironmentSettings>,
}

#[derive(Debug, Clone, Deserialize)]
struct EnvironmentSettings {
    #[serde(default)]
    root_directory: Option<String>,
}

impl Environment {
    /// `production (production, branch main)`, or `staging, no branch (deploys from its CI)`.
    pub fn text(&self) -> String {
        let name = &self.name;
        match (&self.branch, self.production) {
            (Some(branch), true) => format!("{name} (production, branch {branch})"),
            (Some(branch), false) => format!("{name} (branch {branch})"),
            (None, true) => format!("{name} (production), no branch (deploys from its CI)"),
            (None, false) => format!("{name}, no branch (deploys from its CI)"),
        }
    }
}

/// What `keys.current` answers: the key, and the environments it acts in.
#[derive(Debug)]
pub struct KeyInfo {
    pub key: KeyMeta,
    pub team: Team,
    pub project: Project,
    /// Every environment of the key, in the key's order (never empty).
    pub environments: Vec<Environment>,
}

/// The answer of `keys.current` as iii cloud sends it. A key of several environments lists them in
/// `environments` and has `environment: null`, so that an older CLI fails rather than act in one
/// of them; an older iii cloud sends only `environment`.
#[derive(Deserialize)]
struct KeyAnswer {
    key: KeyMeta,
    team: Team,
    project: Project,
    #[serde(default)]
    environment: Option<Environment>,
    #[serde(default)]
    environments: Option<Vec<Environment>>,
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
        let unexpected = |why: String| {
            CliError::failed(format!(
                "iii cloud sent an unexpected `keys::current` answer ({why}): check --cloud-url, it is the address of iii cloud"
            ))
        };
        let KeyAnswer {
            key,
            team,
            project,
            environment,
            environments,
        } = serde_json::from_value(answer.clone()).map_err(|e| unexpected(e.to_string()))?;
        let environments = match (environments, environment) {
            (Some(all), _) if !all.is_empty() => all,
            (_, Some(one)) => vec![one],
            _ => return Err(unexpected("no environment".to_owned())),
        };
        Ok(Self {
            key,
            team,
            project,
            environments,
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

/// The team `wanted` names, by slug or id; without one, the only team.
pub fn pick_team<'a>(teams: &'a [Team], wanted: Option<&str>) -> Result<&'a Team, CliError> {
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
/// HEAD, since `iii build --publish` wrote them; else what the build recorded.
fn check_fresh(dir: &Path, compose: &str) -> Result<BuiltFrom, CliError> {
    let again = "run `iii build --publish` again";
    let built = BuiltFrom::parse(compose).ok_or_else(|| {
        CliError::usage(format!(
            ".iii/cloud/worker-compose.yaml was not written by `iii build --publish`: {again}"
        ))
    })?;
    // It records the compose file's name, beside its `.iii/`.
    let mut parts = Path::new(&built.source).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) {
        return Err(CliError::usage(format!(
            ".iii/cloud/worker-compose.yaml names `{}` as its source, not a file beside .iii/: {again}",
            built.source
        )));
    }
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
    Ok(built)
}

/// What `iii build --publish` wrote to `.iii/cloud/` of `dir`, as (path from `dir`, bytes): the
/// compose file and lock sent in place of the ones they were built from. None written, none sent;
/// written, they must still be fresh. `prebuilt`: for an environment built by its CI, which takes
/// nothing else, so deleting them is no way out.
pub(super) fn built_files(dir: &Path, prebuilt: bool) -> Result<Vec<(String, Vec<u8>)>, CliError> {
    let compose = dir.join(".iii/cloud/worker-compose.yaml");
    if !compose.is_file() {
        return Ok(vec![]);
    }
    let again = if prebuilt {
        "run `iii build --publish` again"
    } else {
        "run `iii build --publish` again, or delete .iii/cloud/"
    };
    let read = |path: &Path| {
        std::fs::read(path)
            .map_err(|e| CliError::usage(format!("cannot read {}: {e}: {again}", path.display())))
    };
    let text = read(&compose)?;
    let lock = read(&compose.with_extension("lock"))?;
    let source = check_fresh(dir, &String::from_utf8_lossy(&text))?.source;
    let source_lock = Path::new(&source)
        .with_extension("lock")
        .to_string_lossy()
        .into_owned();
    Ok(vec![(source, text), (source_lock, lock)])
}

/// What the deployment runs, as the command line asks.
enum Code {
    /// The folder's code: the folder, and how it is named.
    Folder { dir: PathBuf, shown: String },
    /// That commit of the project's repository.
    Commit(String),
}

/// What is sent, once the environment says how it deploys.
pub(super) enum Sent {
    /// Nothing: iii cloud deploys that commit.
    Commit(String),
    /// The folder (how it is named), with the built files in place of their sources.
    Folder {
        dir: PathBuf,
        shown: String,
        built: Vec<(String, Vec<u8>)>,
    },
    /// The compose file and lock `iii build --publish` wrote, alone, for an environment built by
    /// its CI: how the folder is named, and the files at the paths iii cloud reads them from.
    Built {
        shown: String,
        files: Vec<(String, Vec<u8>)>,
    },
}

impl Sent {
    /// The folder as the environment takes it: its files with the built ones in place of their
    /// sources, or, for an environment built by its CI, the compose file and lock alone.
    pub(super) fn folder(target: &Target, dir: &Path, shown: String) -> Result<Self, CliError> {
        let built = built_files(dir, target.prebuilt())?;
        if target.prebuilt() {
            built_by_ci(target, dir, shown, built)
        } else {
            Ok(Sent::Folder {
                dir: dir.to_path_buf(),
                shown,
                built,
            })
        }
    }
}

/// Packs what is sent, saying how much: `None` for a commit, which iii cloud reads itself.
fn pack_sent(out: &Out, sent: Sent) -> Result<Option<pack::Packed>, CliError> {
    Ok(match sent {
        Sent::Commit(_) => None,
        Sent::Folder { dir, shown, built } => {
            let packed = pack::pack(&dir, &shown, pack::MAX_ARCHIVE, built)?;
            out.line(&format!(
                "Sending {} file{} ({})",
                packed.files,
                if packed.files == 1 { "" } else { "s" },
                pack::size(packed.archive.len() as u64)
            ));
            Some(packed)
        }
        Sent::Built { files, .. } => {
            let paths = files
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>()
                .join(" and ");
            let packed = pack::pack_files(files, pack::MAX_ARCHIVE)?;
            out.line(&format!(
                "Sending the compose file and the lock built by `iii build --publish` (your source stays here): {paths}, {}",
                pack::size(packed.archive.len() as u64)
            ));
            Some(packed)
        }
    })
}

/// `uploads.create` of the packed code: the upload's id and iii cloud's answer.
async fn upload_packed(
    cloud: &Cloud,
    out: &Out,
    target: &Target,
    packed: pack::Packed,
) -> Result<(String, Value), CliError> {
    let upload = cloud
        .upload(
            &target.team_id,
            &target.environment_id,
            packed.archive.into(),
            || {
                out.line(&format!(
                    "iii cloud is busy receiving code (or another upload of this team is in progress): sending it again, for up to {} minutes",
                    BUSY.as_secs() / 60
                ))
            },
        )
        .await?;
    let Some(id) = upload["id"].as_str().map(str::to_owned) else {
        return Err(CliError::failed(
            "iii cloud stored the code but did not say its id: run it again",
        ));
    };
    Ok((id, upload))
}

/// Sends the folder `sent` names, as `deploy` does, and returns the upload's id.
pub(super) async fn send_folder(
    cloud: &Cloud,
    out: &Out,
    target: &Target,
    sent: Sent,
) -> Result<String, CliError> {
    match pack_sent(out, sent)? {
        Some(packed) => Ok(upload_packed(cloud, out, target, packed).await?.0),
        None => Err(CliError::failed("there is no folder to send")),
    }
}

/// A path inside the repository as iii cloud keeps one: `/` separated, with no empty, `.` or `..`
/// segment.
fn repository_path(path: &str) -> bool {
    !path.contains('\\') && path.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

/// Where a folder is in its git repository.
#[derive(Debug, PartialEq)]
enum Place {
    /// In none: no `.git` in it or in a folder above it.
    Outside,
    /// In one, at this path from its top: empty at the top, `services/a/` in a folder of it.
    At(String),
}

/// Where `dir` is in its git repository. Outside one when no `.git` (a folder, or a worktree's
/// file) is in `dir` or a folder above it, below `ceiling` (as git's `GIT_CEILING_DIRECTORIES`: a
/// test's folder, which may sit in a checkout); else as `git` (the program) says, without the
/// `GIT_DIR` and `GIT_WORK_TREE` of the environment, so that the folder's own repository answers.
/// A `.git` git can't read (no git installed, a checkout of another user that git does not trust)
/// is refused: which compose file the folder holds would be a guess.
fn place_in_repository(dir: &Path, git: &str, ceiling: Option<&Path>) -> Result<Place, CliError> {
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| CliError::usage(format!("cannot read {}: {e}", dir.display())))?;
    let ceiling = ceiling.and_then(|c| std::fs::canonicalize(c).ok());
    let Some(top) = dir
        .ancestors()
        .take_while(|a| Some(*a) != ceiling.as_deref())
        .find(|a| a.join(".git").exists())
    else {
        return Ok(Place::Outside);
    };
    let mut command = std::process::Command::new(git);
    command
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "--is-inside-work-tree", "--show-prefix"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    if let Some(ceiling) = &ceiling {
        command.env("GIT_CEILING_DIRECTORIES", ceiling);
    }
    let top = top.display().to_string();
    let out = match command.output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(CliError::usage(format!(
                "{top} is a git repository, but git is not installed here: install git (in the CI's image), {AGAIN_WITH_GIT}"
            )));
        }
        Err(e) => {
            return Err(CliError::usage(format!(
                "git can't run in the repository at {top} ({e}): {AGAIN_WITH_GIT}"
            )));
        }
    };
    if !out.status.success() {
        return Err(git_refused(&top, &String::from_utf8_lossy(&out.stderr)));
    }
    let said = String::from_utf8_lossy(&out.stdout);
    let mut lines = said.lines();
    Ok(match lines.next() {
        // As git writes it: a folder's name may start with a space.
        Some("true") => Place::At(lines.next().unwrap_or("").to_owned()),
        _ => Place::Outside,
    })
}

/// How a refusal for want of git ends.
const AGAIN_WITH_GIT: &str = "then run `iii cloud deploy` again: git tells which compose file of the repository the folder holds";

/// git failed in the repository at `top`, saying `stderr`: why, and the way out.
fn git_refused(top: &str, stderr: &str) -> CliError {
    CliError::usage(if stderr.contains("dubious ownership") {
        format!(
            "git refuses the repository at {top}, which another user owns (\"dubious ownership\"): run `git config --global --add safe.directory {top}`, {AGAIN_WITH_GIT}"
        )
    } else {
        let why = stderr
            .lines()
            .map(|l| l.trim().trim_start_matches("fatal: "))
            .find(|l| !l.is_empty())
            .unwrap_or("it failed");
        format!("git can't read the repository at {top} ({why}): fix it, {AGAIN_WITH_GIT}")
    })
}

/// What an environment built by its CI (`deploy_trigger: prebuilt`) deploys of the folder: the
/// compose file and lock `iii build --publish` wrote to `.iii/cloud/` (`built`), and nothing else.
/// They go where iii cloud reads the environment's manifest and its lock (paths from the
/// repository root, so inside the root directory); where it names no manifest, in its root
/// directory, where iii cloud finds the one compose file; with neither, at the paths of their
/// sources in the folder. A folder without those files, or files built from another compose file
/// than the one iii cloud reads, is refused here, before anything is sent.
fn built_by_ci(
    target: &Target,
    dir: &Path,
    shown: String,
    built: Vec<(String, Vec<u8>)>,
) -> Result<Sent, CliError> {
    let name = &target.environment_name;
    let Ok([(source, compose), (source_lock, lock)]) = <[_; 2]>::try_from(built) else {
        return Err(CliError::usage(format!(
            "environment `{name}` is built by its CI, and {shown} has no files from `iii build --publish` in .iii/cloud/: run `iii build --publish` first, then `iii cloud deploy` (in the folder of the compose file, or name it with --dir)"
        )));
    };
    let unexpected = |what: &str| {
        CliError::failed(format!(
            "iii cloud names `{what}` as where environment `{name}` deploys from, which is not a path of a repository: check --cloud-url, it is the address of iii cloud"
        ))
    };
    // Where iii cloud reads the compose file and its lock, and how the environment says it.
    let (at, lock_at, deploys) = match (&target.manifest, &target.root_directory) {
        (Some(manifest), _) => {
            if !repository_path(manifest) {
                return Err(unexpected(manifest));
            }
            // As iii cloud names a manifest's lock.
            let lock = format!(
                "{}.lock",
                manifest.strip_suffix(".yaml").unwrap_or(manifest)
            );
            (manifest.clone(), lock, format!("deploys {manifest}"))
        }
        (None, Some(root)) => {
            if !repository_path(root) {
                return Err(unexpected(root));
            }
            (
                format!("{root}/{source}"),
                format!("{root}/{source_lock}"),
                format!("deploys the compose file in {root}/"),
            )
        }
        (None, None) => {
            return Ok(Sent::Built {
                shown,
                files: vec![(source, compose), (source_lock, lock)],
            });
        }
    };
    let file = at.rsplit('/').next().unwrap_or(&at);
    // The source's path from the top of its repository, in one.
    let from_top = match place_in_repository(dir, "git", None)? {
        Place::At(prefix) => Some(format!("{prefix}{source}")),
        Place::Outside => None,
    };
    let fits = match &from_top {
        // From the top of the repository; or, for an environment without a branch, which never
        // reads a repository (its project has none, or its branch isn't chosen yet), from the
        // folder as the root of what is sent, as a folder is sent to `push` and `ci`.
        Some(from_top) => at == *from_top || (target.branch.is_none() && at == source),
        // Outside a repository, where the folder sits is unknown: the file's name must match.
        None => file == source,
    };
    if !fits {
        let built_from = from_top.as_deref().unwrap_or(&source);
        let folder = at
            .rsplit_once('/')
            .map_or("the top of the repository", |(folder, _)| folder);
        return Err(CliError::usage(format!(
            "environment `{name}` {deploys}, but the files in .iii/cloud/ were built from {built_from}: run `iii build --publish -f {file}` in {folder}, then `iii cloud deploy` there"
        )));
    }
    Ok(Sent::Built {
        shown,
        files: vec![(at, compose), (lock_at, lock)],
    })
}

pub async fn run(args: &DeployArgs) -> Result<i32, CliError> {
    let dir = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let out = Out::from_env(args.json);
    // The folder is read once the environment says how it deploys (`execute`).
    let code = match &args.commit {
        Some(sha) => {
            if dir.join(".iii/cloud/worker-compose.yaml").is_file() {
                out.line(
                    "--commit deploys the commit iii cloud reads from the repository: the files `iii build --publish` wrote to .iii/cloud/ are not sent (drop --commit to send them)",
                );
            }
            Code::Commit(sha.clone())
        }
        None => Code::Folder {
            shown: args
                .dir
                .as_ref()
                .filter(|d| !matches!(d.to_str(), Some("." | "./")))
                .map_or("the current folder".to_owned(), |d| d.display().to_string()),
            dir: dir.clone(),
        },
    };
    // The run of the CI this runs in, with its commit's subject from git when the CI does not
    // give it.
    let run = ci::from_env().map(|mut run| {
        run.read_message(&dir);
        run
    });
    let remote = git(&dir, &["remote", "get-url", "origin"]);
    let cloud = Cloud::connect(&args.cloud.cloud_url, args.env.as_deref()).await?;
    execute(&cloud, &out, args, code, run, remote.as_deref(), PACE).await
}

/// Where a command acts, as its command line asks (`--env`, `--project`, `--team`), and what an
/// API key needs for it.
pub(super) struct Ask<'a> {
    pub env: Option<&'a str>,
    pub project: Option<&'a str>,
    pub team: Option<&'a str>,
    /// What the command does to the environment, for a session that names none: `deploy`.
    pub action: &'static str,
    /// The permissions an API key needs, each with what it needs it for.
    pub needs: Vec<(&'static str, &'static str)>,
}

/// Where a command acts, and the names its console URL is made of.
pub(super) struct Target {
    pub team_id: String,
    pub team_slug: String,
    pub project_slug: String,
    pub environment_id: String,
    pub environment_name: String,
    /// `None` for an environment without a branch.
    pub branch: Option<String>,
    pub production: bool,
    /// What starts its deployments and who builds them (`push`, `ci`, `prebuilt`), when iii cloud
    /// says it.
    pub deploy_trigger: Option<String>,
    /// The compose file it deploys, from the repository root, when iii cloud says it.
    pub manifest: Option<String>,
    /// The directory it deploys from, from the repository root; `None` for the root.
    pub root_directory: Option<String>,
    /// `Acme / web / production`.
    pub path: String,
}

impl Target {
    fn of(team: &Team, project: &Project, environment: &Environment) -> Self {
        let shown = if team.name.is_empty() {
            &team.slug
        } else {
            &team.name
        };
        Self {
            team_id: team.id.clone(),
            team_slug: team.slug.clone(),
            project_slug: project.endpoint_slug.clone(),
            environment_id: environment.id.clone(),
            environment_name: environment.name.clone(),
            branch: environment.branch.clone(),
            production: environment.production,
            deploy_trigger: environment.deploy_trigger.clone(),
            manifest: environment.manifest.clone(),
            root_directory: environment.root_directory.clone().or_else(|| {
                environment
                    .settings
                    .as_ref()
                    .and_then(|s| s.root_directory.clone())
            }),
            path: format!("{shown} / {} / {}", project.name, environment.name),
        }
    }

    /// Built by its CI (`deploy_trigger: prebuilt`): it deploys only the compose file and lock
    /// `iii build --publish` wrote, and builds nothing.
    pub fn prebuilt(&self) -> bool {
        self.deploy_trigger.as_deref() == Some("prebuilt")
    }

    /// The environment's Deployments page in the console of `cloud_url`.
    pub fn deployments_url(&self, cloud_url: &str) -> String {
        format!(
            "{cloud_url}/{}/{}/{}/deployments",
            self.team_slug, self.project_slug, self.environment_name
        )
    }
}

/// An API key names its environment, or, for a key of several, `--env` picks one of them:
/// without it, or with one that is not the key's, the command is refused. `--team/--project`,
/// when given, must name the key's, as `--env` must for a key of one environment. The key must
/// hold what the command needs.
fn key_target(ask: &Ask, key: KeyInfo) -> Result<Target, CliError> {
    let differs = |given: Option<&str>, names: &[&str]| given.is_some_and(|g| !names.contains(&g));
    let (team, project) = (&key.team, &key.project);
    let elsewhere = differs(ask.team, &[&team.slug, &team.id])
        || differs(
            ask.project,
            &[&project.name, &project.endpoint_slug, &project.id],
        );
    let environment = match key.environments.as_slice() {
        [one] => {
            if elsewhere || differs(ask.env, &[&one.name, &one.id]) {
                return Err(CliError::usage(format!(
                    "this API key is for environment `{}` of project `{}` in team `{}`: drop --team/--project/--env, or use a key for the environment you mean",
                    one.name, project.name, team.slug
                )));
            }
            one
        }
        several => {
            let names = several
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if elsewhere {
                return Err(CliError::usage(format!(
                    "this API key is for environments {names} of project `{}` in team `{}`: drop --team/--project, or use a key for the project you mean",
                    project.name, team.slug
                )));
            }
            let Some(wanted) = ask.env else {
                return Err(CliError::usage(format!(
                    "This key is for several environments ({names}): pass --env <name>."
                )));
            };
            several
                .iter()
                .find(|e| e.name == wanted || e.id == wanted)
                .ok_or_else(|| {
                    CliError::usage(format!(
                        "This key is for several environments ({names}), not `{wanted}`: pass --env with one of them."
                    ))
                })?
        }
    };
    for (permission, purpose) in &ask.needs {
        key.key.needs(permission, purpose)?;
    }
    Ok(Target::of(team, project, environment))
}

/// With an API key, the key says it (`--env` picks one of a key's several). With a session, the
/// team, project and environment are chosen from what the person can see.
pub(super) async fn resolve(
    cloud: &Cloud,
    ask: &Ask<'_>,
    remote: Option<&str>,
) -> Result<Target, CliError> {
    if cloud.source == Source::Env {
        let key = cloud.call("keys::current", json!({})).await?;
        return key_target(ask, KeyInfo::read(&key)?);
    }
    let wanted = ask.env.ok_or_else(|| {
        CliError::usage(format!(
            "pass --env with the environment to {} (production, staging...)",
            ask.action
        ))
    })?;
    let me = cloud.call("identity::me", json!({})).await?;
    let teams: Vec<Team> = list(&me, "teams")?;
    let team = pick_team(&teams, ask.team)?;
    let projects: Vec<Project> = list(
        &cloud
            .call("projects::list", json!({ "team_id": team.id }))
            .await?,
        "projects",
    )?;
    let project = pick_project(&projects, ask.project, remote)?;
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
    Ok(Target::of(team, project, environment))
}

/// How long to wait: with no event, and between polls once the stream is given up.
#[derive(Clone, Copy)]
pub(super) struct Pace {
    pub idle: Duration,
    pub poll: Duration,
}

pub(super) const PACE: Pace = Pace {
    idle: Duration::from_secs(60),
    poll: Duration::from_secs(5),
};

/// The calls to iii cloud, once the local facts are known: where it goes, then the code sent (or
/// the commit), then the deployment.
async fn execute(
    cloud: &Cloud,
    out: &Out,
    args: &DeployArgs,
    code: Code,
    run: Option<ci::CiRun>,
    remote: Option<&str>,
    pace: Pace,
) -> Result<i32, CliError> {
    let target = resolve(cloud, &args.ask(), remote).await?;
    let name = &target.environment_name;
    // What is sent follows how the environment deploys; refused here, before anything is sent.
    let sent = match code {
        Code::Commit(_) if target.prebuilt() => {
            return Err(CliError::usage(format!(
                "environment `{name}` is built by its CI and deploys what the CI sends, not a commit: drop --commit, and run `iii cloud deploy` after `iii build --publish`"
            )));
        }
        Code::Commit(sha) => Sent::Commit(sha),
        Code::Folder { dir, shown } => Sent::folder(&target, &dir, shown)?,
    };
    out.line(&match (&sent, &target.branch) {
        (Sent::Commit(sha), Some(branch)) => {
            format!("Deploying {sha} of {branch} to {}", target.path)
        }
        (Sent::Commit(sha), None) => format!("Deploying {sha} to {}", target.path),
        (Sent::Folder { shown, .. }, _) => format!("Deploying {shown} to {}", target.path),
        (Sent::Built { shown, .. }, _) => {
            format!("Deploying the build of {shown} to {}", target.path)
        }
    });
    // An older iii cloud: an environment built by its CI would get the folder too.
    if matches!(sent, Sent::Folder { .. }) && target.deploy_trigger.is_none() {
        out.warn(&format!(
            "iii cloud didn't say how environment `{name}` deploys, so the whole folder is sent, as to an environment iii cloud builds"
        ));
    }
    if let Some(run) = &run {
        out.line(&run.line());
    }
    let mut body = json!({});
    // What --json prints beside the deployment.
    let mut result = json!({});
    if let Sent::Commit(sha) = &sent {
        body["commit"] = json!(sha);
    }
    if let Some(packed) = pack_sent(out, sent)? {
        let (id, upload) = upload_packed(cloud, out, &target, packed).await?;
        body["upload"] = json!(id);
        result["upload"] = upload;
    }
    if let Some(run) = &run {
        body["ci"] = run.json();
    }
    if args.confirm {
        body["confirm_resources"] = json!(true);
        body["confirm_overrides"] = json!(true);
    }
    // The server's own deadline for the whole create is 300 s.
    let created = cloud
        .call_within(
            "deployments::create",
            json!({
                "team_id": target.team_id,
                "environment_id": target.environment_id,
                "idempotency_key": uuid::Uuid::new_v4().to_string(),
                "body": body,
            }),
            Duration::from_secs(330),
        )
        .await?;
    let follow = Follow {
        wait: args.wait.then_some(args.timeout),
        confirmed: args.confirm,
        pace,
    };
    started(cloud, out, &target, created, None, result, follow).await
}

/// How a created deployment is seen to its end.
pub(super) struct Follow {
    /// `--wait`, for at most this long (`--timeout`); `None` without `--wait`.
    pub wait: Option<Duration>,
    /// Whatever the deployment creates or overrides was approved when it was asked for
    /// (`--confirm`), so the console is the only place left to approve it.
    pub confirmed: bool,
    pub pace: Pace,
}

/// What follows the creation of a deployment, `deploy`'s or `rollback`'s: its console link, then,
/// without `--wait`, the answer of the create decides; with it, the deployment is followed until
/// it settles, for at most the timeout. `rollback_to` is the number of the deployment a rollback
/// goes back to; `result` is what `--json` prints beside the deployment.
pub(super) async fn started(
    cloud: &Cloud,
    out: &Out,
    target: &Target,
    created: Value,
    rollback_to: Option<u64>,
    mut result: Value,
    follow_it: Follow,
) -> Result<i32, CliError> {
    let (Some(id), Some(number)) = (
        created["id"].as_str().map(str::to_owned),
        created["number"].as_u64(),
    ) else {
        return Err(CliError::failed(
            "iii cloud created a deployment but did not say its id and number: look for it on the environment's Deployments page",
        ));
    };
    let url = format!("{}/{number}", target.deployments_url(&cloud.url));
    out.line(&match rollback_to {
        Some(to) => format!("Rollback #{number} to #{to} started: {url}"),
        None => format!("Deployment #{number} started: {url}"),
    });
    result["url"] = json!(url);
    let confirmed = follow_it.confirmed;
    let Some(timeout) = follow_it.wait else {
        // The answer of the create decides: a plan with blocking issues, or resources to approve, already waits.
        return Ok(conclude(out, &created, number, &url, confirmed, &result));
    };
    if let Some(detail) = waiting(&created) {
        out.line(&format!("  Queued: {detail}"));
    }
    let mut latest = created;
    let ids = (
        target.team_id.as_str(),
        target.environment_id.as_str(),
        id.as_str(),
    );
    match tokio::time::timeout(
        timeout,
        follow(cloud, out, ids, &mut latest, follow_it.pace),
    )
    .await
    {
        Ok(Ok(())) => Ok(conclude(out, &latest, number, &url, confirmed, &result)),
        Ok(Err(error)) => {
            // The deployment goes on without the CLI: `--json` still says which one, as last read.
            out.json(&result_json(&result, &latest, false));
            Err(error)
        }
        Err(_) => {
            out.json(&result_json(&result, &latest, true));
            out.fail(
                &format!(
                    "Stopped waiting after {}: deployment #{number} is still {}. It goes on without the CLI.",
                    show_duration(timeout),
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

/// What `--json` prints: `result` (the console link, and the code sent as `upload`) with the
/// deployment as last read.
fn result_json(result: &Value, deployment: &Value, timed_out: bool) -> Value {
    let mut result = result.clone();
    result["deployment"] = deployment.clone();
    if timed_out {
        result["timed_out"] = json!(true);
    }
    result
}

/// The last lines, the JSON, and the exit code of how the deployment stands.
fn conclude(out: &Out, d: &Value, number: u64, url: &str, confirmed: bool, result: &Value) -> i32 {
    out.json(&result_json(result, d, false));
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
        // Resources or overrides to approve, of the code sent, which iii cloud keeps 24 hours.
        None if code == 3 && result.get("upload").is_some() => {
            let expires = result
                .pointer("/upload/expires_at")
                .and_then(Value::as_str)
                .map_or("then the code sent expires".to_owned(), |at| {
                    format!("the code sent expires at {at}")
                });
            let again = if confirmed {
                ""
            } else {
                ", or run again with --confirm"
            };
            format!("  Review and approve it in the console within 24 hours ({expires}){again}:")
        }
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
            branch: Some("main".into()),
            deploy_trigger: None,
            manifest: None,
            root_directory: None,
            settings: None,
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
    fn exit_codes_follow_the_iii_cloud_table() {
        let exit = |d: Value| conclude(&Out::plain(), &d, 7, "https://x/d/7", false, &json!({}));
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
        let url = json!({"url": "https://x/d/7"});
        assert_eq!(
            result_json(&url, &d, false),
            json!({"url": "https://x/d/7", "deployment": d})
        );
        assert_eq!(
            result_json(&url, &d, true),
            json!({"url": "https://x/d/7", "deployment": d, "timed_out": true})
        );
        // The code sent goes beside the deployment.
        let sent = json!({"url": "https://x/d/7", "upload": {"id": "u1"}});
        assert_eq!(result_json(&sent, &d, false)["upload"]["id"], "u1");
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
            dir: None,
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
        // A commit is read from GitHub, a folder is sent: one or the other.
        assert_eq!(
            parse(&["--commit", "abc1234", "--dir", "."])
                .err()
                .unwrap()
                .exit_code(),
            2
        );
        assert_eq!(
            parse(&["--dir", "services/orders"]).unwrap().deploy.dir,
            Some(PathBuf::from("services/orders"))
        );
    }

    #[test]
    fn a_key_without_deploy_is_refused_before_anything_is_created() {
        let mut reader = key("staging");
        reader.key.permissions = vec!["read".into()];
        let error = key_target(&args(None).ask(), reader).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("`deploy`") && error.message.contains("it has read"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_api_key_names_its_environment_and_a_different_flag_is_a_usage_error() {
        let target = key_target(&args(None).ask(), key("staging")).unwrap();
        assert_eq!(
            (
                target.team_id.as_str(),
                target.project_slug.as_str(),
                target.environment_id.as_str()
            ),
            ("t1", "web-x1", "e1")
        );
        // The same environment, by name or id, is fine.
        assert!(key_target(&args(Some("staging")).ask(), key("staging")).is_ok());
        assert!(key_target(&args(Some("e1")).ask(), key("staging")).is_ok());
        let mut other = args(Some("production"));
        let error = key_target(&other.ask(), key("staging")).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("environment `staging`"),
            "{}",
            error.message
        );
        other.env = None;
        other.team = Some("other".into());
        assert!(key_target(&other.ask(), key("staging")).is_err());
        other.team = Some("acme".into());
        other.project = Some("nope".into());
        assert!(key_target(&other.ask(), key("staging")).is_err());
    }

    #[test]
    fn wait_with_a_key_that_cannot_read_is_refused_before_anything_is_created() {
        let mut wait = args(None);
        wait.wait = true;
        let error = key_target(&wait.ask(), key("staging")).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("`read`"), "{}", error.message);
        let mut reader = key("staging");
        reader.key.permissions.push("read".into());
        assert!(key_target(&wait.ask(), reader).is_ok());
    }

    #[test]
    fn a_key_lists_its_environments_or_the_one_an_older_iii_cloud_names() {
        use crate::cli::cloud::fake::{Key, key_answer};
        let names = |key: Key| {
            KeyInfo::read(&key_answer(key, &["deploy"]))
                .unwrap()
                .environments
                .iter()
                .map(|e| e.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(Key::Older), ["staging"]);
        assert_eq!(names(Key::One), ["staging"]);
        assert_eq!(names(Key::Two), ["staging", "production"]);
        // Neither: not an answer of iii cloud.
        let mut neither = key_answer(Key::Two, &["deploy"]);
        neither["environments"] = json!([]);
        assert_eq!(KeyInfo::read(&neither).unwrap_err().code, 1);
    }

    fn git_in(dir: &Path, args: &[&str]) {
        // The repository of `dir`, whatever repository the tests run in (a hook sets `GIT_DIR`).
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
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

        // Fresh: sent in place of the compose file and lock they were built from.
        let files = built_files(root, false).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|(path, bytes)| (path.as_str(), String::from_utf8_lossy(bytes).into_owned()))
                .collect::<Vec<_>>(),
            [
                ("worker-compose.yaml", format!("{header}{PUBLISHED}")),
                ("worker-compose.lock", "cloud-lock".to_owned()),
            ]
        );

        // The source compose changed.
        write(
            root,
            "worker-compose.yaml",
            &format!("{PUBLISHED}# edited\n"),
        );
        let error = built_files(root, false).err().unwrap();
        assert!(error.message.contains("changed") && error.message.contains("iii build --publish"));
        write(root, "worker-compose.yaml", PUBLISHED);
        assert!(built_files(root, false).is_ok());

        // The source lock changed.
        write(root, "worker-compose.lock", "other lock");
        assert!(built_files(root, false).is_err());
        write(root, "worker-compose.lock", "lock");

        // HEAD moved: the message names both commits.
        git_in(root, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let error = built_files(root, false).err().unwrap();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("built from ") && error.message.contains(", now at "),
            "{}",
            error.message
        );

        // A source that is not a file beside `.iii/` is not one the build wrote.
        let outside = header.replace("# source: worker-compose.yaml", "# source: ../x.yaml");
        write(
            root,
            ".iii/cloud/worker-compose.yaml",
            &format!("{outside}{PUBLISHED}"),
        );
        assert!(
            built_files(root, false)
                .err()
                .unwrap()
                .message
                .contains("not a file beside .iii/")
        );

        // Files with no header are not ours.
        write(root, ".iii/cloud/worker-compose.yaml", PUBLISHED);
        assert!(
            built_files(root, false)
                .err()
                .unwrap()
                .message
                .contains("iii build --publish")
        );

        // A lock that can't be read: deleting `.iii/cloud/` is a way out, but not to an
        // environment built by its CI, which takes nothing else.
        write(
            root,
            ".iii/cloud/worker-compose.yaml",
            &format!("{header}{PUBLISHED}"),
        );
        std::fs::remove_file(root.join(".iii/cloud/worker-compose.lock")).unwrap();
        let hint = |prebuilt| {
            let message = built_files(root, prebuilt).err().unwrap().message;
            message.rsplit(": ").next().unwrap().to_owned()
        };
        assert_eq!(
            hint(false),
            "run `iii build --publish` again, or delete .iii/cloud/"
        );
        assert_eq!(hint(true), "run `iii build --publish` again");

        // None written, none sent.
        std::fs::remove_dir_all(root.join(".iii")).unwrap();
        assert!(built_files(root, false).unwrap().is_empty());
    }

    #[test]
    fn a_folder_is_outside_a_repository_at_its_top_or_in_a_folder_of_it_as_git_says() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Nothing above the test's folder counts: it may sit in a checkout.
        let ceiling = root.parent();
        assert_eq!(
            place_in_repository(root, "git", ceiling).unwrap(),
            Place::Outside
        );
        write(root, "services/a/worker-compose.yaml", "containers: {}\n");
        git_in(root, &["init", "-q"]);
        assert_eq!(
            place_in_repository(root, "git", ceiling).unwrap(),
            Place::At(String::new())
        );
        assert_eq!(
            place_in_repository(&root.join("services/a"), "git", ceiling).unwrap(),
            Place::At("services/a/".into())
        );
        std::fs::create_dir(root.join(" lead")).unwrap();
        assert_eq!(
            place_in_repository(&root.join(" lead"), "git", ceiling).unwrap(),
            Place::At(" lead/".into())
        );
    }

    #[test]
    fn a_repository_git_cannot_read_is_refused_with_why_and_the_way_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let top = std::fs::canonicalize(dir.path()).unwrap();
        let top = top.display();
        // No git installed.
        let error = place_in_repository(dir.path(), "iii-test-no-such-git", None).unwrap_err();
        assert_eq!(
            (error.code, error.message),
            (
                2,
                format!(
                    "{top} is a git repository, but git is not installed here: install git (in the CI's image), then run `iii cloud deploy` again: git tells which compose file of the repository the folder holds"
                )
            )
        );
        // Another user's checkout, which git does not trust.
        let error = git_refused(
            "/work/app",
            "fatal: detected dubious ownership in repository at '/work/app'\nTo add an exception for this directory, call:\n",
        );
        assert_eq!(
            (error.code, error.message.as_str()),
            (
                2,
                "git refuses the repository at /work/app, which another user owns (\"dubious ownership\"): run `git config --global --add safe.directory /work/app`, then run `iii cloud deploy` again: git tells which compose file of the repository the folder holds"
            )
        );
        // Anything else, in git's words.
        let error = git_refused("/work/app", "fatal: not a git repository: /gone\n");
        assert_eq!(
            error.message,
            "git can't read the repository at /work/app (not a git repository: /gone): fix it, then run `iii cloud deploy` again: git tells which compose file of the repository the folder holds"
        );
    }

    /// The real client against an in-process engine that registers fake `cloud::*` functions
    /// ([`crate::cli::cloud::fake`]).
    mod against_a_fake_cloud {
        use super::super::*;
        use super::{PUBLISHED, args, git_in, write};
        use crate::cli::cloud::fake::{FakeCloud, Key, Received, Uploads, key_answer};
        use crate::cli::cloud::out::Out;
        use crate::cli::cloud::session::{Session, Source};
        use std::sync::{Arc, Mutex};

        struct Fake {
            cloud: Cloud,
            uploads: Uploads,
            fake: FakeCloud,
        }

        impl Fake {
            /// The inputs of `deployments.create`.
            fn created(&self) -> Vec<Value> {
                self.fake.inputs("cloud::deployments::create")
            }

            fn called(&self) -> Vec<String> {
                self.fake.called()
            }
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
            /// How many uploads are answered 429 before one is stored.
            busy: u8,
            /// The key `keys.current` describes.
            key: Key,
            /// The environment's `deploy_trigger`, where iii cloud says it.
            trigger: Option<&'static str>,
            /// The environment's `manifest`, where iii cloud says it.
            manifest: Option<&'static str>,
            /// The environment's root directory: `root_directory` in `keys.current`,
            /// `settings.root_directory` in `environments.list`.
            root_directory: Option<&'static str>,
            /// The environment has no branch (`branch: null`).
            no_branch: bool,
        }

        const NORMAL: Behavior = Behavior {
            quiet: false,
            stuck: false,
            status: "ready",
            revoked: false,
            busy: 0,
            key: Key::Older,
            trigger: None,
            manifest: None,
            root_directory: None,
            no_branch: false,
        };

        async fn fake(dir: &Path, source: Source, behavior: Behavior) -> Fake {
            let Behavior {
                quiet,
                stuck,
                status: final_status,
                revoked,
                busy,
                key,
                trigger,
                manifest,
                root_directory,
                no_branch,
            } = behavior;
            // The environment as `environments.list` (`listed`) and `keys.current` describe it.
            let described = |environment: &mut Value, listed: bool| {
                if let Some(trigger) = trigger {
                    environment["deploy_trigger"] = json!(trigger);
                }
                if let Some(manifest) = manifest {
                    environment["manifest"] = json!(manifest);
                }
                if let Some(root) = root_directory {
                    if listed {
                        environment["settings"] = json!({"root_directory": root});
                    } else {
                        environment["root_directory"] = json!(root);
                    }
                }
                if no_branch {
                    environment["branch"] = Value::Null;
                }
            };
            let mut fake = FakeCloud::start(dir).await;
            fake.answer(
                "cloud::identity::me",
                json!({"user": {"email": "a@b.c"}, "teams": [{"id": "t1", "slug": "acme", "name": "Acme", "role": "owner"}]}),
            );
            fake.answer(
                "cloud::projects::list",
                json!({"projects": [{"id": "p1", "name": "web", "endpoint_slug": "web-x1", "repository": {"full_name": "acme/web"}}]}),
            );
            let mut staging = json!({"id": "e1", "name": "staging", "branch": "main"});
            described(&mut staging, true);
            fake.answer(
                "cloud::environments::list",
                json!({"environments": [staging]}),
            );
            if revoked {
                fake.function("cloud::keys::current", |_| async {
                    Err(iii_sdk::Error::Remote {
                        code: "UNAUTHENTICATED".into(),
                        message: "This API key was revoked.".into(),
                        stacktrace: Some(r#"{"status":401,"body":{}}"#.into()),
                    })
                });
            } else {
                let mut answer = key_answer(key, &["deploy", "read"]);
                if answer["environment"].is_object() {
                    described(&mut answer["environment"], false);
                }
                let listed = answer.get_mut("environments").and_then(Value::as_array_mut);
                for environment in listed.into_iter().flatten() {
                    described(environment, false);
                }
                fake.answer("cloud::keys::current", answer);
            }
            let gets = Arc::new(Mutex::new(0));
            fake.function("cloud::deployments::get", move |_| {
                let gets = gets.clone();
                async move {
                    let mut n = gets.lock().unwrap();
                    *n += 1;
                    let status = if stuck || (quiet && *n == 1) {
                        "in_progress"
                    } else {
                        final_status
                    };
                    Ok(json!({"status": status, "error": null}))
                }
            });
            fake.answer(
                "cloud::deployments::create",
                json!({"id": "d1", "number": 7}),
            );
            let writer = fake.worker.clone();
            fake.function("cloud::deployments::events", move |_| {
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
                    Ok(json!({"events": pipe.input}))
                }
            });
            let (cloud, uploads) = fake.connect(source, busy).await;
            Fake {
                cloud,
                uploads,
                fake,
            }
        }

        fn commit() -> Code {
            Code::Commit("abc1234".into())
        }

        /// A project folder to send.
        fn folder(dir: &Path) -> Code {
            write(dir, "worker-compose.yaml", "containers: {}\n");
            write(dir, "api/main.ts", "export {}\n");
            Code::Folder {
                dir: dir.to_owned(),
                shown: "the current folder".into(),
            }
        }

        /// A project's compose file, lock and code in `dir`.
        fn project_files(dir: &Path) {
            write(
                dir,
                "worker-compose.yaml",
                "containers:\n  api:\n    worker: path://.\n",
            );
            write(dir, "worker-compose.lock", "source-lock");
            write(dir, "lib/main.ts", "export {}\n");
        }

        /// What `iii build --publish` writes in `dir`: the built compose file (with its header)
        /// and lock in `.iii/cloud/`. The folder to deploy, and the built compose file.
        fn build(dir: &Path) -> (Code, String) {
            let built = format!(
                "{}{PUBLISHED}",
                BuiltFrom::of(dir, Path::new("worker-compose.yaml"))
                    .unwrap()
                    .header()
            );
            write(dir, ".iii/cloud/worker-compose.yaml", &built);
            write(dir, ".iii/cloud/worker-compose.lock", "cloud-lock");
            let code = Code::Folder {
                dir: dir.to_owned(),
                shown: "the current folder".into(),
            };
            (code, built)
        }

        /// A project folder that `iii build --publish` built, in no repository of its own.
        fn built_folder(dir: &Path) -> (Code, String) {
            project_files(dir);
            build(dir)
        }

        /// `root` as a git repository of its own, with what it holds committed: the folders in it
        /// are where the test says, whatever checkout the test's folder sits in.
        fn repository(root: &Path) {
            git_in(root, &["init", "-q"]);
            git_in(root, &["add", "."]);
            git_in(root, &["commit", "-qm", "one"]);
        }

        /// A repository whose project, built, is in its folder `at` (`""` for the top).
        fn built_in_repository(root: &Path, at: &str) -> (Code, String) {
            project_files(&root.join(at));
            repository(root);
            build(&root.join(at))
        }

        /// The entries of the last archive sent, with the text of each.
        fn sent(fake: &Fake) -> Vec<(String, String)> {
            use std::io::Read;
            let uploads = fake.uploads.lock().unwrap();
            let body = uploads.last().expect("an upload").body.as_slice();
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(body));
            tar.entries()
                .unwrap()
                .map(|entry| {
                    let mut entry = entry.unwrap();
                    let mut text = String::new();
                    entry.read_to_string(&mut text).unwrap();
                    (entry.path().unwrap().to_str().unwrap().to_owned(), text)
                })
                .collect()
        }

        fn saved() -> Source {
            Source::Saved(Session {
                token: "iiia_x".into(),
                expires_at: None,
                email: None,
            })
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_deploy_sends_the_folder_then_follows_the_events_to_the_exit_code() {
            let dir = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let fake = fake(dir.path(), saved(), NORMAL).await;
            let mut args = args(Some("staging"));
            args.wait = true;
            args.confirm = true;
            let code = execute(
                &fake.cloud,
                &Out::plain(),
                &args,
                folder(project.path()),
                None,
                Some("git@github.com:acme/web.git"),
                PACE,
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let uploads = fake.uploads.lock().unwrap();
            assert_eq!(uploads.len(), 1);
            let head = &uploads[0].head;
            assert!(
                head.starts_with("post /api/v1/teams/t1/environments/e1/uploads "),
                "{head}"
            );
            assert!(head.contains("content-type: application/gzip"), "{head}");
            // The credential of the connection.
            assert!(head.contains("authorization: bearer a-key"), "{head}");
            assert!(head.contains("idempotency-key: "), "{head}");
            assert!(uploads[0].size > 0);
            let sent = fake.created();
            assert_eq!(sent[0]["team_id"], "t1");
            assert_eq!(sent[0]["environment_id"], "e1");
            assert!(sent[0]["idempotency_key"].as_str().unwrap().len() >= 32);
            assert_eq!(sent[0]["body"]["upload"], "u1");
            assert!(sent[0]["body"].get("commit").is_none());
            assert!(sent[0]["body"].get("ci").is_none(), "outside a CI");
            assert_eq!(sent[0]["body"]["confirm_resources"], true);
            assert_eq!(sent[0]["body"]["confirm_overrides"], true);
            assert!(!fake.called().contains(&"cloud::keys::current".into()));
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
                commit(),
                None,
                None,
                PACE,
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            assert_eq!(fake.created()[0]["environment_id"], "e1");
            assert_eq!(
                fake.called(),
                ["cloud::keys::current", "cloud::deployments::create"],
                "only keys::current before create"
            );
            // A different --env is refused before create.
            let before = fake.created().len();
            let error = execute(
                &fake.cloud,
                &Out::plain(),
                &args(Some("production")),
                commit(),
                None,
                None,
                PACE,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, 2);
            assert_eq!(fake.created().len(), before);
        }

        async fn deploy_to(fake: &Fake, env: Option<&str>) -> Result<i32, CliError> {
            execute(
                &fake.cloud,
                &Out::plain(),
                &args(env),
                commit(),
                None,
                None,
                PACE,
            )
            .await
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_key_of_several_environments_deploys_only_to_the_one_env_names() {
            let dir = tempfile::tempdir().unwrap();
            let two = Behavior {
                key: Key::Two,
                ..NORMAL
            };
            let fake = fake(dir.path(), Source::Env, two).await;
            let error = deploy_to(&fake, None).await.unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (
                    2,
                    "This key is for several environments (staging, production): pass --env <name>."
                )
            );
            let error = deploy_to(&fake, Some("qa")).await.unwrap_err();
            assert_eq!(error.code, 2);
            assert!(
                error.message.contains("(staging, production), not `qa`"),
                "{}",
                error.message
            );
            assert!(fake.created().is_empty(), "nothing without a right --env");
            // By name or id, the environment named, and nothing else is asked for.
            assert_eq!(deploy_to(&fake, Some("production")).await, Ok(0));
            assert_eq!(deploy_to(&fake, Some("e1")).await, Ok(0));
            let created = fake.created();
            assert_eq!(
                (&created[0]["team_id"], &created[0]["environment_id"]),
                (&json!("t1"), &json!("e2"))
            );
            assert_eq!(created[1]["environment_id"], "e1");
            assert!(
                fake.called()
                    .iter()
                    .all(|c| c == "cloud::keys::current" || c == "cloud::deployments::create"),
                "{:?}",
                fake.called()
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_key_of_one_environment_is_the_same_whether_iii_cloud_lists_it_or_not() {
            for key in [Key::Older, Key::One] {
                let dir = tempfile::tempdir().unwrap();
                let fake = fake(dir.path(), Source::Env, Behavior { key, ..NORMAL }).await;
                assert_eq!(deploy_to(&fake, None).await, Ok(0), "{key:?}");
                assert_eq!(deploy_to(&fake, Some("staging")).await, Ok(0), "{key:?}");
                let error = deploy_to(&fake, Some("production")).await.unwrap_err();
                assert_eq!(error.code, 2, "{key:?}");
                assert!(
                    error.message.contains("environment `staging`"),
                    "{}",
                    error.message
                );
                assert_eq!(fake.created().len(), 2);
            }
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
                    commit(),
                    None,
                    Some("git@github.com:acme/web.git"),
                    pace,
                ),
            )
            .await
            .expect("polling ends the wait")
            .unwrap();
            assert_eq!(code, 0);
            let gets = fake
                .called()
                .iter()
                .filter(|c| *c == "cloud::deployments::get")
                .count();
            assert!(gets >= 2, "{gets}");
        }

        async fn wait_for(fake: &Fake, mut args: DeployArgs, code: Code) -> Result<i32, CliError> {
            args.wait = true;
            execute(
                &fake.cloud,
                &Out::plain(),
                &args,
                code,
                None,
                Some("git@github.com:acme/web.git"),
                Pace {
                    idle: Duration::from_millis(300),
                    poll: Duration::from_millis(50),
                },
            )
            .await
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_commit_deployment_sends_the_commit_and_the_ci_run_and_no_code() {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(dir.path(), Source::Env, NORMAL).await;
            let run = ci::detect(&|name| {
                [
                    ("GITLAB_CI", "true"),
                    ("CI_PIPELINE_ID", "4512"),
                    ("CI_COMMIT_SHA", "abc1234"),
                    ("CI_COMMIT_TITLE", "Add billing"),
                ]
                .into_iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_owned())
            });
            let code = execute(
                &fake.cloud,
                &Out::plain(),
                &args(None),
                commit(),
                run,
                None,
                PACE,
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            let sent = fake.created();
            assert_eq!(
                sent[0]["body"],
                json!({"commit": "abc1234", "ci": {"provider": "gitlab", "run_id": "4512", "commit": "abc1234", "message": "Add billing"}})
            );
            assert!(fake.uploads.lock().unwrap().is_empty());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_busy_iii_cloud_gets_the_same_upload_again_after_its_retry_after() {
            let dir = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let fake = fake(dir.path(), Source::Env, Behavior { busy: 1, ..NORMAL }).await;
            let code = tokio::time::timeout(
                Duration::from_secs(20),
                wait_for(&fake, args(None), folder(project.path())),
            )
            .await
            .expect("one Retry-After of a second")
            .unwrap();
            assert_eq!(code, 0);
            let uploads = fake.uploads.lock().unwrap();
            assert_eq!(uploads.len(), 2);
            let key = |r: &Received| {
                r.head
                    .lines()
                    .find(|l| l.starts_with("idempotency-key:"))
                    .unwrap()
                    .to_owned()
            };
            assert_eq!(key(&uploads[0]), key(&uploads[1]), "one upload at most");
            assert_eq!(uploads[0].size, uploads[1].size);
            assert_eq!(fake.created()[0]["body"]["upload"], "u1");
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
                tokio::time::timeout(Duration::from_secs(20), wait_for(&fake, args, commit()))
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
            let code = wait_for(&fake, args(Some("staging")), commit())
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
            let error = wait_for(&fake, args(None), commit()).await.unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (2, "This API key was revoked.")
            );
            assert!(fake.created().is_empty());
        }

        /// An environment built by its CI, as iii cloud describes it.
        fn built_by_ci(manifest: Option<&'static str>) -> Behavior {
            Behavior {
                trigger: Some("prebuilt"),
                manifest,
                ..NORMAL
            }
        }

        async fn deploy(
            fake: &Fake,
            out: &Out,
            env: Option<&str>,
            code: Code,
        ) -> Result<i32, CliError> {
            execute(
                &fake.cloud,
                out,
                &args(env),
                code,
                None,
                Some("git@github.com:acme/web.git"),
                PACE,
            )
            .await
        }

        /// What a refusal leaves: no upload, no deployment.
        fn nothing_sent(fake: &Fake) {
            assert!(fake.uploads.lock().unwrap().is_empty());
            assert!(fake.created().is_empty());
        }

        /// The paths of the archive sent.
        fn paths(fake: &Fake) -> Vec<String> {
            sent(fake).into_iter().map(|(path, _)| path).collect()
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_environment_built_by_its_ci_gets_the_compose_file_and_lock_alone_where_it_reads_its_manifest()
         {
            let dir = tempfile::tempdir().unwrap();
            let repo = tempfile::tempdir().unwrap();
            // The environment's root directory is `api`: its manifest is `api/worker-compose.yaml`,
            // from the repository root, and the folder is `api`.
            let fake = fake(
                dir.path(),
                saved(),
                Behavior {
                    root_directory: Some("api"),
                    ..built_by_ci(Some("api/worker-compose.yaml"))
                },
            )
            .await;
            let (code, built) = built_in_repository(repo.path(), "api");
            let out = Out::plain();
            assert_eq!(deploy(&fake, &out, Some("staging"), code).await.unwrap(), 0);
            assert_eq!(
                sent(&fake),
                [
                    ("src/".to_owned(), String::new()),
                    ("src/api/".to_owned(), String::new()),
                    (
                        "src/api/worker-compose.lock".to_owned(),
                        "cloud-lock".to_owned()
                    ),
                    ("src/api/worker-compose.yaml".to_owned(), built),
                ]
            );
            let created = fake.created();
            assert_eq!(created[0]["body"]["upload"], "u1");
            assert!(created[0]["body"].get("commit").is_none());
            let lines = out.lines.lock().unwrap();
            assert_eq!(
                lines[0],
                "Deploying the build of the current folder to Acme / web / staging"
            );
            assert!(
                lines[1].starts_with(
                    "Sending the compose file and the lock built by `iii build --publish` (your source stays here): api/worker-compose.yaml and api/worker-compose.lock, "
                ),
                "{}",
                lines[1]
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn where_iii_cloud_names_no_manifest_the_two_files_go_in_the_root_directory_else_at_their_sources_paths()
         {
            // Neither a manifest nor a root directory: at the sources' paths, wherever the folder is.
            let dir = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let fake_any = fake(
                dir.path(),
                Source::Env,
                Behavior {
                    key: Key::One,
                    ..built_by_ci(None)
                },
            )
            .await;
            let (code, built) = built_folder(project.path());
            assert_eq!(
                deploy(&fake_any, &Out::plain(), None, code).await.unwrap(),
                0
            );
            assert_eq!(
                sent(&fake_any),
                [
                    ("src/".to_owned(), String::new()),
                    (
                        "src/worker-compose.lock".to_owned(),
                        "cloud-lock".to_owned()
                    ),
                    ("src/worker-compose.yaml".to_owned(), built),
                ]
            );
            assert_eq!(fake_any.created()[0]["body"]["upload"], "u1");

            // A root directory and no manifest (an older environment): in the root directory,
            // where iii cloud finds the one compose file; said by `keys.current` or by the
            // environment's settings.
            for source in [Source::Env, saved()] {
                let dir = tempfile::tempdir().unwrap();
                let repo = tempfile::tempdir().unwrap();
                let fake = fake(
                    dir.path(),
                    source,
                    Behavior {
                        root_directory: Some("api"),
                        ..built_by_ci(None)
                    },
                )
                .await;
                let (code, _) = built_in_repository(repo.path(), "api");
                assert_eq!(
                    deploy(&fake, &Out::plain(), Some("staging"), code)
                        .await
                        .unwrap(),
                    0
                );
                assert_eq!(
                    paths(&fake),
                    [
                        "src/",
                        "src/api/",
                        "src/api/worker-compose.lock",
                        "src/api/worker-compose.yaml"
                    ]
                );
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_environment_built_by_its_ci_refuses_a_commit_or_a_folder_not_built_before_sending_anything()
         {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake(
                dir.path(),
                Source::Env,
                built_by_ci(Some("worker-compose.yaml")),
            )
            .await;

            let error = deploy(&fake, &Out::plain(), None, commit())
                .await
                .unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (
                    2,
                    "environment `staging` is built by its CI and deploys what the CI sends, not a commit: drop --commit, and run `iii cloud deploy` after `iii build --publish`"
                )
            );
            nothing_sent(&fake);

            // A folder with no `.iii/cloud/` files.
            let project = tempfile::tempdir().unwrap();
            let error = deploy(&fake, &Out::plain(), None, folder(project.path()))
                .await
                .unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (
                    2,
                    "environment `staging` is built by its CI, and the current folder has no files from `iii build --publish` in .iii/cloud/: run `iii build --publish` first, then `iii cloud deploy` (in the folder of the compose file, or name it with --dir)"
                )
            );
            nothing_sent(&fake);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn files_built_from_another_compose_file_than_the_environments_are_refused() {
            let dir = tempfile::tempdir().unwrap();
            let repo = tempfile::tempdir().unwrap();
            let fake = fake(
                dir.path(),
                saved(),
                built_by_ci(Some("api/worker-compose-prod.yaml")),
            )
            .await;
            let (code, _) = built_in_repository(repo.path(), "");
            let error = deploy(&fake, &Out::plain(), Some("staging"), code)
                .await
                .unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (
                    2,
                    "environment `staging` deploys api/worker-compose-prod.yaml, but the files in .iii/cloud/ were built from worker-compose.yaml: run `iii build --publish -f worker-compose-prod.yaml` in api, then `iii cloud deploy` there"
                )
            );
            nothing_sent(&fake);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn in_a_repository_the_build_must_be_of_the_compose_file_at_the_manifests_path() {
            let repo = tempfile::tempdir().unwrap();
            let b = repo.path().join("services/b");
            project_files(&b);
            let (code, built) = built_in_repository(repo.path(), "services/a");
            // Another service's compose file of the same name.
            let dir = tempfile::tempdir().unwrap();
            let fake_b = fake(
                dir.path(),
                Source::Env,
                built_by_ci(Some("services/b/worker-compose.yaml")),
            )
            .await;
            let error = deploy(&fake_b, &Out::plain(), None, code)
                .await
                .unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (
                    2,
                    "environment `staging` deploys services/b/worker-compose.yaml, but the files in .iii/cloud/ were built from services/a/worker-compose.yaml: run `iii build --publish -f worker-compose.yaml` in services/b, then `iii cloud deploy` there"
                )
            );
            nothing_sent(&fake_b);
            // Its own.
            let dir = tempfile::tempdir().unwrap();
            let fake_a = fake(
                dir.path(),
                Source::Env,
                built_by_ci(Some("services/a/worker-compose.yaml")),
            )
            .await;
            let code = Code::Folder {
                dir: repo.path().join("services/a"),
                shown: "services/a".into(),
            };
            assert_eq!(deploy(&fake_a, &Out::plain(), None, code).await.unwrap(), 0);
            assert_eq!(
                sent(&fake_a),
                [
                    ("src/".to_owned(), String::new()),
                    ("src/services/".to_owned(), String::new()),
                    ("src/services/a/".to_owned(), String::new()),
                    (
                        "src/services/a/worker-compose.lock".to_owned(),
                        "cloud-lock".to_owned()
                    ),
                    ("src/services/a/worker-compose.yaml".to_owned(), built),
                ]
            );
        }

        /// A monorepo: environment X deploys the compose file at the repository's top, Y
        /// `services/a/worker-compose.yaml`. A CI step builds and deploys in `services/a` with X's
        /// key.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_build_in_a_folder_of_the_repository_never_replaces_the_app_at_its_top() {
            let repo = tempfile::tempdir().unwrap();
            project_files(repo.path());
            let (code, _) = built_in_repository(repo.path(), "services/a");
            let dir = tempfile::tempdir().unwrap();
            let x = fake(
                dir.path(),
                Source::Env,
                built_by_ci(Some("worker-compose.yaml")),
            )
            .await;
            let error = deploy(&x, &Out::plain(), None, code).await.unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (
                    2,
                    "environment `staging` deploys worker-compose.yaml, but the files in .iii/cloud/ were built from services/a/worker-compose.yaml: run `iii build --publish -f worker-compose.yaml` in the top of the repository, then `iii cloud deploy` there"
                )
            );
            nothing_sent(&x);

            // An environment without a branch never reads the repository: the folder is the root
            // of what it deploys, as a folder sent to `push` or `ci` is.
            let dir = tempfile::tempdir().unwrap();
            let without_branch = fake(
                dir.path(),
                Source::Env,
                Behavior {
                    no_branch: true,
                    ..built_by_ci(Some("worker-compose.yaml"))
                },
            )
            .await;
            let code = Code::Folder {
                dir: repo.path().join("services/a"),
                shown: "services/a".into(),
            };
            assert_eq!(
                deploy(&without_branch, &Out::plain(), None, code)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(
                paths(&without_branch),
                ["src/", "src/worker-compose.lock", "src/worker-compose.yaml"]
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_checkout_git_cannot_read_is_refused_before_anything_is_sent() {
            let dir = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            // A worktree's `.git` file whose repository is gone.
            let missing = project.path().join("gone");
            write(
                project.path(),
                ".git",
                &format!("gitdir: {}\n", missing.display()),
            );
            let (code, _) = built_folder(project.path());
            let fake = fake(
                dir.path(),
                Source::Env,
                built_by_ci(Some("worker-compose.yaml")),
            )
            .await;
            let error = deploy(&fake, &Out::plain(), None, code).await.unwrap_err();
            assert_eq!(error.code, 2);
            let top = std::fs::canonicalize(project.path()).unwrap();
            assert!(
                error.message.starts_with(&format!(
                    "git can't read the repository at {} (",
                    top.display()
                )) && error.message.ends_with(
                    "): fix it, then run `iii cloud deploy` again: git tells which compose file of the repository the folder holds"
                ),
                "{}",
                error.message
            );
            nothing_sent(&fake);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn push_and_ci_send_the_whole_folder_and_take_a_commit_as_before() {
            for trigger in [None, Some("push"), Some("ci")] {
                let dir = tempfile::tempdir().unwrap();
                let project = tempfile::tempdir().unwrap();
                let behavior = Behavior {
                    trigger,
                    manifest: Some("worker-compose.yaml"),
                    ..NORMAL
                };
                let fake = fake(dir.path(), Source::Env, behavior).await;
                let (code, built) = built_folder(project.path());
                let out = Out::plain();
                assert_eq!(
                    deploy(&fake, &out, None, code).await.unwrap(),
                    0,
                    "{trigger:?}"
                );
                assert_eq!(
                    sent(&fake),
                    [
                        ("src/".to_owned(), String::new()),
                        ("src/lib/".to_owned(), String::new()),
                        ("src/lib/main.ts".to_owned(), "export {}\n".to_owned()),
                        (
                            "src/worker-compose.lock".to_owned(),
                            "cloud-lock".to_owned()
                        ),
                        ("src/worker-compose.yaml".to_owned(), built),
                    ],
                    "{trigger:?}"
                );
                // An iii cloud that doesn't say how the environment deploys gets the folder,
                // with a warning.
                let mut expected =
                    vec!["Deploying the current folder to Acme / web / staging".to_owned()];
                if trigger.is_none() {
                    expected.push(
                        "warning: iii cloud didn't say how environment `staging` deploys, so the whole folder is sent, as to an environment iii cloud builds".to_owned(),
                    );
                }
                expected.push(format!(
                    "Sending 3 files ({})",
                    pack::size(fake.uploads.lock().unwrap()[0].size as u64)
                ));
                let lines = out.lines.lock().unwrap().clone();
                assert_eq!(lines[..expected.len()], expected, "{trigger:?}");
                let out = Out::plain();
                assert_eq!(deploy(&fake, &out, None, commit()).await.unwrap(), 0);
                let created = fake.created();
                assert_eq!(
                    created[1]["body"],
                    json!({"commit": "abc1234"}),
                    "{trigger:?}"
                );
                assert_eq!(fake.uploads.lock().unwrap().len(), 1, "{trigger:?}");
                // A commit sends nothing: no warning.
                assert!(
                    out.lines
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|l| !l.starts_with("warning:")),
                    "{trigger:?}"
                );
            }
        }
    }
}
