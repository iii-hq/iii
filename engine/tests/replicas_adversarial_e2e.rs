//! Adversarial end-to-end tests for worker replicas
//! (`worker_name_conflict: share`), over real WebSockets with raw clients.
//!
//! Each test asserts what the feature must do for its users (the contract in
//! docs/next/using-iii/namespaces.mdx, "Run replicas of a worker", and
//! docs/next/reference/engine-protocol.mdx), not what the code happens to do.
//! Each test's comment opens with its case id (E1..E36).
//! Where a test measures instead of asserting, it prints a `MEASURED` line.
//!
//! Cases not expressible with raw clients
//! (E21 redelivery after a death is the queue worker's job, E22 is E11 with
//! another source, E23c/E24 are SDK behaviors, E30 needs the channel
//! endpoints).

mod observe_support;

use observe_support::{
    Client, OBSERVE_V1, OBSERVE_V2, Setup, TestEngine, connect, connect_query, connect_with,
    eventually, in_process, registered, spawn,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use uuid::Uuid;

// ── Engine and replica helpers ──────────────────────────────────────────────

fn share_setup() -> Setup {
    Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "share" })),
        ..Setup::default()
    }
}

async fn engine() -> TestEngine {
    spawn(share_setup()).await
}

fn replicas(t: &TestEngine, function_id: &str) -> usize {
    t.engine.function_replicas("default", function_id)
}

/// Connects a replica named `name`, registers `functions` and waits until it
/// is one of `expected` replicas of each.
async fn add_replica(
    t: &TestEngine,
    name: &str,
    features: &[&str],
    functions: &[&str],
    expected: usize,
) -> Client {
    let mut replica = connect_with(t, name, features).await;
    for function in functions {
        replica.register_function(function).await;
    }
    for function in functions {
        assert!(
            eventually(|| replicas(t, function) == expected).await,
            "{function}: expected {expected} replicas, have {}",
            replicas(t, function)
        );
    }
    replica
}

/// [`add_replica`] with `observe.v2`, registering each function saying it
/// has no match or deliver hook (`delivery_hooks: false`).
async fn add_hookless_replica(
    t: &TestEngine,
    name: &str,
    functions: &[&str],
    expected: usize,
) -> Client {
    let mut replica = connect_with(t, name, OBSERVE_V2).await;
    for function in functions {
        replica
            .register_function_with(json!({
                "type": "registerfunction",
                "id": function,
                "delivery_hooks": false,
            }))
            .await;
    }
    for function in functions {
        assert!(
            eventually(|| replicas(t, function) == expected).await,
            "{function}: expected {expected} replicas, have {}",
            replicas(t, function)
        );
    }
    replica
}

type Latency = Box<dyn Fn(&Value) -> Duration + Send + Sync>;

fn instant() -> Latency {
    Box::new(|_| Duration::ZERO)
}

fn after(ms: u64) -> Latency {
    Box::new(move |_| Duration::from_millis(ms))
}

#[derive(Default)]
struct Shared {
    frames: Mutex<Vec<Value>>,
    replied: AtomicUsize,
    hold: AtomicBool,
}

/// A worker that answers every call it receives, after `latency`, in its own
/// task: many calls can be in flight at once. It records every frame.
struct Auto {
    name: String,
    worker_id: Uuid,
    token: String,
    shared: Arc<Shared>,
    cmd: mpsc::UnboundedSender<Value>,
    wake: Arc<Notify>,
    stop: Arc<Notify>,
    task: JoinHandle<Client>,
}

