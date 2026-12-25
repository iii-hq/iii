// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

/// The coverage of one snapshot. Its JSON is the JSON of the summaries of
/// validate.py: `{"last": {file: [line]}, "total": {file: FileTotal}}`. The
/// files are relative to the worker root. The maps are sorted by file name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The lines that ran since the last snapshot, sorted.
    pub last: Ran,
    /// The coverage since the start.
    pub total: BTreeMap<String, FileTotal>,
    /// Rust, JavaScript and TypeScript: the calls on the lines of `last` that did not run since the
    /// last snapshot, sorted.
    #[serde(skip)]
    pub not_called: NotRun,
}

/// The calls that did not run, of each file.
pub type NotRun = BTreeMap<String, Vec<NotCalled>>;

/// The lines that ran, sorted, by file.
pub type Ran = BTreeMap<String, Vec<u32>>;

/// Adds the lines of `more`.
pub(crate) fn add_lines(all: &mut Ran, more: Ran) {
    for (file, lines) in more {
        let known = all.entry(file).or_default();
        known.extend(lines);
        known.sort_unstable();
        known.dedup();
    }
}

/// The lines with a count above zero.
pub(crate) fn that_ran(lines: &Lines) -> Ran {
    let ran = |lines: &BTreeMap<u32, Vec<u64>>| {
        let ran = lines
            .iter()
            .filter(|(_, counts)| counts.iter().max().is_some_and(|&c| c > 0));
        ran.map(|(&n, _)| n).collect()
    };
    let files = lines.iter();
    files
        .map(|(file, lines)| (file.clone(), ran(lines)))
        .collect()
}

/// The coverage of one file since the start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTotal {
    /// The lines of code.
    pub lines: u32,
    /// The lines that ran in full.
    pub ran: u32,
    /// The lines that ran in part, as an `if` whose block did not run: `[line, text]`, sorted.
    pub partly: Vec<(u32, String)>,
    /// The lines that did not run: `[line, text]`, sorted.
    pub not_run: Vec<(u32, String)>,
    /// Rust, JavaScript and TypeScript: the calls that did not run, also on a line that did, sorted.
    #[serde(skip)]
    pub not_called: Vec<NotCalled>,
    /// Rust: the lines with code that has no count, as the body of an `async fn` with
    /// `#[instrument]`. They are in `not_run`, and nobody knows if one of them ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_count: Vec<u32>,
}

/// The most characters of [`NotCalled::text`].
const LONGEST: usize = 200;

/// A call that did not run (see [`iii_fx_scan::calls`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotCalled {
    pub line: u32,
    /// In bytes, from 1.
    pub column: u32,
    pub name: String,
    /// Its line. The calls of a file share it: a bundle can have 100,000 calls on one line.
    pub code: Arc<str>,
}

impl NotCalled {
    /// The text of its line; of a long line, the part around the call.
    pub fn text(&self) -> &str {
        let code = py_strip(&self.code);
        if code.chars().nth(LONGEST).is_none() {
            return code;
        }
        let at = (self.column as usize).saturating_sub(1);
        let (before, after) = self.code.split_at_checked(at).unwrap_or((&self.code, ""));
        let half = LONGEST / 2;
        let from = before.char_indices().rev().nth(half - 1);
        let to = after.char_indices().nth(half);
        let from = from.map_or(0, |(at, _)| at);
        let to = before.len() + to.map_or(after.len(), |(at, _)| at);
        py_strip(&self.code[from..to])
    }
}

impl FileTotal {
    /// The run does not say of each line if it ran: a loader gave the tool another text than the
    /// one of the file.
    pub fn unknown(&self) -> bool {
        self.lines as usize > self.ran as usize + self.partly.len() + self.not_run.len()
    }

    /// Whether no part of the line is known as one that did not run.
    pub fn ran_in_full(&self, line: u32) -> bool {
        let none =
            |lines: &[(u32, String)]| lines.binary_search_by_key(&line, |(n, _)| *n).is_err();
        let calls = self
            .not_called
            .binary_search_by_key(&line, |call| call.line);
        none(&self.partly) && none(&self.not_run) && calls.is_err()
    }
}

/// The counts of each line of each file: `{file: {line: [count]}}`. A line has
/// one count for each block or segment on it.
pub type Lines = BTreeMap<String, BTreeMap<u32, Vec<u64>>>;

/// A line that is no code: a comment, or only closing brackets. Stars start a
/// line of a block comment only before white space, `/` or the end: `*p = 1`
/// is code (validate.py skips it).
static SKIP_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(//|/\*|\*+(\s|/|$)|#)|^[\])};,]+$").expect("SKIP_LINE"));

/// The block comments at the start of a line that end on it: code can follow
/// them, as in `/* c8 ignore next */ save()`.
static COMMENTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((/\*|\*+\s).*?\*/\s*|\*+/\s*)+").expect("COMMENTS"));

/// The effect types of a worker (fx.ts, fx.py, fx/fx.go, src/fx.rs) and the
/// generated bindings, as the demo had them: validate.py left them out by name.
/// The check does not: a worker can have code of its own with such a name.
static FX_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)(fx|workers)(/|\.\w+$)").expect("FX_FILE"));

