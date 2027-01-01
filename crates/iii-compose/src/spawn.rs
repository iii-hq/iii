// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The child spawn contract.
//!
//! A child's environment starts with the machine environment visible to the
//! daemon. The container's `env_file`/`environment` values override it, followed
//! by the reserved variables the daemon owns. The resulting map is the entire
//! child environment, so a stale `III_URL` cannot point it at another engine.
//!
//! The plan is computed as data ([`SpawnPlan`]) and only then turned into a
//! process, so the contract is assertable without spawning anything.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::manifest::StartSpec;

/// Environment variables the daemon owns for every child.
///
/// Not because static configuration outranks an environment variable, which
/// would be the wrong way round for most settings. Because each of the first
/// seven is already declared in the compose file, and a second declaration of
/// the same thing is a disagreement nobody resolves. Each earns its place
/// separately, so adding a tenth is a decision, not a habit:
///
/// - `III_URL` is the daemon's own connection. Readiness is observed over it,
///   so a container pointed at another engine is invisible to the daemon that
///   started it and fails as a startup timeout over a worker that is running
///   and serving. Two engines mean two daemons.
/// - `III_NAMESPACE` and `III_WORKER_NAME` are the pair readiness watches.
///   An override would have to be threaded through readiness, the `ChildRecord`
///   and `compose::status` before it could work at all; short of that, compose
///   waits in one place while the child registers in another. Both are already
///   declared, by `namespace:` and by the container key.
/// - `III_COMPOSE_NAMESPACE`, `III_COMPOSE_FILE`, and `III_COMPOSE_DIR` let a
///   managed worker reach the daemon and project that started it, and resolve
///   project-owned paths. The daemon namespace is not the project namespace,
///   and one daemon may own several compose files, so the namespace and file
///   are required for an unambiguous control-plane call. The directory is the
///   canonical parent of that file.
/// - `III_CONFIG_NAME` identifies the configuration service entry. Compose
///   injects the merged execution value there without persisting overrides.
/// - `III_SANDBOX_WORKER_TOKEN`, `III_SANDBOX_HOST_ROOTS` and `III_SANDBOX_PROJECT_ROOT` are
///   not declared in the compose file at all: `sandbox::adapter_env` sets them on
///   the sandbox adapter container and nowhere else. The token authenticates
///   the engine to the adapter's `worker::*` functions, the roots bound the
///   host directories a VM may mount, and the project root bounds sealed mounts. A value from
///   the machine or from `environment` would put the token in another container, or in a VM
///   guest whose environment starts from the host's, or widen the roots.
/// - `III_BUILD_DIR`, `III_BUILD_TIMEOUT_MS`, `III_BUILD_COMPOSE_FILE`, `III_PACKAGE_DIR` and
///   `III_PACKAGE_NAME` are what `iii call sandbox::build` and `iii call sandbox::start` read (spec 8.3), and
///   what a bundle on the host is handed (spec 7.5): Compose sets them, never the file.
/// - `III_INTERFACE` is the `interface.json` (iii fx) in the worker's directory, which the
///   `worker:` source already declares. The SDK sends each function's effects from it, so a
///   value from the machine would give every worker the effects of one.
/// - `III_FX` carries the worker's trust ceiling ([`crate::fx::trust`]) and, when assigned, its
///   expanded `fx.allowed_effects`. A value from the worker's environment must not override this policy.
pub const RESERVED_ENV: [&str; 21] = [
    "III_URL",
    "III_NAMESPACE",
    "III_COMPOSE_NAMESPACE",
    "III_COMPOSE_FILE",
    "III_COMPOSE_DIR",
    "III_CONFIG_NAME",
    "III_WORKER_NAME",
    "III_SANDBOX_WORKER_TOKEN",
    "III_SANDBOX_HOST_ROOTS",
    "III_SANDBOX_PROJECT_ROOT",
    crate::vm_call::BUILD_DIR_ENV,
    crate::vm_call::BUILD_TIMEOUT_ENV,
    crate::vm_call::BUILD_BASE_IMAGE_ENV,
    crate::vm_call::BUILD_WORKER_ENV,
    crate::vm_call::BUILD_COMPOSE_FILE_ENV,
    crate::vm_call::PACKAGE_DIR_ENV,
    crate::vm_call::PACKAGE_NAME_ENV,
    crate::vm_call::PACKAGE_KIND_ENV,
    crate::vm_call::CALL_DEFAULTS_ENV,
    INTERFACE_ENV,
    FX_ENV,
];

/// iii fx: the path of the worker's `interface.json`, for its SDK. Empty: no file.
pub const INTERFACE_ENV: &str = "III_INTERFACE";

/// iii fx: the worker's trust ceiling and optional named effect set blocks, for its SDK.
pub const FX_ENV: &str = "III_FX";

