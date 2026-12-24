// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A Rust call `x.f(..)` reaches only the methods `f` that the type of `x` can
//! have, when the code writes the type. A call `f(..)` does not reach a closure
//! `let f = ..` or a function in the block of another function.
//!
//! In each case the handler of `w::run` calls `run(x)`. The line with `LATE` is the
//! code that the call can run, or not.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Scan, scan};

/// The tests run at the same time: each scan has its own folder.
static SCANS: AtomicUsize = AtomicUsize::new(0);

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-receivers")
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

/// `w::run` reaches the line with `LATE` of a file, or is unread.
fn has_late(files: &[(&str, &str)]) -> bool {
    let found = scan_of(files);
    let (name, line) = (files.iter())
        .find_map(|(name, text)| {
            let line = text.lines().position(|line| line.contains("LATE"))?;
            Some((*name, line + 1))
        })
        .expect("a line with LATE");
    (found.unread.iter()).any(|u| u.id.as_deref() == Some("w::run"))
        || (found.functions["w::run"].iter())
            .any(|(file, first, last)| file == name && (*first..=*last).contains(&line))
}

/// The start of each `src/main.rs`.
const MAIN: &str = "fn main() {\n\
    \x20   iii.register_function(\"w::run\", RegisterFunction::new(|x: In| run(x)));\n\
    }\n";

/// A name, the code of `src/main.rs`, the other files.
type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

fn check(want: bool, cases: &[Case]) {
    let mut wrong = Vec::new();
    for (name, code, more) in cases {
        let main = format!("{MAIN}{code}\n");
        let mut files = vec![("src/main.rs", main.as_str())];
        files.extend(more.iter().copied());
        if has_late(&files) != want {
            wrong.push(*name);
        }
    }
    assert!(wrong.is_empty(), "not {want}: {}", wrong.join(", "));
}

/// The method of a type that no receiver has.
const SESSIONS: &str = "struct Sessions { open: Vec<u8> }\n\
    impl Sessions { fn is_empty(&self) -> bool { late(\"LATE\") } }\n\
    impl Sessions { fn read(&self) -> bool { late(\"-\") } }\n";

#[test]
fn a_type_of_std_has_no_method_of_the_worker() {
    let cases = [
        ("a parameter", "fn run(x: String) -> bool { x.is_empty() }"),
        ("a reference", "fn run(x: &str) -> bool { x.is_empty() }"),
        ("a list", "fn run(x: &[Row]) -> bool { x.is_empty() }"),
        (
            "a map",
            "use std::collections::HashMap;\nfn run(x: &HashMap<String, Row>) -> bool { x.is_empty() }",
        ),
        (
            "a map with the type",
            "use std::collections::HashMap;\nfn run(x: &HashMap<String, Sessions>) -> bool { x.is_empty() }",
        ),
        (
            "a field",
            "struct In { rows: Vec<Row> }\nfn run(x: In) -> bool { x.rows.is_empty() }",
        ),
        (
            "a field of self",
            "struct In { rows: Vec<Row> }\n\
             impl In { fn none(&self) -> bool { self.rows.is_empty() } }\n\
             fn run(x: In) -> bool { x.none() }",
        ),
        (
            "a `let` with a type",
            "fn run(x: In) -> bool { let rows: Vec<Row> = x.into(); rows.is_empty() }",
        ),
        (
            "`&`, `*` and `(..)`",
            "fn run(x: String) -> bool { (*(&x)).is_empty() }",
        ),
        (
            "two values of one type",
            "fn run(x: &String) -> bool { let x: String = x.into(); x.is_empty() }",
        ),
        (
            "a `type`",
            "type Rows = std::sync::Arc<Vec<Row>>;\nfn run(x: Rows) -> bool { x.is_empty() }",
        ),
        (
            "a closure with a type",
            "fn run(x: In) -> bool { x.all(|row: &String| row.is_empty()) }",
        ),
    ];
    let cases = cases.map(|(name, code)| (name, format!("{SESSIONS}{code}")));
    let cases = cases
        .each_ref()
        .map(|(name, code)| (*name, code.as_str(), &[][..]));
    check(false, &cases);
}

#[test]
fn a_lock_has_no_method_of_the_worker() {
    let board = |lock: &str| {
        format!(
            "use std::sync::Arc;\nuse {lock};\n\
             struct Board {{ path: String }}\n\
             impl Board {{ async fn read(&self) -> String {{ late(\"LATE\") }} }}\n\
             type Cell = Arc<RwLock<Board>>;\n\
             fn run(cell: &Cell) -> String {{ cell.read().path.clone() }}"
        )
    };
    let codes = [
        "std::sync::RwLock",
        "tokio::sync::RwLock",
        "parking_lot::RwLock",
    ]
    .map(board);
    let cases = codes
        .each_ref()
        .map(|code| ("a lock", code.as_str(), &[][..]));
    check(false, &cases);
    // This one can give the call to its value.
    let own = [board("kit::RwLock"), board("std::sync::RwLock as Lock")];
    let cases = own
        .each_ref()
        .map(|code| ("another lock", code.as_str(), &[][..]));
    check(true, &cases);
}

#[test]
fn a_type_of_the_worker_has_its_own_methods() {
    check(
        false,
        &[
            (
                "two types with a method of one name",
                "struct A;\nstruct B;\n\
                 impl A { fn save(&self) { near() } }\n\
                 impl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: &A) { x.save() }",
                &[],
            ),
            (
                "self",
                "struct A;\nstruct B;\n\
                 impl A { fn go(&self) { self.save() } fn save(&self) { near() } }\n\
                 impl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: &A) { x.go() }",
                &[],
            ),
            (
                "a field in an `Arc`, of another file",
                "mod store;\nuse store::Store;\nstruct Ctx { store: std::sync::Arc<Store> }\n\
                 struct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: Ctx) { x.store.save() }",
                &[(
                    "src/store.rs",
                    "pub struct Store;\nimpl Store { pub fn save(&self) { near() } }\n",
                )],
            ),
            (
                "an `Arc` and a `Box` of it",
                "use std::sync::Arc;\nstruct A;\nstruct B;\n\
                 impl A { fn save(&self) { near() } }\n\
                 impl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: Arc<Box<A>>) { (**x).save() }",
                &[],
            ),
            (
                "two values of one type",
                "struct A;\nstruct B;\n\
                 impl A { fn save(&self) { near() } }\n\
                 impl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: &A) { x.save(); let x: A = kit::next(x); x.save() }",
                &[],
            ),
        ],
    );
}