fn auto(client: Client, latency: Latency) -> Auto {
    let name = client.name.clone();
    let (worker_id, token) = (client.worker_id, client.reattach_token.clone());
    let shared = Arc::new(Shared::default());
    let (cmd, mut cmd_rx) = mpsc::unbounded_channel::<Value>();
    let (wake, stop) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let task = tokio::spawn({
        let (shared, wake, stop, name) = (shared.clone(), wake.clone(), stop.clone(), name.clone());
        async move {
            let mut client = client;
            let mut held: Vec<Value> = Vec::new();
            let mut due: Vec<(tokio::time::Instant, Value)> = Vec::new();
            loop {
                if !shared.hold.load(Ordering::SeqCst) {
                    for h in held.drain(..) {
                        due.push((tokio::time::Instant::now(), h));
                    }
                }
                let now = tokio::time::Instant::now();
                let (ready, later): (Vec<_>, Vec<_>) = due.drain(..).partition(|(t, _)| *t <= now);
                due = later;
                for (_, invoke) in ready {
                    client.reply(&invoke, json!({ "by": name })).await;
                    shared.replied.fetch_add(1, Ordering::SeqCst);
                }
                let next = due.iter().map(|d| d.0).min();
                tokio::select! {
                    frame = client.recv() => {
                        let Some(frame) = frame else { break };
                        shared.frames.lock().unwrap().push(frame.clone());
                        if frame["type"] == "invokefunction" && frame["invocation_id"].is_string() {
                            if shared.hold.load(Ordering::SeqCst) {
                                held.push(frame);
                            } else {
                                let d = latency(&frame);
                                due.push((tokio::time::Instant::now() + d, frame));
                            }
                        }
                    }
                    Some(frame) = cmd_rx.recv() => client.send(frame).await,
                    _ = async {
                        match next {
                            Some(t) => tokio::time::sleep_until(t).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {}
                    _ = wake.notified() => {}
                    _ = stop.notified() => break,
                }
            }
            client
        }
    });
    Auto {
        name,
        worker_id,
        token,
        shared,
        cmd,
        wake,
        stop,
        task,
    }
}

impl Auto {
    fn send(&self, frame: Value) {
        let _ = self.cmd.send(frame);
    }
    fn frames(&self, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
        self.shared
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| pred(f))
            .cloned()
            .collect()
    }
    fn invocations(&self, function_id: &str) -> Vec<Value> {
        self.frames(|f| f["type"] == "invokefunction" && f["function_id"] == function_id)
    }
    fn count(&self, function_id: &str) -> usize {
        self.invocations(function_id).len()
    }
    fn replied(&self) -> usize {
        self.shared.replied.load(Ordering::SeqCst)
    }
    fn hold(&self, on: bool) {
        self.shared.hold.store(on, Ordering::SeqCst);
        self.wake.notify_one();
    }
    async fn wait_frame(&self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(f) = self.frames(&pred).into_iter().next() {
                return f;
            }
            assert!(
                Instant::now() < deadline,
                "{}: no frame `{what}`; received: {}",
                self.name,
                self.frames(|_| true)
                    .iter()
                    .map(|f| format!(
                        "{}:{}:{}",
                        f["type"].as_str().unwrap_or("?"),
                        f["id"].as_str().or(f["function_id"].as_str()).unwrap_or(""),
                        f["state"].as_str().unwrap_or("")
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    /// `observe`, waiting until the observer is active.
    async fn observe_active(&self, frame: Value) {
        let id = frame["id"].as_str().unwrap().to_string();
        let mut frame = frame;
        frame["type"] = json!("observe");
        self.send(frame);
        let idc = id.clone();
        let result = self
            .wait_frame("observeresult", move |f| {
                f["type"] == "observeresult" && f["id"] == idc.as_str()
            })
            .await;
        if result["state"] != "active" {
            assert_eq!(result["state"], "pending", "{id}: {result}");
            let idc = id.clone();
            let changed = self
                .wait_frame("observerstatechanged active", move |f| {
                    f["type"] == "observerstatechanged"
                        && f["id"] == idc.as_str()
                        && f["state"] == "active"
                })
                .await;
            assert_eq!(changed["state"], "active");
        }
    }
    async fn stop(self) -> Client {
        self.stop.notify_one();
        self.task.await.expect("auto task")
    }
    async fn disconnect(self) {
        self.stop().await.disconnect().await;
    }
    /// The connection goes away without a close frame.
    async fn kill(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Waits until `autos` received `expected` calls of `function_id` in total,
/// then a moment more to prove no extra one arrives.
async fn settled_total(autos: &[&Auto], function_id: &str, expected: usize) {
    let total = || autos.iter().map(|a| a.count(function_id)).sum::<usize>();
    let deadline = Instant::now() + Duration::from_secs(10);
    while total() < expected {
        assert!(
            Instant::now() < deadline,
            "{function_id}: {}/{expected} calls arrived",
            total()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(total(), expected, "{function_id}: more calls than expected");
}

/// Collects the `invocationresult`s of `ids` that arrive within `within`.
async fn collect(caller: &mut Client, ids: &[Uuid], within: Duration) -> HashMap<Uuid, Value> {
    let mut got = HashMap::new();
    let deadline = tokio::time::Instant::now() + within;
    while got.len() < ids.len() {
        let Ok(Some(frame)) = tokio::time::timeout_at(deadline, caller.recv()).await else {
            break;
        };
        if frame["type"] == "invocationresult"
            && let Some(id) = frame["invocation_id"]
                .as_str()
                .and_then(|s| s.parse::<Uuid>().ok())
            && ids.contains(&id)
        {
            got.insert(id, frame);
        }
    }
    got
}

fn is_error(result: &Value) -> bool {
    !result["error"].is_null()
}

/// Calls `function_id` `n` times, `pace` apart; returns the invocation ids.
async fn call_n(
    caller: &mut Client,
    function_id: &str,
    n: usize,
    pace: Duration,
    extra: Value,
) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(
            caller
                .call_with(function_id, json!({ "i": i }), extra.clone())
                .await,
        );
        if !pace.is_zero() {
            tokio::time::sleep(pace).await;
        }
    }
    ids
}

/// Sequential calls, each answered before the next: returns how many failed.
async fn call_seq(caller: &mut Client, function_id: &str, n: usize) -> usize {
    let mut failed = 0;
    for i in 0..n {
        let id = caller.call(function_id, json!({ "i": i })).await;
        let answer = caller.result(id).await;
        if is_error(&answer) {
            eprintln!("{function_id}: {answer}");
            failed += 1;
        }
    }
    failed
}

fn observer(id: &str, source: Value, target: &str) -> Value {
    json!({ "id": id, "source": source, "target": { "function_id": target } })
}

fn observer_of(id: &str, source: &str, args: Value, target: &str) -> Value {
    observer(id, json!({ "function_id": source, "args": args }), target)
}

fn added(id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "observeradded" && f["observer"]["id"] == id
}

fn any_added(f: &Value) -> bool {
    f["type"] == "observeradded"
}

fn any_removed(f: &Value) -> bool {
    f["type"] == "observerremoved"
}

fn tick_args() -> Value {
    json!({ "expression": "0 * * * * * *" })
}

/// A provider hosting `function_id` (takes args, like `cron::on-tick`).
async fn provider(t: &TestEngine, name: &str, function_id: &str) -> Client {
    let mut client = connect(t, name, true).await;
    client
        .register_function_with(json!({
            "type": "registerfunction",
            "id": function_id,
            "args_format": { "type": "object" },
        }))
        .await;
    registered(&t.engine, "default", function_id).await;
    client
}

/// One tick of `cron::on-tick`: the call the observers of it activate on.
async fn tick(driver: &mut Client, n: u64) {
    let id = driver.call("cron::on-tick", json!({ "at": n })).await;
    let r = driver.result(id).await;
    assert!(!is_error(&r), "tick {n} failed: {r}");
}

/// A second worker manager on `t`'s engine with `mode` as its
/// `worker_name_conflict`. Returns its port.
async fn listener(t: &TestEngine, mode: &str) -> u16 {
    use iii::workers::traits::Worker as _;
    let mut attempt = 1;
    loop {
        let started = async {
            let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = probe.local_addr()?.port();
            drop(probe);
            let manager = iii::workers::worker::WorkerManager::create(
                t.engine.clone(),
                Some(json!({ "port": port, "host": "127.0.0.1", "worker_name_conflict": mode })),
            )
            .await?;
            let (tx, rx) = tokio::sync::watch::channel(false);
            manager.start_background_tasks(rx, tx).await?;
            anyhow::Ok(port)
        };
        match started.await {
            Ok(port) => return port,
            Err(err) if attempt < 5 => {
                eprintln!("listener did not start ({attempt}): {err:#}");
                attempt += 1;
            }
            Err(err) => panic!("start listener: {err:#}"),
        }
    }
}

/// Connects to `port` as `name` and returns the client without waiting for
/// the name (it may be refused or held).
async fn raw_connect(port: u16, name: &str, features: &[&str]) -> Client {
    let mut client = Client::open(port, name).await;
    client.announce_with(features).await;
    client
}

fn rejected_with(code: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "registrationrejected" && f["code"] == code
}

// ── E1 ──────────────────────────────────────────────────────────────────────

/// E1: 300 calls with three replicas of different speed: nobody starves, and
/// the slow replica takes fewer than each fast one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e01_distribution_favors_the_fast_replica() {
    let t = engine().await;
    let mut set = Vec::new();
    for (n, ms) in [5u64, 5, 60].into_iter().enumerate() {
        let c = add_replica(&t, "api", &[], &["api::work"], n + 1).await;
        set.push(auto(c, after(ms)));
    }
    let mut caller = connect(&t, "caller", true).await;
    let ids = call_n(
        &mut caller,
        "api::work",
        300,
        Duration::from_millis(3),
        json!({}),
    )
    .await;
    let results = collect(&mut caller, &ids, Duration::from_secs(15)).await;
    assert_eq!(results.len(), 300, "calls without a result");
    assert!(results.values().all(|r| !is_error(r)), "a call failed");
    let counts: Vec<usize> = set.iter().map(|a| a.count("api::work")).collect();
    eprintln!("MEASURED e01 calls per replica (5ms, 5ms, 60ms): {counts:?}");
    assert_eq!(counts.iter().sum::<usize>(), 300);
    assert!(
        counts.iter().all(|c| *c > 0),
        "a replica got none: {counts:?}"
    );
    assert!(
        counts[2] < counts[0].min(counts[1]),
        "the slow replica must take fewer calls than each fast one: {counts:?}"
    );
}

// ── E2 ──────────────────────────────────────────────────────────────────────

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A replica whose TCP connection is alive and which never reads again.
struct Frozen {
    _sink: futures_util::stream::SplitSink<Ws, tokio_tungstenite::tungstenite::Message>,
    _stream: futures_util::stream::SplitStream<Ws>,
}

async fn frozen_replica(t: &TestEngine, name: &str, functions: &[&str]) -> Frozen {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/", t.port))
        .await
        .unwrap();
    let (mut sink, mut stream) = ws.split();
    // WorkerRegistered, then nothing more is read.
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap();
    let mut frames = vec![json!({
        "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "test", "version": "0.27.0", "name": name },
        "action": { "type": "void" }
    })];
    frames.extend(
        functions
            .iter()
            .map(|id| json!({ "type": "registerfunction", "id": id })),
    );
    for f in frames {
        sink.send(Message::Text(f.to_string().into()))
            .await
            .unwrap();
    }
    Frozen {
        _sink: sink,
        _stream: stream,
    }
}

/// E2: a frozen replica (TCP alive, not reading) holds the calls it was
/// handed; new calls go around it, nothing deadlocks, and the held calls
/// fail once the engine drops the silent session (`idle_timeout_ms`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e02_a_frozen_replica_is_routed_around() {
    let t = spawn(Setup {
        worker_manager: Some(json!({
            "worker_name_conflict": "share", "idle_timeout_ms": 2000
        })),
        ..Setup::default()
    })
    .await;
    let a = auto(
        add_replica(&t, "api", &[], &["api::work"], 1).await,
        instant(),
    );
    let _frozen = frozen_replica(&t, "api", &["api::work"]).await;
    assert!(
        eventually(|| replicas(&t, "api::work") == 2).await,
        "frozen never joined"
    );
    let b = auto(
        add_replica(&t, "api", &[], &["api::work"], 3).await,
        instant(),
    );
    let mut caller = connect(&t, "caller", true).await;

    let ids = call_n(
        &mut caller,
        "api::work",
        60,
        Duration::from_millis(5),
        json!({}),
    )
    .await;
    let early = collect(&mut caller, &ids, Duration::from_millis(1200)).await;
    let served = early.values().filter(|r| !is_error(r)).count();
    eprintln!("MEASURED e02 served before the idle drop: {served}/60");
    assert!(
        served >= 57,
        "calls were stuck behind the frozen replica: {served}/60 answered"
    );
    // The stuck calls fail when the silent session is dropped.
    let rest = collect(&mut caller, &ids, Duration::from_secs(10)).await;
    let all: Vec<&Value> = rest.values().collect();
    let failed: Vec<&&Value> = all.iter().filter(|r| is_error(r)).collect();
    for r in &failed {
        assert_eq!(r["error"]["code"], "invocation_stopped", "{r}");
    }
    assert!(
        eventually(|| replicas(&t, "api::work") == 2).await,
        "the frozen replica was never dropped"
    );
    assert_eq!(call_seq(&mut caller, "api::work", 10).await, 0);
    assert!(a.count("api::work") + b.count("api::work") >= 57);
}

// ── E3 ──────────────────────────────────────────────────────────────────────

/// E3: a replica dies with calls in flight: those callers get
/// `invocation_stopped`, and the calls never run on another replica.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e03_a_replica_dying_mid_call_fails_its_calls_and_nothing_reruns() {
    let t = engine().await;
    let a = auto(
        add_replica(&t, "api", &[], &["api::work"], 1).await,
        instant(),
    );
    a.hold(true);
    let b = auto(
        add_replica(&t, "api", &[], &["api::work"], 2).await,
        instant(),
    );
    b.hold(true);
    let mut caller = connect(&t, "caller", true).await;
    let ids = call_n(&mut caller, "api::work", 8, Duration::ZERO, json!({})).await;
    settled_total(&[&a, &b], "api::work", 8).await;
    let held_by_a: Vec<String> = a
        .invocations("api::work")
        .iter()
        .map(|f| f["invocation_id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        !held_by_a.is_empty() && held_by_a.len() < 8,
        "{held_by_a:?}"
    );

    a.kill().await;
    b.hold(false);
    let results = collect(&mut caller, &ids, Duration::from_secs(8)).await;
    assert_eq!(results.len(), 8, "a call never got an answer");
    for (id, r) in &results {
        if held_by_a.contains(&id.to_string()) {
            assert_eq!(r["error"]["code"], "invocation_stopped", "{r}");
        } else {
            assert!(!is_error(r), "{r}");
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reran = b
        .invocations("api::work")
        .iter()
        .any(|f| held_by_a.contains(&f["invocation_id"].as_str().unwrap().to_string()));
    assert!(
        !reran,
        "a call the dead replica held ran on another replica"
    );
}

// ── E4, E5 ──────────────────────────────────────────────────────────────────

/// E4: three replicas register the same functions at the same time: one
/// function, three owners, nobody refused, nobody orphaned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e04_concurrent_registration_leaves_no_orphan() {
    let t = engine().await;
    for round in 0..8 {
        let fns: Vec<String> = (0..5).map(|n| format!("api::r{round}f{n}")).collect();
        let mut clients = Vec::new();
        for _ in 0..3 {
            clients.push(connect_with(&t, "api", &[]).await);
        }
        let mut tasks = Vec::new();
        for (k, mut c) in clients.into_iter().enumerate() {
            let mut order = fns.clone();
            order.rotate_left(k);
            tasks.push(tokio::spawn(async move {
                for f in &order {
                    c.register_function(f).await;
                }
                c
            }));
        }
        let mut set = Vec::new();
        for task in tasks {
            set.push(auto(task.await.unwrap(), after(100)));
        }
        for f in &fns {
            assert!(
                eventually(|| replicas(&t, f) == 3).await,
                "round {round}: {f} has {} replicas, expected 3",
                replicas(&t, f)
            );
        }
        for a in &set {
            assert!(
                a.frames(rejected_with("FUNCTION_NAMESPACE_CONFLICT"))
                    .is_empty(),
                "round {round}: a replica was refused"
            );
        }
        let mut caller = connect(&t, "caller", true).await;
        for f in &fns {
            // One function at a time: the load a replica carries is per
            // connection, so three calls of one function spread only when
            // nothing else is in flight.
            let ids = call_n(&mut caller, f, 3, Duration::ZERO, json!({})).await;
            let got = collect(&mut caller, &ids, Duration::from_secs(5)).await;
            assert_eq!(got.len(), 3);
            let counts: Vec<usize> = set.iter().map(|a| a.count(f)).collect();
            assert_eq!(
                counts,
                vec![1, 1, 1],
                "round {round}: {f} not shared by all 3 replicas"
            );
        }
        for a in set {
            a.disconnect().await;
        }
        for f in &fns {
            assert!(
                eventually(|| t.engine.functions.get("default", f).is_none()).await,
                "round {round}: {f} outlived every replica"
            );
        }
    }
}

/// E5: a replica joins while the last one leaves. The function never
/// disappears with a live member, never stays with none, and the churn does
/// not announce a storm of function changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e05_join_while_the_last_leaves() {
    let t = engine().await;
    let mut watcher = connect(&t, "watcher", true).await;
    watcher.register_function("watch::changed").await;
    registered(&t.engine, "default", "watch::changed").await;
    watcher
        .observe_active(observer(
            "watch",
            json!({ "function_id": "engine::on-functions-changed" }),
            "watch::changed",
        ))
        .await;
    let watcher = auto(watcher, instant());
    let rounds = 25;
    for round in 0..rounds {
        let (name, f) = (format!("api{round}"), format!("api{round}::work"));
        let first = add_replica(&t, &name, &[], &[&f], 1).await;
        let (n2, f2) = (name.clone(), f.clone());
        let t2 = t.port;
        let join = tokio::spawn(async move {
            let mut c = Client::open(t2, &n2).await;
            c.announce_with(&[]).await;
            c.register_function(&f2).await;
            c
        });
        first.disconnect().await;
        let second = join.await.unwrap();
        let id = second.worker_id;
        assert!(
            eventually(
                || t.engine.worker_registry.get_worker_name(&id).as_deref() == Some(name.as_str())
            )
            .await,
            "round {round}: the second replica never got its name"
        );
        // The one replica left, not the first on its way out.
        assert!(
            eventually(|| {
                replicas(&t, &f) == 1 && t.engine.function_owner("default", &f) == Some(id)
            })
            .await,
            "round {round}: `{f}` has {} replicas with one live member",
            replicas(&t, &f)
        );
        let second = auto(second, instant());
        let mut caller = connect(&t, "caller", true).await;
        assert_eq!(call_seq(&mut caller, &f, 3).await, 0, "round {round}");
        second.disconnect().await;
        assert!(
            eventually(|| t.engine.functions.get("default", &f).is_none()).await,
            "round {round}: `{f}` stayed with zero members"
        );
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let changes = watcher.count("watch::changed");
    eprintln!("MEASURED e05 functions-changed activations for {rounds} rounds: {changes}");
    assert!(
        changes <= rounds * 4,
        "a storm of function changes: {changes} for {rounds} rounds"
    );
}

// ── E6, E7, E8, E9 ──────────────────────────────────────────────────────────

/// E6: a replica with another description is refused and the first is not
/// affected. When the first leaves, the refused one hosts the function, as
/// it registered it, without registering it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e06_a_different_descriptor_is_refused_and_the_first_is_unaffected() {
    let t = engine().await;
    let first = auto(
        add_replica(&t, "api", &[], &["api::work"], 1).await,
        instant(),
    );
    let mut odd = connect_with(&t, "api", &[]).await;
    odd.register_function_with(json!({
        "type": "registerfunction", "id": "api::work", "metadata": { "v": 2 }
    }))
    .await;
    let refused = odd
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected"
        })
        .await;
    assert_eq!(refused["code"], "FUNCTION_NAMESPACE_CONFLICT");
    let mut caller = connect(&t, "caller", true).await;
    assert_eq!(call_seq(&mut caller, "api::work", 5).await, 0);
    assert_eq!(
        first.count("api::work"),
        5,
        "the first replica takes every call"
    );
    assert!(!odd.has_seen(|f| f["type"] == "invokefunction"));

    first.disconnect().await;
    assert!(
        eventually(|| t
            .engine
            .functions
            .get("default", "api::work")
            .is_some_and(|f| f.metadata == Some(json!({ "v": 2 }))))
        .await,
        "the refused replica never hosted the function"
    );
    assert_eq!(replicas(&t, "api::work"), 1);
    let id = caller.call("api::work", json!({})).await;
    odd.serve("api::work", json!("odd")).await;
    assert_eq!(caller.result(id).await["result"], "odd");
}

fn rbac_setup() -> Setup {
    Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"api::*\")", "match(\"engine::*\")"]
        })),
        ..share_setup()
    }
}

