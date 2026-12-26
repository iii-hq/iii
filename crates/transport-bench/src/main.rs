//! EXPERIMENT: what the transport between the engine and its workers costs.
//!
//! `suite` starts, for each variant, a real engine, a worker and a caller in
//! three processes, and measures `bench::echo` calls. `raw` measures the bare
//! sockets the same way. Every role answers one JSON line per line of stdin.

use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iii_helpers::observability::OtelConfig;
use iii_sdk::{CallRequest, Error, IIIClient, InitOptions, RegisterFunction, register_worker};
use serde_json::{Value, json};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    match args.first().map(String::as_str) {
        Some("engine") => engine(
            arg("--host").unwrap_or("127.0.0.1".into()),
            arg("--port").unwrap().parse()?,
        ),
        Some("worker") => worker(&arg("--url").unwrap()),
        Some("caller") => caller(&arg("--url").unwrap()),
        Some("raw-server") => raw_server(&arg("--addr").unwrap()),
        Some("raw-client") => raw_client(&arg("--addr").unwrap()),
        Some("suite") => suite(&args[1..]),
        Some("codec") => {
            codec();
            Ok(())
        }
        Some("raw") => raw_suite(&args[1..]),
        _ => anyhow::bail!("roles: engine worker caller raw-server raw-client suite raw codec"),
    }
}

/// CPU time and context switches of this process so far.
fn usage() -> Value {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let us = |t: libc::timeval| t.tv_sec as i64 * 1_000_000 + t.tv_usec as i64;
    json!({ "user_us": us(ru.ru_utime), "sys_us": us(ru.ru_stime),
            "vcsw": ru.ru_nvcsw as i64, "ivcsw": ru.ru_nivcsw as i64 })
}

fn say(value: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{value}").unwrap();
    out.flush().unwrap();
}

/// Answers `usage` lines until stdin closes, then exits.
fn serve_usage() -> ! {
    for line in std::io::stdin().lock().lines() {
        if line.is_err() {
            break;
        }
        say(usage());
    }
    std::process::exit(0)
}

fn engine(host: String, port: u16) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.spawn(async move {
        let engine = iii::EngineBuilder::new()
            .add_worker(
                "iii-worker-manager",
                Some(json!({ "host": host, "port": port })),
            )
            .build()
            .await
            .expect("engine builds");
        engine.serve().await.expect("engine serves");
    });
    serve_usage()
}

