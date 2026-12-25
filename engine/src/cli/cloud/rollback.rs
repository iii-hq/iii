// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud rollback`: the console's Roll back. The deployment is the one named by its number,
//! else the newest one before the current one that iii cloud can roll back to: the environment's
//! deployments (`cloud::deployments::list`), and the preview of each Ready one before the current
//! one (`cloud::deployments::rollback_preview`) until iii cloud accepts one. The preview is printed
//! and confirmed, then `cloud::deployments::rollback` starts the rollback: a new deployment,
//! followed as `deploy` follows one. Where it acts is found as `deploy` finds it.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use clap::Args;
use serde_json::{Value, json};

use super::deploy::{Ask, Follow, PACE, Pace, Target, duration, resolve, started};
use super::out::{Out, Paint};
use super::{CliError, Cloud, CloudUrlArgs, api_error, git, http_answer, retrying};

#[derive(Args, Debug, Clone)]
pub struct RollbackArgs {
    /// The deployment to roll back to, by its number (45 or #45) [default: the newest deployment
    /// before the current one that iii cloud can roll back to]
    #[arg(value_name = "DEPLOYMENT", value_parser = number)]
    pub deployment: Option<u64>,

    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// The environment to roll back, by name (`production`, `staging`...). With an API key, only
    /// for a key of several environments: a key of one names it.
    #[arg(long, value_name = "NAME")]
    pub env: Option<String>,

    /// The project, by name. Default: the project of this repository's `origin` remote.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,

    /// The team, by slug or id. Default: your only team.
    #[arg(long, value_name = "SLUG|ID")]
    pub team: Option<String>,

    /// Follow the rollback, one line per stage, until it is live, fails or needs your action.
    #[arg(long)]
    pub wait: bool,

    /// How long --wait follows the rollback, such as 90s, 30m or 1h30m.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "30m",
        value_parser = duration,
        requires = "wait"
    )]
    pub timeout: Duration,

    /// Print the result as JSON on stdout (`url`, `deployment`, `target`, and `timed_out` on a
    /// timeout; with --preview, the preview); the preview and the progress lines go to stderr.
    /// Needs --yes, or --preview.
    #[arg(long)]
    pub json: bool,

    /// Roll back without asking: needed without a terminal (in CI) and with --json.
    #[arg(long, conflicts_with = "preview")]
    pub yes: bool,

    /// Only show what the rollback would bring back and what stays, then stop: nothing is rolled
    /// back, and a key needs only the `read` permission.
    #[arg(long, conflicts_with = "wait")]
    pub preview: bool,
}

impl RollbackArgs {
    /// Where the rollback happens, as the command line asks, and what an API key needs for it.
    fn ask(&self) -> Ask<'_> {
        let read = (
            "read",
            "to find the deployment to roll back to and preview the rollback",
        );
        Ask {
            env: self.env.as_deref(),
            project: self.project.as_deref(),
            team: self.team.as_deref(),
            action: "roll back",
            needs: if self.preview {
                vec![read]
            } else {
                vec![("deploy", "to roll back"), read]
            },
        }
    }
}

/// A deployment's number as people write it: `45` or `#45`.
pub(super) fn number(raw: &str) -> Result<u64, String> {
    let text = raw.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    match digits.parse::<u64>() {
        Ok(n) if n > 0 && digits.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => Err("a deployment is its number, such as 45 or #45".to_owned()),
    }
}

/// Whether the rollback is asked about on the terminal: not with --yes. Without a terminal (in
/// CI), or with --json, nobody can be asked, so --yes is required.
fn asks(yes: bool, json: bool, terminal: bool) -> Result<bool, CliError> {
    if yes {
        Ok(false)
    } else if json {
        Err(CliError::usage(
            "--json can't ask you to confirm the rollback: pass --yes to roll back",
        ))
    } else if !terminal {
        Err(CliError::usage(
            "no terminal to ask you to confirm the rollback on (as in CI): pass --yes to roll back",
        ))
    } else {
        Ok(true)
    }
}

pub async fn run(args: &RollbackArgs) -> Result<i32, CliError> {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // Refused before the first call to iii cloud. A preview asks nothing.
    let asks = !args.preview && asks(args.yes, args.json, terminal)?;
    let out = Out::from_env(args.json);
    let remote = git(Path::new("."), &["remote", "get-url", "origin"]);
    let cloud = Cloud::connect(&args.cloud.cloud_url, args.env.as_deref()).await?;
    let ask: Option<&dyn Fn(&str) -> bool> = asks.then_some(&on_terminal);
    execute(&cloud, &out, args, remote.as_deref(), ask, PACE).await
}

