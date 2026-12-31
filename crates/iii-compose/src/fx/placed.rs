//! The key `files` of `cases.json`: files of the worker folder that a VM gets, as
//! `{"<full path in the VM>": "<path from the worker folder>"}`. A [`super::service`] has it for
//! its image, and a run for the VM of the worker under test:
//!
//! ```text
//!  cases/items.db ── the gate ─► the bytes ─► /work/items.db, before the first listing of the disk
//!                                   └───────► `source`       and before the worker starts
//! ```

use std::path::Path;

use iii_fx_scan::{LANGUAGES, is_setting};

use super::build::NOT_SOURCE;
use super::builder::SYSTEM_FOLDERS;
use super::error::FxError;
use super::fixtures::{is_inside, name_in_source};
use super::gate::{FixtureFile, Gate};
use super::json::{Json, py_str};
use super::mocks::file_mocks;
use super::run::Case;
use super::source::{FILES, digest};
use super::target::INTERFACE_FILE;
use super::vm::WORK;

/// The most entries of one `files`.
const FILES_MAX: usize = 32;
/// The most bytes of the `files` of a run, together.
const RUN_BUDGET: u64 = 20 << 20;

/// The names of compiled code that a runtime loads by itself.
const LOADED: [&str; 4] = [".so", ".node", ".pyc", ".pth"];

/// A file of the worker folder that a VM gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Its path in the VM.
    pub at: String,
    /// The file, as `cases.json` names it: a path from the worker folder.
    pub from: String,
    /// What it has (see [`read`]).
    pub content: FixtureFile,
}

/// The `files` of `owner`, which are not read yet. `why_not` says why no file goes to a path.
pub fn placed(
    files: Option<&Json>,
    owner: &str,
    why_not: impl Fn(&str) -> Option<String>,
) -> Result<Vec<Placed>, String> {
    let files = match files {
        None => return Ok(Vec::new()),
        Some(Json::Object(files)) => files,
        Some(_) => {
            return Err(format!(
                "the `files` of {owner} must be an object: a path in the VM, and a path from the \
                 worker folder."
            ));
        }
    };
    if files.len() > FILES_MAX {
        return Err(format!(
            "the `files` of {owner} has {} files, and the most is {FILES_MAX}.",
            files.len()
        ));
    }
    let one = |(at, from): (&String, &Json)| {
        if let Some(why) = why_not(at) {
            return Err(format!("the `files` of {owner} has `{at}`: {why}."));
        }
        let from = from.as_str().filter(|from| is_inside(from)).ok_or_else(|| {
            format!(
                "the file for `{at}` must be the path of a file in the worker folder, and it is `{}`.",
                py_str(from)
            )
        })?;
        // `source` has the hash of each file, and the check writes `source` in this one.
        if name_in_source(from) == INTERFACE_FILE {
            return Err(format!(
                "the file for `{at}` is the {INTERFACE_FILE} of the worker, which the check writes. \
                 Use a copy with another name."
            ));
        }
        Ok(Placed {
            at: at.clone(),
            from: from.to_string(),
            content: FixtureFile::default(),
        })
    };
    files.iter().map(one).collect()
}

/// The file `from` of the worker `folder`, of at most `most` bytes: a regular file of the project.
pub fn read(folder: &Path, from: &str, most: u64) -> Result<FixtureFile, String> {
    let mut gate = Gate::of(folder).map_err(|error| error.to_string())?;
    let path = gate.folder().join(from);
    if !path.exists() {
        return Err("the worker folder has no such file".into());
    }
    gate.pass_setup(&path, most)?;
    let file = gate.open(&path).map_err(|error| error.to_string())?;
    file.fixture().map_err(|error| error.to_string())
}

/// The files as `source` names them, and the hashes of what the check uses.
pub fn in_source(files: &[Placed]) -> impl Iterator<Item = (String, String)> {
    let named = |file: &Placed| (name_in_source(&file.from), digest(file.content.bytes()));
    files.iter().map(named)
}

