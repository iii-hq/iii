// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a log line of Rust can do: `tracing::warn!(..)` runs the code that takes the logs.
//!
//! ```text
//! fmt().with_env_filter(filter).init()     a text of the process: the line does nothing else
//! fmt().with_writer(file).init()           each log line writes a file
//! layer().map_writer(|out| out.and(file))  the same
//! impl<S> Layer<S> for Audit { .. }        each log line runs this code
//! ```

use super::*;
use crate::lang::{Name, used};
use crate::source::in_test_code;

/// The traits of the code that takes a log.
const TRAITS: &str =
    "Filter FormatEvent FormatFields FormatTime Layer Log MakeWriter Subscriber Visit";
/// The names that send the logs to another place, or give each line to a closure.
const SETS: &str = "debug_fn map_event_format map_fmt_fields map_writer set_boxed_logger \
     set_global_default set_logger with_writer";
/// As `SETS`, for a usual name: only with a path of the logs, `tracing::subscriber::set_default(..)`.
const SETS_OF_LOGS: &str = "set_default";
/// The crates of the logs that send them to no place of their own.
const KNOWN: &str = "log tracing tracing_core tracing_opentelemetry tracing_subscriber";

/// What takes the logs of the worker.
pub(super) enum Logs<'a> {
    /// The code of the worker, or none: the terminal.
    Code(Vec<At<'a>>),
    /// The scan does not know what a log line does.
    Unknown,
}

impl<'a> Scanner<'a> {
    pub(super) fn logs(&self) -> Logs<'a> {
        let is_one_of = |all: &str, name: &str| all.split_whitespace().any(|one| one == name);
        let mut code = Vec::new();
        for (at, &root) in self.roots.iter().enumerate() {
            if self.langs[at] != Lang::Rust {
                continue;
            }
            for node in root.walk() {
                let is_unknown = match node.kind() {
                    "impl_item" => {
                        let Some(of) = node.field("trait") else {
                            continue;
                        };
                        let bare = match of.is(&["generic_type"]) {
                            true => of.field("type").unwrap_or(of),
                            false => of,
                        };
                        let written = last_part(&bare.text(), "::").to_string();
                        let name = self.trait_name(of).unwrap_or(written);
                        if !is_one_of(TRAITS, &name) || in_test_code(node) {
                            continue;
                        }
                        let parts = node.field("body").map(N::named).unwrap_or_default();
                        let methods = parts.iter().filter(|part| part.is(&["function_item"]));
                        code.extend(methods.map(|method| (at, *method)));
                        parts.iter().any(|part| part.is(&["macro_invocation"]))
                    }
                    "identifier" | "field_identifier" => {
                        let name = node.text();
                        is_one_of(SETS, &name)
                            || is_one_of(SETS_OF_LOGS, &name) && self.is_of_logs(node)
                            || self.is_log_crate(node, &name)
                    }
                    // `use tracing::subscriber::{set_default as keep}`
                    "use_declaration" => used(node).0.values().any(|path| {
                        let is_set = |last: &String| is_one_of(SETS_OF_LOGS, last);
                        path.last().is_some_and(is_set)
                            && path.first().is_some_and(|of| is_one_of(KNOWN, of))
                    }),
                    _ => false,
                };
                if is_unknown && !in_test_code(node) {
                    return Logs::Unknown;
                }
            }
        }
        Logs::Code(code)
    }

    /// A name with a path of `tracing` or `log`: written with it, or from a `use`.
    fn is_of_logs(&self, name: N<'a>) -> bool {
        let is_end = |up: &N<'a>| up.kind() == "scoped_identifier";
        let path = name.parent().filter(is_end).unwrap_or(name).text();
        let mut parts = path.split("::").map(str::trim);
        let first = parts.find(|part| !part.is_empty());
        let first = first.unwrap_or_default().to_string();
        let is_known = |of: &String| KNOWN.split_whitespace().any(|one| one == of);
        match self.shapes.renames.named(name, &first) {
            Name::Import(path, ..) => path.first().is_some_and(is_known),
            Name::Item => false,
            Name::Globs(globs) => {
                is_known(&first) || globs.iter().filter_map(|of| of.first()).any(is_known)
            }
        }
    }

    /// The first part of a path, with the name of a crate for logs that can send them somewhere.
    fn is_log_crate(&self, node: N<'a>, name: &str) -> bool {
        let Some(up) = node.parent().filter(|_| node.kind() == "identifier") else {
            return false;
        };
        let is_first = up.is(&[
            "scoped_identifier",
            "scoped_use_list",
            "scoped_type_identifier",
        ]) && up.field("path").is_some_and(|path| path.same(node))
            || up.is(&["use_declaration", "use_as_clause", "use_wildcard"]);
        let of_logs = ["fern", "log", "sentry", "tracing"];
        is_first
            && !starts_upper(name)
            && of_logs.iter().any(|word| name.contains(word))
            && !KNOWN.split_whitespace().any(|one| one == name)
            && !self.is_own_crate(name)
            && !self.modules.contains(name)
    }
}
