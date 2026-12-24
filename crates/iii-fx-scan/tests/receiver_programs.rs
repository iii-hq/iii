// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Programs for the types of the receivers. rustc built and ran each one, and each line with
//! `LATE` ran: so each one must be in the chain of `w::run`, or `w::run` is unread.

use std::fs;
use std::path::Path;

use iii_fx_scan::scan;

type Program<'a> = (&'a str, &'a [(&'a str, &'a str)]);

fn check(programs: &[Program]) {
    let mut wrong = Vec::new();
    for (name, files) in programs {
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("iii-fx-scan-programs")
            .join(name);
        if folder.exists() {
            fs::remove_dir_all(&folder).expect("remove the old folder");
        }
        for (file, text) in *files {
            let path = folder.join(file);
            fs::create_dir_all(path.parent().expect("a parent")).expect("make the folder");
            fs::write(path, text).expect("write the file");
        }
        let found = scan(&folder, None).expect("the scan");
        if found
            .unread
            .iter()
            .any(|u| u.id.as_deref() == Some("w::run"))
        {
            continue;
        }
        let chain = &found.functions["w::run"];
        for (file, text) in *files {
            for (at, line) in text
                .lines()
                .enumerate()
                .filter(|(_, line)| line.contains("LATE"))
            {
                let has = |(of, first, last): &(String, usize, usize)| {
                    of == file && (*first..=*last).contains(&(at + 1))
                };
                if !chain.iter().any(has) {
                    wrong.push(format!("{name}: {file}:{}: {}", at + 1, line.trim()));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "not in the chain:\n{}", wrong.join("\n"));
}

/// Another type looks like the one of the receiver.
#[test]
fn a_receiver_that_the_scan_takes_for_another_type() {
    check(&[
        (
            "a1_arc_as_ref",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
struct Meta;
struct Page { meta: Meta }
impl Meta { fn save(&self) { say("near") } }
impl Page { fn save(&self) {
    say("LATE") } }
impl AsRef<Meta> for Page { fn as_ref(&self) -> &Meta { &self.meta } }
struct Ctx { page: Arc<Page> }
impl Ctx { fn go(&self) { self.page.as_ref().save() } }
fn run(_: In) { Ctx { page: Arc::new(Page { meta: Meta }) }.go() }
"##,
            )],
        ),
        (
            "a2_arc_as_ref_path",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::path::{Path, PathBuf};
use std::sync::Arc;
struct TempFile { path: PathBuf }
impl AsRef<Path> for TempFile { fn as_ref(&self) -> &Path { &self.path } }
impl TempFile { fn remove(&self) {
    say("LATE") } }
fn clean(file: &Arc<TempFile>) { file.as_ref().remove() }
fn run(_: In) { clean(&Arc::new(TempFile { path: PathBuf::new() })) }
"##,
            )],
        ),
        (
            "a3_box_as_mut",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Buf;
struct Page { buf: Buf }
impl Buf { fn save(&mut self) { say("near") } }
impl Page { fn save(&mut self) {
    say("LATE") } }
impl AsMut<Buf> for Page { fn as_mut(&mut self) -> &mut Buf { &mut self.buf } }
fn go(mut page: Box<Page>) { page.as_mut().save() }
fn run(_: In) { go(Box::new(Page { buf: Buf })) }
"##,
            )],
        ),
        (
            "a4_iterator_last",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Row;
struct Job;
impl Row { fn save(&self) {
    say("LATE") } }
impl Job { fn save(&self) { say("near") } }
struct Rows { left: u8, job: Option<Job> }
impl Iterator for Rows { type Item = Row; fn next(&mut self) -> Option<Row> { self.left = self.left.checked_sub(1)?; Some(Row) } }
impl Rows { fn last(&self) -> Option<&Job> { self.job.as_ref() } }
fn go(rows: Rows) { rows.last().unwrap().save() }
fn run(_: In) { go(Rows { left: 2, job: Some(Job) }) }
"##,
            )],
        ),
        (
            "a6_arc_dyn_as_ref",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
struct Meta;
impl Meta { fn save(&self) { say("near") } }
trait Store { fn as_ref(&self) -> &Meta; fn save(&self); }
struct Disk { meta: Meta }
impl Store for Disk { fn as_ref(&self) -> &Meta { &self.meta } fn save(&self) {
    say("LATE") } }
fn go(store: Arc<dyn Store>) { store.as_ref().save() }
fn run(_: In) { go(Arc::new(Disk { meta: Meta })) }
"##,
            )],
        ),
        (
            "b1_module_of_another_crate",
            &[
                (
                    "src/main.rs",
                    r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

pub use kit::models;
mod domain;
pub struct Account;
impl Account { pub fn save(&self) {
    say("LATE") } }
fn go(page: crate::models::Page<Account>) { page.owner.save() }
fn run(_: In) { go(kit::models::Page { owner: Account }) }
"##,
                ),
                (
                    "src/domain.rs",
                    r##"pub struct User;
impl User { pub fn save(&self) { crate::say("near") } }
pub struct Page { pub owner: User }
"##,
                ),
            ],
        ),
        (
            "b2_function_of_a_module_of_another_crate",
            &[
                (
                    "src/main.rs",
                    r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

pub use kit::models;
mod domain;
pub struct Account;
impl Account { pub fn save(&self) {
    say("LATE") } }
fn run(_: In) { crate::models::open(Account).save() }
"##,
                ),
                (
                    "src/domain.rs",
                    r##"pub struct User;
impl User { pub fn save(&self) { crate::say("near") } }
pub fn open(_: u8) -> User { User }
"##,
                ),
            ],
        ),
        (
            "b3_crate_with_the_name_of_a_module",
            &[
                (
                    "src/main.rs",
                    r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod adapters;
mod service;
fn run(_: In) { service::go() }
"##,
                ),
                (
                    "src/adapters/mod.rs",
                    r##"pub mod cache;
"##,
                ),
                (
                    "src/adapters/cache.rs",
                    r##"pub struct User;
impl User { pub fn save(&self) { crate::say("near") } }
pub struct Entry { user: User }
impl Entry { pub fn value(&self) -> &User { &self.user } }
"##,
                ),
                (
                    "src/service.rs",
                    r##"use cache::Entry;
struct Account;
impl Account { fn save(&self) {
    crate::say("LATE") } }
fn keep(entry: &Entry<Account>) { entry.value().save() }
pub fn go() { keep(&Entry(Account)) }
"##,
                ),
            ],
        ),
        (
            "b4_function_of_a_crate_with_the_name_of_a_module",
            &[
                (
                    "src/main.rs",
                    r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod adapters;
mod service;
fn run(_: In) { service::go() }
"##,
                ),
                (
                    "src/adapters/mod.rs",
                    r##"pub mod cache;
"##,
                ),
                (
                    "src/adapters/cache.rs",
                    r##"pub struct User;
impl User { pub fn save(&self) { crate::say("near") } }
pub fn keep(_: u8) -> User { User }
"##,
                ),
                (
                    "src/service.rs",
                    r##"struct Account;
impl Account { fn save(&self) {
    crate::say("LATE") } }
pub fn go() { cache::keep(Account).save() }
"##,
                ),
            ],
        ),
        (
            "b5_types_of_a_macro_with_no_name",
            &[
                (
                    "src/main.rs",
                    r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod domain;
pub mod pb { kit::include_pages!("pages"); }
impl pb::Account { fn save(&self) {
    say("LATE") } }
fn go(page: pb::Page) { page.owner.save() }
fn run(_: In) { go(pb::Page { owner: pb::Account }) }
"##,
                ),
                (
                    "src/domain.rs",
                    r##"pub struct User;
impl User { pub fn save(&self) { crate::say("near") } }
pub struct Account { pub id: u8 }
pub struct Page { pub owner: User }
"##,
                ),
            ],
        ),
        (
            "c1_delegate",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
impl Store for Remote { delegate::delegate! { to self.client { fn save(&self); } } }
struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "c2_own_macro_in_impl",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
macro_rules! forward { ($name:ident) => { fn $name(&self) { self.client.$name() } } }
impl Store for Remote { forward!(save); }
struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "c3_macro_of_a_crate_with_no_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
impl Store for Remote { kit::forward_save!(client); }
struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "c6_generic_bound",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
impl Store for Remote { delegate::delegate! { to self.client { fn save(&self); } } }
fn go<S: Store>(store: &S) { store.save() }
fn run(_: In) { go(&Remote { client: Client }) }
"##,
            )],
        ),
        (
            "d1_path_of_a_trait",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Job { fn save(&self) { say("near") } }
impl Page { fn save(&self) {
    say("LATE") } }
trait Load { fn load() -> Self; }
impl Load for Page { fn load() -> Self { Page } }
fn load() -> Job { Job }
fn run(_: In) { let page = <Page as Load>::load(); page.save(); }
"##,
            )],
        ),
        (
            "d2_type_with_its_parameter",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Row;
impl Job { fn save(&self) { say("near") } }
impl Row { fn save(&self) {
    say("LATE") } }
struct Page<T> { of: Option<T> }
impl<T> Page<T> { fn load() -> Row { Row } }
fn load() -> Job { Job }
fn run(_: In) { let page = Page::<u8>::load(); page.save(); }
"##,
            )],
        ),
        (
            "e2_let_in_pin_ref",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| iii_sdk::block_on(run(x))));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }
fn next(_: &Page) -> Job { Job }
async fn go(task: Page) { tokio::pin! { let task = next(&task); } task.save() }
async fn run(_: In) { go(Page).await }
"##,
            )],
        ),
        (
            "e3_parameter_of_two_builds",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }
fn go(#[cfg(windows)] x: Page, #[cfg(unix)] x: Job) { x.save() }
fn run(_: In) { go(Job) }
"##,
            )],
        ),
        (
            "e6_deref_by_another_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::ops::Deref as Points;
struct Job;
struct Page(Job);
impl Points for Page { type Target = Job; fn deref(&self) -> &Job { &self.0 } }
mod b { impl super::Page { fn save(&self) { super::say("near") } } }
impl Job { fn save(&self) {
    say("LATE") } }
fn go(x: Page) { x.save() }
fn run(_: In) { go(Page(Job)) }
"##,
            )],
        ),
        (
            "g1_derive_of_the_trait",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
#[derive(kit_derive::Store)]
struct Remote { client: Client }

struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "g2_attribute_on_the_impl",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
#[kit_derive::to_client]
impl Store for Remote {}
struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "g3_closure_in_a_condition",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

struct Own { page: Option<Page> }
fn yes(f: impl Fn() -> bool) -> bool { f() }
fn go(page: Job, own: &Own) { if yes(|| if let Some(page) = &own.page { page.save(); true } else { false }) { page.save() } }
fn run(_: In) { go(Job, &Own { page: Some(Page) }) }
"##,
            )],
        ),
        (
            "g4_two_builds_other_order",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(#[cfg(any())] x: Page, #[cfg(all())] x: Job) { x.save() }
fn run(_: In) { go(Job) }
"##,
            )],
        ),
        (
            "g5_two_builds_closure",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn run(_: In) { let go = |#[cfg(any())] x: Page, #[cfg(all())] x: Job| x.save(); go(Job) }
"##,
            )],
        ),
        (
            "g6_iterator_max_by_value",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Row;
struct Job;
impl Row { fn save(&self) {
    say("LATE") } }
impl Job { fn save(&self) { say("near") } }
struct Rows { left: u8, job: Job }
impl Iterator for Rows { type Item = Row; fn next(&mut self) -> Option<Row> { self.left = self.left.checked_sub(1)?; Some(Row) } }
impl Rows { fn into_iter(&self) -> std::option::IntoIter<Job> { Some(Job).into_iter() } fn peek(&self) -> &Job { &self.job } fn nth(&self, _: usize) -> Option<&Job> { Some(&self.job) } }
fn go(rows: &mut Rows) { rows.nth(0).unwrap().save() }
fn run(_: In) { go(&mut Rows { left: 2, job: Job }) }
"##,
            )],
        ),
        (
            "g7_as_ref_of_a_field_box",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Config;
struct Session { config: Config }
impl Config { fn check(&self) { say("near") } }
impl Session { fn check(&self) {
    say("LATE") } }
impl AsRef<Config> for Session { fn as_ref(&self) -> &Config { &self.config } }
struct Pool { session: Box<Session> }
impl Pool { fn session(&self) -> &Session { self.session.as_ref() } fn go(&self) { let session = self.session.as_ref(); session.check() } }
fn run(_: In) { Pool { session: Box::new(Session { config: Config }) }.go() }
"##,
            )],
        ),
        (
            "g9_macro_impl_for_std",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Save { fn save(&self); }
struct Page;
struct Disk;
impl Disk { fn save(&self) { say("near") } }
impl Page { fn save(&self) {
    say("LATE") } }
macro_rules! first { ($name:ident) => { fn $name(&self) { self[0].$name() } } }
impl Save for Vec<Page> { first!(save); }
fn go(pages: Vec<Page>) { pages.save() }
fn run(_: In) { go(vec![Page]) }
"##,
            )],
        ),
    ]);
}

