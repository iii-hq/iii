// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A `path://` container as a registry bundle: its manifest, the files it ships, and a
//! reproducible `.tar.gz` of them (the same files give the same sha256).

use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};
use sha2::{Digest, Sha256};

use super::CliError;

const MANIFEST: &str = "iii.worker.yaml";
/// iii refuses bundle manifests above this size.
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Files that hold secrets: never in a bundle, at any depth.
fn is_secret(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.") || matches!(name, ".npmrc" | ".pypirc" | ".netrc")
}

/// Directories that belong to the machine that built them, at any depth.
const LEFT_OUT: &[&str] = &["node_modules", ".venv", "__pycache__", ".git", ".iii"];
const PYTHON_IMAGE: &str = "docker.io/iiidev/python:latest";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Node,
    Python,
}

impl Language {
    /// The manifest's `language`, which iii cloud runs a bundle by.
    fn name(self) -> &'static str {
        match self {
            Language::Node => "node",
            Language::Python => "python",
        }
    }
}

pub struct Bundle {
    pub bytes: Vec<u8>,
    pub sha256: String,
    /// The `iii.worker.yaml` inside, for the publish payload.
    pub manifest: Value,
}

enum Source {
    File(PathBuf),
    Bytes(Vec<u8>),
}

/// `scripts.install` of the frozen production install for the lockfile in `dir`, if any.
pub fn frozen_install(dir: &Path) -> Option<&'static str> {
    [
        ("pnpm-lock.yaml", "pnpm install --frozen-lockfile --prod"),
        ("package-lock.json", "npm ci --omit=dev"),
        ("bun.lock", "bun install --frozen-lockfile --production"),
        ("bun.lockb", "bun install --frozen-lockfile --production"),
        ("uv.lock", "uv sync --frozen --no-dev"),
        ("requirements.txt", "pip install -r requirements.txt"),
    ]
    .into_iter()
    .find_map(|(lock, command)| dir.join(lock).is_file().then_some(command))
}

/// `package.json` is node; `pyproject.toml` and `requirements.txt` are python. A Go or Rust
/// project ships as a binary (`binary.rs`), which never reaches this.
pub fn detect_language(dir: &Path) -> Result<Language, CliError> {
    let has = |file: &str| dir.join(file).is_file();
    if has("package.json") {
        Ok(Language::Node)
    } else if has("pyproject.toml") || has("requirements.txt") {
        Ok(Language::Python)
    } else {
        Err(CliError::usage(
            "has no package.json, pyproject.toml, requirements.txt, Cargo.toml or go.mod, so its language is unknown: add an iii.worker.yaml with `deploy: bundle` and `scripts.start`",
        ))
    }
}

/// The manifest to ship for the container in `dir`: its own (`deploy: bundle`) or a generated
/// one, named `name`, with `scripts.start` = `run`, and the frozen install when it has none.
pub fn manifest_for(
    dir: &Path,
    name: &str,
    run: Option<&str>,
    base_image: Option<&str>,
) -> Result<(Value, Option<String>), CliError> {
    let own = dir.join(MANIFEST);
    let mut manifest = if own.is_file() {
        let text = std::fs::read_to_string(&own)
            .map_err(|e| CliError::failed(format!("cannot read {}: {e}", own.display())))?;
        let mut doc: Value = serde_yaml::from_str(&text).map_err(|e| {
            CliError::usage(format!(
                "{} is not valid YAML ({e}): fix it and run `iii build` again",
                own.display()
            ))
        })?;
        let deploy = doc.get("deploy").and_then(Value::as_str);
        if deploy != Some("bundle") {
            return Err(CliError::usage(format!(
                "{} says `deploy: {}`: iii build ships bundles, set `deploy: bundle`",
                own.display(),
                deploy.unwrap_or("(none)")
            )));
        }
        // iii cloud refuses to run a bundle whose manifest names no `language` (or a `runtime`
        // string), so a manifest written for a local `iii` gets the one its folder shows. Only
        // one: a Python worker with a package.json for its tooling is left for iii cloud to refuse.
        let named = ["language", "runtime"]
            .iter()
            .any(|key| doc.get(*key).and_then(Value::as_str).is_some());
        let has = |file: &str| dir.join(file).is_file();
        let shown = match (
            has("package.json"),
            has("pyproject.toml") || has("requirements.txt"),
        ) {
            (true, false) => Some(Language::Node),
            (false, true) => Some(Language::Python),
            _ => None,
        };
        if !named
            && let Some(language) = shown
            && let Some(doc) = doc.as_mapping_mut()
        {
            doc.insert("language".into(), language.name().into());
        }
        doc
    } else {
        let language = detect_language(dir)?;
        let run = run.ok_or_else(|| {
            CliError::usage("has no scripts.run in the compose file, so the bundle has no start command: add `scripts.run`")
        })?;
        let mut doc = Mapping::new();
        let mut put = |key: &str, value: Value| doc.insert(key.into(), value);
        put("iii", "v1".into());
        put("name", name.into());
        put("language", language.name().into());
        put("deploy", "bundle".into());
        let image = base_image.or((language == Language::Python).then_some(PYTHON_IMAGE));
        if let Some(image) = image {
            let mut runtime = Mapping::new();
            runtime.insert("base_image".into(), image.into());
            put("runtime", Value::Mapping(runtime));
        }
        let mut scripts = Mapping::new();
        scripts.insert("start".into(), run.into());
        put("scripts", Value::Mapping(scripts));
        Value::Mapping(doc)
    };
    manifest["name"] = name.into();
    // The compose's `runtime.base_image` lives in the manifest on iii cloud; the manifest's own wins.
    if let Some(image) = base_image
        && manifest
            .get("runtime")
            .and_then(|r| r.get("base_image"))
            .is_none()
        && let Some(doc) = manifest.as_mapping_mut()
    {
        let runtime = doc
            .entry("runtime".into())
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if let Some(runtime) = runtime.as_mapping_mut() {
            runtime.insert("base_image".into(), image.into());
        }
    }
    let mut added = None;
    let has_install = manifest
        .get("scripts")
        .and_then(|s| s.get("install"))
        .is_some();
    if !has_install && let Some(command) = frozen_install(dir) {
        if let Some(scripts) = manifest
            .as_mapping_mut()
            .ok_or_else(|| CliError::usage(format!("{} is not a mapping", own.display())))?
            .entry("scripts".into())
            .or_insert_with(|| Value::Mapping(Mapping::new()))
            .as_mapping_mut()
        {
            scripts.insert("install".into(), command.into());
        }
        added = Some(command.to_string());
    }
    check_manifest(&manifest, name)?;
    Ok((manifest, added))
}

