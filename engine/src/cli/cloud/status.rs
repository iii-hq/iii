// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud status [<deployment>]`: one read of a deployment of the environment (`deployments::get`). It shows
//! where the deployment is, and when it failed or waits for someone, why and what a person can do in the console.
//! It never acts: no retry, no approval, no rollback. A deployment that failed is still a good read: exit 0.

use clap::Args;
use serde_json::{Map, Value, json};

use super::deploy::{Ask, resolve};
use super::out::{Out, Paint, safe};
use super::{CliError, Cloud, CloudUrlArgs, git, rollback};

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    /// The deployment, by its number (45 or #45) or its id (a UUID) [default: the newest one]
    #[arg(value_name = "DEPLOYMENT", value_parser = deployment)]
    pub deployment: Option<Which>,

    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// The environment, by name (`production`, `staging`...). With an API key, only for a key of
    /// several environments: a key of one names it.
    #[arg(long, value_name = "NAME")]
    pub env: Option<String>,

    /// The project, by name. Default: the project of this repository's `origin` remote.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,

    /// The team, by slug or id. Default: your only team.
    #[arg(long, value_name = "SLUG|ID")]
    pub team: Option<String>,

    /// Print the deployment as JSON on stdout.
    #[arg(long)]
    pub json: bool,
}

/// A deployment as a person names it.
#[derive(Debug, Clone, PartialEq)]
pub enum Which {
    Number(u64),
    Id(String),
}

fn deployment(raw: &str) -> Result<Which, String> {
    let text = raw.trim();
    if text.len() == 36
        && let Ok(id) = uuid::Uuid::parse_str(text)
    {
        return Ok(Which::Id(id.hyphenated().to_string()));
    }
    rollback::number(text)
        .map(Which::Number)
        .map_err(|_| "a deployment is its number (45 or #45) or its id, a UUID".to_owned())
}

const STATUSES: [&str; 7] = [
    "queued",
    "in_progress",
    "needs_action",
    "ready",
    "failed",
    "replaced",
    "canceled",
];

pub async fn run(args: &StatusArgs) -> Result<i32, CliError> {
    let out = Out::from_env(args.json);
    let remote = git(std::path::Path::new("."), &["remote", "get-url", "origin"]);
    let cloud = Cloud::connect(&args.cloud.cloud_url, args.env.as_deref()).await?;
    execute(&cloud, &out, args, remote.as_deref()).await
}

async fn execute(
    cloud: &Cloud,
    out: &Out,
    args: &StatusArgs,
    remote: Option<&str>,
) -> Result<i32, CliError> {
    let ask = Ask {
        env: args.env.as_deref(),
        project: args.project.as_deref(),
        team: args.team.as_deref(),
        action: "read",
        needs: vec![("read", "to read a deployment")],
    };
    let target = resolve(cloud, &ask, remote).await?;
    let id = match &args.deployment {
        Some(Which::Id(id)) => id.clone(),
        Some(Which::Number(n)) => text(&rollback::numbered(cloud, &target, *n).await?, "id")?,
        None => {
            let (newest, _) = rollback::page(cloud, &target, None).await?;
            let newest = newest.first().ok_or_else(|| {
                CliError::usage(format!(
                    "{} has no deployment yet: run `iii cloud deploy`",
                    target.path
                ))
            })?;
            text(newest, "id")?
        }
    };
    let d = cloud
        .call_retrying(
            "deployments::get",
            json!({
                "team_id": target.team_id,
                "environment_id": target.environment_id,
                "deployment_id": id,
            }),
        )
        .await?;
    let view = View::read(&d, &id, &target.environment_id)?;
    let url = format!("{}/{}", target.deployments_url(&cloud.url), view.number);
    out.json(&view.json);
    for line in view.lines(out, &url) {
        out.line(&line);
    }
    Ok(0)
}

