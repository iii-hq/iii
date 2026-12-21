// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files out of a Rust package that its code includes by a literal path:
//! `include_str!("../../kits/a.md")`. The build reads them, and `source` has them.
//!
//! Not: test code; a path that a macro makes (`concat!`); a file out of the
//! repository of the package (the nearest folder with a `.git`), behind a link,
//! or with a hidden name or a name of `NOT_SOURCE` on its path in the
//! repository. When nothing else uploads such a file, rustc fails and names it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use tree_sitter::{Node, Parser};

use super::build::NOT_SOURCE;
use super::error::FxError;
use super::source::lexical;

/// The files out of `package` (a canonical folder) that its Rust files `rust`
/// include, as canonical paths.
pub(crate) fn included(package: &Path, rust: &[PathBuf]) -> Result<BTreeSet<PathBuf>, FxError> {
    let mut out = BTreeSet::new();
    let git = |dir: &&Path| fs::symlink_metadata(dir.join(".git")).is_ok();
    let Some(repository) = package.ancestors().find(git) else {
        return Ok(out);
    };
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
        let mut paths = Vec::new();
        includes(tree.root_node(), &code, &mut paths);
        let paths = paths.iter().map(|path| file.with_file_name(path));
        let found = paths.filter_map(|path| bounded(&path, repository));
        out.extend(found.filter(|path| !path.starts_with(package)));
    }
    Ok(out)
}

/// The canonical `path`, when it is a file that the upload may have.
fn bounded(path: &Path, repository: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(path).ok()?;
    let kept = real.strip_prefix(repository).ok()?.iter().all(|name| {
        let name = name.to_string_lossy();
        !name.starts_with('.') && !NOT_SOURCE.contains(&&*name)
    });
    (kept && real == lexical(path) && real.is_file()).then_some(real)
}

/// The path of each include below `node`, not in an item of tests.
fn includes<'a, 't>(node: Node<'t>, code: &'a [u8], out: &mut Vec<&'a str>) {
    let text = |node: Node| std::str::from_utf8(&code[node.byte_range()]).unwrap_or_default();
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
            // `include_str`, `!`, then a token tree with one string of one part (no escape).
            "identifier" | "scoped_identifier" => {
                let name = text(child).rsplit("::").next().unwrap_or_default();
                let only = |node: Node<'t>| {
                    node.named_child(0)
                        .filter(|_| node.named_child_count() == 1)
                };
                let bang = child.next_sibling().filter(|next| next.kind() == "!");
                if matches!(name, "include" | "include_str" | "include_bytes")
                    && let Some(literal) = bang.and_then(|b| b.next_sibling()).and_then(only)
                    && matches!(literal.kind(), "string_literal" | "raw_string_literal")
                    && let Some(path) = only(literal)
                {
                    out.push(text(path));
                }
            }
            _ => {}
        }
        includes(child, code, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::source::{build_closure, relative, source_of};
    use crate::fx::start::{Compared, compare};

    /// A repository with the worker `w`, whose code is `main`, its path crate `x`, and `files`.
    fn worker(main: &str, files: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("a temp folder");
        let repo = fs::canonicalize(temp.path())
            .expect("canonical")
            .join("repo");
        let w = "[package]\nname = \"w\"\n[dependencies]\nx = { path = \"../x\" }\n";
        let x = "#![doc = include_str!(\"../../x.md\")]\n";
        let own = [
            ("w/Cargo.toml", w),
            ("w/src/main.rs", main),
            ("x/src/lib.rs", x),
        ];
        let more = [
            ("x/Cargo.toml", "[package]\nname = \"x\"\n"),
            ("x.md", ""),
            (".git", ""),
        ];
        for (name, text) in own
            .into_iter()
            .chain(more)
            .chain(files.iter().map(|f| (*f, "")))
        {
            let path = lexical(&repo.join(name));
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
        }
        (temp, repo)
    }

    /// The files out of `w` and `x`: the upload, the same as in the `source` of `w`.
    fn outside(repo: &Path) -> Vec<String> {
        let (source, _) = source_of(&repo.join("w")).expect("source");
        let closure = build_closure(&repo.join("w"), None).expect("closure");
        assert!(closure.links.is_empty(), "{:?}", closure.links);
        let out = |name: &str| !name.starts_with("w/") && !name.starts_with("x/");
        let names = closure.files.iter().map(|file| relative(repo, file));
        let files: Vec<String> = names.filter(|name| out(name)).collect();
        let keys = source.keys().filter_map(|key| key.strip_prefix("../"));
        assert_eq!(keys.filter(|key| out(key)).collect::<Vec<_>>(), files);
        files
    }

    #[test]
    fn a_file_included_from_out_of_the_package_is_uploaded_and_makes_the_interface_stale() {
        let main = r##"//! include_str!("../../kits/comment.md")
const A: &[(&str, &str)] = &[("a", include_str!("../../kits/a.md"))];
const OWN: &str = include_str!("../own.md");
fn main() { println!("{:?}", std::include_bytes!(r#"../../kits/b.bin"#)); }
#[latest]
const L: &str = include_str!("../../kits/latest.md");
#[cfg(test)]
mod tests { const T: &str = include_str!("../../kits/test.md"); }
#[tokio::test]
async fn t() { include_str!("../../kits/test.md"); }
"##;
        let files = [
            "kits/comment.md",
            "kits/a.md",
            "kits/b.bin",
            "kits/latest.md",
            "kits/test.md",
            "w/own.md",
        ];
        let (_temp, repo) = worker(main, &files);
        assert_eq!(
            outside(&repo),
            ["kits/a.md", "kits/b.bin", "kits/latest.md", "x.md"]
        );

        let w = repo.join("w");
        let (source, _) = source_of(&w).expect("source");
        let interface = serde_json::json!({ "source": source }).to_string();
        fs::write(w.join("interface.json"), interface).expect("write");
        assert_eq!(compare(&w, "it"), Compared::Current);
        fs::write(repo.join("kits/a.md"), "changed").expect("write");
        let stale = "it is older than its source: ../kits/a.md changed";
        assert_eq!(compare(&w, "it"), Compared::Stale(stale.into()));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_out_of_the_repository_a_link_and_a_hidden_file_are_not_included() {
        let names = [
            "../secret",
            ".env",
            ".aws/key",
            "target/a",
            "link.md",
            "linked/a.md",
        ];
        let main = names.map(|name| format!("const _: &str = include_str!(\"../../{name}\");\n"));
        let (_temp, repo) = worker(&main.concat(), &[&names[..4], &["real/a.md"]].concat());
        std::os::unix::fs::symlink("real", repo.join("linked")).expect("link");
        std::os::unix::fs::symlink("real/a.md", repo.join("link.md")).expect("link");
        assert_eq!(outside(&repo), ["x.md"]);
        // In no repository: nothing out of the package.
        fs::remove_file(repo.join(".git")).expect("remove");
        assert!(outside(&repo).is_empty());
    }
}
