// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii-cloud package`: review, on this machine, the package `deploy` would send from a folder, and with
//! `--output-file` write that same archive to a file. No API key, no network, no upload, no deployment.
//!
//! The archive is the one `deploy` packs (`pack::pack` with `pack::MAX_ARCHIVE`). A package with a path whose name
//! may hold a secret is shown but never written: exit 3. This is not a backup of iii cloud, and it never says a
//! package is free of secrets: only names are checked, never the content of files. `unpack` restores the file.

use super::CliError;
use super::deploy::built_files;
use super::fail::Exit;
use super::inventory::{self, Inventory};
use super::out::{self, Out, Paint};
use super::{export, pack};
use clap::Args;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct PackageArgs {
    /// The folder to package [default: the current folder]
    #[arg(long, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    /// Write the package (a gzip tarball) to this new file, outside the folder; it is never
    /// overwritten. Without it, package only shows what it holds.
    #[arg(long, value_name = "FILE")]
    pub output_file: Option<PathBuf>,

    /// Print the result as JSON on stdout; the lines go to stderr.
    #[arg(long)]
    pub json: bool,
}

pub fn run(out: &Out, args: &PackageArgs) -> Result<Exit, CliError> {
    let dir = args.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let shown = out::safe(&dir.display().to_string());
    // What `iii cloud deploy` sends: the files `iii build --publish` wrote take the place of their sources.
    let built = built_files(&dir, false)?;
    let packed = pack::pack(&dir, &shown, pack::MAX_ARCHIVE, built)?;
    let inv = inventory::inspect(&packed.archive)?;
    let digest = digest(&packed.archive);
    let bytes = packed.archive.len() as u64;

    show(out, &shown, packed.files, bytes, &digest, &inv);
    let risky = !inv.sensitive_paths.is_empty();
    let exported = match (&args.output_file, risky) {
        (Some(file), false) => {
            export::write(&dir, file, &packed.archive)?;
            out.line(&format!(
                "{} {}",
                out.paint(Paint::Green, "Written to"),
                out::safe(&file.display().to_string())
            ));
            true
        }
        (Some(_), true) => {
            out.line(&out.paint(
                Paint::Yellow,
                "Not written: some paths may hold secrets. Move them out of the folder or list them in .iiicloudignore, then run package again.",
            ));
            false
        }
        (None, _) => false,
    };
    out.json(&report(packed.files, bytes, &digest, &inv, exported));
    Ok(if risky { Exit::Action } else { Exit::Done })
}

/// `sha256:<hex>` of the archive, as written.
pub fn digest(archive: &[u8]) -> String {
    let hash = Sha256::digest(archive);
    let mut text = String::with_capacity(7 + 64);
    text.push_str("sha256:");
    for b in hash {
        text.push_str(&format!("{b:02x}"));
    }
    text
}

/// The result for `--json`: these fields and nothing else.
fn report(files: usize, bytes: u64, digest: &str, inv: &Inventory, exported: bool) -> Value {
    json!({
        "files": files,
        "bytes": bytes,
        "digest": digest,
        "paths": inv.paths,
        "sensitive_paths": inv.sensitive_paths,
        "exported": exported,
    })
}

