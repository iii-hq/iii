// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::generate`: the typed client library of the workers of a compose file.
//! It reads the compose file and the `interface.json` of each worker, and
//! writes `worker-clients/<target>/` beside the compose file. It reads files
//! only: no engine runs, and nothing is downloaded.
//!
//! ```text
//! select      the compose file, the interfaces, the add rules
//! text        the header and the comment of a function, in each language
//! javascript  the JavaScript library and its .d.ts types
//! ```
//!
//! A call writes all of its files or none: each file must parse first.

pub mod javascript;
pub mod select;
pub mod text;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iii_sdk::RegisterFunction;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::error::FxError;
use super::target::{self, read_manifest};
use super::{Place, place_of, write_new};
use crate::config::{ComposeFile, WorkerSource};
use crate::daemon::Daemon;
use javascript::File;
use select::{Selection, shown};

/// The id of the function.
pub const FUNCTION_ID: &str = "fx::generate";

/// The folder of the libraries, beside the compose file.
pub const LIBRARY: &str = "worker-clients";

/// The targets of this version, and the ones that come later.
const TARGETS: [&str; 1] = ["javascript"];
const LATER: [&str; 3] = ["rust", "python", "go"];

const DESCRIPTION: &str = "Write the typed client library of the workers of a compose file: \
worker-clients/<target>/ beside the compose file, one file per worker, from the interface.json of \
each worker. Named workers get their file; with no names, each file of the library is made again. \
It reads files only.";

/// The request of `fx::generate`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GenerateRequest {
    /// The compose file. Default: the daemon's own file. A relative file is relative to the
    /// daemon's working folder.
    pub file: Option<String>,
    /// The language of the library: `javascript` (ES modules with `.d.ts` types).
    pub target: String,
    /// The containers that get their file (`iii call` collects each `worker=`). Empty: each
    /// worker file of the library is made again.
    pub workers: Vec<String>,
}

/// What `fx::generate` answers.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GenerateResult {
    pub target: String,
    /// The folder of the library, absolute.
    pub library: PathBuf,
    /// The workers of the library after the call.
    pub workers: Vec<String>,
    /// The files with new bytes, from the folder of the compose file.
    pub written: Vec<String>,
    /// The files that left the library: their container left the compose file.
    pub removed: Vec<String>,
    pub warnings: Vec<String>,
    /// How each JavaScript worker of the compose file installs the library.
    pub installs: Vec<Install>,
}

/// The install of the library in one worker.
#[derive(Debug, Serialize, JsonSchema, PartialEq, Eq)]
pub struct Install {
    pub worker: String,
    /// The worker folder, from the folder of the compose file.
    pub folder: String,
    /// The command, in the worker folder.
    pub command: String,
}

fn bad(message: impl Into<String>) -> FxError {
    FxError::bad(message)
}

/// The library of a request: it writes the files of the target, and removes
/// the files of a container that left the compose file.
pub fn generate(request: &GenerateRequest, place: &Place) -> Result<GenerateResult, FxError> {
    let target_name = request.target.trim();
    if target_name.is_empty() {
        return Err(bad(format!(
            "`target` is empty. It names the language of the library: {}.",
            TARGETS.join(", ")
        )));
    }
    if !TARGETS.contains(&target_name) {
        let why = match target_name {
            "typescript" => {
                "TypeScript is `javascript`: the library has `.d.ts` types.".to_string()
            }
            later if LATER.contains(&later) => format!("`{later}` comes in a later version."),
            other => format!("`{other}` is not a target."),
        };
        return Err(bad(format!("{why} The targets: {}.", TARGETS.join(", "))));
    }
    let compose = compose_of(request, place)?;
    let folder = compose.base_dir.join(LIBRARY).join(target_name);
    let shown_file = |name: &str| shown(&compose, &folder.join(name));

    let (existing, mut warnings) = existing_workers(&folder, &shown_file)?;
    if request.workers.is_empty() && existing.is_empty() {
        warnings.push(format!(
            "{} has no worker file. Name the workers: `iii call fx::generate target={target_name} worker=<name>`.",
            shown(&compose, &folder)
        ));
        return Ok(GenerateResult {
            target: target_name.to_string(),
            library: folder,
            workers: Vec::new(),
            written: Vec::new(),
            removed: Vec::new(),
            warnings,
            installs: Vec::new(),
        });
    }
    let selection = select::select(&compose, &existing, &request.workers)?;
    warnings.extend(selection.warnings.iter().cloned());

    let files = files_of(&selection)?;
    let removed = removed_files(&folder, &selection);
    let (written, removed) = write_all(&folder, &files, &removed, &shown_file)?;
    let folder = fs::canonicalize(&folder).unwrap_or(folder);
    let (installs, unread) = installs(&compose, &folder);
    warnings.extend(unread);
    Ok(GenerateResult {
        target: target_name.to_string(),
        library: folder,
        workers: selection.workers(),
        written,
        removed,
        warnings,
        installs,
    })
}

