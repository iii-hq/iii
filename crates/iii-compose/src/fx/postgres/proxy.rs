// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the worker dials: a listener on the loopback of the host that passes
//! each connection to the test server, byte for byte, and reads the protocol on
//! the way ([`wire`]).
//!
//! It answers three things itself: no TLS (`N`), a role that the check cannot
//! watch, and one connection too many. Between two steps, when a session waits
//! for the worker in no transaction, [`Proxy::settle`] asks its server process
//! to give its counters. The worker sees nothing of it: the statement has a name
//! of its own, and its answer stays here.
//!
//! From the end of a step to the start of the next one ([`Proxy::open`]) nothing
//! of the worker reaches the server: it waits, and the next step has it. So each
//! statement with an answer is in the evidence of a step, also after the last one.
//!
//! The port has no secret, as the ones of the mocks: a process of the host can
//! connect, and needs a login of the setup file.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use super::admin::{ADMIN, READER};
use super::relay::Relay;
use super::wire::{self, Counts, Session, Start};

/// The most connections of the worker at a time. The server allows more.
pub const CONNECTIONS_MAX: usize = 50;
/// The address that a connection of the worker has in the VM (see `pg_hba.conf`).
pub const WORKER_FROM: &str = "127.0.0.1";

/// The most bytes of a name in the server.
const NAME_MAX: usize = 63;
/// The first byte of a TLS handshake.
const TLS_HANDSHAKE: u8 = 0x16;
const GREETING: Duration = Duration::from_secs(30);
/// How long a step waits for the statements that still run, and for an open transaction.
const SETTLE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(5);
/// The answer to the statement of the check.
const FLUSH: Duration = Duration::from_secs(5);
const FLUSH_MAX: usize = 1 << 16;
const FLUSH_SQL: &str = "SELECT pg_catalog.pg_stat_force_next_flush()";
const FLUSH_NAME: &str = "iii-fx-flush";
/// The message that ends a session.
const TERMINATE: [u8; 5] = [b'X', 0, 0, 0, 4];

/// What one session did in a step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub counts: Counts,
    /// It answered all, and gave its counters. False: a statement still ran, or a
    /// transaction was open.
    pub settled: bool,
}

/// The listener of a fixture. Dropping it closes each connection.
pub struct Proxy {
    /// Its port on 127.0.0.1.
    pub port: u16,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Shared {
    relay: Arc<Relay>,
    /// The port of the server in the VM.
    server_port: u16,
    database: String,
    links: Mutex<Vec<Arc<Link>>>,
    /// No step is open: a new session waits. It changes under the lock of `links`.
    held: watch::Sender<bool>,
}

/// A session with its server side.
struct Link {
    state: Mutex<State>,
    /// Who holds it can write to the server: the worker's bytes, or the check's statement.
    to_server: tokio::sync::Mutex<OwnedWriteHalf>,
    /// Its step ended: what the worker sends waits for the next one.
    held: watch::Sender<bool>,
    /// The worker is gone; the server still ends its part.
    closing: AtomicBool,
    closed: AtomicBool,
    /// The last counts were taken after it closed.
    taken: AtomicBool,
}

#[derive(Default)]
struct State {
    session: Session,
    /// The statement of the check runs.
    flush: Option<Flush>,
}

/// The answer to the statement of the check, until `ReadyForQuery`.
struct Flush {
    held: Vec<u8>,
    refused: bool,
    done: oneshot::Sender<bool>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Proxy {
    /// Passes each connection to `server_port` of the VM behind `relay`.
    pub async fn start(
        relay: Arc<Relay>,
        server_port: u16,
        database: String,
    ) -> std::io::Result<Proxy> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            relay,
            server_port,
            database,
            links: Mutex::default(),
            held: watch::Sender::new(false),
        });
        let task = iii_compose_base::task::spawn(accept(listener, shared.clone()));
        Ok(Proxy { port, shared, task })
    }

    /// Waits until the server answered each session and ended its transaction,
    /// makes its processes give their counters, and takes what each session did
    /// since the last time. From here the worker waits for [`Proxy::open`].
    pub async fn settle(&self) -> Vec<Seen> {
        let links = {
            let links = lock(&self.shared.links);
            self.shared.held.send_replace(true);
            links.clone()
        };
        let until = Instant::now() + SETTLE;
        let seen = futures::future::join_all(links.iter().map(|link| link.settle(until))).await;
        // One that closed after its turn stays for the next step.
        lock(&self.shared.links).retain(|link| !link.taken.load(Ordering::Acquire));
        seen
    }

    /// Starts a step: what the worker sent since the last one goes on.
    pub fn open(&self) {
        let links = lock(&self.shared.links);
        self.shared.held.send_replace(false);
        for link in links.iter() {
            link.held.send_replace(false);
        }
    }
}

