// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The rule of the project: which file out of a package its code can name, so
//! that `source` has it and the scan reads it (see [`super::source`]).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use iii_fx_coverage::ARCHIVE_BUDGET;

use super::build::NOT_SOURCE;

/// The repository of `folder`: the nearest folder with a `.git`.
pub(crate) fn repository(folder: &Path) -> Option<&Path> {
    let git = |dir: &&Path| fs::symlink_metadata(dir.join(".git")).is_ok();
    folder.ancestors().find(git)
}

/// Whether `real` (a canonical path), which the code of `package` (a canonical folder) names,
/// is of the project. It must be in the repository of the package, not ignored by git, with no
/// hidden name and no name of [`NOT_SOURCE`] on its path there, and not larger than
/// [`ARCHIVE_BUDGET`]. The folders that have the two do not count: what git or a name says of
/// them, it says of the package too (a project in `target/tmp/` of another repository).
pub(crate) fn in_project(package: &Path, real: &Path) -> bool {
    let Some(both) = package.ancestors().find(|dir| real.starts_with(dir)) else {
        return false;
    };
    let root = repository(package).unwrap_or(both);
    let left_out = real.strip_prefix(both).unwrap_or(real).iter().any(|name| {
        let name = name.to_string_lossy();
        name.starts_with('.') || NOT_SOURCE.contains(&&*name)
    });
    let small = |meta: fs::Metadata| meta.is_file() && meta.len() <= ARCHIVE_BUDGET;
    real.starts_with(root)
        && !left_out
        && fs::metadata(real).is_ok_and(small)
        && (!ignored(root, both, real) || tracked(root, real))
}

/// Whether git ignores `path`, by the `.gitignore` files from `root` down to it. As in
/// git, the deepest file with a pattern decides, and a file of an ignored folder is ignored:
/// not of `both`, or of a folder above it.
fn ignored(root: &Path, both: &Path, path: &Path) -> bool {
    let inner = path.strip_prefix(root).unwrap_or(path);
    let mut rules = Vec::new();
    let mut place = root.to_path_buf();
    for name in inner {
        rules.extend(ignore_rules(&place, place == root));
        place.push(name);
        if both.starts_with(&place) {
            continue;
        }
        let mut found = rules
            .iter()
            .rev()
            .map(|rule| rule.matched(&place, place != path || path.is_dir()));
        if found
            .find(|found| !found.is_none())
            .is_some_and(|found| found.is_ignore())
        {
            return true;
        }
    }
    false
}

/// The rules of the `.gitignore` in `dir`, and of `.git/info/exclude` in the root of the
/// repository. The gate asks for each file, so the rules of a text are made once.
fn ignore_rules(dir: &Path, root: bool) -> Option<Arc<Gitignore>> {
    type Known = HashMap<PathBuf, (String, Arc<Gitignore>)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
    let read = |name: &str| fs::read(dir.join(name)).unwrap_or_default();
    let mut bytes = if root {
        read(".git/info/exclude")
    } else {
        Vec::new()
    };
    bytes.push(b'\n');
    bytes.extend(read(".gitignore"));
    let text = String::from_utf8_lossy(&bytes);
    if text.trim().is_empty() {
        return None;
    }
    let mut known = KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, rules)) = known.get(dir).filter(|(old, _)| *old == text) {
        return Some(rules.clone());
    }
    let mut builder = GitignoreBuilder::new(dir);
    for line in text.lines() {
        // Git leaves out a pattern that it cannot read.
        let _ = builder.add_line(None, line.trim_start_matches('\u{feff}'));
    }
    let rules = Arc::new(builder.build().ok()?);
    known.insert(dir.to_path_buf(), (text.into_owned(), rules.clone()));
    Some(rules)
}

/// Whether the index of the repository in `root` has `path`: a pattern does not ignore a
/// tracked file.
///
/// The check reads the index itself and runs no `git`: nobody trusts the config of the
/// repository, and it can name programs that git runs on this host (`core.fsmonitor`,
/// `core.sshCommand`). A split index has only a part of the files.
fn tracked(root: &Path, path: &Path) -> bool {
    let parts = path.strip_prefix(root).unwrap_or(path).iter();
    let parts: Vec<&[u8]> = parts.map(|part| part.as_encoded_bytes()).collect();
    let path = parts.join(&b'/');
    let index = git_dir(root).and_then(|dir| fs::read(dir.join("index")));
    // The size of a hash: SHA-1, SHA-256.
    index.is_ok_and(|index| [20, 32].map(|hash| in_index(&index, hash, &path)) != [None; 2])
}

