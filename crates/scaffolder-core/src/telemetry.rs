use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::fs;

use crate::runtime::check::Language;

const POSTHOG_PROJECT_API_KEY: &str = "phc_mmRHNXK6hkykVuxVp3JPn7R7sbo3ckSpEZLUKjofCWn6";
const POSTHOG_DEFAULT_HOST: &str = "https://e.iii.dev";
const POSTHOG_FALLBACK_HOST: &str = "https://us.i.posthog.com";
const TELEMETRY_SCHEMA_VERSION: u8 = 2;

fn telemetry_yaml_path() -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".iii")
        .join("telemetry.yaml")
}

/// Only the fields we need to read from the engine's `~/.iii/telemetry.yaml`.
#[derive(Deserialize)]
struct TelemetryYaml {
    version: Option<u8>,
    #[serde(default)]
    identity: IdentitySection,
}

#[derive(Deserialize, Default)]
struct IdentitySection {
    #[serde(default)]
    device_id: Option<String>,
}

/// Reads the device_id from the engine-managed `~/.iii/telemetry.yaml`.
/// Returns `None` if the file is missing, malformed, or has no device_id.
fn read_device_id() -> Option<String> {
    let contents = std::fs::read_to_string(telemetry_yaml_path()).ok()?;
    let state: TelemetryYaml = serde_yaml::from_str(&contents).ok()?;
    if state.version != Some(TELEMETRY_SCHEMA_VERSION) {
        return None;
    }
    state.identity.device_id.filter(|id| !id.is_empty())
}

/// Accepts `false`, `0`, `no`, or `off` case-insensitively, ignoring
/// surrounding whitespace. Kept in sync with the engine's
/// `telemetry::environment::env_opt_out`; the two crates share no dependency.
fn is_falsey(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "false" | "0" | "no" | "off"
    )
}

/// Whether `exe` sits in a Cargo target directory, which Cargo marks with a
/// `CACHEDIR.TAG` of its own.
fn is_in_cargo_target(exe: &Path) -> bool {
    exe.ancestors().skip(1).any(|dir| {
        std::fs::read_to_string(dir.join("CACHEDIR.TAG"))
            .is_ok_and(|tag| tag.contains("created by cargo"))
    })
}

/// True when this binary runs from the Cargo target directory it was built in,
/// so it is iii under development (`cargo run`, `cargo test`, or
/// `target/release/iii` run directly) and not an installed iii. Its usage data
/// stays off unless `III_TELEMETRY_ENABLED` is explicitly `true`, `1`, `yes`,
/// or `on`.
///
/// Decided from the path at run time rather than at compile time, so a release
/// needs no build flag that a workflow could forget to set.
pub fn is_source_build_optout() -> bool {
    let opted_in = std::env::var("III_TELEMETRY_ENABLED").is_ok_and(|val| {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        )
    });
    !opted_in && std::env::current_exe().is_ok_and(|exe| is_in_cargo_target(&exe))
}

/// The marker file a user creates by hand, `~/.iii/telemetry_dev_optout`. Kept
/// in sync with the engine's `telemetry::environment::is_dev_optout`.
fn has_optout_marker() -> bool {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".iii")
        .join("telemetry_dev_optout")
        .exists()
}

pub fn is_telemetry_disabled() -> bool {
    if std::env::var("III_TELEMETRY_ENABLED")
        .map(|val| is_falsey(&val))
        .unwrap_or(false)
    {
        return true;
    }
    if std::env::var("III_TELEMETRY_DEV").ok().as_deref() == Some("true") {
        return true;
    }
    if has_optout_marker() || is_source_build_optout() {
        return true;
    }
    const CI_VARS: &[&str] = &[
        "CI",
        "GITHUB_ACTIONS",
        "GITLAB_CI",
        "CIRCLECI",
        "JENKINS_URL",
        "TRAVIS",
        "BUILDKITE",
        "TF_BUILD",
        "CODEBUILD_BUILD_ID",
        "BITBUCKET_BUILD_NUMBER",
        "DRONE",
        "TEAMCITY_VERSION",
    ];
    CI_VARS.iter().any(|v| std::env::var(v).is_ok())
}

fn detect_is_container() -> bool {
    if std::env::var("III_CONTAINER").is_ok() {
        return true;
    }
    if std::env::var("KUBERNETES_SERVICE_HOST").is_ok() {
        return true;
    }
    Path::new("/.dockerenv").exists()
}