/// A deployment as this command shows it: the allowed fields only, checked.
#[derive(Debug)]
struct View {
    number: u64,
    status: String,
    /// `{id, number, status, ...}`: what `--json` prints, built field by field.
    json: Value,
}

fn odd(what: &str) -> CliError {
    CliError::failed(format!(
        "iii cloud's answer about the deployment {what}: check --cloud-url, it is the address of iii cloud"
    ))
}

/// Text or null at `key`; anything else is an answer this CLI does not know.
fn maybe(v: &Value, key: &str) -> Result<Option<String>, CliError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(odd(&format!("has a {key} that is not text"))),
    }
}

fn text(v: &Value, key: &str) -> Result<String, CliError> {
    maybe(v, key)?.ok_or_else(|| odd(&format!("lacks {key}")))
}

impl View {
    fn read(d: &Value, id: &str, environment_id: &str) -> Result<Self, CliError> {
        if !d.is_object() {
            return Err(odd("is not an object"));
        }
        let got = text(d, "id")?;
        if !got.eq_ignore_ascii_case(id) {
            return Err(odd("is about another deployment"));
        }
        if !text(d, "environment_id")?.eq_ignore_ascii_case(environment_id) {
            return Err(odd("is about another environment than the key's"));
        }
        let number = d
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n >= 1)
            .ok_or_else(|| odd("lacks its number"))?;
        let status = text(d, "status")?;
        if !STATUSES.contains(&status.as_str()) {
            return Err(odd(
                "has a status this iii does not know; update iii with `iii update`",
            ));
        }
        let mut json = Map::new();
        json.insert("id".into(), json!(got));
        json.insert("number".into(), json!(number));
        json.insert("status".into(), json!(status));
        json.insert("status_detail".into(), json!(maybe(d, "status_detail")?));
        json.insert("type".into(), json!(maybe(d, "type")?));
        json.insert(
            "current".into(),
            json!(d.get("current").and_then(Value::as_bool)),
        );
        let commit = match d.get("commit") {
            Some(c) if c.is_object() => {
                json!({"sha": text(c, "sha")?, "branch": maybe(c, "branch")?})
            }
            None | Some(Value::Null) => Value::Null,
            Some(_) => return Err(odd("has a commit that is not an object")),
        };
        json.insert("commit".into(), commit);
        let stages = match d.get("stages") {
            Some(Value::Array(all)) => all
                .iter()
                .map(|s| {
                    Ok(
                        json!({"name": text(s, "name")?, "status": text(s, "status")?,
                        "detail": maybe(s, "detail")?}),
                    )
                })
                .collect::<Result<Vec<_>, CliError>>()?,
            _ => return Err(odd("lacks its stages")),
        };
        json.insert("stages".into(), Value::Array(stages));
        let error = match d.get("error") {
            Some(e) if e.is_object() => json!({
                "stage": text(e, "stage")?, "worker": maybe(e, "worker")?, "code": text(e, "code")?,
                "hint": maybe(e, "hint")?, "action": maybe(e, "action")?,
            }),
            None | Some(Value::Null) => Value::Null,
            Some(_) => return Err(odd("has an error that is not an object")),
        };
        json.insert("error".into(), error);
        // Warnings the deployment kept: their code and words, never the excerpt of the code they point at.
        let issues: Vec<Value> = d
            .get("plan_issues")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|i| {
                Some(json!({
                    "code": i.get("code")?.as_str()?,
                    "severity": i.get("severity")?.as_str()?,
                    "message": i.get("message").and_then(Value::as_str),
                    "fix": i.get("fix").and_then(Value::as_str),
                }))
            })
            .collect();
        json.insert("plan_issues".into(), Value::Array(issues));
        for key in ["created_at", "finished_at"] {
            json.insert(key.into(), json!(maybe(d, key)?));
        }
        Ok(Self {
            number,
            status,
            json: Value::Object(json),
        })
    }

    fn field(&self, path: &str) -> Option<String> {
        self.json
            .pointer(path)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(safe)
    }

    /// The lines a person reads. External text goes through `safe`.
    fn lines(&self, out: &Out, url: &str) -> Vec<String> {
        let n = self.number;
        let (paint, word) = match self.status.as_str() {
            "ready" => (Paint::Green, "live"),
            "failed" => (Paint::Red, "failed"),
            "needs_action" => (Paint::Yellow, "needs action"),
            "queued" => (Paint::Cyan, "queued"),
            "in_progress" => (Paint::Cyan, "in progress"),
            "replaced" => (Paint::Dim, "replaced"),
            _ => (Paint::Dim, "canceled"),
        };
        let mut head = format!("Deployment #{n}: {}", out.paint(paint, word));
        if let Some(detail) = self.field("/status_detail") {
            head.push_str(&format!(" ({detail})"));
        }
        if self.json["current"] == json!(true) {
            head.push_str(", running now");
        }
        let mut lines = vec![head];
        if let Some(sha) = self.field("/commit/sha") {
            let short: String = sha.chars().take(12).collect();
            match self.field("/commit/branch") {
                Some(branch) => lines.push(format!("  Commit {short} ({branch})")),
                None => lines.push(format!("  Commit {short}")),
            }
        }
        // The furthest stage that started, or the first one when none has.
        let stages = self.json["stages"].as_array().cloned().unwrap_or_default();
        if let Some(stage) = stages
            .iter()
            .rev()
            .find(|s| s["status"] != json!("pending"))
            .or(stages.first())
        {
            let name = safe(stage["name"].as_str().unwrap_or_default());
            let status = safe(stage["status"].as_str().unwrap_or_default());
            let detail = stage["detail"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|d| format!(" ({})", safe(d)))
                .unwrap_or_default();
            lines.push(format!("  Stage {}: {status}{detail}", label(&name)));
        }
        if let Some(code) = self.field("/error/code") {
            let at = self
                .field("/error/stage")
                .map(|s| format!(" at {}", label(&s)))
                .unwrap_or_default();
            let worker = self
                .field("/error/worker")
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            lines.push(format!("  Error {code}{at}{worker}"));
            if let Some(hint) = self.field("/error/hint") {
                lines.push(format!("  {hint}"));
            }
        }
        if let Some(issues) = self.json["plan_issues"].as_array() {
            for issue in issues.iter().filter(|i| i["severity"] == json!("warn")) {
                let code = safe(issue["code"].as_str().unwrap_or_default());
                match issue["message"].as_str() {
                    Some(m) => lines.push(format!("  Warning {code}: {}", safe(m))),
                    None => lines.push(format!("  Warning {code}")),
                }
            }
        }
        let next = match (self.status.as_str(), self.field("/error/action")) {
            (_, Some(action)) => Some(format!("Next: {action}")),
            ("failed", None) => Some(
                "Next: fix the cause and deploy again, or retry it from the console.".to_owned(),
            ),
            ("needs_action", None) => {
                Some("Next: someone approves or fixes it in the console.".to_owned())
            }
            _ => None,
        };
        if let Some(next) = next {
            lines.push(format!("  {next}"));
        }
        lines.push(format!("  {}", safe(url)));
        lines
    }
}

