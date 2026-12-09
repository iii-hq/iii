// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The errors of `fx::check`. Each one has a stable code, as compose errors
//! have (see [`crate::error::ComposeError::code`]): `iii call` shows it, and a
//! tool matches on it.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::build::{BuildError, BuildErrorKind};
use super::json::Obj;
use super::run::RunError;

#[derive(Debug, thiserror::Error)]
pub enum FxError {
    /// The check found errors. No `interface.json` is written.
    #[error("{}", failed_text(errors, warnings, logs.as_deref()))]
    CheckFailed {
        errors: Vec<String>,
        warnings: Vec<String>,
        list: Box<Obj>,
        /// The logs of the live check, kept.
        logs: Option<PathBuf>,
    },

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
}

fn failed_text(errors: &[String], warnings: &[String], logs: Option<&Path>) -> String {
    let count = |n: usize, what: &str| match n {
        1 => format!("1 {what}"),
        n => format!("{n} {what}s"),
    };
    let mut text = format!(
        "the check found {} and {}",
        count(errors.len(), "error"),
        count(warnings.len(), "warning")
    );
    for error in errors {
        text.push_str("\n- ");
        text.push_str(error);
    }
    if let Some(logs) = logs {
        text.push_str(&format!(
            "\nThe logs of the check are in {}.",
            logs.display()
        ));
    }
    text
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
    pub fn code(&self) -> &'static str {
        match self {
            Self::CheckFailed { .. } => "FX_CHECK_FAILED",
            Self::BadRequest(_) => "FX_BAD_REQUEST",
            Self::BuildFailed { .. } => "FX_BUILD_FAILED",
            Self::NoSandbox(_) => "FX_NO_SANDBOX",
            Self::EngineFailed { .. } => "FX_ENGINE_FAILED",
            Self::WorkerNotUp { .. } => "FX_WORKER_NOT_UP",
            Self::CoverageLost(_) => "FX_COVERAGE_LOST",
            Self::RecordLost { .. } => "FX_RECORD_LOST",
            Self::Busy { .. } => "FX_BUSY",
            Self::Cancelled { .. } => "OPERATION_CANCELLED",
        }
    }

    pub fn bad(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    /// What the error carries beside its message, or None.
    pub fn data(&self) -> Option<Value> {
        match self {
            Self::CheckFailed {
                errors,
                warnings,
                list,
                logs,
            } => {
                Some(json!({ "errors": errors, "warnings": warnings, "list": list, "logs": logs }))
            }
            Self::BuildFailed { log, tail, .. } => Some(json!({ "log": log, "tail": tail })),
            Self::EngineFailed { log, .. } => Some(json!({ "log": log })),
            Self::WorkerNotUp { tail, refused, .. } => {
                Some(json!({ "tail": tail, "refused": refused }))
            }
            Self::RecordLost { record, count } => Some(json!({ "record": record, "count": count })),
            Self::Busy { path } => Some(json!({ "path": path })),
            Self::Cancelled { operation_id } => Some(json!({ "operation_id": operation_id })),
            Self::BadRequest(_) | Self::NoSandbox(_) | Self::CoverageLost(_) => None,
        }
    }

    /// The error as the SDK sends it: its code and its message. The wire
    /// error has no field for [`FxError::data`].
    pub fn to_remote(&self) -> iii_sdk::Error {
        iii_sdk::Error::Remote {
            code: self.code().to_string(),
            message: self.to_string(),
            stacktrace: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_error_has_its_code() {
        let cases = [
            (
                FxError::CheckFailed {
                    errors: vec![],
                    warnings: vec![],
                    list: Box::default(),
                    logs: None,
                },
                "FX_CHECK_FAILED",
            ),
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
    fn a_failed_check_lists_its_errors_in_the_message_and_the_data() {
        let error = FxError::CheckFailed {
            errors: vec!["a".into(), "b".into()],
            warnings: vec!["w".into()],
            list: Box::default(),
            logs: None,
        };
        assert_eq!(
            error.to_string(),
            "the check found 2 errors and 1 warning\n- a\n- b"
        );
        assert_eq!(
            error.data(),
            Some(json!({ "errors": ["a", "b"], "warnings": ["w"], "list": {}, "logs": null }))
        );
        // A live check keeps its logs, and says where.
        let error = FxError::CheckFailed {
            errors: vec!["a".into()],
            warnings: vec![],
            list: Box::default(),
            logs: Some(PathBuf::from("/t/logs")),
        };
        assert_eq!(
            error.to_string(),
            "the check found 1 error and 0 warnings\n- a\nThe logs of the check are in /t/logs."
        );
        assert_eq!(error.data().expect("data")["logs"], json!("/t/logs"));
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