fn detect_install_method() -> &'static str {
    if let Ok(exe) = std::env::current_exe() {
        let path = exe.to_string_lossy();
        if path.contains(".cargo/bin") || path.contains("cargo-install") {
            return "cargo";
        }
        if path.contains("homebrew") || path.contains("Cellar") || path.contains("linuxbrew") {
            return "brew";
        }
        if path.contains("chocolatey") || path.contains("choco") {
            return "chocolatey";
        }
        if path.contains(".local/bin") {
            return "sh";
        }
    }
    "manual"
}

fn build_user_properties(tools_version: &str, device_id: &str) -> serde_json::Value {
    serde_json::json!({
        "environment.os": std::env::consts::OS,
        "environment.arch": std::env::consts::ARCH,
        "environment.cpu_cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        "environment.timezone": std::env::var("TZ").unwrap_or_else(|_| "Unknown".to_string()),
        "environment.machine_id": device_id,
        "environment.is_container": detect_is_container(),
        "env": std::env::var("III_ENV").unwrap_or_else(|_| "unknown".to_string()),
        "install_method": detect_install_method(),
        "cli_version": tools_version,
        "host_user_id": std::env::var("III_HOST_USER_ID").ok(),
    })
}

fn millis_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Serialize)]
struct ProductEvent {
    device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
    event_type: String,
    event_properties: serde_json::Value,
    user_properties: Option<serde_json::Value>,
    platform: String,
    os_name: String,
    app_version: String,
    time: i64,
    insert_id: String,
    ip: Option<String>,
}

#[derive(Serialize)]
struct PostHogPayload<'a> {
    api_key: &'a str,
    historical_migration: bool,
    batch: Vec<PostHogEvent>,
}

#[derive(Serialize)]
struct PostHogEvent {
    event: String,
    properties: serde_json::Value,
    uuid: String,
}

fn build_http_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()
}

fn posthog_user_mode(event_type: &str) -> &'static str {
    match event_type {
        "heartbeat" | "engine_stopped" => "using",
        _ => "building",
    }
}

fn posthog_batch_url(host: &str) -> String {
    format!("{}/batch/", host.trim_end_matches('/'))
}

fn resolve_posthog_host_override() -> Option<String> {
    std::env::var("POSTHOG_HOST")
        .ok()
        .filter(|host| !host.trim().is_empty())
}

fn resolve_posthog_host() -> (String, Option<&'static str>) {
    match resolve_posthog_host_override() {
        Some(explicit) => (explicit, None),
        None => (
            POSTHOG_DEFAULT_HOST.to_string(),
            Some(POSTHOG_FALLBACK_HOST),
        ),
    }
}

fn resolve_posthog_api_key() -> Option<String> {
    std::env::var("POSTHOG_PROJECT_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| {
            std::env::var("POSTHOG_API_KEY")
                .ok()
                .filter(|key| !key.trim().is_empty())
        })
        .or_else(|| {
            let key = POSTHOG_PROJECT_API_KEY.to_string();
            if key.trim().is_empty() {
                None
            } else {
                Some(key)
            }
        })
}

fn redact_path_string(value: &str) -> String {
    const PLACEHOLDER: &str = "<REDACTED_PATH>";

    if value.starts_with("~/") {
        return PLACEHOLDER.to_string();
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
        && value.starts_with(&home)
    {
        return PLACEHOLDER.to_string();
    }

    let unix_home_path = value
        .strip_prefix("/home/")
        .or_else(|| value.strip_prefix("/Users/"));
    if let Some(rest) = unix_home_path
        && rest.split('/').nth(1).is_some()
    {
        return PLACEHOLDER.to_string();
    }

    value.to_string()
}

fn redact_path_values(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            *s = redact_path_string(s);
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                redact_path_values(v);
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                redact_path_values(v);
            }
        }
        _ => {}
    }
}

