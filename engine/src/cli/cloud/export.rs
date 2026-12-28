// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii cloud package --output-file FILE`: the archive `deploy` would send, written to a file of the person's own.
//!
//! The file goes only outside the folder that was packed (a link or `..` that leads back into it counts as inside), only
//! into a folder that already exists, and never over anything already there, a link included. It is written private
//! to a temporary file next to it and published under its name in one step that refuses to replace: a failure leaves
//! nothing behind.

use super::fail::{Exit, Fail};
use std::io::Write;
use std::path::{Component, Path};

/// Writes `bytes` to `output`, refusing what would land inside `dir` or replace a file.
pub fn write(dir: &Path, output: &Path, bytes: &[u8]) -> Result<(), Fail> {
    let name = match output.components().next_back() {
        Some(Component::Normal(name)) => name,
        _ => {
            return Err(Fail::new(
                Exit::Usage,
                "OUTPUT_NOT_A_FILE",
                "--output-file must name a file.",
                Some("Pass a file path such as ../app.tar.gz."),
            ));
        }
    };
    let parent = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let source =
        std::fs::canonicalize(dir).map_err(|e| io("The folder to package can't be read", &e))?;
    let folder = match std::fs::canonicalize(parent) {
        Ok(folder) if folder.is_dir() => folder,
        _ => {
            return Err(Fail::new(
                Exit::Usage,
                "OUTPUT_FOLDER_MISSING",
                "The folder of --output-file doesn't exist.",
                Some("Create it first, or pass a file in a folder that exists."),
            ));
        }
    };
    if folder.starts_with(&source) {
        return Err(Fail::new(
            Exit::Usage,
            "OUTPUT_INSIDE_SOURCE",
            "--output-file is inside the folder being packaged.",
            Some("Write the package outside that folder."),
        ));
    }
    let target = folder.join(name);
    if std::fs::symlink_metadata(&target).is_ok() {
        return Err(exists());
    }
    let mut file = tempfile::Builder::new()
        .prefix(".iii-cloud-package-")
        .tempfile_in(&folder)
        .map_err(|e| io("The package can't be written", &e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| io("The package can't be written", &e))?;
    }
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .map_err(|e| io("The package can't be written", &e))?;
    // The temporary file is removed when this fails: `PersistError` holds it and drops it.
    file.persist_noclobber(&target).map_err(|e| {
        if e.error.kind() == std::io::ErrorKind::AlreadyExists {
            exists()
        } else {
            io("The package can't be written", &e.error)
        }
    })?;
    Ok(())
}

fn exists() -> Fail {
    Fail::new(
        Exit::Usage,
        "OUTPUT_EXISTS",
        "--output-file already exists.",
        Some("Pass a new file name; nothing is replaced."),
    )
}

fn io(what: &str, error: &std::io::Error) -> Fail {
    Fail::new(
        Exit::Failed,
        "IO",
        format!("{what}: {}.", error.kind()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        (root, src)
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".iii-cloud-package-"))
            .collect()
    }

    #[test]
    fn writes_outside_the_source() {
        let (root, src) = setup();
        let out = root.path().join("app.tar.gz");
        write(&src, &out, b"archive").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"archive");
        assert!(leftovers(root.path()).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn refuses_inside_the_source() {
        let (_root, src) = setup();
        let fail = write(&src, &src.join("p.tar.gz"), b"x").unwrap_err();
        assert_eq!(fail.code, "OUTPUT_INSIDE_SOURCE");
        let sub = src.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let fail = write(&src, &sub.join("..").join("p.tar.gz"), b"x").unwrap_err();
        assert_eq!(fail.code, "OUTPUT_INSIDE_SOURCE");
        assert!(!src.join("p.tar.gz").exists());
    }

    #[test]
    fn refuses_a_parent_that_leads_back_in_with_dotdot() {
        let (root, src) = setup();
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let out = other.join("..").join("src").join("p.tar.gz");
        assert_eq!(
            write(&src, &out, b"x").unwrap_err().code,
            "OUTPUT_INSIDE_SOURCE"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_link_into_the_source() {
        let (root, src) = setup();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        assert_eq!(
            write(&src, &link.join("p.tar.gz"), b"x").unwrap_err().code,
            "OUTPUT_INSIDE_SOURCE"
        );
        assert!(!src.join("p.tar.gz").exists());
    }

    #[test]
    fn never_replaces_a_file() {
        let (root, src) = setup();
        let out = root.path().join("app.tar.gz");
        std::fs::write(&out, b"old").unwrap();
        let fail = write(&src, &out, b"new").unwrap_err();
        assert_eq!(fail.code, "OUTPUT_EXISTS");
        assert!(matches!(fail.exit, Exit::Usage));
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert!(leftovers(root.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn never_replaces_a_link_even_dangling() {
        let (root, src) = setup();
        let out = root.path().join("app.tar.gz");
        std::os::unix::fs::symlink(root.path().join("nowhere"), &out).unwrap();
        assert_eq!(write(&src, &out, b"x").unwrap_err().code, "OUTPUT_EXISTS");
        assert!(!root.path().join("nowhere").exists());
    }

    #[test]
    fn creates_no_folder() {
        let (root, src) = setup();
        let out = root.path().join("missing").join("app.tar.gz");
        assert_eq!(
            write(&src, &out, b"x").unwrap_err().code,
            "OUTPUT_FOLDER_MISSING"
        );
        assert!(!root.path().join("missing").exists());
    }

    #[test]
    fn refuses_a_path_without_a_file_name() {
        let (root, src) = setup();
        let fail = write(&src, &root.path().join(".."), b"x").unwrap_err();
        assert_eq!(fail.code, "OUTPUT_NOT_A_FILE");
    }
}
