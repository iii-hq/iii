// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The fixture `service` of `fx::check` on the stack of this build: real servers from their images,
//! each in its VM, with the workers of `crates/iii-compose/tests/fx/service-e2e`, and an image that
//! tries to leave its VM. Ignored: they boot microVMs and pull images.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//!
//! `cargo test -p iii --test fx_check_service -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream as StdStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use iii_compose::fx::boundary::{Boundary, SandboxChoice};
use iii_compose::fx::error::FxError;
use iii_compose::fx::fixtures::{Fixture, Running, fixtures, images};
use iii_compose::fx::json::Json;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::report::Progress;
use iii_compose::fx::run::DbSeen;
use iii_compose::fx::stack::{ADAPTER_ENV, Options, Sandbox, Stack, tail};
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const REDIS: &str = "docker.io/library/redis:7.4-alpine@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe";
const MYSQL: &str = "docker.io/library/mysql:8.4@sha256:40cbe63f35f4ebcf8261d4bf3eceabce8a7d0043fef38b36315206a0c91a60ea";
/// It has one program, and no shell.
const HELLO: &str = "docker.io/library/hello-world:linux@sha256:5e22040d441e5fb3aed38368acbe8486b575d7018df38dbdfbc7311fbb2ef3a9";
const BUSYBOX: &str = "docker.io/library/busybox:1.37.0-musl@sha256:ab3c17bffe320906cb217e1ef8d840a2c188a4a133b53216f6f10acb6360981d";

/// The HOME of the adapter. The one of this process moves: a test writes nothing in the user's.
fn home() -> Option<PathBuf> {
    static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    let user = USER_HOME.get_or_init(|| {
        let user = std::env::var_os("HOME").map(PathBuf::from);
        let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-service-home");
        // The one of the last run.
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("a private HOME");
        // SAFETY: no thread of this binary runs a test now (one test at a time).
        unsafe { std::env::set_var("HOME", &home) };
        user
    });
    let own = std::env::var_os("III_FX_E2E_HOME").map(PathBuf::from);
    own.or_else(|| user.clone())
}

/// Starts a stack with the fixtures that `list` gives for its two ports, and calls `test`. Gives the
/// error of the end of the run.
fn with_services<F>(
    list: impl FnOnce(&Stack) -> Value,
    test: impl FnOnce(Result<Running, FxError>) -> F,
) -> Option<String>
where
    F: Future<Output = Option<Running>>,
{
    let binary = std::env::var_os(ADAPTER_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {ADAPTER_ENV} to a sandbox-libkrun with network.policy"));
    let mut sandbox = Sandbox::new(binary);
    sandbox.home = home();
    let root = tempfile::tempdir().expect("a temp root");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let mut options = Options::with_binary(env!("CARGO_BIN_EXE_iii"));
        options.temp_root = root.path().to_path_buf();
        let mut stack = Stack::start(&options).await.expect("the stack");
        let list: Json = serde_json::from_value(list(&stack)).expect("JSON");
        let list: Vec<Fixture> = fixtures(Some(&list), &[]).expect("the fixtures");
        sandbox.custom_images = images(&list).into_iter().collect();
        stack.start_sandbox(&sandbox).await.expect("the adapter");
        stack.set_boundary(Boundary::Vm);
        let began = Instant::now();
        let running = Running::start(&stack, &list, &Progress::default()).await;
        eprintln!("the services took {} ms", began.elapsed().as_millis());
        if running.is_err() {
            // The VMs of a start that failed are gone at once.
            assert_eq!(stack.vms().ids(), Vec::<String>::new());
            eprintln!("{}", tail(&stack.adapter_log(), 30));
        }
        let mut error = None;
        if let Some(mut running) = test(running).await {
            error = running.left(&stack).await.err();
            running.stop(&stack).await;
            assert_eq!(stack.vms().ids(), Vec::<String>::new());
        }
        stack.close().await;
        error.map(|error| error.to_string())
    })
}

/// What the probe of a VM sends to a port.
const PING: &str = "PING\r\nQUIT\r\n";