#[test]
fn a_trait_object_has_the_methods_of_its_trait() {
    let code = |x: &str, late: &str| {
        format!(
            "trait Store {{ fn save(&self); }}\nstruct A;\nstruct B;\nstruct C;\n\
             impl Store for A {{ fn save(&self) {{ near() }} }}\n\
             {late}\n\
             fn run{x} {{ x.save() }}"
        )
    };
    let other = "impl C { fn save(&self) { late(\"LATE\") } }";
    let of_other =
        "trait Other { fn save(&self); }\nimpl Other for B { fn save(&self) { late(\"LATE\") } }";
    let own = "impl Store for B { fn save(&self) { late(\"LATE\") } }";
    let codes = |late: &'static str| {
        [
            "(x: &dyn Store)",
            "(x: Box<dyn Store + Send>)",
            "(x: impl Store)",
            "<T: Store>(x: T)",
        ]
        .map(|x| (x, code(x, late)))
    };
    for (want, late) in [(false, other), (false, of_other), (true, own)] {
        let codes = codes(late);
        let cases = codes
            .each_ref()
            .map(|(name, code)| (*name, code.as_str(), &[][..]));
        check(want, &cases);
    }
}

/// Each program runs the line with `LATE`.
#[test]
fn a_call_reaches_each_method_that_it_can_run() {
    check(
        true,
        &[
            (
                "a type that nobody writes",
                "struct A;\nimpl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: In) { let all = kit::all(x); all.iter().for_each(|one| one.save()) }",
                &[],
            ),
            (
                "a `use .. as` with the name of another type, on an `impl`",
                "struct B;\ntrait Save { fn save(&self); }\nimpl Save for B { fn save(&self) { near() } }\n\
                 mod b { use super::B as Page; impl Page { pub fn save(&self) { late(\"LATE\") } } }\n\
                 mod c { pub struct Page; }\nfn run(x: B) { x.save() }",
                &[],
            ),
            (
                "a `Deref`",
                "struct A;\nstruct B(A);\n\
                 impl std::ops::Deref for B { type Target = A; fn deref(&self) -> &A { &self.0 } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: B) { x.save() }",
                &[],
            ),
            (
                "a `Deref`, and a method of the same name in another module",
                "mod b;\nstruct A;\nimpl A { fn save(&self) { late(\"LATE\") } }\n\
                 impl std::ops::Deref for b::B { type Target = A; fn deref(&self) -> &A { &A } }\n\
                 fn run(x: b::B) { x.save() }",
                &[(
                    "src/b.rs",
                    "pub struct B;\nimpl B { fn save(&self) { near() } }\n",
                )],
            ),
            (
                "a `Deref` of a derive",
                "struct A;\n#[derive(derive_more::Deref)]\nstruct B(A);\n\
                 mod b { impl super::B { fn save(&self) { near() } } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: B) { x.save() }",
                &[],
            ),
            (
                "a `Deref` of a macro",
                "struct A;\nstruct B(A);\n\
                 macro_rules! open { ($a:ty, $b:ty) => { impl std::ops::Deref for $a {\n\
                 \x20   type Target = $b; fn deref(&self) -> &$b { &self.0 } } } }\n\
                 open!(B, A);\n\
                 mod b { impl super::B { fn save(&self) { near() } } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: B) { x.save() }",
                &[],
            ),
            (
                "a `Deref` for a type whose name a macro makes",
                "struct A;\nstruct Page(A);\n\
                 paste::paste! { impl std::ops::Deref for [<Pa ge>] {\n\
                 \x20   type Target = A; fn deref(&self) -> &A { &self.0 } } }\n\
                 mod b { impl super::Page { fn save(&self) { near() } } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: Page) { x.save() }",
                &[],
            ),
            (
                "the method in the trait",
                "trait Save { fn save(&self) { late(\"LATE\") } }\nstruct A;\nimpl Save for A {}\n\
                 fn run(x: A) { x.save() }",
                &[],
            ),
            (
                "a trait for each type",
                "trait Save { fn save(&self); }\nimpl<T: ToString> Save for T { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: String) { x.save() }",
                &[],
            ),
            (
                "a trait for a type of std",
                "trait Save { fn save(&self); }\nimpl Save for String { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: String) { x.save() }",
                &[],
            ),
            (
                "a trait for a reference",
                "trait Save { fn save(self); }\nstruct A;\nimpl Save for &A { fn save(self) { late(\"LATE\") } }\n\
                 fn run(x: A) { (&x).save() }",
                &[],
            ),
            (
                "a trait for `Path`, and a type `Path` of the worker",
                "mod page { pub struct Path; }\ntrait Save { fn save(&self); }\n\
                 impl Save for std::path::Path { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: std::path::PathBuf) { x.save() }",
                &[],
            ),
            (
                "a trait of another crate, whose code gets the value",
                "struct A;\nimpl kit::Save for A { fn save(&self, y: &A) { late(\"LATE\") } }\n\
                 fn run(x: String, y: A) { x.save(&y) }",
                &[],
            ),
            (
                "a trait of another crate, and a type with the method",
                "struct A;\nstruct B;\nimpl kit::Save for A { fn save(&self, y: &A) { late(\"LATE\") } }\n\
                 impl B { fn save(&self, y: &A) { near() } }\n\
                 fn run(x: B, y: A) { x.save(&y) }",
                &[],
            ),
            (
                "a method by value in the trait, before the one of the type",
                "trait Save: Sized { fn save(self) { late(\"LATE\") } }\nstruct A;\nimpl Save for A {}\n\
                 impl A { fn save(&self) { near() } }\n\
                 fn run(x: A) { x.save() }",
                &[],
            ),
            (
                "the method in the trait of a `dyn`",
                "trait Save { fn save(&self) { late(\"LATE\") } }\nstruct A;\nimpl Save for A {}\n\
                 fn run(x: &dyn Save) { x.save() }",
                &[],
            ),
            (
                "a function of a trait, by its path",
                "trait Store: Clone { fn save(&self); fn open(&self) -> Self { self.clone() } }\n\
                 struct A;\nimpl Store for A { fn save(&self) { near() } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: A) { Store::open(&x).save() }",
                &[],
            ),
            (
                "a field of the type parameter",
                "trait Store { fn save(&self); }\nstruct A;\nstruct Own<T: Store> { inner: T }\n\
                 impl Store for A { fn save(&self) { near() } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: Own<A>) { x.inner.save() }",
                &[],
            ),
            (
                "a macro of another crate that can add a `Deref`",
                "struct A;\nstruct B(A);\nkit::setup!();\nimpl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: B) { x.save() }",
                &[],
            ),
            (
                "the clone of a list",
                "struct A;\nimpl Clone for A { fn clone(&self) -> A { late(\"LATE\") } }\n\
                 fn run(x: Vec<A>) -> Vec<A> { x.clone() }",
                &[],
            ),
            (
                "the clone of a list, whose type is not all written",
                "struct A;\nimpl Clone for A { fn clone(&self) -> A { late(\"LATE\") } }\n\
                 fn run(x: In) -> Vec<A> { let all: Vec<_> = x.all(); all.clone() }",
                &[],
            ),
            (
                "the clone of a type with a derive",
                "struct A;\nimpl Clone for A { fn clone(&self) -> A { late(\"LATE\") } }\n\
                 #[derive(Clone)]\nstruct B(A);\n\
                 fn run(x: B) -> B { x.clone() }",
                &[],
            ),
            (
                "the clone of a derive, and a trait with the same method",
                "struct A;\nimpl Clone for A { fn clone(&self) -> A { late(\"LATE\") } }\n\
                 #[derive(Clone)]\nstruct B(A);\n\
                 mod twin { pub trait Twin { fn clone(&self); }\n\
                 \x20   impl Twin for super::B { fn clone(&self) { near() } } }\n\
                 fn run(x: B) -> B { x.clone() }",
                &[],
            ),
            (
                "a function that gives any type",
                "trait Store { fn save(&self); }\nstruct A;\n\
                 impl Store for A { fn save(&self) { near() } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 fn same<T: Store>(x: T) -> T { x }\n\
                 fn run(x: A) { same(x).save() }",
                &[],
            ),
            (
                "a method that gives the parameter of its type",
                "trait Store { fn save(&self); }\nstruct A;\nstruct Own<T> { inner: T }\n\
                 impl Store for A { fn save(&self) { near() } }\n\
                 impl A { fn save(&self) { late(\"LATE\") } }\n\
                 impl<T: Store> Own<T> { fn inner(&self) -> &T { &self.inner } }\n\
                 fn run(x: Own<A>) { x.inner().save() }",
                &[],
            ),
        ],
    );
}

