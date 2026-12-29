// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the worker dials: a listener on the loopback of the host that passes each connection to
//! the server, byte for byte. It does not know the protocol. It counts what it passes, so that the
//! check knows if a step used the server, also on a connection that was open before.
//!
//! It ends a connection only when its case says that the server is down: a client that waits for
//! a message, or that sends a heartbeat, works between two cases as in one.
//!
//! The end of a connection is the end of its server side only. The client reads the end at once, and
//! what it still writes is a use of the server that nobody answers: the proxy counts it until the
//! client closes. With a full close, the write of a function with no type would leave no record.
//!
//! The port has no secret, as the ones of the mocks: a process of the host can connect.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::fx::postgres::relay::Relay;

/// The most connections at a time. Each one has some processes in the VM.
pub const CONNECTIONS_MAX: usize = 100;

/// The address that a connection has in the VM.
const FROM: &str = "127.0.0.1";
/// The time for a server that starts: another service can dial it before it listens.
const UP: Duration = Duration::from_secs(180);
/// A step ends when no byte came for this time, and at the latest after [`SETTLE`].
const QUIET: Duration = Duration::from_millis(100);
const SETTLE: Duration = Duration::from_secs(3);
/// The time for a client to connect again after its server was down.
const AGAIN: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(5);
const PART: usize = 16 << 10;

/// What went through a proxy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    /// The new connections.
    pub connections: u64,
    /// The bytes to the server.
    pub asked: u64,
    /// The bytes from the server.
    pub told: u64,
}

impl Traffic {
    /// Whether the client did something: a new connection, or bytes on an open one.
    pub fn is_use(&self) -> bool {
        self.connections > 0 || self.asked > 0
    }

    pub fn any(&self) -> bool {
        self.is_use() || self.told > 0
    }
}

/// The listener of a service. Dropping it closes each connection.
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
    /// The port of the server in its VM.
    server_port: u16,
    traffic: Mutex<(Traffic, Instant)>,
    /// The connections with a server side.
    open: AtomicUsize,
    /// The ones that [`Proxy::down`] closed.
    closed: AtomicUsize,
    down: watch::Sender<bool>,
    /// One connection more than [`CONNECTIONS_MAX`].
    crowded: AtomicBool,
}

impl Shared {
    fn traffic(&self) -> MutexGuard<'_, (Traffic, Instant)> {
        self.traffic
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn saw(&self, add: impl FnOnce(&mut Traffic)) {
        let mut traffic = self.traffic();
        add(&mut traffic.0);
        traffic.1 = Instant::now();
    }
}

