use super::program::{Told, answer, code_of, happened, processes_in};
use super::*;

fn case(text: &str) -> Result<Faults, String> {
    let file: Json = serde_json::from_str(text).expect("json");
    Faults::of(file.as_obj().expect("an object"), "c").map_err(|error| error.to_string())
}

fn refused(text: &str) -> String {
    case(text).expect_err(text)
}

/// Each `wait` is between the same steps as in the case.
#[test]
fn the_steps_before_a_case_wait() {
    let faults = case(
        r#"{"before": [{"wait": {"ms": 20}}, {"make_folder": {"path": "/d"}}, {"delete": {"path": "/e"}},
                       {"wait": {"ms": 30}}, {"wait": {"ms": 40}}, {"delete": {"path": "/f"}}]}"#,
    )
    .expect("faults");
    let files = |text: &str| Part::Files(text.into());
    let wait = |ms: u64| Part::Wait(std::time::Duration::from_millis(ms));
    assert_eq!(
        parts_of(&faults.before),
        [
            wait(20),
            files("folder\t2f64\ndelete\t2f65\n"),
            wait(30),
            wait(40),
            files("delete\t2f66\n"),
        ]
    );
    assert!(parts_of(&[]).is_empty());
}

#[test]
fn a_case_says_what_fails_and_what_the_check_does() {
    let faults = case(
        r#"{"fails": [{"op": "rename", "path": "/work/a", "to": "/work/b", "error": "ENOSPC", "after": 2, "times": 1},
                      {"op": "write", "stream": "stderr", "error": "EPIPE"},
                      {"op": "start_thread", "error": "EAGAIN"},
                      {"op": "send", "host": "mq", "port": 5672, "error": "EPIPE", "times": 1}],
            "before": [{"make_folder": {"path": "/work/d"}}, {"write_file": {"path": "/work/f", "content": "é"}}]}"#,
    )
    .expect("faults");
    let line = |text: &str| to_hex(text.as_bytes());
    assert_eq!(
        faults.plan(),
        format!(
            "rename\t28\t2\t1\t{}\t{}\t-\t-\t-\n\
             write\t32\t0\t-\t-\t-\tstderr\t-\t-\nstart_thread\t11\t0\t-\t-\t-\t-\t-\t-\n\
             send\t32\t0\t1\t-\t-\t-\t{}\t5672\n",
            line("/work/a"),
            line("/work/b"),
            line("mq")
        )
    );
    assert_eq!(
        steps_text(&faults.before),
        format!(
            "folder\t{}\nwrite\t{}\tc3a9\n",
            line("/work/d"),
            line("/work/f")
        )
    );
    let ops: Vec<&str> = faults.ops().collect();
    assert_eq!(ops, ["rename", "write", "start_thread", "send"]);
    assert!(case("{}").expect("none").is_empty());
}

/// A call that fails is in the same list, and needs no program in the VM.
#[test]
fn a_call_that_fails_is_an_entry_of_fails() {
    let text = r#"{"fails": [
        {"op": "call", "function": "stock::take", "error": {"restart": {}}, "times": 2},
        {"op": "fsync", "path": "/work/a", "error": "EIO"},
        {"op": "call", "function": "stock::put", "error": {"code": "TIMEOUT", "message": ""}}]}"#;
    let faults = case(text).expect("faults");
    assert_eq!((faults.fails.len(), faults.calls.len()), (1, 2));
    assert!(faults.has_program());
    let mut happened = Happened::default();
    happened.fails.insert(0);
    happened.calls.insert(0);
    assert_eq!(
        faults.missing(&happened),
        [
            "the call of stock::put did not happen, so nothing failed. Look at its `function` and \
             its `after`. A call to the engine of a `peer` needs the `host` and the `port` of the \
             peer"
        ]
    );
    let only = Faults {
        calls: faults.calls,
        ..Faults::default()
    };
    assert!(!only.is_empty() && !only.has_program());
    assert_eq!((only.ops().count(), only.plan()), (0, String::new()));
}

/// A call that waits needs no program in the VM, but for a step on a file.
#[test]
fn a_call_that_waits_is_an_entry_of_during() {
    let text = r#"{"during": [
        {"op": "call", "function": "stock::take", "after": 1,
         "do": [{"call": {"function": "w::g", "wait": false}}, {"wait": {"ms": 5}}]}]}"#;
    let faults = case(text).expect("faults");
    assert_eq!(faults.waits.len(), 1);
    assert!(faults.has_relay() && !faults.has_program() && !faults.is_empty());
    assert_eq!(faults.called().collect::<Vec<_>>(), ["w::g"]);
    let text = serde_json::to_string(&faults).expect("JSON");
    assert_eq!(
        serde_json::from_str::<Faults>(&text).expect(&text),
        faults,
        "{text}"
    );
    assert_eq!(
        faults.not_done(&Happened::default()),
        [
            "the call of stock::take did not happen, so nothing waited. Look at its `function` and its \
             `after`. A call to the engine of a `peer` needs the `host` and the `port` of the peer"
        ]
    );
    let mut happened = Happened::default();
    happened.waits.insert(0);
    assert!(faults.not_done(&happened).is_empty());

    let on_file = r#"{"during": [{"op": "call", "function": "stock::take",
                                  "do": [{"delete": {"path": "/work/a"}}]}]}"#;
    assert!(case(on_file).expect("faults").has_program());
}

#[test]
fn a_key_that_the_check_does_not_read_is_an_error() {
    for (text, why) in [
        (
            r#"{"fails": [{"op": "call", "path": "/a", "error": "EIO"}]}"#,
            "an entry of `fails` has the key `path`",
        ),
        (
            r#"{"during": [{"op": "call", "do": [{"wait": {"ms": 5}}]}]}"#,
            "an entry of `during` must have a function id as its `function`.",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b"}]}"#,
            "an entry of `during` has no `do`",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b", "error": {"restart": {}},
                            "do": [{"wait": {"ms": 5}}]}]}"#,
            "an entry of `during` has the key `error`. The keys of the op `call` are: op, \
             function, host, port, after, do.",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b",
                            "do": [{"call": {"function": "w::g", "wait": "no"}}]}]}"#,
            "the step `call`: `wait` is `true` or `false`.",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b",
                            "do": [{"call": {"function": "w::g", "wait": false}},
                                   {"call": {"function": "w::h"}}]}]}"#,
            "has no other `call` in its `do`",
        ),
        (r#"{"fails": {}}"#, "`fails` must be a list"),
        (r#"{"fails": ["rename"]}"#, "must be an object"),
        (
            r#"{"fails": [{"op": "rename", "path": "/a", "error": "EIO", "time": 1}]}"#,
            "no key `time`",
        ),
        (
            r#"{"fails": [{"path": "/a", "error": "EIO"}]}"#,
            "has no `op`",
        ),
        (
            r#"{"fails": [{"op": "chown", "path": "/a", "error": "EIO"}]}"#,
            "no `op` `chown`",
        ),
        (
            r#"{"fails": [{"op": "rename", "path": "/a"}]}"#,
            "has no `error`",
        ),
        // Only what Linux gives there.
        (
            r#"{"fails": [{"op": "read", "path": "/a", "error": "ENOSPC"}]}"#,
            "does not fail with `ENOSPC`",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/a", "error": "EPIPE"}]}"#,
            "does not fail with `EPIPE`",
        ),
        (
            r#"{"fails": [{"op": "write", "error": "EIO"}]}"#,
            "needs a `path`",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "a", "error": "EIO"}]}"#,
            "absolute path",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/a/../b", "error": "EIO"}]}"#,
            "absolute path",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/run/.iii-fx/cov", "error": "EIO"}]}"#,
            "file of the check",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/a", "to": "/b", "error": "EIO"}]}"#,
            "only a `rename`",
        ),
        (
            r#"{"fails": [{"op": "fsync", "stream": "stdout", "error": "EIO"}]}"#,
            "only for a `write`",
        ),
        (
            r#"{"fails": [{"op": "write", "stream": "3", "error": "EIO"}]}"#,
            "`stdout` or `stderr`",
        ),
        (
            r#"{"fails": [{"op": "start_thread", "path": "/a", "error": "EAGAIN"}]}"#,
            "has no `path`",
        ),
        (
            r#"{"fails": [{"op": "send", "host": "mq", "error": "EPIPE"}]}"#,
            "needs a `host` and a `port`",
        ),
        (
            r#"{"fails": [{"op": "send", "host": "mq", "port": 70000, "error": "EPIPE"}]}"#,
            "from 1 to 65535",
        ),
        (
            r#"{"fails": [{"op": "send", "host": "a b", "port": 1, "error": "EPIPE"}]}"#,
            "a name or an address",
        ),
        (
            r#"{"fails": [{"op": "send", "host": "mq", "port": 1, "path": "/a", "error": "EPIPE"}]}"#,
            "has no `path`",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/a", "host": "mq", "error": "EIO"}]}"#,
            "has no `host`",
        ),
        (
            r#"{"fails": [{"op": "send", "host": "mq", "port": 1, "stream": "stdout", "error": "EPIPE"}]}"#,
            "only for a `write`",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/a", "error": "EIO", "times": 0}]}"#,
            "at least 1",
        ),
        (
            r#"{"fails": [{"op": "write", "path": "/a", "error": "EIO", "after": -1}]}"#,
            "whole number",
        ),
        (
            r#"{"during": [{"op": "read", "path": "/a", "do": [{"wait": {"ms": 1}}]}]}"#,
            "an entry of `during` has the `op` `read`: only a call can wait (`\"op\": \"call\"`)",
        ),
        (
            r#"{"during": [{"path": "/a", "do": [{"wait": {"ms": 1}}]}]}"#,
            "only a call can wait",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b", "do": [{"wait": {"ms": 60000}}]}]}"#,
            "from 1 to 10000",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b", "do": [{"exec": {"command": "id"}}]}]}"#,
            "one of write_file",
        ),
        (
            r#"{"before": [{"write_file": {"path": "/a"}}]}"#,
            "has no `content`",
        ),
        (
            r#"{"before": [{"write_file": {"path": "/a/*", "content": ""}}]}"#,
            "one file or folder",
        ),
        (
            r#"{"before": [{"write_file": {"path": "/proc/1/mem", "content": ""}}]}"#,
            "one file or folder",
        ),
        (
            r#"{"before": [{"delete": {"path": "/run/.iii-fx"}}]}"#,
            "file of the check",
        ),
        (
            r#"{"before": [{"delete": {"path": "/a"}, "wait": {"ms": 1}}]}"#,
            "one key",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b", "do": [{"call": {"function": "sandbox::run"}}]}]}"#,
            "only functions of this worker",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b", "do": [{"call": {"function": "engine::calls::set", "payload": {"mocks": []}}}]}]}"#,
            "only functions of this worker",
        ),
        (
            r#"{"during": [{"op": "call", "function": "a::b", "do": [{"call": {"function": "configuration::set"}}]}]}"#,
            "only functions of this worker",
        ),
        (
            r#"{"before": [{"call": {"function": "w::g"}}]}"#,
            "`before` has no `call`",
        ),
    ] {
        let error = refused(text);
        assert!(
            error.contains(why) && error.contains("case `c`"),
            "{text}: {error}"
        );
    }
    let long = "x".repeat(PLAN_MAX);
    let long =
        format!(r#"{{"before": [{{"write_file": {{"path": "/a", "content": "{long}"}}}}]}}"#);
    assert!(refused(&long).contains("too long"));
}