/// A name can have another type than the one of its first `let` or item.
#[test]
fn a_name_with_two_types() {
    let two = "struct A;\nstruct B;\n\
        impl A { fn save(&self) { near() } }\n\
        impl B { fn save(&self) { late(\"LATE\") } }\n";
    let cases = [
        (
            "a later `let`",
            "fn run(x: A) { let x = kit::next(x); x.save() }",
        ),
        (
            "a `let` with a type, then one with no type",
            "fn run(y: In) { let x: A = y.a(); let x = y.b(); x.save() }",
        ),
        (
            "a parameter of a closure",
            "fn run(x: A) { kit::each(|x| x.save()) }",
        ),
        (
            "a pattern",
            "fn run(x: A) { if let Kit::Open(x) = kit::open() { x.save() } }",
        ),
        (
            "a `match`",
            "fn run(x: A) { match kit::open() { Kit::Open(x) => x.save(), _ => {} } }",
        ),
        (
            "a `for`",
            "fn run(x: A) { for x in kit::all() { x.save() } }",
        ),
        (
            "a macro of the worker",
            "macro_rules! open { ($x:ident) => { let $x = kit::next(); } }\n\
             fn run(x: A) { open!(x); x.save() }",
        ),
        (
            "two builds",
            "fn run(y: In) {\n    #[cfg(windows)]\n    let x: A = y.a();\n    #[cfg(unix)]\n    let x: B = y.b();\n    x.save()\n}",
        ),
        ("a `type`", "type S = B;\nfn run(x: S) { x.save() }"),
        (
            "a `use .. as`",
            "mod b { pub use super::B as Page; }\nuse b::Page;\nfn run(x: Page) { x.save() }",
        ),
        (
            "the parameter of a function",
            "fn run<A: AsRef<B>>(x: A) { x.as_ref().save() }",
        ),
        (
            "a part of a trait",
            "trait Open { type A; fn open(&self) -> Self::A; }\n\
             fn run<T: Open<A = B>>(x: T) { let y: T::A = x.open(); y.save() }",
        ),
        (
            "an attribute that can change the type",
            "#[swap::with(other)]\nstruct Own { x: A }\nfn run(own: Own) { own.x.save() }",
        ),
        (
            "an attribute that can change the function",
            "#[swap::with(other)]\nfn run(x: A) { x.save() }",
        ),
        (
            "two builds, the other one first",
            "fn run(y: In) {\n    #[cfg(unix)]\n    let x: B = y.b();\n    #[cfg(windows)]\n    let x: A = y.a();\n    x.save()\n}",
        ),
        (
            "a parameter of two builds",
            "fn run(#[cfg(unix)] x: B, #[cfg(windows)] x: A) { x.save() }",
        ),
        (
            "a part of an enum with the name of a type",
            "mod page { pub struct Run; impl Run { pub fn save(&self) { near() } } }\n\
             enum Cmd { Run { id: u8 } }\nuse Cmd::*;\nimpl Cmd { fn go(&self) {} }\n\
             impl std::ops::Deref for Cmd { type Target = B; fn deref(&self) -> &B { &B } }\n\
             fn run(y: In) { let x = Run { id: 1 }; x.save() }",
        ),
        (
            "a `use .. as` with the name of a type",
            "mod b { pub use super::B as Page; }\n\
             mod c { pub struct Page; impl Page { pub fn save(&self) { near() } } }\n\
             use b::Page;\nfn run(x: Page) { x.save() }",
        ),
        (
            "the field of a type with the name of a `use .. as`",
            "mod b { pub struct Own { pub x: super::B } pub use Own as Page; }\nmod c { pub struct Page { pub x: super::A } }\nuse b::Page;\nfn run(own: Page) { own.x.save() }",
        ),
        (
            "an `impl` for a `type`",
            "type S = Own;\nstruct Own(B);\nimpl S { fn save(&self) { self.0.save() } }\nmod p { pub trait Kit { fn save(&self); } impl Kit for super::Own { fn save(&self) {} } }\nfn run(x: Own) { x.save() }",
        ),
        (
            "an `impl` for each type",
            "trait Store { fn put(&self); }\nimpl<A: Clone> Store for A { fn put(&self) { B.save() } }\nmod p { pub trait Kit { fn put(&self); } impl Kit for super::A { fn put(&self) {} } }\nfn run(x: A) { x.put() }",
        ),
        (
            "an `impl` for a list",
            "trait Store { fn put(&self); }\nimpl Store for [A] { fn put(&self) { B.save() } }\nfn run(x: Vec<A>) { x.put() }",
        ),
        (
            "a `Box` of an `Option`",
            "fn run(y: Box<Option<B>>) { let x = y.unwrap(); x.save() }",
        ),
        (
            "an `Arc` of an `Option`",
            "use std::sync::Arc;\nfn run(y: Arc<Option<B>>) { let x = y.as_ref().as_ref().unwrap(); x.save() }",
        ),
        (
            "an `Option` of the worker",
            "struct Option<T>(T);\nimpl<T> Option<T> { fn unwrap(self) -> B { B } }\nfn run(y: Option<A>) { let x = y.unwrap(); x.save() }",
        ),
        (
            "an `Option` of a module `core`",
            "mod core { pub struct Option<T>(pub T); impl<T> Option<T> { pub fn unwrap(self) -> super::B { super::B } } }\nfn run(y: core::Option<A>) { let x = y.unwrap(); x.save() }",
        ),
        (
            "a `Result` of a module `anyhow`",
            "mod anyhow { pub struct Result<T>(pub T); impl<T> Result<T> { pub fn unwrap(self) -> super::B { super::B } } }\nfn run(y: anyhow::Result<A>) { let x = y.unwrap(); x.save() }",
        ),
        (
            "what a type of another crate holds",
            "fn run(y: kit::Page<A>) { let x = y.unwrap(); x.save() }",
        ),
        (
            "a `String` of a glob of another crate",
            "use kit::*;\nfn run(x: String) { x.save() }",
        ),
        (
            "a module that an attribute can change",
            "#[swap::with(other)]\nmod p { pub struct Own { pub x: super::A } }\nfn run(own: p::Own) { own.x.save() }",
        ),
        (
            "an attribute that can change `self`",
            "impl A { #[swap::with(other)] fn go(&self) { self.save() } }\nfn run(x: A) { x.go() }",
        ),
        (
            "an attribute that can change a trait",
            "#[swap::with(other)]\ntrait More { fn save(&self); fn go(&self) { self.save() } }\nimpl More for A { fn save(&self) {} }\nfn run(x: A) { x.go() }",
        ),
        (
            "an attribute that can change what a function gives",
            "#[swap::with(B)]\nfn make() -> A { A }\nfn run(x: In) { make().save() }",
        ),
        ("a `dbg!`", "fn run(y: B) { let x = dbg!(y); x.save() }"),
        (
            "a `from` that makes another type",
            "impl From<A> for Box<B> { fn from(_: A) -> Box<B> { Box::new(B) } }\nfn takes(_: &Box<B>) {}\nfn run(x: A) { let y = Box::from(x); takes(&y); y.save() }",
        ),
        (
            "a `static` of a module in the tokens of a macro",
            "mod p { pub static x: super::B = super::B; }\nfn run(x: A) { info!(\"{}\", p::x.save()) }",
        ),
        (
            "the second parameter of a closure",
            "fn run(z: In) { kit::each(|x: A, y: B| y.save()) }",
        ),
        (
            "a `for` over a list",
            "fn run(y: Vec<B>) { for x in y { x.save() } }",
        ),
        (
            "a pattern with a type",
            "fn run(y: In) { let Some(x): Option<B> = y.b() else { return }; x.save() }",
        ),
        (
            "a macro `select!` of the worker",
            "macro_rules! select { ($x:ident) => { let $x = kit::next(); } }\nfn run(x: A) { select!(x); x.save() }",
        ),
        (
            "a method of a trait of another crate",
            "fn run(x: A) { let y = x.turn(); y.save() }",
        ),
        (
            "a `clone` with an argument",
            "fn run(x: A) { let y = x.clone(1); y.save() }",
        ),
        (
            "a method of another crate on a trait object",
            "trait Open { fn save(&self); }\nfn run(x: std::sync::Arc<dyn Open>) { let y = x.turn(); y.save() }",
        ),
        (
            "a `clone` with an argument on a trait object",
            "trait Open { fn save(&self); }\nfn run(x: std::sync::Arc<dyn Open>) { let y = x.clone(1); y.save() }",
        ),
        (
            "an `Option` in an `Option`",
            "fn run(y: Option<Option<B>>) { if let Some(x) = y.flatten() { x.save() } }",
        ),
        (
            "a method of the worker on a list",
            "trait Turn { fn turn(&self) -> B; }\nimpl Turn for Vec<A> { fn turn(&self) -> B { B } }\nfn run(y: Vec<A>) { let x = y.turn(); x.save() }",
        ),
        (
            "a `clone` with an argument on a list",
            "fn run(y: Vec<A>) { let x = y.clone(1); x.save() }",
        ),
        (
            "an `as_ref` with an argument",
            "fn run(y: Option<A>) { let x = y.as_ref(1); x.save() }",
        ),
        (
            "the second method of a trait",
            "trait Open { fn a(&self) -> A; fn b(&self) -> B; }\nfn run(x: &dyn Open) { let y = x.b(); y.save() }",
        ),
        (
            "a function of a trait with the name of a method",
            "trait Open { fn turn() -> A; }\ntrait Turn { fn turn(&self) -> B; }\nimpl<T: ?Sized> Turn for T { fn turn(&self) -> B { B } }\nfn run<T: Open>(x: T) { let y = x.turn(); y.save() }",
        ),
        (
            "a function of another crate with a type",
            "mod page { pub use kit::*; }\nmod part { pub fn make<T>() -> std::string::String { near() } }\nuse page::*;\nuse part::*;\nfn run(x: In) { make::<u8>().save() }",
        ),
        (
            "a function of a glob of another crate",
            "mod page { pub use kit::*; }\nmod part { pub fn make() -> std::string::String { near() } }\nuse page::*;\nuse part::*;\nfn run(x: In) { make().save() }",
        ),
        (
            "a function that a macro makes",
            "type Same = B;\nkit::items! { fn make() -> Same { Default::default() } }\nmod part { pub fn make() -> std::string::String { near() } }\nuse part::*;\nfn run(x: In) { make().save() }",
        ),
        (
            "a part of an enum with the name of a function",
            "enum Cmd { Run(u8) }\nimpl std::ops::Deref for Cmd { type Target = B; fn deref(&self) -> &B { &B } }\nmod part { pub fn Run(x: u8) -> std::string::String { near() } }\nuse Cmd::Run;\nuse part::*;\nfn run(x: In) { Run(1).save() }",
        ),
        (
            "a `use .. as` with the name of a function",
            "mod page { pub fn make_b() -> super::B { super::B } pub use make_b as make; }\nmod part { pub fn make() -> std::string::String { near() } }\nuse page::make;\nuse part::*;\nfn run(x: In) { make().save() }",
        ),
        (
            "generated code, and a `String`",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn run(x: String) { x.save() }",
        ),
        (
            "generated code, and a type",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn run(x: A) { x.save() }",
        ),
        (
            "generated code, and a function",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn make() -> std::string::String { near() }\nfn run(x: In) { make().save() }",
        ),
        (
            "a variable with the name of a function",
            "fn make() -> A { A }\nfn run(make: impl Fn() -> B) { make().save() }",
        ),
        (
            "two types with one name, and their field",
            "mod p { pub struct Page { pub x: super::A } }\nmod q { pub struct Page { pub x: super::B } }\n\
             use q::Page;\nfn run(own: Page) { own.x.save() }",
        ),
        (
            "a type with the name `String`",
            "mod page { pub struct String; impl String { pub fn read(&self) {} }\n\
             \x20   impl std::ops::Deref for String { type Target = super::B; fn deref(&self) -> &super::B { &super::B } } }\n\
             use page::*;\nfn run(x: String) { x.save() }",
        ),
        (
            "a `use .. as String`, by two modules",
            "mod page { pub use super::B as String; }\nmod part { pub use super::page::*; }\n\
             use part::*;\nfn run(x: String) { x.save() }",
        ),
        (
            "a macro `format!` of the worker",
            "macro_rules! format { ($x:expr) => { make($x) } }\nfn make(x: &str) -> B { B }\nfn run(x: In) { let y = format!(\"{x}\"); y.save() }",
        ),
        (
            "an `impl` for each type, by the name of a type",
            "trait Store { fn put(&self); }\nimpl<A: Clone> Store for A { fn put(&self) { B.save() } }\nfn run(x: String) { x.put() }",
        ),
        (
            "a module with the name of a crate",
            "mod tokio { pub struct Mutex; impl Mutex { pub fn put(&self) { super::B.save() } } }\nfn run(x: tokio::Mutex) { x.put() }",
        ),
        (
            "a guard of `std`",
            "fn run(x: std::sync::MutexGuard<'_, B>) { x.save() }",
        ),
        (
            "a guard of `tokio`",
            "fn run(x: tokio::sync::MutexGuard<'_, B>) { x.save() }",
        ),
        (
            "an `Option` with the name of a type of another module",
            "mod page { pub struct Option; impl Option { pub fn take(self) -> super::A { super::A } } }\nfn run(y: Option<B>) { let x = y.take().unwrap(); x.save() }\ntrait More { fn unwrap(self) -> B; }\nimpl More for A { fn unwrap(self) -> B { B } }",
        ),
        (
            "a type of another crate with the name of a type",
            "mod page { pub struct Guard; impl Guard { pub fn save(&self) { near() } } }\nmod part {}\nuse part::*;\nfn run(x: kit::Guard<B>) { x.save() }",
        ),
        (
            "an `impl` for an `Option` with the name of a type",
            "mod page { pub struct Option; }\nmod part { pub trait Kit { fn put(&self); } }\nuse part::*;\nimpl Kit for Option<A> { fn put(&self) { B.save() } }\nfn run(x: std::option::Option<A>) { x.put() }",
        ),
        (
            "a `!`",
            "impl std::ops::Not for A { type Output = B; fn not(self) -> B { B } }\nfn run(x: A) { (!x).save() }",
        ),
        (
            "a function by the `use .. as` of a module",
            "mod page { pub fn make_b() -> super::B { super::B } pub use self::make_b as make; }\nmod part { pub fn make() -> super::A { super::A } }\nuse page::*;\nfn run(x: In) { make().save() }",
        ),
        (
            "a part of a parameter",
            "struct Own { x: B }\nimpl Own { fn save(&self) { near() } }\nfn run(Own { x }: Own) { x.save() }",
        ),
        (
            "the error of a `Result`",
            "fn run(y: Result<A, B>) { if let Err(x) = y { x.save() } }",
        ),
        (
            "a method of a trait on a lock",
            "trait Open { fn open(&self) -> B; }\nimpl Open for parking_lot::Mutex<A> { fn open(&self) -> B { B } }\nfn run(y: parking_lot::Mutex<A>) { y.open().save() }",
        ),
        (
            "a method of a trait on a text",
            "trait Open { fn open(&self) -> B; }\nimpl Open for String { fn open(&self) -> B { B } }\nfn run(y: String) { y.open().save() }",
        ),
        (
            "a trait for a trait object with `clone`",
            "trait Open { fn open(&self); }\ntrait Twice { fn clone(&self, n: u8) -> B; }\nimpl Twice for dyn Open { fn clone(&self, n: u8) -> B { B } }\nfn run(x: &dyn Open) { x.clone(1).save() }",
        ),
        (
            "a trait for a trait object with a `clone` as in `std`",
            "trait Open { fn open(&self); fn save(&self); }\nimpl Open for A { fn open(&self) {} fn save(&self) {} }\ntrait Twice { fn clone(&self) -> B; }\nimpl Twice for dyn Open { fn clone(&self) -> B { B } }\nfn run(x: &dyn Open) { x.clone().save() }",
        ),
        (
            "a trait for each type with `clone`",
            "trait Twice { fn clone(&self) -> B; }\nimpl<T> Twice for T { fn clone(&self) -> B { B } }\nfn run(x: A) { x.clone().save() }",
        ),
        (
            "a trait for each type with `clone`, on a list",
            "trait Twice { fn clone(self) -> B; }\nimpl<T> Twice for T { fn clone(self) -> B { B } }\nfn run(x: Vec<A>) { x.clone().save() }",
        ),
        (
            "a trait for each type with `unwrap`",
            "trait Open { fn unwrap(self) -> B; }\nimpl<T> Open for T { fn unwrap(self) -> B { B } }\nfn run(x: &Option<A>) { x.unwrap().save() }",
        ),
        (
            "a trait for each type with the name of a method",
            "trait Open { fn open(self) -> B; }\nimpl<T> Open for T { fn open(self) -> B { B } }\nimpl A { fn open(&self) -> A { A } }\nfn run(x: A) { x.open().save() }",
        ),
        (
            "a trait with a body and the name of a method",
            "trait Open: Sized { fn open(self) -> B { B } }\nimpl Open for A {}\nimpl A { fn open(&self) -> A { A } }\nfn run(x: A) { x.open().save() }",
        ),
        (
            "a macro with a trait and the name of a method",
            "macro_rules! opens { () => { impl<T> Open for T { fn open(self) -> B { B } } } }\ntrait Open { fn open(self) -> B; }\nopens!();\nimpl A { fn open(&self) -> A { A } }\nfn run(x: A) { x.open().save() }",
        ),
        (
            "an attribute on a trait, and its `Self`",
            "#[swap::with(other)]\ntrait Open { fn save(&self); fn go(&self) { self.save() } }\nfn run(x: &dyn Open) { Open::go(x) }",
        ),
        (
            "an `impl` for a type that a macro makes",
            "mod page { pub struct Page; }\nmod part { pub trait Kit { fn put(&self); } }\nuse part::*;\nmacro_rules! same { ($a:ident, $b:ty) => { type $a = $b; } }\nsame!(Page, String);\nimpl Kit for Page { fn put(&self) { B.save() } }\nfn run(x: std::string::String) { x.put() }",
        ),
        (
            "an `impl` for a type of generated code",
            "mod page { pub struct Page; }\nuse page::*;\nmod part { include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\")); }\nuse part::*;\ntrait Kit { fn put(&self); }\nimpl Kit for Page { fn put(&self) { B.save() } }\nfn run(x: std::string::String) { x.put() }",
        ),
        (
            "a macro with a trait, its `impl` and the name of a method",
            "macro_rules! opens { ($t:ty) => { trait Open { fn open(self) -> $t; } impl<T> Open for T { fn open(self) -> $t { Default::default() } } } }\ntype Same = B;\nopens!(Same);\nimpl A { fn open(&self) -> A { A } }\nfn run(x: A) { x.open().save() }",
        ),
        (
            "a `Deref` that a macro makes for a `type`",
            "struct Own<T>(T);\nimpl Own<u8> { fn save(&self) { near() } }\ntype Same<T> = Own<T>;\nmacro_rules! points { ($t:ident) => { impl<T> std::ops::Deref for $t<T> { type Target = T; fn deref(&self) -> &T { &self.0 } } } }\npoints!(Same);\nfn run(x: Own<B>) { x.save() }",
        ),
        (
            "a type that a macro makes, with the name of another one",
            "mod page { pub struct Page; impl Page { pub fn make() -> super::A { super::A } } }\nkit::page!(Page, make_b);\nfn make_b() -> B { B }\nfn run(x: In) { Page::make().save() }",
        ),
        (
            "the `Self` of a type that a macro makes",
            "mod page { pub struct Page; impl Page { pub fn make() -> super::A { super::A } } }\nkit::page!(Page, make_b);\nfn make_b() -> B { B }\nimpl Page { fn go(&self) { Self::make().save() } }\nfn run(x: Page) { x.go() }",
        ),
        (
            "a function of a trait, and a method of another crate",
            "trait Open { fn turn() -> A; }\nfn run<T: Open>(x: T) { x.turn().save() }",
        ),
        (
            "a constant of a block with the name of a parameter",
            "fn run(x: A) { x.save(); { const x: B = B; x.save() } }",
        ),
        (
            "a form of `let` that the grammar does not read",
            "fn run(x: A) { super let x = kit::next(); x.save() }",
        ),
        (
            "an attribute that names the type",
            "#[kit::points(A, B)]\nstruct Unit;\nfn run(x: A) { x.save() }",
        ),
        (
            "an attribute on a trait with the method",
            "#[kit::by_value]\ntrait Save { fn save(&self); }\nmod p { impl super::Save for super::A { fn save(&self) {} } }\nfn run(x: A) { x.save() }",
        ),
        (
            "two values with other traits",
            "trait Open { fn open(&self); fn save(&self); }\ntrait Store { fn save(&self); }\nimpl Open for A { fn open(&self) {} fn save(&self) {} }\nimpl Store for B { fn save(&self) { B.save() } }\nfn run(x: &dyn Open, y: &dyn Store) { x.open(); let x: &dyn Store = y; x.save() }",
        ),
        (
            "two values, the second one with one trait more",
            "trait Open { fn save(&self); }\ntrait Store { fn save(self); }\nimpl Open for A { fn save(&self) {} }\nimpl Store for A { fn save(self) { B.save() } }\nfn run<T: Open, U: Open + Store>(x: T, y: U) { x.save(); let x: U = y; x.save() }",
        ),
        (
            "a `type` with a parameter that has the name of a type",
            "type Rows<A> = A;\nfn run(x: Rows<B>) { x.save() }",
        ),
        (
            "a type of a module, by a macro of the worker that makes its name",
            "macro_rules! make { ($a:ident) => { paste::paste! { pub struct [<$a Page>](pub super::B); impl std::ops::Deref for [<$a Page>] { type Target = super::B; fn deref(&self) -> &super::B { &self.0 } } } } }\nmod models { make!(User); }\nmod page { pub struct UserPage; impl UserPage { pub fn save(&self) { near() } } }\nfn run(x: models::UserPage) { x.save() }",
        ),
        (
            "an attribute with no argument",
            "#[kit::page]\nstruct Own { x: A }\nfn run(own: Own) { own.x.save() }",
        ),
        (
            "a glob of a module of another crate, by a module of the worker",
            "mod api { pub use kit::models; }\nuse api::models::*;\nmod page { pub struct Page; impl Page { pub fn save(&self) { near() } } }\nfn run(x: Page) { x.save() }",
        ),
        (
            "a crate with the name of a module in another module",
            "mod page { pub mod cache { pub struct Entry; impl Entry { pub fn save(&self) { near() } } } }\nfn run(x: cache::Entry<B>) { x.save() }",
        ),
        (
            "two traits that need each other",
            "trait Open: Store { fn save(&self); }\ntrait Store: Open {}\nimpl Open for A { fn save(&self) { B.save() } }\nfn run(x: &dyn Open) { x.save() }",
        ),
        (
            "a field of two builds",
            "struct Own {\n    #[cfg(windows)]\n    x: A,\n    #[cfg(unix)]\n    x: B,\n}\nfn run(own: Own) { own.x.save() }",
        ),
    ];
    let cases = cases.map(|(name, code)| (name, format!("{two}{code}")));
    let cases = cases
        .each_ref()
        .map(|(name, code)| (*name, code.as_str(), &[][..]));
    check(true, &cases);

    let of_b = "pub struct A;\nimpl A { pub fn save(&self) { late(\"LATE\") } }\n";
    check(
        true,
        &[
            (
                "two types with one name",
                "mod a;\nmod b;\nuse b::A;\nfn run(x: A) { x.save() }",
                &[
                    (
                        "src/a.rs",
                        "pub struct A;\nimpl A { pub fn save(&self) { near() } }\n",
                    ),
                    ("src/b.rs", of_b),
                ],
            ),
            (
                "a module that the scan does not find",
                "mod a;\nmod gone;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 use a::A;\nfn run(x: A) { x.save() }",
                &[(
                    "src/a.rs",
                    "pub struct A;\nimpl A { pub fn save(&self) { near() } }\n",
                )],
            ),
            (
                "a `String` of a module that the scan does not find",
                "mod gone;\nuse gone::*;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: String) { x.save() }",
                &[],
            ),
            (
                "a `String` of a module out of `src`, in a folder of tests",
                "#[path = \"../tests/page.rs\"]\nmod page;\nuse page::*;\nstruct A;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 trait Gives { type Out; }\nimpl Gives for A { type Out = B; }\n\
                 fn run(x: String) { x.save() }",
                &[(
                    "tests/page.rs",
                    "pub type String = <super::A as super::Gives>::Out;\n",
                )],
            ),
            (
                "a function of a module that the scan does not find",
                "mod a;\nmod gone;\nuse gone::*;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: In) { make().save() }",
                &[(
                    "src/a.rs",
                    "pub struct A;\nimpl A { pub fn save(&self) { near() } }\npub fn make() -> A { A }\n",
                )],
            ),
            (
                "a function of a module that the scan does not find, or of another one",
                "mod a;\nmod gone;\nuse a::*;\nuse gone::*;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: In) { make().save() }",
                &[(
                    "src/a.rs",
                    "pub fn make() -> std::string::String { near() }\n",
                )],
            ),
            (
                "a `String` of the file, and one of another file",
                "mod page;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 trait Turn { fn turn(&self) -> B; }\nimpl Turn for std::string::String { fn turn(&self) -> B { B } }\n\
                 fn run(x: String) { let y = x.turn(); y.save() }",
                &[(
                    "src/page.rs",
                    "pub struct A;\nimpl A { pub fn save(&self) { near() } }\n\
                     pub struct String;\nimpl String { pub fn turn(&self) -> A { A } }\n",
                )],
            ),
            (
                "a `String` that a module has from another crate",
                "mod page;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 fn run(x: In) { page::part::go(x) }",
                &[
                    ("src/page.rs", "use kit::String;\npub mod part;\n"),
                    (
                        "src/page/part.rs",
                        "use super::*;\npub fn go(x: String) { x.save() }\n",
                    ),
                ],
            ),
            (
                "a type of another crate with the name",
                "mod a;\nmod b;\nstruct B;\nimpl B { fn save(&self) { late(\"LATE\") } }\n\
                 use b::A;\nfn run(x: A) { x.save() }",
                &[
                    (
                        "src/a.rs",
                        "pub struct A;\nimpl A { pub fn save(&self) { near() } }\n",
                    ),
                    ("src/b.rs", "pub use kit::*;\n"),
                ],
            ),
        ],
    );
}