/// Ordinary forms of a value, of a name and of a type.
#[test]
fn a_form_that_holds() {
    check(&[
        (
            "a5_ref_as_ref_control",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Meta;
struct Page { meta: Meta }
impl Meta { fn save(&self) {
    say("LATE") } }
impl Page { fn save(&self) { say("near") } }
impl AsRef<Meta> for Page { fn as_ref(&self) -> &Meta { &self.meta } }
fn go(page: &Page) { page.as_ref().save() }
fn run(_: In) { go(&Page { meta: Meta }) }
"##,
            )],
        ),
        (
            "a7_arc_borrow",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::borrow::Borrow;
use std::sync::Arc;
struct Meta;
struct Page { meta: Meta }
impl Meta { fn save(&self) { say("near") } }
impl Page { fn save(&self) {
    say("LATE") } }
impl Borrow<Meta> for Page { fn borrow(&self) -> &Meta { &self.meta } }
fn keep(page: &Page) { page.save() }
fn go(page: Arc<Page>) { let own: &Page = page.borrow(); own.save() }
fn run(_: In) { go(Arc::new(Page { meta: Meta })) }
"##,
            )],
        ),
        (
            "a8_arc_to_string",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::fmt;
use std::sync::Arc;
struct Title;
impl Title { fn show(&self) { say("near") } }
struct Page;
impl fmt::Display for Page { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("x") } }
impl Page { fn to_string(&self) -> Title { Title } }
trait Show { fn show(&self); }
impl Show for String { fn show(&self) {
    say("LATE") } }
