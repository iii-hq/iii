// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The traces, metrics and logs of the iii engine: their stores, queries and
//! exporters. The worker that serves them is in the engine
//! (`engine/src/workers/observability`); this package uses nothing of it, and
//! so compiles beside it.

use std::collections::HashMap;
use std::sync::OnceLock;

use schemars::JsonSchema;
use serde::Serialize;

pub mod config;
pub mod lag;
pub mod logs_layer;
pub mod metrics;
pub mod otel;
pub mod otlp_exporter;
pub mod redaction;
pub mod sampler;
pub mod trace_store;

/// Tells how many observers are above the invocation that runs here.
static OBSERVE_DEPTH: OnceLock<fn() -> u32> = OnceLock::new();

/// Sets how the observe depth of spans and logs is read. Until then it is 0:
/// the engine sets it before it first runs an invocation.
pub fn set_observe_depth(read: fn() -> u32) {
    if OBSERVE_DEPTH.get().is_none() {
        let _ = OBSERVE_DEPTH.set(read);
    }
}

pub(crate) fn observe_depth() -> u32 {
    OBSERVE_DEPTH.get().map_or(0, |read| read())
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct InvocationsView {
    pub total: u64,
    pub success: u64,
    pub error: u64,
    pub deferred: u64,
    /// Per-function invocation counts.
    pub by_function: HashMap<String, u64>,
}
