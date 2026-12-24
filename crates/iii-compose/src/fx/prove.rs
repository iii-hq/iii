// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.
//! `fx::prove`: the build that ties a proof to the program of a worker (iii fx, the grade
//! `proven`).
//!
//! ```text
//!  src/decide.rs ──▶ the same without async ──▶ Charon, Aeneas ──▶ proofs/StateDecide/*.lean
//!  proofs/*.lean (the entry, the theorems) ─┬─ Lean ──▶ the handler, and what it uses
//!  the Lean library of this iii            ─┘               │            │
//!  proofs/proven.gz, which the worker sends to the engine ◀─┘            │
//!        │                                                                ▼
//!        └──▶ cargo ──▶ the worker's binary ──▶ <state>/fx-programs/<binary>.json
//! ```
//!
//! The proof is not believed here: the engine checks it. What only this build can say is that
//! the binary and the Lean were made from the same source. So the record is in the folder of
//! Compose, where no sealed worker can write, by the digest of the binary. A sealed start that
//! runs exactly that binary gets the [`programs`] of the record, and no other start does.
//!
//! A `path://` worker that builds in the sandbox has its binary in an image. Then the record is
//! by the digest of the image, and names the source: the identity that Compose takes of the
//! folder before and after the build ([`image_built`]), and of each sealed start.
//!
//! What stays trusted: the change to Rust with no `async` ([`without_async`]), Charon and
//! Aeneas, the entry file of the worker, and the Rust compiler. The build runs code of the worker
//! (a build script, a macro), like any build of it.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use flate2::{Compression, GzBuilder};
use iii_fx_proof::Export;
use iii_sandbox_contract::ContentDigest;
use iii_sdk::RegisterFunction;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use syn::visit_mut::{self, VisitMut};

use super::error::FxError;
use super::seal::package::path_identity;
use super::{place_of, target};
use crate::daemon::Daemon;

pub const FUNCTION_ID: &str = "fx::prove";
const DESCRIPTION: &str = "Prove what a worker says of its functions: translate its Rust to Lean, \
    build its proofs, and record which programs belong to this source.";
/// In the worker's folder.
const FOLDER: &str = "proofs";
/// In [`FOLDER`]: [`Settings`].
const SETTINGS: &str = "iii.json";
/// In [`FOLDER`]: what the worker sends to the engine.
const PROVEN: &str = "proven.gz";
/// In [`FOLDER`]: where the project of Lean finds what it needs. Not for git.
const DEPENDENCIES: &str = ".deps";
const RECORDS: &str = "fx-programs";
const FORMAT: &str = "iii.fx.programs/1";
/// The folder of a release of Aeneas, with `aeneas`, `charon` and its library for Lean.
const AENEAS_ENV: &str = "III_FX_AENEAS";
/// The folder of a Lean toolchain. Without it, `lake` on the `PATH`.
const LEAN_ENV: &str = "III_FX_LEAN";

/// A file of `proofs/lean` with its text.
macro_rules! library {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../../../proofs/lean/", $name)),
        )
    };
}

/// The Lean library of this iii: the one that the engine knows by its fingerprint.
const LIBRARY: [(&str, &str); 11] = [
    library!("lean-toolchain"),
    library!("lakefile.toml"),
    library!("Iii.lean"),
    library!("Iii/Name.lean"),
    library!("Iii/Function.lean"),
    library!("Iii/Store.lean"),
    library!("Iii/Effects.lean"),
    library!("Iii/System.lean"),
    library!("Iii/Laws.lean"),
    library!("Iii/Proven.lean"),
    library!("Iii/Kept.lean"),
];

static PROVING: Mutex<()> = Mutex::new(());

/// `proofs/iii.json` of a worker.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The Rust that is translated.
    rust: Vec<Translated>,
    /// The Lean library with the theorems.
    library: String,
    /// The theorems `Iii.Proven handler effects laws`, and `Iii.Stands handler keeper` for a store
    /// that is proven too.
    theorems: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Translated {
    /// One file of plain Rust, from the worker's folder. Its modules are in the folder beside it
    /// that has its name, as in `src/decide.rs` and `src/decide/`.
    file: PathBuf,
    /// Its name in Lean: `StateDecide` is the folder `proofs/StateDecide`, and the namespace
    /// `state_decide`.
    module: String,
}