/// What iii checks when it installs and starts a bundle (the registry CLI's bundle rules).
fn check_manifest(manifest: &Value, name: &str) -> Result<(), CliError> {
    fn text(value: Option<&Value>) -> Option<&str> {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    let scripts = manifest.get("scripts");
    if text(scripts.and_then(|s| s.get("start"))).is_none() {
        return Err(CliError::usage(format!(
            "{name}: {MANIFEST} has no `scripts.start`, the command iii runs to start the worker: add it, or `scripts.run` in the compose file"
        )));
    }
    if text(scripts.and_then(|s| s.get("setup"))).is_some() {
        return Err(CliError::usage(format!(
            "{name}: {MANIFEST} declares `scripts.setup`, which bundles may not use: ship the archive ready to run, or install with `scripts.install`"
        )));
    }
    let runtime = manifest.get("runtime");
    if let Some(image) = runtime.and_then(|r| r.get("base_image"))
        && !image.as_str().is_some_and(plausible_image)
    {
        return Err(CliError::usage(format!(
            "{name}: `runtime.base_image` must be an OCI image reference, e.g. \"node:22-slim\""
        )));
    }
    let python = text(manifest.get("language")).is_some_and(|l| l.eq_ignore_ascii_case("python"))
        || text(manifest.get("manifest")).is_some_and(|m| m.ends_with("pyproject.toml"));
    let image_chosen = ["base_image", "kind", "language"]
        .iter()
        .any(|key| text(runtime.and_then(|r| r.get(*key))).is_some());
    if python && !image_chosen {
        return Err(CliError::usage(format!(
            "{name}: a Python worker needs `runtime.base_image: {PYTHON_IMAGE}` in {MANIFEST}: without it iii runs it on its Node.js image"
        )));
    }
    Ok(())
}

fn plausible_image(image: &str) -> bool {
    let image = image.trim();
    !image.is_empty()
        && image.len() <= 512
        && image.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':' | '@' | '+')
        })
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Source)>) -> Result<(), CliError> {
    let read = std::fs::read_dir(dir)
        .map_err(|e| CliError::failed(format!("cannot read {}: {e}", dir.display())))?;
    for entry in read {
        let entry = entry.map_err(|e| CliError::failed(e.to_string()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| CliError::failed(format!("cannot read {}: {e}", path.display())))?;
        if kind.is_dir() {
            if !LEFT_OUT.contains(&name.as_str()) {
                walk(root, &path, out)?;
            }
        // ponytail: symlinks are left out; follow them when a worker needs one.
        } else if kind.is_file()
            && name != ".DS_Store"
            && !name.starts_with("._")
            && !is_secret(&name)
        {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, Source::File(path)));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let executable = std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0);
    if executable { 0o755 } else { 0o644 }
}

#[cfg(not(unix))]
fn mode_of(_: &Path) -> u32 {
    0o644
}