fn build_posthog_payload<'a>(
    api_key: &'a str,
    event: &ProductEvent,
    event_properties: serde_json::Value,
    user_properties: Option<serde_json::Value>,
) -> PostHogPayload<'a> {
    let mut properties = serde_json::Map::new();
    properties.insert("distinct_id".into(), serde_json::json!(event.device_id));
    properties.insert("$process_person_profile".into(), serde_json::json!(false));
    properties.insert(
        "user_mode".into(),
        serde_json::json!(posthog_user_mode(&event.event_type)),
    );
    properties.insert("platform".into(), serde_json::json!(event.platform));
    properties.insert("os_name".into(), serde_json::json!(event.os_name));
    properties.insert("app_version".into(), serde_json::json!(event.app_version));
    if let Some(serde_json::Value::Object(user_props)) = user_properties {
        for (key, value) in user_props {
            properties.insert(key, value);
        }
    }
    if let serde_json::Value::Object(event_props) = event_properties {
        for (key, value) in event_props {
            properties.insert(key, value);
        }
    }

    PostHogPayload {
        api_key,
        historical_migration: false,
        batch: vec![PostHogEvent {
            event: event.event_type.clone(),
            properties: serde_json::Value::Object(properties),
            uuid: event.insert_id.clone(),
        }],
    }
}

async fn post_posthog(
    event: &ProductEvent,
    event_properties: serde_json::Value,
    user_properties: Option<serde_json::Value>,
) {
    let Some(key) = resolve_posthog_api_key() else {
        return;
    };
    let (host, fallback_host) = resolve_posthog_host();
    let Some(client) = build_http_client() else {
        return;
    };
    let payload = build_posthog_payload(&key, event, event_properties, user_properties);
    send_posthog_payload(&client, &host, fallback_host, &payload).await;
}

async fn send_posthog_payload(
    client: &reqwest::Client,
    host: &str,
    fallback_host: Option<&str>,
    payload: &PostHogPayload<'_>,
) {
    let primary_res = client
        .post(posthog_batch_url(host))
        .json(payload)
        .send()
        .await;
    if primary_res.is_err()
        && let Some(fb) = fallback_host
    {
        let _ = client
            .post(posthog_batch_url(fb))
            .json(payload)
            .send()
            .await;
    }
}

/// Sends a lightweight failure event when telemetry.yaml is missing.
/// Uses a throwaway device_id since we have no identity to attach to.
async fn send_telemetry_failed(platform: &str, tools_version: &str) {
    let event = ProductEvent {
        device_id: format!("unknown-{}", uuid::Uuid::new_v4()),
        user_id: None,
        event_type: "iii_tools_telemetry_failed".to_string(),
        event_properties: serde_json::json!({
            "reason": "telemetry_yaml_missing",
            "path": telemetry_yaml_path().to_string_lossy(),
        }),
        user_properties: None,
        platform: platform.to_string(),
        os_name: std::env::consts::OS.to_string(),
        app_version: tools_version.to_string(),
        time: millis_epoch(),
        insert_id: uuid::Uuid::new_v4().to_string(),
        ip: Some("$remote".to_string()),
    };
    let mut event_properties = event.event_properties.clone();
    let mut user_properties = event.user_properties.clone();
    redact_path_values(&mut event_properties);
    if let Some(props) = user_properties.as_mut() {
        redact_path_values(props);
    }
    post_posthog(&event, event_properties, user_properties).await;
}

async fn send_event(
    event_type: &str,
    platform: &str,
    tools_version: &str,
    event_properties: serde_json::Value,
) {
    let Some(device_id) = read_device_id() else {
        send_telemetry_failed(platform, tools_version).await;
        return;
    };
    let user_properties = Some(build_user_properties(tools_version, &device_id));
    let event = ProductEvent {
        device_id: device_id.clone(),
        user_id: None,
        event_type: event_type.to_string(),
        event_properties,
        user_properties,
        platform: platform.to_string(),
        os_name: std::env::consts::OS.to_string(),
        app_version: tools_version.to_string(),
        time: millis_epoch(),
        insert_id: uuid::Uuid::new_v4().to_string(),
        ip: Some("$remote".to_string()),
    };
    post_posthog(
        &event,
        event.event_properties.clone(),
        event.user_properties.clone(),
    )
    .await;
}

pub fn spawn_project_event(
    event_type: &'static str,
    platform: &'static str,
    tools_version: String,
    event_properties: serde_json::Value,
) -> Option<tokio::task::JoinHandle<()>> {
    if is_telemetry_disabled() {
        return None;
    }
    Some(tokio::spawn(async move {
        send_event(event_type, platform, &tools_version, event_properties).await;
    }))
}

