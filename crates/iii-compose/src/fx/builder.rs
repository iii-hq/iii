// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The build of the Rust workers of a check in a Linux VM: the builder. The
//! host needs no Rust build tools, on Linux and on a Mac.
//!
//! ```text
//!  host                                        builder VM: rust:<tag>-trixie
//!  the toolchain file above the worker ──▶ the image (and the VM image of the worker)
//!  the closure of each worker ──tar.gz──▶  <host path>              the same paths, and
//!                                          the links of the host on the way to them
//!  coverage.c, rustc-coverage(-paths),   ─▶ /fx/build/<name>/
//!  build.sh
//!                                          sh build.sh: cc, then cargo rustc (the worker
//!                                          under test) or cargo build (another worker)
//!                                          /fx/target/<name>/       CARGO_TARGET_DIR
//!  <temp>/logs/build-<name>.log    ◀────── /run/.iii-fx/build-<name>.log
//!  <temp>/build/<name>/<bin>       ◀────── the executable that cargo names (fs::read)
//! ```
//!
//! One builder VM for each image, one after the other; it builds its workers
//! one after the other, then stops. A named channel (`stable`, `nightly-…`)
//! takes the default image, and rustup installs it in the VM. The network is
//! open: cargo downloads the crates, rustup a toolchain or a component. The
//! record of the check does not see the builder: it is not a worker of the run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use iii_sandbox_contract::NetworkMode;

use super::build::{self, Arch, BuildErrorKind, Built, Coverage, Host, Kind, Log, Plan, Request};
use super::error::FxError;
use super::gate::{Archive, Gate, Payload, has_config, read_config};
use super::includes::Refused;
use super::report::Progress;
use super::source::{Symlink, toml_table};
use super::stack::Stack;
use super::vm::{STATE, Size, Vm, quote};

/// The Rust of a worker with no toolchain file.
pub const DEFAULT_RUST: &str = "1.97.1";
/// The first Rust with an image of [`RustImage::reference`].
const FIRST_IMAGE: (u32, u32) = (1, 88);
/// The newest glibc that a released worker needs, 2.x: iii-hq/workers builds its releases in
/// Ubuntu 24.04. The image has a newer one, so [`glibc_script`] looks for its symbols.
const RELEASE_GLIBC: u32 = 39;
/// The build files of each worker in the builder VM: `/fx/build/<name>`.
pub const GUEST_BUILD: &str = "/fx/build";
/// The target folder of each worker in the builder VM: `/fx/target/<name>`.
pub const GUEST_TARGET: &str = "/fx/target";
/// The memory of the builder VM: its root is a tmpfs of half of it.
pub const BUILDER_MEMORY_MB: u32 = 8192;
/// The most vCPUs of the builder VM.
pub const BUILDER_MAX_CPUS: u32 = 16;
/// The build of one worker.
pub const BUILD_LIMIT: Duration = Duration::from_secs(1800);
const SHORT: Duration = Duration::from_secs(30);
/// The folders of the builder image, and of the builder (`/fx`): no file of
/// the upload goes in them. Of `/var`, only the folders that the image has:
/// `/var/home` (a Fedora Atomic home) is free.
pub const SYSTEM_FOLDERS: [&str; 25] = [
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "/boot",
    "/fx",
    "/var/backups",
    "/var/cache",
    "/var/lib",
    "/var/local",
    "/var/lock",
    "/var/log",
    "/var/mail",
    "/var/opt",
    "/var/run",
    "/var/spool",
    "/var/tmp",
];

/// The env of each build in the VM, over the daemon's: the Rust of the image, and no rustc
/// wrapper. Cargo reads an empty wrapper as none, also over the `build.rustc-wrapper` and
/// `build.rustc-workspace-wrapper` of a cargo config of the upload: a tool of the host, such
/// as `sccache`, that the VM does not have. A step can set its own (the coverage wrapper).
pub const VM_ENV: [(&str, &str); 6] = [
    (
        "PATH",
        "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
    ("RUSTUP_HOME", "/usr/local/rustup"),
    ("CARGO_HOME", "/usr/local/cargo"),
    ("RUSTC_WRAPPER", ""),
    ("RUSTC_WORKSPACE_WRAPPER", ""),
];

/// The names of the daemon's env that are of the host, its places and its
/// tools: the build in the VM does not get them. Also each `RUSTC_*WRAPPER`,
/// and each `CARGO_TARGET_*_LINKER` and `CARGO_TARGET_*_RUNNER`.
const HOST_NAMES: [&str; 18] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO",
    "RUSTC",
    "RUSTDOC",
    "CC",
    "CXX",
    "AR",
    "LD",
    "TARGET_CC",
    "TARGET_CXX",
    "TARGET_AR",
    "HOST_CC",
    "HOST_CXX",
    "HOST_AR",
];
const HOST_PREFIXES: [&str; 10] = [
    "RUSTUP_",
    "LD_",
    "DYLD_",
    "SSH_",
    "III_",
    "CARGO_BUILD_",
    "CARGO_HOST_",
    "CC_",
    "CXX_",
    "AR_",
];

/// The tools of the builder image that the build runs, on the `PATH` of [`VM_ENV`].
const PROBE: &str = r#"export PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
missing=''
for t in sh tar gzip nohup cc c++ cargo readelf awk find sed sort; do
  command -v "$t" >/dev/null 2>&1 || missing="$missing $t"
done
[ -z "$missing" ] || { echo "missing:$missing"; exit 3; }
mkdir -p /run/.iii-fx"#;

/// The image of the builder of a worker, from the channel of its toolchain file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RustImage {
    /// The tag: the channel when it is a version with an image (`1.97.1`, `1.97`),
    /// else [`DEFAULT_RUST`], and rustup installs the channel in the VM.
    pub tag: String,
    /// The channel of the toolchain file, when there is one.
    pub channel: Option<String>,
}

impl RustImage {
    /// The image of `channel`; `None`: no toolchain file.
    pub fn of(channel: Option<&str>) -> RustImage {
        let tag = match channel {
            Some(channel) if has_image(channel) => channel,
            _ => DEFAULT_RUST,
        };
        RustImage {
            tag: tag.to_string(),
            channel: channel.map(str::to_string),
        }
    }

    /// The key of the image in the adapter's `custom_images`.
    pub fn key(&self) -> String {
        format!("rust-{}", self.tag)
    }

    /// The OCI reference of the image.
    pub fn reference(&self) -> String {
        format!("docker.io/library/rust:{}-trixie", self.tag)
    }

    /// A channel with no image (`stable`, `nightly-<date>`, `1.70.0`): rustup
    /// installs it in the VM. `None`: the Rust of the image builds.
    pub fn named_channel(&self) -> Option<&str> {
        self.channel
            .as_deref()
            .filter(|channel| !has_image(channel))
    }
}

/// `1.97.1` or `1.97`: a channel that names a Rust release, from [`FIRST_IMAGE`] on.
fn has_image(channel: &str) -> bool {
    let parts: Option<Vec<u32>> = channel
        .split('.')
        .map(|part| part.parse().ok().filter(|_| !part.starts_with('+')))
        .collect();
    matches!(parts.as_deref(), Some([major, minor] | [major, minor, _]) if (*major, *minor) >= FIRST_IMAGE)
}

/// The toolchain file that rustup reads for `folder`: the first folder from
/// it up with `rust-toolchain` or `rust-toolchain.toml`. With both, rustup
/// reads `rust-toolchain`. Not a link that the upload leaves out.
pub fn toolchain_file(folder: &Path) -> Option<PathBuf> {
    folder.ancestors().find_map(|dir| {
        ["rust-toolchain", "rust-toolchain.toml"]
            .iter()
            .map(|name| dir.join(name))
            .find(|file| has_config(folder, file))
    })
}

/// The channel of a toolchain file: `[toolchain] channel` of its TOML, or the
/// one line of the old `rust-toolchain` form. `None`: a TOML file with no
/// channel (a `path` toolchain).
pub fn channel_of(file: &Path, text: &str) -> Result<Option<String>, String> {
    let legacy = file
        .file_name()
        .is_some_and(|name| name == "rust-toolchain");
    let trimmed = text.trim();
    if legacy && !trimmed.is_empty() && trimmed.lines().count() == 1 && !trimmed.contains('[') {
        return Ok(Some(trimmed.to_string()));
    }
    let table = toml_table(file, text)?;
    Ok(table
        .get("toolchain")
        .and_then(|toolchain| toolchain.get("channel"))
        .and_then(toml::Value::as_str)
        .map(|channel| channel.trim().to_string()))
}

/// The image of the builder of the worker in `folder`.
pub fn rust_image(folder: &Path) -> Result<RustImage, FxError> {
    let Some(file) = toolchain_file(folder) else {
        return Ok(RustImage::of(None));
    };
    let text = read_config(folder, &file)
        .map_err(|error| FxError::bad(format!("cannot read {}: {error}", file.display())))?;
    let channel = channel_of(&file, &text).map_err(FxError::bad)?;
    Ok(RustImage::of(channel.as_deref()))
}

/// The place of the host path `host` (absolute) in the builder VM: the same
/// path, so absolute paths, `..`, `#[path]` and workspace roots resolve as on
/// the host. The VM is Linux: the parts are joined with `/`, and a drive is
/// left out.
pub fn guest_path(host: &Path) -> PathBuf {
    guest_join(Path::new("/"), &slash_path(host))
}

