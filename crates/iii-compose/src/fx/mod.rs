// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check`: the boundary test of a worker. It runs the cases of the worker,
//! sees what each call did (connections, writes, calls), and checks each thing
//! against the effect types in the source.
//!
//! A port of `check` of the demo `validate.py`, with its output: the list
//! (`effects.json`) and the `interface.json` of the worker, byte for byte.
//!
//! ```text
//! target  the worker folder, its manifest, its compose entry, its cases
//! mocks   the listeners of the http and tcp mocks, the function and file mocks
//! build   the host build of a worker for the Linux of the VM
//! error   the errors of the check, each with its code
//! places  the place of a type that names a key (an env, a key of the configuration)
//! run     the Driver (VMs, or a replay) and the run of the cases
//! stack   the engine, the sandbox adapter and the client of the check; the records
//! judge   what a call did, against the types of its function
//! list    the list of the worker, and its interface
//! json    an ordered JSON value, and the text of Python's json module
//! vm      one worker in its VM: upload, install, start, the disk, the coverage
//! ```

pub mod build;
pub mod error;
pub mod json;
pub mod judge;
pub mod list;
pub mod mocks;
pub mod places;
pub mod run;
pub mod stack;
pub mod target;
pub mod vm;
