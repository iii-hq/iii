// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// The coverage of one snapshot. Its JSON is the JSON of the summaries of
/// validate.py: `{"last": {file: [line]}, "total": {file: FileTotal}}`. The
/// files are relative to the worker root. The maps are sorted by file name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The lines that ran since the last snapshot, sorted.
    pub last: BTreeMap<String, Vec<u32>>,
    /// The coverage since the start.
    pub total: BTreeMap<String, FileTotal>,
}

/// The coverage of one file since the start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTotal {
    /// The lines of code.
    pub lines: u32,
    /// The lines that ran in full.
    pub ran: u32,
    /// The lines that ran in part, as an `if` whose block did not run: `[line, text]`.
    pub partly: Vec<(u32, String)>,
    /// The lines that did not run: `[line, text]`.
    pub not_run: Vec<(u32, String)>,
}

impl FileTotal {
    /// The run does not say of each line if it ran: a loader gave the tool another text than the
    /// one of the file.
    pub fn unknown(&self) -> bool {
        self.lines as usize > self.ran as usize + self.partly.len() + self.not_run.len()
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

/// The lines of a source file as Python reads them: `read_text()` turns `\r\n`
/// and `\r` into `\n`, then `split("\n")`.
pub fn source_lines(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(str::to_string)
        .collect()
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
    let mut out = Snapshot::default();
    for (file, lines) in last {
        let ran = lines
            .iter()
            .filter(|(_, counts)| counts.iter().max().is_some_and(|&c| c > 0))
            .map(|(&n, _)| n)
            .collect();
        out.last.insert(file.clone(), ran);
    }
    for (file, lines) in total {
        let text = source_of(file);
        let mut file_total = FileTotal::default();
        for (&n, counts) in lines {
            let code = match (n as usize).checked_sub(1).and_then(|i| text.get(i)) {
                Some(line) => py_strip(line),
                None => "",
            };
            if code.is_empty() || skip_line(code) {
                continue;
            }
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
                },
            )]),
        };
        let text = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(
            text,
            r#"{"last":{"a.py":[1,3]},"total":{"a.py":{"lines":3,"ran":1,"partly":[[2,"if x:"]],"not_run":[[4,"y()"]]}}}"#
        );
        assert_eq!(serde_json::from_str::<Snapshot>(&text).unwrap(), snapshot);
    }

    #[test]
    fn source_lines_reads_as_python() {
        assert_eq!(source_lines("a\r\nb\rc\n"), ["a", "b", "c", ""]);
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
