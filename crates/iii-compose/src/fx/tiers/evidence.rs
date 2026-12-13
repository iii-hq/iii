// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use iii_fx_policy::{
    EarnedGrade, FunctionId,
    graph::{Fact, Namespace, NamespaceGraph, Registration, Snapshot, project_registration},
};
use serde_json::Value;

use crate::{
    build_step::worker_dir,
    config::{ComposeFile, Container, FxStale, WorkerSource},
    fx::{
        error::FxError,
        json::Json,
        start::{self, Compared},
        target, trust,
    },
    registry::{self, ProjectPackages},
    vm_binary,
};

type Calls = BTreeMap<FunctionId, BTreeSet<FunctionId>>;

struct Definition {
    owner: String,
    registration: Result<Registration, String>,
}

pub(super) struct Evidence {
    pub snapshot: Arc<Snapshot>,
    definitions: BTreeMap<FunctionId, Result<Registration, String>>,
    calls: BTreeMap<String, Calls>,
}

impl Evidence {
    pub fn read(
        compose: &ComposeFile,
        namespace: Namespace,
        warnings: &mut BTreeSet<String>,
    ) -> Result<Self, FxError> {
        let mut all: BTreeMap<FunctionId, Vec<Definition>> = BTreeMap::new();
        let mut calls = BTreeMap::new();
        let containers = compose.containers.iter();
        let unresolved = containers
            .clone()
            .filter(|(_, c)| c.resolved_package.is_none());
        let resolved = containers.filter(|(_, c)| c.resolved_package.is_some());
        let mut installed = None;
        // Check local source first. Hold the install lock only while collecting
        // the packaged interfaces and their receipt, not while hashing source.
        for (key, container) in unresolved.chain(resolved) {
            let receipts = if container.resolved_package.is_some() {
                installed
                    .get_or_insert_with(|| {
                        // Reading the receipt twice cannot detect a package replacement
                        // that returns to the original artifact before the second read.
                        let guard = registry::try_read_project_workers_lock(&compose.base_dir)
                            .map_err(|error| {
                                format!("cannot lock installed package evidence: {error}")
                            })?;
                        let receipts = registry::read_project_packages(&compose.base_dir).map_err(
                            |error| format!("cannot read installed package receipts: {error}"),
                        )?;
                        Ok::<_, String>((guard, receipts))
                    })
                    .as_ref()
                    .map(|(_, receipts)| receipts.as_ref())
                    .map_err(String::as_str)
            } else {
                Ok(None)
            };
            // Without the guard, installed interfaces can suggest callsites but
            // cannot provide evidence for any decision.
            let folder = worker_dir(&compose.path, key, container);
            let file = folder.join(target::INTERFACE_FILE);
            let mut entries = match load(&file) {
                Ok(entries) => entries,
                Err(reason) => {
                    warnings.insert(format!("container '{key}': {reason}"));
                    continue;
                }
            };
            let problem = interface_problem(key, container, &folder, &file, &entries, receipts);
            if let Some(reason) = &problem {
                warnings.insert(format!("container '{key}': {reason}"));
            }
            let ceiling = match trust::ceiling(container, &compose.fx.trusted_authors) {
                trust::Ceiling::Confirmed => EarnedGrade::Confirmed,
                trust::Ceiling::SelfDeclared => EarnedGrade::SelfDeclared,
            };
            // `load` checked the shape. Move the list out instead of cloning it.
            let functions = entries
                .get_mut("functions")
                .and_then(Value::as_array_mut)
                .map(std::mem::take)
                .unwrap_or_default();
            let worker_calls: &mut Calls = calls.entry(key.clone()).or_default();
            for entry in functions {
                let Some(id) = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| FunctionId::new(id).ok())
                else {
                    warnings.insert(format!(
                        "container '{key}': interface has a function with an invalid or missing id"
                    ));
                    continue;
                };
                let list = entry
                    .get("effects")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice);
                if let Some(list) = list {
                    worker_calls
                        .entry(id.clone())
                        .or_default()
                        .extend(list.iter().filter_map(explicit_call));
                }
                let registration = project(&id, key, ceiling, &entry, list).map_err(|reason| {
                    let reason = format!("'{id}' in container '{key}': {reason}");
                    warnings.insert(reason.clone());
                    reason
                });
                all.entry(id).or_default().push(Definition {
                    owner: key.clone(),
                    registration: match &problem {
                        Some(reason) => Err(format!("container '{key}': {reason}")),
                        None => registration,
                    },
                });
            }
        }
        if let Some(Err(reason)) = &installed {
            warnings.insert(reason.clone());
        }
        drop(installed);

        let mut graph = NamespaceGraph::new(namespace);
        let mut definitions = BTreeMap::new();
        for (id, mut claims) in all {
            let definition = if claims.len() > 1 {
                let mut names: Vec<_> = claims.into_iter().map(|claim| claim.owner).collect();
                names.sort_unstable();
                let reason = format!(
                    "ambiguous function '{id}': duplicate definitions by {}",
                    names.join(", ")
                );
                warnings.insert(reason.clone());
                Err(reason)
            } else {
                let Some(claim) = claims.pop() else { continue };
                if let Ok(registration) = &claim.registration {
                    graph
                        .register(registration.clone())
                        .map_err(|error| FxError::bad(error.to_string()))?;
                }
                claim.registration
            };
            definitions.insert(id, definition);
        }
        Ok(Self {
            snapshot: graph.snapshot(),
            definitions,
            calls,
        })
    }

    pub fn calls(&self, key: &str) -> impl Iterator<Item = (&FunctionId, &BTreeSet<FunctionId>)> {
        self.calls
            .get(key)
            .into_iter()
            .flatten()
            .filter(|(_, targets)| !targets.is_empty())
    }

    fn definition(&self, id: &FunctionId) -> Result<&Registration, String> {
        self.definitions.get(id).ok_or_else(|| format!("no local interface definition for '{id}'; its owner or hosted status cannot be determined offline"))?.as_ref().map_err(Clone::clone)
    }

    pub fn definition_problem(&self, id: &FunctionId) -> Option<String> {
        self.definition(id).err()
    }

    // The graph's policy summary deliberately permits explicit grants for unknown facts.
    // First ensure this entry relies on real, unambiguous local definitions. Only own
    // calls grow the closure; copied facts require evidence but never declare edges.
    pub fn entry_problem(&self, start: &FunctionId) -> Option<String> {
        let mut seen = BTreeSet::new();
        let mut pending = vec![start];
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let reg = match self.definition(id) {
                Ok(reg) => reg,
                Err(reason) => return Some(reason),
            };
            pending.extend(reg.items.calls.iter().rev());
            for dependency in reg
                .items
                .unknown
                .iter()
                .chain(reg.items.copies.iter().flat_map(|copy| {
                    let target = match &copy.fact {
                        Fact::Call(id) | Fact::Unknown(id) => Some(id),
                        _ => None,
                    };
                    std::iter::once(&copy.from).chain(target)
                }))
            {
                if let Some(reason) = self.definition_problem(dependency) {
                    return Some(reason);
                }
            }
        }
        None
    }
}

