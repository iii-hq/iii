// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files of a worker folder that the scan reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use tree_sitter::{Language, Node, Parser, Tree};

use crate::deps::Dependency;
use crate::lang::Lang;
use crate::tree::{N, text};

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
pub(crate) const SKIP: [&str; 13] = [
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

/// A file that the generator wrote: its text starts with `// iii:generated`
/// or `# iii:generated`.
pub(crate) fn generated(code: &[u8]) -> bool {
    let start = code
        .iter()
        .position(|b| !b" \t\n\r\x0b\x0c".contains(b))
        .unwrap_or(code.len());
    code[start..].starts_with(b"// iii:generated") || code[start..].starts_with(b"# iii:generated")
}

/// Every path under `folder`, as Python's `folder.rglob("*")` lists them: it does
/// not go into a link to a folder. The folders that the scan skips are not read.
/// A folder or an entry that it cannot read is an error, as a file is. A
/// folder below `folder` with a file of `packages` (another package) is not read.
fn files_under(folder: &Path, packages: &[&str], out: &mut Vec<PathBuf>) -> Result<()> {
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
            if !SKIP.contains(&name.as_str())
                && !name.starts_with('.')
                && !packages.iter().any(|file| path.join(file).exists())
            {
                files_under(&path, packages, out)?;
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
    read_sources(folder, &[], &|_, _| true)
}

/// The files of a local dependency that the scan reads, as [`sources`] lists
/// them, each named from the worker folder: `../crates/x/src/lib.rs`. Only
/// the files of its language. Not a package in a folder of it, a file whose
/// real path is out of the repository of the worker (a link), and, of Rust,
/// its build script and its binaries (`build.rs`, `src/main.rs`, `src/bin/`,
/// and the ones that its Cargo.toml names), of Python its `setup.py`: they do
/// not run in the worker, or the scan does not read them.
pub(crate) fn dependency_sources(dependency: &Dependency) -> Result<Vec<Source>> {
    let keep = |parts: &[String], path: &Path| {
        let name = parts.join("/");
        let own = match dependency.lang {
            Lang::Rust => {
                name.ends_with(".rs")
                    && !(matches!(name.as_str(), "build.rs" | "src/main.rs")
                        || name.starts_with("src/bin/")
                        || dependency.not_lib.contains(&name))
            }
            Lang::Python => name.ends_with(".py") && name != "setup.py",
            lang => language_of(suffix(parts.last().map_or("", String::as_str)))
                .is_some_and(|(language, _)| Lang::of(language) == lang),
        };
        own && fs::canonicalize(path).is_ok_and(|real| real.starts_with(&dependency.repository))
    };
    let packages = crate::local::package_files(dependency.lang);
    let mut out = read_sources(&dependency.folder, packages, &keep)?;
    for src in &mut out {
        src.name = format!("{}/{}", dependency.prefix, src.name);
    }
    Ok(out)
}

/// [`sources`] of the files that `keep` keeps: (their path parts in `folder`,
/// their path). With `packages`, no file of another package in a folder below.
fn read_sources(
    folder: &Path,
    packages: &[&str],
    keep: &dyn Fn(&[String], &Path) -> bool,
) -> Result<Vec<Source>> {
    // A folder that is not there has no sources, as in Python.
    match fs::metadata(folder) {
        Ok(meta) if meta.is_dir() => {}
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("read the folder {}", folder.display()));
        }
        _ => return Ok(Vec::new()),
    }
    let mut paths = Vec::new();
    files_under(folder, packages, &mut paths)?;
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
        if !keep(&parts, &path) {
            continue;
        }
        let code = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        if generated(&code) {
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
    Ok(sources(folder)?
        .into_iter()
        .map(|src| {
            let hash = sha256(&src.code);
            (src.name, hash)
        })
        .collect())
}

/// `sha256:<hex>` of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The files of the local dependencies with their hash, and the texts of
/// the ones that the scan cannot read: see [`local_dependency_files`].
pub type LocalFiles = (Vec<(String, String)>, Vec<String>);

/// The local dependencies of Go, JavaScript and Python of the worker in
/// `folder` (see the scan): each file of them that the scan reads and each
/// manifest of them, with its SHA-256, named from the worker folder
/// (`../lib/index.ts`, `../lib/package.json`); and a text for each local
/// dependency that the scan cannot read, which makes each function of the
/// worker unread.
pub fn local_dependency_files(folder: &Path) -> Result<LocalFiles> {
    let found = crate::local::local_dependencies(folder)?;
    let mut files = Vec::new();
    let mut refused = found.refused;
    for dependency in &found.read {
        let read = dependency_sources(dependency)?;
        if read.is_empty() {
            refused.push(dependency.no_code());
        }
        for src in read {
            let hash = sha256(&src.code);
            files.push((src.name, hash));
        }
        for name in crate::local::package_files(dependency.lang) {
            let path = dependency.folder.join(name);
            if !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            files.push((format!("{}/{name}", dependency.prefix), sha256(&bytes)));
        }
    }
    let refused = refused
        .iter()
        .map(|refused| {
            format!(
                "{}:{}: {} is a local dependency that the scan does not read: {}.",
                refused.file, refused.line, refused.what, refused.why
            )
        })
        .collect();
    Ok((files, refused))
}

/// A crate root that Cargo finds by itself: `src/lib.rs`, `src/main.rs`,
/// `build.rs`, `src/bin/<name>.rs`, `src/bin/<name>/main.rs`.
fn default_root(name: &str) -> bool {
    let parts: Vec<&str> = name.split('/').collect();
    matches!(
        parts.as_slice(),
        ["src", "lib.rs" | "main.rs"]
            | ["build.rs"]
            | ["src", "bin", _]
            | ["src", "bin", _, "main.rs"]
    )
}

/// The attributes of an item: the `#[...]` items before it.
pub(crate) fn attributes(item: N) -> Vec<N> {
    let mut out = Vec::new();
    let mut before = item.prev_sibling();
    while let Some(node) = before {
        match node.kind() {
            "attribute_item" => {
                out.extend(node.named().into_iter().filter(|a| a.kind() == "attribute"))
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        before = node.prev_sibling();
    }
    out.reverse();
    out
}

/// Test code: `#[cfg(test)]`, or a test function (`#[test]`, `#[tokio::test]`).
fn test_item(attributes: &[N]) -> bool {
    attributes.iter().any(|a| {
        let path = a.named().first().map(|p| p.text()).unwrap_or_default();
        path == "test"
            || path.ends_with("::test")
            || a.text().split_whitespace().collect::<String>() == "cfg(test)"
    })
}

/// A module of tests: `mod tests`, `mod test`, or `#[cfg(test)]`.
fn test_module(item: N, attributes: &[N]) -> bool {
    ["tests", "test"].contains(&text(item.field("name")).as_str()) || test_item(attributes)
}

/// [`test_module`] of a `mod` item, with its attributes.
pub(crate) fn is_test_module(item: N) -> bool {
    test_module(item, &attributes(item))
}

/// In a `#[cfg(test)]` module, or in a test function: code that is surely not
/// in the worker. A `mod tests` with no attribute can be.
pub(crate) fn in_test_code(node: N) -> bool {
    let mut up = Some(node);
    while let Some(item) = up {
        if item.is(&["mod_item", "function_item"]) && test_item(&attributes(item)) {
            return true;
        }
        up = item.parent();
    }
    false
}

/// The text of a Rust string literal, as rustc reads it: `"a\x62"` is `ab`,
/// `r#"a"#` is `a`. None for another kind or a bad escape.
fn rust_string(node: N) -> Option<String> {
    let literal = node.text();
    match node.kind() {
        "raw_string_literal" => {
            let rest = literal.strip_prefix('r')?;
            let hashes = rest.len() - rest.trim_start_matches('#').len();
            let inner = rest[hashes..].strip_prefix('"')?;
            let inner = inner.strip_suffix(&rest[..hashes])?.strip_suffix('"')?;
            Some(inner.to_string())
        }
        "string_literal" => unescape(literal.strip_prefix('"')?.strip_suffix('"')?),
        _ => None,
    }
}

/// The escapes of a Rust string: `\n`, `\x41`, `\u{1F600}`, a `\` at the end of a line.
fn unescape(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            c @ ('\\' | '\'' | '"') => out.push(c),
            'x' => {
                let hex: String = [chars.next()?, chars.next()?].iter().collect();
                let byte = u8::from_str_radix(&hex, 16).ok().filter(u8::is_ascii)?;
                out.push(char::from(byte));
            }
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut hex = String::new();
                loop {
                    match chars.next()? {
                        '}' => break,
                        '_' => {}
                        c => hex.push(c),
                    }
                }
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            '\n' | '\r' => {
                while chars
                    .next_if(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                    .is_some()
                {}
            }
            _ => return None,
        }
    }
    Some(out)
}

/// The value of the first `#[path = "..."]`, as rustc reads it.
fn path_attribute(attributes: &[N]) -> Option<String> {
    let attribute = attributes.iter().find(|a| {
        a.named()
            .first()
            .is_some_and(|p| p.kind() == "identifier" && p.text() == "path")
    })?;
    rust_string(attribute.field("value")?)
}

/// A file to read for modules: its path, and the folder of its inline modules
/// in its own folder (`x` for `x.rs`), or None (a `mod.rs`, a `#[path]` file).
type Next = (PathBuf, Option<String>);

/// The files of the `mod` items of `list` (a file, or the block of an inline
/// module) into `out`. `dir` and `relative` are the folder of the module, as
/// rustc keeps it. `plain`: a `mod x;` with no `#[path]` is read too.
fn modules(list: N, dir: &Path, relative: Option<&str>, plain: bool, out: &mut Vec<Next>) {
    let base = || relative.map_or_else(|| dir.to_path_buf(), |r| dir.join(r));
    for item in list.named() {
        let attributes = attributes(item);
        if item.kind() != "mod_item" {
            if !test_item(&attributes) {
                in_bodies(item, dir, out);
            }
            continue;
        }
        if test_module(item, &attributes) {
            continue;
        }
        let name = text(item.field("name"));
        let name = name.strip_prefix("r#").unwrap_or(&name);
        match (item.field("body"), path_attribute(&attributes)) {
            (None, Some(path)) => out.push((dir.join(path), None)),
            (None, None) if plain => {
                out.push((base().join(format!("{name}.rs")), Some(name.to_string())));
                out.push((base().join(name).join("mod.rs"), None));
            }
            (None, None) => {}
            (Some(body), Some(path)) => modules(body, &dir.join(path), None, plain, out),
            (Some(body), None) => modules(body, &base().join(name), None, plain, out),
        }
    }
}

/// The `mod` items in the bodies of an item that is not a module, as in
/// `fn main() { #[path = "x.rs"] mod x; }`. In a body, rustc reads a path from
/// the folder of the module of the body (`dir`), and an inline module from
/// `dir/<name>`; a `mod x;` with no `#[path]` is an error there.
fn in_bodies(item: N, dir: &Path, out: &mut Vec<Next>) {
    for child in item.named() {
        if child.kind() == "mod_item" {
            let attributes = attributes(child);
            if !test_module(child, &attributes) {
                let name = text(child.field("name"));
                let name = name.strip_prefix("r#").unwrap_or(&name);
                match (child.field("body"), path_attribute(&attributes)) {
                    (None, Some(path)) => out.push((dir.join(path), None)),
                    (Some(body), path) => {
                        let dir = dir.join(path.as_deref().unwrap_or(name));
                        in_bodies(body, &dir, out);
                    }
                    (None, None) => {}
                }
            }
        } else if !test_item(&attributes(child)) {
            in_bodies(child, dir, out);
        }
    }
}

pub(crate) fn parse_rust(path: &Path, code: &[u8]) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&Language::new(tree_sitter_rust::LANGUAGE))
        .with_context(|| format!("the grammar of {}", path.display()))?;
    parser
        .parse(code, None)
        .ok_or_else(|| anyhow!("tree-sitter did not parse {}", path.display()))
}

