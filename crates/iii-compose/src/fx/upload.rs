// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files of a folder that go to a VM, or to the copy of a Go build, and the read of each.
//!
//! ```text
//! file ───────────────────────────▶ (path, real file) ──▶ open: through no link
//! link ──▶ real file ──▶ the rule ──▲
//!                           └────▶ Refused: an ERROR, and no upload
//! ```
//!
//! The rule is [`project_rule`], as for a Rust worker: the install in the VM runs with an
//! open network. The read opens the real file that the rule saw, and not the link again.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use super::build::{NOT_SOURCE, source_entries};
use super::includes::{Refused, git_ignores, project_rule};
use super::source::relative;

/// The upload of a folder.
#[derive(Clone, Debug, Default)]
pub struct Files {
    /// Each file, at its path in the folder, sorted.
    pub files: Vec<PathBuf>,
    /// The real file of each one of them with a link in its path.
    pub real: BTreeMap<PathBuf, PathBuf>,
    /// The links that it leaves out.
    pub refused: Vec<Refused>,
}

/// The [`super::build::source_files`] of `folder`, with the rule for each link. A link to a
/// folder is not entered: it is refused only when it leaves the project. `library`: the real
/// folder of `worker-clients`, which each VM gets apart.
pub fn files_of(folder: &Path, library: Option<&Path>) -> io::Result<Files> {
    let package = fs::canonicalize(folder)?;
    let (files, folders) = source_entries(folder)?;
    let place = |path: &Path| path.strip_prefix(folder).map(|name| package.join(name));
    let refused = |path: &Path, real: PathBuf, why| Refused {
        literal: relative(folder, path),
        path: real,
        why,
        error: true,
    };
    let mut out = Files::default();
    for file in files {
        let real = fs::canonicalize(&file)?;
        if place(&file).ok().as_ref() != Some(&real)
            && let Some(why) = link_rule(&package, &real)
        {
            if !interpreter(&file) {
                out.refused.push(refused(&file, real, why));
            }
            continue;
        }
        if real != file {
            out.real.insert(file.clone(), real);
        }
        out.files.push(file);
    }
    for link in folders {
        let real = fs::canonicalize(&link)?;
        let own = library.is_some_and(|library| real.starts_with(library))
            // Of this host, as `result` of nix or `bazel-bin`.
            || place(&link).is_ok_and(|link| git_ignores(&package, &link));
        if !own && let Some(why) = link_rule(&package, &real) {
            out.refused.push(refused(&link, real, why));
        }
    }
    Ok(out)
}

/// Why the target `real` of a link of `package` is not in the upload. A file that the upload
/// of `package` has is good.
fn link_rule(package: &Path, real: &Path) -> Option<String> {
    let own = real.strip_prefix(package).is_ok_and(|inner| {
        let mut names = inner.iter();
        !names.any(|name| NOT_SOURCE.iter().any(|left_out| name == *left_out))
    });
    if own {
        return None;
    }
    project_rule(package, real, true)
}

/// Whether `file` is in the `bin` folder of a Python venv: a link there goes to the Python of
/// the host, which is not for the VM. The upload leaves it out, with no ERROR.
fn interpreter(file: &Path) -> bool {
    let bin = file.parent().filter(|dir| dir.ends_with("bin"));
    let venv = bin.and_then(Path::parent);
    venv.is_some_and(|venv| venv.join("pyvenv.cfg").is_file())
}

/// Opens the real file `path` (a canonical path) through no link, also not in its folders: a
/// path that became a link after the check of the upload is an error.
#[cfg(unix)]
pub(crate) fn open(path: &Path) -> io::Result<File> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    use std::path::Component;

    let failed = |error: Errno| match error {
        Errno::ELOOP | Errno::ENOTDIR => changed(path),
        error => io::Error::new(
            io::Error::from(error).kind(),
            format!("{}: {error}", path.display()),
        ),
    };
    // The right to list a folder is not necessary to go through it.
    #[cfg(target_os = "linux")]
    let folder = OFlag::O_PATH;
    #[cfg(not(target_os = "linux"))]
    let folder = OFlag::O_RDONLY;
    let folder = folder | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut parts = path.components();
    let name = parts.next_back();
    if parts.next() != Some(Component::RootDir) {
        return Err(changed(path));
    }
    let mut at = open("/", folder, Mode::empty()).map_err(failed)?;
    for part in parts {
        at = openat(&at, part.as_os_str(), folder, Mode::empty()).map_err(failed)?;
    }
    let name = name.ok_or_else(|| changed(path))?;
    // Not blocked by a pipe.
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = File::from(openat(&at, name.as_os_str(), flags, Mode::empty()).map_err(failed)?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(changed(path))
    }
}