/// The files of `dir` and `manifest` as a gzipped tar: entries sorted, mtime 0, uid/gid 0,
/// modes 0644 or 0755, gzip header mtime 0.
pub fn pack(dir: &Path, manifest: Value) -> Result<Bundle, CliError> {
    let manifest_text = serde_yaml::to_string(&manifest)
        .map_err(|e| CliError::failed(format!("cannot write {MANIFEST}: {e}")))?;
    if manifest_text.len() > MAX_MANIFEST_BYTES {
        return Err(CliError::usage(format!(
            "{MANIFEST} is {} bytes; iii refuses bundle manifests over 64 KiB",
            manifest_text.len()
        )));
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files)?;
    files.retain(|(rel, _)| rel != MANIFEST);
    files.push((
        MANIFEST.to_string(),
        Source::Bytes(manifest_text.into_bytes()),
    ));
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let io = |e: std::io::Error| CliError::failed(format!("cannot pack the bundle: {e}"));
    let gzip = flate2::GzBuilder::new()
        .mtime(0)
        .operating_system(3)
        .write(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    for (rel, source) in files {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        match source {
            Source::Bytes(bytes) => {
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                tar.append_data(&mut header, &rel, bytes.as_slice())
                    .map_err(io)?;
            }
            Source::File(path) => {
                let file = std::fs::File::open(&path).map_err(io)?;
                header.set_size(file.metadata().map_err(io)?.len());
                header.set_mode(mode_of(&path));
                tar.append_data(&mut header, &rel, file).map_err(io)?;
            }
        }
    }
    let bytes = tar.into_inner().and_then(|gz| gz.finish()).map_err(io)?;
    let sha256 = hex::encode(Sha256::digest(&bytes));
    Ok(Bundle {
        bytes,
        sha256,
        manifest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn names(bundle: &Bundle) -> Vec<String> {
        let gz = flate2::read::GzDecoder::new(bundle.bytes.as_slice());
        tar::Archive::new(gz)
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_same_files_give_the_same_sha256_and_machine_dirs_stay_out() {
        let dir = project(&[
            ("package.json", r#"{"version":"1.2.3"}"#),
            ("src/b.js", "b"),
            ("src/a.js", "a"),
            ("node_modules/x/index.js", "x"),
            (".git/HEAD", "ref"),
            (".iii/build/y", "y"),
            ("__pycache__/z.pyc", "z"),
            (".env", "s"),
            (".env.production", "s"),
            (".npmrc", "s"),
            ("src/.pypirc", "s"),
            ("src/deep/.netrc", "s"),
            ("src/.envrc.js", "kept"),
        ]);
        let pack_it = || {
            let (manifest, _) =
                manifest_for(dir.path(), "orders", Some("node src/a.js"), None).unwrap();
            pack(dir.path(), manifest).unwrap()
        };
        let (first, second) = (pack_it(), pack_it());
        assert_eq!(first.sha256, second.sha256);
        assert_eq!(first.bytes, second.bytes);
        assert_eq!(
            names(&first),
            [
                "iii.worker.yaml",
                "package.json",
                "src/.envrc.js",
                "src/a.js",
                "src/b.js"
            ]
        );
    }

    #[test]
    fn a_compose_base_image_goes_into_the_generated_manifest_unless_the_manifest_has_one() {
        let dir = project(&[("pyproject.toml", "")]);
        let (manifest, _) = manifest_for(
            dir.path(),
            "py",
            Some("python -m py"),
            Some("python:3.12-slim"),
        )
        .unwrap();
        assert_eq!(
            manifest["runtime"]["base_image"],
            Value::from("python:3.12-slim")
        );
        let own = project(&[(
            "iii.worker.yaml",
            "iii: v1\nname: o\ndeploy: bundle\nscripts:\n  start: node a.js\n",
        )]);
        let (manifest, _) = manifest_for(own.path(), "o", None, Some("node:22-slim")).unwrap();
        assert_eq!(
            manifest["runtime"]["base_image"],
            Value::from("node:22-slim")
        );
        let own = project(&[(
            "iii.worker.yaml",
            "iii: v1\nname: o\ndeploy: bundle\nruntime:\n  base_image: mine:1\nscripts:\n  start: node a.js\n",
        )]);
        let (manifest, _) = manifest_for(own.path(), "o", None, Some("node:22-slim")).unwrap();
        assert_eq!(manifest["runtime"]["base_image"], Value::from("mine:1"));
    }

    #[test]
    fn a_changed_file_changes_the_sha256() {
        let dir = project(&[("package.json", "{}"), ("a.js", "1")]);
        let sha = || {
            let (m, _) = manifest_for(dir.path(), "w", Some("node a.js"), None).unwrap();
            pack(dir.path(), m).unwrap().sha256
        };
        let before = sha();
        std::fs::write(dir.path().join("a.js"), "2").unwrap();
        assert_ne!(before, sha());
    }

    #[test]
    fn a_node_project_gets_a_generated_manifest_with_the_frozen_install() {
        let dir = project(&[("package.json", "{}"), ("pnpm-lock.yaml", "")]);
        let (manifest, added) =
            manifest_for(dir.path(), "orders", Some("node dist/index.js"), None).unwrap();
        assert_eq!(manifest["iii"], Value::from("v1"));
        assert_eq!(manifest["name"], Value::from("orders"));
        assert_eq!(manifest["language"], Value::from("node"));
        assert_eq!(manifest["deploy"], Value::from("bundle"));
        assert_eq!(
            manifest["scripts"]["start"],
            Value::from("node dist/index.js")
        );
        assert_eq!(
            manifest["scripts"]["install"],
            Value::from("pnpm install --frozen-lockfile --prod")
        );
        assert_eq!(
            added.as_deref(),
            Some("pnpm install --frozen-lockfile --prod")
        );
    }

    #[test]
    fn the_install_follows_the_lockfile_and_a_python_project_gets_its_image() {
        for (lock, install) in [
            ("package-lock.json", "npm ci --omit=dev"),
            ("bun.lock", "bun install --frozen-lockfile --production"),
            ("bun.lockb", "bun install --frozen-lockfile --production"),
            ("uv.lock", "uv sync --frozen --no-dev"),
            ("requirements.txt", "pip install -r requirements.txt"),
        ] {
            let dir = project(&[(lock, "")]);
            assert_eq!(frozen_install(dir.path()), Some(install), "{lock}");
        }
        let dir = project(&[("pyproject.toml", ""), ("uv.lock", "")]);
        let (manifest, _) = manifest_for(dir.path(), "py", Some("python -m py"), None).unwrap();
        assert_eq!(manifest["language"], Value::from("python"));
        assert_eq!(manifest["runtime"]["base_image"], Value::from(PYTHON_IMAGE));
        assert!(frozen_install(project(&[("package.json", "{}")]).path()).is_none());
    }

    #[test]
    fn an_own_manifest_keeps_its_install_and_takes_the_published_name() {
        let dir = project(&[
            (
                "iii.worker.yaml",
                "iii: v1\nname: other\ndeploy: bundle\nscripts:\n  install: ''\n  start: node a.js\n",
            ),
            ("package.json", "{}"),
            ("pnpm-lock.yaml", ""),
        ]);
        let (manifest, added) = manifest_for(dir.path(), "@acme/orders", None, None).unwrap();
        assert_eq!(manifest["name"], Value::from("@acme/orders"));
        assert_eq!(manifest["scripts"]["install"], Value::from(""));
        assert_eq!(added, None);
    }

    #[test]
    fn an_own_manifest_without_a_language_gets_the_one_its_folder_shows() {
        let manifest =
            |files: &[(&str, &str)]| manifest_for(project(files).path(), "@acme/w", None, None);
        let node = "name: w\ndeploy: bundle\nscripts:\n  start: node a.js\n";
        let (built, _) = manifest(&[("iii.worker.yaml", node), ("package.json", "{}")]).unwrap();
        assert_eq!(built["language"], Value::from("node"));

        // A manifest that names one keeps it, even against the folder.
        let python = "name: w\ndeploy: bundle\nlanguage: python\nruntime:\n  base_image: python:3.12-slim\nscripts:\n  start: python a.py\n";
        let (built, _) = manifest(&[("iii.worker.yaml", python), ("package.json", "{}")]).unwrap();
        assert_eq!(built["language"], Value::from("python"));

        // A folder that doesn't tell, or shows two languages, leaves it as it is.
        let (built, _) = manifest(&[("iii.worker.yaml", node)]).unwrap();
        assert!(built.get("language").is_none());
        let both = [
            ("iii.worker.yaml", node),
            ("package.json", "{}"),
            ("requirements.txt", ""),
        ];
        let (built, _) = manifest(&both).unwrap();
        assert!(built.get("language").is_none());
    }

    #[test]
    fn binaries_and_non_bundles_are_refused() {
        let empty = project(&[]);
        let error = manifest_for(empty.path(), "w", Some("./w"), None).unwrap_err();
        assert!(error.message.contains("Cargo.toml or go.mod"));
        let binary = project(&[("iii.worker.yaml", "name: w\ndeploy: binary\n")]);
        assert!(
            manifest_for(binary.path(), "w", None, None)
                .unwrap_err()
                .message
                .contains("deploy: bundle")
        );
        let none = project(&[("package.json", "{}")]);
        assert!(
            manifest_for(none.path(), "w", None, None)
                .unwrap_err()
                .message
                .contains("scripts.run")
        );
    }
}
