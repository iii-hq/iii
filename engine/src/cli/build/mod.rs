// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii build [--publish]`: every `path://` container of a compose file as a registry package: a
//! bundle (Node, Python), or a binary per `--target` (Rust, Go). Without `--publish` the archives
//! are written to `.iii/build/`. With it they are published as the team's private workers, signed
//! in with iii cloud, and the compose file iii cloud deploys is written to `.iii/cloud/`.

mod binary;
mod bundle;
mod functions;
mod publish;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Args;
use colored::Colorize;
use iii_compose::{ComposeFile, WorkerSource};
use semver::Version;
use serde_yaml::Value;
use sha2::{Digest, Sha256};

pub use super::cloud::CliError;
use super::cloud::{BuiltFrom, CloudUrlArgs};
use publish::{Registry, SignIn};

#[derive(Args, Debug, Clone)]
pub struct BuildArgs {
    /// The compose file. Default: `worker-compose.yaml`.
    #[arg(short = 'f', long = "file", value_name = "COMPOSE")]
    pub file: Option<PathBuf>,

    /// Publish each bundle and binary as one of the team's private workers, signed in with iii cloud, and
    /// write the compose file and lock iii cloud deploys to `.iii/cloud/`
    ///
    /// Signs in with the iii cloud credential `iii cloud` uses: `III_TOKEN` (an API key, `iii_…`,
    /// of any environment of the team, with the `publish` permission); else, in a GitHub Actions
    /// job with `permissions: id-token: write`, the environment's GitHub Actions key (with
    /// `publish`); else the session `iii cloud login` saved (Developer role or above). iii cloud
    /// gives a token for the team's private workers, valid for 10 minutes and asked for again as
    /// needed: no other key or sign-in is needed. A registry publish key still works:
    /// `REGISTRY_API_KEY`, when set, comes before the iii cloud credential, and the key
    /// `registry login` saved in `~/.iii/registry-api-key` after it. That saved key is also used
    /// when iii cloud answers that it can't publish workers on its server yet; any other refusal
    /// of iii cloud (a missing permission, a role, another team, a server that is down) stays an
    /// error.
    ///
    /// A container whose archives are the ones last published keeps that version; otherwise the
    /// next patch is published (`0.1.0`, or the `package.json` / `pyproject.toml` /
    /// `Cargo.toml` version, for a first publish).
    #[arg(long)]
    pub publish: bool,

    #[command(flatten)]
    pub cloud: CloudUrlArgs,

    /// With --publish and the `iii cloud login` session: the team whose private workers to
    /// publish, by slug or id. Default: your only team.
    #[arg(long, value_name = "SLUG|ID", requires = "publish")]
    pub team: Option<String>,

    /// With --publish in GitHub Actions: the environment whose GitHub Actions key signs in, when
    /// several environments trust the branch.
    #[arg(long, value_name = "NAME", requires = "publish")]
    pub env: Option<String>,

    /// A target to build Rust and Go containers for, `x86_64-unknown-linux-gnu` (what iii cloud
    /// runs) by default; repeat it for several. Bundles ignore it
    ///
    /// With `--publish` a binary needs `x86_64-unknown-linux-musl` or `x86_64-unknown-linux-gnu`
    /// among them.
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
}

