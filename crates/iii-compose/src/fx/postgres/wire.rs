// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The wire protocol of Postgres (version 3), as the check needs it: where each
//! message ends, how many statements the server ended, which errors it gave, and if a
//! session waits for the worker. It keeps no text of a statement and no value of a row.

use std::collections::VecDeque;

/// The most bytes of a message that a [`Reader`] keeps: a tag, a process id.
const KEPT: usize = 64;
/// The same for an error: its text and its details come before the table.
const ERROR_KEPT: usize = 8 << 10;
/// The most errors of a session that a step keeps.
const REFUSED_MAX: usize = 1_000;
/// The most bytes of the first packet of a client, as the server's own limit.
pub const START_MAX: usize = 10_000;
/// The most turns that a client sends before the server answers.
const TURNS_MAX: usize = 1 << 16;

const SSL_REQUEST: u32 = 80_877_103;
const GSS_REQUEST: u32 = 80_877_104;
const CANCEL_REQUEST: u32 = 80_877_102;

/// The bytes are not the protocol of Postgres.
#[derive(Debug, PartialEq, Eq)]
pub struct Broken;

/// The first packet of a client.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    /// It asks for TLS or GSS encryption. The answer `N` says no.
    Encryption,
    /// It cancels a statement of another connection.
    Cancel,
    Session {
        user: String,
        /// The user when the client names none.
        database: String,
    },
}

/// Reads the body of a first packet: what follows its length.
pub fn start_of(body: &[u8]) -> Result<Start, Broken> {
    let code = u32::from_be_bytes(
        body.get(..4)
            .ok_or(Broken)?
            .try_into()
            .map_err(|_| Broken)?,
    );
    match code {
        SSL_REQUEST | GSS_REQUEST => return Ok(Start::Encryption),
        CANCEL_REQUEST => return Ok(Start::Cancel),
        _ if code >> 16 == 3 => {}
        _ => return Err(Broken),
    }
    let mut words = body[4..].split(|&byte| byte == 0);
    let (mut user, mut database) = (None, None);
    while let Some(key) = words.next().filter(|key| !key.is_empty()) {
        let value = words.next().ok_or(Broken)?;
        let value = String::from_utf8_lossy(value).into_owned();
        match key {
            b"user" => user = Some(value),
            b"database" => database = Some(value),
            _ => {}
        }
    }
    let user = user.ok_or(Broken)?;
    Ok(Start::Session {
        database: database.unwrap_or_else(|| user.clone()),
        user,
    })
}

/// A message `tag`, its length and `body`.
pub fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend((body.len() as u32 + 4).to_be_bytes());
    out.extend(body);
    out
}

