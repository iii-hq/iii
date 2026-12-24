// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The check of one proof: two checkers, each in a process of its own, with less priority than
//! the engine and a limit on memory and time. Nothing of a proof runs in the engine.
//!
//! What they said is kept in a file for each proof, so an engine that starts again does not
//! check again. The file is in the operator's data folder, like the engine itself. It counts
//! only for the same checkers, byte for byte, and the same `Iii` library.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use iii_fx_proof::{Checker, Claim, Export, LIBRARY, STORE, Verdict};
use iii_sandbox_contract::ContentDigest;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::{Semaphore, SemaphorePermit};

/// The folder of the checkers, when they are not beside `iii` or in its own folder.
const CHECKERS_ENV: &str = "III_FX_CHECKERS";
/// The folder of what they said. Empty: keep nothing.
const RECORDS_ENV: &str = "III_FX_PROOFS";
const NEEDED: usize = 2;
const TIME: Duration = Duration::from_secs(120);
/// Address space: 4 GiB, and the stacks that the workers of `con-ron` reserve.
const MEMORY: u64 = (4 + iii_fx_proof::WORKERS as u64) << 30;
/// The most that a checker writes of what it thinks.
const WORDS: u64 = 1 << 20;

/// What a proof that was accepted says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Checked {
    library: String,
    store: String,
    /// The checkers that accepted it, and the digest of each program.
    pub by: BTreeMap<String, ContentDigest>,
    /// By function id.
    pub claims: BTreeMap<String, Claim>,
}

/// A proof that the engine read, and wrote again for the checkers.
pub(super) struct Read {
    file: tempfile::NamedTempFile,
    declarations: usize,
    claims: BTreeMap<String, Claim>,
}

impl Read {
    /// This takes a while, as the reading does: not for a thread that serves calls.
    pub fn new(export: Export, claims: Vec<Claim>) -> std::io::Result<Self> {
        let declarations = export.declarations();
        let mut file = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(&mut file, &export.into_canonical())?;
        let claims = claims.into_iter();
        Ok(Self {
            file,
            declarations,
            claims: claims
                .map(|claim| (claim.function.clone(), claim))
                .collect(),
        })
    }
}

pub(super) struct Check {
    folders: Vec<PathBuf>,
    records: Option<PathBuf>,
    checkers: OnceLock<Vec<(Checker, ContentDigest)>>,
    turn: Semaphore,
}

impl Check {
    pub fn new(folders: Vec<PathBuf>, records: Option<PathBuf>) -> Self {
        Self {
            folders,
            records,
            checkers: OnceLock::new(),
            turn: Semaphore::new(1),
        }
    }

    pub fn from_env() -> Self {
        let set = |name| std::env::var_os(name).map(PathBuf::from);
        let beside = std::env::current_exe().and_then(|program| program.canonicalize());
        let beside = beside
            .ok()
            .and_then(|program| Some(program.parent()?.to_owned()));
        let folders = match set(CHECKERS_ENV) {
            Some(folder) => vec![folder],
            None => beside
                .into_iter()
                .chain(crate::bin_resolve::managed_bin_dir())
                .collect(),
        };
        let records = match set(RECORDS_ENV) {
            Some(folder) => (!folder.as_os_str().is_empty()).then_some(folder),
            None => dirs::data_dir()
                .map(|data| crate::bin_resolve::resolve_iii_dir(data).join("fx-proofs")),
        };
        Self::new(folders, records)
    }