/// E7: the same name under another principal does not join, receives no
/// call of the worker, and cannot take its functions; a session that names
/// no one is nobody's replica.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e07_a_same_name_under_another_principal_is_not_a_replica() {
    let t = spawn(rbac_setup()).await;
    in_process(
        &t.engine,
        "test::auth",
        |input| match input["query_params"]["user"].as_array() {
            Some(user) => json!({ "context": { "user": user } }),
            None => json!({}),
        },
    );
    let mut alice1 = connect_query(&t, "api", true, "user=alice").await;
    alice1.register_function("api::work").await;
    registered(&t.engine, "default", "api::work").await;
    let mut alice2 = connect_query(&t, "api", true, "user=alice").await;
    alice2.register_function("api::work").await;
    assert!(
        eventually(|| replicas(&t, "api::work") == 2).await,
        "the same principal is a replica"
    );

    let mut mallory = Client::open_query(t.port, "api", "user=mallory").await;
    mallory.announce(true).await;
    mallory.register_function("api::work").await;
    let conflict = mallory
        .expect("a refusal for the other principal", |f| {
            f["type"] == "registrationrejected"
        })
        .await;
    assert!(
        conflict["code"] == "WORKER_NAMESPACE_CONFLICT"
            || conflict["code"] == "FUNCTION_NAMESPACE_CONFLICT",
        "{conflict}"
    );
    assert_eq!(replicas(&t, "api::work"), 2, "mallory joined the replicas");

    let mut caller = connect_query(&t, "caller", true, "user=bob").await;
    for _ in 0..6 {
        let id = caller.call("api::work", json!({})).await;
        let served = tokio::select! {
            v = alice1.invoked("api::work") => (0, v),
            v = alice2.invoked("api::work") => (1, v),
        };
        let r = if served.0 == 0 {
            &mut alice1
        } else {
            &mut alice2
        };
        r.reply(&served.1, json!("ok")).await;
        caller.result(id).await;
    }
    assert!(
        !mallory.has_seen(|f| f["type"] == "invokefunction"),
        "a call of the worker reached another principal"
    );

    // Sessions that name no one are not replicas of each other.
    let _svc = connect_query(&t, "svc", true, "").await;
    let mut anon = Client::open_query(t.port, "svc", "").await;
    anon.announce(true).await;
    anon.expect(
        "a name conflict for an anonymous namesake",
        rejected_with("WORKER_NAMESPACE_CONFLICT"),
    )
    .await;
}

async fn connect_ns(t: &TestEngine, name: &str, namespace: &str) -> Client {
    let mut c = Client::open(t.port, name).await;
    c.send(json!({
        "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "test", "version": "0.27.0", "name": name, "namespace": namespace },
        "action": { "type": "void" }
    }))
    .await;
    let id = c.worker_id;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker_name(&id).as_deref() == Some(name)).await
    );
    c
}

/// E8: the same worker name and function in another namespace is another
/// group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e08_another_namespace_is_another_group() {
    let t = spawn(Setup {
        namespace_grace_ms: Some(50),
        ..share_setup()
    })
    .await;
    let mut orders = Vec::new();
    for _ in 0..2 {
        let mut c = connect_ns(&t, "api", "orders").await;
        c.register_function("api::work").await;
        orders.push(auto(c, instant()));
    }
    let mut billing = connect_ns(&t, "api", "billing").await;
    billing.register_function("api::work").await;
    let billing = auto(billing, instant());
    assert!(
        eventually(|| t.engine.function_replicas("orders", "api::work") == 2
            && t.engine.function_replicas("billing", "api::work") == 1)
        .await,
        "orders={} billing={}",
        t.engine.function_replicas("orders", "api::work"),
        t.engine.function_replicas("billing", "api::work")
    );
    assert!(
        billing
            .frames(|f| f["type"] == "registrationrejected")
            .is_empty()
    );
    let mut caller = connect(&t, "caller", true).await;
    for _ in 0..6 {
        let id = caller
            .call_with("api::work", json!({}), json!({ "namespace": "billing" }))
            .await;
        assert!(!is_error(&caller.result(id).await));
    }
    assert_eq!(billing.count("api::work"), 6);
    assert!(
        orders.iter().all(|a| a.count("api::work") == 0),
        "a billing call went to orders"
    );
}