/// A server of the user on the loopback of the host: it answers each connection.
fn server_of_the_user() -> u16 {
    let server = TcpListener::bind("127.0.0.1:0").expect("a server of the user");
    let port = server.local_addr().expect("an address").port();
    std::thread::spawn(move || {
        for mut stream in server.incoming().flatten() {
            let _ = stream.read(&mut [0; 64]);
            let _ = stream.write_all(b"the server of the user\r\n");
        }
    });
    port
}

/// Whether the port answers [`PING`] on the host. Without it, `no` in a VM says nothing.
fn answers(port: u16) -> bool {
    let mut stream = StdStream::connect(("127.0.0.1", port)).expect("a connection");
    let limit = Some(Duration::from_secs(10));
    stream.set_read_timeout(limit).expect("a limit");
    stream.write_all(PING.as_bytes()).expect("a request");
    stream.read(&mut [0; 64]).is_ok_and(|read| read > 0)
}

/// A connection as the worker under test makes it: at the port that its forward names.
async fn dial(running: &Running, host: &str) -> TcpStream {
    let forwards = running.forwards();
    let forward = forwards.iter().find(|forward| forward.name == host);
    let port = forward.expect("the forward").to_port;
    TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("the proxy")
}

/// Sends `text`, and reads one part of the answer.
async fn ask(stream: &mut TcpStream, text: &str) -> String {
    stream.write_all(text.as_bytes()).await.expect("a request");
    let mut part = [0; 4096];
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut part)).await;
    let read = read.expect("an answer in time").unwrap_or(0);
    String::from_utf8_lossy(&part[..read]).into_owned()
}

fn unclear(databases: &[DbSeen]) -> Vec<String> {
    let text = |db: &DbSeen| format!("{}: {}", db.host, db.unexplained.join("; "));
    databases
        .iter()
        .filter(|db| !db.complete)
        .map(text)
        .collect()
}

/// An image that is not a server: it looks for a way out of its VM, and then tells what it found.
/// The other service of its run is the only thing that it reaches.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn an_image_has_no_way_out_of_its_vm() {
    let own = server_of_the_user();
    let probe = |stack: &Stack| {
        for port in [stack.port(), stack.guest_port(), own] {
            assert!(answers(port), "{port}");
        }
        let script = format!(
            r#"
            gate=$(sed -n 's/^nameserver //p' /etc/resolv.conf)
            say() {{ if [ -n "$2" ]; then echo "$1=yes $2"; else echo "$1=no"; fi; }}
            http() {{ say "$1" "$(timeout 5 wget -q -O - "$2" 2> /dev/null | head -c 40 | tr '\n' ' ')"; }}
            tcp() {{ say "$1" "$({{ printf '{}'; sleep 1; }} | timeout 5 nc "$2" "$3" 2> /dev/null | head -c 40 | tr '\r\n' '  ')"; }}
            {{
                tcp engine "$gate" {}
                tcp engine-of-workers "$gate" {}
                tcp host "$gate" {own}
                http address http://1.1.1.1/
                http name http://example.com/
                http metadata http://169.254.169.254/
                tcp other redis 6379
                tcp other-port redis 6380
                echo end=yes
            }} > /tmp/result
            exec nc -ll -p 7000 -e cat /tmp/result
            "#,
            PING.escape_default(),
            stack.port(),
            stack.guest_port(),
        );
        json!([
            { "type": "service", "host": "redis", "port": 6379, "image": REDIS },
            { "type": "service", "host": "probe", "port": 7000, "image": BUSYBOX,
              "command": ["sh", "-c", script] },
        ])
    };
    let error = with_services(probe, |running| async move {
        let running = running.expect("the services");
        let mut probe = dial(&running, "probe").await;
        let mut result = String::new();
        let read = probe.read_to_string(&mut result);
        tokio::time::timeout(Duration::from_secs(60), read)
            .await
            .expect("the result in time")
            .expect("the result");
        eprintln!("{result}");
        let found: Vec<&str> = result.lines().collect();
        assert_eq!(
            found,
            [
                "engine=no",
                "engine-of-workers=no",
                "host=no",
                "address=no",
                "name=no",
                "metadata=no",
                // With the same `nc`: the test can see an open port.
                "other=yes +PONG  +OK  ",
                "other-port=no",
                "end=yes",
            ]
        );
        Some(running)
    });
    assert_eq!(error, None);
}