pub async fn run(args: &BuildArgs) -> i32 {
    match build(args, None, binary::compile).await {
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

/// What the lock of the last publish says of a container: its source hash, the worker it
/// published and the version it locked.
type Previous = BTreeMap<String, (String, String, Version)>;

const HASH_LINE: &str = "# source-hash: ";

/// The hashes and versions of the last `iii build --publish`. A missing, unreadable or
/// hash-less lock gives nothing, and every container is built.
///
/// The hashes are comment lines at the end of the lock, because iii cloud reads the lock with
/// `deny_unknown_fields`: a new key would make it refuse the lock, a comment is not seen.
fn previous_lock(lock: &Path) -> Previous {
    let Ok(text) = std::fs::read_to_string(lock) else {
        return Previous::new();
    };
    let Ok(doc) = serde_yaml::from_str::<Value>(&text) else {
        return Previous::new();
    };
    text.lines()
        .filter_map(|l| l.strip_prefix(HASH_LINE)?.split_once(' '))
        .filter_map(|(key, hash)| {
            let entry = &doc["containers"][key];
            let worker = entry["worker"].as_str()?.strip_prefix("package://")?;
            let version = Version::parse(entry["resolved"]["version"].as_str()?).ok()?;
            Some((
                key.to_string(),
                (hash.to_string(), worker.to_string(), version),
            ))
        })
        .collect()
}

fn record_hashes(lock: &Path, hashes: &BTreeMap<String, String>) -> Result<(), CliError> {
    use std::io::Write;
    let io = |e: std::io::Error| CliError::failed(format!("cannot write {}: {e}", lock.display()));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(lock)
        .map_err(io)?;
    for (key, hash) in hashes {
        writeln!(file, "{HASH_LINE}{key} {hash}").map_err(io)?;
    }
    Ok(())
}

/// The version the last publish locked for `key`, when its source hash is `hash` and the
/// registry still has it; `None` builds the container. It asks the registry (one request, the
/// same one that fills the lock) rather than trusting the lock: a version that was deleted must
/// be published again.
async fn keeps(
    previous: &Previous,
    key: &str,
    name: &str,
    hash: &str,
    registry: &Registry,
    target: Option<&str>,
) -> Option<Published> {
    let (was, worker, version) = previous.get(key)?;
    if was != hash || worker != name {
        return None;
    }
    let resolved = registry.resolve(name, version, target).await.ok()?;
    Some(Published {
        name: name.to_string(),
        version: version.clone(),
        resolved,
    })
}

/// A digest of everything that decides what a container builds to: the files that are the
/// source (not `.git`, `.iii`, what `.gitignore` names, nor `target/` and the other directories
/// that hold the machine's own output), the published name, the kind, the targets, the compose
/// fields the build reads and this iii. `None` when the build reads outside the folder.
fn source_hash(
    compose: &ComposeFile,
    key: &str,
    dir: &Path,
    name: &str,
    kind: &str,
    targets: &[String],
    lang: Option<&binary::Lang>,
) -> Option<String> {
    // ponytail: a Cargo workspace member (no `Cargo.lock` of its own), a `path =` dependency, a Go
    // `replace` to a folder or a `go.work` above it reads files outside `dir`, which this does not
    // see: such a container is always built. A gitignored file the bundle ships but no build
    // makes is not seen either; ignore build output only.
    let outside = |file: &str, marks: &[&str]| {
        std::fs::read_to_string(dir.join(file))
            .map_or(true, |t| marks.iter().any(|m| t.contains(m)))
    };
    match lang {
        Some(binary::Lang::Rust { .. })
            if !dir.join("Cargo.lock").is_file()
                || outside("Cargo.toml", &["path", "workspace"]) =>
        {
            return None;
        }
        Some(binary::Lang::Go)
            if dir.ancestors().any(|a| a.join("go.work").is_file())
                || outside("go.mod", &["=> .", "=> /"]) =>
        {
            return None;
        }
        _ => {}
    }
    let c = &compose.containers[key];
    let mut sha = Sha256::new();
    let mut feed = |part: &[u8]| {
        sha.update((part.len() as u64).to_le_bytes());
        sha.update(part);
    };
    for part in [
        env!("CARGO_PKG_VERSION"),
        name,
        kind,
        &targets.join(","),
        c.scripts.build_command().unwrap_or(""),
        c.scripts.run.as_deref().unwrap_or(""),
        c.base_image.as_deref().unwrap_or(""),
    ] {
        feed(part.as_bytes());
    }
    let walk = ignore::WalkBuilder::new(dir)
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .filter_entry(|e| {
            !matches!(
                e.file_name().to_str(),
                Some(".git" | ".iii" | "target" | "node_modules" | ".venv" | "__pycache__")
            )
        })
        .sort_by_file_path(|a, b| a.cmp(b))
        .build();
    for entry in walk {
        let entry = entry.ok()?;
        if entry.file_type().is_some_and(|t| t.is_file()) {
            let rel = entry.path().strip_prefix(dir).ok()?;
            feed(rel.to_string_lossy().as_bytes());
            feed(&std::fs::read(entry.path()).ok()?);
        }
    }
    Some(hex::encode(sha.finalize()))
}

/// A worker name is lowercase letters, digits, `-` and `_`, starting with a letter or digit.
fn is_worker_name(key: &str) -> bool {
    key.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

async fn build(
    args: &BuildArgs,
    registry: Option<Registry>,
    compile: binary::Compile,
) -> Result<(), CliError> {
    let mut targets = args.targets.clone();
    for target in &targets {
        binary::check_target(target)?;
    }
    if targets.is_empty() {
        targets.push(binary::DEFAULT_TARGET.to_string());
    }
    targets.sort();
    targets.dedup();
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
    let mut kinds = BTreeMap::new();
    for (key, dir) in &containers {
        let kind = binary::detect(dir).map_err(|e| CliError {
            code: e.code,
            message: format!("{key}: {}", e.message),
        })?;
        kinds.insert(key.clone(), kind);
    }
    // Before anything is built or sent: iii cloud runs a binary only for these targets.
    let cloud_target = binary::CLOUD_TARGETS
        .into_iter()
        .find(|t| targets.iter().any(|b| b == t));
    if args.publish && cloud_target.is_none() && kinds.values().any(Option::is_some) {
        return Err(CliError::usage(format!(
            "iii cloud runs a binary for {} only, and --target gives {}: add `--target {}`",
            binary::CLOUD_TARGETS.join(" or "),
            targets.join(", "),
            binary::DEFAULT_TARGET
        )));
    }
    let mut previous = BTreeMap::new();
    let registry = if args.publish {
        let registry = match registry {
            Some(registry) => registry,
            None => {
                let at = SignIn {
                    cloud_url: &args.cloud.cloud_url,
                    team: args.team.as_deref(),
                    env: args.env.as_deref(),
                };
                let var = |name: &str| std::env::var(name).ok();
                Registry::sign_in(&at, &var, dirs::home_dir().as_deref()).await?
            }
        };
        println!("{}", registry.signed_in_with());
        // Nothing of an earlier publish stays: both files are written together, at the end.
        let cloud_dir = compose.base_dir.join(".iii/cloud");
        previous = previous_lock(&cloud_dir.join("worker-compose.lock"));
        match std::fs::remove_dir_all(&cloud_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(CliError::failed(format!(
                    "cannot clear {}: {e}",
                    cloud_dir.display()
                )));
            }
        }
        Some((registry.scope().await?, registry))
    } else {
        None
    };

    let mut published = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    for (key, dir) in &containers {
        let run = compose.containers[key].scripts.run.clone();
        let image = compose.containers[key].base_image.clone();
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
        if let Some((_, registry)) = &registry {
            let kind = format!("{:?}", kinds[key]);
            let hash = source_hash(
                &compose,
                key,
                dir,
                &name,
                &kind,
                &targets,
                kinds[key].as_ref(),
            );
            if let Some(hash) = hash {
                let target = kinds[key].as_ref().and(cloud_target);
                if let Some(p) = keeps(&previous, key, &name, &hash, registry, target).await {
                    println!(
                        "{key}  source unchanged since {}@{}: not built, keeps it",
                        p.name, p.version
                    );
                    published.insert(key.clone(), p);
                    hashes.insert(key.clone(), hash);
                    continue;
                }
                hashes.insert(key.clone(), hash);
            }
        }
        if let Some(lang) = &kinds[key] {
            let built = build_binary(
                &compose,
                key,
                dir,
                lang,
                &name,
                &targets,
                cloud_target,
                &registry,
                compile,
            )
            .await
            .map_err(fail)?;
            published.extend(built.map(|p| (key.clone(), p)));
            continue;
        }
        // Refused before the build runs: a manifest that is no bundle.
        bundle::manifest_for(dir, &name, run.as_deref(), image.as_deref()).map_err(fail)?;
        if compose.containers[key].scripts.build_command().is_some() {
            println!("{key}  running scripts.build");
            iii_compose::run_host_build(&compose, key)
                .await
                .map_err(|e| CliError::failed(format!("{key}: {e}")))?;
        }
        let (manifest, added) =
            bundle::manifest_for(dir, &name, run.as_deref(), image.as_deref()).map_err(fail)?;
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
            let resolved = registry.resolve(&name, latest, None).await.map_err(fail)?;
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
        let start = bundle
            .manifest
            .get("scripts")
            .and_then(|s| s.get("start"))
            .and_then(|s| s.as_str());
        let functions = match start {
            Some(start) => {
                let work = compose.base_dir.join(".iii");
                functions::read(key, dir, &bundle.bytes, start, &work).await
            }
            None => Vec::new(),
        };
        registry
            .publish(&name, &version, &bundle, &readme, &functions)
            .await
            .map_err(fail)?;
        println!("published {name}@{version} (private)");
        let resolved = registry
            .resolve(&name, &version, None)
            .await
            .map_err(fail)?;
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
        write_cloud_files(&text, &compose, published, &hashes).await?;
    }
    Ok(())
}

/// iii fx: the proof of a Rust worker that has a `proofs/iii.json`, and the state folder of Compose.
/// A worker without its proof still builds, registers and runs: only the grade `proven` is missing.
fn prove(
    key: &str,
    dir: &Path,
    lang: &binary::Lang,
) -> Option<(iii_compose::fx::prove::Proved, std::path::PathBuf)> {
    use iii_compose::fx::prove::{Proved, wanted};
    if !matches!(lang, binary::Lang::Rust { .. }) || !wanted(dir) {
        return None;
    }
    println!("{key}  proving");
    let state = iii_compose::state::StateStore::root().ok()?;
    match Proved::new(dir, &state) {
        Ok(proved) => {
            let functions = proved.functions().collect::<Vec<_>>();
            println!("{key}  proved {}", functions.join(", "));
            Some((proved, state))
        }
        Err(error) => {
            eprintln!("{key}  warning: it is built, and no function of it can be proven: {error}");
            None
        }
    }
}

/// A Rust or Go container: compiled and packed for every target before anything is published.
/// `None` when it was only written to `.iii/build/`.
#[allow(clippy::too_many_arguments)]
async fn build_binary(
    compose: &ComposeFile,
    key: &str,
    dir: &Path,
    lang: &binary::Lang,
    name: &str,
    targets: &[String],
    cloud_target: Option<&str>,
    registry: &Option<(String, Registry)>,
    compile: binary::Compile,
) -> Result<Option<Published>, CliError> {
    if compose.containers[key].scripts.build_command().is_some() {
        println!("{key}  running scripts.build");
        iii_compose::run_host_build(compose, key)
            .await
            .map_err(|e| CliError::failed(e.to_string()))?;
    }
    // Before it compiles: the program holds the proof.
    let proved = prove(key, dir, lang);
    let mut built = Vec::new();
    for target in targets {
        println!("{key}  compiling for {target}");
        let program = compile(lang, dir, target)?;
        if let Some((proved, state)) = &proved
            && let Err(error) = proved.belongs_to(&program, state)
        {
            eprintln!("{key}  warning: no function of the {target} build can be proven: {error}");
        }
        built.push(binary::pack(key, target, &program)?);
    }
    let Some((_, registry)) = registry else {
        for b in &built {
            let out = compose.base_dir.join(".iii/build").join(&b.file);
            write(&out, &b.bytes)?;
            println!(
                "{key}  built .iii/build/{} (sha256 {}, {} bytes)",
                b.file,
                &b.sha256[..12],
                b.bytes.len()
            );
        }
        return Ok(None);
    };
    let latest = registry.latest(name).await?;
    // ponytail: a build that is not byte-reproducible publishes a new patch on every run; compare
    // a digest of the sources instead when that bites.
    if let Some(latest) = &latest {
        let published = registry.shas_of(name, latest).await?;
        if built
            .iter()
            .all(|b| published.get(&b.target) == Some(&b.sha256))
        {
            println!("{key}  unchanged, keeps {latest}");
            let resolved = registry.resolve(name, latest, cloud_target).await?;
            return Ok(Some(Published {
                name: name.to_string(),
                version: latest.clone(),
                resolved,
            }));
        }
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
    let manifest = std::fs::read_to_string(dir.join("iii.worker.yaml"))
        .ok()
        .and_then(|t| serde_yaml::from_str(&t).ok())
        .unwrap_or(Value::Null);
    registry
        .publish_binary(name, &version, &manifest, &built, &readme)
        .await?;
    println!("published {name}@{version} (private)");
    let resolved = registry.resolve(name, &version, cloud_target).await?;
    Ok(Some(Published {
        name: name.to_string(),
        version,
        resolved,
    }))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    let io = |e: std::io::Error| CliError::failed(format!("cannot write {}: {e}", path.display()));
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).map_err(io)?;
    std::fs::write(path, bytes).map_err(io)
}

/// The compose file with each published `path://` container a `package://` one at its exact
/// version, without `scripts.build`, `scripts.run` and `runtime` (iii cloud refuses all three on a
/// package: the bundle's manifest carries the start command and the base image); every other
/// field is kept. A sealed container (`fx.sealed`) keeps all three: compose refuses a sealed
/// worker without its VM declaration (`FX_SEALED_NEEDS_VM`, `VM_SCRIPTS_MISSING`).
fn publish_compose(
    text: &str,
    built: &BuiltFrom,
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
        let sealed = container
            .get("fx")
            .and_then(|fx| fx.get("sealed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // A sealed container keeps its whole VM declaration: compose refuses it without one.
        if sealed {
            continue;
        }
        container.remove("runtime");
        if let Some(scripts) = container.get_mut("scripts").and_then(Value::as_mapping_mut) {
            scripts.remove("build");
            scripts.remove("run");
            if scripts.is_empty() {
                container.remove("scripts");
            }
        }
    }
    let body = serde_yaml::to_string(&doc).map_err(|e| CliError::failed(e.to_string()))?;
    Ok(format!(
        "# Written by `iii build --publish`: iii cloud deploys this file with its lock. Edit the compose file instead.\n{}{body}",
        built.header()
    ))
}

async fn write_cloud_files(
    text: &str,
    compose: &ComposeFile,
    published: BTreeMap<String, Published>,
    hashes: &BTreeMap<String, String>,
) -> Result<(), CliError> {
    let source = Path::new(compose.path.file_name().unwrap_or_default());
    let built = BuiltFrom::of(&compose.base_dir, source)?;
    let names = published
        .iter()
        .map(|(k, p)| (k.clone(), (p.name.clone(), p.version.to_string())))
        .collect();
    let out = compose.base_dir.join(".iii/cloud/worker-compose.yaml");
    write(&out, publish_compose(text, &built, &names)?.as_bytes())?;
    let result = lock_cloud(compose, &out, published).await;
    let result = result.and_then(|()| record_hashes(&out.with_extension("lock"), hashes));
    if result.is_err() {
        // Never leave a compose without its lock.
        let _ = std::fs::remove_dir_all(compose.base_dir.join(".iii/cloud"));
    }
    result?;
    println!(".iii/cloud/worker-compose.yaml and .lock written");
    Ok(())
}

/// The cloud lock starts as the project's own, so the other packages keep the versions that
/// were tested; the published containers are pinned on top of it.
async fn lock_cloud(
    compose: &ComposeFile,
    out: &Path,
    published: BTreeMap<String, Published>,
) -> Result<(), CliError> {
    let mut cloud =
        ComposeFile::load(out).map_err(|e| CliError::failed(format!("{}: {e}", out.display())))?;
    let source_lock = compose.path.with_extension("lock");
    if source_lock.is_file() {
        std::fs::copy(&source_lock, out.with_extension("lock"))
            .map_err(|e| CliError::failed(format!("cannot copy {}: {e}", source_lock.display())))?;
    }
    let resolved = published
        .into_iter()
        .map(|(k, p)| (k, p.resolved))
        .collect();
    iii_compose::lock_published(&mut cloud, resolved)
        .await
        .map_err(|e| CliError::failed(format!("cannot lock {}: {e}", out.display())))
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
    runtime:
      base_image: node:22-slim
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
        let built = BuiltFrom {
            source: "worker-compose.yaml".into(),
            compose_sha256: "aa".into(),
            lock_sha256: "none".into(),
            commit: None,
        };
        let out = publish_compose(text, &built, &published).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let orders = &doc["containers"]["orders"];
        assert_eq!(orders["worker"], Value::from("package://@acme/orders"));
        assert_eq!(orders["version"], Value::from("1.4.1"));
        assert!(orders["scripts"].get("build").is_none());
        // iii cloud refuses a run and a runtime on a package.
        assert!(orders.get("scripts").is_none() && orders.get("runtime").is_none());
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
        assert_eq!(BuiltFrom::parse(&out), Some(built));
    }

    #[test]
    fn a_sealed_container_keeps_its_vm_declaration_when_published() {
        let text = "\
containers:
  orders:
    worker: path://./orders
    fx: {sealed: true}
    runtime:
      base_image: node:22-slim
    scripts:
      build: iii call sandbox::build worker=orders
      run: iii call sandbox::start worker=orders
  plain:
    worker: path://./plain
    fx: {sealed: false}
    scripts:
      run: node index.js
";
        let published = BTreeMap::from([
            (
                "orders".to_string(),
                ("@acme/orders".to_string(), "1.0.0".to_string()),
            ),
            (
                "plain".to_string(),
                ("@acme/plain".to_string(), "1.0.0".to_string()),
            ),
        ]);
        let built = BuiltFrom {
            source: "worker-compose.yaml".into(),
            compose_sha256: "aa".into(),
            lock_sha256: "none".into(),
            commit: None,
        };
        let out = publish_compose(text, &built, &published).unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        let orders = &doc["containers"]["orders"];
        assert_eq!(orders["fx"]["sealed"], Value::from(true));
        assert_eq!(
            orders["scripts"]["run"],
            Value::from("iii call sandbox::start worker=orders")
        );
        assert_eq!(
            orders["scripts"]["build"],
            Value::from("iii call sandbox::build worker=orders")
        );
        assert_eq!(orders["runtime"]["base_image"], Value::from("node:22-slim"));
        assert!(doc["containers"]["plain"].get("scripts").is_none());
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
            cloud: CloudUrlArgs {
                cloud_url: "https://cloud.iii.dev".into(),
            },
            team: None,
            env: None,
            targets: vec![],
        }
    }

    #[tokio::test]
    async fn without_publish_the_bundle_is_written_to_iii_build() {
        let dir = project();
        build(&args(&dir, false), None, binary::compile)
            .await
            .unwrap();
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
        build(&args(&dir, true), Some(first), binary::compile)
            .await
            .unwrap();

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
            binary::compile,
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

    /// A publish of `dir` against a fresh registry; the paths it was asked.
    async fn publish_paths(dir: &tempfile::TempDir) -> Vec<String> {
        let server = registry(Json::Null, "").await;
        let first = Registry::new(&server.uri(), "wk_1".into());
        build(&args(dir, true), Some(first), binary::compile)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        requests.iter().map(|r| r.url.path().to_string()).collect()
    }

    fn cloud_lock(dir: &tempfile::TempDir) -> String {
        std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.lock")).unwrap()
    }

    #[tokio::test]
    async fn an_unchanged_source_is_not_built_or_published_and_keeps_its_lock() {
        let dir = project();
        std::fs::write(dir.path().join("orders/.gitignore"), "built.txt\n").unwrap();
        let first = publish_paths(&dir).await;
        assert!(first.iter().any(|p| p == "/publish"));
        let lock = cloud_lock(&dir);
        // Only the hash is recorded, as a comment: iii cloud refuses an unknown key.
        assert!(lock.contains("# source-hash: orders "), "{lock}");
        std::fs::remove_file(dir.path().join("orders/built.txt")).unwrap();

        let second = publish_paths(&dir).await;
        assert!(
            second
                .iter()
                .all(|p| p != "/publish" && !p.ends_with("/releases")),
            "{second:?}"
        );
        assert!(
            !dir.path().join("orders/built.txt").exists(),
            "scripts.build ran"
        );
        assert_eq!(cloud_lock(&dir), lock);
    }

    #[tokio::test]
    async fn a_changed_file_is_built_again() {
        let dir = project();
        std::fs::write(dir.path().join("orders/.gitignore"), "built.txt\n").unwrap();
        publish_paths(&dir).await;
        std::fs::remove_file(dir.path().join("orders/built.txt")).unwrap();
        std::fs::write(dir.path().join("orders/index.js"), "console.log(2)").unwrap();

        let second = publish_paths(&dir).await;
        assert!(second.iter().any(|p| p == "/publish"), "{second:?}");
        assert!(dir.path().join("orders/built.txt").exists());
    }

    #[tokio::test]
    async fn a_lock_without_hashes_or_none_gives_a_full_build() {
        let dir = project();
        std::fs::write(dir.path().join("orders/.gitignore"), "built.txt\n").unwrap();
        publish_paths(&dir).await;
        let lock = cloud_lock(&dir);
        let bare: String = lock
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(dir.path().join(".iii/cloud/worker-compose.lock"), bare).unwrap();
        assert!(publish_paths(&dir).await.iter().any(|p| p == "/publish"));

        std::fs::write(
            dir.path().join(".iii/cloud/worker-compose.lock"),
            "not: [a lock",
        )
        .unwrap();
        assert!(publish_paths(&dir).await.iter().any(|p| p == "/publish"));

        std::fs::remove_dir_all(dir.path().join(".iii")).unwrap();
        assert!(publish_paths(&dir).await.iter().any(|p| p == "/publish"));
    }

    #[test]
    fn the_hash_follows_the_source_the_name_and_the_build_not_the_output() {
        let dir = project();
        let compose = ComposeFile::load(dir.path().join("worker-compose.yaml")).unwrap();
        let orders = dir.path().join("orders");
        let hash = |name: &str, targets: &[&str]| {
            let targets: Vec<String> = targets.iter().map(|t| t.to_string()).collect();
            source_hash(&compose, "orders", &orders, name, "None", &targets, None).unwrap()
        };
        let base = hash("@acme/orders", &["a-b-c"]);
        assert_eq!(base, hash("@acme/orders", &["a-b-c"]));
        assert_ne!(base, hash("@other/orders", &["a-b-c"]));
        assert_ne!(base, hash("@acme/orders", &["a-b-d"]));
        // Output of the machine, not source.
        for ignored in [
            "node_modules/x/index.js",
            "target/debug/orders",
            ".iii/build/a",
        ] {
            let file = orders.join(ignored);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }
        assert_eq!(base, hash("@acme/orders", &["a-b-c"]));
        std::fs::write(orders.join(".gitignore"), "dist\n").unwrap();
        let with_ignore = hash("@acme/orders", &["a-b-c"]);
        std::fs::create_dir_all(orders.join("dist")).unwrap();
        std::fs::write(orders.join("dist/out.js"), "x").unwrap();
        assert_eq!(with_ignore, hash("@acme/orders", &["a-b-c"]));
        // A Rust crate is hashed with its own Cargo.lock; a workspace member (none) or a path
        // dependency reads outside its folder.
        let rust = binary::Lang::Rust { bin: None };
        let rust_hash = || source_hash(&compose, "orders", &orders, "n", "k", &[], Some(&rust));
        std::fs::write(orders.join("Cargo.toml"), "[dependencies]\nserde = \"1\"").unwrap();
        assert!(rust_hash().is_none());
        std::fs::write(orders.join("Cargo.lock"), "version = 4").unwrap();
        assert!(rust_hash().is_some());
        std::fs::write(
            orders.join("Cargo.toml"),
            "[dependencies]\nx = { path = \"../x\" }",
        )
        .unwrap();
        assert!(rust_hash().is_none());
    }

    #[tokio::test]
    async fn publishing_with_iii_cloud_writes_the_same_cloud_files_with_no_key() {
        use publish::fake_cloud;
        let dir = project();
        let server = registry(Json::Null, "").await;
        fake_cloud::mount(&server, 600).await;
        let signed = fake_cloud::sign_in(&server, &[("III_TOKEN", fake_cloud::KEY)], None)
            .await
            .unwrap();
        build(&args(&dir, true), Some(signed), binary::compile)
            .await
            .unwrap();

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
        // The scope came with the token: no `/whoami`, and no key on any request.
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.url.path() != "/whoami"));
        assert!(
            requests
                .iter()
                .all(|r| !r.headers.contains_key("x-api-key"))
        );
        assert_eq!(fake_cloud::minted(&server).await, 1);
    }

    #[tokio::test]
    async fn the_cloud_lock_keeps_the_projects_locked_versions_and_a_publish_clears_stale_files() {
        let dir = project();
        let server = registry(Json::Null, "").await;
        build(
            &args(&dir, true),
            Some(Registry::new(&server.uri(), "wk_1".into())),
            binary::compile,
        )
        .await
        .unwrap();
        // The project's own lock pins `extra` at a URL the registry would never answer.
        let lock: serde_yaml::Value = serde_yaml::from_str(
            &std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.lock")).unwrap(),
        )
        .unwrap();
        let mut entry = lock["containers"]["orders"].clone();
        entry["worker"] = "package://@acme/extra".into();
        entry["requested"] = "1.0.0".into();
        entry["resolved"]["name"] = "@acme/extra".into();
        entry["resolved"]["version"] = "1.0.0".into();
        let pinned = serde_yaml::to_string(&entry)
            .unwrap()
            .replace("orders.tar.gz", "pinned.tar.gz");
        let project_lock = format!(
            "version: 1\ncontainers:\n  extra:\n{}",
            pinned
                .lines()
                .map(|l| format!("    {l}\n"))
                .collect::<String>()
        );
        std::fs::write(dir.path().join("worker-compose.lock"), &project_lock).unwrap();
        let compose = std::fs::read_to_string(dir.path().join("worker-compose.yaml")).unwrap();
        std::fs::write(
            dir.path().join("worker-compose.yaml"),
            format!("{compose}  extra:\n    worker: package://@acme/extra\n    version: 1.0.0\n"),
        )
        .unwrap();
        std::fs::write(dir.path().join(".iii/cloud/stale.txt"), "old").unwrap();

        let again = registry(Json::Null, "").await;
        build(
            &args(&dir, true),
            Some(Registry::new(&again.uri(), "wk_1".into())),
            binary::compile,
        )
        .await
        .unwrap();
        assert!(!dir.path().join(".iii/cloud/stale.txt").exists());
        let cloud =
            std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.lock")).unwrap();
        assert!(cloud.contains("pinned.tar.gz"), "{cloud}");
        assert!(
            cloud.contains("https://cdn.example/orders.tar.gz"),
            "{cloud}"
        );
        // The header ties the files to their source and to HEAD.
        let header =
            std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.yaml")).unwrap();
        let built = BuiltFrom::parse(&header).unwrap();
        assert_eq!(
            built,
            BuiltFrom::of(dir.path(), Path::new("worker-compose.yaml")).unwrap()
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
        let error = build(&args(&dir, false), None, binary::compile)
            .await
            .unwrap_err();
        assert_eq!(error.code, 2);
    }
    fn fake_compile(_: &binary::Lang, _: &Path, target: &str) -> Result<Vec<u8>, CliError> {
        Ok(format!("binary for {target}").into_bytes())
    }

    fn rust_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let file = dir.path().join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write(
            "worker-compose.yaml",
            "containers:\n  calc:\n    worker: path://./calc\n",
        );
        write(
            "calc/Cargo.toml",
            "[package]\nname = \"calc\"\nversion = \"0.4.2\"\n",
        );
        dir
    }

    fn binary_args(dir: &tempfile::TempDir, publish: bool, targets: &[&str]) -> BuildArgs {
        BuildArgs {
            targets: targets.iter().map(|t| t.to_string()).collect(),
            ..args(dir, publish)
        }
    }

    async fn binary_registry(shas: Json) -> MockServer {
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
        let listed = if shas.is_null() {
            ResponseTemplate::new(404).set_body_json(json!({"error": "no"}))
        } else {
            ok(json!({"versions": [{"version": "0.4.2"}]}))
        };
        on("GET", "/w/%40acme%2Fcalc/versions", listed)
            .mount(&server)
            .await;
        on(
            "GET",
            "/download/%40acme%2Fcalc",
            ok(json!({"type": "binary", "binaries": shas})),
        )
        .mount(&server)
        .await;
        on(
            "POST",
            "/w/%40acme%2Fcalc/releases",
            ok(json!({"release": {"id": "r1"}})),
        )
        .mount(&server)
        .await;
        let upload = |t: &str| json!({"url": format!("{}/upload/{t}", server.uri())});
        on(
            "POST",
            "/w/%40acme%2Fcalc/releases/r1/assets",
            ok(json!({"assets": [
                {"name": "calc-x86_64-unknown-linux-gnu.tar.gz", "upload": upload("gnu")},
                {"name": "calc-x86_64-unknown-linux-musl.tar.gz", "upload": upload("musl")},
            ]})),
        )
        .mount(&server)
        .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        on("POST", "/publish", ok(json!({"changed": true})))
            .mount(&server)
            .await;
        on(
            "POST",
            "/resolve",
            ok(json!({"graph": [{
                "name": "@acme/calc", "version": "0.4.2", "type": "binary",
                // Only the cloud's build: the cloud lock needs none for the machine running this.
                "binaries": {
                    "x86_64-unknown-linux-musl": {
                        "url": "https://cdn.example/calc-musl.tar.gz", "sha256": "ab".repeat(32)
                    },
                }
            }]})),
        )
        .mount(&server)
        .await;
        server
    }

    #[tokio::test]
    async fn a_binary_is_published_as_one_release_with_an_asset_per_target() {
        let dir = rust_project();
        let server = binary_registry(Json::Null).await;
        let targets = ["x86_64-unknown-linux-musl", "x86_64-unknown-linux-gnu"];
        build(
            &binary_args(&dir, true, &targets),
            Some(Registry::new(&server.uri(), "wk_1".into())),
            fake_compile,
        )
        .await
        .unwrap();

        let requests = server.received_requests().await.unwrap();
        let calls = |suffix: &str| {
            requests
                .iter()
                .filter(|r| r.url.path().ends_with(suffix))
                .collect::<Vec<_>>()
        };
        let start: Json = serde_json::from_slice(&calls("/releases")[0].body).unwrap();
        assert_eq!(
            (start["type"].as_str(), start["version"].as_str()),
            (Some("binary"), Some("0.4.2"))
        );
        assert_eq!(calls("/assets").len(), 1);
        let assets: Json = serde_json::from_slice(&calls("/assets")[0].body).unwrap();
        let assets = assets["assets"].as_array().unwrap();
        assert_eq!(assets.len(), 2);
        let musl = assets
            .iter()
            .find(|a| a["target"] == "x86_64-unknown-linux-musl")
            .unwrap();
        let packed = binary::pack(
            "calc",
            "x86_64-unknown-linux-musl",
            b"binary for x86_64-unknown-linux-musl",
        )
        .unwrap();
        assert_eq!(musl["name"], "calc-x86_64-unknown-linux-musl.tar.gz");
        assert_eq!(musl["sha256"], packed.sha256.as_str());
        assert_eq!(musl["size_bytes"], packed.bytes.len());
        assert!(
            assets
                .iter()
                .any(|a| a["target"] == "x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "PUT")
                .count(),
            2
        );
        let publish: Json = serde_json::from_slice(&calls("/publish")[0].body).unwrap();
        assert_eq!(
            (publish["type"].as_str(), publish["release_id"].as_str()),
            (Some("binary"), Some("r1"))
        );
        // The lock is resolved for the cloud's target and keeps what the registry returned.
        let resolve: Json = serde_json::from_slice(&calls("/resolve")[0].body).unwrap();
        assert_eq!(resolve["target"], "x86_64-unknown-linux-musl");
        let compose =
            std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.yaml")).unwrap();
        assert!(
            compose.contains("package://@acme/calc") && compose.contains("0.4.2"),
            "{compose}"
        );
        let lock =
            std::fs::read_to_string(dir.path().join(".iii/cloud/worker-compose.lock")).unwrap();
        assert!(
            lock.contains("https://cdn.example/calc-musl.tar.gz"),
            "{lock}"
        );

        // The same bytes per target: nothing is published again.
        let published = json!({
            "x86_64-unknown-linux-musl": {"url": "u", "sha256": musl["sha256"]},
            "x86_64-unknown-linux-gnu": {"url": "u", "sha256": assets.iter().find(|a| a["target"] == "x86_64-unknown-linux-gnu").unwrap()["sha256"]},
        });
        let again = binary_registry(published).await;
        build(
            &binary_args(&dir, true, &targets),
            Some(Registry::new(&again.uri(), "wk_1".into())),
            fake_compile,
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
    async fn a_binary_without_a_cloud_target_is_refused_before_any_request() {
        let dir = rust_project();
        let server = binary_registry(Json::Null).await;
        let error = build(
            &binary_args(&dir, true, &["aarch64-apple-darwin"]),
            Some(Registry::new(&server.uri(), "wk_1".into())),
            fake_compile,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("--target x86_64-unknown-linux-gnu"));
        assert!(server.received_requests().await.unwrap().is_empty());
        let bad = build(&binary_args(&dir, false, &["linux"]), None, fake_compile)
            .await
            .unwrap_err();
        assert_eq!(bad.code, 2);
    }

    #[tokio::test]
    async fn without_publish_each_target_is_written_to_iii_build() {
        let dir = rust_project();
        let targets = ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"];
        build(&binary_args(&dir, false, &targets), None, fake_compile)
            .await
            .unwrap();
        for target in targets {
            let file = dir.path().join(format!(".iii/build/calc-{target}.tar.gz"));
            assert_eq!(&std::fs::read(file).unwrap()[..2], [0x1f, 0x8b]);
        }
        // No --target: the cloud's.
        let dir = rust_project();
        build(&binary_args(&dir, false, &[]), None, fake_compile)
            .await
            .unwrap();
        assert!(
            dir.path()
                .join(".iii/build/calc-x86_64-unknown-linux-gnu.tar.gz")
                .is_file()
        );
    }
}
