// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Publishing a bundle as a private registry worker: the registry CLI's flow (release, assets,
//! presigned upload, publish) with the publish key (`X-API-Key`).

use std::path::Path;
use std::time::Duration;

use iii_compose::registry::{RegistryArtifact, ResolvedPackage};
use reqwest::{Method, StatusCode};
use semver::Version;
use serde_json::{Value, json};

use super::CliError;
use super::bundle::Bundle;

const KEY_ENV: &str = "REGISTRY_API_KEY";
const URL_ENV: &str = "III_REGISTRY_URL";

pub struct Registry {
    http: reqwest::Client,
    base: String,
    key: String,
}

/// The key the `registry` CLI saved, or the variable CI sets: [`KEY_ENV`], else
/// `~/.iii/registry-api-key`.
fn load_key(env: Option<String>, home: Option<&Path>) -> Result<String, CliError> {
    let from_env = env.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
    let from_file = || {
        let text = std::fs::read_to_string(home?.join(".iii/registry-api-key")).ok()?;
        Some(text.trim().to_string()).filter(|k| !k.is_empty())
    };
    from_env.or_else(from_file).ok_or_else(|| {
        CliError::usage(format!(
            "no registry publish key: run `registry login`, or set {KEY_ENV} (in CI)"
        ))
    })
}

fn segment(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn error_text(body: &Value) -> String {
    body["error"]
        .as_str()
        .map_or_else(|| body.to_string(), String::from)
}

/// The version of a worker that is not published yet: the one its `package.json` or
/// `pyproject.toml` declares, else `0.1.0`.
pub fn declared_version(dir: &Path) -> String {
    let json = std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["version"].as_str().map(String::from));
    let toml = || {
        let doc: toml::Value =
            toml::from_str(&std::fs::read_to_string(dir.join("pyproject.toml")).ok()?).ok()?;
        ["project", "package"]
            .iter()
            .find_map(|t| doc.get(t)?.get("version")?.as_str().map(String::from))
    };
    json.or_else(toml)
        .filter(|v| Version::parse(v).is_ok())
        .unwrap_or_else(|| "0.1.0".to_string())
}

/// The highest published release (a prerelease is never the latest), from the answer of `GET /w/:name/versions`.
pub fn latest_of(versions: &Value) -> Option<Version> {
    versions["versions"]
        .as_array()?
        .iter()
        .filter_map(|v| Version::parse(v["version"].as_str()?).ok())
        .filter(|v| v.pre.is_empty())
        .max()
}

/// The next patch over `latest`.
pub fn next_patch(latest: &Version) -> Version {
    Version::new(latest.major, latest.minor, latest.patch + 1)
}