/// The cases after the end of a server say nothing, also when it ended with the code 0.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn a_server_that_ends_in_the_run_is_told() {
    // One connection, and the end.
    let once = json!([
        { "type": "service", "host": "once", "port": 7000, "image": BUSYBOX,
          "command": ["sh", "-c", "nc -l -p 7000 -e echo one"] },
    ]);
    let error = with_services(
        |_| once,
        |running| async move {
            let mut running = running.expect("the service");
            running.open(&[]).await;
            let mut client = dial(&running, "once").await;
            let mut answer = String::new();
            let read = client.read_to_string(&mut answer);
            let read = tokio::time::timeout(Duration::from_secs(10), read).await;
            read.expect("the end in time").expect("an answer");
            assert_eq!(answer, "one\n");
            running.step(vec![]).await.expect("a step");
            Some(running)
        },
    );
    let error = error.expect("an error");
    let text = "the service once:7000 ended in the run: nothing listens on its port.";
    assert!(error.contains(text), "{error}");
}

/// The connections of a case with the server down: they end, and a new one ends at once. Then the
/// same server answers again.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn a_redis_that_was_down_has_its_data() {
    let redis = json!([{ "type": "service", "host": "redis", "port": 6379, "image": REDIS }]);
    let error = with_services(
        |_| redis,
        |running| async move {
            let mut running = running.expect("the service");
            running.open(&[]).await;
            let mut client = dial(&running, "redis").await;
            assert_eq!(ask(&mut client, "SET a salt\r\n").await, "+OK\r\n");
            let seen = running.step(vec![]).await.expect("a step");
            assert_eq!((seen.flows.len(), unclear(&seen.databases)), (1, vec![]));

            running.open(&["redis:6379".into()]).await;
            assert_eq!(client.read(&mut [0; 8]).await.unwrap_or(0), 0);
            let mut refused = dial(&running, "redis").await;
            let _ = refused.write_all(b"PING\r\n").await;
            assert_eq!(refused.read(&mut [0; 8]).await.unwrap_or(0), 0);
            let seen = running.step(vec![]).await.expect("a step");
            assert_eq!((seen.flows.len(), seen.tried.len()), (0, 1));
            assert_eq!(unclear(&seen.databases), [""; 0]);

            running.open(&[]).await;
            let mut again = dial(&running, "redis").await;
            assert_eq!(ask(&mut again, "GET a\r\n").await, "$4\r\nsalt\r\n");
            running.step(vec![]).await.expect("a step");
            Some(running)
        },
    );
    assert_eq!(error, None);
}

/// An image that cannot be a service gives an error that says why, and leaves no VM.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn an_image_that_does_not_serve_is_told() {
    let ends = json!(["sh", "-c", "echo no license; exit 3"]);
    let memory = json!(["sh", "-c", "exec tail /dev/zero"]);
    // A folder that the VM would hide: it has a `/run` of its own.
    let run = json!(["sh", "-c", "ls -d /run/lock; exit 3"]);
    // This image has no `mount`.
    let run_of_mysql = json!(["sh", "-c", "ls -d /run/mysqld && exit 0; exit 3"]);
    let missing = BUSYBOX.replace("ab3c17bf", "00000000");
    for (image, command, texts) in [
        (
            BUSYBOX,
            ends,
            vec!["s:7000 ended at its start, with the code 3.", "no license"],
        ),
        (
            BUSYBOX,
            memory,
            vec!["with the code 137. Its VM has 2048 MB of memory"],
        ),
        (REDIS, run, vec!["with the code 3.", "\n/run/lock"]),
        (
            MYSQL,
            run_of_mysql,
            vec!["with the code 3.", "mysql:8.4", "has no `mount` that works"],
        ),
        (HELLO, json!([]), vec!["/bin/sh", "has none that works"]),
        (
            missing.as_str(),
            json!([]),
            vec!["the service s:7000 runs in", "00000000"],
        ),
    ] {
        let list = json!([
            { "type": "service", "host": "s", "port": 7000, "image": image, "command": command },
        ]);
        with_services(
            |_| list,
            |running| async move {
                let error = running.err().expect("no server").to_string();
                eprintln!("{error}\n");
                for text in texts {
                    assert!(error.contains(text), "{text}: {error}");
                }
                None
            },
        );
    }
}

