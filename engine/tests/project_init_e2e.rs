//! End-to-end tests for `iii project init` and `iii project generate-docker`.
//! Exercises the real binary so subcommand routing and filesystem state are
//! both verified.
//!
//! All tests pass `--template-dir` pointing at `engine/tests/fixtures/templates`
//! so they don't depend on the canonical `iii-hq/templates` repo being
//! reachable. The fixtures mirror what's in iii-hq/templates#2; if those
//! ever drift, copy them back over.

use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

fn iii_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_iii"))
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("templates")
}

fn assert_compose_mounts_engine_data_volume(project: &Path) {
    let compose = std::fs::read_to_string(project.join("docker-compose.yml")).unwrap();
    assert!(
        compose.contains("- iii_data:/app/data"),
        "docker-compose.yml should mount writable engine data, got:\n{compose}"
    );
    assert!(
        compose.contains("volumes:\n  iii_data:"),
        "docker-compose.yml should declare the iii_data named volume, got:\n{compose}"
    );
}

fn assert_compose_reads_env_file(project_dir: &Path) {
    let compose = std::fs::read_to_string(project_dir.join("docker-compose.yml")).unwrap();
    assert!(
        compose.contains("env_file: .env"),
        "docker-compose.yml should pass the generated .env into the engine container, got:\n{compose}"
    );
}

#[test]
fn project_init_creates_minimum_scaffold() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(dir.path().join(".iii").join("project.ini").exists());
    assert!(dir.path().join("config.yaml").exists());
    assert!(dir.path().join(".gitignore").exists());
}

#[test]
fn project_init_accepts_positional_name() {
    let parent = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "myapp", "--template-dir"])
        .arg(fixtures())
        .current_dir(parent.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "init <name> failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let project = parent.path().join("myapp");
    assert!(project.join(".iii").join("project.ini").exists());
    assert!(project.join("config.yaml").exists());
}

#[test]
fn project_init_preserves_project_id_and_user_edits_on_rerun() {
    let dir = tempdir().unwrap();
    let out1 = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("first init");
    assert!(
        out1.status.success(),
        "first init must succeed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let ini1 = std::fs::read_to_string(dir.path().join(".iii").join("project.ini")).unwrap();

    let config_path = dir.path().join("config.yaml");
    let edited = "# user-edited config\nworkers: []\n";
    std::fs::write(&config_path, edited).unwrap();

    let out2 = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("second init");
    assert!(
        out2.status.success(),
        "second init must preserve existing project state: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let ini2 = std::fs::read_to_string(dir.path().join(".iii").join("project.ini")).unwrap();

    let id_of = |s: &str| {
        s.lines()
            .find_map(|l| l.trim().strip_prefix("project_id="))
            .map(|v| v.trim().to_string())
            .expect("project_id present")
    };
    assert_eq!(id_of(&ini1), id_of(&ini2));
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), edited);
}

#[test]
fn project_init_with_empty_directory_flag_errors_clearly() {
    let out = iii_bin()
        .args(["project", "init", "--template-dir", ".", "--directory", ""])
        .output()
        .expect("failed to run iii");
    assert!(
        !out.status.success(),
        "empty --directory should fail to parse"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("directory argument cannot be empty"),
        "expected explicit empty-arg message:\n{stderr}"
    );
}

#[test]
fn project_init_writes_device_id_into_project_ini() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(out.status.success());

    let ini = std::fs::read_to_string(dir.path().join(".iii").join("project.ini")).unwrap();
    let device_id_line = ini
        .lines()
        .find(|l| l.starts_with("device_id="))
        .expect("project.ini should contain device_id=");
    let value = device_id_line.trim_start_matches("device_id=").trim();
    assert!(!value.is_empty(), "device_id should not be empty");
}

#[test]
fn project_init_with_docker_flag_writes_docker_assets_with_device_id() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "--docker", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "init --docker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(dir.path().join("Dockerfile").exists());
    assert!(dir.path().join("docker-compose.yml").exists());
    assert!(dir.path().join(".env").exists());
    assert_compose_mounts_engine_data_volume(dir.path());
    assert_compose_reads_env_file(dir.path());

    let ini = std::fs::read_to_string(dir.path().join(".iii").join("project.ini")).unwrap();
    let device_id_in_ini = ini
        .lines()
        .find_map(|l| l.strip_prefix("device_id="))
        .map(|v| v.trim().to_string())
        .expect("project.ini missing device_id");

    let dockerfile = std::fs::read_to_string(dir.path().join("Dockerfile")).unwrap();
    assert!(
        dockerfile.contains(&format!("ENV III_HOST_USER_ID={device_id_in_ini}")),
        "Dockerfile should bake the literal device_id, got:\n{dockerfile}"
    );
    assert!(
        !dockerfile.contains("__III_DEVICE_ID__"),
        "placeholder must be substituted, got:\n{dockerfile}"
    );

    let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
    assert!(
        !env.contains("III_HOST_USER_ID"),
        ".env should no longer carry III_HOST_USER_ID, got:\n{env}"
    );
}

