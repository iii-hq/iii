// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The library `worker-clients` of `fx::generate` in a check. It is beside
//! the compose file, one folder per language:
//!
//! ```text
//! interfaces  the interface.json of each container: the function ids of the calls that the scan reads
//! stale       the files of a called worker whose `from` line has another SHA-256 than its interface now
//! files       what each VM of the check gets at /worker-clients
//! generated   a path dependency on the library: its manifest has the iii:generated mark
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use iii_sandbox_contract::RESERVED_GUEST_PATHS;
use sha2::{Digest, Sha256};

use super::error::FxError;
use super::gate::Gate;
use super::generate::text::MARK;
use super::includes::project_rule;
use super::json::{Json, Obj};
use super::list::repeated_id;
use super::source::{links_not_uploaded, relative};
use super::target::INTERFACE_FILE;
use super::vm::WORK;
use crate::config::ComposeFile;
use crate::vm_call::{WORKER_CLIENTS_DIR, WORKER_CLIENTS_GUEST_PATH};

/// The manifests that a package of the library has, one per language.
const MANIFESTS: [&str; 4] = ["package.json", "Cargo.toml", "pyproject.toml", "go.mod"];

/// The library of a compose file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Library {
    /// The folder of the compose file.
    pub base: PathBuf,
    /// `<base>/worker-clients`.
    pub folder: PathBuf,
    /// Each container with an `interface.json`, in the order of the compose file.
    pub workers: Vec<Worker>,
}

/// A container with an `interface.json`: the library can have its calls.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Worker {
    /// The container key.
    pub name: String,
    /// Its `interface.json`, as a canonical path when it is one.
    pub interface: PathBuf,
    /// The SHA-256 of its bytes, in hex.
    pub sha256: String,
    pub value: Obj,
}

/// The library beside a compose file, or None when there is no folder
/// `worker-clients`. The interfaces are the ones that `fx::generate` reads:
/// in the `path://` folder of a container, or in `.iii/workers/<container>/`
/// for a package. A file that does not read is left out.
pub fn library_of(compose: &ComposeFile) -> Option<Library> {
    let mut library = library_at(&compose.base_dir)?;
    let mut workers = Vec::new();
    for (name, container) in &compose.containers {
        let file =
            crate::build_step::worker_dir(&compose.path, name, container).join(INTERFACE_FILE);
        // A link is its target: `stale` compares the target of each `from` path.
        let file = fs::canonicalize(&file).unwrap_or(file);
        let Ok(bytes) = fs::read(&file) else {
            continue;
        };
        let Some(value) = serde_json::from_slice::<Json>(&bytes)
            .ok()
            .and_then(|value| value.as_obj().cloned())
            .filter(|value| repeated_id(value).is_none())
        else {
            continue;
        };
        workers.push(Worker {
            name: name.clone(),
            interface: file,
            sha256: hex::encode(Sha256::digest(&bytes)),
            value,
        });
    }
    library.workers = workers;
    Some(library)
}

/// The library beside the compose folder `base`, with no interfaces: the
/// folders only. None when there is no folder `worker-clients`.
pub fn library_at(base: &Path) -> Option<Library> {
    let folder = base.join(WORKER_CLIENTS_DIR);
    if !folder.is_dir() {
        return None;
    }
    Some(Library {
        base: fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf()),
        folder: fs::canonicalize(&folder).unwrap_or(folder),
        workers: Vec::new(),
    })
}

/// The folder of the library of a worker language: `typescript` is `javascript`.
pub fn target_of(language: &str) -> Option<&'static str> {
    match language {
        "javascript" | "typescript" => Some("javascript"),
        "rust" => Some("rust"),
        "python" => Some("python"),
        "go" => Some("go"),
        _ => None,
    }
}

/// The comment at the start of a text, each line without its mark (`//` or
/// `#`) and one space, when the first line is the mark of `fx::generate`.
/// None for a file of a person.
fn generated_header(text: &str) -> Option<Vec<&str>> {
    let text = text.trim_start();
    let mark = ["//", "#"]
        .into_iter()
        .find(|mark| text.starts_with(mark))?;
    let lines: Vec<&str> = text
        .lines()
        .map_while(|line| line.trim_start().strip_prefix(mark))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect();
    lines.first()?.starts_with(MARK).then_some(lines)
}