/// The `files` of a run with these `cases`, which are not read yet.
pub fn of_run(files: Option<&Json>, cases: &[Case]) -> Result<Vec<Placed>, String> {
    let files = placed(files, "a run", |at| not_in_worker(at).map(String::from))?;
    for file in &files {
        let below =
            |other: &&Placed| other.at != file.at && Path::new(&other.at).starts_with(&file.at);
        if let Some(other) = files.iter().find(below) {
            return Err(format!(
                "the `files` of a run has `{}` and `{}`: a file cannot be a folder too.",
                file.at, other.at
            ));
        }
        let mocked = |case: &&Case| {
            file_mocks(&case.mocks)
                .iter()
                .any(|mock| mock.path == file.at)
        };
        if let Some(case) = cases.iter().find(mocked) {
            return Err(format!(
                "the `files` of a run has `{}`, and case `{}` has a `file` mock at this path. Use \
                 only one of them.",
                file.at, case.name
            ));
        }
    }
    Ok(files)
}

/// Reads the `files` of the run `run`.
pub fn read_of_run(folder: &Path, run: &str, files: &mut [Placed]) -> Result<(), FxError> {
    let mut left = RUN_BUDGET;
    for file in files {
        let bad = |why: String| {
            FxError::bad(format!(
                "the file {} in the `files` of the run `{run}`: {why}.",
                file.from
            ))
        };
        file.content = read(folder, &file.from, RUN_BUDGET).map_err(bad)?;
        left = left
            .checked_sub(file.content.bytes().len() as u64)
            .ok_or_else(|| {
                bad(format!(
                    "with it, the files are larger than {} MiB together",
                    RUN_BUDGET >> 20
                ))
            })?;
    }
    Ok(())
}