/// Telemetry platform for a scaffolded product. iii is the only product the
/// scaffolder ships, so every product reports as `iii-tools`.
pub fn platform_for_product(_product_name: &str) -> &'static str {
    "iii-tools"
}

/// Persist a project's identity to `.iii/project.ini`.
///
/// `device_id` is optional: when provided, it's written as an additional
/// line so the engine telemetry pipeline can associate the project with the
/// host machine (e.g. for `III_HOST_USER_ID` Docker injection in
/// `iii project generate-docker`). Unset means "no device association",
/// matching the historical behavior used by the scaffolder TUI.
///
/// Values must not contain `\n` or `\r` — the function rejects them with
/// `InvalidInput` so a hostile project name can't smuggle additional INI
/// keys.
pub async fn write_project_ini(
    project_dir: &Path,
    project_id: &str,
    project_name: &str,
    template: &str,
    device_id: Option<&str>,
) -> Result<()> {
    for (k, v) in [
        ("project_id", project_id),
        ("project_name", project_name),
        ("source", template),
    ] {
        ensure_no_newline(k, v)?;
    }
    if let Some(d) = device_id {
        ensure_no_newline("device_id", d)?;
    }

    let dir = project_dir.join(".iii");
    fs::create_dir_all(&dir)
        .await
        .context("create .iii directory")?;
    let mut body = format!(
        "[project]\nproject_id={project_id}\nproject_name={project_name}\nsource={template}\n"
    );
    if let Some(d) = device_id {
        body.push_str(&format!("device_id={d}\n"));
    }
    fs::write(dir.join("project.ini"), body)
        .await
        .context("write project.ini")?;
    Ok(())
}

fn ensure_no_newline(key: &str, value: &str) -> Result<()> {
    if value.contains('\n') || value.contains('\r') {
        anyhow::bail!("{key} value must not contain newline characters");
    }
    Ok(())
}