/// What was made from one source: read by a sealed start.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: String,
    /// The digest of a binary, of an image, or the identity of a source that was proved.
    of: ContentDigest,
    /// Of an image: the identity of the source that it was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<ContentDigest>,
    programs: BTreeMap<String, ContentDigest>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProveRequest {
    /// The folder of the worker.
    pub path: String,
    /// The name of its binary, when the build makes more than one. The build is of `fx::prove`
    /// itself, `cargo build --release --locked` for this machine: it takes no binary from a
    /// caller, who could name one that has nothing to do with the proof.
    #[serde(default)]
    pub bin: Option<String>,
    /// The compose file. Without it: the one of the daemon.
    #[serde(default)]
    pub file: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProveResult {
    /// The file that the worker sends to the engine.
    pub proof: String,
    /// Its digest: what a registration names.
    pub digest: ContentDigest,
    /// The binary that the programs belong to.
    pub binary: String,
    /// What is claimed of each function. The engine checks it when the worker registers.
    pub functions: BTreeMap<String, Claimed>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Claimed {
    pub program: ContentDigest,
    pub effects: Vec<String>,
    pub laws: Vec<Value>,
    /// The entities whose store is proven too, and the program of each.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub stores: BTreeMap<String, ContentDigest>,
}

/// What a sealed run executes, as Compose knows it.
#[derive(Debug, Clone, Copy)]
pub enum Ran<'a> {
    Binary(&'a ContentDigest),
    /// The image of a build in the sandbox, and the identity of the folder at the start.
    Image {
        build_id: &'a str,
        source: &'a ContentDigest,
    },
}

#[cfg(test)]
type Known = Box<dyn Fn(Ran<'_>) -> BTreeMap<String, ContentDigest> + Send>;
#[cfg(test)]
tokio::task_local! {
    /// The records of one test.
    pub(crate) static KNOWN: Known;
}

/// The programs of what a sealed run executes, for its vouch: none for what no proof on this
/// machine knows. An error of the record is no error of the start.
pub fn programs(ran: Ran<'_>) -> BTreeMap<String, ContentDigest> {
    #[cfg(test)]
    if let Ok(programs) = KNOWN.try_with(|known| known(ran)) {
        return programs;
    }
    crate::state::StateStore::root()
        .map(|state| programs_in(&state, ran))
        .unwrap_or_default()
}

fn programs_in(state: &Path, ran: Ran<'_>) -> BTreeMap<String, ContentDigest> {
    let found = match ran {
        Ran::Binary(binary) => read_record(state, binary).filter(|record| record.source.is_none()),
        Ran::Image { build_id, source } => ContentDigest::try_from(build_id.to_owned())
            .ok()
            .and_then(|image| read_record(state, &image))
            .filter(|record| record.source.as_ref() == Some(source)),
    };
    found.map(|record| record.programs).unwrap_or_default()
}

fn read_record(state: &Path, of: &ContentDigest) -> Option<Record> {
    let record: Record = serde_json::from_slice(&fs::read(record_path(state, of)?).ok()?).ok()?;
    (record.format == FORMAT && record.of == *of).then_some(record)
}

/// The identity of a worker's folder that was proved as it is now: `None` for any other. Taken
/// before a build in the sandbox, for [`image_built`].
pub fn proved_source(folder: &Path) -> Option<ContentDigest> {
    if !wanted(folder) {
        return None;
    }
    let state = crate::state::StateStore::root().ok()?;
    let source = path_identity(folder).ok()?;
    read_record(&state, &source).map(|_| source)
}

/// Says that the image `build_id` was built from `source`, when the folder is still that.
pub fn image_built(folder: &Path, source: &ContentDigest, build_id: &str) -> Result<(), FxError> {
    let state = crate::state::StateStore::root().map_err(|error| failed(error.to_string()))?;
    image_built_in(&state, folder, source, build_id)
}

fn image_built_in(
    state: &Path,
    folder: &Path,
    source: &ContentDigest,
    build_id: &str,
) -> Result<(), FxError> {
    if path_identity(folder).map_err(failed)? != *source {
        return Err(failed("its source changed while it was built"));
    }
    let proved = read_record(state, source).ok_or_else(|| failed("its source was not proved"))?;
    let image = ContentDigest::try_from(build_id.to_owned()).map_err(failed)?;
    record(state, image, Some(source.clone()), proved.programs)
}

/// Says which programs a binary, an image or a source has.
fn record(
    state: &Path,
    of: ContentDigest,
    source: Option<ContentDigest>,
    programs: BTreeMap<String, ContentDigest>,
) -> Result<(), FxError> {
    let path = record_path(state, &of).ok_or_else(|| failed("the binary has no digest"))?;
    let record = Record {
        format: FORMAT.to_owned(),
        of,
        source,
        programs,
    };
    let parent = path.parent().unwrap_or(state);
    fs::create_dir_all(parent).map_err(cannot("make", parent))?;
    fs::write(
        &path,
        serde_json::to_vec_pretty(&record).unwrap_or_default(),
    )
    .map_err(cannot("write", &path))
}

fn record_path(state: &Path, of: &ContentDigest) -> Option<PathBuf> {
    let name = of.as_str().strip_prefix("sha256:")?;
    Some(state.join(RECORDS).join(format!("{name}.json")))
}

fn failed(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

fn cannot(what: &str, path: &Path) -> impl FnOnce(std::io::Error) -> FxError {
    let text = format!("cannot {what} {}", path.display());
    move |error| failed(format!("{text}: {error}"))
}

/// Whether the worker in `folder` has something to prove.
pub fn wanted(folder: &Path) -> bool {
    folder.join(FOLDER).join(SETTINGS).is_file()
}

/// Proves the worker in `folder`, and builds its binary. `state` is the state folder of
/// Compose, and `bin` the name of the binary when the build makes more than one.
fn prove(folder: &Path, state: &Path, bin: Option<&str>) -> Result<ProveResult, FxError> {
    let proved = Proved::new(folder, state)?;
    // The binary holds the proof, so it is built after it.
    let binary = cargo_build(folder, bin)?;
    let bytes = fs::read(&binary).map_err(cannot("read", &binary))?;
    proved.belongs_to(&bytes, state)?;
    Ok(ProveResult {
        proof: proved.proof.display().to_string(),
        digest: proved.digest,
        binary: binary.display().to_string(),
        functions: proved.functions,
    })
}

/// The proof of a source, before any binary of it.
pub struct Proved {
    folder: PathBuf,
    proof: PathBuf,
    digest: ContentDigest,
    functions: BTreeMap<String, Claimed>,
    /// What was translated.
    read: Vec<(PathBuf, Vec<u8>)>,
}

impl Proved {
    /// Translates and proves, and writes the proof where the worker's program takes it from.
    pub fn new(folder: &Path, state: &Path) -> Result<Self, FxError> {
        let _one = PROVING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let proofs = folder.join(FOLDER);
        let settings = fs::read(proofs.join(SETTINGS)).map_err(|error| {
            failed(format!(
                "{} has no {FOLDER}/{SETTINGS} that reads: {error}",
                folder.display()
            ))
        })?;
        let settings: Settings = serde_json::from_slice(&settings)
            .map_err(|error| failed(format!("{FOLDER}/{SETTINGS}: {error}")))?;
        let tools = Tools::find()?;
        tools.link(&proofs, state)?;
        let mut read = Vec::new();
        for each in &settings.rust {
            read.extend(tools.translate(folder, &proofs, each)?);
        }
        let mut lake = tools.lake(&proofs);
        run(
            lake.args(["build", settings.library.as_str()]),
            "the proofs do not build",
        )?;
        let mut lake = tools.lake(&proofs);
        lake.args(["env", "leanexport", settings.library.as_str(), "--"]);
        let export = run(lake.args(&settings.theorems), "the proofs do not export")?;
        let functions = claimed(&export)?;
        let packed =
            pack(&export).map_err(|error| failed(format!("cannot pack the proof: {error}")))?;
        let proof = proofs.join(PROVEN);
        fs::write(&proof, &packed).map_err(cannot("write", &proof))?;
        let proved = Self {
            folder: folder.to_owned(),
            proof,
            digest: ContentDigest::of(&packed),
            functions,
            read,
        };
        // For a build in the sandbox: the source as it is with the proof in it.
        let source = path_identity(folder).map_err(failed)?;
        proved.unchanged()?;
        record(state, source, None, proved.programs())?;
        Ok(proved)
    }

    /// Says that `binary` was built from the source that was translated, which must still be
    /// there as it was.
    pub fn belongs_to(&self, binary: &[u8], state: &Path) -> Result<(), FxError> {
        self.unchanged()?;
        record(state, ContentDigest::of(binary), None, self.programs())
    }

    fn unchanged(&self) -> Result<(), FxError> {
        for (file, text) in &self.read {
            let path = self.folder.join(file);
            if fs::read(&path).map_err(cannot("read", &path))? != *text {
                let file = file.display();
                return Err(failed(format!(
                    "{file} changed while it was proved: prove it again"
                )));
            }
        }
        Ok(())
    }

    fn programs(&self) -> BTreeMap<String, ContentDigest> {
        let stores = self.functions.values().flat_map(|claimed| &claimed.stores);
        let functions = self.functions.iter();
        let functions = functions.map(|(function, claimed)| (function, &claimed.program));
        (functions.chain(stores))
            .map(|(name, program)| (name.clone(), program.clone()))
            .collect()
    }

    /// The functions that it is about.
    pub fn functions(&self) -> impl Iterator<Item = &str> {
        self.functions.keys().map(String::as_str)
    }
}

/// What a proof claims of each function, as the engine will read it.
fn claimed(export: &[u8]) -> Result<BTreeMap<String, Claimed>, FxError> {
    let claims = Export::read(export).and_then(|export| export.claims());
    let claims =
        claims.map_err(|error| failed(format!("the engine would not take it: {error}")))?;
    let mut functions = BTreeMap::new();
    let mut keepers = BTreeMap::new();
    for claim in claims {
        let program = ContentDigest::try_from(claim.program).map_err(failed)?;
        let mut stores = BTreeMap::new();
        for (entity, program) in claim.stores {
            let program = ContentDigest::try_from(program).map_err(failed)?;
            let known = keepers
                .entry(entity.clone())
                .or_insert_with(|| program.clone());
            if *known != program {
                return Err(failed(format!(
                    "two stores are proven for {entity}: keep one"
                )));
            }
            stores.insert(entity, program);
        }
        let effects = claim.effects.iter().map(|(access, name)| {
            let access = serde_json::to_value(access).unwrap_or_default();
            format!("{} {name}", access.as_str().unwrap_or("?"))
        });
        let claimed = Claimed {
            program,
            effects: effects.collect(),
            laws: claim.laws.iter().map(|law| json!(law)).collect(),
            stores,
        };
        if functions.insert(claim.function.clone(), claimed).is_some() {
            let function = claim.function;
            return Err(failed(format!(
                "two theorems are about {function}: keep one"
            )));
        }
    }
    Ok(functions)
}

/// Builds the worker for this machine, and gives its binary.
fn cargo_build(folder: &Path, bin: Option<&str>) -> Result<PathBuf, FxError> {
    let mut cargo = Command::new("cargo");
    cargo.args(["build", "--release", "--locked", "--message-format=json"]);
    // One word, so no name is read as an option.
    cargo.args(bin.map(|bin| format!("--bin={bin}")));
    let said = run(cargo.current_dir(folder), "the worker does not build")?;
    let said = String::from_utf8_lossy(&said);
    let messages = said
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let mut binaries =
        messages.filter_map(|message| Some(PathBuf::from(message.get("executable")?.as_str()?)));
    match (binaries.next(), binaries.next()) {
        (Some(binary), None) => Ok(binary),
        (None, _) => Err(failed("the build made no binary")),
        _ => Err(failed(
            "the build made more than one binary: say which with `bin`",
        )),
    }
}

/// With no time and no name in it: the same proof gives the same file.
fn pack(export: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut packed = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    packed.write_all(export)?;
    packed.finish()
}

/// Runs a step, and gives what it wrote. An error has the end of what it said.
fn run(command: &mut Command, what: &str) -> Result<Vec<u8>, FxError> {
    let program = command.get_program().to_string_lossy().into_owned();
    let ran = command
        .output()
        .map_err(|error| failed(format!("cannot run {program}: {error}")))?;
    if ran.status.success() {
        return Ok(ran.stdout);
    }
    let said = [ran.stdout, ran.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    let wrong: Vec<&str> = said.lines().collect();
    let first = wrong
        .iter()
        .position(|line| line.contains("error"))
        .unwrap_or(0);
    let shown = wrong[first..].iter().take(40).copied().collect::<Vec<_>>();
    Err(failed(format!("{what}:\n{}", shown.join("\n"))))
}

struct Tools {
    aeneas: PathBuf,
    /// The nightly that Charon was built with.
    rust: String,
    lean: Option<PathBuf>,
}

impl Tools {
    fn find() -> Result<Self, FxError> {
        let set = |name| std::env::var_os(name).map(PathBuf::from);
        let aeneas = set(AENEAS_ENV).ok_or_else(|| {
            failed(format!(
                "set {AENEAS_ENV} to the folder of an Aeneas release"
            ))
        })?;
        let toolchain = aeneas.join("rust-toolchain");
        let text = fs::read_to_string(&toolchain).map_err(cannot("read", &toolchain))?;
        let text: toml::Table = text
            .parse()
            .map_err(|error| failed(format!("{}: {error}", toolchain.display())))?;
        let rust = (text.get("toolchain"))
            .and_then(|table| table.get("channel")?.as_str())
            .ok_or_else(|| failed(format!("{} has no channel", toolchain.display())))?
            .to_owned();
        Ok(Self {
            aeneas,
            rust,
            lean: set(LEAN_ENV),
        })
    }

    /// Puts the library of this iii and the one of Aeneas where the worker's project looks.
    fn link(&self, proofs: &Path, state: &Path) -> Result<(), FxError> {
        let library = state.join("fx-lean").join(env!("CARGO_PKG_VERSION"));
        for (name, text) in LIBRARY {
            let path = library.join(name);
            // Lean builds again what has a new time, so a file that is right stays.
            if fs::read(&path).is_ok_and(|there| there == text.as_bytes()) {
                continue;
            }
            let parent = path.parent().unwrap_or(&library);
            fs::create_dir_all(parent).map_err(cannot("make", parent))?;
            fs::write(&path, text).map_err(cannot("write", &path))?;
        }
        let dependencies = proofs.join(DEPENDENCIES);
        fs::create_dir_all(&dependencies).map_err(cannot("make", &dependencies))?;
        let aeneas = self.aeneas.join("backends/lean");
        for (name, of) in [
            ("iii", library),
            ("packages", aeneas.join(".lake/packages")),
            ("aeneas", aeneas),
        ] {
            let link = dependencies.join(name);
            if fs::read_link(&link).is_ok_and(|to| to == of) {
                continue;
            }
            let _ = fs::remove_file(&link);
            symlink(&of, &link).map_err(cannot("make", &link))?;
        }
        Ok(())
    }

    fn lake(&self, proofs: &Path) -> Command {
        let mut lake = Command::new("lake");
        if let Some(lean) = &self.lean {
            let bin = lean.join("bin");
            lake = Command::new(bin.join("lake"));
            let path = std::env::var_os("PATH").unwrap_or_default();
            let folders = std::iter::once(bin).chain(std::env::split_paths(&path));
            lake.env("PATH", std::env::join_paths(folders).unwrap_or(path));
        }
        lake.current_dir(proofs);
        lake
    }

    /// Writes the Lean of one Rust file and its modules. Gives the text of each file that it read.
    fn translate(
        &self,
        folder: &Path,
        proofs: &Path,
        of: &Translated,
    ) -> Result<Vec<(PathBuf, Vec<u8>)>, FxError> {
        let shown = of.file.display();
        let mut read = Vec::new();
        // The file, and where its copy goes.
        let mut files = vec![(of.file.clone(), PathBuf::from("lib.rs"))];
        files.extend(modules(folder, &of.file)?);
        let names = files[1..]
            .iter()
            .filter_map(|(_, copy)| copy.file_stem()?.to_str());
        let names: Vec<_> = names.map(str::to_owned).collect();

        let temporary = tempfile::tempdir()
            .map_err(|error| failed(format!("cannot make a temporary folder: {error}")))?;
        let (twin, name) = (temporary.path(), snake(&of.module));
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\n\
             path = \"lib.rs\"\n[workspace]\n"
        );
        fs::write(twin.join("Cargo.toml"), manifest).map_err(cannot("write", twin))?;
        for (file, copy) in files {
            let path = folder.join(&file);
            let bytes = fs::read(&path).map_err(cannot("read", &path))?;
            let shown = file.display();
            let text =
                std::str::from_utf8(&bytes).map_err(|_| failed(format!("{shown} is not UTF-8")))?;
            let code = without_async(text, &names)
                .map_err(|reason| failed(format!("{shown}: {reason}")))?;
            fs::write(twin.join(copy), code).map_err(cannot("write", twin))?;
            read.push((file, bytes));
        }

        let toolchain = format!("+{}", self.rust);
        let sysroot = run(
            Command::new("rustc").args([toolchain.as_str(), "--print", "sysroot"]),
            "Charon needs its Rust toolchain",
        )?;
        let libraries = Path::new(String::from_utf8_lossy(&sysroot).trim()).join("lib");
        run(
            Command::new(self.aeneas.join("charon"))
                .args(["cargo", "--preset=aeneas"])
                .current_dir(twin)
                .env("RUSTUP_TOOLCHAIN", &self.rust)
                .env("CARGO_TARGET_DIR", twin.join("target"))
                .env("LD_LIBRARY_PATH", &libraries)
                .env("DYLD_LIBRARY_PATH", &libraries),
            &format!("{shown} does not translate"),
        )?;
        let out = proofs.join(&of.module);
        let _ = fs::remove_dir_all(&out);
        run(
            Command::new(self.aeneas.join("aeneas"))
                .args([
                    "-backend",
                    "lean",
                    "-split-files",
                    "-subdir",
                    of.module.as_str(),
                ])
                .arg("-dest")
                .arg(proofs)
                .arg(twin.join(format!("{name}.llbc"))),
            &format!("{shown} does not translate"),
        )?;
        let assumed = out.join("FunsExternal_Template.lean");
        if let Ok(text) = fs::read_to_string(&assumed) {
            let names = text.lines().filter_map(|line| line.strip_prefix("axiom "));
            let names = names.collect::<Vec<_>>().join(", ");
            let _ = fs::remove_file(&assumed);
            return Err(failed(format!(
                "{shown} calls {names}, and the translation has no code for that: write it out"
            )));
        }
        Ok(read)
    }
}

/// The files in the folder beside `file` that has its name, each with the name that it has there.
/// A module in a module is refused by the compiler of the copy, which does not find it.
fn modules(folder: &Path, file: &Path) -> Result<Vec<(PathBuf, PathBuf)>, FxError> {
    let beside = file.with_extension("");
    let path = folder.join(&beside);
    if !path.is_dir() {
        return Ok(Vec::new());
    }
    let mut modules = Vec::new();
    for entry in fs::read_dir(&path).map_err(cannot("read", &path))? {
        let name = PathBuf::from(entry.map_err(cannot("read", &path))?.file_name());
        if name.extension().is_some_and(|extension| extension == "rs") {
            modules.push((beside.join(&name), name));
        }
    }
    modules.sort();
    Ok(modules)
}

#[cfg(unix)]
fn symlink(of: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(of, link)
}

#[cfg(windows)]
fn symlink(of: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(of, link)
}

/// `StateDecide` as `state_decide`.
fn snake(name: &str) -> String {
    let mut snake = String::new();
    for (at, letter) in name.chars().enumerate() {
        if letter.is_uppercase() && at > 0 {
            snake.push('_');
        }
        snake.extend(letter.to_lowercase());
    }
    snake
}

/// The same Rust with no `async`: where it awaits what it needs, it calls it. It asks for the
/// same things in the same order. Derives, comments and settings of lints go too: if the code
/// needs a derive, the copy does not compile. Anything that this does not know is refused.
fn without_async(text: &str, modules: &[String]) -> Result<String, String> {
    struct Change<'a> {
        refused: Option<String>,
        modules: &'a [String],
    }
    impl Change<'_> {
        fn refuse(&mut self, what: impl Into<String>) {
            self.refused.get_or_insert(what.into());
        }
    }
    impl VisitMut for Change<'_> {
        fn visit_attributes_mut(&mut self, attributes: &mut Vec<syn::Attribute>) {
            for attribute in &*attributes {
                let path = attribute.path();
                let known = ["doc", "derive", "allow", "expect", "must_use", "inline"];
                if !known.iter().any(|known| path.is_ident(known)) {
                    let name = path
                        .segments
                        .last()
                        .map(|segment| segment.ident.to_string());
                    self.refuse(format!("the attribute {}", name.unwrap_or_default()));
                }
            }
            attributes.clear();
        }
        fn visit_signature_mut(&mut self, signature: &mut syn::Signature) {
            signature.asyncness = None;
            if signature.unsafety.is_some() || signature.abi.is_some() {
                self.refuse("unsafe or extern code");
            }
            visit_mut::visit_signature_mut(self, signature);
        }
        fn visit_expr_mut(&mut self, expr: &mut syn::Expr) {
            while let syn::Expr::Await(awaited) = expr {
                *expr = (*awaited.base).clone();
            }
            match expr {
                syn::Expr::Async(_) => self.refuse("an async block"),
                syn::Expr::Unsafe(_) => self.refuse("unsafe code"),
                syn::Expr::Closure(closure) if closure.asyncness.is_some() => {
                    self.refuse("an async closure");
                }
                _ => {}
            }
            visit_mut::visit_expr_mut(self, expr);
        }
        /// Of an expression, a statement, a pattern or a type.
        fn visit_macro_mut(&mut self, of: &mut syn::Macro) {
            // Not one that joins or selects: what it asks for would be out of sight here.
            let known = ["matches", "assert", "debug_assert", "unreachable", "panic"];
            if !known.iter().any(|known| of.path.is_ident(known)) {
                self.refuse("a macro");
            }
            if of.tokens.to_string().contains("await") {
                self.refuse("an await in a macro");
            }
        }
        fn visit_item_mut(&mut self, item: &mut syn::Item) {
            match item {
                syn::Item::Const(_)
                | syn::Item::Enum(_)
                | syn::Item::Fn(_)
                | syn::Item::Impl(_)
                | syn::Item::Struct(_)
                | syn::Item::Trait(_)
                | syn::Item::Type(_) => {}
                syn::Item::Mod(module)
                    if module.content.is_none()
                        && self.modules.iter().any(|known| module.ident == known) => {}
                syn::Item::Use(used) => {
                    let own = |name: &syn::Ident| {
                        ["crate", "self", "super"].iter().any(|own| name == own)
                            || self.modules.iter().any(|known| name == known)
                    };
                    let is_own = match &used.tree {
                        syn::UseTree::Path(path) => own(&path.ident),
                        syn::UseTree::Name(name) => own(&name.ident),
                        _ => false,
                    };
                    if !is_own || used.leading_colon.is_some() {
                        self.refuse("a use of something else: the file must stand alone");
                    }
                }
                _ => self.refuse("an item that is not a type, a trait, an impl or a function"),
            }
            visit_mut::visit_item_mut(self, item);
        }
    }
    let mut file = syn::parse_file(text).map_err(|error| format!("it does not parse: {error}"))?;
    let mut change = Change {
        refused: None,
        modules,
    };
    change.visit_file_mut(&mut file);
    match change.refused {
        None => Ok(prettyplease::unparse(&file)),
        Some(what) => Err(format!("it has {what}, which cannot be translated")),
    }
}

/// Registers `fx::prove` on the daemon's engine.
pub fn register(daemon: &Arc<Daemon>) {
    let shared = Arc::clone(daemon);
    let mut registration = RegisterFunction::new_async(move |input: Value| {
        let daemon = Arc::clone(&shared);
        let request = super::decode_request::<ProveRequest>(FUNCTION_ID, input);
        async move { handle(daemon, request?).await }
    })
    .description(DESCRIPTION)
    .metadata(json!({ "default_timeout_ms": 600_000, "idempotent": true }));
    if let Some(schema) = crate::remote::schema_for_value::<ProveRequest>() {
        registration = registration.request_format(schema);
    }
    if let Some(schema) = crate::remote::schema_for_value::<ProveResult>() {
        registration = registration.response_format(schema);
    }
    daemon
        .engine()
        .client()
        .register_function(FUNCTION_ID, registration);
}

async fn handle(daemon: Arc<Daemon>, request: ProveRequest) -> Result<Value, iii_sdk::Error> {
    let place = place_of(&daemon, request.file.as_deref()).await;
    let place = place.map_err(|error| error.to_remote())?;
    let proved = tokio::task::spawn_blocking(move || {
        let base = target::base_dir(place.compose.as_deref(), &place.working);
        let folder = target::worker_folder(&request.path, &base)?;
        let state = crate::state::StateStore::root().map_err(|error| failed(error.to_string()))?;
        prove(&folder, &state, request.bin.as_deref())
    });
    let proved = proved
        .await
        .map_err(|error| failed(format!("fx::prove stopped: {error}")).to_remote())?;
    proved
        .map(|result| serde_json::to_value(result).unwrap_or(Value::Null))
        .map_err(|error| error.to_remote())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever may call `fx::prove` could otherwise get `proven` for any program.
    #[test]
    fn a_caller_cannot_name_a_binary_of_its_own() {
        let input = json!({ "path": "workers/state", "binary": "/tmp/another-program" });
        let error = super::super::decode_request::<ProveRequest>(FUNCTION_ID, input);
        let error = error.err().expect("refused").to_string();
        assert!(error.contains("binary"), "{error}");
    }

    #[test]
    fn only_async_goes() {
        let text = r#"
            /// Asks.
            #[allow(async_fn_in_trait, reason = "one type")]
            pub trait Needs { async fn ask(&mut self, of: &str) -> bool; }
            #[derive(Debug)]
            pub enum Reply { Yes, No }
            pub async fn handle<N: Needs>(needs: &mut N) -> Reply {
                match needs.ask("a.await").await { true => Reply::Yes, false => Reply::No }
            }
        "#;
        let code = without_async(text, &[]).unwrap();
        assert!(
            code.contains("fn ask(&mut self, of: &str) -> bool;"),
            "{code}"
        );
        assert!(code.contains(r#"match needs.ask("a.await") {"#), "{code}");
        assert!(
            !code.contains("async") && !code.contains("derive"),
            "{code}"
        );
    }

    #[test]
    fn what_cannot_be_translated_is_refused() {
        for (text, what) in [
            ("use std::fs;", "a use"),
            ("fn f() { unsafe { g() } }", "unsafe"),
            ("fn f() { let g = async { 1 }; }", "async block"),
            ("async fn f() { tokio::join!(g(), h()); }", "a macro"),
            (
                "async fn f() { let x = tokio::join!(g(), h()); }",
                "a macro",
            ),
            (
                "async fn f() { assert!(g().await); }",
                "an await in a macro",
            ),
            ("async fn f() { let g = async || 1; }", "async closure"),
            ("#[cfg(test)] fn f() {}", "the attribute cfg"),
            ("extern \"C\" fn f() {}", "extern"),
            ("static X: u8 = 1;", "an item"),
            ("mod another;", "an item"),
            ("mod other { use std::fs; }", "an item"),
            ("use ::other::x;", "a use"),
            ("use {other::x, std::fs};", "a use"),
        ] {
            let error = without_async(text, &["other".to_owned()]).unwrap_err();
            assert!(error.contains(what), "{text}: {error}");
        }
    }

    /// The modules in the folder of the file go with it, and can use each other.
    #[test]
    fn the_modules_beside_the_file_are_read_too() {
        let folder = tempfile::tempdir().unwrap();
        fs::create_dir_all(folder.path().join("src/decide")).unwrap();
        for file in ["names.rs", "kept.rs", "notes.md"] {
            fs::write(folder.path().join("src/decide").join(file), "").unwrap();
        }
        let found = modules(folder.path(), Path::new("src/decide.rs")).unwrap();
        let names = ["kept.rs", "names.rs"];
        let expected = names.map(|name| (Path::new("src/decide").join(name), PathBuf::from(name)));
        assert_eq!(found, expected);
        assert!(
            modules(folder.path(), Path::new("src/other.rs"))
                .unwrap()
                .is_empty()
        );

        let text = "pub mod kept;\nuse kept::{Done, Step};\nuse self::kept;\nuse crate::kept::x;";
        assert!(without_async(text, &["kept".to_owned()]).is_ok());
        assert!(without_async(text, &["names".to_owned()]).is_err());
    }

    #[test]
    fn a_record_counts_for_its_binary_only() {
        let state = tempfile::tempdir().unwrap();
        let known = |of: &ContentDigest| programs_in(state.path(), Ran::Binary(of));
        let (binary, other) = (
            ContentDigest::of(b"a worker"),
            ContentDigest::of(b"another"),
        );
        let programs = BTreeMap::from([("a::b".to_owned(), ContentDigest::of(b"its lean"))]);
        record(state.path(), binary.clone(), None, programs.clone()).unwrap();
        assert_eq!(known(&binary), programs);
        assert!(known(&other).is_empty());
        // Copied to another name, it still says which binary it is about.
        let path = |of| record_path(state.path(), of).unwrap();
        fs::copy(path(&binary), path(&other)).unwrap();
        assert!(known(&other).is_empty());
    }

    #[test]
    fn an_image_counts_with_the_source_that_it_was_built_from() {
        let (state, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let write = |name: &str, text: &str| {
            let path = folder.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("package.json", r#"{"name":"stock","main":"src/index.js"}"#);
        write("src/index.js", "export const n = 1;\n");
        let source = path_identity(folder.path()).unwrap();
        let build_id = ContentDigest::of(b"the image").as_str().to_owned();
        let built = |source| image_built_in(state.path(), folder.path(), source, &build_id);
        let known = |source| {
            let build_id = &build_id;
            programs_in(state.path(), Ran::Image { build_id, source })
        };
        assert!(
            built(&source)
                .unwrap_err()
                .to_string()
                .contains("not proved")
        );

        let programs = BTreeMap::from([("a::b".to_owned(), ContentDigest::of(b"its lean"))]);
        record(state.path(), source.clone(), None, programs.clone()).unwrap();
        built(&source).unwrap();
        assert_eq!(known(&source), programs);
        // An image is no binary, and an older source is not the one that starts now.
        let image = ContentDigest::of(b"the image");
        assert!(programs_in(state.path(), Ran::Binary(&image)).is_empty());
        write("src/index.js", "export const n = 2;\n");
        let changed = path_identity(folder.path()).unwrap();
        assert!(known(&changed).is_empty());
        assert!(
            built(&source)
                .unwrap_err()
                .to_string()
                .contains("changed while it was built")
        );
    }

    #[test]
    fn the_library_is_the_one_that_the_engine_knows() {
        // `Iii.lean` imports each file: one that is missing here would not build.
        let names = LIBRARY.map(|(name, _)| name);
        let (_, all) = LIBRARY
            .iter()
            .find(|(name, _)| *name == "Iii.lean")
            .unwrap();
        for import in all.lines().filter_map(|line| line.strip_prefix("import ")) {
            let file = format!("{}.lean", import.replace('.', "/"));
            assert!(names.contains(&file.as_str()), "{file} is not in LIBRARY");
        }
    }
}
