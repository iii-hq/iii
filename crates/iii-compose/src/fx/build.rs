// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The build of a worker for the Linux of the VM: its plan, and the host build.
//!
//! ```text
//!  worker                       build                                          to /work
//!  rust, deploy: binary         cargo rustc --release --bin <bin> + coverage,   the binary
//!                               in the builder VM (super::builder)
//!                               (no coverage: cargo build --release --bin <bin>)
//!  go, deploy: binary           go build -cover, in a copy of the source        the binary
//!                               (no coverage: go build, in the copy)
//!  deploy: binary, no source    none: the binary beside the manifest            the binary
//!  javascript, typescript,      none                                            the source files
//!  python
//! ```
//!
//! Rust builds in a Linux VM of the arch of the host: the host needs no Rust
//! build tool. Go builds on the host, for the Linux of the VM (`GOOS`,
//! `GOARCH`). The worker's folder does not change: the build writes under the
//! folder of the check, or in the builder VM.
//!
//! ```text
//!  <temp>/build/<name>/            the Go binary; the Rust binary from the builder VM
//!                      root/<path on the host>/  the copy of the Go source, of its
//!                                  local modules and of the library: a relative
//!                                  `replace` resolves, and go reads no other file
//!  <temp>/logs/build-<name>.log    the output of each step
//! ```
//!
//! Cancel: drop the future of [`build`]. The step that runs is killed with
//! its process group; a blocking step (the Go copy) ends alone.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use iii_fx_coverage::{BuildAdditions, BuildFile, Tool, build_additions, without_line_directives};

use super::builder::{GUEST_BUILD, GUEST_TARGET, guest_join, guest_path, slash_path};
use super::env::{BuildEnv, go_env};
use super::gate::{Gate, read_config, read_text};
use super::includes::{Refused, repository};
use super::source::{lexical, links_not_uploaded, relative};
use crate::process::{Outcome, Supervised, spawn_supervised};
use crate::vm_call::WORKER_CLIENTS_DIR as LIBRARY;

/// The names of the files and folders of a worker that the check does not
/// upload or copy, at any depth (as validate.py).
pub const NOT_SOURCE: [&str; 8] = [
    "cases.json",
    "effects.json",
    "interface.json",
    "node_modules",
    "target",
    ".git",
    ".venv",
    "__pycache__",
];

/// The cargo option of its JSON messages, on stdout; the errors stay text, on stderr.
const MESSAGE_FORMAT: &str = "--message-format=json-render-diagnostics";

/// The last lines of the log that an error carries.
const TAIL_LINES: usize = 20;
/// The end of the log that the tail is taken from.
const TAIL_BYTES: u64 = 64 * 1024;

/// The arch of the Linux of the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn as_str(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// The Rust target.
    pub fn triple(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-linux-gnu",
            Arch::Aarch64 => "aarch64-unknown-linux-gnu",
        }
    }

    /// The `GOARCH`.
    pub fn goarch(self) -> &'static str {
        match self {
            Arch::X86_64 => "amd64",
            Arch::Aarch64 => "arm64",
        }
    }

    /// The `e_machine` of an ELF file.
    fn elf_machine(self) -> u16 {
        match self {
            Arch::X86_64 => 0x3e,
            Arch::Aarch64 => 0xb7,
        }
    }
}

/// The host of the build, and the arch of its VMs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Host {
    pub guest: Arch,
}

impl Host {
    /// The host of this process.
    pub fn current() -> Result<Host, BuildError> {
        Host::of(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// `os` and `arch` as in [`std::env::consts`]. An error: the host has no VM.
    pub fn of(os: &str, arch: &str) -> Result<Host, BuildError> {
        let host = |guest| Ok(Host { guest });
        match (os, arch) {
            ("linux", "x86_64") => host(Arch::X86_64),
            ("linux", "aarch64") | ("macos", "aarch64") => host(Arch::Aarch64),
            ("macos", _) => Err(BuildError::no_guest(
                "an Intel Mac has no VM for the check: the sandbox needs a Mac with Apple Silicon",
            )),
            _ => Err(BuildError::no_guest(&format!(
                "{os} on {arch} has no VM for the check: the sandbox needs Linux with KVM, or a Mac with Apple Silicon"
            ))),
        }
    }
}

/// What the build reads of a worker: its folder and its manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// The name of the worker: the folder and the log of its build.
    pub name: String,
    /// The worker's folder, absolute.
    pub folder: PathBuf,
    /// `language` of `iii.worker.yaml`.
    pub language: Option<String>,
    /// `deploy` of `iii.worker.yaml`.
    pub deploy: Option<String>,
    /// `bin` of `iii.worker.yaml`.
    pub bin: Option<String>,
    /// The worker under test: built with its coverage.
    pub coverage: bool,
    /// `build.features` of `iii.worker.yaml`: `cargo build --features`.
    pub features: Vec<String>,
    /// `build.tags` of `iii.worker.yaml`: `go build -tags`.
    pub tags: Vec<String>,
    /// The library of the project, when it is there. The Go copy keeps the
    /// place of the worker in the project.
    pub library: Option<ProjectLibrary>,
}

/// The library `worker-clients` of the project of a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectLibrary {
    /// The folder of the compose file: the root of the project.
    pub project: PathBuf,
    /// `<project>/worker-clients`, or the folder that it links to.
    pub folder: PathBuf,
}

impl Request {
    /// `["--features", "a,b"]`, or nothing.
    fn feature_options(&self) -> Vec<String> {
        if self.features.is_empty() {
            return Vec::new();
        }
        vec!["--features".into(), self.features.join(",")]
    }

    /// `["-tags", "a,b"]`, or nothing.
    fn tag_options(&self) -> Vec<String> {
        if self.tags.is_empty() {
            return Vec::new();
        }
        vec!["-tags".into(), self.tags.join(",")]
    }
}

/// What kind of build a worker has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Rust source, built.
    Rust,
    /// Go source, built.
    Go,
    /// A program beside the manifest.
    Binary,
    /// JavaScript, TypeScript or Python source: no build.
    Source,
}

/// A tool that the build needs on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Need {
    /// A program on `PATH`.
    Program(&'static str),
}

/// A command of the build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The program, then its arguments.
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Added to the env of this process.
    pub env: Vec<(String, String)>,
    /// Where its output goes: this file, or the log (None). Its errors go to the log.
    pub stdout: Option<PathBuf>,
}

/// The build of one worker, before it runs. The `dirs`, `files`, `steps`,
/// `binary` and `messages` of a Rust plan are paths of the builder VM
/// ([`super::builder`]): the worker's folder is at its host path there
/// ([`guest_path`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub kind: Kind,
    pub tool: Option<Tool>,
    pub needs: Vec<Need>,
    /// The folder of this build, under the folder of the check: the Go build,
    /// the program that the builder VM gives back.
    pub build: PathBuf,
    /// Folders to make, in order.
    pub dirs: Vec<PathBuf>,
    /// Go: the copy of the source, which the build reads ([`copy_go`]).
    pub copy: Option<PathBuf>,
    /// Go with a library: `worker-clients/go`, and its copy.
    pub library: Option<(PathBuf, PathBuf)>,
    /// Files to write after the copy, each into its folder.
    pub files: Vec<(PathBuf, BuildFile)>,
    pub steps: Vec<Command>,
    /// The program of a binary worker. Rust: where cargo puts it by default;
    /// the place that cargo names in [`Plan::messages`] wins.
    pub binary: Option<PathBuf>,
    /// Rust: the JSON messages of cargo, with the place of the program.
    pub messages: Option<PathBuf>,
}

/// A built worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Built {
    pub kind: Kind,
    /// The folder whose files go to `/work`: the folder of the binary, or the worker's.
    pub root: PathBuf,
    /// The files to upload, under `root`.
    pub files: Vec<PathBuf>,
    /// The program of a binary worker.
    pub binary: Option<PathBuf>,
    /// The worker under test.
    pub coverage: Option<Coverage>,
    pub log: PathBuf,
    /// The image of the worker's VM, when the build gives one: the image of
    /// the builder of a Rust worker.
    pub image: Option<String>,
    /// Rust: the paths of the project that rustc read, as its `.d` files have them.
    pub reads: Vec<PathBuf>,
    /// What may go to the VM: each one of `files`.
    pub gate: Gate,
    /// Source and Go: the links of the worker folder that the upload leaves out.
    pub refused: Vec<Refused>,
}

/// What the read of the coverage needs ([`iii_fx_coverage::HostCoverage::new`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    pub tool: Tool,
    /// The worker's folder: the paths of its coverage are relative to it.
    pub folder: PathBuf,
    /// Rust: the binary whose coverage map `llvm-cov` reads in the VM of the
    /// worker.
    pub binary: Option<PathBuf>,
    /// Rust: the channel whose LLVM tools rustup installs in that VM (a named
    /// channel of the toolchain file); `None`: the Rust of its image.
    pub toolchain: Option<String>,
    /// Rust: the files of its build out of `folder` (a `#[path]` module, a
    /// path dependency). Its coverage may name them, and no other file out of
    /// `folder`.
    pub build_files: Vec<PathBuf>,
}

/// Why a build did not end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildErrorKind {
    /// The host has no VM for the check (`FX_NO_SANDBOX`).
    NoGuest,
    /// The manifest asks for a build that the check cannot do.
    Worker,
    /// Tools are missing on the host; the message names each one.
    Tools,
    /// A step failed.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct BuildError {
    pub kind: BuildErrorKind,
    pub message: String,
    /// The log of the build; `None` before it starts.
    pub log: Option<PathBuf>,
    /// The last lines of the log.
    pub tail: String,
}

impl BuildError {
    fn no_guest(message: &str) -> Self {
        BuildError {
            kind: BuildErrorKind::NoGuest,
            message: message.to_string(),
            log: None,
            tail: String::new(),
        }
    }
}

/// The build of `request` on `host`, with its outputs under `temp`.
pub fn plan(host: Host, request: &Request, temp: &Path) -> Result<Plan, String> {
    plan_with(host, request, temp, &|path| path.is_file())
}