fn go(page: Arc<Page>) { page.to_string().show() }
fn run(_: In) { go(Arc::new(Page)) }
"##,
            )],
        ),
        (
            "b6_std_module_and_own_module",
            &[
                (
                    "src/main.rs",
                    r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod mem;
struct Page;
impl Page { fn save(&self) {
    say("LATE") } }
fn go(page: &mut Option<Page>) { std::mem::take(page).unwrap().save(); }
fn run(_: In) { go(&mut Some(Page)) }
"##,
                ),
                (
                    "src/mem.rs",
                    r##"pub struct User;
impl User { pub fn save(&self) { crate::say("near") } }
pub fn take(_: u8) -> Option<User> { None }
"##,
                ),
            ],
        ),
        (
            "c4_macro_makes_the_impl",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
macro_rules! store { ($t:ident) => { impl Store for $t { fn save(&self) { self.client.save() } } } }
store!(Remote);
struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "c5_by_hand_control",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Store { fn save(&self); }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
impl Store for Remote { fn save(&self) { self.client.save() } }
struct Ctx { store: Arc<dyn Store> }
impl Ctx { fn go(&self) { self.store.save() } }
fn run(_: In) { Ctx { store: Arc::new(Remote { client: Client }) }.go() }
"##,
            )],
        ),
        (
            "c7_attribute_makes_more_impls",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Save { fn save(&self); }
struct Disk;
struct Row;
impl Save for Row { fn save(&self) { say("near") } }
trait Job { fn work(&self); }
#[duplicate::duplicate_item(Kind; [Disk]; [Row])]
impl Job for Kind { fn work(&self) {
    say("LATE") } }
fn run(_: In) { Disk.work() }
"##,
            )],
        ),
        (
            "e1_let_in_pin",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| iii_sdk::block_on(run(x))));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }
async fn go(task: Page) { task.save(); tokio::pin! { let task = async { Job }; } task.await.save() }
async fn run(_: In) { go(Page).await }
"##,
            )],
        ),
        (
            "e4_raw_borrow",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }
fn go(x: Page) { let x = unsafe { &*&raw const *&Job }; x.save() }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "e5_raw_borrow_before",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }
fn go(x: Page) { let y = 1u8; let p = &raw const y; let x = Job; let _ = p; x.save() }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "e7_function_in_a_block",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

fn apply(f: impl Fn()) { f() }
fn go() { fn save() {
    say("LATE") } apply(save) }
fn run(_: In) { go() }
"##,
            )],
        ),
        (
            "e8_closure_in_a_struct",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Ops { save: Box<dyn Fn()> }
fn ops() -> Ops { let save = || {
    say("LATE") }; Ops { save: Box::new(save) } }
fn run(_: In) { let Ops { save } = ops(); save() }
"##,
            )],
        ),
        (
            "f01_async_trait",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| iii_sdk::block_on(run(x))));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
