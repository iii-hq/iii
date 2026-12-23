// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The files with JSX (`.tsx`, `.jsx`). Most of them are the page of the worker: code for a
//! browser, in a bundle. Its functions and its registrations are not the ones of the worker,
//! and the scan finds a function by its name. So the scan reads such a file only when code of
//! the package of the worker imports it, also through other files:
//!
//! ```text
//! src/index.ts      import { Order } from './mail/order'    src/mail/order.tsx is read
//! ui/page.tsx       no import of it                         not read
//! ui/package.json   another package                         its imports do not count
//! ```
//!
//! A worker that runs a file that is not read gets an ERROR of the check.

use std::path::Path;

use crate::lang::{module_name, module_path};
use crate::source::Source;
use crate::tree::{N, unquote};

/// Takes the files with JSX that the package in `folder` does not import out of `files`.
pub(crate) fn leave_out(folder: &Path, files: &mut Vec<Source>) {
    let jsx = |src: &Source| src.name.ends_with(".tsx") || src.name.ends_with(".jsx");
    if !files.iter().any(jsx) {
        return;
    }
    let in_a_package = |src: &Source| {
        let folders = Path::new(&src.name).ancestors().skip(1);
        let mut below = folders.filter(|dir| !dir.as_os_str().is_empty());
        below.any(|dir| folder.join(dir).join("package.json").is_file())
    };
    let code = (0..files.len()).filter(|&at| files[at].language == "javascript");
    let (mut todo, mut left): (Vec<usize>, Vec<usize>) =
        code.partition(|&at| !jsx(&files[at]) && !in_a_package(&files[at]));
    while let Some(at) = todo.pop() {
        for module in modules(&files[at]) {
            let Some((path, whole)) = module_path(&files[at].name, &module) else {
                continue;
            };
            left.retain(|&to| {
                let folders = module_name(&files[to].name).strip_suffix(path.as_str());
                let named = folders.is_some_and(|f| f.is_empty() || !whole && f.ends_with('/'));
                if named {
                    todo.push(to);
                }
                !named
            });
        }
    }
    let mut at = 0..;
    files.retain(|src| {
        let left = at.next().is_some_and(|at| left.contains(&at));
        !(left && jsx(src))
    });
}

/// The modules that the code imports: `import`, `export .. from`, `require(..)`, `import(..)`.
fn modules(src: &Source) -> Vec<String> {
    let nodes = N::new(src.root(), &src.code).walk();
    nodes
        .filter_map(|node| match node.kind() {
            "import_statement" | "export_statement" | "import_require_clause" => {
                unquote(node.field("source"))
            }
            "call_expression" => {
                let function = node.field("function")?;
                let loads = function.kind() == "import"
                    || function.kind() == "identifier" && function.text() == "require";
                let given = loads.then(|| node.field("arguments"))??;
                unquote(given.named().first().copied())
            }
            _ => None,
        })
        .collect()
}
