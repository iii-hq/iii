// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The build of the Rust workers of a check in a Linux VM: the builder. The
//! host needs no Rust build tools, on Linux and on a Mac.
//!
//! ```text
//!  host                                        builder VM: rust:<tag>-slim-bookworm
//!  the toolchain file above the worker ──▶ the image (and the VM image of the worker)
//!  the closure of each worker ──tar.gz──▶  /fx/src/<host path>      the same layout
//!  coverage.c, rustc-coverage, build.sh ─▶ /fx/build/<name>/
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

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use iii_sandbox_contract::NetworkMode;

use super::build::{self, Arch, BuildErrorKind, Built, Coverage, Host, Kind, Log, Plan, Request};
use super::error::FxError;
use super::report::Progress;
use super::source::Link;
use super::stack::Stack;
use super::vm::{Content, STATE, Size, Vm, archive, quote};

/// The Rust of a worker with no toolchain file.
pub const DEFAULT_RUST: &str = "1.97.1";
/// The folder of the closure in the builder VM: a host path `/a/b` is `/fx/src/a/b`.
pub const GUEST_SRC: &str = "/fx/src";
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

/// The env of each build in the VM, over the daemon's: the Rust of the image.
pub const VM_ENV: [(&str, &str); 4] = [
    (
        "PATH",
        "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
    ("RUSTUP_HOME", "/usr/local/rustup"),
    ("CARGO_HOME", "/usr/local/cargo"),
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
for t in sh tar gzip nohup cc cargo; do
  command -v "$t" >/dev/null 2>&1 || missing="$missing $t"
done
[ -z "$missing" ] || { echo "missing:$missing"; exit 3; }
mkdir -p /run/.iii-fx"#;

/// The image of the builder of a worker, from the channel of its toolchain file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RustImage {
    /// The tag: the channel when it is a version (`1.97.1`, `1.97`), else
    /// [`DEFAULT_RUST`], and rustup installs the channel in the VM.
    pub tag: String,
    /// The channel of the toolchain file, when there is one.
    pub channel: Option<String>,
}

impl RustImage {
    /// The image of `channel`; `None`: no toolchain file.
    pub fn of(channel: Option<&str>) -> RustImage {
        let tag = match channel {
            Some(channel) if is_version(channel) => channel,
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
        format!("docker.io/library/rust:{}-slim-bookworm", self.tag)
    }

    /// The Rust that builds in the VM: the channel of the toolchain file, else
    /// the Rust of the image.
    pub fn toolchain(&self) -> &str {
        self.channel.as_deref().unwrap_or(DEFAULT_RUST)
    }
}

/// `1.97.1` or `1.97`: a channel that names a Rust release.
fn is_version(channel: &str) -> bool {
    let parts: Vec<&str> = channel.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// The toolchain file that rustup reads for `folder`: the first folder from
/// it up with `rust-toolchain` or `rust-toolchain.toml`. With both, rustup
/// reads `rust-toolchain`.
pub fn toolchain_file(folder: &Path) -> Option<PathBuf> {
    folder.ancestors().find_map(|dir| {
        ["rust-toolchain", "rust-toolchain.toml"]
            .iter()
            .map(|name| dir.join(name))
            .find(|file| file.is_file())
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
    let table: toml::Table = text
        .parse()
        .map_err(|error| format!("{} is not TOML: {error}", file.display()))?;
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
    let text = std::fs::read_to_string(&file)
        .map_err(|error| FxError::bad(format!("cannot read {}: {error}", file.display())))?;
    let channel = channel_of(&file, &text).map_err(FxError::bad)?;
    Ok(RustImage::of(channel.as_deref()))
}

/// The place of the host path `host` (absolute) in the builder VM: under
/// [`GUEST_SRC`], with the same parts, so `..` and `#[path]` resolve as on the host.
/// The VM is Linux: the parts are joined with `/`, and a drive or root is left out.
pub fn guest_path(host: &Path) -> PathBuf {
    guest_join(Path::new(GUEST_SRC), &slash_path(host))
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

/// The name of `file` (a host path) in the archive of the closure, from [`GUEST_SRC`].
fn archive_name(file: &Path) -> String {
    slash_path(file)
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
    /// Its links in the VM ([`vm_link`]): the place, then what is there.
    pub links: Vec<(String, String)>,
}

impl Job {
    /// The job of the Rust worker of `request`, with its outputs under `temp`.
    pub fn new(host: Host, request: Request, temp: &Path) -> Result<Job, FxError> {
        let plan = build::plan(host, &request, temp).map_err(FxError::bad)?;
        if plan.kind != Kind::Rust {
            return Err(FxError::bad(format!(
                "`{}` is not a Rust worker that the check builds.",
                request.name
            )));
        }
        let image = rust_image(&request.folder)?;
        let closure = super::source::build_closure(&request.folder, host_cargo_home().as_deref())?;
        let links = closure
            .links
            .iter()
            .map(vm_link)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Job {
            request,
            plan,
            image,
            closure: closure.files,
            links,
        })
    }
}

/// The link of the builder VM for `link`: its place (an absolute path of a
/// manifest stays as it is; another is under [`GUEST_SRC`]) and its target.
pub fn vm_link(link: &Link) -> Result<(String, String), FxError> {
    let place = if link.absolute {
        guest_join(Path::new("/"), &slash_path(&link.place))
    } else {
        guest_path(&link.place)
    };
    let place = text(&place);
    let kept = place.is_empty() || place == "/" || place == "/fx" || place.starts_with("/fx/");
    if link.absolute && kept {
        return Err(FxError::bad(format!(
            "{} of a Cargo manifest is a place that the builder VM keeps for itself (/fx).",
            link.place.display()
        )));
    }
    Ok((place, text(&guest_path(&link.target))))
}

/// The exit of [`link_script`] when a place is taken.
pub const LINK_TAKEN: i32 = 4;

/// The script that makes each link of `links` (place, target) in the builder
/// VM. A place that is already that link stays; a place that has another
/// thing (a folder of the image, as `/tmp`) stops the script with
/// [`LINK_TAKEN`] and a line that names it: cargo would read that thing, not
/// the copy of the host.
pub fn link_script(links: &[(String, String)]) -> String {
    links
        .iter()
        .map(|(place, target)| {
            let taken = quote(&format!(
                "{place} is already in the builder VM: a Cargo manifest names it, and cargo \
                 would read what the image has there, not the copy of the host. Give a path \
                 that the image does not have, or a path relative to the manifest."
            ));
            let (place, target) = (quote(place), quote(target));
            format!(
                "if [ -L {place} ] && [ \"$(readlink {place})\" = {target} ]; then :\n\
                 elif [ -e {place} ] || [ -L {place} ]; then printf '%s\\n' {taken}; exit {LINK_TAKEN}\n\
                 else mkdir -p \"$(dirname {place})\" && ln -s {target} {place} || exit $?; fi\n"
            )
        })
        .collect()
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
    // The logs, and the tools that the host still needs, before the VM.
    let mut logs = Vec::new();
    let mut tools = Vec::new();
    for &index in group {
        let job = &jobs[index];
        let log = Log::create(temp, &job.request.name)?;
        let llvm = build::preflight(&job.plan, &job.request)
            .await
            .map_err(|message| log.error(BuildErrorKind::Tools, message))?;
        logs.push(log);
        tools.push(llvm);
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
        let files: BTreeSet<&PathBuf> = group
            .iter()
            .flat_map(|&index| &jobs[index].closure)
            .collect();
        let names: Vec<(PathBuf, String)> = files
            .into_iter()
            .map(|file| (file.clone(), archive_name(file)))
            .collect();
        let bytes = tokio::task::spawn_blocking(move || archive(&names))
            .await
            .map_err(|error| FxError::bad(format!("the archive stopped: {error}")))?
            .map_err(|error| FxError::bad(format!("the files of the build: {error}")))?;
        vm.upload_to(stack, bytes, GUEST_SRC, "the upload of the source")
            .await?;
        let links: BTreeSet<(String, String)> = group
            .iter()
            .flat_map(|&index| jobs[index].links.iter().cloned())
            .collect();
        if !links.is_empty() {
            let links: Vec<_> = links.into_iter().collect();
            let done = vm.exec(stack, &link_script(&links), SHORT).await?;
            if done.code == Some(LINK_TAKEN) {
                return Err(FxError::bad(done.output().trim().to_string()));
            }
            if !done.ok() {
                return Err(FxError::NoSandbox(format!(
                    "the links of the source in the builder VM failed: {}",
                    done.output().trim()
                )));
            }
        }
        let env = build_env(std::env::vars_os());
        let mut built = Vec::new();
        for (position, &index) in group.iter().enumerate() {
            let job = &jobs[index];
            let log = &logs[position];
            progress
                .working(&job.request.name, format!("building in {}", image.key()))
                .await;
            match build_one(
                stack,
                &vm,
                host.guest,
                job,
                &env,
                log,
                tools[position].clone(),
            )
            .await
            {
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

/// Builds one worker in the builder VM `vm`.
async fn build_one(
    stack: &Stack,
    vm: &Vm,
    guest: Arch,
    job: &Job,
    env: &[(String, String)],
    log: &Log,
    llvm_tools: Option<PathBuf>,
) -> Result<Built, FxError> {
    let (request, plan) = (&job.request, &job.plan);
    let name = &request.name;
    let build_dir = guest_join(Path::new(GUEST_BUILD), name);
    for (dir, file) in &plan.files {
        vm.write(
            stack,
            &text(&guest_join(dir, file.name)),
            Content::Text(file.content.to_string()),
        )
        .await?;
    }
    let script = guest_join(&build_dir, "build.sh");
    vm.write(
        stack,
        &text(&script),
        Content::Text(build_script(plan, env)),
    )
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
    log.write(&log_bytes(output, captured));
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
    let program = vm.read(stack, &text(&executable)).await?;
    let binary = plan.build.join(bin);
    write_program(&binary, &program).map_err(&failed)?;
    build::is_program_for(&binary, guest).map_err(&failed)?;
    let coverage = plan.tool.map(|tool| Coverage {
        tool,
        folder: request.folder.clone(),
        map_folder: Some(guest_path(&request.folder)),
        binary: Some(binary.clone()),
        llvm_tools,
    });
    Ok(Built {
        kind: Kind::Rust,
        root: plan.build.clone(),
        files: vec![binary.clone()],
        binary: Some(binary),
        coverage,
        log: log.path.clone(),
        image: Some(job.image.key()),
    })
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
        assert_eq!(
            image.reference(),
            "docker.io/library/rust:1.95.0-slim-bookworm"
        );
        assert_eq!(RustImage::of(Some("1.97")).tag, "1.97");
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
            // The host reads the coverage with the LLVM tools of this Rust.
            assert_eq!(image.toolchain(), channel);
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
        assert_eq!(RustImage::of(None).toolchain(), DEFAULT_RUST);
        assert_eq!(RustImage::of(Some("1.95.0")).toolchain(), "1.95.0");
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
    fn a_host_path_keeps_its_parts_under_fx_src() {
        assert_eq!(
            guest_path(Path::new("/Users/u/workers/state")),
            PathBuf::from("/fx/src/Users/u/workers/state")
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
        assert_eq!(guest.to_str(), Some("/fx/src/Users/u/workers/state"));
        assert_eq!(archive_name(&file), "Users/u/workers/state/src/main.rs");
        assert_eq!(
            guest_join(&guest, "Cargo.toml").to_str(),
            Some("/fx/src/Users/u/workers/state/Cargo.toml")
        );
        assert_eq!(
            guest_join(Path::new("/fx/build/"), "/a").to_str(),
            Some("/fx/build/a")
        );
        assert_eq!(
            guest_join(Path::new("/fx/src"), "").to_str(),
            Some("/fx/src")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_drive_is_left_out_as_the_root() {
        assert_eq!(
            guest_path(Path::new(r"C:\Users\u\state")).to_str(),
            Some("/fx/src/Users/u/state")
        );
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
    fn a_link_of_the_vm_is_at_the_place_that_cargo_reads() {
        let link = |place: &str, absolute: bool, target: &str| Link {
            place: PathBuf::from(place),
            absolute,
            target: PathBuf::from(target),
        };
        assert_eq!(
            vm_link(&link("/home/u/alias", false, "/home/u/real/lib")).expect("a link"),
            (
                "/fx/src/home/u/alias".to_string(),
                "/fx/src/home/u/real/lib".to_string()
            )
        );
        assert_eq!(
            vm_link(&link("/tmp/project/lib", true, "/tmp/project/lib")).expect("a link"),
            (
                "/tmp/project/lib".to_string(),
                "/fx/src/tmp/project/lib".to_string()
            )
        );
        for place in ["/fx/src/x", "/fx", "/"] {
            let error = vm_link(&link(place, true, "/x")).expect_err(place);
            assert_eq!(error.code(), "FX_BAD_REQUEST");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_link_script_makes_each_link_once_and_refuses_a_taken_place() {
        let dir = tree();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/real/lib")).expect("mkdir");
        std::fs::write(root.join("src/real/lib/Cargo.toml"), "x").expect("write");
        std::fs::create_dir_all(root.join("image/tmp")).expect("mkdir");
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("other")).expect("link");
        let at = |name: &str| root.join(name).display().to_string();
        let run = |links: &[(String, String)]| {
            std::process::Command::new("sh")
                .args(["-c", &link_script(links)])
                .output()
                .expect("sh")
        };
        let links = [(at("abs/project/lib"), at("src/real/lib"))];
        // A second run finds its own link.
        for _ in 0..2 {
            assert!(run(&links).status.success());
        }
        assert_eq!(
            std::fs::read_to_string(root.join("abs/project/lib/Cargo.toml")).expect("linked"),
            "x"
        );
        // A folder of the image, or a link to another place: refused, by name.
        for taken in ["image/tmp", "other"] {
            let out = run(&[(at(taken), at("src/real/lib"))]);
            assert_eq!(out.status.code(), Some(LINK_TAKEN), "{taken}");
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(
                said.starts_with(&format!("{} is already in the builder VM", at(taken))),
                "{said}"
            );
        }
        assert!(
            !std::fs::symlink_metadata(root.join("image/tmp"))
                .expect("there")
                .is_symlink()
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
             mkdir -p '/fx/build/state' '/fx/build/state/profiles' || exit $?\n\
             chmod 755 '/fx/build/state/rustc-coverage' || exit $?\n\
             printf '%s\\n' '$ cd /fx/build/state && cc -c -fPIC -O2 -o /fx/build/state/coverage.o /fx/build/state/coverage.c'\n\
             cd '/fx/build/state' || exit $?\n\
             'cc' '-c' '-fPIC' '-O2' '-o' '/fx/build/state/coverage.o' '/fx/build/state/coverage.c' || exit $?\n\
             printf '%s\\n' '$ cd /fx/src/home/u/workers/state && CARGO_TARGET_DIR=/fx/target/state \
             RUSTC_WORKSPACE_WRAPPER=/fx/build/state/rustc-coverage \
             LLVM_PROFILE_FILE=/fx/build/state/profiles/%p.profraw cargo rustc --release --locked \
             --message-format=json-render-diagnostics --features a,b --bin state -- -C \
             link-arg=/fx/build/state/coverage.o > /fx/build/state/cargo-messages.json'\n\
             cd '/fx/src/home/u/workers/state' || exit $?\n\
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
        let lines: Vec<&str> = script.lines().skip(5).collect();
        assert_eq!(
            lines,
            [
                "mkdir -p '/fx/build/notes' || exit $?",
                "printf '%s\\n' '$ cd /fx/src/home/u/workers/notes && CARGO_TARGET_DIR=/fx/target/notes \
                 cargo build --release --locked --message-format=json-render-diagnostics --features a,b \
                 --bin notes > /fx/build/notes/cargo-messages.json'",
                "cd '/fx/src/home/u/workers/notes' || exit $?",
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
            links: Vec::new(),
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
