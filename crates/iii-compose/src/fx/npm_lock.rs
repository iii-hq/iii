// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The lock file of npm in a VM of the check. npm names a folder out of the project by the
//! shortest path to it. A VM has the worker at `/work`, less deep than on the host, so npm looks
//! there for another name of the library `worker-clients`, and does not install without it.
//!
//! ```text
//! the lock of workers/orders         in the VM, from /work            the name that npm makes there
//! ../../worker-clients/javascript ─▶ /worker-clients/javascript ─▶ ../worker-clients/javascript
//! ```
//!
//! Only the copy that goes to the VM changes. The hashes are of the file of the user.

use std::path::Path;

use indexmap::IndexMap;
use serde_json::value::{RawValue, to_raw_value};

use super::clients::guest_path_in;
use super::source::relative;

/// The names of a lock file of npm.
const LOCKS: [&str; 2] = ["package-lock.json", "npm-shrinkwrap.json"];

/// An object with its order, and the text of each value.
type Object = IndexMap<String, Box<RawValue>>;

/// The folder of the lock file `name`, a path from the worker folder `home`. None for another file.
pub fn folder_of(home: &str, name: &str) -> Option<String> {
    let (folder, file) = name.rsplit_once('/').unwrap_or(("", name));
    LOCKS.contains(&file).then(|| guest_path_in(home, folder))?
}

/// The lock `text` of a project at `folder` of a VM, which has the library at `places`: each name
/// of a folder of the library as npm makes it from there. The other values keep their text. None
/// when there is nothing to change, or when it does not read as a lock.
pub fn in_vm(text: &[u8], folder: &str, places: &[String]) -> Option<Vec<u8>> {
    let mut lock: Object = serde_json::from_slice(text).ok()?;
    let packages: Object = serde_json::from_str(lock.get("packages")?.get()).ok()?;
    let count = packages.len();
    let mut changed = false;
    let mut moved = Object::with_capacity(count);
    for (name, package) in packages {
        let package = match link_in_vm(&package, folder, places) {
            Some(link) => {
                changed = true;
                link
            }
            None => package,
        };
        let name = match path_in_vm(&name, folder, places) {
            Some(path) => {
                changed = true;
                path
            }
            None => name,
        };
        moved.insert(name, package);
    }
    // Two folders of the host with one place in the VM: npm tells what is wrong.
    if !changed || moved.len() != count {
        return None;
    }
    lock.insert("packages".into(), to_raw_value(&moved).ok()?);
    serde_json::to_vec(&lock).ok()
}

/// The `package` of a lock with the `resolved` of its link changed.
fn link_in_vm(package: &RawValue, folder: &str, places: &[String]) -> Option<Box<RawValue>> {
    let mut package: Object = serde_json::from_str(package.get()).ok()?;
    if package.get("link")?.get() != "true" {
        return None;
    }
    let resolved: String = serde_json::from_str(package.get("resolved")?.get()).ok()?;
    let path = path_in_vm(&resolved, folder, places)?;
    package.insert("resolved".into(), to_raw_value(&path).ok()?);
    to_raw_value(&package).ok()
}

