//! iii fx: the `interface.json` of the worker.
//!
//! The check writes the file: for each function, its effects, its grade and
//! the laws that its author states. The SDK reads it once, when the worker
//! starts, and sends each function's entry with its registration. The worker
//! writes no code for this. The entry's `request` and `response` are the
//! function's schemas when its registration has none.
//!
//! The file is the one that `III_INTERFACE` names (empty: no file). Without
//! the variable, the SDK goes up from the folder of the program and stops at
//! the first folder with `interface.json` or `iii.worker.yaml`.

use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde_json::{Value, json};

/// The path of the file. Compose sets it for each worker that it starts.
pub(crate) const INTERFACE_ENV: &str = "III_INTERFACE";
const INTERFACE_FILE: &str = "interface.json";
const WORKER_FILE: &str = "iii.worker.yaml";

/// Where the file of the worker is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Located {
    /// No file: the functions register without effects, with no warning.
    Nothing,
    /// The file that `III_INTERFACE` names. It must exist.
    Named(PathBuf),
    /// The file found above the folder of the program.
    Found(PathBuf),
}

/// Finds the file. `env` is the value of `III_INTERFACE` (`None`: not set).
pub(crate) fn locate(env: Option<&str>, program_dir: Option<&Path>) -> Located {
    match env {
        Some("") => return Located::Nothing,
        Some(path) => return Located::Named(PathBuf::from(path)),
        None => {}
    }
    let mut dir = program_dir;
    while let Some(folder) = dir {
        let file = folder.join(INTERFACE_FILE);
        if file.is_file() {
            return Located::Found(file);
        }
        // The folder of a worker: the file of another project is never taken.
        if folder.join(WORKER_FILE).is_file() {
            return Located::Nothing;
        }
        dir = folder.parent();
    }
    Located::Nothing
}

/// The folder of the running program, with links resolved.
fn program_dir() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let program = program.canonicalize().unwrap_or(program);
    program.parent().map(Path::to_path_buf)
}

/// The entry of one function that a registration takes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    /// `{list, grade, laws, earned_by, throws}`, as the engine reads it.
    effects: Value,
    /// The request schema: `None` when the entry has none, or `null`.
    request: Option<Value>,
    /// The response schema: `None` when the entry has none, or `null`.
    response: Option<Value>,
}

/// The entries of the file, by function id, read once.
#[derive(Debug, Default)]
pub(crate) struct Interface {
    /// `None`: no file, or an invalid one.
    functions: Option<HashMap<String, Entry>>,
    /// The ids that already warned that they are not in the file.
    warned: Mutex<HashSet<String>>,
}

impl Interface {
    /// Reads the file of this process. The text is a warning to log.
    pub(crate) fn from_env() -> (Self, Option<String>) {
        let env = std::env::var(INTERFACE_ENV).ok();
        Self::load(&locate(env.as_deref(), program_dir().as_deref()))
    }

    /// Reads the file. An invalid file gives a warning, and no entries.
    pub(crate) fn load(located: &Located) -> (Self, Option<String>) {
        let path = match located {
            Located::Nothing => return (Self::default(), None),
            Located::Named(path) | Located::Found(path) => path,
        };
        let read = std::fs::read_to_string(path).map_err(|error| match error.kind() {
            ErrorKind::NotFound => format!("{INTERFACE_ENV} names a file that does not exist"),
            _ => error.to_string(),
        });
        match read.and_then(|text| parse(&text)) {
            Ok(functions) => (
                Self {
                    functions: Some(functions),
                    ..Self::default()
                },
                None,
            ),
            Err(reason) => (
                Self::default(),
                Some(format!(
                    "fx: {} is not a valid interface ({reason}); the functions register without effects",
                    path.display()
                )),
            ),
        }
    }

    /// The `effects` of a registration of `function_id`. The text is a
    /// warning to log: the function is not in the file. It comes once by id.
    pub(crate) fn effects(&self, function_id: &str) -> (Option<Value>, Option<String>) {
        let Some(functions) = &self.functions else {
            return (None, None);
        };
        if let Some(entry) = functions.get(function_id) {
            return (Some(entry.effects.clone()), None);
        }
        let first = self
            .warned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(function_id.to_string());
        let warning = first.then(|| {
            format!(
                "fx: {function_id} is not in interface.json; it registers without effects (unknown)"
            )
        });
        (None, warning)
    }