use tokio::sync::RwLock;
#[async_trait::async_trait]
trait Adapter: Send + Sync { async fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
#[async_trait::async_trait]
impl Adapter for Disk { async fn save(&self) {
    say("LATE") } }
struct Ctx { adapter: Arc<RwLock<Option<Arc<dyn Adapter>>>> }
impl Ctx { async fn go(&self) { if let Some(adapter) = self.adapter.read().await.as_ref() { adapter.save().await } } }
async fn run(_: In) { Ctx { adapter: Arc::new(RwLock::new(Some(Arc::new(Disk)))) }.go().await }
"##,
            )],
        ),
        (
            "f02_forward_arc",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

use std::sync::Arc;
impl<T: Store + ?Sized> Store for Arc<T> { fn save(&self) { (**self).save() } }
fn go(store: impl Store) { store.save() }
fn run(_: In) { let store: Arc<dyn Store> = Arc::new(Disk); go(store) }
"##,
            )],
        ),
        (
            "f03_supertrait",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Reader { fn read(&self); }
trait Writer { fn save(&self); }
trait Full: Reader + Writer {}
impl<T: Reader + Writer> Full for T {}
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Reader for Disk { fn read(&self) {} }
impl Writer for Disk { fn save(&self) {
    say("LATE") } }
fn go(all: &dyn Full) { all.read(); all.save() }
fn run(_: In) { go(&Disk) }
"##,
            )],
        ),
        (
            "f04_question_mark",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

use anyhow::Result;
fn open() -> Result<Box<dyn Store>> { Ok(Box::new(Disk)) }
fn go() -> Result<()> { let store = open()?; store.save(); Ok(()) }
fn run(_: In) { go().unwrap() }
"##,
            )],
        ),
        (
            "f05_newtype_deref",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Inner;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Inner { fn save(&self) {
    say("LATE") } }
#[derive(Clone)]
struct Handle(std::sync::Arc<Inner>);
impl std::ops::Deref for Handle { type Target = Inner; fn deref(&self) -> &Inner { &self.0 } }
fn go(handle: Handle) { let own = handle.clone(); own.save() }
fn run(_: In) { go(Handle(std::sync::Arc::new(Inner))) }
"##,
            )],
        ),
        (
            "f06_poison",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

use std::sync::{Arc, Mutex, PoisonError};
struct Ctx { job: Arc<Mutex<Job>> }
impl Ctx { fn go(&self) { let job = self.job.lock().unwrap_or_else(PoisonError::into_inner); job.save() } }
fn run(_: In) { Ctx { job: Arc::new(Mutex::new(Job)) }.go() }
"##,
            )],
        ),
        (
            "f07_generic_service",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

struct Service<S> { store: S }
impl<S: Store> Service<S> { fn go(&self) { self.store.save() } }
fn run(_: In) { Service { store: Disk }.go() }
"##,
            )],
        ),
        (
            "f08_let_else_same_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

impl Page { fn next(&self) -> Option<Job> { Some(Job) } }
fn go(page: Page) { let Some(page) = page.next() else { return }; page.save() }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "f09_if_let_same_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

struct Own { page: Option<Job> }
fn go(page: Page, own: &Own) { if let Some(page) = &own.page { page.save() } }
fn run(_: In) { go(Page, &Own { page: Some(Job) }) }
"##,
            )],
        ),
        (
            "f10_shorthand_pattern_same_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

struct Own { page: Job }
fn go(page: Page, own: Own) { let Own { page } = own; page.save() }
fn run(_: In) { go(Page, Own { page: Job }) }
"##,
            )],
        ),
        (
            "f11_match_arm_same_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Page, job: Result<Job, u8>) { match job { Ok(page) => page.save(), Err(_) => {} } }
fn run(_: In) { go(Page, Ok(Job)) }
"##,
            )],
        ),
        (
            "f12_typestate",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::marker::PhantomData;
struct Draft;
struct Live;
struct Page<S> { state: PhantomData<S> }
impl Page<Draft> { fn new() -> Self { Page { state: PhantomData } } fn next(self) -> Page<Live> { Page { state: PhantomData } } fn save(&self) { say("near") } }
impl Page<Live> { fn save(&self) {
    say("LATE") } }
fn run(_: In) { let page = Page::<Draft>::new().next(); page.save() }
"##,
            )],
        ),
        (
            "f13_trait_for_option",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Save { fn save(&self); }
struct Page;
impl Save for Page { fn save(&self) {
    say("LATE") } }
impl<T: Save> Save for Option<T> { fn save(&self) { if let Some(own) = self { own.save() } } }
fn go(page: Option<Page>) { page.save() }
fn run(_: In) { go(Some(Page)) }
"##,
            )],
        ),
        (
            "f14_trait_for_vec",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Save { fn save(&self); }
struct Page;
impl Save for Page { fn save(&self) {
    say("LATE") } }
impl<T: Save> Save for Vec<T> { fn save(&self) { for own in self { own.save() } } }
fn go(pages: &Vec<Page>) { pages.save() }
fn run(_: In) { go(&vec![Page]) }
"##,
            )],
        ),
        (
            "f15_struct_in_a_function",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

use std::sync::Arc;
fn make() -> Arc<dyn Store> {
    fn helper() {
        say("LATE2") }
    struct Tmp;
    impl Store for Tmp { fn save(&self) { helper() } }
    Arc::new(Tmp)
}
fn run(_: In) { make().save(); Disk.save() }
"##,
            )],
        ),
        (
            "f16_self_arc",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

use std::sync::Arc;
struct Ctx { job: Job }
impl Ctx { fn go(self: Arc<Self>) { let own = Arc::clone(&self); own.finish() } fn finish(&self) { self.job.save() } }
fn run(_: In) { Arc::new(Ctx { job: Job }).go() }
"##,
            )],
        ),
        (
            "f17_extension_of_a_trait",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

trait StoreExt { fn put(&self); }
impl<T: Store + ?Sized> StoreExt for T { fn put(&self) { self.save() } }
fn go(store: &dyn Store) { store.put() }
fn run(_: In) { go(&Disk) }
"##,
            )],
        ),
        (
            "f18_function_as_store",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
impl<F: Fn()> Store for F { fn save(&self) { self() } }
struct Disk;
impl Store for Disk { fn save(&self) { say("near") } }
fn late() {
    say("LATE") }
fn go(store: &dyn Store) { store.save() }
fn run(_: In) { go(&late) }
"##,
            )],
        ),
        (
            "f19_two_traits_one_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait A { fn save(&self); }
trait B { fn save(&self); }
struct Page;
impl A for Page { fn save(&self) { say("near") } }
impl B for Page { fn save(&self) {
    say("LATE") } }
fn go<T: B>(x: &T) { x.save() }
fn run(_: In) { go(&Page) }
"##,
            )],
        ),
        (
            "f20_raw_field",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

struct Own { r#type: Job }
impl Own { fn go(&self) { self.r#type.save() } }
fn run(_: In) { Own { r#type: Job }.go() }
"##,
            )],
        ),
        (
            "f21_closure_and_function_same_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod kept { pub fn save() {
    crate::say("LATE") } }
use kept::save;
fn other() { let save = || say("near"); save() }
fn run(_: In) { save(); if false { other() } }
"##,
            )],
        ),
        (
            "f22_spawn",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| iii_sdk::block_on(run(x))));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