/// `base/name`, a path of the builder VM: joined with `/` on each host.
pub fn guest_join(base: &Path, name: &str) -> PathBuf {
    let base = base.to_string_lossy();
    match (base.trim_end_matches('/'), name.trim_start_matches('/')) {
        (base, "") => PathBuf::from(base),
        (base, name) => PathBuf::from(format!("{base}/{name}")),
    }
}

/// The parts of `path` (its names, with no drive or root) joined with `/`.
pub fn slash_path(path: &Path) -> String {
    let parts: Vec<_> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// The name of `file` (a host path) in the archive of the closure, from `/`.
fn archive_name(file: &Path) -> String {
    slash_path(file)
}

/// The target of a link of the host, as the Linux of the VM reads it: the
/// text of the link on Unix, else [`slash_target`].
pub fn link_target(target: &Path) -> String {
    if cfg!(unix) {
        return target.to_string_lossy().into_owned();
    }
    slash_target(target)
}

/// `target` with `/` and no drive, each `..` kept: the kernel reads it
/// after the links before it.
pub fn slash_target(target: &Path) -> String {
    let parts: Vec<_> = target
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy()),
            Component::ParentDir => Some("..".into()),
            Component::CurDir => Some(".".into()),
            _ => None,
        })
        .collect();
    let text = parts.join("/");
    match target.has_root() {
        true => format!("/{text}"),
        false => text,
    }
}

/// Refuses the host path `host` when its place in the builder VM is in
/// [`SYSTEM_FOLDERS`], or (`link`) is a top folder of the image.
pub fn check_place(host: &Path, link: bool) -> Result<(), FxError> {
    let guest = text(&guest_path(host));
    let system = SYSTEM_FOLDERS
        .iter()
        .find(|folder| guest == **folder || guest.starts_with(&format!("{folder}/")));
    if let Some(folder) = system {
        return Err(FxError::bad(format!(
            "{} is in {folder} of the builder VM, a folder of its image: the build reads \
             each file at its host path there. Move the worker and the crates that it \
             reads out of {}.",
            host.display(),
            SYSTEM_FOLDERS.join(", ")
        )));
    }
    if link && guest.matches('/').count() == 1 {
        return Err(FxError::bad(format!(
            "{} is a link at the top of the file system: in the builder VM it would take \
             the place of a folder of the image. Name its target in the manifest.",
            host.display()
        )));
    }
    Ok(())
}

/// The env of the daemon that the build in the VM gets: each name with a
/// text value, that a shell can export, and that is not of the host.
pub fn build_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = vars
        .into_iter()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(key, _)| is_name(key) && !is_host_name(key))
        .collect();
    env.sort();
    env
}

fn is_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_host_name(key: &str) -> bool {
    HOST_NAMES.contains(&key)
        || HOST_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        || (key.starts_with("RUSTC_") && key.ends_with("WRAPPER"))
        || (key.starts_with("CARGO_TARGET_")
            && (key.ends_with("_LINKER") || key.ends_with("_RUNNER")))
}

/// The script that builds the worker of `plan` in the builder VM, with `env`
/// ([`build_env`]) and [`VM_ENV`] over it: the folders, the mode of the
/// wrapper, then each step after its line for the log. It stops at the first
/// step that fails, with its exit.
pub fn build_script(plan: &Plan, env: &[(String, String)]) -> String {
    let mut script = String::from("# The build of a worker in the builder VM of fx::check.\n");
    let fixed = VM_ENV.iter().map(|(key, value)| (*key, *value));
    for (key, value) in env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .chain(fixed)
    {
        script.push_str(&format!("export {key}={}\n", quote(value)));
    }
    // Not the `build.build-dir` of the project: the `.d` files are in the target folder.
    let mut target = plan.steps.iter().flat_map(|step| &step.env);
    if let Some((_, target)) = target.find(|(key, _)| key == "CARGO_TARGET_DIR") {
        script.push_str(&format!("export CARGO_BUILD_BUILD_DIR={}\n", quote(target)));
    }
    if !plan.dirs.is_empty() {
        let dirs: Vec<String> = plan.dirs.iter().map(|dir| quote(&text(dir))).collect();
        script.push_str(&format!("mkdir -p {} || exit $?\n", dirs.join(" ")));
    }
    for (dir, file) in plan.files.iter().filter(|(_, file)| file.executable) {
        script.push_str(&format!(
            "chmod 755 {} || exit $?\n",
            quote(&text(&guest_join(dir, file.name)))
        ));
    }
    for step in &plan.steps {
        script.push_str(&format!(
            "printf '%s\\n' {}\n",
            quote(&format!("$ {}", build::shown(step)))
        ));
        script.push_str(&format!("cd {} || exit $?\n", quote(&text(&step.cwd))));
        let mut line: Vec<String> = step
            .env
            .iter()
            .map(|(key, value)| format!("{key}={}", quote(value)))
            .collect();
        line.extend(step.args.iter().map(|arg| quote(arg)));
        if let Some(stdout) = &step.stdout {
            line.push(format!("> {}", quote(&text(stdout))));
        }
        script.push_str(&format!("{} || exit $?\n", line.join(" ")));
    }
    script
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

/// The vCPUs of the builder: the host's, at most [`BUILDER_MAX_CPUS`].
pub fn builder_cpus() -> u32 {
    let host = std::thread::available_parallelism().map_or(1, |n| n.get());
    u32::try_from(host)
        .unwrap_or(BUILDER_MAX_CPUS)
        .clamp(1, BUILDER_MAX_CPUS)
}

/// The cargo home of the host, whose config the build in the VM does not read.
pub fn host_cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
}

/// One Rust worker for the builder.
#[derive(Clone, Debug)]
pub struct Job {
    pub request: Request,
    /// Its Rust plan: the paths of its steps are of the VM.
    pub plan: Plan,
    pub image: RustImage,
    /// The host files of [`super::source::build_closure`] of its folder.
    pub closure: Vec<PathBuf>,
    /// The links of the host on the way to them: the name in the archive,
    /// then the target ([`link_target`]).
    pub links: Vec<(String, String)>,
    /// What may go to the VM: each one of `closure`.
    pub gate: Gate,
    /// The included files that the closure leaves out.
    pub refused: Vec<Refused>,
}

impl Job {
    /// The job of the Rust worker of `request`, with its outputs under `temp`.
    /// It builds in the real folder of the worker, as cargo on the host does.
    pub fn new(host: Host, mut request: Request, temp: &Path) -> Result<Job, FxError> {
        request.folder = std::fs::canonicalize(&request.folder).map_err(|error| {
            FxError::bad(format!(
                "the folder of `{}`: {}: {error}",
                request.name,
                request.folder.display()
            ))
        })?;
        let plan = build::plan(host, &request, temp).map_err(FxError::bad)?;
        if plan.kind != Kind::Rust {
            return Err(FxError::bad(format!(
                "`{}` is not a Rust worker that the check builds.",
                request.name
            )));
        }
        let image = rust_image(&request.folder)?;
        let closure = super::source::build_closure(&request.folder, host_cargo_home().as_deref())?;
        for file in &closure.files {
            check_place(file, false)?;
        }
        for link in &closure.links {
            check_place(&link.path, true)?;
        }
        let links = closure.links.iter().map(link_entry).collect();
        Ok(Job {
            request,
            plan,
            image,
            closure: closure.files,
            gate: closure.gate,
            links,
            refused: closure.refused,
        })
    }
}

/// The entry of `link` in the archive of the closure: its name, then its target.
fn link_entry(link: &Symlink) -> (String, String) {
    (archive_name(&link.path), link_target(&link.target))
}

/// The images of `jobs`, each key once, in their order. Two channels of one
/// image share its builder: rustup reads the toolchain file of each worker.
pub fn images(jobs: &[Job]) -> Vec<RustImage> {
    let mut seen = BTreeSet::new();
    jobs.iter()
        .filter(|job| seen.insert(job.image.key()))
        .map(|job| job.image.clone())
        .collect()
}

/// Builds each worker of `jobs` in the builder VM of its image, and gives its
/// [`Built`], in the order of `jobs`. `temp` is the folder of the check: the
/// program comes back to `<temp>/build/<name>/<bin>`, the log to
/// `<temp>/logs/build-<name>.log`.
pub async fn build_rust(
    stack: &Stack,
    host: Host,
    jobs: &[Job],
    temp: &Path,
    progress: &Progress,
) -> Result<Vec<Built>, FxError> {
    let mut out: Vec<Option<Built>> = vec![None; jobs.len()];
    for image in images(jobs) {
        let group: Vec<usize> = (0..jobs.len())
            .filter(|&index| jobs[index].image.key() == image.key())
            .collect();
        let key = image.key();
        progress.working(&key, "starting the builder VM").await;
        let built = build_group(stack, host, &image, jobs, &group, temp, progress).await;
        match built {
            Ok(built) => {
                progress.done(&key, "the builder VM stopped").await;
                for (index, built) in group.into_iter().zip(built) {
                    out[index] = Some(built);
                }
            }
            Err(error) => {
                progress.failed(&key, "the build failed").await;
                return Err(error);
            }
        }
    }
    Ok(out.into_iter().flatten().collect())
}

