// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The errors of `fx::check` and `fx::generate`. Each one has a stable code,
//! as compose errors have (see [`crate::error::ComposeError::code`]): `iii
//! call` shows it, and a tool matches on it.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::build::{BuildError, BuildErrorKind};
use super::run::RunError;

/// An ERROR of the check is not one of these: the check writes
/// `interface.json`, with its function `unknown`, and answers with `errors`.
#[derive(Debug, thiserror::Error)]
pub enum FxError {
    /// The request, the worker folder, its manifest, its compose entry or its
    /// `cases.json` cannot be checked.
    #[error("{0}")]
    BadRequest(String),

    /// The build of a worker failed. The fields are those of the build
    /// step's own error, so a `From` for it is a plain move.
    #[error("{}", with_log(message, log.as_deref(), tail))]
    BuildFailed {
        message: String,
        log: Option<PathBuf>,
        /// The last lines of the log.
        tail: String,
    },

    /// No sandbox: no adapter binary, an adapter without `network.policy`,
    /// or no KVM or HVF on the host.
    #[error("{0}")]
    NoSandbox(String),

    /// The isolated engine did not start.
    #[error("{message}")]
    EngineFailed {
        message: String,
        log: Option<PathBuf>,
    },

    /// A worker did not register its functions in time.
    #[error("{}", with_log(message, None, tail))]
    WorkerNotUp {
        message: String,
        /// The last lines of the worker's log.
        tail: String,
        /// The engine refused a client of the worker.
        refused: bool,
    },

    /// No good coverage snapshot for a step at the end of the run.
    #[error("{0}")]
    CoverageLost(String),

    /// A record (`engine::calls::events`, `sandbox::network::events`) lost events.
    #[error("{record} lost {count} events")]
    RecordLost { record: String, count: u64 },

    /// A check of the same folder runs now.
    #[error("a check of {} runs now", path.display())]
    Busy { path: PathBuf },

    /// `compose::cancel` stopped the check. The message does not name the
    /// operation, as compose's own cancel error does not.
    #[error("operation cancelled")]
    Cancelled { operation_id: String },

    /// `fx::generate` made a file that does not parse. It wrote nothing.
    #[error("{0}")]
    GenerateFailed(String),

    /// `verify=true`: `interface.json` is not the bytes that the check makes
    /// (the message has the unified diff), or a file of the library is older
    /// than its interface. Nothing was written.
    #[error("{0}")]
    Stale(String),
}

/// A message, then the log it points at and the last lines of it.
fn with_log(message: &str, log: Option<&Path>, tail: &str) -> String {
    let mut text = message.to_string();
    match (log, tail.trim().is_empty()) {
        (Some(log), true) => text.push_str(&format!(" Its log: {}.", log.display())),
        (Some(log), false) => text.push_str(&format!("\nIts log, {}:\n{tail}", log.display())),
        (None, false) => text.push_str(&format!("\nIts log:\n{tail}")),
        (None, true) => {}
    }
    text
}

impl From<BuildError> for FxError {
    fn from(error: BuildError) -> Self {
        match error.kind {
            BuildErrorKind::NoGuest => Self::NoSandbox(error.message),
            BuildErrorKind::Worker => Self::BadRequest(error.message),
            BuildErrorKind::Tools | BuildErrorKind::Failed => Self::BuildFailed {
                message: error.message,
                log: error.log,
                tail: error.tail,
            },
        }
    }
}

impl From<RunError> for FxError {
    fn from(error: RunError) -> Self {
        match error {
            RunError::Fx(error) => error,
            // Not a live driver's: a replay out of step, in a test.
            other => Self::EngineFailed {
                message: other.to_string(),
                log: None,
            },
        }
    }
}

impl FxError {
    /// The error of a run of `cases.json` that is not the first one, with its name.
    pub fn in_run(mut self, run: &str) -> Self {
        match &mut self {
            Self::BadRequest(message)
            | Self::BuildFailed { message, .. }
            | Self::NoSandbox(message)
            | Self::EngineFailed { message, .. }
            | Self::WorkerNotUp { message, .. }
            | Self::CoverageLost(message) => {
                message.insert_str(0, &format!("the run `{run}`: "));
            }
            Self::RecordLost { record, .. } => {
                record.insert_str(0, &format!("the run `{run}`: "));
            }
            Self::Busy { .. }
            | Self::Cancelled { .. }
            | Self::GenerateFailed(_)
            | Self::Stale(_) => {}
        }
        self
    }