    /// The `request` and `response` schemas of `function_id` in the file.
    /// A registration takes each one that it has none of: after the options
    /// and the handler's types. No warning: [`effects`](Self::effects) warns.
    pub(crate) fn schemas(&self, function_id: &str) -> (Option<Value>, Option<Value>) {
        self.functions
            .as_ref()
            .and_then(|functions| functions.get(function_id))
            .map_or((None, None), |entry| {
                (entry.request.clone(), entry.response.clone())
            })
    }
}

/// The entry of each function: its effects as the engine reads them,
/// `{list, grade, laws, earned_by, throws}`, and its schemas. The SDK checks only the file; the
/// engine checks each entry.
fn parse(text: &str) -> Result<HashMap<String, Entry>, String> {
    let file: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let entries = file
        .get("functions")
        .and_then(Value::as_array)
        .ok_or("the file has no `functions` list")?;
    let mut functions = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| format!("functions[{index}] has no `id`"))?;
        let key = |name: &str| entry.get(name).cloned().unwrap_or(Value::Null);
        // A `null` schema is no schema.
        let schema = |name: &str| entry.get(name).filter(|value| !value.is_null()).cloned();
        // A bad git merge can leave two entries of one function.
        if functions.contains_key(id) {
            return Err(format!("functions[{index}] repeats the id `{id}`"));
        }
        let mut effects =
            json!({ "list": key("effects"), "grade": key("grade"), "laws": key("laws") });
        // What a tool did to know the effects. The engine gives the grade for it.
        if let Some(by) = entry.get("earned_by").filter(|by| !by.is_null()) {
            effects["earned_by"] = by.clone();
        }
        // The codes of the errors that the function ends with.
        if let Some(throws) = entry.get("throws").filter(|throws| !throws.is_null()) {
            effects["throws"] = throws.clone();
        }
        functions.insert(
            id.to_string(),
            Entry {
                effects,
                request: schema("request"),
                response: schema("response"),
            },
        );
    }
    Ok(functions)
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
            let dir = std::env::temp_dir().join(format!("iii-fx-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The cases that every SDK runs: `sdk/fixtures/fx/interface-cases.json`.
    #[test]
    fn the_shared_cases() {
        let cases: Value = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../fixtures/fx/interface-cases.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let cases = cases["cases"].as_array().unwrap();
        assert!(cases.len() >= 8);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let root = TempDir::new();
            let write = |files: &Value| {
                for (path, content) in files.as_object().unwrap() {
                    let path = root.path().join(path);
                    match content {
                        Value::Null => std::fs::remove_file(&path).unwrap(),
                        Value::String(text) => {
                            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                            std::fs::write(&path, text).unwrap();
                        }
                        json => {
                            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                            std::fs::write(&path, json.to_string()).unwrap();
                        }
                    }
                }
            };
            write(&case["files"]);
            let program = root.path().join(case["program"].as_str().unwrap());
            std::fs::create_dir_all(&program).unwrap();
            let env = case.get("env").map(|env| match env.as_str().unwrap() {
                "" => String::new(),
                path => root.path().join(path).to_string_lossy().into_owned(),
            });

            let (interface, start_warning) =
                Interface::load(&locate(env.as_deref(), Some(&program)));
            assert_eq!(
                start_warning.is_some(),
                case["expect"]["start_warning"].as_bool().unwrap(),
                "{name}: {start_warning:?}"
            );
            if let Some(reason) = case["expect"]["reason"].as_str() {
                assert!(
                    start_warning.as_deref().unwrap().contains(reason),
                    "{name}: {start_warning:?}"
                );
            }
            if let Some(after) = case.get("after_start") {
                write(after);
            }
            let mut effects = serde_json::Map::new();
            let mut warned = Vec::new();
            for id in case["register"].as_array().unwrap() {
                let id = id.as_str().unwrap();
                let (sent, warning) = interface.effects(id);
                if start_warning.is_some() {
                    assert_eq!(interface.schemas(id), (None, None), "{name}");
                }
                effects.insert(id.to_string(), sent.unwrap_or(Value::Null));
                if warning.is_some() {
                    warned.push(Value::from(id));
                }
            }
            assert_eq!(Value::Object(effects), case["expect"]["effects"], "{name}");
            assert_eq!(Value::Array(warned), case["expect"]["warned"], "{name}");
        }
    }
}
