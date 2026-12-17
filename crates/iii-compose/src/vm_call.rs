// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a VM container's scripts get from Compose (tech-specs/2026-11-19-iii-call-sandbox,
//! section 4.2).
//!
//! A VM container's `scripts.build` is `iii call sandbox::build worker=<container>` and its
//! `scripts.run` is `iii call sandbox::start worker=<container>`. Everything else those calls
//! need comes from Compose: `sandbox::layer_own_vm_env` lays the VM's context over the
//! container's variables, and once the process environment is final, [`lay_call_defaults`]
//! turns it into the `sandbox::build` and `sandbox::start` entries of `III_CALL_DEFAULTS`, under
//! the `default` namespace the lines resolve in, which `iii call` merges under the line's own
//! arguments. The token and the worker's variables never reach the process's arguments, nor a
//! function of the same id in another namespace.

use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use iii_sandbox_contract::{SandboxBuildRequest, SandboxStartRequest, WorkerMount, WorkerSource};
use serde_json::{Map, Value};

use crate::fx::clients;

/// The scoped `worker::*` token of the container's own VM.
pub const TOKEN_ENV: &str = "III_SANDBOX_TOKEN";
/// The VM's state key: the same key boots the same persistent state.
pub const STATE_KEY_ENV: &str = "III_SANDBOX_STATE_KEY";
/// The adapter's name, e.g. `sandbox-libkrun`.
pub const ADAPTER_ENV: &str = "III_SANDBOX_ADAPTER";
/// The namespace the adapter's functions are registered in.
pub const ADAPTER_NAMESPACE_ENV: &str = "III_SANDBOX_NAMESPACE";
/// A `path://` worker's directory, synced into the VM.
pub const WORKER_DIR_ENV: &str = "III_WORKER_DIR";
/// A registry package's directory, `.iii/workers/<container>`.
pub const PACKAGE_DIR_ENV: &str = "III_PACKAGE_DIR";
/// A registry package's manifest name, which for an alias is the package it stands for.
pub const PACKAGE_NAME_ENV: &str = "III_PACKAGE_NAME";
/// A package container's package kind, `bundle` or `binary`: a binary in a VM boots as
/// `WorkerSource::Binary`.
pub const PACKAGE_KIND_ENV: &str = "III_PACKAGE_KIND";
/// The container's build directory, `<project>/.iii/build/<container>`.
pub const BUILD_DIR_ENV: &str = "III_BUILD_DIR";
/// The compose file's canonical path, the same as `III_COMPOSE_FILE`.
pub const BUILD_COMPOSE_FILE_ENV: &str = "III_BUILD_COMPOSE_FILE";
/// `scripts.build_timeout` in milliseconds.
pub const BUILD_TIMEOUT_ENV: &str = "III_BUILD_TIMEOUT_MS";
/// The container's already-expanded image override from the Compose plan; empty means none.
pub const BUILD_BASE_IMAGE_ENV: &str = "III_BUILD_BASE_IMAGE";
/// The daemon's resolved worker URI, never re-expanded in the container's environment.
pub(crate) const BUILD_WORKER_ENV: &str = "III_BUILD_WORKER";
/// The names of the variables that belong to the worker and reach the guest, a JSON list.
pub const WORKER_ENV_KEYS_ENV: &str = "III_WORKER_ENV_KEYS";
/// How long Compose waits after its SIGTERM before it kills the process.
pub const STOP_TIMEOUT_ENV: &str = "III_STOP_TIMEOUT_MS";
/// The default payloads `iii call` takes by namespace and function id.
pub const CALL_DEFAULTS_ENV: &str = "III_CALL_DEFAULTS";
/// The namespace the `iii call sandbox::*` lines of a VM container's scripts resolve in: they name
/// none, so `default`, where the engine's sandbox router serves them. Their entries of
/// `III_CALL_DEFAULTS` are written under it, so a `sandbox::*` of another namespace gets nothing.
pub const CALL_NAMESPACE: &str = "default";
/// The source a build started from was replaced before its `build.json` was written: nothing is
/// recorded, and building again fixes it.
pub const BUILD_INPUT_CHANGED: &str = "BUILD_INPUT_CHANGED";
/// The project's generated client libraries, beside the compose file.
pub const WORKER_CLIENTS_DIR: &str = "worker-clients";
/// Where the VM of a worker in `workers/<w>`, or deeper, sees [`WORKER_CLIENTS_DIR`], read-only.
pub const WORKER_CLIENTS_GUEST_PATH: &str = "/worker-clients";
/// The folder of the worker in its VM at run time: a copy of its folder on the host.
pub const WORKSPACE: &str = "/workspace";

