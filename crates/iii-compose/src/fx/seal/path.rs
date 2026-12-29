// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Paths of grants, as text with `/`: the sealed guest is POSIX on every host, and Windows
//! builds this crate too. A path resolves as the crate `worker-paths` does (spec section 7):
//! an absolute path stays, `~` and `~/…` start at `HOME`, any other starts at the compose
//! folder. The guest path of a grant is its host path, so the worker finds it where it looks.

use iii_sandbox_contract::RESERVED_GUEST_PATHS;

use super::diagnostic::DiagnosticCode;

/// The folders a relative path starts at.
pub(super) struct Base {
    pub compose_dir: String,
    home: Option<String>,
}

impl Base {
    /// `None` when the compose folder is not an absolute POSIX path. A `HOME` that is not
    /// absolute counts as no `HOME`.
    pub fn new(compose_dir: &str, home: Option<&str>) -> Option<Self> {
        Some(Self {
            compose_dir: normalize(compose_dir).ok()?,
            home: home.and_then(|home| normalize(home).ok()),
        })
    }

    /// The absolute, plain path of `value`.
    pub fn resolve(&self, value: &str) -> Result<String, DiagnosticCode> {
        if value.is_empty() {
            return Err(DiagnosticCode::ValueEmpty);
        }
        let joined = if value.starts_with('/') {
            value.to_string()
        } else if in_home(value) {
            // `worker-paths` reads `~/x` with no HOME as `<compose>/~/x`: refuse that instead.
            let home = self
                .home
                .as_deref()
                .ok_or(DiagnosticCode::PathRelativeHome)?;
            format!("{home}/{}", &value[1..])
        } else {
            format!("{}/{value}", self.compose_dir)
        };
        normalize(&joined)
    }
}

/// Whether a path starts at `HOME`: `~` or `~/…`.
pub(super) fn in_home(path: &str) -> bool {
    path == "~" || path.starts_with("~/")
}

/// `path` with no empty or `.` part: `/a//b/./c/` is `/a/b/c`. A path that is not absolute, or
/// that has a NUL or a `..` part, is refused: the contract refuses them too, and it reads `\` as
/// a separator when it looks for `..`.
pub(super) fn normalize(path: &str) -> Result<String, DiagnosticCode> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(DiagnosticCode::PathInvalid);
    }
    if path.split(['/', '\\']).any(|part| part == "..") {
        return Err(DiagnosticCode::PathParent);
    }
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    Ok(format!("/{}", parts.join("/")))
}

/// A path that compose gives, in plain form: a relative one starts at `compose_dir`, and each
/// `..` part takes the part before it away. For the paths that a grant must keep clear of (the
/// protected paths and the library), so a `..` in them never hides them.
pub(super) fn fold(compose_dir: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{compose_dir}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// The reserved guest folder that `path` is at or under, or `/` for the root itself.
pub(super) fn reserved(path: &str) -> Option<&'static str> {
    if path == "/" {
        return Some("/");
    }
    RESERVED_GUEST_PATHS
        .iter()
        .find(|folder| at_or_under(path, folder))
        .copied()
}

/// Part by part: `/library` is not under `/lib`. Both paths are plain.
pub(super) fn at_or_under(path: &str, folder: &str) -> bool {
    folder == "/"
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// One path is at or under the other.
pub(super) fn overlap(a: &str, b: &str) -> bool {
    at_or_under(a, b) || at_or_under(b, a)
}

/// The parts of a plain path, to sort a folder before what is under it.
pub(super) fn parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
}
