// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions, closures and loops of a file: which one is around a line.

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

/// A loop of `main` goes on in the cases, and the lines before it do not.
#[test]
fn a_loop_is_not_the_function_around_it() {
    for (file, code, expected) in [
        (
            "src/main.rs",
            r#"async fn main() {
    iii.register_function("w::a", RegisterFunction::new_async(a));
    tokio::spawn(async move {
        loop {
            every.tick().await;
        }
    });
    for id in ids {
        iii.remove(id);
    }
    while rx.changed().await.is_ok() {
        tokio::select! {
            _ = every.tick() => count(),
        }
    }
}
"#,
            vec![(1, 16), (3, 7), (4, 6), (8, 10), (11, 15)],
        ),
        (
            "src/index.ts",
            r#"async function main() {
  iii.registerFunction('w::a', a)
  for (const id of ids) {
    remove(id)
  }
  for (let n = 0; n < 9; n++) add(n)
  do {
    await tick()
  } while (on)
  while (true) {
    await tick()
  }
}
"#,
            vec![(1, 13), (3, 5), (6, 6), (7, 9), (10, 12)],
        ),
        (
            "main.py",
            r#"async def main():
    iii.register_function("w::a", a)
    while True:
        await tick()
    async for job in jobs:
        run(job)
"#,
            vec![(2, 6), (3, 4), (5, 6)],
        ),
        (
            "main.go",
            r#"package main

func main() {
	client.RegisterFunction("w::a", a)
	for range ticker.C {
		tick()
	}
}
"#,
            vec![(3, 8), (5, 7)],
        ),
    ] {
        assert_eq!(bodies(&found(file, code), file), expected, "{file}");
    }
}

/// A docstring has no line that runs: a call of the function can run only lines of its first loop.
#[test]
fn a_loop_that_a_call_of_python_can_start_with_is_of_the_function() {
    for (code, expected) in [
        (
            r#"def first(rows):
    """The first one."""
    for row in rows:
        if row: return row
    save()
    for row in rows:
        keep(row)
"#,
            vec![(2, 7), (6, 7)],
        ),
        (
            r#"def first(rows, rare):
    """The first one."""
    global seen
    size: check(int)
    if rare:
        save()
    while rows:
        return rows.pop()
    assert save()
    for row in rows:
        keep(row)
"#,
            vec![(2, 11)],
        ),
        (
            r#"def first(rows):
    """The first one."""
    its = pick(rows, key=lambda row: (
        row.a,
        row.b))
    for row in its:
        return row
    save()
"#,
            vec![(2, 8), (3, 5)],
        ),
        (
            r#"async def main():
    """Starts."""
    async with client() as iii:
        try:
            done = await iii.connect()
            while True:
                await tick()
        finally:
            for row in rows:
                keep(row)
"#,
            vec![(2, 10), (6, 7), (9, 10)],
        ),
        (
            r#"for row in rows:
    keep(row)
"#,
            vec![(1, 2)],
        ),
    ] {
        assert_eq!(
            bodies(&found("main.py", code), "main.py"),
            expected,
            "{code}"
        );
    }
}