/// E9 / E25 / E34: listeners with other modes do not mix with `share`, and
/// `reject` and `wait` behave as before; the name lease passes to a live
/// replica when its holder leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e09_e34_other_modes_do_not_mix_and_the_name_lease_follows_the_replicas() {
    let t = engine().await;
    let reject_port = listener(&t, "reject").await;
    let wait_port = listener(&t, "wait").await;
    let a = add_replica(&t, "api", &[], &["api::work"], 1).await;
    let b = add_replica(&t, "api", &[], &["api::work"], 2).await;

    // A namesake on a `reject` listener is refused, on `wait` it waits.
    let mut rejected = raw_connect(reject_port, "api", &[]).await;
    rejected
        .expect(
            "WORKER_NAMESPACE_CONFLICT",
            rejected_with("WORKER_NAMESPACE_CONFLICT"),
        )
        .await;
    let mut waiter = raw_connect(wait_port, "api", &[]).await;
    waiter.register_function("api::work").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        replicas(&t, "api::work"),
        2,
        "a `wait` connection joined the replicas"
    );
    assert!(!waiter.has_seen(|f| f["type"] == "registrationrejected"));

    // The holder of the name (a) leaves: the lease passes to b, so the
    // namesakes still do not get the name.
    a.disconnect().await;
    assert!(eventually(|| replicas(&t, "api::work") == 1).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut rejected2 = raw_connect(reject_port, "api", &[]).await;
    rejected2
        .expect(
            "a `reject` namesake is still refused while a replica lives",
            rejected_with("WORKER_NAMESPACE_CONFLICT"),
        )
        .await;
    assert_eq!(
        replicas(&t, "api::work"),
        1,
        "the waiter took the name from a live replica"
    );

    // The last replica leaves: the waiter takes the name and the function.
    b.disconnect().await;
    let mut caller = connect(&t, "caller", true).await;
    assert!(
        eventually(|| t
            .engine
            .worker_registry
            .get_worker_name(&waiter.worker_id)
            .as_deref()
            == Some("api"))
        .await,
        "the waiter never got the name"
    );
    registered(&t.engine, "default", "api::work").await;
    let id = caller.call("api::work", json!({})).await;
    waiter.serve("api::work", json!("waiter")).await;
    assert_eq!(caller.result(id).await["result"], "waiter");

    // A holder on a non-share listener does not accept a share newcomer.
    let mut share_newcomer = Client::open(t.port, "api").await;
    share_newcomer.announce_with(&[]).await;
    share_newcomer
        .expect(
            "a `share` newcomer must not join a `wait` listener's worker",
            rejected_with("WORKER_NAMESPACE_CONFLICT"),
        )
        .await;
}

// ── E10 ─────────────────────────────────────────────────────────────────────

/// E10: a function registered differently is refused to the second replica,
/// without silent routing. A private function joins (changed: its replicas
/// are one worker, and each calls it; before, it had one host).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e10_unshareable_functions_are_refused() {
    let t = engine().await;
    let mut a = connect_with(&t, "api", OBSERVE_V2).await;
    let mut b = connect_with(&t, "api", OBSERVE_V2).await;
    let frames = [
        json!({ "type": "registerfunction", "id": "api::priv", "private": true }),
        json!({ "type": "registerfunction", "id": "api::unobservable", "observable": false }),
        json!({ "type": "registerfunction", "id": "api::typed",
                "args_format": { "type": "object" } }),
    ];
    for frame in &frames {
        a.register_function_with(frame.clone()).await;
        registered(&t.engine, "default", frame["id"].as_str().unwrap()).await;
    }
    // `typed` with another args_format is a different registration.
    let mut other_typed = frames[2].clone();
    other_typed["args_format"] = json!({ "type": "string" });
    // A different registration is refused; the identical ones join.
    b.register_function_with(other_typed.clone()).await;
    let r = b
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected" && f["function_id"] == "api::typed"
        })
        .await;
    assert_eq!(r["code"], "FUNCTION_NAMESPACE_CONFLICT", "{r}");
    assert_eq!(replicas(&t, "api::typed"), 1);
    for frame in &frames {
        b.register_function_with(frame.clone()).await;
        let id = frame["id"].as_str().unwrap();
        assert!(
            eventually(|| replicas(&t, id) == 2).await,
            "an identical registration of `{id}` must join"
        );
    }
}

/// E10 (changed): a function observed as a source, hosted by `observe.v2`
/// replicas that registered it saying they have no match or deliver hook
/// (`delivery_hooks: false`), splits its calls, and the observers
/// see every call; a function of the same worker nobody observes splits;
/// when the host leaves, calls keep being served and the observers fire
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e10_an_observed_function_goes_to_its_host_and_the_others_split() {
    let t = engine().await;
    let fns = ["orders::create", "orders::plain"];
    let r0 = auto(add_hookless_replica(&t, "orders", &fns, 1).await, instant());
    let r1 = auto(add_hookless_replica(&t, "orders", &fns, 2).await, instant());
    let mut alerts = connect(&t, "alerts", true).await;
    alerts.register_function("alerts::big-order").await;
    registered(&t.engine, "default", "alerts::big-order").await;
    alerts
        .observe_active(observer(
            "obs-orders",
            json!({ "function_id": "orders::create" }),
            "alerts::big-order",
        ))
        .await;
    let alerts = auto(alerts, instant());
    let mut caller = connect(&t, "caller", true).await;

    // (a) without hooks, it splits load.
    assert_eq!(call_seq(&mut caller, "orders::create", 10).await, 0);
    assert!(
        r0.count("orders::create") >= 3 && r1.count("orders::create") >= 3,
        "an observed function without hooks must split: {} / {}",
        r0.count("orders::create"),
        r1.count("orders::create")
    );
    settled_total(&[&alerts], "alerts::big-order", 10).await;
    // (b) a function nobody observes splits.
    assert_eq!(call_seq(&mut caller, "orders::plain", 10).await, 0);
    assert!(
        r0.count("orders::plain") >= 3 && r1.count("orders::plain") >= 3,
        "an unobserved function of the same worker must split: {} / {}",
        r0.count("orders::plain"),
        r1.count("orders::plain")
    );
    // (c) the host leaves; the burst right after it is measured.
    r0.kill().await;
    let burst = 10;
    let failed = call_seq(&mut caller, "orders::create", burst).await;
    assert_eq!(failed, 0, "calls were lost when the host left");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let during = alerts.count("alerts::big-order") - 10;
    eprintln!(
        "MEASURED e10 activations delivered in the burst right after the host left: {during}/{burst}"
    );
    assert!(
        eventually(|| t.engine.observers.get("obs-orders").map(|o| o.state())
            == Some(iii::protocol::ObserverState::Active))
        .await,
        "the observer never became active again"
    );
    let before = alerts.count("alerts::big-order");
    assert_eq!(call_seq(&mut caller, "orders::create", 10).await, 0);
    settled_total(&[&alerts], "alerts::big-order", before + 10).await;
    assert!(r1.count("orders::create") >= 10);
}

// ── Shared observers: E11..E20 ──────────────────────────────────────────────

struct Jobs {
    cron: Auto,
    driver: Client,
    set: Vec<Auto>,
}

/// A cron-like provider and `n` replicas of `jobs` observing the same tick,
/// as `tick-0..`.
async fn jobs(t: &TestEngine, n: usize, features: &[&str]) -> Jobs {
    let cron = auto(provider(t, "cron", "cron::on-tick").await, instant());
    let driver = connect(t, "driver", true).await;
    let mut set = Vec::new();
    for k in 0..n {
        let c = add_replica(t, "jobs", features, &["jobs::tick"], k + 1).await;
        let a = auto(c, instant());
        a.observe_active(observer_of(
            &format!("tick-{k}"),
            "cron::on-tick",
            tick_args(),
            "jobs::tick",
        ))
        .await;
        set.push(a);
    }
    Jobs { cron, driver, set }
}

fn sum(set: &[Auto], f: &str) -> usize {
    set.iter().map(|a| a.count(f)).sum()
}

/// E11: three replicas, one observer for the provider; one tick runs once,
/// also after the primary leaves; when all leave the provider hears of the
/// removal, and a new replica takes the observer they left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e11_cron_with_three_replicas() {
    let t = engine().await;
    let Jobs {
        cron,
        mut driver,
        mut set,
    } = jobs(&t, 3, &[]).await;
    cron.wait_frame("observeradded", added("tick-0")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        cron.frames(any_added).len(),
        1,
        "the provider heard of more than one observer"
    );

    tick(&mut driver, 1).await;
    settled_total(&set.iter().collect::<Vec<_>>(), "jobs::tick", 1).await;

    set.remove(0).disconnect().await;
    assert!(eventually(|| replicas(&t, "jobs::tick") == 2).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        cron.frames(any_removed).is_empty(),
        "the primary leaving removed the observer"
    );
    assert_eq!(cron.frames(any_added).len(), 1);
    let base = sum(&set, "jobs::tick");
    tick(&mut driver, 2).await;
    settled_total(&set.iter().collect::<Vec<_>>(), "jobs::tick", base + 1).await;

    for a in set.drain(..) {
        a.disconnect().await;
    }
    let gone = cron.wait_frame("observerremoved", any_removed).await;
    assert_eq!(gone["id"], "tick-0");

    let back = auto(
        add_replica(&t, "jobs", &[], &["jobs::tick"], 1).await,
        instant(),
    );
    back.observe_active(observer_of(
        "tick-new",
        "cron::on-tick",
        tick_args(),
        "jobs::tick",
    ))
    .await;
    assert!(eventually(|| cron.frames(any_added).len() == 2).await);
    assert_eq!(
        cron.frames(any_added)[1]["observer"]["id"],
        "tick-0",
        "an observer of its own"
    );
    tick(&mut driver, 3).await;
    settled_total(&[&back], "jobs::tick", 1).await;
}