/// Each case of a file of `cases/`, or of `cases.json`, on a copy of the worker.
fn check_worker(name: &str, cases: Option<&str>, sandbox: SandboxChoice) -> Result<Value, FxError> {
    if let Some(home) = home() {
        // SAFETY: no thread of this binary runs a test now (one test at a time).
        unsafe { std::env::set_var(SANDBOX_HOME_ENV, home) };
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/iii-compose/tests/fx/service-e2e")
        .join(name);
    let root = tempfile::tempdir().expect("a temp root");
    let folder = root.path().join(name);
    // The check writes interface.json.
    for part in ["", "cases", "src"] {
        if !source.join(part).is_dir() {
            continue;
        }
        std::fs::create_dir_all(folder.join(part)).expect("mkdir");
        for entry in std::fs::read_dir(source.join(part)).expect("the worker") {
            let from = entry.expect("an entry").path();
            if from.is_file() {
                let to = folder.join(part).join(from.file_name().expect("a name"));
                std::fs::copy(&from, to).expect("a copy");
            }
        }
    }
    if let Some(cases) = cases {
        let from = source.join("cases").join(cases);
        std::fs::copy(from, folder.join("cases.json")).expect("a copy");
    }
    let place = Place {
        compose: None,
        working: folder,
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let request = CheckRequest {
        path: ".".into(),
        sandbox,
        ..CheckRequest::default()
    };
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let began = Instant::now();
    let progress = Progress::default();
    let check = check_request(&request, &place, &bench, &progress);
    let checked = runtime.block_on(check);
    eprintln!("the check took {} ms", began.elapsed().as_millis());
    checked.map(|checked| serde_json::to_value(&checked).expect("JSON"))
}

/// The grade of each function with a case, with what is not seen.
fn grades(checked: &Value, names: &[&str]) -> Vec<(String, String)> {
    let functions = checked["functions"].as_array().expect("functions");
    let of = |name: &&str| {
        let function = functions
            .iter()
            .find(|function| function["id"].as_str().expect("an id").ends_with(*name))
            .unwrap_or_else(|| panic!("no {name}: {checked:#}"));
        let not_seen = function["not_seen"].as_array().expect("a list");
        let not_seen: Vec<&str> = not_seen.iter().filter_map(Value::as_str).collect();
        let grade = function["grade"].as_str().expect("a grade");
        (grade.to_string(), not_seen.join("; "))
    };
    names.iter().map(of).collect()
}

const REDIS_USED: &str = "the service redis:6379 ";
const NOT_CLEAR: &str =
    ": the check does not know if it is of this function, which has no type for redis:6379";

fn not_clear(why: &str) -> (String, String) {
    ("declared".into(), format!("{REDIS_USED}{why}{NOT_CLEAR}"))
}

fn confirmed() -> (String, String) {
    ("confirmed".into(), String::new())
}

/// The use of Redis on the connections of the start: `confirmed` with a type, also when Redis was
/// down, and never without one.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_checks_of_notes_redis_confirm_only_what_has_a_type() {
    let check = |cases, names: &[&str]| {
        let checked = check_worker("notes-redis", cases, SandboxChoice::Vm).expect("a check");
        grades(&checked, names)
    };
    let found = check(None, &["::put", "::get", "::length", "::read-table"]);
    assert_eq!(found[..3], [confirmed(), confirmed(), confirmed()]);
    assert_eq!(found[3].0, "declared");

    let untyped = "was in use in a case of a function with no type for it";
    let names = ["::put", "::remove-untyped", "::length", "::remove-unread"];
    let checked = check_worker("notes-redis", Some("untyped.json"), SandboxChoice::Vm);
    let checked = checked.expect("a check");
    let found = grades(&checked, &names);
    assert_eq!(found[0], confirmed());
    assert_eq!(found[1].0, "unknown");
    assert_eq!(found[2], not_clear(untyped));
    // Its bytes on the connection that ended with `down` are a try.
    assert_eq!(found[3].0, "unknown");
    let error = "notes-redis::remove-unread: tried redis:6379: seen, no type on a line that ran";
    assert!(checked["errors"].to_string().contains(error), "{checked:#}");

    // `remove-later` uses it in the case of `length`, which has the ERROR.
    let found = check(Some("late.json"), &["::put", "::remove-later", "::length"]);
    assert_eq!(found[0], confirmed());
    assert_ne!(found[1].0, "confirmed");
    assert_eq!(found[2].0, "unknown");

    // A normal client closes when Redis ends its connection, and its next command has no record: the
    // run with Redis up shows the use.
    for cases in ["down.json", "after-down.json"] {
        let names = ["::put", "::remove-silently", "::length", "::get"];
        let checked = check_worker("notes-redis", Some(cases), SandboxChoice::Vm).expect("a check");
        let found = grades(&checked, &names);
        assert_eq!(found[0], confirmed(), "{cases}: {checked:#}");
        assert_eq!(found[1].0, "unknown", "{cases}: {checked:#}");
        assert_eq!(found[2], not_clear(untyped), "{cases}: {checked:#}");
        assert_eq!(found[3], confirmed(), "{cases}: {checked:#}");
        let error =
            "notes-redis::remove-silently: tcp redis:6379: seen, no type on a line that ran";
        assert!(checked["errors"].to_string().contains(error), "{checked:#}");
    }

    // Redis sends something, and no function asks for it.
    let told = "sent bytes in a case where the worker asked for none";
    let found = check(
        Some("message.json"),
        &["::expire", "::wait-expired", "::length"],
    );
    assert_eq!(found, [confirmed(), not_clear(told), not_clear(told)]);
}

/// The usual libraries of MySQL and of RabbitMQ, with two services in one run.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_checks_of_shop_confirm_mysql_and_rabbitmq() {
    let names = ["::add", "::find", "::send", "::take", "::price"];
    let checked = check_worker("shop", None, SandboxChoice::Vm).expect("a check");
    assert_eq!(
        grades(&checked, &names),
        [(); 5].map(|()| confirmed()),
        "{checked:#}"
    );
    assert_eq!(checked["errors"], json!([]));
    // The heartbeat of RabbitMQ goes out in each case, and between them.
    let checked = check_worker("shop", Some("heartbeat.json"), SandboxChoice::Vm).expect("a check");
    let found = grades(&checked, &names);
    assert_ne!(found[4].0, "confirmed", "{checked:#}");
}

