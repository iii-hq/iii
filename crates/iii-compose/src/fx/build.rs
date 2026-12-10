// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The host build of a worker for the Linux of the VM.
//!
//! ```text
//!  worker                       host build                                     to /work
//!  rust, deploy: binary         cargo rustc --release --bin <bin> + coverage    the binary
//!                               (no coverage: cargo build --release --bin <bin>)
//!  go, deploy: binary           go build -cover, in a copy of the source        the binary
//!                               (no coverage: go build, in the folder)
//!  deploy: binary, no source    none: the binary beside the manifest            the binary
//!  javascript, typescript,      none                                            the source files
//!  python
//! ```
//!
//! Linux builds for its own arch with the host tools, as validate.py. A Mac
//! (Apple Silicon) builds for aarch64 Linux: Rust with `cargo-zigbuild` and
//! `zig cc`, Go with `GOOS` and `GOARCH`. The worker's folder does not change:
//! the build writes under the folder of the check.
//!
//! ```text
//!  <temp>/build/<name>/            coverage.c, coverage.o, rustc-coverage, the Go binary
//!                                  Mac: rustc-cross, cross-linker (the link through zig cc)
//!                      target/     CARGO_TARGET_DIR
//!                      profiles/   LLVM_PROFILE_FILE of the instrumented build scripts
//!                      src/        the copy of the Go source, with no library
//!                      root/<path of the worker in the project>/  the copy of the Go
//!                      root/worker-clients/go/                    source, and the
//!                                  library at its place: a relative `replace` resolves
//!  <temp>/logs/build-<name>.log    the output of each step
//! ```
//!
//! Cancel: drop the future of [`build`]. The step that runs is killed with
//! its process group; a blocking step (the LLVM tools, the Go copy) ends alone.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use iii_fx_coverage::{BuildAdditions, BuildFile, Cross, Tool, build_additions_for, llvm_tools};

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

/// The oldest glibc that a Mac build links against. The `node` image (Debian)
/// has a newer one; cargo-zigbuild alone would take 2.17.
const GLIBC_FLOOR: &str = "2.28";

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

/// How the host builds for the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toolchain {
    /// Linux: the host's `cargo`, `cc` and `go`, for its own arch.
    Native,
    /// Mac: `cargo-zigbuild` and `zig cc` for Rust.
    Zig,
}

/// The host of the build, and the arch of its VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Host {
    pub guest: Arch,
    pub toolchain: Toolchain,
}

