// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A Rust function that sends a message gives work to the task that waits for it.
//!
//! In each program, `w::f` sends and a task calls `late()`; `early()` runs before a wait.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use iii_fx_scan::{Scan, scan};

static SCANS: AtomicUsize = AtomicUsize::new(0);

fn scan_of(files: &[(&str, &str)]) -> Scan {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("iii-fx-scan-tasks")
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

const USES: &str = "use std::sync::Arc;\n\
    use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};\n\
    struct Job { id: String }\n\
    struct Other;\n";
const ENDS: &str = "fn late() {}\nfn early() {}\n";

/// The functions that give work to a task with the text `marked`: `w::f`, `w::g`.
fn senders_to(code: &str, marked: &str) -> Vec<String> {
    senders_in(&format!("{USES}{code}\n{ENDS}"), marked)
}

fn senders_in(text: &str, marked: &str) -> Vec<String> {
    let found = scan_of(&[("src/main.rs", text)]);
    let line = 1 + text
        .lines()
        .position(|line| line.contains(marked))
        .expect("the mark");
    let holds = |lines: &[(String, usize, usize)]| {
        (lines.iter()).any(|&(_, first, last)| (first..=last).contains(&line))
    };
    let tasks = found.tasks.iter().filter(|task| holds(&task.lines));
    let mut out: Vec<String> = tasks.flat_map(|task| task.functions.clone()).collect();
    out.sort();
    out.dedup();
    out
}

fn check(cases: &[(&str, &str)], want: &[&str]) {
    let mut wrong = Vec::new();
    for (name, code) in cases {
        let found = senders_to(code, "late()");
        if found != want {
            wrong.push(format!("{name}: {found:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `w::f` is `send`, with the end `tx`.
fn with_channel(make: &str, end: &str, send: &str, task: &str) -> String {
    format!(
        "async fn send(tx: {end}, job: Job) {{ {send} }}\n\
         #[tokio::main]\nasync fn main() {{\n{make}\n\
         let iii = register_worker(\"x\", InitOptions::default());\n\
         iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| send(tx.clone(), job)));\n\
         std::future::pending::<()>().await;\n}}\n{task}"
    )
}

#[test]
fn a_task_that_waits_does_the_work() {
    let queue = |task: &str| {
        with_channel(
            "let (tx, rx) = mpsc::channel(8);\ntokio::spawn(keep(rx));",
            "mpsc::Sender<Job>",
            "tx.send(job).await.ok();",
            task,
        )
    };
    let main = |make: &str| {
        with_channel(
            make,
            "mpsc::Sender<Job>",
            "tx.send(job).await.ok();",
            "async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }",
        )
    };
    let kind = |make: &str, end: &str, send: &str| with_channel(make, end, send, "");
    let cases = [
        (
            "a loop",
            queue(
                "async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }",
            ),
        ),
        (
            "`select!`",
            queue(
                "async fn keep(mut rx: mpsc::Receiver<Job>) { loop { tokio::select! { Some(job) = rx.recv() => {\nlate()\n} } } }",
            ),
        ),
        (
            "a task for each message",
            queue(
                "async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await { tokio::spawn(one(job)); } }\n\
                   async fn one(job: Job) {\nlate()\n}",
            ),
        ),
        (
            "a stream",
            queue(
                "async fn keep(rx: mpsc::Receiver<Job>) { let mut all = ReceiverStream::new(rx); while let Some(job) = all.next().await {\nlate()\n} }",
            ),
        ),
        (
            "a helper that waits",
            queue(
                "async fn next(rx: &mut mpsc::Receiver<Job>) -> Option<Job> { rx.recv().await }\n\
                   async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = next(&mut rx).await {\nlate()\n} }",
            ),
        ),
        (
            "a field that waits",
            queue(
                "struct Keeper { jobs: mpsc::Receiver<Job> }\n\
                   impl Keeper { async fn run(mut self) { while let Some(job) = self.jobs.recv().await {\nlate()\n} } }\n\
                   async fn keep(jobs: mpsc::Receiver<Job>) { Keeper { jobs }.run().await }",
            ),
        ),
        (
            "messages of a type that the scan does not know",
            queue(
                "async fn keep<T: Work>(mut rx: mpsc::Receiver<T>) { while let Some(job) = rx.recv().await {\nlate()\n} }",
            ),
        ),
        (
            "a variable with the work",
            main("let (tx, rx) = mpsc::channel(8);\nlet work = keep(rx);\ntokio::spawn(work);"),
        ),
        (
            "a block",
            main(
                "let (tx, mut rx) = mpsc::channel(8);\ntokio::spawn(async move { while let Some(job) = rx.recv().await {\nlate()\n} });",
            ),
        ),
        (
            "a block in a variable",
            main(
                "let (tx, mut rx) = mpsc::channel(8);\nlet work = async move { while let Some(job) = rx.recv().await {\nlate()\n} };\ntokio::spawn(work);",
            ),
        ),
        (
            "a helper that starts it",
            format!(
                "fn start(work: impl Future<Output = ()>) {{ tokio::spawn(work); }}\n{}",
                main(
                    "let (tx, mut rx) = mpsc::channel(8);\nstart(async move { while let Some(job) = rx.recv().await {\nlate()\n} });"
                )
            ),
        ),
        (
            "a helper that starts it and calls itself",
            format!(
                "fn start(work: impl Future<Output = ()>) {{ tokio::spawn(work); if again() {{ start(boxed(work)) }} }}\n{}",
                main(
                    "let (tx, mut rx) = mpsc::channel(8);\nstart(async move { while let Some(job) = rx.recv().await {\nlate()\n} });"
                )
            ),
        ),
        (
            "a task before the function in the file",
            format!(
                "async fn first(mut rx: mpsc::Receiver<Job>) {{ while let Some(job) = rx.recv().await {{\nlate()\n}} }}\n{}",
                kind(
                    "let (tx, rx) = mpsc::channel(8);\ntokio::spawn(first(rx));",
                    "mpsc::Sender<Job>",
                    "tx.send(job).await.ok();",
                )
            ),
        ),
        (
            "a set of tasks",
            main(
                "let (tx, rx) = mpsc::channel(8);\nlet mut set = JoinSet::new();\nset.spawn(keep(rx));",
            ),
        ),
        (
            "a thread",
            kind(
                "let (tx, rx) = std::sync::mpsc::channel();\nstd::thread::spawn(move || { for job in rx {\nlate()\n} });",
                "std::sync::mpsc::Sender<Job>",
                "tx.send(job).ok();",
            ),
        ),
        (
            "a thread with `iter`",
            kind(
                "let (tx, rx) = std::sync::mpsc::channel();\nstd::thread::spawn(move || { for job in rx.iter() {\nlate()\n} });",
                "std::sync::mpsc::SyncSender<Job>",
                "tx.try_send(job).ok();",
            ),
        ),
        (
            "a thread, and a channel of another crate",
            kind(
                "let (tx, rx) = crossbeam_channel::unbounded();\nstd::thread::spawn(move || { for job in rx {\nlate()\n} });",
                "crossbeam_channel::Sender<Job>",
                "tx.send(job).ok();",
            ),
        ),
        (
            "a thread, and an end with a type",
            kind(
                "let (tx, ends) = open();\nlet rx: std::sync::mpsc::Receiver<Job> = ends.one();\n\
                 std::thread::spawn(move || { for job in rx {\nlate()\n} });",
                "std::sync::mpsc::Sender<Job>",
                "tx.send(job).ok();",
            ),
        ),
        (
            "`broadcast`",
            kind(
                "let (tx, mut rx) = broadcast::channel(8);\ntokio::spawn(async move { while let Ok(job) = rx.recv().await {\nlate()\n} });",
                "broadcast::Sender<Job>",
                "tx.send(job).ok();",
            ),
        ),
        (
            "`watch`",
            kind(
                "let (tx, mut rx) = watch::channel(1);\ntokio::spawn(async move { while rx.changed().await.is_ok() {\nlate()\n} });",
                "Arc<watch::Sender<u64>>",
                "tx.send_modify(|n| *n += 1);",
            ),
        ),
        (
            "`wait_for` of `watch`",
            kind(
                "let (tx, mut rx) = watch::channel(false);\ntokio::spawn(async move { rx.wait_for(|on| *on).await.ok();\nlate()\n});",
                "Arc<watch::Sender<bool>>",
                "tx.send_replace(true);",
            ),
        ),
        (
            "`Notify`",
            kind(
                "let tx = Arc::new(Notify::new());\nlet wake = tx.clone();\ntokio::spawn(async move { loop { wake.notified().await;\nlate()\n} });",
                "Arc<Notify>",
                "tx.notify_one();",
            ),
        ),
        (
            "`oneshot`",
            kind(
                "let (tx, rx) = oneshot::channel();\ntokio::spawn(async move { rx.await.ok();\nlate()\n});",
                "oneshot::Sender<Job>",
                "tx.send(job).ok();",
            ),
        ),
        (
            "a channel of another crate",
            kind(
                "let (tx, rx) = flume::unbounded();\ntokio::spawn(async move { while let Ok(job) = rx.recv_async().await {\nlate()\n} });",
                "flume::Sender<Job>",
                "tx.send_async(job).await.ok();",
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &["w::f"]);
}

/// The scan knows the end by more than one form of the code, or not at all.
#[test]
fn what_sends() {
    const TASK: &str = "async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }";
    let main = |before: &str, handler: &str| {
        format!(
            "{before}\n#[tokio::main]\nasync fn main() {{\n\
             let (tx, rx) = mpsc::channel(8);\ntokio::spawn(keep(rx));\n\
             let iii = register_worker(\"x\", InitOptions::default());\n\
             iii.register_function(\"w::f\", RegisterFunction::new_async({handler}));\n}}\n{TASK}"
        )
    };
    let cases = [
        (
            "a variable",
            main(
                "",
                "move |job: Job| { let tx = tx.clone(); async move { tx.send(job).await.ok(); } }",
            ),
        ),
        (
            "a field",
            main(
                "struct Bus { tx: mpsc::Sender<Job> }\nimpl Bus { async fn push(&self, job: Job) { self.tx.send(job).await.ok(); } }\n\
                 async fn f(bus: Arc<Bus>, job: Job) { bus.push(job).await }",
                "move |job: Job| f(Arc::new(Bus { tx: tx.clone() }), job)",
            ),
        ),
        (
            "a type that the scan does not know",
            main(
                "async fn f<S: Sink>(to: S, job: Job) { to.send(job).await }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "a permit",
            main(
                "async fn f(tx: mpsc::Sender<Job>, job: Job) { tx.reserve().await.unwrap().send(job); }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "in a macro",
            main(
                "async fn f(tx: mpsc::Sender<Job>, job: Job) { tokio::select! { _ = tx.send(job) => {} } }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "by the path of the method",
            main(
                "async fn f(tx: mpsc::Sender<Job>, job: Job) { mpsc::Sender::try_send(&tx, job).ok(); }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "by the path of a trait",
            main(
                "async fn f<S: Sink<Job>>(mut tx: S, job: Job) { <S as Sink<Job>>::start_send(Pin::new(&mut tx), job).ok(); }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "until a time",
            main(
                "fn f<S: Way>(tx: S, job: Job) { tx.send_deadline(job, soon()).ok(); }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "`try_broadcast`",
            main(
                "fn f<S: Way>(tx: S, job: Job) { tx.try_broadcast(job).ok(); }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
        (
            "in a task of the function",
            main(
                "async fn f(tx: mpsc::Sender<Job>, job: Job) { tokio::spawn(async move { tx.send(job).await.ok(); }); }",
                "move |job: Job| f(tx.clone(), job)",
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &["w::f"]);
}

/// The end comes from code with the word `signal` in it. It is no signal of the system.
#[test]
fn what_sends_through_a_call_with_a_signal() {
    let of = |make: &str, send: &str| {
        format!(
            "fn start(stop: Arc<Notify>) -> mpsc::Sender<Job> {{\n\
             let (tx, mut rx) = mpsc::channel::<Job>(8);\n\
             tokio::spawn(async move {{ while let Some(job) = rx.recv().await {{\nlate()\n}} }});\ntx\n}}\n\
             #[tokio::main]\nasync fn main() {{\n\
             let signal = Arc::new(Notify::new());\n{make}\n\
             let iii = register_worker(\"x\", InitOptions::default());\n\
             iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| {send}));\n}}"
        )
    };
    const TRY: &str = "tx.try_send(job)";
    const SELECT: &str =
        "{ let tx = tx.clone(); async move { tokio::select! { _ = tx.send(job) => {} } } }";
    let own = of("let tx = signal(stop);", TRY).replace("fn start(", "fn signal(");
    let cases = [
        ("an argument", of("let tx = start(signal.clone());", TRY)),
        ("in a macro", of("let tx = start(signal.clone());", SELECT)),
        ("a field", of("let tx = start(config.signal);", TRY)),
        (
            "the value of `signal`",
            of("let tx = start(signal(SignalKind::hangup())?);", TRY),
        ),
        ("an own function", own.clone()),
        ("an own function in a macro", own.replace(TRY, SELECT)),
        (
            "another crate",
            of("let tx = other::signal::start(8);", TRY),
        ),
        (
            "another function with the name",
            of("let tx = signal(8);", TRY),
        ),
        (
            "a part",
            of(
                "let (tx, _n) = (start(stop), signal(SignalKind::hangup()));",
                TRY,
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &["w::f"]);
}

/// A task that waits on something with the word `signal` in its code, which is no signal of the
/// system, or not surely.
#[test]
fn what_waits_on_another_signal() {
    const LOOP: &str =
        "tokio::spawn(async move { while let Some(job) = rx.recv().await {\nlate()\n} });";
    let queue = |make: &str, more: &str| {
        let make = make.replace("LOOP", LOOP);
        with_channel(&make, "mpsc::Sender<Job>", "tx.send(job).await.ok();", more)
    };
    let select = |arms: &str| {
        let make = format!(
            "let (tx, mut rx) = open();\nlet mut term = signal(SignalKind::hangup())?;\n\
             tokio::spawn(async move {{ tokio::select! {{ {arms} }} }});"
        );
        queue(&make, "use tokio::signal::unix::{SignalKind, signal};")
    };
    let cases = [
        (
            "an own module",
            queue(
                "let (tx, mut rx) = signal::channel();\nLOOP",
                "mod signal { pub fn channel() -> (Sender, Receiver) { make() } }",
            ),
        ),
        (
            "an own module `tokio`",
            queue(
                "let tx = open();\nlet mut rx = tokio::signal::unix::signal(8);\nLOOP",
                "mod tokio { pub mod signal { pub mod unix; } }",
            ),
        ),
        (
            "another crate with the name `tokio`",
            queue(
                "let tx = open();\nlet mut rx = tokio::signal::unix::signal(8);\nLOOP",
                "use kit::tokio;",
            ),
        ),
        (
            "a sender of a module `signal`",
            with_channel(
                "let (tx, mut rx) = kit::open();\ntokio::spawn(async move { while let Some(job) = rx.recv().await {\nlate()\n} });",
                "signal::Sender<Job>",
                "tx.send(job).ok();",
                "use kit::signal;",
            ),
        ),
        (
            "a type `Signal` of another crate",
            queue(
                "let (tx, rx) = kit::open();\ntokio::spawn(keep(rx));",
                "use kit::Signal;\nasync fn keep(mut rx: Signal<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }",
            ),
        ),
        (
            "a method after the call",
            queue(
                "let (tx, jobs) = open();\nlet mut rx = signal(SignalKind::hangup())?.or_jobs(jobs);\nLOOP",
                "use tokio::signal::unix::{SignalKind, signal};",
            ),
        ),
        (
            "a parameter",
            queue(
                "let tx = open();\nstart(make);",
                &format!(
                    "use tokio::signal::unix::signal;\nfn start(signal: impl Fn(u8) -> mpsc::Receiver<Job>) {{ let mut rx = signal(8); {LOOP} }}"
                ),
            ),
        ),
        (
            "a function of another crate",
            queue(
                "let tx = open();\nlet mut rx = signal(8);\nLOOP",
                "use kit::signal;",
            ),
        ),
        (
            "a function that a `*` can give",
            queue(
                "let tx = open();\nlet mut rx = signal(8);\nLOOP",
                "use kit::*;",
            ),
        ),
        (
            "a function of a build",
            queue(
                "let tx = open();\nlet mut rx = signal(8);\nLOOP",
                "#[cfg(unix)]\nuse tokio::signal::unix::signal;\n#[cfg(windows)]\nuse kit::signal;",
            ),
        ),
        (
            "a function in the function",
            queue(
                "fn signal(size: u8) -> mpsc::Receiver<Job> { jobs(size) }\nlet tx = open();\nlet mut rx = signal(8);\nLOOP",
                "use tokio::signal::unix::signal;",
            ),
        ),
        (
            "a value of a type of the module",
            queue(
                "let tx = open();\nlet mut rx = signal::Hub::default();\nLOOP",
                "use kit::signal;",
            ),
        ),
        (
            "`let` in a macro",
            select("_ = tick() => { let mut term = open(); term.recv().await;\nlate()\n}"),
        ),
        (
            "a pattern in a macro",
            select("Some(mut term) = next() => { term.recv().await;\nlate()\n}"),
        ),
        (
            "a field in a macro",
            select("_ = jobs.term.recv() => {\nlate()\n}"),
        ),
        (
            "a method after the variable in a macro",
            select("_ = term.jobs().recv() => {\nlate()\n}"),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &["w::f"]);
}

/// The forms of a signal of the system: the task that waits for it does no work of a function.
#[test]
fn a_signal_of_the_system() {
    let of = |uses: &str, body: &str| {
        with_channel(
            "let tx = open();\ntokio::spawn(stop());",
            "mpsc::Sender<Job>",
            "tx.send(job).await.ok();",
            &format!("{uses}\nasync fn stop() -> std::io::Result<()> {{ {body}\nlate()\n}}"),
        )
    };
    const USE: &str = "use tokio::signal::unix::{SignalKind, signal};";
    let cases = [
        (
            "with a `use`",
            of(
                USE,
                "let mut term = signal(SignalKind::terminate())?; term.recv().await;",
            ),
        ),
        (
            "with a `use` in a block",
            of(
                "",
                &format!(
                    "#[cfg(unix)] {{ {USE} let mut term = signal(SignalKind::terminate())?; tokio::select! {{ r = tokio::signal::ctrl_c() => r, _ = term.recv() => Ok(()) }} }}"
                ),
            ),
        ),
        (
            "with the `use` of a module",
            of(
                "use tokio::signal::{self, unix};",
                "let mut term = unix::signal(unix::SignalKind::hangup()).expect(\"it\"); let mut int = signal::unix::signal(unix::SignalKind::interrupt()).map_err(told)?; term.recv().await; int.recv().await;",
            ),
        ),
        (
            "with a path",
            of(
                "",
                "let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).unwrap(); tokio::select! { Some(()) = term.recv() => {} }",
            ),
        ),
        (
            "of Windows",
            of(
                "",
                "let mut end = tokio::signal::windows::ctrl_close()?; end.recv().await;",
            ),
        ),
        (
            "in a pattern",
            of(
                USE,
                "let Ok(mut term) = signal(SignalKind::terminate()) else { return Ok(()) }; term.recv().await;",
            ),
        ),
        (
            "with a type",
            of(
                "use tokio::signal::unix::Signal;",
                "next(open()).await } async fn next(mut term: Signal) { term.recv().await;",
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &[]);
}

/// The code around the channel has the name of another kind, or of another type of message.
#[test]
fn what_a_name_does_not_say() {
    const TASK: &str = "async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }";
    const MAKE: &str = "pub fn channel() -> (super::mpsc::Sender<super::Job>, super::mpsc::Receiver<super::Job>) { make() }";
    let of = |make: &str, end: &str, more: &str| {
        let make = format!("{make}\ntokio::spawn(keep(rx));");
        with_channel(
            &make,
            end,
            "tx.send(job).await.ok();",
            &format!("{more}\n{TASK}"),
        )
    };
    let block = |make: &str, more: &str| {
        let make = format!(
            "{make}\ntokio::spawn(async move {{ while let Some(job) = rx.recv().await {{\nlate()\n}} }});"
        );
        with_channel(&make, "mpsc::Sender<Job>", "tx.send(job).await.ok();", more)
    };
    let cases = [
        (
            "an own module `bell`",
            block(
                "let (tx, mut rx) = bell::watch::channel();",
                &format!("mod bell {{ pub mod watch {{ {MAKE} }} }}"),
            ),
        ),
        (
            "a function of another crate, with another type",
            block("let (tx, mut rx) = kit::job_channel::<Other>(8);", ""),
        ),
        (
            "a module of another crate",
            of(
                "let (tx, rx) = kit::open();",
                "kit::broadcast::Sender<Job>",
                "",
            ),
        ),
        (
            "a type of another crate, with two types",
            of("let (tx, rx) = kit::open();", "kit::Sender<Other, Job>", ""),
        ),
        (
            "a type `Notify` of another crate",
            of("let (tx, rx) = kit::open();", "kit::Notify<Job>", ""),
        ),
        (
            "an own trait over the one of another crate",
            of(
                "let (tx, rx) = open();",
                "Box<dyn Bus>",
                "trait Bus: futures::Sink<Job> + Unpin {}",
            ),
        ),
        (
            "an own type with the trait of another crate",
            of(
                "let (tx, rx) = open();",
                "Bus",
                "struct Bus;\nimpl futures::Sink<Job> for Bus { fn start_send(self: Pin<&mut Self>, job: Job) -> Result<(), Gone> { done() } }",
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &["w::f"]);
    let own = |module: &str| {
        let code = block(
            &format!("let (tx, mut rx) = {module}::channel();"),
            &format!("mod {module} {{ {MAKE} }}"),
        );
        let uses = USES
            .replace(&format!("{module}, "), "")
            .replace(&format!(", {module}"), "");
        assert_ne!(uses, USES);
        senders_in(&format!("{uses}{code}\n{ENDS}"), "late()")
    };
    assert_eq!(own("watch"), ["w::f"]);
    assert_eq!(own("broadcast"), ["w::f"]);
}

#[test]
fn what_is_no_work_of_the_function() {
    let other = |end: &str, send: &str, task: &str| {
        with_channel(
            "let (tx, rx) = make();\ntokio::spawn(keep(rx));",
            end,
            send,
            task,
        )
    };
    const QUEUE: &str = "async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }";
    let cases = [
        (
            "a request",
            other("reqwest::RequestBuilder", "tx.send().await.ok();", QUEUE),
        ),
        (
            "a request in a macro",
            other(
                "reqwest::RequestBuilder",
                "tokio::select! { _ = tx.send() => {} }",
                QUEUE,
            ),
        ),
        (
            "an own method",
            other(
                "Bus",
                "tx.send(job).await;",
                &format!(
                    "struct Bus;\nimpl Bus {{ async fn send(&self, job: Job) {{ early() }} }}\n{QUEUE}"
                ),
            ),
        ),
        (
            "an own method by its path",
            other(
                "Bus",
                "Bus::send(&tx, job).await;",
                &format!(
                    "struct Bus;\nimpl Bus {{ async fn send(&self, job: Job) {{ early() }} }}\n{QUEUE}"
                ),
            ),
        ),
        (
            "a function `send` of a module",
            other("Mail", "mailer::send(&tx, job).await;", QUEUE),
        ),
        (
            "another type of message",
            other(
                "mpsc::Sender<Job>",
                "tx.send(job).await.ok();",
                "async fn keep(mut rx: mpsc::Receiver<Other>) { while let Some(job) = rx.recv().await {\nlate()\n} }",
            ),
        ),
        (
            "another kind",
            other("watch::Sender<Job>", "tx.send(job).ok();", QUEUE),
        ),
        (
            "`Notify`, and a task with a queue",
            other("Arc<Notify>", "tx.notify_waiters();", QUEUE),
        ),
        (
            "a task that does not wait",
            other(
                "mpsc::Sender<Job>",
                "tx.send(job).await.ok();",
                "async fn keep(rx: Interval) { loop { rx.tick().await;\nlate()\n} }",
            ),
        ),
        (
            "a function that sends nothing",
            other("mpsc::Sender<Job>", "tx.capacity();", QUEUE),
        ),
        (
            "a task of the function",
            other(
                "mpsc::Sender<Job>",
                "let (tx, rx) = mpsc::channel(8); tokio::spawn(one(rx)); tx.send(job).await.ok();",
                "async fn keep(rx: Interval) {}\n\
                 async fn one(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }",
            ),
        ),
        (
            "a signal of the system",
            other(
                "mpsc::Sender<Job>",
                "tx.send(job).await.ok();",
                "use tokio::signal::unix::{SignalKind, signal};\nasync fn keep(rx: Interval) { let mut stop = signal(SignalKind::terminate()).unwrap(); stop.recv().await;\nlate()\n}",
            ),
        ),
        (
            "a signal of the system in `select!`",
            other(
                "mpsc::Sender<Job>",
                "tx.send(job).await.ok();",
                "async fn keep(rx: Interval) { let mut stop = tokio::signal::unix::signal(SignalKind::terminate())?; tokio::select! { _ = tokio::signal::ctrl_c() => {} _ = stop.recv() => {} }\nlate()\n}",
            ),
        ),
        (
            "a task in the tests",
            other(
                "mpsc::Sender<Job>",
                "tx.send(job).await.ok();",
                "async fn keep(rx: Interval) {}\n#[cfg(test)]\nmod tests { fn t(mut rx: mpsc::Receiver<Job>) { tokio::spawn(async move { rx.recv().await;\nlate()\n}); } }",
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &[]);
}

const LOOP: &str = "while let Some(job) = rx.recv().await {\nlate()\n}";

/// `w::f` sends to `rx` of `main`, which ends with `end`.
fn start(end: &str, more: &str) -> String {
    format!(
        "async fn send(tx: mpsc::Sender<Job>, job: Job) {{ tx.send(job).await.ok(); }}\n{more}\n\
         #[tokio::main]\nasync fn main() {{\n\
         let (tx, mut rx) = mpsc::channel(8);\nlet iii = register_worker(\"x\", InitOptions::default());\n\
         iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| send(tx.clone(), job)));\n\
         early();\n{end}\n}}"
    )
}

/// The start is a task too, from its first statement that waits.
#[test]
fn the_start_waits() {
    let main = start;
    let cases = [
        ("a loop", main(LOOP, "")),
        ("after it", main("rx.recv().await;\nlate()", "")),
        (
            "a loop with no name of a method",
            main("for job in rx {\nlate()\n}", ""),
        ),
        (
            "a stream",
            main(
                "ReceiverStream::new(rx).for_each(one).await;",
                "async fn one(job: Job) {\nlate()\n}",
            ),
        ),
        (
            "a loop after another wait",
            main(
                &format!(
                    "let (done, ready) = oneshot::channel::<Other>();\nready.await.ok();\n{LOOP}"
                ),
                "",
            ),
        ),
        (
            "a statement that waits, with a helper that waits",
            main(
                "let all = (rx.recv().await, next(&mut rx).await,\nlate());",
                "async fn next(rx: &mut mpsc::Receiver<Job>) -> Option<Job> { rx.recv().await }",
            ),
        ),
        (
            "a loop with a helper",
            main(
                "loop {\nlate();\nrun(&mut rx).await;\n}",
                "async fn run(rx: &mut mpsc::Receiver<Job>) { rx.recv().await; }",
            ),
        ),
    ];
    let cases: Vec<(&str, &str)> = cases.iter().map(|(name, code)| (*name, &**code)).collect();
    check(&cases, &["w::f"]);
    for (name, code) in cases {
        assert_eq!(senders_to(code, "early()"), [""; 0], "{name}");
    }

    let stop = "async fn stopped() { use tokio::signal::unix::{SignalKind, signal}; let mut stop = signal(SignalKind::terminate()).unwrap(); stop.recv().await; }";
    let of_a_task = main(
        "tokio::spawn(async move { rx.recv().await; });\nlate();",
        "",
    );
    let of_a_signal = main("stopped().await;\nlate();", stop);
    check(
        &[
            ("a task that waits", &of_a_task),
            ("a signal of the system", &of_a_signal),
        ],
        &[],
    );
}

/// The lines before the wait of the helper, and the ones that `main` gives it, are in the statement.
/// So each function that sends has the task, and it is in doubt.
#[test]
fn the_start_waits_in_a_function() {
    const NEXT: &str =
        "async fn next(rx: &mut mpsc::Receiver<Job>) -> Option<Job> { rx.recv().await }";
    let run = format!("async fn run(mut rx: mpsc::Receiver<Job>) {{\nearly();\n{LOOP}\n}}");
    let given = "async fn run(mut rx: mpsc::Receiver<Job>, each: impl Fn(Job)) {\n\
        while let Some(job) = rx.recv().await { each(job) }\n}";
    // The marked statement waits.
    let cases = [
        ("a helper", start("run(rx).await; // it", &run)),
        (
            "a name",
            start(
                "run(rx, on_job).await; // it",
                &format!("{given}\nfn on_job(job: Job) {{\nlate()\n}}"),
            ),
        ),
        (
            "a closure",
            start("run(rx, |job| { // it\nlate()\n}).await;", given),
        ),
        (
            "after a helper",
            start("next(&mut rx).await; // it\nlate()", NEXT),
        ),
        (
            "a value",
            start("let job = next(&mut rx).await; // it\nlate()", NEXT),
        ),
        (
            "an `if let`",
            start(
                "if let Some(job) = next(&mut rx).await { // it\nlate()\n}",
                NEXT,
            ),
        ),
        (
            "a block",
            start("if fast() { // it\nnext(&mut rx).await;\nlate()\n}", NEXT),
        ),
        (
            "a struct with the end",
            start(
                "let keeper = Keeper { rx };\nkeeper.run().await; // it",
                "struct Keeper { rx: mpsc::Receiver<Job> }\n\
                 impl Keeper { async fn run(mut self) { for job in self.rx {\nlate()\n} } }",
            ),
        ),
        (
            "a later statement",
            start(
                "let (done, ready) = oneshot::channel::<Other>();\nready.await.ok();\nrun(rx).await; // it",
                &run,
            ),
        ),
        (
            "a function with the same helper",
            start("run(rx).await; // it", &run).replace(
                "tx.send(job).await.ok();",
                "tx.send(job).await.ok(); run(other()).await;",
            ),
        ),
    ];
    for (name, code) in cases {
        let text = format!("{USES}{code}\n{ENDS}");
        let line = 1 + text
            .lines()
            .position(|line| line.contains("// it"))
            .expect("it");
        let found = scan_of(&[("src/main.rs", &text)]).tasks;
        let found: Vec<_> = found
            .iter()
            .map(|t| (t.line, t.in_doubt, &t.functions[..]))
            .collect();
        assert_eq!(found, [(line, true, &["w::f".to_string()][..])], "{name}");
        assert_eq!(senders_in(&text, "late()"), ["w::f"], "{name}");
    }
}

/// `main` calls one function that waits in two ways. The scan visits the functions in another order
/// in each scan, and finds the same tasks.
#[test]
fn the_order_of_the_functions_changes_no_task() {
    let run = format!("async fn run(mut rx: mpsc::Receiver<Job>) {{\nearly();\n{LOOP}\n}}\n");
    let careful = "async fn careful(rx: mpsc::Receiver<Job>) {\nrun(rx).await;\n}\n";
    let serve = "async fn serve(rx: mpsc::Receiver<Job>, fast: bool) {\n\
        if fast { run(rx).await } else { careful(rx).await }\n}\n";
    for functions in [
        [&run, careful, serve],
        [serve, careful, &run],
        [careful, &run, serve],
    ] {
        let code = start("serve(rx, true).await;", &functions.concat());
        let text = format!("{USES}{code}\n{ENDS}");
        let first = scan_of(&[("src/main.rs", &text)]).tasks;
        assert_eq!(first.len(), 1, "{text}");
        for _ in 0..24 {
            assert_eq!(scan_of(&[("src/main.rs", &text)]).tasks, first, "{text}");
        }
    }
}

/// Each function that sends, and only those.
#[test]
fn a_task_has_the_functions_that_send() {
    let code = "async fn send(tx: mpsc::Sender<Job>, job: Job) { tx.send(job).await.ok(); }\n\
        async fn read() {}\n\
        async fn keep(mut rx: mpsc::Receiver<Job>) { while let Some(job) = rx.recv().await {\nlate()\n} }\n\
        #[tokio::main]\nasync fn main() {\n\
        let (tx, rx) = mpsc::channel(8);\n\
        tokio::spawn(keep(rx)); // the task\n\
        let to = tx.clone();\n\
        let iii = register_worker(\"x\", InitOptions::default());\n\
        iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| send(tx.clone(), job)));\n\
        iii.register_function(\"w::g\", RegisterFunction::new_async(move |job: Job| send(to.clone(), job)));\n\
        iii.register_function(\"w::h\", RegisterFunction::new_async(|_: Job| read()));\n}";
    let text = format!("{USES}{code}\n{ENDS}");
    let found = scan_of(&[("src/main.rs", &text)]);
    let line = |mark: &str| {
        1 + text
            .lines()
            .position(|line| line.contains(mark))
            .expect("it")
    };
    let [task] = &found.tasks[..] else {
        panic!("{:?}", found.tasks);
    };
    assert_eq!(
        (task.file.as_str(), task.line),
        ("src/main.rs", line("// the task"))
    );
    assert_eq!(task.functions, ["w::f", "w::g"]);
    let keep = line("async fn keep");
    assert!(
        task.lines
            .contains(&("src/main.rs".to_string(), keep, keep + 2))
    );
}

/// The lines of a task of another file are never the ones of the function.
#[test]
fn a_task_of_another_file() {
    let main = format!(
        "{USES}async fn send(tx: mpsc::Sender<Job>, job: Job) {{\n{}tx.send(job).await.ok();\n}}\n\
         mod keep;\n#[tokio::main]\nasync fn main() {{\n\
         let (tx, rx) = mpsc::channel(8);\ntokio::spawn(keep::keep(rx));\n\
         let iii = register_worker(\"x\", InitOptions::default());\n\
         iii.register_function(\"w::f\", RegisterFunction::new_async(move |job: Job| send(tx.clone(), job)));\n}}\n",
        "early();\n".repeat(60)
    );
    let keep = format!(
        "{USES}pub async fn keep(mut rx: mpsc::Receiver<Job>) {{ while let Some(job) = rx.recv().await {{ late() }} }}\nfn late() {{}}\n"
    );
    let found = scan_of(&[("src/main.rs", &main), ("src/keep.rs", &keep)]);
    let functions: Vec<_> = found.tasks.iter().map(|task| &task.functions).collect();
    assert_eq!(functions, [&["w::f"]]);
}
