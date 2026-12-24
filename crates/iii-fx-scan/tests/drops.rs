// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `drop` of a Rust type runs with no call in the code: a function that makes a
//! value of the type reaches it, with its effects.
//!
//! In each case the handler of `w::run` calls `run(x)`. The line with `LATE` is in a
//! `drop`, or in a function that a `drop` calls.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Scan, scan};

/// The tests run at the same time: each scan has its own folder.
static SCANS: AtomicUsize = AtomicUsize::new(0);

/// The start of each `src/main.rs`.
const MAIN: &str = "fn main() {\n\
    \x20   iii.register_function(\"w::run\", RegisterFunction::new(|x: In| run(x)));\n\
    }\n";

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-drops")
        .join(SCANS.fetch_add(1, Relaxed).to_string());
    if folder.exists() {
        fs::remove_dir_all(&folder).expect("remove the old folder");
    }
    for (file, text) in files {
        let path = folder.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
        fs::write(path, text).expect("write the file");
    }
    scan(&folder, None).expect("the scan")
}

/// `w::run` is read in full, and reaches each line with `LATE` (`Some(true)`) or none of
/// them (`Some(false)`).
fn reaches(code: &str) -> Option<bool> {
    let main = format!("{MAIN}{code}\n");
    let found = scan_of(&[("src/main.rs", &main)]);
    assert_eq!(found.unread, [], "{code}");
    let chain = &found.functions["w::run"];
    let lines = main.lines().enumerate();
    let late: Vec<bool> = (lines.filter(|(_, line)| line.contains("LATE")))
        .map(|(at, _)| (chain.iter()).any(|(_, first, last)| (*first..=*last).contains(&(at + 1))))
        .collect();
    assert!(!late.is_empty(), "no line with LATE: {code}");
    late.iter().all(|has| *has == late[0]).then_some(late[0])
}

fn check(want: bool, cases: &[(&str, String)]) {
    let wrong: Vec<&str> = (cases.iter())
        .filter(|(_, code)| reaches(code) != Some(want))
        .map(|(name, _)| *name)
        .collect();
    assert!(wrong.is_empty(), "not {want}: {}", wrong.join(", "));
}

const NAMED: &str = "struct Ticket { id: u8 }\n\
    impl Drop for Ticket { fn drop(&mut self) {\n    late(\"LATE\") } }\n";
const TUPLE: &str = "struct Ticket(u8);\n\
    impl Drop for Ticket { fn drop(&mut self) {\n    late(\"LATE\") } }\n";
const SLOT: &str = "enum Slot { Empty, Full(u8), Named { id: u8 } }\n\
    impl Drop for Slot { fn drop(&mut self) {\n    late(\"LATE\") } }\n";