#[test]
fn project_generate_docker_uses_existing_project_ini_device_id() {
    let dir = tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".iii")).unwrap();
    std::fs::write(
        dir.path().join(".iii").join("project.ini"),
        "[project]\ndevice_id=preseeded-xyz\n",
    )
    .unwrap();

    let out = iii_bin()
        .args(["project", "generate-docker", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "generate-docker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let dockerfile = std::fs::read_to_string(dir.path().join("Dockerfile")).unwrap();
    assert!(
        dockerfile.contains("ENV III_HOST_USER_ID=preseeded-xyz"),
        "Dockerfile should bake the existing device_id, got:\n{dockerfile}"
    );
    assert_compose_mounts_engine_data_volume(dir.path());
    assert_compose_reads_env_file(dir.path());

    let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
    assert!(
        !env.contains("III_HOST_USER_ID"),
        ".env should no longer carry III_HOST_USER_ID, got:\n{env}"
    );
}

#[test]
fn project_init_errors_on_non_empty_dir_without_override() {
    // A pre-existing user file in the target directory should make init
    // refuse to scaffold (we'd otherwise silently overwrite it via
    // scaffolder-core's copy_template).
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), "# my project\n").unwrap();
    let out = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        !out.status.success(),
        "init should refuse a non-empty directory without --allow-non-empty"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("contains README.md") || stderr.contains("cannot be initialized"),
        "expected non-empty error message:\n{stderr}"
    );
    assert!(
        stderr.contains("--allow-non-empty"),
        "error should suggest --allow-non-empty:\n{stderr}"
    );
    let readme = std::fs::read_to_string(dir.path().join("README.md")).unwrap();
    assert_eq!(readme, "# my project\n", "user file must be untouched");
}

#[test]
fn project_init_with_allow_non_empty_succeeds() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), "# my project\n").unwrap();
    let out = iii_bin()
        .args(["project", "init", "--allow-non-empty", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "init --allow-non-empty failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.path().join(".iii").join("project.ini").exists());
    assert!(dir.path().join("config.yaml").exists());
    // README.md isn't in the bare template's file list, so the user's copy
    // is left in place.
    assert!(dir.path().join("README.md").exists());
}

#[test]
fn project_init_into_dir_with_only_hidden_files_succeeds() {
    // A directory that only contains hidden dotfiles (e.g. a freshly
    // `git init`'d project) should not trigger the non-empty guard.
    let dir = tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let out = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "init in a dir with only .git/ should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn project_init_prints_next_steps_with_docs_link() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Next steps"),
        "expected 'Next steps' block in output:\n{stderr}"
    );
    assert!(
        stderr.contains("iii.dev/docs/quickstart"),
        "expected docs link in output:\n{stderr}"
    );
    assert!(
        stderr.contains("worker-compose.yaml") && stderr.contains("iii compose --up"),
        "next steps should mention Compose:\n{stderr}"
    );
}

#[test]
fn project_generate_docker_warns_when_no_project_ini() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "generate-docker", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        out.status.success(),
        "generate-docker should still succeed, just warn"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning:"),
        "expected 'warning:' label in output:\n{stderr}"
    );
    assert!(
        stderr.contains("iii project init"),
        "warning should suggest running iii project init:\n{stderr}"
    );
}

#[test]
fn project_init_rejects_yes_flag() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "--yes", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        !out.status.success(),
        "init should reject --yes after removal"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unexpected argument") || stderr.contains("--yes"),
        "expected clap rejection mentioning --yes:\n{stderr}"
    );
}

