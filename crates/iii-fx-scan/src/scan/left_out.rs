// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A JavaScript or Python file that needs too much work (see [`crate::MOST_STEPS`]). The scan
//! leaves out its code. That code can run in each function whose handler is in the same
//! language, and code has too many ways to load a file: none of them is read in full.

use anyhow::Result;

use super::{Scanner, Scopes};
use crate::lang::{Id, Lang, Site};
use crate::source::Source;
use crate::tree::{N, unquote};
use crate::{Call, START, Unread};

const WHY: &str = "the scan does not read this file, because it needs too much work";

/// What the scan keeps of a file that it leaves out.
pub(super) struct LeftOut {
    file: usize,
    name: String,
    lang: Lang,
    /// The line and the id of each registration.
    registrations: Vec<(usize, Option<String>)>,
}

impl LeftOut {
    /// Takes the code out of the file `file`.
    pub(super) fn of(file: usize, source: &mut Source) -> Result<Self> {
        let lang = source.lang();
        let registration = |site: Site| {
            let id = match site.id {
                Id::Written(id) => unquote(Some(id)),
                _ => None,
            };
            (site.call.first_line(), id.filter(|id| !id.is_empty()))
        };
        let sites = lang.registrations(N::new(source.root(), &source.code));
        let registrations = sites.into_iter().map(registration).collect();
        source.empty()?;
        Ok(Self {
            file,
            name: source.name.clone(),
            lang,
            registrations,
        })
    }

    /// The code at the line `line` that the scan does not read, for the function `id`.
    fn unread(&self, line: usize, id: Option<String>) -> Unread {
        Unread {
            file: self.name.clone(),
            line,
            id,
            why: WHY.to_string(),
        }
    }
}

/// The files to leave out after `runs` scans that did too much: the ones with the most work,
/// until the other ones have a half of `most_steps`, then a quarter, and so on. So a worker
/// with many large files needs few scans.
pub(super) fn too_large(
    steps: &[usize],
    left_out: &[LeftOut],
    most_steps: usize,
    runs: u32,
) -> Vec<usize> {
    let known = |file: &usize| left_out.iter().any(|out| out.file == *file);
    let mut files: Vec<usize> = (0..steps.len()).filter(|file| !known(file)).collect();
    files.retain(|file| steps[*file] > 0);
    files.sort_by_key(|file| (std::cmp::Reverse(steps[*file]), *file));
    let mut rest: usize = files.iter().map(|file| steps[*file]).sum();
    let most = most_steps.checked_shr(runs).unwrap_or(0);
    let mut out = Vec::new();
    for file in files {
        if !out.is_empty() && rest <= most {
            break;
        }
        rest -= steps[file];
        out.push(file);
    }
    out
}

/// The names of the files, in their order.
pub(super) fn names(left_out: &[LeftOut]) -> Vec<String> {
    let mut names: Vec<_> = left_out.iter().map(|out| out.name.clone()).collect();
    names.sort();
    names
}

/// The code of a file runs at the start too: a call that is not known.
pub(super) fn calls(left_out: &[LeftOut]) -> impl Iterator<Item = Call> + '_ {
    left_out.iter().map(|out| Call {
        file: out.name.clone(),
        line: 1,
        target: None,
        how: "not known".to_string(),
        text: String::new(),
        functions: vec![START.to_string()],
    })
}

