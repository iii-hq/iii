// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The one gate from the host to a VM of the check: the install and the build in a VM run code
//! of the worker with an open network.
//!
//! ```text
//! a host file ─▶ Gate: walk, pass ─▶ Gate::open ─▶ Checked ─▶ Archive ─▶ Payload ─▶ Vm::write
//!                      └▶ Refused                                          ▲
//! a text of the check ───────────── Payload::{made, token, build, mock} ────┘
//! ```
//!
//! The types hold it. `Vm::write` takes a [`Payload`], an [`Archive`] takes a [`Checked`] and no
//! path, and only this module makes them. [`Gate::open`] opens only a path that the gate passed.
//! It looks at the rule again, and it opens the real file that it saw through no link in any
//! part of the path.
//!
//! ```text
//! goes into a VM                      passes
//! a source worker, its dependencies   build::build             walk
//! a Go worker (its host build)        build::copy_go           walk, pass_config: go reads a copy
//! a Rust worker                       source::build_closure    walk, pass, pass_config,
//!                                                              pass_manifest
//! a program that the check built      build, builder           pass_own (the folder of the check)
//! a program of a package              live::Worker::package    pass_own (the package cache)
//! `bin` of a worker with no source    build::build             pass_named
//! `interface.json` of a dependency    live::Worker::built      pass_named
//! `iii.worker.yaml` beside a program  live::Worker             pass_named, or pass_own of a package
//! `worker-clients`                    clients::files           walk, after clients::gate
//! the lock of npm                     Gate::pack_worker        as its folder, then npm_lock::in_vm
//! scripts, coverage files             vm, builder              Payload::made: a constant
//! the script of a build               builder                  Payload::build
//! a `file` mock of `cases.json`       vm                       Payload::mock
//! the `setup` of a fixture            postgres::Fixture::read  pass_setup, then Checked::sql
//! the `files` of a service            service::Fixture::read   pass_setup, then Checked::fixture
//! the token of a worker               vm                       Payload::token
//! ```
//!
//! The folder of each worker is the one of the request, which has an `iii.worker.yaml`, or
//! passed [`worker_folder`].
//!
//! No constructor takes a `String` or a `Vec<u8>`, which can be the text of a host file. One host
//! file, and not an archive, is [`Checked::payload`]. The [`Sql`] of a fixture is read before its
//! VM starts, and only [`Checked::sql`] makes one.
//!
//! Known limits: a path dependency of Rust and a local module of Go can be out of the
//! repository, because the manifest names them as code. A hard link is a file as any other.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use iii_fx_coverage::ARCHIVE_BUDGET;
use iii_fx_scan::LANGUAGES;

use super::build::{NOT_SOURCE, Plan, source_entries};
use super::builder::build_script;
use super::env::BuildEnv;
use super::includes::{Refused, git_ignores, output, project_rule, repository};
use super::mocks::FileMock;
use super::npm_lock::{self, LibraryPlaces};
use super::postgres::server::plain_sql;
use super::source::{FILES, lexical, relative};
use super::target::MANIFEST_FILE;

/// The most bytes of a file in a folder of the worker.
const FILE_BUDGET: u64 = 1 << 30;

/// The most bytes of a file of a fixture.
pub(super) const SETUP_BUDGET: u64 = 4 << 20;

/// The files of one worker, or of the library, that may go to a VM.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gate {
    /// The folder of the worker, a canonical path.
    folder: PathBuf,
    /// The root of a project with no `.git`: the workspace of the worker.
    project: Option<PathBuf>,
    /// The folders that go to the VM as they are, canonical.
    folders: BTreeSet<PathBuf>,
    passed: BTreeMap<PathBuf, Passed>,
}

/// Why a file may go to a VM.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Passed {
    /// In this folder of the worker, or in its project.
    Folder(PathBuf),
    /// [`Passed::Folder`] of the worker, also when git ignores it.
    Named,
    /// The `Cargo.toml` of a workspace above one of the folders.
    Manifest,
    /// A config of cargo or rustup, at this path.
    Config(PathBuf),
    /// Made by the check, or by compose, in this folder.
    Own(PathBuf),
    /// A file that `cases.json` names, and its most bytes.
    Setup(u64),
}

impl Gate {
    /// The gate of the worker in `folder`.
    pub fn of(folder: &Path) -> io::Result<Gate> {
        let folder = fs::canonicalize(folder)?;
        Ok(Gate {
            folders: BTreeSet::from([folder.clone()]),
            folder,
            ..Gate::default()
        })
    }

    /// The folder of the worker, a canonical path.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The workspace in `root`: all of its files go to the VM. `members`: its members, also the
    /// ones that its manifest does not list.
    pub fn workspace(&mut self, root: &Path, members: &[PathBuf]) -> Result<(), String> {
        let root = fs::canonicalize(root).map_err(|error| error.to_string())?;
        let above = self.folder.starts_with(&root) && members.contains(&self.folder);
        if above && repository(&self.folder).is_none() {
            self.project = Some(root.clone());
        }
        self.member(&root)
    }