/// Each `from <path> sha256:<hex>` line of a generated file: (path, hex).
pub(crate) fn sources_of(text: &str) -> Vec<(&str, &str)> {
    generated_header(text)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|line| line.strip_prefix("from "))
        .filter_map(|line| line.rsplit_once(" sha256:"))
        .collect()
}

/// Whether `dir` is a package of the library: a manifest there has the
/// `iii:generated` mark. `package.json` has it as the value of its `//` key;
/// `Cargo.toml`, `pyproject.toml` and `go.mod` as their first comment.
pub fn generated_package(dir: &Path) -> bool {
    MANIFESTS.iter().any(|name| {
        let Ok(text) = fs::read_to_string(dir.join(name)) else {
            return false;
        };
        if *name == "package.json" {
            return serde_json::from_str::<Json>(&text).is_ok_and(|value| {
                value
                    .get("//")
                    .and_then(Json::as_str)
                    .is_some_and(|mark| mark.starts_with(MARK))
            });
        }
        generated_header(&text).is_some()
    })
}

/// A warning for each called worker whose files in the library of `target`
/// (`javascript`, `rust`, `python`, `go`) are older than its `interface.json`:
/// the `from` line of the file has another SHA-256 than the file now.
/// `called`: the workers whose functions the scan found called through the
/// library.
pub fn stale(library: &Library, target: &str, called: &BTreeSet<&str>) -> Vec<String> {
    let folder = library.folder.join(target);
    let Ok(files) = super::build::source_files(&folder) else {
        return Vec::new();
    };
    // {worker: its files older than its interface}
    let mut old: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        for (path, sha256) in sources_of(&text) {
            let named = library.base.join(path);
            let named = fs::canonicalize(&named).unwrap_or(named);
            let changed = library.workers.iter().filter(|worker| {
                called.contains(worker.name.as_str())
                    && worker.interface == named
                    && !worker.sha256.eq_ignore_ascii_case(sha256)
            });
            for worker in changed {
                old.entry(&worker.name)
                    .or_default()
                    .push(relative(&library.base, &file));
            }
        }
    }
    old.into_iter()
        .map(|(name, files)| {
            let worker = library.workers.iter().find(|w| w.name == name);
            let interface = worker.map_or_else(String::new, |w| {
                relative(&library.base, &w.interface)
            });
            let (are, them) = if files.len() == 1 {
                ("is", "it")
            } else {
                ("are", "them")
            };
            format!(
                "{} {are} older than {interface}. `iii call fx::generate target={target} worker={name}` makes {them} again.",
                files.join(", ")
            )
        })
        .collect()
}

/// The path from a worker folder to `<base>/worker-clients/<sub>`, as the
/// worker refers to the library: by the name `worker-clients`, a folder or a
/// link, not by the folder that a link goes to. `worker` and `base` are
/// canonical. The install line of `fx::generate` and the place of the library
/// in a VM ([`place_in`]) both come from it: the host, the Go build copy, a VM
/// of the check and a VM at run time read the same path.
pub fn library_path(worker: &Path, base: &Path, sub: &str) -> String {
    let mut place = base.join(WORKER_CLIENTS_DIR);
    if !sub.is_empty() {
        place = place.join(sub);
    }
    relative(worker, &place)
}

/// Where a VM has the library: the [`library_path`] of the worker folder,
/// from `home`, the folder of the worker in the VM ([`guest_path_in`]). So a
/// worker in `workers/<w>` or deeper has `/worker-clients`, and a worker in
/// the compose folder `<home>/worker-clients`. With no relative path (another
/// drive): `/worker-clients`.
pub fn place_in(home: &str, library: &Library, worker: &Path) -> String {
    guest_path_in(home, &library_path(worker, &library.base, ""))
        .unwrap_or_else(|| WORKER_CLIENTS_GUEST_PATH.to_string())
}