/// In the cases of `Self`, only `Self` names the type: the start makes the `static`.
#[test]
fn a_value_that_the_function_makes() {
    let run = |types: &str, body: &str| format!("{types}fn run(_: In) {{ {body} }}");
    let with = |types: &str, more: &str, body: &str| run(&format!("{types}{more}\n"), body);
    check(
        true,
        &[
            ("a struct", run(NAMED, "let _t = Ticket { id: 1 };")),
            ("a tuple", run(TUPLE, "let _t = Ticket(1);")),
            (
                "a unit",
                run(
                    "struct Lock;\nimpl Drop for Lock { fn drop(&mut self) {\n    late(\"LATE\") } }\n",
                    "let _lock = Lock;",
                ),
            ),
            (
                "`Self` with names",
                with(
                    NAMED,
                    "static ONE: Ticket = Ticket { id: 1 };\n\
                     impl Ticket { fn again(&self) -> Self { Self { id: self.id } } }",
                    "let _t = ONE.again();",
                ),
            ),
            (
                "`Self` as a tuple",
                with(
                    TUPLE,
                    "static ONE: Ticket = Ticket(1);\n\
                     impl Ticket { fn again(&self) -> Self { Self(self.0) } }",
                    "let _t = ONE.again();",
                ),
            ),
            ("a variant", run(SLOT, "let _t = Slot::Full(1);")),
            (
                "a variant with names",
                run(SLOT, "let _t = Slot::Named { id: 1 };"),
            ),
            ("a variant alone", run(SLOT, "let _t = Slot::Empty;")),
            (
                "a variant of `Self`",
                with(
                    SLOT,
                    "static ONE: Slot = Slot::Empty;\n\
                     impl Slot { fn full(&self) -> Self { Self::Full(1) } }",
                    "let _t = ONE.full();",
                ),
            ),
            (
                "a derived `default`",
                run(
                    &format!("#[derive(Default)]\n{NAMED}"),
                    "let _t = Ticket::default();",
                ),
            ),
            (
                "a `default` by the path of the trait",
                run(
                    &format!("#[derive(Default)]\n{NAMED}"),
                    "let _t = <Ticket as Default>::default();",
                ),
            ),
            (
                "the type as a function",
                run(TUPLE, "let _t = Some(1).map(Ticket);"),
            ),
            ("in a macro", run(TUPLE, "let _t = vec![Ticket(1)];")),
            (
                "`Self` in a macro",
                with(
                    TUPLE,
                    "static ONE: Ticket = Ticket(1);\n\
                     impl Ticket { fn all(&self) -> Vec<Self> { vec![Self(self.0)] } }",
                    "let _t = ONE.all();",
                ),
            ),
            (
                "an alias",
                with(NAMED, "type Pass = Ticket;", "let _t = Pass { id: 1 };"),
            ),
            (
                "a type parameter",
                run(
                    "struct Ticket<I> { id: I }\n\
                     impl<I> Drop for Ticket<I> { fn drop(&mut self) {\n    late(\"LATE\") } }\n",
                    "let _t = Ticket::<u8> { id: 1 };",
                ),
            ),
            (
                "the path of the trait",
                run(
                    &NAMED.replace("impl Drop", "impl std::ops::Drop"),
                    "let _t = Ticket { id: 1 };",
                ),
            ),
            (
                "the field of another value",
                with(
                    NAMED,
                    "struct Desk { ticket: Arc<Ticket> }",
                    "let desk = Desk { ticket: Arc::new(Ticket { id: 1 }) }; use_it(desk.ticket.id);",
                ),
            ),
            (
                "in another task",
                run(TUPLE, "tokio::spawn(async move { let _t = Ticket(1); });"),
            ),
            (
                "a guard that a helper gives",
                with(
                    TUPLE,
                    "fn lock() -> Ticket { Ticket(1) }",
                    "let _t = lock();",
                ),
            ),
            (
                "what the `drop` calls",
                run(
                    "struct Pool;\nimpl Pool { fn discard(&self) {\n    late(\"LATE\") } }\n\
                     struct Client<'a> { pool: &'a Pool }\n\
                     impl Drop for Client<'_> { fn drop(&mut self) { self.pool.discard() } }\n",
                    "let _c = Client { pool: &Pool };",
                ),
            ),
            (
                "the trait by another name",
                run(
                    &NAMED.replace("impl Drop", "use std::ops::Drop as Cleanup;\nimpl Cleanup"),
                    "let _t = Ticket { id: 1 };",
                ),
            ),
            (
                "the trait by another name, and an own trait with that name in another module",
                run(
                    &NAMED.replace(
                        "impl Drop",
                        "mod other { pub trait Cleanup { fn drop(&mut self); } }\n\
                         use std::ops::Drop as Cleanup;\nimpl Cleanup",
                    ),
                    "let _t = Ticket { id: 1 };",
                ),
            ),
            (
                "the trait by another name, or an own one in another build",
                run(
                    &NAMED.replace(
                        "impl Drop",
                        "#[cfg(unix)]\nuse std::ops::Drop as Cleanup;\n\
                         #[cfg(not(unix))]\ntrait Cleanup { fn drop(&mut self); }\nimpl Cleanup",
                    ),
                    "let _t = Ticket { id: 1 };",
                ),
            ),
            (
                "the `drop` of `pin_project`",
                run(
                    &NAMED
                        .replace("impl Drop", "#[pinned_drop]\nimpl PinnedDrop")
                        .replace("&mut self", "self: Pin<&mut Self>"),
                    "let _t = Ticket { id: 1 };",
                ),
            ),
            (
                "a value that a `drop` makes",
                with(
                    NAMED,
                    "struct Desk;\n\
                     impl Drop for Desk { fn drop(&mut self) { let _t = Ticket { id: 1 }; } }",
                    "let _d = Desk;",
                ),
            ),
        ],
    );
}