impl Link {
    async fn settle(&self, until: Instant) -> Seen {
        let mut flushed = false;
        let settled = loop {
            if self.closed.load(Ordering::Acquire) {
                // The process gave its counters at its end.
                self.taken.store(true, Ordering::Release);
                break true;
            }
            // A driver can have more to do after the call: it ends a transaction that the function
            // dropped, or asks if the connection is alive.
            let idle = !self.closing.load(Ordering::Acquire) && lock(&self.state).session.idle();
            if idle && let Some(answered) = self.flush().await {
                flushed = answered;
                break answered;
            }
            if Instant::now() >= until {
                // One that did not log in did nothing.
                break !lock(&self.state).session.started();
            }
            tokio::time::sleep(POLL).await;
        };
        self.held.send_replace(true);
        let mut state = lock(&self.state);
        let mut counts = state.session.take();
        // The ledger has the statement of the check too.
        counts.recorded += u64::from(flushed);
        Seen { counts, settled }
    }

    /// Runs [`FLUSH_SQL`] in the session. False: it did not answer. None: the worker was faster,
    /// and the session is not idle any more.
    async fn flush(&self) -> Option<bool> {
        // The worker can hold the way to the server: it sends and does not read.
        let Ok(mut server) = tokio::time::timeout(FLUSH, self.to_server.lock()).await else {
            return Some(false);
        };
        let done = {
            let mut state = lock(&self.state);
            if !state.session.idle() {
                return None;
            }
            // Before the way is free again.
            self.held.send_replace(true);
            let (send, done) = oneshot::channel();
            state.flush = Some(Flush {
                held: Vec::new(),
                refused: false,
                done: send,
            });
            done
        };
        let answer = async {
            server.write_all(&flush_messages()).await.ok()?;
            done.await.ok()
        };
        match tokio::time::timeout(FLUSH, answer).await {
            Ok(answer) => Some(answer.unwrap_or(false)),
            Err(_) => {
                // The session is not in step any more: it ends.
                let _ = server.shutdown().await;
                Some(false)
            }
        }
    }

    /// The way to the server for `bytes` of the worker, in a step. The end of a
    /// session does not wait: a client that stops waits for its answer.
    async fn way(&self, bytes: &[u8]) -> tokio::sync::MutexGuard<'_, OwnedWriteHalf> {
        let mut held = self.held.subscribe();
        loop {
            let server = self.to_server.lock().await;
            if !*held.borrow_and_update()
                || (bytes == TERMINATE && lock(&self.state).session.quiet())
            {
                return server;
            }
            drop(server);
            let _ = held.changed().await;
        }
    }
}

/// The statement of the check. With names of its own, it leaves the unnamed
/// statement of the worker as it is.
fn flush_messages() -> Vec<u8> {
    let name = FLUSH_NAME.as_bytes();
    let parts: [(u8, Vec<u8>); 6] = [
        (
            b'P',
            [name, b"\0", FLUSH_SQL.as_bytes(), b"\0", &[0, 0]].concat(),
        ),
        (
            b'B',
            [name, b"\0", name, b"\0", &[0, 0, 0, 0, 0, 0]].concat(),
        ),
        (b'E', [name, b"\0", &[0, 0, 0, 0]].concat()),
        (b'C', [b"P", name, b"\0"].concat()),
        (b'C', [b"S", name, b"\0"].concat()),
        (b'S', Vec::new()),
    ];
    parts
        .iter()
        .flat_map(|(tag, body)| wire::message(*tag, body))
        .collect()
}