impl Host {
    /// The host of this process.
    pub fn current() -> Result<Host, BuildError> {
        Host::of(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// `os` and `arch` as in [`std::env::consts`]. An error: the host has no VM.
    pub fn of(os: &str, arch: &str) -> Result<Host, BuildError> {
        let host = |guest, toolchain| Ok(Host { guest, toolchain });
        match (os, arch) {
            ("linux", "x86_64") => host(Arch::X86_64, Toolchain::Native),
            ("linux", "aarch64") => host(Arch::Aarch64, Toolchain::Native),
            ("macos", "aarch64") => host(Arch::Aarch64, Toolchain::Zig),
            ("macos", _) => Err(BuildError::no_guest(
                "an Intel Mac has no VM for the check: the sandbox needs a Mac with Apple Silicon",
            )),
            _ => Err(BuildError::no_guest(&format!(
                "{os} on {arch} has no VM for the check: the sandbox needs Linux with KVM, or a Mac with Apple Silicon"
            ))),
        }
    }

    fn cross(self) -> Option<Cross> {
        match self.toolchain {
            Toolchain::Native => None,
            // cargo-zigbuild gives cargo the triple without the floor, so the
            // output stays in target/<triple>.
            Toolchain::Zig => Some(Cross {
                cargo: "cargo-zigbuild".to_string(),
                target: format!("{}.{GLIBC_FLOOR}", self.guest.triple()),
                triple: self.guest.triple().to_string(),
                cc: vec![
                    "zig".to_string(),
                    "cc".to_string(),
                    "-target".to_string(),
                    format!("{}-linux-gnu.{GLIBC_FLOOR}", self.guest.as_str()),
                ],
            }),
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
    /// The Rust std of a target, in the Rust of the worker.
    Target(String),
    /// The LLVM tools of the Rust of the worker.
    LlvmTools,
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

/// The build of one worker, before it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub kind: Kind,
    pub tool: Option<Tool>,
    pub needs: Vec<Need>,
    /// The folder of this build, under the folder of the check.
    pub build: PathBuf,
    /// Folders to make, in order.
    pub dirs: Vec<PathBuf>,
    /// Go with coverage: the source is copied into this folder.
    pub copy: Option<PathBuf>,
    /// Go with coverage and a library: `worker-clients/go`, and its copy
    /// beside the copy of the source, at the same relative place.
    pub library: Option<(PathBuf, PathBuf)>,
    /// Go with coverage and a library, when the copy cannot keep the place of
    /// the worker in the project: why, for the message of a failed step.
    pub lost_place: Option<String>,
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
}

/// What the read of the coverage needs ([`iii_fx_coverage::HostCoverage::new`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    pub tool: Tool,
    /// The worker's folder: the paths of its coverage are relative to it.
    pub folder: PathBuf,
    /// Rust: the binary whose coverage map `llvm-cov` reads.
    pub binary: Option<PathBuf>,
    /// Rust: the LLVM tools of the worker's Rust.
    pub llvm_tools: Option<PathBuf>,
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

fn plan_with(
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
        lost_place: None,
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
            rust(&mut plan, host, request, bin)?;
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

fn rust(plan: &mut Plan, host: Host, request: &Request, bin: &str) -> Result<(), String> {
    let cross = host.cross();
    plan.kind = Kind::Rust;
    plan.needs.push(Need::Program("cargo"));
    if let Some(cross) = &cross {
        plan.needs.extend([
            Need::Program("cargo-zigbuild"),
            Need::Program("zig"),
            Need::Target(cross.triple.clone()),
        ]);
    }
    let build = plan.build.clone();
    plan.dirs.push(build.clone());
    // A `build.target` in the worker's cargo config moves the program: cargo names its place.
    let messages = build.join("cargo-messages.json");
    plan.messages = Some(messages.clone());
    // Known limit: the target folder is new for each check, so each build is cold.
    if !request.coverage {
        let target = build.join("target");
        let mut args = vec![
            cross.as_ref().map_or("cargo", |c| &c.cargo).to_string(),
            "build".to_string(),
            "--release".to_string(),
        ];
        let mut release = target.clone();
        if let Some(cross) = &cross {
            args.extend(["--target".to_string(), cross.target.clone()]);
            release.push(&cross.triple);
        }
        args.extend(["--locked", MESSAGE_FORMAT].map(str::to_string));
        args.extend(request.feature_options());
        args.extend(["--bin", bin].map(str::to_string));
        plan.steps.push(Command {
            args,
            cwd: request.folder.clone(),
            env: vec![("CARGO_TARGET_DIR".to_string(), path_text(&target))],
            stdout: Some(messages),
        });
        plan.binary = Some(release.join("release").join(bin));
        return Ok(());
    }
    // LLVM_PROFILE_FILE reads `%` as a pattern.
    if build.to_string_lossy().contains('%') {
        return Err(format!(
            "the folder of the check {} holds a `%`, which LLVM_PROFILE_FILE reads as a pattern.",
            build.display()
        ));
    }
    if cross.is_none() {
        plan.needs.push(Need::Program("cc"));
    }
    plan.needs.push(Need::LlvmTools);
    plan.tool = Some(Tool::Llvm);
    let Some(BuildAdditions::Rust(additions)) =
        build_additions_for(Tool::Llvm, &build, bin, cross.as_ref())
    else {
        return Err("no Rust build additions".to_string());
    };
    let profiles = build.join("profiles");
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
    let mut env = additions.env.clone();
    env.push((
        "LLVM_PROFILE_FILE".to_string(),
        path_text(&profiles.join("%p.profraw")),
    ));
    let mut options = vec!["--locked".to_string(), MESSAGE_FORMAT.to_string()];
    options.extend(request.feature_options());
    plan.steps.push(Command {
        args: additions.command(&options),
        cwd: request.folder.clone(),
        env,
        stdout: Some(messages),
    });
    plan.binary = Some(additions.binary);
    Ok(())
}

fn go(plan: &mut Plan, host: Host, request: &Request, bin: &str) {
    let build = plan.build.clone();
    let binary = build.join(bin);
    plan.kind = Kind::Go;
    plan.needs.push(Need::Program("go"));
    plan.dirs.push(build.clone());
    let env = vec![
        ("CGO_ENABLED".to_string(), "0".to_string()),
        ("GOOS".to_string(), "linux".to_string()),
        ("GOARCH".to_string(), host.guest.goarch().to_string()),
    ];
    let additions = request
        .coverage
        .then(|| build_additions_for(Tool::GoCover, &build, bin, None))
        .flatten();
    if let Some(BuildAdditions::Go(additions)) = additions {
        // A copy of the source with one more file: the worker's folder does not change.
        // With the library, the copy and `worker-clients/go` keep their places in
        // the project. Known limit: another relative `replace` points outside it.
        let source = match &request.library {
            None => build.join("src"),
            Some(library) => match place_in(&request.folder, &library.project) {
                Some(place) => {
                    let root = build.join("root");
                    plan.library = Some((library.folder.join("go"), root.join(LIBRARY).join("go")));
                    root.join(place)
                }
                None => {
                    plan.lost_place = Some(format!(
                        "The copy for the coverage cannot keep the place of {} in the project {}: a relative `replace` to `{LIBRARY}/go` does not resolve in it.",
                        request.folder.display(),
                        library.project.display()
                    ));
                    build.join("src")
                }
            },
        };
        plan.tool = Some(Tool::GoCover);
        plan.copy = Some(source.clone());
        plan.files.push((source.clone(), additions.file.clone()));
        // `go build <flags> -o <binary> .`: the tags after `build`.
        let mut args = additions.command(&binary);
        args.splice(2..2, request.tag_options());
        plan.steps.push(Command {
            args,
            cwd: source,
            env,
            stdout: None,
        });
    } else {
        let mut args = vec!["go".to_string(), "build".to_string()];
        args.extend(request.tag_options());
        args.extend(["-o".to_string(), path_text(&binary), ".".to_string()]);
        plan.steps.push(Command {
            args,
            cwd: request.folder.clone(),
            env,
            stdout: None,
        });
    }
    plan.binary = Some(binary);
}

/// The place of a worker folder in its project, as plain parts. None for a
/// folder outside the project, or in its library.
fn place_in(folder: &Path, project: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let place = folder.strip_prefix(project).ok()?;
    let plain = place
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    (plain && !place.starts_with(LIBRARY)).then(|| place.to_path_buf())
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
pub async fn build(host: Host, request: &Request, temp: &Path) -> Result<Built, BuildError> {
    let log = Log::create(temp, &request.name)?;
    let plan = plan(host, request, temp).map_err(|m| log.error(BuildErrorKind::Worker, m))?;
    let llvm = preflight(&plan, request)
        .await
        .map_err(|m| log.error(BuildErrorKind::Tools, m))?;
    prepare(&plan, &request.folder)
        .await
        .map_err(|m| log.error(BuildErrorKind::Failed, m))?;
    for step in &plan.steps {
        if let Err(message) = log.run(step).await {
            let mut message = lock_message(step, &tail(&log.path)).unwrap_or(message);
            if let Some(lost) = &plan.lost_place {
                message = format!("{message} {lost}");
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
    let (root, files) = match &binary {
        Some(binary) => {
            if plan.kind != Kind::Binary {
                is_program_for(binary, host.guest)
                    .map_err(|m| log.error(BuildErrorKind::Failed, m))?;
            }
            let root = binary.parent().unwrap_or(Path::new("/")).to_path_buf();
            (root, vec![binary.clone()])
        }
        None => {
            let folder = request.folder.clone();
            let files = tokio::task::spawn_blocking(move || source_files(&folder))
                .await
                .map_err(|e| e.to_string())
                .and_then(|files| files.map_err(|e| e.to_string()))
                .map_err(|e| {
                    log.error(
                        BuildErrorKind::Failed,
                        format!("cannot list {}: {e}", request.folder.display()),
                    )
                })?;
            (request.folder.clone(), files)
        }
    };
    let coverage = plan.tool.map(|tool| Coverage {
        tool,
        folder: request.folder.clone(),
        binary: binary.clone().filter(|_| tool == Tool::Llvm),
        llvm_tools: llvm,
    });
    Ok(Built {
        kind: plan.kind,
        root,
        files,
        binary,
        coverage,
        log: log.path,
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
fn executable_of(messages: &str, bin: &str) -> Option<PathBuf> {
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

/// Checks each tool of `plan` on the host; the LLVM tools are added when the
/// worker's Rust has none. Gives the LLVM tools folder.
async fn preflight(plan: &Plan, request: &Request) -> Result<Option<PathBuf>, String> {
    let mut missing = Vec::new();
    let mut llvm = None;
    let path = std::env::var_os("PATH");
    for need in &plan.needs {
        match need {
            Need::Program(program) => {
                if on_path(program, path.as_deref()).is_none() {
                    missing.push(format!("`{program}`: {}", hint(program)));
                }
            }
            Need::Target(triple) => {
                if !has_target(&request.folder, triple).await {
                    missing.push(format!(
                        "the Rust target `{triple}`: run `rustup target add {triple}` in {}",
                        request.folder.display()
                    ));
                }
            }
            Need::LlvmTools => {
                let folder = request.folder.clone();
                match tokio::task::spawn_blocking(move || llvm_tools(&folder)).await {
                    Ok(Ok(tools)) => llvm = Some(tools),
                    Ok(Err(error)) => missing.push(format!("{error:#}")),
                    Err(error) => missing.push(format!("the LLVM tools: {error}")),
                }
            }
        }
    }
    if missing.is_empty() {
        return Ok(llvm);
    }
    Err(tools_message(&request.name, &missing))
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
        "cargo" => "Rust, from https://rustup.rs",
        "cc" => "a C compiler, for the coverage object of a Rust worker",
        "go" => "Go, from https://go.dev/dl",
        "zig" => "the C compiler and linker of the Linux build on a Mac (`brew install zig`)",
        "cargo-zigbuild" => {
            "the Linux build of Rust on a Mac (`cargo install --locked cargo-zigbuild`)"
        }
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

/// The worker's Rust has the std of `triple`.
async fn has_target(folder: &Path, triple: &str) -> bool {
    let out = tokio::process::Command::new("rustc")
        .args(["--print", "target-libdir", "--target", triple])
        .current_dir(folder)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let Ok(out) = out else {
        return false;
    };
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    out.status.success() && fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

/// Makes the folders, the Go copy and the added files.
async fn prepare(plan: &Plan, folder: &Path) -> Result<(), String> {
    let plan = plan.clone();
    let folder = folder.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        for dir in &plan.dirs {
            fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        }
        // The source, then the library when the project has its Go folder.
        let mut copies: Vec<(&Path, &Path)> = plan
            .copy
            .iter()
            .map(|copy| (folder.as_path(), copy.as_path()))
            .collect();
        copies.extend(
            plan.library
                .iter()
                .filter(|(from, _)| from.is_dir())
                .map(|(from, to)| (from.as_path(), to.as_path())),
        );
        for (from, to) in copies {
            copy_source(from, to)
                .map_err(|e| format!("cannot copy {} to {}: {e}", from.display(), to.display()))?;
        }
        for (dir, file) in &plan.files {
            file.write(dir)
                .map_err(|e| format!("cannot write {} in {}: {e}", file.name, dir.display()))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The files of a worker to upload, as validate.py: each file under `folder`
/// with no part of its path in [`NOT_SOURCE`], sorted. A link to a file is a
/// file; a link to a folder is not entered.
pub fn source_files(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk(folder, &mut files)?;
    // Path orders by parts, as Python's sorted() of paths.
    files.sort();
    Ok(files)
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if NOT_SOURCE.iter().any(|name| entry.file_name() == **name) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&path, files)?;
        } else if kind.is_file() || (kind.is_symlink() && path.is_file()) {
            files.push(path);
        }
    }
    Ok(())
}

/// Copies the [`source_files`] of `from` into `to`, made new.
fn copy_source(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        fs::remove_dir_all(to)?;
    }
    fs::create_dir_all(to)?;
    for file in source_files(from)? {
        let Ok(relative) = file.strip_prefix(from) else {
            continue;
        };
        let target = to.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&file, &target)?;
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

fn is_program_for(binary: &Path, arch: Arch) -> Result<(), String> {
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
struct Log {
    path: PathBuf,
}

impl Log {
    fn create(temp: &Path, name: &str) -> Result<Log, BuildError> {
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

    /// The error, written at the end of the log.
    fn error(&self, kind: BuildErrorKind, message: String) -> BuildError {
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

    /// Runs `step`, its output into the log.
    async fn run(&self, step: &Command) -> Result<(), String> {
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
        command
            .args(args)
            .current_dir(&step.cwd)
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
fn shown(step: &Command) -> String {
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
fn lock_message(step: &Command, tail: &str) -> Option<String> {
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
fn tail(path: &Path) -> String {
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
        toolchain: Toolchain::Native,
    };
    const LINUX_ARM: Host = Host {
        guest: Arch::Aarch64,
        toolchain: Toolchain::Native,
    };
    const MAC: Host = Host {
        guest: Arch::Aarch64,
        toolchain: Toolchain::Zig,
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

    fn file_names(plan: &Plan) -> Vec<(PathBuf, &'static str)> {
        plan.files
            .iter()
            .map(|(dir, file)| (dir.clone(), file.name))
            .collect()
    }

    #[test]
    fn the_host_gives_the_arch_of_the_vm_and_the_toolchain() {
        assert_eq!(Host::of("linux", "x86_64"), Ok(LINUX_X86));
        assert_eq!(Host::of("linux", "aarch64"), Ok(LINUX_ARM));
        assert_eq!(Host::of("macos", "aarch64"), Ok(MAC));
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
    fn rust_with_coverage_on_linux_builds_for_the_host_with_cc() {
        let req = request("state", "rust", Some("binary"), true);
        for host in [LINUX_X86, LINUX_ARM] {
            let plan = plan_of(host, &req, &["/w/state/Cargo.toml"]).unwrap();
            assert_eq!((plan.kind, plan.tool), (Kind::Rust, Some(Tool::Llvm)));
            assert_eq!(
                plan.needs,
                [Need::Program("cargo"), Need::Program("cc"), Need::LlvmTools]
            );
            assert_eq!(
                plan.dirs,
                [
                    PathBuf::from("/t/build/state"),
                    PathBuf::from("/t/build/state/profiles")
                ]
            );
            assert_eq!(plan.copy, None);
            assert_eq!(
                file_names(&plan),
                [
                    (PathBuf::from("/t/build/state"), "coverage.c"),
                    (PathBuf::from("/t/build/state"), "rustc-coverage")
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
                            "/t/build/state/coverage.o",
                            "/t/build/state/coverage.c"
                        ]),
                        cwd: PathBuf::from("/t/build/state"),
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
                            "link-arg=/t/build/state/coverage.o"
                        ]),
                        cwd: PathBuf::from("/w/state"),
                        env: env(&[
                            ("CARGO_TARGET_DIR", "/t/build/state/target"),
                            ("RUSTC_WORKSPACE_WRAPPER", "/t/build/state/rustc-coverage"),
                            ("LLVM_PROFILE_FILE", "/t/build/state/profiles/%p.profraw"),
                        ]),
                        stdout: Some(PathBuf::from("/t/build/state/cargo-messages.json")),
                    },
                ]
            );
            assert_eq!(
                plan.binary,
                Some(PathBuf::from("/t/build/state/target/release/state"))
            );
            assert_eq!(
                plan.messages,
                Some(PathBuf::from("/t/build/state/cargo-messages.json"))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rust_with_coverage_on_a_mac_builds_for_aarch64_linux_with_zig() {
        let req = request("state", "rust", Some("binary"), true);
        let plan = plan_of(MAC, &req, &["/w/state/Cargo.toml"]).unwrap();
        assert_eq!(
            plan.needs,
            [
                Need::Program("cargo"),
                Need::Program("cargo-zigbuild"),
                Need::Program("zig"),
                Need::Target("aarch64-unknown-linux-gnu".to_string()),
                Need::LlvmTools
            ]
        );
        assert_eq!(
            plan.steps,
            [
                Command {
                    args: strings(&[
                        "zig",
                        "cc",
                        "-target",
                        "aarch64-linux-gnu.2.28",
                        "-c",
                        "-fPIC",
                        "-O2",
                        "-o",
                        "/t/build/state/coverage.o",
                        "/t/build/state/coverage.c"
                    ]),
                    cwd: PathBuf::from("/t/build/state"),
                    env: Vec::new(),
                    stdout: None,
                },
                Command {
                    args: strings(&[
                        "cargo-zigbuild",
                        "rustc",
                        "--release",
                        "--target",
                        "aarch64-unknown-linux-gnu.2.28",
                        "--locked",
                        "--message-format=json-render-diagnostics",
                        "--bin",
                        "state",
                        "--",
                        "-C",
                        "link-arg=/t/build/state/coverage.o"
                    ]),
                    cwd: PathBuf::from("/w/state"),
                    env: env(&[
                        ("CARGO_TARGET_DIR", "/t/build/state/target"),
                        ("RUSTC_WORKSPACE_WRAPPER", "/t/build/state/rustc-cross"),
                        ("LLVM_PROFILE_FILE", "/t/build/state/profiles/%p.profraw"),
                    ]),
                    stdout: Some(PathBuf::from("/t/build/state/cargo-messages.json")),
                },
            ]
        );
        // The link goes through `cross-linker`: zig cc reads rustc's
        // `-u __llvm_profile_runtime` as a file.
        assert_eq!(
            file_names(&plan),
            [
                (PathBuf::from("/t/build/state"), "coverage.c"),
                (PathBuf::from("/t/build/state"), "rustc-coverage"),
                (PathBuf::from("/t/build/state"), "rustc-cross"),
                (PathBuf::from("/t/build/state"), "cross-linker")
            ]
        );
        assert_eq!(
            plan.binary,
            Some(PathBuf::from(
                "/t/build/state/target/aarch64-unknown-linux-gnu/release/state"
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rust_dependency_builds_without_coverage() {
        let req = request("notes", "rust", Some("binary"), false);
        let linux = plan_of(LINUX_X86, &req, &["/w/notes/Cargo.toml"]).unwrap();
        assert_eq!((linux.kind, linux.tool), (Kind::Rust, None));
        assert_eq!(linux.needs, [Need::Program("cargo")]);
        assert!(linux.files.is_empty());
        assert_eq!(
            linux.steps,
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
                env: env(&[("CARGO_TARGET_DIR", "/t/build/notes/target")]),
                stdout: Some(PathBuf::from("/t/build/notes/cargo-messages.json")),
            }]
        );
        assert_eq!(
            linux.binary,
            Some(PathBuf::from("/t/build/notes/target/release/notes"))
        );
        let mac = plan_of(MAC, &req, &["/w/notes/Cargo.toml"]).unwrap();
        assert_eq!(
            mac.needs,
            [
                Need::Program("cargo"),
                Need::Program("cargo-zigbuild"),
                Need::Program("zig"),
                Need::Target("aarch64-unknown-linux-gnu".to_string())
            ]
        );
        assert_eq!(
            mac.steps[0].args,
            strings(&[
                "cargo-zigbuild",
                "build",
                "--release",
                "--target",
                "aarch64-unknown-linux-gnu.2.28",
                "--locked",
                "--message-format=json-render-diagnostics",
                "--bin",
                "notes"
            ])
        );
        assert_eq!(
            mac.binary,
            Some(PathBuf::from(
                "/t/build/notes/target/aarch64-unknown-linux-gnu/release/notes"
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn go_with_coverage_builds_a_copy_for_linux() {
        let req = request("stock", "go", Some("binary"), true);
        for (host, goarch) in [(LINUX_X86, "amd64"), (LINUX_ARM, "arm64"), (MAC, "arm64")] {
            let plan = plan_of(host, &req, &["/w/stock/go.mod"]).unwrap();
            assert_eq!((plan.kind, plan.tool), (Kind::Go, Some(Tool::GoCover)));
            assert_eq!(plan.needs, [Need::Program("go")]);
            assert_eq!(plan.copy, Some(PathBuf::from("/t/build/stock/src")));
            assert_eq!(
                file_names(&plan),
                [(PathBuf::from("/t/build/stock/src"), "zz_iii_fx_coverage.go")]
            );
            assert_eq!(
                plan.steps,
                [Command {
                    args: strings(&[
                        "go",
                        "build",
                        "-cover",
                        "-covermode=atomic",
                        "-o",
                        "/t/build/stock/stock",
                        "."
                    ]),
                    cwd: PathBuf::from("/t/build/stock/src"),
                    env: env(&[("CGO_ENABLED", "0"), ("GOOS", "linux"), ("GOARCH", goarch)]),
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
    fn a_go_dependency_builds_in_its_folder() {
        let req = request("stock", "go", Some("binary"), false);
        let plan = plan_of(MAC, &req, &["/w/stock/go.mod"]).unwrap();
        assert_eq!((plan.copy, plan.tool), (None, None));
        assert!(plan.files.is_empty());
        assert_eq!(
            plan.steps,
            [Command {
                args: strings(&["go", "build", "-o", "/t/build/stock/stock", "."]),
                cwd: PathBuf::from("/w/stock"),
                env: env(&[("CGO_ENABLED", "0"), ("GOOS", "linux"), ("GOARCH", "arm64")]),
                stdout: None,
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn go_with_coverage_keeps_the_place_of_the_library() {
        let with = |folder: &str, library: &str, coverage: bool| {
            let mut req = request("stock", "go", Some("binary"), coverage);
            req.folder = PathBuf::from(folder);
            req.library = Some(ProjectLibrary {
                project: PathBuf::from("/p"),
                folder: PathBuf::from(library),
            });
            plan_of(LINUX_X86, &req, &[&format!("{folder}/go.mod")]).unwrap()
        };
        // `../../worker-clients/go` from the copy is the copy of the library.
        // The project is the folder of the compose file, also when
        // `worker-clients` links to a folder out of it.
        for (folder, library, copy) in [
            (
                "/p/workers/stock",
                "/p/worker-clients",
                "/t/build/stock/root/workers/stock",
            ),
            ("/p", "/p/worker-clients", "/t/build/stock/root"),
            (
                "/p/workers/stock",
                "/shared/clients",
                "/t/build/stock/root/workers/stock",
            ),
        ] {
            let plan = with(folder, library, true);
            let copy = PathBuf::from(copy);
            assert_eq!(plan.copy.as_ref(), Some(&copy));
            assert_eq!(
                plan.library,
                Some((
                    Path::new(library).join("go"),
                    PathBuf::from("/t/build/stock/root/worker-clients/go"),
                ))
            );
            assert_eq!(plan.lost_place, None);
            assert_eq!(file_names(&plan), [(copy.clone(), "zz_iii_fx_coverage.go")]);
            assert_eq!(plan.steps[0].cwd, copy);
        }
        // Out of the project, or in the library: the copy of the source alone,
        // and the message of a failed step says why.
        for folder in ["/q/stock", "/p/../stock", "/p/worker-clients/go/stock"] {
            let plan = with(folder, "/p/worker-clients", true);
            assert_eq!(
                plan.copy,
                Some(PathBuf::from("/t/build/stock/src")),
                "{folder}"
            );
            assert_eq!(plan.library, None, "{folder}");
            assert_eq!(
                plan.lost_place.as_deref(),
                Some(
                    format!(
                        "The copy for the coverage cannot keep the place of {folder} in the project /p: a relative `replace` to `worker-clients/go` does not resolve in it."
                    )
                    .as_str()
                )
            );
        }
        // A dependency builds in its folder: no copy.
        let plan = with("/p/workers/stock", "/p/worker-clients", false);
        assert_eq!(
            (plan.copy, plan.library, plan.lost_place),
            (None, None, None)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_go_copy_has_the_library_at_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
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
        let root = temp.join("build/stock/root");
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
        assert_eq!(plan.lost_place, None);
        prepare(&plan, &folder).await.unwrap();
        let root = temp.join("build/stock/root");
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
            let target = plan_of(MAC, &request("x", language, None, true), files).unwrap();
            assert_eq!((target.kind, target.tool), (Kind::Source, Some(tool)));
            assert!(target.steps.is_empty() && target.needs.is_empty() && target.dirs.is_empty());
            let dep = plan_of(MAC, &request("x", language, None, false), files).unwrap();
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
    fn a_percent_in_the_folder_of_the_check_is_refused_for_rust_coverage() {
        let req = request("state", "rust", Some("binary"), true);
        let exists = |path: &Path| path == Path::new("/w/state/Cargo.toml");
        let error = plan_with(LINUX_X86, &req, Path::new("/t/50%"), &exists).unwrap_err();
        assert!(error.contains("`%`"), "{error}");
        let dep = request("state", "rust", Some("binary"), false);
        assert!(plan_with(LINUX_X86, &dep, Path::new("/t/50%"), &exists).is_ok());
    }

    #[test]
    fn every_cargo_step_is_locked() {
        for host in [LINUX_X86, LINUX_ARM, MAC] {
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
        let missing: Vec<String> = ["cargo-zigbuild", "zig"]
            .iter()
            .filter(|program| on_path(program, Some(path)).is_none())
            .map(|program| format!("`{program}`: {}", hint(program)))
            .collect();
        let message = tools_message("state", &missing);
        assert_eq!(
            message,
            "cannot build `state` for the VM. Missing on the host:\n  \
             - `cargo-zigbuild`: the Linux build of Rust on a Mac (`cargo install --locked cargo-zigbuild`)\n  \
             - `zig`: the C compiler and linker of the Linux build on a Mac (`brew install zig`)"
        );
        assert_eq!(on_path("zig", None), None);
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

    #[test]
    fn copy_source_makes_the_copy_new() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("w");
        let to = dir.path().join("c");
        fs::create_dir_all(from.join("pkg")).unwrap();
        fs::write(from.join("go.mod"), "module w\n").unwrap();
        fs::write(from.join("pkg/a.go"), "package pkg\n").unwrap();
        fs::write(from.join("cases.json"), "{}").unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join("old.go"), "").unwrap();
        copy_source(&from, &to).unwrap();
        let copied: Vec<PathBuf> = source_files(&to)
            .unwrap()
            .iter()
            .map(|f| f.strip_prefix(&to).unwrap().to_path_buf())
            .collect();
        assert_eq!(copied, [PathBuf::from("go.mod"), PathBuf::from("pkg/a.go")]);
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
                llvm_tools: None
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
        let message = log.run(&step).await.unwrap_err();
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
        log.run(&step).await.unwrap();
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
        let run = log.run(&step);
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
