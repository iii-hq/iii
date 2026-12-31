// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! [`spawn`]: `tokio::spawn` that compiles once, not once for each future.

use std::future::Future;
use std::pin::Pin;

use tokio::task::JoinHandle;

/// As [`tokio::spawn`], with the future in a box.
///
/// tokio compiles its whole task (its cell, its vtable, both schedulers) again
/// for every type of future it is given, and each `async` block is a type of
/// its own: the tasks of the engine and of Compose were an eighth of all code
/// generated for the two. A box has one type for each output. It costs one
/// allocation for each task: a loop that spawns for each message may use
/// `tokio::spawn`.
#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let future: Pin<Box<dyn Future<Output = F::Output> + Send>> = Box::pin(future);
    tokio::spawn(future)
}