/// True when a stripped line of source is no code (`SKIP_LINE` of validate.py).
/// Code after a comment on its line is code (validate.py skips it).
pub fn skip_line(code: &str) -> bool {
    let code = &code[COMMENTS.find(code).map_or(0, |comments| comments.end())..];
    code.is_empty() || SKIP_LINE.is_match(code)
}

/// For each line of a source file: it is no code (see [`skip_line`]). A line that starts with `* `
/// is a comment only in a `/* .. */` that is open: `* (if all { save() } else { 1 })` is the rest
/// of a product.
pub fn no_code<S: AsRef<str>>(lines: &[S]) -> Vec<bool> {
    let mut is_open = false;
    let of_line = |line: &S| {
        let code = py_strip(line.as_ref());
        let is_star = code.trim_start_matches('*').starts_with(is_py_space);
        let is_product = !is_open && is_star && code.starts_with('*');
        let rest = match (is_open, code.find("*/")) {
            (true, None) => "",
            (true, Some(end)) => &code[end + 2..],
            (false, _) => code,
        };
        let rest = py_strip(rest);
        let after = &rest[COMMENTS.find(rest).map_or(0, |comments| comments.end())..];
        is_open = match is_open && !code.contains("*/") {
            true => true,
            false => after.starts_with("/*"),
        };
        code.is_empty() || !is_product && skip_line(code)
    };
    lines.iter().map(of_line).collect()
}

/// True when a file is of the effect types or of the generated bindings.
pub fn is_fx_file(file: &str) -> bool {
    FX_FILE.is_match(file)
}

/// The snapshot without the files of the effect types and of the bindings.
pub fn without_fx(snapshot: Option<Snapshot>) -> Option<Snapshot> {
    snapshot.map(|mut snapshot| {
        snapshot.last.retain(|file, _| !is_fx_file(file));
        snapshot.total.retain(|file, _| !is_fx_file(file));
        snapshot
    })
}

/// The lines of a source file as rustc and Go count them: a `\r` alone ends no line.
pub fn source_lines(text: &str) -> Vec<String> {
    let lines = text.split('\n');
    let lines = lines.map(|line| line.strip_suffix('\r').unwrap_or(line));
    lines.map(str::to_string).collect()
}

/// Classifies each line of a Go or LLVM coverage (`HostCoverage.result` of
/// validate.py). `source_of` gives the lines of a file of `total`.
///
/// A line ran when each count on it is above zero, it ran in part when some
/// are, and it did not run when none is. The lines that are no code are not
/// in the totals. `last` has each line with a count above zero.
pub fn result<F>(last: &Lines, total: &Lines, mut source_of: F) -> Snapshot
where
    F: FnMut(&str) -> Vec<String>,
{
    let mut out = Snapshot {
        last: that_ran(last),
        ..Snapshot::default()
    };
    for (file, lines) in total {
        let text = source_of(file);
        let no_code = no_code(&text);
        let mut file_total = FileTotal::default();
        for (&n, counts) in lines {
            let at = (n as usize).checked_sub(1);
            let line = at.and_then(|at| text.get(at).filter(|_| !no_code[at]));
            let Some(code) = line.map(|line| py_strip(line)) else {
                continue;
            };
            let low = counts.iter().copied().min().unwrap_or(0);
            let high = counts.iter().copied().max().unwrap_or(0);
            file_total.lines += 1;
            if low > 0 {
                file_total.ran += 1;
            } else if high > 0 {
                file_total.partly.push((n, code.to_string()));
            } else {
                file_total.not_run.push((n, code.to_string()));
            }
        }
        out.total.insert(file.clone(), file_total);
    }
    out
}

/// A whitespace character for Python's `str.strip()`: the Unicode white space,
/// and the separators U+001C to U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `str.strip()`.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