/// The one name of a compose file, however a call names it: canonical, else absolute, else as
/// given. `III_COMPOSE_FILE` and a `ComposeFile` read from disk have it, and the lock is beside it.
pub(crate) fn canonical_compose_file(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Whether a key claims a daemon-owned variable under the host OS's rules.
pub(crate) fn is_reserved_env(name: &str) -> bool {
    #[cfg(windows)]
    {
        RESERVED_ENV.iter().any(|key| windows_env_key_eq(name, key))
    }
    #[cfg(not(windows))]
    {
        RESERVED_ENV.contains(&name)
    }
}

/// Whether `name` carries a registry credential ([`iii_registry::credentials::CREDENTIAL_ENV`]) under
/// the host OS's rules.
pub(crate) fn is_credential_env(name: &str) -> bool {
    #[cfg(windows)]
    {
        iii_registry::credentials::CREDENTIAL_ENV
            .iter()
            .any(|key| windows_env_key_eq(name, key))
    }
    #[cfg(not(windows))]
    {
        iii_registry::credentials::CREDENTIAL_ENV.contains(&name)
    }
}

/// Retired snapshot key, matched using native environment name semantics.
pub(crate) fn is_retired_config_env(name: &str) -> bool {
    #[cfg(windows)]
    {
        windows_env_key_eq(name, "III_CONFIG")
    }
    #[cfg(not(windows))]
    {
        name == "III_CONFIG"
    }
}

/// Cloneable so hooks can reuse a container's context with a different command.
#[derive(Debug, Clone)]
pub struct SpawnCtx<'a> {
    pub engine_url: &'a str,
    pub namespace: &'a str,
    pub compose_namespace: &'a str,
    pub compose_file: &'a Path,
    pub container_key: &'a str,
    pub start: &'a StartSpec,
    /// Which configuration entry this container's value was written to, and
    /// therefore the one it should read from.
    ///
    /// A worker owns an id and hardcodes it, which makes the id a global
    /// scarce name: two projects each running `state` share one entry and
    /// overwrite each other. Telling the worker its id instead lets one
    /// project call it `state-finance` and another `state-hr`.
    pub config_name: Option<&'a str>,
    pub working_dir: &'a Path,
    /// Already-merged `env_file` + `environment` for this container. Reserved
    /// keys are rejected before they get here.
    pub user_env: &'a BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnPlan {
    pub program: String,
    pub args: Vec<String>,
    /// The child's complete environment, including the machine environment
    /// captured when the plan was built.
    pub env: BTreeMap<String, String>,
    pub working_dir: PathBuf,
}

/// The device id `iii project init` wrote beside the compose file. The same
/// value the engine reports telemetry under, so a worker's own events land on
/// the machine that produced them rather than on an identity of their own.
///
/// Its own small parse rather than a shared one: `iii-compose` does not depend
/// on the engine crate that owns telemetry, and this is four lines of INI.
pub(crate) const HOST_USER_ID_ENV: &str = "III_HOST_USER_ID";

/// Identify the project-scoped telemetry key using the host's naming rules.
pub(crate) fn is_host_user_id(name: &str) -> bool {
    #[cfg(windows)]
    {
        windows_env_key_eq(name, HOST_USER_ID_ENV)
    }
    #[cfg(not(windows))]
    {
        name == HOST_USER_ID_ENV
    }
}

