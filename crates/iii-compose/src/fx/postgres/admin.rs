// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The check's own sessions with a test server. One is its superuser: it reads the
//! catalog and the log. One is [`READER`], a role that only reads: it takes the rows
//! of the tables, which can have code of the worker (an index expression, a policy).
//! The server lets them in without a password from [`CHECK_FROM`] only, an address
//! that no connection of the worker has (see `pg_hba.conf` in `server`).

use std::hash::{DefaultHasher, Hasher};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::relay::Relay;
use super::wire;

/// The superuser of the server. Nothing of the worker runs as this role, also not the setup file.
pub const ADMIN: &str = "iii_fx_admin";
/// The database of its sessions that need no table of the worker.
pub const ADMIN_DATABASE: &str = "postgres";
/// The role that reads the rows. `server.sh` makes it.
pub const READER: &str = "iii_fx_reader";
/// The address of these connections in the VM.
pub const CHECK_FROM: &str = "127.0.0.2";

/// A statement of the check, with the wait for a lock of the worker.
const ANSWER: Duration = Duration::from_secs(40);
/// The most bytes of one message.
const MESSAGE_MAX: usize = 48 << 20;
/// The most bytes and rows of an answer that the check keeps.
const ANSWER_MAX: usize = 48 << 20;
const ROWS_MAX: usize = 10_000;

/// A row: the text of each column, None for NULL.
pub type Row = Vec<Option<String>>;

/// Why a statement of the check gave no rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// An error of the server, with its code.
    Refused { code: String, text: String },
    /// The connection ended, or gave no answer.
    Gone(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Refused { text, .. } => f.write_str(text),
            Failure::Gone(why) => f.write_str(why),
        }
    }
}

/// The rows of a table that the check read and did not keep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Copied {
    pub count: u64,
    /// The sum of a hash of each row: their order says nothing.
    pub hash: u128,
}

pub struct Admin {
    stream: BufReader<TcpStream>,
}

fn gone(error: std::io::Error) -> Failure {
    Failure::Gone(format!("the connection of the check ended: {error}"))
}

fn too_long() -> Failure {
    Failure::Gone("the answer of the server is too long".into())
}

impl Admin {
    /// A session of `role`: [`ADMIN`] or [`READER`].
    pub async fn connect(
        relay: &Relay,
        port: u16,
        role: &str,
        database: &str,
    ) -> Result<Admin, Failure> {
        let stream = relay.dial(port, CHECK_FROM).await.map_err(Failure::Gone)?;
        let mut admin = Admin {
            stream: BufReader::with_capacity(1 << 16, stream),
        };
        admin.send(&wire::start_packet(role, database)).await?;
        admin.answer(|_, _| Ok(())).await?;
        Ok(admin)
    }

    /// Runs `sql`, one or more statements, and gives the rows of all of them.
    pub async fn query(&mut self, sql: &str) -> Result<Vec<Row>, Failure> {
        self.ask(sql).await?;
        let (mut rows, mut size) = (Vec::new(), 0);
        self.answer(|tag, body| {
            size += body.len();
            if size > ANSWER_MAX || rows.len() > ROWS_MAX {
                return Err(too_long());
            }
            if tag == b'D' {
                rows.push(row_of(body).ok_or_else(|| {
                    Failure::Gone("the server sent a row that cannot be read".into())
                })?);
            }
            Ok(())
        })
        .await?;
        Ok(rows)
    }

    /// Runs `sql`, one or more `COPY ... TO STDOUT`, and gives what each one read.
    pub async fn copy(&mut self, sql: &str) -> Result<Vec<Copied>, Failure> {
        self.ask(sql).await?;
        let mut all: Vec<Copied> = Vec::new();
        self.answer(|tag, body| {
            match (tag, all.last_mut()) {
                (b'H', _) => all.push(Copied::default()),
                // The server sends a message for each row.
                (b'd', Some(copied)) => {
                    let mut hasher = DefaultHasher::new();
                    hasher.write(body);
                    copied.count += 1;
                    copied.hash = copied.hash.wrapping_add(hasher.finish().into());
                }
                _ => {}
            }
            Ok(())
        })
        .await?;
        Ok(all)
    }

    async fn ask(&mut self, sql: &str) -> Result<(), Failure> {
        let body = [sql.as_bytes(), b"\0"].concat();
        self.send(&wire::message(b'Q', &body)).await
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.stream.write_all(bytes).await.map_err(gone)
    }

    async fn answer(
        &mut self,
        each: impl FnMut(u8, &[u8]) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        tokio::time::timeout(ANSWER, self.messages(each))
            .await
            .unwrap_or_else(|_| {
                Err(Failure::Gone(format!(
                    "the server gave the check no answer in {} s",
                    ANSWER.as_secs()
                )))
            })
    }

    /// Gives `each` the messages up to `ReadyForQuery`.
    async fn messages(
        &mut self,
        mut each: impl FnMut(u8, &[u8]) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let mut refused = None;
        let mut body = Vec::new();
        loop {
            let tag = self.stream.read_u8().await.map_err(gone)?;
            let length = self.stream.read_u32().await.map_err(gone)? as usize;
            let length = length.saturating_sub(4);
            if length > MESSAGE_MAX {
                return Err(too_long());
            }
            body.resize(length, 0);
            self.stream.read_exact(&mut body).await.map_err(gone)?;
            match tag {
                b'E' => {
                    let field = |field| wire::error_field(&body, field).unwrap_or_default();
                    refused = Some(Failure::Refused {
                        code: field(b'C'),
                        text: field(b'M'),
                    });
                    // An error that ends the connection has no ReadyForQuery.
                    if field(b'S') != "ERROR" {
                        break;
                    }
                }
                // AuthenticationOk is 0: any other one asks for a password.
                b'R' if body != [0; 4] => {
                    return Err(Failure::Gone(
                        "the server asks the check for a password".into(),
                    ));
                }
                b'Z' => break,
                _ => each(tag, &body)?,
            }
        }
        refused.map_or(Ok(()), Err)
    }
}

fn row_of(body: &[u8]) -> Option<Row> {
    let count = u16::from_be_bytes(body.get(..2)?.try_into().ok()?);
    let mut at = 2;
    let mut row = Row::with_capacity(count.into());
    for _ in 0..count {
        let length = i32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?);
        at += 4;
        match usize::try_from(length) {
            Ok(length) => {
                let value = body.get(at..at.checked_add(length)?)?;
                row.push(Some(String::from_utf8_lossy(value).into_owned()));
                at += length;
            }
            Err(_) => row.push(None),
        }
    }
    Some(row)
}

/// `name` as an identifier of SQL.
pub fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