    /// The folder `dir`, a member of the workspace: it must be of the project.
    pub fn member(&mut self, dir: &Path) -> Result<(), String> {
        let real = fs::canonicalize(dir).map_err(|error| error.to_string())?;
        match repository(&self.folder) {
            Some(repository) if !real.starts_with(repository) => return Err(OUT.into()),
            None if !real.starts_with(self.project.as_ref().unwrap_or(&self.folder)) => {
                return Err(NO_ROOT.into());
            }
            _ => {}
        }
        self.folders.insert(real);
        Ok(())
    }

    /// The folder `dir` of a dependency that a manifest names by its path, in any place.
    pub fn dependency(&mut self, dir: &Path) -> io::Result<()> {
        self.folders.insert(fs::canonicalize(dir)?);
        Ok(())
    }

    /// The file `path` of `package`, one of the folders of the gate, or the reason why not.
    pub fn pass(&mut self, package: &Path, path: &Path) -> Result<(), String> {
        self.add(path, Passed::Folder(package.to_path_buf()))
    }

    /// The file `path` that the check or the manifest of the worker names: its `interface.json`,
    /// its `iii.worker.yaml`, its `bin`. Git can ignore it.
    pub fn pass_named(&mut self, path: &Path) -> Result<(), String> {
        self.add(path, Passed::Named)
    }

    /// The `Cargo.toml` at `path` of the workspace of one of the folders.
    pub fn pass_manifest(&mut self, path: &Path) -> Result<(), String> {
        self.add(path, Passed::Manifest)
    }

    /// The config at `from`, in the folder of the worker or in one above it. `path`: the same
    /// file, with no link in its folder.
    pub fn pass_config(&mut self, from: &Path, path: &Path) -> Result<(), String> {
        self.add(path, Passed::Config(from.to_path_buf()))
    }

    /// The file `path` that the check or compose made in its folder `dir`.
    pub fn pass_own(&mut self, dir: &Path, path: &Path) -> Result<(), String> {
        let dir = fs::canonicalize(dir).map_err(|error| error.to_string())?;
        self.add(path, Passed::Own(dir))
    }

    /// The file `path` that `cases.json` names, of at most `most` bytes: a `setup`, or one of the
    /// `files`. An error of its server can quote a line of it, and the worker can read it, so the
    /// rule for a file out of the folder of the worker is also for one in it (a `.env`, a file that
    /// git ignores), and a link does not leave the folder.
    pub fn pass_setup(&mut self, path: &Path, most: u64) -> Result<(), String> {
        self.add(path, Passed::Setup(most))
    }

    fn add(&mut self, path: &Path, passed: Passed) -> Result<(), String> {
        let (real, most) = self.rule(path, &passed)?;
        let meta = fs::metadata(real).map_err(|error| error.to_string())?;
        good(&meta, most)?;
        self.passed.insert(path.to_path_buf(), passed);
        Ok(())
    }

    /// The real file at `path` and the most bytes that it can have, or the reason why it does
    /// not go to a VM.
    fn rule(&self, path: &Path, passed: &Passed) -> Result<(PathBuf, u64), String> {
        let text = |error: io::Error| error.to_string();
        let place = place(path).map_err(text)?;
        let real = fs::canonicalize(path).map_err(text)?;
        let project = |package: &Path| match self.in_folder(&real) {
            true => Ok(FILE_BUDGET),
            false => project_rule(package, path, &real, true).map_or(Ok(ARCHIVE_BUDGET), Err),
        };
        let most = match passed {
            Passed::Folder(package) => {
                let own = self.folders.contains(package)
                    && real == place
                    && inside(package, &real, &[".git"]);
                if own && of_this_host(package, &real) {
                    return Err(IGNORED.into());
                }
                if own { FILE_BUDGET } else { project(package)? }
            }
            Passed::Named if real == place && inside(&self.folder, &real, &[".git"]) => FILE_BUDGET,
            Passed::Named => project(&self.folder)?,
            Passed::Manifest => {
                let of = |dir: &PathBuf| {
                    place.parent().is_some_and(|root| dir.starts_with(root))
                        && repository(dir).is_none_or(|repository| real.starts_with(repository))
                };
                let own = real == place && self.folders.iter().any(of);
                if own {
                    ARCHIVE_BUDGET
                } else {
                    project(&self.folder)?
                }
            }
            Passed::Config(from) => {
                config_rule(&self.folder, from, &real).map_or(Ok(ARCHIVE_BUDGET), Err)?
            }
            Passed::Own(dir) if real == place && real.starts_with(dir) => u64::MAX,
            Passed::Own(_) => return Err("it is not a file that the check made".into()),
            Passed::Setup(most) => match project_rule(&self.folder, path, &real, true) {
                Some(why) => return Err(why),
                None if !real.starts_with(&self.folder) => {
                    return Err("it is not in the worker folder".into());
                }
                None => *most,
            },
        };
        Ok((real, most))
    }

    /// Whether the upload of one of the folders has `real`.
    fn in_folder(&self, real: &Path) -> bool {
        let has = |dir: &PathBuf| inside(dir, real, &NOT_SOURCE) && !of_this_host(dir, real);
        self.folders.iter().any(has)
    }