fn show(out: &Out, shown: &str, files: usize, bytes: u64, digest: &str, inv: &Inventory) {
    out.line(&format!(
        "Package of {shown}: {files} files, {} packed, {digest}",
        pack::size(bytes)
    ));
    for path in &inv.paths {
        out.line(&format!("  {}", out::safe(path)));
    }
    if !inv.sensitive_paths.is_empty() {
        out.line(&out.paint(Paint::Red, "These paths may hold secrets:"));
        for path in &inv.sensitive_paths {
            out.line(&format!("  {}", out.paint(Paint::Red, &out::safe(path))));
        }
    }
    out.line(&out.paint(
        Paint::Dim,
        "Only names are checked, not what files contain: review the package for secrets before you share or deploy it.",
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_is_the_sha256_of_the_archive() {
        assert_eq!(
            digest(b"abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_json_result_has_these_fields_only() {
        let inv = Inventory {
            paths: vec!["a.ts".into(), ".env".into()],
            sensitive_paths: vec![".env".into()],
        };
        let value = report(2, 120, "sha256:00", &inv, false);
        assert_eq!(
            value,
            json!({
                "files": 2,
                "bytes": 120,
                "digest": "sha256:00",
                "paths": ["a.ts", ".env"],
                "sensitive_paths": [".env"],
                "exported": false,
            })
        );
    }

    use super::super::unpack::{self, UnpackArgs};

    fn package_args(dir: &std::path::Path, output: Option<&std::path::Path>) -> PackageArgs {
        PackageArgs {
            dir: Some(dir.to_path_buf()),
            output_file: output.map(std::path::Path::to_path_buf),
            json: true,
        }
    }

    #[test]
    fn a_package_goes_there_and_back_with_the_same_digest() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("app");
        std::fs::create_dir_all(src.join("lib")).unwrap();
        std::fs::write(src.join("iii.yaml"), "workers: []\n").unwrap();
        std::fs::write(src.join("lib/a.ts"), "export {}\n").unwrap();
        std::fs::write(src.join(".gitignore"), "dist/\n").unwrap();
        std::fs::create_dir_all(src.join("dist")).unwrap();
        std::fs::write(src.join("dist/out.js"), "x").unwrap();
        let file = root.path().join("app.tar.gz");

        let out = Out::plain_json();
        let exit = run(&out, &package_args(&src, Some(&file))).unwrap();
        assert!(matches!(exit, Exit::Done));
        let printed = out.printed.lock().unwrap()[0].clone();
        assert_eq!(printed["files"], 3);
        assert_eq!(printed["exported"], true);
        assert_eq!(
            printed["paths"],
            json!([".gitignore", "iii.yaml", "lib/a.ts"]),
            "what .gitignore leaves out is not in the package"
        );
        let digest = printed["digest"].as_str().unwrap().to_owned();
        assert_eq!(digest, super::digest(&std::fs::read(&file).unwrap()));

        let restored = root.path().join("restored");
        let unpacked = Out::plain_json();
        let args = UnpackArgs {
            file: file.clone(),
            digest: digest.clone(),
            dir: restored.clone(),
            json: true,
        };
        assert!(matches!(unpack::run(&unpacked, &args), Ok(Exit::Done)));
        assert_eq!(
            std::fs::read_to_string(restored.join("lib/a.ts")).unwrap(),
            "export {}\n"
        );
        assert!(!restored.join("dist").exists());
        // Packed again, the restored folder makes the same bytes.
        let again = Out::plain_json();
        run(&again, &package_args(&restored, None)).unwrap();
        assert_eq!(again.printed.lock().unwrap()[0]["digest"], json!(digest));

        // A digest that is not the file's: refused, and nothing is written.
        let other = root.path().join("other");
        let bad = UnpackArgs {
            digest: format!("sha256:{}", "0".repeat(64)),
            dir: other.clone(),
            ..args
        };
        let error = unpack::run(&Out::plain(), &bad).map(|_| ()).unwrap_err();
        assert_eq!(error.code, 1);
        assert!(
            error.message.contains("Nothing was written"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("Pass the digest package printed"),
            "{}",
            error.message
        );
        assert!(!other.exists());
        // The folder that exists is never replaced.
        let again = UnpackArgs {
            digest,
            dir: restored,
            ..bad
        };
        assert_eq!(
            unpack::run(&Out::plain(), &again)
                .map(|_| ())
                .unwrap_err()
                .code,
            2
        );
    }

    #[test]
    fn a_path_that_may_hold_a_secret_is_listed_and_nothing_is_written() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("app");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("main.ts"), "x").unwrap();
        std::fs::write(src.join(".env"), "TOKEN=1").unwrap();
        let file = root.path().join("app.tar.gz");
        let out = Out::plain_json();
        let exit = run(&out, &package_args(&src, Some(&file))).unwrap();
        assert!(matches!(exit, Exit::Action));
        assert!(!file.exists());
        let printed = out.printed.lock().unwrap()[0].clone();
        assert_eq!(printed["sensitive_paths"], json!([".env"]));
        assert_eq!(printed["exported"], false);
        let lines = out.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("Not written: some paths may hold secrets"),
            "{lines}"
        );
        // `.iiicloudignore` is the way out the line names.
        std::fs::write(src.join(".iiicloudignore"), ".env\n").unwrap();
        let out = Out::plain_json();
        assert!(matches!(
            run(&out, &package_args(&src, Some(&file))),
            Ok(Exit::Done)
        ));
        assert!(file.exists());
    }

    #[test]
    fn a_folder_that_is_not_one_or_the_output_inside_it_says_what_to_do() {
        let root = tempfile::tempdir().unwrap();
        let error = run(
            &Out::plain(),
            &package_args(&root.path().join("missing"), None),
        )
        .map(|_| ())
        .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("--dir"), "{}", error.message);
        let src = root.path().join("app");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.ts"), "x").unwrap();
        let error = run(
            &Out::plain(),
            &package_args(&src, Some(&src.join("p.tar.gz"))),
        )
        .map(|_| ())
        .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(
            error
                .message
                .contains("Write the package outside that folder."),
            "{}",
            error.message
        );
    }
}
