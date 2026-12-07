// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The CI run that asks for a deployment (`CiRun` of the API), from the variables its CI sets: GitHub Actions
//! (`GITHUB_ACTIONS`), GitLab CI (`GITLAB_CI`), Bitbucket Pipelines (`BITBUCKET_BUILD_NUMBER`), Jenkins
//! (`JENKINS_URL` or `JENKINS_HOME`), Azure DevOps (`TF_BUILD`), else any CI that sets `CI` (`other`, named when it
//! is a known one).
//! Outside a CI there is none.
//!
//! The values are only shown by the console, as the CI names them: trimmed, a message to its first line (its
//! subject: the API refuses a line break in it), and cut to the API's lengths (an ellipsis last). A value with a
//! control character or an invisible formatting one, which the API refuses in any field, is left out, so that the
//! deployment goes on without it. A run URL is sent only on https, without a user or password, and whole: one too
//! long to send is left out rather than cut. A commit that is not 7 to 64 hexadecimal characters (a TFVC
//! changeset) is left out.

use serde_json::{Map, Value, json};
use std::path::Path;
use std::process::{Command, Stdio};
use url::Url;

/// A run of the team's CI, as `deployments.create` takes it in `ci`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CiRun {
    pub provider: &'static str,
    pub provider_name: Option<String>,
    pub run_id: Option<String>,
    pub run_url: Option<String>,
    pub repository: Option<String>,
    pub commit: Option<String>,
    pub message: Option<String>,
    pub branch: Option<String>,
    pub author: Option<String>,
}

/// A variable of the environment, trimmed; `None` when unset or empty.
type Var<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The run of the CI this process runs in, if any.
pub fn from_env() -> Option<CiRun> {
    detect(&|name| std::env::var(name).ok())
}