#[test]
fn a_closure_has_its_name_only_in_its_block() {
    check(
        false,
        &[
            (
                "a function with the name of a closure",
                "fn text(x: In) -> String { near() }\n\
                 fn run(x: In) -> String { text(x) }\n\
                 fn other(x: In) { let text = |x| late(\"LATE\"); text(x) }",
                &[],
            ),
            (
                "two closures with one name",
                "fn run(x: In) -> String { let write = |x| near(); write(x) }\n\
                 fn other(x: In) { let write = |x| late(\"LATE\"); write(x) }",
                &[],
            ),
            (
                "a function in a function",
                "fn run(x: In) -> String { fn write(x: In) { near() } write(x) }\n\
                 fn other(x: In) { fn write(x: In) { late(\"LATE\") } write(x) }",
                &[],
            ),
        ],
    );
    check(
        true,
        &[
            (
                "the closure of the function",
                "fn run(x: In) { let write = |x| late(\"LATE\"); write(x) }",
                &[],
            ),
            (
                "a closure in a closure",
                "fn run(x: In) { let write = |x| late(\"LATE\"); x.all(|one| write(one)) }",
                &[],
            ),
            (
                "a function in a function, which calls another one",
                "fn run(x: In) { fn write(x: In) { other(x) } write(x) }\nfn other(x: In) { late(\"LATE\") }",
                &[],
            ),
            (
                "a function after its call",
                "fn run(x: In) { write(x); fn write(x: In) { late(\"LATE\") } }",
                &[],
            ),
            (
                "a closure that another function gets",
                "fn run(x: In) { let write = |x| late(\"LATE\"); twice(write, x) }\n\
                 fn twice(write: impl Fn(In), x: In) { write(x); write(x) }",
                &[],
            ),
            (
                "a closure through a channel",
                "fn start(tx: Sender<Job>) { let job = move || late(\"LATE\"); tx.send(Box::new(job)) }\n\
                 fn run(rx: Receiver<Job>) { while let Ok(job) = rx.recv() { job() } }",
                &[],
            ),
            (
                "a closure in a place of another crate",
                "fn start() { let hook = || late(\"LATE\"); kit::HOOKS.set(hook) }\n\
                 fn run(x: In) { let hook = kit::HOOKS.get(); hook() }",
                &[],
            ),
            (
                "a closure that a closure gets",
                "fn start() { let job = move || late(\"LATE\"); kit::push(job) }\n\
                 fn run(x: In) { kit::each(|job| job()) }",
                &[],
            ),
            (
                "a closure that a function gets from another crate",
                "fn start() { let job = move || late(\"LATE\"); kit::push(job) }\n\
                 fn run(x: In) { kit::each(go) }\nfn go(job: kit::Job) { job() }",
                &[],
            ),
            (
                "a function in the closure of a function",
                "fn run(x: In) { fn write(x: In) { far(x) } kit::on(|x| write(x)) }\n\
                 fn far(x: In) { late(\"LATE\") }",
                &[],
            ),
            (
                "a name that a macro gives",
                "fn start(tx: Sender<Job>) { let job = move || late(\"LATE\"); tx.send(Box::new(job)) }\n\
                 fn run(rx: Receiver<Job>) { kit::next!(job, rx); job() }",
                &[],
            ),
            (
                "the parameter of a closure in the tokens of a macro",
                "fn start() { let job = move || late(\"LATE\"); kit::push(job) }\nfn run(x: In) { kit::open!(|job| job()) }",
                &[],
            ),
            (
                "the parameter of a function in the tokens of a macro",
                "fn start() { let job = move || late(\"LATE\"); run(job) }\nfn run(job: impl Fn() -> bool) { assert!(job()) }",
                &[],
            ),
            (
                "a closure of two builds",
                "fn start() { let job = move || late(\"LATE\"); kit::push(job) }\nfn run(x: In) {\n    #[cfg(unix)]\n    let job = kit::pop();\n    #[cfg(windows)]\n    let job = || near();\n    job()\n}",
                &[],
            ),
            (
                "generated code",
                "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn job(x: In) { near() }\nfn start() { let job = |x| late(\"LATE\"); job(1) }\nfn run(x: In) { job(x) }",
                &[],
            ),
            (
                "a closure in a name that changes",
                "fn start() { let job = move || late(\"LATE\"); kit::push(job) }\n\
                 fn run(x: In) {\n    let mut job: fn() = || near();\n    job = kit::pop();\n    job()\n}",
                &[],
            ),
            (
                "a name of a `match` in the tokens of a macro",
                "fn start() { let job = move || late(\"LATE\"); kit::push(job) }\n\
                 fn run(x: In) { println!(\"{}\", match kit::pop() { job => job() }) }",
                &[],
            ),
            (
                "a method in a block",
                "struct Store;\n\
                 fn run(x: In) { Store::save(x) }\n\
                 fn other() { impl Store { fn save(x: In) { late(\"LATE\") } } }",
                &[],
            ),
        ],
    );
}

