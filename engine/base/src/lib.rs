// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The lowest parts of the iii engine, which use none of the rest of it: a
//! package of their own, so that an edit of the engine does not compile them
//! again and the command line does not wait for the engine.

pub mod bin_resolve;
pub mod builtins;
pub mod env_template;
pub mod event_formats;
pub mod missing_function_hints;
pub mod telemetry {
    //! What the `iii` program and its engine report, and from where.
    pub mod collector;
    pub mod environment;
    pub mod posthog;
}
pub mod timestamps;
pub mod update_ops;
pub mod url_validator;
pub mod version;

/// Where a function lives when a message names no namespace.
pub const DEFAULT_NAMESPACE: &str = "default";

/// The port of the engine's worker listener.
pub const DEFAULT_PORT: u16 = 49134;

/// The code of a call whose VM ended with another code than 0, or on a signal.
pub const WORKER_EXITED: &str = "WORKER_EXITED";
