// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions and closures of a file: which one is around a line.

use iii_fx_scan::{Scan, scan};

fn found(file: &str, code: &str) -> Scan {
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join(file);
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("src");
    std::fs::write(path, code).expect("write");
    scan(folder.path(), None).expect("the scan")
}

fn bodies(found: &Scan, file: &str) -> Vec<(usize, usize)> {
    let bodies = found.bodies.get(file).into_iter().flatten();
    bodies.copied().collect()
}

#[test]
fn a_closure_that_a_function_registers_is_one_of_its_own() {
    let found = found(
        "src/main.rs",
        r#"use iii_sdk::{RegisterFunction, register_worker};

fn register(iii: &iii_sdk::III, id: &str) {
    iii.register_function(
        "w::a",
        RegisterFunction::new(|input: Value| {
            keep(&input)
        }),
    );
}

fn keep(input: &Value) -> Result<Value, String> {
    std::fs::write("/data/a", "a").map_err(|e| e.to_string())?;
    Ok(Value::Null)
}
"#,
    );
    assert_eq!(
        bodies(&found, "src/main.rs"),
        [(3, 10), (6, 8), (12, 15), (13, 13)]
    );
}

#[test]
fn a_line_of_the_top_of_a_file_is_in_no_function() {
    let found = found(
        "src/index.ts",
        r#"import { registerWorker } from 'iii-sdk'
const iii = registerWorker('ws://localhost:49134')
iii.registerFunction(
  'w::a',
  async (input) => {
    return keep(input)
  },
)
function keep(input) {
  return input
}
"#,
    );
    assert_eq!(bodies(&found, "src/index.ts"), [(5, 7), (9, 11)]);
}

/// The line of `def` runs at the start, with its decorator and its defaults.
#[test]
fn a_function_of_python_starts_after_its_def() {
    let found = found(
        "main.py",
        r#"def keep(
    key,
    rows=(),
):
    """Keeps it."""
    rows = sorted(rows, key=lambda row: row.id)
    return rows

def one(row): return row
"#,
    );
    assert_eq!(bodies(&found, "main.py"), [(5, 7), (6, 6), (9, 9)]);
}
