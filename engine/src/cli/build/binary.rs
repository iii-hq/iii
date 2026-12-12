// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A Rust or Go `path://` container as a registry binary: compiled once per target, and packed
//! as a reproducible `.tar.gz` holding the executable at its root.

use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_yaml::Value;
use sha2::{Digest, Sha256};

use super::CliError;

/// The target built when none is given: iii cloud runs it on an image with glibc 2.41, and on a
/// Linux machine it needs no other C toolchain. musl, though static, needs a musl C compiler for
/// any crate with C code, as the SDK's TLS (`ring`).
pub const DEFAULT_TARGET: &str = "x86_64-unknown-linux-gnu";
/// The targets iii cloud runs a binary package on, preferred first.
pub const CLOUD_TARGETS: [&str; 2] = ["x86_64-unknown-linux-musl", DEFAULT_TARGET];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lang {
    /// `bin` is the cargo bin named by `iii.worker.yaml`.
    Rust {
        bin: Option<String>,
    },
    Go,
}

/// One target's archive.
pub struct Built {
    pub target: String,
    /// `<key>-<target>.tar.gz`
    pub file: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Compiles the container in a directory for a target and returns the executable's bytes.
pub type Compile = fn(&Lang, &Path, &str) -> Result<Vec<u8>, CliError>;

/// The registry's rule for a target: `^[a-z0-9_]+(?:-[a-z0-9_]+){2,3}$`.
pub fn check_target(target: &str) -> Result<(), CliError> {
    let parts: Vec<&str> = target.split('-').collect();
    let word = |p: &&str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    if (3..=4).contains(&parts.len()) && parts.iter().all(word) {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "`{target}` is not a target triple: use e.g. x86_64-unknown-linux-musl or aarch64-apple-darwin"
        )))
    }
}

/// `Some` when the container in `dir` ships as a binary; `None` for a bundle (and for what
/// `bundle` refuses itself).
pub fn detect(dir: &Path) -> Result<Option<Lang>, CliError> {
    let has = |file: &str| dir.join(file).is_file();
    let own = dir.join("iii.worker.yaml");
    let (mut deploy, mut bin) = (None, None);
    if own.is_file() {
        let text = std::fs::read_to_string(&own)
            .map_err(|e| CliError::failed(format!("cannot read {}: {e}", own.display())))?;
        // A manifest that is not YAML is reported by the bundle path.
        let doc: Value = serde_yaml::from_str(&text).unwrap_or(Value::Null);
        deploy = doc.get("deploy").and_then(Value::as_str).map(String::from);
        bin = doc.get("bin").and_then(Value::as_str).map(String::from);
    }
    // A manifest without `deploy:` leaves it to the files beside it.
    match deploy.as_deref() {
        Some("binary") => {}
        Some(_) => return Ok(None),
        None if has("package.json") || has("pyproject.toml") || has("requirements.txt") => {
            return Ok(None);
        }
        None => {}
    }
    if has("Cargo.toml") {
        Ok(Some(Lang::Rust { bin }))
    } else if has("go.mod") {
        Ok(Some(Lang::Go))
    } else if deploy.is_some() {
        Err(CliError::usage(
            "iii.worker.yaml says `deploy: binary`, but there is no Cargo.toml or go.mod beside it",
        ))
    } else {
        Ok(None)
    }
}