async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let full = connections.len() >= CONNECTIONS_MAX;
                connections.spawn(serve(stream, shared.clone(), full));
                // A flood of connections does not make a task for each one.
                while connections.len() > CONNECTIONS_MAX * 2 {
                    connections.join_next().await;
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn serve(mut worker: TcpStream, shared: Arc<Shared>, full: bool) {
    let _ = worker.set_nodelay(true);
    let greeting = tokio::time::timeout(GREETING, greet(&mut worker)).await;
    let Ok(Some((packet, start))) = greeting else {
        return;
    };
    let refused = match &start {
        _ if full => Some((
            "53300",
            format!("the check allows {CONNECTIONS_MAX} connections at a time to a test database"),
        )),
        // The server cuts it, and logs in to the one with the shorter name.
        Start::Session { user, database } if user.len().max(database.len()) > NAME_MAX => Some((
            "42622",
            format!("a name of a role or a database has at most {NAME_MAX} bytes"),
        )),
        Start::Session { user, .. } if [ADMIN, READER].contains(&user.as_str()) => Some((
            "28000",
            format!(
                "the role \"{user}\" is one of the check: log in with a role that the setup file makes"
            ),
        )),
        Start::Session { database, .. } if *database != shared.database => Some((
            "3D000",
            format!(
                "the test server has only the database \"{}\", and not \"{database}\"",
                shared.database
            ),
        )),
        _ => None,
    };
    if let Some((code, text)) = refused {
        let _ = worker.write_all(&wire::fatal(code, &text)).await;
        return;
    }
    if start != Start::Cancel {
        let _ = shared.held.subscribe().wait_for(|held| !held).await;
    }
    let mut server = match shared.relay.dial(shared.server_port, WORKER_FROM).await {
        Ok(server) => server,
        Err(why) => {
            let text = format!("the test database does not answer: {why}");
            let _ = worker.write_all(&wire::fatal("57P03", &text)).await;
            return;
        }
    };
    if server.write_all(&packet).await.is_err() {
        return;
    }
    if start == Start::Cancel {
        // The server closes when it is done.
        let _ = tokio::time::timeout(FLUSH, server.read_u8()).await;
        return;
    }
    let (from_worker, to_worker) = worker.into_split();
    let (from_server, to_server) = server.into_split();
    let link = {
        let mut links = lock(&shared.links);
        let link = Arc::new(Link {
            state: Mutex::default(),
            to_server: tokio::sync::Mutex::new(to_server),
            // The step can end while the relay dials.
            held: watch::Sender::new(*shared.held.borrow()),
            closing: false.into(),
            closed: false.into(),
            taken: false.into(),
        });
        links.push(link.clone());
        link
    };
    let _closed = Closed(link.clone());
    tokio::select! {
        () = async {
            asks(from_worker, &link).await;
            link.closing.store(true, Ordering::Release);
            let _ = link.to_server.lock().await.shutdown().await;
            std::future::pending::<()>().await;
        } => {}
        () = answers(from_server, to_worker, &link) => {}
    }
}

/// Marks the link when its task ends, also when it is dropped.
struct Closed(Arc<Link>);

impl Drop for Closed {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        lock(&self.0.state).flush = None;
    }
}