/// Asks `question` on the terminal: yes for `y` or `yes`.
fn on_terminal(question: &str) -> bool {
    {
        let mut stdout = std::io::stdout().lock();
        let _ = write!(stdout, "{question} [y/N] ");
        let _ = stdout.flush();
    }
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok()
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The calls to iii cloud: where, the deployment to roll back to and its preview, the
/// confirmation (`ask`; `None` with --yes), then the rollback, followed as a deployment is.
async fn execute(
    cloud: &Cloud,
    out: &Out,
    args: &RollbackArgs,
    remote: Option<&str>,
    ask: Option<&dyn Fn(&str) -> bool>,
    pace: Pace,
) -> Result<i32, CliError> {
    let target = resolve(cloud, &args.ask(), remote).await?;
    let (deployment, preview) = match args.deployment {
        Some(n) => {
            let deployment = numbered(cloud, &target, n).await?;
            let id = deployment["id"].as_str().unwrap_or_default().to_owned();
            match preview(cloud, &target, &id).await? {
                Ok(preview) => (deployment, preview),
                Err(refused) => return Err(CliError::usage(refused.said())),
            }
        }
        None => earliest(cloud, out, &target).await?,
    };
    let (Some(id), Some(to)) = (
        preview["target"]["id"].as_str().map(str::to_owned),
        preview["target"]["number"].as_u64(),
    ) else {
        return Err(CliError::failed(
            "iii cloud sent an unexpected `rollback_preview` answer: check --cloud-url, it is the address of iii cloud",
        ));
    };
    for line in preview_lines(out, &target, &deployment, &preview) {
        out.line(&line);
    }
    if args.preview {
        out.json(&json!({
            "target": preview["target"],
            "returns": preview["returns"],
            "stays": preview["stays"],
            "side_effects": preview["side_effects"],
            "queue": preview["queue"],
        }));
        out.line(&format!(
            "Nothing was rolled back. To roll back: iii cloud rollback {to} --env {}",
            target.environment_name
        ));
        return Ok(0);
    }
    if let Some(ask) = ask
        && !ask(&format!("Roll back {} to #{to}?", target.environment_name))
    {
        out.line("Not rolled back: nothing changed.");
        return Ok(1);
    }
    let input = json!({
        "team_id": target.team_id,
        "environment_id": target.environment_id,
        "deployment_id": id,
        "idempotency_key": uuid::Uuid::new_v4().to_string(),
    });
    let created = match cloud
        .once("deployments::rollback", input, Duration::from_secs(60))
        .await
    {
        Ok(created) => created,
        Err(error) => return Err(rollback_refusal(cloud, &target, &id, error).await),
    };
    let follow = Follow {
        wait: args.wait.then_some(args.timeout),
        // Nothing to approve with the request: a rollback is not planned before it runs.
        confirmed: true,
        pace,
    };
    let result = json!({ "target": preview["target"] });
    started(cloud, out, &target, created, Some(to), result, follow).await
}

/// The error of a refused `deployments.rollback`. The target may have changed since its preview
/// (it became the current one, or lost its images): iii cloud then refuses it with a 409
/// `CONFLICT`, as it refuses a stopped environment, so the preview, asked again, tells them apart.
/// A target it now refuses exits 2, as a refused preview does; the rest is the API's error.
async fn rollback_refusal(
    cloud: &Cloud,
    target: &Target,
    id: &str,
    error: iii_sdk::Error,
) -> CliError {
    let conflict = matches!(http_answer(&error), Some((404 | 409, _)));
    let error = api_error(error);
    if conflict && let Ok(Err(_)) = preview(cloud, target, id).await {
        return CliError::usage(error.message);
    }
    error
}

/// One page of the environment's deployments, newest first, and the cursor of the next one.
pub(super) async fn page(
    cloud: &Cloud,
    target: &Target,
    cursor: Option<&str>,
) -> Result<(Vec<Value>, Option<String>), CliError> {
    let mut input = json!({ "team_id": target.team_id, "environment_id": target.environment_id });
    if let Some(cursor) = cursor {
        input["cursor"] = json!(cursor);
    }
    let mut answer = cloud.call_retrying("deployments::list", input).await?;
    let Value::Array(deployments) = answer["deployments"].take() else {
        return Err(CliError::failed(
            "iii cloud sent an unexpected `deployments` answer",
        ));
    };
    Ok((
        deployments,
        answer["next_cursor"].as_str().map(str::to_owned),
    ))
}

/// Deployment #`n` of the environment, from its list.
pub(super) async fn numbered(cloud: &Cloud, target: &Target, n: u64) -> Result<Value, CliError> {
    let mut cursor: Option<String> = None;
    loop {
        let (deployments, next) = page(cloud, target, cursor.as_deref()).await?;
        if let Some(found) = deployments.iter().find(|d| d["number"].as_u64() == Some(n)) {
            return Ok(found.clone());
        }
        // Newest first: once past #n, it is not there.
        let past = deployments
            .last()
            .and_then(|d| d["number"].as_u64())
            .is_none_or(|last| last < n);
        match next {
            Some(next) if !past => cursor = Some(next),
            _ => {
                return Err(CliError::usage(format!(
                    "{} has no deployment #{n}: see its deployments at {}",
                    target.environment_name,
                    target.deployments_url(&cloud.url)
                )));
            }
        }
    }
}

/// How many deployments before the current one are previewed at most when none is named.
const TRIES: usize = 5;
/// How many pages of deployments are read at most to find one.
const PAGES: usize = 10;

/// The newest deployment before the current one that iii cloud accepts as a target, with its
/// preview: each Ready one before the current one, newest first, is previewed as the list is read
/// until one is accepted ([`TRIES`] at most), and a refused one says why. What iii cloud accepts
/// is Ready, not current, and has kept its images, which only the preview knows. A limit
/// ([`TRIES`], [`PAGES`]) that stops the search before the end of the list says so: one further
/// back is then named.
async fn earliest(cloud: &Cloud, out: &Out, target: &Target) -> Result<(Value, Value), CliError> {
    let stopped = |why: String, name: String| {
        CliError::usage(format!(
            "{why}: name the deployment to roll back to, as in {name}; see the deployments of {} at {}",
            target.environment_name,
            target.deployments_url(&cloud.url)
        ))
    };
    let mut current: Option<u64> = None;
    let mut tries = 0;
    let mut cursor: Option<String> = None;
    for _ in 0..PAGES {
        let (deployments, next) = page(cloud, target, cursor.as_deref()).await?;
        for d in deployments {
            let (Some(n), Some(id)) = (d["number"].as_u64(), d["id"].as_str()) else {
                continue;
            };
            if d["current"] == true {
                current = Some(n);
                continue;
            }
            if !current.is_some_and(|c| n < c) || d["status"] != "ready" {
                continue;
            }
            if tries == TRIES {
                return Err(stopped(
                    format!("Stopped looking after iii cloud refused {TRIES} deployments"),
                    format!("`iii cloud rollback {n}` for #{n}, the next one that was Ready"),
                ));
            }
            tries += 1;
            match preview(cloud, target, id).await? {
                Ok(preview) => return Ok((d, preview)),
                // The fix ("roll back to an earlier deployment...") is what happens next.
                Err(refused) => out.line(&format!("{} Looking further back.", refused.why)),
            }
        }
        match next {
            Some(next) => cursor = Some(next),
            None => return Err(CliError::usage("No earlier deployment to roll back to.")),
        }
    }
    Err(stopped(
        format!("Stopped looking after {PAGES} pages of deployments"),
        "`iii cloud rollback <number>`".to_owned(),
    ))
}

/// iii cloud's refusal of a target, in its words: why (never Ready, the current one, no images),
/// and the fix.
struct Refused {
    why: String,
    fix: Option<String>,
}

impl Refused {
    /// Why, then the fix.
    fn said(&self) -> String {
        match &self.fix {
            Some(fix) => format!("{} {fix}", self.why),
            None => self.why.clone(),
        }
    }
}

/// The preview of a rollback to `deployment`, or iii cloud's refusal of it as a target: the
/// preview declares no 409, so a target the rule refuses is a 404 that says why.
async fn preview(
    cloud: &Cloud,
    target: &Target,
    deployment: &str,
) -> Result<Result<Value, Refused>, CliError> {
    let input = json!({
        "team_id": target.team_id,
        "environment_id": target.environment_id,
        "deployment_id": deployment,
    });
    let answer = retrying(&[Duration::from_secs(1), Duration::from_secs(3)], || {
        cloud.once(
            "deployments::rollback_preview",
            input.clone(),
            Duration::from_secs(60),
        )
    })
    .await;
    match answer {
        Ok(preview) => Ok(Ok(preview)),
        Err(error) => match http_answer(&error) {
            Some((404, body)) if body["message"].is_string() => {
                let text = |key: &str| body[key].as_str().filter(|s| !s.is_empty());
                Ok(Err(Refused {
                    why: text("message").unwrap_or_default().to_owned(),
                    fix: text("fix").map(str::to_owned),
                }))
            }
            _ => Err(api_error(error)),
        },
    }
}

/// What a rollback to `deployment` brings back and what it doesn't, from its preview, as the
/// console's dialog says it: the target (its commit, or uploaded code), what is restored and
/// what is not, the side effects, the queue, and what comes next. Production says so.
fn preview_lines(out: &Out, target: &Target, deployment: &Value, preview: &Value) -> Vec<String> {
    let number = preview["target"]["number"].as_u64().unwrap_or_default();
    let env = &target.environment_name;
    let code = match preview["target"]["commit"].as_str() {
        Some(sha) => sha.chars().take(7).collect(),
        None => "uploaded code".to_owned(),
    };
    let what = match deployment
        .pointer("/commit/message")
        .and_then(Value::as_str)
        .and_then(|m| m.lines().next())
        .filter(|m| !m.trim().is_empty())
    {
        Some(subject) => format!("{code}, {subject}"),
        None => code,
    };
    let texts = |key: &str| -> Vec<&str> {
        preview[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let label = |text: &str| format!("  {}", out.paint(Paint::Dim, &format!("{text:<14}")));
    let mut lines = vec![format!("Rollback of {} to #{number} ({what})", target.path)];
    if target.production {
        lines.push(format!(
            "  {}",
            out.paint(
                Paint::Yellow,
                &format!("{env} is a production environment: the rollback changes what it serves.")
            )
        ));
    }
    lines.push(format!(
        "{}{}",
        label("Restored:"),
        texts("returns").join(", ")
    ));
    lines.push(format!(
        "{}{}",
        label("Not restored:"),
        texts("stays").join(", ")
    ));
    let effects = texts("side_effects");
    lines.push(format!(
        "{}{}",
        label("Side effects:"),
        if effects.is_empty() {
            "none".to_owned()
        } else {
            effects.join(" ")
        }
    ));
    lines.push(format!(
        "{}{}",
        label("Queue:"),
        preview["queue"].as_str().unwrap_or_default()
    ));
    let next = match &target.branch {
        Some(branch) => format!("The next push to {branch}"),
        None => "The next deployment from your CI".to_owned(),
    };
    lines.push(format!(
        "{}{next} deploys on top as usual: {env} is not pinned to #{number}.",
        label("Then:")
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::cloud::fake::{FakeCloud, Key, key_answer, production, refusal, staging};
    use crate::cli::cloud::session::{Session, Source};

    #[test]
    fn a_deployment_is_its_number_with_or_without_the_hash() {
        assert_eq!(number("45"), Ok(45));
        assert_eq!(number(" #45 "), Ok(45));
        for bad in ["", "#", "0", "#0", "+45", "-1", "45a", "##45", "d45"] {
            assert!(number(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn yes_is_needed_without_a_terminal_and_with_json() {
        assert_eq!(asks(false, false, true), Ok(true), "a terminal asks");
        assert_eq!(asks(true, false, true), Ok(false), "--yes does not");
        assert_eq!(asks(true, true, false), Ok(false));
        for (json, terminal) in [(false, false), (true, true), (true, false)] {
            let error = asks(false, json, terminal).unwrap_err();
            assert_eq!(error.code, 2);
            assert!(error.message.contains("pass --yes"), "{}", error.message);
        }
    }

    #[test]
    fn the_command_line_takes_the_number_and_timeout_only_with_wait() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            rollback: RollbackArgs,
        }
        let parse =
            |a: &[&str]| Cli::try_parse_from(std::iter::once("rollback").chain(a.iter().copied()));
        let ok = parse(&["#45", "--env", "production", "--wait", "--timeout", "90s"]).unwrap();
        assert_eq!(ok.rollback.deployment, Some(45));
        assert_eq!(ok.rollback.env.as_deref(), Some("production"));
        assert_eq!(ok.rollback.timeout, Duration::from_secs(90));
        let none = parse(&["--yes", "--json"]).unwrap().rollback;
        assert!(none.deployment.is_none() && none.yes && none.json);
        for bad in [&["--timeout", "10m"][..], &["x45"], &["45", "46"]] {
            assert_eq!(parse(bad).err().unwrap().exit_code(), 2, "{bad:?}");
        }
    }

    fn target(production: bool, branch: Option<&str>) -> Target {
        let name = if production { "production" } else { "staging" };
        Target {
            team_id: "t1".into(),
            team_slug: "acme".into(),
            project_slug: "web-x1".into(),
            environment_id: "e1".into(),
            environment_name: name.into(),
            branch: branch.map(str::to_owned),
            production,
            deploy_trigger: None,
            manifest: None,
            root_directory: None,
            path: format!("Acme / web / {name}"),
        }
    }

    fn a_preview(commit: Value, side_effects: &[&str]) -> Value {
        json!({
            "target": {"id": "d45", "number": 45, "commit": commit},
            "returns": ["code", "worker images", "config version 12", "the workers of each machine group"],
            "stays": ["data", "secrets", "resources created later", "group sizes", "the environment's settings"],
            "side_effects": side_effects,
            "queue": "No other deployment is queued, so the rollback does not wait behind one.",
        })
    }

    #[test]
    fn the_preview_names_the_target_what_returns_what_stays_and_says_production() {
        let out = Out::plain();
        let deployment =
            json!({"commit": {"sha": "3a4b5c6d", "message": "Fix the release command\n\nBody"}});
        let lines = preview_lines(
            &out,
            &target(true, Some("main")),
            &deployment,
            &a_preview(
                json!("3a4b5c6d9e"),
                &["Migrations run by #46 and #47 are not reverted."],
            ),
        );
        assert_eq!(
            lines,
            [
                "Rollback of Acme / web / production to #45 (3a4b5c6, Fix the release command)",
                "  production is a production environment: the rollback changes what it serves.",
                "  Restored:     code, worker images, config version 12, the workers of each machine group",
                "  Not restored: data, secrets, resources created later, group sizes, the environment's settings",
                "  Side effects: Migrations run by #46 and #47 are not reverted.",
                "  Queue:        No other deployment is queued, so the rollback does not wait behind one.",
                "  Then:         The next push to main deploys on top as usual: production is not pinned to #45.",
            ]
        );
        // Uploaded code, no side effect, not production, no branch.
        let lines = preview_lines(
            &out,
            &target(false, None),
            &json!({"commit": null}),
            &a_preview(Value::Null, &[]),
        );
        assert_eq!(
            lines[0],
            "Rollback of Acme / web / staging to #45 (uploaded code)"
        );
        assert!(!lines.iter().any(|l| l.contains("production environment")));
        assert!(lines.contains(&"  Side effects: none".to_owned()));
        assert!(
            lines
                .last()
                .unwrap()
                .contains("The next deployment from your CI")
        );
    }

    /// A deployment of the fake's list: `d<number>`.
    fn deployment(number: u64, status: &str, current: bool) -> Value {
        json!({
            "id": format!("d{number}"),
            "number": number,
            "status": status,
            "current": current,
            "commit": {"sha": format!("{number:0>7}"), "branch": "main", "message": format!("Change {number}")},
        })
    }

    /// What the fake iii cloud holds and does.
    struct World {
        /// The environment's deployments, newest first, listed two a page.
        deployments: Vec<Value>,
        /// The deployments iii cloud would roll back to but that kept no images.
        no_images: Vec<&'static str>,
        /// A deployment someone else rolls back to once it was previewed: previewed again, it is
        /// the current one.
        taken: Option<&'static str>,
        /// `deployments.rollback` refuses: status, code, message, fix.
        refuses: Option<(u16, &'static str, &'static str, &'static str)>,
        /// Where the rollback ends; `None`: it never leaves `in_progress`.
        ends: Option<&'static str>,
        /// `deployments.get` refuses: status, code, message, fix.
        get_refuses: Option<(u16, &'static str, &'static str, &'static str)>,
        key: Key,
        permissions: &'static [&'static str],
    }

    fn world() -> World {
        World {
            deployments: vec![
                deployment(47, "ready", true),
                deployment(46, "ready", false),
                deployment(45, "ready", false),
                deployment(44, "failed", false),
                deployment(43, "ready", false),
            ],
            no_images: vec![],
            taken: None,
            refuses: None,
            ends: Some("ready"),
            get_refuses: None,
            key: Key::Older,
            permissions: &["deploy", "read"],
        }
    }

    fn saved() -> Source {
        Source::Saved(Session {
            token: "iiia_x".into(),
            expires_at: None,
            email: None,
        })
    }

    async fn fake(dir: &Path, source: Source, world: World) -> (FakeCloud, Cloud) {
        let mut fake = FakeCloud::start(dir).await;
        fake.answer(
            "cloud::identity::me",
            json!({"user": {"email": "a@b.c"}, "teams": [{"id": "t1", "slug": "acme", "name": "Acme", "role": "owner"}]}),
        );
        fake.answer(
            "cloud::projects::list",
            json!({"projects": [{"id": "p1", "name": "web", "endpoint_slug": "web-x1", "repository": {"full_name": "acme/web"}}]}),
        );
        fake.answer(
            "cloud::environments::list",
            json!({"environments": [staging(), production()]}),
        );
        fake.answer(
            "cloud::keys::current",
            key_answer(world.key, world.permissions),
        );
        let all = world.deployments.clone();
        fake.function("cloud::deployments::list", move |input| {
            let before = input["cursor"]
                .as_str()
                .map_or(u64::MAX, |c| c.parse().unwrap());
            let rest: Vec<Value> = all
                .iter()
                .filter(|d| d["number"].as_u64().unwrap() < before)
                .cloned()
                .collect();
            let page: Vec<Value> = rest.iter().take(2).cloned().collect();
            let next = (rest.len() > 2).then(|| page[1]["number"].to_string());
            async move { Ok(json!({"deployments": page, "next_cursor": next})) }
        });
        let (all, no_images, taken) = (
            world.deployments.clone(),
            world.no_images.clone(),
            world.taken,
        );
        let seen = std::sync::atomic::AtomicBool::new(false);
        fake.function("cloud::deployments::rollback_preview", move |input| {
            let id = input["deployment_id"].as_str().unwrap_or_default().to_owned();
            let mut found = all.iter().find(|d| d["id"] == id.as_str()).cloned();
            if taken == Some(id.as_str())
                && seen.swap(true, std::sync::atomic::Ordering::SeqCst)
                && let Some(d) = &mut found
            {
                d["current"] = json!(true);
            }
            let fix = "Roll back to an earlier deployment that was Ready.";
            let answer = match found {
                None => Err(refusal(404, "NOT_FOUND", "No such deployment.", "")),
                Some(d) => {
                    let n = &d["number"];
                    if d["status"] != "ready" {
                        let why = format!("Deployment #{n} never reached Ready, so there is nothing to roll back to.");
                        Err(refusal(404, "NOT_FOUND", &why, fix))
                    } else if d["current"] == true {
                        let why = format!("Deployment #{n} is already the current deployment.");
                        Err(refusal(404, "NOT_FOUND", &why, fix))
                    } else if no_images.contains(&id.as_str()) {
                        let why = format!("Deployment #{n} has no images to roll back to.");
                        Err(refusal(404, "NOT_FOUND", &why, fix))
                    } else {
                        Ok(json!({
                            "target": {"id": id, "number": n, "commit": d["commit"]["sha"]},
                            "returns": ["code", "worker images", "config version", "the workers of each machine group"],
                            "stays": ["data", "secrets", "resources created later", "group sizes", "the environment's settings"],
                            "side_effects": [],
                            "queue": "No other deployment is queued, so the rollback does not wait behind one.",
                        }))
                    }
                }
            };
            async move { answer }
        });
        match world.refuses {
            Some((status, code, message, fix)) => {
                fake.refuse("cloud::deployments::rollback", status, code, message, fix)
            }
            None => fake.answer(
                "cloud::deployments::rollback",
                json!({"id": "r49", "number": 49, "type": "rollback", "status": "queued", "status_detail": null}),
            ),
        }
        let ends = world.ends;
        match world.get_refuses {
            Some((status, code, message, fix)) => {
                fake.refuse("cloud::deployments::get", status, code, message, fix)
            }
            None => fake.answer(
                "cloud::deployments::get",
                json!({"status": ends.unwrap_or("in_progress"), "error": null}),
            ),
        }
        let writer = fake.worker.clone();
        fake.function("cloud::deployments::events", move |_| {
            let writer = writer.clone();
            async move {
                let Some(status) = ends else {
                    // No stream: the deployment is read until the timeout.
                    return Err(refusal(503, "UNAVAILABLE", "No stream.", ""));
                };
                let pipe = writer.pipe().await?;
                tokio::spawn(async move {
                    for (id, data) in [
                        ("1", json!({"type": "stage", "stage": {"name": "validation", "status": "passed", "detail": null}})),
                        ("2", json!({"type": "status", "status": status})),
                    ] {
                        let _ = pipe.output.send(&json!({"event": data["type"], "id": id, "data": data})).await;
                    }
                    let _ = pipe.output.close().await;
                });
                Ok(json!({"events": pipe.input}))
            }
        });
        let (cloud, _) = fake.connect(source, 0).await;
        (fake, cloud)
    }

    fn args(deployment: Option<u64>, env: Option<&str>) -> RollbackArgs {
        RollbackArgs {
            deployment,
            cloud: CloudUrlArgs {
                cloud_url: "https://x".into(),
            },
            env: env.map(str::to_owned),
            project: None,
            team: None,
            wait: false,
            timeout: Duration::from_secs(1800),
            json: false,
            yes: true,
            preview: false,
        }
    }

    const QUICK: Pace = Pace {
        idle: Duration::from_millis(300),
        poll: Duration::from_millis(50),
    };

    async fn roll_back(
        cloud: &Cloud,
        args: &RollbackArgs,
        ask: Option<&dyn Fn(&str) -> bool>,
    ) -> Result<i32, CliError> {
        execute(
            cloud,
            &Out::plain(),
            args,
            Some("git@github.com:acme/web.git"),
            ask,
            QUICK,
        )
        .await
    }

    fn previewed(fake: &FakeCloud) -> Vec<String> {
        fake.inputs("cloud::deployments::rollback_preview")
            .iter()
            .map(|i| i["deployment_id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_named_deployment_is_previewed_confirmed_then_rolled_back_once() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), saved(), world()).await;
        let asked = std::sync::Mutex::new(Vec::<String>::new());
        let yes = |question: &str| {
            asked.lock().unwrap().push(question.to_owned());
            true
        };
        let mut args = args(Some(45), Some("staging"));
        args.yes = false;
        assert_eq!(roll_back(&cloud, &args, Some(&yes)).await, Ok(0));
        assert_eq!(*asked.lock().unwrap(), ["Roll back staging to #45?"]);
        assert_eq!(previewed(&fake), ["d45"]);
        let sent = fake.inputs("cloud::deployments::rollback");
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (
                &sent[0]["team_id"],
                &sent[0]["environment_id"],
                &sent[0]["deployment_id"]
            ),
            (&json!("t1"), &json!("e1"), &json!("d45"))
        );
        assert!(sent[0]["idempotency_key"].as_str().unwrap().len() >= 32);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn not_confirmed_nothing_is_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), saved(), world()).await;
        let no = |_: &str| false;
        let args = args(Some(45), Some("staging"));
        assert_eq!(roll_back(&cloud, &args, Some(&no)).await, Ok(1));
        assert!(fake.inputs("cloud::deployments::rollback").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_number_the_newest_earlier_one_iii_cloud_accepts_is_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut world = world();
        world.no_images = vec!["d46"];
        let (fake, cloud) = fake(dir.path(), saved(), world).await;
        assert_eq!(
            roll_back(&cloud, &args(None, Some("staging")), None).await,
            Ok(0)
        );
        // #46 is refused (no images), #45 accepted; #44 failed is never asked about.
        assert_eq!(previewed(&fake), ["d46", "d45"]);
        assert_eq!(
            fake.inputs("cloud::deployments::rollback")[0]["deployment_id"],
            "d45"
        );
        // The list was read page by page.
        let pages = fake.inputs("cloud::deployments::list");
        assert_eq!(pages.len(), 2, "{pages:?}");
        assert!(pages[0].get("cursor").is_none());
        assert_eq!(pages[1]["cursor"], "46");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_nothing_to_go_back_to_it_exits_2_and_rolls_nothing_back() {
        for (deployments, no_images, previews) in [
            // Only failed ones before the current one: none is asked about.
            (
                vec![
                    deployment(47, "ready", true),
                    deployment(46, "failed", false),
                ],
                vec![],
                0,
            ),
            // Ready ones without images.
            (
                vec![
                    deployment(47, "ready", true),
                    deployment(46, "ready", false),
                    deployment(45, "ready", false),
                ],
                vec!["d46", "d45"],
                2,
            ),
            // Nothing is current.
            (vec![deployment(46, "ready", false)], vec![], 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let world = World {
                deployments,
                no_images,
                ..world()
            };
            let (fake, cloud) = fake(dir.path(), saved(), world).await;
            let error = roll_back(&cloud, &args(None, Some("staging")), None)
                .await
                .unwrap_err();
            assert_eq!(
                (error.code, error.message.as_str()),
                (2, "No earlier deployment to roll back to.")
            );
            assert_eq!(previewed(&fake).len(), previews);
            assert!(fake.inputs("cloud::deployments::rollback").is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_named_deployment_iii_cloud_refuses_exits_2_in_its_words() {
        let dir = tempfile::tempdir().unwrap();
        let mut world = world();
        world.no_images = vec!["d43"];
        let (fake, cloud) = fake(dir.path(), saved(), world).await;
        for (n, why) in [
            (
                44,
                "Deployment #44 never reached Ready, so there is nothing to roll back to. Roll back to an earlier deployment that was Ready.",
            ),
            (
                47,
                "Deployment #47 is already the current deployment. Roll back to an earlier deployment that was Ready.",
            ),
            (
                43,
                "Deployment #43 has no images to roll back to. Roll back to an earlier deployment that was Ready.",
            ),
        ] {
            let error = roll_back(&cloud, &args(Some(n), Some("staging")), None)
                .await
                .unwrap_err();
            assert_eq!((error.code, error.message.as_str()), (2, why), "#{n}");
        }
        let error = roll_back(&cloud, &args(Some(99), Some("staging")), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.starts_with("staging has no deployment #99")
                && error.message.contains("/acme/web-x1/staging/deployments"),
            "{}",
            error.message
        );
        assert!(fake.inputs("cloud::deployments::rollback").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_follows_the_rollback_to_deploys_exit_codes() {
        for (ends, code) in [
            (Some("ready"), 0),
            (Some("failed"), 1),
            (Some("canceled"), 1),
            (Some("needs_action"), 3),
            (None, 4),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let world = World { ends, ..world() };
            let (fake, cloud) = fake(dir.path(), saved(), world).await;
            let mut args = args(Some(45), Some("staging"));
            args.wait = true;
            args.timeout = Duration::from_millis(600);
            let exit =
                tokio::time::timeout(Duration::from_secs(20), roll_back(&cloud, &args, None))
                    .await
                    .expect("the rollback settles or times out");
            assert_eq!(exit, Ok(code), "{ends:?}");
            // It follows the rollback, not the deployment it goes back to.
            assert_eq!(
                fake.inputs("cloud::deployments::get")[0]["deployment_id"],
                "r49"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn iii_clouds_refusals_of_the_rollback_are_said_in_its_words() {
        for (refuses, code) in [
            (
                (
                    403,
                    "FORBIDDEN",
                    "This needs the Admin role.",
                    "Ask an Owner or an Admin of the team to do it, or to change your role.",
                ),
                2,
            ),
            (
                (
                    409,
                    "CONFLICT",
                    "staging is stopped.",
                    "Start it, then deploy.",
                ),
                1,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let world = World {
                refuses: Some(refuses),
                ..world()
            };
            let (fake, cloud) = fake(dir.path(), saved(), world).await;
            let error = roll_back(&cloud, &args(Some(45), Some("staging")), None)
                .await
                .unwrap_err();
            assert_eq!(
                (error.code, error.message),
                (code, format!("{} {}", refuses.2, refuses.3))
            );
            // A conflict asks the preview again, which still accepts #45.
            let again = if refuses.0 == 409 { 2 } else { 1 };
            assert_eq!(previewed(&fake).len(), again, "{refuses:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_target_iii_cloud_refuses_after_its_preview_exits_2_as_a_refused_preview_does() {
        let dir = tempfile::tempdir().unwrap();
        let world = World {
            // Someone else rolled back to #45 between its preview and the rollback.
            taken: Some("d45"),
            refuses: Some((
                409,
                "CONFLICT",
                "Deployment #45 is already the current deployment.",
                "Roll back to an earlier deployment that was Ready.",
            )),
            ..world()
        };
        let (fake, cloud) = fake(dir.path(), saved(), world).await;
        let error = roll_back(&cloud, &args(Some(45), Some("staging")), None)
            .await
            .unwrap_err();
        assert_eq!(
            (error.code, error.message.as_str()),
            (
                2,
                "Deployment #45 is already the current deployment. Roll back to an earlier deployment that was Ready."
            )
        );
        assert_eq!(previewed(&fake), ["d45", "d45"]);
        assert_eq!(fake.inputs("cloud::deployments::rollback").len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn json_still_names_the_rollback_when_following_it_fails() {
        let dir = tempfile::tempdir().unwrap();
        let world = World {
            get_refuses: Some((
                403,
                "FORBIDDEN",
                "This key can't read deployments.",
                "Give it the `read` permission.",
            )),
            ..world()
        };
        let (_fake, cloud) = fake(dir.path(), saved(), world).await;
        let mut args = args(Some(45), Some("staging"));
        (args.wait, args.json) = (true, true);
        let out = Out::plain_json();
        let remote = Some("git@github.com:acme/web.git");
        let error = execute(&cloud, &out, &args, remote, None, QUICK)
            .await
            .unwrap_err();
        // The error of the follow, and its exit code.
        assert_eq!(
            (error.code, error.message.as_str()),
            (
                2,
                "This key can't read deployments. Give it the `read` permission."
            )
        );
        let printed = out.printed.lock().unwrap();
        assert_eq!(printed.len(), 1, "{printed:?}");
        let result = &printed[0];
        assert_eq!(
            (&result["deployment"]["number"], &result["target"]["number"]),
            (&json!(49), &json!(45))
        );
        assert!(
            result["url"]
                .as_str()
                .unwrap()
                .ends_with("/acme/web-x1/staging/deployments/49"),
            "{result}"
        );
        assert!(result.get("timed_out").is_none(), "{result}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_preview_limit_stops_the_search_and_names_the_next_deployment() {
        // Five Ready ones without images before the current one: #41, the sixth, is not
        // previewed but named.
        let dir = tempfile::tempdir().unwrap();
        let mut deployments = vec![deployment(47, "ready", true)];
        deployments.extend((41..=46).rev().map(|n| deployment(n, "ready", false)));
        let world = World {
            deployments,
            no_images: vec!["d46", "d45", "d44", "d43", "d42"],
            ..world()
        };
        let (fake, cloud) = fake(dir.path(), saved(), world).await;
        let error = roll_back(&cloud, &args(None, Some("staging")), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error
                .message
                .starts_with("Stopped looking after iii cloud refused 5 deployments: ")
                && error.message.contains("`iii cloud rollback 41` for #41")
                && error.message.contains("/acme/web-x1/staging/deployments"),
            "{}",
            error.message
        );
        assert_eq!(previewed(&fake), ["d46", "d45", "d44", "d43", "d42"]);
        assert!(fake.inputs("cloud::deployments::rollback").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_page_limit_stops_the_search_and_says_to_name_a_deployment() {
        // Rolled back to #60: ten pages of the deployments after it, and the next page is not
        // read.
        let dir = tempfile::tempdir().unwrap();
        let world = World {
            deployments: (59..=80)
                .rev()
                .map(|n| deployment(n, "ready", n == 60))
                .collect(),
            ..world()
        };
        let (fake, cloud) = fake(dir.path(), saved(), world).await;
        let error = roll_back(&cloud, &args(None, Some("staging")), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error
                .message
                .starts_with("Stopped looking after 10 pages of deployments: ")
                && error.message.contains("`iii cloud rollback <number>`"),
            "{}",
            error.message
        );
        assert_eq!(fake.inputs("cloud::deployments::list").len(), PAGES);
        assert!(previewed(&fake).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_without_deploy_or_read_is_refused_before_anything_is_read() {
        const READ: &[&str] = &["read"];
        const DEPLOY: &[&str] = &["deploy"];
        for (permissions, missing) in [(READ, "`deploy`"), (DEPLOY, "`read`")] {
            let dir = tempfile::tempdir().unwrap();
            let world = World {
                permissions,
                ..world()
            };
            let (fake, cloud) = fake(dir.path(), Source::Env, world).await;
            let error = roll_back(&cloud, &args(Some(45), None), None)
                .await
                .unwrap_err();
            assert_eq!(error.code, 2);
            assert!(error.message.contains(missing), "{}", error.message);
            assert_eq!(fake.called(), ["cloud::keys::current"]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_of_one_environment_rolls_it_back_without_env() {
        for key in [Key::Older, Key::One] {
            let dir = tempfile::tempdir().unwrap();
            let world = World { key, ..world() };
            let (fake, cloud) = fake(dir.path(), Source::Env, world).await;
            assert_eq!(roll_back(&cloud, &args(Some(45), None), None).await, Ok(0));
            assert_eq!(
                fake.inputs("cloud::deployments::rollback")[0]["environment_id"],
                "e1"
            );
            // Another environment is refused.
            let error = roll_back(&cloud, &args(Some(45), Some("production")), None)
                .await
                .unwrap_err();
            assert_eq!(error.code, 2, "{key:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_of_two_environments_rolls_back_the_one_env_names() {
        let dir = tempfile::tempdir().unwrap();
        let world = World {
            key: Key::Two,
            ..world()
        };
        let (fake, cloud) = fake(dir.path(), Source::Env, world).await;
        let error = roll_back(&cloud, &args(Some(45), None), None)
            .await
            .unwrap_err();
        assert_eq!(
            (error.code, error.message.as_str()),
            (
                2,
                "This key is for several environments (staging, production): pass --env <name>."
            )
        );
        let error = roll_back(&cloud, &args(Some(45), Some("qa")), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("(staging, production), not `qa`"),
            "{}",
            error.message
        );
        assert_eq!(
            fake.called(),
            ["cloud::keys::current", "cloud::keys::current"],
            "nothing else without the right --env"
        );
        assert_eq!(
            roll_back(&cloud, &args(Some(45), Some("production")), None).await,
            Ok(0)
        );
        for function in [
            "cloud::deployments::list",
            "cloud::deployments::rollback_preview",
            "cloud::deployments::rollback",
        ] {
            for input in fake.inputs(function) {
                assert_eq!(input["environment_id"], "e2", "{function}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_preview_shows_what_returns_and_stays_and_rolls_nothing_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut world = world();
        // A key that only reads is enough to look.
        world.key = Key::One;
        world.permissions = &["read"];
        let (fake, cloud) = fake(dir.path(), Source::Env, world).await;
        let mut args = args(Some(45), None);
        args.yes = false;
        args.preview = true;
        args.json = true;
        let out = Out::plain_json();
        let code = execute(&cloud, &out, &args, None, None, QUICK).await;
        assert_eq!(code, Ok(0));
        assert_eq!(previewed(&fake), ["d45"]);
        assert!(fake.inputs("cloud::deployments::rollback").is_empty());
        let printed = out.printed.lock().unwrap();
        assert_eq!(printed.len(), 1);
        assert_eq!(printed[0]["target"]["number"], 45);
        assert_eq!(printed[0]["returns"][0], "code");
        assert_eq!(printed[0]["stays"][0], "data");
        assert_eq!(printed[0]["side_effects"], json!([]));
        assert!(
            printed[0]["queue"]
                .as_str()
                .unwrap()
                .contains("No other deployment")
        );
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("Restored:") && lines.contains("Not restored:"),
            "{lines}"
        );
        assert!(
            lines.contains(
                "Nothing was rolled back. To roll back: iii cloud rollback 45 --env staging"
            ),
            "{lines}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_preview_of_a_deployment_iii_cloud_refuses_says_why_and_exits_2() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), saved(), world()).await;
        let mut args = args(Some(44), Some("staging"));
        args.preview = true;
        let remote = Some("git@github.com:acme/web.git");
        let error = execute(&cloud, &Out::plain(), &args, remote, None, QUICK)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("never reached Ready"),
            "{}",
            error.message
        );
        assert!(fake.inputs("cloud::deployments::rollback").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_without_read_cannot_even_preview() {
        let dir = tempfile::tempdir().unwrap();
        let mut world = world();
        world.key = Key::One;
        world.permissions = &["deploy"];
        let (fake, cloud) = fake(dir.path(), Source::Env, world).await;
        let mut args = args(Some(45), None);
        args.preview = true;
        let error = execute(&cloud, &Out::plain(), &args, None, None, QUICK)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("lacks the `read` permission"),
            "{}",
            error.message
        );
        assert!(fake.inputs("cloud::deployments::list").is_empty());
    }
}
