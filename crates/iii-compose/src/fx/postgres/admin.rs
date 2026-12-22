// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The check's own session with a test server, as its superuser. The server
//! lets it in without a password from [`ADMIN_FROM`] only, an address that no
//! connection of the worker has (see `pg_hba.conf` in `server`).

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::relay::Relay;
use super::wire;

/// The superuser of the server.
pub const ADMIN: &str = "postgres";
/// The address of its connection in the VM.
pub const ADMIN_FROM: &str = "127.0.0.2";

/// A statement of the check, with the wait for a lock of the worker.
const ANSWER: Duration = Duration::from_secs(40);
/// The most bytes of one message, and of an answer.
const MESSAGE_MAX: usize = 48 << 20;
const ANSWER_MAX: usize = 64 << 20;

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

pub struct Admin {
    stream: TcpStream,
}

fn gone(error: std::io::Error) -> Failure {
    Failure::Gone(format!("the connection of the check ended: {error}"))
}

impl Admin {
    pub async fn connect(relay: &Relay, port: u16, database: &str) -> Result<Admin, Failure> {
        let mut stream = relay.dial(port, ADMIN_FROM).await.map_err(Failure::Gone)?;
        let packet = wire::start_packet(ADMIN, database);
        stream.write_all(&packet).await.map_err(gone)?;
        let mut admin = Admin { stream };
        admin.answer().await?;
        Ok(admin)
    }

    /// Runs `sql`, one or more statements, and gives the rows of all of them.
    pub async fn query(&mut self, sql: &str) -> Result<Vec<Row>, Failure> {
        let body = [sql.as_bytes(), b"\0"].concat();
        let ask = wire::message(b'Q', &body);
        self.stream.write_all(&ask).await.map_err(gone)?;
        self.answer().await
    }

    async fn answer(&mut self) -> Result<Vec<Row>, Failure> {
        tokio::time::timeout(ANSWER, self.rows())
            .await
            .unwrap_or_else(|_| {
                Err(Failure::Gone(format!(
                    "the server gave the check no answer in {} s",
                    ANSWER.as_secs()
                )))
            })
    }

    /// The rows up to `ReadyForQuery`.
    async fn rows(&mut self) -> Result<Vec<Row>, Failure> {
        let mut rows = Vec::new();
        let mut size = 0;
        let mut refused = None;
        loop {
            let tag = self.stream.read_u8().await.map_err(gone)?;
            let length = self.stream.read_u32().await.map_err(gone)? as usize;
            let length = length.saturating_sub(4);
            size += length;
            if length > MESSAGE_MAX || size > ANSWER_MAX {
                return Err(Failure::Gone("the answer of the server is too long".into()));
            }
            let mut body = vec![0; length];
            self.stream.read_exact(&mut body).await.map_err(gone)?;
            match tag {
                b'D' => rows.push(row_of(&body).ok_or_else(|| {
                    Failure::Gone("the server sent a row that cannot be read".into())
                })?),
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
                _ => {}
            }
        }
        refused.map_or(Ok(rows), Err)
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
