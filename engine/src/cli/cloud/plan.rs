// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud plan`: what iii cloud would deploy, without deploying (`plans::compute`, a read). It shows what
//! blocks, what warns, the monthly estimate, what changes, the risks, whether a person must approve, and which
//! console settings the file would replace. It shows no setting values, commands, excerpts or connection values,
//! and its JSON keeps only the fields named here.
//!
//! The code planned is the environment's branch head (nothing sent), `--commit <sha>` of the project's repository,
//! `--upload <id>` of code already sent, or `--dir <folder>`: the folder, sent as `iii cloud deploy` sends it
//! (`uploads.create`) and then planned from that upload. Either way the analysis is the server's; the analyzer is
//! not in this CLI.

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use serde_json::{Map, Value, json};

use super::deploy::{Ask, Sent, resolve, send_folder};
use super::out::{Out, Paint, safe};
use super::{CliError, Cloud, CloudUrlArgs, git, retrying};

#[derive(Args, Debug, Clone)]
pub struct PlanArgs {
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

    /// Review this commit of the project's GitHub repository (7 to 40 hexadecimal characters).
    #[arg(long, value_name = "SHA", value_parser = commit, conflicts_with_all = ["upload", "dir"])]
    pub commit: Option<String>,

    /// Review code already sent, by the upload's id (a UUID), as `iii cloud deploy --json` prints it.
    #[arg(long, value_name = "UUID", value_parser = uuid, conflicts_with = "dir")]
    pub upload: Option<String>,

    /// Review the folder: it is sent as `iii cloud deploy` sends it (it needs the `deploy`
    /// permission), and iii cloud's server plans that upload. Nothing is deployed.
    #[arg(long, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    /// The compose file to review, by its path in the code (default: the environment's).
    #[arg(long, value_name = "PATH")]
    pub manifest: Option<String>,

    /// Print the plan as JSON on stdout; the lines go to stderr.
    #[arg(long)]
    pub json: bool,
}

/// A commit as `plans.compute` takes it: `^[0-9a-f]{7,40}$`, lowercased.
fn commit(raw: &str) -> Result<String, String> {
    let sha = raw.trim().to_ascii_lowercase();
    if (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(sha)
    } else {
        Err("a commit is 7 to 40 hexadecimal characters, such as f0c2b9a".to_owned())
    }
}

/// An id as the API takes it: a UUID, hyphenated and lowercased.
fn uuid(raw: &str) -> Result<String, String> {
    let text = raw.trim();
    match uuid::Uuid::parse_str(text) {
        Ok(id) if text.len() == 36 => Ok(id.hyphenated().to_string()),
        _ => Err("an id is a UUID, such as 0f8e4c2a-5b1d-4e7a-9c3f-2d6b8a1e4f90".to_owned()),
    }
}

/// What the plan of a folder says first: the server did the reading.
const BY_SERVER: &str =
    "Analysed by iii cloud's server from the folder sent; nothing was deployed.";

pub async fn run(args: &PlanArgs) -> Result<i32, CliError> {
    check(args)?;
    let out = Out::from_env(args.json);
    let remote = git(
        args.dir.as_deref().unwrap_or(std::path::Path::new(".")),
        &["remote", "get-url", "origin"],
    );
    let cloud = Cloud::connect(&args.cloud.cloud_url, args.env.as_deref()).await?;
    execute(&cloud, &out, args, remote.as_deref()).await
}

/// The calls to iii cloud: where, the folder sent when `--dir` asks for it, then the plan.
async fn execute(
    cloud: &Cloud,
    out: &Out,
    args: &PlanArgs,
    remote: Option<&str>,
) -> Result<i32, CliError> {
    let mut needs = vec![("read", "to read the plan")];
    if args.dir.is_some() {
        needs.push(("deploy", "to send the folder to plan it"));
    }
    let ask = Ask {
        env: args.env.as_deref(),
        project: args.project.as_deref(),
        team: args.team.as_deref(),
        action: "plan",
        needs,
    };
    let target = resolve(cloud, &ask, remote).await?;
    let mut upload = args.upload.clone();
    if let Some(dir) = &args.dir {
        let shown = match dir.to_str() {
            Some("." | "./") => "the current folder".to_owned(),
            _ => dir.display().to_string(),
        };
        let sent = Sent::folder(&target, dir, shown)?;
        upload = Some(send_folder(cloud, out, &target, sent).await?);
    }
    let mut input = json!({ "team_id": target.team_id, "environment_id": target.environment_id });
    for (name, value) in [
        ("commit", &args.commit),
        ("upload", &upload),
        ("manifest", &args.manifest),
    ] {
        if let Some(value) = value {
            input[name] = json!(value);
        }
    }
    // Planning reads the repository, as `deployments::create` does first: up to the server's own deadline.
    let answer = retrying(&[Duration::from_secs(1), Duration::from_secs(3)], || {
        cloud.once("plans::compute", input.clone(), Duration::from_secs(330))
    })
    .await
    .map_err(super::api_error)?;
    let mut review = project(&answer)?;
    same_environment(&review, &target.environment_name)?;
    if args.dir.is_some() {
        review["analysis"] = json!("server");
        review["upload"] = json!(upload);
        out.line(BY_SERVER);
    }
    out.json(&review);
    for line in human(&review, &target.path) {
        out.line(&paint_line(out, &line));
    }
    // 3: blocked, as `iii cloud deploy` exits when it needs your action.
    Ok(if blocked(&review) { 3 } else { 0 })
}

