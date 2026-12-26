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

use crate::access::{Named, ends_with_path};
use crate::deps::Dependency;
use crate::lang::Lang;
use crate::roots::Roots;
use crate::tree::{N, text};

/// The suffixes that the scan reads, and the language of each one. TypeScript
/// is `javascript`: the two share the shapes of the scan, each with its grammar.
pub const LANGUAGES: [(&str, &str); 11] = [
    (".js", "javascript"),
    (".mjs", "javascript"),
    (".cjs", "javascript"),
    (".jsx", "javascript"),
    (".ts", "javascript"),
    (".mts", "javascript"),
    (".cts", "javascript"),
    (".tsx", "javascript"),
    (".py", "python"),
    (".go", "go"),
    (".rs", "rust"),
];

/// The language and the grammar of a suffix (`.ts`), or None when the scan does not read it.
pub fn language_of(suffix: &str) -> Option<(&'static str, Language)> {
    let grammar = match suffix {
        ".js" | ".mjs" | ".cjs" | ".jsx" => tree_sitter_javascript::LANGUAGE,
        ".ts" | ".mts" | ".cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        ".tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        ".py" => tree_sitter_python::LANGUAGE,
        ".go" => tree_sitter_go::LANGUAGE,
        ".rs" => tree_sitter_rust::LANGUAGE,
        _ => return None,
    };
    let (_, language) = LANGUAGES.iter().find(|(s, _)| *s == suffix)?;
    Some((language, Language::new(grammar)))
}

/// Folders with no code of the worker: packages, build output, files of a tool.
const OTHERS: [&str; 7] = [
    "node_modules",
    "target",
    ".git",
    ".venv",
    "__pycache__",
    "dist",
    "vendor",
];
/// Folders of tests. In `src` of a Rust package, only the code says what is a test.
const TESTS: [&str; 6] = ["tests", "test", "__tests__", "e2e", "benches", "examples"];

/// A folder of this name has third-party code or no code.
pub fn third_party(name: &str) -> bool {
    OTHERS.contains(&name)
}

/// A folder of this name is not the worker's source, in a language that is not Rust.
pub(crate) fn skipped_name(name: &str) -> bool {
    third_party(name) || TESTS.contains(&name)
}

/// The folder with these parts, from the root `worker` of the worker, has no Rust
/// code of the worker that the walk finds: a folder of tests counts out of `src`.
pub(crate) fn skipped_for_rust<'a>(
    worker: &Path,
    parts: impl IntoIterator<Item = &'a str>,
) -> bool {
    let mut folder = worker.to_path_buf();
    let mut in_src = false;
    parts.into_iter().any(|part| {
        folder.push(part);
        let skipped = third_party(part) || !in_src && TESTS.contains(&part);
        in_src = still_in_src(&folder, part, in_src);
        skipped
    })
}

/// Whether the folders in `folder`, of the name `name`, are in the `src` of a
/// package. Another package in it (`src/helper/Cargo.toml`) starts again.
fn still_in_src(folder: &Path, name: &str, in_src: bool) -> bool {
    (in_src || name == "src") && !folder.join("Cargo.toml").is_file()
}

/// A file of tests by its name: the names that the test tools of the language
/// read. Rust has none: `src/handlers/test_connection.rs` is a handler.
fn test_file(language: &str, name: &str) -> bool {
    match language {
        "javascript" => [".js", ".jsx", ".ts", ".mts", ".cts", ".tsx"]
            .iter()
            .filter_map(|end| name.strip_suffix(end))
            .any(|stem| stem.ends_with(".test") || stem.ends_with(".spec")),
        "python" => name.starts_with("test_") || name.ends_with("_test.py"),
        "go" => name.ends_with("_test.go"),
        _ => false,
    }
}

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
    /// Cargo builds it with no `mod` (see [`Roots`]).
    pub(crate) root: bool,
}