/// The Rust module files that a `#[path]` attribute names and [`sources`] does
/// not list (in a skipped folder, or out of `folder`), as canonical paths in
/// their order: from the Rust files of [`sources`], and from each of these
/// files in turn. rustc's rule (the Rust reference, "The `path` attribute"):
/// the path is relative to the folder of the file of the `mod` item, or, in an
/// inline `mod` block, to the folder of the block. A crate root, a `mod.rs`
/// and a `#[path]` file have their inline modules beside them; another file
/// `x.rs` has them in `x/`. The crate roots are the ones that Cargo finds by
/// itself and `roots`, the paths in `folder` that `Cargo.toml` names. In a
/// file that [`sources`] does not list, a `mod x;` is `x.rs` or `x/mod.rs`
/// too. A file that is not there, a module of tests, and a generated file are
/// not in the list.
pub fn path_modules(folder: &Path, roots: &[String]) -> Result<Vec<PathBuf>> {
    let found = modules_of(folder, roots, false)?;
    Ok(found.into_iter().map(|(_, canonical)| canonical).collect())
}

/// [`path_modules`] for a build, in the same order: each file with the path
/// that rustc opens (the path of its `#[path]` or `mod`, from the folder of
/// its module, as written) and its canonical path. With the crate roots and
/// the `mod` files that a link to a folder keeps out of [`sources`]
/// (`src -> ../shared-src`, `src/util -> ../ext-util`), and their modules.
pub fn path_modules_declared(folder: &Path, roots: &[String]) -> Result<Vec<(PathBuf, PathBuf)>> {
    modules_of(folder, roots, true)
}