/// The names that a run's copy of a `path://` worker folder at [`WORKSPACE`], and its sync,
/// leave out at any depth, as `sandbox-libkrun` copies: `IGNORED_DIR_NAMES` of its source
/// watcher. `.iii`, in any ASCII case, too. Read by [`copy_leaves_out`] only.
const COPY_LEAVES_OUT: [&str; 31] = [
    "node_modules",
    ".pnpm-store",
    ".parcel-cache",
    ".turbo",
    ".next",
    ".nuxt",
    ".svelte-kit",
    "dist",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    "vendor",
    ".bundle",
    ".gradle",
    ".m2",
    ".nuget",
    "_build",
    ".cache",
    ".git",
    ".svn",
    ".hg",
    ".idea",
    ".vscode",
    ".DS_Store",
    ".build",
    ".workers",
];
/// The names that the copy leaves out as a folder (not a link) at the root of the worker
/// folder only: `ROOT_IGNORED_DIR_NAMES` of the adapter.
const COPY_LEAVES_OUT_AT_ROOT: [&str; 5] = ["build", "out", "obj", "coverage", "deps"];

/// Whether the copy at [`WORKSPACE`] leaves out the entry `name`. `root_folder`: the entry is a
/// folder, not a link, at the root of the worker folder.
fn copy_leaves_out(name: &OsStr, root_folder: bool) -> bool {
    name.as_encoded_bytes().eq_ignore_ascii_case(b".iii")
        || name.to_str().is_some_and(|name| {
            COPY_LEAVES_OUT.contains(&name)
                || (root_folder && COPY_LEAVES_OUT_AT_ROOT.contains(&name))
        })
}

const URL_ENV: &str = "III_URL";
const WORKER_NAME_ENV: &str = "III_WORKER_NAME";
const PROJECT_TOKEN_ENV: &str = "III_SANDBOX_WORKER_TOKEN";
/// A stop's budget when Compose names none.
const DEFAULT_STOP_GRACE: Duration = Duration::from_secs(10);

/// Never forwarded into the guest, even when listed: Compose's own inputs, the host's engine URL
/// (the adapter gives the guest its own) and the project token.
const NEVER_FORWARDED: [&str; 18] = [
    TOKEN_ENV,
    STATE_KEY_ENV,
    ADAPTER_ENV,
    ADAPTER_NAMESPACE_ENV,
    WORKER_DIR_ENV,
    PACKAGE_DIR_ENV,
    PACKAGE_NAME_ENV,
    PACKAGE_KIND_ENV,
    BUILD_DIR_ENV,
    BUILD_COMPOSE_FILE_ENV,
    BUILD_TIMEOUT_ENV,
    BUILD_BASE_IMAGE_ENV,
    BUILD_WORKER_ENV,
    WORKER_ENV_KEYS_ENV,
    STOP_TIMEOUT_ENV,
    URL_ENV,
    PROJECT_TOKEN_ENV,
    CALL_DEFAULTS_ENV,
];

/// Whether `name` is one of Compose's own inputs to [`lay_call_defaults`]: never taken from the
/// machine's environment, where an `III_WORKER_DIR` would boot a local directory in place of a
/// package, or an `III_SANDBOX_TOKEN` make a VM context of any container.
pub(crate) fn is_vm_input(name: &str) -> bool {
    #[cfg(windows)]
    {
        NEVER_FORWARDED
            .iter()
            .any(|key| crate::spawn::windows_env_key_eq(name, key))
    }
    #[cfg(not(windows))]
    {
        NEVER_FORWARDED.contains(&name)
    }
}

/// The variables `III_CALL_DEFAULTS` replaces in the process's environment.
const REPLACED: [&str; 11] = [
    TOKEN_ENV,
    STATE_KEY_ENV,
    ADAPTER_ENV,
    ADAPTER_NAMESPACE_ENV,
    WORKER_DIR_ENV,
    WORKER_ENV_KEYS_ENV,
    STOP_TIMEOUT_ENV,
    BUILD_TIMEOUT_ENV,
    BUILD_BASE_IMAGE_ENV,
    BUILD_WORKER_ENV,
    PACKAGE_KIND_ENV,
];

fn present<'a>(vars: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    vars.get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

fn required(vars: &BTreeMap<String, String>, name: &str) -> Result<String, String> {
    present(vars, name)
        .map(str::to_string)
        .ok_or_else(|| format!("{name} is not set"))
}

fn millis(vars: &BTreeMap<String, String>, name: &str) -> Result<Option<u64>, String> {
    present(vars, name)
        .map(|ms| {
            ms.parse()
                .map_err(|_| format!("{name} must be a number of milliseconds, not {ms:?}"))
        })
        .transpose()
}

/// The variables `III_WORKER_ENV_KEYS` names, each name exactly as listed, without
/// [`NEVER_FORWARDED`]: the guest's whole environment.
pub(crate) fn worker_env(vars: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    present(vars, WORKER_ENV_KEYS_ENV)
        .and_then(|keys| serde_json::from_str::<Vec<String>>(keys).ok())
        .into_iter()
        .flatten()
        .filter(|key| !NEVER_FORWARDED.contains(&key.as_str()))
        .filter_map(|key| Some((key.clone(), vars.get(&key)?.clone())))
        .collect()
}

