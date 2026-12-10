// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Live builds of `fx::build` (ignored: they need the host tools).
//!
//! ```text
//! cargo test -p iii-compose --test fx_build -- --ignored --nocapture --skip a_real_worker
//! III_FX_BUILD_WORKER=<workers>/state cargo test -p iii-compose --test fx_build \
//!     a_real_worker -- --ignored --nocapture
//! ```
//!
//! `III_FX_BUILD_TEMP`: the folder of the temp folders (a Rust build is large).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime};

use iii_compose::fx::build::{
    Arch, BuildErrorKind, Built, Host, Kind, ProjectLibrary, Request, build, elf_arch,
};
use iii_compose::fx::live::build_request;
use iii_compose::fx::target::read_manifest;
use iii_fx_coverage::Tool;
use tempfile::TempDir;

fn temp() -> TempDir {
    match std::env::var_os("III_FX_BUILD_TEMP") {
        Some(dir) => {
            fs::create_dir_all(&dir).unwrap();
            tempfile::tempdir_in(dir).unwrap()
        }
        None => tempfile::tempdir().unwrap(),
    }
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// Each path under `folder`, with its size and mtime. Links are not followed.
fn listing(folder: &Path) -> BTreeMap<PathBuf, (u64, Option<SystemTime>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u64, Option<SystemTime>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            let key = entry.path().strip_prefix(root).unwrap().to_path_buf();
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

fn assert_same(before: &BTreeMap<PathBuf, (u64, Option<SystemTime>)>, folder: &Path) {
    let after = listing(folder);
    let changed: Vec<_> = after
        .iter()
        .filter(|(path, meta)| before.get(*path) != Some(meta))
        .map(|(path, _)| path.clone())
        .chain(before.keys().filter(|p| !after.contains_key(*p)).cloned())
        .collect();
    assert!(
        changed.is_empty(),
        "the build changed {folder:?}: {changed:?}"
    );
}

fn guest() -> Arch {
    Host::current().unwrap().guest
}

fn assert_program(built: &Built) -> PathBuf {
    let binary = built.binary.clone().expect("a binary");
    let head = fs::read(&binary).unwrap();
    assert_eq!(elf_arch(&head), Some(guest()), "{binary:?}");
    assert_eq!(built.files, std::slice::from_ref(&binary));
    assert_eq!(built.root, binary.parent().unwrap());
    binary
}

/// The binary has the LLVM coverage map (`-C instrument-coverage`).
fn has_coverage_map(binary: &Path) -> bool {
    let bytes = fs::read(binary).unwrap();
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
        .unwrap();
    assert!(out.status.success(), "{binary:?}: {out:?}");
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn rust_fixture(root: &Path) -> PathBuf {
    let folder = rust_source(root);
    // The build is `--locked`: the worker has an up-to-date lock.
    let status = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&folder)
        .status()
        .unwrap();
    assert!(status.success());
    folder
}

fn rust_source(root: &Path) -> PathBuf {
    let folder = root.join("hello");
    write(
        &folder,
        &[
            (
                "Cargo.toml",
                "[workspace]\n\n[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [lib]\nname = \"hello\"\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"hello\"\npath = \"src/main.rs\"\n",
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
    folder
}

fn go_fixture(root: &Path) -> PathBuf {
    let folder = root.join("stock");
    write(
        &folder,
        &[
            ("go.mod", "module example.com/stock\n\ngo 1.21\n"),
            (
                "main.go",
                "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"stock\")\n}\n",
            ),
            ("cases.json", "{}"),
        ],
    );
    folder
}

fn request(name: &str, folder: &Path, language: &str, coverage: bool) -> Request {
    Request {
        name: name.to_string(),
        folder: folder.to_path_buf(),
        language: Some(language.to_string()),
        deploy: Some("binary".to_string()),
        bin: Some(name.to_string()),
        coverage,
        ..Request::default()
    }
}

fn profiles(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.path().extension().is_some_and(|x| x == "profraw"))
            })
            .count()
    })
}