/// [`place_in`] for a VM of the check: from `/work`.
pub fn guest_place(library: &Library, worker: &Path) -> String {
    place_in(WORK, library, worker)
}

/// The second place of a linked library in a VM: the folder that
/// `worker-clients` links to, by the same rule. npm saves that folder (it
/// resolves links) in `package.json` and `package-lock.json`, whatever path
/// its install names. None for a folder, or when it is the place of the
/// library: the copy is there.
pub fn alias_place_in(home: &str, library: &Library, worker: &Path) -> Option<String> {
    let alias = guest_path_in(home, &relative(worker, &library.folder))?;
    (alias != place_in(home, library, worker)).then_some(alias)
}

/// [`alias_place_in`] for a VM of the check: a link there goes to
/// [`guest_place`], the one read-only copy.
pub fn guest_alias(library: &Library, worker: &Path) -> Option<String> {
    alias_place_in(WORK, library, worker)
}

/// The worker languages whose install is npm, as the JavaScript writer
/// names them: npm saves the target of a link.
const NPM_LANGUAGES: [&str; 2] = ["javascript", "typescript"];

/// The second place of a linked library in the VM of an npm worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alias {
    /// The place in the VM: a link there goes to the library.
    pub place: String,
    /// The folder that `worker-clients` links to, from the compose folder.
    pub target: String,
}

impl Alias {
    /// Why the VM of `worker` cannot have the alias (`why`), and what to do.
    pub fn refused(&self, worker: &str, why: &str) -> FxError {
        FxError::bad(format!(
            "`worker-clients` links to `{}`. npm saves that folder in the `package.json` of `{worker}`, \
             so its VM needs the library at {} too, but {why}. Make `worker-clients` a real folder, \
             or link it to a folder whose place in the VM is free, as a folder in the compose folder.",
            self.target, self.place
        ))
    }
}

/// The alias of a VM of a worker in `language`, with the worker folder at
/// `home` in the VM ([`alias_place_in`]): only for npm. An error when the VM
/// has no free place for it ([`not_free`]), found before any build or VM.
pub fn alias_in(
    home: &str,
    library: &Library,
    name: &str,
    worker: &Path,
    language: Option<&str>,
) -> Result<Option<Alias>, FxError> {
    if !language.is_some_and(|language| NPM_LANGUAGES.contains(&language)) {
        return Ok(None);
    }
    let Some(place) = alias_place_in(home, library, worker) else {
        return Ok(None);
    };
    let alias = Alias {
        place,
        target: relative(&library.base, &library.folder),
    };
    match not_free(home, &alias.place, &place_in(home, library, worker)) {
        Some(why) => Err(alias.refused(name, &why)),
        None => Ok(Some(alias)),
    }
}

/// [`alias_in`] for a VM of the check: from `/work`.
pub fn alias_of(
    library: &Library,
    name: &str,
    worker: &Path,
    language: Option<&str>,
) -> Result<Option<Alias>, FxError> {
    alias_in(WORK, library, name, worker, language)
}

/// Why a VM has no free place at `alias` for a link to the library at
/// `place`. A VM has one worker, so these are all its places: the library
/// (the alias is in it, or contains it), the worker folder `home`, and the
/// folders of the system ([`RESERVED_GUEST_PATHS`] of the sandbox contract,
/// which hold the state of the check too). A place in `home` is free: it is
/// the folder of the target in the files of the worker, which a VM of the
/// check leaves out (the library gives them) and a VM at run time copies.
/// None for a free place.
fn not_free(home: &str, alias: &str, place: &str) -> Option<String> {
    let at = Path::new(alias);
    if at.starts_with(place) {
        return Some(format!(
            "{alias} is in {place}, where the VM has the library"
        ));
    }
    if Path::new(place).starts_with(at) {
        return Some(format!(
            "{alias} contains {place}, where the VM has the library"
        ));
    }
    // Only `/` contains `home`, and it contains `place` too.
    if alias == home {
        return Some(format!("{home} is the folder of the worker"));
    }
    if at.starts_with(home) {
        return None;
    }
    let system = RESERVED_GUEST_PATHS
        .iter()
        .find(|system| at.starts_with(system))?;
    Some(if alias == *system {
        format!("{system} is a folder of the system")
    } else {
        format!("{alias} is in {system}, a folder of the system")
    })
}

