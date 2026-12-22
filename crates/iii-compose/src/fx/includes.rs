// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files that the code of a Rust package includes by a literal path:
//! `include_str!("../../kits/a.md")`. The build reads them, and `source` has them.
//!
//! `concat!(env!("CARGO_MANIFEST_DIR"), "/assets/a.svg")` is such a path too, from the
//! folder of the package. Not: test code; another path that a macro makes; the output of
//! a build in a `dist` folder of the package; a file that [`Refused`] gives the reason of.
//! A build that reads another file of the project is an ERROR: see
//! [`super::source::unlisted`].

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use iii_fx_coverage::ARCHIVE_BUDGET;
use tree_sitter::{Node, Parser};

use super::build::NOT_SOURCE;
use super::error::FxError;
use super::gate::{IGNORED, NO_ROOT, OUT};
use super::source::lexical;

/// The files of the check in the folder of a worker: a walk leaves them out.
const CHECK_FILES: [&str; 3] = ["cases.json", "effects.json", "interface.json"];

/// The folder of the output of a build in a package, as of the UI of a worker.
pub(crate) const OUTPUT: &str = "dist";

/// What the Rust files of a package include by a literal path.
#[derive(Clone, Debug, Default)]
pub(crate) struct Included {
    /// The files of the upload and of `source`, as canonical paths.
    pub files: BTreeSet<PathBuf>,
    pub refused: Vec<Refused>,
}

/// A file that the project names, and that its name does not put in the upload or in `source`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Refused {
    /// The path in the code: `../../.env`.
    pub literal: String,
    pub path: PathBuf,
    /// The reason: `git ignores it`.
    pub why: String,
    /// An ERROR of the check also when the build does not read the file.
    pub error: bool,
}

/// The includes of the Rust files `rust` of `package` (a canonical folder). For an
/// `upload`, a file out of a package in no repository is refused.
pub(crate) fn included(
    package: &Path,
    rust: &[PathBuf],
    upload: bool,
) -> Result<Included, FxError> {
    let mut out = Included::default();
    for file in rust {
        let bad = |why: &str| FxError::bad(format!("the includes of {}: {why}", file.display()));
        let code = fs::read(file).map_err(|error| bad(&error.to_string()))?;
        if !code.windows(7).any(|word| word == b"include") {
            continue;
        }
        let tree = iii_fx_scan::language_of(".rs").and_then(|(_, grammar)| {
            let mut parser = Parser::new();
            parser.set_language(&grammar).ok()?;
            parser.parse(&code, None)
        });
        let tree = tree.ok_or_else(|| bad("tree-sitter did not parse it"))?;
        let mut found = Vec::new();
        includes(tree.root_node(), &code, &mut found);
        // rustc reads the path from the folder of the file, through the links to it.
        let folder = file.parent().unwrap_or(package);
        let folder = fs::canonicalize(folder).map_err(|error| bad(&error.to_string()))?;
        for Include {
            name,
            literal,
            manifest,
        } in found
        {
            let path = if manifest {
                let mut path = package.as_os_str().to_os_string();
                path.push(literal);
                lexical(Path::new(&path))
            } else {
                lexical(&folder.join(literal))
            };
            if !path.is_file() {
                continue; // the build makes it, or rustc names it
            }
            match refusal(package, &path, name, upload) {
                None => {
                    out.files.insert(path);
                }
                Some(why) => out.refused.push(Refused {
                    literal: literal.to_string(),
                    path,
                    why,
                    error: false,
                }),
            }
        }
    }
    Ok(out)
}

/// Why the file `path`, which the macro `name` includes in `package`, is not in the list.
fn refusal(package: &Path, path: &Path, name: &str, upload: bool) -> Option<String> {
    if name == "include" {
        return Some("the scan does not read the code that `include!` names".into());
    }
    if fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Some("a link is on the way to it".into());
    }
    if output(package, path) {
        return Some(format!("it is the output of a build, in `{OUTPUT}`"));
    }
    project_rule(package, path, path, upload)
}

/// The repository of `folder`: the nearest folder with a `.git`.
pub(crate) fn repository(folder: &Path) -> Option<&Path> {
    let git = |dir: &&Path| fs::symlink_metadata(dir.join(".git")).is_ok();
    folder.ancestors().find(git)
}

/// Why `real` (a canonical path), which the code, the manifest or a link of `package` (a
/// canonical folder) names as `path`, does not go into the upload and into `source`. None: it
/// is of the project. It must be in the repository of the package, with no hidden name and no name of
/// `NOT_SOURCE` on its path there, not ignored by git, and not larger than [`ARCHIVE_BUDGET`].
/// The folders that have the two do not count: what git or a name says of them, it says of the
/// package too (a project in `target/tmp/` of another repository).
///
/// The one rule of `source`, of the scan (it opens the files of `source`) and of the gate of the
/// VMs. An `upload` is stricter: with no repository, only a file of the package goes to a VM.
pub(crate) fn project_rule(
    package: &Path,
    path: &Path,
    real: &Path,
    upload: bool,
) -> Option<String> {
    match repository(package) {
        Some(repository) if !real.starts_with(repository) => return Some(OUT.into()),
        None if upload && !real.starts_with(package) => return Some(NO_ROOT.into()),
        _ => {}
    }
    let mut names = real.strip_prefix(shared(package, real)).unwrap_or(real);
    // `interface.json -> ../b/interface.json`: a file that the upload names itself.
    let same = path.file_name() == real.file_name();
    if same && CHECK_FILES.iter().any(|name| names.ends_with(name)) {
        names = names.parent()?;
    }
    let mut names = names.iter();
    let left_out = names.find(|name| {
        let name = name.to_string_lossy();
        name.starts_with('.') || NOT_SOURCE.contains(&&*name)
    });
    if let Some(name) = left_out {
        let name = name.to_string_lossy();
        return Some(format!("`{name}` is a name that the upload leaves out"));
    }
    if git_ignores(package, real) {
        return Some(IGNORED.into());
    }
    let size = fs::metadata(real).map_or(0, |meta| meta.len());
    (size > ARCHIVE_BUDGET).then(|| format!("it is larger than {} MiB", ARCHIVE_BUDGET >> 20))
}

