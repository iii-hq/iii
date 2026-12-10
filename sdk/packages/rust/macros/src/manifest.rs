//! The worker's name, from the nearest `iii.worker.yaml`.
//!
//! The reader takes `name` at the top level of the file only, as a plain or a
//! quoted scalar. It is no YAML parser: any other form of `name` gives no name.

use std::path::{Path, PathBuf};

pub(crate) const WORKER_FILE: &str = "iii.worker.yaml";

/// Why the manifest gives no worker name for an id.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameError {
    /// No `iii.worker.yaml` at or above the folder.
    NoManifest,
    /// The file could not be read.
    Unreadable { path: PathBuf, reason: String },
    /// The file has no top-level `name` that the reader takes.
    NoName { path: PathBuf },
    /// The name is not a part of a function id.
    Invalid { path: PathBuf, name: String },
}

/// The nearest `iii.worker.yaml` at or above `start`.
pub(crate) fn find(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join(WORKER_FILE))
        .find(|file| file.is_file())
}

/// The worker's name and its manifest, from the nearest manifest at or above
/// `start`. Only the nearest manifest counts.
pub(crate) fn worker_name(start: &Path) -> Result<(String, PathBuf), NameError> {
    let path = find(start).ok_or(NameError::NoManifest)?;
    let text = std::fs::read_to_string(&path).map_err(|error| NameError::Unreadable {
        path: path.clone(),
        reason: error.to_string(),
    })?;
    let Some(name) = top_level_name(&text) else {
        return Err(NameError::NoName { path });
    };
    if !is_id_part(&name) {
        return Err(NameError::Invalid { path, name });
    }
    Ok((name, path))
}

/// The value of the top-level `name` key: a plain scalar, or a scalar in
/// single or double quotes. A comment after a plain value is not part of it.
pub(crate) fn top_level_name(text: &str) -> Option<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.lines()
        .find_map(|line| {
            // An indented line is not at the top level.
            let rest = line.strip_prefix("name")?;
            let rest = rest.trim_start_matches([' ', '\t']).strip_prefix(':')?;
            (rest.is_empty() || rest.starts_with([' ', '\t', '\r'])).then_some(rest)
        })
        .and_then(scalar)
}

fn scalar(value: &str) -> Option<String> {
    let value = value.trim();
    let name = match value.chars().next()? {
        quote @ ('"' | '\'') => {
            let body = &value[1..];
            let end = body.find(quote)?;
            let after = body[end + 1..].trim_start();
            if !(after.is_empty() || after.starts_with('#')) {
                return None;
            }
            body[..end].to_string()
        }
        // Block scalars, flow collections, anchors, aliases, tags and
        // comments are not plain names.
        '|' | '>' | '[' | '{' | '&' | '*' | '!' | '#' => return None,
        _ => {
            let end = value
                .char_indices()
                .find(|&(index, c)| c == '#' && value[..index].ends_with([' ', '\t']))
                .map_or(value.len(), |(index, _)| index);
            value[..end].trim_end().to_string()
        }
    };
    (!name.is_empty()).then_some(name)
}

