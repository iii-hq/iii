// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Structured compose errors.
//!
//! Every variant carries a stable machine code (`code()`), because compose
//! operations are also reachable remotely as `compose::*` and the operator
//! tooling matches on the code, not on the message text.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum ComposeError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("cannot restore {path} after its lock update failed ({lock_error}): {rollback_error}")]
    MutationRollbackFailed {
        path: PathBuf,
        lock_error: String,
        rollback_error: String,
    },

    #[error("{path} is not valid compose YAML: {message}")]
    Yaml { path: PathBuf, message: String },

    #[error("{path} is not a valid worker compose lock: {message}")]
    InvalidLock { path: PathBuf, message: String },

    #[error("{path} does not exist. Run `iii compose build` or `compose::up` once to create it")]
    FrozenLockMissing { path: PathBuf },

    #[error("{path} does not match its compose file: {message}")]
    FrozenLockOutOfDate { path: PathBuf, message: String },

    #[error("containers must declare at least one worker")]
    EmptyContainers,

    #[error(
        "engine worker '{worker}' is not configurable inside worker-compose.yaml. Move project \
         workers under containers; engine.workers accepts configuration, iii-worker-manager, \
         iii-http-functions, iii-stream and iii-calls-record. Sandboxes are configured under \
         engine.sandbox"
    )]
    UnsupportedEngineWorker { worker: String },

    /// The pre-0.26 `engine.workers.iii-sandbox` block. `replacement` is the
    /// `containers:` entry that carries its settings to `sandbox-libkrun`.
    #[error(
        "engine.workers.iii-sandbox was removed in iii 0.26: sandboxes now run in the \
         sandbox-libkrun worker, which Compose installs for you. Replace the block with \
         `engine.sandbox.adapter: sandbox-libkrun` (optional, the default) and move \
         image_allowlist/custom_images/default_* to `containers.sandbox-libkrun.config_override`. \
         Guide: https://iii.dev/docs/upgrading/sandbox-worker\n\n{replacement}"
    )]
    SandboxConfigMoved { replacement: String },

    #[error(
        "engine worker '{worker}' is injected automatically and must not be declared under \
         engine.workers"
    )]
    EngineWorkerIsInjected { worker: String },

    #[error("engine.workers.{worker} must be a YAML mapping. Use {{}} to keep the worker defaults")]
    InvalidEngineWorkerConfig { worker: String },

    #[error("engine.observers must be a YAML mapping of observer settings")]
    InvalidEngineObservers,

    #[error("engine.url must not be blank when it is set")]
    InvalidManagedEngineUrl,

    #[error("--file requires --up")]
    FileRequiresUp,

    #[error("--frozen requires --up")]
    FrozenRequiresUp,

    #[error("--take-over requires --up")]
    TakeOverRequiresUp,

    #[error("--leave-running requires --take-over")]
    LeaveRunningRequiresTakeOver,

    #[error(
        "--take-over needs an engine neither copy runs: this compose file starts its own \
         (`engine:`), so pass --engine <URL> or set III_URL to the one the running copy uses"
    )]
    TakeOverNeedsEngine,

    #[error(
        "lost the engine before anything was taken over: what was started for it is stopped, and \
         the running copy keeps the project"
    )]
    TakeOverEngineLost,

    #[error(
        "{containers} already run in namespace '{namespace}', but no compose daemon of namespace \
         '{daemon_namespace}' was running to take over{others}: nothing was taken over. `-n` \
         names a daemon's namespace and its project's together, so a take-over needs the running \
         daemon to answer in '{namespace}': stop the running copy, then start this one"
    )]
    TakeOverNoDaemon {
        containers: String,
        namespace: String,
        daemon_namespace: String,
        others: String,
    },

    #[error(
        "function '{function}' is served by worker '{from}' in the running copy and by '{to}' in \
         this one, and a take-over moves a worker's functions with its name only: nothing was \
         taken over. Stop the running copy, then start this one"
    )]
    FunctionChangesWorker {
        function: String,
        from: String,
        to: String,
    },

    #[error(
        "nothing was taken over: the running copy did not say what it runs (compose::list), so \
         there is no telling which functions change worker: {message}"
    )]
    TakeOverUnchecked { message: String },

    #[error(
        "container '{container}': the engine does not let this copy replace the worker that \
         runs: {message}. Give both copies the same credentials, or stop the running copy and \
         start this one without --take-over"
    )]
    TakeOverForbidden { container: String, message: String },

    /// iii fx: with a replacement that fails, or with `--leave-running`, the running worker would
    /// go on with its own.
    #[error(
        "container '{container}': the worker that runs has other fx.allowed_effects or another trust than \
         this file gives it. Make the change in the running copy first, or stop that copy and \
         start this one without --take-over"
    )]
    TakeOverFxChanged { container: String },

    #[error(
        "the take-over is incomplete: {containers} did not move to this copy, so check them \
         before you stop the other one"
    )]
    TakeOverIncomplete { containers: String },

    #[error("`iii compose build` cannot be combined with daemon options")]
    BuildConflictsWithServeOptions,

    #[error(
        "{path} declares engine:, but this Compose daemon is connected to an external engine. \
         Start the file in a separate `iii compose --up` invocation, without --engine and with \
         III_URL unset"
    )]
    EngineSectionRequiresManagedStart { path: PathBuf },

    #[error(
        "the engine section in {path} changed. Restart this Compose invocation to apply the new \
         managed-engine configuration"
    )]
    EngineRestartRequired { path: PathBuf },

    #[error(
        "{path}: {change}. compose::up applies an edit worker by worker, and this change is the \
         whole project's: nothing was stopped. To apply it, restart the whole project with \
         `iii call compose::restart file={}`",
        shell_arg(path)
    )]
    ProjectRestartRequired { path: PathBuf, change: String },

    #[error(
        "{path} declares engine:, but this daemon's engine belongs to {owner}. To act on that \
         project, pass file={owner}. To run {path} as well, start it in its own Compose \
         invocation, or remove its engine: section so it joins this daemon"
    )]
    EngineAlreadyOwned { owner: PathBuf, path: PathBuf },

    #[error("container '{container}' depends on '{dependency}', which is not declared")]
    UnknownDependency {
        container: String,
        dependency: String,
    },

    #[error("container '{container}' depends on itself")]
    SelfDependency { container: String },

    #[error(
        "compose::stop stops every project this daemon holds and exits; it takes no container. \
         '{container}' was ignored by earlier versions and the whole project went down with the \
         engine. Use compose::down container={container} to stop one container, or \
         compose::stop with no target to stop the daemon."
    )]
    StopTakesNoContainer { container: String },

    #[error("dependency cycle: {path}{}", crate::dag::describe_cycle_edges(edges))]
    #[non_exhaustive]
    DependencyCycle {
        /// What the message names: the cycle, or the containers left
        /// unordered when no single cycle is known.
        path: String,
        /// The cycle, closed (`[a, b, a]`); empty when `path` is not one.
        cycle: Vec<String>,
        /// Where each edge of `cycle` came from, when every one is known: a
        /// cycle an edit created by merging registry dependencies.
        edges: Vec<crate::dag::CycleEdge>,
    },

    #[error(
        "container '{container}': unsupported worker source. 'worker' must be path://<dir> or \
         package://<name>"
    )]
    UnsupportedWorkerSource { container: String },

    /// A container key is also a directory name, under `.iii/build/` and `.iii/workers/` (spec
    /// 3.2).
    #[error(
        "container key '{container}' cannot name its directories under .iii/build/ and \
         .iii/workers/: {reason}. Use a plain name such as 'api'"
    )]
    InvalidContainerKey {
        container: String,
        reason: &'static str,
    },

    /// Two container keys differ only by letter case: on a case-insensitive volume they name the
    /// same directories under `.iii/build/` and `.iii/workers/` (spec 3.2).
    #[error(
        "container keys '{first}' and '{second}' differ only by letter case, so on a \
         case-insensitive file system they would share their directories under .iii/build/ and \
         .iii/workers/. Rename one of them"
    )]
    ContainerKeysDifferOnlyByCase { first: String, second: String },

    /// `--frozen` never edits the file, and these containers 0.26 ran in a VM still need the
    /// explicit VM mode written (spec 7.3).
    #[error(
        "{containers}: 0.26 ran these in a VM, and the file does not say so yet (scripts.build and \
         scripts.run: iii call sandbox::...). --frozen does not edit the file: run `iii compose --up` once \
         without --frozen to rewrite them"
    )]
    VmScriptsMissing { containers: String },

    /// A container that runs in a VM (0.26 ran it in one, or it sets `runtime.base_image`) reached
    /// a start the file does not place anywhere yet: it was read without the rewrite every `up`
    /// makes (spec 7.3).
    #[error(
        "container '{container}' runs in a VM (0.26 ran it in one, or it sets \
         runtime.base_image), and the file does not say so yet (scripts.build and scripts.run: \
         iii call sandbox::...). Run `iii compose --up`, or iii call compose::up, which rewrites it"
    )]
    VmScriptsNotWritten { container: String },

    /// The adapter lacks `worker.build` (spec 7.2) and Compose may not update it.
    #[error(
        "container '{container}' runs the sandbox adapter at {version}, outside {range}, which the \
         explicit VM mode needs. Run: iii call compose::update worker={container}@latest, or edit \
         its version"
    )]
    SandboxAdapterTooOld {
        container: String,
        version: String,
        range: String,
    },

    /// iii fx: the `interface.json` of a `path://` worker is older than its source, or the
    /// compare cannot run, and its `fx.stale` is `refuse`.
    #[error(
        "container '{container}' does not start: {reason}. Its fx.stale is refuse: run `{command}` \
         to write the file again, or set fx.stale to warn"
    )]
    InterfaceStale {
        container: String,
        reason: String,
        /// The `iii call fx::check` that writes the file again.
        command: String,
    },

    #[error(
        "container '{container}': runtime.base_image is not an image reference, such as \
         docker.io/library/alpine:3.20"
    )]
    InvalidBaseImage { container: String },

    /// `runtime.base_image` is the image of the container's VM (spec 4.2).
    #[error(
        "container '{container}': runtime.base_image is the image of its VM, but scripts.{script} \
         keeps it on the host. Set scripts.build: iii call sandbox::build worker={container} and \
         scripts.run: iii call sandbox::start worker={container}, or remove runtime.base_image"
    )]
    BaseImageWithoutVm {
        container: String,
        script: &'static str,
    },

    /// A binary package names no image, so its container says which one its VM runs (spec 4.2).
    #[error(
        "container '{container}': scripts.run is iii call sandbox::start, but binary package '{package}' \
         names no image for its VM. Set runtime.base_image, such as docker.io/library/alpine:3.20"
    )]
    SandboxBinaryWithoutBaseImage { container: String, package: String },

    /// iii fx: `fx.sealed` on a container that does not run in a VM.
    #[error(
        "container '{container}': fx.sealed runs a worker only in a sandbox: set scripts.build to \
         `iii call sandbox::build worker={container}` and scripts.run to \
         `iii call sandbox::start worker={container}`, or remove fx.sealed"
    )]
    FxSealedNeedsVm { container: String },

    /// iii fx: `fx.sealed` on the sandbox adapter container.
    #[error(
        "container '{container}' is the sandbox adapter, which runs on the host: remove its \
         fx.sealed"
    )]
    FxSealedAdapter { container: String },

    /// iii fx: a sealed container sets an `III_*` variable, which Compose and the adapter set
    /// for the guest and the seal drops from `environment`.
    #[error(
        "container '{container}': {name} is reserved for a sealed worker (Compose and the \
         adapter set every III_* variable of the guest): remove it from environment"
    )]
    FxSealedReservedEnv { container: String, name: String },

    /// iii fx: a sealed start does not go on, or a sealed run ended. `code` is an `FX_SEAL_*`
    /// code of Compose or of the engine; `reason` holds no value of the seal, but the host and
    /// port of each destination of an `FX_SEAL_OPERATOR_PLANE` refusal.
    #[error("container '{container}': sealed start: {code}: {reason}")]
    SealRefused {
        container: String,
        code: &'static str,
        reason: String,
    },

    #[error(
        "container '{container}': scripts.run is iii call sandbox::start, but it is neither a bundle \
         package, a binary package, nor a path:// worker whose iii.worker.yaml sets runtime.base_image"
    )]
    SandboxRunNotAVmWorker { container: String },

    #[error(
        "container '{container}': --no-vm runs the command of scripts.run on this host, and can't \
         read it: {reason}. Write iii call sandbox::start worker={container}, with \
         'command=<command>' for a command of its own"
    )]
    NoVmRunUnreadable { container: String, reason: String },

    #[error(
        "container '{container}': scripts.build is iii call sandbox::build, which only builds \
         for scripts.run: iii call sandbox::start"
    )]
    SandboxBuildWithoutRun { container: String },

    #[error(
        "container '{container}': scripts.run is iii call sandbox::start, which boots what \
         iii call sandbox::build built, but scripts.build is something else. Set scripts.build: iii call \
         sandbox::build worker={container}, or run the worker on the host with a scripts.run of its \
         own"
    )]
    SandboxRunWithoutBuild { container: String },

    #[error(
        "container '{container}': iii call sandbox::start and iii call sandbox::build need Linux or \
         macOS"
    )]
    SandboxUnsupportedPlatform { container: String },

    /// `worker=` on an `iii call sandbox::*` line names the VM it builds or boots: its own
    /// container's (tech-specs/2026-11-19-iii-call-sandbox, section 2).
    #[error(
        "container '{container}': scripts.{script} builds or boots the VM of worker '{worker}'. \
         Set worker={container}, the container's own key"
    )]
    SandboxWorkerMismatch {
        container: String,
        script: &'static str,
        worker: String,
    },

    /// The rebuild an add or update ran for a container's new package failed (spec 5.3): the
    /// file and the lock already name the new version, and the container runs its old build.
    /// `code` and `message` are the build's own; `retry` says how to finish.
    #[error(
        "container '{container}': scripts.build failed for its new package: {code}: {message}. {retry}"
    )]
    PackageRebuildFailed {
        container: String,
        code: String,
        message: String,
        retry: String,
    },

    /// A first build or a package rebuild failed: `code` and `message` are the build's own
    /// (spec 4.1).
    #[error("container '{container}': scripts.build failed: {code}: {message}")]
    BuildFailed {
        container: String,
        code: String,
        message: String,
    },

    #[error("container '{container}': 'pre_run_timeout' requires 'pre_run'")]
    PreRunTimeoutWithoutPreRun { container: String },

    #[error("container '{container}': {field} is not a duration. Use 30s, 500ms or 2m")]
    InvalidDuration {
        container: String,
        field: &'static str,
    },

    #[error("container '{container}': package workers require an explicit 'version'")]
    MissingVersionForPackage { container: String },

    #[error(
        "container '{container}': no start command. Add 'run:' to the compose entry or \
         'scripts.start' to {manifest}"
    )]
    MissingStartCommand {
        container: String,
        manifest: PathBuf,
    },

    #[error("{path} is not a valid iii.worker.yaml: {message}")]
    InvalidManifest { path: PathBuf, message: String },

    #[error("container '{container}': {message}")]
    IncompatibleEngine { container: String, message: String },

    #[error("container '{container}': worker directory {path} does not exist")]
    MissingWorkerDirectory { container: String, path: PathBuf },

    #[error("container '{container}': env_file {path} does not exist")]
    MissingEnvFile { container: String, path: PathBuf },

    #[error("container '{container}': cannot reach the registry at {registry}: {message}")]
    RegistryUnreachable {
        container: String,
        registry: String,
        message: String,
    },

    /// The registry refused the token sent with a request (`401`): invalid, expired or revoked.
    /// `message` names the registry, the token by its prefix and where it came from, says what
    /// the refusal stops, and how to replace the token.
    #[error("container '{container}': {message}")]
    RegistryAuthFailed {
        container: String,
        registry: String,
        /// The registry's code: `invalid_token`, `token_expired` or `token_revoked`, or
        /// `unauthorized` when it named none.
        code: String,
        message: String,
    },

    /// `III_REGISTRY_TOKEN` or `~/.iii/credentials.toml` cannot be used. The message says where
    /// and what is wrong (for the file, its path, line and column), that it stops every request
    /// to the registry, whether the variable gets around it, and the commands that fix it. It
    /// never quotes a token or the file's content.
    #[error("container '{container}': {message}")]
    RegistryCredentialsInvalid { container: String, message: String },

    #[error("container '{container}': no version of '{name}' satisfies '{range}'. {message}")]
    PackageNotResolved {
        container: String,
        name: String,
        range: String,
        message: String,
    },

    /// The registry's own answer that no build of the version asked for runs on the engine it
    /// was asked for (`409 incompatible_engine`): reported as [`Self::PackageNotResolved`] is,
    /// and told apart from every other refusal by the engine update.
    #[error("container '{container}': no version of '{name}' satisfies '{range}'. {message}")]
    PackageEngineIncompatible {
        container: String,
        name: String,
        range: String,
        message: String,
    },

    /// The registry answered with a name or version compose will not put in a
    /// path. Everything installed lands in a directory built from these, so a
    /// value carrying a separator or `..` writes outside the cache.
    #[error(
        "container '{container}': the registry at {registry} answered with an unusable {field} \
         '{value}'. A package {field} may hold only letters, digits, '.', '_' and '-', or be a \
         scoped name '@<scope>/<name>'"
    )]
    RegistryNameRefused {
        container: String,
        registry: String,
        field: String,
        value: String,
    },

    #[error(
        "container '{container}': '{name}' is a {kind} worker. compose can install binary and \
         bundle workers; engine workers are built into the engine and image workers need the OCI \
         runtime"
    )]
    UnsupportedPackageKind {
        container: String,
        name: String,
        kind: String,
    },

    #[error(
        "container '{container}': '{name}' is supplied by the engine and must not be declared \
         under containers. {guidance}"
    )]
    EngineWorkerIsBuiltin {
        container: String,
        name: String,
        guidance: String,
    },

    /// `compose::add` would turn a declaration into a different kind of thing.
    /// A registry package and a local directory are not two versions of one
    /// worker, and replacing one with the other loses whatever the operator
    /// wrote.
    #[error(
        "container '{container}' is already declared as a {from} worker, and '{name}' resolves to \
         a {to} one. Remove the entry first, or add the new worker under another name"
    )]
    WorkerSourceChanged {
        container: String,
        name: String,
        from: String,
        to: String,
    },

    /// `iii compose --up` could not bring its project up. The container that
    /// failed has already reported itself; this is the command saying so with
    /// an exit code.
    #[error("{path} did not start")]
    ProjectDidNotStart { path: std::path::PathBuf },

    /// `${VAR}` in a compose file, with nothing to put there.
    #[error(
        "{path}: ${{{name}}} is not set in this environment. Export it, or write \
         ${{{name}:-<default>}} to give it one"
    )]
    UndefinedVariable {
        path: std::path::PathBuf,
        name: String,
    },

    #[error("{path}: '{reference}' opens a ${{...}} reference that is never closed")]
    UnterminatedReference {
        path: std::path::PathBuf,
        reference: String,
    },

    #[error(
        "{path}: '${{{name}}}' is not a variable name. A name holds letters, digits and \
         '_', and does not start with a digit. To write it through untouched, double the \
         sign: $${{{name}}}"
    )]
    InvalidReference {
        path: std::path::PathBuf,
        name: String,
    },

    /// `compose::update` was given a container it cannot move.
    #[error(
        "container '{container}' is a {kind} worker, and only a registry package carries a \
         version to update. Edit the file, or use compose::add to declare a package under \
         another name"
    )]
    NotAPackageContainer { container: String, kind: String },

    /// `worker=` did not name anything installable.
    #[error("cannot read worker '{spec}': {reason}")]
    InvalidWorkerSpec { spec: String, reason: String },

    /// A bundle on a platform with no VM to put it in.
    ///
    /// Separate from [`Self::UnsupportedPackageKind`] because the answer is
    /// about the machine, not the worker: the same compose file works on linux
    /// and macOS, and saying "compose cannot install bundle workers" would send
    /// an operator looking for a fault in their project.
    #[error(
        "container '{container}': '{name}' is a bundle worker, and bundles run in a VM, which \
         windows has no support for. Run compose under WSL, where the VM has KVM to run on, or \
         ask the worker's publisher for a binary build"
    )]
    BundleNeedsAVm { container: String, name: String },

    #[error(
        "container '{container}': {name} {version} has no build for {target}. It ships: \
         {available}"
    )]
    UnsupportedPlatform {
        container: String,
        name: String,
        version: String,
        target: String,
        available: String,
    },

    #[error(
        "{needed_by} needs the sandbox adapter '{adapter}', and --frozen does not edit the file. \
         Run up once without --frozen, or: iii call compose::add worker=iii-sandbox"
    )]
    SandboxAdapterNotDeclared { adapter: String, needed_by: String },

    #[error(
        "container '{container}' is the sandbox adapter '{expected}', but adapter::info names \
         '{found}'. Set engine.sandbox.adapter to '{found}' or install '{expected}'"
    )]
    SandboxAdapterMismatch {
        container: String,
        expected: String,
        found: String,
    },

    #[error("container '{container}': its package has not been installed yet")]
    PackageNotInstalled { container: String },

    #[error("container '{container}': could not download {url}: {message}")]
    PackageDownloadFailed {
        container: String,
        url: String,
        message: String,
    },

    /// The bytes are not what the registry promised. Not a retry: a different
    /// artefact than the one that was resolved.
    #[error(
        "container '{container}': {url} does not match its digest. Expected {expected}, got \
         {actual}"
    )]
    PackageDigestMismatch {
        container: String,
        url: String,
        expected: String,
        actual: String,
    },

    #[error("container '{container}': the archive for '{name}' held no executable ({path})")]
    PackageArtifactEmpty {
        container: String,
        name: String,
        path: PathBuf,
    },

    #[error(
        "container '{container}': '{name}' is reserved for the daemon and cannot be set by \
         environment or env_file"
    )]
    ReservedEnvOverride { container: String, name: String },

    #[error(
        "container '{container}': '{name}' is retired and cannot be set by environment or env_file; use config_override and III_CONFIG_NAME with the configuration service instead"
    )]
    RetiredConfigEnv { container: String, name: String },

    #[error(
        "generated configuration id '{name}' must match [a-z0-9_-]{{1,64}}; set an explicit config_name instead of relying on sanitization or truncation"
    )]
    InvalidConfigName { name: String },

    #[error(
        "containers '{first}' and '{second}' resolve to configuration '{name}'; choose distinct config_name values (sharing requires both names to be explicit)"
    )]
    ConfigNameCollision {
        name: String,
        first: String,
        second: String,
    },

    #[error(
        "configuration migration from '{from_id}' to '{to_id}' failed: {message}; upgrade the configuration authority if configuration::migrate is unavailable; refusing to start with defaults"
    )]
    ConfigMigrationFailed {
        from_id: String,
        to_id: String,
        message: String,
    },

    #[error("configuration '{name}' could not be resolved: {message}")]
    ConfigFetchFailed { name: String, message: String },

    /// The resolved configuration could not be written back. Fatal for the
    /// same reason the fetch is: the container would boot on whatever was
    /// stored before, which is the silent downgrade this path exists to stop.
    #[error("configuration '{name}' could not be published: {message}")]
    ConfigPublishFailed { name: String, message: String },

    #[error("engine call {function} failed: {message}")]
    EngineCallFailed { function: String, message: String },

    #[error("managed engine could not start: {message}")]
    EngineSpawnFailed { message: String },

    #[error("managed engine cannot listen at {listener}: {source}")]
    ManagedEngineListenerUnavailable {
        listener: String,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "engine.url uses port {url_port}, but iii-worker-manager listens on port {listener_port}"
    )]
    ManagedEngineEndpointMismatch { url_port: u16, listener_port: u16 },

    #[error(
        "managed engine exited with {code}{}",
        match .tail {
            Some(tail) => format!(". It last said:\n{tail}"),
            None => String::new(),
        }
    )]
    EngineExited { code: i32, tail: Option<String> },

    #[error(
        "managed engine at {engine_url} was not ready after {seconds}s{}",
        match .tail {
            Some(tail) => format!(". It last said:\n{tail}"),
            None => String::new(),
        }
    )]
    EngineReadinessTimeout {
        engine_url: String,
        seconds: u64,
        tail: Option<String>,
    },

    #[error(
        "container '{container}' registered in '{expected}', but its function '{function}' \
         landed in '{found_in}': the function registrations reached the engine before the \
         namespace did, so they were filed without it"
    )]
    FunctionsInWrongNamespace {
        container: String,
        function: String,
        found_in: String,
        expected: String,
    },

    #[error("container '{container}' was not ready after {seconds}s")]
    ReadinessTimeout { container: String, seconds: u64 },

    #[error(
        "the engine closed the replacement of container '{container}' before it took over: restart \
         it again"
    )]
    HandoverNotOpen { container: String },

    #[error(
        "container '{container}' never registered, but worker '{registered_as}' appeared in \
         '{namespace}' while it was starting: a worker that names itself ignores \
         III_WORKER_NAME, so the container has to carry that same name"
    )]
    WorkerNameMismatch {
        container: String,
        registered_as: String,
        namespace: String,
    },

    #[error(
        "container '{container}' connected to the engine but registered in namespace \
         '{found_in}' instead of '{expected}': it ignores III_NAMESPACE, so it was built \
         against an SDK that predates namespace routing"
    )]
    WorkerIgnoredNamespace {
        container: String,
        found_in: String,
        expected: String,
    },

    /// iii fx: the worker has `fx.allowed_effects` and registered, but the engine holds no effect sets for it:
    /// its SDK does not read `III_FX`. Compose stops it rather than let it run without them.
    #[error(
        "container '{container}': {code}: worker {container} has fx.allowed_effects [{}] but did not apply \
         them: its iii SDK is too old. Update the worker to an iii SDK with iii fx, or remove \
         fx.allowed_effects.",
        .allowed_effects.join(", "),
        code = crate::fx::trust::EFFECT_SETS_NOT_APPLIED
    )]
    FxAllowedEffectsNotApplied {
        container: String,
        /// The names of its `fx.allowed_effects`, in assignment order.
        allowed_effects: Vec<String>,
    },

    /// The child died on its way up. The exit code alone names nothing an
    /// operator can act on — a worker that refused its configuration and one
    /// that could not bind a port both exit non-zero — so what it printed
    /// comes with it.
    #[error(
        "container '{container}' exited with {code} before it registered{}",
        match .tail {
            Some(tail) => format!(". It last said:\n{tail}"),
            None => String::new(),
        }
    )]
    ChildExitedBeforeReady {
        container: String,
        code: i32,
        /// Last lines of the container's own log. Never env values: the log
        /// holds what the child chose to print, and compose adds nothing.
        tail: Option<String>,
    },

    #[error("container '{container}' could not start: {message}")]
    SpawnFailed { container: String, message: String },

    /// A container's hook refused to let it start. The hook's own code is
    /// carried through: "your pre_run exited 3" and "the process would not
    /// spawn" are different problems and must not share one code.
    #[error("container '{container}': {message}")]
    HookFailed {
        container: String,
        hook_code: &'static str,
        message: String,
    },

    #[error("no container named '{container}' in this project")]
    UnknownContainer { container: String },

    /// Something already answers to this container's name in this namespace.
    /// Starting anyway would hand readiness a stranger and leave our own
    /// process rejected by the engine's `(namespace, worker_name)` lease.
    #[error(
        "a worker named '{container}' is already registered in namespace '{namespace}'. \
         Another daemon owns this project, or a worker from an earlier run is still \
         connected. `iii call engine::workers::list` names it"
    )]
    ContainerNameTaken {
        container: String,
        namespace: String,
    },

    #[error("{path} is not valid daemon state: {message}")]
    InvalidState { path: PathBuf, message: String },

    #[error(
        "no project '{id}' here. Name the compose file on the first call: \
         iii call compose::up id={id} file=./worker-compose.yaml"
    )]
    UnknownProject { id: String },

    #[error("operation cancelled")]
    OperationCancelled { operation_id: String },

    /// An add or update cancelled after it rebuilt containers that still run their previous
    /// build: a retry restarts them (spec 5.3).
    #[error(
        "operation cancelled; rebuilt and not yet restarted: {}. Retry the {operation} to restart \
         them.",
        rebuilt.join(", ")
    )]
    RebuildCancelled {
        operation_id: String,
        operation: String,
        rebuilt: Vec<String>,
    },

    /// `compose::add` plans (graph expansion, artifact acquisition) against a
    /// snapshot of the file, unlocked, and only edits the file it planned
    /// against. A file that keeps changing underneath is not edited from a
    /// stale plan; the caller retries.
    #[error(
        "{path} changed {replans} times while compose::add was resolving its graph; nothing was          written. Retry the add."
    )]
    AddPlanStale { path: PathBuf, replans: u32 },

    /// `build` runs outside the daemon's mutation lock, so a file edited, or a
    /// lock the daemon committed, while it prepared is not overwritten from its
    /// stale snapshot; `path` names the one that changed. The check runs
    /// before the file and the lock are written and again before the packages
    /// are materialized, so the message claims nothing about what was written:
    /// each write is atomic, and the next build starts from what is on disk.
    /// The check and the write are not atomic across processes: a lock the
    /// daemon commits between them is still overwritten, and the late check,
    /// which compares with the lock this build wrote, then passes.
    #[error(
        "{} changed while build was preparing it, so the build stopped instead of working from \
         a stale plan. Run the build again.",
        .path.display()
    )]
    BuildPlanStale { path: PathBuf },

    /// A relative `file=` that missed. The path is resolved by the daemon, in
    /// the directory the daemon was started in — which is rarely the directory
    /// the caller is standing in, and never obvious from the caller's side.
    #[error(
        "no compose file at '{}', resolved from the daemon's directory {}. \
         Pass an absolute path, or start the daemon where the file is.",
        .path.display(), .cwd.display()
    )]
    RelativeFileMissing { path: PathBuf, cwd: PathBuf },

    /// The engine already has a compose daemon.
    ///
    /// Named rather than forwarded as a registration failure: an engine holds
    /// one daemon by design, and the operator's next move is to use the one
    /// already there rather than to debug a rejection.
    #[error(
        "another compose daemon already serves {engine_url}. \
         Use it (iii call compose::list) or stop it (iii call compose::stop).\n  \
         the engine said: {detail}"
    )]
    DaemonAlreadyServing { engine_url: String, detail: String },

    #[error(
        "another managed compose invocation already owns namespace '{namespace}' in this project. \
         Stop it, wait for it to finish, or choose a different --namespace"
    )]
    DaemonNamespaceTaken { namespace: String },

    /// The id is the daemon's namespace *and* its state directory, so it is
    /// checked at parse time: the alternative is a daemon that starts, answers
    /// nothing an operator can address, and fails at its first write.
    #[error("invalid namespace: {reason}")]
    InvalidNamespace { reason: &'static str },

    #[error("cannot locate a home directory for the daemon state")]
    StateDirUnavailable,

    /// A project-scoped call that named no file, from a daemon whose own
    /// directory holds none either. The file *is* the project, so there is
    /// nothing to fall back to.
    #[error(
        "no {expected} here, and the call named no file. Pass file=<PATH>, or start the daemon \
         in a project directory"
    )]
    NoComposeFileHere { expected: &'static str },

    /// A call named no file and reached a daemon serving several projects, none
    /// of them the `worker-compose.yaml` in its own directory. Which one it
    /// meant is a guess this daemon does not make.
    #[error(
        "the call named no file, and this daemon serves several projects: {loaded}. Pass \
         file=<PATH> to name one"
    )]
    ComposeFileAmbiguous { loaded: String },

    /// `compose::engine-update` on a daemon that cannot replace and restart its engine: the
    /// sentence says why, and what to do instead.
    #[error("{reason}")]
    EngineNotManaged { reason: String },

    #[error("iii {version} is already running")]
    EngineUpToDate { version: String },

    #[error("iii has no release {version}")]
    EngineVersionNotFound { version: String },

    /// The release could not be looked up, or has no build for this machine.
    #[error("{reason}")]
    EngineReleaseUnavailable { reason: String },

    #[error(
        "iii {version} can't be installed from here: it predates self-update, which came with \
         iii {minimum}. Update iii by hand"
    )]
    EngineVersionUnsupported { version: String, minimum: String },

    /// A project's mutation lock is held, so an engine update cannot take it: names what holds
    /// it when that is known.
    #[error("{}", mutation_in_progress(.path, .holder.as_ref()))]
    MutationInProgress {
        path: PathBuf,
        holder: Option<MutationHolder>,
    },

    /// `compose::status` waited for a current snapshot of the project, and a change or a
    /// supervised restart still held it: names what holds it, as far as that is known.
    #[error("{0}")]
    ProjectBusy(Box<BusyProject>),

    /// An engine update runs in this daemon: names its operation once it has one.
    #[error(
        "an engine update is running{}; try again once it finished",
        named_operation(.operation_id.as_deref())
    )]
    EngineUpdateRunning { operation_id: Option<String> },

    /// Another daemon, still running, is in the middle of this project's engine update.
    #[error(
        "iii process {pid} is updating this project's engine (operation {operation_id}); wait \
         for it to finish, or stop that process first"
    )]
    EngineUpdateInProgress { pid: u32, operation_id: String },

    /// An engine update that stopped before it restarted anything.
    #[error("{reason}")]
    EngineUpdateFailed { reason: String },

    /// Workers named for an engine update that it does not move: it never moves one back, nor
    /// one the target does not run or that it cannot tell about.
    #[error(
        "the engine update does not move {}: {}. It moves a worker only forward, to a version \
         that runs on the new engine; to move one back, use compose::update",
        if refused.len() == 1 { "this worker" } else { "these workers" },
        refused.join("; ")
    )]
    EngineUpdateWorkersRefused { refused: Vec<String> },
}

