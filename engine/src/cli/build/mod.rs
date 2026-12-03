// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii build [--publish]`: every `path://` container of a compose file as a registry bundle.
//! Without `--publish` the bundles are written to `.iii/build/`. With it they are published as
//! private workers and the compose file iii cloud deploys is written to `.iii/cloud/`.

mod bundle;
mod publish;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Args;
use colored::Colorize;
use iii_compose::{ComposeFile, WorkerSource};
use semver::Version;
use serde_yaml::Value;

pub use super::cloud::CliError;
use publish::Registry;

#[derive(Args, Debug, Clone)]
pub struct BuildArgs {
    /// The compose file. Default: `worker-compose.yaml`.
    #[arg(short = 'f', long = "file", value_name = "COMPOSE")]
    pub file: Option<PathBuf>,

    /// Publish each bundle as a private registry worker, and write the compose file and lock
    /// iii cloud deploys to `.iii/cloud/`
    ///
    /// Signs in to the registry with `REGISTRY_API_KEY`, else the key `registry login` saved in
    /// `~/.iii/registry-api-key`. A container whose bundle is the one last published keeps that
    /// version; otherwise the next patch is published (`0.1.0`, or the `package.json` /
    /// `pyproject.toml` version, for a first publish).
    #[arg(long)]
    pub publish: bool,
}

pub async fn run(args: &BuildArgs) -> i32 {
    match build(args, None).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{} {}", "error:".red(), e.message);
            e.code
        }
    }
}

/// A container that was published, or kept at the version already there.
struct Published {
    name: String,
    version: Version,
    resolved: iii_compose::registry::ResolvedPackage,
}

/// A worker name is lowercase letters, digits, `-` and `_`, starting with a letter or digit.
fn is_worker_name(key: &str) -> bool {
    key.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

async fn build(args: &BuildArgs, registry: Option<Registry>) -> Result<(), CliError> {
    let path = args
        .file
        .clone()
        .unwrap_or_else(|| PathBuf::from("worker-compose.yaml"));
    let text = std::fs::read_to_string(&path).map_err(|e| {
        CliError::usage(format!(
            "cannot read {}: {e}. Pass -f with your compose file.",
            path.display()
        ))
    })?;
    let compose = ComposeFile::load(&path)
        .map_err(|e| CliError::usage(format!("{}: {e}", path.display())))?;
    let containers: Vec<(String, PathBuf)> = compose
        .containers
        .iter()
        .filter_map(|(key, c)| match &c.worker {
            WorkerSource::Path { dir, .. } => Some((key.clone(), dir.clone())),
            WorkerSource::Package { .. } => None,
        })
        .collect();
    if containers.is_empty() {
        return Err(CliError::usage(format!(
            "{} has no path:// container: there is nothing to build",
            path.display()
        )));
    }
    let registry = if args.publish {
        let registry = match registry {
            Some(registry) => registry,
            None => Registry::from_env()?,
        };
        Some((registry.scope().await?, registry))
    } else {
        None
    };

    let mut published = BTreeMap::new();
    for (key, dir) in &containers {
        let run = compose.containers[key].scripts.run.clone();
        let fail = |e: CliError| CliError {
            code: e.code,
            message: format!("{key}: {}", e.message),
        };
        let name = match &registry {
            Some((scope, _)) => {
                if !is_worker_name(key) {
                    return Err(CliError::usage(format!(
                        "container `{key}` cannot be a worker name: rename it with lowercase letters, digits, `-` and `_`"
                    )));
                }
                format!("@{scope}/{key}")
            }
            None => key.clone(),
        };
        // Refused before the build runs: a Go or Rust container, a manifest that is no bundle.
        bundle::manifest_for(dir, &name, run.as_deref()).map_err(fail)?;
        if compose.containers[key].scripts.build_command().is_some() {
            println!("{key}  running scripts.build");
            iii_compose::run_host_build(&compose, key)
                .await
                .map_err(|e| CliError::failed(format!("{key}: {e}")))?;
        }
        let (manifest, added) = bundle::manifest_for(dir, &name, run.as_deref()).map_err(fail)?;
        if let Some(install) = &added {
            println!(
                "{key}  iii cloud will run `{install}` once per version (added to the bundle's manifest)"
            );
        }
        let bundle = bundle::pack(dir, manifest).map_err(fail)?;

        let Some((_, registry)) = &registry else {
            let out = compose.base_dir.join(format!(".iii/build/{key}.tar.gz"));
            write(&out, &bundle.bytes)?;
            println!(
                "{key}  built .iii/build/{key}.tar.gz (sha256 {}, {} bytes)",
                &bundle.sha256[..12],
                bundle.bytes.len()
            );
            continue;
        };
        let latest = registry.latest(&name).await.map_err(fail)?;
        if let Some(latest) = &latest
            && registry.sha256_of(&name, latest).await.map_err(fail)? == bundle.sha256
        {
            println!("{key}  unchanged, keeps {latest}");
            let resolved = registry.resolve(&name, latest).await.map_err(fail)?;
            published.insert(
                key.clone(),
                Published {
                    name,
                    version: latest.clone(),
                    resolved,
                },
            );
            continue;
        }
        let version = match &latest {
            Some(latest) => {
                let next = publish::next_patch(latest);
                println!("{key}  changed since {latest}, publishing {next}");
                next
            }
            None => {
                let first = Version::parse(&publish::declared_version(dir)).expect("a semver");
                println!("{key}  new, publishing {first}");
                first
            }
        };
        let readme = std::fs::read_to_string(dir.join("README.md")).unwrap_or_default();
        registry
            .publish(&name, &version, &bundle, &readme)
            .await
            .map_err(fail)?;
        println!("published {name}@{version} (private)");
        let resolved = registry.resolve(&name, &version).await.map_err(fail)?;
        published.insert(
            key.clone(),
            Published {
                name,
                version,
                resolved,
            },
        );
    }

    if registry.is_some() {
        write_cloud_files(&text, &compose, published).await?;
    }
    Ok(())
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    let io = |e: std::io::Error| CliError::failed(format!("cannot write {}: {e}", path.display()));
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).map_err(io)?;
    std::fs::write(path, bytes).map_err(io)
}

