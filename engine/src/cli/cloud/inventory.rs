// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What an archive of `pack::pack` holds, read back from its bytes: the paths of its files and links (relative to
//! `src/`, no folders) and those whose names commonly hold secrets. The archive is read as a stream and nothing is
//! extracted; no content and no link target is kept or shown.

use super::fail::{Exit, Fail};
use flate2::read::GzDecoder;
use tar::EntryType;

/// The files and links of an archive, sorted, and the subset whose names look like secrets.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    pub paths: Vec<String>,
    pub sensitive_paths: Vec<String>,
}

/// Lists the files and links of the gzip tarball `archive` (as `pack::pack` makes it, under `src/`).
///
/// Refuses an entry whose name is not a safe relative path under `src/`, or of a kind `pack` never writes.
pub fn inspect(archive: &[u8]) -> Result<Inventory, Fail> {
    let mut tar = tar::Archive::new(GzDecoder::new(archive));
    let mut paths = Vec::new();
    for entry in tar.entries().map_err(|e| unreadable(&e))? {
        let entry = entry.map_err(|e| unreadable(&e))?;
        let kind = entry.header().entry_type();
        let name = String::from_utf8(entry.path_bytes().into_owned()).map_err(|_| unsafe_name())?;
        let relative = relative(&name).ok_or_else(unsafe_name)?;
        match kind {
            EntryType::Directory => continue,
            EntryType::Regular | EntryType::Symlink if !relative.is_empty() => {
                paths.push(relative.to_owned())
            }
            EntryType::Regular | EntryType::Symlink => return Err(unsafe_name()),
            _ => {
                return Err(Fail::new(
                    Exit::Failed,
                    "INVALID_ARCHIVE",
                    "The package holds an entry that is not a file, a folder or a link.",
                    None,
                ));
            }
        }
    }
    paths.sort();
    paths.dedup();
    let sensitive_paths = paths.iter().filter(|p| sensitive(p)).cloned().collect();
    Ok(Inventory {
        paths,
        sensitive_paths,
    })
}

/// The part of `name` after `src/`, without a trailing `/`; `None` when it leaves `src/` or is not plain.
pub fn relative(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("src/")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() {
        return Some(rest);
    }
    let plain = rest
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..");
    let clean = !rest.contains(['\\', '\0']) && !rest.contains(':');
    (plain && clean).then_some(rest)
}

/// Whether a name of `path` (at any depth, any case) commonly holds a secret.
pub fn sensitive(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    let (name, folders) = parts.split_last().expect("split yields one part at least");
    if folders.iter().any(|f| *f == ".ssh" || *f == ".aws") || *name == ".ssh" || *name == ".aws" {
        return true;
    }
    if *name == ".env" {
        return true;
    }
    if let Some(suffix) = name.strip_prefix(".env.") {
        return !matches!(suffix, "example" | "sample" | "template");
    }
    const NAMES: [&str; 8] = [
        ".npmrc",
        ".netrc",
        "_netrc",
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "credentials",
    ];
    const EXTENSIONS: [&str; 5] = [".pem", ".key", ".p12", ".pfx", ".ppk"];
    NAMES.contains(name)
        || EXTENSIONS
            .iter()
            .any(|ext| name.ends_with(ext) && name.len() > ext.len())
}

fn unreadable(e: &std::io::Error) -> Fail {
    Fail::new(
        Exit::Failed,
        "INVALID_ARCHIVE",
        format!("The package could not be read: {e}."),
        None,
    )
}

fn unsafe_name() -> Fail {
    Fail::new(
        Exit::Failed,
        "INVALID_ARCHIVE",
        "The package holds a path outside its folder or one that is not plain.",
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::cloud::pack::{MAX_ARCHIVE, pack};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::fs;

    /// A gzip tarball of `entries` (name, kind) written with raw headers, so unsafe names pass through.
    fn raw(entries: &[(&str, EntryType)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (name, kind) in entries {
            let mut header = tar::Header::new_old();
            let field = &mut header.as_old_mut().name;
            field.fill(0);
            field[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(*kind);
            header.set_size(0);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append(&header, std::io::empty()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn lists_files_and_links_of_the_deploy_archive_without_folders() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("lib/deep")).unwrap();
        fs::write(dir.path().join("worker-compose.yaml"), "workers: []\n").unwrap();
        fs::write(dir.path().join("lib/deep/a.ts"), "export {}\n").unwrap();
        fs::write(dir.path().join(".env.example"), "A=\n").unwrap();
        fs::write(dir.path().join("lib/deep/.ENV.local"), "A=1\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("lib/deep/a.ts", dir.path().join("server.pem")).unwrap();
        let packed = pack(dir.path(), "the folder", MAX_ARCHIVE, vec![]).unwrap();
        let inventory = inspect(&packed.archive).unwrap();
        let mut paths = vec![
            ".env.example",
            "lib/deep/.ENV.local",
            "lib/deep/a.ts",
            "worker-compose.yaml",
        ];
        let mut sensitive = vec!["lib/deep/.ENV.local"];
        if cfg!(unix) {
            paths.insert(3, "server.pem");
            sensitive.push("server.pem");
        }
        assert_eq!(inventory.paths, paths);
        assert_eq!(inventory.sensitive_paths, sensitive);
    }

    #[test]
    fn flags_common_secret_names_at_any_depth_and_case() {
        for path in [
            ".env",
            "a/.env",
            ".Env.Production",
            "x/.npmrc",
            ".NETRC",
            "keys/id_rsa",
            "id_ED25519",
            "tls/Server.PEM",
            "a.key",
            "cert.p12",
            ".aws/credentials",
            "home/.aws/config",
            ".ssh/known_hosts",
            "deep/.SSH/anything",
        ] {
            assert!(sensitive(path), "{path}");
        }
        for path in [
            ".env.example",
            "a/.ENV.Sample",
            ".env.template",
            "environment.ts",
            "keyboard.ts",
            "id_rsa.pub",
            "monkey.json",
            ".key",
            "src/main.rs",
        ] {
            assert!(!sensitive(path), "{path}");
        }
    }

    #[test]
    fn reads_links_and_names_without_contents() {
        let archive = raw(&[
            ("src/", EntryType::Directory),
            ("src/a/", EntryType::Directory),
            ("src/a/.netrc", EntryType::Symlink),
            ("src/b.ts", EntryType::Regular),
        ]);
        let inventory = inspect(&archive).unwrap();
        assert_eq!(inventory.paths, ["a/.netrc", "b.ts"]);
        assert_eq!(inventory.sensitive_paths, ["a/.netrc"]);
    }

    #[test]
    fn refuses_unsafe_names_and_kinds() {
        for name in [
            "src/../etc/passwd",
            "/etc/passwd",
            "other/a",
            "src//a",
            "src/./a",
            "src/a\\..\\b",
            "src/C:/a",
            "src/",
        ] {
            let fail = inspect(&raw(&[(name, EntryType::Regular)])).unwrap_err();
            assert_eq!(fail.code, "INVALID_ARCHIVE", "{name}");
        }
        for kind in [EntryType::Link, EntryType::Fifo, EntryType::Char] {
            let fail = inspect(&raw(&[("src/a", kind)])).unwrap_err();
            assert_eq!(fail.code, "INVALID_ARCHIVE");
        }
        assert_eq!(inspect(b"not gzip").unwrap_err().code, "INVALID_ARCHIVE");
    }
}
