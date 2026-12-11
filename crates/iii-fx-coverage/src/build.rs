// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the build of a Go or a Rust worker adds for its coverage. The worker's
//! files do not change: the additions go into a copy of the source (Go) or
//! into a build folder (Rust).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::{Tool, shims};

/// A file that the build adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildFile {
    pub name: &'static str,
    pub content: &'static str,
    /// The file is a script: mode 0755.
    pub executable: bool,
}

impl BuildFile {
    /// Writes the file into `folder`, and returns its path.
    pub fn write(&self, folder: &Path) -> std::io::Result<PathBuf> {
        let path = folder.join(self.name);
        std::fs::write(&path, self.content)?;
        #[cfg(unix)]
        if self.executable {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(path)
    }
}

/// What the build of a worker adds for its coverage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildAdditions {
    Go(GoBuild),
    Rust(RustBuild),
}

/// Go: one more file in the package main, and two flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoBuild {
    /// Goes into a copy of the worker's source, beside its package main.
    pub file: BuildFile,
    /// The flags of `go build`: `-cover -covermode=atomic`.
    pub flags: Vec<String>,
}

impl GoBuild {
    /// `go build -cover -covermode=atomic -o <binary> .`, in the copy of the source.
    pub fn command(&self, binary: &Path) -> Vec<String> {
        let mut command = vec!["go".to_string(), "build".to_string()];
        command.extend(self.flags.iter().cloned());
        command.extend([
            "-o".to_string(),
            binary.display().to_string(),
            ".".to_string(),
        ]);
        command
    }
}

/// Rust: a C object linked into the binary, and `-C instrument-coverage` on the
/// crates of the worker's workspace only (`RUSTC_WORKSPACE_WRAPPER`): the
/// coverage is of the worker's code, and the data stays small.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustBuild {
    /// Go into the build folder: `coverage.c`, and the wrapper `rustc-coverage`.
    pub files: Vec<BuildFile>,
    /// Compiles `coverage.o`, before the build.
    pub compile: Vec<String>,
    /// The env of the build: its own target folder, and the wrapper.
    pub env: Vec<(String, String)>,
    /// The name of the binary.
    pub bin: String,
    /// The arguments of the last rustc: the link of `coverage.o`.
    pub rustc_args: Vec<String>,
    /// Where the build puts the binary.
    pub binary: PathBuf,
}

impl RustBuild {
    /// `cargo rustc --release <cargo_options> --bin <bin> -- -C
    /// link-arg=<coverage.o>`, in the worker's folder, with [`RustBuild::env`].
    pub fn command(&self, cargo_options: &[String]) -> Vec<String> {
        let mut command = vec![
            "cargo".to_string(),
            "rustc".to_string(),
            "--release".to_string(),
        ];
        command.extend(cargo_options.iter().cloned());
        command.extend(["--bin".to_string(), self.bin.clone(), "--".to_string()]);
        command.extend(self.rustc_args.iter().cloned());
        command
    }
}

/// What the build of a Go or Rust worker adds, or `None` for a tool with no
/// build. `build` is a folder of the check for this worker, on the machine of
/// the build; `bin` is the name of the Rust binary. A Rust build runs on the
/// Linux of the VM (fx::check builds it in a VM), so `cc` is its C compiler.
/// The read of the Rust data needs [`llvm_tools`].
pub fn build_additions(tool: Tool, build: &Path, bin: &str) -> Option<BuildAdditions> {
    match tool {
        Tool::GoCover => Some(BuildAdditions::Go(GoBuild {
            file: BuildFile {
                name: "zz_iii_fx_coverage.go",
                content: shims::GO_COVERAGE_FILE,
                executable: false,
            },
            flags: vec!["-cover".to_string(), "-covermode=atomic".to_string()],
        })),
        Tool::Llvm => {
            // The build runs on Linux: `/` on each host.
            let path = |name: &str| format!("{}/{name}", build.display());
            let target = path("target");
            let mut compile = vec!["cc".to_string()];
            compile.extend(
                [
                    "-c",
                    "-fPIC",
                    "-O2",
                    "-o",
                    &path("coverage.o"),
                    &path("coverage.c"),
                ]
                .map(str::to_string),
            );
            Some(BuildAdditions::Rust(RustBuild {
                files: vec![
                    BuildFile {
                        name: "coverage.c",
                        content: shims::RUST_COVERAGE_C,
                        executable: false,
                    },
                    BuildFile {
                        name: "rustc-coverage",
                        content: shims::RUSTC_COVERAGE_WRAPPER,
                        executable: true,
                    },
                ],
                compile,
                env: vec![
                    ("CARGO_TARGET_DIR".to_string(), target.clone()),
                    (
                        "RUSTC_WORKSPACE_WRAPPER".to_string(),
                        path("rustc-coverage"),
                    ),
                ],
                bin: bin.to_string(),
                rustc_args: vec!["-C".to_string(), format!("link-arg={}", path("coverage.o"))],
                binary: PathBuf::from(format!("{target}/release/{bin}")),
            }))
        }
        Tool::V8 | Tool::CoveragePy => None,
    }
}