/// `path` in an index of git (gitformat-index), whose hashes have `hash` bytes.
fn in_index(index: &[u8], hash: usize, path: &[u8]) -> Option<()> {
    let number = |at: usize| {
        let bytes = index.get(at..at + 4)?;
        Some(bytes.iter().fold(0, |n, byte| n << 8 | usize::from(*byte)))
    };
    let (version, count) = (number(4)?, number(8)?);
    if !index.starts_with(b"DIRC") {
        return None;
    }
    let (mut at, mut name) = (12, Vec::new());
    for _ in 0..count {
        // The state of the file, its hash, and 2 or 4 bytes of flags.
        let start = at;
        at += 40 + hash;
        at += if index.get(at)? & 0x40 == 0 { 2 } else { 4 };
        let mut kept = 0;
        if version == 4 {
            // How many bytes the name before loses.
            let mut byte = *index.get(at)?;
            let mut lost = usize::from(byte & 127);
            while byte & 128 != 0 {
                at += 1;
                byte = *index.get(at)?;
                lost = (lost + 1).checked_mul(128)? + usize::from(byte & 127);
            }
            at += 1;
            kept = name.len().checked_sub(lost)?;
        }
        name.truncate(kept);
        let end = at + index.get(at..)?.iter().position(|byte| *byte == 0)?;
        name.extend_from_slice(&index[at..end]);
        at = match version {
            4 => end + 1,
            _ => start + (end - start) / 8 * 8 + 8,
        };
        // `folder/`: a sparse index.
        if name == path || name.ends_with(b"/") && path.starts_with(&name) {
            return Some(());
        }
    }
    None
}

/// The folder of git of the repository in `root`: `.git`, or the one that the file `.git` of a
/// submodule or of a worktree names.
fn git_dir(root: &Path) -> std::io::Result<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return Ok(git);
    }
    let text = fs::read_to_string(&git)?;
    let named = text.strip_prefix("gitdir:").map(str::trim);
    let named = named.ok_or_else(|| std::io::Error::other("`.git` names no folder"))?;
    Ok(root.join(named))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of a project in `target/` of another repository, as the tests make it:
    /// git ignores the worker too, so that says nothing about its neighbours.
    #[test]
    fn a_worker_in_an_ignored_folder_keeps_its_neighbours() {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        fs::create_dir(repo.join(".git")).expect("mkdir");
        fs::write(repo.join(".gitignore"), "/target/\nprivate/\n*.local.rs\n").expect("write");
        let cases = [
            ("target/tmp/w", "target/tmp/shared/x.rs", true),
            ("target/tmp/w", "target/tmp/shared/x.local.rs", false),
            ("target/tmp/w", "target/tmp/private/x.rs", false),
            ("target/tmp/w", "target/tmp/.keys/x.rs", false),
            ("target/tmp/w", "target/tmp/target/x.rs", false),
            ("private/w", "private/shared/x.rs", true),
            ("private/w", "shared/x.rs", true),
            ("w", "target/tmp/shared/x.rs", false),
            ("w", "private/shared/x.rs", false),
            ("w", "w/vendor/x.rs", true),
            ("w", "w/private/x.rs", false),
        ];
        for (package, file, expected) in cases {
            let (package, file) = (repo.join(package), repo.join(file));
            fs::create_dir_all(&package).expect("mkdir");
            fs::create_dir_all(file.parent().expect("a parent")).expect("mkdir");
            fs::write(&file, "").expect("write");
            assert_eq!(
                in_project(&package, &file),
                expected,
                "{file:?} of {package:?}"
            );
        }
    }

    fn git_ignores(root: &Path, path: &Path) -> bool {
        ignored(root, root, path) && !tracked(root, path)
    }

    #[cfg(unix)]
    fn git(repo: &Path, args: &[&str]) -> std::process::Output {
        let mut git = std::process::Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let git = git.arg("-C").arg(repo).args(args);
        git.output().expect("git")
    }

    #[cfg(unix)]
    #[test]
    fn a_tracked_file_is_in_each_form_of_the_index() {
        for (format, version) in [("sha1", "2"), ("sha1", "4"), ("sha256", "2"), ("sha1", "3")] {
            let temp = tempfile::tempdir().expect("a temp folder");
            let top = fs::canonicalize(temp.path()).expect("canonical");
            let repo = top.join("repo");
            let names = [
                "a",
                "data/a.md",
                "data/deep/b.md",
                "data/deep/bc.md",
                "data/z",
                "é.md",
            ];
            for name in names.iter().chain(&["data/new.md", "data/deep/b"]) {
                let path = repo.join(name);
                fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
                fs::write(path, "").expect("write");
            }
            let format = format!("--object-format={format}");
            assert!(git(&repo, &["init", "-q", &format]).status.success());
            let add = [&["add", "-f"][..], &names[..]].concat();
            assert!(git(&repo, &add).status.success());
            if version == "3" {
                // A flag of version 3.
                assert!(git(&repo, &["add", "-N", "data/new.md"]).status.success());
            } else {
                let done = git(&repo, &["update-index", "--index-version", version]);
                assert!(done.status.success(), "{done:?}");
            }
            fs::write(repo.join(".gitignore"), "*\n").expect("write");
            let index = fs::read(repo.join(".git/index")).expect("index");
            assert_eq!(index[7].to_string(), version);
            let tree = top.join("tree");
            fs::rename(repo.join(".git"), top.join("git")).expect("rename");
            fs::write(repo.join(".git"), "gitdir: ../git\n").expect("write");
            fs::rename(&repo, &tree).expect("rename");
            for name in names {
                assert!(!git_ignores(&tree, &tree.join(name)), "{version}: {name}");
            }
            assert!(git_ignores(&tree, &tree.join("data/deep/b")), "{version}");
            assert_eq!(
                git_ignores(&tree, &tree.join("data/new.md")),
                version != "3"
            );
        }
    }
}
