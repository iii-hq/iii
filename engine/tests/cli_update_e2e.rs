//! `iii update` end to end: the real binary, against a local server that answers as the iii
//! registry does. Debug builds only: the variable that points lookups at another server does not
//! exist in a release build.
#![cfg(all(unix, debug_assertions))]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
};

use serde_json::json;
use sha2::{Digest, Sha256};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

const NEW: &str = "99.0.0";
const ARTIFACT: &str = "/download/iii/99.0.0/target";
/// Every target `iii update` may ask for on a unix machine.
const TARGETS: [&str; 5] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-gnu",
    "armv7-unknown-linux-gnueabihf",
];

/// A program that says it is `version`, as `iii --version` does.
fn program(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho {version}\n").into_bytes()
}

fn archive(program: &[u8]) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(program.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, "iii", program).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// The registry, with iii [`NEW`] as `latest`: its archive is `bytes`, published with `sha256`
/// and stored, as on the real one, behind a redirect to another host.
struct Registry {
    api: MockServer,
    cdn: MockServer,
}

impl Registry {
    async fn start(bytes: Vec<u8>, sha256: &str, targets: &[&str]) -> Self {
        let api = MockServer::start().await;
        let cdn = MockServer::start().await;
        let binaries: serde_json::Map<_, _> = targets
            .iter()
            .map(|target| {
                let build = json!({"url": format!("{}{ARTIFACT}", api.uri()), "sha256": sha256});
                (target.to_string(), build)
            })
            .collect();
        Mock::given(matchers::path("/download/iii"))
            .and(matchers::query_param("version", "latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "iii", "type": "executable", "version": NEW, "config": null,
                "visibility": "public", "binaries": binaries,
            })))
            .mount(&api)
            .await;
        Mock::given(matchers::path(ARTIFACT))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/iii.tar.gz", cdn.uri())),
            )
            .mount(&api)
            .await;
        Mock::given(matchers::path("/iii.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .mount(&cdn)
            .await;
        Self { api, cdn }
    }

    /// The paths asked for so far, none of which may carry a credential.
    async fn requests(&self) -> Vec<String> {
        let mut paths = Vec::new();
        for server in [&self.api, &self.cdn] {
            for request in server.received_requests().await.unwrap() {
                assert!(
                    !request.headers.contains_key("authorization"),
                    "{} got a token",
                    request.url
                );
                let agent = request.headers["user-agent"].to_str().unwrap();
                assert!(agent.starts_with("iii/"), "{agent}");
                paths.push(request.url.path().to_string());
            }
        }
        paths
    }

    async fn update(&self, home: &Path) -> Output {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_iii"))
            .arg("update")
            .env("HOME", home)
            // No other iii of this machine.
            .env("PATH", "/usr/bin:/bin")
            .env_remove("XDG_DATA_HOME")
            .env("III_RELEASE_API_URL", self.api.uri())
            .env("III_TELEMETRY_ENABLED", "false")
            .env("GITHUB_TOKEN", "github-secret")
            .env("III_GITHUB_TOKEN", "github-secret")
            .env("III_REGISTRY_TOKEN", "wdt_registry-secret")
            .output()
            .await
            .unwrap()
    }
}

/// A home with iii 0.1.0 where `iii update` installs it.
fn home() -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let iii = home.path().join(".local/bin/iii");
    std::fs::create_dir_all(iii.parent().unwrap()).unwrap();
    std::fs::write(&iii, program("0.1.0")).unwrap();
    std::fs::set_permissions(&iii, std::fs::Permissions::from_mode(0o755)).unwrap();
    (home, iii)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test]
async fn update_installs_the_registrys_latest_release_and_sends_no_token() {
    let archive = archive(&program(NEW));
    let sha256 = hex::encode(Sha256::digest(&archive));
    let registry = Registry::start(archive, &sha256, &TARGETS).await;
    let (home, iii) = home();

    let output = registry.update(home.path()).await;
    let said = stderr(&output);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("0.1.0") && said.contains(NEW), "{said}");
    assert_eq!(std::fs::read(&iii).unwrap(), program(NEW));
    let mode = std::fs::metadata(&iii).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    let asked = ["/download/iii", ARTIFACT, "/iii.tar.gz"];
    assert_eq!(registry.requests().await, asked);

    // Up to date now: looked up again, not downloaded again.
    let output = registry.update(home.path()).await;
    let said = stderr(&output);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("already up to date (v99.0.0)"), "{said}");
    let mut paths = registry.requests().await;
    paths.sort();
    assert_eq!(
        paths,
        ["/download/iii", "/download/iii", ARTIFACT, "/iii.tar.gz"]
    );
}

#[tokio::test]
async fn update_keeps_the_installed_iii_when_the_archive_is_not_the_published_one() {
    let registry = Registry::start(archive(&program(NEW)), &"0".repeat(64), &TARGETS).await;
    let (home, iii) = home();
    let output = registry.update(home.path()).await;
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("SHA-256 mismatch"), "{said}");
    assert_eq!(std::fs::read(&iii).unwrap(), program("0.1.0"));
}

#[tokio::test]
async fn update_says_when_the_release_has_no_build_for_this_machine() {
    let registry = Registry::start(Vec::new(), "", &["riscv64gc-unknown-linux-gnu"]).await;
    let (home, iii) = home();
    let output = registry.update(home.path()).await;
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("iii 99.0.0 has no build for"), "{said}");
    assert_eq!(std::fs::read(&iii).unwrap(), program("0.1.0"));
    assert_eq!(registry.requests().await, ["/download/iii"]);
}