async fn build_group(
    stack: &Stack,
    host: Host,
    image: &RustImage,
    jobs: &[Job],
    group: &[usize],
    temp: &Path,
    progress: &Progress,
) -> Result<Vec<Built>, FxError> {
    // The logs, before the VM. The host needs no tool.
    let mut logs = Vec::new();
    for &index in group {
        logs.push(Log::create(temp, &jobs[index].request.name)?);
    }
    let size = Size {
        cpus: Some(builder_cpus()),
        memory_mb: BUILDER_MEMORY_MB,
    };
    let vm = Vm::create(
        stack,
        &format!("builder {}", image.key()),
        &image.key(),
        size,
    )
    .await?;
    let built = async {
        let probe = vm.exec(stack, PROBE, SHORT).await?;
        if !probe.ok() {
            return Err(FxError::NoSandbox(format!(
                "the `{}` image ({}) lacks tools of the build: {}",
                image.key(),
                image.reference(),
                probe.output().trim()
            )));
        }
        vm.policy(stack, NetworkMode::Allow, Vec::new(), Vec::new())
            .await?;
        let group_jobs: Vec<Job> = group.iter().map(|&index| jobs[index].clone()).collect();
        let bytes = tokio::task::spawn_blocking(move || upload_of(&group_jobs))
            .await
            .map_err(|error| FxError::bad(format!("the archive stopped: {error}")))?
            .map_err(|error| FxError::bad(format!("the files of the build: {error}")))?;
        // Each file at its host path.
        vm.upload_to(stack, bytes, "/", "the upload of the source")
            .await?;
        let env = build_env(std::env::vars_os());
        let mut built = Vec::new();
        for (position, &index) in group.iter().enumerate() {
            let job = &jobs[index];
            let log = &logs[position];
            progress
                .working(&job.request.name, format!("building in {}", image.key()))
                .await;
            match build_one(stack, &vm, host.guest, job, &env, log).await {
                Ok(one) => {
                    progress.done(&job.request.name, "built").await;
                    built.push(one);
                }
                Err(error) => {
                    progress.failed(&job.request.name, "the build failed").await;
                    return Err(error);
                }
            }
        }
        Ok(built)
    }
    .await;
    // The next builder starts only when this one stopped; a build error comes first.
    let stopped = vm.stop(stack).await;
    let built = built?;
    stopped?;
    Ok(built)
}

/// The archive of the upload of `jobs`: each file and each link at its host path.
fn upload_of(jobs: &[Job]) -> std::io::Result<Payload> {
    let files: BTreeMap<&PathBuf, &Gate> = jobs
        .iter()
        .flat_map(|job| job.closure.iter().map(|file| (file, &job.gate)))
        .collect();
    let links: BTreeSet<&(String, String)> = jobs.iter().flat_map(|job| &job.links).collect();
    let mut archive = Archive::new();
    for (file, gate) in files {
        archive.add(&archive_name(file), gate.open(file)?)?;
    }
    for (name, target) in links {
        archive.link(name, target)?;
    }
    archive.finish()
}

/// Builds one worker in the builder VM `vm`.
async fn build_one(
    stack: &Stack,
    vm: &Vm,
    guest: Arch,
    job: &Job,
    env: &[(String, String)],
    log: &Log,
) -> Result<Built, FxError> {
    let (request, plan) = (&job.request, &job.plan);
    let name = &request.name;
    let build_dir = guest_join(Path::new(GUEST_BUILD), name);
    for (dir, file) in &plan.files {
        vm.write(
            stack,
            &text(&guest_join(dir, file.name)),
            Payload::made(file.content),
        )
        .await?;
    }
    let script = guest_join(&build_dir, "build.sh");
    vm.write(stack, &text(&script), Payload::build(plan, env))
        .await?;
    let run = format!("build-{name}");
    let done = vm
        .run_long_in(
            stack,
            &run,
            "/",
            &format!("sh {}", quote(&text(&script))),
            BUILD_LIMIT,
        )
        .await;
    // The output of the build, in the log of the check.
    let captured = match &done {
        Ok(done) => done.stdout.as_str(),
        Err(FxError::BuildFailed { tail, .. }) => tail.as_str(),
        Err(_) => "",
    };
    let output = vm.read(stack, &format!("{STATE}/{run}.log")).await;
    let output = log_bytes(output, captured);
    log.write(&output);
    let done = match done {
        Ok(done) => done,
        Err(FxError::BuildFailed { message, .. }) => {
            return Err(log.error(BuildErrorKind::Failed, message).into());
        }
        Err(error) => return Err(error),
    };
    if !done.ok() {
        let tail = build::tail(&log.path);
        // The fix of a lock is in the host folder of the worker.
        let cargo = plan.steps.last().map(|step| build::Command {
            cwd: request.folder.clone(),
            ..step.clone()
        });
        let message = cargo
            .and_then(|step| build::lock_message(&step, &tail))
            .unwrap_or_else(|| {
                format!(
                    "the build of `{name}` failed in the builder VM ({}).",
                    done.code
                        .map_or("no exit code".to_string(), |code| format!("exit {code}"))
                )
            });
        let message = message + &left_out(&String::from_utf8_lossy(&output), &job.refused);
        return Err(log.error(BuildErrorKind::Failed, message).into());
    }
    let failed = |message: String| -> FxError { log.error(BuildErrorKind::Failed, message).into() };
    let bin = request
        .bin
        .as_deref()
        .ok_or_else(|| failed(format!("`{name}` has no `bin`.")))?;
    let messages = plan
        .messages
        .as_ref()
        .ok_or_else(|| failed("no cargo messages".to_string()))?;
    let messages = vm.read(stack, &text(messages)).await?;
    let executable = build::executable_of(&String::from_utf8_lossy(&messages), bin)
        .ok_or_else(|| failed(format!("cargo named no program `{bin}` in its messages.")))?;
    // The program runs in the image of the builder: with the glibc of it, not of a release.
    let newer = vm.exec(stack, &glibc_script(&executable), SHORT).await?;
    if !newer.ok() {
        let why = format!("cannot read the symbols of {}", executable.display());
        return Err(failed(format!("{why}: {}", newer.output().trim())));
    }
    if !newer.stdout.trim().is_empty() {
        let symbols: Vec<&str> = newer.stdout.split_whitespace().take(5).collect();
        return Err(failed(format!(
            "`{name}` needs a glibc newer than 2.{RELEASE_GLIBC}, the one of a released worker: {}.",
            symbols.join(", ")
        )));
    }
    let list = guest_join(&build_dir, "reads");
    let target = guest_join(Path::new(GUEST_TARGET), name);
    let listed = vm.exec(stack, &reads_script(&target, &list), SHORT).await?;
    if !listed.ok() {
        let why = "cannot list the files that rustc read";
        return Err(failed(format!("{why}: {}", listed.output().trim())));
    }
    let reads = vm.read(stack, &text(&list)).await?;
    let reads = reads_of(&String::from_utf8_lossy(&reads));
    if reads.is_empty() {
        return Err(failed(
            "rustc wrote no `.d` file of the project".to_string(),
        ));
    }
    let program = vm.read(stack, &text(&executable)).await?;
    let binary = plan.build.join(bin);
    write_program(&binary, &program).map_err(&failed)?;
    build::is_program_for(&binary, guest).map_err(&failed)?;
    // Its VM reads the coverage with the LLVM tools of the Rust of the build.
    let coverage = plan.tool.map(|tool| Coverage {
        tool,
        folder: request.folder.clone(),
        binary: Some(binary.clone()),
        toolchain: job.image.named_channel().map(str::to_string),
        build_files: job
            .closure
            .iter()
            .filter(|file| !file.starts_with(&request.folder))
            .cloned()
            .collect(),
    });
    let mut gate = job.gate.clone();
    gate.pass_own(&plan.build, &binary)
        .map_err(|why| failed(format!("{}: {why}.", binary.display())))?;
    Ok(Built {
        kind: Kind::Rust,
        gate,
        refused: Vec::new(),
        root: plan.build.clone(),
        files: vec![binary.clone()],
        binary: Some(binary),
        coverage,
        log: log.path.clone(),
        image: Some(job.image.key()),
        reads,
    })
}

/// The script that prints each symbol `<name>@GLIBC_2.<n>` that `program` needs, with `n` over
/// [`RELEASE_GLIBC`]. Not a weak symbol: a release links with the older glibc, where it is null,
/// and the code looks before it calls it. This program itself, linked with the glibc of the
/// image, does not start with an older one: the loader looks for the version of a weak symbol too.
fn glibc_script(program: &Path) -> String {
    format!(
        "symbols=$(readelf -W --dyn-syms {}) || exit 3\nprintf '%s\\n' \"$symbols\" | \
         awk '/ GLOBAL / && / UND / && split($0, part, \"@GLIBC_2.\") == 2 \
         && part[2] + 0 > {RELEASE_GLIBC} \
         {{ n = split(part[1], word, \" \"); print word[n] \"@GLIBC_2.\" part[2] + 0 }}'",
        quote(&text(program))
    )
}

/// The script that writes to `to` the files that rustc read for the target folder `target`: a
/// `.d` file has a line `<path>:` for each one. Not the files of the image, of the crates of a
/// registry, or of the target folder: no file of the project is in `/usr` or `/fx`.
fn reads_script(target: &Path, to: &Path) -> String {
    let (target, to) = (quote(&text(target)), quote(&text(to)));
    format!(
        "find {target} -type f -name '*.d' -exec cat {{}} + > {to}.d && \
         sed -n -e '\\,^/usr/,d' -e '\\,^/fx/,d' -e 's/:$//p' {to}.d | sort -u > {to}"
    )
}

/// The paths of [`reads_script`]: rustc writes a space as `\ `.
fn reads_of(lines: &str) -> Vec<PathBuf> {
    let paths = lines.lines().map(|line| line.replace("\\ ", " "));
    paths.map(PathBuf::from).collect()
}