/// The compose file of the request, else the daemon's.
fn compose_of(request: &GenerateRequest, place: &Place) -> Result<ComposeFile, FxError> {
    let file = match request.file.as_deref().filter(|f| !f.trim().is_empty()) {
        Some(file) => target::resolve_path(file, &place.working),
        None => place.compose.clone().ok_or_else(|| {
            bad("no compose file: fx::generate reads the containers of a compose file. Give `file=<path>`.")
        })?,
    };
    if !file.is_file() {
        return Err(bad(format!(
            "the compose file {} is not there.",
            file.display()
        )));
    }
    target::load_compose(&file)
}

/// The workers with a file in the library now, by name, and a warning for
/// each `.js` file of the folder that the generator did not write.
fn existing_workers(
    folder: &Path,
    shown_file: &dyn Fn(&str) -> String,
) -> Result<(Vec<String>, Vec<String>), FxError> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => {
            return Err(bad(format!("cannot read {}: {error}", folder.display())));
        }
    };
    let mut workers = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(worker) = javascript::worker_of(&name) else {
            continue;
        };
        let bytes = fs::read(entry.path())
            .map_err(|error| bad(format!("cannot read {}: {error}", shown_file(&name))))?;
        if javascript::is_generated(&name, &bytes) {
            workers.push(worker.to_string());
        } else {
            warnings.push(format!(
                "{} has no iii:generated header: fx::generate leaves it as it is, and the index does not export it.",
                shown_file(&name)
            ));
        }
    }
    workers.sort();
    warnings.sort();
    Ok((workers, warnings))
}

/// The files that the call writes: each file of a written worker, then the
/// common files for the workers of the library after the call.
fn files_of(selection: &Selection) -> Result<Vec<File>, FxError> {
    let mut files = Vec::new();
    let mut exports = Vec::new();
    for interface in &selection.write {
        let (written, names) = javascript::worker_files(interface)?;
        files.extend(written);
        exports.push((interface.worker.clone(), names));
    }
    javascript::check_exports(&exports)?;
    files.extend(javascript::common_files(&selection.workers()));
    Ok(files)
}

/// Each file must parse before any is written: a `.js` as JavaScript, a
/// `.d.ts` as TypeScript, `package.json` as JSON.
fn check_parse(files: &[File], shown_file: &dyn Fn(&str) -> String) -> Result<(), FxError> {
    for file in files {
        let at = if file.name.ends_with(".json") {
            serde_json::from_str::<Value>(&file.text)
                .err()
                .map(|error| (error.line(), error.column()))
        } else {
            let suffix = if file.name.ends_with(".d.ts") {
                ".ts"
            } else {
                ".js"
            };
            iii_fx_scan::syntax_error(suffix, file.text.as_bytes()).map_err(|error| {
                FxError::GenerateFailed(format!("cannot parse {}: {error:#}", file.name))
            })?
        };
        if let Some((line, column)) = at {
            return Err(FxError::GenerateFailed(format!(
                "fx::generate made {} with a syntax error at line {line}, column {column}. \
                 It wrote nothing.",
                shown_file(&file.name)
            )));
        }
    }
    Ok(())
}

/// Writes `files` into `folder` and removes `removed`, or changes nothing:
/// each file must parse, and each file that it writes over or removes must be
/// a file of the generator. Returns the files written and removed, as shown.
fn write_all(
    folder: &Path,
    files: &[File],
    removed: &[String],
    shown_file: &dyn Fn(&str) -> String,
) -> Result<(Vec<String>, Vec<String>), FxError> {
    check_parse(files, shown_file)?;
    let names = files.iter().map(|file| file.name.as_str());
    for name in names.chain(removed.iter().map(String::as_str)) {
        if let Ok(bytes) = fs::read(folder.join(name))
            && !javascript::is_generated(name, &bytes)
        {
            return Err(bad(format!(
                "{} is not a file of fx::generate: it has no iii:generated header. Move it, then call again.",
                shown_file(name)
            )));
        }
    }
    fs::create_dir_all(folder).map_err(|error| {
        bad(format!(
            "cannot make the folder {}: {error}",
            folder.display()
        ))
    })?;
    let mut written = Vec::new();
    for file in files {
        if write_new(&folder.join(&file.name), &file.text)? {
            written.push(shown_file(&file.name));
        }
    }
    let mut gone = Vec::new();
    for name in removed {
        match fs::remove_file(folder.join(name)) {
            Ok(()) => gone.push(shown_file(name)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(bad(format!("cannot remove {}: {error}", shown_file(name))));
            }
        }
    }
    Ok((written, gone))
}

/// The files of the workers that leave the library.
fn removed_files(folder: &Path, selection: &Selection) -> Vec<String> {
    selection
        .remove
        .iter()
        .flat_map(|worker| javascript::files_of(worker))
        .filter(|name| folder.join(name).exists())
        .collect()
}

