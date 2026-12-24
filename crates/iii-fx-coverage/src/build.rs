// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the build of a Go or a Rust worker adds for its coverage. The worker's
//! files do not change: the additions go into a copy of the source (Go) or
//! into a build folder (Rust).

use std::path::{Path, PathBuf};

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
/// crates of the worker's workspace (`RUSTC_WORKSPACE_WRAPPER`), and on its
/// path dependencies ([`RustBuild::with_path_dependencies`]): the coverage is of
/// the worker's code, and the data stays small. A second wrapper, `RUSTC_WRAPPER`,
/// builds a copy of async-trait 0.1.89 to 0.1.92 with one other span, so that rustc
/// counts the methods of `#[async_trait]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustBuild {
    /// Go into the build folder: `coverage.c`, and the two wrappers of rustc.
    pub files: Vec<BuildFile>,
    /// Compiles `coverage.o`, before the build.
    pub compile: Vec<String>,
    /// The env of the build: its own target folder, and the wrappers.
    pub env: Vec<(String, String)>,
    /// The name of the binary.
    pub bin: String,
    /// The arguments of the last rustc: the link of `coverage.o`.
    pub rustc_args: Vec<String>,
    /// Where the build puts the binary.
    pub binary: PathBuf,
}

/// The env key of the real folders of the path dependencies that
/// `rustc-coverage-paths` instruments, one on each line.
pub const COVERAGE_CRATES: &str = "III_FX_COVERAGE_CRATES";

impl RustBuild {
    /// The build that also instruments the crates in `folders` (real paths of
    /// the build machine): the path dependencies of the worker that are not
    /// members of its workspace. `rustc-coverage-paths` adds
    /// `-C instrument-coverage` to those crates only; no registry or git crate.
    /// With no folder, the build is the same.
    pub fn with_path_dependencies(mut self, folders: &[String]) -> Self {
        // One folder on each line: a folder with a newline in its name is not instrumented.
        let folders: Vec<&str> = folders
            .iter()
            .map(String::as_str)
            .filter(|folder| !folder.is_empty() && !folder.contains('\n'))
            .collect();
        if folders.is_empty() {
            return self;
        }
        self.env
            .push((COVERAGE_CRATES.to_string(), folders.join("\n")));
        self
    }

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
                    BuildFile {
                        name: "rustc-coverage-paths",
                        content: shims::RUSTC_COVERAGE_PATHS_WRAPPER,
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
                    ("RUSTC_WRAPPER".to_string(), path("rustc-coverage-paths")),
                ],
                bin: bin.to_string(),
                rustc_args: vec!["-C".to_string(), format!("link-arg={}", path("coverage.o"))],
                binary: PathBuf::from(format!("{target}/release/{bin}")),
            }))
        }
        Tool::V8 | Tool::CoveragePy => None,
    }
}