use std::sync::Arc;
async fn go(store: &Arc<dyn Store + Send + Sync>) { let store = store.clone(); let task = async move { store.save() }; task.await }
async fn run(_: In) { let store: Arc<dyn Store + Send + Sync> = Arc::new(Disk); go(&store).await }
"##,
            )],
        ),
        (
            "f23_enum_store",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Disk { fn save(&self) {
    say("LATE") } }
enum Any { Disk(Disk), Client(Client) }
impl Any { fn save(&self) { match self { Any::Disk(own) => own.save(), Any::Client(own) => own.save() } } }
fn go(any: &Any) { any.save() }
fn run(_: In) { go(&Any::Disk(Disk)) }
"##,
            )],
        ),
        (
            "f24_impl_trait_captures",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn save(&self); }
struct Disk;
struct Client;
impl Client { fn save(&self) { say("near") } }
impl Store for Disk { fn save(&self) {
    say("LATE") } }

struct Own { disk: Disk }
impl Own { fn store(&self) -> impl Store + use<> { Disk } }
fn run(_: In) { let own = Own { disk: Disk }; let store = own.store(); store.save() }
"##,
            )],
        ),
        (
            "f25_trait_default_calls_part",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Store { fn put(&self); fn save(&self) { self.put() } }
struct Disk;
struct Client;
impl Client { fn put(&self) { say("near") } }
impl Store for Disk { fn put(&self) {
    say("LATE") } }
fn go(store: &dyn Store) { store.save() }
fn run(_: In) { go(&Disk) }
"##,
            )],
        ),
        (
            "f26_select",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| iii_sdk::block_on(run(x))));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

async fn next() -> Job { Job }
async fn go(page: Page) { tokio::select! { page = next() => page.save() } }
async fn run(_: In) { go(Page).await }
"##,
            )],
        ),
        (
            "f27_macro_reads_shadow",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Page, jobs: Vec<Job>) { println!("{:?}", jobs.iter().map(|page| page.save()).collect::<Vec<_>>()) }
fn run(_: In) { go(Page, vec![Job]) }
"##,
            )],
        ),
        (
            "f28_from_guard",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

use parking_lot::RwLock;
struct Ctx { job: RwLock<Option<Job>> }
impl Ctx { fn go(&self) { let held = self.job.read(); if let Some(page) = held.as_ref() { page.save() } } }
fn run(_: In) { Ctx { job: RwLock::new(Some(Job)) }.go() }
"##,
            )],
        ),
        (
            "f29_drop_of_a_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Page) { { let page = Job; page.save() } if false { page.save() } }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "f30_inner_function_same_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Load { fn load(&self) -> Job; }
struct Job;
struct Row;
struct Page;
impl Job { fn save(&self) {
    say("LATE") } }
impl Row { fn save(&self) { say("near") } }
impl Load for Page { fn load(&self) -> Job { Job } }
struct Other;
impl Other { fn load(&self) -> Row { Row } }
fn go(page: &Page) { page.load().save() }
fn run(_: In) { go(&Page) }
"##,
            )],
        ),
        (
            "g8_delegate_by_value_type",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

trait Save { fn save(&self); }
struct Client;
impl Client { fn save(&self) {
    say("LATE") } }
struct Remote { client: Client }
impl Remote { delegate::delegate! { to self.client { fn save(&self); } } }
struct Other;
impl Save for Other { fn save(&self) { say("near") } }
fn go(remote: &Remote) { remote.save() }
fn run(_: In) { go(&Remote { client: Client }) }
"##,
            )],
        ),
        (
            "i01_let_in_an_inner_block",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Job) { { let page: Page = Page; let _ = &page; } page.save() }
fn run(_: In) { go(Job) }
"##,
            )],
        ),
        (
            "i02_typed_let_after_a_use",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Job) { page.save(); let page: Page = Page; let _ = page; }
