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

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ignore::gitignore::GitignoreBuilder;
use iii_fx_coverage::ARCHIVE_BUDGET;
use tree_sitter::{Node, Parser};

use super::build::NOT_SOURCE;
use super::error::FxError;
use super::source::lexical;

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
    project_rule(package, path, upload)
}

/// The repository of `folder`: the nearest folder with a `.git`.
pub(crate) fn repository(folder: &Path) -> Option<&Path> {
    let git = |dir: &&Path| fs::symlink_metadata(dir.join(".git")).is_ok();
    folder.ancestors().find(git)
}

/// Why `real` (a canonical path), which the code, the manifest or a link of `package` (a
/// canonical folder) names, does not go into the upload and into `source`. None: it is of the
/// project. It must be in the repository of the package, with no hidden name and no name of
/// `NOT_SOURCE` on its path there, not ignored by git, and not larger than [`ARCHIVE_BUDGET`].
pub(crate) fn project_rule(package: &Path, real: &Path, upload: bool) -> Option<String> {
    let root = match repository(package) {
        Some(repository) if !real.starts_with(repository) => {
            return Some("it is out of the repository".into());
        }
        None if upload && !real.starts_with(package) => {
            return Some("the project has no `.git`, so its root is not known".into());
        }
        Some(repository) => repository,
        // The folder that has the two.
        None => package.ancestors().find(|dir| real.starts_with(dir))?,
    };
    let mut names = real.strip_prefix(root).ok()?.iter();
    let left_out = names.find(|name| {
        let name = name.to_string_lossy();
        name.starts_with('.') || NOT_SOURCE.contains(&&*name)
    });
    if let Some(name) = left_out {
        let name = name.to_string_lossy();
        return Some(format!("`{name}` is a name that the upload leaves out"));
    }
    if ignored(root, real) && !tracked(root, real) {
        return Some("git ignores it".into());
    }
    let size = fs::metadata(real).map_or(0, |meta| meta.len());
    (size > ARCHIVE_BUDGET).then(|| format!("it is larger than {} MiB", ARCHIVE_BUDGET >> 20))
}

/// A file in a folder [`OUTPUT`] of `package`.
pub(crate) fn output(package: &Path, path: &Path) -> bool {
    path.strip_prefix(package)
        .is_ok_and(|inner| inner.iter().any(|name| name == OUTPUT))
}

/// Whether git ignores `path`, by the `.gitignore` files from `root` down to it. As in
/// git, the deepest file with a pattern decides, and a file of an ignored folder is ignored.
fn ignored(root: &Path, path: &Path) -> bool {
    let inner = path.strip_prefix(root).unwrap_or(path);
    let mut rules = Vec::new();
    let mut place = root.to_path_buf();
    for name in inner {
        let mut builder = GitignoreBuilder::new(&place);
        if place == root {
            builder.add(root.join(".git/info/exclude"));
        }
        builder.add(place.join(".gitignore"));
        rules.extend(builder.build());
        place.push(name);
        let mut found = rules
            .iter()
            .rev()
            .map(|rule| rule.matched(&place, place != path || path.is_dir()));
        if found
            .find(|found| !found.is_none())
            .is_some_and(|found| found.is_ignore())
        {
            return true;
        }
    }
    false
}

/// Whether git ignores `path`, which is of the folder `package`, and does not track it.
pub(crate) fn git_ignores(package: &Path, path: &Path) -> bool {
    repository(package).is_some_and(|root| ignored(root, path) && !tracked(root, path))
}

/// Whether the index of git has `path`: a pattern does not ignore a tracked file. With no
/// `git` on the host, no file is tracked.
fn tracked(root: &Path, path: &Path) -> bool {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-C"])
        .arg(root)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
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