/// Reads the first packet that is no question for encryption, and answers `N` to those.
async fn greet(worker: &mut TcpStream) -> Option<(Vec<u8>, Start)> {
    loop {
        let mut head = [0u8; 4];
        worker.read_exact(&mut head).await.ok()?;
        if head[0] == TLS_HANDSHAKE {
            return None; // TLS with no question first: the client says that it failed
        }
        let length = u32::from_be_bytes(head) as usize;
        if !(8..=wire::START_MAX).contains(&length) {
            return None;
        }
        let mut packet = head.to_vec();
        packet.resize(length, 0);
        worker.read_exact(&mut packet[4..]).await.ok()?;
        match wire::start_of(&packet[4..]).ok()? {
            Start::Encryption => worker.write_all(b"N").await.ok()?,
            start => return Some((packet, start)),
        }
    }
}

/// The bytes of the worker, to the server.
async fn asks(mut worker: OwnedReadHalf, link: &Link) {
    let mut buffer = vec![0u8; 16 * 1024];
    while let Ok(n) = worker.read(&mut buffer).await {
        if n == 0 {
            return;
        }
        let mut server = link.way(&buffer[..n]).await;
        if lock(&link.state).session.sent(&buffer[..n]).is_err()
            || server.write_all(&buffer[..n]).await.is_err()
            || lock(&link.state).session.over()
        {
            return;
        }
    }
}

/// The bytes of the server, to the worker, until the server closes: also after
/// the worker is gone.
async fn answers(mut server: OwnedReadHalf, mut worker: OwnedWriteHalf, link: &Link) {
    let mut buffer = vec![0u8; 16 * 1024];
    let mut gone = false;
    while let Ok(n) = server.read(&mut buffer).await {
        if n == 0 {
            return;
        }
        let Ok(bytes) = lock(&link.state).answered(&buffer[..n]) else {
            return;
        };
        if !gone && worker.write_all(&bytes).await.is_err() {
            gone = true;
        }
        // `nc` in the VM does not say that the server closed, while this side is open.
        if !gone && lock(&link.state).session.over() {
            gone = true;
            link.closing.store(true, Ordering::Release);
            let _ = worker.shutdown().await;
            if let Ok(mut server) = tokio::time::timeout(FLUSH, link.to_server.lock()).await {
                let _ = server.shutdown().await;
            }
        }
    }
}