/// The manifest's path, before any request: clap already keeps `--commit`, `--upload` and `--dir` apart.
fn check(args: &PlanArgs) -> Result<(), CliError> {
    if let Some(manifest) = &args.manifest
        && (manifest.is_empty() || manifest.chars().any(char::is_control))
    {
        return Err(CliError::usage(
            "--manifest takes the path of a compose file in the repository: run `iii cloud plan --help`",
        ));
    }
    Ok(())
}

fn paint_line(out: &Out, line: &Line) -> String {
    match line {
        Line::Plain(text) => text.clone(),
        Line::Bad(text) => out.paint(Paint::Red, text),
        Line::Warn(text) => out.paint(Paint::Yellow, text),
        Line::Good(text) => out.paint(Paint::Green, text),
        Line::Dim(text) => out.paint(Paint::Dim, text),
    }
}

fn odd(what: &str) -> CliError {
    CliError::failed(format!(
        "iii cloud's plan {what}: check --cloud-url, it is the address of iii cloud"
    ))
}

fn text(v: &Value, path: &str) -> Result<String, CliError> {
    v.pointer(path)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| odd(&format!("lacks {path}")))
}

fn opt_text(v: &Value, path: &str) -> Result<Value, CliError> {
    match v.pointer(path) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(s)) => Ok(json!(s)),
        Some(_) => Err(odd(&format!("has a {path} that is not text"))),
    }
}

fn array<'a>(v: &'a Value, path: &str) -> Result<&'a Vec<Value>, CliError> {
    v.pointer(path)
        .and_then(Value::as_array)
        .ok_or_else(|| odd(&format!("lacks the list {path}")))
}

/// A PlanReview checked and cut to the fields the CLI shows: no settings, resources, variables, excerpts,
/// override values or deploy-issue contexts.
pub fn project(v: &Value) -> Result<Value, CliError> {
    let can_deploy = v
        .pointer("/can_deploy")
        .and_then(Value::as_bool)
        .ok_or_else(|| odd("lacks can_deploy"))?;
    let fingerprint = text(v, "/fingerprint")?;
    if fingerprint.len() != 64
        || !fingerprint
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(odd("has a fingerprint that is not a SHA-256"));
    }
    let environment = text(v, "/plan/environment")?;
    let commit = text(v, "/plan/source/commit")?;
    let branch = opt_text(v, "/plan/source/branch")?;
    let manifest = opt_text(v, "/plan/source/manifest")?;

    let mut issues = Vec::new();
    for issue in array(v, "/plan/issues")? {
        let severity = text(issue, "/severity")?;
        if !matches!(severity.as_str(), "block" | "warn" | "info") {
            return Err(odd("has an issue of an unknown severity"));
        }
        let kind = opt_text(issue, "/kind")?;
        let mut location = Map::new();
        if let Some(loc) = issue.pointer("/location").and_then(Value::as_object) {
            for key in ["file", "path", "setting", "resource"] {
                if let Some(s) = loc.get(key).and_then(Value::as_str) {
                    location.insert(key.to_owned(), json!(s));
                }
            }
            if let Some(line) = loc.get("line").and_then(Value::as_u64) {
                location.insert("line".to_owned(), json!(line));
            }
        } else {
            return Err(odd("has an issue without a location"));
        }
        issues.push(json!({
            "code": text(issue, "/code")?,
            "severity": severity,
            "kind": kind,
            "location": location,
            "message": opt_text(issue, "/message")?,
            "fix": opt_text(issue, "/fix")?,
        }));
    }
    let mut deploy_issues = Vec::new();
    for issue in array(v, "/plan/deploy_issues")? {
        deploy_issues.push(json!({
            "code": text(issue, "/code")?,
            "step": text(issue, "/step")?,
            "outcome": text(issue, "/outcome")?,
        }));
    }
    let mut overrides = Vec::new();
    match v.pointer("/plan/overrides") {
        None | Some(Value::Null) => {}
        Some(Value::Array(all)) => {
            for o in all {
                overrides.push(json!({ "setting": text(o, "/setting")? }));
            }
        }
        Some(_) => return Err(odd("has overrides that are not a list")),
    }

    // `can_deploy` is "no issue of severity block": an answer that says otherwise is not trusted either way.
    let any_block = issues.iter().any(|i| i["severity"] == "block");
    if can_deploy == any_block {
        return Err(odd("says can_deploy but its issues disagree"));
    }

    let mut plan = json!({
        "environment": environment,
        "source": { "commit": commit, "branch": branch, "manifest": manifest },
        "issues": issues,
        "deploy_issues": deploy_issues,
        "overrides": overrides,
    });
    // What a person reads before they deploy: names, fixed words and decimals (a server of before has none of it).
    if let (Some(fields), Some(shown)) = (review_fields(v.pointer("/plan")), plan.as_object_mut()) {
        shown.extend(fields);
    }
    Ok(json!({ "can_deploy": can_deploy, "fingerprint": fingerprint, "plan": plan }))
}