/// What the VM of container `worker` boots: a `path://` worker's directory, or a package's, as a
/// bundle or a binary.
fn worker_source(vars: &BTreeMap<String, String>, worker: &str) -> Result<WorkerSource, String> {
    if let Some(dir) = present(vars, WORKER_DIR_ENV) {
        return Ok(WorkerSource::Local {
            host_path: dir.to_string(),
            run_override: None,
        });
    }
    let Some(dir) = present(vars, PACKAGE_DIR_ENV) else {
        return Err(format!(
            "neither {WORKER_DIR_ENV} nor {PACKAGE_DIR_ENV} is set, so there is no worker to boot"
        ));
    };
    let package = required(vars, PACKAGE_NAME_ENV)?;
    if present(vars, PACKAGE_KIND_ENV) == Some("binary") {
        return crate::vm_binary::worker_source(worker, &package, Path::new(dir))
            .map_err(|error| error.to_string());
    }
    Ok(WorkerSource::Bundle {
        package,
        host_path: dir.to_string(),
    })
}

/// What the VM of worker `name` mounts, from the variables `vars` that
/// `sandbox::layer_own_vm_env` lays: [`library_mounts`] of its worker folder, or of its
/// package's. Compose reads it before a build and a start, and `iii call` again.
pub(crate) fn mounts(
    vars: &BTreeMap<String, String>,
    name: &str,
) -> Result<Vec<WorkerMount>, String> {
    let project = present(vars, BUILD_COMPOSE_FILE_ENV).and_then(|file| Path::new(file).parent());
    let worker = present(vars, WORKER_DIR_ENV).or_else(|| present(vars, PACKAGE_DIR_ENV));
    match (project, worker) {
        (Some(project), Some(worker)) => library_mounts(project, Path::new(worker), name),
        _ => Ok(Vec::new()),
    }
}

/// The mounts of the project's library `<project>/worker-clients` for the VM of worker `name`,
/// whose folder `worker` the VM has at `/workspace`. The places are the ones of a VM of
/// `fx::check` (`fx::clients`), from `/workspace`, so the path that `fx::generate` prints, and
/// the path that npm saves, read the library on the host and in the VM:
///
/// - The library at [`clients::place_in`]: `/worker-clients` for a worker in `workers/<w>` or
///   deeper, the same relative path for a worker out of the compose folder. In `/workspace` (a
///   worker in the compose folder), no mount: the copy of the worker folder has
///   `worker-clients`, which must then read in it ([`in_copy`]). A mount may not be there.
/// - For an npm worker with a linked `worker-clients`, the library at the place of the link's
///   target too ([`clients::alias_in`]), with the same refusals as in a check; in `/workspace`,
///   no mount: the target must read in the copy too.
///
/// Each mount is read-only, of the canonical folder, and passes the contract's own checks. No
/// folder: no mount, and no field, which an adapter older than contract 1.6 accepts. An error
/// says why the VM cannot have the library, and what to do.
pub(crate) fn library_mounts(
    project: &Path,
    worker: &Path,
    name: &str,
) -> Result<Vec<WorkerMount>, String> {
    let Some(library) = clients::library_at(project) else {
        return Ok(Vec::new());
    };
    let worker = std::fs::canonicalize(worker).unwrap_or_else(|_| worker.to_path_buf());
    let mount = |guest_path: String| WorkerMount {
        host_path: library.folder.to_string_lossy().into_owned(),
        guest_path,
        read_only: true,
    };
    let clients_path = library.base.join(WORKER_CLIENTS_DIR);
    // A place in `/workspace` must read in the copy of the worker folder.
    let read_in_copy = |path: &Path| match in_copy(&worker, path) {
        Ok(()) => Ok(()),
        Err(Gap::LeftOut(entry)) => Err(format!(
            "the library of the project reads through `{}` of the folder of `{name}`, which its \
             copy at {WORKSPACE} leaves out, as it leaves out each dependency, cache and \
             build-output folder (such as `node_modules`, `target` and `dist`). Put the library \
             in a folder that the copy keeps, such as `shared/`.",
            entry.display()
        )),
        Err(Gap::Link) => {
            let link = std::fs::read_link(&clients_path).map_or_else(
                |_| "a folder".to_string(),
                |to| format!("`{}`", to.display()),
            );
            Err(format!(
                "`worker-clients` links to {link}, which the copy of the folder of `{name}` at \
                 {WORKSPACE} does not have: each link on the way must be relative and stay in \
                 that folder. Make `worker-clients` a real folder, or a relative link to a folder \
                 in the compose folder."
            ))
        }
    };
    let mut mounts = Vec::new();
    let place = clients::place_in(WORKSPACE, &library, &worker);
    if Path::new(&place).starts_with(WORKSPACE) {
        read_in_copy(&clients_path)?;
    } else {
        mounts.push(mount(place));
    }
    let language = worker_language(&worker);
    let alias = clients::alias_in(WORKSPACE, &library, name, &worker, language.as_deref())
        .map_err(|error| error.to_string())?;
    if let Some(alias) = alias {
        if Path::new(&alias.place).starts_with(WORKSPACE) {
            read_in_copy(&library.folder)?;
        } else {
            mounts.push(mount(alias.place));
        }
    }
    iii_sandbox_contract::validate_mounts(&mounts).map_err(|why| {
        format!(
            "the VM of `{name}` cannot have the library of the project: {why}. Put the worker \
             folder in the compose folder, where its VM has the library at \
             {WORKER_CLIENTS_GUEST_PATH}."
        )
    })?;
    Ok(mounts)
}