    pub async fn turn(&self) -> Option<SemaphorePermit<'_>> {
        self.turn.acquire().await.ok()
    }

    /// The two that check, with their digests: what is there when the first proof comes.
    fn checkers(&self) -> &[(Checker, ContentDigest)] {
        self.checkers.get_or_init(|| {
            let installed = Checker::installed(&self.folders).into_iter();
            let known = installed.filter_map(|checker| {
                let digest = ContentDigest::of(&std::fs::read(&checker.program).ok()?);
                Some((checker, digest))
            });
            known.take(NEEDED).collect()
        })
    }

    fn by(&self) -> BTreeMap<String, ContentDigest> {
        let checkers = self.checkers().iter();
        checkers
            .map(|(checker, digest)| (checker.kind.to_owned(), digest.clone()))
            .collect()
    }

    fn record(&self, proof: &str) -> Option<PathBuf> {
        let name = proof.strip_prefix("sha256:")?;
        Some(self.records.as_ref()?.join(format!("{name}.json")))
    }

    /// What these checkers said of `proof` before.
    pub fn recorded(&self, proof: &str) -> Option<Checked> {
        let text = std::fs::read(self.record(proof)?).ok()?;
        let checked: Checked = serde_json::from_slice(&text).ok()?;
        let same = checked.library == LIBRARY
            && checked.store == STORE
            && checked.by.len() == NEEDED
            && checked.by == self.by();
        same.then_some(checked)
    }

    /// Runs the checkers on what the engine read.
    pub async fn run(&self, proof: &str, read: Read) -> Result<Checked, String> {
        let by = self.by();
        let [(one, _), (two, _)] = self.checkers() else {
            return Err(format!(
                "this iii has {} of the {NEEDED} checkers that a proof needs: put con-ron and \
                 nanoda_bin beside iii, or set {CHECKERS_ENV} to their folder",
                by.len()
            ));
        };
        let failed = |error: std::io::Error| format!("the check could not run: {error}");
        let Read {
            file,
            declarations,
            claims,
        } = read;
        let path = file.path();
        let (first, second) = tokio::join!(
            verdict(one, path, declarations),
            verdict(two, path, declarations)
        );
        for (checker, said) in [(one, first), (two, second)] {
            if let Verdict::Refused(reason) = said.map_err(failed)? {
                return Err(format!("{} says: {reason}", checker.kind));
            }
        }
        let checked = Checked {
            library: LIBRARY.to_owned(),
            store: STORE.to_owned(),
            by,
            claims,
        };
        if let Some(record) = self.record(proof)
            && let Err(error) = save(&record, &checked)
        {
            tracing::warn!(%proof, %error, "fx: what the checkers said is not kept: the next start checks again");
        }
        Ok(checked)
    }
}

fn save(record: &Path, checked: &Checked) -> std::io::Result<()> {
    let folder = record.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let file = tempfile::NamedTempFile::new_in(folder)?;
    serde_json::to_writer(&file, checked)?;
    file.persist(record).map_err(|error| error.error)?;
    Ok(())
}

async fn verdict(checker: &Checker, proof: &Path, declarations: usize) -> std::io::Result<Verdict> {
    // Its words go to a file, which has a limit: a pipe would fill the memory of the engine.
    let folder = tempfile::tempdir()?;
    let said = folder.path().join("said");
    let words = std::fs::File::create(&said)?;
    let mut command = Command::new(&checker.program);
    command
        .args(checker.arguments(proof, folder.path())?)
        .env_clear()
        .current_dir(folder.path())
        .stdin(Stdio::null())
        .stdout(words.try_clone()?)
        .stderr(words)
        .kill_on_drop(true);
    #[cfg(unix)]
    limit(&mut command);
    let mut running = command.spawn()?;
    let Ok(ended) = tokio::time::timeout(TIME, running.wait()).await else {
        running.kill().await?;
        let words = format!("it took more than {} s", TIME.as_secs());
        return Ok(Verdict::Refused(words));
    };
    let words = tokio::fs::read(&said).await?;
    let words = String::from_utf8_lossy(&words);
    Ok(checker.verdict(ended?.success(), &words, declarations))
}

/// Less priority than the calls that the engine serves, and no more memory than a proof needs.
#[cfg(unix)]
fn limit(command: &mut Command) {
    let limit = || {
        let set = |what, to: u64| {
            let to = libc::rlimit {
                rlim_cur: to as libc::rlim_t,
                rlim_max: to as libc::rlim_t,
            };
            // SAFETY: `to` lives through the call, and setrlimit reads it only.
            match unsafe { libc::setrlimit(what, &to) } {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        };
        set(libc::RLIMIT_CPU, TIME.as_secs())?;
        set(libc::RLIMIT_FSIZE, WORDS)?;
        // macOS has no limit of this kind that it keeps.
        #[cfg(target_os = "linux")]
        set(libc::RLIMIT_AS, MEMORY)?;
        // SAFETY: nice takes a number and touches no memory.
        unsafe { libc::nice(19) };
        Ok(())
    };
    // SAFETY: between fork and exec it only calls setrlimit and nice, which are plain system
    // calls: no lock and no allocation.
    unsafe { command.pre_exec(limit) };
}