#[test]
fn a_type_with_another_name_or_two_types_with_one() {
    let desk = |code: &str| {
        format!(
            "mod desk {{\n\
             pub struct Ticket {{ pub id: u8 }}\n\
             impl Drop for Ticket {{ fn drop(&mut self) {{\n    late(\"LATE\") }} }}\n\
             }}\n{code}"
        )
    };
    check(
        true,
        &[
            (
                "`use .. as ..`",
                desk("use desk::Ticket as Pass;\nfn run(_: In) { let _t = Pass { id: 1 }; }"),
            ),
            (
                "a path",
                desk("fn run(_: In) { let _t = desk::Ticket { id: 1 }; }"),
            ),
            // By the name only: the scan takes the two.
            (
                "two types with one name",
                desk(
                    "mod seat {\n\
                     pub struct Ticket;\n\
                     impl Drop for Ticket { fn drop(&mut self) {\n    late(\"LATE\") } }\n\
                     }\n\
                     fn run(_: In) { let _t = seat::Ticket; }",
                ),
            ),
        ],
    );
}

#[test]
fn a_function_that_makes_no_value() {
    let run = |types: &str, code: &str| format!("{types}{code}");
    check(
        false,
        &[
            (
                "only the type",
                run(
                    NAMED,
                    "fn run(x: In) { show(&x.0) }\nfn show(t: &Ticket) { print(t.id) }",
                ),
            ),
            (
                "a pattern",
                run(
                    SLOT,
                    "fn run(x: In) { match x.slot() { Slot::Full(id) => print(id), _ => {} } }",
                ),
            ),
            (
                "an own `drop`",
                "struct Ticket { id: u8 }\n\
                 impl Ticket { fn drop(&mut self) {\n    late(\"LATE\") } }\n\
                 fn run(_: In) { let _t = Ticket { id: 1 }; }"
                    .to_string(),
            ),
            (
                "a `drop` of an own trait",
                run(
                    &NAMED.replace(
                        "impl Drop",
                        "trait Cleanup<T> { fn drop(&mut self); }\nimpl Cleanup<u8>",
                    ),
                    "fn run(_: In) { let _t = Ticket { id: 1 }; }",
                ),
            ),
            (
                "another type",
                run(
                    NAMED,
                    "struct Seat { id: u8 }\nfn run(_: In) { let _s = Seat { id: 1 }; }",
                ),
            ),
        ],
    );
}

/// As each function that the code calls: the effects of the `drop` are of the function.
#[test]
fn the_effects_of_a_drop() {
    let main = format!(
        "{MAIN}struct Temp {{ path: PathBuf }}\n\
         impl Drop for Temp {{ fn drop(&mut self) {{\n\
         \x20   let _ = std::fs::remove_file(&self.path).fx::<Delete<Files>>();\n\
         }} }}\n\
         fn run(x: In) {{ let _temp = Temp {{ path: x.path }}; }}\n"
    );
    let found = scan_of(&[("src/main.rs", &main)]);
    let of: Vec<_> = (found.types.iter())
        .map(|t| (t.text.as_str(), t.functions.join(" ")))
        .collect();
    assert_eq!(of, [("Delete<Files>", "w::run".to_string())]);
}

/// A `drop` does not run first when somebody calls the function: the entry is `show`.
#[test]
fn the_entry_is_not_the_drop() {
    let main = format!(
        "fn main() {{\n\
         \x20   iii.register_function(\"w::run\", RegisterFunction::new(Ticket::show));\n\
         }}\n{NAMED}impl Ticket {{\n\
         \x20   fn show(x: In) {{\n\
         \x20       print(x)\n\
         \x20   }}\n\
         }}\n"
    );
    let found = scan_of(&[("src/main.rs", &main)]);
    let show = 1 + (main.lines().position(|line| line.contains("fn show"))).expect("a line");
    let entry = ("src/main.rs".to_string(), show, show + 2);
    assert_eq!(found.entries["w::run"], [entry]);
}