    /// The files of the folder `dir` of the gate that go to a VM: the
    /// [`super::build::source_files`], with the rule for each link. `folders`: a link to a
    /// folder, which is not entered, has the rule too. `library`: the real folder of
    /// `worker-clients`, which each VM gets apart.
    pub fn walk(
        &mut self,
        dir: &Path,
        folders: bool,
        library: Option<&Path>,
        refused: &mut Vec<Refused>,
    ) -> io::Result<Vec<PathBuf>> {
        let package = fs::canonicalize(dir)?;
        let (files, links) = source_entries(dir)?;
        let mut refuse = |file: &Path, why: String| -> io::Result<()> {
            let (real, place) = (fs::canonicalize(file)?, place(file)?);
            // A file of this host, as `result` of nix; a link to a name that no upload has.
            let inner = real != place && real.starts_with(&package);
            refused.push(Refused {
                literal: relative(dir, file),
                path: real,
                why,
                error: !inner && !git_ignores(&package, &place),
            });
            Ok(())
        };
        let mut found = Vec::new();
        for file in files {
            match self.pass(&package, &file) {
                Ok(()) => found.push(file),
                Err(_) if interpreter(&file) => {}
                Err(why) => refuse(&file, why)?,
            }
        }
        for link in links.iter().filter(|_| folders) {
            let real = fs::canonicalize(link)?;
            if self.in_folder(&real) || library.is_some_and(|library| real.starts_with(library)) {
                continue;
            }
            if let Some(why) = project_rule(&package, link, &real, true) {
                refuse(link, why)?;
            }
        }
        Ok(found)
    }

    /// Opens the file at `path`, which the gate passed. The one way of a host file to a VM.
    pub fn open(&self, path: &Path) -> io::Result<Checked> {
        let bad = |why: String| io::Error::other(format!("{}: {why}.", path.display()));
        let passed = self.passed.get(path);
        let passed = passed.ok_or_else(|| bad("the check did not pass it".into()))?;
        let (real, most) = self.rule(path, passed).map_err(bad)?;
        let file = open_real(&real)?;
        let meta = file.metadata()?;
        good(&meta, most).map_err(bad)?;
        Ok(Checked { file, meta })
    }

    /// The archive of `files`: each path that the gate passed, and its name there.
    pub fn pack(&self, files: &[(PathBuf, String)]) -> io::Result<Payload> {
        let mut archive = Archive::new();
        for (path, name) in files {
            archive.add(name, self.open(path)?)?;
        }
        archive.finish()
    }

    /// [`Gate::pack`] of the files of a worker, for its VM with the library at `places`: a lock of
    /// npm, up to [`npm_lock::MOST`] bytes, has the paths that npm makes there ([`npm_lock`]).
    pub fn pack_worker(
        &self,
        files: &[(PathBuf, String)],
        places: &LibraryPlaces,
    ) -> io::Result<Payload> {
        let mut archive = Archive::new();
        for (path, name) in files {
            let file = self.open(path)?;
            let small = file.meta.len() <= npm_lock::MOST;
            match npm_lock::folder_of(name).filter(|_| small) {
                Some(folder) => archive.add_lock(name, file, folder, places)?,
                None => archive.add(name, file)?,
            }
        }
        archive.finish()
    }
}

/// An open host file that passed the [`Gate`].
pub struct Checked {
    file: File,
    meta: fs::Metadata,
}

impl Checked {
    /// The file as one file of a VM.
    pub fn payload(self) -> io::Result<Payload> {
        let mut bytes = Vec::new();
        self.exact().read_to_end(&mut bytes)?;
        Ok(Payload(Body::Bytes(bytes)))
    }

    /// The file as the SQL of a fixture: UTF-8, with no NUL byte.
    pub fn sql(self) -> Result<Sql, String> {
        let mut bytes = Vec::new();
        let read = self.exact().read_to_end(&mut bytes);
        read.map_err(|error| error.to_string())?;
        let text = String::from_utf8(bytes).map_err(|_| "it is not UTF-8")?;
        if text.contains('\0') {
            return Err("it has a NUL byte".into());
        }
        Ok(Sql(text))
    }

    /// The file as one of the `files` of a service or of a run.
    pub fn fixture(self) -> io::Result<FixtureFile> {
        let mut bytes = Vec::new();
        self.exact().read_to_end(&mut bytes)?;
        Ok(FixtureFile(bytes))
    }

    /// Copies it to `to`, with its mode.
    pub fn copy_to(self, to: &Path) -> io::Result<()> {
        let mode = self.meta.permissions();
        io::copy(&mut self.exact(), &mut File::create(to)?)?;
        fs::set_permissions(to, mode)
    }

    fn exact(self) -> Exact {
        let left = self.meta.len();
        Exact {
            file: self.file,
            left,
        }
    }
}

/// The text of the `setup` file of a fixture. Only [`Checked::sql`] makes one with a text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sql(String);

impl Sql {
    pub fn text(&self) -> &str {
        &self.0
    }
}

/// A file of the `files` of a service or of a run. Only [`Checked::fixture`] makes one with bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FixtureFile(Vec<u8>);

impl FixtureFile {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The bytes that a file had when it was opened: an archive has the size before them.
struct Exact {
    file: File,
    left: u64,
}

impl Read for Exact {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let most = usize::try_from(self.left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = self.file.read(&mut buffer[..most])?;
        if read == 0 && most > 0 {
            return Err(io::Error::other("a file became shorter in the upload"));
        }
        self.left -= read as u64;
        Ok(read)
    }
}

/// A tar.gz for a VM: files that passed the gate, and links with their text.
pub struct Archive(tar::Builder<flate2::write::GzEncoder<Vec<u8>>>);

impl Archive {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Archive {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        Archive(tar::Builder::new(gz))
    }