/// The reason for each file that a failed build names in its `log` and that the upload
/// leaves out.
fn left_out(log: &str, refused: &[Refused]) -> String {
    let named = refused.iter().filter(|one| log.contains(&one.literal));
    let texts: BTreeSet<String> = named
        .map(|one| format!(" The upload does not have `{}`: {}.", one.literal, one.why))
        .collect();
    texts.into_iter().collect()
}

/// What the log of the check gets of a build in the VM: its whole log, else
/// the end of it that the run gave (it has the cargo error of a lockfile).
fn log_bytes(whole: Result<Vec<u8>, FxError>, end: &str) -> Vec<u8> {
    match whole {
        Ok(bytes) => bytes,
        Err(error) => {
            let mut bytes = format!("(the log of the VM: {error}; its end:)\n").into_bytes();
            bytes.extend_from_slice(end.as_bytes());
            if !end.ends_with('\n') {
                bytes.push(b'\n');
            }
            bytes
        }
    }
}

/// The program at `path`, with mode 0755.
fn write_program(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    };
    write().map_err(|error| format!("cannot write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temp folder")
    }

    fn write(root: &Path, name: &str, text: &str) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn a_version_channel_is_the_tag_of_its_image() {
        let dir = tree();
        let root = dir.path();
        write(
            root,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95.0\"\nprofile = \"minimal\"\ncomponents = [\"clippy\"]\n",
        );
        std::fs::create_dir_all(root.join("w/src")).expect("mkdir");
        let image = rust_image(&root.join("w")).expect("image");
        assert_eq!(
            image,
            RustImage {
                tag: "1.95.0".into(),
                channel: Some("1.95.0".into())
            }
        );
        assert_eq!(image.key(), "rust-1.95.0");
        assert_eq!(image.reference(), "docker.io/library/rust:1.95.0-trixie");
        assert_eq!(RustImage::of(Some("1.97")).tag, "1.97");
        assert_eq!(RustImage::of(Some("1.88.0")).tag, "1.88.0");
        assert_eq!(RustImage::of(Some("2.0")).tag, "2.0");
    }

    #[test]
    fn a_version_before_the_first_trixie_image_takes_the_default_image() {
        for channel in ["1.87.0", "1.87", "1.70.0", "0.9"] {
            let image = RustImage::of(Some(channel));
            assert_eq!(image.tag, DEFAULT_RUST, "{channel}");
            // rustup installs it in the VM, and its LLVM tools.
            assert_eq!(image.named_channel(), Some(channel));
        }
        assert_eq!(RustImage::of(Some("1.95.0")).named_channel(), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_reads_of_a_build_are_the_paths_of_its_dep_files() {
        let dir = tree();
        write(
            dir.path(),
            "target/release/deps/w-1.d",
            "/fx/target/w/release/deps/w-1.d: src/main.rs src/../a\\ b.md\n\n\
             src/main.rs:\nsrc/../a\\ b.md:\n/fx/target/w/release/build/w-2/out/made.rs:\n\n\
             # env-dep:OUT_DIR=/fx/target/w/release/build/w-2/out\n",
        );
        write(
            dir.path(),
            "target/release/build/w-2/build_script_build-2.d",
            "build.rs:\n/usr/local/cargo/registry/src/i/serde/src/lib.rs:\nsrc/main.rs:\n",
        );
        write(
            dir.path(),
            "target/release/w.d",
            "/fx/target/w/release/w: /w/src/main.rs\n",
        );
        // A folder of a build script with such a name.
        write(
            dir.path(),
            "target/release/build/w-2/out/conf.d/a.conf",
            "a\n",
        );
        let to = dir.path().join("reads");
        let script = reads_script(&dir.path().join("target"), &to);
        let done = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .expect("sh");
        assert!(done.status.success(), "{done:?}");
        let lines = std::fs::read_to_string(&to).expect("the list");
        assert_eq!(
            reads_of(&lines),
            ["build.rs", "src/../a b.md", "src/main.rs"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_failed_build_says_why_the_upload_does_not_have_an_included_file() {
        let refused = |literal: &str| Refused {
            literal: literal.into(),
            path: literal.into(),
            why: "git ignores it".into(),
            error: false,
        };
        let log = "error: couldn't read `src/../../kits/a.md`: No such file or directory";
        let refused = [refused("../../kits/a.md"), refused("../../kits/b.md")];
        assert_eq!(
            left_out(log, &refused),
            " The upload does not have `../../kits/a.md`: git ignores it."
        );
        assert_eq!(left_out("error: x", &refused), "");
    }

    /// The text of the upload of the worker `w` in `repo`, and what the upload leaves out
    /// with an ERROR: each file, and why.
    #[cfg(unix)]
    fn uploaded(repo: &Path) -> (String, Vec<(String, String)>) {
        use std::io::Read as _;
        let request = Request {
            folder: repo.join("w"),
            ..request("w", false)
        };
        let job = Job::new(host(), request, &repo.join("check")).expect("a job");
        let bytes = upload_of(std::slice::from_ref(&job))
            .expect("archive")
            .bytes();
        let mut text = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_end(&mut text)
            .expect("gzip");
        let errors = job.refused.iter().filter(|one| one.error);
        let errors = errors.map(|one| {
            let file = super::super::source::relative(repo, &one.path);
            (file, one.why.clone())
        });
        (
            String::from_utf8_lossy(&text).into_owned(),
            errors.collect(),
        )
    }

    #[cfg(unix)]
    fn link(target: &str, at: PathBuf) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, at)
    }

    /// A repository in a folder, with the worker `w`; the text of a secret is `TOP-SECRET`.
    #[cfg(unix)]
    fn repository(main: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tree();
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        for (name, text) in [
            ("repo/.git/HEAD", ""),
            ("repo/.gitignore", "private/\n"),
            ("repo/w/Cargo.toml", "[package]\nname = \"w\"\n"),
            ("repo/w/src/main.rs", main),
            ("repo/w/.env", "TOP-SECRET"),
            ("repo/.env", "TOP-SECRET"),
            ("repo/private/key.rs", "TOP-SECRET"),
            ("repo/.git/config", "TOP-SECRET"),
            ("repo/shared/a.rs", "SHARED-A"),
            ("outside/secret.rs", "TOP-SECRET"),
            ("outside/other.rs", "TOP-SECRET"),
        ] {
            write(&root, name, text);
        }
        (dir, root.join("repo"))
    }

    #[cfg(unix)]
    #[test]
    fn a_path_module_out_of_the_rules_is_an_error_and_not_in_the_upload() {
        let hidden = "`.env` is a name that the upload leaves out";
        for (path, file, why) in [
            ("../../.env", ".env", hidden),
            ("../.env", "w/.env", hidden),
            (
                "../../../outside/secret.rs",
                "../outside/secret.rs",
                "it is out of the repository",
            ),
            ("../../private/key.rs", "private/key.rs", "git ignores it"),
            (
                "../../link.rs",
                "../outside/secret.rs",
                "it is out of the repository",
            ),
            (
                "../../linked/secret.rs",
                "../outside/secret.rs",
                "it is out of the repository",
            ),
            ("../../env.rs", ".env", hidden),
            ("../../large.rs", "large.rs", "it is larger than 64 MiB"),
        ] {
            // Code that no build compiles.
            let main = format!("#[cfg(any())]\n#[path = \"{path}\"]\nmod a;\nfn main() {{}}\n");
            let (_dir, repo) = repository(&main);
            if path != "../.env" {
                // The folder of the worker is uploaded as it is.
                std::fs::remove_file(repo.join("w/.env")).expect("remove");
            }
            link("../outside/secret.rs", repo.join("link.rs")).expect("link");
            link("../outside", repo.join("linked")).expect("link");
            link(".env", repo.join("env.rs")).expect("link");
            let large = std::fs::File::create(repo.join("large.rs")).expect("create");
            large.set_len((64 << 20) + 1).expect("a sparse file");
            let (bytes, errors) = uploaded(&repo);
            assert!(!bytes.contains("TOP-SECRET"), "{path}");
            assert!(bytes.len() < 1 << 20, "{path}: {}", bytes.len());
            assert_eq!(errors, [(file.to_string(), why.to_string())], "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_of_the_package_out_of_the_rules_is_an_error_and_not_in_the_upload() {
        for (target, file, why) in [
            (
                "../../outside/secret.rs",
                "../outside/secret.rs",
                "it is out of the repository",
            ),
            (
                "../.env",
                ".env",
                "`.env` is a name that the upload leaves out",
            ),
            ("../private/key.rs", "private/key.rs", "git ignores it"),
            (
                "../.git/config",
                ".git/config",
                "`.git` is a name that the upload leaves out",
            ),
        ] {
            for name in ["notes.md", "src/linked.rs"] {
                let (_dir, repo) = repository("fn main() {}\n");
                std::fs::remove_file(repo.join("w/.env")).expect("remove");
                let target = format!("{}{target}", if name.contains('/') { "../" } else { "" });
                link(&target, repo.join("w").join(name)).expect("link");
                let (bytes, errors) = uploaded(&repo);
                assert!(!bytes.contains("TOP-SECRET"), "{name} -> {target}");
                assert_eq!(
                    errors,
                    [(file.to_string(), why.to_string())],
                    "{name} -> {target}"
                );
            }
        }
    }

    /// The target of a manifest, and the folder of the code, through a link.
    #[cfg(unix)]
    #[test]
    fn a_target_out_of_the_repository_is_an_error_and_not_in_the_upload() {
        let (_dir, repo) = repository("fn main() {}\n");
        std::fs::remove_file(repo.join("w/.env")).expect("remove");
        write(
            &repo,
            "w/Cargo.toml",
            "[package]\nname = \"w\"\n[lib]\npath = \"../../outside/secret.rs\"\n",
        );
        let out = |file: &str| (file.to_string(), "it is out of the repository".to_string());
        let (bytes, errors) = uploaded(&repo);
        assert!(!bytes.contains("TOP-SECRET"));
        assert_eq!(errors, [out("../outside/secret.rs")]);

        write(&repo, "w/Cargo.toml", "[package]\nname = \"w\"\n");
        std::fs::remove_dir_all(repo.join("w/src")).expect("remove");
        write(&repo, "../outside/main.rs", "TOP-SECRET");
        std::os::unix::fs::symlink("../../outside", repo.join("w/src")).expect("link");
        let (bytes, errors) = uploaded(&repo);
        assert!(!bytes.contains("TOP-SECRET"));
        assert!(errors.contains(&out("../outside")), "{errors:?}");
    }

    /// Cargo takes `.cargo/config` before `config.toml`, and goes on with a bad `rust-toolchain`.
    #[cfg(unix)]
    #[test]
    fn a_config_of_the_repository_behind_a_link_out_of_it_is_an_error() {
        for (at, target) in [
            (".cargo/config.toml", "../../outside/secret.rs"),
            ("rust-toolchain", "../outside/secret.rs"),
            ("w/rust-toolchain", "../../outside/secret.rs"),
            (".cargo", "../outside/cargo"),
        ] {
            let (_dir, repo) = repository("fn main() {}\n");
            std::fs::remove_file(repo.join("w/.env")).expect("remove");
            write(&repo, "../outside/cargo/config.toml", "TOP-SECRET");
            write(&repo, "config/cargo.toml", "SHARED-CONFIG");
            std::fs::create_dir_all(repo.join("w/.cargo")).expect("mkdir");
            link("../../config/cargo.toml", repo.join("w/.cargo/config.toml")).expect("link");
            let at = repo.join(at);
            std::fs::create_dir_all(at.parent().expect("a parent")).expect("mkdir");
            link(target, at.clone()).expect("link");
            let (bytes, errors) = uploaded(&repo);
            assert!(!bytes.contains("TOP-SECRET"), "{}", at.display());
            assert!(bytes.contains("SHARED-CONFIG"), "{}", at.display());
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].1, "it is out of the repository");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_module_and_a_link_in_the_project_are_in_the_upload() {
        let main = "#[path = \"../../shared/a.rs\"]\nmod a;\n#[path = \"../../data/t.rs\"]\nmod t;\n\
                    const T: &str = include_str!(\"../../data/t.md\");\n";
        let (_dir, repo) = repository(main);
        // Tracked, in spite of the pattern.
        write(&repo, ".gitignore", "data/\nw/gen.rs\n");
        write(&repo, "data/t.rs", "TRACKED-T");
        write(&repo, "data/t.md", "TRACKED-MD");
        write(&repo, "shared/b.md", "SHARED-B");
        std::os::unix::fs::symlink("../shared/b.md", repo.join("w/b.md")).expect("link");
        std::fs::remove_dir_all(repo.join(".git")).expect("remove");
        for args in [&["init", "-q"][..], &["add", "-f", "data"]] {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(done.status.success(), "{done:?}");
        }
        let (bytes, errors) = uploaded(&repo);
        assert_eq!(errors, []);
        for text in ["SHARED-A", "SHARED-B", "TRACKED-T", "TRACKED-MD"] {
            assert!(bytes.contains(text), "{text}");
        }
    }

    /// The config of the parent repository of a submodule, and one above each repository.
    #[cfg(unix)]
    #[test]
    fn a_config_above_the_repository_of_the_worker_has_the_rule_of_its_own_place() {
        let out = "it is out of the repository";
        for (at, target, error) in [
            (".cargo/config.toml", "../../outside/secret.rs", true),
            ("rust-toolchain", "../outside/secret.rs", true),
            (".cargo", "../outside/cargo", true),
            // Of the person who runs the check, or of an archive with no `.git`: no ERROR.
            ("../.cargo/config.toml", "../outside/secret.rs", false),
            ("../rust-toolchain.toml", "outside/secret.rs", false),
        ] {
            let (_dir, repo) = repository("fn main() {}\n");
            std::fs::remove_file(repo.join("w/.env")).expect("remove");
            write(&repo, "w/.git", "gitdir: ../.git/modules/w\n");
            write(&repo, "../outside/cargo/config.toml", "TOP-SECRET");
            write(
                &repo,
                "config/tools.toml",
                "[toolchain]\nchannel = \"1.96.0\"\n",
            );
            link("config/tools.toml", repo.join("rust-toolchain.toml")).expect("link");
            let link_at = super::super::source::lexical(&repo.join(at));
            std::fs::create_dir_all(link_at.parent().expect("a parent")).expect("mkdir");
            link(target, link_at).expect("link");
            let (bytes, errors) = uploaded(&repo);
            assert!(!bytes.contains("TOP-SECRET"), "{at}");
            // A link in the parent repository is of the project.
            assert!(bytes.contains("1.96.0"), "{at}");
            assert_eq!(rust_image(&repo.join("w")).expect("image").tag, "1.96.0");
            let whys: Vec<&str> = errors.iter().map(|(_, why)| why.as_str()).collect();
            assert_eq!(whys, if error { vec![out] } else { vec![] }, "{at}");
        }
    }

    /// Each folder of a workspace goes to the VM as it is: it must be of the project.
    #[cfg(unix)]
    #[test]
    fn a_workspace_out_of_the_repository_is_an_error_and_not_in_the_upload() {
        let w = "[package]\nname = \"w\"\n";
        let depends = "[dependencies]\nm = { path = \"../../outside/m\" }\n";
        let root = |members: &str| format!("[workspace]\nmembers = [\"w\", {members}]\n");
        for (root, w, left_out) in [
            (root("\"../outside/m\""), w.to_string(), "../outside/m"),
            // Also when it is a path dependency.
            (
                root("\"../outside/m\""),
                format!("{w}{depends}"),
                "../outside/m",
            ),
            (root("\"../outside/*\""), w.to_string(), "../outside/m"),
            (root("\"linked/*\""), w.to_string(), "../outside/m"),
            (
                String::new(),
                format!("{w}workspace = \"../../outside\"\n"),
                "../outside",
            ),
        ] {
            let (_dir, repo) = repository("fn main() {}\n");
            std::fs::remove_file(repo.join("w/.env")).expect("remove");
            if !root.is_empty() {
                write(&repo, "Cargo.toml", &root);
            }
            write(&repo, "w/Cargo.toml", &w);
            write(&repo, "../outside/Cargo.toml", "[workspace] # TOP-SECRET\n");
            write(
                &repo,
                "../outside/m/Cargo.toml",
                "[package]\nname = \"m\"\n",
            );
            write(&repo, "../outside/m/src/lib.rs", "TOP-SECRET");
            write(&repo, "../outside/m/.env", "TOP-SECRET");
            link("../outside", repo.join("linked")).expect("link");
            write(&repo, ".gitignore", ".env\nprivate/\n");
            std::fs::remove_file(repo.join("private/key.rs")).expect("remove");
            let (bytes, errors) = uploaded(&repo);
            let case = format!("{root}{w}");
            assert!(!bytes.contains("TOP-SECRET"), "{case}");
            let out = "it is out of the repository".to_string();
            assert!(
                errors.contains(&(left_out.to_string(), out)),
                "{case}: {errors:?}"
            );
        }
    }

    /// The folder of the workspace goes to the VM, with the other workers in it.
    #[cfg(unix)]
    #[test]
    fn a_file_of_the_workspace_that_git_ignores_is_not_in_the_upload() {
        let (_dir, repo) = repository("fn main() {}\n");
        write(&repo, ".gitignore", ".env\nprivate/\ndist/\n");
        write(
            &repo,
            "Cargo.toml",
            "[workspace]\nmembers = [\"w\", \"other\"]\n",
        );
        write(&repo, "other/Cargo.toml", "[package]\nname = \"other\"\n");
        write(&repo, "other/.env", "TOP-SECRET");
        write(&repo, "private/key.pem", "TOP-SECRET");
        write(&repo, "w/ui/dist/index.html", "BUILT");
        std::fs::remove_file(repo.join("private/key.rs")).expect("remove");
        let (bytes, errors) = uploaded(&repo);
        assert!(!bytes.contains("TOP-SECRET"));
        assert!(bytes.contains("BUILT") && bytes.contains("SHARED-A"));
        assert_eq!(errors, []);
    }

    /// A workspace above that excludes the worker, as the parent of a submodule does, is not
    /// the one of its build.
    #[test]
    fn a_workspace_above_that_excludes_the_worker_is_not_in_the_upload() {
        let dir = tree();
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        for (name, text) in [
            ("repo/.git/HEAD", ""),
            ("repo/Cargo.toml", "[workspace]\nexclude = [\"w\"]\n"),
            ("repo/other.txt", "OTHER"),
            ("repo/w/.git/HEAD", ""),
            ("repo/w/Cargo.toml", "[package]\nname = \"w\"\n"),
            ("repo/w/src/main.rs", "fn main() {}\n"),
        ] {
            write(&root, name, text);
        }
        let folder = root.join("repo/w");
        let closure = super::super::source::build_closure(&folder, None).expect("closure");
        assert_eq!(closure.refused, []);
        assert!(closure.files.iter().all(|file| file.starts_with(&folder)));
    }

    /// A parser quotes the line of its error: a secret behind a link is not read.
    #[cfg(unix)]
    #[test]
    fn an_error_of_a_manifest_does_not_quote_a_file_out_of_the_project() {
        for (at, target) in [
            ("w/Cargo.toml", "../../outside/secret.rs"),
            ("Cargo.toml", "../outside/secret.rs"),
            ("w/rust-toolchain.toml", "../../outside/secret.rs"),
            ("rust-toolchain.toml", ".env"),
        ] {
            let (_dir, repo) = repository("fn main() {}\n");
            let _ = std::fs::remove_file(repo.join(at));
            link(target, repo.join(at)).expect("link");
            let request = Request {
                folder: repo.join("w"),
                ..request("w", false)
            };
            match Job::new(host(), request, &repo.join("check")) {
                Ok(job) => assert!(job.refused.iter().any(|one| one.error), "{at}"),
                Err(error) => {
                    let text = error.to_string();
                    assert!(text.contains("not of the project"), "{at}: {text}");
                    assert!(!text.contains("TOP-SECRET"), "{at}: {text}");
                }
            }
        }
        // A file of the project: the line, and not its text.
        let (_dir, repo) = repository("fn main() {}\n");
        for name in ["Cargo.toml", "rust-toolchain.toml"] {
            write(
                &repo,
                &format!("w/{name}"),
                "[package]\nTOKEN: TOP-SECRET\n",
            );
            let folder = repo.join("w");
            let error = match name {
                "Cargo.toml" => super::super::source::build_closure(&folder, None).err(),
                _ => rust_image(&folder).err(),
            };
            let text = error.expect("an error").to_string();
            assert!(
                text.contains(&format!("{name} is not TOML: line 2: ")),
                "{text}"
            );
            assert!(
                !text.contains("TOP-SECRET") && !text.contains("TOKEN"),
                "{text}"
            );
        }
    }

    /// The links that the tools of a person make: they are not in the upload, and no ERROR.
    #[cfg(unix)]
    #[test]
    fn the_links_of_the_tools_of_a_rust_worker_are_no_error() {
        let (_dir, repo) = repository("fn main() {}\n");
        std::fs::remove_file(repo.join("w/.env")).expect("remove");
        write(
            &repo,
            ".gitignore",
            "private/\n.env\n.pre-commit-config.yaml\n",
        );
        write(&repo, "w/venv/pyvenv.cfg", "home = /usr/bin\n");
        std::fs::create_dir_all(repo.join("w/venv/bin")).expect("mkdir");
        for (at, target) in [
            ("w/.env", "../../outside/secret.rs"),
            ("w/.pre-commit-config.yaml", "../../outside/secret.rs"),
            ("w/venv/bin/python3", "../../../../outside/secret.rs"),
            ("w/venv/bin/python", "python3"),
        ] {
            link(target, repo.join(at)).expect("link");
        }
        let (bytes, errors) = uploaded(&repo);
        assert!(!bytes.contains("TOP-SECRET"));
        assert_eq!(errors, []);
        // A build that reads one of them says why it is not there.
        let folder = repo.join("w");
        let closure = super::super::source::build_closure(&folder, None).expect("closure");
        assert_eq!(
            left_out("couldn't read `w/.env`", &closure.refused),
            " The upload does not have `.env`: it is out of the repository."
        );
    }

    /// With no `.git`, the check does not know what is of the project.
    #[cfg(unix)]
    #[test]
    fn a_path_module_out_of_a_package_with_no_repository_is_an_error() {
        let (_dir, repo) = repository("#[path = \"../../shared/a.rs\"]\nmod a;\n");
        std::fs::remove_dir_all(repo.join(".git")).expect("remove");
        let (bytes, errors) = uploaded(&repo);
        assert!(!bytes.contains("SHARED-A"));
        let why = "the project has no `.git`, so its root is not known";
        assert_eq!(errors, [("shared/a.rs".to_string(), why.to_string())]);
    }

    /// Cargo makes each path dependency of a member in the workspace a member. With no `.git`,
    /// the workspace is the project of its members, and of no other crate in its folder.
    #[cfg(unix)]
    #[test]
    fn an_implicit_member_of_a_workspace_with_no_repository_builds() {
        let dir = tree();
        let top = std::fs::canonicalize(dir.path()).expect("canonical");
        write(
            &top,
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\nexclude = [\"out\"]\n\
             [workspace.package]\nversion = \"1.0.0\"\n",
        );
        let package = |name: &str, more: &str| {
            let text = format!("[package]\nname = \"{name}\"\n{more}");
            write(&top, &format!("{name}/Cargo.toml"), &text);
            write(&top, &format!("{name}/src/lib.rs"), "");
        };
        package("app", "[dependencies]\nmid = { path = \"../mid\" }\n");
        package(
            "mid",
            "version.workspace = true\n[dev-dependencies]\nw = { path = \"../w\" }\n\
             out = { path = \"../out\" }\n",
        );
        package("w", "version.workspace = true\n");
        for name in ["out", "alone"] {
            package(name, "workspace = \"..\"\n");
        }
        for (name, member) in [("mid", true), ("w", true), ("out", false), ("alone", false)] {
            let closure = super::super::source::build_closure(&top.join(name), None);
            let closure = closure.expect("closure");
            assert_eq!(closure.refused.is_empty(), member, "{name}");
            for file in ["Cargo.toml", "app/src/lib.rs"] {
                let has = closure.files.contains(&top.join(file));
                assert_eq!(has, member, "{name}: {file}");
            }
        }
    }

    #[test]
    fn the_glibc_step_names_each_symbol_that_a_release_does_not_have() {
        let symbols = "\
Symbol table '.dynsym' contains 8 entries:
   Num:    Value          Size Type    Bind   Vis      Ndx Name
     1: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND malloc@GLIBC_2.2.5 (2)
     2: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND strtol@GLIBC_2.38 (3)
     3: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND pidfd_spawnp@GLIBC_2.39 (4)
     4: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND sched_getattr@GLIBC_2.41 (5)
     5: 0000000000000000     0 FUNC    WEAK   DEFAULT  UND new_one@GLIBC_2.41 (5)
     6: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND _Znwm@GLIBCXX_3.4 (6)
     7: 0000000000000000     0 FUNC    GLOBAL DEFAULT [VARIANT_PCS]  UND _ZGVnN2v_tanh@GLIBC_2.40 (7)
";
        let dir = tree();
        write(
            dir.path(),
            "readelf",
            &format!("#!/bin/sh\ncat <<'E'\n{symbols}E\n"),
        );
        let run = |tool: &str| {
            let script = glibc_script(Path::new("/fx/a b")).replace("readelf", tool);
            let done = std::process::Command::new("sh")
                .args(["-c", &script])
                .output();
            let done = done.expect("sh");
            (
                done.status.success(),
                String::from_utf8_lossy(&done.stdout).into_owned(),
            )
        };
        let tool = format!("sh {}", quote(&text(&dir.path().join("readelf"))));
        assert_eq!(
            run(&tool),
            (
                true,
                "sched_getattr@GLIBC_2.41\n_ZGVnN2v_tanh@GLIBC_2.40\n".to_string()
            )
        );
        // A tool that fails is not a program with no such symbol.
        assert!(!run("false").0);
    }

    #[test]
    fn a_named_channel_takes_the_default_image() {
        for channel in [
            "stable",
            "nightly-2026-11-01",
            "beta",
            "1.97.1-x86_64-unknown-linux-gnu",
            "1",
            "1.x",
        ] {
            let image = RustImage::of(Some(channel));
            assert_eq!(image.tag, DEFAULT_RUST, "{channel}");
            assert_eq!(image.channel.as_deref(), Some(channel));
            // The VM of the worker adds the LLVM tools of this Rust.
            assert_eq!(image.named_channel(), Some(channel));
        }
    }

    #[test]
    fn no_toolchain_file_takes_the_default_image() {
        let dir = tree();
        std::fs::create_dir_all(dir.path().join("w")).expect("mkdir");
        // The temp folder has no toolchain file above it.
        if toolchain_file(&dir.path().join("w")).is_none() {
            assert_eq!(
                rust_image(&dir.path().join("w")).expect("image"),
                RustImage {
                    tag: "1.97.1".into(),
                    channel: None
                }
            );
        }
        assert_eq!(DEFAULT_RUST, "1.97.1");
        // The Rust of the image builds, and its LLVM tools read the coverage.
        for channel in [None, Some("1.95.0"), Some("1.97")] {
            assert_eq!(RustImage::of(channel).named_channel(), None, "{channel:?}");
        }
    }

    #[test]
    fn the_nearest_toolchain_file_wins_and_the_old_form_first() {
        let dir = tree();
        let root = dir.path();
        write(
            root,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.90.0\"\n",
        );
        write(
            root,
            "a/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.91.0\"\n",
        );
        write(root, "a/rust-toolchain", "nightly\n");
        std::fs::create_dir_all(root.join("a/b")).expect("mkdir");
        std::fs::create_dir_all(root.join("c")).expect("mkdir");
        assert_eq!(
            toolchain_file(&root.join("a/b")),
            Some(root.join("a/rust-toolchain"))
        );
        assert_eq!(
            rust_image(&root.join("a/b")).expect("image").tag,
            DEFAULT_RUST
        );
        assert_eq!(
            rust_image(&root.join("a/b"))
                .expect("image")
                .channel
                .as_deref(),
            Some("nightly")
        );
        assert_eq!(rust_image(&root.join("c")).expect("image").tag, "1.90.0");
    }

    #[test]
    fn a_toolchain_file_reads_in_both_forms() {
        let old = Path::new("/w/rust-toolchain");
        let toml = Path::new("/w/rust-toolchain.toml");
        assert_eq!(channel_of(old, "1.97.1\n"), Ok(Some("1.97.1".into())));
        assert_eq!(
            channel_of(old, "[toolchain]\nchannel = \"stable\"\n"),
            Ok(Some("stable".into()))
        );
        assert_eq!(
            channel_of(toml, "[toolchain]\nchannel = \"1.97\"\n"),
            Ok(Some("1.97".into()))
        );
        assert_eq!(
            channel_of(toml, "[toolchain]\npath = \"/opt/rust\"\n"),
            Ok(None)
        );
        // The one-line form is only the old file's.
        assert!(channel_of(toml, "1.97.1\n").is_err());
    }

    #[test]
    fn a_host_path_is_the_same_path_in_the_vm() {
        assert_eq!(
            guest_path(Path::new("/Users/u/workers/state")),
            PathBuf::from("/Users/u/workers/state")
        );
        assert_eq!(
            archive_name(Path::new("/home/u/workers/state/src/main.rs")),
            "home/u/workers/state/src/main.rs"
        );
    }

    #[test]
    fn a_path_of_this_host_gives_slashes_in_the_vm() {
        // Made with the separator of this host: a backslash on Windows.
        let host: PathBuf = [
            std::path::MAIN_SEPARATOR_STR,
            "Users",
            "u",
            "workers",
            "state",
        ]
        .iter()
        .collect();
        let file = host.join("src").join("main.rs");
        let guest = guest_path(&host);
        assert_eq!(guest.to_str(), Some("/Users/u/workers/state"));
        assert_eq!(archive_name(&file), "Users/u/workers/state/src/main.rs");
        assert_eq!(
            guest_join(&guest, "Cargo.toml").to_str(),
            Some("/Users/u/workers/state/Cargo.toml")
        );
        assert_eq!(
            guest_join(Path::new("/fx/build/"), "/a").to_str(),
            Some("/fx/build/a")
        );
        assert_eq!(
            guest_join(Path::new("/fx/build"), "").to_str(),
            Some("/fx/build")
        );
        let up: PathBuf = ["..", "real", "m"].iter().collect();
        assert_eq!(link_target(&up), "../real/m");
        assert_eq!(link_target(&host), "/Users/u/workers/state");
        // A `..` after a link of the host is not the `..` of the text.
        let mut deep = host.join("src");
        deep.push("..");
        deep.push("..");
        deep.push("dep");
        assert_eq!(slash_target(&deep), "/Users/u/workers/state/src/../../dep");
        assert_eq!(link_target(&deep), slash_target(&deep));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_drive_is_left_out_as_the_root() {
        assert_eq!(
            guest_path(Path::new(r"C:\Users\u\state")).to_str(),
            Some("/Users/u/state")
        );
        assert_eq!(link_target(Path::new(r"C:\Users\u\real")), "/Users/u/real");
        assert_eq!(link_target(Path::new(r"C:\p\w\..\dep")), "/p/w/../dep");
        assert_eq!(
            archive_name(Path::new(r"C:\Users\u\state\src\main.rs")),
            "Users/u/state/src/main.rs"
        );
    }

    #[test]
    fn a_lost_log_of_the_vm_keeps_the_end_that_the_run_gave() {
        let end = "error: the lock file needs to be updated but --locked was passed";
        let bytes = log_bytes(Err(FxError::bad("no file")), end);
        let text = String::from_utf8(bytes).expect("text");
        assert!(
            text.starts_with("(the log of the VM: no file; its end:)\n"),
            "{text}"
        );
        assert!(text.ends_with(&format!("{end}\n")), "{text}");
        let step = build::Command {
            args: vec!["cargo".into(), "build".into(), "--locked".into()],
            cwd: PathBuf::from("/home/u/w"),
            env: Vec::new(),
            stdout: None,
        };
        let message = build::lock_message(&step, &text).expect("the lock message");
        assert!(message.contains("in /home/u/w writes it"), "{message}");
        assert_eq!(log_bytes(Ok(b"all".to_vec()), end), b"all");
    }

    #[test]
    fn a_link_of_the_host_keeps_its_target_in_the_archive() {
        let link = |path: &str, target: &str| Symlink {
            path: PathBuf::from(path),
            target: PathBuf::from(target),
        };
        assert_eq!(
            link_entry(&link("/home/u/ws/alias", "../outside/m")),
            ("home/u/ws/alias".to_string(), "../outside/m".to_string())
        );
        assert_eq!(
            link_entry(&link("/home/u/dep", "/home/u/real/dep")),
            ("home/u/dep".to_string(), "/home/u/real/dep".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_absolute_link_keeps_its_text_on_unix() {
        let target = "/tmp/p/w/src/../../dep";
        let link = Symlink {
            path: PathBuf::from("/tmp/p/alias"),
            target: PathBuf::from(target),
        };
        assert_eq!(link_entry(&link).1, target);
    }

    #[test]
    fn a_place_in_a_folder_of_the_image_is_refused_by_name() {
        for place in [
            "/usr/src/lib/Cargo.toml",
            "/lib",
            "/var/lib/x",
            "/var/tmp/w/Cargo.toml",
            "/fx/build/x",
            "/run/x",
        ] {
            let error = check_place(Path::new(place), false).expect_err(place);
            assert_eq!(error.code(), "FX_BAD_REQUEST");
            assert!(error.to_string().starts_with(place), "{error}");
        }
        for place in [
            "/home/u/w/Cargo.toml",
            "/Users/u/w/Cargo.toml",
            "/tmp/w/Cargo.toml",
            "/opt/w/x",
            "/root/w/x",
            "/usrx/w/x",
            "/Cargo.toml",
            "/var/home/u/w/src/main.rs",
            "/var/library/x",
        ] {
            check_place(Path::new(place), false).expect(place);
        }
        // A link at the top would take the place of a folder of the image.
        let error = check_place(Path::new("/tmp"), true).expect_err("a top link");
        assert!(error.to_string().starts_with("/tmp is a link"), "{error}");
        check_place(Path::new("/tmp/ws/alias"), true).expect("a link below");
    }

    #[cfg(unix)]
    #[test]
    fn the_archive_has_the_files_and_the_links_at_their_host_paths() {
        let dir = tree();
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        std::fs::create_dir_all(root.join("ws/real/m")).expect("mkdir");
        std::fs::write(root.join("ws/real/m/Cargo.toml"), "m").expect("write");
        let mut gate = Gate::of(&root).expect("a gate");
        let file = root.join("ws/real/m/Cargo.toml");
        gate.pass(&root, &file).expect("passed");
        let file = gate.open(&file).expect("open");
        let mut archive = Archive::new();
        archive.add("h/ws/real/m/Cargo.toml", file).expect("add");
        archive.link("h/ws/alias", "real/m").expect("link");
        let bytes = archive.finish().expect("archive").bytes();
        let out = root.join("vm");
        std::fs::create_dir_all(&out).expect("mkdir");
        std::fs::write(root.join("a.tar.gz"), bytes).expect("write");
        let status = std::process::Command::new("tar")
            .arg("-xzf")
            .arg(root.join("a.tar.gz"))
            .arg("-C")
            .arg(&out)
            .status()
            .expect("tar");
        assert!(status.success());
        assert_eq!(
            std::fs::read_link(out.join("h/ws/alias")).expect("a link"),
            PathBuf::from("real/m")
        );
        assert_eq!(
            std::fs::read_to_string(out.join("h/ws/alias/Cargo.toml")).expect("through it"),
            "m"
        );
    }

    #[test]
    fn the_build_env_leaves_out_the_names_of_the_host() {
        let vars = [
            "PATH",
            "HOME",
            "TMPDIR",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "LD_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
            "SSH_AUTH_SOCK",
            "III_URL",
            "III_FX_SANDBOX_HOME",
            "SKIP_UI_BUILD",
            "RUSTFLAGS",
            "CARGO_NET_RETRY",
            // The tools of the host: the VM has its own.
            "RUSTC",
            "RUSTDOC",
            "CARGO",
            "CARGO_BUILD_RUSTC",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTDOC",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_HOST_LINKER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "CC",
            "CXX",
            "AR",
            "LD",
            "CC_x86_64_unknown_linux_gnu",
            "TARGET_CC",
            "HOST_CXX",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "CARGO_INCREMENTAL",
            "LANG",
            "BASH_FUNC_x%%",
            "1BAD",
            "",
        ]
        .map(|key| (OsString::from(key), OsString::from("v")));
        let mut vars = vars.to_vec();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            vars.push((OsString::from("NOT_TEXT"), OsString::from_vec(vec![0xff])));
        }
        let names: Vec<String> = build_env(vars).into_iter().map(|(key, _)| key).collect();
        assert_eq!(
            names,
            [
                "CARGO_INCREMENTAL",
                "CARGO_NET_RETRY",
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
                "LANG",
                "RUSTFLAGS",
                "SKIP_UI_BUILD"
            ]
        );
    }

    /// An upload takes each `.cargo/config.toml` from the worker folder up, and one can name a
    /// rustc wrapper of the host, such as `sccache`, that the VM does not have.
    const WRAPPER_CONFIG: &str = "[build]\nrustc-wrapper = \"/no/such/sccache\"\n\
                                  rustc-workspace-wrapper = \"/no/such/wrapper\"\n";

    #[test]
    fn the_build_env_sets_no_rustc_wrapper_after_the_daemon_env() {
        let plan = plan_of(&request("notes", false));
        let env = vec![("SKIP_UI_BUILD".to_string(), "1".to_string())];
        let script = build_script(&plan, &env);
        let exports: Vec<&str> = script
            .lines()
            .filter(|line| line.starts_with("export "))
            .collect();
        assert_eq!(exports.first(), Some(&"export SKIP_UI_BUILD='1'"));
        for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
            let line = format!("export {wrapper}=''");
            let at = exports.iter().position(|export| *export == line);
            assert!(at.is_some_and(|at| at > 0), "{script}");
        }
        // The coverage wrapper of a worker under test is set on its own step.
        let coverage = build_script(&plan_of(&request("state", true)), &[]);
        assert!(
            coverage.contains("RUSTC_WORKSPACE_WRAPPER='/fx/build/state/rustc-coverage' "),
            "{coverage}"
        );
    }

    /// Cargo reads an empty wrapper as no wrapper, over the config: the build env of the VM
    /// builds a crate whose cargo config names wrappers that do not exist.
    #[cfg(unix)]
    #[test]
    fn a_rustc_wrapper_of_an_uploaded_cargo_config_does_not_run() {
        let root = tempfile::tempdir().expect("dir");
        let worker = root.path().join("ws/w");
        std::fs::create_dir_all(worker.join("src")).expect("mkdir");
        std::fs::create_dir_all(root.path().join("ws/.cargo")).expect("mkdir");
        std::fs::write(root.path().join("ws/.cargo/config.toml"), WRAPPER_CONFIG).expect("write");
        std::fs::write(
            worker.join("Cargo.toml"),
            "[package]\nname = \"w\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .expect("write");
        std::fs::write(worker.join("src/main.rs"), "fn main() {}\n").expect("write");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut command = std::process::Command::new(cargo);
        command
            .args(["build", "--offline", "--quiet"])
            .current_dir(&worker)
            .env("CARGO_TARGET_DIR", root.path().join("target"));
        // As in the VM: no wrapper of the daemon's env, then the wrappers of the build env.
        for key in [
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ] {
            assert!(is_host_name(key), "{key}");
            command.env_remove(key);
        }
        for (key, value) in VM_ENV.iter().filter(|(key, _)| key.ends_with("WRAPPER")) {
            command.env(key, value);
        }
        let out = command.output().expect("cargo");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn request(name: &str, coverage: bool) -> Request {
        Request {
            name: name.into(),
            folder: PathBuf::from(format!("/home/u/workers/{name}")),
            language: Some("rust".into()),
            deploy: Some("binary".into()),
            bin: Some(name.into()),
            coverage,
            features: vec!["a".into(), "b".into()],
            ..Request::default()
        }
    }

    fn host() -> Host {
        Host {
            guest: Arch::X86_64,
        }
    }

    /// The plan of `request`, whose folder has a `Cargo.toml`.
    fn plan_of(request: &Request) -> Plan {
        let manifest = request.folder.join("Cargo.toml");
        build::plan_with(host(), request, Path::new("/t"), &|path| path == manifest).expect("plan")
    }

    #[test]
    fn the_script_of_the_worker_under_test_builds_with_its_coverage() {
        let plan = plan_of(&request("state", true));
        let env = vec![
            ("SKIP_UI_BUILD".to_string(), "1".to_string()),
            ("NOTE".to_string(), "it's".to_string()),
        ];
        assert_eq!(
            build_script(&plan, &env),
            "# The build of a worker in the builder VM of fx::check.\n\
             export SKIP_UI_BUILD='1'\n\
             export NOTE='it'\\''s'\n\
             export PATH='/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'\n\
             export HOME='/root'\n\
             export RUSTUP_HOME='/usr/local/rustup'\n\
             export CARGO_HOME='/usr/local/cargo'\n\
             export RUSTC_WRAPPER=''\n\
             export RUSTC_WORKSPACE_WRAPPER=''\n\
             export CARGO_BUILD_BUILD_DIR='/fx/target/state'\n\
             mkdir -p '/fx/build/state' '/fx/build/state/profiles' || exit $?\n\
             chmod 755 '/fx/build/state/rustc-coverage' || exit $?\n\
             printf '%s\\n' '$ cd /fx/build/state && cc -c -fPIC -O2 -o /fx/build/state/coverage.o /fx/build/state/coverage.c'\n\
             cd '/fx/build/state' || exit $?\n\
             'cc' '-c' '-fPIC' '-O2' '-o' '/fx/build/state/coverage.o' '/fx/build/state/coverage.c' || exit $?\n\
             printf '%s\\n' '$ cd /home/u/workers/state && CARGO_TARGET_DIR=/fx/target/state \
             RUSTC_WORKSPACE_WRAPPER=/fx/build/state/rustc-coverage \
             LLVM_PROFILE_FILE=/fx/build/state/profiles/%p.profraw cargo rustc --release --locked \
             --message-format=json-render-diagnostics --features a,b --bin state -- -C \
             link-arg=/fx/build/state/coverage.o > /fx/build/state/cargo-messages.json'\n\
             cd '/home/u/workers/state' || exit $?\n\
             CARGO_TARGET_DIR='/fx/target/state' RUSTC_WORKSPACE_WRAPPER='/fx/build/state/rustc-coverage' \
             LLVM_PROFILE_FILE='/fx/build/state/profiles/%p.profraw' 'cargo' 'rustc' '--release' '--locked' \
             '--message-format=json-render-diagnostics' '--features' 'a,b' '--bin' 'state' '--' '-C' \
             'link-arg=/fx/build/state/coverage.o' > '/fx/build/state/cargo-messages.json' || exit $?\n"
        );
    }

    #[test]
    fn the_script_of_another_worker_builds_without_coverage() {
        let plan = plan_of(&request("notes", false));
        let script = build_script(&plan, &[]);
        let lines: Vec<&str> = script.lines().skip(7).collect();
        assert_eq!(
            lines,
            [
                // The project can give another one in `build.build-dir`.
                "export CARGO_BUILD_BUILD_DIR='/fx/target/notes'",
                "mkdir -p '/fx/build/notes' || exit $?",
                "printf '%s\\n' '$ cd /home/u/workers/notes && CARGO_TARGET_DIR=/fx/target/notes \
                 cargo build --release --locked --message-format=json-render-diagnostics --features a,b \
                 --bin notes > /fx/build/notes/cargo-messages.json'",
                "cd '/home/u/workers/notes' || exit $?",
                "CARGO_TARGET_DIR='/fx/target/notes' 'cargo' 'build' '--release' '--locked' \
                 '--message-format=json-render-diagnostics' '--features' 'a,b' '--bin' 'notes' \
                 > '/fx/build/notes/cargo-messages.json' || exit $?",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_script_stops_at_the_first_failed_step_with_its_exit() {
        let mut plan = plan_of(&request("w", false));
        let dir = tree();
        let out = dir.path().join("out");
        let cwd = dir.path().to_path_buf();
        plan.dirs = vec![dir.path().join("made")];
        plan.steps = vec![
            build::Command {
                args: vec!["sh".into(), "-c".into(), "echo one; exit 7".into()],
                cwd: cwd.clone(),
                env: vec![("X".into(), "1".into())],
                stdout: Some(out.clone()),
            },
            build::Command {
                args: vec!["touch".into(), "never".into()],
                cwd,
                env: Vec::new(),
                stdout: None,
            },
        ];
        let status = std::process::Command::new("sh")
            .args(["-c", &build_script(&plan, &[])])
            .output()
            .expect("sh");
        assert_eq!(status.status.code(), Some(7));
        assert_eq!(std::fs::read_to_string(&out).expect("out"), "one\n");
        assert!(dir.path().join("made").is_dir());
        assert!(!dir.path().join("never").exists());
        let log = String::from_utf8_lossy(&status.stdout);
        assert!(log.starts_with("$ cd "), "{log}");
    }

    #[test]
    fn the_images_of_the_jobs_are_each_once_in_their_order() {
        let job = |name: &str, tag: &str| Job {
            request: request(name, false),
            plan: plan_of(&request(name, false)),
            image: RustImage::of(Some(tag)),
            closure: Vec::new(),
            gate: Gate::default(),
            links: Vec::new(),
            refused: Vec::new(),
        };
        let jobs = [job("a", "1.97.1"), job("b", "1.95.0"), job("c", "stable")];
        let keys: Vec<String> = images(&jobs).iter().map(RustImage::key).collect();
        assert_eq!(keys, ["rust-1.97.1", "rust-1.95.0"]);
    }

    #[test]
    fn the_probe_looks_on_the_path_of_the_builds() {
        let (_, path) = VM_ENV[0];
        assert!(
            PROBE.starts_with(&format!("export PATH={path}\n")),
            "{PROBE}"
        );
    }

    #[test]
    fn the_builder_has_the_host_cores_up_to_sixteen() {
        let cpus = builder_cpus();
        assert!((1..=BUILDER_MAX_CPUS).contains(&cpus), "{cpus}");
    }
}
