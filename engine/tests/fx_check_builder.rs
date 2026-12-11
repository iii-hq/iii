// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The builder VM of `fx::check` on the stack of this build: Rust workers
//! built in a Linux VM of the `rust:<version>-slim-bookworm` image, with no
//! Rust tool on the host. Ignored: they boot microVMs and pull the image.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default:
//!   the user's).
//! - `III_FX_BUILD_WORKER`: a real Rust worker folder, for the last test.
//!
//! ```text
//! cargo test -p iii --test fx_check_builder -- --ignored --nocapture --test-threads 1 \
//!     --skip a_real_rust_worker_builds_with_coverage_and_its_folder_does_not_change
//! III_FX_BUILD_WORKER=<workers>/state cargo test -p iii --test fx_check_builder \
//!     a_real_rust_worker -- --ignored --nocapture
//! ```
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime};

use iii_compose::fx::build::{Arch, Built, Host, Kind, Request, elf_arch};
use iii_compose::fx::builder::{self, DEFAULT_RUST, Job};
use iii_compose::fx::error::FxError;
use iii_compose::fx::live::build_request;
use iii_compose::fx::report::Progress;
use iii_compose::fx::stack::{ADAPTER_ENV, Options, Sandbox, Stack};
use iii_compose::fx::target::read_manifest;

/// The user's HOME, before the first test moved it.
static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();

/// The first test moves HOME to the target folder before any thread of its
/// own, so the `iii ps` markers stay out of the user's `~/.iii`.
fn private_home() -> Option<PathBuf> {
    USER_HOME
        .get_or_init(|| {
            let user = std::env::var_os("HOME").map(PathBuf::from);
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-builder-home");
            fs::create_dir_all(&home).expect("a private HOME");
            // SAFETY: no thread of this binary runs a test now (one test at a time).
            unsafe { std::env::set_var("HOME", &home) };
            user
        })
        .clone()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }
}