    /// The file keeps its mode, as with Python's `tarfile`.
    pub fn add(&mut self, name: &str, file: Checked) -> io::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&file.meta);
        self.0.append_data(&mut header, name, file.exact())
    }

    /// A lock of npm, with its mode, in `folder` of a worker whose VM has the library at `places`.
    fn add_lock(
        &mut self,
        name: &str,
        file: Checked,
        folder: &str,
        places: &LibraryPlaces,
    ) -> io::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&file.meta);
        let mut text = Vec::new();
        file.exact().read_to_end(&mut text)?;
        let text = npm_lock::in_vm(&text, folder, places).unwrap_or(text);
        header.set_size(text.len() as u64);
        self.0.append_data(&mut header, name, text.as_slice())
    }

    pub fn link(&mut self, name: &str, target: &str) -> io::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        self.0.append_link(&mut header, name, target)
    }

    pub fn finish(self) -> io::Result<Payload> {
        let mut gz = self.0.into_inner()?;
        gz.flush()?;
        Ok(Payload(Body::Bytes(gz.finish()?)))
    }
}

/// What `Vm::write` can write.
#[derive(Clone)]
pub struct Payload(Body);

#[derive(Clone)]
pub(super) enum Body {
    Text(String),
    /// Sent as a stream: no size cap.
    Bytes(Vec<u8>),
}

/// A secret that the check makes for one run. Only [`Token::new`] makes one, from random bytes.
pub struct Token(String);

impl Token {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Token {
        Token(uuid::Uuid::new_v4().simple().to_string())
    }

    pub fn text(&self) -> &str {
        &self.0
    }
}

impl Payload {
    /// A constant of the check: a script, a file of its coverage.
    pub fn made(text: &'static str) -> Payload {
        Payload(Body::Text(text.into()))
    }

    /// The program of the check for the faults of a case: what `rustc` made in a VM of the check.
    pub fn program(bytes: Vec<u8>) -> Payload {
        Payload(Body::Bytes(bytes))
    }

    /// The file of a secret, with no line end.
    pub fn token(token: &Token) -> Payload {
        Payload(Body::Text(token.0.clone()))
    }

    /// The [`build_script`] as a stream. The engine of the check records the payload of each
    /// call, and a text there would have the env of the build.
    pub fn build(plan: &Plan, env: &BuildEnv) -> Payload {
        Payload(Body::Bytes(build_script(plan, &env.vars).into_bytes()))
    }

    /// The content that `cases.json` gives.
    pub fn mock(mock: &FileMock) -> Payload {
        Payload(Body::Text(
            String::from_utf8_lossy(&mock.content).into_owned(),
        ))
    }

    /// The `setup` of a fixture, as [`plain_sql`].
    pub fn setup(sql: &Sql) -> Payload {
        Payload(Body::Bytes(plain_sql(sql.text()).into_bytes()))
    }

    /// A file of the `files` of a service or of a run.
    pub fn fixture(file: &FixtureFile) -> Payload {
        Payload(Body::Bytes(file.0.clone()))
    }

    pub(super) fn body(self) -> Body {
        self.0
    }
}

/// The archive of `files` of `folder`.
#[cfg(test)]
pub(crate) fn packed(folder: &Path, files: &[(PathBuf, String)]) -> Vec<u8> {
    let mut gate = Gate::of(folder).expect("a gate");
    for (file, _) in files {
        gate.pass(folder, file).expect("passed");
    }
    gate.pack(files).expect("archive").bytes()
}

#[cfg(test)]
impl Payload {
    pub(crate) fn bytes(self) -> Vec<u8> {
        match self.0 {
            Body::Text(text) => text.into_bytes(),
            Body::Bytes(bytes) => bytes,
        }
    }
}

pub(super) const OUT: &str = "it is out of the repository";
pub(super) const IGNORED: &str = "git ignores it";
pub(super) const NO_ROOT: &str = "the project has no `.git`, so its root is not known";

/// `path` with no link in its folder.
fn place(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name();
    let name = name.ok_or_else(|| io::Error::other(format!("{} is no file", path.display())))?;
    Ok(fs::canonicalize(path.parent().unwrap_or(Path::new("/")))?.join(name))
}

/// Whether `real` is in `dir`, with none of `names` on its path there.
fn inside(dir: &Path, real: &Path, names: &[&str]) -> bool {
    real.strip_prefix(dir).is_ok_and(|inner| {
        !inner
            .iter()
            .any(|part| names.iter().any(|name| part == *name))
    })
}

/// Whether `file` in the folder `package` is only of this host, as `.env`: git ignores it. Not
/// the code and the manifests, which `source` has, not the output of a build in `dist`, which
/// the build of a worker with a UI reads, and not the files of [`vendored`].
fn of_this_host(package: &Path, file: &Path) -> bool {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let code = LANGUAGES.iter().any(|(suffix, _)| name.ends_with(suffix));
    let source = code || FILES.contains(&&*name) || output(package, file);
    !source && !vendored(package, file) && git_ignores(package, file)
}