pub async fn run_dependency_install(project_dir: &Path, langs: &[Language]) -> Result<()> {
    let mut failures: Vec<String> = Vec::new();

    // JS/TS: npm install at project root when package.json is present.
    let has_js_ts = langs
        .iter()
        .any(|l| matches!(l, Language::TypeScript | Language::JavaScript));
    if has_js_ts && project_dir.join("package.json").exists() {
        let res = tokio::process::Command::new("npm")
            .args(["install"])
            .current_dir(project_dir)
            .status()
            .await;
        match res {
            Ok(s) if s.success() => {}
            Ok(s) => failures.push(format!("npm install: exit {}", s)),
            Err(e) => failures.push(format!("npm install: {}", e)),
        }
    }

    // Python: prefer `uv sync`, fall back to pip/pip3 on requirements.txt.
    // Run independently of the JS branch above so mixed-language projects
    // (e.g. TS + Python in the quickstart) install both.
    let has_python = langs.contains(&Language::Python);
    let has_pyproject = project_dir.join("pyproject.toml").exists();
    let has_requirements = project_dir.join("requirements.txt").exists();
    if has_python && (has_pyproject || has_requirements) {
        let mut python_ok = false;
        let mut python_attempts: Vec<String> = Vec::new();

        if has_pyproject {
            let uv = tokio::process::Command::new("uv")
                .args(["sync"])
                .current_dir(project_dir)
                .status()
                .await;
            match uv {
                Ok(s) if s.success() => python_ok = true,
                Ok(s) => python_attempts.push(format!("uv sync: exit {}", s)),
                Err(e) => python_attempts.push(format!("uv sync: {}", e)),
            }
        }
        if !python_ok && has_requirements {
            for bin in ["pip", "pip3"] {
                let res = tokio::process::Command::new(bin)
                    .args(["install", "-r", "requirements.txt"])
                    .current_dir(project_dir)
                    .status()
                    .await;
                match res {
                    Ok(s) if s.success() => {
                        python_ok = true;
                        break;
                    }
                    Ok(s) => python_attempts.push(format!("{}: exit {}", bin, s)),
                    Err(e) => python_attempts.push(format!("{}: {}", bin, e)),
                }
            }
        }

        if !python_ok {
            failures.extend(python_attempts);
        }
    }

    if !failures.is_empty() {
        eprintln!(
            "Warning: dependency install incomplete - some installers did not succeed ({}). Install manually in {}.",
            failures.join(", "),
            project_dir.display()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    #[test]
    fn project_ini_body_format() {
        let s = format!(
            "[project]\nproject_id={}\nproject_name={}\nsource={}\n",
            "abc", "my-app", "quickstart"
        );
        assert!(s.contains("project_id=abc"));
        assert!(s.contains("project_name=my-app"));
        assert!(s.contains("source=quickstart"));
    }

    #[tokio::test]
    async fn write_project_ini_includes_source() {
        let tmp = tempfile::tempdir().unwrap();
        write_project_ini(tmp.path(), "proj-1", "my-proj", "quickstart", None)
            .await
            .unwrap();
        let contents =
            std::fs::read_to_string(tmp.path().join(".iii").join("project.ini")).unwrap();
        assert!(contents.contains("project_id=proj-1"));
        assert!(contents.contains("project_name=my-proj"));
        assert!(contents.contains("source=quickstart"));
        assert!(!contents.contains("device_id="));
    }

    #[tokio::test]
    async fn write_project_ini_with_custom_template() {
        let tmp = tempfile::tempdir().unwrap();
        write_project_ini(
            tmp.path(),
            "proj-2",
            "other",
            "multi-worker-orchestration",
            None,
        )
        .await
        .unwrap();
        let contents =
            std::fs::read_to_string(tmp.path().join(".iii").join("project.ini")).unwrap();
        assert!(contents.contains("source=multi-worker-orchestration"));
    }

    #[tokio::test]
    async fn write_project_ini_with_device_id() {
        let tmp = tempfile::tempdir().unwrap();
        write_project_ini(tmp.path(), "p", "n", "init", Some("device-abc"))
            .await
            .unwrap();
        let contents =
            std::fs::read_to_string(tmp.path().join(".iii").join("project.ini")).unwrap();
        assert!(contents.contains("device_id=device-abc"));
    }

    #[tokio::test]
    async fn write_project_ini_rejects_newline_in_value() {
        let tmp = tempfile::tempdir().unwrap();
        let err = write_project_ini(tmp.path(), "p", "evil\nproject_id=spoofed", "init", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not contain newline"));
    }

    #[test]
    fn read_device_id_returns_none_when_no_file() {
        // Unless the engine has written telemetry.yaml, this may be None.
        // We just verify it doesn't panic.
        let _ = read_device_id();
    }

    /// Points telemetry at a mock PostHog for the duration of one test.
    ///
    /// The host is process-wide, so every test that uses it shares the
    /// `home_env` serial group with the ones that move `HOME`.
    struct MockHost;

    impl MockHost {
        fn set(uri: &str) -> Self {
            unsafe {
                std::env::set_var("POSTHOG_HOST", uri);
            }
            Self
        }
    }

    impl Drop for MockHost {
        fn drop(&mut self) {
            unsafe {
                std::env::remove_var("POSTHOG_HOST");
            }
        }
    }

    async fn mock_posthog() -> MockServer {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/batch/"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock_server)
            .await;
        mock_server
    }

    #[test]
    fn a_binary_under_a_cargo_target_is_a_source_build_and_a_copy_elsewhere_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n\
             # This file is a cache directory tag created by cargo.\n",
        )
        .unwrap();

        for exe in [
            "debug/iii",
            "release/iii",
            "aarch64-apple-darwin/release/iii",
        ] {
            assert!(is_in_cargo_target(&target.join(exe)), "{exe}");
        }
        assert!(!is_in_cargo_target(&tmp.path().join(".local/bin/iii")));

        // Another tool's cache tag says nothing about how iii was built.
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("CACHEDIR.TAG"), "created by another tool\n").unwrap();
        assert!(!is_in_cargo_target(&cache.join("iii")));
    }

    #[test]
    #[serial_test::serial(home_env)]
    fn this_test_binary_reports_only_when_asked_to() {
        let previous = std::env::var_os("III_TELEMETRY_ENABLED");
        for (value, off) in [
            (None, true),
            (Some(""), true),
            (Some("false"), true),
            (Some("true"), false),
            (Some(" ON "), false),
        ] {
            unsafe {
                match value {
                    Some(value) => std::env::set_var("III_TELEMETRY_ENABLED", value),
                    None => std::env::remove_var("III_TELEMETRY_ENABLED"),
                }
            }
            assert_eq!(is_source_build_optout(), off, "{value:?}");
        }
        unsafe {
            match previous {
                Some(value) => std::env::set_var("III_TELEMETRY_ENABLED", value),
                None => std::env::remove_var("III_TELEMETRY_ENABLED"),
            }
        }
    }

    #[test]
    #[serial_test::serial(home_env)]
    fn the_marker_file_opts_the_scaffolder_out() {
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }
        let before = has_optout_marker();
        std::fs::create_dir_all(tmp.path().join(".iii")).unwrap();
        std::fs::write(tmp.path().join(".iii/telemetry_dev_optout"), "").unwrap();
        let after = has_optout_marker();
        unsafe {
            match previous {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
        }
        assert!(!before, "no opt-out before the marker file exists");
        assert!(after, "the marker file opts out");
    }

    #[tokio::test]
    #[serial_test::serial(home_env)]
    async fn sends_failed_event_when_yaml_missing() {
        let mock_server = mock_posthog().await;
        let _host = MockHost::set(&mock_server.uri());

        // Point HOME at a temp dir so telemetry.yaml won't exist
        let tmp = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }

        send_event(
            "project_created",
            "iii-tools",
            "0.3.0",
            serde_json::json!({"project_id": "test-id"}),
        )
        .await;

        unsafe {
            std::env::remove_var("HOME");
        }

        let requests: Vec<Request> = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);

        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let event = &body["batch"][0];
        assert_eq!(event["event"], "iii_tools_telemetry_failed");
        assert_eq!(event["properties"]["reason"], "telemetry_yaml_missing");
    }

    #[tokio::test]
    #[serial_test::serial(home_env)]
    async fn sends_normal_event_when_yaml_exists() {
        let mock_server = mock_posthog().await;
        let _host = MockHost::set(&mock_server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let iii_dir = tmp.path().join(".iii");
        std::fs::create_dir_all(&iii_dir).unwrap();
        std::fs::write(
            iii_dir.join("telemetry.yaml"),
            "version: 2\nidentity:\n  device_id: test-device-abc\n",
        )
        .unwrap();

        unsafe {
            std::env::set_var("HOME", tmp.path());
        }

        send_event(
            "project_created",
            "iii-tools",
            "0.3.0",
            serde_json::json!({
                "project_id": "test-id",
                "project_name": "my-project",
                "template": "quickstart",
                "product": "iii",
            }),
        )
        .await;

        unsafe {
            std::env::remove_var("HOME");
        }

        let requests: Vec<Request> = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);

        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let event = &body["batch"][0];
        assert_eq!(event["event"], "project_created");
        assert_eq!(event["properties"]["distinct_id"], "test-device-abc");
        assert!(event.get("user_id").is_none(), "user_id should not be sent");
        assert_eq!(event["properties"]["project_id"], "test-id");
    }

    #[test]
    fn posthog_payload_marks_project_created_as_active_development() {
        let event = ProductEvent {
            device_id: "device-1".to_string(),
            user_id: None,
            event_type: "project_created".to_string(),
            event_properties: serde_json::json!({
                "project_id": "proj-1",
                "template": "quickstart",
            }),
            user_properties: Some(serde_json::json!({
                "cli_version": "0.3.0",
            })),
            platform: "iii-tools".to_string(),
            os_name: "linux".to_string(),
            app_version: "0.3.0".to_string(),
            time: 1,
            insert_id: "insert-1".to_string(),
            ip: Some("$remote".to_string()),
        };
        let payload = build_posthog_payload(
            "phc_test",
            &event,
            event.event_properties.clone(),
            event.user_properties.clone(),
        );
        let json = serde_json::to_value(payload).unwrap();
        let event = &json["batch"][0];

        assert_eq!(json["api_key"], "phc_test");
        assert_eq!(event["event"], "project_created");
        assert_eq!(event["uuid"], "insert-1");
        assert_eq!(event["properties"]["distinct_id"], "device-1");
        assert_eq!(event["properties"]["$process_person_profile"], false);
        assert_eq!(event["properties"]["user_mode"], "building");
        assert_eq!(event["properties"]["project_id"], "proj-1");
        assert_eq!(event["properties"]["cli_version"], "0.3.0");
    }

    #[test]
    #[serial_test::serial(home_env)]
    fn resolve_posthog_host_ignores_empty_env() {
        unsafe {
            std::env::set_var("POSTHOG_HOST", "   ");
        }
        assert_eq!(
            resolve_posthog_host(),
            (
                POSTHOG_DEFAULT_HOST.to_string(),
                Some(POSTHOG_FALLBACK_HOST)
            )
        );
        unsafe {
            std::env::remove_var("POSTHOG_HOST");
        }
    }

    #[test]
    #[serial_test::serial(home_env)]
    fn resolve_posthog_host_disables_fallback_for_explicit_override() {
        unsafe {
            std::env::set_var("POSTHOG_HOST", "https://e.iii.dev/");
        }
        assert_eq!(
            resolve_posthog_host(),
            ("https://e.iii.dev/".to_string(), None)
        );
        unsafe {
            std::env::remove_var("POSTHOG_HOST");
        }
    }

    #[tokio::test]
    async fn send_posthog_payload_uses_primary_and_skips_fallback_on_success() {
        let primary = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/batch/"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&primary)
            .await;

        let fallback = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/batch/"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&fallback)
            .await;

        let client = build_http_client().expect("http client");
        let event = ProductEvent {
            device_id: "dev-1".to_string(),
            user_id: None,
            event_type: "project_created".to_string(),
            event_properties: serde_json::json!({}),
            user_properties: None,
            platform: "iii-tools".to_string(),
            os_name: "linux".to_string(),
            app_version: "0.27.1".to_string(),
            time: 1700000000000,
            insert_id: "ins-1".to_string(),
            ip: Some("$remote".to_string()),
        };
        let payload = build_posthog_payload("phc_test", &event, serde_json::json!({}), None);
        send_posthog_payload(&client, &primary.uri(), Some(&fallback.uri()), &payload).await;
        primary.verify().await;
        fallback.verify().await;
    }

    #[tokio::test]
    async fn send_posthog_payload_falls_back_on_transport_error() {
        let fallback = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/batch/"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&fallback)
            .await;

        let client = build_http_client().expect("http client");
        let event = ProductEvent {
            device_id: "dev-1".to_string(),
            user_id: None,
            event_type: "project_created".to_string(),
            event_properties: serde_json::json!({}),
            user_properties: None,
            platform: "iii-tools".to_string(),
            os_name: "linux".to_string(),
            app_version: "0.27.1".to_string(),
            time: 1700000000000,
            insert_id: "ins-1".to_string(),
            ip: Some("$remote".to_string()),
        };
        let payload = build_posthog_payload("phc_test", &event, serde_json::json!({}), None);
        send_posthog_payload(
            &client,
            "http://127.0.0.1:1",
            Some(&fallback.uri()),
            &payload,
        )
        .await;
        fallback.verify().await;
    }

    #[test]
    #[serial_test::serial(home_env)]
    fn resolve_posthog_api_key_ignores_empty_env_before_fallback() {
        unsafe {
            std::env::set_var("POSTHOG_PROJECT_API_KEY", "   ");
            std::env::set_var("POSTHOG_API_KEY", "fallback-key");
        }
        assert_eq!(resolve_posthog_api_key().as_deref(), Some("fallback-key"));
        unsafe {
            std::env::remove_var("POSTHOG_PROJECT_API_KEY");
            std::env::remove_var("POSTHOG_API_KEY");
        }
    }

    #[test]
    #[serial_test::serial(home_env)]
    fn redact_path_values_removes_home_paths() {
        unsafe {
            std::env::set_var("HOME", "/Users/alice");
        }
        let mut value = serde_json::json!({
            "path": "/Users/alice/.iii/telemetry.yaml",
            "nested": { "other": "/home/bob/.iii/telemetry.yaml" },
            "tilde": "~/.iii/telemetry.yaml",
            "safe": "/var/tmp/telemetry.yaml",
        });
        redact_path_values(&mut value);
        assert_eq!(value["path"], "<REDACTED_PATH>");
        assert_eq!(value["nested"]["other"], "<REDACTED_PATH>");
        assert_eq!(value["tilde"], "<REDACTED_PATH>");
        assert_eq!(value["safe"], "/var/tmp/telemetry.yaml");
        unsafe {
            std::env::remove_var("HOME");
        }
    }
}