/// E12: specs that differ in any way stay separate observers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e12_nearly_equal_specs_do_not_merge() {
    let http = |m: &str| json!({ "method": m, "path": "/x" });
    let queue = |g: &str| json!({ "topic": "t", "group": g });
    let with_filters = |v: u64| {
        let mut f = observer_of("x", "p::on", json!({}), "jobs::tick");
        f["source"]["filters"] = json!({ "input.n": { "$gte": v } });
        f
    };
    let with_capture = |c: &[&str]| {
        let mut f = observer_of("x", "p::on", json!({}), "jobs::tick");
        f["source"]["capture"] = json!(c);
        f
    };
    let with_meta = |m: u64| {
        let mut f = observer_of("x", "p::on", json!({}), "jobs::tick");
        f["metadata"] = json!({ "m": m });
        f
    };
    let variants: Vec<(&str, Value, Value)> = vec![
        (
            "method",
            observer_of("x", "p::on", http("GET"), "jobs::tick"),
            observer_of("x", "p::on", http("POST"), "jobs::tick"),
        ),
        (
            "expression",
            observer_of(
                "x",
                "p::on",
                json!({"expression": "0 * * * * * *"}),
                "jobs::tick",
            ),
            observer_of(
                "x",
                "p::on",
                json!({"expression": "0 0 * * * * *"}),
                "jobs::tick",
            ),
        ),
        (
            "queue group",
            observer_of("x", "p::on", queue("g1"), "jobs::tick"),
            observer_of("x", "p::on", queue("g2"), "jobs::tick"),
        ),
        (
            "target",
            observer_of("x", "p::on", json!({}), "jobs::tick"),
            observer_of("x", "p::on", json!({}), "jobs::other"),
        ),
        ("filters", with_filters(1), with_filters(2)),
        (
            "capture",
            with_capture(&["input"]),
            with_capture(&["input", "output"]),
        ),
        ("metadata", with_meta(1), with_meta(2)),
    ];
    for (what, mut a, mut b) in variants {
        let t = engine().await;
        let mut p = provider(&t, "p", "p::on").await;
        a["id"] = json!("obs-a");
        b["id"] = json!("obs-b");
        let mut r0 = add_replica(&t, "jobs", &[], &["jobs::tick", "jobs::other"], 1).await;
        let mut r1 = add_replica(&t, "jobs", &[], &["jobs::tick", "jobs::other"], 2).await;
        r0.observe_active(a).await;
        r1.observe_active(b).await;
        p.expect("both observers (a)", added("obs-a")).await;
        let both = tokio::time::timeout(
            Duration::from_secs(2),
            p.expect("both observers (b)", added("obs-b")),
        )
        .await;
        assert!(
            both.is_ok(),
            "{what}: specs that differ in {what} were merged into one observer"
        );
    }
}

/// E13: another worker name with an identical spec does not merge: the tick
/// runs once per worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e13_another_worker_with_the_same_spec_does_not_merge() {
    let t = engine().await;
    let cron = auto(provider(&t, "cron", "cron::on-tick").await, instant());
    let mut driver = connect(&t, "driver", true).await;
    let a = auto(
        add_replica(&t, "jobs", &[], &["jobs::tick"], 1).await,
        instant(),
    );
    let b = auto(
        add_replica(&t, "jobs2", &[], &["jobs::tick2"], 1).await,
        instant(),
    );
    a.observe_active(observer_of(
        "tick-a",
        "cron::on-tick",
        tick_args(),
        "jobs::tick",
    ))
    .await;
    b.observe_active(observer_of(
        "tick-b",
        "cron::on-tick",
        tick_args(),
        "jobs::tick2",
    ))
    .await;
    cron.wait_frame("add a", added("tick-a")).await;
    cron.wait_frame("add b", added("tick-b")).await;
    tick(&mut driver, 1).await;
    settled_total(&[&a], "jobs::tick", 1).await;
    settled_total(&[&b], "jobs::tick2", 1).await;
}

/// One replica (`leaver`) unobserves a shared tick, then the provider goes
/// away: the provider heard nothing of the unobserve, and only the replica
/// that still observes hears the state, under its own id.
async fn unobserve_then_lose_the_provider(leaver: usize) {
    let t = engine().await;
    let Jobs { cron, set, .. } = jobs(&t, 2, &[]).await;
    cron.wait_frame("added", added("tick-0")).await;
    let (gone, stays) = (format!("tick-{leaver}"), format!("tick-{}", 1 - leaver));
    set[leaver].send(json!({ "type": "unobserve", "id": gone }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        cron.frames(any_removed).is_empty(),
        "the provider heard of an unobserve"
    );
    cron.disconnect().await;
    let want = stays.clone();
    set[1 - leaver]
        .wait_frame("the replica that stays hears its own id", move |f| {
            f["type"] == "observerstatechanged"
                && f["id"] == want.as_str()
                && f["state"] == "pending"
        })
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let stale =
        set[1 - leaver].frames(|f| f["type"] == "observerstatechanged" && f["id"] == gone.as_str());
    assert!(
        stale.is_empty(),
        "the replica that stays heard the state under the id `{gone}` of the replica that unobserved"
    );
    assert!(
        set[leaver]
            .frames(|f| f["type"] == "observerstatechanged"
                && f["id"] == gone.as_str()
                && f["state"] == "pending")
            .is_empty(),
        "a replica that unobserved still hears the observer's state"
    );
}

/// E14: the replica that unobserves is the one whose id the engine kept for
/// the shared observer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e14a_unobserve_by_the_first_replica() {
    unobserve_then_lose_the_provider(0).await;
}

/// E14: the replica that unobserves joined the observer under an alias.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e14b_unobserve_by_a_later_replica() {
    unobserve_then_lose_the_provider(1).await;
}