/// Whether `file` is one that `go mod vendor` makes and that go reads with the `.go` files: the
/// list of the modules, and assembly with its headers.
fn vendored(package: &Path, file: &Path) -> bool {
    let inner = file.strip_prefix(package).unwrap_or(file);
    let assembly = file.extension().is_some_and(|end| end == "s" || end == "h");
    inner.ends_with("vendor/modules.txt") || assembly && inner.iter().any(|name| name == "vendor")
}

fn good(meta: &fs::Metadata, most: u64) -> Result<(), String> {
    if !meta.is_file() {
        return Err("it is not a regular file".into());
    }
    if meta.len() > most {
        return Err(format!("it is larger than {} MiB", most >> 20));
    }
    Ok(())
}

/// Why the config `from`, whose real file is `real`, is not of the worker in `folder`. The
/// project is the one of the folder of the config: a submodule reads the config of its parent.
fn config_rule(folder: &Path, from: &Path, real: &Path) -> Option<String> {
    let dir = config_dir(from);
    if from == real || dir == folder && inside(dir, real, &NOT_SOURCE) {
        return None;
    }
    if of_the_host(folder, from) {
        return Some("it is a link above the repository".into());
    }
    project_rule(dir, from, real, true)
}

/// Whether the config `from` is above the repository of the worker in `folder`, and in no other
/// one: the person who runs the check made it.
pub(crate) fn of_the_host(folder: &Path, from: &Path) -> bool {
    let dir = config_dir(from);
    repository(folder).is_some_and(|own| !dir.starts_with(own)) && repository(dir).is_none()
}

/// The folder whose crates read the config `from`.
fn config_dir(from: &Path) -> &Path {
    let dir = from.parent().unwrap_or(from);
    let above = dir.parent().filter(|_| dir.ends_with(".cargo"));
    above.unwrap_or(dir)
}

/// The real folder of the worker that the compose file in `base` runs from `dir` (`path://./w`), or
/// the reason why its files do not go to a VM. A link in the project must stay in it, as the one
/// of `worker-clients`. A folder that the compose file names out of the project must be the one of
/// a worker: it has an `iii.worker.yaml`.
pub(crate) fn worker_folder(base: &Path, dir: &Path) -> Result<PathBuf, String> {
    let text = |error: io::Error| error.to_string();
    let real = fs::canonicalize(dir).map_err(text)?;
    let (base, dir) = (&lexical(base), &lexical(dir));
    let root = repository(base).unwrap_or(base);
    let top = fs::canonicalize(root).map_err(text)?;
    let base = fs::canonicalize(base).map_err(text)?;
    // The path as the compose file gives it, with no link above the project.
    let inner = dir.strip_prefix(root).or_else(|_| dir.strip_prefix(&top));
    let at = inner.map_or_else(|_| dir.to_path_buf(), |inner| top.join(inner));
    let why = project_rule(&base, &at, &real, true).filter(|_| at != real);
    match why {
        None if real.starts_with(&top) => Ok(real),
        Some(why) if at.starts_with(&top) => Err(why),
        _ if real.join(MANIFEST_FILE).is_file() => Ok(real),
        _ => Err(format!(
            "it is out of the project of the compose file, and it has no {MANIFEST_FILE}"
        )),
    }
}

/// Whether `file` is in the `bin` folder of a Python venv: a link there goes to the Python of
/// the host, which is not for the VM. The upload leaves it out, with no ERROR.
fn interpreter(file: &Path) -> bool {
    let bin = file.parent().filter(|dir| dir.ends_with("bin"));
    let venv = bin.and_then(Path::parent);
    venv.is_some_and(|venv| venv.join("pyvenv.cfg").is_file())
}

/// The text of the manifest at `path` (`Cargo.toml`, `iii.worker.yaml`, `cases.json`): an error
/// of its parser can quote it, so a link to a file that is not of the project is not read.
pub(crate) fn read_text(path: &Path) -> io::Result<String> {
    let (place, real) = (place(path)?, fs::canonicalize(path)?);
    let package = place.parent().unwrap_or(Path::new("/"));
    if real != place
        && !inside(package, &real, &[".git"])
        && let Some(why) = project_rule(package, path, &real, true)
    {
        return Err(not_of_the_project(&why));
    }
    text_of(&real)
}

/// [`read_text`] of the config `file` for the worker in `folder`.
pub(crate) fn read_config(folder: &Path, file: &Path) -> io::Result<String> {
    let (real, why) = config_of(folder, file)?;
    match why {
        Some(why) => Err(not_of_the_project(&why)),
        None => text_of(&real),
    }
}

/// Whether the build of the worker in `folder` has the config `file`.
pub(crate) fn has_config(folder: &Path, file: &Path) -> bool {
    config_of(folder, file).is_ok_and(|(real, why)| real.is_file() && why.is_none())
}

/// The real file of the config `file`, and why it is not of the worker in `folder`. A link in
/// the path of the folder of the config is not a link of the project.
fn config_of(folder: &Path, file: &Path) -> io::Result<(PathBuf, Option<String>)> {
    let (dir, real) = (config_dir(file), fs::canonicalize(file)?);
    let name = file.strip_prefix(dir).unwrap_or(file);
    let from = fs::canonicalize(dir)?.join(name);
    let why = config_rule(&fs::canonicalize(folder)?, &from, &real);
    Ok((real, why))
}

