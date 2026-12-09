// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files of a worker folder that the scan reads.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use tree_sitter::{Language, Node, Parser, Tree};

use crate::lang::Lang;

/// The suffixes that the scan reads, and the language of each one. TypeScript
/// is `javascript`: the two share the shapes of the scan, each with its grammar.
pub const LANGUAGES: [(&str, &str); 7] = [
    (".js", "javascript"),
    (".mjs", "javascript"),
    (".cjs", "javascript"),
    (".ts", "javascript"),
    (".py", "python"),
    (".go", "go"),
    (".rs", "rust"),
];

/// The language and the grammar of a suffix (`.ts`), or None when the scan does not read it.
pub fn language_of(suffix: &str) -> Option<(&'static str, Language)> {
    let grammar = match suffix {
        ".js" | ".mjs" | ".cjs" => tree_sitter_javascript::LANGUAGE,
        ".ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        ".py" => tree_sitter_python::LANGUAGE,
        ".go" => tree_sitter_go::LANGUAGE,
        ".rs" => tree_sitter_rust::LANGUAGE,
        _ => return None,
    };
    let (_, language) = LANGUAGES.iter().find(|(s, _)| *s == suffix)?;
    Some((language, Language::new(grammar)))
}

/// A folder or a file of one of these names is not the worker's source.
const SKIP: [&str; 13] = [
    "node_modules",
    "target",
    ".git",
    ".venv",
    "__pycache__",
    "dist",
    "vendor",
    "tests",
    "test",
    "__tests__",
    "e2e",
    "benches",
    "examples",
];
const TEST_FILE: [&str; 8] = [
    ".test.ts",
    ".test.js",
    ".spec.ts",
    ".spec.js",
    "_test.go",
    "_test.py",
    "_tests.rs",
    "_test.rs",
];

/// A file of the worker that the scan reads, parsed.
pub struct Source {
    /// The path of the file.
    pub path: PathBuf,
    /// The path in the worker folder, as `src/main.rs`.
    pub name: String,
    /// The language of the file, from [`LANGUAGES`].
    pub language: &'static str,
    /// The bytes of the file.
    pub code: Vec<u8>,
    /// The parse tree of the file.
    pub tree: Tree,
}

impl Source {
    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    pub(crate) fn lang(&self) -> Lang {
        Lang::of(self.language)
    }
}

/// The first syntax error of `code` in the grammar of `suffix` (`.js`, `.ts`):
/// its line and column, from 1. None when the code parses with no error.
pub fn syntax_error(suffix: &str, code: &[u8]) -> Result<Option<(usize, usize)>> {
    let (_, grammar) =
        language_of(suffix).ok_or_else(|| anyhow!("no grammar reads `{suffix}` files"))?;
    let mut parser = Parser::new();
    parser
        .set_language(&grammar)
        .with_context(|| format!("the grammar of `{suffix}`"))?;
    let tree = parser
        .parse(code, None)
        .ok_or_else(|| anyhow!("tree-sitter did not parse the code"))?;
    let mut node = tree.root_node();
    if !node.has_error() {
        return Ok(None);
    }
    // Down to the first ERROR or MISSING node, through the nodes that hold one.
    while !node.is_error() && !node.is_missing() {
        let mut cursor = node.walk();
        let Some(next) = node
            .children(&mut cursor)
            .find(|child| child.has_error() || child.is_missing())
        else {
            break;
        };
        node = next;
    }
    let at = node.start_position();
    Ok(Some((at.row + 1, at.column + 1)))
}

/// `path.suffix` of Python: the part from the last dot, when the dot is not
/// the first or the last character of the name.
fn suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 && at < name.len() - 1 => &name[at..],
        _ => "",
    }
}

/// Every path under `folder`, as Python's `folder.rglob("*")` lists them: it does
/// not go into a link to a folder. The folders that the scan skips are not read.
/// A folder or an entry that it cannot read is an error, as a file is.
fn files_under(folder: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        fs::read_dir(folder).with_context(|| format!("read the folder {}", folder.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("read the folder {}", folder.display()))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry
            .file_type()
            .with_context(|| format!("read {}", path.display()))?;
        if kind.is_dir() {
            if !SKIP.contains(&name.as_str()) && !name.starts_with('.') {
                files_under(&path, out)?;
            }
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// The source files of a worker folder that the scan reads, in the order of their
/// paths: each file with a suffix of [`LANGUAGES`], without the tests, the hidden
/// files and folders, the dependencies, and the modules that the generator wrote.
pub fn sources(folder: &Path) -> Result<Vec<Source>> {
    // A folder that is not there has no sources, as in Python.
    match fs::metadata(folder) {
        Ok(meta) if meta.is_dir() => {}
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("read the folder {}", folder.display()));
        }
        _ => return Ok(Vec::new()),
    }
    let mut paths = Vec::new();
    files_under(folder, &mut paths)?;
    // Python sorts the paths by their parts, as `Path` does.
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let relative = path.strip_prefix(folder).unwrap_or(&path);
        let parts: Vec<String> = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        let file_name = parts.last().cloned().unwrap_or_default();
        if !path.is_file() || parts.iter().any(|part| SKIP.contains(&part.as_str())) {
            continue;
        }
        let Some((language, grammar)) = language_of(suffix(&file_name)) else {
            continue;
        };
        if file_name.starts_with("zz_iii_fx_")
            || TEST_FILE.iter().any(|end| file_name.ends_with(end))
            || file_name.starts_with("test_")
        {
            continue;
        }
        if parts.iter().any(|part| part.starts_with('.')) {
            continue; // a hidden file or folder: a temp copy of an editor, or the files of a tool
        }
        let code = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let start = code
            .iter()
            .position(|b| !b" \t\n\r\x0b\x0c".contains(b))
            .unwrap_or(code.len());
        if code[start..].starts_with(b"// iii:generated")
            || code[start..].starts_with(b"# iii:generated")
        {
            continue; // a module of bindings, which the generator wrote
        }
        let mut parser = Parser::new();
        parser
            .set_language(&grammar)
            .with_context(|| format!("the grammar of {}", path.display()))?;
        let tree = parser
            .parse(&code, None)
            .ok_or_else(|| anyhow!("tree-sitter did not parse {}", path.display()))?;
        out.push(Source {
            name: parts.join("/"),
            path,
            language,
            code,
            tree,
        });
    }
    Ok(out)
}

/// The files of a worker folder that the scan reads, each with its SHA-256:
/// `("src/main.rs", "sha256:9f86d0..")`, in the order of [`sources`] (by path
/// parts, as Python sorts them: `src/fx/mod.rs` before `src/fx-x.rs`).
pub fn source_files(folder: &Path) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for src in sources(folder)? {
        let digest = Sha256::digest(&src.code);
        let mut hex = String::with_capacity(7 + 64);
        hex.push_str("sha256:");
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        out.push((src.name, hex));
    }
    Ok(out)
}