/// Another crate, or a macro, can give the call another method.
#[test]
fn code_that_the_scan_does_not_read_can_have_the_method() {
    let two = "trait Store { fn save(&self); fn make() -> Self; }\nstruct A;\nstruct B(A);\n\
        impl Store for B { fn save(&self) { near() } fn make() -> Self { B(A) } }\n\
        impl A { fn save(&self) { late(\"LATE\") } }\n";
    let cases = [
        // `save(self)` of `kit::Save` comes before `save(&self)` of `Store`.
        (
            "a bound of another crate",
            "fn run<T: Store + kit::Save>(x: T) { x.save() }",
        ),
        (
            "a bound in a `where`",
            "fn run<T: Store>(x: T) where T: kit::Save { x.save() }",
        ),
        (
            "a bound of the function in an `impl`",
            "struct Own<T>(T);\n\
             impl<T: Store> Own<T> { fn go(&self, x: T) where T: kit::Save { x.save() } }\n\
             fn run(x: Own<B>) { x.go(x.0) }",
        ),
        (
            "a trait that needs one of another crate",
            "trait More: Store + kit::Save {}\nfn run(x: &dyn More) { x.save() }",
        ),
        (
            "a `where` of a trait",
            "trait More: Store where Self: kit::Save {}\nfn run(x: &dyn More) { x.save() }",
        ),
        (
            "a trait object of the old form",
            "fn run(x: Box<Store + kit::Save>) { x.save() }",
        ),
        (
            "a bound with the name of a marker",
            "mod kit2;\nuse kit::Send;\nfn run<T: Store + Send>(x: T) { x.save() }",
        ),
        (
            "the type that a function of a trait makes",
            "impl Store for A { fn save(&self) { near() } fn make() -> Self { A } }\n\
             fn run(x: In) { <A as Store>::make().save() }",
        ),
        (
            "a macro in a function, which can add a `Deref`",
            "impl B { fn save(&self) { near() } }\nfn other() { kit::deref!(B); }\n\
             fn run(x: B) { x.save() }",
        ),
        (
            "an attribute on an `impl`, which can add a `Deref`",
            "#[kit::deref]\nimpl B { fn open(&self) {} }\nfn run(x: B) { x.save() }",
        ),
        (
            "a `String` of another crate",
            "mod page { use kit::String;\n\
             \x20   pub mod part { use super::*; pub fn go(x: String) { x.save() } } }\n\
             fn run(x: In) { page::part::go(x) }",
        ),
        (
            "a `String` of another crate, by a module",
            "mod page { pub use kit::*; }\nuse page::*;\nfn run(x: String) { x.save() }",
        ),
        (
            "a function of another crate, by a module",
            "mod page { pub use kit::*; }\nmod part { pub fn make() -> super::B { near() } }\n\
             use page::*;\nfn run(x: In) { make().save() }",
        ),
        (
            "a bound of `Self`",
            "trait More { fn save(&self); fn go(&self) where Self: kit::Save { self.save() } }\n\
             impl More for A { fn save(&self) { near() } }\nfn run(x: A) { x.go() }",
        ),
        (
            "an `Arc` of another crate",
            "use kit::Arc;\nfn run(x: B) { let x = Arc::new(x); x.save() }",
        ),
        (
            "a macro with a new value",
            "fn run(x: B) { kit::open!(x = kit::next()); x.save() }",
        ),
    ];
    let cases = cases.map(|(name, code)| (name, format!("{two}{code}")));
    let cases = cases
        .each_ref()
        .map(|(name, code)| (*name, code.as_str(), &[][..]));
    check(true, &cases);
}