/// A first packet for `user` and `database`.
pub fn start_packet(user: &str, database: &str) -> Vec<u8> {
    let mut body = (3u32 << 16).to_be_bytes().to_vec();
    for word in [
        "user",
        user,
        "database",
        database,
        "application_name",
        "iii-fx-check",
    ] {
        body.extend(word.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut out = (body.len() as u32 + 4).to_be_bytes().to_vec();
    out.extend(body);
    out
}

/// The answer of a server that refuses a connection.
pub fn fatal(code: &str, text: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', text)] {
        body.push(field);
        body.extend(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    message(b'E', &body)
}

/// A field of an error of the server: `M` is its text, `C` its code.
pub fn error_field(body: &[u8], field: u8) -> Option<String> {
    body.split(|&byte| byte == 0)
        .find(|part| part.first() == Some(&field))
        .map(|part| String::from_utf8_lossy(&part[1..]).into_owned())
}

/// Finds the messages in one direction of a session, however the bytes are cut.
#[derive(Debug, Default)]
pub struct Reader {
    head: [u8; 5],
    have: usize,
    /// The bytes of the body still to come.
    left: usize,
    kept: Vec<u8>,
}

impl Reader {
    /// No message is cut here.
    pub fn at_start(&self) -> bool {
        self.have == 0
    }

    /// Gives `each` the tag and the first bytes of each message that ends in `bytes`.
    pub fn feed(
        &mut self,
        mut bytes: &[u8],
        mut each: impl FnMut(u8, &[u8]),
    ) -> Result<(), Broken> {
        while !bytes.is_empty() {
            if self.have < self.head.len() {
                let n = bytes.len().min(self.head.len() - self.have);
                self.head[self.have..self.have + n].copy_from_slice(&bytes[..n]);
                self.have += n;
                bytes = &bytes[n..];
                if self.have < self.head.len() {
                    return Ok(());
                }
                let length =
                    u32::from_be_bytes([self.head[1], self.head[2], self.head[3], self.head[4]]);
                self.left = (length as usize).checked_sub(4).ok_or(Broken)?;
                self.kept.clear();
            }
            let n = bytes.len().min(self.left);
            let most = if self.head[0] == b'E' {
                ERROR_KEPT
            } else {
                KEPT
            };
            let keep = n.min(most.saturating_sub(self.kept.len()));
            self.kept.extend(&bytes[..keep]);
            self.left -= n;
            bytes = &bytes[n..];
            if self.left == 0 {
                self.have = 0;
                each(self.head[0], &self.kept);
            }
        }
        Ok(())
    }
}

/// The turns of a client, and how many of them are a `CopyEnd`: a client can send many
/// messages in one, and each asks for it.
#[derive(Debug, Default)]
struct Turns {
    list: VecDeque<Turn>,
    ends: usize,
}

impl Turns {
    fn push(&mut self, turn: Turn) {
        self.ends += usize::from(turn == Turn::CopyEnd);
        self.list.push_back(turn);
    }

    /// Takes the first one, after each `CopyEnd` before it: the data end of a COPY that the
    /// server did not wait for.
    fn answered(&mut self) {
        while self.list.pop_front() == Some(Turn::CopyEnd) {
            self.ends -= 1;
        }
    }

    /// The server ended a COPY.
    fn end_copy(&mut self) {
        if self.ends > 0
            && let Some(at) = self.list.iter().position(|turn| *turn == Turn::CopyEnd)
        {
            self.list.remove(at);
            self.ends -= 1;
        }
    }

    /// The client sent the end of the data after the server had ended the COPY with an error.
    fn forget_ends(&mut self) {
        while self
            .list
            .pop_back_if(|turn| *turn == Turn::CopyEnd)
            .is_some()
        {
            self.ends -= 1;
        }
    }
}

/// What the client sent that the server must answer with `ReadyForQuery`.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    /// `Query` or `FunctionCall`.
    Simple,
    Sync {
        /// It goes on with a statement of an earlier turn: an `Execute` with no `Bind`.
        again: bool,
    },
    /// The end of the data of a `COPY ... FROM STDIN`: no answer of its own.
    CopyEnd,
}

/// The code of the error of a `RAISE` with no other one.
pub const RAISED: &str = "P0001";
/// The function of the server that gives the error of a `RAISE`.
const RAISE: &str = "exec_stmt_raise";

/// An error that a statement ended with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refused {
    /// [`RAISED`] for the error of a `RAISE`: a function of the worker can give each code and
    /// each table, also the ones of a constraint.
    pub code: String,
    /// The schema and the table that the server names, for the error of a constraint.
    pub table: Option<(String, String)>,
}

/// What the statements of a session did since the last [`Session::take`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// The statements that the server ended, with a result or an error.
    pub statements: u64,
    /// The ones of them with a result that the ledger of the server has: all but `PREPARE`.
    pub recorded: u64,
    /// The errors of the ones that the server can have run, or a part of them. An error before that
    /// (the text or a parameter that cannot be read) is here when a function gave it.
    pub refused: Vec<Refused>,
    /// The client called a function with a message of the protocol, and no statement.
    pub function_calls: bool,
}

impl Counts {
    pub fn add(&mut self, other: Counts) {
        self.statements += other.statements;
        self.recorded += other.recorded;
        self.refused.extend(other.refused);
        self.function_calls |= other.function_calls;
    }
}