fn client(url: &str, name: &str) -> IIIClient {
    register_worker(
        url,
        InitOptions {
            metadata: Some(iii_sdk::runtime::WorkerMetadata {
                name: name.to_string(),
                ..Default::default()
            }),
            otel: Some(OtelConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
}

fn worker(url: &str) -> anyhow::Result<()> {
    let _runtime = tokio::runtime::Runtime::new()?;
    let iii = client(url, "bench-worker");
    iii.register_function(
        "bench::echo",
        RegisterFunction::new(|input: Value| -> Result<Value, Error> { Ok(input) }),
    );
    iii.register_function(
        "bench::size",
        RegisterFunction::new(|input: Value| -> Result<Value, Error> {
            Ok(json!({ "items": input["items"].as_array().map(Vec::len) }))
        }),
    );
    serve_usage()
}

/// A JSON document of about `bytes`: records with ids, text and numbers.
fn document(bytes: usize) -> Value {
    let record = |i: usize| {
        json!({ "id": format!("ord_{:08x}", i.wrapping_mul(2654435761) as u32), "customer": format!("Cliente {}", i % 97),
                "total": (i * 37 % 10_000) as f64 / 100.0, "paid": i % 3 == 0, "tags": ["retail", "br"] })
    };
    let one = record(1).to_string().len() + 1;
    let count = bytes / one;
    if count == 0 {
        return json!({ "id": 1, "ok": true });
    }
    json!({ "items": (0..count).map(record).collect::<Vec<_>>() })
}

async fn load(
    iii: &IIIClient,
    function: &str,
    payload: &Value,
    concurrency: usize,
    secs: f64,
) -> (Vec<u64>, f64) {
    let stop = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let tasks: Vec<_> = (0..concurrency)
        .map(|_| {
            let (iii, payload, stop, function) = (
                iii.clone(),
                payload.clone(),
                stop.clone(),
                function.to_string(),
            );
            tokio::spawn(async move {
                let mut ns = Vec::with_capacity(1 << 16);
                while !stop.load(Ordering::Relaxed) {
                    let begin = Instant::now();
                    iii.call(CallRequest::new(function.as_str(), payload.clone()))
                        .await
                        .expect("call succeeds");
                    ns.push(begin.elapsed().as_nanos() as u64);
                }
                ns
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
    stop.store(true, Ordering::Relaxed);
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await.unwrap());
    }
    (all, start.elapsed().as_secs_f64())
}

fn summary(mut ns: Vec<u64>, elapsed: f64) -> Value {
    ns.sort_unstable();
    let at = |q: f64| ns[((ns.len() - 1) as f64 * q) as usize] as f64 / 1000.0;
    json!({ "ops": ns.len(), "secs": elapsed, "ops_s": ns.len() as f64 / elapsed,
            "p50_us": at(0.5), "p90_us": at(0.9), "p99_us": at(0.99), "min_us": at(0.0),
            "mean_us": ns.iter().sum::<u64>() as f64 / ns.len() as f64 / 1000.0 })
}

fn caller(url: &str) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    // The second client carries the big calls of `mixed` with two lanes.
    let iii = client(url, "bench-caller");
    let second = client(url, "bench-caller-2");
    runtime.block_on(async {
        iii.wait_until_registered(Duration::from_secs(20))
            .await
            .expect("registered");
        second
            .wait_until_registered(Duration::from_secs(20))
            .await
            .expect("registered");
        let deadline = Instant::now() + Duration::from_secs(20);
        while iii
            .call(CallRequest::new("bench::echo", json!({})))
            .await
            .is_err()
        {
            assert!(
                Instant::now() < deadline,
                "worker never registered bench::echo"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    say(json!({ "ready": true }));
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let request: Value = serde_json::from_str(&line)?;
        if request["usage"] == true {
            say(usage());
            continue;
        }
        let payload = document(request["payload"].as_u64().unwrap() as usize);
        let concurrency = request["conc"].as_u64().unwrap() as usize;
        let secs = request["secs"].as_f64().unwrap();
        let function = request["function"]
            .as_str()
            .unwrap_or("bench::echo")
            .to_string();
        let result = runtime.block_on(async {
            // Head-of-line blocking: small calls while big ones are in flight,
            // on the same connection or on a second one.
            if let Some(big) = request["mixed"].as_u64() {
                let carrier = if request["lanes"] == 2 {
                    second.clone()
                } else {
                    iii.clone()
                };
                let stop = Arc::new(AtomicBool::new(false));
                let stopping = stop.clone();
                let big = document(big as usize);
                let background = tokio::spawn(async move {
                    let mut done = 0u64;
                    while !stopping.load(Ordering::Relaxed) {
                        carrier
                            .call(CallRequest::new("bench::size", big.clone()))
                            .await
                            .expect("big call succeeds");
                        done += 1;
                    }
                    done
                });
                let (ns, elapsed) = load(&iii, &function, &payload, concurrency, secs).await;
                stop.store(true, Ordering::Relaxed);
                let big_done = background.await.unwrap();
                let mut out = summary(ns, elapsed);
                out["big_calls"] = json!(big_done);
                return out;
            }
            let (ns, elapsed) = load(&iii, &function, &payload, concurrency, secs).await;
            summary(ns, elapsed)
        });
        let mut result = result;
        result["payload_bytes"] = json!(payload.to_string().len());
        say(result);
    }
    std::process::exit(0)
}

/// A child process that answers one line per line.
struct Role {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Role {
    fn spawn(args: &[&str], env: &[(String, String)]) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(args)
            .envs(env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn read(&mut self) -> Value {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "a role exited"
            );
            if let Ok(value) = serde_json::from_str(&line) {
                return value;
            }
        }
    }

    fn ask(&mut self, request: Value) -> Value {
        writeln!(self.stdin, "{request}").unwrap();
        self.read()
    }
}

impl Drop for Role {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cpu_us(before: &Value, after: &Value) -> (f64, f64, f64) {
    let diff = |k: &str| (after[k].as_i64().unwrap() - before[k].as_i64().unwrap()) as f64;
    (
        diff("user_us"),
        diff("sys_us"),
        diff("vcsw") + diff("ivcsw"),
    )
}

fn option(args: &[String], name: &str, default: &str) -> String {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or(default.to_string())
}

/// Environment of a variant: words joined by `+`.
fn variant_env(variant: &str, dir: &str) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for word in variant.split('+') {
        match word.split_once('=').unwrap_or((word, "")) {
            ("tcp", _) => {}
            ("uds", _) => env.push(("III_BENCH_UDS_PATH".into(), format!("{dir}/{variant}.sock"))),
            ("batch", n) => env.push((
                "III_BENCH_SDK_BATCH".into(),
                if n.is_empty() { "64".into() } else { n.into() },
            )),
            ("buf", n) => env.push(("III_BENCH_UDS_BUF".into(), n.into())),
            ("rbuf", n) => env.push(("III_BENCH_SDK_READ_BUF".into(), n.into())),
            (other, _) => panic!("unknown variant word {other}"),
        }
    }
    env
}

fn suite(args: &[String]) -> anyhow::Result<()> {
    let variants = option(args, "--variants", "tcp,uds");
    let payloads = option(args, "--payloads", "100,1000,10000,100000,1000000");
    let concs = option(args, "--conc", "1,16,64");
    let secs: f64 = option(args, "--secs", "2").parse()?;
    let rounds: usize = option(args, "--rounds", "5").parse()?;
    let out = option(args, "--out", "/dev/stdout");
    let base: u16 = option(args, "--port", "47100").parse()?;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)?;
    let dir = std::env::temp_dir().join(format!("tb-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let dir = dir.to_str().unwrap().to_string();

    let mut stacks: Vec<(String, [Role; 3])> = Vec::new();
    for (index, variant) in variants.split(',').enumerate() {
        let port = (base + index as u16).to_string();
        let url = format!("ws://127.0.0.1:{port}");
        let env = variant_env(variant, &dir);
        let engine = Role::spawn(&["engine", "--port", &port], &env);
        std::thread::sleep(Duration::from_millis(700));
        let worker = Role::spawn(&["worker", "--url", &url], &env);
        let mut caller = Role::spawn(&["caller", "--url", &url], &env);
        assert_eq!(caller.read()["ready"], true);
        stacks.push((variant.to_string(), [caller, engine, worker]));
    }

    for round in 0..rounds {
        for payload in payloads.split(',') {
            for conc in concs.split(',') {
                let count = stacks.len();
                for offset in 0..count {
                    let (variant, roles) = &mut stacks[(round + offset) % count];
                    let request = |secs: f64| {
                        json!({ "payload": payload.parse::<u64>().unwrap(),
                                "conc": conc.parse::<u64>().unwrap(), "secs": secs })
                    };
                    roles[0].ask(request(0.3));
                    let before: Vec<Value> = roles
                        .iter_mut()
                        .map(|r| r.ask(json!({ "usage": true })))
                        .collect();
                    let mut result = roles[0].ask(request(secs));
                    let after: Vec<Value> = roles
                        .iter_mut()
                        .map(|r| r.ask(json!({ "usage": true })))
                        .collect();
                    let ops = result["ops"].as_f64().unwrap();
                    for (i, name) in ["caller", "engine", "worker"].iter().enumerate() {
                        let (user, sys, csw) = cpu_us(&before[i], &after[i]);
                        result[format!("{name}_user_us")] = json!(user / ops);
                        result[format!("{name}_sys_us")] = json!(sys / ops);
                        result[format!("{name}_csw")] = json!(csw / ops);
                    }
                    result["variant"] = json!(variant);
                    result["payload"] = json!(payload.parse::<u64>()?);
                    result["conc"] = json!(conc.parse::<u64>()?);
                    result["round"] = json!(round);
                    writeln!(out, "{result}")?;
                }
            }
        }
        eprintln!("round {round} done");
    }
    drop(stacks);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

// Bare sockets: a blocking echo of `u32 length + payload`.

trait Socket: Read + Write + Send {}
impl<T: Read + Write + Send> Socket for T {}

fn echo(mut socket: impl Socket) {
    let mut buffer = vec![0u8; 4 << 20];
    loop {
        let mut len = [0u8; 4];
        if socket.read_exact(&mut len).is_err() {
            return;
        }
        let total = 4 + u32::from_le_bytes(len) as usize;
        buffer[..4].copy_from_slice(&len);
        socket.read_exact(&mut buffer[4..total]).unwrap();
        socket.write_all(&buffer[..total]).unwrap();
    }
}

fn raw_server(addr: &str) -> anyhow::Result<()> {
    if let Some(path) = addr.strip_prefix("unix:") {
        let _ = std::fs::remove_file(path);
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let socket = socket.unwrap();
                std::thread::spawn(move || echo(socket));
            }
        });
    } else {
        let listener = std::net::TcpListener::bind(addr)?;
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let socket = socket.unwrap();
                socket.set_nodelay(true).unwrap();
                std::thread::spawn(move || echo(socket));
            }
        });
    }
    serve_usage()
}

fn raw_client(addr: &str) -> anyhow::Result<()> {
    let mut socket: Box<dyn Socket> = if let Some(path) = addr.strip_prefix("unix:") {
        Box::new(std::os::unix::net::UnixStream::connect(path)?)
    } else {
        let socket = std::net::TcpStream::connect(addr)?;
        socket.set_nodelay(true)?;
        Box::new(socket)
    };
    say(json!({ "ready": true }));
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        if request["usage"] == true {
            say(usage());
            continue;
        }
        let payload = request["payload"].as_u64().unwrap() as usize;
        let secs = Duration::from_secs_f64(request["secs"].as_f64().unwrap());
        let mut message = vec![b'x'; 4 + payload];
        message[..4].copy_from_slice(&(payload as u32).to_le_bytes());
        let mut answer = vec![0u8; 4 + payload];
        let (start, mut ns) = (Instant::now(), Vec::with_capacity(1 << 20));
        while start.elapsed() < secs {
            let begin = Instant::now();
            socket.write_all(&message)?;
            socket.read_exact(&mut answer)?;
            ns.push(begin.elapsed().as_nanos() as u64);
        }
        say(summary(ns, start.elapsed().as_secs_f64()));
    }
    std::process::exit(0)
}

fn raw_suite(args: &[String]) -> anyhow::Result<()> {
    let payloads = option(args, "--payloads", "100,1000,10000,100000,1000000");
    let secs: f64 = option(args, "--secs", "1").parse()?;
    let rounds: usize = option(args, "--rounds", "5").parse()?;
    let out = option(args, "--out", "/dev/stdout");
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)?;
    let path = std::env::temp_dir().join(format!("tb-raw-{}.sock", std::process::id()));
    let addrs = [
        ("tcp", "127.0.0.1:47190".to_string()),
        ("uds", format!("unix:{}", path.display())),
    ];
    let mut pairs = Vec::new();
    for (name, addr) in &addrs {
        let server = Role::spawn(&["raw-server", "--addr", addr], &[]);
        std::thread::sleep(Duration::from_millis(300));
        let mut client = Role::spawn(&["raw-client", "--addr", addr], &[]);
        client.read();
        pairs.push((*name, [client, server]));
    }
    for round in 0..rounds {
        for payload in payloads.split(',') {
            for (variant, roles) in &mut pairs {
                let payload: u64 = payload.parse()?;
                roles[0].ask(json!({ "payload": payload, "secs": 0.2 }));
                let before: Vec<Value> = roles
                    .iter_mut()
                    .map(|r| r.ask(json!({ "usage": true })))
                    .collect();
                let mut result = roles[0].ask(json!({ "payload": payload, "secs": secs }));
                let after: Vec<Value> = roles
                    .iter_mut()
                    .map(|r| r.ask(json!({ "usage": true })))
                    .collect();
                let ops = result["ops"].as_f64().unwrap();
                let mut total = 0.0;
                for i in 0..2 {
                    let (user, sys, _) = cpu_us(&before[i], &after[i]);
                    total += user + sys;
                }
                result["cpu_us"] = json!(total / ops);
                result["variant"] = json!(variant);
                result["payload"] = json!(payload);
                result["round"] = json!(round);
                writeln!(out, "{result}")?;
            }
        }
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

/// An envelope whose payload stays the text it came in.
#[derive(serde::Serialize, serde::Deserialize)]
struct RawEnvelope<'a> {
    r#type: &'a str,
    invocation_id: &'a str,
    function_id: &'a str,
    #[serde(borrow)]
    data: &'a serde_json::value::RawValue,
}

/// What one hop through the engine (decode a frame, encode it again) costs:
/// with the engine's own `Message`, with the payload kept as raw text, and
/// with MessagePack.
fn codec() {
    for bytes in [100, 1_000, 10_000, 100_000, 1_000_000] {
        let value = json!({ "type": "invokefunction", "invocation_id": "7f0b7a0e-7a55-4f8e-9f0e-0d8f3f0f6c11",
                            "function_id": "bench::echo", "data": document(bytes) });
        let text = value.to_string();
        let packed = rmp_serde::to_vec(&value).unwrap();
        let rounds = (30_000_000 / text.len()).clamp(10, 100_000);
        let time = |hop: &dyn Fn() -> usize| {
            (0..5)
                .map(|_| {
                    let begin = Instant::now();
                    for _ in 0..rounds / 5 {
                        std::hint::black_box(hop());
                    }
                    begin.elapsed().as_secs_f64() * 1e6 / (rounds / 5) as f64
                })
                .fold(f64::MAX, f64::min)
        };
        let message = time(&|| {
            let message = iii::protocol::Message::from_frame(&text).unwrap();
            serde_json::to_string(&message).unwrap().len()
        });
        let decode = time(&|| {
            let message = iii::protocol::Message::from_frame(&text).unwrap();
            std::mem::size_of_val(&message)
        });
        let one_pass = time(&|| {
            let value: Value = serde_json::from_str(&text).unwrap();
            serde_json::to_string(&value).unwrap().len()
        });
        let raw = time(&|| {
            let envelope: RawEnvelope = serde_json::from_str(&text).unwrap();
            serde_json::to_string(&envelope).unwrap().len()
        });
        let msgpack = time(&|| {
            let value: Value = rmp_serde::from_slice(&packed).unwrap();
            rmp_serde::to_vec(&value).unwrap().len()
        });
        say(
            json!({ "json_bytes": text.len(), "msgpack_bytes": packed.len(), "engine_message_us": message,
                    "engine_decode_only_us": decode, "value_one_pass_us": one_pass,
                    "raw_payload_us": raw, "msgpack_us": msgpack }),
        );
    }
}