pub(crate) fn plan_with(
    host: Host,
    request: &Request,
    temp: &Path,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Plan, String> {
    let name = &request.name;
    plain_name(name, "the name of the worker")?;
    let folder = &request.folder;
    let build = temp.join("build").join(name);
    let mut plan = Plan {
        kind: Kind::Source,
        tool: None,
        needs: Vec::new(),
        build: build.clone(),
        dirs: Vec::new(),
        copy: None,
        library: None,
        files: Vec::new(),
        steps: Vec::new(),
        binary: None,
        messages: None,
    };
    if request.deploy.as_deref() != Some("binary") {
        let language = match request.language.as_deref() {
            Some(language) => language,
            None if exists(&folder.join("package.json")) => "javascript",
            None => "python",
        };
        if !matches!(language, "javascript" | "typescript" | "python") {
            return Err(format!(
                "`{name}` is source in `{language}`. The check runs javascript, typescript and python source, and rust and go with `deploy: binary`."
            ));
        }
        plan.tool = request
            .coverage
            .then(|| Tool::for_language(language))
            .flatten();
        return Ok(plan);
    }
    let bin = request.bin.as_deref().ok_or_else(|| {
        format!("`{name}` is `deploy: binary`, and its iii.worker.yaml has no `bin`.")
    })?;
    let compiled = || plain_name(bin, &format!("`bin` of `{name}`"));
    match request.language.as_deref() {
        Some("rust") if exists(&folder.join("Cargo.toml")) => {
            compiled()?;
            rust(&mut plan, request, bin)?;
        }
        Some("go") if exists(&folder.join("go.mod")) => {
            compiled()?;
            go(&mut plan, host, request, bin);
        }
        _ => {
            if request.coverage {
                return Err(format!(
                    "`{name}` is a binary with no rust or go source beside it. The check measures the coverage of the worker under test, and that needs its source."
                ));
            }
            let binary = prebuilt(folder, bin).map_err(|m| format!("`{name}`: {m}"))?;
            if !exists(&binary) {
                return Err(format!(
                    "`{name}` is a binary worker, and {} is not there.",
                    binary.display()
                ));
            }
            plan.kind = Kind::Binary;
            plan.binary = Some(binary);
        }
    }
    Ok(plan)
}

/// The steps of a Rust build in the builder VM. Its program comes back to
/// `<temp>/build/<name>/<bin>` (`plan.build`).
fn rust(plan: &mut Plan, request: &Request, bin: &str) -> Result<(), String> {
    plan.kind = Kind::Rust;
    // Paths of the Linux of the VM: `/` on each host.
    let build = guest_join(Path::new(GUEST_BUILD), &request.name);
    let target = guest_join(Path::new(GUEST_TARGET), &request.name);
    let folder = guest_path(&request.folder);
    plan.dirs.push(build.clone());
    // A `build.target` in the worker's cargo config moves the program: cargo names its place.
    let messages = guest_join(&build, "cargo-messages.json");
    plan.messages = Some(messages.clone());
    plan.binary = Some(guest_join(&target, &format!("release/{bin}")));
    let target_dir = ("CARGO_TARGET_DIR".to_string(), path_text(&target));
    // Known limit: the target folder is new for each check, so each build is cold.
    if !request.coverage {
        let mut args = ["cargo", "build", "--release", "--locked", MESSAGE_FORMAT]
            .map(str::to_string)
            .to_vec();
        args.extend(request.feature_options());
        args.extend(["--bin", bin].map(str::to_string));
        plan.steps.push(Command {
            args,
            cwd: folder,
            env: vec![target_dir],
            stdout: Some(messages),
        });
        return Ok(());
    }
    // LLVM_PROFILE_FILE reads `%` as a pattern.
    if request.name.contains('%') {
        return Err(format!(
            "the name `{}` holds a `%`, which LLVM_PROFILE_FILE reads as a pattern.",
            request.name
        ));
    }
    plan.tool = Some(Tool::Llvm);
    let Some(BuildAdditions::Rust(additions)) = build_additions(Tool::Llvm, &build, bin) else {
        return Err("no Rust build additions".to_string());
    };
    // The path dependencies that the scan reads are code of the worker: the
    // coverage measures them too, also when they are not workspace members. The
    // closure has them at their host paths in the VM. A folder that the scan
    // cannot read is not instrumented: its lines stay out of the coverage.
    let folders: Vec<String> = iii_fx_scan::path_dependency_folders(&request.folder)
        .unwrap_or_default()
        .iter()
        .map(|folder| path_text(&guest_path(folder)))
        .collect();
    let additions = additions.with_path_dependencies(&folders);
    let profiles = guest_join(&build, "profiles");
    plan.dirs.push(profiles.clone());
    plan.files = additions
        .files
        .iter()
        .map(|file| (build.clone(), file.clone()))
        .collect();
    plan.steps.push(Command {
        args: additions.compile.clone(),
        cwd: build.clone(),
        env: Vec::new(),
        stdout: None,
    });
    // The wrapper instruments the build scripts of the worker too: their
    // profiles go here, not into the worker's folder.
    let mut env: Vec<(String, String)> = additions
        .env
        .iter()
        .map(|(key, value)| match key.as_str() {
            "CARGO_TARGET_DIR" => target_dir.clone(),
            _ => (key.clone(), value.clone()),
        })
        .collect();
    env.push((
        "LLVM_PROFILE_FILE".to_string(),
        path_text(&guest_join(&profiles, "%p.profraw")),
    ));
    let mut options = vec!["--locked".to_string(), MESSAGE_FORMAT.to_string()];
    options.extend(request.feature_options());
    plan.steps.push(Command {
        args: additions.command(&options),
        cwd: folder,
        env,
        stdout: Some(messages),
    });
    Ok(())
}

fn go(plan: &mut Plan, host: Host, request: &Request, bin: &str) {
    let build = plan.build.clone();
    let binary = build.join(bin);
    plan.kind = Kind::Go;
    plan.needs.push(Need::Program("go"));
    plan.dirs.push(build.clone());
    let folder = fs::canonicalize(&request.folder).unwrap_or_else(|_| request.folder.clone());
    let work = go_work(&folder).map(|work| path_text(&go_place(&build, &work)));
    let env = [
        ("CGO_ENABLED", "0"),
        ("GOOS", "linux"),
        ("GOARCH", host.guest.goarch()),
        // Go reads the copy, whatever the environment and the `go env -w` of the host name:
        // another workspace, or `-modfile` and `-overlay` in `GOFLAGS`. An empty value is no value.
        ("GOWORK", work.as_deref().unwrap_or("off")),
        ("GO111MODULE", "on"),
        ("GOFLAGS", "-buildvcs=false"),
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .to_vec();
    let source = go_place(&build, &folder);
    if let Some(library) = &request.library {
        let place = go_place(&build, &library.project.join(LIBRARY).join("go"));
        plan.library = Some((library.folder.join("go"), place));
    }
    let additions = request
        .coverage
        .then(|| build_additions(Tool::GoCover, &build, bin))
        .flatten();
    let mut args = if let Some(BuildAdditions::Go(additions)) = additions {
        // One more file in the copy: the worker's folder does not change.
        plan.tool = Some(Tool::GoCover);
        plan.files.push((source.clone(), additions.file.clone()));
        additions.command(&binary)
    } else {
        ["go", "build", "-o", &path_text(&binary), "."]
            .map(str::to_string)
            .to_vec()
    };
    // The stamp of the version runs git, or hg, in the folder of the source: the config of a
    // repository can name programs. The tags after `build`.
    let options = std::iter::once("-buildvcs=false".to_string()).chain(request.tag_options());
    args.splice(2..2, options);
    plan.steps.push(Command {
        args,
        cwd: source.clone(),
        env,
        stdout: None,
    });
    plan.copy = Some(source);
    plan.binary = Some(binary);
}

/// The nearest `go.work` of the worker in `folder`, a canonical path, in its repository.
fn go_work(folder: &Path) -> Option<PathBuf> {
    let bound = repository(folder).unwrap_or(folder);
    let mut above = folder.ancestors().take_while(|dir| dir.starts_with(bound));
    above.find_map(|dir| Some(dir.join("go.work")).filter(|work| work.is_file()))
}

/// Where the Go build in `build` has the copy of the host path `path`: under one root, so a
/// relative path between two folders resolves as on the host.
fn go_place(build: &Path, path: &Path) -> PathBuf {
    build.join("root").join(slash_path(&lexical(path)))
}

/// The program of a prebuilt worker: `bin`, a path under its folder with no
/// `..` part. The planner and the build take it from here.
pub fn prebuilt(folder: &Path, bin: &str) -> Result<PathBuf, String> {
    use std::path::Component;
    let path = Path::new(bin);
    let parts: Vec<Component> = path.components().collect();
    let inside = parts
        .iter()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        && parts
            .iter()
            .any(|part| matches!(part, Component::Normal(_)));
    if !inside {
        return Err(format!(
            "`bin` `{bin}` is not a path in the folder of the worker."
        ));
    }
    Ok(folder.join(path))
}

/// A name that is one plain part of a path.
fn plain_name(name: &str, what: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(format!("{what} `{name}` is not a plain file name."));
    }
    Ok(())
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

/// Builds the worker of `request` for the VM of `host`. `temp` is the folder
/// of the check: the build writes under it only.
/// A Rust worker builds in the builder VM ([`super::builder::build_rust`]).
pub async fn build(host: Host, request: &Request, temp: &Path) -> Result<Built, BuildError> {
    let log = Log::create(temp, &request.name)?;
    let plan = plan(host, request, temp).map_err(|m| log.error(BuildErrorKind::Worker, m))?;
    if plan.kind == Kind::Rust {
        let message = format!(
            "`{}` is a Rust worker: it builds in the builder VM.",
            request.name
        );
        return Err(log.error(BuildErrorKind::Worker, message));
    }
    preflight(&plan, &request.name).map_err(|m| log.error(BuildErrorKind::Tools, m))?;
    let mut refused = prepare(&plan, &request.folder)
        .await
        .map_err(|m| log.error(BuildErrorKind::Failed, m))?;
    let env = go_env(std::env::vars_os());
    for step in &plan.steps {
        if let Err(message) = log.run(step, &env).await {
            let mut message = lock_message(step, &tail(&log.path)).unwrap_or(message);
            message = env.said(message, &log.path);
            if let Some(links) = links_not_uploaded(&request.folder, &refused) {
                message = format!("{message} {links}");
            }
            return Err(log.error(BuildErrorKind::Failed, message));
        }
    }
    let binary = match (&plan.messages, &request.bin) {
        (Some(messages), Some(bin)) => {
            Some(reported(messages, bin).map_err(|m| log.error(BuildErrorKind::Failed, m))?)
        }
        _ => plan.binary.clone(),
    };
    let unread = |error: String| {
        let folder = request.folder.display();
        log.error(
            BuildErrorKind::Failed,
            format!("cannot list {folder}: {error}"),
        )
    };
    let mut gate = Gate::of(&request.folder).map_err(|error| unread(error.to_string()))?;
    let (root, files) = match &binary {
        Some(binary) => {
            let passed = if plan.kind == Kind::Binary {
                gate.pass_named(binary)
            } else {
                is_program_for(binary, host.guest)
                    .map_err(|m| log.error(BuildErrorKind::Failed, m))?;
                gate.pass_own(&plan.build, binary)
            };
            passed.map_err(|why| {
                let message = format!("the check does not use {}: {why}.", binary.display());
                log.error(BuildErrorKind::Worker, message)
            })?;
            let root = binary.parent().unwrap_or(Path::new("/")).to_path_buf();
            (root, vec![binary.clone()])
        }
        None => {
            let folder = request.folder.clone();
            let library = request
                .library
                .as_ref()
                .map(|library| library.folder.clone());
            let walk = move || {
                let files = gate.walk(&folder, true, library.as_deref(), &mut refused)?;
                Ok::<_, std::io::Error>((gate, files, refused))
            };
            let walked = tokio::task::spawn_blocking(walk)
                .await
                .map_err(|error| unread(error.to_string()))?;
            let files;
            (gate, files, refused) = walked.map_err(|error| unread(error.to_string()))?;
            (request.folder.clone(), files)
        }
    };
    let coverage = plan.tool.map(|tool| Coverage {
        tool,
        folder: request.folder.clone(),
        binary: binary.clone().filter(|_| tool == Tool::Llvm),
        toolchain: None,
        build_files: Vec::new(),
    });
    Ok(Built {
        kind: plan.kind,
        root,
        files,
        binary,
        coverage,
        log: log.path,
        image: None,
        reads: Vec::new(),
        gate,
        refused,
    })
}

/// The program `bin` that cargo built, from its JSON messages in `messages`.
fn reported(messages: &Path, bin: &str) -> Result<PathBuf, String> {
    let text = fs::read_to_string(messages)
        .map_err(|e| format!("cannot read {}: {e}", messages.display()))?;
    executable_of(&text, bin).ok_or_else(|| {
        format!(
            "cargo named no program `{bin}` in its messages ({}).",
            messages.display()
        )
    })
}

/// The `executable` of the `compiler-artifact` of the binary `bin`, in the
/// JSON lines of cargo. A line that is not JSON is skipped.
pub(crate) fn executable_of(messages: &str, bin: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact"
                && message["target"]["name"] == bin
                && message["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
        .next_back()
}

/// Checks each tool of `plan` on the host.
fn preflight(plan: &Plan, name: &str) -> Result<(), String> {
    let path = std::env::var_os("PATH");
    let missing: Vec<String> = plan
        .needs
        .iter()
        .filter_map(|need| match need {
            Need::Program(program) => on_path(program, path.as_deref())
                .is_none()
                .then(|| format!("`{program}`: {}", hint(program))),
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(tools_message(name, &missing))
}

fn tools_message(name: &str, missing: &[String]) -> String {
    let mut message = format!("cannot build `{name}` for the VM. Missing on the host:");
    for item in missing {
        message.push_str("\n  - ");
        message.push_str(item);
    }
    message
}

fn hint(program: &str) -> &'static str {
    match program {
        "go" => "Go, from https://go.dev/dl",
        _ => "a tool of the build",
    }
}

/// The program on `path`, as a shell finds it.
fn on_path(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(program))
        .find(|file| is_executable(file))
}

#[cfg(unix)]
fn is_executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(file).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(file: &Path) -> bool {
    file.is_file()
}

/// Makes the folders, the Go copy and the added files. Gives the links that the copy leaves out.
async fn prepare(plan: &Plan, folder: &Path) -> Result<Vec<Refused>, String> {
    let plan = plan.clone();
    let folder = folder.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Vec<Refused>, String> {
        for dir in &plan.dirs {
            fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        }
        let refused = match plan.copy {
            Some(_) => copy_go(&plan, &folder)
                .map_err(|e| format!("cannot copy {}: {e}", folder.display()))?,
            None => Vec::new(),
        };
        for (dir, file) in &plan.files {
            file.write(dir)
                .map_err(|e| format!("cannot write {} in {}: {e}", file.name, dir.display()))?;
        }
        Ok(refused)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Copies what the build of the Go worker in `folder` reads, each folder to its [`go_place`],
/// made new: the worker, the local modules that its `go.mod` and its `go.work` name, and the
/// library. Gives the links that it leaves out.
fn copy_go(plan: &Plan, folder: &Path) -> std::io::Result<Vec<Refused>> {
    let root = plan.build.join("root");
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    let mut refused = Vec::new();
    let mut gate = Gate::of(folder)?;
    let folder = gate.folder().to_path_buf();
    let place = |path: &Path| go_place(&plan.build, path);
    // Each folder, and its copy.
    let mut folders = vec![(folder.clone(), place(&folder))];
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
    // The modules of the build: go reads the `replace` of each one, and of no other.
    let mut manifests = vec![folder.join("go.mod")];
    if let Some(work) = go_work(&folder) {
        for file in [work.clone(), work.with_extension("work.sum")] {
            if !file.is_file() {
                continue;
            }
            match gate.pass_config(&file, &file) {
                Ok(()) => files.push((file.clone(), place(&file))),
                Err(why) => refused.push(named(&folder, &file, why)),
            }
        }
        manifests.push(work);
    }
    // The copy of each manifest has the text that is read here.
    let mut texts = Vec::new();
    let mut next = 0;
    while let Some(manifest) = manifests.get(next).cloned() {
        next += 1;
        let work = manifest.ends_with("go.work");
        let text = match work {
            true => read_config(&folder, &manifest),
            false => read_text(&manifest),
        };
        // Go says what is not there.
        let (Ok(text), Some(dir)) = (text, manifest.parent()) else {
            continue;
        };
        let mut copy = text.clone();
        // From the end, so the places in the text stay.
        for one in iii_fx_scan::go_folders(&text).into_iter().rev() {
            let Some(path) = &one.path else {
                let (file, line) = (manifest.display(), one.line);
                let why = format!("{file}:{line}: the path of a module has a `\\`");
                return Err(std::io::Error::other(why));
            };
            let at = lexical(&dir.join(path));
            // An absolute path, or one with more `..` than its place has folders, is of the host.
            if lexical(&place(dir).join(path)) != place(&at) {
                copy.replace_range(one.at.clone(), &format!("{:?}", place(&at)));
            }
            let Some(real) = fs::canonicalize(&at)
                .ok()
                .filter(|real| real.join("go.mod").is_file())
            else {
                continue;
            };
            if work && one.is_use() {
                if let Err(why) = gate.member(&real) {
                    refused.push(named(&folder, &at, why));
                    // A `replace` can bring its files: go must not take it as a module of the
                    // workspace.
                    let start = copy[..one.at.start].rfind('\n').map_or(0, |at| at + 1);
                    let end = copy[start..].find('\n').map_or(copy.len(), |at| start + at);
                    copy.replace_range(start..end, "");
                    continue;
                }
                if !manifests.contains(&at.join("go.mod")) {
                    manifests.push(at.join("go.mod"));
                }
            }
            gate.dependency(&real)?;
            if !folders.contains(&(real.clone(), place(&at))) {
                folders.push((real, place(&at)));
            }
        }
        texts.push((place(&manifest), copy));
    }
    let library = plan
        .library
        .as_ref()
        .filter(|(from, _)| fs::symlink_metadata(from).is_ok_and(|meta| meta.is_dir()));
    if let Some((from, to)) = library {
        gate.dependency(from)?;
        folders.push((from.clone(), to.clone()));
    }
    let library = plan.library.as_ref().and_then(|(from, _)| from.parent());
    for (from, to) in &folders {
        for file in gate.walk(from, true, library, &mut refused)? {
            if let Ok(inner) = file.strip_prefix(from) {
                files.push((file.clone(), to.join(inner)));
            }
        }
    }
    for (file, to) in &files {
        if to.exists() {
            continue; // of a folder in another one
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        gate.open(file)?.copy_to(to)?;
        if plan.tool == Some(Tool::GoCover) && to.extension().is_some_and(|name| name == "go") {
            // The coverage has the lines of the file, and not the ones that a directive names.
            if let Some(text) = without_line_directives(&fs::read(to)?) {
                fs::remove_file(to)?;
                fs::write(to, text)?;
            }
        }
    }
    for (manifest, text) in texts.iter().filter(|(manifest, _)| manifest.exists()) {
        // The file keeps the mode of the host, which can be read-only.
        fs::remove_file(manifest)?;
        fs::write(manifest, text)?;
    }
    refused.sort();
    refused.dedup();
    Ok(refused)
}

/// The ERROR of `path`, a file or a folder that a manifest of the worker in `folder` names.
fn named(folder: &Path, path: &Path, why: String) -> Refused {
    Refused {
        literal: relative(folder, path),
        path: fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        why,
        error: true,
    }
}

/// The copy of the Go worker of `request` that its build reads, and the links that it leaves out.
#[cfg(test)]
pub(crate) async fn go_copy(host: Host, request: &Request, temp: &Path) -> (PathBuf, Vec<Refused>) {
    let plan = plan(host, request, temp).expect("a plan");
    let refused = prepare(&plan, &request.folder).await.expect("a copy");
    (plan.copy.expect("a copy for the coverage"), refused)
}

/// The files of a worker to upload, as validate.py: each file under `folder`
/// with no part of its path in [`NOT_SOURCE`], sorted. A link to a file is a
/// file; a link to a folder is not entered.
pub fn source_files(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(source_entries(folder)?.0)
}

/// The [`source_files`] of `folder`, and its links to a folder, sorted.
pub(crate) fn source_entries(folder: &Path) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut files, mut links) = (Vec::new(), Vec::new());
    walk(folder, &mut files, &mut links)?;
    // Path orders by parts, as Python's sorted() of paths.
    files.sort();
    links.sort();
    Ok((files, links))
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>, links: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if NOT_SOURCE.iter().any(|name| entry.file_name() == **name) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&path, files, links)?;
        } else if kind.is_file() || (kind.is_symlink() && path.is_file()) {
            files.push(path);
        } else if kind.is_symlink() && path.is_dir() {
            links.push(path);
        }
    }
    Ok(())
}

/// The arch of an ELF file of 64 bits, little endian, from its first 20 bytes.
pub fn elf_arch(head: &[u8]) -> Option<Arch> {
    if head.len() < 20 || &head[..4] != b"\x7fELF" || head[4] != 2 || head[5] != 1 {
        return None;
    }
    let machine = u16::from_le_bytes([head[18], head[19]]);
    [Arch::X86_64, Arch::Aarch64]
        .into_iter()
        .find(|arch| arch.elf_machine() == machine)
}

pub(crate) fn is_program_for(binary: &Path, arch: Arch) -> Result<(), String> {
    let mut head = [0u8; 20];
    let read = fs::File::open(binary).and_then(|mut file| file.read_exact(&mut head));
    if let Err(error) = read {
        return Err(format!("the build made no {}: {error}", binary.display()));
    }
    if elf_arch(&head) != Some(arch) {
        return Err(format!(
            "the build made {}, which is not a Linux {} program.",
            binary.display(),
            arch.as_str()
        ));
    }
    Ok(())
}

/// The log of one build.
pub(crate) struct Log {
    pub(crate) path: PathBuf,
}

impl Log {
    pub(crate) fn create(temp: &Path, name: &str) -> Result<Log, BuildError> {
        let failed = |message: String| BuildError {
            kind: BuildErrorKind::Worker,
            message,
            log: None,
            tail: String::new(),
        };
        plain_name(name, "the name of the worker").map_err(failed)?;
        let dir = temp.join("logs");
        let path = dir.join(format!("build-{name}.log"));
        fs::create_dir_all(&dir)
            .and_then(|()| fs::File::create(&path))
            .map_err(|e| BuildError {
                kind: BuildErrorKind::Failed,
                message: format!("cannot write {}: {e}", path.display()),
                log: None,
                tail: String::new(),
            })?;
        Ok(Log { path })
    }

    fn append(&self) -> std::io::Result<fs::File> {
        fs::OpenOptions::new().append(true).open(&self.path)
    }

    /// `bytes` at the end of the log; a failed write is left out.
    pub(crate) fn write(&self, bytes: &[u8]) {
        if let Ok(mut file) = self.append() {
            let _ = file.write_all(bytes);
        }
    }

    /// The error, written at the end of the log.
    pub(crate) fn error(&self, kind: BuildErrorKind, message: String) -> BuildError {
        if let Ok(mut file) = self.append() {
            let _ = writeln!(file, "{message}");
        }
        BuildError {
            kind,
            message,
            log: Some(self.path.clone()),
            tail: tail(&self.path),
        }
    }

    /// Runs `step` with `env` and the env of the step, its output into the log.
    async fn run(&self, step: &Command, env: &BuildEnv) -> Result<(), String> {
        let Some((program, args)) = step.args.split_first() else {
            return Ok(());
        };
        let mut file = self
            .append()
            .map_err(|e| format!("cannot write {}: {e}", self.path.display()))?;
        let _ = writeln!(file, "$ {}", shown(step));
        let output = |file: &fs::File| {
            file.try_clone()
                .map(Stdio::from)
                .map_err(|e| format!("cannot write {}: {e}", self.path.display()))
        };
        let stdout = match &step.stdout {
            Some(path) => fs::File::create(path)
                .map(Stdio::from)
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?,
            None => output(&file)?,
        };
        let mut command = tokio::process::Command::new(program);
        command.args(args).current_dir(&step.cwd);
        for name in &env.left_out {
            command.env_remove(name);
        }
        command
            .envs(step.env.iter().map(|(k, v)| (k, v)))
            .stdout(stdout)
            .stderr(output(&file)?);
        let child =
            Running(spawn_supervised(command).map_err(|e| format!("cannot run `{program}`: {e}"))?);
        let status = child.0.wait().await;
        if !status.success() {
            return Err(format!("`{}` failed ({status}).", short(step)));
        }
        Ok(())
    }
}

/// A step that runs. Dropped while it runs (a cancel), it kills its group.
struct Running(Supervised);

impl Drop for Running {
    fn drop(&mut self) {
        if !matches!(self.0.poll(), Outcome::Running) {
            return;
        }
        #[cfg(unix)]
        crate::process::unix::signal_group(self.0.pgid, nix::sys::signal::Signal::SIGKILL);
    }
}

/// The command for the log: `cd <cwd> && K=V ... program args`.
pub(crate) fn shown(step: &Command) -> String {
    let mut text = format!("cd {} &&", step.cwd.display());
    for (key, value) in &step.env {
        text.push_str(&format!(" {key}={value}"));
    }
    for arg in &step.args {
        text.push(' ');
        text.push_str(arg);
    }
    if let Some(stdout) = &step.stdout {
        text.push_str(&format!(" > {}", stdout.display()));
    }
    text
}

/// The message of a cargo step that `--locked` stopped: the worker's folder
/// does not change, so cargo cannot write its Cargo.lock.
pub(crate) fn lock_message(step: &Command, tail: &str) -> Option<String> {
    let locked = step.args.iter().any(|arg| arg == "--locked");
    if !locked || !tail.contains("--locked was passed") {
        return None;
    }
    Some(format!(
        "`{}` failed: the Cargo.lock of the worker is missing or out of date, and the check does not change the worker's folder. Commit an up-to-date Cargo.lock (a `cargo build` in {} writes it).",
        short(step),
        step.cwd.display()
    ))
}

/// The program and its first argument, for a message.
fn short(step: &Command) -> String {
    step.args
        .iter()
        .take(2)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The last [`TAIL_LINES`] lines of a log.
pub(crate) fn tail(path: &Path) -> String {
    let mut bytes = Vec::new();
    if let Ok(mut file) = fs::File::open(path) {
        let start = file
            .metadata()
            .map(|m| m.len().saturating_sub(TAIL_BYTES))
            .unwrap_or(0);
        if file.seek(SeekFrom::Start(start)).is_ok() {
            let _ = file.read_to_end(&mut bytes);
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const LINUX_X86: Host = Host {
        guest: Arch::X86_64,
    };
    const ARM: Host = Host {
        guest: Arch::Aarch64,
    };

    fn request(name: &str, language: &str, deploy: Option<&str>, coverage: bool) -> Request {
        Request {
            name: name.to_string(),
            folder: PathBuf::from(format!("/w/{name}")),
            language: (!language.is_empty()).then(|| language.to_string()),
            deploy: deploy.map(str::to_string),
            bin: deploy.map(|_| name.to_string()),
            coverage,
            ..Request::default()
        }
    }

    fn plan_of(host: Host, request: &Request, files: &[&str]) -> Result<Plan, String> {
        let files: BTreeSet<PathBuf> = files.iter().map(PathBuf::from).collect();
        plan_with(host, request, Path::new("/t"), &|path| files.contains(path))
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn env(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Go reads its workspace at `work`, and no option of the host.
    #[cfg(unix)]
    fn step_env(work: &str, arch: &str) -> Vec<(String, String)> {
        env(&[
            ("CGO_ENABLED", "0"),
            ("GOOS", "linux"),
            ("GOARCH", arch),
            ("GOWORK", work),
            ("GO111MODULE", "on"),
            ("GOFLAGS", "-buildvcs=false"),
        ])
    }

    fn file_names(plan: &Plan) -> Vec<(PathBuf, &'static str)> {
        plan.files
            .iter()
            .map(|(dir, file)| (dir.clone(), file.name))
            .collect()
    }

    #[test]
    fn the_host_gives_the_arch_of_the_vm() {
        assert_eq!(Host::of("linux", "x86_64"), Ok(LINUX_X86));
        assert_eq!(Host::of("linux", "aarch64"), Ok(ARM));
        assert_eq!(Host::of("macos", "aarch64"), Ok(ARM));
        let intel = Host::of("macos", "x86_64").unwrap_err();
        assert_eq!(intel.kind, BuildErrorKind::NoGuest);
        assert!(intel.message.contains("Intel Mac"), "{}", intel.message);
        assert_eq!(intel.log, None);
        let windows = Host::of("windows", "x86_64").unwrap_err();
        assert_eq!(windows.kind, BuildErrorKind::NoGuest);
        assert!(windows.message.starts_with("windows on x86_64"));
        let supported = cfg!(any(
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "macos", target_arch = "aarch64")
        ));
        assert_eq!(Host::current().is_ok(), supported);
    }

    #[cfg(unix)]
    #[test]
    fn rust_with_coverage_builds_in_the_builder_vm_with_cc() {
        let req = request("state", "rust", Some("binary"), true);
        // The same plan on each host: the build runs in a Linux VM.
        for host in [LINUX_X86, ARM] {
            let plan = plan_of(host, &req, &["/w/state/Cargo.toml"]).unwrap();
            assert_eq!((plan.kind, plan.tool), (Kind::Rust, Some(Tool::Llvm)));
            assert_eq!(plan.needs, []);
            assert_eq!(plan.build, PathBuf::from("/t/build/state"));
            assert_eq!(
                plan.dirs,
                [
                    PathBuf::from("/fx/build/state"),
                    PathBuf::from("/fx/build/state/profiles")
                ]
            );
            assert_eq!(plan.copy, None);
            assert_eq!(
                file_names(&plan),
                [
                    (PathBuf::from("/fx/build/state"), "coverage.c"),
                    (PathBuf::from("/fx/build/state"), "rustc-coverage"),
                    (PathBuf::from("/fx/build/state"), "rustc-coverage-paths")
                ]
            );
            assert_eq!(
                plan.steps,
                [
                    Command {
                        args: strings(&[
                            "cc",
                            "-c",
                            "-fPIC",
                            "-O2",
                            "-o",
                            "/fx/build/state/coverage.o",
                            "/fx/build/state/coverage.c"
                        ]),
                        cwd: PathBuf::from("/fx/build/state"),
                        env: Vec::new(),
                        stdout: None,
                    },
                    Command {
                        args: strings(&[
                            "cargo",
                            "rustc",
                            "--release",
                            "--locked",
                            "--message-format=json-render-diagnostics",
                            "--bin",
                            "state",
                            "--",
                            "-C",
                            "link-arg=/fx/build/state/coverage.o"
                        ]),
                        cwd: PathBuf::from("/w/state"),
                        env: env(&[
                            ("CARGO_TARGET_DIR", "/fx/target/state"),
                            ("RUSTC_WORKSPACE_WRAPPER", "/fx/build/state/rustc-coverage"),
                            ("RUSTC_WRAPPER", "/fx/build/state/rustc-coverage-paths"),
                            ("LLVM_PROFILE_FILE", "/fx/build/state/profiles/%p.profraw"),
                        ]),
                        stdout: Some(PathBuf::from("/fx/build/state/cargo-messages.json")),
                    },
                ]
            );
            assert_eq!(
                plan.binary,
                Some(PathBuf::from("/fx/target/state/release/state"))
            );
            assert_eq!(
                plan.messages,
                Some(PathBuf::from("/fx/build/state/cargo-messages.json"))
            );
        }
    }

    /// A path dependency of the worker out of its workspace is instrumented
    /// too: a second wrapper, with the real folders that the scan reads.
    #[cfg(unix)]
    #[test]
    fn rust_with_coverage_instruments_the_path_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("w/src")).unwrap();
        fs::create_dir_all(root.join("crates/ui/src")).unwrap();
        fs::write(
            root.join("w/Cargo.toml"),
            "[package]\nname = \"w\"\n\n[workspace]\n\n[dependencies]\nui = { path = \"../crates/ui\" }\nserde = \"1\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/ui/Cargo.toml"),
            "[package]\nname = \"ui\"\n",
        )
        .unwrap();
        let req = Request {
            folder: root.join("w"),
            ..request("w", "rust", Some("binary"), true)
        };
        let plan = plan_with(LINUX_X86, &req, Path::new("/t"), &|path| path.exists()).unwrap();
        assert_eq!(
            file_names(&plan),
            [
                (PathBuf::from("/fx/build/w"), "coverage.c"),
                (PathBuf::from("/fx/build/w"), "rustc-coverage"),
                (PathBuf::from("/fx/build/w"), "rustc-coverage-paths")
            ]
        );
        let cargo = plan.steps.last().unwrap();
        let env: Vec<(&str, &str)> = cargo
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let ui = root.join("crates/ui").display().to_string();
        assert_eq!(
            env,
            [
                ("CARGO_TARGET_DIR", "/fx/target/w"),
                ("RUSTC_WORKSPACE_WRAPPER", "/fx/build/w/rustc-coverage"),
                ("RUSTC_WRAPPER", "/fx/build/w/rustc-coverage-paths"),
                ("III_FX_COVERAGE_CRATES", ui.as_str()),
                ("LLVM_PROFILE_FILE", "/fx/build/w/profiles/%p.profraw"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rust_dependency_builds_without_coverage() {
        let req = request("notes", "rust", Some("binary"), false);
        for host in [LINUX_X86, ARM] {
            let plan = plan_of(host, &req, &["/w/notes/Cargo.toml"]).unwrap();
            assert_eq!((plan.kind, plan.tool), (Kind::Rust, None));
            assert!(plan.needs.is_empty());
            assert!(plan.files.is_empty());
            assert_eq!(plan.dirs, [PathBuf::from("/fx/build/notes")]);
            assert_eq!(
                plan.steps,
                [Command {
                    args: strings(&[
                        "cargo",
                        "build",
                        "--release",
                        "--locked",
                        "--message-format=json-render-diagnostics",
                        "--bin",
                        "notes"
                    ]),
                    cwd: PathBuf::from("/w/notes"),
                    env: env(&[("CARGO_TARGET_DIR", "/fx/target/notes")]),
                    stdout: Some(PathBuf::from("/fx/build/notes/cargo-messages.json")),
                }]
            );
            assert_eq!(
                plan.binary,
                Some(PathBuf::from("/fx/target/notes/release/notes"))
            );
        }
    }

    #[tokio::test]
    async fn a_rust_worker_does_not_build_on_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("w");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("Cargo.toml"), "[package]\nname = \"w\"\n").unwrap();
        let req = Request {
            folder,
            ..request("w", "rust", Some("binary"), false)
        };
        let error = build(LINUX_X86, &req, &dir.path().join("check"))
            .await
            .unwrap_err();
        assert_eq!(error.kind, BuildErrorKind::Worker);
        assert!(error.message.contains("builder VM"), "{}", error.message);
    }

    #[cfg(unix)]
    #[test]
    fn go_with_coverage_builds_a_copy_for_linux() {
        let req = request("stock", "go", Some("binary"), true);
        for (host, goarch) in [(LINUX_X86, "amd64"), (ARM, "arm64")] {
            let plan = plan_of(host, &req, &["/w/stock/go.mod"]).unwrap();
            assert_eq!((plan.kind, plan.tool), (Kind::Go, Some(Tool::GoCover)));
            assert_eq!(plan.needs, [Need::Program("go")]);
            assert_eq!(
                plan.copy,
                Some(PathBuf::from("/t/build/stock/root/w/stock"))
            );
            assert_eq!(
                file_names(&plan),
                [(
                    PathBuf::from("/t/build/stock/root/w/stock"),
                    "zz_iii_fx_coverage.go"
                )]
            );
            assert_eq!(
                plan.steps,
                [Command {
                    args: strings(&[
                        "go",
                        "build",
                        "-buildvcs=false",
                        "-cover",
                        "-covermode=atomic",
                        "-o",
                        "/t/build/stock/stock",
                        "."
                    ]),
                    cwd: PathBuf::from("/t/build/stock/root/w/stock"),
                    env: step_env("off", goarch),
                    stdout: None,
                }]
            );
            assert_eq!(plan.binary, Some(PathBuf::from("/t/build/stock/stock")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_build_block_gives_cargo_its_features_and_go_its_tags() {
        let with = |name: &str, language: &str, coverage: bool| Request {
            features: if language == "rust" {
                vec!["a".into(), "b".into()]
            } else {
                Vec::new()
            },
            tags: if language == "go" {
                vec!["netgo".into()]
            } else {
                Vec::new()
            },
            ..request(name, language, Some("binary"), coverage)
        };
        let after = |args: &[String], option: &str| {
            let at = args.iter().position(|a| a == option).expect(option);
            args[at + 1].clone()
        };
        // Rust: both builds.
        for coverage in [false, true] {
            let plan = plan_of(
                LINUX_X86,
                &with("notes", "rust", coverage),
                &["/w/notes/Cargo.toml"],
            )
            .unwrap();
            let cargo = &plan.steps.last().expect("a step").args;
            assert_eq!(after(cargo, "--features"), "a,b", "{cargo:?}");
            // Before the options of rustc, when there are some.
            if let Some(rustc) = cargo.iter().position(|a| a == "--") {
                assert!(cargo.iter().position(|a| a == "--features") < Some(rustc));
            }
        }
        // Go: both builds, after `build`.
        let plain = plan_of(LINUX_X86, &with("stock", "go", false), &["/w/stock/go.mod"]).unwrap();
        assert_eq!(
            plain.steps[0].args,
            strings(&[
                "go",
                "build",
                "-buildvcs=false",
                "-tags",
                "netgo",
                "-o",
                "/t/build/stock/stock",
                "."
            ])
        );
        let covered = plan_of(LINUX_X86, &with("stock", "go", true), &["/w/stock/go.mod"]).unwrap();
        assert_eq!(
            covered.steps[0].args,
            strings(&[
                "go",
                "build",
                "-buildvcs=false",
                "-tags",
                "netgo",
                "-cover",
                "-covermode=atomic",
                "-o",
                "/t/build/stock/stock",
                "."
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_go_dependency_builds_in_a_copy_too() {
        let req = request("stock", "go", Some("binary"), false);
        let plan = plan_of(ARM, &req, &["/w/stock/go.mod"]).unwrap();
        let copy = PathBuf::from("/t/build/stock/root/w/stock");
        assert_eq!((plan.copy, plan.tool), (Some(copy.clone()), None));
        assert!(plan.files.is_empty());
        assert_eq!(
            plan.steps,
            [Command {
                args: strings(&[
                    "go",
                    "build",
                    "-buildvcs=false",
                    "-o",
                    "/t/build/stock/stock",
                    "."
                ]),
                cwd: copy,
                env: step_env("off", "arm64"),
                stdout: None,
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn go_keeps_the_place_of_the_library() {
        // `../../worker-clients/go` from the copy is the copy of the library, also when
        // `worker-clients` links to another folder, and for a worker out of the project of the
        // compose file or in the library.
        for coverage in [true, false] {
            for (folder, library, copy) in [
                ("/p/workers/stock", "/p/worker-clients", "p/workers/stock"),
                ("/p", "/p/worker-clients", "p"),
                ("/p/workers/stock", "/shared/clients", "p/workers/stock"),
                ("/q/stock", "/p/worker-clients", "q/stock"),
                ("/p/../stock", "/p/worker-clients", "stock"),
                (
                    "/p/worker-clients/go/stock",
                    "/p/worker-clients",
                    "p/worker-clients/go/stock",
                ),
            ] {
                let mut req = request("stock", "go", Some("binary"), coverage);
                req.folder = PathBuf::from(folder);
                req.library = Some(ProjectLibrary {
                    project: PathBuf::from("/p"),
                    folder: PathBuf::from(library),
                });
                let plan = plan_of(LINUX_X86, &req, &[&format!("{folder}/go.mod")]).unwrap();
                let root = PathBuf::from("/t/build/stock/root");
                let copy = root.join(copy);
                assert_eq!(plan.copy.as_ref(), Some(&copy));
                let place = root.join("p/worker-clients/go");
                assert_eq!(plan.library, Some((Path::new(library).join("go"), place)));
                let added = coverage.then(|| (copy.clone(), "zz_iii_fx_coverage.go"));
                assert_eq!(file_names(&plan), Vec::from_iter(added));
                assert_eq!(plan.steps[0].cwd, copy);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_has_the_library_at_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let project = fs::canonicalize(dir.path()).unwrap().join("p");
        let folder = project.join("workers/stock");
        for (file, text) in [
            ("workers/stock/go.mod", "module stock\n"),
            ("workers/stock/main.go", "package main\n"),
            ("workers/stock/cases.json", "{}"),
            (
                "worker-clients/go/go.mod",
                "// iii:generated\nmodule worker-clients\n",
            ),
            ("worker-clients/go/state/state.go", "package state\n"),
            ("worker-clients/javascript/state.js", ""),
        ] {
            let path = project.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut req = request("stock", "go", Some("binary"), true);
        req.folder = folder.clone();
        req.library = Some(ProjectLibrary {
            project: project.clone(),
            folder: project.join("worker-clients"),
        });
        let temp = dir.path().join("t");
        let plan = plan_with(LINUX_X86, &req, &temp, &|path| path.is_file()).unwrap();
        prepare(&plan, &folder).await.unwrap();
        let root = go_place(&plan.build, &project);
        let names = |dir: &Path| -> Vec<String> {
            source_files(dir)
                .unwrap()
                .iter()
                .map(|f| f.strip_prefix(dir).unwrap().display().to_string())
                .collect()
        };
        assert_eq!(
            names(&root),
            [
                "worker-clients/go/go.mod",
                "worker-clients/go/state/state.go",
                "workers/stock/go.mod",
                "workers/stock/main.go",
                "workers/stock/zz_iii_fx_coverage.go",
            ]
        );
        // A project with no Go library: the copy of the source alone.
        fs::remove_dir_all(project.join("worker-clients/go")).unwrap();
        fs::remove_dir_all(&temp).unwrap();
        prepare(&plan, &folder).await.unwrap();
        assert_eq!(names(&root).len(), 3);
        assert!(!root.join("worker-clients").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_keeps_its_place_with_a_linked_library() {
        // `p/worker-clients` links to `shared/clients`. The check gives the
        // canonical folders, as `clients::library_of` makes them.
        let dir = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(dir.path()).unwrap();
        for (file, text) in [
            ("p/workers/stock/go.mod", "module stock\n"),
            ("p/workers/stock/main.go", "package main\n"),
            (
                "shared/clients/go/go.mod",
                "// iii:generated\nmodule worker-clients\n",
            ),
            ("shared/clients/go/state/state.go", "package state\n"),
        ] {
            let path = top.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let project = top.join("p");
        std::os::unix::fs::symlink(top.join("shared/clients"), project.join("worker-clients"))
            .unwrap();
        let folder = project.join("workers/stock");
        let mut req = request("stock", "go", Some("binary"), true);
        req.folder = folder.clone();
        req.library = Some(ProjectLibrary {
            project: project.clone(),
            folder: fs::canonicalize(project.join("worker-clients")).unwrap(),
        });
        let temp = top.join("t");
        let plan = plan_with(LINUX_X86, &req, &temp, &|path| path.is_file()).unwrap();
        prepare(&plan, &folder).await.unwrap();
        let root = go_place(&plan.build, &project);
        for file in [
            "workers/stock/main.go",
            "workers/stock/zz_iii_fx_coverage.go",
            "worker-clients/go/go.mod",
            "worker-clients/go/state/state.go",
        ] {
            assert!(root.join(file).is_file(), "{file}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_beside_the_manifest_is_not_built() {
        let dep = request("tool", "rust", Some("binary"), false);
        let plan = plan_of(LINUX_X86, &dep, &["/w/tool/tool"]).unwrap();
        assert_eq!(plan.kind, Kind::Binary);
        assert!(plan.steps.is_empty() && plan.needs.is_empty());
        assert_eq!(plan.binary, Some(PathBuf::from("/w/tool/tool")));

        let missing = plan_of(LINUX_X86, &dep, &[]).unwrap_err();
        assert!(missing.contains("/w/tool/tool is not there"), "{missing}");

        // Coverage needs the source.
        let target = request("tool", "rust", Some("binary"), true);
        let error = plan_of(LINUX_X86, &target, &["/w/tool/tool"]).unwrap_err();
        assert!(error.contains("needs its source"), "{error}");

        // A path under the folder, as the planner takes it.
        let mut sub = dep.clone();
        sub.bin = Some("bin/tool".to_string());
        let plan = plan_of(LINUX_X86, &sub, &["/w/tool/bin/tool"]).unwrap();
        assert_eq!(plan.binary, Some(PathBuf::from("/w/tool/bin/tool")));
        for bin in ["../tool", "/usr/bin/tool", "bin/../../tool", "", "."] {
            sub.bin = Some(bin.to_string());
            let error = plan_of(LINUX_X86, &sub, &["/w/tool/tool"]).unwrap_err();
            assert!(
                error.contains("not a path in the folder"),
                "{bin:?}: {error}"
            );
        }
    }

    #[test]
    fn a_compiled_binary_has_a_plain_name() {
        let mut req = request("state", "rust", Some("binary"), false);
        req.bin = Some("bin/state".to_string());
        let error = plan_of(LINUX_X86, &req, &["/w/state/Cargo.toml"]).unwrap_err();
        assert!(error.contains("not a plain file name"), "{error}");
    }

    #[test]
    fn source_workers_have_no_build() {
        for (language, files, tool) in [
            ("javascript", &[][..], Tool::V8),
            ("typescript", &[][..], Tool::V8),
            ("python", &[][..], Tool::CoveragePy),
            ("", &["/w/x/package.json"][..], Tool::V8),
            ("", &[][..], Tool::CoveragePy),
        ] {
            let target = plan_of(ARM, &request("x", language, None, true), files).unwrap();
            assert_eq!((target.kind, target.tool), (Kind::Source, Some(tool)));
            assert!(target.steps.is_empty() && target.needs.is_empty() && target.dirs.is_empty());
            let dep = plan_of(ARM, &request("x", language, None, false), files).unwrap();
            assert_eq!(dep.tool, None);
        }
        let ruby = plan_of(LINUX_X86, &request("x", "ruby", None, true), &[]).unwrap_err();
        assert!(ruby.contains("source in `ruby`"), "{ruby}");
        // Rust with no `deploy: binary` is not a program.
        let rust = plan_of(LINUX_X86, &request("x", "rust", None, true), &[]).unwrap_err();
        assert!(rust.contains("source in `rust`"), "{rust}");
    }

    #[test]
    fn names_are_plain_and_a_binary_has_a_bin() {
        for name in ["", ".", "..", "a/b", "a\\b"] {
            let mut req = request("x", "python", None, false);
            req.name = name.to_string();
            assert!(plan_of(LINUX_X86, &req, &[]).is_err(), "{name:?}");
        }
        let mut req = request("x", "go", Some("binary"), true);
        req.bin = Some("../x".to_string());
        assert!(plan_of(LINUX_X86, &req, &["/w/x/go.mod"]).is_err());
        req.bin = None;
        let error = plan_of(LINUX_X86, &req, &["/w/x/go.mod"]).unwrap_err();
        assert!(error.contains("has no `bin`"), "{error}");
    }

    #[test]
    fn a_percent_in_the_name_is_refused_for_rust_coverage() {
        let req = request("st%te", "rust", Some("binary"), true);
        let exists = |path: &Path| path == Path::new("/w/st%te/Cargo.toml");
        let error = plan_with(LINUX_X86, &req, Path::new("/t"), &exists).unwrap_err();
        assert!(error.contains("`%`"), "{error}");
        // The folder of the check is the host's: the build is in the VM.
        let req = request("state", "rust", Some("binary"), true);
        let exists = |path: &Path| path == Path::new("/w/state/Cargo.toml");
        assert!(plan_with(LINUX_X86, &req, Path::new("/t/50%"), &exists).is_ok());
        let dep = request("st%te", "rust", Some("binary"), false);
        let exists = |path: &Path| path == Path::new("/w/st%te/Cargo.toml");
        assert!(plan_with(LINUX_X86, &dep, Path::new("/t"), &exists).is_ok());
    }

    #[test]
    fn every_cargo_step_is_locked() {
        for host in [LINUX_X86, ARM] {
            for coverage in [true, false] {
                let req = request("state", "rust", Some("binary"), coverage);
                let plan = plan_of(host, &req, &["/w/state/Cargo.toml"]).unwrap();
                let cargo = plan.steps.last().unwrap();
                assert!(cargo.args[0].starts_with("cargo"), "{:?}", cargo.args);
                assert!(cargo.args.contains(&"--locked".to_string()));
            }
        }
    }

    #[test]
    fn a_locked_failure_names_the_fix() {
        let step = Command {
            args: strings(&["cargo", "build", "--release", "--locked", "--bin", "w"]),
            cwd: PathBuf::from("/w/x"),
            env: Vec::new(),
            stdout: None,
        };
        let tail = "error: the lock file /w/x/Cargo.lock needs to be updated but --locked was passed to prevent this";
        let message = lock_message(&step, tail).unwrap();
        assert!(
            message.contains("Commit an up-to-date Cargo.lock"),
            "{message}"
        );
        assert!(message.contains("in /w/x writes it"), "{message}");
        assert_eq!(lock_message(&step, "error: could not compile `w`"), None);
        let go = Command {
            args: strings(&["go", "build"]),
            ..step
        };
        assert_eq!(lock_message(&go, tail), None);
    }

    /// Lines of `cargo build --message-format=json-render-diagnostics`: a build
    /// script, a library, then the binary in the folder of a `build.target`.
    const CARGO_MESSAGES: &str = r#"{"reason":"build-script-executed","package_id":"path+file:///w/state#0.1.0","out_dir":"/t/target/x86_64-unknown-linux-gnu/release/build/state-1/out"}
{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0","target":{"kind":["lib"],"crate_types":["lib"],"name":"serde","src_path":"/r/serde/src/lib.rs"},"filenames":["/t/target/x86_64-unknown-linux-gnu/release/deps/libserde-1.rlib"],"executable":null,"fresh":false}
not json: a line of a tool
{"reason":"compiler-artifact","package_id":"path+file:///w/state#0.1.0","target":{"kind":["lib"],"crate_types":["lib"],"name":"state","src_path":"/w/state/src/lib.rs"},"filenames":["/t/target/x86_64-unknown-linux-gnu/release/deps/libstate-2.rlib"],"executable":null,"fresh":false}
{"reason":"compiler-artifact","package_id":"path+file:///w/state#0.1.0","target":{"kind":["bin"],"crate_types":["bin"],"name":"state","src_path":"/w/state/src/main.rs"},"filenames":["/t/target/x86_64-unknown-linux-gnu/release/state"],"executable":"/t/target/x86_64-unknown-linux-gnu/release/state","fresh":false}
{"reason":"build-finished","success":true}
"#;

    #[test]
    fn the_program_is_where_cargo_says() {
        assert_eq!(
            executable_of(CARGO_MESSAGES, "state"),
            Some(PathBuf::from(
                "/t/target/x86_64-unknown-linux-gnu/release/state"
            ))
        );
        // The library of the same name is not the program; no other binary is.
        assert_eq!(executable_of(CARGO_MESSAGES, "serde"), None);
        assert_eq!(executable_of(CARGO_MESSAGES, "other"), None);
        assert_eq!(executable_of("", "state"), None);
    }

    #[test]
    fn elf_arch_reads_the_machine() {
        let mut head = [0u8; 20];
        head[..6].copy_from_slice(b"\x7fELF\x02\x01");
        head[18] = 0x3e;
        assert_eq!(elf_arch(&head), Some(Arch::X86_64));
        head[18] = 0xb7;
        assert_eq!(elf_arch(&head), Some(Arch::Aarch64));
        head[18] = 0x28; // 32-bit ARM
        assert_eq!(elf_arch(&head), None);
        head[18] = 0xb7;
        head[4] = 1; // 32 bits
        assert_eq!(elf_arch(&head), None);
        assert_eq!(elf_arch(b"\xcf\xfa\xed\xfe"), None); // Mach-O
    }

    #[test]
    fn the_message_of_missing_tools_names_each_one() {
        let empty = tempfile::tempdir().unwrap();
        let path = empty.path().as_os_str();
        let missing: Vec<String> = ["go", "make"]
            .iter()
            .filter(|program| on_path(program, Some(path)).is_none())
            .map(|program| format!("`{program}`: {}", hint(program)))
            .collect();
        let message = tools_message("stock", &missing);
        assert_eq!(
            message,
            "cannot build `stock` for the VM. Missing on the host:\n  \
             - `go`: Go, from https://go.dev/dl\n  \
             - `make`: a tool of the build"
        );
        assert_eq!(on_path("go", None), None);
    }

    #[cfg(unix)]
    #[test]
    fn on_path_finds_an_executable_file_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        let path = dir.path().as_os_str();
        assert_eq!(on_path("tool", Some(path)), None);
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(on_path("tool", Some(path)), Some(tool));
        fs::create_dir(dir.path().join("folder")).unwrap();
        assert_eq!(on_path("folder", Some(path)), None);
    }

    #[cfg(unix)]
    #[test]
    fn source_files_leave_out_the_files_of_the_check_and_sort_by_parts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for file in [
            "worker.py",
            "a-b.py",
            "a/b.py",
            ".env",
            "cases.json",
            "sub/interface.json",
            "node_modules/x/index.js",
            "sub/target/out",
            "__pycache__/w.pyc",
            ".git/HEAD",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, file).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("a"), root.join("link-dir")).unwrap();
            std::os::unix::fs::symlink(root.join("worker.py"), root.join("link.py")).unwrap();
        }
        let files: Vec<String> = source_files(root)
            .unwrap()
            .iter()
            .map(|f| f.strip_prefix(root).unwrap().display().to_string())
            .collect();
        let mut expected = vec![".env", "a/b.py", "a-b.py"];
        if cfg!(unix) {
            expected.push("link.py");
        }
        expected.push("worker.py");
        assert_eq!(files, expected);
    }

    #[tokio::test]
    async fn the_go_copy_is_made_new() {
        let dir = tempfile::tempdir().unwrap();
        let from = fs::canonicalize(dir.path()).unwrap().join("w");
        fs::create_dir_all(from.join("pkg")).unwrap();
        fs::write(from.join("go.mod"), "module w\n").unwrap();
        fs::write(from.join("pkg/a.go"), "package pkg\n").unwrap();
        fs::write(from.join("cases.json"), "{}").unwrap();
        let mut req = request("w", "go", Some("binary"), false);
        req.folder = from.clone();
        let plan = plan(LINUX_X86, &req, &dir.path().join("t")).unwrap();
        let to = plan.copy.clone().unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join("old.go"), "").unwrap();
        prepare(&plan, &from).await.unwrap();
        let copied: Vec<PathBuf> = source_files(&to)
            .unwrap()
            .iter()
            .map(|f| f.strip_prefix(&to).unwrap().to_path_buf())
            .collect();
        assert_eq!(copied, [PathBuf::from("go.mod"), PathBuf::from("pkg/a.go")]);
    }

    /// The coverage of a Go file with a `//line` directive has the lines of the file: only the copy
    /// of a build with coverage changes.
    #[tokio::test]
    async fn the_go_copy_has_no_line_directive_with_coverage() {
        let text = "package w\n\n//line other.go:7\nfunc W() {}\n";
        for coverage in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let from = fs::canonicalize(dir.path()).unwrap().join("w");
            fs::create_dir_all(&from).unwrap();
            fs::write(from.join("go.mod"), "module w\n").unwrap();
            fs::write(from.join("w.go"), text).unwrap();
            let mut req = request("w", "go", Some("binary"), coverage);
            req.folder = from.clone();
            let plan = plan(LINUX_X86, &req, &dir.path().join("t")).unwrap();
            prepare(&plan, &from).await.unwrap();
            let copy = fs::read_to_string(plan.copy.unwrap().join("w.go")).unwrap();
            let own = if coverage { "//Line" } else { "//line" };
            assert_eq!(copy, text.replace("//line", own));
            assert_eq!(fs::read_to_string(from.join("w.go")).unwrap(), text);
        }
    }

    /// A relative path of a `go.mod` and of a `go.work` has its folder in the copy, and an
    /// absolute one goes to the copy too: go reads no file that the gate did not pass.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_has_the_local_modules_of_the_build() {
        let dir = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(dir.path()).unwrap();
        let far = top.join("far");
        let write = |file: &str, text: &str| {
            let path = top.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("repo/.git/HEAD", "");
        write("repo/.hg/hgrc", "");
        write("repo/.gitignore", "go.work\n");
        write(
            "repo/go.work",
            "go 1.22\nuse (\n\t./w // the worker\n\t\"./used\"\n\t../far\n)\nreplace a => `./a`\n",
        );
        write("repo/go.work.sum", "sum");
        write(
            "repo/w/go.mod",
            &format!(
                "module w\nreplace(\n b v1.0.0 => ../b\n c => {}\n)\nreplace d => x.dev/d v1.0.0\n\
                 // replace e => ../e\n",
                far.display()
            ),
        );
        write("repo/w/main.go", "package main\n");
        write("repo/used/.git/config", "");
        write("repo/used/go.mod", "module used\nreplace f => ../f\n");
        // Go does not read the `replace` of a dependency.
        write("repo/b/go.mod", "module b\nreplace e => ../e\n");
        for module in ["a", "e", "f"] {
            write(&format!("repo/{module}/go.mod"), "module x\n");
        }
        write("far/go.mod", "module c\n");
        write("far/c.go", "package c\n");
        write("secret/s.go", "package c // TOP-SECRET\n");
        std::os::unix::fs::symlink("../secret/s.go", far.join("s.go")).unwrap();
        std::os::unix::fs::symlink("../../secret/s.go", top.join("repo/w/s.go")).unwrap();
        for coverage in [true, false] {
            let mut req = request("w", "go", Some("binary"), coverage);
            req.folder = top.join("repo/w");
            let plan = plan(LINUX_X86, &req, &top.join("check")).unwrap();
            let refused = prepare(&plan, &req.folder).await.unwrap();
            let root = go_place(&plan.build, &top);
            let mut files: Vec<String> = Vec::new();
            for file in source_files(&root).unwrap() {
                let text = fs::read_to_string(&file).unwrap();
                assert!(!text.contains("TOP-SECRET"), "{file:?}");
                files.push(relative(&root, &file));
            }
            files.retain(|file| !file.ends_with("zz_iii_fx_coverage.go"));
            assert_eq!(
                files,
                [
                    "far/c.go",
                    "far/go.mod",
                    "repo/a/go.mod",
                    "repo/b/go.mod",
                    "repo/f/go.mod",
                    "repo/go.work",
                    "repo/go.work.sum",
                    "repo/used/go.mod",
                    "repo/w/go.mod",
                    "repo/w/main.go",
                ]
            );
            assert!(!root.join("repo/used/.git").exists());
            // `w` names `far` as a dependency: that does not make it a module of the workspace.
            assert_eq!(
                fs::read_to_string(root.join("repo/go.work")).unwrap(),
                "go 1.22\nuse (\n\t./w // the worker\n\t\"./used\"\n\n)\nreplace a => `./a`\n"
            );
            let work = path_text(&root.join("repo/go.work"));
            assert_eq!(plan.steps[0].env, step_env(&work, "amd64"));
            let manifest = fs::read_to_string(root.join("repo/w/go.mod")).unwrap();
            let copy = root.join("far");
            assert!(
                manifest.contains(&format!(" c => {copy:?}\n")),
                "{manifest}"
            );
            let refused: Vec<(&str, &str, bool)> = refused
                .iter()
                .map(|one| (one.literal.as_str(), one.why.as_str(), one.error))
                .collect();
            assert_eq!(
                refused,
                [
                    ("../../far", "it is out of the repository", true),
                    ("s.go", "it is out of the repository", true),
                    (
                        "s.go",
                        "the project has no `.git`, so its root is not known",
                        true
                    ),
                ]
            );
        }
    }

    /// The copy of the `go.work` has only the modules that the gate takes, in each form of `use`.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_has_no_refused_module_in_its_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(dir.path()).unwrap();
        let far = top.join("far");
        let up = format!("{}{}", "../".repeat(64), &path_text(&far)[1..]);
        let work = format!(
            "go 1.22\nuse ./w\nuse ../far // use\n use\t\"../far\"\nuse (\n\t{} // far\n\t{up}\n)\n\
             replace x.dev/far => ../far\nuse ../far",
            far.display()
        );
        for (file, text) in [
            ("repo/.git/HEAD", ""),
            ("repo/go.work", &work),
            ("repo/w/go.mod", "module w\n"),
            ("far/go.mod", "module x.dev/far\n"),
        ] {
            let path = top.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut req = request("w", "go", Some("binary"), false);
        req.folder = top.join("repo/w");
        let plan = plan(LINUX_X86, &req, &top.join("check")).unwrap();
        let refused = prepare(&plan, &req.folder).await.unwrap();
        assert!(refused.iter().any(|one| one.error && one.path == far));
        let root = go_place(&plan.build, &top);
        assert!(root.join("far/go.mod").is_file());
        assert_eq!(
            fs::read_to_string(root.join("repo/go.work")).unwrap(),
            "go 1.22\nuse ./w\n\n\nuse (\n\n\n)\nreplace x.dev/far => ../far\n"
        );
    }

    /// `go mod vendor` made it, and the project does not commit it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_has_an_ignored_vendor_folder() {
        let dir = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(dir.path()).unwrap();
        let vendored = [
            "vendor/modules.txt",
            "vendor/x.dev/m/asm.h",
            "vendor/x.dev/m/asm.s",
            "vendor/x.dev/m/m.go",
        ];
        let others = [
            "vendor/.env",
            "vendor/x.dev/m/LICENSE",
            "vendor/x.dev/m/modules.txt",
            "asm.s",
            "modules.txt",
        ];
        for file in [".git/HEAD", "go.mod", "main.go"]
            .iter()
            .chain(&vendored)
            .chain(&others)
        {
            let path = top.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let rules = "vendor/\n/asm.s\n/modules.txt\n";
        fs::write(top.join(".gitignore"), rules).unwrap();
        let mut req = request("w", "go", Some("binary"), false);
        req.folder = top.clone();
        let check = tempfile::tempdir().unwrap();
        let plan = plan(LINUX_X86, &req, check.path()).unwrap();
        prepare(&plan, &req.folder).await.unwrap();
        let root = go_place(&plan.build, &top);
        for file in vendored {
            assert!(root.join(file).is_file(), "{file}");
        }
        for file in others {
            assert!(!root.join(file).exists(), "{file}");
        }
    }

    /// Each path of a manifest of the copy is in the copy: go reads no folder of the host.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_names_no_folder_of_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(dir.path()).unwrap();
        let write = |file: &str, text: &str| {
            let path = top.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("repo/.git/HEAD", "");
        write("repo/w/main.go", "package main\n");
        for module in ["lib", "lib-2", "with space", "up", "used"] {
            write(&format!("repo/{module}/go.mod"), "module m\n");
        }
        // More `..` than the place of the copy has folders.
        let up = format!("{}{}", "../".repeat(64), &path_text(&top)[1..]);
        let top_text = path_text(&top);
        write(
            "repo/w/go.mod",
            &format!(
                "module w\n\nreplace a => {top_text}/repo/lib // {top_text}/repo/lib\n\
                 replace a2 => {top_text}/repo/lib-2\nreplace b => ../lib\n\
                 replace c => \"{top_text}/repo/with space\"\nexclude ()\nreplace d => {up}/repo/up\n"
            ),
        );
        write(
            "repo/go.work",
            &format!("go 1.22\n\nuse (\n\t./w\n\t{up}/repo/used\n)\n"),
        );
        let mut req = request("w", "go", Some("binary"), false);
        req.folder = top.join("repo/w");
        let plan = plan(LINUX_X86, &req, &top.join("check")).unwrap();
        assert_eq!(prepare(&plan, &req.folder).await.unwrap(), []);
        let root = go_place(&plan.build, &top).join("repo");
        let read = |file: &str| fs::read_to_string(root.join(file)).unwrap();
        assert_eq!(
            read("w/go.mod"),
            format!(
                "module w\n\nreplace a => {:?} // {top_text}/repo/lib\nreplace a2 => {:?}\n\
                 replace b => ../lib\nreplace c => {:?}\nexclude ()\nreplace d => {:?}\n",
                root.join("lib"),
                root.join("lib-2"),
                root.join("with space"),
                root.join("up"),
            )
        );
        let used = root.join("used");
        assert_eq!(
            read("go.work"),
            format!("go 1.22\n\nuse (\n\t./w\n\t{used:?}\n)\n")
        );
        for module in ["lib", "lib-2", "with space", "up", "used"] {
            assert!(root.join(module).join("go.mod").is_file(), "{module}");
        }

        // The text is not the path that go reads.
        write(
            "repo/w/go.mod",
            &format!("module w\n\nreplace a => \"\\x2f{}\"\n", &top_text[1..]),
        );
        let error = prepare(&plan, &req.folder).await.unwrap_err();
        assert!(
            error.ends_with("w/go.mod:3: the path of a module has a `\\`"),
            "{error}"
        );
    }

    /// The program of a worker with no source.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bin_that_links_out_of_the_project_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(dir.path()).unwrap();
        for (file, text) in [
            ("repo/.git/HEAD", ""),
            ("repo/w/own", "OWN"),
            ("secret", "TOP-SECRET"),
        ] {
            let path = top.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        std::os::unix::fs::symlink("../../secret", top.join("repo/w/out")).unwrap();
        std::os::unix::fs::symlink("own", top.join("repo/w/in")).unwrap();
        for (bin, good) in [("own", true), ("in", true), ("out", false)] {
            let mut req = request("w", "rust", Some("binary"), false);
            req.folder = top.join("repo/w");
            req.bin = Some(bin.into());
            let built = build(LINUX_X86, &req, &top.join("check")).await;
            match built {
                Ok(built) => {
                    assert!(good, "{bin}");
                    built.gate.open(&built.files[0]).unwrap();
                }
                Err(error) => {
                    assert!(!good, "{bin}: {error}");
                    assert!(
                        error
                            .message
                            .ends_with("w/out: it is out of the repository.")
                    );
                }
            }
        }
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        fs::write(&log, text).unwrap();
        let tail = tail(&log);
        assert!(
            tail.starts_with("line 11\n") && tail.ends_with("line 30"),
            "{tail}"
        );
        assert_eq!(super::tail(&dir.path().join("none")), "");
    }

    #[test]
    fn the_build_can_run_on_a_spawned_task() {
        fn send<T: Send>(_: &T) {}
        let req = Request::default();
        send(&build(LINUX_X86, &req, Path::new("/t")));
    }

    #[tokio::test]
    async fn a_source_worker_gives_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("audit");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("worker.py"), "").unwrap();
        fs::write(folder.join("cases.json"), "{}").unwrap();
        let temp = dir.path().join("check");
        let req = Request {
            name: "audit".to_string(),
            folder: folder.clone(),
            language: Some("python".to_string()),
            coverage: true,
            ..Request::default()
        };
        let built = build(LINUX_X86, &req, &temp).await.unwrap();
        assert_eq!(built.kind, Kind::Source);
        assert_eq!(built.root, folder);
        assert_eq!(built.files, [folder.join("worker.py")]);
        assert_eq!(built.binary, None);
        assert_eq!(
            built.coverage,
            Some(Coverage {
                tool: Tool::CoveragePy,
                folder,
                binary: None,
                toolchain: None,
                build_files: Vec::new(),
            })
        );
        assert_eq!(built.log, temp.join("logs/build-audit.log"));
        assert!(built.log.is_file());
    }

    #[tokio::test]
    async fn a_refused_build_writes_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let req = Request {
            name: "x".to_string(),
            folder: dir.path().to_path_buf(),
            language: Some("ruby".to_string()),
            ..Request::default()
        };
        let error = build(LINUX_X86, &req, dir.path()).await.unwrap_err();
        assert_eq!(error.kind, BuildErrorKind::Worker);
        assert_eq!(error.log, Some(dir.path().join("logs/build-x.log")));
        assert!(error.tail.contains("source in `ruby`"), "{}", error.tail);

        let bad = Request {
            name: "../x".to_string(),
            ..req
        };
        let error = build(LINUX_X86, &bad, dir.path()).await.unwrap_err();
        assert_eq!((error.kind, error.log), (BuildErrorKind::Worker, None));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_step_gives_the_tail_of_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::create(dir.path(), "w").unwrap();
        let step = Command {
            args: strings(&["/bin/sh", "-c", "echo out; echo \"$X\" >&2; exit 3"]),
            cwd: dir.path().to_path_buf(),
            env: env(&[("X", "err")]),
            stdout: None,
        };
        let message = log.run(&step, &BuildEnv::default()).await.unwrap_err();
        assert!(message.starts_with("`/bin/sh -c` failed"), "{message}");
        let error = log.error(BuildErrorKind::Failed, message);
        let text = fs::read_to_string(&log.path).unwrap();
        assert!(text.starts_with(&format!(
            "$ cd {} && X=err /bin/sh -c",
            dir.path().display()
        )));
        assert!(
            error.tail.contains("out\nerr\n`/bin/sh -c` failed"),
            "{}",
            error.tail
        );
    }

    /// Cargo gives `CARGO_PKG_NAME` to this test: a variable of the daemon that no list names.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_step_on_the_host_gets_the_named_variables_only() {
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let dir = tempfile::tempdir().unwrap();
        let log = Log::create(dir.path(), "w").unwrap();
        let step = Command {
            args: strings(&[
                "/bin/sh",
                "-c",
                "echo \"[$CARGO_PKG_NAME] [$GOOS] [${PATH:+path}]\"",
            ]),
            cwd: dir.path().to_path_buf(),
            env: env(&[("GOOS", "linux")]),
            stdout: None,
        };
        log.run(&step, &go_env(std::env::vars_os())).await.unwrap();
        let text = fs::read_to_string(&log.path).unwrap();
        assert!(text.ends_with("\n[] [linux] [path]\n"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_step_with_its_own_stdout_keeps_its_errors_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::create(dir.path(), "w").unwrap();
        let messages = dir.path().join("cargo-messages.json");
        let step = Command {
            args: strings(&["/bin/sh", "-c", "echo '{\"a\":1}'; echo warning >&2"]),
            cwd: dir.path().to_path_buf(),
            env: Vec::new(),
            stdout: Some(messages.clone()),
        };
        log.run(&step, &BuildEnv::default()).await.unwrap();
        assert_eq!(fs::read_to_string(&messages).unwrap(), "{\"a\":1}\n");
        let text = fs::read_to_string(&log.path).unwrap();
        assert!(
            text.ends_with(&format!("> {}\nwarning\n", messages.display())),
            "{text}"
        );
        // No program in the messages: an error that names the file.
        let error = reported(&messages, "state").unwrap_err();
        assert!(error.contains("cargo named no program `state`"), "{error}");
    }

    /// The future of a step, dropped while it runs, kills the step's group.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_step_kills_its_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::create(dir.path(), "w").unwrap();
        let pid_file = dir.path().join("pid");
        let step = Command {
            args: strings(&[
                "/bin/sh",
                "-c",
                &format!("sleep 60 & echo $! > '{}'; wait", pid_file.display()),
            ]),
            cwd: dir.path().to_path_buf(),
            env: Vec::new(),
            stdout: None,
        };
        let env = BuildEnv::default();
        let run = log.run(&step, &env);
        let wait_pid = async {
            loop {
                if let Some(pid) = fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|text| text.trim().parse::<i32>().ok())
                {
                    return pid;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let pid = tokio::select! {
            _ = run => panic!("the step ended"),
            pid = wait_pid => pid,
        };
        // `run` is dropped here: the grandchild `sleep` goes too.
        let gone = async {
            while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), gone)
            .await
            .expect("the sleep of the dropped step still runs");
    }
}