/// The deepest folder that has `package` and `path`.
fn shared<'a>(package: &'a Path, path: &Path) -> &'a Path {
    let mut above = package.ancestors();
    above
        .find(|dir| path.starts_with(dir))
        .unwrap_or(Path::new(""))
}

/// A file in a folder [`OUTPUT`] of `package`.
pub(crate) fn output(package: &Path, path: &Path) -> bool {
    path.strip_prefix(package)
        .is_ok_and(|inner| inner.iter().any(|name| name == OUTPUT))
}

/// The most bytes of a `.gitignore` that the check reads, and of an index of git.
const RULES: u64 = 16 << 20;
const INDEX: u64 = 256 << 20;

/// Whether git ignores `path`, by the `.gitignore` files from `root` down to it. As in
/// git, the deepest file with a pattern decides, and a file of an ignored folder is ignored:
/// not of `both`, or of a folder above it.
fn ignored(root: &Path, both: &Path, path: &Path) -> bool {
    let inner = path.strip_prefix(root).unwrap_or(path);
    let mut rules = rules_above(root, both);
    let mut place = root.to_path_buf();
    for name in inner {
        if place == both || !both.starts_with(&place) {
            rules.extend(rules_in(&place, root));
        }
        place.push(name);
        if both.starts_with(&place) {
            continue;
        }
        if decided(&rules, &place, place != path || path.is_dir()) == Some(true) {
            return true;
        }
    }
    false
}

/// Whether the last one of `rules` that has a pattern for `path` ignores it. None: no one has.
fn decided<'a, I>(rules: I, path: &Path, is_dir: bool) -> Option<bool>
where
    I: IntoIterator<Item = &'a Arc<Gitignore>, IntoIter: DoubleEndedIterator>,
{
    let mut found = rules.into_iter().rev().map(|one| one.matched(path, is_dir));
    let found = found.find(|found| !found.is_none())?;
    Some(found.is_ignore())
}

/// The text of the `.gitignore` in `dir`, after `.git/info/exclude` in the `root` of the
/// repository.
fn ignore_text(dir: &Path, root: &Path) -> String {
    let read = |name: &str| regular(&dir.join(name), RULES).unwrap_or_default();
    let mut bytes = match dir == root {
        true => read(".git/info/exclude"),
        false => Vec::new(),
    };
    bytes.push(b'\n');
    bytes.extend(read(".gitignore"));
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The rules of `lines` in `dir`. Git leaves out a pattern that it cannot read.
fn parsed<'a>(dir: &Path, lines: impl IntoIterator<Item = &'a str>) -> Arc<Gitignore> {
    let mut builder = GitignoreBuilder::new(dir);
    for line in lines {
        let _ = builder.add_line(None, line.trim_start_matches('\u{feff}'));
    }
    Arc::new(builder.build().unwrap_or_else(|_| Gitignore::empty()))
}

/// The rules in `dir`. The gate asks for each file, so the rules of a text are made once.
fn rules_in(dir: &Path, root: &Path) -> Option<Arc<Gitignore>> {
    type Known = HashMap<PathBuf, (String, Arc<Gitignore>)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
    let text = ignore_text(dir, root);
    if text.trim().is_empty() {
        return None;
    }
    let mut known = KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, rules)) = known.get(dir).filter(|(old, _)| *old == text) {
        return Some(rules.clone());
    }
    let rules = parsed(dir, text.lines());
    known.insert(dir.to_path_buf(), (text, rules.clone()));
    Some(rules)
}

/// The rules in each folder from `root` down to `both`, but not in it. A line that ignores
/// `both`, or a folder between, says nothing of a file in it: while git ignores one of them, the
/// line that decides that is left out (`*`, `/target/**`). When git ignores none, each line
/// counts, as the `*` of a list of the files to take (`*`, `!*/`, `!*.js`).
fn rules_above(root: &Path, both: &Path) -> Vec<Arc<Gitignore>> {
    type Known = HashMap<(PathBuf, PathBuf), (Vec<String>, Vec<Arc<Gitignore>>)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
    let below = |at: &&Path| at.starts_with(root) && *at != root;
    let mut shared: Vec<&Path> = both.ancestors().take_while(below).collect();
    shared.reverse();
    // The folder above each one of `shared`: its rules are the first for it.
    let dirs: Vec<&Path> = shared.iter().filter_map(|at| at.parent()).collect();
    let texts: Vec<String> = dirs.iter().map(|dir| ignore_text(dir, root)).collect();
    let key = (root.to_path_buf(), both.to_path_buf());
    let mut known = KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, rules)) = known.get(&key).filter(|(old, _)| *old == texts) {
        return rules.clone();
    }
    let each = || dirs.iter().zip(&texts);
    let mut rules: Vec<_> = each()
        .map(|(dir, text)| parsed(dir, text.lines()))
        .collect();
    let ignores = |(at, folder): (usize, &&Path)| decided(&rules[..=at], folder, true);
    if shared
        .iter()
        .enumerate()
        .any(|one| ignores(one) == Some(true))
    {
        let mut lines: Vec<(usize, &str, Arc<Gitignore>)> = Vec::new();
        for (at, (dir, text)) in each().enumerate() {
            lines.extend(text.lines().map(|line| (at, line, parsed(dir, [line]))));
        }
        for (at, folder) in shared.iter().enumerate() {
            let ignores = |one: &Arc<Gitignore>| decided([one], folder, true);
            let decides =
                |(of, _, one): &(usize, &str, Arc<Gitignore>)| *of <= at && ignores(one).is_some();
            while let Some(last) = lines.iter().rposition(decides)
                && ignores(&lines[last].2) == Some(true)
            {
                lines.remove(last);
            }
        }
        let kept = |at: usize| lines.iter().filter(move |one| one.0 == at).map(|one| one.1);
        let dirs = dirs.iter().enumerate();
        rules = dirs.map(|(at, dir)| parsed(dir, kept(at))).collect();
    }
    known.insert(key, (texts, rules.clone()));
    rules
}