fn run(_: In) { go(Job) }
"##,
            )],
        ),
        (
            "i03_two_modules_one_name",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod a { pub struct Page; impl Page { pub fn save(&self) { crate::say("near") } } }
mod b { pub struct Page; impl Page { pub fn save(&self) {
    crate::say("LATE") } } }
struct Own { page: b::Page }
fn go(own: &Own) { own.page.save() }
fn run(_: In) { go(&Own { page: b::Page }) }
"##,
            )],
        ),
        (
            "i04_two_modules_one_name_with_fields",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod x { use crate::say; pub struct User; impl User { pub fn save(&self) { say("near") } } pub struct Job; impl Job { pub fn save(&self) {
    say("LATE") } } }
mod a { pub struct Page { pub by: crate::x::User } }
mod b { pub struct Page { pub by: crate::x::Job } }
use b::Page;
fn go(page: &Page) { page.by.save() }
fn run(_: In) { go(&Page { by: x::Job }) }
"##,
            )],
        ),
        (
            "i05_use_as",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

mod names { pub(crate) use super::Job as Page2; }
use names::Page2 as Sheet;
fn go(sheet: Sheet) { sheet.save() }
fn run(_: In) { go(Job) }
"##,
            )],
        ),
        (
            "i06_use_of_two_builds",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod disk { pub struct Backend; impl Backend { pub fn save(&self) {
    crate::say("LATE") } } }
mod memory { pub struct Memory; impl Memory { pub fn save(&self) { crate::say("near") } } }
#[cfg(all())]
use disk::Backend;
#[cfg(any())]
use memory::Memory as Backend;
struct Own { backend: Backend }
fn go(own: &Own) { own.backend.save() }
fn run(_: In) { go(&Own { backend: Backend }) }
"##,
            )],
        ),
        (
            "i07_type_of_two_builds",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

#[cfg(any())]
type Os = Page;
#[cfg(all())]
type Os = Job;
struct Own { os: Os }
fn go(own: &Own) { own.os.save() }
fn run(_: In) { go(&Own { os: Job }) }
"##,
            )],
        ),
        (
            "i08_module_of_two_builds",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

#[cfg(any())]
mod os { pub type Os = super::Page; }
#[cfg(all())]
mod os { pub type Os = super::Job; }
struct Own { os: os::Os }
fn go(own: &Own) { own.os.save() }
fn run(_: In) { go(&Own { os: Job }) }
"##,
            )],
        ),
        (
            "i09_field_of_two_builds",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

struct Own { #[cfg(any())] os: Page, #[cfg(all())] os: Job }
fn go(own: &Own) { own.os.save() }
fn run(_: In) { go(&Own { os: Job }) }
"##,
            )],
        ),
        (
            "i10_field_with_an_alias",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

use std::sync::{Arc, Mutex};
type Shared = Arc<Mutex<Job>>;
struct Own { job: Shared }
impl Own { fn go(&self) { let job = self.job.lock().unwrap(); job.save() } }
fn run(_: In) { Own { job: Arc::new(Mutex::new(Job)) }.go() }
"##,
            )],
        ),
        (
            "i11_alias_in_two_modules",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

mod a { pub type Db = super::Page; }
mod b { pub type Db = super::Job; }
struct Own { db: b::Db }
fn go(own: &Own) { own.db.save() }
fn run(_: In) { go(&Own { db: Job }) }
"##,
            )],
        ),
        (
            "i12_alias_in_a_function",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

type Db = Page;
fn go() { type Db = Job; let db: Db = Job; db.save() }
fn run(_: In) { go() }
"##,
            )],
        ),
        (
            "i13_field_through_a_deref",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

pub struct Job;
pub struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

mod guard {
    pub struct Guard { page: super::Page, inner: super::Inner }
    impl Guard { pub fn new() -> Self { Guard { page: super::Page, inner: super::Inner { page: super::Job } } } }
    impl std::ops::Deref for Guard { type Target = super::Inner; fn deref(&self) -> &super::Inner { &self.inner } }
}
pub struct Inner { page: Job }
fn go(guard: guard::Guard) { guard.page.save() }
fn run(_: In) { go(guard::Guard::new()) }
"##,
            )],
        ),
        (
            "i14_private_method_and_a_deref",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

pub struct Job;
pub struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

mod guard {
    pub struct Guard { pub inner: super::Job }
    impl Guard { fn save(&self) { super::say("near") } }
    impl std::ops::Deref for Guard { type Target = super::Job; fn deref(&self) -> &super::Job { &self.inner } }
}
fn go(guard: guard::Guard) { guard.save() }
fn run(_: In) { go(guard::Guard { inner: Job }) }
"##,
            )],
        ),
        (
            "i15_after_an_if_let",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

impl Job { fn next(&self) -> Option<Page> { None } }
fn go(page: Job) { if let Some(page) = page.next() { page.save() } page.save() }
fn run(_: In) { go(Job) }
"##,
            )],
        ),
        (
            "i16_closure_parameter",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn each(f: impl Fn(&Job)) { f(&Job) }
fn go(page: Page) { let _ = &page; each(|page| page.save()) }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "i17_pattern_in_a_parameter",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go((page, _): (Job, Page)) { page.save() }
fn run(_: In) { go((Job, Page)) }
"##,
            )],
        ),
        (
            "i18_for_over_itself",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

impl Page { fn jobs(&self) -> Vec<Job> { vec![Job] } }
fn go(page: Page) { for page in page.jobs() { page.save() } }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "i19_inner_function",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Page) { fn inner(page: Job) { page.save() } let _ = page; inner(Job) }
fn run(_: In) { go(Page) }
"##,
            )],
        ),
        (
            "i20_struct_in_a_function",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go() { struct Page; impl Page { fn save(&self) {
    say("LATE2") } } let page: Page = Page; page.save() }
fn run(_: In) { go(); Job.save() }
"##,
            )],
        ),
        (
            "i21_trait_for_an_arc",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

use std::sync::Arc;
trait Save { fn save(&self); }
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Save for Arc<Page> { fn save(&self) {
    say("LATE") } }
fn go(page: Arc<Page>) { page.save() }
fn run(_: In) { go(Arc::new(Page)) }
"##,
            )],
        ),
        (
            "i22_own_type_with_the_name_of_std",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod sync { pub struct Mutex<T>(pub T); impl<T> Mutex<T> { pub fn lock(&self) -> &T { &self.0 } } }
use sync::Mutex;
struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }
struct Own { job: Mutex<Job> }
impl Own { fn go(&self) { self.job.lock().save() } }
fn run(_: In) { Own { job: Mutex(Job) }.go() }
"##,
            )],
        ),
        (
            "i23_type_parameter_with_a_default",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

struct Own<S = Page> { store: S }
trait Save { fn put(&self); }
impl Save for Job { fn put(&self) { self.save() } }
impl<S: Save> Own<S> { fn go(&self) { self.store.put() } }
fn run(_: In) { Own { store: Job }.go() }
"##,
            )],
        ),
        (
            "i24_same_name_as_a_type_of_a_crate",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

mod own { pub struct Entry { pub user: super::User } impl Entry { pub fn value(&self) -> &super::User { &self.user } } }
use cache::Entry;
struct User;
struct Account;
impl User { fn save(&self) { say("near") } }
impl Account { fn save(&self) {
    say("LATE") } }
struct Own { entry: Entry<Account> }
fn go(own: &Own) { own.entry.value().save() }
fn run(_: In) { go(&Own { entry: Entry(Account) }) }
"##,
            )],
        ),
        (
            "i25_let_in_a_match_arm",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Job;
struct Page;
impl Page { fn save(&self) { say("near") } }
impl Job { fn save(&self) {
    say("LATE") } }

fn go(page: Job, n: u8) { match n { 0 => { let page: Page = Page; page.save() } _ => page.save() } }
fn run(_: In) { go(Job, 1) }
"##,
            )],
        ),
        (
            "h08_from_by_name_control",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Row;
struct Page;
impl From<Row> for Page { fn from(_: Row) -> Page {
    say("LATE"); Page } }
fn run(_: In) { let _page = Page::from(Row); }
"##,
            )],
        ),
    ]);
}