/// The shortest path from `folder` to what `path` reads there, for a path out of the project to
/// one of `places`. None when it is `path`.
fn path_in_vm(path: &str, folder: &str, places: &[String]) -> Option<String> {
    let at = guest_path_in(folder, path.starts_with("../").then_some(path)?)?;
    let at = Path::new(&at);
    if !places.iter().any(|place| at.starts_with(place)) {
        return None;
    }
    let shortest = relative(Path::new(folder), at);
    (shortest != path).then_some(shortest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// A lock as npm 10 writes it, with the library at `library` from the worker folder.
    fn lock(library: &str) -> String {
        format!(
            r#"{{
  "name": "orders",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {{
    "": {{
      "name": "orders",
      "dependencies": {{
        "ms": "2.1.3",
        "worker-clients": "file:{library}/javascript"
      }}
    }},
    "{library}/javascript": {{
      "name": "worker-clients",
      "version": "0.0.0"
    }},
    "node_modules/ms": {{
      "version": "2.1.3",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA=="
    }},
    "node_modules/worker-clients": {{
      "resolved": "{library}/javascript",
      "link": true
    }}
  }}
}}
"#
        )
    }

    /// The lock at `folder` of a VM with the library at `places`.
    fn moved(text: &str, folder: &str, places: &[&str]) -> Option<Value> {
        let places: Vec<String> = places.iter().map(|place| place.to_string()).collect();
        let bytes = in_vm(text.as_bytes(), folder, &places)?;
        Some(serde_json::from_slice(&bytes).expect("JSON"))
    }

    #[test]
    fn a_worker_deeper_than_its_vm_gets_the_path_that_npm_makes_there() {
        for library in ["../../worker-clients", "../../../worker-clients"] {
            let text = lock(library);
            let changed = moved(&text, "/work", &["/worker-clients"]).expect("a change");
            // Only the key and the link: `package.json` has the text of the dependency too.
            let mut wanted: Value = serde_json::from_str(&text).expect("JSON");
            let packages = wanted["packages"].as_object_mut().expect("packages");
            let package = packages.remove(&format!("{library}/javascript"));
            packages.insert(
                "../worker-clients/javascript".into(),
                package.expect("the library"),
            );
            packages["node_modules/worker-clients"]["resolved"] =
                json!("../worker-clients/javascript");
            assert_eq!(changed, wanted, "{library}");
        }
    }

    #[test]
    fn what_is_not_the_library_keeps_its_text_and_its_order() {
        let text = lock("../../worker-clients");
        let bytes = in_vm(text.as_bytes(), "/work", &["/worker-clients".into()]).expect("a change");
        let changed = String::from_utf8(bytes).expect("UTF-8");
        let of = |text: &str| -> Vec<(String, String)> {
            let lock: Object = serde_json::from_str(text).expect("JSON");
            let packages: Object = serde_json::from_str(lock["packages"].get()).expect("JSON");
            let texts = lock
                .into_iter()
                .chain(packages)
                .filter(|(name, _)| name != "packages" && !name.ends_with("worker-clients"));
            texts.map(|(n, value)| (n, value.get().into())).collect()
        };
        let mut wanted = of(&text);
        let library = wanted.iter_mut().find(|(name, _)| name.starts_with(".."));
        library.expect("the library").0 = "../worker-clients/javascript".into();
        assert_eq!(of(&changed), wanted);
    }

    #[test]
    fn a_path_that_npm_finds_in_the_vm_changes_nothing() {
        let places = ["/worker-clients", "/work/worker-clients"];
        for library in [
            "../worker-clients",
            // A worker in the compose folder.
            "worker-clients",
        ] {
            assert_eq!(moved(&lock(library), "/work", &places), None, "{library}");
        }
        // A worker out of the compose folder.
        let place = ["/p/worker-clients"];
        assert_eq!(moved(&lock("../p/worker-clients"), "/work", &place), None);
    }

    #[test]
    fn a_linked_library_has_the_name_of_its_target() {
        let text = lock("../../shared/clients");
        let places = ["/worker-clients", "/shared/clients"];
        let changed = moved(&text, "/work", &places).expect("a change");
        let packages = changed["packages"].as_object().expect("packages");
        assert!(packages.contains_key("../shared/clients/javascript"));
        assert_eq!(
            packages["node_modules/worker-clients"]["resolved"],
            "../shared/clients/javascript"
        );
        assert_eq!(moved(&text, "/work", &places[..1]), None);
    }

    #[test]
    fn only_the_library_changes() {
        let text = lock("../../worker-clients").replace("worker-clients/", "other/");
        assert_eq!(moved(&text, "/work", &["/worker-clients"]), None);
        // A copy of the library, and not a link: npm reads the text of its `resolved` as a path.
        let copy = r#"{"lockfileVersion": 3, "packages": {"node_modules/worker-clients":
            {"resolved": "../../worker-clients/javascript"}}}"#;
        assert_eq!(moved(copy, "/work", &["/worker-clients"]), None);
        // A name that starts as the one of the library.
        let near = lock("../../worker-clients-2");
        assert_eq!(moved(&near, "/work", &["/worker-clients"]), None);
    }

    #[test]
    fn a_lock_that_does_not_read_stays_as_it_is() {
        let two = r#"{"packages": {"../worker-clients/javascript": {}, "../../worker-clients/javascript": {}}}"#;
        // Of npm 6: its `file:` has no trouble.
        let old = r#"{"lockfileVersion": 1, "dependencies": {"worker-clients":
            {"version": "file:../../worker-clients/javascript"}}}"#;
        for text in ["", "{", "[]", "{}", r#"{"packages": []}"#, two, old] {
            assert_eq!(moved(text, "/work", &["/worker-clients"]), None, "{text}");
        }
    }

    #[test]
    fn the_folder_of_a_lock_is_where_npm_runs() {
        for (name, folder) in [
            ("package-lock.json", Some("/work")),
            ("npm-shrinkwrap.json", Some("/work")),
            ("ui/package-lock.json", Some("/work/ui")),
            ("package.json", None),
            ("my-package-lock.json", None),
        ] {
            assert_eq!(folder_of("/work", name).as_deref(), folder, "{name}");
        }
        // From `/work/ui`, two folders up is right.
        let changed = moved(
            &lock("../../../worker-clients"),
            "/work/ui",
            &["/worker-clients"],
        );
        let changed = changed.expect("a change");
        assert!(changed["packages"]["../../worker-clients/javascript"].is_object());
    }
}