fn load(file: &Path) -> Result<Value, String> {
    let bytes =
        fs::read(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    let interface: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid {}: {error}", file.display()))?;
    if !interface.get("functions").is_some_and(Value::is_array) {
        return Err(format!("{} has no 'functions' array", file.display()));
    }
    Ok(interface)
}

fn explicit_call(item: &Value) -> Option<FunctionId> {
    if item.get("kind")?.as_str()? != "call"
        || item.get("from").is_some()
        || item.get("by").is_some()
    {
        return None;
    }
    FunctionId::new(item.get("function")?.as_str()?).ok()
}

fn grade(value: Option<&Value>) -> Option<EarnedGrade> {
    serde_json::from_value(value?.clone()).ok()
}

fn project(
    id: &FunctionId,
    key: &str,
    ceiling: EarnedGrade,
    entry: &Value,
    list: Option<&[Value]>,
) -> Result<Registration, &'static str> {
    let earned = grade(entry.get("grade")).ok_or("missing or invalid earned grade")?;
    // Only an explicit Unknown grade can record no effects evidence.
    if list.is_none()
        && (earned != EarnedGrade::Unknown || entry.get("effects").is_some_and(|v| !v.is_null()))
    {
        return Err("missing or invalid effects array");
    }
    if let Some(list) = list {
        if list.iter().any(|item| {
            item.get("by").is_some()
                || item
                    .get("from")
                    .is_some_and(|from| grade(from.get("grade")).is_none())
                || item.get("place").is_some_and(|place| !place.is_object())
        }) {
            return Err("invalid or legacy effect evidence");
        }
        // The shared projection downgrades malformed facts to Unknown. Probe with
        // a known grade to distinguish those from an explicitly Unknown entry.
        let probe_grade = if earned == EarnedGrade::Unknown {
            EarnedGrade::Confirmed
        } else {
            earned
        };
        let reg = project_registration(id.clone(), key.into(), ceiling, probe_grade, Some(list));
        if reg.grade != probe_grade {
            return Err("invalid effect in effects array");
        }
        if earned == probe_grade {
            return Ok(reg);
        }
    }
    Ok(project_registration(
        id.clone(),
        key.into(),
        ceiling,
        earned,
        list,
    ))
}

