// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The one reader of `go.mod` and `go.work`, for the scan and for the copy that
//! `fx::check` builds. It cuts the text as the lexer of Go does
//! (`golang.org/x/mod/modfile`): a folder that Go reads and this reader does not
//! see is a leak.

use std::ops::Range;

/// A word of a line.
struct Token<'a> {
    /// With its quotes.
    text: &'a str,
    at: Range<usize>,
}

impl Token<'_> {
    /// The word with no quotes. None: Go reads an escape in it (`"\x2fetc"`).
    fn value(&self) -> Option<&str> {
        for quote in ['"', '`'] {
            if let Some(inner) = self.text.strip_prefix(quote) {
                let inner = inner.strip_suffix(quote).unwrap_or(inner);
                return (quote == '`' || !inner.contains('\\')).then_some(inner);
            }
        }
        Some(self.text)
    }
}

/// A line of the file: `require a v1`, or `a v1` in the block `require ( ... )`.
struct Line<'a> {
    /// From 1.
    number: usize,
    verb: &'a str,
    words: Vec<Token<'a>>,
}

/// The words of the line that starts at `start` of the file. No word: a comment.
fn words(line: &str, start: usize) -> Vec<Token<'_>> {
    let one = |c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',');
    let mut found = Vec::new();
    let mut at = 0;
    loop {
        let rest = &line[at..];
        let rest = rest.trim_start_matches([' ', '\t', '\r']);
        at = line.len() - rest.len();
        let Some(first) = rest.chars().next().filter(|_| !rest.starts_with("//")) else {
            return found;
        };
        let len = if one(first) {
            1
        } else if matches!(first, '"' | '`') {
            let mut escape = false;
            let end = rest[1..].find(|c: char| {
                let end = c == first && !escape;
                escape = c == '\\' && first == '"' && !escape;
                end
            });
            end.map_or(rest.len(), |end| end + 2)
        } else {
            let space = rest.find(|c: char| c.is_whitespace() || one(c));
            let comment = rest.find("//");
            let end = space.into_iter().chain(comment).min();
            // Go stops at another space, as a vertical tab.
            end.unwrap_or(rest.len()).max(first.len_utf8())
        };
        found.push(Token {
            text: &rest[..len],
            at: start + at..start + at + len,
        });
        at += len;
    }
}

fn lines(text: &str) -> Vec<Line<'_>> {
    let mut found = Vec::new();
    let mut block = None;
    let mut start = 0;
    for (index, line) in text.split('\n').enumerate() {
        let mut words = words(line, start);
        start += line.len() + 1;
        let Some((first, last)) = words.first().zip(words.last()) else {
            continue;
        };
        if block.is_some() && first.text == ")" {
            block = None;
            continue;
        }
        let verb = match block {
            Some(verb) => verb,
            None if words.len() > 1 && last.text == "(" => {
                block = Some(first.text);
                continue;
            }
            None => words.remove(0).text,
        };
        found.push(Line {
            number: index + 1,
            verb,
            words,
        });
    }
    found
}

/// A folder that a `replace` or a `use` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoFolder {
    /// The line of the manifest, from 1.
    pub line: usize,
    /// The module that a `replace` replaces. None for a `use`.
    pub module: Option<String>,
    /// From the folder of the manifest. None: it has a `\`, so the text is not the path that Go
    /// reads.
    pub path: Option<String>,
    /// Its place in the text, with its quotes.
    pub at: Range<usize>,
}

impl GoFolder {
    pub fn is_use(&self) -> bool {
        self.module.is_none()
    }

    /// As the manifest says it: `` `replace` => `../b` ``.
    pub(crate) fn what(&self, text: &str) -> String {
        let path = self.path.as_deref();
        let path = path.unwrap_or_else(|| text.get(self.at.clone()).unwrap_or_default());
        match self.is_use() {
            true => format!("`use` `{path}`"),
            false => format!("`replace` => `{path}`"),
        }
    }
}