/// The language of the worker in `folder`: `language` of its `iii.worker.yaml`, else
/// `runtime.kind`.
fn worker_language(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("iii.worker.yaml")).ok()?;
    let manifest: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    let language = manifest
        .get("language")
        .or_else(|| manifest.get("runtime")?.get("kind"))?;
    language.as_str().map(str::to_string)
}

/// Why a path does not read as a folder in the copy at [`WORKSPACE`].
#[derive(Debug)]
enum Gap {
    /// A link on the way is absolute or leaves the folder, or the path is no folder.
    Link,
    /// The copy leaves out this entry on the way, a path in the folder ([`copy_leaves_out`]).
    LeftOut(PathBuf),
}

/// Whether `path` reads as a folder in the copy of the folder `root` at [`WORKSPACE`]: the copy
/// keeps the links as they are, so each link on the way is relative and stays in `root`, and it
/// leaves out the entries of [`copy_leaves_out`]. `root` is canonical.
fn in_copy(root: &Path, path: &Path) -> Result<(), Gap> {
    enum Part {
        Up,
        Name(OsString),
    }
    let parts = |path: &Path| -> VecDeque<Part> {
        path.components()
            .filter_map(|part| match part {
                Component::ParentDir => Some(Part::Up),
                Component::Normal(name) => Some(Part::Name(name.to_os_string())),
                _ => None,
            })
            .collect()
    };
    let Ok(rest) = path.strip_prefix(root) else {
        return Err(Gap::Link);
    };
    let mut todo = parts(rest);
    let mut at: PathBuf = root.to_path_buf();
    let mut links = 0;
    while let Some(part) = todo.pop_front() {
        match part {
            Part::Up if at == root => return Err(Gap::Link),
            Part::Up => {
                at.pop();
            }
            Part::Name(name) => {
                let next = at.join(&name);
                let Ok(meta) = std::fs::symlink_metadata(&next) else {
                    return Err(Gap::Link);
                };
                if copy_leaves_out(&name, at == root && meta.is_dir()) {
                    let entry = next.strip_prefix(root).unwrap_or(&next);
                    return Err(Gap::LeftOut(entry.to_path_buf()));
                }
                if !meta.file_type().is_symlink() {
                    at = next;
                    continue;
                }
                links += 1;
                let Ok(target) = std::fs::read_link(&next) else {
                    return Err(Gap::Link);
                };
                if links > 40 || target.has_root() {
                    return Err(Gap::Link);
                }
                for part in parts(&target).into_iter().rev() {
                    todo.push_front(part);
                }
            }
        }
    }
    if at.is_dir() { Ok(()) } else { Err(Gap::Link) }
}

/// The image the container's last build wrote, as its `build.json` records it; `None` without
/// one, and `sandbox::start` is then left out: Compose builds a container before it runs it.
fn built_image(build_dir: &str) -> Option<String> {
    crate::build_record::read(Path::new(build_dir))
        .ok()
        .flatten()
        .and_then(|record| record.image)
        .map(|image| image.build_id)
}

/// The `sandbox::build` and `sandbox::start` entries of `III_CALL_DEFAULTS`, from the variables
/// `sandbox::layer_own_vm_env` laid in the final environment `vars`.
pub(crate) fn call_defaults(vars: &BTreeMap<String, String>) -> Result<Value, String> {
    let worker = required(vars, WORKER_NAME_ENV)?;
    let adapter = required(vars, ADAPTER_ENV)?;
    let namespace = required(vars, ADAPTER_NAMESPACE_ENV)?;
    let auth = required(vars, TOKEN_ENV)?;
    let state_key = required(vars, STATE_KEY_ENV)?;
    let build_dir = required(vars, BUILD_DIR_ENV)?;
    let source = worker_source(vars, &worker)?;
    let env = worker_env(vars);
    let mounts = mounts(vars, present(vars, WORKER_NAME_ENV).unwrap_or_default())?;
    let stop_grace =
        millis(vars, STOP_TIMEOUT_ENV)?.map_or(DEFAULT_STOP_GRACE, Duration::from_millis) * 9 / 10;

    let mut defaults = Map::new();
    let build = SandboxBuildRequest {
        worker: worker.clone(),
        adapter: adapter.clone(),
        namespace: namespace.clone(),
        auth: auth.clone(),
        state_key: state_key.clone(),
        source: source.clone(),
        env: env.clone(),
        build_dir: build_dir.clone(),
        base_image: present(vars, BUILD_BASE_IMAGE_ENV).map(str::to_string),
        timeout_ms: Some(
            millis(vars, BUILD_TIMEOUT_ENV)?
                .unwrap_or(crate::config::DEFAULT_BUILD_TIMEOUT.as_millis() as u64),
        ),
        mounts: mounts.clone(),
        stdout: None,
        stderr: None,
    };
    defaults.insert(
        iii_sandbox_contract::SANDBOX_BUILD.to_string(),
        serde_json::to_value(build).map_err(|error| error.to_string())?,
    );
    if let Some(build_id) = built_image(&build_dir) {
        let start = SandboxStartRequest {
            worker,
            adapter,
            namespace,
            auth,
            state_key,
            source,
            env,
            build_dir,
            build_id,
            engine_url: required(vars, URL_ENV)?,
            stop_grace_ms: Some(stop_grace.as_millis() as u64),
            command: None,
            mounts,
            stdout: None,
            stderr: None,
        };
        defaults.insert(
            iii_sandbox_contract::SANDBOX_START.to_string(),
            serde_json::to_value(start).map_err(|error| error.to_string())?,
        );
    }
    Ok(Value::Object(defaults))
}