#[tokio::test]
#[ignore = "needs cargo, cc and the llvm-tools of rustup"]
async fn a_rust_worker_builds_with_coverage_for_the_vm() {
    let dir = temp();
    let folder = rust_fixture(dir.path());
    let before = listing(&folder);
    let check = dir.path().join("check");
    let built = build(
        Host::current().unwrap(),
        &request("hello", &folder, "rust", true),
        &check,
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    assert_eq!(built.kind, Kind::Rust);
    let binary = assert_program(&built);
    let coverage = built.coverage.clone().unwrap();
    assert_eq!(coverage.tool, Tool::Llvm);
    assert_eq!(coverage.folder, folder);
    assert_eq!(coverage.binary, Some(binary.clone()));
    assert!(coverage.llvm_tools.unwrap().join("llvm-cov").exists());
    assert!(has_coverage_map(&binary));
    // The instrumented build script wrote its profile into the check, not the folder.
    assert!(profiles(&check.join("build/hello/profiles")) >= 1);
    assert_same(&before, &folder);

    // The coverage object is linked: it writes the pid, and LLVM its profile at exit.
    let run = dir.path().join("run");
    let output = run_here(
        &binary,
        &[
            ("III_FX_COVERAGE_PIDS", &run.join("pids")),
            ("LLVM_PROFILE_FILE", &run.join("worker.profraw")),
        ],
    );
    if let Some(output) = output {
        assert_eq!(output, "hello\n");
        assert_eq!(fs::read_dir(run.join("pids")).unwrap().count(), 1);
        assert!(run.join("worker.profraw").is_file());
    }
}

#[tokio::test]
#[ignore = "needs cargo"]
async fn a_rust_dependency_builds_without_coverage() {
    let dir = temp();
    let folder = rust_fixture(dir.path());
    let before = listing(&folder);
    let check = dir.path().join("check");
    let built = build(
        Host::current().unwrap(),
        &request("hello", &folder, "rust", false),
        &check,
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    let binary = assert_program(&built);
    assert_eq!(built.coverage, None);
    assert!(!has_coverage_map(&binary));
    assert!(!check.join("build/hello/profiles").exists());
    assert_same(&before, &folder);
    if let Some(output) = run_here(&binary, &[]) {
        assert_eq!(output, "hello\n");
    }
}

/// A `build.target` in the worker's cargo config: the program is in
/// `target/<triple>/release`, where cargo says it is.
#[tokio::test]
#[ignore = "needs cargo, cc and the llvm-tools of rustup"]
async fn a_rust_worker_with_a_build_target_is_found_where_cargo_puts_it() {
    let Some(triple) = native_triple() else {
        return;
    };
    for coverage in [false, true] {
        let dir = temp();
        let folder = rust_fixture(dir.path());
        write(
            &folder,
            &[(
                ".cargo/config.toml",
                &format!("[build]\ntarget = \"{triple}\"\n"),
            )],
        );
        let check = dir.path().join("check");
        let built = build(
            Host::current().unwrap(),
            &request("hello", &folder, "rust", coverage),
            &check,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
        let binary = assert_program(&built);
        assert_eq!(
            binary,
            check.join(format!("build/hello/target/{triple}/release/hello"))
        );
        if coverage {
            assert_eq!(built.coverage.unwrap().binary, Some(binary));
        }
    }
}

/// The Mac build (`cargo-zigbuild`, `zig cc`) for the arch of this host: on
/// Linux too, with `cargo-zigbuild` and `zig` in PATH. rustc gives the linker
/// `-u __llvm_profile_runtime`, and zig cc reads the symbol as a file.
#[tokio::test]
#[ignore = "needs cargo-zigbuild, zig and the llvm-tools of rustup"]
async fn a_rust_worker_builds_with_coverage_through_zig() {
    let dir = temp();
    let folder = rust_fixture(dir.path());
    let check = dir.path().join("check");
    let host = Host {
        guest: guest(),
        toolchain: iii_compose::fx::build::Toolchain::Zig,
    };
    let built = build(host, &request("hello", &folder, "rust", true), &check)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    let binary = assert_program(&built);
    assert!(has_coverage_map(&binary));
    let run = dir.path().join("run");
    let output = run_here(
        &binary,
        &[
            ("III_FX_COVERAGE_PIDS", &run.join("pids")),
            ("LLVM_PROFILE_FILE", &run.join("worker.profraw")),
        ],
    );
    if let Some(output) = output {
        assert_eq!(output, "hello\n");
        assert!(run.join("worker.profraw").is_file());
    }
}

/// The Rust target of the VM when the host builds with its own tools (Linux).
fn native_triple() -> Option<&'static str> {
    let host = Host::current().ok()?;
    (host.toolchain == iii_compose::fx::build::Toolchain::Native).then(|| host.guest.triple())
}

#[tokio::test]
#[ignore = "needs cargo"]
async fn a_rust_worker_with_no_lock_is_refused_and_left_as_it_is() {
    let dir = temp();
    let folder = rust_source(dir.path());
    let before = listing(&folder);
    let error = build(
        Host::current().unwrap(),
        &request("hello", &folder, "rust", false),
        &dir.path().join("check"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, BuildErrorKind::Failed);
    assert!(
        error.message.contains("Commit an up-to-date Cargo.lock"),
        "{}",
        error.message
    );
    assert!(error.tail.contains("--locked was passed"), "{}", error.tail);
    assert!(!folder.join("Cargo.lock").exists());
    assert_same(&before, &folder);
}

#[tokio::test]
#[ignore = "needs go"]
async fn a_go_worker_builds_with_coverage_for_the_vm() {
    let dir = temp();
    let folder = go_fixture(dir.path());
    let before = listing(&folder);
    let check = dir.path().join("check");
    let built = build(
        Host::current().unwrap(),
        &request("stock", &folder, "go", true),
        &check,
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    assert_eq!(built.kind, Kind::Go);
    let binary = assert_program(&built);
    assert_eq!(built.coverage.as_ref().map(|c| c.tool), Some(Tool::GoCover));
    // The copy has the added file; cases.json stays out of it.
    let copy = check.join("build/stock/src");
    assert!(copy.join("zz_iii_fx_coverage.go").is_file());
    assert!(!copy.join("cases.json").exists());
    assert_same(&before, &folder);

    let run = dir.path().join("run");
    fs::create_dir_all(run.join("cover")).unwrap();
    let output = run_here(
        &binary,
        &[
            ("III_FX_COVERAGE_PIDS", &run.join("pids")),
            ("GOCOVERDIR", &run.join("cover")),
        ],
    );
    if let Some(output) = output {
        assert_eq!(output, "stock\n");
        assert_eq!(fs::read_dir(run.join("pids")).unwrap().count(), 1);
        let meta = fs::read_dir(run.join("cover"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with("covmeta."));
        assert!(meta, "no covmeta file");
    }

    let dep = build(
        Host::current().unwrap(),
        &request("stock", &folder, "go", false),
        &dir.path().join("check-dep"),
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    assert_program(&dep);
    assert_eq!(dep.coverage, None);
    assert_same(&before, &folder);
}

/// A project with a Go library made by hand, as `fx::generate` makes it, and
/// a worker in `workers/stock` that requires and replaces it.
fn go_library_fixture(root: &Path) -> (PathBuf, PathBuf) {
    let header = "// iii:generated by fx::generate. Do not edit.\n";
    write(
        root,
        &[
            (
                "worker-clients/go/go.mod",
                &format!("{header}module worker-clients\n\ngo 1.21\n"),
            ),
            (
                "worker-clients/go/state/state.go",
                &format!("{header}package state\n\nfunc Name() string {{ return \"state\" }}\n"),
            ),
            (
                "workers/stock/go.mod",
                "module example.com/stock\n\ngo 1.21\n\nrequire worker-clients v0.0.0\n\n\
                 replace worker-clients => ../../worker-clients/go\n",
            ),
            (
                "workers/stock/main.go",
                "package main\n\nimport (\n\t\"fmt\"\n\n\t\"worker-clients/state\"\n)\n\n\
                 func main() {\n\tfmt.Println(state.Name())\n}\n",
            ),
        ],
    );
    (root.join("workers/stock"), root.join("worker-clients"))
}

#[tokio::test]
#[ignore = "needs go"]
async fn a_go_worker_with_a_relative_replace_to_the_library_builds() {
    let dir = temp();
    let project = dir.path().join("project");
    let (folder, library) = go_library_fixture(&project);
    let before = listing(&folder);
    let mut with_coverage = request("stock", &folder, "go", true);
    with_coverage.library = Some(ProjectLibrary {
        project: project.clone(),
        folder: library,
    });
    let check = dir.path().join("check");
    let built = build(Host::current().unwrap(), &with_coverage, &check)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    let binary = assert_program(&built);
    assert!(
        check
            .join("build/stock/root/worker-clients/go/state/state.go")
            .is_file()
    );
    assert_same(&before, &folder);
    let run = dir.path().join("run");
    fs::create_dir_all(run.join("cover")).unwrap();
    let output = run_here(
        &binary,
        &[
            ("III_FX_COVERAGE_PIDS", &run.join("pids")),
            ("GOCOVERDIR", &run.join("cover")),
        ],
    );
    if let Some(output) = output {
        assert_eq!(output, "state\n");
    }
    // A dependency builds in its folder, where the path resolves too.
    let dep = build(
        Host::current().unwrap(),
        &request("stock", &folder, "go", false),
        &dir.path().join("check-dep"),
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    assert_program(&dep);
    // With no library, the copy has no `../../worker-clients/go`.
    let alone = build(
        Host::current().unwrap(),
        &request("stock", &folder, "go", true),
        &dir.path().join("check-alone"),
    )
    .await
    .expect_err("the replace does not resolve");
    assert_eq!(alone.kind, BuildErrorKind::Failed);
    assert_same(&before, &folder);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs go"]
async fn a_go_worker_builds_with_a_linked_library_and_says_when_its_place_is_lost() {
    // `project/worker-clients` links to `shared/clients`: the check gives the
    // canonical folders, and the project is the folder of the compose file.
    let dir = temp();
    let top = fs::canonicalize(dir.path()).unwrap();
    let project = top.join("project");
    let (folder, library) = go_library_fixture(&project);
    fs::create_dir_all(top.join("shared")).unwrap();
    fs::rename(&library, top.join("shared/clients")).unwrap();
    std::os::unix::fs::symlink("../shared/clients", &library).unwrap();
    let before = listing(&folder);
    let mut with_coverage = request("stock", &folder, "go", true);
    with_coverage.library = Some(ProjectLibrary {
        project: project.clone(),
        folder: fs::canonicalize(&library).unwrap(),
    });
    let built = build(Host::current().unwrap(), &with_coverage, &top.join("check"))
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    assert_program(&built);
    assert_same(&before, &folder);

    // The worker is a link to a folder out of the project: its canonical
    // folder has no place in the project, and the error says so.
    fs::rename(&folder, top.join("stock")).unwrap();
    std::os::unix::fs::symlink("../../stock", &folder).unwrap();
    let mut outside = with_coverage.clone();
    outside.folder = fs::canonicalize(&folder).unwrap();
    let error = build(
        Host::current().unwrap(),
        &outside,
        &top.join("check-outside"),
    )
    .await
    .expect_err("the replace does not resolve");
    assert_eq!(error.kind, BuildErrorKind::Failed);
    assert!(
        error.message.ends_with(&format!(
            "The copy for the coverage cannot keep the place of {} in the project {}: a relative `replace` to `worker-clients/go` does not resolve in it.",
            top.join("stock").display(),
            project.display()
        )),
        "{}",
        error.message
    );
}

fn git_status(folder: &Path) -> String {
    let out = Command::new("git")
        .args(["status", "--porcelain=v1", "--ignored", "--", "."])
        .current_dir(folder)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
#[ignore = "needs III_FX_BUILD_WORKER=<a worker folder> and its build tools"]
async fn a_real_worker_builds_with_coverage_and_its_folder_does_not_change() {
    let folder = PathBuf::from(
        std::env::var_os("III_FX_BUILD_WORKER").expect("III_FX_BUILD_WORKER: a worker folder"),
    );
    let folder = fs::canonicalize(folder).unwrap();
    // The request of the live check: with `build.features` and `build.tags`.
    let name = read_manifest(&folder)
        .unwrap()
        .and_then(|manifest| manifest.name)
        .expect("a name in iii.worker.yaml");
    let request = build_request(&name, folder.clone(), true).unwrap();
    let status = git_status(&folder);
    let before = listing(&folder);
    let dir = temp();
    let started = Instant::now();
    let built = build(Host::current().unwrap(), &request, dir.path())
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", e.tail));
    let took = started.elapsed();
    assert_eq!(git_status(&folder), status, "git status changed");
    assert_same(&before, &folder);
    let size = built
        .binary
        .as_ref()
        .map(|binary| fs::metadata(binary).unwrap().len());
    if built.binary.is_some() {
        let binary = assert_program(&built);
        if built.kind == Kind::Rust {
            assert!(has_coverage_map(&binary));
        }
    }
    let build_scripts = profiles(&dir.path().join("build").join(&name).join("profiles"));
    println!(
        "{name}: {:?} in {:.0?}, binary {size:?} bytes, {} files, coverage {:?}, \
         {build_scripts} build script profiles, log {}",
        built.kind,
        took,
        built.files.len(),
        built.coverage.as_ref().map(|c| c.tool),
        built.log.display()
    );
}