/// E15: a pod swap under 100+ HTTP requests in flight: the old replica
/// drains and leaves, no activation is lost, the provider hears of no
/// remove/add.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e15_a_pod_swap_under_http_load_loses_nothing() {
    let t = engine().await;
    let http = auto(provider(&t, "http", "http::on-request").await, instant());
    let route = json!({ "method": "GET", "path": "/hello" });
    let a = auto(
        add_replica(&t, "api", &[], &["api::hello"], 1).await,
        after(40),
    );
    let b = auto(
        add_replica(&t, "api", &[], &["api::hello"], 2).await,
        after(40),
    );
    a.observe_active(observer_of(
        "route-a",
        "http::on-request",
        route.clone(),
        "api::hello",
    ))
    .await;
    b.observe_active(observer_of(
        "route-b",
        "http::on-request",
        route,
        "api::hello",
    ))
    .await;
    http.wait_frame("route added", added("route-a")).await;
    let mut caller = connect(&t, "caller", true).await;
    let total = 120;
    let sender = tokio::spawn(async move {
        let ids = call_n(
            &mut caller,
            "http::on-request",
            total,
            Duration::from_millis(5),
            json!({}),
        )
        .await;
        (caller, ids)
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    // Drain: unregister, wait for its calls, then leave.
    a.send(json!({ "type": "unregisterfunction", "id": "api::hello" }));
    assert!(eventually(|| replicas(&t, "api::hello") == 1).await);
    let deadline = Instant::now() + Duration::from_secs(5);
    while a.replied() < a.count("api::hello") {
        assert!(
            Instant::now() < deadline,
            "the draining replica never finished its calls"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let a_count = a.count("api::hello");
    a.disconnect().await;
    let (mut caller, ids) = sender.await.unwrap();
    let results = collect(&mut caller, &ids, Duration::from_secs(10)).await;
    assert_eq!(results.len(), total);
    assert!(results.values().all(|r| !is_error(r)), "a request failed");
    settled_total(&[&b], "api::hello", total - a_count).await;
    assert!(
        http.frames(any_removed).is_empty(),
        "the route left the provider"
    );
    assert_eq!(
        http.frames(any_added).len(),
        1,
        "the provider got another route"
    );
}

/// E16: `max_in_flight` counts once per replica: three replicas of 64 take
/// 192 activations at once; when one leaves the others keep what they hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e16_max_in_flight_grows_with_the_owners() {
    let t = engine().await;
    let cron = auto(provider(&t, "cron", "cron::on-tick").await, instant());
    let mut set = Vec::new();
    for k in 0..3 {
        let c = add_replica(&t, "jobs", &[], &["jobs::tick"], k + 1).await;
        let a = auto(c, instant());
        a.hold(true);
        let mut f = observer_of(
            &format!("tick-{k}"),
            "cron::on-tick",
            json!({}),
            "jobs::tick",
        );
        f["max_in_flight"] = json!(64);
        a.observe_active(f).await;
        set.push(a);
    }
    let _ = &cron;
    let mut driver = connect(&t, "driver", true).await;
    let ids = call_n(&mut driver, "cron::on-tick", 192, Duration::ZERO, json!({})).await;
    let refs: Vec<&Auto> = set.iter().collect();
    let results = collect(&mut driver, &ids, Duration::from_secs(10)).await;
    assert_eq!(results.len(), 192);
    let deadline = Instant::now() + Duration::from_secs(10);
    while refs.iter().map(|a| a.count("jobs::tick")).sum::<usize>() < 192 {
        assert!(
            Instant::now() < deadline,
            "only {:?} of 192 concurrent activations reached the replicas (OVERFLOW?)",
            refs.iter()
                .map(|a| a.count("jobs::tick"))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // One owner leaves: the limit shrinks, the others' held calls survive.
    let c = set.pop().unwrap();
    c.disconnect().await;
    assert!(eventually(|| replicas(&t, "jobs::tick") == 2).await);
    for a in &set {
        a.hold(false);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        t.engine.observers.get("tick-0").map(|o| o.state())
            == Some(iii::protocol::ObserverState::Active),
        "the shared observer did not survive an owner leaving"
    );
    let before = sum(&set, "jobs::tick");
    tick(&mut driver, 1).await;
    settled_total(&set.iter().collect::<Vec<_>>(), "jobs::tick", before + 1).await;
}

/// E17: an observer of an engine-hosted source reaches each replica that made
/// it, and only that one, once per change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e17_engine_sources_activate_each_replica_once() {
    let t = engine().await;
    let mut set = Vec::new();
    for k in 0..3 {
        let c = add_replica(&t, "api", OBSERVE_V2, &["api::changed"], k + 1).await;
        let a = auto(c, instant());
        a.observe_active(observer(
            &format!("chg-{k}"),
            json!({ "function_id": "engine::on-functions-changed" }),
            "api::changed",
        ))
        .await;
        set.push(a);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let base: Vec<usize> = set.iter().map(|a| a.count("api::changed")).collect();
    for n in 0..3 {
        let mut late = connect(&t, &format!("late{n}"), true).await;
        late.register_function(&format!("late{n}::f")).await;
        registered(&t.engine, "default", &format!("late{n}::f")).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        eventually(|| set
            .iter()
            .zip(&base)
            .all(|(a, b)| a.count("api::changed") > *b))
        .await,
        "a replica heard of no change"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let counts: Vec<usize> = set
        .iter()
        .zip(&base)
        .map(|(a, b)| a.count("api::changed") - b)
        .collect();
    assert!(
        counts.iter().all(|c| *c == counts[0]),
        "uneven activations: {counts:?}"
    );
    for (k, a) in set.iter().enumerate() {
        for f in a.invocations("api::changed") {
            assert_eq!(
                f["activation"]["observer_id"],
                format!("chg-{k}"),
                "replica {k} got another's activation"
            );
        }
    }
}

/// E18 (+E21 spread): each call of a replicated, observed function gives
/// exactly one activation whatever replica answered; a shared observer's
/// activations are spread across its replicas.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e18_one_activation_per_call_and_activations_spread() {
    let t = engine().await;
    let r0 = auto(
        add_replica(&t, "orders", &[], &["orders::create"], 1).await,
        instant(),
    );
    let r1 = auto(
        add_replica(&t, "orders", &[], &["orders::create"], 2).await,
        instant(),
    );
    let mut alerts = connect(&t, "alerts", true).await;
    alerts.register_function("alerts::big-order").await;
    registered(&t.engine, "default", "alerts::big-order").await;
    alerts
        .observe_active(observer(
            "obs",
            json!({ "function_id": "orders::create" }),
            "alerts::big-order",
        ))
        .await;
    let alerts = auto(alerts, instant());
    let mut caller = connect(&t, "caller", true).await;
    assert_eq!(call_seq(&mut caller, "orders::create", 40).await, 0);
    settled_total(&[&alerts], "alerts::big-order", 40).await;
    assert!(r0.count("orders::create") >= 10 && r1.count("orders::create") >= 10);

    let Jobs {
        mut driver, set, ..
    } = jobs(&t, 3, &[]).await;
    for n in 0..30 {
        tick(&mut driver, n).await;
    }
    settled_total(&set.iter().collect::<Vec<_>>(), "jobs::tick", 30).await;
    let counts: Vec<usize> = set.iter().map(|a| a.count("jobs::tick")).collect();
    assert!(
        counts.iter().all(|c| *c >= 5),
        "activations not spread: {counts:?}"
    );
}

/// E19: the primary owner of a shared observer leaves under traffic: the
/// observer stays active, nothing is lost for the replicas that remain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e19_primary_swap_mid_traffic() {
    let t = engine().await;
    let Jobs {
        cron,
        mut driver,
        mut set,
    } = jobs(&t, 3, OBSERVE_V2).await;
    for n in 0..20 {
        tick(&mut driver, n).await;
    }
    settled_total(&set.iter().collect::<Vec<_>>(), "jobs::tick", 20).await;
    let first = set.remove(0);
    let lost_before = first.count("jobs::tick");
    first.kill().await;
    for n in 20..40 {
        tick(&mut driver, n).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = sum(&set, "jobs::tick");
    eprintln!(
        "MEASURED e19 activations during the swap: {}/20",
        got - (20 - lost_before)
    );
    assert_eq!(
        got,
        20 - lost_before + 20,
        "ticks were lost around the primary's leaving"
    );
    assert!(
        cron.frames(any_removed).is_empty(),
        "the provider heard of a removal"
    );
    assert!(
        t.engine.observers.get("tick-0").map(|o| o.state())
            == Some(iii::protocol::ObserverState::Active),
        "the observer is not active after the primary left"
    );
}

/// A co-owner of a shared tick leaves and comes back (`reattach`) within the
/// grace period; `replay` says whether it replays its `observe`, as the SDKs
/// do. Returns the provider, the driver, the reattached replica and the
/// replica that stayed.
async fn co_owner_returns(t: &TestEngine, replay: bool) -> (Auto, Client, Auto, Auto) {
    let Jobs {
        cron,
        driver,
        mut set,
    } = jobs(t, 2, &[]).await;
    cron.wait_frame("added", added("tick-0")).await;
    let b = set.pop().unwrap();
    let a = set.pop().unwrap();
    let (prev, token) = (b.worker_id, b.token.clone());
    b.disconnect().await;
    assert!(eventually(|| t.engine.worker_registry.get_worker(&prev).is_none()).await);
    let mut b2 = Client::connect_with(t.port, "jobs", false, Some((prev, token))).await;
    let id = b2.worker_id;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker_name(&id).as_deref() == Some("jobs"))
            .await
    );
    b2.register_function("jobs::tick").await;
    assert!(eventually(|| replicas(t, "jobs::tick") == 2).await);
    let b2 = auto(b2, instant());
    if replay {
        b2.observe_active(observer_of(
            "tick-1",
            "cron::on-tick",
            tick_args(),
            "jobs::tick",
        ))
        .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    (cron, driver, b2, a)
}

/// A share engine whose observers outlive their owners 300 ms.
async fn short_grace_engine() -> TestEngine {
    spawn(Setup {
        observers: iii::observer::ObserversConfig {
            observer_grace_ms: 300,
            ..Default::default()
        },
        ..share_setup()
    })
    .await
}

/// E20: a co-owner reconnects within the grace and replays its observer: no
/// duplicate observer, no orphaned alias; the observer survives the other
/// owner leaving, and goes with the last one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e20_reattach_of_a_co_owner_within_the_grace_keeps_one_observer() {
    let t = short_grace_engine().await;
    let (cron, mut driver, b2, a) = co_owner_returns(&t, true).await;
    assert_eq!(
        cron.frames(any_added).len(),
        1,
        "a duplicate observer reached the provider"
    );
    assert!(cron.frames(any_removed).is_empty());
    tick(&mut driver, 1).await;
    settled_total(&[&a, &b2], "jobs::tick", 1).await;
    a.disconnect().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        cron.frames(any_removed).is_empty(),
        "the observer was lost with its first owner"
    );
    tick(&mut driver, 2).await;
    settled_total(&[&b2], "jobs::tick", 1).await;
    b2.disconnect().await;
    cron.wait_frame("removed once the last owner left", any_removed)
        .await;
    assert!(
        eventually(|| t.engine.observers.get("tick-0").is_none()
            && t.engine.observers.get("tick-1").is_none())
        .await,
        "an alias outlived the observer"
    );
}

/// E20 (contract): "a `Reattach` takes the previous connection's observers":
/// a co-owner that comes back without replaying its `observe` still owns its
/// share, so the observer survives the other owner leaving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e20b_a_reattach_without_replay_takes_the_co_owned_observer() {
    let t = engine().await;
    let (cron, mut driver, b2, a) = co_owner_returns(&t, false).await;
    assert_eq!(cron.frames(any_added).len(), 1);
    a.disconnect().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        cron.frames(any_removed).is_empty(),
        "the reattached co-owner did not get the previous connection's observer"
    );
    tick(&mut driver, 2).await;
    settled_total(&[&b2], "jobs::tick", 1).await;
}

/// E5 (scale-down of several pods at once): two replicas that share an
/// observer disconnect at the same moment. The provider must hear that the
/// observer is gone; an observer left active with no owner would keep its
/// route or schedule alive for nobody. (A trimmed E11.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e05b_the_last_replicas_leaving_together_remove_the_observer() {
    let t = engine().await;
    let cron = auto(provider(&t, "cron", "cron::on-tick").await, instant());
    let rounds = 20;
    let mut orphaned = Vec::new();
    for round in 0..rounds {
        let args = json!({ "expression": format!("{round} * * * * * *") });
        let mut set = Vec::new();
        for k in 0..3 {
            let c = add_replica(
                &t,
                &format!("jobs{round}"),
                &[],
                &["jobs::tick"],
                1.max(k + 1),
            )
            .await;
            let a = auto(c, instant());
            a.observe_active(observer_of(
                &format!("r{round}-{k}"),
                "cron::on-tick",
                args.clone(),
                "jobs::tick",
            ))
            .await;
            set.push(a);
        }
        let id = format!("r{round}-0");
        let idc = id.clone();
        cron.wait_frame("added", move |f| {
            f["type"] == "observeradded" && f["observer"]["id"] == idc.as_str()
        })
        .await;
        // The primary goes first, then the last two together.
        set.remove(0).disconnect().await;
        assert!(eventually(|| replicas(&t, "jobs::tick") == 2).await);
        let tasks: Vec<_> = set
            .into_iter()
            .map(|a| tokio::spawn(a.disconnect()))
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert!(eventually(|| replicas(&t, "jobs::tick") == 0).await);
        let seen = {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if !cron
                    .frames(|f| f["type"] == "observerremoved" && f["id"] == id.as_str())
                    .is_empty()
                {
                    break true;
                }
                if Instant::now() > deadline {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if !seen {
            orphaned.push((
                round,
                t.engine
                    .observers
                    .get(&id)
                    .map(|o| format!("{:?}", o.state())),
            ));
        }
    }
    assert!(
        orphaned.is_empty(),
        "in {} of {rounds} rounds the provider never heard the observer was gone (rounds {orphaned:?}); \
         the observer is left in the state shown, with no owner, and its provider was not told",
        orphaned.len()
    );
}

/// E27: void calls are spread, not sent all to one replica.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e27_void_calls_are_distributed() {
    let t = engine().await;
    let a = auto(
        add_replica(&t, "api", &[], &["api::fire"], 1).await,
        instant(),
    );
    let b = auto(
        add_replica(&t, "api", &[], &["api::fire"], 2).await,
        instant(),
    );
    let mut caller = connect(&t, "caller", true).await;
    for i in 0..60 {
        caller
            .call_with(
                "api::fire",
                json!({ "i": i }),
                json!({ "action": { "type": "void" } }),
            )
            .await;
    }
    settled_total(&[&a, &b], "api::fire", 60).await;
    let (x, y) = (a.count("api::fire"), b.count("api::fire"));
    assert!(x >= 15 && y >= 15, "void calls were not spread: {x} / {y}");
}