impl ComposeError {
    /// A dependency cycle, closed (`[a, b, a]`), with no origins known yet.
    ///
    /// [`ComposeError::DependencyCycle`] is `#[non_exhaustive]`: code outside
    /// this crate builds it here and matches it with `..`.
    pub fn dependency_cycle(cycle: Vec<String>) -> Self {
        Self::DependencyCycle {
            path: cycle.join(" -> "),
            cycle,
            edges: Vec::new(),
        }
    }

    /// Stable machine-readable code. Operator tooling and `compose::*` callers
    /// match on this; the human message may be reworded freely.
    pub fn code(&self) -> &'static str {
        match self {
            // Any read or write compose attempted. `RelativeFileMissing` is
            // the one that really is about a compose file.
            Self::Io { .. } => "IO_ERROR",
            Self::MutationRollbackFailed { .. } => "COMPOSE_MUTATION_ROLLBACK_FAILED",
            Self::Yaml { .. } => "INVALID_COMPOSE_FILE",
            Self::InvalidLock { .. } => "INVALID_COMPOSE_LOCK",
            Self::FrozenLockMissing { .. } => "COMPOSE_LOCK_REQUIRED",
            Self::FrozenLockOutOfDate { .. } => "COMPOSE_LOCK_OUT_OF_DATE",
            Self::EmptyContainers => "EMPTY_CONTAINERS",
            Self::UnsupportedEngineWorker { .. } => "UNSUPPORTED_ENGINE_WORKER",
            Self::SandboxConfigMoved { .. } => "SANDBOX_CONFIG_MOVED",
            Self::EngineWorkerIsInjected { .. } => "ENGINE_WORKER_IS_INJECTED",
            Self::InvalidEngineWorkerConfig { .. } => "INVALID_ENGINE_WORKER_CONFIG",
            Self::InvalidEngineObservers => "INVALID_ENGINE_OBSERVERS",
            Self::InvalidManagedEngineUrl => "INVALID_MANAGED_ENGINE_URL",
            Self::FileRequiresUp => "FILE_REQUIRES_UP",
            Self::FrozenRequiresUp => "FROZEN_REQUIRES_UP",
            Self::TakeOverRequiresUp => "TAKE_OVER_REQUIRES_UP",
            Self::LeaveRunningRequiresTakeOver => "LEAVE_RUNNING_REQUIRES_TAKE_OVER",
            Self::TakeOverNeedsEngine => "TAKE_OVER_NEEDS_ENGINE",
            Self::TakeOverEngineLost => "TAKE_OVER_ENGINE_LOST",
            Self::TakeOverUnchecked { .. } => "TAKE_OVER_UNCHECKED",
            Self::TakeOverForbidden { .. } => "TAKE_OVER_FORBIDDEN",
            Self::TakeOverFxChanged { .. } => "TAKE_OVER_FX_CHANGED",
            Self::TakeOverNoDaemon { .. } => "TAKE_OVER_NO_DAEMON",
            Self::FunctionChangesWorker { .. } => "FUNCTION_CHANGES_WORKER",
            Self::TakeOverIncomplete { .. } => "TAKE_OVER_INCOMPLETE",
            Self::BuildConflictsWithServeOptions => "BUILD_CONFLICTS_WITH_SERVE_OPTIONS",
            Self::EngineSectionRequiresManagedStart { .. } => {
                "ENGINE_SECTION_REQUIRES_MANAGED_START"
            }
            Self::EngineRestartRequired { .. } => "ENGINE_RESTART_REQUIRED",
            Self::ProjectRestartRequired { .. } => "PROJECT_RESTART_REQUIRED",
            Self::EngineAlreadyOwned { .. } => "ENGINE_ALREADY_OWNED",
            Self::UnknownDependency { .. } => "UNKNOWN_DEPENDENCY",
            Self::SelfDependency { .. } => "SELF_DEPENDENCY",
            Self::StopTakesNoContainer { .. } => "STOP_TAKES_NO_CONTAINER",
            Self::DependencyCycle { .. } => "DEPENDENCY_CYCLE",
            Self::UnsupportedWorkerSource { .. } => "UNSUPPORTED_WORKER_SOURCE",
            Self::InvalidBaseImage { .. } => "INVALID_BASE_IMAGE",
            Self::BaseImageWithoutVm { .. } => "BASE_IMAGE_WITHOUT_VM",
            Self::SandboxBinaryWithoutBaseImage { .. } => "SANDBOX_BINARY_WITHOUT_BASE_IMAGE",
            Self::InvalidContainerKey { .. } | Self::ContainerKeysDifferOnlyByCase { .. } => {
                "INVALID_CONTAINER_KEY"
            }
            Self::VmScriptsMissing { .. } | Self::VmScriptsNotWritten { .. } => {
                "VM_SCRIPTS_MISSING"
            }
            Self::SandboxAdapterTooOld { .. } => "SANDBOX_ADAPTER_TOO_OLD",
            Self::InterfaceStale { .. } => "INTERFACE_STALE",
            Self::FxSealedNeedsVm { .. } => "FX_SEALED_NEEDS_VM",
            Self::FxSealedAdapter { .. } => "FX_SEALED_ADAPTER",
            Self::FxSealedReservedEnv { .. } => crate::fx::seal::checks::RESERVED_ENV,
            Self::SealRefused { code, .. } => code,
            Self::SandboxRunNotAVmWorker { .. } => "SANDBOX_RUN_NOT_A_VM_WORKER",
            Self::SandboxBuildWithoutRun { .. } => "SANDBOX_BUILD_WITHOUT_RUN",
            Self::SandboxRunWithoutBuild { .. } => "SANDBOX_RUN_WITHOUT_BUILD",
            Self::SandboxUnsupportedPlatform { .. } => "SANDBOX_UNSUPPORTED_PLATFORM",
            Self::NoVmRunUnreadable { .. } => "NO_VM_RUN_UNREADABLE",
            Self::SandboxWorkerMismatch { .. } => "SANDBOX_WORKER_MISMATCH",
            Self::BuildFailed { .. } | Self::PackageRebuildFailed { .. } => "BUILD_FAILED",
            Self::PreRunTimeoutWithoutPreRun { .. } => "PRE_RUN_TIMEOUT_WITHOUT_PRE_RUN",
            Self::InvalidDuration { .. } => "INVALID_DURATION",
            Self::MissingVersionForPackage { .. } => "MISSING_VERSION_FOR_PACKAGE",
            Self::MissingStartCommand { .. } => "MISSING_START_COMMAND",
            Self::InvalidManifest { .. } => "INVALID_MANIFEST",
            Self::IncompatibleEngine { .. } => "INCOMPATIBLE_ENGINE",
            Self::MissingWorkerDirectory { .. } => "MISSING_WORKER_DIRECTORY",
            Self::MissingEnvFile { .. } => "MISSING_ENV_FILE",
            Self::RegistryUnreachable { .. } => "REGISTRY_UNREACHABLE",
            Self::PackageNotResolved { .. } | Self::PackageEngineIncompatible { .. } => {
                "PACKAGE_NOT_RESOLVED"
            }
            Self::RegistryNameRefused { .. } => "REGISTRY_NAME_REFUSED",
            Self::RegistryAuthFailed { .. } => "REGISTRY_AUTH_FAILED",
            Self::RegistryCredentialsInvalid { .. } => "REGISTRY_CREDENTIALS_INVALID",
            Self::UnsupportedPackageKind { .. } => "UNSUPPORTED_PACKAGE_KIND",
            Self::EngineWorkerIsBuiltin { .. } => "ENGINE_WORKER_IS_BUILTIN",
            Self::BundleNeedsAVm { .. } => "BUNDLE_NEEDS_A_VM",
            Self::InvalidWorkerSpec { .. } => "INVALID_WORKER_SPEC",
            Self::UndefinedVariable { .. } => "UNDEFINED_VARIABLE",
            Self::UnterminatedReference { .. } => "UNTERMINATED_REFERENCE",
            Self::InvalidReference { .. } => "INVALID_REFERENCE",
            Self::ProjectDidNotStart { .. } => "PROJECT_DID_NOT_START",
            Self::WorkerSourceChanged { .. } => "WORKER_SOURCE_CHANGED",
            Self::NotAPackageContainer { .. } => "NOT_A_PACKAGE_CONTAINER",
            Self::UnsupportedPlatform { .. } => "UNSUPPORTED_PLATFORM",
            Self::SandboxAdapterNotDeclared { .. } => "SANDBOX_ADAPTER_NOT_DECLARED",
            Self::SandboxAdapterMismatch { .. } => "SANDBOX_ADAPTER_MISMATCH",
            Self::PackageNotInstalled { .. } => "PACKAGE_NOT_INSTALLED",
            Self::PackageDownloadFailed { .. } => "PACKAGE_DOWNLOAD_FAILED",
            Self::PackageDigestMismatch { .. } => "PACKAGE_DIGEST_MISMATCH",
            Self::PackageArtifactEmpty { .. } => "PACKAGE_ARTIFACT_EMPTY",
            Self::ReservedEnvOverride { .. } => "RESERVED_ENV_OVERRIDE",
            Self::RetiredConfigEnv { .. } => "RETIRED_CONFIG_ENV",
            Self::InvalidConfigName { .. } => "INVALID_CONFIG_NAME",
            Self::ConfigNameCollision { .. } => "CONFIG_NAME_COLLISION",
            Self::ConfigMigrationFailed { .. } => "CONFIG_MIGRATION_FAILED",
            Self::ConfigFetchFailed { .. } => "CONFIG_FETCH_FAILED",
            Self::ConfigPublishFailed { .. } => "CONFIG_PUBLISH_FAILED",
            Self::EngineCallFailed { .. } => "ENGINE_CALL_FAILED",
            Self::EngineSpawnFailed { .. } => "ENGINE_SPAWN_FAILED",
            Self::ManagedEngineListenerUnavailable { .. } => "MANAGED_ENGINE_LISTENER_UNAVAILABLE",
            Self::ManagedEngineEndpointMismatch { .. } => "MANAGED_ENGINE_ENDPOINT_MISMATCH",
            Self::EngineExited { .. } => "ENGINE_EXITED",
            Self::EngineReadinessTimeout { .. } => "ENGINE_STARTUP_TIMEOUT",
            Self::FunctionsInWrongNamespace { .. } => "FUNCTIONS_IN_WRONG_NAMESPACE",
            Self::ReadinessTimeout { .. } => "STARTUP_TIMEOUT",
            Self::HandoverNotOpen { .. } => "HANDOVER_NOT_OPEN",
            Self::WorkerIgnoredNamespace { .. } => "WORKER_IGNORED_NAMESPACE",
            Self::FxAllowedEffectsNotApplied { .. } => crate::fx::trust::EFFECT_SETS_NOT_APPLIED,
            Self::WorkerNameMismatch { .. } => "WORKER_NAME_MISMATCH",
            Self::ChildExitedBeforeReady { .. } => "CHILD_EXITED_BEFORE_REGISTRATION",
            Self::SpawnFailed { .. } => "SPAWN_FAILED",
            Self::HookFailed { hook_code, .. } => hook_code,
            Self::UnknownContainer { .. } => "UNKNOWN_CONTAINER",
            Self::ContainerNameTaken { .. } => "CONTAINER_NAME_TAKEN",
            Self::InvalidState { .. } => "INVALID_STATE_FILE",
            Self::UnknownProject { .. } => "UNKNOWN_PROJECT",
            Self::OperationCancelled { .. } | Self::RebuildCancelled { .. } => {
                "OPERATION_CANCELLED"
            }
            Self::AddPlanStale { .. } => "ADD_PLAN_STALE",
            Self::BuildPlanStale { .. } => "BUILD_PLAN_STALE",
            Self::RelativeFileMissing { .. } => "COMPOSE_FILE_UNREADABLE",
            Self::DaemonAlreadyServing { .. } => "DAEMON_ALREADY_SERVING",
            Self::DaemonNamespaceTaken { .. } => "DAEMON_NAMESPACE_TAKEN",
            Self::InvalidNamespace { .. } => "INVALID_NAMESPACE",
            Self::StateDirUnavailable => "STATE_DIR_UNAVAILABLE",
            Self::NoComposeFileHere { .. } => "NO_COMPOSE_FILE",
            Self::ComposeFileAmbiguous { .. } => "COMPOSE_FILE_AMBIGUOUS",
            Self::EngineNotManaged { .. } => "ENGINE_NOT_MANAGED",
            Self::EngineUpToDate { .. } => "ENGINE_UP_TO_DATE",
            Self::EngineVersionNotFound { .. } => "ENGINE_VERSION_NOT_FOUND",
            Self::EngineReleaseUnavailable { .. } => "ENGINE_RELEASE_UNAVAILABLE",
            Self::EngineVersionUnsupported { .. } => "ENGINE_VERSION_UNSUPPORTED",
            Self::MutationInProgress { .. } => "MUTATION_IN_PROGRESS",
            Self::ProjectBusy(_) => "PROJECT_BUSY",
            Self::EngineUpdateRunning { .. } | Self::EngineUpdateInProgress { .. } => {
                "ENGINE_UPDATE_RUNNING"
            }
            Self::EngineUpdateFailed { .. } => "ENGINE_UPDATE_FAILED",
            Self::EngineUpdateWorkersRefused { .. } => "INVALID_WORKER_SPEC",
        }
    }

    /// The structured `details` of the error a `compose::*` call answers, for the errors that
    /// carry more than their message.
    pub fn details(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        match self {
            Self::ProjectBusy(busy) => match serde_json::to_value(busy) {
                Ok(serde_json::Value::Object(details)) => Some(details),
                _ => None,
            },
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ComposeError>;

/// What holds a project that `compose::status` could not read in time (`PROJECT_BUSY`), as its
/// `details` show it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BusyProject {
    /// The project's compose file.
    pub file: PathBuf,
    /// The change that runs on the project (the holder of its mutation lock), such as
    /// `compose::up`. Absent when none does: a supervised restart holds the project, say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<&'static str>,
    /// Its operation, when a client can follow it with `compose::operation`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// How long that operation has run, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Each worker's latest phase in that operation, by worker key. Empty without one.
    pub containers: Vec<BusyContainer>,
}

/// One worker's latest progress event in the operation that holds the project.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BusyContainer {
    pub container: String,
    /// What the worker does, or where it ended: a phase of the progress events.
    pub phase: String,
    pub detail: String,
    /// When the worker's latest event was sent, in milliseconds after the operation began.
    pub elapsed_ms: u64,
    /// For `downloading`, the bytes received and the artifact's length.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

impl std::fmt::Display for BusyProject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let file = self.file.display();
        match self.function {
            Some(function) => write!(
                f,
                "{function} is running on {file}{}",
                named_operation(self.operation_id.as_deref())
            )?,
            None => write!(
                f,
                "a task of this daemon holds {file}, such as a restart after a worker exited"
            )?,
        }
        for (index, container) in self.containers.iter().enumerate() {
            let lead = if index == 0 { ": " } else { ", " };
            write!(f, "{lead}{} {}", container.container, container.phase)?;
        }
        if self.operation_id.is_some() {
            write!(
                f,
                "; call compose::status again, or follow the operation with compose::operation"
            )
        } else {
            write!(f, "; call compose::status again")
        }
    }
}