/// The LLVM tools of the Rust that builds in `folder`. A worker can pin its own
/// Rust (rust-toolchain.toml), and its coverage data is readable only by the
/// LLVM of that Rust. `toolchain`: the Rust of a build in another place, as
/// `RUSTUP_TOOLCHAIN` (it also wins over an inherited one); `None`: the Rust
/// that rustup picks in `folder`. When that Rust has no tools, this adds them
/// with `rustup component add llvm-tools`.
pub fn llvm_tools(folder: &Path, toolchain: Option<&str>) -> Result<PathBuf> {
    let command = |program: &str| {
        let mut command = Command::new(program);
        command.current_dir(folder);
        if let Some(toolchain) = toolchain {
            command.env("RUSTUP_TOOLCHAIN", toolchain);
        }
        command
    };
    let rustc = |args: &[&str]| -> Result<String> {
        let out = command("rustc")
            .args(args)
            .output()
            .with_context(|| format!("cannot run rustc in {}", folder.display()))?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let host = rustc(&["-vV"])?
        .lines()
        .find_map(|line| line.strip_prefix("host:"))
        .map(|host| host.trim().to_string())
        .with_context(|| format!("`rustc -vV` in {} gives no host", folder.display()))?;
    let sysroot = rustc(&["--print", "sysroot"])?;
    let tools = Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(host)
        .join("bin");
    if !tools.join("llvm-cov").exists() {
        // The output is of no use: the check below says what is missing.
        let _ = command("rustup")
            .args(["component", "add", "llvm-tools"])
            .output();
    }
    if !tools.join("llvm-cov").exists() {
        match toolchain {
            Some(toolchain) => bail!(
                "the LLVM tools of Rust {toolchain} are not there. Run `rustup toolchain install {toolchain} --component llvm-tools`."
            ),
            None => bail!(
                "the LLVM tools of the Rust of {} are not there. Run `rustup component add llvm-tools` in it.",
                folder.display()
            ),
        }
    }
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_adds_one_file_and_two_flags() {
        let Some(BuildAdditions::Go(go)) = build_additions(Tool::GoCover, Path::new("/b"), "w")
        else {
            panic!("no Go additions");
        };
        assert_eq!(go.file.name, "zz_iii_fx_coverage.go");
        assert!(
            go.file
                .content
                .starts_with("// Added to the build by the boundary test.")
        );
        assert_eq!(
            go.command(Path::new("/b/w")),
            [
                "go",
                "build",
                "-cover",
                "-covermode=atomic",
                "-o",
                "/b/w",
                "."
            ]
        );
    }

    #[test]
    fn rust_adds_an_object_and_a_wrapper() {
        let Some(BuildAdditions::Rust(rust)) =
            build_additions(Tool::Llvm, Path::new("/run/build/orders"), "orders")
        else {
            panic!("no Rust additions");
        };
        let names: Vec<_> = rust.files.iter().map(|f| (f.name, f.executable)).collect();
        assert_eq!(names, [("coverage.c", false), ("rustc-coverage", true)]);
        assert_eq!(
            rust.compile,
            [
                "cc",
                "-c",
                "-fPIC",
                "-O2",
                "-o",
                "/run/build/orders/coverage.o",
                "/run/build/orders/coverage.c"
            ]
        );
        assert_eq!(
            rust.env,
            [
                (
                    "CARGO_TARGET_DIR".to_string(),
                    "/run/build/orders/target".to_string()
                ),
                (
                    "RUSTC_WORKSPACE_WRAPPER".to_string(),
                    "/run/build/orders/rustc-coverage".to_string()
                ),
            ]
        );
        assert_eq!(
            rust.command(&["--config".to_string(), "x=1".to_string()]),
            [
                "cargo",
                "rustc",
                "--release",
                "--config",
                "x=1",
                "--bin",
                "orders",
                "--",
                "-C",
                "link-arg=/run/build/orders/coverage.o"
            ]
        );
        assert_eq!(
            rust.binary,
            Path::new("/run/build/orders/target/release/orders")
        );
    }

    #[test]
    fn no_build_additions_for_v8_and_coverage_py() {
        assert_eq!(build_additions(Tool::V8, Path::new("/b"), "w"), None);
        assert_eq!(
            build_additions(Tool::CoveragePy, Path::new("/b"), "w"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_file_write_sets_the_mode_of_a_script() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let Some(BuildAdditions::Rust(rust)) = build_additions(Tool::Llvm, dir.path(), "w") else {
            panic!("no Rust additions");
        };
        for file in &rust.files {
            let path = file.write(dir.path()).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), file.content);
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o111 != 0, file.executable, "{}", file.name);
        }
    }
}