impl Scanner<'_> {
    /// The work on each file, when the scan did too much.
    pub(super) fn over(&self) -> Option<Vec<usize>> {
        let over = self.scopes.iter().any(Scopes::over);
        over.then(|| self.scopes.iter().map(Scopes::steps).collect())
    }

    /// The registrations of the files, and each function with a handler in the language of one.
    pub(super) fn unread_of(&self, left_out: &[LeftOut]) -> Vec<Unread> {
        let mut unread = Vec::new();
        for out in left_out {
            let registrations = out.registrations.iter().cloned();
            unread.extend(registrations.map(|(line, id)| out.unread(line, id)));
        }
        for (id, handlers) in &self.handlers {
            let of_lang = |out: &&LeftOut| {
                let mut langs = handlers.iter().map(|(file, _)| self.langs[*file]);
                langs.any(|lang| lang == out.lang)
            };
            // One line for each function: the warning names all the files.
            let first = left_out.iter().filter(of_lang).min_by_key(|out| &out.name);
            unread.extend(first.map(|out| out.unread(1, Some(id.clone()))));
        }
        unread
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;

    use super::super::scan;
    use crate::{Scan, source_files};

    const JS: &str = "export const save = (r) => iii.call({ function_id: 'db::save' })\n";
    const PY: &str = "def save(r):\n    return iii.call({'function_id': 'db::save'})\n";
    const JS_LIST: &str =
        "iii.registerFunction('u::list', (r) => iii.call({ function_id: 'db::list' }))\n";
    const PY_LIST: &str = "def list(r):\n    return iii.call({'function_id': 'db::list'})\n\
                           iii.register_function('u::list', list)\n";
    const GO_LIST: &str = "package main\n\nfunc list(p any) any { return p }\n\n\
                           func main() { iii.RegisterFunction(\"u::list\", list) }\n";

    /// `start`, and code that does nothing.
    fn large(file: &str, start: &str) -> String {
        let filler = |at: usize| match file.ends_with(".py") {
            true => format!("def filler{at}(a):\n    return a.field{at} + {at}\n"),
            false => format!("function filler{at}(a) {{ return a.field{at} + {at} }}\n"),
        };
        start.to_string() + &(0..400).map(filler).collect::<String>()
    }

    /// The scan of `files`, where the first one is large, with a limit that leaves it out.
    fn scan_of(files: &[(&str, &str)]) -> Scan {
        let folder = tempfile::tempdir().unwrap();
        for (at, (name, code)) in files.iter().enumerate() {
            let path = folder.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let code = match at {
                0 => large(name, code),
                _ => code.to_string(),
            };
            fs::write(path, code).unwrap();
        }
        assert_eq!(source_files(folder.path()).unwrap().len(), files.len());
        let limited = || scan(folder.path(), None, Some("u"), &BTreeSet::new(), 30_000).unwrap();
        let found = limited();
        assert_eq!(found.left_out, [files[0].0]);
        // The limit counts work and not time: the same worker gives the same bytes.
        let bytes = |scan: &Scan| serde_json::to_string(scan).unwrap();
        assert_eq!(bytes(&found), bytes(&limited()));
        found
    }

    /// The functions that the scan does not read in full.
    fn unread(scan: &Scan) -> BTreeMap<&str, usize> {
        let unread = scan.unread.iter();
        unread
            .map(|unread| (unread.id.as_deref().unwrap_or("?"), unread.line))
            .collect()
    }

    #[test]
    fn a_file_over_the_limit_makes_each_function_of_its_language_unknown() {
        let import = format!("import {{ save }} from './lib'\n{JS_LIST}");
        let cases = [
            ("lib/big.js", JS, "index.js", JS_LIST, true),
            ("lib/big.js", JS, "index.js", import.as_str(), true),
            ("page/big.ts", JS, "index.mjs", JS_LIST, true),
            ("big.py", PY, "main.py", PY_LIST, true),
            // The code of another language does not run it.
            ("page/big.js", JS, "main.py", PY_LIST, false),
            ("page/big.js", JS, "main.go", GO_LIST, false),
            ("tools/big.py", PY, "index.js", JS_LIST, false),
        ];
        for (big, code, index, functions, lowers) in cases {
            let scan = scan_of(&[(big, code), (index, functions)]);
            let expected: &[_] = if lowers { &[("u::list", 1)] } else { &[] };
            assert_eq!(
                unread(&scan),
                expected.iter().copied().collect(),
                "{big} {index}"
            );
            let start = scan.calls.iter().filter(|call| call.functions == ["start"]);
            let start: Vec<_> = start
                .map(|call| (&*call.file, call.line, &call.target))
                .collect();
            assert_eq!(start, [(big, 1, &None)], "{big} {index}");
        }
    }

    #[test]
    fn the_scan_does_not_know_the_functions_of_a_file_over_the_limit() {
        let big = format!("{JS}iii.registerFunction('u::big', save)\n");
        let scan = scan_of(&[("big.js", &big), ("index.js", JS_LIST)]);
        assert_eq!(
            unread(&scan),
            BTreeMap::from([("u::big", 2), ("u::list", 1)])
        );
    }

    #[test]
    fn many_files_over_the_limit_need_few_scans() {
        let folder = tempfile::tempdir().unwrap();
        for at in 0..12 {
            let name = format!("big{at}.js");
            fs::write(folder.path().join(&name), large(&name, JS)).unwrap();
        }
        fs::write(folder.path().join("index.js"), JS_LIST).unwrap();
        for (limit, left_out) in [(1_000_000, 0), (60_000, 11), (30_000, 12), (1, 13)] {
            let scan = scan(folder.path(), None, Some("u"), &BTreeSet::new(), limit).unwrap();
            assert!(
                scan.left_out.len() >= left_out,
                "{limit}: {:?}",
                scan.left_out
            );
            let known = !unread(&scan).contains_key("u::list");
            assert_eq!(known, left_out == 0, "{limit}: {:?}", scan.unread);
        }
    }

    /// The count of the steps follows the time of the scan.
    #[test]
    fn the_limit_counts_a_long_expression_and_a_name_of_many_functions() {
        // Each `a` goes up to the whole expression.
        let long = format!(
            "const a = {{ function_id: 'db::a' }}\niii.registerFunction('u::list', () => \
             iii.call({}))\n",
            vec!["a"; 2_000].join(" || ")
        );
        // Each call of `t` or `u` is one of all the functions with that name.
        let named = |at: usize| {
            format!(
                "function m{at}() {{ function t(id) {{ return u(id) }}\n\
                 function u(id) {{ return iii.call({{ function_id: id }}) }}\n return t }}\n"
            )
        };
        let named = JS_LIST.to_string() + &(0..400).map(named).collect::<String>();
        for (code, limit, over) in [(long, 3_000_000, true), (named, 1_000_000, false)] {
            let folder = tempfile::tempdir().unwrap();
            fs::write(folder.path().join("index.js"), code).unwrap();
            let scan = scan(folder.path(), None, Some("u"), &BTreeSet::new(), limit).unwrap();
            assert_eq!(scan.left_out.len(), over as usize, "{limit}");
        }
    }
}