#[test]
fn each_error_has_its_number() {
    for (op, errors, _) in OPS {
        for error in errors.split(' ').chain([STREAM_ERROR]) {
            assert!(
                ERRORS.iter().any(|(name, _)| *name == error),
                "{op} {error}"
            );
        }
    }
}

/// The names of the host are the ones of the program.
#[test]
fn the_program_has_each_operation() {
    let source = include_str!("guest.rs");
    for (op, ..) in OPS {
        assert!(source.matches(&format!("(\"{op}\", ")).count() >= 2, "{op}");
    }
}

#[test]
fn what_failed_is_what_the_worker_tried() {
    let faults = case(
        r#"{"fails": [{"op": "rename", "path": "/a", "error": "EIO"}, {"op": "unlink", "path": "/b", "error": "EIO"}]}"#,
    )
    .expect("faults");
    let hex = |text: &str| to_hex(text.as_bytes());
    let told = format!(
        "fault\t0\t3\t2\nfault\t1\t0\t0\nhit\t0\tdelete\t{}\nhit\t0\twrite\t{}\nhit\t0\tnone\t-\nnote\t{}\nok\n",
        hex("/a"),
        hex("/c"),
        hex("a text")
    );
    let told = Told::read(&told).expect("told");
    let done = happened(told, &faults);
    let tried: Vec<(&str, &str)> = done
        .tried
        .iter()
        .map(|change| (change.access.as_str(), change.path.as_str()))
        .collect();
    assert_eq!(tried, [("delete", "/a"), ("write", "/c")]);
    assert_eq!(done.fails, [0].into());
    assert_eq!(done.notes, ["a text"]);
    let missing = faults.missing(&done);
    assert_eq!(missing.len(), 1);
    assert!(
        missing[0].starts_with("the unlink of /b did not happen"),
        "{missing:?}"
    );
    // It happened two times: the next one goes well only when `times` says 2.
    assert_eq!(done.ended, [].into());
    for (times, ended) in [(2, &[0][..]), (3, &[])] {
        let fails =
            format!(r#"{{"fails": [{{"op": "accept", "error": "ENOMEM", "times": {times}}}]}}"#);
        let told = Told::read("fault\t0\t3\t2\nok\n").expect("told");
        let done = happened(told, &case(&fails).expect("faults"));
        assert_eq!(done.ended.into_iter().collect::<Vec<_>>(), ended);
    }
    // A line that the host does not know is not a result.
    assert_eq!(Told::read("fault\tx\t1\t1\nok\n"), None);
    assert_eq!(Told::read("anything\nok\n"), None);
}

#[test]
fn a_process_has_a_number_and_a_start() {
    let line = |pid: u32, name: &str, start: u32| {
        format!("{pid} ({name}) S 1 1 1 0 -1 4 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0")
    };
    let stats = [
        line(1, "init", 3),
        line(40, "a) S 1 (b", 77),
        "cat: x".into(),
    ]
    .join("\n");
    assert_eq!(processes_in(&stats), ["1:3", "40:77"]);
}

#[test]
fn an_answer_of_another_program_is_no_answer() {
    let key = 7;
    let told = |number: u64, body: &str| {
        let code = code_of(key, &["told", "end", &number.to_string(), "", body]);
        format!("{body}code\t{code}\n")
    };
    let good = told(3, "fault\t0\t1\t1\nok\n");
    assert!(answer(key, 3, "end", "", &good).is_some());
    // An answer of before, to another question, with another key, or changed.
    assert_eq!(answer(key, 4, "end", "", &good), None);
    assert_eq!(answer(key, 3, "read", "", &good), None);
    assert_eq!(answer(key, 3, "end", "x", &good), None);
    assert_eq!(answer(8, 3, "end", "", &good), None);
    assert_eq!(
        answer(key, 3, "end", "", &good.replace("\t1\t1", "\t1\t0")),
        None
    );
    // A use of the loopback is in the text that the code signs: the worker can take none out.
    let uses = told(3, "use\ttcp\t127.0.0.1\t5432\t1\nok\n");
    assert!(answer(key, 3, "end", "", &uses).is_some());
    let less = uses.replace("use\ttcp\t127.0.0.1\t5432\t1\n", "");
    assert_eq!(answer(key, 3, "end", "", &less), None);
    let more = good.replace("ok\n", "use\ttcp\t127.0.0.1\t5432\t1\nok\n");
    assert_eq!(answer(key, 3, "end", "", &more), None);
    assert_eq!(answer(key, 3, "end", "", "ok\n"), None);
    assert_eq!(answer(key, 3, "end", "", ""), None);
    assert_eq!(
        answer(key, 3, "end", "", &told(3, "error\ta bad plan\n")),
        None
    );
}

#[cfg(target_os = "linux")]
mod with_the_program {
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    use super::super::program::{Told, answer, question};
    use super::*;

    /// `guest.rs`, as the check builds it.
    fn program() -> &'static Path {
        static BUILT: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
        let (_, path) = BUILT.get_or_init(|| {
            let dir = tempfile::tempdir().expect("a folder");
            let path = dir.path().join("faults");
            let source = concat!(env!("CARGO_MANIFEST_DIR"), "/src/fx/faults/guest.rs");
            let built = Command::new(std::env::var_os("RUSTC").unwrap_or("rustc".into()))
                .args([
                    "--edition",
                    "2024",
                    "-C",
                    "target-feature=+crt-static",
                    "-o",
                ])
                .args([path.as_os_str(), source.as_ref()])
                .status();
            assert!(built.expect("rustc").success());
            (dir, path)
        });
        path
    }

    /// A worker below the program. It starts to work when the file `go` is there.
    struct Worker {
        dir: tempfile::TempDir,
        run: Child,
        number: u64,
    }

    const KEY: u128 = 0x1234_5678_9abc_def0_1234_5678_9abc_def0;

    fn sh(script: &str) -> Output {
        let mut command = Command::new("sh");
        command.env("LC_ALL", "C").args(["-c", script]);
        command.output().expect("sh")
    }

    impl Worker {
        fn start(ops: &str, script: &str) -> Worker {
            let dir = tempfile::tempdir().expect("a folder");
            let state = dir.path().join("state");
            std::fs::create_dir(&state).expect("a folder");
            std::fs::create_dir(dir.path().join("work")).expect("a folder");
            // No copy: a process that another test starts now would hold it open for a write.
            std::fs::hard_link(program(), state.join("faults")).expect("the program");
            std::fs::write(state.join("faults.key"), format!("{KEY:032x}")).expect("the key");
            let log = std::fs::File::create(state.join("worker.log")).expect("the log");
            // It ends by itself in 20 s or more, when the test process ends first and drops nothing.
            let script = format!(
                "n=0; while [ ! -e ../go ]; do n=$((n + 1)); [ $n -le 1000 ] || exit 1; \
                 sleep 0.02; done; {script}"
            );
            let run = Command::new(state.join("faults"))
                .current_dir(dir.path().join("work"))
                .env("LC_ALL", "C")
                .arg("run")
                .arg(&state)
                .args([ops, "--", "sh", "-c", &script])
                .stdin(Stdio::null())
                .stdout(log.try_clone().expect("the log"))
                .stderr(log)
                .process_group(0)
                .spawn()
                .expect("the program");
            let mut worker = Worker {
                dir,
                run,
                number: 0,
            };
            let end = Instant::now() + Duration::from_secs(20);
            while worker.ask("read", "").is_none() {
                assert!(Instant::now() < end, "it does not answer: {}", worker.log());
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!worker.state().join("faults.key").exists());
            worker
        }

        fn state(&self) -> PathBuf {
            self.dir.path().join("state")
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.state().join("worker.log")).unwrap_or_default()
        }

        /// The path of a file of the worker, with no link: `/tmp` can be one.
        fn at(&self, name: &str) -> String {
            let work = self.dir.path().canonicalize().expect("a folder");
            work.join("work").join(name).display().to_string()
        }

        fn ask(&mut self, verb: &str, plan: &str) -> Option<Told> {
            self.number += 1;
            let state = self.state().display().to_string();
            let told = sh(&question(&state, KEY, self.number, verb, plan));
            let told = String::from_utf8_lossy(&told.stdout).into_owned();
            answer(KEY, self.number, verb, plan, &told)
        }

        /// The worker works with the faults until it ends.
        fn work(mut self, faults: &Faults) -> (Happened, String) {
            self.ask("set", &faults.plan()).expect("the plan");
            std::fs::write(self.dir.path().join("go"), "").expect("go");
            let end = Instant::now() + Duration::from_secs(20);
            while !self.log().contains("the end") {
                assert!(Instant::now() < end, "it does not end: {}", self.log());
                std::thread::sleep(Duration::from_millis(20));
            }
            let told = self.ask("end", "").expect("an answer");
            (happened(told, faults), self.log())
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            // Also the shell and what it started: they are in the group of the program.
            let group = Pid::from_raw(self.run.id() as i32);
            let _ = killpg(group, Signal::SIGKILL);
            let _ = self.run.wait();
        }
    }

    fn tried(happened: &Happened) -> Vec<(&str, &str)> {
        let tried = happened.tried.iter();
        tried
            .map(|c| (c.access.as_str(), c.path.as_str()))
            .collect()
    }

    const END: &str = "echo the end; sleep 20";

    /// No process of a worker stays on the host of the test.
    #[test]
    fn a_worker_that_is_dropped_leaves_no_process() {
        let worker = Worker::start("unlink", END);
        let group = Pid::from_raw(worker.run.id() as i32);
        assert!(killpg(group, None).is_ok());
        drop(worker);
        let end = Instant::now() + Duration::from_secs(5);
        // The end of a process whose parent ended is a moment after its signal.
        while killpg(group, None).is_ok() {
            assert!(Instant::now() < end, "a process is there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The worker waits while the program looks for the path in its plan.
    #[test]
    fn a_path_with_many_stars_takes_no_time() {
        let worker = Worker::start("unlink", &format!("rm {}; {END}", "a".repeat(60)));
        let stars = "*a".repeat(20);
        let entry = |name: String| {
            let path = worker.at(&name);
            format!(r#"{{"op": "unlink", "path": "{path}", "error": "EACCES"}}"#)
        };
        // No match: the end, too many letters, a folder. The last one is the path.
        let entries = [
            format!("{stars}*b"),
            "*a".repeat(61),
            "*/*".into(),
            format!("{stars}***"),
        ];
        let entries = entries.map(entry).join(", ");
        let faults = case(&format!(r#"{{"fails": [{entries}]}}"#)).expect("faults");
        let (done, log) = worker.work(&faults);
        assert_eq!(done.fails, [3].into(), "{log}");
        assert!(log.contains("Permission denied"), "{log}");
    }

    #[test]
    fn an_operation_fails_as_the_case_says_and_is_an_effect() {
        let worker = Worker::start(
            "open,readdir,rename,unlink,write",
            &format!(
                "echo a > a; mv a b; mv a b && echo moved; rm b; ls . ; true > no; echo x > c; ( ( rm b ) & ) ; sleep 0.3; {END}"
            ),
        );
        // `old`: the last listing of the disk, which has no `a` and no `c`.
        std::fs::write(
            worker.state().join("old"),
            format!("{}\tf\t1\t1\n", worker.at("b")),
        )
        .expect("old");
        let faults = case(&format!(
            r#"{{"fails": [{{"op": "rename", "to": "{b}", "error": "ENOSPC", "times": 1}},
                {{"op": "unlink", "path": "{b}", "error": "EACCES"}},
                {{"op": "readdir", "path": "{all}", "error": "EIO"}},
                {{"op": "open", "path": "{no}", "error": "EROFS"}},
                {{"op": "write", "path": "{c}", "error": "EIO"}},
                {{"op": "open", "path": "/none", "error": "EIO"}}]}}"#,
            b = worker.at("b"),
            all = worker.at("").trim_end_matches('/'),
            no = worker.at("no"),
            c = worker.at("c"),
        ))
        .expect("faults");
        let at = |name: &str| worker.at(name);
        let (a, b, c, no) = (at("a"), at("b"), at("c"), at("no"));
        let all = at("").trim_end_matches('/').to_string();
        let (done, log) = worker.work(&faults);
        for part in [
            "No space left",
            "moved",
            "Permission denied",
            "Read-only file system",
            "error",
        ] {
            assert!(log.contains(part), "{part}: {log}");
        }
        assert_eq!(done.fails, [0, 1, 2, 3, 4].into(), "{log}");
        let tried = tried(&done);
        // The new name of a rename is a write. `a` was made in the step: its delete is not seen.
        for one in [
            ("write", &b),
            ("delete", &b),
            ("read", &all),
            ("write", &no),
            ("write", &c),
        ] {
            assert!(tried.contains(&(one.0, one.1)), "{one:?}: {tried:?}");
        }
        assert!(!tried.contains(&("delete", &a)), "{tried:?}");
        assert_eq!(done.notes, [""; 0]);
    }

    /// No listing of the disk: nobody knows that the worker made the file, so its delete counts.
    /// And with a listing that does not have the file, it is one that the step made.
    #[test]
    fn a_delete_counts_when_there_is_no_listing() {
        for (old, is) in [(None, true), (Some(""), false)] {
            let worker = Worker::start("unlink", &format!("rm b; {END}"));
            let b = worker.at("b");
            std::fs::write(&b, "").expect("b");
            if let Some(old) = old {
                std::fs::write(worker.state().join("old"), old).expect("old");
            }
            let fails =
                format!(r#"{{"fails": [{{"op": "unlink", "path": "{b}", "error": "EIO"}}]}}"#);
            let (done, log) = worker.work(&case(&fails).expect("faults"));
            assert_eq!(done.fails, [0].into(), "{log}");
            assert_eq!(tried(&done).contains(&("delete", b.as_str())), is, "{log}");
        }
    }

    /// The operations of a connection, by the name of the host and by its address.
    #[test]
    fn a_connection_breaks_as_the_case_says() {
        let open = || std::net::TcpListener::bind("127.0.0.1:0").expect("a server");
        let (server, other) = (open(), open());
        let port = |of: &std::net::TcpListener| of.local_addr().expect("a port").port();
        let (at, else_at) = (port(&server), port(&other));
        let script = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{at}; exec 5<>/dev/tcp/127.0.0.1/{else_at}; \
             echo one >&3 && echo sent; echo two >&3 || echo cut; read -u 3 x || echo gone; \
             (exec 4<>/dev/tcp/127.0.0.1/{at}) || echo refused; echo x >&5 && echo other; \
             echo x > a && echo file; {END}"
        );
        let worker = Worker::start("connect,receive,send,write", &format!("bash -c '{script}'"));
        let faults = case(&format!(
            r#"{{"fails": [{{"op": "send", "host": "localhost", "port": {at}, "error": "ECONNRESET", "after": 1, "times": 1}},
                {{"op": "receive", "host": "localhost", "port": {at}, "error": "ETIMEDOUT"}},
                {{"op": "connect", "host": "127.0.0.1", "port": {at}, "error": "ECONNREFUSED", "after": 1}},
                {{"op": "connect", "host": "127.0.0.1", "port": 1, "error": "ECONNREFUSED"}}]}}"#
        ))
        .expect("faults");
        let (done, log) = worker.work(&faults);
        let said: Vec<&str> = log.lines().filter(|line| !line.contains(' ')).collect();
        assert_eq!(
            said,
            ["sent", "cut", "gone", "refused", "other", "file"],
            "{log}"
        );
        for part in ["reset by peer", "timed out", "refused"] {
            assert!(log.contains(part), "{part}: {log}");
        }
        assert_eq!(done.fails, [0, 1, 2].into(), "{log}");
        let at_host: Vec<_> = done
            .tried_at
            .iter()
            .map(|flow| (flow.host.as_str(), flow.port, flow.action.as_str()))
            .collect();
        let (name, ip) = ("localhost", "127.0.0.1");
        assert_eq!(
            at_host,
            [
                (name, at, "send"),
                (name, at, "receive"),
                (ip, at, "connect")
            ]
        );
        assert_eq!(done.tried, []);
        assert_eq!(done.notes, [""; 0]);
    }

    /// A lookup of a name connects a UDP socket to each address.
    #[test]
    fn only_a_connection_takes_the_fault_of_a_connection() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").expect("a server");
        let at = server.local_addr().expect("a port").port();
        let script = format!(
            "exec 3<>/dev/udp/127.0.0.1/{at} && echo udp; \
             (exec 4<>/dev/tcp/127.0.0.1/{at}) || echo refused; \
             exec 4<>/dev/tcp/127.0.0.1/{at} && echo again; {END}"
        );
        let worker = Worker::start("connect,send", &format!("bash -c '{script}'"));
        let faults = case(&format!(
            r#"{{"fails": [{{"op": "connect", "host": "127.0.0.1", "port": {at}, "error": "ECONNREFUSED", "times": 1}}]}}"#
        ))
        .expect("faults");
        let (done, log) = worker.work(&faults);
        let said: Vec<&str> = log.lines().filter(|line| !line.contains(' ')).collect();
        assert_eq!(said, ["udp", "refused", "again"], "{log}");
        assert_eq!(done.fails, [0].into(), "{log}");
        assert_eq!(done.notes, [""; 0]);
    }

    #[test]
    fn the_worker_can_give_no_plan_and_no_result() {
        let worker = Worker::start(
            "unlink",
            &format!(
                "for n in 5 99; do ../state/faults set ../state $n 0123456789abcdef < /dev/null; ../state/faults end ../state $n 0; done; rm b || echo kept; {END}"
            ),
        );
        let fails = format!(
            r#"{{"fails": [{{"op": "unlink", "path": "{}", "error": "EIO"}}]}}"#,
            worker.at("b")
        );
        std::fs::write(worker.at("b"), "").expect("b");
        let (done, log) = worker.work(&case(&fails).expect("faults"));
        assert!(log.contains("kept"), "{log}");
        assert_eq!(done.fails, [0].into());
        assert!(done.notes[0].contains("not the check"), "{:?}", done.notes);
    }

    /// A worker that ends because of the fault: the answer is there after its end.
    #[test]
    fn the_program_answers_after_the_end_of_the_worker() {
        let mut worker = Worker::start("unlink", "rm b; echo the end");
        let b = worker.at("b");
        std::fs::write(&b, "").expect("b");
        let faults = format!(r#"{{"fails": [{{"op": "unlink", "path": "{b}", "error": "EIO"}}]}}"#);
        let faults = case(&faults).expect("faults");
        worker.ask("set", &faults.plan()).expect("the plan");
        std::fs::write(worker.dir.path().join("go"), "").expect("go");
        let end = Instant::now() + Duration::from_secs(20);
        while !worker.log().contains("the end") {
            assert!(Instant::now() < end, "it does not end: {}", worker.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        let told = worker.ask("end", "").expect("an answer");
        assert_eq!(tried(&happened(told, &faults)), [("delete", b.as_str())]);
    }

    /// An old question, which each process can read in the arguments of the one that asked it.
    #[test]
    fn an_old_question_is_refused() {
        let mut worker = Worker::start("unlink", END);
        let state = worker.state().display().to_string();
        let old = question(&state, KEY, worker.number, "read", "");
        assert_eq!(sh(&old).stdout, b"");
        assert!(worker.ask("read", "").is_some());
        let next = question(&state, KEY + 1, worker.number + 1, "end", "");
        assert_eq!(sh(&next).stdout, b"");
        assert!(worker.ask("end", "").is_some());
    }

    #[test]
    fn a_program_of_the_worker_in_its_place_gives_no_answer() {
        // It ends the real one, and answers as it does.
        let mut worker = Worker::start(
            "unlink",
            "printf '#!/bin/sh\\necho ok\\necho code\\t0\\n' > ../state/new; chmod 755 ../state/new; mv ../state/new ../state/faults; echo the end; kill -9 $PPID; sleep 1",
        );
        assert!(worker.ask("read", "").is_some());
        std::fs::write(worker.dir.path().join("go"), "").expect("go");
        worker.run.wait().expect("it ended");
        assert_eq!(worker.ask("read", ""), None);
        assert_eq!(worker.ask("end", ""), None);
    }

    #[test]
    fn a_file_of_the_check_does_not_fail() {
        let worker = Worker::start(
            "open",
            &format!("ln -s ../state link; echo x > link/cov && echo wrote; echo x > d; {END}"),
        );
        let faults = Faults {
            fails: vec![Fail {
                which: Which {
                    op: "open".into(),
                    path: Some(format!("{}*", worker.at("").replace("/work/", "/*/"))),
                    ..Which::default()
                },
                error: "EIO".into(),
                times: None,
            }],
            ..Faults::default()
        };
        let d = worker.at("d");
        let (done, log) = worker.work(&faults);
        assert!(log.contains("wrote"), "{log}");
        assert_eq!(tried(&done), [("write", d.as_str())]);
    }
}

/// No case runs without its fault: a place with no proof stops the check.
#[test]
fn a_jail_on_aarch64_refuses_a_fault() {
    use super::super::boundary::Boundary::{Jail, Vm};
    use super::super::build::Arch::{Aarch64, X86_64};
    for (boundary, guest) in [(Vm, X86_64), (Jail, X86_64), (Vm, Aarch64)] {
        assert!(run_in(boundary, guest).is_ok());
    }
    let error = run_in(Jail, Aarch64).expect_err("a refusal").to_string();
    assert!(
        error.contains("does not run in a jail on an aarch64"),
        "{error}"
    );
}

/// What a mock breaks that answers with an error, and the types that say it.
#[test]
fn a_mock_that_answers_with_an_error_breaks_what_it_answers_for() {
    use super::super::json::Obj;
    use super::record::Broken;
    let of = |text: &str| -> Option<Broken> {
        Broken::by(&serde_json::from_str::<Obj>(text).expect("a mock"))
    };
    let http = |request: &str, status: u16| {
        of(&format!(
            r#"{{"type": "http", "host": "Api.mock", "port": 80, "request": {request},
                 "response": {{"status": {status}}}}}"#
        ))
    };
    let effect = |kind: &str| -> Obj {
        let text = format!(r#"{{"kind": "{kind}", "host": "api.mock", "port": 80}}"#);
        serde_json::from_str(&text).expect("an effect")
    };
    assert_eq!(http("{}", 200), None);
    let any = http("{}", 404).expect("an error");
    let get = http(r#"{"method": "get"}"#, 500).expect("an error");
    for (kind, by_any, by_get) in [
        ("get", true, true),
        ("post", true, false),
        ("connect", true, false),
    ] {
        let effect = effect(kind);
        assert_eq!(any.is_of(Some(&effect)), by_any, "{kind}");
        assert_eq!(get.is_of(Some(&effect)), by_get, "{kind}");
    }
    let call = r#"{"type": "function", "function": "x::y", "response": {"error": {"code": "NO"}}}"#;
    assert_eq!(of(call), Some(Broken::Call("x::y".into())));
    let answer = r#"{"type": "function", "function": "x::y", "response": {"result": {}}}"#;
    assert_eq!(of(answer), None);
    // The function of a peer: its one connection.
    let peer = r#"{"type": "function", "host": "main", "port": 49134, "function": "x::y",
                   "response": {"error": {"code": "NO"}}}"#;
    let connection = Broken::Request("main".into(), 49134, None);
    assert_eq!(of(peer), Some(connection));
}

/// Only a GET and a POST have an effect type: for another method the report asks for no type.
#[test]
fn a_line_behind_an_error_answer_asks_only_for_a_type_that_exists() {
    use super::super::json::Obj;
    use super::record::{Broken, By, FaultStep, does_not_count};
    let why = |method: &str| {
        let mock = format!(
            r#"{{"type": "http", "host": "api.mock", "port": 80, "request": {{"method": "{method}"}},
                 "response": {{"status": 500}}}}"#
        );
        let mock = serde_json::from_str::<Obj>(&mock).expect("a mock");
        let by = By {
            case: "case 1".into(),
            ..By::default()
        };
        let step = FaultStep {
            case: "case 1".into(),
            broken: [(Broken::by(&mock).expect("an error"), by)].into(),
            ..FaultStep::default()
        };
        does_not_count(&step, &step.not_said(&BTreeSet::new(), &BTreeSet::new()))
    };
    let start =
        "ran only with a fault that the check made (case case 1): to count, the function needs";
    for method in ["GET", "POST", "get"] {
        let needs = format!("{start} its type of the {method} to api.mock:80");
        assert_eq!(why(method), needs);
    }
    for method in ["PUT", "DELETE", "CONNECT", "CUSTOM", "delete"] {
        let needs = format!(
            "{start} a line that runs without a fault: the {method} to api.mock:80 has no effect \
             type for its HTTP method"
        );
        assert_eq!(why(method), needs);
    }
}

