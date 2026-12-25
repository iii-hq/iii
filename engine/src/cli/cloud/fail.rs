// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! How the commands that run on this machine (`package`, `unpack`) end early: an exit code, a code that
//! the tests and the JSON name, what happened and what to do about it.

use super::CliError;
use super::out::safe;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Done.
    Done = 0,
    /// Failed: a folder or file that can't be read or written, a package that can't be restored.
    Failed = 1,
    /// Bad usage.
    Usage = 2,
    /// Needs a person's review: a path that may hold a secret.
    Action = 3,
}

#[derive(Debug)]
pub struct Fail {
    pub exit: Exit,
    /// What the tests name; the person reads `message` and `fix`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub code: String,
    pub message: String,
    pub fix: Option<String>,
}

impl Fail {
    pub fn new(exit: Exit, code: &str, message: impl Into<String>, fix: Option<&str>) -> Self {
        Self {
            exit,
            code: code.to_owned(),
            message: message.into(),
            fix: fix.map(str::to_owned),
        }
    }
}

impl From<Fail> for CliError {
    /// The message, then the fix, on one line a terminal can take.
    fn from(fail: Fail) -> Self {
        let message = safe(&fail.message);
        Self {
            code: fail.exit as i32,
            message: match &fail.fix {
                Some(fix) => format!("{message} {}", safe(fix)),
                None => message,
            },
        }
    }
}