fn strings(v: &Value) -> Vec<Value> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| json!(s))
        .collect()
}

/// `changes`, `estimate`, `risks` and `requires_approval` of a plan, cut to what they name: never a value, a command
/// or a connection. `None` when the plan has none (a server that does not review).
fn review_fields(plan: Option<&Value>) -> Option<Map<String, Value>> {
    let plan = plan?;
    plan.get("requires_approval")?;
    let mut fields = Map::new();
    let mut changes = Map::new();
    for section in ["workers", "groups", "resources", "routes", "variables"] {
        let c = &plan["changes"][section];
        let changed: Vec<Value> = c["changed"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|x| json!({ "name": x["name"].as_str().unwrap_or(""), "fields": strings(&x["fields"]) }))
            .collect();
        changes.insert(
            section.to_owned(),
            json!({ "added": strings(&c["added"]), "removed": strings(&c["removed"]), "changed": changed }),
        );
    }
    changes.insert(
        "baseline".to_owned(),
        json!(plan["changes"]["baseline"] == true),
    );
    fields.insert("changes".to_owned(), json!(changes));
    let e = &plan["estimate"];
    let lines: Vec<Value> = e["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| json!({ "unit": l["unit"].as_str(), "of": l["of"].as_str(), "amount": l["amount"].as_str() }))
        .collect();
    let gaps: Vec<Value> = e["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| json!({ "unit": g["unit"].as_str(), "of": g["of"].as_str(), "reason": g["reason"].as_str() }))
        .collect();
    fields.insert(
        "estimate".to_owned(),
        json!({
            "prices": e["prices"].as_object().map(|p| json!({
                "version": p["version"].as_str(), "currency": p["currency"].as_str(),
            })),
            "subtotal": e["subtotal"].as_str(), "lines": lines, "gaps": gaps, "words": e["words"].as_str(),
        }),
    );
    let risks: Vec<Value> = plan["risks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            json!({
                "code": r["code"].as_str(), "subject": r["subject"].as_str(),
                "message": r["message"].as_str(), "next": r["next"].as_str(),
            })
        })
        .collect();
    fields.insert("risks".to_owned(), json!(risks));
    let reasons: Vec<Value> = plan["requires_approval"]["reasons"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| json!({ "code": r["code"].as_str(), "message": r["message"].as_str(), "next": r["next"].as_str() }))
        .collect();
    fields.insert(
        "requires_approval".to_owned(),
        json!({ "required": plan["requires_approval"]["required"] == true, "reasons": reasons }),
    );
    Some(fields)
}

fn blocked(review: &Value) -> bool {
    review["can_deploy"] != true
}

#[derive(Debug, PartialEq)]
enum Line {
    Plain(String),
    Bad(String),
    Warn(String),
    Good(String),
    Dim(String),
}

fn s(v: &Value) -> String {
    safe(v.as_str().unwrap_or(""))
}

fn where_of(location: &Value) -> String {
    if let Some(file) = location["file"].as_str() {
        return match location["line"].as_u64() {
            Some(line) => format!("{}:{line}", safe(file)),
            None => safe(file),
        };
    }
    for key in ["setting", "resource", "path"] {
        if let Some(t) = location[key].as_str() {
            return format!("{key} {}", safe(t));
        }
    }
    String::new()
}

fn issue_line(i: &Value) -> String {
    let mut line = s(&i["code"]);
    let at = where_of(&i["location"]);
    if !at.is_empty() {
        line.push_str(&format!(" ({at})"));
    }
    if let Some(m) = i["message"].as_str() {
        line.push_str(&format!(": {}", safe(m)));
    }
    line
}