/// The run that the variables `var` gives describe, if they are a CI's.
pub fn detect(var: Var) -> Option<CiRun> {
    let get = |name: &str| {
        var(name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let yes = |name: &str| get(name).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let run = if yes("GITHUB_ACTIONS") {
        github(&get)
    } else if yes("GITLAB_CI") {
        gitlab(&get)
    } else if get("BITBUCKET_BUILD_NUMBER").is_some() {
        bitbucket(&get)
    } else if get("JENKINS_URL").is_some() || get("JENKINS_HOME").is_some() {
        // JENKINS_URL is set only once the Jenkins URL is configured; JENKINS_HOME always.
        jenkins(&get)
    } else if yes("TF_BUILD") {
        azure(&get)
    } else {
        other(&get)?
    };
    Some(run.limited())
}

fn github(get: Var) -> CiRun {
    let repository = get("GITHUB_REPOSITORY");
    let run_id = get("GITHUB_RUN_ID");
    let server = get("GITHUB_SERVER_URL").unwrap_or_else(|| "https://github.com".to_owned());
    let run_url = match (&repository, &run_id) {
        (Some(repository), Some(id)) => Some(format!(
            "{}/{repository}/actions/runs/{id}",
            server.trim_end_matches('/')
        )),
        _ => None,
    };
    CiRun {
        provider: "github_actions",
        run_id,
        run_url,
        repository,
        commit: get("GITHUB_SHA"),
        // A pull request's run is on its head branch; a push's on `refs/heads/<branch>`; a tag's on none.
        branch: get("GITHUB_HEAD_REF").or_else(|| branch_of_ref(get("GITHUB_REF"))),
        // Who started this run (a re-run's may differ from the first's).
        author: get("GITHUB_TRIGGERING_ACTOR").or_else(|| get("GITHUB_ACTOR")),
        ..CiRun::default()
    }
}

fn gitlab(get: Var) -> CiRun {
    CiRun {
        provider: "gitlab",
        run_id: get("CI_PIPELINE_ID"),
        run_url: get("CI_PIPELINE_URL"),
        repository: get("CI_PROJECT_PATH"),
        commit: get("CI_COMMIT_SHA"),
        // The subject; the whole message where an old GitLab does not give it (cut to its first line).
        message: get("CI_COMMIT_TITLE").or_else(|| get("CI_COMMIT_MESSAGE")),
        // A branch pipeline's, else a merge request pipeline's source branch; a tag pipeline has none.
        branch: get("CI_COMMIT_BRANCH").or_else(|| get("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME")),
        author: get("GITLAB_USER_NAME").or_else(|| get("GITLAB_USER_LOGIN")),
        ..CiRun::default()
    }
}

/// Bitbucket gives no URL of the run, made from the repository and the build number, and no name of who started
/// it (only a UUID).
fn bitbucket(get: Var) -> CiRun {
    let repository = get("BITBUCKET_REPO_FULL_NAME").or_else(|| {
        Some(format!(
            "{}/{}",
            get("BITBUCKET_WORKSPACE")?,
            get("BITBUCKET_REPO_SLUG")?
        ))
    });
    let run_id = get("BITBUCKET_BUILD_NUMBER");
    let run_url = match (&repository, &run_id) {
        (Some(repository), Some(number)) => Some(format!(
            "https://bitbucket.org/{repository}/pipelines/results/{number}"
        )),
        _ => None,
    };
    CiRun {
        provider: "bitbucket",
        run_id,
        run_url,
        repository,
        commit: get("BITBUCKET_COMMIT"),
        branch: get("BITBUCKET_BRANCH"),
        ..CiRun::default()
    }
}

/// Jenkins itself, its Git plugin (`GIT_*`), multibranch pipelines (`BRANCH_NAME`, `CHANGE_*`) and the Build User
/// Vars plugin (`BUILD_USER`).
fn jenkins(get: Var) -> CiRun {
    CiRun {
        provider: "jenkins",
        run_id: get("BUILD_NUMBER"),
        run_url: get("BUILD_URL"),
        repository: get("GIT_URL").and_then(|url| repository_of_url(&url)),
        commit: get("GIT_COMMIT"),
        // A pull request's source branch, the multibranch job's branch, else the Git plugin's, which names
        // the remote (`origin/main`).
        branch: get("CHANGE_BRANCH")
            .or_else(|| get("BRANCH_NAME"))
            .or_else(|| get("GIT_LOCAL_BRANCH"))
            .or_else(|| get("GIT_BRANCH").map(|b| without_remote(&b))),
        author: get("BUILD_USER")
            .or_else(|| get("CHANGE_AUTHOR_DISPLAY_NAME"))
            .or_else(|| get("CHANGE_AUTHOR")),
        ..CiRun::default()
    }
}

/// Azure DevOps gives no URL of the run's page: it is the organization's, the project and the build's id.
fn azure(get: Var) -> CiRun {
    let run_id = get("BUILD_BUILDID");
    let run_url = (|| {
        let (project, id) = (get("SYSTEM_TEAMPROJECT")?, run_id.as_deref()?);
        let mut url = Url::parse(&get("SYSTEM_COLLECTIONURI")?).ok()?;
        url.path_segments_mut().ok()?.pop_if_empty().extend([
            project.as_str(),
            "_build",
            "results",
        ]);
        url.query_pairs_mut().append_pair("buildId", id);
        Some(url.to_string())
    })();
    CiRun {
        provider: "azure_devops",
        run_id,
        run_url,
        repository: get("BUILD_REPOSITORY_NAME"),
        commit: get("BUILD_SOURCEVERSION"),
        message: get("BUILD_SOURCEVERSIONMESSAGE"),
        // A pull request's source branch, else the run's; a tag or a pull request merge ref has none.
        branch: get("SYSTEM_PULLREQUEST_SOURCEBRANCH")
            .map(|b| {
                b.strip_prefix("refs/heads/")
                    .map_or(b.clone(), str::to_owned)
            })
            .filter(|b| !b.starts_with("refs/"))
            .or_else(|| branch_of_ref(get("BUILD_SOURCEBRANCH"))),
        author: get("BUILD_REQUESTEDFOR"),
        ..CiRun::default()
    }
}

/// Other CIs known by a variable of their own, for `provider_name`.
const NAMED: &[(&str, &str)] = &[
    ("BUILDKITE", "Buildkite"),
    ("CIRCLECI", "CircleCI"),
    ("TRAVIS", "Travis CI"),
    ("DRONE", "Drone"),
    ("SEMAPHORE", "Semaphore"),
    ("APPVEYOR", "AppVeyor"),
    ("CF_BUILD_ID", "Codefresh"),
    ("TEAMCITY_VERSION", "TeamCity"),
    ("CODEBUILD_BUILD_ID", "AWS CodeBuild"),
];

/// Any CI that sets `CI` (to anything but false), or one of `NAMED` (TeamCity and AWS CodeBuild don't set `CI`).
fn other(get: Var) -> Option<CiRun> {
    let set = |name: &str| {
        get(name).is_some_and(|v| !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no"))
    };
    let name = NAMED
        .iter()
        .find(|(var, _)| set(var))
        .map(|(_, name)| (*name).to_owned())
        .or_else(|| (get("CI").as_deref() == Some("woodpecker")).then(|| "Woodpecker".to_owned()));
    (set("CI") || name.is_some()).then(|| CiRun {
        provider: "other",
        provider_name: name,
        ..CiRun::default()
    })
}

/// `refs/heads/main` is `main`; a tag's or a pull request's ref is no branch.
fn branch_of_ref(reference: Option<String>) -> Option<String> {
    reference?
        .strip_prefix("refs/heads/")
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
}

/// The Git plugin's `origin/main` (or `refs/remotes/origin/main`) is `main`.
fn without_remote(branch: &str) -> String {
    let branch = branch.strip_prefix("refs/remotes/").unwrap_or(branch);
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    branch.strip_prefix("origin/").unwrap_or(branch).to_owned()
}

/// `acme/orders-api` of `https://user:token@git.example.com/acme/orders-api.git`, `git@host:acme/orders-api.git`
/// or `ssh://git@host:22/acme/orders-api`: the path, never a credential.
fn repository_of_url(url: &str) -> Option<String> {
    let path = if url.contains("://") {
        Url::parse(url).ok()?.path().to_owned()
    } else if let Some((_, path)) = url.split_once(':') {
        path.to_owned()
    } else {
        url.to_owned()
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!path.is_empty()).then(|| path.to_owned())
}

impl CiRun {
    /// Within the API's limits: cut text, a commit that is one, a run URL on https.
    fn limited(mut self) -> Self {
        self.provider_name = cut(self.provider_name, 64);
        self.run_id = cut(self.run_id, 128);
        self.repository = cut(self.repository, 255);
        self.branch = cut(self.branch, 255);
        self.author = cut(self.author, 255);
        self.message = subject_of(self.message);
        self.commit = self
            .commit
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()));
        self.run_url = self.run_url.and_then(|url| https(&url));
        self
    }

    /// `ci` of `deployments.create`: what is known.
    pub fn json(&self) -> Value {
        let mut run = Map::new();
        run.insert("provider".to_owned(), json!(self.provider));
        for (key, value) in [
            ("provider_name", &self.provider_name),
            ("run_id", &self.run_id),
            ("run_url", &self.run_url),
            ("repository", &self.repository),
            ("commit", &self.commit),
            ("message", &self.message),
            ("branch", &self.branch),
            ("author", &self.author),
        ] {
            if let Some(value) = value {
                run.insert(key.to_owned(), json!(value));
            }
        }
        Value::Object(run)
    }

    /// The CI as the console names it.
    pub fn name(&self) -> &str {
        match self.provider {
            "github_actions" => "GitHub Actions",
            "gitlab" => "GitLab CI",
            "bitbucket" => "Bitbucket Pipelines",
            "jenkins" => "Jenkins",
            "azure_devops" => "Azure DevOps",
            _ => self.provider_name.as_deref().unwrap_or("a CI"),
        }
    }

    /// `From GitLab CI, run 1873422901 (main, 3f9a1c2)`.
    pub fn line(&self) -> String {
        let mut line = format!("From {}", self.name());
        if let Some(id) = &self.run_id {
            line.push_str(&format!(", run {id}"));
        }
        let at: Vec<&str> = [
            self.branch.as_deref(),
            self.commit.as_deref().map(|c| &c[..7]),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !at.is_empty() {
            line.push_str(&format!(" ({})", at.join(", ")));
        }
        line
    }

    /// The commit's subject from git in `dir` when the CI did not give it.
    pub fn read_message(&mut self, dir: &Path) {
        if self.message.is_some() {
            return;
        }
        if let Some(commit) = &self.commit {
            self.message = subject_of(subject(dir, commit));
        }
    }
}

/// `value` trimmed, at most `max` characters (the last an ellipsis when cut); `None` when empty, or when what is
/// left has a character the API refuses ([`hidden`]).
fn cut(value: Option<String>, max: usize) -> Option<String> {
    let value = value?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let value = if value.chars().count() <= max {
        value.to_owned()
    } else {
        let mut cut: String = value.chars().take(max - 1).collect();
        cut.push('…');
        cut
    };
    (!value.chars().any(hidden)).then_some(value)
}

/// A commit message's subject, as `ci.message` takes it: its first line, cut at any line break (a carriage
/// return, a vertical tab, a form feed, a next line, a line or paragraph separator as well as a line feed).
fn subject_of(message: Option<String>) -> Option<String> {
    let message = message?;
    let first = message
        .trim_start()
        .split([
            '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .next()
        .map(str::to_owned);
    cut(first, 240)
}

/// A character the API refuses in any field of a CI run, because it is not seen as itself where the run is shown:
/// a control character (a line break or a tab included), or an invisible formatting one (Unicode Cf: the
/// bidirectional overrides and isolates, zero-width spaces, a byte order mark, tag characters). The zero-width
/// joiner and non-joiner (U+200D, U+200C) are Cf too, and are kept: emoji sequences and several scripts need them.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            u32::from(c),
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B
                | 0x200E..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x2064
                | 0x2066..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
        )
}

/// An https URL without a user or password, whole, at most 2048 characters.
fn https(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw).ok()?;
    if url.scheme() != "https" || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let url = String::from(url);
    (url.chars().count() <= 2048).then_some(url)
}

/// The first line of the message of `commit` (hexadecimal, checked), as git in `dir` reads it; `None` without git,
/// outside a repository, or for a commit it doesn't have (a shallow clone has the one it checked out).
fn subject(dir: &Path, commit: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["log", "-1", "--format=%s", commit, "--"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    text.lines().next().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn detect_in(vars: &[(&str, &str)]) -> Option<CiRun> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        detect(&|name| vars.get(name).cloned())
    }

    fn some(value: &str) -> Option<String> {
        Some(value.to_owned())
    }

    const SHA: &str = "3f9a1c27e4b8d6f0a5c2e9b7d1f4a8c3e6b0d2f5";

    #[test]
    fn outside_a_ci_there_is_no_run() {
        assert_eq!(detect_in(&[]), None);
        assert_eq!(detect_in(&[("CI", "false"), ("HOME", "/home/me")]), None);
        assert_eq!(detect_in(&[("GITHUB_ACTIONS", "false")]), None);
    }

    #[test]
    fn github_actions() {
        let push = [
            ("CI", "true"),
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_SERVER_URL", "https://github.com"),
            ("GITHUB_REPOSITORY", "acme/orders-api"),
            ("GITHUB_RUN_ID", "1658821493"),
            ("GITHUB_SHA", SHA),
            ("GITHUB_REF", "refs/heads/main"),
            ("GITHUB_REF_NAME", "main"),
            ("GITHUB_ACTOR", "octocat"),
            ("GITHUB_TRIGGERING_ACTOR", "hubot"),
        ];
        let run = detect_in(&push).unwrap();
        assert_eq!(
            run,
            CiRun {
                provider: "github_actions",
                run_id: some("1658821493"),
                run_url: some("https://github.com/acme/orders-api/actions/runs/1658821493"),
                repository: some("acme/orders-api"),
                commit: some(SHA),
                branch: some("main"),
                author: some("hubot"),
                ..CiRun::default()
            }
        );
        assert_eq!(
            run.line(),
            "From GitHub Actions, run 1658821493 (main, 3f9a1c2)"
        );

        // A pull request's run is on its head branch; a tag's on none.
        let mut pull = push.to_vec();
        pull.extend([
            ("GITHUB_REF", "refs/pull/12/merge"),
            ("GITHUB_HEAD_REF", "fix/refunds"),
        ]);
        assert_eq!(detect_in(&pull).unwrap().branch, some("fix/refunds"));
        let mut tag = push.to_vec();
        tag.push(("GITHUB_REF", "refs/tags/v1.2.0"));
        assert_eq!(detect_in(&tag).unwrap().branch, None);
    }

    #[test]
    fn gitlab_ci() {
        let vars = [
            ("CI", "true"),
            ("GITLAB_CI", "true"),
            ("CI_PIPELINE_ID", "1873422901"),
            (
                "CI_PIPELINE_URL",
                "https://gitlab.com/acme/orders-api/-/pipelines/1873422901",
            ),
            ("CI_PROJECT_PATH", "acme/orders-api"),
            ("CI_COMMIT_SHA", SHA),
            ("CI_COMMIT_TITLE", "Add refunds worker"),
            ("CI_COMMIT_BRANCH", "main"),
            ("GITLAB_USER_NAME", "Ana Souza"),
            ("GITLAB_USER_LOGIN", "ana"),
        ];
        let run = detect_in(&vars).unwrap();
        // The example of deployments.create in the contract.
        assert_eq!(
            run.json(),
            json!({
                "provider": "gitlab",
                "run_id": "1873422901",
                "run_url": "https://gitlab.com/acme/orders-api/-/pipelines/1873422901",
                "repository": "acme/orders-api",
                "commit": SHA,
                "message": "Add refunds worker",
                "branch": "main",
                "author": "Ana Souza"
            })
        );
        // A merge request pipeline: its source branch.
        let mut mr: Vec<_> = vars
            .iter()
            .filter(|(k, _)| *k != "CI_COMMIT_BRANCH")
            .copied()
            .collect();
        mr.push(("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME", "fix/refunds"));
        assert_eq!(detect_in(&mr).unwrap().branch, some("fix/refunds"));
        // A self-managed GitLab on http: no URL.
        let mut http = vars.to_vec();
        http.push((
            "CI_PIPELINE_URL",
            "http://gitlab.internal/acme/orders-api/-/pipelines/7",
        ));
        assert_eq!(detect_in(&http).unwrap().run_url, None);
    }

    #[test]
    fn bitbucket_pipelines_url_is_made_from_the_repository_and_the_build() {
        let run = detect_in(&[
            ("CI", "true"),
            ("BITBUCKET_BUILD_NUMBER", "42"),
            ("BITBUCKET_REPO_FULL_NAME", "acme/orders-api"),
            ("BITBUCKET_COMMIT", SHA),
            ("BITBUCKET_BRANCH", "main"),
            (
                "BITBUCKET_STEP_TRIGGERER_UUID",
                "{5f0a1b2c-0000-4000-8000-000000000000}",
            ),
        ])
        .unwrap();
        assert_eq!(
            run,
            CiRun {
                provider: "bitbucket",
                run_id: some("42"),
                run_url: some("https://bitbucket.org/acme/orders-api/pipelines/results/42"),
                repository: some("acme/orders-api"),
                commit: some(SHA),
                branch: some("main"),
                ..CiRun::default()
            }
        );
        let run = detect_in(&[
            ("BITBUCKET_BUILD_NUMBER", "43"),
            ("BITBUCKET_WORKSPACE", "acme"),
            ("BITBUCKET_REPO_SLUG", "orders-api"),
        ])
        .unwrap();
        assert_eq!(run.repository, some("acme/orders-api"));
    }

    #[test]
    fn jenkins_branches_lose_their_remote_and_urls_their_credentials() {
        let vars = [
            ("JENKINS_URL", "https://jenkins.acme.dev/"),
            ("BUILD_NUMBER", "153"),
            ("BUILD_URL", "https://jenkins.acme.dev/job/orders-api/153/"),
            (
                "GIT_URL",
                "https://bot:s3cret@git.acme.dev/acme/orders-api.git",
            ),
            ("GIT_COMMIT", SHA),
            ("GIT_BRANCH", "origin/main"),
            ("BUILD_USER", "Ana Souza"),
        ];
        let run = detect_in(&vars).unwrap();
        assert_eq!(
            run,
            CiRun {
                provider: "jenkins",
                run_id: some("153"),
                run_url: some("https://jenkins.acme.dev/job/orders-api/153/"),
                repository: some("acme/orders-api"),
                commit: some(SHA),
                branch: some("main"),
                author: some("Ana Souza"),
                ..CiRun::default()
            }
        );
        assert!(!format!("{:?}", run.json()).contains("s3cret"));
        // A multibranch pipeline's pull request: its source branch, its author.
        let mut pr = vars.to_vec();
        pr.retain(|(k, _)| *k != "BUILD_USER");
        pr.extend([
            ("BRANCH_NAME", "PR-12"),
            ("CHANGE_BRANCH", "fix/refunds"),
            ("CHANGE_AUTHOR", "ana"),
        ]);
        let run = detect_in(&pr).unwrap();
        assert_eq!((run.branch, run.author), (some("fix/refunds"), some("ana")));
        // A Jenkins whose URL is not configured: no JENKINS_URL, no BUILD_URL.
        let unconfigured = [
            ("JENKINS_HOME", "/var/jenkins_home"),
            ("BUILD_NUMBER", "154"),
        ];
        let run = detect_in(&unconfigured).unwrap();
        assert_eq!((run.provider, run.run_url), ("jenkins", None));
        // A Jenkins on http: no URL.
        let mut http = vars.to_vec();
        http.push(("BUILD_URL", "http://jenkins:8080/job/orders-api/153/"));
        assert_eq!(detect_in(&http).unwrap().run_url, None);

        for (url, path) in [
            ("git@github.com:acme/orders-api.git", "acme/orders-api"),
            (
                "ssh://git@git.acme.dev:2222/acme/orders-api",
                "acme/orders-api",
            ),
            (
                "https://git.acme.dev/scm/acme/orders-api.git/",
                "scm/acme/orders-api",
            ),
        ] {
            assert_eq!(repository_of_url(url).as_deref(), Some(path), "{url}");
        }
        for (branch, plain) in [
            ("origin/main", "main"),
            ("refs/remotes/origin/release/1.2", "release/1.2"),
            ("main", "main"),
        ] {
            assert_eq!(without_remote(branch), plain);
        }
    }

    #[test]
    fn azure_devops_url_is_made_from_the_organization_project_and_build() {
        let vars = [
            ("TF_BUILD", "True"),
            ("BUILD_BUILDID", "1430"),
            ("SYSTEM_COLLECTIONURI", "https://dev.azure.com/fabrikam/"),
            ("SYSTEM_TEAMPROJECT", "Orders API"),
            ("BUILD_REPOSITORY_NAME", "orders-api"),
            ("BUILD_SOURCEVERSION", SHA),
            ("BUILD_SOURCEVERSIONMESSAGE", "Add refunds worker"),
            ("BUILD_SOURCEBRANCH", "refs/heads/feature/refunds"),
            ("BUILD_SOURCEBRANCHNAME", "refunds"),
            ("BUILD_REQUESTEDFOR", "Ana Souza"),
        ];
        let run = detect_in(&vars).unwrap();
        assert_eq!(
            run,
            CiRun {
                provider: "azure_devops",
                run_id: some("1430"),
                run_url: some(
                    "https://dev.azure.com/fabrikam/Orders%20API/_build/results?buildId=1430"
                ),
                repository: some("orders-api"),
                commit: some(SHA),
                message: some("Add refunds worker"),
                branch: some("feature/refunds"),
                author: some("Ana Souza"),
                ..CiRun::default()
            }
        );
        let mut pr = vars.to_vec();
        pr.extend([
            ("BUILD_SOURCEBRANCH", "refs/pull/7/merge"),
            ("SYSTEM_PULLREQUEST_SOURCEBRANCH", "refs/heads/fix/refunds"),
        ]);
        assert_eq!(detect_in(&pr).unwrap().branch, some("fix/refunds"));
        // TFVC: a changeset is not a commit.
        let mut tfvc = vars.to_vec();
        tfvc.push(("BUILD_SOURCEVERSION", "1234"));
        assert_eq!(detect_in(&tfvc).unwrap().commit, None);
    }

    #[test]
    fn any_other_ci_is_other_named_when_known() {
        assert_eq!(
            detect_in(&[("CI", "true")]).unwrap(),
            CiRun {
                provider: "other",
                ..CiRun::default()
            }
        );
        let run = detect_in(&[("CI", "true"), ("BUILDKITE", "true")]).unwrap();
        assert_eq!(
            (run.provider, run.provider_name.as_deref()),
            ("other", Some("Buildkite"))
        );
        assert_eq!(run.line(), "From Buildkite");
        assert_eq!(
            run.json(),
            json!({"provider": "other", "provider_name": "Buildkite"})
        );
        // TeamCity does not set CI.
        let run = detect_in(&[("TEAMCITY_VERSION", "2025.03")]).unwrap();
        assert_eq!(run.provider_name.as_deref(), Some("TeamCity"));
        assert_eq!(
            detect_in(&[("CI", "woodpecker")])
                .unwrap()
                .provider_name
                .as_deref(),
            Some("Woodpecker")
        );
        assert_eq!(detect_in(&[("CI", "1")]).unwrap().line(), "From a CI");
    }

    #[test]
    fn values_are_cut_to_the_api_s_lengths_and_urls_are_https_only() {
        let long = "é".repeat(300);
        let run = detect_in(&[
            ("GITLAB_CI", "true"),
            ("CI_PIPELINE_ID", &"9".repeat(200)),
            ("CI_PROJECT_PATH", &long),
            ("CI_COMMIT_BRANCH", &long),
            ("GITLAB_USER_NAME", &long),
            ("CI_COMMIT_TITLE", &format!("{long}\n\nThe body.")),
            ("CI_COMMIT_SHA", "NOT-A-SHA"),
            (
                "CI_PIPELINE_URL",
                &format!("https://gitlab.com/{}", "a".repeat(2100)),
            ),
        ])
        .unwrap();
        for (value, max) in [
            (&run.run_id, 128),
            (&run.repository, 255),
            (&run.branch, 255),
            (&run.author, 255),
            (&run.message, 240),
        ] {
            let value = value.as_deref().unwrap();
            assert_eq!(value.chars().count(), max, "{value}");
            assert!(value.ends_with('…'));
        }
        assert_eq!((run.commit, run.run_url), (None, None));
        // Upper case is a commit still; a user and a password never go.
        let run = detect_in(&[
            ("GITLAB_CI", "true"),
            ("CI_COMMIT_SHA", "ABCDEF1"),
            (
                "CI_PIPELINE_URL",
                "https://ci:token@gitlab.example.com/a/b/-/pipelines/1",
            ),
        ])
        .unwrap();
        assert_eq!(run.commit, some("abcdef1"));
        assert_eq!(
            run.run_url,
            some("https://gitlab.example.com/a/b/-/pipelines/1")
        );
        for url in [
            "http://gitlab.example.com/a",
            "ftp://gitlab.example.com/a",
            "javascript:alert(1)",
            "gitlab.example.com/a",
            "",
        ] {
            assert_eq!(https(url), None, "{url}");
        }
    }

    #[test]
    fn a_message_is_sent_as_its_subject_whatever_breaks_its_lines() {
        // Azure DevOps gives the whole message; an old GitLab only the whole message.
        for (vars, provider) in [
            (
                vec![
                    ("TF_BUILD", "True"),
                    (
                        "BUILD_SOURCEVERSIONMESSAGE",
                        "Add refunds worker\r\n\r\nWith a body.",
                    ),
                ],
                "azure_devops",
            ),
            (
                vec![
                    ("GITLAB_CI", "true"),
                    (
                        "CI_COMMIT_MESSAGE",
                        "Add refunds worker\n\nWith a body.\nAnd more.",
                    ),
                ],
                "gitlab",
            ),
        ] {
            let run = detect_in(&vars).unwrap();
            assert_eq!(run.provider, provider);
            assert_eq!(run.message, some("Add refunds worker"), "{provider}");
        }
        for message in [
            "Add refunds worker\rWith a body.",
            "Add refunds worker\u{2028}With a body.",
            "Add refunds worker\u{2029}With a body.",
            "Add refunds worker\u{85}With a body.",
            "Add refunds worker\u{0B}With a body.",
            "Add refunds worker\u{0C}With a body.",
            "\n\n  Add refunds worker  \nWith a body.",
        ] {
            assert_eq!(
                subject_of(Some(message.to_owned())),
                some("Add refunds worker"),
                "{message:?}"
            );
        }
        // The title GitLab gives wins over its whole message.
        let run = detect_in(&[
            ("GITLAB_CI", "true"),
            ("CI_COMMIT_TITLE", "Add refunds worker"),
            ("CI_COMMIT_MESSAGE", "Something else\n\nWith a body."),
        ])
        .unwrap();
        assert_eq!(run.message, some("Add refunds worker"));
        assert_eq!(subject_of(Some("\n\n".to_owned())), None);
    }

    #[test]
    fn a_value_with_a_character_the_api_refuses_is_left_out() {
        let refused = [
            "\t",
            "\u{0}",
            "\u{1B}",
            "\u{7F}",
            "\u{9B}",
            "\u{AD}",
            "\u{200B}",
            "\u{200E}",
            "\u{202E}",
            "\u{2066}",
            "\u{2069}",
            "\u{FEFF}",
            "\u{E0041}",
        ];
        for c in refused {
            let value = format!("main{c}x");
            let run = detect_in(&[
                ("GITLAB_CI", "true"),
                ("CI_PIPELINE_ID", &value),
                ("CI_PROJECT_PATH", &value),
                ("CI_COMMIT_BRANCH", &value),
                ("CI_COMMIT_TITLE", &value),
                ("GITLAB_USER_NAME", &value),
                ("CI_COMMIT_SHA", SHA),
            ])
            .unwrap();
            assert_eq!(
                run,
                CiRun {
                    provider: "gitlab",
                    commit: some(SHA),
                    ..CiRun::default()
                },
                "{c:?}"
            );
        }
        // The zero-width joiner and non-joiner are kept, as the API keeps them; so is any visible character.
        for kept in [
            "\u{645}\u{6CC}\u{200C}\u{62E}\u{648}\u{627}\u{647}\u{645}",
            "\u{1F469}\u{200D}\u{1F4BB} deploys",
            "José Ñúñez 李",
        ] {
            let run = detect_in(&[("GITLAB_CI", "true"), ("GITLAB_USER_NAME", kept)]).unwrap();
            assert_eq!(run.author, some(kept));
        }
        // A refused character past the cut is gone with it.
        let long = format!("{}\u{202E}", "a".repeat(300));
        assert_eq!(cut(Some(long), 255).map(|v| v.chars().count()), Some(255));
        // A URL is sent as the URL parser writes it, never with such a character.
        assert_eq!(
            https("https://ci.example/a\u{202E}b c"),
            some("https://ci.example/a%E2%80%AEb%20c")
        );
    }

    #[test]
    fn a_commit_s_subject_comes_from_git_when_the_ci_does_not_give_it() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args([
                    "-c",
                    "user.name=CI",
                    "-c",
                    "user.email=ci@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
        };
        // No git on this machine: nothing to check.
        let Ok(init) = git(&["init", "-q"]) else {
            return;
        };
        assert!(init.status.success());
        std::fs::write(dir.path().join("a.ts"), "a").unwrap();
        assert!(git(&["add", "."]).unwrap().status.success());
        assert!(
            git(&["commit", "-q", "-m", "Add refunds worker\n\nWith a body."])
                .unwrap()
                .status
                .success()
        );
        let head = String::from_utf8(git(&["rev-parse", "HEAD"]).unwrap().stdout).unwrap();
        let mut run = CiRun {
            provider: "bitbucket",
            commit: some(head.trim()),
            ..CiRun::default()
        };
        run.read_message(dir.path());
        assert_eq!(run.message, some("Add refunds worker"));

        // Outside a repository, or a commit it lacks: none.
        let mut run = CiRun {
            provider: "bitbucket",
            commit: some(SHA),
            ..CiRun::default()
        };
        run.read_message(dir.path());
        assert_eq!(run.message, None);
        let elsewhere = tempfile::tempdir().unwrap();
        run.read_message(elsewhere.path());
        assert_eq!(run.message, None);
    }
}