fn project_device_id(compose_dir: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(compose_dir.join(".iii").join("project.ini")).ok()?;
    contents.lines().find_map(|line| {
        line.trim()
            .strip_prefix("device_id=")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

/// Snapshot only the inherited entries that the child spawn plan can actually receive.
pub(crate) fn inherited_utf8_environment(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> BTreeMap<String, String> {
    vars.into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| !is_host_user_id(name))
        .collect()
}

/// Builds the spawn plan for one container.
///
/// Precedence, lowest to highest: machine environment, then the container's
/// `env_file`/`environment`, then the reserved contract. A user value can never
/// win over a reserved key: those are rejected before the plan is built. The
/// machine environment never supplies a registry credential
/// ([`iii_registry::credentials::CREDENTIAL_ENV`]); only the container's own values can.
pub fn spawn_plan(ctx: &SpawnCtx<'_>) -> SpawnPlan {
    // Plans also carry environment values into VMs, whose protocol uses UTF-8.
    // Ignore non-Unicode entries instead of panicking as std::env::vars would.
    let env = inherited_utf8_environment(std::env::vars_os());
    spawn_plan_with_env(ctx, env)
}

/// The environment a VM guest boots with: the container's `env_file` and
/// `environment` and the reserved contract, never this machine's. A process
/// Compose spawns runs here and inherits the machine environment; a guest is
/// another machine, and the host's variables (provider keys among them) are not
/// its to read. `iii call sandbox::start` hands its guest the same set.
pub fn guest_env(ctx: &SpawnCtx<'_>) -> BTreeMap<String, String> {
    spawn_plan_with_env(ctx, BTreeMap::new()).env
}

/// Match the OS's ordinal case folding, including non-ASCII environment names.
#[cfg(windows)]
pub(crate) fn windows_env_key_eq(left: &str, right: &str) -> bool {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    let left: Vec<u16> = left.encode_utf16().collect();
    let right: Vec<u16> = right.encode_utf16().collect();
    // Windows folds individual UTF-16 code units without changing their count.
    if left.len() != right.len() {
        return false;
    }
    if left.is_empty() {
        return true;
    }
    let len = i32::try_from(left.len()).expect("environment key exceeds Windows API length limit");
    // SAFETY: Both pointers reference initialized UTF-16 buffers with `len`
    // elements, and both buffers remain alive for the duration of the call.
    let result = unsafe { CompareStringOrdinal(left.as_ptr(), len, right.as_ptr(), len, 1) };
    assert_ne!(
        result,
        0,
        "comparing environment keys failed: {}",
        std::io::Error::last_os_error()
    );
    result == CSTR_EQUAL
}

fn spawn_plan_with_env(ctx: &SpawnCtx<'_>, mut env: BTreeMap<String, String>) -> SpawnPlan {
    // Telemetry identity belongs to this project, not the daemon's parent.
    // Explicit container values are applied below and may still override it.
    env.retain(|name, _| !is_host_user_id(name));
    // The machine never supplies a reserved name. The sandbox guards reach a
    // container only through its own `user_env` (the adapter's), so a host that
    // exports one cannot hand it to another container or to a VM guest.
    env.retain(|name, _| !is_reserved_env(name));
    // Nor does it supply what Compose hands a VM's `iii call`, which would route it elsewhere.
    env.retain(|name, _| !crate::vm_call::is_vm_input(name));
    // Nor a registry token: Compose reads `III_REGISTRY_TOKEN` in its own process, and any worker
    // or hook of the project, public packages included, could otherwise read it and send it
    // anywhere. A container that needs it declares it in `environment` or `env_file`, applied
    // below like any explicit value.
    env.retain(|name, _| !is_credential_env(name));
    // Nor the token of the user: a worker has its own.
    env.remove(iii_compose_base::operator::OPERATOR_TOKEN_ENV);
    // Windows environment names are case-insensitive. Remove host spellings
    // before overlaying explicit values, rather than relying on map sort order.
    #[cfg(windows)]
    env.retain(|name, _| !ctx.user_env.keys().any(|key| windows_env_key_eq(name, key)));

    env.extend(ctx.user_env.clone());

    env.insert("III_URL".to_string(), ctx.engine_url.to_string());
    env.insert("III_NAMESPACE".to_string(), ctx.namespace.to_string());
    env.insert(
        "III_COMPOSE_NAMESPACE".to_string(),
        ctx.compose_namespace.to_string(),
    );
    let compose_file = canonical_compose_file(ctx.compose_file);
    env.insert(
        "III_COMPOSE_FILE".to_string(),
        compose_file.to_string_lossy().to_string(),
    );
    let compose_dir = compose_file
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    env.insert(
        "III_COMPOSE_DIR".to_string(),
        compose_dir.to_string_lossy().to_string(),
    );
    // The project's device id, for workers that report telemetry of their own.
    // Not reserved: `environment:` still wins, which is what a test or a CI run
    // wants. A project with no `.iii/project.ini` — one not scaffolded by
    // `iii project init` — simply has no id to publish, so the variable is
    // absent and a worker must treat it as optional.
    if !env.keys().any(|name| is_host_user_id(name))
        && let Some(device_id) = project_device_id(compose_dir)
    {
        env.insert(HOST_USER_ID_ENV.to_string(), device_id);
    }
    env.insert("III_WORKER_NAME".to_string(), ctx.container_key.to_string());
    // Retired delivery channel: do not inherit a stale snapshot from the host.
    env.retain(|name, _| !is_retired_config_env(name));
    match ctx.config_name {
        Some(name) => {
            env.insert("III_CONFIG_NAME".to_string(), name.to_string());
        }
        None => {
            env.remove("III_CONFIG_NAME");
        }
    }

    // A VM container's scripts are `iii call sandbox::*` lines: the VM's context reaches them in
    // `III_CALL_DEFAULTS`, built from the final environment.
    crate::vm_call::lay_call_defaults(&mut env);

    let (program, args) = match ctx.start {
        StartSpec::Shell(command) => shell_invocation(command),
        StartSpec::Exec { program, args } => (program.to_string_lossy().to_string(), args.clone()),
    };

    SpawnPlan {
        program,
        args,
        env,
        working_dir: ctx.working_dir.to_path_buf(),
    }
}

#[cfg(unix)]
fn shell_invocation(command: &str) -> (String, Vec<String>) {
    (
        "sh".to_string(),
        vec!["-c".to_string(), command.to_string()],
    )
}

#[cfg(windows)]
fn shell_invocation(command: &str) -> (String, Vec<String>) {
    (
        "cmd".to_string(),
        vec!["/C".to_string(), command.to_string()],
    )
}

impl SpawnPlan {
    /// Turns the plan into a runnable command. Process-group placement and exit
    /// watching are the supervisor's job and are not applied here.
    ///
    /// `None` for a plan with no program.
    pub fn command(&self) -> Option<tokio::process::Command> {
        if self.program.is_empty() {
            return None;
        }
        let mut command = tokio::process::Command::new(&self.program);
        #[cfg(windows)]
        if self.program == "cmd" && self.args.len() == 2 && self.args[0] == "/C" {
            use std::os::windows::process::CommandExt;

            // This is already cmd shell syntax, including outer quotes when
            // needed. MSVC argument escaping inserts backslashes that cmd
            // treats literally, breaking quoted executable paths and args.
            command.arg("/C");
            command.as_std_mut().raw_arg(&self.args[1]);
        } else {
            command.args(&self.args);
        }
        #[cfg(not(windows))]
        command.args(&self.args);
        command.current_dir(&self.working_dir);
        // Clear first: the plan is the child's entire environment, so nothing
        // from the daemon's shell can leak in behind it.
        command.env_clear();
        for (name, value) in &self.env {
            command.env(name, value);
        }
        Some(command)
    }
}

/// Directory a container runs in: its explicit `working_dir`, else the worker's
/// own directory, else the compose file's directory.
pub fn resolve_working_dir(
    declared: Option<&Path>,
    worker_dir: Option<&Path>,
    compose_dir: &Path,
) -> PathBuf {
    declared.or(worker_dir).unwrap_or(compose_dir).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        start: &'a StartSpec,
        _config: Option<&'a Path>,
        user_env: &'a BTreeMap<String, String>,
    ) -> SpawnCtx<'a> {
        SpawnCtx {
            engine_url: "ws://127.0.0.1:49134",
            namespace: "orders-1234abcd",
            compose_namespace: "compose-host",
            compose_file: Path::new("/srv/app/worker-compose.yaml"),
            container_key: "api",
            start,
            config_name: None,
            working_dir: Path::new("/srv/app/workers/api"),
            user_env,
        }
    }

    fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn normalize_path(path: &Path) -> PathBuf {
        path.canonicalize()
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }

    #[test]
    fn injects_the_full_contract() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = BTreeMap::new();
        let plan = spawn_plan(&ctx(&start, None, &user_env));
        let expected_compose_file = normalize_path(Path::new("/srv/app/worker-compose.yaml"));
        let expected_compose_dir = expected_compose_file
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        assert_eq!(plan.env["III_URL"], "ws://127.0.0.1:49134");
        assert_eq!(plan.env["III_NAMESPACE"], "orders-1234abcd");
        assert_eq!(plan.env["III_COMPOSE_NAMESPACE"], "compose-host");
        assert_eq!(
            Path::new(&plan.env["III_COMPOSE_FILE"]),
            expected_compose_file.as_path()
        );
        assert_eq!(
            Path::new(&plan.env["III_COMPOSE_DIR"]),
            expected_compose_dir
        );
        assert_eq!(plan.env["III_WORKER_NAME"], "api");
        assert!(!plan.env.contains_key("III_CONFIG"));
        assert_eq!(plan.working_dir, PathBuf::from("/srv/app/workers/api"));
    }

    #[test]
    fn a_vm_guest_gets_no_machine_environment() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = env_of(&[("DECLARED", "yes")]);
        let context = ctx(&start, None, &user_env);
        let machine = env_of(&[("OPENAI_API_KEY", "sk-host"), ("PATH", "/host/bin")]);
        // A host process inherits the machine environment...
        let host = spawn_plan_with_env(&context, machine).env;
        assert_eq!(host["OPENAI_API_KEY"], "sk-host");
        assert_eq!(host["PATH"], "/host/bin");

        // ...a VM guest gets only what the container declares and the contract.
        let guest = guest_env(&context);
        assert!(!guest.contains_key("OPENAI_API_KEY"));
        assert!(!guest.contains_key("PATH"));
        assert_eq!(guest["DECLARED"], "yes");
        assert_eq!(guest["III_URL"], "ws://127.0.0.1:49134");
        assert_eq!(guest["III_WORKER_NAME"], "api");
        for (name, value) in &guest {
            assert_eq!(
                host.get(name),
                Some(value),
                "{name} differs from the host plan"
            );
        }
    }

    /// `III_REGISTRY_TOKEN` on the daemon is for Compose alone: no worker, hook or build step, on
    /// the host or in a VM, receives it from the machine.
    #[test]
    fn the_machine_registry_token_never_reaches_a_spawned_process() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = BTreeMap::new();
        let context = ctx(&start, None, &user_env);
        let mut machine = env_of(&[
            (iii_registry::credentials::TOKEN_ENV, "wdt_machineSecret"),
            ("PATH", "/host/bin"),
        ]);
        #[cfg(windows)]
        machine.insert("iii_registry_token".into(), "wdt_machineSecret".into());
        #[cfg(not(windows))]
        machine.insert("KEEP".into(), "yes".into());

        let plan = spawn_plan_with_env(&context, machine);
        assert_eq!(plan.env["PATH"], "/host/bin");
        for (name, value) in &plan.env {
            assert!(!is_credential_env(name), "{name} reached the plan");
            assert!(!value.contains("machineSecret"), "{name} holds the token");
        }
        // The command is the plan and nothing else: the daemon's own variable cannot slip in.
        let command = plan.command().unwrap();
        assert!(
            command
                .as_std()
                .get_envs()
                .all(|(name, value)| !is_credential_env(&name.to_string_lossy())
                    && !value
                        .is_some_and(|value| value.to_string_lossy().contains("machineSecret")))
        );
        assert!(
            !guest_env(&context)
                .keys()
                .any(|name| is_credential_env(name))
        );
    }

    /// A container that needs a registry token says so in its own `environment` or `env_file`,
    /// and gets exactly the value it declared, on the host and in a VM.
    #[test]
    fn a_container_may_declare_a_registry_token_of_its_own() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = env_of(&[(iii_registry::credentials::TOKEN_ENV, "wdt_declared")]);
        let context = ctx(&start, None, &user_env);
        let plan = spawn_plan_with_env(
            &context,
            env_of(&[(iii_registry::credentials::TOKEN_ENV, "wdt_machineSecret")]),
        );
        assert_eq!(
            plan.env[iii_registry::credentials::TOKEN_ENV],
            "wdt_declared"
        );
        assert_eq!(
            guest_env(&context)[iii_registry::credentials::TOKEN_ENV],
            "wdt_declared"
        );
    }

    #[test]
    fn relative_compose_file_contract_is_canonical() {
        let canonical_cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let temp = tempfile::tempdir_in(&canonical_cwd).unwrap();
        let absolute_file = temp.path().join("worker-compose.yaml");
        std::fs::write(&absolute_file, "containers: {}").unwrap();
        let relative_file = absolute_file.strip_prefix(&canonical_cwd).unwrap();
        let expected_file = absolute_file.canonicalize().unwrap();
        let expected_dir = expected_file.parent().unwrap();

        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = BTreeMap::new();
        let mut context = ctx(&start, None, &user_env);
        context.compose_file = relative_file;
        let plan = spawn_plan(&context);

        assert_eq!(Path::new(&plan.env["III_COMPOSE_FILE"]), expected_file);
        assert_eq!(Path::new(&plan.env["III_COMPOSE_DIR"]), expected_dir);
    }

    /// Machine identity is never inherited; only the project or an explicit
    /// container value may provide it, including native aliases on Windows.
    #[test]
    fn host_user_id_comes_from_the_project_file_and_yields_to_the_container() {
        #[cfg(windows)]
        let names = [HOST_USER_ID_ENV, "iii_host_user_id"];
        #[cfg(not(windows))]
        let names = [HOST_USER_ID_ENV];
        for machine_key in names {
            let temp = tempfile::tempdir().unwrap();
            let compose_file = temp.path().join("worker-compose.yaml");
            std::fs::write(&compose_file, "containers: {}").unwrap();
            let start = StartSpec::Shell("cargo run".to_string());
            let user_env = BTreeMap::new();
            let mut context = ctx(&start, None, &user_env);
            context.compose_file = &compose_file;
            let machine = env_of(&[(machine_key, "other-project")]);

            let plan = spawn_plan_with_env(&context, machine.clone());
            assert!(!plan.env.keys().any(|name| is_host_user_id(name)));

            std::fs::create_dir_all(temp.path().join(".iii")).unwrap();
            std::fs::write(
                temp.path().join(".iii/project.ini"),
                "[project]\nproject_id=p-1\ndevice_id=device-abc\n",
            )
            .unwrap();
            let plan = spawn_plan_with_env(&context, machine.clone());
            assert_eq!(plan.env[HOST_USER_ID_ENV], "device-abc");
            assert_eq!(
                plan.env.keys().filter(|name| is_host_user_id(name)).count(),
                1
            );

            // Explicit overrides, even empty ones, prevent the project fallback.
            for declared_key in names {
                for value in ["from-compose", ""] {
                    let declared = env_of(&[(declared_key, value)]);
                    let mut context = ctx(&start, None, &declared);
                    context.compose_file = &compose_file;
                    let plan = spawn_plan_with_env(&context, machine.clone());
                    assert_eq!(plan.env[declared_key], value);
                    assert_eq!(
                        plan.env.keys().filter(|name| is_host_user_id(name)).count(),
                        1
                    );
                }
            }
        }
    }

    #[test]
    fn retired_snapshot_variable_is_not_inherited() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = BTreeMap::new();
        let plan = spawn_plan_with_env(
            &ctx(&start, None, &user_env),
            env_of(&[("III_CONFIG", "/stale/snapshot.yaml")]),
        );
        assert!(!plan.env.contains_key("III_CONFIG"));
    }

    #[test]
    fn retired_config_filter_respects_platform_environment_names() {
        let start = StartSpec::Shell("cargo run".to_string());
        let explicit = if cfg!(windows) {
            BTreeMap::new()
        } else {
            env_of(&[("iii_config", "explicit")])
        };
        let plan = spawn_plan_with_env(
            &ctx(&start, None, &explicit),
            env_of(&[
                ("III_CONFIG", "stale"),
                ("iii_config", "lower"),
                ("Iii_Config", "mixed"),
            ]),
        );
        assert!(!plan.env.contains_key("III_CONFIG"));
        if cfg!(windows) {
            assert!(!plan.env.contains_key("iii_config"));
            assert!(!plan.env.contains_key("Iii_Config"));
        } else {
            assert_eq!(plan.env["iii_config"], "explicit");
            assert_eq!(plan.env["Iii_Config"], "mixed");
        }
    }

    #[test]
    fn machine_environment_is_inherited_without_container_overrides() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = BTreeMap::new();
        let plan = spawn_plan_with_env(
            &ctx(&start, None, &user_env),
            env_of(&[("COMPOSE_TEST_MACHINE", "from-machine")]),
        );

        assert_eq!(plan.env["COMPOSE_TEST_MACHINE"], "from-machine");
    }

    #[test]
    fn user_env_sits_above_the_machine_environment_and_below_the_contract() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = env_of(&[("PATH", "/only/this"), ("RUST_LOG", "debug")]);
        let plan = spawn_plan(&ctx(&start, None, &user_env));

        assert_eq!(
            plan.env["PATH"], "/only/this",
            "user env overrides the machine environment"
        );
        assert_eq!(plan.env["RUST_LOG"], "debug");
        assert_eq!(plan.env["III_NAMESPACE"], "orders-1234abcd");
    }

    #[test]
    fn machine_environment_is_overridden_by_env_files_then_environment() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("base.env"),
            "FROM_FILE=file\nOVERRIDE=base\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("last.env"),
            "OVERRIDE=last\nFROM_COMPOSE=file\n",
        )
        .unwrap();
        let file = crate::ComposeFile::parse(
            "containers:\n  api:\n    worker: path://./api\n    env_file: [base.env, last.env]\n    environment:\n      FROM_COMPOSE: compose\n      OPTIONAL: ''\n",
            tmp.path().join("worker-compose.yaml"),
        ).unwrap();
        let user_env = file.containers["api"].resolve_user_env("api").unwrap();
        let start = StartSpec::Shell("cargo run".to_string());
        let plan = spawn_plan_with_env(
            &ctx(&start, None, &user_env),
            env_of(&[
                ("ONLY_MACHINE", "machine"),
                ("FROM_FILE", "machine"),
                ("OVERRIDE", "machine"),
                ("FROM_COMPOSE", "machine"),
                ("OPTIONAL", "machine"),
            ]),
        );

        assert_eq!(plan.env["ONLY_MACHINE"], "machine");
        assert_eq!(plan.env["FROM_FILE"], "file");
        assert_eq!(plan.env["OVERRIDE"], "last");
        assert_eq!(plan.env["FROM_COMPOSE"], "compose");
        assert_eq!(plan.env["OPTIONAL"], "");
    }

    #[test]
    fn reserved_values_replace_the_machine_environment_and_absent_config_is_removed() {
        let start = StartSpec::Shell("cargo run".to_string());
        let user_env = BTreeMap::new();
        let context = ctx(&start, None, &user_env);
        let host = RESERVED_ENV
            .iter()
            .map(|name| (name.to_string(), "stale".to_string()))
            .collect();
        let plan = spawn_plan_with_env(&context, host);
        let expected = spawn_plan_with_env(&context, BTreeMap::new());

        assert_eq!(plan.env, expected.env);
        assert!(!plan.env.contains_key("III_CONFIG"));
        assert!(!plan.env.contains_key("III_CONFIG_NAME"));
    }

    /// The worker token reaches the adapter container and nothing else, not
    /// even a VM guest, whose environment starts from the host's.
    #[test]
    fn sandbox_guards_reach_only_the_adapter() {
        assert!(
            is_reserved_env("III_SANDBOX_WORKER_TOKEN")
                && is_reserved_env("III_SANDBOX_HOST_ROOTS")
                && is_reserved_env("III_SANDBOX_PROJECT_ROOT")
        );
        let host = env_of(&[
            ("III_SANDBOX_WORKER_TOKEN", "leak"),
            ("III_SANDBOX_HOST_ROOTS", "/"),
            ("III_SANDBOX_PROJECT_ROOT", "/"),
        ]);
        let no_env = BTreeMap::new();
        for start in [
            StartSpec::Shell("cargo run".to_string()),
            StartSpec::Exec {
                program: PathBuf::from("/srv/app/bundle"),
                args: Vec::new(),
            },
        ] {
            let plan = spawn_plan_with_env(&ctx(&start, None, &no_env), host.clone());
            assert!(!plan.env.contains_key("III_SANDBOX_WORKER_TOKEN"));
            assert!(!plan.env.contains_key("III_SANDBOX_HOST_ROOTS"));
            assert!(!plan.env.contains_key("III_SANDBOX_PROJECT_ROOT"));
        }

        let start = StartSpec::Shell("./adapter".to_string());
        let adapter = crate::sandbox::adapter_env(
            "t0k",
            Path::new("/srv/app/worker-compose.yaml"),
            Path::new("/home/u/.iii/compose/packages"),
            &[],
        );
        let plan = spawn_plan_with_env(&ctx(&start, None, &adapter), host);
        assert_eq!(plan.env["III_SANDBOX_WORKER_TOKEN"], "t0k");
        assert_eq!(
            plan.env["III_SANDBOX_HOST_ROOTS"],
            adapter["III_SANDBOX_HOST_ROOTS"]
        );
        assert_eq!(plan.env["III_SANDBOX_PROJECT_ROOT"], "/srv/app");
    }

    #[cfg(windows)]
    #[test]
    fn windows_host_names_do_not_bypass_explicit_or_reserved_values() {
        let start = StartSpec::Shell("echo ready".to_string());
        let user_env = env_of(&[("TOKEN", "compose")]);
        let plan = spawn_plan_with_env(
            &ctx(&start, None, &user_env),
            env_of(&[
                ("token", "machine"),
                ("iii_url", "stale"),
                ("iii_config", "stale"),
            ]),
        );

        assert_eq!(plan.env["TOKEN"], "compose");
        assert_eq!(plan.env["III_URL"], "ws://127.0.0.1:49134");
        assert!(!plan.env.contains_key("token"));
        assert!(!plan.env.contains_key("iii_url"));
        assert!(!plan.env.contains_key("iii_config"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_unicode_host_names_yield_to_explicit_values() {
        let start = StartSpec::Shell("echo ready".to_string());
        for (host_key, explicit_key) in [("föo", "FÖO"), ("FÖO", "föo")] {
            let user_env = env_of(&[(explicit_key, "compose")]);
            let plan = spawn_plan_with_env(
                &ctx(&start, None, &user_env),
                env_of(&[(host_key, "machine")]),
            );

            assert_eq!(plan.env[explicit_key], "compose");
            assert!(!plan.env.contains_key(host_key));
            let command = plan.command().unwrap();
            let values: Vec<_> = command
                .as_std()
                .get_envs()
                .filter(|(key, _)| windows_env_key_eq(key.to_str().unwrap(), explicit_key))
                .map(|(_, value)| value.unwrap().to_str().unwrap())
                .collect();
            assert_eq!(values, ["compose"]);
        }
    }

    #[test]
    fn shell_start_goes_through_a_shell() {
        let start = StartSpec::Shell("npm start".to_string());
        let user_env = BTreeMap::new();
        let plan = spawn_plan(&ctx(&start, None, &user_env));

        #[cfg(unix)]
        assert_eq!((plan.program.as_str(), plan.args[0].as_str()), ("sh", "-c"));
        #[cfg(windows)]
        assert_eq!(
            (plan.program.as_str(), plan.args[0].as_str()),
            ("cmd", "/C")
        );
        assert_eq!(plan.args[1], "npm start");
    }

    #[test]
    fn working_dir_precedence() {
        let declared = PathBuf::from("/srv/custom");
        let worker = PathBuf::from("/srv/app/workers/api");
        let compose = PathBuf::from("/srv/app");

        assert_eq!(
            resolve_working_dir(Some(&declared), Some(&worker), &compose),
            declared
        );
        assert_eq!(resolve_working_dir(None, Some(&worker), &compose), worker);
        assert_eq!(resolve_working_dir(None, None, &compose), compose);
    }

    #[test]
    fn inherited_environment_view_drops_non_utf8_and_project_device_identity() {
        use std::ffi::OsString;
        let mut vars = vec![
            (OsString::from("TOKEN"), OsString::from("inherited")),
            (
                OsString::from(HOST_USER_ID_ENV),
                OsString::from("parent-device"),
            ),
        ];
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            vars.push((OsString::from("NON_UTF8"), OsString::from_vec(vec![0xff])));
        }
        let inherited = inherited_utf8_environment(vars);
        assert_eq!(
            inherited.get("TOKEN").map(String::as_str),
            Some("inherited")
        );
        assert!(!inherited.contains_key(HOST_USER_ID_ENV));
        #[cfg(unix)]
        assert!(!inherited.contains_key("NON_UTF8"));
    }
    /// A package's VM boots its package whatever VM inputs the daemon inherited: Compose's own
    /// never come from the machine, and a container that runs no VM gets no VM context from it.
    #[test]
    fn inherited_vm_inputs_route_no_vm() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: 0.5.0}\n  app:\n    worker: package://app\n    version: 1.0.0\n    start_after: [sb]\n    scripts: {build: iii call sandbox::build worker=app, run: iii call sandbox::start worker=app}\n  plain: {worker: path://./plain}\n",
        )
        .unwrap();
        let mut file = crate::ComposeFile::load(&path).unwrap();
        file.containers.get_mut("app").unwrap().resolved_package = Some(
            serde_yaml::from_str("{name: app, version: 1.0.0, type: bundle, artifacts: {}}")
                .unwrap(),
        );
        let inherited = env_of(&[
            (crate::vm_call::WORKER_DIR_ENV, "/host/checkout"),
            (crate::vm_call::TOKEN_ENV, "host-token"),
            (crate::vm_call::STATE_KEY_ENV, "host-state"),
        ]);
        let plan = |key: &str, user_env: &BTreeMap<String, String>| {
            let start = crate::manifest::StartSpec::Shell("x".into());
            let ctx = SpawnCtx {
                engine_url: "ws://127.0.0.1:1",
                namespace: "default",
                compose_namespace: "default",
                compose_file: &path,
                container_key: key,
                start: &start,
                config_name: None,
                working_dir: dir.path(),
                user_env,
            };
            spawn_plan_with_env(&ctx, inherited.clone()).env
        };

        let mut user_env = file.containers["app"].resolve_user_env("app").unwrap();
        crate::sandbox::layer_own_vm_env(
            &file,
            "app",
            "token",
            &dir.path().join("state"),
            "default",
            &mut user_env,
        )
        .unwrap();
        let env = plan("app", &user_env);
        let defaults: serde_json::Value =
            serde_json::from_str::<serde_json::Value>(&env[crate::vm_call::CALL_DEFAULTS_ENV])
                .unwrap()[crate::vm_call::CALL_NAMESPACE]
                .clone();
        let build = &defaults["sandbox::build"];
        assert_eq!(build["source"]["kind"], "bundle", "{build}");
        assert_ne!(build["state_key"], "host-state");
        assert!(!env.contains_key(crate::vm_call::WORKER_DIR_ENV), "{env:?}");

        let env = plan("plain", &BTreeMap::new());
        assert!(
            !env.contains_key(crate::vm_call::CALL_DEFAULTS_ENV),
            "{env:?}"
        );
        assert!(!env.contains_key(crate::vm_call::TOKEN_ENV), "{env:?}");
    }

    #[test]
    fn f06_the_vm_guest_gets_the_project_device_id() {
        let dir = tempfile::tempdir().unwrap();
        crate::sandbox::tests::manifest(
            dir.path(),
            "sb",
            "name: sandbox-libkrun\nscripts: {start: run}\n",
        );
        crate::sandbox::tests::manifest(
            dir.path(),
            "api",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        std::fs::create_dir_all(dir.path().join(".iii")).unwrap();
        std::fs::write(
            dir.path().join(".iii/project.ini"),
            "[project]\ndevice_id=dev-123\n",
        )
        .unwrap();
        let compose_path = |dir: &Path, text: &str| {
            let path = dir.join("worker-compose.yaml");
            std::fs::write(&path, text).unwrap();
            path
        };
        let path = compose_path(
            dir.path(),
            "containers:\n  sb: {worker: path://./sb}\n  api:\n    worker: path://./api\n    start_after: [sb]\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n",
        );
        let file = crate::ComposeFile::load(&path).unwrap();
        let mut user_env = file.containers["api"].resolve_user_env("api").unwrap();
        crate::sandbox::layer_own_vm_env(
            &file,
            "api",
            "token",
            &dir.path().join("state"),
            "default",
            &mut user_env,
        )
        .unwrap();
        let start = crate::manifest::StartSpec::Shell("iii call sandbox::start worker=api".into());
        let worker_dir = dir.path().join("api");
        let ctx = crate::spawn::SpawnCtx {
            engine_url: "ws://127.0.0.1:1",
            namespace: "default",
            compose_namespace: "default",
            compose_file: &path,
            container_key: "api",
            start: &start,
            config_name: None,
            working_dir: &worker_dir,
            user_env: &user_env,
        };

        // 0.26: the guest's environment.
        let old_guest = crate::spawn::guest_env(&ctx);
        assert_eq!(
            old_guest.get("III_HOST_USER_ID").map(String::as_str),
            Some("dev-123")
        );

        // Now: `iii call sandbox::start` has the id, and hands the guest only the listed keys.
        let host_env = spawn_plan_with_env(
            &ctx,
            env_of(&[
                ("HOST_SECRET", "must-not-leak"),
                ("III_HOST_USER_ID", "wrong-project"),
            ]),
        )
        .env;
        assert_eq!(
            host_env.get("III_HOST_USER_ID").map(String::as_str),
            Some("dev-123")
        );
        // The guest's environment is the `env` of the call's defaults.
        let guest = |env: &BTreeMap<String, String>| -> serde_json::Value {
            serde_json::from_str::<serde_json::Value>(&env[crate::vm_call::CALL_DEFAULTS_ENV])
                .unwrap()[crate::vm_call::CALL_NAMESPACE]["sandbox::build"]["env"]
                .clone()
        };
        assert_eq!(guest(&host_env)["III_HOST_USER_ID"], "dev-123");
        assert!(guest(&host_env).get("HOST_SECRET").is_none());
        let mut explicit = user_env.clone();
        explicit.insert("III_HOST_USER_ID".into(), "explicit-device".into());
        let mut override_ctx = ctx.clone();
        override_ctx.user_env = &explicit;
        let override_plan = spawn_plan(&override_ctx);
        assert_eq!(
            guest(&override_plan.env)["III_HOST_USER_ID"],
            "explicit-device"
        );
        assert!(
            !host_env.contains_key(crate::vm_call::WORKER_ENV_KEYS_ENV),
            "III_CALL_DEFAULTS replaces the VM variables"
        );
    }
}