/// A part of a function id: letters, digits, `_` and `-`.
pub(crate) fn is_id_part(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The engine's function-id pattern: two parts or more, joined by `::`.
pub(crate) fn is_function_id(id: &str) -> bool {
    let mut parts = 0;
    for part in id.split("::") {
        if !is_id_part(part) {
            return false;
        }
        parts += 1;
    }
    parts >= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new folder, removed at the end of the test.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("iii-sdk-macros-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }

        fn dir(&self, path: &str) -> PathBuf {
            let dir = self.0.join(path);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_plain_name() {
        assert_eq!(top_level_name("name: orders\n").as_deref(), Some("orders"));
        assert_eq!(
            top_level_name("iii: v1\nname: orders\nlanguage: rust\n").as_deref(),
            Some("orders")
        );
        assert_eq!(top_level_name("name:orders").as_deref(), None);
        assert_eq!(
            top_level_name("name :  orders  ").as_deref(),
            Some("orders")
        );
        assert_eq!(
            top_level_name("name: orders\r\n").as_deref(),
            Some("orders")
        );
        assert_eq!(
            top_level_name("\u{feff}name: orders").as_deref(),
            Some("orders")
        );
    }

    #[test]
    fn a_quoted_name() {
        assert_eq!(
            top_level_name("name: \"orders\"").as_deref(),
            Some("orders")
        );
        assert_eq!(top_level_name("name: 'orders'").as_deref(), Some("orders"));
        assert_eq!(
            top_level_name("name: \"orders\" # the worker").as_deref(),
            Some("orders")
        );
        assert_eq!(top_level_name("name: \"orders").as_deref(), None);
        assert_eq!(top_level_name("name: \"orders\" x").as_deref(), None);
    }

    #[test]
    fn a_comment_after_the_name() {
        assert_eq!(
            top_level_name("name: orders # the worker").as_deref(),
            Some("orders")
        );
        assert_eq!(
            top_level_name("name: orders\t#x").as_deref(),
            Some("orders")
        );
        // A `#` inside a plain scalar is part of it.
        assert_eq!(top_level_name("name: a#b").as_deref(), Some("a#b"));
        assert_eq!(
            top_level_name("# name: other\nname: orders").as_deref(),
            Some("orders")
        );
        assert_eq!(top_level_name("name: # no value").as_deref(), None);
    }

    #[test]
    fn a_nested_name_is_not_taken() {
        let text = "dependencies:\n  name: state\nconfig:\n\tname: x\nname: orders\n";
        assert_eq!(top_level_name(text).as_deref(), Some("orders"));
        assert_eq!(top_level_name("worker:\n  name: state\n").as_deref(), None);
        // Another key that starts with `name`.
        assert_eq!(top_level_name("names: a\nname_x: b\n").as_deref(), None);
    }

    #[test]
    fn other_forms_are_no_name() {
        for text in [
            "name:",
            "name: ''",
            "name: |\n  orders",
            "name: >\n  orders",
            "name: [orders]",
            "name: {a: b}",
            "name: &a orders",
            "name: *a",
            "name: !!str orders",
        ] {
            assert_eq!(top_level_name(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_nearest_manifest_names_the_worker() {
        let root = TempDir::new();
        let path = root.write("iii.worker.yaml", "name: orders\n");
        let crate_dir = root.dir("crates/api");
        assert_eq!(worker_name(&crate_dir), Ok(("orders".to_string(), path)));

        let nearer = root.write("crates/iii.worker.yaml", "name: \"billing\"\n");
        assert_eq!(worker_name(&crate_dir), Ok(("billing".to_string(), nearer)));
    }

    #[test]
    fn no_manifest() {
        let root = TempDir::new();
        let crate_dir = root.dir("crates/api");
        // The test needs no manifest above the temporary folder.
        if find(&root.0).is_none() {
            assert_eq!(worker_name(&crate_dir), Err(NameError::NoManifest));
        }
    }

    #[test]
    fn a_dot_in_the_name() {
        let root = TempDir::new();
        let path = root.write("iii.worker.yaml", "name: orders.v2\n");
        assert_eq!(
            worker_name(&root.0),
            Err(NameError::Invalid {
                path,
                name: "orders.v2".to_string()
            })
        );
    }

    #[test]
    fn a_manifest_without_a_name() {
        let root = TempDir::new();
        root.write("iii.worker.yaml", "name: orders\n");
        // The nearest manifest counts, even with a name above it.
        let path = root.write("api/iii.worker.yaml", "language: rust\n");
        assert_eq!(
            worker_name(&root.dir("api")),
            Err(NameError::NoName { path })
        );
    }

    #[test]
    fn function_ids() {
        for id in ["orders::create", "a::b::c", "my-worker::do_it", "A1::b2"] {
            assert!(is_function_id(id), "{id}");
        }
        for id in [
            "orders",
            "orders::",
            "::create",
            "orders.v2::create",
            "a:::b",
            "a::b c",
            "",
            "é::a",
        ] {
            assert!(!is_function_id(id), "{id}");
        }
    }
}
