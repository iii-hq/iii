// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::on-fx-changed`: what a function can touch is not what it was.
//!
//! Each change of a graph first notes the snapshot before it. After a burst, the snapshots are
//! compared with the ones of now: a view that nothing touched is the same `Arc` in both. A function
//! that leaves is kept, so one that comes back with more is found too, as when a worker restarts.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use iii_fx_policy::EarnedGrade;
use schemars::JsonSchema;
use serde::Serialize;

use super::{
    fx_graph::FxGraphs,
    fx_needs::{Found, Touch},
};
use crate::{
    function::FunctionsRegistry,
    fx::graph::{FunctionView, Snapshot},
};

/// How many functions that left are kept.
const MOST_GONE: usize = 10_000;

type Key = (String, String);

#[derive(Default)]
pub(super) struct Watch {
    /// Called once there is something to compare.
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
    before: Mutex<HashMap<String, Arc<Snapshot>>>,
    gone: Mutex<HashMap<Key, Arc<FunctionView>>>,
}

impl Watch {
    /// The graph of a namespace is about to change. Its shard is held.
    pub(super) fn note(&self, namespace: &str, snapshot: impl FnOnce() -> Arc<Snapshot>) {
        let Some(wake) = self.wake.get() else {
            return;
        };
        let mut before = self.before.lock().unwrap_or_else(PoisonError::into_inner);
        if !before.contains_key(namespace) {
            before.insert(namespace.to_owned(), snapshot());
            drop(before);
            wake();
        }
    }
}

/// The input of an observer of `engine::on-fx-changed`.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct FxChangedEvent {
    event: FxChangedKind,
    functions: Vec<FxChanged>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FxChangedKind {
    FxChanged,
}

/// A function that was there before, and can now touch something else or has another grade.
#[derive(Debug, Serialize, JsonSchema)]
struct FxChanged {
    function_id: String,
    namespace: String,
    /// What a call of it can touch now and could not before, itself or through others.
    more: Vec<Touch>,
    /// What it can no longer touch.
    less: Vec<Touch>,
    /// How sure it is now what it touches, with everything it leads to.
    grade: String,
    /// How sure it was.
    grade_before: String,
}

pub(super) fn grade_name(grade: EarnedGrade) -> String {
    match serde_json::to_value(grade) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

fn compare(
    (namespace, function_id): Key,
    before: &FunctionView,
    now: &FunctionView,
    functions: &FunctionsRegistry,
) -> Option<FxChanged> {
    let (mut had, mut has) = (Found::default(), Found::default());
    had.summary(&before.entry, None);
    has.summary(&now.entry, None);
    let (more, less) = (has.without(&had), had.without(&has));
    let grades = (now.entry.effective_grade(), before.entry.effective_grade());
    if more.is_empty() && less.is_empty() && grades.0 == grades.1 {
        return None;
    }
    Some(FxChanged {
        function_id,
        namespace,
        more: more.list(functions, &[]),
        less: less.list(functions, &[]),
        grade: grade_name(grades.0),
        grade_before: grade_name(grades.1),
    })
}

impl FxGraphs {
    /// From now on `wake` is called when a graph starts to change. The caller then asks for
    /// [`Self::fx_changes`], best after the burst. The first one wins.
    pub(crate) fn watch_changes(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.watch.wake.set(Box::new(wake));
    }

    /// What changed since the last call. `None`: nothing that somebody could touch.
    pub(crate) fn fx_changes(&self, functions: &FunctionsRegistry) -> Option<FxChangedEvent> {
        let before = std::mem::take(
            &mut *self
                .watch
                .before
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut pairs = Vec::new();
        for (namespace, before) in before {
            let now = self.snapshot_of(&namespace);
            let live = |snapshot: Option<&Arc<Snapshot>>, id| {
                let view = snapshot.and_then(|snapshot| snapshot.function(id))?;
                view.live.then(|| Arc::clone(view))
            };
            let mut gone = self
                .watch
                .gone
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (id, had) in before.functions().filter(|(_, view)| view.live) {
                let key = (namespace.clone(), id.to_string());
                match live(now.as_ref(), id) {
                    Some(has) if Arc::ptr_eq(&has, had) => (),
                    Some(has) => pairs.push((key, Arc::clone(had), has)),
                    None if gone.len() < MOST_GONE => {
                        gone.insert(key, Arc::clone(had));
                    }
                    None => (),
                }
            }
            if gone.is_empty() {
                continue;
            }
            for (id, has) in now.iter().flat_map(|now| now.functions()) {
                if has.live && live(Some(&before), id).is_none() {
                    let key = (namespace.clone(), id.to_string());
                    if let Some(had) = gone.remove(&key) {
                        pairs.push((key, had, Arc::clone(has)));
                    }
                }
            }
        }
        // No lock of the graph is held: this reads the function registry.
        let mut changed: Vec<FxChanged> = pairs
            .into_iter()
            .filter_map(|(key, had, has)| compare(key, &had, &has, functions))
            .collect();
        changed.sort_by(|a, b| (&a.namespace, &a.function_id).cmp(&(&b.namespace, &b.function_id)));
        (!changed.is_empty()).then_some(FxChangedEvent {
            event: FxChangedKind::FxChanged,
            functions: changed,
        })
    }
}

impl super::Engine {
    pub(crate) fn watch_fx_changes(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.fx_graphs.watch_changes(wake);
    }

    pub(crate) fn fx_changes(&self) -> Option<FxChangedEvent> {
        self.fx_graphs.fx_changes(&self.functions)
    }
}