/// The compose file with each published `path://` container a `package://` one at its exact
/// version and no `scripts.build`; every other field is kept.
fn publish_compose(
    text: &str,
    published: &BTreeMap<String, (String, String)>,
) -> Result<String, CliError> {
    let mut doc: Value = serde_yaml::from_str(text)
        .map_err(|e| CliError::usage(format!("the compose file is not valid YAML: {e}")))?;
    for (key, (name, version)) in published {
        let container = doc["containers"][key.as_str()]
            .as_mapping_mut()
            .ok_or_else(|| CliError::failed(format!("{key} is not in the compose file")))?;
        container.insert("worker".into(), format!("package://{name}").into());
        container.insert("version".into(), version.as_str().into());
        if let Some(scripts) = container.get_mut("scripts").and_then(Value::as_mapping_mut) {
            scripts.remove("build");
            if scripts.is_empty() {
                container.remove("scripts");
            }
        }
    }
    let body = serde_yaml::to_string(&doc).map_err(|e| CliError::failed(e.to_string()))?;
    Ok(format!(
        "# Written by `iii build --publish`: iii cloud deploys this file with its lock. Edit the compose file instead.\n{body}"
    ))
}

async fn write_cloud_files(
    text: &str,
    compose: &ComposeFile,
    published: BTreeMap<String, Published>,
) -> Result<(), CliError> {
    let names = published
        .iter()
        .map(|(k, p)| (k.clone(), (p.name.clone(), p.version.to_string())))
        .collect();
    let out = compose.base_dir.join(".iii/cloud/worker-compose.yaml");
    write(&out, publish_compose(text, &names)?.as_bytes())?;
    let mut cloud =
        ComposeFile::load(&out).map_err(|e| CliError::failed(format!("{}: {e}", out.display())))?;
    let resolved = published
        .into_iter()
        .map(|(k, p)| (k, p.resolved))
        .collect();
    iii_compose::lock_published(&mut cloud, resolved)
        .await
        .map_err(|e| CliError::failed(format!("cannot lock {}: {e}", out.display())))?;
    println!(".iii/cloud/worker-compose.yaml and .lock written");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_published_container_becomes_a_package_without_its_build() {
        let text = "\
engine:
  workers: {}
containers:
  orders:
    worker: path://./orders
    scripts:
      build: pnpm build
      run: node dist/index.js
    environment:
      LOG: debug
    restart: always
  invoice-pdf:
    worker: package://@acme/invoice-pdf
    version: 2.1.0
  local-only:
    worker: path://./local
    scripts:
      build: make
";
        let published = BTreeMap::from([(
            "orders".to_string(),
            ("@acme/orders".to_string(), "1.4.1".to_string()),
        )]);
        let out = publish_compose(text, &published).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let orders = &doc["containers"]["orders"];
        assert_eq!(orders["worker"], Value::from("package://@acme/orders"));
        assert_eq!(orders["version"], Value::from("1.4.1"));
        assert!(orders["scripts"].get("build").is_none());
        assert_eq!(orders["scripts"]["run"], Value::from("node dist/index.js"));
        assert_eq!(orders["environment"]["LOG"], Value::from("debug"));
        assert_eq!(orders["restart"], Value::from("always"));
        // Containers that were not published stay as written.
        assert_eq!(
            doc["containers"]["invoice-pdf"]["version"],
            Value::from("2.1.0")
        );
        assert_eq!(
            doc["containers"]["local-only"]["scripts"]["build"],
            Value::from("make")
        );
        assert!(doc["engine"].get("workers").is_some());
        assert!(out.starts_with("# Written by `iii build --publish`"));
    }

    #[test]
    fn only_a_valid_worker_name_can_be_published() {
        assert!(is_worker_name("orders"));
        assert!(is_worker_name("invoice-pdf_2"));
        assert!(!is_worker_name("Orders"));
        assert!(!is_worker_name("-orders"));
        assert!(!is_worker_name("a.b"));
    }

    use serde_json::{Value as Json, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let file = dir.path().join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write(
            "worker-compose.yaml",
            "containers:\n  orders:\n    worker: path://./orders\n    scripts:\n      build: echo built > built.txt\n      run: node index.js\n",
        );
        write("orders/package.json", r#"{"version":"3.0.0"}"#);
        write("orders/index.js", "console.log(1)");
        dir
    }

    fn args(dir: &tempfile::TempDir, publish: bool) -> BuildArgs {
        BuildArgs {
            file: Some(dir.path().join("worker-compose.yaml")),
            publish,
        }
    }

    #[tokio::test]
    async fn without_publish_the_bundle_is_written_to_iii_build() {
        let dir = project();
        build(&args(&dir, false), None).await.unwrap();
        assert!(dir.path().join("orders/built.txt").is_file());
        let packed = std::fs::read(dir.path().join(".iii/build/orders.tar.gz")).unwrap();
        assert_eq!(&packed[..2], [0x1f, 0x8b]);
        assert!(!dir.path().join(".iii/cloud").exists());
    }

    async fn registry(versions: Json, sha: &str) -> MockServer {
        let server = MockServer::start().await;
        let ok = |body: Json| ResponseTemplate::new(200).set_body_json(body);
        let on = |verb: &str, route: &str, answer: ResponseTemplate| {
            Mock::given(method(verb))
                .and(path(route.to_string()))
                .respond_with(answer)
        };
        on(
            "GET",
            "/whoami",
            ok(json!({"author": {"name": "A", "handle": "acme"}})),
        )
        .mount(&server)
        .await;
        let listed = if versions.is_null() {
            ResponseTemplate::new(404).set_body_json(json!({"error": "no"}))
        } else {
            ok(versions)
        };
        on("GET", "/w/%40acme%2Forders/versions", listed)
            .mount(&server)
            .await;
        on(
            "GET",
            "/download/%40acme%2Forders",
            ok(json!({"sha256": sha})),
        )
        .mount(&server)
        .await;
        on(
            "POST",
            "/w/%40acme%2Forders/releases",
            ok(json!({"release": {"id": "r1"}})),
        )
        .mount(&server)
        .await;
        let upload = format!("{}/upload", server.uri());
        on(
            "POST",
            "/w/%40acme%2Forders/releases/r1/assets",
            ok(json!({"assets": [{"name": "orders-3.0.0.tar.gz", "upload": {"url": upload}}]})),
        )
        .mount(&server)
        .await;
        on("PUT", "/upload", ResponseTemplate::new(200))
            .mount(&server)
            .await;
        on("POST", "/publish", ok(json!({"changed": true})))
            .mount(&server)
            .await;
        on(
            "POST",
            "/resolve",
            ok(json!({"graph": [{
                "name": "@acme/orders", "version": "3.0.0", "type": "bundle",
                "archive_url": "https://cdn.example/orders.tar.gz", "sha256": "ab".repeat(32)
            }]})),
        )
        .mount(&server)
        .await;
        server
    }

    #[tokio::test]
    async fn publish_writes_the_cloud_compose_and_lock_and_a_rerun_keeps_the_version() {
        let dir = project();
        let server = registry(Json::Null, "").await;
        let first = Registry::new(&server.uri(), "wk_1".into());
        build(&args(&dir, true), Some(first)).await.unwrap();

        let compose =
            std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.yaml")).unwrap();
        assert!(compose.contains("package://@acme/orders"), "{compose}");
        assert!(
            compose.contains("3.0.0") && !compose.contains("build:"),
            "{compose}"
        );
        let lock =
            std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.lock")).unwrap();
        assert!(lock.contains("https://cdn.example/orders.tar.gz"), "{lock}");
        let requests = server.received_requests().await.unwrap();
        let assets = requests
            .iter()
            .find(|r| r.url.path().ends_with("/assets"))
            .unwrap();
        let body: Json = serde_json::from_slice(&assets.body).unwrap();
        let sha = body["assets"][0]["sha256"].as_str().unwrap().to_string();

        // The same files again: the registry already holds that bundle, so nothing is published.
        let again = registry(json!({"versions": [{"version": "3.0.0"}]}), &sha).await;
        build(
            &args(&dir, true),
            Some(Registry::new(&again.uri(), "wk_1".into())),
        )
        .await
        .unwrap();
        let requests = again.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/publish" && !r.url.path().ends_with("/releases"))
        );
    }

    #[tokio::test]
    async fn a_compose_without_path_containers_has_nothing_to_build() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("worker-compose.yaml"),
            "containers:\n  a:\n    worker: package://@acme/a\n    version: 1.0.0\n",
        )
        .unwrap();
        let error = build(&args(&dir, false), None).await.unwrap_err();
        assert_eq!(error.code, 2);
    }
}
