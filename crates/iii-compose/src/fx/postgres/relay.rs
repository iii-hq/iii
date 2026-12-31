// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Connections from the host to a server in the Postgres VM. The network of a
//! VM lets no one dial in, so the VM dials out:
//!
//! ```text
//! host: Relay::dial ──"7 5432 127.0.0.1"──► control ──► guest: relay.sh
//! host: listener    ◄──"<token> 7", bytes ─────────── nc ──► 127.0.0.1:5432
//! ```
//!
//! The listener is on the loopback of the host. The token keeps out a process of
//! the host that cannot read it. A client of the engine of the check can: the
//! token goes to the VM in a call of that engine.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::fx::lock;

/// The guest side.
pub const SCRIPT: &str = include_str!("relay.sh");
/// The env var of the script with the token.
pub const TOKEN_ENV: &str = "III_FX_TOKEN";

/// The guest answers a dial in milliseconds.
const DIAL: Duration = Duration::from_secs(10);
/// The first line of a connection.
const HELLO: Duration = Duration::from_secs(5);
const HELLO_MAX: usize = 128;
/// The connections that did not send their first line yet.
const GREETING_MAX: usize = 256;

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<TcpStream>>>>;

/// The host side. Dropping it closes the listener and the control connection,
/// which ends the script; a connection that it gave stays open.
pub struct Relay {
    pub token: String,
    /// The port on 127.0.0.1 that the guest dials.
    pub port: u16,
    asks: mpsc::UnboundedSender<String>,
    up: watch::Receiver<bool>,
    waiting: Waiting,
    next: std::sync::atomic::AtomicU64,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Relay {
    pub async fn start() -> std::io::Result<Relay> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let (asks, asked) = mpsc::unbounded_channel();
        let (is_up, up) = watch::channel(false);
        let waiting = Waiting::default();
        let task = iii_compose_base::task::spawn(accept(
            listener,
            token.clone(),
            asked,
            is_up,
            waiting.clone(),
        ));
        Ok(Relay {
            token,
            port,
            asks,
            up,
            waiting,
            next: 1.into(),
            task,
        })
    }

    /// Waits for the control connection of the guest.
    pub async fn up(&self, limit: Duration) -> bool {
        let mut up = self.up.clone();
        matches!(
            tokio::time::timeout(limit, up.wait_for(|up| *up)).await,
            Ok(Ok(_))
        )
    }

    /// A connection to `port` of the guest's loopback, from the address `from` of it.
    pub async fn dial(&self, port: u16, from: &str) -> Result<TcpStream, String> {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (give, take) = oneshot::channel();
        lock(&self.waiting).insert(id, give);
        if self.asks.send(format!("{id} {port} {from}\n")).is_err() {
            lock(&self.waiting).remove(&id);
            return Err("its VM closed the relay".into());
        }
        let stream = tokio::time::timeout(DIAL, take).await;
        lock(&self.waiting).remove(&id);
        match stream {
            Ok(Ok(stream)) => Ok(stream),
            _ => Err(format!("its VM did not answer in {} s", DIAL.as_secs())),
        }
    }
}

async fn accept(
    listener: TcpListener,
    token: String,
    mut asked: mpsc::UnboundedReceiver<String>,
    is_up: watch::Sender<bool>,
    waiting: Waiting,
) {
    let mut greetings = JoinSet::new();
    let mut control: Option<TcpStream> = None;
    loop {
        tokio::select! {
            accepted = listener.accept(), if greetings.len() < GREETING_MAX => match accepted {
                Ok((stream, _)) => {
                    let token = token.clone();
                    greetings.spawn(async move { hello(stream, &token).await });
                }
                // No file descriptor left, or the like: try again soon.
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            Some(greeted) = greetings.join_next(), if !greetings.is_empty() => match greeted {
                Ok(Some((0, stream))) if control.is_none() => {
                    control = Some(stream);
                    let _ = is_up.send(true);
                }
                Ok(Some((id, stream))) => {
                    if let Some(give) = lock(&waiting).remove(&id) {
                        let _ = give.send(stream);
                    }
                }
                _ => {}
            },
            ask = asked.recv(), if control.is_some() => {
                let (Some(ask), Some(stream)) = (ask, control.as_mut()) else { return };
                if stream.write_all(ask.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The first line of a connection: the token, and the id that it answers.
async fn hello(mut stream: TcpStream, token: &str) -> Option<(u64, TcpStream)> {
    let read = async {
        let mut line = Vec::new();
        loop {
            // One byte at a time: the next one can be the server's.
            match stream.read_u8().await.ok()? {
                b'\n' => return Some(line),
                byte if line.len() < HELLO_MAX => line.push(byte),
                _ => return None,
            }
        }
    };
    let line = tokio::time::timeout(HELLO, read).await.ok()??;
    let line = String::from_utf8(line).ok()?;
    let (given, id) = line.split_once(' ')?;
    if given != token {
        return None;
    }
    let _ = stream.set_nodelay(true);
    Some((id.parse().ok()?, stream))
}

/// A guest in this process, for a test: it answers the relay and joins each
/// connection to `server`. Each dial of the relay is to `dialed`.
#[cfg(test)]
pub(crate) async fn guest(relay: &Relay, server: u16, dialed: String) {
    use tokio::io::{AsyncBufReadExt, BufReader};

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
        let mut asks = BufReader::new(control).lines();
        while let Ok(Some(ask)) = asks.next_line().await {
            let id = ask.split(' ').next().expect("an id").to_string();
            assert_eq!(ask, format!("{id} {dialed}"));
            let mut out = hello(id).await;
            let mut server = TcpStream::connect(("127.0.0.1", server))
                .await
                .expect("the server");
            tokio::spawn(async move { tokio::io::copy_bidirectional(&mut out, &mut server).await });
        }
    });
}