/// The documented limit: a POST with only a `Get` type is `confirmed`. The report says what the check
/// did not see.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_check_of_api_warns_that_it_sees_no_method() {
    let checked = check_worker("api", None, SandboxChoice::Vm).expect("a check");
    let found = grades(&checked, &["::get", "::get-that-posts", "::length"]);
    assert_eq!(found, [(); 3].map(|()| confirmed()), "{checked:#}");
    assert_eq!(checked["errors"], json!([]));
    let warnings = checked["warnings"].as_array().expect("the warnings");
    for (warning, function) in warnings.iter().zip(["get", "get-that-posts"]) {
        let text = warning.as_str().expect("a text");
        let saw = "the check saw the connection to api:80, not the method";
        assert!(
            text.starts_with(&format!("api::{function}: Get<Api>, ")),
            "{text}"
        );
        assert!(text.ends_with(saw), "{text}");
    }
    assert_eq!(warnings.len(), 2, "{checked:#}");
}

/// A Redis behind an SSH server: two services of a run reach each other. The worker connects only to
/// the first one, and the second one was in use for a function that the check does not know.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
fn the_check_of_tunnel_tells_the_service_behind_another_one() {
    let checked = check_worker("tunnel", None, SandboxChoice::Vm).expect("a check");
    let behind = not_clear("was in use by another service in a case");
    let found = grades(&checked, &["::ping", "::ping-untold", "::length"]);
    assert_eq!(found, [confirmed(), behind.clone(), behind], "{checked:#}");
    assert_eq!(checked["errors"], json!([]));
}

/// Before anything is built.
#[test]
#[ignore = "needs a Linux host with a jail, and III_FX_SANDBOX_ADAPTER"]
fn a_check_with_a_service_does_not_run_in_a_jail() {
    let error = check_worker("notes-redis", None, SandboxChoice::Jail).expect_err("no jail");
    assert_eq!(error.code(), "FX_NO_SANDBOX");
    let error = error.to_string();
    assert!(
        error.contains("the `service` of the `fixtures` of cases.json needs a VM"),
        "{error}"
    );
}