/// One session between the worker and the server.
#[derive(Debug, Default)]
pub struct Session {
    client: Reader,
    server: Reader,
    turns: Turns,
    /// The client sent a part of a turn that has no `Sync` yet.
    open: bool,
    copying: bool,
    /// The client sent a `Bind` since its last `Sync`, and an `Execute` with none.
    binds: bool,
    again: bool,
    /// The server has a statement with its parameters, since the last `ReadyForQuery`.
    bound: bool,
    /// The state that the last `ReadyForQuery` gave: `I`, `T` or `E`; 0 before the first.
    status: u8,
    /// See [`Session::over`].
    over: bool,
    counts: Counts,
}

impl Session {
    /// The client sent `bytes`.
    pub fn sent(&mut self, bytes: &[u8]) -> Result<(), Broken> {
        let Session {
            client,
            turns,
            open,
            copying,
            binds,
            again,
            over,
            ..
        } = self;
        client.feed(bytes, |tag, _| match tag {
            b'X' => *over = true,
            b'Q' | b'F' => {
                turns.forget_ends();
                turns.push(Turn::Simple);
            }
            b'S' => {
                *open = false;
                *binds = false;
                let again = std::mem::take(again);
                // The server ignores a Sync between the data of a COPY.
                if !*copying || turns.ends > 0 {
                    turns.push(Turn::Sync { again });
                }
            }
            b'c' | b'f' => turns.push(Turn::CopyEnd),
            b'P' | b'B' | b'E' | b'D' | b'C' | b'H' => {
                turns.forget_ends();
                *open = true;
                *binds |= tag == b'B';
                *again |= tag == b'E' && !*binds;
            }
            _ => {}
        })?;
        if self.turns.list.len() > TURNS_MAX {
            Err(Broken)
        } else {
            Ok(())
        }
    }

    /// The server sent `bytes`.
    pub fn answered(&mut self, bytes: &[u8]) -> Result<(), Broken> {
        let Session {
            server,
            turns,
            open,
            copying,
            again,
            bound,
            status,
            over,
            counts,
            ..
        } = self;
        server.feed(bytes, |tag, body| {
            *over |= tag == b'E' && is_fatal(body);
            match tag {
                b'Z' => {
                    if *status != 0 {
                        turns.answered();
                    }
                    *status = body.first().copied().unwrap_or(b'I');
                    *copying = false;
                    *bound = false;
                }
                b'2' => *bound = true,
                b'C' => {
                    counts.statements += 1;
                    counts.recorded += u64::from(body != b"PREPARE\0");
                    if std::mem::take(copying) {
                        turns.end_copy();
                    }
                }
                b'E' if *status != 0 && (*open || !turns.list.is_empty()) => {
                    counts.statements += 1;
                    // `Query` gives the text and runs it in one turn: the error does not say when.
                    let ran = match turns.list.front() {
                        Some(Turn::Sync { again }) => *again,
                        Some(_) => true,
                        None => *again,
                    };
                    if ran || *bound || in_function(body) {
                        counts.refused.truncate(REFUSED_MAX);
                        counts.refused.push(refused(body));
                    }
                    if std::mem::take(copying) {
                        turns.end_copy();
                    }
                }
                b'V' => {
                    counts.statements += 1;
                    counts.function_calls = true;
                }
                b'G' => {
                    *copying = true;
                    // A Sync that came before the data: the server reads it in the COPY and ignores it.
                    while turns
                        .list
                        .pop_front_if(|turn| matches!(turn, Turn::Sync { .. }))
                        .is_some()
                    {}
                }
                _ => {}
            }
        })
    }

    /// One side ended the session: the client said so, or the server gave a fatal error.
    pub fn over(&self) -> bool {
        self.over
    }

    /// The login is done.
    pub fn started(&self) -> bool {
        self.status != 0
    }

    /// The server answered all, and waits for the client.
    pub fn quiet(&self) -> bool {
        self.status != 0
            && !self.open
            && self.turns.list.len() == self.turns.ends
            && self.client.at_start()
            && self.server.at_start()
    }

    /// Quiet, and in no transaction.
    pub fn idle(&self) -> bool {
        self.quiet() && self.status == b'I'
    }

