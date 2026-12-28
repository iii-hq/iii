// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The engine's own workers that a compose file may configure.

pub const CONFIGURABLE_ENGINE_WORKERS: &[&str] = &[
    "configuration",
    "iii-worker-manager",
    "iii-http-functions",
    "iii-stream",
    "iii-calls-record",
];

/// Engine worker map keys may carry the engine's existing `#instance`
/// suffix so a strict YAML map can still represent more than one configured
/// instance of the same worker type.
pub fn engine_worker_type(name: &str) -> &str {
    name.split('#').next().unwrap_or(name)
}

/// Whether an engine worker key is either a bare type or one `#instance`.
pub fn valid_engine_worker_name(name: &str) -> bool {
    !name.contains('#')
        || name
            .split_once('#')
            .is_some_and(|(_, instance)| !instance.is_empty() && !instance.contains('#'))
}