/// The Go `source` with each `//line` and `/*line` directive as a plain comment
/// (`//Line`), or `None` when it has none. With such a directive, the coverage
/// has the lines at the place that it names, and not at their place in the file.
pub fn without_line_directives(source: &[u8]) -> Option<Vec<u8>> {
    let mut out = source.to_vec();
    let mut at = 0;
    while at < source.len() {
        let rest = &source[at..];
        let after = |start: usize, end: &[u8]| {
            let found = rest[start..]
                .windows(end.len())
                .position(|part| part == end);
            found.map_or(rest.len(), |found| start + found + end.len())
        };
        at += match rest {
            [b'/', kind @ (b'/' | b'*'), text @ ..] => {
                if text.starts_with(b"line ") {
                    out[at + 2] = b'L';
                }
                after(2, if *kind == b'/' { b"\n" } else { b"*/" })
            }
            [b'`', ..] => after(1, b"`"),
            [quote @ (b'"' | b'\''), text @ ..] => {
                let mut escaped = false;
                let end = text.iter().position(|&c| {
                    let last = !escaped && c == *quote;
                    escaped = !escaped && c == b'\\';
                    last
                });
                end.map_or(rest.len(), |end| end + 2)
            }
            _ => 1,
        };
    }
    (out != source).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_directive_of_go_is_a_plain_comment() {
        let source = "package a\n//line b.go:9\nfunc A() { /*line c.go:1:2*/ f() }\n";
        let plain = "package a\n//Line b.go:9\nfunc A() { /*Line c.go:1:2*/ f() }\n";
        let plain = Some(plain.as_bytes().to_vec());
        assert_eq!(without_line_directives(source.as_bytes()), plain);
        // Text, and other comments, stay.
        let same = "var s = \"\\\"//line \" // the //line of\nvar r = `\n//line a.go:1\n`\nvar q = '\"'\n//lines\n/* //line */\n";
        assert_eq!(without_line_directives(same.as_bytes()), None);
        for open in ["\"", "`", "'\\", "/*", "//line"] {
            assert_eq!(without_line_directives(open.as_bytes()), None);
        }
    }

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
    fn path_dependencies_add_a_second_wrapper() {
        let Some(BuildAdditions::Rust(rust)) = build_additions(Tool::Llvm, Path::new("/b"), "w")
        else {
            panic!("no Rust additions");
        };
        assert_eq!(rust.clone().with_path_dependencies(&[]), rust);
        // A folder with a newline would be two lines of the list: not instrumented.
        assert_eq!(
            rust.clone()
                .with_path_dependencies(&["/r/x\n/r/sdk".to_string()]),
            rust
        );
        let more = rust
            .clone()
            .with_path_dependencies(&["/r/crates/a".to_string(), "/r/crates/b".to_string()]);
        assert_eq!(more.files, rust.files);
        let list = "/r/crates/a\n/r/crates/b".to_string();
        assert_eq!(
            more.env[rust.env.len()..],
            [(COVERAGE_CRATES.to_string(), list)]
        );
    }

    /// Only a published async-trait gets the other span, in a copy; another one with the
    /// same fault is in the output of the build.
    #[cfg(unix)]
    #[test]
    fn the_paths_wrapper_changes_one_span_of_the_known_async_traits() {
        use crate::test_tools::{Tools, executable};
        use std::fs;
        let tools = Tools::new();
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let span = "    let box_pin = quote_spanned!(sig.asyncness.unwrap().span=>\n        next\n";
        let changed = span.replace("sig.asyncness.unwrap().span", "block.brace_token.span");
        let source = |name: &str, expand: &str| {
            let src = root.join(name).join("src");
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("lib.rs"), "mod expand;\n").unwrap();
            fs::write(src.join("expand.rs"), expand).unwrap();
            src
        };
        let known = source("known", span);
        let digest = tools
            .command("/bin/sh", None)
            .args(["-c", "LC_ALL=C sha256sum -- * | sha256sum"])
            .current_dir(&known)
            .output()
            .unwrap();
        let digest = String::from_utf8(digest.stdout).unwrap();
        let digest = digest.split(' ').next().unwrap();
        let wrapper = root.join("rustc-coverage-paths");
        // In the folder of the source: `lib` as cargo gives it, and what the wrapper adds.
        let run = |src: &Path, name: &str, lib: &Path| {
            let lib = lib.display().to_string();
            let out = tools
                .command(&wrapper, None)
                .args(["echo", "--crate-name", name, &lib, "--out-dir", "a b"])
                .current_dir(src.parent().unwrap())
                .env("CARGO_MANIFEST_DIR", src.parent().unwrap())
                .env("CARGO_PKG_VERSION", "0.1.93")
                .output()
                .unwrap();
            let args = String::from_utf8(out.stdout).unwrap();
            let args = args
                .strip_prefix(&format!("--crate-name {name} "))
                .and_then(|args| args.strip_suffix(" --out-dir a b\n"))
                .unwrap();
            let copy = (args != lib).then(|| PathBuf::from(args.strip_suffix("/lib.rs").unwrap()));
            (copy, String::from_utf8(out.stderr).unwrap())
        };
        let none = (None, String::new());
        let said = (None, format!("{}0.1.93\n", shims::NO_COUNTS));
        let shim = shims::RUSTC_COVERAGE_PATHS_WRAPPER;
        for published in [
            "a30e317bfd731622980eefb811388d92cd6a8d132cec85c3bea78697aacae058",
            "f4c998686eda5f990e8d364abe951cfec5ae172b999789988e8df0b62de57dc1",
            "8cad10f357cc93fc285e790856ce787a1893b860905693f28a54dd3d816b6027",
            "5569cfd785ed812940fb1506940a5c480ce1c9e2de012f375310571b2cf6bfc4",
        ] {
            assert_eq!(shim.matches(published).count(), 1);
            executable(&wrapper, &shim.replace(published, digest));
            // The path from the root of the workspace is the same file.
            for lib in [known.join("lib.rs"), PathBuf::from("src/lib.rs")] {
                let (copy, output) = run(&known, "async_trait", &lib);
                let copy = copy.unwrap();
                assert_eq!(output, "");
                assert!(
                    (copy.display().to_string()).starts_with(&format!("{}.", wrapper.display())),
                    "{copy:?}"
                );
                let text = |file: &str| fs::read_to_string(copy.join(file)).unwrap();
                assert_eq!(text("lib.rs"), "mod expand;\n");
                assert_eq!(text("expand.rs"), changed);
            }
        }
        assert_eq!(fs::read_to_string(known.join("expand.rs")).unwrap(), span);
        let lib = known.join("lib.rs");
        assert_eq!(run(&known, "async_trait_x", &lib), none);
        assert_eq!(run(&known, "async_trait", &known.join("expand.rs")), said);
        // Another text, one more file: the same build, and the build says it.
        let other = source("other", &format!("{span}\n"));
        assert_eq!(run(&other, "async_trait", &other.join("lib.rs")), said);
        fs::write(known.join("more.rs"), "").unwrap();
        assert_eq!(run(&known, "async_trait", &lib), said);
        // A version with no such fault.
        let good = source("good", &changed);
        assert_eq!(run(&good, "async_trait", &good.join("lib.rs")), none);
    }

    /// The wrapper adds `-C instrument-coverage` to a crate whose real folder
    /// is listed (also through a link), and to no other crate or probe.
    #[cfg(unix)]
    #[test]
    fn the_paths_wrapper_instruments_only_the_listed_crates() {
        use crate::test_tools::{Tools, executable};
        use std::os::unix::fs::symlink;
        let tools = Tools::new();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let wrapper = root.join("rustc-coverage-paths");
        executable(&wrapper, shims::RUSTC_COVERAGE_PATHS_WRAPPER);
        for name in ["listed", "other", "listed-x"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        symlink(root.join("listed"), root.join("alias")).unwrap();
        let list = format!(
            "{}\n{}",
            root.join("a b").display(),
            root.join("listed").display()
        );
        let run_in = |manifest: Option<PathBuf>, args: &[&str]| -> String {
            let mut command = tools.command(&wrapper, None);
            command
                .arg("echo")
                .args(args)
                .current_dir(root.join("listed"))
                .env(COVERAGE_CRATES, &list);
            if let Some(manifest) = manifest {
                command.env("CARGO_MANIFEST_DIR", manifest);
            }
            let out = command.output().unwrap();
            String::from_utf8(out.stdout)
                .unwrap()
                .trim_end()
                .to_string()
        };
        let run = |manifest: &str, args: &[&str]| run_in(Some(root.join(manifest)), args);
        let crate_args = ["--crate-name", "x", "src/lib.rs"];
        assert_eq!(
            run("listed", &crate_args),
            "--crate-name x src/lib.rs -C instrument-coverage"
        );
        assert_eq!(
            run("alias", &crate_args),
            "--crate-name x src/lib.rs -C instrument-coverage"
        );
        assert_eq!(run("other", &crate_args), "--crate-name x src/lib.rs");
        assert_eq!(run("listed-x", &crate_args), "--crate-name x src/lib.rs");
        assert_eq!(run("missing", &crate_args), "--crate-name x src/lib.rs");
        assert_eq!(run("listed", &["-vV"]), "-vV");
        // No CARGO_MANIFEST_DIR (a `--print` probe): not the folder it runs in.
        assert_eq!(run_in(None, &crate_args), "--crate-name x src/lib.rs");
        assert_eq!(
            run_in(Some(PathBuf::new()), &crate_args),
            "--crate-name x src/lib.rs"
        );
        // A folder with a newline in its name is no line of the list.
        let split = root.join(format!("x\n{}", root.join("listed").display()));
        std::fs::create_dir_all(&split).unwrap();
        assert_eq!(
            run_in(Some(split), &crate_args),
            "--crate-name x src/lib.rs"
        );
        // A real folder whose name ends with a newline is not the listed folder.
        let trailing = root.join("listed\n");
        std::fs::create_dir_all(&trailing).unwrap();
        assert_eq!(
            run_in(Some(trailing), &crate_args),
            "--crate-name x src/lib.rs"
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
        assert_eq!(
            names,
            [
                ("coverage.c", false),
                ("rustc-coverage", true),
                ("rustc-coverage-paths", true)
            ]
        );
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
                (
                    "RUSTC_WRAPPER".to_string(),
                    "/run/build/orders/rustc-coverage-paths".to_string()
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