impl Proxy {
    /// Passes each connection to `server_port` of the VM behind `relay`.
    pub async fn start(relay: Arc<Relay>, server_port: u16) -> std::io::Result<Proxy> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            relay,
            server_port,
            traffic: Mutex::new((Traffic::default(), Instant::now())),
            open: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            down: watch::Sender::new(false),
            crowded: AtomicBool::new(false),
        });
        let task = iii_compose_base::task::spawn(accept(listener, shared.clone()));
        Ok(Proxy { port, shared, task })
    }

    /// Waits until no byte goes through, for some time only: a server can send without an end.
    pub async fn settle(&self) {
        let until = Instant::now() + SETTLE;
        loop {
            let last = self.shared.traffic().1;
            let now = Instant::now();
            if now >= last + QUIET || now >= until {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Ends each connection, and each new one at once.
    pub async fn down(&self) {
        let open = &self.shared.open;
        self.shared
            .closed
            .store(open.load(Ordering::Acquire), Ordering::Release);
        self.shared.down.send_replace(true);
        while open.load(Ordering::Acquire) > 0 {
            tokio::time::sleep(POLL).await;
        }
        // The clients read the end before the case calls the function. A client that did not read it
        // yet sends its command, and then the grade depends on the time.
        tokio::time::sleep(QUIET).await;
    }

    /// Answers again, and waits for a time until the client has as many connections as before.
    pub async fn up(&self) {
        self.shared.down.send_replace(false);
        let before = self.shared.closed.swap(0, Ordering::AcqRel);
        let until = Instant::now() + AGAIN;
        while self.shared.open.load(Ordering::Acquire) < before && Instant::now() < until {
            tokio::time::sleep(POLL).await;
        }
        self.settle().await;
    }

    /// What went through since the last time.
    pub fn take(&self) -> Traffic {
        std::mem::take(&mut self.shared.traffic().0)
    }

    /// Waits until something went through since the last [`Proxy::take`].
    #[cfg(test)]
    pub async fn came(&self) {
        let came = async {
            while !self.shared.traffic().0.any() {
                tokio::time::sleep(POLL).await;
            }
        };
        let came = tokio::time::timeout(Duration::from_secs(10), came).await;
        came.expect("a use of the service");
    }

    /// Whether it closed a connection because there were too many.
    pub fn is_crowded(&self) -> bool {
        self.shared.crowded.load(Ordering::Relaxed)
    }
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
                shared.saw(|traffic| traffic.connections += 1);
                while connections.try_join_next().is_some() {}
                if connections.len() >= CONNECTIONS_MAX {
                    shared.crowded.store(true, Ordering::Relaxed);
                    continue;
                }
                connections.spawn(serve(stream, shared.clone()));
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Counts a connection for as long as it lives.
struct Open<'a>(&'a AtomicUsize);

impl<'a> Open<'a> {
    fn new(open: &'a AtomicUsize) -> Open<'a> {
        open.fetch_add(1, Ordering::AcqRel);
        Open(open)
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn serve(mut client: TcpStream, shared: Arc<Shared>) {
    let mut down = shared.down.subscribe();
    let mut open = None;
    tokio::select! {
        biased;
        _ = down.wait_for(|down| *down) => {}
        () = pass_both(&mut client, &shared, &mut open) => {}
    }
    let _ = client.shutdown().await;
    // After the end: `down` waits for it.
    drop(open);
    let mut part = vec![0; PART];
    while let Ok(read @ 1..) = client.read(&mut part).await {
        shared.saw(|traffic| traffic.asked += read as u64);
    }
}

/// Passes one connection until the server ends it. After the end of the client the server can
/// still answer.
async fn pass_both<'a>(client: &mut TcpStream, shared: &'a Shared, open: &mut Option<Open<'a>>) {
    let _ = client.set_nodelay(true);
    if !shared.relay.up(UP).await {
        return;
    }
    let Ok(mut server) = shared.relay.dial(shared.server_port, FROM).await else {
        return;
    };
    *open = Some(Open::new(&shared.open));
    let (from_client, to_client) = client.split();
    let (from_server, to_server) = server.split();
    let asks = async {
        pass(from_client, to_server, |bytes| {
            shared.saw(|traffic| traffic.asked += bytes);
        })
        .await;
        std::future::pending::<()>().await;
    };
    let answers = pass(from_server, to_client, |bytes| {
        shared.saw(|traffic| traffic.told += bytes);
    });
    tokio::select! {
        () = asks => {}
        () = answers => {}
    }
}

/// `saw` has the bytes before the other side has them: what they do comes after.
async fn pass(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    saw: impl Fn(u64),
) {
    let mut part = vec![0; PART];
    while let Ok(read @ 1..) = from.read(&mut part).await {
        saw(read as u64);
        if to.write_all(&part[..read]).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    /// A guest in this process: it joins each connection of the relay to `server`.
    async fn guest(relay: &Relay, server: u16) {
        let (token, host) = (relay.token.clone(), relay.port);
        let hello = move |id: String| {
            let token = token.clone();
            async move {
                let mut stream = TcpStream::connect(("127.0.0.1", host)).await?;
                stream
                    .write_all(format!("{token} {id}\n").as_bytes())
                    .await?;
                std::io::Result::Ok(stream)
            }
        };
        let control = hello("0".into()).await.expect("the relay");
        tokio::spawn(async move {
            let mut asks = BufReader::new(control).lines();
            while let Ok(Some(ask)) = asks.next_line().await {
                let id = ask.split(' ').next().expect("an id").to_string();
                let mut out = hello(id).await.expect("the relay");
                let mut server = TcpStream::connect(("127.0.0.1", server))
                    .await
                    .expect("the server");
                tokio::spawn(
                    async move { tokio::io::copy_bidirectional(&mut out, &mut server).await },
                );
            }
        });
    }

    async fn bench() -> (TcpListener, Proxy) {
        let server = TcpListener::bind(("127.0.0.1", 0)).await.expect("a server");
        let relay = Arc::new(Relay::start().await.expect("the relay"));
        guest(&relay, server.local_addr().expect("an address").port()).await;
        let proxy = Proxy::start(relay, 6379).await.expect("the proxy");
        (server, proxy)
    }

    async fn dial(proxy: &Proxy) -> TcpStream {
        TcpStream::connect(("127.0.0.1", proxy.port))
            .await
            .expect("the proxy")
    }

    /// What went through since the last time. It waits for `expected` on a busy host, where the proxy
    /// can read late, and then for what comes after it.
    async fn taken(proxy: &Proxy, expected: (u64, u64, u64)) -> (u64, u64, u64) {
        let mut sum = (0, 0, 0);
        let mut add = |more: Traffic| {
            sum.0 += more.connections;
            sum.1 += more.asked;
            sum.2 += more.told;
            sum
        };
        let until = Instant::now() + Duration::from_secs(10);
        while add(proxy.take()) != expected && Instant::now() < until {
            tokio::time::sleep(POLL).await;
        }
        tokio::time::sleep(QUIET).await;
        proxy.settle().await;
        add(proxy.take())
    }

    macro_rules! takes {
        ($proxy:expr, $expected:expr) => {
            assert_eq!(taken(&$proxy, $expected).await, $expected)
        };
    }

    #[tokio::test]
    async fn the_use_of_an_open_connection_is_seen() {
        let (server, proxy) = bench().await;
        let mut client = dial(&proxy).await;
        let (mut backend, _) = server.accept().await.expect("a connection");
        takes!(proxy, (1, 0, 0));
        // An open connection alone is no use.
        takes!(proxy, (0, 0, 0));

        client.write_all(b"PING").await.expect("bytes");
        let mut four = [0; 4];
        backend.read_exact(&mut four).await.expect("bytes");
        assert_eq!(&four, b"PING");
        backend.write_all(b"+PONG").await.expect("an answer");
        let mut five = [0; 5];
        client.read_exact(&mut five).await.expect("an answer");
        takes!(proxy, (0, 4, 5));

        // A message of the server, as of a subscription.
        backend.write_all(b"*").await.expect("a message");
        client.read_exact(&mut four[..1]).await.expect("a message");
        takes!(proxy, (0, 0, 1));
    }

    #[tokio::test]
    async fn each_side_can_end_a_connection() {
        let (server, proxy) = bench().await;
        // The client says that it is done, and gets the answer.
        let mut client = dial(&proxy).await;
        let (mut backend, _) = server.accept().await.expect("a connection");
        client.shutdown().await.expect("the end");
        assert_eq!(backend.read(&mut [0; 8]).await.expect("the end"), 0);
        backend.write_all(b"bye").await.expect("an answer");
        drop(backend);
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.expect("the answer");
        assert_eq!(rest, b"bye");

        // The server closes, and the client sees it at once.
        let mut client = dial(&proxy).await;
        let (backend, _) = server.accept().await.expect("a connection");
        drop(backend);
        assert_eq!(client.read(&mut [0; 8]).await.expect("the end"), 0);
    }

    /// A server that sends without an end does not keep the step open.
    #[tokio::test]
    async fn a_step_ends_when_the_server_does_not() {
        let (server, proxy) = bench().await;
        let mut client = dial(&proxy).await;
        let (backend, _) = server.accept().await.expect("a connection");
        let mut backend = backend.into_std().expect("a socket");
        backend.set_nonblocking(false).expect("a socket that waits");
        // A thread of its own. A busy host can still make a gap between two bytes, which ends the
        // step: so the test has no lower limit of time.
        std::thread::spawn(move || while std::io::Write::write_all(&mut backend, b"x").is_ok() {});
        assert!(client.read(&mut [0; 64]).await.expect("bytes") > 0);
        tokio::spawn(async move { while matches!(client.read(&mut [0; 64]).await, Ok(1..)) {} });
        let start = Instant::now();
        proxy.settle().await;
        let took = start.elapsed();
        assert!(took < SETTLE * 2, "{took:?}");
        assert!(proxy.take().told > 0);
    }

    /// Another service can dial one that does not listen yet.
    #[tokio::test]
    async fn a_connection_waits_for_the_start_of_the_server() {
        let server = TcpListener::bind(("127.0.0.1", 0)).await.expect("a server");
        let relay = Arc::new(Relay::start().await.expect("the relay"));
        let proxy = Proxy::start(relay.clone(), 6379).await.expect("the proxy");
        let mut client = dial(&proxy).await;
        client.write_all(b"early").await.expect("bytes");
        tokio::time::sleep(Duration::from_millis(50)).await;
        guest(&relay, server.local_addr().expect("an address").port()).await;
        let (mut backend, _) = server.accept().await.expect("a connection");
        let mut five = [0; 5];
        backend.read_exact(&mut five).await.expect("bytes");
        assert_eq!(&five, b"early");
    }

    /// The connections close, a new one ends at once, and then the server is there again. The
    /// step waits for a client that connects again by itself.
    #[tokio::test]
    async fn a_server_that_is_down_comes_back() {
        let (server, proxy) = bench().await;
        let mut client = dial(&proxy).await;
        let (mut backend, _) = server.accept().await.expect("a connection");
        client.write_all(b"a").await.expect("a byte");
        assert_eq!(backend.read(&mut [0; 8]).await.expect("a byte"), 1);
        takes!(proxy, (1, 1, 0));

        proxy.down().await;
        assert!(!matches!(client.read(&mut [0; 8]).await, Ok(1..)));
        let mut refused = dial(&proxy).await;
        assert!(!matches!(refused.read(&mut [0; 8]).await, Ok(1..)));
        // The client tried: a use of the server.
        takes!(proxy, (1, 0, 0));
        drop((client, refused));

        let again = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut client = dial(&proxy).await;
            client.write_all(b"again").await.expect("bytes");
            let (mut backend, _) = server.accept().await.expect("a connection");
            let mut five = [0; 5];
            backend.read_exact(&mut five).await.expect("bytes");
            (client, backend)
        };
        let start = Instant::now();
        let ((), (_client, _backend)) = tokio::join!(proxy.up(), again);
        assert!(start.elapsed() < AGAIN);
        takes!(proxy, (1, 5, 0));

        // A client that waits for its next command does not hold the step for long.
        proxy.down().await;
        let start = Instant::now();
        proxy.up().await;
        assert!(start.elapsed() >= AGAIN && start.elapsed() < AGAIN * 2);
        takes!(proxy, (0, 0, 0));
    }

    /// The client reads the end at once, and does not look. What it writes has no other record.
    #[tokio::test]
    async fn a_write_on_an_ended_connection_is_a_use() {
        let (server, proxy) = bench().await;
        let mut old = dial(&proxy).await;
        let (_backend, _) = server.accept().await.expect("a connection");
        old.write_all(b"AUTH").await.expect("bytes");
        takes!(proxy, (1, 4, 0));

        proxy.down().await;
        let end = tokio::time::timeout(QUIET, old.read(&mut [0; 8])).await;
        assert_eq!(end.expect("at once").expect("the end"), 0);
        takes!(proxy, (0, 0, 0));
        old.write_all(b"DEL n-1").await.expect("the first write");
        old.write_all(b"DEL n-2").await.expect("the second one");
        takes!(proxy, (0, 14, 0));
        // A new one counts, with its bytes.
        let mut refused = dial(&proxy).await;
        refused.write_all(b"PING").await.expect("bytes");
        takes!(proxy, (1, 4, 0));

        // The server answers again, and not on these two: a later case can write there.
        proxy.up().await;
        old.write_all(b"DEL n-3").await.expect("bytes");
        takes!(proxy, (0, 7, 0));
        refused.write_all(b"PING").await.expect("bytes");
        takes!(proxy, (0, 4, 0));
        assert_eq!(refused.read(&mut [0; 8]).await.expect("the end"), 0);
    }

    #[tokio::test]
    async fn a_write_after_the_end_of_the_server_is_a_use() {
        let (server, proxy) = bench().await;
        let mut client = dial(&proxy).await;
        let (backend, _) = server.accept().await.expect("a connection");
        drop(backend);
        assert_eq!(client.read(&mut [0; 8]).await.expect("the end"), 0);
        takes!(proxy, (1, 0, 0));
        client.write_all(b"DEL n-1").await.expect("bytes");
        takes!(proxy, (0, 7, 0));
    }

    #[tokio::test]
    async fn one_connection_too_many_is_said() {
        let (server, proxy) = bench().await;
        let mut open = Vec::new();
        for _ in 0..CONNECTIONS_MAX {
            let client = dial(&proxy).await;
            open.push((client, server.accept().await.expect("a connection")));
        }
        assert!(!proxy.is_crowded());
        let mut more = dial(&proxy).await;
        assert_eq!(more.read(&mut [0; 8]).await.expect("the end"), 0);
        assert!(proxy.is_crowded());
    }
}