fn not_of_the_project(why: &str) -> io::Error {
    io::Error::other(format!(
        "it is a link to a file that is not of the project: {why}"
    ))
}

fn text_of(real: &Path) -> io::Result<String> {
    let mut text = String::new();
    let file = open_real(real)?;
    good(&file.metadata()?, ARCHIVE_BUDGET).map_err(io::Error::other)?;
    file.take(ARCHIVE_BUDGET).read_to_string(&mut text)?;
    Ok(text)
}

/// Opens the folder of `path` (a canonical path) through no link, also not in its folders, and
/// gives the name of `path` in it.
#[cfg(unix)]
pub(crate) fn folder_of(
    path: &Path,
) -> Result<(std::os::fd::OwnedFd, &std::ffi::OsStr), nix::errno::Errno> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    use std::path::Component;

    // The right to list a folder is not necessary to go through it.
    #[cfg(target_os = "linux")]
    let folder = OFlag::O_PATH;
    #[cfg(not(target_os = "linux"))]
    let folder = OFlag::O_RDONLY;
    let folder = folder | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut parts = path.components();
    let Some(Component::Normal(name)) = parts.next_back() else {
        return Err(Errno::ENOTDIR);
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(Errno::ENOTDIR);
    }
    let mut at = open("/", folder, Mode::empty())?;
    for part in parts {
        at = openat(&at, part.as_os_str(), folder, Mode::empty())?;
    }
    Ok((at, name))
}

/// Opens the real file `path` (a canonical path) through no link, also not in its folders: a
/// path that became a link after the check of the upload is an error.
#[cfg(unix)]
pub(crate) fn open_real(path: &Path) -> io::Result<File> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;

    let failed = |error: Errno| match error {
        Errno::ELOOP | Errno::ENOTDIR => changed(path),
        error => io::Error::new(
            io::Error::from(error).kind(),
            format!("{}: {error}", path.display()),
        ),
    };
    let (at, name) = folder_of(path).map_err(failed)?;
    // Not blocked by a pipe.
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = File::from(openat(&at, name, flags, Mode::empty()).map_err(failed)?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(changed(path))
    }
}