impl Source {
    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    pub(crate) fn lang(&self) -> Lang {
        Lang::of(self.language)
    }

    /// Takes the code out of the file.
    pub(crate) fn empty(&mut self) -> Result<()> {
        self.code.clear();
        let mut parser = Parser::new();
        parser.set_language(&self.tree.language())?;
        self.tree = parser
            .parse(&self.code, None)
            .ok_or_else(|| anyhow!("tree-sitter did not parse an empty file"))?;
        Ok(())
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
pub fn generated(code: &[u8]) -> bool {
    let start = code
        .iter()
        .position(|b| !b" \t\n\r\x0b\x0c".contains(b))
        .unwrap_or(code.len());
    code[start..].starts_with(b"// iii:generated") || code[start..].starts_with(b"# iii:generated")
}

/// The files of a worker folder that the generator wrote (see [`generated`]), of the languages
/// and the folders that the scan reads, by their names.
pub fn generated_files(folder: &Path) -> Result<BTreeSet<String>> {
    let mut paths = Vec::new();
    files_under(folder, false, &[], &mut paths)?;
    let mut out = BTreeSet::new();
    for path in paths {
        let name = parts_of(path.strip_prefix(folder).unwrap_or(&path)).join("/");
        if language_of(suffix(&name)).is_some() && path.is_file() {
            // The scan does not read each of them: `a.test.ts`.
            if fs::read(&path).is_ok_and(|code| generated(&code)) {
                out.insert(name);
            }
        }
    }
    Ok(out)
}

/// Every path under `folder`, as Python's `folder.rglob("*")` lists them: it does
/// not go into a link to a folder. The folders that the scan skips are not read;
/// a folder of tests in `src` is read, for its Rust files. A folder or an entry
/// that it cannot read is an error, as a file is. A folder below `folder` with
/// a file of `packages` (another package) is not read.
fn files_under(
    folder: &Path,
    in_src: bool,
    packages: &[&str],
    out: &mut Vec<PathBuf>,
) -> Result<()> {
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
            if !third_party(&name)
                && (in_src || !TESTS.contains(&name.as_str()))
                && !name.starts_with('.')
                && !packages.iter().any(|file| path.join(file).exists())
            {
                files_under(&path, still_in_src(&path, &name, in_src), packages, out)?;
            }
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// The source files of a worker folder that the scan reads, in the order of their
/// paths: each file with a suffix of [`LANGUAGES`], without the tests, the hidden
/// files and folders, the dependencies, the modules that the generator wrote, and the
/// pages (see [`crate::pages`]). What is a test in Rust: see [`follow_modules`].
pub fn sources(folder: &Path) -> Result<Vec<Source>> {
    let mut files = read_sources(folder, &[], &|_, _| true)?;
    crate::pages::leave_out(folder, &mut files);
    Ok(files)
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

/// Each `Cargo.toml` of the worker `folder`, by its name.
pub(crate) fn manifests(folder: &Path) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    files_under(folder, false, &[], &mut paths)?;
    Ok(manifests_of(folder, &paths))
}

fn manifests_of(folder: &Path, paths: &[PathBuf]) -> Vec<String> {
    let manifests = paths.iter().filter(|path| path.ends_with("Cargo.toml"));
    let names = manifests.filter_map(|path| path.strip_prefix(folder).ok());
    names.map(|name| parts_of(name).join("/")).collect()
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
    files_under(folder, false, packages, &mut paths)?;
    let roots = Roots::new(folder, &manifests_of(folder, &paths));
    let mut out = Vec::new();
    for path in paths {
        let relative = path.strip_prefix(folder).unwrap_or(&path);
        let parts = parts_of(relative);
        let Some((name, folders)) = parts.split_last() else {
            continue;
        };
        let Some((language, _)) = language_of(suffix(name)) else {
            continue;
        };
        let folders = || folders.iter().map(String::as_str);
        let skipped = match language {
            "rust" => false, // see `files_under`
            _ => folders().any(skipped_name) || name.starts_with("zz_iii_fx_"),
        };
        if skipped || test_file(language, name) || !path.is_file() {
            continue;
        }
        if parts.iter().any(|part| part.starts_with('.')) {
            continue; // a hidden file or folder: a temp copy of an editor, or the files of a tool
        }
        if keep(&parts, &path) {
            out.extend(parsed(path, parts.join("/"))?);
        }
    }
    follow_modules(folder, keep, &roots, &mut out)?;
    // Python sorts the paths by their parts, as `Path` does.
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn parts_of(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// The file `path`, parsed; None for one that the generator wrote.
fn parsed(path: PathBuf, name: String) -> Result<Option<Source>> {
    let Some((language, grammar)) = language_of(suffix(&name)) else {
        return Ok(None);
    };
    let code = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    if generated(&code) {
        return Ok(None); // a module of bindings, which the generator wrote
    }
    let mut parser = Parser::new();
    parser
        .set_language(&grammar)
        .with_context(|| format!("the grammar of {}", path.display()))?;
    let tree = parser
        .parse(&code, None)
        .ok_or_else(|| anyhow!("tree-sitter did not parse {}", path.display()))?;
    Ok(Some(Source {
        path,
        name,
        language,
        code,
        tree,
        root: false,
    }))
}

/// The `mod` items of the Rust files of `out` say what is code of the worker:
///
/// - a file that a `mod x;` names is read, also in a folder that the walk
///   skips: `examples/mod.rs` beside a `main.rs` that is not in `src`;
/// - a file is a test, and goes out, when each `mod` that names it is
///   `#[cfg(test)]`, is in a `#[cfg(test)]` module, or is in such a file.
///
/// A `mod x;` names each file that it can be (see [`Module::files`]). A file
/// that no `mod` names stays, and so does one that a macro can name.
fn follow_modules(
    folder: &Path,
    keep: &dyn Fn(&[String], &Path) -> bool,
    roots: &Roots,
    out: &mut Vec<Source>,
) -> Result<()> {
    if roots.to_read().next().is_none() && !out.iter().any(|src| src.language == "rust") {
        return Ok(());
    }
    let real =
        |path: &Path| fs::canonicalize(path).with_context(|| format!("read {}", path.display()));
    let root = real(folder)?;
    let mut read = BTreeSet::new();
    let mut files: BTreeMap<PathBuf, RustFile> = BTreeMap::new();
    for src in out.iter().filter(|src| src.language == "rust") {
        read.insert(real(&src.path)?);
    }
    // The real file `to` of the folder, which the walk did not read.
    let more = |to: &Path| -> Result<Option<Source>> {
        let Ok(relative) = to.strip_prefix(&root) else {
            return Ok(None); // behind a link
        };
        let parts = parts_of(relative);
        let folders = parts.iter().rev().skip(1).rev().map(String::as_str);
        if !skipped_for_rust(&root, folders)
            || parts.iter().any(|part| part.starts_with('.'))
            || !keep(&parts, to)
        {
            return Ok(None);
        }
        parsed(folder.join(relative), parts.join("/"))
    };
    for name in roots.to_read() {
        let path = folder.join(name);
        if path.is_file() && read.insert(real(&path)?) {
            out.extend(more(&real(&path)?)?);
        }
    }
    let mut at = 0;
    while at < out.len() {
        let src = &mut out[at];
        at += 1;
        if src.language != "rust" {
            continue;
        }
        src.root = roots.has(&src.name);
        let top = N::new(src.root(), &src.code);
        let mut named = Named::default();
        named.read(top);
        let mut file = RustFile {
            of_tests: top
                .children()
                .iter()
                .any(|item| item.kind() == "inner_attribute_item" && test_item(&item.named())),
            root: src.root
                || (top.named().iter()).any(|item| {
                    item.kind() == "function_item" && text(item.field("name")) == "main"
                }),
            names: Vec::new(),
            in_macros: named.in_macros,
        };
        let here = src.path.clone();
        for module in &named.modules {
            for path in module.on_disk(&here) {
                let to = real(&path)?;
                if module.paths.is_empty() && !read.contains(&to) {
                    let Some(src) = more(&to)? else {
                        continue;
                    };
                    out.push(src);
                    read.insert(to.clone());
                }
                file.names.push((to, module.of_tests));
            }
        }
        files.insert(real(&here)?, file);
    }
    let tests = files_of_tests(&files);
    if !tests.is_empty() {
        let mut kept = Vec::new();
        for src in out.drain(..) {
            if src.language != "rust" || !tests.contains(&real(&src.path)?) {
                kept.push(src);
            }
        }
        *out = kept;
    }
    Ok(())
}

/// What a Rust file says of itself and of the files of its modules.
struct RustFile {
    /// `#![cfg(test)]`.
    of_tests: bool,
    /// Cargo can build it with no `mod`: a crate root, or a file with a `main`.
    root: bool,
    /// The files that its `mod` items can be, and if the item is of tests.
    names: Vec<(PathBuf, bool)>,
    /// The files that its macros can name, as they are written.
    in_macros: Vec<String>,
}

/// The files that only a build of the tests has.
fn files_of_tests(files: &BTreeMap<PathBuf, RustFile>) -> BTreeSet<&PathBuf> {
    let mut tests: BTreeSet<&PathBuf> = files
        .iter()
        .filter(|(_, file)| file.of_tests)
        .map(|(path, _)| path)
        .collect();
    let mut named_by: BTreeMap<&PathBuf, Vec<(&PathBuf, bool)>> = BTreeMap::new();
    for (from, file) in files {
        for (to, of_tests) in file.names.iter().filter(|(to, _)| to != from) {
            named_by.entry(to).or_default().push((from, *of_tests));
        }
    }
    named_by.retain(|path, _| {
        files.get(*path).is_some_and(|file| !file.root)
            && !(files.values().flat_map(|file| &file.in_macros))
                .any(|name| ends_with_path(&path.to_string_lossy(), name))
    });
    loop {
        let more: Vec<&PathBuf> = named_by
            .iter()
            .filter(|(path, by)| {
                !tests.contains(*path)
                    && (by.iter()).all(|(from, of_tests)| *of_tests || tests.contains(from))
            })
            .map(|(path, _)| *path)
            .collect();
        if more.is_empty() {
            return tests;
        }
        tests.extend(more);
    }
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

/// The settings that say which modules of the JavaScript and Python code `files` of `folder`
/// are packages (`package.json`, `tsconfig.json`, `pyproject.toml`), each with its SHA-256.
/// `files` are names of [`source_files`]. One that the scan cannot read is not here.
pub fn setting_files<'n>(
    folder: &Path,
    files: impl Iterator<Item = &'n str>,
) -> Vec<(String, String)> {
    let read = files.filter(|file| {
        language_of(suffix(file)).is_some_and(|(lang, _)| ["javascript", "python"].contains(&lang))
    });
    let settings = crate::lang::settings(folder, read).into_iter();
    let named = settings.filter_map(|(path, bytes)| {
        let name = parts_of(path.strip_prefix(folder).ok()?).join("/");
        Some((name, sha256(&bytes.ok()?)))
    });
    named.collect()
}

/// The files of the local dependencies with their hash, and the texts of
/// the ones that the scan cannot read: see [`local_dependency_files`].
pub type LocalFiles = (Vec<(String, String)>, Vec<String>);

/// The local dependencies of Go, JavaScript and Python of the worker in
/// `folder` (see the scan): each file of them that the scan reads, each
/// manifest and each setting of them ([`setting_files`]), with its SHA-256,
/// named from the worker folder (`../lib/index.ts`, `../lib/package.json`);
/// and a text for each local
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
        let prefix = format!("{}/", dependency.prefix);
        let names = read.iter().filter_map(|src| src.name.strip_prefix(&prefix));
        for (name, hash) in setting_files(&dependency.folder, names) {
            files.push((format!("{prefix}{name}"), hash));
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
    if item.surely_has_no_attribute() {
        return out;
    }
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
pub(crate) fn test_item(attributes: &[N]) -> bool {
    attributes.iter().any(|a| {
        let path = a.named().first().map(|p| p.text()).unwrap_or_default();
        path == "test" || path.ends_with("::test")
    }) || cfg_test(attributes)
}

/// `#[cfg(test)]`: a normal build surely does not have the code.
fn cfg_test(attributes: &[N]) -> bool {
    cfgs(attributes).any(any_needs_test)
}

/// The predicate of each `cfg`, in its `( .. )`.
fn cfgs<'a>(attributes: &[N<'a>]) -> impl Iterator<Item = N<'a>> {
    (attributes.iter())
        .filter(|a| a.named().first().is_some_and(|p| p.text() == "cfg"))
        .filter_map(|a| a.field("arguments"))
}

/// One of the predicates of a `cfg`, in `( .. )`, is true only in a build of
/// the tests: `test`, `all(test, unix)`, `any(test, all(test, unix))`.
fn any_needs_test(list: N) -> bool {
    predicates(list).iter().any(|p| needs_test(p))
}

fn needs_test(predicate: &[N]) -> bool {
    match predicate {
        [name] => name.text() == "test",
        [name, list] if name.text() == "all" => any_needs_test(*list),
        [name, list] if name.text() == "any" => {
            let all = predicates(*list);
            !all.is_empty() && all.iter().all(|p| needs_test(p))
        }
        _ => false,
    }
}

/// The predicates of `(a, b(c), d = "e")`, each with its tokens.
fn predicates(list: N) -> Vec<Vec<N>> {
    let tokens = list.children();
    let inside = tokens.get(1..tokens.len().saturating_sub(1));
    (inside.unwrap_or_default())
        .split(|token| token.kind() == ",")
        .filter(|tokens| !tokens.is_empty())
        .map(<[N]>::to_vec)
        .collect()
}

/// An item under a `#[cfg(..)]`: only some builds have it.
pub(crate) fn conditional(item: N) -> bool {
    (attributes(item).iter()).any(|a| a.named().first().is_some_and(|p| p.text() == "cfg"))
}

/// Some normal builds have the part `node`, and others do not: `#[cfg(unix)]`,
/// and not `#[cfg(not(test))]`.
pub(crate) fn sometimes(node: N) -> bool {
    sometimes_by(&attributes(node))
}

/// [`sometimes`], by the attributes of the part.
pub(crate) fn sometimes_by(all: &[N]) -> bool {
    let by_macro = all.iter().any(|a| {
        let parts = a.named();
        parts.first().is_some_and(|p| p.text() == "cfg_attr")
            && a.walk().any(|token| token.text() == "cfg")
    });
    by_macro || cfgs(all).any(|list| !predicates(list).iter().any(|p| always(p)))
}

/// The predicate is true in each normal build: `not(test)`, `all()`.
fn always(predicate: &[N]) -> bool {
    match predicate {
        [name, list] if name.text() == "not" => any_needs_test(*list),
        [name, list] if name.text() == "all" => predicates(*list).iter().all(|p| always(p)),
        [name, list] if name.text() == "any" => predicates(*list).iter().any(|p| always(p)),
        _ => false,
    }
}

/// In code of the tests (see [`of_tests`]): code that is surely not in the
/// worker. A `mod tests` with no attribute is in it.
pub(crate) fn in_test_code(node: N) -> bool {
    let mut up = Some(node);
    while let Some(part) = up {
        up = part.parent();
        if is_of_tests(part, up) {
            return true;
        }
    }
    false
}

/// The nodes that have their attributes in them. Each other one has them before it.
const HOLDS_ATTRIBUTES: [&str; 3] = [
    "field_initializer",
    "match_arm",
    "shorthand_field_initializer",
];

/// The lists whose parts can have attributes.
const LISTS: [&str; 8] = [
    "arguments",
    "array_expression",
    "block",
    "enum_variant_list",
    "ordered_field_declaration_list",
    "parameters",
    "tuple_expression",
    "type_parameters",
];

/// An expression that ends its statement: what is after it is another statement,
/// also where the grammar reads one: `m! { .. } (save)(x)?`. Only a `.` or a `?`
/// after it continues the statement (see [`first_statement`]).
fn ends_statement(node: N) -> bool {
    match node.kind() {
        "macro_invocation" => {
            let tokens = node.children().last().map(|tokens| tokens.children());
            tokens.is_some_and(|tokens| tokens.first().is_some_and(|t| t.kind() == "{"))
        }
        "async_block" | "block" | "const_block" | "for_expression" | "if_expression"
        | "loop_expression" | "match_expression" | "try_block" | "unsafe_block"
        | "while_expression" => true,
        _ => false,
    }
}

/// Whether `node` itself is code of the tests: an item, a statement, an arm, a
/// field, a variant, a parameter or an element under `#[cfg(test)]`, or a test
/// function. A part of an item that the grammar does not read in full is not.
pub(crate) fn of_tests(node: N) -> bool {
    is_of_tests(node, node.parent())
}

/// [`of_tests`], with the parent of `node`: it is slow to find.
fn is_of_tests<'a>(node: N<'a>, parent: Option<N<'a>>) -> bool {
    let kind = node.kind();
    if kind.ends_with("_item") || kind.ends_with("_declaration") && kind != "let_declaration" {
        return test_item(&attributes(node));
    }
    if node.is(&HOLDS_ATTRIBUTES) {
        let own: Vec<N> = (node.named().into_iter())
            .take_while(|n| n.is(&["attribute_item", "line_comment", "block_comment"]))
            .flat_map(N::named)
            .filter(|n| n.kind() == "attribute")
            .collect();
        return cfg_test(&own) && is_read(node);
    }
    // The part with the attribute, and the list that it is in. `m! { .. }` of
    // `m! { .. } (save)(x)?` can have the attribute of the whole.
    let mut part = node;
    let mut list = parent;
    if ends_statement(node) {
        while let Some(up) = list.filter(|up| up.start() == node.start()) {
            part = up;
            list = up.parent();
        }
    }
    let in_list = list.is_some_and(|list| list.is(&LISTS));
    let can_be = in_list
        || part.is(&["expression_statement", "let_declaration"])
        || part.is(&["macro_definition", "macro_invocation"]);
    if !can_be || !cfg_test(&own_attributes(part)) || !is_read(part) {
        return false;
    }
    if in_list && list.is_some_and(|list| list.kind() != "block") {
        return true;
    }
    match first_statement(part) {
        Some(first) => first.same(node),
        None => true,
    }
}

/// The first expression of `part`, a statement of the grammar, when rustc reads
/// another statement after it. The kinds of the nodes around it do not say so:
/// only the token after the first expression.
fn first_statement(part: N) -> Option<N> {
    let mut first = part;
    while !ends_statement(first) {
        first = *first.children().first()?;
    }
    let mut at = first;
    while !at.same(part) {
        let mut next = at.next_sibling();
        while let Some(n) = next.filter(|n| n.is(&["line_comment", "block_comment"])) {
            next = n.next_sibling();
        }
        match next.map(N::kind) {
            None => at = at.parent()?,
            Some("." | "?" | ";") => return None,
            Some(_) => return Some(first),
        }
    }
    None
}

/// The attributes before a part of a list.
fn own_attributes(part: N) -> Vec<N> {
    if part.surely_has_no_attribute() {
        return vec![];
    }
    // `struct S(#[cfg(test)] pub T);`
    let visibility = part
        .prev_sibling()
        .filter(|n| n.kind() == "visibility_modifier");
    attributes(visibility.unwrap_or(part))
}

/// The grammar reads all of the item around `node`. If not, an attribute can be
/// before code that it is not on: in `|#[a] y, #[cfg(test)] z| f(x)`, the
/// grammar puts it on `z| f(x)`.
fn is_read(node: N) -> bool {
    let mut item = node;
    while let Some(up) = item.parent() {
        item = up;
        if item.kind().ends_with("_item") {
            break;
        }
    }
    !item.has_error()
}

/// The children of `node` that a normal build can have: not the ones of
/// [`of_tests`], and not their attributes.
pub(crate) fn built(node: N) -> Vec<N> {
    let all = node.children();
    let kinds: Vec<&str> = match node.kind() {
        "ERROR"
        | "declaration_list"
        | "field_declaration_list"
        | "field_initializer_list"
        | "match_block"
        | "source_file" => all.iter().map(|n| n.kind()).collect(),
        kind if LISTS.contains(&kind) => all.iter().map(|n| n.kind()).collect(),
        // The first one can be another statement than the rest.
        _ => {
            let first = all.first().filter(|first| ends_statement(**first));
            let of_tests = first.is_some_and(|first| is_of_tests(*first, Some(node)));
            return all.into_iter().skip(usize::from(of_tests)).collect();
        }
    };
    let marked = kinds.contains(&"attribute_item");
    if !marked && !kinds.iter().any(|kind| HOLDS_ATTRIBUTES.contains(kind)) {
        return all;
    }
    let mut out = Vec::new();
    let mut before = 0;
    for (child, kind) in all.into_iter().zip(kinds) {
        if ["attribute_item", "line_comment", "block_comment"].contains(&kind) {
            before += 1;
            out.push(child);
            continue;
        }
        if is_of_tests(child, Some(node)) {
            out.truncate(out.len() - before);
        } else {
            out.push(child);
        }
        before = 0;
    }
    out
}

/// The parts of a list in a normal build, with their attributes.
pub(crate) fn built_parts(list: N) -> Vec<N> {
    (built(list).into_iter())
        .filter(|n| n.node.is_named() && !n.is(&["line_comment", "block_comment"]))
        .collect()
}

/// The number of the parts of `list` is not sure: a build can have more of them,
/// or the grammar does not read one.
pub(crate) fn unsure_parts(list: N) -> bool {
    list.has_error() || elements(list).into_iter().any(sometimes)
}

/// For each part of `list`, the attributes that take it out of some builds.
pub(crate) fn conditions(list: N) -> Vec<Vec<String>> {
    let of_part = |part: N| match sometimes(part) {
        true => attributes(part).into_iter().map(N::text).collect(),
        false => vec![],
    };
    elements(list).into_iter().map(of_part).collect()
}

/// The arguments, the parameters or the elements of a list in a normal build.
pub(crate) fn elements(list: N) -> Vec<N> {
    let mut parts = built_parts(list);
    parts.retain(|n| n.kind() != "attribute_item");
    parts
}

/// The text of a Rust string literal, as rustc reads it: `"a\x62"` is `ab`,
/// `r#"a"#` is `a`. None for another kind or a bad escape.
pub(crate) fn rust_string(node: N) -> Option<String> {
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
        if test_item(&attributes) {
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
            if !test_item(&attributes) {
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
    parse_as(&Language::new(tree_sitter_rust::LANGUAGE), path, code)
}

/// The tree of a file, by its suffix; `None` when the scan does not read it.
pub(crate) fn parse(path: &Path, code: &[u8]) -> Result<Option<Tree>> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let of = language_of(suffix(&name));
    of.map(|(_, grammar)| parse_as(&grammar, path, code))
        .transpose()
}

fn parse_as(grammar: &Language, path: &Path, code: &[u8]) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(grammar)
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