/// The lines a person reads, built from the projection only.
fn human(review: &Value, path: &str) -> Vec<Line> {
    let plan = &review["plan"];
    let mut lines = vec![Line::Plain(format!(
        "Plan of {} for {} ({})",
        s(&plan["source"]["commit"]),
        safe(path),
        s(&plan["environment"]),
    ))];
    let issues = plan["issues"].as_array().cloned().unwrap_or_default();
    let of = |sev: &str| {
        issues
            .iter()
            .filter(|i| i["severity"] == sev)
            .collect::<Vec<_>>()
    };
    for i in of("block") {
        lines.push(Line::Bad(format!("  block  {}", issue_line(i))));
        let fix = match i["fix"].as_str() {
            Some(fix) => safe(fix),
            None => guidance(i).to_owned(),
        };
        lines.push(Line::Dim(format!("         {fix}")));
    }
    for i in of("warn") {
        lines.push(Line::Warn(format!("  warn   {}", issue_line(i))));
    }
    let notes = of("info");
    if !notes.is_empty() {
        lines.push(Line::Dim(format!("  {} note(s)", notes.len())));
        // Code and place only: a note's message may quote the file, so it stays in --json.
        for i in notes {
            let mut line = format!("  info   {}", s(&i["code"]));
            let at = where_of(&i["location"]);
            if !at.is_empty() {
                line.push_str(&format!(" ({at})"));
            }
            lines.push(Line::Dim(line));
        }
    }
    for d in plan["deploy_issues"].as_array().into_iter().flatten() {
        lines.push(Line::Warn(format!(
            "  last deployment failed at {}: {}",
            s(&d["step"]),
            s(&d["code"])
        )));
    }
    let overrides: Vec<String> = plan["overrides"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|o| s(&o["setting"]))
        .collect();
    if !overrides.is_empty() {
        lines.push(Line::Warn(format!(
            "  Override: the compose file would replace settings changed in the console: {}.",
            overrides.join(", ")
        )));
        lines.push(Line::Dim(
            "         A deploy waits for someone to approve these override settings.".to_owned(),
        ));
    }
    lines.extend(review_lines(plan));
    if blocked(review) {
        let n = of("block").len();
        lines.push(Line::Bad(format!(
            "Blocked: {n} blocking issue(s). Fix them, then run iii cloud plan again."
        )));
    } else {
        lines.push(Line::Good(
            "No blocking issues. This is a read: nothing was deployed or approved.".to_owned(),
        ));
    }
    lines
}