/// Each path under `folder`, with its size and mtime. Links are not followed.
fn listing(folder: &Path) -> BTreeMap<PathBuf, (u64, Option<SystemTime>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u64, Option<SystemTime>)>) {
        for entry in fs::read_dir(dir).expect("a folder") {
            let entry = entry.expect("an entry");
            let meta = fs::symlink_metadata(entry.path()).expect("meta");
            let key = entry
                .path()
                .strip_prefix(root)
                .expect("under")
                .to_path_buf();
            if meta.is_dir() {
                walk(root, &entry.path(), out);
                out.insert(key, (0, None));
            } else {
                out.insert(key, (meta.len(), meta.modified().ok()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(folder, folder, &mut out);
    out
}

/// A Rust worker with a build script, a library and a binary, and a lockfile
/// written by hand: no Rust tool on the host.
fn rust_worker(root: &Path, name: &str, lock: bool) -> PathBuf {
    let folder = root.join(name);
    write(
        &folder,
        &[
            (
                "Cargo.toml",
                &format!(
                    "[workspace]\n\n[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                     [lib]\nname = \"hello\"\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"{name}\"\npath = \"src/main.rs\"\n"
                ),
            ),
            (
                "build.rs",
                "fn main() {\n    println!(\"cargo:rustc-env=HELLO=hello\");\n}\n",
            ),
            (
                "src/lib.rs",
                "pub fn greet() -> &'static str {\n    env!(\"HELLO\")\n}\n",
            ),
            (
                "src/main.rs",
                "fn main() {\n    println!(\"{}\", hello::greet());\n}\n",
            ),
            ("cases.json", "{}"),
        ],
    );
    if lock {
        write(
            &folder,
            &[(
                "Cargo.lock",
                &format!(
                    "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\n\
                     version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"
                ),
            )],
        );
    }
    fs::canonicalize(folder).expect("canonical")
}

/// Gives `worker` (from [`rust_worker`]) two path dependencies at places of
/// the host: `alias` through a link of the host, and `abs` at an absolute
/// path, with a version from its workspace and a relative path dependency.
fn with_placed_dependencies(root: &Path, worker: &Path) {
    let lib = |name: &str, version: &str| {
        format!(
            "[package]\nname = \"{name}\"\n{version}edition = \"2021\"\n[lib]\npath = \"lib.rs\"\n"
        )
    };
    write(
        root,
        &[
            (
                "real/alias/Cargo.toml",
                &lib("alias", "version = \"0.1.0\"\n"),
            ),
            ("real/alias/lib.rs", ""),
            (
                "absws/Cargo.toml",
                "[workspace]\nmembers = [\"abs\", \"child\"]\n[workspace.package]\nversion = \"0.1.0\"\n",
            ),
            (
                "absws/abs/Cargo.toml",
                &format!(
                    "{}[dependencies]\nchild = {{ path = \"../child\" }}\n",
                    lib("abs", "version.workspace = true\n")
                ),
            ),
            ("absws/abs/lib.rs", ""),
            (
                "absws/child/Cargo.toml",
                &lib("child", "version = \"0.1.0\"\n"),
            ),
            ("absws/child/lib.rs", ""),
        ],
    );
    std::os::unix::fs::symlink(root.join("real/alias"), root.join("alias")).expect("a link");
    let name = worker.file_name().expect("a name").to_string_lossy();
    let manifest = fs::read_to_string(worker.join("Cargo.toml")).expect("the manifest");
    let manifest = format!(
        "{manifest}\n[dependencies]\nalias = {{ path = \"../alias\" }}\nabs = {{ path = \"{}\" }}\n",
        root.join("absws/abs").display()
    );
    let lock = format!(
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\n\
         version = 4\n\n[[package]]\nname = \"abs\"\nversion = \"0.1.0\"\ndependencies = [\n \"child\",\n]\n\n\
         [[package]]\nname = \"alias\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"child\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [\n \"abs\",\n \"alias\",\n]\n"
    );
    write(worker, &[("Cargo.toml", &manifest), ("Cargo.lock", &lock)]);
}

/// The worker `linked`, a member of the workspace `lws` with two members at
/// places of the host: `alias` (a link to `../lout/m`, which inherits the
/// path dependency `lext` from `lws`), and `labs` at an absolute path, with an
/// absolute `package.workspace` and a version from it. Its `src` is a link to
/// `../../lsrc`, whose `#[path]` module is through the link `lalias -> lreal`.
fn linked_workspace(root: &Path) -> PathBuf {
    let lib = |name: &str, more: &str| {
        format!(
            "[package]\nname = \"{name}\"\n{more}edition = \"2021\"\n[lib]\npath = \"lib.rs\"\n"
        )
    };
    write(
        root,
        &[
            (
                "lws/Cargo.toml",
                &format!(
                    "[workspace]\nresolver = \"2\"\nmembers = [\"linked\", \"alias\", \"{}\"]\n\
                     [workspace.package]\nversion = \"0.1.0\"\n\
                     [workspace.dependencies]\nlext = {{ path = \"../lext\" }}\n",
                    root.join("labs").display()
                ),
            ),
            (
                "lws/Cargo.lock",
                "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\n\
                 version = 4\n\n[[package]]\nname = \"labs\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"lext\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"linked\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"lm\"\nversion = \"0.1.0\"\ndependencies = [\n \"lext\",\n]\n",
            ),
            (
                "lws/linked/Cargo.toml",
                "[package]\nname = \"linked\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "lsrc/main.rs",
                "#[path = \"../lalias/x.rs\"]\nmod x;\n\nfn main() {\n    println!(\"{}\", x::name());\n}\n",
            ),
            (
                "lreal/x.rs",
                "pub fn name() -> &'static str {\n    \"linked\"\n}\n",
            ),
            (
                "lout/m/Cargo.toml",
                &format!(
                    "{}[dependencies]\nlext = {{ workspace = true }}\n",
                    lib("lm", "version = \"0.1.0\"\n")
                ),
            ),
            ("lout/m/lib.rs", ""),
            ("lext/Cargo.toml", &lib("lext", "version = \"0.1.0\"\n")),
            ("lext/lib.rs", ""),
            (
                "labs/Cargo.toml",
                &lib(
                    "labs",
                    &format!(
                        "workspace = \"{}\"\nversion.workspace = true\n",
                        root.join("lws").display()
                    ),
                ),
            ),
            ("labs/lib.rs", ""),
        ],
    );
    std::os::unix::fs::symlink("../lout/m", root.join("lws/alias")).expect("a link");
    std::os::unix::fs::symlink("../../lsrc", root.join("lws/linked/src")).expect("a link");
    std::os::unix::fs::symlink("lreal", root.join("lalias")).expect("a link");
    root.join("lws/linked")
}

fn request(name: &str, folder: &Path, coverage: bool) -> Request {
    Request {
        name: name.to_string(),
        folder: folder.to_path_buf(),
        language: Some("rust".to_string()),
        deploy: Some("binary".to_string()),
        bin: Some(name.to_string()),
        coverage,
        ..Request::default()
    }
}

fn host() -> Host {
    Host::current().expect("a host with a VM")
}

/// The binary has the LLVM coverage map (`-C instrument-coverage`).
fn has_coverage_map(binary: &Path) -> bool {
    let bytes = fs::read(binary).expect("the binary");
    bytes.windows(13).any(|w| w == b"__llvm_covmap")
}

/// Runs the binary on the host when the host is the guest (Linux).
fn run_here(binary: &Path, env: &[(&str, &Path)]) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let out = Command::new(binary)
        .envs(env.iter().map(|(k, v)| (*k, *v)))
        .output()
        .expect("run");
    assert!(out.status.success(), "{binary:?}: {out:?}");
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn assert_program(built: &Built, temp: &Path, name: &str) -> PathBuf {
    let binary = built.binary.clone().expect("a binary");
    assert_eq!(binary, temp.join("build").join(name).join(name));
    let head = fs::read(&binary).expect("the binary");
    assert_eq!(elf_arch(&head), Some(host().guest), "{binary:?}");
    assert_eq!(built.files, std::slice::from_ref(&binary));
    assert_eq!(built.root, binary.parent().expect("a folder"));
    assert_eq!(built.kind, Kind::Rust);
    assert_eq!(
        built.image.as_deref(),
        Some(format!("rust-{DEFAULT_RUST}").as_str())
    );
    binary
}

/// Starts a stack with the adapter and the images of `jobs`, runs the
/// builder, and closes the stack.
fn build(jobs: &[Job], temp: &Path) -> Result<Vec<Built>, FxError> {
    let home = private_home();
    let binary = std::env::var_os(ADAPTER_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {ADAPTER_ENV} to a sandbox-libkrun with network.policy"));
    let mut sandbox = Sandbox::new(binary);
    sandbox.home = std::env::var_os("III_FX_E2E_HOME")
        .map(PathBuf::from)
        .or(home);
    sandbox.custom_images = builder::images(jobs)
        .iter()
        .map(|image| (image.key(), image.reference()))
        .collect();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let mut options = Options::with_binary(env!("CARGO_BIN_EXE_iii"));
        options.temp_root = root.path().to_path_buf();
        let mut stack = Stack::start(&options).await.expect("the stack");
        stack.start_sandbox(&sandbox).await.expect("the adapter");
        let began = Instant::now();
        let built = builder::build_rust(&stack, host(), jobs, temp, &Progress::default()).await;
        eprintln!("the builder took {} s", began.elapsed().as_secs());
        if built.is_err() {
            let _ = fs::copy(stack.adapter_log(), temp.join("adapter.log"));
        }
        stack.close().await;
        built
    })
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn rust_workers_build_in_the_builder_vm() {
    let dir = tempfile::tempdir().expect("a temp folder");
    let root = fs::canonicalize(dir.path()).expect("canonical");
    // As rustup reads it: the image of the builder, and the host LLVM tools of the coverage.
    write(
        &root,
        &[(
            "rust-toolchain.toml",
            &format!("[toolchain]\nchannel = \"{DEFAULT_RUST}\"\n"),
        )],
    );
    let covered = rust_worker(&root, "hello", true);
    let plain = rust_worker(&root, "plain", true);
    with_placed_dependencies(&root, &plain);
    // A `build.target` of the worker's cargo config: cargo names the place.
    let targeted = rust_worker(&root, "targeted", true);
    let triple = match host().guest {
        Arch::X86_64 => "x86_64-unknown-linux-gnu",
        Arch::Aarch64 => "aarch64-unknown-linux-gnu",
    };
    write(
        &targeted,
        &[(
            ".cargo/config.toml",
            &format!("[build]\ntarget = \"{triple}\"\n"),
        )],
    );
    let linked = linked_workspace(&root);
    let before: Vec<_> = [&covered, &plain, &targeted, &linked]
        .iter()
        .map(|folder| listing(folder))
        .collect();
    let temp = root.join("check");
    let jobs: Vec<Job> = [
        request("hello", &covered, true),
        request("plain", &plain, false),
        request("targeted", &targeted, true),
        request("linked", &linked, false),
    ]
    .into_iter()
    .map(|request| Job::new(host(), request, &temp).expect("a job"))
    .collect();
    assert_eq!(builder::images(&jobs).len(), 1);

    let built = build(&jobs, &temp).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(built.len(), 4);
    for (folder, before) in [&covered, &plain, &targeted, &linked].iter().zip(&before) {
        assert_eq!(&listing(folder), before, "the build changed {folder:?}");
    }

    let binary = assert_program(&built[0], &temp, "hello");
    let coverage = built[0].coverage.clone().expect("coverage");
    assert_eq!(coverage.tool.as_str(), "llvm");
    assert_eq!(coverage.folder, covered);
    assert_eq!(coverage.binary, Some(binary.clone()));
    assert!(has_coverage_map(&binary));
    let log = fs::read_to_string(&built[0].log).expect("the log");
    assert!(log.contains("$ cd /fx/build/hello && cc -c"), "{log}");
    assert!(log.contains("cargo rustc --release --locked"), "{log}");
    // The coverage object is linked: it writes the pid, and LLVM its profile at exit.
    let run = root.join("run");
    let output = run_here(
        &binary,
        &[
            ("III_FX_COVERAGE_PIDS", &run.join("pids")),
            ("LLVM_PROFILE_FILE", &run.join("worker.profraw")),
        ],
    );
    if let Some(output) = output {
        assert_eq!(output, "hello\n");
        assert_eq!(fs::read_dir(run.join("pids")).expect("pids").count(), 1);
        assert!(run.join("worker.profraw").is_file());
        // The host LLVM tools of the worker's Rust read the profile of the VM build.
        let tools = coverage.llvm_tools.clone().expect("the LLVM tools");
        let merged = Command::new(tools.join("llvm-profdata"))
            .args(["merge", "-sparse"])
            .arg(run.join("worker.profraw"))
            .arg("-o")
            .arg(run.join("worker.profdata"))
            .output()
            .expect("llvm-profdata");
        assert!(merged.status.success(), "{merged:?}");
    }

    let binary = assert_program(&built[1], &temp, "plain");
    assert_eq!(built[1].coverage, None);
    assert!(!has_coverage_map(&binary));
    if let Some(output) = run_here(&binary, &[]) {
        assert_eq!(output, "hello\n");
    }

    let binary = assert_program(&built[2], &temp, "targeted");
    assert!(has_coverage_map(&binary));
    let log = fs::read_to_string(&built[2].log).expect("the log");
    assert!(
        !log.contains("--target"),
        "the target comes from the config: {log}"
    );

    // The members at places of the host load as on the host.
    let binary = assert_program(&built[3], &temp, "linked");
    if let Some(output) = run_here(&binary, &[]) {
        assert_eq!(output, "linked\n");
    }
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
fn a_rust_worker_with_no_lock_is_refused_and_left_as_it_is() {
    let dir = tempfile::tempdir().expect("a temp folder");
    let root = fs::canonicalize(dir.path()).expect("canonical");
    let folder = rust_worker(&root, "hello", false);
    let before = listing(&folder);
    let temp = root.join("check");
    let job = Job::new(host(), request("hello", &folder, false), &temp).expect("a job");
    let error = build(&[job], &temp).expect_err("no lock");
    let FxError::BuildFailed { message, log, tail } = &error else {
        panic!("not a build failure: {error}");
    };
    assert!(
        message.contains("Commit an up-to-date Cargo.lock"),
        "{message}"
    );
    // The fix is named in the host folder, not in the VM.
    assert!(
        message.contains(&format!("in {} writes it", folder.display())),
        "{message}"
    );
    assert!(tail.contains("--locked was passed"), "{tail}");
    assert_eq!(
        log.as_deref(),
        Some(temp.join("logs/build-hello.log").as_path())
    );
    assert!(!folder.join("Cargo.lock").exists());
    assert_eq!(listing(&folder), before);
}

#[test]
#[ignore = "needs III_FX_BUILD_WORKER=<a Rust worker folder>, and boots a microVM"]
fn a_real_rust_worker_builds_with_coverage_and_its_folder_does_not_change() {
    let folder = PathBuf::from(
        std::env::var_os("III_FX_BUILD_WORKER").expect("III_FX_BUILD_WORKER: a worker folder"),
    );
    let folder = fs::canonicalize(folder).expect("canonical");
    let name = read_manifest(&folder)
        .expect("the manifest")
        .and_then(|manifest| manifest.name)
        .expect("a name in iii.worker.yaml");
    let before = listing(&folder);
    let dir = tempfile::tempdir().expect("a temp folder");
    let temp = dir.path().join("check");
    let request = build_request(&name, folder.clone(), true).expect("the request");
    let job = Job::new(host(), request, &temp).expect("a job");
    eprintln!(
        "{name}: {} files to upload, image {}",
        job.closure.len(),
        job.image.reference()
    );
    let built = build(std::slice::from_ref(&job), &temp).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(listing(&folder), before, "the build changed {folder:?}");
    let binary = built[0].binary.clone().expect("a binary");
    assert!(has_coverage_map(&binary));
    println!(
        "{name}: binary {} bytes, log {}",
        fs::metadata(&binary).expect("the binary").len(),
        built[0].log.display()
    );
}