/// The executable named by cargo's `--message-format=json` lines: exactly one `bin` artifact.
pub fn cargo_executable(stdout: &str) -> Result<String, CliError> {
    let mut found: Vec<String> = Vec::new();
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let is_bin = message["target"]["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|k| k == "bin"));
        if message["reason"] == "compiler-artifact"
            && is_bin
            && let Some(exe) = message["executable"].as_str()
            && !found.iter().any(|f| f == exe)
        {
            found.push(exe.to_string());
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        n => Err(CliError::usage(format!(
            "cargo built {n} executables, and a binary worker is exactly one: name the bin to ship with `bin:` in iii.worker.yaml (with `deploy: binary`)"
        ))),
    }
}

/// Hint to add when a failed cargo build says the target's standard library is missing.
pub fn missing_std_hint(stderr: &str, target: &str) -> Option<String> {
    (stderr.contains("can't find crate for `std`") || stderr.contains("may not be installed"))
        .then(|| format!("add the target with `rustup target add {target}`"))
}

/// `GOOS`, `GOARCH` and `GOARM` of a target triple.
pub fn go_platform(
    target: &str,
) -> Result<(&'static str, &'static str, Option<&'static str>), CliError> {
    let unsupported = || {
        CliError::usage(format!(
            "cannot build a Go worker for `{target}`: use a linux, darwin or windows target of x86_64, aarch64 or armv7"
        ))
    };
    let mut parts = target.split('-');
    let arch = parts.next().unwrap_or_default();
    let os = if target.contains("-linux-") {
        "linux"
    } else if target.contains("-darwin") {
        "darwin"
    } else if target.contains("-windows-") {
        "windows"
    } else {
        return Err(unsupported());
    };
    match arch {
        "x86_64" => Ok((os, "amd64", None)),
        "aarch64" => Ok((os, "arm64", None)),
        "armv7" => Ok((os, "arm", Some("7"))),
        _ => Err(unsupported()),
    }
}

/// Compiles for real: `cargo build` or `go build` in `dir`.
pub fn compile(lang: &Lang, dir: &Path, target: &str) -> Result<Vec<u8>, CliError> {
    match lang {
        Lang::Rust { bin } => {
            let mut cargo = Command::new("cargo");
            cargo
                .args([
                    "build",
                    "--release",
                    "--target",
                    target,
                    "--message-format=json-render-diagnostics",
                ])
                .current_dir(dir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(bin) = bin {
                cargo.args(["--bin", bin]);
            }
            let mut child = cargo.spawn().map_err(|e| {
                CliError::failed(format!(
                    "cannot run cargo: {e}. Install Rust from rustup.rs"
                ))
            })?;
            // Cargo's progress and diagnostics show as they come; kept to spot a missing target.
            let errors = child.stderr.take().expect("piped");
            let echo = std::thread::spawn(move || {
                let mut seen = String::new();
                for line in std::io::BufReader::new(errors)
                    .lines()
                    .map_while(Result::ok)
                {
                    eprintln!("{line}");
                    seen.push_str(&line);
                    seen.push('\n');
                }
                seen
            });
            let mut stdout = String::new();
            let read = child
                .stdout
                .take()
                .expect("piped")
                .read_to_string(&mut stdout);
            let status = child.wait();
            let stderr = echo.join().unwrap_or_default();
            let io = |e: std::io::Error| CliError::failed(format!("cargo build for {target}: {e}"));
            read.map_err(io)?;
            if !status.map_err(io)?.success() {
                let hint = missing_std_hint(&stderr, target)
                    .map(|h| format!(": {h}"))
                    .unwrap_or_default();
                return Err(CliError::failed(format!(
                    "cargo build for {target} failed{hint}"
                )));
            }
            let exe = cargo_executable(&stdout)?;
            std::fs::read(&exe).map_err(|e| CliError::failed(format!("cannot read {exe}: {e}")))
        }
        Lang::Go => {
            let (os, arch, arm) = go_platform(target)?;
            // Inside `.iii/`, which is never packed or committed; removed once read.
            let out = dir.join(".iii/go-build-output");
            std::fs::create_dir_all(dir.join(".iii"))
                .map_err(|e| CliError::failed(format!("cannot create .iii: {e}")))?;
            let mut go = Command::new("go");
            // -buildvcs=false: the git state of the project must not change the bytes.
            go.args([
                "build",
                "-trimpath",
                "-buildvcs=false",
                "-ldflags",
                "-s -w",
                "-o",
            ])
            .arg(&out)
            .arg(".")
            .current_dir(dir)
            .env("CGO_ENABLED", "0")
            .env("GOOS", os)
            .env("GOARCH", arch);
            if let Some(arm) = arm {
                go.env("GOARM", arm);
            }
            let status = go.status().map_err(|e| {
                CliError::failed(format!("cannot run go: {e}. Install Go from go.dev/dl"))
            })?;
            if !status.success() {
                return Err(CliError::failed(format!("go build for {target} failed")));
            }
            let bytes = std::fs::read(&out)
                .map_err(|e| CliError::failed(format!("cannot read {}: {e}", out.display())));
            let _ = std::fs::remove_file(&out);
            bytes
        }
    }
}

/// The archive an earlier `iii build --target <target>` left in `out` (`.iii/build/`), maybe on
/// another machine.
pub fn prebuilt(out: &Path, key: &str, target: &str) -> Result<Built, CliError> {
    check_target(target)?;
    let file = format!("{key}-{target}.tar.gz");
    let bytes = std::fs::read(out.join(&file)).map_err(|e| {
        CliError::usage(format!(
            "--prebuilt needs .iii/build/{file} ({e}): run `iii build --target {target}` and gather its .iii/build/ here"
        ))
    })?;
    Ok(Built {
        target: target.to_string(),
        file,
        sha256: hex::encode(Sha256::digest(&bytes)),
        bytes,
    })
}

/// `exe` as a gzipped tar with one entry at the root named `key` (`key.exe` for Windows):
/// mode 0755, mtime 0, uid/gid 0, gzip header mtime 0.
pub fn pack(key: &str, target: &str, exe: &[u8]) -> Result<Built, CliError> {
    let name = if target.contains("-windows-") {
        format!("{key}.exe")
    } else {
        key.to_string()
    };
    let io = |e: std::io::Error| CliError::failed(format!("cannot pack {key}: {e}"));
    let gzip = flate2::GzBuilder::new()
        .mtime(0)
        .operating_system(3)
        .write(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mode(0o755);
    header.set_size(exe.len() as u64);
    tar.append_data(&mut header, &name, exe).map_err(io)?;
    let bytes = tar.into_inner().and_then(|gz| gz.finish()).map_err(io)?;
    Ok(Built {
        target: target.to_string(),
        file: format!("{key}-{target}.tar.gz"),
        sha256: hex::encode(Sha256::digest(&bytes)),
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn artifact(exe: &str, kind: &str) -> String {
        format!(
            r#"{{"reason":"compiler-artifact","target":{{"kind":["{kind}"]}},"executable":{exe}}}"#
        )
    }

    #[test]
    fn cargo_json_picks_the_one_bin_executable() {
        let out = [
            artifact("null", "lib"),
            artifact(r#""/t/release/dep""#, "custom-build"),
            artifact(r#""/t/release/app""#, "bin"),
            r#"{"reason":"build-finished","success":true}"#.to_string(),
            "not json".to_string(),
        ]
        .join("\n");
        assert_eq!(cargo_executable(&out).unwrap(), "/t/release/app");
    }

    #[test]
    fn zero_or_two_executables_ask_for_a_bin() {
        for out in [
            artifact("null", "lib"),
            [artifact(r#""/a""#, "bin"), artifact(r#""/b""#, "bin")].join("\n"),
        ] {
            let error = cargo_executable(&out).unwrap_err();
            assert_eq!(error.code, 2);
            assert!(error.message.contains("`bin:` in iii.worker.yaml"));
        }
    }

    #[test]
    fn a_missing_std_gets_the_rustup_hint() {
        let hint = missing_std_hint(
            "error[E0463]: can't find crate for `std`",
            "x86_64-unknown-linux-musl",
        );
        assert_eq!(
            hint.unwrap(),
            "add the target with `rustup target add x86_64-unknown-linux-musl`"
        );
        assert!(missing_std_hint("error: expected `;`", "x").is_none());
    }

    #[test]
    fn a_triple_maps_to_goos_goarch_goarm() {
        let map = |t| go_platform(t).unwrap();
        assert_eq!(map("x86_64-unknown-linux-musl"), ("linux", "amd64", None));
        assert_eq!(map("aarch64-apple-darwin"), ("darwin", "arm64", None));
        assert_eq!(map("x86_64-pc-windows-msvc"), ("windows", "amd64", None));
        assert_eq!(
            map("armv7-unknown-linux-gnueabihf"),
            ("linux", "arm", Some("7"))
        );
        let error = go_platform("riscv64gc-unknown-linux-gnu").unwrap_err();
        assert!(error.message.contains("riscv64gc-unknown-linux-gnu"));
        assert_eq!(error.code, 2);
    }

    #[test]
    fn a_target_follows_the_registrys_pattern() {
        for ok in [
            "x86_64-unknown-linux-musl",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ] {
            assert!(check_target(ok).is_ok(), "{ok}");
        }
        for bad in [
            "linux",
            "x86_64-linux",
            "X86_64-unknown-linux-gnu",
            "a-b-c-d-e",
            "a--b",
            "a-b-c d",
        ] {
            assert_eq!(check_target(bad).unwrap_err().code, 2, "{bad}");
        }
    }

    fn entries(built: &Built) -> Vec<(String, u32, u64, Vec<u8>)> {
        let gz = flate2::read::GzDecoder::new(built.bytes.as_slice());
        tar::Archive::new(gz)
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let mut body = Vec::new();
                e.read_to_end(&mut body).unwrap();
                let h = e.header();
                (
                    e.path().unwrap().to_string_lossy().into_owned(),
                    h.mode().unwrap(),
                    h.mtime().unwrap(),
                    body,
                )
            })
            .collect()
    }

    #[test]
    fn a_pack_is_reproducible_with_the_executable_at_the_root() {
        let a = pack("orders", "x86_64-unknown-linux-musl", b"elf").unwrap();
        let b = pack("orders", "x86_64-unknown-linux-musl", b"elf").unwrap();
        assert_eq!(a.bytes, b.bytes);
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.file, "orders-x86_64-unknown-linux-musl.tar.gz");
        assert_eq!(entries(&a), [("orders".into(), 0o755, 0, b"elf".to_vec())]);
        let win = pack("orders", "x86_64-pc-windows-msvc", b"mz").unwrap();
        assert_eq!(entries(&win)[0].0, "orders.exe");
        assert_ne!(win.sha256, a.sha256);
    }

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    #[test]
    fn detection_follows_the_manifest_then_the_files() {
        let rust = |bin: Option<&str>| {
            Some(Lang::Rust {
                bin: bin.map(String::from),
            })
        };
        let d = |files: &[(&str, &str)]| detect(project(files).path()).unwrap();
        assert_eq!(d(&[("Cargo.toml", "")]), rust(None));
        assert_eq!(d(&[("go.mod", "")]), Some(Lang::Go));
        // A manifest without `deploy:` leaves it to the files beside it.
        assert_eq!(
            d(&[("iii.worker.yaml", "name: w\n"), ("Cargo.toml", "")]),
            rust(None)
        );
        assert_eq!(
            d(&[
                ("iii.worker.yaml", "name: w\n"),
                ("package.json", "{}"),
                ("Cargo.toml", "")
            ]),
            None
        );
        // package.json and python files keep their bundle, even beside a Cargo.toml.
        assert_eq!(d(&[("package.json", "{}"), ("Cargo.toml", "")]), None);
        assert_eq!(d(&[("requirements.txt", ""), ("go.mod", "")]), None);
        assert_eq!(
            d(&[("iii.worker.yaml", "deploy: bundle\n"), ("Cargo.toml", "")]),
            None
        );
        assert_eq!(
            d(&[
                ("iii.worker.yaml", "deploy: binary\nbin: w\n"),
                ("Cargo.toml", "")
            ]),
            rust(Some("w"))
        );
        assert_eq!(
            d(&[("iii.worker.yaml", "deploy: binary\n"), ("go.mod", "")]),
            Some(Lang::Go)
        );
        assert_eq!(d(&[]), None);
        let none = project(&[("iii.worker.yaml", "deploy: binary\n")]);
        assert_eq!(detect(none.path()).unwrap_err().code, 2);
    }
}