/// The folders of the `replace` and `use` lines of the `go.mod` or the `go.work` in `text`, in the
/// order of the file.
pub fn go_folders(text: &str) -> Vec<GoFolder> {
    let folder = |line: Line| {
        let (module, path) = match line.verb {
            "use" => (None, line.words.first()?),
            "replace" => {
                let arrow = line.words.iter().position(|word| word.text == "=>")?;
                let module = line.words.first()?.value().unwrap_or_default();
                (Some(module.to_string()), line.words.get(arrow + 1)?)
            }
            _ => return None,
        };
        let value = path.value();
        if module.is_some() && value.is_some_and(|path| !is_folder(path)) {
            return None; // another module, with its version
        }
        let value = value.filter(|path| !path.contains('\\'));
        Some(GoFolder {
            line: line.number,
            module,
            path: value.map(str::to_string),
            at: path.at.clone(),
        })
    };
    lines(text).into_iter().filter_map(folder).collect()
}

/// `IsDirectoryPath` of Go, which knows the paths of each system, and `~/`, which Go refuses.
fn is_folder(path: &str) -> bool {
    let drive = path.as_bytes();
    matches!(path, "." | "..")
        || ["./", ".\\", "../", "..\\", "/", "\\", "~/"]
            .iter()
            .any(|start| path.starts_with(start))
        || drive.len() >= 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':'
}

/// The name of the module of a `go.mod`.
pub(crate) fn go_module(text: &str) -> Option<String> {
    let line = lines(text).into_iter().find(|line| line.verb == "module")?;
    line.words.first()?.value().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(text: &str) -> Vec<(usize, String)> {
        let path = |folder: GoFolder| (folder.line, folder.path.unwrap_or("?".into()));
        go_folders(text).into_iter().map(path).collect()
    }

    #[test]
    fn the_folders_are_the_ones_that_go_reads() {
        let text = "module x.dev/w // a comment\n\
            replace a => ../a // a fork\r\n\
            replace b v1.0.0 => \"../with space\"\n\
            replace(\n\tc => /abs//comment\n\n\t// d => ../d\n\te => e.dev/x v1.0.0\n\tf => ..\n)\n\
            exclude ()\n\
            replace g => c:x\n\
            exclude (\n\treplace h => ../h\n) // the end\n\
            use ./i\nuse (\n\tj\n\t.\n)\n\
            replace \"k\" => \"/k\"\n\
            replace l=>/l\n\
            replacement m => ../m\n";
        let found = paths(text);
        let found: Vec<(usize, &str)> = found.iter().map(|(n, path)| (*n, &**path)).collect();
        assert_eq!(
            found,
            [
                (2, "../a"),
                (3, "../with space"),
                (5, "/abs"),
                (9, ".."),
                (12, "c:x"),
                (16, "./i"),
                (18, "j"),
                (19, "."),
                (21, "/k"),
            ]
        );
        for folder in go_folders(text) {
            let path = folder.path.expect("a path");
            assert_eq!(text[folder.at].trim_matches('"'), path);
        }
        assert_eq!(go_module(text).as_deref(), Some("x.dev/w"));
    }

    #[test]
    fn a_path_with_a_backslash_is_not_read() {
        for path in [
            r#""\x2fetc""#,
            r#""/a\"b""#,
            r#""\u002e./a""#,
            r"..\a",
            r"\a",
            r"`..\a`",
        ] {
            assert_eq!(paths(&format!("replace a => {path}\n")), [(1, "?".into())]);
            assert_eq!(paths(&format!("use {path} // c\n")), [(1, "?".into())]);
        }
        let text = "replace a => \"\\x2fa // b\" // c\nreplace b => ../b\n";
        assert_eq!(paths(text), [(1, "?".into()), (2, "../b".into())]);
        assert_eq!(
            go_folders(text)[0].what(text),
            "`replace` => `\"\\x2fa // b\"`"
        );
    }
}
