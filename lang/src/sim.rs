//! The mesh inside of a test. The workers are the real ones, each in a process of its own; the engine between them is
//! this file. It gives out one message at a time and waits until its worker has done all that it could do, so nothing
//! happens that this file did not choose: the same order gives the same run, to the last id and the last millisecond.
use serde_json::{json, value::RawValue, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A worker that takes part. The first one is the worker whose test runs.
pub struct Worker {
    pub name: String,
    pub how: How,
}
pub enum How {
    /// It is in iii: it says when it is done, and its time and ids are those of the test.
    Exact { exe: PathBuf, folders: usize },
    /// It is in another language: it is done when it answered or called, and its clock is the real one.
    Other { folder: PathBuf, start: String },
}
type Id = (usize, u32); // who sent it, and its how manieth message that is
/// What stands at one point of a run where more than one message could be next.
struct Node { options: Vec<(Id, usize)>, asleep: HashSet<Id>, done: Vec<Id>, chosen: Id }
/// The orders of a test, each one once. Two messages to two workers can change places and nothing is different, so
/// only one of such orders runs.
#[derive(Default)]
pub struct Every { nodes: Vec<Node>, started: bool, turns: bool }
impl Every {
    /// Goes to the next order. Gives false when there is none left.
    pub fn next(&mut self) -> bool {
        if !std::mem::replace(&mut self.started, true) { return true }
        while let Some(n) = self.nodes.last_mut() {
            n.done.push(n.chosen);
            if let Some(o) = n.options.iter().find(|o| !n.asleep.contains(&o.0) && !n.done.contains(&o.0)) { n.chosen = o.0; return true }
            self.nodes.pop();
        }
        false
    }
}
pub enum Pick<'a> { Every(&'a mut Every), Chance(u64), Given(&'a [usize]) }

#[derive(Clone, PartialEq, Debug)]
pub enum End { Passed, Failed { out: String, err: String }, Stuck(String), Again }
pub struct Run {
    pub end: End,
    /// Which of the messages that waited was next, at each step.
    pub order: Vec<usize>,
    pub steps: Vec<String>,
    /// It waited for something that is not in the mesh, so no second run is the same.
    pub outside: bool,
}

struct Peer { stream: TcpStream, rx: Vec<u8>, at: usize, ms: i64, sent: u32, owed: u32, exact: bool }
struct Message { id: Id, to: usize, text: String, ms: i64, told: String, nap: bool, stream: usize }
struct Call { from: usize, function: String, input: String, to: usize, quiet: bool, /* a message of a queue, which comes again when it fails: to whom, what, and how often still */ again: Option<(String, String, u32)> }

const START: i64 = 1_767_225_600_000;

pub struct Gone;
/// Ends the processes, however the run ends.
struct Children(Vec<Child>);
impl Drop for Children {
    fn drop(&mut self) {
        for c in &mut self.0 {
            // A worker of another language can be a shell that started it: its whole group goes.
            if c.try_wait().is_ok_and(|s| s.is_none()) {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

pub fn run(workers: &[Worker], test: usize, dir: &Path, pick: Pick, env: &[(&str, String)]) -> Result<Run, String> {
    let io = |e: std::io::Error| format!("the mesh of the test: {e}");
    let listen = TcpListener::bind("127.0.0.1:0").map_err(io)?;
    let port = listen.local_addr().map_err(io)?.port();
    let _ = std::fs::remove_dir_all(dir);
    let mut children = Children(vec![]);
    for (i, w) in workers.iter().enumerate() {
        let own = dir.join(i.to_string());
        std::fs::create_dir_all(&own).map_err(io)?;
        let file = |n: &str| std::fs::File::create(own.join(n)).map_err(io);
        let mut c;
        match &w.how {
            How::Exact { exe, folders } => {
                c = Command::new(exe);
                c.current_dir(&own).env("III_TEST_MESH", "1").env("III_TEST_SEED", (i + 1).to_string()).env_remove("III_NAMESPACE").env_remove("III_WORKER_NAME").env_remove("III_TOKEN");
                for f in 0..*folders { c.env(format!("III_TEST_FOLDER_{f}"), own.join(f.to_string())); }
                if i == 0 { c.env("III_TEST", test.to_string()).envs(env.iter().map(|e| (e.0, &e.1))); }
            }
            How::Other { folder, start } => {
                c = Command::new("sh");
                c.arg("-c").arg(format!("exec {start}")).current_dir(folder).env("OTEL_ENABLED", "false");
            }
        }
        c.env("III_URL", format!("ws://127.0.0.1:{port}/{i}")).stdin(Stdio::null()).stdout(file("out")?).stderr(file("err")?);
        children.0.push(c.spawn().map_err(|e| format!("{}: {e}", w.name))?);
    }
    let said = |i: usize, n: &str| String::from_utf8_lossy(&std::fs::read(dir.join(i.to_string()).join(n)).unwrap_or_default()).into_owned();
    // Each one says in the path of its connection which one it is.
    let mut found: Vec<Option<(TcpStream, Vec<u8>)>> = workers.iter().map(|_| None).collect();
    listen.set_nonblocking(true).map_err(io)?;
    let from = Instant::now();
    while found.iter().any(Option::is_none) {
        match listen.accept() {
            Ok((mut s, _)) => {
                s.set_nonblocking(false).map_err(io)?;
                s.set_nodelay(true).map_err(io)?;
                if let Some((i, rest)) = greet(&mut s).filter(|g| g.0 < workers.len()) { found[i] = Some((s, rest)) }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                for (i, c) in children.0.iter_mut().enumerate() {
                    if found[i].is_none() && c.try_wait().map_err(io)?.is_some() { return Err(format!("the worker `{}` ended before it was there:\n{}{}", workers[i].name, said(i, "out"), said(i, "err"))) }
                }
                if from.elapsed() > Duration::from_secs(60) {
                    let i = found.iter().position(Option::is_none).unwrap();
                    return Err(format!("the worker `{}` did not connect in 60 seconds:\n{}{}", workers[i].name, said(i, "out"), said(i, "err")));
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            Err(e) => return Err(io(e)),
        }
    }
    let mut m = Mesh { peers: vec![], functions: HashMap::new(), observers: vec![], events: 0, calls: HashMap::new(), waiting: vec![], turns: false, streams: HashMap::new(), told: HashMap::new(), stands: vec![], names: workers.iter().map(|w| w.name.clone()).collect() };
    for ((s, rest), w) in found.into_iter().flatten().zip(workers) {
        m.peers.push(Peer { stream: s, rx: rest, at: 0, ms: START, sent: 0, owed: 0, exact: matches!(w.how, How::Exact { .. }) });
    }
    for i in 0..m.peers.len() {
        let hello = json!({"type": "workerregistered", "worker_id": format!("00000000-0000-4000-8000-{i:012}")}).to_string();
        if m.give(i, &hello, START).is_err() { return Err(format!("the worker `{}` ended:\n{}", workers[i].name, said(i, "err"))) }
    }
    let mut r = Run { end: End::Passed, order: vec![], steps: vec![], outside: false };
    // What a worker in another language says at its start is no part of the test. What ours starts when somebody observes is.
    let exact: Vec<bool> = m.peers.iter().map(|p| p.exact).collect();
    m.waiting.retain(|w| exact[w.id.0]);
    m.turns = false;
    let mut over = m.give(0, r#"{"type":"test"}"#, START).is_err();
    let mut who = 0;
    let mut pick = pick;
    let mut chance = if let Pick::Chance(s) = pick { s } else { 0 };
    let mut last: Option<(Id, usize)> = None;
    while !over {
        if m.waiting.is_empty() { match m.outside() { Ok(true) => { r.outside = true; continue } Ok(false) => {} Err(i) => { r.outside = true; who = i; over = true; continue } } }
        if m.waiting.is_empty() {
            // Nothing is on its way, and the test is not done: somebody waits for an answer that can not come.
            let left: Vec<String> = m.calls.values().map(|c| format!("`{}` waits for `{}`", m.names[c.from], c.function)).collect();
            r.end = End::Stuck(if left.is_empty() { "the test waits, and no message is on its way".into() } else { format!("nothing can go on: {}", left.join(", ")) });
            return Ok(r);
        }
        if r.steps.len() >= 100_000 { r.end = End::Stuck("the test does not end: 100000 messages, and more are on their way".into()); return Ok(r) }
        // Of the naps of one worker the shortest ends first, and a stream keeps its order.
        let ready: Vec<usize> = (0..m.waiting.len()).filter(|i| { let w = &m.waiting[*i]; if w.nap && w.ms == i64::MAX { return m.waiting.iter().all(|o| o.nap) } if w.stream > 0 { return !m.waiting.iter().any(|o| o.stream == w.stream && o.to == w.to && o.id < w.id) } !w.nap || !m.waiting.iter().any(|o| o.nap && o.to == w.to && (o.ms, o.id) < (w.ms, w.id)) }).collect();
        let k = match &mut pick {
            Pick::Given(o) => o.get(r.order.len()).copied().unwrap_or(0).min(ready.len() - 1),
            Pick::Chance(_) => {
                chance = chance.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((chance >> 33) % ready.len() as u64) as usize
            }
            Pick::Every(e) => {
                let at = r.order.len();
                if m.turns && !e.turns { e.turns = true; for n in &mut e.nodes { n.asleep.clear() } }
                if at == e.nodes.len() {
                    let options: Vec<(Id, usize)> = ready.iter().map(|i| (m.waiting[*i].id, m.waiting[*i].to)).collect();
                    let mut asleep = HashSet::new();
                    if let (false, Some(up), Some((_, to))) = (e.turns, e.nodes.last(), last) {
                        let dest: HashMap<Id, usize> = up.options.iter().copied().collect();
                        asleep = up.asleep.iter().chain(&up.done).copied().filter(|i| dest[i] != to).collect();
                    }
                    let Some(o) = options.iter().find(|o| !asleep.contains(&o.0)) else { r.end = End::Again; return Ok(r) };
                    let chosen = o.0;
                    e.nodes.push(Node { options, asleep, done: vec![], chosen });
                }
                match ready.iter().position(|i| m.waiting[*i].id == e.nodes[at].chosen) {
                    Some(k) => k,
                    None => return Err("two runs in the same order were not the same: a worker of this mesh does something by chance".into()),
                }
            }
        };
        r.order.push(k);
        let w = m.waiting.remove(ready[k]);
        last = Some((w.id, w.to));
        r.steps.push(w.told);
        who = w.to;
        over = m.give(w.to, &w.text, if w.ms == i64::MAX { 0 } else { w.ms }).is_err();
    }
    if who != 0 {
        r.end = End::Stuck(format!("the worker `{}` stopped:\n{}", workers[who].name, said(who, "err").trim_end()));
        return Ok(r);
    }
    let s = children.0[0].wait().map_err(io)?;
    if !s.success() {
        let (out, mut err) = (said(0, "out"), said(0, "err"));
        if let Some(i) = err.find(" observers\n") { err = err[i + 11..].into() }
        if err.trim().is_empty() { err = format!("it stopped: {s}") }
        r.end = End::Failed { out, err };
    }
    Ok(r)
}

struct Mesh { peers: Vec<Peer>, events: u64, functions: HashMap<String, usize>, observers: Vec<(String, String, String, Value)>, calls: HashMap<String, Call>, waiting: Vec<Message>,
    /// Observers came or went while the test ran, so what two workers get no longer commutes.
    turns: bool,
    /// Its number, who writes it, who reads it, and what the reader asked for that nobody answered yet.
    streams: HashMap<String, (usize, usize, Option<usize>, Option<String>)>,
    /// Who hears what becomes of an observer, by its id.
    told: HashMap<String, usize>,
    /// What a test stands in for: its id, the function, and who answers.
    stands: Vec<(String, String, String)>, names: Vec<String> }
/// What a worker says, with the values in it as they came.
#[derive(serde::Deserialize)]
struct Said<'a> {
    #[serde(borrow, rename = "type")]
    kind: std::borrow::Cow<'a, str>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function_id: Option<String>,
    #[serde(default)]
    invocation_id: Option<String>,
    #[serde(borrow, default)]
    data: Option<&'a RawValue>,
    #[serde(borrow, default)]
    result: Option<&'a RawValue>,
    #[serde(borrow, default)]
    error: Option<&'a RawValue>,
    #[serde(borrow, default)]
    matched: Option<&'a RawValue>,
    #[serde(default)]
    caller: Option<Value>,
    #[serde(borrow, default)]
    metadata: Option<&'a RawValue>,
    #[serde(default)]
    baggage: Option<String>,
    #[serde(default)]
    activation: Option<Value>,
    #[serde(default)]
    action: Option<Value>,
    #[serde(default)]
    source: Option<Value>,
    #[serde(default)]
    target: Option<Value>,
    /// What came from `observe(..)`.
    #[serde(default)]
    told: bool,
}
impl Mesh {
    /// Gives a worker one message, and takes all that it says until it has nothing left to do.
    fn give(&mut self, to: usize, text: &str, ms: i64) -> Result<(), Gone> {
        // What it was told meanwhile, such as who observes, it has done before the next message comes.
        while self.peers[to].exact && self.peers[to].owed > 0 {
            match self.peers[to].read() {
                Ok(Some((10, _))) => self.peers[to].owed -= 1,
                Ok(Some((9, b))) => { let _ = self.peers[to].stream.write_all(&frame(10, &b)); }
                Ok(Some((1 | 2, b))) => { self.heard(to, &b); }
                Ok(Some((8, _))) | Ok(None) | Err(_) => return Err(Gone),
                _ => {}
            }
        }
        let p = &mut self.peers[to];
        p.ms = p.ms.max(ms);
        let mut f = frame(1, text.as_bytes());
        if p.exact { f.extend(frame(9, ms.to_string().as_bytes())) }
        p.stream.write_all(&f).map_err(|_| Gone)?;
        let first = text.starts_with(r#"{"type":"workerregistered"#) || text.contains(r#""type":"workerregistered""#);
        let mut heard = false;
        loop {
            // Of another language nobody knows that it is done. It said something, and then nothing for a while.
            if !self.peers[to].exact {
                let wait = if heard { if first { 100 } else { 3 } } else { 30_000 };
                let _ = self.peers[to].stream.set_read_timeout(Some(Duration::from_millis(wait)));
            }
            let (op, body) = match self.peers[to].read() { Ok(Some(f)) => f, Ok(None) => return Ok(()), Err(g) => return Err(g) };
            match op {
                10 if self.peers[to].owed > 0 => self.peers[to].owed -= 1,
                10 => { let ms = std::str::from_utf8(&body).ok().and_then(|t| t.parse().ok()).unwrap_or(ms); self.peers[to].ms = ms; return Ok(()) }
                9 => { let _ = self.peers[to].stream.write_all(&frame(10, &body)); }
                8 => return Err(Gone),
                1 | 2 => heard |= self.heard(to, &body),
                _ => {}
            }
        }
    }
    /// A worker that waits for a connection to somewhere else goes on without a message. Gives whether one did.
    fn outside(&mut self) -> Result<bool, usize> {
        for _ in 0..1500 {
            let mut still = false;
            for i in 0..self.peers.len() {
                if !self.peers[i].exact || self.peers[i].stream.write_all(&frame(9, b"w")).is_err() { continue }
                loop {
                    match self.peers[i].read() {
                        Ok(Some((10, _))) if self.peers[i].owed > 0 => self.peers[i].owed -= 1,
                        Ok(Some((10, b))) => match &b[..] { b"-" => break, b"~" => { still = true; break } _ => return Ok(true) },
                        Ok(Some((1 | 2, b))) => { self.heard(i, &b); }
                        Ok(Some((8, _))) | Err(_) => return Err(i),
                        _ => {}
                    }
                }
            }
            if !self.waiting.is_empty() { return Ok(true) }
            if !still { return Ok(false) }
        }
        Ok(false)
    }
    /// The engine answers by itself, at once. The worker is done when it has seen that too.
    fn tell(&mut self, to: usize, text: String) {
        let mut f = frame(1, text.as_bytes());
        if self.peers[to].exact { self.peers[to].owed += 1; f.extend(frame(9, self.peers[to].ms.to_string().as_bytes())); }
        let _ = self.peers[to].stream.write_all(&f);
    }
    fn send(&mut self, from: usize, to: usize, text: String, told: String) {
        let p = &mut self.peers[from];
        p.sent += 1;
        self.waiting.push(Message { id: (from, p.sent), to, text, ms: p.ms + 1, told, nap: false, stream: 0 });
    }
    /// The worker with an event hears what an observer asked for.
    fn asked(&mut self, to: usize, o: &(String, String, String, Value)) {
        if !self.peers[to].exact { return }
        let mut who = json!({"id": o.0, "target": o.2});
        if !o.3["args"].is_null() { who["args"] = o.3["args"].clone() }
        self.tell(to, json!({"type": "observeradded", "function_id": o.1, "namespace": "default", "revision": 1, "observer": who}).to_string())
    }
    /// Gives whether that is a step of its work.
    fn heard(&mut self, from: usize, body: &[u8]) -> bool {
        let Ok(s) = serde_json::from_slice::<Said>(body) else { return false };
        match &*s.kind {
            "registerfunction" => {
                if let Some(id) = s.id {
                    for o in self.observers.iter().filter(|o| o.1 == id).cloned().collect::<Vec<_>>() { self.asked(from, &o) }
                    if !self.functions.contains_key(&id) { for o in self.observers.iter().filter(|o| o.1 == id).map(|o| o.0.clone()).collect::<Vec<_>>() { self.news(&o, "active", None) } }
                    self.functions.insert(id, from);
                }
                true
            }
            "with" => {
                let id = s.id.unwrap_or_default();
                let of = |v: Option<Value>| v.and_then(|v| v["function_id"].as_str().map(String::from)).unwrap_or_default();
                self.stands.push((id.clone(), of(s.source), of(s.target)));
                self.tell(from, json!({"type": "observeresult", "id": id, "state": "active"}).to_string());
                self.turns = true;
                true
            }
            "unobserve" => { let id = s.id.unwrap_or_default(); self.stands.retain(|o| o.0 != id); self.leave(&id); self.turns = true; true }
            // Who tells an event can refuse an observer.
            "observerack" => { if let (Some(id), Some(e)) = (s.id, s.error) { self.news(&id, "error", serde_json::from_str(e.get()).ok()); self.observers.retain(|o| o.0 != id); self.told.remove(&id); } false }
            "unregisterfunction" => { if let Some(id) = s.id { self.functions.remove(&id); } true }
            "observe" => {
                if let (Some(a), Some(b)) = (s.source.as_ref().and_then(|s| s["function_id"].as_str().map(String::from)), s.target.and_then(|t| t["function_id"].as_str().map(String::from))) {
                    // One that a function asks for while it runs waits for the answer.
                    let known = self.functions.contains_key(&a);
                    if let Some(id) = &s.id { self.tell(from, json!({"type": "observeresult", "id": id, "state": if known { "active" } else { "pending" }}).to_string()); }
                    let mut o = (s.id.unwrap_or_default(), a, b, s.source.unwrap_or_default());
                    if let Some(m) = s.metadata { o.3["metadata"] = serde_json::from_str(m.get()).unwrap_or_default() }
                    if s.told { self.told.insert(o.0.clone(), from); self.leave(&o.0); }
                    if let Some(to) = self.functions.get(&o.1).copied() { self.asked(to, &o) }
                    self.observers.push(o);
                    self.turns = true;
                }
                false
            }
            "invokefunction" => {
                let mut id = s.function_id.unwrap_or_default();
                // Through one observer: what it observes with is called, whatever the call names.
                let through = s.activation.as_ref().and_then(|a| a["observer_id"].as_str()).map(str::to_string);
                if let Some(o) = &through {
                    match self.observers.iter().find(|x| x.0 == *o) {
                        Some(x) => id = x.2.clone(),
                        None => { if let Some(c) = &s.invocation_id { self.tell(from, json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "error": {"code": "OBSERVER_NOT_ACTIVE", "message": format!("the observer `{o}` is not active")}}).to_string()); } return true }
                    }
                }
                let data = s.data.map_or("null", |d| d.get());
                let kind = s.action.as_ref().and_then(|a| a["type"].as_str()).unwrap_or("").to_string();
                let mut call = s.invocation_id.filter(|_| kind != "void");
                // The queue has it, and runs it later: nobody waits for what it gives.
                if kind == "enqueue" {
                    if let Some(c) = call.take() {
                        self.events += 1;
                        let receipt = format!("00000000-0000-4000-b000-{:012}", self.events);
                        self.tell(from, json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "result": {"messageReceiptId": receipt}}).to_string());
                    }
                }
                let mut who = s.caller.unwrap_or(json!({}));
                who["worker_name"] = if kind == "enqueue" { "queue".into() } else { self.names[from].clone().into() };
                let extra = format!(r#""caller":{who},{}{}{}"#, through.map_or(String::new(), |o| format!(r#""activation":{},"#, json!({"observer_id": o}))), s.baggage.map_or(String::new(), |b| format!(r#""baggage":{},"#, json!(b))), s.metadata.map_or(String::new(), |m| format!(r#""metadata":{},"#, m.get())));
                if id == "engine::test::sleep" {
                    // It wakes when its time has come, which can be before or after anything else that is on its way.
                    let ms: i64 = data.parse().unwrap_or(0);
                    if let Some(c) = call {
                        let text = json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "result": null}).to_string();
                        let name = &self.names[from];
                        let said = if ms < 0 { "nothing is on its way any more".into() } else if data == "\"write\"" { format!("{name} wrote a file") } else { format!("{name} slept for {ms} ms") };
                        self.send(from, from, text, said);
                        let m = self.waiting.last_mut().unwrap();
                        m.ms = if ms < 0 { i64::MAX } else { m.ms + ms - 1 };
                        m.nap = true;
                    }
                    return true;
                }
                if id == "engine::channels::create" {
                    if let Some(c) = call {
                        let n = self.streams.len() + 1;
                        let name = format!("00000000-0000-4000-9000-{n:012}");
                        self.streams.insert(name.clone(), (n, from, None, None));
                        let end = |d: &str| json!({"channel_id": name, "access_key": "test", "direction": d});
                        self.tell(from, json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "result": {"writer": end("write"), "reader": end("read")}}).to_string());
                    }
                    return true;
                }
                // The queue and the clock, unless the project has workers of its own with these names.
                let source = match &*id { "queue::publish" | "iii::durable::publish" => "queue::on-message", "cron::on-tick" => "cron::on-tick", _ => "" };
                if !source.is_empty() && !self.functions.contains_key(&id) && !self.stands.iter().any(|s| s.1 == id) {
                    let v: Value = serde_json::from_str(data).unwrap_or_default();
                    let (key, given) = if source == "queue::on-message" { ("topic", &v["data"]) } else { ("expression", &v) };
                    if let Some(c) = call { self.send(from, from, json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "result": if key == "topic" { &Value::Null } else { &v }}).to_string(), format!("{} calls {id} {}", self.names[from], short(data))); }
                    let mut groups = HashSet::new();
                    let heard: Vec<String> = self.observers.iter().filter(|o| o.1 == source && o.3["args"][key] == v[key] && matches(&o.3["filters"], &json!({"input": given, "output": given}), None) && o.3["args"]["group"].as_str().is_none_or(|g| groups.insert(g.to_string()))).map(|o| o.2.clone()).collect();
                    for target in heard { self.hand(from, source, &target, &given.to_string(), 3) }
                    return true;
                }
                if id.starts_with("engine::") && !self.stands.iter().any(|s| s.1 == id) {
                    if let Some(c) = call { self.tell(from, json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "result": null}).to_string()); }
                    return false;
                }
                let told = format!("{} calls {id} {}", self.names[from], short(data));
                let stand = self.stands.iter().rev().find(|s| s.1 == id).map(|s| s.2.clone());
                let told = if stand.is_some() { told + ", which the test answers" } else { told };
                match self.functions.get(stand.as_ref().unwrap_or(&id)).copied() {
                    Some(to) => {
                        // An event has no answer, and its observers hear of it all the same.
                        let quiet = call.is_none();
                        let call = call.or_else(|| { self.events += 1; Some(format!("00000000-0000-4000-a000-{:012}", self.events)) });
                        let with = call.as_ref().map_or(String::new(), |c| format!(r#""invocation_id":"{c}","#));
                        let text = format!(r#"{{"type":"invokefunction",{with}{extra}"function_id":{},"data":{data}}}"#, json!(stand.as_ref().unwrap_or(&id)));
                        if let Some(c) = call { self.calls.insert(c, Call { from, function: id, input: data.into(), to, quiet, again: None }); }
                        self.send(from, to, text, told);
                    }
                    None => if let Some(c) = call {
                        let text = json!({"type": "invocationresult", "invocation_id": c, "function_id": id, "error": {"code": "function_not_found", "message": format!("no worker of this test has `{id}`")}}).to_string();
                        self.send(from, from, text, format!("{told}, which nobody has"));
                    }
                }
                true
            }
            // One element at a time goes to the reader when it asks, and each is a message with a place in the order.
            "streamopen" => {
                // Who writes may be another worker than the one that made it, and comes after the reader asked.
                let id = s.invocation_id.unwrap_or_default();
                let Some(st) = self.streams.get_mut(&id) else { return true };
                st.1 = from;
                if let Some(text) = st.3.take() { let n = st.0; self.send(from, from, text, format!("stream {n} is wanted")); self.waiting.last_mut().unwrap().stream = n; }
                true
            }
            "streamread" | "streamclose" | "streamitem" | "streamend" => {
                let id = s.invocation_id.unwrap_or_default();
                let Some(st) = self.streams.get_mut(&id) else { return true };
                let reads = matches!(&*s.kind, "streamread" | "streamclose");
                if reads { st.2 = Some(from) }
                if s.kind == "streamread" { st.3 = Some(String::from_utf8_lossy(body).into_owned()) } else { st.3 = None }
                let (n, to) = (st.0, if reads { Some(st.1) } else { st.2 });
                let Some(to) = to else { return true };
                let who = &self.names[from];
                let told = match &*s.kind {
                    "streamread" => format!("{who} asks for the next element of stream {n}"),
                    "streamclose" => format!("{who} reads no more of stream {n}"),
                    "streamitem" => format!("stream {n} gives {} {}", self.names[to], short(s.data.map_or("", |d| d.get()))),
                    _ => format!("stream {n} ends"),
                };
                let text = String::from_utf8_lossy(body).into_owned();
                self.send(from, to, text, told);
                self.waiting.last_mut().unwrap().stream = n;
                true
            }
            "invocationresult" => {
                let Some(c) = s.invocation_id.and_then(|i| self.calls.remove(&i).map(|c| (i, c))) else { return true };
                let (id, call) = c;
                let error = s.error.filter(|e| e.get() != "null");
                if let Some((target, given, left)) = call.again {
                    // A message that fails comes again, a few times.
                    if error.is_some() && left > 0 { self.hand(call.from, &call.function, &target, &given, left - 1) }
                    return true;
                }
                let (key, value) = match error { Some(e) => ("error", e.get()), None => ("result", s.result.map_or("null", |r| r.get())) };
                let text = format!(r#"{{"type":"invocationresult","invocation_id":"{id}","function_id":{},"{key}":{value}}}"#, json!(call.function));
                if !call.quiet { self.send(call.to, call.from, text, format!("{} {} {} {}", self.names[call.from], if error.is_some() { "hears that" } else { "gets from" }, call.function, if error.is_some() { format!("failed: {}", short(value)) } else { short(value) })) }
                let json = |t: &str| serde_json::from_str::<Value>(t).unwrap_or_default();
                let all = |o: &Value| {
                    let wants = |k: &str| o["capture"].as_array().map_or(k != "error", |c| c.iter().any(|c| c == k) || c.is_empty() && k == "output");
                    let fires = if error.is_some() { wants("error") } else { wants("output") || wants("input") };
                    let mut seen = json!({"input": json(&call.input), "caller": {"worker_name": self.names[call.from]}});
                    seen[if error.is_some() { "error" } else { "output" }] = json(value);
                    fires && matches(&o["filters"], &seen, None)
                };
                let matched = s.matched.map(|m| json(m.get()));
                let after: Vec<(String, String, String, Value)> = self.observers.iter().filter(|o| o.1 == call.function && matched.as_ref().is_none_or(|m| m.as_array().is_some_and(|m| m.iter().any(|m| *m == *o.0))) && all(&o.3)).cloned().collect();
                let (status, part) = if error.is_some() { ("error", "error") } else { ("success", "output") };
                for (who, _, target, asked) in after {
                    let Some(to) = self.functions.get(&target).copied() else { continue };
                    // Those of `observe(..)` have an id that the program chose, and its metadata goes along.
                    let own = if self.told.contains_key(&who) { format!(r#""observer_id":{},"#, json!(who)) } else { String::new() };
                    let with = match &asked["metadata"] { Value::Null => String::new(), m => format!(r#""metadata":{m},"#) };
                    let text = format!(r#"{{"type":"invokefunction","function_id":{},{with}"data":{{{own}"function_id":{},"invocation_id":"{id}","activation_id":"{id}","status":"{status}","input":{},"{part}":{value},"caller":{{"worker_name":{}}},"observe_depth":1}}}}"#, json!(target), json!(call.function), call.input, json!(self.names[call.from]));
                    self.send(call.to, to, text, format!("{target} runs after {}", call.function));
                }
                true
            }
            _ => false,
        }
    }
}
impl Mesh {
    /// Gives a message of a queue, or a tick, to one who observes it.
    fn hand(&mut self, from: usize, source: &str, target: &str, given: &str, left: u32) {
        let Some(to) = self.functions.get(target).copied() else { return };
        self.events += 1;
        let id = format!("00000000-0000-4000-c000-{:012}", self.events);
        let text = format!(r#"{{"type":"invokefunction","invocation_id":"{id}","function_id":{},"data":{{"function_id":"{source}","invocation_id":"{id}","activation_id":"{id}","status":"success","input":{given},"output":{given},"caller":{{"worker_name":"{}"}},"observe_depth":1}}}}"#, json!(target), source.split("::").next().unwrap());
        self.calls.insert(id, Call { from, function: source.into(), input: given.into(), to, quiet: true, again: Some((target.into(), given.into(), left)) });
        self.send(from, to, text, format!("{target} runs after {source} {}", short(given)));
    }
}
impl Mesh {
    /// Tells who started it with `observe(..)` what became of an observer.
    fn news(&mut self, id: &str, state: &str, why: Option<Value>) {
        let Some(&to) = self.told.get(id) else { return };
        let mut m = json!({"type": "observerstatechanged", "id": id, "state": state, "fires": 0});
        if let Some(w) = why { m["reason"] = w }
        self.send(to, to, m.to_string(), format!("the observer {id} is {state}"));
    }
    /// An observer goes, and who tells the event hears of it.
    fn leave(&mut self, id: &str) {
        let Some(i) = self.observers.iter().position(|o| o.0 == id) else { return };
        let o = self.observers.remove(i);
        let Some(&from) = self.told.get(id) else { return };
        if let Some(to) = self.functions.get(&o.1).copied().filter(|t| self.peers[*t].exact) { self.send(from, to, json!({"type": "observerremoved", "function_id": o.1, "namespace": "default", "revision": 1, "id": id}).to_string(), format!("the observer {id} of {} goes", o.1)) }
    }
}
/// Whether the engine would send this call to an observer with these filters.
fn matches(f: &Value, seen: &Value, item: Option<&Value>) -> bool {
    let Some(f) = f.as_object() else { return true };
    let at = |path: &str| {
        let mut v = seen;
        let mut parts = path.replace("\\.", "\u{1}").split('.').map(|p| p.replace('\u{1}', ".")).collect::<Vec<_>>().into_iter();
        if path.starts_with('@') { v = item?; parts.next(); }
        for p in parts { v = v.as_object()?.get(&p)? }
        Some(v)
    };
    f.iter().all(|(k, w)| match &**k {
        "$and" => w.as_array().is_some_and(|a| a.iter().all(|f| matches(f, seen, item))),
        "$or" => w.as_array().is_some_and(|a| a.iter().any(|f| matches(f, seen, item))),
        "$not" => !matches(w, seen, item),
        path => { let v = at(path); w.as_object().is_some_and(|o| o.iter().all(|(op, w)| is(op, v, w, seen))) }
    })
}
fn is(op: &str, v: Option<&Value>, w: &Value, seen: &Value) -> bool {
    let same = |a: &Value, b: &Value| a == b || matches!((a.as_f64(), b.as_f64()), (Some(a), Some(b)) if a == b);
    let order = || match (v?, w) { (Value::String(a), Value::String(b)) => Some(a.cmp(b)), (a, b) => a.as_f64()?.partial_cmp(&b.as_f64()?) };
    use std::cmp::Ordering::*;
    match op {
        "$exists" => v.is_some() == (w == true),
        "$eq" => v.is_some_and(|v| same(v, w)),
        "$ne" => !v.is_some_and(|v| same(v, w)),
        "$in" => v.is_some_and(|v| w.as_array().is_some_and(|w| w.iter().any(|w| same(v, w)))),
        "$nin" => !is("$in", v, w, seen),
        "$gt" => order() == Some(Greater),
        "$lt" => order() == Some(Less),
        "$gte" => matches!(order(), Some(Greater | Equal)),
        "$lte" => matches!(order(), Some(Less | Equal)),
        "$prefix" => matches!((v, w), (Some(Value::String(a)), Value::String(b)) if a.starts_with(&**b)),
        "$any" => v.and_then(|v| v.as_array()).is_some_and(|a| a.iter().any(|x| if w.as_object().is_some_and(|w| w.keys().any(|k| k.starts_with('@'))) { matches(w, seen, Some(x)) } else { w.as_object().is_some_and(|o| o.iter().all(|(op, w)| is(op, Some(x), w, seen))) })),
        _ => false,
    }
}
fn short(v: &str) -> String {
    if v.chars().count() <= 90 { return v.into() }
    v.chars().take(87).collect::<String>() + "..."
}

impl Peer {
    /// The next frame. `None`: nothing came in the time that there was.
    fn read(&mut self) -> Result<Option<(u8, Vec<u8>)>, Gone> {
        let mut whole: Option<(u8, Vec<u8>)> = None;
        loop {
            while let Some((op, end, body)) = next(&self.rx[self.at..]) {
                self.at += end;
                if self.at == self.rx.len() { self.rx.clear(); self.at = 0 }
                let (fin, op) = (op & 128 != 0, op & 15);
                match (&mut whole, op) {
                    (Some((_, b)), 0) => { b.extend(body); if fin { return Ok(whole) } }
                    _ if fin => return Ok(Some((op, body))),
                    _ => whole = Some((op, body)),
                }
            }
            let mut b = [0u8; 65536];
            match self.stream.read(&mut b) {
                Ok(0) => return Err(Gone),
                Ok(n) => self.rx.extend(&b[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(Gone),
            }
        }
    }
}
/// First byte, length of all of it, and what is in it.
fn next(b: &[u8]) -> Option<(u8, usize, Vec<u8>)> {
    let (first, len) = (*b.first()?, *b.get(1)?);
    let (n, mut h) = match len & 127 {
        126 => (u16::from_be_bytes(b.get(2..4)?.try_into().ok()?) as usize, 4),
        127 => (u64::from_be_bytes(b.get(2..10)?.try_into().ok()?) as usize, 10),
        n => (n as usize, 2),
    };
    let mask: [u8; 4] = if len & 128 != 0 { h += 4; b.get(h - 4..h)?.try_into().ok()? } else { [0; 4] };
    let mut body = b.get(h..h.checked_add(n)?)?.to_vec();
    for (i, x) in body.iter_mut().enumerate() { *x ^= mask[i & 3] }
    Some((first, h + n, body))
}
fn frame(op: u8, body: &[u8]) -> Vec<u8> {
    let mut f = vec![0x80 | op];
    match body.len() {
        n @ 0..126 => f.push(n as u8),
        n @ 126..65536 => { f.push(126); f.extend((n as u16).to_be_bytes()) }
        n => { f.push(127); f.extend((n as u64).to_be_bytes()) }
    }
    f.extend(body);
    f
}
/// The opening of a WebSocket: gives the number in its path, and what came after it.
fn greet(s: &mut TcpStream) -> Option<(usize, Vec<u8>)> {
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let (mut b, mut part) = (vec![], [0u8; 4096]);
    let end = loop {
        if let Some(i) = b.windows(4).position(|w| w == b"\r\n\r\n") { break i + 4 }
        match s.read(&mut part).ok()? { 0 => return None, n => b.extend(&part[..n]) }
    };
    let head = String::from_utf8_lossy(&b[..end]).into_owned();
    let who = head.split(' ').nth(1)?.trim_start_matches('/').split(['?', '/']).next()?.parse().ok()?;
    let key = head.lines().find_map(|l| l.split_once(':').filter(|h| h.0.eq_ignore_ascii_case("sec-websocket-key")).map(|h| h.1.trim().to_string()))?;
    let accept = base64(&sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()));
    s.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).ok()?;
    s.set_read_timeout(None).ok()?;
    Some((who, b[end..].to_vec()))
}
fn sha1(m: &[u8]) -> [u8; 20] {
    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut b = m.to_vec();
    b.push(0x80);
    while b.len() % 64 != 56 { b.push(0) }
    b.extend((m.len() as u64 * 8).to_be_bytes());
    for part in b.chunks(64) {
        let mut w: VecDeque<u32> = part.chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect();
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for i in 0..80 {
            let (f, k) = match i / 20 { 0 => (b & c | !b & d, 0x5a827999), 1 => (b ^ c ^ d, 0x6ed9eba1), 2 => (b & c | b & d | c & d, 0x8f1bbcdc), _ => (b ^ c ^ d, 0xca62c1d6u32) };
            let x = w[0];
            w.push_back((w[13] ^ w[8] ^ w[2] ^ x).rotate_left(1));
            w.pop_front();
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(x);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (h, x) in h.iter_mut().zip([a, b, c, d, e]) { *h = h.wrapping_add(x) }
    }
    let mut out = [0; 20];
    for (o, h) in out.chunks_mut(4).zip(h) { o.copy_from_slice(&h.to_be_bytes()) }
    out
}
fn base64(b: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in b.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 { s.push(if i <= c.len() { A[(v >> (18 - 6 * i) & 63) as usize] as char } else { '=' }) }
    }
    s
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_key_of_the_standard() {
        assert_eq!(base64(&sha1(b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11")), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