/// E28: partial overlap: the shared function shares, the other has one owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e28_partial_overlap() {
    let t = engine().await;
    let x = auto(
        add_replica(&t, "api", &[], &["api::a", "api::b"], 1).await,
        instant(),
    );
    let y = auto(add_replica(&t, "api", &[], &["api::a"], 2).await, instant());
    assert_eq!(replicas(&t, "api::b"), 1);
    let mut caller = connect(&t, "caller", true).await;
    assert_eq!(call_seq(&mut caller, "api::a", 10).await, 0);
    assert_eq!(call_seq(&mut caller, "api::b", 10).await, 0);
    assert!(
        x.count("api::a") >= 3 && y.count("api::a") >= 3,
        "{} / {}",
        x.count("api::a"),
        y.count("api::a")
    );
    assert_eq!((x.count("api::b"), y.count("api::b")), (10, 0));
    y.disconnect().await;
    assert!(eventually(|| replicas(&t, "api::a") == 1).await);
    assert!(t.engine.functions.get("default", "api::b").is_some());
}

/// E29: a replica calling its own shared function gets it routed, and the
/// replicas that joined later got no `functionregistered` of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e29_a_replica_calling_its_own_function() {
    let t = engine().await;
    let a = auto(
        add_replica(&t, "api", OBSERVE_V1, &["api::work"], 1).await,
        instant(),
    );
    let b = auto(
        add_replica(&t, "api", OBSERVE_V1, &["api::work"], 2).await,
        instant(),
    );
    assert!(
        b.frames(|f| f["type"] == "functionregistered").is_empty(),
        "a later replica got a functionregistered (it would run the function locally)"
    );
    for (caller, label) in [(&a, "a"), (&b, "b")] {
        let mut ids = Vec::new();
        for _ in 0..10 {
            let id = Uuid::new_v4();
            caller.send(json!({
                "type": "invokefunction", "invocation_id": id.to_string(),
                "function_id": "api::work", "data": {}
            }));
            ids.push(id.to_string());
        }
        for id in ids {
            let r = caller
                .wait_frame("result", |f| {
                    f["type"] == "invocationresult" && f["invocation_id"] == id.as_str()
                })
                .await;
            assert!(!is_error(&r), "{label}: {r}");
        }
    }
    assert!(
        a.count("api::work") >= 5 && b.count("api::work") >= 5,
        "{} / {}",
        a.count("api::work"),
        b.count("api::work")
    );
}

/// E32: `max_per_connection`: the replica that holds its limit and takes
/// over a shared observer. Measures; asserts only that nothing it owned is
/// dropped and nobody hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e32_max_per_connection_on_a_takeover() {
    let t = spawn(Setup {
        observers: iii::observer::ObserversConfig {
            max_per_connection: 2,
            ..Default::default()
        },
        ..share_setup()
    })
    .await;
    let _cron = auto(provider(&t, "cron", "cron::on-tick").await, instant());
    let fns = ["jobs::s1", "jobs::s2", "jobs::s3", "jobs::s4"];
    let a = auto(add_replica(&t, "jobs", &[], &fns, 1).await, instant());
    let b = auto(add_replica(&t, "jobs", &[], &fns, 2).await, instant());
    let spec = |id: &str, n: u32, target: &str| {
        observer_of(
            id,
            "cron::on-tick",
            json!({ "expression": format!("{n} * * * * * *") }),
            target,
        )
    };
    a.observe_active(spec("a1", 1, "jobs::s1")).await;
    a.observe_active(spec("a2", 2, "jobs::s2")).await;
    b.observe_active(spec("b3", 3, "jobs::s3")).await;
    b.observe_active(spec("b4", 4, "jobs::s4")).await;
    // b is at its limit and joins a's observer.
    let mut join = spec("b1", 1, "jobs::s1");
    join["type"] = json!("observe");
    b.send(join);
    let answer = b
        .wait_frame("observeresult", |f| {
            f["type"] == "observeresult" && f["id"] == "b1"
        })
        .await;
    eprintln!("MEASURED e32 b (2 own observers, limit 2) joining a shared one: {answer}");
    a.disconnect().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let active = |id: &str| {
        t.engine.observers.get(id).map(|o| o.state()) == Some(iii::protocol::ObserverState::Active)
    };
    eprintln!(
        "MEASURED e32 after the takeover: a1={} b1={} b3={} b4={}",
        active("a1"),
        active("b1"),
        active("b3"),
        active("b4")
    );
    assert!(
        active("b3") && active("b4"),
        "the takeover dropped an observer b already owned"
    );
}

/// E33: both co-owners return after the shared observer was discarded: it is
/// added again once, and a tick runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e33_co_owners_return_after_the_observer_was_discarded() {
    let t = spawn(Setup {
        observers: iii::observer::ObserversConfig {
            observer_grace_ms: 300,
            ..Default::default()
        },
        ..share_setup()
    })
    .await;
    let Jobs {
        cron,
        mut driver,
        mut set,
    } = jobs(&t, 2, &[]).await;
    cron.wait_frame("added", added("tick-0")).await;
    let b = set.pop().unwrap();
    let a = set.pop().unwrap();
    let (prev, token) = (b.worker_id, b.token.clone());
    a.disconnect().await;
    b.disconnect().await;
    cron.wait_frame("removed after the grace", any_removed)
        .await;
    assert!(eventually(|| t.engine.observers.get("tick-0").is_none()).await);

    let mut b2 = Client::connect_with(t.port, "jobs", false, Some((prev, token))).await;
    let id = b2.worker_id;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker_name(&id).as_deref() == Some("jobs"))
            .await
    );
    b2.register_function("jobs::tick").await;
    assert!(eventually(|| replicas(&t, "jobs::tick") == 1).await);
    let b2 = auto(b2, instant());
    b2.observe_active(observer_of(
        "tick-1",
        "cron::on-tick",
        tick_args(),
        "jobs::tick",
    ))
    .await;
    let a2 = auto(
        add_replica(&t, "jobs", &[], &["jobs::tick"], 2).await,
        instant(),
    );
    a2.observe_active(observer_of(
        "tick-0",
        "cron::on-tick",
        tick_args(),
        "jobs::tick",
    ))
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        cron.frames(any_added).len(),
        2,
        "one add before, one after, never a third"
    );
    tick(&mut driver, 1).await;
    settled_total(&[&b2, &a2], "jobs::tick", 1).await;
}

/// E35: 50 replicas observe at once while calls flow: no deadlock, bounded
/// latency.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e35_fifty_replicas_observe_at_once_while_calls_flow() {
    let t = engine().await;
    let cron = auto(provider(&t, "cron", "cron::on-tick").await, instant());
    let mut set = Vec::new();
    for k in 0..50 {
        let c = add_replica(&t, "jobs", &[], &["jobs::tick", "jobs::echo"], k + 1).await;
        set.push(auto(c, instant()));
    }
    let mut caller = connect(&t, "caller", true).await;
    let start = Instant::now();
    let observing = set
        .iter()
        .enumerate()
        .map(|(k, a)| {
            a.send({
                let mut f = observer_of(
                    &format!("tick-{k}"),
                    "cron::on-tick",
                    tick_args(),
                    "jobs::tick",
                );
                f["type"] = json!("observe");
                f
            });
            k
        })
        .count();
    let mut worst = Duration::ZERO;
    for i in 0..200 {
        let s = Instant::now();
        let id = caller.call("jobs::echo", json!({ "i": i })).await;
        let r = caller.result(id).await;
        assert!(!is_error(&r));
        worst = worst.max(s.elapsed());
    }
    for (k, a) in set.iter().enumerate() {
        let id = format!("tick-{k}");
        a.wait_frame("observeresult", move |f| {
            f["type"] == "observeresult" && f["id"] == id.as_str()
        })
        .await;
    }
    eprintln!(
        "MEASURED e35 {observing} concurrent observes done in {:?}; worst call latency {:?}",
        start.elapsed(),
        worst
    );
    assert!(
        worst < Duration::from_secs(2),
        "a call stalled for {worst:?} behind the observes"
    );
    assert_eq!(
        cron.frames(any_added).len(),
        1,
        "the provider heard of more than one observer"
    );
}

/// E36: replicas of mixed SDK generations (with and without `observe.v2`),
/// in either order: every call of an observed function runs once and gives
/// one activation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e36_old_and_new_sdks_as_replicas() {
    for order in [[&[][..], OBSERVE_V2], [OBSERVE_V2, &[][..]]] {
        let t = engine().await;
        let r0 = auto(
            add_replica(&t, "orders", order[0], &["orders::create"], 1).await,
            instant(),
        );
        let r1 = auto(
            add_replica(&t, "orders", order[1], &["orders::create"], 2).await,
            instant(),
        );
        let mut alerts = connect(&t, "alerts", true).await;
        alerts.register_function("alerts::big-order").await;
        registered(&t.engine, "default", "alerts::big-order").await;
        alerts
            .observe_active(observer(
                "obs",
                json!({ "function_id": "orders::create" }),
                "alerts::big-order",
            ))
            .await;
        let alerts = auto(alerts, instant());
        let mut caller = connect(&t, "caller", true).await;
        assert_eq!(
            call_seq(&mut caller, "orders::create", 20).await,
            0,
            "{order:?}"
        );
        settled_total(&[&r0, &r1], "orders::create", 20).await;
        settled_total(&[&alerts], "alerts::big-order", 20).await;
    }
}