/// The bytes of the file of git at `path`. None: it is not there, it is no regular file (a pipe,
/// `/dev/zero`), or it is larger than `most`.
fn regular(path: &Path, most: u64) -> Option<Vec<u8>> {
    let good = |meta: fs::Metadata| meta.is_file() && meta.len() <= most;
    if !good(fs::metadata(path).ok()?) {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        nix::fcntl::OFlag::O_NONBLOCK.bits(),
    );
    let file = options.read(true).open(path).ok()?;
    if !good(file.metadata().ok()?) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Whether git ignores `path`, which `package` has or names, and does not track it. The folders
/// that have the two do not count.
pub(crate) fn git_ignores(package: &Path, path: &Path) -> bool {
    let both = shared(package, path);
    // A repository in the package has its own rules and its own index.
    let inner = path.parent().and_then(repository);
    let inner = inner.filter(|root| root.starts_with(package));
    // With no repository, the `.gitignore` files below the folder that has the two.
    let root = inner.or(repository(package)).unwrap_or(both);
    ignored(root, both, path) && !tracked(root, path)
}

/// Whether the index of the repository in `root` has `path`: a pattern does not ignore a
/// tracked file.
///
/// The check reads the index itself and runs no `git`: nobody trusts the config of the
/// repository, and it can name programs that git runs on this host (`core.fsmonitor`,
/// `core.sshCommand`). A split index has only a part of the files, and a sparse index has a
/// folder in place of its files, which does not say what is in it: the others are not tracked.
fn tracked(root: &Path, path: &Path) -> bool {
    let parts = path.strip_prefix(root).unwrap_or(path).iter();
    let parts: Vec<&[u8]> = parts.map(|part| part.as_encoded_bytes()).collect();
    index_of(root).is_some_and(|index| index.contains(&parts.join(&b'/')))
}

/// The names of the files in an index of git.
type Index = HashSet<Vec<u8>>;

/// The index of the repository in `root`. The gate asks for each file that a pattern ignores, so
/// an index is read once, and again when its file is another one.
fn index_of(root: &Path) -> Option<Arc<Index>> {
    type Stamp = (u64, Option<std::time::SystemTime>, u64);
    type Known = HashMap<PathBuf, (Stamp, Arc<Index>)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
    let path = git_dir(root)?.join("index");
    let meta = fs::metadata(&path).ok()?;
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let number = 0;
    // Git makes a new file for each change.
    let stamp = (meta.len(), meta.modified().ok(), number);
    let mut known = KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, index)) = known.get(&path).filter(|(old, _)| *old == stamp) {
        return Some(index.clone());
    }
    let bytes = regular(&path, INDEX)?;
    let mut index = Index::default();
    // The size of a hash: SHA-1, SHA-256.
    for hash in [20, 32] {
        let _ = read_index(&bytes, hash, &mut index);
    }
    let index = Arc::new(index);
    // A check has few repositories.
    if known.len() > 7 {
        known.clear();
    }
    known.insert(path, (stamp, index.clone()));
    Some(index)
}

/// Adds the names of an index of git (gitformat-index), whose hashes have `hash` bytes, to `out`.
/// None: it stopped at a part that it cannot read.
fn read_index(index: &[u8], hash: usize, out: &mut Index) -> Option<()> {
    /// The most bytes of a name, and of the names: version 4 writes a part of each one.
    const NAME: usize = 4096;
    let mut left = INDEX as usize;
    let number = |at: usize| {
        let bytes = index.get(at..at + 4)?;
        Some(bytes.iter().fold(0, |n, byte| n << 8 | usize::from(*byte)))
    };
    let (version, count) = (number(4)?, number(8)?);
    if !index.starts_with(b"DIRC") {
        return None;
    }
    let (mut at, mut name) = (12, Vec::new());
    for _ in 0..count {
        // The state of the file, its hash, and 2 or 4 bytes of flags.
        let start = at;
        at += 40 + hash;
        at += if index.get(at)? & 0x40 == 0 { 2 } else { 4 };
        let mut kept = 0;
        if version == 4 {
            // How many bytes the name before loses.
            let mut byte = *index.get(at)?;
            let mut lost = usize::from(byte & 127);
            while byte & 128 != 0 {
                at += 1;
                byte = *index.get(at)?;
                lost = (lost + 1).checked_mul(128)? + usize::from(byte & 127);
            }
            at += 1;
            kept = name.len().checked_sub(lost)?;
        }
        name.truncate(kept);
        let end = at + index.get(at..)?.iter().position(|byte| *byte == 0)?;
        name.extend_from_slice(&index[at..end]);
        at = match version {
            4 => end + 1,
            _ => start + (end - start) / 8 * 8 + 8,
        };
        left = left.checked_sub(name.len())?;
        if name.len() > NAME {
            return None;
        }
        if !name.ends_with(b"/") {
            out.insert(name.clone());
        }
    }
    Some(())
}

/// The folder of git of the repository in `root`: `.git`, or the one that the file `.git` of a
/// submodule or of a worktree names.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    let text = String::from_utf8(regular(&git, RULES)?).ok()?;
    Some(root.join(text.strip_prefix("gitdir:")?.trim()))
}

/// An include in the code: `include_str!("../a.md")`.
struct Include<'a> {
    /// The macro: `include_str`.
    name: &'a str,
    literal: &'a str,
    /// The literal comes after the folder of the package ([`from_manifest`]).
    manifest: bool,
}