    /// `change` of each text that can have words of a worker.
    pub fn each_text(mut self, change: impl Fn(&str) -> String) -> Self {
        match &mut self {
            Self::BuildFailed { message, tail, .. } | Self::WorkerNotUp { message, tail, .. } => {
                *message = change(message);
                *tail = change(tail);
            }
            Self::BadRequest(text)
            | Self::NoSandbox(text)
            | Self::EngineFailed { message: text, .. }
            | Self::CoverageLost(text)
            | Self::GenerateFailed(text)
            | Self::Stale(text) => *text = change(text),
            Self::RecordLost { .. } | Self::Busy { .. } | Self::Cancelled { .. } => {}
        }
        self
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "FX_BAD_REQUEST",
            Self::BuildFailed { .. } => "FX_BUILD_FAILED",
            Self::NoSandbox(_) => "FX_NO_SANDBOX",
            Self::EngineFailed { .. } => "FX_ENGINE_FAILED",
            Self::WorkerNotUp { .. } => "FX_WORKER_NOT_UP",
            Self::CoverageLost(_) => "FX_COVERAGE_LOST",
            Self::RecordLost { .. } => "FX_RECORD_LOST",
            Self::Busy { .. } => "FX_BUSY",
            Self::Cancelled { .. } => "OPERATION_CANCELLED",
            Self::GenerateFailed(_) => "FX_GENERATE_FAILED",
            Self::Stale(_) => "FX_STALE",
        }
    }

    pub fn bad(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    /// What the error carries beside its message, or None.
    pub fn data(&self) -> Option<Value> {
        match self {
            Self::BuildFailed { log, tail, .. } => Some(json!({ "log": log, "tail": tail })),
            Self::EngineFailed { log, .. } => Some(json!({ "log": log })),
            Self::WorkerNotUp { tail, refused, .. } => {
                Some(json!({ "tail": tail, "refused": refused }))
            }
            Self::RecordLost { record, count } => Some(json!({ "record": record, "count": count })),
            Self::Busy { path } => Some(json!({ "path": path })),
            Self::Cancelled { operation_id } => Some(json!({ "operation_id": operation_id })),
            Self::BadRequest(_)
            | Self::NoSandbox(_)
            | Self::CoverageLost(_)
            | Self::GenerateFailed(_)
            | Self::Stale(_) => None,
        }
    }

    /// The existing fx error wire shape: send the code and message.
    pub fn to_remote(&self) -> iii_sdk::Error {
        iii_sdk::Error::Remote {
            code: self.code().to_string(),
            message: self.to_string(),
            stacktrace: None,
            details: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_error_has_its_code() {
        let cases = [
            (FxError::bad("no path"), "FX_BAD_REQUEST"),
            (
                FxError::BuildFailed {
                    message: String::new(),
                    log: None,
                    tail: String::new(),
                },
                "FX_BUILD_FAILED",
            ),
            (FxError::NoSandbox(String::new()), "FX_NO_SANDBOX"),
            (
                FxError::EngineFailed {
                    message: String::new(),
                    log: None,
                },
                "FX_ENGINE_FAILED",
            ),
            (
                FxError::WorkerNotUp {
                    message: String::new(),
                    tail: String::new(),
                    refused: false,
                },
                "FX_WORKER_NOT_UP",
            ),
            (FxError::CoverageLost(String::new()), "FX_COVERAGE_LOST"),
            (
                FxError::RecordLost {
                    record: "engine::calls::events".into(),
                    count: 3,
                },
                "FX_RECORD_LOST",
            ),
            (
                FxError::Busy {
                    path: PathBuf::from("/w"),
                },
                "FX_BUSY",
            ),
            (
                FxError::Cancelled {
                    operation_id: "op-1".into(),
                },
                "OPERATION_CANCELLED",
            ),
            (FxError::GenerateFailed(String::new()), "FX_GENERATE_FAILED"),
            (FxError::Stale(String::new()), "FX_STALE"),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            match error.to_remote() {
                iii_sdk::Error::Remote {
                    code: sent,
                    message,
                    ..
                } => {
                    assert_eq!(sent, code);
                    assert_eq!(message, error.to_string());
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_cancel_does_not_name_the_operation_in_its_message() {
        let error = FxError::Cancelled {
            operation_id: "op-7".into(),
        };
        assert_eq!(error.to_string(), "operation cancelled");
        assert_eq!(error.data(), Some(json!({ "operation_id": "op-7" })));
    }

    #[test]
    fn a_build_error_keeps_its_code() {
        let error = |kind| BuildError {
            kind,
            message: "m".into(),
            log: Some(PathBuf::from("/t/logs/build-a.log")),
            tail: "error[E0425]".into(),
        };
        let codes: Vec<&str> = [
            BuildErrorKind::NoGuest,
            BuildErrorKind::Worker,
            BuildErrorKind::Tools,
            BuildErrorKind::Failed,
        ]
        .into_iter()
        .map(|kind| FxError::from(error(kind)).code())
        .collect();
        assert_eq!(
            codes,
            [
                "FX_NO_SANDBOX",
                "FX_BAD_REQUEST",
                "FX_BUILD_FAILED",
                "FX_BUILD_FAILED"
            ]
        );
        assert_eq!(
            FxError::from(error(BuildErrorKind::Failed)).to_string(),
            "m\nIts log, /t/logs/build-a.log:\nerror[E0425]"
        );
    }

    #[test]
    fn a_driver_error_keeps_its_code() {
        let error = FxError::from(RunError::Fx(FxError::CoverageLost("lost".into())));
        assert_eq!(
            (error.code(), error.to_string().as_str()),
            ("FX_COVERAGE_LOST", "lost")
        );
        let not_up = FxError::WorkerNotUp {
            message: "not up.".into(),
            tail: "panic".into(),
            refused: false,
        };
        assert_eq!(not_up.to_string(), "not up.\nIts log:\npanic");
    }
}