impl Registry {
    pub fn from_env() -> Result<Self, CliError> {
        let key = load_key(std::env::var(KEY_ENV).ok(), dirs::home_dir().as_deref())?;
        let base = std::env::var(URL_ENV)
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| iii_registry::DEFAULT_REGISTRY.to_string());
        Ok(Self::new(&base, key))
    }

    pub fn new(base: &str, key: String) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("a default HTTP client"),
            base: base.trim_end_matches('/').to_string(),
            key,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), CliError> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("X-API-Key", &self.key);
        if let Some(body) = body {
            request = request.json(body);
        }
        let unreachable = |e: reqwest::Error| {
            CliError::failed(format!(
                "cannot reach the registry at {}: {}. Check your network, or {URL_ENV}",
                self.base,
                e.without_url()
            ))
        };
        let response = request.send().await.map_err(unreachable)?;
        let status = response.status();
        let text = response.text().await.map_err(unreachable)?;
        let parsed = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok((status, parsed))
    }

    /// A refused call: what the registry said, and for a bad key what to do.
    fn refusal(&self, path: &str, status: StatusCode, body: &Value) -> CliError {
        let fix = if status == StatusCode::UNAUTHORIZED {
            format!(". Run `registry login`, or check {KEY_ENV}")
        } else {
            String::new()
        };
        CliError::failed(format!(
            "{}{path} -> {status}: {}{fix}",
            self.base,
            error_text(body)
        ))
    }

    async fn ok(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CliError> {
        let (status, body) = self.request(method, path, body).await?;
        if status.is_success() {
            Ok(body)
        } else {
            Err(self.refusal(path, status, &body))
        }
    }

    /// The scope the key publishes under: its organization's handle.
    pub async fn scope(&self) -> Result<String, CliError> {
        let who = self.ok(Method::GET, "/whoami", None).await?;
        who["author"]["handle"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| {
                CliError::usage(
                    "this publish key belongs to no organization, so it has no @scope to publish private workers under: use a key of your organization",
                )
            })
    }

    /// The highest published version of `name`; `None` when it was never published.
    pub async fn latest(&self, name: &str) -> Result<Option<Version>, CliError> {
        let path = format!("/w/{}/versions", segment(name));
        let (status, body) = self.request(Method::GET, &path, None).await?;
        match status {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => Ok(latest_of(&body)),
            s => Err(self.refusal(&path, s, &body)),
        }
    }

    /// The sha256 of the bundle published as `name@version`.
    pub async fn sha256_of(&self, name: &str, version: &Version) -> Result<String, CliError> {
        let path = format!(
            "/download/{}?version={}&ci=true&force=true",
            segment(name),
            segment(&version.to_string())
        );
        let body = self.ok(Method::GET, &path, None).await?;
        body["sha256"]
            .as_str()
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| {
                CliError::failed(format!("the registry sent no sha256 for {name}@{version}"))
            })
    }

    /// `name@version` as the lock records it, from `POST /resolve` (which takes the publish key).
    pub async fn resolve(
        &self,
        name: &str,
        version: &Version,
    ) -> Result<ResolvedPackage, CliError> {
        let body = json!({
            "worker": name,
            "version": version.to_string(),
            "target": iii_compose::registry::host_target(),
        });
        let answer = self.ok(Method::POST, "/resolve", Some(&body)).await?;
        let node = answer["graph"]
            .as_array()
            .and_then(|g| g.iter().find(|n| n["name"] == json!(name)))
            .ok_or_else(|| {
                CliError::failed(format!("the registry did not resolve {name}@{version}"))
            })?;
        let (Some(url), Some(sha)) = (node["archive_url"].as_str(), node["sha256"].as_str()) else {
            return Err(CliError::failed(format!(
                "the registry resolved {name}@{version} without an archive: publish it again"
            )));
        };
        Ok(ResolvedPackage {
            name: name.to_string(),
            alias_of: None,
            registry: iii_registry::DEFAULT_REGISTRY.to_string(),
            version: version.to_string(),
            kind: "bundle".to_string(),
            artifacts: std::iter::once((
                iii_compose::registry::host_target().to_string(),
                RegistryArtifact {
                    sha256: sha.to_ascii_lowercase(),
                    url: url.to_string(),
                },
            ))
            .collect(),
            default_config: None,
        })
    }

    /// Publishes `bundle` as the private worker `name@version`. `false` when that version was
    /// already published with the same bytes.
    pub async fn publish(
        &self,
        name: &str,
        version: &Version,
        bundle: &Bundle,
        readme: &str,
    ) -> Result<bool, CliError> {
        let worker = format!("/w/{}", segment(name));
        let version = version.to_string();
        let start = json!({"version": version, "type": "bundle", "access": "private"});
        let (status, body) = self
            .request(Method::POST, &format!("{worker}/releases"), Some(&start))
            .await?;
        if status == StatusCode::CONFLICT && body["code"] == json!("version_already_published") {
            let published = self
                .sha256_of(name, &Version::parse(&version).expect("a semver"))
                .await?;
            return if published == bundle.sha256 {
                Ok(false)
            } else {
                Err(CliError::failed(format!(
                    "{name}@{version} is already published with other contents: build again to get the next version"
                )))
            };
        }
        if !status.is_success() {
            return Err(self.refusal(&format!("{worker}/releases"), status, &body));
        }
        let release = body["release"]["id"]
            .as_str()
            .ok_or_else(|| {
                CliError::failed(format!("unexpected answer from the registry: {body}"))
            })?
            .to_string();

        let file = format!(
            "{}-{version}.tar.gz",
            name.rsplit('/').next().unwrap_or(name)
        );
        let assets = json!({"assets": [{
            "name": file, "sha256": bundle.sha256, "size_bytes": bundle.bytes.len()
        }]});
        let registered = self
            .ok(
                Method::POST,
                &format!("{worker}/releases/{release}/assets"),
                Some(&assets),
            )
            .await?;
        let upload = registered["assets"]
            .as_array()
            .and_then(|a| a.iter().find(|u| u["name"] == json!(file)))
            .map(|u| &u["upload"])
            .ok_or_else(|| CliError::failed("the registry gave no upload instruction"))?;
        self.put_presigned(upload, &bundle.bytes).await?;

        let manifest = &bundle.manifest;
        let mut payload = json!({
            "worker_name": name,
            "type": "bundle",
            "version": version,
            "tag": "latest",
            "readme": readme,
            "experimental": false,
            "dependencies": [],
            // ponytail: the worker's functions are not read, so its registry page lists none. Upgrade:
            // start a temporary engine and the container's `scripts.run`, and send what
            // `engine::workers::info` + `engine::functions::info` answer. Triggers stay empty: iii 0.26
            // removed trigger types.
            "functions": [],
            "triggers": [],
            "access": "private",
            "release_id": release,
        });
        for field in ["description", "license"] {
            if let Some(text) = manifest.get(field).and_then(|v| v.as_str()) {
                payload[field] = json!(text);
            }
        }
        let answer = self.ok(Method::POST, "/publish", Some(&payload)).await?;
        Ok(answer["changed"] != json!(false))
    }

    /// Sends `bytes` to the presigned URL with exactly the headers the registry signed, retrying
    /// what may get better.
    async fn put_presigned(&self, upload: &Value, bytes: &[u8]) -> Result<(), CliError> {
        let url = upload["url"]
            .as_str()
            .ok_or_else(|| CliError::failed("the upload instruction has no url"))?;
        let mut last = String::new();
        for attempt in 1..=3u64 {
            // Not the registry's origin: the key must not go along (the client sends no default
            // header; `request` adds the key per registry call). A bundle may be large: 10 minutes.
            let mut request = self
                .http
                .put(url)
                .timeout(Duration::from_secs(600))
                .body(bytes.to_vec());
            for (name, value) in upload["headers"].as_object().into_iter().flatten() {
                if let (false, Some(v)) =
                    (name.eq_ignore_ascii_case("content-length"), value.as_str())
                {
                    request = request.header(name.as_str(), v);
                }
            }
            match request.send().await {
                Ok(r) if r.status().is_success() => return Ok(()),
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    last = format!("{status}: {}", text.chars().take(300).collect::<String>());
                    if status.is_client_error()
                        && status != StatusCode::REQUEST_TIMEOUT
                        && status != StatusCode::TOO_MANY_REQUESTS
                        && !text.contains("expired")
                    {
                        break;
                    }
                }
                Err(e) => last = e.without_url().to_string(),
            }
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
        }
        Err(CliError::failed(format!(
            "uploading the bundle failed ({last}): run `iii build --publish` again"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn bundle() -> Bundle {
        Bundle {
            bytes: b"bytes".to_vec(),
            sha256: "ab".repeat(32),
            manifest: serde_yaml::from_str("name: '@acme/orders'\nlicense: MIT\n").unwrap(),
        }
    }

    #[test]
    fn the_version_rule() {
        let v = |s: &str| Version::parse(s).unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(declared_version(dir.path()), "0.1.0");
        std::fs::write(dir.path().join("package.json"), r#"{"version":"2.0.1"}"#).unwrap();
        assert_eq!(declared_version(dir.path()), "2.0.1");
        std::fs::remove_file(dir.path().join("package.json")).unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nversion = \"0.3.0\"\n",
        )
        .unwrap();
        assert_eq!(declared_version(dir.path()), "0.3.0");
        let listed = json!({"versions": [{"version": "1.4.0"}, {"version": "1.10.2"}, {"version": "1.9.9"}]});
        assert_eq!(latest_of(&listed), Some(v("1.10.2")));
        assert_eq!(latest_of(&json!({"versions": []})), None);
        let with_pre = json!({"versions": [{"version": "1.4.0"}, {"version": "2.0.0-rc.1"}]});
        assert_eq!(latest_of(&with_pre), Some(v("1.4.0")));
        assert_eq!(next_patch(&v("1.4.0")), v("1.4.1"));
    }

    #[test]
    fn the_key_comes_from_the_variable_then_the_file() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load_key(None, Some(home.path())).unwrap_err().code, 2);
        std::fs::create_dir(home.path().join(".iii")).unwrap();
        std::fs::write(home.path().join(".iii/registry-api-key"), "wk_file\n").unwrap();
        assert_eq!(load_key(None, Some(home.path())).unwrap(), "wk_file");
        assert_eq!(
            load_key(Some("wk_env".into()), Some(home.path())).unwrap(),
            "wk_env"
        );
        assert_eq!(
            load_key(Some(" ".into()), Some(home.path())).unwrap(),
            "wk_file"
        );
    }

    #[tokio::test]
    async fn whoami_and_versions_read_with_the_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/whoami"))
            .and(header("X-API-Key", "wk_1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"author": {"name": "A", "handle": "acme"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/w/%40acme%2Forders/versions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"versions": [{"version": "1.4.0"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/w/%40acme%2Fnew/versions"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": "no"})))
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        assert_eq!(registry.scope().await.unwrap(), "acme");
        assert_eq!(
            registry.latest("@acme/orders").await.unwrap(),
            Some(Version::new(1, 4, 0))
        );
        assert_eq!(registry.latest("@acme/new").await.unwrap(), None);
        let bad = Registry::new(&server.uri(), "wk_bad".into());
        assert!(bad.scope().await.is_err());
    }

    #[tokio::test]
    async fn a_publish_stages_uploads_and_publishes_private() {
        let server = MockServer::start().await;
        let upload = format!("{}/upload/orders", server.uri());
        Mock::given(method("POST"))
            .and(path("/w/%40acme%2Forders/releases"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"release": {"id": "rel-1"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/w/%40acme%2Forders/releases/rel-1/assets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"assets": [{
                "name": "orders-1.4.1.tar.gz",
                "upload": {"url": upload, "method": "PUT", "headers": {"x-signed": "yes"}}
            }]})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload/orders"))
            .and(header("x-signed", "yes"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/publish"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"changed": true})))
            .expect(1)
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        let changed = registry
            .publish(
                "@acme/orders",
                &Version::new(1, 4, 1),
                &bundle(),
                "# Orders",
            )
            .await
            .unwrap();
        assert!(changed);
        let requests = server.received_requests().await.unwrap();
        let publish = requests
            .iter()
            .find(|r| r.url.path() == "/publish")
            .unwrap();
        let body: Value = serde_json::from_slice(&publish.body).unwrap();
        assert_eq!(body["access"], "private");
        assert_eq!(body["release_id"], "rel-1");
        assert_eq!(body["version"], "1.4.1");
        assert_eq!(body["functions"], json!([]));
        assert_eq!(body["license"], "MIT");
        // The key never goes to the upload host.
        let put = requests
            .iter()
            .find(|r| r.method.as_str() == "PUT")
            .unwrap();
        assert!(!put.headers.contains_key("x-api-key"));
    }

    #[tokio::test]
    async fn resolve_reads_the_bundle_for_the_lock() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/resolve"))
            .and(header("X-API-Key", "wk_1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"graph": [{
                "name": "@acme/orders", "version": "1.4.1", "type": "bundle",
                "archive_url": "https://cdn/orders.tar.gz", "sha256": "AB".repeat(32)
            }]})))
            .mount(&server)
            .await;
        let registry = Registry::new(&server.uri(), "wk_1".into());
        let resolved = registry
            .resolve("@acme/orders", &Version::new(1, 4, 1))
            .await
            .unwrap();
        assert_eq!(
            (resolved.kind.as_str(), resolved.version.as_str()),
            ("bundle", "1.4.1")
        );
        let artifact = resolved.artifacts.values().next().unwrap();
        assert_eq!(artifact.sha256, "ab".repeat(32));
        assert_eq!(artifact.url, "https://cdn/orders.tar.gz");
    }
}