/// Each include below `node`, not in an item of tests.
fn includes<'a>(node: Node, code: &'a [u8], out: &mut Vec<Include<'a>>) {
    let text = |node| text(node, code);
    let mut test = false;
    for child in node.children(&mut node.walk()) {
        match child.kind() {
            "line_comment" | "block_comment" => continue,
            "attribute_item" => {
                let attribute: String = text(child).split_whitespace().collect();
                test |= matches!(&*attribute, "#[cfg(test)]" | "#[test]")
                    || attribute.ends_with("::test]");
            }
            _ if std::mem::take(&mut test) => continue,
            // `include_str`, `!`, then a token tree with the path.
            "identifier" | "scoped_identifier" => {
                let name = text(child).rsplit("::").next().unwrap_or_default();
                let bang = child.next_sibling().filter(|next| next.kind() == "!");
                if matches!(name, "include" | "include_str" | "include_bytes")
                    && let Some(path) = bang.and_then(|bang| bang.next_sibling())
                {
                    let plain = only(path).and_then(|string| content(string, code));
                    let manifest = plain.is_none();
                    if let Some(literal) = plain.or_else(|| from_manifest(path, code)) {
                        out.push(Include {
                            name,
                            literal,
                            manifest,
                        });
                    }
                }
            }
            _ => {}
        }
        includes(child, code, out);
    }
}

fn text<'a>(node: Node, code: &'a [u8]) -> &'a str {
    std::str::from_utf8(&code[node.byte_range()]).unwrap_or_default()
}

/// The text of the string literal `node` of one part: with no escape.
fn content<'a>(node: Node, code: &'a [u8]) -> Option<&'a str> {
    let part = only(node).filter(|part| part.kind() == "string_content")?;
    matches!(node.kind(), "string_literal" | "raw_string_literal").then(|| text(part, code))
}