/// What holds a project's mutation lock, as a `MUTATION_IN_PROGRESS` refusal names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationHolder {
    /// The compose function holding it, such as `compose::update`.
    pub kind: &'static str,
    /// Its operation, when it is one a client can follow with `compose::operation`.
    pub operation_id: Option<String>,
}

/// ` (operation <id>)`, the form every refusal names a running operation in, or nothing.
fn named_operation(operation_id: Option<&str>) -> String {
    operation_id
        .map(|id| format!(" (operation {id})"))
        .unwrap_or_default()
}

fn mutation_in_progress(path: &std::path::Path, holder: Option<&MutationHolder>) -> String {
    match holder {
        Some(holder) => format!(
            "{} is running on {}{}; try again once it finished",
            holder.kind,
            path.display(),
            named_operation(holder.operation_id.as_deref())
        ),
        None => format!(
            "another add, update or remove is running on {}; try again once it finished",
            path.display()
        ),
    }
}

/// `path` as one shell word: as it is when every character is safe, else in single quotes.
fn shell_arg(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+:=@%,".contains(c);
    if !text.is_empty() && text.chars().all(safe) {
        text
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_whole_project_restart_names_the_file_as_one_shell_word() {
        let message = |path: &str| {
            ComposeError::ProjectRestartRequired {
                path: PathBuf::from(path),
                change: "the project namespace changed".into(),
            }
            .to_string()
        };
        assert!(
            message("/srv/app/iii.yaml")
                .ends_with("`iii call compose::restart file=/srv/app/iii.yaml`")
        );
        assert!(
            message("/srv/My Project/it's.yaml")
                .ends_with("`iii call compose::restart file='/srv/My Project/it'\\''s.yaml'`")
        );
    }

    #[test]
    fn the_refusals_name_the_running_operation_when_they_know_it() {
        let path = PathBuf::from("/srv/demo/iii.yaml");
        let refused = |holder| ComposeError::MutationInProgress {
            path: path.clone(),
            holder,
        };
        assert_eq!(
            refused(None).to_string(),
            "another add, update or remove is running on /srv/demo/iii.yaml; try again once it \
             finished"
        );
        assert_eq!(
            refused(Some(MutationHolder {
                kind: "compose::update",
                operation_id: Some("compose:7f1c".to_string()),
            }))
            .to_string(),
            "compose::update is running on /srv/demo/iii.yaml (operation compose:7f1c); try \
             again once it finished"
        );
        assert_eq!(
            refused(Some(MutationHolder {
                kind: "compose::restart",
                operation_id: None,
            }))
            .to_string(),
            "compose::restart is running on /srv/demo/iii.yaml; try again once it finished"
        );
        assert_eq!(refused(None).code(), "MUTATION_IN_PROGRESS");

        let running = |operation_id: Option<&str>| ComposeError::EngineUpdateRunning {
            operation_id: operation_id.map(str::to_string),
        };
        assert_eq!(
            running(Some("compose:9a2e")).to_string(),
            "an engine update is running (operation compose:9a2e); try again once it finished"
        );
        assert_eq!(
            running(None).to_string(),
            "an engine update is running; try again once it finished"
        );
        assert_eq!(running(None).code(), "ENGINE_UPDATE_RUNNING");
    }

    #[test]
    fn cancellation_message_does_not_expose_the_operation_id() {
        let error = ComposeError::OperationCancelled {
            operation_id: "caller-selected-id".to_string(),
        };

        assert_eq!(error.to_string(), "operation cancelled");
    }
}