/// A path relative to the worker as a shell in a VM of the check reads it
/// from `/work` ([`guest_path_in`]).
pub fn guest_path(path: &str) -> Option<String> {
    guest_path_in(WORK, path)
}

/// A path relative to the worker as a shell in the VM reads it from `home`,
/// the folder of the worker there: `..` at `/` stays at `/`. None for a path
/// with a root (another drive).
pub fn guest_path_in(home: &str, path: &str) -> Option<String> {
    if Path::new(path).is_absolute() || Path::new(path).has_root() {
        return None;
    }
    let mut parts: Vec<&str> = home.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// Whether a file of a worker folder is a file of the library: the VM gets
/// it with the library, read-only, not with the files of the worker.
pub fn holds(library: &Library, file: &Path) -> bool {
    file.starts_with(library.base.join(WORKER_CLIENTS_DIR)) || file.starts_with(&library.folder)
}

/// The gate of the library: `worker-clients` must be a folder of the project of the compose
/// file, or a link to one. Each VM gets it.
pub fn gate(library: &Library) -> Result<Gate, FxError> {
    let at = library.base.join(WORKER_CLIENTS_DIR);
    let refused = |why: String| {
        let (at, folder) = (at.display(), library.folder.display());
        FxError::bad(format!("the check does not use {at} -> {folder}: {why}."))
    };
    if library.folder != at
        && let Some(why) = project_rule(&library.base, &at, &library.folder, true)
    {
        return Err(refused(why));
    }
    Gate::of(&library.folder).map_err(|error| refused(error.to_string()))
}

/// The files of the library for a VM: each file, and its name under the
/// place of the library. The names of [`super::build::source_files`] stay out,
/// and a link that leaves the project is an error.
pub fn files(library: &Library) -> Result<(Gate, Vec<(PathBuf, String)>), FxError> {
    let mut gate = gate(library)?;
    let mut refused = Vec::new();
    let found = gate.walk(&library.folder, true, None, &mut refused);
    let found = found.map_err(|error| {
        FxError::bad(format!(
            "the files of {}: {error}",
            library.folder.display()
        ))
    })?;
    let errors = refused.iter().filter(|one| one.error);
    if let Some(error) = links_not_uploaded(&library.folder, errors) {
        return Err(FxError::bad(error));
    }
    let named = found.into_iter().filter_map(|file| {
        let name = file
            .strip_prefix(&library.folder)
            .ok()?
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        Some((file, name))
    });
    let named = named.collect();
    Ok((gate, named))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new() -> Self {
            Tree(tempfile::tempdir().expect("a temp folder"))
        }

        fn path(&self, relative: &str) -> PathBuf {
            fs::canonicalize(self.0.path())
                .expect("canonical")
                .join(relative)
        }

        fn write(&self, relative: &str, text: &str) -> &Self {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
            self
        }

        fn compose(&self) -> ComposeFile {
            ComposeFile::load(self.path("worker-compose.yaml")).expect("a compose file")
        }
    }

    fn sha(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    const STATE: &str = r#"{"worker": "state", "functions": [{"id": "state::set"}]}"#;

    /// A project: `state` (path://), `notes` (path://, no interface), `http`
    /// (a package in `.iii/workers/http/`), the library of JavaScript.
    fn project() -> Tree {
        let tree = Tree::new();
        tree.write(
            "worker-compose.yaml",
            "containers:\n  state:\n    worker: path://./workers/state\n  \
             notes:\n    worker: path://./workers/notes\n  \
             http:\n    worker: package://http\n    version: \"1\"\n",
        )
        .write("workers/state/iii.worker.yaml", "name: state\n")
        .write("workers/state/interface.json", STATE)
        .write("workers/notes/iii.worker.yaml", "name: notes\n")
        .write(
            ".iii/workers/http/interface.json",
            r#"{"functions": [{"id": "http::status"}]}"#,
        )
        .write(
            "worker-clients/javascript/state.js",
            &format!(
                "// iii:generated by fx::generate. Do not edit.\n// from workers/state/interface.json sha256:{}\n\nexport const state = {{}}\n",
                sha(STATE)
            ),
        );
        tree
    }

    #[test]
    fn the_library_has_each_container_with_an_interface() {
        let tree = project();
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(library.folder, tree.path("worker-clients"));
        let workers: Vec<(&str, PathBuf)> = library
            .workers
            .iter()
            .map(|w| (w.name.as_str(), w.interface.clone()))
            .collect();
        assert_eq!(
            workers,
            [
                ("state", tree.path("workers/state/interface.json")),
                ("http", tree.path(".iii/workers/http/interface.json")),
            ]
        );
        assert_eq!(library.workers[0].sha256, sha(STATE));
        // No folder: no library.
        fs::remove_dir_all(tree.path("worker-clients")).expect("remove");
        assert!(library_of(&tree.compose()).is_none());
    }

    #[test]
    fn the_library_has_no_interface_with_an_id_twice() {
        let tree = project();
        tree.write(
            "workers/state/interface.json",
            r#"{"functions": [{"id": "state::set"}, {"id": "state::set"}]}"#,
        );
        let library = library_of(&tree.compose()).expect("a library");
        let names: Vec<&str> = library.workers.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["http"]);
    }

    #[test]
    fn a_called_worker_whose_interface_changed_gives_a_warning() {
        let tree = project();
        let called = BTreeSet::from(["state"]);
        let library = library_of(&tree.compose()).expect("a library");
        assert!(stale(&library, "javascript", &called).is_empty());
        // The interface changed after the file was made.
        tree.write(
            "workers/state/interface.json",
            r#"{"functions": [{"id": "state::set"}, {"id": "state::get"}]}"#,
        )
        .write(
            "worker-clients/javascript/state.d.ts",
            &format!(
                "// iii:generated by fx::generate. Do not edit.\n// from workers/state/interface.json sha256:{}\n",
                sha(STATE)
            ),
        );
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(
            stale(&library, "javascript", &called),
            [
                "worker-clients/javascript/state.d.ts, worker-clients/javascript/state.js are older \
                 than workers/state/interface.json. `iii call fx::generate target=javascript \
                 worker=state` makes them again."
            ]
        );
        // A worker that the target does not call, another language: no warning.
        assert!(stale(&library, "javascript", &BTreeSet::from(["http"])).is_empty());
        assert!(stale(&library, "python", &called).is_empty());
        // A file of a person has no `from` line that counts.
        tree.write(
            "worker-clients/javascript/state.d.ts",
            &format!(
                "// from workers/state/interface.json sha256:{}\n",
                sha("old")
            ),
        );
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(stale(&library, "javascript", &called).len(), 1);
        assert!(stale(&library, "javascript", &called)[0].starts_with(
            "worker-clients/javascript/state.js is older than workers/state/interface.json. "
        ));
    }

    #[cfg(unix)]
    #[test]
    fn an_interface_that_is_a_link_is_its_target() {
        let tree = project();
        tree.write("shared/state.json", STATE);
        fs::remove_file(tree.path("workers/state/interface.json")).expect("remove");
        std::os::unix::fs::symlink(
            "../../shared/state.json",
            tree.path("workers/state/interface.json"),
        )
        .expect("a link");
        let called = BTreeSet::from(["state"]);
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(library.workers[0].interface, tree.path("shared/state.json"));
        assert!(stale(&library, "javascript", &called).is_empty());
        // The target changed: the file made from the link is older.
        tree.write("shared/state.json", r#"{"functions": []}"#);
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(
            stale(&library, "javascript", &called),
            [
                "worker-clients/javascript/state.js is older than shared/state.json. \
                 `iii call fx::generate target=javascript worker=state` makes it again."
            ]
        );
    }

    #[test]
    fn a_python_header_and_its_hash_in_upper_case() {
        let tree = project();
        tree.write(
            "worker-clients/python/worker_clients/state.py",
            &format!(
                "# iii:generated by fx::generate. Do not edit.\n# from workers/state/interface.json sha256:{}\n",
                sha(STATE).to_uppercase()
            ),
        );
        let library = library_of(&tree.compose()).expect("a library");
        assert!(stale(&library, "python", &BTreeSet::from(["state"])).is_empty());
        tree.write("workers/state/interface.json", "{}");
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(
            stale(&library, "python", &BTreeSet::from(["state"])),
            [
                "worker-clients/python/worker_clients/state.py is older than \
                 workers/state/interface.json. `iii call fx::generate target=python worker=state` \
                 makes it again."
            ]
        );
    }

    /// The headers of the Rust, Python and Go writers: a `worker:` line, and
    /// in Go the `Code generated` line after the `from` lines.
    #[test]
    fn the_headers_of_the_rust_python_and_go_files() {
        let tree = project();
        let mark = "iii:generated by fx::generate. Do not edit.";
        let from = |sha: &str| format!("from workers/state/interface.json sha256:{sha}");
        let write = |sha: &str| {
            tree.write(
                "worker-clients/rust/src/state.rs",
                &format!("// {mark}\n// {}\n// worker: state\n\n//! The calls.\n", from(sha)),
            )
            .write(
                "worker-clients/python/worker_clients/state.py",
                &format!("# {mark}\n# {}\n# worker: state\n\n\"\"\"The calls.\"\"\"\n", from(sha)),
            )
            .write("worker-clients/python/worker_clients/py.typed", "")
            .write(
                "worker-clients/go/state/state.go",
                &format!(
                    "// {mark}\n// {}\n// worker: state\n// Code generated by fx::generate. DO NOT EDIT.\n\npackage state\n",
                    from(sha)
                ),
            );
        };
        let called = BTreeSet::from(["state"]);
        write(&sha(STATE));
        let library = library_of(&tree.compose()).expect("a library");
        for target in ["rust", "python", "go"] {
            assert!(stale(&library, target, &called).is_empty(), "{target}");
        }
        write(&sha("an older interface"));
        let library = library_of(&tree.compose()).expect("a library");
        let files: Vec<String> = ["rust", "python", "go"]
            .into_iter()
            .flat_map(|target| stale(&library, target, &called))
            .map(|warning| {
                warning
                    .split(" is older")
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(
            files,
            [
                "worker-clients/rust/src/state.rs",
                "worker-clients/python/worker_clients/state.py",
                "worker-clients/go/state/state.go",
            ]
        );
    }

    #[test]
    fn a_package_of_the_library_has_the_mark_in_its_manifest() {
        let tree = Tree::new();
        tree.write(
            "js/package.json",
            r#"{"//": "iii:generated by fx::generate. Do not edit.", "name": "worker-clients"}"#,
        )
        .write(
            "rs/Cargo.toml",
            "# iii:generated by fx::generate. Do not edit.\n[package]\nname = \"worker-clients\"\n",
        )
        .write(
            "py/pyproject.toml",
            "\n# iii:generated by fx::generate. Do not edit.\n[project]\n",
        )
        .write(
            "go/go.mod",
            "// iii:generated by fx::generate. Do not edit.\nmodule worker-clients\n",
        )
        .write(
            "mine/package.json",
            r#"{"name": "x", "//": "not iii:generated"}"#,
        )
        .write(
            "mine2/Cargo.toml",
            "[package]\n# iii:generated by fx::generate. Do not edit.\n",
        )
        .write("mine3/package.json", "// iii:generated\n{");
        for generated in ["js", "rs", "py", "go"] {
            assert!(generated_package(&tree.path(generated)), "{generated}");
        }
        for mine in ["mine", "mine2", "mine3", "none"] {
            assert!(!generated_package(&tree.path(mine)), "{mine}");
        }
    }

    /// A VM has the library at its place from the worker folder on the host,
    /// from `/work`: a link keeps its name, and the files of its target are
    /// the library's too.
    #[cfg(unix)]
    #[test]
    fn a_vm_has_the_library_at_its_place_from_the_worker() {
        let tree = project();
        let library = library_of(&tree.compose()).expect("a library");
        let place = |library: &Library, worker: &str| guest_place(library, &tree.path(worker));
        assert_eq!(place(&library, "workers/state"), "/worker-clients");
        assert_eq!(place(&library, "state"), "/worker-clients");
        assert_eq!(place(&library, "a/b/c"), "/worker-clients");
        assert_eq!(place(&library, "."), "/work/worker-clients");
        // A folder has one place.
        assert_eq!(guest_alias(&library, &tree.path(".")), None);
        assert_eq!(guest_alias(&library, &tree.path("workers/state")), None);
        assert!(holds(
            &library,
            &tree.path("worker-clients/javascript/state.js")
        ));
        assert!(!holds(&library, &tree.path("workers/state/main.rs")));

        fs::create_dir_all(tree.path("shared")).expect("mkdir");
        fs::rename(tree.path("worker-clients"), tree.path("shared/clients")).expect("move");
        std::os::unix::fs::symlink("shared/clients", tree.path("worker-clients")).expect("a link");
        let library = library_of(&tree.compose()).expect("a library");
        assert_eq!(library.folder, tree.path("shared/clients"));
        assert_eq!(place(&library, "."), "/work/worker-clients");
        assert_eq!(place(&library, "workers/state"), "/worker-clients");
        // The place of the target too, from the same worker folder.
        let alias = |worker: &str| guest_alias(&library, &tree.path(worker));
        assert_eq!(alias(".").as_deref(), Some("/work/shared/clients"));
        assert_eq!(alias("workers/state").as_deref(), Some("/shared/clients"));
        assert_eq!(alias("shared").as_deref(), Some("/work/clients"));
        assert!(holds(
            &library,
            &tree.path("shared/clients/javascript/state.js")
        ));
        assert!(holds(
            &library,
            &tree.path("worker-clients/javascript/state.js")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn an_npm_worker_has_no_alias_in_a_folder_of_the_system() {
        // `worker-clients -> lib`: from `workers/state`, the alias is `/lib`.
        let tree = project();
        fs::rename(tree.path("worker-clients"), tree.path("lib")).expect("move");
        std::os::unix::fs::symlink("lib", tree.path("worker-clients")).expect("a link");
        let library = library_of(&tree.compose()).expect("a library");
        let alias = |worker: &str, language: &str| {
            alias_of(&library, "web", &tree.path(worker), Some(language))
        };
        let error = alias("workers/state", "typescript").expect_err("a folder of the system");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert_eq!(
            error.to_string(),
            "`worker-clients` links to `lib`. npm saves that folder in the `package.json` of \
             `web`, so its VM needs the library at /lib too, but /lib is a folder of the system. \
             Make `worker-clients` a real folder, or link it to a folder whose place in the VM is \
             free, as a folder in the compose folder."
        );
        // Under a folder of the system too.
        fs::create_dir_all(tree.path("usr")).expect("mkdir");
        fs::rename(tree.path("lib"), tree.path("usr/clients")).expect("move");
        fs::remove_file(tree.path("worker-clients")).expect("rm");
        std::os::unix::fs::symlink("usr/clients", tree.path("worker-clients")).expect("a link");
        let library = library_of(&tree.compose()).expect("a library");
        let error = alias_of(
            &library,
            "web",
            &tree.path("workers/state"),
            Some("javascript"),
        )
        .expect_err("in a folder of the system");
        assert!(
            error.to_string().contains(
                "at /usr/clients too, but /usr/clients is in /usr, a folder of the system"
            ),
            "{error}"
        );
        // Not npm: no alias. A free place: the alias.
        let free = |worker: &str, language: Option<&str>| {
            alias_of(&library, "web", &tree.path(worker), language).expect("no error")
        };
        assert_eq!(free("workers/state", Some("python")), None);
        assert_eq!(free("workers/state", None), None);
        assert_eq!(
            free(".", Some("typescript")),
            Some(Alias {
                place: "/work/usr/clients".into(),
                target: "usr/clients".into(),
            })
        );
    }

    /// Places of an alias against the other places of the VM, as paths only.
    #[cfg(unix)]
    #[test]
    fn an_alias_that_overlaps_a_place_of_the_vm_is_refused() {
        let library = |target: &str| Library {
            base: PathBuf::from("/T/project"),
            folder: PathBuf::from(target),
            workers: Vec::new(),
        };
        let web = Path::new("/T/project/workers/web");
        let refusal = |target: &str, worker: &Path| {
            alias_of(&library(target), "web", worker, Some("typescript"))
                .expect_err("refused")
                .to_string()
        };
        // `worker-clients -> ../worker-clients/team`: in the library.
        let team = refusal("/T/worker-clients/team", web);
        assert!(
            team.starts_with(
                "`worker-clients` links to `../worker-clients/team`. npm saves that folder in \
                 the `package.json` of `web`, so its VM needs the library at \
                 /worker-clients/team too, but /worker-clients/team is in /worker-clients, \
                 where the VM has the library."
            ),
            "{team}"
        );
        // `worker-clients -> ..`: above the library.
        assert!(
            refusal("/T", web).contains("but / contains /worker-clients, where the VM has"),
            "above"
        );
        // `worker-clients -> workers/web`: the worker folder.
        assert!(
            refusal("/T/project/workers/web", web)
                .contains("but /work is the folder of the worker"),
            "the worker"
        );
        // `worker-clients -> ../worker-clients`: the place of the library,
        // where the copy is. No alias.
        let exact = library("/T/worker-clients");
        assert_eq!(guest_alias(&exact, web), None);
        assert_eq!(
            alias_of(&exact, "web", web, Some("typescript")).expect("no error"),
            None
        );
        // From the compose folder, the team folder is a free place.
        let root = Path::new("/T/project");
        assert_eq!(
            alias_of(
                &library("/T/worker-clients/team"),
                "web",
                root,
                Some("typescript")
            )
            .expect("free"),
            Some(Alias {
                place: "/worker-clients/team".into(),
                target: "../worker-clients/team".into(),
            })
        );
    }

    #[test]
    fn the_files_of_a_vm_have_their_path_in_the_library() {
        let tree = project();
        tree.write("worker-clients/javascript/node_modules/x/index.js", "")
            .write("worker-clients/rust/src/lib.rs", "")
            .write("worker-clients/rust/target/debug/x", "");
        let library = library_of(&tree.compose()).expect("a library");
        let names: Vec<String> = files(&library)
            .expect("files")
            .1
            .into_iter()
            .map(|(file, name)| {
                assert_eq!(file, tree.path("worker-clients").join(&name));
                name
            })
            .collect();
        assert_eq!(names, ["javascript/state.js", "rust/src/lib.rs"]);
    }

    /// Each VM gets the library: a link to a folder that is not of the project is an error.
    #[cfg(unix)]
    #[test]
    fn a_library_behind_a_link_out_of_the_project_is_not_used() {
        let link = std::os::unix::fs::symlink::<&str, PathBuf>;
        for (git, target, why) in [
            (true, "../outside", Some("it is out of the repository")),
            (true, "private", Some("git ignores it")),
            (true, "shared/clients", None),
            (true, "", None),
            (false, "shared/clients", None),
            (
                false,
                "../outside",
                Some("the project has no `.git`, so its root is not known"),
            ),
        ] {
            let tree = Tree::new();
            if git {
                tree.write("p/.git/HEAD", "");
            }
            for folder in ["outside", "p/private", "p/shared/clients"] {
                tree.write(&format!("{folder}/javascript/state.js"), "");
            }
            if target.is_empty() {
                // The folder itself: also when git ignores it.
                tree.write("p/worker-clients/javascript/state.js", "");
            } else {
                link(target, tree.path("p/worker-clients")).expect("link");
            }
            tree.write("p/.gitignore", "private/\nworker-clients/\n");
            let library = library_at(&tree.path("p")).expect("a library");
            match (gate(&library), why) {
                (Ok(_), None) => assert_eq!(files(&library).expect("files").1.len(), 1),
                (Err(error), Some(why)) => {
                    assert!(error.to_string().ends_with(&format!(": {why}.")), "{error}");
                    assert!(files(&library).is_err(), "{target}");
                }
                (found, _) => panic!("{target}: {found:?}"),
            }
        }
    }
}