/// What a person reads before they deploy, as lines: the monthly estimate, what changes, the risks, and whether a
/// person has to approve. Nothing when the plan carries no review.
fn review_lines(plan: &Value) -> Vec<Line> {
    let mut lines = Vec::new();
    if plan.get("requires_approval").is_none() {
        return lines;
    }
    let e = &plan["estimate"];
    match (e["subtotal"].as_str(), e["prices"]["version"].as_str()) {
        (Some(subtotal), Some(version)) => lines.push(Line::Plain(format!(
            "  Estimate  about {} {} a month at price list {} (not an invoice; {} things it cannot know)",
            to_the_cent(subtotal),
            s(&e["prices"]["currency"]),
            safe(version),
            e["gaps"].as_array().map_or(0, Vec::len),
        ))),
        _ => lines.push(Line::Dim(
            "  Estimate  none yet: the plan has blocking issues, or no price list is in effect.".to_owned(),
        )),
    }
    let c = &plan["changes"];
    let first = c["baseline"] != true;
    if first {
        lines.push(Line::Dim(
            "  Changes   first deployment: everything is new".to_owned(),
        ));
    }
    for section in ["workers", "groups", "resources", "routes", "variables"] {
        let list = |key: &str, mark: &str| -> Vec<String> {
            c[section][key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|n| format!("{mark}{}", safe(n)))
                .collect()
        };
        let mut parts = list("added", "+");
        parts.extend(list("removed", "-"));
        for x in c[section]["changed"].as_array().into_iter().flatten() {
            let fields: Vec<&str> = x["fields"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            parts.push(format!("~{} ({})", s(&x["name"]), safe(&fields.join(", "))));
        }
        if !parts.is_empty() && !first {
            lines.push(Line::Plain(format!(
                "  Changes   {section}: {}",
                parts.join(" ")
            )));
        }
    }
    for r in plan["risks"].as_array().into_iter().flatten() {
        lines.push(Line::Warn(format!(
            "  risk      {} {}: {}",
            s(&r["code"]),
            s(&r["subject"]),
            s(&r["message"])
        )));
        lines.push(Line::Dim(format!("            {}", s(&r["next"]))));
    }
    if plan["requires_approval"]["required"] == true {
        let why: Vec<String> = plan["requires_approval"]["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| s(&r["code"]))
            .collect();
        lines.push(Line::Warn(format!(
            "  A person must approve the deployment: {}.",
            why.join(", ")
        )));
    }
    lines
}

/// The plan is of the environment named in it (`plans.compute` fills `plan.environment` with the environment's
/// name): a plan of another environment than the key's is not shown as this one's.
fn same_environment(review: &Value, name: &str) -> Result<(), CliError> {
    if review["plan"]["environment"].as_str() == Some(name) {
        Ok(())
    } else {
        Err(odd("is of another environment than the API key's"))
    }
}

/// An estimate to the cent, as the console shows it: the API's subtotal is an exact decimal (`21.132984401`).
fn to_the_cent(amount: &str) -> String {
    amount
        .parse::<f64>()
        .map_or_else(|_| safe(amount), |a| format!("{a:.2}"))
}

/// What a person does about a blocking issue the API sent without a `fix`. Built from the code and `kind`
/// only: never from `context`, an excerpt, a variable or a value.
fn guidance(issue: &Value) -> &'static str {
    match issue["code"].as_str().unwrap_or("") {
        "SECRET_MISSING" => {
            "Set the missing secret in the console, in this environment's variables, then run iii cloud plan again."
        }
        "MANIFEST_NOT_FOUND" | "INVALID_MANIFEST" | "INVALID_COMPOSE_FILE" => {
            "Check the compose file: commit a valid one, or choose its path in the console (or pass --manifest), then plan again."
        }
        "LOCK_MISSING" | "INVALID_LOCK" => {
            "Commit an up-to-date lock file next to the compose file, then run iii cloud plan again."
        }
        "MCP_SERVER_PUBLIC_HTTP_UNSET" | "MCP_SERVER_UNAUTHENTICATED" => {
            "An MCP server would be public without an explicit decision. Protect it, or make public access deliberate in the compose file, then plan again."
        }
        _ => match issue["kind"].as_str() {
            Some("fix_in_repo") => {
                "Fix it in the repository, commit, then run iii cloud plan again."
            }
            Some("resolve_here") => {
                "Resolve it in the console, on this environment's page, then run iii cloud plan again."
            }
            _ => "Review it in the console, on this environment's page.",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_estimate_is_said_to_the_cent() {
        assert_eq!(to_the_cent("21.132984401"), "21.13");
        assert_eq!(to_the_cent("0"), "0.00");
        assert_eq!(to_the_cent("about\u{1b}[2J"), safe("about\u{1b}[2J"));
    }

    const FP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn review(can: bool, issues: Value) -> Value {
        json!({
            "can_deploy": can,
            "fingerprint": FP,
            "plan": {
                "environment": "production",
                "source": {"commit": "f0c2b9a", "branch": "main", "manifest": null, "manifest_sha256": "x"},
                "settings": {"build": {"command": "SECRET_BUILD_CMD", "source": "ui"}, "release": null, "healthcheck": null},
                "workers": [], "groups": [], "resources": [{"value": "postgres://u:pw@h"}],
                "variables": [{"name": "API_TOKEN", "value": "hunter2"}],
                "issues": issues,
                "deploy_issues": [{"code": "RELEASE_FAILED", "step": "release", "context": {"cmd": "rm -rf"}, "outcome": "failed"}],
                "overrides": [{"setting": "build", "console": "npm ci", "file": "pnpm i"}],
            }
        })
    }

    fn block() -> Value {
        json!({"code": "SECRET_MISSING", "severity": "block", "kind": "resolve_here",
               "location": {"resource": "database/main"}, "message": "Set it.", "fix": "Add the secret.",
               "excerpt": {"start_line": 1, "lines": ["PASSWORD=hunter2"]}})
    }

    fn warn() -> Value {
        json!({"code": "PORT_GUESSED", "severity": "warn", "kind": "fix_in_repo",
               "location": {"file": "iii.yaml", "line": 4}, "message": "Guessed."})
    }

    #[test]
    fn projection_keeps_only_allowed_fields() {
        let p = project(&review(false, json!([block(), warn()]))).unwrap();
        let text = p.to_string();
        for leak in [
            "hunter2",
            "SECRET_BUILD_CMD",
            "postgres://",
            "rm -rf",
            "npm ci",
            "pnpm i",
            "excerpt",
            "settings",
            "variables",
        ] {
            assert!(!text.contains(leak), "{leak} leaked: {text}");
        }
        assert_eq!(p["can_deploy"], false);
        assert_eq!(p["fingerprint"], FP);
        assert_eq!(p["plan"]["source"]["commit"], "f0c2b9a");
        assert_eq!(p["plan"]["issues"][0]["severity"], "block");
        assert_eq!(
            p["plan"]["issues"][1]["location"],
            json!({"file": "iii.yaml", "line": 4})
        );
        assert_eq!(
            p["plan"]["deploy_issues"][0],
            json!({"code": "RELEASE_FAILED", "step": "release", "outcome": "failed"})
        );
        assert_eq!(p["plan"]["overrides"], json!([{"setting": "build"}]));
        assert!(blocked(&p));
    }

    #[test]
    fn warnings_alone_do_not_block() {
        let p = project(&review(true, json!([warn()]))).unwrap();
        assert!(!blocked(&p));
        let lines = human(&p, "Acme / web / production");
        assert!(
            lines.iter().any(
                |l| matches!(l, Line::Warn(t) if t.contains("warn   PORT_GUESSED (iii.yaml:4)"))
            )
        );
        assert!(lines.iter().any(
            |l| matches!(l, Line::Warn(t) if t.contains("settings changed in the console: build"))
        ));
        assert!(
            matches!(lines.last(), Some(Line::Good(t)) if t.contains("nothing was deployed or approved"))
        );
    }

    #[test]
    fn blocks_are_named_with_their_fix() {
        let p = project(&review(false, json!([block()]))).unwrap();
        let lines = human(&p, "Acme / web / production");
        assert!(lines.contains(&Line::Bad(
            "  block  SECRET_MISSING (resource database/main): Set it.".to_owned()
        )));
        assert!(lines.contains(&Line::Dim("         Add the secret.".to_owned())));
        assert!(matches!(lines.last(), Some(Line::Bad(t)) if t.starts_with("Blocked: 1")));
        let all = format!("{lines:?}");
        assert!(!all.contains("hunter2") && !all.contains(FP));
    }

    #[test]
    fn inconsistent_can_deploy_is_an_error() {
        for wrong in [
            review(true, json!([block()])),
            review(false, json!([warn()])),
        ] {
            let fail = project(&wrong).unwrap_err();
            assert_eq!(fail.code, 1);
            assert!(fail.message.contains("can_deploy"), "{}", fail.message);
        }
    }

    #[test]
    fn malformed_answers_never_succeed() {
        let mut cases = Vec::new();
        let mut v = review(true, json!([]));
        v["fingerprint"] = json!("abc");
        cases.push(v);
        let mut v = review(true, json!([]));
        v["can_deploy"] = json!("yes");
        cases.push(v);
        let mut v = review(true, json!([]));
        v["plan"]["issues"] = json!(null);
        cases.push(v);
        let mut v = review(true, json!([]));
        v["plan"]["source"] = json!({});
        cases.push(v);
        cases.push(review(
            true,
            json!([{"code": "X", "severity": "fatal", "kind": null, "location": {}}]),
        ));
        cases.push(review(
            true,
            json!([{"code": "X", "severity": "warn", "kind": null}]),
        ));
        cases.push(json!({"error": {"code": "X"}}));
        cases.push(json!([]));
        for case in cases {
            let fail = project(&case).unwrap_err();
            assert_eq!(fail.code, 1);
            assert!(
                fail.message.starts_with("iii cloud's plan"),
                "{}",
                fail.message
            );
        }
    }

    /// Issues as `plans.compute` sends them: no `message` or `fix`, with `context`, `also_kind` and an excerpt.
    fn real(code: &str, kind: Value, location: Value) -> Value {
        json!({"code": code, "severity": "block", "kind": kind, "location": location,
               "context": {"names": ["STRIPE_KEY"], "value": "sk_live_hunter2"},
               "also_kind": ["resolve_here"],
               "excerpt": {"start_line": 2, "lines": ["STRIPE_KEY: sk_live_hunter2"]}})
    }

    #[test]
    fn real_answers_without_message_or_fix_get_safe_guidance() {
        let issues = json!([
            real(
                "SECRET_MISSING",
                json!("resolve_here"),
                json!({"resource": "database/main"})
            ),
            real(
                "MANIFEST_NOT_FOUND",
                json!("fix_in_repo"),
                json!({"file": "iii.yaml"})
            ),
            real(
                "LOCK_MISSING",
                json!("fix_in_repo"),
                json!({"file": "iii.yaml", "line": 3, "path": "containers.api"})
            ),
            real(
                "MCP_SERVER_PUBLIC_HTTP_UNSET",
                json!("fix_in_repo"),
                json!({"file": "iii.yaml", "line": 7})
            ),
            real(
                "WORKER_VERSION_REFUSED",
                json!("fix_in_repo"),
                json!({"file": "iii.yaml"})
            ),
            real(
                "LIMIT_EXCEEDED",
                json!("resolve_here"),
                json!({"setting": "runtimes"})
            ),
            real(
                "UNKNOWN_FUTURE_CODE",
                Value::Null,
                json!({"setting": "web"})
            ),
        ]);
        let mut answer = review(false, issues);
        answer["plan"]["deploy_issues"] = json!([]);
        answer["plan"].as_object_mut().unwrap().remove("overrides");
        let p = project(&answer).unwrap();
        let i = &p["plan"]["issues"];
        assert_eq!(i[0]["message"], Value::Null);
        assert_eq!(i[0]["fix"], Value::Null);
        assert_eq!(
            i[2]["location"],
            json!({"file": "iii.yaml", "line": 3, "path": "containers.api"})
        );
        assert_eq!(p["plan"]["overrides"], json!([]));
        assert_eq!(p["fingerprint"], FP);

        let lines = human(&p, "Acme / web / production");
        let all = format!("{lines:?}{p}");
        for leak in [
            "hunter2",
            "STRIPE_KEY",
            "excerpt",
            "context",
            "also_kind",
            FP,
        ] {
            assert!(!format!("{lines:?}").contains(leak), "{leak} leaked: {all}");
        }
        for leak in ["hunter2", "STRIPE_KEY", "excerpt", "context", "also_kind"] {
            assert!(!p.to_string().contains(leak), "{leak} leaked: {p}");
        }
        let dim = |t: &str| lines.contains(&Line::Dim(format!("         {t}")));
        assert!(lines.contains(&Line::Bad(
            "  block  SECRET_MISSING (resource database/main)".to_owned()
        )));
        assert!(dim(
            "Set the missing secret in the console, in this environment's variables, then run iii cloud plan again."
        ));
        assert!(lines.contains(&Line::Bad("  block  LOCK_MISSING (iii.yaml:3)".to_owned())));
        assert!(dim(
            "Commit an up-to-date lock file next to the compose file, then run iii cloud plan again."
        ));
        assert!(dim(
            "Check the compose file: commit a valid one, or choose its path in the console (or pass --manifest), then plan again."
        ));
        assert!(dim(
            "An MCP server would be public without an explicit decision. Protect it, or make public access deliberate in the compose file, then plan again."
        ));
        assert!(dim(
            "Fix it in the repository, commit, then run iii cloud plan again."
        ));
        assert!(dim(
            "Resolve it in the console, on this environment's page, then run iii cloud plan again."
        ));
        assert!(dim("Review it in the console, on this environment's page."));
        assert!(matches!(lines.last(), Some(Line::Bad(t)) if t.starts_with("Blocked: 7")));
    }

    #[test]
    fn a_plan_of_another_environment_is_refused() {
        let p = project(&review(true, json!([warn()]))).unwrap();
        assert!(same_environment(&p, "production").is_ok());
        let fail = same_environment(&p, "staging").unwrap_err();
        assert_eq!(fail.code, 1);
        assert!(fail.message.contains("another environment"));
    }

    use crate::cli::cloud::fake::{FakeCloud, Key, key_answer, staging};
    use crate::cli::cloud::session::{Session, Source};
    use std::path::Path;

    fn args() -> PlanArgs {
        PlanArgs {
            cloud: CloudUrlArgs {
                cloud_url: "https://x".into(),
            },
            env: Some("staging".into()),
            project: None,
            team: None,
            commit: None,
            upload: None,
            dir: None,
            manifest: None,
            json: false,
        }
    }

    /// The server's answer for the staging environment: `issues`, and the review fields of a plan.
    fn staging_plan(can: bool, issues: Value) -> Value {
        let mut answer = review(can, issues);
        answer["plan"]["environment"] = json!("staging");
        answer["plan"]["requires_approval"] = json!({"required": false, "reasons": []});
        answer
    }

    /// A fake iii cloud answering `plans::compute` with `answer`, connected as `source` with a key
    /// (or session) that holds `permissions`.
    async fn fake(
        dir: &Path,
        source: Source,
        permissions: &'static [&'static str],
        answer: Value,
    ) -> (FakeCloud, Cloud, crate::cli::cloud::fake::Uploads) {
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
        fake.answer("cloud::plans::compute", answer);
        let (cloud, uploads) = fake.connect(source, 0).await;
        (fake, cloud, uploads)
    }

    fn saved() -> Source {
        Source::Saved(Session {
            token: "iiia_x".into(),
            expires_at: None,
            email: None,
        })
    }

    const REMOTE: Option<&str> = Some("git@github.com:acme/web.git");

    /// The input of the one call of `plans::compute`, without the caller's id the engine adds.
    fn computed(fake: &FakeCloud) -> Value {
        let mut calls = fake.inputs("cloud::plans::compute");
        assert_eq!(calls.len(), 1);
        let mut input = calls.remove(0);
        input.as_object_mut().unwrap().remove("_caller_worker_id");
        input
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_branch_head_is_planned_from_the_servers_side_and_nothing_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud, uploads) = fake(
            dir.path(),
            saved(),
            &[],
            staging_plan(true, json!([warn()])),
        )
        .await;
        let out = Out::plain_json();
        assert_eq!(execute(&cloud, &out, &args(), REMOTE).await, Ok(0));
        assert_eq!(
            computed(&fake),
            json!({"team_id": "t1", "environment_id": "e1"}),
            "no commit, upload or manifest: the environment's branch head"
        );
        assert!(uploads.lock().unwrap().is_empty());
        let printed = out.printed.lock().unwrap();
        assert_eq!(printed[0]["can_deploy"], true);
        assert!(printed[0].get("analysis").is_none());
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("Plan of f0c2b9a for Acme / web / staging (staging)"),
            "{lines}"
        );
        assert!(
            lines.contains("warn   PORT_GUESSED (iii.yaml:4)"),
            "{lines}"
        );
        assert!(
            lines.contains("nothing was deployed or approved"),
            "{lines}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_and_a_manifest_are_passed_to_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud, _) = fake(dir.path(), saved(), &[], staging_plan(true, json!([]))).await;
        let mut args = args();
        args.commit = Some("f0c2b9a".into());
        args.manifest = Some("deploy/iii.yaml".into());
        assert_eq!(execute(&cloud, &Out::plain(), &args, REMOTE).await, Ok(0));
        assert_eq!(
            computed(&fake),
            json!({"team_id": "t1", "environment_id": "e1", "commit": "f0c2b9a", "manifest": "deploy/iii.yaml"})
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blocking_issue_exits_3_with_its_fix() {
        let dir = tempfile::tempdir().unwrap();
        let (_, cloud, _) = fake(
            dir.path(),
            saved(),
            &[],
            staging_plan(false, json!([block()])),
        )
        .await;
        let out = Out::plain();
        assert_eq!(execute(&cloud, &out, &args(), REMOTE).await, Ok(3));
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("block  SECRET_MISSING (resource database/main): Set it."),
            "{lines}"
        );
        assert!(
            lines
                .contains("Blocked: 1 blocking issue(s). Fix them, then run iii cloud plan again."),
            "{lines}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_is_sent_as_an_upload_and_the_servers_plan_of_it_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let app = tempfile::tempdir().unwrap();
        std::fs::write(app.path().join("iii.yaml"), "workers: []\n").unwrap();
        std::fs::write(app.path().join("main.ts"), "export {}\n").unwrap();
        let (fake, cloud, uploads) = fake(
            dir.path(),
            Source::Env,
            &["read", "deploy"],
            staging_plan(true, json!([])),
        )
        .await;
        let mut args = args();
        args.env = None;
        args.dir = Some(app.path().to_path_buf());
        let out = Out::plain_json();
        assert_eq!(execute(&cloud, &out, &args, None).await, Ok(0));
        assert_eq!(uploads.lock().unwrap().len(), 1, "the folder is sent once");
        assert_eq!(
            computed(&fake),
            json!({"team_id": "t1", "environment_id": "e1", "upload": "u1"})
        );
        // No deployment is created, whatever is sent.
        assert!(
            !fake
                .called()
                .iter()
                .any(|f| f.starts_with("cloud::deployments::"))
        );
        let printed = out.printed.lock().unwrap();
        assert_eq!(printed[0]["analysis"], "server");
        assert_eq!(printed[0]["upload"], "u1");
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains(
                "Analysed by iii cloud's server from the folder sent; nothing was deployed."
            ),
            "{lines}"
        );
        assert!(lines.contains("Sending 2 files"), "{lines}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_cannot_send_code_is_refused_before_anything_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let app = tempfile::tempdir().unwrap();
        std::fs::write(app.path().join("main.ts"), "x").unwrap();
        let (fake, cloud, uploads) = fake(
            dir.path(),
            Source::Env,
            &["read"],
            staging_plan(true, json!([])),
        )
        .await;
        let mut args = args();
        args.env = None;
        args.dir = Some(app.path().to_path_buf());
        let error = execute(&cloud, &Out::plain(), &args, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("lacks the `deploy` permission"),
            "{}",
            error.message
        );
        assert!(uploads.lock().unwrap().is_empty());
        assert!(fake.inputs("cloud::plans::compute").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_alone_plans_the_branch_head() {
        let dir = tempfile::tempdir().unwrap();
        let (_, cloud, _) = fake(
            dir.path(),
            Source::Env,
            &["read"],
            staging_plan(true, json!([])),
        )
        .await;
        let mut args = args();
        args.env = None;
        assert_eq!(execute(&cloud, &Out::plain(), &args, None).await, Ok(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_without_read_cannot_plan() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, cloud, _) = fake(
            dir.path(),
            Source::Env,
            &["deploy"],
            staging_plan(true, json!([])),
        )
        .await;
        let mut args = args();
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
        assert!(fake.inputs("cloud::plans::compute").is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plan_of_another_environment_or_a_refusal_of_the_server_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut other = staging_plan(true, json!([]));
        other["plan"]["environment"] = json!("production");
        let (_, cloud, _) = fake(dir.path(), saved(), &[], other).await;
        let error = execute(&cloud, &Out::plain(), &args(), REMOTE)
            .await
            .unwrap_err();
        assert_eq!(error.code, 1);
        assert!(
            error.message.contains("another environment"),
            "{}",
            error.message
        );

        let mut refusing = FakeCloud::start(dir.path()).await;
        refusing.answer(
            "cloud::identity::me",
            json!({"user": {}, "teams": [{"id": "t1", "slug": "acme", "name": "Acme"}]}),
        );
        refusing.answer("cloud::projects::list", json!({"projects": [{"id": "p1", "name": "web", "endpoint_slug": "web-x1", "repository": {"full_name": "acme/web"}}]}));
        refusing.answer(
            "cloud::environments::list",
            json!({"environments": [staging()]}),
        );
        refusing.refuse(
            "cloud::plans::compute",
            422,
            "VALIDATION_FAILED",
            "The commit is not in the repository.",
            "Push it, then plan again.",
        );
        let (cloud, _) = refusing.connect(saved(), 0).await;
        let error = execute(&cloud, &Out::plain(), &args(), REMOTE)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error
                .message
                .contains("The commit is not in the repository.")
                && error.message.contains("Push it, then plan again."),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_bad_manifest_is_refused_before_any_call() {
        let mut bad = args();
        bad.manifest = Some("a\nb".into());
        assert_eq!(check(&bad).unwrap_err().code, 2);
        bad.manifest = Some(String::new());
        assert_eq!(check(&bad).unwrap_err().code, 2);
        bad.manifest = Some("deploy/iii.yaml".into());
        assert!(check(&bad).is_ok());
    }
}