/// Why no file of a run goes to `at` in the VM of the worker under test. A file there is only
/// data: code that the scan did not read, or another manifest, can change what the worker runs.
fn not_in_worker(at: &str) -> Option<&'static str> {
    let names: Vec<&str> = at.split('/').skip(1).collect();
    let is_full = at.starts_with('/')
        && !names.iter().any(|name| ["", ".", ".."].contains(name))
        && !at.contains(char::is_control);
    let (true, Some(name)) = (is_full, names.last()) else {
        return Some("it must be the full path of a file, with no `.` and no `..`");
    };
    let path = Path::new(at);
    if SYSTEM_FOLDERS.iter().any(|system| path.starts_with(system)) {
        return Some(
            "a folder of the system is for the image. Use a path such as /work/x or /tmp/x",
        );
    }
    if *name == INTERFACE_FILE {
        return Some("the check gives the worker its own file with this name");
    }
    let ends = |end: &&str| name.ends_with(end);
    if LOADED.iter().any(ends) {
        return Some("it has a name of compiled code, which the check does not read");
    }
    // Another folder, as /tmp, can have code as data: a worker that reads repositories.
    let can_import = path.starts_with(WORK) || names.len() == 1 || names[0] == "node_modules";
    if !can_import {
        return None;
    }
    if names.iter().any(|name| NOT_SOURCE.contains(name)) {
        return Some("it has a name that the check leaves out of the worker folder");
    }
    if LANGUAGES.iter().map(|(end, _)| end).any(ends) {
        return Some("it has a name of code, which the worker could import. Use a folder in /tmp");
    }
    (FILES.contains(name) || is_setting(name)).then_some(
        "a manifest there can change the code that the worker runs. Use a folder in /tmp",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(files: &str) -> Result<Vec<Placed>, String> {
        let files: Json = serde_json::from_str(files).expect("JSON");
        of_run(Some(&files), &[])
    }

    #[test]
    fn a_file_has_a_place_in_the_vm_and_one_in_the_worker_folder() {
        assert_eq!(of_run(None, &[]), Ok(Vec::new()));
        let files = run(r#"{"/work/x.db": "tests/x.bin", "/tmp/a b/y": "y"}"#).expect("files");
        let names = |file: &Placed| (file.at.clone(), file.from.clone());
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            Vec::from_iter(files.iter().map(names)),
            [pair("/work/x.db", "tests/x.bin"), pair("/tmp/a b/y", "y")]
        );
        for bad in [r#""../a""#, r#""/etc/passwd""#, r#""""#, "1", "null"] {
            let why = run(&format!(r#"{{"/tmp/a": {bad}}}"#)).expect_err(bad);
            assert!(why.contains("in the worker folder"), "{bad}: {why}");
        }
        let many = (0..33).map(|n| format!(r#""/tmp/{n}": "a""#));
        let many = format!("{{{}}}", Vec::from_iter(many).join(", "));
        for (files, why) in [
            ("[]", "the `files` of a run must be an object"),
            (&many, "has 33 files, and the most is 32"),
            // Its hash is in the file itself: `source` would never be right.
            (r#"{"/tmp/a": "./interface.json"}"#, "Use a copy"),
            (r#"{"/tmp/a": "a", "/tmp/a/b": "b"}"#, "cannot be a folder"),
        ] {
            let refused = run(files).expect_err(why);
            assert!(refused.contains(why), "{refused}");
        }
    }

    #[test]
    fn a_place_is_for_data() {
        for good in [
            "/work/x.db",
            "/work/data/x.json",
            "/tmp/x",
            "/root/.config/x.toml",
            "/data/x.sql",
            // A worker that reads repositories.
            "/tmp/repo/src/a.ts",
            "/tmp/repo/package.json",
            "/tmp/repo/node_modules/a/index.js",
        ] {
            assert_eq!(not_in_worker(good), None, "{good}");
        }
        for (bad, why) in [
            ("", "full path"),
            ("a", "full path"),
            ("/", "full path"),
            ("/tmp/", "full path"),
            ("/tmp//a", "full path"),
            ("/tmp/./a", "full path"),
            ("/tmp/../etc/a", "full path"),
            ("/tmp/a\nM\t/tmp/b", "full path"),
            ("/etc/hosts", "of the system"),
            ("/usr/lib/python3/dist-packages/a", "of the system"),
            ("/run/.iii-fx/old", "of the system"),
            ("/proc/1/mem", "of the system"),
            ("/var/lib/a", "of the system"),
            ("/work/interface.json", "its own file"),
            ("/tmp/interface.json", "its own file"),
            ("/work/a.cpython-312-x86_64-linux-gnu.so", "compiled code"),
            (
                "/root/.local/lib/python3.12/site-packages/a.pth",
                "compiled code",
            ),
            ("/work/src/a.ts", "name of code"),
            ("/work/a.py", "name of code"),
            ("/a.js", "name of code"),
            ("/work/node_modules/a/data", "leaves out"),
            ("/node_modules/a/data", "leaves out"),
            ("/work/cases.json", "leaves out"),
            ("/work/package.json", "manifest"),
            ("/package.json", "manifest"),
            ("/work/sub/tsconfig.json", "manifest"),
        ] {
            let refused = not_in_worker(bad).unwrap_or("none");
            assert!(refused.contains(why), "{bad:?}: {refused}");
        }
    }

    #[test]
    fn only_a_file_of_the_project_goes_to_the_vm() {
        let top = tempfile::tempdir().expect("a folder");
        let folder = top.path().join("w");
        std::fs::create_dir_all(folder.join(".git")).expect("a repository");
        std::fs::create_dir(folder.join("dir")).expect("a folder");
        let write = |name: &str, bytes: &[u8]| {
            std::fs::write(folder.join(name), bytes).expect("a file");
        };
        std::fs::write(top.path().join("secret"), "1").expect("a file");
        write("x.bin", &[0, 255, 1]);
        write(".env", b"A=1");
        write("local.db", b"1");
        write(".gitignore", b"*.db\n");
        write("most", &vec![0; RUN_BUDGET as usize]);
        write("big", &vec![0; RUN_BUDGET as usize + 1]);
        #[cfg(unix)]
        std::os::unix::fs::symlink(top.path().join("secret"), folder.join("link")).expect("a link");
        let read = |files: &str| {
            let mut files = run(files).expect("files");
            read_of_run(&folder, "native", &mut files).map(|()| files)
        };

        let good = read(r#"{"/tmp/x": "x.bin"}"#).expect("a file");
        assert_eq!(good[0].content.bytes(), [0, 255, 1]);
        read(r#"{"/tmp/x": "most"}"#).expect("20 MiB");
        for (files, why) in [
            (r#"{"/tmp/x": "none"}"#, "none"),
            (r#"{"/tmp/x": "dir"}"#, "dir"),
            (r#"{"/tmp/x": ".env"}"#, ".env"),
            (r#"{"/tmp/x": "local.db"}"#, "local.db"),
            (r#"{"/tmp/x": "big"}"#, "big"),
            (r#"{"/tmp/x": "most", "/tmp/y": "x.bin"}"#, "x.bin"),
            #[cfg(unix)]
            (r#"{"/tmp/x": "link"}"#, "link"),
        ] {
            let refused = read(files).expect_err(files);
            assert!(matches!(refused, FxError::BadRequest(_)), "{refused:?}");
            let begin = format!("the file {why} in the `files` of the run `native`: ");
            assert!(refused.to_string().starts_with(&begin), "{refused}");
        }
    }
}