impl State {
    /// What of `bytes` is for the worker.
    fn answered(&mut self, bytes: &[u8]) -> Result<Vec<u8>, wire::Broken> {
        let Some(mut flush) = self.flush.take() else {
            self.session.answered(bytes)?;
            return Ok(bytes.to_vec());
        };
        flush.held.extend(bytes);
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(&[tag, a, b, c, d]) = flush.held.get(at..at + 5) {
            let length = u32::from_be_bytes([a, b, c, d]) as usize;
            let end = at + 1 + length.max(4);
            let Some(whole) = flush.held.get(at..end) else {
                break;
            };
            match tag {
                b'N' | b'A' | b'S' => out.extend(whole),
                b'E' => flush.refused = true,
                b'Z' => {
                    // What follows is a message of the server for the worker.
                    let rest = flush.held.split_off(end);
                    self.session.answered(&rest)?;
                    out.extend(rest);
                    let _ = flush.done.send(!flush.refused);
                    return Ok(out);
                }
                _ => {}
            }
            at = end;
        }
        flush.held.drain(..at);
        if flush.held.len() > FLUSH_MAX {
            return Err(wire::Broken);
        }
        self.flush = Some(flush);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guest in this process: it answers the relay and joins each connection to `server`.
    async fn guest(relay: &Relay, server: u16) -> JoinHandle<()> {
        let (token, host) = (relay.token.clone(), relay.port);
        let hello = move |id: String| {
            let token = token.clone();
            async move {
                let mut stream = TcpStream::connect(("127.0.0.1", host))
                    .await
                    .expect("the relay");
                stream
                    .write_all(format!("{token} {id}\n").as_bytes())
                    .await
                    .expect("hello");
                stream
            }
        };
        let control = hello("0".into()).await;
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut asks = tokio::io::BufReader::new(control).lines();
            while let Ok(Some(ask)) = asks.next_line().await {
                let id = ask.split(' ').next().expect("an id").to_string();
                assert_eq!(ask, format!("{id} 5432 {WORKER_FROM}"));
                let mut out = hello(id).await;
                let mut server = TcpStream::connect(("127.0.0.1", server))
                    .await
                    .expect("the server");
                tokio::spawn(
                    async move { tokio::io::copy_bidirectional(&mut out, &mut server).await },
                );
            }
        })
    }

    /// Reads one message of either side.
    async fn next(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let tag = stream.read_u8().await.expect("a tag");
        let length = stream.read_u32().await.expect("a length") as usize;
        let mut body = vec![0; length - 4];
        stream.read_exact(&mut body).await.expect("a body");
        (tag, body)
    }

    async fn login(port: u16, user: &str, database: &str) -> TcpStream {
        let mut client = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("the proxy");
        client
            .write_all(&wire::start_packet(user, database))
            .await
            .expect("the start");
        client
    }

    /// The proxy before a listener, which is the server.
    async fn bench() -> (TcpListener, Proxy, JoinHandle<()>) {
        let server = TcpListener::bind(("127.0.0.1", 0)).await.expect("a server");
        let relay = Arc::new(Relay::start().await.expect("the relay"));
        let guest = guest(&relay, server.local_addr().expect("an address").port()).await;
        assert!(relay.up(Duration::from_secs(5)).await);
        let proxy = Proxy::start(relay, 5432, "shop".into())
            .await
            .expect("the proxy");
        (server, proxy, guest)
    }

    /// The server side of a login.
    async fn accepted(server: &TcpListener) -> TcpStream {
        let (mut stream, _) = server.accept().await.expect("a connection");
        let length = stream.read_u32().await.expect("a length") as usize;
        let mut body = vec![0; length - 4];
        stream.read_exact(&mut body).await.expect("a start");
        let login = [
            wire::message(b'R', &[0; 4]),
            wire::message(b'K', &[0, 0, 0, 7, 0, 0, 0, 0]),
            wire::message(b'Z', b"I"),
        ];
        stream.write_all(&login.concat()).await.expect("a login");
        stream
    }

    #[tokio::test]
    async fn a_session_goes_through_and_the_check_asks_in_between() {
        let (server, proxy, _guest) = bench().await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port))
            .await
            .expect("the proxy");
        // SSLRequest: no TLS, and the client goes on.
        client
            .write_all(&[0, 0, 0, 8, 4, 210, 22, 47])
            .await
            .expect("SSLRequest");
        assert_eq!(client.read_u8().await.expect("an answer"), b'N');
        client
            .write_all(&wire::start_packet("app", "shop"))
            .await
            .expect("the start");
        let mut backend = accepted(&server).await;
        for tag in *b"RKZ" {
            assert_eq!(next(&mut client).await.0, tag);
        }

        // A statement that still runs when the step ends: the step waits for it.
        client
            .write_all(&wire::message(b'Q', b"DELETE\0"))
            .await
            .expect("a query");
        assert_eq!(next(&mut backend).await.0, b'Q');
        let work = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let answer = [
                wire::message(b'C', b"DELETE 1\0"),
                wire::message(b'Z', b"I"),
            ];
            backend
                .write_all(&answer.concat())
                .await
                .expect("an answer");
            // Then the statement of the check, with a notice for the worker in its answer.
            for tag in *b"PBECCS" {
                assert_eq!(next(&mut backend).await.0, tag);
            }
            let answer = [
                wire::message(b'1', b""),
                wire::message(b'D', &[0; 6]),
                wire::message(b'N', b"notice"),
                wire::message(b'C', b"SELECT 1\0"),
                wire::message(b'Z', b"I"),
            ]
            .concat();
            for part in answer.chunks(4) {
                backend.write_all(part).await.expect("an answer");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let (seen, ()) = tokio::join!(proxy.settle(), work);
        let expected = Seen {
            // One is the statement of the check.
            counts: Counts {
                statements: 1,
                recorded: 2,
                ..Counts::default()
            },
            settled: true,
        };
        assert_eq!(seen, [expected]);
        // The worker sees its own answer and the notice.
        for tag in *b"CZN" {
            assert_eq!(next(&mut client).await.0, tag);
        }

        // Between two steps the server gets nothing: no statement, and no new session.
        client
            .write_all(&wire::message(b'Q', b"BEGIN\0"))
            .await
            .expect("a query");
        let mut late = login(proxy.port, "app", "shop").await;
        let nothing = Duration::from_millis(100);
        let mut byte = [0; 1];
        let early = tokio::time::timeout(nothing, async {
            tokio::select! {
                _ = backend.peek(&mut byte) => "a statement",
                _ = server.accept() => "a session",
            }
        });
        assert_eq!(early.await.ok(), None);
        proxy.open();
        assert_eq!(next(&mut backend).await, (b'Q', b"BEGIN\0".to_vec()));
        let mut late_backend = accepted(&server).await;
        for tag in *b"RKZ" {
            assert_eq!(next(&mut late).await.0, tag);
        }
        // In a transaction the check asks nothing, and says so.
        let answer = [wire::message(b'C', b"BEGIN\0"), wire::message(b'Z', b"T")];
        backend
            .write_all(&answer.concat())
            .await
            .expect("an answer");
        assert_eq!(
            (next(&mut client).await.0, next(&mut client).await.0),
            (b'C', b'Z')
        );
        let late_flush = async {
            for tag in *b"PBECCS" {
                assert_eq!(next(&mut late_backend).await.0, tag);
            }
            let answer = wire::message(b'Z', b"I");
            late_backend.write_all(&answer).await.expect("an answer");
        };
        let (seen, ()) = tokio::join!(proxy.settle(), late_flush);
        let settled: Vec<bool> = seen.iter().map(|seen| seen.settled).collect();
        assert_eq!(settled, [false, true]);

        // The end of a session does not wait for a step.
        late.write_all(&TERMINATE).await.expect("the end");
        assert_eq!(next(&mut late_backend).await.0, b'X');
        // The client waits for the end, and so does the VM.
        assert_eq!(late_backend.read(&mut [0; 8]).await.expect("the end"), 0);
        drop(late_backend);
        assert_eq!(late.read(&mut [0; 8]).await.expect("the end"), 0);
        drop(late);

        // The worker goes: the server ends its part, and the link is gone after the step.
        drop(client);
        assert_eq!(backend.read(&mut [0; 8]).await.expect("the end"), 0);
        drop(backend);
        let seen = proxy.settle().await;
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|seen| seen.settled));
        assert_eq!(proxy.settle().await, []);
    }

    /// The server ends a session with a fatal error, and nobody closes first.
    #[tokio::test]
    async fn a_fatal_error_ends_both_sides() {
        let (server, proxy, _guest) = bench().await;
        let mut client = login(proxy.port, "app", "shop").await;
        let mut backend = accepted(&server).await;
        for tag in *b"RKZ" {
            assert_eq!(next(&mut client).await.0, tag);
        }
        let error = wire::fatal("57P01", "terminating connection");
        backend.write_all(&error).await.expect("an error");
        assert_eq!(next(&mut client).await.0, b'E');
        assert_eq!(client.read(&mut [0; 8]).await.expect("the end"), 0);
        assert_eq!(backend.read(&mut [0; 8]).await.expect("the end"), 0);
        drop(backend);
        assert!(proxy.settle().await.iter().all(|seen| seen.settled));
    }

    /// `sqlx` ends a dropped transaction in the background, after the call.
    #[tokio::test]
    async fn a_step_waits_for_the_end_of_a_transaction() {
        let (server, proxy, _guest) = bench().await;
        let mut client = login(proxy.port, "app", "shop").await;
        let mut backend = accepted(&server).await;
        for tag in *b"RKZ" {
            assert_eq!(next(&mut client).await.0, tag);
        }
        let begin = wire::message(b'Q', b"BEGIN\0");
        client.write_all(&begin).await.expect("a query");
        assert_eq!(next(&mut backend).await.0, b'Q');
        let answer = [wire::message(b'C', b"BEGIN\0"), wire::message(b'Z', b"T")].concat();
        backend.write_all(&answer).await.expect("an answer");
        for tag in *b"CZ" {
            assert_eq!(next(&mut client).await.0, tag);
        }
        let late = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let end = wire::message(b'Q', b"ROLLBACK\0");
            client.write_all(&end).await.expect("a query");
            assert_eq!(next(&mut backend).await, (b'Q', b"ROLLBACK\0".to_vec()));
            let answer = [
                wire::message(b'C', b"ROLLBACK\0"),
                wire::message(b'Z', b"I"),
            ]
            .concat();
            backend.write_all(&answer).await.expect("an answer");
            for tag in *b"PBECCS" {
                assert_eq!(next(&mut backend).await.0, tag);
            }
            let answer = wire::message(b'Z', b"I");
            backend.write_all(&answer).await.expect("an answer");
        };
        let (seen, ()) = tokio::join!(proxy.settle(), late);
        assert!(seen[0].settled);
        assert_eq!(seen[0].counts.statements, 2);
    }

    #[tokio::test]
    async fn the_proxy_refuses_with_a_text() {
        let (_server, proxy, _guest) = bench().await;
        for (user, database, expected) in [
            (
                ADMIN,
                "shop",
                "the role \"iii_fx_admin\" is one of the check",
            ),
            (
                "app",
                "other",
                "has only the database \"shop\", and not \"other\"",
            ),
            // The server cuts a name at 63 bytes.
            (&"p".repeat(64), "shop", "has at most 63 bytes"),
        ] {
            let (tag, body) = next(&mut login(proxy.port, user, database).await).await;
            let text = wire::error_field(&body, b'M').expect("a text");
            assert!(tag == b'E' && text.contains(expected), "{text}");
        }
        // Not the protocol: it closes.
        for bytes in [
            &b"GET / HTTP/1.1\r\n"[..],
            &[0x16, 3, 1, 0, 5],
            &[0, 0, 0, 1, 0, 0, 0, 0],
        ] {
            let mut raw = TcpStream::connect(("127.0.0.1", proxy.port))
                .await
                .expect("the proxy");
            raw.write_all(bytes).await.expect("bytes");
            assert!(!matches!(raw.read(&mut [0; 8]).await, Ok(1..)));
        }
        assert_eq!(proxy.settle().await, []);
    }

    #[tokio::test]
    async fn one_connection_too_many() {
        let (server, proxy, _guest) = bench().await;
        let mut open = Vec::new();
        for _ in 0..CONNECTIONS_MAX {
            let client = login(proxy.port, "app", "shop").await;
            open.push((client, accepted(&server).await));
        }
        let (_, body) = next(&mut login(proxy.port, "app", "shop").await).await;
        let text = wire::error_field(&body, b'M').expect("a text");
        assert!(text.contains("50 connections at a time"), "{text}");
    }

    #[tokio::test]
    async fn the_relay_takes_its_own_guest_only() {
        let relay = Relay::start().await.expect("the relay");
        let mut stranger = TcpStream::connect(("127.0.0.1", relay.port))
            .await
            .expect("the relay");
        stranger.write_all(b"wrong 0\n").await.expect("a line");
        assert!(!matches!(stranger.read(&mut [0; 8]).await, Ok(1..)));
        let mut long = TcpStream::connect(("127.0.0.1", relay.port))
            .await
            .expect("the relay");
        let _ = long.write_all(&[b'x'; 4096]).await;
        assert!(!matches!(long.read(&mut [0; 8]).await, Ok(1..)));
        assert!(!relay.up(Duration::from_millis(50)).await);
    }
}