/// The stage as the console names it.
fn label(stage: &str) -> String {
    match stage {
        "validation" => "Validation",
        "build" => "Build",
        "resources" => "Resources",
        "config_secrets" => "Config & secrets",
        "workers" => "Workers",
        "routes_tls" => "Routes & TLS",
        other => other,
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "11111111-1111-4111-8111-111111111111";
    const ENV: &str = "22222222-2222-4222-8222-222222222222";

    fn failed() -> Value {
        json!({
            "id": ID, "number": 47, "environment_id": ENV, "type": "push", "status": "failed",
            "status_detail": null, "current": false,
            "source": {"kind": "commit", "size": 10, "upload_id": null},
            "commit": {"sha": "0123456789abcdef0123", "branch": "main", "message": "secret-ish words"},
            "ci": null,
            "stages": [
                {"name": "validation", "status": "passed", "detail": null, "started_at": null, "finished_at": null},
                {"name": "build", "status": "failed", "detail": null, "started_at": null, "finished_at": null},
                {"name": "resources", "status": "pending", "detail": null, "started_at": null, "finished_at": null}
            ],
            "plan_issues": [{"code": "SCRIPT_IGNORED", "severity": "warn", "kind": null, "location": {},
                "excerpt": {"start_line": 1, "lines": ["TOKEN=abc"]}, "message": "install is ignored"}],
            "error": {"stage": "build", "worker": "api", "code": "BUILD_FAILED", "hint": "npm ci failed.",
                "action": "Read this deployment's lines in Logs, source Build."},
            "rollback_of": null, "replaced_by": null,
            "triggered_by": {"user_id": null, "api_key_id": null},
            "created_at": "2025-01-01T00:00:00Z", "started_at": null, "finished_at": "2025-01-01T00:05:00Z"
        })
    }

    #[test]
    fn a_failed_deployment_is_a_good_read_with_its_diagnosis_and_next_step() {
        let view = View::read(&failed(), ID, ENV).unwrap();
        assert_eq!(view.json["status"], "failed");
        assert_eq!(view.json["error"]["code"], "BUILD_FAILED");
        let lines = view.lines(
            &Out::plain(),
            "https://cloud.iii.dev/acme/web/production/deployments/47",
        );
        let all = lines.join("\n");
        assert!(lines[0].starts_with("Deployment #47: failed"), "{all}");
        assert!(all.contains("Commit 0123456789ab (main)"), "{all}");
        assert!(all.contains("Stage Build: failed"), "{all}");
        assert!(all.contains("Error BUILD_FAILED at Build (api)"), "{all}");
        assert!(all.contains("npm ci failed."), "{all}");
        assert!(
            all.contains("Next: Read this deployment's lines in Logs"),
            "{all}"
        );
        assert!(
            all.contains("Warning SCRIPT_IGNORED: install is ignored"),
            "{all}"
        );
    }

    #[test]
    fn json_keeps_only_allowed_fields() {
        let view = View::read(&failed(), ID, ENV).unwrap();
        fn keys(v: &Value, out: &mut Vec<String>) {
            match v {
                Value::Object(m) => {
                    for (k, x) in m {
                        out.push(k.clone());
                        keys(x, out);
                    }
                }
                Value::Array(a) => a.iter().for_each(|x| keys(x, out)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        keys(&view.json, &mut found);
        for absent in ["triggered_by", "source", "excerpt", "started_at"] {
            assert!(!found.iter().any(|k| k == absent), "field {absent} kept");
        }
        let text = view.json.to_string();
        for (i, sentinel) in ["secret-ish", "TOKEN=abc"].iter().enumerate() {
            assert!(!text.contains(sentinel), "sensitive sentinel #{i} leaked");
        }
        assert_eq!(view.json["id"], ID);
    }

    #[test]
    fn a_failure_without_an_action_still_says_what_a_person_can_do() {
        let mut d = failed();
        d["error"]["action"] = Value::Null;
        let all = View::read(&d, ID, ENV)
            .unwrap()
            .lines(&Out::plain(), "u")
            .join("\n");
        assert!(
            all.contains("Next: fix the cause and deploy again"),
            "{all}"
        );
        let mut d = failed();
        d["status"] = json!("needs_action");
        d["error"] = Value::Null;
        let all = View::read(&d, ID, ENV)
            .unwrap()
            .lines(&Out::plain(), "u")
            .join("\n");
        assert!(
            all.contains("needs action") && all.contains("approves or fixes it in the console"),
            "{all}"
        );
    }

    #[test]
    fn a_live_deployment_has_no_next_step() {
        let mut d = failed();
        d["status"] = json!("ready");
        d["current"] = json!(true);
        d["error"] = Value::Null;
        let lines = View::read(&d, ID, ENV).unwrap().lines(&Out::plain(), "u");
        assert_eq!(lines[0], "Deployment #47: live, running now");
        assert!(!lines.join("\n").contains("Next:"));
    }

    #[test]
    fn a_malformed_or_foreign_answer_is_never_a_success() {
        type Change = Box<dyn Fn(&mut Value)>;
        let cases: Vec<Change> = vec![
            Box::new(|d| d["id"] = json!("33333333-3333-4333-8333-333333333333")),
            Box::new(|d| d["environment_id"] = json!("33333333-3333-4333-8333-333333333333")),
            Box::new(|d| d["status"] = json!("exploded")),
            Box::new(|d| d["status"] = json!(3)),
            Box::new(|d| d["number"] = json!(0)),
            Box::new(|d| d["stages"] = Value::Null),
            Box::new(|d| d["error"] = json!("x")),
            Box::new(|d| d["error"]["code"] = Value::Null),
            Box::new(|d| *d = json!([])),
        ];
        for (i, change) in cases.iter().enumerate() {
            let mut d = failed();
            change(&mut d);
            let fail = View::read(&d, ID, ENV).unwrap_err();
            assert_eq!(fail.code, 1, "case {i}");
            assert!(
                fail.message.contains("answer about the deployment"),
                "case {i}"
            );
        }
    }

    #[test]
    fn terminal_controls_in_api_text_do_not_reach_the_screen() {
        let mut d = failed();
        d["error"]["hint"] = json!("bad\x1b[2J\n::error::x");
        let all = View::read(&d, ID, ENV)
            .unwrap()
            .lines(&Out::plain(), "u")
            .join("\n");
        assert!(!all.contains('\x1b'), "{all:?}");
        assert!(!all.contains("\n::error::"), "{all:?}");
    }

    use crate::cli::cloud::fake::{FakeCloud, Key, key_answer, staging};
    use crate::cli::cloud::session::{Session, Source};

    const D47: &str = "11111111-1111-4111-8111-111111111111";
    const D46: &str = "11111111-1111-4111-8111-111111111112";

    fn args(deployment: Option<Which>) -> StatusArgs {
        StatusArgs {
            deployment,
            cloud: CloudUrlArgs {
                cloud_url: "https://x".into(),
            },
            env: Some("staging".into()),
            project: None,
            team: None,
            json: false,
        }
    }

    /// The fake's deployments, newest first: #47 (failed) and #46 (live), listed one a page.
    async fn fake(
        dir: &std::path::Path,
        source: Source,
        permissions: &'static [&'static str],
    ) -> (FakeCloud, Cloud) {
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
            json!({"environments": [staging()]}),
        );
        fake.answer("cloud::keys::current", key_answer(Key::One, permissions));
        let listed = [(47, D47, "failed"), (46, D46, "ready")];
        fake.function("cloud::deployments::list", move |input| {
            let from = input["cursor"].as_str().map_or(0, |c| c.parse::<usize>().unwrap());
            let (number, id, status) = listed[from];
            let next = (from + 1 < listed.len()).then(|| (from + 1).to_string());
            async move {
                Ok(json!({"deployments": [{"id": id, "number": number, "status": status, "current": number == 46}], "next_cursor": next}))
            }
        });
        fake.function("cloud::deployments::get", |input| {
            let id = input["deployment_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            async move {
                let mut d = failed();
                d["environment_id"] = json!("e1");
                match id.as_str() {
                    D47 => {}
                    D46 => {
                        d["id"] = json!(D46);
                        d["number"] = json!(46);
                        d["status"] = json!("ready");
                        d["current"] = json!(true);
                        d["error"] = Value::Null;
                    }
                    _ => {
                        return Err(crate::cli::cloud::fake::refusal(
                            404,
                            "NOT_FOUND",
                            "No such deployment.",
                            "",
                        ));
                    }
                }
                Ok(d)
            }
        });
        let (cloud, _) = fake.connect(source, 0).await;
        (fake, cloud)
    }

    fn saved() -> Source {
        Source::Saved(Session {
            token: "iiia_x".into(),
            expires_at: None,
            email: None,
        })
    }

    const REMOTE: Option<&str> = Some("git@github.com:acme/web.git");

    #[test]
    fn a_deployment_is_a_number_or_an_id() {
        assert_eq!(deployment("45"), Ok(Which::Number(45)));
        assert_eq!(deployment("#45"), Ok(Which::Number(45)));
        assert_eq!(deployment(D47), Ok(Which::Id(D47.to_owned())));
        assert_eq!(
            deployment(&D47.to_ascii_uppercase()),
            Ok(Which::Id(D47.to_owned()))
        );
        for bad in ["", "latest", "0", "1111"] {
            // "1111" is a number: only text that is neither is refused.
            if bad == "1111" {
                assert_eq!(deployment(bad), Ok(Which::Number(1111)));
            } else {
                assert!(deployment(bad).is_err(), "{bad}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_number_is_looked_up_in_the_list_then_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), saved(), &[]).await;
        let out = Out::plain_json();
        let args = args(Some(Which::Number(46)));
        assert_eq!(execute(&cloud, &out, &args, REMOTE).await, Ok(0));
        assert_eq!(fake.inputs("cloud::deployments::get").len(), 1);
        assert_eq!(
            fake.inputs("cloud::deployments::get")[0]["deployment_id"],
            D46
        );
        let printed = out.printed.lock().unwrap();
        assert_eq!(
            (printed[0]["number"].clone(), printed[0]["status"].clone()),
            (json!(46), json!("ready"))
        );
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.starts_with("Deployment #46: live, running now"),
            "{lines}"
        );
        assert!(
            lines.contains("/acme/web-x1/staging/deployments/46"),
            "{lines}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_deployment_the_newest_is_read_and_a_failure_is_exit_0() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), saved(), &[]).await;
        let out = Out::plain();
        assert_eq!(execute(&cloud, &out, &args(None), REMOTE).await, Ok(0));
        assert_eq!(
            fake.inputs("cloud::deployments::get")[0]["deployment_id"],
            D47
        );
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("Error BUILD_FAILED at Build (api)"),
            "{lines}"
        );
        assert!(
            lines.contains("Next: Read this deployment's lines in Logs"),
            "{lines}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_id_is_read_without_listing() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), saved(), &[]).await;
        let args = args(Some(Which::Id(D47.to_owned())));
        assert_eq!(execute(&cloud, &Out::plain(), &args, REMOTE).await, Ok(0));
        assert!(fake.inputs("cloud::deployments::list").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_deployment_that_does_not_exist_says_where_to_look() {
        let dir = tempfile::tempdir().unwrap();
        let (_, cloud) = fake(dir.path(), saved(), &[]).await;
        let error = execute(&cloud, &Out::plain(), &args(Some(Which::Number(9))), REMOTE)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("has no deployment #9")
                && error.message.contains("/deployments"),
            "{}",
            error.message
        );
        let error = execute(
            &cloud,
            &Out::plain(),
            &args(Some(Which::Id(
                "33333333-3333-4333-8333-333333333333".into(),
            ))),
            REMOTE,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("No such deployment."),
            "{}",
            error.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_without_read_is_refused_naming_the_permission() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud) = fake(dir.path(), Source::Env, &["deploy"]).await;
        let mut args = args(None);
        args.env = None;
        let error = execute(&cloud, &Out::plain(), &args, None)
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

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_reads_reads_its_environment_without_env() {
        let dir = tempfile::tempdir().unwrap();
        let (_, cloud) = fake(dir.path(), Source::Env, &["read"]).await;
        let mut args = args(None);
        args.env = None;
        assert_eq!(execute(&cloud, &Out::plain(), &args, None).await, Ok(0));
    }
}