/// The crate roots that Cargo finds by itself in `folder`, as paths from it.
fn default_roots(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = ["src/main.rs", "src/lib.rs", "build.rs"]
        .map(str::to_string)
        .to_vec();
    if let Ok(entries) = fs::read_dir(folder.join("src/bin")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            names.push(format!("src/bin/{name}"));
            names.push(format!("src/bin/{name}/main.rs"));
        }
    }
    names
}

fn modules_of(folder: &Path, roots: &[String], build: bool) -> Result<Vec<(PathBuf, PathBuf)>> {
    let named = roots;
    let roots: BTreeSet<PathBuf> = roots
        .iter()
        .filter_map(|root| fs::canonicalize(folder.join(root)).ok())
        .collect();
    let mut listed = BTreeSet::new();
    let mut next: Vec<Next> = Vec::new();
    for src in sources(folder)? {
        if src.language != "rust" {
            continue;
        }
        let canonical =
            fs::canonicalize(&src.path).with_context(|| format!("read {}", src.path.display()))?;
        let dir = src.path.parent().unwrap_or(folder);
        let file = src.name.rsplit('/').next().unwrap_or(&src.name);
        let owns_its_folder =
            file == "mod.rs" || default_root(&src.name) || roots.contains(&canonical);
        let relative =
            (!owns_its_folder).then(|| file.strip_suffix(".rs").unwrap_or(file).to_string());
        let root = N::new(src.root(), &src.code);
        // A build reads each `mod x;` too: `x` may be a link to a folder.
        modules(root, dir, relative.as_deref(), build, &mut next);
        listed.insert(canonical);
    }
    if build {
        // A crate root behind a link to a folder: it owns its folder.
        for name in default_roots(folder).iter().chain(named) {
            let path = folder.join(name);
            if path.is_file()
                && let Ok(canonical) = fs::canonicalize(&path)
                && !listed.contains(&canonical)
            {
                next.push((path, None));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = BTreeMap::new();
    while let Some((path, relative)) = next.pop() {
        if !path.is_file() {
            continue; // not there: as a `mod` of a file that is not there
        }
        let canonical =
            fs::canonicalize(&path).with_context(|| format!("read {}", path.display()))?;
        if !seen.insert((canonical.clone(), relative.clone())) {
            continue;
        }
        let code = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        if generated(&code) {
            continue;
        }
        let tree = parse_rust(&path, &code)?;
        let dir = path.parent().unwrap_or(folder);
        // The modules without `#[path]` of a listed file are listed.
        let new = !listed.contains(&canonical);
        modules(
            N::new(tree.root_node(), &code),
            dir,
            relative.as_deref(),
            new || build,
            &mut next,
        );
        if new {
            out.entry(canonical).or_insert(path);
        }
    }
    Ok(out
        .into_iter()
        .map(|(canonical, path)| (path, canonical))
        .collect())
}
