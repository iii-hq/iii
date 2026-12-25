//! UniFFI bindings of [`iii_sdk`] for Swift and Kotlin.
//!
//! The Swift package (`sdk/packages/swift`) and the Kotlin library
//! (`sdk/packages/kotlin`) wrap what this crate exports. Every behaviour
//! (connection, reconnection, registration replay, observers, streams) is
//! the Rust SDK's; this crate only translates. Payloads and results cross as
//! JSON text, so each language uses its own JSON types.

uniffi::setup_scaffolding!();

mod client;
mod error;
mod observe;
mod streams;

pub use client::{
    CallOptions, ConnectionState, FunctionHandler, FunctionOptions, FunctionRegistration,
    Invocation, Worker, WorkerOptions,
};
pub use error::IiiError;
pub use observe::{
    ObserveOptions, ObserveSource, Observer, ObserverReason, ObserverState, ObserverStateListener,
    ObserverSubscription,
};
pub use streams::{StreamFrame, StreamPipe, StreamReader, StreamWriter};