/// What a sealed start (iii fx) of container `worker` boots, from the VM context `vars`: the
/// source, and the image of the container's last build, when there is one.
pub(crate) fn sealed_source(
    vars: &BTreeMap<String, String>,
    worker: &str,
) -> Result<(WorkerSource, Option<iii_sandbox_contract::WorkerBuildRef>), String> {
    let source = worker_source(vars, worker)?;
    let build_dir = required(vars, BUILD_DIR_ENV)?;
    let build = built_image(&build_dir).map(|build_id| iii_sandbox_contract::WorkerBuildRef {
        build_id,
        build_dir,
    });
    Ok((source, build))
}

/// Turns the VM context `sandbox::layer_own_vm_env` laid in the final environment `env` into
/// `III_CALL_DEFAULTS`, and removes the variables it replaces. An environment without that context
/// (any container that does not run in a VM) is left as it is. A context that does not read is
/// logged and left out: the call then names what it lacks.
pub(crate) fn lay_call_defaults(env: &mut BTreeMap<String, String>) {
    if !env.contains_key(TOKEN_ENV) {
        return;
    }
    match call_defaults(env) {
        Ok(defaults) => {
            let mut by_namespace = Map::new();
            by_namespace.insert(CALL_NAMESPACE.to_string(), defaults);
            env.insert(
                CALL_DEFAULTS_ENV.to_string(),
                Value::Object(by_namespace).to_string(),
            );
        }
        Err(error) => {
            let worker = env.get(WORKER_NAME_ENV).cloned().unwrap_or_default();
            crate::report::daemon_line(
                &format!("{worker}: the VM context for iii call is incomplete: {error}"),
                true,
            );
        }
    }
    for name in REPLACED {
        env.remove(name);
    }
}