/// The install of the library in each JavaScript `path://` worker of the
/// compose file, and a warning for each manifest that does not read.
fn installs(compose: &ComposeFile, library: &Path) -> (Vec<Install>, Vec<String>) {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    if !library.join("index.js").is_file() {
        return (out, warnings);
    }
    for (worker, container) in &compose.containers {
        let WorkerSource::Path { dir, .. } = &container.worker else {
            continue;
        };
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        let language = match read_manifest(&dir) {
            Ok(manifest) => manifest.and_then(|manifest| manifest.language),
            Err(error) => {
                warnings.push(format!("`{worker}`: {error}"));
                continue;
            }
        };
        if !matches!(language.as_deref(), Some("javascript" | "typescript")) {
            continue;
        }
        out.push(Install {
            worker: worker.clone(),
            folder: shown(compose, &dir),
            command: format!("npm install {}", super::source::relative(&dir, library)),
        });
    }
    (out, warnings)
}

// ---------------------------------------------------------------------------
// The function in the daemon
// ---------------------------------------------------------------------------

/// One call at a time writes a library.
static GENERATING: Mutex<()> = Mutex::new(());

/// Registers `fx::generate` on the daemon's engine.
pub fn register(daemon: &Arc<Daemon>) {
    let shared = Arc::clone(daemon);
    let mut registration = RegisterFunction::new_async(move |request: GenerateRequest| {
        let daemon = Arc::clone(&shared);
        async move { handle(daemon, request).await }
    })
    .description(DESCRIPTION)
    .metadata(json!({ "default_timeout_ms": 60_000, "idempotent": true }));
    if let Some(schema) = crate::remote::schema_for_value::<GenerateRequest>() {
        registration = registration.request_format(schema);
    }
    if let Some(schema) = crate::remote::schema_for_value::<GenerateResult>() {
        registration = registration.response_format(schema);
    }
    daemon
        .engine()
        .client()
        .register_function(FUNCTION_ID, registration);
}

async fn handle(daemon: Arc<Daemon>, request: GenerateRequest) -> Result<Value, iii_sdk::Error> {
    let place = place_of(&daemon, request.file.as_deref())
        .await
        .map_err(|error| error.to_remote())?;
    let result = tokio::task::spawn_blocking(move || {
        let _one = GENERATING.lock().unwrap_or_else(|p| p.into_inner());
        generate(&request, &place)
    })
    .await
    .map_err(|error| bad(format!("fx::generate stopped: {error}")).to_remote())?;
    result
        .map(|result| serde_json::to_value(result).unwrap_or(Value::Null))
        .map_err(|error| error.to_remote())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, text: &str) -> File {
        File {
            name: name.into(),
            text: text.into(),
        }
    }

    #[test]
    fn a_file_that_does_not_parse_writes_nothing() {
        let root = tempfile::tempdir().expect("a temp folder");
        let folder = root.path().join("worker-clients/javascript");
        let shown = |name: &str| format!("lib/{name}");
        let files = [
            file("a.js", "// iii:generated\nexport const a = 1\n"),
            file("b.d.ts", "// iii:generated\nexport type B = {\n"),
        ];
        let error = write_all(&folder, &files, &[], &shown).expect_err("b.d.ts does not parse");
        assert_eq!(error.code(), "FX_GENERATE_FAILED");
        assert!(
            error
                .to_string()
                .contains("lib/b.d.ts with a syntax error at line"),
            "{error}"
        );
        assert!(!folder.exists(), "nothing is written, not even the folder");
        let package = [file("package.json", "{\"//\": \"iii:generated\",}")];
        let error = write_all(&folder, &package, &[], &shown).expect_err("not JSON");
        assert_eq!(error.code(), "FX_GENERATE_FAILED");
        assert!(!folder.exists());
    }

    #[test]
    fn a_file_of_a_person_is_not_written_over_or_removed() {
        let root = tempfile::tempdir().expect("a temp folder");
        let folder = root.path();
        let shown = |name: &str| name.to_string();
        fs::write(folder.join("state.js"), "export const mine = 1\n").expect("write");
        let files = [
            file("index.js", "// iii:generated\nexport {}\n"),
            file("state.js", "// iii:generated\nexport const state = {}\n"),
        ];
        let error = write_all(folder, &files, &[], &shown).expect_err("state.js is mine");
        assert!(
            error
                .to_string()
                .contains("state.js is not a file of fx::generate"),
            "{error}"
        );
        assert!(!folder.join("index.js").exists(), "nothing is written");
        let error = write_all(folder, &files[..1], &["state.js".into()], &shown)
            .expect_err("state.js is mine");
        assert!(
            error
                .to_string()
                .contains("state.js is not a file of fx::generate"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("state.js")).expect("read"),
            "export const mine = 1\n"
        );
    }
}