    /// The counts since the last take.
    pub fn take(&mut self) -> Counts {
        std::mem::take(&mut self.counts)
    }
}

fn is_fatal(body: &[u8]) -> bool {
    matches!(error_field(body, b'V').as_deref(), Some("FATAL" | "PANIC"))
}

/// If a function gave the error: the check of a domain can call one to read a parameter, and it
/// runs statements. True for an error that is cut: the field comes after the text.
fn in_function(body: &[u8]) -> bool {
    // `PL/pgSQL function f() line 1 ...` too.
    let named = |context: String| context.contains("SQL function ");
    body.len() >= ERROR_KEPT || error_field(body, b'W').is_some_and(named)
}

fn refused(body: &[u8]) -> Refused {
    if error_field(body, b'R').as_deref() == Some(RAISE) {
        return Refused {
            code: RAISED.into(),
            table: None,
        };
    }
    let table = error_field(body, b's').zip(error_field(body, b't'));
    Refused {
        code: error_field(body, b'C').unwrap_or_default(),
        table,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(words: &[&str]) -> Vec<u8> {
        let mut body = (3u32 << 16).to_be_bytes().to_vec();
        for word in words {
            body.extend(word.as_bytes());
            body.push(0);
        }
        body.push(0);
        body
    }

    #[test]
    fn the_first_packet_of_a_client() {
        for code in [SSL_REQUEST, GSS_REQUEST] {
            assert_eq!(start_of(&code.to_be_bytes()), Ok(Start::Encryption));
        }
        let cancel = [&CANCEL_REQUEST.to_be_bytes()[..], &[0; 8]].concat();
        assert_eq!(start_of(&cancel), Ok(Start::Cancel));
        let session = |user: &str, database: &str| {
            Ok(Start::Session {
                user: user.into(),
                database: database.into(),
            })
        };
        let named = start(&["options", "-c x=1", "user", "app", "database", "shop"]);
        assert_eq!(start_of(&named), session("app", "shop"));
        assert_eq!(start_of(&start(&["user", "app"])), session("app", "app"));
        // The last one wins, as in the server.
        let twice = start(&["user", "app", "user", "postgres"]);
        assert_eq!(start_of(&twice), session("postgres", "postgres"));
        assert_eq!(
            start_of(&start_packet("postgres", "shop")[4..]),
            session("postgres", "shop")
        );
        let version_2 = (2u32 << 16).to_be_bytes();
        for bad in [&b""[..], &[0, 3], &version_2, &start(&["database", "shop"])] {
            assert_eq!(start_of(bad), Err(Broken), "{bad:?}");
        }
    }

    #[test]
    fn a_reader_finds_the_messages_however_they_are_cut() {
        let long = vec![b'x'; 1000];
        let bytes = [
            message(b'Q', b"SELECT 1\0"),
            message(b'S', b""),
            message(b'd', &long),
        ]
        .concat();
        for size in [1, 2, 3, 5, 7, 64, bytes.len()] {
            let mut reader = Reader::default();
            let mut seen = Vec::new();
            for part in bytes.chunks(size) {
                reader
                    .feed(part, |tag, body| seen.push((tag, body.len())))
                    .expect("the protocol");
            }
            assert_eq!(
                seen,
                [(b'Q', 9), (b'S', 0), (b'd', KEPT)],
                "parts of {size}"
            );
            assert!(reader.at_start());
        }
        let mut reader = Reader::default();
        assert_eq!(reader.feed(&[b'Q', 0, 0, 0, 3], |_, _| {}), Err(Broken));
    }

    /// A session after its login.
    fn ready() -> Session {
        let mut session = Session::default();
        assert!(!session.quiet() && !session.started());
        // The password of the client is no turn.
        session.sent(&message(b'p', b"secret\0")).expect("sent");
        let login = [
            message(b'R', &[0; 4]),
            message(b'S', b"a\0b\0"),
            message(b'K', &[0, 0, 0, 77, 1, 2, 3, 4]),
            message(b'Z', b"I"),
        ];
        session.answered(&login.concat()).expect("answered");
        assert!(session.idle());
        session
    }

    fn done(tag: &str) -> Vec<u8> {
        message(b'C', format!("{tag}\0").as_bytes())
    }

    fn error() -> Vec<u8> {
        message(b'E', b"SERROR\0C22012\0Mdivision by zero\0\0")
    }

    /// The statements, the ones that the ledger has, and the codes of the errors.
    fn counts(session: &mut Session) -> (u64, u64, Vec<String>) {
        let counts = session.take();
        let codes = counts.refused.into_iter().map(|refused| refused.code);
        (counts.statements, counts.recorded, codes.collect())
    }

    fn division() -> Vec<String> {
        vec!["22012".into()]
    }

    #[test]
    fn a_simple_query_with_more_statements() {
        let mut session = ready();
        session.sent(&message(b'Q', b"...\0")).expect("sent");
        assert!(!session.quiet());
        for tag in ["BEGIN", "SELECT 3", "INSERT 0 1", "PREPARE"] {
            session.answered(&done(tag)).expect("answered");
        }
        assert!(!session.quiet());
        session.answered(&message(b'Z', b"T")).expect("answered");
        assert!(session.quiet() && !session.idle());
        assert_eq!(counts(&mut session), (4, 3, vec![]));
        assert_eq!(session.take(), Counts::default());
    }

    #[test]
    fn a_pipeline_waits_for_each_sync() {
        let mut session = ready();
        let turn = [
            message(b'P', b"\0SELECT 1\0\0\0"),
            message(b'B', b"\0\0"),
            message(b'E', b"\0\0\0\0\0"),
        ]
        .concat();
        session.sent(&turn).expect("sent");
        assert!(!session.quiet(), "no Sync yet");
        for _ in 0..2 {
            session.sent(&message(b'S', b"")).expect("sent");
        }
        session.sent(&turn).expect("sent");
        session.sent(&message(b'S', b"")).expect("sent");
        // An error skips to the next Sync.
        let failed = [message(b'2', b""), error()].concat();
        for (answer, status) in [(done("SELECT 1"), b"I"), (failed, b"I")] {
            session.answered(&answer).expect("answered");
            session.answered(&message(b'Z', status)).expect("answered");
            assert!(!session.quiet());
        }
        session.answered(&message(b'Z', b"I")).expect("answered");
        assert!(session.idle());
        assert_eq!(counts(&mut session), (2, 1, division()));
    }

    /// A prepared statement used again: no Parse, the same count.
    #[test]
    fn a_prepared_statement_used_again() {
        let mut session = ready();
        for _ in 0..3 {
            let run = [
                message(b'B', b"\0s1\0"),
                message(b'E', b"\0\0\0\0\0"),
                message(b'S', b""),
            ];
            session.sent(&run.concat()).expect("sent");
            let answer = [message(b'2', b""), done("DELETE 1"), message(b'Z', b"I")];
            session.answered(&answer.concat()).expect("answered");
        }
        assert!(session.idle());
        assert_eq!(counts(&mut session), (3, 3, vec![]));
    }

    #[test]
    fn an_error_in_a_transaction_is_quiet_and_not_idle() {
        let mut session = ready();
        session.sent(&message(b'Q', b"...\0")).expect("sent");
        session.answered(&error()).expect("answered");
        session.answered(&message(b'Z', b"E")).expect("answered");
        assert!(session.quiet() && !session.idle());
        assert_eq!(counts(&mut session), (1, 0, division()));
    }

    #[test]
    fn a_function_call_is_a_statement() {
        let mut session = ready();
        session.sent(&message(b'F', &[0; 14])).expect("sent");
        assert!(!session.quiet());
        session.answered(&message(b'V', &[0; 4])).expect("answered");
        session.answered(&message(b'Z', b"I")).expect("answered");
        let seen = session.take();
        assert_eq!((seen.statements, seen.recorded), (1, 0));
        assert!(seen.function_calls);
    }

    /// The error of a parameter comes before the statement runs.
    #[test]
    fn an_error_before_the_statement_runs_is_not_one_of_it() {
        let mut session = ready();
        let turn =
            |tags: &[u8]| -> Vec<u8> { tags.iter().flat_map(|tag| message(*tag, b"")).collect() };
        let mut run = |ask: &[u8], answer: &[Vec<u8>]| {
            session.sent(&turn(ask)).expect("sent");
            session.answered(&answer.concat()).expect("answered");
            session.answered(&message(b'Z', b"T")).expect("answered");
            counts(&mut session)
        };
        let [parsed, bound] = [message(b'1', b""), message(b'2', b"")];
        let never = (1, 0, vec![]);
        assert_eq!(run(b"PBES", &[error()]), never);
        assert_eq!(run(b"PBES", &[parsed.clone(), error()]), never);
        let ran = (1, 0, division());
        assert_eq!(run(b"PBES", &[parsed, bound, error()]), ran);
        // The next rows of an open portal: no Bind.
        assert_eq!(run(b"ES", &[error()]), ran);
        // With a Flush, the error comes before the client sends its Sync.
        session.sent(&turn(b"EH")).expect("sent");
        session.answered(&error()).expect("answered");
        assert_eq!(counts(&mut session), ran);
        session.sent(&turn(b"S")).expect("sent");
        session.answered(&message(b'Z', b"I")).expect("answered");
        assert!(session.idle());
    }

    #[test]
    fn a_copy_from_the_client() {
        let data = message(b'd', b"1\n");
        // By a simple query: the end of the data has no answer of its own.
        let mut session = ready();
        session.sent(&message(b'Q', b"COPY\0")).expect("sent");
        session.answered(&message(b'G', &[0; 3])).expect("answered");
        session
            .sent(&[data.clone(), message(b'c', b"")].concat())
            .expect("sent");
        session.answered(&done("COPY 1")).expect("answered");
        assert!(!session.quiet());
        session.answered(&message(b'Z', b"I")).expect("answered");
        assert!(session.idle());
        assert_eq!(counts(&mut session), (1, 1, vec![]));

        // By the extended protocol: the server ignores the Sync before the data.
        session
            .sent(&[message(b'E', b"\0\0\0\0\0"), message(b'S', b"")].concat())
            .expect("sent");
        session.answered(&message(b'G', &[0; 3])).expect("answered");
        session
            .sent(&[data, message(b'c', b""), message(b'S', b"")].concat())
            .expect("sent");
        session.answered(&done("COPY 1")).expect("answered");
        session.answered(&message(b'Z', b"I")).expect("answered");
        assert!(session.idle());
        // The next statement counts as before.
        session.sent(&message(b'Q', b"SELECT\0")).expect("sent");
        assert!(!session.quiet());
        session
            .answered(&[done("SELECT 1"), message(b'Z', b"I")].concat())
            .expect("answered");
        assert!(session.idle());
        assert_eq!(counts(&mut session), (2, 2, vec![]));
    }

    /// The server ends the COPY, and the client still sends its data.
    #[test]
    fn a_copy_that_fails() {
        let mut session = ready();
        session.sent(&message(b'Q', b"COPY\0")).expect("sent");
        session.answered(&message(b'G', &[0; 3])).expect("answered");
        let end = [error(), message(b'Z', b"I")];
        session.answered(&end.concat()).expect("answered");
        let data = [message(b'd', b"1\n"), message(b'c', b"")];
        session.sent(&data.concat()).expect("sent");
        assert!(session.idle());
        assert_eq!(counts(&mut session), (1, 0, division()));
        // The next COPY, by the extended protocol.
        let ask = [message(b'E', b"\0\0\0\0\0"), message(b'S', b"")];
        session.sent(&ask.concat()).expect("sent");
        session.answered(&message(b'G', &[0; 3])).expect("answered");
        let data = [message(b'c', b""), message(b'S', b"")];
        session.sent(&data.concat()).expect("sent");
        assert!(!session.quiet());
        let end = [done("COPY 0"), message(b'Z', b"I")];
        session.answered(&end.concat()).expect("answered");
        assert!(session.idle());
    }

    #[test]
    fn a_copy_to_the_client() {
        let mut session = ready();
        session.sent(&message(b'Q', b"COPY\0")).expect("sent");
        let answer = [
            message(b'H', &[0; 3]),
            message(b'd', b"1\n"),
            message(b'c', b""),
            done("COPY 1"),
            message(b'Z', b"I"),
        ];
        session.answered(&answer.concat()).expect("answered");
        assert!(session.idle());
        assert_eq!(counts(&mut session), (1, 1, vec![]));
    }

    #[test]
    fn many_syncs_in_a_copy_cost_no_more_than_their_bytes() {
        let mut session = ready();
        let syncs = message(b'S', &[]).repeat(60_000);
        session
            .sent(&message(b'Q', b"COPY t FROM STDIN\0"))
            .expect("the copy");
        session.sent(&syncs).expect("before the answer");
        session
            .answered(&message(b'G', &[0; 3]))
            .expect("the start");
        let began = std::time::Instant::now();
        for _ in 0..20 {
            session.sent(&syncs).expect("in the copy");
        }
        assert!(began.elapsed().as_secs() < 5, "{:?}", began.elapsed());
    }

    #[test]
    fn a_client_that_never_reads_has_a_limit() {
        let mut session = ready();
        let many = message(b'S', b"").repeat(TURNS_MAX);
        assert_eq!(session.sent(&many), Ok(()));
        assert_eq!(session.sent(&message(b'S', b"")), Err(Broken));
    }

    #[test]
    fn an_error_before_the_statement_counts_when_a_function_gave_it() {
        let error = |text: &str, context: &str| {
            let mut body = Vec::new();
            for part in [
                "SERROR",
                "C22P02",
                &format!("M{text}"),
                &format!("W{context}"),
            ] {
                body.extend(part.as_bytes());
                body.push(0);
            }
            body.push(0);
            message(b'E', &body)
        };
        let parameter = "unnamed portal parameter $1 = 'x'";
        let function = format!("PL/pgSQL function vol(text) line 1 at SQL statement\n{parameter}");
        for (text, context, expected) in [
            ("invalid input syntax", parameter, 0),
            ("invalid input syntax", function.as_str(), 1),
            // The text takes the room of the context.
            ("x".repeat(ERROR_KEPT).as_str(), function.as_str(), 1),
        ] {
            let mut session = ready();
            for tag in *b"PBES" {
                session.sent(&message(tag, b"")).expect("sent");
            }
            let answer = [error(text, context), message(b'Z', b"I")].concat();
            session.answered(&answer).expect("answered");
            let counts = session.take();
            assert_eq!((counts.statements, counts.refused.len()), (1, expected));
        }
    }

    #[test]
    fn the_fields_of_an_error() {
        let refused = fatal("28000", "no");
        assert_eq!(refused[0], b'E');
        assert_eq!(error_field(&refused[5..], b'C').as_deref(), Some("28000"));
        assert_eq!(error_field(&refused[5..], b'M').as_deref(), Some("no"));
        assert_eq!(error_field(&refused[5..], b'H'), None);
        // The table of a constraint comes after the text and the values of the row.
        let long = format!("Failing row contains ({}).", "x".repeat(2_000));
        let mut body = Vec::new();
        for (field, value) in [
            (b'S', "ERROR"),
            (b'C', "23502"),
            (b'M', "null value"),
            (b'D', &long),
            (b's', "shop"),
            (b't', "orders"),
        ] {
            body.push(field);
            body.extend(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut session = ready();
        session.sent(&message(b'Q', b"INSERT\0")).expect("sent");
        for part in message(b'E', &body).chunks(100) {
            session.answered(part).expect("answered");
        }
        let expected = Refused {
            code: "23502".into(),
            table: Some(("shop".into(), "orders".into())),
        };
        assert_eq!(super::refused(&body), expected);
        assert_eq!(session.take().refused, [expected]);

        // A trigger can give the same fields: the last one has the function of the server.
        body.pop();
        body.extend(b"Rexec_stmt_raise\0\0");
        let raised = Refused {
            code: RAISED.into(),
            table: None,
        };
        assert_eq!(super::refused(&body), raised);
    }
}