// ── Drain, compatibility, churn ─────────────────────────────────────────────

/// E23: unregister with calls in flight: they finish, new calls go to the
/// others, and the replica can register again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e23_unregister_with_calls_in_flight() {
    let t = engine().await;
    let a = auto(
        add_replica(&t, "api", &[], &["api::work"], 1).await,
        after(300),
    );
    let b = auto(
        add_replica(&t, "api", &[], &["api::work"], 2).await,
        after(300),
    );
    let mut caller = connect(&t, "caller", true).await;
    let first = call_n(&mut caller, "api::work", 10, Duration::ZERO, json!({})).await;
    settled_total(&[&a, &b], "api::work", 10).await;
    let held = a.count("api::work");
    assert!(held >= 3);
    a.send(json!({ "type": "unregisterfunction", "id": "api::work" }));
    assert!(eventually(|| replicas(&t, "api::work") == 1).await);
    let second = call_n(&mut caller, "api::work", 10, Duration::ZERO, json!({})).await;
    let all: Vec<Uuid> = first.iter().chain(&second).copied().collect();
    let results = collect(&mut caller, &all, Duration::from_secs(8)).await;
    assert_eq!(results.len(), 20);
    assert!(
        results.values().all(|r| !is_error(r)),
        "a call failed during the drain"
    );
    assert_eq!(
        a.count("api::work"),
        held,
        "a draining replica got a new call"
    );
    a.send(json!({ "type": "registerfunction", "id": "api::work" }));
    assert!(
        eventually(|| replicas(&t, "api::work") == 2).await,
        "it cannot rejoin"
    );
}

/// E25: `reject` still refuses a namesake; `wait` still hands the name over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e25_reject_and_wait_are_unchanged() {
    let t = spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "reject" })),
        ..Setup::default()
    })
    .await;
    let mut first = add_replica(&t, "api", &[], &["api::work"], 1).await;
    let mut second = raw_connect(t.port, "api", &[]).await;
    second
        .expect("conflict", rejected_with("WORKER_NAMESPACE_CONFLICT"))
        .await;
    let id = first.call("api::work", json!({})).await;
    first.serve("api::work", json!(1)).await;
    first.result(id).await;

    let t = spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "wait" })),
        ..Setup::default()
    })
    .await;
    let holder = add_replica(&t, "api", &[], &["api::work"], 1).await;
    let mut waiting = raw_connect(t.port, "api", &[]).await;
    waiting.register_function("api::work").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(replicas(&t, "api::work"), 1);
    assert!(!waiting.has_seen(|f| f["type"] == "registrationrejected"));
    holder.disconnect().await;
    let mut caller = connect(&t, "caller", true).await;
    registered(&t.engine, "default", "api::work").await;
    assert!(
        eventually(|| t
            .engine
            .worker_registry
            .get_worker_name(&waiting.worker_id)
            .as_deref()
            == Some("api"))
        .await
    );
    let id = caller.call("api::work", json!({})).await;
    waiting.serve("api::work", json!(1)).await;
    caller.result(id).await;
}

fn churn_secs() -> u64 {
    std::env::var("CHURN_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20)
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|n| n.parse().ok()))
        })
        .unwrap_or(0)
}

/// E26: replicas come and go every ~100 ms under traffic (CHURN_SECS, default
/// 20 s; the case asks for 5 min). No leak: after the churn the owners, the
/// connections and `engine::functions::list` match the live replicas.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e26_churn() {
    let t = short_grace_engine().await;
    let cron = auto(provider(&t, "cron", "cron::on-tick").await, instant());
    let mut alerts = connect(&t, "alerts", true).await;
    alerts.register_function("alerts::seen").await;
    registered(&t.engine, "default", "alerts::seen").await;
    let mut pool: Vec<Auto> = Vec::new();
    let mut seed = 12345u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    let mut caller = connect(&t, "caller", true).await;
    let rss0 = rss_kb();
    let end = Instant::now() + Duration::from_secs(churn_secs());
    let (mut ok, mut stopped, mut other) = (0, 0, 0);
    let mut pending: Vec<Uuid> = Vec::new();
    let mut n = 0usize;
    while Instant::now() < end {
        n += 1;
        let live = pool.len();
        let join = live < 2 || (live < 6 && next() % 2 == 0);
        if join {
            let mut c = connect_with(&t, "api", &[]).await;
            c.register_function("api::work").await;
            let a = auto(c, after(20));
            registered(&t.engine, "default", "api::work").await;
            if n.is_multiple_of(3) {
                a.observe_active(observer_of(
                    &format!("o{n}"),
                    "cron::on-tick",
                    tick_args(),
                    "alerts::seen",
                ))
                .await;
            }
            pool.push(a);
        } else {
            let victim = pool.remove(next() % live);
            if next() % 2 == 0 {
                victim.disconnect().await;
            } else {
                victim.kill().await;
            }
        }
        for _ in 0..2 {
            pending.push(caller.call("api::work", json!({})).await);
        }
        for (id, r) in collect(&mut caller, &pending, Duration::from_millis(100)).await {
            pending.retain(|p| *p != id);
            match r["error"]["code"].as_str() {
                None => ok += 1,
                Some("invocation_stopped") => stopped += 1,
                Some(_) => {
                    other += 1;
                    eprintln!("unexpected failure during churn: {r}");
                }
            }
        }
    }
    for (id, r) in collect(&mut caller, &pending, Duration::from_secs(5)).await {
        let _ = id;
        match r["error"]["code"].as_str() {
            None => ok += 1,
            Some("invocation_stopped") => stopped += 1,
            Some(_) => other += 1,
        }
    }
    eprintln!("MEASURED e26 {n} churn steps: ok={ok} invocation_stopped={stopped} other={other}");
    assert_eq!(
        other, 0,
        "calls failed with something else than invocation_stopped"
    );
    assert!(ok > 0);
    let live = pool.len();
    assert!(
        eventually(|| replicas(&t, "api::work") == live).await,
        "owners {} != live replicas {live}",
        replicas(&t, "api::work")
    );
    let id = caller.call("engine::functions::list", json!({})).await;
    let list = caller.result(id).await;
    let row = list["result"]["functions"]
        .as_array()
        .and_then(|fs| fs.iter().find(|f| f["function_id"] == "api::work").cloned());
    let listed = row
        .as_ref()
        .map(|r| r["replicas"].as_u64().unwrap_or(1))
        .unwrap_or(0);
    assert_eq!(
        listed as usize,
        live.min(live),
        "functions::list says {listed} replicas, {live} are connected: {row:?}"
    );
    let workers = t.engine.worker_registry.workers.len();
    assert!(
        eventually(|| t.engine.worker_registry.workers.len() == live + 3).await,
        "worker connections {workers} != live replicas {live} + provider, alerts, caller"
    );
    for a in pool {
        a.disconnect().await;
    }
    assert!(eventually(|| t.engine.functions.get("default", "api::work").is_none()).await);
    assert!(
        eventually(|| t.engine.worker_registry.workers.len() == 3).await,
        "a connection leaked: {}",
        t.engine.worker_registry.workers.len()
    );
    assert!(
        eventually(|| (0..=n).all(|k| t.engine.observers.get(&format!("o{k}")).is_none())).await,
        "an observer outlived every replica"
    );
    let _ = cron;
    eprintln!(
        "MEASURED e26 RSS {} MB -> {} MB",
        rss0 / 1024,
        rss_kb() / 1024
    );
}

// ── E31 ─────────────────────────────────────────────────────────────────────

/// E31: the host of an observed function leaves under traffic. Measures the
/// failures and the activations lost while its observers are pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e31_promotion_of_the_host_under_traffic() {
    let t = engine().await;
    let r0 = auto(
        add_replica(&t, "orders", OBSERVE_V2, &["orders::create"], 1).await,
        instant(),
    );
    let r1 = auto(
        add_replica(&t, "orders", OBSERVE_V2, &["orders::create"], 2).await,
        instant(),
    );
    let mut alerts = connect(&t, "alerts", true).await;
    alerts.register_function("alerts::big-order").await;
    registered(&t.engine, "default", "alerts::big-order").await;
    alerts
        .observe_active(observer(
            "obs",
            json!({ "function_id": "orders::create" }),
            "alerts::big-order",
        ))
        .await;
    let alerts = auto(alerts, instant());
    let mut caller = connect(&t, "caller", true).await;
    let total = 100;
    let mut ids = Vec::new();
    let mut r0 = Some(r0);
    for i in 0..total {
        ids.push(caller.call("orders::create", json!({ "i": i })).await);
        if i == 40 {
            r0.take().unwrap().kill().await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let results = collect(&mut caller, &ids, Duration::from_secs(8)).await;
    let failed = results.values().filter(|r| is_error(r)).count();
    let ok = results.values().filter(|r| !is_error(r)).count();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let activations = alerts.count("alerts::big-order");
    eprintln!(
        "MEASURED e31 calls: {total} sent, {ok} ok, {failed} failed, {} unanswered; activations {activations} (lost {})",
        total - results.len(),
        ok.saturating_sub(activations)
    );
    assert_eq!(results.len(), total, "calls without any answer");
    assert!(failed <= 3, "{failed} calls failed when the host left");
    assert!(
        eventually(|| t.engine.observers.get("obs").map(|o| o.state())
            == Some(iii::protocol::ObserverState::Active))
        .await
    );
    let before = alerts.count("alerts::big-order");
    assert_eq!(call_seq(&mut caller, "orders::create", 20).await, 0);
    settled_total(&[&alerts], "alerts::big-order", before + 20).await;
    assert!(r1.count("orders::create") > 0);
}