/// The scan gives a type only to a short list of forms: each other one reaches each method.
#[test]
fn another_form_gives_no_type() {
    let cases = [
        (
            "a `let` with no type",
            "fn run(x: &String) -> bool { let x = x; x.is_empty() }",
        ),
        (
            "a type and no type",
            "fn run(x: String) -> bool { if x.is_empty() { return true } let x = kit::next(); x.is_empty() }",
        ),
        (
            "a clone",
            "fn run(x: String) -> bool { x.clone().is_empty() }",
        ),
        (
            "a struct expression",
            "impl Row { fn is_empty(&self) -> bool { near() } }\n\
             fn run(x: In) -> bool { Row { id: x.id }.is_empty() }",
        ),
        (
            "what `new` returns",
            "impl Row { fn new() -> Row { kit::row() } fn is_empty(&self) -> bool { near() } }\n\
             fn run(x: In) -> bool { Row::new().is_empty() }",
        ),
        (
            "a pattern",
            "fn run(x: Option<String>) -> bool { if let Some(x) = &x { x.is_empty() } else { true } }",
        ),
        (
            "`?`",
            "fn run(x: Result<String, u8>) -> Result<bool, u8> { Ok(x?.is_empty()) }",
        ),
        (
            "`.await`",
            "async fn run(x: Next<String>) -> bool { x.await.is_empty() }",
        ),
        (
            "what a function returns",
            "fn rows(x: In) -> Vec<Row> { x.rows() }\nfn run(x: In) -> bool { rows(x).is_empty() }",
        ),
        (
            "what a function of a type returns",
            "impl Row { fn load(x: In) -> Vec<Row> { x.rows() } }\n\
             fn run(x: In) -> bool { Row::load(x).is_empty() }",
        ),
        (
            "what a method returns",
            "impl Row { fn rows(&self) -> Vec<Row> { kit::rows() } }\n\
             fn run(x: Row) -> bool { x.rows().is_empty() }",
        ),
        (
            "what is in a lock",
            "use std::sync::Mutex;\nfn run(x: &Mutex<String>) -> bool { x.lock().unwrap().is_empty() }",
        ),
        (
            "a macro",
            "fn run(x: In) -> bool { format!(\"{x}\").is_empty() }",
        ),
        (
            "a call in the tokens of a macro",
            "fn run(x: String) { info!(\"{}\", x.is_empty()) }",
        ),
        (
            "a name in the tokens of a macro of another crate",
            "fn run(x: String) -> bool { kit::go!(x); x.is_empty() }",
        ),
        (
            "a parameter of a closure",
            "fn run(x: In) -> bool { x.all(|row| row.is_empty()) }",
        ),
        (
            "a constant",
            "const ROWS: Vec<Row> = Vec::new();\nfn run(x: In) -> bool { ROWS.is_empty() }",
        ),
    ];
    let cases = cases.map(|(name, code)| {
        let code = format!("{SESSIONS}struct Row {{ id: String }}\n{code}");
        (name, code)
    });
    let cases = (cases.each_ref()).map(|(name, code)| (*name, code.as_str(), &[][..]));
    check(true, &cases);
}