fn interface_problem(
    key: &str,
    container: &Container,
    folder: &Path,
    file: &Path,
    interface: &Value,
    packages: Result<Option<&ProjectPackages>, &str>,
) -> Option<String> {
    if matches!(container.worker, WorkerSource::Package { .. }) {
        let Some(resolved) = &container.resolved_package else {
            return Some("no matching Compose lock entry for the package".into());
        };
        let target = registry::artifact_target(resolved, vm_binary::platform(container));
        let name = resolved.alias_of.as_deref().unwrap_or(&resolved.name);
        let packages = match packages {
            Ok(packages) => packages,
            Err(reason) => return Some(reason.into()),
        };
        let matches = packages
            .and_then(|packages| packages.containers.get(key))
            .is_some_and(|entry| {
                entry.name == name
                    && entry.version == resolved.version
                    && resolved.artifacts.get(target).is_some_and(|artifact| {
                        entry
                            .sha256
                            .strip_prefix("sha256:")
                            .is_some_and(|digest| digest.eq_ignore_ascii_case(&artifact.sha256))
                    })
            });
        return (!matches).then(|| "no installed package receipt matches the locked artifact; cannot establish that its interface belongs to this selection".into());
    }
    let source = interface.get("source")?;
    let rule = match container.fx.stale {
        FxStale::Ignore => return Some("source fingerprint not checked (fx.stale: ignore)".into()),
        FxStale::Warn => "warn",
        FxStale::Refuse => "refuse",
    };
    let folder = folder
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(folder));
    match start::compare_source(&folder, &file.display().to_string(), &Json::from(source)) {
        Compared::Current | Compared::NotRecorded => None,
        Compared::Stale(reason) => Some(format!("{reason} (fx.stale: {rule})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::source::source_of;
    use serde_json::json;

    #[test]
    fn compares_the_fingerprint_of_the_loaded_effects_not_a_replacement_interface() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().canonicalize().unwrap();
        let file = folder.join(target::INTERFACE_FILE);
        let code = folder.join("worker.py");
        let compose = ComposeFile::parse(
            "containers: {api: {worker: 'path://.', fx: {stale: refuse}}}",
            folder.join("worker-compose.yaml"),
        )
        .unwrap();
        let write_interface = |source_text, effect| {
            fs::write(&code, source_text).unwrap();
            let (source, _) = source_of(&folder).unwrap();
            let contents = json!({"source": source, "functions": [{
                "id": "api::run", "grade": "declared", "effects": [{"kind": effect, "name": "api:Table"}]
            }]});
            fs::write(&file, contents.to_string()).unwrap();
        };
        write_interface("x = 1\n", "read");
        let loaded = load(&file).unwrap();
        write_interface("x = 2\n", "write");

        assert_eq!(loaded["functions"][0]["effects"][0]["kind"], "read");
        assert_eq!(start::compare(&folder, "interface.json"), Compared::Current);
        let problem = interface_problem(
            "api",
            &compose.containers["api"],
            &folder,
            &file,
            &loaded,
            Ok(None),
        );
        assert!(
            problem
                .unwrap()
                .contains("worker.py changed (fx.stale: refuse)")
        );
    }
}
