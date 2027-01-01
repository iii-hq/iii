// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What both the engine and `iii compose` use, and nothing else: with it in a
//! crate of its own the two build at the same time, and a change to compose
//! does not rebuild the engine.

pub mod ci;
pub mod configuration;
pub mod engine_workers;
pub mod file;
pub mod namespace;
pub mod operator;
pub mod running;
pub mod task;

/// What an engine prints before the address of its sealed listener.
pub const ENGINE_SEALED_LISTENER_LINE: &str = "iii-fx-sealed-listener:";