/// The grammar does not know these forms, and each of them can make the `Deref`.
#[test]
fn a_form_that_the_grammar_does_not_read_can_have_a_deref() {
    let own = "struct A;\nstruct B(A);\nimpl A { fn save(&self) { late(\"LATE\") } }\n\
               mod b { impl super::B { fn save(&self) { near() } } }\nfn run(x: B) { x.save() }\n";
    for form in [
        "impl(crate) std::ops::Deref for B { type Target = A; fn deref(&self) -> &A { &self.0 } }",
        "reuse std::ops::Deref::deref for B { self.0 }",
    ] {
        let main = format!("{MAIN}{own}{form}\n");
        assert!(has_late(&[("src/main.rs", main.as_str())]), "{form}");
    }
}

/// A function and a closure of a block have their name in the handler in the block.
#[test]
fn a_handler_in_the_block_of_a_function() {
    for own in [
        "let write = |x: In| late(\"LATE\");",
        "fn write(x: In) { late(\"LATE\") }",
    ] {
        let main = format!(
            "fn main() {{\n    {own}\n    \
             iii.register_function(\"w::run\", RegisterFunction::new(move |x: In| write(x)));\n}}\n"
        );
        assert!(has_late(&[("src/main.rs", main.as_str())]), "{own}");
    }
}