/// What the cases with a fault say for the grade of `w::a`.
mod grades {
    use std::collections::{BTreeMap, BTreeSet};

    use iii_fx_coverage::{FileTotal, NotCalled, Snapshot, Tool};
    use iii_fx_scan::{Call, Risk};
    use indexmap::IndexMap;

    use super::super::super::judge::{Found, Scanned, project_of};
    use super::super::super::list::Checked;
    use super::super::super::run::{
        Case, DbSeen, FileChange, NO_ANSWER, Observed, Plan, Recorded, Replay, RunError, Second,
        Started, Step, by_function, check, conclude, one_run,
    };
    use super::super::super::target::{Cases, cases_of};
    use super::*;

    const WRITE: u32 = 11;
    const BRANCH: u32 = 12;
    const DELETE: u32 = 13;
    /// The code that `w::a` and `w::b` share.
    const SHARED: u32 = 30;

    fn change(access: &str, path: &str) -> FileChange {
        FileChange {
            access: access.into(),
            path: path.into(),
            detail: String::new(),
        }
    }

    fn to_db(action: &str) -> Flow {
        Flow {
            protocol: "tcp".into(),
            host: "db".into(),
            port: 5432,
            action: action.into(),
            count: 1,
        }
    }

    /// A step that passes: the lines that ran, and what the listing of the disk shows.
    fn step(ran: &[u32], did: &[FileChange]) -> Step {
        Step {
            ok: true,
            files: did.to_vec(),
            snapshot: Some(Snapshot {
                last: BTreeMap::from([("w.ts".to_string(), ran.to_vec())]),
                ..Snapshot::default()
            }),
            ..Step::default()
        }
    }