/// As on Unix, but the look at the path and the open are two steps.
#[cfg(not(unix))]
pub(crate) fn open_real(path: &Path) -> io::Result<File> {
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

#[cfg(all(test, unix))]
mod tests {
    use super::super::build::{self, Arch, Built, Host, Request};
    use super::super::source::source_of;
    use super::*;
    use std::os::unix::fs::symlink;

    const HOST: Host = Host {
        guest: Arch::X86_64,
    };
    /// The worker under test, and a Go worker that the run needs.
    const LANGUAGES: [&str; 4] = ["javascript", "python", "go", GO_NEEDED];
    const GO_NEEDED: &str = "go, needed";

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
            let go = language.starts_with("go");
            Request {
                name: "w".into(),
                folder: self.at("w"),
                language: Some(if go { "go" } else { language }.into()),
                deploy: go.then(|| "binary".into()),
                bin: go.then(|| "w".into()),
                coverage: language != GO_NEEDED,
                ..Request::default()
            }
        }

        /// The names of the upload of `w`, its bytes, and the ERROR of each link of it: for
        /// JavaScript and Python the archive for the VM, for Go the copy that `go build` reads.
        async fn upload(&self, language: &str) -> (Vec<String>, String, Vec<(String, String)>) {
            let request = self.request(language);
            let (files, bytes, refused) = if language.starts_with("go") {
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
                let text = text_of(&built.gate.pack(&pairs(&built)).expect("archive").bytes());
                (relatives(&built.root, &built.files), text, built.refused)
            };
            let errors = refused.into_iter().filter(|one| one.error);
            let errors = errors.map(|one| (one.literal, one.why));
            (files, bytes, errors.collect())
        }
    }

    fn relatives(root: &Path, files: &[PathBuf]) -> Vec<String> {
        files.iter().map(|file| relative(root, file)).collect()
    }

    fn pairs(built: &Built) -> Vec<(PathBuf, String)> {
        let files = built.files.iter();
        files
            .map(|file| (file.clone(), relative(&built.root, file)))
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
    #[test]
    fn a_path_that_becomes_a_link_after_the_check_is_not_read() {
        type Change = fn(&Tree);
        let changes: [(&str, Change, &str); 5] = [
            (
                "the file",
                |tree| {
                    fs::remove_file(tree.at("w/src/a.txt")).expect("remove");
                    tree.link("w/src/a.txt", "../../../outside/a.txt");
                },
                OUT,
            ),
            (
                "its folder",
                |tree| {
                    fs::rename(tree.at("w/src"), tree.at("old")).expect("rename");
                    tree.link("w/src", "../../outside");
                },
                OUT,
            ),
            (
                "the target of the link",
                |tree| {
                    fs::remove_file(tree.at("shared/b.md")).expect("remove");
                    tree.link("shared/b.md", "../../outside/secret.txt");
                },
                OUT,
            ),
            (
                "a pipe",
                |tree| {
                    fs::remove_file(tree.at("w/src/a.txt")).expect("remove");
                    let mode = nix::sys::stat::Mode::S_IRWXU;
                    nix::unistd::mkfifo(&tree.at("w/src/a.txt"), mode).expect("mkfifo");
                },
                "its path has a link now, or it is no file",
            ),
            (
                "the link",
                |tree| {
                    fs::remove_file(tree.at("w/b.md")).expect("remove");
                    tree.link("w/b.md", "../../outside/secret.txt");
                },
                OUT,
            ),
        ];
        for (what, change, why) in changes {
            let tree = Tree::new();
            tree.link("w/b.md", "../shared/b.md");
            let mut gate = Gate::of(&tree.at("w")).expect("a gate");
            let files = gate.walk(&tree.at("w"), true, None, &mut Vec::new());
            let files = files.expect("files").into_iter();
            let files: Vec<_> = files.map(|file| (file, "x".to_string())).collect();
            gate.pack(&files).expect("before the change");
            change(&tree);
            let error = gate.pack(&files).err().expect(what).to_string();
            assert!(error.ends_with(&format!(": {why}.")), "{what}: {error}");
        }
    }

    /// Between the rule and the open: the open follows no link in any part of the path.
    #[test]
    fn the_open_follows_no_link() {
        let tree = Tree::new();
        let file = tree.at("w/src/a.txt");
        open_real(&file).expect("a file");
        fs::rename(tree.at("w/src"), tree.at("old")).expect("rename");
        tree.link("w/src", "../../outside");
        let error = open_real(&file).expect_err("a folder").to_string();
        assert!(error.contains("has a link now"), "{error}");
        fs::remove_file(tree.at("w/src")).expect("remove");
        tree.link("w/src/a.txt", "../../../outside/a.txt");
        let error = open_real(&file).expect_err("a file").to_string();
        assert!(error.contains("has a link now"), "{error}");
    }

    #[test]
    fn the_gate_opens_only_what_it_passed() {
        let tree = Tree::new();
        let folder = tree.at("w");
        let mut gate = Gate::of(&folder).expect("a gate");
        for name in ["w/src/a.txt", "../outside/a.txt"] {
            let error = gate.open(&tree.at(name)).err().expect(name).to_string();
            assert!(error.ends_with(": the check did not pass it."), "{error}");
        }
        tree.write("w/.git/config", "");
        tree.write("w/sub/.git", "");
        for (name, why) in [
            ("../outside/a.txt", OUT),
            (
                "w/.git/config",
                "`.git` is a name that the upload leaves out",
            ),
            ("w/sub/.git", "`.git` is a name that the upload leaves out"),
            ("w/src", "it is not a regular file"),
        ] {
            let refused = gate.pass(&folder, &tree.at(name));
            assert_eq!(refused, Err(why.to_string()), "{name}");
            assert!(gate.open(&tree.at(name)).is_err(), "{name}");
        }
        // The program of a build: in the folder of the check, and no link.
        tree.link("check/bin", "../../outside/a.txt");
        tree.write("check/good", "OWN");
        let check = tree.at("check");
        gate.pass_own(&check, &tree.at("check/good")).expect("own");
        for name in ["check/bin", "w/src/a.txt"] {
            assert!(gate.pass_own(&check, &tree.at(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn a_large_file_is_not_in_the_upload() {
        let tree = Tree::new();
        let large = |name: &str, size: u64| {
            let file = File::create(tree.at(name)).expect("create");
            file.set_len(size).expect("a sparse file");
        };
        large("shared/large.bin", ARCHIVE_BUDGET + 1);
        large("shared/good.bin", ARCHIVE_BUDGET);
        large("w/data.bin", ARCHIVE_BUDGET + 1);
        large("w/huge.bin", FILE_BUDGET + 1);
        tree.link("w/large.bin", "../shared/large.bin");
        tree.link("w/good.bin", "../shared/good.bin");
        let mut gate = Gate::of(&tree.at("w")).expect("a gate");
        let mut refused = Vec::new();
        let files = gate.walk(&tree.at("w"), true, None, &mut refused);
        let files = relatives(&tree.at("w"), &files.expect("files"));
        let expected = ["data.bin", "go.mod", "good.bin", "main.go", "src/a.txt"];
        assert_eq!(files, expected);
        let refused = refused
            .iter()
            .map(|one| (&*one.literal, &*one.why, one.error));
        assert_eq!(
            refused.collect::<Vec<_>>(),
            [
                ("huge.bin", "it is larger than 1024 MiB", true),
                ("large.bin", "it is larger than 64 MiB", true),
            ]
        );
    }

    /// A secret or data of this host stays here, also through a link; the code, the manifests
    /// and the output of a build go to the VM.
    #[tokio::test]
    async fn a_file_that_git_ignores_is_left_out_with_no_error() {
        for language in LANGUAGES {
            let tree = Tree::new();
            tree.write(".gitignore", "result\n.env\n*.db\ndist/\ngen.*\nw/w\n");
            tree.write("w/.env", "TOP-SECRET");
            tree.write("w/data/local.db", "TOP-SECRET");
            tree.write("w/dist/index.html", "BUILT");
            tree.write("w/gen.js", "GENERATED");
            tree.write("w/w", "PROGRAM");
            tree.write("w/interface.json", "INTERFACE");
            tree.write("w/kept.env", "KEPT");
            tree.link("w/env.txt", ".env");
            let (files, bytes, errors) = tree.upload(language).await;
            assert!(!bytes.contains("TOP-SECRET"), "{language}: {files:?}");
            assert_eq!(errors, [], "{language}");
            for text in ["BUILT", "GENERATED", "KEPT"] {
                assert!(bytes.contains(text), "{language}: {text}");
            }
            assert!(!bytes.contains("PROGRAM"), "{language}");
        }
        // A list of the files that git takes.
        for language in LANGUAGES {
            let tree = Tree::new();
            tree.write(".gitignore", "*\n!*.js\n!*/\n");
            tree.write("w/.env", "TOP-SECRET");
            tree.write("w/private/key.txt", "TOP-SECRET");
            tree.write("w/kept.js", "KEPT");
            let (files, bytes, errors) = tree.upload(language).await;
            assert!(!bytes.contains("TOP-SECRET"), "{language}: {files:?}");
            assert!(bytes.contains("KEPT"), "{language}: {files:?}");
            assert_eq!(errors, [], "{language}");
        }
        // The `bin` of the manifest, and the interface: the check names them.
        let tree = Tree::new();
        tree.write(".gitignore", "w/w\ninterface.json\n");
        let mut gate = Gate::of(&tree.at("w")).expect("a gate");
        for name in ["w/w", "w/interface.json"] {
            tree.write(name, "OWN");
            gate.pass_named(&tree.at(name)).expect(name);
            gate.open(&tree.at(name)).expect(name);
        }
        tree.link("w/out", "../../outside/a.txt");
        assert_eq!(gate.pass_named(&tree.at("w/out")), Err(OUT.to_string()));
    }

    /// The folders above the worker say nothing of its files; a folder in it does.
    #[tokio::test]
    async fn an_ignored_folder_counts_in_the_worker_and_not_above_it() {
        for language in LANGUAGES {
            let tree = Tree::new();
            tree.write(".gitignore", "/w/\n");
            tree.write("w/.gitignore", "private/\n");
            tree.write("w/notes.txt", "KEPT");
            tree.write("w/private/deep/notes.txt", "TOP-SECRET");
            // A repository in the worker has its own rules.
            tree.write("w/inner/.git/HEAD", "");
            tree.write("w/inner/.git/info/exclude", "local.txt\n");
            tree.write("w/inner/local.txt", "TOP-SECRET");
            tree.write("w/inner/notes.txt", "INNER");
            let (files, bytes, errors) = tree.upload(language).await;
            assert!(!bytes.contains("TOP-SECRET"), "{language}: {files:?}");
            assert!(bytes.contains("KEPT"), "{language}: {files:?}");
            assert!(bytes.contains("INNER"), "{language}: {files:?}");
            assert_eq!(errors, [], "{language}");
        }
    }

    #[test]
    fn a_file_of_a_vm_is_a_checked_one_or_a_token_of_the_check() {
        let tree = Tree::new();
        tree.write("w/setup.sql", "SQL");
        tree.link("w/out.sql", "../../outside/secret.txt");
        let mut gate = Gate::of(&tree.at("w")).expect("a gate");
        let sql = tree.at("w/setup.sql");
        assert!(gate.open(&sql).is_err(), "not passed yet");
        gate.pass(&tree.at("w"), &sql).expect("passed");
        let file = gate.open(&sql).expect("open");
        assert_eq!(file.payload().expect("payload").bytes(), b"SQL");
        gate.pass(&tree.at("w"), &tree.at("w/out.sql"))
            .expect_err("out");
        assert!(gate.open(&tree.at("w/out.sql")).is_err());

        let (token, other) = (Token::new(), Token::new());
        assert_eq!(Payload::token(&token).bytes(), token.text().as_bytes());
        assert_eq!(token.text().len(), 32);
        assert_ne!(token.text(), other.text());
    }

    /// A link that git ignores is of this host (`.env`, a hook file of nix): no ERROR.
    #[tokio::test]
    async fn a_link_that_git_ignores_is_left_out_with_no_error() {
        for language in LANGUAGES {
            let tree = Tree::new();
            tree.write(".gitignore", "private/\n.env\n.pre-commit-config.yaml\n");
            tree.link("w/.env", "../../outside/secret.txt");
            tree.link("w/.pre-commit-config.yaml", "../../outside/a.txt");
            let request = tree.request(language);
            let refused = if language.starts_with("go") {
                build::go_copy(HOST, &request, &tree.at("check")).await.1
            } else {
                let built = build::build(HOST, &request, &tree.at("check")).await;
                built.expect("a build").refused
            };
            let refused = refused
                .iter()
                .map(|one| (&*one.literal, &*one.why, one.error));
            assert_eq!(
                refused.collect::<Vec<_>>(),
                [
                    (".env", OUT, false),
                    (".pre-commit-config.yaml", OUT, false)
                ],
                "{language}"
            );
            let (_, bytes, _) = tree.upload(language).await;
            assert!(!bytes.contains("TOP-SECRET"), "{language}");
        }
    }
}