/// A line boundary for Python's `str.splitlines()`.
fn is_py_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Python's `str.splitlines()`: `\r\n` is one break, and there is no empty
/// line after a last break.
pub(crate) fn py_splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if is_py_line_break(c) {
            out.push(&text[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && chars.next_if(|&(_, next)| next == '\n').is_some() {
                start += 1;
            }
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_line_is_comments_and_closing_brackets() {
        for code in [
            "// a comment",
            "/* block",
            "* inside a block",
            "*\tinside a block",
            "*",
            "*/",
            "**/",
            "***",
            "/* a comment */",
            "/* one */ /* two */ // three",
            "* the end */ }",
            "# python",
            "}",
            "})",
            "});",
            "],",
            ")",
            ";",
            ",",
        ] {
            assert!(skip_line(code), "{code}");
        }
        for code in [
            "let x = 1;",
            "} else {",
            "return x",
            "x // a comment after code",
            "/* c8 ignore next */ save()",
            "* the end */ save()",
            "*/ save()",
            "*p = 1",
            "*x += 1;",
            "**kwargs,",
            "*items() {",
            "}x",
            "fn a() {",
            "{",
            "\"#\"",
        ] {
            assert!(!skip_line(code), "{code}");
        }
    }

    #[test]
    fn fx_file_is_the_effect_types_and_the_bindings() {
        for file in [
            "fx.ts",
            "fx.py",
            "src/fx.rs",
            "fx/fx.go",
            "fx/mod.go",
            "workers/orders.ts",
            "src/workers/mod.rs",
            "workers.py",
        ] {
            assert!(is_fx_file(file), "{file}");
        }
        for file in [
            "main.ts",
            "src/effects.rs",
            "fxx.ts",
            "myfx.py",
            "fx",
            "src/fx",
            "workers",
            "fx.d.ts",
        ] {
            assert!(!is_fx_file(file), "{file}");
        }
    }

    #[test]
    fn without_fx_drops_the_fx_files_of_both_parts() {
        let mut snapshot = Snapshot::default();
        for file in ["main.ts", "fx.ts", "workers/a.ts"] {
            snapshot.last.insert(file.into(), vec![1]);
            snapshot.total.insert(file.into(), FileTotal::default());
        }
        let kept = without_fx(Some(snapshot)).unwrap();
        assert_eq!(kept.last.keys().collect::<Vec<_>>(), ["main.ts"]);
        assert_eq!(kept.total.keys().collect::<Vec<_>>(), ["main.ts"]);
        assert_eq!(without_fx(None), None);
    }

    #[test]
    fn result_classifies_each_line() {
        let source = [
            "fn a() {",         // 1: ran
            "    if x { y() }", // 2: partly
            "    // comment",   // 3: no code
            "    z()",          // 4: not run
            "}",                // 5: no code
            "",                 // 6: empty
        ];
        let lines = |pairs: &[(u32, &[u64])]| -> Lines {
            let mut file = BTreeMap::new();
            for (n, counts) in pairs {
                file.insert(*n, counts.to_vec());
            }
            BTreeMap::from([("src/main.rs".to_string(), file)])
        };
        let last = lines(&[(1, &[1]), (2, &[1, 0]), (4, &[0]), (5, &[1])]);
        let total = lines(&[
            (1, &[2]),
            (2, &[2, 0]),
            (3, &[2]),
            (4, &[0]),
            (5, &[2]),
            (6, &[2]),
            (9, &[1]),
        ]);
        let snapshot = result(&last, &total, |file| {
            assert_eq!(file, "src/main.rs");
            source.iter().map(|s| s.to_string()).collect()
        });
        assert_eq!(snapshot.last["src/main.rs"], [1, 2, 5]);
        let total = &snapshot.total["src/main.rs"];
        assert_eq!(total.lines, 3);
        assert_eq!(total.ran, 1);
        assert_eq!(total.partly, [(2, "if x { y() }".to_string())]);
        assert_eq!(total.not_run, [(4, "z()".to_string())]);
    }

    /// A bundle has all its code on one line, so its start says nothing of the call.
    #[test]
    fn the_text_of_a_call_is_the_part_of_a_long_line_around_it() {
        let text = |code: &str, at: usize| {
            let call = NotCalled {
                line: 1,
                column: at as u32 + 1,
                name: "save".into(),
                code: code.into(),
            };
            call.text().to_string()
        };
        assert_eq!(text("  x || save(1); ", 7), "x || save(1);");
        let short = format!("{}save(1)", "x".repeat(193));
        assert_eq!(text(&short, 193), short);
        let wide = "\u{1f600}".repeat(1000);
        let around = |before: usize, after: usize| {
            let part = |n: usize| "\u{1f600}".repeat(n);
            format!("{}save(1){}", part(before), part(after))
        };
        let line =
            |before: &str, after: &str| text(&format!("{before}save(1){after}"), before.len());
        assert_eq!(line(&wide, &wide), around(100, 93));
        assert_eq!(line("", &wide), around(0, 93));
        assert_eq!(line(&wide, ""), around(100, 0));
        // A place that the text does not have.
        assert_eq!(text(&wide, 4001).chars().count(), 100);
        assert_eq!(text(&wide, 2).chars().count(), 100);
    }

    #[test]
    fn result_counts_a_line_that_starts_with_a_dereference() {
        let source = [
            "func set(p *int) {",
            "\t*p = 1",
            "\t/*",
            "\t * note",
            "\t */",
            "}",
        ];
        let file = BTreeMap::from([
            (1, vec![1]),
            (2, vec![0]),
            (3, vec![0]),
            (4, vec![0]),
            (5, vec![0]),
        ]);
        let lines = Lines::from([("a.go".to_string(), file)]);
        let snapshot = result(&lines, &lines, |_| {
            source.iter().map(|s| s.to_string()).collect()
        });
        let total = &snapshot.total["a.go"];
        assert_eq!(total.lines, 2);
        assert_eq!(total.not_run, [(2, "*p = 1".to_string())]);
    }

    #[test]
    fn a_star_is_a_comment_only_in_an_open_comment() {
        let lines = |text: &str| {
            let lines = source_lines(text);
            let no_code = no_code(&lines);
            let code = lines.into_iter().zip(no_code).filter(|(_, no)| !no);
            code.map(|(line, _)| line.trim().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines("let size = width\n    * (if all { save() } else { 1 })\n    * 2;\n"),
            [
                "let size = width",
                "* (if all { save() } else { 1 })",
                "* 2;"
            ]
        );
        assert_eq!(
            lines("/**\n * a note\n *\n * its end */\nlet a = b\n    * c;\n"),
            ["let a = b", "* c;"]
        );
        assert_eq!(
            lines("/* one */ /* two\n * three\n */ save()\n    * c\n"),
            ["*/ save()", "* c"]
        );
        assert_eq!(
            lines("let all = \"src/*\"\n    * c;\n// src/*\n    * d;\n"),
            ["let all = \"src/*\"", "* c;", "* d;"]
        );
        assert_eq!(lines("/* one */\n    * c\n"), ["* c"]);
        // Text in a comment with no star is as before.
        assert_eq!(lines("/*\nsave()\n * a note\n */\n"), ["save()"]);
    }

    #[test]
    fn result_keeps_a_file_with_no_line_that_ran() {
        let mut lines = Lines::new();
        lines.insert("a.go".into(), BTreeMap::from([(1, vec![0])]));
        let snapshot = result(&lines, &lines, |_| vec!["x := 1".into()]);
        assert_eq!(snapshot.last["a.go"], Vec::<u32>::new());
        assert_eq!(snapshot.total["a.go"].not_run, [(1, "x := 1".to_string())]);
        // A file with no source has no line of code.
        let snapshot = result(&lines, &lines, |_| Vec::new());
        assert_eq!(snapshot.total["a.go"], FileTotal::default());
    }

    #[test]
    fn snapshot_json_has_the_keys_of_validate_py() {
        let snapshot = Snapshot {
            last: BTreeMap::from([("a.py".into(), vec![1, 3])]),
            total: BTreeMap::from([(
                "a.py".into(),
                FileTotal {
                    lines: 3,
                    ran: 1,
                    partly: vec![(2, "if x:".into())],
                    not_run: vec![(4, "y()".into())],
                    ..FileTotal::default()
                },
            )]),
            ..Snapshot::default()
        };
        let text = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(
            text,
            r#"{"last":{"a.py":[1,3]},"total":{"a.py":{"lines":3,"ran":1,"partly":[[2,"if x:"]],"not_run":[[4,"y()"]]}}}"#
        );
        assert_eq!(serde_json::from_str::<Snapshot>(&text).unwrap(), snapshot);
    }

    #[test]
    fn source_lines_end_at_a_line_feed() {
        assert_eq!(source_lines("a\r\nb\rc\n"), ["a", "b\rc", ""]);
        assert_eq!(source_lines(""), [""]);
    }

    #[test]
    fn python_splitlines() {
        assert_eq!(py_splitlines("a\nb\n"), ["a", "b"]);
        assert_eq!(py_splitlines("a\r\n\nb"), ["a", "", "b"]);
        assert_eq!(py_splitlines("a\rb\u{2029}c"), ["a", "b", "c"]);
        assert!(py_splitlines("").is_empty());
        assert_eq!(py_splitlines("\n"), [""]);
    }

    #[test]
    fn python_strip_and_last_line() {
        // Python's `text.strip().splitlines()[-1]`.
        let py_last_line = |text| py_splitlines(py_strip(text)).pop();
        assert_eq!(py_strip("\u{1c} \tx y\r\n\u{1f}"), "x y");
        assert_eq!(py_strip("\u{feff}x"), "\u{feff}x");
        assert_eq!(py_last_line("noise\n{\"a\":1}\n"), Some("{\"a\":1}"));
        assert_eq!(py_last_line("a\r\nb\r\n"), Some("b"));
        assert_eq!(py_last_line("a\u{2028}b"), Some("b"));
        assert_eq!(py_last_line("one"), Some("one"));
        assert_eq!(py_last_line(" \n\t"), None);
        assert_eq!(py_last_line(""), None);
    }
}