    /// The same step, in which these operations failed.
    fn failed(tried: &[FileChange], step: Step) -> Step {
        let happened = Happened {
            fails: [0].into(),
            tried: tried.to_vec(),
            ..Happened::default()
        };
        Step { happened, ..step }
    }

    /// The same step, in which a connection to `db:5432` broke.
    fn cut(step: Step) -> Step {
        let mut step = failed(&[], step);
        step.happened.tried_at = vec![to_db("send")];
        step
    }

    /// A case: its function, the keys that break something, and its step without them and with them.
    #[derive(Clone)]
    struct Did {
        function: &'static str,
        keys: &'static str,
        clean: Step,
        written: Step,
    }

    const UNLINK: &str = r#""fails": [{"op": "unlink", "path": "/d/x", "error": "EIO"}]"#;
    const THREAD: &str = r#""fails": [{"op": "start_thread", "error": "EAGAIN"}]"#;
    const SEND: &str = r#""fails": [{"op": "send", "host": "db", "port": 5432, "error": "EPIPE"}]"#;
    const CALL: &str = r#""during": [{"op": "call", "function": "stock::take",
        "do": [{"call": {"function": "w::b"}}]}]"#;

    fn plain(step: Step) -> Did {
        with("", step.clone(), step)
    }

    fn with(keys: &'static str, clean: Step, written: Step) -> Did {
        Did {
            function: "w::a",
            keys,
            clean,
            written,
        }
    }

    fn of_b(did: Did) -> Did {
        Did {
            function: "w::b",
            ..did
        }
    }

    fn json(text: &str) -> Json {
        serde_json::from_str(text).expect("JSON")
    }

    fn effect(text: &str) -> Obj {
        json(text).as_obj().expect("an object").clone()
    }

    /// A type of `w::a` on the line.
    fn typed(line: u32, text: &str, of: &str) -> Found {
        Found {
            file: "w.ts".into(),
            line: line as usize,
            lines: (line as usize, line as usize),
            text: text.into(),
            effect: Some(effect(of)),
            why: String::new(),
            functions: vec!["w::a".into()],
        }
    }

    const TO_WRITE: &str = r#"{"kind": "write", "folder": "/d/"}"#;
    const TO_DELETE: &str = r#"{"kind": "delete", "folder": "/d/"}"#;
    const TO_CONNECT: &str = r#"{"kind": "connect", "host": "db", "port": 5432}"#;
    /// A call to the engine of a peer.
    const TO_PEER: &str = r#""function": "stock::take", "host": "db", "port": 5432"#;

    fn types() -> Vec<Found> {
        vec![
            typed(WRITE, "Write<S>", TO_WRITE),
            typed(DELETE, "Delete<S>", TO_DELETE),
        ]
    }

    /// `w::a` has the lines 10 to 14 and 30, `w::b` 20 and 30.
    fn plan_of(cases: &Cases, types: &[Found]) -> Plan {
        let of = |spans: &[(usize, usize)]| {
            let spans = spans.iter();
            spans
                .map(|(first, last)| ("w.ts".to_string(), *first, *last))
                .collect()
        };
        let shared = SHARED as usize;
        Plan {
            name: "w".into(),
            written: cases.written,
            cases: cases.cases.clone(),
            tool: Some(Tool::V8),
            types: types.to_vec(),
            handlers: Some(BTreeMap::from([
                ("w::a".into(), of(&[(10, 14), (shared, shared)])),
                ("w::b".into(), of(&[(20, 20), (shared, shared)])),
            ])),
            ..Plan::default()
        }
    }

    /// The two runs that the check does for these cases, as it splits them.
    fn runs_of(cases: &[Did]) -> Cases {
        let texts = cases.iter().enumerate().map(|(at, did)| {
            let more = if did.keys.is_empty() { "" } else { ", " };
            let (function, keys) = (did.function, did.keys);
            format!(r#"{{"function": "{function}", "name": "{at}"{more}{keys}}}"#)
        });
        let texts = texts.collect::<Vec<_>>().join(", ");
        // Only a service of the run can be down.
        let service = |host: &str| {
            let image = format!("db@sha256:{}", "0".repeat(64));
            format!(r#"{{"type": "service", "host": "{host}", "port": 5432, "image": "{image}"}}"#)
        };
        let peer = r#"{"type": "peer", "host": "db", "port": 5432}"#;
        let fixtures = if cases.iter().any(|did| did.keys.contains(TO_PEER)) {
            peer.to_string()
        } else if texts.contains(r#""down""#) {
            format!("{}, {}", service("db"), service("db2"))
        } else {
            String::new()
        };
        let file = format!(r#"{{"fixtures": [{fixtures}], "cases": [{texts}]}}"#);
        cases_of(&json(&file), "w").expect("cases")
    }

    /// What the check says, with these steps in each run. `ran_never`: lines that no step ran, for
    /// the table of the file.
    fn try_check(cases: &[Did], types: &[Found], partly: &[u32]) -> Result<Checked, RunError> {
        check_all(cases, types, partly, &[], Some(&[]))
    }

    /// `risks`: the ones of `w.ts`. `None`: the scan does not know the file.
    fn check_all(
        cases: &[Did],
        types: &[Found],
        partly: &[u32],
        sites: &[Call],
        risks: Option<&[Risk]>,
    ) -> Result<Checked, RunError> {
        let all = runs_of(cases);
        futures::executor::block_on(async {
            let (mut each, mut last) = (Vec::new(), None);
            for run in all.each_run() {
                let mut plan = plan_of(run, types);
                let risks = risks.map(|risks| ("w.ts".to_string(), risks.to_vec()));
                plan.risks = risks.into_iter().collect();
                let values = plan.risks.keys();
                plan.values = values.map(|file| (file.clone(), [].into())).collect();
                if !sites.is_empty() {
                    plan.sites = sites.to_vec();
                    let scanned = Scanned {
                        name: "w",
                        types: &plan.types,
                        sites: &plan.sites,
                        functions: plan.handlers.as_ref().expect("handlers"),
                        unread: &[],
                    };
                    plan.project = project_of(&[scanned], &IndexMap::new());
                }
                let mut left = BTreeSet::from([10, WRITE, BRANCH, DELETE, 14, 20, SHARED]);
                let mut runs = Vec::new();
                let off_in = |step: &Step| -> Vec<NotCalled> {
                    let calls = step
                        .snapshot
                        .iter()
                        .flat_map(|step| step.not_called.get("w.ts"));
                    calls.flatten().cloned().collect()
                };
                let calls = cases.iter().flat_map(|did| [&did.clean, &did.written]);
                let calls: Vec<NotCalled> = calls.flat_map(off_in).collect();
                let mut never: BTreeMap<_, _> = calls
                    .into_iter()
                    .map(|call| ((call.line, call.column), call))
                    .collect();
                let order = by_function(&run.cases).into_values().flatten();
                for case in order.filter(|case| !case.left_out) {
                    let did = &cases[case.name.parse::<usize>().expect("a number")];
                    let step = if run.written {
                        &did.written
                    } else {
                        &did.clean
                    };
                    let mut step = step.clone();
                    if let Some(snapshot) = &mut step.snapshot {
                        for line in &snapshot.last["w.ts"] {
                            left.remove(line);
                        }
                        let off = snapshot.not_called.get("w.ts").cloned().unwrap_or_default();
                        never.retain(|at, _| {
                            let is_off = off.iter().any(|call| (call.line, call.column) == *at);
                            is_off || !snapshot.last["w.ts"].contains(&at.0)
                        });
                        let never = never.values().filter(|call| !left.contains(&call.line));
                        let of = |lines: Vec<u32>| -> Vec<_> {
                            let lines = lines.into_iter();
                            lines.map(|line| (line, String::new())).collect()
                        };
                        let in_part = partly.iter().copied().filter(|line| !left.contains(line));
                        let partly = of(in_part.collect());
                        let not_run = of(left.iter().copied().collect());
                        let total = FileTotal {
                            lines: 7,
                            ran: 7 - (partly.len() + not_run.len()) as u32,
                            partly,
                            not_run,
                            not_called: never.cloned().collect(),
                            ..FileTotal::default()
                        };
                        snapshot.total = BTreeMap::from([("w.ts".to_string(), total)]);
                    }
                    runs.push(Recorded {
                        function: case.function.clone(),
                        case: case.name.clone(),
                        with_mocks: false,
                        step,
                    });
                }
                let ids = ["w::a".to_string(), "w::b".to_string()];
                let observed = Observed {
                    start: Started {
                        mine: ids.clone().into(),
                        step: step(&[], &[]),
                    },
                    catalog: ids
                        .map(|id| (id, Json::Object(Obj::new())))
                        .into_iter()
                        .collect(),
                    runs,
                    lines_left: Some(BTreeMap::new()),
                    ..Observed::default()
                };
                let mut driver = Replay::new(observed);
                each.push(one_run(&plan, &mut driver).await?);
                assert_eq!(driver.left(), 0);
                last = Some(driver);
            }
            conclude(each, &mut last.expect("a run")).await
        })
    }

    fn checked_with(cases: &[Did], types: &[Found]) -> Checked {
        try_check(cases, types, &[]).expect("a result")
    }

    fn checked(cases: &[Did]) -> Checked {
        checked_with(cases, &types())
    }

    fn grade_of(checked: &Checked, id: &str) -> String {
        let functions = checked.interface.get("functions").and_then(Json::as_array);
        let functions = functions.expect("functions").iter();
        let mut functions = functions.filter_map(Json::as_obj);
        let entry = functions.find(|entry| entry.get("id") == Some(&id.into()));
        let grade = entry.expect("the function").get("grade");
        grade.and_then(Json::as_str).expect("a grade").to_string()
    }

    fn list_of(checked: &Checked) -> String {
        super::super::super::json::dumps(&Json::Object(checked.list.clone()))
    }

    #[track_caller]
    fn is(checked: &Checked, grade: &str) {
        let more = (checked.error_texts(), &checked.warnings, list_of(checked));
        assert_eq!(grade_of(checked, "w::a"), grade, "{more:#?}");
    }

    /// The grade and a text of the list, of a warning or of an ERROR.
    #[track_caller]
    fn says(checked: &Checked, grade: &str, text: &str) {
        is(checked, grade);
        let errors = checked.error_texts();
        let texts = errors.iter().map(|text| text.to_string());
        let mut texts = texts
            .chain(checked.warnings.iter().cloned())
            .chain([list_of(checked)]);
        let (errors, warnings) = (checked.error_texts(), &checked.warnings);
        assert!(
            texts.any(|one| one.contains(text)),
            "{text}: {errors:#?} {warnings:#?} {}",
            list_of(checked)
        );
    }

    const ALL: [u32; 5] = [10, WRITE, DELETE, 14, SHARED];
    const WITH_BRANCH: [u32; 6] = [10, WRITE, BRANCH, DELETE, 14, SHARED];

    fn x() -> FileChange {
        change("delete", "/d/x")
    }

    fn y() -> FileChange {
        change("write", "/d/y")
    }

    fn good() -> Step {
        step(&ALL, &[y(), x()])
    }

    /// The delete fails, and the branch for that runs.
    fn no_delete() -> Step {
        failed(&[x()], step(&WITH_BRANCH, &[y()]))
    }

    #[test]
    fn a_fault_makes_the_last_line_run_and_the_report_says_it() {
        says(&checked(&[plain(good())]), "declared", "\"not_reached\"");
        let checked = checked(&[with(UNLINK, good(), no_delete())]);
        is(&checked, "confirmed");
        let list = list_of(&checked);
        let ran = r#""with_faults": [{"case": "`0`", "file": "w.ts", "lines": "12"}]"#;
        assert!(list.contains(ran), "{list}");
        let interface = super::super::super::json::dumps(&Json::Object(checked.interface));
        assert!(!interface.contains("with_faults"), "{interface}");
    }

    /// The function needs a type of each file that the entry names.
    #[test]
    fn a_rename_can_have_only_its_new_name() {
        let renamed = |keys: &'static str| checked(&[with(keys, good(), no_delete())]);
        let to = r#""fails": [{"op": "rename", "to": "/d/x", "error": "EIO"}]"#;
        is(&renamed(to), "confirmed");
        let to = r#""fails": [{"op": "rename", "to": "/other", "error": "EIO"}]"#;
        says(&renamed(to), "declared", "a type of /other");
        let both = r#""fails": [{"op": "rename", "path": "/other", "to": "/d/x", "error": "EIO"}]"#;
        says(&renamed(both), "declared", "a type of /other");
    }

    /// What the fault hides is in the run without it: in the same step, or later, also of another
    /// function.
    #[test]
    fn the_run_without_the_faults_shows_what_they_hide() {
        let other = || change("delete", "/other");
        let error = "delete of the file /other: seen, no type on a line that ran";
        let hides = with(UNLINK, step(&ALL, &[y(), x(), other()]), no_delete());
        says(&checked(&[hides]), "unknown", error);
        // A timer of `w::b` in the case of `w::a`: no run says of whom it is.
        let clean = step(&[&ALL[..], &[20]].concat(), &[y(), x(), other()]);
        let written = failed(&[x()], step(&[&WITH_BRANCH[..], &[20]].concat(), &[y()]));
        let of_a_timer = with(UNLINK, clean, written);
        says(&checked(&[of_a_timer]), "unknown", error);
        // The state of the worker: the second call of the same case deletes.
        let first = plain(good());
        let second = with(UNLINK, step(&ALL, &[other()]), no_delete());
        says(&checked(&[first, second]), "unknown", error);
    }

    /// An operation that failed was tried: it needs a type, also when no run without the fault
    /// comes to it.
    #[test]
    fn what_was_tried_needs_a_type() {
        let other = change("delete", "/other");
        let tried = failed(&[x(), other], step(&WITH_BRANCH, &[y()]));
        let error = "delete of the file /other: seen, no type on a line that ran";
        says(&checked(&[with(UNLINK, good(), tried)]), "unknown", error);
        // As for what it did.
        let did = failed(
            &[x()],
            step(&WITH_BRANCH, &[y(), change("write", "/other")]),
        );
        let error = "write of the file /other: seen, no type on a line that ran";
        says(&checked(&[with(UNLINK, good(), did)]), "unknown", error);
    }

    #[test]
    fn a_function_needs_a_case_that_works_without_a_fault() {
        let no = |error: &str| Step {
            ok: false,
            error: Some(error.into()),
            ..good()
        };
        let one = |clean: Step| checked(&[with(UNLINK, clean, no_delete())]);
        let why = "each case of this function has an error answer or a fault: the case `0` ended \
                   with `gone` in its run without a fault";
        says(&one(no("`gone`")), "declared", why);
        says(&one(no(NO_ANSWER)), "declared", NO_ANSWER);
        // Another one works. The author reads nothing of the one that the file does not have.
        let checked = checked(&[plain(good()), with(UNLINK, no("`gone`"), no_delete())]);
        is(&checked, "confirmed");
        assert_eq!(checked.warnings, [""; 0]);
    }

    /// The check never let the delete go well.
    #[test]
    fn an_operation_that_always_failed_shows_nothing() {
        let before = || step(&[10, WRITE, 14, SHARED], &[y()]);
        let why = "the check made `Delete<S>` at w.ts:13 fail in each case that ran it";
        says(
            &checked(&[with(UNLINK, before(), no_delete())]),
            "declared",
            why,
        );
        // Another line deletes for it in the same step.
        let did = failed(&[x()], step(&WITH_BRANCH, &[y(), x()]));
        says(&checked(&[with(UNLINK, before(), did)]), "declared", why);
        let well = failed(&[], step(&WITH_BRANCH, &[y(), x()]));
        let one = with(UNLINK, before(), no_delete());
        is(&checked(&[one, with(UNLINK, before(), well)]), "confirmed");
    }

    /// A client can keep the error of a thing and refuse each next use by itself: a line that ran
    /// only then needs a type of the thing.
    #[test]
    fn a_line_behind_a_fault_needs_a_type_of_the_broken_thing() {
        let connect = || [types(), vec![typed(WRITE, "Connect<D>", TO_CONNECT)]].concat();
        let sent = |ran: &[u32]| Step {
            found: vec![to_db("forwarded")],
            ..step(ran, &[y(), x()])
        };
        let one = [with(SEND, sent(&ALL), cut(step(&WITH_BRANCH, &[y(), x()])))];
        is(&checked_with(&one, &connect()), "confirmed");
        // The function uses a file of another folder.
        let of = r#"{"kind": "read", "folder": "/e/"}"#;
        let other = [typed(WRITE, "Read<E>", of)];
        let quiet = |ran: &[u32]| step(ran, &[]);
        let one = [with(UNLINK, quiet(&ALL), quiet(&WITH_BRANCH))];
        let why = "w.ts:12 ran only with a fault that the check made (case `0`): to count, the \
                   function needs a type of /d/x";
        says(&checked_with(&one, &other), "declared", why);
        // A type that says more than the address can hide another table of it.
        for of in [
            r#"{"kind": "read", "table": "a", "host": "db", "port": 5432}"#,
            r#"{"kind": "get", "host": "db", "port": 5432}"#,
            r#"{"kind": "connect", "host": "db", "port": 5433}"#,
        ] {
            let one = [with(SEND, quiet(&ALL), quiet(&WITH_BRANCH))];
            let checked = checked_with(&one, &[typed(WRITE, "Its", of)]);
            says(&checked, "declared", "its `Connect` type for db:5432");
        }
        // No type is of a thread.
        let one = [with(THREAD, good(), step(&WITH_BRANCH, &[y(), x()]))];
        says(&checked(&one), "declared", "no type is of the start_thread");
        // What an earlier case broke in the run.
        let two = [
            with(THREAD, good(), good()),
            with(UNLINK, good(), no_delete()),
        ];
        let why = "(case `1`) and after the case `0`";
        says(&checked(&two), "declared", why);
        // The other order.
        let two = [two[1].clone(), two[0].clone()];
        is(&checked(&two), "confirmed");
    }

    /// What a function calls is in its chain.
    #[test]
    fn a_line_behind_a_fault_can_have_the_type_of_a_called_function() {
        let keys = r#""before": [{"write_file": {"path": "/d/x", "content": ""}}]"#;
        let mut of = typed(20, "Delete<S>", TO_DELETE);
        of.functions = vec!["w::b".into()];
        let calls = |ran: &[u32]| Step {
            calls: vec!["w::b".into()],
            ..step(ran, &[])
        };
        let cases = [
            with(keys, calls(&ALL), calls(&WITH_BRANCH)),
            of_b(plain(step(&[20, SHARED], &[x()]))),
        ];
        let site = Call {
            file: "w.ts".into(),
            line: 14,
            target: Some("w::b".into()),
            how: "fixed text".into(),
            text: "\"w::b\"".into(),
            functions: vec!["w::a".into()],
        };
        let with_a_call =
            check_all(&cases, &[of.clone()], &[], &[site], Some(&[])).expect("a result");
        is(&with_a_call, "confirmed");
        // With no call, the type says nothing of `w::a`, and the check found no effect in it.
        let cases = cases.map(|mut did| {
            did.clean.calls.clear();
            did.written.calls.clear();
            did
        });
        says(&checked_with(&cases, &[of]), "unknown", "a type of /d/x");
    }

    /// With its server down, a client can refuse the use by itself. No line and no record shows it, so
    /// only a type says that the function uses the server.
    #[test]
    fn a_case_with_a_service_down_needs_the_type_of_the_service() {
        const DOWN: &str = r#""down": ["db:5432", "db2:5432"]"#;
        let connect = |text: &str, host: &str| {
            let of = format!(r#"{{"kind": "connect", "host": "{host}", "port": 5432}}"#);
            typed(WRITE, text, &of)
        };
        let used = || Step {
            found: vec![to_db("forwarded")],
            ..step(&WITH_BRANCH, &[])
        };
        // A loop asks the second server only when the first one does not answer.
        let one = [plain(used()), with(DOWN, used(), step(&WITH_BRANCH, &[]))];
        let why = "a client can refuse the use of a service in `down` by itself, which nobody sees \
                   (case `1`): the function needs its `Connect` type for db2:5432";
        let db = connect("Connect<D>", "db");
        let checked = checked_with(&one, std::slice::from_ref(&db));
        says(&checked, "declared", why);
        assert!(
            !list_of(&checked).contains("for db:5432"),
            "{}",
            list_of(&checked)
        );
        let both = [db.clone(), connect("Connect<D2>", "db2")];
        is(&checked_with(&one, &both), "confirmed");
        // The case of another function says nothing of this one.
        let of_b_only = || step(&[20, SHARED], &[]);
        let of_other = [plain(used()), of_b(with(DOWN, of_b_only(), of_b_only()))];
        is(
            &checked_with(&of_other, std::slice::from_ref(&db)),
            "confirmed",
        );
        // The type of a called function is in the chain.
        let mut of_called = connect("Connect<D2>", "db2");
        of_called.functions = vec!["w::b".into()];
        let site = Call {
            file: "w.ts".into(),
            line: 14,
            target: Some("w::b".into()),
            how: "fixed text".into(),
            text: "\"w::b\"".into(),
            functions: vec!["w::a".into()],
        };
        let calls = |step: Step| Step {
            calls: vec!["w::b".into()],
            ..step
        };
        let cases = [
            plain(calls(used())),
            with(DOWN, calls(used()), calls(step(&WITH_BRANCH, &[]))),
            of_b(plain(of_b_only())),
        ];
        let types = [db, of_called];
        let with_a_call = check_all(&cases, &types, &[], &[site], Some(&[])).expect("a result");
        is(&with_a_call, "confirmed");
    }

    /// The keys of the file say what a case breaks, also when nothing says that it happened.
    #[test]
    fn a_key_counts_when_nothing_happened() {
        let before = r#""before": [{"write_file": {"path": "/e/key", "content": "bad"}}]"#;
        let quiet = step(&WITH_BRANCH, &[y(), x()]);
        for (keys, thing) in [
            (before, "a type of /e/key"),
            (THREAD, "no type is of the start_thread"),
        ] {
            let checked = checked(&[with(keys, good(), quiet.clone())]);
            says(&checked, "declared", thing);
        }
        is(&checked(&[with(UNLINK, good(), quiet)]), "confirmed");
    }

    /// A line of the step that is of another function, and one that both have.
    #[test]
    fn a_line_counts_for_the_functions_of_its_case() {
        let short = || step(&[10, WRITE, BRANCH, DELETE, 14], &[y(), x()]);
        // Late work of `w::a` in the case of `w::b`.
        let clean = || of_b(plain(step(&[20], &[])));
        let late = || {
            let ran = [&WITH_BRANCH[..], &[20]].concat();
            of_b(with(UNLINK, step(&[20], &[]), step(&ran, &[])))
        };
        let a = || plain(good());
        says(
            &checked(&[a(), late()]),
            "declared",
            "\"not_reached\": {\"w.ts\": \"12\"}",
        );
        // The code that they share, in the case of `w::b`: it needs the type of each one.
        let shared = || of_b(with(UNLINK, step(&[20], &[]), step(&[20, SHARED], &[])));
        let cases = [plain(short()), clean(), shared()];
        let type_of_b = Found {
            functions: vec!["w::b".into()],
            ..typed(20, "Delete<S>", TO_DELETE)
        };
        let checked = checked_with(&cases, &[types(), vec![type_of_b]].concat());
        is(&checked, "confirmed");
        assert_eq!(grade_of(&checked, "w::b"), "confirmed");
        let checked = checked_with(&cases, &types());
        is(&checked, "confirmed");
        assert_ne!(grade_of(&checked, "w::b"), "confirmed");
    }

    /// The fault is in the case of `w::b`, which did there what `w::a` does not list.
    #[test]
    fn a_shared_line_behind_a_fault_needs_each_use_of_the_step() {
        let short = || plain(step(&[10, WRITE, BRANCH, DELETE, 14], &[y(), x()]));
        const MORE: &str = r#"{"kind": "write", "folder": "/b/"}"#;
        let with = |did: &[FileChange], more: &[&str]| {
            let of_b = |of: &&str| Found {
                functions: vec!["w::b".into()],
                ..typed(20, "T<S>", of)
            };
            let of_b = [TO_DELETE].iter().chain(more).map(of_b).collect();
            let types = [types(), of_b].concat();
            let behind = with(UNLINK, step(&[20], &[]), step(&[20, SHARED], did));
            checked_with(&[short(), self::of_b(behind)], &types)
        };
        is(&with(&[x()], &[]), "confirmed");
        // The fault can hide the effect of a type.
        let why = "w.ts:30 ran only with a fault in the case `1` of w::b, with a use that this \
                   function does not list (`T<S>` at w.ts:20): add a case of this function that runs it";
        says(&with(&[x()], &[MORE]), "declared", why);
        let why = "w.ts:30 ran only with a fault in the case `1` of w::b, with a use that this \
                   function does not list (write of the file /b/x): add a case of this function that \
                   runs it";
        says(
            &with(&[x(), change("write", "/b/x")], &[MORE]),
            "declared",
            why,
        );
    }

    /// The same step, in which the call on `SHARED` did not run.
    fn no_call(mut step: Step) -> Step {
        let call = NotCalled {
            line: SHARED,
            column: 9,
            name: "save".into(),
            code: "".into(),
        };
        let snapshot = step.snapshot.as_mut().expect("lines");
        snapshot.not_called = [("w.ts".to_string(), vec![call])].into();
        step
    }

    /// `SHARED` is `urgent && save()`. `w::b` ran the call, with a write that `w::a` does not list.
    #[test]
    fn a_call_behind_a_fault_needs_the_step_that_ran_it() {
        let of_b = Found {
            functions: vec!["w::b".into()],
            ..typed(20, "T<S>", r#"{"kind": "write", "folder": "/b/"}"#)
        };
        let types = [types(), vec![of_b]].concat();
        let b = || self::of_b(plain(step(&[20, SHARED], &[change("write", "/b/x")])));
        let all = || step(&WITH_BRANCH, &[y(), x()]);
        let clean = || no_call(all());
        let with_risks = |more: &[Did], risks: &[Risk]| {
            let cases = [more, &[b()]].concat();
            check_all(&cases, &types, &[], &[], Some(risks)).expect("a result")
        };
        // What the scan says of `save()`: one operation, which a fault does not hide.
        let save = |is_operation| {
            let risk = risk(SHARED, 9, &[]);
            [Risk {
                is_operation,
                ..risk
            }]
        };
        let with = |more: &[Did]| with_risks(more, &save(true));
        let why = "the call at w.ts:30:9 ran only in the case";
        says(&with(&[plain(clean())]), "declared", why);
        is(&with(&[plain(clean()), plain(all())]), "confirmed");
        // The run with the fault has the case of `w::b` too: each part of the line ran in it.
        let fault = |written: Step| [self::with(UNLINK, clean(), written)];
        says(&with(&fault(no_call(no_delete()))), "declared", why);
        is(&with(&fault(no_delete())), "confirmed");
        // The fault can hide what it does.
        let hides = "w.ts:30 ran only with a fault that the check made (case `0`), which can hide";
        let hidden = with_risks(&fault(no_delete()), &save(false));
        says(&hidden, "declared", hides);
        // The scan read the file, and the call can have no effect.
        is(&with_risks(&[plain(clean())], &[]), "confirmed");
    }

    /// `.del` on the line, and the code of which it is a call.
    fn risk(line: u32, column: u32, own: &[(usize, usize)]) -> Risk {
        let own = own.iter();
        Risk {
            line,
            column,
            what: ".del".into(),
            is_call: true,
            own: own
                .map(|(first, last)| ("w.ts".into(), *first, *last))
                .collect(),
            is_operation: false,
            typed: None,
        }
    }

    fn checked_risks(cases: &[Did], risks: &[Risk]) -> Checked {
        check_all(cases, &types(), &[], &[], Some(risks)).expect("a result")
    }

    /// A library can keep the error, and do nothing on the line that runs only then.
    #[test]
    fn a_fault_can_hide_what_its_line_does() {
        let one = [with(UNLINK, good(), no_delete())];
        let two = [one[0].clone(), one[0].clone()];
        let why = "w.ts:12 ran only with a fault that the check made (case `0`), which can hide what \
                   these do: .del at w.ts:12:9";
        says(
            &checked_risks(&one, &[risk(BRANCH, 9, &[])]),
            "declared",
            why,
        );
        says(
            &checked_risks(&two, &[risk(BRANCH, 9, &[])]),
            "declared",
            why,
        );
        // The other lines ran with no fault.
        is(&checked_risks(&one, &[risk(DELETE, 9, &[])]), "confirmed");
        // A call of code of the function, which counts by its own lines, and one of other code.
        is(
            &checked_risks(&one, &[risk(BRANCH, 9, &[(10, 14)])]),
            "confirmed",
        );
        let more = [(10, 14), (40, 41)];
        says(
            &checked_risks(&one, &[risk(BRANCH, 9, &more)]),
            "declared",
            why,
        );
        // The scan did not read the file.
        let checked = check_all(&one, &types(), &[], &[], None).expect("a result");
        says(
            &checked,
            "declared",
            "code that the scan does not know at w.ts:12:1",
        );
    }

    /// `urgent && store.del()`: the clean run has the line with no call, and only the fault the call.
    #[test]
    fn a_fault_can_hide_a_call_on_a_line_that_ran() {
        let clean = || no_call(step(&WITH_BRANCH, &[y(), x()]));
        let one = [with(UNLINK, clean(), no_delete())];
        is(&checked_risks(&one, &[]), "confirmed");
        let why = ".del at w.ts:30:9";
        says(
            &checked_risks(&one, &[risk(SHARED, 9, &[])]),
            "declared",
            why,
        );
        // Another call of the line, which ran in the clean run, and a part that is no call.
        is(&checked_risks(&one, &[risk(SHARED, 3, &[])]), "confirmed");
        let part = Risk {
            is_call: false,
            ..risk(SHARED, 3, &[])
        };
        says(
            &checked_risks(&one, &[part]),
            "declared",
            ".del at w.ts:30:3",
        );
    }

    /// No type is of a thread. A line that hides nothing needs none, when the next thread starts.
    #[test]
    fn a_fault_with_no_effect_that_ends_needs_no_type() {
        const ONCE: &str = r#""fails": [{"op": "start_thread", "error": "EAGAIN", "times": 1}]"#;
        let written = |ended: &[usize]| {
            let mut step = failed(&[], step(&WITH_BRANCH, &[y(), x()]));
            step.happened.ended = ended.iter().copied().collect();
            step
        };
        let why = "no type is of the start_thread";
        let once = || with(ONCE, good(), written(&[0]));
        is(&checked(&[once()]), "confirmed");
        says(
            &checked(&[with(ONCE, good(), written(&[]))]),
            "declared",
            why,
        );
        let hidden = checked_risks(&[once()], &[risk(BRANCH, 9, &[])]);
        says(&hidden, "declared", ".del at w.ts:12:9");
        // It is no type for what another case broke.
        let other = [typed(
            WRITE,
            "Write<E>",
            r#"{"kind": "write", "folder": "/e/"}"#,
        )];
        let quiet = |keys, ran: &[u32]| {
            let mut one = with(keys, step(&ALL, &[]), failed(&[], step(ran, &[])));
            one.written.happened.ended = [0].into();
            one
        };
        let two = [quiet(UNLINK, &ALL), quiet(ONCE, &WITH_BRANCH)];
        says(&checked_with(&two, &other), "declared", "a type of /d/x");
    }

    /// `w::a` ran the call, and has the type of what it did. `w::b` has no type.
    #[test]
    fn a_function_with_no_type_needs_its_own_case_for_a_call() {
        let a = || plain(step(&WITH_BRANCH, &[y(), x()]));
        let errors = |b: Step| {
            let checked = checked(&[a(), of_b(plain(b))]);
            is(&checked, "confirmed");
            let texts = checked
                .error_texts()
                .into_iter()
                .map(|text| text.to_string());
            (grade_of(&checked, "w::b"), texts.collect::<Vec<_>>())
        };
        let (grade, texts) = errors(no_call(step(&[20, SHARED], &[])));
        assert_eq!(grade, "unknown");
        let why = "w::b: the call at w.ts:30:9 did not run in a case that counts for this function, and \
                   the check found no effect in its code: the check cannot read what its code does";
        assert_eq!(texts, [why]);
        let (grade, texts) = errors(step(&[20, SHARED], &[]));
        assert_eq!((&grade[..], texts), ("confirmed", vec![]));
    }

    /// The part of the line that did not run can be behind the fault.
    #[test]
    fn a_line_that_ran_in_part_does_not_count() {
        let one = [with(UNLINK, good(), no_delete())];
        let checked = try_check(&one, &types(), &[BRANCH]).expect("a result");
        is(&checked, "declared");
    }

    /// The error of a file that a failed operation left names the case that made it.
    #[test]
    fn the_error_of_a_left_file_names_its_case() {
        let left = |path: &str| {
            let left = FileChange {
                detail: "created".into(),
                ..change("write", path)
            };
            let failed = failed(&[y()], step(&[10, WRITE, BRANCH], &[left]));
            let gone = step(&ALL, &[y(), x(), change("delete", "/other/y.tmp")]);
            // The last case makes the run as long as the file.
            let end = with(UNLINK, good(), no_delete());
            let mut later = plain(good());
            later.written = gone;
            checked(&[with(UNLINK, good(), failed), later, end])
        };
        let text = "The case `0` left this file after an operation that the check made fail. \
             To delete it, write in the next case: \
             \"before\": [{ \"delete\": { \"path\": \"/other/y.tmp\" } }]";
        says(&left("/other/y.tmp"), "unknown", text);
        let errors = left("/d/y.tmp");
        let errors = errors.error_texts();
        assert!(!errors.iter().any(|e| e.contains(text)), "{errors:?}");
    }

    /// A call that got no answer is one that the worker tried: it does not show its type, or that
    /// the function can make it.
    #[test]
    fn a_call_that_the_check_stopped_confirms_nothing() {
        const TAKE: &str = r#""fails": [{"op": "call", "function": "stock::take",
            "error": {"restart": {}}}]"#;
        let all = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
        let calls = |ran: &[u32], ids: &[&str]| Step {
            calls: all(ids),
            ..step(ran, &[y()])
        };
        let stops = |ids: &[&str], stopped: &[&str]| Step {
            happened: Happened {
                calls: [0].into(),
                stopped: all(stopped).into_iter().collect(),
                ..Happened::default()
            },
            ..calls(&WITH_BRANCH, ids)
        };
        let check_all = |cases: &[Did]| {
            let of = r#"{"kind": "call", "function": "stock::take"}"#;
            let types = [
                typed(WRITE, "Write<S>", TO_WRITE),
                typed(DELETE, "Take", of),
            ];
            checked_with(cases, &types)
        };
        let check = |clean: Step, written: Step| check_all(&[with(TAKE, clean, written)]);
        let take = &["stock::take"][..];
        let good = check(calls(&ALL, take), stops(take, take));
        is(&good, "confirmed");
        assert_eq!(good.warnings, [""; 0]);
        let mut none = stops(take, &[]);
        none.happened.calls.clear();
        let why = "the call of stock::take did not happen, so nothing failed";
        says(&check(calls(&ALL, take), none), "confirmed", why);
        // The clean run does not come to the call.
        let before = calls(&[10, WRITE, 14, SHARED], &[]);
        let why = "the check made its call of `stock::take` fail in each case that made it";
        says(&check(before, stops(take, take)), "declared", why);
        // A call with no type.
        let both = &["stock::take", "bank::pay"][..];
        let why = "the check made its call of `bank::pay` fail in each case that made it";
        let lost = || stops(both, &["bank::pay"]);
        says(&check(calls(&ALL, take), lost()), "declared", why);
        is(&check(calls(&ALL, both), lost()), "confirmed");
        // An error in place of the answer: maybe nothing answers the call in a run without it.
        const NO: &str = r#""fails": [{"op": "call", "function": "stock::take",
            "error": {"code": "TIMEOUT", "message": "no answer"}}]"#;
        let no = || with(NO, Step::default(), stops(take, take));
        let why = "each case of this function has an error answer: give it one case that works";
        let checked = check_all(&[no()]);
        says(&checked, "declared", why);
        assert!(list_of(&checked).contains(r#""cases": 1"#));
        is(&check_all(&[no(), plain(calls(&ALL, take))]), "confirmed");
    }

    /// `w::b` runs while a call of `w::a` waits.
    fn during(second: Step, did_not_end: bool) -> Did {
        let mut written = step(&[&WITH_BRANCH[..], &[20]].concat(), &[y(), x()]);
        // The call that waits is one of the worker.
        written.calls = vec!["stock::take".into()];
        written.happened.waits = [0].into();
        written.second = vec![Second {
            function: "w::b".into(),
            step: second,
            did_not_end,
        }];
        with(CALL, good(), written)
    }

    /// The worker acts during the second call: a type of the called function or of the one of the
    /// case explains it, and it is no case of the called one.
    #[test]
    fn a_second_call_hides_nothing() {
        let with = |did: FileChange| {
            let second = Step {
                ok: true,
                files: vec![did],
                ..Step::default()
            };
            checked(&[during(second, false)])
        };
        let good = with(change("write", "/d/z"));
        is(&good, "confirmed");
        // Its line ran only then: not one of its cases showed it.
        assert_ne!(grade_of(&good, "w::b"), "confirmed");
        let bad = with(change("write", "/other"));
        says(&bad, "unknown", "w::b: write of the file /other");
        // Also with a type of what waits: its lines are not of the case.
        let of_b = Found {
            functions: vec!["w::b".into()],
            ..typed(20, "Delete<S>", TO_DELETE)
        };
        let quiet = Step {
            ok: true,
            ..Step::default()
        };
        let early = self::of_b(plain(step(&[SHARED], &[])));
        let types = [types(), vec![of_b]].concat();
        let checked = checked_with(&[early, during(quiet, false)], &types);
        assert_eq!(
            grade_of(&checked, "w::b"),
            "declared",
            "{}",
            list_of(&checked)
        );
    }

    /// A call to the engine of a peer is no item of the function: what waits, or fails, is its
    /// connection to the address.
    #[test]
    fn a_call_to_a_peer_that_waits_or_fails_needs_the_type_of_its_address() {
        const WAIT: &str = r#""during": [{"op": "call", "function": "stock::take", "host": "db", "port": 5432,
            "do": [{"wait": {"ms": 1}}]}]"#;
        const FAIL: &str = r#""fails": [{"op": "call", "function": "stock::take", "host": "db", "port": 5432,
            "error": {"code": "DENIED", "message": ""}}]"#;
        let mut waited = step(&WITH_BRANCH, &[y(), x()]);
        waited.happened.waits = [0].into();
        let mut refused = cut(step(&WITH_BRANCH, &[y(), x()]));
        refused.happened = Happened {
            calls: [0].into(),
            tried_at: refused.happened.tried_at,
            ..Happened::default()
        };
        // With its error it has no run without it: another case shows the function.
        let cases = |written: &Step, keys: &'static str| match keys == FAIL {
            true => vec![plain(good()), with(keys, good(), written.clone())],
            false => vec![with(keys, good(), written.clone())],
        };
        for (keys, written) in [(WAIT, &waited), (FAIL, &refused)] {
            let checked = checked(&cases(written, keys));
            let grade = if keys == FAIL { "unknown" } else { "declared" };
            says(&checked, grade, "a type of db:5432");
            let to_db = [types(), vec![typed(SHARED, "Connect<Db>", TO_CONNECT)]].concat();
            is(&checked_with(&cases(written, keys), &to_db), "confirmed");
            // A call to the engine of the check with the same id says nothing of the peer.
            let mut called = written.clone();
            called.calls = vec!["stock::take".into()];
            let take = Found {
                effect: Some(effect(r#"{"kind": "call", "function": "stock::take"}"#)),
                ..typed(SHARED, "Call<Take>", TO_CONNECT)
            };
            let take = [types(), vec![take]].concat();
            let checked = checked_with(&cases(&called, keys), &take);
            assert_ne!(
                grade_of(&checked, "w::a"),
                "confirmed",
                "{}",
                list_of(&checked)
            );
        }
        // It stays: a client of the worker can keep the connection.
        let later = with(UNLINK, good(), no_delete());
        let kept = [with(WAIT, good(), waited), later];
        says(&checked(&kept), "declared", "a type of db:5432");
    }

    /// The late work of the called function: its own type explains it, and the only ERROR says
    /// what to do. With no type of one of the two it is an ERROR of both.
    #[test]
    fn a_second_call_that_does_not_end_says_why() {
        let with = |did: FileChange| {
            let second = Step {
                files: vec![did],
                ..Step::default()
            };
            let of_b = Found {
                functions: vec!["w::b".into()],
                ..typed(20, "Write<B>", r#"{"kind": "write", "folder": "/b/"}"#)
            };
            checked_with(&[during(second, true)], &[types(), vec![of_b]].concat())
        };
        let checked = with(change("write", "/b/x"));
        let text = "the second call, of w::b, did not end: the worker does not answer while its \
                    call waits. Make this call asynchronous, or choose another moment";
        says(&checked, "unknown", text);
        assert_eq!(checked.error_texts().len(), 1);
        let checked = with(change("write", "/other"));
        for of in ["w::a", "w::b"] {
            says(
                &checked,
                "unknown",
                &format!("{of}: write of the file /other"),
            );
        }
    }

    /// The steps of an entry that the check did not do, as for a call that comes too late.
    #[test]
    fn a_step_of_during_that_was_not_done_is_an_error() {
        let mut one = during(Step::default(), false);
        one.written.second.clear();
        is(&checked(&[one.clone()]), "confirmed");
        one.written.happened.waits.clear();
        let text = "w::a, case `0`: the call of stock::take did not happen, so nothing waited";
        says(&checked(&[one]), "unknown", text);
    }

    /// The error path calls a function that no line of the source names.
    #[test]
    fn a_call_behind_a_fault_is_in_the_list() {
        let written = Step {
            calls: vec!["x::alert".into()],
            ..no_delete()
        };
        let checked = checked(&[with(UNLINK, good(), written)]);
        let list = list_of(&checked);
        assert!(list.contains("x::alert"), "{list}");
    }

    /// The first run of the pair is the one that the grades come from.
    #[test]
    fn a_run_with_a_fault_needs_the_one_without_it() {
        let run = runs_of(&[with(UNLINK, good(), no_delete())]);
        let mut plan = plan_of(&run.runs[0], &types());
        for written in [false, true] {
            plan.written = written;
            let observed = Observed {
                runs: vec![Recorded {
                    function: "w::a".into(),
                    case: "0".into(),
                    with_mocks: false,
                    step: no_delete(),
                }],
                ..Observed::default()
            };
            let result = futures::executor::block_on(check(&plan, &mut Replay::new(observed)));
            assert!(result.is_err());
        }
    }

    /// A second call with a statement that the database cannot explain, or with bytes on a service
    /// that are of no function for sure.
    #[test]
    fn a_second_call_says_what_the_database_does_not_know() {
        let with = |databases: Vec<DbSeen>| {
            let second = Step {
                ok: true,
                databases,
                ..Step::default()
            };
            checked(&[during(second, false)])
        };
        let seen = |engine: &str, complete: bool, unexplained: &[&str]| DbSeen {
            engine: engine.into(),
            host: "db".into(),
            port: 5432,
            complete,
            unexplained: unexplained.iter().map(|text| text.to_string()).collect(),
            ..DbSeen::default()
        };
        is(&with(vec![]), "confirmed");
        is(&with(vec![seen("postgres", true, &[])]), "confirmed");
        for unclear in [
            seen("postgres", false, &["DROP INDEX"]),
            seen("service", false, &["got bytes with no request"]),
        ] {
            says(&with(vec![unclear]), "declared", "db:5432");
        }
    }

    /// The runs that the check does for a file.
    #[test]
    fn a_run_with_a_fault_goes_two_times() {
        let file = format!(
            r#"{{"cases": [{{"function": "w::a", "name": "1"}}],
                "runs": [
                  {{"name": "bad", "env": {{"A": "1"}}, "cases": [
                    {{"function": "w::a", "name": "1"}},
                    {{"function": "w::b", "name": "2"}},
                    {{"function": "w::a", "name": "3", "payload": {{"a": 1}}, {UNLINK}}},
                    {{"function": "w::b", "name": "4"}}]}},
                  {{"name": "last", "cases": [{{"function": "w::a", "name": "1"}}]}}]}}"#
        );
        let all = cases_of(&json(&file), "w").expect("cases");
        let names = |run: &Cases| -> String {
            let names = run.cases.iter().map(|case| case.name.as_str());
            names.collect::<Vec<_>>().join(" ")
        };
        let runs: Vec<_> = all
            .each_run()
            .map(|run| (run.run.as_str(), run.written, names(run)))
            .collect();
        // The cases go function by function: `3` is before `2`.
        let expected = [
            ("default", false, "1"),
            ("bad", false, "1 2 3 4"),
            ("bad", true, "1 3"),
            ("last", false, "1"),
        ];
        assert_eq!(
            runs,
            expected.map(|(run, written, names)| (run, written, names.into()))
        );
        let (clean, written) = (&all.runs[0], &all.runs[1]);
        assert_eq!(clean.test, written.test);
        let (was, is) = (&written.cases[1], &clean.cases[2]);
        assert!(was.breaks() && !was.cleaned && !is.breaks() && is.cleaned);
        assert_eq!((&was.payload, &was.name), (&is.payload, &is.name));
        assert!(!clean.cases[0].cleaned);
        let alone: &Case = &all.cases[0];
        assert!(!alone.breaks());
    }

    /// A call of `w::a` waits while the check calls `w::b` and does not wait for its answer. With no
    /// answer at the end, a case that passes does not hide it.
    #[test]
    fn a_call_with_no_answer_at_the_end_is_an_error() {
        const WAIT: &str = r#""during": [{"op": "call", "function": "stock::take",
            "do": [{"call": {"function": "w::b", "wait": false}}]}]"#;
        let check = |second: Step, did_not_end: bool, waited: bool| {
            let mut written = step(&WITH_BRANCH, &[y(), x()]);
            written.calls = vec!["stock::take".into()];
            if waited {
                written.happened.waits = [0].into();
            }
            written.second = vec![Second {
                function: "w::b".into(),
                step: second,
                did_not_end,
            }];
            checked(&[with(WAIT, good(), written)])
        };
        let answered = || Step {
            ok: true,
            ..Step::default()
        };
        is(&check(answered(), false, true), "confirmed");
        let error = Some(NOT_AT_THE_END.into());
        let checked = check(
            Step {
                error,
                ..Step::default()
            },
            true,
            true,
        );
        let text = "w::a, case `0`: the second call, of w::b, did not end: no answer in 10 s after \
                    the end of the case. Its `call` has `\"wait\": false`: look at what w::b waits for";
        says(&checked, "unknown", text);
        assert_eq!(checked.error_texts().len(), 1);
        let text = "w::a, case `0`: the call of stock::take did not happen, so nothing waited";
        says(&check(answered(), false, false), "unknown", text);
    }
}