/// As on Unix, but the look at the path and the open are two steps.
#[cfg(not(unix))]
pub(crate) fn open(path: &Path) -> io::Result<File> {
    let link = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
    if path.ancestors().any(link) {
        return Err(changed(path));
    }
    File::open(path)
}

fn changed(path: &Path) -> io::Error {
    io::Error::other(format!(
        "{} is not the file that the check of the upload saw: its path has a link now, or it is \
         no file.",
        path.display()
    ))
}

/// Copies the real file `from` to `to`, with its mode.
pub(crate) fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut input = open(from)?;
    io::copy(&mut input, &mut File::create(to)?)?;
    fs::set_permissions(to, input.metadata()?.permissions())
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::build::{self, Arch, Built, Host, Request};
    use super::super::source::source_of;
    use super::super::vm::archive;
    use super::*;
    use std::io::Read as _;
    use std::os::unix::fs::symlink;

    const HOST: Host = Host {
        guest: Arch::X86_64,
    };
    const LANGUAGES: [&str; 3] = ["javascript", "python", "go"];
    const OUT: &str = "it is out of the repository";

    /// A repository with the worker `w`, and a folder out of it. A secret is `TOP-SECRET`.
    struct Tree {
        repo: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Tree {
        fn new() -> Tree {
            let dir = tempfile::tempdir().expect("a folder");
            let root = fs::canonicalize(dir.path()).expect("canonical");
            let tree = Tree {
                repo: root.join("repo"),
                _dir: dir,
            };
            for (name, text) in [
                (".git/HEAD", ""),
                (".gitignore", "private/\nresult\n"),
                (".env", "TOP-SECRET"),
                ("private/key.txt", "TOP-SECRET"),
                ("shared/b.md", "SHARED-B"),
                ("w/main.go", "package main\n"),
                ("w/go.mod", "module w\n"),
                ("w/src/a.txt", "OWN-A"),
                ("../outside/secret.txt", "TOP-SECRET"),
                ("../outside/a.txt", "TOP-SECRET"),
            ] {
                tree.write(name, text);
            }
            tree
        }

        fn at(&self, name: &str) -> PathBuf {
            super::super::source::lexical(&self.repo.join(name))
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.at(name);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
        }

        fn link(&self, name: &str, target: &str) {
            let path = self.at(name);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            symlink(target, path).expect("link");
        }

        fn request(&self, language: &str) -> Request {
            let go = language == "go";
            Request {
                name: "w".into(),
                folder: self.at("w"),
                language: Some(language.into()),
                deploy: go.then(|| "binary".into()),
                bin: go.then(|| "w".into()),
                coverage: true,
                ..Request::default()
            }
        }

        /// The names of the upload of `w`, its bytes, and each link that it leaves out: for
        /// JavaScript and Python the archive for the VM, for Go the copy that `go build` reads.
        async fn upload(&self, language: &str) -> (Vec<String>, String, Vec<(String, String)>) {
            let request = self.request(language);
            let (files, bytes, refused) = if language == "go" {
                let (copy, refused) = build::go_copy(HOST, &request, &self.at("check")).await;
                let files = build::source_files(&copy).expect("files");
                let texts = files
                    .iter()
                    .map(|file| fs::read_to_string(file).expect("text"));
                let text: String = texts.collect();
                (relatives(&copy, &files), text, refused)
            } else {
                let built = build::build(HOST, &request, &self.at("check")).await;
                let built = built.expect("a build");
                let text = text_of(&archive(&pairs(&built)).expect("archive"));
                (relatives(&built.root, &built.files), text, built.refused)
            };
            let refused = refused.into_iter().map(|one| (one.literal, one.why));
            (files, bytes, refused.collect())
        }
    }

    fn relatives(root: &Path, files: &[PathBuf]) -> Vec<String> {
        files.iter().map(|file| relative(root, file)).collect()
    }

    fn pairs(built: &Built) -> Vec<(PathBuf, String)> {
        let real = |file| built.real.get(file).unwrap_or(file).clone();
        let files = built.files.iter();
        files
            .map(|file| (real(file), relative(&built.root, file)))
            .collect()
    }

    fn text_of(gz: &[u8]) -> String {
        let mut bytes = Vec::new();
        let mut gz = flate2::read::GzDecoder::new(gz);
        gz.read_to_end(&mut bytes).expect("gzip");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn a_link_that_leaves_the_project_is_an_error_and_not_in_the_upload() {
        let hidden = "`.env` is a name that the upload leaves out";
        for language in LANGUAGES {
            for (target, why) in [
                ("../../outside/secret.txt", OUT),
                ("../.env", hidden),
                ("../private/key.txt", "git ignores it"),
                // A folder.
                ("../../outside", OUT),
                ("../private", "git ignores it"),
                // A chain: a link to a link, and a link to a file behind a linked folder.
                ("../shared/hop.txt", OUT),
                ("../shared/hop/secret.txt", OUT),
            ] {
                let tree = Tree::new();
                tree.link("shared/hop.txt", "../../outside/secret.txt");
                tree.link("shared/hop", "../../outside");
                tree.link("w/data", target);
                let (files, bytes, refused) = tree.upload(language).await;
                let case = format!("{language}: {target}");
                assert!(!bytes.contains("TOP-SECRET"), "{case}");
                assert!(bytes.contains("OWN-A"), "{case}");
                assert!(!files.iter().any(|file| file.starts_with("data")), "{case}");
                assert_eq!(refused, [("data".to_string(), why.to_string())], "{case}");
                let (source, _) = source_of(&tree.at("w")).expect("source");
                assert!(!source.contains_key("data"), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn a_link_in_the_project_is_in_the_upload_as_before() {
        for language in LANGUAGES {
            let tree = Tree::new();
            tree.write("w/.env", "OWN-ENV");
            tree.link("shared/hop.md", "b.md");
            tree.link("w/b.md", "../shared/b.md");
            tree.link("w/chain.md", "../shared/hop.md");
            tree.link("w/env.txt", ".env");
            tree.link("w/folder", "../shared");
            let (files, bytes, refused) = tree.upload(language).await;
            assert_eq!(refused, [], "{language}");
            for name in ["b.md", "chain.md", "env.txt", ".env", "src/a.txt"] {
                assert!(files.iter().any(|file| file == name), "{language}: {name}");
            }
            // As before, the upload does not enter a linked folder.
            assert!(!files.iter().any(|file| file.starts_with("folder")));
            assert_eq!(bytes.matches("SHARED-B").count(), 2, "{language}");
            assert_eq!(bytes.matches("OWN-ENV").count(), 2, "{language}");
        }
    }

    /// The links that the tools make: `node_modules/.bin` and the store of pnpm, a venv, and
    /// the output of nix. They are not in the upload, and they are no ERROR.
    #[tokio::test]
    async fn the_links_of_the_tools_of_a_project_are_no_error() {
        for language in LANGUAGES {
            let tree = Tree::new();
            tree.write("w/package.json", "{}");
            tree.write("w/node_modules/.pnpm/x@1/node_modules/x/cli.js", "MODULE");
            tree.link("w/node_modules/x", ".pnpm/x@1/node_modules/x");
            tree.link("w/node_modules/.bin/x", "../x/cli.js");
            tree.link("w/node_modules/member", "../../shared");
            tree.link("w/node_modules/stored", "../../../outside");
            for venv in [".venv", "venv"] {
                tree.write(&format!("w/{venv}/pyvenv.cfg"), "home = /usr/bin\n");
                tree.write(&format!("w/{venv}/lib/six.py"), "SIX");
                tree.link(&format!("w/{venv}/lib64"), "lib");
                tree.link(
                    &format!("w/{venv}/bin/python"),
                    "../../../../outside/secret.txt",
                );
                tree.link(&format!("w/{venv}/bin/python3"), "python");
            }
            tree.write("w/vendor/modules.txt", "GO-VENDOR");
            tree.write("w/vendor/x.dev/y/y.go", "package y\n");
            tree.link("w/result", "../../outside");
            let (files, bytes, refused) = tree.upload(language).await;
            assert_eq!(refused, [], "{language}");
            assert!(!bytes.contains("TOP-SECRET") && !bytes.contains("MODULE"));
            let mut expected = vec![
                "go.mod",
                "main.go",
                "package.json",
                "src/a.txt",
                "vendor/modules.txt",
                "vendor/x.dev/y/y.go",
                "venv/lib/six.py",
                "venv/pyvenv.cfg",
            ];
            if language == "go" {
                expected.push("zz_iii_fx_coverage.go");
            }
            assert_eq!(files, expected, "{language}");
        }
    }

    /// Between the check of the upload and the read of a file.
    #[tokio::test]
    async fn a_path_that_becomes_a_link_after_the_check_is_not_read() {
        type Change = fn(&Tree);
        let changes: [(&str, Change, Option<&str>); 5] = [
            (
                "the file",
                |tree| {
                    fs::remove_file(tree.at("w/src/a.txt")).expect("remove");
                    tree.link("w/src/a.txt", "../../../outside/a.txt");
                },
                None,
            ),
            (
                "its folder",
                |tree| {
                    fs::rename(tree.at("w/src"), tree.at("old")).expect("rename");
                    tree.link("w/src", "../../outside");
                },
                None,
            ),
            (
                "the target of the link",
                |tree| {
                    fs::remove_file(tree.at("shared/b.md")).expect("remove");
                    tree.link("shared/b.md", "../../outside/secret.txt");
                },
                None,
            ),
            (
                "a pipe",
                |tree| {
                    fs::remove_file(tree.at("w/src/a.txt")).expect("remove");
                    let mode = nix::sys::stat::Mode::S_IRWXU;
                    nix::unistd::mkfifo(&tree.at("w/src/a.txt"), mode).expect("mkfifo");
                },
                None,
            ),
            // The read is of the file that the check saw.
            (
                "the link",
                |tree| {
                    fs::remove_file(tree.at("w/b.md")).expect("remove");
                    tree.link("w/b.md", "../../outside/secret.txt");
                },
                Some("SHARED-B"),
            ),
        ];
        for language in LANGUAGES {
            for (what, change, good) in changes {
                let tree = Tree::new();
                tree.link("w/b.md", "../shared/b.md");
                let read = if language == "go" {
                    let found = files_of(&tree.at("w"), None).expect("files");
                    change(&tree);
                    let real = |file| found.real.get(file).unwrap_or(file);
                    let to = tree.at("copy");
                    let texts = found.files.iter().map(|file| {
                        copy(real(file), &to)?;
                        fs::read_to_string(&to)
                    });
                    texts.collect::<io::Result<String>>()
                } else {
                    let request = tree.request(language);
                    let temp = tree.at("check");
                    let built = build::build(HOST, &request, &temp).await;
                    let built = built.expect("a build");
                    change(&tree);
                    archive(&pairs(&built)).map(|bytes| text_of(&bytes))
                };
                let case = format!("{language}: {what}");
                match (read, good) {
                    (Ok(text), Some(good)) => {
                        assert!(
                            text.contains(good) && !text.contains("TOP-SECRET"),
                            "{case}"
                        );
                    }
                    (Err(error), None) => {
                        assert!(
                            error.to_string().contains("has a link now"),
                            "{case}: {error}"
                        );
                    }
                    (read, _) => panic!("{case}: {read:?}"),
                }
            }
        }
    }
}