/// `Page::<u8>::load()` is a function of `Page`, not a free function `load`.
#[test]
fn a_function_by_a_type_with_its_parameter() {
    check(&[(
        "d4_call_by_a_type_with_its_parameter",
        &[(
            "src/main.rs",
            r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }

struct Page<T> { of: Option<T> }
impl<T> Page<T> { fn load() -> Self {
    say("LATE"); Page { of: None } } }
fn run(_: In) { let _page = Page::<u8>::load(); }
"##,
        )],
    )]);
}

/// rustfmt writes long generics on more than one line.
#[test]
fn generics_on_more_than_one_line() {
    check(&[
        (
            "generics_on_lines",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }
struct Page<T>(T);
struct Else;
impl Else { fn load() { say("near") } }
impl<T> Page<T> { fn load() {
    say("LATE") } }
fn run(_: In) {
    Page::<
        Vec<u8>,
    >::load()
}
"##,
            )],
        ),
        (
            "two_generics_on_lines",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }
struct Page<T, V>(T, V);
struct Else;
impl Else { fn load() { say("near") } }
impl<T, V> Page<T, V> { fn load() {
    say("LATE") } }
fn run(_: In) {
    Page::<
        Vec<u8>,
        std::collections::HashMap<String, u8>,
    >::load()
}
"##,
            )],
        ),
        (
            "impl_on_lines",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }
struct Page<T, V>(T, V);
struct Else;
impl Else { fn load() { say("near") } }
impl<T, V>
    Page<
        T,
        V,
    >
{ fn load() {
    say("LATE") } }
fn run(_: In) { Page::<u8, u8>::load() }
"##,
            )],
        ),
        (
            "impl_on_lines_plain_call",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }
struct Page<T, V>(T, V);
struct Else;
impl Else { fn load() { say("near") } }
impl
    Page<
        u8,
        u8,
    >
{ fn load() {
    say("LATE") } }
fn run(_: In) { Page::load() }
"##,
            )],
        ),
        (
            "deref_on_lines",
            &[(
                "src/main.rs",
                r##"fn main() {
    let iii = iii_sdk::worker();
    iii.register_function("w::run", RegisterFunction::new(|x: In| run(x)));
}
use iii_sdk::{In, RegisterFunction};
fn say(s: &str) { println!("RAN {s}"); }
use std::ops::Deref;
struct Job;
impl Job { fn save(&self) {
    say("LATE") } }
struct Page<T, V> { job: Job, t: T, v: V }
impl<T, V> Page<T, V> { fn save(&self) { say("near") } }
impl<T, V> Deref
    for Page<
        T,
        V,
    >
{ type Target = Job; fn deref(&self) -> &Job { &self.job } }
fn go(x: Page<u8, u8>) { (*x).save() }
fn run(_: In) { go(Page { job: Job, t: 1, v: 1 }) }
"##,
            )],
        ),
    ]);
}