#[test]
fn project_init_rejects_languages_flag() {
    let dir = tempdir().unwrap();
    let out = iii_bin()
        .args(["project", "init", "--languages", "ts", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(dir.path())
        .output()
        .expect("failed to run iii");
    assert!(
        !out.status.success(),
        "init should reject --languages after removal"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unexpected argument") || stderr.contains("--languages"),
        "expected clap rejection mentioning --languages:\n{stderr}"
    );
}

#[test]
#[cfg(unix)]
fn project_init_failure_emits_problem_cause_fix() {
    let out = iii_bin()
        .args([
            "project",
            "init",
            "--template-dir",
            ".",
            "--directory",
            "/dev/null/cannot-create",
        ])
        .output()
        .expect("failed to run iii");
    assert!(
        !out.status.success(),
        "init should fail when target dir cannot be created"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error:"),
        "stderr should contain 'error:':\n{stderr}"
    );
    assert!(
        stderr.contains("cause:"),
        "stderr should contain 'cause:':\n{stderr}"
    );
    assert!(
        stderr.contains("fix:"),
        "stderr should contain 'fix:':\n{stderr}"
    );
}

/// Runs `iii project init` with `III_TELEMETRY_ENABLED` as given and telemetry
/// pointed at `posthog`, in a throwaway HOME so the run reads and writes no
/// real `~/.iii`. No other opt-out reaches the run.
fn init_reporting_to(
    posthog: &str,
    enabled: Option<&str>,
    home: &Path,
    project: &Path,
) -> std::process::Output {
    let mut cmd = iii_bin();
    cmd.args(["project", "init", "--template-dir"])
        .arg(fixtures())
        .arg("--directory")
        .arg(project)
        .current_dir(home)
        .env("HOME", home)
        .env("POSTHOG_HOST", posthog)
        .env_remove("III_PROJECT_ROOT")
        .env_remove("III_TELEMETRY_ENABLED")
        .env_remove("III_TELEMETRY_DEV");
    if let Some(enabled) = enabled {
        cmd.env("III_TELEMETRY_ENABLED", enabled);
    }
    for ci in [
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
    ] {
        cmd.env_remove(ci);
    }
    cmd.output().expect("failed to run iii")
}

/// Every event the mock PostHog has received, across all batches.
async fn received_events(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).ok())
        .flat_map(|body| body["batch"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn named<'a>(events: &'a [serde_json::Value], name: &str) -> Vec<&'a serde_json::Value> {
    events.iter().filter(|e| e["event"] == name).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn bare_init_reports_project_created_once_per_project() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/batch/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let home = tempdir().unwrap();
    let project = home.path().join("my-bare-app");

    let first = init_reporting_to(&server.uri(), Some("true"), home.path(), &project);
    assert!(
        first.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let events = received_events(&server).await;
    let created = named(&events, "project_created");
    assert_eq!(created.len(), 1, "events: {events:#?}");
    let ini = std::fs::read_to_string(project.join(".iii").join("project.ini")).unwrap();
    let project_id = ini
        .lines()
        .find_map(|l| l.trim().strip_prefix("project_id="))
        .unwrap()
        .trim()
        .to_string();
    let props = &created[0]["properties"];
    assert_eq!(props["project_id"], project_id.as_str());
    assert_eq!(props["project_name"], "my-bare-app");
    assert_eq!(props["template"], "bare");
    assert_eq!(props["product"], "iii");
    assert_eq!(named(&events, "project_init_succeeded").len(), 1);
    assert!(named(&events, "iii_tools_telemetry_failed").is_empty());

    // Re-init keeps the project_id, so it is the same project: no second
    // project_created.
    let second = init_reporting_to(&server.uri(), Some("true"), home.path(), &project);
    assert!(second.status.success());
    let events = received_events(&server).await;
    assert_eq!(
        named(&events, "project_created").len(),
        1,
        "events: {events:#?}"
    );
    assert_eq!(named(&events, "project_init_succeeded").len(), 2);
}

/// The binary under test runs from `target/`, as every `cargo run` and
/// `target/release/iii` does: that is work on iii, not use of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_built_from_source_reports_nothing_unless_asked_to() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let home = tempdir().unwrap();

    let silent = init_reporting_to(
        &server.uri(),
        None,
        home.path(),
        &home.path().join("silent-app"),
    );
    assert!(
        silent.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&silent.stderr)
    );
    let events = received_events(&server).await;
    assert!(events.is_empty(), "events: {events:#?}");

    // The same run does report when asked, so the silence above is the opt-out.
    let asked = init_reporting_to(
        &server.uri(),
        Some("true"),
        home.path(),
        &home.path().join("asked-app"),
    );
    assert!(asked.status.success());
    let events = received_events(&server).await;
    assert_eq!(
        named(&events, "project_created").len(),
        1,
        "events: {events:#?}"
    );
}