/// The literal of the token tree `(concat!(env!("CARGO_MANIFEST_DIR"), "/a.svg"))`: only
/// this form, a comma at an end or not.
fn from_manifest<'a>(node: Node, code: &'a [u8]) -> Option<&'a str> {
    /// The token tree of the macro `name` at the start of `tokens`, and the tokens after it.
    fn call<'t, 'n>(name: &str, tokens: &'t [Node<'n>], code: &[u8]) -> Option<Split<'t, 'n>> {
        let [macro_name, bang, tree, rest @ ..] = tokens else {
            return None;
        };
        let found = macro_name.kind() == "identifier"
            && text(*macro_name, code) == name
            && bang.kind() == "!";
        found.then_some((*tree, rest))
    }
    type Split<'t, 'n> = (Node<'n>, &'t [Node<'n>]);
    let end = |rest: &[Node]| rest.is_empty() || (rest.len() == 1 && rest[0].kind() == ",");

    let outer = inner(node);
    let (concat, _) = call("concat", &outer, code).filter(|(_, rest)| end(rest))?;
    let parts = inner(concat);
    let (env, rest) = call("env", &parts, code)?;
    let folder = only(env).and_then(|string| content(string, code));
    let [comma, literal, rest @ ..] = rest else {
        return None;
    };
    let form = folder == Some("CARGO_MANIFEST_DIR") && comma.kind() == "," && end(rest);
    content(*literal, code).filter(|_| form)
}

/// The children of the token tree `node` between its brackets, with no comment.
fn inner(node: Node) -> Vec<Node> {
    let mut walk = node.walk();
    let children = node.children(&mut walk);
    let mut parts: Vec<Node> = children
        .filter(|part| !matches!(part.kind(), "line_comment" | "block_comment"))
        .collect();
    if node.kind() != "token_tree" || parts.len() < 2 {
        return Vec::new();
    }
    parts.pop();
    parts.remove(0);
    parts
}

/// The one named child of `node` that is no comment.
fn only(node: Node) -> Option<Node> {
    let mut walk = node.walk();
    let mut parts = node
        .named_children(&mut walk)
        .filter(|part| !matches!(part.kind(), "line_comment" | "block_comment"));
    parts.next().filter(|_| parts.next().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::source::{BuildClosure, build_closure, relative, source_of};
    use crate::fx::start::{Compared, compare};

    /// A repository with the worker `w`, whose code is `main`, its path crate `x`, and `files`.
    fn worker(main: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        let repo = repo.join("repo");
        let w = "[package]\nname = \"w\"\n[dependencies]\nx = { path = \"../x\" }\n";
        let own = [
            ("w/Cargo.toml", w),
            ("w/src/main.rs", main),
            ("x/Cargo.toml", "[package]\nname = \"x\"\n"),
            ("x/src/lib.rs", "#![doc = include_str!(\"../../x.md\")]\n"),
            ("x.md", ""),
            (".git/HEAD", ""),
        ];
        for (name, text) in own.iter().chain(files) {
            let path = lexical(&repo.join(name));
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
        }
        (temp, repo)
    }

    fn closure(repo: &Path) -> BuildClosure {
        build_closure(&repo.join("w"), None).expect("closure")
    }

    /// A copy of a project in `target/` of another repository, as the tests make it:
    /// git ignores the worker too, so that says nothing about its neighbours.
    #[test]
    fn a_worker_in_an_ignored_folder_keeps_its_neighbours() {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        fs::create_dir(repo.join(".git")).expect("mkdir");
        fs::write(repo.join(".gitignore"), "/target/\nprivate/\n*.local.rs\n").expect("write");
        let cases = [
            ("target/tmp/w", "target/tmp/shared/x.rs", true),
            ("target/tmp/w", "target/tmp/shared/x.local.rs", false),
            ("target/tmp/w", "target/tmp/private/x.rs", false),
            ("target/tmp/w", "target/tmp/.keys/x.rs", false),
            ("target/tmp/w", "target/tmp/target/x.rs", false),
            ("private/w", "private/shared/x.rs", true),
            ("private/w", "shared/x.rs", true),
            ("w", "target/tmp/shared/x.rs", false),
            ("w", "private/shared/x.rs", false),
            ("w", "w/vendor/x.rs", true),
            ("w", "w/private/x.rs", false),
        ];
        for (package, file, expected) in cases {
            let (package, file) = (repo.join(package), repo.join(file));
            fs::create_dir_all(&package).expect("mkdir");
            fs::create_dir_all(file.parent().expect("a parent")).expect("mkdir");
            fs::write(&file, "").expect("write");
            for upload in [false, true] {
                let why = project_rule(&package, &file, &file, upload);
                assert_eq!(why.is_none(), expected, "{file:?} of {package:?}: {why:?}");
            }
        }
    }

    /// The patterns that ignore the worker itself, in each form, and one that ignores a file.
    #[test]
    fn a_line_that_ignores_the_worker_says_nothing_of_its_files() {
        for line in ["/out/", "out", "/out/**", "*", "/out/*", "out/w"] {
            let temp = tempfile::tempdir().expect("a temp folder");
            let repo = fs::canonicalize(temp.path()).expect("canonical");
            let w = repo.join("out/w");
            fs::create_dir_all(w.join("private")).expect("mkdir");
            fs::create_dir(repo.join(".git")).expect("mkdir");
            fs::write(repo.join(".gitignore"), format!(".env\n{line}\n")).expect("write");
            fs::write(w.join(".gitignore"), "private/*\n").expect("write");
            for (file, expected) in [
                ("index.html", false),
                ("deep/data.sql", false),
                (".env", true),
                ("deep/.env", true),
                ("private/key.txt", true),
            ] {
                assert_eq!(git_ignores(&w, &w.join(file)), expected, "{line}: {file}");
            }
            // For another package, the line is as in git.
            let other = repo.join("other");
            assert!(git_ignores(&other, &w.join("index.html")), "{line}");
        }
    }

    /// A list of the files that git takes ignores the others, and not the worker.
    #[test]
    fn a_list_of_the_files_to_take_ignores_the_others() {
        let list = "*\n!*.js\n!*/\n";
        let up = "*\n!/out/\n!*.js\n";
        for (rules, below) in [
            (list, ""),
            // The line that takes the worker again is in another file.
            (up, "!w/\n"),
            // In a folder that the repository ignores.
            ("/out/\n", list),
            (&format!("{list}/out/\n"), ""),
        ] {
            let temp = tempfile::tempdir().expect("a temp folder");
            let repo = fs::canonicalize(temp.path()).expect("canonical");
            let w = repo.join("out/w");
            fs::create_dir_all(&w).expect("mkdir");
            fs::create_dir(repo.join(".git")).expect("mkdir");
            fs::write(repo.join(".gitignore"), rules).expect("write");
            fs::write(repo.join("out/.gitignore"), below).expect("write");
            for (file, expected) in [("a.js", false), (".env", true), ("key.txt", true)] {
                let found = git_ignores(&w, &w.join(file));
                assert_eq!(found, expected, "{rules:?} {below:?}: {file}");
            }
        }
    }

    /// For a worker that git does not ignore, each file of a random project has the answer of
    /// the real git.
    #[cfg(unix)]
    #[test]
    fn the_rules_of_a_project_are_those_of_git() {
        const LINES: [&str; 36] = [
            "*",
            "!*/",
            "!*.js",
            "*.js",
            "!*.txt",
            "*.txt",
            ".env",
            "!.env",
            "w",
            "w/",
            "!w/",
            "/w/",
            "!/w/",
            "/w/*",
            "w/*",
            "!w/*",
            "/w/**",
            "**/w/**",
            "out",
            "/out/",
            "!/out/",
            "/out/*",
            "!/out/*",
            "!/out/w",
            "out/w/",
            "/out/**",
            "private",
            "private/",
            "!private/",
            "**/private/*",
            "!**/private/*",
            "key.*",
            "!key.txt",
            "[a-k]*.js",
            "# w",
            "",
        ];
        const FILES: [&str; 7] = [
            "a.js",
            "z.js",
            ".env",
            "key.txt",
            "private/a.js",
            "private/key.txt",
            "deep/w/z.js",
        ];
        if std::process::Command::new("git").output().is_err() {
            eprintln!("skipped: no git");
            return;
        }
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        assert!(git(&repo, &["init", "-q"]).status.success());
        let workers = ["w", "out/w"];
        let mut names: Vec<String> = Vec::new();
        for worker in workers {
            for file in FILES {
                let path = repo.join(worker).join(file);
                fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
                fs::write(path, "").expect("write");
                names.push(format!("{worker}/{file}"));
            }
        }
        let mut seed = 7_u64;
        let mut random = |most: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % most
        };
        let (mut asked, mut ignored) = (0, 0);
        for project in 0..600 {
            let mut texts = Vec::new();
            for (dir, most) in [("", 6), ("out", 4), ("w", 3), ("out/w", 3)] {
                let lines: Vec<&str> = (0..random(most + 1))
                    .map(|_| LINES[random(LINES.len())])
                    .collect();
                let text = lines.join("\n");
                fs::write(repo.join(dir).join(".gitignore"), &text).expect("write");
                texts.push(text);
            }
            let ask = ["-c", "core.excludesFile=", "check-ignore", "--"];
            let paths = workers.into_iter().chain(names.iter().map(String::as_str));
            let done = git(&repo, &ask.into_iter().chain(paths).collect::<Vec<_>>());
            assert!(done.status.code().is_some_and(|code| code < 2), "{done:?}");
            let found = String::from_utf8(done.stdout).expect("text");
            let found: BTreeSet<&str> = found.lines().collect();
            for worker in workers.into_iter().filter(|worker| !found.contains(worker)) {
                for file in FILES {
                    let name = format!("{worker}/{file}");
                    let expected = found.contains(&*name);
                    let ours = git_ignores(&repo.join(worker), &repo.join(&name));
                    assert_eq!(ours, expected, "{project}: {name} {texts:#?}");
                    asked += 1;
                    ignored += usize::from(expected);
                }
            }
        }
        assert!(asked > 2_000 && ignored > 500, "{ignored} of {asked}");
    }

    /// A pipe has no end, `/dev/zero` also not.
    #[cfg(unix)]
    #[test]
    fn the_files_of_git_are_regular_files_of_a_limited_size() {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        fs::create_dir_all(repo.join(".git/info")).expect("mkdir");
        let names = [".gitignore", ".git/info/exclude", ".git/index"];
        for name in names {
            std::os::unix::fs::symlink("/dev/zero", repo.join(name)).expect("link");
        }
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ask = |file: &str| git_ignores(&repo.join("w"), &repo.join(file));
            let mut found = vec![ask("w/a.txt")];
            for name in names {
                fs::remove_file(repo.join(name)).expect("remove");
                let mode = nix::sys::stat::Mode::S_IRWXU;
                nix::unistd::mkfifo(&repo.join(name), mode).expect("a pipe");
            }
            found.push(ask("w/a.txt"));
            fs::remove_file(repo.join(".gitignore")).expect("remove");
            let large = fs::File::create(repo.join(".gitignore")).expect("create");
            large.set_len(1 << 40).expect("a sparse file");
            found.push(ask("w/a.txt"));
            fs::write(repo.join(".gitignore"), "a.txt\n").expect("write");
            found.push(ask("w/a.txt"));
            fs::remove_dir_all(repo.join(".git")).expect("remove");
            nix::unistd::mkfifo(&repo.join(".git"), nix::sys::stat::Mode::S_IRWXU).expect("a pipe");
            found.push(ask("w/a.txt"));
            let _ = done.send(found);
        });
        let found = wait.recv_timeout(std::time::Duration::from_secs(20));
        assert_eq!(found.expect("an end"), [false, false, false, true, true]);
    }

    /// The index of a large repository is read once, and again when git writes another one.
    #[test]
    fn many_ignored_files_read_the_index_once() {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        fs::create_dir(repo.join(".git")).expect("mkdir");
        fs::write(repo.join(".gitignore"), "*.bin\n").expect("write");
        let index = |names: &[String]| {
            let mut bytes = b"DIRC\0\0\0\x02".to_vec();
            bytes.extend((names.len() as u32).to_be_bytes());
            for name in names {
                let start = bytes.len();
                bytes.extend([0; 62]);
                bytes.extend(name.as_bytes());
                bytes.resize(start + (bytes.len() - start) / 8 * 8 + 8, 0);
            }
            fs::write(repo.join(".git/index"), bytes).expect("write");
        };
        let mut names: Vec<String> = (0..40_000).map(|n| format!("src/{n:05}.bin")).collect();
        index(&names);
        let began = std::time::Instant::now();
        for n in 0..8_000 {
            assert!(git_ignores(&repo, &repo.join(format!("w/{n}.bin"))));
        }
        assert!(!git_ignores(&repo, &repo.join("src/39999.bin")));
        let took = began.elapsed();
        assert!(took.as_secs() < 20, "{took:?}");
        names.push("w/7.bin".into());
        index(&names);
        assert!(!git_ignores(&repo, &repo.join("w/7.bin")));
    }

    /// The keys of the `source` of `w`, from the repository.
    fn source(repo: &Path) -> Vec<String> {
        let (source, _) = source_of(&repo.join("w")).expect("source");
        let key = |key: &String| relative(repo, &lexical(&repo.join("w").join(key)));
        source.keys().map(key).collect()
    }

    /// The files out of `w` and `x`: the upload, the same as in the `source` of `w`.
    fn outside(repo: &Path) -> Vec<String> {
        let out = |name: &String| !name.starts_with("w/") && !name.starts_with("x/");
        let closure = closure(repo);
        assert!(closure.links.is_empty(), "{:?}", closure.links);
        let names = closure.files.iter().map(|file| relative(repo, file));
        let files: Vec<String> = names.filter(out).collect();
        let keys: Vec<String> = source(repo).into_iter().filter(out).collect();
        assert_eq!(keys, files);
        files
    }

    /// Why the upload does not have each file that the code includes, by its path in the code.
    fn refused(repo: &Path) -> Vec<(String, String)> {
        let refused = closure(repo).refused.into_iter();
        refused.map(|one| (one.literal, one.why)).collect()
    }

    fn record(repo: &Path) -> PathBuf {
        let w = repo.join("w");
        let (source, _) = source_of(&w).expect("source");
        let interface = serde_json::json!({ "source": source }).to_string();
        fs::write(w.join("interface.json"), interface).expect("write");
        w
    }

    #[cfg(unix)]
    fn git(repo: &Path, args: &[&str]) -> std::process::Output {
        let mut git = std::process::Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let git = git.arg("-C").arg(repo).args(args);
        git.output().expect("git")
    }

    /// `core.fsmonitor` and others name programs that git runs on this host.
    #[cfg(unix)]
    #[test]
    fn the_check_runs_no_program_of_the_config_of_a_repository() {
        use std::os::unix::fs::PermissionsExt;
        let main = "const A: &str = include_str!(\"../../data/a.md\");\n\
                    const B: &str = include_str!(\"../../data/b.md\");\nfn main() {}\n";
        let files = [
            ("data/a.md", "A"),
            ("data/b.md", "B"),
            (".gitignore", "data/\n"),
        ];
        let (_temp, repo) = worker(main, &files);
        fs::remove_dir_all(repo.join(".git")).expect("remove");
        assert!(git(&repo, &["init", "-q"]).status.success());
        assert!(
            git(&repo, &["add", "-f", "data/a.md", "w"])
                .status
                .success()
        );
        let mark = repo.join("mark");
        let program = repo.join("program");
        let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", mark.display());
        fs::write(&program, script).expect("write");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod");
        let program = program.display();
        let config = format!(
            "[core]\nfsmonitor = {program}\nsshCommand = {program}\npager = {program}\n\
             hooksPath = {program}\neditor = {program}\n[diff]\nexternal = {program}\n\
             [filter \"x\"]\nclean = {program}\nsmudge = {program}\nprocess = {program}\n"
        );
        fs::write(repo.join("config"), &config).expect("write");
        let own = fs::read_to_string(repo.join(".git/config")).expect("config");
        fs::write(repo.join(".git/config"), own + &config).expect("write");
        fs::write(repo.join(".gitattributes"), "* filter=x diff=x\n").expect("write");
        // The config is a good one: git runs the program.
        git(&repo, &["ls-files", "--error-unmatch", "data/a.md"]);
        assert!(mark.exists(), "git did not run the program");
        fs::remove_file(&mark).expect("remove");

        let refused = refused(&repo);
        let b = ("../../data/b.md".to_string(), "git ignores it".to_string());
        assert_eq!(refused, [b]);
        assert!(source(&repo).contains(&"data/a.md".to_string()));
        assert!(!mark.exists(), "the check ran a program of the repository");
    }

    /// A sparse index has a folder in place of its files: it does not say which files git has.
    #[cfg(unix)]
    #[test]
    fn a_folder_of_a_sparse_index_tracks_no_file() {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path()).expect("canonical");
        let run = |args: &[&str]| {
            let user = ["-c", "user.name=t", "-c", "user.email=t@t.invalid"];
            let done = git(&repo, &[&user, args].concat());
            assert!(done.status.success(), "{args:?}: {done:?}");
            String::from_utf8(done.stdout).expect("text")
        };
        run(&["init", "-q"]);
        for file in ["w/kept/a.env", "w/out/b.env", "w/out/c.txt"] {
            fs::create_dir_all(repo.join(file).parent().expect("a parent")).expect("mkdir");
            fs::write(repo.join(file), "").expect("write");
        }
        fs::write(repo.join(".gitignore"), "*.env\n").expect("write");
        run(&["add", "-f", "."]);
        run(&["commit", "-q", "--no-gpg-sign", "-m", "all"]);
        run(&[
            "sparse-checkout",
            "set",
            "--cone",
            "--sparse-index",
            "w/kept",
        ]);
        assert!(run(&["ls-files", "--sparse"]).contains("w/out/\n"));
        fs::create_dir_all(repo.join("w/out")).expect("mkdir");
        fs::write(repo.join("w/out/secret.env"), "").expect("write");
        let ask = |file: &str| git_ignores(&repo.join("w"), &repo.join(file));
        assert!(!ask("w/kept/a.env"));
        assert!(!ask("w/out/c.txt"));
        assert!(ask("w/out/secret.env"));
    }

    /// The versions and the hashes of the index, and the `.git` file of a worktree.
    #[cfg(unix)]
    #[test]
    fn a_tracked_file_is_in_each_form_of_the_index() {
        for (format, version) in [("sha1", "2"), ("sha1", "4"), ("sha256", "2"), ("sha1", "3")] {
            let temp = tempfile::tempdir().expect("a temp folder");
            let top = fs::canonicalize(temp.path()).expect("canonical");
            let repo = top.join("repo");
            let names = [
                "a",
                "data/a.md",
                "data/deep/b.md",
                "data/deep/bc.md",
                "data/z",
                "é.md",
            ];
            for name in names.iter().chain(&["data/new.md", "data/deep/b"]) {
                let path = repo.join(name);
                fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
                fs::write(path, "").expect("write");
            }
            let format = format!("--object-format={format}");
            assert!(git(&repo, &["init", "-q", &format]).status.success());
            let add = [&["add", "-f"][..], &names[..]].concat();
            assert!(git(&repo, &add).status.success());
            if version == "3" {
                // A flag of version 3.
                assert!(git(&repo, &["add", "-N", "data/new.md"]).status.success());
            } else {
                let done = git(&repo, &["update-index", "--index-version", version]);
                assert!(done.status.success(), "{done:?}");
            }
            fs::write(repo.join(".gitignore"), "*\n").expect("write");
            let index = fs::read(repo.join(".git/index")).expect("index");
            assert_eq!(index[7].to_string(), version);
            let tree = top.join("tree");
            fs::rename(repo.join(".git"), top.join("git")).expect("rename");
            fs::write(repo.join(".git"), "gitdir: ../git\n").expect("write");
            fs::rename(&repo, &tree).expect("rename");
            for name in names {
                assert!(!git_ignores(&tree, &tree.join(name)), "{version}: {name}");
            }
            assert!(git_ignores(&tree, &tree.join("data/deep/b")), "{version}");
            assert_eq!(
                git_ignores(&tree, &tree.join("data/new.md")),
                version != "3"
            );
        }
    }

    #[test]
    fn a_file_included_from_out_of_the_package_is_uploaded_and_makes_the_interface_stale() {
        let main = r##"//! include_str!("../../kits/comment.md")
const A: &[(&str, &str)] = &[("a", include_str!("../../kits/a.md"))];
const C: &str = include_str!(/* c */ "../../kits/c.md");
fn main() { println!("{:?}", std::include_bytes!(r#"../../kits/b.bin"#)); }
#[latest]
const L: &str = include_str!("../../kits/latest.md");
#[cfg(test)]
mod tests { const T: &str = include_str!("../../kits/test.md"); }
#[tokio::test]
async fn t() { include_str!("../../kits/test.md"); }
"##;
        let names = [
            "comment.md",
            "a.md",
            "b.bin",
            "c.md",
            "latest.md",
            "test.md",
        ];
        let names = names.map(|name| format!("kits/{name}"));
        let files: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
        let (_temp, repo) = worker(main, &files);
        let expected = [
            "kits/a.md",
            "kits/b.bin",
            "kits/c.md",
            "kits/latest.md",
            "x.md",
        ];
        assert_eq!(outside(&repo), expected);

        let w = record(&repo);
        assert_eq!(compare(&w, "it"), Compared::Current);
        fs::write(repo.join("kits/a.md"), "changed").expect("write");
        let stale = "it is older than its source: ../kits/a.md changed";
        assert_eq!(compare(&w, "it"), Compared::Stale(stale.into()));
    }

    /// As `assets/icon.svg` of the provider workers: the one form of `concat!` that is read,
    /// from the folder of the package, with the rules of a literal path.
    #[test]
    fn a_path_from_the_manifest_folder_is_read_as_a_literal_path() {
        let main = r##"
#[path = "../../shared/m.rs"]
mod m;
const A: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../kits/a.md"));
const B: &[u8] = std::include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"), // the package
    r"/../kits/b.md",
));
const C: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../.env"));
const D: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/dist/page.js"));
const E: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../kits/", "no.md"));
const F: &str = include_str!(concat!(env!("OUT_DIR"), "/../kits/no.md"));
const G: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR", "no"), "/../kits/no.md"));
const H: &str = include_str!(concat!("/../kits/no.md", env!("CARGO_MANIFEST_DIR")));
const I: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../kits/n\x6f.md"));
const J: &str = include_str!(concat!(option_env!("CARGO_MANIFEST_DIR"), "/../kits/no.md"));
fn main() {}
"##;
        let files = [
            // Compiled as a part of `w`: from the folder of `w`.
            (
                "shared/m.rs",
                "pub const M: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../kits/m.md\"));",
            ),
            ("kits/a.md", ""),
            ("kits/b.md", ""),
            ("kits/m.md", ""),
            ("kits/no.md", ""),
            (".env", ""),
            ("w/ui/dist/page.js", ""),
        ];
        let (_temp, repo) = worker(main, &files);
        let expected = ["kits/a.md", "kits/b.md", "kits/m.md", "shared/m.rs", "x.md"];
        assert_eq!(outside(&repo), expected);
        let expected = [
            ("/../.env", "`.env` is a name that the upload leaves out"),
            ("/ui/dist/page.js", "it is the output of a build, in `dist`"),
        ];
        assert_eq!(
            refused(&repo),
            expected.map(|(path, why)| (path.to_string(), why.to_string()))
        );
    }

    /// `src/vendor` is a folder that the scan skips: the build reads it.
    #[test]
    fn a_module_that_the_scan_skips_is_in_the_source_with_its_includes() {
        let files = [
            (
                "w/src/vendor/mod.rs",
                "pub const B: &str = include_str!(\"../../../kits/b.md\");",
            ),
            ("kits/b.md", ""),
        ];
        let (_temp, repo) = worker("mod vendor;\nfn main() {}\n", &files);
        assert_eq!(outside(&repo), ["kits/b.md", "x.md"]);
        assert!(source(&repo).contains(&"w/src/vendor/mod.rs".to_string()));
    }

    /// The output of a build in `dist` is not: it changes with each build.
    #[test]
    fn a_file_included_from_the_package_is_in_the_source_and_its_dist_is_not() {
        let main = r#"const A: &str = include_str!("../prompts/a.md");
const P: &str = include_str!("../ui/dist/page.js");
"#;
        let (_temp, repo) = worker(main, &[("w/prompts/a.md", ""), ("w/ui/dist/page.js", "")]);
        let source = source(&repo);
        assert!(source.contains(&"w/prompts/a.md".to_string()), "{source:?}");
        assert!(
            !source.contains(&"w/ui/dist/page.js".to_string()),
            "{source:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_the_upload_must_not_have_is_refused_with_the_reason() {
        let cases = [
            ("../../../secret", "it is out of the repository"),
            ("../../.env", "`.env` is a name that the upload leaves out"),
            (
                "../../.aws/key",
                "`.aws` is a name that the upload leaves out",
            ),
            (
                "../../target/a",
                "`target` is a name that the upload leaves out",
            ),
            ("../../link.md", "a link is on the way to it"),
            ("../../linked/a.md", "a link is on the way to it"),
            ("../../keys/prod.txt", "git ignores it"),
            ("../../private/deep/a.md", "git ignores it"),
            ("../../large.bin", "it is larger than 64 MiB"),
        ];
        let main: String = cases
            .iter()
            .map(|(path, _)| format!("const _: &str = include_str!(\"{path}\");\n"))
            .collect();
        let files = [
            ("../secret", ""),
            (".env", ""),
            (".aws/key", ""),
            ("target/a", ""),
            ("real/a.md", ""),
            ("keys/prod.txt", ""),
            ("keys/public.txt", ""),
            ("private/deep/a.md", ""),
            // A file of an ignored folder stays ignored.
            (".gitignore", "/private/\n*.txt\n"),
            ("keys/.gitignore", "!public.txt\n"),
            ("private/.gitignore", "!a.md\n"),
        ];
        let main = main + "const K: &str = include_str!(\"../../keys/public.txt\");\n";
        let (_temp, repo) = worker(&main, &files);
        std::os::unix::fs::symlink("real", repo.join("linked")).expect("link");
        std::os::unix::fs::symlink("real/a.md", repo.join("link.md")).expect("link");
        let large = fs::File::create(repo.join("large.bin")).expect("create");
        large.set_len((64 << 20) + 1).expect("a sparse file");
        assert_eq!(outside(&repo), ["keys/public.txt", "x.md"]);
        let mut expected = cases.map(|(path, why)| (path.to_string(), why.to_string()));
        expected.sort();
        assert_eq!(refused(&repo), expected);
    }

    /// The scan does not read the code that `include!` names.
    #[test]
    fn the_rust_code_of_an_include_is_refused() {
        let main = "include!(\"../../shared/code.rs\");\n";
        let (_temp, repo) = worker(main, &[("shared/code.rs", "")]);
        assert_eq!(outside(&repo), ["x.md"]);
        let why = "the scan does not read the code that `include!` names";
        assert_eq!(
            refused(&repo),
            [("../../shared/code.rs".to_string(), why.to_string())]
        );
    }

    /// A copy of the project with no `.git` compares with the interface of the check.
    #[test]
    fn a_copy_with_no_git_folder_is_current_until_an_included_file_changes() {
        let main = "const A: &str = include_str!(\"../../kits/a.md\");\n";
        let (_temp, repo) = worker(main, &[("kits/a.md", "")]);
        let w = record(&repo);
        fs::remove_dir_all(repo.join(".git")).expect("remove");
        assert_eq!(compare(&w, "it"), Compared::Current);
        fs::write(repo.join("kits/a.md"), "changed").expect("write");
        let stale = "it is older than its source: ../kits/a.md changed";
        assert_eq!(compare(&w, "it"), Compared::Stale(stale.into()));
        // The check does not know which files are of the project: no upload.
        let why = "the project has no `.git`, so its root is not known";
        assert!(refused(&repo).contains(&("../../kits/a.md".to_string(), why.to_string())));
        assert!(!closure(&repo).files.contains(&repo.join("kits/a.md")));
    }
}