/// The `code` and `message` of the `Error:` line `iii call` prints for a failed call, on one line
/// when its stderr is not a terminal, as it is under Compose.
pub(crate) fn call_failure(line: &str) -> Option<(String, String)> {
    let error: Value = serde_json::from_str(line.trim().strip_prefix("Error: ")?).ok()?;
    let code = error.get("code")?.as_str()?.to_string();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some((code, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn compose_vars() -> BTreeMap<String, String> {
        BTreeMap::from(
            [
                (TOKEN_ENV, "scoped"),
                (STATE_KEY_ENV, "state"),
                (ADAPTER_ENV, "sandbox-libkrun"),
                (ADAPTER_NAMESPACE_ENV, "shop"),
                (WORKER_DIR_ENV, "/work/api"),
                (WORKER_NAME_ENV, "api"),
                (URL_ENV, "ws://127.0.0.1:49134"),
                (BUILD_DIR_ENV, "/work/.iii/build/api"),
                (BUILD_TIMEOUT_ENV, "60000"),
                (STOP_TIMEOUT_ENV, "10000"),
                (
                    WORKER_ENV_KEYS_ENV,
                    r#"["KEY","III_WORKER_NAME","III_URL","III_SANDBOX_TOKEN"]"#,
                ),
                ("KEY", "secret"),
                ("HOST_ONLY", "x"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string())),
        )
    }

    #[test]
    fn the_defaults_carry_the_vm_and_only_the_workers_variables() {
        let defaults = call_defaults(&compose_vars()).unwrap();
        let build = &defaults["sandbox::build"];
        assert_eq!(build["worker"], "api");
        assert_eq!(build["namespace"], "shop");
        assert_eq!(build["auth"], "scoped");
        assert_eq!(build["timeout_ms"], 60000);
        assert_eq!(build["source"]["kind"], "local");
        assert_eq!(build["source"]["host_path"], "/work/api");
        assert_eq!(
            build["env"],
            serde_json::json!({ "KEY": "secret", "III_WORKER_NAME": "api" }),
            "neither the host's URL, the token nor a host variable reaches the guest"
        );
        assert!(
            defaults.get("sandbox::start").is_none(),
            "no build yet, so nothing to start"
        );
    }

    /// A `build.json` for `api` in `build_dir`, so the defaults have a `sandbox::start` entry.
    fn record_build(build_dir: &Path) {
        std::fs::create_dir_all(build_dir).unwrap();
        std::fs::write(
            build_dir.join("build.json"),
            serde_json::json!({
                "schema": 1, "container": "api",
                "source": { "kind": "path", "dir": "./api" },
                "command": "iii call sandbox::build worker=api",
                "dependency_files": {},
                "image": { "file": "image.erofs", "build_id": "sha256:1",
                    "base_image": { "declared": null, "reference": "python", "digest": null },
                    "adapter": { "name": "sandbox-libkrun", "version": "0.5.0" },
                    "contract": { "major": 1, "minor": 4 } },
                "built_at": "2026-11-19T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn start_is_there_once_a_build_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let build_dir = dir.path().join("api");
        record_build(&build_dir);
        let mut vars = compose_vars();
        vars.insert(
            BUILD_DIR_ENV.to_string(),
            build_dir.to_string_lossy().into_owned(),
        );
        let defaults = call_defaults(&vars).unwrap();
        let start = &defaults["sandbox::start"];
        assert_eq!(start["build_id"], "sha256:1");
        assert_eq!(start["engine_url"], "ws://127.0.0.1:49134");
        assert_eq!(start["stop_grace_ms"], 9000);
    }

    /// The variables of container `api` of the project in `project`, built once, with its worker
    /// folder in `workers/api`.
    fn project_vars(project: &Path) -> BTreeMap<String, String> {
        let build_dir = project.join(".iii/build/api");
        record_build(&build_dir);
        let worker = project.join("workers/api");
        std::fs::create_dir_all(&worker).unwrap();
        let mut vars = compose_vars();
        vars.insert(
            BUILD_DIR_ENV.to_string(),
            build_dir.to_string_lossy().into_owned(),
        );
        vars.insert(
            WORKER_DIR_ENV.to_string(),
            worker.to_string_lossy().into_owned(),
        );
        vars.insert(
            BUILD_COMPOSE_FILE_ENV.to_string(),
            project
                .join("worker-compose.yaml")
                .to_string_lossy()
                .into_owned(),
        );
        vars
    }

    #[test]
    fn the_worker_clients_folder_is_mounted_read_only_in_the_build_and_the_run() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("worker-clients/javascript")).unwrap();
        let defaults = call_defaults(&project_vars(project.path())).unwrap();
        let clients = std::fs::canonicalize(project.path().join("worker-clients")).unwrap();
        let expected = serde_json::json!([{
            "host_path": clients.to_string_lossy(),
            "guest_path": "/worker-clients",
            "read_only": true
        }]);
        assert_eq!(defaults["sandbox::build"]["mounts"], expected);
        assert_eq!(defaults["sandbox::start"]["mounts"], expected);
        let mounts: Vec<WorkerMount> =
            serde_json::from_value(defaults["sandbox::start"]["mounts"].clone()).unwrap();
        assert_eq!(iii_sandbox_contract::validate_mounts(&mounts), Ok(()));
    }

    /// A package's VM has the library by its folder, `.iii/workers/<container>`.
    #[test]
    fn a_package_has_the_library_at_worker_clients() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("worker-clients/javascript")).unwrap();
        let package = project.path().join(".iii/workers/api");
        std::fs::create_dir_all(&package).unwrap();
        let mut vars = project_vars(project.path());
        vars.remove(WORKER_DIR_ENV);
        vars.insert(
            PACKAGE_DIR_ENV.to_string(),
            package.to_string_lossy().into_owned(),
        );
        vars.insert(PACKAGE_NAME_ENV.to_string(), "api".to_string());
        let defaults = call_defaults(&vars).unwrap();
        assert_eq!(
            defaults["sandbox::build"]["mounts"][0]["guest_path"],
            "/worker-clients"
        );
    }

    /// No folder, no field: an adapter older than contract 1.6 gets the request it always got.
    #[test]
    fn without_the_folder_no_mounts_are_sent() {
        let project = tempfile::tempdir().unwrap();
        let vars = project_vars(project.path());
        let defaults = call_defaults(&vars).unwrap();
        for function in ["sandbox::build", "sandbox::start"] {
            assert!(
                defaults[function].get("mounts").is_none(),
                "{function}: {}",
                defaults[function]
            );
        }

        // A file of that name is no folder, and a folder elsewhere is not the project's.
        std::fs::write(project.path().join("worker-clients"), "").unwrap();
        std::fs::create_dir_all(project.path().join("api/worker-clients")).unwrap();
        let defaults = call_defaults(&vars).unwrap();
        assert!(defaults["sandbox::build"].get("mounts").is_none());

        // Nor without the compose file's path.
        let defaults = call_defaults(&compose_vars()).unwrap();
        assert!(defaults["sandbox::build"].get("mounts").is_none());
    }

    /// A project in a new folder of `top`: `worker-clients`, a link to `target` or a folder,
    /// with `javascript/`, and the worker folders `workers/web` (npm) and `workers/py`.
    #[cfg(unix)]
    fn library_project(top: &Path, target: Option<&str>) -> PathBuf {
        let project = top.join("p");
        for (worker, language) in [("workers/web", "typescript"), ("workers/py", "python")] {
            std::fs::create_dir_all(project.join(worker)).unwrap();
            std::fs::write(
                project.join(worker).join("iii.worker.yaml"),
                format!("language: {language}\n"),
            )
            .unwrap();
        }
        let clients = project.join("worker-clients");
        match target {
            Some(target) => {
                let folder = clients.parent().unwrap().join(target).join("javascript");
                std::fs::create_dir_all(folder).unwrap();
                std::os::unix::fs::symlink(target, &clients).unwrap();
            }
            None => std::fs::create_dir_all(clients.join("javascript")).unwrap(),
        }
        std::fs::canonicalize(project).unwrap()
    }

    /// The guest paths of the library mounts of worker `name` in `worker`.
    fn places(project: &Path, worker: &Path, name: &str) -> Result<Vec<String>, String> {
        let mounts = library_mounts(project, worker, name)?;
        Ok(mounts.into_iter().map(|mount| mount.guest_path).collect())
    }

    /// Gap (a): npm saves the target of a link. An npm worker's VM has the library there too, a
    /// second read-only mount of the same folder; a worker of another language does not.
    #[cfg(unix)]
    #[test]
    fn an_npm_worker_has_a_linked_library_at_its_target_too() {
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("shared/clients"));
        let web = project.join("workers/web");
        let mounts = library_mounts(&project, &web, "web").unwrap();
        let folder = project
            .join("shared/clients")
            .to_string_lossy()
            .into_owned();
        let mount = |guest: &str| WorkerMount {
            host_path: folder.clone(),
            guest_path: guest.to_string(),
            read_only: true,
        };
        assert_eq!(mounts, [mount("/worker-clients"), mount("/shared/clients")]);
        assert_eq!(iii_sandbox_contract::validate_mounts(&mounts), Ok(()));
        assert_eq!(
            places(&project, &project.join("workers/py"), "py").unwrap(),
            ["/worker-clients"]
        );
        // `runtime.kind` names the language when `language` does not.
        std::fs::write(web.join("iii.worker.yaml"), "runtime: {kind: javascript}\n").unwrap();
        assert_eq!(
            places(&project, &web, "web").unwrap(),
            ["/worker-clients", "/shared/clients"]
        );
    }

    /// Gap (a), the refusals of a check: a target in the place of the library, or in a folder of
    /// the system.
    #[cfg(unix)]
    #[test]
    fn an_npm_worker_with_no_free_place_for_the_target_is_refused() {
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("../worker-clients/team"));
        let error = places(&project, &project.join("workers/web"), "web").unwrap_err();
        assert!(
            error.contains(
                "needs the library at /worker-clients/team too, but /worker-clients/team is in \
                 /worker-clients, where the VM has the library"
            ),
            "{error}"
        );
        // Python saves the path through the link: no second place.
        assert_eq!(
            places(&project, &project.join("workers/py"), "py").unwrap(),
            ["/worker-clients"]
        );
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("lib"));
        let error = places(&project, &project.join("workers/web"), "web").unwrap_err();
        assert!(
            error.contains("but /lib is a folder of the system"),
            "{error}"
        );
    }

    /// Gap (b): a worker out of the compose folder has the library at the place that its path to
    /// `worker-clients` gives, not at `/worker-clients`.
    #[cfg(unix)]
    #[test]
    fn a_worker_out_of_the_compose_folder_has_the_library_at_its_path() {
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), None);
        let outside = project.parent().unwrap().join("w");
        std::fs::create_dir_all(&outside).unwrap();
        // `../p/worker-clients` from `/workspace`.
        assert_eq!(
            places(&project, &outside, "w").unwrap(),
            ["/p/worker-clients"]
        );
        let deeper = project.parent().unwrap().join("a/b/w");
        std::fs::create_dir_all(&deeper).unwrap();
        assert_eq!(
            places(&project, &deeper, "w").unwrap(),
            ["/p/worker-clients"]
        );
    }

    /// Gap (b): a place in a folder of the system is no mount. The contract's check refuses it
    /// before the adapter does, and the error says what to do.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_place_in_a_folder_of_the_system_is_refused_before_the_adapter() {
        let top = tempfile::tempdir_in("/tmp").unwrap();
        let project = library_project(top.path(), None);
        // From a folder out of `/tmp`, the path to the library goes through `/tmp`.
        let error = places(&project, Path::new("/nowhere/w"), "w").unwrap_err();
        assert!(
            error.starts_with("the VM of `w` cannot have the library of the project: mounts[0]"),
            "{error}"
        );
        assert!(
            error.ends_with(
                "Put the worker folder in the compose folder, where its VM has the library at \
                 /worker-clients."
            ),
            "{error}"
        );
    }

    /// Gap (c): the VM of a worker in the compose folder has `worker-clients` in its copy of the
    /// folder, at `/workspace/worker-clients`, where no mount may go. It reads there when it is
    /// a folder, or relative links that stay in the folder; else the start fails and says so.
    #[cfg(unix)]
    #[test]
    fn a_worker_in_the_compose_folder_reads_the_library_in_its_copy() {
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), None);
        std::fs::write(project.join("iii.worker.yaml"), "language: javascript\n").unwrap();
        assert_eq!(
            places(&project, &project, "root").unwrap(),
            Vec::<String>::new()
        );

        // A relative link in the folder: the copy has it, and the target too.
        std::fs::rename(project.join("worker-clients"), project.join("clients")).unwrap();
        std::os::unix::fs::symlink("clients", project.join("worker-clients")).unwrap();
        assert_eq!(
            places(&project, &project, "root").unwrap(),
            Vec::<String>::new()
        );
        // Through a second link, also relative.
        std::fs::rename(project.join("clients"), project.join("real")).unwrap();
        std::os::unix::fs::symlink("real", project.join("clients")).unwrap();
        assert_eq!(
            places(&project, &project, "root").unwrap(),
            Vec::<String>::new()
        );

        // An absolute link on the way: broken in the copy, though its target is in the folder,
        // and though its path, read from the folder, is a folder there too.
        std::fs::remove_file(project.join("clients")).unwrap();
        std::os::unix::fs::symlink(project.join("real"), project.join("clients")).unwrap();
        let mirror = project.join(project.join("real").strip_prefix("/").unwrap());
        std::fs::create_dir_all(mirror).unwrap();
        let error = places(&project, &project, "root").unwrap_err();
        assert_eq!(
            error,
            "`worker-clients` links to `clients`, which the copy of the folder of `root` at \
             /workspace does not have: each link on the way must be relative and stay in that \
             folder. Make `worker-clients` a real folder, or a relative link to a folder in the \
             compose folder."
        );
        // A relative link out of the folder.
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("../outside"));
        let error = places(&project, &project, "root").unwrap_err();
        assert!(error.starts_with("`worker-clients` links to `../outside`, which the copy"));
    }

    /// A place in `/workspace` must read in the copy, which leaves out what the adapter's copy
    /// leaves out ([`copy_leaves_out`]). A library in such a folder is refused before the build,
    /// for a worker in the compose folder and for the target of an npm worker's link. A folder
    /// that the copy keeps passes.
    #[cfg(unix)]
    #[test]
    fn a_library_in_a_folder_that_the_copy_leaves_out_is_refused() {
        let root = |target: &str| {
            let top = tempfile::tempdir().unwrap();
            let project = library_project(top.path(), Some(target));
            std::fs::write(project.join("iii.worker.yaml"), "language: javascript\n").unwrap();
            places(&project, &project, "root")
        };
        for (target, entry) in [
            ("target/clients", "target"),
            ("shared/node_modules/clients", "shared/node_modules"),
            ("build/clients", "build"),
            (".III/clients", ".III"),
        ] {
            let error = root(target).unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "the library of the project reads through `{entry}` of the folder of `root`, \
                     which its copy at /workspace leaves out"
                )),
                "{target}: {error}"
            );
        }
        // `build` below the root is source: the copy keeps it.
        for target in ["shared/clients", "shared/build/clients"] {
            assert_eq!(root(target).unwrap(), Vec::<String>::new(), "{target}");
        }
        // A link named `build` at the root is no folder: the copy keeps it, and it reads.
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("build"));
        std::fs::rename(project.join("build"), project.join("real")).unwrap();
        std::os::unix::fs::symlink("real", project.join("build")).unwrap();
        std::fs::write(project.join("iii.worker.yaml"), "language: javascript\n").unwrap();
        assert_eq!(
            places(&project, &project, "root").unwrap(),
            Vec::<String>::new()
        );

        // npm saves `target/clients` of `workers/web`, which its copy leaves out. The library
        // at `/worker-clients` is a mount, which reads.
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("workers/web/target/clients"));
        let error = places(&project, &project.join("workers/web"), "web").unwrap_err();
        assert!(
            error.starts_with(
                "the library of the project reads through `target` of the folder of `web`"
            ),
            "{error}"
        );
        assert_eq!(
            places(&project, &project.join("workers/py"), "py").unwrap(),
            ["/worker-clients"]
        );
        // In `shared/` of `workers/web`, the copy has the target: no second mount.
        let top = tempfile::tempdir().unwrap();
        let project = library_project(top.path(), Some("workers/web/shared/clients"));
        assert_eq!(
            places(&project, &project.join("workers/web"), "web").unwrap(),
            ["/worker-clients"]
        );
    }

    #[test]
    fn the_defaults_replace_the_vm_variables_in_the_environment() {
        let mut env = compose_vars();
        lay_call_defaults(&mut env);
        // Under the namespace the scripts' calls resolve in, and no other.
        let defaults: Value = serde_json::from_str(&env[CALL_DEFAULTS_ENV]).unwrap();
        let namespaces: Vec<&String> = defaults.as_object().unwrap().keys().collect();
        assert_eq!(namespaces, ["default"]);
        assert_eq!(defaults["default"]["sandbox::build"]["worker"], "api");
        for name in REPLACED {
            assert!(!env.contains_key(name), "{name}");
        }
        assert_eq!(env["KEY"], "secret");
        assert_eq!(env[BUILD_DIR_ENV], "/work/.iii/build/api");

        let mut host = BTreeMap::from([("KEY".to_string(), "v".to_string())]);
        lay_call_defaults(&mut host);
        assert!(!host.contains_key(CALL_DEFAULTS_ENV));
    }

    #[test]
    fn a_failed_call_is_read_from_its_error_line() {
        assert_eq!(
            call_failure(
                r#"Error: {"code":"S507","message":"setup exited with 1","stacktrace":null}"#
            ),
            Some(("S507".to_string(), "setup exited with 1".to_string()))
        );
        assert_eq!(call_failure("npm ERR! code 1"), None);
        assert_eq!(call_failure("Error: not json"), None);
    }
}
