// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Where `iii cloud` writes: progress and results on stdout (on stderr with `--json`, whose JSON is
//! stdout's alone), a failure on stderr, colours only on a terminal, and the line of a failure as a
//! GitHub Actions `::error::` annotation when it runs in one.

use std::io::{IsTerminal, Write};

use serde_json::Value;

#[derive(Clone, Copy)]
pub enum Paint {
    Red,
    Green,
    Yellow,
    Cyan,
    Dim,
    Bold,
}

pub struct Out {
    json: bool,
    /// Colours in the progress lines (stdout, or stderr with `--json`).
    color: bool,
    /// Colours on stderr.
    err_color: bool,
    github: bool,
    /// What [`Out::json`] printed, for a test to read.
    #[cfg(test)]
    pub printed: std::sync::Mutex<Vec<Value>>,
    /// The lines [`Out::line`] printed, for a test to read.
    #[cfg(test)]
    pub lines: std::sync::Mutex<Vec<String>>,
}

impl Out {
    pub fn from_env(json: bool) -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb");
        // A Windows console may not take ANSI sequences: no colour there.
        let may = !no_color && !dumb && !cfg!(windows);
        let err_color = may && std::io::stderr().is_terminal();
        Self {
            json,
            color: if json {
                err_color
            } else {
                may && std::io::stdout().is_terminal()
            },
            err_color,
            github: std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true"),
            #[cfg(test)]
            printed: Default::default(),
            #[cfg(test)]
            lines: Default::default(),
        }
    }

    /// One line for a person.
    pub fn line(&self, text: &str) {
        #[cfg(test)]
        self.lines.lock().unwrap().push(text.to_owned());
        if self.json {
            let _ = writeln!(std::io::stderr().lock(), "{text}");
        } else {
            let _ = writeln!(std::io::stdout().lock(), "{text}");
        }
    }

    /// The first line of a failure: `::error::` in GitHub Actions (shown as an annotation), else
    /// `error:`.
    fn failure_line(&self, text: &str) -> String {
        self.flagged(text, "error", "31")
    }

    /// `text` flagged as `kind` (`error`, `warning`): `::<kind>::` in GitHub Actions (shown as an
    /// annotation), else `<kind>:`, in `color` on a terminal.
    fn flagged(&self, text: &str, kind: &str, color: &str) -> String {
        if self.github {
            let escaped = text
                .replace('%', "%25")
                .replace('\r', "%0D")
                .replace('\n', "%0A");
            format!("::{kind}::{escaped}")
        } else if self.err_color {
            format!("\x1b[{color}m{kind}:\x1b[0m {text}")
        } else {
            format!("{kind}: {text}")
        }
    }

    /// Something the command did that may not be what was meant, on stderr: `::warning::` in
    /// GitHub Actions, else `warning:`.
    pub fn warn(&self, text: &str) {
        let line = self.flagged(text, "warning", "33");
        #[cfg(test)]
        self.lines.lock().unwrap().push(line.clone());
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }

    /// Why the command did not succeed, on stderr, then the lines that say what to do.
    pub fn fail(&self, text: &str, then: &[String]) {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{}", self.failure_line(text));
        for line in then {
            let _ = writeln!(err, "{line}");
        }
    }

    /// The result for a program, with `--json` only.
    pub fn json(&self, value: &Value) {
        if !self.json {
            return;
        }
        #[cfg(test)]
        self.printed.lock().unwrap().push(value.clone());
        #[cfg(not(test))]
        let _ = writeln!(std::io::stdout().lock(), "{value}");
    }

    pub fn paint(&self, paint: Paint, text: &str) -> String {
        if !self.color {
            return text.to_owned();
        }
        let code = match paint {
            Paint::Red => "31",
            Paint::Green => "32",
            Paint::Yellow => "33",
            Paint::Cyan => "36",
            Paint::Dim => "2",
            Paint::Bold => "1",
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }

    /// No colour, no JSON, not in GitHub Actions, whatever the test runs in.
    #[cfg(test)]
    pub fn plain() -> Self {
        Self {
            json: false,
            color: false,
            err_color: false,
            github: false,
            printed: Default::default(),
            lines: Default::default(),
        }
    }

    /// [`Out::plain`] with `--json`: what it prints is kept in `printed`.
    #[cfg(test)]
    pub fn plain_json() -> Self {
        Self {
            json: true,
            ..Self::plain()
        }
    }
}

/// A value from outside (the API, a manifest, git) made safe for a human line: no control characters (escape
/// sequences, carriage returns, new lines), no invisible or bidirectional formatting characters, and nothing a CI
/// reads as a command (GitHub Actions' `::`, Azure Pipelines' `##`), so it can't rewrite the terminal or annotate
/// the run.
pub fn safe(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    for c in text.chars() {
        let invisible = matches!(
            c,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
        );
        if c.is_whitespace() && c.is_control() {
            clean.push(' ');
        } else if c.is_control() || invisible {
            clean.push('\u{fffd}');
        } else {
            clean.push(c);
        }
    }
    // Each pass splits every pair: `:::` becomes `: : :`.
    while clean.contains("::") || clean.contains("##") {
        clean = clean.replace("::", ": :").replace("##", "# #");
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_an_annotation_in_github_actions_and_one_line() {
        let github = Out {
            github: true,
            ..Out::plain()
        };
        assert_eq!(
            github.failure_line("50% done\r\nnext"),
            "::error::50%25 done%0D%0Anext"
        );
        assert_eq!(Out::plain().failure_line("it failed"), "error: it failed");
    }

    #[test]
    fn no_colour_off_a_terminal() {
        let out = Out::plain();
        assert_eq!(out.paint(Paint::Red, "failed"), "failed");
        let out = Out { color: true, ..out };
        assert_eq!(out.paint(Paint::Red, "failed"), "\x1b[31mfailed\x1b[0m");
    }

    #[test]
    fn outside_text_loses_control_characters_and_ci_commands() {
        assert_eq!(safe("a\x1b[31mb\r\nc"), "a\u{fffd}[31mb  c");
        assert_eq!(safe("::error::x ## y"), ": :error: :x # # y");
        assert_eq!(safe("a\u{202e}b"), "a\u{fffd}b");
        assert_eq!(safe("plain text"), "plain text");
    }
}
